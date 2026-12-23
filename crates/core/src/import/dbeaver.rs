//! DBeaver connection importer.
//!
//! Supports two sources:
//!
//! * `.dbp` export archives: ZIP files containing one or more project folders with
//!   `.dbeaver/data-sources.json` and a sibling `.dbeaver/credentials-config.json`.
//! * Local DBeaver workspaces (`workspace6`) scanned directly from the platform data directory.
//!
//! DBeaver Community Edition encrypts `credentials-config.json` with AES-128-CBC using a fixed
//! key, with a random 16-byte IV prepended to the ciphertext. DBeaver PRO and installations with a
//! custom master password use a different key; decryption then fails cleanly and connections are
//! still imported without passwords.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use aes::Aes128;
use cbc::Decryptor;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use flate2::read::DeflateDecoder;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::error::{CoreError, CoreResult};
use crate::import::{ImportReport, ImportedConnection, SkippedConnection};
use crate::profile::{AuthMethod, ConnectionProfile, Environment, SecretKey, ServiceKind, TlsMode};

/// Fixed AES-128 key used by DBeaver Community Edition for `credentials-config.json`.
pub const DBEAVER_CE_KEY: [u8; 16] = [
    0xba, 0xbb, 0x4a, 0x9f, 0x77, 0x4a, 0xb8, 0x53, 0xc9, 0x6c, 0x2d, 0x65, 0x3d, 0xfe, 0x54, 0x4a,
];

/// Maximum uncompressed size accepted for a single entry in a `.dbp` archive.
pub const MAX_ENTRY_SIZE: u64 = 16 * 1024 * 1024;
/// Maximum `.dbp` archive file size read from disk.
pub const MAX_ARCHIVE_SIZE: u64 = 128 * 1024 * 1024;
/// Maximum total decompressed bytes extracted from DBeaver JSON files in one `.dbp` archive.
pub const MAX_TOTAL_JSON_SIZE: usize = 32 * 1024 * 1024;
/// Maximum number of DBeaver projects accepted in a single `.dbp` archive.
pub const MAX_PROJECTS: usize = 64;

const DATA_SOURCES_FILE: &str = "data-sources.json";
const CREDENTIALS_FILE: &str = "credentials-config.json";
const UNSUPPORTED_DATABASE_REASON: &str = "Unsupported database type in Kestrel";
const DBP_FALLBACK_HINT: &str =
    "You can export your connections from DBeaver as a .dbp file and import that instead.";

/// Credentials stored by DBeaver for a single connection.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DBeaverCredential {
    /// Database user name, if present.
    pub user: Option<String>,
    /// Database password, if present.
    pub password: Option<String>,
}

impl fmt::Debug for DBeaverCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("DBeaverCredential");
        debug.field("user", &self.user);
        if self.password.is_some() {
            debug.field("password", &"[REDACTED]");
        } else {
            debug.field("password", &None::<&str>);
        }
        debug.finish()
    }
}

/// Decrypts and parses a DBeaver `credentials-config.json` file.
///
/// The input layout is a 16-byte IV followed by AES-128-CBC ciphertext with PKCS#7 padding. The
/// plaintext is a JSON object keyed by connection id; each value normally contains a
/// `"#connection"` object with `"user"` and `"password"` fields, though direct top-level fields are
/// accepted as a fallback.
pub fn decrypt_credentials_config(
    bytes: &[u8],
) -> Result<HashMap<String, DBeaverCredential>, String> {
    if bytes.len() < 32 {
        return Err(format!(
            "credentials file is too short ({} bytes; expected at least 32)",
            bytes.len()
        ));
    }
    if !(bytes.len() - 16).is_multiple_of(16) {
        return Err(format!(
            "credentials file has an invalid encrypted length ({} bytes after the 16-byte IV)",
            bytes.len() - 16
        ));
    }

    let (iv, ciphertext) = bytes.split_at(16);
    let mut buffer = ciphertext.to_vec();
    let decryptor = Decryptor::<Aes128>::new_from_slices(&DBEAVER_CE_KEY, iv)
        .map_err(|_| "failed to initialise the AES-128-CBC decryptor".to_string())?;
    let plaintext = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|_| {
            "failed to decrypt DBeaver credentials (corrupted data, wrong key, or a DBeaver \
             PRO / custom master password installation)"
                .to_string()
        })?;
    let text = std::str::from_utf8(plaintext)
        .map_err(|_| "decrypted DBeaver credentials are not valid UTF-8".to_string())?;
    parse_credentials_json(text)
}

fn parse_credentials_json(text: &str) -> Result<HashMap<String, DBeaverCredential>, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| format!("decrypted DBeaver credentials are not valid JSON: {error}"))?;
    let root = value
        .as_object()
        .ok_or_else(|| "decrypted DBeaver credentials must be a JSON object".to_string())?;

    let mut credentials = HashMap::new();
    for (connection_id, entry) in root {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let connection = entry.get("#connection").and_then(Value::as_object);
        let field = |name: &str| {
            connection
                .and_then(|object| object.get(name))
                .or_else(|| entry.get(name))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        credentials.insert(
            connection_id.clone(),
            DBeaverCredential {
                user: field("user"),
                password: field("password"),
            },
        );
    }
    Ok(credentials)
}

#[derive(Debug, Clone)]
struct ZipEntry {
    name: String,
    flags: u16,
    method: u16,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let raw: [u8; 2] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(raw))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let raw: [u8; 4] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(raw))
}

fn find_eocd(bytes: &[u8]) -> Result<usize, String> {
    const EOCD_SIZE: usize = 22;
    if bytes.len() < EOCD_SIZE {
        return Err("file is too small to be a ZIP archive".to_string());
    }

    let minimum_position = bytes
        .len()
        .saturating_sub(EOCD_SIZE + usize::from(u16::MAX));
    let mut position = bytes.len() - EOCD_SIZE;
    loop {
        if read_u32_le(bytes, position) == Some(0x0605_4b50) {
            let comment_length = read_u16_le(bytes, position + 20)
                .map(usize::from)
                .unwrap_or_default();
            if position + EOCD_SIZE + comment_length == bytes.len() {
                return Ok(position);
            }
        }
        if position == minimum_position {
            break;
        }
        position -= 1;
    }
    Err("ZIP end-of-central-directory record was not found".to_string())
}

fn parse_zip_entries(bytes: &[u8]) -> Result<Vec<ZipEntry>, String> {
    let eocd_position = find_eocd(bytes)?;
    let entry_count = read_u16_le(bytes, eocd_position + 10)
        .ok_or_else(|| "truncated ZIP end-of-central-directory record".to_string())?;
    let directory_size = read_u32_le(bytes, eocd_position + 12)
        .ok_or_else(|| "truncated ZIP end-of-central-directory record".to_string())?;
    let directory_offset = read_u32_le(bytes, eocd_position + 16)
        .ok_or_else(|| "truncated ZIP end-of-central-directory record".to_string())?;

    if entry_count == u16::MAX || directory_offset == u32::MAX || directory_size == u32::MAX {
        return Err("ZIP64 archives are not supported for .dbp import".to_string());
    }

    let directory_offset = usize::try_from(directory_offset)
        .map_err(|_| "ZIP central directory offset is too large".to_string())?;
    let directory_size = usize::try_from(directory_size)
        .map_err(|_| "ZIP central directory size is too large".to_string())?;
    let directory_end = directory_offset
        .checked_add(directory_size)
        .ok_or_else(|| "ZIP central directory bounds overflow".to_string())?;
    if directory_end > bytes.len() || directory_end > eocd_position {
        return Err("ZIP central directory is outside the archive bounds".to_string());
    }

    let mut entries = Vec::with_capacity(usize::from(entry_count));
    let mut cursor = directory_offset;
    for _ in 0..entry_count {
        let header_end = cursor
            .checked_add(46)
            .ok_or_else(|| "ZIP central directory entry offset overflow".to_string())?;
        if header_end > directory_end {
            return Err("truncated ZIP central directory entry".to_string());
        }
        if read_u32_le(bytes, cursor) != Some(0x0201_4b50) {
            return Err("invalid ZIP central directory header signature".to_string());
        }

        let header = &bytes[cursor..header_end];
        let flags = u16::from_le_bytes([header[8], header[9]]);
        let method = u16::from_le_bytes([header[10], header[11]]);
        let compressed_size = u32::from_le_bytes([header[20], header[21], header[22], header[23]]);
        let uncompressed_size =
            u32::from_le_bytes([header[24], header[25], header[26], header[27]]);
        let name_length = usize::from(u16::from_le_bytes([header[28], header[29]]));
        let extra_length = usize::from(u16::from_le_bytes([header[30], header[31]]));
        let comment_length = usize::from(u16::from_le_bytes([header[32], header[33]]));
        let local_header_offset =
            u32::from_le_bytes([header[42], header[43], header[44], header[45]]);

        let name_start = header_end;
        let name_end = name_start
            .checked_add(name_length)
            .ok_or_else(|| "ZIP entry name length overflow".to_string())?;
        let record_end = name_end
            .checked_add(extra_length)
            .and_then(|value| value.checked_add(comment_length))
            .ok_or_else(|| "ZIP central directory entry length overflow".to_string())?;
        if record_end > directory_end {
            return Err("ZIP central directory entry is truncated".to_string());
        }

        let name = String::from_utf8_lossy(&bytes[name_start..name_end]).into_owned();
        entries.push(ZipEntry {
            name,
            flags,
            method,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        cursor = record_end;
    }

    Ok(entries)
}

fn extract_zip_entry(archive: &[u8], entry: &ZipEntry) -> Result<Vec<u8>, String> {
    let name = &entry.name;
    if entry.flags & 0x0001 != 0 {
        return Err(format!(
            "ZIP entry '{name}' is encrypted and cannot be imported"
        ));
    }
    if entry.method != 0 && entry.method != 8 {
        return Err(format!(
            "ZIP entry '{name}' uses unsupported compression method {}",
            entry.method
        ));
    }
    if u64::from(entry.uncompressed_size) > MAX_ENTRY_SIZE {
        return Err(format!(
            "ZIP entry '{name}' is {} bytes uncompressed, exceeding the {MAX_ENTRY_SIZE} byte \
             safety limit",
            entry.uncompressed_size
        ));
    }

    let local_offset = usize::try_from(entry.local_header_offset)
        .map_err(|_| format!("ZIP local header offset for '{name}' is too large"))?;
    let local_header_end = local_offset
        .checked_add(30)
        .ok_or_else(|| format!("ZIP local header offset for '{name}' is too large"))?;
    let local_header = archive
        .get(local_offset..local_header_end)
        .ok_or_else(|| format!("ZIP local header for '{name}' is truncated"))?;
    if read_u32_le(local_header, 0) != Some(0x0403_4b50) {
        return Err(format!(
            "ZIP local header signature for '{name}' is invalid"
        ));
    }
    let local_name_length = usize::from(u16::from_le_bytes([local_header[26], local_header[27]]));
    let local_extra_length = usize::from(u16::from_le_bytes([local_header[28], local_header[29]]));
    let data_start = local_header_end
        .checked_add(local_name_length)
        .and_then(|value| value.checked_add(local_extra_length))
        .ok_or_else(|| format!("ZIP data offset for '{name}' is too large"))?;
    let compressed_length = usize::try_from(entry.compressed_size)
        .map_err(|_| format!("ZIP entry '{name}' is too large"))?;
    let data_end = data_start
        .checked_add(compressed_length)
        .ok_or_else(|| format!("ZIP data offset for '{name}' is too large"))?;
    let compressed = archive
        .get(data_start..data_end)
        .ok_or_else(|| format!("ZIP data for '{name}' is truncated"))?;

    match entry.method {
        0 => {
            if u64::try_from(compressed_length).unwrap_or(u64::MAX) > MAX_ENTRY_SIZE {
                return Err(format!(
                    "ZIP entry '{name}' exceeds the {MAX_ENTRY_SIZE} byte safety limit"
                ));
            }
            if entry.compressed_size != entry.uncompressed_size {
                return Err(format!(
                    "ZIP stored entry '{name}' has inconsistent compressed and uncompressed sizes"
                ));
            }
            Ok(compressed.to_vec())
        }
        8 => {
            let mut decoder = DeflateDecoder::new(compressed).take(MAX_ENTRY_SIZE + 1);
            let mut output = Vec::new();
            decoder
                .read_to_end(&mut output)
                .map_err(|error| format!("failed to decompress ZIP entry '{name}': {error}"))?;
            if output.len() as u64 > MAX_ENTRY_SIZE {
                return Err(format!(
                    "ZIP entry '{name}' exceeds the {MAX_ENTRY_SIZE} byte uncompressed safety \
                     limit"
                ));
            }
            Ok(output)
        }
        _ => Err(format!(
            "ZIP entry '{name}' uses unsupported compression method {}",
            entry.method
        )),
    }
}

fn normalize_zip_path(name: &str) -> String {
    let replaced = name.replace('\\', "/");
    let mut path = replaced.as_str();
    while let Some(rest) = path.strip_prefix("./").or_else(|| path.strip_prefix('/')) {
        path = rest;
    }
    path.to_string()
}

fn is_data_sources_path(path: &str) -> bool {
    path == ".dbeaver/data-sources.json" || path.ends_with("/.dbeaver/data-sources.json")
}

fn project_label_from_data_path(path: &str) -> Option<&str> {
    path.strip_suffix("/.dbeaver/data-sources.json")
        .filter(|label| !label.is_empty())
}

/// Imports DBeaver connections from the raw bytes of a `.dbp` export archive.
pub fn import_from_dbp_bytes(
    bytes: &[u8],
    source_label: impl Into<String>,
) -> CoreResult<ImportReport> {
    let source_label = source_label.into();
    let entries = parse_zip_entries(bytes)
        .map_err(|message| CoreError::InvalidConfig(format!("invalid .dbp archive: {message}")))?;

    let mut entries_by_path: BTreeMap<String, usize> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let normalized = normalize_zip_path(&entry.name);
        entries_by_path.entry(normalized).or_insert(index);
    }

    let data_source_entries: Vec<(String, usize, Option<usize>)> = entries_by_path
        .iter()
        .filter(|(path, _)| is_data_sources_path(path))
        .map(|(path, &index)| {
            let credentials_index = path
                .strip_suffix(DATA_SOURCES_FILE)
                .map(|prefix| format!("{prefix}{CREDENTIALS_FILE}"))
                .and_then(|credentials_path| entries_by_path.get(&credentials_path).copied());
            (path.clone(), index, credentials_index)
        })
        .collect();

    if data_source_entries.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "No DBeaver .dbeaver/data-sources.json file was found in the .dbp archive. \
             {DBP_FALLBACK_HINT}"
        )));
    }
    if data_source_entries.len() > MAX_PROJECTS {
        return Err(CoreError::InvalidConfig(format!(
            "invalid .dbp archive: archive contains {} DBeaver projects, exceeding the \
             {MAX_PROJECTS} project safety limit",
            data_source_entries.len()
        )));
    }

    let mut report = ImportReport {
        source_label,
        imported: Vec::new(),
        skipped: Vec::new(),
        credentials_warning: None,
    };
    let mut total_json_bytes = 0usize;

    for (path, data_index, credentials_index) in data_source_entries {
        let data_bytes = extract_zip_entry(bytes, &entries[data_index]).map_err(|message| {
            CoreError::InvalidConfig(format!("invalid .dbp archive: {message}"))
        })?;
        accumulate_extracted_json_bytes(&mut total_json_bytes, data_bytes.len())?;
        let credentials_bytes = match credentials_index {
            Some(index) => {
                let bytes = extract_zip_entry(bytes, &entries[index]).map_err(|message| {
                    CoreError::InvalidConfig(format!("invalid .dbp archive: {message}"))
                })?;
                accumulate_extracted_json_bytes(&mut total_json_bytes, bytes.len())?;
                Some(bytes)
            }
            None => None,
        };
        let project_label = project_label_from_data_path(&path);
        process_data_sources(
            &mut report,
            &data_bytes,
            credentials_bytes.as_deref(),
            project_label,
        )?;
    }

    finalize_report(&mut report);
    Ok(report)
}

fn accumulate_extracted_json_bytes(total: &mut usize, len: usize) -> CoreResult<()> {
    *total = total.saturating_add(len);
    if *total > MAX_TOTAL_JSON_SIZE {
        return Err(CoreError::InvalidConfig(format!(
            "invalid .dbp archive: total extracted DBeaver JSON data exceeds the \
             {MAX_TOTAL_JSON_SIZE} byte safety limit"
        )));
    }
    Ok(())
}

/// Imports DBeaver connections from a `.dbp` export archive on disk.
pub fn import_from_dbp_path(path: &Path) -> CoreResult<ImportReport> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_ARCHIVE_SIZE {
        return Err(CoreError::InvalidConfig(format!(
            "The .dbp archive '{}' is {} bytes, exceeding the {MAX_ARCHIVE_SIZE} byte safety limit",
            path.display(),
            metadata.len()
        )));
    }
    let bytes = fs::read(path)?;
    let label = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    import_from_dbp_bytes(&bytes, label)
}

/// Returns the platform-specific DBeaver local workspace (`workspace6`) candidates.
pub fn local_dbeaver_workspace_roots() -> Vec<PathBuf> {
    platform_workspace_roots()
}

#[cfg(target_os = "windows")]
fn platform_workspace_roots() -> Vec<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .map(|appdata| vec![appdata.join("DBeaverData").join("workspace6")])
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn platform_workspace_roots() -> Vec<PathBuf> {
    home_dir()
        .map(|home| vec![home.join("Library").join("DBeaverData").join("workspace6")])
        .unwrap_or_default()
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn platform_workspace_roots() -> Vec<PathBuf> {
    let data_dir = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".local").join("share")));
    data_dir
        .map(|base| vec![base.join("DBeaverData").join("workspace6")])
        .unwrap_or_default()
}

#[cfg(not(target_os = "windows"))]
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            directories::BaseDirs::new().map(|directories| directories.home_dir().to_path_buf())
        })
}

/// Imports DBeaver connections from a local workspace directory.
///
/// Scans the workspace directory itself and each of its immediate subdirectories (DBeaver project
/// folders such as `General`) for `.dbeaver/data-sources.json` and its sibling
/// `.dbeaver/credentials-config.json`.
pub fn import_from_workspace_dir(workspace_dir: &Path) -> CoreResult<ImportReport> {
    if !workspace_dir.is_dir() {
        return Err(CoreError::InvalidConfig(format!(
            "No DBeaver workspace was found at '{}'. {DBP_FALLBACK_HINT}",
            workspace_dir.display()
        )));
    }

    let mut project_dirs = vec![workspace_dir.to_path_buf()];
    let mut child_dirs = Vec::new();
    for entry in fs::read_dir(workspace_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            child_dirs.push(path);
        }
    }
    child_dirs.sort();
    project_dirs.extend(child_dirs);

    let mut report = ImportReport {
        source_label: format!("DBeaver workspace ({})", workspace_dir.display()),
        imported: Vec::new(),
        skipped: Vec::new(),
        credentials_warning: None,
    };
    let mut found_any = false;

    for project_dir in project_dirs {
        let dbeaver_dir = project_dir.join(".dbeaver");
        let data_path = dbeaver_dir.join(DATA_SOURCES_FILE);
        if !data_path.is_file() {
            continue;
        }
        found_any = true;

        let data_bytes = fs::read(&data_path)?;
        let credentials_path = dbeaver_dir.join(CREDENTIALS_FILE);
        let credentials_bytes = if credentials_path.is_file() {
            Some(fs::read(&credentials_path)?)
        } else {
            None
        };
        let project_label = if project_dir == workspace_dir {
            None
        } else {
            project_dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        };
        process_data_sources(
            &mut report,
            &data_bytes,
            credentials_bytes.as_deref(),
            project_label.as_deref(),
        )?;
    }

    if !found_any {
        return Err(CoreError::InvalidConfig(format!(
            "No DBeaver .dbeaver/data-sources.json file was found in workspace '{}'. \
             {DBP_FALLBACK_HINT}",
            workspace_dir.display()
        )));
    }

    finalize_report(&mut report);
    Ok(report)
}

/// Imports connections from the local DBeaver workspace, if one is present.
pub fn import_from_local_dbeaver() -> CoreResult<ImportReport> {
    let roots = local_dbeaver_workspace_roots();
    if roots.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "Could not determine the local DBeaver workspace directory. {DBP_FALLBACK_HINT}"
        )));
    }

    let mut combined: Option<ImportReport> = None;
    let mut errors = Vec::new();
    for root in &roots {
        match import_from_workspace_dir(root) {
            Ok(report) => {
                if let Some(existing) = &mut combined {
                    existing.imported.extend(report.imported);
                    existing.skipped.extend(report.skipped);
                    merge_credentials_warning(
                        &mut existing.credentials_warning,
                        report.credentials_warning,
                    );
                } else {
                    combined = Some(report);
                }
            }
            Err(CoreError::InvalidConfig(message)) => errors.push(message),
            Err(other) => return Err(other),
        }
    }

    match combined {
        Some(mut report) => {
            finalize_report(&mut report);
            Ok(report)
        }
        None => {
            let detail = if errors.is_empty() {
                "no candidate directories were checked".to_string()
            } else {
                errors.join("; ")
            };
            Err(CoreError::InvalidConfig(format!(
                "No local DBeaver workspace with connections was found: {detail}. \
                 {DBP_FALLBACK_HINT}"
            )))
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct DataSourcesFile {
    #[serde(default)]
    connections: BTreeMap<String, DataSourceEntry>,
    #[serde(default, rename = "connection-types")]
    connection_types: BTreeMap<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
struct DataSourceEntry {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "read-only")]
    read_only: Option<bool>,
    #[serde(default)]
    configuration: Option<DBeaverConfiguration>,
}

#[derive(Debug, Default, Deserialize)]
struct DBeaverConfiguration {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<Value>,
    #[serde(default)]
    database: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, rename = "type")]
    environment_type: Option<String>,
    #[serde(default, rename = "auth-model")]
    auth_model: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    properties: Option<HashMap<String, Value>>,
    #[serde(default, rename = "auth-properties")]
    auth_properties: Option<HashMap<String, Value>>,
    #[serde(default)]
    handlers: Option<BTreeMap<String, Value>>,
}

fn process_data_sources(
    report: &mut ImportReport,
    data_bytes: &[u8],
    credentials_bytes: Option<&[u8]>,
    context_label: Option<&str>,
) -> CoreResult<()> {
    let data_file: DataSourcesFile = serde_json::from_slice(data_bytes).map_err(|error| {
        CoreError::InvalidConfig(format!(
            "failed to parse DBeaver data-sources.json{}: {error}",
            context_suffix(context_label)
        ))
    })?;

    let credentials = match credentials_bytes {
        Some(bytes) => match decrypt_credentials_config(bytes) {
            Ok(credentials) => credentials,
            Err(message) => {
                let warning = format!(
                    "Failed to decrypt DBeaver credentials{}: {message}. Connections were \
                     imported without passwords.",
                    context_suffix(context_label)
                );
                append_credentials_warning(&mut report.credentials_warning, warning);
                HashMap::new()
            }
        },
        None => HashMap::new(),
    };

    for (source_id, entry) in &data_file.connections {
        match map_connection(source_id, entry, &credentials, &data_file.connection_types) {
            ConnectionOutcome::Imported(imported) => report.imported.push(*imported),
            ConnectionOutcome::Skipped(skipped) => report.skipped.push(skipped),
        }
    }
    Ok(())
}

enum ConnectionOutcome {
    Imported(Box<ImportedConnection>),
    Skipped(SkippedConnection),
}

fn map_connection(
    source_id: &str,
    entry: &DataSourceEntry,
    credentials: &HashMap<String, DBeaverCredential>,
    connection_types: &BTreeMap<String, Value>,
) -> ConnectionOutcome {
    let default_config = DBeaverConfiguration::default();
    let config = entry.configuration.as_ref().unwrap_or(&default_config);
    let name = connection_name(entry.name.as_deref(), source_id);
    let provider = non_empty(entry.provider.as_deref());
    let driver = non_empty(entry.driver.as_deref());
    let url = non_empty(config.url.as_deref());

    let Some(kind) = detect_service_kind(provider, driver, url) else {
        return ConnectionOutcome::Skipped(SkippedConnection {
            name,
            driver: driver.or(provider).unwrap_or("unknown").to_string(),
            reason: UNSUPPORTED_DATABASE_REASON.to_string(),
        });
    };

    if kind == ServiceKind::MongoDb {
        let driver_label = driver.or(provider).unwrap_or("unknown").to_string();
        return map_mongo_connection(
            source_id,
            entry,
            config,
            credentials,
            connection_types,
            name,
            driver_label,
            url,
        );
    }

    let auth_model = non_empty(config.auth_model.as_deref());
    if kind == ServiceKind::Mssql
        && let Some(model) = auth_model
    {
        let normalized = model.to_ascii_lowercase();
        if normalized.starts_with("sqlserver_")
            && normalized != "sqlserver_database"
            && normalized != "sqlserver_windows"
        {
            return ConnectionOutcome::Skipped(SkippedConnection {
                name,
                driver: driver.or(provider).unwrap_or("unknown").to_string(),
                reason: format!("Unsupported SQL Server authentication model: {model}"),
            });
        }
    }
    let windows_auth_model = kind == ServiceKind::Mssql
        && auth_model.is_some_and(|model| model.eq_ignore_ascii_case("sqlserver_windows"));

    let parsed_url = url
        .map(|value| parse_jdbc_url(value, kind))
        .unwrap_or_default();
    let ParsedJdbcUrl {
        host: url_host,
        port: url_port,
        database: url_database,
        params: url_params,
        mut warnings,
    } = parsed_url;

    let host = non_empty(config.host.as_deref())
        .map(str::to_owned)
        .or(url_host);
    let Some(host) = host else {
        return ConnectionOutcome::Skipped(SkippedConnection {
            name,
            driver: driver.or(provider).unwrap_or("unknown").to_string(),
            reason: "Missing host in DBeaver connection".to_string(),
        });
    };

    let config_port = config
        .port
        .as_ref()
        .and_then(|value| parse_config_port(value, &mut warnings));
    let port = config_port.or(url_port).or_else(|| kind.default_port());
    let database = non_empty(config.database.as_deref())
        .map(str::to_owned)
        .or(url_database);

    let mut params = url_params;
    merge_properties(&mut params, config.properties.as_ref());
    merge_properties(&mut params, config.auth_properties.as_ref());

    append_handler_warnings(config.handlers.as_ref(), &mut warnings);
    let handler_tls = handler_tls_mode(kind, config.handlers.as_ref());
    let (environment, environment_read_only) = map_environment(
        config.environment_type.as_deref(),
        connection_types,
        &mut warnings,
    );
    let read_only = environment_read_only
        || environment == Environment::Prod
        || entry.read_only.unwrap_or(false);
    let tls = if kind.supports_tls_mode() {
        handler_tls.unwrap_or_else(|| determine_tls_mode(kind, &params))
    } else {
        TlsMode::Prefer
    };
    let integrated_security = kind == ServiceKind::Mssql
        && (windows_auth_model
            || params
                .get("integratedsecurity")
                .is_some_and(|value| truthy(value)));

    let profile_id = Uuid::new_v4();
    let (auth, secret, has_password) = if integrated_security {
        (AuthMethod::WindowsAuth, None, false)
    } else {
        let credential = credentials.get(source_id);
        let username = credential
            .and_then(|credential| credential.user.as_deref())
            .map(str::trim)
            .filter(|username| !username.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                config
                    .user
                    .as_deref()
                    .map(str::trim)
                    .filter(|username| !username.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let password = credential
            .and_then(|credential| credential.password.as_deref())
            .filter(|password| !password.is_empty())
            .map(str::to_owned);
        if password.is_none() {
            warnings.push(
                "No password was found in DBeaver credentials; enter it manually.".to_string(),
            );
        }
        let has_password = password.is_some();
        let auth = AuthMethod::Credentials {
            username,
            secret_key: SecretKey::for_profile(profile_id),
        };
        (auth, password, has_password)
    };

    let mut profile = ConnectionProfile::new(name, kind, environment, host, auth);
    profile.id = profile_id;
    profile.port = port;
    profile.database = database;
    profile.tls = tls;
    profile.read_only = read_only;

    ConnectionOutcome::Imported(Box::new(ImportedConnection {
        profile,
        secret,
        source_id: source_id.to_string(),
        has_password,
        warnings,
    }))
}

fn context_suffix(context_label: Option<&str>) -> String {
    context_label
        .filter(|label| !label.is_empty())
        .map(|label| format!(" ({label})"))
        .unwrap_or_default()
}

fn append_credentials_warning(slot: &mut Option<String>, message: String) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&message);
        }
        None => *slot = Some(message),
    }
}

fn merge_credentials_warning(target: &mut Option<String>, incoming: Option<String>) {
    if let Some(message) = incoming {
        append_credentials_warning(target, message);
    }
}

pub(super) fn finalize_report(report: &mut ImportReport) {
    report.imported.sort_by(|left, right| {
        (
            environment_rank(left.profile.environment),
            left.profile.name.as_str(),
            left.source_id.as_str(),
        )
            .cmp(&(
                environment_rank(right.profile.environment),
                right.profile.name.as_str(),
                right.source_id.as_str(),
            ))
    });
    report.skipped.sort_by(|left, right| {
        (left.name.as_str(), left.driver.as_str())
            .cmp(&(right.name.as_str(), right.driver.as_str()))
    });
}

fn environment_rank(environment: Environment) -> u8 {
    match environment {
        Environment::Dev => 0,
        Environment::Test => 1,
        Environment::Prod => 2,
    }
}

pub(super) fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn connection_name(raw_name: Option<&str>, fallback: &str) -> String {
    non_empty(raw_name)
        .map(str::to_owned)
        .or_else(|| non_empty(Some(fallback)).map(str::to_owned))
        .unwrap_or_else(|| "DBeaver connection".to_string())
}

fn connection_type_name(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) => non_empty(Some(text.as_str())),
        Value::Object(object) => object
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| non_empty(Some(name))),
        _ => None,
    }
}

fn resolved_connection_type<'a>(
    connection_types: &'a BTreeMap<String, Value>,
    raw_type: &'a str,
) -> &'a str {
    let entry = connection_types.get(raw_type).or_else(|| {
        connection_types
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(raw_type))
            .map(|(_, value)| value)
    });
    entry.and_then(connection_type_name).unwrap_or(raw_type)
}

fn map_environment(
    raw_type: Option<&str>,
    connection_types: &BTreeMap<String, Value>,
    warnings: &mut Vec<String>,
) -> (Environment, bool) {
    let Some(raw_type) = non_empty(raw_type) else {
        return (Environment::Dev, false);
    };
    let lower = raw_type.to_ascii_lowercase();
    match lower.as_str() {
        "dev" | "development" => return (Environment::Dev, false),
        "test" | "qa" | "staging" => return (Environment::Test, false),
        "prod" | "production" => return (Environment::Prod, true),
        _ => {}
    }
    let resolved = resolved_connection_type(connection_types, raw_type);
    if resolved.to_ascii_lowercase().contains("prod") {
        return (Environment::Prod, true);
    }
    warnings.push(format!(
        "Unrecognized DBeaver connection type '{raw_type}' — imported read-only for safety"
    ));
    (Environment::Dev, true)
}

fn handler_enabled(handler: &Value) -> bool {
    let Some(object) = handler.as_object() else {
        return false;
    };
    match object.get("enabled") {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::String(enabled)) => truthy(enabled),
        _ => false,
    }
}

fn append_handler_warnings(handlers: Option<&BTreeMap<String, Value>>, warnings: &mut Vec<String>) {
    let Some(handlers) = handlers else {
        return;
    };
    for (name, handler) in handlers {
        if !handler_enabled(handler) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower.contains("ssh") || lower.contains("proxy") {
            let warning =
                "SSH tunnel / proxy handler is not imported — configure network access manually";
            if !warnings.iter().any(|existing| existing == warning) {
                warnings.push(warning.to_string());
            }
        }
    }
}

fn handler_tls_mode(
    kind: ServiceKind,
    handlers: Option<&BTreeMap<String, Value>>,
) -> Option<TlsMode> {
    if !kind.supports_tls_mode() {
        return None;
    }
    let handlers = handlers?;
    for (name, handler) in handlers {
        if !name.to_ascii_lowercase().contains("ssl") || !handler_enabled(handler) {
            continue;
        }
        let ssl_mode = handler
            .as_object()
            .and_then(|object| object.get("properties"))
            .and_then(Value::as_object)
            .and_then(|properties| {
                properties
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("sslMode"))
                    .and_then(|(_, value)| value.as_str())
            })
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let mode = match ssl_mode.map(str::to_ascii_lowercase).as_deref() {
            Some("verify-full" | "verify-ca" | "require") => TlsMode::Require,
            Some("allow" | "prefer") => TlsMode::Prefer,
            Some("disable" | "disabled") => TlsMode::Disable,
            Some(_) | None => TlsMode::Require,
        };
        return Some(mode);
    }
    None
}

fn detect_service_kind(
    provider: Option<&str>,
    driver: Option<&str>,
    url: Option<&str>,
) -> Option<ServiceKind> {
    let tokens: Vec<String> = [provider, driver]
        .into_iter()
        .flatten()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .collect();
    let url_lower = url
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if tokens.iter().any(|token| token.starts_with("sybase"))
        || url_lower.starts_with("jdbc:sybase:")
        || url_lower.starts_with("jdbc:jtds:sybase:")
    {
        return None;
    }
    if tokens.iter().any(|token| token.starts_with("postgres"))
        || url_lower.starts_with("jdbc:postgresql:")
        || url_lower.starts_with("postgresql://")
    {
        return Some(ServiceKind::Postgres);
    }
    if tokens.iter().any(|token| {
        token.starts_with("sqlserver") || token.starts_with("mssql") || token.starts_with("jtds")
    }) || url_lower.starts_with("jdbc:sqlserver:")
        || url_lower.starts_with("jdbc:jtds:sqlserver:")
        || url_lower.starts_with("sqlserver://")
    {
        return Some(ServiceKind::Mssql);
    }
    if tokens.iter().any(|token| token.contains("mongo"))
        || url_lower.starts_with("jdbc:mongodb://")
        || url_lower.starts_with("jdbc:mongodb+srv://")
        || url_lower.starts_with("mongodb://")
        || url_lower.starts_with("mongodb+srv://")
    {
        return Some(ServiceKind::MongoDb);
    }
    if tokens
        .iter()
        .any(|token| token.starts_with("redis") || token.starts_with("jedis"))
        || url_lower.starts_with("jdbc:redis:")
        || url_lower.starts_with("redis://")
        || url_lower.starts_with("rediss://")
    {
        return Some(ServiceKind::Redis);
    }
    None
}

#[derive(Debug, Default)]
pub(super) struct ParsedMongoUrl {
    /// Final profile host: a plain hostname or a sanitized URI in URI mode.
    pub(super) host: Option<String>,
    /// Profile port in plain-host mode; `None` in URI mode.
    pub(super) port: Option<u16>,
    pub(super) uri_mode: bool,
    pub(super) is_srv: bool,
    pub(super) database: Option<String>,
    pub(super) username: Option<String>,
    pub(super) password: Option<String>,
    pub(super) params: BTreeMap<String, String>,
    pub(super) warnings: Vec<String>,
}

pub(super) fn parse_mongo_url(raw: &str) -> Result<ParsedMongoUrl, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(ParsedMongoUrl::default());
    }
    let uri = strip_prefix_ignore_ascii_case(trimmed, "jdbc:").unwrap_or(trimmed);
    if !crate::mongo_uri::is_mongo_uri(uri) {
        return Err("Connection URL is not a MongoDB URI".to_string());
    }
    let (sanitized, username, password) = crate::mongo_uri::split_userinfo(uri)?;
    let host_entries = crate::mongo_uri::hosts(&sanitized)?;
    let is_srv = crate::mongo_uri::is_srv_uri(&sanitized);
    let params = collect_mongo_query_params(&sanitized);
    let uri_mode = is_srv
        || host_entries.len() > 1
        || params.contains_key("replicaset")
        || params.contains_key("tlscafile");
    let database = crate::mongo_uri::database(&sanitized);
    let mut parsed = ParsedMongoUrl {
        is_srv,
        uri_mode,
        database,
        username,
        password,
        params,
        ..Default::default()
    };
    if uri_mode {
        parsed.host = Some(sanitized);
        parsed.port = None;
    } else {
        let (host, port) = split_mongo_host_entry(&host_entries[0]);
        parsed.host = Some(host);
        parsed.port = Some(port.unwrap_or(27017));
    }
    Ok(parsed)
}

fn collect_mongo_query_params(uri: &str) -> BTreeMap<String, String> {
    let Some((_, query_and_fragment)) = uri.split_once('?') else {
        return BTreeMap::new();
    };
    let query = query_and_fragment.split('#').next().unwrap_or("");
    let mut params = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_key).trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let value = percent_decode(raw_value).trim().to_string();
        params.insert(key, value);
    }
    params
}

fn split_mongo_host_entry(entry: &str) -> (String, Option<u16>) {
    let entry = entry.trim();
    if let Some(rest) = entry.strip_prefix('[')
        && let Some((host, after)) = rest.split_once(']')
    {
        let port = after
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok());
        return (host.to_string(), port);
    }
    match entry.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (host.to_string(), port.parse::<u16>().ok()),
        _ => (entry.to_string(), None),
    }
}

/// Resolves the MongoDB `authSource` from merged query/properties plus the URI username/database.
///
/// In URI mode (`mongodb+srv://`, replica sets, or URIs with TLS CA options) the database path
/// stays in the stored URI, so only an explicit `authSource` query parameter is propagated and the
/// MongoDB driver applies its normal URI / SRV TXT precedence. In plain-host mode the URI path is
/// dropped, so the database path is kept as the fallback auth source when a username is present.
pub(super) fn resolve_mongo_auth_source(
    params: &BTreeMap<String, String>,
    url_username: Option<&str>,
    url_database: Option<&str>,
    uri_mode: bool,
) -> Option<String> {
    if let Some(value) = params.get("authsource") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if uri_mode {
        return None;
    }
    if url_username.is_some() {
        url_database.map(str::to_string)
    } else {
        None
    }
}

pub(super) fn mongo_tls_mode(is_srv: bool, params: &BTreeMap<String, String>) -> TlsMode {
    let tls = param_bool(params, &["tls", "ssl"]);
    let insecure =
        param_bool(params, &["tlsinsecure", "tlsallowinvalidcertificates"]) == Some(true);
    match tls {
        Some(true) if insecure => TlsMode::Require,
        Some(true) => TlsMode::VerifyFull,
        Some(false) => TlsMode::Disable,
        None if is_srv => TlsMode::VerifyFull,
        None => TlsMode::Prefer,
    }
}

pub(super) fn mongo_auth_mechanism_error(params: &BTreeMap<String, String>) -> Option<String> {
    let raw = params.get("authmechanism")?.trim();
    if raw.is_empty() {
        return None;
    }
    match raw.to_ascii_uppercase().as_str() {
        "SCRAM-SHA-1" | "SCRAM-SHA-256" => None,
        _ => Some(format!(
            "Unsupported MongoDB authentication mechanism: {raw}"
        )),
    }
}

pub(super) fn mongo_unsupported_auth_reason(value: &str) -> Option<String> {
    let raw = value.trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.to_ascii_lowercase().replace(['_', ' '], "-");
    let unsupported = normalized.contains("x509")
        || normalized.contains("aws")
        || normalized.contains("gssapi")
        || normalized.contains("kerberos")
        || normalized.contains("oidc")
        || normalized.contains("plain")
        || normalized.contains("ldap")
        || normalized.split('-').any(|part| part == "gss");
    if unsupported {
        Some(format!(
            "Unsupported MongoDB authentication mechanism: {raw}"
        ))
    } else {
        None
    }
}

fn skipped_mongo(name: String, driver: String, reason: impl Into<String>) -> ConnectionOutcome {
    ConnectionOutcome::Skipped(SkippedConnection {
        name,
        driver,
        reason: reason.into(),
    })
}

#[allow(clippy::too_many_arguments)]
fn map_mongo_connection(
    source_id: &str,
    entry: &DataSourceEntry,
    config: &DBeaverConfiguration,
    credentials: &HashMap<String, DBeaverCredential>,
    connection_types: &BTreeMap<String, Value>,
    name: String,
    driver: String,
    url: Option<&str>,
) -> ConnectionOutcome {
    if let Some(model) = non_empty(config.auth_model.as_deref())
        && let Some(reason) = mongo_unsupported_auth_reason(model)
    {
        return skipped_mongo(name, driver, reason);
    }

    let parsed = match url {
        Some(raw) => match parse_mongo_url(raw) {
            Ok(parsed) => parsed,
            Err(reason) => {
                return skipped_mongo(
                    name,
                    driver,
                    format!("Invalid MongoDB connection URL: {reason}"),
                );
            }
        },
        None => ParsedMongoUrl::default(),
    };
    let mut warnings = parsed.warnings.clone();

    let mut params = parsed.params.clone();
    merge_properties(&mut params, config.properties.as_ref());
    merge_properties(&mut params, config.auth_properties.as_ref());
    if let Some(reason) = mongo_auth_mechanism_error(&params) {
        return skipped_mongo(name, driver, reason);
    }

    let config_host = non_empty(config.host.as_deref()).map(str::to_owned);
    let config_port = config
        .port
        .as_ref()
        .and_then(|value| parse_config_port(value, &mut warnings));
    let (host, port) = if parsed.uri_mode {
        let Some(host) = parsed.host.clone() else {
            return skipped_mongo(name, driver, "Missing host in DBeaver connection");
        };
        (host, None)
    } else {
        let Some(host) = config_host.or_else(|| parsed.host.clone()) else {
            return skipped_mongo(name, driver, "Missing host in DBeaver connection");
        };
        let port = config_port
            .or(parsed.port)
            .or_else(|| ServiceKind::MongoDb.default_port());
        (host, port)
    };

    let url_database = parsed.database.clone();
    let database = non_empty(config.database.as_deref())
        .map(str::to_owned)
        .or(url_database.clone());
    let auth_source = resolve_mongo_auth_source(
        &params,
        parsed.username.as_deref(),
        url_database.as_deref(),
        parsed.uri_mode,
    );

    append_handler_warnings(config.handlers.as_ref(), &mut warnings);
    let (environment, environment_read_only) = map_environment(
        config.environment_type.as_deref(),
        connection_types,
        &mut warnings,
    );
    let read_only = environment_read_only
        || environment == Environment::Prod
        || entry.read_only.unwrap_or(false);
    let tls = mongo_tls_mode(parsed.is_srv, &params);

    let credential = credentials.get(source_id);
    let username = credential
        .and_then(|credential| credential.user.as_deref())
        .map(str::trim)
        .filter(|username| !username.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            config
                .user
                .as_deref()
                .map(str::trim)
                .filter(|username| !username.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            parsed
                .username
                .as_deref()
                .map(str::trim)
                .filter(|username| !username.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let secret = credential
        .and_then(|credential| credential.password.as_deref())
        .filter(|password| !password.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            parsed
                .password
                .as_deref()
                .filter(|password| !password.is_empty())
                .map(str::to_owned)
        });
    if username.is_empty() {
        warnings.push(
            "No username was found in DBeaver for MongoDB; enter it manually if authentication \
             is required."
                .to_string(),
        );
    }
    if secret.is_none() {
        warnings
            .push("No password was found in DBeaver credentials; enter it manually.".to_string());
    }
    let has_password = secret.is_some();

    let profile_id = Uuid::new_v4();
    let auth = AuthMethod::Credentials {
        username,
        secret_key: SecretKey::for_profile(profile_id),
    };
    let mut profile = ConnectionProfile::new(name, ServiceKind::MongoDb, environment, host, auth);
    profile.id = profile_id;
    profile.port = port;
    profile.database = database;
    profile.auth_source = auth_source;
    profile.tls = tls;
    profile.read_only = read_only;

    ConnectionOutcome::Imported(Box::new(ImportedConnection {
        profile,
        secret,
        source_id: source_id.to_string(),
        has_password,
        warnings,
    }))
}

fn parse_config_port(value: &Value, warnings: &mut Vec<String>) -> Option<u16> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            match text.parse::<u16>() {
                Ok(port) if port > 0 => Some(port),
                _ => {
                    warnings.push(format!(
                        "Ignored invalid port '{text}' in DBeaver connection"
                    ));
                    None
                }
            }
        }
        Value::Number(number) => {
            if let Some(port) = number
                .as_u64()
                .and_then(|raw| u16::try_from(raw).ok())
                .filter(|port| *port > 0)
            {
                Some(port)
            } else {
                warnings.push(format!(
                    "Ignored invalid port '{number}' in DBeaver connection"
                ));
                None
            }
        }
        Value::Null => None,
        _ => {
            warnings.push("Ignored invalid port value in DBeaver connection".to_string());
            None
        }
    }
}

fn scalar_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn merge_properties(
    params: &mut BTreeMap<String, String>,
    properties: Option<&HashMap<String, Value>>,
) {
    let Some(properties) = properties else {
        return;
    };
    for (key, value) in properties {
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if let Some(value) = scalar_to_string(value) {
            params.insert(key, value);
        }
    }
}

pub(super) fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes" | "on"
    )
}

fn param_string<'a>(params: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| params.get(*key).map(String::as_str))
}

fn param_bool(params: &BTreeMap<String, String>, keys: &[&str]) -> Option<bool> {
    let value = param_string(params, keys)?;
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "strict" | "required" => Some(true),
        "false" | "0" | "no" | "off" | "disabled" => Some(false),
        _ => None,
    }
}

pub(super) fn determine_tls_mode(kind: ServiceKind, params: &BTreeMap<String, String>) -> TlsMode {
    if let Some(mode) = param_string(params, &["sslmode", "ssl_mode"]) {
        match mode.trim().to_ascii_lowercase().as_str() {
            "disable" | "disabled" => return TlsMode::Disable,
            "allow" | "prefer" => return TlsMode::Prefer,
            "require" => return TlsMode::Require,
            "verify-ca" | "verify_ca" | "verify-full" | "verify_full" | "verifyfull" => {
                return TlsMode::VerifyFull;
            }
            _ => {}
        }
    }

    let ssl = param_bool(params, &["ssl", "usessl"]);
    let encrypt = param_bool(params, &["encrypt"]);
    let trust_certificate = param_bool(
        params,
        &["trustservercertificate", "trust_server_certificate"],
    );

    let explicit_enable = match kind {
        ServiceKind::Mssql => encrypt == Some(true) || ssl == Some(true),
        ServiceKind::Postgres => ssl == Some(true) || encrypt == Some(true),
        _ => false,
    };
    let explicit_disable = match kind {
        ServiceKind::Mssql => encrypt == Some(false) || (encrypt.is_none() && ssl == Some(false)),
        ServiceKind::Postgres => ssl == Some(false) || (ssl.is_none() && encrypt == Some(false)),
        _ => false,
    };

    if explicit_enable {
        if trust_certificate == Some(true) {
            TlsMode::Require
        } else {
            TlsMode::VerifyFull
        }
    } else if explicit_disable {
        TlsMode::Disable
    } else if trust_certificate == Some(true) {
        TlsMode::Require
    } else {
        TlsMode::Prefer
    }
}

#[derive(Debug, Default)]
pub(super) struct ParsedJdbcUrl {
    pub(super) host: Option<String>,
    pub(super) port: Option<u16>,
    pub(super) database: Option<String>,
    pub(super) params: BTreeMap<String, String>,
    pub(super) warnings: Vec<String>,
}

#[derive(Debug, Default)]
struct ParsedHostPort {
    host: Option<String>,
    port: Option<u16>,
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_bytes = prefix.as_bytes();
    let candidate = text.as_bytes().get(..prefix_bytes.len())?;
    if candidate.eq_ignore_ascii_case(prefix_bytes) {
        text.get(prefix_bytes.len()..)
    } else {
        None
    }
}

pub(super) fn parse_jdbc_url(url: &str, kind: ServiceKind) -> ParsedJdbcUrl {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return ParsedJdbcUrl::default();
    }
    let mut parsed = ParsedJdbcUrl::default();
    match kind {
        ServiceKind::Postgres => {
            let rest = strip_prefix_ignore_ascii_case(trimmed, "jdbc:postgresql://")
                .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "postgresql://"));
            if let Some(rest) = rest {
                parse_postgres_url(rest, &mut parsed);
            }
        }
        ServiceKind::Mssql => {
            let rest = strip_prefix_ignore_ascii_case(trimmed, "jdbc:sqlserver://")
                .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "jdbc:jtds:sqlserver://"))
                .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "sqlserver://"));
            if let Some(rest) = rest {
                parse_sqlserver_url(rest, &mut parsed);
            }
        }
        ServiceKind::Redis => {
            let rest = strip_prefix_ignore_ascii_case(trimmed, "jdbc:redis://")
                .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "redis://"))
                .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "rediss://"));
            if let Some(rest) = rest {
                parse_postgres_url(rest, &mut parsed);
                if strip_prefix_ignore_ascii_case(trimmed, "rediss://").is_some() {
                    parsed.params.insert("ssl".to_string(), "true".to_string());
                    parsed
                        .warnings
                        .push("Redis TLS (rediss://) is not configured automatically".to_string());
                }
            }
        }
        _ => {}
    }
    parsed
}

fn parse_postgres_url(rest: &str, parsed: &mut ParsedJdbcUrl) {
    let (before_query, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = before_query.split_once('/').unwrap_or((before_query, ""));
    let host_port = parse_host_port(authority, &mut parsed.warnings);
    parsed.host = host_port.host;
    parsed.port = host_port.port;

    let path = path.split('/').next().unwrap_or("").trim();
    if !path.is_empty() {
        let database = percent_decode(path);
        let database = database.trim();
        if !database.is_empty() {
            parsed.database = Some(database.to_string());
        }
    }
    if !query.is_empty() {
        parsed.params.extend(parse_query_params(query));
    }
}

fn parse_sqlserver_url(rest: &str, parsed: &mut ParsedJdbcUrl) {
    let mut segments = rest.split(';');
    if let Some(authority_and_path) = segments.next() {
        let (authority, path) = authority_and_path
            .split_once('/')
            .unwrap_or((authority_and_path, ""));
        let host_port = parse_host_port(authority, &mut parsed.warnings);
        parsed.host = host_port.host;
        parsed.port = host_port.port;

        let path = path.split('/').next().unwrap_or("").trim();
        if !path.is_empty() {
            let database = percent_decode(path);
            let database = database.trim();
            if !database.is_empty() {
                parsed.database = Some(database.to_string());
            }
        }
    }

    let mut instance_name: Option<String> = None;
    for segment in segments {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let Some((key, value)) = segment.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        match key.as_str() {
            "servername" if !value.is_empty() => {
                if parsed.host.is_none() {
                    let host = percent_decode(value);
                    let host = host.trim();
                    if !host.is_empty() {
                        parsed.host = Some(host.to_string());
                    }
                }
            }
            "port" | "portnumber" if !value.is_empty() => {
                if parsed.port.is_none() {
                    parsed.port = parse_url_port(value, &mut parsed.warnings);
                }
            }
            "instancename" | "instance" if !value.is_empty() && instance_name.is_none() => {
                let instance = percent_decode(value);
                let instance = instance.trim();
                if !instance.is_empty() {
                    instance_name = Some(instance.to_string());
                }
            }
            _ => {}
        }
        if parsed.database.is_none()
            && matches!(key.as_str(), "databasename" | "database" | "dbname")
            && !value.is_empty()
        {
            let database = percent_decode(value);
            let database = database.trim();
            if !database.is_empty() {
                parsed.database = Some(database.to_string());
            }
        }
        parsed.params.insert(key, value.to_string());
    }
    if let Some(instance) = instance_name
        && let Some(host) = parsed.host.as_mut()
    {
        let suffix = format!("\\{instance}");
        if !host
            .to_ascii_lowercase()
            .contains(&suffix.to_ascii_lowercase())
        {
            host.push_str(&suffix);
        }
    }
}

fn parse_query_params(query: &str) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key).trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let value = percent_decode(value).trim().to_string();
        params.insert(key, value);
    }
    params
}

fn parse_host_port(authority: &str, warnings: &mut Vec<String>) -> ParsedHostPort {
    let authority = authority.trim();
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    if authority.is_empty() {
        return ParsedHostPort::default();
    }

    if let Some(rest) = authority.strip_prefix('[')
        && let Some((host, after)) = rest.split_once(']')
    {
        let host = (!host.is_empty()).then(|| host.to_string());
        let port = after
            .strip_prefix(':')
            .and_then(|port| parse_url_port(port, warnings));
        return ParsedHostPort { host, port };
    }
    if authority.matches(':').count() > 1 {
        return ParsedHostPort {
            host: Some(authority.to_string()),
            port: None,
        };
    }

    match authority.split_once(':') {
        Some((host, port_text)) => {
            let host = (!host.is_empty()).then(|| host.to_string());
            if port_text.is_empty() {
                ParsedHostPort { host, port: None }
            } else {
                ParsedHostPort {
                    host,
                    port: parse_url_port(port_text, warnings),
                }
            }
        }
        None => ParsedHostPort {
            host: Some(authority.to_string()),
            port: None,
        },
    }
}

fn parse_url_port(text: &str, warnings: &mut Vec<String>) -> Option<u16> {
    match text.trim().parse::<u16>() {
        Ok(port) if port > 0 => Some(port),
        _ => {
            let port = text.trim();
            warnings.push(format!("Ignored invalid port '{port}' in JDBC URL"));
            None
        }
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
        {
            decoded.push((high << 4) | low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use cbc::Encryptor;
    use cbc::cipher::BlockEncryptMut;

    use super::*;

    const TEST_IV: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];

    fn encrypt_with_key(plaintext: &str, key: &[u8; 16], iv: [u8; 16]) -> Vec<u8> {
        let bytes = plaintext.as_bytes();
        let padded_length = (bytes.len() / 16 + 1) * 16;
        let mut buffer = vec![0u8; padded_length];
        buffer[..bytes.len()].copy_from_slice(bytes);
        let encrypted = Encryptor::<Aes128>::new_from_slices(key, &iv)
            .unwrap()
            .encrypt_padded_mut::<Pkcs7>(&mut buffer, bytes.len())
            .unwrap()
            .to_vec();
        let mut result = Vec::with_capacity(16 + encrypted.len());
        result.extend_from_slice(&iv);
        result.extend_from_slice(&encrypted);
        result
    }

    fn encrypt_credentials(json: &str) -> Vec<u8> {
        encrypt_with_key(json, &DBEAVER_CE_KEY, TEST_IV)
    }

    struct TestZipEntry<'a> {
        name: &'a str,
        data: &'a [u8],
        method: u16,
        declared_uncompressed: Option<u32>,
    }

    impl<'a> TestZipEntry<'a> {
        fn stored(name: &'a str, data: &'a [u8]) -> Self {
            Self {
                name,
                data,
                method: 0,
                declared_uncompressed: None,
            }
        }

        fn deflated(name: &'a str, data: &'a [u8]) -> Self {
            Self {
                name,
                data,
                method: 8,
                declared_uncompressed: None,
            }
        }

        fn with_declared_uncompressed(mut self, size: u32) -> Self {
            self.declared_uncompressed = Some(size);
            self
        }
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        crc.sum()
    }

    fn build_zip(entries: &[TestZipEntry<'_>]) -> Vec<u8> {
        let mut archive = Vec::new();
        let mut central_directory = Vec::new();

        for entry in entries {
            let name = entry.name.as_bytes();
            let name_length = u16::try_from(name.len()).unwrap();
            let crc = crc32(entry.data);
            let (method, compressed) = match entry.method {
                0 => (0u16, entry.data.to_vec()),
                8 => {
                    let mut encoder = flate2::write::DeflateEncoder::new(
                        Vec::new(),
                        flate2::Compression::default(),
                    );
                    encoder.write_all(entry.data).unwrap();
                    (8u16, encoder.finish().unwrap())
                }
                other => (other, entry.data.to_vec()),
            };
            let actual_uncompressed = u32::try_from(entry.data.len()).unwrap();
            let declared_uncompressed = entry.declared_uncompressed.unwrap_or(actual_uncompressed);
            let compressed_size = u32::try_from(compressed.len()).unwrap();
            let local_offset = u32::try_from(archive.len()).unwrap();

            archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            archive.extend_from_slice(&20u16.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&method.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&crc.to_le_bytes());
            archive.extend_from_slice(&compressed_size.to_le_bytes());
            archive.extend_from_slice(&actual_uncompressed.to_le_bytes());
            archive.extend_from_slice(&name_length.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(name);
            archive.extend_from_slice(&compressed);

            central_directory.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central_directory.extend_from_slice(&20u16.to_le_bytes());
            central_directory.extend_from_slice(&20u16.to_le_bytes());
            central_directory.extend_from_slice(&0u16.to_le_bytes());
            central_directory.extend_from_slice(&method.to_le_bytes());
            central_directory.extend_from_slice(&0u16.to_le_bytes());
            central_directory.extend_from_slice(&0u16.to_le_bytes());
            central_directory.extend_from_slice(&crc.to_le_bytes());
            central_directory.extend_from_slice(&compressed_size.to_le_bytes());
            central_directory.extend_from_slice(&declared_uncompressed.to_le_bytes());
            central_directory.extend_from_slice(&name_length.to_le_bytes());
            central_directory.extend_from_slice(&0u16.to_le_bytes());
            central_directory.extend_from_slice(&0u16.to_le_bytes());
            central_directory.extend_from_slice(&0u16.to_le_bytes());
            central_directory.extend_from_slice(&0u16.to_le_bytes());
            central_directory.extend_from_slice(&0u32.to_le_bytes());
            central_directory.extend_from_slice(&local_offset.to_le_bytes());
            central_directory.extend_from_slice(name);
        }

        let central_offset = u32::try_from(archive.len()).unwrap();
        let central_size = u32::try_from(central_directory.len()).unwrap();
        archive.extend_from_slice(&central_directory);

        let count = u16::try_from(entries.len()).unwrap();
        archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&count.to_le_bytes());
        archive.extend_from_slice(&count.to_le_bytes());
        archive.extend_from_slice(&central_size.to_le_bytes());
        archive.extend_from_slice(&central_offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive
    }

    fn imported<'a>(report: &'a ImportReport, source_id: &str) -> &'a ImportedConnection {
        report
            .imported
            .iter()
            .find(|connection| connection.source_id == source_id)
            .unwrap_or_else(|| panic!("missing imported connection '{source_id}'"))
    }

    fn write_project(project_dir: &Path, data_sources: &str, credentials: Option<&str>) {
        let dbeaver_dir = project_dir.join(".dbeaver");
        fs::create_dir_all(&dbeaver_dir).unwrap();
        fs::write(dbeaver_dir.join(DATA_SOURCES_FILE), data_sources).unwrap();
        if let Some(credentials) = credentials {
            fs::write(
                dbeaver_dir.join(CREDENTIALS_FILE),
                encrypt_credentials(credentials),
            )
            .unwrap();
        }
    }

    #[test]
    fn decrypts_credentials_and_rejects_invalid_inputs() {
        let json = r##"{
            "pg-1": { "#connection": { "user": "app", "password": "s3cret" } },
            "direct-1": { "user": "direct", "password": "pw" }
        }"##;
        let encrypted = encrypt_credentials(json);
        let credentials = decrypt_credentials_config(&encrypted).unwrap();
        assert_eq!(
            credentials.get("pg-1"),
            Some(&DBeaverCredential {
                user: Some("app".to_string()),
                password: Some("s3cret".to_string()),
            })
        );
        assert_eq!(
            credentials.get("direct-1"),
            Some(&DBeaverCredential {
                user: Some("direct".to_string()),
                password: Some("pw".to_string()),
            })
        );

        assert!(decrypt_credentials_config(&[0u8; 31]).is_err());
        assert!(decrypt_credentials_config(&[0u8; 33]).is_err());

        let wrong_key = encrypt_with_key(json, &[0x42; 16], TEST_IV);
        assert!(decrypt_credentials_config(&wrong_key).is_err());

        let mut corrupted = encrypted;
        corrupted[16..].fill(0);
        assert!(decrypt_credentials_config(&corrupted).is_err());

        let invalid_json = encrypt_credentials("not valid json");
        assert!(decrypt_credentials_config(&invalid_json).is_err());
    }

    #[test]
    fn imports_dbp_archive_with_postgres_mssql_and_skips_unsupported() {
        let data_sources = r##"{
          "connections": {
            "pg-1": {
              "provider": "postgresql",
              "driver": "postgres-jdbc",
              "name": "Analytics",
              "read-only": false,
              "configuration": {
                "host": "pg.internal",
                "port": "5432",
                "database": "analytics",
                "url": "jdbc:postgresql://pg.internal:5432/analytics",
                "type": "prod",
                "properties": { "ssl": "true" }
              }
            },
            "ms-1": {
              "provider": "sqlserver",
              "driver": "mssql-jdbc",
              "name": "Warehouse",
              "configuration": {
                "host": "sql.internal",
                "port": 1433,
                "database": "dw",
                "url": "jdbc:sqlserver://sql.internal:1433;databaseName=dw;encrypt=true;trustServerCertificate=true",
                "type": "test"
              }
            },
            "mysql-1": {
              "provider": "mysql",
              "driver": "mysql8",
              "name": "Legacy MySQL",
              "configuration": { "host": "mysql.internal", "port": "3306" }
            },
            "sqlite-1": {
              "provider": "sqlite",
              "driver": "sqlite_jdbc",
              "name": "Local SQLite",
              "configuration": { "url": "jdbc:sqlite:/tmp/test.db" }
            }
          }
        }"##;
        let credentials = r##"{
          "pg-1": { "#connection": { "user": "pg_user", "password": "pg-secret" } },
          "ms-1": { "#connection": { "user": "sa", "password": "Sql-Pass!" } }
        }"##;
        let encrypted_credentials = encrypt_credentials(credentials);
        let archive = build_zip(&[
            TestZipEntry::deflated(
                "General/.dbeaver/data-sources.json",
                data_sources.as_bytes(),
            ),
            TestZipEntry::stored(
                "General/.dbeaver/credentials-config.json",
                &encrypted_credentials,
            ),
            TestZipEntry::stored("General/README.txt", b"hello"),
        ]);

        let report = import_from_dbp_bytes(&archive, "backup.dbp").unwrap();
        assert_eq!(report.source_label, "backup.dbp");
        assert!(report.credentials_warning.is_none());
        assert_eq!(report.imported.len(), 2);
        assert_eq!(report.skipped.len(), 2);

        let warehouse = &report.imported[0];
        assert_eq!(warehouse.profile.name, "Warehouse");
        assert_eq!(warehouse.source_id, "ms-1");
        assert_eq!(warehouse.profile.kind, ServiceKind::Mssql);
        assert_eq!(warehouse.profile.environment, Environment::Test);
        assert!(!warehouse.profile.read_only);
        assert_eq!(warehouse.profile.host, "sql.internal");
        assert_eq!(warehouse.profile.port, Some(1433));
        assert_eq!(warehouse.profile.database.as_deref(), Some("dw"));
        assert_eq!(warehouse.profile.tls, TlsMode::Require);
        assert_eq!(warehouse.secret.as_deref(), Some("Sql-Pass!"));
        assert!(warehouse.has_password);
        assert!(warehouse.warnings.is_empty());
        assert!(warehouse.profile.validate().is_ok());
        match &warehouse.profile.auth {
            AuthMethod::Credentials {
                username,
                secret_key,
            } => {
                assert_eq!(username, "sa");
                assert_eq!(secret_key, &SecretKey::for_profile(warehouse.profile.id));
            }
            other => panic!("expected credentials auth, got {other:?}"),
        }

        let analytics = &report.imported[1];
        assert_eq!(analytics.profile.name, "Analytics");
        assert_eq!(analytics.source_id, "pg-1");
        assert_eq!(analytics.profile.kind, ServiceKind::Postgres);
        assert_eq!(analytics.profile.environment, Environment::Prod);
        assert!(
            analytics.profile.read_only,
            "Prod connections must always be read-only"
        );
        assert_eq!(analytics.profile.host, "pg.internal");
        assert_eq!(analytics.profile.port, Some(5432));
        assert_eq!(analytics.profile.database.as_deref(), Some("analytics"));
        assert_eq!(analytics.profile.tls, TlsMode::VerifyFull);
        assert_eq!(analytics.secret.as_deref(), Some("pg-secret"));
        assert!(analytics.has_password);
        assert!(analytics.warnings.is_empty());
        assert!(analytics.profile.validate().is_ok());
        match &analytics.profile.auth {
            AuthMethod::Credentials {
                username,
                secret_key,
            } => {
                assert_eq!(username, "pg_user");
                assert_eq!(secret_key, &SecretKey::for_profile(analytics.profile.id));
            }
            other => panic!("expected credentials auth, got {other:?}"),
        }

        assert_eq!(report.skipped[0].name, "Legacy MySQL");
        assert_eq!(report.skipped[0].driver, "mysql8");
        assert_eq!(
            report.skipped[0].reason,
            "Unsupported database type in Kestrel"
        );
        assert_eq!(report.skipped[1].name, "Local SQLite");
        assert_eq!(report.skipped[1].driver, "sqlite_jdbc");
        assert_eq!(
            report.skipped[1].reason,
            "Unsupported database type in Kestrel"
        );
    }

    #[test]
    fn wrong_key_credentials_import_without_passwords_and_warn() {
        let data_sources = r##"{
          "connections": {
            "pg": {
              "provider": "postgresql",
              "name": "PG",
              "configuration": { "host": "pg.internal", "port": "5432", "database": "app" }
            },
            "ms": {
              "provider": "sqlserver",
              "name": "MS",
              "configuration": { "host": "ms.internal", "port": "1433" }
            }
          }
        }"##;
        let credentials = r##"{
          "pg": { "#connection": { "user": "app", "password": "hidden" } },
          "ms": { "#connection": { "user": "sa", "password": "hidden" } }
        }"##;
        let wrong_key_credentials = encrypt_with_key(credentials, &[0x11; 16], TEST_IV);
        let archive = build_zip(&[
            TestZipEntry::stored(".dbeaver/data-sources.json", data_sources.as_bytes()),
            TestZipEntry::stored(".dbeaver/credentials-config.json", &wrong_key_credentials),
        ]);

        let report = import_from_dbp_bytes(&archive, "pro.dbp").unwrap();
        assert_eq!(report.imported.len(), 2);
        let warning = report
            .credentials_warning
            .expect("credential decryption failure must set credentials_warning");
        assert!(warning.contains("credentials"), "{warning}");
        assert!(warning.contains("without passwords"), "{warning}");

        for connection in &report.imported {
            assert!(connection.secret.is_none());
            assert!(!connection.has_password);
            assert!(
                connection
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("password")),
                "missing password should be reported per connection"
            );
            assert!(matches!(
                connection.profile.auth,
                AuthMethod::Credentials { .. }
            ));
        }
    }

    #[test]
    fn jdbc_url_fallback_parses_postgres_and_mssql() {
        let data_sources = r##"{
          "connections": {
            "pg-url": {
              "provider": "postgresql",
              "driver": "postgres-jdbc",
              "name": "URL Postgres",
              "configuration": {
                "url": "jdbc:postgresql://pg.example.com:6543/orders%20db?ssl=true"
              }
            },
            "ms-url": {
              "provider": "sqlserver",
              "driver": "mssql-jdbc",
              "name": "URL MSSQL",
              "configuration": {
                "url": "jdbc:sqlserver://sql.example.com:1444;databaseName=erp;integratedSecurity=true;encrypt=true;trustServerCertificate=true",
                "type": "qa"
              }
            },
            "ms-partial": {
              "provider": "mssql",
              "driver": "mssql-jdbc",
              "name": "Partial MSSQL",
              "configuration": {
                "host": "configured.host",
                "url": "jdbc:sqlserver://url.host:1555/db_from_path;integratedSecurity=false;encrypt=false",
                "user": "config_user"
              }
            }
          }
        }"##;
        let credentials = r##"{
          "pg-url": { "#connection": { "user": "reader", "password": "reader-pass" } }
        }"##;
        let encrypted_credentials = encrypt_credentials(credentials);
        let archive = build_zip(&[
            TestZipEntry::stored(".dbeaver/data-sources.json", data_sources.as_bytes()),
            TestZipEntry::stored(".dbeaver/credentials-config.json", &encrypted_credentials),
        ]);

        let report = import_from_dbp_bytes(&archive, "urls.dbp").unwrap();
        assert_eq!(report.imported.len(), 3);
        assert!(report.skipped.is_empty());

        let pg = imported(&report, "pg-url");
        assert_eq!(pg.profile.kind, ServiceKind::Postgres);
        assert_eq!(pg.profile.environment, Environment::Dev);
        assert_eq!(pg.profile.host, "pg.example.com");
        assert_eq!(pg.profile.port, Some(6543));
        assert_eq!(pg.profile.database.as_deref(), Some("orders db"));
        assert_eq!(pg.profile.tls, TlsMode::VerifyFull);
        assert_eq!(pg.secret.as_deref(), Some("reader-pass"));
        assert!(pg.has_password);
        assert!(pg.profile.validate().is_ok());

        let ms = imported(&report, "ms-url");
        assert_eq!(ms.profile.kind, ServiceKind::Mssql);
        assert_eq!(ms.profile.environment, Environment::Test);
        assert_eq!(ms.profile.host, "sql.example.com");
        assert_eq!(ms.profile.port, Some(1444));
        assert_eq!(ms.profile.database.as_deref(), Some("erp"));
        assert_eq!(ms.profile.auth, AuthMethod::WindowsAuth);
        assert_eq!(ms.profile.tls, TlsMode::Require);
        assert!(ms.secret.is_none());
        assert!(!ms.has_password);
        assert!(ms.warnings.is_empty());
        assert!(ms.profile.validate().is_ok());

        let partial = imported(&report, "ms-partial");
        assert_eq!(partial.profile.kind, ServiceKind::Mssql);
        assert_eq!(partial.profile.host, "configured.host");
        assert_eq!(partial.profile.port, Some(1555));
        assert_eq!(partial.profile.database.as_deref(), Some("db_from_path"));
        assert_eq!(partial.profile.tls, TlsMode::Disable);
        assert!(partial.secret.is_none());
        assert!(!partial.has_password);
        assert!(
            partial
                .warnings
                .iter()
                .any(|warning| warning.contains("password"))
        );
        match &partial.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "config_user"),
            other => panic!("expected credentials auth, got {other:?}"),
        }
    }

    #[test]
    fn local_workspace_scan_finds_root_and_multiple_projects() {
        let workspace = tempfile::tempdir().unwrap();

        write_project(
            workspace.path(),
            r##"{
              "connections": {
                "root-redis": {
                  "provider": "redis",
                  "driver": "redis-jdbc",
                  "name": "Root Cache",
                  "configuration": { "host": "cache.local" }
                }
              }
            }"##,
            Some(r##"{ "root-redis": { "#connection": { "password": "redis-secret" } } }"##),
        );
        write_project(
            &workspace.path().join("General"),
            r##"{
              "connections": {
                "general-pg": {
                  "provider": "postgresql",
                  "driver": "postgres-jdbc",
                  "name": "General DB",
                  "configuration": {
                    "host": "general.db",
                    "port": "5432",
                    "database": "general",
                    "type": "test"
                  }
                }
              }
            }"##,
            Some(
                r##"{ "general-pg": { "#connection": { "user": "general_user", "password": "general-pass" } } }"##,
            ),
        );
        write_project(
            &workspace.path().join("TeamProject"),
            r##"{
              "connections": {
                "team-ms": {
                  "provider": "sqlserver",
                  "driver": "mssql-jdbc",
                  "name": "Team SQL",
                  "configuration": {
                    "host": "team.sql",
                    "port": 1433,
                    "database": "team",
                    "type": "prod",
                    "auth-properties": { "integratedSecurity": "true" }
                  }
                }
              }
            }"##,
            None,
        );
        fs::create_dir_all(workspace.path().join("EmptyProject")).unwrap();
        fs::create_dir_all(workspace.path().join("TeamProject").join("nested")).unwrap();

        let report = import_from_workspace_dir(workspace.path()).unwrap();
        assert_eq!(report.imported.len(), 3);
        assert!(report.skipped.is_empty());
        assert!(report.credentials_warning.is_none());
        assert!(report.source_label.starts_with("DBeaver workspace"));
        assert_eq!(report.imported[0].source_id, "root-redis");
        assert_eq!(report.imported[1].source_id, "general-pg");
        assert_eq!(report.imported[2].source_id, "team-ms");

        let redis = imported(&report, "root-redis");
        assert_eq!(redis.profile.kind, ServiceKind::Redis);
        assert_eq!(redis.profile.port, Some(6379));
        assert_eq!(redis.secret.as_deref(), Some("redis-secret"));
        assert!(redis.has_password);
        assert!(redis.warnings.is_empty());
        assert!(redis.profile.validate().is_ok());
        match &redis.profile.auth {
            AuthMethod::Credentials { username, .. } => assert!(username.is_empty()),
            other => panic!("expected credentials auth, got {other:?}"),
        }

        let general = imported(&report, "general-pg");
        assert_eq!(general.profile.name, "General DB");
        assert_eq!(general.profile.environment, Environment::Test);
        assert_eq!(general.secret.as_deref(), Some("general-pass"));
        assert!(general.has_password);
        assert!(general.profile.validate().is_ok());

        let team = imported(&report, "team-ms");
        assert_eq!(team.profile.kind, ServiceKind::Mssql);
        assert_eq!(team.profile.environment, Environment::Prod);
        assert!(team.profile.read_only);
        assert_eq!(team.profile.auth, AuthMethod::WindowsAuth);
        assert!(team.secret.is_none());
        assert!(!team.has_password);
        assert!(team.warnings.is_empty());
        assert!(team.profile.validate().is_ok());
    }

    #[test]
    fn workspace_import_errors_are_helpful_invalid_config() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-workspace");
        let error = import_from_workspace_dir(&missing).unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains(".dbp"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }

        let empty = tempfile::tempdir().unwrap();
        let error = import_from_workspace_dir(empty.path()).unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("data-sources.json"), "{message}");
                assert!(message.contains(".dbp"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }

        let workspace = tempfile::tempdir().unwrap();
        write_project(workspace.path(), r##"{ "connections": {} }"##, None);
        let report = import_from_workspace_dir(workspace.path()).unwrap();
        assert!(report.imported.is_empty());
    }

    #[test]
    fn normalizes_backslash_entries_and_pairs_project_paths() {
        let data_sources = r##"{
          "connections": {
            "win-pg": {
              "provider": "postgresql",
              "driver": "postgres-jdbc",
              "name": "Windows Export",
              "configuration": { "host": "win.pg", "port": "5432" }
            }
          }
        }"##;
        let credentials = r##"{
          "win-pg": { "#connection": { "user": "win_user", "password": "win-pass" } }
        }"##;
        let encrypted_credentials = encrypt_credentials(credentials);
        let archive = build_zip(&[
            TestZipEntry::stored(
                r"ProjectA\.dbeaver\data-sources.json",
                data_sources.as_bytes(),
            ),
            TestZipEntry::stored(
                "./ProjectA/.dbeaver/credentials-config.json",
                &encrypted_credentials,
            ),
        ]);

        let report = import_from_dbp_bytes(&archive, "windows.dbp").unwrap();
        assert_eq!(report.imported.len(), 1);
        let pg = imported(&report, "win-pg");
        assert_eq!(pg.secret.as_deref(), Some("win-pass"));
        assert!(pg.has_password);
        assert!(pg.warnings.is_empty());
    }

    #[test]
    fn rejects_archives_without_data_sources_or_with_bad_structure() {
        let archive = build_zip(&[TestZipEntry::stored("README.txt", b"not a DBeaver archive")]);
        let error = import_from_dbp_bytes(&archive, "bad.dbp").unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("data-sources.json"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }

        let error = import_from_dbp_bytes(b"definitely not a zip file", "bad.dbp").unwrap_err();
        assert!(matches!(error, CoreError::InvalidConfig(_)));

        let malformed_json = build_zip(&[TestZipEntry::stored(
            ".dbeaver/data-sources.json",
            b"{ not json",
        )]);
        let error = import_from_dbp_bytes(&malformed_json, "bad.dbp").unwrap_err();
        assert!(matches!(error, CoreError::InvalidConfig(_)));

        let unsupported_method = build_zip(&[TestZipEntry {
            name: ".dbeaver/data-sources.json",
            data: b"{}",
            method: 99,
            declared_uncompressed: None,
        }]);
        let error = import_from_dbp_bytes(&unsupported_method, "bad.dbp").unwrap_err();
        assert!(matches!(error, CoreError::InvalidConfig(_)));
    }

    #[test]
    fn rejects_oversized_entries_and_deflate_zip_bombs() {
        let oversized = build_zip(&[TestZipEntry::stored(".dbeaver/data-sources.json", b"{}")
            .with_declared_uncompressed(u32::try_from(MAX_ENTRY_SIZE).unwrap() + 1)]);
        let error = import_from_dbp_bytes(&oversized, "oversized.dbp").unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("safety limit"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }

        let bomb_data = vec![0u8; usize::try_from(MAX_ENTRY_SIZE).unwrap() + 1];
        let bomb = build_zip(&[
            TestZipEntry::deflated(".dbeaver/data-sources.json", &bomb_data)
                .with_declared_uncompressed(16),
        ]);
        let error = import_from_dbp_bytes(&bomb, "bomb.dbp").unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("safety limit"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }
    }

    #[test]
    fn invalid_port_falls_back_to_default_and_warns() {
        let data_sources = r##"{
          "connections": {
            "pg-bad-port": {
              "provider": "postgresql",
              "name": "Bad Port",
              "configuration": { "host": "pg.internal", "port": "not-a-number" }
            }
          }
        }"##;
        let archive = build_zip(&[TestZipEntry::stored(
            ".dbeaver/data-sources.json",
            data_sources.as_bytes(),
        )]);
        let report = import_from_dbp_bytes(&archive, "ports.dbp").unwrap();
        let pg = imported(&report, "pg-bad-port");
        assert_eq!(pg.profile.port, Some(5432));
        assert!(
            pg.warnings
                .iter()
                .any(|warning| warning.contains("invalid port")),
            "{:?}",
            pg.warnings
        );
        assert!(
            pg.warnings
                .iter()
                .any(|warning| warning.contains("password")),
            "{:?}",
            pg.warnings
        );
    }

    #[test]
    fn sqlserver_auth_model_maps_windows_and_skips_unsupported() {
        let data_sources = r##"{
          "connections": {
            "ms-win": {
              "provider": "sqlserver",
              "driver": "mssql-jdbc",
              "name": "Windows Auth",
              "configuration": {
                "host": "win.sql",
                "port": 1433,
                "type": "prod",
                "auth-model": "sqlserver_windows"
              }
            },
            "ms-ad": {
              "provider": "sqlserver",
              "driver": "mssql-jdbc",
              "name": "AD Auth",
              "configuration": {
                "host": "ad.sql",
                "auth-model": "sqlserver_ad_interactive"
              }
            }
          }
        }"##;
        let archive = build_zip(&[TestZipEntry::stored(
            ".dbeaver/data-sources.json",
            data_sources.as_bytes(),
        )]);

        let report = import_from_dbp_bytes(&archive, "auth.dbp").unwrap();
        assert_eq!(report.imported.len(), 1);
        let windows = imported(&report, "ms-win");
        assert_eq!(windows.profile.auth, AuthMethod::WindowsAuth);
        assert!(windows.secret.is_none());
        assert!(!windows.has_password);
        assert!(windows.profile.validate().is_ok());

        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].name, "AD Auth");
        assert_eq!(
            report.skipped[0].reason,
            "Unsupported SQL Server authentication model: sqlserver_ad_interactive"
        );
    }

    #[test]
    fn custom_types_ssl_handlers_ssh_tunnels_and_rediss_are_handled() {
        let data_sources = r##"{
          "connection-types": {
            "custom-prod": { "name": "Production EU" },
            "custom-unknown": { "name": "Team DB" }
          },
          "connections": {
            "pg-prod-custom": {
              "provider": "postgresql",
              "driver": "postgres-jdbc",
              "name": "Custom Prod",
              "configuration": {
                "host": "pg.prod",
                "port": "5432",
                "type": "custom-prod",
                "handlers": {
                  "postgre_ssl": {
                    "type": "ssl",
                    "enabled": true,
                    "properties": { "sslMode": "verify-full" }
                  }
                }
              }
            },
            "pg-unknown": {
              "provider": "postgresql",
              "driver": "postgres-jdbc",
              "name": "Unknown Type",
              "configuration": {
                "host": "pg.unknown",
                "port": "5432",
                "type": "custom-unknown",
                "handlers": {
                  "ssh_tunnel": {
                    "type": "ssh",
                    "enabled": true,
                    "properties": {}
                  }
                }
              }
            },
            "redis-rediss": {
              "provider": "redis",
              "driver": "redis-jdbc",
              "name": "Redis TLS",
              "configuration": {
                "url": "rediss://cache.internal:6379/0"
              }
            }
          }
        }"##;
        let archive = build_zip(&[TestZipEntry::stored(
            ".dbeaver/data-sources.json",
            data_sources.as_bytes(),
        )]);

        let report = import_from_dbp_bytes(&archive, "handlers.dbp").unwrap();
        assert_eq!(report.imported.len(), 3);

        let prod = imported(&report, "pg-prod-custom");
        assert_eq!(prod.profile.environment, Environment::Prod);
        assert!(prod.profile.read_only);
        assert_eq!(prod.profile.tls, TlsMode::Require);
        assert!(
            !prod
                .warnings
                .iter()
                .any(|warning| warning.contains("Unrecognized DBeaver connection type")),
            "{:?}",
            prod.warnings
        );

        let unknown = imported(&report, "pg-unknown");
        assert_eq!(unknown.profile.environment, Environment::Dev);
        assert!(unknown.profile.read_only);
        assert!(unknown.warnings.iter().any(|warning| {
            warning
                == "Unrecognized DBeaver connection type 'custom-unknown' — imported read-only for safety"
        }));
        assert!(
            unknown
                .warnings
                .iter()
                .any(|warning| { warning.contains("SSH tunnel / proxy handler is not imported") })
        );

        let redis = imported(&report, "redis-rediss");
        assert!(redis.warnings.iter().any(|warning| {
            warning.contains("Redis TLS (rediss://) is not configured automatically")
        }));
    }

    #[test]
    fn skips_sybase_and_parses_sqlserver_url_properties() {
        let data_sources = r##"{
          "connections": {
            "sybase-1": {
              "provider": "sybase",
              "driver": "sybase_jdbc",
              "name": "ASE",
              "configuration": { "host": "sybase.local", "port": 5000 }
            },
            "sybase-jtds": {
              "provider": "jtds",
              "driver": "jtds",
              "name": "ASE JTDS",
              "configuration": { "url": "jdbc:jtds:sybase://ase.local:5000/db" }
            },
            "ms-url": {
              "provider": "sqlserver",
              "driver": "mssql-jdbc",
              "name": "Named Instance",
              "configuration": {
                "user": "sa",
                "url": "jdbc:sqlserver://;serverName=db.local;port=1433;instanceName=SQLEXPRESS;databaseName=app"
              }
            },
            "ms-url-existing-instance": {
              "provider": "sqlserver",
              "driver": "mssql-jdbc",
              "name": "Port Number",
              "configuration": {
                "user": "sa",
                "url": "jdbc:sqlserver://sql.local\\INST;portNumber=1444;instance=INST;databaseName=erp"
              }
            }
          }
        }"##;
        let archive = build_zip(&[TestZipEntry::stored(
            ".dbeaver/data-sources.json",
            data_sources.as_bytes(),
        )]);

        let report = import_from_dbp_bytes(&archive, "mssql.dbp").unwrap();
        assert_eq!(report.imported.len(), 2);
        assert_eq!(report.skipped.len(), 2);
        for skipped in &report.skipped {
            assert_eq!(skipped.reason, UNSUPPORTED_DATABASE_REASON);
        }

        let named = imported(&report, "ms-url");
        assert_eq!(named.profile.host, r"db.local\SQLEXPRESS");
        assert_eq!(named.profile.port, Some(1433));
        assert_eq!(named.profile.database.as_deref(), Some("app"));
        assert!(named.profile.validate().is_ok());

        let existing = imported(&report, "ms-url-existing-instance");
        assert_eq!(existing.profile.host, r"sql.local\INST");
        assert_eq!(existing.profile.port, Some(1444));
        assert_eq!(existing.profile.database.as_deref(), Some("erp"));
        assert!(existing.profile.validate().is_ok());
    }

    #[test]
    fn debug_output_redacts_password_and_secret() {
        let credential = DBeaverCredential {
            user: Some("app".to_string()),
            password: Some("super-secret".to_string()),
        };
        let debug = format!("{credential:?}");
        assert!(debug.contains("password: \"[REDACTED]\""), "{debug}");
        assert!(!debug.contains("super-secret"), "{debug}");

        let no_password = DBeaverCredential::default();
        assert!(format!("{no_password:?}").contains("password: None"));

        let profile_id = Uuid::new_v4();
        let mut profile = ConnectionProfile::new(
            "PG",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(profile_id),
            },
        );
        profile.id = profile_id;
        let connection = ImportedConnection {
            profile,
            secret: Some("top-secret".to_string()),
            source_id: "pg".to_string(),
            has_password: true,
            warnings: Vec::new(),
        };
        let debug = format!("{connection:?}");
        assert!(debug.contains("secret: Some(\"[REDACTED]\")"), "{debug}");
        assert!(!debug.contains("top-secret"), "{debug}");
    }

    #[test]
    fn large_unrelated_zip_entry_does_not_reject_archive() {
        let data_sources = r##"{
          "connections": {
            "pg": {
              "provider": "postgresql",
              "driver": "postgres-jdbc",
              "name": "PG",
              "configuration": { "host": "pg.internal", "port": "5432", "user": "app" }
            }
          }
        }"##;
        let archive = build_zip(&[
            TestZipEntry::stored(".dbeaver/data-sources.json", data_sources.as_bytes()),
            TestZipEntry::stored("scripts/huge.sql", b"-- large asset")
                .with_declared_uncompressed(u32::try_from(MAX_ENTRY_SIZE).unwrap() + 1),
        ]);

        let report = import_from_dbp_bytes(&archive, "large-asset.dbp").unwrap();
        assert_eq!(report.imported.len(), 1);
    }

    #[test]
    fn imports_acme_mongodb_prod_fixture_without_leaking_secret() {
        let data_sources = r##"{
          "connections": {
            "acme-mongo-prod": {
              "provider": "mongodb",
              "driver": "mongodb_jdbc",
              "name": "ACME_MONGO_PROD",
              "configuration": {
                "type": "prod",
                "host": "ignored.example.net",
                "port": 1234,
                "url": "mongodb+srv://acme_app:acme-url-secret@acme-prod.mongodb.net/acme?retryWrites=true"
              }
            }
          }
        }"##;
        let archive = build_zip(&[TestZipEntry::stored(
            ".dbeaver/data-sources.json",
            data_sources.as_bytes(),
        )]);

        let report = import_from_dbp_bytes(&archive, "acme.dbp").unwrap();
        assert_eq!(report.imported.len(), 1);
        let mongo = imported(&report, "acme-mongo-prod");
        assert_eq!(mongo.profile.name, "ACME_MONGO_PROD");
        assert_eq!(mongo.profile.kind, ServiceKind::MongoDb);
        assert_eq!(mongo.profile.environment, Environment::Prod);
        assert!(mongo.profile.read_only);
        assert_eq!(
            mongo.profile.host,
            "mongodb+srv://acme-prod.mongodb.net/acme?retryWrites=true"
        );
        assert_eq!(mongo.profile.port, None);
        assert_eq!(mongo.profile.database.as_deref(), Some("acme"));
        assert_eq!(mongo.profile.auth_source, None);
        assert_eq!(mongo.profile.tls, TlsMode::VerifyFull);
        assert!(mongo.profile.validate().is_ok());
        assert_eq!(mongo.secret.as_deref(), Some("acme-url-secret"));
        assert!(mongo.has_password);
        match &mongo.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "acme_app"),
            other => panic!("expected credentials auth, got {other:?}"),
        }
        let serialized = serde_json::to_string(&mongo.profile).unwrap();
        assert!(!serialized.contains("acme-url-secret"), "{serialized}");
    }

    #[test]
    fn maps_mongodb_plain_url_replica_mode_tls_and_skips_unsupported_auth() {
        let data_sources = r##"{
          "connections": {
            "mongo-config": {
              "provider": "mongodb",
              "driver": "mongodb_jdbc",
              "name": "Mongo Plain",
              "configuration": {
                "host": "cfg.internal",
                "port": 27019,
                "database": "cfgdb",
                "url": "mongodb://url.internal:27018/urldb",
                "properties": { "ssl": false }
              }
            },
            "mongo-replica": {
              "provider": "mongodb",
              "driver": "mongodb_jdbc",
              "name": "Mongo Replica",
              "configuration": {
                "host": "cfg.internal",
                "port": 1234,
                "url": "mongodb://h1:27017,h2:27018/app?replicaSet=rs0&tls=true"
              }
            },
            "mongo-ca": {
              "provider": "mongodb",
              "driver": "mongodb_jdbc",
              "name": "Mongo CA",
              "configuration": {
                "url": "mongodb://ca.internal/app?tlsCAFile=%2Fetc%2Fca.pem&authSource=admin"
              }
            },
            "mongo-bad-mech": {
              "provider": "mongodb",
              "driver": "mongodb_jdbc",
              "name": "Mongo AWS",
              "configuration": {
                "url": "mongodb://aws.internal/app?authMechanism=MONGODB-AWS"
              }
            }
          }
        }"##;
        let archive = build_zip(&[TestZipEntry::stored(
            ".dbeaver/data-sources.json",
            data_sources.as_bytes(),
        )]);

        let report = import_from_dbp_bytes(&archive, "mongo.dbp").unwrap();
        assert_eq!(report.imported.len(), 3);
        assert_eq!(report.skipped.len(), 1);
        assert!(
            report.skipped[0]
                .reason
                .contains("Unsupported MongoDB authentication mechanism"),
            "{}",
            report.skipped[0].reason
        );

        let plain = imported(&report, "mongo-config");
        assert_eq!(plain.profile.host, "cfg.internal");
        assert_eq!(plain.profile.port, Some(27019));
        assert_eq!(plain.profile.database.as_deref(), Some("cfgdb"));
        assert_eq!(plain.profile.tls, TlsMode::Disable);
        assert!(plain.profile.validate().is_ok());
        assert!(
            plain
                .warnings
                .iter()
                .any(|warning| warning.to_ascii_lowercase().contains("username"))
        );

        let replica = imported(&report, "mongo-replica");
        assert_eq!(
            replica.profile.host,
            "mongodb://h1:27017,h2:27018/app?replicaSet=rs0&tls=true"
        );
        assert_eq!(replica.profile.port, None);
        assert_eq!(replica.profile.database.as_deref(), Some("app"));
        assert_eq!(replica.profile.tls, TlsMode::VerifyFull);
        assert!(replica.profile.validate().is_ok());

        let ca = imported(&report, "mongo-ca");
        assert_eq!(
            ca.profile.host,
            "mongodb://ca.internal/app?tlsCAFile=%2Fetc%2Fca.pem&authSource=admin"
        );
        assert_eq!(ca.profile.port, None);
        assert_eq!(ca.profile.auth_source.as_deref(), Some("admin"));
        assert!(ca.profile.validate().is_ok());
    }

    #[test]
    fn plain_host_mongo_url_keeps_database_auth_source_fallback() {
        let data_sources = r##"{
          "connections": {
            "mongo-plain-user": {
              "provider": "mongodb",
              "driver": "mongodb_jdbc",
              "name": "Mongo Plain User",
              "configuration": {
                "url": "mongodb://app:secret@plain.internal:27017/mydb"
              }
            }
          }
        }"##;
        let archive = build_zip(&[TestZipEntry::stored(
            ".dbeaver/data-sources.json",
            data_sources.as_bytes(),
        )]);

        let report = import_from_dbp_bytes(&archive, "mongo.dbp").unwrap();
        let mongo = imported(&report, "mongo-plain-user");
        assert_eq!(mongo.profile.host, "plain.internal");
        assert_eq!(mongo.profile.port, Some(27017));
        assert_eq!(mongo.profile.database.as_deref(), Some("mydb"));
        assert_eq!(mongo.profile.auth_source.as_deref(), Some("mydb"));
        assert!(mongo.profile.validate().is_ok());
    }
}

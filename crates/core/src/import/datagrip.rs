//! DataGrip connection importer.
//!
//! Supports three sources:
//!
//! * `dataSources.xml` files (with an optional sibling `dataSources.local.xml`),
//! * clipboard snippets pasted from DataGrip's data sources view (which may contain multiple
//!   top-level `<data-source>` elements without a wrapper), and
//! * local JetBrains configuration directories (`DataGrip<version>/options` and
//!   `DataGrip<version>/projects/*/.idea`).
//!
//! DataGrip never stores database passwords in XML. Passwords live in the OS keychain or in a
//! KeePass database (`c.kdbx`), so imported connections never carry a secret and are marked with
//! a credentials warning.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use roxmltree::{Document, Node};
use uuid::Uuid;

use crate::error::{CoreError, CoreResult};
use crate::import::dbeaver::{
    ParsedJdbcUrl, ParsedMongoUrl, determine_tls_mode, finalize_report, mongo_auth_mechanism_error,
    mongo_tls_mode, mongo_unsupported_auth_reason, non_empty, parse_jdbc_url, parse_mongo_url,
    resolve_mongo_auth_source, truthy,
};
use crate::import::{ImportReport, ImportedConnection, SkippedConnection};
use crate::profile::{
    AuthMethod, ConnectionColor, ConnectionProfile, Environment, SecretKey, ServiceKind, TlsMode,
};

/// Maximum size accepted for a single DataGrip XML file or clipboard snippet.
pub const MAX_XML_BYTES: usize = 16 * 1024 * 1024;
/// Maximum total bytes read across all XML files during a local DataGrip scan.
pub const MAX_TOTAL_XML_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of `dataSources.xml` files scanned from a JetBrains directory.
const MAX_SCANNED_FILES: usize = 64;
const UNSUPPORTED_DATABASE_REASON: &str = "Unsupported database type in Kestrel";
const SSH_WARNING: &str = "SSH tunnel is not imported — configure network access manually";
const CREDENTIALS_WARNING: &str = "DataGrip stores passwords in the OS keychain / KeePass \
    (c.kdbx), not in XML. Connections are imported without passwords — enter passwords in Edit \
    Connection if needed.";
const FALLBACK_HINT: &str =
    "You can also Paste from Clipboard or pick a dataSources.xml file directly.";

/// Raw fields extracted from a `<data-source>` element in `dataSources.xml` or a clipboard
/// snippet, merged with per-user fields from `dataSources.local.xml`.
#[derive(Debug, Clone, Default)]
struct RawDataSource {
    uuid: Option<String>,
    name: Option<String>,
    driver_ref: Option<String>,
    jdbc_driver: Option<String>,
    jdbc_url: Option<String>,
    read_only: bool,
    comment: Option<String>,
    color: Option<String>,
    properties: BTreeMap<String, String>,
    ssh_enabled: bool,
    ssl_config_mode: Option<String>,
    user_name: Option<String>,
    auth_provider: Option<String>,
}

/// Per-user settings stored in `dataSources.local.xml` for a single uuid.
#[derive(Debug, Clone, Default)]
struct LocalDataSource {
    user_name: Option<String>,
    auth_provider: Option<String>,
    read_only: bool,
    color: Option<String>,
    ssh_enabled: bool,
    ssl_config_mode: Option<String>,
}

enum ConnectionOutcome {
    Imported(Box<ImportedConnection>),
    Skipped(SkippedConnection),
}

/// Imports DataGrip connections from raw XML text.
///
/// `local_xml` may contain the contents of `dataSources.local.xml`; matching entries are paired
/// with the main XML by `uuid`.
pub fn import_from_xml_str(
    xml: &str,
    local_xml: Option<&str>,
    source_label: impl Into<String>,
) -> CoreResult<ImportReport> {
    let (sources, warnings) =
        parse_sources_with_local(xml, local_xml, "DataGrip dataSources.local.xml")?;
    let mut report = build_report(source_label.into(), sources);
    for warning in warnings {
        append_warning_message(&mut report.credentials_warning, &warning);
    }
    Ok(report)
}

fn parse_sources_with_local(
    xml: &str,
    local_xml: Option<&str>,
    local_label: &str,
) -> CoreResult<(Vec<RawDataSource>, Vec<String>)> {
    ensure_xml_size(xml, "DataGrip XML input")?;
    let mut sources = parse_base_sources(xml)?;
    let mut warnings = Vec::new();
    if let Some(local_xml) = local_xml.filter(|text| !text.trim().is_empty()) {
        match ensure_xml_size(local_xml, "DataGrip local XML input") {
            Ok(()) => match parse_local_sources(local_xml) {
                Ok(local) => apply_local_sources(&mut sources, &local),
                Err(error) => warnings.push(format!("Ignored {local_label}: {error}")),
            },
            Err(error) => warnings.push(format!("Ignored {local_label}: {error}")),
        }
    }
    Ok((dedupe_sources(sources), warnings))
}

fn ensure_xml_size(xml: &str, label: &str) -> CoreResult<()> {
    if xml.len() > MAX_XML_BYTES {
        return Err(CoreError::InvalidConfig(format!(
            "The {label} is {} bytes, exceeding the {MAX_XML_BYTES} byte safety limit",
            xml.len()
        )));
    }
    Ok(())
}

/// Imports DataGrip connections from a `dataSources.xml` file on disk.
///
/// A sibling `dataSources.local.xml` in the same directory is merged automatically when present.
pub fn import_from_xml_path(path: &Path) -> CoreResult<ImportReport> {
    let (xml, _) = read_capped_xml(path, "DataGrip XML file")?;
    let local_path = path
        .parent()
        .map(|parent| parent.join("dataSources.local.xml"))
        .filter(|candidate| candidate.is_file());
    let mut warnings = Vec::new();
    let local_xml = match &local_path {
        Some(local_path) => match read_capped_xml(local_path, "DataGrip local XML file") {
            Ok((local_xml, _)) => Some(local_xml),
            Err(error) => {
                warnings.push(format!(
                    "Ignored DataGrip dataSources.local.xml '{}': {error}",
                    local_path.display()
                ));
                None
            }
        },
        None => None,
    };
    let local_label = local_path
        .as_ref()
        .map(|local_path| format!("DataGrip dataSources.local.xml '{}'", local_path.display()))
        .unwrap_or_else(|| "DataGrip dataSources.local.xml".to_string());
    let (sources, mut parse_warnings) =
        parse_sources_with_local(&xml, local_xml.as_deref(), &local_label)?;
    warnings.append(&mut parse_warnings);
    let label = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let mut report = build_report(label, sources);
    for warning in warnings {
        append_warning_message(&mut report.credentials_warning, &warning);
    }
    Ok(report)
}

/// Returns the platform-specific JetBrains configuration root candidates.
pub fn local_datagrip_roots() -> Vec<PathBuf> {
    platform_datagrip_roots()
}

#[cfg(target_os = "windows")]
fn platform_datagrip_roots() -> Vec<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .map(|appdata| vec![appdata.join("JetBrains")])
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn platform_datagrip_roots() -> Vec<PathBuf> {
    home_dir()
        .map(|home| {
            vec![
                home.join("Library")
                    .join("Application Support")
                    .join("JetBrains"),
            ]
        })
        .unwrap_or_default()
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn platform_datagrip_roots() -> Vec<PathBuf> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".config")));
    config_dir
        .map(|base| vec![base.join("JetBrains")])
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

/// Imports DataGrip connections from a local JetBrains configuration directory.
///
/// Scans `DataGrip*` subdirectories in descending name order (so the newest DataGrip version
/// wins when the same connection uuid appears in multiple versions). Both
/// `<version>/options/dataSources.xml` and `<version>/projects/*/.idea/dataSources.xml` are
/// considered, each with its sibling `dataSources.local.xml`.
pub fn import_from_jetbrains_dir(jetbrains_dir: &Path) -> CoreResult<ImportReport> {
    if !jetbrains_dir.is_dir() {
        return Err(CoreError::InvalidConfig(format!(
            "No JetBrains configuration directory was found at '{}'. {FALLBACK_HINT}",
            jetbrains_dir.display()
        )));
    }

    let mut product_dirs = Vec::new();
    for entry in fs::read_dir(jetbrains_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        if name.to_ascii_lowercase().starts_with("datagrip") {
            product_dirs.push((name, path));
        }
    }
    product_dirs.sort_by(|left, right| right.0.cmp(&left.0));

    let mut candidates = Vec::new();
    for (_, product_dir) in &product_dirs {
        let options_xml = product_dir.join("options").join("dataSources.xml");
        if options_xml.is_file() {
            candidates.push(options_xml);
        }
        let projects_dir = product_dir.join("projects");
        if projects_dir.is_dir() {
            let mut project_xmls = Vec::new();
            for entry in fs::read_dir(&projects_dir)? {
                let entry = entry?;
                let project_dir = entry.path();
                if !project_dir.is_dir() {
                    continue;
                }
                let xml_path = project_dir.join(".idea").join("dataSources.xml");
                if xml_path.is_file() {
                    project_xmls.push(xml_path);
                }
            }
            project_xmls.sort();
            candidates.extend(project_xmls);
        }
    }

    if candidates.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "No DataGrip dataSources.xml files were found in '{}'. {FALLBACK_HINT}",
            jetbrains_dir.display()
        )));
    }

    let mut scan_warnings = Vec::new();
    if candidates.len() > MAX_SCANNED_FILES {
        scan_warnings.push(format!(
            "Found {} DataGrip dataSources.xml files; only the newest {MAX_SCANNED_FILES} were \
             scanned",
            candidates.len()
        ));
    }

    let mut raw_sources = Vec::new();
    let mut total_bytes = 0usize;
    for xml_path in candidates.into_iter().take(MAX_SCANNED_FILES) {
        if exceeds_total_budget(&xml_path, total_bytes) {
            scan_warnings.push(format!(
                "Stopped scanning DataGrip files before '{}': total XML size exceeds the \
                 {MAX_TOTAL_XML_BYTES} byte safety limit",
                xml_path.display()
            ));
            break;
        }
        let (xml, xml_len) = match read_capped_xml(&xml_path, "DataGrip dataSources.xml") {
            Ok(result) => result,
            Err(error) => {
                scan_warnings.push(format!(
                    "Could not read DataGrip dataSources.xml '{}': {error}",
                    xml_path.display()
                ));
                continue;
            }
        };
        if total_bytes.saturating_add(xml_len) > MAX_TOTAL_XML_BYTES {
            scan_warnings.push(format!(
                "Stopped scanning DataGrip files before '{}': total XML size exceeds the \
                 {MAX_TOTAL_XML_BYTES} byte safety limit",
                xml_path.display()
            ));
            break;
        }
        total_bytes += xml_len;
        let mut sources = match parse_base_sources(&xml) {
            Ok(sources) => sources,
            Err(error) => {
                scan_warnings.push(format!(
                    "Could not parse DataGrip dataSources.xml '{}': {error}",
                    xml_path.display()
                ));
                continue;
            }
        };
        if sources.is_empty() {
            continue;
        }
        let local_path = xml_path.with_file_name("dataSources.local.xml");
        if local_path.is_file() {
            if exceeds_total_budget(&local_path, total_bytes) {
                scan_warnings.push(format!(
                    "Stopped scanning DataGrip files before '{}': total XML size exceeds the \
                     {MAX_TOTAL_XML_BYTES} byte safety limit",
                    local_path.display()
                ));
                raw_sources.extend(sources);
                break;
            }
            match read_capped_xml(&local_path, "DataGrip dataSources.local.xml") {
                Ok((local_xml, local_len)) => {
                    if total_bytes.saturating_add(local_len) > MAX_TOTAL_XML_BYTES {
                        scan_warnings.push(format!(
                            "Stopped scanning DataGrip files before '{}': total XML size exceeds \
                             the {MAX_TOTAL_XML_BYTES} byte safety limit",
                            local_path.display()
                        ));
                        raw_sources.extend(sources);
                        break;
                    }
                    total_bytes += local_len;
                    match parse_local_sources(&local_xml) {
                        Ok(local) => apply_local_sources(&mut sources, &local),
                        Err(error) => scan_warnings.push(format!(
                            "Could not parse DataGrip dataSources.local.xml '{}': {error}",
                            local_path.display()
                        )),
                    }
                }
                Err(error) => scan_warnings.push(format!(
                    "Could not read DataGrip dataSources.local.xml '{}': {error}",
                    local_path.display()
                )),
            }
        }
        raw_sources.extend(sources);
    }

    if raw_sources.is_empty() {
        let detail = if scan_warnings.is_empty() {
            String::new()
        } else {
            format!(" ({})", scan_warnings.join("; "))
        };
        return Err(CoreError::InvalidConfig(format!(
            "No DataGrip data sources were found in '{}'{detail}. {FALLBACK_HINT}",
            jetbrains_dir.display()
        )));
    }

    let unique = dedupe_sources(raw_sources);
    let mut report = build_report(format!("DataGrip ({})", jetbrains_dir.display()), unique);
    for warning in scan_warnings {
        append_warning_message(&mut report.credentials_warning, &warning);
    }
    Ok(report)
}

fn exceeds_total_budget(path: &Path, total_bytes: usize) -> bool {
    fs::metadata(path)
        .map(|metadata| {
            (total_bytes as u64).saturating_add(metadata.len()) > MAX_TOTAL_XML_BYTES as u64
        })
        .unwrap_or(false)
}

/// Imports connections from the local DataGrip configuration, if one is present.
pub fn import_from_local_datagrip() -> CoreResult<ImportReport> {
    let roots = local_datagrip_roots();
    if roots.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "Could not determine the local JetBrains configuration directory. {FALLBACK_HINT}"
        )));
    }

    let mut combined: Option<ImportReport> = None;
    let mut errors = Vec::new();
    for root in &roots {
        match import_from_jetbrains_dir(root) {
            Ok(report) => {
                if let Some(existing) = &mut combined {
                    existing.imported.extend(report.imported);
                    existing.skipped.extend(report.skipped);
                    merge_warning_slots(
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
            dedupe_report(&mut report);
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
                "No local DataGrip configuration with connections was found: {detail}. \
                 {FALLBACK_HINT}"
            )))
        }
    }
}

fn read_capped_xml(path: &Path, label: &str) -> CoreResult<(String, usize)> {
    let mut limited = fs::File::open(path)?.take(MAX_XML_BYTES as u64 + 1);
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes)?;
    if bytes.len() > MAX_XML_BYTES {
        return Err(CoreError::InvalidConfig(format!(
            "The {label} '{}' exceeds the {MAX_XML_BYTES} byte safety limit",
            path.display()
        )));
    }
    let len = bytes.len();
    let text = String::from_utf8(bytes).map_err(|_| {
        CoreError::InvalidConfig(format!(
            "The {label} '{}' is not valid UTF-8",
            path.display()
        ))
    })?;
    Ok((text, len))
}

fn with_parsed_document<T>(
    xml: &str,
    context: &str,
    f: impl FnOnce(&Document<'_>) -> T,
) -> CoreResult<T> {
    let trimmed = xml.trim_start_matches('\u{feff}');
    if trimmed.trim().is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "failed to parse DataGrip {context} XML: input is empty"
        )));
    }
    match Document::parse(trimmed) {
        Ok(document) => Ok(f(&document)),
        Err(original_error) => {
            // Clipboard snippets can contain DataGrip header lines, several top-level
            // `<data-source>` elements and repeated XML declarations.
            let sanitized = sanitize_clipboard_xml(trimmed);
            let body = sanitized.trim();
            let wrapped = format!("<root>{body}</root>");
            match Document::parse(&wrapped) {
                Ok(document) => Ok(f(&document)),
                Err(_) => Err(CoreError::InvalidConfig(format!(
                    "failed to parse DataGrip {context} XML: {original_error}"
                ))),
            }
        }
    }
}

fn sanitize_clipboard_xml(xml: &str) -> String {
    let without_headers = xml
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    strip_processing_instructions(&without_headers)
}

fn strip_processing_instructions(xml: &str) -> String {
    let mut output = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<?") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("?>") {
            rest = &after[end + 2..];
        } else {
            rest = "";
            break;
        }
    }
    output.push_str(rest);
    output
}

fn direct_child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)
}

fn child_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    let child = direct_child(node, name)?;
    let text: String = child
        .descendants()
        .filter(|descendant| descendant.is_text())
        .filter_map(|descendant| descendant.text())
        .collect();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_only_flag(node: Node<'_, '_>) -> bool {
    node.attribute("read-only").is_some_and(truthy)
        || child_text(node, "read-only").is_some_and(|value| truthy(&value))
}

fn parse_color(node: Node<'_, '_>) -> Option<String> {
    node.attribute("color")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| child_text(node, "color"))
}

fn element_enabled(node: Node<'_, '_>) -> Option<bool> {
    if let Some(enabled) = node.attribute("enabled") {
        return Some(truthy(enabled));
    }
    child_text(node, "enabled").map(|value| truthy(&value))
}

fn has_enabled_ssh(node: Node<'_, '_>) -> bool {
    node.children()
        .filter(|child| {
            child.is_element() && matches!(child.tag_name().name(), "ssh-properties" | "ssh-config")
        })
        .any(|config| element_enabled(config).unwrap_or(false))
}

fn parse_ssl_config(node: Node<'_, '_>) -> Option<String> {
    let config = direct_child(node, "ssl-config")?;
    if element_enabled(config) == Some(false) {
        return None;
    }
    let mode = child_text(config, "mode")
        .or_else(|| child_text(config, "ssl-mode"))
        .or_else(|| child_text(config, "sslMode"))
        .unwrap_or_else(|| "require".to_string());
    let normalized = mode.trim().to_ascii_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

fn parse_properties(node: Node<'_, '_>, properties: &mut BTreeMap<String, String>) {
    for container_name in ["driver-properties", "jdbc-additional-properties"] {
        let Some(container) = direct_child(node, container_name) else {
            continue;
        };
        for property in container.descendants().filter(|descendant| {
            descendant.is_element() && descendant.tag_name().name() == "property"
        }) {
            let Some(name) = property
                .attribute("name")
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let value = property
                .attribute("value")
                .map(str::to_string)
                .or_else(|| {
                    let text = property.text().unwrap_or("").trim();
                    (!text.is_empty()).then(|| text.to_string())
                })
                .unwrap_or_default();
            properties.insert(name.to_ascii_lowercase(), value);
        }
    }
}

fn attribute_or_child(node: Node<'_, '_>, attribute: &str, child: &str) -> Option<String> {
    node.attribute(attribute)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| child_text(node, child))
}

fn parse_base_source(node: Node<'_, '_>) -> RawDataSource {
    let mut properties = BTreeMap::new();
    parse_properties(node, &mut properties);
    RawDataSource {
        uuid: attribute_or_child(node, "uuid", "uuid"),
        name: attribute_or_child(node, "name", "name"),
        driver_ref: child_text(node, "driver-ref"),
        jdbc_driver: child_text(node, "jdbc-driver"),
        jdbc_url: child_text(node, "jdbc-url"),
        read_only: read_only_flag(node),
        comment: child_text(node, "comment"),
        color: parse_color(node),
        properties,
        ssh_enabled: has_enabled_ssh(node),
        ssl_config_mode: parse_ssl_config(node),
        user_name: child_text(node, "user-name"),
        auth_provider: child_text(node, "auth-provider"),
    }
}

fn parse_base_sources(xml: &str) -> CoreResult<Vec<RawDataSource>> {
    with_parsed_document(xml, "data sources", |document| {
        document
            .descendants()
            .filter(|node| node.is_element() && node.tag_name().name() == "data-source")
            .map(parse_base_source)
            .collect()
    })
}

fn parse_local_sources(xml: &str) -> CoreResult<HashMap<String, LocalDataSource>> {
    with_parsed_document(xml, "local data sources", |document| {
        let mut local = HashMap::new();
        for node in document
            .descendants()
            .filter(|node| node.is_element() && node.tag_name().name() == "data-source")
        {
            let Some(uuid) = attribute_or_child(node, "uuid", "uuid") else {
                continue;
            };
            local.insert(
                uuid.to_ascii_lowercase(),
                LocalDataSource {
                    user_name: child_text(node, "user-name"),
                    auth_provider: child_text(node, "auth-provider"),
                    read_only: read_only_flag(node),
                    color: parse_color(node),
                    ssh_enabled: has_enabled_ssh(node),
                    ssl_config_mode: parse_ssl_config(node),
                },
            );
        }
        local
    })
}

fn apply_local_sources(sources: &mut [RawDataSource], local: &HashMap<String, LocalDataSource>) {
    for source in sources {
        let Some(uuid) = source.uuid.as_deref() else {
            continue;
        };
        if let Some(local_source) = local.get(&uuid.to_ascii_lowercase()) {
            if let Some(user_name) = non_empty(local_source.user_name.as_deref()) {
                source.user_name = Some(user_name.to_string());
            }
            if let Some(auth_provider) = non_empty(local_source.auth_provider.as_deref()) {
                source.auth_provider = Some(auth_provider.to_string());
            }
            source.read_only |= local_source.read_only;
            if let Some(color) = non_empty(local_source.color.as_deref()) {
                source.color = Some(color.to_string());
            }
            source.ssh_enabled |= local_source.ssh_enabled;
            if local_source.ssl_config_mode.is_some() {
                source.ssl_config_mode = local_source.ssl_config_mode.clone();
            }
        }
    }
}

fn dedupe_sources(sources: Vec<RawDataSource>) -> Vec<RawDataSource> {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(sources.len());
    for source in sources {
        if let Some(uuid) = source.uuid.as_deref()
            && !seen.insert(uuid.to_ascii_lowercase())
        {
            continue;
        }
        unique.push(source);
    }
    unique
}

fn dedupe_report(report: &mut ImportReport) {
    let mut seen_imported = HashSet::new();
    report
        .imported
        .retain(|connection| seen_imported.insert(connection.source_id.clone()));
    let mut seen_skipped = HashSet::new();
    report.skipped.retain(|skipped| {
        seen_skipped.insert((
            skipped.name.clone(),
            skipped.driver.clone(),
            skipped.reason.clone(),
        ))
    });
}

fn build_report(source_label: String, sources: Vec<RawDataSource>) -> ImportReport {
    let mut report = ImportReport {
        source_label,
        imported: Vec::new(),
        skipped: Vec::new(),
        credentials_warning: None,
    };
    for source in &sources {
        match map_data_source(source) {
            ConnectionOutcome::Imported(imported) => report.imported.push(*imported),
            ConnectionOutcome::Skipped(skipped) => report.skipped.push(skipped),
        }
    }
    finalize_report(&mut report);
    report.credentials_warning = credentials_warning_for(&report);
    report
}

fn credentials_warning_for(report: &ImportReport) -> Option<String> {
    report
        .imported
        .iter()
        .any(|connection| matches!(connection.profile.auth, AuthMethod::Credentials { .. }))
        .then(|| CREDENTIALS_WARNING.to_string())
}

fn append_warning_message(slot: &mut Option<String>, message: &str) {
    let message = message.trim();
    if message.is_empty() {
        return;
    }
    match slot {
        Some(existing) => {
            if existing.split("; ").any(|part| part.trim() == message) {
                return;
            }
            if !existing.is_empty() {
                existing.push_str("; ");
            }
            existing.push_str(message);
        }
        None => *slot = Some(message.to_string()),
    }
}

fn merge_warning_slots(target: &mut Option<String>, incoming: Option<String>) {
    let Some(incoming) = incoming else {
        return;
    };
    for part in incoming.split("; ") {
        append_warning_message(target, part);
    }
}

fn map_data_source(source: &RawDataSource) -> ConnectionOutcome {
    let driver_name = non_empty(source.jdbc_driver.as_deref())
        .or_else(|| non_empty(source.driver_ref.as_deref()))
        .or_else(|| non_empty(source.jdbc_url.as_deref()))
        .unwrap_or("unknown")
        .to_string();
    let name = non_empty(source.name.as_deref())
        .or_else(|| non_empty(source.uuid.as_deref()))
        .unwrap_or("DataGrip connection")
        .to_string();
    let source_id = non_empty(source.uuid.as_deref())
        .map(str::to_string)
        .unwrap_or_else(|| name.clone());

    let Some(kind) = detect_service_kind(
        source.driver_ref.as_deref(),
        source.jdbc_driver.as_deref(),
        source.jdbc_url.as_deref(),
    ) else {
        return ConnectionOutcome::Skipped(SkippedConnection {
            name,
            driver: driver_name,
            reason: UNSUPPORTED_DATABASE_REASON.to_string(),
        });
    };

    if kind == ServiceKind::MongoDb {
        if let Some(provider) = non_empty(source.auth_provider.as_deref())
            && let Some(reason) = mongo_unsupported_auth_reason(provider)
        {
            return ConnectionOutcome::Skipped(SkippedConnection {
                name,
                driver: driver_name,
                reason,
            });
        }
        return map_mongo_data_source(source, kind, driver_name, name, source_id);
    }

    let mut windows_auth = false;
    if let Some(provider) = non_empty(source.auth_provider.as_deref()) {
        let normalized = normalize_auth_provider(provider);
        if is_unsupported_auth_provider(&normalized) {
            let reason = if kind == ServiceKind::Mssql {
                format!("Unsupported SQL Server authentication provider: {provider}")
            } else {
                format!("Unsupported authentication provider: {provider}")
            };
            return ConnectionOutcome::Skipped(SkippedConnection {
                name,
                driver: driver_name,
                reason,
            });
        }
        if kind == ServiceKind::Mssql && is_windows_auth_provider(&normalized) {
            windows_auth = true;
        }
    }

    let parsed_url = source
        .jdbc_url
        .as_deref()
        .map(|url| parse_jdbc_url(url, kind))
        .unwrap_or_default();
    let ParsedJdbcUrl {
        host: url_host,
        port: url_port,
        database: url_database,
        params: url_params,
        mut warnings,
    } = parsed_url;

    let Some(host) = url_host else {
        return ConnectionOutcome::Skipped(SkippedConnection {
            name,
            driver: driver_name,
            reason: "Missing host in DataGrip connection".to_string(),
        });
    };
    let port = url_port.or_else(|| kind.default_port());
    let database = url_database;

    let mut params = url_params;
    for (key, value) in &source.properties {
        params.insert(key.clone(), value.clone());
    }
    if kind == ServiceKind::Mssql {
        if let Some(authentication) = params.get("authentication")
            && authentication
                .trim()
                .to_ascii_lowercase()
                .starts_with("activedirectory")
        {
            return ConnectionOutcome::Skipped(SkippedConnection {
                name,
                driver: driver_name,
                reason: format!(
                    "Unsupported SQL Server authentication setting in JDBC URL: \
                     authentication={}",
                    authentication.trim()
                ),
            });
        }
        if let Some(scheme) = params.get("authenticationscheme")
            && scheme.trim().eq_ignore_ascii_case("javakerberos")
        {
            return ConnectionOutcome::Skipped(SkippedConnection {
                name,
                driver: driver_name,
                reason: format!(
                    "Unsupported SQL Server authentication scheme in JDBC URL: \
                     authenticationScheme={}",
                    scheme.trim()
                ),
            });
        }
        if params
            .get("integratedsecurity")
            .is_some_and(|value| truthy(value))
        {
            windows_auth = true;
        }
    }

    if source.ssh_enabled {
        warnings.push(SSH_WARNING.to_string());
    }

    let environment = classify_environment(&name);
    let read_only = source.read_only || environment == Environment::Prod;
    let tls = if kind.supports_tls_mode() {
        match source.ssl_config_mode.as_deref() {
            Some(mode) => map_ssl_config_mode(mode),
            None => determine_tls_mode(kind, &params),
        }
    } else {
        TlsMode::Prefer
    };

    let profile_id = Uuid::new_v4();
    let (auth, secret, has_password) = if windows_auth {
        if let Some(username) = non_empty(source.user_name.as_deref()) {
            warnings.push(format!(
                "Windows Auth uses the current Windows login — explicit domain username \
                 '{username}' is not used"
            ));
        }
        (AuthMethod::WindowsAuth, None, false)
    } else {
        let username = non_empty(source.user_name.as_deref())
            .or_else(|| non_empty(params.get("user").map(String::as_str)))
            .or_else(|| non_empty(params.get("username").map(String::as_str)))
            .unwrap_or("")
            .to_string();
        warnings.push("No password was found in DataGrip; enter it manually.".to_string());
        (
            AuthMethod::Credentials {
                username,
                secret_key: SecretKey::for_profile(profile_id),
            },
            None,
            false,
        )
    };

    let _comment = non_empty(source.comment.as_deref());

    let mut profile = ConnectionProfile::new(name, kind, environment, host, auth);
    profile.id = profile_id;
    profile.port = port;
    profile.database = database;
    profile.tls = tls;
    profile.read_only = read_only;
    profile.color = source.color.as_deref().and_then(map_color);

    ConnectionOutcome::Imported(Box::new(ImportedConnection {
        profile,
        secret,
        source_id,
        has_password,
        warnings,
    }))
}

fn map_mongo_data_source(
    source: &RawDataSource,
    kind: ServiceKind,
    driver_name: String,
    name: String,
    source_id: String,
) -> ConnectionOutcome {
    let parsed = match source
        .jdbc_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        Some(url) => match parse_mongo_url(url) {
            Ok(parsed) => parsed,
            Err(reason) => {
                return ConnectionOutcome::Skipped(SkippedConnection {
                    name,
                    driver: driver_name,
                    reason: format!("Invalid MongoDB connection URL: {reason}"),
                });
            }
        },
        None => ParsedMongoUrl::default(),
    };
    let mut warnings = parsed.warnings.clone();
    if source.ssh_enabled {
        warnings.push(SSH_WARNING.to_string());
    }

    let mut params = parsed.params.clone();
    for (key, value) in &source.properties {
        params.insert(key.clone(), value.clone());
    }
    if let Some(reason) = mongo_auth_mechanism_error(&params) {
        return ConnectionOutcome::Skipped(SkippedConnection {
            name,
            driver: driver_name,
            reason,
        });
    }

    let Some(host) = parsed.host.clone() else {
        return ConnectionOutcome::Skipped(SkippedConnection {
            name,
            driver: driver_name,
            reason: "Missing host in DataGrip connection".to_string(),
        });
    };
    let port = if parsed.uri_mode {
        None
    } else {
        parsed.port.or_else(|| kind.default_port())
    };
    let url_database = parsed.database.clone();
    let database = url_database.clone();
    let auth_source = resolve_mongo_auth_source(
        &params,
        parsed.username.as_deref(),
        url_database.as_deref(),
        parsed.uri_mode,
    );
    let tls = match source.ssl_config_mode.as_deref() {
        Some(mode) => map_ssl_config_mode(mode),
        None => mongo_tls_mode(parsed.is_srv, &params),
    };

    let username = non_empty(source.user_name.as_deref())
        .or_else(|| non_empty(params.get("user").map(String::as_str)))
        .or_else(|| non_empty(params.get("username").map(String::as_str)))
        .or_else(|| non_empty(parsed.username.as_deref()))
        .unwrap_or("")
        .to_string();
    let secret = parsed
        .password
        .as_deref()
        .filter(|password| !password.is_empty())
        .map(str::to_owned);
    if username.is_empty() {
        warnings.push(
            "No username was found in DataGrip for MongoDB; enter it manually if authentication \
             is required."
                .to_string(),
        );
    }
    if secret.is_none() {
        warnings.push("No password was found in DataGrip; enter it manually.".to_string());
    }
    let has_password = secret.is_some();

    let environment = classify_environment(&name);
    let read_only = source.read_only || environment == Environment::Prod;
    let profile_id = Uuid::new_v4();
    let auth = AuthMethod::Credentials {
        username,
        secret_key: SecretKey::for_profile(profile_id),
    };
    let mut profile = ConnectionProfile::new(name, kind, environment, host, auth);
    profile.id = profile_id;
    profile.port = port;
    profile.database = database;
    profile.auth_source = auth_source;
    profile.tls = tls;
    profile.read_only = read_only;
    profile.color = source.color.as_deref().and_then(map_color);

    ConnectionOutcome::Imported(Box::new(ImportedConnection {
        profile,
        secret,
        source_id,
        has_password,
        warnings,
    }))
}

fn detect_service_kind(
    driver_ref: Option<&str>,
    jdbc_driver: Option<&str>,
    jdbc_url: Option<&str>,
) -> Option<ServiceKind> {
    let tokens: Vec<String> = [driver_ref, jdbc_driver]
        .into_iter()
        .flatten()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .collect();
    let url_lower = jdbc_url
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if tokens.iter().any(|token| token.contains("sybase"))
        || url_lower.starts_with("jdbc:sybase:")
        || url_lower.starts_with("jdbc:jtds:sybase:")
    {
        return None;
    }
    if tokens.iter().any(|token| token.contains("postgres"))
        || url_lower.starts_with("jdbc:postgresql:")
        || url_lower.starts_with("postgresql://")
    {
        return Some(ServiceKind::Postgres);
    }
    if tokens.iter().any(|token| {
        token.contains("sqlserver") || token.contains("mssql") || token.contains("jtds")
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
    if tokens.iter().any(|token| {
        token == "redis"
            || token.starts_with("redis.")
            || token.starts_with("redis-")
            || token.starts_with("jedis")
            || token.contains(".redis.")
            || token.contains(".jedis.")
    }) || url_lower.starts_with("jdbc:redis:")
        || url_lower.starts_with("redis://")
        || url_lower.starts_with("rediss://")
    {
        return Some(ServiceKind::Redis);
    }
    None
}

fn normalize_auth_provider(provider: &str) -> String {
    provider.trim().to_ascii_lowercase().replace('_', "-")
}

fn is_windows_auth_provider(normalized: &str) -> bool {
    matches!(
        normalized,
        "windows" | "sqlserver-windows" | "integrated-security" | "integratedsecurity" | "ntlm"
    ) || normalized.contains("windows")
        || normalized.contains("integrated")
}

fn is_unsupported_auth_provider(normalized: &str) -> bool {
    normalized.contains("azure")
        || normalized.contains("entra")
        || normalized.contains("kerberos")
        || normalized.contains("gss")
        || normalized.contains("mfa")
        || normalized.contains("msi")
        || normalized.contains("oauth")
        || normalized.contains("active-directory")
        || normalized.contains("activedirectory")
        || normalized == "ad"
        || normalized.starts_with("ad-")
        || normalized.ends_with("-ad")
        || normalized.contains("-ad-")
}

fn map_ssl_config_mode(mode: &str) -> TlsMode {
    let normalized = mode.trim().to_ascii_lowercase();
    if normalized.starts_with("verify") {
        return TlsMode::VerifyFull;
    }
    match normalized.as_str() {
        "require" | "required" => TlsMode::Require,
        "allow" | "prefer" => TlsMode::Prefer,
        "disable" | "disabled" => TlsMode::Disable,
        _ => TlsMode::Require,
    }
}

fn map_color(raw: &str) -> Option<ConnectionColor> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    if normalized.contains("rose") || normalized.contains("red") || normalized.contains("crimson") {
        Some(ConnectionColor::Rose)
    } else if normalized.contains("amber") || normalized.contains("yellow") {
        Some(ConnectionColor::Amber)
    } else if normalized.contains("green") || normalized.contains("emerald") {
        Some(ConnectionColor::Emerald)
    } else if normalized.contains("blue")
        || normalized.contains("sky")
        || normalized.contains("indigo")
    {
        Some(ConnectionColor::Sky)
    } else if normalized.contains("violet") || normalized.contains("purple") {
        Some(ConnectionColor::Violet)
    } else if normalized.contains("orange") {
        Some(ConnectionColor::Orange)
    } else if normalized.contains("teal") || normalized.contains("cyan") {
        Some(ConnectionColor::Teal)
    } else {
        None
    }
}

fn classify_environment(name: &str) -> Environment {
    let tokens = name_tokens(name);
    if tokens.iter().any(|token| is_prod_token(token)) {
        Environment::Prod
    } else if tokens
        .iter()
        .any(|token| matches!(token.as_str(), "test" | "qa" | "staging" | "uat"))
    {
        Environment::Test
    } else {
        Environment::Dev
    }
}

fn is_prod_token(token: &str) -> bool {
    token == "prd"
        || (token.starts_with("prod")
            && !matches!(
                token,
                "product" | "products" | "productive" | "productivity"
            ))
}

fn name_tokens(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for ch in name.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase() && previous_lower && !current.is_empty() {
                tokens.push(std::mem::take(&mut current).to_ascii_lowercase());
            }
            current.push(ch);
            previous_lower = ch.is_lowercase() || ch.is_numeric();
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current).to_ascii_lowercase());
            }
            previous_lower = false;
        }
    }
    if !current.is_empty() {
        tokens.push(current.to_ascii_lowercase());
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imported<'a>(report: &'a ImportReport, source_id: &str) -> &'a ImportedConnection {
        report
            .imported
            .iter()
            .find(|connection| connection.source_id == source_id)
            .unwrap_or_else(|| panic!("missing imported connection '{source_id}'"))
    }

    #[test]
    fn imports_data_sources_with_local_merge_and_skips_unsupported() {
        let data_sources = r##"<?xml version="1.0" encoding="UTF-8"?>
<project version="4">
  <component name="DataSourceManagerImpl" format="xml" multifile-model="true">
    <data-source source="LOCAL" name="Analytics" uuid="pg-uuid">
      <driver-ref>postgresql</driver-ref>
      <synchronize>true</synchronize>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://pg.internal:5432/analytics</jdbc-url>
      <comment>Primary analytics</comment>
      <color>ROSE</color>
      <jdbc-additional-properties>
        <property name="sslmode" value="require"/>
      </jdbc-additional-properties>
    </data-source>
    <data-source source="LOCAL" name="Warehouse" uuid="ms-win-uuid" color="blue">
      <driver-ref>sqlserver</driver-ref>
      <jdbc-driver>com.microsoft.sqlserver.jdbc.SQLServerDriver</jdbc-driver>
      <jdbc-url>jdbc:sqlserver://sql.internal:1433;databaseName=dw;encrypt=true;trustServerCertificate=true</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="Test SQL" uuid="ms-sql-uuid">
      <driver-ref>sqlserver</driver-ref>
      <jdbc-driver>com.microsoft.sqlserver.jdbc.SQLServerDriver</jdbc-driver>
      <jdbc-url>jdbc:sqlserver://sql2.internal:1433;databaseName=erp;encrypt=true;trustServerCertificate=true</jdbc-url>
      <read-only>true</read-only>
    </data-source>
    <data-source source="LOCAL" name="Production Core" uuid="pg-prod-uuid">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://prod.internal:5432/core</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="Legacy MySQL" uuid="mysql-uuid">
      <driver-ref>mysql</driver-ref>
      <jdbc-driver>com.mysql.cj.jdbc.Driver</jdbc-driver>
      <jdbc-url>jdbc:mysql://mysql.internal:3306/legacy</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="Local SQLite" uuid="sqlite-uuid">
      <driver-ref>sqlite</driver-ref>
      <jdbc-driver>org.sqlite.JDBC</jdbc-driver>
      <jdbc-url>jdbc:sqlite:/tmp/local.db</jdbc-url>
    </data-source>
  </component>
</project>
"##;
        let local_sources = r##"<?xml version="1.0" encoding="UTF-8"?>
<project version="4">
  <component name="dataSourceStorageLocal">
    <data-source name="Analytics" uuid="pg-uuid">
      <user-name>pg_user</user-name>
    </data-source>
    <data-source name="Warehouse" uuid="ms-win-uuid">
      <auth-provider>windows</auth-provider>
    </data-source>
    <data-source name="Test SQL" uuid="ms-sql-uuid">
      <user-name>sa</user-name>
      <color>amber</color>
    </data-source>
    <data-source name="Production Core" uuid="pg-prod-uuid">
      <user-name>prod_user</user-name>
      <color>green</color>
    </data-source>
  </component>
</project>
"##;

        let report =
            import_from_xml_str(data_sources, Some(local_sources), "dataSources.xml").unwrap();
        assert_eq!(report.source_label, "dataSources.xml");
        assert_eq!(report.imported.len(), 4);
        assert_eq!(report.skipped.len(), 2);
        assert_eq!(
            report.credentials_warning.as_deref(),
            Some(CREDENTIALS_WARNING)
        );

        let warehouse = imported(&report, "ms-win-uuid");
        assert_eq!(warehouse.profile.name, "Warehouse");
        assert_eq!(warehouse.profile.kind, ServiceKind::Mssql);
        assert_eq!(warehouse.profile.environment, Environment::Dev);
        assert!(!warehouse.profile.read_only);
        assert_eq!(warehouse.profile.host, "sql.internal");
        assert_eq!(warehouse.profile.port, Some(1433));
        assert_eq!(warehouse.profile.database.as_deref(), Some("dw"));
        assert_eq!(warehouse.profile.tls, TlsMode::Require);
        assert_eq!(warehouse.profile.color, Some(ConnectionColor::Sky));
        assert_eq!(warehouse.profile.auth, AuthMethod::WindowsAuth);
        assert!(warehouse.secret.is_none());
        assert!(!warehouse.has_password);
        assert!(warehouse.warnings.is_empty());
        assert!(warehouse.profile.validate().is_ok());

        let analytics = imported(&report, "pg-uuid");
        assert_eq!(analytics.profile.name, "Analytics");
        assert_eq!(analytics.profile.kind, ServiceKind::Postgres);
        assert_eq!(analytics.profile.environment, Environment::Dev);
        assert!(!analytics.profile.read_only);
        assert_eq!(analytics.profile.host, "pg.internal");
        assert_eq!(analytics.profile.port, Some(5432));
        assert_eq!(analytics.profile.database.as_deref(), Some("analytics"));
        assert_eq!(analytics.profile.tls, TlsMode::Require);
        assert_eq!(analytics.profile.color, Some(ConnectionColor::Rose));
        assert!(analytics.secret.is_none());
        assert!(!analytics.has_password);
        assert!(
            analytics
                .warnings
                .iter()
                .any(|warning| warning.contains("password"))
        );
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

        let sql_login = imported(&report, "ms-sql-uuid");
        assert_eq!(sql_login.profile.kind, ServiceKind::Mssql);
        assert_eq!(sql_login.profile.environment, Environment::Test);
        assert!(
            sql_login.profile.read_only,
            "explicit read-only flag must be preserved on Test connections"
        );
        assert_eq!(sql_login.profile.color, Some(ConnectionColor::Amber));
        assert!(sql_login.secret.is_none());
        match &sql_login.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "sa"),
            other => panic!("expected credentials auth, got {other:?}"),
        }
        assert!(sql_login.profile.validate().is_ok());

        let prod = imported(&report, "pg-prod-uuid");
        assert_eq!(prod.profile.environment, Environment::Prod);
        assert!(
            prod.profile.read_only,
            "Prod connections must always be read-only"
        );
        assert_eq!(prod.profile.color, Some(ConnectionColor::Emerald));
        match &prod.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "prod_user"),
            other => panic!("expected credentials auth, got {other:?}"),
        }
        assert!(prod.profile.validate().is_ok());

        assert_eq!(report.skipped.len(), 2);
        assert_eq!(report.skipped[0].name, "Legacy MySQL");
        assert_eq!(report.skipped[0].driver, "com.mysql.cj.jdbc.Driver");
        assert_eq!(report.skipped[0].reason, UNSUPPORTED_DATABASE_REASON);
        assert_eq!(report.skipped[1].name, "Local SQLite");
        assert_eq!(report.skipped[1].driver, "org.sqlite.JDBC");
        assert_eq!(report.skipped[1].reason, UNSUPPORTED_DATABASE_REASON);
    }

    #[test]
    fn parses_clipboard_multi_root_xml_without_wrapper() {
        let xml = r##"<data-source source="LOCAL" name="Local PG" uuid="clip-pg">
  <driver-ref>postgresql</driver-ref>
  <jdbc-driver>org.postgresql.Driver</jdbc-driver>
  <jdbc-url>jdbc:postgresql://localhost:5432/app</jdbc-url>
</data-source>
<data-source source="LOCAL" name="Cache" uuid="clip-redis">
  <driver-ref>redis</driver-ref>
  <jdbc-driver>redis.clients.jedis.Jedis</jdbc-driver>
  <jdbc-url>jdbc:redis://cache.local:6379/0</jdbc-url>
</data-source>"##;

        let report = import_from_xml_str(xml, None, "Clipboard").unwrap();
        assert_eq!(report.source_label, "Clipboard");
        assert_eq!(report.imported.len(), 2);
        assert!(report.skipped.is_empty());
        assert_eq!(
            report.credentials_warning.as_deref(),
            Some(CREDENTIALS_WARNING)
        );

        let pg = imported(&report, "clip-pg");
        assert_eq!(pg.profile.name, "Local PG");
        assert_eq!(pg.profile.kind, ServiceKind::Postgres);
        assert_eq!(pg.profile.host, "localhost");
        assert_eq!(pg.profile.port, Some(5432));
        assert_eq!(pg.profile.database.as_deref(), Some("app"));

        let redis = imported(&report, "clip-redis");
        assert_eq!(redis.profile.name, "Cache");
        assert_eq!(redis.profile.kind, ServiceKind::Redis);
        assert_eq!(redis.profile.host, "cache.local");
        assert_eq!(redis.profile.port, Some(6379));
        assert_eq!(redis.profile.database.as_deref(), Some("0"));
        assert!(redis.profile.validate().is_ok());
    }

    #[test]
    fn sybase_rejected_rediss_warns_ssh_warns_and_ssl_config_maps() {
        let data_sources = r##"<?xml version="1.0" encoding="UTF-8"?>
<project version="4">
  <component name="DataSourceManagerImpl" format="xml" multifile-model="true">
    <data-source source="LOCAL" name="ASE" uuid="sybase-uuid">
      <driver-ref>sybase</driver-ref>
      <jdbc-driver>com.sybase.jdbc4.jdbc.SybDriver</jdbc-driver>
      <jdbc-url>jdbc:sybase:Tds:ase.local:5000/db</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="ASE JTDS" uuid="sybase-jtds-uuid">
      <driver-ref>jtds</driver-ref>
      <jdbc-driver>net.sourceforge.jtds.jdbc.Driver</jdbc-driver>
      <jdbc-url>jdbc:jtds:sybase://ase.local:5000/db</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="Redis TLS" uuid="redis-uuid">
      <driver-ref>redis</driver-ref>
      <jdbc-driver>redis.clients.jedis.Jedis</jdbc-driver>
      <jdbc-url>rediss://cache.internal:6379/0</jdbc-url>
      <ssh-properties>
        <enabled>true</enabled>
      </ssh-properties>
    </data-source>
    <data-source source="LOCAL" name="Secure PG" uuid="pg-ssl-uuid">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://secure.internal:5432/app</jdbc-url>
      <ssl-config>
        <enabled>true</enabled>
        <mode>verify-full</mode>
      </ssl-config>
    </data-source>
  </component>
</project>
"##;
        let local_sources = r##"<project version="4">
  <component name="dataSourceStorageLocal">
    <data-source name="Secure PG" uuid="pg-ssl-uuid">
      <user-name>app</user-name>
    </data-source>
  </component>
</project>
"##;

        let report =
            import_from_xml_str(data_sources, Some(local_sources), "dataSources.xml").unwrap();
        assert_eq!(report.imported.len(), 2);
        assert_eq!(report.skipped.len(), 2);
        for skipped in &report.skipped {
            assert_eq!(skipped.reason, UNSUPPORTED_DATABASE_REASON);
        }
        assert_eq!(report.skipped[0].name, "ASE");
        assert_eq!(report.skipped[0].driver, "com.sybase.jdbc4.jdbc.SybDriver");

        let redis = imported(&report, "redis-uuid");
        assert_eq!(redis.profile.kind, ServiceKind::Redis);
        assert!(
            redis
                .warnings
                .iter()
                .any(|warning| warning.contains("Redis TLS (rediss://)")),
            "{:?}",
            redis.warnings
        );
        assert!(
            redis.warnings.iter().any(|warning| warning == SSH_WARNING),
            "{:?}",
            redis.warnings
        );

        let pg = imported(&report, "pg-ssl-uuid");
        assert_eq!(pg.profile.kind, ServiceKind::Postgres);
        assert_eq!(pg.profile.tls, TlsMode::VerifyFull);
        assert!(pg.profile.validate().is_ok());
    }

    #[test]
    fn local_jetbrains_scan_deduplicates_by_uuid_keeping_newer_version() {
        let jetbrains = tempfile::tempdir().unwrap();

        let old_options = jetbrains.path().join("DataGrip2024.3").join("options");
        fs::create_dir_all(&old_options).unwrap();
        fs::write(
            old_options.join("dataSources.xml"),
            r##"<?xml version="1.0" encoding="UTF-8"?>
<project version="4">
  <component name="DataSourceManagerImpl" format="xml" multifile-model="true">
    <data-source source="LOCAL" name="Shared Old" uuid="shared-uuid">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://old.internal:5432/app</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="Old Only" uuid="old-only-uuid">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://old-only.internal:5432/legacy</jdbc-url>
    </data-source>
  </component>
</project>
"##,
        )
        .unwrap();

        let new_options = jetbrains.path().join("DataGrip2025.1").join("options");
        fs::create_dir_all(&new_options).unwrap();
        fs::write(
            new_options.join("dataSources.xml"),
            r##"<?xml version="1.0" encoding="UTF-8"?>
<project version="4">
  <component name="DataSourceManagerImpl" format="xml" multifile-model="true">
    <data-source source="LOCAL" name="Shared New" uuid="shared-uuid">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://new.internal:5432/app</jdbc-url>
    </data-source>
  </component>
</project>
"##,
        )
        .unwrap();
        fs::write(
            new_options.join("dataSources.local.xml"),
            r##"<project version="4">
  <component name="dataSourceStorageLocal">
    <data-source name="Shared New" uuid="shared-uuid">
      <user-name>new_user</user-name>
    </data-source>
  </component>
</project>
"##,
        )
        .unwrap();

        let project_idea = jetbrains
            .path()
            .join("DataGrip2025.1")
            .join("projects")
            .join("MyProject")
            .join(".idea");
        fs::create_dir_all(&project_idea).unwrap();
        fs::write(
            project_idea.join("dataSources.xml"),
            r##"<?xml version="1.0" encoding="UTF-8"?>
<project version="4">
  <component name="DataSourceManagerImpl" format="xml" multifile-model="true">
    <data-source source="LOCAL" name="Project DB" uuid="project-uuid">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://project.internal:5432/project</jdbc-url>
    </data-source>
  </component>
</project>
"##,
        )
        .unwrap();
        fs::write(
            project_idea.join("dataSources.local.xml"),
            r##"<project version="4">
  <component name="dataSourceStorageLocal">
    <data-source name="Project DB" uuid="project-uuid">
      <user-name>project_user</user-name>
    </data-source>
  </component>
</project>
"##,
        )
        .unwrap();

        let report = import_from_jetbrains_dir(jetbrains.path()).unwrap();
        assert_eq!(report.imported.len(), 3);
        assert!(report.skipped.is_empty());
        assert_eq!(
            report.credentials_warning.as_deref(),
            Some(CREDENTIALS_WARNING)
        );

        let shared = imported(&report, "shared-uuid");
        assert_eq!(shared.profile.name, "Shared New");
        assert_eq!(shared.profile.host, "new.internal");
        match &shared.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "new_user"),
            other => panic!("expected credentials auth, got {other:?}"),
        }
        assert!(
            !report
                .imported
                .iter()
                .any(|connection| connection.profile.name == "Shared Old")
        );

        let old_only = imported(&report, "old-only-uuid");
        assert_eq!(old_only.profile.name, "Old Only");
        assert_eq!(old_only.profile.host, "old-only.internal");

        let project = imported(&report, "project-uuid");
        assert_eq!(project.profile.name, "Project DB");
        match &project.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "project_user"),
            other => panic!("expected credentials auth, got {other:?}"),
        }
    }

    #[test]
    fn xml_path_merges_sibling_local_xml_and_enforces_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let xml_path = dir.path().join("dataSources.xml");
        fs::write(
            &xml_path,
            r##"<project version="4">
  <component name="DataSourceManagerImpl" format="xml">
    <data-source source="LOCAL" name="PG" uuid="pg-uuid">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://pg.internal:5432/app</jdbc-url>
    </data-source>
  </component>
</project>"##,
        )
        .unwrap();
        fs::write(
            dir.path().join("dataSources.local.xml"),
            r##"<project version="4">
  <component name="dataSourceStorageLocal">
    <data-source name="PG" uuid="pg-uuid">
      <user-name>sibling_user</user-name>
    </data-source>
  </component>
</project>"##,
        )
        .unwrap();

        let report = import_from_xml_path(&xml_path).unwrap();
        assert_eq!(report.source_label, "dataSources.xml");
        let pg = imported(&report, "pg-uuid");
        match &pg.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "sibling_user"),
            other => panic!("expected credentials auth, got {other:?}"),
        }

        let oversized = dir.path().join("huge.xml");
        let file = fs::File::create(&oversized).unwrap();
        file.set_len(MAX_XML_BYTES as u64 + 1).unwrap();
        let error = import_from_xml_path(&oversized).unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("safety limit"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }
    }

    #[test]
    fn jetbrains_dir_scan_errors_are_helpful() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing");
        let error = import_from_jetbrains_dir(&missing).unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("Clipboard"), "{message}");
                assert!(message.contains("dataSources.xml"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }

        let empty = tempfile::tempdir().unwrap();
        let error = import_from_jetbrains_dir(empty.path()).unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("Clipboard"), "{message}");
                assert!(message.contains("dataSources.xml"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }

        let jetbrains = tempfile::tempdir().unwrap();
        let product = jetbrains.path().join("DataGrip2025.1").join("options");
        fs::create_dir_all(&product).unwrap();
        fs::write(product.join("dataSources.xml"), "<project version=\"4\"/>").unwrap();
        let error = import_from_jetbrains_dir(jetbrains.path()).unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("No DataGrip data sources"), "{message}");
                assert!(message.contains("dataSources.xml"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }
    }

    #[test]
    fn skips_azure_ad_and_kerberos_mssql_authentication() {
        let xml = r##"<project version="4">
  <component name="DataSourceManagerImpl" format="xml">
    <data-source source="LOCAL" name="Azure Integrated" uuid="azure-provider">
      <driver-ref>sqlserver</driver-ref>
      <jdbc-driver>com.microsoft.sqlserver.jdbc.SQLServerDriver</jdbc-driver>
      <jdbc-url>jdbc:sqlserver://sql1.internal:1433;databaseName=app</jdbc-url>
      <auth-provider>azure-ad-integrated</auth-provider>
    </data-source>
    <data-source source="LOCAL" name="AD Integrated" uuid="ad-integrated">
      <driver-ref>sqlserver</driver-ref>
      <jdbc-driver>com.microsoft.sqlserver.jdbc.SQLServerDriver</jdbc-driver>
      <jdbc-url>jdbc:sqlserver://sql2.internal:1433;databaseName=app</jdbc-url>
      <auth-provider>ActiveDirectoryIntegrated</auth-provider>
    </data-source>
    <data-source source="LOCAL" name="AD Password" uuid="ad-password">
      <driver-ref>sqlserver</driver-ref>
      <jdbc-driver>com.microsoft.sqlserver.jdbc.SQLServerDriver</jdbc-driver>
      <jdbc-url>jdbc:sqlserver://sql3.internal:1433;databaseName=app;authentication=ActiveDirectoryPassword</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="Kerberos URL" uuid="kerberos-url">
      <driver-ref>sqlserver</driver-ref>
      <jdbc-driver>com.microsoft.sqlserver.jdbc.SQLServerDriver</jdbc-driver>
      <jdbc-url>jdbc:sqlserver://sql4.internal:1433;databaseName=app;authenticationScheme=JavaKerberos</jdbc-url>
    </data-source>
  </component>
</project>"##;
        let report = import_from_xml_str(xml, None, "dataSources.xml").unwrap();
        assert!(report.imported.is_empty(), "{:?}", report.imported);
        assert_eq!(report.skipped.len(), 4);
        for skipped in &report.skipped {
            assert!(
                skipped
                    .reason
                    .contains("Unsupported SQL Server authentication"),
                "{}: {}",
                skipped.name,
                skipped.reason
            );
        }
    }

    #[test]
    fn classifies_common_prod_name_variants() {
        for name in [
            "prod",
            "prod1",
            "PROD01",
            "proddb",
            "prd",
            "production",
            "production_eu",
        ] {
            assert_eq!(classify_environment(name), Environment::Prod, "{name}");
        }
        for name in [
            "product-catalog",
            "products",
            "productive",
            "productivity",
            "dev-db",
        ] {
            assert_eq!(classify_environment(name), Environment::Dev, "{name}");
        }

        let xml = r##"<data-source source="LOCAL" name="prod1" uuid="prod1">
  <driver-ref>postgresql</driver-ref>
  <jdbc-driver>org.postgresql.Driver</jdbc-driver>
  <jdbc-url>jdbc:postgresql://prod.internal:5432/app</jdbc-url>
</data-source>"##;
        let report = import_from_xml_str(xml, None, "Clipboard").unwrap();
        let prod = imported(&report, "prod1");
        assert_eq!(prod.profile.environment, Environment::Prod);
        assert!(prod.profile.read_only);
    }

    #[test]
    fn parses_clipboard_xml_with_headers_and_repeated_declarations() {
        let xml = r##"#DataSourceSettings#
#LocalDataSource: R&D
#BEGIN#
<?xml version="1.0"?>
<data-source source="LOCAL" name="Clipboard One" uuid="clip-one">
  <driver-ref>postgresql</driver-ref>
  <jdbc-driver>org.postgresql.Driver</jdbc-driver>
  <jdbc-url>jdbc:postgresql://one.internal:5432/app</jdbc-url>
</data-source>
<?xml version="1.0"?>
<data-source source="LOCAL" name="Clipboard Two" uuid="clip-two">
  <driver-ref>postgresql</driver-ref>
  <jdbc-driver>org.postgresql.Driver</jdbc-driver>
  <jdbc-url>jdbc:postgresql://two.internal:5432/app</jdbc-url>
</data-source>
#END#"##;
        let report = import_from_xml_str(xml, None, "Clipboard").unwrap();
        assert_eq!(report.imported.len(), 2);
        assert!(report.skipped.is_empty());
        assert_eq!(imported(&report, "clip-one").profile.host, "one.internal");
        assert_eq!(imported(&report, "clip-two").profile.host, "two.internal");
    }

    #[test]
    fn local_scan_continues_past_bad_files_and_corrupt_local_xml() {
        let jetbrains = tempfile::tempdir().unwrap();

        let bad_options = jetbrains.path().join("DataGrip2026.1").join("options");
        fs::create_dir_all(&bad_options).unwrap();
        let bad_path = bad_options.join("dataSources.xml");
        fs::write(&bad_path, "<project><broken").unwrap();

        let good_options = jetbrains.path().join("DataGrip2025.1").join("options");
        fs::create_dir_all(&good_options).unwrap();
        fs::write(
            good_options.join("dataSources.xml"),
            r##"<project version="4">
  <component name="DataSourceManagerImpl" format="xml">
    <data-source source="LOCAL" name="Good One" uuid="good-one">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://good.internal:5432/app</jdbc-url>
    </data-source>
  </component>
</project>"##,
        )
        .unwrap();
        let local_path = good_options.join("dataSources.local.xml");
        fs::write(&local_path, "<project><broken").unwrap();

        let report = import_from_jetbrains_dir(jetbrains.path()).unwrap();
        assert_eq!(report.imported.len(), 1);
        let good = imported(&report, "good-one");
        assert_eq!(good.profile.host, "good.internal");

        let warning = report
            .credentials_warning
            .expect("partial scan errors must be surfaced as a warning");
        assert!(
            warning.contains(&bad_path.display().to_string()),
            "{warning}"
        );
        assert!(
            warning.contains(&local_path.display().to_string()),
            "{warning}"
        );
        assert!(warning.contains("dataSources.local.xml"), "{warning}");

        let only_bad = tempfile::tempdir().unwrap();
        let only_bad_options = only_bad.path().join("DataGrip2025.1").join("options");
        fs::create_dir_all(&only_bad_options).unwrap();
        fs::write(only_bad_options.join("dataSources.xml"), "<project><broken").unwrap();
        let error = import_from_jetbrains_dir(only_bad.path()).unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("No DataGrip data sources"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }
    }

    #[test]
    fn xml_str_enforces_size_cap() {
        let oversized = " ".repeat(MAX_XML_BYTES + 1);
        let error = import_from_xml_str(&oversized, None, "Clipboard").unwrap_err();
        match error {
            CoreError::InvalidConfig(message) => {
                assert!(message.contains("safety limit"), "{message}");
            }
            other => panic!("expected invalid configuration, got {other:?}"),
        }
    }

    #[test]
    fn jdbc_url_username_fallback_ignores_password() {
        let xml = r##"<data-source source="LOCAL" name="URL User" uuid="url-user">
  <driver-ref>postgresql</driver-ref>
  <jdbc-driver>org.postgresql.Driver</jdbc-driver>
  <jdbc-url>jdbc:postgresql://pg.internal:5432/app?user=url_user&amp;password=secret</jdbc-url>
</data-source>
<data-source source="LOCAL" name="URL Username" uuid="url-username">
  <driver-ref>postgresql</driver-ref>
  <jdbc-driver>org.postgresql.Driver</jdbc-driver>
  <jdbc-url>jdbc:postgresql://pg2.internal:5432/app?username=other_user</jdbc-url>
</data-source>"##;
        let report = import_from_xml_str(xml, None, "Clipboard").unwrap();
        assert_eq!(report.imported.len(), 2);

        let url_user = imported(&report, "url-user");
        assert!(url_user.secret.is_none());
        assert!(!url_user.has_password);
        match &url_user.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "url_user"),
            other => panic!("expected credentials auth, got {other:?}"),
        }

        let url_username = imported(&report, "url-username");
        assert!(url_username.secret.is_none());
        match &url_username.profile.auth {
            AuthMethod::Credentials { username, .. } => assert_eq!(username, "other_user"),
            other => panic!("expected credentials auth, got {other:?}"),
        }
    }

    #[test]
    fn windows_auth_warns_about_explicit_username() {
        let xml = r##"<project version="4">
  <component name="DataSourceManagerImpl" format="xml">
    <data-source source="LOCAL" name="Domain SQL" uuid="domain-sql">
      <driver-ref>sqlserver</driver-ref>
      <jdbc-driver>com.microsoft.sqlserver.jdbc.SQLServerDriver</jdbc-driver>
      <jdbc-url>jdbc:sqlserver://sql.internal:1433;databaseName=dw</jdbc-url>
    </data-source>
  </component>
</project>"##;
        let local = r##"<project version="4">
  <component name="dataSourceStorageLocal">
    <data-source name="Domain SQL" uuid="domain-sql">
      <user-name>CORP\alice</user-name>
      <auth-provider>windows</auth-provider>
    </data-source>
  </component>
</project>"##;
        let report = import_from_xml_str(xml, Some(local), "dataSources.xml").unwrap();
        let sql = imported(&report, "domain-sql");
        assert_eq!(sql.profile.auth, AuthMethod::WindowsAuth);
        assert!(
            sql.warnings.iter().any(|warning| warning
                == "Windows Auth uses the current Windows login — explicit domain username \
                    'CORP\\alice' is not used"),
            "{:?}",
            sql.warnings
        );
    }

    #[test]
    fn reads_driver_properties_for_tls_and_integrated_security() {
        let xml = r##"<project version="4">
  <component name="DataSourceManagerImpl" format="xml">
    <data-source source="LOCAL" name="Driver Props PG" uuid="driver-pg">
      <driver-ref>postgresql</driver-ref>
      <jdbc-driver>org.postgresql.Driver</jdbc-driver>
      <jdbc-url>jdbc:postgresql://pg.internal:5432/app</jdbc-url>
      <driver-properties>
        <property name="sslmode" value="verify-full"/>
      </driver-properties>
    </data-source>
    <data-source source="LOCAL" name="Driver Props SQL" uuid="driver-sql">
      <driver-ref>sqlserver</driver-ref>
      <jdbc-driver>com.microsoft.sqlserver.jdbc.SQLServerDriver</jdbc-driver>
      <jdbc-url>jdbc:sqlserver://sql.internal:1433;databaseName=dw</jdbc-url>
      <driver-properties>
        <property name="encrypt" value="true"/>
        <property name="trustServerCertificate" value="true"/>
        <property name="integratedSecurity" value="true"/>
      </driver-properties>
    </data-source>
  </component>
</project>"##;
        let report = import_from_xml_str(xml, None, "dataSources.xml").unwrap();
        let pg = imported(&report, "driver-pg");
        assert_eq!(pg.profile.tls, TlsMode::VerifyFull);
        let sql = imported(&report, "driver-sql");
        assert_eq!(sql.profile.tls, TlsMode::Require);
        assert_eq!(sql.profile.auth, AuthMethod::WindowsAuth);
    }

    #[test]
    fn imports_acme_mongodb_prod_fixture_without_leaking_secret() {
        let xml = r##"<project version="4">
  <component name="DataSourceManagerImpl" format="xml">
    <data-source source="LOCAL" name="ACME_MONGO_PROD" uuid="acme-mongo-prod">
      <driver-ref>mongo</driver-ref>
      <jdbc-driver>com.mongodb.jdbc.MongoDriver</jdbc-driver>
      <jdbc-url>jdbc:mongodb+srv://acme_app:acme-url-secret@acme-prod.mongodb.net/acme?retryWrites=true</jdbc-url>
    </data-source>
  </component>
</project>"##;

        let report = import_from_xml_str(xml, None, "dataSources.xml").unwrap();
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
        assert!(!serialized.contains("acme_app:"), "{serialized}");
    }

    #[test]
    fn maps_mongodb_plain_uri_mode_tls_and_skips_unsupported_auth() {
        let xml = r##"<project version="4">
  <component name="DataSourceManagerImpl" format="xml">
    <data-source source="LOCAL" name="Mongo Plain" uuid="mongo-plain">
      <driver-ref>mongo</driver-ref>
      <jdbc-driver>com.mongodb.jdbc.MongoDriver</jdbc-driver>
      <jdbc-url>jdbc:mongodb://localhost:27018/app</jdbc-url>
      <driver-properties>
        <property name="tls" value="true"/>
        <property name="tlsAllowInvalidCertificates" value="true"/>
      </driver-properties>
    </data-source>
    <data-source source="LOCAL" name="Mongo Replica" uuid="mongo-replica">
      <driver-ref>mongo</driver-ref>
      <jdbc-driver>com.mongodb.jdbc.MongoDriver</jdbc-driver>
      <jdbc-url>mongodb://h1:27017,h2:27018/app?replicaSet=rs0</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="Mongo No User" uuid="mongo-no-user">
      <driver-ref>mongo</driver-ref>
      <jdbc-driver>com.mongodb.jdbc.MongoDriver</jdbc-driver>
      <jdbc-url>mongodb://mongo.internal/app</jdbc-url>
    </data-source>
    <data-source source="LOCAL" name="Mongo X509" uuid="mongo-x509">
      <driver-ref>mongo</driver-ref>
      <jdbc-driver>com.mongodb.jdbc.MongoDriver</jdbc-driver>
      <jdbc-url>mongodb://mongo.internal/app?authMechanism=MONGODB-X509</jdbc-url>
    </data-source>
  </component>
</project>"##;

        let report = import_from_xml_str(xml, None, "dataSources.xml").unwrap();
        assert_eq!(report.imported.len(), 3);
        assert_eq!(report.skipped.len(), 1);
        assert!(
            report.skipped[0]
                .reason
                .contains("Unsupported MongoDB authentication mechanism"),
            "{}",
            report.skipped[0].reason
        );

        let plain = imported(&report, "mongo-plain");
        assert_eq!(plain.profile.kind, ServiceKind::MongoDb);
        assert_eq!(plain.profile.host, "localhost");
        assert_eq!(plain.profile.port, Some(27018));
        assert_eq!(plain.profile.database.as_deref(), Some("app"));
        assert_eq!(plain.profile.tls, TlsMode::Require);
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
            "mongodb://h1:27017,h2:27018/app?replicaSet=rs0"
        );
        assert_eq!(replica.profile.port, None);
        assert_eq!(replica.profile.database.as_deref(), Some("app"));
        assert_eq!(replica.profile.tls, TlsMode::Prefer);
        assert!(replica.profile.validate().is_ok());

        let no_user = imported(&report, "mongo-no-user");
        assert_eq!(no_user.profile.host, "mongo.internal");
        assert_eq!(no_user.profile.port, Some(27017));
        assert!(no_user.profile.validate().is_ok());
    }

    #[test]
    fn plain_host_mongo_url_keeps_database_auth_source_fallback() {
        let xml = r##"<project version="4">
  <component name="DataSourceManagerImpl" format="xml">
    <data-source source="LOCAL" name="Mongo Plain User" uuid="mongo-plain-user">
      <driver-ref>mongo</driver-ref>
      <jdbc-driver>com.mongodb.jdbc.MongoDriver</jdbc-driver>
      <jdbc-url>jdbc:mongodb://app:secret@plain.internal:27017/mydb</jdbc-url>
    </data-source>
  </component>
</project>"##;

        let report = import_from_xml_str(xml, None, "dataSources.xml").unwrap();
        let mongo = imported(&report, "mongo-plain-user");
        assert_eq!(mongo.profile.host, "plain.internal");
        assert_eq!(mongo.profile.port, Some(27017));
        assert_eq!(mongo.profile.database.as_deref(), Some("mydb"));
        assert_eq!(mongo.profile.auth_source.as_deref(), Some("mydb"));
        assert!(mongo.profile.validate().is_ok());
    }
}

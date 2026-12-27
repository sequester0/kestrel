//! Safe extraction of the Linux release `.tar.gz` archive.

use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use kestrel_core::{CoreError, CoreResult};
use tar::Archive;

use crate::{TempFileGuard, unique_staging_path};

/// Maximum accepted uncompressed size of any archive entry or extracted binary (512 MiB).
pub const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

/// Extracts only `expected_entry` from a gzipped tar archive into a private temp file.
///
/// The archive is never unpacked with `tar`'s path-writing helpers. Symlinks, hard links, path
/// traversal entries, missing or duplicate entries, and oversized entries are rejected. The
/// extracted file is synced and marked executable (`0o755` on Unix) before its path is returned.
pub fn extract_linux_binary(
    archive_path: &Path,
    expected_entry: &str,
    target_dir: &Path,
) -> CoreResult<PathBuf> {
    let file = std::fs::File::open(archive_path)?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    let expected_path = Path::new(expected_entry);

    let mut found = false;
    let mut temp_guard: Option<TempFileGuard> = None;
    let mut temp_path: Option<PathBuf> = None;

    for entry_result in archive.entries()? {
        let mut entry = entry_result?;
        let entry_path = entry.path()?.into_owned();
        if !is_safe_entry_path(&entry_path) {
            return Err(CoreError::Provider(format!(
                "archive entry has an unsafe path: {}",
                entry_path.display()
            )));
        }

        let entry_type = entry.header().entry_type();
        let size = entry.size();
        if size > MAX_EXTRACTED_BYTES {
            return Err(CoreError::Provider(format!(
                "archive entry {} is {size} bytes, above the {MAX_EXTRACTED_BYTES}-byte limit",
                entry_path.display()
            )));
        }

        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(CoreError::Provider(format!(
                "archive entry {} is a link, which is not allowed",
                entry_path.display()
            )));
        }
        if entry_type.is_dir() {
            continue;
        }
        if !entry_type.is_file() {
            return Err(CoreError::Provider(format!(
                "archive entry {} has an unsupported type",
                entry_path.display()
            )));
        }

        if entry_path != expected_path {
            continue;
        }
        if found {
            return Err(CoreError::Provider(format!(
                "archive contains duplicate entries for {expected_entry}"
            )));
        }
        found = true;

        let path = unique_staging_path(target_dir, "-kestrel");
        let guard = TempFileGuard::new(path.clone());
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(guard.path())?;

        let mut limited = entry.by_ref().take(MAX_EXTRACTED_BYTES + 1);
        let copied = std::io::copy(&mut limited, &mut output)?;
        if copied > MAX_EXTRACTED_BYTES {
            return Err(CoreError::Provider(format!(
                "archive entry {expected_entry} exceeds the {MAX_EXTRACTED_BYTES}-byte limit"
            )));
        }
        if copied != size {
            return Err(CoreError::Provider(format!(
                "archive entry {expected_entry} is truncated: expected {size} bytes, read {copied}"
            )));
        }
        output.sync_all()?;
        set_executable_permissions(&output)?;
        drop(output);

        temp_path = Some(path);
        temp_guard = Some(guard);
    }

    let mut guard = temp_guard.ok_or_else(|| {
        CoreError::Provider(format!(
            "archive is missing the expected entry {expected_entry}"
        ))
    })?;
    let path = temp_path.ok_or_else(|| {
        CoreError::Provider(format!(
            "archive is missing the expected entry {expected_entry}"
        ))
    })?;
    guard.disarm();
    Ok(path)
}

fn is_safe_entry_path(path: &Path) -> bool {
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

#[cfg(unix)]
fn set_executable_permissions(file: &std::fs::File) -> CoreResult<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable_permissions(_file: &std::fs::File) -> CoreResult<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::{Cursor, Write};
    use tar::{Builder, EntryType, Header};
    use tempfile::TempDir;

    const ENTRY: &str = "kestrel-linux-x86_64/kestrel";

    enum TestEntry<'a> {
        Regular { path: &'a str, data: &'a [u8] },
        Dir { path: &'a str },
        Symlink { path: &'a str, target: &'a str },
        Hardlink { path: &'a str, target: &'a str },
    }

    fn build_tar_gz(entries: &[TestEntry<'_>]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = Builder::new(encoder);
        for entry in entries {
            match entry {
                TestEntry::Regular { path, data } => {
                    let mut header = Header::new_gnu();
                    header.set_size(data.len() as u64);
                    header.set_mode(0o644);
                    builder
                        .append_data(&mut header, path, Cursor::new(*data))
                        .unwrap();
                }
                TestEntry::Dir { path } => {
                    let mut header = Header::new_gnu();
                    header.set_entry_type(EntryType::dir());
                    header.set_size(0);
                    header.set_mode(0o755);
                    builder
                        .append_data(&mut header, path, std::io::empty())
                        .unwrap();
                }
                TestEntry::Symlink { path, target } => {
                    let mut header = Header::new_gnu();
                    header.set_entry_type(EntryType::symlink());
                    header.set_size(0);
                    header.set_mode(0o777);
                    header.set_link_name(target).unwrap();
                    builder
                        .append_data(&mut header, path, std::io::empty())
                        .unwrap();
                }
                TestEntry::Hardlink { path, target } => {
                    let mut header = Header::new_gnu();
                    header.set_entry_type(EntryType::hard_link());
                    header.set_size(0);
                    header.set_mode(0o644);
                    header.set_link_name(target).unwrap();
                    builder
                        .append_data(&mut header, path, std::io::empty())
                        .unwrap();
                }
            }
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn raw_oversized_tar_gz(name: &str, size: u64) -> Vec<u8> {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_field = format!("{size:011o}\0");
        header[124..136].copy_from_slice(size_field.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        let checksum = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(checksum.as_bytes());

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&header).unwrap();
        encoder.write_all(&[0u8; 1024]).unwrap();
        encoder.finish().unwrap()
    }

    fn write_archive(dir: &TempDir, bytes: &[u8]) -> PathBuf {
        let path = dir.path().join("staged.tar.gz");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn staging_entries(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(crate::STAGING_PREFIX))
            })
            .collect()
    }

    #[test]
    fn extracts_expected_nested_binary_and_ignores_other_files() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let archive_bytes = build_tar_gz(&[
            TestEntry::Dir {
                path: "kestrel-linux-x86_64",
            },
            TestEntry::Regular {
                path: "kestrel-linux-x86_64/README.md",
                data: b"readme",
            },
            TestEntry::Regular {
                path: ENTRY,
                data: b"new-binary-contents",
            },
        ]);
        let archive_path = write_archive(&source, &archive_bytes);

        let extracted = extract_linux_binary(&archive_path, ENTRY, target.path()).unwrap();
        assert_eq!(extracted.parent().unwrap(), target.path());
        assert_eq!(std::fs::read(&extracted).unwrap(), b"new-binary-contents");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&extracted).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
        assert_eq!(staging_entries(target.path()).len(), 1);
    }

    #[test]
    fn rejects_missing_binary_and_wrong_path() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let archive_bytes = build_tar_gz(&[TestEntry::Regular {
            path: "wrong-linux-x86_64/kestrel",
            data: b"binary",
        }]);
        let archive_path = write_archive(&source, &archive_bytes);
        assert!(extract_linux_binary(&archive_path, ENTRY, target.path()).is_err());
        assert!(staging_entries(target.path()).is_empty());
    }

    #[test]
    fn rejects_symlink_entry() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let archive_bytes = build_tar_gz(&[TestEntry::Symlink {
            path: ENTRY,
            target: "/bin/sh",
        }]);
        let archive_path = write_archive(&source, &archive_bytes);
        let err = extract_linux_binary(&archive_path, ENTRY, target.path()).unwrap_err();
        assert!(err.to_string().contains("link"));
        assert!(staging_entries(target.path()).is_empty());
    }

    #[test]
    fn rejects_hardlink_entry() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let archive_bytes = build_tar_gz(&[TestEntry::Hardlink {
            path: ENTRY,
            target: "other/file",
        }]);
        let archive_path = write_archive(&source, &archive_bytes);
        let err = extract_linux_binary(&archive_path, ENTRY, target.path()).unwrap_err();
        assert!(err.to_string().contains("link"));
        assert!(staging_entries(target.path()).is_empty());
    }

    #[test]
    fn rejects_archive_with_binary_and_trailing_symlink_and_cleans_temp() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let archive_bytes = build_tar_gz(&[
            TestEntry::Regular {
                path: ENTRY,
                data: b"binary",
            },
            TestEntry::Symlink {
                path: "kestrel-linux-x86_64/evil",
                target: "/etc/passwd",
            },
        ]);
        let archive_path = write_archive(&source, &archive_bytes);
        assert!(extract_linux_binary(&archive_path, ENTRY, target.path()).is_err());
        assert!(staging_entries(target.path()).is_empty());
    }

    #[test]
    fn rejects_oversized_entry_before_extracting() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let archive_bytes = raw_oversized_tar_gz(ENTRY, MAX_EXTRACTED_BYTES + 1);
        let archive_path = write_archive(&source, &archive_bytes);
        let err = extract_linux_binary(&archive_path, ENTRY, target.path()).unwrap_err();
        assert!(err.to_string().contains("limit"));
        assert!(staging_entries(target.path()).is_empty());
    }

    #[test]
    fn rejects_duplicate_expected_entries() {
        let source = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let archive_bytes = build_tar_gz(&[
            TestEntry::Regular {
                path: ENTRY,
                data: b"first",
            },
            TestEntry::Regular {
                path: ENTRY,
                data: b"second",
            },
        ]);
        let archive_path = write_archive(&source, &archive_bytes);
        assert!(extract_linux_binary(&archive_path, ENTRY, target.path()).is_err());
        assert!(staging_entries(target.path()).is_empty());
    }
}

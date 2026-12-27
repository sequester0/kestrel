//! Release version parsing and comparison.

use kestrel_core::{CoreError, CoreResult};
use semver::Version;

/// Parses a GitHub release `Location` header into a stable SemVer release version.
///
/// `expected_prefix` must match `location` exactly before the version tag. Prereleases are
/// rejected so a stray prerelease tag can never be offered as an upgrade.
pub fn parse_release_tag_from_location(
    location: &str,
    expected_prefix: &str,
) -> CoreResult<Version> {
    let tag = location.strip_prefix(expected_prefix).ok_or_else(|| {
        CoreError::Provider(format!(
            "release redirect did not point at the expected repository tag: {location}"
        ))
    })?;
    if tag.is_empty() || tag.contains(['/', '?', '#', ' ', '\t', '\r', '\n']) {
        return Err(CoreError::Provider(format!(
            "invalid release tag in redirect location: {location}"
        )));
    }
    let version = Version::parse(tag)
        .map_err(|err| CoreError::Provider(format!("invalid release version `{tag}`: {err}")))?;
    if !version.pre.is_empty() {
        return Err(CoreError::Provider(format!(
            "release tag `{tag}` is a prerelease and cannot be offered as an update"
        )));
    }
    if !version.build.is_empty() {
        return Err(CoreError::Provider(format!(
            "release tag `{tag}` contains build metadata and cannot be offered as an update"
        )));
    }
    Ok(version)
}

/// Returns whether `latest` is strictly newer than `current`.
///
/// SemVer precedence orders `0.2.0` after `0.2.0-pre`, so users on prereleases are offered the
/// corresponding final release while equal and older versions are not.
pub fn is_newer(latest: &Version, current: &Version) -> bool {
    latest > current
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: &str = "https://github.com/sequester0/kestrel/releases/tag/v";

    fn parse(tag: &str) -> CoreResult<Version> {
        parse_release_tag_from_location(&format!("{PREFIX}{tag}"), PREFIX)
    }

    #[test]
    fn parses_a_newer_release_redirect() {
        let version = parse_release_tag_from_location(
            "https://github.com/sequester0/kestrel/releases/tag/v0.2.0",
            PREFIX,
        )
        .unwrap();
        assert_eq!(version, Version::new(0, 2, 0));
        assert!(is_newer(&version, &Version::parse("0.1.2").unwrap()));
    }

    #[test]
    fn compares_versions_newer_equal_and_older() {
        let current = Version::parse("0.1.2").unwrap();
        assert!(is_newer(&Version::parse("0.2.0").unwrap(), &current));
        assert!(is_newer(&Version::parse("0.1.3").unwrap(), &current));
        assert!(!is_newer(&Version::parse("0.1.2").unwrap(), &current));
        assert!(!is_newer(&Version::parse("0.1.1").unwrap(), &current));
        assert!(!is_newer(&Version::parse("0.0.9").unwrap(), &current));
    }

    #[test]
    fn prerelease_install_is_offered_the_final_release() {
        let current = Version::parse("0.2.0-pre").unwrap();
        let latest = parse("0.2.0").unwrap();
        assert!(is_newer(&latest, &current));
        assert!(!is_newer(&current, &current));
    }

    #[test]
    fn rejects_prerelease_tags() {
        assert!(parse("0.2.0-pre").is_err());
        assert!(parse("0.2.0-rc.1").is_err());
    }

    #[test]
    fn rejects_prerelease_redirect_with_full_url() {
        assert!(
            parse_release_tag_from_location(
                "https://github.com/sequester0/kestrel/releases/tag/v0.2.0-pre",
                PREFIX
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_malformed_tags() {
        for tag in [
            "",
            "0.2",
            "0.2.0.1",
            "abc",
            "0.2.0/extra",
            "0.2.0?x=1",
            "0.2.0+meta",
        ] {
            assert!(parse(tag).is_err(), "expected `{tag}` to be rejected");
        }
    }

    #[test]
    fn rejects_wrong_repository_or_host_locations() {
        let wrong_repo = "https://github.com/attacker/kestrel/releases/tag/v0.2.0";
        let wrong_host = "https://github.com.evil.com/sequester0/kestrel/releases/tag/v0.2.0";
        let http = "http://github.com/sequester0/kestrel/releases/tag/v0.2.0";
        assert!(parse_release_tag_from_location(wrong_repo, PREFIX).is_err());
        assert!(parse_release_tag_from_location(wrong_host, PREFIX).is_err());
        assert!(parse_release_tag_from_location(http, PREFIX).is_err());
    }

    #[test]
    fn prefix_is_parameterized_for_tests() {
        let prefix = "https://example.test/kestrel/releases/tag/v";
        let version = parse_release_tag_from_location(
            "https://example.test/kestrel/releases/tag/v1.4.0",
            prefix,
        )
        .unwrap();
        assert_eq!(version, Version::new(1, 4, 0));
    }
}

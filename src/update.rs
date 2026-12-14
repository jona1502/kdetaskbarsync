//! Update check: compares the running version with the latest GitHub release.
//!
//! Pure logic (version parsing, release parsing, install method detection) plus a thin `curl`
//! based fetch. No threads, no UI.

// Wired up in a later task.
#![allow(dead_code)]

/// A plain `major.minor.patch` version. The derived `Ord` compares field by field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

/// Parses `1.2.3` or `v1.2.3`. Pre-releases, missing parts and garbage yield `None`.
pub fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.');
    let major = parse_part(parts.next()?)?;
    let minor = parse_part(parts.next()?)?;
    let patch = parse_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        major,
        minor,
        patch,
    })
}

fn parse_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

/// The version this binary was built as.
pub fn current_version() -> Option<Version> {
    parse_version(env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(major: u64, minor: u64, patch: u64) -> Version {
        Version {
            major,
            minor,
            patch,
        }
    }

    #[test]
    fn parses_plain_and_prefixed_versions() {
        assert_eq!(parse_version("0.2.0"), Some(v(0, 2, 0)));
        assert_eq!(parse_version("v0.2.0"), Some(v(0, 2, 0)));
    }

    #[test]
    fn compares_numerically() {
        assert!(parse_version("0.10.0") > parse_version("0.2.0"));
    }

    #[test]
    fn rejects_invalid_versions() {
        assert_eq!(parse_version("0.3.0-rc1"), None);
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert_eq!(parse_version("a.b.c"), None);
        assert_eq!(parse_version("1..3"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn current_version_parses() {
        assert!(current_version().is_some());
    }
}

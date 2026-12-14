//! Update check: compares the running version with the latest GitHub release.
//!
//! Pure logic (version parsing, release parsing, install method detection) plus a thin `curl`
//! based fetch. No threads, no UI.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

/// The version this binary was built as, as text (`0.2.0`).
///
/// Debug builds accept `KDETASKBARSYNC_FAKE_VERSION=x.y.z` to pretend to be another version,
/// which makes the update banner testable. Release builds ignore it.
pub fn installed_version() -> String {
    #[cfg(debug_assertions)]
    if let Ok(fake) = std::env::var("KDETASKBARSYNC_FAKE_VERSION")
        && parse_version(&fake).is_some()
    {
        return fake.trim().trim_start_matches('v').to_string();
    }
    env!("CARGO_PKG_VERSION").to_string()
}

/// The running version.
pub fn current_version() -> Option<Version> {
    parse_version(&installed_version())
}

/// Only releases hosted in this repository are trusted.
const URL_PREFIX: &str = "https://github.com/jona1502/kdetaskbarsync/";

/// The interesting parts of a GitHub release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub version: Version,
    pub url: String,
    pub body: String,
}

#[derive(serde::Deserialize)]
struct RawRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Parses the JSON of the GitHub "latest release" API.
///
/// Drafts and pre-releases are rejected with an error (the `latest` endpoint never returns
/// them, so this is only a safety net). A `null` body becomes an empty string. The URL must
/// point into this repository, and the tag must be a plain `major.minor.patch` version.
pub fn parse_release(json: &str) -> Result<Release, String> {
    let raw: RawRelease =
        serde_json::from_str(json).map_err(|e| format!("invalid release JSON: {e}"))?;
    if raw.draft || raw.prerelease {
        return Err(format!(
            "release {} is a draft or pre-release",
            raw.tag_name
        ));
    }
    if !raw.html_url.starts_with(URL_PREFIX) {
        return Err(format!("unexpected release URL: {}", raw.html_url));
    }
    let version = parse_version(&raw.tag_name)
        .ok_or_else(|| format!("unrecognised release tag: {}", raw.tag_name))?;
    Ok(Release {
        tag: raw.tag_name,
        version,
        url: raw.html_url,
        body: raw.body.unwrap_or_default(),
    })
}

/// True when the release is strictly newer than `current`.
pub fn newer_than(release: &Release, current: Version) -> bool {
    release.version > current
}

/// How this binary was most likely installed (decides how an update can be applied).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    /// Under `/usr/`: owned by the package manager.
    Pacman,
    /// Under `$HOME/.local/bin/`: installed by the user's own script.
    UserLocal,
    /// Anything else, for example a `target/release` build.
    Unknown,
}

/// Classifies an executable path. Pure, so it can be tested without touching the system.
pub fn install_method_for(exe: &Path, home: Option<&Path>) -> InstallMethod {
    if exe.starts_with("/usr/") {
        return InstallMethod::Pacman;
    }
    if let Some(home) = home
        && exe.starts_with(home.join(".local/bin"))
    {
        return InstallMethod::UserLocal;
    }
    InstallMethod::Unknown
}

/// Classifies the running executable.
pub fn install_method() -> InstallMethod {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match std::env::current_exe() {
        Ok(exe) => install_method_for(&exe, home.as_deref()),
        Err(_) => InstallMethod::Unknown,
    }
}

const LATEST_URL: &str = "https://api.github.com/repos/jona1502/kdetaskbarsync/releases/latest";

/// Fetches the latest release JSON by running `curl` (no shell, separate arguments).
pub fn fetch_latest() -> Result<String, String> {
    let output = Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "--max-time", "15"])
        .args(["-H", "User-Agent: kdetaskbarsync"])
        .args(["-H", "Accept: application/vnd.github+json"])
        .arg(LATEST_URL)
        .output()
        .map_err(|e| format!("could not run curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "curl failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| "release response is not valid UTF-8".to_string())
}

/// True for URLs into this repository, the only ones the app opens.
pub fn is_trusted_url(url: &str) -> bool {
    url.starts_with(URL_PREFIX)
}

/// Opens a release page in the default browser with `xdg-open` (no shell). Returns at once;
/// a helper thread reaps the child so no zombie stays.
pub fn open_url(url: &str) -> Result<(), String> {
    if !is_trusted_url(url) {
        return Err(format!("untrusted URL: {url}"));
    }
    let mut child = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("xdg-open konnte nicht gestartet werden: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Fetches the latest release and returns it only when it is newer than this build.
pub fn check() -> Result<Option<Release>, String> {
    let current = current_version().ok_or("running version is not major.minor.patch")?;
    let release = parse_release(&fetch_latest()?)?;
    Ok(newer_than(&release, current).then_some(release))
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
    fn only_urls_of_this_repository_are_trusted() {
        assert!(is_trusted_url(
            "https://github.com/jona1502/kdetaskbarsync/releases/tag/v0.3.0"
        ));
        assert!(!is_trusted_url("https://github.com/jona1502/other/"));
        assert!(!is_trusted_url(
            "http://github.com/jona1502/kdetaskbarsync/"
        ));
        assert!(!is_trusted_url("file:///etc/passwd"));
        assert!(open_url("https://evil.example/").is_err());
    }

    #[test]
    fn current_version_parses() {
        assert!(current_version().is_some());
    }

    const FIXTURE: &str = include_str!("../tests/fixtures/release_latest.json");

    #[test]
    fn parses_release_fixture() {
        let r = parse_release(FIXTURE).expect("fixture parses");
        assert_eq!(r.tag, "v0.3.0");
        assert_eq!(r.version, v(0, 3, 0));
        assert!(r.url.starts_with(URL_PREFIX));
        assert!(r.body.contains("Changelog"));
        assert!(newer_than(&r, v(0, 2, 0)));
        assert!(!newer_than(&r, v(0, 3, 0)));
        assert!(!newer_than(&r, v(0, 10, 0)));
    }

    fn with(field: &str, value: &str) -> String {
        let mut json: serde_json::Value = serde_json::from_str(FIXTURE).expect("valid fixture");
        json[field] = serde_json::from_str(value).expect("valid value");
        json.to_string()
    }

    #[test]
    fn null_body_becomes_empty() {
        let r = parse_release(&with("body", "null")).expect("parses");
        assert_eq!(r.body, "");
    }

    #[test]
    fn rejects_foreign_url() {
        let json = with(
            "html_url",
            "\"https://evil.example/jona1502/kdetaskbarsync/\"",
        );
        assert!(parse_release(&json).is_err());
    }

    #[test]
    fn rejects_prerelease_draft_and_bad_tag() {
        assert!(parse_release(&with("prerelease", "true")).is_err());
        assert!(parse_release(&with("draft", "true")).is_err());
        assert!(parse_release(&with("tag_name", "\"v0.3.0-rc1\"")).is_err());
        assert!(parse_release("not json").is_err());
    }

    #[test]
    fn classifies_install_paths() {
        let home = Some(Path::new("/home/j"));
        let m = |p: &str, h| install_method_for(Path::new(p), h);
        assert_eq!(m("/usr/bin/kdetaskbarsync", home), InstallMethod::Pacman);
        assert_eq!(
            m("/home/j/.local/bin/kdetaskbarsync", home),
            InstallMethod::UserLocal
        );
        assert_eq!(
            m("/home/j/Dev/x/target/release/kdetaskbarsync", home),
            InstallMethod::Unknown
        );
        assert_eq!(
            m("/home/j/.local/bin/kdetaskbarsync", None),
            InstallMethod::Unknown
        );
        assert_eq!(m("/home/other/.local/bin/k", home), InstallMethod::Unknown);
    }
}

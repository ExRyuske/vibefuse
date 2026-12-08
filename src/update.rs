//! Application update check against GitHub Releases.
//!
//! Runs only when the user clicks "Check for updates" in Settings, using the
//! system HTTP helpers in [`crate::firmware`] to keep a TLS stack out of the
//! binary.

use serde::Deserialize;

use crate::firmware::{self, Version};
use crate::tr;

pub const RELEASES_PAGE: &str = "https://github.com/ExRyuske/vibefuse/releases/latest";
const LATEST_API: &str = "https://api.github.com/repos/ExRyuske/vibefuse/releases/latest";

pub fn current() -> Option<Version> {
    Version::parse(env!("CARGO_PKG_VERSION"))
}

pub fn latest_in(json: &str) -> Option<Version> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }

    let release: Release = serde_json::from_str(json).ok()?;
    let tag = release.tag_name.trim();
    let tag = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let version = tag.split(['-', '+']).next()?;
    Version::parse(version)
}

/// Asks GitHub for the latest VibeFuse release. Blocks for a few seconds.
pub fn fetch_latest() -> Result<Version, String> {
    let body = firmware::fetch_text(LATEST_API, &tr!("GitHub did not answer"))?;
    latest_in(&body).ok_or_else(|| tr!("GitHub lists no VibeFuse release"))
}

/// Opens the latest release page in the browser.
pub fn open_page() -> Result<(), String> {
    firmware::open_url(RELEASES_PAGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_tags() {
        assert_eq!(
            latest_in(r#"{"tag_name":"v1.0.5"}"#),
            Version::parse("1.0.5")
        );
        assert_eq!(
            latest_in(r#"{"tag_name":"1.2.3"}"#),
            Version::parse("1.2.3")
        );
        assert_eq!(
            latest_in(r#"{"tag_name":"v1.2.3-rc.1"}"#),
            Version::parse("1.2.3")
        );
        assert_eq!(latest_in(r#"{"name":"no tag"}"#), None);
        assert_eq!(latest_in("not json"), None);
    }

    #[test]
    fn current_version_parses() {
        assert!(current().is_some());
    }
}

use std::process::Command;

use semver::Version;
use serde::Deserialize;

const REPOSITORY: &str = "kevinvargasl/teams-notes-app";

pub(super) struct AvailableUpdate {
    pub(super) version: Version,
    pub(super) url: String,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

pub(super) fn check() -> Option<AvailableUpdate> {
    let output = Command::new("/usr/bin/curl")
        .args(["--disable", "--fail", "--silent", "--max-time", "5"])
        .args(["--header", "Accept: application/vnd.github+json"])
        .arg(format!(
            "https://api.github.com/repos/{REPOSITORY}/releases/latest"
        ))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    available_update(&output.stdout, env!("CARGO_PKG_VERSION"))
}

fn available_update(response: &[u8], installed: &str) -> Option<AvailableUpdate> {
    let release: Release = serde_json::from_slice(response).ok()?;
    let tag = &release.tag_name;
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()?;
    let installed = Version::parse(installed).ok()?;
    if !version.pre.is_empty() || !version.cmp_precedence(&installed).is_gt() {
        return None;
    }
    Some(AvailableUpdate {
        version,
        url: format!("https://github.com/{REPOSITORY}/releases/tag/{tag}"),
    })
}

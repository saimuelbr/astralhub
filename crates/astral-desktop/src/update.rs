// update checker for astral hub.
// native github api integration, semantic version comparison, dismiss persistence.

use anyhow::Result;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::open_url;
use crate::tray::project_root;

/// application version from cargo metadata.
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// github api endpoint for the latest release.
const GITHUB_API_URL: &str = "https://api.github.com/repos/saimuelbr/astralhub/releases/latest";

/// expected host for release urls.
const RELEASE_HOST: &str = "github.com";
/// expected path prefix for release urls.
const RELEASE_PATH_PREFIX: &str = "/saimuelbr/astralhub/releases/";

/// user-agent for github api requests.
const USER_AGENT: &str = concat!("AstralHub/", env!("CARGO_PKG_VERSION"));

/// http timeout for the update check request.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// dismiss store file name.
const DISMISS_FILE: &str = "update-dismissed.json";

/// a dismissed release entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DismissEntry {
    version: String,
    dismissed_at: i64,
}

/// in-memory guard so the checker runs at most once per application launch.
static CHECK_RAN: AtomicBool = AtomicBool::new(false);

/// github release response subset.
#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    name: Option<String>,
    #[allow(dead_code)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// information about an available update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub release_name: Option<String>,
    pub html_url: String,
}

/// run the update check asynchronously, once per launch.
/// returns none on any failure (network, parse, no update, dismissed) so the
/// app never crashes or shows a false notification.
pub async fn check() -> Option<UpdateInfo> {
    if CHECK_RAN.swap(true, Ordering::SeqCst) {
        return None;
    }

    let client = Client::builder()
        .timeout(HTTP_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .ok()?;

    let response = client
        .get(GITHUB_API_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    let body = response.text().await.ok()?;
    evaluate(
        &body,
        CURRENT_VERSION,
        &load_dismissed(&dismiss_path()).await,
    )
}

/// pure evaluation of a github release payload against the current version.
/// separates parsing/validation from the network so tests can mock responses.
fn evaluate(body: &str, current_version: &str, dismissed: &[DismissEntry]) -> Option<UpdateInfo> {
    let release: GitHubRelease = serde_json::from_str(body).ok()?;

    // only published stable releases notify.
    if release.draft || release.prerelease {
        return None;
    }

    let url = release.html_url.trim().to_string();
    if !is_trusted_release_url(&url) {
        return None;
    }

    let latest = normalize_tag(&release.tag_name);
    if !is_newer(latest, current_version) {
        return None;
    }

    if dismissed.iter().any(|entry| entry.version == latest) {
        return None;
    }

    Some(UpdateInfo {
        current: current_version.to_string(),
        latest: latest.to_string(),
        release_name: release.name,
        html_url: url,
    })
}

/// persist the dismissal of a specific release version (best-effort).
pub async fn dismiss(version: &str) {
    let _ = save_dismissed(&dismiss_path(), version).await;
}

/// open the release url in the system browser and persist the dismissal.
pub fn open_and_dismiss(url: &str, version: &str) {
    open_url(url);
    let version = version.to_string();
    tokio::spawn(async move { dismiss(&version).await });
}

/// strip a leading `v` from a release tag.
fn normalize_tag(tag: &str) -> &str {
    tag.trim().trim_start_matches('v')
}

/// release url must be https on github.com under the configured repo's releases.
pub(crate) fn is_trusted_release_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str() == Some(RELEASE_HOST)
        && parsed.path().starts_with(RELEASE_PATH_PREFIX)
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

/// semantic version comparison on major.minor.patch.
/// returns true only when `a` is strictly newer than `b`.
fn is_newer(a: &str, b: &str) -> bool {
    let parse = |version: &str| -> Vec<u64> {
        let core = version.split(['-', '+']).next().unwrap_or("");
        core.split('.')
            .map(|part| {
                part.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect()
    };
    let mut va = parse(a);
    let mut vb = parse(b);
    let len = va.len().max(vb.len()).min(3).max(1);
    va.resize(len, 0);
    vb.resize(len, 0);
    for i in 0..len {
        match va[i].cmp(&vb[i]) {
            std::cmp::Ordering::Greater => return true,
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Equal => {}
        }
    }
    false
}

/// load dismissed entries from the given path; empty on any error.
async fn load_dismissed(path: &Path) -> Vec<DismissEntry> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// save a dismissed version to disk (temp file + rename).
async fn save_dismissed(path: &Path, version: &str) -> Result<()> {
    let mut entries = load_dismissed(path).await;
    if entries.iter().any(|entry| entry.version == version) {
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    entries.push(DismissEntry {
        version: version.to_string(),
        dismissed_at: now,
    });
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let json = serde_json::to_vec(&entries)?;
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, json).await?;
    tokio::fs::rename(tmp, path).await?;
    Ok(())
}

/// path to the dismiss store file.
fn dismiss_path() -> PathBuf {
    project_root().join("data").join(DISMISS_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_json(tag: &str, url: &str) -> String {
        format!(
            r#"{{"tag_name":"{tag}","html_url":"{url}","name":"Astral Hub {tag}","body":"notes","draft":false,"prerelease":false}}"#
        )
    }

    const GOOD_URL: &str = "https://github.com/saimuelbr/astralhub/releases/tag/v0.4.0";

    #[test]
    fn identical_version_no_update() {
        let json = release_json("v0.1.0", GOOD_URL);
        assert!(evaluate(&json, "0.1.0", &[]).is_none());
    }

    #[test]
    fn newer_patch_update() {
        let json = release_json("v0.1.1", GOOD_URL);
        let info = evaluate(&json, "0.1.0", &[]).unwrap();
        assert_eq!(info.latest, "0.1.1");
        assert_eq!(info.current, "0.1.0");
        assert_eq!(info.html_url, GOOD_URL);
    }

    #[test]
    fn newer_minor_update() {
        let json = release_json("v0.4.0", GOOD_URL);
        let info = evaluate(&json, "0.1.0", &[]).unwrap();
        assert_eq!(info.latest, "0.4.0");
    }

    #[test]
    fn newer_major_update() {
        let json = release_json("v1.0.0", GOOD_URL);
        let info = evaluate(&json, "0.4.0", &[]).unwrap();
        assert_eq!(info.latest, "1.0.0");
    }

    #[test]
    fn older_version_no_update() {
        let json = release_json("v0.1.0", GOOD_URL);
        assert!(evaluate(&json, "0.4.0", &[]).is_none());
    }

    #[test]
    fn v_prefix_handled() {
        // tag has v, current does not; both normalize.
        assert!(evaluate(&release_json("v0.4.0", GOOD_URL), "0.4.0", &[]).is_none());
        assert!(evaluate(&release_json("v0.1.0", GOOD_URL), "0.1.0", &[]).is_none());
        assert!(evaluate(&release_json("v0.4.0", GOOD_URL), "0.1.0", &[]).is_some());
    }

    #[test]
    fn invalid_semver_tag_rejected() {
        let json = release_json("not-a-version", GOOD_URL);
        // parsed as 0.0.0; not newer than 0.1.0.
        assert!(evaluate(&json, "0.1.0", &[]).is_none());
    }

    #[test]
    fn prerelease_rejected() {
        let json = r#"{"tag_name":"v9.0.0","html_url":"https://github.com/saimuelbr/astralhub/releases/tag/v9.0.0","draft":false,"prerelease":true}"#;
        assert!(evaluate(json, "0.1.0", &[]).is_none());
    }

    #[test]
    fn draft_rejected() {
        let json = r#"{"tag_name":"v9.0.0","html_url":"https://github.com/saimuelbr/astralhub/releases/tag/v9.0.0","draft":true,"prerelease":false}"#;
        assert!(evaluate(json, "0.1.0", &[]).is_none());
    }

    #[test]
    fn missing_html_url_rejected() {
        let json = r#"{"tag_name":"v9.0.0","draft":false,"prerelease":false}"#;
        assert!(evaluate(json, "0.1.0", &[]).is_none());
    }

    #[test]
    fn untrusted_url_rejected() {
        let http = release_json(
            "v9.0.0",
            "http://github.com/saimuelbr/astralhub/releases/tag/v9.0.0",
        );
        assert!(evaluate(&http, "0.1.0", &[]).is_none());
        let evil = release_json(
            "v9.0.0",
            "https://evil.com/saimuelbr/astralhub/releases/tag/v9.0.0",
        );
        assert!(evaluate(&evil, "0.1.0", &[]).is_none());
        let other = release_json(
            "v9.0.0",
            "https://github.com/other/repo/releases/tag/v9.0.0",
        );
        assert!(evaluate(&other, "0.1.0", &[]).is_none());
    }

    #[test]
    fn invalid_json_rejected() {
        assert!(evaluate("not json", "0.1.0", &[]).is_none());
    }

    #[test]
    fn dismissed_version_hidden() {
        let json = release_json("v0.4.0", GOOD_URL);
        let dismissed = vec![DismissEntry {
            version: "0.4.0".to_string(),
            dismissed_at: 1,
        }];
        assert!(evaluate(&json, "0.1.0", &dismissed).is_none());
    }

    #[test]
    fn newer_release_after_dismissal_shows() {
        let dismissed = vec![DismissEntry {
            version: "0.4.0".to_string(),
            dismissed_at: 1,
        }];
        let json = release_json(
            "v0.3.0",
            "https://github.com/saimuelbr/astralhub/releases/tag/v0.3.0",
        );
        assert!(evaluate(&json, "0.1.0", &dismissed).is_some());
    }

    #[tokio::test]
    async fn dismiss_persistence_roundtrip() {
        let dir = std::env::temp_dir().join(format!("astral-update-test-{}", std::process::id()));
        let path = dir.join("update-dismissed.json");
        let _ = std::fs::remove_file(&path);

        save_dismissed(&path, "0.4.0").await.unwrap();
        let entries = load_dismissed(&path).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].version, "0.4.0");

        // idempotent: same version is not duplicated.
        save_dismissed(&path, "0.4.0").await.unwrap();
        assert_eq!(load_dismissed(&path).await.len(), 1);

        // newer version is appended.
        save_dismissed(&path, "0.3.0").await.unwrap();
        assert_eq!(load_dismissed(&path).await.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_compare_basics() {
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(is_newer("0.4.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.4.0"));
    }
}

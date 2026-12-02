//! Self-update for the AppImage from the project's GitHub releases.
//!
//! Only the public releases API is contacted; nothing about the user is
//! sent beyond the generic `DriftFolderSync/<version>` user agent.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use futures::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::paths;

const LATEST: &str = "https://api.github.com/repos/OnepointConsultingLtd/DriftFolderSync/releases/latest";
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    pub notes_url: String,
    appimage_url: String,
    sha256_url: String,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().trim_start_matches('v');
    let mut it = v.split(['.', '-', '+']).map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next().flatten().unwrap_or(0)))
}

pub fn newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn client() -> Result<reqwest::Client> {
    let cfg = Config::load().unwrap_or_default();
    crate::daemon::http_client(&cfg)
}

/// The latest release, if it is newer than this build and has an AppImage.
pub async fn check() -> Result<Option<Release>> {
    let r: GhRelease = client()?
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let _ = std::fs::write(stamp(), b"");
    if r.draft || r.prerelease || !newer(&r.tag_name, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let find = |suffix: &str| r.assets.iter().find(|a| a.name.ends_with(suffix)).map(|a| a.browser_download_url.clone());
    let (Some(appimage_url), Some(sha256_url)) = (find("-x86_64.AppImage"), find("-x86_64.AppImage.sha256")) else {
        return Ok(None);
    };
    Ok(Some(Release {
        version: r.tag_name.trim_start_matches('v').to_string(),
        notes_url: r.html_url,
        appimage_url,
        sha256_url,
    }))
}

fn stamp() -> PathBuf {
    paths::data_dir().join("last-update-check")
}

/// True if updates are enabled and the last check was over a day ago.
pub fn due() -> bool {
    if paths::appimage().is_none() || !Config::load().map(|c| c.general.check_for_updates).unwrap_or(true) {
        return false;
    }
    std::fs::metadata(stamp())
        .and_then(|m| m.modified())
        .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > CHECK_EVERY)
        .unwrap_or(true)
}

/// Download `rel`, verify its checksum and replace the running AppImage
/// file. The new version runs from the next start.
pub async fn apply(rel: &Release, progress: impl Fn(u64, u64)) -> Result<PathBuf> {
    let target = paths::appimage().context("updates are only possible for the AppImage")?;
    let http = client()?;
    let sums = http.get(&rel.sha256_url).send().await?.error_for_status()?.text().await?;
    let want = sums.split_whitespace().next().context("empty checksum file")?.to_ascii_lowercase();
    let part = part_path(&target);
    let resp = http.get(&rel.appimage_url).send().await?.error_for_status()?;
    let total = resp.content_length().unwrap_or(0);
    let res: Result<()> = async {
        use std::io::Write;
        let mut f = std::fs::File::create(&part).with_context(|| format!("writing {}", part.display()))?;
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            hasher.update(&chunk);
            f.write_all(&chunk)?;
            done += chunk.len() as u64;
            progress(done, total);
        }
        f.sync_all()?;
        let got: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if got != want {
            bail!("the download is damaged (checksum mismatch); nothing was changed");
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&part, &target).with_context(|| format!("replacing {}", target.display()))?;
    Ok(target)
}

fn part_path(target: &Path) -> PathBuf {
    let mut s = target.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("v0.1.10", "0.1.9"));
        assert!(newer("v0.2.0", "0.1.9"));
        assert!(!newer("v0.1.2", "0.1.2"));
        assert!(!newer("v0.1.1", "0.1.2"));
        assert!(!newer("nightly", "0.1.2"));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
    }
}

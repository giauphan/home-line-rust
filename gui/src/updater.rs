use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_REPO: &str = "giauphan/home-line-rust";

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub download_url: String,
    pub asset_name: String,
    pub html_url: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// Remove leftover `.old` / `.new` binary files from a previous in-place upgrade.
/// Never touches `lines.json` or `relay.env`.
pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let old_path = append_suffix(&exe, ".old");
        let new_path = append_suffix(&exe, ".new");
        let _ = fs::remove_file(old_path);
        let _ = fs::remove_file(new_path);
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn parse_semver(s: &str) -> (u64, u64, u64) {
    let trimmed = s.trim().trim_start_matches('v').trim_start_matches('V');
    let main = trimmed.split('-').next().unwrap_or(trimmed);
    let mut parts = main.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

pub fn is_newer(remote_tag: &str, current: &str) -> bool {
    parse_semver(remote_tag) > parse_semver(current)
}

pub fn check_latest_release(repo: &str) -> Result<Option<ReleaseInfo>, String> {
    let repo_clean = repo.trim().trim_matches('/');
    if repo_clean.is_empty() || !repo_clean.contains('/') {
        return Err("Invalid GitHub repository (expected owner/repo)".to_string());
    }
    let url = format!("https://api.github.com/repos/{repo_clean}/releases/latest");
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent(format!("FreeHomeLine/{CURRENT_VERSION}"))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("Network error: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("GitHub API HTTP {}", resp.status().as_u16()));
    }

    let rel: GithubRelease = resp
        .json()
        .map_err(|e| format!("Invalid GitHub release JSON: {e}"))?;

    if !is_newer(&rel.tag_name, CURRENT_VERSION) {
        return Ok(None);
    }

    let asset = pick_asset(&rel.assets).ok_or_else(|| {
        format!(
            "Release {} has no compatible binary asset",
            rel.tag_name
        )
    })?;

    Ok(Some(ReleaseInfo {
        version: rel.tag_name.trim_start_matches('v').to_string(),
        tag_name: rel.tag_name,
        download_url: asset.browser_download_url.clone(),
        asset_name: asset.name.clone(),
        html_url: rel.html_url,
    }))
}

fn pick_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    #[cfg(target_os = "windows")]
    {
        assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("FreeHomeLine-Windows-x64.exe"))
            .or_else(|| {
                assets
                    .iter()
                    .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
            })
    }
    #[cfg(not(target_os = "windows"))]
    {
        assets
            .iter()
            .find(|a| a.name.to_ascii_lowercase().contains("linux"))
            .or_else(|| assets.first())
    }
}

/// Downloads the new executable next to the current binary, swaps it in place
/// without touching `lines.json` or `relay.env`, and launches the new executable.
pub fn download_and_apply_update(info: &ReleaseInfo) -> Result<PathBuf, String> {
    let current_exe =
        std::env::current_exe().map_err(|e| format!("Cannot locate current EXE: {e}"))?;
    let new_path = append_suffix(&current_exe, ".new");
    let old_path = append_suffix(&current_exe, ".old");

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent(format!("FreeHomeLine/{CURRENT_VERSION}"))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp = client
        .get(&info.download_url)
        .send()
        .map_err(|e| format!("Download failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Download HTTP {}", resp.status().as_u16()));
    }

    let bytes = resp
        .bytes()
        .map_err(|e| format!("Failed reading download stream: {e}"))?;

    if bytes.len() < 100_000 {
        return Err(format!(
            "Downloaded file is unexpectedly small ({} bytes); aborting upgrade",
            bytes.len()
        ));
    }

    #[cfg(target_os = "windows")]
    if bytes.len() < 2 || &bytes[0..2] != b"MZ" {
        return Err("Downloaded file is not a valid Windows EXE (missing MZ header)".to_string());
    }

    fs::write(&new_path, &bytes).map_err(|e| format!("Failed writing {}: {e}", new_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&new_path, fs::Permissions::from_mode(0o755));
    }

    // Remove any stale .old file, rename running EXE -> .old, move .new -> current EXE.
    let _ = fs::remove_file(&old_path);
    fs::rename(&current_exe, &old_path)
        .map_err(|e| format!("Failed moving current EXE aside: {e}"))?;

    if let Err(e) = fs::rename(&new_path, &current_exe) {
        // Roll back so the user is never left without an executable.
        let _ = fs::rename(&old_path, &current_exe);
        return Err(format!("Failed installing new EXE: {e}"));
    }

    let mut cmd = Command::new(&current_exe);
    if let Some(dir) = current_exe.parent() {
        cmd.current_dir(dir);
    }
    cmd.spawn()
        .map_err(|e| format!("Updated EXE installed, but relaunch failed: {e}"))?;

    Ok(current_exe)
}

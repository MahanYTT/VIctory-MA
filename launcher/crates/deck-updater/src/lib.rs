//! GitHub Releases client and atomic downloader for `MahanYTT/VIctory-MA`.
//!
//! Strictly downloads only the open-source `victory.exe` release asset (never
//! game dumps, archives, or proprietary SDK payloads).

use deck_core::{DeckError, ReleaseInfo, VICTORY_ASSET_NAME, VICTORY_REPO};
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
    pub bytes_per_sec: f64,
}

impl DownloadProgress {
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.downloaded as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }
}

fn client() -> Result<reqwest::Client, DeckError> {
    reqwest::Client::builder()
        .user_agent("victory-deck/0.1")
        .build()
        .map_err(|e| DeckError::Network(e.to_string()))
}

pub async fn fetch_releases() -> Result<Vec<ReleaseInfo>, DeckError> {
    let url = format!("https://api.github.com/repos/{VICTORY_REPO}/releases?per_page=8");
    let resp = client()?
        .get(&url)
        .send()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?;

    if !resp.status().is_success() {
        return Err(DeckError::Network(format!("GitHub returned {}", resp.status())));
    }

    let raw: Vec<GhRelease> = resp
        .json()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?;

    let mut out = Vec::new();
    for rel in raw {
        let Some(asset) = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(VICTORY_ASSET_NAME))
        else {
            continue;
        };
        if !asset.browser_download_url.starts_with("https://") {
            continue;
        }
        let sha256_url = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
            .map(|a| a.browser_download_url.clone())
            .filter(|u| u.starts_with("https://"));

        out.push(ReleaseInfo {
            tag: rel.tag_name,
            name: rel.name,
            published_at: rel.published_at.chars().take(10).collect(),
            body_summary: summarize_notes(&rel.body),
            asset_name: asset.name.clone(),
            asset_url: asset.browser_download_url.clone(),
            asset_size: asset.size,
            sha256_url,
        });
    }
    Ok(out)
}

/// Condenses raw release markdown into up to 3 short human lines.
pub fn summarize_notes(body: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for raw in body.lines() {
        let s = raw
            .trim()
            .trim_start_matches(['-', '*', '•', '#'])
            .trim();
        if s.len() < 10 || s.starts_with('<') || s.starts_with('|') || s.starts_with("http") {
            continue;
        }
        let cleaned = s.replace("**", "").replace('`', "");
        let short = if cleaned.chars().count() > 74 {
            format!("{}…", cleaned.chars().take(73).collect::<String>())
        } else {
            cleaned
        };
        lines.push(short);
        if lines.len() == 3 {
            break;
        }
    }
    if lines.is_empty() {
        lines.push("Performance and stability improvements.".into());
    }
    lines
}

/// Downloads `release.asset_url` to `<dest>.download.tmp`, checks size + optional SHA-256,
/// backs up the previous exe to `.bak`, and atomically moves the new exe into place.
pub async fn download_and_install<F>(
    release: &ReleaseInfo,
    dest: &Path,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<PathBuf, DeckError>
where
    F: FnMut(DownloadProgress),
{
    if !release.asset_url.starts_with("https://") {
        return Err(DeckError::Network("refusing non-HTTPS download URL".into()));
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let tmp_path = dest.with_extension("download.tmp");
    let expected_sha = if let Some(ref sha_url) = release.sha256_url {
        fetch_expected_sha256(sha_url, &release.asset_name).await.ok().flatten()
    } else {
        None
    };

    let http = client()?;
    let resp = http
        .get(&release.asset_url)
        .send()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(DeckError::Network(format!("Download returned {}", resp.status())));
    }

    let total = resp.content_length().unwrap_or(release.asset_size);
    let mut file = tokio::fs::File::create(&tmp_path).await?;
    let mut stream = resp.bytes_stream();
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now();

    while let Some(chunk) = stream.next().await {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(DeckError::Network("Download paused".into()));
        }
        let bytes = chunk.map_err(|e| DeckError::Network(e.to_string()))?;
        file.write_all(&bytes).await?;
        hasher.update(&bytes);
        downloaded += bytes.len() as u64;

        if last_emit.elapsed().as_millis() >= 60 || downloaded == total {
            let elapsed = started.elapsed().as_secs_f64().max(0.01);
            on_progress(DownloadProgress {
                downloaded,
                total,
                bytes_per_sec: downloaded as f64 / elapsed,
            });
            last_emit = Instant::now();
        }
    }
    file.flush().await?;
    drop(file);

    if release.asset_size > 0 && downloaded != release.asset_size {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(DeckError::Network(format!(
            "Size mismatch: expected {} bytes, got {downloaded}",
            release.asset_size
        )));
    }

    if let Some(expected) = expected_sha {
        let actual = format!("{:x}", hasher.finalize());
        if !actual.eq_ignore_ascii_case(&expected) {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(DeckError::Checksum { expected, actual });
        }
    }

    let bak = dest.with_extension("exe.bak");
    if dest.exists() {
        let _ = tokio::fs::remove_file(&bak).await;
        tokio::fs::rename(dest, &bak).await?;
    }
    if let Err(err) = tokio::fs::rename(&tmp_path, dest).await {
        // Restore previous executable if atomic swap fails.
        if bak.exists() {
            let _ = tokio::fs::rename(&bak, dest).await;
        }
        return Err(DeckError::Io(err));
    }
    Ok(dest.to_path_buf())
}

async fn fetch_expected_sha256(url: &str, asset_name: &str) -> Result<Option<String>, DeckError> {
    let text = client()?
        .get(url)
        .send()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?
        .text()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?;

    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(hash), Some(name)) = (parts.next(), parts.next())
            && name.trim_start_matches('*').eq_ignore_ascii_case(asset_name)
            && hash.len() == 64
        {
            return Ok(Some(hash.to_string()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_notes_strips_markdown_and_caps_at_three() {
        let raw = "## Highlights\n- **Faster start** when loading\n- Cleaner `HDR` controls\n- Fixed 8 GB stutter\n- Fourth line ignored\n";
        let out = summarize_notes(raw);
        assert_eq!(out.len(), 3);
        assert!(!out[1].contains('`'));
        assert!(!out[0].contains("**"));
    }
}

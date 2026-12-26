//! GitHub Releases client and atomic downloader for `MahanYTT/VIctory-MA`.
//!
//! Strictly downloads only the open-source `victory.exe` release asset (never
//! game dumps, archives, or proprietary SDK payloads).

use deck_core::{DeckError, ReleaseInfo, VICTORY_ASSET_NAME, VICTORY_REPO};
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

/// Minimum plausible size for a real `victory.exe` binary.
pub const MIN_ASSET_BYTES: u64 = 65_536;

/// Parsed release version supporting `vYYYY.MM.DD-ma.N` and simple `MAJOR.MINOR.PATCH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReleaseVersion {
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub build: u32,
}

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
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

/// Primary SHA-256 digests reported directly by GitHub's `assets[].digest` field,
/// keyed by `browser_download_url` so `deck-core::ReleaseInfo` stays unchanged.
fn digest_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn store_cached_digest(url: &str, digest: Option<String>) {
    let mut cache = digest_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(d) = digest {
        cache.insert(url.to_owned(), d);
    } else {
        cache.remove(url);
    }
}

fn cached_digest(url: &str) -> Option<String> {
    digest_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(url)
        .cloned()
}

/// Whether `release` publishes a SHA-256 that [`download_and_install`] can hold
/// the file to; without one it refuses the download.
pub fn has_digest(release: &ReleaseInfo) -> bool {
    cached_digest(&release.asset_url).is_some() || release.sha256_url.is_some()
}

pub fn is_allowed_download_url(url: &str) -> bool {
    url.starts_with("https://github.com/") || url.starts_with("https://objects.githubusercontent.com/")
}

/// Parses a GitHub asset digest of the form `"sha256:<64 hex digits>"`.
pub fn parse_sha256_digest(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 7 + 64 {
        return None;
    }
    let (prefix, hex) = trimmed.split_at(7);
    if !prefix.eq_ignore_ascii_case("sha256:") {
        return None;
    }
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(hex.to_ascii_lowercase())
}

/// Parses `vYYYY.MM.DD-ma.N` (numeric `ma.N` so `ma.10 > ma.9`) or simple `MAJOR.MINOR.PATCH`.
pub fn parse_release_version(tag: &str) -> Option<ReleaseVersion> {
    let s = tag.trim();
    let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
    if s.is_empty() {
        return None;
    }
    // Primary format: YYYY.MM.DD-ma.N
    if let Some((date_part, rest)) = s.split_once('-') {
        let lower_rest = rest.to_ascii_lowercase();
        let build_str = lower_rest.strip_prefix("ma.")?;
        if build_str.is_empty() || !build_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut parts = date_part.split('.');
        let year = parts.next()?.parse::<u32>().ok()?;
        let month = parts.next()?.parse::<u32>().ok()?;
        let day = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        let build = build_str.parse::<u32>().ok()?;
        return Some(ReleaseVersion {
            year,
            month,
            day,
            build,
        });
    }
    // Fallback simple semver: MAJOR.MINOR.PATCH
    let mut parts = s.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(ReleaseVersion {
        year: major,
        month: minor,
        day: patch,
        build: 0,
    })
}

/// Returns `true` only when both versions parse cleanly, `current` is neither
/// `"unknown"` nor `-dirty`, and `candidate > current`.
pub fn is_newer_release(current: &str, candidate: &str) -> bool {
    let cur = current.trim();
    if cur.eq_ignore_ascii_case("unknown") || cur.ends_with("-dirty") {
        return false;
    }
    let (Some(cur_v), Some(cand_v)) = (parse_release_version(cur), parse_release_version(candidate))
    else {
        return false;
    };
    cand_v > cur_v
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
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert(
        "X-GitHub-Api-Version",
        reqwest::header::HeaderValue::from_static("2022-11-28"),
    );
    reqwest::Client::builder()
        .user_agent("victory-ma/1")
        .default_headers(headers)
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| DeckError::Network(e.to_string()))
}

pub async fn fetch_releases() -> Result<Vec<ReleaseInfo>, DeckError> {
    let url = format!("https://api.github.com/repos/{VICTORY_REPO}/releases?per_page=12");
    let resp = client()?
        .get(&url)
        .send()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?;

    if matches!(resp.status().as_u16(), 403 | 429) {
        return Err(DeckError::Network(
            "GitHub rate limit reached; try again shortly".into(),
        ));
    }
    if !resp.status().is_success() {
        return Err(DeckError::Network(format!("GitHub returned {}", resp.status())));
    }

    let raw: Vec<GhRelease> = resp
        .json()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?;

    let mut out = Vec::new();
    for rel in raw {
        if rel.draft || rel.prerelease {
            continue;
        }
        let Some(asset) = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(VICTORY_ASSET_NAME))
        else {
            continue;
        };
        if !is_allowed_download_url(&asset.browser_download_url) {
            continue;
        }
        let parsed_digest = asset.digest.as_deref().and_then(parse_sha256_digest);
        store_cached_digest(&asset.browser_download_url, parsed_digest);

        let sha256_url = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
            .map(|a| a.browser_download_url.clone())
            .filter(|u| is_allowed_download_url(u));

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

    out.sort_by(|a, b| match (parse_release_version(&a.tag), parse_release_version(&b.tag)) {
        (Some(va), Some(vb)) => vb.cmp(&va),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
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

/// Verifies that `path` is a plausible x86-64 PE executable (`>= 65_536` bytes,
/// `MZ` header, valid `e_lfanew` pointing to `PE\0\0`, `Machine == 0x8664`).
pub fn verify_pe64(path: &Path) -> Result<(), DeckError> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len < MIN_ASSET_BYTES {
        return Err(DeckError::Parse(format!(
            "Downloaded binary too small ({len} bytes < {MIN_ASSET_BYTES})"
        )));
    }
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos)?;
    if &dos[0..2] != b"MZ" {
        return Err(DeckError::Parse("Downloaded binary missing MZ header".into()));
    }
    let e_lfanew = u32::from_le_bytes([dos[0x3c], dos[0x3d], dos[0x3e], dos[0x3f]]);
    let pe_end = e_lfanew
        .checked_add(6)
        .map(u64::from)
        .filter(|&end| e_lfanew >= 0x40 && end <= len)
        .ok_or_else(|| DeckError::Parse("Invalid PE header offset (e_lfanew)".into()))?;
    let _ = pe_end;
    file.seek(SeekFrom::Start(u64::from(e_lfanew)))?;
    let mut sig = [0u8; 6];
    file.read_exact(&mut sig)?;
    if &sig[0..4] != b"PE\0\0" {
        return Err(DeckError::Parse("Downloaded binary missing PE signature".into()));
    }
    let machine = u16::from_le_bytes([sig[4], sig[5]]);
    if machine != 0x8664 {
        return Err(DeckError::Parse(format!(
            "Downloaded binary is not x86-64 (Machine={machine:#06x})"
        )));
    }
    Ok(())
}

fn unique_sibling(dest: &Path, suffix: &str) -> PathBuf {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("victory.exe");
    let epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();
    let cand = parent.join(format!("{fname}.{pid}.{epoch_ms}.{suffix}"));
    if !cand.exists() {
        return cand;
    }
    for n in 1u32.. {
        let next = parent.join(format!("{fname}.{pid}.{epoch_ms}-{n}.{suffix}"));
        if !next.exists() {
            return next;
        }
    }
    unreachable!()
}

/// Removes stale sibling `*.old`, `*.exe.bak`, and `*.download.tmp` files left
/// beside `exe_path`, ignoring files that are missing or still locked by Windows.
/// Returns `(removed, remaining)` where `remaining` counts matching files that
/// could not yet be deleted (e.g. an outgoing process still exiting).
pub fn cleanup_stale_update_files_report(exe_path: &Path) -> (usize, usize) {
    let parent = exe_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(fname) = exe_path.file_name().and_then(|n| n.to_str()) else {
        return (0, 0);
    };
    let lower_fname = fname.to_ascii_lowercase();
    let lower_stem = exe_path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or(fname)
        .to_ascii_lowercase();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return (0, 0);
    };
    let mut removed = 0usize;
    let mut remaining = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower == lower_fname {
            continue;
        }
        let matches_prefix =
            lower.starts_with(&format!("{lower_fname}.")) || lower.starts_with(&format!("{lower_stem}."));
        let is_stale_ext = lower.ends_with(".old")
            || lower.ends_with(".exe.bak")
            || lower.ends_with(".download.tmp");
        if matches_prefix && is_stale_ext {
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => remaining += 1,
            }
        }
    }
    (removed, remaining)
}

/// Removes stale sibling `*.old`, `*.exe.bak`, and `*.download.tmp` files left
/// beside `exe_path`, ignoring files that are missing or still locked by Windows.
pub fn cleanup_stale_update_files(exe_path: &Path) -> usize {
    cleanup_stale_update_files_report(exe_path).0
}

/// Writes a tiny post-update marker under `victory_home` so the relaunched
/// single-exe displays an `"Updated to <tag>"` toast without passing CLI args.
pub fn write_updated_marker(victory_home: &Path, tag: &str) {
    if std::fs::create_dir_all(victory_home).is_ok() {
        let _ = std::fs::write(victory_home.join(".updated-to"), tag.trim().as_bytes());
    }
}

/// Reads and deletes `.updated-to` under `victory_home`, returning the new tag once.
pub fn take_updated_marker(victory_home: &Path) -> Option<String> {
    let p = victory_home.join(".updated-to");
    let raw = std::fs::read_to_string(&p).ok()?;
    let _ = std::fs::remove_file(&p);
    let tag = raw.trim();
    (!tag.is_empty()).then(|| tag.to_owned())
}

#[cfg(target_os = "windows")]
fn set_file_hidden(path: &Path, hidden: bool) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32;
    }
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated UTF-16 and lives for the call.
    unsafe {
        let _ = SetFileAttributesW(
            wide.as_ptr(),
            if hidden {
                FILE_ATTRIBUTE_HIDDEN
            } else {
                FILE_ATTRIBUTE_NORMAL
            },
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn set_file_hidden(_path: &Path, _hidden: bool) {}

fn hide_file(path: &Path) {
    set_file_hidden(path, true);
}

/// Downloads `release.asset_url` to a unique hidden sibling temp file, fails
/// closed without a valid SHA-256 digest (GitHub `assets[].digest` primary,
/// `SHA256SUMS.txt` fallback), checks exact size + SHA-256 + PE64 header, runs
/// `before_swap` (e.g. automatic save backup), moves the running executable to
/// a unique hidden `*.old` sibling, and atomically swaps the new binary in.
pub async fn download_and_install<F, B>(
    release: &ReleaseInfo,
    dest: &Path,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
    before_swap: B,
) -> Result<PathBuf, DeckError>
where
    F: FnMut(DownloadProgress),
    B: FnOnce() -> Result<(), DeckError>,
{
    if !is_allowed_download_url(&release.asset_url) {
        return Err(DeckError::Network(
            "Refusing download URL outside GitHub release hosts".into(),
        ));
    }
    if release.asset_size < MIN_ASSET_BYTES {
        return Err(DeckError::Network(format!(
            "Refusing suspicious release asset size: {} bytes",
            release.asset_size
        )));
    }

    let expected_sha = if let Some(d) = cached_digest(&release.asset_url) {
        d
    } else if let Some(ref sha_url) = release.sha256_url {
        if !is_allowed_download_url(sha_url) {
            return Err(DeckError::Network(
                "Refusing checksum URL outside GitHub release hosts".into(),
            ));
        }
        fetch_expected_sha256(sha_url, &release.asset_name).await?
    } else {
        return Err(DeckError::Network(
            "Release is missing a SHA-256 digest; refusing unverified download".into(),
        ));
    };

    let dest_path = if dest.exists() {
        tokio::fs::canonicalize(dest).await.unwrap_or_else(|_| dest.to_path_buf())
    } else {
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent).await?;
        let fname = dest
            .file_name()
            .ok_or_else(|| DeckError::Parse("Destination path has no file name".into()))?;
        tokio::fs::canonicalize(parent)
            .await
            .unwrap_or_else(|_| parent.to_path_buf())
            .join(fname)
    };
    if let Some(parent) = dest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }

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
    let tmp_path = unique_sibling(&dest_path, "download.tmp");
    let mut file = tokio::fs::File::create(&tmp_path).await?;
    hide_file(&tmp_path);
    let mut stream = resp.bytes_stream();
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now();

    let result: Result<(), DeckError> = async {
        while let Some(chunk) = stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                return Err(DeckError::Network("Download paused".into()));
            }
            let bytes = chunk.map_err(|e| DeckError::Network(e.to_string()))?;
            let next_len = downloaded.saturating_add(bytes.len() as u64);
            if next_len > release.asset_size {
                return Err(DeckError::Network(format!(
                    "Download exceeded expected size of {} bytes",
                    release.asset_size
                )));
            }
            file.write_all(&bytes).await?;
            hasher.update(&bytes);
            downloaded = next_len;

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
        file.sync_all().await?;
        drop(file);

        if downloaded != release.asset_size {
            return Err(DeckError::Network(format!(
                "Size mismatch: expected {} bytes, got {downloaded}",
                release.asset_size
            )));
        }

        let actual = format!("{:x}", hasher.finalize());
        if !actual.eq_ignore_ascii_case(&expected_sha) {
            return Err(DeckError::Checksum {
                expected: expected_sha,
                actual,
            });
        }

        verify_pe64(&tmp_path)?;

        if cancel.load(Ordering::Relaxed) {
            return Err(DeckError::Network("Download cancelled before install".into()));
        }

        before_swap()?;

        let bak = if dest_path.exists() {
            let bak = unique_sibling(&dest_path, "old");
            tokio::fs::rename(&dest_path, &bak).await?;
            set_file_hidden(&bak, true);
            Some(bak)
        } else {
            None
        };
        if let Err(err) = tokio::fs::rename(&tmp_path, &dest_path).await {
            if let Some(ref bak_path) = bak {
                set_file_hidden(bak_path, false);
                if let Err(rb_err) = tokio::fs::rename(bak_path, &dest_path).await {
                    return Err(DeckError::Io(std::io::Error::other(format!(
                        "swap failed ({err}) and rollback from {} to {} also failed ({rb_err})",
                        bak_path.display(),
                        dest_path.display()
                    ))));
                }
            }
            return Err(DeckError::Io(err));
        }
        set_file_hidden(&dest_path, false);
        Ok(())
    }
    .await;

    if let Err(err) = result {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(dest_path)
}

async fn fetch_expected_sha256(url: &str, asset_name: &str) -> Result<String, DeckError> {
    let resp = client()?
        .get(url)
        .send()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(DeckError::Network(format!(
            "SHA256SUMS.txt fetch returned {}",
            resp.status()
        )));
    }
    let text = resp
        .text()
        .await
        .map_err(|e| DeckError::Network(e.to_string()))?;

    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(hash), Some(name)) = (parts.next(), parts.next())
            && name.trim_start_matches('*').eq_ignore_ascii_case(asset_name)
        {
            if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(hash.to_ascii_lowercase());
            }
            return Err(DeckError::Parse(format!(
                "Invalid SHA-256 digest for {asset_name} in SHA256SUMS.txt"
            )));
        }
    }
    Err(DeckError::Parse(format!(
        "No SHA-256 entry found for {asset_name} in SHA256SUMS.txt"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_without_a_digest_is_reported_as_unverifiable() {
        let url = "https://github.com/o/r/releases/download/has-digest-test/victory.exe";
        let mut rel = ReleaseInfo {
            tag: "v1.0.0".into(),
            name: String::new(),
            published_at: String::new(),
            body_summary: Vec::new(),
            asset_name: VICTORY_ASSET_NAME.into(),
            asset_url: url.into(),
            asset_size: MIN_ASSET_BYTES,
            sha256_url: None,
        };
        assert!(!has_digest(&rel));
        rel.sha256_url = Some("https://github.com/o/r/releases/download/x/SHA256SUMS.txt".into());
        assert!(has_digest(&rel));
        rel.sha256_url = None;
        store_cached_digest(url, Some("0".repeat(64)));
        assert!(has_digest(&rel));
        store_cached_digest(url, None);
    }

    #[test]
    fn summarize_notes_strips_markdown_and_caps_at_three() {
        let raw = "## Highlights\n- **Faster start** when loading\n- Cleaner `HDR` controls\n- Fixed 8 GB stutter\n- Fourth line ignored\n";
        let out = summarize_notes(raw);
        assert_eq!(out.len(), 3);
        assert!(!out[1].contains('`'));
        assert!(!out[0].contains("**"));
    }

    #[test]
    fn release_version_parsing_and_numeric_comparison() {
        assert!(is_newer_release("v2026.12.19-ma.9", "v2026.12.19-ma.10"));
        assert!(is_newer_release("v2026.12.19-ma.10", "v2026.12.22-ma.1"));
        assert!(!is_newer_release("v2026.12.22-ma.1", "v2026.12.19-ma.99"));
        assert!(!is_newer_release("v2026.12.19-ma.3", "v2026.12.19-ma.3"));
        assert!(!is_newer_release("v2026.12.19-ma.3-dirty", "v2026.12.22-ma.1"));
        assert!(!is_newer_release("unknown", "v2026.12.22-ma.1"));
        assert!(!is_newer_release("not-a-tag", "v2026.12.22-ma.1"));
        assert!(is_newer_release("v1.2.9", "v1.2.10"));
        assert!(parse_release_version("v2026.13.01-ma.1").is_none());
        assert!(parse_release_version("v2026.12.19-ma.x").is_none());
    }

    #[test]
    fn sha256_digest_validation_and_url_allowlist() {
        let valid = format!("sha256:{}", "AB".repeat(32));
        assert_eq!(parse_sha256_digest(&valid), Some("ab".repeat(32)));
        assert!(parse_sha256_digest(&format!("sha256:{}", "ab".repeat(31))).is_none());
        assert!(parse_sha256_digest(&format!("sha256:{}", "zz".repeat(32))).is_none());
        assert!(parse_sha256_digest(&"ab".repeat(32)).is_none());

        assert!(is_allowed_download_url("https://github.com/MahanYTT/VIctory-MA/releases/download/v1/victory.exe"));
        assert!(is_allowed_download_url("https://objects.githubusercontent.com/foo/bar"));
        assert!(!is_allowed_download_url("https://evil.example/victory.exe"));
        assert!(!is_allowed_download_url("http://github.com/MahanYTT/VIctory-MA/releases"));
    }

    #[test]
    fn pe64_validator_accepts_amd64_and_rejects_bad_headers() {
        let dir = std::env::temp_dir().join(format!("victory-deck-pe-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("test.exe");

        let mut buf = vec![0u8; MIN_ASSET_BYTES as usize];
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        std::fs::write(&p, &buf).unwrap();
        assert!(verify_pe64(&p).is_ok());

        buf[0x84..0x86].copy_from_slice(&0x014cu16.to_le_bytes());
        std::fs::write(&p, &buf).unwrap();
        assert!(verify_pe64(&p).is_err());

        buf[0..2].copy_from_slice(b"NO");
        std::fs::write(&p, &buf).unwrap();
        assert!(verify_pe64(&p).is_err());

        std::fs::write(&p, &buf[..1024]).unwrap();
        assert!(verify_pe64(&p).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_sibling_and_cleanup_stale_update_files() {
        let dir = std::env::temp_dir().join(format!("victory-deck-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("victory.exe");
        std::fs::write(&exe, b"live").unwrap();
        let old1 = unique_sibling(&exe, "old");
        std::fs::write(&old1, b"old1").unwrap();
        let old2 = unique_sibling(&exe, "old");
        assert_ne!(old1, old2);
        std::fs::write(&old2, b"old2").unwrap();
        std::fs::write(dir.join("victory.exe.bak"), b"bak").unwrap();
        std::fs::write(dir.join("victory.exe.123.456.download.tmp"), b"tmp").unwrap();
        std::fs::write(dir.join("unrelated.old"), b"keep").unwrap();

        let (removed, remaining) = cleanup_stale_update_files_report(&exe);
        assert_eq!((removed, remaining), (4, 0));
        assert!(exe.is_file());
        assert!(dir.join("unrelated.old").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

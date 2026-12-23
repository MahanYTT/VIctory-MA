//! Pure-Rust save game inspection, atomic backups, retention pruning, restore,
//! and folder/ZIP import matching `victory-hle::modules::xgamesave::layout`.
//!
//! Backups live beside the active tree on the same volume:
//! `<data>/<TITLE>/saves-backup-v1-<Unix nanos>/{backup.json, saves/}`.
//! Legacy `<data>/<TITLE>/saves-backup-<Unix nanos>/` directories are readable
//! and restorable, but never pruned automatically.

use deck_core::DeckError;
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_TITLE_ID: &str = "7952987A";
const PREFIX: &str = "saves-backup-v1-";
const LEGACY_PREFIX: &str = "saves-backup-";
const RECORD_FILE: &str = "backup.json";
const MANIFEST_FILE: &str = "manifest";
const BLOB_COUNT_FILE: &str = "blobs";
const KEEP_MANAGED: usize = 10;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const SAVE_QUOTA: u64 = 256 << 20;
const MAX_ZIP_ENTRIES: usize = 4096;
const MAX_ZIP_TOTAL_BYTES: u64 = 512 << 20;
const READABLE_MAX: usize = 100;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub enum BackupReason {
    Manual,
    Import(String),
    Restore,
    Update(String),
}

impl BackupReason {
    fn description(&self) -> String {
        match self {
            Self::Manual => "Manual backup".into(),
            Self::Import(name) => format!("Before import from {name}"),
            Self::Restore => "Before restore".into(),
            Self::Update(ver) => format!("Before update to {ver}"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupRecord {
    id: String,
    reason: String,
    slots: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SlotKey {
    pub profile: String,
    pub title: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct SaveBackup {
    pub id: String,
    pub path: PathBuf,
    pub created_unix: u64,
    pub slots: usize,
    pub bytes: u64,
    pub reason: String,
    pub managed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ActiveSaves {
    pub path: PathBuf,
    pub exists: bool,
    pub slots: usize,
    pub bytes: u64,
    pub newest_unix: Option<u64>,
    pub label: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImportPreview {
    pub source: PathBuf,
    pub source_name: String,
    pub is_zip: bool,
    pub incoming_slots: usize,
    pub replacing_slots: usize,
    pub keeping_slots: usize,
    pub adding_slots: usize,
    pub label: Option<String>,
    pub newest_unix: Option<u64>,
    pub total_bytes: u64,
    pub source_slot_keys: Vec<SlotKey>,
    pub live_slot_keys: Vec<SlotKey>,
}

#[derive(Debug, Clone)]
pub struct ImportResult {
    pub imported_slots: usize,
    pub kept_slots: usize,
    pub backup_id: Option<String>,
}

#[derive(Debug, Clone)]
struct StorySlot {
    name: String,
    newest: Option<u64>,
    label: Option<String>,
    root: PathBuf,
    version_dir: Option<PathBuf>,
}

struct Inventory {
    slots: BTreeMap<SlotKey, StorySlot>,
    newest: Option<u64>,
    label: Option<String>,
}

struct TempStage {
    path: PathBuf,
    disarm: bool,
}

impl TempStage {
    fn create_in(parent: &Path, label: &str) -> Result<Self, DeckError> {
        fs::create_dir_all(parent)?;
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = now_duration().as_nanos();
        let path = parent.join(format!(".{label}-{}-{seq}-{nanos}.tmp", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self {
            path,
            disarm: false,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn keep(mut self) -> PathBuf {
        self.disarm = true;
        self.path.clone()
    }
}

impl Drop for TempStage {
    fn drop(&mut self) {
        if !self.disarm {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn now_duration() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
}

fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.is_symlink()
}

fn plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !linked(&m))
}

fn data_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !linked(&m) && m.len() > 0)
}

fn regular_dir(path: &Path) -> Result<bool, DeckError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !linked(&meta) {
                Ok(true)
            } else {
                Err(DeckError::Parse(format!(
                    "Expected a regular directory at {}",
                    path.display()
                )))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(DeckError::Io(e)),
    }
}

fn modified_secs(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

fn dir_size(path: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if linked(&meta) {
            continue;
        }
        if meta.is_dir() {
            total = total.saturating_add(dir_size(&p));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn encode_legacy_name(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn decode_legacy_name(file: &str) -> Option<String> {
    if file.contains('.') {
        return None;
    }
    let mut out = Vec::new();
    let mut bytes = file.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            let s = std::str::from_utf8(&hex).ok()?;
            out.push(u8::from_str_radix(s, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    let name = String::from_utf8(out).ok()?;
    encode_legacy_name(&name)
        .eq_ignore_ascii_case(file)
        .then_some(name)
}

fn container_folder_name(name: &str) -> String {
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    let mut readable = encode_legacy_name(name);
    readable.truncate(READABLE_MAX);
    format!("{readable}~{hash:016x}")
}

fn version_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('v')?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

struct Manifest {
    name: String,
    display: String,
    blobs: Vec<String>,
}

fn parse_manifest(bytes: &[u8]) -> Option<Manifest> {
    let mut fields = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let n = u32::from_le_bytes(*len) as usize;
        let s = String::from_utf8(tail.get(..n)?.to_vec()).ok()?;
        fields.push(s);
        rest = &tail[n..];
    }
    let mut it = fields.into_iter();
    Some(Manifest {
        name: it.next()?,
        display: it.next()?,
        blobs: it.collect(),
    })
}

fn complete_manifest(ver_dir: &Path) -> io::Result<Option<Manifest>> {
    let meta = fs::symlink_metadata(ver_dir)?;
    if linked(&meta) || !meta.is_dir() {
        return Ok(None);
    }
    let mpath = ver_dir.join(MANIFEST_FILE);
    let mmeta = match fs::symlink_metadata(&mpath) {
        Ok(m) if !linked(&m) && m.is_file() => m,
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "linked manifest")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let _ = mmeta;
    let Some(manifest) = parse_manifest(&fs::read(&mpath)?) else {
        return Ok(None);
    };
    match fs::symlink_metadata(ver_dir.join(BLOB_COUNT_FILE)) {
        Ok(m) if !linked(&m) && m.is_file() => {
            let count = fs::read(ver_dir.join(BLOB_COUNT_FILE))?;
            if count != (manifest.blobs.len() as u32).to_le_bytes() {
                return Ok(None);
            }
        }
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let expected = container_folder_name(&manifest.name);
    let actual = ver_dir
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str());
    if !actual.is_some_and(|a| a.eq_ignore_ascii_case(&expected)) {
        return Ok(None);
    }
    for i in 0..manifest.blobs.len() {
        match fs::symlink_metadata(ver_dir.join(i.to_string())) {
            Ok(m) if !linked(&m) && m.is_file() => {}
            _ => return Ok(None),
        }
    }
    Ok(Some(manifest))
}

fn current_version(slot_dir: &Path) -> Option<(PathBuf, Manifest)> {
    let mut versions = Vec::new();
    for entry in fs::read_dir(slot_dir).ok()?.flatten() {
        if let Some(n) = version_number(&entry.file_name().to_string_lossy()) {
            versions.push((n, entry.path()));
        }
    }
    versions.sort_unstable_by_key(|(n, _)| std::cmp::Reverse(*n));
    for (_, path) in versions {
        if let Ok(Some(m)) = complete_manifest(&path) {
            return Some((path, m));
        }
    }
    None
}

fn inspect_story_slot(entry: &fs::DirEntry) -> Option<StorySlot> {
    let file = entry.file_name();
    let name = file.to_str()?;
    let root = entry.path();
    if !name.starts_with("SARC") || name.contains('.') || !plain_dir(&root) {
        return None;
    }
    if !name.contains('~') {
        let legacy = decode_legacy_name(name)?;
        if let Some(parent) = root.parent() {
            let versioned = parent.join(container_folder_name(&legacy));
            if plain_dir(&versioned)
                && let Ok(rd) = fs::read_dir(&versioned)
                && rd.flatten().any(|c| version_number(&c.file_name().to_string_lossy()).is_some())
            {
                return None;
            }
        }
        let mut newest = None;
        let mut budget = SAVE_QUOTA;
        for blob in fs::read_dir(&root).ok()?.flatten() {
            let Some(bname) = blob.file_name().to_str().and_then(decode_legacy_name) else {
                continue;
            };
            let _ = bname;
            let bp = blob.path();
            let meta = fs::symlink_metadata(&bp).ok()?;
            if !meta.is_file() || linked(&meta) || meta.len() > budget {
                return None;
            }
            budget -= meta.len();
            if meta.len() > 0 {
                newest = newest.max(modified_secs(&bp));
            }
        }
        newest?;
        let display = {
            let dp = root.join(".display");
            match fs::symlink_metadata(&dp) {
                Ok(m) if m.is_file() && !linked(&m) => fs::read_to_string(&dp).ok(),
                _ => None,
            }
        };
        return Some(StorySlot {
            name: legacy,
            newest,
            label: display,
            root,
            version_dir: None,
        });
    }

    let (ver_dir, manifest) = current_version(&root)?;
    if manifest.blobs.is_empty() || !data_file(&ver_dir.join("0")) {
        return None;
    }
    Some(StorySlot {
        name: manifest.name,
        newest: modified_secs(&ver_dir.join(MANIFEST_FILE)),
        label: Some(manifest.display),
        root,
        version_dir: Some(ver_dir),
    })
}

fn scan_inventory(saves_dir: &Path) -> Inventory {
    let mut inv = Inventory {
        slots: BTreeMap::new(),
        newest: None,
        label: None,
    };
    if !plain_dir(saves_dir) {
        return inv;
    }
    for prof in fs::read_dir(saves_dir).into_iter().flatten().flatten() {
        if !plain_dir(&prof.path()) {
            continue;
        }
        let prof_name = prof.file_name().to_string_lossy().into_owned();
        for title in fs::read_dir(prof.path()).into_iter().flatten().flatten() {
            if !plain_dir(&title.path()) {
                continue;
            }
            let title_name = title.file_name().to_string_lossy().into_owned();
            for entry in fs::read_dir(title.path()).into_iter().flatten().flatten() {
                let Some(slot) = inspect_story_slot(&entry) else {
                    continue;
                };
                if slot.newest > inv.newest {
                    inv.newest = slot.newest;
                    inv.label = slot.label.clone().filter(|s| !s.trim().is_empty());
                } else if slot.newest == inv.newest {
                    inv.label = None;
                }
                inv.slots.insert(
                    SlotKey {
                        profile: prof_name.clone(),
                        title: title_name.clone(),
                        name: slot.name.clone(),
                    },
                    slot,
                );
            }
        }
    }
    inv
}

fn backup_timestamp(id: &str) -> Option<u64> {
    let stamp = id
        .strip_prefix(PREFIX)
        .or_else(|| id.strip_prefix(LEGACY_PREFIX))?;
    let nanos = stamp.parse::<u64>().ok()?;
    (nanos.to_string() == stamp).then_some(nanos)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<u64, DeckError> {
    let src_meta = fs::symlink_metadata(src)?;
    if linked(&src_meta) || !src_meta.is_dir() {
        return Err(DeckError::Parse(format!(
            "Refusing non-regular directory {}",
            src.display()
        )));
    }
    fs::create_dir_all(dst)?;
    let mut copied = 0u64;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&sp)?;
        if linked(&meta) {
            return Err(DeckError::Parse(format!(
                "Refusing symlink/reparse point at {}",
                sp.display()
            )));
        }
        if meta.is_dir() {
            copied = copied.saturating_add(copy_tree(&sp, &dp)?);
        } else if meta.is_file() {
            fs::copy(&sp, &dp)?;
            copied = copied.saturating_add(meta.len());
        } else {
            return Err(DeckError::Parse(format!(
                "Refusing special file at {}",
                sp.display()
            )));
        }
    }
    Ok(copied)
}

fn is_story_dir_name(name: &str) -> bool {
    name.starts_with("SARC") && !name.contains('.')
}

fn copy_non_story(src: &Path, dst: &Path) -> Result<(), DeckError> {
    if !plain_dir(src) {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for prof in fs::read_dir(src)? {
        let prof = prof?;
        let pp = prof.path();
        if !plain_dir(&pp) {
            let meta = fs::symlink_metadata(&pp)?;
            if meta.is_file() && !linked(&meta) {
                fs::copy(&pp, dst.join(prof.file_name()))?;
            }
            continue;
        }
        let d_prof = dst.join(prof.file_name());
        fs::create_dir_all(&d_prof)?;
        for title in fs::read_dir(&pp)? {
            let title = title?;
            let tp = title.path();
            if !plain_dir(&tp) {
                let meta = fs::symlink_metadata(&tp)?;
                if meta.is_file() && !linked(&meta) {
                    fs::copy(&tp, d_prof.join(title.file_name()))?;
                }
                continue;
            }
            let d_title = d_prof.join(title.file_name());
            fs::create_dir_all(&d_title)?;
            for item in fs::read_dir(&tp)? {
                let item = item?;
                let ip = item.path();
                let name = item.file_name().to_string_lossy().into_owned();
                if is_story_dir_name(&name) {
                    continue;
                }
                let meta = fs::symlink_metadata(&ip)?;
                if linked(&meta) {
                    continue;
                }
                if meta.is_dir() {
                    copy_tree(&ip, &d_title.join(item.file_name()))?;
                } else if meta.is_file() {
                    fs::copy(&ip, d_title.join(item.file_name()))?;
                }
            }
        }
    }
    Ok(())
}

fn copy_slot(slot: &StorySlot, key: &SlotKey, dst_saves: &Path) -> Result<(), DeckError> {
    let parent = dst_saves.join(&key.profile).join(&key.title);
    fs::create_dir_all(&parent)?;
    let folder = slot
        .root
        .file_name()
        .ok_or_else(|| DeckError::Parse("Save slot has no folder name".into()))?;
    if let Some(ref ver_dir) = slot.version_dir {
        let ver_name = ver_dir
            .file_name()
            .ok_or_else(|| DeckError::Parse("Save version has no name".into()))?;
        let dst_ver = parent.join(folder).join(ver_name);
        copy_tree(ver_dir, &dst_ver)?;
    } else {
        copy_tree(&slot.root, &parent.join(folder))?;
    }
    Ok(())
}

fn lookup_backup(title_dir: &Path, id: &str) -> Result<SaveBackup, DeckError> {
    let nanos = backup_timestamp(id).ok_or_else(|| DeckError::Parse("Invalid save backup ID".into()))?;
    let root = title_dir.join(id);
    if !regular_dir(&root)? {
        return Err(DeckError::Parse(format!("Backup no longer exists: {id}")));
    }
    let managed = id.starts_with(PREFIX);
    let (path, slots, reason) = if managed {
        let saves = root.join("saves");
        let rec_path = root.join(RECORD_FILE);
        if !regular_dir(&saves)? || !data_file(&rec_path) {
            return Err(DeckError::Parse(format!("Incomplete backup: {id}")));
        }
        let rec: BackupRecord = serde_json::from_slice(&fs::read(&rec_path)?)
            .map_err(|e| DeckError::Parse(format!("Invalid backup record: {e}")))?;
        if rec.id != id {
            return Err(DeckError::Parse(format!("Backup ID mismatch: {id}")));
        }
        (saves, rec.slots, rec.reason)
    } else {
        let slots = scan_inventory(&root).slots.len();
        (root, slots, "Before import".into())
    };
    let bytes = dir_size(&path);
    Ok(SaveBackup {
        id: id.to_owned(),
        path,
        created_unix: nanos / 1_000_000_000,
        slots,
        bytes,
        reason,
        managed,
    })
}

pub fn current_saves(title_dir: &Path) -> ActiveSaves {
    let path = title_dir.join("saves");
    if !plain_dir(&path) {
        return ActiveSaves {
            path,
            exists: false,
            ..Default::default()
        };
    }
    let inv = scan_inventory(&path);
    ActiveSaves {
        bytes: dir_size(&path),
        exists: true,
        slots: inv.slots.len(),
        newest_unix: inv.newest,
        label: inv.label,
        path,
    }
}

pub fn list_backups(title_dir: &Path) -> Vec<SaveBackup> {
    let Ok(rd) = fs::read_dir(title_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if backup_timestamp(id).is_some()
            && let Ok(b) = lookup_backup(title_dir, id)
        {
            out.push(b);
        }
    }
    out.sort_by_cached_key(|b| std::cmp::Reverse(backup_timestamp(&b.id)));
    out
}

fn prune_backups(title_dir: &Path, now: Duration, protected_id: &str) {
    let managed: Vec<SaveBackup> = list_backups(title_dir)
        .into_iter()
        .filter(|b| b.managed)
        .collect();
    for b in managed.into_iter().skip(KEEP_MANAGED) {
        let Some(nanos) = backup_timestamp(&b.id) else {
            continue;
        };
        if b.id == protected_id || now.saturating_sub(Duration::from_nanos(nanos)) < DAY {
            continue;
        }
        let root = title_dir.join(&b.id);
        if fs::read_dir(&root).is_ok_and(|rd| rd.count() == 2) {
            let _ = fs::remove_dir_all(&root);
        }
    }
}

fn prepare_backup(
    title_dir: &Path,
    reason: &BackupReason,
    slots: usize,
    copy_from: Option<&Path>,
) -> Result<SaveBackup, DeckError> {
    let stamp = now_duration();
    let id = format!("{PREFIX}{}", stamp.as_nanos());
    let root = title_dir.join(&id);
    if root.exists() {
        return Err(DeckError::Parse("Backup timestamp collision; please retry.".into()));
    }
    let stage = TempStage::create_in(title_dir, "save-bak")?;
    let bytes = if let Some(src) = copy_from {
        copy_tree(src, &stage.path().join("saves"))?
    } else {
        0
    };
    let desc = reason.description();
    let rec = BackupRecord {
        id: id.clone(),
        reason: desc.clone(),
        slots,
    };
    let rec_bytes = serde_json::to_vec(&rec)
        .map_err(|e| DeckError::Parse(format!("serializing backup.json: {e}")))?;
    fs::write(stage.path().join(RECORD_FILE), rec_bytes)?;
    fs::rename(stage.path(), &root)?;
    let _ = stage.keep();
    Ok(SaveBackup {
        id,
        path: root.join("saves"),
        created_unix: stamp.as_secs(),
        slots,
        bytes,
        reason: desc,
        managed: true,
    })
}

fn discard_empty_backup(title_dir: &Path, backup: &SaveBackup) {
    let root = title_dir.join(&backup.id);
    if matches!(fs::symlink_metadata(&backup.path), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        let _ = fs::remove_file(root.join(RECORD_FILE));
        let _ = fs::remove_dir(root);
    }
}

pub fn backup_saves(title_dir: &Path, reason: BackupReason) -> Result<SaveBackup, DeckError> {
    let active = title_dir.join("saves");
    if !regular_dir(&active)? {
        return Err(DeckError::Parse("No saves found to back up yet.".into()));
    }
    let slots = scan_inventory(&active).slots.len();
    let b = prepare_backup(title_dir, &reason, slots, Some(&active))?;
    prune_backups(title_dir, now_duration(), &b.id);
    Ok(b)
}

/// Automatically snapshots active saves before replacing `victory.exe`.
/// Returns `Ok(None)` when no save folder exists yet.
pub fn backup_before_update(title_dir: &Path, version: &str) -> Result<Option<SaveBackup>, DeckError> {
    let active = title_dir.join("saves");
    if !regular_dir(&active)? {
        return Ok(None);
    }
    let b = backup_saves(title_dir, BackupReason::Update(version.to_owned()))?;
    Ok(Some(b))
}

fn swap_active_saves(
    title_dir: &Path,
    staged_saves: &Path,
    reason: BackupReason,
) -> Result<Option<SaveBackup>, DeckError> {
    let active = title_dir.join("saves");
    let backup = if regular_dir(&active)? {
        let slots = scan_inventory(&active).slots.len();
        let b = prepare_backup(title_dir, &reason, slots, None)?;
        if let Err(err) = fs::rename(&active, &b.path) {
            discard_empty_backup(title_dir, &b);
            return Err(DeckError::Io(err));
        }
        Some(b)
    } else {
        None
    };

    if let Err(err) = fs::rename(staged_saves, &active) {
        if let Some(ref b) = backup
            && let Err(rb_err) = fs::rename(&b.path, &active)
        {
            return Err(DeckError::Io(io::Error::other(format!(
                "swap failed ({err}); rollback from {} failed ({rb_err})",
                b.path.display()
            ))));
        }
        if let Some(ref b) = backup {
            discard_empty_backup(title_dir, b);
        }
        return Err(DeckError::Io(err));
    }

    if let Some(ref b) = backup {
        prune_backups(title_dir, now_duration(), &b.id);
    }
    Ok(backup)
}

pub fn restore_backup(title_dir: &Path, id: &str) -> Result<Option<String>, DeckError> {
    let backup = lookup_backup(title_dir, id)?;
    let stage = TempStage::create_in(title_dir, "save-restore")?;
    let staged = stage.path().join("saves");
    copy_tree(&backup.path, &staged)?;
    let found = scan_inventory(&staged).slots.len();
    if found != backup.slots || (found == 0 && !backup.managed) {
        return Err(DeckError::Parse(format!(
            "Backup {id} appears incomplete (expected {} slots, found {found}).",
            backup.slots
        )));
    }
    let undo = swap_active_saves(title_dir, &staged, BackupReason::Restore)?;
    Ok(undo.map(|b| b.id))
}

pub fn delete_backup(title_dir: &Path, id: &str) -> Result<(), DeckError> {
    if backup_timestamp(id).is_none() {
        return Err(DeckError::Parse("Invalid save backup ID".into()));
    }
    let root = title_dir.join(id);
    if !regular_dir(&root)? {
        return Err(DeckError::Parse("Backup no longer exists.".into()));
    }
    fs::remove_dir_all(&root)?;
    Ok(())
}

pub fn open_folder(path: &Path) -> Result<(), DeckError> {
    if !path.is_dir() {
        return Err(DeckError::Parse(format!(
            "Folder does not exist: {}",
            path.display()
        )));
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map_err(|e| DeckError::Process(e.to_string()))?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| DeckError::Process(e.to_string()))?;
        Ok(())
    }
}

/// Finds the actual save-tree root inside an extracted folder or user-picked dir.
fn find_save_root(base: &Path) -> PathBuf {
    let candidates = [
        base.to_path_buf(),
        base.join("saves"),
        base.join(DEFAULT_TITLE_ID).join("saves"),
    ];
    for c in &candidates {
        if !scan_inventory(c).slots.is_empty() {
            return c.clone();
        }
    }
    // Unwrap up to 2 single-subdirectory wrappers (common in downloaded ZIPs).
    let mut cur = base.to_path_buf();
    for _ in 0..2 {
        let Ok(rd) = fs::read_dir(&cur) else {
            break;
        };
        let dirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| plain_dir(p))
            .collect();
        if dirs.len() != 1 {
            break;
        }
        cur = dirs[0].clone();
        for c in [
            cur.clone(),
            cur.join("saves"),
            cur.join(DEFAULT_TITLE_ID).join("saves"),
        ] {
            if !scan_inventory(&c).slots.is_empty() {
                return c;
            }
        }
    }
    base.to_path_buf()
}

pub fn preview_import(source: &Path, title_dir: &Path) -> Result<ImportPreview, DeckError> {
    let meta = fs::symlink_metadata(source)?;
    if linked(&meta) {
        return Err(DeckError::Parse("Refusing symlink import source.".into()));
    }
    let is_zip = meta.is_file()
        && source
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !is_zip && !meta.is_dir() {
        return Err(DeckError::Parse(
            "Select a save folder or a .zip archive.".into(),
        ));
    }

    let tmp_stage;
    let src_root = if is_zip {
        tmp_stage = Some(TempStage::create_in(title_dir, "save-preview")?);
        let stage = tmp_stage.as_ref().unwrap();
        extract_zip_safe(source, stage.path())?;
        find_save_root(stage.path())
    } else {
        find_save_root(source)
    };

    let incoming = scan_inventory(&src_root);
    if incoming.slots.is_empty() {
        return Err(DeckError::Parse(
            "No valid Xbox story save slots (SARC containers) found in that source.".into(),
        ));
    }
    let active_dir = title_dir.join("saves");
    let live = scan_inventory(&active_dir);
    let source_keys: BTreeSet<&SlotKey> = incoming.slots.keys().collect();
    let live_keys: BTreeSet<&SlotKey> = live.slots.keys().collect();

    let replacing_slots = source_keys.intersection(&live_keys).count();
    let adding_slots = source_keys.difference(&live_keys).count();
    let keeping_slots = live_keys.difference(&source_keys).count();

    let source_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("import")
        .to_owned();

    Ok(ImportPreview {
        source: source.to_path_buf(),
        source_name,
        is_zip,
        incoming_slots: incoming.slots.len(),
        replacing_slots,
        keeping_slots,
        adding_slots,
        label: incoming.label,
        newest_unix: incoming.newest,
        total_bytes: dir_size(&src_root),
        source_slot_keys: incoming.slots.into_keys().collect(),
        live_slot_keys: live.slots.into_keys().collect(),
    })
}

pub fn import_saves(preview: &ImportPreview, title_dir: &Path) -> Result<ImportResult, DeckError> {
    let zip_stage;
    let src_root = if preview.is_zip {
        zip_stage = Some(TempStage::create_in(title_dir, "save-unzip")?);
        let stage = zip_stage.as_ref().unwrap();
        extract_zip_safe(&preview.source, stage.path())?;
        find_save_root(stage.path())
    } else {
        find_save_root(&preview.source)
    };

    let incoming = scan_inventory(&src_root);
    let incoming_keys: Vec<SlotKey> = incoming.slots.keys().cloned().collect();
    if incoming_keys.is_empty() || incoming_keys != preview.source_slot_keys {
        return Err(DeckError::Parse(
            "Import source changed since preview; please preview again.".into(),
        ));
    }

    let active_dir = title_dir.join("saves");
    let live = scan_inventory(&active_dir);
    let live_keys: Vec<SlotKey> = live.slots.keys().cloned().collect();
    if live_keys != preview.live_slot_keys {
        return Err(DeckError::Parse(
            "Active saves changed since preview; please preview again.".into(),
        ));
    }

    let stage = TempStage::create_in(title_dir, "save-merge")?;
    let staged_saves = stage.path().join("saves");
    fs::create_dir_all(&staged_saves)?;

    // Copy non-story data from source, then incoming slots, then keep untouched live slots.
    copy_non_story(&src_root, &staged_saves)?;
    for (key, slot) in &incoming.slots {
        copy_slot(slot, key, &staged_saves)?;
    }
    let mut kept = 0usize;
    for (key, slot) in &live.slots {
        if !incoming.slots.contains_key(key) {
            copy_slot(slot, key, &staged_saves)?;
            kept += 1;
        }
    }

    let backup = swap_active_saves(
        title_dir,
        &staged_saves,
        BackupReason::Import(preview.source_name.clone()),
    )?;
    Ok(ImportResult {
        imported_slots: incoming.slots.len(),
        kept_slots: kept,
        backup_id: backup.map(|b| b.id),
    })
}

// --- Pure-Rust safe ZIP reader (STORE + DEFLATE via flate2, CRC-32 verified) ---

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn sanitize_zip_rel(raw: &str) -> Result<Option<PathBuf>, DeckError> {
    if raw.contains('\0') {
        return Err(DeckError::Parse("ZIP entry contains NUL byte".into()));
    }
    let normalized = raw.replace('\\', "/");
    let is_dir = normalized.ends_with('/');
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('/') || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':') {
        return Err(DeckError::Parse(format!("Refusing absolute ZIP path: {raw}")));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.contains(':') {
                    return Err(DeckError::Parse(format!("Refusing unsafe ZIP path: {raw}")));
                }
                out.push(seg);
            }
            Component::CurDir => {}
            _ => {
                return Err(DeckError::Parse(format!("Refusing path traversal in ZIP: {raw}")));
            }
        }
    }
    if is_dir || out.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(out))
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*buf.get(off..off + 2)?.first_chunk::<2>()?))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*buf.get(off..off + 4)?.first_chunk::<4>()?))
}

fn extract_zip_safe(zip_path: &Path, dst: &Path) -> Result<(), DeckError> {
    let mut file = fs::File::open(zip_path)?;
    let file_len = file.metadata()?.len();
    if file_len < 22 {
        return Err(DeckError::Parse("ZIP archive is truncated.".into()));
    }
    let tail_len = file_len.min(65_557) as usize;
    file.seek(SeekFrom::Start(file_len - tail_len as u64))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let eocd_pos = (0..=tail_len - 22)
        .rev()
        .find(|&i| tail[i..i + 4] == [0x50, 0x4B, 0x05, 0x06])
        .ok_or_else(|| DeckError::Parse("Not a valid ZIP archive (missing EOCD).".into()))?;
    let entry_count = read_u16_le(&tail, eocd_pos + 10)
        .ok_or_else(|| DeckError::Parse("Malformed ZIP EOCD.".into()))? as usize;
    let cd_size = read_u32_le(&tail, eocd_pos + 12)
        .ok_or_else(|| DeckError::Parse("Malformed ZIP EOCD.".into()))? as u64;
    let cd_offset = read_u32_le(&tail, eocd_pos + 16)
        .ok_or_else(|| DeckError::Parse("Malformed ZIP EOCD.".into()))? as u64;
    if entry_count > MAX_ZIP_ENTRIES {
        return Err(DeckError::Parse("ZIP contains too many entries.".into()));
    }
    if cd_offset.saturating_add(cd_size) > file_len {
        return Err(DeckError::Parse("ZIP central directory out of bounds.".into()));
    }

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;

    let mut pos = 0usize;
    let mut total_out = 0u64;
    let mut seen_paths = BTreeSet::new();

    for _ in 0..entry_count {
        if cd.get(pos..pos + 4) != Some(&[0x50, 0x4B, 0x01, 0x02]) {
            return Err(DeckError::Parse("Corrupt ZIP central directory entry.".into()));
        }
        let method = read_u16_le(&cd, pos + 10).unwrap_or(u16::MAX);
        let crc_expected = read_u32_le(&cd, pos + 16).unwrap_or(0);
        let comp_size = read_u32_le(&cd, pos + 20).unwrap_or(0) as u64;
        let uncomp_size = read_u32_le(&cd, pos + 24).unwrap_or(0) as u64;
        let name_len = read_u16_le(&cd, pos + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(&cd, pos + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(&cd, pos + 32).unwrap_or(0) as usize;
        let ext_attr = read_u32_le(&cd, pos + 38).unwrap_or(0);
        let local_off = read_u32_le(&cd, pos + 42).unwrap_or(0) as u64;
        let name_bytes = cd
            .get(pos + 46..pos + 46 + name_len)
            .ok_or_else(|| DeckError::Parse("Truncated ZIP entry name.".into()))?;
        let raw_name = std::str::from_utf8(name_bytes)
            .map_err(|_| DeckError::Parse("ZIP entry name is not valid UTF-8.".into()))?;
        pos += 46 + name_len + extra_len + comment_len;

        // Refuse Unix symlink entries.
        let unix_mode = (ext_attr >> 16) & 0o170000;
        if unix_mode == 0o120000 {
            return Err(DeckError::Parse(format!("Refusing symlink in ZIP: {raw_name}")));
        }

        let Some(rel) = sanitize_zip_rel(raw_name)? else {
            continue;
        };
        if uncomp_size > SAVE_QUOTA {
            return Err(DeckError::Parse(format!("ZIP entry exceeds 256 MB cap: {raw_name}")));
        }
        let lower_key = rel.to_string_lossy().to_ascii_lowercase();
        if !seen_paths.insert(lower_key) {
            return Err(DeckError::Parse(format!("Duplicate ZIP entry: {raw_name}")));
        }

        // Read local header to skip its variable-length name/extra fields.
        if local_off.saturating_add(30) > file_len {
            return Err(DeckError::Parse("ZIP local header out of bounds.".into()));
        }
        file.seek(SeekFrom::Start(local_off))?;
        let mut lhdr = [0u8; 30];
        file.read_exact(&mut lhdr)?;
        if &lhdr[0..4] != b"PK\x03\x04" {
            return Err(DeckError::Parse("Corrupt ZIP local file header.".into()));
        }
        let lname_len = read_u16_le(&lhdr, 26).unwrap_or(0) as u64;
        let lextra_len = read_u16_le(&lhdr, 28).unwrap_or(0) as u64;
        let data_off = local_off
            .saturating_add(30)
            .saturating_add(lname_len)
            .saturating_add(lextra_len);
        if data_off.saturating_add(comp_size) > file_len {
            return Err(DeckError::Parse("ZIP entry data out of bounds.".into()));
        }
        file.seek(SeekFrom::Start(data_off))?;
        let mut comp = vec![0u8; comp_size as usize];
        file.read_exact(&mut comp)?;

        let out_bytes = match method {
            0 => comp,
            8 => {
                let mut dec = DeflateDecoder::new(&comp[..]).take(SAVE_QUOTA + 1);
                let mut out = Vec::new();
                dec.read_to_end(&mut out)?;
                out
            }
            other => {
                return Err(DeckError::Parse(format!(
                    "Unsupported ZIP compression method ({other}) in {raw_name}"
                )));
            }
        };
        if out_bytes.len() as u64 > SAVE_QUOTA {
            return Err(DeckError::Parse(format!("ZIP entry exceeds 256 MB cap: {raw_name}")));
        }
        total_out = total_out.saturating_add(out_bytes.len() as u64);
        if total_out > MAX_ZIP_TOTAL_BYTES {
            return Err(DeckError::Parse("ZIP archive exceeds 512 MB safety limit.".into()));
        }
        if crc32_ieee(&out_bytes) != crc_expected {
            return Err(DeckError::Parse(format!("ZIP CRC mismatch for {raw_name}")));
        }
        let dest = dst.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut wf = fs::File::create(&dest)?;
        wf.write_all(&out_bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    fn build_manifest(name: &str, display: &str, blobs: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for s in [name, display].into_iter().chain(blobs.iter().copied()) {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out
    }

    fn write_versioned_slot(saves: &Path, prof: &str, title: &str, slot: &str, label: &str, data: &[u8]) {
        let folder = container_folder_name(slot);
        let ver = saves.join(prof).join(title).join(folder).join("v1");
        fs::create_dir_all(&ver).unwrap();
        fs::write(ver.join("0"), data).unwrap();
        fs::write(ver.join(BLOB_COUNT_FILE), 1u32.to_le_bytes()).unwrap();
        fs::write(ver.join(MANIFEST_FILE), build_manifest(slot, label, &["data"])).unwrap();
    }

    fn make_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut data = Vec::new();
        let mut cd = Vec::new();
        for &(name, raw, deflate) in entries {
            let crc = crc32_ieee(raw);
            let (method, payload): (u16, Vec<u8>) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(raw).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, raw.to_vec())
            };
            let local_off = data.len() as u32;
            data.extend_from_slice(b"PK\x03\x04");
            data.extend_from_slice(&20u16.to_le_bytes());
            data.extend_from_slice(&0u16.to_le_bytes());
            data.extend_from_slice(&method.to_le_bytes());
            data.extend_from_slice(&0u32.to_le_bytes());
            data.extend_from_slice(&crc.to_le_bytes());
            data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            data.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            data.extend_from_slice(&(name.len() as u16).to_le_bytes());
            data.extend_from_slice(&0u16.to_le_bytes());
            data.extend_from_slice(name.as_bytes());
            data.extend_from_slice(&payload);

            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = data.len() as u32;
        let cd_len = cd.len() as u32;
        data.extend_from_slice(&cd);
        data.extend_from_slice(b"PK\x05\x06");
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        data.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        data.extend_from_slice(&cd_len.to_le_bytes());
        data.extend_from_slice(&cd_off.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data
    }

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "victory-saves-test-{name}-{}-{}",
            std::process::id(),
            STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn backup_restore_and_delete_round_trip() {
        let title = temp_dir("roundtrip");
        write_versioned_slot(&title.join("saves"), "u1", "7952987A", "SARC0", "Mission 1", b"alpha");
        let cur = current_saves(&title);
        assert_eq!(cur.slots, 1);
        assert_eq!(cur.label.as_deref(), Some("Mission 1"));

        let b = backup_saves(&title, BackupReason::Manual).unwrap();
        assert_eq!(b.slots, 1);
        assert_eq!(list_backups(&title).len(), 1);

        // Overwrite live save, then restore from backup.
        write_versioned_slot(&title.join("saves"), "u1", "7952987A", "SARC0", "Mission 2", b"bravo");
        let undo_id = restore_backup(&title, &b.id).unwrap().unwrap();
        assert_eq!(current_saves(&title).label.as_deref(), Some("Mission 1"));
        assert!(list_backups(&title).iter().any(|x| x.id == undo_id));

        delete_backup(&title, &undo_id).unwrap();
        assert!(delete_backup(&title, "../saves").is_err());
        let _ = fs::remove_dir_all(&title);
    }

    #[test]
    fn zip_import_merges_live_slots_and_blocks_zip_slip() {
        let title = temp_dir("zip");
        write_versioned_slot(&title.join("saves"), "u1", "7952987A", "SARC_KEEP", "Keep Me", b"keep");
        write_versioned_slot(&title.join("saves"), "u1", "7952987A", "SARC_REPL", "Old Slot", b"old");

        let slot_folder = container_folder_name("SARC_REPL");
        let manifest = build_manifest("SARC_REPL", "New Slot", &["data"]);
        let count = 1u32.to_le_bytes();
        let zip_path = title.join("import.zip");
        let p0 = format!("pack/saves/u1/7952987A/{slot_folder}/v1/0");
        let p1 = format!("pack/saves/u1/7952987A/{slot_folder}/v1/{BLOB_COUNT_FILE}");
        let p2 = format!("pack/saves/u1/7952987A/{slot_folder}/v1/{MANIFEST_FILE}");
        let bytes = make_zip(&[
            (&p0, b"new-payload", true),
            (&p1, &count, false),
            (&p2, &manifest, true),
        ]);
        fs::write(&zip_path, bytes).unwrap();

        let prev = preview_import(&zip_path, &title).unwrap();
        assert_eq!(prev.incoming_slots, 1);
        assert_eq!(prev.replacing_slots, 1);
        assert_eq!(prev.keeping_slots, 1);
        assert_eq!(prev.adding_slots, 0);

        let res = import_saves(&prev, &title).unwrap();
        assert_eq!(res.imported_slots, 1);
        assert_eq!(res.kept_slots, 1);
        assert!(res.backup_id.is_some());
        assert_eq!(current_saves(&title).slots, 2);

        // Zip-slip archive must be rejected.
        let evil = title.join("evil.zip");
        fs::write(&evil, make_zip(&[("../escape.txt", b"bad", false)])).unwrap();
        assert!(preview_import(&evil, &title).is_err());
        let _ = fs::remove_dir_all(&title);
    }

    #[test]
    fn retention_keeps_recent_and_ignores_legacy_or_foreign() {
        let title = temp_dir("retention");
        let make = |stamp: Duration| {
            let id = format!("{PREFIX}{}", stamp.as_nanos());
            let root = title.join(&id);
            fs::create_dir_all(root.join("saves")).unwrap();
            let rec = BackupRecord { id: id.clone(), reason: "Manual".into(), slots: 0 };
            fs::write(root.join(RECORD_FILE), serde_json::to_vec(&rec).unwrap()).unwrap();
            root
        };
        let now = DAY * 30;
        let old = make(DAY);
        let legacy = title.join(format!("{LEGACY_PREFIX}1234"));
        fs::create_dir(&legacy).unwrap();
        let foreign = make(DAY * 2);
        fs::write(foreign.join("notes.txt"), b"keep").unwrap();
        let recent = make(now - DAY + Duration::from_secs(5));
        for i in 0..KEEP_MANAGED {
            make(now + Duration::from_secs(i as u64));
        }
        prune_backups(&title, now, "");
        assert!(!old.exists());
        assert!(legacy.exists() && foreign.exists() && recent.exists());
        let _ = fs::remove_dir_all(&title);
    }
}

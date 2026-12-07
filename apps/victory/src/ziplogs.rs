//! `victory zip-logs`: bundles the latest logs and settings into a single `.zip`
//! with the Windows username stripped out for safe bug reporting.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

/// Maximum uncompressed log size included whole (200 MiB); larger logs keep
/// only their last [`TAIL_BYTES`].
const MAX_LOG_BYTES: u64 = 200 << 20;
/// Tail window kept when a log exceeds [`MAX_LOG_BYTES`] (64 MiB).
const TAIL_BYTES: u64 = 64 << 20;

fn sanitize_text(input: &str) -> String {
    let profile = std::env::var("USERPROFILE").ok();
    let username = std::env::var("USERNAME").ok();
    sanitize_text_with(input, profile.as_deref(), username.as_deref())
}

fn sanitize_text_with(input: &str, profile: Option<&str>, username: Option<&str>) -> String {
    let mut finds: Vec<(Vec<u8>, usize)> = Vec::new();
    let mut add_user_patterns = |dir_prefix: &str, name: &str| {
        if name.len() < 2 {
            return;
        }
        for sep in ["\\", "/", "\\\\"] {
            let pat = format!("{}{sep}{name}", dir_prefix.replace(['\\', '/'], sep));
            let keep = pat.len() - name.len();
            finds.push((pat.into_bytes(), keep));
        }
    };
    let profile_name = profile.and_then(|p| {
        let trimmed = p.trim_end_matches(['\\', '/']);
        let pos = trimmed.rfind(['\\', '/'])?;
        let (dir_prefix, rest) = trimmed.split_at(pos);
        let name = &rest[1..];
        add_user_patterns(dir_prefix, name);
        Some(name)
    });
    if let Some(uname) = username {
        add_user_patterns("Users", uname);
    }
    if let Some(pname) = profile_name
        && username.is_none_or(|u| !u.eq_ignore_ascii_case(pname))
    {
        add_user_patterns("Users", pname);
    }
    if finds.is_empty() {
        return input.to_owned();
    }
    let text = input.as_bytes();
    let firsts: Vec<u8> = finds.iter().map(|(f, _)| f[0].to_ascii_lowercase()).collect();
    let part_of_name = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    let (mut out, mut from, mut at, mut any) = (Vec::new(), 0, 0, false);
    while at < text.len() {
        let first = text[at].to_ascii_lowercase();
        let hit = firsts.contains(&first).then(|| {
            finds.iter().find(|(find, _)| {
                text.get(at..at + find.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(find))
                    && !text.get(at + find.len()).is_some_and(|&b| part_of_name(b))
            })
        });
        match hit.flatten() {
            Some((find, keep)) => {
                out.extend_from_slice(&text[from..at + keep]);
                out.extend_from_slice(b"<user>");
                at += find.len();
                from = at;
                any = true;
            }
            None => at += 1,
        }
    }
    if !any {
        return input.to_owned();
    }
    out.extend_from_slice(&text[from..]);
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn decode_utf16_bytes(bytes: &[u8], word: fn([u8; 2]) -> u16) -> String {
    let words = bytes.chunks_exact(2).map(|c| word([c[0], c[1]]));
    let mut text: String = char::decode_utf16(words)
        .map(|c| c.unwrap_or('\u{FFFD}'))
        .collect();
    if !bytes.len().is_multiple_of(2) {
        text.push('\u{FFFD}');
    }
    text
}

/// The text of a log or settings file whatever its encoding: UTF-16 by its
/// byte order mark (LE or BE), UTF-8 without its mark, and anything else as
/// UTF-8 with the bytes that are not UTF-8 replaced, so no file is left out of
/// the zip for its encoding. A UTF-16 file cut off after an odd byte ends
/// in U+FFFD for it.
fn decode_text(bytes: &[u8]) -> String {
    match bytes {
        [0xFF, 0xFE, rest @ ..] => decode_utf16_bytes(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => decode_utf16_bytes(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Adds the file at `path`, decoded ([`decode_text`]) and redacted
/// ([`sanitize_text`]), to `entries` as `zip_name`; a file that cannot be
/// read is left out. Files over [`MAX_LOG_BYTES`] are tail-seeked to their last
/// [`TAIL_BYTES`].
fn add_text_file(entries: &mut Vec<(String, Vec<u8>)>, zip_name: String, path: &Path) {
    add_text_file_capped(entries, zip_name, path, MAX_LOG_BYTES, TAIL_BYTES);
}

fn add_text_file_capped(
    entries: &mut Vec<(String, Vec<u8>)>,
    zip_name: String,
    path: &Path,
    max_bytes: u64,
    tail_bytes: u64,
) {
    let Ok(meta) = fs::metadata(path) else { return };
    let size = meta.len();
    let decoded = if size > max_bytes {
        let Ok(mut file) = fs::File::open(path) else { return };
        let mut head = [0u8; 3];
        let Ok(head_n) = file.read(&mut head) else { return };
        let utf16_word: Option<fn([u8; 2]) -> u16> = match &head[..head_n] {
            [0xFF, 0xFE, ..] => Some(u16::from_le_bytes),
            [0xFE, 0xFF, ..] => Some(u16::from_be_bytes),
            _ => None,
        };
        let mut start = size.saturating_sub(tail_bytes);
        if utf16_word.is_some() {
            start = start.max(2);
            if !(start - 2).is_multiple_of(2) {
                start = (start + 1).min(size);
            }
        }
        if file.seek(SeekFrom::Start(start)).is_err() {
            return;
        }
        let mut cut = Vec::new();
        if file.take(size.saturating_sub(start)).read_to_end(&mut cut).is_err() {
            return;
        }
        let mut text = match utf16_word {
            Some(word) => decode_utf16_bytes(&cut, word),
            None => String::from_utf8_lossy(&cut).into_owned(),
        };
        if let Some(pos) = text.find('\n') {
            text.drain(..pos + 1);
        }
        format!("[truncated to last 64 MiB]\n{text}")
    } else {
        let Ok(bytes) = fs::read(path) else { return };
        decode_text(&bytes)
    };
    let clean = sanitize_text(&decoded);
    entries.push((zip_name, clean.into_bytes()));
}

/// Chooses a fresh archive name without replacing an earlier diagnostic bundle.
fn next_zip_path(out_dir: &Path, stamp: u64) -> PathBuf {
    let first = out_dir.join(format!("victory-logs-{stamp}.zip"));
    if !first.exists() {
        return first;
    }
    for suffix in 1u64.. {
        let candidate = out_dir.join(format!("victory-logs-{stamp}-{suffix}.zip"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("the finite directory cannot contain every u64 suffix")
}

fn write_zip(dest: &Path, entries: &[(String, Vec<u8>)]) -> Result<()> {
    // create_new closes the race between choosing a free name and creating it.
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("creating {}", dest.display()))?;
    let bytes = victory_hle::zip::write_packed(entries, (0, 0), 9)?;
    f.write_all(&bytes)?;
    Ok(())
}

/// Writes an archive without losing a name if another collector wins the race.
fn write_zip_unique(out_dir: &Path, stamp: u64, entries: &[(String, Vec<u8>)]) -> Result<PathBuf> {
    write_zip_unique_with(out_dir, stamp, entries, write_zip)
}

fn write_zip_unique_with(
    out_dir: &Path,
    stamp: u64,
    entries: &[(String, Vec<u8>)],
    mut write: impl FnMut(&Path, &[(String, Vec<u8>)]) -> Result<()>,
) -> Result<PathBuf> {
    loop {
        let dest = next_zip_path(out_dir, stamp);
        match write(&dest, entries) {
            Ok(()) => return Ok(dest),
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|io_error| io_error.kind() == io::ErrorKind::AlreadyExists)
                }) =>
            {
                // Another process created this candidate after next_zip_path checked it.
            }
            Err(error) => return Err(error),
        }
    }
}
/// The controls file victory reads, the first of its places that is a file,
/// in the order `gameinput::mouse` tries them: `VICTORY_CONTROLS_INI`
/// (`explicit`, trimmed), `<root>\controls.ini`,
/// `<root>\data\7952987A\controls.ini`, `<bin>\controls.ini`, then the working folder's (`cwd`).
fn controls_file(
    explicit: Option<&str>,
    root: &Path,
    bin_dir: &Path,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let explicit = explicit.map(str::trim).filter(|p| !p.is_empty()).map(PathBuf::from);
    explicit
        .into_iter()
        .chain([
            root.join("controls.ini"),
            root.join("data").join("7952987A").join("controls.ini"),
            bin_dir.join("controls.ini"),
        ])
        .chain(cwd.map(|d| d.join("controls.ini")))
        .find(|p| p.is_file())
}

/// The data folders to take each title's `crashes.log` and `settings.ini`
/// from, with the folder name they get in the zip: the one victory uses
/// (`configured`, `victory_core::Config`'s: `VICTORY_DATA_DIR`, else the user's
/// folder) as `data`, and without the variable (`env_set`) the folder beside
/// victory as well, which the launchers point the variable at.
fn data_dirs(configured: Option<PathBuf>, env_set: bool, root: &Path) -> Vec<(&'static str, PathBuf)> {
    let beside = root.join("data");
    match configured {
        Some(dir) if env_set || dir == beside => vec![("data", dir)],
        Some(dir) => vec![("data", dir), ("data-beside-victory", beside)],
        None => vec![("data", beside)],
    }
}

fn local_victory_logs() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("victory").join("logs"))
}

fn add_logs(entries: &mut Vec<(String, Vec<u8>)>, root: &Path, bin_dir: &Path) {
    add_logs_in(entries, root, bin_dir, local_victory_logs().as_deref());
}

fn add_logs_in(
    entries: &mut Vec<(String, Vec<u8>)>,
    root: &Path,
    bin_dir: &Path,
    local_logs: Option<&Path>,
) {
    let mut dirs = vec![
        (root.join("logs"), "logs"),
        (bin_dir.join("logs"), "bin/logs"),
    ];
    if let Some(dir) = local_logs {
        dirs.push((dir.to_path_buf(), "victory-logs"));
    }
    for (dir, prefix) in dirs {
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("log")) {
                    if let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) {
                        add_text_file(entries, format!("{prefix}/{name}"), &p);
                    }
                }
            }
        }
    }
}

pub fn run() -> Result<()> {
    let exe = std::env::current_exe().context("locating victory.exe")?;
    let bin_dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let root = bin_dir.parent().unwrap_or(bin_dir);

    let mut entries = Vec::new();
    add_logs(&mut entries, root, bin_dir);
    let mut add_file = |zip_name: String, path: &Path| add_text_file(&mut entries, zip_name, path);

    // 2. options.ini & controls.ini
    let options = root.join("options.ini");
    if options.is_file() {
        add_file("options.ini".to_owned(), &options);
    }
    let explicit = victory_core::switch::env("VICTORY_CONTROLS_INI");
    let home_controls = victory_core::config::default_home()
        .ok()
        .map(|h| h.join("controls.ini"))
        .filter(|p| p.is_file());
    if let Some(controls) = controls_file(explicit.as_deref(), root, bin_dir, std::env::current_dir().ok().as_deref())
        .or(home_controls)
    {
        add_file("controls.ini".to_owned(), &controls);
    }

    // 3. data\*\crashes.log & settings.ini
    let configured = victory_core::Config::load().ok().map(|c| c.data_dir);
    let env_set = std::env::var_os("VICTORY_DATA_DIR")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("VICTORY_DATA_DIR").filter(|v| !v.is_empty()))
        .is_some();
    for (prefix, data_dir) in data_dirs(configured, env_set, root) {
        if let Ok(rd) = fs::read_dir(&data_dir) {
            for ent in rd.flatten() {
                let sub = ent.path();
                if sub.is_dir() {
                    let title_id = sub.file_name().unwrap_or_default().to_string_lossy();
                    for fname in ["crashes.log", "settings.ini"] {
                        let p = sub.join(fname);
                        if p.is_file() {
                            add_file(format!("{prefix}/{title_id}/{fname}"), &p);
                        }
                    }
                }
            }
        }
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let out_dir = if root.join("logs").is_dir() {
        root.join("logs")
    } else {
        root.to_path_buf()
    };
    let zip_path = write_zip_unique(&out_dir, stamp, &entries)?;

    for (name, _) in &entries {
        println!("in the zip: {name}");
    }
    if entries.is_empty() {
        println!("No log files found yet.");
    }
    let kb = fs::metadata(&zip_path)
        .map_or(0, |m| m.len())
        .div_ceil(1024);
    println!(
        "Logs zipped ({kb} KB, Windows username stripped): {}",
        zip_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod zip_path_tests {
    use super::{next_zip_path, write_zip, write_zip_unique, write_zip_unique_with};

    #[test]
    fn zip_path_uses_a_suffix_instead_of_replacing_an_existing_archive() {
        let dir = std::env::temp_dir().join(format!("victory-zip-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let first = next_zip_path(&dir, 42);
        assert_eq!(first.file_name().unwrap(), "victory-logs-42.zip");
        std::fs::write(&first, b"keep this archive").unwrap();

        let second = next_zip_path(&dir, 42);
        assert_eq!(second.file_name().unwrap(), "victory-logs-42-1.zip");
        std::fs::write(&second, b"keep this archive too").unwrap();

        let third = next_zip_path(&dir, 42);
        assert_eq!(third.file_name().unwrap(), "victory-logs-42-2.zip");
        assert_eq!(std::fs::read(&first).unwrap(), b"keep this archive");
        assert_eq!(std::fs::read(&second).unwrap(), b"keep this archive too");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unique_writer_skips_names_claimed_before_it_starts() {
        let dir = std::env::temp_dir().join(format!("victory-zip-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("victory-logs-42.zip");
        let second = dir.join("victory-logs-42-1.zip");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();

        let path = write_zip_unique(&dir, 42, &[]).unwrap();
        assert_eq!(path.file_name().unwrap(), "victory-logs-42-2.zip");
        assert_eq!(std::fs::read(first).unwrap(), b"first");
        assert_eq!(std::fs::read(second).unwrap(), b"second");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unique_writer_retries_when_another_process_claims_the_name() {
        let dir = std::env::temp_dir().join(format!("victory-zip-race-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut attempts = 0;
        let path = write_zip_unique_with(&dir, 42, &[], |dest, entries| {
            attempts += 1;
            if attempts == 1 {
                std::fs::write(dest, b"created by racing process").unwrap();
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
            }
            write_zip(dest, entries)
        })
        .unwrap();

        assert_eq!(attempts, 2);
        assert_eq!(path.file_name().unwrap(), "victory-logs-42-1.zip");
        assert_eq!(
            std::fs::read(dir.join("victory-logs-42.zip")).unwrap(),
            b"created by racing process"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_zip_never_truncates_an_existing_archive() {
        let dir = std::env::temp_dir().join(format!("victory-zip-create-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("existing.zip");
        std::fs::write(&dest, b"keep this archive").unwrap();

        assert!(write_zip(&dest, &[]).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"keep this archive");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::{add_text_file, decode_text};

    #[test]
    fn unicode_entry_names_are_marked_as_utf8_in_both_headers() {
        let name = "logs/日本語.log";
        let dest = std::env::temp_dir().join(format!("victory-zip-utf8-{}.zip", std::process::id()));
        super::write_zip(&dest, &[(name.to_owned(), Vec::new())]).unwrap();
        let zip = std::fs::read(&dest).unwrap();
        std::fs::remove_file(dest).unwrap();
        let central = 30 + name.len();
        for (flags, filename) in [(6, 30), (central + 8, central + 46)] {
            assert_ne!(u16::from_le_bytes([zip[flags], zip[flags + 1]]) & (1 << 11), 0);
            assert_eq!(&zip[filename..filename + name.len()], name.as_bytes());
        }
    }

    #[test]
    fn same_named_logs_keep_their_source_directories() {
        let root = std::env::temp_dir().join(format!("victory-log-paths-{}", std::process::id()));
        let bin = root.join("bin");
        for (dir, data) in [(&root, "root"), (&bin, "bin")] {
            std::fs::create_dir_all(dir.join("logs")).unwrap();
            std::fs::write(dir.join("logs/play.log"), data).unwrap();
        }
        let mut entries = Vec::new();
        super::add_logs_in(&mut entries, &root, &bin, None);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            entries,
            [
                ("logs/play.log".into(), b"root".to_vec()),
                ("bin/logs/play.log".into(), b"bin".to_vec()),
            ]
        );
    }

    #[test]
    fn local_victory_logs_are_collected_under_victory_logs_prefix() {
        let root = std::env::temp_dir().join(format!("victory-log-local-{}", std::process::id()));
        let bin = root.join("bin");
        let local = root.join("local-victory-logs");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("victory.log"), "hello").unwrap();
        let mut entries = Vec::new();
        super::add_logs_in(&mut entries, &root, &bin, Some(&local));
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(entries, [("victory-logs/victory.log".into(), b"hello".to_vec())]);
    }

    /// A play.log written as UTF-16 LE (with its byte order mark) goes into
    /// the zip, decoded, with the profile path in it redacted. It was left
    /// out before: `fs::read_to_string` refused it and nothing said so.
    #[test]
    fn a_utf16_play_log_is_included_and_redacted() {
        let user = std::env::var("USERNAME").expect("USERNAME, which the redaction reads");
        assert!(user.len() >= 2, "a USERNAME the redaction acts on");
        let text = format!(r"INFO mods: C:\Users\{user}\VIctory\bin\victory.exe")
            + "\r\nERROR device removed\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let dir = std::env::temp_dir().join(format!("victory-ziplogs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let path = dir.join("play.log");
        std::fs::write(&path, &bytes).expect("the log written");
        let mut entries = Vec::new();
        add_text_file(&mut entries, "logs/play.log".to_owned(), &path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(entries.len(), 1, "the log is in the zip");
        let got = String::from_utf8(entries[0].1.clone()).expect("UTF-8 in the zip");
        assert_eq!(
            got,
            r"INFO mods: C:\Users\<user>\VIctory\bin\victory.exe".to_owned()
                + "\r\nERROR device removed\r\n"
        );
    }

    #[test]
    fn every_encoding_decodes() {
        let be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain("é ok".encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        assert_eq!(decode_text(&be), "é ok", "UTF-16 BE");
        // Cut off after an odd byte, and a lone surrogate: each a U+FFFD.
        assert_eq!(
            decode_text(&[0xFF, 0xFE, b'o', 0, b'k', 0, b'!']),
            "ok\u{FFFD}"
        );
        assert_eq!(decode_text(&[0xFF, 0xFE, 0x00, 0xD8, b'a', 0]), "\u{FFFD}a");
        assert_eq!(
            decode_text(b"\xEF\xBB\xBFkey = 1"),
            "key = 1",
            "UTF-8 without its mark"
        );
        assert_eq!(decode_text("plain é".as_bytes()), "plain é");
        // A code-page byte (0xE9, é in Windows-1252) is replaced, the rest kept.
        assert_eq!(
            decode_text(b"caf\xE9 crash at +0x19f4f58"),
            "caf\u{FFFD} crash at +0x19f4f58"
        );
    }
}

#[cfg(test)]
mod place_tests {
    use super::{controls_file, data_dirs};
    use std::path::{Path, PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("victory-ziplogs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        dir
    }

    /// The controls file victory loads, in victory's order: `VICTORY_CONTROLS_INI`,
    /// beside the folder of `bin`, the title's data folder there, then `bin`.
    #[test]
    fn the_controls_file_is_the_one_victory_reads() {
        let root = scratch("controls");
        let bin = root.join("bin");
        let title = root.join("data").join("7952987A");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&title).unwrap();
        assert_eq!(controls_file(None, &root, &bin, None), None);
        // The working folder comes last, as in the game's loader.
        let cwd = root.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("controls.ini"), "w").unwrap();
        assert_eq!(controls_file(None, &root, &bin, Some(&cwd)), Some(cwd.join("controls.ini")));
        std::fs::write(bin.join("controls.ini"), "a").unwrap();
        assert_eq!(controls_file(None, &root, &bin, None), Some(bin.join("controls.ini")));
        assert_eq!(controls_file(None, &root, &bin, Some(&cwd)), Some(bin.join("controls.ini")));
        std::fs::write(title.join("controls.ini"), "b").unwrap();
        assert_eq!(controls_file(None, &root, &bin, None), Some(title.join("controls.ini")));
        std::fs::write(root.join("controls.ini"), "c").unwrap();
        assert_eq!(controls_file(None, &root, &bin, None), Some(root.join("controls.ini")));
        let elsewhere = root.join("mine.ini");
        std::fs::write(&elsewhere, "d").unwrap();
        let given = format!(" {} ", elsewhere.display());
        assert_eq!(controls_file(Some(&given), &root, &bin, None), Some(elsewhere.clone()));
        // A path given that is not there: victory goes on to its own places.
        let missing = root.join("missing.ini").display().to_string();
        assert_eq!(controls_file(Some(&missing), &root, &bin, None), Some(root.join("controls.ini")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Without `VICTORY_DATA_DIR` victory keeps its data in the user's folder
    /// (`victory_core::Config`): that one is taken, and the folder beside victory
    /// too, as the launchers use it. With the variable, that folder only.
    #[test]
    fn the_data_folders_are_the_ones_victory_writes() {
        let root = Path::new("L:/VIctory");
        let user = PathBuf::from("U:/AppData/Local/victory/data");
        assert_eq!(
            data_dirs(Some(user.clone()), false, root),
            vec![("data", user.clone()), ("data-beside-victory", root.join("data"))]
        );
        let set = PathBuf::from("D:/saves");
        assert_eq!(data_dirs(Some(set.clone()), true, root), vec![("data", set)]);
        // The launchers point the variable beside victory: one folder, once.
        assert_eq!(data_dirs(Some(root.join("data")), false, root), vec![("data", root.join("data"))]);
        assert_eq!(data_dirs(None, false, root), vec![("data", root.join("data"))]);
    }
}

#[cfg(test)]
mod harden_tests {
    use super::{add_text_file_capped, sanitize_text_with, write_zip};

    #[test]
    fn sanitize_redacts_across_drives_separators_case_and_word_boundaries() {
        let profile = Some(r"C:\Users\Sam");
        let user = Some("Sam");
        assert_eq!(
            sanitize_text_with(r"at C:\Users\Sam\VIctory\bin\victory.exe", profile, user),
            r"at C:\Users\<user>\VIctory\bin\victory.exe"
        );
        assert_eq!(
            sanitize_text_with("at c:/users/SAM/game and C:\\\\Users\\\\Sam\\\\x", profile, user),
            "at c:/users/<user>/game and C:\\\\Users\\\\<user>\\\\x"
        );
        assert_eq!(
            sanitize_text_with(r"\\?\D:\Users\Sam\x /mnt/c/Users/Sam", profile, user),
            r"\\?\D:\Users\<user>\x /mnt/c/Users/<user>"
        );
        // Word boundary: Sammy is another user, and bare "Sam" outside a path is untouched.
        assert_eq!(
            sanitize_text_with(r"C:\Users\Sammy\x Sam said", profile, user),
            r"C:\Users\Sammy\x Sam said"
        );
    }

    #[test]
    fn oversized_utf8_and_utf16_logs_are_tail_capped_on_line_boundary() {
        let dir = std::env::temp_dir().join(format!("victory-ziplogs-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let log: String = (0..200).map(|i| format!("line {i:04}\n")).collect();
        let utf8_path = dir.join("big.log");
        std::fs::write(&utf8_path, log.as_bytes()).unwrap();

        let mut utf16 = vec![0xFFu8, 0xFE];
        utf16.extend(log.encode_utf16().flat_map(u16::to_le_bytes));
        let utf16_path = dir.join("big16.log");
        std::fs::write(&utf16_path, &utf16).unwrap();

        let mut entries = Vec::new();
        add_text_file_capped(&mut entries, "logs/big.log".to_owned(), &utf8_path, 500, 120);
        add_text_file_capped(&mut entries, "logs/big16.log".to_owned(), &utf16_path, 500, 240);
        assert_eq!(entries.len(), 2);

        for (name, data) in &entries {
            let text = std::str::from_utf8(data).expect("valid UTF-8");
            assert!(text.starts_with("[truncated to last 64 MiB]\n"), "{name}: {text}");
            let body = text.strip_prefix("[truncated to last 64 MiB]\n").unwrap();
            assert!(body.starts_with("line "), "{name}: {body}");
            assert!(body.ends_with("line 0199\n"), "{name}: {body}");
        }

        // Level-9 deflate packs repetitive logs much smaller than raw.
        let zip_path = dir.join("packed.zip");
        write_zip(&zip_path, &[("logs/big.log".to_owned(), log.as_bytes().to_vec())]).unwrap();
        let zip_bytes = std::fs::read(&zip_path).unwrap();
        assert!(zip_bytes.len() * 4 < log.len(), "zip {} vs raw {}", zip_bytes.len(), log.len());
        let round = victory_hle::zip::read(&zip_bytes).unwrap();
        assert_eq!(round[0].1, log.as_bytes());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

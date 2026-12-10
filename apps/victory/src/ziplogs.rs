//! `victory zip-logs`: bundles the latest logs and settings into a single `.zip`
//! with the user's own profile path and common profile paths redacted in
//! text entries.

use std::ffi::OsStr;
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

// Wine's Windows user can differ from the host account. Match the profile
// directory itself, including mixed separators and escaped log paths.
fn sanitize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let sep = ['/', '\\'];
    for (i, _) in input.match_indices(sep) {
        if i < copied {
            continue;
        }
        // Only absolute paths. Leave ordinary asset folders like data/users/ intact.
        if input[..i]
            .ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\'))
        {
            continue;
        }
        if input[i..].starts_with("//")
            && (input[..i].ends_with("http:") || input[..i].ends_with("https:"))
        {
            continue;
        }
        let path = input[i..].trim_start_matches(sep);
        let Some(end) = path.find(sep) else { continue };
        let root = &path[..end];
        if !root.eq_ignore_ascii_case("Users") && !root.eq_ignore_ascii_case("home") {
            continue;
        }
        let rest = path[end..].trim_start_matches(sep);
        let user = rest
            .split(['/', '\\', '"', '\r', '\n', '\t', '\0'])
            .next()
            .unwrap_or_default();
        // Preserve a trailing diagnostic. A space alone can be part of the name.
        let user = user.split_once(": ").map_or(user, |(name, _)| name);
        if user.is_empty() || matches!(user, "." | ".." | "<user>") {
            continue;
        }
        let start = input.len() - rest.len();
        out.push_str(&input[copied..start]);
        out.push_str("<user>");
        copied = start + user.len();
    }
    out.push_str(&input[copied..]);
    out
}

#[cfg(test)]
mod redaction_tests {
    use super::sanitize_text;

    #[test]
    fn masks_profile_components_without_relying_on_the_process_username() {
        for (input, expected) in [
            (r"D:\uSeRs\Example Name\logs", r"D:\uSeRs\<user>\logs"),
            (r"C:/Users/Tést-user\cache", r"C:/Users/<user>\cache"),
            (r"Z:\home\host-user\game", r"Z:\home\<user>\game"),
            (
                r#"{"path":"C:\\Users\\Example\\file"}"#,
                r#"{"path":"C:\\Users\\<user>\\file"}"#,
            ),
            (
                "a=/home/x/a b=/home/y/b",
                "a=/home/<user>/a b=/home/<user>/b",
            ),
            ("\"/home/Example Name\"\r\nnext", "\"/home/<user>\"\r\nnext"),
        ] {
            assert_eq!(sanitize_text(input), expected);
            assert_eq!(sanitize_text(expected), expected);
        }
    }

    #[test]
    fn preserves_unrelated_diagnostics() {
        assert_eq!(
            sanitize_text(r"C:\Users\Example Name: access denied"),
            r"C:\Users\<user>: access denied"
        );
        assert_eq!(
            sanitize_text("https://users/example/log"),
            "https://users/example/log"
        );
        let input = r"data/users/mesh /home/../lib D:\UsersBackup\file C:\Users\";
        assert_eq!(sanitize_text(input), input);
    }
}

/// The components of a profile folder's path (`D:\Profiles\Alice` gives
/// `D:`, `Profiles`, `Alice`), for [`redact_profile`]; `None` for a path
/// with no folder above its last component, where there is nothing to tell
/// the profile's name from any other word.
fn profile_components(profile: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = profile
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    (parts.len() >= 2).then_some(parts)
}

/// Where `component` ends in `text` if `text` starts with it, compared
/// without regard to case.
fn component_end(text: &str, component: &str) -> Option<usize> {
    let mut rest = text.char_indices();
    let mut end = 0;
    for wanted in component.chars() {
        let (at, found) = rest.next()?;
        if !found.to_lowercase().eq(wanted.to_lowercase()) {
            return None;
        }
        end = at + found.len_utf8();
    }
    Some(end)
}

/// Whether a path component can end where `rest` begins: at the end of the
/// text, at a separator, or at a character that closes a path in a log
/// line. A letter, a digit or another character of a name means a longer
/// name that only starts alike (`Alice2`, `Alice.bak`), which is not the
/// profile's.
fn ends_component(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        None => true,
        Some('.') => chars.next().is_none_or(char::is_whitespace),
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '/' | '\\' | '"' | '\'' | '\0' | ':' | ',' | ';' | ')' | ']' | '}' | '<' | '>' | '|' | '?' | '*'
                )
        }
    }
}

/// `input` with the last component of the user's own profile folder
/// replaced by `<user>` wherever the folder's whole path is written:
/// in any case, with either separator, and with separators doubled as an
/// escaped path has them. [`sanitize_text`] knows a profile by the folder
/// above it (`Users`, `home`); this one knows the folder Windows gives
/// (`USERPROFILE`), which can be anywhere (`D:\Profiles\Alice`) and need not
/// be named as the account is.
fn redact_profile(input: &str, profile: &str) -> String {
    let Some(parts) = profile_components(profile) else {
        return input.to_owned();
    };
    let sep = ['/', '\\'];
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    for (start, _) in input.char_indices() {
        if start < copied {
            continue;
        }
        // Not in the middle of a longer word (`XD:\Profiles\Alice`).
        if input[..start].ends_with(char::is_alphanumeric) {
            continue;
        }
        let mut at = start;
        let mut name = start;
        let mut matched = true;
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                let after = input[at..].trim_start_matches(sep);
                if after.len() == input.len() - at {
                    matched = false;
                    break;
                }
                at = input.len() - after.len();
            }
            name = at;
            match component_end(&input[at..], part) {
                Some(len) => at += len,
                None => {
                    matched = false;
                    break;
                }
            }
        }
        if matched && ends_component(&input[at..]) {
            out.push_str(&input[copied..name]);
            out.push_str("<user>");
            copied = at;
        }
    }
    out.push_str(&input[copied..]);
    out
}

/// The user's profile folder as Windows gives it (`USERPROFILE`), read once.
fn own_profile() -> Option<&'static str> {
    static PROFILE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PROFILE
        .get_or_init(|| std::env::var("USERPROFILE").ok().filter(|p| !p.trim().is_empty()))
        .as_deref()
}

/// Every redaction of a text entry: the user's own profile folder by its
/// exact path ([`redact_profile`]), then profile folders by where they
/// lie ([`sanitize_text`]).
fn redact(input: &str, profile: Option<&str>) -> String {
    match profile {
        Some(profile) => sanitize_text(&redact_profile(input, profile)),
        None => sanitize_text(input),
    }
}

#[cfg(test)]
mod profile_redaction_tests {
    use super::{redact, redact_profile};

    #[test]
    fn a_profile_outside_users_is_redacted_by_its_exact_path() {
        // No `Users` or `home` above it, and not named as the account is:
        // only the path Windows gives finds it.
        let profile = r"D:\Profiles\Alice";
        for (input, expected) in [
            (r"cache D:\Profiles\Alice\AppData\Local\victory", r"cache D:\Profiles\<user>\AppData\Local\victory"),
            (r"d:/profiles/ALICE/x", r"d:/profiles/<user>/x"),
            (r#"{"path":"D:\\Profiles\\Alice\\file"}"#, r#"{"path":"D:\\Profiles\\<user>\\file"}"#),
            ("folder=D:\\Profiles\\Alice\r\nnext", "folder=D:\\Profiles\\<user>\r\nnext"),
            (r"D:\Profiles\Alice: access denied", r"D:\Profiles\<user>: access denied"),
            (r"D:\Profiles\Alice", r"D:\Profiles\<user>"),
            (r"a D:\Profiles\Alice\x b D:/Profiles/Alice/y", r"a D:\Profiles\<user>\x b D:/Profiles/<user>/y"),
            (r"left D:\Profiles\Alice.", r"left D:\Profiles\<user>."),
        ] {
            assert_eq!(redact_profile(input, profile), expected);
            // What is redacted stays as it is.
            assert_eq!(redact_profile(expected, profile), expected);
            assert_eq!(redact(input, Some(profile)), expected);
        }
    }

    #[test]
    fn a_longer_name_that_starts_alike_is_left_alone() {
        let profile = r"D:\Profiles\Alice";
        for input in [
            r"D:\Profiles\Alice2\file",
            r"D:\Profiles\Alice.bak\file",
            r"D:\Profiles\Alice_old",
            r"D:\Profiles\Alicia\file",
            r"XD:\Profiles\Alice\file",
            r"D:\Profiles2\Alice\file",
            r"D:\Profiles",
            r"Alice opened D:\Profiles",
            "",
        ] {
            assert_eq!(redact_profile(input, profile), input, "{input}");
        }
    }

    #[test]
    fn short_and_unicode_names_and_other_drives_are_redacted() {
        assert_eq!(redact_profile(r"E:\P\A\log", r"E:\P\A"), r"E:\P\<user>\log");
        assert_eq!(redact_profile(r"E:\P\AB\log", r"E:\P\A"), r"E:\P\AB\log");
        assert_eq!(
            redact_profile(r"x:\хранилище\ЖЕНЯ\play.log", r"X:\Хранилище\Женя"),
            r"x:\хранилище\<user>\play.log"
        );
        assert_eq!(
            redact_profile(r"\\server\share\Tést-user\cache", r"\\server\share\Tést-user"),
            r"\\server\share\<user>\cache"
        );
    }

    #[test]
    fn a_profile_with_no_folder_above_it_redacts_nothing() {
        for profile in ["", "Alice", r"D:\", "/"] {
            assert_eq!(redact_profile(r"D:\ Alice D:\Alice", profile), r"D:\ Alice D:\Alice");
        }
    }

    #[test]
    fn the_exact_path_and_the_common_folders_are_both_redacted() {
        // The account's name differs from its folder's, and a second
        // profile is named on the same line.
        let line = r"C:\Users\Bob\x and D:\Profiles\Alice\y";
        assert_eq!(
            redact(line, Some(r"D:\Profiles\Alice")),
            r"C:\Users\<user>\x and D:\Profiles\<user>\y"
        );
        // Without a profile folder to go by, the common folders still are.
        assert_eq!(redact(line, None), r"C:\Users\<user>\x and D:\Profiles\Alice\y");
        // A profile under `Users` is redacted once, not twice.
        assert_eq!(
            redact(r"C:\Users\Alice\x", Some(r"C:\Users\Alice")),
            r"C:\Users\<user>\x"
        );
    }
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
pub(crate) fn decode_text(bytes: &[u8]) -> String {
    match bytes {
        [0xFF, 0xFE, rest @ ..] => decode_utf16_bytes(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => decode_utf16_bytes(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Adds the file at `path`, decoded ([`decode_text`]) and redacted
/// ([`redact`]), to `entries` as `zip_name`; a file that cannot be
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
    let clean = redact(&decoded, own_profile());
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

/// Rejects entries whose size, or the running archive offset they push past
/// `u32::MAX`, cannot be represented in a 32-bit zip, instead of silently
/// truncating them in the headers. Pure: takes `(name, len)` pairs, no data.
fn validate_zip_sizes(entries: &[(&str, usize)]) -> Result<()> {
    // The EOCD entry counts are 16-bit fields.
    if entries.len() > usize::from(u16::MAX) {
        anyhow::bail!(
            "zip has {} entries, more than the u16::MAX ({}) a classic zip can hold",
            entries.len(),
            u16::MAX
        );
    }
    let mut offset: u64 = 0;
    // Central directory bytes: 46-byte header + name, per entry. The EOCD
    // central-directory size is a 32-bit field.
    let mut central: u64 = 0;
    for (name, len) in entries {
        let len = u64::try_from(*len).unwrap_or(u64::MAX);
        let name_len = u64::try_from(name.len()).unwrap_or(u64::MAX);
        // The local and central headers write the name length as u16.
        if name_len > u64::from(u16::MAX) {
            anyhow::bail!(
                "zip entry {name:?} has a name of {name_len} bytes, longer than u16::MAX ({})",
                u16::MAX
            );
        }
        // Local header (30 bytes) + name + data, the bytes this entry adds.
        // Saturating: a fabricated len near usize::MAX must not overflow here.
        let entry = 30u64.saturating_add(name_len).saturating_add(len);
        offset = offset.saturating_add(entry);
        central = central.saturating_add(46u64.saturating_add(name_len));
        if len > u32::MAX as u64 || offset > u32::MAX as u64 {
            anyhow::bail!(
                "zip entry {name:?} does not fit in a 32-bit zip (size {len} bytes, running offset {offset})"
            );
        }
    }
    // The EOCD central-directory size is a 32-bit field.
    if central > u32::MAX as u64 {
        anyhow::bail!(
            "zip central directory would be {central} bytes, larger than u32::MAX ({})",
            u32::MAX
        );
    }
    Ok(())
}

fn write_zip(dest: &Path, entries: &[(String, Vec<u8>)]) -> Result<()> {
    let sizes: Vec<(&str, usize)> = entries.iter().map(|(n, d)| (n.as_str(), d.len())).collect();
    validate_zip_sizes(&sizes)?;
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
/// `<root>\data\7952987A\controls.ini`, `<bin>\controls.ini`, the working
/// folder's (`cwd`), then the folder of the title's `settings.ini`
/// (`settings_dir`: `<data>\7952987A` of the data folder victory uses).
fn controls_file(
    explicit: Option<&str>,
    root: &Path,
    bin_dir: &Path,
    cwd: Option<&Path>,
    settings_dir: Option<&Path>,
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
        .chain(settings_dir.map(|d| d.join("controls.ini")))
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

/// Whether a file in a logs folder goes into the zip: the logs, and the
/// text files diagnostics leave there (`*.txt`).
fn is_log_text(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("log") || e.eq_ignore_ascii_case("txt"))
}

/// The text files the layer keeps beside its compiled pipelines, which a
/// report on pipelines compiled again or drawn wrong needs and which are in
/// no logs folder: the static samplers' order (Wine) and the pipelines
/// lists.
const PIPELINE_NOTES: [&str; 3] = ["static-samplers.txt", "quad-pipelines.txt", "drawn-pipelines.txt"];
/// The largest of them taken: they are lists of names, a few hundred KB.
const PIPELINE_NOTE_MAX: u64 = 8 << 20;

/// The pipelines folders to look in, the one in use first: the folder
/// `victory run` takes, `VICTORY_PIPELINE_CACHE_DIR` (`env`) else
/// `pipeline_cache_dir` of the title's settings file (`setting`), read as
/// run reads them (`victory_core::config::pipelines_override`); then
/// `pipelines` under the cache victory uses (`cache`), and under the `cache`
/// folder beside victory, which the launchers name.
fn pipeline_dirs(
    env: Option<&OsStr>,
    setting: Option<&str>,
    cache: Option<&Path>,
    root: &Path,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let explicit = victory_core::config::pipelines_override(env, setting).map(|(dir, _)| dir);
    for dir in explicit
        .into_iter()
        .chain(cache.map(|c| c.join("pipelines")))
        .chain([root.join("cache").join("pipelines")])
    {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Adds each of [`PIPELINE_NOTES`] from the first of `dirs` that has it,
/// as `cache/pipelines/<name>`.
fn add_pipeline_notes(entries: &mut Vec<(String, Vec<u8>)>, dirs: &[PathBuf]) {
    for name in PIPELINE_NOTES {
        let found = dirs.iter().map(|dir| dir.join(name)).find(|p| p.is_file());
        if let Some(path) = found
            && fs::metadata(&path).is_ok_and(|m| m.len() <= PIPELINE_NOTE_MAX)
        {
            add_text_file(entries, format!("cache/pipelines/{name}"), &path);
        }
    }
}

#[cfg(test)]
fn add_logs(entries: &mut Vec<(String, Vec<u8>)>, root: &Path, bin_dir: &Path) {
    add_logs_in(entries, root, bin_dir, None);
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
                if p.is_file() && is_log_text(&p) {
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
    add_logs_in(&mut entries, root, bin_dir, local_victory_logs().as_deref());
    let mut add_file = |zip_name: String, path: &Path| add_text_file(&mut entries, zip_name, path);

    // 2. options.ini & controls.ini, and the package's build note
    for name in ["options.ini", "BUILD.txt"] {
        let path = root.join(name);
        if path.is_file() {
            add_file(name.to_owned(), &path);
        }
    }
    // The data folder victory uses, and whether `VICTORY_DATA_DIR` names it, read
    // as victory reads the variable (spaces and quotes trimmed, empty = unset).
    let configured = victory_core::Config::load().ok().map(|c| c.data_dir);
    let env_set = victory_core::config::env_path("VICTORY_DATA_DIR").is_some();
    let explicit = victory_core::switch::env("VICTORY_CONTROLS_INI");
    let home_controls = victory_core::config::default_home()
        .ok()
        .map(|h| h.join("controls.ini"))
        .filter(|p| p.is_file());
    let cwd = std::env::current_dir().ok();
    let settings_dir = configured.as_ref().map(|d| d.join("7952987A"));
    if let Some(controls) =
        controls_file(explicit.as_deref(), root, bin_dir, cwd.as_deref(), settings_dir.as_deref())
            .or(home_controls)
    {
        add_file("controls.ini".to_owned(), &controls);
    }

    // 3. data\*\crashes.log & settings.ini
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

    // 4. the text files beside the compiled pipelines
    let cache = victory_core::Config::load().ok().map(|c| c.cache_dir);
    let env = std::env::var_os("VICTORY_PIPELINE_CACHE_DIR");
    let setting = settings_dir
        .as_ref()
        .and_then(|d| victory_hle::settings::layer_value(&d.join("settings.ini"), "pipeline_cache_dir"));
    add_pipeline_notes(
        &mut entries,
        &pipeline_dirs(env.as_deref(), setting.as_deref(), cache.as_deref(), root),
    );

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
    println!("Logs zipped ({kb} KB): {}", zip_path.display());
    println!("Review the ZIP before sharing. File names and other personal information may remain.");
    Ok(())
}

#[cfg(test)]
mod zip_path_tests {
    use super::{
        next_zip_path, validate_zip_sizes, write_zip, write_zip_unique, write_zip_unique_with,
    };

    #[test]
    fn write_zip_roundtrips_valid_entries() {
        let dir = std::env::temp_dir().join(format!("victory-zip-golden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("golden.zip");
        let entries = vec![
            ("a.txt".to_owned(), b"hi".to_vec()),
            ("b.txt".to_owned(), b"there".to_vec()),
        ];
        write_zip(&dest, &entries).unwrap();
        let zip = std::fs::read(&dest).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let round = victory_hle::zip::read(&zip).expect("read written zip");
        assert_eq!(round, entries);
    }

    /// Sizes that cannot be represented in a 32-bit zip are rejected, not
    /// silently truncated by the `as u32` casts they replace.
    #[test]
    fn oversized_entries_are_rejected_instead_of_truncated() {
        // A size past u32::MAX: rejected (pre-fix this truncated to 16).
        let huge: usize = (1usize << 32) + 16;
        let error = validate_zip_sizes(&[("big.log", huge)]).unwrap_err();
        assert!(error.to_string().contains("big.log"), "{error}");
        // The largest size that still fits exactly, with its header bytes: ok.
        let fits = u32::MAX as usize - 30 - "max.log".len();
        assert!(validate_zip_sizes(&[("max.log", fits)]).is_ok());
        // u32::MAX alone pushes the running offset past u32::MAX: rejected.
        assert!(validate_zip_sizes(&[("max.log", u32::MAX as usize)]).is_err());
    }

    /// The 16-bit name-length field (`name_bytes.len() as u16`) must not
    /// truncate: names longer than u16::MAX bytes are rejected.
    #[test]
    fn oversized_names_are_rejected_instead_of_truncated() {
        // u16::MAX bytes of 'a': the largest name that fits, ok.
        let max_name = "a".repeat(u16::MAX as usize);
        let max_data = u32::MAX as usize - 30 - max_name.len();
        assert!(validate_zip_sizes(&[(&max_name, max_data)]).is_ok());
        // One byte longer: the header's u16 name length would wrap to 0.
        let over_name = "a".repeat(u16::MAX as usize + 1);
        let error = validate_zip_sizes(&[(&over_name, 1)]).unwrap_err();
        assert!(error.to_string().contains("u16::MAX"), "{error}");
    }

    /// The EOCD entry counts are 16-bit: more than u16::MAX entries are
    /// rejected instead of wrapping the count.
    #[test]
    fn too_many_entries_are_rejected_instead_of_truncated() {
        // u16::MAX tiny entries: the count still fits, ok.
        let max_entries: Vec<(&str, usize)> =
            (0..u16::MAX).map(|_| ("e", 0)).collect();
        assert_eq!(max_entries.len(), usize::from(u16::MAX));
        assert!(validate_zip_sizes(&max_entries).is_ok());
        // One entry more: `entries.len() as u16` would wrap to 0.
        let over_entries: Vec<(&str, usize)> =
            (0..=u16::MAX).map(|_| ("e", 0)).collect();
        let error = validate_zip_sizes(&over_entries).unwrap_err();
        assert!(error.to_string().contains("u16::MAX"), "{error}");
    }

    /// The EOCD central-directory size is 32-bit: a directory past u32::MAX
    /// bytes is rejected instead of truncating `central.len() as u32`.
    #[test]
    fn oversized_central_directory_is_rejected_instead_of_truncated() {
        // u16::MAX entries whose running local offset (65535 * 65530 ≈
        // 4.2945 GB) stays within u32::MAX, but whose central directory
        // (65535 * 65546 bytes) does not: only the central check can catch
        // this, so the message must name the central directory.
        let big_name = "b".repeat(65_500);
        let entries: Vec<(&str, usize)> = vec![(&big_name, 0); u16::MAX as usize];
        let error = validate_zip_sizes(&entries).unwrap_err();
        assert!(
            error.to_string().contains("central directory"),
            "{error}"
        );
    }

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
        let text = r"INFO mods: C:\Users\Example Name\VIctory\bin\victory.exe".to_owned()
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
        assert_eq!(controls_file(None, &root, &bin, None, None), None);
        // The working folder comes last, as in the game's loader.
        let cwd = root.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("controls.ini"), "w").unwrap();
        assert_eq!(controls_file(None, &root, &bin, Some(&cwd), None), Some(cwd.join("controls.ini")));
        std::fs::write(bin.join("controls.ini"), "a").unwrap();
        assert_eq!(controls_file(None, &root, &bin, None, None), Some(bin.join("controls.ini")));
        assert_eq!(controls_file(None, &root, &bin, Some(&cwd), None), Some(bin.join("controls.ini")));
        std::fs::write(title.join("controls.ini"), "b").unwrap();
        assert_eq!(controls_file(None, &root, &bin, None, None), Some(title.join("controls.ini")));
        std::fs::write(root.join("controls.ini"), "c").unwrap();
        assert_eq!(controls_file(None, &root, &bin, None, None), Some(root.join("controls.ini")));
        let elsewhere = root.join("mine.ini");
        std::fs::write(&elsewhere, "d").unwrap();
        let given = format!(" {} ", elsewhere.display());
        assert_eq!(controls_file(Some(&given), &root, &bin, None, None), Some(elsewhere.clone()));
        // A path given that is not there: victory goes on to its own places.
        let missing = root.join("missing.ini").display().to_string();
        assert_eq!(
            controls_file(Some(&missing), &root, &bin, None, None),
            Some(root.join("controls.ini"))
        );
        // The folder of the title's settings.ini comes after them all, as in the
        // game's loader: a file there is the one taken when no other place has one.
        let data = root.join("user-data").join("7952987A");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("controls.ini"), "e").unwrap();
        assert_eq!(
            controls_file(None, &root, &bin, None, Some(&data)),
            Some(root.join("controls.ini"))
        );
        for p in [root.join("controls.ini"), title.join("controls.ini"), bin.join("controls.ini")] {
            std::fs::remove_file(p).unwrap();
        }
        assert_eq!(
            controls_file(None, &root, &bin, None, Some(&data)),
            Some(data.join("controls.ini"))
        );
        assert_eq!(
            controls_file(None, &root, &bin, Some(&cwd), Some(&data)),
            Some(cwd.join("controls.ini"))
        );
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
    use super::{add_text_file_capped, redact, write_zip};

    #[test]
    fn sanitize_redacts_across_drives_separators_case_and_word_boundaries() {
        let profile = Some(r"C:\Users\Sam");
        assert_eq!(
            redact(r"at C:\Users\Sam\Victory\bin\victory.exe", profile),
            r"at C:\Users\<user>\Victory\bin\victory.exe"
        );
        assert_eq!(
            redact("at c:/users/SAM/game and C:\\\\Users\\\\Sam\\\\x", profile),
            "at c:/users/<user>/game and C:\\\\Users\\\\<user>\\\\x"
        );
        assert_eq!(
            redact(r"\\?\D:\Users\Sam\x /home/Sam/y", profile),
            r"\\?\D:\Users\<user>\x /home/<user>/y"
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

#[cfg(test)]
mod contents_tests {
    use super::{PIPELINE_NOTES, add_logs, add_pipeline_notes, pipeline_dirs};
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("victory-zip-contents-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Diagnostics' text files in a logs folder go in beside the logs;
    /// an earlier zip and other files there do not.
    #[test]
    fn text_files_in_the_logs_folder_are_taken_with_the_logs() {
        let root = scratch("logs");
        let logs = root.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        for name in ["play.log", "stacks.TXT", "victory-logs-1.zip", "frame.png"] {
            std::fs::write(logs.join(name), name).unwrap();
        }
        let mut entries = Vec::new();
        add_logs(&mut entries, &root, &root.join("bin"));
        std::fs::remove_dir_all(&root).unwrap();
        let mut names: Vec<_> = entries.into_iter().map(|(name, _)| name).collect();
        names.sort();
        assert_eq!(names, ["logs/play.log", "logs/stacks.TXT"]);
    }

    /// The folder in use comes first, and one named twice is looked in once.
    #[test]
    fn the_pipelines_folder_in_use_is_looked_in_first() {
        let root = Path::new("root");
        let env = |v: &'static str| Some(OsStr::new(v));
        assert_eq!(
            pipeline_dirs(env(" elsewhere "), None, Some(Path::new("cache")), root),
            [PathBuf::from("elsewhere"), Path::new("cache").join("pipelines"), root.join("cache").join("pipelines")]
        );
        assert_eq!(
            pipeline_dirs(env(""), None, Some(&root.join("cache")), root),
            [root.join("cache").join("pipelines")]
        );
        assert_eq!(
            pipeline_dirs(None, None, None, root),
            [root.join("cache").join("pipelines")]
        );
    }

    /// The folder `victory run` keeps pipelines in comes first however it was
    /// named: a quoted variable (cmd keeps the quotes of
    /// `set VICTORY_PIPELINE_CACHE_DIR="D:\my pso"`), or the settings file's
    /// `pipeline_cache_dir` when the variable is
    /// unset or blank; the variable wins over the file, `default` names none.
    #[test]
    fn the_pipelines_folder_is_the_one_run_uses() {
        let root = Path::new("root");
        let first = |env: Option<&str>, setting: Option<&str>| {
            pipeline_dirs(env.map(OsStr::new), setting, None, root).remove(0)
        };
        assert_eq!(first(Some("\"D:\\my pso\" "), None), PathBuf::from(r"D:\my pso"));
        assert_eq!(first(None, Some(r"E:\pso")), PathBuf::from(r"E:\pso"));
        assert_eq!(first(Some(" "), Some(r"E:\pso")), PathBuf::from(r"E:\pso"));
        assert_eq!(first(Some(r"D:\env"), Some(r"E:\pso")), PathBuf::from(r"D:\env"));
        assert_eq!(first(None, Some("default")), root.join("cache").join("pipelines"));
    }

    /// `static-samplers.txt` and the pipelines lists are taken from the
    /// first folder that has each, redacted like every text; the compiled
    /// pipelines beside them are not.
    #[test]
    fn the_notes_beside_the_pipelines_are_taken_and_nothing_else_there() {
        let root = scratch("notes");
        let (first, second) = (root.join("first"), root.join("second"));
        for dir in [&first, &second] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(second.join("static-samplers.txt"), "second").unwrap();
        std::fs::write(first.join("quad-pipelines.txt"), r"C:\Users\Example Name\x").unwrap();
        std::fs::write(second.join("quad-pipelines.txt"), "not this one").unwrap();
        std::fs::write(first.join("created-pipelines.bin"), [0u8; 8]).unwrap();
        let mut entries = Vec::new();
        add_pipeline_notes(&mut entries, &[first, second, root.join("missing")]);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            entries,
            [
                ("cache/pipelines/static-samplers.txt".to_owned(), b"second".to_vec()),
                ("cache/pipelines/quad-pipelines.txt".to_owned(), br"C:\Users\<user>\x".to_vec()),
            ]
        );
        assert!(PIPELINE_NOTES.contains(&"static-samplers.txt"));
    }
}

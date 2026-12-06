//! The logs for a report in one zip (`victory zip-logs`, F1's ZIP LOGS FOR A BUG REPORT).
//!
//! A report needs the play log and the crash logs, and finding three files in
//! three folders is where reports go wrong. Plain logs are also large (tens of
//! MB for a long run), while deflate at level 9 packs one to about a tenth. So
//! this writes `<home>\reports\victory-logs-<date>-<time>.zip` with whatever of
//! these exists:
//!
//! - the play log: the one this run writes (`VICTORY_LOG_FILE`), else the newest
//!   `victory-*.log` in `<home>\logs` (`victory-play-...` from victory.exe,
//!   `victory-nvidia-...` from the script launcher);
//! - per title folder `<data>\<title id>`: `crashes.log`, and the newest
//!   `*.crash.log` in its `temp`.
//!
//! Nothing else: no saves, settings, shaders or game files. A file over [`MOST`] is cut to
//! its last [`TAIL`] bytes (the end holds the crash) and `README.txt` in the zip says so. In
//! the zipped copies the user folder in paths (`%USERPROFILE%`) is written as `%USERPROFILE%`
//! (README.txt says so). That is all: 8.3 short paths (`NAME~1`) and the user name outside a
//! path stay as they are, so look through a log before posting it.

use crate::zip;
use std::io;
use std::path::{Path, PathBuf};

/// The largest log put in the zip whole; a bigger one gets only its last [`TAIL`] bytes.
pub const MOST: u64 = 200 << 20;
/// The cap in the game, where the zip is built in the game's own memory (the log is read
/// whole, then copied again by [`hide_profile`]): a log over this gets its last [`TAIL`] bytes.
pub const MOST_IN_GAME: u64 = 64 << 20;
/// How much of the end of a log over [`MOST`] goes in the zip (the crash is at the end).
pub const TAIL: u64 = 64 << 20;
/// Deflate's strongest level: logs are text, packed once and read once.
const LEVEL: i32 = 9;

/// `%LOCALAPPDATA%\victory`, or the folder `VICTORY_HOME` names.
pub fn home() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    set("VICTORY_HOME").or_else(|| set("LOCALAPPDATA").map(|base| base.join("victory")))
}

/// The log this run writes (`VICTORY_LOG_FILE`, set by victory.exe's start), if any.
pub fn current_log() -> Option<PathBuf> {
    std::env::var_os("VICTORY_LOG_FILE").filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The title folders in `data`: `<data>\<title id>`, the id as eight hex digits.
pub fn titles_in(data: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(data) else { return Vec::new() };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.len() == 8 && name.bytes().all(|b| b.is_ascii_hexdigit()) && e.path().is_dir()
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// The newest file in `dir` whose name `wanted` takes.
fn newest(dir: &Path, wanted: impl Fn(&str) -> bool) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()) && wanted(&e.file_name().to_string_lossy()))
        .filter_map(|e| Some((e.metadata().and_then(|m| m.modified()).ok()?, e.path())))
        .max()
        .map(|(_, path)| path)
}

/// What goes into the zip: `(name in the zip, file)`. `current`: this run's log.
pub fn pick(home: &Path, titles: &[PathBuf], current: Option<&Path>) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    // Only `.log` files, whatever `VICTORY_LOG_FILE` names: never a dump, cache or save.
    let play = current
        .filter(|p| p.is_file() && name_of(p).ends_with(".log"))
        .map(Path::to_path_buf)
        .or_else(|| newest(&home.join("logs"), |n| n.starts_with("victory-") && n.ends_with(".log")));
    if let Some(play) = play {
        out.push((name_of(&play), play));
    }
    for title in titles {
        let id = name_of(title);
        let crashes = title.join("crashes.log");
        if crashes.is_file() {
            out.push((format!("{id}/crashes.log"), crashes));
        }
        if let Some(crash) = newest(&title.join("temp"), |n| n.ends_with(".crash.log")) {
            out.push((format!("{id}/temp/{}", name_of(&crash)), crash));
        }
    }
    out
}

fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// The zip's file name at the local time `(year, month, day, hour, minute, second)`.
fn zip_name((y, mo, d, h, mi, s): (u16, u16, u16, u16, u16, u16)) -> String {
    format!("victory-logs-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}.zip")
}

/// What [`hide_profile`] writes for the user's folder in a path, and for the name in `Users\<name>`.
const PROFILE: &[u8] = b"%USERPROFILE%";
const NAME: &[u8] = b"%USERNAME%";

/// `text` with the user's folder `profile` (`C:\Users\<name>`, as `\`, `/` or `\\`, any case)
/// written as `%USERPROFILE%`, and `Users\<name>` without the drive as `Users\%USERNAME%`:
/// the user folder stays out of the paths in a report posted in public (not 8.3 short paths,
/// not the name elsewhere in the text). Only a whole name is taken
/// (`<name>2` is another user's). `None`: nothing to hide.
fn hide_profile(text: &[u8], profile: &str) -> Option<Vec<u8>> {
    let profile = profile.trim_end_matches(['\\', '/']);
    let name = profile.rsplit(['\\', '/']).next().filter(|n| !n.is_empty() && *n != profile)?;
    let mut finds: Vec<(Vec<u8>, &[u8], usize)> = Vec::new();
    for sep in ["\\", "/", "\\\\"] {
        let full = profile.replace(['\\', '/'], sep);
        // (Kept: the `Users\` before the name; the name alone is replaced.)
        let users = format!("Users{sep}{name}");
        finds.push((full.into_bytes(), PROFILE, 0));
        finds.push((users.into_bytes(), NAME, 5 + sep.len()));
    }
    let firsts: Vec<u8> = finds.iter().map(|(f, ..)| f[0].to_ascii_lowercase()).collect();
    let part_of_name = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    let (mut out, mut from, mut at, mut any) = (Vec::new(), 0, 0, false);
    while at < text.len() {
        let first = text[at].to_ascii_lowercase();
        let hit = firsts.contains(&first).then(|| {
            finds.iter().find(|(find, ..)| {
                text.get(at..at + find.len()).is_some_and(|s| s.eq_ignore_ascii_case(find))
                    && !text.get(at + find.len()).is_some_and(|&b| part_of_name(b))
            })
        });
        match hit.flatten() {
            Some((find, with, keep)) => {
                out.extend_from_slice(&text[from..at + keep]);
                out.extend_from_slice(with);
                at += find.len();
                from = at;
                any = true;
            }
            None => at += 1,
        }
    }
    any.then(|| {
        out.extend_from_slice(&text[from..]);
        out
    })
}

/// Decodes UTF-16 bytes (`word` selects LE vs BE) into UTF-8, replacing unpaired
/// surrogates and any odd trailing byte with `U+FFFD`.
fn decode_utf16_bytes(bytes: &[u8], word: fn([u8; 2]) -> u16) -> Vec<u8> {
    let words = bytes.chunks_exact(2).map(|c| word([c[0], c[1]]));
    let mut text: String = char::decode_utf16(words)
        .map(|c| c.unwrap_or('\u{FFFD}'))
        .collect();
    if !bytes.len().is_multiple_of(2) {
        text.push('\u{FFFD}');
    }
    text.into_bytes()
}

/// Normalizes BOM-prefixed logs (PowerShell UTF-16 LE/BE redirects or UTF-8 BOM)
/// into UTF-8 bytes before line slicing and [`hide_profile`] redaction, while
/// leaving BOM-less UTF-8 logs byte-for-byte untouched.
fn decode_log_bytes(bytes: Vec<u8>) -> Vec<u8> {
    match bytes.as_slice() {
        [0xFF, 0xFE, rest @ ..] => decode_utf16_bytes(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => decode_utf16_bytes(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => rest.to_vec(),
        _ => bytes,
    }
}

/// Writes `files` (from [`pick`]) into a new zip in `reports`, named `name`, the user's
/// folder `profile` hidden in the copies ([`hide_profile`]; the files on disk stay as they
/// are). A file over `most` bytes goes in as its last `tail` bytes, from the next line on,
/// and `README.txt` says so. The zip and the names of the logs in it.
fn write(files: &[(String, PathBuf)], reports: &Path, name: &str, when: (u16, u16), profile: Option<&str>, most: u64, tail: u64) -> io::Result<(PathBuf, Vec<String>)> {
    if files.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no logs found"));
    }
    let (mut entries, mut notes, mut hidden) = (Vec::new(), String::new(), false);
    for (inside, path) in files {
        let size = std::fs::metadata(path)?.len();
        let mut data = if size > most {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = std::fs::File::open(path)?;
            let mut head = [0u8; 3];
            let head_n = file.read(&mut head)?;
            let utf16_word: Option<fn([u8; 2]) -> u16> = match &head[..head_n] {
                [0xFF, 0xFE, ..] => Some(u16::from_le_bytes),
                [0xFE, 0xFF, ..] => Some(u16::from_be_bytes),
                _ => None,
            };
            let mut start = size.saturating_sub(tail);
            if utf16_word.is_some() {
                start = start.max(2);
                if !(start - 2).is_multiple_of(2) {
                    start = (start + 1).min(size);
                }
            }
            file.seek(SeekFrom::Start(start))?;
            let mut cut = Vec::new();
            file.take(size.saturating_sub(start)).read_to_end(&mut cut)?;
            if let Some(word) = utf16_word {
                cut = decode_utf16_bytes(&cut, word);
            }
            // Start on a whole line.
            let from = cut.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
            cut.drain(..from);
            notes.push_str(&format!("{inside}: {} MB, over the {} MB a report zip takes whole; only its last {} MB is here, from a whole line when it has one\r\n", size >> 20, most >> 20, tail >> 20));
            cut
        } else {
            decode_log_bytes(std::fs::read(path)?)
        };
        if let Some(less) = profile.and_then(|p| hide_profile(&data, p)) {
            data = less;
            hidden = true;
        }
        entries.push((inside.clone(), data));
    }
    if hidden {
        notes.push_str("The user folder in paths is written as %USERPROFILE% (and Users\\<name> as Users\\%USERNAME%) in these copies; the logs on the PC are unchanged. Short 8.3 paths (NAME~1) and the user name outside a path are not replaced: look through the logs before you post them.\r\n");
    }
    if !notes.is_empty() {
        entries.push(("README.txt".to_owned(), notes.into_bytes()));
    }
    let written: Vec<String> = entries.iter().map(|(n, _)| n.clone()).filter(|n| n != "README.txt").collect();
    let bytes = zip::write_packed(&entries, when, LEVEL)?;
    std::fs::create_dir_all(reports)?;
    let to = reports.join(name);
    // Written whole under another name first: a zip is never seen half written.
    let part = reports.join(format!("{name}.part"));
    std::fs::write(&part, bytes)?;
    std::fs::rename(&part, &to).inspect_err(|_| drop(std::fs::remove_file(&part)))?;
    Ok((to, written))
}

/// Zips the logs for a report into `<home>\reports` (see the module's notes). The zip and
/// what is in it, by name.
pub fn make(home: &Path, titles: &[PathBuf], current: Option<&Path>) -> io::Result<(PathBuf, Vec<String>)> {
    make_capped(home, titles, current, MOST, TAIL)
}

/// [`make`] with the cap `most` and the tail `tail` of a log over it.
pub fn make_capped(home: &Path, titles: &[PathBuf], current: Option<&Path>, most: u64, tail: u64) -> io::Result<(PathBuf, Vec<String>)> {
    let files = pick(home, titles, current);
    let t = crate::save_share::now();
    let name = zip_name((t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond));
    let profile = std::env::var("USERPROFILE").ok();
    write(&files, &home.join("reports"), &name, crate::save_share::dos_now(), profile.as_deref(), most, tail)
}

/// Opens File Explorer on the folder of `zip`, with it picked.
pub fn show(zip: &Path) {
    use std::os::windows::process::CommandExt;
    // Explorer reads `/select,` and the path as one argument, quoted as a whole path.
    if let Err(e) = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", zip.display())).spawn() {
        tracing::warn!(error = %e, zip = %zip.display(), "logs zip: File Explorer did not open");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("victory-log-zip-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(path: &Path, text: &[u8], age_s: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_s);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
    }

    #[test]
    fn a_log_comes_back_whole_from_the_zip_and_packs_small() {
        let dir = folder("round");
        let log: Vec<u8> = (0..20_000).flat_map(|i| format!("2026-12-02T10:00:{:02} INFO victory_gpu::host: frame {i} took 33 ms\n", i % 60).into_bytes()).collect();
        put(&dir.join("logs/victory-play-1.log"), &log, 0);
        let (zip, names) = make(&dir, &[], None).unwrap();
        assert_eq!(names, ["victory-play-1.log"]);
        let bytes = std::fs::read(&zip).unwrap();
        assert!(bytes.len() * 10 < log.len(), "{} of {}", bytes.len(), log.len());
        let back = zip::read(&bytes).unwrap();
        assert_eq!(back, vec![("victory-play-1.log".to_owned(), log)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_newest_play_and_crash_logs_are_picked_and_nothing_else() {
        let dir = folder("newest");
        let title = dir.join("data").join("0123ABCD");
        put(&dir.join("logs/victory-nvidia-old.log"), b"old", 100);
        put(&dir.join("logs/victory-play-new.log"), b"new", 10);
        put(&dir.join("logs/other-newest.log"), b"not a play log", 0);
        put(&title.join("crashes.log"), b"crashes", 50);
        put(&title.join("temp/victory-a.crash.log"), b"older crash", 60);
        put(&title.join("temp/victory-b.crash.log"), b"newer crash", 20);
        put(&title.join("temp/scratch.bin"), b"title's file", 0);
        put(&title.join("saves/slot"), b"a save", 0);
        std::fs::create_dir_all(dir.join("data/not-a-title")).unwrap();
        let titles = titles_in(&dir.join("data"));
        assert_eq!(titles, std::slice::from_ref(&title));
        let names: Vec<String> = pick(&dir, &titles, None).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["victory-play-new.log", "0123ABCD/crashes.log", "0123ABCD/temp/victory-b.crash.log"]);
        // This run's own log wins over a newer one in the folder.
        let current = dir.join("logs/victory-nvidia-old.log");
        assert_eq!(pick(&dir, &titles, Some(&current))[0].0, "victory-nvidia-old.log");
        // A named file that is not a log is never taken, and the zip holds logs alone.
        let not_a_log = title.join("saves/slot");
        assert_eq!(pick(&dir, &titles, Some(&not_a_log))[0].0, "victory-play-new.log");
        let (zip, _) = make(&dir, &titles, Some(&not_a_log)).unwrap();
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        assert_eq!(back.len(), 3);
        assert!(back.iter().all(|(n, _)| n.ends_with(".log") || n == "README.txt"), "{back:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_over_the_cap_comes_as_its_tail_and_no_logs_is_an_error() {
        let dir = folder("cap");
        assert_eq!(make(&dir, &[], None).unwrap_err().kind(), io::ErrorKind::NotFound);
        let log: Vec<u8> = (0..400).flat_map(|i| format!("line {i:04}\n").into_bytes()).collect();
        let big = dir.join("logs/victory-play-big.log");
        put(&big, &log, 0);
        let files = pick(&dir, &[], None);
        let (zip, names) = write(&files, &dir.join("reports"), "t.zip", (0, 0), None, 1000, 100).unwrap();
        assert_eq!(names, ["victory-play-big.log"]);
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        assert_eq!(back.len(), 2);
        let (name, data) = &back[0];
        assert_eq!(name, "victory-play-big.log");
        // The end of the log, from a whole line, at most the tail.
        assert!(log.ends_with(data) && data.len() <= 100 && data.starts_with(b"line "), "{}", String::from_utf8_lossy(data));
        assert!(data.ends_with(b"line 0399\n"));
        assert_eq!(back[1].0, "README.txt");
        assert!(String::from_utf8_lossy(&back[1].1).starts_with("victory-play-big.log: "));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_in_game_cap_is_lower_than_the_commands() {
        const { assert!(MOST_IN_GAME < MOST && MOST_IN_GAME >= TAIL) };
        let dir = folder("ingame");
        let log: Vec<u8> = (0..400).flat_map(|i| format!("line {i:04}\n").into_bytes()).collect();
        put(&dir.join("logs/victory-play-1.log"), &log, 0);
        let (zip, _) = make_capped(&dir, &[], None, 1000, 100).unwrap();
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        assert!(back[0].1.len() <= 100 && back[1].0 == "README.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_user_folder_and_name_are_hidden_in_the_copies_only() {
        let profile = r"C:\Users\Sam";
        let hidden = |text: &str| hide_profile(text.as_bytes(), profile).map(|v| String::from_utf8(v).unwrap());
        assert_eq!(hidden(r"log C:\Users\Sam\AppData\Local\victory\logs x").as_deref(), Some(r"log %USERPROFILE%\AppData\Local\victory\logs x"));
        assert_eq!(hidden("at c:/users/SAM/game and C:\\\\Users\\\\Sam\\\\x").as_deref(), Some("at %USERPROFILE%/game and %USERPROFILE%\\\\x"));
        assert_eq!(hidden(r"\\?\D:\Users\Sam\x /mnt/c/Users/Sam").as_deref(), Some(r"\\?\D:\Users\%USERNAME%\x /mnt/c/Users/%USERNAME%"));
        // Another user whose name starts the same, and text with no folder in it, are left.
        assert_eq!(hidden(r"C:\Users\Sammy\x Sam said"), None);
        assert_eq!(hide_profile(b"anything", "C:"), None);

        // Every log in the zip, play and crash logs alike; the files on disk stay as they were.
        let dir = folder("profile");
        let title = dir.join("data").join("0123ABCD");
        let text = format!("start {profile}\\victory\\victory.exe\n");
        let logs = [dir.join("logs/victory-play-1.log"), title.join("crashes.log"), title.join("temp/victory-1.crash.log")];
        for log in &logs {
            put(log, text.as_bytes(), 0);
        }
        let files = pick(&dir, std::slice::from_ref(&title), None);
        assert_eq!(files.len(), 3);
        let (zip, _) = write(&files, &dir.join("reports"), "t.zip", (0, 0), Some(profile), MOST, TAIL).unwrap();
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        assert_eq!(back.len(), 4);
        for (name, data) in &back[..3] {
            assert_eq!(data, b"start %USERPROFILE%\\victory\\victory.exe\n", "{name}");
        }
        assert_eq!(back[3].0, "README.txt");
        assert!(String::from_utf8_lossy(&back[3].1).contains("%USERPROFILE%"));
        for log in &logs {
            assert_eq!(std::fs::read_to_string(log).unwrap(), text);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_zips_name_has_no_word_the_spam_check_takes_for_a_tool() {
        let toolish = ["fix", "patch", "diag", "check", "tool", "helper", "unlock", "crack", "loader", "setup", "install", "launcher", "repair", "cleaner"];
        let name = zip_name((2026, 12, 2, 23, 59, 58));
        assert_eq!(name, "victory-logs-20261202-235958.zip");
        for word in toolish {
            assert!(!name.to_ascii_lowercase().contains(word), "{name} has {word}");
        }
    }

    #[test]
    fn utf16_and_bom_logs_are_decoded_and_profile_redacted() {
        assert_eq!(
            decode_log_bytes(vec![0xFF, 0xFE, b'o', 0, b'k', 0, b'!']),
            "ok\u{FFFD}".as_bytes()
        );
        assert_eq!(
            decode_log_bytes(vec![0xFF, 0xFE, 0x00, 0xD8, b'a', 0]),
            "\u{FFFD}a".as_bytes()
        );
        assert_eq!(
            decode_log_bytes(b"\xEF\xBB\xBFkey = 1".to_vec()),
            b"key = 1"
        );

        let dir = folder("utf16");
        let profile = r"C:\Users\Sam";
        let plain = format!("INFO start {profile}\\victory\\victory.exe\r\nINFO crash at Users\\Sam\\saves\r\n");
        let utf16_le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(plain.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let utf16_be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain(plain.encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        let title = dir.join("data").join("0123ABCD");
        put(&dir.join("logs/victory-play-1.log"), &utf16_le, 0);
        put(&title.join("crashes.log"), &utf16_be, 0);
        let files = pick(&dir, std::slice::from_ref(&title), None);
        let (zip, _) = write(&files, &dir.join("reports"), "t.zip", (0, 0), Some(profile), MOST, TAIL).unwrap();
        let back = zip::read(&std::fs::read(zip).unwrap()).unwrap();
        let expected = b"INFO start %USERPROFILE%\\victory\\victory.exe\r\nINFO crash at Users\\%USERNAME%\\saves\r\n";
        assert_eq!(back[0].1, expected);
        assert_eq!(back[1].1, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

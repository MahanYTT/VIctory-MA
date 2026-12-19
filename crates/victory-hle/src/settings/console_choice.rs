//! The console selected for the next launch, beside the title's settings.
//! Restores the existing menu_style.ini console key (151bcaf49 / 9a83868f8)
//! without changing the model or memory layout of a running title.

use crate::console::Console;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static COMMAND_LINE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
enum Encoding { Utf8, Utf8Bom, Le, Be }

fn decode(bytes: &[u8]) -> io::Result<(String, Encoding)> {
    let bad = |_| io::Error::new(io::ErrorKind::InvalidData, "invalid menu_style.ini encoding");
    if let Some(raw) = bytes.strip_prefix(&[0xFF, 0xFE]).or_else(|| bytes.strip_prefix(&[0xFE, 0xFF])) {
        if !raw.len().is_multiple_of(2) {
            return Err(bad(()));
        }
        let little = bytes[0] == 0xFF;
        let units: Vec<_> = raw.chunks_exact(2).map(|p| {
            if little { u16::from_le_bytes([p[0], p[1]]) } else { u16::from_be_bytes([p[0], p[1]]) }
        }).collect();
        return String::from_utf16(&units).map(|s| (s, if little { Encoding::Le } else { Encoding::Be })).map_err(|_| bad(()));
    }
    let raw = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]);
    let format = if raw.is_some() { Encoding::Utf8Bom } else { Encoding::Utf8 };
    let text = std::str::from_utf8(raw.unwrap_or(bytes)).map_err(|_| bad(()))?;
    if text.contains('\0') {
        return Err(bad(()));
    }
    Ok((text.to_owned(), format))
}

fn encode(text: &str, format: Encoding) -> Vec<u8> {
    match format {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Utf8Bom => [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
        Encoding::Le => [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect(),
        Encoding::Be => [0xFE, 0xFF].into_iter().chain(text.encode_utf16().flat_map(u16::to_be_bytes)).collect(),
    }
}

fn value_span(line: &str) -> Option<std::ops::Range<usize>> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (key, rhs) = line.split_once('=')?;
    if !key.trim().eq_ignore_ascii_case("console") {
        return None;
    }
    let raw = rhs.split([';', '#']).next().unwrap_or("");
    let leading = raw.len() - raw.trim_start().len();
    let start = key.len() + 1 + leading;
    Some(start..start + raw.trim().len())
}

fn choice_in(text: &str) -> Option<Console> {
    let value = text.lines().rev().find_map(|line| value_span(line).map(|r| &line[r]))?;
    if value.eq_ignore_ascii_case("series-s") {
        Some(Console::SeriesS)
    } else if value.eq_ignore_ascii_case("series-x") || value.eq_ignore_ascii_case("ps5-pro") {
        Some(Console::SeriesX)
    } else {
        None
    }
}

fn read_menu(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Read the saved next-launch choice without touching the file.
pub fn choice(settings: &Path) -> Option<Console> {
    let raw = read_menu(&settings.with_file_name("menu_style.ini")).ok()??;
    choice_in(&decode(&raw).ok()?.0)
}

/// Retain explicit CLI precedence, then the saved choice, then Series X.
pub fn resolve(settings: &Path, explicit: Option<Console>) -> Console {
    COMMAND_LINE.store(explicit.is_some(), Ordering::Relaxed);
    explicit.or_else(|| choice(settings)).unwrap_or_default()
}

/// The current launch has an explicit CLI override. Saving a different
/// choice still only affects a later launch that doesn't pass an override.
pub fn command_line_override() -> bool {
    COMMAND_LINE.load(Ordering::Relaxed)
}

fn replace_console(text: &str, value: &str) -> String {
    let mut at = 0;
    let mut found = None;
    for line in text.split_inclusive('\n') {
        if let Some(r) = value_span(line) {
            found = Some(at + r.start..at + r.end);
        }
        at += line.len();
    }
    if let Some(r) = found {
        return [&text[..r.start], value, &text[r.end..]].concat();
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let separator = if text.is_empty() || text.ends_with('\n') { "" } else { eol };
    [text, separator, "console = ", value, eol].concat()
}

/// Save one preference while retaining encoding, newline and unrelated
/// launcher/menu data. Prepare a private sibling, then recheck before rename.
pub fn save(settings: &Path, console: Console) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = settings.with_file_name("menu_style.ini");
    let previous = read_menu(&path)?;
    let (text, format) = decode(previous.as_deref().unwrap_or_default())?;
    let value = match console {
        Console::SeriesX => "series-x",
        Console::SeriesS => "series-s",
    };
    let next = encode(&replace_console(&text, value), format);
    if previous.as_deref() == Some(next.as_slice()) {
        return Ok(());
    }
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let new = path.with_extension(format!("ini.{}.{id}.new", std::process::id()));
    let mut file = std::fs::File::create_new(&new)?;
    let result = (|| {
        file.write_all(&next)?;
        file.sync_all()?;
        drop(file);
        if read_menu(&path)? != previous {
            return Err(io::Error::other("menu_style.ini changed while saving"));
        }
        std::fs::rename(&new, &path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(new);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("victory-hle-{name}-{}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("menu_style.ini"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn restart_console_preference_does_not_override_explicit_cli() {
        let scratch = Scratch::new("console-choice");
        let settings = scratch.0.join("settings.ini");
        assert_eq!(resolve(&settings, None), Console::SeriesX);
        assert!(!command_line_override());
        save(&settings, Console::SeriesS).unwrap();
        assert_eq!(choice(&settings), Some(Console::SeriesS));
        assert_eq!(resolve(&settings, Some(Console::SeriesX)), Console::SeriesX);
        assert!(command_line_override());
        assert_eq!(resolve(&settings, None), Console::SeriesS);
        assert!(!command_line_override());
        assert!(!settings.exists());
    }

    #[test]
    fn console_save_preserves_the_original_encoding_and_unrelated_text() {
        let scratch = Scratch::new("console-ini");
        let settings = scratch.0.join("settings.ini");
        let p = settings.with_file_name("menu_style.ini");
        let original = "; r\u{e9}glages\r\nconsole = series-x\r\nadvisor = 0\r\n  Console = Series-X  ; next\r\ntext = large\r\n";
        let expected = original.replace("Series-X", "series-s");
        for format in [Encoding::Utf8, Encoding::Utf8Bom, Encoding::Le, Encoding::Be] {
            std::fs::write(&p, encode(original, format)).unwrap();
            assert_eq!(choice(&settings), Some(Console::SeriesX));
            save(&settings, Console::SeriesS).unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), encode(&expected, format));
        }
        let invalid = [0xFF, 0xFE, 0x00];
        std::fs::write(&p, invalid).unwrap();
        assert!(save(&settings, Console::SeriesX).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), invalid);
    }
}

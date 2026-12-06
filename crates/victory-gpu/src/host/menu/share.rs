//! Portable F1 settings and bindings, with a bounded input release after the picker.

use std::collections::BTreeMap;
use std::ffi::{OsString, c_void};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HWND;

const MAX_SIZE: u64 = 128 * 1024;
const QUIET: Duration = Duration::from_millis(300);
const LIMIT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Profile {
    pub(super) settings: BTreeMap<usize, String>,
    pub(super) bindings: BTreeMap<&'static str, String>,
}

fn portable(item: &super::Item) -> bool {
    !matches!(item.var, super::ADAPTER | super::NV_HEAP | super::BINDS | super::PERF_PRESET)
}

fn binding_names() -> impl Iterator<Item = &'static str> {
    super::binds::ROWS.into_iter().map(|(name, _)| name)
        .chain(crate::input::FLIGHT_BINDINGS)
        .chain(crate::input::DRAG_BINDINGS)
}

fn valid_binding(name: &str, value: &str) -> bool {
    if name == super::binds::SENSITIVITY {
        return value.parse::<f32>().is_ok_and(|value| value.is_finite() && value > 0.0);
    }
    value.is_empty() || value.eq_ignore_ascii_case("unbound") || value.eq_ignore_ascii_case("none")
        || value.split(',').all(|key| crate::input::binding_key(key).is_some())
}

fn invalid(line: usize) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("invalid settings profile line {}", line + 1))
}

fn parse(text: &str) -> io::Result<Profile> {
    let mut profile = Profile::default();
    let mut section = "";
    for (number, raw) in text.lines().enumerate() {
        let line = raw.split(['#', ';']).next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line;
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(|| invalid(number))?;
        let (key, value) = (key.trim(), value.trim());
        // Later occurrences of the same (case-insensitive) key win once.
        if section.eq_ignore_ascii_case("[Settings]") {
            if let Some((index, _)) = super::ITEMS.iter().enumerate().find(|(_, item)| {
                portable(item) && item.var.eq_ignore_ascii_case(key)
            }) {
                profile.settings.insert(index, value.to_owned());
            }
        } else if section.eq_ignore_ascii_case("[Bindings]") {
            if let Some(name) = binding_names().find(|name| name.eq_ignore_ascii_case(key)) {
                profile.bindings.insert(name, value.to_owned());
            }
        } else {
            return Err(invalid(number));
        }
    }
    if profile.settings.is_empty() && profile.bindings.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no recognised settings or bindings"));
    }
    if profile.settings.iter().any(|(&index, value)| super::index_of(&super::ITEMS[index], value).is_none())
        || profile.bindings.iter().any(|(&name, value)| !valid_binding(name, value))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid setting or binding value"));
    }
    Ok(profile)
}

pub(super) fn read(path: &Path) -> io::Result<Profile> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(MAX_SIZE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SIZE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "settings profile exceeds 128 KiB"));
    }
    parse(&super::decode_text_bytes(&bytes))
}

pub(super) fn write(path: &Path, values: &[String], bindings: Option<&super::binds::Binds>) -> io::Result<()> {
    let mut text = String::from("[Settings]\r\n");
    for (item, value) in super::ITEMS.iter().zip(values) {
        if portable(item) && super::index_of(item, value).is_some() {
            text.push_str(&format!("{}={value}\r\n", item.var));
        }
    }
    if let Some(bindings) = bindings {
        text.push_str("\r\n[Bindings]\r\n");
        for name in binding_names() {
            if let Some(value) = bindings.saved_value(name).filter(|value| valid_binding(name, value)) {
                text.push_str(&format!("{name}={value}\r\n"));
            }
        }
    }
    store(path, &text)
}

pub(super) fn store(path: &Path, text: &str) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("victory-{}-{id}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
    let written = file.write_all(text.as_bytes()).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

#[repr(C)]
struct OpenFileName {
    size: u32,
    owner: HWND,
    instance: *mut c_void,
    filter: *const u16,
    custom_filter: *mut u16,
    max_custom_filter: u32,
    filter_index: u32,
    file: *mut u16,
    max_file: u32,
    file_title: *mut u16,
    max_file_title: u32,
    initial_dir: *const u16,
    title: *const u16,
    flags: u32,
    file_offset: u16,
    file_extension: u16,
    default_extension: *const u16,
    custom_data: isize,
    hook: Option<unsafe extern "system" fn(HWND, u32, usize, isize) -> usize>,
    template: *const u16,
    reserved: *mut c_void,
    reserved_word: u32,
    extra_flags: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<OpenFileName>() == 152);

#[link(name = "comdlg32")]
unsafe extern "system" {
    fn GetOpenFileNameW(options: *mut OpenFileName) -> i32;
    fn GetSaveFileNameW(options: *mut OpenFileName) -> i32;
    fn CommDlgExtendedError() -> u32;
}

pub(super) fn choose(export: bool) -> io::Result<Option<PathBuf>> {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    const OFN_NOCHANGEDIR: u32 = 0x8;
    const OFN_PATHMUSTEXIST: u32 = 0x800;
    const OFN_FILEMUSTEXIST: u32 = 0x1000;
    const OFN_OVERWRITEPROMPT: u32 = 0x2;
    const OFN_EXPLORER: u32 = 0x80000;
    let mut file = vec![0u16; 32768];
    if export {
        for (out, unit) in file.iter_mut().zip("victory-settings.ini".encode_utf16()) {
            *out = unit;
        }
    }
    let filter: Vec<_> = "VIctory settings (*.ini)\0*.ini\0\0".encode_utf16().collect();
    let extension = [u16::from(b'i'), u16::from(b'n'), u16::from(b'i'), 0];
    // SAFETY: all fields allow zero initialization. The required pointers
    // are filled below and stay live for the complete synchronous dialog.
    let mut options: OpenFileName = unsafe { std::mem::zeroed() };
    options.size = size_of::<OpenFileName>() as u32;
    // SAFETY: a plain window query on the focused F1 menu.
    options.owner = unsafe { GetForegroundWindow() };
    options.filter = filter.as_ptr();
    options.filter_index = 1;
    options.file = file.as_mut_ptr();
    options.max_file = file.len() as u32;
    options.default_extension = extension.as_ptr();
    options.flags = OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST
        | if export { OFN_OVERWRITEPROMPT } else { OFN_FILEMUSTEXIST };
    // SAFETY: the initialized ABI structure refers to buffers that outlive the dialog.
    let ok = unsafe { if export { GetSaveFileNameW(&mut options) } else { GetOpenFileNameW(&mut options) } };
    let now = Instant::now();
    *RELEASE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Release { start: now, last_held: now });
    if ok != 0 {
        let end = file.iter().position(|&word| word == 0).unwrap_or(file.len());
        return Ok(Some(PathBuf::from(OsString::from_wide(&file[..end]))));
    }
    // SAFETY: the dialog just returned zero on this thread.
    let error = unsafe { CommDlgExtendedError() };
    if error == 0 {
        Ok(None)
    } else {
        Err(io::Error::other(format!("file dialog error {error:#x}")))
    }
}

struct Release {
    start: Instant,
    last_held: Instant,
}

impl Release {
    fn wait(&mut self, now: Instant, held: bool) -> bool {
        if held {
            self.last_held = now;
        }
        now.duration_since(self.start) < LIMIT && now.duration_since(self.last_held) < QUIET
    }
}

static RELEASE: Mutex<Option<Release>> = Mutex::new(None);

pub(super) fn releasing() -> bool {
    let mut release = RELEASE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(gate) = release.as_mut() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_F1, VK_LBUTTON, VK_RETURN};
        let held = [VK_ESCAPE, VK_F1, VK_LBUTTON, VK_RETURN].into_iter().any(|vk| {
            // SAFETY: plain key-state queries for keys that operate the picker.
            unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
        });
        if gate.wait(Instant::now(), held) {
            return true;
        }
        *release = None;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_duplicate_wins_and_unknown_or_machine_settings_are_not_imported() {
        let profile = parse("[Settings]\nVICTORY_HDR=bad\nvictory_hdr=1\nVICTORY_ADAPTER=bogus\n[Bindings]\nMoveUp=bad\nmoveup=W,Up\nflight_gear=G").unwrap();
        assert_eq!(profile.settings.len(), 1);
        assert_eq!(profile.bindings["MoveUp"], "W,Up");
        assert_eq!(profile.bindings["flight_gear"], "G");
        assert!(parse("[Bindings]\nMoveUp=unknown").is_err());
    }

    #[test]
    fn dialog_release_waits_for_quiet_but_is_bounded() {
        let start = Instant::now();
        let mut gate = Release { start, last_held: start };
        assert!(gate.wait(start + Duration::from_millis(100), true));
        assert!(gate.wait(start + Duration::from_millis(399), false));
        assert!(!gate.wait(start + Duration::from_millis(400), false));
        assert!(!gate.wait(start + LIMIT, true));
    }
}

//! The NVIDIA driver's shader heap setting for this program, written by
//! the program itself.
//!
//! NVIDIA's Windows driver keeps settings per application in profiles (its
//! driver settings database, by the program's file name) and applies a
//! process's profile to it. Setting [`SETTING`] is not in NVAPI's header;
//! with bit [`BIT`] the driver's heap for shaders is larger, and without it
//! the title under the layer is reported to crash on that driver. Until now
//! each user set it by hand with NVIDIA Profile Inspector (a profile, the
//! setting, the program added to it). Those steps are made here through
//! NVAPI's driver settings calls, before the host device is made:
//!
//! - The profile is the one the driver has for this program's path
//!   (`NvAPI_DRS_FindApplicationByName`): one a user made by hand is kept
//!   and used. With none, the program's file name is put into a profile of
//!   our own ([`PROFILE`]), made if it is not there, so a renamed program
//!   gets its own entry in the same profile.
//! - The bit is added to the value the profile has, and the database is
//!   saved only when the profile or the value changed: every start after
//!   the first reads and writes nothing more.
//! - The change is the user's driver configuration: it stays when the
//!   program is gone, and is undone by deleting the profile (Profile
//!   Inspector, or the driver's own settings program).
//!
//! - Writing the database needs administrator rights: NVAPI refuses
//!   `NvAPI_DRS_SetSetting` to a user without them with
//!   `NVAPI_INVALID_USER_PRIVILEGE` (-137, `nvapi_lite_common.h`), and the
//!   game is not started as administrator. So the steps are also the
//!   command `victory nvprofile` ([`command`]), whose exit code says whether
//!   it needs those rights; the Windows package's `configure.cmd` runs it
//!   as the user and, where it says so, again as administrator (one prompt
//!   of Windows'), before the game is ever started. At each start the game
//!   takes the same steps ([`apply`]): with the setting there they read and
//!   write nothing.
//!
//! Not known: whether a write takes effect in the process that made it
//! (the driver may have read the profile already), so the line of a write
//! says that the next start has it for certain. Nothing is done under Wine,
//! whose driver has no such database, nor where the driver is not NVIDIA's.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

/// NVAPI's driver settings functions, by their numbers for
/// `nvapi_QueryInterface` (`nvapi_interface.h`).
const CREATE_SESSION: u32 = 0x0694_D52E;
const DESTROY_SESSION: u32 = 0xDAD9_CFF8;
const LOAD_SETTINGS: u32 = 0x375D_BD6B;
const SAVE_SETTINGS: u32 = 0xFCBC_7E14;
const CREATE_PROFILE: u32 = 0xCC17_6068;
const DELETE_PROFILE: u32 = 0x1709_3206;
const FIND_PROFILE_BY_NAME: u32 = 0x7E4A_9A0B;
const CREATE_APPLICATION: u32 = 0x4347_A9DE;
const FIND_APPLICATION_BY_NAME: u32 = 0xEEE5_66B2;
const SET_SETTING: u32 = 0x577D_D202;
const GET_SETTING: u32 = 0x73BF_8338;

/// The setting and the bit of its value that is set.
const SETTING: u32 = 0x001A_BC0F;
const BIT: u32 = 0x4000_0000;
const HEAP_2048_BYTES: u32 = 0x8000_0000;

/// The profile a program with none is put into.
const PROFILE: &str = "victory";
const LEGACY_PROFILE: &str = "VIctory (shader heap)";
const DEFAULT_EXES: [&str; 2] = ["victory.exe", "dxhost64.exe"];

/// `NvAPI_Status` values with a meaning here.
const SETTING_NOT_FOUND: i32 = -160;
const PROFILE_NOT_FOUND: i32 = -163;
const EXECUTABLE_NOT_FOUND: i32 = -166;
const INVALID_USER_PRIVILEGE: i32 = -137;
const ACCESS_DENIED: i32 = -175;

const HEAP_UNAVAILABLE: u32 = 0;
const HEAP_DEFAULT_512: u32 = 512;

/// Shader heap observed at device startup (`0` = non-NVIDIA / unavailable,
/// `512` = NVIDIA driver default, `1024`/`2048` = configured MiB).
static STARTUP_HEAP: AtomicU32 = AtomicU32::new(HEAP_UNAVAILABLE);

fn is_privilege_error(status: i32) -> bool {
    matches!(status, INVALID_USER_PRIVILEGE | ACCESS_DENIED)
}

/// Keeps any already-enlarged heap (`>= 1024 MiB`, e.g. `1024` or `2048 MiB`)
/// intact without modifying it; upgrades unset/default values to `2048 MiB`.
const fn ensure_heap_dword(before: u32) -> u32 {
    if before >= BIT { before } else { HEAP_2048_BYTES }
}

fn target_dword_for_mb(target_mb: u32) -> Result<Option<u32>, Refused> {
    match target_mb {
        512 => Ok(None),
        1024 => Ok(Some(BIT)),
        2048 => Ok(Some(HEAP_2048_BYTES)),
        _ => Err(format!("unsupported shader heap size {target_mb} MiB (expected 512, 1024, or 2048)").into()),
    }
}

/// `NvAPI_UnicodeString`.
type Text = [u16; 2048];

/// `NVDRS_PROFILE_V1`.
#[repr(C)]
struct Profile {
    version: u32,
    name: Text,
    gpu_support: u32,
    is_predefined: u32,
    applications: u32,
    settings: u32,
}

/// `NVDRS_APPLICATION_V1`.
#[repr(C)]
struct Application {
    version: u32,
    is_predefined: u32,
    name: Text,
    friendly_name: Text,
    launcher: Text,
}

/// A value of `NVDRS_SETTING_V1`: a union whose largest member is the
/// binary one (a length and 4096 bytes), packed to 4; a DWORD is its first
/// four bytes.
#[repr(C)]
struct Value {
    dword: u32,
    rest: [u8; 4096],
}

/// `NVDRS_SETTING_V1` (packed to 4, which these fields are without it).
#[repr(C)]
struct Setting {
    version: u32,
    name: Text,
    id: u32,
    /// `NVDRS_SETTING_TYPE`: 0 is a DWORD.
    kind: u32,
    location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined: Value,
    current: Value,
}

const _: () = assert!(
    size_of::<Profile>() == 4116 && size_of::<Application>() == 12296 && size_of::<Setting>() == 12320
);

type Handle = *mut c_void;

/// The functions, each with its signature from NVAPI's header.
struct Api {
    create_session: unsafe extern "C" fn(*mut Handle) -> i32,
    destroy_session: unsafe extern "C" fn(Handle) -> i32,
    load_settings: unsafe extern "C" fn(Handle) -> i32,
    save_settings: unsafe extern "C" fn(Handle) -> i32,
    create_profile: unsafe extern "C" fn(Handle, *mut Profile, *mut Handle) -> i32,
    delete_profile: unsafe extern "C" fn(Handle, Handle) -> i32,
    find_profile_by_name: unsafe extern "C" fn(Handle, *mut u16, *mut Handle) -> i32,
    create_application: unsafe extern "C" fn(Handle, Handle, *mut Application) -> i32,
    find_application_by_name: unsafe extern "C" fn(Handle, *mut u16, *mut Handle, *mut Application) -> i32,
    set_setting: unsafe extern "C" fn(Handle, Handle, *mut Setting) -> i32,
    get_setting: unsafe extern "C" fn(Handle, Handle, u32, *mut Setting) -> i32,
}

/// A session of the settings database, ended when dropped.
struct Session<'a> {
    api: &'a Api,
    handle: Handle,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // SAFETY: the session this made.
        unsafe { (self.api.destroy_session)(self.handle) };
    }
}

/// What [`write`] found or did.
pub struct Done {
    /// The program was in no profile and was put into [`PROFILE`].
    pub added: bool,
    /// The setting's value in the profile before, and now.
    pub before: u32,
    pub now: u32,
}

/// Why [`write`] did not finish: the step, and NVAPI's status where a call
/// refused (0 otherwise).
#[derive(Debug)]
struct Refused {
    why: String,
    status: i32,
}

impl From<String> for Refused {
    fn from(why: String) -> Self {
        Self { why, status: 0 }
    }
}

impl From<&str> for Refused {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

/// `text` as NVAPI takes a string; `None` if it does not fit.
fn text(text: &str) -> Option<Box<Text>> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut out: Box<Text> = Box::new([0; 2048]);
    // One unit at least stays the terminator.
    out.get_mut(..units.len()).filter(|_| units.len() < 2048)?.copy_from_slice(&units);
    Some(out)
}

/// A structure of NVAPI's, zeroed.
fn zeroed<T>() -> Box<T> {
    // SAFETY: called for the structures above, plain integers throughout.
    Box::new(unsafe { std::mem::zeroed() })
}

/// The functions; `Err` where NVAPI or its driver is not there.
fn load() -> Result<Api, String> {
    let query = crate::reflex::interface()?;
    let find = |id: u32, name: &str| {
        // SAFETY: NVAPI's one export, which takes a function's number and
        // returns the function or null.
        let f = unsafe { query(id) };
        if f.is_null() { Err(format!("NVAPI has no {name}")) } else { Ok(f) }
    };
    // SAFETY: each is NVAPI's function of that number, with its signature
    // from NVAPI's header.
    let api = unsafe {
        Api {
            create_session: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut Handle) -> i32>(find(
                CREATE_SESSION,
                "NvAPI_DRS_CreateSession",
            )?),
            destroy_session: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Handle) -> i32>(find(
                DESTROY_SESSION,
                "NvAPI_DRS_DestroySession",
            )?),
            load_settings: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Handle) -> i32>(find(
                LOAD_SETTINGS,
                "NvAPI_DRS_LoadSettings",
            )?),
            save_settings: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Handle) -> i32>(find(
                SAVE_SETTINGS,
                "NvAPI_DRS_SaveSettings",
            )?),
            create_profile: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(Handle, *mut Profile, *mut Handle) -> i32,
            >(find(CREATE_PROFILE, "NvAPI_DRS_CreateProfile")?),
            delete_profile: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Handle, Handle) -> i32>(find(
                DELETE_PROFILE,
                "NvAPI_DRS_DeleteProfile",
            )?),
            find_profile_by_name: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(Handle, *mut u16, *mut Handle) -> i32,
            >(find(FIND_PROFILE_BY_NAME, "NvAPI_DRS_FindProfileByName")?),
            create_application: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(Handle, Handle, *mut Application) -> i32,
            >(find(CREATE_APPLICATION, "NvAPI_DRS_CreateApplication")?),
            find_application_by_name: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(Handle, *mut u16, *mut Handle, *mut Application) -> i32,
            >(find(FIND_APPLICATION_BY_NAME, "NvAPI_DRS_FindApplicationByName")?),
            set_setting: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Handle, Handle, *mut Setting) -> i32>(
                find(SET_SETTING, "NvAPI_DRS_SetSetting")?,
            ),
            get_setting: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(Handle, Handle, u32, *mut Setting) -> i32,
            >(find(GET_SETTING, "NvAPI_DRS_GetSetting")?),
        }
    };
    Ok(api)
}

/// `Ok` for status 0, else the call and its status.
fn ok(status: i32, call: &str) -> Result<(), Refused> {
    if status == 0 { Ok(()) } else { Err(Refused { why: format!("{call}: status {status}"), status }) }
}

/// Has the bit in the setting of this program's profile (the module's
/// comment), through `api`.
fn write(api: &Api) -> Result<Done, Refused> {
    let path = std::env::current_exe().map_err(|e| format!("the program's path: {e}"))?;
    let file = path.file_name().and_then(|n| n.to_str()).ok_or("the program's file name is not text")?;
    let mut full = path.to_str().and_then(text).ok_or("the program's path does not fit an NVAPI string")?;
    let name = text(file).ok_or("the program's file name does not fit an NVAPI string")?;

    let mut handle: Handle = std::ptr::null_mut();
    // SAFETY: an out pointer for the session's handle.
    ok(unsafe { (api.create_session)(&mut handle) }, "NvAPI_DRS_CreateSession")?;
    let session = Session { api, handle };
    // SAFETY: the session.
    ok(unsafe { (api.load_settings)(session.handle) }, "NvAPI_DRS_LoadSettings")?;

    // The profile the driver has for this program, else ours with the
    // program put into it.
    let mut profile: Handle = std::ptr::null_mut();
    let mut application = zeroed::<Application>();
    application.version = crate::reflex::version::<Application>();
    // SAFETY: the session, a terminated string of NVAPI's length, and out
    // pointers for the profile and the application's record.
    let found =
        unsafe { (api.find_application_by_name)(session.handle, full.as_mut_ptr(), &mut profile, &mut *application) };
    let added = found == EXECUTABLE_NOT_FOUND;
    if added {
        let mut ours = text(PROFILE).expect("a short name");
        // SAFETY: the session, a terminated string and an out pointer.
        let status = unsafe { (api.find_profile_by_name)(session.handle, ours.as_mut_ptr(), &mut profile) };
        if status == PROFILE_NOT_FOUND {
            let mut made = zeroed::<Profile>();
            made.version = crate::reflex::version::<Profile>();
            made.name = *ours;
            // SAFETY: the session, the profile's description and an out pointer.
            ok(unsafe { (api.create_profile)(session.handle, &mut *made, &mut profile) }, "NvAPI_DRS_CreateProfile")?;
        } else {
            ok(status, "NvAPI_DRS_FindProfileByName")?;
        }
        let mut application = zeroed::<Application>();
        application.version = crate::reflex::version::<Application>();
        application.name = *name;
        // SAFETY: the session, the profile and the application's record.
        ok(
            unsafe { (api.create_application)(session.handle, profile, &mut *application) },
            "NvAPI_DRS_CreateApplication",
        )?;
    } else {
        ok(found, "NvAPI_DRS_FindApplicationByName")?;
    }

    let mut setting = zeroed::<Setting>();
    setting.version = crate::reflex::version::<Setting>();
    // SAFETY: the session, the profile and an out structure.
    let status = unsafe { (api.get_setting)(session.handle, profile, SETTING, &mut *setting) };
    let before = match status {
        0 if setting.kind == 0 => setting.current.dword,
        0 => return Err(format!("the setting is of type {}, not a DWORD", setting.kind).into()),
        SETTING_NOT_FOUND => 0,
        _ => return Err(Refused { why: format!("NvAPI_DRS_GetSetting: status {status}"), status }),
    };
    let now = ensure_heap_dword(before);
    if now != before {
        let mut setting = zeroed::<Setting>();
        setting.version = crate::reflex::version::<Setting>();
        setting.id = SETTING;
        setting.current.dword = now;
        // SAFETY: the session, the profile and the setting.
        ok(unsafe { (api.set_setting)(session.handle, profile, &mut *setting) }, "NvAPI_DRS_SetSetting")?;
    }
    if added || now != before {
        // SAFETY: the session.
        ok(unsafe { (api.save_settings)(session.handle) }, "NvAPI_DRS_SaveSettings")?;
    }
    Ok(Done { added, before, now })
}

/// What [`ensure`] found or did.
pub enum Outcome {
    /// No NVAPI driver settings here (Wine, another card's driver): why.
    NotHere(String),
    /// The setting was already `>= 1024 MiB` in the profile: its value.
    Set(u32),
    /// The setting was written.
    Written(Done),
    /// A step failed: why, and whether it was refused for want of
    /// administrator rights.
    Refused { why: String, needs_administrator: bool },
}

/// Has an enlarged shader heap in this program's profile, saying what was found or done.
pub fn ensure() -> Outcome {
    // GPU unit tests can create a real host. Keep the test executable out
    // of the driver's settings database (hodenbaer #1496, 15fe5a33).
    if cfg!(test) {
        return Outcome::NotHere("driver profile changes disabled in GPU tests".to_owned());
    }
    if crate::host::on_wine() {
        return Outcome::NotHere("under Wine, whose driver has no settings database".to_owned());
    }
    let api = match load() {
        Ok(api) => api,
        Err(why) => return Outcome::NotHere(why),
    };
    match write(&api) {
        Ok(Done { added: false, before, now }) if before == now => Outcome::Set(now),
        Ok(done) => Outcome::Written(done),
        Err(Refused { why, status }) => Outcome::Refused { why, needs_administrator: is_privilege_error(status) },
    }
}

/// Startup-observed NVIDIA shader heap (`None` when non-NVIDIA/Wine/test,
/// `Some(None)` for driver default `512 MiB`, `Some(Some(mb))` when `>= 1024 MiB`).
pub fn startup_heap_mb() -> Option<Option<u32>> {
    match STARTUP_HEAP.load(Ordering::Relaxed) {
        HEAP_UNAVAILABLE => None,
        HEAP_DEFAULT_512 => Some(None),
        mb => Some(Some(mb)),
    }
}

/// Reads the live NVIDIA driver profile shader heap for the current executable
/// without requiring administrator privileges. Returns `None` on non-NVIDIA
/// GPUs, under Wine, or in GPU tests; `Some(None)` for driver default (`512 MiB`);
/// `Some(Some(mb))` when configured (`1024` or `2048 MiB`).
pub fn current_heap_mb() -> Option<Option<u32>> {
    if cfg!(test) || crate::host::on_wine() {
        return None;
    }
    let api = load().ok()?;
    match query_effective_heap(&api) {
        Ok(mib) => Some(mib),
        Err(_) => startup_heap_mb(),
    }
}

/// Outcome of an in-process shader heap update attempt from the F10 menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyResult {
    /// Driver profile updated (`None` = reset to 512 MiB default, `Some(mb)` = 1024/2048 MiB).
    Applied(Option<u32>),
    /// Writing the NVIDIA driver database requires administrator elevation.
    NeedsAdmin,
    /// No writable NVIDIA driver profile here (Wine or non-NVIDIA GPU).
    Unavailable(String),
    /// Driver call failed for another reason.
    Failed(String),
}

/// Attempts to configure NVIDIA's shader heap in-process (`None` or `Some(512)` resets
/// to driver default; `Some(1024)` / `Some(2048)` sets the corresponding heap size).
/// Returns [`ApplyResult::NeedsAdmin`] when the current process is not elevated.
pub fn apply_target_mb(target_mb: Option<u32>) -> ApplyResult {
    if cfg!(test) {
        return ApplyResult::Unavailable("driver profile changes disabled in tests".to_owned());
    }
    if crate::host::on_wine() {
        return ApplyResult::Unavailable("under Wine".to_owned());
    }
    let api = match load() {
        Ok(api) => api,
        Err(why) => return ApplyResult::Unavailable(why),
    };
    let res = match target_mb {
        None | Some(512) => remove_profiles(&api).map(|_| None),
        Some(mb) => write_target(&api, mb, &[]).map(|()| Some(mb)),
    };
    match res {
        Ok(saved) => ApplyResult::Applied(saved),
        Err(Refused { status, .. }) if is_privilege_error(status) => ApplyResult::NeedsAdmin,
        Err(Refused { why, .. }) => ApplyResult::Failed(why),
    }
}

/// Before the host device is made: the setting is in this program's driver
/// profile from here on (the module's comment). What was found or done is
/// said in one line; a failure leaves the steps to the user.
pub(crate) fn apply() {
    let setting = format_args!("{SETTING:#010x}");
    match ensure() {
        Outcome::NotHere(why) => {
            STARTUP_HEAP.store(HEAP_UNAVAILABLE, Ordering::Relaxed);
            tracing::debug!(why, "NVIDIA driver profile: nothing set, no NVAPI driver settings here");
        }
        Outcome::Set(now) => {
            let mib = heap_bytes_to_mib(now);
            STARTUP_HEAP.store(if now >= BIT { mib } else { HEAP_DEFAULT_512 }, Ordering::Relaxed);
            tracing::info!(%setting, mib, value = format_args!("{now:#010x}"), "NVIDIA driver profile: the shader heap setting is set");
        }
        Outcome::Written(Done { added, before, now }) => {
            let before_mib = if before >= BIT { heap_bytes_to_mib(before) } else { HEAP_DEFAULT_512 };
            let now_mib = heap_bytes_to_mib(now);
            STARTUP_HEAP.store(before_mib, Ordering::Relaxed);
            tracing::info!(
                %setting,
                before = format_args!("{before:#010x}"),
                now = format_args!("{now:#010x}"),
                mib = now_mib,
                program_added_to_profile = added.then_some(PROFILE),
                "NVIDIA driver profile: the shader heap setting was written for this program; the driver may have read \
                 the profile before this, the next start has it for certain"
            );
        }
        Outcome::Refused { why, needs_administrator: true } => {
            STARTUP_HEAP.store(HEAP_DEFAULT_512, Ordering::Relaxed);
            tracing::warn!(
                %setting,
                why,
                "NVIDIA driver profile: the shader heap setting is at the 512 MiB driver default, and writing it needs \
                 administrator rights: set NVIDIA Shader Heap in F10 -> Display, or run `victory.exe nv-profile --mb 2048` \
                 as Administrator once"
            );
        }
        Outcome::Refused { why, needs_administrator: false } => {
            STARTUP_HEAP.store(HEAP_DEFAULT_512, Ordering::Relaxed);
            tracing::warn!(
                %setting,
                why,
                "NVIDIA driver profile: the shader heap setting could not be written; set it in F10 -> Display, via \
                 `victory.exe nv-profile --mb 2048` as Administrator, or in NVIDIA Profile Inspector"
            );
        }
    }
}

fn heap_bytes_to_mib(val: u32) -> u32 {
    if val >= HEAP_2048_BYTES {
        2048
    } else if val >= BIT {
        1024
    } else {
        val >> 20
    }
}

/// Reads the shader heap (`>= 1024 MiB`) from the effective NVIDIA DRS profile
/// matching `current_exe()` (full path with automatic basename fallback).
fn query_effective_heap(api: &Api) -> Result<Option<u32>, Refused> {
    let path = std::env::current_exe().map_err(|e| format!("the program's path: {e}"))?;
    let mut full = path.to_str().and_then(text).ok_or("the program's path does not fit an NVAPI string")?;

    let mut handle: Handle = std::ptr::null_mut();
    // SAFETY: out pointer for session handle.
    ok(unsafe { (api.create_session)(&mut handle) }, "NvAPI_DRS_CreateSession")?;
    let session = Session { api, handle };
    // SAFETY: valid session handle.
    ok(unsafe { (api.load_settings)(session.handle) }, "NvAPI_DRS_LoadSettings")?;

    let mut profile: Handle = std::ptr::null_mut();
    let mut app = zeroed::<Application>();
    app.version = crate::reflex::version::<Application>();
    // SAFETY: valid session, NUL-terminated buffer, and out structs.
    let mut found =
        unsafe { (api.find_application_by_name)(session.handle, full.as_mut_ptr(), &mut profile, &mut *app) };
    if found == EXECUTABLE_NOT_FOUND
        && let Some(file) = path.file_name().and_then(|n| n.to_str())
        && let Some(mut name) = text(file)
    {
        profile = std::ptr::null_mut();
        app = zeroed::<Application>();
        app.version = crate::reflex::version::<Application>();
        // SAFETY: valid session, NUL-terminated basename buffer, and out structs.
        found = unsafe { (api.find_application_by_name)(session.handle, name.as_mut_ptr(), &mut profile, &mut *app) };
    }
    if found == EXECUTABLE_NOT_FOUND {
        return Ok(None);
    }
    ok(found, "NvAPI_DRS_FindApplicationByName")?;

    let mut setting = zeroed::<Setting>();
    setting.version = crate::reflex::version::<Setting>();
    // SAFETY: valid session, profile handle, and out struct.
    let st = unsafe { (api.get_setting)(session.handle, profile, SETTING, &mut *setting) };
    match st {
        0 if setting.kind == 0 && setting.current.dword >= BIT => Ok(Some(heap_bytes_to_mib(setting.current.dword))),
        0 | SETTING_NOT_FOUND => Ok(None),
        _ => Err(Refused { why: format!("NvAPI_DRS_GetSetting: status {st}"), status: st }),
    }
}

fn query_status(api: &Api, extra_exes: &[String]) -> Result<Option<u32>, Refused> {
    if extra_exes.is_empty() {
        return query_effective_heap(api);
    }
    let mut handle: Handle = std::ptr::null_mut();
    // SAFETY: out pointer for session handle.
    ok(unsafe { (api.create_session)(&mut handle) }, "NvAPI_DRS_CreateSession")?;
    let session = Session { api, handle };
    // SAFETY: valid session handle.
    ok(unsafe { (api.load_settings)(session.handle) }, "NvAPI_DRS_LoadSettings")?;

    let mut names: Vec<String> = Vec::new();
    if let Ok(p) = std::env::current_exe() {
        if let Some(s) = p.to_str() {
            names.push(s.to_owned());
        }
        if let Some(f) = p.file_name().and_then(|n| n.to_str()) {
            names.push(f.to_owned());
        }
    }
    for &def in &DEFAULT_EXES {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(def)) {
            names.push(def.to_owned());
        }
    }
    for ex in extra_exes {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(ex)) {
            names.push(ex.clone());
        }
    }

    let mut best_mib: Option<u32> = None;
    for candidate in &names {
        let Some(mut key) = text(candidate) else { continue };
        let mut profile: Handle = std::ptr::null_mut();
        let mut app = zeroed::<Application>();
        app.version = crate::reflex::version::<Application>();
        // SAFETY: valid session, NUL-terminated buffer, and out structs.
        let found = unsafe { (api.find_application_by_name)(session.handle, key.as_mut_ptr(), &mut profile, &mut *app) };
        if found != 0 {
            continue;
        }
        let mut setting = zeroed::<Setting>();
        setting.version = crate::reflex::version::<Setting>();
        // SAFETY: valid session, profile handle, and out struct.
        let st = unsafe { (api.get_setting)(session.handle, profile, SETTING, &mut *setting) };
        if st == 0 && setting.kind == 0 && setting.current.dword >= BIT {
            let mib = heap_bytes_to_mib(setting.current.dword);
            best_mib = Some(best_mib.map_or(mib, |cur| cur.max(mib)));
        }
    }
    Ok(best_mib)
}

fn write_target(api: &Api, target_mb: u32, extra_exes: &[String]) -> Result<(), Refused> {
    let Some(target_dword) = target_dword_for_mb(target_mb)? else {
        let _ = remove_profiles(api)?;
        return Ok(());
    };
    let mut handle: Handle = std::ptr::null_mut();
    // SAFETY: out pointer for session handle.
    ok(unsafe { (api.create_session)(&mut handle) }, "NvAPI_DRS_CreateSession")?;
    let session = Session { api, handle };
    // SAFETY: valid session handle.
    ok(unsafe { (api.load_settings)(session.handle) }, "NvAPI_DRS_LoadSettings")?;

    let mut exes: Vec<String> = DEFAULT_EXES.iter().map(|&s| s.to_owned()).collect();
    let current_full = std::env::current_exe().ok().and_then(|p| {
        if let Some(f) = p.file_name().and_then(|n| n.to_str())
            && !exes.iter().any(|e| e.eq_ignore_ascii_case(f))
        {
            exes.push(f.to_owned());
        }
        p.to_str().map(str::to_owned)
    });
    for ex in extra_exes {
        if !exes.iter().any(|e| e.eq_ignore_ascii_case(ex)) {
            exes.push(ex.clone());
        }
    }

    let mut our_profile: Handle = std::ptr::null_mut();
    let ensure_ours = |our_profile: &mut Handle| -> Result<Handle, Refused> {
        if !our_profile.is_null() {
            return Ok(*our_profile);
        }
        let mut ours = text(PROFILE).expect("short profile name");
        // SAFETY: valid session and NUL-terminated buffer.
        let st = unsafe { (api.find_profile_by_name)(session.handle, ours.as_mut_ptr(), our_profile) };
        if st == PROFILE_NOT_FOUND {
            let mut made = zeroed::<Profile>();
            made.version = crate::reflex::version::<Profile>();
            made.name = *ours;
            // SAFETY: valid session and profile struct.
            ok(unsafe { (api.create_profile)(session.handle, &mut *made, our_profile) }, "NvAPI_DRS_CreateProfile")?;
        } else {
            ok(st, "NvAPI_DRS_FindProfileByName")?;
        }
        Ok(*our_profile)
    };

    let apply_setting = |profile: Handle, changed: &mut bool| -> Result<(), Refused> {
        let mut cur = zeroed::<Setting>();
        cur.version = crate::reflex::version::<Setting>();
        // SAFETY: valid session, profile handle, and out struct.
        let st = unsafe { (api.get_setting)(session.handle, profile, SETTING, &mut *cur) };
        let before = match st {
            0 if cur.kind == 0 => cur.current.dword,
            SETTING_NOT_FOUND => 0,
            _ => 0,
        };
        if before != target_dword {
            let mut set = zeroed::<Setting>();
            set.version = crate::reflex::version::<Setting>();
            set.id = SETTING;
            set.current.dword = target_dword;
            // SAFETY: valid session, profile handle, and setting struct.
            ok(unsafe { (api.set_setting)(session.handle, profile, &mut *set) }, "NvAPI_DRS_SetSetting")?;
            *changed = true;
        }
        Ok(())
    };

    let mut changed = false;
    for exe in &exes {
        let mut key = text(exe).ok_or("executable name does not fit an NVAPI string")?;
        let mut profile: Handle = std::ptr::null_mut();
        let mut app = zeroed::<Application>();
        app.version = crate::reflex::version::<Application>();
        // SAFETY: valid session, NUL-terminated buffer, and out pointers.
        let found = unsafe { (api.find_application_by_name)(session.handle, key.as_mut_ptr(), &mut profile, &mut *app) };
        if found == EXECUTABLE_NOT_FOUND {
            profile = ensure_ours(&mut our_profile)?;
            let mut new_app = zeroed::<Application>();
            new_app.version = crate::reflex::version::<Application>();
            new_app.name = *key;
            // SAFETY: valid session, profile handle, and application struct.
            ok(unsafe { (api.create_application)(session.handle, profile, &mut *new_app) }, "NvAPI_DRS_CreateApplication")?;
            changed = true;
        } else {
            ok(found, "NvAPI_DRS_FindApplicationByName")?;
        }
        apply_setting(profile, &mut changed)?;
    }

    // If a pre-existing full-path profile matches this executable (e.g. created by
    // NVIDIA App or Profile Inspector), update it too so it never shadows the basename.
    if let Some(full) = current_full
        && let Some(mut key) = text(&full)
    {
        let mut profile: Handle = std::ptr::null_mut();
        let mut app = zeroed::<Application>();
        app.version = crate::reflex::version::<Application>();
        // SAFETY: valid session, NUL-terminated buffer, and out pointers.
        let found = unsafe { (api.find_application_by_name)(session.handle, key.as_mut_ptr(), &mut profile, &mut *app) };
        if found == 0 {
            apply_setting(profile, &mut changed)?;
        }
    }

    if changed {
        // SAFETY: valid session handle.
        ok(unsafe { (api.save_settings)(session.handle) }, "NvAPI_DRS_SaveSettings")?;
    }
    Ok(())
}

fn remove_profiles(api: &Api) -> Result<bool, Refused> {
    let mut handle: Handle = std::ptr::null_mut();
    // SAFETY: out pointer for session handle.
    ok(unsafe { (api.create_session)(&mut handle) }, "NvAPI_DRS_CreateSession")?;
    let session = Session { api, handle };
    // SAFETY: valid session handle.
    ok(unsafe { (api.load_settings)(session.handle) }, "NvAPI_DRS_LoadSettings")?;

    let mut removed = false;
    for pname in [PROFILE, LEGACY_PROFILE] {
        let Some(mut key) = text(pname) else { continue };
        let mut profile: Handle = std::ptr::null_mut();
        // SAFETY: valid session and NUL-terminated buffer.
        let st = unsafe { (api.find_profile_by_name)(session.handle, key.as_mut_ptr(), &mut profile) };
        if st == 0 && !profile.is_null() {
            // SAFETY: valid session and profile handle.
            ok(unsafe { (api.delete_profile)(session.handle, profile) }, "NvAPI_DRS_DeleteProfile")?;
            removed = true;
        } else if st != PROFILE_NOT_FOUND {
            ok(st, "NvAPI_DRS_FindProfileByName")?;
        }
    }
    if removed {
        // SAFETY: valid session handle.
        ok(unsafe { (api.save_settings)(session.handle) }, "NvAPI_DRS_SaveSettings")?;
    }
    Ok(removed)
}

/// `victory nvprofile` / `victory nv-profile` with launcher CLI options
/// (`--status`, `--mb 1024|2048`, `--remove`, `--exe <EXE>`).
pub fn command_with_options(status_only: bool, mb: Option<u32>, remove: bool, exes: &[String]) -> i32 {
    if crate::host::on_wine() {
        println!("NVIDIA driver profile: not set (under Wine)");
        return if status_only { 0 } else { 3 };
    }
    let api = match load() {
        Ok(api) => api,
        Err(why) => {
            println!("NVIDIA driver profile: not set ({why})");
            return if status_only { 0 } else { 3 };
        }
    };
    if status_only {
        match query_status(&api, exes) {
            Ok(Some(found_mb)) => {
                println!("NVIDIA driver profile: shader heap is {found_mb} MiB");
                0
            }
            Ok(None) => {
                println!("NVIDIA driver profile: shader heap is not set (512 MiB driver default)");
                0
            }
            Err(Refused { why, .. }) => {
                println!("NVIDIA driver profile: status query failed ({why})");
                1
            }
        }
    } else if remove {
        match remove_profiles(&api) {
            Ok(true) => {
                println!("NVIDIA driver profile: removed shader heap profile");
                0
            }
            Ok(false) => {
                println!("NVIDIA driver profile: no profile to remove");
                0
            }
            Err(Refused { why, status }) => {
                println!("NVIDIA driver profile: remove failed ({why})");
                if is_privilege_error(status) { 2 } else { 1 }
            }
        }
    } else if let Some(target_mb) = mb {
        match write_target(&api, target_mb, exes) {
            Ok(()) => {
                if target_mb == 512 {
                    println!("NVIDIA driver profile: shader heap reset to 512 MiB driver default");
                } else {
                    println!("NVIDIA driver profile: shader heap set to {target_mb} MiB");
                }
                0
            }
            Err(Refused { why, status }) => {
                if is_privilege_error(status) {
                    println!("NVIDIA driver profile: writing {target_mb} MiB needs administrator rights ({why})");
                    2
                } else {
                    println!("NVIDIA driver profile: writing {target_mb} MiB failed ({why})");
                    1
                }
            }
        }
    } else {
        command()
    }
}

/// `victory nvprofile`: [`ensure`], said in one line on standard output. The
/// exit code: 0 the setting is set (now or before), 1 a step failed, 2 the
/// write needs administrator rights, 3 nothing to do here (no NVIDIA
/// driver settings).
pub fn command() -> i32 {
    let path = std::env::current_exe().map_or_else(|_| "this program".to_owned(), |p| p.display().to_string());
    match ensure() {
        Outcome::NotHere(why) => {
            println!("NVIDIA driver profile: nothing to set here ({why})");
            3
        }
        Outcome::Set(now) => {
            let mib = heap_bytes_to_mib(now);
            println!("NVIDIA driver profile: the shader heap setting is set for {path} ({mib} MiB, {SETTING:#010x} = {now:#010x})");
            0
        }
        Outcome::Written(Done { added, before, now }) => {
            let mib = heap_bytes_to_mib(now);
            let profile = if added { format!(" in profile \"{PROFILE}\", the program added to it") } else { String::new() };
            println!(
                "NVIDIA driver profile: the shader heap setting written for {path}{profile} ({mib} MiB, {SETTING:#010x}: \
                 {before:#010x} -> {now:#010x})"
            );
            0
        }
        Outcome::Refused { why, needs_administrator } => {
            if needs_administrator {
                println!("NVIDIA driver profile: writing the shader heap setting needs administrator rights ({why})");
                2
            } else {
                println!("NVIDIA driver profile: the shader heap setting could not be written ({why})");
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_tests_leave_the_driver_profile_alone() {
        assert!(matches!(ensure(), Outcome::NotHere(why) if why == "driver profile changes disabled in GPU tests"));
        assert_eq!(current_heap_mb(), None);
        assert!(matches!(apply_target_mb(Some(2048)), ApplyResult::Unavailable(_)));
    }

    #[test]
    fn ensure_preserves_1024_and_2048_without_corrupting_bits() {
        assert_eq!(ensure_heap_dword(0), HEAP_2048_BYTES);
        assert_eq!(ensure_heap_dword(512 << 20), HEAP_2048_BYTES);
        assert_eq!(ensure_heap_dword(BIT), BIT);
        assert_eq!(ensure_heap_dword(HEAP_2048_BYTES), HEAP_2048_BYTES);
        assert_eq!(heap_bytes_to_mib(BIT), 1024);
        assert_eq!(heap_bytes_to_mib(HEAP_2048_BYTES), 2048);
    }

    #[test]
    fn target_mb_accepts_512_1024_2048_and_rejects_other_values() {
        assert_eq!(target_dword_for_mb(512).unwrap(), None);
        assert_eq!(target_dword_for_mb(1024).unwrap(), Some(BIT));
        assert_eq!(target_dword_for_mb(2048).unwrap(), Some(HEAP_2048_BYTES));
        assert!(target_dword_for_mb(0).is_err());
        assert!(target_dword_for_mb(768).is_err());
        assert!(target_dword_for_mb(4096).is_err());
    }
}

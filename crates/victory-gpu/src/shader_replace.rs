//! Compiled shader replacements in place of translator output, chosen by the
//! title program's 16-hex BLAKE3 hash (binding contract: `shaders/replace/README.md`).
//!
//! ## Folder discovery
//!
//! 1. `VICTORY_SHADER_REPLACE=0` (or `off` / `none`): cleanly disables all
//!    replacements so every shader uses translator output.
//! 2. `VICTORY_SHADER_REPLACE=<dir>`: uses `<dir>` explicitly; [`open`] returns
//!    an error if it does not exist or cannot be read.
//! 3. Otherwise probes `<exe_dir>\shader-replace`, `<exe_dir>\..\shader-replace`,
//!    and `<exe_dir>\..\..\shader-replace` (covering both a distribution folder
//!    beside `victory.exe` and the Cargo build tree `target\shader-replace`). If
//!    none exists, [`open`] succeeds with zero replacements loaded.
//!
//! ## Files
//!
//! - `<hash>.<vertex|pixel|compute|mesh>.dxil`: compiled SM 6.6 DXIL container
//!   without an `RTS0` root signature. Only the shader bytes are swapped after
//!   `shader_cache` returns, so the disk cache never stores replacement bytes.
//!   Bindings from `PSV0` are verified against `HostShader`'s root signature at
//!   first use; any undeclared binding refuses the replacement and keeps the
//!   translation.
//! - `heap-2097152/<hash>.<stage>.dxil`: optional wide-heap variant selected
//!   automatically when `view_heap_limit() >= (1 << 21) - 1`.
//! - `<hash>.<stage>.views`: optional ray-tracing acceleration-structure
//!   declarations (`<k> <root_parameter> <dword>` mapping to `t<230 + k> space1`,
//!   and optional `heap` line for heap-indexed `RaytracingAccelerationStructure`
//!   queries).
//! - `<hash>.<stage>.interface`: optional binding-interface declaration for a
//!   program that fails to translate (`without_translation`), built from the
//!   console `NativeProgram` layout plus declared host slots and immediate
//!   samplers.
//! - `VICTORY_NATIVE_SHADERS`: space/comma/semicolon-separated 16-hex hashes to
//!   keep on the translator even when replacement files exist in the folder.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use victory_shader::emit::{
    HostShader, ROOT_CBV_SPACE, RayQueries, SAMPLER_SPACE, SLOT_EMPTY_TLAS, SLOT_FAULTS,
    SLOT_MEMORY, SLOT_STRIDES, SLOT_TABLE_STRIDES, SLOT_TLAS_BASE, SLOT_TLAS_MAX,
    SLOT_VIEW_ADDRESSES, StaticSampler, USER_DATA_SPACE, USER_DISPATCH_THREADS_X,
    USER_MEMORY_BASE, USER_PIXEL_MASK, USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS,
    UserData, container_digest,
};
use victory_shader::{
    Container, DxilProgram, FourCC, HwStage, NativeProgram, ResourceType, RootType, ShaderKind,
};

/// Stages supported by shader replacement, as named in filenames.
const STAGES: [(&str, ShaderKind); 4] = [
    ("vertex", ShaderKind::Vertex),
    ("pixel", ShaderKind::Pixel),
    ("compute", ShaderKind::Compute),
    ("mesh", ShaderKind::Mesh),
];

/// DXIL resource kind for `RaytracingAccelerationStructure` in PSV0 v1+ records.
const KIND_STRUCTURE: u32 = 16;

/// Number of root TLAS SRV slots (`t230..=t241`).
const RTAS_VIEWS: u8 = SLOT_TLAS_MAX - SLOT_TLAS_BASE + 1;

/// Wide view-heap null slot threshold (`UNCAPPED_VIEWS - 1 = (1 << 21) - 1`).
const WIDE_HEAP_LIMIT: u32 = (1 << 21) - 1;

/// Maps a translated stage to the filename stage suffix used by `shader-replace`.
pub fn stage_name(stage: HwStage) -> Option<&'static str> {
    match stage {
        HwStage::Vs => Some("vertex"),
        HwStage::Ps => Some("pixel"),
        HwStage::Cs => Some("compute"),
        HwStage::Ms => Some("mesh"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Binding {
    kind: u32,
    space: u32,
    lower: u32,
    upper: u32,
    structure: bool,
}

impl std::fmt::Display for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (class, what) = match self.kind {
            4 if self.structure => ('t', "ray-tracing structure"),
            1 => ('s', "sampler"),
            2 => ('b', "constant buffer"),
            3 => ('t', "typed SRV"),
            4 => ('t', "raw SRV"),
            5 => ('t', "structured SRV"),
            6 => ('u', "typed UAV"),
            7 => ('u', "raw UAV"),
            8 => ('u', "structured UAV"),
            9 => ('u', "structured UAV with a counter"),
            _ => ('?', "resource"),
        };
        write!(f, "{what} {class}{}", self.lower)?;
        if self.upper != self.lower {
            write!(f, "..{}", self.upper)?;
        }
        write!(f, " space{}", self.space)
    }
}

/// A structure view declared in `<hash>.<stage>.views`: maps root TLAS slot
/// `t<SLOT_TLAS_BASE + k> space1` to the console structure descriptor at dword
/// `dword` of root descriptor table `slot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct View {
    k: u8,
    slot: u8,
    dword: u32,
}

/// Host-computed user-data directive in `<hash>.<stage>.interface`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserDirective {
    MemoryBase { index: u32 },
    PixelMask { index: u32 },
    DispatchThreadsX { index: u32, group_width: u32 },
    ViewBias { index: u32, slot: u8 },
    ViewAddress { index: u32, slot: u8, dword: u32 },
    RootAddress { index: u32, slot: u8 },
}

/// Extra host bindings declared in `<hash>.<stage>.interface` for a program
/// that does not translate ([`without_translation`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Interface {
    strides: bool,
    table_strides: bool,
    view_addresses: bool,
    memory: bool,
    users: Vec<UserDirective>,
    samplers: Vec<([u32; 4], bool)>,
}

struct File {
    path: PathBuf,
    bytes: Vec<u8>,
    digest_set: bool,
    bindings: Vec<Binding>,
    views: Vec<View>,
    heap: bool,
    interface: Option<Interface>,
    /// Optional variant compiled for the 2M-slot descriptor heap (`heap-2097152/`).
    wide: Option<Box<File>>,
}

static FOLDER: OnceLock<Result<HashMap<(String, &'static str), File>, String>> = OnceLock::new();
static REPLACED: AtomicU64 = AtomicU64::new(0);
static WITHOUT: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static UNTRANSLATED: AtomicU64 = AtomicU64::new(0);
static HEAP: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn switched_off() -> bool {
    std::env::var("VICTORY_SHADER_REPLACE")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "none"))
}

fn folder() -> Result<Option<PathBuf>, String> {
    if let Some(dir) = std::env::var_os("VICTORY_SHADER_REPLACE") {
        let path = PathBuf::from(dir);
        if !path.is_dir() {
            return Err(format!(
                "VICTORY_SHADER_REPLACE folder does not exist or is not a directory: {}",
                path.display()
            ));
        }
        return Ok(Some(path));
    }
    let Ok(exe) = std::env::current_exe() else {
        return Ok(None);
    };
    let at = exe.parent().unwrap_or(Path::new("."));
    let found = [
        Some(at),
        at.parent(),
        at.parent().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    .map(|d| d.join("shader-replace"))
    .find(|d| d.is_dir());
    Ok(found)
}

fn init_folder() -> Result<HashMap<(String, &'static str), File>, String> {
    if switched_off() {
        tracing::info!(
            "shader replacements: off (VICTORY_SHADER_REPLACE=0), every shader uses translator output"
        );
        return Ok(HashMap::new());
    }
    let Some(dir) = folder()? else {
        return Ok(HashMap::new());
    };
    read_dir(&dir)
}

/// Reads and validates the replacement folder once at startup.
///
/// Missing default folders are a clean no-op; an explicit `VICTORY_SHADER_REPLACE`
/// path that does not exist or cannot be read returns an error.
pub fn open() -> Result<(), String> {
    FOLDER
        .get_or_init(init_folder)
        .as_ref()
        .map(|_| ())
        .map_err(Clone::clone)
}

fn files() -> &'static HashMap<(String, &'static str), File> {
    static EMPTY: OnceLock<HashMap<(String, &'static str), File>> = OnceLock::new();
    match FOLDER.get_or_init(init_folder) {
        Ok(map) => map,
        Err(_) => EMPTY.get_or_init(HashMap::new),
    }
}

/// Active replacements that do not have a `heap-2097152/` wide-heap variant.
#[allow(dead_code)]
pub fn missing_wide_variants() -> usize {
    files().values().filter(|f| f.wide.is_none()).count()
}

fn file(hash: &str, stage: &str) -> Option<&'static File> {
    let stage = STAGES.iter().find(|s| s.0 == stage)?.0;
    let file = files().get(&(hash.to_owned(), stage))?;
    if victory_shader::emit::view_heap_limit() >= WIDE_HEAP_LIMIT
        && let Some(wide) = file.wide.as_deref()
    {
        return Some(wide);
    }
    Some(file)
}

fn parse_native_shaders(raw: &str) -> HashSet<String> {
    raw.split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn read_dir(dir: &Path) -> Result<HashMap<(String, &'static str), File>, String> {
    let native = parse_native_shaders(&std::env::var("VICTORY_NATIVE_SHADERS").unwrap_or_default());
    read_dir_with_native(dir, &native)
}

fn read_dir_with_native(
    dir: &Path,
    native: &HashSet<String>,
) -> Result<HashMap<(String, &'static str), File>, String> {
    let mut files = HashMap::new();
    let mut refused = 0u64;
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("the replacement shaders' folder {} cannot be read: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    paths.retain(|path| {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        !name
            .split_once('.')
            .is_some_and(|(hash, _)| native.contains(&hash.to_ascii_lowercase()))
    });
    paths.sort();

    let (declarations, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "views"));
    let (interfaces, paths): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|p| p.extension().is_some_and(|e| e == "interface"));

    for path in paths {
        // Ignore documentation/helper files such as README.md or .hlsl/.hlsli if placed beside .dxil.
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dxil")) {
            continue;
        }
        match load(&path) {
            Ok((k, file)) => {
                files.insert(k, file);
            }
            Err(why) => {
                refused += 1;
                tracing::warn!(file = %path.display(), "shader replacement refused: {why}; translator output kept");
            }
        }
    }

    for path in declarations {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".views")
            .ok_or_else(|| {
                "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.views".to_owned()
            })
            .and_then(|(hash, stage, _)| {
                let k = (hash, stage);
                if !files.contains_key(&k) {
                    return Err(format!(
                        "a declaration of structure views with no usable {}.{}.dxil beside it",
                        k.0, k.1
                    ));
                }
                match parse_views_file(&path) {
                    Ok((views, heap)) => {
                        let f = files.get_mut(&k).expect("checked above");
                        f.views = views;
                        f.heap = heap;
                        Ok(())
                    }
                    Err(why) => {
                        let removed = files
                            .remove(&k)
                            .map(|f| f.path.display().to_string())
                            .unwrap_or_default();
                        Err(format!("{why}; the replacement {removed} beside it is not used"))
                    }
                }
            });
        if let Err(why) = declared {
            refused += 1;
            tracing::warn!(file = %path.display(), "shader replacement refused: {why}; translator output kept");
        }
    }

    for path in interfaces {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let declared = key(name, ".interface")
            .ok_or_else(|| {
                "not named <16 lower-case hex digits>.<vertex|pixel|compute|mesh>.interface".to_owned()
            })
            .and_then(|(hash, stage, _)| {
                let k = (hash, stage);
                if !files.contains_key(&k) {
                    return Err(format!(
                        "an interface with no usable {}.{}.dxil beside it",
                        k.0, k.1
                    ));
                }
                let iface = parse_interface_file(&path)?;
                files.get_mut(&k).expect("checked above").interface = Some(iface);
                Ok(())
            });
        if let Err(why) = declared {
            refused += 1;
            tracing::warn!(file = %path.display(), "shader replacement interface refused: {why}");
        }
    }

    let wide_dir = dir.join("heap-2097152");
    if wide_dir.is_dir() {
        for f in files.values_mut() {
            let Some(file_name) = f.path.file_name() else {
                continue;
            };
            let wide_path = wide_dir.join(file_name);
            if wide_path.is_file() {
                match load(&wide_path) {
                    Ok((_, mut wide)) => {
                        wide.views.clone_from(&f.views);
                        wide.interface.clone_from(&f.interface);
                        wide.heap = f.heap;
                        f.wide = Some(Box::new(wide));
                    }
                    Err(why) => {
                        refused += 1;
                        tracing::warn!(file = %wide_path.display(), "wide shader replacement refused: {why}");
                    }
                }
            }
        }
    }

    REFUSED.fetch_add(refused, Relaxed);
    if !files.is_empty() || refused > 0 {
        tracing::info!(
            folder = %dir.display(),
            usable = files.len(),
            wide_variants = files.values().filter(|f| f.wide.is_some()).count(),
            with_structure_views = files.values().filter(|f| !f.views.is_empty() || f.heap).count(),
            with_interface = files.values().filter(|f| f.interface.is_some()).count(),
            refused,
            "shader replacements loaded"
        );
    }
    Ok(files)
}

fn key(name: &str, suffix: &str) -> Option<(String, &'static str, ShaderKind)> {
    let stem = name.strip_suffix(suffix)?;
    let (hash, stage) = stem.split_once('.')?;
    if hash.len() != 16 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    STAGES
        .iter()
        .find(|s| s.0 == stage)
        .map(|s| (hash.to_owned(), s.0, s.1))
}

fn parse_views_file(path: &Path) -> Result<(Vec<View>, bool), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    parse_views(&text)
}

/// Parses `<hash>.<stage>.views` text: lines of `<k> <root_parameter> <dword>`
/// (decimal, `#` starts a comment) and optional `heap` line.
fn parse_views(text: &str) -> Result<(Vec<View>, bool), String> {
    let mut views: Vec<View> = Vec::new();
    let mut heap = false;
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if line == "heap" {
            heap = true;
            continue;
        }
        let bad = |what: &str| {
            format!("line {}: {what} (expected `<k> <root parameter> <dword>` or `heap`)", n + 1)
        };
        let words: Vec<u32> = line
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| bad("not three decimal numbers"))?;
        let &[k, slot, dword] = words.as_slice() else {
            return Err(bad("expected three numbers"));
        };
        if k >= u32::from(RTAS_VIEWS) {
            return Err(bad(&format!(
                "structure view {k}: there are {RTAS_VIEWS} slots (t{SLOT_TLAS_BASE}..=t{SLOT_TLAS_MAX})"
            )));
        }
        let slot = u8::try_from(slot).map_err(|_| bad(&format!("root parameter {slot} out of range")))?;
        if dword % 8 != 0 {
            return Err(bad(&format!(
                "dword {dword} is not descriptor-aligned (must be a multiple of 8)"
            )));
        }
        if views.iter().any(|v| u32::from(v.k) == k) {
            return Err(bad(&format!("structure view {k} declared twice")));
        }
        views.push(View { k: k as u8, slot, dword });
    }
    if views.is_empty() && !heap {
        return Err("declares no structure view".to_owned());
    }
    Ok((views, heap))
}

fn parse_interface_file(path: &Path) -> Result<Interface, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    parse_interface(&text)
}

/// Parses `<hash>.<stage>.interface` text for programs that do not translate.
fn parse_interface(text: &str) -> Result<Interface, String> {
    let mut f = Interface::default();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let bad = |what: &str| format!("line {}: {what}", n + 1);
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["strides"] => f.strides = true,
            ["table-strides"] => f.table_strides = true,
            ["view-addresses"] => f.view_addresses = true,
            ["memory"] => f.memory = true,
            ["user", index, "memory-base"] => {
                let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                f.users.push(UserDirective::MemoryBase { index });
            }
            ["user", index, "pixel-mask"] => {
                let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                f.users.push(UserDirective::PixelMask { index });
            }
            ["user", index, "dispatch-threads-x", width] => {
                let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                let group_width = width.parse().map_err(|_| bad("not a decimal group width"))?;
                f.users.push(UserDirective::DispatchThreadsX { index, group_width });
            }
            ["user", index, "view-bias", slot] => {
                let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                let slot = slot.parse().map_err(|_| bad("not a root parameter index (0..=255)"))?;
                f.users.push(UserDirective::ViewBias { index, slot });
            }
            ["user", index, "view-address", slot, dword] => {
                let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                let slot = slot.parse().map_err(|_| bad("not a root parameter index (0..=255)"))?;
                let dword = dword.parse().map_err(|_| bad("not a decimal dword offset"))?;
                f.users.push(UserDirective::ViewAddress { index, slot, dword });
            }
            ["user", index, "root-address", slot] => {
                let index = index.parse().map_err(|_| bad("not a decimal user-data dword"))?;
                let slot = slot.parse().map_err(|_| bad("not a root parameter index (0..=255)"))?;
                f.users.push(UserDirective::RootAddress { index, slot });
            }
            ["sampler", at, w @ ..] if (4..=5).contains(&w.len()) => {
                let at: usize = at.parse().map_err(|_| bad("not a decimal sampler number"))?;
                if at != f.samplers.len() {
                    return Err(bad(&format!("sampler {at} where s{} comes next", f.samplers.len())));
                }
                let compare = match w.get(4) {
                    None => false,
                    Some(&"compare") => true,
                    Some(_) => return Err(bad("expected `compare` after four sampler words")),
                };
                let mut words = [0u32; 4];
                for (k, word) in w[..4].iter().enumerate() {
                    words[k] = u32::from_str_radix(word.trim_start_matches("0x").trim_start_matches("0X"), 16)
                        .map_err(|_| bad("a sampler word is not valid hex"))?;
                }
                f.samplers.push((words, compare));
            }
            _ => {
                return Err(bad(
                    "expected `strides`, `table-strides`, `view-addresses`, `memory`, \
                     `user <index> <memory-base|pixel-mask|dispatch-threads-x <w>|view-bias <slot>|view-address <slot> <dword>|root-address <slot>>`, \
                     or `sampler <n> <w0> <w1> <w2> <w3> [compare]`",
                ));
            }
        }
    }
    Ok(f)
}

fn load(path: &Path) -> Result<((String, &'static str), File), String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let Some((hash, stage, kind)) = key(name, ".dxil") else {
        return Err("expected <16 lowercase hex digits>.<vertex|pixel|compute|mesh>.dxil".to_owned());
    };
    let mut bytes = std::fs::read(path).map_err(|e| format!("unreadable: {e}"))?;
    let c = Container::parse(&bytes).map_err(|e| format!("container parse failed ({e})"))?;
    let declared_size = u32::from_le_bytes(bytes[0x18..0x1C].try_into().expect("4 bytes")) as usize;
    if declared_size != bytes.len() {
        return Err(format!("file length {} != container size {declared_size}", bytes.len()));
    }
    let part = c.part(FourCC::DXIL).ok_or("container missing DXIL part")?;
    let program = DxilProgram::parse(part.data).map_err(|e| format!("DXIL parse failed: {e}"))?;
    if program.kind != kind {
        return Err(format!("program is {:?}, expected {stage}", program.kind));
    }
    if c.part(FourCC::RTS0).is_some() {
        return Err("container embeds RTS0 root signature; host builds its own".to_owned());
    }
    let bindings = bindings(&c)?;
    let digest = container_digest(&bytes);
    let digest_set = bytes[4..20] != digest;
    if digest_set {
        bytes[4..20].copy_from_slice(&digest);
    }
    Ok((
        (hash, stage),
        File {
            path: path.to_owned(),
            bytes,
            digest_set,
            bindings,
            views: Vec::new(),
            heap: false,
            interface: None,
            wide: None,
        },
    ))
}

fn bindings(c: &Container) -> Result<Vec<Binding>, String> {
    let psv = c
        .part(FourCC::PSV0)
        .ok_or("missing PSV0 part: bindings cannot be verified")?
        .data;
    bindings_from_psv0(psv)
}

fn bindings_from_psv0(psv: &[u8]) -> Result<Vec<Binding>, String> {
    let word = |at: usize| -> Result<u32, String> {
        psv.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .ok_or_else(|| "PSV0 truncated".to_owned())
    };
    let info = word(0)? as usize;
    let count = word(4 + info)? as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let stride = word(8 + info)? as usize;
    if stride < 16 {
        return Err(format!("PSV0 resource record stride {stride} < 16"));
    }
    (0..count)
        .map(|i| {
            let at = 12 + info + i * stride;
            Ok(Binding {
                kind: word(at)?,
                space: word(at + 4)?,
                lower: word(at + 8)?,
                upper: word(at + 12)?,
                structure: stride >= 24 && word(at + 16)? == KIND_STRUCTURE,
            })
        })
        .collect()
}

fn is_rtas_slot(reg: u8) -> bool {
    (SLOT_TLAS_BASE..=SLOT_EMPTY_TLAS).contains(&reg)
}

fn declared_register(host: &HostShader, b: Binding, register: u32) -> bool {
    let root = |slots: &[u8]| {
        b.space == ROOT_CBV_SPACE && u8::try_from(register).is_ok_and(|r| slots.contains(&r))
    };
    match b.kind {
        2 => {
            (b.space == USER_DATA_SPACE && register == 0 && host.user_data_dwords() > 0)
                || root(&host.root_cbvs)
        }
        4 => {
            root(&host.root_srvs)
                && u8::try_from(register).is_ok_and(is_rtas_slot) == b.structure
        }
        7 => root(&host.root_uavs),
        1 => b.space == SAMPLER_SPACE && (register as usize) < host.static_samplers.len(),
        _ => false,
    }
}

fn declared(host: &HostShader, b: Binding) -> bool {
    if b.upper < b.lower || b.upper - b.lower >= 256 {
        return false;
    }
    (b.lower..=b.upper).all(|reg| declared_register(host, b, reg))
}

/// Formats `host`'s binding interface for diagnostics and refusal messages.
fn format_interface(host: &HostShader) -> String {
    let slots = |s: &[u8]| s.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    let user = host
        .user_data
        .iter()
        .map(|u| format!("{}:{}/{:?}/{}", u.index, u.slot, u.root, u.dword))
        .collect::<Vec<_>>()
        .join(" ");
    let (structures, raw): (Vec<u8>, Vec<u8>) =
        host.root_srvs.iter().copied().partition(|&s| is_rtas_slot(s));
    format!(
        "user data b0 space0 {} dwords [dword:slot/type/dword {user}]; root CBVs b space1 [{}]; \
         raw SRVs t space1 [{}]; structures t space1 [{}]; raw UAVs u space1 [{}]; \
         immediate samplers s0..s{} space0",
        host.user_data_dwords(),
        slots(&host.root_cbvs),
        slots(&raw),
        slots(&structures),
        slots(&host.root_uavs),
        host.static_samplers.len() as i64 - 1,
    )
}

fn views_text(views: &[View]) -> String {
    if views.is_empty() {
        return "none declared".to_owned();
    }
    views
        .iter()
        .map(|v| format!("t{}={}/{}", SLOT_TLAS_BASE + v.k, v.slot, v.dword))
        .collect::<Vec<_>>()
        .join(" ")
}

/// FNV-1 hash over shader bytes (matches vkd3d-proton shader dump naming).
fn fnv1(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, &b| h.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(b))
}

/// Extends `host` with structure views declared in `<hash>.<stage>.views`.
fn with_views(host: &HostShader, views: &[View], heap: bool) -> Result<HostShader, String> {
    let mut with = host.clone();
    for v in views {
        let tlas_slot = SLOT_TLAS_BASE + v.k;
        if let Some(&(_, table, dword)) = host.ray_queries.tlas_srvs.iter().find(|&&(s, _, _)| s == tlas_slot) {
            if (table, dword) != (v.slot, v.dword) {
                return Err(format!(
                    "declares structure view {} (t{tlas_slot}) at root parameter {} dword {}, \
                     but the translation binds root parameter {table} dword {dword}",
                    v.k, v.slot, v.dword
                ));
            }
        } else {
            with.ray_queries.tlas_srvs.push((tlas_slot, v.slot, v.dword));
        }
        if !with.root_srvs.contains(&tlas_slot) {
            with.root_srvs.push(tlas_slot);
        }
    }
    if heap && !with.root_srvs.contains(&SLOT_EMPTY_TLAS) {
        with.root_srvs.push(SLOT_EMPTY_TLAS);
    }
    if !views.is_empty() && with.ray_queries.found() == 0 {
        let count = views.len().min(u16::MAX as usize) as u16;
        with.ray_queries.found[0] = count;
        with.ray_queries.lifted[0] = count;
    }
    Ok(with)
}

/// Replaces `host.dxil` with a validated `<hash>.<stage>.dxil` override if present,
/// applying any declared `.views` structure bindings and checking every `PSV0`
/// binding against `host`'s root signature. Returns the applied file path on success.
pub fn apply(hash: &str, stage: &str, host: &mut HostShader) -> Option<&'static Path> {
    let file = file(hash, stage)?;
    let with = match with_views(host, &file.views, file.heap) {
        Ok(with) => with,
        Err(why) => {
            REFUSED.fetch_add(1, Relaxed);
            tracing::warn!(
                hash,
                stage,
                file = %file.path.display(),
                "shader replacement refused: {why}; translator output kept"
            );
            return None;
        }
    };
    if let Some(bad) = file.bindings.iter().copied().find(|b| !declared(&with, *b)) {
        REFUSED.fetch_add(1, Relaxed);
        tracing::warn!(
            hash,
            stage,
            file = %file.path.display(),
            binding = %bad,
            "shader replacement refused: it binds {bad}, which the host does not declare (declares: {}); translator output kept",
            format_interface(&with)
        );
        return None;
    }
    *host = with;
    host.dxil = file.bytes.clone();
    let count = REPLACED.fetch_add(1, Relaxed) + 1;
    if file.heap {
        let mut heap = HEAP.lock().unwrap_or_else(|e| e.into_inner());
        if !heap.iter().any(|h| h == hash) {
            heap.push(hash.to_owned());
        }
    }
    tracing::info!(
        hash,
        stage,
        file = %file.path.display(),
        size = file.bytes.len(),
        blake3 = %&blake3::hash(&file.bytes).to_hex()[..16],
        vkd3d_hash = format_args!("{:016x}", fnv1(&file.bytes)),
        digest = if file.digest_set { "set" } else { "kept" },
        structure_views = %views_text(&file.views),
        heap_structures = file.heap,
        interface = %format_interface(host),
        count,
        "shader replaced"
    );
    Some(&file.path)
}

/// Logs when a program fails to translate and has a replacement without an `.interface` file.
pub fn untranslated(hash: &str, stage: &str) {
    let Some(file) = file(hash, stage) else {
        return;
    };
    if file.interface.is_some() {
        return;
    }
    UNTRANSLATED.fetch_add(1, Relaxed);
    tracing::warn!(
        hash,
        stage,
        file = %file.path.display(),
        "shader replacement not used: the program does not translate and has no .interface file beside it"
    );
}

/// Constructs a `HostShader` interface for a program that failed to translate,
/// from its console `NativeProgram` layout and its `<hash>.<stage>.interface` file.
fn build_without_translation(native: &NativeProgram, iface: &Interface) -> Result<HostShader, String> {
    if victory_shader::spill::is_spilled(native) {
        return Err("the program does not translate and has a spilled user-data table".to_owned());
    }
    let mut host = HostShader {
        stage: native.stage,
        dxil: Vec::new(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
        ray_queries: RayQueries::default(),
    };
    for p in &native.layout {
        match p.root {
            RootType::Constants | RootType::Table => {
                for dword in 0..p.sgprs.max(1) {
                    let index = u32::from(p.user_data) + dword;
                    if !host.user_data.iter().any(|u| u.index == index) {
                        host.user_data.push(UserData {
                            index,
                            slot: p.slot,
                            root: p.root,
                            dword,
                        });
                    }
                }
            }
            RootType::Descriptor => {
                let kinds: Vec<ResourceType> = native
                    .used
                    .iter()
                    .filter(|u| u.slot == p.slot && u.root == p.root)
                    .map(|u| u.kind)
                    .collect();
                let list = match kinds.first() {
                    Some(ResourceType::Cbv) => &mut host.root_cbvs,
                    Some(ResourceType::Srv) => &mut host.root_srvs,
                    Some(ResourceType::Uav) => &mut host.root_uavs,
                    _ => {
                        return Err(format!(
                            "root descriptor parameter {} is read as {kinds:?}",
                            p.slot
                        ));
                    }
                };
                if !list.contains(&p.slot) {
                    list.push(p.slot);
                }
            }
            RootType::ImmediateSampler | RootType::ResourceHeap | RootType::SamplerHeap => {}
            RootType::Other(n) => return Err(format!("unsupported layout parameter kind {n}")),
        }
    }
    if iface.strides && !host.root_srvs.contains(&SLOT_STRIDES) {
        host.root_srvs.push(SLOT_STRIDES);
    }
    if iface.table_strides && !host.root_srvs.contains(&SLOT_TABLE_STRIDES) {
        host.root_srvs.push(SLOT_TABLE_STRIDES);
    }
    if iface.view_addresses && !host.root_srvs.contains(&SLOT_VIEW_ADDRESSES) {
        host.root_srvs.push(SLOT_VIEW_ADDRESSES);
    }
    if iface.memory {
        if !host.root_srvs.contains(&SLOT_MEMORY) {
            host.root_srvs.push(SLOT_MEMORY);
        }
        if !host.root_uavs.contains(&SLOT_FAULTS) {
            host.root_uavs.push(SLOT_FAULTS);
        }
    }
    let push_user = |users: &mut Vec<UserData>, u: UserData| -> Result<(), String> {
        if users.iter().any(|existing| existing.index == u.index) {
            return Err(format!("user-data dword {} declared twice", u.index));
        }
        users.push(u);
        Ok(())
    };
    for &directive in &iface.users {
        match directive {
            UserDirective::MemoryBase { index } => push_user(
                &mut host.user_data,
                UserData { index, slot: 0, root: RootType::Other(USER_MEMORY_BASE), dword: 0 },
            )?,
            UserDirective::PixelMask { index } => push_user(
                &mut host.user_data,
                UserData { index, slot: 0, root: RootType::Other(USER_PIXEL_MASK), dword: 0 },
            )?,
            UserDirective::DispatchThreadsX { index, group_width } => push_user(
                &mut host.user_data,
                UserData {
                    index,
                    slot: 0,
                    root: RootType::Other(USER_DISPATCH_THREADS_X),
                    dword: group_width,
                },
            )?,
            UserDirective::ViewBias { index, slot } => push_user(
                &mut host.user_data,
                UserData { index, slot, root: RootType::Other(USER_VIEW_BIAS), dword: 0 },
            )?,
            UserDirective::ViewAddress { index, slot, dword } => {
                push_user(
                    &mut host.user_data,
                    UserData { index, slot, root: RootType::Other(USER_VIEW_ADDRESS), dword },
                )?;
                push_user(
                    &mut host.user_data,
                    UserData { index: index + 1, slot, root: RootType::Other(USER_VIEW_ADDRESS + 1), dword },
                )?;
            }
            UserDirective::RootAddress { index, slot } => {
                push_user(
                    &mut host.user_data,
                    UserData { index, slot, root: RootType::Other(USER_ROOT_ADDRESS), dword: 0 },
                )?;
                push_user(
                    &mut host.user_data,
                    UserData { index: index + 1, slot, root: RootType::Other(USER_ROOT_ADDRESS + 1), dword: 0 },
                )?;
            }
        }
    }
    for &(words, compare) in &iface.samplers {
        let mut s = StaticSampler::from_words(words);
        if compare {
            s.filter |= 0x80;
        }
        host.samplers.push(words);
        host.static_samplers.push(s);
    }
    host.user_data.sort_by_key(|u| u.index);
    Ok(host)
}

/// Builds a replacement's `HostShader` interface when the title program does not
/// translate and a `<hash>.<stage>.interface` file is present beside its `.dxil`.
pub fn without_translation(hash: &str, stage: &str, native: &NativeProgram) -> Option<HostShader> {
    let file = file(hash, stage)?;
    let iface = file.interface.as_ref()?;
    match build_without_translation(native, iface) {
        Ok(host) => {
            WITHOUT.fetch_add(1, Relaxed);
            tracing::info!(
                hash,
                stage,
                file = %file.path.display(),
                interface = %format_interface(&host),
                "shader does not translate: replacement interface built from console layout and .interface"
            );
            Some(host)
        }
        Err(why) => {
            REFUSED.fetch_add(1, Relaxed);
            tracing::warn!(
                hash,
                stage,
                file = %file.path.display(),
                "shader replacement refused: {why}"
            );
            None
        }
    }
}

/// Whether the applied replacement for `hash` declared `heap` in its `.views` file.
#[allow(dead_code)]
pub fn heap_structures(hash: &str) -> bool {
    HEAP.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|h| h == hash)
}

/// Counts since startup: `[replaced, without_translation, refused, untranslated]`.
pub fn counts() -> [u64; 4] {
    [
        REPLACED.load(Relaxed),
        WITHOUT.load(Relaxed),
        REFUSED.load(Relaxed),
        UNTRANSLATED.load(Relaxed),
    ]
}

/// Logs a one-line summary when any replacement activity occurred.
#[cfg(windows)]
pub(crate) fn report_line() {
    let [replaced, without_translation, refused, untranslated] = counts();
    if replaced == 0 && refused == 0 && untranslated == 0 {
        return;
    }
    tracing::info!(
        replaced,
        without_translation,
        refused,
        untranslated,
        "shader replacements: {replaced} applied ({without_translation} without translation), {refused} refused, {untranslated} untranslated"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_shader::native::{RootParam, StageIo, UsedResource};

    fn test_host_shader() -> HostShader {
        HostShader {
            stage: HwStage::Cs,
            dxil: Vec::new(),
            user_data: vec![UserData {
                index: 0,
                slot: 0,
                root: RootType::Table,
                dword: 0,
            }],
            samplers: vec![[0; 4]],
            static_samplers: vec![StaticSampler {
                filter: 0,
                address: [0; 3],
                mip_lod_bias: 0.0,
                max_anisotropy: 1,
                comparison: 0,
                border: 0,
                min_lod: 0.0,
                max_lod: f32::MAX,
            }],
            root_cbvs: vec![2],
            root_srvs: vec![3, SLOT_TLAS_BASE],
            root_uavs: vec![4],
            root_indexed_views: Vec::new(),
            ray_queries: RayQueries::default(),
        }
    }

    #[test]
    fn key_requires_16_lowercase_hex_and_known_stage() {
        assert_eq!(
            key("0123456789abcdef.compute.dxil", ".dxil"),
            Some(("0123456789abcdef".to_owned(), "compute", ShaderKind::Compute))
        );
        assert_eq!(
            key("0123456789abcdef.pixel.views", ".views"),
            Some(("0123456789abcdef".to_owned(), "pixel", ShaderKind::Pixel))
        );
        assert_eq!(key("0123456789ABCDEF.compute.dxil", ".dxil"), None);
        assert_eq!(key("0123456789abcde.compute.dxil", ".dxil"), None);
        assert_eq!(key("0123456789abcdef.hull.dxil", ".dxil"), None);
    }

    #[test]
    fn native_shader_list_parses_whitespace_and_commas() {
        let parsed = parse_native_shaders("0873F80DD84A3C5C, 32ed072b9f845048;\n0aa7934094794dbf");
        assert!(parsed.contains("0873f80dd84a3c5c"));
        assert!(parsed.contains("32ed072b9f845048"));
        assert!(parsed.contains("0aa7934094794dbf"));
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn declared_validates_psv0_bindings_against_host_root_signature() {
        let host = test_host_shader();
        assert!(declared(&host, Binding { kind: 2, space: USER_DATA_SPACE, lower: 0, upper: 0, structure: false }));
        assert!(declared(&host, Binding { kind: 2, space: ROOT_CBV_SPACE, lower: 2, upper: 2, structure: false }));
        assert!(declared(&host, Binding { kind: 4, space: ROOT_CBV_SPACE, lower: 3, upper: 3, structure: false }));
        assert!(declared(&host, Binding {
            kind: 4,
            space: ROOT_CBV_SPACE,
            lower: u32::from(SLOT_TLAS_BASE),
            upper: u32::from(SLOT_TLAS_BASE),
            structure: true,
        }));
        assert!(declared(&host, Binding { kind: 7, space: ROOT_CBV_SPACE, lower: 4, upper: 4, structure: false }));
        assert!(declared(&host, Binding { kind: 1, space: SAMPLER_SPACE, lower: 0, upper: 0, structure: false }));

        // Mismatched structure flag, undeclared slot, or out-of-range array must fail.
        assert!(!declared(&host, Binding { kind: 4, space: ROOT_CBV_SPACE, lower: 3, upper: 3, structure: true }));
        assert!(!declared(&host, Binding { kind: 7, space: ROOT_CBV_SPACE, lower: 5, upper: 5, structure: false }));
        assert!(!declared(&host, Binding { kind: 4, space: ROOT_CBV_SPACE, lower: 0, upper: u32::MAX, structure: false }));
    }

    #[test]
    fn parses_psv0_resource_records() {
        let mut psv = Vec::new();
        psv.extend(24u32.to_le_bytes()); // RuntimeInfo0 size
        psv.extend([0u8; 24]);
        psv.extend(2u32.to_le_bytes()); // resource count
        psv.extend(24u32.to_le_bytes()); // v1 stride
        // record 0: raw SRV t3 space1
        psv.extend(4u32.to_le_bytes());
        psv.extend(ROOT_CBV_SPACE.to_le_bytes());
        psv.extend(3u32.to_le_bytes());
        psv.extend(3u32.to_le_bytes());
        psv.extend(12u32.to_le_bytes()); // raw buffer kind
        psv.extend(0u32.to_le_bytes());
        // record 1: RTAS t230 space1
        psv.extend(4u32.to_le_bytes());
        psv.extend(ROOT_CBV_SPACE.to_le_bytes());
        psv.extend(u32::from(SLOT_TLAS_BASE).to_le_bytes());
        psv.extend(u32::from(SLOT_TLAS_BASE).to_le_bytes());
        psv.extend(KIND_STRUCTURE.to_le_bytes());
        psv.extend(0u32.to_le_bytes());

        let parsed = bindings_from_psv0(&psv).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(!parsed[0].structure);
        assert!(parsed[1].structure);
        assert_eq!(parsed[1].lower, u32::from(SLOT_TLAS_BASE));
    }

    #[test]
    fn views_parser_handles_valid_and_invalid_declarations() {
        let (views, heap) = parse_views("# comment\n0 1 24 # primary TLAS\n1 2 0\nheap\n").unwrap();
        assert!(heap);
        assert_eq!(
            views,
            vec![
                View { k: 0, slot: 1, dword: 24 },
                View { k: 1, slot: 2, dword: 0 },
            ]
        );
        // Heap-only declaration is valid.
        let (views, heap) = parse_views("heap\n").unwrap();
        assert!(views.is_empty() && heap);

        // Reject empty, unaligned dword, duplicate k, and out-of-range k.
        assert!(parse_views("# nothing\n").is_err());
        assert!(parse_views("0 1 12\n").is_err());
        assert!(parse_views("0 1 8\n0 1 16\n").is_err());
        assert!(parse_views(&format!("{} 1 0\n", RTAS_VIEWS)).is_err());
    }

    #[test]
    fn with_views_binds_tlas_slots_and_rejects_conflicts() {
        let mut host = test_host_shader();
        host.root_srvs = vec![3];
        let views = vec![View { k: 0, slot: 1, dword: 24 }];
        let extended = with_views(&host, &views, true).unwrap();
        assert!(extended.root_srvs.contains(&SLOT_TLAS_BASE));
        assert!(extended.root_srvs.contains(&SLOT_EMPTY_TLAS));
        assert_eq!(extended.ray_queries.tlas_srvs, vec![(SLOT_TLAS_BASE, 1, 24)]);
        assert_eq!(extended.ray_queries.lifted(), 1);

        // Identical declaration passes; conflicting (slot, dword) fails.
        assert!(with_views(&extended, &views, false).is_ok());
        assert!(with_views(&extended, &[View { k: 0, slot: 1, dword: 32 }], false).is_err());
    }

    #[test]
    fn interface_parser_and_without_translation_build_host_shader() {
        let text = "\
            # untranslated compute interface\n\
            strides\n\
            table-strides\n\
            view-addresses\n\
            memory\n\
            user 8 memory-base\n\
            user 9 view-bias 2\n\
            user 10 view-address 1 16\n\
            sampler 0 00000000 00c00000 18500000 00000000\n\
            sampler 1 00003092 00c00000 18500000 00000000 compare\n\
        ";
        let iface = parse_interface(text).unwrap();
        assert!(iface.strides && iface.table_strides && iface.view_addresses && iface.memory);
        assert_eq!(iface.samplers.len(), 2);
        assert!(!iface.samplers[0].1 && iface.samplers[1].1);

        // Non-sequential sampler index must fail.
        assert!(parse_interface("sampler 1 0 0 0 0\n").is_err());

        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 16,
            layout: vec![
                RootParam {
                    slot: 0,
                    user_data: 0,
                    sgprs: 2,
                    root: RootType::Constants,
                    table_offset_dwords: 0,
                    base_register: 0,
                },
                RootParam {
                    slot: 1,
                    user_data: 4,
                    sgprs: 1,
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    base_register: 0,
                },
                RootParam {
                    slot: 2,
                    user_data: 5,
                    sgprs: 2,
                    root: RootType::Descriptor,
                    table_offset_dwords: 0,
                    base_register: 0,
                },
            ],
            used: vec![UsedResource {
                slot: 2,
                root: RootType::Descriptor,
                kind: ResourceType::Uav,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 5,
            }],
            io: StageIo::None,
            code: Vec::new(),
        };
        let host = build_without_translation(&native, &iface).unwrap();
        assert_eq!(host.root_uavs, vec![2, SLOT_FAULTS]);
        assert!(host.root_srvs.contains(&SLOT_STRIDES));
        assert!(host.root_srvs.contains(&SLOT_TABLE_STRIDES));
        assert!(host.root_srvs.contains(&SLOT_VIEW_ADDRESSES));
        assert!(host.root_srvs.contains(&SLOT_MEMORY));
        assert_eq!(host.static_samplers.len(), 2);
        assert_ne!(host.static_samplers[1].filter & 0x80, 0);
        assert!(host.user_data.iter().any(|u| u.index == 8 && u.root == RootType::Other(USER_MEMORY_BASE)));
        assert!(host.user_data.iter().any(|u| u.index == 11 && u.root == RootType::Other(USER_VIEW_ADDRESS + 1)));

        // Duplicate user-data index conflicts with layout slot 0 (dword 0).
        let dup = parse_interface("user 0 memory-base\n").unwrap();
        assert!(build_without_translation(&native, &dup).is_err());
    }
}

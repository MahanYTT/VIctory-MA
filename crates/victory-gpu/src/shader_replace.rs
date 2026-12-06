//! Opt-in external compiled shader replacements loaded at runtime from
//! `VICTORY_SHADER_REPLACE` or `<exe_dir>\shader-replace` (never committed
//! into the repository).
//!
//! Files are named `<16-hex-hash>.<vertex|pixel|compute|mesh>.dxil`. Only the
//! DXIL container bytes of a translated shader are swapped after `shader_cache`
//! returns (so the cache never stores replacement bytes), and only after
//! verifying the container parses, carries no `RTS0` root signature, matches
//! the translated stage, and declares a subset of the bindings present in
//! `HostShader`'s root signature against `PSV0`. Missing folders are a silent
//! no-op; `VICTORY_SHADER_REPLACE=0` disables replacements cleanly; and
//! `VICTORY_NATIVE_SHADERS` lists hashes to keep translated.

#![cfg(windows)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use victory_shader::emit::{
    HostShader, ROOT_CBV_SPACE, SAMPLER_SPACE, SLOT_TLAS_BASE, SLOT_TLAS_MAX, USER_DATA_SPACE,
    container_digest,
};
use victory_shader::{Container, DxilProgram, FourCC, HwStage, ShaderKind};

const STAGES: [(&str, ShaderKind); 4] = [
    ("vertex", ShaderKind::Vertex),
    ("pixel", ShaderKind::Pixel),
    ("compute", ShaderKind::Compute),
    ("mesh", ShaderKind::Mesh),
];

/// DXIL resource kind for `RaytracingAccelerationStructure` in PSV0 v1+ records.
const KIND_STRUCTURE: u32 = 16;

/// Maps a translated stage to the filename stage suffix used by `shader-replace`.
pub(crate) fn stage_name(stage: HwStage) -> Option<&'static str> {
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

struct File {
    path: PathBuf,
    bytes: Vec<u8>,
    bindings: Vec<Binding>,
}

static FOLDER: OnceLock<HashMap<(String, &'static str), File>> = OnceLock::new();
static REPLACED: AtomicU64 = AtomicU64::new(0);

fn switched_off() -> bool {
    std::env::var("VICTORY_SHADER_REPLACE")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "none"))
}

fn folder() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("VICTORY_SHADER_REPLACE") {
        let path = PathBuf::from(dir);
        return path.is_dir().then_some(path);
    }
    let exe = std::env::current_exe().ok()?;
    let at = exe.parent().unwrap_or(Path::new("."));
    [Some(at), at.parent().and_then(Path::parent)]
        .into_iter()
        .flatten()
        .map(|d| d.join("shader-replace"))
        .find(|d| d.is_dir())
}

fn parse_native_shaders(raw: &str) -> HashSet<String> {
    raw.split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn files() -> &'static HashMap<(String, &'static str), File> {
    FOLDER.get_or_init(|| {
        if switched_off() {
            tracing::info!(
                "shader replacements: off (VICTORY_SHADER_REPLACE=0), every shader uses translator output"
            );
            return HashMap::new();
        }
        let Some(dir) = folder() else {
            return HashMap::new();
        };
        read_dir(&dir)
    })
}

fn read_dir(dir: &Path) -> HashMap<(String, &'static str), File> {
    let mut files = HashMap::new();
    let mut refused = 0u64;
    let native = parse_native_shaders(&std::env::var("VICTORY_NATIVE_SHADERS").unwrap_or_default());
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(folder = %dir.display(), %error, "shader replacements: folder unreadable");
            return files;
        }
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dxil")))
        .collect();
    paths.retain(|path| {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        !name
            .split_once('.')
            .is_some_and(|(hash, _)| native.contains(&hash.to_ascii_lowercase()))
    });
    paths.sort();
    for path in paths {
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
    if !files.is_empty() || refused > 0 {
        tracing::info!(
            folder = %dir.display(),
            usable = files.len(),
            refused,
            "shader replacements loaded"
        );
    }
    files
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
    if bytes[4..20] != digest {
        bytes[4..20].copy_from_slice(&digest);
    }
    Ok((
        (hash, stage),
        File {
            path: path.to_owned(),
            bytes,
            bindings,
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
    (SLOT_TLAS_BASE..=SLOT_TLAS_MAX).contains(&reg)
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
    if b.upper < b.lower || b.upper - b.lower > 256 {
        return false;
    }
    (b.lower..=b.upper).all(|reg| declared_register(host, b, reg))
}

/// Replaces `host.dxil` with a validated `<hash>.<stage>.dxil` override if present
/// and its PSV0 bindings fit within `host`'s declared root signature. Returns `true`
/// when replaced.
pub(crate) fn apply(hash: &str, host: &mut HostShader) -> bool {
    let Some(stage) = stage_name(host.stage) else {
        return false;
    };
    let Some(file) = files().get(&(hash.to_owned(), stage)) else {
        return false;
    };
    if let Some(bad) = file.bindings.iter().copied().find(|b| !declared(host, *b)) {
        tracing::warn!(
            hash,
            stage,
            file = %file.path.display(),
            binding = %bad,
            "shader replacement binding is not declared by host root signature; translator output kept"
        );
        return false;
    }
    host.dxil = file.bytes.clone();
    let count = REPLACED.fetch_add(1, Relaxed) + 1;
    tracing::info!(
        hash,
        stage,
        file = %file.path.display(),
        count,
        "shader replacement applied"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_shader::RootType;
    use victory_shader::emit::{RayQueries, StaticSampler, UserData};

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
}

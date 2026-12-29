//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator
//! that translated it (the BLAKE3 of its sources and settings, [`build`]),
//! and by the rules by hash that apply to the container's program
//! (`victory_shader::emit::rules_for`), so a changed translator never serves
//! an old translation, one that did not change keeps its translations
//! through a rebuild, and a rule by hash edited, added or removed translates
//! again only the programs it applies to. The screen effects the screen effect
//! options leave out of a program are part of its key too, and only of the
//! keys of the programs they change ([`postfx_key`]). Entries go through
//! `victory-pipeline`'s content-addressed cache, which writes them
//! atomically. An unreadable entry is translated again, and a failed
//! write leaves the translation usable by its caller.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use victory_pipeline::{Cache, CacheKey};
use victory_shader::emit::{HostShader, StaticSampler, Strips, UserData};
use victory_shader::resource::RootIndexedView;
use victory_shader::{HwStage, RootType};

static CACHE: ShaderCache = ShaderCache::new();

struct ShaderCache {
    disk: OnceLock<Cache>,
    hits: AtomicU64,
    misses: AtomicU64,
    store_failures: AtomicU64,
    warn_open: Once,
    warn_write: Once,
}

impl ShaderCache {
    const fn new() -> Self {
        Self {
            disk: OnceLock::new(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            store_failures: AtomicU64::new(0),
            warn_open: Once::new(),
            warn_write: Once::new(),
        }
    }

    fn open(&self, dir: PathBuf) {
        match Cache::open(dir) {
            Ok(cache) => {
                let _ = self.disk.set(cache);
            }
            Err(e) => self.warn_open.call_once(|| {
                self.store_failures.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    error = %e,
                    "shader cache: cannot be opened, every shader is translated afresh"
                );
            }),
        }
    }
}

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    CACHE.open(dir);
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (
        CACHE.hits.load(Ordering::Relaxed),
        CACHE.misses.load(Ordering::Relaxed),
    )
}

/// Failed shader publications since startup, plus one if a requested cache
/// could not be opened. Running without requesting a cache is not a failure.
pub fn store_failures() -> u64 {
    CACHE.store_failures.load(Ordering::Relaxed)
}

/// Resolve the same adapter, wave width and heap limits as Play before
/// computing any persistent shader keys, including for Fast preparation.
fn cache_hardware() -> Result<&'static crate::host::Host, &'static str> {
    let host = crate::host::offline_host()?;
    crate::descriptor::host::probe_view_limit();
    Ok(host)
}

/// Fast skips pipeline checks but still needs the hardware translation settings.
pub fn prepare_host_for_cache() -> Result<(), &'static str> {
    cache_hardware()?;
    let _ = build();
    Ok(())
}

// Offline preparation owns the process. Only a successful software device
// selection isolates later cache lookups. The environment alone is not
// sufficient since Fast and Play always use hardware.
static OFFLINE_WARP: OnceLock<()> = OnceLock::new();

pub(crate) fn offline_warp() -> bool {
    OFFLINE_WARP.get().is_some()
}

/// Offline pipeline compilation must use the same adapter and translation
/// settings as gameplay, including on hybrid laptops. WARP remains an
/// explicit option for offline validation only.
pub fn pipeline_host() -> Result<victory_shader::emit::host::Host, String> {
    if std::env::var_os("VICTORY_WARP").is_some_and(|v| v == "1") {
        let device = victory_shader::emit::host::Host::new()?;
        let _ = OFFLINE_WARP.set(());
        return Ok(device);
    }
    let host = cache_hardware()?;
    // SAFETY: the offline creator synchronously submits the supplied
    // descriptor to its own device, just like the runtime creator.
    Ok(unsafe {
        victory_shader::emit::host::Host::with_creator(
            host.device.clone(),
            crate::pipeline::host::compiler_guard::offline,
        )
    })
}

/// Translates `container` through the disk shader cache using the exact same
/// cache key as `victory run`.
pub fn warm_container(container: &[u8]) -> Result<HostShader, String> {
    let hex = blake3::hash(container).to_hex();
    let mut cached_strips: Option<Strips> = None;
    let is_replacement = use_replacement_abi(
        None,
        |stage| crate::shader_replace::has(&hex[..16], stage),
        || {
            let c = victory_shader::Container::parse(container).ok()?;
            let programs =
                victory_shader::native_programs(c.part(victory_shader::FourCC::DXIL)?.data).ok()?;
            programs.iter().find_map(|p| crate::shader_replace::stage_name(p.stage))
        },
        || cached_strips.get_or_insert_with(|| postfx_strips(container)).any(),
    );
    let strips = cached_strips.unwrap_or_else(|| postfx_strips(container));
    if is_replacement {
        let translate = |c: &[u8]| {
            victory_shader::emit::with_promote_cbvs_disabled(|| victory_shader::emit::translate(c))
                .map_err(|e| e.to_string())
        };
        translation_with_strips(container, Variant::BaseUnpromoted, strips, false, translate)
    } else {
        let translate = |c: &[u8]| victory_shader::emit::translate(c).map_err(|e| e.to_string());
        translation_with_strips(container, Variant::Base, strips, false, translate)
    }
}

/// Replacement code expects the original unpromoted bindings. A stripped
/// program keeps the translated code and its ordinary ABI in both paths.
pub(crate) fn replacement_abi(container: &[u8], hash: &str, stage: Option<&str>) -> bool {
    use_replacement_abi(
        stage,
        |stage| crate::shader_replace::has(hash, stage),
        || {
            let c = victory_shader::Container::parse(container).ok()?;
            let programs = victory_shader::native_programs(c.part(victory_shader::FourCC::DXIL)?.data).ok()?;
            programs.iter().find_map(|p| crate::shader_replace::stage_name(p.stage))
        },
        || postfx_strips(container).any(),
    )
}

fn use_replacement_abi(
    stage: Option<&str>,
    has: impl Fn(&str) -> bool,
    discover: impl FnOnce() -> Option<&'static str>,
    stripped: impl FnOnce() -> bool,
) -> bool {
    // Offline discovery has no stage. Decode native programs only for
    // candidate hashes, then verify the actual stage just as gameplay does.
    let stage = stage.or_else(|| {
        if ["vertex", "pixel", "compute", "mesh"].into_iter().any(&has) {
            discover()
        } else {
            None
        }
    });
    stage.is_some_and(has) && !stripped()
}

/// Shaders found in the disk cache and newly translated during this process.
pub fn stats() -> (u64, u64) {
    counts()
}

/// What identifies this translator: the BLAKE3 of its sources
/// (`victory_shader::sources`: the rules by hash are not among them, each
/// program's key takes its own, [`translation_key`]), of this file (the entries' encoding), of
/// the package version, and of the translation settings it runs with (the loop limit, the view heap's null slot and the
/// end of the title's slots there, the clean-up passes, and every
/// `VICTORY_` switch a translation reads, `victory_shader::SWITCHES`).
/// Feeds a Rust source file into `hash` with comments (`//...`, `/*...*/`) and
/// inconsequential whitespace stripped so comment-only edits never invalidate
/// the translated shader cache.
fn hash_source_normalized(hash: &mut blake3::Hasher, source: &str) {
    #[inline]
    fn push_token(
        tok: &[u8],
        emitted: &mut bool,
        pending_space: &mut bool,
        emit: &mut impl FnMut(&[u8]),
    ) {
        if *pending_space {
            emit(b" ");
            *pending_space = false;
        }
        emit(tok);
        *emitted = true;
    }

    fn scan_normalized(bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        let mut emitted = false;
        let mut pending_space = false;
        let mut i = 0;
        let mut in_str = false;
        let mut in_char = false;
        let mut block_depth = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if block_depth > 0 {
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    block_depth += 1;
                    i += 2;
                } else if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    block_depth -= 1;
                    i += 2;
                    if block_depth == 0 && emitted {
                        pending_space = true;
                    }
                } else {
                    i += 1;
                }
                continue;
            }
            if in_str {
                if b == b'\\' && i + 1 < bytes.len() {
                    push_token(&bytes[i..i + 2], &mut emitted, &mut pending_space, &mut emit);
                    i += 2;
                    continue;
                }
                push_token(&bytes[i..i + 1], &mut emitted, &mut pending_space, &mut emit);
                if b == b'"' {
                    in_str = false;
                }
                i += 1;
                continue;
            }
            if in_char {
                if b == b'\\' && i + 1 < bytes.len() {
                    push_token(&bytes[i..i + 2], &mut emitted, &mut pending_space, &mut emit);
                    i += 2;
                    continue;
                }
                push_token(&bytes[i..i + 1], &mut emitted, &mut pending_space, &mut emit);
                if b == b'\'' {
                    in_char = false;
                }
                i += 1;
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                block_depth = 1;
                i += 2;
                continue;
            }
            if b.is_ascii_whitespace() {
                if emitted {
                    pending_space = true;
                }
                i += 1;
                continue;
            }
            if b == b'"' {
                in_str = true;
                push_token(b"\"", &mut emitted, &mut pending_space, &mut emit);
                i += 1;
                continue;
            }
            if b == b'\'' && i + 2 < bytes.len() && (bytes[i + 1] == b'\\' || bytes[i + 2] == b'\'') {
                in_char = true;
                push_token(b"'", &mut emitted, &mut pending_space, &mut emit);
                i += 1;
                continue;
            }
            let start = i;
            i += 1;
            while i < bytes.len() {
                let c = bytes[i];
                if c.is_ascii_whitespace() || c == b'/' || c == b'"' || c == b'\'' {
                    break;
                }
                i += 1;
            }
            push_token(&bytes[start..i], &mut emitted, &mut pending_space, &mut emit);
        }
    }

    let bytes = source.as_bytes();
    let mut total = 0u64;
    scan_normalized(bytes, |chunk| total += chunk.len() as u64);
    hash.update(&total.to_le_bytes());

    let mut buf = [0u8; 4096];
    let mut len = 0usize;
    scan_normalized(bytes, |mut rest| {
        while !rest.is_empty() {
            let room = buf.len() - len;
            let take = rest.len().min(room);
            buf[len..len + take].copy_from_slice(&rest[..take]);
            len += take;
            rest = &rest[take..];
            if len == buf.len() {
                hash.update(&buf);
                len = 0;
            }
        }
    });
    if len > 0 {
        hash.update(&buf[..len]);
    }
}

// Shared by the translation cache and the warm pipeline manifest.
// Include the *effective* kill policy, which varies by Radeon generation
// even when the environment is identical (radeon-port 48f5910).
pub(crate) fn hash_amd_settings(hash: &mut blake3::Hasher) {
    if victory_shader::emit::host_is_amd() {
        hash.update(b"amd");
        // RDNA 2 needs per-lane descriptor indices in one additional program,
        // even if a kill-policy override makes both generations look identical.
        hash.update(&[victory_shader::emit::host_is_rdna2() as u8]);
        if let Some(value) = victory_shader::emit::kills_go_on_key() {
            hash.update(b"VICTORY_KILLS_GO_ON=");
            hash.update(value.as_bytes());
            hash.update(&[0]);
        }
    }
}

fn build() -> &'static [u8; 32] {
    static BUILD: OnceLock<[u8; 32]> = OnceLock::new();
    BUILD.get_or_init(|| {
        let limit = victory_shader::emit::loop_limit();
        if limit != victory_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::info!(
                limit,
                "VICTORY_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut hash = blake3::Hasher::new();
        for source in victory_shader::sources().iter().copied().chain([include_str!("shader_cache.rs")]) {
            hash_source_normalized(&mut hash, source);
        }
        hash.update(&limit.to_le_bytes());
        // So are the view heap's null slot (it differs by host GPU) and the
        // null slot that ends the title's slots there (it follows from the
        // host's own regions, `descriptor/host.rs`): a translation cached
        // with another clamp must not be served.
        crate::descriptor::host::probe_view_limit();
        hash.update(&victory_shader::emit::view_heap_limit().to_le_bytes());
        hash.update(&victory_shader::emit::view_title_limit().to_le_bytes());
        // And whether the host runs waves of 32 (wave64 programs are made
        // for them then) plus its reported max wave size for wave-bound folds:
        // known once the host is made, as it is now.
        hash.update(&[u8::from(victory_shader::emit::host_uses_wave32())]);
        hash.update(&victory_shader::emit::host_max_wave().to_le_bytes());
        hash.update(&victory_shader::emit::host_float_bits().to_le_bytes());
        hash_amd_settings(&mut hash);
        // And whether the host is NVIDIA's, whose graphics stages read user
        // data at rows the driver cannot know (`victory_shader::emit::USER_ZERO`),
        // plus native NVAPI op98 RT triangle-vertex fetch qualification.
        crate::nvapi::qualify_rt_positions();
        hash.update(&[u8::from(victory_shader::emit::host_nvidia())]);
        hash.update(&[u8::from(victory_shader::emit::sites::nvapi_op98())]);
        // So are the switches a translation reads: without them here a
        // run with a translator switch set is served the translations an
        // earlier run of the same executable cached with the switch unset.
        for name in victory_shader::SWITCHES {
            hash.update(name.as_bytes());
            hash.update(b"=");
            if let Some(value) = std::env::var_os(name) {
                hash.update(value.as_encoded_bytes());
            }
            hash.update(&[0]);
        }
        // And which clean-up passes ran over the translated code.
        hash.update(&victory_shader::emit::shader_opt().to_le_bytes());
        *hash.finalize().as_bytes()
    })
}

/// What goes into [`build`], formatted for pack metadata so a native pack built
/// under different hardware or translator settings is detected cleanly.
#[cfg(feature = "packmaker")]
pub(crate) fn settings() -> String {
    use std::fmt::Write;
    let mut sources = blake3::Hasher::new();
    for source in victory_shader::sources().iter().copied().chain([include_str!("shader_cache.rs")]) {
        hash_source_normalized(&mut sources, source);
    }
    crate::descriptor::host::probe_view_limit();
    let mut out = format!(
        "sources {} loops {} views {}/{} wave32 {} most {} float {:#x} amd {} nvidia {} passes {:#x}",
        &sources.finalize().to_hex()[..8],
        victory_shader::emit::loop_limit(),
        victory_shader::emit::view_heap_limit(),
        victory_shader::emit::view_title_limit(),
        victory_shader::emit::host_uses_wave32(),
        victory_shader::emit::host_max_wave(),
        victory_shader::emit::host_float_bits(),
        victory_shader::emit::host_is_amd(),
        victory_shader::emit::host_nvidia(),
        victory_shader::emit::shader_opt(),
    );
    for name in victory_shader::SWITCHES {
        if let Some(value) = std::env::var_os(name) {
            let _ = write!(out, " {name}={}", value.to_string_lossy());
        }
    }
    out
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| victory_shader::emit::translate(c).map_err(|e| e.to_string());
    translation(container, Variant::Base, translate)
}

/// Stock-interface translation (`VICTORY_PROMOTE_CBVS`, `VICTORY_PROMOTE_SRVS`, and
/// `VICTORY_PACKED_SHIFTS` disabled) cached separately for hand-written HLSL
/// replacements and 64-DWORD root-signature fallback pipelines.
pub(crate) fn host_shader_unpromoted(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| {
        victory_shader::emit::with_promote_cbvs_disabled(|| victory_shader::emit::translate(c))
            .map_err(|e| e.to_string())
    };
    translation(container, Variant::BaseUnpromoted, translate)
}

/// The quad mask variant of a pixel program's translation
/// (`victory_shader::emit::translate_quad_masked`), from the cache when there
/// is one: an entry of its own, beside the program's translation.
pub(crate) fn host_shader_quad_masked(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| victory_shader::emit::translate_quad_masked(c).map_err(|e| e.to_string());
    translation(container, Variant::Quad, translate)
}

/// Retain the per-pixel coverage test even when promotions were the
/// reason the masked graphics pipeline exceeded the device root limit.
/// Never share cache entries with the normal or promoted mask variants.
pub(crate) fn host_shader_quad_unpromoted(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| {
        victory_shader::emit::with_promote_cbvs_disabled(|| victory_shader::emit::translate_quad_masked(c))
            .map_err(|e| e.to_string())
    };
    translation(container, Variant::QuadUnpromoted, translate)
}

#[derive(Clone, Copy)]
enum Variant {
    Base,
    Quad,
    BaseUnpromoted,
    QuadUnpromoted,
}

impl Variant {
    const fn index(self) -> usize {
        match self {
            Variant::Base => 0,
            Variant::Quad => 1,
            Variant::BaseUnpromoted => 2,
            Variant::QuadUnpromoted => 3,
        }
    }
}

fn variant_id(variant: Variant) -> &'static str {
    match variant {
        Variant::Base => "shader.dxil",
        Variant::Quad => "shader-quad-mask.dxil",
        Variant::BaseUnpromoted => "shader-replace-base.dxil",
        Variant::QuadUnpromoted => "shader-quad-mask-lean.dxil",
    }
}

struct Prefix {
    bytes: [u8; 96],
    len: u8,
}

/// Pre-serialized key prefixes for `(Variant, diagnostics)`. Avoids cloning a
/// ~1.9 KB `blake3::Hasher` (with its 54-entry `cv_stack`) on every lookup.
fn prefix_hasher(variant: Variant, diagnostics: bool) -> blake3::Hasher {
    static PREFIXES: OnceLock<[[Prefix; 2]; 4]> = OnceLock::new();
    let table = PREFIXES.get_or_init(|| {
        let b = build();
        let wave32 = u8::from(victory_shader::emit::host_uses_wave32());
        let make = |id: &str, diag: u8| {
            let mut bytes = [0u8; 96];
            debug_assert!(id.len() + 39 <= bytes.len());
            let mut n = 0usize;
            bytes[n..n + id.len()].copy_from_slice(id.as_bytes());
            n += id.len();
            bytes[n] = 0;
            n += 1;
            bytes[n..n + 4].copy_from_slice(&2u32.to_le_bytes());
            n += 4;
            bytes[n..n + 32].copy_from_slice(b);
            n += 32;
            bytes[n] = wave32;
            bytes[n + 1] = diag;
            n += 2;
            Prefix { bytes, len: n as u8 }
        };
        [
            [make(variant_id(Variant::Base), 0), make(variant_id(Variant::Base), 1)],
            [make(variant_id(Variant::Quad), 0), make(variant_id(Variant::Quad), 1)],
            [
                make(variant_id(Variant::BaseUnpromoted), 0),
                make(variant_id(Variant::BaseUnpromoted), 1),
            ],
            [
                make(variant_id(Variant::QuadUnpromoted), 0),
                make(variant_id(Variant::QuadUnpromoted), 1),
            ],
        ]
    });
    let p = &table[variant.index()][usize::from(diagnostics)];
    let mut h = blake3::Hasher::new();
    h.update(&p.bytes[..usize::from(p.len)]);
    h
}

fn translation_key(container: &[u8], variant: Variant, strips: Strips) -> CacheKey {
    let _zone = victory_tracy::zone!("cache: look up");
    let diagnostics = victory_shader::emit::differs_by_diagnostics(container);
    let rules = postfx_key(victory_shader::emit::rules_for(container), strips);
    let mut h = prefix_hasher(variant, diagnostics);
    h.update(&rules);
    h.update(container);
    CacheKey::from_hash(h.finalize())
}

/// Probe persistence before shedding DXIL. A miss must never translate,
/// repair an entry or contribute to gameplay hit/miss counts.
pub(crate) fn cached_dxil(container: &[u8], quad: bool) -> Option<Vec<u8>> {
    cached_dxil_variant(container, quad, false)
}

/// Variant-aware persistence probe (promoted vs unpromoted fallback).
pub(crate) fn cached_dxil_variant(container: &[u8], quad: bool, unpromoted: bool) -> Option<Vec<u8>> {
    let variant = match (quad, unpromoted) {
        (false, false) => Variant::Base,
        (true, false) => Variant::Quad,
        (false, true) => Variant::BaseUnpromoted,
        (true, true) => Variant::QuadUnpromoted,
    };
    CACHE.cached_dxil(|| translation_key(container, variant, postfx_strips(container)))
}

fn translation(
    container: &[u8],
    variant: Variant,
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let strips = postfx_strips(container);
    translation_with_strips(container, variant, strips, true, translate)
}

fn translation_with_strips(
    container: &[u8],
    variant: Variant,
    strips: Strips,
    deferred: bool,
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    // Use the same strips for the key and for translation on a miss,
    // including an unreadable entry, or when no cache is available.
    let translate = |c: &[u8]| victory_shader::emit::with_postfx_strips(strips, || translate(c));
    let out = if deferred {
        CACHE.cached_deferred(
            container,
            || translation_key(container, variant, strips),
            translate,
        )
    } else {
        CACHE.cached(
            container,
            || translation_key(container, variant, strips),
            translate,
        )
    };
    if strips.any() {
        stripped(container, variant_id(variant), strips, &out);
    }
    out
}

/// For `render.pack`: the translation of `container` in `form`, and its encoded
/// host binding interface without DXIL bytes.
#[cfg(feature = "packmaker")]
pub(crate) fn interface(
    container: &[u8],
    quad: bool,
    form: crate::native_pack::Form,
) -> Result<(HostShader, Vec<u8>), String> {
    let (lean, strips) = form.parts();
    let variant = match (quad, lean) {
        (false, false) => Variant::Base,
        (true, false) => Variant::Quad,
        (false, true) => Variant::BaseUnpromoted,
        (true, true) => Variant::QuadUnpromoted,
    };
    let make = || {
        if quad {
            victory_shader::emit::translate_quad_masked(container)
        } else {
            victory_shader::emit::translate(container)
        }
    };
    let host = victory_shader::emit::with_postfx_strips(strips, || {
        if lean {
            victory_shader::emit::with_promote_cbvs_disabled(make)
        } else {
            make()
        }
    })
    .map_err(|e| e.to_string())?;
    let mut bare = host.clone();
    bare.dxil = Vec::new();
    Ok((host, encode(&translation_key(container, variant, strips), &bare)))
}

/// What the host binds for the usual translation of `container` when modified
/// into `host` (with empty DXIL bytes), as [`interface`] writes it.
#[cfg(feature = "packmaker")]
pub(crate) fn interface_of(container: &[u8], quad: bool, host: &HostShader) -> Vec<u8> {
    let variant = if quad { Variant::Quad } else { Variant::Base };
    encode(&translation_key(container, variant, Strips::default()), host)
}

/// Whether each screen effect is kept, as the settings asked ([`ask_depth_of_field`],
/// [`ask_vignette`], [`ask_dark_edges`], [`ask_heat_haze`]); kept unless asked otherwise.
static KEEP_DEPTH_OF_FIELD: AtomicBool = AtomicBool::new(true);
static KEEP_VIGNETTE: AtomicBool = AtomicBool::new(true);
static KEEP_DARK_EDGES: AtomicBool = AtomicBool::new(true);
static KEEP_HEAT_HAZE: AtomicBool = AtomicBool::new(true);

/// The screen effects left out, as they were asked at the first translation ([`postfx_asked`]).
static ASKED: OnceLock<Strips> = OnceLock::new();

/// Keeps the title's depth of field (`kept`) or leaves it out of the programs that work out a
/// circle of confusion (the `F10` `depth_of_field` row, `VICTORY_DEPTH_OF_FIELD`). Given by
/// `victory_hle::settings` when it loads, before the title runs: read once, at the first
/// translation, so a later ask changes nothing until the next start.
pub fn ask_depth_of_field(kept: bool) {
    ask(&KEEP_DEPTH_OF_FIELD, kept, "depth_of_field", |s| s.dof);
}

/// Keeps the vignette of the title's final composite (`kept`) or leaves it out (the `F10`
/// `vignette` row, `VICTORY_VIGNETTE`); as [`ask_depth_of_field`].
pub fn ask_vignette(kept: bool) {
    ask(&KEEP_VIGNETTE, kept, "vignette", |s| s.vignette);
}

/// Keeps the screen gradient behind the dark screen edges (`kept`) or leaves it out of the
/// composite and of the local-exposure grid together (the `F10` `dark_edges` row,
/// `VICTORY_DARK_EDGES`); as [`ask_depth_of_field`].
pub fn ask_dark_edges(kept: bool) {
    ask(&KEEP_DARK_EDGES, kept, "dark_edges", |s| s.gradient);
}

/// Keeps the heat-haze shimmer distortion (`kept`) or takes the built-in zero-heat-haze skip
/// path in `PS_EarlyComposite_HeatHaze_*` and `CS_*ApplyDiffusionInScattering_HeatHaze` (the
/// `F10` `heat_haze` row, `VICTORY_HEAT_HAZE`); as [`ask_depth_of_field`].
pub fn ask_heat_haze(kept: bool) {
    ask(&KEEP_HEAT_HAZE, kept, "heat_haze", |s| s.heat_haze);
}

fn ask(keep: &AtomicBool, kept: bool, row: &str, left_out: fn(Strips) -> bool) {
    keep.store(kept, Ordering::Relaxed);
    if let Some(&asked) = ASKED.get()
        && left_out(asked) == kept
    {
        tracing::warn!(
            row,
            kept,
            "screen effects: asked after the first translation, it takes effect at the next start"
        );
    }
}

/// The strips for the screen effects kept or not.
fn strips_of(depth_of_field: bool, vignette: bool, dark_edges: bool, heat_haze: bool) -> Strips {
    Strips {
        vignette: !vignette,
        gradient: !dark_edges,
        dof: !depth_of_field,
        heat_haze: !heat_haze,
    }
}

/// The screen effects left out, read once at the first translation (the settings ask before
/// the title runs, [`ask_depth_of_field`]) and said then when any is. Ported from upstream's
/// `upstream-gpu` `shader_cache` (GPL-3.0-or-later, release v2026.12.04.01). The translator reads
/// none of them, so they are not in `victory_shader::SWITCHES`: only the programs they change get
/// keys of their own ([`postfx_key`]).
pub(crate) fn postfx_asked() -> Strips {
    *ASKED.get_or_init(|| {
        let asked = strips_of(
            KEEP_DEPTH_OF_FIELD.load(Ordering::Relaxed),
            KEEP_VIGNETTE.load(Ordering::Relaxed),
            KEEP_DARK_EDGES.load(Ordering::Relaxed),
            KEEP_HEAT_HAZE.load(Ordering::Relaxed),
        );
        if asked.any() {
            tracing::info!(
                depth_of_field = !asked.dof,
                vignette = !asked.vignette,
                dark_edges = !asked.gradient,
                heat_haze = !asked.heat_haze,
                "screen effects left out (F10 depth_of_field / vignette / dark_edges / heat_haze, \
                 VICTORY_DEPTH_OF_FIELD / VICTORY_VIGNETTE / VICTORY_DARK_EDGES / VICTORY_HEAT_HAZE = 0): \
                 the programs they change are translated without them"
            );
        }
        asked
    })
}

/// Which of the screen effects asked to be left out ([`postfx_asked`]) change the program of
/// `container` (`victory_shader::emit::postfx_strips_for`: only a program of exactly the shape
/// looked for); none when none is asked, without a look at the container.
pub(crate) fn postfx_strips(container: &[u8]) -> Strips {
    let asked = postfx_asked();
    if !asked.any() {
        return Strips::default();
    }
    victory_shader::emit::postfx_strips_for(container, asked)
}

/// The key part of a program's rules by hash (`victory_shader::emit::rules_for`), with the screen
/// effects left out of it: `rules` unchanged when none is, so every other program keeps its
/// entry, whatever the options; else a digest of its own for each set of them, so a
/// translation is never served to a run that leaves out other effects.
fn postfx_key(rules: [u8; 32], strips: Strips) -> [u8; 32] {
    if !strips.any() {
        return rules;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&rules);
    hasher.update(b"postfx strips");
    hasher.update(&[
        u8::from(strips.vignette),
        u8::from(strips.gradient),
        u8::from(strips.dof),
        u8::from(strips.heat_haze),
    ]);
    *hasher.finalize().as_bytes()
}

/// Says that a program was given out with screen effects left out: a warning when it does not
/// translate without them.
fn stripped(container: &[u8], id: &'static str, strips: Strips, out: &Result<HostShader, String>) {
    if out.is_ok() && !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let hash = blake3::hash(container).to_hex();
    let hash = &hash[..16];
    match out {
        Err(e) => tracing::warn!(
            hash,
            entry = id,
            ?strips,
            error = %e,
            "screen effects left out: the program does not translate without them"
        ),
        Ok(_) => tracing::debug!(hash, entry = id, ?strips, "screen effects left out of this program"),
    }
}

/// `diagnostics`: whether this build's translation of the container is one a
/// build without the diagnostics feature does not make
/// (`victory_shader::emit::differs_by_diagnostics`). Only those entries are
/// kept apart: every other translation is the same in both builds, which
/// share them. `rules`: the digest of the rules by hash that apply to the
/// container's program (`victory_shader::emit::rules_for`).
#[cfg(test)]
fn cache_key(
    id: &'static str,
    build: &[u8; 32],
    wave32: bool,
    diagnostics: bool,
    rules: &[u8; 32],
    container: &[u8],
) -> CacheKey {
    let _zone = victory_tracy::zone!("cache: look up");
    let flags = [u8::from(wave32), u8::from(diagnostics)];
    // Version 2 distinguishes translations made for 32-lane hosts.
    CacheKey::for_version_parts(id, 2, &[&build[..], &flags, &rules[..], container])
}

/// Exact-sized cache file read without zero-initializing the buffer before overwriting it.
fn read_cache_file(path: &Path) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;

        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn ReadFile(
                h_file: *mut c_void,
                lp_buffer: *mut c_void,
                n_number_of_bytes_to_read: u32,
                lp_number_of_bytes_read: *mut u32,
                lp_overlapped: *mut c_void,
            ) -> i32;
        }

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let len = usize::try_from(meta.len()).ok()?;
        if len < MAGIC.len() + blake3::OUT_LEN {
            return None;
        }
        let mut buf = Vec::<u8>::with_capacity(len);
        let handle = file.as_raw_handle();
        let mut total = 0usize;
        while total < len {
            let chunk = (len - total).min(u32::MAX as usize) as u32;
            let mut read = 0u32;
            // SAFETY: `handle` is a live open read handle; `buf.as_mut_ptr().add(total)`
            // points to `chunk` valid writable bytes within `buf`'s allocated capacity;
            // `ReadFile` writes at most `chunk` bytes and reports the exact count in `read`.
            let ok = unsafe {
                ReadFile(
                    handle,
                    buf.as_mut_ptr().add(total).cast::<c_void>(),
                    chunk,
                    &mut read,
                    std::ptr::null_mut(),
                ) != 0
            };
            if !ok || read == 0 {
                return None;
            }
            total += read as usize;
        }
        // SAFETY: the loop above initialized every byte in `0..len` via `ReadFile`.
        unsafe { buf.set_len(len) };
        Some(buf)
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        let mut file = std::fs::File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let len = usize::try_from(meta.len()).ok()?;
        if len < MAGIC.len() + blake3::OUT_LEN {
            return None;
        }
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    }
}

struct PendingWrite {
    shard: u8,
    path: PathBuf,
    bytes: Vec<u8>,
}

fn writer_tx() -> &'static std::sync::mpsc::SyncSender<PendingWrite> {
    static TX: OnceLock<std::sync::mpsc::SyncSender<PendingWrite>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<PendingWrite>(256);
        let _ = std::thread::Builder::new()
            .name("victory-shader-cache-writer".into())
            .spawn(move || {
                while let Ok(item) = rx.recv() {
                    if let Some(cache) = CACHE.disk.get()
                        && let Err(error) = cache.store_at(item.shard, &item.path, &item.bytes)
                    {
                        CACHE.store_failures.fetch_add(1, Ordering::Relaxed);
                        CACHE.warn_write.call_once(|| {
                            tracing::warn!(
                                path = %item.path.display(),
                                %error,
                                "shader cache: write failed, using the translation in memory"
                            );
                        });
                    }
                }
            });
        tx
    })
}

fn read_shader(path: &Path, key: &CacheKey) -> Option<HostShader> {
    let _zone = victory_tracy::zone!("shader cache: read");
    let bytes = read_cache_file(path)?;
    let shader = decode_owned(key, bytes);
    if shader.is_none() {
        // Never unlink by name. A concurrent writer may already have
        // replaced the corrupt entry with a complete one.
        tracing::debug!(path = %path.display(), "shader cache: invalid entry");
    }
    shader
}

impl ShaderCache {
    fn cached_dxil(&self, key: impl FnOnce() -> CacheKey) -> Option<Vec<u8>> {
        let cache = self.disk.get()?;
        let key = key();
        let path = cache.path_for(&key);
        let _zone = victory_tracy::zone!("shader cache: read dxil");
        let bytes = read_cache_file(&path)?;
        let dxil = decode_dxil_only(&key, bytes);
        if dxil.is_none() {
            tracing::debug!(path = %path.display(), "shader cache: invalid entry");
        }
        dxil
    }

    fn cached(
        &self,
        container: &[u8],
        key: impl FnOnce() -> CacheKey,
        translate: impl FnOnce(&[u8]) -> Result<HostShader, String>,
    ) -> Result<HostShader, String> {
        let Some(cache) = self.disk.get() else {
            return translate(container);
        };
        let key = key();
        let path = cache.path_for(&key);
        if let Some(shader) = read_shader(&path, &key) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            tracing::trace!(path = %path.display(), "shader cache: from the cache");
            return Ok(shader);
        }
        // Adapted from optimizer v0.1.1 by @frizzynero (nerofrizzy), GPL-3.0-or-later.
        // A write error must never make the runtime's OnceLock retain a failed
        // translation, or keep offline preparation from checking the pipeline.
        let shader = translate(container)?;
        self.misses.fetch_add(1, Ordering::Relaxed);
        let bytes = {
            let _zone = victory_tracy::zone!("shader cache: encode");
            encode(&key, &shader)
        };
        if let Err(error) = cache.store_at(key.as_bytes()[0], &path, &bytes) {
            self.store_failures.fetch_add(1, Ordering::Relaxed);
            self.warn_write.call_once(|| {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "shader cache: write failed, using the translation in memory"
                );
            });
        } else {
            tracing::trace!(path = %path.display(), "shader cache: translated and cached");
        }
        Ok(shader)
    }

    /// Live-gameplay cache lookup that offloads temp-file write + atomic rename
    /// to `victory-shader-cache-writer` so NTFS/AV I/O stalls never block live frames.
    /// Falls back to synchronous store if the bounded 256-entry queue is full.
    fn cached_deferred(
        &self,
        container: &[u8],
        key: impl FnOnce() -> CacheKey,
        translate: impl FnOnce(&[u8]) -> Result<HostShader, String>,
    ) -> Result<HostShader, String> {
        let Some(cache) = self.disk.get() else {
            return translate(container);
        };
        let key = key();
        let path = cache.path_for(&key);
        if let Some(shader) = read_shader(&path, &key) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            tracing::trace!(path = %path.display(), "shader cache: from the cache");
            return Ok(shader);
        }
        let shader = translate(container)?;
        self.misses.fetch_add(1, Ordering::Relaxed);
        let bytes = {
            let _zone = victory_tracy::zone!("shader cache: encode");
            encode(&key, &shader)
        };
        let shard = key.as_bytes()[0];
        if let Err(
            std::sync::mpsc::TrySendError::Full(item)
            | std::sync::mpsc::TrySendError::Disconnected(item),
        ) = writer_tx().try_send(PendingWrite { shard, path, bytes })
            && let Err(error) = cache.store_at(item.shard, &item.path, &item.bytes)
        {
            self.store_failures.fetch_add(1, Ordering::Relaxed);
            self.warn_write.call_once(|| {
                tracing::warn!(
                    path = %item.path.display(),
                    %error,
                    "shader cache: write failed, using the translation in memory"
                );
            });
        }
        Ok(shader)
    }
}

/// The cache file format's name. `VSH5`: adds promoted root/table bindings,
/// `raw_uav_shift_base`, and `packed_shifts` (with VIctory-MA's BLAKE3 entry digest);
/// older formats are ignored and translated again.
const MAGIC: &[u8; 4] = b"VSH5";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Bind the complete entry, including its magic, to the requested conversion.
/// A valid shader copied from another variant must also fail verification.
fn entry_digest(key: &CacheKey, body: &[u8]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(key.as_bytes());
    hash.update(body);
    hash.finalize()
}

/// Little-endian words and length-prefixed lists followed by the digest.
fn encode(key: &CacheKey, s: &HostShader) -> Vec<u8> {
    let cap = MAGIC.len()
        + 8
        + s.dxil.len()
        + 4
        + s.user_data.len() * 16
        + 4
        + s.samplers.len() * 16
        + 4
        + s.static_samplers.len() * 40
        + 12
        + s.root_cbvs.len()
        + s.root_srvs.len()
        + s.root_uavs.len()
        + 4
        + s.root_indexed_views.len() * 20
        + 4
        + s.half_views.len() * 8
        + 12
        + 4
        + s.constant_reads.len() * 16
        + 4
        + s.slot_views.len() * 8
        + 4
        + s.promoted_cbvs.len() * 12
        + 4
        + s.promoted_srvs.len() * 16
        + 4
        + s.promoted_table_srvs.len() * 16
        + 4
        + 4
        + s.promoted_samplers.len() * 16
        + 4
        + s.promoted_table_uavs.len() * 16
        + 8
        + blake3::OUT_LEN;
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(MAGIC);
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.half_accesses);
    for n in s.lds_meetings {
        word(&mut out, n);
    }
    word(&mut out, s.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &s.constant_reads {
        for value in [u32::from(slot), dword, end, computed] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.slot_views.len() as u32);
    for &(slot, entry) in &s.slot_views {
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }
    word(&mut out, s.promoted_cbvs.len() as u32);
    for &(b_reg, slot, entry) in &s.promoted_cbvs {
        word(&mut out, u32::from(b_reg));
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }
    word(&mut out, s.promoted_srvs.len() as u32);
    for &(t_reg, slot, entry, max_bytes) in &s.promoted_srvs {
        word(&mut out, u32::from(t_reg));
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
        word(&mut out, max_bytes);
    }
    word(&mut out, s.promoted_table_srvs.len() as u32);
    for &(t_reg, slot, entry, shape) in &s.promoted_table_srvs {
        word(&mut out, u32::from(t_reg));
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
        word(&mut out, u32::from(shape));
    }
    word(&mut out, u32::from(s.promoted_bundle));
    word(&mut out, s.promoted_samplers.len() as u32);
    for &(s_reg, slot, first, count) in &s.promoted_samplers {
        word(&mut out, u32::from(s_reg));
        word(&mut out, u32::from(slot));
        word(&mut out, first);
        word(&mut out, u32::from(count));
    }
    word(&mut out, s.promoted_table_uavs.len() as u32);
    for &(u_reg, slot, entry, shape) in &s.promoted_table_uavs {
        word(&mut out, u32::from(u_reg));
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
        word(&mut out, u32::from(shape));
    }
    word(&mut out, u32::from(s.packed_shifts));
    word(&mut out, u32::from(s.raw_uav_shift_base));
    let digest = entry_digest(key, &out);
    out.extend_from_slice(digest.as_bytes());
    out
}

#[cfg(test)]
fn decode(key: &CacheKey, bytes: &[u8]) -> Option<HostShader> {
    decode_owned(key, bytes.to_vec())
}

fn decode_owned(key: &CacheKey, mut bytes: Vec<u8>) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn take_array<const N: usize>(&mut self) -> Option<&'a [u8; N]> {
            self.take(N)?.try_into().ok()
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(*self.take_array::<4>()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let (dxil_start, dxil_len, mut shader) = {
        let (body, digest) = bytes.split_last_chunk::<{ blake3::OUT_LEN }>()?;
        let payload = body.strip_prefix(MAGIC)?;
        if entry_digest(key, body).as_bytes() != digest {
            return None;
        }
        let mut r = Reader(payload);
        let stage = *STAGES.get(r.word()? as usize)?;
        let dxil_len = r.word()? as usize;
        let dxil_start = MAGIC.len() + 8;
        let _ = r.take(dxil_len)?;

        let n = r.word()? as usize;
        let mut user_data = Vec::with_capacity(n.min(r.0.len() / 16));
        for _ in 0..n {
            let b = r.take_array::<16>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            user_data.push(UserData {
                index: w(0),
                slot: u8::try_from(w(4)).ok()?,
                root: root_type(w(8)),
                dword: w(12),
            });
        }
        let n = r.word()? as usize;
        let mut samplers = Vec::with_capacity(n.min(r.0.len() / 16));
        for _ in 0..n {
            let b = r.take_array::<16>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            samplers.push([w(0), w(4), w(8), w(12)]);
        }
        let n = r.word()? as usize;
        let mut static_samplers = Vec::with_capacity(n.min(r.0.len() / 40));
        for _ in 0..n {
            let b = r.take_array::<40>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            static_samplers.push(StaticSampler {
                filter: w(0),
                address: [w(4), w(8), w(12)],
                mip_lod_bias: f32::from_bits(w(16)),
                max_anisotropy: w(20),
                comparison: w(24),
                border: w(28),
                min_lod: f32::from_bits(w(32)),
                max_lod: f32::from_bits(w(36)),
            });
        }
        let root_cbvs = r.list()?;
        let root_srvs = r.list()?;
        let root_uavs = r.list()?;
        let n = r.word()? as usize;
        let mut root_indexed_views = Vec::with_capacity(n.min(r.0.len() / 20));
        for _ in 0..n {
            let b = r.take_array::<20>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            root_indexed_views.push(RootIndexedView {
                table_slot: u8::try_from(w(0)).ok()?,
                constant_slot: u8::try_from(w(4)).ok()?,
                constant_dword: w(8),
                byte_offset: w(12),
                shift: u8::try_from(w(16)).ok().filter(|&s| s < 32)?,
            });
        }
        let n = r.word()? as usize;
        let mut half_views = Vec::with_capacity(n.min(r.0.len() / 8));
        for _ in 0..n {
            let b = r.take_array::<8>()?;
            let w0 = u32::from_le_bytes(b[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(b[4..8].try_into().unwrap());
            half_views.push((u8::try_from(w0).ok()?, w1));
        }
        let half_accesses = r.word()?;
        let lds_meetings = [r.word()?, r.word()?];
        let n = r.word()? as usize;
        let mut constant_reads = Vec::with_capacity(n.min(r.0.len() / 16));
        for _ in 0..n {
            let b = r.take_array::<16>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            constant_reads.push((u8::try_from(w(0)).ok()?, w(4), w(8), w(12)));
        }
        let n = r.word()? as usize;
        let mut slot_views = Vec::with_capacity(n.min(r.0.len() / 8));
        for _ in 0..n {
            let b = r.take_array::<8>()?;
            let w0 = u32::from_le_bytes(b[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(b[4..8].try_into().unwrap());
            slot_views.push((u8::try_from(w0).ok()?, w1));
        }
        let n = r.word()? as usize;
        let mut promoted_cbvs = Vec::with_capacity(n.min(r.0.len() / 12));
        for _ in 0..n {
            let b = r.take_array::<12>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            promoted_cbvs.push((u8::try_from(w(0)).ok()?, u8::try_from(w(4)).ok()?, w(8)));
        }
        let n = r.word()? as usize;
        let mut promoted_srvs = Vec::with_capacity(n.min(r.0.len() / 16));
        for _ in 0..n {
            let b = r.take_array::<16>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            promoted_srvs.push((
                u8::try_from(w(0)).ok()?,
                u8::try_from(w(4)).ok()?,
                w(8),
                w(12),
            ));
        }
        let n = r.word()? as usize;
        let mut promoted_table_srvs = Vec::with_capacity(n.min(r.0.len() / 16));
        for _ in 0..n {
            let b = r.take_array::<16>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            promoted_table_srvs.push((
                u8::try_from(w(0)).ok()?,
                u8::try_from(w(4)).ok()?,
                w(8),
                u8::try_from(w(12)).ok()?,
            ));
        }
        let promoted_bundle = u8::try_from(r.word()?).ok()?;
        let n = r.word()? as usize;
        let mut promoted_samplers = Vec::with_capacity(n.min(r.0.len() / 16));
        for _ in 0..n {
            let b = r.take_array::<16>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            promoted_samplers.push((
                u8::try_from(w(0)).ok()?,
                u8::try_from(w(4)).ok()?,
                w(8),
                u8::try_from(w(12)).ok()?,
            ));
        }
        let n = r.word()? as usize;
        let mut promoted_table_uavs = Vec::with_capacity(n.min(r.0.len() / 16));
        for _ in 0..n {
            let b = r.take_array::<16>()?;
            let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            promoted_table_uavs.push((
                u8::try_from(w(0)).ok()?,
                u8::try_from(w(4)).ok()?,
                w(8),
                u8::try_from(w(12)).ok()?,
            ));
        }
        let packed_shifts = r.word()? != 0;
        let raw_uav_shift_base = u8::try_from(r.word()?).ok()?;
        if !r.0.is_empty() {
            return None;
        }
        (
            dxil_start,
            dxil_len,
            HostShader {
                stage,
                dxil: Vec::new(),
                user_data,
                samplers,
                static_samplers,
                root_cbvs,
                root_srvs,
                root_uavs,
                root_indexed_views,
                half_views,
                half_accesses,
                lds_meetings,
                constant_reads,
                slot_views,
                promoted_cbvs,
                promoted_srvs,
                promoted_table_srvs,
                promoted_bundle,
                promoted_samplers,
                promoted_table_uavs,
                raw_uav_shift_base,
                packed_shifts,
            },
        )
    };
    bytes.copy_within(dxil_start..dxil_start + dxil_len, 0);
    bytes.truncate(dxil_len);
    shader.dxil = bytes;
    Some(shader)
}

/// Validates MAGIC, full BLAKE3 digest, and every metadata section identically
/// to [`decode`] without allocating any metadata `Vec`s, then compacts the DXIL
/// payload in place inside `bytes`.
fn decode_dxil_only(key: &CacheKey, mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn skip_list(&mut self) -> Option<()> {
            let n = self.word()? as usize;
            let _ = self.take(n)?;
            Some(())
        }
    }
    let (dxil_start, dxil_len) = {
        let (body, digest) = bytes.split_last_chunk::<{ blake3::OUT_LEN }>()?;
        let payload = body.strip_prefix(MAGIC)?;
        if entry_digest(key, body).as_bytes() != digest {
            return None;
        }
        let mut r = Reader(payload);
        let _stage = *STAGES.get(r.word()? as usize)?;
        let dxil_len = r.word()? as usize;
        let dxil_start = MAGIC.len() + 8;
        let _ = r.take(dxil_len)?;
        // user_data: (index, u8 slot, root_code, dword)
        for _ in 0..r.word()? {
            let _ = r.word()?;
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.word()?;
            let _ = r.word()?;
        }
        // samplers: 4 words each
        let n = r.word()? as usize;
        let _ = r.take(n.checked_mul(16)?)?;
        // static_samplers: 10 words each
        let n = r.word()? as usize;
        let _ = r.take(n.checked_mul(40)?)?;
        // root_cbvs, root_srvs, root_uavs
        r.skip_list()?;
        r.skip_list()?;
        r.skip_list()?;
        // root_indexed_views
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.word()?;
            let _ = r.word()?;
            let _ = u8::try_from(r.word()?).ok().filter(|&s| s < 32)?;
        }
        // half_views
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.word()?;
        }
        // half_accesses + lds_meetings[2]
        let _ = r.take(12)?;
        // constant_reads
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.take(12)?;
        }
        // slot_views
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.word()?;
        }
        // promoted_cbvs
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.word()?;
        }
        // promoted_srvs
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.take(8)?;
        }
        // promoted_table_srvs
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.word()?;
            let _ = u8::try_from(r.word()?).ok()?;
        }
        let _ = u8::try_from(r.word()?).ok()?; // promoted_bundle
        // promoted_samplers
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.word()?;
            let _ = u8::try_from(r.word()?).ok()?;
        }
        // promoted_table_uavs
        for _ in 0..r.word()? {
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = u8::try_from(r.word()?).ok()?;
            let _ = r.word()?;
            let _ = u8::try_from(r.word()?).ok()?;
        }
        let _ = r.word()?; // packed_shifts
        let _ = u8::try_from(r.word()?).ok()?; // raw_uav_shift_base
        if !r.0.is_empty() {
            return None;
        }
        (dxil_start, dxil_len)
    };
    bytes.copy_within(dxil_start..dxil_start + dxil_len, 0);
    bytes.truncate(dxil_len);
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_and_live_translation_choose_the_same_binding_abi() {
        for actual in ["vertex", "pixel", "compute", "mesh"] {
            for replacement in [None, Some(actual), Some("compute")] {
                for stripped in [false, true] {
                    let has = |stage: &str| replacement == Some(stage);
                    let live = use_replacement_abi(Some(actual), has, || unreachable!(), || stripped);
                    let offline = use_replacement_abi(None, has, || Some(actual), || stripped);
                    assert_eq!(live, replacement == Some(actual) && !stripped);
                    assert_eq!(offline, live);
                }
            }
        }
        assert!(!use_replacement_abi(None, |_| false, || unreachable!(), || unreachable!()));
    }

    struct Fixture {
        root: PathBuf,
        cache: ShaderCache,
        path: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("victory-shader-cache-{name}-{}", std::process::id()));
            std::fs::create_dir(&root).unwrap();
            let cache = ShaderCache::new();
            cache.open(root.clone());
            // Compute the original converter's key independently of cache_key().
            let mut input = vec![3; 32];
            input.extend([1, 0]);
            input.extend([7; 32]);
            input.extend(b"container");
            let key = CacheKey::for_version("shader.dxil", 2, &input);
            let path = cache.disk.get().unwrap().path_for(&key);
            Self { root, cache, path }
        }

        fn key() -> CacheKey {
            cache_key(variant_id(Variant::Base), &[3; 32], true, false, &[7; 32], b"container")
        }

        fn failures(&self) -> u64 {
            self.cache.store_failures.load(Ordering::Relaxed)
        }

        fn load(
            &self,
            translate: impl FnOnce() -> Result<HostShader, String>,
        ) -> Result<HostShader, String> {
            self.cache.cached(b"container", Self::key, |bytes| {
                assert_eq!(bytes, b"container");
                translate()
            })
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn shader() -> HostShader {
        HostShader {
            stage: HwStage::Cs,
            dxil: vec![1, 2, 3, 4],
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: vec![2],
            root_srvs: vec![3],
            root_uavs: vec![4],
            root_indexed_views: Vec::new(),
            half_views: vec![(1, 2)],
            half_accesses: 1,
            lds_meetings: [3, 1],
            constant_reads: vec![(1, 2, 3, 4)],
            slot_views: vec![(2, 1)],
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_table_srvs: Vec::new(),
            promoted_bundle: 0,
            promoted_samplers: Vec::new(),
            promoted_table_uavs: Vec::new(),
            raw_uav_shift_base: 0,
            packed_shifts: false,
        }
    }

    #[test]
    fn unopened_cache_skips_probes_and_counts_only_requested_open_failure_once() {
        let fixture = Fixture::new("unavailable");
        let blocked = fixture.root.join("blocked");
        std::fs::write(&blocked, b"file").unwrap();
        let cache = ShaderCache::new();
        let no_key = || -> CacheKey { panic!("unexpected cache key computation") };
        assert_eq!(cache.cached_dxil(no_key), None);
        assert_eq!(cache.store_failures.load(Ordering::Relaxed), 0);
        cache.open(blocked.clone());
        cache.open(blocked);
        let result = cache.cached(b"container", no_key, |_| Ok(shader()));
        assert_eq!(result.unwrap(), shader());
        assert_eq!(cache.cached_dxil(no_key), None);
        assert_eq!(cache.store_failures.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn disk_probe_reads_only_the_persisted_variant_without_changing_stats() {
        let fixture = Fixture::new("probe");
        let cache = &fixture.cache;
        assert_eq!(cache.cached_dxil(Fixture::key), None);
        assert!(!fixture.path.exists());
        assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
        assert_eq!(cache.cached_dxil(Fixture::key), Some(shader().dxil));
        let normal = variant_id(Variant::Base);
        let quad = variant_id(Variant::Quad);
        let stripped = postfx_key([7; 32], Strips { dof: true, ..Strips::default() });
        for (id, wave, diagnostics, rules) in [
            (quad, true, false, [7; 32]),
            (normal, false, false, [7; 32]),
            (normal, true, true, [7; 32]),
            (normal, true, false, [8; 32]),
            (normal, true, false, stripped),
        ] {
            let key = || cache_key(id, &[3; 32], wave, diagnostics, &rules, b"container");
            assert_eq!(cache.cached_dxil(key), None);
        }
        let quad_key = || cache_key(quad, &[3; 32], true, false, &[7; 32], b"container");
        let mut masked = shader();
        masked.dxil = vec![8, 9];
        let disk = cache.disk.get().unwrap();
        let key = quad_key();
        disk.store(&key, &encode(&key, &masked)).unwrap();
        assert_eq!(cache.cached_dxil(quad_key), Some(masked.dxil));
        assert_eq!(cache.cached_dxil(Fixture::key), Some(shader().dxil));
        // A valid DXIL prefix with truncated metadata is not a usable entry.
        let mut corrupt = encode(&Fixture::key(), &shader());
        corrupt.truncate(corrupt.len() - blake3::OUT_LEN - 1);
        let digest = entry_digest(&Fixture::key(), &corrupt);
        corrupt.extend_from_slice(digest.as_bytes());
        std::fs::write(&fixture.path, &corrupt).unwrap();
        assert_eq!(cache.cached_dxil(Fixture::key), None);
        assert_eq!(std::fs::read(&fixture.path).unwrap(), corrupt);
        assert_eq!(cache.hits.load(Ordering::Relaxed), 0);
        assert_eq!(cache.misses.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.failures(), 0);
        // The gameplay path can still translate again and repair the entry.
        assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
        assert_eq!(cache.cached_dxil(Fixture::key), Some(shader().dxil));
        assert_eq!(cache.misses.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn refused_lane_pairs_cannot_reuse_an_older_or_wave64_translation() {
        let fixture = Fixture::new("lane-pairs");
        let cache = &fixture.cache;
        // A loop barrier can require pairing even when no rule by hash applies.
        let key = |build, wave32| {
            cache_key(variant_id(Variant::Base), &[build; 32], wave32, false, &[0; 32], b"container")
        };
        let previous = || key(1, true);
        let wave64 = || key(2, false);
        let wave32 = || key(2, true);
        for existing in [previous(), wave64()] {
            cache.cached(b"container", || existing, |_| Ok(shader())).unwrap();
        }
        assert_eq!(cache.cached_dxil(wave32), None);
        let refused = cache.cached(b"container", wave32, |_| Err("lane pairs refused".into()));
        assert_eq!(refused.unwrap_err(), "lane pairs refused");
        assert_eq!(cache.cached_dxil(wave32), None);
        assert_eq!(cache.cached_dxil(wave64), Some(shader().dxil));
        assert_eq!(cache.cached_dxil(previous), Some(shader().dxil));
    }

    #[test]
    fn damaged_entries_miss_both_reads_and_rebuild_once() {
        let fixture = Fixture::new("integrity");
        let cache = &fixture.cache;
        let key = Fixture::key();
        assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
        let clean = std::fs::read(&fixture.path).unwrap();
        let (body, digest) = clean.split_last_chunk::<{ blake3::OUT_LEN }>().unwrap();
        assert!(body.starts_with(b"VSH5"));
        let expected = blake3::hash(&[&key.as_bytes()[..], body].concat());
        assert_eq!(digest, expected.as_bytes());

        // All three changes preserve the stage, lengths and list structure.
        let dxil_start = MAGIC.len() + 8; // stage and DXIL length
        assert_eq!(&body[dxil_start..dxil_start + 4], &shader().dxil[..]);
        let last_slot_entry = body.len() - 4;
        for offset in [dxil_start, last_slot_entry, body.len()] {
            let mut damaged = clean.clone();
            damaged[offset] ^= 1;
            std::fs::write(&fixture.path, &damaged).unwrap();
            assert_eq!(cache.cached_dxil(Fixture::key), None);
            assert_eq!(std::fs::read(&fixture.path).unwrap(), damaged);
            assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
            assert_eq!(std::fs::read(&fixture.path).unwrap(), clean);
            assert_eq!(cache.cached_dxil(Fixture::key), Some(shader().dxil));
            assert_eq!(fixture.load(|| panic!("expected warm hit")).unwrap(), shader());
        }
        assert_eq!(cache.misses.load(Ordering::Relaxed), 4);
        assert_eq!(cache.hits.load(Ordering::Relaxed), 3);
        assert_eq!(fixture.failures(), 0);
    }

    #[test]
    fn valid_base_and_quad_entries_cannot_be_swapped() {
        let fixture = Fixture::new("swapped");
        let cache = &fixture.cache;
        let disk = cache.disk.get().unwrap();
        let quad = || cache_key(variant_id(Variant::Quad), &[3; 32], true, false, &[7; 32], b"container");
        let mut masked = shader();
        masked.dxil[0] ^= 1;
        let base_bytes = encode(&Fixture::key(), &shader());
        let quad_bytes = encode(&quad(), &masked);
        assert_eq!(decode(&Fixture::key(), &base_bytes), Some(shader()));
        assert_eq!(decode(&quad(), &quad_bytes), Some(masked.clone()));
        disk.store(&Fixture::key(), &quad_bytes).unwrap();
        disk.store(&quad(), &base_bytes).unwrap();
        assert_eq!(cache.cached_dxil(Fixture::key), None);
        assert_eq!(cache.cached_dxil(quad), None);
        assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
        let rebuilt = cache.cached(b"container", quad, |_| Ok(masked.clone())).unwrap();
        assert_eq!(rebuilt, masked);
        assert_eq!(cache.cached_dxil(Fixture::key), Some(shader().dxil));
        assert_eq!(cache.cached_dxil(quad), Some(masked.dxil));
        assert_eq!(cache.misses.load(Ordering::Relaxed), 2);
        assert_eq!(cache.hits.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn truncated_and_legacy_entries_are_rejected() {
        let key = Fixture::key();
        let mut bytes = encode(&key, &shader());
        for end in 0..bytes.len() {
            assert!(decode(&key, &bytes[..end]).is_none(), "length {end}");
        }
        bytes.truncate(bytes.len() - blake3::OUT_LEN);
        bytes[..4].copy_from_slice(b"VSH1");
        assert!(decode(&key, &bytes).is_none());
        // Even a matching digest cannot make an unsupported format valid.
        let digest = entry_digest(&key, &bytes);
        bytes.extend_from_slice(digest.as_bytes());
        assert!(decode(&key, &bytes).is_none());
    }

    #[test]
    fn failed_publication_keeps_the_shader_and_retries_after_recovery() {
        let fixture = Fixture::new("blocked");
        // A regular file blocks creation of the shard even as administrator.
        let shard = fixture.path.parent().unwrap();
        std::fs::write(shard, b"blocked").unwrap();
        assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
        assert_eq!(fixture.failures(), 1);
        assert_eq!(fixture.cache.cached_dxil(Fixture::key), None);
        assert_eq!(
            fixture.load(|| Err("validation failed".into())).unwrap_err(),
            "validation failed"
        );
        assert_eq!(std::fs::read(shard).unwrap(), b"blocked");
        assert_eq!(fixture.failures(), 1);
        std::fs::remove_file(shard).unwrap();
        // The temporary file can now be written, but rename cannot replace a directory.
        std::fs::create_dir_all(&fixture.path).unwrap();
        assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
        assert_eq!(fixture.failures(), 2);
        assert_eq!(fixture.cache.cached_dxil(Fixture::key), None);
        std::fs::remove_dir(&fixture.path).unwrap();
        assert_eq!(std::fs::read_dir(shard).unwrap().count(), 0);
        assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
        assert_eq!(
            std::fs::read(&fixture.path).unwrap(),
            encode(&Fixture::key(), &shader())
        );
        assert_eq!(fixture.load(|| panic!("expected a hit")).unwrap(), shader());
        assert_eq!(fixture.cache.cached_dxil(Fixture::key), Some(shader().dxil));
        assert_eq!(fixture.failures(), 2);
    }

    #[test]
    fn invalid_entries_are_replaced_only_after_translation_succeeds() {
        let fixture = Fixture::new("corrupt");
        let mut corrupt = encode(&Fixture::key(), &shader());
        corrupt.pop();
        std::fs::create_dir_all(fixture.path.parent().unwrap()).unwrap();
        std::fs::write(&fixture.path, &corrupt).unwrap();
        assert_eq!(
            fixture.load(|| Err("bad shader".into())).unwrap_err(),
            "bad shader"
        );
        assert_eq!(std::fs::read(&fixture.path).unwrap(), corrupt);
        assert_eq!(fixture.load(|| Ok(shader())).unwrap(), shader());
        assert_eq!(fixture.load(|| panic!("expected repair")).unwrap(), shader());
    }

    #[test]
    fn concurrent_misses_return_whole_shaders_and_leave_one_readable_entry() {
        let fixture = Fixture::new("writers");
        // Both callers must have missed before either can publish.
        let translated = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let result = fixture.load(|| {
                        translated.wait();
                        Ok(shader())
                    });
                    assert_eq!(result.unwrap(), shader());
                });
            }
        });
        assert_eq!(fixture.load(|| panic!("expected a hit")).unwrap(), shader());
        let shard = fixture.path.parent().unwrap();
        assert_eq!(std::fs::read_dir(shard).unwrap().count(), 1);
    }

    #[test]
    fn only_a_stripped_program_gets_a_key_of_its_own() {
        let none = Strips::default();
        // Nothing left out: the key part is the rules' own, as before the strips existed.
        assert_eq!(postfx_key([7; 32], none), [7; 32]);
        assert_eq!(postfx_key([0; 32], none), [0; 32]);
        let keys = [
            postfx_key([7; 32], Strips { vignette: true, ..none }),
            postfx_key([7; 32], Strips { gradient: true, ..none }),
            postfx_key([7; 32], Strips { dof: true, ..none }),
            postfx_key([7; 32], Strips { heat_haze: true, ..none }),
            postfx_key([7; 32], Strips { vignette: true, gradient: true, ..none }),
            postfx_key([7; 32], Strips { vignette: true, gradient: true, dof: true, heat_haze: true }),
        ];
        for (n, key) in keys.iter().enumerate() {
            assert_ne!(*key, [7; 32]);
            assert!(keys[n + 1..].iter().all(|other| other != key));
        }
        // And of the rules too.
        assert_ne!(postfx_key([8; 32], Strips { vignette: true, ..none }), keys[0]);
    }

    #[test]
    fn each_effect_left_out_is_its_own_strip() {
        let none = Strips::default();
        // Every effect kept, as by default: nothing is left out.
        assert_eq!(strips_of(true, true, true, true), none);
        assert!(!strips_of(true, true, true, true).any());
        assert_eq!(strips_of(false, true, true, true), Strips { dof: true, ..none });
        assert_eq!(strips_of(true, false, true, true), Strips { vignette: true, ..none });
        assert_eq!(strips_of(true, true, false, true), Strips { gradient: true, ..none });
        assert_eq!(strips_of(true, true, true, false), Strips { heat_haze: true, ..none });
        assert_eq!(
            strips_of(false, false, false, false),
            Strips { vignette: true, gradient: true, dof: true, heat_haze: true }
        );
    }

    #[test]
    fn a_shader_with_promoted_bindings_round_trips() {
        let mut s = shader();
        s.promoted_cbvs = vec![(128, 0, 2), (129, 1, 5)];
        s.promoted_srvs = vec![(160, 0, 3, 256)];
        s.promoted_table_srvs = vec![(0, 0, 1, 2), (1, 0, 2, 11), (2, 1, 0, 2), (3, 1, 1, 7), (5, 1, 4, 2)];
        s.promoted_bundle = 3;
        s.promoted_samplers = vec![(0, 2, 1, 4), (4, 2, 8, 2)];
        s.promoted_table_uavs = vec![(0, 1, 10, 11), (1, 1, 11, 2)];
        s.raw_uav_shift_base = 1;
        s.packed_shifts = true;

        let key = Fixture::key();
        let bytes = encode(&key, &s);
        assert_eq!(&bytes[..4], b"VSH5");
        assert_eq!(decode(&key, &bytes).as_ref(), Some(&s));
        assert_eq!(s.table_srv_split().0.len(), 2);
        assert_eq!(s.bundle_range(), Some((2, 4)));
        assert_eq!(victory_shader::emit::promoted_tables_of(5, 3, 2, 2), 6);

        let plain = HostShader {
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_table_srvs: Vec::new(),
            promoted_bundle: 0,
            promoted_samplers: Vec::new(),
            promoted_table_uavs: Vec::new(),
            raw_uav_shift_base: 0,
            packed_shifts: false,
            ..s
        };
        assert_eq!(decode(&key, &encode(&key, &plain)).as_ref(), Some(&plain));
        assert!(!plain.has_promotions());
    }
}

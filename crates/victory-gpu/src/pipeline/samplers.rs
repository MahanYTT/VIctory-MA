//! Static samplers given to NVIDIA's Windows driver in one order in every run.
//!
//! The driver gives each distinct static sampler a place in a table of the
//! device's when a root signature with it is made, first come first served,
//! and a compiled pipeline holds its samplers' places. So does its cached
//! blob (`super::blobs`), and the driver takes the blob in a later run
//! whatever the places are then: the pipeline samples through other samplers,
//! with no error. The pipeline workers' order differs from run to run, so a
//! first start was right and the next ones showed blocky shadows and dark
//! skin (upstream #1858, #3431; gamingwithhomie/victory #1554, #1607).
//!
//! So the title's 27 static samplers ([`TITLE`]) are made right after the
//! device, in the table's order, and kept ([`prime`]). The places are part of
//! a blob's name ([`places`]): blobs written before this are not read.
//! Only VIctory-MA's own blob names change: the serialized root signatures stay
//! byte for byte the same, so the driver's own shader cache still serves
//! what it holds, and pipelines without static samplers, AMD, Intel and Wine
//! are as before.

use std::sync::{Mutex, OnceLock};

use victory_shader::emit::StaticSampler;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};

/// Filter, the three address modes, LOD bias (bits), anisotropy, comparison,
/// border, least and greatest LOD (bits).
type Words = [u32; 10];

/// Every static sampler of the title's shaders and of `shaders/replace`
/// (25 from upstream #1858 + 2 pixel-shader samplers from #3431).
/// Append only: an entry's index is its place, which blobs are named by.
const TITLE: [Words; 27] = [
    [0x15, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x3, 0x3, 0x3, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x95, 0x4, 0x4, 0x3, 0x0, 0x1, 0x4, 0x2, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x3, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x95, 0x3, 0x3, 0x3, 0x0, 0x1, 0x4, 0x0, 0x0, 0x41400000],
    [0x14, 0x1, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x1, 0x1, 0x1, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x1, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x1, 0x1, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x4, 0x4, 0x4, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x14, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x3, 0x3, 0x3, 0x0, 0x4, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x3, 0x3, 0x3, 0x0, 0x8, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x1, 0x1, 0x1, 0xbfc00000, 0x2, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x4, 0x0, 0x1, 0x1, 0x2, 0x0, 0x41400000],
    [0x15, 0x1, 0x1, 0x1, 0xbf000000, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x4, 0x4, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x15, 0x3, 0x3, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    // #3431: remaining two pixel-shader static samplers (linear mirror, point clamp/clamp/wrap)
    [0x15, 0x2, 0x2, 0x2, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
    [0x0, 0x3, 0x3, 0x1, 0x0, 0x1, 0x1, 0x0, 0x0, 0x41400000],
];

/// Anisotropic entries of [`TITLE`] at 16x, primed after [`TITLE`] when 16x AF
/// is enabled so non-anisotropic pipelines retain existing cached blobs.
const TITLE_ANISO16: [Words; 4] = [
    [0x55, 0x1, 0x1, 0x1, 0x0, 0x10, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x4, 0x4, 0x4, 0x0, 0x10, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x3, 0x3, 0x3, 0x0, 0x10, 0x1, 0x0, 0x0, 0x41400000],
    [0x55, 0x1, 0x1, 0x1, 0xbfc00000, 0x10, 0x1, 0x0, 0x0, 0x41400000],
];

/// Quantised negative mip LOD bias (in 1/8-LOD steps) for opt-in static sampler
/// sharpening (`VICTORY_MIP_BIAS_STATIC`).
///
/// - `VICTORY_MIP_BIAS_STATIC=1` / `on` / `true`: defaults to `-0.5` (or the
///   explicit numeric offset from `VICTORY_MIP_BIAS` when set).
/// - `VICTORY_MIP_BIAS_STATIC=<number>`: that offset (clamped to `[-16, 16]`,
///   quantised to 1/8 LOD).
/// - Unset / `0` / `off`: `0.0` (static samplers untouched).
fn parse_static_bias(static_val: Option<&str>, global_val: Option<&str>) -> f32 {
    let quantise = |v: f32| -> f32 {
        if !v.is_finite() {
            return 0.0;
        }
        let clamped = v.clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX);
        let q = (clamped * 8.0).round() / 8.0;
        if q == 0.0 { 0.0 } else { q }
    };
    let Some(raw) = static_val.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0.0;
    };
    if raw == "0" || raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("false") {
        return 0.0;
    }
    if raw == "1" || raw.eq_ignore_ascii_case("on") || raw.eq_ignore_ascii_case("true") {
        if let Some(g) = global_val.and_then(|s| s.trim().parse::<f32>().ok()).filter(|v| v.is_finite()) {
            return quantise(g);
        }
        return -0.5;
    }
    raw.parse::<f32>().ok().map_or(0.0, quantise)
}

fn static_mip_bias() -> f32 {
    static BIAS: OnceLock<f32> = OnceLock::new();
    *BIAS.get_or_init(|| {
        let s = std::env::var("VICTORY_MIP_BIAS_STATIC").ok();
        let g = std::env::var(crate::mip_bias::SWITCH).ok();
        let bias = parse_static_bias(s.as_deref(), g.as_deref());
        if bias != 0.0 {
            tracing::info!(bias, "static samplers: negative mip LOD bias active (VICTORY_MIP_BIAS_STATIC)");
        }
        bias
    })
}

/// Whether a static sampler is eligible for negative mip LOD bias:
/// non-comparison, non-min/max reduction, non-flat LOD range, and bilinear/anisotropic.
fn eligible_for_bias(filter: u32, min_lod: f32, max_lod: f32) -> bool {
    let reduction = (filter >> 7) & 3;
    if reduction != 0 {
        return false;
    }
    if min_lod >= max_lod {
        return false;
    }
    // Same filter gate as `mip_bias::apply`: skip pure point samplers (`filter & 0x40 == 0 && filter & 0x14 == 0`).
    (filter & 0x40) != 0 || (filter & 0x14) != 0
}

fn apply_bias_to_words(mut w: Words, offset: f32) -> Words {
    if offset == 0.0 {
        return w;
    }
    let min_lod = f32::from_bits(w[8]);
    let max_lod = f32::from_bits(w[9]);
    if !eligible_for_bias(w[0], min_lod, max_lod) {
        return w;
    }
    let cur = f32::from_bits(w[4]);
    let cur = if cur.is_nan() { 0.0 } else { cur };
    let next = (cur + offset).clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX);
    let next = (next * 8.0).round() / 8.0;
    w[4] = if next == 0.0 { 0.0f32.to_bits() } else { next.to_bits() };
    w
}

fn listed(aniso16: bool, mip_bias: f32) -> Vec<Words> {
    let more: &[Words] = if aniso16 { &TITLE_ANISO16 } else { &[] };
    let mut out: Vec<Words> = TITLE.iter().chain(more).copied().collect();
    if mip_bias != 0.0 {
        let base_len = out.len();
        for i in 0..base_len {
            let biased = apply_bias_to_words(out[i], mip_bias);
            if !out.contains(&biased) {
                out.push(biased);
            }
        }
    }
    out
}

pub(crate) fn asked(samplers: &[StaticSampler]) -> Vec<StaticSampler> {
    raised(samplers, crate::sampler::aniso16(), static_mip_bias())
}

fn raised(samplers: &[StaticSampler], aniso16: bool, mip_bias: f32) -> Vec<StaticSampler> {
    let one = |s: &StaticSampler| {
        let mut out = StaticSampler {
            max_anisotropy: crate::sampler::ratio(s.filter, s.max_anisotropy, aniso16 && s.max_anisotropy > 1),
            ..*s
        };
        if mip_bias != 0.0 && eligible_for_bias(out.filter, out.min_lod, out.max_lod) {
            let cur = if out.mip_lod_bias.is_nan() { 0.0 } else { out.mip_lod_bias };
            let next = (cur + mip_bias).clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX);
            let next = (next * 8.0).round() / 8.0;
            out.mip_lod_bias = if next == 0.0 { 0.0 } else { next };
        }
        out
    };
    samplers.iter().map(one).collect()
}

/// Part of the name of every blob with static samplers ([`places`]). Bumped
/// when a release must pass over earlier blobs with static samplers on native
/// Windows NVIDIA without touching serialized root signatures or the driver's
/// own shader cache.
const GENERATION: u32 = 1;

/// The samplers made, by place, and their root signatures: kept, so that the
/// driver keeps the places.
struct Made {
    samplers: Vec<Words>,
    listed: usize,
    _roots: Vec<ID3D12RootSignature>,
}

// SAFETY: D3D12 objects are free-threaded; these are only held.
unsafe impl Send for Made {}

/// Set by [`prime`] where the order matters (NVIDIA, native Windows).
static MADE: OnceLock<Mutex<Made>> = OnceLock::new();

/// Makes the title's samplers in their order. Called right after the device
/// is made, before anything else has a static sampler.
pub(crate) fn prime(device: &ID3D12Device) {
    if crate::host::on_wine() || !nvidia(device) {
        return;
    }
    let samplers = listed(crate::sampler::aniso16(), static_mip_bias());
    let mut roots = Vec::with_capacity(samplers.len());
    for w in &samplers {
        match root_with(device, w) {
            Ok(root) => roots.push(root),
            Err(e) => {
                tracing::warn!(error = %e, sampler = ?w, "static samplers: one was refused, pipelines with any are not kept");
                let _ = MADE.set(Mutex::new(Made { samplers: Vec::new(), listed: 0, _roots: roots }));
                return;
            }
        }
    }
    tracing::info!(samplers = roots.len(), "static samplers: made first, in a fixed order (NVIDIA)");
    let _ = MADE.set(Mutex::new(Made { listed: samplers.len(), samplers, _roots: roots }));
}

/// What the name of a blob takes besides its root signature: the places of
/// its samplers. Empty without samplers and where the order does not matter.
/// For a sampler not in the listed table the place is this run's own, and so is the
/// name: a later run never reads the blob. Call before the root signature is
/// made.
pub(crate) fn places(device: &ID3D12Device, samplers: &[StaticSampler]) -> Vec<u8> {
    let Some(made) = MADE.get().filter(|_| !samplers.is_empty()) else {
        return Vec::new();
    };
    let mut made = made.lock().unwrap_or_else(|e| e.into_inner());
    let Made { samplers: list, listed, _roots: roots } = &mut *made;
    places_in(
        list,
        *listed,
        samplers,
        || {
            RUN_OWN.set(true);
            run()
        },
        |w| match root_with(device, w) {
            Ok(root) => roots.push(root),
            Err(e) => tracing::warn!(error = %e, "static samplers: refused"),
        },
    )
}

thread_local! {
    /// A name [`places`] made on this thread since [`take_run_own`] holds
    /// this run's own number.
    static RUN_OWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a name [`places`] made on this thread since the last call holds
/// this run's own number: its blob is never read in a later run, which must
/// not pass the pipeline over for it (`super::manifest`).
pub(crate) fn take_run_own() -> bool {
    RUN_OWN.replace(false)
}

/// What [`places`] puts in this run's names, for the identity of the
/// pipelines' warm manifest (`super::manifest`): nothing where the order does
/// not matter, the places of [`TITLE`] when [`prime`] made it whole, or this
/// run's own places when it refused one.
pub(crate) fn identity() -> &'static [u8] {
    let Some(made) = MADE.get() else {
        return b"unordered";
    };
    let made = made.lock().unwrap_or_else(|e| e.into_inner());
    if made.samplers.starts_with(&TITLE) {
        b"title places"
    } else {
        b"this run's places"
    }
}

fn places_in(
    made: &mut Vec<Words>,
    listed: usize,
    samplers: &[StaticSampler],
    run: impl Fn() -> u128,
    mut unlisted: impl FnMut(&Words),
) -> Vec<u8> {
    let mut places = Vec::with_capacity(samplers.len());
    for s in samplers {
        let w = words(s);
        let place = made.iter().position(|m| *m == w).unwrap_or_else(|| {
            tracing::warn!(sampler = ?w, "static samplers: one not in the list, its pipelines are compiled at every start");
            unlisted(&w);
            made.push(w);
            made.len() - 1
        });
        places.push((place as u32, (place >= listed).then(&run)));
    }
    encode(&places)
}

fn encode(places: &[(u32, Option<u128>)]) -> Vec<u8> {
    if places.is_empty() {
        return Vec::new();
    }
    let mut name = b"sampler places".to_vec();
    name.extend(GENERATION.to_le_bytes());
    for &(place, run) in places {
        name.extend(place.to_le_bytes());
        if let Some(run) = run {
            name.extend(run.to_le_bytes());
        }
    }
    name
}

fn run() -> u128 {
    static RUN: OnceLock<u128> = OnceLock::new();
    *RUN.get_or_init(|| std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_nanos()) ^ u128::from(std::process::id()) << 96)
}

fn nvidia(device: &ID3D12Device) -> bool {
    // SAFETY: plain calls on live objects.
    unsafe {
        CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
            .and_then(|a| a.GetDesc1())
            .is_ok_and(|d| d.VendorId == 0x10de)
    }
}

fn words(s: &StaticSampler) -> Words {
    let [u, v, w] = s.address;
    [
        s.filter,
        u,
        v,
        w,
        s.mip_lod_bias.to_bits(),
        s.max_anisotropy,
        s.comparison,
        s.border,
        s.min_lod.to_bits(),
        s.max_lod.to_bits(),
    ]
}

fn root_with(device: &ID3D12Device, w: &Words) -> windows::core::Result<ID3D12RootSignature> {
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER(w[0] as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(w[1] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(w[2] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(w[3] as i32),
        MipLODBias: f32::from_bits(w[4]),
        MaxAnisotropy: w[5],
        ComparisonFunc: D3D12_COMPARISON_FUNC(w[6] as i32),
        BorderColor: D3D12_STATIC_BORDER_COLOR(w[7] as i32),
        MinLOD: f32::from_bits(w[8]),
        MaxLOD: f32::from_bits(w[9]),
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let desc = D3D12_ROOT_SIGNATURE_DESC { NumStaticSamplers: 1, pStaticSamplers: &sampler, ..Default::default() };
    // SAFETY: the description points at `sampler`, which lives through the
    // call; the blob is read before it is released.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sampler(w: &Words) -> StaticSampler {
        StaticSampler {
            filter: w[0],
            address: [w[1], w[2], w[3]],
            mip_lod_bias: f32::from_bits(w[4]),
            max_anisotropy: w[5],
            comparison: w[6],
            border: w[7],
            min_lod: f32::from_bits(w[8]),
            max_lod: f32::from_bits(w[9]),
        }
    }

    #[test]
    fn the_titles_samplers_are_distinct() {
        let distinct: std::collections::HashSet<_> = TITLE.iter().collect();
        assert_eq!(distinct.len(), TITLE.len());
    }

    #[test]
    fn places_lookup_encodes_title_and_unlisted_with_generation() {
        use std::cell::Cell;
        let root = b"a serialized root signature".as_slice();
        let named = |places: &[u8]| super::super::blobs::name("compute", &[root, places].concat(), &[b"code"], "");
        let tag = |places: &[u32]| {
            let mut bytes = b"sampler places".to_vec();
            bytes.extend(GENERATION.to_le_bytes());
            places.iter().for_each(|p| bytes.extend(p.to_le_bytes()));
            bytes
        };
        let run_id = 0x0123_4567_89ab_cdef_0011_2233_4455_6677u128;
        let runs = Cell::new(0);
        let run = || {
            runs.set(runs.get() + 1);
            run_id
        };
        let made_now = Cell::new(0);
        let mut made = TITLE.to_vec();

        for (i, w) in TITLE.iter().enumerate() {
            let now = places_in(&mut made, TITLE.len(), &[sampler(w)], run, |_| made_now.set(made_now.get() + 1));
            assert_eq!(now, tag(&[i as u32]));
        }
        let two = places_in(&mut made, TITLE.len(), &[sampler(&TITLE[3]), sampler(&TITLE[5])], run, |_| unreachable!());
        assert_eq!(two, tag(&[3, 5]));
        assert_eq!((runs.get(), made_now.get(), made.len()), (0, 0, TITLE.len()));

        let mut other = TITLE[0];
        other[4] = 0.25f32.to_bits();
        let first = places_in(&mut made, TITLE.len(), &[sampler(&TITLE[2]), sampler(&other)], run, |w| {
            assert_eq!(*w, other);
            made_now.set(made_now.get() + 1);
        });
        let mut own = tag(&[2, TITLE.len() as u32]);
        own.extend(run_id.to_le_bytes());
        assert_eq!(first, own);
        assert_eq!((runs.get(), made_now.get(), made.len(), made[TITLE.len()]), (1, 1, TITLE.len() + 1, other));
        assert!(places_in(&mut made, TITLE.len(), &[], run, |_| unreachable!()).is_empty());
        assert_eq!(named(&[]), super::super::blobs::name("compute", root, &[b"code"], ""));
    }

    #[test]
    fn static_mip_bias_parses_quantises_and_stays_listed_for_blob_caching() {
        assert_eq!(parse_static_bias(None, None), 0.0);
        assert_eq!(parse_static_bias(Some("0"), Some("-1.0")), 0.0);
        assert_eq!(parse_static_bias(Some("off"), Some("-1.0")), 0.0);
        assert_eq!(parse_static_bias(Some("1"), None), -0.5);
        assert_eq!(parse_static_bias(Some("1"), Some("-0.8")), -0.75);
        assert_eq!(parse_static_bias(Some("-0.6"), None), -0.625);
        assert_eq!(parse_static_bias(Some("-99"), None), -16.0);

        // Eligible linear/aniso samplers receive the bias; comparison and point samplers do not.
        let bias = -0.5;
        let all_listed = listed(true, bias);
        let listed_count = all_listed.len();
        assert!(listed_count > TITLE.len() + TITLE_ANISO16.len());
        // Original TITLE prefix is preserved in exact slot order.
        assert_eq!(&all_listed[..TITLE.len()], &TITLE);

        let all_samplers: Vec<StaticSampler> = TITLE.iter().map(sampler).collect();
        let biased_samplers = raised(&all_samplers, true, bias);

        // Every biased static sampler produced by `raised` must hit the primed table (no RUN_OWN fallback).
        let mut made = all_listed.clone();
        let mut unlisted = 0usize;
        let _ = places_in(&mut made, listed_count, &biased_samplers, || panic!("unexpected RUN_OWN"), |_| {
            unlisted += 1;
        });
        assert_eq!(unlisted, 0, "all biased static samplers must be pre-registered");

        // Index 0 is linear clamp (0x15): biased by -0.5.
        assert_eq!(biased_samplers[0].mip_lod_bias, -0.5);
        // Index 2 is point clamp (0x0): untouched.
        assert_eq!(biased_samplers[2].mip_lod_bias, 0.0);
        // Index 4 is comparison linear (0x95): untouched.
        assert_eq!(biased_samplers[4].mip_lod_bias, 0.0);
    }
}

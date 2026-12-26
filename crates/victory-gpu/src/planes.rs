//! The display planes of a present, drawn into the window's back buffer.
//!
//! The title hands the display one or two planes with each present
//! (`frame_end`): its back buffer, and, where its video settings ask for a
//! user interface of its own size (its Series S preset does), a second
//! back buffer that its HUD phase draws the whole interface into: start
//! screen, menus, map, HUD (`pass_rphase_hud_postfx_q`; with one plane it
//! draws the interface into a target of its own and lays that over its
//! back buffer itself). Each plane covers the whole screen (the placement
//! it passes is the constant 0, 0, 1, 1) whatever its size, and the
//! console's display lays them over each other.
//!
//! The window's back buffer has the first plane's resolution. Later planes
//! are sampled over the full buffer and blended in the order the title
//! gives them, so a 4K interface scales to a 1080p scene. The interface is
//! premultiplied by its alpha when drawn into its cleared target, so the
//! composition uses blend factors one and one minus source alpha.
//!
//! Not read in the title: the blend its own one-plane path uses for the
//! same picture, and the order under an HDR output mode, where `frame_end`
//! gives the interface first (the layer reports no such mode).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// Rec. 709 luminance weights, warmth/tint stops, and highlight fade parameters
/// for the opt-in natural-light colour filter (`VICTORY_COLOUR_FILTER=1`),
/// applied strictly to the world plane (`!blend`), never to UI planes.
const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];
const WARMTH: [f32; 3] = [-0.396, 0.0, 0.465];
const TINT: f32 = -0.4;

/// User-facing natural-light colour filter settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ColourAsked {
    pub temperature: f32,
    pub tint: f32,
    pub saturation: f32,
    pub vibrance: f32,
    pub contrast: f32,
    pub highlights: f32,
}

impl ColourAsked {
    /// Measured natural-light defaults (neutralises the title's warm yellow-green cast).
    pub(crate) const DEFAULT: Self = Self {
        temperature: 1.0,
        tint: 0.0,
        saturation: 1.0,
        vibrance: 0.35,
        contrast: 1.12,
        highlights: 0.7,
    };

    const KEYS: [(&'static str, f32, f32); 6] = [
        ("temperature", -2.0, 2.0),
        ("tint", -1.0, 1.0),
        ("saturation", 0.0, 2.0),
        ("vibrance", -1.0, 1.0),
        ("contrast", 0.5, 1.5),
        ("highlights", 0.0, 1.0),
    ];

    fn slot(&mut self, key: &str) -> Option<&mut f32> {
        Some(match key {
            "temperature" => &mut self.temperature,
            "tint" => &mut self.tint,
            "saturation" => &mut self.saturation,
            "vibrance" => &mut self.vibrance,
            "contrast" => &mut self.contrast,
            "highlights" => &mut self.highlights,
            _ => return None,
        })
    }

    /// Parses comma- or newline-separated `key=number` overrides over [`Self::DEFAULT`].
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let mut asked = Self::DEFAULT;
        for (idx, raw) in text.split(['\n', ',', ';']).enumerate() {
            let entry = raw.split('#').next().unwrap_or("").trim();
            if entry.is_empty() {
                continue;
            }
            let (key, val) = entry
                .split_once('=')
                .ok_or_else(|| format!("entry {}: `{entry}` is not `key=number`", idx + 1))?;
            let key = key.trim();
            let value: f32 = val
                .trim()
                .parse()
                .map_err(|_| format!("entry {}: `{}` is not a number", idx + 1, val.trim()))?;
            if !value.is_finite() {
                return Err(format!("entry {}: {key} must be finite", idx + 1));
            }
            let (_, low, high) = Self::KEYS
                .iter()
                .find(|(name, ..)| *name == key)
                .ok_or_else(|| format!("entry {}: unknown key `{key}`", idx + 1))?;
            if !(*low..=*high).contains(&value) {
                return Err(format!("entry {}: {key}={value} is outside {low}..={high}", idx + 1));
            }
            *asked.slot(key).expect("every key in KEYS has a slot") = value;
        }
        Ok(asked)
    }
}

/// Precomputed GPU colour-grade parameters (white-balance gains normalised to unit luma).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ColourGrade {
    gains: [f32; 3],
    highlights: f32,
    saturation: f32,
    vibrance: f32,
    contrast: f32,
}

impl ColourGrade {
    pub(crate) fn new(asked: ColourAsked) -> Option<Self> {
        let stops = [0, 1, 2].map(|k| asked.temperature * WARMTH[k] + if k == 1 { asked.tint * TINT } else { 0.0 });
        let raw = stops.map(f32::exp2);
        let luma: f32 = (0..3).map(|k| raw[k] * LUMA[k]).sum();
        let gains = raw.map(|g| g / luma);
        let neutral = gains.iter().all(|g| (g - 1.0).abs() < 1.0e-6)
            && asked.saturation == 1.0
            && asked.vibrance == 0.0
            && asked.contrast == 1.0;
        (!neutral).then_some(Self {
            gains,
            highlights: asked.highlights,
            saturation: asked.saturation,
            vibrance: asked.vibrance,
            contrast: asked.contrast,
        })
    }

    fn constants(self) -> [u32; 7] {
        [
            self.gains[0],
            self.gains[1],
            self.gains[2],
            self.highlights,
            self.saturation,
            self.vibrance,
            self.contrast,
        ]
        .map(f32::to_bits)
    }
}

static COLOUR_FILTER_LIVE: AtomicBool = AtomicBool::new(false);
static COLOUR_FILTER_INIT: OnceLock<Option<ColourGrade>> = OnceLock::new();

fn parse_colour_env(raw: &str) -> (bool, Option<ColourGrade>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("false") {
        return (false, None);
    }
    if trimmed == "1" || trimmed.eq_ignore_ascii_case("on") || trimmed.eq_ignore_ascii_case("true") {
        return (true, ColourGrade::new(ColourAsked::DEFAULT));
    }
    match ColourAsked::parse(trimmed) {
        Ok(asked) => (true, ColourGrade::new(asked)),
        Err(why) => {
            tracing::warn!("VICTORY_COLOUR_FILTER refused ({why}); using natural-light defaults");
            (true, ColourGrade::new(ColourAsked::DEFAULT))
        }
    }
}

fn colour_grade() -> Option<ColourGrade> {
    let configured = *COLOUR_FILTER_INIT.get_or_init(|| {
        let (on, grade) = std::env::var("VICTORY_COLOUR_FILTER")
            .ok()
            .map_or((false, None), |v| parse_colour_env(&v));
        COLOUR_FILTER_LIVE.store(on && grade.is_some(), Ordering::Relaxed);
        if on && let Some(g) = grade {
            tracing::info!(?g, "present planes: natural-light colour filter enabled (VICTORY_COLOUR_FILTER)");
        }
        grade
    });
    COLOUR_FILTER_LIVE.load(Ordering::Relaxed).then(|| configured.or_else(|| ColourGrade::new(ColourAsked::DEFAULT))).flatten()
}

/// Live toggle for the scene-only natural-light colour filter.
#[allow(dead_code)]
pub(crate) fn set_colour_filter(enabled: bool) {
    let _ = colour_grade();
    COLOUR_FILTER_LIVE.store(enabled, Ordering::Relaxed);
}

#[allow(dead_code)]
pub(crate) fn colour_filter_enabled() -> bool {
    colour_grade().is_some()
}

/// Number of 32-bit root constants passed in `cbuffer Params : register(b0)`.
const ROOT_CONSTANTS: u32 = 9;

const SOURCE: &str = r#"
Texture2D<float4> plane : register(t0);
SamplerState stretch : register(s0);
cbuffer Params : register(b0) {
    float paper_white_nits;
    uint flags;
    float grade_gain_r;
    float grade_gain_g;
    float grade_gain_b;
    float grade_highlights;
    float grade_saturation;
    float grade_vibrance;
    float grade_contrast;
};
struct Corner {
    float4 at : SV_Position;
    float2 uv : TEXCOORD0;
};
Corner corner(uint i : SV_VertexID) {
    Corner c;
    c.uv = float2(float(i & 1), float(i >> 1)) * 2.0;
    c.at = float4(c.uv.x * 2.0 - 1.0, 1.0 - c.uv.y * 2.0, 0.0, 1.0);
    return c;
}
float3 srgb_to_linear(float3 v) {
    v = saturate(v);
    return v * (v * (v * 0.305306011 + 0.682171111) + 0.012522878);
}
float3 linear_to_srgb(float3 v) {
    v = saturate(v);
    float3 s1 = sqrt(v);
    float3 s2 = sqrt(s1);
    float3 s3 = sqrt(s2);
    return max(0.0, 0.662002687 * s1 + 0.684122060 * s2 - 0.323583601 * s3 - 0.0225411470 * v);
}
float3 pq_to_nits(float3 e) {
    float3 p = pow(saturate(e), 1.0 / 78.84375);
    return 10000.0 * pow(max(p - 0.8359375, 0.0) / max(18.8515625 - 18.6875 * p, 1e-6), 1.0 / 0.1593017578125);
}
float3 linear_to_pq(float3 nits) {
    float3 y = saturate(nits * 0.0001);
    float3 p = pow(y, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}
float3 bt709_to_bt2020(float3 c) {
    return float3(
        0.6274039 * c.r + 0.3292830 * c.g + 0.0433131 * c.b,
        0.0690973 * c.r + 0.9195404 * c.g + 0.0113623 * c.b,
        0.0163914 * c.r + 0.0880133 * c.g + 0.8955953 * c.b
    );
}
float3 bt2020_to_bt709(float3 c) {
    return float3(
        1.6604910 * c.r - 0.5876411 * c.g - 0.0728499 * c.b,
        -0.1245505 * c.r + 1.1328999 * c.g - 0.0083494 * c.b,
        -0.0181508 * c.r - 0.1005789 * c.g + 1.1187297 * c.b
    );
}
float3 grade_linear(float3 c) {
    static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);
    float3 grade_gains = float3(grade_gain_r, grade_gain_g, grade_gain_b);
    float l = max(dot(c, LUMA), 0.0);
    float fade = saturate((pow(l, 1.0 / 2.2) - 0.6) / 0.4);
    float kept = 1.0 - grade_highlights * fade;
    c *= 1.0 + (grade_gains - 1.0) * kept;
    l = dot(c, LUMA);
    float cmax = max(c.r, max(c.g, c.b));
    float cmin = min(c.r, min(c.g, c.b));
    float s = (cmax - cmin) / max(cmax, 1e-6);
    float factor = grade_saturation * (1.0 + grade_vibrance * (1.0 - s));
    return saturate(l + (c - l) * factor);
}
float3 grade_curve(float3 e) {
    e = saturate(e);
    float3 a = pow(max(e, 1e-8), grade_contrast);
    float3 b = pow(max(1.0 - e, 1e-8), grade_contrast);
    return a / max(a + b, 1e-6);
}
float4 texel(Corner c) : SV_Target {
#if defined(PLANE_COPY_1TO1)
    return plane.Load(int3(c.at.xy, 0));
#elif defined(PLANE_COPY_SCALED)
    return plane.Sample(stretch, c.uv);
#elif defined(PLANE_UI_BLEND)
    float4 col = plane.Sample(stretch, c.uv);
    if ((flags & 4u) != 0u && dot(col, col) == 0.0) {
        discard;
    }
    if ((flags & 2u) != 0u) {
        float alpha = saturate(col.a);
        float3 straight = col.rgb / max(alpha, 1e-4);
        float3 lin709 = pow(saturate(straight), 2.2);
        float3 lin2020 = bt709_to_bt2020(lin709);
        col.rgb = linear_to_pq(lin2020 * paper_white_nits) * alpha;
        col.a = alpha;
    }
    return col;
#else
    float4 col = plane.Sample(stretch, c.uv);
    // flags & 4: blended UI plane. Skip empty transparent pixels before PQ math or ROP writes.
    if ((flags & 4u) != 0u && dot(col, col) == 0.0) {
        discard;
    }
    // flags & 2: SDR UI plane over HDR10 PQ back buffer (un-premultiply before sRGB->PQ, then re-premultiply)
    if ((flags & 2u) != 0u) {
        float alpha = saturate(col.a);
        float3 straight = col.rgb / max(alpha, 1e-4);
        float3 lin709 = pow(saturate(straight), 2.2);
        float3 lin2020 = bt709_to_bt2020(lin709);
        col.rgb = linear_to_pq(lin2020 * paper_white_nits) * alpha;
        col.a = alpha;
        return col;
    }
    // flags & 8: opt-in natural-light colour filter on the world plane only (never UI).
    if ((flags & 8u) != 0u) {
        if ((flags & 1u) != 0u) {
            float white = max(paper_white_nits, 1.0);
            float3 light = max(bt2020_to_bt709(pq_to_nits(col.rgb)) / white, 0.0);
            float scale = max(1.0, max(light.r, max(light.g, light.b)));
            float3 graded = grade_linear(light / scale);
            [branch]
            if (abs(grade_contrast - 1.0) > 1e-5) {
                graded = srgb_to_linear(grade_curve(linear_to_srgb(graded)));
            }
            col.rgb = linear_to_pq(max(bt709_to_bt2020(graded * scale), 0.0) * white);
        } else {
            float3 graded = grade_linear(srgb_to_linear(col.rgb));
            col.rgb = linear_to_srgb(graded);
            [branch]
            if (abs(grade_contrast - 1.0) > 1e-5) {
                col.rgb = grade_curve(col.rgb);
            }
        }
    }
    return col;
#endif
}
"#;

/// Views of planes, in a heap of ours used as a ring: a view lasts until
/// its list has run, and a present records one for each plane it draws.
const VIEWS: u32 = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaneVariant {
    Full,
    Copy1to1,
    CopyScaled,
    UiBlend,
}

impl PlaneVariant {
    const fn index(self) -> usize {
        match self {
            PlaneVariant::Full => 0,
            PlaneVariant::Copy1to1 => 1,
            PlaneVariant::CopyScaled => 2,
            PlaneVariant::UiBlend => 3,
        }
    }
}

fn format_slot(format: DXGI_FORMAT) -> Option<usize> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => Some(0),
        DXGI_FORMAT_B8G8R8A8_UNORM => Some(1),
        DXGI_FORMAT_R10G10B10A2_UNORM => Some(2),
        DXGI_FORMAT_R16G16B16A16_FLOAT => Some(3),
        _ => None,
    }
}

/// What the planes are drawn with: the heap of their views, the root
/// signature, cached shader bytecodes, and a pipeline for each `(format, blend, variant)`
/// (`None`: the host refused).
struct Pass {
    views_slice: [Option<ID3D12DescriptorHeap>; 1],
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    vs: Vec<u8>,
    ps_full: OnceLock<Option<Vec<u8>>>,
    ps_copy_1to1: OnceLock<Option<Vec<u8>>>,
    ps_copy_scaled: OnceLock<Option<Vec<u8>>>,
    ps_ui_blend: OnceLock<Option<Vec<u8>>>,
    /// Lock-free PSO slots indexed by `[format_slot][blend][variant]`.
    fast: [[[OnceLock<Option<ID3D12PipelineState>>; 4]; 2]; 4],
    made: Mutex<Vec<(i32, bool, PlaneVariant, Option<ID3D12PipelineState>)>>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| match Pass::new(device) {
        Ok(pass) => Some(pass),
        Err(e) => {
            tracing::warn!(error = %e, "present planes: nothing to draw them with, only the first is shown, if it has the window's size");
            None
        }
    })
    .as_ref()
}

impl Pass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Pass> {
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
        };
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: ROOT_CONSTANTS,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
        ];
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        // SAFETY: the description points at the live parameter, range and
        // sampler; the blob's bytes are used before it is dropped; plain
        // heap creation and queries.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            let vs = crate::host::compile(SOURCE, windows::core::s!("corner"), windows::core::s!("vs_5_1"))?;
            Ok(Pass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views_slice: [Some(views)],
                next: AtomicU32::new(0),
                root,
                vs,
                ps_full: OnceLock::new(),
                ps_copy_1to1: OnceLock::new(),
                ps_copy_scaled: OnceLock::new(),
                ps_ui_blend: OnceLock::new(),
                fast: std::array::from_fn(|_| std::array::from_fn(|_| std::array::from_fn(|_| OnceLock::new()))),
                made: Mutex::default(),
            })
        }
    }

    fn ps_bytecode(&self, variant: PlaneVariant) -> windows::core::Result<&[u8]> {
        use windows::core::s;
        let (slot, prefix) = match variant {
            PlaneVariant::Full => (&self.ps_full, ""),
            PlaneVariant::Copy1to1 => (&self.ps_copy_1to1, "#define PLANE_COPY_1TO1 1\n"),
            PlaneVariant::CopyScaled => (&self.ps_copy_scaled, "#define PLANE_COPY_SCALED 1\n"),
            PlaneVariant::UiBlend => (&self.ps_ui_blend, "#define PLANE_UI_BLEND 1\n"),
        };
        slot.get_or_init(|| {
            let src = if prefix.is_empty() {
                std::borrow::Cow::Borrowed(SOURCE)
            } else {
                std::borrow::Cow::Owned(format!("{prefix}{SOURCE}"))
            };
            crate::host::compile(&src, s!("texel"), s!("ps_5_1")).ok()
        })
        .as_deref()
        .ok_or_else(windows::core::Error::empty)
    }

    fn build_logged(
        &self,
        device: &ID3D12Device,
        format: DXGI_FORMAT,
        blend: bool,
        variant: PlaneVariant,
    ) -> Option<ID3D12PipelineState> {
        match self.make_variant(device, format, blend, variant) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(error = %e, format = format.0, blend, "present planes: no pipeline to draw one, it is not shown");
                None
            }
        }
    }

    /// The pipeline that draws into a target of `format`, blending over it
    /// (`blend`) or not, specialized for `variant`. Wait-free on common swapchain
    /// formats and never holds `self.made` across FXC/PSO compilation.
    fn pipeline_borrowed(
        &self,
        device: &ID3D12Device,
        format: DXGI_FORMAT,
        blend: bool,
        variant: PlaneVariant,
    ) -> Option<std::borrow::Cow<'_, ID3D12PipelineState>> {
        if let Some(f) = format_slot(format) {
            return self.fast[f][usize::from(blend)][variant.index()]
                .get_or_init(|| self.build_logged(device, format, blend, variant))
                .as_ref()
                .map(std::borrow::Cow::Borrowed);
        }
        {
            let made = self.made.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, _, _, pso)) = made.iter().find(|m| (m.0, m.1, m.2) == (format.0, blend, variant)) {
                return pso.clone().map(std::borrow::Cow::Owned);
            }
        }
        let built = self.build_logged(device, format, blend, variant);
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, _, pso)) = made.iter().find(|m| (m.0, m.1, m.2) == (format.0, blend, variant)) {
            return pso.clone().map(std::borrow::Cow::Owned);
        }
        made.push((format.0, blend, variant, built.clone()));
        built.map(std::borrow::Cow::Owned)
    }

    #[cfg(test)]
    fn make(&self, device: &ID3D12Device, format: DXGI_FORMAT, blend: bool) -> windows::core::Result<ID3D12PipelineState> {
        self.make_variant(device, format, blend, PlaneVariant::Full)
    }

    fn make_variant(
        &self,
        device: &ID3D12Device,
        format: DXGI_FORMAT,
        blend: bool,
        variant: PlaneVariant,
    ) -> windows::core::Result<ID3D12PipelineState> {
        let ps = self.ps_bytecode(variant)?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
        let mut blending = D3D12_BLEND_DESC::default();
        blending.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: blend.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let mut targets = [DXGI_FORMAT_UNKNOWN; 8];
        targets[0] = format;
        // SAFETY: the description points at live data through the call.
        unsafe {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&self.root),
                VS: code(&self.vs[..]),
                PS: code(ps),
                BlendState: blending,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: targets,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            device.CreateGraphicsPipelineState(&desc)
        }
    }
}

/// Records into `list`, a list of the layer's own, the draw of `plane`
/// over all of `back`: `back` a render target of `size` and `format`,
/// `plane` readable by pixel shaders and viewed as `viewed`; blended over
/// what `back` holds (`blend`) or in place of it. The draw sets the list's
/// descriptor heap, root signature, pipeline, target, viewport, scissor
/// and topology and puts none of them back. False if nothing was drawn.
pub(crate) fn record(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    plane: &ID3D12Resource,
    viewed: DXGI_FORMAT,
    blend: bool,
) -> bool {
    let Some(pass) = pass(&host.device) else { return false };
    let grade = (!blend).then(colour_grade).flatten();
    let variant = if blend {
        PlaneVariant::UiBlend
    } else if grade.is_some() {
        PlaneVariant::Full
    } else {
        // SAFETY: live plane resource.
        let pdesc = unsafe { plane.GetDesc() };
        if pdesc.Width == u64::from(size[0]) && pdesc.Height == size[1] {
            PlaneVariant::Copy1to1
        } else {
            PlaneVariant::CopyScaled
        }
    };
    let Some(pipeline) = pass.pipeline_borrowed(&host.device, format, blend, variant) else { return false };
    let slot = pass.next.fetch_add(1, Ordering::Relaxed) % VIEWS;
    let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: viewed,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: pass.cpu + (slot * pass.step) as usize };
    let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: pass.gpu + u64::from(slot * pass.step) };
    let target = host.rtv(0, Some(back), None);
    // SAFETY: an open list; a slot of our heap; live resources and objects
    // (the pass's own live as long as the process).
    unsafe {
        host.device.CreateShaderResourceView(plane, Some(&view), cpu);
        crate::shows::wrote(cpu, Some(plane), "as a pass's view of a plane");
        list.SetDescriptorHeaps(&pass.views_slice);
        list.SetGraphicsRootSignature(&pass.root);
        list.SetPipelineState(pipeline.as_ref());
        list.SetGraphicsRootDescriptorTable(0, gpu);
        if matches!(variant, PlaneVariant::Full | PlaneVariant::UiBlend) {
            let hdr = crate::hdr::hdr_active();
            let mut flags: u32 = if hdr && blend { 2 } else if hdr { 1 } else { 0 };
            if blend {
                flags |= 4;
            }
            if grade.is_some() {
                flags |= 8;
            }
            let grade_words = grade.map_or([0u32; 7], ColourGrade::constants);
            let constants = [
                crate::hdr::paper_white().to_bits(),
                flags,
                grade_words[0],
                grade_words[1],
                grade_words[2],
                grade_words[3],
                grade_words[4],
                grade_words[5],
                grade_words[6],
            ];
            list.SetGraphicsRoot32BitConstants(1, constants.len() as u32, constants.as_ptr().cast(), 0);
        }
        list.OMSetRenderTargets(1, Some(&target), false, None);
        list.RSSetViewports(&[D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: size[0] as f32,
            Height: size[1] as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]);
        list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: size[0] as i32, bottom: size[1] as i32 }]);
        list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4));
        list.DrawInstanced(3, 1, 0, 0);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planes_hlsl_compiles_for_vertex_and_pixel() {
        let vs = crate::host::compile(SOURCE, windows::core::s!("corner"), windows::core::s!("vs_5_1"))
            .expect("planes VS must compile under FXC vs_5_1");
        let ps = crate::host::compile(SOURCE, windows::core::s!("texel"), windows::core::s!("ps_5_1"))
            .expect("planes PS must compile under FXC ps_5_1");
        assert!(!vs.is_empty() && !ps.is_empty());
        assert!(SOURCE.contains("if ((flags & 4u) != 0u && dot(col, col) == 0.0)"));
        // Verify scalar cbuffer packing (no float3 padding beyond ROOT_CONSTANTS = 9 dwords).
        assert!(!SOURCE.contains("float3 grade_gains;"));
        assert!(SOURCE.contains("float grade_gain_r;"));
        if let Some(host) = crate::host::host() {
            let pass = Pass::new(&host.device).expect("planes Pass::new must succeed");
            for blend in [false, true] {
                pass.make(&host.device, DXGI_FORMAT_R8G8B8A8_UNORM, blend)
                    .unwrap_or_else(|e| panic!("planes PSO creation failed (blend={blend}): {e}"));
            }
        }
    }

    #[test]
    fn colour_filter_params_parse_and_normalise_white_balance() {
        let parsed = ColourAsked::parse("temperature=0.5, contrast=1.2 # comment\nvibrance=0.25").unwrap();
        assert_eq!(parsed.temperature, 0.5);
        assert_eq!(parsed.contrast, 1.2);
        assert_eq!(parsed.vibrance, 0.25);
        assert_eq!(parsed.tint, ColourAsked::DEFAULT.tint);

        let grade = ColourGrade::new(ColourAsked::DEFAULT).expect("default grade is active");
        let luma = grade.gains[0] * LUMA[0] + grade.gains[1] * LUMA[1] + grade.gains[2] * LUMA[2];
        assert!((luma - 1.0).abs() < 1e-5, "gains must preserve Rec. 709 luma, got {luma}");

        let neutral = ColourAsked {
            temperature: 0.0,
            tint: 0.0,
            saturation: 1.0,
            vibrance: 0.0,
            contrast: 1.0,
            highlights: 0.7,
        };
        assert!(ColourGrade::new(neutral).is_none());

        assert!(ColourAsked::parse("unknown=1.0").is_err());
        assert!(ColourAsked::parse("contrast=9.0").is_err());
        assert!(ColourAsked::parse("tint=NaN").is_err());

        assert!(!parse_colour_env("").0);
        assert!(!parse_colour_env("0").0);
        assert!(!parse_colour_env("off").0);
        assert!(parse_colour_env("1").1.is_some());
        assert!(parse_colour_env("temperature=0.8,vibrance=0.2").1.is_some());
    }
}

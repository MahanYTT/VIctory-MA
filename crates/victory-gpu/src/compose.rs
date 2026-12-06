//! Presented planes as one image: the console's display shows each plane's
//! source rectangle scaled into its place on the screen, and puts the
//! second (the interface) over the first (the scene). The game presents two
//! planes on Series S; a title with a dynamic resolution presents part of
//! its texture (`D3D12XBOX_PRESENT_PLANE_PARAMETERS::pSrcViewRects`).

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, s};

use crate::host::Host;

/// Display-space lift of dark scene pixels, before the interface is blended.
/// Zero preserves the title's output; the largest accepted lift is 0.3.
pub(crate) fn shadow_lift() -> f32 {
    std::env::var("VICTORY_SHADOW_LIFT")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 0.3)
}

/// The picture's exposure offset in EV (`VICTORY_EXPOSURE`): -2 to +2, 0 or unset is off.
pub(crate) fn exposure_ev() -> f32 {
    parse_exposure(std::env::var("VICTORY_EXPOSURE").ok().as_deref())
}

/// An EV offset from the switch's text: a finite number, clamped to -2..=2; anything else is 0.
fn parse_exposure(value: Option<&str>) -> f32 {
    value
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .clamp(-2.0, 2.0)
}

/// The factor on linear light for an offset of `ev` stops: +1 EV doubles it, -1 EV halves it.
pub(crate) fn exposure_scale(ev: f32) -> f32 {
    ev.exp2()
}

/// Whether the exposure offset is active: every present path then draws the picture
/// instead of copying it (a scale of 1 leaves the copy as it was).
pub(crate) fn exposure_active() -> bool {
    exposure_scale(exposure_ev()) != 1.0
}

/// How a whole, overlay-free plane of view format `view` is shown while the exposure
/// is active: a linear float plane is drawn alone and unclamped (`ps_single`); any other
/// goes through the plane composer (`ps`, with the SDR gamma 2.2 maths).
pub(crate) fn exposure_uses_single(view: DXGI_FORMAT) -> bool {
    view == DXGI_FORMAT_R16G16B16A16_FLOAT
}

/// Where a plane is shown: its source rectangle (pixels of its texture,
/// left, top, right, bottom; `None`: all of it) and its place on the screen
/// (fractions of it, the same order; `None`: all of it), as
/// `pSrcViewRects` and `pDestPlacementBase` give them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Placement {
    pub source: Option<[i32; 4]>,
    pub dest: Option<[f32; 4]>,
}

impl Placement {
    pub const WHOLE: Placement = Placement { source: None, dest: None };

    /// The texture shown whole over the whole screen.
    pub(crate) fn is_whole(&self, width: u64, height: u32) -> bool {
        self.uv(width, height) == [0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0]
    }

    /// The shader's constants: the source as texture coordinates, then the
    /// place on the screen.
    pub(crate) fn uv(&self, width: u64, height: u32) -> [f32; 8] {
        let source = if width == 0 || height == 0 {
            [0.0, 0.0, 1.0, 1.0]
        } else {
            let [w, h] = [width as f32, height as f32];
            self.source.map_or([0.0, 0.0, 1.0, 1.0], |[l, t, r, b]| {
                [l as f32 / w, t as f32 / h, r as f32 / w, b as f32 / h]
            })
        };
        let dest = self.dest.unwrap_or([0.0, 0.0, 1.0, 1.0]);
        [source[0], source[1], source[2], source[3], dest[0], dest[1], dest[2], dest[3]]
    }
}

/// Root constants: each plane's source and place (8 each), whether there
/// is a second plane, the shadow lift, the exposure scale (1 is off), and
/// HDR10 SDR paper-white nits (0 when presenting in SDR).
const CONSTANTS: u32 = 20;

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=20, b0, visibility=SHADER_VISIBILITY_PIXEL), DescriptorTable(SRV(t0, numDescriptors=2), visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
Texture2D<float4> scene : register(t0);
Texture2D<float4> over : register(t1);
SamplerState smooth_ : register(s0);
cbuffer Planes : register(b0) {
    float4 scene_source; float4 scene_place;
    float4 over_source; float4 over_place;
    uint has_over; float shadow_lift;
    float exposure; float paper_white;
};
static const float3x3 BT709_TO_BT2020 = {
    0.6274039, 0.3292830, 0.0433131,
    0.0690973, 0.9195404, 0.0113623,
    0.0163914, 0.0880133, 0.8955953,
};
float3 pq_to_linear(float3 pq) {
    float3 p = pow(max(pq, 0.0), 1.0 / 78.84375);
    float3 num = max(p - 0.8359375, 0.0);
    float3 den = max(18.8515625 - 18.6875 * p, 1e-6);
    return pow(num / den, 1.0 / 0.1593017578125) * 10000.0;
}
float3 linear_to_pq(float3 nits) {
    float3 y = saturate(nits / 10000.0);
    float3 p = pow(y, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}
struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; };
[RootSignature(RS)]
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.at = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}
// A plane at screen position `uv`: its source rectangle stretched over its
// place, nothing (zero) outside that place.
float4 plane(Texture2D<float4> t, float4 source, float4 place, float2 uv) {
    float2 f = (uv - place.xy) / (place.zw - place.xy);
    if (any(f < 0) || any(f > 1)) return 0;
    float2 sample_uv = lerp(source.xy, source.zw, f);
    if (any(source.xy != 0) || any(source.zw != 1)) {
        // The sampler clamps at the texture edge. When a crop is enlarged,
        // clamp at its outer texel centres so the filter stays inside it.
        uint width, height;
        t.GetDimensions(width, height);
        float2 half_texel = 0.5 / float2(width, height);
        sample_uv = clamp(sample_uv, source.xy + half_texel, source.zw - half_texel);
    }
    return t.SampleLevel(smooth_, sample_uv, 0);
}
[RootSignature(RS)]
// Bit-level NaN/Inf-safe saturate: map both NaN and ±Inf to 0.0 so neither
// turns pure white (`1.0` blowing up composition) or masks the scene via overlay alpha.
float clean1(float x) {
#if CLEAN
    return (asuint(x) & 0x7FFFFFFFu) >= 0x7F800000u ? 0.0 : saturate(x);
#else
    return saturate(x);
#endif
}
float3 clean(float3 x) {
    return float3(clean1(x.r), clean1(x.g), clean1(x.b));
}
float4 ps(V v) : SV_Target {
    float4 o = (has_over & 1u) != 0 ? plane(over, over_source, over_place, v.uv) : 0;
    if ((has_over & 2u) != 0) return float4(clean(o.rgb), clean1(o.a));
    float4 s = plane(scene, scene_source, scene_place, v.uv);
    if (paper_white > 0.0) {
        float3 scene_pq = clean(s.rgb);
        if (exposure != 1.0) {
            scene_pq = linear_to_pq(pq_to_linear(scene_pq) * exposure);
        }
        float a = clean1(o.a);
        if (a <= 0.0) {
            return float4(scene_pq, 1);
        }
        float3 scene_nits = pq_to_linear(scene_pq);
        // The sampled plane is premultiplied in SDR. Decode its straight
        // colour and apply alpha in the same luminance domain as the scene.
        float3 ui_nits = mul(BT709_TO_BT2020, pow(saturate(clean(o.rgb) / max(a, 1e-4)), 2.2))
            * (a * paper_white);
        return float4(linear_to_pq(ui_nits + scene_nits * (1.0 - a)), 1);
    }
    // VICTORY_EXPOSURE: scale linear light (gamma 2.2), before the lift and the interface.
    if (exposure != 1.0) {
        s.rgb = clean(pow(max(s.rgb, 0), 2.2) * exposure);
        s.rgb = pow(s.rgb, 1.0 / 2.2);
    }
    // Preserve bright and saturated highlights. The overlay is blended only
    // afterwards, so opaque phone/interface pixels retain their own colour.
    float dark = saturate(1.0 - 2.0 * max(s.r, max(s.g, s.b)));
    s.rgb += shadow_lift * dark * dark;
    return float4(clean(o.rgb + s.rgb * (1 - clean1(o.a))), 1);
}
// One plane alone, unclamped: what a copy into a swap chain of its family
// would show (a float swap chain keeps values above one).
[RootSignature(RS)]
float4 ps_single(V v) : SV_Target {
    float3 c = scene.SampleLevel(smooth_, v.uv, 0).rgb;
    if (exposure != 1.0) {
        if (paper_white > 0.0) {
            c = linear_to_pq(pq_to_linear(clean(c)) * exposure);
        } else {
            c *= exposure;
        }
    }
    return float4(c, 1);
}
"#;

/// Whether the composer's clamp keeps a NaN from coming out black
/// (`VICTORY_COMPOSE_NAN=0`: plain `saturate`, as before).
fn clean() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COMPOSE_NAN").is_none_or(|v| v != "0"))
}

/// Ring depth for Frame Generation plane copies (`BUFFER_UI_COLOR_AND_ALPHA` and
/// `BUFFER_HUDLESS_COLOR`), matching async execution + DLSS-G queue frames in flight.
const FG_PLANE_RING: usize = 4;

fn next_ring_slot(turn: &mut usize) -> usize {
    let slot = *turn % FG_PLANE_RING;
    *turn = turn.wrapping_add(1);
    slot
}

pub(crate) struct Composer {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    views: Vec<ID3D12DescriptorHeap>,
    interfaces: [InterfaceCopy; FG_PLANE_RING],
    scenes: [InterfaceCopy; FG_PLANE_RING],
    interface_turn: usize,
    scene_turn: usize,
    step: u32,
    format: DXGI_FORMAT,
}

#[derive(Default)]
struct InterfaceCopy {
    size: [u32; 2],
    texture: Option<ID3D12Resource>,
}

fn ensure_ring_plane(
    host: &Host,
    item: &mut InterfaceCopy,
    size: [u32; 2],
    flags: D3D12_RESOURCE_FLAGS,
    what: &str,
) -> Option<ID3D12Resource> {
    if size[0] == 0 || size[1] == 0 {
        return None;
    }
    if item.size != size || item.texture.is_none() {
        if let Some(old) = item.texture.take() {
            crate::host::retire(old);
        }
        item.size = [0, 0];
        match crate::streamline::texture(
            &host.device,
            size,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            flags,
            D3D12_RESOURCE_STATE_COPY_DEST.0 as u32,
        ) {
            Ok(texture) => {
                item.size = size;
                item.texture = Some(texture);
            }
            Err(error) => tracing::warn!(%error, ?size, "could not allocate the {what}"),
        }
    }
    item.texture.clone()
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Composer {}
// SAFETY: as above.
unsafe impl Sync for Composer {}

fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<ID3DBlob> {
    let source = format!("#define CLEAN {}\n{SOURCE}", u8::from(clean()));
    // The system's compiler, then DXC (`crate::hlsl::compile_for`).
    // SAFETY: both are NUL-terminated literals of our own.
    let (entry, target) = unsafe { (entry.to_string().unwrap_or_default(), target.to_string().unwrap_or_default()) };
    crate::hlsl::blob(&crate::hlsl::compile_for("compose", &source, &entry, &target)?)
}

impl Composer {
    pub(crate) fn new(host: &Host, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        Self::for_device(&host.device, format)
    }

    /// Draws the first plane alone into a swap chain of `format`: for a
    /// plane no swap chain can be copied from (the packed float formats).
    /// [`Composer::record`] is given that plane twice; the second is unread.
    pub(crate) fn single(host: &Host, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        Self::with_entry(&host.device, format, s!("ps_single"))
    }

    /// The back buffer format its pipeline draws into.
    pub(crate) fn format(&self) -> DXGI_FORMAT {
        self.format
    }

    fn for_device(
        device: &ID3D12Device,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Self> {
        Self::with_entry(device, format, s!("ps"))
    }

    fn with_entry(
        device: &ID3D12Device,
        format: DXGI_FORMAT,
        entry: PCSTR,
    ) -> windows::core::Result<Self> {
        let (vs, ps) = (
            compile(s!("vs"), s!("vs_5_1"))?,
            compile(entry, s!("ps_5_1"))?,
        );
        // SAFETY: the blobs' own bytes, alive through the calls.
        unsafe {
            let bytes = |b: &ID3DBlob| {
                std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())
            };
            crate::pipeline::samplers::know_own(device, bytes(&vs));
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes(&vs))?;
            let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE {
                pShaderBytecode: b.GetBufferPointer(),
                BytecodeLength: b.GetBufferSize(),
            };
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs),
                PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            desc.BlendState.RenderTarget[0].RenderTargetWriteMask =
                D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
            let pso = device.CreateGraphicsPipelineState(&desc)?;
            Ok(Composer {
                root,
                pso,
                views: Vec::new(),
                interfaces: std::array::from_fn(|_| InterfaceCopy::default()),
                scenes: std::array::from_fn(|_| InterfaceCopy::default()),
                interface_turn: 0,
                scene_turn: 0,
                step: device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV),
                format,
            })
        }
    }

    /// Put the title's interface in a writable plane the size of the back buffer.
    /// Both the compositor and FG then read the same UI, including Victory's own.
    pub(crate) fn copy_interface(
        &mut self,
        host: &Host,
        copy: &crate::host::HostList,
        slot: usize,
        source: (&ID3D12Resource, D3D12_RESOURCE_STATES),
        formats: [DXGI_FORMAT; 2],
        size: [u32; 2],
    ) -> Option<ID3D12Resource> {
        // A scene modified by shadow lift or exposure would no longer match the HUD-less tag.
        if shadow_lift() != 0.0 || exposure_active() || formats[0] != DXGI_FORMAT_R8G8B8A8_UNORM {
            return None;
        }
        // SAFETY: a live interface resource.
        let desc = unsafe { source.0.GetDesc() };
        let direct = desc.Width == u64::from(size[0])
            && desc.Height == size[1]
            && desc.MipLevels == 1
            && formats[1] == DXGI_FORMAT_R8G8B8A8_UNORM;
        // Constant-sized heaps for two draws: they must not overwrite each other's SRVs.
        self.ensure_slot(host, slot * 2 + usize::from(!direct)).ok()?;
        let ring_slot = next_ring_slot(&mut self.interface_turn);
        let texture = ensure_ring_plane(
            host,
            &mut self.interfaces[ring_slot],
            size,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            "combined frame generation interface",
        )?;
        copy.keep(&texture);
        copy.keep(source.0);
        let list = &copy.list;
        use crate::host::transition;
        let read = if direct { D3D12_RESOURCE_STATE_COPY_SOURCE } else { D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE };
        // SAFETY: live textures and an open list. The copy path has matching extents
        // and formats. The monotonic 4-slot ring keeps prior FG interfaces intact.
        unsafe {
            if source.1 != read {
                list.ResourceBarrier(&[transition(source.0, source.1, read)]);
            }
            if direct {
                list.CopyResource(&texture, source.0);
            } else {
                list.ResourceBarrier(&[transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                let plane = (source.0, formats[1], Placement::WHOLE);
                self.draw(host, slot * 2 + 1, list, plane, Some(plane), (&texture, (size[0], size[1])), true);
                list.ResourceBarrier(&[transition(&texture, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST)]);
                static SIZED: std::sync::Once = std::sync::Once::new();
                SIZED.call_once(|| tracing::info!(source = ?[desc.Width, u64::from(desc.Height)], output = ?size, "scaled the interface plane to the frame generation output"));
            }
            if source.1 != read {
                list.ResourceBarrier(&[transition(source.0, read, source.1)]);
            }
        }
        Some(texture)
    }

    /// Snapshot the HUD-less scene plane into a 4-slot ring so DLSS Frame
    /// Generation never reads a live base plane overwritten in flight.
    pub(crate) fn copy_scene(
        &mut self,
        host: &Host,
        copy: &crate::host::HostList,
        source: (&ID3D12Resource, D3D12_RESOURCE_STATES),
        format: DXGI_FORMAT,
        size: [u32; 2],
    ) -> Option<ID3D12Resource> {
        if shadow_lift() != 0.0 || exposure_active() || format != DXGI_FORMAT_R8G8B8A8_UNORM {
            return None;
        }
        // SAFETY: a live base scene resource.
        let desc = unsafe { source.0.GetDesc() };
        if desc.Width != u64::from(size[0])
            || desc.Height != size[1]
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
        {
            return None;
        }
        let ring_slot = next_ring_slot(&mut self.scene_turn);
        let texture = ensure_ring_plane(
            host,
            &mut self.scenes[ring_slot],
            size,
            D3D12_RESOURCE_FLAG_NONE,
            "frame generation HUD-less scene copy",
        )?;
        copy.keep(&texture);
        copy.keep(source.0);
        let list = &copy.list;
        use crate::host::transition;
        // SAFETY: live textures with matching extents and format, and an open list.
        unsafe {
            if source.1 != D3D12_RESOURCE_STATE_COPY_SOURCE {
                list.ResourceBarrier(&[transition(source.0, source.1, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            list.CopyResource(&texture, source.0);
            if source.1 != D3D12_RESOURCE_STATE_COPY_SOURCE {
                list.ResourceBarrier(&[transition(source.0, D3D12_RESOURCE_STATE_COPY_SOURCE, source.1)]);
            }
        }
        Some(texture)
    }

    fn ensure_slot(&mut self, host: &Host, slot: usize) -> windows::core::Result<()> {
        while self.views.len() <= slot {
            // SAFETY: live D3D12 device with a valid descriptor heap description.
            let heap = unsafe {
                host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })?
            };
            crate::cardledger::descriptors(&heap);
            self.views.push(heap);
        }
        Ok(())
    }

    /// Each presenter command-list slot owns its own pair of SRVs. The swap
    /// chain may have several outstanding presents; the slot is selected by
    /// the completion fence, and its descriptors are only overwritten on reuse.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        host: &Host,
        slot: usize,
        list: &ID3D12GraphicsCommandList,
        base: (&ID3D12Resource, DXGI_FORMAT, Placement),
        overlay: Option<(&ID3D12Resource, DXGI_FORMAT, Placement)>,
        back: &ID3D12Resource,
        size: (u32, u32),
    ) -> windows::core::Result<()> {
        if size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        self.ensure_slot(host, slot * 2)?;
        self.draw(host, slot * 2, list, base, overlay, (back, size), false);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &self,
        host: &Host,
        slot: usize,
        list: &ID3D12GraphicsCommandList,
        base: (&ID3D12Resource, DXGI_FORMAT, Placement),
        overlay: Option<(&ID3D12Resource, DXGI_FORMAT, Placement)>,
        (back, (width, height)): (&ID3D12Resource, (u32, u32)),
        interface_only: bool,
    ) {
        let mut constants = [0u32; CONSTANTS as usize];
        let planes = [Some(base), overlay];
        for (i, plane) in planes.iter().enumerate() {
            let Some((resource, _, placement)) = plane else { continue };
            // SAFETY: a live resource.
            let desc = unsafe { resource.GetDesc() };
            for (k, v) in placement.uv(desc.Width, desc.Height).into_iter().enumerate() {
                constants[i * 8 + k] = v.to_bits();
            }
        }
        constants[16] = u32::from(overlay.is_some()) | (u32::from(interface_only) << 1);
        constants[17] = shadow_lift().to_bits();
        constants[18] = if interface_only { 1.0f32 } else { exposure_scale(exposure_ev()) }.to_bits();
        let hdr_pq = !interface_only
            && self.format == DXGI_FORMAT_R10G10B10A2_UNORM
            && crate::hdr::hdr_active();
        constants[19] = (if hdr_pq { crate::hdr::paper_white() } else { 0.0f32 }).to_bits();
        let views = &self.views[slot];
        // SAFETY: an open list; the views are made in slots no frame in flight
        // reads; live textures.
        unsafe {
            let (cpu, gpu) = (
                views.GetCPUDescriptorHandleForHeapStart(),
                views.GetGPUDescriptorHandleForHeapStart(),
            );
            for (i, plane) in planes.iter().enumerate() {
                let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: cpu.ptr + (i * self.step as usize),
                };
                // No second plane: an empty view (the shader does not read it).
                let (resource, format) = plane.map_or((None, DXGI_FORMAT_R8G8B8A8_UNORM), |(r, f, _)| (Some(r), f));
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV {
                            MipLevels: 1,
                            ..Default::default()
                        },
                    },
                };
                crate::host::settle();
                host.device.CreateShaderResourceView(resource, Some(&desc), at);
            }
            let rtv = host.rtv(Some(back), None);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            list.SetGraphicsRoot32BitConstants(0, CONSTANTS, constants.as_ptr().cast(), 0);
            list.SetGraphicsRootDescriptorTable(1, gpu);
            list.IASetPrimitiveTopology(
                windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            );
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: i32::try_from(width).unwrap_or(i32::MAX),
                bottom: i32::try_from(height).unwrap_or(i32::MAX),
            }]);
            list.DrawInstanced(3, 1, 0, 0);
        }
    }
}

/// Select a legal float-sampled view of a display plane, preserving a typed
/// resource's format. Typeless resources use the corresponding display type.
/// sRGB planes are read as plain UNORM: the bytes go to the screen as they
/// are, as a one-plane present's copy does, not decoded to linear first.
pub(crate) fn view(d: &D3D12_RESOURCE_DESC) -> Option<DXGI_FORMAT> {
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || d.DepthOrArraySize != 1
        || d.SampleDesc.Count != 1
        || d.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
    {
        return None;
    }
    match d.Format.0 {
        9 => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        23 => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
        27 | 29 => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        90 | 91 => Some(DXGI_FORMAT_B8G8R8A8_UNORM),
        92 | 93 => Some(DXGI_FORMAT_B8G8R8X8_UNORM),
        10 | 11 | 13 | 24 | 26 | 28 | 31 | 67 | 87 | 88 => Some(d.Format),
        _ => None,
    }
}

#[cfg(test)]
mod ring_tests {
    use super::{FG_PLANE_RING, next_ring_slot};

    #[test]
    fn plane_ring_cycles_through_all_four_slots() {
        let mut turn = 0;
        let slots: Vec<usize> = (0..8).map(|_| next_ring_slot(&mut turn)).collect();
        assert_eq!(slots, vec![0, 1, 2, 3, 0, 1, 2, 3]);
        assert_eq!(turn, 8);
        assert_eq!(FG_PLANE_RING, 4);
    }
}

#[cfg(test)]
mod exposure_tests {
    use super::*;

    #[test]
    fn exposure_text_is_parsed_and_clamped() {
        assert_eq!(parse_exposure(None), 0.0);
        assert_eq!(parse_exposure(Some("")), 0.0);
        assert_eq!(parse_exposure(Some("abc")), 0.0);
        assert_eq!(parse_exposure(Some("NaN")), 0.0);
        assert_eq!(parse_exposure(Some("inf")), 0.0);
        assert_eq!(parse_exposure(Some("0")), 0.0);
        assert_eq!(parse_exposure(Some("-1")), -1.0);
        assert_eq!(parse_exposure(Some(" 0.5 ")), 0.5);
        assert_eq!(parse_exposure(Some("+1")), 1.0);
        assert_eq!(parse_exposure(Some("1.25")), 1.25);
        assert_eq!(parse_exposure(Some("9")), 2.0);
        assert_eq!(parse_exposure(Some("-9")), -2.0);
    }

    #[test]
    fn an_ev_step_is_a_factor_of_two_in_linear_light() {
        assert_eq!(exposure_scale(0.0), 1.0);
        assert_eq!(exposure_scale(1.0), 2.0);
        assert_eq!(exposure_scale(-1.0), 0.5);
        assert_eq!(exposure_scale(2.0), 4.0);
        assert!((exposure_scale(0.5) - std::f32::consts::SQRT_2).abs() < 1e-6);
        assert!((exposure_scale(-0.5) * exposure_scale(0.5) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn the_shader_scales_before_the_interface_and_only_for_a_real_offset() {
        assert!(SOURCE.contains("float exposure;"));
        assert!(SOURCE.contains("if (exposure != 1.0)"));
        assert!(SOURCE.contains("num32BitConstants=20"));
        assert_eq!(CONSTANTS, 20);
    }

    #[test]
    fn single_plane_shader_applies_exposure() {
        let start = SOURCE.find("float4 ps_single").expect("ps_single");
        let body = &SOURCE[start..];
        assert!(body.contains("c *= exposure;"));
    }

    #[test]
    fn exposure_picks_the_drawing_format_path() {
        assert!(exposure_uses_single(DXGI_FORMAT_R16G16B16A16_FLOAT));
        assert!(!exposure_uses_single(DXGI_FORMAT_R8G8B8A8_UNORM));
        assert!(!exposure_uses_single(DXGI_FORMAT_R10G10B10A2_UNORM));
    }
}

#[cfg(all(test, feature = "diagnostics"))]
mod tests {
    use super::*;

    #[test]
    fn shadow_lift_preserves_highlights_and_opaque_ui_on_warp() {
        use crate::indirect::tests::WarpHarness;
        // Black, dark gray, a bright neutral, a saturated highlight, opaque
        // phone/UI, and a translucent overlay over black, respectively.
        let scenes = [
            [0.0; 4],
            [0.1, 0.1, 0.1, 1.0],
            [0.8, 0.8, 0.8, 1.0],
            [0.8, 0.0, 0.0, 1.0],
            [0.0; 4],
            [0.0; 4],
        ];
        let overlays = [
            [0.0; 4],
            [0.0; 4],
            [0.0; 4],
            [0.0; 4],
            [0.1, 0.2, 0.3, 1.0],
            [0.0, 0.25, 0.0, 0.5],
        ];
        for lift in [0.0f32, 0.03, 0.12, 0.3] {
            let mut gpu = WarpHarness::new().expect("a D3D12 WARP adapter");
            let format = DXGI_FORMAT_R8G8B8A8_UNORM;
            let composer = Composer::for_device(&gpu.device, format).unwrap();
            let (readback, mapped, _) = gpu.shared_buffer(256);
            // SAFETY: every resource and descriptor remains alive until the
            // harness fence completes; all transitions and view formats agree.
            unsafe {
                let texture = || {
                    let mut texture = None;
                    gpu.device
                        .CreateCommittedResource(
                            &D3D12_HEAP_PROPERTIES {
                                Type: D3D12_HEAP_TYPE_DEFAULT,
                                ..Default::default()
                            },
                            D3D12_HEAP_FLAG_NONE,
                            &D3D12_RESOURCE_DESC {
                                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                                Width: 6,
                                Height: 1,
                                DepthOrArraySize: 1,
                                MipLevels: 1,
                                Format: format,
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                ..Default::default()
                            },
                            D3D12_RESOURCE_STATE_RENDER_TARGET,
                            None,
                            &mut texture,
                        )
                        .unwrap();
                    texture.unwrap()
                };
                let base: ID3D12Resource = texture();
                let overlay = texture();
                let output = texture();
                let rtvs: ID3D12DescriptorHeap = gpu
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                        NumDescriptors: 3,
                        ..Default::default()
                    })
                    .unwrap();
                let views: ID3D12DescriptorHeap = gpu
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 2,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        ..Default::default()
                    })
                    .unwrap();
                let rtv_step = gpu
                    .device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV)
                    as usize;
                let rtv = |i| D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: rtvs.GetCPUDescriptorHandleForHeapStart().ptr + i * rtv_step,
                };
                let l = &gpu.list;
                for (i, resource) in [&base, &overlay, &output].iter().enumerate() {
                    gpu.device.CreateRenderTargetView(*resource, None, rtv(i));
                }
                for (i, colors) in [&scenes, &overlays].iter().enumerate() {
                    for (x, color) in colors.iter().enumerate() {
                        l.ClearRenderTargetView(
                            rtv(i),
                            color,
                            Some(&[windows::Win32::Foundation::RECT {
                                left: x as i32,
                                right: x as i32 + 1,
                                top: 0,
                                bottom: 1,
                            }]),
                        );
                    }
                }
                let srv_step = gpu
                    .device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                    as usize;
                for (i, resource) in [&base, &overlay].iter().enumerate() {
                    gpu.device.CreateShaderResourceView(
                        *resource,
                        None,
                        D3D12_CPU_DESCRIPTOR_HANDLE {
                            ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + i * srv_step,
                        },
                    );
                }
                crate::barstat::rb(l, &[
                    crate::host::transition(
                        &base,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    ),
                    crate::host::transition(
                        &overlay,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    ),
                ]);
                l.OMSetRenderTargets(1, Some(&rtv(2)), false, None);
                l.SetDescriptorHeaps(&[Some(views.clone())]);
                l.SetGraphicsRootSignature(&composer.root);
                l.SetPipelineState(&composer.pso);
                // Both planes whole over the whole screen, then the lift.
                let mut constants = [0u32; CONSTANTS as usize];
                for (i, v) in Placement::WHOLE.uv(1, 1).into_iter().cycle().take(16).enumerate() {
                    constants[i] = v.to_bits();
                }
                constants[16] = 1;
                constants[17] = lift.to_bits();
                constants[18] = 1.0f32.to_bits();
                l.SetGraphicsRoot32BitConstants(0, CONSTANTS, constants.as_ptr().cast(), 0);
                l.SetGraphicsRootDescriptorTable(1, views.GetGPUDescriptorHandleForHeapStart());
                l.IASetPrimitiveTopology(
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                );
                l.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: 6.0,
                    Height: 1.0,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                l.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                    left: 0,
                    right: 6,
                    top: 0,
                    bottom: 1,
                }]);
                l.DrawInstanced(3, 1, 0, 0);
                crate::barstat::rb(l, &[crate::host::transition(
                    &output,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                let destination = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&readback),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: format,
                                Width: 6,
                                Height: 1,
                                Depth: 1,
                                RowPitch: 256,
                            },
                        },
                    },
                };
                let source = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&output),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                l.CopyTextureRegion(&destination, 0, 0, 0, &source, None);
                gpu.submit_and_wait();
                let actual = std::slice::from_raw_parts(mapped, 24);
                // Render-target clears quantize the input before composition.
                let quantize = |v: f32| (v * 255.0).round() / 255.0;
                for x in 0..6 {
                    let s = scenes[x].map(quantize);
                    let o = overlays[x].map(quantize);
                    let dark = (1.0 - 2.0 * s[0].max(s[1]).max(s[2])).clamp(0.0, 1.0);
                    for channel in 0..4 {
                        let expected = if channel == 3 {
                            255
                        } else {
                            ((o[channel] + (s[channel] + lift * dark * dark) * (1.0 - o[3]))
                                .clamp(0.0, 1.0)
                                * 255.0)
                                .round() as u8
                        };
                        assert!(
                            actual[x * 4 + channel].abs_diff(expected) <= 1,
                            "lift={lift}, pixel={x}, channel={channel}: {actual:?}, expected {expected}"
                        );
                    }
                }
                eprintln!("shadow lift {lift}: WARP RGBA {actual:?}");
            }
        }
    }

    #[test]
    fn composes_scaled_premultiplied_plane_on_gpu() {
        check_composite(DXGI_FORMAT_R8G8B8A8_UNORM);
    }

    #[test]
    fn composes_bgrx_scene_with_rgba_overlay() {
        check_composite(DXGI_FORMAT_B8G8R8X8_UNORM);
    }

    #[test]
    fn bgrx_plane_selects_a_typed_view() {
        for (storage, expected) in [
            (DXGI_FORMAT_B8G8R8X8_TYPELESS, DXGI_FORMAT_B8G8R8X8_UNORM),
            (DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM),
            (
                DXGI_FORMAT_B8G8R8X8_UNORM_SRGB,
                DXGI_FORMAT_B8G8R8X8_UNORM,
            ),
        ] {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                DepthOrArraySize: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Format: storage,
                ..Default::default()
            };
            assert_eq!(view(&desc), Some(expected));
        }
    }

    fn check_composite(base_format: DXGI_FORMAT) {
        let Some(host) = crate::host::host() else {
            eprintln!("skipping display-plane readback: no D3D12 device");
            return;
        };
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut compositor = Composer::new(host, format).unwrap();
        let list = host.new_list().unwrap();
        let texture = |width: u64, format: DXGI_FORMAT| -> ID3D12Resource {
            let mut resource = None;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut resource,
                    )
                    .unwrap()
            };
            resource.unwrap()
        };
        // A half-red base at one resolution. The overlay at output resolution
        // contains transparent, half-opaque green and fully opaque blue pixels.
        let base = texture(1, base_format);
        let overlay = texture(3, format);
        let output = texture(3, format);
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let cmds = &list.list;
        unsafe {
            cmds.ClearRenderTargetView(host.rtv(Some(&base), None), &[0.5, 0.0, 0.0, 1.0], None);
            let overlay_rtv = host.rtv(Some(&overlay), None);
            let colors = [
                [0.0, 0.0, 0.0, 0.0],
                [0.0, 0.5, 0.0, 0.5],
                [0.0, 0.0, 1.0, 1.0],
            ];
            for (i, color) in colors.iter().enumerate() {
                let rect = windows::Win32::Foundation::RECT {
                    left: i as i32,
                    right: i as i32 + 1,
                    top: 0,
                    bottom: 1,
                };
                cmds.ClearRenderTargetView(overlay_rtv, color, Some(&[rect]));
            }
            crate::barstat::rb(cmds, &[
                crate::host::transition(&base, target, read),
                crate::host::transition(&overlay, target, read),
            ]);
            compositor
                .record(
                    host,
                    0,
                    cmds,
                    (&base, view(&base.GetDesc()).expect("sampled display plane"), Placement::WHOLE),
                    Some((&overlay, format, Placement::WHOLE)),
                    &output,
                    (3, 1),
                )
                .unwrap();
            crate::barstat::rb(cmds, &[crate::host::transition(
                &output,
                target,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let (buffer, footprint) =
                crate::capture::read_back(&host.device, cmds, &output).unwrap();
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            let mut mapped = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).unwrap();
            let start = mapped.cast::<u8>().add(footprint.Offset as usize);
            let pixels: [u8; 12] = std::slice::from_raw_parts(start, 12).try_into().unwrap();
            buffer.Unmap(0, None);
            for (actual, expected) in pixels
                .iter()
                .zip([128, 0, 0, 255, 64, 128, 0, 255, 0, 0, 255, 255])
            {
                assert!(
                    actual.abs_diff(expected) <= 1,
                    "unexpected composite {pixels:?}"
                );
            }
            eprintln!("D3D12 display-plane readback RGBA: {pixels:?}");
        }
    }

    /// One plane, part of it shown (a dynamic resolution's source
    /// rectangle), then all of it in the right half of the screen.
    #[test]
    fn shows_a_planes_source_rectangle_in_its_place() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipping display-plane readback: no D3D12 device");
            return;
        };
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut composer = Composer::new(host, format).unwrap();
        let texture = |width: u64| -> ID3D12Resource {
            let mut resource = None;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            // SAFETY: a description and an out pointer of ours.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut resource,
                    )
                    .unwrap()
            };
            resource.unwrap()
        };
        let mut shown = |placement: Placement| -> [u8; 8] {
            let list = host.new_list().unwrap();
            // Red, green, blue, white.
            let base = texture(4);
            let output = texture(2);
            let (target, read) = (D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
            let cmds = &list.list;
            // SAFETY: an open list and live textures of ours.
            unsafe {
                let rtv = host.rtv(Some(&base), None);
                let colors = [[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], [1.0; 4]];
                for (i, color) in colors.iter().enumerate() {
                    let rect = windows::Win32::Foundation::RECT { left: i as i32, right: i as i32 + 1, top: 0, bottom: 1 };
                    cmds.ClearRenderTargetView(rtv, color, Some(&[rect]));
                }
                cmds.ResourceBarrier(&[crate::host::transition(&base, target, read)]);
                composer.record(host, 0, cmds, (&base, format, placement), None, &output, (2, 1)).unwrap();
                cmds.ResourceBarrier(&[crate::host::transition(&output, target, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                let (buffer, footprint) = crate::capture::read_back(&host.device, cmds, &output).unwrap();
                list.close();
                host.execute(&[&list]);
                host.device.GetDeviceRemovedReason().unwrap();
                let mut mapped = std::ptr::null_mut();
                buffer.Map(0, None, Some(&mut mapped)).unwrap();
                let start = mapped.cast::<u8>().add(footprint.Offset as usize);
                let pixels = std::slice::from_raw_parts(start, 8).try_into().unwrap();
                buffer.Unmap(0, None);
                eprintln!("crop-readback {pixels:?}");
                pixels
            }
        };
        // Texels 1 and 2 (green, blue) over the two pixels of the screen.
        assert_eq!(
            shown(Placement { source: Some([1, 0, 3, 1]), dest: None }),
            [0, 255, 0, 255, 0, 0, 255, 255]
        );
        // The first texel alone, in the right half: black, then red.
        assert_eq!(
            shown(Placement { source: Some([0, 0, 1, 1]), dest: Some([0.5, 0.0, 1.0, 1.0]) }),
            [0, 0, 0, 255, 255, 0, 0, 255]
        );
        // Linear filtering inside a three-texel crop still mixes neighbours.
        assert_eq!(
            shown(Placement { source: Some([0, 0, 3, 1]), dest: None }),
            [191, 64, 0, 255, 0, 64, 191, 255]
        );
        // Enlarge the green texel to fill the screen. Neither excluded
        // neighbour (red on its left, blue on its right) belongs in it.
        assert_eq!(
            shown(Placement { source: Some([1, 0, 2, 1]), dest: None }),
            [0, 255, 0, 255, 0, 255, 0, 255]
        );
    }
}

#[cfg(test)]
mod placement_tests {
    use super::Placement;

    #[test]
    fn placements_are_texture_coordinates_and_screen_fractions() {
        assert!(Placement::WHOLE.is_whole(1920, 1080));
        // A source rectangle that is the whole texture is whole too.
        let all = Placement { source: Some([0, 0, 1920, 1080]), dest: Some([0.0, 0.0, 1.0, 1.0]) };
        assert!(all.is_whole(1920, 1080));
        // A dynamic resolution's 1280x720 of a 1920x1080 texture.
        let part = Placement { source: Some([0, 0, 1280, 720]), dest: None };
        assert!(!part.is_whole(1920, 1080));
        let uv = part.uv(1920, 1080);
        assert!((uv[2] - 2.0 / 3.0).abs() < 1e-6 && (uv[3] - 2.0 / 3.0).abs() < 1e-6, "{uv:?}");
        assert_eq!(&uv[4..], &[0.0, 0.0, 1.0, 1.0]);
        let placed = Placement { source: None, dest: Some([0.25, 0.0, 0.75, 1.0]) };
        assert_eq!(placed.uv(8, 8), [0.0, 0.0, 1.0, 1.0, 0.25, 0.0, 0.75, 1.0]);
        // Zero-dimension textures fall back to full-plane UVs rather than producing NaN/Inf.
        assert!(part.uv(0, 1080).iter().all(|v| v.is_finite()));
        assert!(part.uv(1920, 0).iter().all(|v| v.is_finite()));
        assert_eq!(part.uv(0, 0), [0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0]);
    }
}

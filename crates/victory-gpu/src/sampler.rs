//! Samplers as the host describes them, from the console's sampler
//! description (`CreateSamplerX`), which names the hardware's sampler
//! fields. (Immediate samplers in shader code come decoded with the
//! translation.)

use windows::Win32::Graphics::Direct3D12::*;

/// The fields both forms share.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fields {
    /// Point 0, bilinear 1, anisotropic point 2, anisotropic bilinear 3.
    mag: u32,
    min: u32,
    /// None 0, point 1, linear 2.
    mip: u32,
    /// Plain 0, minimum 1, maximum 2.
    mode: u32,
    /// Host address modes.
    address: [u32; 3],
    anisotropy: u32,
    /// Host comparison function.
    compare: u32,
    min_lod: f32,
    max_lod: f32,
    bias: f32,
    border: [f32; 4],
}

impl Fields {
    fn host(&self) -> D3D12_SAMPLER_DESC {
        let linear = |f: u32| u32::from(f == 1 || f == 3);
        // Anisotropic point with 1 tap reads one texel: keep it as a point sampler.
        let one_tap = self.mag == 2 && self.min == 2 && self.anisotropy <= 1;
        let aniso = !one_tap && (self.mag >= 2 || self.min >= 2);
        // The console compares when the instruction says so, with the
        // sampler's function; the host needs a comparison sampler for that.
        // A sampler given a real test (less ... greater-or-equal) is one;
        // never, always and none are plain samplers.
        const LESS: u32 = 2;
        const GREATER_EQUAL: u32 = 7;
        let compares = (LESS..=GREATER_EQUAL).contains(&self.compare);
        let reduction = match self.mode {
            1 => 2,
            2 => 3,
            _ => u32::from(compares),
        };
        let filter = if aniso {
            0x55
        } else {
            linear(self.min) << 4 | linear(self.mag) << 2 | u32::from(self.mip == 2)
        };
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER((reduction << 7 | filter) as i32),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE(self.address[0] as i32),
            AddressV: D3D12_TEXTURE_ADDRESS_MODE(self.address[1] as i32),
            AddressW: D3D12_TEXTURE_ADDRESS_MODE(self.address[2] as i32),
            // upstream 94e3ef8: leave VICTORY_MIP_BIAS to the shared host policy.
            MipLODBias: self.bias,
            MaxAnisotropy: if aniso {
                self.anisotropy.clamp(1, 16)
            } else {
                1
            },
            ComparisonFunc: D3D12_COMPARISON_FUNC(self.compare.max(1) as i32),
            BorderColor: self.border,
            MinLOD: self.min_lod,
            // Without a mip filter the console samples mip 0 only.
            MaxLOD: if self.mip == 0 {
                self.min_lod
            } else {
                self.max_lod
            },
        }
    }
}

/// Controls how much of the title's secondary upscaler LOD bias (word 12) is
/// applied (`texture_sharpness` / `VICTORY_SECONDARY_MIP_BIAS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum UpscalerBias {
    /// Word 12 as authored (`log2(render / output) - 1`).
    Sharp = 0,
    /// One mip level softer, clamped <= 0 (`log2(render / output)`), reducing
    /// shimmer on fine gratings and fabrics.
    Soft = 1,
    /// Ignore word 12.
    Off = 2,
}

const DEFAULT_UPSCALER_BIAS: UpscalerBias = UpscalerBias::Sharp;
static ASKED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(DEFAULT_UPSCALER_BIAS as u8);

pub fn ask_texture_sharpness(mode: u32) {
    ASKED.store(UpscalerBias::from_number(mode) as u8, std::sync::atomic::Ordering::Relaxed);
}

pub fn parse_texture_sharpness(word: &str) -> Option<u32> {
    UpscalerBias::parse(word).map(|mode| mode as u32)
}

impl UpscalerBias {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "sharp" | "1" | "on" | "true" | "yes" => Some(Self::Sharp),
            "soft" => Some(Self::Soft),
            "off" | "0" | "false" | "no" => Some(Self::Off),
            _ => None,
        }
    }

    fn from_number(mode: u32) -> Self {
        match mode {
            0 => Self::Sharp,
            1 => Self::Soft,
            2 => Self::Off,
            _ => DEFAULT_UPSCALER_BIAS,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Sharp => "sharp",
            Self::Soft => "soft",
            Self::Off => "off",
        }
    }

    fn of(self, secondary: f32) -> f32 {
        let given = if secondary.is_finite() { secondary } else { 0.0 };
        let taken = match self {
            Self::Off => return 0.0,
            Self::Soft if given < 0.0 => (given + 1.0).min(0.0),
            Self::Sharp | Self::Soft => given,
        };
        taken.clamp(-2.0, 31.0 / 16.0)
    }

    fn takes(self, words: &[u32; 27]) -> bool {
        let secondary = f32::from_bits(words[12]);
        self != Self::Off && secondary.is_finite() && secondary < 0.0
    }
}

fn upscaler_bias() -> UpscalerBias {
    static MODE: std::sync::OnceLock<UpscalerBias> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let env_mode = std::env::var("VICTORY_SECONDARY_MIP_BIAS")
            .ok()
            .and_then(|v| UpscalerBias::parse(&v));
        let mode = env_mode.unwrap_or_else(|| {
            UpscalerBias::from_number(ASKED.load(std::sync::atomic::Ordering::Relaxed).into())
        });
        tracing::info!(
            mode = mode.name(),
            "sampler: title upscaler LOD bias (texture_sharpness, VICTORY_SECONDARY_MIP_BIAS)"
        );
        mode
    })
}

static ASKED_ANISO16: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn ask_aniso16(on: bool) {
    ASKED_ANISO16.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn aniso16() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let env_on = std::env::var("VICTORY_ANISO_16").ok().and_then(|v| {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "on" | "true" | "yes" => Some(true),
                "0" | "off" | "false" | "no" => Some(false),
                _ => None,
            }
        });
        let on = env_on.unwrap_or_else(|| ASKED_ANISO16.load(std::sync::atomic::Ordering::Relaxed));
        tracing::info!(on, "sampler: 16x anisotropic filtering (anisotropic_filtering, VICTORY_ANISO_16)");
        on
    })
}

pub(crate) fn ratio(filter: u32, own: u32, aniso16: bool) -> u32 {
    if aniso16 && filter == D3D12_FILTER_ANISOTROPIC.0 as u32 { 16 } else { own }
}

pub(crate) fn filtered(mut desc: D3D12_SAMPLER_DESC) -> D3D12_SAMPLER_DESC {
    desc.MaxAnisotropy = ratio(desc.Filter.0 as u32, desc.MaxAnisotropy, aniso16());
    desc
}

pub fn sampler_options() -> (u32, bool) {
    (upscaler_bias() as u32, aniso16())
}

pub fn with_asked_samplers(mut host: victory_shader::emit::HostShader) -> victory_shader::emit::HostShader {
    host.static_samplers = crate::pipeline::samplers::asked(&host.static_samplers);
    host
}

pub(crate) fn takes_upscaler_bias(words: &[u32; 27]) -> bool {
    upscaler_bias().takes(words)
}

/// Combine primary and secondary bias fields before the shared host policy runs,
/// preserving a lone primary (including -0).
fn level_bias(primary: f32, secondary: f32, mode: UpscalerBias) -> f32 {
    let primary = if primary.is_finite() { primary } else { 0.0 };
    let secondary = mode.of(secondary);
    let sum = if secondary == 0.0 { primary } else { primary + secondary };
    sum.clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX)
}

/// The console's sampler description (27 words): flags, magnification,
/// minification, mip and depth filters, filter mode, three address modes,
/// minimum and maximum LOD, LOD bias, secondary bias, anisotropy, its bias
/// and threshold, comparison, border color, then tuning words.
pub(crate) fn console(words: &[u32; 27]) -> D3D12_SAMPLER_DESC {
    console_with(words, upscaler_bias())
}

fn console_with(words: &[u32; 27], mode: UpscalerBias) -> D3D12_SAMPLER_DESC {
    let f = |i: usize| f32::from_bits(words[i]);
    Fields {
        mag: words[1],
        min: words[2],
        mip: words[3],
        mode: words[5],
        address: [words[6], words[7], words[8]],
        min_lod: f(9),
        max_lod: f(10),
        bias: level_bias(f(11), f(12), mode),
        anisotropy: words[13],
        compare: words[16],
        border: [f(17), f(18), f(19), f(20)],
    }
    .host()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [UpscalerBias; 3] = [UpscalerBias::Sharp, UpscalerBias::Soft, UpscalerBias::Off];

    #[test]
    fn combine_bias_words_before_host_policy() {
        let mut words = [0; 27];
        for (primary, secondary, sharp, soft, off) in [
            (0.0f32, -1.5f32, -1.5f32, -0.5f32, 0.0f32),
            (-0.25, -2.0, -2.25, -1.25, -0.25),
            (-0.0, -0.0, -0.0, -0.0, -0.0),
            (-0.0, -1.0, -1.0, -0.0, -0.0),
            (1.0, 31.0 / 16.0, 2.9375, 2.9375, 1.0),
            (1.0, 3.0, 2.9375, 2.9375, 1.0),
            (f32::NAN, -4.0, -2.0, -2.0, 0.0),
            (0.5, f32::INFINITY, 0.5, 0.5, 0.5),
            (f32::NEG_INFINITY, f32::NAN, 0.0, 0.0, 0.0),
            (15.0, 1.0, D3D12_MIP_LOD_BIAS_MAX, D3D12_MIP_LOD_BIAS_MAX, 15.0),
            (-15.0, -2.0, D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MIN, -15.0),
            (f32::MAX, 0.0, D3D12_MIP_LOD_BIAS_MAX, D3D12_MIP_LOD_BIAS_MAX, D3D12_MIP_LOD_BIAS_MAX),
        ] {
            words[11] = primary.to_bits();
            words[12] = secondary.to_bits();
            for (mode, expected) in MODES.into_iter().zip([sharp, soft, off]) {
                assert_eq!(console_with(&words, mode).MipLODBias.to_bits(), expected.to_bits());
            }
        }
    }

    #[test]
    fn aniso16_raises_only_anisotropic_samplers() {
        let make = |mag, min, aniso| {
            let mut w = [0; 27];
            (w[1], w[2], w[3], w[13]) = (mag, min, 2, aniso);
            w[10] = 12.0f32.to_bits();
            console_with(&w, UpscalerBias::Sharp)
        };
        let d = make(3, 3, 4);
        assert_eq!(ratio(d.Filter.0 as u32, d.MaxAnisotropy, false), 4);
        assert_eq!(ratio(d.Filter.0 as u32, d.MaxAnisotropy, true), 16);
        let one_tap = make(2, 2, 1);
        assert_eq!((one_tap.Filter, one_tap.MaxAnisotropy), (D3D12_FILTER_MIN_MAG_POINT_MIP_LINEAR, 1));
        assert_eq!(ratio(one_tap.Filter.0 as u32, one_tap.MaxAnisotropy, true), 1);
    }

    #[test]
    fn console_passes_title_bias_to_the_shared_policy_unchanged() {
        let mut words = [0; 27];
        words[10] = 8.0f32.to_bits();
        for filters in [[1, 1, 2], [3, 3, 2], [0, 0, 1], [1, 1, 0]] {
            words[1..=3].copy_from_slice(&filters);
            for bias in [-1.5f32, -0.0, 0.5] {
                words[11] = bias.to_bits();
                for mode in MODES {
                    assert_eq!(console_with(&words, mode).MipLODBias.to_bits(), words[11]);
                }
            }
        }
    }
}

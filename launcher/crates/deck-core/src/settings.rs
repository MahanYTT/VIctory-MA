//! VIctory-MA settings layout, option catalog, keybind groups, and engine overrides.
//!
//! Every engine key and choice list matches `victory-game::settings::SETTINGS`
//! (all 132 keys: 51 Picture + 81 Untested), and every keybind action matches
//! `victory-hle::modules::gameinput::mnk::CONTROLS` (all 39 actions) and its
//! `DEFAULT_BINDINGS_INI` preference keys.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    Graphics,
    Display,
    Controls,
    Game,
    Launcher,
    Advanced,
}

impl SettingsSection {
    pub const ALL: [Self; 6] = [
        Self::Graphics,
        Self::Display,
        Self::Controls,
        Self::Game,
        Self::Launcher,
        Self::Advanced,
    ];

    pub fn simple_label(self) -> &'static str {
        match self {
            Self::Graphics => "Picture",
            Self::Display => "Screen",
            Self::Controls => "Buttons",
            Self::Game => "Game",
            Self::Launcher => "App",
            Self::Advanced => "Deep",
        }
    }

    pub fn pro_label(self) -> &'static str {
        match self {
            Self::Graphics => "Graphics",
            Self::Display => "Display",
            Self::Controls => "Controls",
            Self::Game => "Game",
            Self::Launcher => "Launcher",
            Self::Advanced => "Advanced",
        }
    }
}

/// Three drill-down subviews nested under Controls, Advanced, and Launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsSubview {
    #[default]
    None,
    Keybinds,
    Experimental,
    Version,
}

impl SettingsSubview {
    pub fn parent(self) -> Option<SettingsSection> {
        match self {
            Self::None => None,
            Self::Keybinds => Some(SettingsSection::Controls),
            Self::Experimental => Some(SettingsSection::Advanced),
            Self::Version => Some(SettingsSection::Launcher),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Keybinds => "Key bindings",
            Self::Experimental => "Engine overrides",
            Self::Version => "Version",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    Toggle,
    Choice(&'static [&'static str]),
    Text,
    Path,
    /// Navigational drill-down row (`Key bindings`, `Engine overrides`, `Version`).
    Subview(SettingsSubview),
    /// Action row (`NVIDIA driver profile`).
    Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SettingImpact {
    pub gpu: u8,
    pub vram: u8,
    pub cpu: u8,
    pub latency: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct SettingSpec {
    pub section: SettingsSection,
    pub group: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    pub default_val: &'static str,
    pub kind: SettingKind,
    pub restart_only: bool,
    pub tag: Option<&'static str>,
    pub impact: SettingImpact,
}

pub const fn imp(gpu: u8, vram: u8, cpu: u8, latency: u8) -> SettingImpact {
    SettingImpact { gpu, vram, cpu, latency }
}

const NONE: SettingImpact = SettingImpact { gpu: 0, vram: 0, cpu: 0, latency: 0 };

/// Hardware gate for a launcher setting so unsupported vendor features are
/// never shown or enabled on incompatible GPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareReq {
    /// Supported on all GPU vendors (individual choices may still be filtered).
    Any,
    /// Requires any NVIDIA GPU (GTX or RTX).
    Nvidia,
    /// Requires an NVIDIA RTX GPU (Tensor cores: DLSS, RR, NR / DLSS 5, Frame Warp).
    NvidiaRtx,
    /// Requires an AMD Radeon GPU (Anti-Lag 2).
    Amd,
}

/// Hardware requirement for `key`. Keeps NVIDIA-only features hidden on AMD/Intel
/// and AMD-only features hidden on NVIDIA/Intel.
pub fn setting_hw_req(key: &str) -> HardwareReq {
    match key {
        "ray_reconstruction"
        | "rawReflections"
        | "rrGlassGuides"
        | "rrFireflyDamper"
        | "neural_rendering"
        | "neural_rendering_scale"
        | "frame_warp"
        | "frame_warp_reach"
        | "dlssPreset"
        | "dlssInt8"
        | "mfgUnlocker" => HardwareReq::NvidiaRtx,
        "reflex" | "driverProfile" => HardwareReq::Nvidia,
        "anti_lag" => HardwareReq::Amd,
        _ => HardwareReq::Any,
    }
}

/// All 134 exact `settings.ini` keys defined in `crates/victory-game/src/settings.rs::SETTINGS`
/// (53 Picture + 81 Untested).
pub const ENGINE_SETTINGS_KEYS: &[&str] = &[
    // Picture (53)
    "resolution",
    "display_mode",
    "hdr",
    "hdr_peak_brightness",
    "hdr_black_level",
    "hdr_brightness",
    "hdr_paper_white",
    "frame_rate",
    "upscaler",
    "upscaler_mode",
    "upscaler_sharpening",
    "upscaler_sharpener",
    "ray_reconstruction",
    "neural_rendering",
    "neural_rendering_scale",
    "frame_generation",
    "frame_generator",
    "reflex",
    "anti_lag",
    "frame_warp",
    "frame_warp_reach",
    "texture_detail",
    "depth_of_field",
    "texture_sharpness",
    "anisotropic_filtering",
    "shadow_smoothing",
    "full_reflections",
    "first_person",
    "first_person_fov",
    "vignette",
    "aim_vignette",
    "dark_edges",
    "heat_haze",
    "draw_scale",
    "crowd_density",
    "traffic_density",
    "scaling_mode",
    "taa",
    "motion_blur",
    "motion_blur_limit",
    "motion_blur_scale",
    "gamma",
    "sync_interval",
    "rain_fix",
    "panel_scale",
    "left_stick_sensitivity",
    "left_stick_curve",
    "right_stick_sensitivity",
    "right_stick_curve",
    "rt_parts_off",
    "light_cache",
    "colour_filter",
    "occlusion_batch",
    // Untested (81)
    "desired_fps",
    "directional_shadow_quality",
    "global_illumination_quality",
    "graphics_quality_preset",
    "lighting_quality",
    "local_shadow_quality",
    "mirror_quality",
    "particle_quality",
    "reflection_quality",
    "subsurface_scatter_quality",
    "tessellation",
    "texture_quality",
    "volumetrics_quality",
    "water_quality",
    "async_compute_enabled",
    "alpha_transmission",
    "bvh_quality",
    "damage_models_enabled",
    "decal_quality",
    "decoration_resolution_shift",
    "deepsurface_quality",
    "directional_screen_space_shadow_quality",
    "fur_display_quality",
    "grass_lod",
    "hair_gpu_memory_budget",
    "hair_simulation_quality",
    "lod_scale",
    "tex_lod_scale_global",
    "tex_lod_scale_mat_high",
    "tex_lod_scale_mat_med",
    "tex_lod_scale_mat_low",
    "tex_lod_scale_buildings",
    "tex_lod_scale_objects",
    "tex_lod_scale_hd",
    "tex_lod_scale_orphan_hd",
    "tex_lod_scale_lod",
    "tex_lod_scale_slod1",
    "tex_lod_scale_slod2",
    "tex_lod_scale_slod3",
    "tex_lod_scale_slod4",
    "small_cull_threshold",
    "max_tex_upgrades_per_frame",
    "texture_streaming_quality",
    "lens_flares_screen_res_div_exponent",
    "ped_max_texture_quality",
    "ped_prop_max_texture_quality",
    "pom_quality",
    "rt_directional_shadows",
    "rt_local_shadows",
    "rt_lod_light_shadows",
    "rt_dynamic_shadows",
    "shadow_alpha_shadow_quality",
    "shadow_alpha_tinted_shadows",
    "shadow_grass_shadows",
    "shadow_long_shadows",
    "shadow_particle_shadows",
    "shadow_soft_shadows",
    "sharpen_intensity",
    "ssro_sample_count",
    "transfer_queues_enabled",
    "tree_quality",
    "tree_tessellation_enabled",
    "imposter_quality",
    "vehicle_lod_bias",
    "vehicle_max_texture_quality",
    "vehicle_hd_count",
    "volumetrics_lighting_quality",
    "volumetrics_raymarch_resolution_unclamped",
    "water_lighting_quality",
    "water_reflection_res_x",
    "water_reflection_res_y",
    "water_reflection_ssr",
    "water_simulation_quality",
    "water_surface_wave_sim_quality",
    "water_tessellation_quality",
    "weapon_max_texture_quality",
    "world_height_shadow_quality",
    "map_msaa",
    "vrs_enabled",
    "timecycle_quality",
    "manual_mip_bias",
];

/// Launcher preference keys mirrored into `bindings.ini`.
pub const BINDINGS_PREF_KEYS: &[&str] = &[
    "nativeAim",
    "aimSensitivity",
    "sensitivity",
    "invertY",
    "menuMouse",
    "wheelWeaponSwitch",
    "prompts",
    "nativeActions",
    "autoPadLayout",
    "keyboardDriving",
    "vehicleAutoCenter",
    "sprintMode",
];

const GAMMA_CHOICES: &[&str] = &[
    "default", "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14",
    "15", "16", "17", "18", "19", "20", "21", "22", "23", "24", "25", "26", "27", "28", "29", "30",
];
const HDR_PEAK_CHOICES: &[&str] = &[
    "default", "400", "500", "600", "700", "800", "900", "1000", "1100", "1200", "1300", "1400",
    "1500", "1600", "1700", "1800", "1900", "2000", "2500", "3000", "4000",
];
const HDR_PAPER_WHITE_CHOICES: &[&str] = &[
    "default", "80", "100", "120", "150", "180", "203", "250", "300", "400", "500",
];
const HDR_LEVEL_CHOICES: &[&str] = &[
    "default", "0", "5", "10", "15", "20", "25", "30", "35", "40", "45", "50", "55", "60", "65",
    "70", "75", "80", "85", "90", "95", "100",
];
const STICK_SENSITIVITY_CHOICES: &[&str] = &[
    "25%", "50%", "60%", "70%", "80%", "90%", "100%", "110%", "120%", "130%", "140%", "150%",
    "175%", "200%",
];
const FIRST_PERSON_FOV_CHOICES: &[&str] = &[
    "default", "70", "71", "72", "73", "74", "75", "76", "77", "78", "79", "80", "81", "82", "83",
    "84", "85", "86", "87", "88", "89", "90", "91", "92", "93", "94", "95", "96", "97", "98", "99",
    "100", "101", "102", "103", "104", "105", "106", "107", "108", "109", "110", "111", "112",
    "113", "114", "115", "116", "117", "118", "119", "120",
];
const DRAW_SCALE_CHOICES: &[&str] = &[
    "20%", "30%", "40%", "50%", "60%", "70%", "80%", "90%", "100%", "125%", "150%",
];
const DENSITY_CHOICES: &[&str] = &[
    "0%", "10%", "25%", "40%", "50%", "65%", "75%", "85%", "100%", "125%", "150%",
];

use SettingKind::{Action, Choice, Path, Subview, Text, Toggle};
use SettingsSection::{Advanced, Controls, Display, Game, Graphics, Launcher};

pub const ALL_SETTINGS: &[SettingSpec] = &[
    // ============================= GRAPHICS =============================
    // Preset
    SettingSpec { section: Graphics, group: "Preset", key: "preset", label: "Quality preset", hint: "Sets upscaling, frame generation, texture quality, draw distance, and crowd and traffic density.", default_val: "performance", kind: Choice(&["max-fps", "performance", "balanced", "quality"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Preset", key: "console", label: "Console profile", hint: "Series S saves VRAM. Series X adds detail. PS5 Pro uses Series X memory with higher detail presets.", default_val: "series-s", kind: Choice(&["series-s", "series-x", "ps5-pro"]), restart_only: true, tag: None, impact: imp(2, 3, 0, 0) },
    SettingSpec { section: Graphics, group: "Preset", key: "renderer", label: "Renderer backend", hint: "Default uses the D3D12.X translation layer. Native uses the experimental native PC renderer built locally from your game files.", default_val: "default", kind: Choice(&["default", "native"]), restart_only: true, tag: Some("Beta"), impact: imp(2, 1, 2, 0) },

    // Image quality
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler", label: "Upscaling", hint: "Renders below your display resolution and rebuilds a sharp image from it.", default_val: "dlss", kind: Choice(&["dlss", "fsr", "xess", "off"]), restart_only: false, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_mode", label: "Upscaling mode", hint: "Lower modes render fewer pixels for higher frame rates. Native renders at full resolution.", default_val: "balanced", kind: Choice(&["ultra performance", "performance", "balanced", "quality", "ultra quality", "native"]), restart_only: false, tag: None, impact: imp(3, 1, 0, 0) },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_sharpener", label: "Sharpening filter", hint: "RCAS looks most natural. CAS brings out fine detail under DLSS. NIS sharpens edges hardest.", default_val: "rcas", kind: Choice(&["rcas", "cas", "nis"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_sharpening", label: "Sharpness", hint: "Raise for crisper detail. Too high adds bright halos around edges.", default_val: "0.2", kind: Choice(&["off", "0.1", "0.2", "0.3", "0.4", "0.5", "0.6", "0.7", "0.8", "0.9", "1"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Image quality", key: "ray_reconstruction", label: "Ray Reconstruction", hint: "Replaces the game's denoisers with an AI model, giving cleaner and more stable ray-traced reflections and shadows.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("Beta"), impact: imp(2, 2, 0, 0) },
    SettingSpec { section: Graphics, group: "Image quality", key: "colour_filter", label: "Natural colour filter", hint: "Scene-only natural light colour grade; leaves HUD and menus untouched.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Image quality", key: "fastVrs", label: "Hardware 2×2 VRS", hint: "Tier-1 2×2 variable-rate shading on geometry passes for higher GPU throughput.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Image quality", key: "mipBiasStatic", label: "Static & imposter mip bias", hint: "Applies negative LOD bias to static and imposter samplers for crisper distant textures.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: NONE },

    // Ray tracing & lighting
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "rt_parts_off", label: "Ray tracing parts", hint: "Toggle RT reflections, GI, and shadows live without rebuilding pipelines.", default_val: "default", kind: Choice(&["default", "all on", "no shadows", "no gi", "no gi + shadows", "no reflections", "all off"]), restart_only: false, tag: None, impact: imp(3, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "light_cache", label: "World radiance cache", hint: "GPU spatial-hash cache skipping converged RT GI and rough reflection shading.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("Beta"), impact: imp(2, 1, 0, 0) },
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "fastLighting", label: "Fast lighting (RT budgets)", hint: "Tightens ray-tracing GI reach and proceed budgets with 2×2 VRS for higher FPS.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "sharpSunShadows", label: "1-RPP sharp sun shadows", hint: "Aliases reduced-rate tiled RT sun shadows to full 1-ray-per-pixel clarity.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(1, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "sunAlphaRt", label: "Alpha-tested foliage RT shadows", hint: "Enables alpha-tested leaf and foliage cutouts in ray-traced sun shadow passes.", default_val: "off", kind: Toggle, restart_only: true, tag: Some("Beta"), impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "rtNearRadius", label: "RT distance cull radius", hint: "Culls ray-tracing TLAS instances beyond this distance from the camera (in metres).", default_val: "off", kind: Choice(&["off", "150", "250", "400", "600"]), restart_only: true, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "rawReflections", label: "Raw reflections (for RR)", hint: "Bypasses the title's spatial reflection filter so DLSS Ray Reconstruction denoises raw rays.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(1, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "rrGlassGuides", label: "RR multi-layer glass guides", hint: "Merges glass surface albedo and normals into Ray Reconstruction guide buffers.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Ray tracing & lighting", key: "rrFireflyDamper", label: "RR 9×9 firefly damper", hint: "Suppresses bright single-pixel specular spikes before Ray Reconstruction.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },

    // Frame generation
    SettingSpec { section: Graphics, group: "Frame generation", key: "frame_generation", label: "Frame generation", hint: "Inserts generated frames between rendered ones for smoother motion (2x to 4x).", default_val: "2x", kind: Choice(&["off", "2x", "3x", "4x"]), restart_only: false, tag: None, impact: imp(1, 2, 0, 2) },
    SettingSpec { section: Graphics, group: "Frame generation", key: "frame_generator", label: "Frame generation type", hint: "DLSS needs an RTX GPU. FSR and XeSS run on most GPUs.", default_val: "default", kind: Choice(&["default", "dlss", "fsr", "xess"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Frame generation", key: "fgRainFix", label: "FG rain depth/MV stripper", hint: "Strips rain streaks from frame-generation depth and motion vectors to prevent ghosting.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Frame generation", key: "fgEdgeGuard", label: "FSR-FG midpoint edge guard", hint: "Suppresses border streaks and seam artefacts on FSR 2× interpolated frames.", default_val: "adaptive", kind: Choice(&["adaptive", "standard", "off"]), restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Frame generation", key: "gpuPacer", label: "GPU timestamp frame pacer", hint: "Vendor-agnostic GPU-timed input pacing when NVIDIA Reflex and Intel XeLL are inactive.", default_val: "auto", kind: Choice(&["auto", "on", "off"]), restart_only: true, tag: None, impact: imp(0, 0, 0, 2) },

    // Input delay
    SettingSpec { section: Graphics, group: "Input delay", key: "reflex", label: "NVIDIA Reflex", hint: "Reduces input latency by keeping the CPU from queuing frames ahead of the GPU. Boost also holds GPU clocks high.", default_val: "on", kind: Choice(&["off", "on", "boost"]), restart_only: false, tag: None, impact: imp(0, 0, 0, 3) },
    SettingSpec { section: Graphics, group: "Input delay", key: "anti_lag", label: "AMD Radeon Anti-Lag 2", hint: "Reduces input latency on AMD Radeon GPUs by pacing CPU frame starts directly to the GPU.", default_val: "off", kind: Choice(&["off", "on"]), restart_only: false, tag: None, impact: imp(0, 0, 0, 3) },
    SettingSpec { section: Graphics, group: "Input delay", key: "frame_warp", label: "Reflex 2 Frame Warp", hint: "Shifts each frame to your latest mouse movement just before it reaches the screen for faster camera response.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("Beta"), impact: imp(0, 0, 0, 3) },
    SettingSpec { section: Graphics, group: "Input delay", key: "frame_warp_reach", label: "Frame Warp reach", hint: "Max camera shift per frame in degrees. Above 1.9 leaves NGX's cleanest kernel and can smear edges.", default_val: "1.9", kind: Choice(&["1.0", "1.5", "1.9", "2.5", "3.0", "4.0"]), restart_only: false, tag: None, impact: NONE },

    // Detail
    SettingSpec { section: Graphics, group: "Detail", key: "texture_detail", label: "Texture detail", hint: "Lower this if you run out of VRAM. Each level down drops streamed textures one step coarser.", default_val: "full", kind: Choice(&["full", "1 level down", "2 levels down"]), restart_only: false, tag: None, impact: imp(0, 3, 0, 0) },
    SettingSpec { section: Graphics, group: "Detail", key: "texture_sharpness", label: "Texture sharpness", hint: "Sharp keeps fine detail when upscaling. Choose Soft if metal grating or fabric shimmers.", default_val: "sharp", kind: Choice(&["sharp", "soft", "off"]), restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Detail", key: "anisotropic_filtering", label: "16x anisotropic filtering", hint: "Keeps roads, floors and walls sharp when seen at a low angle. Off uses the game's lower levels.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Detail", key: "shadow_smoothing", label: "Shadow smoothing", hint: "Applies a spatial filter to local RT shadows to reduce flicker and shimmer.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Detail", key: "full_reflections", label: "Full-detail reflections", hint: "Reflections in water and glass look sharper. Costs some FPS.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Detail", key: "draw_scale", label: "Draw distance", hint: "How far away the game draws detailed objects. Lowering it raises the frame rate, most in the city.", default_val: "80%", kind: Choice(DRAW_SCALE_CHOICES), restart_only: false, tag: None, impact: imp(2, 0, 3, 0) },
    SettingSpec { section: Graphics, group: "Detail", key: "crowd_density", label: "Pedestrian density", hint: "Fewer pedestrians reduce CPU load in busy areas.", default_val: "75%", kind: Choice(DENSITY_CHOICES), restart_only: false, tag: None, impact: imp(0, 0, 2, 0) },
    SettingSpec { section: Graphics, group: "Detail", key: "traffic_density", label: "Traffic density", hint: "Fewer vehicles reduce CPU load in busy areas.", default_val: "75%", kind: Choice(DENSITY_CHOICES), restart_only: false, tag: None, impact: imp(0, 0, 2, 0) },

    // Effects
    SettingSpec { section: Graphics, group: "Effects", key: "motion_blur", label: "Motion blur", hint: "Blur during fast camera motion.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: imp(1, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Effects", key: "depth_of_field", label: "Depth of field", hint: "Blurs whatever is outside the camera's focus, mostly in cutscenes.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: imp(1, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Effects", key: "vignette", label: "Vignette", hint: "Darkens the corners of the screen.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Effects", key: "aim_vignette", label: "Aim and speed vignette", hint: "Darkens the corners while you aim or drive fast.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Effects", key: "dark_edges", label: "Dark screen edges", hint: "Darkens the borders of the image. Turn back on if edges look blocky.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Effects", key: "heat_haze", label: "Heat haze", hint: "Shimmer above hot roads and engines.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: imp(1, 0, 0, 0) },

    // Experimental
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering", label: "Neural Rendering", hint: "AI-enhanced lighting for RTX GPUs. Heavy on FPS and VRAM.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("DLSS 5"), impact: imp(3, 3, 0, 0) },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_scale", label: "Neural Rendering resolution", hint: "Lower values raise the frame rate, with softer lighting detail.", default_val: "100%", kind: Choice(&["100%", "75%", "50%", "25%"]), restart_only: false, tag: None, impact: imp(2, 2, 0, 0) },

    // ============================= DISPLAY =============================
    // Screen
    SettingSpec { section: Display, group: "Screen", key: "display_mode", label: "Display mode", hint: "Borderless fills the monitor with Direct Flip. Alt+Enter switches modes in game.", default_val: "borderless", kind: Choice(&["borderless", "windowed"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Screen", key: "resolution", label: "Resolution", hint: "Output frame resolution for window and back buffers.", default_val: "1920x1080", kind: Choice(&["3840x2400", "3840x2160", "3440x1440", "2560x1600", "2560x1440", "1920x1200", "1920x1080", "1680x1050", "1664x936", "1280x800", "1280x720"]), restart_only: true, tag: None, impact: imp(3, 2, 0, 0) },
    SettingSpec { section: Display, group: "Screen", key: "ultrawide", label: "Ultrawide options (uw-options.ini)", hint: "Enables any-resolution patches and FOV/HUD options from uw-options.ini.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Screen", key: "uiPlane4k", label: "4K UI & HUD plane", hint: "Renders HUD elements and menus on a 3840×2160 plane even when playing below 4K.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(0, 1, 0, 0) },
    SettingSpec { section: Display, group: "Screen", key: "vsync", label: "VSync", hint: "Matches frames to the display's refresh rate to prevent tearing. Adds input latency.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(0, 0, 0, 2) },
    SettingSpec { section: Display, group: "Screen", key: "frame_rate", label: "Frame rate limit", hint: "Target FPS cap (20 to 240 or unlimited).", default_val: "unlimited", kind: Choice(&["20", "30", "40", "60", "75", "90", "120", "144", "165", "240", "unlimited"]), restart_only: false, tag: None, impact: imp(0, 0, 2, 0) },

    // Brightness and HDR
    SettingSpec { section: Display, group: "Brightness and HDR", key: "gamma", label: "Gamma", hint: "Adjusts mid-tone brightness in SDR (15 is the title default of 2.4).", default_val: "default", kind: Choice(GAMMA_CHOICES), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr", label: "HDR10", hint: "Turn on HDR in Windows display settings first.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr_peak_brightness", label: "Peak brightness", hint: "Display peak brightness in nits (default 1000).", default_val: "default", kind: Choice(HDR_PEAK_CHOICES), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr_paper_white", label: "HUD brightness", hint: "Brightness of the HUD, menus and overlays in HDR, in nits (default 150).", default_val: "default", kind: Choice(HDR_PAPER_WHITE_CHOICES), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr_black_level", label: "Black level", hint: "Shadow floor in HDR (default 50).", default_val: "default", kind: Choice(HDR_LEVEL_CHOICES), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr_brightness", label: "Picture brightness", hint: "Overall midtone brightness in HDR (default 50).", default_val: "default", kind: Choice(HDR_LEVEL_CHOICES), restart_only: false, tag: None, impact: NONE },

    // Overlays
    SettingSpec { section: Display, group: "Overlays", key: "perfOverlay", label: "Performance overlay", hint: "Initial size of the F9 performance overlay at launch.", default_val: "off", kind: Choice(&["off", "small", "medium"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Overlays", key: "panel_scale", label: "Performance overlay size", hint: "Resize the F9 performance overlay and its text.", default_val: "100%", kind: Choice(&["75%", "100%", "125%", "150%", "200%"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Overlays", key: "hidePipelineBanner", label: "Shader progress bar", hint: "Hides the on-screen shader loading bar while compiling shaders.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: NONE },

    // ============================= CONTROLS =============================
    // Mouse
    SettingSpec { section: Controls, group: "Mouse", key: "nativeAim", label: "Raw mouse aim", hint: "Aims with direct mouse input, without controller-style acceleration.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Mouse", key: "aimSensitivity", label: "Aim sensitivity", hint: "Mouse aim speed when Raw mouse aim is on (default 0.0015).", default_val: "0.0015", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Mouse", key: "sensitivity", label: "Weapon wheel sensitivity", hint: "Camera speed in menus, the weapon wheel, and when raw mouse aim is off (default 0.135).", default_val: "0.135", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Mouse", key: "invertY", label: "Invert Y axis", hint: "Flip vertical look direction.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Mouse", key: "menuMouse", label: "Mouse cursor in menus", hint: "Click menus and drag the map with the mouse.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Mouse", key: "wheelWeaponSwitch", label: "Scroll wheel switches weapons", hint: "Scroll wheel cycles weapons on foot and in the Weapon Wheel.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },

    // Keyboard
    SettingSpec { section: Controls, group: "Keyboard", key: "keybinds", label: "Key bindings", hint: "Customize keyboard and mouse actions saved to bindings.ini.", default_val: "", kind: Subview(SettingsSubview::Keybinds), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Keyboard", key: "prompts", label: "Button icons", hint: "Which button icons the game shows.", default_val: "auto", kind: Choice(&["auto", "keys", "xbox", "playstation"]), restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Keyboard", key: "nativeActions", label: "Extra PC keys", hint: "Adds dedicated keys for headlights, quick throw, shoulder swap, and diving.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Keyboard", key: "autoPadLayout", label: "Match controller layout", hint: "Keeps keyboard keys in step with the controller layout chosen in game.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Keyboard", key: "keyboardDriving", label: "Keyboard vehicle controls", hint: "PC-style controls for driving and flying. F5 toggles them in game.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Keyboard", key: "vehicleAutoCenter", label: "Vehicle camera auto-center", hint: "Recenters the vehicle camera after moving the mouse. F8 toggles it in game.", default_val: "auto", kind: Choice(&["auto", "off", "on"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Keyboard", key: "sprintMode", label: "Sprint input", hint: "How the Sprint key is sent to the game. Match your in-game controller layout.", default_val: "tap", kind: Choice(&["tap", "holda", "click", "hold"]), restart_only: false, tag: None, impact: NONE },

    // Controller
    SettingSpec { section: Controls, group: "Controller", key: "dsInput", label: "PlayStation controller input", hint: "Auto works for most controllers. Choose SDL if yours isn't detected.", default_val: "auto", kind: Choice(&["auto", "native", "sdl"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "dsTriggers", label: "Adaptive triggers", hint: "DualSense trigger resistance. Strong matches the PS5 version.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "dsTriggerStrength", label: "Trigger Strength", hint: "DualSense resistance level.", default_val: "strong", kind: Choice(&["strong", "medium", "weak", "off"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "dsHaptics", label: "Haptic feedback", hint: "Detailed DualSense vibration. Requires a USB connection.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "dsLightbar", label: "Light bar", hint: "Game changes the color with what happens on screen.", default_val: "#9bf06a", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "left_stick_sensitivity", label: "Left stick sensitivity", hint: "Below 100% also lowers the top movement speed.", default_val: "100%", kind: Choice(STICK_SENSITIVITY_CHOICES), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "left_stick_curve", label: "Left stick response", hint: "Quadratic gives finer control near the center of the stick.", default_val: "linear", kind: Choice(&["linear", "quadratic"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "right_stick_sensitivity", label: "Right stick sensitivity", hint: "Below 100% also lowers the top turn speed.", default_val: "100%", kind: Choice(STICK_SENSITIVITY_CHOICES), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "right_stick_curve", label: "Right stick response", hint: "Quadratic gives finer control near the center of the stick.", default_val: "linear", kind: Choice(&["linear", "quadratic"]), restart_only: false, tag: None, impact: NONE },

    // ============================= GAME =============================
    // General
    SettingSpec { section: Game, group: "General", key: "gameLanguage", label: "Game language", hint: "Audio and subtitle language.", default_val: "auto", kind: Choice(&["auto", "en-US", "fr-FR", "de-DE", "it-IT", "es-ES", "es-MX", "pt-BR", "pt-PT", "ru-RU", "pl-PL", "ko-KR", "zh-CN", "zh-TW"]), restart_only: true, tag: None, impact: NONE },

    // Gameplay
    SettingSpec { section: Game, group: "Gameplay", key: "consolePreset", label: "Native presets.zmt override", hint: "Selects the title's internal presets.zmt quality table independently of memory layout.", default_val: "default", kind: Choice(&["default", "series-s", "series-x", "ps5-pro"]), restart_only: true, tag: None, impact: imp(2, 2, 0, 0) },

    // Camera
    SettingSpec { section: Game, group: "Camera", key: "first_person", label: "First-person view", hint: "Plays from first person everywhere or in vehicles only. F7 toggles views in game.", default_val: "off", kind: Choice(&["off", "on", "vehicles"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Game, group: "Camera", key: "first_person_fov", label: "First-person field of view", hint: "Base horizontal field of view at 16:9. Default leaves the camera alone.", default_val: "default", kind: Choice(FIRST_PERSON_FOV_CHOICES), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Game, group: "Camera", key: "firstPersonSuite", label: "Native first-person suite", hint: "Integrates first-person into the camera cycle, HUD, pool cue aim, bikes, and phone.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },

    // Audio
    SettingSpec { section: Game, group: "Audio", key: "stereoAudio", label: "Windows EQ stereo audio", hint: "Routes audio through a pure-Rust stereo WASAPI backend compatible with Windows EQ apps.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: NONE },

    // Fixes
    SettingSpec { section: Game, group: "Fixes", key: "weatherFix", label: "Dynamic weather fix", hint: "Turn on if the weather stops changing.", default_val: "off", kind: Toggle, restart_only: true, tag: Some("Beta"), impact: NONE },
    SettingSpec { section: Game, group: "Fixes", key: "rain_fix", label: "Rain fix override (F10)", hint: "Overrides Rain fix live in game (Default follows the launcher).", default_val: "default", kind: Choice(&["default", "off", "on"]), restart_only: false, tag: None, impact: NONE },

    // Owned content
    SettingSpec { section: Game, group: "Owned content", key: "ultimateEdition", label: "Ultimate Edition", hint: "Turn on if you own it in your dump.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: NONE },

    // ============================= LAUNCHER =============================
    // Appearance
    SettingSpec { section: Launcher, group: "Appearance", key: "uiScale", label: "Interface size", hint: "Make text and buttons bigger or smaller.", default_val: "100%", kind: Choice(&["90%", "100%", "110%", "125%", "150%"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Appearance", key: "theme", label: "Theme", hint: "Switch launcher accent palette.", default_val: "dark", kind: Choice(&["dark", "light", "amber"]), restart_only: false, tag: None, impact: NONE },

    // Behavior
    SettingSpec { section: Launcher, group: "Behavior", key: "autoMinimize", label: "Minimize while playing", hint: "Minimizes launcher on start. Restores when you quit the game.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Behavior", key: "autoRuntimes", label: "Install runtimes automatically", hint: "Lets victory.exe fetch DLSS, FSR, and Agility components automatically.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Behavior", key: "autoCheckUpdates", label: "Check for updates", hint: "Checks GitHub releases for newer victory.exe builds at startup.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Behavior", key: "useVise", label: "VISE runtime optimizations", hint: "Enables VISE runtime integration when supported.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Behavior", key: "rememberWindowState", label: "Remember window size", hint: "Restores window size and maximized state next launch.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Behavior", key: "version", label: "Version", hint: "Check for updates, or install an earlier version.", default_val: "", kind: Subview(SettingsSubview::Version), restart_only: false, tag: None, impact: NONE },

    // Presence (RPC)
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcDiscord", label: "Discord Rich Presence", hint: "Shows VIctory-MA activity in Discord.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcDiscordAppId", label: "Discord App ID", hint: "Optional portal snowflake (or VICTORY_DISCORD_APP_ID).", default_val: "", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcLocalApi", label: "Local Apps Status API", hint: "status.json + 127.0.0.1:17421 for OBS / Stream Deck / bars.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcShowGpu", label: "Show GPU in description", hint: "Includes your GPU model in your Discord activity description.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcShowButtons", label: "Show GitHub button", hint: "Adds the GitHub link button to Discord presence.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },

    // Folders
    SettingSpec { section: Launcher, group: "Folders", key: "dataDir", label: "Saves and settings", hint: "Default: %LOCALAPPDATA%\\victory\\data.", default_val: "", kind: Path, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Folders", key: "cacheDir", label: "Shader cache", hint: "Compiled shaders. Keep it on a fast SSD.", default_val: "", kind: Path, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Folders", key: "bindings", label: "Key bindings file", hint: "Optional. Leave empty to use the bindings set in Controls.", default_val: "", kind: Path, restart_only: false, tag: None, impact: NONE },

    // ============================= ADVANCED =============================
    // Rendering
    SettingSpec { section: Advanced, group: "Rendering", key: "dlssPreset", label: "DLSS model preset", hint: "Selects the DLSS AI model. Leave on default if unsure.", default_val: "default", kind: Choice(&["default", "M", "L", "K", "J", "E", "D", "C", "B", "A"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "dlssInt8", label: "DLSS INT8 acceleration", hint: "Speeds up DLSS on RTX 20/30 and provides DLSS Frame Gen without an unlocker.", default_val: "off", kind: Choice(&["off", "auto-precision", "auto-performance", "m-int8", "m-perf", "l-int8", "l-perf"]), restart_only: false, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Advanced, group: "Rendering", key: "scaling_mode", label: "Title Render Scale", hint: "Game internal render ratio when no replacement upscaler is active.", default_val: "default", kind: Choice(&["default", "1/1", "1/2", "2/3", "3/4", "4/5", "5/6", "7/8", "9/10", "11/12", "14/15", "29/30"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "taa", label: "Temporal anti-aliasing", hint: "Smooths jagged edges by blending several frames (1 is the title default).", default_val: "default", kind: Choice(&["default", "0", "1", "2"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "motion_blur_scale", label: "Motion blur strength", hint: "Strength multiplier on motion blur length (title default is 1).", default_val: "default", kind: Choice(&["default", "0.25", "0.5", "0.75", "1", "1.5", "2"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "motion_blur_limit", label: "Motion blur limit", hint: "Max motion blur length (title default is 16).", default_val: "default", kind: Choice(&["default", "4", "8", "12", "16", "24", "32"]), restart_only: false, tag: None, impact: NONE },

    // GPU & rendering
    SettingSpec { section: Advanced, group: "GPU & rendering", key: "occlusion_batch", label: "Occlusion box batching", hint: "Batch consecutive early-Z occlusion visibility boxes into one instanced draw.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("Beta"), impact: imp(1, 0, 1, 0) },

    // Performance
    SettingSpec { section: Advanced, group: "Performance", key: "asyncCompute", label: "Async compute", hint: "Runs GPU work in parallel for higher FPS. Turn off if your driver crashes.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Advanced, group: "Performance", key: "resizableBar", label: "Resizable BAR uploads", hint: "Uses direct GPU-mapped uploads when Resizable BAR is available. Turn off only for driver troubleshooting.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: imp(1, 0, 1, 0) },
    SettingSpec { section: Advanced, group: "Performance", key: "subrenderWorkers", label: "Rendering threads", hint: "How many CPU threads prepare frames for the GPU. Leave on auto unless testing.", default_val: "auto", kind: Choice(&["auto", "5", "6", "7", "8", "10", "12"]), restart_only: false, tag: None, impact: imp(0, 0, 3, 0) },
    SettingSpec { section: Advanced, group: "Performance", key: "lazyPipelines", label: "Compile shaders on demand", hint: "Starts faster, but each new area stutters the first time you see it.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Performance", key: "gpuCrashDiagnostics", label: "GPU crash diagnostics", hint: "Records extra detail for crash reports. Slightly lowers the frame rate.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },

    // Engine & stability
    SettingSpec { section: Advanced, group: "Engine & stability", key: "blobPack", label: "Memory-mapped PSO blob pack", hint: "Packs compiled pipeline blobs into a single memory-mapped file for faster warm starts.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Engine & stability", key: "tdrRecovery", label: "Post-TDR auto-purge & DRED", hint: "Automatically purges suspect pipelines and enables DRED breadcrumbs after a GPU reset.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Engine & stability", key: "stabilityFixes", label: "High-FPS & X3D stability suite", hint: "Installs 64-bit pool guards, X3D thread fixes, and entity/task crash guards.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Engine & stability", key: "spinFixes", label: "TTAS lock & frame-heap opts", hint: "Replaces blind lock spinning and slow frame-heap division loops on hot CPU paths.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: imp(0, 0, 2, 0) },
    SettingSpec { section: Advanced, group: "Engine & stability", key: "mipStreamingOpt", label: "Adaptive mip pacer & prefetch", hint: "Smooths per-frame texture streaming, holds mips under pressure, and prefetches ahead.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: imp(0, 1, 1, 0) },
    SettingSpec { section: Advanced, group: "Engine & stability", key: "detileGpuXor", label: "Full-swizzle XOR GPU detiler", hint: "Uses GPU compute shaders for full GFX10 XOR swizzle and packed mip-tail detiling.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: imp(1, 0, 1, 0) },
    SettingSpec { section: Advanced, group: "Engine & stability", key: "drawRecords80k", label: "80k draw-record pool", hint: "Expands the title's native draw-record pool to 80,000 entries for dense scenes.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(0, 1, 0, 0) },
    SettingSpec { section: Advanced, group: "Engine & stability", key: "constantHeapOverflow", label: "256 MiB constant-heap overflow", hint: "Appends a demand-committed 256 MiB overflow tail when the 18 MiB constant heap fills.", default_val: "off", kind: Toggle, restart_only: true, tag: Some("Beta"), impact: imp(0, 2, 0, 0) },

    // Memory
    SettingSpec { section: Advanced, group: "Memory", key: "cardBudget", label: "VRAM limit", hint: "VRAM budget cap in MB (min 512, e.g. 8192 for 8 GB). Leave blank for default.", default_val: "", kind: Text, restart_only: false, tag: None, impact: imp(0, 3, 0, 0) },
    SettingSpec { section: Advanced, group: "Memory", key: "streamBudget", label: "Texture streaming budget", hint: "Caps texture streaming memory in MB (min 512, e.g. 4096 for 4 GB). Leave blank for best quality.", default_val: "", kind: Text, restart_only: false, tag: None, impact: imp(0, 3, 0, 0) },
    SettingSpec { section: Advanced, group: "Memory", key: "keptMipsMb", label: "Texture cache", hint: "Extra VRAM reserved for textures in MiB. Leave blank for auto.", default_val: "", kind: Text, restart_only: false, tag: None, impact: imp(0, 2, 0, 0) },
    SettingSpec { section: Advanced, group: "Memory", key: "mipBias", label: "Texture LOD bias", hint: "Negative values (-0.5 to -1.0) sharpen distant textures. Too low causes shimmer.", default_val: "", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Memory", key: "dstorageCacheGb", label: "DirectStorage cache size", hint: "Disk space (GB) for decompressed game data, speeding up loading.", default_val: "", kind: Text, restart_only: false, tag: None, impact: NONE },

    // Presentation
    SettingSpec { section: Advanced, group: "Presentation", key: "allowTearing", label: "Allow tearing", hint: "With VSync off, shows frames immediately for lowest latency. Needed for G-SYNC / FreeSync.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: imp(0, 0, 0, 2) },
    SettingSpec { section: Advanced, group: "Presentation", key: "sync_interval", label: "Sync interval", hint: "Display refreshes per frame; sets the frame rate only while the frame-rate cap is 0.", default_val: "default", kind: Choice(&["default", "1", "2", "3", "4"]), restart_only: false, tag: None, impact: NONE },

    // Overrides
    SettingSpec { section: Advanced, group: "Overrides", key: "experimental", label: "Engine overrides", hint: "Console engine settings untested on PC. They can cause rendering errors.", default_val: "", kind: Subview(SettingsSubview::Experimental), restart_only: false, tag: Some("51 keys"), impact: NONE },
    SettingSpec { section: Advanced, group: "Overrides", key: "mfgUnlocker", label: "Frame generation unlocker DLL", hint: "Leave blank to use the built-in file.", default_val: "", kind: Path, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Overrides", key: "shaderReplace", label: "Shader replacements folder", hint: "Leave blank to use bundled shader-replace/.", default_val: "", kind: Path, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Overrides", key: "driverProfile", label: "NVIDIA driver profile", hint: "Applies recommended 2048 MB shader heap to the NVIDIA driver (asks for admin approval).", default_val: "", kind: Action, restart_only: false, tag: None, impact: NONE },
];

/// When a change made in the launcher reaches the player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applies {
    /// Launcher preference: takes hold as soon as it is changed.
    RightAway,
    /// `bindings.ini`, which `mnk.rs` reads again whenever it is saved.
    WhenSaved,
    /// Read once when the game starts.
    NextLaunch,
    /// Read once when the game starts, and the in-game F10 menu can change it
    /// while playing.
    NextLaunchOrF10,
}

/// Where a setting is written, under which name, and what it reaches
/// `victory.exe` as. The settings inspector shows exactly this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingTarget {
    /// File holding the value.
    pub file: &'static str,
    /// Name of the entry in that file.
    pub entry: &'static str,
    /// Environment variables carrying it. Next to a `settings.ini` entry this
    /// is the variable that wins over the file when it is set.
    pub env: &'static [&'static str],
    /// `victory.exe play` flag carrying it, where it travels as one.
    pub flag: Option<&'static str>,
    pub applies: Applies,
}

const DECK: &str = "deck.json";
const SETTINGS_INI: &str = "settings.ini";
const BINDINGS_INI: &str = "bindings.ini";

/// The variable `victory-game::settings::SETTINGS` lets win over each
/// `settings.ini` key; keys it has none for are absent.
const ENGINE_ENV: &[(&str, &[&str])] = &[
    ("resolution", &["VICTORY_RESOLUTION"]),
    ("display_mode", &["VICTORY_DISPLAY_MODE"]),
    ("hdr", &["VICTORY_HDR"]),
    ("hdr_paper_white", &["VICTORY_HDR_PAPER_WHITE"]),
    ("frame_rate", &["VICTORY_FRAME_RATE"]),
    ("upscaler", &["VICTORY_UPSCALER"]),
    ("upscaler_mode", &["VICTORY_UPSCALER_SCALE"]),
    ("upscaler_sharpening", &["VICTORY_SHARPENING"]),
    ("upscaler_sharpener", &["VICTORY_SHARPENER"]),
    ("ray_reconstruction", &["VICTORY_RR"]),
    ("frame_generation", &["VICTORY_FRAME_GENERATION"]),
    ("frame_generator", &["VICTORY_FRAME_GENERATOR"]),
    ("reflex", &["VICTORY_REFLEX"]),
    ("anti_lag", &["VICTORY_ANTI_LAG"]),
    ("frame_warp_reach", &["VICTORY_FRAME_WARP_MAX_DEG"]),
    ("texture_detail", &["VICTORY_TEXTURE_DETAIL"]),
    ("depth_of_field", &["VICTORY_DEPTH_OF_FIELD"]),
    ("texture_sharpness", &["VICTORY_SECONDARY_MIP_BIAS"]),
    ("anisotropic_filtering", &["VICTORY_ANISO_16"]),
    ("shadow_smoothing", &["VICTORY_SHADOW_SMOOTHING"]),
    ("full_reflections", &["VICTORY_FULL_REFLECTIONS"]),
    ("first_person", &["VICTORY_FIRST_PERSON"]),
    ("vignette", &["VICTORY_VIGNETTE"]),
    ("aim_vignette", &["VICTORY_AIM_VIGNETTE"]),
    ("dark_edges", &["VICTORY_DARK_EDGES"]),
    ("heat_haze", &["VICTORY_HEAT_HAZE"]),
    ("draw_scale", &["VICTORY_DRAW_SCALE"]),
    ("crowd_density", &["VICTORY_CROWD_DENSITY"]),
    ("traffic_density", &["VICTORY_TRAFFIC_DENSITY"]),
    ("panel_scale", &["VICTORY_PANEL_SCALE"]),
];

/// Settings kept in `deck.json` and handed to `victory.exe` as environment
/// variables at launch (`deck-config::build_launch_env`,
/// `deck-platform::apply_backed_env`).
pub const LAUNCH_ENV: &[(&str, &[&str])] = &[
    ("fastLighting", &["VICTORY_FAST_LIGHTING"]),
    ("sharpSunShadows", &["VICTORY_SHARP_SUN_SHADOWS"]),
    ("sunAlphaRt", &["VICTORY_SUN_ALPHA_RT"]),
    ("rawReflections", &["VICTORY_RAW_REFLECTIONS"]),
    ("fastVrs", &["VICTORY_FAST_VRS"]),
    ("mipBiasStatic", &["VICTORY_MIP_BIAS_STATIC"]),
    ("drawRecords80k", &["VICTORY_DRAW_RECORDS_80K"]),
    ("constantHeapOverflow", &["VICTORY_CONSTANT_HEAP_OVERFLOW"]),
    ("rrGlassGuides", &["VICTORY_RR_GLASS_GUIDES"]),
    ("rrFireflyDamper", &["VICTORY_RR_FIREFLY_DAMPER"]),
    ("fgRainFix", &["VICTORY_FG_RAIN_FIX"]),
    ("firstPersonSuite", &["VICTORY_FIRST_PERSON_SUITE"]),
    ("blobPack", &["VICTORY_BLOB_PACK"]),
    ("stabilityFixes", &["VICTORY_STABILITY_FIXES"]),
    ("spinFixes", &["VICTORY_SPIN_FIXES"]),
    ("detileGpuXor", &["VICTORY_DETILE_GPU_XOR"]),
    ("tdrRecovery", &["VICTORY_TDR_PURGE", "VICTORY_AUTO_DRED"]),
    ("mipStreamingOpt", &["VICTORY_MIP_PACE", "VICTORY_MIP_HOLD", "VICTORY_MIP_AHEAD"]),
    ("rtNearRadius", &["VICTORY_RT_NEAR_RADIUS"]),
    ("fgEdgeGuard", &["VICTORY_FG_EDGE_GUARD"]),
    ("gpuPacer", &["VICTORY_GPU_PACER"]),
    ("consolePreset", &["VICTORY_CONSOLE_PRESET"]),
    ("stereoAudio", &["VICTORY_STEREO_AUDIO"]),
    ("uiPlane4k", &["VICTORY_4K_UI_PLANE"]),
    ("resizableBar", &["VICTORY_RESIZABLE_BAR"]),
    ("vsync", &["VICTORY_VSYNC"]),
    ("allowTearing", &["VICTORY_NO_TEARING"]),
    ("ultrawide", &["VICTORY_ULTRAWIDE"]),
    ("weatherFix", &["VICTORY_WEATHER_FIX"]),
    ("gameLanguage", &["VICTORY_GAME_LANGUAGE"]),
    ("ultimateEdition", &["VICTORY_OWNED"]),
    ("dlssPreset", &["VICTORY_DLSS_PRESET"]),
    ("dlssInt8", &["VICTORY_DLSS_INT8"]),
    ("asyncCompute", &["VICTORY_ASYNC_COMPUTE"]),
    ("subrenderWorkers", &["VICTORY_SUBRENDER_WORKERS"]),
    ("lazyPipelines", &["VICTORY_LAZY_PIPELINES"]),
    ("gpuCrashDiagnostics", &["VICTORY_D3D12_DRED"]),
    ("keptMipsMb", &["VICTORY_KEPT_MIPS_MB"]),
    ("mipBias", &["VICTORY_MIP_BIAS"]),
    ("dstorageCacheGb", &["VICTORY_DSTORAGE_CACHE_GB"]),
    ("hidePipelineBanner", &["VICTORY_HIDE_PIPELINE_BANNER"]),
    ("dsInput", &["VICTORY_DUALSENSE", "VICTORY_DS_SDL"]),
    ("dsTriggers", &["VICTORY_DS_TRIGGERS"]),
    ("dsTriggerStrength", &["VICTORY_DS_TRIGGER_STRENGTH"]),
    ("dsHaptics", &["VICTORY_DS_HAPTICS"]),
    ("dsLightbar", &["VICTORY_DS_LIGHTBAR"]),
    ("mfgUnlocker", &["VICTORY_MFG_UNLOCKER"]),
    ("shaderReplace", &["VICTORY_SHADER_REPLACE"]),
    ("bindings", &["VICTORY_MNK_BINDINGS"]),
];

/// `deck.json` fields whose name differs from the setting key.
const DECK_FIELDS: &[(&str, &str)] = &[
    ("weatherFix", "weather_fix"),
    ("dsLightbar", "dualsense_color"),
    ("mfgUnlocker", "mfg_unlocker_path"),
    ("shaderReplace", "shader_replace_dir"),
    ("bindings", "bindings_path"),
    ("uiScale", "ui_scale_pct"),
    ("autoMinimize", "auto_minimize"),
    ("autoRuntimes", "auto_runtimes"),
    ("autoCheckUpdates", "auto_check_updates"),
    ("useVise", "use_vise"),
    ("rememberWindowState", "remember_window"),
    ("rpcDiscord", "rpc_discord_enabled"),
    ("rpcDiscordAppId", "rpc_discord_app_id"),
    ("rpcLocalApi", "rpc_local_enabled"),
    ("rpcShowGpu", "rpc_show_gpu"),
    ("rpcShowButtons", "rpc_show_buttons"),
];

const PREF_ENTRIES: &[(&str, &str)] = &[
    ("nativeAim", "NativeAim"),
    ("aimSensitivity", "AimSensitivity"),
    ("sensitivity", "Sensitivity"),
    ("invertY", "InvertY"),
    ("menuMouse", "MenuMouse"),
    ("wheelWeaponSwitch", "WheelWeaponSwitch"),
    ("prompts", "Prompts"),
    ("nativeActions", "NativeActions"),
    ("autoPadLayout", "AutoPadLayout"),
    ("keyboardDriving", "KeyboardDriving"),
    ("vehicleAutoCenter", "VehicleAutoCenter"),
    ("sprintMode", "SprintMode"),
];

fn pick<T: Copy>(table: &[(&'static str, T)], key: &str) -> Option<T> {
    table.iter().find(|(k, _)| *k == key).map(|&(_, v)| v)
}

/// Where `key` is stored and how it reaches the game; `None` for the rows that
/// only open a page or run an action, and for `preset`, which is a shorthand
/// for the settings it fills in.
pub fn setting_target(key: &str) -> Option<SettingTarget> {
    let at = |file, entry, env, applies| SettingTarget { file, entry, env, flag: None, applies };
    let flagged = |entry, flag| SettingTarget {
        file: DECK,
        entry,
        env: &[],
        flag: Some(flag),
        applies: Applies::NextLaunch,
    };
    match key {
        "console" => return Some(at("menu_style.ini", "console", &[], Applies::NextLaunch)),
        "perfOverlay" => {
            let env: &[&str] = &["VICTORY_PERF_OVERLAY"];
            return Some(at("menu_style.ini", "perf_overlay", env, Applies::NextLaunch));
        }
        "dataDir" => return Some(at("victory.toml", "data_dir", &["VICTORY_DATA_DIR"], Applies::NextLaunch)),
        "cacheDir" => return Some(at("victory.toml", "cache_dir", &["VICTORY_CACHE_DIR"], Applies::NextLaunch)),
        "cardBudget" => return Some(flagged("cardBudget", "--card-budget")),
        "streamBudget" => return Some(flagged("streamBudget", "--stream-budget")),
        "useVise" => return Some(flagged("use_vise", "--no-vise")),
        "autoRuntimes" => return Some(flagged("auto_runtimes", "--no-auto-fetch")),
        "renderer" => return Some(flagged("renderer", "native")),
        _ => {}
    }
    if let Some(k) = ENGINE_SETTINGS_KEYS.iter().copied().find(|k| *k == key) {
        let live = ALL_SETTINGS.iter().any(|s| s.key == key && !s.restart_only);
        let applies = if live { Applies::NextLaunchOrF10 } else { Applies::NextLaunch };
        return Some(at(SETTINGS_INI, k, pick(ENGINE_ENV, key).unwrap_or(&[]), applies));
    }
    if let Some(entry) = pick(PREF_ENTRIES, key) {
        let env: &[&str] = if key == "prompts" { &["VICTORY_PROMPTS"] } else { &[] };
        return Some(at(BINDINGS_INI, entry, env, Applies::WhenSaved));
    }
    let spec = ALL_SETTINGS.iter().find(|s| s.key == key)?;
    if key == "preset" || matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action) {
        return None;
    }
    let entry = pick(DECK_FIELDS, key).unwrap_or(spec.key);
    Some(match pick(LAUNCH_ENV, key) {
        Some(env) => at(DECK, entry, env, Applies::NextLaunch),
        None => at(DECK, entry, &[], Applies::RightAway),
    })
}

/// 5 groups + 51 console engine override keys matching `victory-game::settings::SETTINGS`.
pub struct EngineOverrideSpec {
    pub group: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    pub choices: &'static [&'static str],
}

const Q_ALL: &[&str] = &["default", "low", "medium", "high", "ultra"];
const SW: &[&str] = &["default", "off", "on"];
const NUM_03: &[&str] = &["default", "0", "1", "2", "3"];
const DIST_SCALE: &[&str] = &["default", "0.25", "0.5", "0.75", "1", "1.5", "2", "4"];
const HD_VEHICLES: &[&str] = &["default", "0", "1", "2", "3", "4", "6", "8"];

pub const ENGINE_OVERRIDES: &[EngineOverrideSpec] = &[
    // Shadows and ray tracing (13)
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "bvh_quality", label: "BVH quality", choices: Q_ALL },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "rt_directional_shadows", label: "RT directional shadows", choices: Q_ALL },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "rt_lod_light_shadows", label: "RT LOD light shadows", choices: SW },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "rt_dynamic_shadows", label: "RT dynamic shadows", choices: SW },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "directional_shadow_quality", label: "Sun shadows", choices: Q_ALL },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "local_shadow_quality", label: "Local light shadows", choices: Q_ALL },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "shadow_soft_shadows", label: "Soft shadows", choices: Q_ALL },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "directional_screen_space_shadow_quality", label: "Screen-space sun shadows", choices: NUM_03 },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "shadow_alpha_shadow_quality", label: "Alpha shadow quality", choices: Q_ALL },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "shadow_alpha_tinted_shadows", label: "Tinted alpha shadows", choices: SW },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "shadow_grass_shadows", label: "Grass shadows", choices: Q_ALL },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "shadow_long_shadows", label: "Long shadows", choices: SW },
    EngineOverrideSpec { group: "Shadows and ray tracing", key: "shadow_particle_shadows", label: "Particle shadows", choices: SW },

    // Lighting and fog (7)
    EngineOverrideSpec { group: "Lighting and fog", key: "global_illumination_quality", label: "Global illumination", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "lighting_quality", label: "Lighting quality", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "subsurface_scatter_quality", label: "Subsurface scattering", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "volumetrics_quality", label: "Fog and light shafts", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "volumetrics_lighting_quality", label: "Volumetric lighting", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "volumetrics_raymarch_resolution_unclamped", label: "Unclamped raymarch res", choices: SW },
    EngineOverrideSpec { group: "Lighting and fog", key: "timecycle_quality", label: "Timecycle quality", choices: Q_ALL },

    // Water and reflections (6)
    EngineOverrideSpec { group: "Water and reflections", key: "water_quality", label: "Water", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "water_lighting_quality", label: "Water lighting", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "water_simulation_quality", label: "Water simulation", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "water_surface_wave_sim_quality", label: "Water wave simulation", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "reflection_quality", label: "Reflections", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "mirror_quality", label: "Mirrors", choices: Q_ALL },

    // Textures and distance (6)
    EngineOverrideSpec { group: "Textures and distance", key: "texture_quality", label: "Engine texture quality", choices: Q_ALL },
    EngineOverrideSpec { group: "Textures and distance", key: "texture_streaming_quality", label: "Texture streaming quality", choices: Q_ALL },
    EngineOverrideSpec { group: "Textures and distance", key: "decoration_resolution_shift", label: "Decoration texture res", choices: NUM_03 },
    EngineOverrideSpec { group: "Textures and distance", key: "lod_scale", label: "Object distance", choices: DIST_SCALE },
    EngineOverrideSpec { group: "Textures and distance", key: "tex_lod_scale_global", label: "Texture distance", choices: DIST_SCALE },
    EngineOverrideSpec { group: "Textures and distance", key: "grass_lod", label: "Grass distance", choices: DIST_SCALE },

    // World, vehicles and people (19)
    EngineOverrideSpec { group: "World, vehicles and people", key: "particle_quality", label: "Particles", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "tessellation", label: "Tessellation", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "tree_quality", label: "Trees", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "tree_tessellation_enabled", label: "Tree tessellation", choices: SW },
    EngineOverrideSpec { group: "World, vehicles and people", key: "async_compute_enabled", label: "Engine async compute", choices: SW },
    EngineOverrideSpec { group: "World, vehicles and people", key: "damage_models_enabled", label: "Damage models", choices: SW },
    EngineOverrideSpec { group: "World, vehicles and people", key: "decal_quality", label: "Decal quality", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "deepsurface_quality", label: "Deep surface quality", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "fur_display_quality", label: "Fur display quality", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "hair_gpu_memory_budget", label: "Hair GPU memory budget", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "hair_simulation_quality", label: "Hair simulation quality", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "pom_quality", label: "Parallax occlusion", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "ped_max_texture_quality", label: "Pedestrian max textures", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "ped_prop_max_texture_quality", label: "Pedestrian prop textures", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "vehicle_max_texture_quality", label: "Vehicle max textures", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "vehicle_hd_count", label: "HD vehicle count", choices: HD_VEHICLES },
    EngineOverrideSpec { group: "World, vehicles and people", key: "weapon_max_texture_quality", label: "Weapon max textures", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "map_msaa", label: "Map MSAA", choices: SW },
    EngineOverrideSpec { group: "World, vehicles and people", key: "vrs_enabled", label: "Variable rate shading", choices: SW },
];

/// 6 keybind groups covering all 39 `CONTROLS` actions from
/// `crates/victory-hle/src/modules/gameinput/mnk.rs`.
pub struct KeybindActionSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub pad: &'static str,
    pub default_bind: &'static str,
}

pub struct KeybindGroupSpec {
    pub title: &'static str,
    pub collapsible: bool,
    pub actions: &'static [KeybindActionSpec],
}

pub const KEYBIND_GROUPS: &[KeybindGroupSpec] = &[
    KeybindGroupSpec {
        title: "Extra PC keys",
        collapsible: false,
        actions: &[
            KeybindActionSpec { key: "Headlights", label: "Headlights", pad: "PC key", default_bind: "H" },
            KeybindActionSpec { key: "QuickThrow", label: "Quick throw / Detonate", pad: "PC key", default_bind: "G" },
            KeybindActionSpec { key: "SwitchShoulder", label: "Switch shoulder", pad: "PC key", default_bind: "X" },
            KeybindActionSpec { key: "Dive", label: "Dive underwater", pad: "PC key", default_bind: "Ctrl" },
            KeybindActionSpec { key: "VehicleAim", label: "Aim from vehicle", pad: "PC key", default_bind: "Mouse2" },
            KeybindActionSpec { key: "Focus", label: "Focus / Special ability", pad: "LS+RS", default_bind: "CapsLock, Mouse4" },
        ],
    },
    KeybindGroupSpec {
        title: "Vehicles and aircraft",
        collapsible: false,
        actions: &[
            KeybindActionSpec { key: "Horn", label: "Horn", pad: "LS", default_bind: "N" },
            KeybindActionSpec { key: "Handbrake", label: "Handbrake", pad: "Car A", default_bind: "Space" },
            KeybindActionSpec { key: "AircraftYawLeft", label: "Aircraft yaw left", pad: "Air X", default_bind: "Q" },
            KeybindActionSpec { key: "AircraftYawRight", label: "Aircraft yaw right", pad: "Air B", default_bind: "E" },
            KeybindActionSpec { key: "AircraftPitchForward", label: "Aircraft pitch forward", pad: "LS Up", default_bind: "Shift" },
            KeybindActionSpec { key: "AircraftPitchBack", label: "Aircraft pitch back", pad: "LS Down", default_bind: "Ctrl" },
            KeybindActionSpec { key: "AircraftGear", label: "Landing gear", pad: "LS", default_bind: "G" },
        ],
    },
    KeybindGroupSpec {
        title: "Movement and sprint",
        collapsible: false,
        actions: &[
            KeybindActionSpec { key: "MoveUp", label: "Move forward / Accelerate", pad: "LS Up", default_bind: "W" },
            KeybindActionSpec { key: "MoveDown", label: "Move backward / Brake", pad: "LS Down", default_bind: "S" },
            KeybindActionSpec { key: "MoveLeft", label: "Move left / Steer left", pad: "LS Left", default_bind: "A" },
            KeybindActionSpec { key: "MoveRight", label: "Move right / Steer right", pad: "LS Right", default_bind: "D" },
            KeybindActionSpec { key: "Sprint", label: "Auto-sprint (optional)", pad: "Sprint", default_bind: "none" },
        ],
    },
    KeybindGroupSpec {
        title: "Combat and actions",
        collapsible: false,
        actions: &[
            KeybindActionSpec { key: "RT", label: "Fire / Attack", pad: "RT", default_bind: "Mouse1" },
            KeybindActionSpec { key: "LT", label: "Aim / Brake", pad: "LT", default_bind: "Mouse2" },
            KeybindActionSpec { key: "A", label: "Run / Sprint / Confirm", pad: "A", default_bind: "Shift, Enter" },
            KeybindActionSpec { key: "B", label: "Reload / Cancel / Melee", pad: "B", default_bind: "R, Backspace" },
            KeybindActionSpec { key: "X", label: "Jump / Climb / Boat jump", pad: "X", default_bind: "Space, X" },
            KeybindActionSpec { key: "Y", label: "Enter / Exit vehicle", pad: "Y", default_bind: "F" },
            KeybindActionSpec { key: "LB", label: "Weapon wheel", pad: "LB", default_bind: "Tab" },
            KeybindActionSpec { key: "RB", label: "Take cover / Fire from vehicle", pad: "RB", default_bind: "Q, Mouse5" },
            KeybindActionSpec { key: "LS", label: "Crouch / Gear", pad: "LS", default_bind: "Ctrl" },
            KeybindActionSpec { key: "RS", label: "Look behind", pad: "RS", default_bind: "C, Mouse3" },
        ],
    },
    KeybindGroupSpec {
        title: "Phone and menus",
        collapsible: false,
        actions: &[
            KeybindActionSpec { key: "Menu", label: "Pause menu", pad: "Menu", default_bind: "Esc" },
            KeybindActionSpec { key: "View", label: "Map / View", pad: "View", default_bind: "V" },
            KeybindActionSpec { key: "DpadUp", label: "D-Pad Up / Phone", pad: "D-Up", default_bind: "Up" },
            KeybindActionSpec { key: "DpadDown", label: "D-Pad Down", pad: "D-Down", default_bind: "Down" },
            KeybindActionSpec { key: "DpadLeft", label: "D-Pad Left", pad: "D-Left", default_bind: "Left" },
            KeybindActionSpec { key: "DpadRight", label: "Interact / D-Pad Right", pad: "D-Right", default_bind: "E, Right" },
        ],
    },
    KeybindGroupSpec {
        title: "Minigame right stick controls",
        collapsible: true,
        actions: &[
            KeybindActionSpec { key: "RightStickMouse", label: "Hold for Mouse Right-Stick", pad: "360° RS", default_bind: "Alt" },
            KeybindActionSpec { key: "LookUp", label: "Right stick up", pad: "RS Up", default_bind: "I" },
            KeybindActionSpec { key: "LookDown", label: "Right stick down", pad: "RS Down", default_bind: "K" },
            KeybindActionSpec { key: "LookLeft", label: "Right stick left", pad: "RS Left", default_bind: "J" },
            KeybindActionSpec { key: "LookRight", label: "Right stick right", pad: "RS Right", default_bind: "L" },
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn covers_all_six_settings_sections_and_subviews() {
        for sec in SettingsSection::ALL {
            assert!(
                ALL_SETTINGS.iter().any(|s| s.section == sec),
                "missing settings for {:?}",
                sec
            );
        }
        let mut keys = HashSet::new();
        for s in ALL_SETTINGS {
            assert!(keys.insert(s.key), "duplicate setting key: {}", s.key);
            if let SettingKind::Choice(opts) = s.kind {
                assert!(
                    opts.contains(&s.default_val),
                    "default {:?} not in choices for {}",
                    s.default_val,
                    s.key
                );
            }
        }
        for must_have in [
            "preset",
            "console",
            "upscaler",
            "frame_generation",
            "frame_generator",
            "neural_rendering",
            "neural_rendering_scale",
            "reflex",
            "frame_warp",
            "frame_warp_reach",
            "resolution",
            "hdr",
            "keybinds",
            "dsTriggers",
            "rain_fix",
            "dlssInt8",
            "streamBudget",
            "cardBudget",
            "allowTearing",
            "experimental",
            "driverProfile",
            "version",
            "autoCheckUpdates",
            "useVise",
            "rpcDiscordAppId",
            "rpcLocalApi",
            "rt_parts_off",
            "light_cache",
            "colour_filter",
            "occlusion_batch",
            "fastLighting",
            "sharpSunShadows",
            "sunAlphaRt",
            "rtNearRadius",
            "rawReflections",
            "rrGlassGuides",
            "rrFireflyDamper",
            "fastVrs",
            "mipBiasStatic",
            "fgRainFix",
            "fgEdgeGuard",
            "gpuPacer",
            "firstPersonSuite",
            "consolePreset",
            "blobPack",
            "tdrRecovery",
            "stabilityFixes",
            "spinFixes",
            "mipStreamingOpt",
            "detileGpuXor",
            "drawRecords80k",
            "constantHeapOverflow",
            "anti_lag",
            "shadow_smoothing",
            "renderer",
            "stereoAudio",
            "uiPlane4k",
            "resizableBar",
        ] {
            assert!(keys.contains(must_have), "missing key: {must_have}");
        }
        for omitted in [
            "useMfgUnlocker",
            "skipIntro",
            "rainFix",
            "color_filter",
            "aspectRatio",
            "noLetterbox",
            "frame_pacing",
            "panel_key",
            "perf_alerts",
            "viceCityPack",
            "aircraftBumperYaw",
            "aircraftTenkeyless",
            "desktopShortcut",
            "prepareMode",
            "language",
            "gameDir",
            "victoryExe",
            "neural_rendering_passes",
            "neural_rendering_style",
            "neural_rendering_strength",
            "neural_rendering_detail",
            "neural_rendering_local_tone",
            "neural_rendering_skin_detail",
            "neural_rendering_auto_mask",
            "neural_rendering_preset",
        ] {
            assert!(!keys.contains(omitted), "omitted key still present: {omitted}");
        }
    }

    #[test]
    fn engine_settings_keys_count_and_overrides_valid() {
        assert_eq!(ENGINE_SETTINGS_KEYS.len(), 134);
        let engine_set: HashSet<&str> = ENGINE_SETTINGS_KEYS.iter().copied().collect();
        assert_eq!(engine_set.len(), 134, "duplicate key in ENGINE_SETTINGS_KEYS");

        for live_key in ["rt_parts_off", "light_cache", "colour_filter", "occlusion_batch", "anti_lag"] {
            assert!(engine_set.contains(live_key), "missing live engine key: {live_key}");
            let spec = ALL_SETTINGS
                .iter()
                .find(|s| s.key == live_key)
                .unwrap_or_else(|| panic!("missing ALL_SETTINGS row for {live_key}"));
            assert!(!spec.restart_only, "{live_key} must be live (restart_only: false)");
        }
        assert!(engine_set.contains("shadow_smoothing"));
        assert_eq!(setting_hw_req("ray_reconstruction"), HardwareReq::NvidiaRtx);
        assert_eq!(setting_hw_req("neural_rendering"), HardwareReq::NvidiaRtx);
        assert_eq!(setting_hw_req("neural_rendering_scale"), HardwareReq::NvidiaRtx);
        assert_eq!(setting_hw_req("frame_warp"), HardwareReq::NvidiaRtx);
        assert_eq!(setting_hw_req("dlssPreset"), HardwareReq::NvidiaRtx);
        assert_eq!(setting_hw_req("dlssInt8"), HardwareReq::NvidiaRtx);
        assert_eq!(setting_hw_req("reflex"), HardwareReq::Nvidia);
        assert_eq!(setting_hw_req("driverProfile"), HardwareReq::Nvidia);
        assert_eq!(setting_hw_req("anti_lag"), HardwareReq::Amd);
        assert_eq!(setting_hw_req("upscaler"), HardwareReq::Any);
        assert_eq!(setting_hw_req("renderer"), HardwareReq::Any);
        for env_key in [
            "fastLighting",
            "sharpSunShadows",
            "sunAlphaRt",
            "rtNearRadius",
            "rawReflections",
            "rrGlassGuides",
            "rrFireflyDamper",
            "fastVrs",
            "mipBiasStatic",
            "fgRainFix",
            "fgEdgeGuard",
            "gpuPacer",
            "firstPersonSuite",
            "consolePreset",
            "blobPack",
            "tdrRecovery",
            "stabilityFixes",
            "spinFixes",
            "mipStreamingOpt",
            "detileGpuXor",
            "drawRecords80k",
            "constantHeapOverflow",
            "renderer",
            "stereoAudio",
            "uiPlane4k",
            "resizableBar",
        ] {
            assert!(
                !engine_set.contains(env_key),
                "launch-env key must not be in ENGINE_SETTINGS_KEYS: {env_key}"
            );
        }

        let top_keys: HashSet<&str> = ALL_SETTINGS.iter().map(|s| s.key).collect();
        let mut override_keys = HashSet::new();
        for o in ENGINE_OVERRIDES {
            assert!(
                engine_set.contains(o.key),
                "override key not in ENGINE_SETTINGS_KEYS: {}",
                o.key
            );
            assert!(override_keys.insert(o.key), "duplicate override key: {}", o.key);
            assert!(!top_keys.contains(o.key), "override duplicated in ALL_SETTINGS: {}", o.key);
            assert_eq!(o.choices.first(), Some(&"default"));
        }
        assert_eq!(ENGINE_OVERRIDES.len(), 51);
        let exp = ALL_SETTINGS.iter().find(|s| s.key == "experimental").unwrap();
        assert_eq!(exp.tag, Some(format!("{} keys", ENGINE_OVERRIDES.len()).as_str()));
    }

    #[test]
    fn every_setting_names_where_it_is_stored() {
        for spec in ALL_SETTINGS {
            let target = setting_target(spec.key);
            let has_none = spec.key == "preset"
                || matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action);
            assert_eq!(target.is_none(), has_none, "{}", spec.key);
            let Some(t) = target else { continue };
            // A value the game gets by variable or flag cannot take hold before
            // the next launch, whatever the row says.
            if t.file == DECK && (!t.env.is_empty() || t.flag.is_some()) {
                assert_eq!(t.applies, Applies::NextLaunch, "{}", spec.key);
            }
        }
        for (key, _) in LAUNCH_ENV {
            assert!(ALL_SETTINGS.iter().any(|s| s.key == *key), "no row for {key}");
        }
        for (key, _) in ENGINE_ENV {
            assert!(ENGINE_SETTINGS_KEYS.contains(key), "not an engine key: {key}");
        }
        assert_eq!(PREF_ENTRIES.len(), BINDINGS_PREF_KEYS.len());
        let mode = setting_target("upscaler_mode").unwrap();
        assert_eq!((mode.file, mode.entry), ("settings.ini", "upscaler_mode"));
        assert_eq!(mode.env, ["VICTORY_UPSCALER_SCALE"]);
        assert_eq!(setting_target("dataDir").unwrap().file, "victory.toml");
    }

    #[test]
    fn keybind_groups_match_39_defaults() {
        assert_eq!(KEYBIND_GROUPS.len(), 6);
        let mut seen = HashSet::new();
        let expected: &[(&str, &str)] = &[
            ("MoveUp", "W"),
            ("MoveDown", "S"),
            ("MoveLeft", "A"),
            ("MoveRight", "D"),
            ("Sprint", "none"),
            ("RT", "Mouse1"),
            ("LT", "Mouse2"),
            ("A", "Shift, Enter"),
            ("B", "R, Backspace"),
            ("X", "Space, X"),
            ("Y", "F"),
            ("LB", "Tab"),
            ("RB", "Q, Mouse5"),
            ("LS", "Ctrl"),
            ("RS", "C, Mouse3"),
            ("Focus", "CapsLock, Mouse4"),
            ("Menu", "Esc"),
            ("View", "V"),
            ("DpadUp", "Up"),
            ("DpadDown", "Down"),
            ("DpadLeft", "Left"),
            ("DpadRight", "E, Right"),
            ("Horn", "N"),
            ("Handbrake", "Space"),
            ("AircraftYawLeft", "Q"),
            ("AircraftYawRight", "E"),
            ("AircraftPitchForward", "Shift"),
            ("AircraftPitchBack", "Ctrl"),
            ("AircraftGear", "G"),
            ("Headlights", "H"),
            ("QuickThrow", "G"),
            ("SwitchShoulder", "X"),
            ("Dive", "Ctrl"),
            ("VehicleAim", "Mouse2"),
            ("RightStickMouse", "Alt"),
            ("LookUp", "I"),
            ("LookDown", "K"),
            ("LookLeft", "J"),
            ("LookRight", "L"),
        ];
        assert_eq!(expected.len(), 39);
        let expected_map: std::collections::HashMap<&str, &str> =
            expected.iter().copied().collect();

        for g in KEYBIND_GROUPS {
            for a in g.actions {
                assert!(seen.insert(a.key), "duplicate keybind action: {}", a.key);
                assert_eq!(
                    expected_map.get(a.key).copied(),
                    Some(a.default_bind),
                    "default bind mismatch for {}",
                    a.key
                );
            }
        }
        assert_eq!(seen.len(), 39);
        assert_eq!(BINDINGS_PREF_KEYS.len(), 12);
    }

    #[test]
    fn zero_forbidden_names() {
        let forbidden: &[&str] = &[
            concat!("vo", "dka"),
            concat!("sk", "uza"),
            concat!("la", "rp"),
            concat!("dar", "ner"),
        ];
        let check = |text: &str| {
            let lower = text.to_ascii_lowercase();
            for term in forbidden {
                assert!(!lower.contains(term), "forbidden name found in: {text}");
            }
        };
        for s in ALL_SETTINGS {
            check(s.group);
            check(s.key);
            check(s.label);
            check(s.hint);
            check(s.default_val);
            if let Some(tag) = s.tag {
                check(tag);
            }
        }
        for o in ENGINE_OVERRIDES {
            check(o.group);
            check(o.key);
            check(o.label);
        }
        for g in KEYBIND_GROUPS {
            check(g.title);
            for a in g.actions {
                check(a.key);
                check(a.label);
                check(a.default_bind);
            }
        }
        for k in ENGINE_SETTINGS_KEYS {
            check(k);
        }
        for k in BINDINGS_PREF_KEYS {
            check(k);
        }
    }
}

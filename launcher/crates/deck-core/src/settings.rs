//! Exact Vodka settings layout, option catalog, keybind groups, and engine overrides.
//!
//! Directly mirrors `skuza-oss/vodka` (`launcher/src/pages/settings/sections.ts`,
//! `controls.ts`, `copy.ts`, `rows.ts`, `graphics-presets.ts`, and `keybinds.ts`)
//! while letting the launcher apply its own Victory Green + Vice Coral visual look.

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

/// Vodka's three drill-down subviews (`parents` in `sections.ts`).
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
    /// Action row (`Apply NV Profile`, `Desktop shortcut`).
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

use SettingKind::{Action, Choice, Path, Subview, Text, Toggle};
use SettingsSection::{Advanced, Controls, Display, Game, Graphics, Launcher};

pub const VODKA_SETTINGS: &[SettingSpec] = &[
    // ============================= GRAPHICS =============================
    // Preset
    SettingSpec { section: Graphics, group: "Preset", key: "preset", label: "Quality preset", hint: "Sets upscaling, frame generation, texture quality, draw distance, and crowd and traffic density.", default_val: "balanced", kind: Choice(&["max-fps", "performance", "balanced", "quality"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Preset", key: "console", label: "Console profile", hint: "Series S saves VRAM. Series X adds detail. PS5 Pro maxes visuals (12 GB+ VRAM).", default_val: "series-s", kind: Choice(&["series-s", "series-x", "ps5-pro"]), restart_only: false, tag: None, impact: imp(2, 3, 0, 0) },

    // Image quality
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler", label: "Upscaling", hint: "Renders below your display resolution and rebuilds a sharp image from it. Auto picks the best method for your GPU.", default_val: "default", kind: Choice(&["default", "off", "dlss", "fsr", "xess"]), restart_only: false, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_mode", label: "Upscaling mode", hint: "Lower modes render fewer pixels for higher frame rates. DLAA renders at full resolution for the sharpest image.", default_val: "balanced", kind: Choice(&["ultra performance", "performance", "balanced", "quality", "ultra quality", "native"]), restart_only: false, tag: None, impact: imp(3, 1, 0, 0) },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_sharpener", label: "Sharpening filter", hint: "RCAS looks most natural. CAS brings out fine detail. NIS sharpens edges hardest.", default_val: "default", kind: Choice(&["default", "cas", "nis"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_sharpening", label: "Sharpness", hint: "Raise for crisper detail. Too high adds bright halos around edges.", default_val: "35", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Image quality", key: "ray_reconstruction", label: "Ray Reconstruction", hint: "Replaces the game's denoisers with an AI model, giving cleaner and more stable ray-traced reflections and shadows.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("Beta"), impact: imp(2, 2, 0, 0) },

    // Frame generation
    SettingSpec { section: Graphics, group: "Frame generation", key: "frame_generation", label: "Frame generation", hint: "Inserts generated frames between rendered ones for smoother motion. Best when base FPS is 40 or higher.", default_val: "2x", kind: Choice(&["off", "2x", "3x", "4x", "6x"]), restart_only: false, tag: None, impact: imp(1, 2, 0, 2) },
    SettingSpec { section: Graphics, group: "Frame generation", key: "frame_generator", label: "Frame generation type", hint: "DLSS needs an RTX GPU. FSR and XeSS run on most GPUs.", default_val: "default", kind: Choice(&["default", "dlss", "fsr", "xess"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Frame generation", key: "useMfgUnlocker", label: "Unlock frame generation", hint: "Enables DLSS Frame Generation on RTX 20/30 and 3x/4x Multi Frame Generation on RTX 40. RTX 50 does not need it.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: NONE },

    // Input delay
    SettingSpec { section: Graphics, group: "Input delay", key: "reflex", label: "NVIDIA Reflex", hint: "Reduces input latency by keeping the CPU from queuing frames ahead of the GPU. Boost also holds GPU clocks high.", default_val: "default", kind: Choice(&["default", "off", "on", "boost"]), restart_only: false, tag: None, impact: imp(0, 0, 0, 3) },
    SettingSpec { section: Graphics, group: "Input delay", key: "frame_warp", label: "Reflex Frame Warp", hint: "Shifts each frame to your latest mouse movement just before it reaches the screen for faster camera response.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("Beta"), impact: imp(0, 0, 0, 3) },

    // Detail
    SettingSpec { section: Graphics, group: "Detail", key: "texture_detail", label: "Texture quality", hint: "Lower this if you run out of VRAM. Each step halves texture resolution.", default_val: "0", kind: Choice(&["0", "1", "2"]), restart_only: false, tag: None, impact: imp(0, 3, 0, 0) },
    SettingSpec { section: Graphics, group: "Detail", key: "texture_sharpness", label: "Texture sharpness", hint: "Sharp keeps fine detail when upscaling. Choose Soft if metal grating or fabric shimmers.", default_val: "default", kind: Choice(&["default", "soft", "off"]), restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Detail", key: "anisotropic_filtering", label: "16x anisotropic filtering", hint: "Keeps roads, floors and walls sharp when seen at a low angle. Off uses the game's lower levels.", default_val: "default", kind: Choice(&["default", "off"]), restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Detail", key: "full_reflections", label: "Full-detail reflections", hint: "Reflections in water and glass look sharper. Costs some FPS.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Detail", key: "draw_scale", label: "Draw distance", hint: "How far away the game draws detailed objects. Lowering it raises the frame rate, most in the city.", default_val: "80%", kind: Text, restart_only: false, tag: None, impact: imp(2, 0, 3, 0) },
    SettingSpec { section: Graphics, group: "Detail", key: "crowd_density", label: "Pedestrian density", hint: "Fewer pedestrians reduce CPU load in busy areas.", default_val: "75%", kind: Text, restart_only: false, tag: None, impact: imp(0, 0, 2, 0) },
    SettingSpec { section: Graphics, group: "Detail", key: "traffic_density", label: "Traffic density", hint: "Fewer vehicles reduce CPU load in busy areas.", default_val: "75%", kind: Text, restart_only: false, tag: None, impact: imp(0, 0, 2, 0) },

    // Effects
    SettingSpec { section: Graphics, group: "Effects", key: "motion_blur", label: "Motion blur", hint: "Blur during fast camera motion.", default_val: "default", kind: Choice(&["default", "off", "on"]), restart_only: false, tag: None, impact: imp(1, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Effects", key: "depth_of_field", label: "Depth of field", hint: "Blurs whatever is outside the camera's focus, mostly in cutscenes.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: imp(1, 0, 0, 0) },
    SettingSpec { section: Graphics, group: "Effects", key: "color_filter", label: "Color filter", hint: "Reduces the yellow cast in the picture. 0% leaves it unchanged; 100% is strongest.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Effects", key: "vignette", label: "Vignette", hint: "Darkens the corners of the screen.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Effects", key: "aim_vignette", label: "Aim and speed vignette", hint: "Darkens the corners while you aim or drive fast.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Effects", key: "dark_edges", label: "Dark screen edges", hint: "Darkens the borders of the image. Turn back on if edges look blocky.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Effects", key: "heat_haze", label: "Heat haze", hint: "Shimmer above hot roads and engines.", default_val: "on", kind: Toggle, restart_only: true, tag: None, impact: imp(1, 0, 0, 0) },

    // Experimental (exact 10 Neural Rendering DLSS 5 options from controls.ts)
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering", label: "Neural Rendering", hint: "AI-enhanced lighting for RTX GPUs. Heavy on FPS and VRAM.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("DLSS 5"), impact: imp(3, 3, 0, 0) },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_scale", label: "Neural Rendering resolution", hint: "Lower values raise the frame rate, with softer lighting detail.", default_val: "default", kind: Choice(&["default", "75%", "50%", "25%"]), restart_only: false, tag: None, impact: imp(2, 2, 0, 0) },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_passes", label: "Neural Rendering passes", hint: "Stacks multiple DLSS 5 passes per frame (capped at 1x on 8 GB GPUs).", default_val: "default", kind: Choice(&["default", "2x", "3x"]), restart_only: false, tag: None, impact: imp(3, 3, 0, 0) },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_style", label: "Neural Rendering style", hint: "Natural keeps original exposure. Standard and Cinematic add contrast.", default_val: "default", kind: Choice(&["default", "standard", "cinematic"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_strength", label: "Neural Rendering strength", hint: "Blends the neural result with the original picture in linear light.", default_val: "default", kind: Choice(&["default", "80%", "60%", "40%", "20%"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_detail", label: "Neural Rendering detail", hint: "Controls fine surface micro-contrast without lowering resolution.", default_val: "default", kind: Choice(&["default", "75%", "50%", "25%", "0%"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_local_tone", label: "Neural Rendering local tone", hint: "Adjusts local contrast and tone mapping applied by DLSS 5.", default_val: "default", kind: Choice(&["default", "25%", "50%", "75%", "100%"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_skin_detail", label: "Neural Rendering skin detail", hint: "Controls character skin detail independently of world micro-contrast.", default_val: "default", kind: Choice(&["default", "0%", "25%", "50%", "75%", "100%"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_auto_mask", label: "Neural Rendering auto mask", hint: "Automatically masks characters and foreground elements.", default_val: "default", kind: Choice(&["default", "off"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Graphics, group: "Experimental", key: "neural_rendering_preset", label: "Neural Rendering preset", hint: "Preset B is lighter and faster than Preset A.", default_val: "default", kind: Choice(&["default", "A", "B"]), restart_only: false, tag: None, impact: NONE },

    // ============================= DISPLAY =============================
    // Screen
    SettingSpec { section: Display, group: "Screen", key: "display_mode", label: "Display mode", hint: "Alt+Enter switches between them in game.", default_val: "default", kind: Choice(&["default", "windowed"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Screen", key: "aspectRatio", label: "Aspect ratio", hint: "Matches standard 16:9 or ultrawide 21:9 / 32:9 screens.", default_val: "16:9", kind: Choice(&["16:9", "16:10", "21:9", "32:9"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Screen", key: "resolution", label: "Resolution", hint: "Output frame resolution.", default_val: "1920x1080", kind: Choice(&["1280x720", "1920x1080", "2560x1440", "3840x2160"]), restart_only: true, tag: None, impact: imp(3, 2, 0, 0) },
    SettingSpec { section: Display, group: "Screen", key: "ultrawide", label: "Ultrawide options (uw-options.ini)", hint: "Native display size with FOV/HUD options from uw-options.ini. Applies with Resolution Auto.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Screen", key: "noLetterbox", label: "Remove letterboxing", hint: "Removes the black bars at the top and bottom of cutscenes and the idle camera.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Screen", key: "vsync", label: "VSync", hint: "Matches frames to the display's refresh rate to prevent tearing. Adds input latency.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: imp(0, 0, 0, 2) },
    SettingSpec { section: Display, group: "Screen", key: "frame_rate", label: "Frame rate limit", hint: "A steady lower limit feels smoother than an unstable higher frame rate. 120 adds CPU load.", default_val: "default", kind: Choice(&["default", "20", "30", "40", "60", "120"]), restart_only: false, tag: None, impact: imp(0, 0, 2, 0) },
    SettingSpec { section: Display, group: "Screen", key: "frame_pacing", label: "Smooth frame pacing", hint: "Keeps frames evenly spaced when the game runs below the limit. May add a little input delay.", default_val: "auto", kind: Choice(&["auto", "tight", "off"]), restart_only: false, tag: None, impact: imp(0, 0, 0, 1) },

    // Brightness and HDR
    SettingSpec { section: Display, group: "Brightness and HDR", key: "gamma", label: "Gamma", hint: "Adjusts mid-tone brightness in SDR. Higher values look darker.", default_val: "2.2", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr", label: "HDR", hint: "Turn on HDR in Windows display settings first.", default_val: "off", kind: Toggle, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr_peak_brightness", label: "Peak brightness", hint: "Set to your display's maximum brightness. Too high clips highlights to white.", default_val: "1000", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr_paper_white", label: "HUD brightness", hint: "Brightness of the HUD, menus and subtitles in HDR.", default_val: "200", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr_black_level", label: "Black level", hint: "Lower for deeper blacks. Raise if dark areas lose detail.", default_val: "0", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Brightness and HDR", key: "hdr_brightness", label: "Picture brightness", hint: "Overall picture brightness in HDR.", default_val: "1.0", kind: Text, restart_only: false, tag: None, impact: NONE },

    // Overlays
    SettingSpec { section: Display, group: "Overlays", key: "perfOverlay", label: "Performance overlay", hint: "Show the performance overlay when the game starts.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Overlays", key: "panel_scale", label: "Performance overlay size", hint: "Resize the performance overlay and its text.", default_val: "1.0", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Overlays", key: "panel_key", label: "Performance overlay key", hint: "Cycle the overlay between Off, Simple and Full (default F9/F3).", default_val: "F9", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Overlays", key: "perf_alerts", label: "Performance alerts", hint: "Auto warns when memory or shader compilation slows the game. F11 dismisses.", default_val: "auto", kind: Choice(&["auto", "always", "off"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Display, group: "Overlays", key: "hidePipelineBanner", label: "Shader progress bar", hint: "Hides the on-screen shader loading bar while compiling shaders.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },

    // ============================= CONTROLS =============================
    // Mouse
    SettingSpec { section: Controls, group: "Mouse", key: "nativeAim", label: "Raw mouse aim", hint: "Aims with direct mouse input, without controller-style acceleration.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Mouse", key: "aimSensitivity", label: "Aim sensitivity", hint: "Mouse aim speed when Raw mouse aim is on.", default_val: "1.0", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Mouse", key: "sensitivity", label: "Weapon wheel sensitivity", hint: "Camera speed in menus and the weapon wheel, and when raw mouse aim is off.", default_val: "1.0", kind: Text, restart_only: false, tag: None, impact: NONE },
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
    SettingSpec { section: Controls, group: "Controller", key: "left_stick_sensitivity", label: "Left stick sensitivity", hint: "Below 100% also lowers the top movement speed.", default_val: "1.0", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "left_stick_curve", label: "Left stick response", hint: "Quadratic gives finer control near the center of the stick.", default_val: "default", kind: Choice(&["default", "quadratic"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "right_stick_sensitivity", label: "Right stick sensitivity", hint: "Below 100% also lowers the top turn speed.", default_val: "1.0", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Controls, group: "Controller", key: "right_stick_curve", label: "Right stick response", hint: "Quadratic gives finer control near the center of the stick.", default_val: "default", kind: Choice(&["default", "quadratic"]), restart_only: false, tag: None, impact: NONE },

    // ============================= GAME =============================
    // General
    SettingSpec { section: Game, group: "General", key: "gameLanguage", label: "Game language", hint: "Audio and subtitle language.", default_val: "auto", kind: Choice(&["auto", "en-US", "fr-FR", "de-DE", "it-IT", "es-ES", "es-MX", "pt-BR", "pt-PT", "ru-RU", "pl-PL", "ko-KR", "zh-CN", "zh-TW"]), restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Game, group: "General", key: "skipIntro", label: "Skip intro videos", hint: "Jump straight to the menu on launch.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },

    // Camera
    SettingSpec { section: Game, group: "Camera", key: "first_person", label: "First-person view", hint: "Plays on foot and in vehicles from first person. F7 switches views in game.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Game, group: "Camera", key: "first_person_fov", label: "First-person field of view", hint: "Wider or narrower camera view in first person.", default_val: "78", kind: Text, restart_only: false, tag: None, impact: NONE },

    // Fixes
    SettingSpec { section: Game, group: "Fixes", key: "weatherFix", label: "Dynamic weather fix", hint: "Turn on if the weather stops changing.", default_val: "off", kind: Toggle, restart_only: false, tag: Some("Beta"), impact: NONE },
    SettingSpec { section: Game, group: "Fixes", key: "rainFix", label: "Rain fix", hint: "Restores missing rain in free roam. Mission weather is not changed. F10 can change it live.", default_val: "on", kind: Toggle, restart_only: false, tag: Some("Beta"), impact: NONE },
    SettingSpec { section: Game, group: "Fixes", key: "rain_fix", label: "Rain fix override (F10)", hint: "Overrides Rain fix live in game (Auto follows launcher).", default_val: "default", kind: Choice(&["default", "off", "on"]), restart_only: false, tag: None, impact: NONE },

    // Owned content
    SettingSpec { section: Game, group: "Owned content", key: "ultimateEdition", label: "Ultimate Edition", hint: "Turn on if you own it in your dump.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Game, group: "Owned content", key: "viceCityPack", label: "Vice City Pack", hint: "Turn on if you own it in your dump.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },

    // ============================= LAUNCHER =============================
    // Appearance
    SettingSpec { section: Launcher, group: "Appearance", key: "language", label: "Language", hint: "Launcher interface language.", default_val: "en", kind: Choice(&["en", "de", "es", "fr", "pt-BR", "ru", "ja", "zh-CN"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Appearance", key: "uiScale", label: "Interface size", hint: "Make text and buttons bigger or smaller.", default_val: "100%", kind: Choice(&["90%", "100%", "110%", "125%"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Appearance", key: "theme", label: "Theme", hint: "Switch launcher accent palette.", default_val: "dark", kind: Choice(&["dark", "light", "amber"]), restart_only: false, tag: None, impact: NONE },

    // Presence (RPC)
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcDiscord", label: "Discord Rich Presence", hint: "Supports Discord, Vesktop, Equibop, Canary, PTB, arRPC.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcDiscordAppId", label: "Discord App ID", hint: "Optional portal snowflake (or VICTORY_DISCORD_APP_ID).", default_val: "", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcLocalApi", label: "Local Apps Status API", hint: "status.json + 127.0.0.1:17421 for OBS / Stream Deck / bars.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcShowGpu", label: "Show GPU in Status", hint: "Displays GPU model in presence hover text.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcShowButtons", label: "Show GitHub Button", hint: "Adds repo link button to Discord presence.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },

    // Behavior
    SettingSpec { section: Launcher, group: "Behavior", key: "autoMinimize", label: "While playing", hint: "Minimizes launcher on start. Comes back when you quit the game.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Behavior", key: "autoRuntimes", label: "Install runtimes automatically", hint: "Lets victory.exe fetch DLSS, FSR, and Agility components automatically.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Behavior", key: "rememberWindowState", label: "Remember window size", hint: "Restores window size and maximized state next launch.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Behavior", key: "version", label: "Version", hint: "Check for updates, or install an earlier version.", default_val: "", kind: Subview(SettingsSubview::Version), restart_only: false, tag: None, impact: NONE },

    // Folders
    SettingSpec { section: Launcher, group: "Folders", key: "gameDir", label: "Game", hint: "The folder with game_scarlett_master.exe.", default_val: "", kind: Path, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Folders", key: "victoryExe", label: "VIctory core", hint: "Custom path to victory.exe.", default_val: "", kind: Path, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Folders", key: "dataDir", label: "Saves and settings", hint: "Default: %LOCALAPPDATA%\\victory\\data.", default_val: "", kind: Path, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Folders", key: "cacheDir", label: "Shader cache", hint: "Compiled shaders. Keep it on a fast SSD.", default_val: "", kind: Path, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Launcher, group: "Folders", key: "bindings", label: "Key bindings file", hint: "Optional. Leave empty to use the bindings set in Controls.", default_val: "", kind: Path, restart_only: false, tag: None, impact: NONE },

    // ============================= ADVANCED =============================
    // Rendering
    SettingSpec { section: Advanced, group: "Rendering", key: "dlssPreset", label: "DLSS model preset", hint: "Selects the DLSS AI model. Leave on Auto if unsure.", default_val: "default", kind: Choice(&["default", "M", "L", "K", "J", "E", "D", "C", "B", "A"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "dlssInt8", label: "DLSS INT8 acceleration", hint: "Speeds up DLSS on RTX 20/30 and provides DLSS Frame Gen without the unlocker.", default_val: "off", kind: Choice(&["off", "auto-precision", "auto-performance", "m-int8", "m-perf", "l-int8", "l-perf"]), restart_only: false, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Advanced, group: "Rendering", key: "frame_warp_reach", label: "Frame Warp reach", hint: "Max camera shift per frame. Above 1.9° the screen edges can blur.", default_val: "auto", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "scaling_mode", label: "Render scale", hint: "Render resolution mode when upscaling is TAAU / off.", default_val: "aspect", kind: Choice(&["aspect", "stretch", "integer"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "taa", label: "Temporal anti-aliasing", hint: "Smooths jagged edges by blending several frames.", default_val: "default", kind: Choice(&["default", "0", "1", "2"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "motion_blur_scale", label: "Motion blur strength", hint: "Strength multiplier.", default_val: "1.0", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Rendering", key: "motion_blur_limit", label: "Motion blur limit", hint: "Max blur pixels.", default_val: "16", kind: Text, restart_only: false, tag: None, impact: NONE },

    // Performance
    SettingSpec { section: Advanced, group: "Performance", key: "asyncCompute", label: "Async compute", hint: "Runs GPU work in parallel for higher FPS. Turn off if your driver crashes.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: imp(2, 0, 0, 0) },
    SettingSpec { section: Advanced, group: "Performance", key: "subrenderWorkers", label: "Rendering threads", hint: "How many CPU threads prepare frames for the GPU. Leave on Auto unless testing.", default_val: "0", kind: Choice(&["0", "5", "6", "7", "8"]), restart_only: false, tag: None, impact: imp(0, 0, 3, 0) },
    SettingSpec { section: Advanced, group: "Performance", key: "prepareMode", label: "Shader preparation", hint: "Full prevents the most stutter. Balanced is quicker. Fast starts sooner.", default_val: "balanced", kind: Choice(&["full", "balanced", "fast"]), restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Performance", key: "lazyPipelines", label: "Compile shaders on demand", hint: "Starts faster, but each new area stutters the first time you see it.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Performance", key: "gpuCrashDiagnostics", label: "GPU crash diagnostics", hint: "Records extra detail for crash reports. Slightly lowers the frame rate.", default_val: "off", kind: Toggle, restart_only: false, tag: None, impact: NONE },

    // Memory
    SettingSpec { section: Advanced, group: "Memory", key: "cardBudget", label: "VRAM limit", hint: "VRAM budget cap in MB (min 512, e.g. 8192 for 8 GB). Leave blank for Default.", default_val: "", kind: Text, restart_only: false, tag: None, impact: imp(0, 3, 0, 0) },
    SettingSpec { section: Advanced, group: "Memory", key: "streamBudget", label: "Texture streaming budget", hint: "Caps texture streaming memory in MB (min 512, e.g. 4096 for 4 GB). Leave blank for best quality.", default_val: "", kind: Text, restart_only: false, tag: None, impact: imp(0, 3, 0, 0) },
    SettingSpec { section: Advanced, group: "Memory", key: "keptMipsMb", label: "Texture cache", hint: "Extra VRAM reserved for textures in MiB. Leave blank for Auto.", default_val: "", kind: Text, restart_only: false, tag: None, impact: imp(0, 2, 0, 0) },
    SettingSpec { section: Advanced, group: "Memory", key: "mipBias", label: "Texture LOD bias", hint: "Negative values (-0.5 to -1.0) sharpen distant textures. Too low causes shimmer.", default_val: "", kind: Text, restart_only: false, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Memory", key: "dstorageCacheGb", label: "DirectStorage cache size", hint: "Disk space (GB) for decompressed game data, speeding up loading.", default_val: "16", kind: Text, restart_only: false, tag: None, impact: NONE },

    // Presentation
    SettingSpec { section: Advanced, group: "Presentation", key: "allowTearing", label: "Allow tearing", hint: "With VSync off, shows frames immediately for lowest latency. Needed for G-SYNC / FreeSync.", default_val: "on", kind: Toggle, restart_only: false, tag: None, impact: imp(0, 0, 0, 2) },
    SettingSpec { section: Advanced, group: "Presentation", key: "sync_interval", label: "Sync interval", hint: "With VSync on, 2 shows a new frame every second refresh.", default_val: "0", kind: Choice(&["0", "1", "2"]), restart_only: false, tag: None, impact: NONE },

    // Overrides
    SettingSpec { section: Advanced, group: "Overrides", key: "experimental", label: "Engine overrides", hint: "Console engine settings never tested on PC. They can cause rendering errors.", default_val: "", kind: Subview(SettingsSubview::Experimental), restart_only: false, tag: Some("48 keys"), impact: NONE },
    SettingSpec { section: Advanced, group: "Overrides", key: "mfgUnlocker", label: "Frame generation unlocker DLL", hint: "Leave blank to use the built-in file.", default_val: "", kind: Path, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Overrides", key: "shaderReplace", label: "Shader replacements folder", hint: "Leave blank to use bundled shader-replace/.", default_val: "", kind: Path, restart_only: true, tag: None, impact: NONE },
    SettingSpec { section: Advanced, group: "Overrides", key: "driverProfile", label: "NVIDIA driver profile", hint: "Applies recommended 2048 MB shader heap to the NVIDIA driver (asks for admin approval).", default_val: "", kind: Action, restart_only: false, tag: None, impact: NONE },
];

/// Exact 5 groups + 48 console engine override keys from Vodka's `graphics-presets.ts` `proDetail`.
pub struct EngineOverrideSpec {
    pub group: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    pub choices: &'static [&'static str],
}

const Q_ALL: &[&str] = &["default", "low", "medium", "high", "ultra"];
const SW: &[&str] = &["default", "off", "on"];
const NUM_03: &[&str] = &["default", "0", "1", "2", "3"];

pub const ENGINE_OVERRIDES: &[EngineOverrideSpec] = &[
    // Shadows and ray tracing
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

    // Lighting and fog
    EngineOverrideSpec { group: "Lighting and fog", key: "global_illumination_quality", label: "Global illumination", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "lighting_quality", label: "Lighting quality", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "subsurface_scatter_quality", label: "Subsurface scattering", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "volumetrics_quality", label: "Fog and light shafts", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "volumetrics_lighting_quality", label: "Volumetric lighting", choices: Q_ALL },
    EngineOverrideSpec { group: "Lighting and fog", key: "volumetrics_raymarch_resolution_unclamped", label: "Unclamped raymarch res", choices: SW },
    EngineOverrideSpec { group: "Lighting and fog", key: "timecycle_quality", label: "Timecycle quality", choices: Q_ALL },

    // Water and reflections
    EngineOverrideSpec { group: "Water and reflections", key: "water_quality", label: "Water", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "water_lighting_quality", label: "Water lighting", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "water_simulation_quality", label: "Water simulation", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "water_surface_wave_sim_quality", label: "Water wave simulation", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "reflection_quality", label: "Reflections", choices: Q_ALL },
    EngineOverrideSpec { group: "Water and reflections", key: "mirror_quality", label: "Mirrors", choices: Q_ALL },

    // Textures and distance
    EngineOverrideSpec { group: "Textures and distance", key: "texture_quality", label: "Engine texture quality", choices: Q_ALL },
    EngineOverrideSpec { group: "Textures and distance", key: "texture_streaming_quality", label: "Texture streaming quality", choices: Q_ALL },
    EngineOverrideSpec { group: "Textures and distance", key: "decoration_resolution_shift", label: "Decoration texture res", choices: NUM_03 },
    EngineOverrideSpec { group: "Textures and distance", key: "lod_scale", label: "Object distance", choices: &["default", "0.5", "0.75", "1.0", "1.25"] },
    EngineOverrideSpec { group: "Textures and distance", key: "tex_lod_scale_global", label: "Texture distance", choices: &["default", "0.5", "0.75", "1.0", "1.25"] },
    EngineOverrideSpec { group: "Textures and distance", key: "grass_lod", label: "Grass distance", choices: Q_ALL },

    // World, vehicles and people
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
    EngineOverrideSpec { group: "World, vehicles and people", key: "vehicle_hd_count", label: "HD vehicle count", choices: NUM_03 },
    EngineOverrideSpec { group: "World, vehicles and people", key: "weapon_max_texture_quality", label: "Weapon max textures", choices: Q_ALL },
    EngineOverrideSpec { group: "World, vehicles and people", key: "map_msaa", label: "Map MSAA", choices: SW },
    EngineOverrideSpec { group: "World, vehicles and people", key: "vrs_enabled", label: "Variable rate shading", choices: SW },
];

/// Exact 6 keybind groups from Vodka's `controls.ts` `keybindGroups`.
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
            KeybindActionSpec { key: "Focus", label: "Focus / Special ability", pad: "LS+RS", default_bind: "CapsLock" },
        ],
    },
    KeybindGroupSpec {
        title: "Vehicles and aircraft",
        collapsible: false,
        actions: &[
            KeybindActionSpec { key: "Horn", label: "Horn", pad: "LS", default_bind: "E" },
            KeybindActionSpec { key: "Handbrake", label: "Handbrake", pad: "Car A", default_bind: "Space" },
            KeybindActionSpec { key: "AircraftYawLeft", label: "Aircraft yaw left", pad: "Air X", default_bind: "Q" },
            KeybindActionSpec { key: "AircraftYawRight", label: "Aircraft yaw right", pad: "Air B", default_bind: "E" },
            KeybindActionSpec { key: "AircraftRollLeft", label: "Aircraft Roll Left", pad: "LS Left", default_bind: "" },
            KeybindActionSpec { key: "AircraftRollRight", label: "Aircraft Roll Right", pad: "LS Right", default_bind: "" },
            KeybindActionSpec { key: "AircraftFire", label: "Aircraft Fire Override", pad: "Air RB", default_bind: "" },
            KeybindActionSpec { key: "AircraftPitchForward", label: "Aircraft pitch forward", pad: "LS Up", default_bind: "" },
            KeybindActionSpec { key: "AircraftPitchBack", label: "Aircraft pitch back", pad: "LS Down", default_bind: "" },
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
            KeybindActionSpec { key: "Sprint", label: "Auto-sprint (optional)", pad: "Sprint", default_bind: "" },
        ],
    },
    KeybindGroupSpec {
        title: "Combat and actions",
        collapsible: false,
        actions: &[
            KeybindActionSpec { key: "RT", label: "Fire / Attack", pad: "RT", default_bind: "Mouse1" },
            KeybindActionSpec { key: "LT", label: "Aim / Brake", pad: "LT", default_bind: "Mouse2" },
            KeybindActionSpec { key: "A", label: "Run / Sprint / Confirm", pad: "A", default_bind: "Shift" },
            KeybindActionSpec { key: "B", label: "Reload / Cancel / Melee", pad: "B", default_bind: "R" },
            KeybindActionSpec { key: "X", label: "Jump / Climb / Boat jump", pad: "X", default_bind: "Space" },
            KeybindActionSpec { key: "Y", label: "Enter / Exit vehicle", pad: "Y", default_bind: "F" },
            KeybindActionSpec { key: "LB", label: "Weapon wheel", pad: "LB", default_bind: "Tab" },
            KeybindActionSpec { key: "RB", label: "Take cover / Fire from vehicle", pad: "RB", default_bind: "Q" },
            KeybindActionSpec { key: "LS", label: "Crouch / Gear", pad: "LS", default_bind: "Ctrl" },
            KeybindActionSpec { key: "RS", label: "Look behind", pad: "RS", default_bind: "C" },
        ],
    },
    KeybindGroupSpec {
        title: "Phone and menus",
        collapsible: false,
        actions: &[
            KeybindActionSpec { key: "Menu", label: "Pause menu", pad: "Menu", default_bind: "Esc" },
            KeybindActionSpec { key: "View", label: "Map / View", pad: "View", default_bind: "M" },
            KeybindActionSpec { key: "DpadUp", label: "D-Pad Up / Phone", pad: "D-Up", default_bind: "Up" },
            KeybindActionSpec { key: "DpadDown", label: "D-Pad Down", pad: "D-Down", default_bind: "Down" },
            KeybindActionSpec { key: "DpadLeft", label: "D-Pad Left", pad: "D-Left", default_bind: "Left" },
            KeybindActionSpec { key: "DpadRight", label: "Interact / D-Pad Right", pad: "D-Right", default_bind: "E" },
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

    #[test]
    fn covers_all_six_vodka_sections_and_subviews() {
        for sec in SettingsSection::ALL {
            assert!(
                VODKA_SETTINGS.iter().any(|s| s.section == sec),
                "missing settings for {:?}",
                sec
            );
        }
        let mut keys = std::collections::HashSet::new();
        for s in VODKA_SETTINGS {
            assert!(keys.insert(s.key), "duplicate setting key: {}", s.key);
        }
        for must_have in [
            "console",
            "upscaler",
            "frame_generation",
            "neural_rendering",
            "reflex",
            "resolution",
            "hdr",
            "keybinds",
            "dsTriggers",
            "skipIntro",
            "rainFix",
            "rain_fix",
            "dlssInt8",
            "streamBudget",
            "cardBudget",
            "allowTearing",
            "experimental",
            "driverProfile",
            "version",
        ] {
            assert!(keys.contains(must_have), "missing key: {must_have}");
        }
        assert!(ENGINE_OVERRIDES.len() >= 48);
        assert_eq!(KEYBIND_GROUPS.len(), 6);
    }
}

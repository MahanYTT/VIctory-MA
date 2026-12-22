//! Complete Vodka-parity settings catalog (all 6 sections + 3 subviews).
//!
//! Every key from `skuza-oss/vodka/launcher/src/pages/settings/sections.ts`
//! is registered here so contract tests guarantee 100% parity while the UI
//! presents a calm, simple layout.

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    Toggle,
    Choice(&'static [&'static str]),
    Text,
    Path,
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
}

use SettingKind::{Choice, Path, Text, Toggle};
use SettingsSection::{Advanced, Controls, Display, Game, Graphics, Launcher};

pub const VODKA_SETTINGS: &[SettingSpec] = &[
    // --- Graphics (Picture) ---
    SettingSpec { section: Graphics, group: "Preset", key: "preset", label: "Quality Preset", hint: "Sets size, detail, and smoothness together.", default_val: "good", kind: Choice(&["fast", "good", "pretty", "max"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Preset", key: "console", label: "Console Profile", hint: "Series S uses less video memory.", default_val: "series-s", kind: Choice(&["series-s", "series-x", "ps5-pro"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler", label: "Upscaler", hint: "Draws smaller, sharpens cleanly.", default_val: "dlss", kind: Choice(&["dlss", "fsr", "xess", "nis", "off"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_mode", label: "Upscaler Mode", hint: "Lower mode is softer and lighter on VRAM.", default_val: "balanced", kind: Choice(&["ultra performance", "performance", "balanced", "quality", "ultra quality", "native"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_sharpener", label: "Sharpener Type", hint: "Optional sharpening pass.", default_val: "auto", kind: Choice(&["auto", "rcas", "cas", "nis", "off"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Image quality", key: "upscaler_sharpening", label: "Sharpening Strength", hint: "0 to 100.", default_val: "35", kind: Text, restart_only: false },
    SettingSpec { section: Graphics, group: "Image quality", key: "ray_reconstruction", label: "Ray Reconstruction", hint: "RTX denoising for ray-traced lighting.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Graphics, group: "Frame generation", key: "frame_generation", label: "Frame Generation", hint: "Adds smooth frames between real frames.", default_val: "2x", kind: Choice(&["off", "2x", "3x", "4x", "6x"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Frame generation", key: "frame_generator", label: "Frame Generator", hint: "DLSS-G (RTX) or FSR-FG.", default_val: "auto", kind: Choice(&["auto", "dlssg", "fsrfg", "xessfg"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Frame generation", key: "useMfgUnlocker", label: "MFG Unlocker", hint: "Enables 3x–6x on supported cards.", default_val: "off", kind: Toggle, restart_only: true },
    SettingSpec { section: Graphics, group: "Input delay", key: "reflex", label: "Low Latency (Reflex)", hint: "Reduces button-to-screen lag.", default_val: "on", kind: Choice(&["off", "on", "boost"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Input delay", key: "frame_warp", label: "Frame Warp", hint: "Latest-input camera reprojection.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Graphics, group: "Detail", key: "texture_detail", label: "Texture Detail", hint: "Lower drops VRAM usage on 8 GB GPUs.", default_val: "1", kind: Choice(&["0", "1", "2"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Detail", key: "texture_sharpness", label: "Texture Sharpness", hint: "Surface crispness.", default_val: "medium", kind: Choice(&["low", "medium", "high"]), restart_only: true },
    SettingSpec { section: Graphics, group: "Detail", key: "anisotropic_filtering", label: "Anisotropic Filtering", hint: "Angled ground sharpness.", default_val: "8x", kind: Choice(&["off", "2x", "4x", "8x", "16x"]), restart_only: true },
    SettingSpec { section: Graphics, group: "Detail", key: "full_reflections", label: "Full Reflections", hint: "Heavier reflection detail.", default_val: "off", kind: Toggle, restart_only: true },
    SettingSpec { section: Graphics, group: "Detail", key: "draw_scale", label: "Draw Distance", hint: "Percentage of world distance.", default_val: "75%", kind: Choice(&["50%", "70%", "80%", "100%"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Detail", key: "crowd_density", label: "Crowd Density", hint: "People on sidewalks.", default_val: "65%", kind: Choice(&["40%", "50%", "75%", "100%"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Detail", key: "traffic_density", label: "Traffic Density", hint: "Cars on roads.", default_val: "65%", kind: Choice(&["40%", "50%", "75%", "100%"]), restart_only: false },
    SettingSpec { section: Graphics, group: "Effects", key: "motion_blur", label: "Motion Blur", hint: "Blur during fast camera turns.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Graphics, group: "Effects", key: "depth_of_field", label: "Depth of Field", hint: "Soft focus blur.", default_val: "on", kind: Toggle, restart_only: true },
    SettingSpec { section: Graphics, group: "Effects", key: "color_filter", label: "Color Filter", hint: "Scene tinting.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Graphics, group: "Effects", key: "vignette", label: "Vignette", hint: "Darkened outer corners.", default_val: "on", kind: Toggle, restart_only: true },
    SettingSpec { section: Graphics, group: "Effects", key: "aim_vignette", label: "Aim Vignette", hint: "Dark edge when aiming.", default_val: "on", kind: Toggle, restart_only: true },
    SettingSpec { section: Graphics, group: "Effects", key: "dark_edges", label: "Dark Screen Edges", hint: "Screen border shading.", default_val: "on", kind: Toggle, restart_only: true },
    SettingSpec { section: Graphics, group: "Effects", key: "heat_haze", label: "Heat Haze", hint: "Shimmering hot air effect.", default_val: "on", kind: Toggle, restart_only: true },

    // --- Display (Screen) ---
    SettingSpec { section: Display, group: "Screen", key: "display_mode", label: "Window Mode", hint: "Borderless, fullscreen, or window.", default_val: "borderless", kind: Choice(&["windowed", "borderless", "fullscreen"]), restart_only: false },
    SettingSpec { section: Display, group: "Screen", key: "aspectRatio", label: "Aspect Ratio", hint: "16:9 standard or 21:9/32:9 wide.", default_val: "16:9", kind: Choice(&["16:9", "16:10", "21:9", "32:9"]), restart_only: false },
    SettingSpec { section: Display, group: "Screen", key: "resolution", label: "Picture Size", hint: "Output frame resolution.", default_val: "1920x1080", kind: Choice(&["1280x720", "1920x1080", "2560x1440", "3840x2160"]), restart_only: true },
    SettingSpec { section: Display, group: "Screen", key: "ultrawide", label: "Ultrawide Support", hint: "Applies uw-options.ini.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Display, group: "Screen", key: "noLetterbox", label: "Remove Black Bars", hint: "Fills cutscenes edge to edge.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Display, group: "Screen", key: "vsync", label: "VSync", hint: "Stops screen tearing.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Display, group: "Screen", key: "frame_rate", label: "FPS Cap", hint: "Limit frame rate or leave open.", default_val: "uncapped", kind: Choice(&["30", "45", "60", "90", "120", "uncapped"]), restart_only: false },
    SettingSpec { section: Display, group: "Screen", key: "frame_pacing", label: "Frame Pacing", hint: "Smoother wait timing.", default_val: "auto", kind: Choice(&["auto", "tight", "off"]), restart_only: false },
    SettingSpec { section: Display, group: "HDR", key: "gamma", label: "Gamma", hint: "Overall brightness curve.", default_val: "2.2", kind: Text, restart_only: false },
    SettingSpec { section: Display, group: "HDR", key: "hdr", label: "HDR10", hint: "Needs an HDR monitor.", default_val: "off", kind: Toggle, restart_only: true },
    SettingSpec { section: Display, group: "HDR", key: "hdr_peak_brightness", label: "HDR Peak Nits", hint: "Monitor peak brightness.", default_val: "1000", kind: Text, restart_only: false },
    SettingSpec { section: Display, group: "HDR", key: "hdr_paper_white", label: "HDR Paper White", hint: "Normal white brightness.", default_val: "200", kind: Text, restart_only: false },
    SettingSpec { section: Display, group: "HDR", key: "hdr_black_level", label: "HDR Black Level", hint: "Shadow floor.", default_val: "0", kind: Text, restart_only: false },
    SettingSpec { section: Display, group: "HDR", key: "hdr_brightness", label: "HDR Brightness", hint: "Mid-tone boost.", default_val: "1.0", kind: Text, restart_only: false },
    SettingSpec { section: Display, group: "Overlays", key: "perfOverlay", label: "In-Game FPS Overlay", hint: "Press F9 in game to cycle.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Display, group: "Overlays", key: "panel_scale", label: "Overlay Scale", hint: "Size of F9 / F10 panel.", default_val: "1.0", kind: Text, restart_only: false },
    SettingSpec { section: Display, group: "Overlays", key: "panel_key", label: "Menu Hotkey", hint: "Default F10.", default_val: "F10", kind: Text, restart_only: false },
    SettingSpec { section: Display, group: "Overlays", key: "perf_alerts", label: "Performance Alerts", hint: "Warns on VRAM pressure.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Display, group: "Overlays", key: "hidePipelineBanner", label: "Hide Shader Banner", hint: "Hides warm-up banner.", default_val: "off", kind: Toggle, restart_only: false },

    // --- Controls (Buttons) ---
    SettingSpec { section: Controls, group: "Mouse", key: "nativeAim", label: "Raw 1:1 Mouse Aim", hint: "Direct mouse input.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Mouse", key: "aimSensitivity", label: "Aim Sensitivity", hint: "Adjust live with [ and ].", default_val: "1.0", kind: Text, restart_only: false },
    SettingSpec { section: Controls, group: "Mouse", key: "sensitivity", label: "Look Sensitivity", hint: "Normal camera turn speed.", default_val: "1.0", kind: Text, restart_only: false },
    SettingSpec { section: Controls, group: "Mouse", key: "invertY", label: "Invert Y Axis", hint: "Flip up/down look.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Mouse", key: "menuMouse", label: "Map & Menu Mouse", hint: "Click directly on the world map.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Mouse", key: "wheelWeaponSwitch", label: "Scroll Wheel Weapons", hint: "Cycle weapons with mouse wheel.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Keyboard", key: "prompts", label: "Button Prompts", hint: "Icons shown on screen.", default_val: "auto", kind: Choice(&["auto", "keys", "xbox", "playstation"]), restart_only: true },
    SettingSpec { section: Controls, group: "Keyboard", key: "nativeActions", label: "Direct PC Actions", hint: "G throw, H lights, X shoulder.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Keyboard", key: "aircraftBumperYaw", label: "Aircraft Bumper Yaw", hint: "Rudder keys for planes.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Keyboard", key: "aircraftTenkeyless", label: "No-Numpad Aircraft", hint: "Friendly for compact keyboards.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Keyboard", key: "autoPadLayout", label: "Match Controller Layout", hint: "Auto-swaps Xbox / PS labels.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Keyboard", key: "keyboardDriving", label: "Keyboard Driving", hint: "WASD car handling tuning.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Keyboard", key: "vehicleAutoCenter", label: "Camera Auto-Center", hint: "Recenter behind car.", default_val: "auto", kind: Choice(&["auto", "off", "on"]), restart_only: false },
    SettingSpec { section: Controls, group: "Keyboard", key: "sprintMode", label: "Sprint Style", hint: "Tap, hold, or stick click.", default_val: "tap", kind: Choice(&["tap", "holda", "click", "hold"]), restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "dsInput", label: "DualSense Input", hint: "Native PS5 controller support.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "dsTriggers", label: "Adaptive Triggers", hint: "Resistance on R2 / L2.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "dsTriggerStrength", label: "Trigger Strength", hint: "0 to 100.", default_val: "80", kind: Text, restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "dsHaptics", label: "USB Haptics", hint: "Needs DualSense over USB.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "dsLightbar", label: "Lightbar Color", hint: "Hex glow color.", default_val: "#9bf06a", kind: Text, restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "left_stick_sensitivity", label: "Left Stick Sens", hint: "Movement stick scale.", default_val: "1.0", kind: Text, restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "left_stick_curve", label: "Left Stick Curve", hint: "Response curve.", default_val: "linear", kind: Choice(&["linear", "soft", "sharp"]), restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "right_stick_sensitivity", label: "Right Stick Sens", hint: "Camera stick scale.", default_val: "1.0", kind: Text, restart_only: false },
    SettingSpec { section: Controls, group: "Controller", key: "right_stick_curve", label: "Right Stick Curve", hint: "Camera response curve.", default_val: "linear", kind: Choice(&["linear", "soft", "sharp"]), restart_only: false },

    // --- Game ---
    SettingSpec { section: Game, group: "General", key: "gameLanguage", label: "Game Language", hint: "Audio/subtitle locale.", default_val: "auto", kind: Text, restart_only: true },
    SettingSpec { section: Game, group: "General", key: "skipIntro", label: "Skip Intro Movies", hint: "Jump straight to menu.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Game, group: "Camera", key: "first_person", label: "First-Person Mode", hint: "Toggle live with F7.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Game, group: "Camera", key: "first_person_fov", label: "First-Person FOV", hint: "Field of view degrees.", default_val: "78", kind: Text, restart_only: false },
    SettingSpec { section: Game, group: "Fixes", key: "weatherFix", label: "Weather Fix", hint: "Dynamic weather patch.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Game, group: "Fixes", key: "rainFix", label: "Rain Fix", hint: "Cleaner rain visuals.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Game, group: "Owned content", key: "ultimateEdition", label: "Ultimate Edition", hint: "Only if owned in your dump.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Game, group: "Owned content", key: "viceCityPack", label: "Bonus Pack", hint: "Only if owned in your dump.", default_val: "off", kind: Toggle, restart_only: false },

    // --- Launcher (App) ---
    SettingSpec { section: Launcher, group: "Appearance", key: "language", label: "Launcher Language", hint: "UI display language.", default_val: "en", kind: Choice(&["en", "de", "es", "fr", "pt-BR", "ru", "ja", "zh-CN"]), restart_only: false },
    SettingSpec { section: Launcher, group: "Appearance", key: "uiScale", label: "Text & Button Size", hint: "Make everything bigger or smaller.", default_val: "100%", kind: Choice(&["90%", "100%", "110%", "125%"]), restart_only: false },
    SettingSpec { section: Launcher, group: "Appearance", key: "theme", label: "Color Theme", hint: "Switch accent look.", default_val: "dark", kind: Choice(&["dark", "light", "amber"]), restart_only: false },
    SettingSpec { section: Launcher, group: "Behavior", key: "autoMinimize", label: "Hide While Playing", hint: "Minimizes launcher on start.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Launcher, group: "Behavior", key: "autoRuntimes", label: "Fetch Helpers Auto", hint: "Lets victory.exe grab SDKs.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Launcher, group: "Behavior", key: "rememberWindowState", label: "Remember Window Size", hint: "Restores size next launch.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Launcher, group: "Behavior", key: "desktopShortcut", label: "Desktop Shortcut", hint: "Creates or removes launcher icon.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcDiscord", label: "Discord Rich Presence", hint: "Supports Discord, Vesktop, Equibop, Canary, PTB, arRPC.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcDiscordAppId", label: "Discord App ID", hint: "Optional portal snowflake (or VICTORY_DISCORD_APP_ID).", default_val: "", kind: Text, restart_only: false },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcLocalApi", label: "Local Apps Status API", hint: "status.json + 127.0.0.1:17421 for OBS / Stream Deck / bars.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcShowGpu", label: "Show GPU in Status", hint: "Displays GPU model in presence hover text.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Launcher, group: "Presence (RPC)", key: "rpcShowButtons", label: "Show GitHub Button", hint: "Adds repo link button to Discord presence.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Launcher, group: "Folders", key: "gameDir", label: "Game Folder", hint: "Folder containing game_scarlett_master.exe.", default_val: "", kind: Path, restart_only: false },
    SettingSpec { section: Launcher, group: "Folders", key: "victoryExe", label: "Engine Exe", hint: "Custom path to victory.exe.", default_val: "", kind: Path, restart_only: false },
    SettingSpec { section: Launcher, group: "Folders", key: "dataDir", label: "Save Data Folder", hint: "Default: %LOCALAPPDATA%\\victory\\data.", default_val: "", kind: Path, restart_only: false },
    SettingSpec { section: Launcher, group: "Folders", key: "cacheDir", label: "Shader Cache Folder", hint: "Default: %LOCALAPPDATA%\\victory\\cache.", default_val: "", kind: Path, restart_only: false },
    SettingSpec { section: Launcher, group: "Folders", key: "bindings", label: "Bindings File", hint: "Custom bindings.ini path.", default_val: "", kind: Path, restart_only: false },

    // --- Advanced (Deep) ---
    SettingSpec { section: Advanced, group: "Rendering", key: "dlssPreset", label: "DLSS Preset", hint: "Model letter override.", default_val: "auto", kind: Choice(&["auto", "E", "F", "J", "K"]), restart_only: false },
    SettingSpec { section: Advanced, group: "Rendering", key: "dlssInt8", label: "DLSS INT8 (RTX 20/30)", hint: "Saves VRAM on older RTX cards.", default_val: "auto", kind: Choice(&["auto", "on", "off"]), restart_only: false },
    SettingSpec { section: Advanced, group: "Rendering", key: "frame_warp_reach", label: "Frame Warp Reach", hint: "Max reprojection ms.", default_val: "auto", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Rendering", key: "scaling_mode", label: "Scaling Mode", hint: "Aspect scaling.", default_val: "aspect", kind: Choice(&["aspect", "stretch", "integer"]), restart_only: false },
    SettingSpec { section: Advanced, group: "Rendering", key: "taa", label: "TAA", hint: "Temporal anti-aliasing.", default_val: "auto", kind: Choice(&["auto", "on", "off"]), restart_only: false },
    SettingSpec { section: Advanced, group: "Rendering", key: "motion_blur_scale", label: "Blur Scale", hint: "Strength multiplier.", default_val: "1.0", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Rendering", key: "motion_blur_limit", label: "Blur Limit", hint: "Max blur pixels.", default_val: "16", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Performance", key: "asyncCompute", label: "Async Compute", hint: "Overlap compute work on GPU.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Advanced, group: "Performance", key: "subrenderWorkers", label: "Render Workers", hint: "Parallel CPU recording threads.", default_val: "auto", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Performance", key: "prepareMode", label: "Shader Prep Mode", hint: "Pre-warm behavior.", default_val: "balanced", kind: Choice(&["fast", "balanced", "full"]), restart_only: false },
    SettingSpec { section: Advanced, group: "Performance", key: "lazyPipelines", label: "Lazy Pipelines", hint: "Compile pipelines on first draw.", default_val: "auto", kind: Toggle, restart_only: false },
    SettingSpec { section: Advanced, group: "Performance", key: "gpuCrashDiagnostics", label: "Crash Diagnostics", hint: "Extra GPU hang logs.", default_val: "off", kind: Toggle, restart_only: false },
    SettingSpec { section: Advanced, group: "Memory", key: "cardBudget", label: "Card Budget (MB)", hint: "Manual VRAM limit override.", default_val: "auto", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Memory", key: "streamBudget", label: "Stream Budget (MB)", hint: "Texture streaming pool cap.", default_val: "auto", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Memory", key: "keptMipsMb", label: "Kept Mips (MB)", hint: "Resident texture cache.", default_val: "auto", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Memory", key: "mipBias", label: "Mip Bias", hint: "Negative = sharper, positive = lighter.", default_val: "0.0", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Memory", key: "dstorageCacheGb", label: "DirectStorage Cap (GB)", hint: "Decoded asset disk cache cap.", default_val: "auto", kind: Text, restart_only: false },
    SettingSpec { section: Advanced, group: "Presentation", key: "allowTearing", label: "Allow Tearing", hint: "Unlocks VRR / tearing present.", default_val: "on", kind: Toggle, restart_only: false },
    SettingSpec { section: Advanced, group: "Presentation", key: "sync_interval", label: "Sync Interval", hint: "0 = immediate, 1 = vsync.", default_val: "0", kind: Choice(&["0", "1", "2"]), restart_only: false },
    SettingSpec { section: Advanced, group: "Overrides", key: "mfgUnlocker", label: "Custom MFG DLL", hint: "External unlocker DLL path.", default_val: "", kind: Path, restart_only: true },
    SettingSpec { section: Advanced, group: "Overrides", key: "shaderReplace", label: "Shader Replacements", hint: "Custom HLSL/DXIL override folder.", default_val: "", kind: Path, restart_only: true },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_all_six_vodka_sections() {
        for sec in SettingsSection::ALL {
            assert!(
                VODKA_SETTINGS.iter().any(|s| s.section == sec),
                "missing settings for {:?}",
                sec
            );
        }
        // Assert core Vodka keys are present with unique names.
        let mut keys = std::collections::HashSet::new();
        for s in VODKA_SETTINGS {
            assert!(keys.insert(s.key), "duplicate setting key: {}", s.key);
        }
        for must_have in [
            "console",
            "upscaler",
            "frame_generation",
            "reflex",
            "resolution",
            "hdr",
            "dsTriggers",
            "skipIntro",
            "rainFix",
            "streamBudget",
            "cardBudget",
            "allowTearing",
        ] {
            assert!(keys.contains(must_have), "missing key: {must_have}");
        }
    }
}

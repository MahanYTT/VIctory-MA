//! Options of the layer that ran this game before that have no key here. Its players bring their `settings.ini` along,
//! and it writes every option it has into it. So a key of its is not a mistake of the player's: nothing is said of one at its default, one line
//! names all that are set and would do something, and of what is gone on purpose the log says nothing.
//!
//! Who makes one takes its key out of here.

/// There is nothing for them here yet.
pub(super) const LATER: &[&str] = &[
    "field_of_view",
    "f10_menu_style",
    "menu_opacity",
    "panel_opacity",
    "trainer_opacity",
    "trainer_scale",
    "language",
    "rr_preset",
    "exposure",
    "borderless",
    "live_drop_late",
    "live_tear_line",
    "dlss_mfg_unlock",
    "antilag2",
    "vram_limit",
    "hdr_tonemap",
    "hdr_peak_nits",
    "hdr_game_nits",
    "hdr_vignette",
    "hdr_black_floor",
    "hdr_exposure",
    "hdr_highlights",
    "hdr_shadows",
    "hdr_contrast",
    "hdr_saturation",
    "hdr_highlight_saturation",
    "hdr_blowout",
    "hdr_hue_correction",
    "hdr_grade_strength",
    "hdr_white_clip",
    "hdr_gamma_correction",
    "hdr_hue_processor",
    "hdr_per_channel",
    "hdr_blowout_restoration",
    "hdr_saturation_correction",
    "hdr_grade_hue_correction",
    "hdr_renodx_upgrade",
    "hdr_dither",
    "vehicle_camera",
    "texture_bias",
    "sun_shadow_sharpness",
    "dlss_nr_intensity",
    "dlss_nr_structure",
    "dlss_nr_tone",
    "dlss_nr_skin",
    "dlss_nr_model",
    "dlss_nr_automask",
];

/// Nothing is missing without them.
pub(super) const GONE: &[&str] = &[
    // (What earlier menus did at once to many options, each of which stands in the file by itself.)
    "quality_preset",
    "rt_preset",
];

/// What the player should know of a key that is no option here.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Says {
    /// It is the earlier program's, and there is nothing to say.
    Nothing,
    /// It is set, and does nothing here yet.
    NotYet,
    /// Nobody knows it.
    Unknown,
}

pub(super) fn says(key: &str, value: &str) -> Says {
    if GONE.contains(&key) {
        Says::Nothing
    } else if !LATER.contains(&key) {
        Says::Unknown
    } else if value.eq_ignore_ascii_case("default") {
        Says::Nothing
    } else {
        Says::NotYet
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_game::settings::SETTINGS;

    #[test]
    fn a_key_is_an_option_here_or_the_earlier_programs() {
        for key in LATER.iter().chain(GONE) {
            assert!(!SETTINGS.iter().any(|s| s.key == *key), "{key} is an option by now");
            assert_eq!(LATER.iter().chain(GONE).filter(|k| *k == key).count(), 1, "{key} stands there twice");
        }
    }
}

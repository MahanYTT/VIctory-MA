//! PS5 Pro console quality profile: runs on Xbox Series X memory budgets with
//! curated high-detail native settings and vendor-aware NVIDIA Ray
//! Reconstruction / Reflex Boost overrides.

use victory_game::settings::{Target, When};

use super::{Opt, Pick, QUEUED, State, parse, save_choices};

/// Curated PS5 Pro native detail overrides applied on top of Series X.
/// Only the Console Model selector owns these overrides; switching back to
/// Series X or Series S reverts entries that still match these values while
/// leaving manual user tweaks intact.
pub(super) const DETAIL: &[(&str, &str)] = &[
    ("bvh_quality", "ultra"),
    ("rt_directional_shadows", "low"),
    ("rt_lod_light_shadows", "on"),
    ("rt_dynamic_shadows", "on"),
    ("global_illumination_quality", "high"),
    ("reflection_quality", "high"),
    ("mirror_quality", "high"),
    ("directional_shadow_quality", "high"),
    ("local_shadow_quality", "high"),
    ("shadow_soft_shadows", "high"),
    ("directional_screen_space_shadow_quality", "2"),
    ("lighting_quality", "high"),
    ("particle_quality", "high"),
    ("subsurface_scatter_quality", "high"),
    ("tessellation", "high"),
    ("texture_quality", "high"),
    ("volumetrics_quality", "medium"),
    ("water_quality", "high"),
    ("async_compute_enabled", "on"),
    ("damage_models_enabled", "on"),
    ("decal_quality", "high"),
    ("decoration_resolution_shift", "0"),
    ("deepsurface_quality", "high"),
    ("fur_display_quality", "high"),
    ("hair_gpu_memory_budget", "high"),
    ("hair_simulation_quality", "high"),
    ("texture_streaming_quality", "medium"),
    ("ped_max_texture_quality", "high"),
    ("ped_prop_max_texture_quality", "high"),
    ("pom_quality", "high"),
    ("shadow_alpha_shadow_quality", "high"),
    ("shadow_alpha_tinted_shadows", "on"),
    ("shadow_grass_shadows", "high"),
    ("shadow_long_shadows", "on"),
    ("shadow_particle_shadows", "on"),
    ("tree_tessellation_enabled", "off"),
    ("vehicle_max_texture_quality", "ultra"),
    ("vehicle_hd_count", "2"),
    ("volumetrics_lighting_quality", "medium"),
    ("volumetrics_raymarch_resolution_unclamped", "on"),
    ("water_lighting_quality", "high"),
    ("water_simulation_quality", "high"),
    ("water_surface_wave_sim_quality", "high"),
    ("weapon_max_texture_quality", "medium"),
    ("map_msaa", "on"),
    ("vrs_enabled", "on"),
    ("timecycle_quality", "medium"),
];

fn opt_matches(opt: &Opt, text: &str) -> bool {
    parse(opt.def, text).is_some_and(|pick| opt.wanted == pick)
}

/// Whether the current saved settings represent the PS5 Pro profile.
/// Uses a majority match over [`DETAIL`] so customized PS5 Pro setups stay
/// recognized as PS5 Pro rather than looking like stock Series X.
pub(super) fn is_active(opts: &[Opt]) -> bool {
    let mut matches = 0usize;
    for &(key, value) in DETAIL {
        if let Some(opt) = opts.iter().find(|o| o.def.key == key)
            && opt_matches(opt, value)
        {
            matches += 1;
        }
    }
    matches * 2 > DETAIL.len()
}

fn target_entries(nvidia: bool) -> Vec<(&'static str, &'static str)> {
    let mut entries = Vec::with_capacity(DETAIL.len() + 2);
    entries.extend_from_slice(DETAIL);
    if nvidia {
        entries.push(("ray_reconstruction", "on"));
        entries.push(("reflex", "boost"));
    } else {
        entries.push(("ray_reconstruction", "default"));
        entries.push(("reflex", "default"));
    }
    entries
}

/// Apply (`enable == true`) or cleanly revert (`enable == false`) the PS5 Pro
/// detail overrides in a single atomic `settings.ini` save, queuing live
/// changes immediately. Returns `(changed_count, needs_restart)`.
pub(super) fn apply(s: &mut State, enable: bool, nvidia: bool) -> std::io::Result<(usize, bool)> {
    let dlss_active = nvidia
        && s.opts
            .iter()
            .find(|o| o.def.key == "upscaler")
            .is_none_or(|o| o.wanted.is_none() || o.text(o.wanted).eq_ignore_ascii_case("dlss"));

    let entries = target_entries(nvidia);
    let mut updates: Vec<(usize, Pick, &'static str)> = Vec::new();
    for (key, pro_val) in entries {
        let Some(idx) = s.opts.iter().position(|o| o.def.key == key) else {
            continue;
        };
        if s.opts[idx].env.is_some() {
            continue;
        }
        let target_text = if enable {
            pro_val
        } else {
            if !opt_matches(&s.opts[idx], pro_val) {
                continue;
            }
            if key == "reflex" && dlss_active { "on" } else { "default" }
        };
        let Some(pick) = parse(s.opts[idx].def, target_text) else {
            continue;
        };
        if s.opts[idx].wanted != pick {
            updates.push((idx, pick, target_text));
        }
    }

    if updates.is_empty() {
        return Ok((0, false));
    }

    let file_changes: Vec<_> = updates
        .iter()
        .map(|&(idx, _, text)| (s.opts[idx].def, text))
        .collect();
    save_choices(&s.path, &mut s.file, &file_changes)?;

    let mut needs_restart = false;
    let mut queued_any = false;
    for &(idx, pick, _) in &updates {
        let opt = &mut s.opts[idx];
        opt.wanted = pick;
        let def = opt.def;
        match opt.when(s.live) {
            When::Now | When::Reset if !def.target.in_block() => {
                opt.running = pick;
                super::ours(def.target, pick.map(|i| def.choices[i].value));
            }
            When::Now | When::Reset => {
                opt.queued = Some(pick);
                queued_any = true;
            }
            When::Start(_) => {
                needs_restart = true;
            }
        }
    }
    if queued_any {
        QUEUED.store(true, std::sync::atomic::Ordering::Release);
    }
    Ok((updates.len(), needs_restart))
}

/// Apply PS5 Pro defaults to options at boot (for `--console ps5-pro`) without
/// overriding explicit user environment variables.
pub(super) fn apply_at_boot(opts: &mut [Opt], nvidia: bool) {
    for (key, value) in target_entries(nvidia) {
        if let Some(opt) = opts.iter_mut().find(|o| o.def.key == key)
            && opt.env.is_none()
            && opt.wanted.is_none()
            && let Some(pick) = parse(opt.def, value)
        {
            opt.wanted = pick;
            opt.running = pick;
            if !opt.def.target.in_block() && !matches!(opt.def.target, Target::OutputSize { .. }) {
                super::ours(opt.def.target, opt.written());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_game::settings::SETTINGS;

    #[test]
    fn every_ps5_pro_detail_key_and_value_is_valid() {
        for &(key, value) in DETAIL {
            let def = SETTINGS
                .iter()
                .find(|s| s.key == key)
                .unwrap_or_else(|| panic!("unknown PS5 Pro key: {key}"));
            assert!(
                parse(def, value).is_some_and(|p| p.is_some()),
                "invalid PS5 Pro choice {key} = {value}"
            );
        }
        for nvidia in [true, false] {
            for (key, value) in target_entries(nvidia) {
                let def = SETTINGS.iter().find(|s| s.key == key).unwrap();
                assert!(parse(def, value).is_some(), "invalid PS5 Pro target {key} = {value}");
            }
        }
    }

    #[test]
    fn apply_and_revert_ps5_pro_preserves_manual_user_edits() {
        let dir = std::env::temp_dir().join(format!("victory-ps5-pro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.ini");
        let opts = SETTINGS
            .iter()
            .map(|def| Opt { def, wanted: None, running: None, queued: None, title: None, env: None })
            .collect();
        let mut s = State {
            path,
            file: super::super::file::File::parse(""),
            opts,
            menu: super::super::menu::Menu::default(),
            manager: None,
            live: true,
            applied: false,
        };
        assert!(!is_active(&s.opts));
        let (changed, _) = apply(&mut s, true, true).unwrap();
        assert_eq!(changed, DETAIL.len() + 2);
        assert!(is_active(&s.opts));
        assert!(s.file.text().contains("bvh_quality = ultra"));
        assert!(s.file.text().contains("ray_reconstruction = on"));
        assert!(s.file.text().contains("reflex = boost"));

        // Manually customize one detail key; reverting PS5 Pro must keep it.
        let water_idx = s.opts.iter().position(|o| o.def.key == "water_quality").unwrap();
        s.opts[water_idx].wanted = parse(s.opts[water_idx].def, "low").unwrap();

        let (reverted, _) = apply(&mut s, false, true).unwrap();
        assert_eq!(reverted, DETAIL.len() + 1);
        assert!(!is_active(&s.opts));
        assert_eq!(s.opts[water_idx].text(s.opts[water_idx].wanted), "low");
        let reflex_idx = s.opts.iter().position(|o| o.def.key == "reflex").unwrap();
        assert_eq!(s.opts[reflex_idx].text(s.opts[reflex_idx].wanted), "on");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

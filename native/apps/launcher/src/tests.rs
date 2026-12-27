// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let dir = env::temp_dir().join(format!(
            "victory-native-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn session(&self, action: &str, options: &[&str]) -> Result<Session> {
        let mut args = vec![action.into(), self.0.display().to_string()];
        args.extend(options.iter().map(|s| s.to_string()));
        Session::parse(&args, self.0.clone(), self.0.join("player files"))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn no_implicit_download_or_launch() {
    let dir = Folder::new("flags");
    assert!(dir.session("default", &[]).is_err());
    assert!(dir.session("plan", &["--fetch"]).is_err());
    assert!(dir.session("play", &["--fetch"]).is_err());
    assert!(
        dir.session("prepare", &["--resolution", "invalid"])
            .is_err()
    );
    assert!(dir.session("prepare", &["--nvidia", "--nvidia"]).is_err());
    let prepare = dir.session("prepare", &["--fetch", "--nvidia"]).unwrap();
    assert!(prepare.fetch);
    assert_eq!(prepare.packages(), ["direct3d", "nvidia"]);
    assert_eq!(dir.session("play", &[]).unwrap().packages(), ["direct3d"]);
}

#[test]
fn warmup_learned_is_explicit_and_only_for_play() {
    let dir = Folder::new("learned");
    let flag = "--warmup-learned";
    let key = OsStr::new("VICTORY_NATIVE_WARMUP_LEARNED");
    assert!(isolated(key));
    assert!(dir.session("prepare", &[flag]).is_err());
    assert!(dir.session("play", &[flag, flag]).is_err());
    let enabled = |action, flags: &[&str], check| {
        dir.session(action, flags)
            .unwrap()
            .runtime(&dir.0, check)
            .get_envs()
            .any(|(k, v)| k == key && v == Some(OsStr::new("1")))
    };
    for action in ["plan", "play"] {
        assert!(!enabled(action, &[], false));
        assert!(enabled(action, &[flag], false));
        assert!(enabled(action, &["--nvidia", flag], false));
        assert!(!enabled(action, &[flag], true));
    }
}

#[test]
fn preview_does_not_write_and_uses_the_same_play_arguments() {
    let dir = Folder::new("preview");
    let args = ["--resolution", "1920x1080", "--nvidia"];
    let mut plan = dir.session("plan", &args).unwrap();
    assert!(plan.execute().is_err());
    for file in TOOLS.into_iter().chain([PROGRAM, "shaders.rpf"]) {
        fs::write(dir.0.join(file), b"fixture").unwrap();
    }
    plan.execute().unwrap();
    assert!(!plan.root.exists());
    let play = dir.session("play", &args).unwrap();
    let a = plan.runtime(&dir.0, false);
    let b = play.runtime(&dir.0, false);
    assert_eq!(a.get_program(), b.get_program());
    assert!(a.get_args().eq(b.get_args()));
    assert!(a.get_envs().eq(b.get_envs()));
    assert_eq!(b.get_args().collect::<Vec<_>>(), ["-skipToIIS"]);
    let vars: std::collections::BTreeMap<_, _> = b.get_envs().collect();
    for (key, value) in [
        ("VICTORY_RESOLUTION", "1920x1080"),
        ("VICTORY_NO_MODS", "1"),
        ("VICTORY_PC_DLSS", "1"),
        ("VICTORY_PC_STREAMLINE", "1"),
    ] {
        assert_eq!(vars[OsStr::new(key)], Some(OsStr::new(value)));
    }
    assert!(
        vars.get(OsStr::new("VICTORY_NATIVE_VALIDATE"))
            .copied()
            .flatten()
            .is_none()
    );
    assert!(
        play.runtime(&dir.0, true)
            .get_envs()
            .any(|(key, value)| key == "VICTORY_NATIVE_VALIDATE" && value == Some(OsStr::new("1")))
    );
    assert!(isolated(OsStr::new("vIcToRy_PC_render_swap")));
    assert!(isolated(OsStr::new("VICTORY_NATIVE_AFTER")));
    assert!(!isolated(OsStr::new("PATH")));
}

#[test]
fn interrupted_update_and_stale_or_partial_generations() {
    let dir = Folder::new("selection");
    let id = "0123456789abcdef0123456789abcdef";
    let generation = dir.0.join(id);
    fs::create_dir(&generation).unwrap();
    for name in ["victory-game.exe", "victory_native_game.dll", "render.pack"] {
        fs::write(generation.join(name), b"test").unwrap();
    }
    let digest = output_hash(&generation).unwrap();
    assert!(selected(&dir.0, "a").is_err());
    publish(&dir.0, id, "a", &digest).unwrap();
    fs::write(dir.0.join("current.new"), "interrupted").unwrap();
    assert_eq!(selected(&dir.0, "a").unwrap(), generation);
    assert!(selected(&dir.0, "b").is_err());
    fs::write(generation.join("render.pack"), b"same").unwrap();
    assert!(selected(&dir.0, "a").is_err());
    fs::remove_file(generation.join("render.pack")).unwrap();
    assert!(selected(&dir.0, "a").is_err());
    publish(&dir.0, "../../outside", "a", &digest).unwrap();
    assert!(selected(&dir.0, "a").is_err());
}

#[test]
fn second_writer_is_refused_until_release() {
    let dir = Folder::new("lock");
    let first = lock(&dir.0).unwrap();
    assert!(lock(&dir.0).is_err());
    drop(first);
    assert!(lock(&dir.0).is_ok());
}

#[test]
fn persistent_driver_changes_need_separate_play_consent() {
    let dir = Folder::new("profile");
    let flag = "--allow-nvidia-profile";
    let key = OsStr::new("VICTORY_NATIVE_ALLOW_PROFILE");
    assert!(dir.session("prepare", &["--nvidia", flag]).is_err());
    assert!(dir.session("play", &[flag]).is_err());
    let enabled = |options: &[&str], check| {
        let session = dir.session("play", options).unwrap();
        session
            .runtime(&dir.0, check)
            .get_envs()
            .any(|(k, v)| k == key && v == Some(OsStr::new("1")))
    };
    assert!(!enabled(&["--nvidia"], false));
    assert!(!enabled(&["--nvidia", flag], true));
    assert!(enabled(&["--nvidia", flag], false));
}

#[test]
fn the_game_folder_is_named_the_usual_way() {
    let plain = |path: &str| super::plain(PathBuf::from(path));
    assert_eq!(plain(r"\\?\C:\Games\The title"), Path::new(r"C:\Games\The title"));
    assert_eq!(plain(r"\\?\d:\"), Path::new(r"d:\"));
    for other in [r"C:\Games", r"\\server\games", r"\\?\UNC\server\games", r"\\?\Volume{1}\games", "/games", ""] {
        assert_eq!(plain(other), Path::new(other));
    }
}

#[test]
fn the_launcher_keeps_the_players_settings_and_no_switch_of_a_renderer() {
    for kept in ["VICTORY_RESOLUTION", "victory_console", "VICTORY_DATA_DIR", "VICTORY_MNK_BINDINGS", "VICTORY_OWNED"] {
        assert!(is_launchers(kept.as_ref()), "{kept}");
    }
    for ours in ["VICTORY_PC_DLSS", "VICTORY_D3D12_BG_MODE", "VICTORY_CACHE_DIR", "VICTORY_GAME_DIR", "VICTORY_MODS_DIR", "VICTORY_NATIVE_COLLECTS", "VICTORY_NATIVE_ADAPTER", "PATH"] {
        assert!(!is_launchers(ours.as_ref()), "{ours}");
    }
    let game = Folder::new("hosted");
    let parse = |options: &[&str]| {
        let args: Vec<_> = ["play", game.0.to_str().unwrap()].iter().chain(options).map(|a| a.to_string()).collect();
        Session::parse(&args, env::temp_dir().join("installation").join("native"), env::temp_dir().join("root"))
    };
    let hosted = parse(&["--hosted"]).unwrap();
    assert_eq!(hosted.sdk(), env::temp_dir().join("installation"));
    assert_eq!(
        sdk_dir(
            true,
            &env::temp_dir().join("extracted").join("abc123"),
            &env::temp_dir().join("root"),
            Some(env::temp_dir().join("victory-dir")),
        ),
        env::temp_dir().join("victory-dir")
    );
    assert_eq!(
        sdk_dir(
            false,
            &env::temp_dir().join("extracted").join("abc123"),
            &env::temp_dir().join("root"),
            Some(env::temp_dir().join("victory-dir")),
        ),
        env::temp_dir().join("root").join("sdk")
    );
    assert_eq!(parse(&[]).unwrap().sdk(), env::temp_dir().join("root").join("sdk"));
    assert!(parse(&["--hosted", "--hosted"]).is_err());
}

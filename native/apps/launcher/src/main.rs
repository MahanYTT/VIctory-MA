// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in Windows launcher. It never starts the default renderer or writes into the installation.
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
mod family;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const PROGRAM: &str = "game_scarlett_master.exe";
const USAGE: &str = "victory-native plan|prepare|play <game folder> [--nvidia] [--resolution auto|1280x720|1664x936|1920x1080|2560x1440|3840x2160] [--fetch] [--allow-nvidia-profile] [--warmup-learned]\nVIctory's launcher adds --hosted: its variables stay, and Direct3D and NVIDIA files come from its installation.\nOnly prepare --fetch may download Microsoft Direct3D and optional NVIDIA components.";
const TOOLS: [&str; 4] = [
    "victory-native-host.exe",
    "victory_native_game.dll",
    "victory-shadermaker.exe",
    "victory-packtool.exe",
];

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Plan,
    Prepare,
    Play,
}

struct Session {
    action: Action,
    bin: PathBuf,
    game: PathBuf,
    root: PathBuf,
    resolution: String,
    nvidia: bool,
    fetch: bool,
    profile: bool,
    warmup: bool,
    /// Started by VIctory's launcher, with the player's settings in its variables.
    hosted: bool,
}

fn child(exe: &Path, cwd: &Path, hosted: bool) -> Command {
    let mut cmd = Command::new(exe);
    cmd.current_dir(cwd);
    for (key, _) in env::vars_os() {
        if isolated(&key) && !(hosted && is_launchers(&key)) {
            cmd.env_remove(key);
        }
    }
    cmd
}

/// What the player chose in VIctory's launcher. (Not what steers a renderer: those are other switches here.)
fn is_launchers(key: &OsStr) -> bool {
    let key = key.to_string_lossy().to_ascii_uppercase();
    key.starts_with("VICTORY_")
        && ![
            "VICTORY_PC_",
            "VICTORY_NATIVE_",
            "VICTORY_D3D12_",
            "VICTORY_CACHE_DIR",
            "VICTORY_GAME_DIR",
            "VICTORY_MODS_DIR",
        ]
        .iter()
        .any(|p| key.starts_with(p))
}

fn isolated(key: &OsStr) -> bool {
    let key = key.to_string_lossy().to_ascii_uppercase();
    key.starts_with("VICTORY_")
}

fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .map_err(|err| format!("Cannot start {:?}: {err}", cmd.get_program()))?;
    if !status.success() {
        return Err(format!("{:?} exited with {status}", cmd.get_program()).into());
    }
    Ok(())
}

fn digest(paths: &[PathBuf], extra: &[u8]) -> Result<String> {
    let mut sum = blake3::Hasher::new();
    sum.update(extra);
    for path in paths {
        let mut file = File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let size = file.metadata()?.len();
        if size == 0 {
            return Err(format!("{} is empty", path.display()).into());
        }
        sum.update(&size.to_le_bytes());
        if io::copy(&mut file, &mut sum)? != size {
            return Err("File changed during validation".into());
        }
    }
    Ok(sum.finalize().to_hex().to_string())
}

fn lock(root: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("session.lock"))?;
    file.try_lock()
        .map_err(|e| format!("Another native session may be running ({e})"))?;
    Ok(file)
}

fn output_hash(dir: &Path) -> Result<String> {
    digest(
        &["victory-game.exe", "victory_native_game.dll", "render.pack"].map(|f| dir.join(f)),
        b"victory-native-v1",
    )
}

// Each preparation writes a new generation. This file is the only publication point.
fn publish(root: &Path, id: &str, key: &str, output: &str) -> Result<()> {
    let path = root.join("current.new");
    fs::write(&path, format!("{id}\n{key}\n{output}\n"))?;
    File::options().write(true).open(&path)?.sync_all()?;
    fs::rename(path, root.join("current"))?;
    Ok(())
}

fn selected(root: &Path, key: &str) -> Result<PathBuf> {
    let note = fs::read_to_string(root.join("current")).map_err(|_| "Run native prepare first")?;
    let mut lines = note.lines();
    let id = lines.next().ok_or("Missing generation")?;
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || lines.next() != Some(key) {
        return Err("Native inputs or settings changed. Run prepare again.".into());
    }
    let dir = root.join(id);
    if lines.next() != Some(output_hash(&dir)?.as_str()) || lines.next().is_some() {
        return Err("Native files are incomplete or damaged. Run prepare again.".into());
    }
    Ok(dir)
}

/// `canonicalize` answers in the verbatim form (`\\?\C:\...`), where Windows no longer tidies a path up. With such a game folder the title does not
/// find data\ttdb\graphics\ttdb_graphics.ttpf and stops itself after its first seconds (0x80000003 at +0x3e42541). With the usual form it goes on.
fn plain(path: PathBuf) -> PathBuf {
    let usual = path.to_str().and_then(|p| p.strip_prefix(r"\\?\")).filter(|p| {
        let p = p.as_bytes();
        p.len() > 2 && p[0].is_ascii_alphabetic() && p[1..3] == *br":\"
    });
    usual.map(PathBuf::from).unwrap_or(path)
}

impl Session {
    fn parse(args: &[String], bin: PathBuf, root: PathBuf) -> Result<Self> {
        let [action, game, options @ ..] = args else {
            return Err(USAGE.into());
        };
        let action = match action.as_str() {
            "plan" => Action::Plan,
            "prepare" => Action::Prepare,
            "play" => Action::Play,
            _ => return Err(USAGE.into()),
        };
        let mut resolution = None;
        let mut profile = false;
        let mut warmup = false;
        let (mut nvidia, mut fetch, mut hosted) = (false, false, false);
        let mut args = options.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            match arg {
                "--fetch" if !fetch && action == Action::Prepare => fetch = true,
                "--warmup-learned" if !warmup && action != Action::Prepare => warmup = true,
                "--nvidia" if !nvidia => nvidia = true,
                "--hosted" if !hosted => hosted = true,
                "--allow-nvidia-profile" if !profile && action != Action::Prepare => profile = true,
                "--resolution" if resolution.is_none() => match args.next() {
                    Some(
                        value @ ("auto" | "1280x720" | "1664x936" | "1920x1080" | "2560x1440"
                        | "3840x2160"),
                    ) => resolution = Some(value),
                    _ => return Err(USAGE.into()),
                },
                _ => return Err(USAGE.into()),
            }
        }
        if (profile && !nvidia) || (hosted && fetch) || game.is_empty() || !root.is_absolute() || !bin.is_absolute() {
            return Err(USAGE.into());
        }
        let game = plain(fs::canonicalize(game)?);
        Ok(Self {
            action,
            bin,
            root,
            game,
            resolution: resolution.unwrap_or("auto").into(),
            nvidia,
            profile,
            warmup,
            fetch,
            hosted,
        })
    }

    fn packages(&self) -> &'static [&'static str] {
        if self.nvidia {
            &["direct3d", "nvidia"]
        } else {
            &["direct3d"]
        }
    }

    fn tool(&self, name: &str) -> Command {
        let mut cmd = child(&self.bin.join(name), &self.root, false);
        if self.hosted {
            cmd.env("VICTORY_NATIVE_PROGRESS", "1");
        }
        cmd
    }

    /// Where the files of Microsoft's and NVIDIA's are: VIctory's own installation has them in the same folders.
    fn sdk(&self) -> PathBuf {
        let env_override = env::var_os("VICTORY_NATIVE_SDK_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        sdk_dir(self.hosted, &self.bin, &self.root, env_override)
    }

    fn auto_fetch(&self) -> bool {
        self.hosted
            && env::var_os("VICTORY_NATIVE_AUTO_FETCH")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }

    fn has(&self, folder: &Path, package: &str) -> bool {
        self.tool("victory-shadermaker.exe").arg("has").arg(folder).arg(package).status().is_ok_and(|s| s.success())
    }

    fn runtime(&self, dir: &Path, check: bool) -> Command {
        let mut cmd = child(&dir.join("victory-game.exe"), &self.root, self.hosted);
        cmd.env("VICTORY_GAME_DIR", &self.game)
            .env("VICTORY_CACHE_DIR", self.root.join("cache"))
            .env("VICTORY_NO_MODS", "1")
            .arg("-skipToIIS");
        // The launcher's choice where it made one.
        let ours = [
            ("VICTORY_DATA_DIR", self.root.join("data").into_os_string()),
            ("VICTORY_DSTORAGE_CACHE_GB", "15".into()),
            ("VICTORY_RESOLUTION", self.resolution.clone().into()),
        ];
        for (name, value) in ours {
            if !self.hosted || env::var_os(name).is_none_or(|v| v.is_empty()) {
                cmd.env(name, value);
            }
        }
        // Should the card stop: what address it could not read. The full record costs speed, this next to nothing.
        cmd.env("VICTORY_D3D12_DRED", "faults");
        if self.nvidia {
            cmd.env("VICTORY_PC_DLSS", "1").env("VICTORY_PC_STREAMLINE", "1");
        }
        if self.warmup && !check {
            cmd.env("VICTORY_NATIVE_WARMUP_LEARNED", "1");
        }
        if check {
            cmd.env("VICTORY_NATIVE_VALIDATE", "1");
        } else if self.profile {
            cmd.env("VICTORY_NATIVE_ALLOW_PROFILE", "1");
        }
        cmd
    }

    fn key(&self) -> Result<(String, String)> {
        let settings = self
            .tool("victory-shadermaker.exe")
            .arg("settings")
            .arg(&self.game)
            .arg("render.pack")
            .output()?;
        if !settings.status.success() || settings.stdout.is_empty() {
            return Err(format!(
                "Cannot query graphics settings. {}",
                String::from_utf8_lossy(&settings.stderr)
            )
            .into());
        }
        let mut inputs = vec![self.game.join(PROGRAM), self.game.join("shaders.rpf")];
        inputs.extend(TOOLS.map(|name| self.bin.join(name)));
        // The adapter LUID identifies one device on this boot. Pass it to
        // every worker and game process, but key persistent files by settings.
        let text = std::str::from_utf8(&settings.stdout)?.trim();
        let (adapter, options) = text.split_once(' ').ok_or("Missing graphics adapter")?;
        if adapter.len() != 16
            || !adapter.bytes().all(|b| b.is_ascii_hexdigit())
            || options.is_empty()
        {
            return Err("Invalid graphics adapter or shader settings".into());
        }
        let mut extra = options.as_bytes().to_vec();
        extra.push(self.nvidia.into());
        Ok((digest(&inputs, &extra)?, adapter.to_owned()))
    }

    fn prepare(&self, key: &str, adapter: &str) -> Result<()> {
        let id = format!(
            "{:032x}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        let dir = self.root.join(&id);
        fs::create_dir(&dir)?;
        let sdk = self.sdk();
        let fallback_sdk = self.root.join("sdk");
        run(self
            .tool("victory-native-host.exe")
            .arg("pc-program")
            .arg(self.game.join(PROGRAM))
            .arg(dir.join("victory-game.exe"))
            .arg("d137"))?;
        fs::copy(
            self.bin.join("victory_native_game.dll"),
            dir.join("victory_native_game.dll"),
        )?;
        for package in self.packages() {
            let stage_from = if self.has(&sdk, package) {
                sdk.clone()
            } else if fallback_sdk != sdk && self.has(&fallback_sdk, package) {
                fallback_sdk.clone()
            } else if self.fetch {
                run(self
                    .tool("victory-shadermaker.exe")
                    .arg("fetch")
                    .arg(&sdk)
                    .arg(package))?;
                sdk.clone()
            } else if self.auto_fetch() {
                fs::create_dir_all(&fallback_sdk)?;
                run(self
                    .tool("victory-shadermaker.exe")
                    .arg("fetch")
                    .arg(&fallback_sdk)
                    .arg(package))?;
                fallback_sdk.clone()
            } else {
                sdk.clone()
            };
            run(self
                .tool("victory-shadermaker.exe")
                .arg("stage")
                .arg(&stage_from)
                .arg(&dir)
                .arg(package))
            .map_err(|e| format!("{e}. Install the pinned SDK files or use prepare --fetch."))?;
        }
        let pack = dir.join("render.pack");
        run(self
            .tool("victory-shadermaker.exe")
            .env("VICTORY_NATIVE_ADAPTER", adapter)
            .arg("make")
            .arg(&self.game)
            .arg(&pack)
            .arg("--cache")
            .arg(self.root.join("cache")))?;
        // created.bin includes speculative pipelines with no usable plain shader.
        // The native validator checks actual drawn.bin dependencies.
        run(self.tool("victory-packtool.exe").arg("check").arg(&pack))?;
        run(self
            .runtime(&dir, true)
            .env("VICTORY_NATIVE_ADAPTER", adapter))?;
        let (new_key, new_adapter) = self.key()?;
        if key != new_key || adapter != new_adapter {
            return Err("Inputs changed during preparation. Retry prepare.".into());
        }
        publish(&self.root, &id, key, &output_hash(&dir)?)
    }

    fn execute(&mut self) -> Result<()> {
        for path in [self.game.join(PROGRAM), self.game.join("shaders.rpf")]
            .into_iter()
            .chain(TOOLS.map(|f| self.bin.join(f)))
        {
            if !path.is_file() {
                return Err(format!("Missing {}", path.display()).into());
            }
        }
        if self.action == Action::Plan {
            println!(
                "Game folder: {}\nIsolated files: {}\nPackages: {:?}\nPlay: {:?}",
                self.game.display(),
                self.root.display(),
                self.packages(),
                self.runtime(&self.root.join("<generation>"), false)
            );
            return Ok(());
        }
        fs::create_dir_all(&self.root)?;
        let _held = lock(&self.root)?;
        #[cfg(windows)]
        if self.hosted {
            family::begin()?;
        }
        if self.hosted
            && self.nvidia
            && !self.auto_fetch()
            && !self.has(&self.sdk(), "nvidia")
            && !self.has(&self.root.join("sdk"), "nvidia")
        {
            println!("DLSS is off: the installation does not have the versions of DLSS and Streamline that this renderer was tested with.");
            self.nvidia = false;
        }
        let (key, adapter) = self.key()?;
        if self.action == Action::Prepare {
            return self.prepare(&key, &adapter);
        }
        let dir = match selected(&self.root, &key) {
            Err(why) if self.hosted => {
                println!("{why} Preparing now.");
                self.prepare(&key, &adapter)?;
                selected(&self.root, &key)?
            }
            found => found?,
        };
        for package in self.packages() {
            run(self
                .tool("victory-shadermaker.exe")
                .arg("has")
                .arg(&dir)
                .arg(package))
            .map_err(|_| format!("Missing or changed {package} runtime. Run prepare again."))?;
        }
        let mut game = self.runtime(&dir, false);
        game.env("VICTORY_NATIVE_ADAPTER", adapter);
        // (The launcher reads along and keeps the log.)
        if !self.hosted {
            let log = File::create(self.root.join(format!("play-{}.log", std::process::id())))?;
            game.stdout(log.try_clone()?).stderr(log);
        }
        let played = run(&mut game);
        #[cfg(windows)]
        if let Some(family) = family::ours() {
            family.until_alone();
        }
        played
    }
}

fn sdk_dir(hosted: bool, bin: &Path, root: &Path, env_override: Option<PathBuf>) -> PathBuf {
    if hosted && let Some(dir) = env_override {
        return dir;
    }
    match bin.parent() {
        Some(installation) if hosted => installation.to_path_buf(),
        _ => root.join("sdk"),
    }
}

fn native_root() -> Result<PathBuf> {
    Ok(match env::var_os("VICTORY_NATIVE_ROOT") {
        Some(root) if !root.is_empty() => PathBuf::from(root),
        _ => PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("Missing LOCALAPPDATA")?)
            .join("Victory")
            .join("Native"),
    })
}

fn start() -> Result<()> {
    let bin = env::current_exe()?
        .parent()
        .ok_or("Missing executable directory")?
        .to_path_buf();
    // VIctory's launcher keeps this beside its own shader cache, on the drive the player chose for that.
    let root = native_root()?;
    let mut session = Session::parse(&env::args().skip(1).collect::<Vec<_>>(), bin, root)?;
    session.execute()
}

fn main() -> ExitCode {
    match start() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let msg = format!(
                "{e}\nNative launch stopped. Start VIctory normally to use the default renderer."
            );
            eprintln!("{msg}");
            if let Ok(root) = native_root() {
                let _ = fs::create_dir_all(&root);
                let _ = fs::write(root.join("last-error.log"), format!("{msg}\n"));
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;

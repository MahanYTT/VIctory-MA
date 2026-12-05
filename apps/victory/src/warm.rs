//! `victory warm`: host pipelines made ahead of a run (`known_pipelines`), in
//! processes of their own: a compiler that crashes or hangs costs one pipeline.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

mod schedule;

use anyhow::{Context, Result};
use victory_hle::known_pipelines as known;

/// Pipelines a process makes before another takes its place: the compiler's
/// and the translations' memory goes with it.
const AT_ONCE: usize = 40;
/// Larger batch size when `--used` targets only early/slow pipelines and children
/// read `host-pipelines.bin`, cutting child process spawns and 436 MB library opens.
const AT_ONCE_USED: usize = 160;
/// A pipeline that takes longer is taken for one the compiler hangs on.
const LONGEST: Duration = Duration::from_secs(180);
/// Retries when a warm worker fails to start, loses the D3D12 device, or exits
/// before starting any pipeline.
const WORKER_START_RETRIES: usize = 6;
/// Distinct exit code returned by a `warm --these` child worker when the host
/// D3D12 device is unavailable or removed (`0x887A0005` / `0x887A0020`), so the
/// parent retries after WDDM TDR recovery instead of silently marking pipelines
/// as absent (`"have no host pipeline"`) or poisoning `warm-bad.txt`.
const DEVICE_LOST_EXIT: i32 = 86;
/// Maximum default concurrent `warm` child processes on AMD Radeon GPUs
/// (`0x1002`): 18 simultaneous `ID3D12Device` processes on an i7-14700K +
/// RX 9070 XT triggered 1,512 `0x887A0005`/`0x887A0020` driver resets and 23
/// `0xc0000005` compiler crashes (2026-12-05), whereas a single device with
/// threads succeeded 5,121/5,122. `--jobs` or `VICTORY_WARM_JOBS` overrides.
const AMD_DEFAULT_WARM_JOBS: usize = 4;

fn default_warm_jobs(cores: usize, is_amd: bool, total_ram_bytes: Option<u64>) -> usize {
    let mut jobs = (cores * 2 / 3).max(1);
    if is_amd {
        jobs = jobs.min(AMD_DEFAULT_WARM_JOBS);
    }
    if let Some(ram) = total_ram_bytes.filter(|&r| r > 0) {
        if ram <= (18 << 30) {
            jobs = jobs.min(3);
        } else if ram <= (26 << 30) {
            jobs = jobs.min(6);
        }
    }
    jobs.max(1)
}

fn default_library_workers(cores: usize, total_ram_bytes: Option<u64>) -> usize {
    let mut workers = (cores * 2 / 3).max(1);
    if total_ram_bytes.is_some_and(|r| r > 0 && r <= (18 << 30)) {
        workers = workers.min(4);
    }
    workers.max(1)
}

/// As the runs count one that takes long.
const SLOW_MS: f64 = 1000.0;

fn folder() -> Result<PathBuf> {
    let cfg = victory_core::Config::load()?;
    Ok(cfg.cache_subdir("shaders")?.with_file_name("pipelines"))
}

/// What the pipelines made here are made for (`known::fingerprint`'s translator
/// and driver, this program's path and the card), as 16 hex digits, and the
/// card's name. The driver keeps what is made here by program path and card:
/// made by another copy of this program, or on the other card of a PC with
/// two, a pipeline is not made for this one (v2026.11.27.8 made them all on an
/// RTX 5060 Ti while the runs played on the RTX 5070 beside it: black parts in
/// the picture where the 5070 had not made a pipeline yet).
fn fingerprint() -> (String, String) {
    let card = victory_shader::emit::host::hardware_adapter().map(|(_, name, _)| name).unwrap_or_default();
    let mut h = blake3::Hasher::new();
    h.update(known::fingerprint().as_bytes());
    h.update(program().as_bytes());
    h.update(card.as_bytes());
    (h.finalize().to_hex()[..16].to_owned(), card)
}

/// This program's path, lowercased: the driver keeps what it makes by it.
fn program() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// The names `warm-done.txt` (`text`) marks done under `marks`: lines
/// `<marks> <name>`. Lines of builds that marked by the title's key under a
/// fingerprint holding the translator are under other fingerprints.
fn done_names<'a>(text: &'a str, marks: &str) -> HashSet<&'a str> {
    text.lines().filter_map(|line| line.split_once(' ').filter(|(of, _)| *of == marks).map(|(_, name)| name)).collect()
}

/// The pipelines of `candidates` (numbers in the file) to make: those whose
/// name (`names`, parallel to `candidates`) is not in `done` (unless
/// `again`), each name once, and those with no name (made as before: one
/// that has no host pipeline is not marked, so a warm with other switches
/// still makes it). Also how many were done already and how many shared a
/// name with an earlier one.
fn to_make(candidates: &[usize], names: &[Option<String>], done: &HashSet<&str>, again: bool) -> (Vec<usize>, usize, usize) {
    let (mut seen, mut all, mut reused, mut twins) = (HashSet::new(), Vec::new(), 0, 0);
    for (&n, name) in candidates.iter().zip(names) {
        match name {
            Some(name) if !again && done.contains(name.as_str()) => reused += 1,
            Some(name) if !seen.insert(name.as_str()) => twins += 1,
            _ => all.push(n),
        }
    }
    (all, reused, twins)
}

/// The keys `warm-bad.txt` (`text`) holds against `fingerprint`: a pipeline
/// that ended a process stays out until the translator, the driver, this
/// program's path or the card changes, then it is tried again. Lines are
/// `<key> fp=<fingerprint> <why>` (the key first, as the older readers of the
/// journal take it), `<fingerprint> <key>` from builds that put it first, or
/// `<key> <why>` without one from builds before: those stay out whatever
/// the fingerprint. From TaynanGT's Vice-Tay#316, adapting BlueCatsz's
/// Belobug#294.
fn bad_keys<'a>(text: &'a str, fingerprint: &str) -> HashSet<&'a str> {
    let hex = |word: &str, len| word.len() == len && word.bytes().all(|b| b.is_ascii_hexdigit());
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let first = words.next()?;
            let second = words.next();
            let (key, recorded) = match second {
                Some(key) if hex(first, 16) && hex(key, 32) => (key, Some(first)),
                _ => (first, second.and_then(|word| word.strip_prefix("fp=")).filter(|fp| hex(fp, 16))),
            };
            (hex(key, 32) && recorded.is_none_or(|fp| fp.eq_ignore_ascii_case(fingerprint))).then_some(key)
        })
        .collect()
}

/// The fewest pipelines an earlier run's list must hold for `preload` to warm
/// only those (`VICTORY_PRELOAD_USED_MIN`). A run that reached the world
/// leaves 2,000 to 4,000; one that ended at the menu or crashed at the start
/// leaves a few, and warming only those left every other pipeline to be made
/// while playing (v2026.11.29.01 to .04: "1 to make" of 60,672, discussion
/// #3156).
const USED_LIST_MIN: usize = 1000;

/// Most passes of one warm over the pipelines a pass left unanswered.
const ROUNDS: usize = 5;

fn used_list_min() -> usize {
    std::env::var("VICTORY_PRELOAD_USED_MIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(USED_LIST_MIN)
}

fn used_list_has_pipelines(list: &str, at_least: usize) -> bool {
    list.lines().filter(|line| !line.trim().is_empty()).take(at_least.max(1)).count() >= at_least.max(1)
}

/// Whether an earlier run left enough pipelines for `preload` to select by
/// default ([`USED_LIST_MIN`]). A missing list is normal before the first
/// run; other read errors are not silently turned into an expensive
/// all-pipeline warm-up.
pub fn used_pipelines_recorded() -> Result<bool> {
    let file = folder()?.join("early-pipelines.txt");
    match std::fs::read_to_string(&file) {
        Ok(list) => Ok(used_list_has_pipelines(&list, used_list_min())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Precompiles all unique shaders from `known-shaders.bin` into the shader cache
/// in parallel, avoiding a full 100+ GB `.rpf` game-directory walk when `known-shaders.bin`
/// is already populated.
pub fn precompile_known_shaders(jobs: Option<usize>) -> Result<bool> {
    let dir = folder()?;
    let cfg = victory_core::Config::load()?;
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    let threads = jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let started = Instant::now();
    let Some((done, failed)) = known::precompile_known(&dir, threads, &|n| {
        println!("{n} shaders in the cache, {:.0} s", started.elapsed().as_secs_f64());
    }) else {
        return Ok(false);
    };
    println!(
        "{done} shaders in the cache, {failed} do not translate, {:.0} s",
        started.elapsed().as_secs_f64()
    );
    Ok(true)
}

fn warm_batch_size(used: bool) -> usize {
    if used { AT_ONCE_USED } else { AT_ONCE }
}

pub fn run(jobs: Option<usize>, limit: Option<usize>, again: bool, used: bool, waited: bool, these: Option<String>) -> Result<()> {
    let dir = folder()?;
    if let Some(these) = these {
        return make(&dir, &these);
    }
    let began = Instant::now();
    // (A first preload on a PC no run has written pipelines down on yet: none known.)
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    victory_hle::known_pipelines::use_translations(dir.with_file_name("shaders"));
    // `VICTORY_WARM_SHARED=0` reverts to per-exe-path marks; on by default for `--used`
    // so `warm-done.txt` and `host-pipelines.bin` stay valid across updates and
    // browser-renamed `victory (N).exe` downloads (full `--all` warm stays per-driver only
    // so 88k pipelines never bloat `host-pipelines.bin`).
    let shared = shared_on() && used;
    // The quarantine (`warm-bad.txt`) follows the translator and its settings, as before.
    let (fingerprint, card) = fingerprint();
    // The done marks are by name (`known::names`): what is in a pipeline, so
    // a change of the translator or of its settings makes again only the
    // pipelines whose translated code or root signature it changed. Old
    // marks (by title key) are under other fingerprints and count for nothing.
    let marks = mark_fingerprint(&known::made_for(), &program(), &card, shared);
    if shared_on() && !used {
        println!("VICTORY_WARM_SHARED applies to `warm --used` only: this warm keeps the driver's cache, as before");
    }
    let done_file = dir.join("warm-done.txt");
    let bad_file = dir.join("warm-bad.txt");
    let keys = known::keys(&dir);
    let listed = std::fs::read_to_string(&done_file).unwrap_or_default();
    // A shared mark means "stored in the library": without the library's file it is not trusted.
    let library_dir = library_folder(&dir, std::env::var_os("VICTORY_LIBRARY_DIR"));
    let library_there = has_library_file(&library_dir);
    if shared && !library_there {
        println!("VICTORY_WARM_SHARED: no {LIBRARY_FILE} in {}, earlier marks do not count", library_dir.display());
    }
    let done = if !shared || library_there { done_names(&listed, &marks) } else { HashSet::new() };
    // `--again` and `VICTORY_WARM_BAD=0`: those that ended a process are tried again too.
    let listed_bad = if again || std::env::var_os("VICTORY_WARM_BAD").is_some_and(|v| v == "0") {
        String::new()
    } else {
        std::fs::read_to_string(&bad_file).unwrap_or_default()
    };
    let bad = bad_keys(&listed_bad, &fingerprint);
    let early = std::fs::read_to_string(dir.join("early-pipelines.txt")).unwrap_or_default();
    let early: HashSet<&str> = early.lines().collect();
    let slow_text = std::fs::read_to_string(dir.join("slow-pipelines.txt")).unwrap_or_default();
    let slow: HashSet<&str> = slow_text.lines().filter_map(|l| l.split(' ').next()).filter(|k| !k.is_empty()).collect();
    // `--waited` (Neo #52): compute pipelines and passes over the screen, which
    // a run waits for, and no earlier run drew with (those are `--used`'s).
    let waiting = if waited { known::waited(&dir) } else { HashSet::new() };
    // Those earlier runs drew with first, the others in no order (by key).
    let mut candidates: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            !bad.contains(key)
                && (!used || early.contains(key) || slow.contains(key))
                && (!waited || (waiting.contains(key) && !early.contains(key)))
        })
        .collect();
    candidates.sort_by_key(|&n| (!early.contains(keys[n].as_str()), &keys[n]));
    if schedule::on() {
        // `VICTORY_PRELOAD_SCHEDULE=1`: within the early ones and within the rest, the pipelines
        // an earlier pass found slow go first, the longest first.
        let ms = schedule::recorded_ms(&slow_text);
        let split = candidates.partition_point(|&n| early.contains(keys[n].as_str()));
        let (head, tail) = candidates.split_at_mut(split);
        let (a, b) = (
            schedule::slow_first(head, |&n| ms.get(keys[n].as_str()).copied()),
            schedule::slow_first(tail, |&n| ms.get(keys[n].as_str()).copied()),
        );
        println!("VICTORY_PRELOAD_SCHEDULE: {a} early and {b} other pipelines of known time go first, longest first");
    }
    if waited {
        println!(
            "--waited: {} compute pipelines and passes over the screen known, {} candidates left after --used/bad filtering",
            waiting.len(),
            candidates.len()
        );
    }
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let is_amd = matches!(
        victory_hle::streamline::GpuCaps::detect().tier,
        victory_hle::streamline::GpuTier::AmdRx9000
            | victory_hle::streamline::GpuTier::AmdRx5000_7000
            | victory_hle::streamline::GpuTier::AmdRdna35
            | victory_hle::streamline::GpuTier::AmdRx500
    );
    let total_ram = victory_hle::streamline::ram_and_page_files().map(|(ram, _)| ram);
    let env_jobs = std::env::var("VICTORY_WARM_JOBS").ok().and_then(|v| v.trim().parse::<usize>().ok());
    let jobs = jobs
        .or(env_jobs)
        .unwrap_or_else(|| default_warm_jobs(cores, is_amd, total_ram))
        .max(1);
    let naming = Instant::now();
    let names = known::names(&dir, &candidates, jobs);
    let unnamed = names.iter().filter(|n| n.is_none()).count();
    let (mut all, reused, twins) = to_make(&candidates, &names, &done, again);
    all.truncate(limit.unwrap_or(usize::MAX));
    let names: std::collections::HashMap<usize, String> =
        candidates.iter().copied().zip(names).filter_map(|(n, name)| Some((n, name?))).collect();
    println!(
        "{} pipelines known, {} to warm, named in {:.1} s ({unnamed} have no host pipeline here); \
         {reused} made before by what is in them ({marks}, on {card}), {twins} the same as another, {} bad; {} to make, {jobs} processes",
        keys.len(),
        candidates.len(),
        naming.elapsed().as_secs_f64(),
        bad.len(),
        all.len()
    );
    let total = all.len();
    let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
    let done_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&done_file)?);
    // (Read back by the runs: these are made beside the others, not before.)
    let made = Mutex::new(Vec::<usize>::new());
    let slow_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(dir.join("slow-pipelines.txt"))?);
    let bad_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&bad_file)?);
    // Rounds: a pass leaves out the pipelines of a process that ended before it
    // answered for all of them (or never started), and the preload that comes
    // after made them (discussion #3217: "I had to run the precompilation 2-3
    // times"). Those go round again here, until every one is answered (made,
    // refused by the driver, or named in warm-bad.txt) or a round answers none.
    let mut todo = all;
    let batch = warm_batch_size(used);
    for round in 1..=ROUNDS {
        let chunks: Vec<&[usize]> = todo.chunks(batch).collect();
        let (next, slots) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let answered = Mutex::new(HashSet::<usize>::new());
        let saw_device_lost = AtomicBool::new(false);
        let threads = jobs.min(chunks.len());
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let slot = slots.fetch_add(1, Ordering::Relaxed);
                    // Parked here while paused or over the preload's limit (off unless
                    // VICTORY_PRELOAD_CONTROLS=1): no chunk is taken and no child started, so
                    // the silent-child watchdog has nothing to time.
                    while let Some(&chunk) = {
                        crate::preload_gate::wait_turn(slot, threads);
                        chunks.get(next.fetch_add(1, Ordering::Relaxed))
                    } {
                        let mut rest = chunk;
                        let mut start_retries = 0usize;
                        while !rest.is_empty() {
                            let outcome = child(rest, |n, ms, there| {
                                if ms >= SLOW_MS {
                                    let _ = writeln!(lock(&slow_out), "\n{} {ms:.0}", keys[n]);
                                }
                                lock(&answered).insert(n);
                                let mut state = lock(&state);
                                state.0.push(ms);
                                state.1 += usize::from(!there);
                                let count = state.0.len();
                                // (Every 200: the preload's window shows them as a bar.)
                                if count == 100 || count.is_multiple_of(200) {
                                    println!("{count} of {}, {:.0} s", total, began.elapsed().as_secs_f64());
                                    set_console_title(&format!(
                                        "VIctory-MA: Preloading shaders {count}/{total} ({:.0}s)...",
                                        began.elapsed().as_secs_f64()
                                    ));
                                }
                                drop(state);
                                // One with no host pipeline was left out (a
                                // pipeline the run's switches leave out, such as
                                // `CS_RaytracingResolve` without the structure
                                // builder) or refused: not done, so that a warm
                                // with other switches still makes it.
                                // Shared: marked once the library has it (`fill_library`).
                                if there && shared {
                                    lock(&made).push(n);
                                } else if there && let Some(name) = names.get(&n) {
                                    let _ = writeln!(lock(&done_out), "{marks} {name}");
                                }
                            });
                            if outcome.made > 0 {
                                start_retries = 0;
                            }
                            rest = &rest[outcome.made.min(rest.len())..];
                            match (outcome.ended, rest.split_first()) {
                                (Some(why), Some((&n, after))) => {
                                    if outcome.device_lost {
                                        saw_device_lost.store(true, Ordering::Relaxed);
                                        start_retries += 1;
                                        if start_retries <= WORKER_START_RETRIES {
                                            std::thread::sleep(Duration::from_millis(
                                                500 * start_retries as u64,
                                            ));
                                            continue;
                                        }
                                        println!("warm worker paused at pipeline {n}: host GPU device removed/resetting (will retry next round)");
                                        break;
                                    }
                                    if outcome.started != Some(n) {
                                        start_retries += 1;
                                        if start_retries <= WORKER_START_RETRIES {
                                            std::thread::sleep(Duration::from_millis(
                                                100 * start_retries as u64,
                                            ));
                                            continue;
                                        }
                                        println!("warm worker error before starting pipeline {n}: {why}");
                                        break;
                                    }
                                    // The one it was at.
                                    println!("pipeline {n} {}: {why}", keys[n]);
                                    let _ = writeln!(lock(&bad_out), "{} fp={fingerprint} {why}", keys[n]);
                                    lock(&answered).insert(n);
                                    lock(&state).2 += 1;
                                    start_retries = 0;
                                    rest = after;
                                }
                                _ => break,
                            }
                        }
                    }
                });
            }
        });
        let answered = answered.into_inner().unwrap_or_else(|e| e.into_inner());
        let before = todo.len();
        todo.retain(|n| !answered.contains(n));
        if todo.is_empty() {
            if round > 1 {
                println!("every pipeline to make answered after {round} rounds");
            }
            break;
        }
        if (todo.len() == before && !saw_device_lost.load(Ordering::Relaxed)) || round == ROUNDS {
            println!("{} pipelines were not made (their processes ended early); the next preload tries them again", todo.len());
            break;
        }
        if saw_device_lost.load(Ordering::Relaxed) {
            println!("host GPU device reset during warming; pausing 2 s before round {} of {ROUNDS} ({} remaining)", round + 1, todo.len());
            std::thread::sleep(Duration::from_secs(2));
        } else {
            println!("{} pipelines were not made (their processes ended early); making them again, round {} of {ROUNDS}", todo.len(), round + 1);
        }
    }
    let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    times.sort_by(f64::total_cmp);
    let at = |q: f64| times.get((times.len() as f64 * q) as usize).copied().unwrap_or(0.0);
    println!(
        "{} made in {:.0} s ({refused} have no host pipeline, {crashed} ended their process); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
        times.len(),
        began.elapsed().as_secs_f64(),
        at(0.5),
        at(0.9),
        at(0.99),
        times.last().copied().unwrap_or(0.0),
        times.iter().sum::<f64>() / 1e3
    );
    // Only after the workers are gone: this process is the library's one writer.
    if shared {
        let mut made = made.into_inner().unwrap_or_else(|e| e.into_inner());
        made.sort_unstable();
        if !made.is_empty() {
            fill_library(&dir, &names, &marks, &made, &done_out)?;
        }
    }
    set_console_title("VIctory-MA");
    if !todo.is_empty() {
        anyhow::bail!(
            "{} pipelines were not warmed (host GPU device removed or workers ended early); keeping progress so the next launch resumes",
            todo.len()
        );
    }
    Ok(())
}

/// The library's file in the pipelines folder (`pipeline/library.rs`).
const LIBRARY_FILE: &str = "host-pipelines.bin";

/// The folder that holds the library's file: `VICTORY_LIBRARY_DIR` when it names one (a
/// library shared by several cache folders, as proposed upstream in #1583), else the
/// pipelines folder. The done marks stay in the pipelines folder either way.
fn library_folder(pipelines: &Path, shared_dir: Option<std::ffi::OsString>) -> PathBuf {
    match shared_dir {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => pipelines.to_path_buf(),
    }
}

fn has_library_file(library_dir: &Path) -> bool {
    if library_dir.join(LIBRARY_FILE).is_file() {
        return true;
    }
    std::fs::read_dir(library_dir.join("adapters"))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.path().join(LIBRARY_FILE).is_file())
}

/// `VICTORY_WARM_SHARED=0` disables shared pipeline-library marks; on by default
/// so `warm` stores compiled pipelines in `host-pipelines.bin` and marks them done
/// independent of the `.exe` filename.
pub(crate) fn shared_on() -> bool {
    std::env::var_os("VICTORY_WARM_SHARED").is_none_or(|v| v != "0")
}

/// What a warm's done marks are made under. `shared`: the translator, driver and samplers
/// (`base`) and the card, not the program; the word keeps these marks apart from the ones
/// that mean only "the driver's cache has it". Otherwise as it always was, with the
/// program (lowercased path), since the driver keeps what it makes by program and card.
fn mark_fingerprint(base: &str, program: &str, card: &str, shared: bool) -> String {
    let mut h = blake3::Hasher::new();
    h.update(base.as_bytes());
    if shared {
        h.update(b"shared-library");
    } else {
        h.update(program.as_bytes());
    }
    h.update(card.as_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

/// Whether the progress line for `n` finished is due: the first one, then after two
/// seconds or a hundredth of `total` (at least one) since the last line printed, whichever
/// comes first. The preload's window reads these lines; every 250 or 500 pipelines left it
/// with no sign of life through the slow ones.
fn progress_due(n: usize, last_n: usize, total: usize, since_last: Duration) -> bool {
    n > last_n && (last_n == 0 || since_last >= Duration::from_secs(2) || n - last_n >= (total / 100).max(1))
}

/// Decides, across the library workers, when the next `N of M in the library` line is printed.
struct Throttle {
    began: Instant,
    total: usize,
    title: &'static str,
    /// The count and the time (ms since `began`) of the last line.
    last: Mutex<(usize, u64)>,
}

impl Throttle {
    fn new(began: Instant, total: usize, title: &'static str) -> Self {
        Self { began, total, title, last: Mutex::new((0, 0)) }
    }

    /// Prints the line for `n` if it is due.
    fn line(&self, n: usize) {
        let now = self.began.elapsed();
        let mut last = lock(&self.last);
        let since = now.saturating_sub(Duration::from_millis(last.1));
        if progress_due(n, last.0, self.total, since) {
            *last = (n, now.as_millis() as u64);
            drop(last);
            println!("{n} of {} in the library, {:.0} s", self.total, now.as_secs_f64());
            set_console_title(&format!(
                "VIctory-MA: {} {n}/{} ({:.0}s)...",
                self.title,
                self.total,
                now.as_secs_f64()
            ));
        }
    }
}

/// Makes the host pipelines of `made` (the workers' driver cache has them) in this process,
/// so that each is stored in the game's host pipeline library, and saves it. Each is marked
/// done after a save that has it, so an interrupted pass keeps its marks true.
fn fill_library(
    dir: &Path,
    names: &std::collections::HashMap<usize, String>,
    marks: &str,
    made: &[usize],
    done_out: &Mutex<std::fs::File>,
) -> Result<()> {
    /// Threads making at once (`VICTORY_WARM_LIBRARY_THREADS`, 1 to 16).
    const THREADS: usize = 8;
    /// Saved (and marked) again after this many pipelines (each save is the whole file).
    const SAVE_EVERY: usize = 1000;
    let began = Instant::now();
    let cfg = victory_core::Config::load()?;
    known::use_library(cfg.cache_subdir("shaders")?);
    let threads = std::env::var("VICTORY_WARM_LIBRARY_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(THREADS)
        .clamp(1, 16);
    let (count, stored) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let throttle = Throttle::new(began, made.len(), "Saving pipeline library");
    let pending = Mutex::new(Vec::<usize>::new());
    let flush = || {
        // Taken before the save: everything in the list was stored before it was put there.
        let taken = std::mem::take(&mut *lock(&pending));
        known::keep_library();
        let mut out = lock(done_out);
        for name in taken.iter().filter_map(|n| names.get(n)) {
            let _ = writeln!(out, "{marks} {name}");
        }
    };
    println!("host pipeline library: making {} pipelines on {threads} threads", made.len());
    std::thread::scope(|s| -> Result<()> {
        for t in 0..threads {
            let these: Vec<usize> = made.iter().copied().skip(t).step_by(threads).collect();
            let (count, stored, pending, flush, throttle) = (&count, &stored, &pending, &flush, &throttle);
            spawn_library_worker(s, t, move || {
                let mut last = None;
                known::make(dir, &these, |n, came| match came {
                    None => {
                        crate::preload_gate::wait_turn(t, threads);
                        last = Some(n);
                    }
                    Some((_, there)) => {
                        if there && last == Some(n) {
                            stored.fetch_add(1, Ordering::Relaxed);
                            lock(pending).push(n);
                        }
                        let c = count.fetch_add(1, Ordering::Relaxed) + 1;
                        throttle.line(c);
                        if c.is_multiple_of(SAVE_EVERY) {
                            flush();
                        }
                    }
                });
            })?;
        }
        Ok(())
    })?;
    flush();
    println!(
        "host pipeline library: {} of {} stored and marked, {:.0} s",
        stored.load(Ordering::Relaxed),
        made.len(),
        began.elapsed().as_secs_f64()
    );
    Ok(())
}

fn library_workers(jobs: Option<usize>, pipelines: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let total_ram = victory_hle::streamline::ram_and_page_files().map(|(ram, _)| ram);
    let requested = jobs.unwrap_or_else(|| default_library_workers(cores, total_ram));
    requested.max(1).min(pipelines)
}

/// Name of a thread building pipelines into the host library: matches
/// `victory_gpu::compilemem`'s `victory-pipelines-*` worker prefix so offline
/// `warm`/`preload` threads serialize patiently under the soft physical-memory
/// floor instead of timing out after 1 s with `E_OUTOFMEMORY` (`0x8007000E`)
/// and leaving pipelines out of `host-pipelines.bin`.
fn library_worker_name(index: usize) -> String {
    format!("victory-pipelines-warm-{index}")
}

fn spawn_library_worker<'scope, 'env>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    index: usize,
    work: impl FnOnce() + Send + 'scope,
) -> Result<()> {
    std::thread::Builder::new()
        .name(library_worker_name(index))
        .spawn_scoped(scope, work)
        .with_context(|| format!("spawning pipeline library worker {index}"))?;
    Ok(())
}

/// `VICTORY_PRELOAD_SAVE_EVERY=<seconds>` (default: off, saved once at the end): `into_library`
/// also saves the host pipeline library every that many seconds while it works, so a pass
/// stopped by Play now, Quit or a crash keeps what it made and the next start loads those
/// pipelines instead of making them again. Seconds, not a pipeline count: a save writes the
/// whole file (1 to 2 GB once warm) however few pipelines were added, so a time bounds the
/// writing, where a count would write the same file more often through the quick pipelines.
/// Anything that is not a whole number of seconds, and 0, is off; less than 30 is 30.
pub(crate) fn save_every_from(value: Option<&str>) -> Option<Duration> {
    const LEAST_S: u64 = 30;
    let s: u64 = value?.trim().parse().ok()?;
    (s > 0).then(|| Duration::from_secs(s.max(LEAST_S)))
}

/// Counts a library worker out when its thread ends, however it ends.
struct WorkerGone<'a>(&'a AtomicUsize);

impl Drop for WorkerGone<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Calls `save` every `every` while any worker is alive (`alive` > 0). The workers go on
/// adding while it writes (the library's own lock holds their stores for the seconds it
/// takes), and what a save leaves out the final one at the end takes.
fn save_in_chunks(alive: &AtomicUsize, every: Duration, mut save: impl FnMut()) {
    let tick = Duration::from_millis(500).min(every);
    let mut last = Instant::now();
    while alive.load(Ordering::Acquire) > 0 {
        std::thread::sleep(tick);
        if alive.load(Ordering::Acquire) > 0 && last.elapsed() >= every {
            save();
            last = Instant::now();
        }
    }
}

/// `victory preload`'s last step: the pipelines a run makes while it loads
/// (the early list) and those that take a second or more, made again in this
/// process and stored in the host pipeline library the runs load at their
/// start. `run` made them in processes of their own first, so the driver has
/// them and they come quickly; those that ended a process are left out. Not
/// all the known ones: one process holding the compiler's memory for 88,000
/// pipelines is what `AT_ONCE` keeps `run` from.
pub fn into_library(jobs: Option<usize>) -> Result<()> {
    let dir = folder()?;
    let cfg = victory_core::Config::load()?;
    known::use_library(cfg.cache_subdir("shaders")?);
    let keys = known::keys(&dir);
    let read = |file: &str| std::fs::read_to_string(dir.join(file)).unwrap_or_default();
    let (bad, early, slow, listed_done) = (
        read("warm-bad.txt"),
        read("early-pipelines.txt"),
        read("slow-pipelines.txt"),
        read("warm-done.txt"),
    );
    // As `run` took them: one that ended a process for another translator,
    // driver or card was tried again there.
    let (bad_fp, card) = fingerprint();
    let bad = bad_keys(&bad, &bad_fp);
    let marks = mark_fingerprint(&known::made_for(), &program(), &card, true);
    let library_dir = library_folder(&dir, std::env::var_os("VICTORY_LIBRARY_DIR"));
    let library_there = has_library_file(&library_dir);
    let done = if library_there && shared_on() {
        done_names(&listed_done, &marks)
    } else {
        HashSet::new()
    };
    let early: HashSet<&str> = early.lines().collect();
    let slow_text = slow.as_str();
    let slow: HashSet<&str> = slow_text.lines().filter_map(|l| l.split(' ').next()).filter(|k| !k.is_empty()).collect();
    let mut candidates: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            !bad.contains(key) && (early.contains(key) || slow.contains(key))
        })
        .collect();
    candidates.sort_by_key(|&n| (!early.contains(keys[n].as_str()), &keys[n]));
    let naming_threads = library_workers(jobs, candidates.len());
    let names_vec = if candidates.is_empty() {
        Vec::new()
    } else {
        known::names(&dir, &candidates, naming_threads)
    };
    let (mut all, _, _) = to_make(&candidates, &names_vec, &done, false);
    if all.is_empty() {
        println!("into the pipeline library: 0 pipelines (loading and slow ones)");
        println!("0 of 0 in the pipeline library in 0 s");
        return Ok(());
    }
    // `VICTORY_PRELOAD_SCHEDULE=1`: the longest recorded first, and chunks handed out as threads
    // free up, in place of the stripes below.
    let queue = schedule::on().then(|| {
        let ms = schedule::recorded_ms(slow_text);
        let known = schedule::slow_first(&mut all, |&n| ms.get(keys[n].as_str()).copied());
        println!("VICTORY_PRELOAD_SCHEDULE: {known} pipelines of known time first, longest first; chunks handed out as threads free up");
        schedule::Queue::new(schedule::chunks(all.len(), known, schedule::SLOW_CHUNK, schedule::REST_CHUNK))
    });
    let names: std::collections::HashMap<usize, String> =
        candidates.iter().copied().zip(names_vec).filter_map(|(n, name)| Some((n, name?))).collect();
    let threads = library_workers(jobs, all.len());
    set_console_title(&format!("VIctory-MA: Building pipeline library ({} pipelines)...", all.len()));
    println!("into the pipeline library: {} pipelines (loading and slow ones), {threads} threads", all.len());
    println!("opening the pipeline library");
    let began = Instant::now();
    let throttle = Throttle::new(began, all.len(), "Building pipeline library");
    let (count, made) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let built = Mutex::new(Vec::<usize>::new());
    let (alive, save_every) = (
        AtomicUsize::new(0),
        save_every_from(std::env::var("VICTORY_PRELOAD_SAVE_EVERY").ok().as_deref()),
    );
    std::thread::scope(|s| -> Result<()> {
        for t in 0..threads {
            let these: Vec<usize> = if queue.is_some() { Vec::new() } else { all.iter().copied().skip(t).step_by(threads).collect() };
            let (count, made, built, dir, alive, throttle, queue, all) =
                (&count, &made, &built, &dir, &alive, &throttle, &queue, &all);
            alive.fetch_add(1, Ordering::AcqRel);
            spawn_library_worker(s, t, move || {
                let _gone = WorkerGone(alive);
                let each = |n: usize, came: Option<(f64, bool)>| {
                    let Some((_, there)) = came else {
                        // Before the next pipeline (VICTORY_PRELOAD_CONTROLS=1 only).
                        crate::preload_gate::wait_turn(t, threads);
                        return;
                    };
                    if there {
                        made.fetch_add(1, Ordering::Relaxed);
                        lock(built).push(n);
                    }
                    let c = count.fetch_add(1, Ordering::Relaxed) + 1;
                    throttle.line(c);
                };
                match queue {
                    Some(queue) => {
                        while let Some(range) = queue.take() {
                            known::make(dir, &all[range], &each);
                        }
                    }
                    None => known::make(dir, &these, each),
                }
            })?;
        }
        if let Some(every) = save_every {
            let alive = &alive;
            std::thread::Builder::new()
                .name("victory-pipelines-save".into())
                .spawn_scoped(s, move || save_in_chunks(alive, every, known::keep_library))
                .context("spawning the library saver")?;
        }
        Ok(())
    })?;
    println!("saving the pipeline library");
    known::keep_library();
    if shared_on()
        && let Ok(mut done_out) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("warm-done.txt"))
    {
        for n in built.into_inner().unwrap_or_else(|e| e.into_inner()) {
            if let Some(name) = names.get(&n) {
                let _ = writeln!(done_out, "{marks} {name}");
            }
        }
    }
    set_console_title("VIctory-MA");
    println!(
        "{} of {} in the pipeline library in {:.0} s",
        made.load(Ordering::Relaxed),
        all.len(),
        began.elapsed().as_secs_f64()
    );
    Ok(())
}

fn set_console_title(title: &str) {
    unsafe extern "system" {
        fn SetConsoleTitleW(title: *const u16) -> i32;
    }
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string and `SetConsoleTitleW` reads it synchronously.
    unsafe {
        let _ = SetConsoleTitleW(wide.as_ptr());
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct ChildOutcome {
    made: usize,
    /// The pipeline the worker reported entering (`at <n>`) without finishing, if any.
    started: Option<usize>,
    /// True when the worker exited with [`DEVICE_LOST_EXIT`] because the host
    /// D3D12 device was unavailable or removed (`0x887A0005` / `0x887A0020`).
    device_lost: bool,
    ended: Option<String>,
}

/// Parses one stdout line from a warm worker (`at <n>` or `made <n> <ms> <0|1>`).
fn apply_worker_line(
    line: &str,
    started: &mut Option<usize>,
    made: &mut usize,
    each: &mut impl FnMut(usize, f64, bool),
) {
    let mut words = line.split(' ');
    match words.next() {
        Some("at") => {
            if let Some(Ok(n)) = words.next().map(str::parse) {
                *started = Some(n);
            }
        }
        Some("made") => {
            if let (Some(n), Some(ms), Some(there)) = (words.next(), words.next(), words.next())
                && let (Ok(n), Ok(ms)) = (n.parse(), ms.parse())
            {
                if *started == Some(n) {
                    *started = None;
                }
                *made += 1;
                each(n, ms, there == "1");
            }
        }
        _ => {}
    }
}

fn spawn_worker(arg: &str) -> std::io::Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    let mut last_err = None;
    for attempt in 0..=WORKER_START_RETRIES {
        #[cfg(windows)]
        let spawned = {
            use std::os::windows::process::CommandExt;
            const IDLE_PRIORITY_CLASS: u32 = 0x40;
            Command::new(&exe)
                .args(["warm", "--these", arg])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(IDLE_PRIORITY_CLASS)
                .spawn()
        };
        #[cfg(not(windows))]
        let spawned = Command::new(&exe)
            .args(["warm", "--these", arg])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(child) => return Ok(child),
            Err(err) => {
                last_err = Some(err);
                if attempt < WORKER_START_RETRIES {
                    std::thread::sleep(Duration::from_millis(100 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(last_err.expect("at least one spawn attempt"))
}

/// Has a process make `these`; how many it made, which pipeline it was inside
/// when it exited (if any), and how it ended if not well.
fn child(these: &[usize], mut each: impl FnMut(usize, f64, bool)) -> ChildOutcome {
    let list: Vec<String> = these.iter().map(usize::to_string).collect();
    let arg = list.join(",");
    let mut process = match spawn_worker(&arg) {
        Ok(p) => p,
        Err(e) => {
            return ChildOutcome {
                made: 0,
                started: None,
                device_lost: false,
                ended: Some(format!("could not start worker: {e}")),
            };
        }
    };
    let Some(out) = process.stdout.take() else {
        let _ = process.kill();
        let _ = process.wait();
        return ChildOutcome {
            made: 0,
            started: None,
            device_lost: false,
            ended: Some("worker stdout unavailable".to_owned()),
        };
    };
    let process = Mutex::new(process);
    let state = Mutex::new((Instant::now(), false));
    let done_cv = Condvar::new();
    let hung = AtomicBool::new(false);
    let mut made = 0;
    let mut started = None;
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut guard = lock(&state);
            while !guard.1 {
                let elapsed = guard.0.elapsed();
                if elapsed >= LONGEST {
                    hung.store(true, Ordering::Relaxed);
                    let _ = lock(&process).kill();
                    return;
                }
                let wait = LONGEST.saturating_sub(elapsed);
                let (next, _) = done_cv.wait_timeout(guard, wait).unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
        });
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            lock(&state).0 = Instant::now();
            apply_worker_line(&line, &mut started, &mut made, &mut each);
        }
        let mut guard = lock(&state);
        guard.1 = true;
        done_cv.notify_all();
        drop(guard);
    });
    let status = lock(&process).wait();
    let well = status.as_ref().is_ok_and(|s| s.success());
    if well {
        return ChildOutcome {
            made: these.len(),
            started: None,
            device_lost: false,
            ended: None,
        };
    }
    let device_lost = status.as_ref().is_ok_and(|s| s.code() == Some(DEVICE_LOST_EXIT));
    let why = if hung.load(Ordering::Relaxed) {
        format!("hung for {} s", LONGEST.as_secs())
    } else if device_lost {
        "host D3D12 device unavailable or removed".to_owned()
    } else {
        status.map_or_else(|e| e.to_string(), |s| format!("{s}"))
    };
    ChildOutcome {
        made,
        started,
        device_lost,
        ended: Some(why),
    }
}

/// What such a process does.
fn make(dir: &Path, these: &str) -> Result<()> {
    let these: Vec<usize> = these.split(',').map(|n| n.parse().context("--these")).collect::<Result<_>>()?;
    let cfg = victory_core::Config::load()?;
    // Open `host-pipelines.bin` read-only in the child worker so pipelines whose
    // emitted DXIL bytecode is unchanged hit `Load*Pipeline` in ~0.2 ms instead
    // of recompiling in the driver. The child exits without saving; `fill_library`
    // in the parent writes any newly compiled pipelines.
    victory_hle::known_pipelines::use_library(cfg.cache_subdir("shaders")?);
    if !known::host_device_healthy() {
        std::process::exit(DEVICE_LOST_EXIT);
    }
    let mut out = std::io::stdout();
    known::make(dir, &these, |n, came| {
        if matches!(came, Some((_, false))) && !known::host_device_healthy() {
            let _ = out.flush();
            std::process::exit(DEVICE_LOST_EXIT);
        }
        let told = match came {
            None => writeln!(out, "at {n}"),
            Some((ms, there)) => writeln!(out, "made {n} {ms:.2} {}", u8::from(there)),
        };
        if told.and_then(|()| out.flush()).is_err() {
            // Whoever asked is gone.
            std::process::exit(1);
        }
    });
    // Without what a run's end does (nothing to save, the host's threads).
    let _ = out.flush();
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_progress_line_is_due_by_time_or_by_a_hundredth_whichever_comes_first() {
        use super::progress_due as due;
        let (quick, slow) = (Duration::from_millis(100), Duration::from_secs(2));
        // the first one at once
        assert!(due(1, 0, 5000, Duration::ZERO));
        // nothing new: nothing to say
        assert!(!due(10, 10, 5000, slow));
        // 5000 pipelines: a hundredth is 50
        assert!(!due(59, 10, 5000, quick));
        assert!(due(60, 10, 5000, quick));
        // or two seconds, even for one pipeline
        assert!(!due(11, 10, 5000, Duration::from_millis(1999)));
        assert!(due(11, 10, 5000, slow));
        // a short list: every pipeline
        assert!(due(4, 3, 40, Duration::ZERO));
    }

    #[test]
    fn library_workers_use_the_pipeline_worker_thread_name_prefix() {
        assert_eq!(library_worker_name(0), "victory-pipelines-warm-0");
        assert!(library_worker_name(7).starts_with("victory-pipelines-"));
        let seen = Mutex::new(Vec::new());
        std::thread::scope(|s| -> Result<()> {
            for t in 0..2 {
                let seen = &seen;
                spawn_library_worker(s, t, move || {
                    lock(seen).push(std::thread::current().name().unwrap_or_default().to_owned());
                })?;
            }
            Ok(())
        })
        .unwrap();
        let mut names = seen.into_inner().unwrap();
        names.sort();
        assert_eq!(names, ["victory-pipelines-warm-0", "victory-pipelines-warm-1"]);
    }

    #[test]
    fn save_every_is_off_unless_seconds() {
        use super::save_every_from as f;
        assert_eq!(f(None), None);
        assert_eq!(f(Some("")), None);
        assert_eq!(f(Some("0")), None);
        assert_eq!(f(Some("soon")), None);
        assert_eq!(f(Some("-5")), None);
        assert_eq!(f(Some(" 120 ")), Some(Duration::from_secs(120)));
        assert_eq!(f(Some("5")), Some(Duration::from_secs(30)));
    }

    #[test]
    fn chunk_saver_saves_while_workers_live_and_stops_after() {
        let alive = AtomicUsize::new(1);
        let saves = AtomicUsize::new(0);
        std::thread::scope(|s| {
            s.spawn(|| super::save_in_chunks(&alive, Duration::from_millis(20), || {
                saves.fetch_add(1, Ordering::Relaxed);
            }));
            std::thread::sleep(Duration::from_millis(300));
            alive.store(0, Ordering::Release);
        });
        assert!(saves.load(Ordering::Relaxed) >= 2);
        let none = AtomicUsize::new(0);
        super::save_in_chunks(&none, Duration::from_millis(1), || panic!("no workers, no save"));
    }

    #[test]
    fn warm_jobs_cap_amd_devices_and_low_ram_systems() {
        const GB: u64 = 1 << 30;
        // High-RAM NVIDIA keeps 2/3 logical cores.
        assert_eq!(default_warm_jobs(28, false, Some(64 * GB)), 18);
        // AMD Radeon caps simultaneous child D3D12 device processes to avoid 0x887A0020 resets.
        assert_eq!(default_warm_jobs(28, true, Some(64 * GB)), AMD_DEFAULT_WARM_JOBS);
        // 16 GB RAM caps both child processes (3) and library threads (4) to avoid swap storms.
        assert_eq!(default_warm_jobs(16, false, Some(16 * GB)), 3);
        assert_eq!(default_warm_jobs(16, true, Some(16 * GB)), 3);
        assert_eq!(default_warm_jobs(16, false, Some(24 * GB)), 6);
        assert_eq!(default_library_workers(16, Some(16 * GB)), 4);
        assert_eq!(default_library_workers(28, Some(64 * GB)), 18);
    }

    /// A pipeline that ended a process stays out under the fingerprint it did
    /// so under, and is tried again under another; lines without one stay out
    /// whatever the fingerprint, and those with the fingerprint first are read.
    #[test]
    fn the_quarantine_follows_the_fingerprint_and_keeps_older_lines() {
        let [current, stale, legacy, first] = ['1', '2', '3', '4'].map(|c| c.to_string().repeat(32));
        let fp = "1234567890abcdef";
        let other = "ffffffffffffffff";
        let listed = format!(
            "# not a key\n\n{current} fp={fp} timed out\n{stale} fp={other} ended the process\n{legacy} timed out\n{fp} {first}\n"
        );
        assert_eq!(bad_keys(&listed, fp), HashSet::from([current.as_str(), legacy.as_str(), first.as_str()]));
        assert_eq!(bad_keys(&listed, other), HashSet::from([stale.as_str(), legacy.as_str()]));
        // A fingerprint is compared without case; a word that is not one is a reason.
        assert!(bad_keys(&format!("{current} fp=1234567890ABCDEF x"), fp).contains(current.as_str()));
        assert!(bad_keys(&format!("{current} fp=nothex x"), other).contains(current.as_str()));
    }

    #[test]
    fn library_workers_each_have_a_pipeline() {
        assert_eq!(library_workers(Some(64), 0), 0);
        assert_eq!(library_workers(Some(64), 3), 3);
        assert_eq!(library_workers(Some(2), 9), 2);
        assert_eq!(library_workers(Some(0), 1), 1);
    }

    #[test]
    fn used_list_ignores_empty_lines() {
        assert!(!super::used_list_has_pipelines("", 1));
        assert!(!super::used_list_has_pipelines("  \n\t\n", 1));
        assert!(super::used_list_has_pipelines("0123456789abcdef\n", 1));
        assert!(super::used_list_has_pipelines("\n  \n0123456789abcdef", 1));
    }

    #[test]
    fn a_short_used_list_does_not_replace_the_full_warm_up() {
        let line = "0123456789abcdef\n";
        assert!(!super::used_list_has_pipelines(line, super::USED_LIST_MIN));
        assert!(!super::used_list_has_pipelines(&line.repeat(super::USED_LIST_MIN - 1), super::USED_LIST_MIN));
        assert!(super::used_list_has_pipelines(&line.repeat(super::USED_LIST_MIN), super::USED_LIST_MIN));
    }

    use std::path::Path;

    #[test]
    fn library_folder_follows_a_shared_folder_when_named() {
        let here = Path::new("pipelines");
        assert_eq!(library_folder(here, None), here);
        assert_eq!(library_folder(here, Some("".into())), here);
        assert_eq!(library_folder(here, Some("shared".into())), Path::new("shared"));
    }

    #[test]
    fn shared_mark_ignores_the_program() {
        let a = mark_fingerprint("base", r"e:\a\target\diag\victory.exe", "card", true);
        let b = mark_fingerprint("base", r"e:\b\target\diag\victory.exe", "card", true);
        assert_eq!(a, b);
    }

    #[test]
    fn shared_mark_follows_translator_driver_and_card() {
        let a = mark_fingerprint("base", "p", "card", true);
        assert_ne!(a, mark_fingerprint("base2", "p", "card", true), "translator, driver, samplers");
        assert_ne!(a, mark_fingerprint("base", "p", "card2", true), "card");
    }

    #[test]
    fn default_mark_keeps_the_program_and_its_old_value() {
        let a = mark_fingerprint("base", r"e:\a\victory.exe", "card", false);
        assert_ne!(a, mark_fingerprint("base", r"e:\b\victory.exe", "card", false));
        // The value as it was made before VICTORY_WARM_SHARED existed.
        let mut h = blake3::Hasher::new();
        h.update(b"base");
        h.update(r"e:\a\victory.exe".as_bytes());
        h.update(b"card");
        assert_eq!(a, h.finalize().to_hex()[..16].to_owned());
    }

    #[test]
    fn shared_and_default_marks_differ() {
        assert_ne!(mark_fingerprint("base", "p", "card", true), mark_fingerprint("base", "p", "card", false));
    }

    #[test]
    fn used_warm_batches_larger_and_shared_defaults_on() {
        assert!(warm_batch_size(true) > warm_batch_size(false));
        if std::env::var_os("VICTORY_WARM_SHARED").is_none() {
            assert!(shared_on());
        }
    }

    /// Done marks are read by name under this warm's fingerprint only: those of
    /// builds that marked title keys under a fingerprint holding the
    /// translator, and those of another driver, program or card, do not count.
    #[test]
    fn done_marks_are_read_by_name_under_their_fingerprint() {
        let name_a = "a".repeat(32);
        let name_b = "b".repeat(32);
        let text = format!("1111111111111111 {name_a}\n2222222222222222 {name_b}\n\nfffffffffffffff {name_b}\n");
        assert_eq!(done_names(&text, "1111111111111111"), HashSet::from([name_a.as_str()]));
        assert!(done_names(&text, "3333333333333333").is_empty());
    }

    fn name(c: char) -> Option<String> {
        Some(c.to_string().repeat(32))
    }

    /// A pipeline whose name (what is in it) was made before is not made again;
    /// one whose translated code changed has another name and is made; the
    /// same name twice is made once; one with no name is made, as before.
    #[test]
    fn only_pipelines_whose_contents_changed_are_made_again() {
        let made_before = name('a').unwrap();
        let done = HashSet::from([made_before.as_str()]);
        // 10: unchanged; 11: its code changed (a new name); 12: the same as 11;
        // 13: no host pipeline here; 14: unchanged as 10.
        let candidates = [10, 11, 12, 13, 14];
        let names = [name('a'), name('c'), name('c'), None, name('a')];
        let (all, reused, twins) = to_make(&candidates, &names, &done, false);
        assert_eq!((all, reused, twins), (vec![11, 13], 2, 1));
        // `--again`: every name once, done or not.
        let (all, reused, twins) = to_make(&candidates, &names, &done, true);
        assert_eq!((all, reused, twins), (vec![10, 11, 13], 0, 2));
        // Nothing marked (another driver, program or card): all made, each name once.
        let (all, ..) = to_make(&candidates, &names, &HashSet::new(), false);
        assert_eq!(all, vec![10, 11, 13]);
    }

    /// The marks' fingerprint holds no translator: `known::made_for` hashes the
    /// driver and the samplers' order only, and the mark adds the program and
    /// the card. Two settings of the translator give one fingerprint, so their
    /// pipelines with the same contents share their marks.
    #[test]
    fn marks_by_name_follow_program_card_and_driver_only() {
        let a = mark_fingerprint("driver+samplers", "p", "card", false);
        assert_eq!(a, mark_fingerprint("driver+samplers", "p", "card", false));
        assert_ne!(a, mark_fingerprint("driver2+samplers", "p", "card", false));
        assert_ne!(a, mark_fingerprint("driver+samplers", "p2", "card", false));
        assert_ne!(a, mark_fingerprint("driver+samplers", "p", "card2", false));
    }

    #[test]
    fn worker_lines_track_started_pipeline_separately_from_unstarted_exits() {
        let mut started = None;
        let mut made = 0;
        let mut seen = Vec::new();

        // Worker dies before printing `at <n>`: nothing is blamed.
        assert_eq!(started, None);
        assert_eq!(made, 0);

        // Worker starts pipeline 10 and finishes it: `started` clears again.
        apply_worker_line("at 10", &mut started, &mut made, &mut |n, ms, there| seen.push((n, ms, there)));
        assert_eq!(started, Some(10));
        apply_worker_line("made 10 12.50 1", &mut started, &mut made, &mut |n, ms, there| seen.push((n, ms, there)));
        assert_eq!(started, None);
        assert_eq!(made, 1);
        assert_eq!(seen, vec![(10, 12.5, true)]);

        // Worker enters pipeline 11 and dies before `made`: 11 is blamed.
        apply_worker_line("at 11", &mut started, &mut made, &mut |n, ms, there| seen.push((n, ms, there)));
        assert_eq!(started, Some(11));
        assert_eq!(made, 1);
    }
}

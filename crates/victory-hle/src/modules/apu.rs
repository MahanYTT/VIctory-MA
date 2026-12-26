//! The console's audio decoder (`xapu.dll`): Opus packets in, float PCM out.
//!
//! A title connects once for one kind of processing, gets a block of memory
//! for its packets and output, and then queues per-stream commands
//! (activate, process, reset, deactivate) and dequeues one result per
//! command. Workers decode streams in parallel, but results are dequeued
//! in submission order.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::Layout;
use std::cell::{RefCell, UnsafeCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use opus_pure::OpusDecoder;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

pub(super) mod workers;
use workers::{Pool, Workers};

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
const QUEUE_FULL: HRESULT = 0x8AC8_1000_u32 as i32;
/// No result yet, which titles poll for.
pub(crate) const PENDING_RESULTS: HRESULT = 0x8AC8_1001_u32 as i32;
const INVALID_COMMAND: HRESULT = 0x8AC8_1002_u32 as i32;
const INVALID_STREAM: HRESULT = 0x8AC8_1003_u32 as i32;
const ALREADY_ACTIVE: HRESULT = 0x8AC8_1005_u32 as i32;
const BAD_PACKET: HRESULT = 0x8AC8_1008_u32 as i32;

/// Processing kinds; only plain decoding is implemented.
const DECODE_OPUS: u32 = 1;

const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const NOTIFY: u32 = 4;
const RESET: u32 = 5;

/// Command option: signal the connection's event when the result is ready.
const SIGNAL: u32 = 1;
/// Connect options.
const DEINTERLEAVED_OUTPUT: u32 = 4;
const RESULT_EVENT: u32 = 8;

/// The longest Opus packet duration at 48 kHz (120 ms).
const MAX_FRAMES: usize = 5760;

#[repr(C)]
pub struct ConnectInput {
    process: u32,
    streams: u32,
    commands_per_stream: u32,
    memory: u32,
    frames_per_output: u32,
    options: u32,
}

#[repr(C)]
pub struct ConnectOutput {
    memory: *mut c_void,
    result_event: HANDLE,
}

/// What every command starts with, and what its result echoes.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct CommandId {
    kind: u32,
    stream: u32,
    sequence: u32,
    options: u32,
    context: u64,
}

#[repr(C, packed)]
struct Activate {
    id: CommandId,
    channels: u32,
    init_length: u32,
    init: *const c_void,
    start_pitch: f32,
    processing_length: u32,
    processing: *mut c_void,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Process {
    id: CommandId,
    pitch_ramp: f32,
    target_pitch: f32,
    first_frame: u32,
    frame_count: u32,
    input_length: u32,
    input: *const u8,
    output_length: u32,
    output: *mut u8,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ApuResult {
    id: CommandId,
    state: u32,
    state_data: u64,
    usec: u64,
    error: HRESULT,
    frames: u32,
    output_length: u32,
    output: *mut u8,
    pitch: f32,
    input_length: u32,
    input: *const u8,
}

// SAFETY: the raw pointers are title addresses carried through, never
// dereferenced after the result is made.
unsafe impl Send for ApuResult {}

pub struct Connection {
    memory: *mut u8,
    layout: Layout,
    per_stream: u32,
    asynchronous: bool,
    shared: Arc<Shared>,
    state: Mutex<State>,
}

enum Decoder {
    Lib(victory_opus::Decoder),
    Pure(OpusDecoder),
}

/// Whether `libopus 1.5.2` is used for Opus decoding (default ON;
/// set `VICTORY_OPUS=pure` to fall back to `opus-pure`).
fn use_libopus() -> bool {
    static USE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE.get_or_init(|| {
        let on = !matches!(
            std::env::var("VICTORY_OPUS").as_deref().map(str::trim),
            Ok("pure") | Ok("opus-pure") | Ok("0")
        );
        if on {
            tracing::info!("audio decoder: Opus packets decoded with libopus 1.5.2 (set VICTORY_OPUS=pure for opus-pure)");
        }
        on
    })
}

impl Decoder {
    fn new(rate: u32, channels: usize) -> Result<Self, String> {
        if use_libopus() {
            victory_opus::Decoder::new(rate, channels)
                .map(Self::Lib)
                .map_err(|e| format!("libopus {}", e.0))
        } else {
            OpusDecoder::new(rate as i32, channels)
                .map(Self::Pure)
                .map_err(|e| format!("{e:?}"))
        }
    }

    fn channels(&self) -> usize {
        match self {
            Self::Lib(d) => d.channels(),
            Self::Pure(d) => d.channels(),
        }
    }

    fn reset_state(&mut self) {
        match self {
            Self::Lib(d) => {
                let _ = d.reset_state();
            }
            Self::Pure(d) => {
                let _ = d.reset_state();
            }
        }
    }

    fn decode(&mut self, packet: &[u8], max_frames: usize, pcm: &mut [f32]) -> Result<usize, String> {
        match self {
            Self::Lib(d) => d
                .decode(packet, max_frames, pcm)
                .map_err(|e| format!("libopus {}", e.0)),
            Self::Pure(d) => d
                .decode(packet, max_frames, pcm)
                .map_err(|e| format!("{e:?}")),
        }
    }
}

/// `VICTORY_APU_PCM_CACHE` (default on; `0` disables): bounded 32 MiB PCM cache
/// for repeated short Opus SFX clips (footsteps, UI clicks, ambient drops).
const PCM_CACHE_SHARDS: usize = 16;
const PCM_CACHE_BUDGET: usize = 32 << 20;
const PCM_CACHE_MAX_ENTRIES_PER_SHARD: usize = 4096;
/// Maximum packets per stream tracked as a short clip (~1.28 s at 20 ms/packet).
/// Longer streams (music, dialogue) transition to live decoding with zero cache overhead.
const MAX_CLIP_PACKETS: u32 = 64;
const MAX_CACHED_PACKET_BYTES: usize = 1276;
const MAX_CACHED_FRAMES: usize = 2880;

fn pcm_cache_flag(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .is_none_or(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

fn pcm_cache_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = pcm_cache_flag(std::env::var("VICTORY_APU_PCM_CACHE").ok().as_deref());
        tracing::info!(
            on,
            budget_mb = PCM_CACHE_BUDGET >> 20,
            "audio decoder: short-clip Opus PCM cache (VICTORY_APU_PCM_CACHE)"
        );
        on
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PcmKey {
    channels: u8,
    /// Rolling `blake3(prev_hash || packet_bytes)` from a freshly activated or
    /// reset stream so cached PCM is always bit-identical to stateful Opus decoding.
    chain_hash: [u8; 32],
}

fn chain_hash(prev: &[u8; 32], packet: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(prev);
    hasher.update(&(packet.len() as u32).to_le_bytes());
    hasher.update(packet);
    *hasher.finalize().as_bytes()
}

/// Identity hasher for BLAKE3-keyed [`PcmKey`]: reads `chain_hash[1..9]`
/// (orthogonal to the 4-bit shard index `chain_hash[0] & 15`) and mixes in
/// `channels`, avoiding redundant SipHash-1-3 over an existing BLAKE3 digest.
#[derive(Default)]
struct PcmKeyHasher(u64);

impl std::hash::Hasher for PcmKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() == 32 {
            let h = u64::from_ne_bytes(bytes[1..9].try_into().unwrap());
            self.0 ^= h;
        } else {
            for &b in bytes {
                self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            }
        }
    }
}

#[derive(Default)]
struct PcmShard {
    used: usize,
    order: VecDeque<PcmKey>,
    entries: HashMap<PcmKey, (Arc<[f32]>, bool), std::hash::BuildHasherDefault<PcmKeyHasher>>,
}

impl PcmShard {
    fn get(&mut self, key: &PcmKey) -> Option<Arc<[f32]>> {
        let (pcm, referenced) = self.entries.get_mut(key)?;
        *referenced = true;
        Some(Arc::clone(pcm))
    }

    fn insert(&mut self, key: PcmKey, pcm: Arc<[f32]>, budget: usize) {
        use std::collections::hash_map::Entry;
        let cost = std::mem::size_of_val::<[f32]>(&pcm);
        if cost == 0 || cost > budget || self.entries.contains_key(&key) {
            return;
        }
        while self.used + cost > budget || self.order.len() >= PCM_CACHE_MAX_ENTRIES_PER_SHARD {
            let Some(old) = self.order.pop_front() else {
                return;
            };
            if let Entry::Occupied(mut occ) = self.entries.entry(old) {
                if std::mem::take(&mut occ.get_mut().1) {
                    self.order.push_back(old);
                    continue;
                }
                let (evicted, _) = occ.remove();
                self.used = self.used.saturating_sub(std::mem::size_of_val::<[f32]>(&evicted));
            }
        }
        self.order.push_back(key);
        self.used += cost;
        self.entries.insert(key, (pcm, false));
    }
}

struct PcmCache {
    shards: [Mutex<PcmShard>; PCM_CACHE_SHARDS],
    shard_budget: usize,
}

impl PcmCache {
    fn with_budget(total_bytes: usize) -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::default()),
            shard_budget: total_bytes / PCM_CACHE_SHARDS,
        }
    }

    fn shard(&self, key: &PcmKey) -> &Mutex<PcmShard> {
        let idx = (key.chain_hash[0] as usize) & (PCM_CACHE_SHARDS - 1);
        &self.shards[idx]
    }

    fn get(&self, key: &PcmKey) -> Option<Arc<[f32]>> {
        self.shard(key)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
    }

    fn insert(&self, key: PcmKey, pcm: Arc<[f32]>) {
        if self.shard_budget == 0 {
            return;
        }
        self.shard(&key)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, pcm, self.shard_budget);
    }
}

fn pcm_cache() -> &'static PcmCache {
    static CACHE: OnceLock<PcmCache> = OnceLock::new();
    CACHE.get_or_init(|| PcmCache::with_budget(PCM_CACHE_BUDGET))
}

struct Stream {
    decoder: Decoder,
    prefix_hash: [u8; 32],
    packet_index: u32,
    /// Flat zero-alloc arena of raw packets served from the PCM cache since the
    /// decoder last ran. Replayed lazily only if a later packet in this same
    /// stream misses cache.
    deferred_bytes: Vec<u8>,
    deferred_lens: Vec<u32>,
    live: bool,
}

impl Stream {
    fn new(decoder: Decoder, cache_enabled: bool) -> Self {
        Self {
            decoder,
            prefix_hash: [0u8; 32],
            packet_index: 0,
            deferred_bytes: Vec::new(),
            deferred_lens: Vec::new(),
            live: !cache_enabled,
        }
    }

    fn reset(&mut self, cache_enabled: bool) {
        self.decoder.reset_state();
        self.prefix_hash = [0u8; 32];
        self.packet_index = 0;
        self.deferred_bytes.clear();
        self.deferred_lens.clear();
        self.live = !cache_enabled;
    }

    #[inline]
    fn push_deferred(&mut self, packet: &[u8]) {
        self.deferred_bytes.extend_from_slice(packet);
        self.deferred_lens.push(packet.len() as u32);
    }

    #[inline]
    fn clear_deferred(&mut self) {
        self.deferred_bytes.clear();
        self.deferred_lens.clear();
    }

    fn replay_deferred(&mut self, pcm: &mut [f32]) -> Result<(), String> {
        let mut off = 0usize;
        let mut res = Ok(());
        for len in self.deferred_lens.drain(..) {
            let end = off + len as usize;
            if res.is_ok()
                && let Err(e) = self.decoder.decode(&self.deferred_bytes[off..end], MAX_FRAMES, pcm)
            {
                res = Err(e);
            }
            off = end;
        }
        self.deferred_bytes.clear();
        res
    }
}

struct Shared {
    event: usize,
    options: u32,
    streams: Vec<Mutex<Option<Stream>>>,
    spare: Mutex<Vec<Stream>>,
    /// Commands queued and not yet run: disconnecting waits for them.
    in_flight: AtomicU32,
    /// Signalled results done and not yet dequeued (upstream `#3858`).
    owed: AtomicU32,
}

struct State {
    /// Results not yet dequeued, per stream.
    queued: Vec<u32>,
    results: VecDeque<Arc<Slot>>,
    free_slots: Vec<Arc<Slot>>,
    commands: u32,
    dequeued: u32,
}

struct Slot {
    signal: bool,
    done: AtomicBool,
    result: UnsafeCell<ApuResult>,
}

// SAFETY: enqueue initializes a fresh (or uniquely owned `Arc::get_mut`
// recycled) slot and gives exactly one non-Clone Job to run (inline fallback
// only receives an unsent job). Only that job accesses result until it
// publishes done with Release, including on decode failure or caught panic.
// The queue reads only after an Acquire of true and pops once under the state
// lock. Slots are only recycled once `Arc::get_mut` proves unique ownership.
unsafe impl Sync for Slot {}

impl Slot {
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

enum Command {
    Activate { channels: u32 },
    Deactivate,
    Reset,
    Notify,
    Process(Process),
}

struct Job {
    shared: Arc<Shared>,
    stream: usize,
    signal: bool,
    wake_owed: bool,
    command: Command,
    slot: Arc<Slot>,
}

// SAFETY: `Process` carries title buffer addresses in connection memory, which
// lives until disconnect drains `shared.in_flight` to zero.
unsafe impl Send for Job {}

/// `VICTORY_AUDIO_ASYNC` (default on): run Opus decode and DSP convolution
/// (`dsp.rs`) on dedicated high-priority threads off the title's audio thread.
pub(crate) fn asynchronous() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !cfg!(test) && std::env::var("VICTORY_AUDIO_ASYNC").map_or(true, |v| v.trim() != "0");
        tracing::info!(on, "audio: Opus decode and DSP convolution on dedicated threads (VICTORY_AUDIO_ASYNC)");
        on
    })
}

fn workers() -> &'static Workers<Job> {
    static WORKERS: OnceLock<Workers<Job>> = OnceLock::new();
    WORKERS.get_or_init(|| Workers::new(Pool::Apu, run))
}

thread_local! {
    static PCM: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
}

fn run(job: Job) {
    let Job { shared, stream, signal, wake_owed, command, slot } = job;
    // SAFETY: this job owns the unpublished result (see Slot).
    let before = unsafe { slot.result.get().read() };
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute(&shared, stream, command, before)
    }));
    let result = ran.unwrap_or_else(|_| {
        tracing::error!(stream, "audio decoder: a command panicked; stream deactivated");
        *shared.streams[stream].lock().unwrap_or_else(|e| e.into_inner()) = None;
        ApuResult { error: E_FAIL, ..before }
    });
    // SAFETY: final access by the sole producer, before publishing done.
    unsafe { slot.result.get().write(result) };
    if signal {
        shared.owed.fetch_add(1, Ordering::AcqRel);
    }
    slot.done.store(true, Ordering::Release);
    if shared.event != 0 && (signal || (wake_owed && shared.owed.load(Ordering::Acquire) != 0)) {
        // SAFETY: our event, closed only once `in_flight` reaches zero.
        unsafe { SetEvent(shared.event as HANDLE) };
    }
    shared.in_flight.fetch_sub(1, Ordering::AcqRel);
}

fn execute(shared: &Shared, stream: usize, command: Command, before: ApuResult) -> ApuResult {
    let mut result = before;
    let mut slot = shared.streams[stream].lock().unwrap_or_else(|e| e.into_inner());
    let cache_on = pcm_cache_enabled();
    match command {
        Command::Activate { channels } => {
            tracing::trace!(stream, channels, "Opus stream: activated");
            result.error = if slot.is_some() {
                ALREADY_ACTIVE
            } else {
                let reused = {
                    let mut spare = shared.spare.lock().unwrap_or_else(|e| e.into_inner());
                    spare
                        .iter()
                        .rposition(|s| s.decoder.channels() == channels as usize)
                        .map(|at| spare.swap_remove(at))
                };
                if let Some(mut s) = reused {
                    s.reset(cache_on);
                    *slot = Some(s);
                    S_OK
                } else {
                    match Decoder::new(48_000, channels as usize) {
                        Ok(d) if (1..=2).contains(&channels) => {
                            *slot = Some(Stream::new(d, cache_on));
                            S_OK
                        }
                        _ => {
                            odd("Opus stream: activation refused", stream, format_args!("channels={channels}"));
                            E_INVALIDARG
                        }
                    }
                }
            };
        }
        Command::Deactivate => {
            if let Some(mut s) = slot.take() {
                s.clear_deferred();
                shared.spare.lock().unwrap_or_else(|e| e.into_inner()).push(s);
            }
        }
        Command::Reset => {
            if let Some(s) = slot.as_mut() {
                s.reset(cache_on);
            }
        }
        Command::Notify => {}
        Command::Process(command) => {
            let cache = cache_on.then(pcm_cache);
            PCM.with_borrow_mut(|pcm| match slot.as_mut() {
                Some(s) => process(s, cache, shared.options, &command, pcm, &mut result),
                None => {
                    odd("Opus stream: packet for a stream not active", stream, format_args!(""));
                    result.error = INVALID_STREAM;
                }
            });
        }
    }
    result
}

fn lock(c: &Connection) -> std::sync::MutexGuard<'_, State> {
    c.state.lock().unwrap_or_else(|e| e.into_inner())
}

pub extern "system" fn XApuConnect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
) -> HRESULT {
    if input.is_null() || output.is_null() || handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    let input = unsafe { &*input };
    if !(1..=500).contains(&input.streams)
        || !(1..=16).contains(&input.commands_per_stream)
        || input.memory == 0
    {
        return E_INVALIDARG;
    }
    if input.process != DECODE_OPUS {
        // shortcut: rate conversion (decode-convert, PCM convert) is not
        // implemented; add a resampler if a title connects for it.
        tracing::warn!(
            process = input.process,
            "audio decoder: processing kind not implemented"
        );
        return E_NOTIMPL;
    }
    if input.frames_per_output != 0 {
        return E_INVALIDARG;
    }
    let Ok(layout) = Layout::from_size_align(input.memory as usize, 16) else {
        return E_INVALIDARG;
    };
    // SAFETY: non-zero size.
    let memory = unsafe { std::alloc::alloc_zeroed(layout) };
    if memory.is_null() {
        return E_OUTOFMEMORY;
    }
    let event = if input.options & RESULT_EVENT != 0 {
        // SAFETY: plain auto-reset event, no name.
        unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) }
    } else {
        std::ptr::null_mut()
    };
    let streams = input.streams as usize;
    tracing::debug!(
        streams,
        memory = input.memory,
        options = input.options,
        "audio decoder: connected"
    );
    let connection = Box::new(Connection {
        memory,
        layout,
        per_stream: input.commands_per_stream,
        asynchronous: asynchronous(),
        shared: Arc::new(Shared {
            event: event as usize,
            options: input.options,
            streams: (0..streams).map(|_| Mutex::new(None)).collect(),
            spare: Mutex::new(Vec::with_capacity(streams * 2)),
            in_flight: AtomicU32::new(0),
            owed: AtomicU32::new(0),
        }),
        state: Mutex::new(State {
            queued: vec![0; streams],
            results: VecDeque::with_capacity(streams * input.commands_per_stream as usize),
            free_slots: Vec::new(),
            commands: 0,
            dequeued: 0,
        }),
    });
    // SAFETY: checked non-null.
    unsafe {
        output.write(ConnectOutput {
            memory: memory.cast(),
            result_event: event,
        });
        handle.write(Box::into_raw(connection));
    }
    S_OK
}

pub extern "system" fn XApuDisconnect(handle: *mut Connection) -> HRESULT {
    if handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XApuConnect`; disconnected once.
    let connection = unsafe { Box::from_raw(handle) };
    super::dsp::wait_until_none(&connection.shared.in_flight, "audio decoder: disconnect");
    if connection.shared.event != 0 {
        // SAFETY: our event.
        unsafe { CloseHandle(connection.shared.event as HANDLE) };
    }
    // SAFETY: allocated in `XApuConnect` with this layout.
    unsafe { std::alloc::dealloc(connection.memory, connection.layout) };
    S_OK
}

pub extern "system" fn XApuEnqueueCommand(
    handle: *mut Connection,
    command: *const CommandId,
    total: *mut u32,
) -> HRESULT {
    if handle.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`; every command starts with an id.
    let (connection, id) = unsafe { (&*handle, command.read_unaligned()) };
    let stream = id.stream as usize;
    if stream >= connection.shared.streams.len() {
        return INVALID_STREAM;
    }
    let parsed = match id.kind {
        ACTIVATE => {
            // SAFETY: an activate command is this struct.
            let channels = unsafe { command.cast::<Activate>().read_unaligned() }.channels;
            Command::Activate { channels }
        }
        DEACTIVATE => Command::Deactivate,
        RESET => Command::Reset,
        NOTIFY => Command::Notify,
        PROCESS => {
            // SAFETY: a process command is this struct.
            let cmd = unsafe { command.cast::<Process>().read_unaligned() };
            Command::Process(cmd)
        }
        _ => return INVALID_COMMAND,
    };
    let mut fallback: Option<Job> = None;
    let hr = enqueue(connection, id, parsed, |commands, job| {
        if !total.is_null() {
            // SAFETY: optional out parameter.
            unsafe { total.write(commands) };
        }
        if connection.asynchronous {
            if let Err(job) = workers().send(stream, job) {
                fallback = Some(job);
            }
        } else {
            fallback = Some(job);
        }
    });
    // Run sync/fallback Opus decode strictly outside `connection.state` so
    // concurrent `XApuEnqueueCommand` / `XApuDequeueResult` calls never stall.
    if let Some(job) = fallback {
        run(job);
    }
    hr
}

fn enqueue(
    connection: &Connection,
    id: CommandId,
    command: Command,
    dispatch: impl FnOnce(u32, Job),
) -> HRESULT {
    let stream = id.stream as usize;
    let signal = id.options & SIGNAL != 0;
    let mut state = lock(connection);
    if state.queued[stream] >= connection.per_stream {
        return QUEUE_FULL;
    }
    let fresh_result = ApuResult {
        id,
        state: 0,
        state_data: 0,
        usec: 0,
        error: S_OK,
        frames: 0,
        output_length: 0,
        output: std::ptr::null_mut(),
        pitch: 1.0,
        input_length: 0,
        input: std::ptr::null(),
    };
    let slot = match state.free_slots.pop().and_then(|mut s| {
        if let Some(slot_mut) = Arc::get_mut(&mut s) {
            slot_mut.signal = signal;
            *slot_mut.done.get_mut() = false;
            *slot_mut.result.get_mut() = fresh_result;
            Some(s)
        } else {
            None
        }
    }) {
        Some(s) => s,
        None => Arc::new(Slot {
            signal,
            done: AtomicBool::new(false),
            result: UnsafeCell::new(fresh_result),
        }),
    };
    state.queued[stream] += 1;
    state.commands = state.commands.wrapping_add(1);
    state.results.push_back(Arc::clone(&slot));
    connection.shared.in_flight.fetch_add(1, Ordering::AcqRel);
    let job = Job {
        shared: Arc::clone(&connection.shared),
        stream,
        signal,
        wake_owed: connection.asynchronous,
        command,
        slot,
    };
    // Keep result reservation and dispatch in the same critical section
    // (upstream #3858). Otherwise another producer can send a packet before
    // its stream's activation. The FIFO is unbounded and run never locks state.
    dispatch(state.commands, job);
    drop(state);
    S_OK
}

/// Decodes one packet into the command's output buffer, keeping the frames
/// from `first_frame` on, at most `frame_count` of them. Short repeated SFX
/// clips consult `cache` keyed by `(channels, rolling_packet_hash)` before
/// invoking Opus decode.
fn process(
    stream: &mut Stream,
    cache: Option<&PcmCache>,
    options: u32,
    command: &Process,
    pcm: &mut Vec<f32>,
    result: &mut ApuResult,
) {
    let channels = stream.decoder.channels();
    let (input, input_length) = (command.input, command.input_length);
    let (output, output_length) = (command.output, command.output_length);
    result.input = input;
    result.input_length = input_length;
    result.output = output;
    if input.is_null() || output.is_null() || input_length == 0 {
        result.error = E_INVALIDARG;
        return;
    }
    // SAFETY: the title's packet in its connection memory.
    let packet = unsafe { std::slice::from_raw_parts(input, input_length as usize) };
    let needed = MAX_FRAMES * channels;
    if pcm.len() < needed {
        pcm.resize(needed, 0.0);
    }

    let eligible = !stream.live
        && cache.is_some()
        && stream.packet_index < MAX_CLIP_PACKETS
        && packet.len() <= MAX_CACHED_PACKET_BYTES;

    let next_hash = eligible.then(|| chain_hash(&stream.prefix_hash, packet));
    let cached_hit = if let Some(hash) = next_hash {
        let key = PcmKey {
            channels: channels as u8,
            chain_hash: hash,
        };
        if let Some(hit) = cache.and_then(|c| c.get(&key)) {
            stream.prefix_hash = hash;
            stream.packet_index += 1;
            stream.push_deferred(packet);
            Some(hit)
        } else {
            None
        }
    } else {
        None
    };

    let (decoded, samples): (usize, &[f32]) = if let Some(ref hit) = cached_hit {
        (hit.len() / channels, hit.as_ref())
    } else {
        if !stream.deferred_lens.is_empty()
            && let Err(e) = stream.replay_deferred(&mut pcm[..needed])
        {
            odd(
                "Opus stream: deferred replay did not decode",
                command.id.stream as usize,
                format_args!("{e:?}"),
            );
            stream.live = true;
            result.error = BAD_PACKET;
            return;
        }
        let decoded = match stream.decoder.decode(packet, MAX_FRAMES, &mut pcm[..needed]) {
            Ok(n) => n,
            Err(e) => {
                odd("Opus stream: packet did not decode", command.id.stream as usize, format_args!("bytes={input_length} {e:?}"));
                stream.live = true;
                result.error = BAD_PACKET;
                return;
            }
        };
        if let Some(hash) = next_hash
            && decoded > 0
            && decoded <= MAX_CACHED_FRAMES
        {
            stream.prefix_hash = hash;
            stream.packet_index += 1;
            if let Some(cache) = cache {
                let key = PcmKey {
                    channels: channels as u8,
                    chain_hash: hash,
                };
                cache.insert(key, Arc::<[f32]>::from(&pcm[..decoded * channels]));
            }
        } else {
            stream.live = true;
            stream.clear_deferred();
        }
        (decoded, &pcm[..decoded * channels])
    };

    let first = (command.first_frame as usize).min(decoded);
    let frames = (decoded - first)
        .min(command.frame_count as usize)
        .min(output_length as usize / (4 * channels));
    let kept = &samples[first * channels..(first + frames) * channels];
    if options & DEINTERLEAVED_OUTPUT != 0 && channels == 2 {
        // Deinterleave through disjoint stack chunks so LLVM auto-vectorizes
        // the shuffle without byte-aliasing against `output`, while still
        // supporting arbitrary unaligned guest `output` pointers.
        const CHUNK: usize = 256;
        let mut left = [0.0f32; CHUNK];
        let mut right = [0.0f32; CHUNK];
        let mut done = 0usize;
        for pairs in kept.as_chunks::<2>().0.chunks(CHUNK) {
            let n = pairs.len();
            for (i, &frame) in pairs.iter().enumerate() {
                #[cfg(target_endian = "little")]
                {
                    left[i] = frame[0];
                    right[i] = frame[1];
                }
                #[cfg(target_endian = "big")]
                {
                    left[i] = f32::from_bits(frame[0].to_bits().swap_bytes());
                    right[i] = f32::from_bits(frame[1].to_bits().swap_bytes());
                }
            }
            let bytes = n * 4;
            // SAFETY: `frames` is capped by `output_length / (4 * channels)`,
            // `done + n <= frames`, and stack `left`/`right` are disjoint from `output`.
            unsafe {
                std::ptr::copy_nonoverlapping(left.as_ptr().cast::<u8>(), output.add(done * 4), bytes);
                std::ptr::copy_nonoverlapping(
                    right.as_ptr().cast::<u8>(),
                    output.add((frames + done) * 4),
                    bytes,
                );
            }
            done += n;
        }
    } else {
        // SAFETY: PCM and guest output are disjoint, with room for the kept samples.
        unsafe {
            std::ptr::copy_nonoverlapping(kept.as_ptr().cast::<u8>(), output, kept.len() * 4)
        };
    }
    result.frames = frames as u32;
    result.output_length = (frames * channels * 4) as u32;
    if frames == 0 {
        odd(
            "Opus stream: packet gave no frames",
            command.id.stream as usize,
            format_args!(
                "decoded={decoded} first_frame={} frame_count={} output_bytes={output_length}",
                { command.first_frame },
                { command.frame_count }
            ),
        );
    }
}

/// TEMPORARY (phone audio): the first few of each kind of Opus command that gives the title no
/// sound, which the title is otherwise told only by a result's error or length.
fn odd(what: &'static str, stream: usize, detail: std::fmt::Arguments) {
    static SAID: Mutex<Vec<(&'static str, u32)>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let count = match said.iter_mut().find(|(w, _)| *w == what) {
        Some((_, n)) => n,
        None => {
            said.push((what, 0));
            &mut said.last_mut().expect("pushed").1
        }
    };
    *count += 1;
    if *count <= 20 || count.is_power_of_two() {
        tracing::debug!(stream, count = *count, "{what}: {detail}");
    }
}

pub extern "system" fn XApuDequeueResult(handle: *mut Connection, out: *mut ApuResult) -> HRESULT {
    if handle.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`.
    let connection = unsafe { &*handle };
    let mut state = lock(connection);
    if !state.results.front().is_some_and(|s| s.is_done()) {
        return PENDING_RESULTS;
    }
    let mut slot = state.results.pop_front().expect("checked front");
    if slot.signal {
        connection.shared.owed.fetch_sub(1, Ordering::AcqRel);
    }
    // SAFETY: is_done acquired this slot's publication under the queue lock.
    let result = unsafe { slot.result.get().read() };
    let stream = result.id.stream as usize;
    state.queued[stream] -= 1;
    state.dequeued = state.dequeued.wrapping_add(1);
    if Arc::get_mut(&mut slot).is_some() && state.free_slots.len() < state.results.capacity() {
        state.free_slots.push(slot);
    }
    // SAFETY: the title passes room for one result.
    unsafe { out.write_unaligned(result) };
    S_OK
}

pub extern "system" fn XApuGetResultCount(handle: *mut Connection, total: *mut u32) -> u32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: a connection from `XApuConnect`.
    let state = lock(unsafe { &*handle });
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.dequeued) };
    }
    state.results.iter().take_while(|s| s.is_done()).count() as u32
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "apu",
        dlls: &["xapu.dll"],
        exports: vec![
            hle_export!(XApuConnect),
            hle_export!(XApuDisconnect),
            hle_export!(XApuEnqueueCommand),
            hle_export!(XApuDequeueResult),
            hle_export!(XApuGetResultCount),
        ],
    }
}

#[cfg(test)]
#[test]
fn out_of_order_worker_completion_only_publishes_the_ready_prefix() {
    let input = ConnectInput {
        process: DECODE_OPUS,
        streams: 2,
        commands_per_stream: 1,
        memory: 16,
        frames_per_output: 0,
        options: 0,
    };
    let mut output = std::mem::MaybeUninit::uninit();
    let mut handle = std::ptr::null_mut();
    assert_eq!(XApuConnect(&input, output.as_mut_ptr(), &mut handle), S_OK);
    // SAFETY: the connection stays live until both workers finish.
    let connection = unsafe { &*handle };
    let mut jobs = Vec::new();
    for stream in 0..2 {
        let id = CommandId { kind: NOTIFY, stream, sequence: 1, options: SIGNAL, context: 0 };
        assert_eq!(enqueue(connection, id, Command::Notify, |_, job| jobs.push(job)), S_OK);
    }
    let second = jobs.pop().unwrap();
    std::thread::spawn(move || run(second)).join().unwrap();
    let mut out = std::mem::MaybeUninit::uninit();
    assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 0);
    assert_eq!(XApuDequeueResult(handle, out.as_mut_ptr()), PENDING_RESULTS);
    let first = jobs.pop().unwrap();
    let worker = std::thread::spawn(move || run(first));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while XApuGetResultCount(handle, std::ptr::null_mut()) != 2 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    for expected in 0..2 {
        assert_eq!(XApuDequeueResult(handle, out.as_mut_ptr()), S_OK);
        // SAFETY: the successful dequeue initialized this result.
        let stream = unsafe { out.assume_init() }.id.stream;
        assert_eq!(stream, expected);
    }
    assert_eq!(connection.shared.owed.load(Ordering::Acquire), 0);
    assert_eq!(XApuDisconnect(handle), S_OK);
    worker.join().unwrap();
}

#[cfg(test)]
#[test]
fn result_reservation_stays_exclusive_through_dispatch() {
    let input = ConnectInput {
        process: DECODE_OPUS,
        streams: 1,
        commands_per_stream: 2,
        memory: 16,
        frames_per_output: 0,
        options: 0,
    };
    let mut output = std::mem::MaybeUninit::uninit();
    let mut handle = std::ptr::null_mut();
    assert_eq!(XApuConnect(&input, output.as_mut_ptr(), &mut handle), S_OK);
    // SAFETY: the connection stays live through the last dequeue.
    let connection = unsafe { &*handle };
    let mut jobs = VecDeque::new();
    for sequence in 1..=3 {
        let id = CommandId {
            kind: NOTIFY,
            stream: 0,
            sequence,
            options: 0,
            context: 0,
        };
        let status = enqueue(connection, id, Command::Notify, |total, job| {
            // A second submitter cannot reserve its slot and overtake us,
            // even if we are descheduled immediately before the FIFO send.
            assert!(matches!(
                connection.state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            assert_eq!(total, sequence);
            jobs.push_back(job);
        });
        assert_eq!(status, if sequence <= 2 { S_OK } else { QUEUE_FULL });
    }
    assert_eq!(jobs.len(), 2);
    assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 0);
    for (index, job) in jobs.into_iter().enumerate() {
        run(job);
        let mut out = std::mem::MaybeUninit::uninit();
        assert_eq!(XApuDequeueResult(handle, out.as_mut_ptr()), S_OK);
        // SAFETY: a successful dequeue initializes the complete result.
        let sequence = unsafe { out.assume_init() }.id.sequence;
        assert_eq!(sequence, index as u32 + 1);
    }
    assert_eq!(connection.shared.in_flight.load(Ordering::Acquire), 0);
    assert_eq!(XApuDisconnect(handle), S_OK);
}

#[cfg(test)]
#[test]
fn short_clip_pcm_cache_serves_identical_pcm_and_replays_on_divergence() {
    assert!(pcm_cache_flag(None));
    assert!(pcm_cache_flag(Some("1")));
    assert!(!pcm_cache_flag(Some("0")));
    assert!(!pcm_cache_flag(Some("off")));

    // Valid Opus DTX/silence packets (CELT 20 ms mono, 1-byte TOC 0xf8 and 2-byte TOC+0x00).
    let pkt_a: [u8; 3] = [0xf8, 0xff, 0xfe];
    let pkt_b: [u8; 3] = [0xf8, 0x00, 0x00];
    let pkt_c: [u8; 3] = [0xf8, 0x01, 0x02];

    let cache = PcmCache::with_budget(1 << 20);
    let mut scratch = Vec::new();

    let run_pkt = |stream: &mut Stream, cache: Option<&PcmCache>, pkt: &[u8], out: &mut [u8], scratch: &mut Vec<f32>| {
        let id = CommandId {
            kind: PROCESS,
            stream: 0,
            sequence: 1,
            options: 0,
            context: 0,
        };
        let cmd = Process {
            id,
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: pkt.len() as u32,
            input: pkt.as_ptr(),
            output_length: out.len() as u32,
            output: out.as_mut_ptr(),
        };
        let mut res = ApuResult {
            id,
            state: 0,
            state_data: 0,
            usec: 0,
            error: S_OK,
            frames: 0,
            output_length: 0,
            output: std::ptr::null_mut(),
            pitch: 1.0,
            input_length: 0,
            input: std::ptr::null(),
        };
        process(stream, cache, 0, &cmd, scratch, &mut res);
        res
    };

    // Baseline: live decode without cache of [pkt_a, pkt_b] and [pkt_a, pkt_c].
    let mut ref_s = Stream::new(Decoder::new(48_000, 1).unwrap(), false);
    let mut ref_a = vec![0u8; 960 * 4];
    let mut ref_b = vec![0u8; 960 * 4];
    let mut ref_c = vec![0u8; 960 * 4];
    let r = run_pkt(&mut ref_s, None, &pkt_a, &mut ref_a, &mut scratch);
    assert_eq!({ r.error }, S_OK);
    let r = run_pkt(&mut ref_s, None, &pkt_b, &mut ref_b, &mut scratch);
    assert_eq!({ r.error }, S_OK);
    ref_s.reset(false);
    let _ = run_pkt(&mut ref_s, None, &pkt_a, &mut vec![0u8; 960 * 4], &mut scratch);
    let r = run_pkt(&mut ref_s, None, &pkt_c, &mut ref_c, &mut scratch);
    assert_eq!({ r.error }, S_OK);

    // Stream 1 populates cache with [pkt_a, pkt_b].
    let mut s1 = Stream::new(Decoder::new(48_000, 1).unwrap(), true);
    let mut out1_a = vec![0u8; 960 * 4];
    let mut out1_b = vec![0u8; 960 * 4];
    assert_eq!({ run_pkt(&mut s1, Some(&cache), &pkt_a, &mut out1_a, &mut scratch).error }, S_OK);
    assert_eq!({ run_pkt(&mut s1, Some(&cache), &pkt_b, &mut out1_b, &mut scratch).error }, S_OK);
    assert_eq!(out1_a, ref_a);
    assert_eq!(out1_b, ref_b);
    assert!(s1.deferred_lens.is_empty());

    // Stream 2 hits cache for pkt_a and pkt_b (decoder skipped, tracked in deferred).
    let mut s2 = Stream::new(Decoder::new(48_000, 1).unwrap(), true);
    let mut out2_a = vec![0u8; 960 * 4];
    let mut out2_b = vec![0u8; 960 * 4];
    assert_eq!({ run_pkt(&mut s2, Some(&cache), &pkt_a, &mut out2_a, &mut scratch).error }, S_OK);
    assert_eq!(s2.deferred_lens.len(), 1);
    assert_eq!({ run_pkt(&mut s2, Some(&cache), &pkt_b, &mut out2_b, &mut scratch).error }, S_OK);
    assert_eq!(s2.deferred_lens.len(), 2);
    assert_eq!(out2_a, ref_a);
    assert_eq!(out2_b, ref_b);

    // Stream 3 hits cache for pkt_a, then diverges on pkt_c -> replays pkt_a into decoder first.
    let mut s3 = Stream::new(Decoder::new(48_000, 1).unwrap(), true);
    let mut out3_a = vec![0u8; 960 * 4];
    let mut out3_c = vec![0u8; 960 * 4];
    assert_eq!({ run_pkt(&mut s3, Some(&cache), &pkt_a, &mut out3_a, &mut scratch).error }, S_OK);
    assert_eq!(s3.deferred_lens.len(), 1);
    assert_eq!({ run_pkt(&mut s3, Some(&cache), &pkt_c, &mut out3_c, &mut scratch).error }, S_OK);
    assert!(s3.deferred_lens.is_empty());
    assert_eq!(out3_a, ref_a);
    assert_eq!(out3_c, ref_c);

    // Budget enforcement evicts cold entries once shard cap is exceeded.
    let mut shard = PcmShard::default();
    let k1 = PcmKey { channels: 1, chain_hash: [1; 32] };
    let k2 = PcmKey { channels: 1, chain_hash: [2; 32] };
    let k3 = PcmKey { channels: 1, chain_hash: [3; 32] };
    shard.insert(k1, Arc::from([0.1f32; 4]), 32);
    shard.insert(k2, Arc::from([0.2f32; 4]), 32);
    assert!(shard.get(&k1).is_some()); // mark k1 hot
    shard.insert(k3, Arc::from([0.3f32; 4]), 32);
    assert!(shard.get(&k2).is_none()); // cold k2 evicted
    assert!(shard.get(&k1).is_some());
    assert!(shard.get(&k3).is_some());
}

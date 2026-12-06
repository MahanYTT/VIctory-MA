//! Command allocators and command lists.
//!
//! The title's inlined code writes packets into a list only while its put
//! pointer is below a limit, and calls the list's method otherwise. Our
//! lists keep the pointer and every limit at zero, so every command reaches
//! the table as a call.
//!
//! Each list records onto a host command list as its methods are called
//! (decision 0007); draw state lives in `crate::draw`. Methods not
//! written yet log once with their caller, so a run lists what to do next.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::object::{
    self, ALLOCATOR, E_INVALIDARG, HRESULT, Iid, LIST, Object, S_OK, Table, This, guid,
};
use crate::queue::Written;
use crate::resource::PAGEABLE_IIDS;

#[cfg(windows)]
pub(crate) mod thin;

const ALLOCATOR_IIDS: [Iid; 4] = [
    guid(
        0x6102dee4,
        0xaf59,
        0x4b09,
        [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The list interfaces up to `ID3D12GraphicsCommandList6` (the table has
/// all their slots): those whose ids are the same as on PC, the console's
/// own List5 and List6 (the title asks for List6), then the
/// device child's.
const LIST_IIDS: [Iid; 10] = [
    guid(
        0x7116d91c,
        0xe7e4,
        0x47ce,
        [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5],
    ),
    guid(
        0x5b160d0f,
        0xac1b,
        0x4185,
        [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
    ),
    guid(
        0x553103fb,
        0x1fe7,
        0x4557,
        [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7],
    ),
    guid(
        0x38c3e585,
        0xff17,
        0x412c,
        [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28],
    ),
    guid(
        0x6fda83a7,
        0xb84c,
        0x4e38,
        [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d],
    ),
    guid(
        0x8754318e,
        0xd3a9,
        0x4541,
        [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74],
    ),
    guid(
        0x55050859,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    guid(
        0xc3827890,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
struct Allocator {
    object: Object,
    kind: u32,
}

/// The layout the title's inlined code reads.
#[repr(C)]
struct List {
    object: Object,
    kind: u32,
    /// The put pointer, then the plain, draw, API and unbiased API limits:
    /// all zero, so every inline check fails.
    put: [u64; 5],
    reserved: [u32; 64],
    /// State the inline code keeps for building packets; unused by us.
    graphics_root_headers: [u32; 128],
    compute_root_headers: [u32; 128],
    pipeline_shadow: [u32; 8],
    /// Newer titles' lists are larger: the title's state flush
    /// (title+0x32786) copies a pipeline's 32 bytes to +0x544..+0x564 and
    /// tests +0x548, so its layout runs past 0x560. Its size is unknown;
    /// this keeps our fields clear of whatever the title writes there.
    newer: [u32; 256],
    /// Ours, after the console layout: memory handed out by
    /// [`allocate_upload`], kept until the list is reset; the host list the
    /// calls record into (decision 0007), and the draw state the title set.
    uploads: std::sync::Mutex<Vec<Upload>>,
    /// Explicit guest closed state (distinct from internal segment cuts).
    closed: AtomicBool,
    #[cfg(windows)]
    host: Option<crate::host::HostList>,
    #[cfg(windows)]
    state: std::sync::Mutex<crate::draw::State>,
    /// The parts of the recording before `host`, in order, each closed: the
    /// list is cut at its waits for memory values ([`cut`]).
    #[cfg(windows)]
    earlier: Vec<Part>,
    /// The waits recorded before the first work of `host`: the queue stands
    /// at them before it runs `host`.
    #[cfg(windows)]
    gate: Vec<ValueWait>,
    /// With `VICTORY_THIN=1`, of a list the title has: what it wrote down
    /// ([`thin`]; then there is no `host`).
    #[cfg(windows)]
    thin: thin::Front,
}

/// One part of a title list cut at its waits: the waits the queue stands
/// at, then the host list that runs once they are met.
#[cfg(windows)]
struct Part {
    waits: Vec<ValueWait>,
    host: crate::host::HostList,
}
const _: () = assert!(offset_of!(List, put) == 0x18);
const _: () = assert!(offset_of!(List, pipeline_shadow) + 32 == 0x560);

/// Runs `f` with the host list and draw state of a title list, if there
/// is a host GPU.
#[cfg(windows)]
pub(crate) fn with_state(
    this: This,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    with_state_on(host_list(this), this, std::any::type_name_of_val(&f), f);
}

/// As [`with_state`], for a call that only changes what the next draw or
/// dispatch binds, which records nothing until then: not counted as a title
/// call ([`crate::host::HostList::title_call`]); an indirect execution held
/// back may still be joined if the binding stays as it was
/// ([`crate::indirect::merge`]).
#[cfg(windows)]
fn with_binding(this: This, f: impl FnOnce(&mut crate::draw::State)) {
    with_state_on(host_list_held(this), this, std::any::type_name_of_val(&f), |_, s| f(s));
}

/// As [`with_state`], for a call that sets state straight onto the host
/// list and records no work (viewports, scissors, targets, the topology): a
/// mesh pipeline bound stays bound (`crate::mesh_rest`), so the state set
/// between mesh dispatches binds nothing again.
#[cfg(windows)]
fn with_set_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    let list = host_list_held(this);
    if let Some(list) = list {
        list.title_call_keeping_mesh();
    }
    with_state_on(list, this, std::any::type_name_of_val(&f), f);
}

/// As [`with_state`], with `list`, the host list of `this` as it was taken.
/// `method`: the type name of the call's closure, which names the method
/// (`VICTORY_CALL_STATS=1`, [`crate::copystat::by_method`]).
#[cfg(windows)]
fn with_state_on(
    list: Option<&crate::host::HostList>,
    this: This,
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))] method: &'static str,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    let Some(list) = list else { return };
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: the title passes one of our lists.
    let state = unsafe { &(*this.cast::<List>()).state };
    f(list, &mut state.lock().unwrap_or_else(|e| e.into_inner()));
    #[cfg(feature = "diagnostics")]
    {
        crate::copystat::recorded(started);
        crate::copystat::by_method(method, started);
    }
}

/// Work of ours at a place in a title list (DLSS in place of the title's
/// FidelityFX upscaling, `crate::streamline`): it is given the host list
/// there and says whether it recorded into it; if it did, what the title set
/// is set again before the title's next draw or dispatch.
#[cfg(windows)]
pub(crate) type External = Box<dyn FnOnce(&crate::host::HostList) -> bool + Send>;

/// Runs `work` at this place of title list `this`: now, or, with
/// `VICTORY_THIN=1`, when the list's calls are translated (in their order).
/// False if the list records nowhere.
#[cfg(windows)]
pub(crate) fn external(this: This, work: External) -> bool {
    if this.is_null() {
        return false;
    }
    let work = match thin::put_external(this, work) {
        Ok(()) => return true,
        Err(work) => work,
    };
    if host_list(this).is_none() {
        return false;
    }
    run_external(this, work);
    true
}

/// A hardware ray-tracing structure operation (`VICTORY_HW_RT=1`,
/// [`crate::hwrt`]) at this place of title list `this`: [`external`] work, so
/// it runs in the list's order with `VICTORY_THIN=1` and the title's binding
/// is set again after the instance remapping's dispatch. (Ported from
/// Leslie-d-a/VIctory-NVIDIA-HWRT 61e389e0, which gave it an op of its own.)
#[cfg(windows)]
pub(crate) fn record_hwrt(this: This, op: crate::hwrt::HwRtOp) {
    external(this, Box::new(move |host| crate::hwrt::execute_op(host, op)));
}

/// [`external`]'s work on the list that records `this`'s calls.
#[cfg(windows)]
fn run_external(this: This, work: External) {
    with_state(this, |host, state| {
        if work(host) {
            host.changed_bindings();
            state.replay(host);
        }
    });
}

/// The submission of `lists` has run: each gives its descriptor tables'
/// slots back ([`crate::draw::State::tables_done`]). A list cut at waits
/// keeps them: its state goes with its last part.
#[cfg(windows)]
pub(crate) fn tables_done(lists: &[This]) {
    for &this in lists {
        if this.is_null() {
            continue;
        }
        // SAFETY: the title passes our lists.
        let list = unsafe { &*this.cast::<List>() };
        if list.earlier.is_empty() {
            // An attached recording can still be submitted again. Preserve
            // owners until the recycled slots are overwritten, as before.
            list.state.lock().unwrap_or_else(|e| e.into_inner()).tables_done(false);
        }
    }
}

/// The host list behind a title list, if there is a host GPU, for a call
/// that records into it: counted as a title call, which records an
/// indirect execution held back first ([`crate::host::HostList::title_call`]).
#[cfg(windows)]
pub(crate) fn host_list<'a>(this: This) -> Option<&'a crate::host::HostList> {
    let list = host_list_held(this)?;
    list.title_call();
    Some(list)
}

/// As [`host_list`], not counted as a title call and recording nothing:
/// for an indirect execution, which may join the one held back
/// ([`crate::indirect::merge`]), and for calls that only change the binding
/// ([`with_binding`]).
#[cfg(windows)]
pub(crate) fn host_list_held<'a>(this: This) -> Option<&'a crate::host::HostList> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists.
    unsafe { (*this.cast::<List>()).host.as_ref() }
}

/// Stamps the current host list and any cut earlier parts of `this` with `seq`
/// for the graphics heap twin (`crate::heap_twin`).
#[cfg(windows)]
pub(crate) fn stamp_twin_seq(this: This, seq: u64) {
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; called at submission when no cut mutates `earlier`.
    let list = unsafe { &*this.cast::<List>() };
    for part in &list.earlier {
        part.host.twin_seq.store(seq, Ordering::SeqCst);
    }
    if let Some(host) = list.host.as_ref() {
        host.twin_seq.store(seq, Ordering::SeqCst);
    }
}

/// The host side of a submitted list, taken from it: a queue that waits
/// for a fence runs it later, and the title may reset the list meanwhile.
/// With it go the upload memory and the dynamic descriptor slots its
/// commands name, kept until it has run.
#[cfg(windows)]
pub(crate) struct Detached {
    host: crate::host::HostList,
    _uploads: Vec<Upload>,
    _state: crate::draw::State,
}

#[cfg(windows)]
impl Detached {
    pub(crate) fn host(&self) -> &crate::host::HostList {
        &self.host
    }

    /// Releases only dynamic descriptor slots after the host fence completes.
    pub(crate) fn release_landed_slots(&mut self) {
        self._state.release_landed_slots();
    }

    /// Releases this list's dynamic descriptor slots once its GPU submission
    /// has completed, without waiting for the full `bury_lag` allocator delay.
    pub(crate) fn release_tables(&mut self) {
        // The submitted host recording was taken from the title list.
        self._state.tables_done(true);
    }

    /// Gives the list's scratch chunks to the next lists once its submission has landed
    /// ([`crate::host::HostList::release_scratch`]), like [`Self::release_tables`].
    pub(crate) fn release_scratch(&self) {
        self.host.release_scratch();
    }
}

/// A host list that has run and waits to be used again, the bytes of
/// upload memory it keeps, and when it was put there ([`idle_trim`]).
#[cfg(windows)]
struct Idle(crate::host::HostList, u64, u64);

// SAFETY: D3D12 objects are free-threaded, and an idle list is touched by
// nobody until it is taken out again.
#[cfg(windows)]
unsafe impl Send for Idle {}

/// Host lists that have run, reset and ready to record: the host side of
/// a list a queue held, or of a part of a list cut at a wait, is taken
/// from the title's list at its submission, and the title's list needs
/// another. Each was made new and thrown away after its run: a hundred a
/// frame in gameplay, each two command allocators and two lists, and for
/// four in ten a budget and an argument buffer (run 61: "104 host lists
/// made 21.2 ms" a frame, and the graphics kernel's time to free them).
#[cfg(windows)]
static IDLE: std::sync::Mutex<(Vec<Idle>, u64)> = std::sync::Mutex::new((Vec::new(), 0));

/// The most host lists kept idle (128 were too few: flights land several at
/// a time, so lists were thrown away and others made in the same frame, with
/// their preludes and buffers, 12 % of the submitting thread in the opening,
/// profile cpu-1), and the most upload memory they may keep
/// between them (a list keeps scratch chunks over a reset only while lists
/// do not share them, `VICTORY_SCRATCH_POOL=0`).
#[cfg(windows)]
const IDLE_MOST: (usize, u64) = (512, 256 << 20);

/// For the memory bench (`crate::host::membench`): the host lists idle in
/// [`IDLE`] and the scratch bytes they keep.
#[cfg(all(windows, test))]
pub(crate) fn idle() -> (usize, u64) {
    let idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
    (idle.0.len(), idle.1)
}

/// Drop old excess lists only under pressure. Recent lists and a small warm
/// reserve stay reusable; only reset, GPU-complete lists are in IDLE.
#[cfg(windows)]
pub(crate) fn trim_idle(now: u64) {
    let _ = trim_idle_bounded(now, crate::sweeping::Deadline::unbounded());
}

/// Bounded version of [`trim_idle`] that releases at most a small batch of idle
/// lists before re-checking `deadline`, keeping `Part::Light` under the sweep budget.
#[cfg(windows)]
pub(crate) fn trim_idle_bounded(now: u64, deadline: crate::sweeping::Deadline) -> bool {
    const WARM: usize = 16;
    const REST_MS: u64 = 2_000;
    const CHUNK: usize = 8;
    let mut did = false;
    loop {
        let retired = {
            let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
            // Share the upstream age calculation; pressure adds a warm reserve.
            let n = stale(idle.0.iter().map(|entry| entry.2), now, REST_MS)
                .min(idle.0.len().saturating_sub(WARM))
                .min(CHUNK);
            if n == 0 {
                break;
            }
            let retired: Vec<Idle> = idle.0.drain(..n).collect();
            idle.1 -= retired.iter().map(|entry| entry.1).sum::<u64>();
            retired
        };
        did = true;
        TRIMMED_LISTS.fetch_add(retired.len() as u64, std::sync::atomic::Ordering::Relaxed);
        // Releasing D3D12 objects and returning scratch must not hold the pool lock.
        drop(retired);
        if deadline.expired() {
            break;
        }
    }
    did
}

// Idle-list trim: memory stack by skornuta (skornuta/victory-memory-stack 57fb136, GPL-3.0),
// patch 13 (and the idle trim of its base).

/// Idle lists destroyed by [`idle_trim`] since the start.
#[cfg(windows)]
pub(crate) static TRIMMED_LISTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// After how many seconds an idle list nobody took is destroyed, with its
/// command allocators: `VICTORY_LIST_POOL_IDLE_S=<seconds>`, or with
/// `VICTORY_ALLOCATOR_TRIM=1` its time (`crate::host::allocator_trim`);
/// neither: never, as before. The pool is last in, first out, so the
/// oldest entries are the surplus of a spike.
#[cfg(windows)]
fn idle_trim() -> Option<u64> {
    static S: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        std::env::var("VICTORY_LIST_POOL_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&s| s > 0)
            .or_else(crate::host::allocator_trim)
    })
}

/// How many of the first of `pushed_at` (oldest first) are older than
/// `max_age` at `now`.
#[cfg(windows)]
fn stale(pushed_at: impl Iterator<Item = u64>, now: u64, max_age: u64) -> usize {
    pushed_at.take_while(|&t| now.saturating_sub(t) > max_age).count()
}

/// Whether host lists that have run are used again (on by default;
/// `VICTORY_LIST_POOL=0`: each is made new and thrown away, as before).
#[cfg(windows)]
fn pools() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIST_POOL").is_none_or(|v| v != "0"))
}

/// Whether a submitted list is left without a host list until the title
/// resets it (`VICTORY_LIST_LAZY=1`; off: it gets a new one at once, as
/// before). Every title list held one at all times, recording or not, each
/// with two command allocators that keep their largest recording over a
/// reset. Left without one, the lists the title keeps and does not reset
/// for a while hold nothing, and the pool ([`IDLE_MOST`]) caps the rest.
#[cfg(windows)]
fn lazy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_LIST_LAZY").is_some_and(|v| v == "1");
        if on {
            tracing::info!("submitted lists keep no host list until their reset (VICTORY_LIST_LAZY)");
        }
        on
    })
}

/// A host list open for recording: one that has run, as a title's list is
/// after its reset, or a new one.
#[cfg(windows)]
fn fresh_list() -> Option<crate::host::HostList> {
    let idle = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let taken = idle.0.pop();
        if let Some(Idle(_, bytes, _)) = &taken {
            idle.1 -= bytes;
        }
        taken
    };
    match idle {
        Some(Idle(list, _, _)) => Some(list),
        None => crate::host::host().and_then(|h| h.new_list().ok()),
    }
}

/// The host sides of lists whose submission has run (submissions are
/// waited for; `ran` names the ones it ran, by their place in `lists`):
/// what they held is let go, as before, and the host lists are reset and
/// kept for [`fresh_list`].
#[cfg(windows)]
pub(crate) fn recycle(lists: Vec<Detached>, ran: &[usize]) {
    if !pools() {
        for &i in ran {
            if let Some(item) = lists.get(i) {
                item.host.recycle_read_backs();
            }
        }
        return;
    }
    for (i, Detached { host, _uploads, _state }) in lists.into_iter().enumerate() {
        // The descriptor slots and the upload memory its commands named.
        drop(_state);
        drop(_uploads);
        if !ran.contains(&i) {
            continue;
        }
        if IDLE.lock().unwrap_or_else(|e| e.into_inner()).0.len() >= IDLE_MOST.0 {
            // Its submission has run: its prelude and read-backs serve another list.
            host.give_prelude();
            host.recycle_read_backs();
            continue;
        }
        // As the title's reset does: what the list kept for its commands
        // goes, its allocators stay.
        host.reset();
        let bytes = host.scratch_kept();
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        if idle.0.len() < IDLE_MOST.0 && idle.1 + bytes <= IDLE_MOST.1 {
            let now = crate::host::now_ms();
            idle.0.push(Idle(host, bytes, now));
            idle.1 += bytes;
            // With `VICTORY_ALLOCATOR_TRIM=1` (memory stack by skornuta,
            // skornuta/victory-memory-stack 57fb136, GPL-3.0): lists the
            // frames did not need for that long are destroyed, with their
            // allocators. Their submissions have run, as every idle list's.
            if let Some(secs) = idle_trim() {
                let n = stale(idle.0.iter().map(|i| i.2), now, secs * 1000);
                let gone: Vec<Idle> = idle.0.drain(..n).collect();
                idle.1 -= gone.iter().map(|i| i.1).sum::<u64>();
                TRIMMED_LISTS.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                drop(idle);
                drop(gone);
            }
        }
    }
}

/// A wait for a memory value recorded into list `this`, with waits cut
/// into lists (`crate::queue::cuts`). On the console the queue runs the
/// list up to the wait, stands there until the value is in memory, and
/// runs on; the list's bottom-of-pipe writes before the wait are done by
/// then, and other queues may be waiting for exactly those. So the
/// recording is cut here: the host list so far is closed and kept as a
/// part of its own ([`Part`]), the title's calls record into a new host
/// list from here on, and the wait stands before that one. A submission
/// then gives the queue the parts in order ([`detach_parts`]).
///
/// A wait before any work (the first call after a reset, or a wait right
/// after another) cuts nothing: it joins the waits before the current
/// host list.
/// shortcut: a bottom-of-pipe write is done when its part has run, not at
/// its place in the part: a queue waiting for it starts later than on the
/// console, never earlier, and nothing can wait for itself that way (a
/// part has no wait after its first work).
#[cfg(windows)]
fn cut(this: This, wait: ValueWait) {
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let Some(current) = list.host.as_ref() else {
        return;
    };
    if current.untouched() {
        list.gate.push(wait);
        return;
    }
    let Some(fresh) = fresh_list() else {
        // shortcut: without a new host list the wait stands before the part
        // it was recorded in.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("no host list for the part after a wait: the wait moves to the part's start"));
        list.gate.push(wait);
        return;
    };
    current.close();
    static CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
        tracing::info!(parts = list.earlier.len() + 2, "a list is cut at a wait for a memory value");
    }
    if let Some(done) = list.host.replace(fresh) {
        let waits = std::mem::replace(&mut list.gate, vec![wait]);
        list.earlier.push(Part { waits, host: done });
    }
    // What the title set so far, on the new host list.
    if let Some(host) = list.host.as_ref() {
        list.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay(host);
    }
}

/// Whether list `this` recorded a wait for a memory value (with waits cut
/// into lists).
#[cfg(windows)]
pub(crate) fn cut_list(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    // SAFETY: one of our lists, closed and submitted: nothing records
    // into it.
    let list = unsafe { &*this.cast::<List>() };
    !list.earlier.is_empty() || !list.gate.is_empty()
}

/// What a queue is given for submitted lists that were cut at their waits:
/// the waits it stands at, the host lists it runs once they are met, and
/// the order those run in.
#[cfg(windows)]
pub(crate) type Parts = Vec<(Vec<ValueWait>, Vec<Detached>, Vec<usize>)>;

#[cfg(windows)]
type ListMap<T> = std::collections::HashMap<
    This,
    T,
    std::hash::BuildHasherDefault<crate::host::AddressHash>,
>;

/// Takes the host sides of the submitted `lists`, part by part ([`cut`]),
/// and leaves each list a new, closed host list for its next reset, as
/// [`detach`] does. What comes back is in the order the queue runs it: a
/// new entry starts at every part that has waits; host lists without
/// waits join the entry before them. The list's upload memory and draw
/// state (its dynamic descriptor slots) go with its last part, which runs
/// last.
/// shortcut: a list the submission names a second time runs again only if
/// it has one part and that part is in the entry being filled; otherwise
/// the second naming is dropped (logged once).
#[cfg(windows)]
pub(crate) fn detach_parts(lists: &[This]) -> Parts {
    let mut parts: Parts = vec![(Vec::new(), Vec::new(), Vec::new())];
    // The lists taken: where its one host list is (entry, place), or none
    // for a list of several parts.
    let mut seen: ListMap<Option<(usize, usize)>> =
        ListMap::with_capacity_and_hasher(lists.len(), Default::default());
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some(&at) = seen.get(&this) {
            match at {
                Some((entry, place)) if entry + 1 == parts.len() => parts[entry].2.push(place),
                _ => {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| {
                        tracing::warn!("a list named twice by a submission that waits for memory values runs once")
                    });
                }
            }
            continue;
        }
        let spare = if lazy() {
            None
        } else {
            let Some(fresh) = fresh_list() else {
                continue;
            };
            // A new host list is open; the title's next call on its list is a
            // reset, which finds it so (or wants it closed).
            fresh.leave_open();
            Some(fresh)
        };
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(host) = std::mem::replace(&mut list.host, spare) else {
            continue;
        };
        // (Submitted again without a reset: it runs closed, empty.)
        host.close_if_left_open();
        let earlier = std::mem::take(&mut list.earlier);
        let gate = std::mem::take(&mut list.gate);
        let uploads = std::mem::take(&mut *list.uploads.lock().unwrap_or_else(|e| e.into_inner()));
        let state = std::mem::take(&mut *list.state.lock().unwrap_or_else(|e| e.into_inner()));
        let single = earlier.is_empty() && gate.is_empty();
        let mut pieces: Vec<(Vec<ValueWait>, Detached)> = earlier
            .into_iter()
            .map(|part| {
                (
                    part.waits,
                    Detached {
                        host: part.host,
                        _uploads: Vec::new(),
                        _state: Default::default(),
                    },
                )
            })
            .collect();
        pieces.push((
            gate,
            Detached {
                host,
                _uploads: uploads,
                _state: state,
            },
        ));
        let mut last = None;
        for (waits, detached) in pieces {
            if !waits.is_empty() {
                parts.push((waits, Vec::new(), Vec::new()));
            }
            let entry = parts.len() - 1;
            let (_, taken, order) = &mut parts[entry];
            let place = taken.len();
            order.push(place);
            taken.push(detached);
            last = Some((entry, place));
        }
        seen.insert(this, if single { last } else { None });
    }
    // (The first entry is empty if the first list begins with a wait.)
    parts.retain(|(_, taken, _)| !taken.is_empty());
    parts
}

/// Takes the host sides of submitted lists (each once, however often the
/// submission names it) and leaves each list a new, closed host list for
/// its next reset: what was taken, and which of them run in what order.
#[cfg(windows)]
pub(crate) fn detach(lists: &[This]) -> (Vec<Detached>, Vec<usize>) {
    let mut taken: Vec<(This, Detached)> = Vec::new();
    let mut at: ListMap<usize> = ListMap::with_capacity_and_hasher(lists.len(), Default::default());
    let mut order = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some(&i) = at.get(&this) {
            order.push(i);
            continue;
        }
        let spare = if lazy() {
            None
        } else {
            let Some(fresh) = fresh_list() else {
                continue;
            };
            // A new host list is open; the title's next call on its list is a
            // reset, which finds it so (or wants it closed).
            fresh.leave_open();
            Some(fresh)
        };
        let list = this.cast_mut().cast::<List>();
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let (host, uploads, state) = unsafe {
            let Some(host) = std::mem::replace(&mut (*list).host, spare) else {
                continue;
            };
            // (Submitted again without a reset: it runs closed, empty.)
            host.close_if_left_open();
            let uploads =
                std::mem::take(&mut *(*list).uploads.lock().unwrap_or_else(|e| e.into_inner()));
            let state =
                std::mem::take(&mut *(*list).state.lock().unwrap_or_else(|e| e.into_inner()));
            (host, uploads, state)
        };
        let place = taken.len();
        at.insert(this, place);
        order.push(place);
        taken.push((
            this,
            Detached {
                host,
                _uploads: uploads,
                _state: state,
            },
        ));
    }
    (taken.into_iter().map(|(_, d)| d).collect(), order)
}

pub(crate) extern "system" fn create_allocator(
    _: This,
    kind: u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    let allocator = Box::new(Allocator {
        object: Object::new(&ALLOCATOR_FUNCTIONS),
        kind,
    });
    object::hand_out(ALLOCATOR, allocator, iid, &ALLOCATOR_IIDS, out)
}

/// Lists start open, as in D3D12.
pub(crate) extern "system" fn create_list(
    _: This,
    _nodes: u32,
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    new_list(kind, allocator, pipeline, iid, out)
}

/// The console's list creation: type, flags, node mask and barrier batch
/// size in a description.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ListDesc {
    kind: u32,
    flags: u32,
    nodes: u32,
    barrier_batch: u32,
}

pub(crate) extern "system" fn create_list_x(
    _: This,
    desc: *const ListDesc,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "console command list");
    new_list(desc.kind, allocator, pipeline, iid, out)
}

/// `pipeline` is the list's initial pipeline (null: none), bound until the
/// title sets another, as after a reset.
fn new_list(
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    tracing::debug!(kind, "command list");
    #[cfg(windows)]
    if thin::on() {
        let mut list = boxed(kind, pipeline, true);
        list.thin.begin(kind, pipeline);
        return object::hand_out(LIST, list, iid, &LIST_IIDS, out);
    }
    object::hand_out(LIST, boxed(kind, pipeline, false), iid, &LIST_IIDS, out)
}

/// A list; with `thin` one whose calls are written down (it has no host list).
fn boxed(kind: u32, pipeline: This, thin: bool) -> Box<List> {
    #[cfg(not(windows))]
    let _ = thin;
    let list = Box::new(List {
        object: match (crate::device::newer(), thin) {
            (true, false) => Object::new(&NEWER_LIST_FUNCTIONS),
            (false, false) => Object::new(&LIST_FUNCTIONS),
            #[cfg(windows)]
            (true, true) => Object::new(&NEWER_THIN_FUNCTIONS),
            #[cfg(windows)]
            (false, true) => Object::new(&THIN_FUNCTIONS),
            #[cfg(not(windows))]
            _ => Object::new(&LIST_FUNCTIONS),
        },
        kind,
        put: [0; 5],
        reserved: [0; 64],
        graphics_root_headers: [0; 128],
        compute_root_headers: [0; 128],
        pipeline_shadow: [0; 8],
        newer: [0; 256],
        uploads: Default::default(),
        closed: AtomicBool::new(false),
        #[cfg(windows)]
        host: crate::host::host().filter(|_| !thin).and_then(|h| match h.new_list() {
            Ok(list) => Some(list),
            Err(e) => {
                tracing::warn!(error = %e, "no host command list");
                None
            }
        }),
        #[cfg(windows)]
        state: {
            let mut state = crate::draw::State::default();
            state.set_pipeline(pipeline);
            std::sync::Mutex::new(state)
        },
        #[cfg(windows)]
        earlier: Vec::new(),
        #[cfg(windows)]
        gate: Vec::new(),
        #[cfg(windows)]
        thin: Default::default(),
    });
    #[cfg(not(windows))]
    let _ = pipeline;
    list
}

extern "system" fn allocator_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ALLOCATOR_IIDS).then_some(this);
    object::answer(ALLOCATOR, iid, found, out)
}
extern "system" fn allocator_release(this: This) -> u32 {
    object::release_boxed::<Allocator>(this)
}
/// Nothing is recorded, so there is nothing to free.
extern "system" fn allocator_reset(_: This) -> HRESULT {
    S_OK
}

extern "system" fn list_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(LIST, iid, object::is(iid, &LIST_IIDS).then_some(this), out)
}
extern "system" fn list_release(this: This) -> u32 {
    object::release_boxed::<List>(this)
}
extern "system" fn list_type(this: This) -> u32 {
    // SAFETY: `this` is one of our lists.
    unsafe { (*this.cast::<List>()).kind }
}
/// `VICTORY_LIST_PUT_CHECK=1`: logs the first time a list's put pointer
/// or a limit is not zero at its Close, Reset or submission, with the
/// title's caller; `=2` also sets them back to zero. Off: 0.
fn put_check() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_LIST_PUT_CHECK").as_deref() {
        Ok("1") => 1,
        Ok("2") => 2,
        _ => 0,
    })
}

/// [`put_check`] for each list at `at`, called from the title's own call.
#[inline(never)]
pub(crate) fn check_put(lists: &[This], at: &str) {
    let on = put_check();
    if on == 0 {
        return;
    }
    static SEEN: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    for &this in lists {
        if this.is_null() {
            continue;
        }
        let list = this.cast_mut().cast::<List>();
        // SAFETY: one of our lists; the title's inlined code writes these
        // words behind our back, so they are read as memory.
        let put = unsafe { std::ptr::read_volatile(&raw const (*list).put) };
        if put == [0; 5] {
            continue;
        }
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&(this as usize)) {
            seen.push(this as usize);
            tracing::warn!(
                at,
                list = ?this,
                // SAFETY: as above.
                kind = unsafe { (*list).kind },
                put = format_args!("{:#x?}", put),
                caller = crate::object::caller(2),
                zeroed = on == 2,
                "a list's put pointer or limit is not zero"
            );
        }
        if on == 2 {
            // SAFETY: as above.
            unsafe { std::ptr::write_volatile(&raw mut (*list).put, [0; 5]) };
        }
    }
}

extern "system" fn close(this: This) -> HRESULT {
    let _called = crate::timeline::span("the title's Close");
    check_put(&[this], "Close");
    if !this.is_null() {
        // SAFETY: the title passes one of our lists.
        unsafe { &*this.cast::<List>() }
            .closed
            .store(true, Ordering::Relaxed);
    }
    #[cfg(windows)]
    {
        crate::descriptor::host::clear_list_views();
        if let Some(host) = host_list(this) {
            reconcile_subresource_states(host);
            host.close();
        }
    }
    S_OK
}
extern "system" fn reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    let _called = crate::timeline::span("the title's list Reset");
    #[cfg(windows)]
    crate::descriptor::host::clear_list_views();
    check_put(&[this], "Reset");
    // A wait recorded and never submitted goes with the recording.
    VALUE_WAITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&(list, _)| list != this as usize);
    // Every submission of the list has run (submissions are waited for).
    // SAFETY: the title passes one of our lists.
    unsafe { &(*this.cast::<List>()).uploads }
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    // The parts of a recording that was cut and never submitted go with it
    // (a submission takes the parts it runs).
    #[cfg(windows)]
    {
        // SAFETY: the title passes one of our lists, and neither records
        // into it nor submits it during its reset.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        for part in &list.earlier {
            clear_subresource_states(&part.host);
        }
        list.earlier.clear();
        list.gate.clear();
        // Left without a host list at its submission (`lazy`): it takes one
        // now, as a submission would have left it.
        if list.host.is_none()
            && let Some(fresh) = fresh_list()
        {
            fresh.leave_open();
            list.host = Some(fresh);
        }
    }
    #[cfg(windows)]
    with_state(this, |host, state| {
        clear_subresource_states(host);
        host.reset();
        state.reset(pipeline);
    });
    // SAFETY: the title passes one of our lists.
    unsafe { &*this.cast::<List>() }
        .closed
        .store(false, Ordering::Relaxed);
    crate::pipeline::bound(pipeline);
    S_OK
}

extern "system" fn clear_state(this: This, pipeline: This) {
    const DIRECT: u32 = 0;
    const COMPUTE: u32 = 2;
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists.
    let list = unsafe { &*this.cast::<List>() };
    if !matches!(list.kind, DIRECT | COMPUTE) || list.closed.load(Ordering::Relaxed) {
        return;
    }
    #[cfg(windows)]
    with_state(this, |host, state| {
        // SAFETY: the current host segment is open. Draws and dispatches
        // bind the translated pipeline on demand.
        unsafe { host.list.ClearState(None) };
        state.clear_state(pipeline);
    });
    crate::pipeline::bound(pipeline);
}

/// A resource barrier as titles pass it: type, flags, then a resource and
/// either a subresource and two states (transition) or a second resource
/// (aliasing). The same layout as the host's.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Barrier {
    kind: u32,
    flags: u32,
    first: This,
    second: u64,
    last: u64,
}

/// The host textures a UAV barrier the title records on `resource` is put
/// on: the twins its shaders write. A one-plane depth texture has one colour
/// twin; a depth-stencil texture has one for its stencil plane and one for its
/// depth plane, so the barrier waits for both.
#[cfg(windows)]
pub(crate) fn uav_barrier_twins(
    resource: This,
) -> Vec<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    let mut twins = Vec::new();
    if resource.is_null() {
        return twins;
    }
    if let Some(twin) = crate::resource::twin_resource(resource) {
        twins.push(twin);
    }
    if let Some(plane) = crate::resource::twin_plane_resource(resource) {
        twins.push(plane);
    }
    twins
}

/// The barriers on host resources `b` makes, pushed to `out`: none if it
/// names a resource the host GPU does not have (buffers so far).
#[cfg(windows)]
fn host_barriers(list: &crate::host::HostList, b: &Barrier, out: &mut Vec<Barrier>) {
    use windows::core::Interface;
    let host = |r: This| crate::resource::host_resource(r).map(|h| h.as_raw().cast_const().cast());
    match b.kind {
        0 => {
            // A split barrier's first half: its second half transitions.
            const BEGIN_ONLY: u32 = 1;
            if b.flags & BEGIN_ONLY != 0 {
                return;
            }
            let subresource = (b.second & 0xffff_ffff) as u32;
            let wanted = crate::host::texture_state(b.last as u32);
            transition_texture_subresource(list, b.first, subresource, wanted, |b| out.push(b));
        }
        1 => {
            let first = if b.first.is_null() {
                Some(b.first)
            } else {
                host(b.first)
            };
            let second = if b.second == 0 {
                Some(0)
            } else {
                host(b.second as This).map(|h| h as u64)
            };
            if let (Some(first), Some(second)) = (first, second) {
                out.push(Barrier { first, second, ..*b });
            }
        }
        2 => twin_barriers(Some(list), b, out),
        _ => {}
    }
}

/// The barriers a UAV barrier `b` records: on the twins of the resource its
/// shaders write, or on `b` itself for one that names every resource.
#[cfg(windows)]
fn twin_barriers(list: Option<&crate::host::HostList>, b: &Barrier, out: &mut Vec<Barrier>) {
    use windows::core::Interface;
    if b.first.is_null() {
        out.push(*b);
        return;
    }
    let twins = uav_barrier_twins(b.first);
    if twins.is_empty() {
        if let Some(first) = crate::resource::host_resource(b.first) {
            out.push(Barrier {
                first: first.as_raw().cast_const().cast(),
                ..*b
            });
        }
        return;
    }
    for twin in twins {
        let raw = twin.as_raw().cast_const().cast();
        if let Some(list) = list {
            list.keep(&twin);
        }
        out.push(Barrier { first: raw, ..*b });
    }
}

/// The host textures a UAV barrier on `resource` is recorded on, as their
/// addresses: the mapping `barrier` uses, for tests.
#[cfg(all(test, windows))]
pub(crate) fn uav_barrier_targets(resource: This) -> Vec<usize> {
    let b = Barrier {
        kind: 2,
        flags: 0,
        first: resource,
        second: 0,
        last: 0,
    };
    let mut out = Vec::new();
    twin_barriers(None, &b, &mut out);
    out.iter().map(|b| b.first as usize).collect()
}

/// An unordered access barrier on every resource: earlier shader writes
/// finish before later work reads or writes.
const UAV_BARRIER: Barrier = Barrier {
    kind: 2,
    flags: 0,
    first: std::ptr::null(),
    second: 0,
    last: 0,
};

/// Whether a full wait recorded now in the title list `this` has anything
/// to wait for (`crate::draw::State::wait_needed`).
#[cfg(windows)]
fn wait_needed(this: This) -> bool {
    let mut needed = true;
    with_state(this, |list, state| needed = state.wait_needed(list));
    needed
}

/// `VICTORY_BARRIER_STATS`: the title's wait for shader writes just recorded on `this`
/// (`global`: for every resource).
#[cfg(windows)]
fn title_wait(this: This, global: bool) {
    if crate::barstat::on() {
        with_state(this, |_, state| state.bar.wait(global));
    }
}

/// `VICTORY_WAIT_SHARE=1`: a full wait of the title is left out when the
/// call recorded before it on the same host list was a full wait too, with
/// only bindings since (pipeline, tables, views, constants, fixed function
/// state): no shader ran that a second wait could order. Only in lists whose
/// calls are written down ([`thin`]), where every call between the two is
/// seen ([`thin::binds_only`]).
fn wait_share() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_WAIT_SHARE").as_deref() == Ok("1"))
}

thread_local! {
    /// While a written-down list is made ([`thin`]) with `wait_share`: the
    /// host list whose last recorded call was a full wait, 0 if the last
    /// was other work. `None` otherwise.
    static QUIET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Whether a full wait on `list` can be left out (`wait_share`). If not,
/// the one about to be recorded is noted.
#[cfg(windows)]
fn wait_shared(list: &crate::host::HostList) -> bool {
    use windows::core::Interface;
    let at = list.list.as_raw() as usize;
    match QUIET.get() {
        Some(q) if q == at => {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::WaitsLeftOut, 1);
            true
        }
        Some(_) => {
            QUIET.set(Some(at));
            false
        }
        None => false,
    }
}

/// `VICTORY_UAV_FOLD=1`: the unordered access barriers of one title call
/// fold into one on every resource when it has one (or names a buffer,
/// [`barrier`]), and none is kept when nothing that writes was recorded in
/// the list since our last full wait (as `VICTORY_QUIET_WAITS` for the
/// title's own). Off by default; the census is counted either way.
pub(crate) fn uav_fold() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_UAV_FOLD").as_deref() == Ok("1"))
}

/// Leaves out the unordered access barriers of `host` that `wrote` (a
/// shader, copy or clear since the last full wait) and `all` (a wait for
/// every resource asked for besides) make needless, keeping the rest in
/// order at the front. How many stay, and whether one on every resource
/// goes after them.
fn fold_uavs(host: &mut [Barrier], wrote: bool, all: bool) -> (usize, bool) {
    let all = wrote && (all || host.iter().any(|b| b.kind == 2 && b.first.is_null()));
    let mut n = 0;
    for i in 0..host.len() {
        if host[i].kind == 2 && (all || !wrote) {
            continue;
        }
        host[n] = host[i];
        n += 1;
    }
    (n, all)
}

/// The census of [`uav_fold`] for a call's host barriers, with a wait for
/// buffers asked for or not.
#[cfg(feature = "diagnostics")]
fn uav_census(host: &[Barrier], buffers: bool, wrote: bool) {
    use crate::copystat::{C, add};
    let globals = host.iter().filter(|b| b.kind == 2 && b.first.is_null()).count() as u64;
    let named = host.iter().filter(|b| b.kind == 2 && !b.first.is_null()).count() as u64;
    add(C::UavGlobals, globals);
    add(C::UavOnResources, named);
    let waits = globals + named + u64::from(buffers);
    if !wrote {
        add(C::UavQuiet, waits);
    } else if globals > 0 || buffers {
        add(C::UavFolded, waits - 1);
    }
}

/// How many of a call's host barriers stay, and whether a wait for every
/// resource goes after them: for buffers as before, or as [`uav_fold`] says.
#[cfg(windows)]
fn uav_waits(this: This, list: &crate::host::HostList, host: &mut [Barrier], on_buffers: bool) -> (usize, bool) {
    let named = on_buffers || host.iter().any(|b| b.kind == 2);
    let mut wrote = true;
    if named && (uav_fold() || cfg!(feature = "diagnostics")) {
        with_state(this, |list, state| wrote = state.wrote_since_wait(list));
    }
    #[cfg(feature = "diagnostics")]
    if named {
        uav_census(host, on_buffers, wrote);
    }
    if !uav_fold() {
        let all = on_buffers && wait_needed(this) && (!host.is_empty() || !wait_shared(list));
        #[cfg(feature = "diagnostics")]
        if all {
            crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
        }
        return (host.len(), all);
    }
    let (n, all) = fold_uavs(host, wrote, on_buffers);
    let all = all && (n > 0 || !wait_shared(list));
    if all {
        with_state(this, |_, state| state.waited());
        #[cfg(feature = "diagnostics")]
        if on_buffers {
            crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
        }
    }
    (n, all)
}

/// Returns the console's barrier "actions" (none).
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && !barriers.is_null()
    {
        if count > 0 {
            with_state(this, |_, state| state.synced());
        }
        // SAFETY: the title passes `count` barriers.
        let barriers = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        // Buffers have host copies, not resources the barrier can name:
        // a barrier on one waits for every shader write before it.
        let on_buffers = barriers.iter().any(|b| {
            b.kind != 1 && !b.first.is_null() && crate::resource::buffer_bytes(b.first).is_some()
        });
        let submit = |slice: &[Barrier]| {
            if slice.iter().any(|h| h.kind == 2) {
                title_wait(this, slice.iter().any(|h| h.kind == 2 && h.first.is_null()));
            }
            if slice.is_empty() {
                return;
            }
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            const _: () = assert!(size_of::<Barrier>() == size_of::<D3D12_RESOURCE_BARRIER>());
            // SAFETY: the same layout; borrowed resource pointers, never
            // released through this slice.
            let host = unsafe {
                std::slice::from_raw_parts(
                    slice.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                    slice.len(),
                )
            };
            // SAFETY: an open list and live resources.
            unsafe { crate::barstat::rb(&list.list, host) };
        };
        // With `VICTORY_NARROW_BARRIERS` (`legacy`), skip read-only buffer
        // transitions and split-barrier begins, and scope write-involving
        // buffer barriers to all overlapping host buffer copies.
        if crate::host::place::narrow_legacy() {
            let mut host: Vec<Barrier> = Vec::with_capacity(barriers.len());
            for b in barriers {
                host_barriers(list, b, &mut host);
            }
            use std::sync::atomic::Ordering::Relaxed;
            use windows::Win32::Graphics::Direct3D12::*;
            use windows::core::Interface;
            const BEGIN_ONLY: u32 = 1;
            let enhanced = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
            let (mut skipped, mut narrowed, mut need_global) = (0u64, 0u64, false);
            let mut enhanced_bufs: Vec<D3D12_BUFFER_BARRIER> = Vec::new();
            let mut seen_bufs: Vec<This> = Vec::new();
            for b in barriers {
                if b.kind == 1 || b.first.is_null() {
                    continue;
                }
                let Some((data, size)) = crate::resource::buffer_bytes(b.first) else {
                    continue;
                };
                if b.kind == 0
                    && (b.flags & BEGIN_ONLY != 0
                        || !buffer_transition_needs_uav((b.second >> 32) as u32, b.last as u32))
                {
                    skipped += 1;
                    continue;
                }
                let shadows = crate::shadow::peek_overlapping(data as u64, size);
                if !shadows.is_empty() {
                    for shadow in shadows {
                        let raw = shadow.buffer.as_raw().cast_const().cast();
                        if enhanced {
                            if !seen_bufs.contains(&raw) {
                                seen_bufs.push(raw);
                                list.keep(&shadow.buffer);
                                enhanced_bufs.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC_ALL,
                                    SyncAfter: D3D12_BARRIER_SYNC_ALL,
                                    AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                                    AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                                    pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        } else if !host.iter().any(|h| h.kind == 2 && h.first == raw) {
                            list.keep(&shadow.buffer);
                            host.push(Barrier {
                                kind: 2,
                                flags: 0,
                                first: raw,
                                second: 0,
                                last: 0,
                            });
                        }
                    }
                    narrowed += 1;
                } else {
                    need_global = true;
                }
            }
            if skipped > 0 {
                crate::host::place::NARROW_STATS[4].fetch_add(skipped, Relaxed);
            }
            if narrowed > 0 {
                crate::host::place::NARROW_STATS[5].fetch_add(narrowed, Relaxed);
            }
            if !enhanced_bufs.is_empty() {
                let emitted = if let Some(list7) = list.list7() {
                    let group = [D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: enhanced_bufs.len() as u32,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: enhanced_bufs.as_ptr(),
                        },
                    }];
                    // SAFETY: open list; buffer resources are kept alive on `list` and in `enhanced_bufs`.
                    unsafe { list7.Barrier(&group) };
                    true
                } else {
                    false
                };
                for b in &mut enhanced_bufs {
                    // SAFETY: each entry was created with `ManuallyDrop::new(Some(clone))` once.
                    unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
                }
                if !emitted {
                    need_global = true;
                }
            }
            if need_global {
                host.push(UAV_BARRIER);
                crate::host::place::NARROW_STATS[6].fetch_add(1, Relaxed);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
            }
            submit(&host);
        } else {
            // Every other batch goes through one list, short ones too: with
            // the second wave, a stack array for short batches made foliage
            // vanish. Seen in play, not yet understood.
            let mut host: Vec<Barrier> = Vec::with_capacity(barriers.len());
            for b in barriers {
                host_barriers(list, b, &mut host);
            }
            let (kept, all) = uav_waits(this, list, &mut host, on_buffers);
            host.truncate(kept);
            if all {
                host.push(UAV_BARRIER);
            }
            submit(&host);
        }
    }
    0
}

/// Whole-resource subresource sentinel (`D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES`).
pub(crate) const ALL_SUBRESOURCES: u32 = 0xffff_ffff;

/// Lazy per-texture resource state tracker: stays a single `Uniform` state
/// until a per-subresource transition diverges, and collapses back to `Uniform`
/// once all subresources converge again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResourceState {
    Uniform(u32),
    Inline { len: u8, subs: [u32; 16] },
    PerSubresource(Vec<u32>),
}

impl ResourceState {
    pub(crate) fn new(state: u32) -> Self {
        Self::Uniform(state)
    }

    #[allow(dead_code)]
    pub(crate) fn state_of(&self, subresource: u32) -> u32 {
        let i = subresource as usize;
        match self {
            Self::Uniform(s) => *s,
            Self::Inline { len, subs } => if i < usize::from(*len) { subs[i] } else { 0 },
            Self::PerSubresource(subs) => subs.get(i).copied().unwrap_or(0),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_uniform(&self) -> bool {
        matches!(self, Self::Uniform(_))
    }

    /// Zero-allocation visitor transitioning `subresource` (or `ALL_SUBRESOURCES`)
    /// to `wanted`. Out-of-range subresources (`>= total_subresources`) are dropped
    /// so shrunken host textures (`copy.base > 0`) never emit invalid D3D12 barriers.
    pub(crate) fn transition_each(
        &mut self,
        subresource: u32,
        wanted: u32,
        total_subresources: usize,
        mut emit: impl FnMut(u32, u32, u32),
    ) {
        if subresource == ALL_SUBRESOURCES {
            match self {
                Self::Uniform(cur) => {
                    let before = *cur;
                    if before != wanted {
                        *cur = wanted;
                        emit(ALL_SUBRESOURCES, before, wanted);
                    }
                }
                Self::Inline { len, subs } => {
                    for (idx, &before) in subs[..usize::from(*len)].iter().enumerate() {
                        if before != wanted {
                            emit(idx as u32, before, wanted);
                        }
                    }
                    *self = Self::Uniform(wanted);
                }
                Self::PerSubresource(subs) => {
                    for (idx, &before) in subs.iter().enumerate() {
                        if before != wanted {
                            emit(idx as u32, before, wanted);
                        }
                    }
                    *self = Self::Uniform(wanted);
                }
            }
            return;
        }
        let idx = subresource as usize;
        let count = total_subresources.max(1);
        if idx >= count {
            return;
        }
        match self {
            Self::Uniform(cur) => {
                let before = *cur;
                if before == wanted {
                    return;
                }
                if count == 1 {
                    *cur = wanted;
                } else if count <= 16 {
                    let mut subs = [before; 16];
                    subs[idx] = wanted;
                    *self = Self::Inline { len: count as u8, subs };
                } else {
                    let mut subs = vec![before; count];
                    subs[idx] = wanted;
                    *self = Self::PerSubresource(subs);
                }
                emit(subresource, before, wanted);
            }
            Self::Inline { len, subs } => {
                let n = usize::from(*len);
                if idx >= n {
                    return;
                }
                let before = subs[idx];
                if before == wanted {
                    return;
                }
                subs[idx] = wanted;
                if subs[..n].iter().all(|&s| s == wanted) {
                    *self = Self::Uniform(wanted);
                }
                emit(subresource, before, wanted);
            }
            Self::PerSubresource(subs) => {
                if idx >= subs.len() {
                    return;
                }
                let before = subs[idx];
                if before == wanted {
                    return;
                }
                subs[idx] = wanted;
                if subs.iter().all(|&s| s == wanted) {
                    *self = Self::Uniform(wanted);
                }
                emit(subresource, before, wanted);
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn transition(
        &mut self,
        subresource: u32,
        wanted: u32,
        total_subresources: usize,
    ) -> Vec<(u32, u32, u32)> {
        let mut out = Vec::new();
        self.transition_each(subresource, wanted, total_subresources, |s, b, a| out.push((s, b, a)));
        out
    }
}

#[cfg(windows)]
struct SubresourceEntry {
    resource: This,
    texture_raw: usize,
    uniform_end: u32,
    total_subs: u32,
    state: ResourceState,
}

// SAFETY: `SubresourceEntry` only stores raw pointers used as identity keys
// for textures kept alive on the owning `HostList` until `close`/`reset`.
#[cfg(windows)]
unsafe impl Send for SubresourceEntry {}

#[cfg(windows)]
type ListSubresourceMap = std::collections::HashMap<usize, (u64, std::collections::HashMap<usize, SubresourceEntry>)>;

#[cfg(windows)]
#[repr(align(64))]
struct SubresourceShard(std::sync::Mutex<Option<ListSubresourceMap>>);

#[cfg(windows)]
const SUBRESOURCE_SHARDS: usize = 64;

#[cfg(windows)]
static SUBRESOURCE_STATES: [SubresourceShard; SUBRESOURCE_SHARDS] =
    [const { SubresourceShard(std::sync::Mutex::new(None)) }; SUBRESOURCE_SHARDS];

#[cfg(windows)]
#[inline]
fn lock_subresource_shard(list_key: usize) -> std::sync::MutexGuard<'static, Option<ListSubresourceMap>> {
    SUBRESOURCE_STATES[(list_key >> 6) % SUBRESOURCE_SHARDS]
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(windows)]
fn texture_subresource_count(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> usize {
    // SAFETY: live D3D12 resource.
    let desc = unsafe { texture.GetDesc() };
    let mips = usize::from(desc.MipLevels.max(1));
    let slices = if desc.Dimension.0 == 4 {
        1usize
    } else {
        usize::from(desc.DepthOrArraySize.max(1))
    };
    // Two-plane depth/stencil formats (D24_UNORM_S8_UINT, D32_FLOAT_S8X24_UINT, and typeless).
    let planes = match desc.Format.0 {
        19 | 20 | 21 | 22 | 44 | 45 | 46 | 47 => 2usize,
        _ => 1usize,
    };
    mips.saturating_mul(slices).saturating_mul(planes).max(1)
}

#[cfg(windows)]
fn clear_subresource_states(list: &crate::host::HostList) {
    let key = std::ptr::from_ref(list) as usize;
    let mut shard = lock_subresource_shard(key);
    if let Some(lists) = shard.as_mut() {
        if lists.len() > 16 {
            lists.remove(&key);
        } else if let Some((_, map)) = lists.get_mut(&key) {
            map.clear();
        }
    }
}

#[cfg(windows)]
fn reconcile_subresource_states(list: &crate::host::HostList) {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
    let key = std::ptr::from_ref(list) as usize;
    let mut barriers: Vec<Barrier> = Vec::new();
    {
        let mut shard = lock_subresource_shard(key);
        let Some((_, entries)) = shard.as_mut().and_then(|lists| lists.get_mut(&key)) else {
            return;
        };
        for entry in entries.values_mut() {
            if entry.state.is_uniform() {
                continue;
            }
            let target = entry.uniform_end;
            let raw = entry.texture_raw as This;
            entry.state.transition_each(ALL_SUBRESOURCES, target, 1, |sub, before, after| {
                barriers.push(Barrier {
                    kind: 0,
                    flags: 0,
                    first: raw,
                    second: u64::from(sub) | (u64::from(before) << 32),
                    last: u64::from(after),
                });
            });
            let _ = entry.resource;
        }
        entries.clear();
    }
    if !barriers.is_empty() {
        // SAFETY: `Barrier` has identical layout to `D3D12_RESOURCE_BARRIER`;
        // all tracked textures are kept alive by `list`.
        let host = unsafe {
            std::slice::from_raw_parts(
                barriers.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                barriers.len(),
            )
        };
        // SAFETY: open command list and live resources.
        unsafe { crate::barstat::rb(&list.list, host) };
    }
}

#[cfg(windows)]
fn transition_texture_subresource(
    list: &crate::host::HostList,
    resource: This,
    subresource: u32,
    wanted: u32,
    mut emit_barrier: impl FnMut(Barrier),
) {
    use windows::core::Interface;
    let Some(texture) = crate::resource::host_resource(resource) else {
        return;
    };
    let Some(subresource) = crate::resource::translate_host_subresource(resource, subresource, texture) else {
        return;
    };
    let legal = crate::host::legal_state(texture, wanted);
    let tex_raw = texture.as_raw() as usize;
    let tex_ptr: This = texture.as_raw().cast_const().cast();
    let list_key = std::ptr::from_ref(list) as usize;
    let epoch = list.epoch();

    {
        let mut shard = lock_subresource_shard(list_key);
        let lists = shard.get_or_insert_with(Default::default);
        let (stored_epoch, map) = lists.entry(list_key).or_insert_with(|| (epoch, Default::default()));
        if *stored_epoch != epoch {
            *stored_epoch = epoch;
            map.clear();
        }
        if let Some(entry) = map.get_mut(&tex_raw) {
            let total_subs = if subresource == ALL_SUBRESOURCES {
                1
            } else if entry.total_subs != 0 {
                entry.total_subs as usize
            } else {
                let n = texture_subresource_count(texture);
                entry.total_subs = n as u32;
                n
            };
            let mut local_buf = [Barrier { kind: 0, flags: 0, first: std::ptr::null(), second: 0, last: 0 }; 16];
            let mut local_len = 0usize;
            let mut extra: Option<Vec<Barrier>> = None;
            entry.state.transition_each(subresource, legal, total_subs, |sub, before, after| {
                let b = Barrier {
                    kind: 0,
                    flags: 0,
                    first: tex_ptr,
                    second: u64::from(sub) | (u64::from(before) << 32),
                    last: u64::from(after),
                };
                if local_len < local_buf.len() {
                    local_buf[local_len] = b;
                    local_len += 1;
                } else {
                    extra.get_or_insert_with(Vec::new).push(b);
                }
            });
            if subresource == ALL_SUBRESOURCES {
                entry.uniform_end = legal;
            }
            drop(shard);
            if subresource == ALL_SUBRESOURCES {
                let _ = list.transition(resource, legal);
            }
            for b in &local_buf[..local_len] {
                emit_barrier(*b);
            }
            if let Some(extra) = extra {
                for b in extra {
                    emit_barrier(b);
                }
            }
            return;
        }
    }

    // First touch of this texture on `list`: register with `HostList::transition`
    // so its prelude brings the texture into the initial state.
    let total_subs = if subresource == ALL_SUBRESOURCES {
        0u32
    } else {
        texture_subresource_count(texture) as u32
    };
    let initial_target = if subresource == ALL_SUBRESOURCES {
        legal
    } else {
        // Keep `uniform_end` and `HostList`'s end-of-list state aligned cleanly.
        legal
    };
    let initial = if let Some((_, before)) = list.transition(resource, initial_target) {
        emit_barrier(Barrier {
            kind: 0,
            flags: 0,
            first: tex_ptr,
            second: u64::from(ALL_SUBRESOURCES) | (u64::from(before) << 32),
            last: u64::from(initial_target),
        });
        initial_target
    } else {
        initial_target
    };
    let mut shard = lock_subresource_shard(list_key);
    let lists = shard.get_or_insert_with(Default::default);
    let (_, map) = lists.entry(list_key).or_insert_with(|| (epoch, Default::default()));
    map.insert(
        tex_raw,
        SubresourceEntry {
            resource,
            texture_raw: tex_raw,
            uniform_end: initial,
            total_subs,
            state: ResourceState::new(initial),
        },
    );
}

/// Moves a title texture's host copy (all subresources) to `state` in the list, if needed.
#[cfg(windows)]
pub(crate) fn ensure_state(list: &crate::host::HostList, resource: This, state: u32) {
    ensure_subresource_state(list, resource, ALL_SUBRESOURCES, state);
}

/// Moves a single subresource (or `ALL_SUBRESOURCES`) of a title texture's host
/// copy to `state` in the list, preserving sibling subresource states without
/// heap allocation for common <=16-mip 2D textures.
#[cfg(windows)]
pub(crate) fn ensure_subresource_state(
    list: &crate::host::HostList,
    resource: This,
    subresource: u32,
    state: u32,
) {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
    let mut stack = [Barrier { kind: 0, flags: 0, first: std::ptr::null(), second: 0, last: 0 }; 16];
    let mut len = 0usize;
    let mut spill: Option<Vec<Barrier>> = None;
    transition_texture_subresource(list, resource, subresource, state, |b| {
        if let Some(v) = spill.as_mut() {
            v.push(b);
        } else if len < stack.len() {
            stack[len] = b;
            len += 1;
        } else {
            let mut v = Vec::with_capacity(32);
            v.extend_from_slice(&stack);
            v.push(b);
            spill = Some(v);
        }
    });
    let slice: &[Barrier] = match spill.as_deref() {
        Some(v) => v,
        None => &stack[..len],
    };
    if !slice.is_empty() {
        // SAFETY: `Barrier` matches `D3D12_RESOURCE_BARRIER`; resources are kept alive on `list`.
        let host = unsafe {
            std::slice::from_raw_parts(
                slice.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                slice.len(),
            )
        };
        // SAFETY: an open list and live texture(s).
        unsafe { crate::barstat::rb(&list.list, host) };
    }
}

#[cfg(windows)]
const COPY_DEST: u32 = 0x400;
#[cfg(windows)]
const COPY_SOURCE: u32 = 0x800;

/// `len` bytes at `offset` of a title buffer, if they are inside it.
#[cfg(windows)]
fn buffer_range(buffer: This, offset: u64, len: u64) -> Option<*mut u8> {
    let (data, size) = crate::resource::buffer_bytes(buffer)?;
    let end = offset.checked_add(len)?;
    if end > size {
        tracing::warn!(offset, len, size, "copy outside its buffer");
        return None;
    }
    // SAFETY: inside the buffer, checked above.
    Some(unsafe { data.add(offset as usize) })
}

/// A copy of title memory that `list` records: on the card at its place in
/// the list ([`crate::host::HostList::place_copy`]), or at submission.
#[cfg(windows)]
fn buffer_copy(this: This, list: &crate::host::HostList, to: *mut u8, from: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let placed = list.place_copy(to as usize, from as usize, len);
    let late = !placed && crate::host::place::late_size_copy(to as usize, from as usize, len);
    if placed {
        with_state(this, |_, state| state.copied());
    } else if late {
        list.defer_write(to, Written::From(from as u64), len);
    } else {
        list.defer_copy(to, from, len);
    }
}

/// Buffer to buffer: both are host memory, copied at submission.
extern "system" fn copy_buffer_region(
    this: This,
    dst: This,
    dst_offset: u64,
    src: This,
    src_offset: u64,
    len: u64,
) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let Some(to) = buffer_range(dst, dst_offset, len)
        && let Some(from) = buffer_range(src, src_offset, len)
    {
        buffer_copy(this, list, to, from, len as usize);
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_offset, src, src_offset, len);
}

/// Whether one of two resources is a target in a stand-in format and the
/// other is not ([`crate::resource::target_format`]): their texels differ
/// in size, so the host cannot copy between them (logged once).
#[cfg(windows)]
fn unlike(dst: This, src: This) -> bool {
    let unlike = crate::resource::stands_in(dst) != crate::resource::stands_in(src);
    if unlike {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(?dst, ?src, "copy between a stand-in target and title-format texels skipped")
        });
    }
    unlike
}

/// Copies left out because both sides were one host texture
/// ([`copy_resource`], [`copy_texture_region`]), since the start.
#[cfg(windows)]
pub(crate) static SELF_COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The steps of one [`copy_texture_region`], timed: a read back whole; the
/// source (its upload or the footprint's buffer); the destination's first
/// contents (zeros or its upload); its levels on demand; the states and the
/// copy itself. Seen: 6 such copies a frame at about 10 ms each, with
/// nothing to say which step. A call of 4 ms or more is logged with its
/// steps.
#[cfg(all(windows, feature = "diagnostics"))]
struct CopyLaps {
    began: std::time::Instant,
    at: std::time::Instant,
    us: [u64; 5],
}

#[cfg(all(windows, feature = "diagnostics"))]
impl CopyLaps {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Self { began: now, at: now, us: [0; 5] }
    }

    fn lap(&mut self, step: usize) {
        let now = std::time::Instant::now();
        self.us[step] += (now - self.at).as_micros() as u64;
        self.at = now;
    }

    fn done(&self, what: impl FnOnce() -> String) {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        let us = self.began.elapsed().as_micros() as u64;
        if us < 4000 {
            return;
        }
        static SLOW: AtomicU64 = AtomicU64::new(0);
        let n = SLOW.fetch_add(1, Relaxed) + 1;
        if n <= 32 || n.is_multiple_of(256) {
            let [back, source, first, levels, record] = self.us;
            tracing::info!(slow = n, us, back, source, first, levels, record, what = %what(), "a slow texture copy");
        }
    }
}

extern "system" fn copy_resource(this: This, dst: This, src: This) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        let Some(list) = host_list(this) else {
            return;
        };
        // A whole copy is of two host copies laid out alike: one made of the
        // levels views show ([`held_sub`]) is asked to hold them all first,
        // and a copy still between two that begin at other levels is left
        // out (the host refuses it, and the list would not close).
        for texture in [dst, src] {
            if held_base(texture) > 0 {
                crate::resource::want_level(texture, 0);
            }
        }
        if held_base(dst) != held_base(src) {
            held_left_out("a whole texture copy", dst, src);
            return;
        }
        if let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        ) {
            if unlike(dst, src) {
                return;
            }
            // Two title textures over the same memory have one host
            // texture between them: the copy would be of that texture onto
            // itself, which the host does not allow, and it would change
            // nothing. It was recorded all the same, with the texture left
            // in the source state as the copy's destination (run 205's
            // debug layer: "CopyResource with its destination in the
            // COPY_SOURCE state", 37 times, a 2560x1440 depth texture).
            // Only the two state changes and the copy are left out: what
            // is noted of the textures stays as it was. After
            // triippywhale 6e502b3b.
            let same = windows::core::Interface::as_raw(to) == windows::core::Interface::as_raw(from);
            // A source the title fills itself is uploaded first (upstream
            // PR #671): a copy read whatever the host texture held.
            if crate::texture::title_written(from) {
                crate::texture::upload(list, src, from);
            }
            // Depth textures shaders also write: what they wrote, first.
            list.twin_use(dst, false, true);
            list.twin_use(src, false, false);
            // A destination made level by level gets its levels' memory
            // ahead of this list (`crate::tiles`).
            crate::texture::card_writes(list, dst, to, None);
            crate::texture::host_written(dst);
            crate::texture::host_write_listed(list, dst);
            if same {
                SELF_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::info!(
                        ?dst,
                        ?src,
                        "a copy between two title textures that share one host texture is left out: the first one"
                    );
                });
                return;
            }
            // A whole copy only between host textures of one shape: the host
            // refuses any other, and the list would not close ([`fit_copy`]
            // is the same for region copies).
            // SAFETY: live textures.
            let (a, b) = unsafe { (to.GetDesc(), from.GetDesc()) };
            if (a.Dimension, a.Width, a.Height, a.DepthOrArraySize, a.MipLevels)
                != (b.Dimension, b.Width, b.Height, b.DepthOrArraySize, b.MipLevels)
            {
                static TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = TOLD.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n <= 8 || n.is_power_of_two() {
                    let title = |r: This| crate::resource::texture_memory(r).map(|(_, d)| format!("{d:?}"));
                    tracing::warn!(
                        times = n,
                        host_dst = ?(a.Width, a.Height, a.DepthOrArraySize, a.MipLevels, a.Format.0),
                        host_src = ?(b.Width, b.Height, b.DepthOrArraySize, b.MipLevels, b.Format.0),
                        title_dst = ?title(dst),
                        title_src = ?title(src),
                        "a whole texture copy between host textures of two shapes: left out"
                    );
                }
                return;
            }
            ensure_state(list, dst, COPY_DEST);
            ensure_state(list, src, COPY_SOURCE);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("copy resource {src:?} to {dst:?}"));
            record_resource_copy(list, to, from);
            // As for a region copy (`crate::resource::placed_twins`).
            for (twin, twin_levels) in crate::resource::placed_twins(dst) {
                // A whole copy only into a twin of as many levels and a format
                // of the same family; others get region copies only.
                let same = crate::resource::texture_memory(dst).zip(crate::resource::texture_memory(twin)).is_some_and(|((_, a), (_, b))| {
                    // SAFETY: 56 bytes in the description's layout each.
                    let (a, b) = unsafe {
                        (std::ptr::from_ref(&a).cast::<[u32; 14]>().read_unaligned(), std::ptr::from_ref(&b).cast::<[u32; 14]>().read_unaligned())
                    };
                    a[7] >> 16 == twin_levels
                        && crate::resource::family(crate::resource::pc_format(a[8])) == crate::resource::family(crate::resource::pc_format(b[8]))
                });
                if !same {
                    continue;
                }
                if !crate::texture::host_wrote(twin as usize) {
                    crate::resource::want_level(twin, 0);
                }
                let Some(other) = crate::resource::host_resource(twin) else { continue };
                // A whole copy only between host textures laid out alike: a
                // twin's copy that begins at a later level (held levels) is
                // smaller, and D3D12 refuses the copy (the list does not
                // close). Left out.
                // SAFETY: live textures.
                let (a, b) = unsafe { (to.GetDesc(), other.GetDesc()) };
                if (a.Width, a.Height, a.DepthOrArraySize, a.MipLevels) != (b.Width, b.Height, b.DepthOrArraySize, b.MipLevels) {
                    crate::resource::twin_copy_left_out(twin, u32::MAX, "whole copy, other layout");
                    continue;
                }
                crate::texture::host_written(twin);
                crate::texture::host_write_listed(list, twin);
                ensure_state(list, twin, COPY_DEST);
                record_resource_copy(list, other, from);
            }
        } else if let (Some((to, a)), Some((from, b))) = (
            crate::resource::buffer_bytes(dst),
            crate::resource::buffer_bytes(src),
        ) {
            buffer_copy(this, list, to, from, a.min(b) as usize);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src);
}

extern "system" fn copy_resource_x(this: This, dst: This, src: This, _flags: u32) {
    copy_resource(this, dst, src);
}

/// A copy location as titles pass it, laid out as the host's: a resource,
/// then a subresource index (type 0) or a placed footprint (type 1).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CopyLocation {
    resource: This,
    kind: u32,
    footprint: crate::resource::PlacedFootprint,
}

/// The title's level a texture's host copy begins at: a copy made of the
/// levels its views show (`crate::resource::held_only`); 0 for every other
/// (and for buffers).
#[cfg(windows)]
fn held_base(resource: This) -> u32 {
    crate::resource::host_copy(resource).map_or(0, |copy| copy.base)
}

/// The host copy's subresource for the title's subresource `sub` of
/// texture `resource`. A host copy made of the levels views show begins at
/// the title's level `base` (a 2D texture of one slice, whose subresources
/// are its levels), so the title's indices are `base` too high for it and
/// its larger levels are not in it. A copy that names one of those asks for
/// a copy that holds every level first, as the placed twins' copies do;
/// `None` if the host copy still lacks it (one the host wrote is kept as it
/// is). Recorded with the title's index, the title's box ran past the host
/// level's edges and the list did not close (`CopyTextureRegion`: source
/// box right 784 on a 736x538 level, E_INVALIDARG, 2026-11-29).
#[cfg(windows)]
pub(crate) fn held_sub(resource: This, sub: u32) -> Option<u32> {
    if let Some(sub) = sub.checked_sub(held_base(resource)) {
        return Some(sub);
    }
    crate::resource::want_level(resource, 0);
    sub.checked_sub(held_base(resource))
}

/// What [`fit_copy`] found of a copy's region against the host's two sides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fit {
    /// In both, as the title asked.
    AsAsked,
    /// Cut to what both have: the box to record instead, (left, top,
    /// front, right, bottom, back).
    Cut([u32; 6]),
    /// Nothing of it is in both.
    Nothing,
}

/// A copy's region fitted to the host's subresources: `src` and `dst` are
/// their sizes in texels with their block sizes (rounded up to whole
/// blocks), `at` the destination corner (destination texels), `asked` the
/// title's source box (none: all of the source). A host side smaller than
/// the title's (a host copy that is not laid out as the title's texture)
/// made the copy invalid: the list did not close and the run stopped
/// (`CopyTextureRegion` "source box extends past", E_INVALIDARG,
/// 2026-11-29). A cut copy takes what both have.
fn fit_copy(src: ([u32; 3], u32), dst: ([u32; 3], u32), at: [u32; 3], asked: Option<[u32; 6]>) -> Fit {
    let ((src, src_block), (dst, dst_block)) = (src, dst);
    let b = asked.unwrap_or([0, 0, 0, src[0], src[1], src[2]]);
    let (lo, mut hi) = ([b[0], b[1], b[2]], [b[3], b[4], b[5]]);
    for i in 0..3 {
        hi[i] = hi[i].min(src[i]);
        // The destination's room from the corner on, in source texels
        // (a copy between block-compressed and plain formats of one size
        // takes a block for a texel).
        let room = u64::from(dst[i].saturating_sub(at[i]));
        let room = if i < 2 { room * u64::from(src_block) / u64::from(dst_block.max(1)) } else { room };
        hi[i] = u64::from(hi[i]).min(u64::from(lo[i]) + room) as u32;
        if hi[i] <= lo[i] {
            return Fit::Nothing;
        }
    }
    let cut = [lo[0], lo[1], lo[2], hi[0], hi[1], hi[2]];
    if cut == b { Fit::AsAsked } else { Fit::Cut(cut) }
}

/// The size of subresource `sub` of a host texture of `desc` in texels
/// (width, height, depth; rounded up to whole blocks) and its block size;
/// `None` for a format whose blocks are not known here (a planar one):
/// such a copy is recorded as asked.
#[cfg(windows)]
fn sub_extent(desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC, sub: u32) -> Option<([u32; 3], u32)> {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let (_, block) = crate::resource::element(desc.Format.0 as u32)?;
    let block = block as u32;
    let level = sub % u32::from(desc.MipLevels.max(1));
    let side = |n: u64| ((n >> level).max(1) as u32).next_multiple_of(block);
    let depth = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        (u32::from(desc.DepthOrArraySize) >> level).max(1)
    } else {
        1
    };
    Some(([side(desc.Width), side(u64::from(desc.Height)), depth], block))
}

/// [`sub_extent`] of a title footprint (a buffer laid out as a texture).
#[cfg(windows)]
fn footprint_extent(footprint: &crate::resource::PlacedFootprint) -> Option<([u32; 3], u32)> {
    let (format, extent) = footprint.extent();
    let (_, block) = crate::resource::element(format)?;
    Some((extent, block as u32))
}

/// A copy whose region did not fit the host's sides ([`fit_copy`]): told
/// with both textures as the title and the host have them, the first times
/// and then at powers of two.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn copy_did_not_fit(
    what: &str,
    fit: Fit,
    dst: This,
    dst_sub: u64,
    src: This,
    src_sub: u64,
    host: [Option<([u32; 3], u32)>; 2],
    asked: Option<[u32; 6]>,
    at: [u32; 3],
) {
    static TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = TOLD.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n > 8 && !n.is_power_of_two() {
        return;
    }
    let title = |r: This| crate::resource::texture_memory(r).map(|(_, d)| format!("{d:?}"));
    tracing::warn!(
        times = n,
        ?fit,
        ?asked,
        ?at,
        host_dst = ?host[1],
        host_src = ?host[0],
        dst_sub,
        src_sub,
        dst_held_from = held_base(dst),
        src_held_from = held_base(src),
        title_dst = ?title(dst),
        title_src = ?title(src),
        "{what}: the region does not fit the host's textures (recorded cut to what both have, or left out)"
    );
}

/// Copies left out for naming a level a host copy does not hold
/// ([`held_sub`]), told once and counted.
#[cfg(windows)]
fn held_left_out(what: &str, dst: This, src: This) {
    static LEFT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = LEFT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n == 1 || n.is_power_of_two() {
        tracing::warn!(
            ?dst,
            ?src,
            left_out = n,
            "{what} names a level a texture's host copy does not hold (made of the levels its views show): left out"
        );
    }
}

/// Texture to texture on the GPU; buffer to texture through an upload
/// buffer filled at submission. Texture to buffer (read back) is not done
/// yet.
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::D3D12_BOX;
        use windows::core::Interface;
        const FOOTPRINT: u32 = 1;
        // SAFETY: the title passes both locations (null is tolerated).
        let (dst_ref, src_ref) = unsafe { (dst.as_ref(), src.as_ref()) };
        let (Some(list), Some(&dst), Some(&src)) = (host_list(this), dst_ref, src_ref) else {
            return;
        };
        // The host copies' subresources ([`held_sub`]); `dst` and `src` keep
        // the title's, which the placed twins and the bakes below read.
        let host_at = |l: &CopyLocation| {
            if l.kind == FOOTPRINT {
                Some(l.footprint.offset)
            } else {
                held_sub(l.resource, l.footprint.offset as u32).map(u64::from)
            }
        };
        let (Some(src_at), Some(dst_at)) = (host_at(&src), host_at(&dst)) else {
            held_left_out("a texture region copy", dst.resource, src.resource);
            return;
        };
        let mut src_host = src;
        src_host.footprint.offset = src_at;
        #[cfg(feature = "diagnostics")]
        let mut laps = CopyLaps::new();
        let Some(to) = crate::resource::host_resource(dst.resource) else {
            // Texture to buffer: a read back. The list copies the texels
            // into a host buffer of ours; once it has run they go to the
            // title's buffer (`HostList::defer_read_back`).
            // The title reads two tiny float targets back every frame (5x1
            // and 1x1 RGBA32F, 80 and 16 bytes: run 90), and read a buffer
            // nobody wrote. `VICTORY_READ_BACK=0` leaves them unmade, as
            // before.
            static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let made = read_back(list, dst, x, y, z, src_host, source_box);
            #[cfg(feature = "diagnostics")]
            {
                laps.lap(0);
                laps.done(|| format!("read back from {:?}, {made:?}", src.resource));
            }
            if n <= 16 || n.is_multiple_of(4096) || made.is_err() {
                static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if made.is_err() && REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 16 {
                    return;
                }
                let source = crate::resource::host_resource(src.resource).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{}x{} f{} mips {}", d.Width, d.Height, d.Format.0, d.MipLevels)
                });
                tracing::info!(
                    copies = n,
                    made = ?made,
                    source = ?source,
                    source_kind = src.kind,
                    destination_kind = dst.kind,
                    destination_offset = dst.footprint.offset,
                    destination_bytes = ?dst.footprint.bytes(),
                    "a texture to buffer copy (a read back)"
                );
            }
            return;
        };
        if unlike(dst.resource, src.resource) {
            return;
        }
        let mut from = src_host;
        // Both sides are the same subresource of one host texture (set below).
        let mut same = false;
        let mut src_texture = None;
        let _upload; // keeps the source alive while this call records it
        #[cfg(feature = "diagnostics")]
        let mut read = None;
        if src.kind == FOOTPRINT {
            let (Some(host), Some(bytes)) = (crate::host::host(), src.footprint.bytes()) else {
                return;
            };
            let Some(data) = buffer_range(src.resource, src.footprint.offset, bytes) else {
                return;
            };
            let buffer = match list.place_source(data as usize, bytes as usize) {
                // What shaders wrote to it, at this place of the list.
                Some(buffer) => buffer,
                None => {
                    let Some((buffer, staging)) = list.upload(host, bytes) else {
                        return;
                    };
                    // The list owns this mapped D3D12 upload buffer. Wine can
                    // report its address as MEM_FREE, so use the host-upload
                    // path.
                    list.defer_fill_buffer(&buffer, staging, data, bytes as usize);
                    buffer
                }
            };
            from.resource = buffer.as_raw().cast_const().cast();
            from.footprint.offset = 0;
            #[cfg(feature = "diagnostics")]
            {
                // SAFETY: a live buffer.
                read = Some((unsafe { buffer.GetGPUVirtualAddress() }, bytes));
            }
            _upload = buffer;
        } else {
            let Some(texture) = crate::resource::host_resource(src.resource) else {
                return;
            };
            // The same subresource of one host texture on both sides (two
            // title textures over one memory): not a copy the host allows.
            // The states and the copy are left out below; the rest is
            // noted as before.
            same = texture.as_raw() == to.as_raw()
                && src.kind != FOOTPRINT
                && dst.kind != FOOTPRINT
                && src_host.footprint.offset as u32 == dst_at as u32;
            list.twin_use(src.resource, false, false);
            if crate::texture::title_written(texture) {
                crate::texture::upload(list, src.resource, texture);
            }
            if !same {
                ensure_state(list, src.resource, COPY_SOURCE);
            }
            from.resource = texture.as_raw().cast_const().cast();
            src_texture = Some(texture);
        }
        #[cfg(feature = "diagnostics")]
        laps.lap(1);
        // A depth texture shaders also write: what they wrote, first (the
        // source above too).
        list.twin_use(dst.resource, false, true);
        // The first copy into a texture of the title's: what it does not
        // write is zeros, as in a texture that was an allocation of its own
        // (`VICTORY_COPY_OVER_TITLE=title`: what title memory holds, which
        // may be another texture's: specks on the waitress's forehead were
        // left in run n04). (The host
        // copy is cut from a block and held whatever lay there, and no
        // upload is made once a copy wrote it: the atlas the title copies
        // its baked decorations into, a 2048x2048 BC3 texture of which a
        // bake writes 256x256 at most, was drawn over a character's face
        // with other textures' bytes wherever nothing was baked, runs n01 and
        // textures-1.)
        static OVER: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let over = *OVER.get_or_init(|| match std::env::var("VICTORY_COPY_OVER_TITLE").as_deref() {
            Ok("0") => 0,
            Ok("title") => 1,
            _ => 2,
        });
        if over != 0 && crate::texture::title_written(to) && !crate::texture::host_wrote(dst.resource as usize) {
            // One a list uploaded, or a draw sampled, holds the title's.
            if over == 2 && !list.used(dst.resource as usize) && !crate::texture::is_staged(dst.resource) {
                if let Some(host) = crate::host::host() {
                    ensure_state(list, dst.resource, COPY_DEST);
                    let _ = list.first_use(dst.resource as usize);
                    crate::texture::zeros(list, host, to);
                }
            } else {
                crate::texture::upload(list, dst.resource, to);
            }
        }
        #[cfg(feature = "diagnostics")]
        laps.lap(2);
        // A destination made level by level gets the level's memory ahead
        // of this list (`crate::tiles`): the title's bake copies each level
        // of its result into a block-compressed texture of that kind, and
        // a copy into a level without memory is dropped.
        crate::texture::card_writes(list, dst.resource, to, Some(dst.footprint.offset as u32));
        crate::texture::host_written(dst.resource);
        #[cfg(feature = "diagnostics")]
        laps.lap(3);
        crate::texture::host_write_listed(list, dst.resource);
        if same {
            SELF_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        ensure_state(list, dst.resource, COPY_DEST);
        let mut to_location = dst;
        to_location.resource = to.as_raw().cast_const().cast();
        to_location.footprint.offset = dst_at;
        let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
        // The region against the host's two sides ([`fit_copy`]).
        // SAFETY: the title's box, when there is one, is six words.
        let asked = (!source_box.is_null()).then(|| unsafe { source_box.read_unaligned() });
        let src_extent = if src.kind == FOOTPRINT {
            footprint_extent(&src.footprint)
        } else {
            // SAFETY: a live texture.
            src_texture.as_ref().and_then(|t| sub_extent(&unsafe { t.GetDesc() }, src_at as u32))
        };
        // SAFETY: a live texture.
        let dst_extent = sub_extent(&unsafe { to.GetDesc() }, dst_at as u32);
        let fitted = match (src_extent, dst_extent) {
            (Some(s), Some(d)) => fit_copy(s, d, [x, y, z], asked),
            _ => Fit::AsAsked,
        };
        if fitted != Fit::AsAsked {
            copy_did_not_fit(
                "a texture region copy",
                fitted,
                dst.resource,
                dst_at,
                src.resource,
                src_at,
                [src_extent, dst_extent],
                asked,
                [x, y, z],
            );
        }
        let cut_box = match fitted {
            Fit::AsAsked => None,
            Fit::Cut(b) => Some(D3D12_BOX { left: b[0], top: b[1], front: b[2], right: b[3], bottom: b[4], back: b[5] }),
            Fit::Nothing => return,
        };
        let host_box = cut_box.as_ref().map(std::ptr::from_ref).or(host_box);
        // The box the twins' copies start from: the one recorded here.
        let asked = match fitted {
            Fit::Cut(b) => Some(b),
            _ => asked,
        };
        #[cfg(feature = "diagnostics")]
        {
            let text = || {
                // SAFETY: a live texture; the box is the title's or null.
                let (d, b) = unsafe { (to.GetDesc(), host_box.map(|b| *b)) };
                format!(
                    "copy to {:?} {}x{} f{} sub/kind {} at {x},{y},{z} from {:?} kind {} footprint {:?} box {b:?}",
                    dst.resource,
                    d.Width,
                    d.Height,
                    d.Format.0,
                    dst.kind,
                    src.resource,
                    src.kind,
                    (src.kind == FOOTPRINT).then_some(src.footprint)
                )
            };
            match read {
                Some(range) => list.note_read(text, range),
                None => list.note_op(text),
            }
        }
        const _: () =
            assert!(size_of::<CopyLocation>() == size_of::<windows::Win32::Graphics::Direct3D12::D3D12_TEXTURE_COPY_LOCATION>());
        record_texture_copy(
            list,
            to,
            to_location,
            x,
            y,
            z,
            src_texture,
            from,
            host_box,
        );
        // Views placed over the destination before this copy have resources
        // of their own (`crate::resource::placed_twins`): they get the copy too.
        let dst_levels = crate::resource::texture_memory(dst.resource).map_or(1, |(_, d)| {
            // SAFETY: 56 bytes in the description's layout.
            (unsafe { std::ptr::from_ref(&d).cast::<[u32; 14]>().read_unaligned() }[7] >> 16).max(1)
        });
        for (twin, twin_levels) in crate::resource::placed_twins(dst.resource) {
            // The same level and layer in the twin, which may have fewer levels.
            let sub = dst.footprint.offset as u32;
            let (level, layer) = (sub % dst_levels, sub / dst_levels);
            if level >= twin_levels.max(1) {
                continue;
            }
            // All of its levels, as the destination has (a copy made of the
            // levels views showed would take the copy's levels at other indices).
            if !crate::texture::host_wrote(twin as usize) {
                crate::resource::want_level(twin, 0);
            }
            // The twin's host copy may begin at a later level than the
            // title's (held levels; `want_level` keeps one the host already
            // wrote, `seed_later`): title level L is its level L - base, and
            // one it does not hold gets no copy. With the title's index the
            // copy went into a smaller level, which D3D12 refuses: the list
            // did not close (0x80070057; "the destination region extends
            // past ... BC7_TYPELESS ... only has 128 width").
            let twin_sub = level + layer * twin_levels.max(1);
            let Some((other, host_sub)) = crate::resource::host_target(twin, twin_sub) else {
                crate::resource::twin_copy_left_out(twin, twin_sub, "level not held");
                continue;
            };
            crate::texture::host_written(twin);
            crate::texture::host_write_listed(list, twin);
            ensure_state(list, twin, COPY_DEST);
            let mut location = dst;
            location.resource = other.as_raw().cast_const().cast();
            location.footprint.offset = u64::from(host_sub);
            // The twin's own room ([`fit_copy`]): it may have fewer levels
            // or another size than the destination's host copy.
            // SAFETY: a live texture.
            let twin_extent = sub_extent(&unsafe { other.GetDesc() }, location.footprint.offset as u32);
            let twin_fit = match (src_extent, twin_extent) {
                (Some(s), Some(d)) => fit_copy(s, d, [x, y, z], asked),
                _ => Fit::AsAsked,
            };
            let twin_box = match twin_fit {
                Fit::AsAsked => None,
                Fit::Cut(b) => Some(D3D12_BOX { left: b[0], top: b[1], front: b[2], right: b[3], bottom: b[4], back: b[5] }),
                Fit::Nothing => {
                    copy_did_not_fit(
                        "a copy into a placed twin",
                        twin_fit,
                        twin,
                        location.footprint.offset,
                        src.resource,
                        src_at,
                        [src_extent, twin_extent],
                        asked,
                        [x, y, z],
                    );
                    continue;
                }
            };
            let twin_host_box = twin_box.as_ref().map(std::ptr::from_ref).or(host_box);
            record_texture_copy(
                list,
                other,
                location,
                x,
                y,
                z,
                src_texture,
                from,
                twin_host_box,
            );
        }
        #[cfg(feature = "diagnostics")]
        {
            laps.lap(4);
            laps.done(|| format!("copy to {:?} kind {} from {:?} kind {}", dst.resource, dst.kind, src.resource, src.kind));
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, x, y, z, src, source_box);
}

/// Records a whole-texture `CopyResource`, or bounces each subresource
/// through [`record_texture_copy`] when the source and destination formats are
/// not D3D12-copy-compatible.
#[cfg(windows)]
fn record_resource_copy(
    list: &crate::host::HostList,
    to: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    from: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE3D};
    use windows::core::Interface;

    // SAFETY: `to` and `from` are live D3D12 textures.
    let (to_desc, from_desc) = unsafe { (to.GetDesc(), from.GetDesc()) };
    let (src_fmt, dst_fmt) = (from_desc.Format.0 as u32, to_desc.Format.0 as u32);
    if crate::resource::copy_compatible(src_fmt, dst_fmt) {
        {
            let _m = crate::marks::copy(&*list.list, "title: copy resource");
            // SAFETY: an open list and live textures with copy-compatible formats.
            unsafe { list.list.CopyResource(to, from) };
        }
        return;
    }

    let subresource_count = |d: &D3D12_RESOURCE_DESC| {
        let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
            1
        } else {
            u32::from(d.DepthOrArraySize).max(1)
        };
        u32::from(d.MipLevels).max(1) * layers
    };
    let to_subs = subresource_count(&to_desc);
    let from_subs = subresource_count(&from_desc);
    if to_subs != from_subs {
        static MISMATCH: AtomicU64 = AtomicU64::new(0);
        let n = MISMATCH.fetch_add(1, Relaxed) + 1;
        if n <= 16 || n.is_multiple_of(256) {
            tracing::warn!(
                count = n,
                src_fmt,
                dst_fmt,
                from_subs,
                to_subs,
                "skipping cross-format CopyResource with mismatched subresource counts"
            );
        }
        return;
    }

    for sub in 0..to_subs {
        let to_loc = CopyLocation {
            resource: to.as_raw().cast_const().cast(),
            kind: 0,
            footprint: crate::resource::PlacedFootprint::subresource_index(sub),
        };
        let from_loc = CopyLocation {
            resource: from.as_raw().cast_const().cast(),
            kind: 0,
            footprint: crate::resource::PlacedFootprint::subresource_index(sub),
        };
        record_texture_copy(list, to, to_loc, 0, 0, 0, Some(from), from_loc, None);
    }
}

/// Records a texture-to-texture or footprint-to-texture `CopyTextureRegion`.
/// When `src_texture` and `to` have D3D12-incompatible formats (e.g.
/// `BC7_TYPELESS` -> `BC6H_TYPELESS`) of the same element/block size, bounces
/// the raw texels/blocks through a temporary device-local buffer so `Close()`
/// does not fail with `E_INVALIDARG` (`0x80070057`).
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn record_texture_copy(
    list: &crate::host::HostList,
    to: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    to_location: CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src_texture: Option<&windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
    mut from: CopyLocation,
    host_box: Option<*const windows::Win32::Graphics::Direct3D12::D3D12_BOX>,
) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RESOURCE_DIMENSION_TEXTURE3D,
        D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_SUBRESOURCE_FOOTPRINT,
        D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

    const FOOTPRINT: u32 = 1;
    // SAFETY: `to` is a live D3D12 texture.
    let dst_desc = unsafe { to.GetDesc() };
    let dst_fmt = dst_desc.Format.0 as u32;

    let Some(src_tex) = src_texture.filter(|_| from.kind != FOOTPRINT) else {
        if from.kind == FOOTPRINT && !crate::resource::copy_compatible(from.footprint.format, dst_fmt) {
            if crate::resource::element(from.footprint.format) == crate::resource::element(dst_fmt)
                && crate::resource::element(dst_fmt).is_some()
            {
                static REINTERP: AtomicU64 = AtomicU64::new(0);
                let n = REINTERP.fetch_add(1, Relaxed) + 1;
                if n <= 16 || n.is_multiple_of(256) {
                    tracing::info!(
                        count = n,
                        src_fmt = from.footprint.format,
                        dst_fmt,
                        "reinterpreting cross-format footprint copy"
                    );
                }
                from.footprint.format = dst_fmt;
            } else {
                static SKIPPED: AtomicU64 = AtomicU64::new(0);
                let n = SKIPPED.fetch_add(1, Relaxed) + 1;
                if n <= 16 || n.is_multiple_of(256) {
                    tracing::warn!(
                        count = n,
                        src_fmt = from.footprint.format,
                        dst_fmt,
                        "skipping incompatible footprint-to-texture copy"
                    );
                }
                return;
            }
        }
        // SAFETY: an open list; both locations in the host's layout, naming live resources.
        unsafe {
            list.list.CopyTextureRegion(
                (&raw const to_location).cast(),
                x,
                y,
                z,
                (&raw const from).cast(),
                host_box,
            );
        }
        return;
    };

    // SAFETY: `src_tex` is a live D3D12 texture.
    let src_desc = unsafe { src_tex.GetDesc() };
    let src_fmt = src_desc.Format.0 as u32;
    if crate::resource::copy_compatible(src_fmt, dst_fmt) {
        // SAFETY: an open list and copy-compatible texture formats.
        unsafe {
            list.list.CopyTextureRegion(
                (&raw const to_location).cast(),
                x,
                y,
                z,
                (&raw const from).cast(),
                host_box,
            );
        }
        return;
    }

    let (copy_w, copy_h, copy_d) = if let Some(b_ptr) = host_box {
        // SAFETY: `b_ptr` is a valid D3D12_BOX pointer from the caller.
        let b = unsafe { *b_ptr };
        if b.right <= b.left || b.bottom <= b.top || b.back <= b.front {
            return;
        }
        (
            u64::from(b.right - b.left),
            u64::from(b.bottom - b.top),
            u64::from(b.back - b.front),
        )
    } else {
        let mips = u32::from(src_desc.MipLevels).max(1);
        let mip = (from.footprint.offset as u32) % mips;
        let w = (src_desc.Width >> mip).max(1);
        let h = (u64::from(src_desc.Height) >> mip).max(1);
        let d = if src_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
            (u64::from(src_desc.DepthOrArraySize) >> mip).max(1)
        } else {
            1
        };
        (w, h, d)
    };

    let Some((fp_w, fp_h, fp_d, row_pitch, total_bytes)) =
        crate::resource::copy_bounce_layout(src_fmt, dst_fmt, copy_w, copy_h, copy_d)
    else {
        static INCOMPAT: AtomicU64 = AtomicU64::new(0);
        let n = INCOMPAT.fetch_add(1, Relaxed) + 1;
        if n <= 16 || n.is_multiple_of(256) {
            tracing::warn!(
                count = n,
                src_fmt,
                dst_fmt,
                copy_w,
                copy_h,
                copy_d,
                "skipping cross-format texture copy with mismatched element geometry"
            );
        }
        return;
    };

    let Some(host) = crate::host::host() else {
        return;
    };
    let Some(buffer) = host.uav_buffer(total_bytes) else {
        static NO_BUF: AtomicU64 = AtomicU64::new(0);
        let n = NO_BUF.fetch_add(1, Relaxed) + 1;
        if n <= 16 || n.is_multiple_of(256) {
            tracing::warn!(
                count = n,
                src_fmt,
                dst_fmt,
                total_bytes,
                "cross-format texture copy skipped: bounce buffer allocation failed"
            );
        }
        return;
    };

    let make_loc = |fmt: DXGI_FORMAT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed pointer; `buffer` is kept alive via `list.keep(&buffer)`.
        pResource: unsafe { std::mem::transmute_copy(&buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: fmt,
                    Width: fp_w,
                    Height: fp_h,
                    Depth: fp_d,
                    RowPitch: row_pitch,
                },
            },
        },
    };
    let to_buf = make_loc(src_desc.Format);
    let from_buf = make_loc(dst_desc.Format);

    // SAFETY: an open list and live resources; `buffer` starts in COMMON and
    // returns to COMMON, and `list.keep(&buffer)` retains it until reset.
    unsafe {
        crate::barstat::rb(
            &list.list,
            &[crate::host::transition(&buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)],
        );
        list.list
            .CopyTextureRegion(&to_buf, 0, 0, 0, (&raw const from).cast(), host_box);
        crate::barstat::rb(
            &list.list,
            &[crate::host::transition(&buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)],
        );
        list.list
            .CopyTextureRegion((&raw const to_location).cast(), x, y, z, &from_buf, None);
        crate::barstat::rb(
            &list.list,
            &[crate::host::transition(&buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)],
        );
    }
    list.keep(&buffer);

    static BOUNCED: AtomicU64 = AtomicU64::new(0);
    let n = BOUNCED.fetch_add(1, Relaxed) + 1;
    if n <= 16 || n.is_multiple_of(256) {
        tracing::info!(
            count = n,
            src_fmt,
            dst_fmt,
            fp_w,
            fp_h,
            fp_d,
            total_bytes,
            "bounced cross-format texture copy through temporary buffer"
        );
    }
}

/// Records a texture to buffer copy (a read back) of [`copy_texture_region`]
/// into `list`, or says why not.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)] // the method's own arguments
fn read_back(
    list: &crate::host::HostList,
    dst: CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: CopyLocation,
    source_box: *const [u32; 6],
) -> Result<(), &'static str> {
    use windows::Win32::Graphics::Direct3D12::D3D12_BOX;
    use windows::core::Interface;
    const FOOTPRINT: u32 = 1;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_READ_BACK").is_none_or(|v| v != "0")) {
        return Err("switched off");
    }
    if dst.kind != FOOTPRINT || src.kind == FOOTPRINT {
        return Err("not a texture subresource into a placed footprint");
    }
    let host = crate::host::host().ok_or("no host")?;
    let texture = crate::resource::host_resource(src.resource).ok_or("no host texture")?;
    // SAFETY: the title supplies either no box or six coordinates in the D3D12 layout.
    let extent = if let Some(&[left, top, front, right, bottom, back]) = unsafe { source_box.as_ref() } {
        if right <= left || bottom <= top || back <= front { return Ok(()); }
        [right - left, bottom - top, back - front]
    } else {
        // A null box copies the source subresource, which may be smaller than
        // the destination footprint. The device also knows the plane's extent.
        let mut layout = windows::Win32::Graphics::Direct3D12::D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total = 0;
        let sub = src.footprint.offset as u32;
        // SAFETY: a live source texture.
        let desc = unsafe { texture.GetDesc() };
        // SAFETY: live device and valid output storage for one subresource footprint.
        unsafe { host.device.GetCopyableFootprints(&desc, sub, 1, 0, Some(&mut layout), None, None, Some(&mut total)) };
        if total == u64::MAX || desc.MipLevels == 0 { return Err("invalid source subresource"); }
        let level = sub % u32::from(desc.MipLevels);
        let width = u32::try_from((desc.Width >> level).max(1)).map_err(|_| "source too wide")?;
        let height = (desc.Height >> level).max(1);
        [layout.Footprint.Width.min(width), layout.Footprint.Height.min(height), layout.Footprint.Depth]
    };
    let (footprint, size, offset, shape) = dst.footprint.readback_region([x, y, z], extent)
        .ok_or("invalid destination readback region")?;
    let data = buffer_range(dst.resource, offset, shape.guest_bytes() as u64).ok_or("a destination outside its buffer")?;
    let buffer = host.read_back(size).ok_or("no read-back buffer")?;
    // As a texture source of any copy: what shaders wrote to a depth twin
    // and what the title wrote itself first, then the state.
    list.twin_use(src.resource, false, false);
    if crate::texture::title_written(texture) {
        crate::texture::upload(list, src.resource, texture);
    }
    ensure_state(list, src.resource, COPY_SOURCE);
    let mut from = src;
    from.resource = texture.as_raw().cast_const().cast();
    let mut to = dst;
    to.resource = buffer.resource().as_raw().cast_const().cast();
    to.footprint = footprint;
    let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
    // The region against the host texture and our buffer ([`fit_copy`]).
    // SAFETY: the title's box, when there is one, is six words; a live texture.
    let asked = (!source_box.is_null()).then(|| unsafe { source_box.read_unaligned() });
    // SAFETY: `texture` is a live D3D12 texture.
    let src_extent = sub_extent(&unsafe { texture.GetDesc() }, src.footprint.offset as u32);
    let dst_extent = footprint_extent(&footprint);
    let fitted = match (src_extent, dst_extent) {
        (Some(s), Some(d)) => fit_copy(s, d, [0, 0, 0], asked),
        _ => Fit::AsAsked,
    };
    if fitted != Fit::AsAsked {
        copy_did_not_fit(
            "a read back",
            fitted,
            dst.resource,
            0,
            src.resource,
            src.footprint.offset,
            [src_extent, dst_extent],
            asked,
            [0, 0, 0],
        );
    }
    let cut_box = match fitted {
        Fit::AsAsked => None,
        Fit::Cut(b) => Some(D3D12_BOX { left: b[0], top: b[1], front: b[2], right: b[3], bottom: b[4], back: b[5] }),
        Fit::Nothing => return Err("a region the host texture does not have"),
    };
    let host_box = cut_box.as_ref().map(std::ptr::from_ref).or(host_box);
    #[cfg(feature = "diagnostics")]
    list.note_op(|| {
        format!(
            "read back of {:?} sub {} into buffer {:?}+{:#x}: {} slices of {} rows of {} bytes",
            src.resource, src.footprint.offset as u32, dst.resource, offset, shape.depth, shape.rows, shape.row
        )
    });
    // SAFETY: an open list; both locations in the host's layout (asserted
    // in `copy_texture_region`), naming a live texture and our buffer, which
    // the list keeps until it is reset; the box is the title's.
    unsafe {
        list.list
            .CopyTextureRegion((&raw const to).cast(), 0, 0, 0, (&raw const from).cast(), host_box)
    };
    list.defer_read_back(buffer, data, shape);
    Ok(())
}

#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

extern "system" fn resolve(
    this: This,
    dst: This,
    dst_sub: u32,
    src: This,
    src_sub: u32,
    format: u32,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        )
    {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOLVE_MODE_AVERAGE, ID3D12GraphicsCommandList1,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
        use windows::core::Interface;
        const RESOLVE_DEST: u32 = 0x1000;
        const RESOLVE_SOURCE: u32 = 0x2000;
        if unlike(dst, src) {
            return;
        }
        // Depth textures shaders also write: what they wrote, first.
        list.twin_use(dst, false, true);
        list.twin_use(src, false, false);
        // As for a copy (`crate::tiles`).
        crate::texture::card_writes(list, dst, to, Some(dst_sub));
        ensure_state(list, dst, RESOLVE_DEST);
        ensure_state(list, src, RESOLVE_SOURCE);
        crate::texture::host_written(dst);
        crate::texture::host_write_listed(list, dst);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("resolve {src:?} to {dst:?} format {format}"));
        // SAFETY: an open list and live textures; the region is inside both.
        unsafe {
            let (a, b) = (to.GetDesc(), from.GetDesc());
            let format = if crate::resource::stands_in(dst) { a.Format } else { DXGI_FORMAT(format as i32) };
            if (a.Width, a.Height) == (b.Width, b.Height) {
                list.list
                    .ResolveSubresource(to, dst_sub, from, src_sub, format);
            } else if let Ok(list1) = list.list.cast::<ID3D12GraphicsCommandList1>() {
                // The console clips a larger source to the destination.
                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: a.Width.min(b.Width) as i32,
                    bottom: a.Height.min(b.Height) as i32,
                };
                list1.ResolveSubresourceRegion(
                    to,
                    dst_sub,
                    0,
                    0,
                    from,
                    src_sub,
                    Some(&rect),
                    format,
                    D3D12_RESOLVE_MODE_AVERAGE,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_sub, src, src_sub, format);
}

#[repr(C)]
pub(crate) struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// A clear the host never did, counted by why: 0 colour clear with no host
/// list, 1 no view recorded at its handle, 2 no host texture, 3 to 5 the same
/// for depth clears. The first of each kind is logged with its handle, then
/// every 4096th.
#[cfg(windows)]
fn clear_lost(why: usize, handle: u64, resource: This) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static LOST: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
    const WHY: [&str; 3] = ["no host list", "no view at the handle", "no host texture"];
    let n = LOST[why].fetch_add(1, Relaxed) + 1;
    if n == 1 || n.is_multiple_of(4096) {
        tracing::warn!(
            depth = why >= 3,
            why = WHY[why % 3],
            lost = n,
            handle = format_args!("{handle:#x}"),
            resource = ?resource,
            "a clear the host never did"
        );
    }
}

extern "system" fn clear_rtv(
    this: This,
    handle: u64,
    color: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        let Some(list) = host_list(this) else {
            return clear_lost(0, handle, std::ptr::null());
        };
        let Some(record) = crate::descriptor::rtv_record(handle) else {
            return clear_lost(1, handle, std::ptr::null());
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return clear_lost(2, handle, record.resource);
        };
        // SAFETY: the title passes four floats (null is tolerated).
        let Some(color) = (unsafe { color.as_ref() }) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const RENDER_TARGET: u32 = 0x4;
        let _ = texture;
        let rtv = host.rtv(crate::resource::host_resource(record.resource), record.desc().as_ref());
        ensure_state(list, record.resource, RENDER_TARGET);
        // SAFETY: an open list, a fresh view of a live texture transitioned via `ensure_state`.
        unsafe {
            list.list.ClearRenderTargetView(rtv, color, rects);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, handle, color, count, rects);
}

/// `ClearDepthStencilView(handle, flags, depth, stencil, count, rects)`;
/// flags: 1 depth, 2 stencil.
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::D3D12_CLEAR_FLAGS;
        // Strip console-only clear flags; D3D12 rejects `ClearFlags == 0`.
        let flags = flags as i32 & 3;
        if flags == 0 {
            return;
        }
        with_state(this, |_, state| state.wrote());
        let Some(list) = host_list(this) else {
            return clear_lost(3, handle, std::ptr::null());
        };
        let Some(record) = crate::descriptor::dsv_record(handle) else {
            return clear_lost(4, handle, std::ptr::null());
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return clear_lost(5, handle, record.resource);
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const DEPTH_WRITE: u32 = 0x10;
        // A depth texture shaders also write: what they wrote, first (the
        // clear may be of one slice or of some rectangles).
        list.twin_use(record.resource, false, true);
        ensure_state(list, record.resource, DEPTH_WRITE);
        if crate::resource::depth_and_unordered(record.resource) {
            crate::resource::DEPTH_UNORDERED[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let dsv = host.dsv(texture, record.depth_desc(texture).as_ref());
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            list.list
                .ClearDepthStencilView(dsv, D3D12_CLEAR_FLAGS(flags), depth, stencil, rects)
        };
    }
    #[cfg(not(windows))]
    let _ = (this, handle, flags, depth, stencil, count, rects);
}

/// What a clear of an unordered access view sets: four integers or four
/// floats.
#[derive(Clone, Copy)]
pub(crate) enum ClearValues {
    Uint([u32; 4]),
    Float([f32; 4]),
}

/// `ClearUnorderedAccessViewUint` (0x1a8) and `…Float` (0x1b0), `(view in
/// the current heap, view's CPU handle, resource, values, rectangle count,
/// rectangles)`: a texture's unordered access view set to
/// `values`, on the host list at its place in the title's. The view is the
/// one the title recorded at its CPU handle. The host takes a clear's views
/// from heaps of ours ([`ClearViews`]), the shader-visible one put on the
/// list for the clear; the title's heaps, root signatures and pipeline go
/// back after, as for any external pass. The texture is the host's from
/// then on (what the title's memory holds is older).
///
/// shortcut: a buffer's view is not cleared (logged once): a buffer's host
/// copy mirrors title memory by address, which this does not reach; add
/// it when a title clears one.
extern "system" fn clear_uav_uint(
    this: This,
    _gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [u32; 4],
    count: u32,
    rects: *const Rect,
) {
    // SAFETY: the title passes four integers (null is tolerated).
    if let Some(&values) = unsafe { values.as_ref() } {
        clear_uav(this, cpu, resource, ClearValues::Uint(values), count, rects);
    }
}

/// See [`clear_uav_uint`].
extern "system" fn clear_uav_float(
    this: This,
    _gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    // SAFETY: the title passes four floats (null is tolerated).
    if let Some(&values) = unsafe { values.as_ref() } {
        clear_uav(
            this,
            cpu,
            resource,
            ClearValues::Float(values),
            count,
            rects,
        );
    }
}

fn clear_uav(
    this: This,
    cpu: u64,
    resource: This,
    values: ClearValues,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::RECT;
        let pinned = crate::descriptor::view(cpu);
        let Some(&crate::descriptor::View::Unordered(viewed, _, desc)) = pinned.as_deref() else {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    cpu,
                    "a clear of an unordered access view not recorded here: not done"
                )
            });
            return;
        };
        let resource = if resource.is_null() {
            viewed
        } else {
            resource as usize
        };
        let rects: Vec<RECT> = if count > 0 && !rects.is_null() {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast::<RECT>(), count as usize) }.to_vec()
        } else {
            Vec::new()
        };
        external(
            this,
            Box::new(move |list| clear_uav_on_host(list, resource as This, desc, values, &rects)),
        );
    }
    #[cfg(not(windows))]
    let _ = (this, cpu, resource, values, count, rects);
}

/// The views clears take: a ring of slots in a shader-visible heap and the
/// same in a CPU-only one (the host's clear takes both). A slot comes round
/// again after `ClearViews::SLOTS` clears, long after the frames in flight
/// that could read it.
#[cfg(windows)]
struct ClearViews {
    shader: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    cpu: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    step: u32,
    next: u32,
}

#[cfg(windows)]
impl ClearViews {
    const SLOTS: u32 = 4096;
}

#[cfg(windows)]
pub(crate) fn clear_uav_on_host(
    list: &crate::host::HostList,
    resource: This,
    desc: Option<[u32; 10]>,
    values: ClearValues,
    rects: &[windows::Win32::Foundation::RECT],
) -> bool {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        D3D12_GPU_DESCRIPTOR_HANDLE,
    };
    static VIEWS: std::sync::Mutex<Option<ClearViews>> = std::sync::Mutex::new(None);
    const UNORDERED: u32 = 0x8;
    let Some(host) = crate::host::host() else {
        return false;
    };
    if crate::resource::host_resource(resource).is_none() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("a clear of a buffer's unordered access view: not done"));
        return false;
    }
    // A clear of some rectangles keeps the rest: the texture's contents first.
    if crate::external::prepare_input(list, resource).is_none() {
        return false;
    }
    let Some((texture, state)) = crate::external::host_texture(list, resource, UNORDERED) else {
        return false;
    };
    if state != UNORDERED {
        return false;
    }
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    if views.is_none() {
        let heap = |flags| {
            // SAFETY: a plain heap description.
            unsafe {
                host.device.CreateDescriptorHeap::<windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap>(
                    &D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: ClearViews::SLOTS,
                        Flags: flags,
                        NodeMask: 0,
                    },
                )
            }
        };
        match (
            heap(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE),
            heap(D3D12_DESCRIPTOR_HEAP_FLAG_NONE),
        ) {
            (Ok(shader), Ok(cpu)) => {
                // SAFETY: a plain query.
                let step = unsafe {
                    host.device
                        .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                };
                *views = Some(ClearViews {
                    shader,
                    cpu,
                    step,
                    next: 0,
                });
            }
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(error = %e, "clears of unordered access views: no heap for their views");
                return false;
            }
        }
    }
    let Some(v) = views.as_mut() else {
        return false;
    };
    let offset = (v.next % ClearViews::SLOTS) * v.step;
    v.next = v.next.wrapping_add(1);
    let desc = desc.map(|d| crate::descriptor::host::uav_desc(&d));
    let desc = desc.as_ref().map(std::ptr::from_ref);
    // SAFETY: an open list, a live texture in the unordered access state,
    // slots of our heaps no frame in flight reads.
    unsafe {
        let at = |heap: &windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap| {
            D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + offset as usize,
            }
        };
        let (shader_cpu, cpu) = (at(&v.shader), at(&v.cpu));
        host.device
            .CreateUnorderedAccessView(&texture, None, desc, shader_cpu);
        host.device
            .CreateUnorderedAccessView(&texture, None, desc, cpu);
        let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: v.shader.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(offset),
        };
        list.list.SetDescriptorHeaps(&[Some(v.shader.clone())]);
        match values {
            ClearValues::Uint(values) => list
                .list
                .ClearUnorderedAccessViewUint(gpu, cpu, &texture, &values, rects),
            ClearValues::Float(values) => list
                .list
                .ClearUnorderedAccessViewFloat(gpu, cpu, &texture, &values, rects),
        }
    }
    crate::external::output_written(resource);
    true
}

/// `CopyMemoryToMemoryX(destination, source, size, flags)`: GPU addresses
/// are title memory, copied at submission like buffer copies (if mapped).
extern "system" fn copy_memory(this: This, dst: u64, src: u64, len: u64, _flags: u32) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && dst != 0
        && src != 0
    {
        let len = len as usize;
        if list.place_copy(dst as usize, src as usize, len) {
            with_state(this, |_, state| state.copied());
            return;
        }
        list.defer(move || {
            if crate::texture::committed(src as *const u8, len)
                && crate::texture::committed(dst as *const u8, len)
            {
                // SAFETY: both ranges are committed title memory.
                unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, len) };
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src, len);
}

/// `DriverHintX(feature, value)`: no hints for the host.
extern "system" fn driver_hint(_: This, _feature: u64, _value: u64) -> u64 {
    0
}

/// `DispatchX(x, y, z, flags)`: a dispatch with console flags, of which the
/// host follows one: the counts are threads, not groups (`draw.rs`
/// `THREAD_DIMENSIONS`; the ray-tracing structure builder dispatches this way).
extern "system" fn dispatch_x(this: This, x: u32, y: u32, z: u32, flags: u32) {
    count_dispatch();
    #[cfg(windows)]
    with_state(this, |list, s| s.dispatch(list, x, y, z, flags));
    #[cfg(not(windows))]
    let _ = (this, x, y, z, flags);
}

extern "system" fn begin_query(this: This, heap: This, kind: u32, index: u32) {
    #[cfg(windows)]
    if let Some((list, direct)) = occlusion_list(this, kind) {
        if direct {
            list.flush_indirect();
        }
        list.queries.lock().unwrap_or_else(|e| e.into_inner()).begin(list, heap, kind, index, direct);
    }
    let _ = (this, heap, kind, index);
}

extern "system" fn end_query(this: This, heap: This, kind: u32, index: u32) {
    #[cfg(windows)]
    if let Some((list, direct)) = occlusion_list(this, kind) {
        if direct {
            list.flush_indirect();
        }
        list.queries.lock().unwrap_or_else(|e| e.into_inner()).end(list, heap, kind, index);
    }
    let _ = (this, heap, kind, index);
}

#[cfg(windows)]
fn occlusion_list<'a>(this: This, kind: u32) -> Option<(&'a crate::host::HostList, bool)> {
    use windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_LIST_TYPE_DIRECT;
    if kind > 1 || !crate::query::enabled() {
        return None;
    }
    let list = host_list(this)?;
    // SAFETY: a type query on our host list.
    Some((list, unsafe { list.list.GetType() } == D3D12_COMMAND_LIST_TYPE_DIRECT))
}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: writes
/// each query's result into the buffer once the list has run. Timestamps
/// (type 2) use the existing clock approximation. Occlusion uses measured
/// results when enabled, otherwise a conservative visible result.
extern "system" fn resolve_queries(
    this: This,
    heap: This,
    kind: u32,
    first: u32,
    count: u32,
    buffer: This,
    offset: u64,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    const OCCLUSION: u32 = 0;
    const BINARY: u32 = 1;
    const TIMESTAMP: u32 = 2;
    const PIPELINE_STATISTICS: u32 = 3;
    let Some((data, size)) = crate::resource::buffer_bytes(buffer) else {
        return;
    };
    let (what, bytes) = match kind {
        OCCLUSION => (Written::Value(1 << 20), 8),
        BINARY => (Written::Value(1), 8),
        TIMESTAMP => (Written::GpuTimestamp, 8),
        PIPELINE_STATISTICS => (Written::Value(0), 88),
        _ => (Written::Value(0), 16),
    };
    let Some(end) = offset.checked_add(u64::from(count) * bytes) else {
        return;
    };
    if end > size {
        return;
    }
    #[cfg(windows)]
    let measured_occlusion = kind <= BINARY && crate::query::enabled();
    #[cfg(windows)]
    let host = measured_occlusion.then(|| host_list_held(this)).flatten();
    #[cfg(windows)]
    if measured_occlusion && count != 0
        && let Some(list) = host
    {
        list.queries.lock().unwrap_or_else(|e| e.into_inner()).hold_destination(buffer);
    }
    let _ = (heap, first);
    for i in 0..u64::from(count) {
        // Wider results are written as 8-byte pieces.
        for piece in 0..bytes / 8 {
            // SAFETY: inside the buffer, checked above.
            let at = unsafe { data.add((offset + i * bytes + piece * 8) as usize) };
            let what = if piece == 0 { what } else { Written::Value(0) };
            #[cfg(windows)]
            let what = if measured_occlusion {
                let visible = if kind == BINARY { 1 } else { 1 << 20 };
                let slot = host.zip(first.checked_add(i as u32)).and_then(|(list, index)| {
                    list.queries.lock().unwrap_or_else(|e| e.into_inner()).result_slot(heap, index)
                });
                slot.map_or(Written::OcclusionFallback(visible), |slot| {
                    Written::ResolveOcclusion { slot, kind, visible }
                })
            } else {
                what
            };
            defer_write(this, at as u64, what, 8);
        }
    }
}

/// IUnknown 3, object 4, device child 1, allocator 2.
static ALLOCATOR_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ALLOCATOR, 24>());
    f[0] = allocator_query as *const ();
    f[2] = allocator_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = allocator_reset as *const (); // 0x40
    f[9] = object::ignore as *const (); // 0x48 allocation callback
    Table(f)
};
const _: () = assert!(object::slots(&ALLOCATOR_FUNCTIONS) >= object::console_slots::ALLOCATOR);

extern "system" fn set_pipeline(this: This, pipeline: This) {
    crate::pipeline::bound(pipeline);
    #[cfg(windows)]
    with_binding(this, |state| state.set_pipeline(pipeline));
    #[cfg(not(windows))]
    let _ = this;
}

/// Pipeline syncs: waits for earlier work and cache flushes, at the top or
/// bottom of the pipe `(flags, control, address, size)`. The host orders
/// nothing between dispatches by itself: what shaders wrote is waited for
/// here as at the title's barriers (the ray-tracing structure builder has
/// no other wait between its stages).
/// (Arguments may be what earlier shaders wrote from here on:
/// `State::synced`.)
extern "system" fn sync(this: This, flags: u32, control: u32, address: u64, size: u64) {
    #[cfg(windows)]
    {
        with_state(this, |_, state| state.synced());
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            #[cfg(feature = "diagnostics")]
            {
                // The shapes of the title's calls, each once.
                static SEEN: std::sync::Mutex<Vec<(u32, u32, bool)>> = std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                let shape = (flags, control, address == 0);
                if seen.len() < 64 && !seen.contains(&shape) {
                    seen.push(shape);
                    tracing::info!(
                        flags = format_args!("{flags:#x}"),
                        control = format_args!("{control:#x}"),
                        address = format_args!("{address:#x}"),
                        size = format_args!("{size:#x}"),
                        "a pipeline sync"
                    );
                }
                crate::copystat::add(crate::copystat::C::WaitsForGroups, 1);
            }
            if crate::host::place::narrow_sync() {
                use std::sync::atomic::Ordering::Relaxed;
                if !sync_flags_need_uav(flags) {
                    crate::host::place::NARROW_STATS[7].fetch_add(1, Relaxed);
                    return;
                }
                crate::host::place::NARROW_STATS[8].fetch_add(1, Relaxed);
            }
            title_wait(this, true);
            if wait_needed(this) && !wait_shared(list) {
                // SAFETY: the same layout; no resource named.
                let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
                // SAFETY: an open list.
                unsafe { crate::barstat::rb(&list.list, &[barrier]) };
            }
        }
    }
    let _ = (this, flags, control, address, size);
}

/// Reset with console flags `(allocator, pipeline, flags)`; the flags only
/// tune the console's command memory.
extern "system" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    reset(this, allocator, pipeline)
}

#[cfg(windows)]
use crate::upload::Upload;

/// The memory of [`allocate_upload`] where no host GPU reads it by address.
#[cfg(not(windows))]
struct Upload(Vec<u8>);

#[cfg(not(windows))]
impl Upload {
    fn new(len: usize) -> Option<Upload> {
        Some(Upload(vec![0; len]))
    }
    fn start(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }
}

/// Newer lists' 0x4a0 `(size, alignment) -> pointer`: memory the list
/// owns until it is reset, which the CPU writes and the GPU reads at the
/// same address; null on failure. The title's BVH builder puts
/// its instance descriptions there (and wrote through our old
/// `E_NOTIMPL` as a pointer).
extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let at = unsafe { start.add(start.align_offset(align)) };
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).push(block);
    at
}

/// `OMSetSampleMaskX(mask)`: which samples of a 2x2 quad's pixels draws
/// may write, 16 bits per pixel.
/// Draws with a pixel shader under a mask that leaves pixels out take a
/// pipeline whose pixel shader discards them (`State::pixel_mask`), by each
/// pixel's sample 0 bit: host targets have one sample. The first mask that
/// leaves samples out is logged.
extern "system" fn sample_mask_x(this: This, mask: u64) {
    #[cfg(windows)]
    with_binding(this, |s| s.set_sample_mask(mask));
    #[cfg(not(windows))]
    let _ = this;
    use std::sync::atomic::{AtomicBool, Ordering};
    static SEEN: AtomicBool = AtomicBool::new(false);
    if mask != u64::MAX && !SEEN.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            mask = format_args!("{mask:#018x}"),
            "a sample mask that leaves samples out: masked draws discard those pixels"
        );
    }
}

/// Draw state the host has no use for (root signatures: ours come with
/// the pipeline): any arguments,
/// nothing returned.
extern "system" fn ignored_state(_: This) {}

/// The distinct values a state the host does not apply has been set to,
/// the first eight: the same value again costs two loads.
struct Noted {
    last: std::sync::atomic::AtomicU64,
    any: std::sync::atomic::AtomicBool,
    seen: std::sync::Mutex<Vec<u64>>,
}

impl Noted {
    const fn new() -> Noted {
        Noted {
            last: std::sync::atomic::AtomicU64::new(0),
            any: std::sync::atomic::AtomicBool::new(false),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// True the first time `value` is set, for the first eight values.
    fn first(&self, value: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.any.load(Relaxed) && self.last.load(Relaxed) == value {
            return false;
        }
        self.last.store(value, Relaxed);
        self.any.store(true, Relaxed);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= 8 || seen.contains(&value) {
            return false;
        }
        seen.push(value);
        true
    }
}

/// `SetPixelShaderDepthForceZOrderX(BOOL ForceOrder)` (0x248, newer lists
/// 0x258): `0` (`FALSE`) is the default automatic Z-order; non-zero (`TRUE`)
/// forces Z-order from the pixel shader's compiled directive (`LATE_Z`,
/// `EARLY_Z_THEN_LATE_Z`, `RE_Z`, `EARLY_Z_THEN_RE_Z`). Host D3D12 already
/// honours early-Z directives via `VICTORY_EARLY_DEPTH=1` and has no dynamic
/// command-list toggle for `RE_Z` pre-testing.
// shortcut: dynamic `RE_Z` pre-test override is not applied on PC D3D12.
extern "system" fn depth_force_z_order_x(_: This, force: i32) {
    static NOTED: Noted = Noted::new();
    if NOTED.first(force as u32 as u64) {
        if force == 0 {
            tracing::debug!(force, "SetPixelShaderDepthForceZOrderX: default automatic Z-order");
        } else {
            tracing::info!(
                force,
                "SetPixelShaderDepthForceZOrderX: shader-forced Z-order noted (early-Z via VICTORY_EARLY_DEPTH; dynamic RE_Z not toggled)"
            );
        }
    }
}

/// `RSSetShadingRate(baseShadingRate, combiners)` (0x3e0, newer lists
/// 0x3f0): `combiners` is null or two
/// `D3D12_SHADING_RATE_COMBINER`s. Not applied; each distinct setting
/// other than 1x1 with pass-through combiners (`D3D12_SHADING_RATE_1X1`,
/// `D3D12_SHADING_RATE_COMBINER_PASSTHROUGH`, both 0), D3D12's reset
/// state, is logged once (the first eight), to show whether the title
/// shades coarsely at all.
// shortcut: not applied; every pixel is shaded at full rate.
/// `D3D12_DISCARD_REGION` layout passed by the title to `DiscardResource`.
#[repr(C)]
struct DiscardRegion {
    num_rects: u32,
    _pad: u32,
    rects: *const [i32; 4],
    first_subresource: u32,
    num_subresources: u32,
}

/// `DiscardResource(resource, region)` (0x1b8): forwards texture discards to
/// the host command list when backed by a host texture.
extern "system" fn discard_resource(this: This, resource: This, region: *const DiscardRegion) {
    if resource.is_null() {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let Some(tex) = crate::resource::host_resource(resource)
    {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::D3D12_DISCARD_REGION;
        list.keep(tex);
        if region.is_null() {
            // SAFETY: open host command list and live host texture kept on `list`.
            unsafe { list.list.DiscardResource(tex, None) };
        } else {
            // SAFETY: checked non-null; title passes a `D3D12_DISCARD_REGION`.
            let r = unsafe { region.read_unaligned() };
            let (num_rects, rects_ptr) = if r.num_rects > 0 && !r.rects.is_null() {
                (r.num_rects, r.rects.cast::<RECT>())
            } else {
                (0, std::ptr::null())
            };
            let host_region = D3D12_DISCARD_REGION {
                NumRects: num_rects,
                pRects: rects_ptr,
                FirstSubresource: r.first_subresource,
                NumSubresources: r.num_subresources,
            };
            // SAFETY: open host command list, live host texture, and valid `host_region`.
            unsafe { list.list.DiscardResource(tex, Some(&host_region)) };
        }
    }
    #[cfg(not(windows))]
    let _ = (this, region);
}

#[cfg(windows)]
fn discard_host_texture(list: &crate::host::HostList, resource: This) {
    if resource.is_null() {
        return;
    }
    if let Some(tex) = crate::resource::host_resource(resource) {
        list.keep(tex);
        // SAFETY: open host command list and live host texture kept on `list`.
        unsafe { list.list.DiscardResource(tex, None) };
    }
}

extern "system" fn shading_rate(this: This, rate: u32, combiners: *const [u32; 2]) {
    static NOTED: Noted = Noted::new();
    // SAFETY: the title passes null or two combiners.
    let comb = unsafe { combiners.as_ref() }.copied();
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_SHADING_RATE, D3D12_SHADING_RATE_COMBINER, ID3D12GraphicsCommandList5,
        };
        use windows::core::Interface;
        if let Ok(list5) = list.list.cast::<ID3D12GraphicsCommandList5>() {
            let host_comb = comb.map(|[a, b]| [
                D3D12_SHADING_RATE_COMBINER(a as i32),
                D3D12_SHADING_RATE_COMBINER(b as i32),
            ]);
            let ptr = host_comb.as_ref().map(|c| c.as_ptr());
            // SAFETY: open `ID3D12GraphicsCommandList5`; `host_comb` lives for the call.
            unsafe { list5.RSSetShadingRate(D3D12_SHADING_RATE(rate as i32), ptr) };
            return;
        }
    }
    #[cfg(not(windows))]
    let _ = this;
    let [first, second] = comb.unwrap_or([0, 0]);
    let setting =
        u64::from(rate) | u64::from(first & 0xffff) << 16 | u64::from(second & 0xffff) << 32;
    if setting != 0 && NOTED.first(setting) {
        tracing::warn!(
            rate = format_args!("{rate:#x}"),
            combiners = ?[first, second],
            "RSSetShadingRate: a shading rate the host does not apply"
        );
    }
}

/// `RSSetShadingRateImage(image)` (0x3e8, newer lists 0x3f8): forwards VRS
/// screen-space shading rate image to `ID3D12GraphicsCommandList5` when supported.
extern "system" fn shading_rate_image(this: This, image: This) {
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        use windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList5;
        use windows::core::Interface;
        if let Ok(list5) = list.list.cast::<ID3D12GraphicsCommandList5>() {
            if image.is_null() {
                // SAFETY: open `ID3D12GraphicsCommandList5`; null clears the image.
                unsafe { list5.RSSetShadingRateImage(None) };
            } else if let Some(tex) = crate::resource::host_resource(image) {
                const SHADING_RATE_SOURCE: u32 = 0x100_0000;
                ensure_state(list, image, SHADING_RATE_SOURCE);
                list.keep(tex);
                // SAFETY: open `ID3D12GraphicsCommandList5` and live texture kept on `list`.
                unsafe { list5.RSSetShadingRateImage(tex) };
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, image);
}

/// `RSSetShadingRateX(rate, combiners, flags)` (0x3f0, newer lists 0x400):
/// clean stub logging non-default settings once.
extern "system" fn shading_rate_x(_this: This, rate: u32, combiners: *const [u32; 2], flags: u32) {
    static NOTED: Noted = Noted::new();
    // SAFETY: the title passes null or two combiners.
    let [first, second] = unsafe { combiners.as_ref() }.copied().unwrap_or([0, 0]);
    let setting = u64::from(rate)
        | u64::from(first & 0xff) << 16
        | u64::from(second & 0xff) << 24
        | u64::from(flags & 0xffff) << 32;
    if setting != 0 && NOTED.first(setting) {
        tracing::warn!(
            rate = format_args!("{rate:#x}"),
            combiners = ?[first, second],
            flags = format_args!("{flags:#x}"),
            "RSSetShadingRateX: console shading rate extension ignored"
        );
    }
}

/// The title's draw state (decision 0007, step 3), kept for its draws or
/// set on the host list at once. Without a host GPU these do nothing.
#[cfg(windows)]
mod state {
    use super::{This, with_binding, with_set_state, with_state};
    use crate::draw::{IndexView, VertexView};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

    /// `count` items at `items`, or none.
    fn items<'a, T>(items: *const T, count: u32) -> &'a [T] {
        if items.is_null() || count == 0 {
            return &[];
        }
        // SAFETY: the title passes `count` items.
        unsafe { std::slice::from_raw_parts(items, count as usize) }
    }

    pub(super) extern "system" fn topology(this: This, topology: u32) {
        with_set_state(this, |list, s| s.set_topology(list, topology));
    }
    pub(super) extern "system" fn viewports(
        this: This,
        count: u32,
        viewports: *const D3D12_VIEWPORT,
    ) {
        // (Through the draw state, which keeps them for the host list
        // that continues this one after a cut: `State::replay`.)
        with_set_state(this, |list, s| s.set_viewports(list, items(viewports, count)));
    }
    pub(super) extern "system" fn scissors(this: This, count: u32, rects: *const RECT) {
        with_set_state(this, |list, s| s.set_scissors(list, items(rects, count)));
    }
    pub(super) extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
        with_set_state(this, |list, s| {
            // SAFETY: the title passes four floats or null.
            s.set_blend_factor(list, unsafe { factor.as_ref() })
        });
    }
    pub(super) extern "system" fn stencil_ref(this: This, reference: u32) {
        with_set_state(this, |list, s| s.set_stencil_ref(list, reference));
    }
    pub(super) extern "system" fn depth_bounds(this: This, min: f32, max: f32) {
        with_set_state(this, |list, s| s.set_depth_bounds(list, min, max));
    }
    pub(super) extern "system" fn heaps(this: This, count: u32, heaps: *const This) {
        with_binding(this, |s| s.set_heaps(items(heaps, count)));
    }
    /// The title's frame at its bind of `pipeline`, one of a mirror's
    /// view's, written down before the bind (`thin`).
    pub(super) extern "system" fn mirror_frame(this: This, pipeline: This, frame: u64) {
        with_binding(this, |s| s.set_mirror_frame(pipeline, frame));
    }
    pub(super) extern "system" fn compute_table(this: This, slot: u32, handle: u64) {
        with_binding(this, |s| s.set_table(true, slot, handle));
    }
    pub(super) extern "system" fn graphics_table(this: This, slot: u32, handle: u64) {
        with_binding(this, |s| s.set_table(false, slot, handle));
    }
    pub(super) extern "system" fn compute_constant(this: This, slot: u32, value: u32, offset: u32) {
        with_binding(this, |s| s.set_constants(true, slot, &[value], offset));
    }
    pub(super) extern "system" fn graphics_constant(
        this: This,
        slot: u32,
        value: u32,
        offset: u32,
    ) {
        with_binding(this, |s| s.set_constants(false, slot, &[value], offset));
    }
    pub(super) extern "system" fn compute_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_binding(this, |s| s.set_constants(true, slot, items(values, count), offset));
    }
    pub(super) extern "system" fn graphics_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_binding(this, |s| s.set_constants(false, slot, items(values, count), offset));
    }
    /// Root constant buffer, shader resource and unordered access views.
    pub(super) extern "system" fn compute_view(this: This, slot: u32, address: u64) {
        with_binding(this, |s| s.set_view(true, slot, address));
    }
    pub(super) extern "system" fn graphics_view(this: This, slot: u32, address: u64) {
        with_binding(this, |s| s.set_view(false, slot, address));
    }
    pub(super) extern "system" fn index_buffer(this: This, view: *const IndexView) {
        // SAFETY: the title passes a view or null.
        with_binding(this, |s| s.set_index_buffer(unsafe { view.as_ref() }));
    }
    pub(super) extern "system" fn vertex_buffers(
        this: This,
        start: u32,
        count: u32,
        views: *const VertexView,
    ) {
        with_binding(this, |s| {
            if views.is_null() {
                s.clear_vertex_buffers(start, count);
            } else {
                s.set_vertex_buffers(start, items(views, count));
            }
        });
    }
    /// `(count, handles, one range, depth)`: with one range, the handles
    /// follow the first at the render target view size (128 bytes).
    pub(super) extern "system" fn targets(
        this: This,
        count: u32,
        handles: *const u64,
        one_range: i32,
        depth: *const u64,
    ) {
        let mut range_buf = [0u64; 8];
        let n = (count as usize).min(range_buf.len());
        let handles: &[u64] = if one_range != 0 && !handles.is_null() {
            // SAFETY: the title passes the first handle when `one_range != 0`.
            let first = unsafe { handles.read_unaligned() };
            for (i, slot) in range_buf[..n].iter_mut().enumerate() {
                *slot = if first == 0 {
                    0
                } else {
                    first.checked_add(128 * i as u64).unwrap_or(0)
                };
            }
            &range_buf[..n]
        } else {
            items(handles, n as u32)
        };
        // SAFETY: the title passes a handle or null.
        let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
        with_set_state(this, |list, s| s.set_targets(list, handles, depth));
    }
    pub(super) extern "system" fn draw(
        this: This,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_state(this, |list, s| {
            s.draw(list, vertices, instances, first, first_instance)
        });
    }
    pub(super) extern "system" fn dispatch(this: This, x: u32, y: u32, z: u32) {
        super::count_dispatch();
        with_state(this, |list, s| s.dispatch(list, x, y, z, 0));
    }
    /// `DispatchMesh(x, y, z)` (the PC method of List6).
    pub(super) extern "system" fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
        super::count_draw();
        with_state(this, |list, s| s.dispatch_mesh(list, [x, y, z]));
    }
    /// `DispatchMeshX(x, flags, indirect arguments, payload)`.
    /// `flags == 0`: direct dispatch `[x, 1, 1]`.
    /// `flags == 1` or non-zero `indirect`: indirect/flagged dispatch (dropped
    /// with query tainting when indirect; logged once when flagged direct).
    pub(super) extern "system" fn dispatch_mesh_x(
        this: This,
        x: u32,
        flags: u64,
        indirect: u64,
        _payload: u64,
    ) {
        super::count_draw();
        match super::classify_dispatch_mesh_x(x, flags, indirect) {
            super::DispatchMeshXAction::Indirect => {
                if let Some(list) = super::host_list(this) {
                    list.taint_queries();
                }
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::warn!(
                        flags = format_args!("{flags:#x}"),
                        indirect = format_args!("{indirect:#x}"),
                        "DispatchMeshX: indirect mesh dispatches dropped"
                    );
                });
            }
            super::DispatchMeshXAction::Skip => {}
            super::DispatchMeshXAction::Direct(groups, flagged) => {
                if flagged {
                    static FLAGGED: std::sync::Once = std::sync::Once::new();
                    FLAGGED.call_once(|| {
                        tracing::debug!(
                            flags = format_args!("{flags:#x}"),
                            "DispatchMeshX: running flagged direct mesh dispatch"
                        );
                    });
                }
                with_state(this, |list, s| s.dispatch_mesh(list, groups));
            }
        }
    }
    pub(super) extern "system" fn draw_indexed(
        this: This,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_state(this, |list, s| {
            s.draw_indexed(list, indices, instances, first, base, first_instance)
        });
    }
}

/// Without a host GPU every draw state call is ignored.
#[cfg(not(windows))]
mod state {
    pub(super) use super::dispatch;
    pub(super) use super::draw;
    pub(super) use super::draw as draw_indexed;
    pub(super) use super::draw as dispatch_mesh;
    pub(super) use super::draw as dispatch_mesh_x;
    pub(super) use super::ignored_state as blend_factor;
    pub(super) use super::ignored_state as compute_constant;
    pub(super) use super::ignored_state as compute_constants;
    pub(super) use super::ignored_state as compute_table;
    pub(super) use super::ignored_state as compute_view;
    pub(super) use super::ignored_state as graphics_constant;
    pub(super) use super::ignored_state as graphics_constants;
    pub(super) use super::ignored_state as graphics_table;
    pub(super) use super::ignored_state as graphics_view;
    pub(super) use super::ignored_state as heaps;
    pub(super) use super::ignored_state as index_buffer;
    pub(super) use super::ignored_state as scissors;
    pub(super) use super::ignored_state as stencil_ref;
    pub(super) use super::ignored_state as depth_bounds;
    pub(super) use super::ignored_state as targets;
    pub(super) use super::ignored_state as topology;
    pub(super) use super::ignored_state as vertex_buffers;
    pub(super) use super::ignored_state as viewports;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DispatchMeshXAction {
    Direct([u32; 3], bool),
    Indirect,
    Skip,
}

/// Classifies a `DispatchMeshX(x, flags, indirect, payload)` call:
/// - `indirect != 0`: indirect dispatch (arguments live in GPU memory).
/// - `flags == 0`: direct dispatch `[x, 1, 1]` (skipped if `x == 0`).
/// - `flags == 1`: flagged dispatch (indirect if `x == 0`, else flagged direct).
fn classify_dispatch_mesh_x(x: u32, flags: u64, indirect: u64) -> DispatchMeshXAction {
    if indirect != 0 {
        return DispatchMeshXAction::Indirect;
    }
    match flags {
        0 => {
            if x == 0 {
                DispatchMeshXAction::Skip
            } else {
                DispatchMeshXAction::Direct([x, 1, 1], false)
            }
        }
        1 => {
            if x == 0 {
                DispatchMeshXAction::Indirect
            } else {
                DispatchMeshXAction::Direct([x, 1, 1], true)
            }
        }
        _ => {
            if x == 0 {
                DispatchMeshXAction::Skip
            } else {
                DispatchMeshXAction::Direct([x, 1, 1], true)
            }
        }
    }
}

fn count_draw() {
    DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    DRAWS_EVER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Every draw recorded since the start (the warm-up start watches it).
static DRAWS_EVER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Draws recorded since the start, any kind ([`take_counts`] empties its own count).
pub(crate) fn draws_ever() -> u64 {
    DRAWS_EVER.load(std::sync::atomic::Ordering::Relaxed)
}

/// Draws of the kinds the host does not run yet (indirect, mesh), and
/// dispatches, counted per frame for the log.
/// shortcut: dropped until their shaders translate (decision 0007).
#[cfg(not(windows))]
extern "system" fn draw(_: This) {
    count_draw();
}

/// The byte range read by the supported single-argument host signatures.
/// Padded records are allowed, but each record must contain its argument.
fn indirect_record_bytes(args: &[[u32; 4]], stride: u32, max: u32) -> Option<u64> {
    let [[kind, ..]] = args else {
        return None;
    };
    let minimum = match *kind {
        0 => 16, // draw
        1 => 20, // indexed draw
        2 | 10 | 105 => 12, // dispatch, mesh, single-pass dispatch
        _ => return None,
    };
    (max != 0 && stride >= minimum && stride.is_multiple_of(4))
        .then(|| u64::from(stride) * u64::from(max))
}

/// Validate against the resource named by the call, not just a shadow
/// window which may also cover neighboring or overlapping allocations.
fn indirect_buffer_address(base: u64, width: u64, offset: u64, bytes: u64) -> Option<u64> {
    if bytes == 0 || !offset.is_multiple_of(4) || offset.checked_add(bytes)? > width {
        return None;
    }
    let address = base.checked_add(offset)?;
    address.checked_add(bytes)?;
    Some(address)
}

/// `ExecuteIndirect(signature, max count, arguments, offset, count buffer,
/// offset)`. The title's signatures (title+0x2479466, 2026-11-24)
/// hold one argument each: draw (stride 16), indexed draw (20), dispatch
/// (12), mesh dispatch (12), and the console's single-pass dispatch, type
/// 105 (stride 12: the three group counts; its flags live in the
/// signature, the title passes none), run as a plain dispatch. They run
/// through the host's indirect execution (`State::execute_indirect`).
/// shortcut: signatures that change root arguments are dropped (logged
/// once per signature).
extern "system" fn execute_indirect(
    this: This,
    signature: This,
    max: u32,
    arguments: This,
    offset: u64,
    count: This,
    count_offset: u64,
) {
    count_draw();
    if max == 0 {
        return;
    }
    let Some((stride, args)) = crate::signature::layout(signature) else {
        #[cfg(windows)]
        if let Some(list) = host_list(this) {
            list.taint_queries();
        }
        return;
    };
    let address = indirect_record_bytes(args, stride, max).and_then(|bytes| {
        crate::resource::buffer_bytes(arguments)
            .and_then(|(p, width)| indirect_buffer_address(p as u64, width, offset, bytes))
    });
    let counter = crate::resource::buffer_bytes(count)
        .and_then(|(p, width)| indirect_buffer_address(p as u64, width, count_offset, 4));
    let mut ran = false;
    #[cfg(windows)]
    if let ([[kind, ..]], Some(address)) = (args, address)
        && (count.is_null() || counter.is_some())
    {
        const DISPATCH: u32 = 2;
        const DISPATCH_SINGLE: u32 = 105;
        let kind = if *kind == DISPATCH_SINGLE { DISPATCH } else { *kind };
        with_state_on(host_list_held(this), this, "execute_indirect", |list, s| {
            ran = s.execute_indirect(list, (kind, stride, max), address, counter);
        });
    } else {
        #[cfg(all(windows, feature = "diagnostics"))]
        crate::pipeline::note_why(format!(
            "indirect signature {args:?}: argument range valid {}, count range valid {}",
            address.is_some(),
            count.is_null() || counter.is_some()
        ));
    }
    if ran {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        list.taint_queries();
    }
    INDIRECT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SEEN: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&(signature as usize)) {
        seen.push(signature as usize);
        tracing::info!(
            stride,
            ?args,
            max,
            address = ?address.map(|a| format!("{a:#x}")),
            counted = !count.is_null(),
            "indirect execution dropped (first time for this signature)"
        );
    }
}

/// Indirect executions dropped since the last call.
pub(crate) fn take_indirect() -> u64 {
    INDIRECT.swap(0, std::sync::atomic::Ordering::Relaxed)
}
static INDIRECT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn count_dispatch() {
    DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}
#[cfg(not(windows))]
extern "system" fn dispatch(_: This) {
    count_dispatch();
}
static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DISPATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Draws (any kind, mesh and indirect included) and compute dispatches
/// recorded since the last call.
pub(crate) fn take_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (DRAWS.swap(0, Relaxed), DISPATCHES.swap(0, Relaxed))
}

/// A GPU wait for a memory value: the list's commands after it run when
/// the 32 or 64 bits at `address` compare as asked with `reference`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ValueWait {
    address: u64,
    comparison: u32,
    reference: u64,
    mask: u64,
    wide: bool,
}

impl ValueWait {
    /// Whether the memory holds what is waited for now.
    /// shortcut: the comparison codes are taken to be the comparison
    /// functions' (1 never .. 8 always, value against reference); one not
    /// known counts as met, and so does memory that is not mapped.
    ///
    /// The value is read through the kernel, which reports memory that is
    /// not there instead of faulting (as the copies of title memory are
    /// read, `crate::host::copy_mapped`). Asking Windows first whether the
    /// memory is committed (`VirtualQuery`) walks the page tables to the
    /// end of the region: the title keeps these values in a 1.1 GB
    /// allocation (0xd00000000), where one question took about 8 ms, and a
    /// queue asks at every submission and every signal, for each queue that
    /// stands at a wait (the title has five queues). That was
    /// 1.0-2.2 s of every cutscene frame on the thread that submits (runs
    /// 36-49: "between its submissions ... kernel"; 47 of 110 looks at
    /// that thread in run 49 found it in this question).
    /// `VICTORY_WAIT_ASK=1` asks first, as before.
    pub(crate) fn met(&self) -> bool {
        #[cfg(all(windows, feature = "diagnostics"))]
        let started = std::time::Instant::now();
        let met = self.holds();
        #[cfg(all(windows, feature = "diagnostics"))]
        {
            use crate::copystat::{C, add};
            add(C::WaitChecks, 1);
            add(C::WaitCheckNs, started.elapsed().as_nanos() as u64);
        }
        met
    }

    fn holds(&self) -> bool {
        let bytes = if self.wide { 8 } else { 4 };
        if self.address == 0 {
            return true;
        }
        static ASK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *ASK.get_or_init(|| std::env::var_os("VICTORY_WAIT_ASK").is_some_and(|v| v == "1"))
            && !crate::texture::committed(self.address as *const u8, bytes)
        {
            return true;
        }
        // The low `bytes` bytes; the rest stays zero.
        let mut raw = [0u8; 8];
        if !crate::host::read_into(self.address as *const u8, &mut raw[..bytes]) {
            return true;
        }
        self.holds_for(u64::from_le_bytes(raw))
    }

    /// Where the value waited for is: address and bytes.
    #[cfg(windows)]
    pub(crate) fn place(&self) -> (usize, usize) {
        (self.address as usize, if self.wide { 8 } else { 4 })
    }

    /// Whether the wait is met with `value` at its address: evaluates
    /// `(value & mask) <op> reference` (low 32 bits for a 32-bit wait).
    /// Comparison opcodes are D3D12 `1..=8` (`NEVER`..`ALWAYS`); invalid
    /// opcodes log a warning instead of silently returning `true`.
    pub(crate) fn holds_for(&self, value: u64) -> bool {
        let (value, reference) = if self.wide {
            (value & self.mask, self.reference)
        } else {
            let mask = self.mask & 0xFFFF_FFFF;
            ((value & 0xFFFF_FFFF) & mask, self.reference & 0xFFFF_FFFF)
        };
        match self.comparison {
            1 => false,
            2 => value < reference,
            3 => value == reference,
            4 => value <= reference,
            5 => value > reference,
            6 => value != reference,
            7 => value >= reference,
            8 => true,
            other => {
                static INVALID_OP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if INVALID_OP.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                    tracing::warn!(
                        address = format_args!("{:#x}", self.address),
                        comparison = other,
                        "ValueWait: invalid comparison opcode (expected 1..=8); treating as met"
                    );
                }
                true
            }
        }
    }
}

/// The waits lists recorded since their last reset, by list.
static VALUE_WAITS: std::sync::Mutex<Vec<(usize, ValueWait)>> = std::sync::Mutex::new(Vec::new());

/// The waits of the submitted `lists` that are not met yet (taken from
/// them): what the console's GPU would stop at. The title orders work
/// between its queues this way (the title: the compute queue's
/// lighting passes wait for a value the graphics queue's depth pass writes
/// at the bottom of the pipe; run at once, they read a cleared depth
/// buffer and nothing was lit).
/// shortcut: a wait holds its whole list (and submission) back, not only
/// the commands after it.
pub(crate) fn unmet_waits(lists: &[This]) -> Vec<ValueWait> {
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let mut unmet = Vec::new();
    waits.retain(|&(list, wait)| {
        if !lists.iter().any(|&l| l as usize == list) {
            return true;
        }
        if !wait.met() {
            unmet.push(wait);
        }
        false
    });
    unmet
}

/// The waits each of the submitted `lists` recorded (taken from them),
/// met or not, at the list's first place in the submission.
#[cfg(windows)]
pub(crate) fn waits_by_list(lists: &[This]) -> Vec<Vec<ValueWait>> {
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let mut by = vec![Vec::new(); lists.len()];
    waits.retain(|&(list, wait)| {
        match lists.iter().position(|&l| l as usize == list) {
            Some(i) => {
                by[i].push(wait);
                false
            }
            None => true,
        }
    });
    by
}

fn wait_for(
    this: This,
    address: u64,
    comparison: u32,
    reference: u64,
    mask: u64,
    wide: bool,
) {
    if !(1..=8).contains(&comparison) {
        static BAD_OP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if BAD_OP.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
            tracing::warn!(
                address = format_args!("{address:#x}"),
                comparison,
                reference = format_args!("{reference:#x}"),
                mask = format_args!("{mask:#x}"),
                wide,
                "WaitValueX: invalid comparison opcode (expected 1..=8)"
            );
        }
    }
    let wait = ValueWait {
        address,
        comparison,
        reference,
        mask,
        wide,
    };
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        tracing::info!(
            address = format_args!("{address:#x}"),
            comparison,
            reference,
            wide,
            met = wait.met(),
            "a list waits for a memory value"
        );
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(host) = host_list(this) {
        crate::capture::op(std::ptr::from_ref(host) as usize, || {
            format!(
                "WAIT VALUE at {address:#x} comparison {comparison} reference {reference:#x} wide {wide} met {}",
                wait.met()
            )
        });
    }
    // The list is cut here, and the wait stands before what follows.
    #[cfg(windows)]
    if crate::queue::cuts() {
        cut(this, wait);
        return;
    }
    VALUE_WAITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((this as usize, wait));
}
pub(super) extern "system" fn wait_value32_x(
    this: This,
    address: u64,
    comparison: u32,
    reference: u32,
    mask: u32,
    _flags: u32,
) {
    wait_for(this, address, comparison, u64::from(reference), u64::from(mask), false);
}
pub(super) extern "system" fn wait_value64(
    this: This,
    address: u64,
    comparison: u32,
    reference: u64,
    _flags: u32,
) {
    wait_for(this, address, comparison, reference, u64::MAX, true);
}

/// One of the title's barrier groups, laid out as the PC's
/// `D3D12_BARRIER_GROUP`: the kind of its barriers (0 global, 1 texture,
/// 2 buffer), how many, and where they are.
#[repr(C)]
struct Group {
    kind: u32,
    count: u32,
    barriers: *const u8,
}

/// What the barriers of a call say of unordered access (what shaders write).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GroupWrites {
    /// A barrier ends an unordered access: what shaders wrote is used next.
    /// Also what is not understood (a kind unknown, no groups given).
    Ended,
    /// Unordered access only begins.
    Begun,
    /// Other accesses and layouts alone.
    Other,
}

/// Each barrier of the groups as `(kind, [sync before, sync after, access
/// before, access after])`: barriers of all kinds begin with those four
/// (16, 64 and 40 bytes a global, texture and buffer barrier). `false` if
/// a group is not one of those kinds, and nothing more is read.
///
/// # Safety
/// `groups` holds `count` groups of the title, live for the call.
unsafe fn group_barriers(groups: *const u8, count: u32, mut each: impl FnMut(u32, [u32; 4])) -> bool {
    const SIZES: [usize; 3] = [16, 64, 40];
    if groups.is_null() || count > 256 {
        return false;
    }
    let group_ptr = groups.cast::<Group>();
    for g_idx in 0..count as usize {
        // SAFETY: title passed `count` groups (`<= 256`, non-null); unaligned read avoids alignment UB.
        let g = unsafe { group_ptr.add(g_idx).read_unaligned() };
        let Some(&size) = SIZES.get(g.kind as usize) else { return false };
        if g.count > 0 && (g.barriers.is_null() || g.count > 4096) {
            return false;
        }
        for i in 0..g.count as usize {
            // SAFETY: `count` barriers of that size, each beginning with four 32-bit values.
            each(g.kind, unsafe { g.barriers.add(i * size).cast::<[u32; 4]>().read_unaligned() });
        }
    }
    true
}

/// What the groups say of unordered access ([`GroupWrites`]).
///
/// # Safety
/// As [`group_barriers`].
unsafe fn group_writes(groups: *const u8, count: u32) -> GroupWrites {
    const UNORDERED: u32 = 0x10;
    let mut found = GroupWrites::Other;
    // SAFETY: the caller's.
    let known = unsafe {
        group_barriers(groups, count, |_, [_, _, before, after]| {
            if before & UNORDERED != 0 {
                found = GroupWrites::Ended;
            } else if after & UNORDERED != 0 && found == GroupWrites::Other {
                found = GroupWrites::Begun;
            }
        })
    };
    if known { found } else { GroupWrites::Ended }
}

/// Which of the title's barrier groups record a wait for every earlier
/// shader write (`VICTORY_GROUP_WAITS`): `all` of them (unset: as it was),
/// `named` (the groups that name unordered access, before or after), or
/// `ended` (only the groups that end one). With `VICTORY_AB` naming the
/// switch (diagnostics builds): `all` in its phases on, `ended` in the others.
#[cfg(windows)]
fn group_waits(writes: GroupWrites) -> bool {
    #[cfg(feature = "diagnostics")]
    {
        static BIT: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
        if let Some(bit) = *BIT.get_or_init(|| crate::ab::bit("VICTORY_GROUP_WAITS")) {
            return crate::ab::on(bit) || writes == GroupWrites::Ended;
        }
    }
    match group_waits_set() {
        0 => true,
        1 => writes != GroupWrites::Other,
        _ => writes == GroupWrites::Ended,
    }
}

/// `VICTORY_GROUP_WAITS`: 0 unset (`all`), 1 `named`, 2 `ended`.
#[cfg(windows)]
fn group_waits_set() -> u8 {
    static SET: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *SET.get_or_init(|| match std::env::var("VICTORY_GROUP_WAITS").as_deref() {
        Ok("named") => 1,
        Ok("ended") => 2,
        _ => 0,
    })
}

/// Standard D3D12 Enhanced Barriers group descriptor as passed by the title.
#[repr(C)]
#[derive(Clone, Copy)]
struct TitleBarrierGroup {
    kind: u32,
    num: u32,
    ptr: *const u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleGlobalBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleBufferBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    resource: This,
    offset: u64,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleTextureBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    layout_before: u32,
    layout_after: u32,
    resource: This,
    subresources: [u32; 6],
    flags: u32,
}

#[cfg(windows)]
const _: () = {
    use windows::Win32::Graphics::Direct3D12::*;
    assert!(size_of::<TitleBarrierGroup>() == size_of::<D3D12_BARRIER_GROUP>());
    assert!(size_of::<TitleGlobalBarrier>() == size_of::<D3D12_GLOBAL_BARRIER>());
    assert!(size_of::<TitleBufferBarrier>() == size_of::<D3D12_BUFFER_BARRIER>());
    assert!(size_of::<TitleTextureBarrier>() == size_of::<D3D12_TEXTURE_BARRIER>());
};

/// Compact narrowed barrier record carried across the thin recording tape.
/// `kind`: 0 = global, 1 = texture UAV, 2 = buffer, 3 = texture layout/discard.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CompactBarrier {
    kind: u32,
    sync_before: u32,
    sync_after: u32,
    layout_before: u32,
    layout_after: u32,
    flags: u32,
    resource: This,
}

pub(crate) enum PackedGroups {
    Skip,
    Global,
    Narrow(Vec<CompactBarrier>),
}

/// Whether a legacy buffer state transition involves a write state or `COMMON`
/// and therefore needs an ordering barrier on the host.
fn buffer_transition_needs_uav(before: u32, after: u32) -> bool {
    // COMMON (0), UNORDERED_ACCESS (0x8), STREAM_OUT (0x100), COPY_DEST (0x400).
    const WRITE_STATES: u32 = 0x8 | 0x100 | 0x400;
    before == 0 || after == 0 || ((before | after) & WRITE_STATES) != 0
}

/// Whether console pipeline-sync flush flags include color/depth block flushes,
/// shader execution waits, full-GPU idle, or shader cache writeback/invalidation
/// that require a host barrier. Pure front-end/PFP/KCache flushes do not.
fn sync_flags_need_uav(flags: u32) -> bool {
    // Color/depth block & metadata flushes (0x3F), shader partial flushes
    // (CS/VS/PS), full idle, and L1/L2 texture/shader cache writeback/invalidate bits.
    const SYNC_MASK: u32 = 0x0000_003F
        | 0x0002_0000
        | 0x0010_0000
        | 0x0100_0000
        | 0x0020_0000
        | 0x0000_0800
        | 0x0000_1000
        | 0x0000_2000
        | 0x0004_0000
        | 0x0040_0000
        | 0x0080_0000;
    flags == 0 || (flags & SYNC_MASK) != 0
}

/// Translates a title `D3D12_BARRIER_SYNC` bitfield (including Xbox-only sync
/// bits) to valid non-split PC `D3D12_BARRIER_SYNC` bits. Preserves `0` (`NONE`)
/// when `bits == 0`; falls back to `SYNC_ALL (1)` if unmapped bits remain.
fn translate_sync_bits(bits: u32) -> u32 {
    if bits == 0 {
        return 0;
    }
    const KNOWN_PC: u32 = 0x01C2_FFFF;
    const SPLIT: u32 = 0x8000_0000;
    // Xbox Scarlett extended sync bits mapped to their PC equivalents.
    const XBOX_EXECUTE_INDIRECT: u32 = 0x0200_0000;
    const XBOX_COPY_QUEUE: u32 = 0x0400_0000;
    const XBOX_COMPUTE_EXT: u32 = 0x0800_0000;
    const XBOX_KNOWN: u32 = XBOX_EXECUTE_INDIRECT | XBOX_COPY_QUEUE | XBOX_COMPUTE_EXT;

    let mut out = bits & KNOWN_PC;
    if (bits & XBOX_EXECUTE_INDIRECT) != 0 {
        out |= 0x0000_0800; // D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
    }
    if (bits & XBOX_COPY_QUEUE) != 0 {
        out |= 0x0000_0200; // D3D12_BARRIER_SYNC_COPY
    }
    if (bits & XBOX_COMPUTE_EXT) != 0 {
        out |= 0x0000_0080; // D3D12_BARRIER_SYNC_COMPUTE_SHADING
    }
    let unknown = bits & !KNOWN_PC & !XBOX_KNOWN & !SPLIT;
    if unknown != 0 || out == 0 {
        1
    } else {
        out
    }
}

/// Masks/translates a title `D3D12_BARRIER_SYNC` bitfield to non-empty valid
/// non-split PC sync bits, falling back to `SYNC_ALL (1)` if empty or unknown.
fn safe_sync(bits: u32) -> u32 {
    let translated = translate_sync_bits(bits);
    if translated == 0 { 1 } else { translated }
}

/// Maps a `D3D12_BARRIER_LAYOUT` value to the legacy `D3D12_RESOURCE_STATES`
/// used by host texture state tracking (`None` for `UNDEFINED`).
fn barrier_layout_to_state(layout: u32) -> Option<u32> {
    match layout {
        0..=3 => Some(0),             // COMMON / PRESENT / *_QUEUE_COMMON
        4 => Some(0x4),                       // RENDER_TARGET
        5 | 0x16 | 0x1C => Some(0x8),         // UNORDERED_ACCESS
        6 => Some(0x10),                      // DEPTH_STENCIL_WRITE
        7 => Some(0x20),                      // DEPTH_STENCIL_READ
        8 | 0x15 | 0x1B => Some(0xC0),        // SHADER_RESOURCE (NON_PIXEL | PIXEL)
        9 | 0x17 | 0x1D => Some(0x800),       // COPY_SOURCE
        10 | 0x18 | 0x1E => Some(0x400),      // COPY_DEST
        11 => Some(0x2000),                   // RESOLVE_SOURCE
        12 => Some(0x1000),                   // RESOLVE_DEST
        13 => Some(0x100_0000),               // SHADING_RATE_SOURCE
        0xFFFF_FFFF => None,                  // UNDEFINED
        _ => None,
    }
}

fn global_barrier_needs_host(sync_before: u32, sync_after: u32, access_before: u32, access_after: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Any write access: RTV, UAV, DSV_WRITE, STREAM_OUT, COPY_DEST, RESOLVE_DEST, RT_AS_WRITE.
    const WRITE_ACCESS: u32 = 0x8 | 0x10 | 0x20 | 0x100 | 0x400 | 0x1000 | 0x8000;
    if sync_before == 0 || sync_after == 0 {
        return false;
    }
    // Keep COMMON (0), NO_ACCESS execution/flush barriers, and any RAW/WAR/WAW write access.
    access_before == 0
        || access_after == 0
        || access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || ((access_before | access_after) & WRITE_ACCESS) != 0
}

fn buffer_barrier_needs_host(sync_before: u32, sync_after: u32, access_before: u32, access_after: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Buffer write accesses: UAV, STREAM_OUT, COPY_DEST, RT_AS_WRITE.
    const WRITE_ACCESS: u32 = 0x10 | 0x100 | 0x400 | 0x8000;
    if sync_before == 0 || sync_after == 0 {
        return false;
    }
    // Keep COMMON (0), NO_ACCESS execution/flush barriers, and any RAW/WAR/WAW write access.
    access_before == 0
        || access_after == 0
        || access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || ((access_before | access_after) & WRITE_ACCESS) != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextureBarrierKind {
    Skip,
    UavOnly,
    ScopedGlobal,
}

fn classify_texture_barrier(
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
) -> TextureBarrierKind {
    const NO_ACCESS: u32 = 0x8000_0000;
    const UAV_ACCESS: u32 = 0x10;
    // Non-UAV texture writes: RTV, DSV_WRITE, COPY_DEST, RESOLVE_DEST.
    const NON_UAV_WRITE: u32 = 0x8 | 0x20 | 0x400 | 0x1000;
    if sync_before == 0 || sync_after == 0 {
        return TextureBarrierKind::Skip;
    }
    if access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || access_before == 0
        || access_after == 0
        || ((access_before | access_after) & NON_UAV_WRITE) != 0
    {
        return TextureBarrierKind::ScopedGlobal;
    }
    if access_before == UAV_ACCESS && access_after == UAV_ACCESS {
        return TextureBarrierKind::UavOnly;
    }
    if ((access_before | access_after) & UAV_ACCESS) != 0 {
        // UAV <-> SRV / other read accesses need a full stage/cache barrier,
        // not a legacy UAV-only barrier (especially for bindless SRV reads).
        return TextureBarrierKind::ScopedGlobal;
    }
    TextureBarrierKind::Skip
}

fn push_scoped_global(out: &mut Vec<CompactBarrier>, sync_before: u32, sync_after: u32) {
    let sb = safe_sync(sync_before);
    let sa = safe_sync(sync_after);
    if !out.iter().any(|c| c.kind == 0 && c.sync_before == sb && c.sync_after == sa) {
        out.push(CompactBarrier {
            kind: 0,
            sync_before: sb,
            sync_after: sa,
            layout_before: 0,
            layout_after: 0,
            flags: 0,
            resource: std::ptr::null(),
        });
    }
}

/// Classifies an enhanced `Barrier()` call while the title's `groups` pointer
/// is live on the calling thread, returning compact records for replay or
/// indicating that the call can be skipped or needs a global fallback.
pub(crate) fn pack_barrier_groups(count: u32, groups: *const u8) -> PackedGroups {
    thread_local! {
        static PACK_SCRATCH: std::cell::RefCell<Vec<CompactBarrier>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    if count == 0 {
        return PackedGroups::Skip;
    }
    if groups.is_null() || count > 256 {
        return PackedGroups::Global;
    }
    PACK_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        scratch.clear();
        pack_barrier_groups_into(count, groups, &mut scratch)
    })
}

fn pack_barrier_groups_into(
    count: u32,
    groups: *const u8,
    out: &mut Vec<CompactBarrier>,
) -> PackedGroups {
    let group_ptr = groups.cast::<TitleBarrierGroup>();
    for g in 0..count as usize {
        // SAFETY: title passed `count` barrier groups (`count <= 256`, non-null).
        let group = unsafe { group_ptr.add(g).read_unaligned() };
        if group.num == 0 {
            continue;
        }
        if group.ptr.is_null() || group.num > 4096 {
            return PackedGroups::Global;
        }
        match group.kind {
            0 => {
                let p = group.ptr.cast::<TitleGlobalBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` global barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if global_barrier_needs_host(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        push_scoped_global(out, b.sync_before, b.sync_after);
                    }
                }
            }
            1 => {
                let p = group.ptr.cast::<TitleTextureBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` texture barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    const DISCARD_FLAG: u32 = 0x1;
                    let has_discard = (b.flags & DISCARD_FLAG) != 0;
                    let has_layout_transition = b.layout_before != b.layout_after
                        && b.layout_after != 0xFFFF_FFFF;
                    if !b.resource.is_null() && (has_layout_transition || has_discard) {
                        out.push(CompactBarrier {
                            kind: 3,
                            sync_before: translate_sync_bits(b.sync_before),
                            sync_after: translate_sync_bits(b.sync_after),
                            layout_before: b.layout_before,
                            layout_after: b.layout_after,
                            flags: b.flags & DISCARD_FLAG,
                            resource: b.resource,
                        });
                    }
                    match classify_texture_barrier(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        TextureBarrierKind::Skip => {}
                        TextureBarrierKind::ScopedGlobal => {
                            push_scoped_global(out, b.sync_before, b.sync_after);
                        }
                        TextureBarrierKind::UavOnly => {
                            if b.resource.is_null() {
                                push_scoped_global(out, b.sync_before, b.sync_after);
                            } else {
                                out.push(CompactBarrier {
                                    kind: 1,
                                    sync_before: safe_sync(b.sync_before),
                                    sync_after: safe_sync(b.sync_after),
                                    layout_before: b.layout_before,
                                    layout_after: b.layout_after,
                                    flags: b.flags & DISCARD_FLAG,
                                    resource: b.resource,
                                });
                            }
                        }
                    }
                }
            }
            2 => {
                let p = group.ptr.cast::<TitleBufferBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` buffer barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if buffer_barrier_needs_host(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        if b.resource.is_null() {
                            return PackedGroups::Global;
                        }
                        out.push(CompactBarrier {
                            kind: 2,
                            sync_before: safe_sync(b.sync_before),
                            sync_after: safe_sync(b.sync_after),
                            layout_before: 0,
                            layout_after: 0,
                            flags: 0,
                            resource: b.resource,
                        });
                    }
                }
            }
            _ => return PackedGroups::Global,
        }
    }
    if out.is_empty() {
        PackedGroups::Skip
    } else {
        PackedGroups::Narrow(out.clone())
    }
}

/// The vectors one [`replay_narrow_barrier_groups`] call fills, kept from call
/// to call on the recording thread: a frame makes 653-816 such calls, and four
/// `Vec::new()` each was some three thousand allocations.
///
/// `D3D12_BUFFER_BARRIER::pResource` is a `ManuallyDrop` the API needs, so
/// `Vec::clear` alone would leak the reference it holds: [`BarScratch::clear`]
/// drops those and keeps the capacity.
#[cfg(windows)]
mod bar_scratch {
    use windows::Win32::Graphics::Direct3D12::*;

    use super::{Barrier, This};

    #[derive(Default)]
    pub(super) struct BarScratch {
        pub(super) globals: Vec<D3D12_GLOBAL_BARRIER>,
        pub(super) buffers: Vec<D3D12_BUFFER_BARRIER>,
        pub(super) kept: Vec<ID3D12Resource>,
        pub(super) seen: Vec<(This, u32, u32)>,
        pub(super) uavs: Vec<Barrier>,
        pub(super) groups: Vec<D3D12_BARRIER_GROUP>,
    }

    impl Drop for BarScratch {
        fn drop(&mut self) {
            self.clear();
        }
    }

    impl BarScratch {
        /// Empties every vector, dropping what `pResource` holds, and keeps the
        /// capacity.
        pub(super) fn clear(&mut self) {
            for b in &mut self.buffers {
                // SAFETY: each entry was made with `ManuallyDrop::new(Some(clone))` once.
                unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
            }
            self.buffers.clear();
            self.globals.clear();
            self.kept.clear();
            self.seen.clear();
            self.uavs.clear();
            self.groups.clear();
        }
    }

    thread_local! {
        static SCRATCH: std::cell::RefCell<BarScratch> = std::cell::RefCell::new(BarScratch::default());
    }

    /// The scratch of this thread, empty: it is taken out of the thread-local
    /// and put back, emptied, when it goes, so a panic in the caller holds
    /// nothing.
    pub(super) struct Guard {
        scratch: BarScratch,
    }

    impl std::ops::Deref for Guard {
        type Target = BarScratch;
        fn deref(&self) -> &BarScratch {
            &self.scratch
        }
    }

    impl std::ops::DerefMut for Guard {
        fn deref_mut(&mut self) -> &mut BarScratch {
            &mut self.scratch
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.scratch.clear();
            let scratch = std::mem::take(&mut self.scratch);
            let _ = SCRATCH.try_with(|cell| {
                if let Ok(mut cell) = cell.try_borrow_mut() {
                    *cell = scratch;
                }
            });
        }
    }

    /// The thread's scratch, empty.
    pub(super) fn take() -> Guard {
        Guard { scratch: SCRATCH.with(|cell| cell.replace(BarScratch::default())) }
    }
}

/// Replays compact narrowed enhanced barriers on `this`.
#[cfg(windows)]
pub(crate) fn replay_narrow_barrier_groups(this: This, count: usize, items: *const CompactBarrier) {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    with_state(this, |_, state| state.synced());
    if count == 0 || items.is_null() {
        return;
    }
    let Some(list) = host_list(this) else {
        return;
    };
    // SAFETY: caller passes `count` valid `CompactBarrier` records from the thin tape or stack.
    let slice = unsafe { std::slice::from_raw_parts(items, count) };
    let enhanced = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
    let mut g = bar_scratch::take();
    let mut need_global_uav = false;
    for &b in slice {
        match b.kind {
            0 => {
                if enhanced {
                    g.globals.push(D3D12_GLOBAL_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC(b.sync_before as i32),
                        SyncAfter: D3D12_BARRIER_SYNC(b.sync_after as i32),
                        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                    });
                } else {
                    need_global_uav = true;
                }
            }
            1 => {
                if crate::resource::is_aliased(b.resource) {
                    if enhanced {
                        let sb = D3D12_BARRIER_SYNC(b.sync_before as i32);
                        let sa = D3D12_BARRIER_SYNC(b.sync_after as i32);
                        if !g.globals.iter().any(|b| b.SyncBefore == sb && b.SyncAfter == sa) {
                            g.globals.push(D3D12_GLOBAL_BARRIER {
                                SyncBefore: sb,
                                SyncAfter: sa,
                                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                            });
                        }
                    } else {
                        need_global_uav = true;
                    }
                    continue;
                }
                let twins = uav_barrier_twins(b.resource);
                if !twins.is_empty() {
                    for tex in twins {
                        let raw = tex.as_raw().cast_const().cast();
                        if !g.uavs.iter().any(|h| h.first == raw) {
                            list.keep(&tex);
                            g.uavs.push(Barrier {
                                kind: 2,
                                flags: 0,
                                first: raw,
                                second: 0,
                                last: 0,
                            });
                        }
                    }
                } else if let Some(tex) = crate::resource::host_resource(b.resource) {
                    let raw = tex.as_raw().cast_const().cast();
                    if !g.uavs.iter().any(|h| h.first == raw) {
                        list.keep(tex);
                        g.uavs.push(Barrier {
                            kind: 2,
                            flags: 0,
                            first: raw,
                            second: 0,
                            last: 0,
                        });
                    }
                } else {
                    need_global_uav = true;
                }
            }
            2 => {
                let Some((data, size)) = crate::resource::buffer_bytes(b.resource) else {
                    need_global_uav = true;
                    continue;
                };
                // The shadow tables' read locks are held here: only a clone of a
                // resource (an AddRef) is taken, never a host list's lock.
                crate::shadow::for_each_overlapping(data as u64, size, |shadow| {
                    let raw = shadow.buffer.as_raw();
                    if !g.kept.iter().any(|r| r.as_raw() == raw) {
                        g.kept.push(shadow.buffer.clone());
                    }
                });
                if g.kept.is_empty() {
                    need_global_uav = true;
                } else {
                    let bar_scratch::BarScratch { kept, buffers, seen, uavs, .. } = &mut *g;
                    for res in kept.drain(..) {
                        let raw = res.as_raw().cast_const().cast();
                        list.keep(&res);
                        if enhanced {
                            let key = (raw, b.sync_before, b.sync_after);
                            if !seen.contains(&key) {
                                seen.push(key);
                                buffers.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC(b.sync_before as i32),
                                    SyncAfter: D3D12_BARRIER_SYNC(b.sync_after as i32),
                                    AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                                    AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                                    pResource: std::mem::ManuallyDrop::new(Some(res)),
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        } else if !uavs.iter().any(|h| h.first == raw) {
                            uavs.push(Barrier {
                                kind: 2,
                                flags: 0,
                                first: raw,
                                second: 0,
                                last: 0,
                            });
                        }
                    }
                }
            }
            3 => {
                // Texture layout transition and/or DISCARD flag.
                const DISCARD_FLAG: u32 = 0x1;
                if (b.flags & DISCARD_FLAG) != 0 {
                    discard_host_texture(list, b.resource);
                }
                if let Some(wanted) = barrier_layout_to_state(b.layout_after) {
                    ensure_state(list, b.resource, wanted);
                }
                if enhanced && b.sync_before != 0 && b.sync_after != 0 {
                    let sb = D3D12_BARRIER_SYNC(b.sync_before as i32);
                    let sa = D3D12_BARRIER_SYNC(b.sync_after as i32);
                    if !g.globals.iter().any(|gb| gb.SyncBefore == sb && gb.SyncAfter == sa) {
                        g.globals.push(D3D12_GLOBAL_BARRIER {
                            SyncBefore: sb,
                            SyncAfter: sa,
                            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                        });
                    }
                }
            }
            _ => need_global_uav = true,
        }
        if need_global_uav {
            break;
        }
    }
    if need_global_uav {
        crate::host::place::NARROW_STATS[3].fetch_add(1, Relaxed);
        // SAFETY: the same layout; no resource named.
        let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
        // SAFETY: an open list.
        unsafe { list.list.ResourceBarrier(&[barrier]) };
        return;
    }
    let mut emitted_enhanced = false;
    if (!g.globals.is_empty() || !g.buffers.is_empty())
        && let Some(list7) = list.list7()
    {
        let g = &mut *g;
        g.groups.clear();
        if !g.globals.is_empty() {
            g.groups.push(D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: g.globals.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: g.globals.as_ptr(),
                },
            });
        }
        if !g.buffers.is_empty() {
            g.groups.push(D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: g.buffers.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: g.buffers.as_ptr(),
                },
            });
        }
        // SAFETY: open list; all buffer resources are kept alive on `list` and in `buffers`.
        unsafe { list7.Barrier(&g.groups) };
        emitted_enhanced = true;
    }
    if !emitted_enhanced && (!g.globals.is_empty() || !g.buffers.is_empty()) {
        crate::host::place::NARROW_STATS[3].fetch_add(1, Relaxed);
        // SAFETY: the same layout; no resource named.
        let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
        // SAFETY: an open list.
        unsafe { list.list.ResourceBarrier(&[barrier]) };
        return;
    }
    if !g.uavs.is_empty() {
        // SAFETY: same layout as `D3D12_RESOURCE_BARRIER`; resources kept alive on `list`.
        let host = unsafe {
            std::slice::from_raw_parts(g.uavs.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(), g.uavs.len())
        };
        // SAFETY: open list and live resources.
        unsafe { list.list.ResourceBarrier(host) };
    }
    crate::host::place::NARROW_STATS[2].fetch_add(1, Relaxed);
}

/// The enhanced barriers `(group count, groups)`: buffer, texture and
/// global barriers with layouts instead of states. Every host use of a
/// title texture (clears, copies) moves its host copy to the state it needs
/// first, so only their ordering matters: one barrier on every shader
/// write (the title's buffer barriers order compute passes).
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    // The groups are read only where what they say is used: in diagnostics
    // builds, or with `VICTORY_GROUP_WAITS` set. Else every call waits, as
    // before, and nothing of them is looked at.
    #[cfg(windows)]
    let writes = if cfg!(feature = "diagnostics") || group_waits_set() != 0 {
        // SAFETY: the title's groups, for this call.
        unsafe { group_writes(groups, count) }
    } else {
        GroupWrites::Ended
    };
    // Diagnostics: counted by what they say, and left out under
    // `VICTORY_BARRIER_TEST=groups`.
    #[cfg(all(windows, feature = "diagnostics"))]
    if count > 0 {
        use crate::copystat::C;
        crate::copystat::add(C::WaitsForGroups, 1);
        crate::copystat::add(
            match writes {
                GroupWrites::Ended => C::GroupsEndWrites,
                GroupWrites::Begun => C::GroupsBeginWrites,
                GroupWrites::Other => C::GroupsOther,
            },
            1,
        );
        // SAFETY: as above.
        unsafe { group_barriers(groups, count, crate::copystat::group_barrier) };
        if crate::copystat::barrier_test() & 1 != 0 {
            return;
        }
    }
    #[cfg(windows)]
    if count > 0 {
        if crate::host::place::narrow_groups() {
            if !groups.is_null() {
                match pack_barrier_groups(count, groups) {
                    PackedGroups::Skip => {
                        with_state(this, |_, state| state.synced());
                        crate::host::place::NARROW_STATS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                    PackedGroups::Narrow(items) => {
                        replay_narrow_barrier_groups(this, items.len(), items.as_ptr());
                        return;
                    }
                    PackedGroups::Global => {
                        crate::host::place::NARROW_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            } else {
                crate::host::place::NARROW_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            with_state(this, |_, state| state.synced());
            if !crate::host::place::narrow_groups() && !group_waits(writes) {
                return;
            }
            title_wait(this, true);
            if wait_needed(this) && !wait_shared(list) {
                // SAFETY: the same layout; no resource named.
                let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
                // SAFETY: an open list.
                unsafe { crate::barstat::rb(&list.list, &[barrier]) };
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, count, groups);
}

/// The bottom-of-pipe value writes `(address, value, flush, flags)`, 32 and
/// 64 bits: done when the list has run, as the GPU would. Flag 1 writes the
/// GPU timestamp instead (64-bit form), flag 2 the system timestamp.
extern "system" fn write32(this: This, address: u64, value: u32, _flush: u32, _flags: u32) {
    defer_write(this, address, Written::Value(u64::from(value)), 4);
    value_written(this, address, u64::from(value));
}
extern "system" fn write64(this: This, address: u64, value: u64, _flush: u32, flags: u32) {
    const GPU_TIMESTAMP: u32 = 1;
    const SYSTEM_TIMESTAMP: u32 = 2;
    let what = match flags {
        GPU_TIMESTAMP => Written::GpuTimestamp,
        SYSTEM_TIMESTAMP => Written::SystemTimestamp,
        _ => Written::Value(value),
    };
    defer_write(this, address, what, 8);
    if let Written::Value(value) = what {
        value_written(this, address, value);
    }
}

/// The title wrote a value at the bottom of the pipe (not a timestamp, not
/// a query result): listed (diagnostics), and with `VICTORY_CUT_WRITES=1`
/// the host list is cut right behind it, so that the value is stored when
/// the card has run the list up to there, as on the console, and not when
/// the whole list has run. Lists of other queues wait for these values
/// (the title: the compute list that builds the depth pyramid
/// waits for one, and the meshlet culling of the same frame reads that
/// pyramid). Off by default: every such write then ends a host list, and
/// each part is a submission of its own.
fn value_written(this: This, address: u64, value: u64) {
    #[cfg(windows)]
    {
        if address == 0 || this.is_null() {
            return;
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = value;
        #[cfg(feature = "diagnostics")]
        if let Some(host) = host_list(this) {
            crate::capture::op(std::ptr::from_ref(host) as usize, || {
                format!("WRITE VALUE at {address:#x} value {value:#x}")
            });
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_CUT_WRITES").is_some_and(|v| v == "1"))
            || !crate::queue::cuts()
        {
            return;
        }
        // SAFETY: the title passes one of our lists; a list is recorded by
        // one thread at a time and is not submitted while it records.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(current) = list.host.as_ref() else {
            return;
        };
        let Some(fresh) = fresh_list() else {
            return;
        };
        reconcile_subresource_states(current);
        current.close();
        if let Some(done) = list.host.replace(fresh) {
            // The part so far keeps its waits; nothing stands before the
            // next one but this part itself.
            let waits = std::mem::take(&mut list.gate);
            list.earlier.push(Part { waits, host: done });
        }
        if let Some(host) = list.host.as_ref() {
            list.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replay(host);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, address, value);
}

fn defer_write(this: This, address: u64, what: Written, bytes: usize) {
    if address == 0 {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        list.defer_write(address as *mut u8, what, bytes);
        return;
    }
    let _ = this;
    // Without a host GPU nothing runs later: write now.
    what.write(address as *mut u8, bytes);
}

/// The list methods by their slot in older titles' lists (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, list 1, graphics list 96
/// (59 as on PC, then console ones), then versions 1-6 (6 + 1 + 1 + 11 + 3
/// + 13): 140 slots.
const METHODS: [(usize, *const ()); 58] = [
    (0, list_query as *const ()),
    (2, list_release as *const ()),
    (7, object::parent_device as *const ()),      // 0x38
    (8, list_type as *const ()),                  // 0x40
    (9, close as *const ()),                      // 0x48
    (10, reset as *const ()),                     // 0x50
    (11, clear_state as *const ()),               // 0x58
    (12, state::draw as *const ()),               // 0x60 instanced
    (13, state::draw_indexed as *const ()),       // 0x68 indexed
    (14, state::dispatch as *const ()),           // 0x70
    (15, copy_buffer_region as *const ()),        // 0x78
    (16, copy_texture_region as *const ()),       // 0x80
    (17, copy_resource as *const ()),             // 0x88
    (19, resolve as *const ()),                   // 0x98
    (20, state::topology as *const ()),           // 0xa0
    (21, state::viewports as *const ()),          // 0xa8
    (22, state::scissors as *const ()),           // 0xb0
    (23, state::blend_factor as *const ()),       // 0xb8
    (24, state::stencil_ref as *const ()),        // 0xc0
    (25, set_pipeline as *const ()),              // 0xc8
    (26, barrier as *const ()),                   // 0xd0
    (32, state::heaps as *const ()),              // 0x100
    (33, ignored_state as *const ()),             // 0x108 compute root signature
    (34, ignored_state as *const ()),             // 0x110 graphics root signature
    (35, state::compute_table as *const ()),      // 0x118
    (36, state::graphics_table as *const ()),     // 0x120
    (37, state::compute_constant as *const ()),   // 0x128
    (38, state::graphics_constant as *const ()),  // 0x130
    (39, state::compute_constants as *const ()),  // 0x138
    (40, state::graphics_constants as *const ()), // 0x140
    (41, state::compute_view as *const ()),       // 0x148 CBV
    (42, state::graphics_view as *const ()),      // 0x150 CBV
    (43, state::compute_view as *const ()),       // 0x158 SRV
    (44, state::graphics_view as *const ()),      // 0x160 SRV
    (45, state::compute_view as *const ()),       // 0x168 UAV
    (46, state::graphics_view as *const ()),      // 0x170 UAV
    (47, state::index_buffer as *const ()),       // 0x178
    (48, state::vertex_buffers as *const ()),     // 0x180
    (50, state::targets as *const ()),            // 0x190
    (51, clear_dsv as *const ()),                 // 0x198
    (52, clear_rtv as *const ()),                 // 0x1a0
    (53, clear_uav_uint as *const ()),            // 0x1a8
    (54, clear_uav_float as *const ()),           // 0x1b0
    (55, discard_resource as *const ()),          // 0x1b8
    (59, execute_indirect as *const ()),          // 0x1d8 indirect
    (60, copy_memory as *const ()),               // 0x1e0
    (68, state::depth_bounds as *const ()),       // 0x220 depth bounds
    (69, write32 as *const ()),                   // 0x228
    (70, write64 as *const ()),                   // 0x230
    (71, wait_value32_x as *const ()),            // 0x238, 32 bits
    (72, wait_value64 as *const ()),              // 0x240, 64 bits
    (73, depth_force_z_order_x as *const ()),     // 0x248 pixel shader depth order
    (83, copy_texture_region_x as *const ()),     // 0x298
    (84, copy_resource_x as *const ()),           // 0x2a0
    (124, shading_rate as *const ()),             // 0x3e0 shading rate
    (125, shading_rate_image as *const ()),       // 0x3e8 shading rate image
    (126, shading_rate_x as *const ()),           // 0x3f0 shading rate X stub
    (127, state::dispatch_mesh as *const ()),     // 0x3f8 mesh dispatch
];
/// The rest of [`METHODS`], kept apart only to stay readable.
const MORE_METHODS: [(usize, *const ()); 9] = [
    (28, begin_query as *const ()),            // 0xe0 BeginQuery
    (29, end_query as *const ()),              // 0xe8 EndQuery
    (30, resolve_queries as *const ()),        // 0xf0
    (78, dispatch_x as *const ()),             // 0x270
    (98, state::dispatch_mesh_x as *const ()), // 0x310
    (99, driver_hint as *const ()),            // 0x318
    // Pipeline syncs at the top and bottom of the pipe, 0x408 and 0x410.
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, reset_x as *const ()), // 0x448
];

/// Newer titles' lists have two more methods in the console part of the
/// base list, after the clears (0x198/0x1a0 as before) and before
/// ExecuteIndirect, which moved from 0x1d8 to 0x1e8: every slot from 0x1d8
/// on is two later. First inferred from the title's call shapes, now as
/// the console's `ID3D12GraphicsCommandList8` has it
/// (the test `newer_list_slots_are_where_the_console_puts_them` names each one
/// we fill): ExecuteIndirect 0x1e8, bottom-of-pipe writes 0x238/0x240,
/// waits 0x248/0x250, depth bounds 0x230, `RSSetShadingRate` 0x3f0
/// (`RSSetShadingRateX` 0x400 is not written), syncs 0x418/0x420, ResetX
/// 0x458 (asserts on failure).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 59 { slot + 2 } else { slot }
}

/// Methods only newer titles' lists have. 0x490: the enhanced barrier
/// `Barrier(group count, groups)`, with 16-byte groups `(type, count,
/// barriers)` and 40-byte buffer barriers (title+0x95e0 builds them).
/// 0x470: `OMSetSampleMaskX(quad sample mask)`, from the title's state
/// flush. 0x4a0: `AllocateFromCommandAllocatorX`.
const NEWER_METHODS: [(usize, *const ()); 3] = [
    (142, sample_mask_x as *const ()),
    (146, barrier_groups as *const ()),
    (148, allocate_upload as *const ()),
];

const fn list_table(newer: bool) -> [*const (); 160] {
    let mut f = object::d3d12_object(object::missing_table::<LIST, 160>());
    let mut i = 0;
    while i < METHODS.len() + MORE_METHODS.len() {
        let (slot, method) = if i < METHODS.len() {
            METHODS[i]
        } else {
            MORE_METHODS[i - METHODS.len()]
        };
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    let mut i = 0;
    while newer && i < NEWER_METHODS.len() {
        f[NEWER_METHODS[i].0] = NEWER_METHODS[i].1;
        i += 1;
    }
    f
}

/// Every slot up to the limit exists and logs, for the methods newer
/// titles add.
static LIST_FUNCTIONS: Table<160> = Table(list_table(false));
static NEWER_LIST_FUNCTIONS: Table<160> = Table(list_table(true));
const _: () = assert!(object::slots(&LIST_FUNCTIONS) >= object::console_slots::LIST);
const _: () = assert!(object::slots(&NEWER_LIST_FUNCTIONS) >= object::console_slots::LIST);
/// Of lists whose calls are written down.
#[cfg(windows)]
static THIN_FUNCTIONS: Table<160> = Table(thin::table(false));
#[cfg(windows)]
static NEWER_THIN_FUNCTIONS: Table<160> = Table(thin::table(true));
#[cfg(windows)]
const _: () = assert!(object::slots(&THIN_FUNCTIONS) >= object::console_slots::LIST);
#[cfg(windows)]
const _: () = assert!(object::slots(&NEWER_THIN_FUNCTIONS) >= object::console_slots::LIST);

#[cfg(test)]
mod tests {
    use super::*;

    /// One call's unordered access barriers fold into one on every
    /// resource after a write, and go when nothing wrote; others stay in
    /// order.
    #[test]
    fn uav_barriers_fold() {
        let on = |r: usize| Barrier { first: r as This, ..UAV_BARRIER };
        let moved = |r: usize| Barrier { kind: 0, first: r as This, ..UAV_BARRIER };
        let kinds = |host: &[Barrier]| host.iter().map(|b| (b.kind, b.first as usize)).collect::<Vec<_>>();

        let mut host = [moved(1), on(2), UAV_BARRIER, moved(3), UAV_BARRIER];
        let (n, all) = fold_uavs(&mut host, true, false);
        assert_eq!((kinds(&host[..n]), all), (vec![(0, 1), (0, 3)], true));

        let mut host = [on(2), moved(1), on(4)];
        let (n, all) = fold_uavs(&mut host, true, false);
        assert_eq!((kinds(&host[..n]), all), (vec![(2, 2), (0, 1), (2, 4)], false));
        let (n, all) = fold_uavs(&mut host, true, true);
        assert_eq!((kinds(&host[..n]), all), (vec![(0, 1)], true));

        let mut host = [on(2), UAV_BARRIER, moved(1)];
        let (n, all) = fold_uavs(&mut host, false, true);
        assert_eq!((kinds(&host[..n]), all), (vec![(0, 1)], false));
    }
    use crate::object::slot;

    /// Every slot a newer list fills sits where
    /// the console's `ID3D12GraphicsCommandList8` puts
    /// the method it answers, named here by that method's name.
    #[test]
    fn newer_list_slots_are_where_the_console_puts_them() {
        let at = |offset: usize| NEWER_LIST_FUNCTIONS.0[offset / 8];
        #[rustfmt::skip]
        let slots = [
            (0x0, list_query as *const (), "QueryInterface"),
            (0x8, object::add_ref as *const (), "AddRef"),
            (0x10, list_release as *const (), "Release"),
            (0x38, object::parent_device as *const (), "GetDevice"),
            (0x40, list_type as *const (), "GetType"),
            (0x48, close as *const (), "Close"),
            (0x50, reset as *const (), "Reset"),
            (0x58, clear_state as *const (), "ClearState"),
            (0x60, state::draw as *const (), "DrawInstanced"),
            (0x68, state::draw_indexed as *const (), "DrawIndexedInstanced"),
            (0x70, state::dispatch as *const (), "Dispatch"),
            (0x78, copy_buffer_region as *const (), "CopyBufferRegion"),
            (0x80, copy_texture_region as *const (), "CopyTextureRegion"),
            (0x88, copy_resource as *const (), "CopyResource"),
            (0x98, resolve as *const (), "ResolveSubresource"),
            (0xa0, state::topology as *const (), "IASetPrimitiveTopology"),
            (0xa8, state::viewports as *const (), "RSSetViewports"),
            (0xb0, state::scissors as *const (), "RSSetScissorRects"),
            (0xb8, state::blend_factor as *const (), "OMSetBlendFactor"),
            (0xc0, state::stencil_ref as *const (), "OMSetStencilRef"),
            (0xc8, set_pipeline as *const (), "SetPipelineState"),
            (0xd0, barrier as *const (), "ResourceBarrier"),
            (0xe0, begin_query as *const (), "BeginQuery"),
            (0xe8, end_query as *const (), "EndQuery"),
            (0xf0, resolve_queries as *const (), "ResolveQueryData"),
            (0x100, state::heaps as *const (), "SetDescriptorHeaps"),
            (0x108, ignored_state as *const (), "SetComputeRootSignature"),
            (0x110, ignored_state as *const (), "SetGraphicsRootSignature"),
            (0x118, state::compute_table as *const (), "SetComputeRootDescriptorTable"),
            (0x120, state::graphics_table as *const (), "SetGraphicsRootDescriptorTable"),
            (0x128, state::compute_constant as *const (), "SetComputeRoot32BitConstant"),
            (0x130, state::graphics_constant as *const (), "SetGraphicsRoot32BitConstant"),
            (0x138, state::compute_constants as *const (), "SetComputeRoot32BitConstants"),
            (0x140, state::graphics_constants as *const (), "SetGraphicsRoot32BitConstants"),
            (0x148, state::compute_view as *const (), "SetComputeRootConstantBufferView"),
            (0x150, state::graphics_view as *const (), "SetGraphicsRootConstantBufferView"),
            (0x158, state::compute_view as *const (), "SetComputeRootShaderResourceView"),
            (0x160, state::graphics_view as *const (), "SetGraphicsRootShaderResourceView"),
            (0x168, state::compute_view as *const (), "SetComputeRootUnorderedAccessView"),
            (0x170, state::graphics_view as *const (), "SetGraphicsRootUnorderedAccessView"),
            (0x178, state::index_buffer as *const (), "IASetIndexBuffer"),
            (0x180, state::vertex_buffers as *const (), "IASetVertexBuffers"),
            (0x190, state::targets as *const (), "OMSetRenderTargets"),
            (0x198, clear_dsv as *const (), "ClearDepthStencilView"),
            (0x1a0, clear_rtv as *const (), "ClearRenderTargetView"),
            (0x1a8, clear_uav_uint as *const (), "ClearUnorderedAccessViewUint"),
            (0x1b0, clear_uav_float as *const (), "ClearUnorderedAccessViewFloat"),
            (0x1b8, discard_resource as *const (), "DiscardResource"),
            (0x1e8, execute_indirect as *const (), "ExecuteIndirect"),
            (0x1f0, copy_memory as *const (), "CopyMemoryToMemoryX"),
            (0x230, state::depth_bounds as *const (), "OMSetDepthBoundsX"),
            (0x238, write32 as *const (), "Write32BitValueBottomOfPipeX"),
            (0x240, write64 as *const (), "Write64BitValueBottomOfPipeX"),
            (0x248, wait_value32_x as *const (), "Wait32BitValueX"),
            (0x250, wait_value64 as *const (), "Wait64BitValueX"),
            (0x258, depth_force_z_order_x as *const (), "SetPixelShaderDepthForceZOrderX"),
            (0x280, dispatch_x as *const (), "DispatchX"),
            (0x2a8, copy_texture_region_x as *const (), "CopyTextureRegionX"),
            (0x2b0, copy_resource_x as *const (), "CopyResourceX"),
            (0x320, state::dispatch_mesh_x as *const (), "DispatchMeshX"),
            (0x328, driver_hint as *const (), "DriverHintX"),
            (0x3f0, shading_rate as *const (), "RSSetShadingRate"),
            (0x3f8, shading_rate_image as *const (), "RSSetShadingRateImage"),
            (0x400, shading_rate_x as *const (), "RSSetShadingRateX"),
            (0x408, state::dispatch_mesh as *const (), "DispatchMesh"),
            (0x418, sync as *const (), "SyncTopOfPipeX"),
            (0x420, sync as *const (), "SyncBottomOfPipeX"),
            (0x458, reset_x as *const (), "ResetX"),
            (0x470, sample_mask_x as *const (), "OMSetSampleMaskX"),
            (0x490, barrier_groups as *const (), "Barrier"),
            (0x4a0, allocate_upload as *const (), "AllocateFromCommandAllocatorX"),
        ];
        for (offset, method, name) in slots {
            assert_eq!(at(offset), method, "{name} at {offset:#x}");
        }
        // Thin lists record it into their stream, which runs it later.
        #[cfg(windows)]
        assert_eq!(
            NEWER_THIN_FUNCTIONS.0[0x470 / 8],
            thin::sample_mask as *const ()
        );
    }

    /// A state value is noted the first time it is set, for the first
    /// eight values; the depth order and shading rate slots take theirs
    /// (null combiners too) without applying them.
    #[test]
    fn unapplied_states_are_noted_once_each() {
        let noted = Noted::new();
        let firsts: Vec<bool> = [3, 3, 4, 3, 4].map(|v| noted.first(v)).into();
        assert_eq!(firsts, [true, false, true, false, false]);
        // Eight in all.
        assert_eq!((10..20).filter(|&v| noted.first(v)).count(), 6);
        let list = std::ptr::null();
        depth_force_z_order_x(list, 1);
        depth_force_z_order_x(list, 0);
        shading_rate(list, 0, std::ptr::null());
        shading_rate(list, 0x5, &[1, 0]);
        shading_rate(list, 0x5, std::ptr::null());
    }

    /// Only the oldest idle lists, those past the age, are stale (memory
    /// stack by skornuta, skornuta/victory-memory-stack 57fb136, GPL-3.0).
    #[cfg(windows)]
    #[test]
    fn only_the_oldest_idle_lists_are_stale() {
        assert_eq!(stale([10, 20, 900, 950].into_iter(), 1000, 100), 2);
        assert_eq!(stale([950u64].into_iter(), 1000, 100), 0);
        assert_eq!(stale(std::iter::empty(), 1000, 100), 0);
        // A clock that reads earlier than a push does not make it stale.
        assert_eq!(stale([2000u64].into_iter(), 1000, 100), 0);
    }

    /// What barrier groups say of unordered access, from the access before
    /// and after of each barrier; groups not understood count as ending one.
    #[test]
    fn barrier_groups_are_read_for_unordered_access() {
        const UNORDERED: u32 = 0x10;
        // Global barriers: sync before, sync after, access before, access after.
        let global = |access: [[u32; 2]; 2]| access.map(|[before, after]| [0u32, 0, before, after]);
        let writes = |kind: u32, barriers: &[[u32; 4]]| {
            let group = Group { kind, count: barriers.len() as u32, barriers: barriers.as_ptr().cast() };
            // SAFETY: one group of that many barriers, alive for the call.
            unsafe { group_writes(std::ptr::from_ref(&group).cast(), 1) }
        };
        assert_eq!(writes(0, &global([[1, 2], [UNORDERED, 2]])), GroupWrites::Ended);
        assert_eq!(writes(0, &global([[1, UNORDERED], [2, 4]])), GroupWrites::Begun);
        assert_eq!(writes(0, &global([[1, 2], [4, 8]])), GroupWrites::Other);
        // A kind unknown, and no groups given.
        assert_eq!(writes(3, &global([[1, 2], [4, 8]])), GroupWrites::Ended);
        // SAFETY: nothing is read.
        assert_eq!(unsafe { group_writes(std::ptr::null(), 2) }, GroupWrites::Ended);
    }

    #[test]
    fn every_inline_command_falls_back_to_the_table() {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        let hr = create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list);
        assert_eq!(hr, S_OK);
        // What the title's inline draw checks: put < draw limit.
        // SAFETY: the list is 0x560 bytes.
        let (put, draw_limit, api_limit) = unsafe {
            let at = |o: usize| list.cast::<u8>().add(o).cast::<u64>().read();
            (at(0x18), at(0x28), at(0x30))
        };
        assert!(put >= draw_limit && put >= api_limit);
        // The console's ID3D12GraphicsCommandList6, as the title asks.
        let mut same = null;
        assert_eq!(list_query(list, &LIST_IIDS[7], &mut same), S_OK);
        assert_eq!(same, list);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x10)(list), 1);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x40)(list), 0);
        assert_eq!(
            slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list),
            S_OK
        );
        // List-owned upload memory: aligned, writable, gone at reset.
        let p = allocate_upload(list, 40, 0x100);
        assert!(!p.is_null() && (p as usize).is_multiple_of(0x100));
        // SAFETY: 40 bytes were handed out.
        unsafe { p.write_bytes(0xab, 40) };
        assert!(allocate_upload(list, 8, 0x30).is_null(), "not a power of two");
        assert_eq!(reset(list, allocator, null), S_OK);
        // SAFETY: the list is ours.
        assert!(unsafe { &(*list.cast::<List>()).uploads }.lock().unwrap().is_empty());
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        assert_eq!(release(list), 0);
        assert_eq!(release(allocator), 0);
    }

    #[test]
    fn indirect_single_argument_records_use_their_declared_stride() {
        for (kind, stride) in [(0, 16), (1, 20), (2, 12), (10, 12), (105, 12)] {
            let args = [[kind, 0, 0, 0]];
            assert_eq!(
                indirect_record_bytes(&args, stride, 1),
                Some(u64::from(stride))
            );
            assert_eq!(
                indirect_record_bytes(&args, stride + 4, 3),
                Some(u64::from(stride + 4) * 3)
            );
            assert_eq!(indirect_record_bytes(&args, stride - 4, 1), None);
            assert_eq!(indirect_record_bytes(&args, stride + 1, 1), None);
            assert_eq!(indirect_record_bytes(&args, stride, 0), None);
        }
        assert_eq!(indirect_record_bytes(&[], 12, 1), None);
        assert_eq!(indirect_record_bytes(&[[999, 0, 0, 0]], 12, 1), None);
        assert_eq!(indirect_record_bytes(&[[2, 0, 0, 0]; 2], 24, 1), None);
        let large = u32::MAX - 3;
        assert_eq!(
            indirect_record_bytes(&[[2, 0, 0, 0]], large, u32::MAX),
            Some(u64::from(large) * u64::from(u32::MAX))
        );
    }

    #[test]
    fn indirect_argument_and_count_ranges_stay_inside_the_named_buffer() {
        let base = 0x1000;
        // Three padded 16-byte records at an offset of 16.
        assert_eq!(indirect_buffer_address(base, 64, 16, 48), Some(0x1010));
        assert_eq!(indirect_buffer_address(base, 64, 20, 48), None);
        // The last dword of a count buffer is valid; the next is not.
        assert_eq!(indirect_buffer_address(base, 64, 60, 4), Some(0x103c));
        assert_eq!(indirect_buffer_address(base, 64, 64, 4), None);
        assert_eq!(indirect_buffer_address(base, 63, 60, 4), None);
        assert_eq!(indirect_buffer_address(base, 64, 1, 4), None);
        assert_eq!(indirect_buffer_address(base, 64, 0, 0), None);
        assert_eq!(
            indirect_buffer_address(base, u64::MAX, u64::MAX - 3, 4),
            None
        );
        assert_eq!(indirect_buffer_address(u64::MAX - 3, 64, 4, 4), None);
        assert_eq!(indirect_buffer_address(u64::MAX - 7, 64, 4, 4), None);
    }

    #[test]
    fn indirect_method_keeps_both_console_list_slots() {
        let method = execute_indirect as *const ();
        assert_eq!(list_table(false)[59], method);
        assert_eq!(list_table(true)[61], method);
    }

    /// An offset near `u64::MAX` must not overflow and write outside the
    /// query destination buffer.
    #[test]
    fn resolve_queries_rejects_overflowing_offset() {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        assert_eq!(
            create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list),
            S_OK
        );
        let buffer = crate::resource::test_buffer(64);
        // Used to overflow `offset + count * 8` (panic in debug, wrap in release).
        resolve_queries(list, null, 0, 0, 2, buffer, u64::MAX - 8);
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        for object in [buffer, list, allocator] {
            assert_eq!(release(object), 0);
        }
    }

    /// A back-copied texture written, whose memory the title then reuses
    /// (its ticket goes stale), and written again in the same list: the
    /// second write re-registers the read-back. The old dedup stopped at the
    /// stale entry and dropped it, a missed read-back (the title's ocean
    /// height map read back nothing).
    #[cfg(windows)]
    #[test]
    fn a_rewritten_back_texture_after_reuse_is_read_back() {
        let _turn = crate::indirect::tests::warp_turn();
        use crate::object::guid;
        use crate::resource::{create_committed, readback_test_descriptions};
        let Some(_) = crate::host::host() else {
            return; // no host GPU here
        };
        // Make 256x256 R32_FLOAT a back-copied kind, deterministically,
        // independent of the environment.
        let _test_kinds = ResetTestKinds(crate::texback::TEST_KINDS.replace(Some(&[(256, 256, 41)])));
        struct ResetTestKinds(Option<&'static [(u64, u32, u32)]>);
        impl Drop for ResetTestKinds {
            fn drop(&mut self) {
                crate::texback::TEST_KINDS.set(self.0);
            }
        }
        let null = std::ptr::null();
        let (heap, desc) = readback_test_descriptions();
        let resource = guid(
            0x696442be,
            0xa72e,
            0x4059,
            [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
        );
        let mut tex = null;
        assert_eq!(
            create_committed(null, &heap, 0, &desc, 0, null.cast(), &resource, &mut tex),
            S_OK
        );
        let (_, at, _) = crate::resource::title_texture(tex).expect("synthetic title texture");
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        let new_list = || {
            let mut allocator = null;
            assert_eq!(create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator), S_OK);
            let mut list = null;
            assert_eq!(create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list), S_OK);
            (list, allocator)
        };
        let (list, allocator) = new_list();
        let host = host_list(list).expect("a host list");
        host.texture_written(tex);
        assert!(host.back_wanted_fresh(tex), "the write registered a read-back");
        // The title reuses the texture's memory: the ticket goes stale.
        crate::texback::replaced(at);
        assert!(!host.back_wanted_fresh(tex), "the reuse invalidated the read-back");
        // Written again in the same list: the read-back is re-registered, not
        // dropped (the old dedup saw an entry for this texture and stopped).
        host.texture_written(tex);
        assert!(host.back_wanted_fresh(tex), "the second write re-registered the read-back");
        host.close();
        assert_eq!(host.texture_back_count(), 1, "the rewritten texture was read back");
        eprintln!("texture ticket regression exercised on host device");
        assert_eq!(release(list), 0);
        assert_eq!(release(allocator), 0);
        assert_eq!(release(tex), 0);
    }

    #[test]
    fn narrow_barrier_classification() {
        // Legacy buffer transitions: read-to-read skipped, write/COMMON kept.
        assert!(!buffer_transition_needs_uav(0x40, 0x80)); // NON_PIXEL_SRV -> PIXEL_SRV
        assert!(!buffer_transition_needs_uav(0x1, 0x200)); // VERTEX_AND_CB -> INDIRECT_ARG
        assert!(buffer_transition_needs_uav(0x8, 0x40)); // UAV -> SRV
        assert!(buffer_transition_needs_uav(0x400, 0x1)); // COPY_DEST -> VERTEX_AND_CB
        assert!(buffer_transition_needs_uav(0, 0x80)); // COMMON -> SRV

        // Console pipeline sync flags: color/depth block flushes, shader partial
        // flushes, idle and L1/L2 flushes kept; pure front-end flushes skipped.
        assert!(sync_flags_need_uav(0));
        assert!(sync_flags_need_uav(0x0002_0000)); // CS partial
        assert!(sync_flags_need_uav(0x0020_0000)); // idle
        assert!(sync_flags_need_uav(0x0000_0800)); // BOP L2 writeback
        assert!(sync_flags_need_uav(0x0000_0004 | 0x0000_0008)); // color/depth block data kept
        assert!(!sync_flags_need_uav(0x4000_0000 | 0x0800_0000)); // PFP/KCache only

        // NO_ACCESS execution barriers (with non-zero syncs) are preserved across all kinds.
        assert!(global_barrier_needs_host(0x80, 0x10, 0x8000_0000, 0x8000_0000));
        assert!(buffer_barrier_needs_host(0x80, 0x800, 0x10, 0x8000_0000));
        assert_eq!(
            classify_texture_barrier(0x40, 0x10, 0x8000_0000, 0x8000_0000),
            TextureBarrierKind::ScopedGlobal
        );
        // SYNC_NONE barriers are skipped.
        assert!(!global_barrier_needs_host(0, 0x10, 0x8000_0000, 0x8000_0000));
        assert!(!buffer_barrier_needs_host(0x80, 0, 0x10, 0x80));
        assert_eq!(classify_texture_barrier(0, 0x10, 0x8, 0x80), TextureBarrierKind::Skip);

        // WAR (read -> write) barriers are preserved; pure read -> read barriers are skipped.
        assert!(global_barrier_needs_host(0x10, 0x40, 0x80, 0x8)); // SRV -> RTV
        assert!(!global_barrier_needs_host(0x10, 0x80, 0x80, 0x80)); // SRV -> SRV
        assert!(buffer_barrier_needs_host(0x10, 0x80, 0x80, 0x10)); // SRV -> UAV
        assert!(!buffer_barrier_needs_host(0x8, 0x10, 0x1, 0x80)); // VB -> SRV

        // Enhanced texture barriers: RTV -> SRV narrows to a deduplicated stage-scoped global
        // barrier (never dropped), pure read -> read is skipped, and UAV -> UAV targets the texture.
        let tex_rt_to_srv = [
            TitleTextureBarrier {
                sync_before: 0x40,   // RENDER_TARGET
                sync_after: 0x10,    // PIXEL_SHADING
                access_before: 0x8,  // RENDER_TARGET
                access_after: 0x80,  // SHADER_RESOURCE
                layout_before: 4,
                layout_after: 5,
                resource: std::ptr::null(),
                subresources: [0; 6],
                flags: 0,
            },
            TitleTextureBarrier {
                sync_before: 0x40,
                sync_after: 0x10,
                access_before: 0x8,
                access_after: 0x80,
                layout_before: 4,
                layout_after: 5,
                resource: std::ptr::null(),
                subresources: [0; 6],
                flags: 0,
            },
        ];
        let group = TitleBarrierGroup {
            kind: 1,
            num: 2,
            ptr: tex_rt_to_srv.as_ptr().cast(),
        };
        match pack_barrier_groups(1, (&raw const group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 0);
                assert_eq!(items[0].sync_before, 0x40);
                assert_eq!(items[0].sync_after, 0x10);
            }
            _ => panic!("expected deduplicated scoped global barrier for RTV -> SRV"),
        }

        let tex_read_to_read = TitleTextureBarrier {
            sync_before: 0x10,   // PIXEL_SHADING
            sync_after: 0x200,   // COPY
            access_before: 0x80, // SHADER_RESOURCE
            access_after: 0x800, // COPY_SOURCE
            layout_before: 5,
            layout_after: 6,
            resource: std::ptr::null(),
            subresources: [0; 6],
            flags: 0,
        };
        let group = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: (&raw const tex_read_to_read).cast(),
        };
        assert!(matches!(pack_barrier_groups(1, (&raw const group).cast()), PackedGroups::Skip));

        let fake_res = 0x1234usize as This;
        let tex_uav_to_uav = TitleTextureBarrier {
            sync_before: 0x80,   // COMPUTE_SHADING
            sync_after: 0x80,    // COMPUTE_SHADING
            access_before: 0x10, // UNORDERED_ACCESS
            access_after: 0x10,  // UNORDERED_ACCESS
            layout_before: 7,
            layout_after: 7,
            resource: fake_res,
            subresources: [0; 6],
            flags: 0,
        };
        let group = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: (&raw const tex_uav_to_uav).cast(),
        };
        match pack_barrier_groups(1, (&raw const group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 1);
                assert_eq!(items[0].resource, fake_res);
            }
            _ => panic!("expected targeted texture UAV barrier"),
        }

        // Enhanced buffer UAV -> indirect barrier narrows to one CompactBarrier.
        let buf_uav = TitleBufferBarrier {
            sync_before: 0x80,   // COMPUTE_SHADING
            sync_after: 0x800,   // EXECUTE_INDIRECT
            access_before: 0x10, // UNORDERED_ACCESS
            access_after: 0x200, // INDIRECT_ARGUMENT
            resource: fake_res,
            offset: 0,
            size: u64::MAX,
        };
        let group = TitleBarrierGroup {
            kind: 2,
            num: 1,
            ptr: (&raw const buf_uav).cast(),
        };
        match pack_barrier_groups(1, (&raw const group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 2);
                assert_eq!(items[0].sync_before, 0x80);
                assert_eq!(items[0].sync_after, 0x800);
                assert_eq!(items[0].resource, fake_res);
            }
            _ => panic!("expected narrowed buffer barrier"),
        }

        // Split sync flag is stripped; unknown bits fall back to SYNC_ALL (1).
        assert_eq!(safe_sync(0x80 | 0x8000_0000), 0x80);
        assert_eq!(safe_sync(0x0001_0000), 1);
    }

    #[test]
    fn value_wait_masking_and_comparison_validation() {
        let w32 = ValueWait {
            address: 0x1000,
            comparison: 3, // EQUAL
            reference: 0x0000_0020,
            mask: 0x0000_00FF,
            wide: false,
        };
        assert!(w32.holds_for(0xDEAD_0020));
        assert!(!w32.holds_for(0xDEAD_0021));
        // Upper 32 bits are ignored for 32-bit waits.
        assert!(w32.holds_for(0xFFFF_FFFF_1234_0020));

        // 64-bit wait uses full u64::MAX mask.
        let w64 = ValueWait {
            address: 0x2000,
            comparison: 7, // GREATER_EQUAL
            reference: 0x1_0000_0005,
            mask: u64::MAX,
            wide: true,
        };
        assert!(!w64.holds_for(0x1_0000_0004));
        assert!(w64.holds_for(0x1_0000_0005));
        assert!(w64.holds_for(0x2_0000_0000));

        // All comparison opcodes 1..=8.
        let check = |op: u32, val: u64, ref_val: u64| {
            ValueWait {
                address: 0x3000,
                comparison: op,
                reference: ref_val,
                mask: u64::MAX,
                wide: true,
            }
            .holds_for(val)
        };
        assert!(!check(1, 5, 5)); // NEVER
        assert!(check(2, 4, 5) && !check(2, 5, 5)); // LESS
        assert!(check(3, 5, 5) && !check(3, 4, 5)); // EQUAL
        assert!(check(4, 5, 5) && !check(4, 6, 5)); // LESS_EQUAL
        assert!(check(5, 6, 5) && !check(5, 5, 5)); // GREATER
        assert!(check(6, 4, 5) && !check(6, 5, 5)); // NOT_EQUAL
        assert!(check(7, 5, 5) && !check(7, 4, 5)); // GREATER_EQUAL
        assert!(check(8, 0, 999)); // ALWAYS
        // Invalid opcodes (0 or 9) warn and do not panic.
        assert!(check(0, 5, 5));
        assert!(check(9, 5, 5));
    }

    #[test]
    fn resource_state_per_subresource_transitions_preserve_siblings() {
        let mut st = ResourceState::new(0x10); // DEPTH_WRITE
        assert!(st.is_uniform());
        // No-op per-subresource transition stays uniform.
        assert!(st.transition(0, 0x10, 2).is_empty());
        assert!(st.is_uniform());

        // Transition depth plane (sub 0) to DEPTH_READ (0x20); stencil plane (sub 1) stays DEPTH_WRITE.
        let emitted = st.transition(0, 0x20, 2);
        assert_eq!(emitted, vec![(0, 0x10, 0x20)]);
        assert!(!st.is_uniform());
        assert_eq!(st.state_of(0), 0x20);
        assert_eq!(st.state_of(1), 0x10);

        // Transitioning sub 0 to DEPTH_READ again is a no-op.
        assert!(st.transition(0, 0x20, 2).is_empty());

        // Whole-resource transition to SHADER_RESOURCE (0xC0) emits per-subresource
        // barriers from each plane's actual state and collapses back to Uniform.
        let whole = st.transition(ALL_SUBRESOURCES, 0xC0, 2);
        assert_eq!(whole, vec![(0, 0x20, 0xC0), (1, 0x10, 0xC0)]);
        assert!(st.is_uniform());
        assert_eq!(st.state_of(0), 0xC0);
        assert_eq!(st.state_of(1), 0xC0);
    }

    #[test]
    fn enhanced_barrier_sync_translation_and_texture_layout_discard() {
        // Xbox-only sync bits translate to PC equivalents instead of SYNC_ALL (1).
        assert_eq!(translate_sync_bits(0), 0);
        assert_eq!(safe_sync(0x0200_0000), 0x0000_0800); // XBOX_EXECUTE_INDIRECT -> EXECUTE_INDIRECT
        assert_eq!(safe_sync(0x0400_0000), 0x0000_0200); // XBOX_COPY_QUEUE -> COPY
        assert_eq!(safe_sync(0x0200_0000 | 0x80 | 0x8000_0000), 0x0000_0880);

        // Layout transition + DISCARD flag on a non-null texture is preserved as kind == 3.
        let fake_tex = 0x5678usize as This;
        let tex_discard = TitleTextureBarrier {
            sync_before: 0,             // NONE
            sync_after: 0x40,           // RENDER_TARGET
            access_before: 0x8000_0000, // NO_ACCESS
            access_after: 0x8,          // RENDER_TARGET
            layout_before: 0xFFFF_FFFF, // UNDEFINED
            layout_after: 4,            // RENDER_TARGET
            resource: fake_tex,
            subresources: [0; 6],
            flags: 1,                   // DISCARD
        };
        let group = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: (&raw const tex_discard).cast(),
        };
        match pack_barrier_groups(1, (&raw const group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 3);
                assert_eq!(items[0].layout_before, 0xFFFF_FFFF);
                assert_eq!(items[0].layout_after, 4);
                assert_eq!(items[0].flags, 1);
                assert_eq!(items[0].resource, fake_tex);
            }
            _ => panic!("expected texture layout/discard CompactBarrier"),
        }
        assert_eq!(barrier_layout_to_state(4), Some(0x4));
        assert_eq!(barrier_layout_to_state(6), Some(0x10));
        assert_eq!(barrier_layout_to_state(0xFFFF_FFFF), None);
    }

    #[test]
    fn dispatch_mesh_x_flags_handling() {
        assert_eq!(classify_dispatch_mesh_x(4, 0, 0), DispatchMeshXAction::Direct([4, 1, 1], false));
        assert_eq!(classify_dispatch_mesh_x(0, 0, 0), DispatchMeshXAction::Skip);
        assert_eq!(classify_dispatch_mesh_x(4, 1, 0), DispatchMeshXAction::Direct([4, 1, 1], true));
        assert_eq!(classify_dispatch_mesh_x(0, 1, 0), DispatchMeshXAction::Indirect);
        assert_eq!(classify_dispatch_mesh_x(4, 0, 0x1000), DispatchMeshXAction::Indirect);
    }

    #[test]
    fn copy_compatible_checks_d3d12_rules() {
        use crate::resource::copy_compatible;

        // Same typeless family.
        assert!(copy_compatible(97, 98)); // BC7_TYPELESS <-> BC7_UNORM
        assert!(copy_compatible(94, 95)); // BC6H_TYPELESS <-> BC6H_UF16
        assert!(copy_compatible(87, 90)); // B8G8R8A8_UNORM <-> B8G8R8A8_TYPELESS

        // Valid D3D12 cross-family aliases.
        assert!(copy_compatible(97, 1)); // BC7_TYPELESS <-> R32G32B32A32_TYPELESS
        assert!(copy_compatible(94, 2)); // BC6H_TYPELESS <-> R32G32B32A32_FLOAT
        assert!(copy_compatible(70, 9)); // BC1_TYPELESS <-> R16G16B16A16_TYPELESS
        assert!(copy_compatible(79, 15)); // BC4_TYPELESS <-> R32G32_TYPELESS
        assert!(copy_compatible(67, 42)); // R9G9B9E5_SHAREDEXP <-> R32_UINT

        // Invalid D3D12 cross-family combinations (e.g. Issue #2914).
        assert!(!copy_compatible(97, 94)); // BC7_TYPELESS <-> BC6H_TYPELESS
        assert!(!copy_compatible(97, 76)); // BC7_TYPELESS <-> BC3_TYPELESS
        assert!(!copy_compatible(70, 79)); // BC1_TYPELESS <-> BC4_TYPELESS
        assert!(!copy_compatible(87, 28)); // B8G8R8A8_UNORM <-> R8G8B8A8_UNORM
        assert!(!copy_compatible(67, 40)); // R9G9B9E5_SHAREDEXP <-> D32_FLOAT
    }

    #[test]
    fn copy_bounce_layout_handles_block_alignment() {
        use crate::resource::copy_bounce_layout;

        // 256x256 BC7 -> BC6H: 64x64 blocks, 1024 bytes/row -> 1024 pitch, 65536 bytes.
        assert_eq!(
            copy_bounce_layout(97, 94, 256, 256, 1),
            Some((256, 256, 1, 1024, 65_536))
        );
        // 2x2 mip aligns up to 4x4 (1 block): 16 bytes -> 256 pitch, 256 bytes.
        assert_eq!(
            copy_bounce_layout(97, 94, 2, 2, 1),
            Some((4, 4, 1, 256, 256))
        );
        // 1x1 mip aligns up to 4x4 (1 block).
        assert_eq!(
            copy_bounce_layout(97, 94, 1, 1, 1),
            Some((4, 4, 1, 256, 256))
        );
        // Partial sub-box 12x8: 3x2 blocks, 48 bytes/row -> 256 pitch, 512 bytes.
        assert_eq!(
            copy_bounce_layout(97, 94, 12, 8, 1),
            Some((12, 8, 1, 256, 512))
        );
        // Mismatched block size (BC1 8B vs BC7 16B) and zero dimensions are rejected.
        assert_eq!(copy_bounce_layout(70, 97, 16, 16, 1), None);
        assert_eq!(copy_bounce_layout(97, 94, 0, 16, 1), None);
    }

    #[cfg(windows)]
    #[test]
    fn cross_format_bc7_to_bc6h_copy_preserves_every_bit() {
        let _turn = crate::indirect::tests::warp_turn();
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
        use windows::core::Interface;

        let Some(host) = crate::host::host() else {
            eprintln!("skipping D3D12 cross-format copy test: no D3D12 device");
            return;
        };
        let device = &host.device;

        let make_tex = |fmt: u32, initial_state: D3D12_RESOURCE_STATES| -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 16,
                Height: 16,
                DepthOrArraySize: 1,
                MipLevels: 5,
                Format: DXGI_FORMAT(fmt as i32),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_NONE,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: valid device, heap properties, and texture desc.
            unsafe {
                device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, initial_state, None, &mut res)
                    .unwrap();
            }
            res.unwrap()
        };

        let make_buf = |heap_type: D3D12_HEAP_TYPE, bytes: u64, state: D3D12_RESOURCE_STATES| -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: heap_type,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: valid device, heap properties, and buffer desc.
            unsafe {
                device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res)
                    .unwrap();
            }
            res.unwrap()
        };

        let src_tex = make_tex(97, D3D12_RESOURCE_STATE_COPY_DEST); // BC7_TYPELESS
        let dst_tex = make_tex(94, D3D12_RESOURCE_STATE_COPY_DEST); // BC6H_TYPELESS

        const MIPS: usize = 5; // 16x16, 8x8, 4x4, 2x2, 1x1
        let mut footprints = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); MIPS];
        let mut total_bytes = 0u64;
        // SAFETY: live texture desc and output arrays sized for MIPS.
        unsafe {
            device.GetCopyableFootprints(
                &src_tex.GetDesc(),
                0,
                MIPS as u32,
                0,
                Some(footprints.as_mut_ptr()),
                None,
                None,
                Some(&mut total_bytes),
            );
        }
        let upload = make_buf(D3D12_HEAP_TYPE_UPLOAD, total_bytes, D3D12_RESOURCE_STATE_GENERIC_READ);
        let readback = make_buf(D3D12_HEAP_TYPE_READBACK, total_bytes, D3D12_RESOURCE_STATE_COPY_DEST);

        let pattern_word = |sub: usize, row: usize, col: usize| -> u32 {
            0xA500_0000u32 ^ ((sub as u32) << 16) ^ ((row as u32) << 8) ^ (col as u32)
        };
        // SAFETY: mapped upload buffer sized for `footprints`.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut ptr)).unwrap();
            for (sub, fp) in footprints.iter().enumerate() {
                let blocks_y = (fp.Footprint.Height as usize).div_ceil(4);
                let words_per_row = (fp.Footprint.Width as usize).div_ceil(4) * 4;
                for y in 0..blocks_y {
                    let row_ptr = ptr
                        .cast::<u8>()
                        .add(fp.Offset as usize + y * fp.Footprint.RowPitch as usize)
                        .cast::<u32>();
                    for x in 0..words_per_row {
                        row_ptr.add(x).write_unaligned(pattern_word(sub, y, x));
                    }
                }
            }
            upload.Unmap(0, None);
        }

        let sub_loc = |tex: &ID3D12Resource, sub: u32| CopyLocation {
            resource: tex.as_raw().cast_const().cast(),
            kind: 0,
            footprint: crate::resource::PlacedFootprint::subresource_index(sub),
        };
        let buf_loc = |buf: &ID3D12Resource, fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed pointer; `buf` outlives the command list execution below.
            pResource: unsafe { std::mem::transmute_copy(buf) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };

        let mut dst_footprints = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); MIPS];
        // SAFETY: live texture desc and output array sized for MIPS.
        unsafe {
            device.GetCopyableFootprints(
                &dst_tex.GetDesc(),
                0,
                MIPS as u32,
                0,
                Some(dst_footprints.as_mut_ptr()),
                None,
                None,
                None,
            );
        }

        let list = host.new_list().unwrap();
        // SAFETY: open command list and live resources.
        unsafe {
            for (sub, fp) in footprints.iter().enumerate() {
                let dst_sub = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&src_tex),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub as u32 },
                };
                list.list.CopyTextureRegion(&dst_sub, 0, 0, 0, &buf_loc(&upload, *fp), None);
            }
            crate::barstat::rb(
                &list.list,
                &[crate::host::transition(
                    &src_tex,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )],
            );
        }

        for sub in 0..MIPS as u32 {
            record_texture_copy(
                &list,
                &dst_tex,
                sub_loc(&dst_tex, sub),
                0,
                0,
                0,
                Some(&src_tex),
                sub_loc(&src_tex, sub),
                None,
            );
        }
        let partial_box = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: 8,
            bottom: 8,
            back: 1,
        };
        record_texture_copy(
            &list,
            &dst_tex,
            sub_loc(&dst_tex, 0),
            8,
            8,
            0,
            Some(&src_tex),
            sub_loc(&src_tex, 0),
            Some(&raw const partial_box),
        );

        // SAFETY: open command list and live textures/readback buffer.
        unsafe {
            crate::barstat::rb(
                &list.list,
                &[crate::host::transition(
                    &dst_tex,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )],
            );
            for (sub, fp) in dst_footprints.iter().enumerate() {
                let src_sub = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&dst_tex),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub as u32 },
                };
                list.list.CopyTextureRegion(&buf_loc(&readback, *fp), 0, 0, 0, &src_sub, None);
            }
        }

        list.close();
        host.execute(&[&list]);
        // SAFETY: query device status after execution.
        unsafe { device.GetDeviceRemovedReason().unwrap() };

        // SAFETY: GPU completed `host.execute`; readback buffer stays mapped cleanly inside `total_bytes`.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            readback
                .Map(0, Some(&D3D12_RANGE { Begin: 0, End: total_bytes as usize }), Some(&mut ptr))
                .unwrap();
            let fp0 = footprints[0];
            for y in 0..4usize {
                let row_ptr = ptr
                    .cast::<u8>()
                    .add(fp0.Offset as usize + y * fp0.Footprint.RowPitch as usize)
                    .cast::<u32>();
                for x in 0..16usize {
                    let expected = if y >= 2 && x >= 8 {
                        pattern_word(0, y - 2, x - 8)
                    } else {
                        pattern_word(0, y, x)
                    };
                    assert_eq!(row_ptr.add(x).read_unaligned(), expected, "mip 0 mismatch at block row {y}, word {x}");
                }
            }
            for (sub, fp) in footprints.iter().enumerate().skip(1) {
                let blocks_y = (fp.Footprint.Height as usize).div_ceil(4);
                let words_per_row = (fp.Footprint.Width as usize).div_ceil(4) * 4;
                for y in 0..blocks_y {
                    let row_ptr = ptr
                        .cast::<u8>()
                        .add(fp.Offset as usize + y * fp.Footprint.RowPitch as usize)
                        .cast::<u32>();
                    for x in 0..words_per_row {
                        assert_eq!(
                            row_ptr.add(x).read_unaligned(),
                            pattern_word(sub, y, x),
                            "mip {sub} mismatch at block row {y}, word {x}"
                        );
                    }
                }
            }
            readback.Unmap(0, None);
        }
    }

    /// `ClearDepthStencilView` calls whose flags mask to zero after stripping
    /// console-only bits must be ignored instead of passing `ClearFlags = 0`
    /// to D3D12 or transitioning the depth target.
    #[cfg(windows)]
    #[test]
    fn clear_dsv_skips_empty_masked_flags() {
        let _turn = crate::indirect::tests::warp_turn();
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_TYPELESS,
            DXGI_SAMPLE_DESC,
        };
        use windows::core::{GUID, Interface};

        let Some(host) = crate::host::host() else {
            return;
        };
        let _ = host.log_messages();

        let null = std::ptr::null();
        let iid = |g: GUID| guid(g.data1, g.data2, g.data3, g.data4);
        let mut allocator = null;
        let mut list = null;
        let mut heap = null;
        let mut texture = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        assert_eq!(
            create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list),
            S_OK
        );
        let heap_desc = [3u32, 1, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            crate::descriptor::create_heap(
                null,
                heap_desc.as_ptr().cast(),
                &iid(ID3D12DescriptorHeap::IID),
                &mut heap,
            ),
            S_OK
        );
        // 4x1 Texture2D, DXGI_FORMAT_D32_FLOAT (40), ALLOW_DEPTH_STENCIL (2),
        // initial state DEPTH_WRITE (0x10).
        let tex_desc: [u32; 14] = [3, 0, 0, 0, 4, 0, 1, 1 | (1 << 16), 40, 1, 0, 0, 2, 0];
        let props = [1u32, 0, 0, 0, 0];
        assert_eq!(
            crate::resource::create_committed(
                null,
                props.as_ptr().cast(),
                0,
                tex_desc.as_ptr().cast(),
                0x10,
                null.cast(),
                &iid(ID3D12Resource::IID),
                &mut texture,
            ),
            S_OK
        );

        let handle = crate::descriptor::heap(heap).start;
        crate::descriptor::create_dsv(null, texture, null.cast(), handle);

        let clear =
            slot::<extern "system" fn(This, u64, u32, f32, u8, u32, *const Rect)>(list, 0x198);
        clear(list, handle, 0, 0.75, 0, 0, null.cast());
        clear(list, handle, 0x4, 0.9, 0, 0, null.cast());

        let native = host_list(list).unwrap();
        assert_eq!(host.log_messages(), None);
        assert!(
            crate::resource::made_copy(texture).is_none(),
            "empty masked flags should return early before realizing host texture or recording a clear"
        );

        // Depth flag combined with a console bit clears to 0.25; subsequent
        // empty masked clears leave the depth value untouched.
        clear(list, handle, 1 | 0x4, 0.25, 0, 0, null.cast());
        assert!(
            crate::resource::made_copy(texture).is_some(),
            "a non-empty masked depth clear should realize the host texture and record the clear"
        );
        clear(list, handle, 0, 0.75, 0, 0, null.cast());
        clear(list, handle, 0x4, 0.9, 0, 0, null.cast());

        let host_tex = crate::resource::host_resource(texture).unwrap();
        ensure_state(native, texture, COPY_SOURCE);
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 256,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: valid readback buffer creation.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
        }
        let readback = readback.unwrap();
        // SAFETY: open command list and live host resources.
        let closed = unsafe {
            let footprint_format = if host_tex.GetDesc().Format == DXGI_FORMAT_R32_TYPELESS {
                DXGI_FORMAT_R32_FLOAT
            } else {
                DXGI_FORMAT_D32_FLOAT
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(host_tex),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&readback),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: footprint_format,
                            Width: 4,
                            Height: 1,
                            Depth: 1,
                            RowPitch: 256,
                        },
                    },
                },
            };
            native.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            native.list.Close()
        };
        let debug_error = host.log_messages();
        assert!(
            closed.is_ok(),
            "Close failed: {closed:?}; debug: {debug_error:?}"
        );
        assert_eq!(debug_error, None);

        host.execute(&[native]);
        assert_eq!(host.log_messages(), None);

        let mut mapped = std::ptr::null_mut();
        // SAFETY: submission finished; readback buffer holds at least 4 floats.
        let values = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE { Begin: 0, End: 16 }),
                    Some(&mut mapped),
                )
                .unwrap();
            let v = mapped.cast::<[f32; 4]>().read();
            readback.Unmap(0, Some(&D3D12_RANGE::default()));
            v
        };
        assert_eq!(values, [0.25; 4]);

        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        for object in [list, allocator, heap, texture] {
            assert_eq!(release(object), 0);
        }
    }

    #[test]
    fn clear_state_has_the_same_slot_in_both_layouts() {
        assert_eq!(newer_slot(11), 11);
        for table in [&LIST_FUNCTIONS, &NEWER_LIST_FUNCTIONS] {
            assert_eq!(table.0[0x58 / 8], clear_state as *const ());
        }
        #[cfg(windows)]
        for table in [&THIN_FUNCTIONS, &NEWER_THIN_FUNCTIONS] {
            assert_eq!(table.0[0x58 / 8], thin::clear_state as *const ());
        }
    }
}

#[cfg(test)]
mod fit_tests {
    use super::{Fit, fit_copy};

    /// The copy that stopped the first runs: a box 784 wide from a host
    /// level of 736x538 is cut to the level, not recorded past it.
    #[test]
    fn a_box_past_the_source_is_cut_to_it() {
        let src = ([736, 538, 1], 1);
        let dst = ([1024, 1024, 1], 1);
        assert_eq!(fit_copy(src, dst, [0, 0, 0], Some([0, 0, 0, 784, 34, 1])), Fit::Cut([0, 0, 0, 736, 34, 1]));
        // Wholly past it: nothing.
        assert_eq!(fit_copy(src, dst, [0, 0, 0], Some([740, 0, 0, 784, 34, 1])), Fit::Nothing);
        // Inside: as asked.
        assert_eq!(fit_copy(src, dst, [0, 0, 0], Some([0, 0, 0, 736, 34, 1])), Fit::AsAsked);
    }

    /// No box: all of the source, cut to the destination's room from the
    /// corner; whole blocks count a texel each on the other side.
    #[test]
    fn the_destination_room_and_blocks_count() {
        let dst = ([256, 256, 1], 1);
        assert_eq!(fit_copy(([256, 256, 1], 1), dst, [0, 0, 0], None), Fit::AsAsked);
        assert_eq!(fit_copy(([256, 256, 1], 1), dst, [128, 0, 0], None), Fit::Cut([0, 0, 0, 128, 256, 1]));
        assert_eq!(fit_copy(([256, 256, 1], 1), dst, [256, 0, 0], None), Fit::Nothing);
        // A block-compressed 1024x1024 into a plain 256x256 of one block's
        // size a texel: all of it fits.
        assert_eq!(fit_copy(([1024, 1024, 1], 4), dst, [0, 0, 0], None), Fit::AsAsked);
        assert_eq!(fit_copy(([1024, 1024, 1], 4), ([128, 256, 1], 1), [0, 0, 0], None), Fit::Cut([0, 0, 0, 512, 1024, 1]));
    }
}

#[cfg(all(test, windows))]
mod bar_scratch_tests {
    use super::bar_scratch::{self, BarScratch};
    use windows::Win32::Graphics::Direct3D12::*;

    fn buffer_barrier() -> D3D12_BUFFER_BARRIER {
        D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_ALL,
            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            pResource: std::mem::ManuallyDrop::new(None),
            Offset: 0,
            Size: u64::MAX,
        }
    }

    /// The vectors are emptied, their capacity is kept, and a barrier's resource
    /// is dropped once: no leak, no second drop.
    #[test]
    fn the_scratch_is_emptied_and_keeps_its_capacity() {
        let mut s = BarScratch::default();
        s.buffers.push(buffer_barrier());
        s.globals.push(D3D12_GLOBAL_BARRIER::default());
        let cap = s.buffers.capacity();
        s.clear();
        assert!(s.buffers.is_empty() && s.globals.is_empty() && s.kept.is_empty());
        assert_eq!(s.buffers.capacity(), cap);
        s.buffers.push(buffer_barrier());
        s.clear();
        assert!(s.buffers.is_empty());
    }

    /// A panic in the caller leaves the scratch empty and reusable: the guard
    /// drops what the vectors hold on the way out.
    #[test]
    fn a_panic_empties_the_scratch_too() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut g = bar_scratch::take();
            g.buffers.push(buffer_barrier());
            g.globals.push(D3D12_GLOBAL_BARRIER::default());
            panic!("a barrier that failed");
        }));
        let mut g = bar_scratch::take();
        assert!(g.buffers.is_empty() && g.globals.is_empty() && g.uavs.is_empty());
        g.buffers.push(buffer_barrier());
        g.clear();
    }

    #[test]
    fn inline_subresource_state_drops_out_of_range_mip_and_reconverges() {
        let mut st = super::ResourceState::new(0xC0);
        // Out-of-bounds mip (6 >= 4) on a shrunken host copy emits nothing and stays Uniform.
        assert!(st.transition(6, 0x400, 4).is_empty());
        assert!(st.is_uniform());

        // Mip 1 diverges into stack-backed Inline variant (`len == 4`).
        assert_eq!(st.transition(1, 0x400, 4), vec![(1, 0xC0, 0x400)]);
        assert!(matches!(st, super::ResourceState::Inline { len: 4, .. }));
        assert_eq!(st.state_of(0), 0xC0);
        assert_eq!(st.state_of(1), 0x400);

        // Whole-resource transition (`clear_rtv` / `ensure_state`) transitions all 4 mips and collapses to Uniform.
        let back = st.transition(super::ALL_SUBRESOURCES, 0x4, 4);
        assert_eq!(back, vec![(0, 0xC0, 0x4), (1, 0x400, 0x4), (2, 0xC0, 0x4), (3, 0xC0, 0x4)]);
        assert!(st.is_uniform());
        assert_eq!(st.state_of(1), 0x4);
    }
}

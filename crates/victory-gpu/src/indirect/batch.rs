//! Clamps of many executions in one pass: the arguments of every indirect
//! execution between two points where they may change are bounded together,
//! at the first of them.
//!
//! The executions that come after it are not known yet when the pass is
//! recorded, so it reads what to clamp from a table of jobs in upload
//! memory, which the CPU goes on filling while the list is recorded: the
//! pass is as wide as the table and its threads past the count do nothing.
//! An execution that asks for a record already in the table (the title's
//! tile classes) reads the same clamped one.
//!
//! What the records charge the list's budget is as for records clamped
//! alone, times the executions that read them.

use windows::Win32::Graphics::Direct3D12::*;

use super::{Clamp, pre_clamp_barriers};
use crate::host::transition;

/// The jobs of one pass.
pub(crate) const JOBS: u32 = 256;
/// The bytes of its table in upload memory: the count, then the jobs.
pub(crate) const TABLE: u64 = 16 + 16 * JOBS as u64;
/// The bytes of a clamped record's place in the scratch buffer.
pub(crate) const SLOT: u32 = 32;
/// The source buffers a pass can read.
pub(crate) const SOURCES: usize = 4;
/// The most executions charged by one job: the most a record costs (2^26)
/// as often still fits 32 bits.
pub(crate) const TIMES: u32 = 31;

/// Jobs stored inline in [`Table`] before spilling to an open-addressing
/// overflow table. Most batches hold only a handful of unique jobs, avoiding
/// per-batch heap allocation and SipHash overhead.
const INLINE_CAP: usize = 16;
/// Open-addressing hash table size for batches exceeding [`INLINE_CAP`] jobs
/// (power of two >= 2 * [`JOBS`], keeping load factor <= 0.5).
const HASH_SLOTS: usize = 512;
const HASH_MASK: usize = HASH_SLOTS - 1;
/// Sentinel key for saturated inline jobs (valid packed keys use only bits 0..40).
const SATURATED_KEY: u64 = u64::MAX;

pub(crate) const SOURCE: &str = r#"
#define RS "SRV(t0), SRV(t1), SRV(t2), SRV(t3), SRV(t4), UAV(u0), UAV(u1)"
ByteAddressBuffer src0 : register(t0);
ByteAddressBuffer src1 : register(t1);
ByteAddressBuffer src2 : register(t2);
ByteAddressBuffer src3 : register(t3);
// The count, 12 bytes of nothing, then per job: source (bits 0-1), kind
// (4-7), words (8-11) and the executions that read it (16-31); the
// record's offset in the source; its place in the scratch buffer; nothing.
ByteAddressBuffer jobs : register(t4);
RWByteAddressBuffer dst_args : register(u0);
RWByteAddressBuffer budget : register(u1);
static const uint BUDGET = 1u << 27;
static const uint GROUPS = 1u << 20;
groupshared uint costs[64];
groupshared uint fits[64];
groupshared uint largest_asked;
groupshared uint all_asked;
uint load(uint source, uint at) {
    if (source == 0) {
        return src0.Load(at);
    } else if (source == 1) {
        return src1.Load(at);
    } else if (source == 2) {
        return src2.Load(at);
    } else {
        return src3.Load(at);
    }
}
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    uint count = jobs.Load(0);
    // Keep every threadgroup on the uniform path through both group barriers:
    // returning early on `id.x - gi >= count` fails built-in FXC (`cs_5_1`)
    // with error X4026 on PCs that lack `dxcompiler.dll`.
    uint first = id.x - gi;
    bool active = id.x < count;
    uint4 job = uint4(0, 0, 0, 0);
    uint record[5] = {0, 0, 0, 0, 0};
    uint cost = 0;
    uint asked = 0;
    uint kind = 0;
    uint words = 0;
    if (gi == 0) {
        largest_asked = 0;
        all_asked = 0;
    }
    // As the clamp of one execution (`super::SOURCE`) bounds them.
    if (active) {
        job = jobs.Load4(16 + id.x * 16);
        kind = (job.x >> 4) & 15;
        words = min((job.x >> 8) & 15, 5);
        for (uint w = 0; w < words; w++) {
            record[w] = load(job.x & 3, job.y + w * 4);
        }
        if (kind <= 1) {
            if (record[0] >= 1u << 23) {
                record[0] = 0;
                record[1] = 0;
            }
            record[1] = min(record[1], (1u << 26) / max(record[0], 1u));
            cost = record[0] * record[1];
        } else if (kind == 2) {
            uint3 g = uint3(record[0], record[1], record[2]);
            g = min(g, uint3(g.x <= WIDEST ? WIDEST : 65535u, 65535u, 65535u));
            // HLSL `&&` does not short-circuit in FXC `cs_5_1`, so guard both divisors.
            if ((g.y != 0 && g.x > GROUPS / max(g.y, 1u)) || (g.z != 0 && g.x * g.y > GROUPS / max(g.z, 1u))) {
                g = uint3(0, 0, 0);
            }
            cost = g.x * g.y * g.z * 64u;
            record[0] = g.x;
            record[1] = g.y;
            record[2] = g.z;
        } else {
            // The console supplies only X for mesh dispatches.
            if (record[0] > 65535u) {
                record[0] = 0;
                record[1] = 0;
                record[2] = 0;
            } else {
                record[1] = 1;
                record[2] = 1;
            }
            asked = record[0];
            cost = record[0] * 128u;
        }
        cost *= job.x >> 16;
    }
    costs[gi] = cost;
    GroupMemoryBarrierWithGroupSync();
    if (active && kind > 2 && asked > 0) {
        uint was;
        InterlockedMax(largest_asked, asked, was);
        InterlockedAdd(all_asked, min(asked, 1u << 24), was);
    }
    uint n = first < count ? min(64u, count - first) : 0u;
    if (gi == 0) {
        bool any_cost = false;
        for (uint c_idx = 0; c_idx < n; c_idx++) {
            if (costs[c_idx] > 0) {
                any_cost = true;
                break;
            }
        }
        if (!any_cost) {
            for (uint k = 0; k < n; k++) {
                fits[k] = 1;
            }
        } else {
            uint before;
            budget.InterlockedOr(0, 0, before);
            [allow_uav_condition]
            while (before < BUDGET) {
                uint next = before;
                for (uint j = 0; j < n; j++) {
                    uint c = costs[j];
                    if (c > 0 && next < BUDGET) {
                        next = (BUDGET - next < c) ? (REST ? BUDGET : next) : (next + c);
                    }
                }
                if (next == before) break;
                uint prev;
                budget.InterlockedCompareExchange(0, before, next, prev);
                if (prev == before) break;
                before = prev;
            }
            uint at = before;
            uint refused = 0;
            uint biggest = 0;
            for (uint k = 0; k < n; k++) {
                uint c = costs[k];
                uint fit = 1;
                if (c > 0) {
                    fit = (at < BUDGET && BUDGET - at >= c) ? 1u : 0u;
                    at = (at >= BUDGET || BUDGET - at < c) ? (REST ? BUDGET : at) : (at + c);
                    refused += 1 - fit;
                    biggest = max(biggest, c);
                }
                fits[k] = fit;
            }
            // Diagnostics: the records that run empty for want of budget, and
            // the largest cost there was (small ones are not told).
            uint told;
            if (refused > 0) {
                budget.InterlockedAdd(12, refused, told);
            }
            if (biggest >= (1u << 22)) {
                budget.InterlockedMax(16, biggest, told);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0 && all_asked > 0) {
        uint was;
        budget.InterlockedMax(4, largest_asked, was);
        budget.InterlockedAdd(8, all_asked, was);
    }
    if (!active) {
        return;
    }
    if (fits[gi] == 0) {
        record[0] = 0;
        record[1] = 0;
        if (kind > 1) {
            record[2] = 0;
        }
    }
    for (uint s = 0; s < words; s++) {
        dst_args.Store(job.z + s * 4, record[s]);
    }
}
"#;

/// The words of a record of `kind` (PC argument numbering).
#[inline]
pub(crate) fn words(kind: u32) -> Option<u32> {
    super::min_stride(kind).map(|bytes| bytes / 4)
}

/// A job's first word.
#[inline]
pub(crate) fn job(source: u32, kind: u32, times: u32) -> u32 {
    source | (kind << 4) | (words(kind).unwrap_or(0) << 8) | (times << 16)
}

/// Packs `(source, offset, kind)` into a 40-bit key (`source < 4`, `kind <= 10`).
#[inline]
const fn pack_key(source: u32, offset: u32, kind: u32) -> u64 {
    ((offset as u64) << 8) | ((kind as u64) << 4) | (source as u64)
}

/// Maps a packed job key to an initial slot in `[0, HASH_SLOTS)`.
#[inline]
const fn hash_slot(key: u64) -> usize {
    ((key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 55) as usize) & HASH_MASK
}

/// Heap-allocated lookup storage used only when a batch exceeds [`INLINE_CAP`] jobs.
struct Overflow {
    keys: [u64; JOBS as usize],
    times: [u8; JOBS as usize],
    /// Open-addressing index: `0` = empty, `idx + 1` = job index `idx`.
    slots: [u16; HASH_SLOTS],
}

/// The jobs of a pass as the CPU fills them ([`SOURCE`]), and where it
/// keeps which record is where.
pub(crate) struct Table {
    /// The table in upload memory ([`TABLE`] bytes).
    at: usize,
    /// The place of the first clamped record in the scratch buffer.
    base: u32,
    /// The host copies it can read, by number ([`crate::shadow::Shadow::id`];
    /// 0: none).
    sources: [u64; SOURCES],
    /// Number of jobs currently recorded in the table (`0..=JOBS`).
    len: u16,
    /// Inline packed keys for the first [`INLINE_CAP`] jobs.
    inline_keys: [u64; INLINE_CAP],
    /// Inline execution counts (`1..=TIMES`) for the first [`INLINE_CAP`] jobs.
    inline_times: [u8; INLINE_CAP],
    /// Open-addressing overflow table allocated only past [`INLINE_CAP`] jobs.
    overflow: Option<Box<Overflow>>,
}

impl Default for Table {
    fn default() -> Self {
        Self {
            at: 0,
            base: 0,
            sources: [0; SOURCES],
            len: 0,
            inline_keys: [SATURATED_KEY; INLINE_CAP],
            inline_times: [0; INLINE_CAP],
            overflow: None,
        }
    }
}

impl Table {
    /// A table at `at`, with no job yet.
    ///
    /// # Safety
    /// `at` is [`TABLE`] bytes of mapped upload memory, 4-byte aligned, that
    /// live until the list that reads them is recorded and is not run
    /// before.
    pub(crate) unsafe fn new(at: *mut u8, base: u32, sources: [u64; SOURCES]) -> Table {
        // SAFETY: the caller's.
        unsafe { at.cast::<u32>().write_volatile(0) };
        Table { at: at as usize, base, sources, ..Table::default() }
    }

    /// Writes a newly allocated job entry and publishes the updated job count.
    ///
    /// # Safety
    /// `table` points to [`TABLE`] bytes of 4-byte aligned upload memory and `i < JOBS`.
    #[inline]
    unsafe fn write_new_job(table: *mut u32, i: u32, word0: u32, offset: u32, dst_at: u32) {
        // SAFETY: `i < JOBS`, so `4 + 4 * i .. 4 + 4 * i + 4` is within `TABLE`
        // and `[u32; 4]` has 4-byte alignment matching `u32`.
        unsafe {
            table
                .add(4 + 4 * i as usize)
                .cast::<[u32; 4]>()
                .write_volatile([word0, offset, dst_at, 0]);
            table.write_volatile(i + 1);
        }
    }

    /// Promotes inline storage to the open-addressing overflow table once [`INLINE_CAP`] is full.
    #[cold]
    fn spill_to_overflow(&mut self) -> &mut Overflow {
        let mut ov = Box::new(Overflow {
            keys: [SATURATED_KEY; JOBS as usize],
            times: [0; JOBS as usize],
            slots: [0; HASH_SLOTS],
        });
        ov.keys[..INLINE_CAP].copy_from_slice(&self.inline_keys);
        ov.times[..INLINE_CAP].copy_from_slice(&self.inline_times);
        for idx in 0..INLINE_CAP {
            let k = self.inline_keys[idx];
            if k != SATURATED_KEY {
                let mut s = hash_slot(k);
                while ov.slots[s] != 0 {
                    s = (s + 1) & HASH_MASK;
                }
                ov.slots[s] = (idx + 1) as u16;
            }
        }
        self.overflow.insert(ov)
    }

    /// The place in the scratch buffer of the record of `kind` at `offset`
    /// of the host copy `id`, once the pass has run: a job of it is added if
    /// there is none. `None` if the pass cannot read that copy or has no
    /// room for another job.
    pub(crate) fn place(&mut self, id: u64, offset: u64, kind: u32) -> Option<u64> {
        let source = self.sources.iter().position(|&s| s == id)? as u32;
        let offset = u32::try_from(offset).ok().filter(|o| o.is_multiple_of(4))?;
        let w = words(kind)?;
        offset.checked_add(w * 4)?;
        let key = pack_key(source, offset, kind);
        let table = self.at as *mut u32;
        let base = self.base;
        let place = |i: u32| u64::from(base + i * SLOT);

        if self.overflow.is_none() {
            let len = usize::from(self.len);
            for idx in 0..len {
                if self.inline_keys[idx] == key {
                    let next = u32::from(self.inline_times[idx]) + 1;
                    self.inline_times[idx] = next as u8;
                    if next == TIMES {
                        self.inline_keys[idx] = SATURATED_KEY;
                    }
                    // SAFETY: the job's own word of the table ([`Table::new`]).
                    unsafe { table.add(4 + 4 * idx).write_volatile(job(source, kind, next)) };
                    return Some(place(idx as u32));
                }
            }
            if len < INLINE_CAP {
                let i = len as u32;
                self.inline_keys[len] = key;
                self.inline_times[len] = 1;
                self.len = (len + 1) as u16;
                // SAFETY: inside the table: fewer than [`JOBS`] jobs before it.
                unsafe { Self::write_new_job(table, i, job(source, kind, 1), offset, self.base + i * SLOT) };
                return Some(place(i));
            }
            self.spill_to_overflow();
        }

        let ov = self.overflow.as_mut()?;
        let mut s = hash_slot(key);
        loop {
            let entry = ov.slots[s];
            if entry == 0 {
                let i = u32::from(self.len);
                if i == JOBS {
                    return None;
                }
                self.len = (i + 1) as u16;
                ov.keys[i as usize] = key;
                ov.times[i as usize] = 1;
                ov.slots[s] = (i + 1) as u16;
                // SAFETY: inside the table: fewer than [`JOBS`] jobs before it.
                unsafe { Self::write_new_job(table, i, job(source, kind, 1), offset, self.base + i * SLOT) };
                return Some(place(i));
            }
            let idx = usize::from(entry - 1);
            if ov.keys[idx] == key {
                let cur = u32::from(ov.times[idx]);
                if cur < TIMES {
                    let next = cur + 1;
                    ov.times[idx] = next as u8;
                    // SAFETY: the job's own word of the table ([`Table::new`]).
                    unsafe { table.add(4 + 4 * idx).write_volatile(job(source, kind, next)) };
                    return Some(place(idx as u32));
                }
                let i = u32::from(self.len);
                if i == JOBS {
                    return None;
                }
                self.len = (i + 1) as u16;
                ov.keys[i as usize] = key;
                ov.times[i as usize] = 1;
                ov.slots[s] = (i + 1) as u16;
                // SAFETY: inside the table: fewer than [`JOBS`] jobs before it.
                unsafe { Self::write_new_job(table, i, job(source, kind, 1), offset, self.base + i * SLOT) };
                return Some(place(i));
            }
            s = (s + 1) & HASH_MASK;
        }
    }
}

/// Title ranges shaders were declared to write since a pass was recorded
/// (`VICTORY_INDIRECT_BATCH=3`): a record in none of them is as the pass
/// read it. Past [`WriteLog::MOST`] ranges every record counts as written.
pub(crate) struct WriteLog {
    /// Sorted, disjoint `[start, end)` ranges.
    ranges: Vec<(u64, u64)>,
    /// Minimum recorded start address (`u64::MAX` when empty) for O(1) rejection.
    min_addr: u64,
    /// Maximum recorded end address (`0` when empty) for O(1) rejection.
    max_end: u64,
    full: bool,
}

impl Default for WriteLog {
    fn default() -> Self {
        Self {
            ranges: Vec::new(),
            min_addr: u64::MAX,
            max_end: 0,
            full: false,
        }
    }
}

impl WriteLog {
    const MOST: usize = 4096;

    /// Shaders may write `len` bytes from `address` on.
    pub(crate) fn note(&mut self, address: u64, len: u64) {
        let end = address.saturating_add(len);
        if self.full || end == address {
            return;
        }
        if self.ranges.is_empty() {
            self.ranges.push((address, end));
            self.min_addr = address;
            self.max_end = end;
            return;
        }
        // Fast path: repeated or monotonically advancing views at the tail.
        if let Some(last) = self.ranges.last_mut() {
            if address >= last.0 && address <= last.1 {
                if end > last.1 {
                    last.1 = end;
                    self.max_end = end;
                }
                return;
            }
            if address > last.1 {
                if self.ranges.len() == Self::MOST {
                    self.ranges.clear();
                    self.full = true;
                    return;
                }
                self.ranges.push((address, end));
                self.max_end = end;
                return;
            }
        }
        // General path: binary search and coalesce any overlapping/adjacent intervals.
        let idx = self.ranges.partition_point(|&(_, b)| b < address);
        if let Some(&(a, b)) = self.ranges.get(idx)
            && a <= address
            && end <= b
        {
            return;
        }
        let mut merge_end = idx;
        while merge_end < self.ranges.len() && self.ranges[merge_end].0 <= end {
            merge_end += 1;
        }
        if merge_end > idx {
            let new_a = address.min(self.ranges[idx].0);
            let new_b = end.max(self.ranges[merge_end - 1].1);
            self.ranges[idx] = (new_a, new_b);
            if merge_end > idx + 1 {
                self.ranges.drain(idx + 1..merge_end);
            }
        } else {
            if self.ranges.len() == Self::MOST {
                self.ranges.clear();
                self.full = true;
                return;
            }
            self.ranges.insert(idx, (address, end));
        }
        self.min_addr = self.min_addr.min(address);
        self.max_end = self.max_end.max(end);
    }

    /// Whether shaders may have written any of `len` bytes from `address` on.
    #[inline]
    pub(crate) fn touches(&self, address: u64, len: u64) -> bool {
        if self.full {
            return true;
        }
        let end = address.saturating_add(len);
        if self.ranges.is_empty() || end <= self.min_addr || address >= self.max_end {
            return false;
        }
        let idx = self.ranges.partition_point(|&(_, b)| b <= address);
        self.ranges.get(idx).is_some_and(|&(a, b)| address < b && a < end)
    }
}

/// Records the pass over the table at `jobs` (a host address) into `dst`,
/// which is in state `before` and left in `INDIRECT_ARGUMENT`: ordered after
/// earlier shader writes to `source_bufs` (the title's argument passes) and
/// `budget.0` (earlier clamps on this list) when `wait` is set, before what
/// reads the clamped records.
pub(super) fn record(
    c: &Clamp,
    l: &ID3D12GraphicsCommandList,
    (dst, before): (&ID3D12Resource, D3D12_RESOURCE_STATES),
    (budget_buf, budget_gpu): (&ID3D12Resource, u64),
    (source_bufs, sources): (&[&ID3D12Resource], [u64; SOURCES]),
    jobs: u64,
    wait: bool,
) {
    #[cfg(feature = "diagnostics")]
    let waits = crate::copystat::barrier_test() & 2 == 0;
    #[cfg(not(feature = "diagnostics"))]
    let waits = true;
    let mut uavs: [&ID3D12Resource; SOURCES + 1] = [budget_buf; SOURCES + 1];
    let n = source_bufs.len().min(SOURCES);
    uavs[..n].copy_from_slice(&source_bufs[..n]);
    uavs[n] = budget_buf;
    let (first, first_len) =
        pre_clamp_barriers::<{ SOURCES + 2 }>(&uavs[..=n], dst, before, wait && waits);
    let after = transition(
        dst,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
    );
    // SAFETY: an open list; our root signature and pipeline; live buffers:
    // the sources and the table are read in the common state (promoted).
    unsafe {
        if first_len > 0 {
            crate::barstat::rb(l, &first[..first_len]);
        }
        l.SetComputeRootSignature(&c.root);
        l.SetPipelineState(&c.pso);
        for (i, source) in sources.into_iter().enumerate() {
            l.SetComputeRootShaderResourceView(i as u32, source);
        }
        l.SetComputeRootShaderResourceView(SOURCES as u32, jobs);
        l.SetComputeRootUnorderedAccessView(SOURCES as u32 + 1, dst.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(SOURCES as u32 + 2, budget_gpu);
        l.Dispatch(JOBS.div_ceil(64), 1, 1);
        // `dst`'s transition makes the clamped records visible to
        // `ExecuteIndirect`; `budget_buf` is ordered by the next clamp's
        // scoped UAV barrier or `card_budget_out`'s copy transition.
        crate::barstat::rb(l, &[after]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_log() {
        let mut log = WriteLog::default();
        assert!(!log.touches(0x1000, 16));
        log.note(0x1000, 0x100);
        log.note(0x1000, 0x100);
        log.note(0x1080, 0x100);
        assert_eq!(log.ranges, [(0x1000, 0x1180)]);
        assert!(log.touches(0x1170, 16));
        assert!(log.touches(0xff8, 16));
        assert!(!log.touches(0x1180, 16));
        assert!(!log.touches(0xff0, 16));
        log.note(0x8000, 0);
        assert!(!log.touches(0x8000, 4));
        log.note(0x9000, 0x10);
        log.note(0x1010, 0x10);
        assert_eq!(log.ranges, [(0x1000, 0x1180), (0x9000, 0x9010)]);
    }

    #[test]
    fn write_log_coalesces_out_of_order_and_bridging_ranges() {
        let mut log = WriteLog::default();
        log.note(0x5000, 0x100);
        log.note(0x1000, 0x100);
        log.note(0x3000, 0x100);
        assert_eq!(log.ranges, [(0x1000, 0x1100), (0x3000, 0x3100), (0x5000, 0x5100)]);
        // Bridge all three disjoint ranges into one.
        log.note(0x1100, 0x3f00);
        assert_eq!(log.ranges, [(0x1000, 0x5100)]);
        assert!(log.touches(0x2500, 16));
        assert!(!log.touches(0x0ff0, 16));
        assert!(!log.touches(0x5100, 16));
        // Zero-length probe strictly inside vs at boundaries.
        assert!(log.touches(0x2000, 0));
        assert!(!log.touches(0x1000, 0));
        assert!(!log.touches(0x5100, 0));
    }

    #[test]
    fn write_log_full() {
        let mut log = WriteLog::default();
        for i in 0..WriteLog::MOST as u64 {
            log.note(i * 0x100, 0x10);
        }
        assert!(!log.touches(0x80, 16));
        log.note(u64::MAX - 0x100, 0x10);
        assert!(log.full);
        assert!(log.touches(0x80, 16));
    }

    #[test]
    fn table_stays_inline_up_to_cap_and_spills_cleanly() {
        let mut memory = vec![0xffff_ffffu32; TABLE as usize / 4];
        // SAFETY: `memory` holds `TABLE` bytes and outlives `t`.
        let mut t = unsafe { Table::new(memory.as_mut_ptr().cast(), 0, [11, 22, 0, 0]) };
        for i in 0..INLINE_CAP as u64 {
            assert_eq!(t.place(11, i * 16, 0), Some(i * u64::from(SLOT)));
        }
        assert!(t.overflow.is_none(), "must remain inline at INLINE_CAP");
        // Reusing an inline entry does not spill.
        assert_eq!(t.place(11, 3 * 16, 0), Some(3 * u64::from(SLOT)));
        assert!(t.overflow.is_none());
        // Saturating an inline entry before spilling still works after spilling.
        for _ in 1..TIMES {
            assert_eq!(t.place(11, 0, 0), Some(0));
        }
        assert!(t.overflow.is_none());
        // 17th unique job triggers spill to overflow.
        let spill_idx = INLINE_CAP as u64;
        assert_eq!(t.place(22, 0, 10), Some(spill_idx * u64::from(SLOT)));
        assert!(t.overflow.is_some());
        // Saturated inline job (11, 0, 0) allocates a fresh slot after spill.
        assert_eq!(t.place(11, 0, 0), Some((spill_idx + 1) * u64::from(SLOT)));
        // Subsequent call reuses the fresh slot.
        assert_eq!(t.place(11, 0, 0), Some((spill_idx + 1) * u64::from(SLOT)));
        // Existing non-saturated inline entry is still found in overflow.
        assert_eq!(t.place(11, 3 * 16, 0), Some(3 * u64::from(SLOT)));
        assert_eq!(memory[0], INLINE_CAP as u32 + 2);
        // Verify job word for slot 3 has times == 3.
        assert_eq!(memory[4 + 4 * 3], job(0, 0, 3));
        // Verify fresh slot for (11, 0, 0) has times == 2.
        assert_eq!(memory[4 + 4 * (INLINE_CAP + 1)], job(0, 0, 2));
    }

    #[test]
    fn table_overflow_saturation_replaces_slot_in_place() {
        let mut memory = vec![0u32; TABLE as usize / 4];
        // SAFETY: `memory` holds `TABLE` bytes and outlives `t`.
        let mut t = unsafe { Table::new(memory.as_mut_ptr().cast(), 256, [5, 0, 0, 0]) };
        // Fill past INLINE_CAP to enter overflow mode.
        for i in 0..=INLINE_CAP as u64 {
            assert_eq!(t.place(5, i * 16, 2), Some(256 + i * u64::from(SLOT)));
        }
        assert!(t.overflow.is_some());
        // Saturate an overflow entry multiple times in a row.
        let key_off = (INLINE_CAP as u64) * 16;
        let first_slot = 256 + (INLINE_CAP as u64) * u64::from(SLOT);
        for _ in 1..TIMES {
            assert_eq!(t.place(5, key_off, 2), Some(first_slot));
        }
        let second_slot = 256 + (INLINE_CAP as u64 + 1) * u64::from(SLOT);
        for _ in 0..TIMES {
            assert_eq!(t.place(5, key_off, 2), Some(second_slot));
        }
        let third_slot = 256 + (INLINE_CAP as u64 + 2) * u64::from(SLOT);
        assert_eq!(t.place(5, key_off, 2), Some(third_slot));
        assert_eq!(memory[0], INLINE_CAP as u32 + 3);
    }
}

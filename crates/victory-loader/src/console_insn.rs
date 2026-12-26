//! Instructions of the console's processor that the host's may lack, done in
//! software.
//!
//! The title was compiled for the console's processor (Zen 2) and uses some
//! of its instructions that other processors do not have: `clzero`, `rdpru`,
//! `monitorx` and `mwaitx`, SSE4a's `extrq` and `insertq`, and `rdpid` and
//! `clwb`, which older processors lack. On a host without one, the
//! instruction raises an illegal-instruction exception; [`emulate`], called
//! by the crate's vectored handler on the faulting thread, does its work on
//! the thread's context and steps over it. Everything else is left to the
//! caller (`ud2`, the title's own trap, among it).
//!
//! The handler runs very often: the title zeroes memory with a `clzero` loop
//! all through a frame, one exception per 64-byte line. So that loop is
//! recognised and done whole in one exception, and Windows is asked as little
//! as possible. Whether memory may be written is asked once per region and
//! remembered per thread ([`Regions`]): a `VirtualQuery` walks the pages of
//! the region it answers for and takes milliseconds in the title's large
//! heaps. Whether the page after the faulting instruction's may be read, once
//! per instruction address ([`Answers`]). Nothing on the path of every
//! exception allocates or blocks.
//!
//! The decoding, the bit-field arithmetic and the loop's arithmetic touch no
//! Windows interface; the rest is compiled for Windows only.

mod insertq_thunk;

use iced_x86::{Code, Decoder, DecoderError, DecoderOptions, OpKind, Register};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, FlushInstructionCache, M128A};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOCACHE, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOMBINE, PAGE_WRITECOPY, VirtualProtect, VirtualQuery,
};
#[cfg(windows)]
use windows_sys::Win32::System::Performance::QueryPerformanceCounter;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessorNumber};

/// The host's page size: the faulting instruction's page is readable, the
/// next one need not be.
const PAGE: u64 = 0x1000;
/// The line `clzero` zeroes.
const LINE: u64 = 64;
/// The bytes decoded at `Rip`: the zeroing loop's four instructions at their
/// longest (15 bytes each).
const WINDOW: usize = 64;
/// The most bytes one exception zeroes in a loop; the loop resumes with the
/// next exception.
const ZERO_BUDGET: u64 = 1 << 30;
/// The answers a remembered region gives before it is forgotten, so that a
/// region freed or protected meanwhile does not stay writable for long.
const REGION_USES: u32 = 4096;
/// The lengths a `clwb` with a memory operand can have.
const CLWB_LEN: std::ops::RangeInclusive<u64> = 4..=15;
/// The bytes left in the faulting instruction's page from which the caller
/// tells a `clwb` (it reads no further than the page).
const CALLER_READS: u64 = 15;
/// The emulated count from which every power of two is reported.
const REPORT_FROM: u64 = 1 << 16;

/// The arithmetic flags in RFLAGS.
const CF: u32 = 1 << 0;
const PF: u32 = 1 << 2;
const AF: u32 = 1 << 4;
const ZF: u32 = 1 << 6;
const SF: u32 = 1 << 7;
const OF: u32 = 1 << 11;
const ARITHMETIC: u32 = CF | PF | AF | ZF | SF | OF;

/// The instructions handled, by what they do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// `clzero`; with an address-size prefix the address is EAX.
    Clzero {
        addr32: bool,
    },
    /// The title's zeroing loop at `Rip`: `clzero` (64-bit address), `add rax,
    /// 40h`, `cmp rax, limit`, `jb` back to the `clzero`. `limit` is a general
    /// register's number.
    ZeroLoop {
        limit: usize,
    },
    Rdpru,
    /// `rdpid`, into the general register of this number.
    Rdpid {
        reg: usize,
    },
    Monitorx,
    Mwaitx,
    /// `clwb`. `plain`: encoded as the caller's own handling knows it (`66`,
    /// a REX prefix or none, `0F AE`).
    Clwb {
        plain: bool,
    },
    /// SSE4a `extrq` on XMM register `dst`.
    Extrq {
        dst: usize,
        field: Field,
    },
    /// SSE4a `insertq` of XMM register `src`'s low bits into `dst`.
    Insertq {
        dst: usize,
        src: usize,
        field: Field,
    },
    /// A short jump where an instruction faulted: another thread put it over
    /// a `clwb` ([`jump_over`]) after this one faulted on it, so the thread
    /// resumes at the same address. Only the jump that function writes
    /// counts: two bytes, to the end of an instruction a `clwb` can be.
    Replaced,
}

/// Where an `extrq` or `insertq` takes its field's length and index from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    /// The two immediates, length first.
    Immediate { len: u8, index: u8 },
    /// The source register: its low quadword for `extrq`, its high one for
    /// `insertq` (see [`field_of`]).
    Register(usize),
}

impl Op {
    /// The name in the log, and the bit that says it was logged once.
    fn kind(self) -> (&'static str, u32) {
        match self {
            Op::Clzero { .. } => ("clzero", 1 << 0),
            Op::ZeroLoop { .. } => ("clzero loop", 1 << 1),
            Op::Rdpru => ("rdpru", 1 << 2),
            Op::Rdpid { .. } => ("rdpid", 1 << 3),
            Op::Monitorx => ("monitorx", 1 << 4),
            Op::Mwaitx => ("mwaitx", 1 << 5),
            Op::Clwb { .. } => ("clwb", 1 << 6),
            Op::Extrq { .. } => ("extrq", 1 << 7),
            Op::Insertq { .. } => ("insertq", 1 << 8),
            Op::Replaced => ("replaced clwb", 1 << 9),
        }
    }
}

/// What the bytes at an address are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Decoded {
    /// None: nothing of this module's.
    op: Option<Op>,
    /// The address after the instruction, or after the loop's `jb`.
    next: u64,
    /// The bytes ended before the answer was certain: the instruction at
    /// the address, or the loop that may follow a `clzero`, runs past them.
    short: bool,
}

/// What the bytes at `ip` are, decoded in 64-bit mode.
fn classify(bytes: &[u8], ip: u64) -> Decoded {
    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
    let ins = decoder.decode();
    let short = decoder.last_error() == DecoderError::NoMoreBytes;
    let next = ins.next_ip();
    let xmm = |i: u32| xmm_number(ins.op_register(i));
    let op = match ins.code() {
        Code::Clzeroq => match zero_loop(&mut decoder, ip) {
            Tail::Loop { limit, end } => {
                return Decoded {
                    op: Some(Op::ZeroLoop { limit }),
                    next: end,
                    short: false,
                };
            }
            Tail::Not => Some(Op::Clzero { addr32: false }),
            Tail::Short => {
                return Decoded {
                    op: Some(Op::Clzero { addr32: false }),
                    next,
                    short: true,
                };
            }
        },
        Code::Clzerod => Some(Op::Clzero { addr32: true }),
        Code::Rdpru => Some(Op::Rdpru),
        Code::Rdpid_r64 => gpr_number(ins.op0_register()).map(|reg| Op::Rdpid { reg }),
        Code::Monitorxq | Code::Monitorxd => Some(Op::Monitorx),
        Code::Mwaitx => Some(Op::Mwaitx),
        Code::Clwb_m8 if ins.op0_kind() == OpKind::Memory => Some(Op::Clwb {
            plain: matches!(
                bytes,
                [0x66, 0x0f, 0xae, ..] | [0x66, 0x40..=0x4f, 0x0f, 0xae, ..]
            ),
        }),
        Code::Extrq_xmm_imm8_imm8 => xmm(0).map(|dst| Op::Extrq {
            dst,
            field: Field::Immediate {
                len: ins.immediate8(),
                index: ins.immediate8_2nd(),
            },
        }),
        Code::Extrq_xmm_xmm => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Extrq {
                dst,
                field: Field::Register(src),
            }),
            _ => None,
        },
        Code::Insertq_xmm_xmm_imm8_imm8 => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Insertq {
                dst,
                src,
                field: Field::Immediate {
                    len: ins.immediate8(),
                    index: ins.immediate8_2nd(),
                },
            }),
            _ => None,
        },
        Code::Insertq_xmm_xmm => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Insertq {
                dst,
                src,
                field: Field::Register(src),
            }),
            _ => None,
        },
        Code::Jmp_rel8_64
            if ins.len() == 2 && CLWB_LEN.contains(&ins.near_branch_target().wrapping_sub(ip)) =>
        {
            Some(Op::Replaced)
        }
        _ => None,
    };
    Decoded { op, next, short }
}

/// What follows a `clzero`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// The zeroing loop, with its limit register's number and the address
    /// after its `jb`.
    Loop {
        limit: usize,
        end: u64,
    },
    Not,
    /// The bytes end before the loop could be told from other code.
    Short,
}

/// Whether the instructions after the `clzero` at `at` (the decoder is past
/// it) are the rest of the zeroing loop.
fn zero_loop(decoder: &mut Decoder<'_>, at: u64) -> Tail {
    // Each step decodes one instruction and checks it; the bytes running out
    // at any step leave the answer open.
    let mut next = || {
        let ins = decoder.decode();
        (decoder.last_error() != DecoderError::NoMoreBytes).then_some(ins)
    };
    let Some(add) = next() else {
        return Tail::Short;
    };
    let adds = matches!(
        add.code(),
        Code::Add_rm64_imm8 | Code::Add_rm64_imm32 | Code::Add_RAX_imm32
    ) && add.op0_kind() == OpKind::Register
        && add.op0_register() == Register::RAX
        && add.try_immediate(1).is_ok_and(|v| v == LINE);
    if !adds {
        return Tail::Not;
    }
    let Some(cmp) = next() else {
        return Tail::Short;
    };
    let limit = match cmp.code() {
        Code::Cmp_rm64_r64 | Code::Cmp_r64_rm64
            if cmp.op0_kind() == OpKind::Register
                && cmp.op1_kind() == OpKind::Register
                && cmp.op0_register() == Register::RAX
                && cmp.op1_register() != Register::RAX =>
        {
            gpr_number(cmp.op1_register())
        }
        _ => None,
    };
    let Some(limit) = limit else { return Tail::Not };
    let Some(jb) = next() else { return Tail::Short };
    if matches!(jb.code(), Code::Jb_rel8_64 | Code::Jb_rel32_64) && jb.near_branch_target() == at {
        Tail::Loop {
            limit,
            end: jb.next_ip(),
        }
    } else {
        Tail::Not
    }
}

/// A 64-bit general register's number in the encoding (RAX 0 to R15 15).
fn gpr_number(reg: Register) -> Option<usize> {
    reg.is_gpr64().then(|| reg.number())
}

/// An XMM register's number, for the 16 a context holds.
fn xmm_number(reg: Register) -> Option<usize> {
    (reg.is_xmm() && reg.number() < 16).then(|| reg.number())
}

/// The mask of a field of this length (six bits; 0 means 64).
fn field_mask(len: u8) -> u64 {
    match len & 63 {
        0 => u64::MAX,
        n => (1 << n) - 1,
    }
}

/// `extrq`: the field of `value` at `index`, moved down to bit 0 and
/// zero-extended. A field that runs past bit 63 gives the bits up to 63.
fn extrq(value: u64, len: u8, index: u8) -> u64 {
    (value >> (index & 63)) & field_mask(len)
}

/// `insertq`: `dst` with its field at `index` replaced by the low bits of
/// `src`. The bits of a field that would run past bit 63 are dropped.
fn insertq(dst: u64, src: u64, len: u8, index: u8) -> u64 {
    let mask = field_mask(len);
    let at = index & 63;
    (dst & !(mask << at)) | ((src & mask) << at)
}

/// A field's length and index as a register holds them: bits 5:0 and 13:8
/// of the quadword (`extrq`'s source's low one, `insertq`'s source's high
/// one).
fn field_of(control: u64) -> (u8, u8) {
    ((control & 63) as u8, ((control >> 8) & 63) as u8)
}

/// The arithmetic flags of `cmp a, b` (of `a - b`).
fn cmp_flags(a: u64, b: u64) -> u32 {
    let r = a.wrapping_sub(b);
    let mut flags = 0;
    if a < b {
        flags |= CF;
    }
    if (r as u8).count_ones().is_multiple_of(2) {
        flags |= PF;
    }
    if (a ^ b ^ r) & 0x10 != 0 {
        flags |= AF;
    }
    if r == 0 {
        flags |= ZF;
    }
    if r >> 63 != 0 {
        flags |= SF;
    }
    if ((a ^ b) & (a ^ r)) >> 63 != 0 {
        flags |= OF;
    }
    flags
}

/// A stretch of the zeroing loop's iterations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    /// Iterations run, 1 or more.
    iterations: u64,
    /// RAX after them.
    rax: u64,
    /// The arithmetic flags of the last one's `cmp`.
    flags: u32,
    /// That `cmp` found RAX below the limit: the loop goes on.
    more: bool,
}

/// The loop's next iterations from `rax`, `max` (1 or more) at most, as the
/// processor runs them: iteration k zeroes the line of `rax + 64k`, then
/// compares `rax + 64(k + 1)` with `limit`, going on while it is below. The
/// lines zeroed are the `iterations` lines from `rax`'s.
fn zero_loop_run(rax: u64, limit: u64, max: u64) -> Run {
    let start = u128::from(rax);
    let line = u128::from(LINE);
    // The iteration whose `cmp` first finds RAX not below, counted without
    // wrapping. RAX cannot wrap before it (a wrap passes every limit), only
    // at it: then the wrapped value is compared, as the processor does, and
    // the loop may go on from there.
    let until_end = (u128::from(limit).saturating_sub(start))
        .div_ceil(line)
        .max(1);
    let iterations = until_end.min(u128::from(max.max(1)));
    let after = (start + line * iterations) as u64;
    Run {
        iterations: iterations as u64,
        rax: after,
        flags: cmp_flags(after, limit),
        more: after < limit,
    }
}

const CACHE_SLOTS: usize = 16;

/// Writable regions Windows named, remembered by a thread (16-slot true LRU
/// with per-slot TTL expiry to avoid multi-ms `VirtualQuery` thrashing across
/// >4 heap regions).
#[derive(Debug, Clone, Copy)]
struct Regions {
    starts: [u64; CACHE_SLOTS],
    ends: [u64; CACHE_SLOTS],
    /// Remaining uses (0: the slot is empty or expired).
    uses: [u32; CACHE_SLOTS],
}

impl Regions {
    const EMPTY: Regions = Regions {
        starts: [0; CACHE_SLOTS],
        ends: [0; CACHE_SLOTS],
        uses: [0; CACHE_SLOTS],
    };

    /// The end of a remembered region that holds `at`; each answer is one of
    /// the region's [`REGION_USES`].
    fn find(&mut self, at: u64) -> Option<u64> {
        let i = (0..CACHE_SLOTS)
            .find(|&k| self.uses[k] > 0 && self.starts[k] <= at && at < self.ends[k])?;
        let (s, e, u) = (self.starts[i], self.ends[i], self.uses[i] - 1);
        if i != 0 {
            self.starts.copy_within(0..i, 1);
            self.ends.copy_within(0..i, 1);
            self.uses.copy_within(0..i, 1);
            self.starts[0] = s;
            self.ends[0] = e;
        }
        self.uses[0] = u;
        Some(e)
    }

    fn remember(&mut self, start: u64, end: u64) {
        // Reuse an expired/empty slot first; otherwise evict the true LRU slot (CACHE_SLOTS - 1).
        let i = (0..CACHE_SLOTS)
            .find(|&k| self.uses[k] == 0)
            .unwrap_or(CACHE_SLOTS - 1);
        if i != 0 {
            self.starts.copy_within(0..i, 1);
            self.ends.copy_within(0..i, 1);
            self.uses.copy_within(0..i, 1);
        }
        self.starts[0] = start;
        self.ends[0] = end;
        self.uses[0] = REGION_USES;
    }
}

/// How many reads of an `Answers` slot before re-checking Windows (upstream #4362).
const ANSWER_USES: u32 = 4096;

/// Answers Windows gave a thread about the page after an instruction's: SoA
/// 16-slot true LRU (128 B hot `ips` scan = 2 cache lines vs 384 B AoS).
#[derive(Debug, Clone, Copy)]
struct Answers {
    ips: [u64; CACHE_SLOTS],
    /// Remaining uses (0: empty or expired).
    uses: [u32; CACHE_SLOTS],
    /// Bit `k` records whether slot `k` was readable.
    readable_mask: u16,
}

impl Answers {
    const EMPTY: Answers = Answers {
        ips: [0; CACHE_SLOTS],
        uses: [0; CACHE_SLOTS],
        readable_mask: 0,
    };

    fn get(&mut self, at: u64) -> Option<bool> {
        let i = (0..CACHE_SLOTS).find(|&k| self.uses[k] > 0 && self.ips[k] == at)?;
        let readable = ((self.readable_mask >> i) & 1) != 0;
        let u = self.uses[i] - 1;
        if i != 0 {
            self.ips.copy_within(0..i, 1);
            self.uses.copy_within(0..i, 1);
            self.ips[0] = at;
            let low = self.readable_mask & ((1u16 << i) - 1);
            let high = if i + 1 < 16 {
                self.readable_mask & !((1u16 << (i + 1)) - 1)
            } else {
                0
            };
            self.readable_mask = high | (low << 1) | u16::from(readable);
        }
        self.uses[0] = u;
        Some(readable)
    }

    fn put(&mut self, at: u64, readable: bool) {
        let i = (0..CACHE_SLOTS)
            .find(|&k| self.uses[k] == 0)
            .unwrap_or(CACHE_SLOTS - 1);
        if i != 0 {
            self.ips.copy_within(0..i, 1);
            self.uses.copy_within(0..i, 1);
            let low = self.readable_mask & ((1u16 << i) - 1);
            let high = if i + 1 < 16 {
                self.readable_mask & !((1u16 << (i + 1)) - 1)
            } else {
                0
            };
            self.readable_mask = high | (low << 1) | u16::from(readable);
        } else {
            self.readable_mask = (self.readable_mask & !1) | u16::from(readable);
        }
        self.ips[0] = at;
        self.uses[0] = ANSWER_USES;
    }
}

#[cfg(windows)]
thread_local! {
    static REGIONS: std::cell::RefCell<Regions> = const { std::cell::RefCell::new(Regions::EMPTY) };
    static ANSWERS: std::cell::RefCell<Answers> = const { std::cell::RefCell::new(Answers::EMPTY) };
}

/// Exceptions handled (diagnostics).
#[cfg(windows)]
static EMULATED: AtomicU64 = AtomicU64::new(0);
/// Questions to Windows about memory (diagnostics).
#[cfg(windows)]
static QUERIES: AtomicU64 = AtomicU64::new(0);
/// Bytes the zeroing loops zeroed (diagnostics).
#[cfg(windows)]
static ZEROED: AtomicU64 = AtomicU64::new(0);
/// The kinds of [`Op`] logged once, by [`Op::kind`]'s bits.
#[cfg(windows)]
static LOGGED: AtomicU32 = AtomicU32::new(0);
/// A thread is replacing a `clwb` (see [`jump_over`]).
#[cfg(windows)]
static REPLACING: AtomicBool = AtomicBool::new(false);

/// Reads this module's switches; call once before running title code.
#[cfg(windows)]
pub(crate) fn configure() {
    insertq_thunk::configure();
}

/// Does the work of the instruction at `ctx.Rip` if it is one the console's
/// processor has and this one may lack. Returns -1
/// (`EXCEPTION_CONTINUE_EXECUTION`) when it did, `ctx` then holding the
/// state the instruction would have left; 0 when it did not, `ctx`
/// unchanged.
///
/// # Safety
/// `ctx` is the faulting thread's context, from the exception being dispatched.
#[cfg(windows)]
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip;
    let room = (PAGE - (rip & (PAGE - 1))).min(WINDOW as u64) as usize;
    let decoded = if room == WINDOW {
        // SAFETY: all `WINDOW` bytes stay inside `Rip`'s page, which the CPU fetched.
        let slice = unsafe { std::slice::from_raw_parts(rip as *const u8, WINDOW) };
        classify(slice, rip)
    } else {
        let mut bytes = std::mem::MaybeUninit::<[u8; WINDOW]>::uninit();
        let dst = bytes.as_mut_ptr().cast::<u8>();
        // SAFETY: `room` bytes from `Rip` stay inside its page, which the
        // processor fetched the instruction from.
        unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, dst, room) };
        // SAFETY: `dst..dst + room` was initialized above.
        let head = unsafe { std::slice::from_raw_parts(dst, room) };
        let d = classify(head, rip);
        if d.short && next_page_readable(rip) {
            // SAFETY: the remaining `WINDOW - room` bytes lie in the page
            // after `Rip`'s, which Windows said is readable.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (rip as *const u8).add(room),
                    dst.add(room),
                    WINDOW - room,
                );
                classify(std::slice::from_raw_parts(dst, WINDOW), rip)
            }
        } else {
            d
        }
    };
    let Some(op) = decoded.op else {
        // An `insertq` this thread faulted on became a call meanwhile: run it.
        return if insertq_thunk::resumes(rip) { -1 } else { 0 };
    };
    // SAFETY: forwarded from the caller.
    if !unsafe { apply(ctx, op, decoded.next) } {
        return 0;
    }
    let (name, bit) = op.kind();
    if LOGGED.load(Relaxed) & bit == 0 && LOGGED.fetch_or(bit, Relaxed) & bit == 0 {
        tracing::debug!(
            at = format_args!("{rip:#x}"),
            "console instruction: emulating {name}"
        );
    }
    const EMULATED_BATCH: u64 = 64;
    thread_local! {
        static LOCAL_EMULATED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    let flushed = LOCAL_EMULATED
        .try_with(|c| {
            let n = c.get() + 1;
            if n >= EMULATED_BATCH {
                c.set(0);
                n
            } else {
                c.set(n);
                0
            }
        })
        .unwrap_or(0);
    if flushed != 0 {
        let prev = EMULATED.fetch_add(flushed, Relaxed);
        let next = prev + flushed;
        if next >= REPORT_FROM
            && ((prev < REPORT_FROM) || (prev.leading_zeros() != next.leading_zeros()))
        {
            let (thunk_aligned, thunk_unaligned) = clzero_thunk_stats();
            tracing::debug!(
                emulated = next,
                memory_queries = QUERIES.load(Relaxed),
                zeroed_mib = ZEROED.load(Relaxed) >> 20,
                thunk_aligned,
                thunk_unaligned,
                "console instructions"
            );
        }
    }
    -1
}

/// Does `op`'s work on `ctx`, `next` the address after it. False when it
/// cannot be done (memory that may not be written), `ctx` then unchanged.
///
/// # Safety
/// As [`emulate`].
#[cfg(windows)]
unsafe fn apply(ctx: &mut CONTEXT, op: Op, next: u64) -> bool {
    match op {
        Op::Clzero { addr32 } => {
            let address = if addr32 {
                ctx.Rax & 0xffff_ffff
            } else {
                ctx.Rax
            };
            let line = address & !(LINE - 1);
            if writable_end(line).is_none() {
                return false;
            }
            // SAFETY: the line lies in a region Windows said is writable
            // (lines are aligned, regions are whole pages).
            unsafe { std::ptr::write_bytes(line as *mut u8, 0, LINE as usize) };
        }
        Op::ZeroLoop { limit } => {
            let Some(limit) = gpr(ctx, limit).map(|r| *r) else {
                return false;
            };
            // SAFETY: forwarded from the caller.
            return unsafe { zero(ctx, limit, next) };
        }
        Op::Rdpru => {
            // MPERF and APERF; any other register reads as zero.
            let value = if ctx.Rcx as u32 <= 1 {
                let mut count = 0i64;
                // SAFETY: writes the counter to a local.
                unsafe { QueryPerformanceCounter(&mut count) };
                count as u64
            } else {
                0
            };
            ctx.Rax = value & 0xffff_ffff;
            ctx.Rdx = value >> 32;
        }
        Op::Rdpid { reg } => {
            // SAFETY: no arguments; reads the thread's processor number.
            let processor = unsafe { GetCurrentProcessorNumber() };
            let Some(r) = gpr(ctx, reg) else { return false };
            *r = u64::from(processor);
        }
        Op::Monitorx => {}
        Op::Mwaitx => std::hint::spin_loop(),
        Op::Clwb { plain } => {
            let len = next.saturating_sub(ctx.Rip) as usize;
            // SAFETY: the instruction's bytes, which the processor fetched.
            let replaced = unsafe { jump_over(ctx.Rip, len) };
            // One that stays faults at every execution, and the title
            // writes whole buffers back with a loop of them: the caller
            // does such a loop in one exception, so it is left to the
            // caller wherever the caller knows it: in its plain encoding,
            // with enough of the page left for the caller to read.
            if !replaced && plain && PAGE - (ctx.Rip & (PAGE - 1)) >= CALLER_READS {
                return false;
            }
        }
        Op::Extrq { dst, field } => {
            // SAFETY: an exception's context carries the XMM registers.
            let xmm = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let (len, index) = match field {
                Field::Immediate { len, index } => (len, index),
                Field::Register(src) => match xmm.get(src) {
                    Some(s) => field_of(s.Low),
                    None => return false,
                },
            };
            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };
            *d = M128A {
                Low: extrq(d.Low, len, index),
                High: 0,
            };
        }
        Op::Insertq { dst, src, field } => {
            if let Field::Immediate { len, index } = field {
                // SAFETY: the instruction the processor ran, ending at `next`.
                unsafe { insertq_thunk::patch(ctx.Rip, next, dst, src, len, index) };
            }
            // SAFETY: as above.
            let xmm = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let Some(&s) = xmm.get(src) else { return false };
            let (len, index) = match field {
                Field::Immediate { len, index } => (len, index),
                Field::Register(_) => field_of(s.High as u64),
            };
            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };
            *d = M128A {
                Low: insertq(d.Low, s.Low, len, index),
                High: 0,
            };
        }
        Op::Replaced => return true,
    }
    ctx.Rip = next;
    true
}

/// The zeroing loop at `ctx.Rip`, `end` the address after its `jb`: runs
/// it to its end, region by region, or until a line that may not be written
/// or [`ZERO_BUDGET`]; then `Rip` stays at the `clzero` and the loop goes on
/// from there (with a fault of the processor's own at a line it may not
/// write). False when not even the first line may be written.
///
/// # Safety
/// As [`emulate`].
#[cfg(windows)]
unsafe fn zero(ctx: &mut CONTEXT, limit: u64, end: u64) -> bool {
    let mut rax = ctx.Rax;
    let mut flags = None;
    let mut zeroed = 0u64;
    let mut done = false;
    while zeroed < ZERO_BUDGET {
        let line = rax & !(LINE - 1);
        let Some(region_end) = writable_end(line) else {
            break;
        };
        let fits = region_end.saturating_sub(line) / LINE;
        let run = zero_loop_run(rax, limit, fits.min((ZERO_BUDGET - zeroed) / LINE));
        let bytes = run.iterations * LINE;
        // SAFETY: `run.iterations` lines from `line`'s, which fit in the
        // writable region that holds it.
        unsafe { std::ptr::write_bytes(line as *mut u8, 0, bytes as usize) };
        zeroed += bytes;
        rax = run.rax;
        flags = Some(run.flags);
        if !run.more {
            done = true;
            break;
        }
    }
    let Some(flags) = flags else { return false };
    const ZEROED_BATCH_BYTES: u64 = 1 << 20;
    thread_local! {
        static LOCAL_ZEROED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    let flushed_zeroed = LOCAL_ZEROED
        .try_with(|c| {
            let total = c.get().saturating_add(zeroed);
            if total >= ZEROED_BATCH_BYTES {
                c.set(0);
                total
            } else {
                c.set(total);
                0
            }
        })
        .unwrap_or(0);
    if flushed_zeroed != 0 {
        ZEROED.fetch_add(flushed_zeroed, Relaxed);
    }
    ctx.Rax = rax;
    ctx.EFlags = (ctx.EFlags & !ARITHMETIC) | flags;
    if done {
        ctx.Rip = end;
    }
    true
}

/// The general register of this number in `ctx`.
#[cfg(windows)]
fn gpr(ctx: &mut CONTEXT, number: usize) -> Option<&mut u64> {
    Some(match number {
        0 => &mut ctx.Rax,
        1 => &mut ctx.Rcx,
        2 => &mut ctx.Rdx,
        3 => &mut ctx.Rbx,
        4 => &mut ctx.Rsp,
        5 => &mut ctx.Rbp,
        6 => &mut ctx.Rsi,
        7 => &mut ctx.Rdi,
        8 => &mut ctx.R8,
        9 => &mut ctx.R9,
        10 => &mut ctx.R10,
        11 => &mut ctx.R11,
        12 => &mut ctx.R12,
        13 => &mut ctx.R13,
        14 => &mut ctx.R14,
        15 => &mut ctx.R15,
        _ => return None,
    })
}

/// What Windows says of the region that holds `at`.
#[cfg(windows)]
fn query(at: u64) -> Option<MEMORY_BASIC_INFORMATION> {
    QUERIES.fetch_add(1, Relaxed);
    // SAFETY: the structure is plain data, which VirtualQuery fills.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: asks about an address, any address, into a local.
    (unsafe { VirtualQuery(at as *const _, &mut info, size) } != 0).then_some(info)
}

/// The end of the writable region that holds `at`, or None if `at` may not
/// be written. Writable includes committed copy-on-write views. Ignore
/// caching modifiers but never a guard page. Asks Windows only when the
/// thread remembers no such region.
#[cfg(windows)]
fn writable_end(at: u64) -> Option<u64> {
    let remembered = REGIONS.try_with(|r| r.try_borrow_mut().ok().and_then(|mut regions| regions.find(at)));
    if let Ok(Some(end)) = remembered {
        return Some(end);
    }
    let info = query(at)?;
    let protect = info.Protect & !(PAGE_NOCACHE | PAGE_WRITECOMBINE);
    if info.State != MEM_COMMIT
        || !matches!(protect, PAGE_READWRITE | PAGE_EXECUTE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_WRITECOPY)
    {
        return None;
    }
    let start = info.BaseAddress as u64;
    let end = start.saturating_add(info.RegionSize as u64);
    let _ = REGIONS.try_with(|r| {
        if let Ok(mut regions) = r.try_borrow_mut() {
            regions.remember(start, end);
        }
    });
    Some(end)
}

/// Whether the page after the one holding `rip` is readable, asked once per
/// address and thread.
#[cfg(windows)]
fn next_page_readable(rip: u64) -> bool {
    let remembered = ANSWERS.try_with(|a| a.try_borrow_mut().ok().and_then(|mut answers| answers.get(rip)));
    if let Ok(Some(readable)) = remembered {
        return readable;
    }
    let page = (rip & !(PAGE - 1)).wrapping_add(PAGE);
    let readable = query(page).is_some_and(|info| {
        let readable = [
            PAGE_READONLY,
            PAGE_READWRITE,
            PAGE_WRITECOPY,
            PAGE_EXECUTE_READ,
            PAGE_EXECUTE_READWRITE,
            PAGE_EXECUTE_WRITECOPY,
        ];
        info.State == MEM_COMMIT
            && info.Protect & PAGE_GUARD == 0
            && readable.contains(&(info.Protect & 0xff))
    });
    let _ = ANSWERS.try_with(|a| {
        if let Ok(mut answers) = a.try_borrow_mut() {
            answers.put(rip, readable);
        }
    });
    readable
}

/// Puts a short jump to the next instruction over the first two bytes of
/// the `len`-byte instruction at `at`, so that a `clwb` there does not fault
/// again. Another thread may be running the same code, so the two bytes
/// change in one atomic store, which it sees whole or not at all (one that
/// faulted before it finds the jump and resumes: [`Op::Replaced`]); that
/// needs them inside one aligned 8-byte word, as they are at seven addresses
/// of eight. One thread replaces at a time, so that each gives the page back
/// the protection it found. False where any of this cannot be had: the
/// instruction is as it was.
///
/// # Safety
/// `len` bytes at `at` are code of the process.
#[cfg(windows)]
unsafe fn jump_over(at: u64, len: usize) -> bool {
    let word = at & !7;
    let shift = 8 * (at - word);
    // `EB rel8`: the displacement counts from the jump's end.
    let Some(Ok(displacement)) = len.checked_sub(2).map(i8::try_from) else {
        return false;
    };
    if shift > 48 {
        return false;
    }
    // Bounded TTAS retry avoids dropping a cold patch on transient contention
    // with another thread inside `VirtualProtect`.
    let mut acquired = false;
    for _ in 0..64 {
        if !REPLACING.load(Relaxed)
            && !REPLACING.swap(true, std::sync::atomic::Ordering::Acquire)
        {
            acquired = true;
            break;
        }
        std::hint::spin_loop();
    }
    if !acquired {
        return false;
    }
    let jump = (0xeb | u64::from(displacement as u8) << 8) << shift;
    let mask = 0xffff << shift;
    let mut old = 0;
    // SAFETY: an aligned word of code, made writable while it changes and
    // given its protection back; the store is atomic, so a thread running
    // the code sees the old instruction or the jump.
    let replaced = unsafe {
        let writable = VirtualProtect(word as *const _, 8, PAGE_EXECUTE_READWRITE, &mut old) != 0;
        if writable {
            let cell = AtomicU64::from_ptr(word as *mut u64);
            let _ = cell.fetch_update(Relaxed, Relaxed, |v| Some((v & !mask) | jump));
            if old != PAGE_EXECUTE_READWRITE {
                VirtualProtect(word as *const _, 8, old, &mut old);
            }
            FlushInstructionCache(GetCurrentProcess(), at as *const _, 2);
        }
        writable
    };
    REPLACING.store(false, std::sync::atomic::Ordering::Release);
    replaced
}

#[cfg(windows)]
const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
#[cfg(windows)]
const ZERO_THUNK_SIZE: usize = 256;
#[cfg(windows)]
const THUNK_STATS_PAGE_OFFSET: usize = 4096;
#[cfg(windows)]
const THUNK_ALIGNED_HITS_OFFSET: usize = 0;
#[cfg(windows)]
const THUNK_UNALIGNED_FALLBACKS_OFFSET: usize = 64;

#[cfg(windows)]
static THUNK_STATS_PAGES: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// Returns `(aligned_hits, unaligned_fallbacks)` recorded across all patched
/// `clzero` zeroing thunks when diagnostic counters are enabled, or `(0, 0)`.
#[cfg(windows)]
pub fn clzero_thunk_stats() -> (u64, u64) {
    let pages = THUNK_STATS_PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut aligned = 0u64;
    let mut unaligned = 0u64;
    for &page in pages.iter() {
        unsafe {
            aligned = aligned.saturating_add(
                AtomicU64::from_ptr((page + THUNK_ALIGNED_HITS_OFFSET) as *mut u64).load(Relaxed),
            );
            unaligned = unaligned.saturating_add(
                AtomicU64::from_ptr((page + THUNK_UNALIGNED_FALLBACKS_OFFSET) as *mut u64)
                    .load(Relaxed),
            );
        }
    }
    (aligned, unaligned)
}

/// Whether the host processor natively implements AMD's `CLZERO` instruction
/// (CPUID leaf `0x8000_0008`, EBX bit 0).
#[cfg(windows)]
fn host_has_clzero() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let max_ext = std::arch::x86_64::__cpuid(0x8000_0000).eax;
        if max_ext < 0x8000_0008 {
            return false;
        }
        let ext = std::arch::x86_64::__cpuid(0x8000_0008);
        ext.ebx & 1 != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Whether the host processor natively implements `CLWB` (CPUID leaf 7, subleaf 0, EBX bit 24).
#[cfg(windows)]
fn host_has_clwb() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let max_basic = std::arch::x86_64::__cpuid(0).eax;
        max_basic >= 7 && (std::arch::x86_64::__cpuid_count(7, 0).ebx & (1 << 24)) != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Whether the host processor natively implements AMD `MONITORX`/`MWAITX`
/// (CPUID leaf `0x8000_0001`, ECX bit 29).
#[cfg(windows)]
fn host_has_monitorx() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let max_ext = std::arch::x86_64::__cpuid(0x8000_0000).eax;
        max_ext >= 0x8000_0001
            && (std::arch::x86_64::__cpuid(0x8000_0001).ecx & (1 << 29)) != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Whether static load-time patching of `clwb` and `monitorx`/`mwaitx` is
/// enabled (`VICTORY_PATCH_CONSOLE_INSN`, on by default when the host lacks them).
#[cfg(windows)]
fn patch_console_insns_enabled() -> bool {
    std::env::var_os("VICTORY_PATCH_CONSOLE_INSN")
        .and_then(|v| v.into_string().ok())
        .is_none_or(|v| {
            let v = v.trim();
            v != "0" && !v.eq_ignore_ascii_case("off")
        })
}

/// Whether load-time `clzero` loop patching is enabled (`VICTORY_PATCH_CLZERO`,
/// on by default when the host CPU lacks `CLZERO`).
#[cfg(windows)]
fn clzero_patch_enabled() -> bool {
    std::env::var_os("VICTORY_PATCH_CLZERO")
        .and_then(|v| v.into_string().ok())
        .is_none_or(|v| {
            let v = v.trim();
            v != "0" && !v.eq_ignore_ascii_case("off")
        })
}

#[cfg(windows)]
fn clzero_stats_env_enabled() -> bool {
    std::env::var_os("VICTORY_CLZERO_STATS")
        .and_then(|v| v.into_string().ok())
        .is_some_and(|v| {
            let v = v.trim();
            v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
        })
}

#[cfg(windows)]
fn clzero_stats_enabled() -> bool {
    cfg!(feature = "diagnostics") || clzero_stats_env_enabled()
}

#[cfg(windows)]
fn maybe_start_clzero_stats_reporter() {
    if !clzero_stats_env_enabled() {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("clzero-stats".into())
            .spawn(|| {
                let mut last = (0u64, 0u64, 0u64);
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    let (aligned, unaligned) = clzero_thunk_stats();
                    let emulated = EMULATED.load(Relaxed);
                    if (aligned, unaligned, emulated) == last {
                        continue;
                    }
                    last = (aligned, unaligned, emulated);
                    let total = aligned.saturating_add(unaligned);
                    let aligned_pct = if total > 0 {
                        (aligned as f64) * 100.0 / (total as f64)
                    } else {
                        0.0
                    };
                    tracing::info!(
                        aligned_hits = aligned,
                        unaligned_fallbacks = unaligned,
                        aligned_pct = format_args!("{aligned_pct:.4}%"),
                        veh_emulated = emulated,
                        veh_queries = QUERIES.load(Relaxed),
                        "clzero thunk stats"
                    );
                }
            });
    });
}

#[cfg(windows)]
fn fill_nops(mut buf: &mut [u8]) {
    const NOPS: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0F, 0x1F, 0x00],
        &[0x0F, 0x1F, 0x40, 0x00],
        &[0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
        &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    while !buf.is_empty() {
        let n = buf.len().min(NOPS.len());
        buf[..n].copy_from_slice(NOPS[n - 1]);
        buf = &mut buf[n..];
    }
}

#[cfg(windows)]
fn emit_lock_inc_rip(code: &mut Vec<u8>, thunk_offset: usize, counter_off: usize) {
    let next_rip = thunk_offset + code.len() + 8;
    let disp = i32::try_from(counter_off as i64 - next_rip as i64)
        .expect("clzero thunk counter within rip-rel32 reach");
    code.extend_from_slice(&[0xF0, 0x48, 0xFF, 0x05]);
    code.extend_from_slice(&disp.to_le_bytes());
}

#[cfg(windows)]
fn host_has_avx() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Flags-preserving save of `ymm0` (AVX) or `xmm0` (SSE2) onto the stack using
/// `lea rsp, [rsp - N]` so `RFLAGS` is never clobbered, followed by zeroing it.
#[cfg(windows)]
fn emit_zero_reg_prologue(code: &mut Vec<u8>, use_avx: bool) {
    if use_avx {
        code.extend_from_slice(&[0x48, 0x8D, 0x64, 0x24, 0xE0]); // lea rsp, [rsp - 32]
        code.extend_from_slice(&[0xC5, 0xFE, 0x7F, 0x04, 0x24]); // vmovdqu [rsp], ymm0
        code.extend_from_slice(&[0xC5, 0xF9, 0xEF, 0xC0]);       // vpxor xmm0, xmm0, xmm0
    } else {
        code.extend_from_slice(&[0x48, 0x8D, 0x64, 0x24, 0xF0]); // lea rsp, [rsp - 16]
        code.extend_from_slice(&[0x0F, 0x11, 0x04, 0x24]);       // movups [rsp], xmm0
        code.extend_from_slice(&[0x0F, 0x57, 0xC0]);             // xorps xmm0, xmm0
    }
}

/// Flags-preserving restore of `ymm0` (AVX) or `xmm0` (SSE2) from the stack.
#[cfg(windows)]
fn emit_zero_reg_epilogue(code: &mut Vec<u8>, use_avx: bool) {
    if use_avx {
        code.extend_from_slice(&[0xC5, 0xFE, 0x6F, 0x04, 0x24]); // vmovdqu ymm0, [rsp]
        code.extend_from_slice(&[0x48, 0x8D, 0x64, 0x24, 0x20]); // lea rsp, [rsp + 32]
    } else {
        code.extend_from_slice(&[0x0F, 0x10, 0x04, 0x24]);       // movups xmm0, [rsp]
        code.extend_from_slice(&[0x48, 0x8D, 0x64, 0x24, 0x10]); // lea rsp, [rsp + 16]
    }
}

/// Emits 64 bytes of aligned vector stores from zeroed `ymm0`/`xmm0` to `[base_reg]`.
/// `base_reg` must be in `0..=3` (rax/rcx/rdx/rbx) and 64-byte aligned.
#[cfg(windows)]
fn emit_zero_64_vec(code: &mut Vec<u8>, base_reg: u8, use_avx: bool) {
    debug_assert!(base_reg <= 3);
    if use_avx {
        code.extend_from_slice(&[0xC5, 0xFD, 0x7F, base_reg]);               // vmovdqa [base], ymm0
        code.extend_from_slice(&[0xC5, 0xFD, 0x7F, 0x40 | base_reg, 0x20]);  // vmovdqa [base + 32], ymm0
    } else {
        code.extend_from_slice(&[0x0F, 0x29, base_reg]);                     // movaps [base], xmm0
        for off in [16u8, 32, 48] {
            code.extend_from_slice(&[0x0F, 0x29, 0x40 | base_reg, off]);     // movaps [base + off], xmm0
        }
    }
}

/// Emits 64 bytes of aligned non-temporal stores from zeroed `ymm0`/`xmm0` to
/// `[base_reg]`, avoiding DRAM Read-For-Ownership (RFO) bandwidth on large clears.
/// Caller must emit `sfence` after the loop.
#[cfg(windows)]
fn emit_zero_64_nt(code: &mut Vec<u8>, base_reg: u8, use_avx: bool) {
    debug_assert!(base_reg <= 3);
    if use_avx {
        code.extend_from_slice(&[0xC5, 0xFD, 0xE7, base_reg]);              // vmovntdq [base], ymm0
        code.extend_from_slice(&[0xC5, 0xFD, 0xE7, 0x40 | base_reg, 0x20]); // vmovntdq [base + 32], ymm0
    } else {
        code.extend_from_slice(&[0x66, 0x0F, 0xE7, base_reg]);              // movntdq [base], xmm0
        for off in [16u8, 32, 48] {
            code.extend_from_slice(&[0x66, 0x0F, 0xE7, 0x40 | base_reg, off]); // movntdq [base + off], xmm0
        }
    }
}

/// Builds a leaf native x86-64 zeroing thunk for `Op::ZeroLoop { limit }`
/// (`upstream#4648`). Both aligned and unaligned paths use native vector stores
/// (no raw `clzero` `#UD` VEH trap on unaligned entries), use non-temporal
/// stores + `sfence` on aligned clears >= 256 KiB to avoid RFO DRAM traffic,
/// and preserve all registers and final `RFLAGS`.
#[cfg(windows)]
fn build_zero_loop_thunk(
    limit: u8,
    thunk_offset: usize,
    stats_page_offset: Option<usize>,
) -> Vec<u8> {
    debug_assert!(limit != 0 && limit != 4 && limit < 16);
    let use_avx = host_has_avx();
    let cmp_rex = 0x48u8 | ((limit >> 3) << 2);
    let cmp_modrm = 0xC0u8 | ((limit & 7) << 3);
    let scratch: u8 = [1u8, 2, 3]
        .into_iter()
        .find(|&r| r != limit)
        .expect("three scratch candidates for one limit register");

    let mut code = Vec::with_capacity(ZERO_THUNK_SIZE);
    // test al, 0x3f; jnz near .unaligned
    code.extend_from_slice(&[0xA8, 0x3F, 0x0F, 0x85, 0x00, 0x00, 0x00, 0x00]);
    let jnz_disp_at = code.len() - 4;

    if let Some(stats_off) = stats_page_offset {
        emit_lock_inc_rip(&mut code, thunk_offset, stats_off + THUNK_ALIGNED_HITS_OFFSET);
    }

    emit_zero_reg_prologue(&mut code, use_avx);
    // Check if aligned clear is >= 256 KiB (`limit > rax && limit - rax >= 0x40000`).
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]); // cmp rax, limit
    code.extend_from_slice(&[0x73, 0x00]);               // jae .temporal
    let jae_disp_at = code.len() - 1;
    code.push(0x50 + scratch); // push scratch
    code.extend_from_slice(&[cmp_rex, 0x89, 0xC0 | ((limit & 7) << 3) | scratch]); // mov scratch, limit
    code.extend_from_slice(&[0x48, 0x29, 0xC0 | scratch]);                         // sub scratch, rax
    code.extend_from_slice(&[0x48, 0x81, 0xF8 | scratch, 0x00, 0x00, 0x04, 0x00]); // cmp scratch, 0x40000
    code.push(0x58 + scratch); // pop scratch (preserves RFLAGS)
    code.extend_from_slice(&[0x72, 0x00]);               // jb .temporal
    let jb_disp_at = code.len() - 1;

    // Non-temporal loop for aligned clears >= 256 KiB.
    let nt_start = code.len();
    emit_zero_64_nt(&mut code, 0, use_avx);
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]); // add rax, 0x40
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]); // cmp rax, limit
    let nt_rel = (nt_start as isize) - ((code.len() as isize) + 2);
    code.extend_from_slice(&[0x72, nt_rel as i8 as u8]); // jb nt_start
    code.extend_from_slice(&[0x0F, 0xAE, 0xF8]);         // sfence
    emit_zero_reg_epilogue(&mut code, use_avx);
    code.push(0xC3);

    // Temporal loop for small aligned clears (< 256 KiB) or single-iteration wraps.
    let aligned_start = code.len();
    code[jae_disp_at] = ((aligned_start as isize) - ((jae_disp_at as isize) + 1)) as i8 as u8;
    code[jb_disp_at] = ((aligned_start as isize) - ((jb_disp_at as isize) + 1)) as i8 as u8;
    emit_zero_64_vec(&mut code, 0, use_avx);
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]); // add rax, 0x40
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]); // cmp rax, limit
    let aligned_rel = (aligned_start as isize) - ((code.len() as isize) + 2);
    code.extend_from_slice(&[0x72, aligned_rel as i8 as u8]); // jb aligned_start
    emit_zero_reg_epilogue(&mut code, use_avx);
    code.push(0xC3);

    let unaligned_entry = code.len();
    let jnz_rel = ((unaligned_entry as isize) - ((jnz_disp_at as isize) + 4)) as i32;
    code[jnz_disp_at..jnz_disp_at + 4].copy_from_slice(&jnz_rel.to_le_bytes());
    if let Some(stats_off) = stats_page_offset {
        emit_lock_inc_rip(
            &mut code,
            thunk_offset,
            stats_off + THUNK_UNALIGNED_FALLBACKS_OFFSET,
        );
    }
    // Mask a scratch GPR to the 64-byte cache line instead of executing raw `clzero`
    // (which would trigger a `#UD` VEH trap on non-CLZERO CPUs).
    code.push(0x50 + scratch); // push scratch
    emit_zero_reg_prologue(&mut code, use_avx);
    code.extend_from_slice(&[0x48, 0x89, 0xC0 | scratch]);       // mov scratch, rax
    code.extend_from_slice(&[0x48, 0x83, 0xE0 | scratch, 0xC0]); // and scratch, -64
    let unaligned_loop_start = code.len();
    emit_zero_64_vec(&mut code, scratch, use_avx);
    code.extend_from_slice(&[0x48, 0x83, 0xC0 | scratch, 0x40]); // add scratch, 0x40
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]);           // add rax, 0x40
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]);         // cmp rax, limit
    let unaligned_rel = (unaligned_loop_start as isize) - ((code.len() as isize) + 2);
    code.extend_from_slice(&[0x72, unaligned_rel as i8 as u8]);  // jb unaligned_loop_start
    emit_zero_reg_epilogue(&mut code, use_avx);
    code.push(0x58 + scratch); // pop scratch
    code.push(0xC3);

    debug_assert!(code.len() <= ZERO_THUNK_SIZE);
    code
}

#[cfg(windows)]
fn emit_zero_thunks(block: *mut u8, with_stats: bool) -> anyhow::Result<usize> {
    let stats_off = with_stats.then_some(THUNK_STATS_PAGE_OFFSET);
    unsafe {
        std::ptr::write_bytes(block, 0xCC, 4096);
        if with_stats {
            std::ptr::write_bytes(block.add(THUNK_STATS_PAGE_OFFSET), 0, 4096);
        }
    }
    for reg in 1..16u8 {
        if reg == 4 {
            continue;
        }
        let thunk_offset = usize::from(reg) * ZERO_THUNK_SIZE;
        let code = build_zero_loop_thunk(reg, thunk_offset, stats_off);
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), block.add(thunk_offset), code.len());
        }
    }
    let mut old = 0;
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        anyhow::bail!(
            "VirtualProtect(clzero thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    unsafe { FlushInstructionCache(GetCurrentProcess(), block as _, 4096) };
    Ok(block as usize)
}

/// Second compiler form of a `clzero` loop (15 bytes total, with `clzero` at +7):
///
/// ```text
/// top: mov rax, a          ; [48|4C] 89 modrm        (3 bytes)
///      add a, 0x40         ; [48|49] 83 (c0|a&7) 40  (4 bytes)
///      clzero              ; 0f 01 fc                (3 bytes)
///      cmp a, b            ; [48..=4f] 39 modrm      (3 bytes)
///      jb  top             ; 72 f1                   (2 bytes)
/// ```
///
/// Matches the 15-byte two-register `CLZERO` loop form in mapped
/// executables on Intel CPUs without native `CLZERO`.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClzeroLoop2Site {
    offset: usize,
    mov_add: [u8; 7],
    cmp: [u8; 3],
    ptr_reg: u8,
    limit_reg: u8,
}

#[cfg(windows)]
fn decode_clzero_loop2(window: &[u8]) -> Option<([u8; 7], [u8; 3], u8, u8)> {
    if window.len() < 15 {
        return None;
    }
    let [
        rex @ (0x48 | 0x4C),
        0x89,
        load,
        add_rex @ (0x48 | 0x49),
        0x83,
        add,
        0x40,
        0x0F,
        0x01,
        0xFC,
        cmp0 @ 0x48..=0x4F,
        0x39,
        cmp2,
        0x72,
        0xF1,
    ] = window[..15]
    else {
        return None;
    };
    if cmp2 >> 6 != 3 {
        return None;
    }
    let a = (cmp2 & 7) | ((cmp0 & 1) << 3);
    let b = ((cmp2 >> 3) & 7) | ((cmp0 & 4) << 1);
    if load & 0xC7 != 0xC0
        || a != (((load >> 3) & 7) | ((rex & 4) << 1))
        || add & 0xF8 != 0xC0
        || a != ((add & 7) | ((add_rex & 1) << 3))
        || a == 0
        || a == 4
        || b == 0
        || b == 4
    {
        return None;
    }
    let mov_add = [rex, 0x89, load, add_rex, 0x83, add, 0x40];
    let cmp = [cmp0, 0x39, cmp2];
    Some((mov_add, cmp, a, b))
}

/// Builds a register-and-flags-preserving native x86-64 `call`-able thunk for
/// a 15-byte Form-2 `clzero` loop (`mov rax, a; add a, 0x40; clzero; cmp a, b;
/// jb -15`). Uses `rcx` temporarily on the stack when `a` and `b` are not
/// `rcx`, or `rdx` otherwise, so the caller's registers and final flags match
/// the original loop identically (even for unaligned `rax`).
#[cfg(windows)]
fn build_zero_loop2_thunk(mov_add: [u8; 7], cmp: [u8; 3], ptr_reg: u8, limit_reg: u8) -> Vec<u8> {
    let use_avx = host_has_avx();
    let mut code = Vec::with_capacity(96);
    // Pick a scratch register distinct from rax (0), rsp (4), ptr_reg, limit_reg.
    // Encode with low registers rcx (1), rdx (2), or rbx (3) so ModRM needs no REX.B.
    let scratch: u8 = [1u8, 2, 3]
        .into_iter()
        .find(|&r| r != ptr_reg && r != limit_reg)
        .expect("three scratch candidates for two loop registers");
    // Save scratch and vector zero register once outside the loop (flags-preserving).
    // Hoist the 64-byte mask out of the loop: adding 0x40 never changes bits 0..5,
    // and final `rax = ptr_reg - 0x40` is restored via flags-preserving `lea`.
    code.push(0x50 + scratch); // push scratch
    emit_zero_reg_prologue(&mut code, use_avx);
    code.extend_from_slice(&[0x48 | ((ptr_reg >> 3) << 2), 0x89, 0xC0 | ((ptr_reg & 7) << 3) | scratch]); // mov scratch, ptr_reg
    code.extend_from_slice(&[0x48, 0x83, 0xE0 | scratch, 0xC0]); // and scratch, -64
    let loop_start = code.len();
    emit_zero_64_vec(&mut code, scratch, use_avx);
    code.extend_from_slice(&[0x48, 0x83, 0xC0 | scratch, 0x40]); // add scratch, 0x40
    code.extend_from_slice(&mov_add[3..7]);                      // add ptr_reg, 0x40
    code.extend_from_slice(&cmp);
    let back = (loop_start as isize) - ((code.len() as isize) + 2);
    code.extend_from_slice(&[0x72, back as i8 as u8]);
    let lea_rex = 0x48u8 | (ptr_reg >> 3);
    if (ptr_reg & 7) == 4 {
        code.extend_from_slice(&[lea_rex, 0x8D, 0x44, 0x24, 0xC0]); // lea rax, [r12 - 0x40]
    } else {
        code.extend_from_slice(&[lea_rex, 0x8D, 0x40 | (ptr_reg & 7), 0xC0]); // lea rax, [ptr_reg - 0x40]
    }
    emit_zero_reg_epilogue(&mut code, use_avx);
    code.push(0x58 + scratch); // pop scratch
    code.push(0xC3);
    code
}

/// Fast SIMD scan for the next occurrence of byte `needle` in `haystack`
/// starting at `from`, accelerating startup `.text` scans by 15-30x over
/// byte-at-a-time loops. Callers scanning a whole section should pass a
/// hoisted `use_avx2` flag.
#[cfg(windows)]
#[inline]
pub(crate) fn find_byte_from(haystack: &[u8], from: usize, needle: u8, use_avx2: bool) -> Option<usize> {
    let mut pos = from;
    let len = haystack.len();
    if pos >= len {
        return None;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if use_avx2 && len - pos >= 32 {
            // SAFETY: caller verified AVX2 support and `len - pos >= 32`.
            unsafe {
                if let Some(found) = find_byte_avx2(haystack, pos, needle) {
                    return Some(found);
                }
            }
            pos = len - ((len - pos) % 32);
        } else {
            use std::arch::x86_64::{_mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8};
            // SAFETY: SSE2 is baseline on x86_64 and `len - pos >= 16`.
            unsafe {
                let target = _mm_set1_epi8(needle as i8);
                while len - pos >= 16 {
                    let chunk = _mm_loadu_si128(haystack.as_ptr().add(pos).cast());
                    let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, target)) as u32;
                    if mask != 0 {
                        return Some(pos + mask.trailing_zeros() as usize);
                    }
                    pos += 16;
                }
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = use_avx2;
    while pos < len {
        if haystack[pos] == needle {
            return Some(pos);
        }
        pos += 1;
    }
    None
}

#[cfg(windows)]
#[inline]
pub(crate) fn host_has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn find_byte_avx2(haystack: &[u8], mut pos: usize, needle: u8) -> Option<usize> {
    use std::arch::x86_64::{
        _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_set1_epi8,
    };
    let len = haystack.len();
    let target = _mm256_set1_epi8(needle as i8);
    while pos + 32 <= len {
        // SAFETY: `pos + 32 <= len` and AVX2 is enabled by `target_feature`.
        let chunk = unsafe { _mm256_loadu_si256(haystack.as_ptr().add(pos).cast()) };
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, target)) as u32;
        if mask != 0 {
            return Some(pos + mask.trailing_zeros() as usize);
        }
        pos += 32;
    }
    None
}

#[cfg(windows)]
fn find_zero_loop2_sites(code: &[u8]) -> Vec<ClzeroLoop2Site> {
    let mut sites = Vec::new();
    if code.len() < 15 {
        return sites;
    }
    let use_avx2 = host_has_avx2();
    let mut search = 9usize;
    let max_fc = code.len() - 5;
    while search < max_fc {
        let Some(fc) = find_byte_from(&code[..max_fc], search, 0xFC, use_avx2) else {
            break;
        };
        let i = fc - 9;
        if code[fc - 2] == 0x0F
            && code[fc - 1] == 0x01
            && let Some((mov_add, cmp, ptr_reg, limit_reg)) = decode_clzero_loop2(&code[i..i + 15])
        {
            sites.push(ClzeroLoop2Site {
                offset: i,
                mov_add,
                cmp,
                ptr_reg,
                limit_reg,
            });
            search = i + 15 + 9;
            continue;
        }
        search = fc + 1;
    }
    sites
}

#[cfg(windows)]
fn find_zero_loops(code: &[u8], at: usize) -> Vec<(usize, usize, u8)> {
    let mut sites = Vec::new();
    if code.len() < 12 {
        return sites;
    }
    let use_avx2 = host_has_avx2();
    let mut search = 2usize;
    let max_fc = code.len() - 9;
    while search < max_fc {
        let Some(fc) = find_byte_from(&code[..max_fc], search, 0xFC, use_avx2) else {
            break;
        };
        let i = fc - 2;
        if code[i] == 0x0F && code[i + 1] == 0x01 {
            if i > 0 && code[i - 1] == 0x67 {
                search = i + 5;
                continue;
            }
            let end = (i + WINDOW).min(code.len());
            let ip = (at + i) as u64;
            let decoded = classify(&code[i..end], ip);
            if let Some(Op::ZeroLoop { limit }) = decoded.op {
                let len = (decoded.next - ip) as usize;
                if limit != 0 && limit != 4 && limit < 16 && len >= 5 && i + len <= code.len() {
                    sites.push((i, len, limit as u8));
                    search = i + len + 2;
                    continue;
                }
            }
        }
        search = fc + 1;
    }
    sites
}

#[cfg(windows)]
fn patch_zero_loop_sites(
    code: &mut [u8],
    at: usize,
    thunks: usize,
    sites: &[(usize, usize, u8)],
) -> anyhow::Result<usize> {
    for &(off, len, limit) in sites {
        let target = thunks + usize::from(limit) * ZERO_THUNK_SIZE;
        let rel = target as i64 - (at + off + 5) as i64;
        let Ok(rel) = i32::try_from(rel) else {
            anyhow::bail!("clzero thunk out of rel32 reach");
        };
        code[off] = 0xE8;
        code[off + 1..off + 5].copy_from_slice(&rel.to_le_bytes());
        fill_nops(&mut code[off + 5..off + len]);
    }
    Ok(sites.len())
}

#[cfg(windows)]
fn retain_non_overlapping_form2_sites(
    sites2: &mut Vec<ClzeroLoop2Site>,
    sites1: &[(usize, usize, u8)],
) {
    if sites1.is_empty() || sites2.is_empty() {
        return;
    }
    let sorted1 = sites1.windows(2).all(|w| w[0].0 <= w[1].0);
    let sorted2 = sites2.windows(2).all(|w| w[0].offset <= w[1].offset);
    if sorted1 && sorted2 {
        let mut i1 = 0usize;
        sites2.retain(|s2| {
            let s2_end = s2.offset + 15;
            while i1 < sites1.len() && sites1[i1].0 + sites1[i1].1 <= s2.offset {
                i1 += 1;
            }
            !(i1 < sites1.len() && sites1[i1].0 < s2_end)
        });
    } else {
        sites2.retain(|s2| {
            let s2_end = s2.offset + 15;
            !sites1
                .iter()
                .any(|&(s1_off, s1_len, _)| s2.offset < s1_off + s1_len && s1_off < s2_end)
        });
    }
}

/// On hosts without native `CLZERO`, rewrites every `clzero` zeroing loop
/// (both Form 1 and 15-byte Form 2) in executable sections of the freshly
/// mapped image into a `call` to a native register-preserving zeroing thunk,
/// eliminating `#UD` VEH traps.
///
/// # Safety
/// `base` is the mapped image described by `info`, and no title code is
/// running in it yet.
#[cfg(windows)]
pub(crate) unsafe fn patch_clzero_loops(
    base: usize,
    info: &victory_pe::ImageInfo,
) -> anyhow::Result<usize> {
    if host_has_clzero() {
        return Ok(0);
    }
    maybe_start_clzero_stats_reporter();
    if !clzero_patch_enabled() {
        return Ok(0);
    }
    let mut section_sites: Vec<(usize, usize, Vec<(usize, usize, u8)>, Vec<ClzeroLoop2Site>)> =
        Vec::new();
    let mut has_form1 = false;
    let mut form2_variants: Vec<([u8; 7], [u8; 3], u8, u8)> = Vec::new();
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        let len = section
            .virtual_size
            .min(info.size_of_image.saturating_sub(section.rva)) as usize;
        if len < 12 {
            continue;
        }
        // SAFETY: executable section of the mapped image, no title code runs yet.
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let sites1 = find_zero_loops(code, start);
        let mut sites2 = find_zero_loop2_sites(code);
        retain_non_overlapping_form2_sites(&mut sites2, &sites1);
        if !sites1.is_empty() {
            has_form1 = true;
        }
        for s in &sites2 {
            let key = (s.mov_add, s.cmp, s.ptr_reg, s.limit_reg);
            if !form2_variants.contains(&key) {
                form2_variants.push(key);
            }
        }
        if !sites1.is_empty() || !sites2.is_empty() {
            section_sites.push((start, len, sites1, sites2));
        }
    }
    if section_sites.is_empty() {
        return Ok(0);
    }
    let with_stats = clzero_stats_enabled();
    let form1_thunks = if has_form1 {
        let block_len = if with_stats { 8192 } else { 4096 };
        let block = crate::tls::near_block(base, info.size_of_image as usize, block_len)?;
        let thunks = emit_zero_thunks(block, with_stats)?;
        if with_stats {
            THUNK_STATS_PAGES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(thunks + THUNK_STATS_PAGE_OFFSET);
        }
        Some(thunks)
    } else {
        None
    };

    // Emit one deduplicated executable thunk per distinct Form-2 register pair.
    let form2_thunks = if !form2_variants.is_empty() {
        let form2_bytes: Vec<Vec<u8>> = form2_variants
            .iter()
            .map(|&(mov_add, cmp, ptr_reg, limit_reg)| {
                build_zero_loop2_thunk(mov_add, cmp, ptr_reg, limit_reg)
            })
            .collect();
        let needed: usize = form2_bytes
            .iter()
            .map(|b| b.len().next_multiple_of(16))
            .sum();
        let alloc_len = needed.max(4096).next_multiple_of(4096);
        let block = crate::tls::near_block(base, info.size_of_image as usize, alloc_len)?;
        // SAFETY: freshly allocated private block of `alloc_len` bytes.
        let addrs = unsafe {
            std::ptr::write_bytes(block, 0xCC, alloc_len);
            let mut cursor = 0usize;
            let mut addrs = Vec::with_capacity(form2_bytes.len());
            for code in &form2_bytes {
                std::ptr::copy_nonoverlapping(code.as_ptr(), block.add(cursor), code.len());
                addrs.push(block as usize + cursor);
                cursor += code.len().next_multiple_of(16);
            }
            let mut old = 0u32;
            if VirtualProtect(block as _, alloc_len, PAGE_EXECUTE_READ, &mut old) == 0 {
                anyhow::bail!(
                    "VirtualProtect(clzero form2 thunks) failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            FlushInstructionCache(GetCurrentProcess(), block as _, alloc_len);
            addrs
        };
        Some(addrs)
    } else {
        None
    };

    let mut patched_form1 = 0usize;
    let mut patched_form2 = 0usize;
    for (start, len, sites1, sites2) in section_sites {
        let mut old = 0;
        // SAFETY: executable section of the mapped image, no title code runs yet.
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            anyhow::bail!(
                "VirtualProtect(clzero code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: made writable above for the duration of patching.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        let res1 = if let Some(thunks) = form1_thunks {
            patch_zero_loop_sites(code, start, thunks, &sites1)
        } else {
            Ok(0)
        };
        let res2 = if let Some(addrs) = &form2_thunks {
            patch_zero_loop2_sites(code, start, &form2_variants, addrs, &sites2)
        } else {
            Ok(0)
        };
        // SAFETY: restore original protection and flush icache.
        unsafe {
            VirtualProtect(start as _, len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), start as _, len);
        }
        patched_form1 += res1?;
        patched_form2 += res2?;
    }
    let patched = patched_form1 + patched_form2;
    tracing::info!(
        patched,
        form1 = patched_form1,
        form2 = patched_form2,
        stats = with_stats,
        "clzero: patched zeroing loops into native thunks"
    );
    Ok(patched)
}

#[cfg(windows)]
fn patch_zero_loop2_sites(
    code: &mut [u8],
    at: usize,
    variants: &[([u8; 7], [u8; 3], u8, u8)],
    addrs: &[usize],
    sites: &[ClzeroLoop2Site],
) -> anyhow::Result<usize> {
    for site in sites {
        let key = (site.mov_add, site.cmp, site.ptr_reg, site.limit_reg);
        let idx = variants
            .iter()
            .position(|v| *v == key)
            .expect("form2 variant registered");
        let target = addrs[idx];
        let rel = target as i64 - (at + site.offset + 5) as i64;
        let Ok(rel) = i32::try_from(rel) else {
            anyhow::bail!("clzero form2 thunk out of rel32 reach");
        };
        code[site.offset] = 0xE8;
        code[site.offset + 1..site.offset + 5].copy_from_slice(&rel.to_le_bytes());
        fill_nops(&mut code[site.offset + 5..site.offset + 15]);
    }
    Ok(sites.len())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaticInsnPatch {
    /// Replace `len` bytes at `offset` with canonical multi-byte NOPs (`clwb` / `monitorx`).
    Nop { offset: usize, len: usize },
    /// Replace 3-byte `mwaitx` (`0F 01 FB`) at `offset` with `pause; nop` (`F3 90 90`).
    Pause3 { offset: usize },
}

/// Conservatively scans a single `.pdata` function for `clwb`, `monitorx`, and
/// `mwaitx` instructions. If any instruction in the function fails `iced-x86`
/// decoding (e.g. inline jump-table data), returns empty rather than risking a
/// false positive.
fn find_clwb_monitorx_sites(
    code: &[u8],
    patch_clwb: bool,
    patch_monitorx: bool,
) -> Vec<StaticInsnPatch> {
    if (!patch_clwb && !patch_monitorx) || code.len() < 3 {
        return Vec::new();
    }
    // Fast pre-filter: all target opcodes contain `0x0F` followed by `0x01` or `0xAE`.
    if !code
        .windows(2)
        .any(|w| w[0] == 0x0F && (w[1] == 0x01 || w[1] == 0xAE))
    {
        return Vec::new();
    }
    let mut sites = Vec::new();
    let mut dec = Decoder::new(64, code, DecoderOptions::NONE);
    while dec.can_decode() {
        let insn = dec.decode();
        if insn.is_invalid() {
            return Vec::new();
        }
        let off = insn.ip() as usize;
        let len = insn.len();
        match insn.code() {
            Code::Clwb_m8 if patch_clwb && insn.op0_kind() == OpKind::Memory => {
                sites.push(StaticInsnPatch::Nop { offset: off, len });
            }
            Code::Monitorxq | Code::Monitorxd if patch_monitorx && len <= 4 => {
                sites.push(StaticInsnPatch::Nop { offset: off, len });
            }
            Code::Mwaitx if patch_monitorx && len == 3 => {
                sites.push(StaticInsnPatch::Pause3 { offset: off });
            }
            _ => {}
        }
    }
    sites
}

/// On hosts without native `CLWB` or `MONITORX`/`MWAITX`, statically patches
/// those instructions across `.pdata` functions in executable sections of the
/// freshly mapped image, eliminating `#UD` VEH exceptions.
///
/// # Safety
/// `base` is the mapped image described by `info`, and no title code is
/// running in it yet.
#[cfg(windows)]
pub(crate) unsafe fn patch_clwb_and_monitorx(
    base: usize,
    info: &victory_pe::ImageInfo,
) -> anyhow::Result<usize> {
    let patch_clwb = !host_has_clwb();
    let patch_monitorx = !host_has_monitorx();
    if (!patch_clwb && !patch_monitorx) || !patch_console_insns_enabled() {
        return Ok(0);
    }
    let image_len = info.size_of_image as usize;
    // SAFETY: `base` is a mapped PE32+ image of `image_len` bytes.
    let functions = unsafe { crate::relocate::pdata_functions(base, image_len) };
    if functions.is_empty() {
        return Ok(0);
    }
    let exec_ranges: Vec<(usize, usize)> = info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
        .filter_map(|s| {
            let start = s.rva as usize;
            let len = s.virtual_size.min(s.file_size) as usize;
            let end = start.checked_add(len)?.min(image_len);
            (start < end).then_some((start, end))
        })
        .collect();
    if exec_ranges.is_empty() {
        return Ok(0);
    }

    let mut per_section: Vec<(usize, usize, Vec<(usize, StaticInsnPatch)>)> = exec_ranges
        .iter()
        .map(|&(s, e)| (base + s, e - s, Vec::new()))
        .collect();
    for (begin, end) in functions {
        let Some(sec_idx) = exec_ranges.iter().position(|&(s, e)| begin >= s && end <= e) else {
            continue;
        };
        let fn_start = base + begin;
        // SAFETY: `[fn_start .. fn_start + (end - begin)]` lies inside the mapped executable section.
        let code = unsafe { std::slice::from_raw_parts(fn_start as *const u8, end - begin) };
        let found = find_clwb_monitorx_sites(code, patch_clwb, patch_monitorx);
        if !found.is_empty() {
            let sec_rva = exec_ranges[sec_idx].0;
            let base_off = begin - sec_rva;
            for site in found {
                per_section[sec_idx].2.push((base_off, site));
            }
        }
    }

    let mut nops = 0usize;
    let mut pauses = 0usize;
    for (start, len, patches) in per_section {
        if patches.is_empty() {
            continue;
        }
        let mut old = 0u32;
        // SAFETY: executable section of the mapped image; single-threaded before execution.
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            anyhow::bail!(
                "VirtualProtect(console_insn static) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: made RWX above for patching.
        let sec_bytes = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        for (fn_off, site) in patches {
            match site {
                StaticInsnPatch::Nop { offset, len: n } => {
                    fill_nops(&mut sec_bytes[fn_off + offset..fn_off + offset + n]);
                    nops += 1;
                }
                StaticInsnPatch::Pause3 { offset } => {
                    sec_bytes[fn_off + offset..fn_off + offset + 3]
                        .copy_from_slice(&[0xF3, 0x90, 0x90]);
                    pauses += 1;
                }
            }
        }
        // SAFETY: restore original protection and flush instruction cache.
        unsafe {
            VirtualProtect(start as _, len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), start as _, len);
        }
    }
    let total = nops + pauses;
    if total > 0 {
        tracing::info!(
            patched = total,
            nops,
            pauses,
            clwb = patch_clwb,
            monitorx = patch_monitorx,
            "console_insn: statically patched missing clwb/monitorx/mwaitx across .pdata functions"
        );
    }
    Ok(total)
}

#[cfg(all(test, windows))]
mod clzero_patch_tests {
    use super::*;

    #[test]
    fn clzero_writes_private_copy_without_zeroing_the_shared_view() {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_COPY, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile,
        };

        // SAFETY: one anonymous page, with a shared view and a private copy.
        // Initialize the backing before the first access to the private view.
        let (shared, copy) = unsafe {
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, 4096, std::ptr::null(),
            );
            assert!(!handle.is_null());
            let shared = MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, 4096);
            assert!(!shared.Value.is_null());
            shared.Value.cast::<u8>().write_bytes(0xa5, 128);
            let copy = MapViewOfFile(handle, FILE_MAP_COPY, 0, 0, 4096);
            CloseHandle(handle);
            assert!(!copy.Value.is_null());
            (shared, copy)
        };
        #[repr(align(64))]
        struct CodeBytes([u8; 64]);
        let mut code = CodeBytes([0xcc; 64]);
        code.0[..3].copy_from_slice(&[0x0f, 0x01, 0xfc]);
        // SAFETY: the context is plain data. Both views and the entire
        // instruction window remain live until after the emulated write.
        let (result, private, original) = unsafe {
            let mut ctx: CONTEXT = std::mem::zeroed();
            ctx.Rip = code.0.as_ptr() as u64;
            ctx.Rax = copy.Value as u64 + 17;
            let result = emulate(&mut ctx);
            let private = copy.Value.cast::<[u8; 128]>().read();
            let original = shared.Value.cast::<[u8; 128]>().read();
            UnmapViewOfFile(copy);
            UnmapViewOfFile(shared);
            (result, private, original)
        };
        assert_eq!(result, -1);
        assert_eq!(private[..64], [0; 64]);
        assert_eq!(private[64..], [0xa5; 64]);
        assert_eq!(original, [0xa5; 128]);
    }

    #[test]
    fn zero_loop_thunks_decode_cleanly_for_all_limit_regs() {
        for with_stats in [false, true] {
            let stats_off = with_stats.then_some(THUNK_STATS_PAGE_OFFSET);
            for reg in 1..16u8 {
                if reg == 4 {
                    continue;
                }
                let thunk_offset = usize::from(reg) * ZERO_THUNK_SIZE;
                let bytes = build_zero_loop_thunk(reg, thunk_offset, stats_off);
                assert!(bytes.len() <= ZERO_THUNK_SIZE);
                if with_stats {
                    let base_ip = 0x10_0000u64;
                    let mut dec = Decoder::with_ip(
                        64,
                        &bytes,
                        base_ip + thunk_offset as u64,
                        DecoderOptions::NONE,
                    );
                    let mut inc_targets = Vec::new();
                    while dec.can_decode() {
                        let ins = dec.decode();
                        assert_ne!(dec.last_error(), DecoderError::InvalidInstruction);
                        if ins.code() == Code::Inc_rm64 && ins.has_lock_prefix() {
                            inc_targets.push(ins.ip_rel_memory_address() - base_ip);
                        }
                    }
                    assert_eq!(
                        inc_targets,
                        vec![
                            (THUNK_STATS_PAGE_OFFSET + THUNK_ALIGNED_HITS_OFFSET) as u64,
                            (THUNK_STATS_PAGE_OFFSET + THUNK_UNALIGNED_FALLBACKS_OFFSET) as u64,
                        ],
                        "reg={reg} stats counter targets"
                    );
                }
                assert!(
                    !bytes.windows(3).any(|w| w == [0x0F, 0x01, 0xFC]),
                    "reg={reg} thunk must not contain raw clzero opcode (no #UD trap on unaligned entry)"
                );
            }
        }
    }

    #[test]
    fn find_and_patch_zero_loops_rewrites_matching_site_and_skips_clzerod() {
        let loop_bytes: [u8; 12] = [
            0x0F, 0x01, 0xFC,
            0x48, 0x83, 0xC0, 0x40,
            0x48, 0x39, 0xD0,
            0x72, 0xF4,
        ];
        let mut buf = vec![0x90u8; 64];
        buf[4] = 0x67;
        buf[5..17].copy_from_slice(&loop_bytes);
        buf[24..36].copy_from_slice(&loop_bytes);

        let at = 0x0000_7FF6_8000_0000usize;
        let thunks = 0x0000_7FF6_8010_0000usize;
        let sites = find_zero_loops(&buf, at);
        assert_eq!(sites, vec![(24, 12, 2)]);

        let count = patch_zero_loop_sites(&mut buf, at, thunks, &sites).unwrap();
        assert_eq!(count, 1);
        assert_eq!(buf[24], 0xE8);
        let expected_rel = (thunks + 2 * ZERO_THUNK_SIZE) as i64 - (at + 24 + 5) as i64;
        assert_eq!(&buf[25..29], &i32::try_from(expected_rel).unwrap().to_le_bytes());
        assert_eq!(&buf[29..36], &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(&buf[5..17], &loop_bytes);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn native_zero_thunk_executes_and_zeroes_aligned_range_preserving_regs() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };
        let page = unsafe {
            VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        } as *mut u8;
        assert!(!page.is_null());
        let base = emit_zero_thunks(page, false).unwrap();
        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 7]);
        let mut buf = AlignedBuf([0xA5; 64 * 7]);
        let start = buf.0.as_mut_ptr().wrapping_add(64) as u64;
        let limit = buf.0.as_mut_ptr().wrapping_add(64 * 6) as u64;
        let thunk_addr = base + 2 * ZERO_THUNK_SIZE;
        let end_rax: u64;
        let out_rdx: u64;
        let out_r8: u64;
        let zf_set: u8;
        unsafe {
            std::arch::asm!(
                "call {thunk}",
                "sete cl",
                thunk = in(reg) thunk_addr,
                inout("rax") start => end_rax,
                inout("rdx") limit => out_rdx,
                inout("r8") 0x1234_5678_9ABC_DEF0u64 => out_r8,
                out("cl") zf_set,
            );
        }
        assert_eq!(end_rax, limit);
        assert_eq!(out_rdx, limit);
        assert_eq!(out_r8, 0x1234_5678_9ABC_DEF0);
        assert_eq!(zf_set, 1, "final cmp rax, rdx should set ZF when equal");
        assert!(buf.0[..64].iter().all(|&b| b == 0xA5));
        assert!(buf.0[64..64 * 6].iter().all(|&b| b == 0));
        assert!(buf.0[64 * 6..].iter().all(|&b| b == 0xA5));
        unsafe { VirtualFree(page as _, 0, MEM_RELEASE) };
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn unaligned_thunk_executes_natively_without_clzero_trap() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };
        let page = unsafe {
            VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        } as *mut u8;
        assert!(!page.is_null());
        let base = emit_zero_thunks(page, false).unwrap();

        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 6]);
        let mut buf = AlignedBuf([0x5A; 64 * 6]);

        let thunk_rdx = base + 2 * ZERO_THUNK_SIZE;
        // SAFETY: `emit_zero_thunks` populated 16 `ZERO_THUNK_SIZE` slots inside `page`.
        let thunk_bytes = unsafe { std::slice::from_raw_parts(thunk_rdx as *const u8, ZERO_THUNK_SIZE) };
        assert!(!thunk_bytes.windows(3).any(|w| w == [0x0F, 0x01, 0xFC]));

        for &(off, align_limit) in &[(1usize, false), (7, true), (63, false)] {
            buf.0.fill(0x5A);
            let start_u = buf.0.as_mut_ptr().wrapping_add(64 + off) as u64;
            let limit_u = if align_limit {
                buf.0.as_mut_ptr().wrapping_add(64 * 3) as u64
            } else {
                buf.0.as_mut_ptr().wrapping_add(64 * 3 + off) as u64
            };
            let end_rax: u64;
            let out_rdx: u64;
            let out_rcx: u64;
            let zf_set: u8;
            let cf_set: u8;
            // SAFETY: `thunk_rdx` is an executable thunk emitted by `emit_zero_thunks`
            // and `[start_u & !63, limit_u)` stays within `buf.0`.
            unsafe {
                std::arch::asm!(
                    "call {thunk}",
                    "sete r10b",
                    "setb r11b",
                    thunk = in(reg) thunk_rdx,
                    inout("rax") start_u => end_rax,
                    inout("rdx") limit_u => out_rdx,
                    inout("rcx") 0xCAFE_BABE_1234_5678u64 => out_rcx,
                    out("r10b") zf_set,
                    out("r11b") cf_set,
                );
            }
            let expected_rax = buf.0.as_mut_ptr().wrapping_add(64 * 3 + off) as u64;
            assert_eq!(end_rax, expected_rax);
            assert_eq!(out_rdx, limit_u);
            assert_eq!(out_rcx, 0xCAFE_BABE_1234_5678, "scratch register preserved");
            assert_eq!(cf_set, 0);
            assert_eq!(zf_set != 0, !align_limit);
            assert!(buf.0[..64].iter().all(|&b| b == 0x5A));
            assert!(buf.0[64..64 * 3].iter().all(|&b| b == 0));
            assert!(buf.0[64 * 3..].iter().all(|&b| b == 0x5A));
        }
        unsafe { VirtualFree(page as _, 0, MEM_RELEASE) };
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn form2_clzero_loop_is_found_patched_and_executes_natively() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };

        // Form-2 loop: mov rax, r8; add r8, 0x40; clzero; cmp r8, r9; jb -15
        const LOOP2: [u8; 15] = [
            0x4C, 0x89, 0xC0,
            0x49, 0x83, 0xC0, 0x40,
            0x0F, 0x01, 0xFC,
            0x4D, 0x39, 0xC8,
            0x72, 0xF1,
        ];
        // Wrapper function: mov r8, rcx; mov r9, rdx; <LOOP2>; ret
        let mut func = vec![0x49, 0x89, 0xC8, 0x49, 0x89, 0xD1];
        let loop_off = func.len();
        func.extend_from_slice(&LOOP2);
        func.push(0xC3);

        let sites = find_zero_loop2_sites(&func);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].offset, loop_off);
        assert_eq!((sites[0].ptr_reg, sites[0].limit_reg), (8, 9));
        // Ensure non-matching bytes (wrong jb disp) are ignored.
        let mut bad = LOOP2;
        bad[14] = 0xF4;
        assert!(find_zero_loop2_sites(&bad).is_empty());

        let thunk_bytes = build_zero_loop2_thunk(
            sites[0].mov_add,
            sites[0].cmp,
            sites[0].ptr_reg,
            sites[0].limit_reg,
        );
        // Verify every instruction in the thunk decodes cleanly.
        let mut dec = Decoder::with_ip(64, &thunk_bytes, 0x10_0000, DecoderOptions::NONE);
        while dec.can_decode() {
            let _ = dec.decode();
            assert_ne!(dec.last_error(), DecoderError::InvalidInstruction);
        }

        // Allocate one executable page containing both the function and the thunk.
        // SAFETY: one anonymous page allocated, patched, executed, and freed within this test.
        let page = unsafe {
            let p = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
                as *mut u8;
            assert!(!p.is_null());
            let thunk_off = 0x100usize;
            std::ptr::copy_nonoverlapping(func.as_ptr(), p, func.len());
            std::ptr::copy_nonoverlapping(thunk_bytes.as_ptr(), p.add(thunk_off), thunk_bytes.len());
            let variants = [(sites[0].mov_add, sites[0].cmp, sites[0].ptr_reg, sites[0].limit_reg)];
            let addrs = [p as usize + thunk_off];
            let slice = std::slice::from_raw_parts_mut(p, func.len());
            let patched = patch_zero_loop2_sites(slice, p as usize, &variants, &addrs, &sites).unwrap();
            assert_eq!(patched, 1);
            assert_eq!(slice[loop_off], 0xE8);
            let mut old = 0u32;
            assert_ne!(VirtualProtect(p as _, 4096, PAGE_EXECUTE_READ, &mut old), 0);
            FlushInstructionCache(GetCurrentProcess(), p as _, 4096);
            p as usize
        };

        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 5]);
        let mut buf = AlignedBuf([0x55; 64 * 5]);
        let first = buf.0.as_mut_ptr().wrapping_add(64) as usize;
        // SAFETY: `page` holds our patched `extern "system" fn(usize, usize) -> usize`.
        let last_rax = unsafe {
            let run: extern "system" fn(usize, usize) -> usize = std::mem::transmute(page);
            run(first, first + 128)
        };
        // Form 2 leaves rax = last line zeroed (`first + 64`) when looping over `[first, first+128)`.
        assert_eq!(last_rax, first + 64);
        assert!(buf.0[..64].iter().all(|&b| b == 0x55));
        assert!(buf.0[64..64 * 3].iter().all(|&b| b == 0));
        assert!(buf.0[64 * 3..].iter().all(|&b| b == 0x55));

        // SAFETY: release the test page.
        unsafe { VirtualFree(page as _, 0, MEM_RELEASE) };
    }

    #[test]
    fn retain_non_overlapping_form2_sites_drops_any_form1_overlap_and_keeps_adjacent() {
        let site2 = |offset| ClzeroLoop2Site {
            offset,
            mov_add: [0x4C, 0x89, 0xC0, 0x49, 0x83, 0xC0, 0x40],
            cmp: [0x4D, 0x39, 0xC8],
            ptr_reg: 8,
            limit_reg: 9,
        };
        // Form-1 site covers [20 .. 32).
        let sites1 = vec![(20usize, 12usize, 2u8)];
        let mut sites2 = vec![
            site2(5),  // [5 .. 20): ends right at s1_off -> kept
            site2(6),  // [6 .. 21): overlaps byte 20 -> dropped
            site2(13), // [13 .. 28): shares clzero at 20 -> dropped
            site2(20), // [20 .. 35): starts at s1_off -> dropped
            site2(31), // [31 .. 46): overlaps byte 31 -> dropped
            site2(32), // [32 .. 47): starts right at s1_off + s1_len -> kept
        ];
        retain_non_overlapping_form2_sites(&mut sites2, &sites1);
        let kept: Vec<usize> = sites2.iter().map(|s| s.offset).collect();
        assert_eq!(kept, vec![5, 32]);
    }

    #[test]
    fn find_clwb_monitorx_sites_matches_valid_and_rejects_corrupt_functions() {
        // clwb [rax] (66 0F AE 30, 4 bytes); monitorx (0F 01 FA); mwaitx (0F 01 FB); ret (C3)
        let func: [u8; 11] = [0x66, 0x0F, 0xAE, 0x30, 0x0F, 0x01, 0xFA, 0x0F, 0x01, 0xFB, 0xC3];
        let both = find_clwb_monitorx_sites(&func, true, true);
        assert_eq!(
            both,
            vec![
                StaticInsnPatch::Nop { offset: 0, len: 4 },
                StaticInsnPatch::Nop { offset: 4, len: 3 },
                StaticInsnPatch::Pause3 { offset: 7 },
            ]
        );
        // Only monitorx requested -> clwb left untouched.
        let mon_only = find_clwb_monitorx_sites(&func, false, true);
        assert_eq!(
            mon_only,
            vec![
                StaticInsnPatch::Nop { offset: 4, len: 3 },
                StaticInsnPatch::Pause3 { offset: 7 },
            ]
        );
        // Truncated/invalid trailing opcode rejects the entire function conservatively.
        let corrupt: [u8; 9] = [0x66, 0x0F, 0xAE, 0x30, 0x0F, 0x01, 0xFA, 0x0F, 0xFF];
        assert!(find_clwb_monitorx_sites(&corrupt, true, true).is_empty());
    }
}

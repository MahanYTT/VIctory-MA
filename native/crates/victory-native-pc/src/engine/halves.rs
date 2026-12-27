//! The lighting's job in two halves, which two threads record at the same time (`docs/PC_SYSTEM.md`, "The lighting in two halves").
//!
//! The engine records all of a frame's light in one job: what shades it, what bounces, what mirrors, what its rays found, and at last the lights
//! themselves, some hundred steps one behind the other. On the console that is nothing. On a PC it is by far the longest job (in a drive through the
//! city 10.7 of the 11.0 ms until a frame is recorded), and however many threads there are, no frame is done before it.
//!
//! The steps lean on each other, but on the card: one has it write what the next has it read. And the card runs the jobs' lists in the frame's order,
//! whoever recorded them, and when. So the job is queued twice, once right behind the other, and the two threads that take them go through the same
//! function. The first leaves it at [`CUT`], about half way. The second goes all the way, for what the function says on it (the state of textures, the
//! targets, what the shared tables show) counts for its list too. But those [`STEPS`] in front of the cut that give the card work it leaves out: they
//! are in the first one's list.
//!
//! What steps hand on in the processor's memory was looked for in all that the job's 435 own functions store. It is two numbers: a step in front of
//! the cut counts lights, one behind it ([`ASKS`]) needs to know how many there are. Three more go the other way, from one frame to the next. All
//! of them are right if the second half waits at that step until the first is past its own ([`COUNTED`]). It hardly ever has to: the first comes there
//! sooner.
//!
//! **Off unless asked for** (24 Dec): in halves the shadows are far too dark. The same view of the city at noon has 27 to 30 of 100 pixels under a tenth
//! of white, and 9 to 11 with the job whole; why is not known. `VICTORY_PC_JOB_HALVES=1` has the job in halves, `turns` whole and in halves by turns, so
//! that one run tells the two apart. The switch is there to find the fault: until 31 January 2027, then it is mended or goes.
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*};
use std::time::{Duration, Instant};

/// The call that queues the job, and the function it is to.
const QUEUES: (usize, usize) = (0x200_E038, 0x4FF_02E0);
/// The job's function, as the engine names it: a jump to its code.
const JOB: usize = 0x15B_4AA0;
/// The steps in front of the cut that give the card work: the calls in the job's function, and the functions they are to. The last one is the cut
/// itself, the first step of the second half.
const STEPS: [(usize, usize); 83] = [
    (0x15B_4B76, 0x358_DF90), (0x15B_4B7B, 0x356_6BE0), (0x15B_4C21, 0x262_26F0), (0x15B_4C84, 0x262_4330), (0x15B_4CE7, 0x35D_4C60),
    (0x15B_4CEC, 0x33A_2280), (0x15B_4D4A, 0x262_45E0), (0x15B_4D83, 0x57_36A0), (0x15B_4D88, 0x359_B4A0), (0x15B_4D8D, 0x359_BC80),
    (0x15B_4E46, 0x326_DB40), (0x15B_4E7C, 0x337_5C50), (0x15B_4E8A, 0xFE_46E0), (0x15B_4ECE, 0x337_5FD0), (0x15B_4F02, 0x1F9_0DB0),
    (0x15B_4F09, 0x35D_6320), (0x15B_4F9B, 0x110_18C0), (0x15B_5125, 0x200_A0D0), (0x15B_512A, 0x200_A2E0), (0x15B_5537, 0x25E_B040),
    (0x15B_5546, 0x203_00A0), (0x15B_554B, 0x110_2390), (0x15B_5550, 0x358_9E60), (0x15B_5555, 0x35D_93D0), (0x15B_5717, 0xAD_53A0),
    (0x15B_571C, 0x357_17F0), (0x15B_5723, 0x358_F5A0), (0x15B_5728, 0x359_8EF0), (0x15B_572D, 0x357_44E0), (0x15B_5753, 0x358_3EE0),
    (0x15B_5758, 0x357_1820), (0x15B_5790, 0x35C_C350), (0x15B_579C, 0x35C_C350), (0x15B_57D2, 0xD2_6250), (0x15B_57DE, 0x328_4A00),
    (0x15B_57E3, 0x16C_8250), (0x15B_57ED, 0x107_3360), (0x15B_57F2, 0x35D_89F0), (0x15B_5826, 0x35D_9A60), (0x15B_582D, 0x35D_8710),
    (0x15B_5846, 0x35D_8710), (0x15B_587A, 0xF6_6A80), (0x15B_587F, 0x357_64F0), (0x15B_58B8, 0x27_F8B0), (0x15B_58C2, 0x202_F8D0),
    (0x15B_58C7, 0x358_0E20), (0x15B_5951, 0x358_1760), (0x15B_5956, 0x327_9490), (0x15B_5980, 0x327_2D10), (0x15B_59AA, 0x327_30A0),
    (0x15B_59AF, 0x359_8FE0), (0x15B_59B4, 0x357_97D0), (0x15B_59B9, 0x357_C1D0), (0x15B_59F6, 0x15C_CD00), (0x15B_5A06, 0x357_A040),
    (0x15B_5A0B, 0x357_A8F0), (0x15B_5A10, 0x329_5290), (0x15B_5A48, 0x35D_80A0), (0x15B_5A7C, 0x357_A040), (0x15B_5A81, 0x357_A8F0),
    (0x15B_5A8B, 0x327_9860), (0x15B_5A95, 0x327_9D40), (0x15B_5C19, 0x357_ACB0), (0x15B_5C23, 0x357_4BF0), (0x15B_5C28, 0x357_C7E0),
    (0x15B_5C2D, 0x357_5930), (0x15B_5C32, 0x357_B990), (0x15B_5C37, 0x358_4530), (0x15B_5C6B, 0x357_CCB0), (0x15B_5C70, 0x357_DA80),
    (0x15B_5C7A, 0x358_05C0), (0x15B_5DD4, 0x358_50D0), (0x15B_5DD9, 0x358_4170), (0x15B_5E11, 0x35C_C350), (0x15B_5E1D, 0x35C_C350),
    (0x15B_5E4C, 0x358_55E0), (0x15B_5E56, 0x358_8110), (0x15B_5E5B, 0x358_86F0), (0x15B_620C, 0x25E_E950), (0x15B_6211, 0x25E_EA00),
    (0x15B_6216, 0x25E_ECD0), (0x15B_621B, 0x25E_ED00), (0x15B_62DC, 0x357_1AA0),
];
const CUT: usize = STEPS.len() - 1;
/// The first step behind the one that counts, and behind the one that reads what the second half changes for the next frame.
const COUNTED: usize = 38;
/// The step behind the cut that needs what was counted.
const ASKS: (usize, usize) = (0x15B_64FF, 0x142_80C0);
/// Where the job's function puts back what it changed for its thread, and returns. It needs nothing for that but its place on the stack.
const ENDS: usize = 0x15B_6D84;

/// In the engine's record of a job: its function, and a number that the function is given beside its phase. The lighting's makes nothing of it.
const FUNCTION: usize = 8;
const NUMBER: usize = 0x18;

/// Which half of which pair a job is; nought: it is whole. The engine hands this on as the job's number.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Half(u32);

impl Half {
    const WHOLE: Half = Half(0);

    /// One of a pair, which are counted from 1 on.
    fn new(pair: u32, second: bool) -> Half {
        Half(pair << 1 | u32::from(second))
    }

    fn pair(self) -> u32 {
        self.0 >> 1
    }

    fn second(self) -> bool {
        self != Half::WHOLE && self.0 & 1 != 0
    }

    fn told(self) -> &'static AtomicU32 {
        &TOLD[self.pair() as usize % TOLD.len()]
    }

    /// Until the first half of the pair is past what it counts.
    fn waits(self) {
        let there = || self.told().load(Acquire) == self.pair();
        if there() {
            return;
        }
        let since = Instant::now();
        let mut looks = 0u32;
        while !there() {
            looks += 1;
            match looks {
                0..64 => (0..32).for_each(|_| std::hint::spin_loop()),
                64..256 => std::thread::yield_now(),
                // (This thread may stand above the one it waits for.)
                _ => std::thread::sleep(Duration::from_micros(100)),
            }
            if since.elapsed() > Duration::from_secs(5) {
                tracing::error!("the engine: the lighting's first half did not come to its count; the second goes on with the last frame's");
                break;
            }
        }
        WAITED[0].fetch_add(1, Relaxed);
        WAITED[1].fetch_add(since.elapsed().as_micros() as u32, Relaxed);
    }
}

/// The pairs whose first half is past what it counts, each at its number's place. (A frame has one or two of them.)
static TOLD: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];
static PAIRS: AtomicU32 = AtomicU32::new(0);
/// How often a second half had to wait, and how long (microseconds), since somebody asked.
static WAITED: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

/// Where the program is, once the job's calls are ours.
static BASE: AtomicUsize = AtomicUsize::new(0);
/// Whether the job is queued in halves now, and whether that changes with every stretch.
static ON: AtomicBool = AtomicBool::new(false);
static TURNS: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// What the calling thread records now.
    static HALF: Cell<Half> = const { Cell::new(Half::WHOLE) };
}

/// What `VICTORY_PC_JOB_HALVES` asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Asked {
    Whole,
    Halves,
    Turns,
}

impl Asked {
    fn of(value: Option<&str>) -> Asked {
        match value.map(str::trim) {
            None | Some("" | "0") => Asked::Whole,
            Some("1") => Asked::Halves,
            Some("turns") => Asked::Turns,
            Some(other) => {
                tracing::warn!("the engine: VICTORY_PC_JOB_HALVES={other} says nothing: 0, 1 or turns");
                Asked::Whole
            }
        }
    }
}

/// From the next frame on the job is recorded in halves, or whole. (In halves only if the job's calls are ours: the program was started so.)
pub(crate) fn choose(on: bool) {
    if on && BASE.load(Acquire) == 0 {
        tracing::warn!("the engine: the lighting stays whole: halves need a start with VICTORY_PC_JOB_HALVES=1");
    }
    ON.store(on && BASE.load(Acquire) != 0, Relaxed);
}

/// The log has a line about the frames since the last time.
pub(super) fn stretch_ends() {
    if TURNS.load(Relaxed) {
        choose(!ON.load(Relaxed));
    }
}

/// How it went since the last time, for that line; nothing if the job is whole.
pub(super) fn line() -> Option<String> {
    let [times, long] = [0, 1].map(|k| WAITED[k].swap(0, Relaxed));
    ON.load(Relaxed).then(|| match times {
        0 => "the lighting in halves".into(),
        _ => format!("the lighting in halves, the second waited {times} times, {:.1} ms in all", f64::from(long) / 1000.0),
    })
}

/// # Safety
/// `record` is what the engine queues a job with.
unsafe fn of(record: usize) -> Half {
    let base = BASE.load(Acquire);
    // SAFETY: the caller's.
    unsafe {
        match ((record + FUNCTION) as *const usize).read() {
            job if base != 0 && job == base + JOB => Half(((record + NUMBER) as *const u32).read()),
            _ => Half::WHOLE,
        }
    }
}

/// Whether a job is the second half of the lighting (`Some(true)`), the first (`Some(false)`), or neither.
///
/// # Safety
/// `record` is what the engine queues a job with.
pub(super) unsafe fn which(record: usize) -> Option<bool> {
    // SAFETY: the caller's.
    let half = unsafe { of(record) };
    (half != Half::WHOLE).then(|| half.second())
}

/// The calling thread records a job from now on, until it says [`ends`].
///
/// # Safety
/// `record` is what the engine queues a job with.
pub(super) unsafe fn begins(record: usize) {
    // SAFETY: the caller's.
    HALF.set(unsafe { of(record) });
}

pub(super) fn ends() {
    HALF.set(Half::WHOLE);
}

/// In place of the engine's call that queues the job: `(phase, kind, function, number, whether it waits for no view)`.
extern "system" fn queued(phase: usize, kind: u32, job: usize, number: u32, viewless: u8) {
    // SAFETY: the function the call was to, with its arguments.
    let queue = unsafe { std::mem::transmute::<usize, extern "system" fn(usize, u32, usize, u32, u8)>(BASE.load(Acquire) + QUEUES.1) };
    if !ON.load(Relaxed) {
        return queue(phase, kind, job, number, viewless);
    }
    let pair = PAIRS.fetch_add(1, Relaxed) % (u32::MAX / 2) + 1;
    for second in [false, true] {
        queue(phase, kind, job, Half::new(pair, second).0, viewless);
    }
}

/// In place of the calls of [`STEPS`]: r11 has the step's number. Whatever the step is given it gets.
#[unsafe(naked)]
extern "system" fn a_step() {
    core::arch::naked_asm!(
        "sub rsp, 0x88",
        "mov [rsp + 0x20], rcx",
        "mov [rsp + 0x28], rdx",
        "mov [rsp + 0x30], r8",
        "mov [rsp + 0x38], r9",
        "movups [rsp + 0x40], xmm0",
        "movups [rsp + 0x50], xmm1",
        "movups [rsp + 0x60], xmm2",
        "movups [rsp + 0x70], xmm3",
        "mov ecx, r11d",
        "lea rdx, [rsp + 0x88]",
        "call {goes}",
        "mov rcx, [rsp + 0x20]",
        "mov rdx, [rsp + 0x28]",
        "mov r8, [rsp + 0x30]",
        "mov r9, [rsp + 0x38]",
        "movups xmm0, [rsp + 0x40]",
        "movups xmm1, [rsp + 0x50]",
        "movups xmm2, [rsp + 0x60]",
        "movups xmm3, [rsp + 0x70]",
        "add rsp, 0x88",
        "jmp rax",
        goes = sym goes,
    )
}

#[unsafe(naked)]
extern "system" fn nothing() {
    core::arch::naked_asm!("ret")
}

/// Where the call of a step leads on the calling thread. `back`: where it returns to.
extern "system" fn goes(step: usize, back: *mut usize) -> usize {
    let (base, half) = (BASE.load(Acquire), HALF.get());
    if half.second() {
        if step < CUT {
            return nothing as *const () as usize;
        }
    } else if half != Half::WHOLE {
        if step >= COUNTED {
            half.told().store(half.pair(), Release);
        }
        if step == CUT {
            // SAFETY: the call's own return address, on this thread's stack. The function goes on where it ends, with the stack as it is at every call.
            unsafe { back.write(base + ENDS) };
            return nothing as *const () as usize;
        }
    }
    base + STEPS[step].1
}

/// In place of the call of the step that needs what was counted.
extern "system" fn asks() {
    let half = HALF.get();
    if half.second() {
        half.waits();
    }
    // SAFETY: the function the call was to, which takes nothing.
    unsafe { std::mem::transmute::<usize, extern "system" fn()>(BASE.load(Acquire) + ASKS.1)() }
}

/// The bytes of a call from one place in the program to another.
fn call((from, to): (usize, usize)) -> [u8; 5] {
    let mut bytes = [0xE8; 5];
    bytes[1..].copy_from_slice(&(to as i32 - (from as i32 + 5)).to_le_bytes());
    bytes
}

/// # Safety
/// See [`super::install`].
unsafe fn put(base: usize) -> Result<(), String> {
    let not = |rva: usize, e: victory_loader::DetourError| format!("the engine: the lighting's job in halves at +{rva:#x}: {e}");
    BASE.store(base, Release);
    for (k, step) in STEPS.iter().enumerate() {
        // mov r11d, k; mov rax, a_step; jmp rax
        let mut stub = vec![0x41, 0xBB];
        stub.extend((k as u32).to_le_bytes());
        stub.extend([0x48, 0xB8]);
        stub.extend((a_step as *const () as u64).to_le_bytes());
        stub.extend([0xFF, 0xE0]);
        // SAFETY: by contract; the bytes are compared. What is called gets the arguments, and keeps what a function keeps.
        unsafe { victory_loader::call_stub(base + step.0, &call(*step), &stub) }.map_err(|e| not(step.0, e))?;
    }
    for (place, ours) in [(QUEUES, queued as *const () as usize), (ASKS, asks as *const () as usize)] {
        // SAFETY: as above.
        unsafe { victory_loader::call_site(base + place.0, &call(place), ours) }.map_err(|e| not(place.0, e))?;
    }
    Ok(())
}

/// # Safety
/// See [`super::install`].
pub(super) unsafe fn install(base: usize) -> Result<(), String> {
    match Asked::of(std::env::var("VICTORY_PC_JOB_HALVES").ok().as_deref()) {
        Asked::Whole => {
            tracing::info!("the engine: the lighting's job stays whole");
            return Ok(());
        }
        Asked::Halves => {}
        Asked::Turns => TURNS.store(true, Relaxed),
    }
    // SAFETY: by contract.
    unsafe { put(base)? };
    choose(true);
    tracing::info!("the engine: two threads record the lighting{}", if TURNS.load(Relaxed) { ", and one, by turns" } else { "" });
    Ok(())
}

#[cfg(test)]
#[path = "halves_tests.rs"]
mod tests;

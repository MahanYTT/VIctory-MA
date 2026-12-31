//! Reads of the title's script interpreter through nothing, answered with 0
//! (retail Series X|S 1.0.2.1).
//!
//! Why: the interpreter takes values through addresses its scripts hold and
//! does not look whether there is anything behind them. A script that starts
//! while a save or a mission loads can hold the address of something that is
//! not there yet, or no longer, and on a PC the threads that make and free
//! those things keep other times than on the console. The read then ended the
//! session, most often as a mission began.
//!
//! [`READS`] are the interpreter's loads whose value goes onto the script's
//! stack and nowhere else, so nothing of the engine's own goes on with the 0;
//! a few compare an index with a list's length, and with a length of 0 the
//! interpreter takes its own way for "no such entry". Each was read again in
//! the image before it was listed. What the interpreter writes or calls
//! through nothing stays a crash: there is no answer for it.
//!
//! As with [`crate::title_faults`], which this belongs to (`VICTORY_TITLE_FAULTS`
//! and its skip list, name `scriptread`), nothing runs before the fault, and it
//! is only taken for one when the address lies where Windows maps nothing, at a
//! listed instruction that decodes to the kind of read expected there.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, OpKind, Register};
use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};

use crate::crash::diagnostic_read;

/// Windows maps nothing in the first 64 KiB of a process.
const NOTHING_BELOW: usize = 0x1_0000;

/// The interpreter's reads, in order.
static READS: [usize; 49] = [
    0x3de_27ee, 0x3de_2963, 0x3de_298c, 0x3de_29d2, 0x3de_2b48, 0x3de_2b7b, 0x3de_2c30,
    0x3de_2dd7, 0x3de_2f54, 0x3de_312e, 0x3de_3655, 0x3de_39b5, 0x3de_39f1, 0x3de_4412,
    0x3de_45c6, 0x3de_45d8, 0x3de_460a, 0x3de_475c, 0x3de_4797, 0x3de_498e, 0x3de_49a5,
    0x3de_4ad5, 0x3de_4ae7, 0x3de_4f10, 0x3de_5030, 0x3de_508d, 0x3de_527d, 0x3de_52cb,
    0x3de_531d, 0x3de_53eb, 0x3de_5401, 0x3de_5553, 0x3de_5770, 0x3de_591f, 0x3de_61cd,
    0x3de_62ca, 0x3de_64b2, 0x3de_683b, 0x3de_6899, 0x3de_6d94, 0x3de_6dc8, 0x3de_792b,
    0x3de_8a50, 0x3de_8e27, 0x3de_915c, 0x3de_916c, 0x3de_922e, 0x3de_9530, 0x3de_9724,
];

/// The known image, 0 without it or with the answers off.
static BASE: AtomicUsize = AtomicUsize::new(0);
static ANSWERED: AtomicU64 = AtomicU64::new(0);
static LAST: AtomicUsize = AtomicUsize::new(0);

/// A read as its instruction says it.
#[derive(Clone, Copy)]
struct Read {
    /// The register it loads, or compares.
    register: Register,
    compares: bool,
    length: u64,
}

impl Read {
    /// The instruction at `at`, if it loads a whole general register from
    /// memory or compares one of 32 bits with memory. No use of the heap.
    fn at(at: usize) -> Option<Read> {
        let mut code = [0u8; 15];
        if !diagnostic_read(at, &mut code) {
            return None;
        }
        let mut read = Instruction::default();
        Decoder::new(64, &code, DecoderOptions::NONE).decode_out(&mut read);
        let compares = match read.mnemonic() {
            Mnemonic::Mov | Mnemonic::Movzx | Mnemonic::Movsx => false,
            Mnemonic::Cmp => true,
            _ => return None,
        };
        let register = read.op0_register();
        let expected = read.op0_kind() == OpKind::Register
            && read.op1_kind() == OpKind::Memory
            && read.segment_prefix() == Register::None
            && (register.is_gpr32() || register.is_gpr64() && !compares);
        expected.then_some(Read { register, compares, length: read.len() as u64 })
    }
}

/// The three registers the interpreter loads its values into.
fn of(ctx: &mut CONTEXT, register: Register) -> Option<&mut u64> {
    match register.full_register() {
        Register::RAX => Some(&mut ctx.Rax),
        Register::RCX => Some(&mut ctx.Rcx),
        Register::RDX => Some(&mut ctx.Rdx),
        _ => None,
    }
}

/// Carry, parity, adjust, zero, sign and overflow: what a compare sets.
const COMPARED: u32 = 0x8d5;

/// Those flags for `number` compared with 0: nothing is borrowed and nothing
/// overflows, the rest are the number's own.
fn compared_with_zero(number: u32) -> u32 {
    let parity = u32::from((number as u8).count_ones() % 2 == 0);
    parity << 2 | u32::from(number == 0) << 6 | (number >> 31) << 7
}

/// Turns the answers on for the known image at `base` (its hash is
/// [`crate::title_faults`]'s to check); whether every place held a read.
pub(crate) fn enable(base: usize) -> bool {
    let on = base != 0 && READS.iter().all(|at| Read::at(base + at).is_some());
    BASE.store(if on { base } else { 0 }, Relaxed);
    on
}

/// For the exception handler: whether `ctx` now goes on past the read. If not,
/// nothing was changed.
pub(crate) fn recover(fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT, gets_on: impl Fn(usize) -> bool) -> bool {
    let base = BASE.load(Relaxed);
    if base == 0 {
        return false;
    }
    let Some(at) = answer(base, fault, ctx, gets_on) else {
        return false;
    };
    LAST.store(at, Relaxed);
    ANSWERED.fetch_add(1, Relaxed);
    true
}

/// The place of the read `fault` is, with `ctx` behind it. `None`, and nothing
/// changed, for any other fault.
fn answer(
    base: usize,
    fault: &EXCEPTION_RECORD,
    ctx: &mut CONTEXT,
    gets_on: impl Fn(usize) -> bool,
) -> Option<usize> {
    let through_nothing = fault.ExceptionCode == EXCEPTION_ACCESS_VIOLATION
        && fault.ExceptionFlags == 0
        && fault.NumberParameters == 2
        && fault.ExceptionInformation[0] == 0
        && fault.ExceptionInformation[1] < NOTHING_BELOW
        && fault.ExceptionAddress as usize == ctx.Rip as usize;
    let at = (ctx.Rip as usize).wrapping_sub(base);
    if !through_nothing || READS.binary_search(&at).is_err() {
        return None;
    }
    let read = Read::at(base + at)?;
    let register = of(ctx, read.register)?;
    if !gets_on(at) {
        return None;
    }
    if read.compares {
        let flags = compared_with_zero(*register as u32);
        ctx.EFlags = ctx.EFlags & !COMPARED | flags;
    } else {
        *register = 0;
    }
    ctx.Rip += read.length;
    Some(at)
}

/// How often it answered, and where last; `None` while it did not.
pub(crate) fn answered() -> Option<(u64, usize)> {
    let n = ANSWERED.load(Relaxed);
    (n != 0).then(|| (n, LAST.load(Relaxed)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };

    const FROM: usize = 0x3de_2000;
    const TO: usize = 0x3de_a000;

    /// Room for an image, of which the interpreter's pages alone are there.
    struct Image(usize);

    impl Image {
        fn with(at: usize, code: &[u8]) -> Image {
            assert!((FROM..TO).contains(&at) && at + code.len() <= TO);
            // SAFETY: address space of this test's own, given back at the drop,
            // and a copy into the pages just made there.
            unsafe {
                let base = VirtualAlloc(std::ptr::null(), TO, MEM_RESERVE, PAGE_NOACCESS) as usize;
                assert_ne!(base, 0);
                let pages = VirtualAlloc((base + FROM) as *const _, TO - FROM, MEM_COMMIT, PAGE_READWRITE);
                assert!(!pages.is_null());
                std::ptr::copy_nonoverlapping(code.as_ptr(), (base + at) as *mut u8, code.len());
                Image(base)
            }
        }
    }

    impl Drop for Image {
        fn drop(&mut self) {
            // SAFETY: made in `with`, and nothing uses it any more.
            unsafe { VirtualFree(self.0 as *mut _, 0, MEM_RELEASE) };
        }
    }

    fn reading(base: usize, at: usize, address: usize) -> (EXCEPTION_RECORD, CONTEXT) {
        // SAFETY: both are plain numbers and pointers, for which zeros are values.
        let (mut fault, mut ctx): (EXCEPTION_RECORD, CONTEXT) = unsafe { std::mem::zeroed() };
        (ctx.Rax, ctx.Rcx, ctx.Rdx, ctx.Rbx) = (!0, !0, !0, !0);
        ctx.Rip = (base + at) as u64;
        fault.ExceptionAddress = ctx.Rip as *mut _;
        (fault.ExceptionCode, fault.NumberParameters) = (EXCEPTION_ACCESS_VIOLATION, 2);
        fault.ExceptionInformation[1] = address;
        (fault, ctx)
    }

    // `mov edx, [rdx]`, `movzx ecx, byte [rcx+rdx+8]`, `mov rcx, [rcx+rdx]` and
    // `cmp edx, [rax+8]`: encoded here, of the kinds the interpreter has.
    const LOAD: &[u8] = &[0x8b, 0x12];
    const LOAD_BYTE: &[u8] = &[0x0f, 0xb6, 0x4c, 0x11, 0x08];
    const LOAD_WHOLE: &[u8] = &[0x48, 0x8b, 0x0c, 0x11];
    const COMPARE: &[u8] = &[0x3b, 0x50, 0x08];

    #[test]
    fn the_places_are_in_order_and_each_there_once() {
        assert!(READS.is_sorted_by(|a, b| a < b));
    }

    #[test]
    fn a_read_through_nothing_gives_zero_in_its_register_alone() {
        let at = READS[3];
        for (code, registers) in [(LOAD, (!0, !0, 0)), (LOAD_BYTE, (!0, 0, !0)), (LOAD_WHOLE, (!0, 0, !0))] {
            let image = Image::with(at, code);
            let (fault, mut ctx) = reading(image.0, at, 0x2c);
            assert_eq!(answer(image.0, &fault, &mut ctx, |_| true), Some(at));
            assert_eq!((ctx.Rax, ctx.Rcx, ctx.Rdx), registers, "{code:x?}");
            assert_eq!((ctx.Rip, ctx.Rbx), ((image.0 + at + code.len()) as u64, !0));
        }
    }

    #[test]
    fn a_list_that_is_not_there_has_no_entries() {
        const CARRY: u32 = 1;
        const ZERO: u32 = 1 << 6;
        let at = READS[0];
        let image = Image::with(at, COMPARE);
        for (index, zero) in [(0u64, ZERO), (3, 0), (0xffff_ffff, 0)] {
            let (fault, mut ctx) = reading(image.0, at, 8);
            (ctx.Rdx, ctx.EFlags) = (index, COMPARED | 0x200);
            assert_eq!(answer(image.0, &fault, &mut ctx, |_| true), Some(at));
            // Not below the length, so "no such entry"; the other flags stay.
            assert_eq!(ctx.EFlags & (CARRY | ZERO | 0x200), zero | 0x200, "{index:#x}");
            assert_eq!(ctx.Rdx, index);
        }
    }

    #[test]
    fn any_other_fault_stays_a_crash() {
        type Change = fn(&mut EXCEPTION_RECORD, &mut CONTEXT);
        let changes: [(&str, Change); 5] = [
            ("an address that was one", |fault, _| fault.ExceptionInformation[1] = NOTHING_BELOW),
            ("a write", |fault, _| fault.ExceptionInformation[0] = 1),
            ("another exception", |fault, _| fault.ExceptionCode += 1),
            ("one that cannot go on", |fault, _| fault.ExceptionFlags = 1),
            ("another instruction", |fault, ctx| {
                ctx.Rip += 0x10;
                fault.ExceptionAddress = ctx.Rip as *mut _;
            }),
        ];
        let at = READS[3];
        let image = Image::with(at, LOAD);
        for (what, change) in changes {
            let (mut fault, mut ctx) = reading(image.0, at, 0x2c);
            change(&mut fault, &mut ctx);
            let before = ctx.Rip;
            assert_eq!(answer(image.0, &fault, &mut ctx, |_| true), None, "{what}");
            assert_eq!((ctx.Rip, ctx.Rdx), (before, !0), "{what}");
        }
        let (fault, mut ctx) = reading(image.0, at, 0x2c);
        assert_eq!(answer(image.0, &fault, &mut ctx, |_| false), None, "one that does not get on");
        assert_eq!(ctx.Rdx, !0);
    }

    /// Reads the player's own copy, so it runs only where one is named.
    #[test]
    fn every_place_holds_a_read_in_the_title() {
        let Some(exe) = std::env::var_os("VICTORY_TEST_TITLE") else { return };
        let bytes = std::fs::read(exe).expect("the title named by VICTORY_TEST_TITLE");
        let prepared = crate::prepare_owned(bytes).expect("a title");
        for at in READS {
            let start = prepared.info.rva_to_file_offset(at as u32).expect("in a section") as usize;
            let read = Read::at(prepared.bytes[start..].as_ptr() as usize).unwrap_or_else(|| panic!("{at:#x}: no read"));
            // SAFETY: plain numbers.
            let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
            assert!(of(&mut ctx, read.register).is_some(), "{at:#x}: {:?}", read.register);
        }
    }
}

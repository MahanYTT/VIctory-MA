//! Draw-record pool expansion and exhaustion guard for build 1.0.2.1.
//!
//! The title keeps a 48-byte record for each resource set a draw names in a
//! fixed pool of 20,000 created once at startup. When exhausted, the allocator
//! (`title+0x4f3fad0`) returns null and the caller faults writing `+0x10` at
//! `title+0x4f3fc13`.
//!
//! The pool sits at the end of a pre-committed region with unused space behind
//! it; expanding it up to 40,000 records (the safe bound of the per-frame
//! free-list) consumes zero extra memory, and if even that fills up, the
//! fallback stub returns the title's null-record index and thread-local
//! scratch space so draws never crash.

use std::cell::UnsafeCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use victory_game::hooks::RecordRoom;

/// Records the pool is made for: twice the title's default (`RecordRoom::most`).
const RECORDS: usize = 40_000;

/// Opt-in 80,000-record native sizing (`VICTORY_DRAW_RECORDS_80K=1`, retail `1.0.2.1`):
/// the pool's maker accepts up to `0x5F_FFFF` bytes.
const GROWN_80K: u32 = 80_000;
const ENTRY_BYTES: usize = 0x30;
const _: () = assert!(GROWN_80K < 0x1_FFFF && (GROWN_80K as usize) * ENTRY_BYTES <= 0x5F_FFFF);
const SIZED_AT: usize = 0xCC_83EC;
const SIZED_OLD: [u8; 9] = [0x8B, 0x40, 0x18, 0xC1, 0xE0, 0x04, 0x8D, 0x1C, 0x40];

/// Boot-race loading-draw guard (retail `1.0.2.1`):
/// defers the loading screen draw call at `+0x4FD_1C39` until the title publishes its render
/// pools (`+0x8FC_017C == 1`).
const RENDER_POOLS_READY: usize = 0x8FC_017C;
const PUBLISH_RVA: usize = 0xCC_138C;
const PUBLISH_BYTES: [u8; 7] = [0xC6, 0x05, 0xE9, 0xED, 0x2F, 0x08, 0x01];
const LOADING_DRAW_RVA: usize = 0x4FD_1C39;
const LOADING_DRAW_BYTES: [u8; 5] = [0xE8, 0x52, 0x05, 0x15, 0xFB];

fn sized_code(bytes: u32) -> [u8; 9] {
    let b = bytes.to_le_bytes();
    [0xBB, b[0], b[1], b[2], b[3], 0x90, 0x90, 0x90, 0x90] // mov ebx, bytes; nop*4
}

fn call_target(rva: usize, call: &[u8; 5]) -> usize {
    let rel = i32::from_le_bytes([call[1], call[2], call[3], call[4]]);
    (rva + 5).wrapping_add_signed(rel as isize)
}

fn loading_draw_stub(ready_addr: usize, target_addr: usize) -> Vec<u8> {
    let mut when_ready = Vec::with_capacity(32);
    when_ready.extend([0x48, 0xB8]); // movabs rax, ready_addr
    when_ready.extend((ready_addr as u64).to_le_bytes());
    // cmp byte [rax], 1; je +3; xor eax, eax; ret (returns 0 on unready early-out)
    when_ready.extend([0x80, 0x38, 0x01, 0x74, 0x03, 0x31, 0xC0, 0xC3]);
    when_ready.extend(crate::patch_util::absolute_jump(target_addr));
    when_ready
}

/// Defers the boot loading-screen draw (`+0x4FD_1C39`) until render pools are published
/// (`+0x8FC_017C == 1`), avoiding early-boot dereferences of uninitialized render pools.
unsafe fn defer_loading_draw(base: usize, size: usize) {
    // SAFETY: bounds checked by helpers against caller's mapped image.
    let ok = crate::patch_util::within(size, RENDER_POOLS_READY, 1)
        && unsafe {
            crate::patch_util::holds(base, size, PUBLISH_RVA, &PUBLISH_BYTES)
                && crate::patch_util::holds(base, size, LOADING_DRAW_RVA, &LOADING_DRAW_BYTES)
        };
    if !ok {
        tracing::warn!("record pool: render pool publication or loading draw bytes differ; boot guard skipped");
        return;
    }
    let target = call_target(LOADING_DRAW_RVA, &LOADING_DRAW_BYTES);
    let when_ready = loading_draw_stub(base + RENDER_POOLS_READY, base + target);
    // SAFETY: verified direct call at `+0x4FD_1C39` in idle mapped image.
    match unsafe { victory_loader::call_stub(base + LOADING_DRAW_RVA, &LOADING_DRAW_BYTES, &when_ready) } {
        Ok(()) => tracing::info!(
            at = format_args!("{LOADING_DRAW_RVA:#x}"),
            "record pool: loading draw deferred until render pools are published"
        ),
        Err(error) => tracing::warn!(
            %error,
            "record pool: could not defer loading draw until render pools are ready"
        ),
    }
}

fn grow_80k_allowed(console: victory_hle::console::Console, asked: bool) -> bool {
    asked && console != victory_hle::console::Console::SeriesS
}

/// Opt-in 80,000-entry sizing via `VICTORY_DRAW_RECORDS_80K=1` (`+0xCC_83EC`).
///
/// `+0xCC_83EC` computes the `atMemoryPool` backing allocation size (`ebx = count * 48`,
/// 3.84 MB for 80,000 entries vs. 960 KB default) inside the title's own render-pool
/// region before `laid_out` runs. Series X / PS5 Pro profiles allocate enlarged render
/// pools (~49 MB), whereas `--console series-s` uses tighter pools where expanding
/// unconditionally before `laid_out` can exhaust the region; Series S therefore stays on
/// the bounds-checked `laid_out` 40k expansion.
unsafe fn try_grow_80k(base: usize, size: usize) -> bool {
    let asked = crate::patch_util::env_asked("VICTORY_DRAW_RECORDS_80K");
    if !asked {
        return false;
    }
    let console = victory_hle::console::current();
    if !grow_80k_allowed(console, asked) {
        tracing::warn!(
            console = console.name(),
            "record pool: VICTORY_DRAW_RECORDS_80K=1 skipped on Series S (tighter render pool region); keeping bounds-checked laid_out sizing"
        );
        return false;
    }
    // SAFETY: bounds checked by `holds` against caller's mapped image.
    if !unsafe { crate::patch_util::holds(base, size, SIZED_AT, &SIZED_OLD) } {
        tracing::warn!("record pool: VICTORY_DRAW_RECORDS_80K=1 bytes differ at +0xcc83ec, falling back");
        return false;
    }
    let bytes = (GROWN_80K as usize * ENTRY_BYTES) as u32;
    // SAFETY: verified 9-byte sizing sequence in idle mapped image.
    match unsafe { victory_loader::patch(base + SIZED_AT, &SIZED_OLD, &sized_code(bytes)) } {
        Ok(()) => {
            tracing::info!(
                entries = GROWN_80K,
                bytes,
                "record pool: native 80k sizing enabled (VICTORY_DRAW_RECORDS_80K=1)"
            );
            true
        }
        Err(error) => {
            tracing::warn!(%error, "record pool: VICTORY_DRAW_RECORDS_80K=1 patch failed, falling back");
            false
        }
    }
}

struct Room {
    base: usize,
    room: RecordRoom,
    records: usize,
}

static ROOM: OnceLock<Room> = OnceLock::new();

#[repr(align(64))]
struct Scratch {
    cell: UnsafeCell<[u8; 64]>,
}

thread_local! {
    static SCRATCH: Scratch = const { Scratch { cell: UnsafeCell::new([0; 64]) } };
}

static REFUSED: AtomicU64 = AtomicU64::new(0);

extern "system" fn full() -> *mut u8 {
    let n = REFUSED.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::warn!(count = n, "record pool: full; affected draws may temporarily lack textures");
    }
    SCRATCH.with(|scratch| scratch.cell.get().cast())
}

fn taken_stub(full: usize, none: usize) -> Vec<u8> {
    let mut stub = vec![0x48, 0x85, 0xFF, 0x75, 0]; // test rdi,rdi; jnz behind
    stub.extend([0x48, 0x83, 0xEC, 0x28, 0x48, 0xB8]); // sub rsp,28h; mov rax, full
    stub.extend((full as u64).to_le_bytes());
    stub.extend([0xFF, 0xD0, 0x48, 0x83, 0xC4, 0x28, 0x48, 0x89, 0xC7, 0x48, 0xB9]); // call rax; add rsp,28h; mov rdi,rax; mov rcx, none
    stub.extend((none as u64).to_le_bytes());
    stub.extend([0x8B, 0x01]); // mov eax,[rcx]
    stub[4] = (stub.len() - 5) as u8;
    stub.extend([0x89, 0x06, 0x48, 0x89, 0xF8, 0xC3]); // mov [rsi],eax; mov rax,rdi; ret
    stub
}

/// `VICTORY_RECORD_POOL`: target record count; `0` leaves the title's pool alone.
fn asked(value: Option<&str>) -> Option<usize> {
    let Some(text) = value.map(str::trim).filter(|text| !text.is_empty()) else {
        return Some(RECORDS);
    };
    match text.parse() {
        Ok(0) => None,
        Ok(records) => Some(records),
        Err(_) => {
            tracing::warn!("record pool: VICTORY_RECORD_POOL={text} is not a number; using {RECORDS}");
            Some(RECORDS)
        }
    }
}

fn bytes(room: &RecordRoom, records: usize, pool: (usize, usize), region: (usize, usize)) -> Option<usize> {
    let end = region.0.checked_add(region.1)?;
    if pool.0 < region.0 || pool.1 == 0 || !pool.1.is_multiple_of(room.record) || pool.0.checked_add(pool.1)? > end {
        return None;
    }
    let wanted = records.min(room.most).checked_mul(room.record)?.min(end - pool.0);
    let wanted = wanted - wanted % room.record;
    (wanted > pool.1).then_some(wanted)
}

fn laid_out(_: usize, _: usize) {
    let Some(Room { base, room, records }) = ROOM.get() else {
        return;
    };
    // SAFETY: verified image globals for this exact build on the init thread.
    unsafe {
        let long = |at: usize| ((base + at) as *const usize).read_volatile();
        let size = (base + room.bytes) as *mut u32;
        let was = size.read_volatile() as usize;
        match bytes(room, *records, (long(room.records), was), (long(room.region), long(room.region_size))) {
            Some(now) => {
                size.write_volatile(now as u32);
                tracing::info!("record pool: room for {} records (title default {})", now / room.record, was / room.record);
            }
            None => tracing::info!("record pool: kept title default {} records", was / room.record),
        }
    }
}

/// Expand the draw-record pool and guard against exhaustion before title threads start.
pub fn install(hash: &str, base: usize, size: usize) {
    // Boot-race loading-draw guard runs unconditionally on verified retail 1.0.2.1.
    if crate::patch_util::is_retail_1021(hash) {
        // SAFETY: image mapped at `base..base + size` before title threads start.
        unsafe { defer_loading_draw(base, size) };
    }
    let Some(records) = asked(std::env::var("VICTORY_RECORD_POOL").ok().as_deref()) else {
        return;
    };
    let Some(room) = victory_game::hooks::hooks(hash).and_then(|h| h.record_room) else {
        return;
    };
    let grown_80k = if crate::patch_util::is_retail_1021(hash) {
        // SAFETY: image mapped at `base..base + size` before title threads start.
        unsafe { try_grow_80k(base, size) }
    } else {
        false
    };
    if ROOM.set(Room { base, room, records }).is_err() {
        return;
    }
    // Only hook `laid_out` (40k expansion) when native 80k sizing is not active; both are
    // harmonized and `taken_stub` still guards against exhaustion in either mode.
    if !grown_80k {
        // SAFETY: exact verified call site in mapped image before title execution begins.
        if let Err(e) = unsafe { victory_loader::call_after(base + room.laid_out.rva, &room.laid_out.bytes, laid_out, 0) } {
            tracing::warn!("record pool: title size kept ({e})");
        }
    }
    let stub = taken_stub(full as *const () as usize, base + room.none);
    // SAFETY: exact verified two-instruction site in mapped image before title execution begins.
    if let Err(e) = unsafe { victory_loader::call_stub(base + room.taken.rva, room.taken.entry, &stub) } {
        tracing::warn!("record pool: overflow guard not placed ({e})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room() -> RecordRoom {
        victory_game::hooks::hooks("b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93")
            .unwrap()
            .record_room
            .unwrap()
    }

    const REGION: (usize, usize) = (0x4EBD_0000, 49_283_072);
    const POOL: (usize, usize) = (0x50FD_0000, 20_000 * 48);

    #[test]
    fn pool_grows_only_inside_its_region_and_bounds() {
        let r = room();
        assert_eq!(bytes(&r, RECORDS, POOL, REGION), Some(40_000 * 48));
        assert_eq!(bytes(&r, 25_000, POOL, REGION), Some(25_000 * 48));
        assert_eq!(bytes(&r, 60_000, POOL, REGION), Some(40_000 * 48));
        assert_eq!(bytes(&r, 20_000, POOL, REGION), None);
        assert_eq!(bytes(&r, RECORDS, (0, 0), REGION), None);
        assert_eq!(asked(None), Some(RECORDS));
        assert_eq!(asked(Some("0")), None);
        assert_eq!(asked(Some("30000")), Some(30_000));
    }

    #[test]
    fn loading_draw_target_and_80k_sizing_match_retail_offsets() {
        assert_eq!(call_target(LOADING_DRAW_RVA, &LOADING_DRAW_BYTES), 0x12_2190);
        let code = sized_code((GROWN_80K as usize * ENTRY_BYTES) as u32);
        assert_eq!(code[0], 0xBB);
        assert_eq!(u32::from_le_bytes(code[1..5].try_into().unwrap()), 80_000 * 48);
        assert_eq!(&code[5..], &[0x90, 0x90, 0x90, 0x90]);
    }

    #[test]
    fn loading_draw_stub_zeroes_eax_on_unready_return_and_80k_skips_series_s() {
        let stub = loading_draw_stub(0x1_48FC_017C, 0x1_4012_2190);
        assert_eq!(stub.len(), 32);
        // cmp byte [rax], 1; je +3; xor eax, eax; ret
        assert_eq!(&stub[10..18], &[0x80, 0x38, 0x01, 0x74, 0x03, 0x31, 0xC0, 0xC3]);
        // je +3 from index 15 lands at index 18 (the 14-byte absolute jump).
        assert_eq!(&stub[18..24], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(&stub[24..32], &0x1_4012_2190u64.to_le_bytes());

        use victory_hle::console::Console;
        assert!(grow_80k_allowed(Console::SeriesX, true));
        assert!(!grow_80k_allowed(Console::SeriesS, true));
        assert!(!grow_80k_allowed(Console::SeriesX, false));
    }
}

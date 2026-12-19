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
pub fn install(hash: &str, base: usize) {
    let Some(records) = asked(std::env::var("VICTORY_RECORD_POOL").ok().as_deref()) else {
        return;
    };
    let Some(room) = victory_game::hooks::hooks(hash).and_then(|h| h.record_room) else {
        return;
    };
    if ROOM.set(Room { base, room, records }).is_err() {
        return;
    }
    // SAFETY: exact verified call site in mapped image before title execution begins.
    if let Err(e) = unsafe { victory_loader::call_after(base + room.laid_out.rva, &room.laid_out.bytes, laid_out, 0) } {
        tracing::warn!("record pool: title size kept ({e})");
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
}

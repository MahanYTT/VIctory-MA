//! Checked title-function detours installed before execution starts.
//!
//! 1. **View-finish instance-map guard** (`VICTORY_VIEW_FINISH_GUARD=0`
//!    disables; ported from `gamingwithhomie/larp` PR #103, `cf2ef8f`,
//!    GPL-3.0-or-later): prevents the infinite hash-probe spin-loop (and
//!    subsequent watchdog crash) right after the chapter 1 binoculars scene
//!    when a listed object is absent from the frame's instance map.
//! 2. **Live first-person camera toggle** (`VICTORY_FIRST_PERSON`, F1 menu row
//!    `FIRST PERSON`, or `F5` in-game; ported from `gamingwithhomie/larp`
//!    PR #86, `93042a5`, GPL-3.0-or-later): holds the title's view mode at `2`
//!    while enabled and restores the saved mode when turned off.
//!
//! Every detour checks the build's BLAKE3 identity (via `victory-game`'s
//! [`KnownBuild`]) and verifies the exact displaced prologue bytes before
//! patching (`victory_loader::detour::detour`), leaving unknown executables
//! untouched.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use victory_game::{KnownBuild, ViewFinish};

/// Upper bound on entries in a single view's CPU instance list so corrupt
/// memory can never force a runaway allocation or scan.
const WALK_GUARD: usize = 1 << 20;

// ---------------------------------------------------------------------------
// 1. First-person camera selector hook
// ---------------------------------------------------------------------------

static FIRST_PERSON_SELECT: AtomicUsize = AtomicUsize::new(0);
static FIRST_PERSON_STATE: AtomicUsize = AtomicUsize::new(0);
static FIRST_PERSON_MODE_AT: AtomicUsize = AtomicUsize::new(0);

/// Runs at camera-selector entry on the title's camera thread.
extern "C" fn first_person_selecting() {
    let state_fn = FIRST_PERSON_STATE.load(Ordering::Acquire);
    if state_fn == 0 {
        return;
    }
    // SAFETY: the build's own zero-argument view-state accessor, called on the
    // title's camera thread with volatile registers saved by the naked thunk.
    let state = unsafe { std::mem::transmute::<usize, extern "C" fn() -> usize>(state_fn) }();
    if state != 0 {
        let mode_ptr = (state + FIRST_PERSON_MODE_AT.load(Ordering::Acquire)) as *mut u32;
        // SAFETY: live view-mode field inside the title's view-state object.
        unsafe { victory_hle::firstperson::selecting(mode_ptr) };
    }
}

/// Preserves flags, all volatile GPRs, and `xmm0`–`xmm5` across
/// [`first_person_selecting`] (with 16-byte stack alignment + Win64 shadow
/// space), then tail-jumps to the original camera selector trampoline.
#[unsafe(naked)]
extern "C" fn first_person_select() {
    core::arch::naked_asm!(
        "pushfq",
        "push rax",
        "push rcx",
        "push rdx",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "sub rsp, 0x88",
        "movups [rsp + 0x20], xmm0",
        "movups [rsp + 0x30], xmm1",
        "movups [rsp + 0x40], xmm2",
        "movups [rsp + 0x50], xmm3",
        "movups [rsp + 0x60], xmm4",
        "movups [rsp + 0x70], xmm5",
        "call {selecting}",
        "movups xmm0, [rsp + 0x20]",
        "movups xmm1, [rsp + 0x30]",
        "movups xmm2, [rsp + 0x40]",
        "movups xmm3, [rsp + 0x50]",
        "movups xmm4, [rsp + 0x60]",
        "movups xmm5, [rsp + 0x70]",
        "add rsp, 0x88",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdx",
        "pop rcx",
        "pop rax",
        "popfq",
        "jmp qword ptr [rip + {original}]",
        selecting = sym first_person_selecting,
        original = sym FIRST_PERSON_SELECT,
    );
}

// ---------------------------------------------------------------------------
// 2. View-finish instance-map guard (chapter 1 binoculars hang fix)
// ---------------------------------------------------------------------------

static VIEW_FINISH_ORIG: AtomicUsize = AtomicUsize::new(0);
static VIEW_FINISH_CFG: OnceLock<(ViewFinish, usize)> = OnceLock::new();
static UNHELD_COUNT: AtomicU64 = AtomicU64::new(0);

#[inline]
unsafe fn load<T: Copy>(addr: usize) -> T {
    // SAFETY: caller guarantees `addr` points to a readable title field.
    unsafe { (addr as *const T).read_unaligned() }
}

#[inline]
unsafe fn global<T: Copy>(addr: usize) -> T {
    // SAFETY: caller guarantees `addr` points to a readable mapped global.
    unsafe { (addr as *const T).read_volatile() }
}

/// Checks whether `entity` carries a sub-item 0 drawpacket item for `view`
/// (diagnostic context only, when logging a filtered unmapped entry).
///
/// # Safety
/// `entity` is a live title entity pointer matching `v`.
unsafe fn has_view_item(v: &ViewFinish, entity: usize, view: u32) -> bool {
    if entity == 0 {
        return false;
    }
    // SAFETY: title entity layout verified by build BLAKE3.
    unsafe {
        let count = (load::<u32>(entity + v.item_count_at) as usize).min(v.items_most);
        for i in 0..count {
            let item: usize = load(entity + v.items_at + size_of::<u64>() * i);
            if item == 0 {
                continue;
            }
            let key: u32 = load(item + v.item_key_at);
            if key >> v.view_shift == view && (key >> v.sub_shift) & v.sub_mask == 0 {
                return true;
            }
        }
    }
    false
}

/// Computes the 32-bit key of `object` inside the frame's instance map,
/// matching the title's own encoding (`index:17 | pool:5 | (gen << 5):10`).
#[inline]
fn encode_instance_key(index: u32, pool: usize, generation: u32) -> u32 {
    (index & 0x1FFFF) | ((pool as u32 & 0x1F) << 17) | ((generation << 5) & 0xFFC0_0000)
}

/// Murmur3 finalizer used by the title's SwissTable-style 16-slot instance map.
#[inline]
fn hash_instance_key(key: u32) -> u32 {
    let mut h = key ^ (key >> 16);
    h = h.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE35);
    h ^ (h >> 16)
}

/// Forms `object`'s instance-map key using `pool`; returns `None` if the pool
/// has no live descriptor (the job itself would fault rather than spin).
///
/// # Safety
/// `object` is `0` or a live object pointer in the image mapped at `image`.
unsafe fn instance_key(v: &ViewFinish, image: usize, object: usize, pool: usize) -> Option<u32> {
    if object == 0 {
        return Some(0x1FFFF);
    }
    // SAFETY: reads pool descriptor fields checked non-null / non-zero first.
    unsafe {
        let descriptor: usize = global(image + v.pools + size_of::<u64>() * (pool & 0x1F));
        if descriptor == 0 {
            return None;
        }
        let base: usize = load(descriptor);
        let stride = load::<u32>(descriptor + v.pool_stride_at) as usize;
        let generations: usize = load(descriptor + v.pool_generations_at);
        if stride == 0 || generations == 0 || object < base {
            return None;
        }
        let index = ((object - base) / stride) as u32 & 0x1FFFF;
        let generation: u32 = load(generations + size_of::<u32>() * index as usize);
        Some(encode_instance_key(index, pool, generation))
    }
}

/// Probes the title's 16-wide open-addressed instance map, terminating cleanly
/// on any empty control byte (`0x80`) or after checking every group once.
///
/// # Safety
/// `groups` must point to `groups_n` contiguous `group_stride`-byte groups,
/// each starting with 16 control bytes followed by 16 8-byte slots.
unsafe fn probe_map(groups: usize, groups_n: u32, group_stride: usize, key: u32) -> bool {
    if groups == 0 || groups_n == 0 || !groups_n.is_power_of_two() {
        return false;
    }
    let h = hash_instance_key(key);
    let tag = (h & 0x7F) as u8;
    let mut group = (h >> 7) & (groups_n - 1);
    // SAFETY: caller guarantees `groups` holds `groups_n` valid groups.
    unsafe {
        for _ in 0..groups_n {
            let at = groups + group_stride * group as usize;
            let mut empty = false;
            for i in 0..16 {
                let control: u8 = load(at + i);
                if control == tag && load::<u32>(at + 16 + 8 * i) == key {
                    return true;
                }
                empty |= control == 0x80;
            }
            if empty {
                return false;
            }
            group = (group + 1) & (groups_n - 1);
        }
    }
    false
}

/// # Safety
/// `image` is the mapped title image matching `v`.
unsafe fn map_holds(v: &ViewFinish, image: usize, key: u32) -> bool {
    // SAFETY: reads the title's frame instance-map globals matching `v`.
    unsafe {
        let groups_n: u32 = global(image + v.map);
        let groups: usize = global(image + v.map + size_of::<u64>());
        probe_map(groups, groups_n, v.map_group, key)
    }
}

/// Filters out any entry of `vis`'s view list whose object is missing from the
/// frame's instance map before invoking `original(vis)`, then restores the
/// title's original list pointer and count immediately on return.
///
/// # Safety
/// `vis` is the view struct passed by the title to its view finish job.
unsafe fn without_unheld(vis: usize, original: extern "system" fn(usize) -> u64) -> u64 {
    let Some(&(ref v, image)) = VIEW_FINISH_CFG.get() else {
        return original(vis);
    };
    if vis == 0 || v.map == 0 {
        return original(vis);
    }
    // SAFETY: `vis` and its view list belong exclusively to this view's finish
    // job while it runs; the original pointer and count are restored on return.
    unsafe {
        let view = load::<i32>(vis + v.view_at);
        if view < 0 {
            return original(vis);
        }
        let list = image + v.lists + v.list_stride * view as usize;
        let count = global::<u32>(list + v.count_at) as usize;
        let entries: usize = global(list + v.entries_at);
        if entries == 0 || count == 0 || count > WALK_GUARD {
            return original(vis);
        }
        let unheld = |i: usize| -> Option<(usize, u32, usize)> {
            let entry = entries + v.entry * i;
            let entity: usize = load(entry + v.entry_entity_at);
            if entity != 0 && load::<u8>(entity + v.skip_at) & v.skip_bit != 0 {
                return None;
            }
            let object: usize = load(entry + v.entry_object_at);
            let pool = if object == 0 {
                0
            } else {
                load::<u8>(object + v.pool_at) as usize
            };
            let key = instance_key(v, image, object, pool)?;
            (!map_holds(v, image, key)).then_some((object, key, pool))
        };
        let Some(first) = (0..count).find(|&i| unheld(i).is_some()) else {
            return original(vis);
        };
        let words = v.entry / size_of::<u64>();
        let mut kept: Vec<u64> = Vec::with_capacity(count * words);
        let mut dropped = 0usize;
        for i in 0..count {
            let entry = entries + v.entry * i;
            if i >= first
                && let Some((object, key, pool)) = unheld(i)
            {
                dropped += 1;
                let n = UNHELD_COUNT.fetch_add(1, Ordering::Relaxed);
                if n < 32 || n.is_power_of_two() {
                    let entity: usize = load(entry + v.entry_entity_at);
                    let low = instance_key(v, image, object, pool & 0xF)
                        .is_some_and(|k| map_holds(v, image, k));
                    eprintln!(
                        "view finish: omitted unmapped object to prevent hang (view={view}, entry={i}/{count}, \
                         object={object:#x}, pool={pool}, key={key:#010x}, entity={entity:#x}, \
                         has_item={}, held_low_pool={low}, groups={}, map_entries={}, case={})",
                        has_view_item(v, entity, view as u32),
                        global::<u32>(image + v.map),
                        global::<u32>(image + v.map + 4),
                        n + 1,
                    );
                }
                continue;
            }
            kept.extend_from_slice(std::slice::from_raw_parts(entry as *const u64, words));
        }
        let entries_at = (list + v.entries_at) as *mut usize;
        let count_at = (list + v.count_at) as *mut u32;
        entries_at.write_volatile(kept.as_ptr() as usize);
        count_at.write_volatile((count - dropped) as u32);
        let result = original(vis);
        entries_at.write_volatile(entries);
        count_at.write_volatile(count as u32);
        result
    }
}

extern "system" fn view_finish_hook(vis: usize) -> u64 {
    let orig = VIEW_FINISH_ORIG.load(Ordering::Acquire);
    // SAFETY: trampoline stored by `detour` before redirecting the title function.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(orig) };
    // SAFETY: `vis` is the title's view pointer at finish-job entry.
    unsafe { without_unheld(vis, original) }
}

static AUDIO_NO_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SETTINGS_APPLY_ORIG: AtomicUsize = AtomicUsize::new(0);
static SETTINGS_ASK_ORIG: AtomicUsize = AtomicUsize::new(0);

extern "system" fn settings_applied(manager: usize, settings: usize, flag: u32) -> u64 {
    // SAFETY: `settings` is the `0x6F8`-byte block passed to `frame_settings_mgr_apply`.
    unsafe { victory_hle::title_settings::applying(settings as *mut u8) };
    let orig = SETTINGS_APPLY_ORIG.load(Ordering::Acquire);
    // SAFETY: trampoline written by `detour` before redirecting `frame_settings_mgr_apply`.
    let original: extern "system" fn(usize, usize, u32) -> u64 = unsafe { std::mem::transmute(orig) };
    original(manager, settings, flag)
}

extern "system" fn settings_asked(manager: usize) -> u64 {
    // SAFETY: `manager` is the live `SettingsManager` queried by `frame_settings_mgr_needs_update`.
    unsafe { victory_hle::title_settings::asking(manager) };
    let orig = SETTINGS_ASK_ORIG.load(Ordering::Acquire);
    // SAFETY: trampoline written by `detour` before redirecting `frame_settings_mgr_needs_update`.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(orig) };
    original(manager)
}

extern "system" fn stream_band(d2: f32, thresholds: *const f32, n: u32, scale: f32) -> u32 {
    let x = d2 * scale;
    let count = (n as usize).min(16);
    let i = if count == 0 || thresholds.is_null() {
        0
    } else {
        // SAFETY: `thresholds` points to `n` threshold floats supplied by the title's streamer.
        let ts = unsafe { std::slice::from_raw_parts(thresholds, count) };
        ts.iter().position(|&t| t > x).unwrap_or(count)
    };
    3u32.saturating_sub(i as u32)
        .saturating_sub(victory_hle::title_settings::texture_drop())
}

unsafe extern "C" fn audio_output_mode(regs: *mut victory_loader::callhook::Regs) {
    // SAFETY: `callhook` passes its saved volatile register frame on stack.
    let on = unsafe { (*regs).rdx } & 0xFF != 0;
    let was = AUDIO_NO_OUTPUT.swap(on, Ordering::Relaxed);
    if on && !was {
        eprintln!(
            "audio: the title found no usable playback output and runs without sound until the device changes or restarts"
        );
    } else if !on && was {
        println!("audio: the title acquired a playback output again");
    }
}

/// Installs all checked pre-launch title hooks for `build` mapped at `base`.
/// Call once before any title code executes.
///
/// # Safety
/// `base` is the mapped image of `build` (`size` bytes), which stays mapped for
/// the process lifetime, and no title thread is running yet.
pub unsafe fn install(build: Option<&KnownBuild>, base: usize, size: usize) {
    victory_hle::firstperson::init_from_env();
    let Some(build) = build else {
        victory_hle::firstperson::mark_hooked(false);
        return;
    };

    // 1. Live first-person camera selector hook.
    if let Some(fp) = build.first_person
        && fp.select.rva + fp.select.entry.len() <= size
        && fp.view_state < size
    {
        FIRST_PERSON_STATE.store(base + fp.view_state, Ordering::Release);
        FIRST_PERSON_MODE_AT.store(fp.view_mode_at, Ordering::Release);
        // SAFETY: image matches build BLAKE3, entry bytes are verified before
        // patching, and `first_person_select` preserves all volatile registers.
        match unsafe {
            victory_loader::detour::detour(
                base + fp.select.rva,
                fp.select.entry,
                fp.select.rip_relative,
                first_person_select as *const () as usize,
                &FIRST_PERSON_SELECT,
            )
        } {
            Ok(()) => {
                victory_hle::firstperson::mark_hooked(true);
                let state = if victory_hle::firstperson::on() {
                    "on (VICTORY_FIRST_PERSON=1)"
                } else {
                    "ready (F1 -> FIRST PERSON or F5)"
                };
                println!("first person   {state}");
            }
            Err(why) => {
                victory_hle::firstperson::mark_hooked(false);
                eprintln!("first person   left off: {why}");
            }
        }
    } else {
        victory_hle::firstperson::mark_hooked(false);
    }

    // 2. View-finish instance-map guard (on by default; opt out with `=0`).
    let guard_on = std::env::var_os("VICTORY_VIEW_FINISH_GUARD").is_none_or(|v| v != "0");
    if guard_on
        && let Some(vf) = build.view_finish
        && vf.func.rva + vf.func.entry.len() <= size
    {
        let _ = VIEW_FINISH_CFG.set((vf, base));
        // SAFETY: image matches build BLAKE3, entry bytes are verified before
        // patching, and `view_finish_hook` matches `extern "system" fn(usize) -> u64`.
        match unsafe {
            victory_loader::detour::detour(
                base + vf.func.rva,
                vf.func.entry,
                vf.func.rip_relative,
                view_finish_hook as *const () as usize,
                &VIEW_FINISH_ORIG,
            )
        } {
            Ok(()) => {
                println!("view finish    instance-map hang guard active (VICTORY_VIEW_FINISH_GUARD=0 disables)");
            }
            Err(why) => {
                eprintln!("view finish    hang guard left off: {why}");
            }
        }
    }

    // 3. Audio mix early-return unlock guard (prevents frame-82 +0x4dcbc9d hang
    // when the host has no active playback device; opt out with `=0`).
    let audio_guard_on = std::env::var_os("VICTORY_AUDIO_MIX_GUARD").is_none_or(|v| v != "0");
    if audio_guard_on
        && let Some(am) = build.audio_mix_unlock
        && am.rva + am.bytes.len() <= size
        && am.tail + am.tail_len <= size
    {
        if am.no_output.rva + am.no_output.entry.len() <= size {
            // SAFETY: image matches build BLAKE3 and no title thread runs yet;
            // `hook_entry` verifies `entry` before installing the trampoline.
            if let Err(why) = unsafe {
                victory_loader::callhook::hook_entry(
                    base + am.no_output.rva,
                    am.no_output.entry,
                    audio_output_mode,
                )
            } {
                eprintln!("audio mix      output mode watch left off: {why}");
            }
        }
        // SAFETY: bounds checked against `size` above on the mapped image.
        let tail = unsafe { std::slice::from_raw_parts((base + am.tail) as *const u8, am.tail_len) };
        if blake3::hash(tail).to_hex().as_str() != am.tail_blake3 {
            eprintln!("audio mix      lock guard left off: unexpected unlocking exit at +{:#x}", am.tail);
        } else if let Some(patched) = am.patched() {
            // SAFETY: verified target epilogue BLAKE3 and `patch_bytes` verifies
            // `am.bytes` at `base + am.rva` before rewriting the 6-byte `je rel32`.
            match unsafe { victory_loader::callhook::patch_bytes(base + am.rva, &am.bytes, &patched) } {
                Ok(()) => {
                    println!("audio mix      no-output stream lock guard active (VICTORY_AUDIO_MIX_GUARD=0 disables)");
                }
                Err(why) => {
                    eprintln!("audio mix      lock guard left off: {why}");
                }
            }
        }
    }

    // 4. Title SettingsManager detour (auto TAA bypass under DLSS/FSR/DittoSR + live F1 graphics settings).
    if std::env::var_os("VICTORY_SETTINGS_HOOK").is_none_or(|v| v != "0")
        && let Some(sm) = build.settings_manager
        && sm.apply.rva + sm.apply.entry.len() <= size
    {
        // SAFETY: image matches build BLAKE3 and no title thread runs yet.
        match unsafe {
            victory_loader::detour::detour(
                base + sm.apply.rva,
                sm.apply.entry,
                sm.apply.rip_relative,
                settings_applied as *const () as usize,
                &SETTINGS_APPLY_ORIG,
            )
        } {
            Ok(()) => {
                let live = sm.needs_update.rva + sm.needs_update.entry.len() <= size
                    // SAFETY: as above.
                    && unsafe {
                        victory_loader::detour::detour(
                            base + sm.needs_update.rva,
                            sm.needs_update.entry,
                            sm.needs_update.rip_relative,
                            settings_asked as *const () as usize,
                            &SETTINGS_ASK_ORIG,
                        )
                    }
                    .is_ok();
                victory_hle::title_settings::mark_hooked(
                    victory_hle::title_settings::ManagerLayout {
                        current_at: sm.current_at,
                        pending_flag_at: sm.pending_flag_at,
                        restart_flag_at: sm.restart_flag_at,
                        set_slot: sm.set_slot,
                    },
                    live,
                );
                println!(
                    "title settings SettingsManager hooked (live={live}, auto TAA bypass when upscaling)"
                );
            }
            Err(why) => {
                eprintln!("title settings left off: {why}");
            }
        }
    }

    // 5. Streamed-texture mip-band drop hook (`VICTORY_TEXTURE_DROP` 0..=2, live).
    if std::env::var_os("VICTORY_STREAM_BAND_HOOK").is_none_or(|v| v != "0")
        && let Some(sb) = build.stream_band
        && sb.rva + sb.entry.len() <= size
    {
        // SAFETY: image matches build BLAKE3, `replace` verifies `sb.entry`, and no title thread runs yet.
        match unsafe {
            victory_loader::detour::replace(
                base + sb.rva,
                sb.entry,
                stream_band as *const () as usize,
            )
        } {
            Ok(()) => {
                let drop_lvl = victory_hle::title_settings::texture_drop();
                println!("texture detail stream-band mip control ready (drop={drop_lvl})");
            }
            Err(why) => {
                eprintln!("texture detail stream-band hook left off: {why}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{encode_instance_key, hash_instance_key, probe_map};

    #[test]
    fn encodes_instance_key_bitfields() {
        let key = encode_instance_key(0x1_2345, 0x15, 0x3F);
        assert_eq!(key & 0x1FFFF, 0x1_2345);
        assert_eq!((key >> 17) & 0x1F, 0x15);
        assert_eq!((key >> 22) & 0x3FF, (0x3Fu32 << 5) >> 22);
        let key_hi = encode_instance_key(7, 4, 0x0002_0000);
        assert_eq!(key_hi & 0x1FFFF, 7);
        assert_eq!((key_hi >> 17) & 0x1F, 4);
        assert_eq!(key_hi >> 22, 1);
    }

    #[test]
    fn probe_map_finds_present_key_and_stops_on_empty_or_full_table() {
        const STRIDE: usize = 0x90;
        const GROUPS: u32 = 4;
        let mut table = vec![0x80u8; STRIDE * GROUPS as usize];
        let key = encode_instance_key(42, 4, 0x0004_0000);
        let h = hash_instance_key(key);
        let tag = (h & 0x7F) as u8;
        let g = ((h >> 7) & (GROUPS - 1)) as usize;

        // Fill target group with non-matching tags (no 0x80) to force probe spillover.
        let other_tag = tag ^ 1;
        for i in 0..16 {
            table[g * STRIDE + i] = other_tag;
        }
        // Place target key in slot 3 of the next group.
        let g2 = (g + 1) % GROUPS as usize;
        table[g2 * STRIDE + 3] = tag;
        table[g2 * STRIDE + 16 + 8 * 3..g2 * STRIDE + 16 + 8 * 3 + 4]
            .copy_from_slice(&key.to_le_bytes());

        // SAFETY: `table` owns `GROUPS * STRIDE` initialized bytes.
        unsafe {
            assert!(probe_map(table.as_ptr() as usize, GROUPS, STRIDE, key));
            assert!(!probe_map(table.as_ptr() as usize, GROUPS, STRIDE, key ^ 0x100));
            // Reject non-power-of-two counts cleanly.
            assert!(!probe_map(table.as_ptr() as usize, 3, STRIDE, key));
            // Even a completely full table (no 0x80) terminates without spinning.
            table.fill(other_tag);
            assert!(!probe_map(table.as_ptr() as usize, GROUPS, STRIDE, key));
        }
    }
}

//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

pub(crate) fn flag_on_default_on(value: Option<&str>) -> bool {
    value.map(str::trim).is_none_or(|v| {
        v != "0"
            && !v.eq_ignore_ascii_case("off")
            && !v.eq_ignore_ascii_case("false")
            && !v.eq_ignore_ascii_case("no")
    })
}

#[inline]
pub(crate) fn env_bool_default_on(cell: &OnceLock<bool>, var: &'static str, label: &str) -> bool {
    if let Some(&on) = cell.get() {
        return on;
    }
    env_bool_default_on_init(cell, var, label)
}

#[cold]
#[inline(never)]
fn env_bool_default_on_init(cell: &OnceLock<bool>, var: &'static str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on_default_on(std::env::var(var).ok().as_deref());
        tracing::info!(on, "perf: {label} ({var}, default on)");
        on
    })
}

/// Whether a default-OFF opt-in flag is explicitly enabled (`1`/`on`/`true`/`yes`).
fn flag_on_default_off(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_some_and(|v| {
            v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
        })
}

#[inline]
pub(crate) fn env_bool_default_off(cell: &OnceLock<bool>, var: &'static str, label: &str) -> bool {
    if let Some(&on) = cell.get() {
        return on;
    }
    env_bool_default_off_init(cell, var, label)
}

#[cold]
#[inline(never)]
fn env_bool_default_off_init(cell: &OnceLock<bool>, var: &'static str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on_default_off(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var}, default off)");
        on
    })
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. The value is trimmed first: `set VICTORY_UPLOAD_ARENA_SHARED=0 ` in a
/// `.cmd` keeps the space, and the switch must still turn the path off.
fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

/// Texture events' upload arenas (`crate::texevents`): one thread makes the
/// next arena while the others wait for it, arenas made and not needed are
/// kept as spares, and the next is made in the background while the current
/// one is in use (`VICTORY_UPLOAD_ARENA_SHARED`, default on). Off: every
/// thread short of room makes an arena of its own and all but one are let go.
#[inline]
pub(crate) fn upload_arena_shared() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_UPLOAD_ARENA_SHARED", "shared texture upload arenas")
}

/// Heaps of placed buffers (`crate::heaps`): one thread at a time makes a
/// heap of a kind and the others short of room wait for it; upload heaps are
/// made ahead in the background when their room runs low
/// (`VICTORY_HEAP_GROW_ONE`, default on).
#[inline]
pub(crate) fn heap_grow_one() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "VICTORY_HEAP_GROW_ONE",
        "one heap creation per kind at a time, upload heaps ahead",
    )
}

/// Read-only title textures committed not resident and made resident by the
/// paging queue, the host queues waiting for it (`crate::residency`,
/// `VICTORY_ASYNC_RESIDENT`, default off to avoid WDDM paging-queue waits).
#[inline]
pub(crate) fn async_resident() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool_default_off(&ON, "VICTORY_ASYNC_RESIDENT", "asynchronous residency of new read-only textures")
}

/// Upload only dirty 4 KiB pages on `bufobj` write-lock closes via
/// `GetWriteWatch` (`VICTORY_BUFOBJ_DIRTY_UPLOAD`, default on).
#[cfg_attr(feature = "diagnostics", allow(dead_code))]
#[inline]
pub(crate) fn opt_bufobj_dirty_upload() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool_default_on(
        &ON,
        "VICTORY_BUFOBJ_DIRTY_UPLOAD",
        "dirty 4 KiB span uploads for buffer objects",
    )
}

/// Carve depth-plane pass descriptor slots from the title's bound view heap so
/// `record_plane_pass` skips `SetDescriptorHeaps` heap switches
/// (`VICTORY_PLANE_MAIN_HEAP`, default on).
#[inline]
pub(crate) fn plane_main_heap() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool_default_on(
        &ON,
        "VICTORY_PLANE_MAIN_HEAP",
        "depth-plane pass views in main descriptor heap",
    )
}

/// Native NVAPI `op98` RT triangle-vertex fetch directly from BLAS memory on
/// NVIDIA GPUs (`VICTORY_RT_NVAPI_NATIVE`, default on).
#[inline]
pub(crate) fn rt_nvapi_native() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool_default_on(
        &ON,
        "VICTORY_RT_NVAPI_NATIVE",
        "native NVAPI op98 RT triangle-vertex fetch",
    )
}

/// Skip BLAS triangle-position pool copies when NVAPI `op98` is qualified and
/// active (`VICTORY_RT_NVAPI_ELIDE_COPIES`, default on).
#[inline]
pub(crate) fn rt_nvapi_elide_copies() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool_default_on(
        &ON,
        "VICTORY_RT_NVAPI_ELIDE_COPIES",
        "elide BLAS position copies under NVAPI op98",
    )
}

/// Refill spares in the background once a quarter of the arena is used.
#[inline]
pub(crate) fn upload_arena_ahead() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_UPLOAD_ARENA_AHEAD", "background texture upload arena refill")
}

/// Retain bounded upload capacity across bursts, subject to memory pressure.
#[inline]
pub(crate) fn upload_heap_retain() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_UPLOAD_HEAP_RETAIN", "bounded upload heap reserve")
}

/// Fast early `(list.id(), heaps)` check in `draw.rs` `heap_buffers` and
/// `view_shifts` (`VICTORY_FAST_HEAP_TABLES`, default on). Skips descriptor
/// heap table lookups on every draw call when the bound heaps have not changed.
#[inline]
pub(crate) fn fast_heap_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_FAST_HEAP_TABLES", "fast heap table cache")
}

/// Power-of-two mapped D3D12 upload buffer pool (`VICTORY_UPLOAD_POOL`,
/// default on). Recycles GPU-idle list upload buffers across frames instead of
/// creating, mapping, and releasing a fresh buffer on every copy.
#[inline]
pub(crate) fn upload_pool() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_UPLOAD_POOL", "per-bucket pooled upload arenas")
}

#[cfg(test)]
mod tests {
    use super::flag_on;
    use std::ffi::OsStr;

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
    }

    #[test]
    fn zero_or_off_turn_it_off_even_with_spaces() {
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(!flag_on(Some(OsStr::new(v))), "{v:?} should turn the flag off");
        }
    }
}

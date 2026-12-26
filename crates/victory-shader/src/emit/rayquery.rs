//! The synthetic instructions of [`super::super::sites`](crate::emit::sites) as inline DXIL ray queries
//! (`AllocateRayQuery`, `TraceRayInline`, `Proceed`, `CommittedStatus`), and the counting
//! of the sites with a candidate body (diagnostics builds).
//!
//! The query of a site without a candidate body, under the instruction's lane guard:
//!
//! ```text
//! ray valid (no NaN among t min, t max, origin, direction; t min <= t max):
//!     q = AllocateRayQuery(flags); TraceRayInline(q, structure, flags, mask, ray)
//!     while Proceed(q) {}      (triangles only, all opaque: no candidate to look at)
//!     hit = CommittedStatus(q) == triangle
//!     t = CommittedRayT(q)    (when an output gives it)
//! else: a miss
//! ```
//!
//! A site with a candidate body is a loop the program's own control flow makes
//! ([`sites`]' substitution); each synthetic instruction of it does one step, under its
//! lane guard:
//!
//! ```text
//! E (Trace):          q = AllocateRayQuery(flags); traced = guard and ray valid;
//!                     where traced: TraceRayInline(q, ...)
//! P (Proceed):        flag = traced and Proceed(q)        (in every lane)
//! P' (Candidate):     candidate registers and fields from q's candidate getters -> C
//! J (Commit):         where the decision register holds a commit value:
//!                     CommitNonOpaqueTriangleHit(q)        -> P
//! X' (Committed):     outputs and committed fields from q's committed getters, the
//!                     outputs' values at E where it missed -> X
//! ```

use super::super::sites::{self, Kind, Meaning, RTAS_VIEWS, SLOT_RT_COUNTS, SLOT_RTAS, SAMPLE_DWORDS, SAMPLE_SITES, SAMPLES_AT, SAMPLES_KEPT, SITE_SAMPLES, Synthetic, Tmin, USER_RTAS};
use super::{Attr, Bin, Cast, Inst, Lower, Reg, Shader, Term, V, Why, pred};
use crate::native::RootType;

/// PS5-Pro-style foliage alpha testing in RT sun-shadow traces (`VICTORY_SUN_ALPHA_RT=1`).
#[path = "sun_alpha.rs"]
pub(in crate::emit) mod sun_alpha;

/// `RAY_FLAG_FORCE_OPAQUE` (`0x1`): skip candidate alpha-test loops when
/// fast lighting forces GI rays opaque.
const RAY_FLAG_FORCE_OPAQUE: u32 = 0x1;
/// `RAY_FLAG_FORCE_NON_OPAQUE` (`0x2`): cleared when `RAY_FLAG_FORCE_OPAQUE` is forced.
const RAY_FLAG_FORCE_NON_OPAQUE: u32 = 0x2;
/// `RAY_FLAG_CULL_NON_OPAQUE` (`0x80`): cleared when `RAY_FLAG_FORCE_OPAQUE` is forced.
const RAY_FLAG_CULL_NON_OPAQUE: u32 = 0x80;
/// `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`): all BLASes built by
/// `victory-gpu::rt` contain triangle geometry only (no procedural AABBs), so
/// setting this static flag lets the GPU driver/RT cores take the hardware
/// triangle-only traversal fast path.
const RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES: u32 = 0x200;

/// Default maximum `RayQuery::Proceed()` iterations in an opaque walk loop
/// (`VICTORY_RAY_PROCEED_LIMIT`; `0` disables the cap).
pub const DEFAULT_RAY_PROCEED_LIMIT: u32 = 512;

/// Maximum `RayQuery::Proceed()` iterations emitted in an inline ray query loop
/// (`VICTORY_RAY_PROCEED_LIMIT`, default 512; `0` = unbounded).
pub fn ray_proceed_limit() -> u32 {
    static LIMIT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        parse_ray_proceed_limit(std::env::var("VICTORY_RAY_PROCEED_LIMIT").ok().as_deref())
    })
}

fn parse_ray_proceed_limit(value: Option<&str>) -> u32 {
    match value.map(str::trim) {
        None | Some("") => DEFAULT_RAY_PROCEED_LIMIT,
        Some(s) => s.parse::<u32>().unwrap_or(DEFAULT_RAY_PROCEED_LIMIT),
    }
}

/// Optional fast-lighting ray-tracing codegen hook (`VICTORY_FAST_LIGHTING=1`).
/// When enabled, GI/lighting ray queries can cap `TMax` and force opaque traversal
/// to avoid heavy candidate alpha-test loops.
pub fn fast_lighting() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse_opt_in_bool(std::env::var("VICTORY_FAST_LIGHTING").ok().as_deref()))
}

fn parse_opt_in_bool(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .is_some_and(|s| s == "1" || s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("on"))
}

fn parse_positive_f32(value: Option<&str>) -> Option<f32> {
    value
        .map(str::trim)
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
}

/// Optional GI/lighting `TMax` cap in world units (`VICTORY_RT_GI_TMAX`; defaults
/// to `20.0` when `VICTORY_FAST_LIGHTING=1` and unset).
pub fn rt_gi_tmax() -> Option<f32> {
    static CAP: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        if !fast_lighting() {
            return None;
        }
        match std::env::var("VICTORY_RT_GI_TMAX").ok().as_deref().map(str::trim) {
            None | Some("") => Some(20.0),
            Some("0") => None,
            other => parse_positive_f32(other).or(Some(20.0)),
        }
    })
}

/// Optional reflection `TMax` cap in world units (`VICTORY_RT_REFL_TMAX`; defaults
/// to `40.0` when `VICTORY_FAST_LIGHTING=1` and unset).
pub fn rt_refl_tmax() -> Option<f32> {
    static CAP: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        if !fast_lighting() {
            return None;
        }
        match std::env::var("VICTORY_RT_REFL_TMAX").ok().as_deref().map(str::trim) {
            None | Some("") => Some(40.0),
            Some("0") => None,
            other => parse_positive_f32(other).or(Some(40.0)),
        }
    })
}

/// Whether `VICTORY_FAST_LIGHTING=1` forces `RAY_FLAG_FORCE_OPAQUE` on GI rays
/// (`VICTORY_RT_GI_FORCE_OPAQUE`; default ON while `VICTORY_FAST_LIGHTING=1`,
/// `0` disables).
pub fn rt_gi_force_opaque() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        fast_lighting()
            && !std::env::var("VICTORY_RT_GI_FORCE_OPAQUE")
                .ok()
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
    })
}

/// Computes a deterministic cache-key payload when any RT fast-path knob
/// differs from its compiled default, so shader cache keys never return stale
/// DXIL when `VICTORY_FAST_LIGHTING`, `VICTORY_RT_*`, or `VICTORY_RAY_PROCEED_LIMIT`
/// change. Returns `None` under stock defaults so existing cache keys stay untouched.
pub(in crate::emit) fn rt_cache_key_override() -> Option<(bool, u32, u32, bool, u32)> {
    let fast = fast_lighting();
    let gi_tmax = rt_gi_tmax().map_or(0u32, f32::to_bits);
    let refl_tmax = rt_refl_tmax().map_or(0u32, f32::to_bits);
    let gi_opaque = rt_gi_force_opaque();
    let limit = ray_proceed_limit();
    if !fast && limit == DEFAULT_RAY_PROCEED_LIMIT {
        return None;
    }
    Some((fast, gi_tmax, refl_tmax, gi_opaque, limit))
}

const RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH: u32 = 0x4;
const RAY_FLAG_CULL_OPAQUE: u32 = 0x40;

/// Role of a listed ray-query program for fast-lighting adjustments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RayRole {
    Lighting,
    AlphaGather,
    /// Reserved for reflection ray-query hashes once listed in `sites/table.rs`.
    #[allow(dead_code)]
    Reflections,
    Other,
}

/// Classifies a listed ray-query program hash into its fast-lighting role.
pub(super) fn ray_role(hash: u64) -> RayRole {
    match hash {
        // CS_Primary_GatherVBuffer_WithFar, probe gather twin, screen-probe ray binning.
        0x3592_426e_3e91_42d8 | 0xb58e_b3ca_6ee4_6427 | 0xf22a_76fc_b967_ee59 => RayRole::Lighting,
        // CS_GatherAlphaVBuffer_WithFar.
        0x36f0_4a4e_d0ad_1d9b => RayRole::AlphaGather,
        _ => RayRole::Other,
    }
}

/// Returns true for auxiliary back-face volume queries (`Commit::Ne(0xfe)`,
/// `mask == 0xff`, `RAY_FLAG_FORCE_NON_OPAQUE`), which must enter the candidate
/// body on front faces to record front-face `t` in side VGPRs and only commit
/// back faces. Forcing `RAY_FLAG_FORCE_OPAQUE` on such a site would auto-commit
/// the front face and corrupt the volume query.
pub(super) fn is_backface_volume_site(site: &sites::Site) -> bool {
    site.body
        .as_ref()
        .is_some_and(|b| matches!(b.commit, sites::Commit::Ne(0xfe)))
        && site.mask == 0xff
        && (site.flags & RAY_FLAG_FORCE_NON_OPAQUE) != 0
}

/// Computes the effective ray flags and optional `TMax` cap for a site under the
/// current fast-lighting switches.
pub(super) fn effective_ray_params(
    hash: u64,
    base_flags: u32,
    is_backface_volume: bool,
    fast: bool,
    gi_tmax: Option<f32>,
    refl_tmax: Option<f32>,
    gi_force_opaque: bool,
) -> (u32, Option<f32>) {
    let mut flags = base_flags | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES;
    if !fast {
        return (flags, None);
    }
    let role = ray_role(hash);
    if gi_force_opaque && !is_backface_volume && role == RayRole::Lighting {
        flags = (flags & !(RAY_FLAG_FORCE_NON_OPAQUE | RAY_FLAG_CULL_NON_OPAQUE))
            | RAY_FLAG_FORCE_OPAQUE;
    }
    let cap = match role {
        RayRole::Lighting => gi_tmax,
        RayRole::AlphaGather => gi_tmax.map(|c| c.min(14.0)),
        RayRole::Reflections => refl_tmax,
        RayRole::Other => None,
    };
    (flags, cap)
}

/// Emits a bounded `RayQuery::Proceed()` loop starting from `trace` and exiting
/// to `done`. When `limit > 0`, an `i32` induction PHI counts iterations from 0
/// and invokes `dx.op.rayQuery_Abort` (opcode 181) if `Proceed()` is still true
/// once `limit` iterations have executed; `limit == 0` emits the unbounded loop.
pub(super) fn emit_proceed_loop(
    s: &mut Shader,
    trace: usize,
    walk: usize,
    done: usize,
    rq: V,
    limit: u32,
) {
    let (i1, i32t, void) = (s.t.i1, s.t.i32, s.t.void);
    s.m.terminate(trace, Term::Br(walk));
    if limit == 0 {
        // Every candidate is an opaque triangle: nothing to decide between the steps.
        let more = s.op(walk, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
        s.m.terminate(walk, Term::CondBr(more, walk, done));
        return;
    }
    let iter = s.m.phi(walk, i32t);
    let zero = s.m.i32(0);
    let one = s.m.i32(1);
    let cap = s.m.i32(limit);
    let more = s.op(walk, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
    let next = s.m.bin(walk, Bin::Add, iter, one);
    s.m.set_phi(iter, vec![(zero, trace), (next, walk)]);
    let under = s.m.cmp(walk, pred::IULT, next, cap);
    let cont = s.m.bin(walk, Bin::And, more, under);
    let check_abort = s.m.new_block();
    let abort_blk = s.m.new_block();
    s.m.terminate(walk, Term::CondBr(cont, walk, check_abort));
    // If Proceed() still wanted another step after hitting the iteration cap,
    // abort the query cleanly before reading its committed state.
    s.m.terminate(check_abort, Term::CondBr(more, abort_blk, done));
    s.op(abort_blk, "rayQuery_Abort", Attr::NoUnwind, void, 181, &[rq]);
    s.m.terminate(abort_blk, Term::Br(done));
}

/// Applies an optional `TMax` cap safely: `min(tmax, max(cap, tmin))` so that a
/// valid ray with `tmin <= tmax` never becomes invalid (`tmin > tmax`).
pub(super) fn cap_ray_tmax(s: &mut Shader, c: usize, tmin: V, tmax: V, cap: Option<f32>) -> V {
    let Some(cap) = cap else {
        return tmax;
    };
    let f32t = s.t.f32;
    let cap_v = s.m.f32(cap.to_bits());
    // dx.op.binary.f32: 35 = FMax, 36 = FMin.
    let safe_cap = s.op(c, "binary.f32", Attr::ReadNone, f32t, 35, &[cap_v, tmin]);
    s.op(c, "binary.f32", Attr::ReadNone, f32t, 36, &[tmax, safe_cap])
}

/// What [`Lower::ray_query`] gives.
struct Traced {
    /// Whether it hit (false in lanes it does not run).
    hit: V,
    /// The committed t (0 where it did not hit), when the site gives it.
    t: Option<V>,
}

/// A site's structure and ray ([`Lower::site_ray`]).
struct Ray {
    handle: V,
    tmax: V,
    origin: [V; 3],
    direction: [V; 3],
    tmin: V,
    /// As dwords: origin, direction, t min, t max.
    ray: [V; 8],
}

/// The query of a site with a candidate body, from its trace at E to its committed hit at
/// X' ([`Kind::Trace`]).
pub(super) struct OpenQuery {
    rq: V,
    /// Whether the lane traced (in E's guard, with a valid ray).
    traced: V,
    /// The ray as traced, as dwords: origin, direction, t min, t max.
    ray: [V; 8],
    /// Optional sun-trace alpha-test state captured at E (`VICTORY_SUN_ALPHA_RT=1`).
    sun_alpha: Option<sun_alpha::SiteSunAlpha>,
    /// True when DXR guarantees a single `Proceed()` inside `ray_trace` finishes
    /// traversal with zero candidates (`SKIP_PROCEDURAL` + `CULL_NON_OPAQUE` or
    /// `FORCE_OPAQUE && !FORCE_NON_OPAQUE`), letting `ray_proceed` fold to 0.
    single_proceed: bool,
}

/// Validate, trace and sample the same interval in both traversal paths.
/// Ordered <= maps -0 to +0 and leaves NaNs for ray_valid to reject.
pub(super) fn clamp_tmin(s: &mut super::Shader, c: usize, bits: V) -> V {
    let t = s.m.cast(c, Cast::Bitcast, bits, s.t.f32);
    let zero = s.m.f32(0);
    let non_positive = s.m.cmp(c, pred::OLE, t, zero);
    let zero_bits = s.m.i32(0);
    s.m.select(c, non_positive, zero_bits, bits)
}

impl<'a> Lower<'a> {
    /// A synthetic instruction of [`sites`].
    pub(super) fn synthetic(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic) -> Result<(), Why> {
        let site = sites::site(s.site).ok_or("a ray-query site not in the table")?;
        match s.kind {
            Kind::Init => {
                let zero = self.s.m.i32(0);
                for reg in s.spares() {
                    self.write_placed(inst, reg, zero, None);
                }
                Ok(())
            }
            Kind::Query => {
                let guard = self.guard(b, i)?;
                let q = self.ray_query(inst, s, site, guard)?;
                for &(reg, meaning) in site.outputs {
                    let v = self.output(inst, reg, meaning, q.hit, q.t)?;
                    self.write_placed(inst, Reg::V(reg), v, guard);
                }
                Ok(())
            }
            Kind::Trace => self.ray_trace(inst, b, i, s, site),
            Kind::Proceed => self.ray_proceed(inst, s),
            Kind::Candidate => self.ray_candidate(inst, b, i, s, site),
            Kind::Commit => self.ray_commit(inst, b, i, s, site),
            Kind::Committed => self.ray_committed(inst, b, i, s, site),
        }
    }

    /// The value of output `reg` with this meaning after the query: `hit` and the committed
    /// t (when the site gives it), the register's value at E read from `inst`.
    fn output(&mut self, inst: &Inst, reg: u8, meaning: Meaning, hit: V, t: Option<V>) -> Result<V, Why> {
        let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
        Ok(match meaning {
            Meaning::Hit => self.s.m.select(self.cur, hit, one, zero),
            Meaning::Zero => zero,
            Meaning::CommittedTOrEntry => {
                let entry = inst.read(Reg::V(reg)).ok_or("an unread committed-t output")?;
                let entry = self.i32_of(entry)?;
                let t = t.ok_or("a committed-t output without the query's t")?;
                let t = self.as_int(t);
                self.s.m.select(self.cur, hit, t, entry)
            }
            _ => return Err("an output a query without a candidate body cannot give"),
        })
    }

    /// The query of site `s` in the lanes `guard` lets through ([`Traced`]). Ends in a block
    /// of its own (`self.cur`).
    fn ray_query(&mut self, inst: &Inst, s: Synthetic, site: &sites::Site, guard: Option<V>) -> Result<Traced, Why> {
        let (mut eff_flags, tmax_cap) = effective_ray_params(
            super::super::by_hash::current_hash(),
            site.flags,
            is_backface_volume_site(site),
            fast_lighting(),
            rt_gi_tmax(),
            rt_refl_tmax(),
            rt_gi_force_opaque(),
        );
        let (i1, i32t, f32t, void) = (self.s.t.i1, self.s.t.i32, self.s.t.f32, self.s.t.void);
        let fls = self.s.m.bool(false);
        let no_t = self.s.m.f32(0);
        // Body-less queries never invoke CommitNonOpaqueTriangleHit:
        // - If CULL_OPAQUE + SKIP_PROCEDURAL without FORCE_OPAQUE, every geometry
        //   is either culled or non-opaque (never committed) -> guaranteed miss,
        //   skipping site_ray validation, BVH traversal, and Proceed() blocks.
        // - Otherwise, cull non-opaque triangles in hardware so traversal ends
        //   in a single Proceed() without bouncing non-opaque hits back to SIMT.
        let force_opaque = (eff_flags & RAY_FLAG_FORCE_OPAQUE) != 0;
        let cull_opaque = (eff_flags & RAY_FLAG_CULL_OPAQUE) != 0;
        if !force_opaque && cull_opaque && (eff_flags & RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES) != 0 {
            return Ok(Traced { hit: fls, t: site.needs_t().then_some(no_t) });
        }
        let Ray { handle, tmax, origin, direction, tmin, ray: _ } = self.site_ray(inst, s, site)?;
        let gate = self.begin_guarded(guard);
        let c = self.cur;
        let valid = self.ray_valid(tmin, tmax, origin, direction);
        let (trace, done, join) =
            (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(valid, trace, join));
        if !force_opaque {
            eff_flags |= RAY_FLAG_CULL_NON_OPAQUE;
        }
        // Boolean occlusion/shadow queries that only test hit/miss can terminate on
        // the very first hit in hardware (`RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH`).
        if !site.needs_t()
            && site.loads.is_empty()
            && site.outputs.iter().all(|o| matches!(o.1, Meaning::Hit | Meaning::Instance | Meaning::Zero))
        {
            eff_flags |= RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH;
        }
        let trace_tmax = cap_ray_tmax(&mut self.s, trace, tmin, tmax, tmax_cap);
        let flags = self.s.m.i32(eff_flags);
        let rq = self.s.op(trace, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
        let mask = self.s.m.i32(site.mask);
        let mut args = vec![rq, handle, flags, mask];
        args.extend(origin);
        args.push(tmin);
        args.extend(direction);
        args.push(trace_tmax);
        self.s.op(trace, "rayQuery_TraceRayInline", Attr::NoUnwind, void, 179, &args);
        // DXR guarantees a single `Proceed()` finishes traversal whenever procedural
        // primitives are skipped and non-opaque hits are either culled or forced opaque
        // (without FORCE_NON_OPAQUE); skip the walk loop, counter PHI, and abort blocks.
        let single_proceed = (eff_flags & RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES) != 0
            && ((eff_flags & RAY_FLAG_CULL_NON_OPAQUE) != 0
                || ((eff_flags & RAY_FLAG_FORCE_OPAQUE) != 0
                    && (eff_flags & RAY_FLAG_FORCE_NON_OPAQUE) == 0));
        if single_proceed {
            self.s.op(trace, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
            self.s.m.terminate(trace, Term::Br(done));
        } else {
            let walk = self.s.m.new_block();
            emit_proceed_loop(&mut self.s, trace, walk, done, rq, ray_proceed_limit());
        }
        let status = self.s.op(done, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
        // (COMMITTED_TRIANGLE_HIT)
        let one = self.s.m.i32(1);
        let hit = self.s.m.cmp(done, pred::EQ, status, one);
        // (CommittedRayT)
        let t = site.needs_t().then(|| self.s.op(done, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 200, &[rq]));
        self.s.m.terminate(done, Term::Br(join));
        self.cur = join;
        let phi = self.s.m.phi(join, i1);
        self.s.m.set_phi(phi, vec![(hit, done), (fls, c)]);
        let mut values = vec![(phi, fls)];
        if let Some(t) = t {
            let phi_t = self.s.m.phi(join, f32t);
            self.s.m.set_phi(phi_t, vec![(t, done), (no_t, c)]);
            values.push((phi_t, no_t));
        }
        let out = self.end_guarded(gate, &values);
        Ok(Traced { hit: out[0], t: t.map(|_| out[1]) })
    }

    /// The structure site `s` traces against and its ray, as `inst` (at E) reads them.
    fn site_ray(&mut self, inst: &Inst, s: Synthetic, site: &sites::Site) -> Result<Ray, Why> {
        let k = sites::view_slot(s.site).ok_or("a ray-query site not in the table")?;
        if k >= u32::from(RTAS_VIEWS) {
            return Err("more structure views in a program than structure slots");
        }
        // The structure the site's view names: the host's, bound at `t<SLOT_RTAS + k>`; the
        // user-data dword tells the host which view that is.
        let (slot, dword) = self.rtas_view(site.view)?;
        self.host_word(RootType::Other(USER_RTAS + k), slot, dword);
        let handle = self.s.rtas_handle(SLOT_RTAS + k as u8);
        let mut bits = Vec::with_capacity(8);
        for &r in &site.ray {
            let v = inst.read(Reg::V(r)).ok_or("an unread ray register")?;
            bits.push(self.i32_of(v)?);
        }
        let tmin_bits = match site.tmin {
            Tmin::Const(f) => self.s.m.i32(if f <= 0.0 { 0 } else { f.to_bits() }),
            Tmin::Reg { reg, .. } => {
                let v = inst.read(Reg::V(reg)).ok_or("an unread t min register")?;
                let bits = self.i32_of(v)?;
                clamp_tmin(&mut self.s, self.cur, bits)
            }
        };
        bits.push(tmin_bits);
        let x: Vec<V> = bits.iter().map(|&b| self.as_float(b)).collect();
        Ok(Ray {
            handle,
            tmax: x[0],
            origin: [x[1], x[2], x[3]],
            direction: [x[4], x[5], x[6]],
            tmin: x[7],
            // (as samples keep it: origin, direction, t min, t max)
            ray: [bits[1], bits[2], bits[3], bits[4], bits[5], bits[6], bits[7], bits[0]],
        })
    }

    /// Whether the ray is valid: every input ordered, t min <= t max (in `self.cur`).
    /// t min <= t max is compared on the endpoints' bits (as ordered integers, -0 taken as +0),
    /// so the guard agrees with the range the host traces even where the GPU's float compare
    /// flushes subnormals to zero (SousaTrashBin/victory 188da6b, victory #4550).
    fn ray_valid(&mut self, tmin: V, tmax: V, origin: [V; 3], direction: [V; 3]) -> V {
        let c = self.cur;
        // `site_ray` clamps `tmin` via `clamp_tmin` (or `Tmin::Const`), so non-NaN
        // `tmin` is always `>= +0.0` (never `-0.0` or negative), making its raw
        // IEEE-754 bits identical to `order_key(tmin)`.
        let lo = self.s.m.cast(c, Cast::Bitcast, tmin, self.s.t.i32);
        let hi = self.order_key(tmax);
        let in_order = self.s.m.cmp(c, pred::SLE, lo, hi);
        let ordered = self.s.m.cmp(c, pred::ORD, tmin, tmax);
        let mut valid = self.s.m.bin(c, Bin::And, ordered, in_order);
        for &v in origin.iter().chain(&direction) {
            let ordered = self.s.m.cmp(c, pred::ORD, v, v);
            valid = self.s.m.bin(c, Bin::And, valid, ordered);
        }
        // Reject zero-length directions `(±0, ±0, ±0)`, which produce ±Inf reciprocals
        // in BVH slab tests and can trigger pathological traversal walks.
        let i32t = self.s.t.i32;
        let dx = self.s.m.cast(c, Cast::Bitcast, direction[0], i32t);
        let dy = self.s.m.cast(c, Cast::Bitcast, direction[1], i32t);
        let dz = self.s.m.cast(c, Cast::Bitcast, direction[2], i32t);
        let dxy = self.s.m.bin(c, Bin::Or, dx, dy);
        let dxyz = self.s.m.bin(c, Bin::Or, dxy, dz);
        let abs_mask = self.s.m.i32(0x7fff_ffff);
        let dmag = self.s.m.bin(c, Bin::And, dxyz, abs_mask);
        let zero = self.s.m.i32(0);
        let dir_nz = self.s.m.cmp(c, pred::NE, dmag, zero);
        self.s.m.bin(c, Bin::And, valid, dir_nz)
    }

    /// `v`'s bits as an i32 that orders as the float does (in `self.cur`): -0 becomes +0, a
    /// negative value's magnitude bits are flipped so it sorts below every positive one.
    fn order_key(&mut self, v: V) -> V {
        let c = self.cur;
        let i32t = self.s.t.i32;
        let bits = self.s.m.cast(c, Cast::Bitcast, v, i32t);
        let neg_zero = self.s.m.i32((-0.0_f32).to_bits());
        let zero = self.s.m.i32(0);
        let is_neg_zero = self.s.m.cmp(c, pred::EQ, bits, neg_zero);
        let bits = self.s.m.select(c, is_neg_zero, zero, bits);
        let k31 = self.s.m.i32(31);
        let sign = self.s.m.bin(c, Bin::AShr, bits, k31);
        let low = self.s.m.i32(0x7fff_ffff);
        let flip = self.s.m.bin(c, Bin::And, sign, low);
        self.s.m.bin(c, Bin::Xor, bits, flip)
    }

    /// The root parameter slot and table dword of the structure view the scalar load at
    /// `offset` reads (as `Self::view_address` takes it).
    fn rtas_view(&mut self, offset: usize) -> Result<(u8, u32), Why> {
        let at = self
            .x
            .p
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, block)| block.insts.iter().position(|i| i.machine.offset == offset).map(|i| (b, i)))
            .ok_or("a ray-query site's structure view load is gone")?;
        let a = self.scalar.get(&at).copied().ok_or("an untracked structure view load")?;
        let rp = *self.x.native.layout.get(a.param).ok_or("a structure view not in a table")?;
        if rp.root != RootType::Table || a.dynamic.is_some() || a.offset % 32 != 0 {
            return Err("a structure view not at a fixed place of a table");
        }
        Ok((rp.slot, a.offset / 4))
    }

    /// A site with a candidate body, at E: allocates its query and traces the ray in the
    /// lanes of the guard whose ray is valid; diagnostics builds count them.
    fn ray_trace(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let guard = self.guard(b, i)?;
        let Ray { handle, tmax, origin, direction, tmin, ray } = self.site_ray(inst, s, site)?;
        let (i32t, void) = (self.s.t.i32, self.s.t.void);
        let c = self.cur;
        let (mut eff_flags, tmax_cap) = effective_ray_params(
            super::super::by_hash::current_hash(),
            site.flags,
            is_backface_volume_site(site),
            fast_lighting(),
            rt_gi_tmax(),
            rt_refl_tmax(),
            rt_gi_force_opaque(),
        );
        let sun_alpha = self.prepare_sun_alpha(b, i, s);
        // Occlusion-only candidate-body queries (boolean hit/miss with no t/loads/pair
        // and no sun-alpha continuation) can end BVH search on the first committed hit.
        if !is_backface_volume_site(site)
            && sun_alpha.is_none()
            && !site.needs_t()
            && site.loads.is_empty()
            && site.pair.is_none()
            && site.outputs.iter().all(|o| matches!(o.1, Meaning::Hit | Meaning::Instance | Meaning::Zero))
        {
            eff_flags |= RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH;
        }
        let flags = self.s.m.i32(eff_flags);
        let rq = self.s.op(c, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
        let valid = self.ray_valid(tmin, tmax, origin, direction);
        let traced = match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, valid),
            None => valid,
        };
        let (trace, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(traced, trace, join));
        let trace_tmax = cap_ray_tmax(&mut self.s, trace, tmin, tmax, tmax_cap);
        let mask = self.s.m.i32(site.mask);
        let mut args = vec![rq, handle, flags, mask];
        args.extend(origin);
        args.push(tmin);
        args.extend(direction);
        args.push(trace_tmax);
        self.s.op(trace, "rayQuery_TraceRayInline", Attr::NoUnwind, void, 179, &args);
        let single_proceed = sun_alpha.is_none()
            && !is_backface_volume_site(site)
            && (eff_flags & RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES) != 0
            && ((eff_flags & RAY_FLAG_CULL_NON_OPAQUE) != 0
                || ((eff_flags & RAY_FLAG_FORCE_OPAQUE) != 0
                    && (eff_flags & RAY_FLAG_FORCE_NON_OPAQUE) == 0));
        if single_proceed {
            self.s.op(trace, "rayQuery_Proceed.i1", Attr::NoUnwind, self.s.t.i1, 180, &[rq]);
        }
        if sites::counted() {
            self.body_count(trace, s, 0);
        }
        self.s.m.terminate(trace, Term::Br(join));
        self.cur = join;
        // Initialize mutable per-lane active proceed flag from `traced` (or 0 when
        // `single_proceed` already completed traversal in hardware).
        let active = if single_proceed {
            self.s.m.i32(0)
        } else {
            self.s.m.cast(join, Cast::ZExt, traced, i32t)
        };
        self.write_placed(inst, s.proceed(), active, None);
        self.ray_queries.insert(s.site, OpenQuery { rq, traced, ray, sun_alpha, single_proceed });
        Ok(())
    }

    /// The query of a site with a candidate body (its [`Kind::Trace`] came first: E
    /// dominates the loop).
    fn open_query(&self, s: Synthetic) -> Result<(V, V, [V; 8]), Why> {
        let q = self.ray_queries.get(&s.site).ok_or("a ray query used before its trace")?;
        Ok((q.rq, q.traced, q.ray))
    }

    /// At the loop head: the proceed flag, 1 where the query has a candidate (in the lanes
    /// still active), else 0, in every lane; diagnostics builds count the candidates.
    fn ray_proceed(&mut self, inst: &Inst, s: Synthetic) -> Result<(), Why> {
        let q = self.ray_queries.get(&s.site).ok_or("a ray query used before its trace")?;
        if q.single_proceed {
            let zero = self.s.m.i32(0);
            self.write_placed(inst, s.proceed(), zero, None);
            return Ok(());
        }
        let rq = q.rq;
        let prev_flag = inst.read(s.proceed()).ok_or("an unread proceed flag")?;
        let prev_flag = self.i32_of(prev_flag)?;
        let (i1, i32t) = (self.s.t.i1, self.s.t.i32);
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let active = self.s.m.cmp(c, pred::NE, prev_flag, zero);
        let (step, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(active, step, join));
        let more = self.s.op(step, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
        let fls = self.s.m.bool(false);
        let mut into = vec![(fls, c), (more, step)];
        if sites::counted() {
            let count = self.s.m.new_block();
            self.s.m.terminate(step, Term::CondBr(more, count, join));
            self.body_count(count, s, 1);
            self.s.m.terminate(count, Term::Br(join));
            into.push((more, count));
        } else {
            self.s.m.terminate(step, Term::Br(join));
        }
        self.cur = join;
        let phi = self.s.m.phi(join, i1);
        self.s.m.set_phi(phi, into);
        let flag = self.s.m.cast(join, Cast::ZExt, phi, i32t);
        self.write_placed(inst, s.proceed(), flag, None);
        Ok(())
    }
}

impl Shader {
    /// The field registers' values from the query's getters (`committed`: the committed
    /// hit's, else the candidate's), in [`sites::Field::slot`] order, in block `c`.
    /// Only emits getters for slots set in `mask` (unmasked slots get 0); returns
    /// `(fields, raw_geometry)` where `raw_geometry` is the unshifted GeometryIndex
    /// (opcode 203/209) so callers never emit a duplicate GeometryIndex getter.
    fn query_fields_masked(
        &mut self,
        c: usize,
        rq: V,
        committed: bool,
        mask: u8,
        need_raw_geom: bool,
    ) -> (Vec<V>, V) {
        let i32t = self.t.i32;
        let zero = self.m.i32(0);
        // (Candidate / Committed InstanceID, InstanceContributionToHitGroupIndex,
        // InstanceIndex, GeometryIndex, PrimitiveIndex)
        let ops: [(u32, u32); 5] = [(202, 208), (214, 215), (201, 207), (203, 209), (204, 210)];
        let mut out = Vec::with_capacity(ops.len());
        let mut raw_geom = zero;
        for (slot, &(candidate, commit)) in ops.iter().enumerate() {
            let want = (mask & (1u8 << slot)) != 0 || (slot == 3 && need_raw_geom);
            if !want {
                out.push(zero);
                continue;
            }
            let op = if committed { commit } else { candidate };
            let raw = self.op(c, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, op, &[rq]);
            if slot == 3 {
                raw_geom = raw;
                if (mask & (1u8 << 3)) != 0 {
                    // (the geometry's word holds its index from bit 8)
                    let eight = self.m.i32(8);
                    out.push(self.m.bin(c, Bin::Shl, raw, eight));
                } else {
                    out.push(zero);
                }
            } else {
                out.push(raw);
            }
        }
        (out, raw_geom)
    }

    /// The triangle's barycentrics (`committed`: the committed hit's), in block `c`.
    fn query_barycentrics(&mut self, c: usize, rq: V, committed: bool) -> [V; 2] {
        let f32t = self.t.f32;
        let op = if committed { 194 } else { 193 };
        let (i, j) = (self.m.i8(0), self.m.i8(1));
        let bi = self.op(c, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, op, &[rq, i]);
        let bj = self.op(c, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, op, &[rq, j]);
        [bi, bj]
    }

    /// Reads the completed query only for traced lanes. Status and RayT are
    /// valid on a miss, while triangle and instance getters require a committed hit.
    #[allow(clippy::too_many_arguments)]
    fn committed_record_masked(
        &mut self,
        entry: usize,
        run: V,
        rq: V,
        needs_bary: bool,
        needs_t: bool,
        needs_front: bool,
        needs_raw_geom: bool,
        field_mask: u8,
    ) -> (usize, Vec<V>) {
        let test = self.m.new_block();
        let join = self.m.new_block();
        self.m.terminate(entry, Term::CondBr(run, test, join));
        let (i1, i32t, f32t) = (self.t.i1, self.t.i32, self.t.f32);
        let (fls, zero, no_t) = (self.m.bool(false), self.m.i32(0), self.m.f32(0));
        let status = self.op(test, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
        let one = self.m.i32(1); // COMMITTED_TRIANGLE_HIT
        let hit = self.m.cmp(test, pred::EQ, status, one);
        let t = if needs_t {
            self.op(test, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 200, &[rq])
        } else {
            no_t
        };
        let needs_read = needs_front || needs_bary || needs_raw_geom || field_mask != 0;
        if !needs_read {
            self.m.terminate(test, Term::Br(join));
            let hit_phi = self.m.phi(join, i1);
            self.m.set_phi(hit_phi, vec![(hit, test), (fls, entry)]);
            let t_val = if needs_t {
                let p = self.m.phi(join, f32t);
                self.m.set_phi(p, vec![(t, test), (no_t, entry)]);
                p
            } else {
                no_t
            };
            return (join, vec![hit_phi, t_val, fls, zero, zero, zero, zero, zero, zero]);
        }
        let read = self.m.new_block();
        self.m.terminate(test, Term::CondBr(hit, read, join));

        let front = if needs_front {
            self.op(read, "rayQuery_StateScalar.i1", Attr::ReadOnly, i1, 192, &[rq])
        } else {
            fls
        };
        let (fields, geometry) =
            self.query_fields_masked(read, rq, true, field_mask, needs_raw_geom);
        let mut values = vec![
            (hit, fls, fls),
            (t, t, no_t),
            (front, fls, fls),
            (geometry, zero, zero),
        ];
        if needs_bary {
            values.extend(self.query_barycentrics(read, rq, true).map(|v| (v, no_t, no_t)));
        }
        values.extend(fields.into_iter().map(|v| (v, zero, zero)));
        self.m.terminate(read, Term::Br(join));

        let mut out = Vec::with_capacity(values.len());
        for (v, miss, default) in values {
            let phi = self.m.phi(join, self.m.type_of(v));
            self.m.set_phi(phi, vec![(v, read), (miss, test), (default, entry)]);
            out.push(phi);
        }
        (join, out)
    }
}

impl<'a> Lower<'a> {

    /// The hit kind of a triangle hit: 0xFE front face, 0xFF back face.
    fn hit_kind(&mut self, c: usize, front: V) -> V {
        let (f, k) = (self.s.m.i32(0xFE), self.s.m.i32(0xFF));
        self.s.m.select(c, front, f, k)
    }

    /// At P', under the guard: the candidate registers and the candidate's field registers.
    fn ray_candidate(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let body = site.body.as_ref().ok_or("a candidate at a site without a body")?;
        let (rq, _, _) = self.open_query(s)?;
        let (i1, f32t) = (self.s.t.i1, self.s.t.f32);
        let guard = self.guard(b, i)?;
        let gate = self.begin_guarded(guard);
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let needs_t = body.candidates.iter().any(|o| o.1 == Meaning::T);
        let needs_front = body.candidates.iter().any(|o| o.1 == Meaning::HitKind);
        let t = needs_t.then(|| self.s.op(c, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 199, &[rq]));
        let front = needs_front.then(|| self.s.op(c, "rayQuery_StateScalar.i1", Attr::ReadOnly, i1, 191, &[rq]));
        let bary = body
            .candidates
            .iter()
            .any(|o| matches!(o.1, Meaning::BaryI | Meaning::BaryJ))
            .then(|| self.s.query_barycentrics(c, rq, false));
        let mut regs = Vec::new();
        let mut values = Vec::new();
        for &(reg, meaning) in body.candidates {
            let v = match meaning {
                Meaning::T => self.as_int(t.ok_or("candidate t not read")?),
                Meaning::HitKind => self.hit_kind(c, front.ok_or("candidate front not read")?),
                Meaning::Hit | Meaning::Instance => self.s.m.i32(1),
                Meaning::BaryI | Meaning::BaryJ => {
                    let [bi, bj] = bary.ok_or("barycentrics not read")?;
                    self.as_int(if meaning == Meaning::BaryI { bi } else { bj })
                }
                Meaning::Zero => zero,
                Meaning::CommittedTOrEntry => return Err("a candidate register the query cannot give"),
            };
            regs.push(Reg::V(reg));
            values.push((v, zero));
        }
        let mut cand_mask = 0u8;
        for &(_, field) in body.loads {
            if let Some(slot) = field.slot() {
                cand_mask |= 1u8 << slot;
            }
        }
        let (cand_fields, _) = self.s.query_fields_masked(c, rq, false, cand_mask, false);
        for (reg, v) in s.candidate_fields().into_iter().zip(cand_fields) {
            regs.push(reg);
            values.push((v, zero));
        }
        let out = self.end_guarded(gate, &values);
        for (reg, v) in regs.into_iter().zip(out) {
            self.write_placed(inst, reg, v, guard);
        }
        Ok(())
    }

    /// At J: `CommitNonOpaqueTriangleHit` where the decision register holds the commit
    /// value, under J's guard; diagnostics builds count the commits. For matched near
    /// sun-trace sites under `VICTORY_SUN_ALPHA_RT=1`, refines open material decisions
    /// with the PS5-Pro-style alpha test (continuation walks commit every active hit).
    fn ray_commit(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let body = site.body.as_ref().ok_or("a commit at a site without a body")?;
        let (rq, _, _) = self.open_query(s)?;
        let sun = self.ray_queries.get(&s.site).and_then(|q| q.sun_alpha);
        let void = self.s.t.void;
        let guard = self.guard(b, i)?;
        let d = inst.read(Reg::V(body.decision)).ok_or("an unread decision register")?;
        let d = self.i32_of(d)?;
        let c = self.cur;
        let (p, value) = match body.commit {
            sites::Commit::Eq(k) => (pred::EQ, k),
            sites::Commit::Ne(k) => (pred::NE, k),
        };
        let want = self.s.m.i32(value);
        let xbox_yes = self.s.m.cmp(c, p, d, want);
        let yes = match sun {
            None => match guard {
                Some(g) => self.s.m.bin(c, Bin::And, g, xbox_yes),
                None => xbox_yes,
            },
            Some(sun_alpha::SiteSunAlpha::Continuation) => {
                guard.unwrap_or_else(|| self.s.m.bool(true))
            }
            Some(sun_alpha::SiteSunAlpha::Near(params)) => {
                let gate = self.begin_guarded(guard);
                let fls = self.s.m.bool(false);
                let (after, decided) = sun_alpha::emit_sun_alpha_test(
                    &mut self.s,
                    self.cur,
                    rq,
                    xbox_yes,
                    params,
                    self.packed_shifts,
                );
                self.cur = after;
                self.end_guarded(gate, &[(decided, fls)])[0]
            }
        };
        let c = self.cur;
        let (commit, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(yes, commit, join));
        self.s.op(commit, "rayQuery_CommitNonOpaqueTriangleHit", Attr::NoUnwind, void, 182, &[rq]);
        if sites::counted() {
            self.body_count(commit, s, 2);
        }
        self.s.m.terminate(commit, Term::Br(join));
        self.cur = join;
        Ok(())
    }

    /// At X', under the guard: the outputs and the committed field registers from the
    /// committed hit, in lanes that traced; a miss elsewhere. Diagnostics builds count the
    /// hits and keep samples of them.
    fn ray_committed(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
        let (rq, traced, ray) = self.open_query(s)?;
        let i32t = self.s.t.i32;
        let guard = self.guard(b, i)?;
        let c = self.cur;
        let run = match guard {
            Some(g) => self.s.m.bin(c, Bin::And, g, traced),
            None => traced,
        };
        let counted = sites::counted();
        let needs_bary = site.outputs.iter().any(|o| matches!(o.1, Meaning::BaryI | Meaning::BaryJ));
        let needs_t = counted || site.needs_t();
        let needs_front = counted || site.outputs.iter().any(|o| o.1 == Meaning::HitKind);
        let needs_raw_geom = counted;
        let comm_mask = {
            let mut m = if counted { 0b10101u8 } else { 0u8 };
            for &(_, field) in site.loads {
                if let Some(slot) = field.slot() {
                    m |= 1u8 << slot;
                }
            }
            if let Some(partner_idx) = site.pair
                && let Some((psites, _)) = sites::program_sites(s.site)
                && let Some(partner) = psites.get(partner_idx)
            {
                for &(_, field) in partner.loads {
                    if let Some(slot) = field.slot() {
                        m |= 1u8 << slot;
                    }
                }
            }
            m
        };
        let (j, out) = self.s.committed_record_masked(
            c,
            run,
            rq,
            needs_bary,
            needs_t,
            needs_front,
            needs_raw_geom,
            comm_mask,
        );
        self.cur = j;
        let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
        let (hit, t, front, geometry) = (out[0], self.as_int(out[1]), out[2], out[3]);
        let bary: Vec<V> = out[4..4 + 2 * usize::from(needs_bary)].iter().map(|&v| self.as_int(v)).collect();
        let fields = &out[4 + 2 * usize::from(needs_bary)..];
        let kind = self.hit_kind(j, front);
        let (mut regs, mut vals) = (Vec::new(), Vec::new());
        for &(reg, meaning) in site.outputs {
            let at_e = |l: &mut Self| -> Result<V, Why> {
                let v = inst.read(Reg::V(reg)).ok_or("an unread output register")?;
                l.i32_of(v)
            };
            let v = match meaning {
                Meaning::Hit | Meaning::Instance => self.s.m.select(j, hit, one, zero),
                Meaning::Zero => zero,
                Meaning::CommittedTOrEntry => {
                    let e = at_e(self)?;
                    self.s.m.select(j, hit, t, e)
                }
                Meaning::HitKind => {
                    let e = at_e(self)?;
                    self.s.m.select(j, hit, kind, e)
                }
                Meaning::BaryI | Meaning::BaryJ => {
                    let e = at_e(self)?;
                    let v = bary[usize::from(meaning == Meaning::BaryJ)];
                    self.s.m.select(j, hit, v, e)
                }
                Meaning::T => return Err("an output the committed hit cannot give"),
            };
            regs.push(Reg::V(reg));
            vals.push(v);
        }
        for (slot, (reg, &v)) in s.committed_fields().into_iter().zip(fields.iter()).enumerate() {
            if (comm_mask & (1u8 << slot)) != 0 {
                regs.push(reg);
                vals.push(v);
            }
        }
        if sites::counted() {
            let (count, after) = (self.s.m.new_block(), self.s.m.new_block());
            self.s.m.terminate(j, Term::CondBr(hit, count, after));
            self.body_count(count, s, 3);
            self.s.m.terminate(count, Term::Br(after));
            self.cur = after;
            if s.site < SAMPLE_SITES {
                let front = self.s.m.cast(after, Cast::ZExt, front, i32t);
                let [index, id, primitive] = [fields[2], fields[0], fields[4]];
                let none = self.s.m.i32(0);
                let record: Vec<V> =
                    ray.iter().copied().chain([t, index, id, geometry, primitive, front, none, none]).collect();
                self.body_sample(s, hit, &record);
            }
        }
        for (reg, v) in regs.into_iter().zip(vals) {
            self.write_placed(inst, reg, v, guard);
        }
        Ok(())
    }

    /// Adds 1 to cell `cell` of site `s`'s counts, in block `block`.
    fn body_count(&mut self, block: usize, s: Synthetic, cell: u32) {
        let i32t = self.s.t.i32;
        let h = self.s.root_uav_handle(SLOT_RT_COUNTS);
        let (zero, one) = (self.s.m.i32(0), self.s.m.i32(1));
        let byte = self.s.m.i32((s.site * 4 + cell) * 4);
        let iu = self.s.m.undef(i32t);
        self.s.op(block, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &[h, zero, byte, iu, iu, one]);
    }

    /// A site with a candidate body, at X': where it hit, the lane's sample ([`SAMPLES_AT`])
    /// if it is among the first: `record` (the ray, the committed hit's t, instance index,
    /// instance ID, geometry, primitive and front face, two dwords 0).
    fn body_sample(&mut self, s: Synthetic, hit: V, record: &[V]) {
        let (i32t, void) = (self.s.t.i32, self.s.t.void);
        let c = self.cur;
        let area = SAMPLES_AT + s.site * SITE_SAMPLES;
        let (take, store, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(hit, take, join));
        let h = self.s.root_uav_handle(SLOT_RT_COUNTS);
        let (iu, zero, one, four) = (self.s.m.undef(i32t), self.s.m.i32(0), self.s.m.i32(1), self.s.m.i32(4));
        let counter = self.s.m.i32(area * 4);
        let n = self.s.op(take, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &[h, zero, counter, iu, iu, one]);
        let limit = self.s.m.i32(SAMPLES_KEPT);
        let room = self.s.m.cmp(take, pred::IULT, n, limit);
        self.s.m.terminate(take, Term::CondBr(room, store, join));
        let stride = self.s.m.i32(SAMPLE_DWORDS);
        let first = self.s.m.i32(area + 1);
        let at = self.s.m.bin(store, Bin::Mul, n, stride);
        let at = self.s.m.bin(store, Bin::Add, first, at);
        let at = self.s.m.bin(store, Bin::Mul, at, four);
        let (mask, align) = (self.s.m.i8(0xF), self.s.m.i32(4));
        for (q, quad) in record.chunks(4).enumerate() {
            let off = self.s.m.i32(16 * q as u32);
            let byte = self.s.m.bin(store, Bin::Add, at, off);
            let mut args = vec![h, byte, iu];
            args.extend(quad);
            args.extend([mask, align]);
            self.s.op(store, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &args);
        }
        self.s.m.terminate(store, Term::Br(join));
        self.cur = join;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::shader::Shader;
    use crate::emit::validator::Validator;

    #[test]
    fn proceed_limit_parser_defaults_and_accepts_zero_unbounded() {
        assert_eq!(parse_ray_proceed_limit(None), DEFAULT_RAY_PROCEED_LIMIT);
        assert_eq!(parse_ray_proceed_limit(Some("")), DEFAULT_RAY_PROCEED_LIMIT);
        assert_eq!(parse_ray_proceed_limit(Some("invalid")), DEFAULT_RAY_PROCEED_LIMIT);
        assert_eq!(parse_ray_proceed_limit(Some("0")), 0);
        assert_eq!(parse_ray_proceed_limit(Some("128")), 128);
        assert_eq!(parse_ray_proceed_limit(Some(" 512 ")), 512);
    }

    #[test]
    fn fast_lighting_params_cap_and_force_opaque_only_on_lighting_roles() {
        // Off: preserves base flags + skip procedural, no cap.
        let (flags, cap) = effective_ray_params(
            0x3592_426e_3e91_42d8,
            RAY_FLAG_FORCE_NON_OPAQUE,
            false,
            false,
            Some(20.0),
            Some(40.0),
            true,
        );
        assert_eq!(flags, RAY_FLAG_FORCE_NON_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        assert_eq!(cap, None);

        // On for GI lighting: forces opaque (clears force_non_opaque/cull_non_opaque) and caps tmax.
        let (flags, cap) = effective_ray_params(
            0x3592_426e_3e91_42d8,
            RAY_FLAG_FORCE_NON_OPAQUE | RAY_FLAG_CULL_NON_OPAQUE,
            false,
            true,
            Some(20.0),
            Some(40.0),
            true,
        );
        assert_eq!(flags, RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        assert_eq!(cap, Some(20.0));

        // Auxiliary back-face volume site on a Lighting shader must NEVER force opaque.
        let (flags, cap) = effective_ray_params(
            0x3592_426e_3e91_42d8,
            RAY_FLAG_FORCE_NON_OPAQUE,
            true,
            true,
            Some(20.0),
            Some(40.0),
            true,
        );
        assert_eq!(flags, RAY_FLAG_FORCE_NON_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        assert_eq!(cap, Some(20.0));

        // AlphaGather caps at min(gi_tmax, 14.0) without forcing opaque.
        let (flags, cap) = effective_ray_params(
            0x36f0_4a4e_d0ad_1d9b,
            RAY_FLAG_FORCE_NON_OPAQUE,
            false,
            true,
            Some(20.0),
            Some(40.0),
            true,
        );
        assert_eq!(flags, RAY_FLAG_FORCE_NON_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        assert_eq!(cap, Some(14.0));

        // Shadow/other shaders remain uncapped and unmodified.
        let (flags, cap) = effective_ray_params(
            0x0873_f80d_d84a_3c5c,
            RAY_FLAG_FORCE_OPAQUE,
            false,
            true,
            Some(20.0),
            Some(40.0),
            true,
        );
        assert_eq!(flags, RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        assert_eq!(cap, None);
    }

    #[test]
    fn backface_volume_site_detection_matches_auxiliary_volume_queries_only() {
        let make_site = |flags: u32, mask: u32, commit: Option<sites::Commit>| sites::Site {
            entry: 0,
            exit: 0,
            test: 0,
            bottom: None,
            ray: [0; 7],
            view: 0,
            roots: &[],
            flags,
            mask,
            tmin: sites::Tmin::Const(0.0),
            outputs: &[],
            loads: &[],
            body: commit.map(|c| sites::Body {
                c: 0,
                j: 0,
                decision: 47,
                commit: c,
                candidates: &[],
                loads: &[],
            }),
            pair: None,
        };
        assert!(is_backface_volume_site(&make_site(
            RAY_FLAG_FORCE_NON_OPAQUE,
            0xff,
            Some(sites::Commit::Ne(0xfe)),
        )));
        assert!(!is_backface_volume_site(&make_site(
            RAY_FLAG_FORCE_NON_OPAQUE,
            0x58,
            Some(sites::Commit::Eq(0xffff_ffff)),
        )));
        assert!(!is_backface_volume_site(&make_site(
            RAY_FLAG_FORCE_NON_OPAQUE,
            0xff,
            None,
        )));
        assert!(!is_backface_volume_site(&make_site(
            0,
            0xff,
            Some(sites::Commit::Ne(0xfe)),
        )));
    }

    #[test]
    fn bounded_proceed_loop_emits_valid_dxil_and_abort() {
        for limit in [0u32, 64, DEFAULT_RAY_PROCEED_LIMIT] {
            let mut s = Shader::new(false);
            s.threads = Some([64, 1, 1]);
            let entry = s.entry;
            let i32t = s.t.i32;
            let void = s.t.void;
            let rtas = s.rtas_handle(SLOT_RTAS);
            let out_uav = s.root_uav_handle(0);
            let flags = s.m.i32(RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
            let mask = s.m.i32(0xFF);
            let zero_f = s.m.f32(0);
            let one_f = s.m.f32(1.0_f32.to_bits());
            let raw_tmax = s.m.f32(100.0_f32.to_bits());
            let tmax = cap_ray_tmax(&mut s, entry, zero_f, raw_tmax, Some(20.0));
            let rq = s.op(entry, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags]);
            s.op(
                entry,
                "rayQuery_TraceRayInline",
                Attr::NoUnwind,
                void,
                179,
                &[rq, rtas, flags, mask, zero_f, zero_f, zero_f, zero_f, zero_f, zero_f, one_f, tmax],
            );
            let walk = s.m.new_block();
            let done = s.m.new_block();
            emit_proceed_loop(&mut s, entry, walk, done, rq, limit);
            let status = s.op(done, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
            let iu = s.m.undef(i32t);
            let zero_i = s.m.i32(0);
            let mask1 = s.m.i8(1);
            let align4 = s.m.i32(4);
            s.op(
                done,
                "rawBufferStore.i32",
                Attr::NoUnwind,
                void,
                140,
                &[out_uav, zero_i, iu, status, iu, iu, iu, mask1, align4],
            );
            s.m.terminate(done, Term::Ret);

            let mut dxil = s.finish();
            assert!(!dxil.is_empty());
            let names = super::super::int_image_load_tests::dxil_names(&dxil);
            let has_abort = names.iter().any(|n| n == "dx.op.rayQuery_Abort");
            assert_eq!(has_abort, limit > 0, "limit={limit}, names={names:?}");
            if let Ok(mut validator) = Validator::load(Validator::default_path().as_deref()) {
                validator
                    .validate(&mut dxil)
                    .unwrap_or_else(|e| panic!("DXIL validation failed for limit={limit}: {e}"));
            }
        }
    }
}


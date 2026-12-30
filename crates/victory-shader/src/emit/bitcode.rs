//! A DXIL module and its LLVM 3.7 bitcode, written with unabbreviated
//! records only (the format DXIL fixes; codes from LLVM's `LLVMBitCodes.h`).
//!
//! Values are symbolic while the module is built ([`V`]) and numbered when
//! it is written: functions, then constants (all at module level), then the
//! instructions of `main` in block order.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

mod load_vec;
pub mod loops;
mod mesh_fold;
pub mod opt;
mod pairs;
mod reuse;
mod structural;
mod uniformity;

/// Fast, deterministic non-cryptographic hasher (FxHash) for internal lookup
/// tables that are never iterated (so output ordering never depends on hashes).
#[derive(Default)]
pub(super) struct FxHasher {
    hash: u64,
}

impl FxHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    pub(super) fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let w = u64::from_ne_bytes(bytes[..8].try_into().expect("8 bytes"));
            self.add(w);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let w = u32::from_ne_bytes(bytes[..4].try_into().expect("4 bytes"));
            self.add(u64::from(w));
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            let w = u16::from_ne_bytes(bytes[..2].try_into().expect("2 bytes"));
            self.add(u64::from(w));
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.add(u64::from(b));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add(u64::from(i));
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.add(i as u64);
    }
}

pub(super) type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Ty(u32);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TypeDef {
    Void,
    Int(u32),
    Half,
    Float,
    Double,
    /// Pointee and address space.
    Ptr(Ty, u32),
    Struct(Option<String>, Vec<Ty>),
    Array(u32, Ty),
    Vector(u32, Ty),
    Func(Ty, Vec<Ty>),
}

/// State of the single `addrspace(3)` `@lds` groupshared array global.
pub(crate) enum LdsState {
    Absent,
    Valid { global: V, dwords: u32 },
    Unsupported,
}

/// A value: a global variable, a function, a module constant, or an
/// instruction result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum V {
    Global(u32),
    Func(u32),
    Const(u32),
    Inst(u32),
}

/// A global variable declaration (thread-group shared memory).
#[derive(Clone)]
struct Global {
    name: String,
    ty: Ty,
    /// Its pointer type.
    ptr: Ty,
    space: u32,
    /// An internal constant with this initialiser (a constant table).
    init: Option<u32>,
    /// Internal and written: a per-invocation variable (`init` is undef).
    private: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Const {
    Int(i64),
    Half(u16),
    Float(u32),
    Undef,
    Aggregate(Vec<u32>),
}

/// LLVM binary opcodes (the same codes serve the float forms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Bin {
    Add = 0,
    Sub = 1,
    Mul = 2,
    UDiv = 3,
    SDiv = 4,
    URem = 5,
    Shl = 7,
    LShr = 8,
    AShr = 9,
    And = 10,
    Or = 11,
    Xor = 12,
    /// Never fused or given `fast` flags.
    #[allow(dead_code)]
    ExactAdd = 16,
    #[allow(dead_code)]
    ExactMul = 18,
}

impl Bin {
    fn code(self) -> u64 {
        match self {
            Bin::ExactAdd => Bin::Add as u64,
            Bin::ExactMul => Bin::Mul as u64,
            op => op as u64,
        }
    }
}

/// `atomicrmw` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Rmw {
    Xchg = 0,
    Add = 1,
    Sub = 2,
    And = 3,
    Or = 5,
    Xor = 6,
    Max = 7,
    Min = 8,
    UMax = 9,
    UMin = 10,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Cast {
    Trunc = 0,
    ZExt = 1,
    SExt = 2,
    FpToUi = 3,
    FpToSi = 4,
    UiToFp = 5,
    SiToFp = 6,
    FpTrunc = 7,
    FpExt = 8,
    Bitcast = 11,
}

/// Compare predicates: floats 0-15, integers 32-41.
pub(crate) mod pred {
    // FALSE and TRUE are not emitted: WARP removes its device on them (and
    // DXC folds them away), so constant compares lower as constants.
    #[allow(dead_code)]
    pub const FALSE: u8 = 0;
    pub const OEQ: u8 = 1;
    pub const OGT: u8 = 2;
    pub const OGE: u8 = 3;
    pub const OLT: u8 = 4;
    pub const OLE: u8 = 5;
    // Not emitted: the AMD D3D12 driver treats it as UNE, so `v_cmp_lg`
    // lowers as OLT | OGT instead.
    #[allow(dead_code)]
    pub const ONE: u8 = 6;
    pub const ORD: u8 = 7;
    pub const UNO: u8 = 8;
    pub const UEQ: u8 = 9;
    pub const UGT: u8 = 10;
    pub const UGE: u8 = 11;
    pub const ULT: u8 = 12;
    pub const ULE: u8 = 13;
    pub const UNE: u8 = 14;
    #[allow(dead_code)]
    pub const TRUE: u8 = 15;
    pub const EQ: u8 = 32;
    pub const NE: u8 = 33;
    pub const IUGT: u8 = 34;
    pub const IUGE: u8 = 35;
    pub const IULT: u8 = 36;
    pub const IULE: u8 = 37;
    pub const SGT: u8 = 38;
    pub const SGE: u8 = 39;
    pub const SLT: u8 = 40;
    pub const SLE: u8 = 41;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Op {
    Bin(Bin, V, V),
    Cast(Cast, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    /// Filled in later: (value, block).
    Phi(Vec<(V, usize)>),
    /// `getelementptr` over the pointee type, from a pointer.
    Gep(Ty, V, Vec<V>),
    Load(V),
    /// Pointer, value.
    Store(V, V),
    AtomicRmw(Rmw, V, V),
    /// Pointer, expected, new; returns `{i32, i1}`.
    CmpXchg(V, V, V),
}

#[derive(Debug, Clone)]
struct Inst {
    ty: Ty,
    op: Op,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Term {
    Br(usize),
    CondBr(V, usize, usize),
    Ret,
}

#[derive(Debug, Clone, Default)]
struct Block {
    phis: Vec<u32>,
    body: Vec<u32>,
    term: Option<Term>,
}

/// One Wave64-on-Wave32 LDS half-wave exchange site, emitted by
/// `exchange_halves` (`pairs = 1`, 1 store) or `exchange_halves_2` (`pairs = 2`, 2 stores).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExchangeSite {
    pub block: usize,
    pub bank_add: u32,
    pub stores: [u32; 2],
    pub store_count: u8,
    pub raw_sync: u32,
    pub trailing_sync: u32,
    pub pairs: u8,
}

/// Function attributes of a `dx.op` declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attr {
    ReadNone = 1,
    NoUnwind = 2,
    ReadOnly = 3,
    /// Barriers.
    NoDuplicate = 4,
}

struct Func {
    name: String,
    ty: Ty,
    attr: Option<Attr>,
    body: bool,
}

/// A metadata node operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Md(u32);

enum MdDef {
    Str(String),
    Value(Ty, V),
    Node(Vec<Option<Md>>),
}

pub(crate) struct Module {
    types: Vec<TypeDef>,
    type_ids: FxHashMap<TypeDef, u32>,
    /// Cached primitive type ids, populated on first insertion so `types` order
    /// is unchanged while hot queries (`i32`, `bool`, `void`, `f32`) avoid hashing.
    ty_void: Option<Ty>,
    ty_i1: Option<Ty>,
    ty_i8: Option<Ty>,
    ty_i32: Option<Ty>,
    ty_f32: Option<Ty>,
    ty_dimensions: Option<Ty>,
    ty_res_ret_i32: Option<Ty>,
    const_i32_small: [Option<V>; 256],
    const_i32_neg1: Option<V>,
    const_i8_small: [Option<V>; 16],
    const_bool: [Option<V>; 2],
    const_f32_hot: [Option<V>; 3],
    consts: Vec<(Ty, Const)>,
    const_ids: FxHashMap<(Ty, Const), u32>,
    globals: Vec<Global>,
    funcs: Vec<Func>,
    func_ids: FxHashMap<String, u32>,
    insts: Vec<Inst>,
    blocks: Vec<Block>,
    mds: Vec<MdDef>,
    named: Vec<(String, Vec<Md>)>,
    fast_fp: bool,
    /// Requires sound `0 × NaN/Inf = +0.0` legacy multiplies with `+0.0` sign
    /// preservation (`emit::by_hash::SOUND_LEGACY_MULS`).
    sound_legacy_muls: bool,
    /// Output signature IDs whose arithmetic must stay strictly IEEE-exact
    /// (`SV_Position`, `SV_Depth*`, `SV_ClipDistance`, `SV_CullDistance`) so
    /// depth prepass and G-buffer passes match bit-for-bit (`DepthFunc = EQUAL`).
    strict_outputs: Vec<u32>,
    /// Allows contracting single-use same-block non-strict `fmul + fadd` into
    /// `dx.op.tertiary.f32(FMad)` during optimisation (enabled by `Shader::finish`).
    allow_fmad_contract: bool,
    /// Pixel blocks where the lowerer proved the quad executes together.
    whole_quad: HashSet<usize>,
    /// A pixel program ([`Self::set_pixel_stage`]): what the passes of
    /// `VICTORY_GFX_REG_OPT` are for.
    pixel_stage: bool,
    /// `VICTORY_ABI_WIDE_LOADS` and `VICTORY_GFX_REG_OPT` as this module takes
    /// them (`None`: as the environment says); tests set both ways.
    abi_wide: Option<bool>,
    gfx_reg: Option<bool>,
    /// `VICTORY_WAVE_UNIFORM_OPT` as this module takes it, and whether the
    /// host is NVIDIA's for it (`None`: as the process says).
    wave_uniform: Option<(bool, bool)>,
    /// Legacy products made in their exact form (`0 x anything = 0`) only
    /// because the program holds a float class check somewhere: the select
    /// of each ([`Self::note_class_product`], `opt`'s
    /// `relax_class_products`).
    class_products: Vec<u32>,
    /// The values the program's float class checks test
    /// ([`Self::note_class_input`]): a check on the bits is integer code, which
    /// [`Self::strict_fp_insts`] does not see.
    class_inputs: Vec<V>,
    /// Declared compute/mesh thread-group dimensions for `SV_GroupThreadID` and
    /// `SV_GroupIndex` integer range seeding in [`Module::unsigned_max`].
    threads: Option<[u32; 3]>,
    /// Declared host wave size (e.g. 32 or 64) for `WaveGetLaneIndex` integer
    /// range seeding in [`Module::unsigned_max`].
    wave_size: Option<u32>,
    /// Radeon compute shared-value placement pass (`opt::values`).
    pub(crate) place_shared: bool,
    /// Loop-iteration-limit comparison instructions recorded during lowering
    /// for provably bounded loop guard elimination (`opt::bounded_loops`).
    loop_limit_guards: Vec<u32>,
    /// Legacy-mul zero-check select instructions recorded during lowering
    /// for non-finiteness taint analysis (`opt::flm3`).
    legacy_mul_guards: Vec<u32>,
    /// Post-guard FMad fusion candidates (`opt::flm3`).
    fmad_candidates: Vec<u32>,
    /// Enables byte-index loop bound analysis in `opt::bounded_loops`.
    allow_byte_loop: bool,
}

impl Default for Module {
    fn default() -> Self {
        Self {
            types: Vec::new(),
            type_ids: FxHashMap::default(),
            ty_void: None,
            ty_i1: None,
            ty_i8: None,
            ty_i32: None,
            ty_f32: None,
            ty_dimensions: None,
            ty_res_ret_i32: None,
            const_i32_small: [None; 256],
            const_i32_neg1: None,
            const_i8_small: [None; 16],
            const_bool: [None; 2],
            const_f32_hot: [None; 3],
            consts: Vec::new(),
            const_ids: FxHashMap::default(),
            globals: Vec::new(),
            funcs: Vec::new(),
            func_ids: FxHashMap::default(),
            insts: Vec::new(),
            blocks: Vec::new(),
            mds: Vec::new(),
            named: Vec::new(),
            fast_fp: false,
            sound_legacy_muls: false,
            strict_outputs: Vec::new(),
            allow_fmad_contract: false,
            whole_quad: HashSet::new(),
            pixel_stage: false,
            abi_wide: None,
            gfx_reg: None,
            wave_uniform: None,
            class_products: Vec::new(),
            class_inputs: Vec::new(),
            threads: None,
            wave_size: None,
            place_shared: false,
            loop_limit_guards: Vec::new(),
            legacy_mul_guards: Vec::new(),
            fmad_candidates: Vec::new(),
            allow_byte_loop: false,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum FuncTag {
    Other = 0,
    UnaryF32,
    BinaryF32,
    TertiaryF32,
    StoreOutput,
    IsSpecialFloat,
}

struct FpMemo {
    nf: FxHashMap<(u32, u8), bool>,
    nonneg: FxHashMap<(u32, u8), bool>,
    nonpos: FxHashMap<(u32, u8), bool>,
    bounds: FxHashMap<(u32, u8), Option<(f32, f32)>>,
    min_pos: FxHashMap<(u32, u8), Option<f32>>,
}

impl FpMemo {
    fn with_capacity(hint: usize) -> Self {
        Self {
            nf: FxHashMap::with_capacity_and_hasher(hint, Default::default()),
            nonneg: FxHashMap::with_capacity_and_hasher(hint / 2, Default::default()),
            nonpos: FxHashMap::default(),
            bounds: FxHashMap::with_capacity_and_hasher(hint / 2, Default::default()),
            min_pos: FxHashMap::default(),
        }
    }

    fn may_be_non_finite(&mut self, m: &Module, tags: &[FuncTag], v: V, depth: u32) -> bool {
        match v {
            V::Const(_) => m.f32_value(v).is_some_and(|x| !x.is_finite()),
            V::Inst(idx) => {
                let key = (idx, depth as u8);
                if let Some(&cached) = self.nf.get(&key) {
                    return cached;
                }
                let res = m.may_be_non_finite_memo(self, tags, idx, depth);
                self.nf.insert(key, res);
                res
            }
            _ => false,
        }
    }

    fn is_nonneg_not_nan(&mut self, m: &Module, tags: &[FuncTag], v: V, depth: u32) -> bool {
        if let Some(x) = m.f32_value(v) {
            return x.is_finite() && x >= 0.0;
        }
        let V::Inst(idx) = v else { return false };
        if depth == 0 {
            return false;
        }
        let key = (idx, depth as u8);
        if let Some(&cached) = self.nonneg.get(&key) {
            return cached;
        }
        let res = m.is_nonneg_not_nan_memo(self, tags, idx, depth - 1);
        self.nonneg.insert(key, res);
        res
    }

    fn is_nonpos_not_nan(&mut self, m: &Module, tags: &[FuncTag], v: V, depth: u32) -> bool {
        if let Some(x) = m.f32_value(v) {
            return x.is_finite() && x <= 0.0;
        }
        let V::Inst(idx) = v else { return false };
        if depth == 0 {
            return false;
        }
        let key = (idx, depth as u8);
        if let Some(&cached) = self.nonpos.get(&key) {
            return cached;
        }
        let res = m.is_nonpos_not_nan_memo(self, tags, idx, depth - 1);
        self.nonpos.insert(key, res);
        res
    }

    fn float_bounds(&mut self, m: &Module, tags: &[FuncTag], v: V, depth: u32) -> Option<(f32, f32)> {
        if let Some(x) = m.f32_value(v) {
            return x.is_finite().then_some((x, x));
        }
        let V::Inst(idx) = v else { return None };
        let next = depth.checked_sub(1)?;
        let key = (idx, depth as u8);
        if let Some(&cached) = self.bounds.get(&key) {
            return cached;
        }
        let res = m.float_bounds_memo(self, tags, idx, next);
        self.bounds.insert(key, res);
        res
    }

    fn min_positive_bound(&mut self, m: &Module, tags: &[FuncTag], v: V, depth: u32) -> Option<f32> {
        if let Some(x) = m.f32_value(v) {
            return (x.is_finite() && x > 0.0).then_some(x);
        }
        let V::Inst(idx) = v else { return None };
        let next = depth.checked_sub(1)?;
        let key = (idx, depth as u8);
        if let Some(&cached) = self.min_pos.get(&key) {
            return cached;
        }
        let res = m.min_positive_bound_memo(self, tags, idx, next);
        self.min_pos.insert(key, res);
        res
    }
}

struct CfgAnalysis {
    rpo: Vec<usize>,
    pred_offsets: Vec<usize>,
    pred_data: Vec<usize>,
    idom: Vec<usize>,
}

impl CfgAnalysis {
    #[inline]
    fn preds(&self, b: usize) -> &[usize] {
        &self.pred_data[self.pred_offsets[b]..self.pred_offsets[b + 1]]
    }
}

impl Module {
    fn ty(&mut self, def: TypeDef) -> Ty {
        if let Some(&t) = self.type_ids.get(&def) {
            return Ty(t);
        }
        let t = Ty(self.types.len() as u32);
        match def {
            TypeDef::Void => self.ty_void = Some(t),
            TypeDef::Int(1) => self.ty_i1 = Some(t),
            TypeDef::Int(8) => self.ty_i8 = Some(t),
            TypeDef::Int(32) => self.ty_i32 = Some(t),
            TypeDef::Float => self.ty_f32 = Some(t),
            _ => {}
        }
        self.types.push(def.clone());
        self.type_ids.insert(def, t.0);
        t
    }

    pub fn void(&mut self) -> Ty {
        if let Some(t) = self.ty_void {
            return t;
        }
        self.ty(TypeDef::Void)
    }
    pub fn int(&mut self, bits: u32) -> Ty {
        match bits {
            1 => {
                if let Some(t) = self.ty_i1 {
                    return t;
                }
            }
            8 => {
                if let Some(t) = self.ty_i8 {
                    return t;
                }
            }
            32 => {
                if let Some(t) = self.ty_i32 {
                    return t;
                }
            }
            _ => {}
        }
        self.ty(TypeDef::Int(bits))
    }
    pub fn float(&mut self) -> Ty {
        if let Some(t) = self.ty_f32 {
            return t;
        }
        self.ty(TypeDef::Float)
    }
    pub fn double(&mut self) -> Ty {
        self.ty(TypeDef::Double)
    }
    pub fn half(&mut self) -> Ty {
        self.ty(TypeDef::Half)
    }
    pub fn ptr(&mut self, to: Ty) -> Ty {
        self.ty(TypeDef::Ptr(to, 0))
    }
    pub fn ptr_in(&mut self, to: Ty, space: u32) -> Ty {
        self.ty(TypeDef::Ptr(to, space))
    }
    pub fn array(&mut self, n: u32, of: Ty) -> Ty {
        self.ty(TypeDef::Array(n, of))
    }
    pub fn vector(&mut self, n: u32, of: Ty) -> Ty {
        self.ty(TypeDef::Vector(n, of))
    }
    pub fn named_struct(&mut self, name: &str, fields: Vec<Ty>) -> Ty {
        self.ty(TypeDef::Struct(Some(name.into()), fields))
    }
    pub fn dimensions_ty(&mut self) -> Ty {
        if let Some(t) = self.ty_dimensions {
            return t;
        }
        let i32t = self.int(32);
        let t = self.named_struct("dx.types.Dimensions", vec![i32t; 4]);
        self.ty_dimensions = Some(t);
        t
    }
    pub fn res_ret_i32_ty(&mut self) -> Ty {
        if let Some(t) = self.ty_res_ret_i32 {
            return t;
        }
        let i32t = self.int(32);
        let t = self.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
        self.ty_res_ret_i32 = Some(t);
        t
    }

    pub(super) fn func_name(&self, f: u32) -> &str {
        self.funcs[f as usize].name.as_str()
    }

    #[allow(dead_code)]
    pub(crate) fn forget_hints(&mut self, rewritten: impl Fn(u32) -> bool) {
        self.legacy_mul_guards.retain(|&id| !rewritten(id));
        self.fmad_candidates.retain(|&id| !rewritten(id));
        self.loop_limit_guards.retain(|&id| !rewritten(id));
    }

    #[allow(dead_code)]
    pub(crate) fn mark_legacy_mul_guard(&mut self, v: V) {
        if let V::Inst(i) = v {
            self.legacy_mul_guards.push(i);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn mark_fmad_candidate(&mut self, v: V) {
        if let V::Inst(i) = v {
            self.fmad_candidates.push(i);
        }
    }

    pub(crate) fn mark_loop_limit_guard(&mut self, v: V) {
        if let V::Inst(i) = v {
            self.loop_limit_guards.push(i);
        }
    }
    pub fn func_ty(&mut self, ret: Ty, params: Vec<Ty>) -> Ty {
        self.ty(TypeDef::Func(ret, params))
    }

    #[inline]
    fn is_void(&self, t: Ty) -> bool {
        self.ty_void == Some(t)
    }

    fn constant(&mut self, ty: Ty, c: Const) -> V {
        let key = (ty, c);
        if let Some(&i) = self.const_ids.get(&key) {
            return V::Const(i);
        }
        let i = self.consts.len() as u32;
        self.consts.push(key.clone());
        self.const_ids.insert(key, i);
        V::Const(i)
    }

    pub fn int_const(&mut self, ty: Ty, v: i64) -> V {
        self.constant(ty, Const::Int(v))
    }
    pub fn i32(&mut self, v: u32) -> V {
        if v == u32::MAX {
            if let Some(c) = self.const_i32_neg1 {
                return c;
            }
            let t = self.int(32);
            let c = self.int_const(t, -1);
            self.const_i32_neg1 = Some(c);
            return c;
        }
        if let Some(c) = self.const_i32_small.get(v as usize).copied().flatten() {
            return c;
        }
        let t = self.int(32);
        let c = self.int_const(t, i64::from(v as i32));
        if let Some(slot) = self.const_i32_small.get_mut(v as usize) {
            *slot = Some(c);
        }
        c
    }
    pub fn i8(&mut self, v: u8) -> V {
        if let Some(c) = self.const_i8_small.get(v as usize).copied().flatten() {
            return c;
        }
        let t = self.int(8);
        let c = self.int_const(t, i64::from(v as i8));
        if let Some(slot) = self.const_i8_small.get_mut(v as usize) {
            *slot = Some(c);
        }
        c
    }
    pub fn bool(&mut self, v: bool) -> V {
        let idx = usize::from(v);
        if let Some(c) = self.const_bool[idx] {
            return c;
        }
        let t = self.int(1);
        let c = self.int_const(t, -i64::from(v));
        self.const_bool[idx] = Some(c);
        c
    }
    pub fn f16(&mut self, bits: u16) -> V {
        let t = self.half();
        self.constant(t, Const::Half(bits))
    }
    pub fn f32(&mut self, bits: u32) -> V {
        let hot = match bits {
            0 => Some(0),
            0x3F80_0000 => Some(1),
            0x8000_0000 => Some(2),
            _ => None,
        };
        if let Some(idx) = hot
            && let Some(c) = self.const_f32_hot[idx]
        {
            return c;
        }
        let t = self.float();
        let c = self.constant(t, Const::Float(bits));
        if let Some(idx) = hot {
            self.const_f32_hot[idx] = Some(c);
        }
        c
    }
    pub fn f32_constant_bits(&self, v: V) -> Option<u32> {
        if !matches!(self.types[self.type_of(v).0 as usize], TypeDef::Float) {
            return None;
        }
        match v {
            V::Const(i) => match self.consts[i as usize].1 {
                Const::Float(bits) => Some(bits),
                _ => None,
            },
            V::Inst(i) => match self.insts[i as usize].op {
                Op::Cast(Cast::Bitcast, x)
                    if matches!(self.types[self.type_of(x).0 as usize], TypeDef::Int(32)) =>
                {
                    self.int_value(x).map(|bits| bits as u32)
                }
                _ => None,
            },
            _ => None,
        }
    }
    pub fn undef(&mut self, ty: Ty) -> V {
        self.constant(ty, Const::Undef)
    }
    /// A constant struct or array of constants.
    pub fn aggregate(&mut self, ty: Ty, fields: &[V]) -> V {
        let ids = fields
            .iter()
            .map(|f| match f {
                V::Const(i) => *i,
                _ => panic!("aggregate of a non-constant"),
            })
            .collect();
        self.constant(ty, Const::Aggregate(ids))
    }

    /// Rewrite pixel signature IDs before metadata and PSV0 are emitted.
    /// Keep the original row, column and vertex operands of each read.
    pub(super) fn remap_pixel_inputs(&mut self, map: &[(u32, u8)]) -> Option<()> {
        for i in 0..self.insts.len() {
            let Op::Call(f, args) = &self.insts[i].op else { continue };
            let name = &self.funcs[*f as usize].name;
            if !name.starts_with("dx.op.loadInput.") && !name.starts_with("dx.op.attributeAtVertex.") {
                continue;
            }
            let old = usize::try_from(self.int_value(*args.get(1)?)?).ok()?;
            let col = u8::try_from(self.int_value(*args.get(3)?)?).ok()?;
            let &(id, width) = map.get(old)?;
            if col >= width {
                return None;
            }
            let value = self.i32(id);
            if let Op::Call(_, args) = &mut self.insts[i].op {
                args[1] = value;
            }
        }
        Some(())
    }

    /// The value of an integer constant; `None` for anything else.
    pub fn int_value(&self, v: V) -> Option<i64> {
        match v {
            V::Const(i) => match self.consts[i as usize].1 {
                Const::Int(x) => Some(x),
                _ => None,
            },
            _ => None,
        }
    }

    /// True if `v` is provably an even integer (LSB == 0), bounding recursion
    /// to `depth` steps so compilation stays O(1) per query.
    pub fn is_known_even(&self, v: V, depth: u8) -> bool {
        if let Some(x) = self.int_value(v) {
            return x & 1 == 0;
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(i) = v else {
            return false;
        };
        let next = depth - 1;
        match &self.insts[i as usize].op {
            Op::Bin(Bin::Shl, _, sh) => self.int_value(*sh).is_some_and(|s| s >= 1),
            Op::Bin(Bin::Mul, a, b) | Op::Bin(Bin::And, a, b) => {
                self.is_known_even(*a, next) || self.is_known_even(*b, next)
            }
            Op::Bin(Bin::Add | Bin::Sub | Bin::Or | Bin::Xor, a, b) => {
                self.is_known_even(*a, next) && self.is_known_even(*b, next)
            }
            Op::Select(_, t, f) => self.is_known_even(*t, next) && self.is_known_even(*f, next),
            Op::Cast(Cast::ZExt | Cast::SExt | Cast::Trunc, inner) => {
                self.is_known_even(*inner, next)
            }
            _ => false,
        }
    }

    /// The value of an f32 constant; `None` for anything else.
    pub fn f32_value(&self, v: V) -> Option<f32> {
        match v {
            V::Const(i) => match self.consts[i as usize].1 {
                Const::Float(bits) => Some(f32::from_bits(bits)),
                _ => None,
            },
            _ => None,
        }
    }

    /// The value of an f32 constant (unwrapping `bitcast` from `i32`); `None` for anything else.
    pub fn float_k(&self, mut v: V) -> Option<f32> {
        loop {
            match v {
                V::Const(i) => {
                    return match self.consts[i as usize].1 {
                        Const::Float(bits) => Some(f32::from_bits(bits)),
                        Const::Int(bits)
                            if matches!(self.types[self.consts[i as usize].0.0 as usize], TypeDef::Int(32)) =>
                        {
                            Some(f32::from_bits(bits as u32))
                        }
                        _ => None,
                    };
                }
                V::Inst(i) => match self.insts[i as usize].op {
                    Op::Cast(Cast::Bitcast, inner) => v = inner,
                    _ => return None,
                },
                _ => return None,
            }
        }
    }

    /// Enables LLVM/DXIL `fast` math flags on non-position/non-depth f32 binary
    /// instructions and fast-math algebraic folding in [`Module::optimise`].
    pub fn set_fast_fp(&mut self, on: bool) {
        self.fast_fp = on;
    }

    /// Requires sound exponent-bound legacy-mul cleanup with `+0.0` zero-sign
    /// preservation in [`Module::optimise`].
    pub fn set_sound_legacy_muls(&mut self, on: bool) {
        self.sound_legacy_muls = on;
    }

    /// Marks output signature IDs whose backward dataflow cone must stay
    /// strictly IEEE-exact (no LLVM `fast` flags and no `FMad` contraction).
    pub fn set_strict_outputs(&mut self, ids: Vec<u32>) {
        self.strict_outputs = ids;
    }

    /// `select` is the select of an exact legacy product whose factors pass
    /// the host-multiply test, made exact only for a float class check
    /// elsewhere in the program: [`Module::optimise`] takes the plain product
    /// for it where no class check (or strict output) reads it.
    pub fn note_class_product(&mut self, select: V) {
        if let V::Inst(i) = select {
            self.class_products.push(i);
        }
    }

    /// `v` is tested by a float class check of the program.
    pub fn note_class_input(&mut self, v: V) {
        self.class_inputs.push(v);
    }

    /// Marks in `cone` every instruction `seeds` are computed from, through
    /// joins, and through stores to the same base global (`V::Global`) once a
    /// load is among them (falling back to all stores only for unresolved
    /// pointer bases).
    pub(super) fn backward_cone(&self, seeds: &[V], cone: &mut [bool]) {
        let base_global = |mut ptr: V| -> Option<u32> {
            loop {
                match ptr {
                    V::Global(g) => return Some(g),
                    V::Inst(idx) => match self.insts[idx as usize].op {
                        Op::Gep(_, base, _) | Op::Cast(Cast::Bitcast, base) => ptr = base,
                        _ => return None,
                    },
                    _ => return None,
                }
            }
        };
        let ptr_space = |v: V| -> Option<u32> {
            match v {
                V::Global(g) => self.globals.get(g as usize).map(|gl| gl.space),
                V::Inst(idx) => match self.types.get(self.insts[idx as usize].ty.0 as usize) {
                    Some(&TypeDef::Ptr(_, space)) => Some(space),
                    _ => None,
                },
                _ => None,
            }
        };
        let is_const_global = |g: u32| -> bool {
            self.globals
                .get(g as usize)
                .is_some_and(|gl| gl.init.is_some() && !gl.private)
        };
        let mut work: Vec<u32> = Vec::new();
        let mark = |v: V, cone: &mut [bool], work: &mut Vec<u32>| {
            if let V::Inst(idx) = v
                && !cone[idx as usize]
            {
                cone[idx as usize] = true;
                work.push(idx);
            }
        };
        for &v in seeds {
            mark(v, cone, &mut work);
        }
        let mut seeded_all_spaces: Vec<Option<u32>> = Vec::new();
        let mut seeded_globals: Vec<bool> = Vec::new();
        let mut seeded_unknown_spaces: Vec<Option<u32>> = Vec::new();
        let mut stores_by_global: Option<(Vec<Vec<V>>, Vec<(Option<u32>, V)>)> = None;
        while let Some(i) = work.pop() {
            if let Op::Load(ptr) = self.insts[i as usize].op {
                let base = base_global(ptr);
                // Read-only constant tables (`init.is_some() && !private`) can
                // never be stored to; avoid false strict-FP tainting of unrelated
                // dynamic stores and skip building `stores_by_global` altogether.
                if let Some(g) = base
                    && is_const_global(g)
                {
                    for_each_operand(&self.insts[i as usize].op, |v| mark(v, cone, &mut work));
                    continue;
                }
                let lspace = ptr_space(ptr);
                let (by_g, unknown) = stores_by_global.get_or_insert_with(|| {
                    seeded_globals.resize(self.globals.len(), false);
                    let mut by_g = vec![Vec::new(); self.globals.len()];
                    let mut unknown = Vec::new();
                    for blk in &self.blocks {
                        for &s in &blk.body {
                            if let Op::Store(sp, val) = self.insts[s as usize].op {
                                match base_global(sp) {
                                    Some(g) if (g as usize) < by_g.len() => by_g[g as usize].push(val),
                                    _ => unknown.push((ptr_space(sp), val)),
                                }
                            }
                        }
                    }
                    (by_g, unknown)
                });
                match base {
                    Some(g) if (g as usize) < seeded_globals.len() => {
                        if !seeded_globals[g as usize] {
                            seeded_globals[g as usize] = true;
                            for &val in &by_g[g as usize] {
                                mark(val, cone, &mut work);
                            }
                        }
                        if !seeded_unknown_spaces.contains(&None)
                            && !seeded_unknown_spaces.contains(&lspace)
                        {
                            seeded_unknown_spaces.push(lspace);
                            for &(sspace, val) in unknown.iter() {
                                if lspace.is_none() || sspace.is_none() || lspace == sspace {
                                    mark(val, cone, &mut work);
                                }
                            }
                        }
                    }
                    _ if !seeded_all_spaces.contains(&None)
                        && !seeded_all_spaces.contains(&lspace) =>
                    {
                        seeded_all_spaces.push(lspace);
                        for (g, vals) in by_g.iter().enumerate() {
                            if !seeded_globals[g]
                                && !is_const_global(g as u32)
                                && (lspace.is_none() || lspace == Some(self.globals[g].space))
                            {
                                seeded_globals[g] = true;
                                for &val in vals {
                                    mark(val, cone, &mut work);
                                }
                            }
                        }
                        if !seeded_unknown_spaces.contains(&None)
                            && !seeded_unknown_spaces.contains(&lspace)
                        {
                            seeded_unknown_spaces.push(lspace);
                            for &(sspace, val) in unknown.iter() {
                                if lspace.is_none() || sspace.is_none() || lspace == sspace {
                                    mark(val, cone, &mut work);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(v, cone, &mut work);
            });
        }
    }

    /// Enables safe non-strict `fmul + fadd -> FMad` contraction in
    /// [`Module::optimise`] (always skipping [`Self::strict_fp_insts`]).
    pub fn set_allow_fmad_contract(&mut self, on: bool) {
        self.allow_fmad_contract = on;
    }

    pub fn set_pixel_stage(&mut self) {
        self.pixel_stage = true;
    }

    pub fn set_threads(&mut self, threads: Option<[u32; 3]>) {
        self.threads = threads;
    }

    pub fn set_wave_size(&mut self, wave_size: Option<u32>) {
        self.wave_size = wave_size;
    }

    #[cfg(test)]
    pub(crate) fn set_abi_wide(&mut self, on: bool) {
        self.abi_wide = Some(on);
    }

    #[cfg(test)]
    pub(crate) fn set_gfx_reg(&mut self, on: bool) {
        self.gfx_reg = Some(on);
    }

    #[cfg(test)]
    pub(crate) fn set_wave_uniform(&mut self, on: bool, nvidia: bool) {
        self.wave_uniform = Some((on, nvidia));
    }

    /// Proves `v >= 0.0` (possibly `+Inf`, never negative and never `NaN`).
    pub(crate) fn is_nonneg_not_nan(&self, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_value(v) {
            return x.is_finite() && x >= 0.0;
        }
        let V::Inst(idx) = v else { return false };
        let Some(next) = depth.checked_sub(1) else { return false };
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Cast(Cast::UiToFp, _) => true,
            Op::Bin(Bin::Mul, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                (*a == *b && !self.may_be_non_finite(*a, next))
                    || (self.is_nonneg_not_nan(*a, next) && self.is_nonneg_not_nan(*b, next))
            }
            Op::Bin(Bin::Add, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                self.is_nonneg_not_nan(*a, next) && self.is_nonneg_not_nan(*b, next)
            }
            Op::Select(_, t, f) => self.is_nonneg_not_nan(*t, next) && self.is_nonneg_not_nan(*f, next),
            Op::Phi(arms) if !arms.is_empty() && arms.len() <= 4 => {
                arms.iter().all(|&(a, _)| self.is_nonneg_not_nan(a, next))
            }
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                match (name, args.first().and_then(|&op| self.int_value(op))) {
                    ("dx.op.unary.f32", Some(7)) => true,
                    ("dx.op.unary.f32", Some(6 | 21 | 22)) => {
                        args.get(1).is_some_and(|&a| !self.may_be_non_finite(a, next))
                    }
                    ("dx.op.unary.f32", Some(24 | 25)) => {
                        args.get(1).is_some_and(|&a| self.is_nonneg_not_nan(a, next))
                    }
                    ("dx.op.binary.f32", Some(35)) => {
                        args.get(1).is_some_and(|&a| self.is_nonneg_not_nan(a, next))
                            || args.get(2).is_some_and(|&b| self.is_nonneg_not_nan(b, next))
                    }
                    ("dx.op.binary.f32", Some(36)) => {
                        args.get(1).is_some_and(|&a| self.is_nonneg_not_nan(a, next))
                            && args.get(2).is_some_and(|&b| self.is_nonneg_not_nan(b, next))
                    }
                    ("dx.op.tertiary.f32", Some(46)) => {
                        if let [_, a, b, c] = args.as_slice() {
                            let prod_nonneg = (*a == *b && !self.may_be_non_finite(*a, next))
                                || (self.is_nonneg_not_nan(*a, next)
                                    && self.is_nonneg_not_nan(*b, next));
                            prod_nonneg && self.is_nonneg_not_nan(*c, next)
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Proves `v <= 0.0` (possibly `-Inf`, never positive and never `NaN`).
    pub(crate) fn is_nonpos_not_nan(&self, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_value(v) {
            return x.is_finite() && x <= 0.0;
        }
        let V::Inst(idx) = v else { return false };
        let Some(next) = depth.checked_sub(1) else { return false };
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Bin(Bin::Sub, a, b)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                    && self.f32_value(*a) == Some(0.0) =>
            {
                self.is_nonneg_not_nan(*b, next)
            }
            Op::Bin(Bin::Mul, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                (self.f32_value(*a).is_some_and(|k| k.is_finite() && k <= 0.0)
                    && self.is_nonneg_not_nan(*b, next))
                    || (self.f32_value(*b).is_some_and(|k| k.is_finite() && k <= 0.0)
                        && self.is_nonneg_not_nan(*a, next))
            }
            Op::Select(_, t, f) => self.is_nonpos_not_nan(*t, next) && self.is_nonpos_not_nan(*f, next),
            Op::Phi(arms) if !arms.is_empty() && arms.len() <= 4 => {
                arms.iter().all(|&(a, _)| self.is_nonpos_not_nan(a, next))
            }
            Op::Call(f, args)
                if self.funcs[*f as usize].name == "dx.op.binary.f32"
                    && args.first().and_then(|&op| self.int_value(op)) == Some(36) =>
            {
                args.get(1).is_some_and(|&a| self.is_nonpos_not_nan(a, next))
                    || args.get(2).is_some_and(|&b| self.is_nonpos_not_nan(b, next))
            }
            _ => false,
        }
    }

    /// Conservative guaranteed-finite interval `[lo, hi]` (`lo <= hi`, no NaN,
    /// no ±Inf) for f32 SSA value `v`.
    pub(crate) fn float_bounds(&self, v: V, depth: u32) -> Option<(f32, f32)> {
        if let Some(x) = self.f32_value(v) {
            return x.is_finite().then_some((x, x));
        }
        let V::Inst(idx) = v else { return None };
        let next = depth.checked_sub(1)?;
        let inst = &self.insts[idx as usize];
        let mul_iv = |l1: f32, h1: f32, l2: f32, h2: f32| -> Option<(f32, f32)> {
            let p = [l1 * l2, l1 * h2, h1 * l2, h1 * h2];
            if !p.iter().all(|x| x.is_finite()) {
                return None;
            }
            let lo = p.iter().copied().fold(f32::INFINITY, f32::min);
            let hi = p.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            (lo.is_finite() && hi.is_finite() && lo <= hi).then_some((lo, hi))
        };
        let sq_iv = |l: f32, h: f32| -> Option<(f32, f32)> {
            let a = l * l;
            let b = h * h;
            if !a.is_finite() || !b.is_finite() {
                return None;
            }
            let lo = if l <= 0.0 && h >= 0.0 { 0.0 } else { a.min(b) };
            Some((lo, a.max(b)))
        };
        match &inst.op {
            Op::Bin(Bin::Add, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let (l1, h1) = self.float_bounds(*a, next)?;
                let (l2, h2) = self.float_bounds(*b, next)?;
                let (lo, hi) = (l1 + l2, h1 + h2);
                (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
            }
            Op::Bin(Bin::Sub, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let (l1, h1) = self.float_bounds(*a, next)?;
                let (l2, h2) = self.float_bounds(*b, next)?;
                let (lo, hi) = (l1 - h2, h1 - l2);
                (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
            }
            Op::Bin(Bin::Mul, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                if a == b {
                    let (l, h) = self.float_bounds(*a, next)?;
                    sq_iv(l, h)
                } else {
                    let (l1, h1) = self.float_bounds(*a, next)?;
                    let (l2, h2) = self.float_bounds(*b, next)?;
                    mul_iv(l1, h1, l2, h2)
                }
            }
            Op::Cast(Cast::UiToFp, x) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let TypeDef::Int(bits) = self.types[self.type_of(*x).0 as usize] else {
                    return None;
                };
                let hi = if bits >= 32 { 4_294_967_296.0f32 } else { ((1u64 << bits) - 1) as f32 };
                let lo = if let V::Inst(xi) = *x
                    && let Op::Bin(Bin::Or, oa, ob) = self.insts[xi as usize].op
                    && (self.int_k(oa).is_some_and(|(_, k)| k != 0)
                        || self.int_k(ob).is_some_and(|(_, k)| k != 0))
                {
                    1.0f32
                } else {
                    0.0f32
                };
                Some((lo, hi))
            }
            Op::Cast(Cast::SiToFp, x) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let TypeDef::Int(bits) = self.types[self.type_of(*x).0 as usize] else {
                    return None;
                };
                let hi = if bits >= 32 { 2_147_483_648.0f32 } else { (1u64 << (bits - 1)) as f32 };
                Some((-hi, hi))
            }
            Op::Select(_, t, f) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let (l1, h1) = self.float_bounds(*t, next)?;
                let (l2, h2) = self.float_bounds(*f, next)?;
                Some((l1.min(l2), h1.max(h2)))
            }
            Op::Phi(arms)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                    && !arms.is_empty()
                    && arms.len() <= 4 =>
            {
                let mut lo = f32::INFINITY;
                let mut hi = f32::NEG_INFINITY;
                for &(a, _) in arms {
                    let (al, ah) = self.float_bounds(a, next)?;
                    lo = lo.min(al);
                    hi = hi.max(ah);
                }
                (lo.is_finite() && hi.is_finite() && lo <= hi).then_some((lo, hi))
            }
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                match (name, args.first().and_then(|&op| self.int_value(op))) {
                    ("dx.op.unary.f32", Some(7)) => Some((0.0, 1.0)),
                    ("dx.op.unary.f32", Some(6)) => {
                        let (l, h) = self.float_bounds(*args.get(1)?, next)?;
                        let lo = if l <= 0.0 && h >= 0.0 { 0.0 } else { l.abs().min(h.abs()) };
                        Some((lo, l.abs().max(h.abs())))
                    }
                    ("dx.op.unary.f32", Some(12 | 13)) => {
                        let _ = self.float_bounds(*args.get(1)?, next)?;
                        Some((-1.0, 1.0))
                    }
                    ("dx.op.unary.f32", Some(21)) => {
                        let (l, h) = self.float_bounds(*args.get(1)?, next)?;
                        if h <= 120.0 {
                            let lo = if l < -150.0 { 0.0 } else { l.exp2() };
                            let hi = h.exp2();
                            (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
                        } else {
                            None
                        }
                    }
                    ("dx.op.unary.f32", Some(24)) => {
                        let (l, h) = self.float_bounds(*args.get(1)?, next)?;
                        (l >= 0.0).then(|| (l.sqrt(), h.sqrt()))
                    }
                    ("dx.op.binary.f32", Some(35)) => {
                        let (l1, h1) = self.float_bounds(*args.get(1)?, next)?;
                        let (l2, h2) = self.float_bounds(*args.get(2)?, next)?;
                        Some((l1.max(l2), h1.max(h2)))
                    }
                    ("dx.op.binary.f32", Some(36)) => {
                        let (l1, h1) = self.float_bounds(*args.get(1)?, next)?;
                        let (l2, h2) = self.float_bounds(*args.get(2)?, next)?;
                        Some((l1.min(l2), h1.min(h2)))
                    }
                    ("dx.op.tertiary.f32", Some(46)) => {
                        let [_, a, b, c] = args.as_slice() else { return None };
                        let (pl, ph) = if a == b {
                            let (l, h) = self.float_bounds(*a, next)?;
                            sq_iv(l, h)?
                        } else {
                            let (l1, h1) = self.float_bounds(*a, next)?;
                            let (l2, h2) = self.float_bounds(*b, next)?;
                            mul_iv(l1, h1, l2, h2)?
                        };
                        let (cl, ch) = self.float_bounds(*c, next)?;
                        let (lo, hi) = (pl + cl, ph + ch);
                        (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Proves float `v` is strictly positive (`>= eps > 0.0`,
    /// never `0.0`, negative, or `NaN`) for every possible input.
    pub(crate) fn min_positive_bound(&self, v: V, depth: u32) -> Option<f32> {
        if let Some(x) = self.f32_value(v) {
            return (x.is_finite() && x > 0.0).then_some(x);
        }
        let V::Inst(idx) = v else { return None };
        let next = depth.checked_sub(1)?;
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Bin(Bin::Add, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                if let Some(e) = self.min_positive_bound(*a, next)
                    && self.is_nonneg_not_nan(*b, next)
                {
                    return Some(e);
                }
                if let Some(e) = self.min_positive_bound(*b, next)
                    && self.is_nonneg_not_nan(*a, next)
                {
                    return Some(e);
                }
            }
            Op::Bin(Bin::Mul, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                if let (Some(la), Some(lb)) = (
                    self.min_positive_bound(*a, next),
                    self.min_positive_bound(*b, next),
                ) {
                    let p = la * lb;
                    if p.is_finite() && p > 0.0 {
                        return Some(p);
                    }
                }
            }
            Op::Select(_, t, f) => {
                if let (Some(a), Some(b)) = (self.min_positive_bound(*t, next), self.min_positive_bound(*f, next)) {
                    return Some(a.min(b));
                }
            }
            Op::Phi(arms) if !arms.is_empty() && arms.len() <= 4 => {
                let mut best = f32::INFINITY;
                let mut ok = true;
                for &(a, _) in arms {
                    if let Some(e) = self.min_positive_bound(a, next) {
                        best = best.min(e);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok && best.is_finite() && best > 0.0 {
                    return Some(best);
                }
            }
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                match (name, args.first().and_then(|&op| self.int_value(op))) {
                    ("dx.op.binary.f32", Some(35)) => {
                        let a = args.get(1).and_then(|&x| self.min_positive_bound(x, next));
                        let b = args.get(2).and_then(|&x| self.min_positive_bound(x, next));
                        match (a, b) {
                            (Some(x), Some(y)) => return Some(x.max(y)),
                            (Some(x), None) | (None, Some(x)) => return Some(x),
                            (None, None) => {}
                        }
                    }
                    ("dx.op.tertiary.f32", Some(46)) => {
                        if let [_, a, b, c] = args.as_slice()
                            && let Some(e) = self.min_positive_bound(*c, next)
                        {
                            let prod_nonneg = (*a == *b && !self.may_be_non_finite(*a, next))
                                || (self.is_nonneg_not_nan(*a, next)
                                    && self.is_nonneg_not_nan(*b, next));
                            if prod_nonneg {
                                return Some(e);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.float_bounds(v, next).and_then(|(lo, _)| (lo > 0.0).then_some(lo))
    }

    /// Proves float `v` can never be `±0.0` (so `fcmp oeq v, 0.0` is always false).
    pub(crate) fn is_provably_nonzero_float(&self, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_value(v) {
            return x.is_finite() && x != 0.0;
        }
        let Some(next) = depth.checked_sub(1) else { return false };
        if self.min_positive_bound(v, next).is_some() {
            return true;
        }
        if self.float_bounds(v, next).is_some_and(|(lo, hi)| lo > 0.0 || hi < 0.0) {
            return true;
        }
        let V::Inst(idx) = v else { return false };
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Select(_, t, f) => {
                self.is_provably_nonzero_float(*t, next) && self.is_provably_nonzero_float(*f, next)
            }
            Op::Bin(Bin::Sub, a, b)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                    && self.f32_value(*a) == Some(0.0) =>
            {
                self.is_provably_nonzero_float(*b, next)
            }
            Op::Call(f, args)
                if self.funcs[*f as usize].name == "dx.op.binary.f32"
                    && args.first().and_then(|&op| self.int_value(op)) == Some(36) =>
            {
                args.get(1)
                    .and_then(|&a| self.f32_value(a))
                    .is_some_and(|k| k.is_finite() && k < 0.0)
                    || args
                        .get(2)
                        .and_then(|&b| self.f32_value(b))
                        .is_some_and(|k| k.is_finite() && k < 0.0)
            }
            _ => false,
        }
    }

    /// Whether `v` may hold a non-finite float (`±Inf` or `NaN`) from a direct
    /// non-finite-producing op (`fdiv`/`v_rcp_f32`, `log2`, `rsqrt`, `exp2`, or
    /// a non-finite constant), traced up to `depth` hops through selects, phis,
    /// bitcasts, negations, and `fabs`.
    pub(crate) fn may_be_non_finite(&self, v: V, depth: u32) -> bool {
        match v {
            V::Const(_) => self.f32_value(v).is_some_and(|x| !x.is_finite()),
            V::Inst(idx) => {
                let inst = &self.insts[idx as usize];
                match &inst.op {
                    Op::Bin(Bin::SDiv, a, b) => {
                        if !matches!(self.types[inst.ty.0 as usize], TypeDef::Float) {
                            return false;
                        }
                        !(depth > 0
                            && !self.may_be_non_finite(*a, depth - 1)
                            && (self.min_positive_bound(*b, depth - 1).is_some()
                                || self
                                    .float_bounds(*b, depth - 1)
                                    .is_some_and(|(_, hi)| hi < 0.0)))
                    }
                    Op::Call(f, args) => {
                        let name = self.funcs[*f as usize].name.as_str();
                        if name == "dx.op.unary.f32" {
                            match args.first().and_then(|&op| self.int_value(op)) {
                                // 21 = Exp: exp2(<= 120.0) is always finite (even for -Inf).
                                Some(21) => {
                                    !(depth > 0
                                        && args.get(1).is_some_and(|&a| {
                                            self.is_nonpos_not_nan(a, depth - 1)
                                                || self
                                                    .float_bounds(a, depth - 1)
                                                    .is_some_and(|(_, hi)| hi <= 120.0)
                                        }))
                                }
                                // 23 = Log: log2(>= eps > 0) of a finite value is strictly finite.
                                Some(23) => {
                                    !(depth > 0
                                        && args.get(1).is_some_and(|&a| {
                                            !self.may_be_non_finite(a, depth - 1)
                                                && self.min_positive_bound(a, depth - 1).is_some()
                                        }))
                                }
                                // 25 = Rsqrt: rsqrt(>= eps > 0) is always finite.
                                Some(25) => {
                                    !(depth > 0
                                        && args
                                            .get(1)
                                            .and_then(|&a| self.min_positive_bound(a, depth - 1))
                                            .is_some())
                                }
                                // 6 = FAbs
                                Some(6) if depth > 0 => {
                                    args.get(1).is_some_and(|&a| self.may_be_non_finite(a, depth - 1))
                                }
                                _ => false,
                            }
                        } else {
                            false
                        }
                    }
                    Op::Bin(Bin::Sub, a, b)
                        if depth > 0
                            && matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                            && self.f32_value(*a) == Some(0.0) =>
                    {
                        self.may_be_non_finite(*b, depth - 1)
                    }
                    Op::Select(_, t, f) if depth > 0 => {
                        self.may_be_non_finite(*t, depth - 1)
                            || self.may_be_non_finite(*f, depth - 1)
                    }
                    Op::Phi(arms) if depth > 0 => {
                        arms.len() > 8
                            || arms.iter().any(|&(a, _)| self.may_be_non_finite(a, depth - 1))
                    }
                    Op::Cast(Cast::Bitcast, x) if depth > 0 => {
                        self.may_be_non_finite(*x, depth - 1)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn func_tags(&self) -> Vec<FuncTag> {
        self.funcs
            .iter()
            .map(|f| match f.name.as_str() {
                "dx.op.unary.f32" => FuncTag::UnaryF32,
                "dx.op.binary.f32" => FuncTag::BinaryF32,
                "dx.op.tertiary.f32" => FuncTag::TertiaryF32,
                n if n.starts_with("dx.op.storeOutput.")
                    || n.starts_with("dx.op.storeVertexOutput.") =>
                {
                    FuncTag::StoreOutput
                }
                n if n.starts_with("dx.op.isSpecialFloat.") => FuncTag::IsSpecialFloat,
                _ => FuncTag::Other,
            })
            .collect()
    }

    fn is_nonneg_not_nan_memo(&self, memo: &mut FpMemo, tags: &[FuncTag], idx: u32, next: u32) -> bool {
        let inst = &self.insts[idx as usize];
        let is_f32 = self.ty_f32 == Some(inst.ty);
        match &inst.op {
            Op::Cast(Cast::UiToFp, _) => true,
            Op::Bin(Bin::Mul, a, b) if is_f32 => {
                (*a == *b && !memo.may_be_non_finite(self, tags, *a, next))
                    || (memo.is_nonneg_not_nan(self, tags, *a, next)
                        && memo.is_nonneg_not_nan(self, tags, *b, next))
            }
            Op::Bin(Bin::Add, a, b) if is_f32 => {
                memo.is_nonneg_not_nan(self, tags, *a, next)
                    && memo.is_nonneg_not_nan(self, tags, *b, next)
            }
            Op::Select(_, t, f) => {
                memo.is_nonneg_not_nan(self, tags, *t, next)
                    && memo.is_nonneg_not_nan(self, tags, *f, next)
            }
            Op::Phi(arms) if !arms.is_empty() && arms.len() <= 4 => arms
                .iter()
                .all(|&(a, _)| memo.is_nonneg_not_nan(self, tags, a, next)),
            Op::Call(f, args) => match (tags[*f as usize], args.first().and_then(|&op| self.int_value(op))) {
                (FuncTag::UnaryF32, Some(7)) => true,
                (FuncTag::UnaryF32, Some(6 | 21 | 22)) => {
                    args.get(1).is_some_and(|&a| !memo.may_be_non_finite(self, tags, a, next))
                }
                (FuncTag::UnaryF32, Some(24 | 25)) => {
                    args.get(1).is_some_and(|&a| memo.is_nonneg_not_nan(self, tags, a, next))
                }
                (FuncTag::BinaryF32, Some(35)) => {
                    args.get(1).is_some_and(|&a| memo.is_nonneg_not_nan(self, tags, a, next))
                        || args.get(2).is_some_and(|&b| memo.is_nonneg_not_nan(self, tags, b, next))
                }
                (FuncTag::BinaryF32, Some(36)) => {
                    args.get(1).is_some_and(|&a| memo.is_nonneg_not_nan(self, tags, a, next))
                        && args.get(2).is_some_and(|&b| memo.is_nonneg_not_nan(self, tags, b, next))
                }
                (FuncTag::TertiaryF32, Some(46)) => {
                    if let [_, a, b, c] = args.as_slice() {
                        let prod_nonneg = (*a == *b && !memo.may_be_non_finite(self, tags, *a, next))
                            || (memo.is_nonneg_not_nan(self, tags, *a, next)
                                && memo.is_nonneg_not_nan(self, tags, *b, next));
                        prod_nonneg && memo.is_nonneg_not_nan(self, tags, *c, next)
                    } else {
                        false
                    }
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn is_nonpos_not_nan_memo(&self, memo: &mut FpMemo, tags: &[FuncTag], idx: u32, next: u32) -> bool {
        let inst = &self.insts[idx as usize];
        let is_f32 = self.ty_f32 == Some(inst.ty);
        match &inst.op {
            Op::Bin(Bin::Sub, a, b) if is_f32 && self.f32_value(*a) == Some(0.0) => {
                memo.is_nonneg_not_nan(self, tags, *b, next)
            }
            Op::Bin(Bin::Mul, a, b) if is_f32 => {
                (self.f32_value(*a).is_some_and(|k| k.is_finite() && k <= 0.0)
                    && memo.is_nonneg_not_nan(self, tags, *b, next))
                    || (self.f32_value(*b).is_some_and(|k| k.is_finite() && k <= 0.0)
                        && memo.is_nonneg_not_nan(self, tags, *a, next))
            }
            Op::Select(_, t, f) => {
                memo.is_nonpos_not_nan(self, tags, *t, next)
                    && memo.is_nonpos_not_nan(self, tags, *f, next)
            }
            Op::Phi(arms) if !arms.is_empty() && arms.len() <= 4 => arms
                .iter()
                .all(|&(a, _)| memo.is_nonpos_not_nan(self, tags, a, next)),
            Op::Call(f, args)
                if tags[*f as usize] == FuncTag::BinaryF32
                    && args.first().and_then(|&op| self.int_value(op)) == Some(36) =>
            {
                args.get(1).is_some_and(|&a| memo.is_nonpos_not_nan(self, tags, a, next))
                    || args.get(2).is_some_and(|&b| memo.is_nonpos_not_nan(self, tags, b, next))
            }
            _ => false,
        }
    }

    fn float_bounds_memo(&self, memo: &mut FpMemo, tags: &[FuncTag], idx: u32, next: u32) -> Option<(f32, f32)> {
        let inst = &self.insts[idx as usize];
        let is_f32 = self.ty_f32 == Some(inst.ty);
        let mul_iv = |l1: f32, h1: f32, l2: f32, h2: f32| -> Option<(f32, f32)> {
            let p = [l1 * l2, l1 * h2, h1 * l2, h1 * h2];
            if !p.iter().all(|x| x.is_finite()) {
                return None;
            }
            let lo = p.iter().copied().fold(f32::INFINITY, f32::min);
            let hi = p.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            (lo.is_finite() && hi.is_finite() && lo <= hi).then_some((lo, hi))
        };
        let sq_iv = |l: f32, h: f32| -> Option<(f32, f32)> {
            let a = l * l;
            let b = h * h;
            if !a.is_finite() || !b.is_finite() {
                return None;
            }
            let lo = if l <= 0.0 && h >= 0.0 { 0.0 } else { a.min(b) };
            Some((lo, a.max(b)))
        };
        match &inst.op {
            Op::Bin(Bin::Add, a, b) if is_f32 => {
                let (l1, h1) = memo.float_bounds(self, tags, *a, next)?;
                let (l2, h2) = memo.float_bounds(self, tags, *b, next)?;
                let (lo, hi) = (l1 + l2, h1 + h2);
                (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
            }
            Op::Bin(Bin::Sub, a, b) if is_f32 => {
                let (l1, h1) = memo.float_bounds(self, tags, *a, next)?;
                let (l2, h2) = memo.float_bounds(self, tags, *b, next)?;
                let (lo, hi) = (l1 - h2, h1 - l2);
                (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
            }
            Op::Bin(Bin::Mul, a, b) if is_f32 => {
                if a == b {
                    let (l, h) = memo.float_bounds(self, tags, *a, next)?;
                    sq_iv(l, h)
                } else {
                    let (l1, h1) = memo.float_bounds(self, tags, *a, next)?;
                    let (l2, h2) = memo.float_bounds(self, tags, *b, next)?;
                    mul_iv(l1, h1, l2, h2)
                }
            }
            Op::Cast(Cast::UiToFp, x) if is_f32 => {
                let TypeDef::Int(bits) = self.types[self.type_of(*x).0 as usize] else {
                    return None;
                };
                let hi = if bits >= 32 { 4_294_967_296.0f32 } else { ((1u64 << bits) - 1) as f32 };
                let lo = if let V::Inst(xi) = *x
                    && let Op::Bin(Bin::Or, oa, ob) = self.insts[xi as usize].op
                    && (self.int_k(oa).is_some_and(|(_, k)| k != 0)
                        || self.int_k(ob).is_some_and(|(_, k)| k != 0))
                {
                    1.0f32
                } else {
                    0.0f32
                };
                Some((lo, hi))
            }
            Op::Cast(Cast::SiToFp, x) if is_f32 => {
                let TypeDef::Int(bits) = self.types[self.type_of(*x).0 as usize] else {
                    return None;
                };
                let hi = if bits >= 32 { 2_147_483_648.0f32 } else { (1u64 << (bits - 1)) as f32 };
                Some((-hi, hi))
            }
            Op::Select(_, t, f) if is_f32 => {
                let (l1, h1) = memo.float_bounds(self, tags, *t, next)?;
                let (l2, h2) = memo.float_bounds(self, tags, *f, next)?;
                Some((l1.min(l2), h1.max(h2)))
            }
            Op::Phi(arms) if is_f32 && !arms.is_empty() && arms.len() <= 4 => {
                let mut lo = f32::INFINITY;
                let mut hi = f32::NEG_INFINITY;
                for &(a, _) in arms {
                    let (al, ah) = memo.float_bounds(self, tags, a, next)?;
                    lo = lo.min(al);
                    hi = hi.max(ah);
                }
                (lo.is_finite() && hi.is_finite() && lo <= hi).then_some((lo, hi))
            }
            Op::Call(f, args) => match (tags[*f as usize], args.first().and_then(|&op| self.int_value(op))) {
                (FuncTag::UnaryF32, Some(7)) => Some((0.0, 1.0)),
                (FuncTag::UnaryF32, Some(6)) => {
                    let (l, h) = memo.float_bounds(self, tags, *args.get(1)?, next)?;
                    let lo = if l <= 0.0 && h >= 0.0 { 0.0 } else { l.abs().min(h.abs()) };
                    Some((lo, l.abs().max(h.abs())))
                }
                (FuncTag::UnaryF32, Some(12 | 13)) => {
                    let _ = memo.float_bounds(self, tags, *args.get(1)?, next)?;
                    Some((-1.0, 1.0))
                }
                (FuncTag::UnaryF32, Some(21)) => {
                    let (l, h) = memo.float_bounds(self, tags, *args.get(1)?, next)?;
                    if h <= 120.0 {
                        let lo = if l < -150.0 { 0.0 } else { l.exp2() };
                        let hi = h.exp2();
                        (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
                    } else {
                        None
                    }
                }
                (FuncTag::UnaryF32, Some(24)) => {
                    let (l, h) = memo.float_bounds(self, tags, *args.get(1)?, next)?;
                    (l >= 0.0).then(|| (l.sqrt(), h.sqrt()))
                }
                (FuncTag::BinaryF32, Some(35)) => {
                    let (l1, h1) = memo.float_bounds(self, tags, *args.get(1)?, next)?;
                    let (l2, h2) = memo.float_bounds(self, tags, *args.get(2)?, next)?;
                    Some((l1.max(l2), h1.max(h2)))
                }
                (FuncTag::BinaryF32, Some(36)) => {
                    let (l1, h1) = memo.float_bounds(self, tags, *args.get(1)?, next)?;
                    let (l2, h2) = memo.float_bounds(self, tags, *args.get(2)?, next)?;
                    Some((l1.min(l2), h1.min(h2)))
                }
                (FuncTag::TertiaryF32, Some(46)) => {
                    let [_, a, b, c] = args.as_slice() else { return None };
                    let (pl, ph) = if a == b {
                        let (l, h) = memo.float_bounds(self, tags, *a, next)?;
                        sq_iv(l, h)?
                    } else {
                        let (l1, h1) = memo.float_bounds(self, tags, *a, next)?;
                        let (l2, h2) = memo.float_bounds(self, tags, *b, next)?;
                        mul_iv(l1, h1, l2, h2)?
                    };
                    let (cl, ch) = memo.float_bounds(self, tags, *c, next)?;
                    let (lo, hi) = (pl + cl, ph + ch);
                    (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn min_positive_bound_memo(&self, memo: &mut FpMemo, tags: &[FuncTag], idx: u32, next: u32) -> Option<f32> {
        let inst = &self.insts[idx as usize];
        let is_f32 = self.ty_f32 == Some(inst.ty);
        match &inst.op {
            Op::Bin(Bin::Add, a, b) if is_f32 => {
                if let Some(e) = memo.min_positive_bound(self, tags, *a, next)
                    && memo.is_nonneg_not_nan(self, tags, *b, next)
                {
                    return Some(e);
                }
                if let Some(e) = memo.min_positive_bound(self, tags, *b, next)
                    && memo.is_nonneg_not_nan(self, tags, *a, next)
                {
                    return Some(e);
                }
            }
            Op::Bin(Bin::Mul, a, b) if is_f32 => {
                if let (Some(la), Some(lb)) = (
                    memo.min_positive_bound(self, tags, *a, next),
                    memo.min_positive_bound(self, tags, *b, next),
                ) {
                    let p = la * lb;
                    if p.is_finite() && p > 0.0 {
                        return Some(p);
                    }
                }
            }
            Op::Select(_, t, f) => {
                if let (Some(a), Some(b)) = (
                    memo.min_positive_bound(self, tags, *t, next),
                    memo.min_positive_bound(self, tags, *f, next),
                ) {
                    return Some(a.min(b));
                }
            }
            Op::Phi(arms) if !arms.is_empty() && arms.len() <= 4 => {
                let mut best = f32::INFINITY;
                let mut ok = true;
                for &(a, _) in arms {
                    if let Some(e) = memo.min_positive_bound(self, tags, a, next) {
                        best = best.min(e);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok && best.is_finite() && best > 0.0 {
                    return Some(best);
                }
            }
            Op::Call(f, args) => match (tags[*f as usize], args.first().and_then(|&op| self.int_value(op))) {
                (FuncTag::BinaryF32, Some(35)) => {
                    let a = args.get(1).and_then(|&x| memo.min_positive_bound(self, tags, x, next));
                    let b = args.get(2).and_then(|&x| memo.min_positive_bound(self, tags, x, next));
                    match (a, b) {
                        (Some(x), Some(y)) => return Some(x.max(y)),
                        (Some(x), None) | (None, Some(x)) => return Some(x),
                        (None, None) => {}
                    }
                }
                (FuncTag::TertiaryF32, Some(46)) => {
                    if let [_, a, b, c] = args.as_slice()
                        && let Some(e) = memo.min_positive_bound(self, tags, *c, next)
                    {
                        let prod_nonneg = (*a == *b && !memo.may_be_non_finite(self, tags, *a, next))
                            || (memo.is_nonneg_not_nan(self, tags, *a, next)
                                && memo.is_nonneg_not_nan(self, tags, *b, next));
                        if prod_nonneg {
                            return Some(e);
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
        memo.float_bounds(self, tags, V::Inst(idx), next)
            .and_then(|(lo, _)| (lo > 0.0).then_some(lo))
    }

    fn may_be_non_finite_memo(&self, memo: &mut FpMemo, tags: &[FuncTag], idx: u32, depth: u32) -> bool {
        let inst = &self.insts[idx as usize];
        let is_f32 = self.ty_f32 == Some(inst.ty);
        match &inst.op {
            Op::Bin(Bin::SDiv, a, b) => {
                if !is_f32 {
                    return false;
                }
                !(depth > 0
                    && !memo.may_be_non_finite(self, tags, *a, depth - 1)
                    && (memo.min_positive_bound(self, tags, *b, depth - 1).is_some()
                        || memo
                            .float_bounds(self, tags, *b, depth - 1)
                            .is_some_and(|(_, hi)| hi < 0.0)))
            }
            Op::Call(f, args) => {
                if tags[*f as usize] == FuncTag::UnaryF32 {
                    match args.first().and_then(|&op| self.int_value(op)) {
                        Some(21) => {
                            !(depth > 0
                                && args.get(1).is_some_and(|&a| {
                                    memo.is_nonpos_not_nan(self, tags, a, depth - 1)
                                        || memo
                                            .float_bounds(self, tags, a, depth - 1)
                                            .is_some_and(|(_, hi)| hi <= 120.0)
                                }))
                        }
                        Some(23) => {
                            !(depth > 0
                                && args.get(1).is_some_and(|&a| {
                                    !memo.may_be_non_finite(self, tags, a, depth - 1)
                                        && memo.min_positive_bound(self, tags, a, depth - 1).is_some()
                                }))
                        }
                        Some(25) => {
                            !(depth > 0
                                && args
                                    .get(1)
                                    .and_then(|&a| memo.min_positive_bound(self, tags, a, depth - 1))
                                    .is_some())
                        }
                        Some(6) if depth > 0 => {
                            args.get(1)
                                .is_some_and(|&a| memo.may_be_non_finite(self, tags, a, depth - 1))
                        }
                        _ => false,
                    }
                } else {
                    false
                }
            }
            Op::Bin(Bin::Sub, a, b)
                if depth > 0 && is_f32 && self.f32_value(*a) == Some(0.0) =>
            {
                memo.may_be_non_finite(self, tags, *b, depth - 1)
            }
            Op::Select(_, t, f) if depth > 0 => {
                memo.may_be_non_finite(self, tags, *t, depth - 1)
                    || memo.may_be_non_finite(self, tags, *f, depth - 1)
            }
            Op::Phi(arms) if depth > 0 => {
                arms.len() > 8
                    || arms
                        .iter()
                        .any(|&(a, _)| memo.may_be_non_finite(self, tags, a, depth - 1))
            }
            Op::Cast(Cast::Bitcast, x) if depth > 0 => {
                memo.may_be_non_finite(self, tags, *x, depth - 1)
            }
            _ => false,
        }
    }

    /// Protect both the strict dataflow cone and local operations that can
    /// produce or consume non-finite values from `fast` and `FMad` contraction.
    pub(super) fn strict_fp_insts(&self) -> Vec<bool> {
        let tags = self.func_tags();
        // Cone split adapted from upstream's victory PR #1141 (1dad346e).
        // The walk uses the strict bit as its visited marker. Setting it for
        // local guards first would stop the walk before their operands.
        let mut strict = self.strict_fp_cone(&tags);
        // Even outside the cone, keep expected infinities such as 1.0 / 0.0
        // in ShallowWaterSim and log2(0.0) * 0.25 in PS_FoamIntensity.
        // Memoize every recursive FP query across `(idx, depth)` so shared FP DAGs
        // run in linear O(N * d) time instead of worst-case exponential O(4^d).
        let mut memo = FpMemo::with_capacity(self.insts.len() / 2);
        let mut nf_top: Vec<u8> = vec![0; self.insts.len()];
        let mut non_finite = |v: V| -> bool {
            match v {
                V::Inst(idx) => {
                    let slot = &mut nf_top[idx as usize];
                    if *slot == 0 {
                        *slot = if memo.may_be_non_finite(self, &tags, v, 4) { 2 } else { 1 };
                    }
                    *slot == 2
                }
                _ => memo.may_be_non_finite(self, &tags, v, 4),
            }
        };
        for blk in &self.blocks {
            for &i in &blk.body {
                let inst = &self.insts[i as usize];
                if strict[i as usize] || self.ty_f32 != Some(inst.ty) {
                    continue;
                }
                strict[i as usize] = match &inst.op {
                    // Keep every f32 division strict: even a positive lower bound on `b`
                    // (e.g. `max(denom, 1e-20)`) can overflow `a / b` to `+Inf`, and
                    // `nnan ninf nsz arcp` on `fdiv` breaks reciprocal/radiance guards.
                    Op::Bin(Bin::SDiv, _, _) => true,
                    Op::Bin(Bin::Add | Bin::Sub | Bin::Mul, a, b) => {
                        non_finite(*a) || non_finite(*b)
                    }
                    _ => false,
                };
            }
        }
        // Any surviving legacy-mul guard (`select(zero, 0.0, a * b)`) must keep its
        // multiply strictly IEEE-exact so `nnan`/`ninf`/`nsz` cannot let the GPU
        // driver fold away `0 * Inf/NaN = +0.0`.
        for &gid in &self.legacy_mul_guards {
            if let Some(inst) = self.insts.get(gid as usize)
                && let Op::Select(_, _, V::Inst(mi)) = inst.op
                && let Some(slot) = strict.get_mut(mi as usize)
            {
                *slot = true;
            }
        }
        strict
    }

    /// Instructions contributing to outputs and checks that require strict math:
    /// - The full backward dataflow cone of every `storeOutput` /
    ///   `storeVertexOutput` targeting `self.strict_outputs` (`SV_Position`,
    ///   `SV_Depth*`, `SV_ClipDistance`, `SV_CullDistance`), including through
    ///   LDS loads/stores.
    /// - The full backward dataflow cone of `dx.op.isSpecialFloat.*` and
    ///   `fcmp ord` / `uno` so `nnan`/`ninf` never eliminates NaN/Inf checks
    ///   in iterative simulations (`ShallowWaterSim`, `PS_InteractionFoam`).
    fn strict_fp_cone(&self, tags: &[FuncTag]) -> Vec<bool> {
        let mut strict = vec![false; self.insts.len()];
        let mut seeds: Vec<V> = Vec::new();
        for blk in &self.blocks {
            for &i in &blk.body {
                match &self.insts[i as usize].op {
                    Op::Cmp(p, a, b) if matches!(*p, pred::ORD | pred::UNO) => {
                        seeds.push(*a);
                        seeds.push(*b);
                    }
                    Op::Call(f, args) => match tags[*f as usize] {
                        FuncTag::StoreOutput
                            if !self.strict_outputs.is_empty()
                                && let Some(&sig_v) = args.get(1)
                                && let Some(sig_id) = self.int_value(sig_v)
                                && u32::try_from(sig_id)
                                    .ok()
                                    .is_some_and(|id| self.strict_outputs.contains(&id))
                                && let Some(&val) = args.get(4) =>
                        {
                            seeds.push(val);
                        }
                        FuncTag::IsSpecialFloat if let Some(&val) = args.get(1) => {
                            seeds.push(val);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        if !seeds.is_empty() {
            self.backward_cone(&seeds, &mut strict);
        }
        // Any surviving legacy-mul guard (`select(zero, 0.0, a * b)`) must keep its
        // multiply strictly IEEE-exact so `nnan`/`ninf`/`nsz` cannot let the GPU
        // driver fold away `0 * Inf/NaN = +0.0`.
        for &gid in &self.legacy_mul_guards {
            if let Some(inst) = self.insts.get(gid as usize)
                && let Op::Select(_, _, V::Inst(mi)) = inst.op
                && let Some(slot) = strict.get_mut(mi as usize)
            {
                *slot = true;
            }
        }
        strict
    }

    pub fn mark_whole_quad(&mut self, block: usize) {
        self.whole_quad.insert(block);
    }

    /// Gives constant `old` the content of `new` (both stay valid).
    pub fn replace_const(&mut self, old: V, new: V) {
        if let (V::Const(o), V::Const(n)) = (old, new) {
            self.consts[o as usize] = self.consts[n as usize].clone();
        }
    }

    /// Looks up an already-declared `dx.op.<name>` function without allocating
    /// a `String` or parameter `Vec<Ty>` on hit, verifying its stored signature
    /// matches `(ret, [opcode_ty, args...])` so no type-table side effect is
    /// ever bypassed on a mismatch.
    pub(crate) fn existing_dx_op(
        &self,
        name: &str,
        ret: Ty,
        opcode_ty: Ty,
        args: &[V],
    ) -> Option<V> {
        let mut buf = [0u8; 64];
        let id = if 6 + name.len() <= buf.len() {
            buf[..6].copy_from_slice(b"dx.op.");
            buf[6..6 + name.len()].copy_from_slice(name.as_bytes());
            let key = std::str::from_utf8(&buf[..6 + name.len()]).ok()?;
            *self.func_ids.get(key)?
        } else {
            let full = format!("dx.op.{name}");
            *self.func_ids.get(&full)?
        };
        let fty = self.funcs[id as usize].ty;
        let TypeDef::Func(f_ret, ref f_params) = self.types[fty.0 as usize] else {
            return None;
        };
        if f_ret != ret || f_params.len() != 1 + args.len() || f_params[0] != opcode_ty {
            return None;
        }
        for (&p, &a) in f_params[1..].iter().zip(args) {
            if p != self.type_of(a) {
                return None;
            }
        }
        Some(V::Func(id))
    }

    /// A function declaration (or `main` with `body`), found by name.
    pub fn function(&mut self, name: &str, ty: Ty, attr: Option<Attr>, body: bool) -> V {
        if let Some(&i) = self.func_ids.get(name) {
            return V::Func(i);
        }
        let i = self.funcs.len() as u32;
        self.funcs.push(Func {
            name: name.into(),
            ty,
            attr,
            body,
        });
        self.func_ids.insert(name.into(), i);
        V::Func(i)
    }

    /// An external global of type `ty` in address space `space` (DXIL
    /// declares thread-group shared memory this way).
    pub fn global(&mut self, name: &str, ty: Ty, space: u32) -> V {
        let ptr = self.ptr_in(ty, space);
        self.globals.push(Global {
            name: name.into(),
            ty,
            ptr,
            space,
            init: None,
            private: false,
        });
        V::Global(self.globals.len() as u32 - 1)
    }

    /// A per-invocation variable (an internal, written global, `static` in
    /// HLSL terms), first undefined.
    pub fn private_global(&mut self, name: &str, ty: Ty) -> V {
        let undef = self.undef(ty);
        let V::Const(u) = undef else { unreachable!() };
        let g = self.global(name, ty, 0);
        if let V::Global(n) = g {
            self.globals[n as usize].init = Some(u);
            self.globals[n as usize].private = true;
        }
        g
    }

    /// An internal constant global initialised with the constant `init`.
    pub fn constant_global(&mut self, name: &str, init: V) -> V {
        let V::Const(i) = init else {
            panic!("a global initialised with a non-constant")
        };
        let ty = self.consts[i as usize].0;
        let g = self.global(name, ty, 0);
        if let V::Global(n) = g {
            self.globals[n as usize].init = Some(i);
        }
        g
    }

    pub fn new_block(&mut self) -> usize {
        self.blocks.push(Block::default());
        self.blocks.len() - 1
    }

    /// Blocks made so far.
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Instructions made so far (`VICTORY_F16_NATIVE`'s operation counts).
    pub fn inst_count(&self) -> usize {
        self.insts.len()
    }

    pub fn type_of(&self, v: V) -> Ty {
        match v {
            V::Global(i) => self.globals[i as usize].ptr,
            V::Const(i) => self.consts[i as usize].0,
            V::Inst(i) => self.insts[i as usize].ty,
            V::Func(i) => {
                let t = self.funcs[i as usize].ty;
                *self
                    .type_ids
                    .get(&TypeDef::Ptr(t, 0))
                    .map(|t| Ty(*t))
                    .as_ref()
                    .expect("function pointer type")
            }
        }
    }

    fn push(&mut self, block: usize, ty: Ty, op: Op) -> V {
        let i = self.insts.len() as u32;
        self.insts.push(Inst { ty, op });
        // Terminators are kept apart, so a block can still grow at its end.
        self.blocks[block].body.push(i);
        V::Inst(i)
    }

    pub fn bin(&mut self, block: usize, op: Bin, a: V, b: V) -> V {
        let ty = self.type_of(a);
        self.push(block, ty, Op::Bin(op, a, b))
    }
    pub fn cast(&mut self, block: usize, op: Cast, v: V, to: Ty) -> V {
        self.push(block, to, Op::Cast(op, v))
    }
    pub fn cmp(&mut self, block: usize, pred: u8, a: V, b: V) -> V {
        let t = self.int(1);
        self.push(block, t, Op::Cmp(pred, a, b))
    }
    pub fn select(&mut self, block: usize, c: V, t: V, f: V) -> V {
        let ty = self.type_of(t);
        self.push(block, ty, Op::Select(c, t, f))
    }
    pub fn extract(&mut self, block: usize, agg: V, index: u32) -> V {
        let ty = match &self.types[self.type_of(agg).0 as usize] {
            TypeDef::Struct(_, f) => f[index as usize],
            TypeDef::Array(_, t) => *t,
            t => panic!("extractvalue from {t:?}"),
        };
        self.push(block, ty, Op::Extract(agg, index))
    }
    pub fn call(&mut self, block: usize, f: V, args: Vec<V>) -> V {
        let V::Func(i) = f else {
            panic!("call of a non-function")
        };
        let TypeDef::Func(ret, _) = self.types[self.funcs[i as usize].ty.0 as usize] else {
            unreachable!()
        };
        self.push(block, ret, Op::Call(i, args))
    }
    /// A phi at the top of `block`; incoming values come with [`Module::set_phi`].
    pub fn phi(&mut self, block: usize, ty: Ty) -> V {
        let i = self.insts.len() as u32;
        self.insts.push(Inst {
            ty,
            op: Op::Phi(Vec::new()),
        });
        self.blocks[block].phis.push(i);
        V::Inst(i)
    }
    /// The address of element `index` of the array `ptr` points to.
    pub fn element(&mut self, block: usize, ptr: V, index: V) -> V {
        let TypeDef::Ptr(arr, space) = self.types[self.type_of(ptr).0 as usize] else {
            panic!("element of a non-pointer")
        };
        let TypeDef::Array(_, elem) = self.types[arr.0 as usize] else {
            panic!("element of a non-array")
        };
        let ty = self.ptr_in(elem, space);
        let zero = self.i32(0);
        self.push(block, ty, Op::Gep(arr, ptr, vec![zero, index]))
    }
    pub fn load(&mut self, block: usize, ptr: V) -> V {
        let TypeDef::Ptr(ty, _) = self.types[self.type_of(ptr).0 as usize] else {
            panic!("load from a non-pointer")
        };
        self.push(block, ty, Op::Load(ptr))
    }
    pub fn store(&mut self, block: usize, ptr: V, value: V) {
        let void = self.void();
        self.push(block, void, Op::Store(ptr, value));
    }
    pub fn store_id(&mut self, block: usize, ptr: V, value: V) -> u32 {
        let void = self.void();
        let V::Inst(id) = self.push(block, void, Op::Store(ptr, value)) else {
            unreachable!()
        };
        id
    }
    pub fn atomic(&mut self, block: usize, op: Rmw, ptr: V, value: V) -> V {
        let ty = self.type_of(value);
        self.push(block, ty, Op::AtomicRmw(op, ptr, value))
    }
    /// The old value of a compare-exchange.
    pub fn cmpxchg(&mut self, block: usize, ptr: V, expected: V, new: V) -> V {
        let (i32t, i1) = (self.type_of(new), self.int(1));
        let pair = self.ty(TypeDef::Struct(None, vec![i32t, i1]));
        let r = self.push(block, pair, Op::CmpXchg(ptr, expected, new));
        self.extract(block, r, 0)
    }

    pub fn set_phi(&mut self, phi: V, incoming: Vec<(V, usize)>) {
        let V::Inst(i) = phi else { panic!() };
        self.insts[i as usize].op = Op::Phi(incoming);
    }

    /// Moves instructions from `pos` onward and the outgoing terminator into a
    /// fresh tail block, rewriting successor phi predecessor blocks accordingly.
    #[allow(dead_code)]
    pub(super) fn split_tail(&mut self, block: usize, pos: usize) -> usize {
        let tail = self.new_block();
        self.blocks[tail].body = self.blocks[block].body.split_off(pos);
        self.blocks[tail].term = self.blocks[block].term.take();
        for &s in successors(self.blocks[tail].term).iter() {
            for &id in &self.blocks[s].phis {
                if let Op::Phi(inc) = &mut self.insts[id as usize].op {
                    for (_, p) in inc {
                        if *p == block {
                            *p = tail;
                        }
                    }
                }
            }
        }
        tail
    }

    /// Removes instructions matching `pred` from `blocks[block].body`.
    #[allow(dead_code)]
    pub(crate) fn remove_body_insts(&mut self, block: usize, pred: impl Fn(u32) -> bool) {
        self.blocks[block].body.retain(|&id| !pred(id));
    }

    /// Whether any live instruction emitted from reachable blocks uses `half` or `i16`.
    pub fn uses_16bit(&self) -> bool {
        let is_16 = |ty: Ty| matches!(self.types[ty.0 as usize], TypeDef::Half | TypeDef::Int(16));
        if !self.types.iter().any(|t| matches!(t, TypeDef::Half | TypeDef::Int(16))) {
            return false;
        }
        let live = self.live();
        let mut seen = vec![false; self.blocks.len()];
        let mut stack = Vec::new();
        if !seen.is_empty() {
            seen[0] = true;
            stack.push(0usize);
        }
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if s < seen.len() && !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        for (b, blk) in self.blocks.iter().enumerate() {
            if !seen[b] {
                continue;
            }
            for &i in blk.phis.iter().filter(|&&i| live[i as usize]).chain(&blk.body) {
                let inst = &self.insts[i as usize];
                if is_16(inst.ty) {
                    return true;
                }
                let mut found = false;
                for_each_operand(&inst.op, |v| {
                    found |= is_16(self.type_of(v));
                });
                if found {
                    return true;
                }
            }
        }
        false
    }

    /// Inspects the module's `addrspace(3)` `@lds` global so `Shader::lds` and
    /// `Shader::lds_dwords` stay synchronized with `PSV0` after LDS stripping.
    pub(crate) fn resolve_lds_state(&self) -> LdsState {
        let mut found: Option<(u32, u32)> = None;
        for (idx, g) in self.globals.iter().enumerate() {
            if g.space != 3 {
                continue;
            }
            if found.is_some() || g.init.is_some() || g.name != "lds" {
                return LdsState::Unsupported;
            }
            let TypeDef::Array(len, elem_ty) = self.types[g.ty.0 as usize] else {
                return LdsState::Unsupported;
            };
            if len == 0 || self.types[elem_ty.0 as usize] != TypeDef::Int(32) {
                return LdsState::Unsupported;
            }
            if self.types[g.ptr.0 as usize] != TypeDef::Ptr(g.ty, 3) {
                return LdsState::Unsupported;
            }
            found = Some((idx as u32, len));
        }
        match found {
            Some((idx, dwords)) => LdsState::Valid {
                global: V::Global(idx),
                dwords,
            },
            None => LdsState::Absent,
        }
    }

    pub fn terminate(&mut self, block: usize, t: Term) {
        self.blocks[block].term = Some(t);
    }

    /// How `block` ends, once it does.
    pub fn term(&self, block: usize) -> Option<Term> {
        self.blocks[block].term
    }

    pub fn md_str(&mut self, s: &str) -> Md {
        self.mds.push(MdDef::Str(s.into()));
        Md(self.mds.len() as u32 - 1)
    }
    pub fn md_value(&mut self, v: V) -> Md {
        let ty = self.type_of(v);
        self.mds.push(MdDef::Value(ty, v));
        Md(self.mds.len() as u32 - 1)
    }
    pub fn md_node(&mut self, ops: Vec<Option<Md>>) -> Md {
        self.mds.push(MdDef::Node(ops));
        Md(self.mds.len() as u32 - 1)
    }
    pub fn named_md(&mut self, name: &str, nodes: Vec<Md>) {
        self.named.push((name.into(), nodes));
    }

    /// The module as bitcode.
    /// Which instructions are written: every body instruction, the branch
    /// conditions, and whatever they read, transitively (a phi nothing reads
    /// is dropped). A worklist visits each instruction once, so a long chain
    /// of merges costs one pass, not one pass per merge.
    fn live(&self) -> Vec<bool> {
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        // Mark every body instruction live up front without queueing it:
        // body instructions are always live, so only non-body instructions
        // (phis) ever enter `work`.
        for b in &self.blocks {
            for &i in &b.body {
                live[i as usize] = true;
            }
        }
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for b in &self.blocks {
            for &i in &b.body {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    mark(&mut live, &mut work, v);
                });
            }
            if let Some(Term::CondBr(c, ..)) = b.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v);
            });
        }
        live
    }

    /// Truncates `consts`, `funcs`, and `types` back to saved lengths on pass rollback,
    /// invalidating any cached fast-lookup slots referencing truncated indices.
    pub(super) fn rollback_tables(&mut self, consts_len: usize, funcs_len: usize, types_len: usize) {
        let drop_const = |slot: &mut Option<V>| {
            if matches!(*slot, Some(V::Const(i)) if (i as usize) >= consts_len) {
                *slot = None;
            }
        };
        if self.consts.len() > consts_len {
            for made in self.consts.drain(consts_len..) {
                self.const_ids.remove(&made);
            }
            for slot in &mut self.const_i32_small {
                drop_const(slot);
            }
            drop_const(&mut self.const_i32_neg1);
            for slot in &mut self.const_i8_small {
                drop_const(slot);
            }
            for slot in &mut self.const_bool {
                drop_const(slot);
            }
            for slot in &mut self.const_f32_hot {
                drop_const(slot);
            }
        }
        if self.funcs.len() > funcs_len {
            for f in self.funcs.drain(funcs_len..) {
                self.func_ids.remove(&f.name);
            }
        }
        let drop_ty = |slot: &mut Option<Ty>| {
            if matches!(*slot, Some(Ty(i)) if (i as usize) >= types_len) {
                *slot = None;
            }
        };
        if self.types.len() > types_len {
            for ty in self.types.drain(types_len..) {
                self.type_ids.remove(&ty);
            }
            drop_ty(&mut self.ty_void);
            drop_ty(&mut self.ty_i1);
            drop_ty(&mut self.ty_i8);
            drop_ty(&mut self.ty_i32);
            drop_ty(&mut self.ty_f32);
            drop_ty(&mut self.ty_dimensions);
            drop_ty(&mut self.ty_res_ret_i32);
        }
    }

    fn reachable_graph(&self) -> (Vec<usize>, Vec<Vec<usize>>) {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let rpo = post;
        let mut preds = vec![Vec::new(); n];
        for &b in &rpo {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        (rpo, preds)
    }

    /// Bypass empty single-predecessor join edges before repairing latches.
    /// A second edge from the same block could carry a different phi value,
    /// so leave that triangle intact.
    pub fn skip_empty_edges(&mut self) {
        if self.blocks.is_empty() {
            return;
        }
        let (rpo, mut preds) = self.reachable_graph();
        for edge in rpo.into_iter().skip(1) {
            let block = &self.blocks[edge];
            if !block.phis.is_empty() || !block.body.is_empty() {
                continue;
            }
            let Some(Term::Br(target)) = block.term else { continue };
            let [from] = preds[edge][..] else { continue };
            if target == edge || from == edge || target == from || preds[target].contains(&from) {
                continue;
            }
            let term = match self.blocks[from].term {
                Some(Term::Br(t)) => {
                    debug_assert_eq!(t, edge);
                    Term::Br(target)
                }
                Some(Term::CondBr(c, t, f)) => {
                    debug_assert_ne!(t == edge, f == edge);
                    if t == edge { Term::CondBr(c, target, f) } else { Term::CondBr(c, t, target) }
                }
                Some(Term::Ret) | None => unreachable!("predecessor must branch"),
            };
            self.blocks[from].term = Some(term);
            for &id in &self.blocks[target].phis {
                let Op::Phi(incoming) = &mut self.insts[id as usize].op else { unreachable!() };
                for (_, source) in incoming {
                    if *source == edge {
                        *source = from;
                    }
                }
            }
            let source = preds[target].iter_mut().find(|q| **q == edge).expect("edge into target");
            *source = from;
            preds[edge].clear();
            debug_assert!(!successors(self.blocks[from].term).contains(&edge));
            self.blocks[edge].term = Some(Term::Ret);
        }
    }

    /// Gives every loop one latch ([`Self::split_shared_latches`],
    /// [`Self::unify_latches`]) and changes nothing else: no value is
    /// rerouted or left undefined. dxil-spirv's structurizer (vkd3d-proton
    /// v3.1-83 and later) converts programs with several returns and loops
    /// of several exits as they are, but never finishes on a header with two
    /// back edges. Its legacy structurizer, in older vkd3d-proton builds, got
    /// loops leaving both to a return and to the code after them wrong, and
    /// the NVIDIA Linux driver crashed compiling what it made of them; the
    /// module is not reshaped for those builds.
    pub fn single_latches(&mut self) {
        let cfg = self.analyze();
        let split = self.split_shared_latches(&cfg.rpo, &cfg.idom);
        if split {
            let cfg = self.analyze();
            self.unify_latches(&cfg);
        } else {
            self.unify_latches(&cfg);
        }
    }

    /// A block that branches back to two loop headers (the inner loop's,
    /// and the outer's: "continue the outer loop" from inside the inner one)
    /// gets a latch block of its own for the outer loop, so each loop has
    /// one. dxil-spirv's structurizer never finished on a compute program
    /// with such a block. Returns whether any latch was split.
    fn split_shared_latches(&mut self, rpo: &[usize], idom: &[usize]) -> bool {
        let mut changed = false;
        let dominates = |a: usize, mut b: usize| loop {
            if a == b {
                return true;
            }
            if b == 0 || idom[b] == usize::MAX {
                return false;
            }
            b = idom[b];
        };
        for &u in rpo {
            let Some(Term::CondBr(c, t, f)) = self.blocks[u].term else { continue };
            if t == f || !dominates(t, u) || !dominates(f, u) {
                continue;
            }
            // The outer header dominates the inner one.
            let outer_is_t = dominates(t, f);
            let outer = if outer_is_t { t } else { f };
            let latch = self.new_block();
            self.terminate(latch, Term::Br(outer));
            for &p in &self.blocks[outer].phis {
                if let Op::Phi(inc) = &mut self.insts[p as usize].op {
                    for x in inc.iter_mut().filter(|x| x.1 == u) {
                        x.1 = latch;
                    }
                }
            }
            self.blocks[u].term = Some(if outer_is_t {
                Term::CondBr(c, latch, f)
            } else {
                Term::CondBr(c, t, latch)
            });
            changed = true;
        }
        changed
    }

    /// A loop header reached by two or more back edges ("continue" from
    /// two places) gets one latch block they all go through, as DXC's loops
    /// have (LLVM's loop-simplify). dxil-spirv's structurizer never finished
    /// on compute programs with such a header (the title's
    /// irradiance cache shading).
    fn unify_latches(&mut self, cfg: &CfgAnalysis) {
        let idom = &cfg.idom;
        let dominates = |a: usize, mut b: usize| loop {
            if a == b {
                return true;
            }
            if b == 0 || idom[b] == usize::MAX {
                return false;
            }
            b = idom[b];
        };
        let mut back: Vec<usize> = Vec::new();
        for &h in &cfg.rpo {
            back.clear();
            back.extend(cfg.preds(h).iter().copied().filter(|&u| dominates(h, u)));
            back.sort_unstable();
            back.dedup();
            if back.len() < 2 {
                continue;
            }
            let latch = self.new_block();
            self.terminate(latch, Term::Br(h));
            let phi_count = self.blocks[h].phis.len();
            for pi in 0..phi_count {
                let p = self.blocks[h].phis[pi];
                let ty = self.insts[p as usize].ty;
                let incoming = match &mut self.insts[p as usize].op {
                    Op::Phi(inc) => std::mem::take(inc),
                    _ => continue,
                };
                let (round, mut kept): (Vec<_>, Vec<_>) =
                    incoming.into_iter().partition(|x| back.binary_search(&x.1).is_ok());
                let Some(&(first, _)) = round.first() else {
                    self.set_phi(V::Inst(p), kept);
                    continue;
                };
                let v = if round.iter().all(|x| x.0 == first) {
                    first
                } else {
                    let q = self.phi(latch, ty);
                    self.set_phi(q, round);
                    q
                };
                kept.push((v, latch));
                self.set_phi(V::Inst(p), kept);
            }
            let to = |b: usize| if b == h { latch } else { b };
            for &u in &back {
                self.blocks[u].term = match self.blocks[u].term {
                    Some(Term::Br(t)) => Some(Term::Br(to(t))),
                    Some(Term::CondBr(c, t, f)) => Some(Term::CondBr(c, to(t), to(f))),
                    other => other,
                };
            }
        }
    }

    /// Reverse postorder from the entry, flat CSR predecessors, immediate
    /// dominators (Cooper, Harvey and Kennedy; `usize::MAX` for unreachable blocks).
    fn analyze(&self) -> CfgAnalysis {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        let mut seen = vec![false; n];
        let mut post = Vec::with_capacity(n);
        let mut stack = Vec::with_capacity(n.min(64).max(1));
        stack.push((0usize, 0usize));
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let rpo = post;
        let mut order = vec![usize::MAX; n];
        for (i, &b) in rpo.iter().enumerate() {
            order[b] = i;
        }
        let mut pred_offsets = vec![0usize; n + 1];
        for &b in &rpo {
            for &s in succs(b).iter() {
                pred_offsets[s + 1] += 1;
            }
        }
        for i in 0..n {
            pred_offsets[i + 1] += pred_offsets[i];
        }
        let mut cursor = pred_offsets[..n].to_vec();
        let mut pred_data = vec![0usize; pred_offsets[n]];
        for &b in &rpo {
            for &s in succs(b).iter() {
                let dst = cursor[s];
                pred_data[dst] = b;
                cursor[s] = dst + 1;
            }
        }
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in rpo.iter().skip(1) {
                let mut new = usize::MAX;
                for &p in &pred_data[pred_offsets[b]..pred_offsets[b + 1]] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    new = if new == usize::MAX {
                        p
                    } else {
                        let (mut x, mut y) = (p, new);
                        while x != y {
                            while order[x] > order[y] {
                                x = idom[x];
                            }
                            while order[y] > order[x] {
                                y = idom[y];
                            }
                        }
                        x
                    };
                }
                if new != idom[b] {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        CfgAnalysis {
            rpo,
            pred_offsets,
            pred_data,
            idom,
        }
    }

    /// Coalesces consecutive independent same-block Wave64 half-wave exchanges
    /// into a single `dx.op.barrier(80, 9)` by placing each merged exchange into
    /// a disjoint 2-dword pair slice (`+2`, `+4`, `+6`) of the anchor's ping-pong
    /// bank and hoisting its independent pure/wave pre-barrier slice above the
    /// anchor's barrier.
    pub(crate) fn coalesce_exchanges(
        &mut self,
        max_pairs: u8,
        sites: &[ExchangeSite],
        bank_adds: &mut HashSet<u32>,
        trailing_syncs: &mut HashSet<u32>,
    ) {
        if max_pairs < 2 || sites.len() < 2 {
            return;
        }
        let mut is_trailing = vec![false; self.insts.len()];
        for &id in trailing_syncs.iter() {
            if (id as usize) < is_trailing.len() {
                is_trailing[id as usize] = true;
            }
        }
        let mut by_block: FxHashMap<usize, Vec<ExchangeSite>> = FxHashMap::default();
        for &site in sites {
            by_block.entry(site.block).or_default().push(site);
        }
        let mut block_ids: Vec<usize> = by_block.keys().copied().collect();
        block_ids.sort_unstable();
        let mut pos_in_post: FxHashMap<u32, usize> = FxHashMap::default();
        let mut need: Vec<bool> = Vec::new();
        let mut scratch_body: Vec<u32> = Vec::new();
        for b in block_ids {
            let block_sites = &by_block[&b];
            if block_sites.len() < 2 {
                continue;
            }
            let mut anchor = block_sites[0];
            let mut used_pairs = anchor.pairs;
            let mut anchor_sync_pos = self.blocks[b]
                .body
                .iter()
                .position(|&id| id == anchor.raw_sync);
            for &cand in &block_sites[1..] {
                if used_pairs.saturating_add(cand.pairs) > max_pairs {
                    anchor = cand;
                    used_pairs = cand.pairs;
                    anchor_sync_pos = self.blocks[b]
                        .body
                        .iter()
                        .position(|&id| id == anchor.raw_sync);
                    continue;
                }
                let body = &self.blocks[b].body;
                let Some(sync_pos) = anchor_sync_pos else {
                    anchor = cand;
                    used_pairs = cand.pairs;
                    anchor_sync_pos = body.iter().position(|&id| id == anchor.raw_sync);
                    continue;
                };
                let Some(cand_rel) = body[sync_pos + 1..]
                    .iter()
                    .position(|&id| id == cand.raw_sync)
                else {
                    anchor = cand;
                    used_pairs = cand.pairs;
                    anchor_sync_pos = body.iter().position(|&id| id == anchor.raw_sync);
                    continue;
                };
                let cand_sync_pos = sync_pos + 1 + cand_rel;
                let post = &body[sync_pos + 1..cand_sync_pos];
                let cand_stores = &cand.stores[..usize::from(cand.store_count)];
                let mut blocked = false;
                for &id in post {
                    if is_trailing.get(id as usize).copied().unwrap_or(false)
                        || cand_stores.contains(&id)
                    {
                        continue;
                    }
                    match &self.insts[id as usize].op {
                        Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => {
                            blocked = true;
                            break;
                        }
                        Op::Call(f, _) => {
                            if let Some(code) = self.dx_code(id) {
                                let ok = matches!(
                                    code,
                                    1..=46
                                        | 59
                                        | 68
                                        | 82..=102
                                        | 111..=122
                                        | 131
                                        | 132
                                        | 139
                                        | 216..=218
                                );
                                if !ok {
                                    blocked = true;
                                    break;
                                }
                            } else if !matches!(self.funcs[*f as usize].attr, Some(Attr::ReadNone | Attr::ReadOnly)) {
                                blocked = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if blocked {
                    anchor = cand;
                    used_pairs = cand.pairs;
                    anchor_sync_pos = Some(cand_sync_pos);
                    continue;
                }
                pos_in_post.clear();
                pos_in_post.reserve(post.len());
                for (i, &id) in post.iter().enumerate() {
                    pos_in_post.insert(id, i);
                }
                need.clear();
                need.resize(post.len(), false);
                let mut ok = true;
                for &st in cand_stores {
                    if let Some(&idx) = pos_in_post.get(&st) {
                        need[idx] = true;
                    } else {
                        ok = false;
                    }
                }
                if let Some(&idx) = pos_in_post.get(&cand.bank_add) {
                    need[idx] = true;
                } else {
                    ok = false;
                }
                if ok {
                    for i in (0..post.len()).rev() {
                        if !need[i] {
                            continue;
                        }
                        let id = post[i];
                        let is_cand_store = cand_stores.contains(&id);
                        let is_cand_bank = id == cand.bank_add;
                        let hoistable = is_cand_store
                            || is_cand_bank
                            || match &self.insts[id as usize].op {
                                Op::Bin(..)
                                | Op::Cast(..)
                                | Op::Cmp(..)
                                | Op::Select(..)
                                | Op::Extract(..)
                                | Op::Gep(..) => true,
                                Op::Load(..) | Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) | Op::Phi(..) => {
                                    false
                                }
                                Op::Call(f, _) => {
                                    // ReadOnly loads may observe writes ordered by the anchor barrier.
                                    matches!(self.funcs[*f as usize].attr, Some(Attr::ReadNone))
                                        || self.dx_code(id).is_some_and(|code| {
                                            matches!(code, 1..=46 | 59 | 82..=102 | 111..=122 | 131 | 132 | 216..=218)
                                        })
                                }
                            };
                        if !hoistable {
                            ok = false;
                            break;
                        }
                        if is_cand_bank {
                            continue;
                        }
                        let mark_v = |v: V, need: &mut [bool]| {
                            if let V::Inst(op_id) = v
                                && let Some(&p) = pos_in_post.get(&op_id)
                            {
                                need[p] = true;
                            }
                        };
                        match &self.insts[id as usize].op {
                            Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) => {
                                mark_v(*a, &mut need);
                                mark_v(*b, &mut need);
                            }
                            Op::Cast(_, a) | Op::Extract(a, _) => mark_v(*a, &mut need),
                            Op::Select(a, b, c) => {
                                mark_v(*a, &mut need);
                                mark_v(*b, &mut need);
                                mark_v(*c, &mut need);
                            }
                            Op::Gep(_, ptr, idxs) => {
                                mark_v(*ptr, &mut need);
                                for &idx in idxs {
                                    mark_v(idx, &mut need);
                                }
                            }
                            Op::Call(_, args) => {
                                for &arg in args {
                                    mark_v(arg, &mut need);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if !ok {
                    anchor = cand;
                    used_pairs = cand.pairs;
                    anchor_sync_pos = Some(cand_sync_pos);
                    continue;
                }
                let offset_const = self.i32(u32::from(used_pairs) * 2);
                self.insts[cand.bank_add as usize].op =
                    Op::Bin(Bin::Add, V::Inst(anchor.bank_add), offset_const);
                bank_adds.remove(&cand.bank_add);
                trailing_syncs.insert(cand.trailing_sync);
                if let Some(slot) = is_trailing.get_mut(cand.trailing_sync as usize) {
                    *slot = true;
                }

                let old_body = &self.blocks[b].body;
                scratch_body.clear();
                scratch_body.reserve(old_body.len());
                scratch_body.extend_from_slice(&old_body[..sync_pos]);
                let mut hoisted_count = 0usize;
                for (i, &id) in old_body[sync_pos + 1..cand_sync_pos].iter().enumerate() {
                    if need[i] {
                        scratch_body.push(id);
                        hoisted_count += 1;
                    }
                }
                scratch_body.push(old_body[sync_pos]);
                for (i, &id) in old_body[sync_pos + 1..cand_sync_pos].iter().enumerate() {
                    if !need[i] {
                        scratch_body.push(id);
                    }
                }
                scratch_body.extend_from_slice(&old_body[cand_sync_pos + 1..]);
                std::mem::swap(&mut self.blocks[b].body, &mut scratch_body);
                anchor_sync_pos = Some(sync_pos + hoisted_count);
                debug_assert_eq!(self.blocks[b].body[sync_pos + hoisted_count], anchor.raw_sync);
                used_pairs += cand.pairs;
            }
        }
    }

    /// Rewrites Wave64-on-Wave32 LDS exchange sites to alternate between two
    /// disjoint banks (`0` and `stride`) and drops every trailing WAR barrier.
    pub(crate) fn ping_pong_exchanges(
        &mut self,
        stride: u32,
        bank_adds: &HashSet<u32>,
        trailing_syncs: &HashSet<u32>,
    ) {
        if stride == 0 || bank_adds.is_empty() {
            return;
        }
        let cfg = self.analyze();
        if cfg.rpo.is_empty() || !cfg.preds(0).is_empty() {
            return;
        }
        let n = self.blocks.len();
        let i32t = self.int(32);
        let zero = self.i32(0);
        let k_stride = self.i32(stride);

        let mut tags = vec![0u8; self.insts.len()];
        for &id in bank_adds {
            if let Some(slot) = tags.get_mut(id as usize) {
                *slot = 2;
            }
        }
        // `trailing_syncs` takes precedence over `bank_adds` (matching original if/else-if order).
        for &id in trailing_syncs {
            if let Some(slot) = tags.get_mut(id as usize) {
                *slot = 1;
            }
        }

        let mut in_val: Vec<Option<V>> = vec![None; n];
        let mut out_val: Vec<Option<V>> = vec![None; n];
        let mut phi_blocks: Vec<usize> = Vec::new();
        for &b in &cfg.rpo {
            let pb = cfg.preds(b);
            if b == 0 {
                in_val[b] = Some(zero);
            } else if pb.len() > 1 || (pb.len() == 1 && pb[0] == b) {
                let p = self.phi(b, i32t);
                in_val[b] = Some(p);
                phi_blocks.push(b);
            }
        }

        let mut scratch: Vec<u32> = Vec::new();
        for &b in &cfg.rpo {
            let mut cur_p = match in_val[b] {
                Some(v) => v,
                None => out_val[cfg.preds(b)[0]].expect("single predecessor precedes block in RPO"),
            };
            let first_hit = self.blocks[b]
                .body
                .iter()
                .position(|&id| tags.get(id as usize).copied().unwrap_or(0) != 0);
            if let Some(hit) = first_hit {
                let old_len = self.blocks[b].body.len();
                scratch.clear();
                scratch.reserve(old_len);
                scratch.extend_from_slice(&self.blocks[b].body[..hit]);
                for i in hit..old_len {
                    let id = self.blocks[b].body[i];
                    match tags.get(id as usize).copied().unwrap_or(0) {
                        1 => continue,
                        2 => {
                            if let Op::Bin(Bin::Add, pair, _) = self.insts[id as usize].op {
                                self.insts[id as usize].op = Op::Bin(Bin::Add, pair, cur_p);
                            }
                            scratch.push(id);
                            let next_id = self.insts.len() as u32;
                            self.insts.push(Inst {
                                ty: i32t,
                                op: Op::Bin(Bin::Xor, cur_p, k_stride),
                            });
                            scratch.push(next_id);
                            cur_p = V::Inst(next_id);
                        }
                        _ => scratch.push(id),
                    }
                }
                std::mem::swap(&mut self.blocks[b].body, &mut scratch);
            }
            out_val[b] = Some(cur_p);
        }

        for b in phi_blocks {
            let phi = in_val[b].expect("phi");
            let incoming: Vec<(V, usize)> = cfg
                .preds(b)
                .iter()
                .map(|&p| (out_val[p].expect("reachable predecessor"), p))
                .collect();
            self.set_phi(phi, incoming);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn write(&self) -> Vec<u8> {
        let has_16 = self
            .types
            .iter()
            .any(|t| matches!(t, TypeDef::Half | TypeDef::Int(16)));
        self.write_with(has_16)
    }

    pub fn write_with(&self, native_16bit_layout: bool) -> Vec<u8> {
        let est_words = self
            .insts
            .len()
            .saturating_mul(4)
            .saturating_add(self.consts.len().saturating_mul(2))
            .saturating_add(self.mds.len().saturating_mul(4))
            .saturating_add(256);
        let mut w = Writer::with_capacity(est_words);
        // Reusable scratch buffer for variable-length records across all blocks.
        let mut r: Vec<u64> = Vec::with_capacity(16);
        w.bytes(b"BC\xC0\xDE");
        w.enter(MODULE_BLOCK, 3);
        w.record(1, &[1]); // VERSION: relative value ids

        // Attribute groups 1-4 and one list per group.
        w.enter(PARAMATTR_GROUP_BLOCK, 3);
        for (id, kinds) in [
            (1, &[18u64, 20][..]),
            (2, &[18]),
            (3, &[18, 21]),
            (4, &[12, 18]),
        ] {
            r.clear();
            r.extend([id, 0xFFFF_FFFF]);
            for &k in kinds {
                r.extend([0, k]);
            }
            w.record(3, &r);
        }
        w.exit();
        w.enter(PARAMATTR_BLOCK, 3);
        for id in 1..=4 {
            w.record(2, &[id]);
        }
        w.exit();

        w.enter(TYPE_BLOCK, 4);
        w.record(1, &[self.types.len() as u64]);
        for t in &self.types {
            match t {
                TypeDef::Void => w.record(2, &[]),
                TypeDef::Float => w.record(3, &[]),
                TypeDef::Double => w.record(4, &[]),
                TypeDef::Half => w.record(10, &[]),
                TypeDef::Int(b) => w.record(7, &[u64::from(*b)]),
                TypeDef::Ptr(p, space) => w.record(8, &[u64::from(p.0), u64::from(*space)]),
                TypeDef::Array(n, e) => w.record(11, &[u64::from(*n), u64::from(e.0)]),
                TypeDef::Vector(n, e) => w.record(12, &[u64::from(*n), u64::from(e.0)]),
                TypeDef::Struct(name, fields) => {
                    r.clear();
                    r.push(0);
                    r.extend(fields.iter().map(|f| u64::from(f.0)));
                    match name {
                        Some(n) => {
                            w.record_bytes(19, &[], n.as_bytes());
                            w.record(20, &r);
                        }
                        None => w.record(18, &r),
                    }
                }
                TypeDef::Func(ret, params) => {
                    r.clear();
                    r.extend([0, u64::from(ret.0)]);
                    r.extend(params.iter().map(|p| u64::from(p.0)));
                    w.record(21, &r);
                }
            }
        }
        w.exit();

        w.record_bytes(2, &[], b"dxil-ms-dx");
        let datalayout: &[u8] = if native_16bit_layout {
            b"e-m:e-p:32:32-i1:32-i8:8-i16:16-i32:32-i64:64-f16:16-f32:32-f64:64-n8:16:32:64"
        } else {
            b"e-m:e-p:32:32-i1:32-i8:32-i16:32-i32:32-i64:64-f16:32-f32:32-f64:64-n8:16:32:64"
        };
        w.record_bytes(3, &[], datalayout);
        let first_const = (self.globals.len() + self.funcs.len()) as u64;
        for g in &self.globals {
            // [type, address space << 2 | explicit type | constant, init id
            // + 1, linkage (external 0, internal 3), log2 alignment + 1,
            // section]
            let (constant, init, linkage) = match g.init {
                Some(i) => (u64::from(!g.private), first_const + u64::from(i) + 1, 3),
                None => (0, 0, 0),
            };
            w.record(
                7,
                &[
                    u64::from(g.ty.0),
                    u64::from(g.space) << 2 | 2 | constant,
                    init,
                    linkage,
                    3,
                    0,
                ],
            );
        }
        for f in &self.funcs {
            // [type, cc, isproto, linkage, paramattr, align, section,
            // visibility, gc, unnamed_addr, prologue, dllstorage, comdat, prefix]
            let attr = f.attr.map_or(0, |a| a as u64);
            w.record(
                8,
                &[
                    u64::from(f.ty.0),
                    0,
                    u64::from(!f.body),
                    0,
                    attr,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            );
        }

        // Value ids: globals, functions, constants, instructions.
        let globals = self.globals.len() as u32;
        let funcs = globals + self.funcs.len() as u32;
        let const_id = |i: u32| u64::from(funcs + i);
        w.enter(CONSTANTS_BLOCK, 4);
        let mut current = None;
        for (ty, c) in &self.consts {
            if current != Some(*ty) {
                w.record(1, &[u64::from(ty.0)]);
                current = Some(*ty);
            }
            match c {
                Const::Undef => w.record(3, &[]),
                Const::Int(v) => w.record(4, &[signed(*v)]),
                Const::Half(bits) => w.record(6, &[u64::from(*bits)]),
                Const::Float(bits) => w.record(6, &[u64::from(*bits)]),
                Const::Aggregate(ids) => {
                    r.clear();
                    r.extend(ids.iter().map(|&i| const_id(i)));
                    w.record(7, &r);
                }
            }
        }
        w.exit();

        // Phis nothing reads are left out (one register per phi makes many).
        let live = self.live();

        // Blocks are laid out in reverse postorder, so every block follows
        // its forward predecessors (drivers take a branch to an earlier
        // block for a loop's back edge).
        let n_blocks = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        let mut seen = vec![false; n_blocks];
        let mut post = Vec::with_capacity(n_blocks);
        let mut stack = Vec::with_capacity(n_blocks.min(64).max(1));
        stack.push((0usize, 0usize));
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let mut pos = vec![u64::MAX; n_blocks];
        for (n, &b) in post.iter().enumerate() {
            pos[b] = n as u64;
        }
        // An empty latch (only a branch back to its loop header) is folded
        // into its one predecessor, so the exiting block is the latch as in
        // DXC's loops; the AMD driver hangs on divergent loops otherwise.
        const NONE: usize = usize::MAX;
        const MULTI: usize = usize::MAX - 1;
        let mut single_pred = vec![NONE; n_blocks];
        for &b in &post {
            for &s in succs(b).iter() {
                single_pred[s] = if single_pred[s] == NONE { b } else { MULTI };
            }
        }
        let mut fold = vec![None; n_blocks];
        for &b in &post {
            let blk = &self.blocks[b];
            let p = single_pred[b];
            if let Some(Term::Br(h)) = blk.term
                && blk.phis.is_empty()
                && blk.body.is_empty()
                && p < n_blocks
                && pos[h] < pos[b]
                && !succs(p).contains(&h)
                // Not into the latch of another loop: one block would close
                // two loops (see `split_shared_latches`).
                && !succs(p).iter().any(|&s| s != b && pos[s] <= pos[p])
            {
                fold[b] = Some((p, h));
            }
        }
        let layout: Vec<usize> = post.into_iter().filter(|&b| fold[b].is_none()).collect();
        pos.fill(u64::MAX);
        for (n, &b) in layout.iter().enumerate() {
            pos[b] = n as u64;
        }
        // Branch targets and phi blocks through folded latches.
        let target = |t: usize| fold[t].map_or(pos[t], |(_, h)| pos[h]);
        let from = |b: usize| fold[b].map_or(pos[b], |(p, _)| pos[p]);

        // Instruction value ids, in layout order.
        let base = funcs + self.consts.len() as u32;
        let mut ids = vec![u32::MAX; self.insts.len()];
        let mut next = base;
        for b in layout.iter().map(|&b| &self.blocks[b]) {
            for &i in b.phis.iter().filter(|&&i| live[i as usize]).chain(&b.body) {
                if !self.is_void(self.insts[i as usize].ty) {
                    ids[i as usize] = next;
                    next += 1;
                }
            }
        }
        let abs = |v: V| -> u32 {
            match v {
                V::Global(i) => i,
                V::Func(i) => globals + i,
                V::Const(i) => funcs + i,
                V::Inst(i) => {
                    let id = ids[i as usize];
                    assert_ne!(id, u32::MAX, "use of a void value");
                    id
                }
            }
        };

        w.enter(METADATA_BLOCK, 3);
        for m in &self.mds {
            match m {
                MdDef::Str(s) => w.record_bytes(1, &[], s.as_bytes()),
                MdDef::Value(ty, v) => w.record(2, &[u64::from(ty.0), u64::from(abs(*v))]),
                MdDef::Node(ops) => {
                    r.clear();
                    r.extend(ops.iter().map(|o| o.map_or(0, |m| u64::from(m.0) + 1)));
                    w.record(3, &r);
                }
            }
        }
        for (name, nodes) in &self.named {
            w.record_bytes(4, &[], name.as_bytes());
            r.clear();
            r.extend(nodes.iter().map(|m| u64::from(m.0)));
            w.record(10, &r);
        }
        w.exit();
        // The metadata kinds an LLVM 3.7 module declares, as DXC writes them.
        w.enter(METADATA_BLOCK, 3);
        for (id, kind) in [
            "dbg",
            "tbaa",
            "prof",
            "fpmath",
            "range",
            "tbaa.struct",
            "invariant.load",
            "alias.scope",
            "noalias",
            "nontemporal",
            "llvm.mem.parallel_loop_access",
            "nonnull",
            "dereferenceable",
            "dereferenceable_or_null",
        ]
        .into_iter()
        .enumerate()
        {
            w.record_bytes(6, &[id as u64], kind.as_bytes());
        }
        w.exit();

        w.enter(VALUE_SYMTAB_BLOCK, 4);
        let names = self.globals.iter().map(|g| &g.name);
        for (i, name) in names.chain(self.funcs.iter().map(|f| &f.name)).enumerate() {
            w.record_bytes(1, &[i as u64], name.as_bytes());
        }
        w.exit();

        let strict_fp = if self.fast_fp {
            self.strict_fp_insts()
        } else {
            Vec::new()
        };

        w.enter(FUNCTION_BLOCK, 4);
        w.record(1, &[layout.len() as u64]);
        let mut inst_id = base;
        for b in layout.iter().map(|&b| &self.blocks[b]) {
            for &i in b.phis.iter().filter(|&&i| live[i as usize]).chain(&b.body) {
                let inst = &self.insts[i as usize];
                let rel = |v: V| {
                    let a = abs(v);
                    assert!(a < inst_id, "forward reference outside a phi");
                    u64::from(inst_id - a)
                };
                match &inst.op {
                    Op::Bin(op, a, b) => {
                        // Emit LLVM 3.7 `fast` (`0x1f`) on non-position/non-depth f32
                        // arithmetic so NVIDIA's DXIL->SASS backend can emit 1-inst
                        // `MUFU.RCP` for `1.0 / x` and fuse `FFMA`, while keeping the
                        // entire `SV_Position` / `SV_Depth*` / clip / cull backward cone,
                        // `isSpecialFloat` / `ord` / `uno` inputs, and `fsub -0.0, x`
                        // sign-bit negations strictly IEEE-exact.
                        if self.fast_fp
                            && !strict_fp[i as usize]
                            && self.ty_f32 == Some(inst.ty)
                            && matches!(op, Bin::Add | Bin::Sub | Bin::Mul | Bin::SDiv)
                            && !(*op == Bin::Sub && self.f32_value(*a) == Some(0.0))
                        {
                            w.record(2, &[rel(*a), rel(*b), op.code(), 0x1f]);
                        } else {
                            w.record(2, &[rel(*a), rel(*b), op.code()]);
                        }
                    }
                    Op::Cast(op, v) => w.record(3, &[rel(*v), u64::from(inst.ty.0), *op as u64]),
                    Op::Cmp(p, a, b) => w.record(28, &[rel(*a), rel(*b), u64::from(*p)]),
                    Op::Select(c, t, f) => w.record(29, &[rel(*t), rel(*f), rel(*c)]),
                    Op::Extract(a, idx) => w.record(26, &[rel(*a), u64::from(*idx)]),
                    Op::Call(f, args) => {
                        r.clear();
                        r.extend([0, 1 << 15, u64::from(self.funcs[*f as usize].ty.0)]);
                        r.push(rel(V::Func(*f)));
                        r.extend(args.iter().map(|&a| rel(a)));
                        w.record(34, &r);
                    }
                    Op::Phi(incoming) => {
                        r.clear();
                        r.push(u64::from(inst.ty.0));
                        for &(v, b) in incoming {
                            r.push(signed(i64::from(inst_id) - i64::from(abs(v))));
                            r.push(from(b));
                        }
                        w.record(16, &r);
                    }
                    Op::Gep(ty, p, idx) => {
                        r.clear();
                        r.extend([0, u64::from(ty.0), rel(*p)]);
                        r.extend(idx.iter().map(|&i| rel(i)));
                        w.record(43, &r);
                    }
                    // Alignment 4 (log2 + 1), not volatile.
                    Op::Load(p) => w.record(20, &[rel(*p), u64::from(inst.ty.0), 3, 0]),
                    Op::Store(p, v) => w.record(44, &[rel(*p), rel(*v), 3, 0]),
                    // Sequentially consistent, across threads.
                    Op::AtomicRmw(op, p, v) => {
                        w.record(38, &[rel(*p), rel(*v), *op as u64, 0, 6, 1])
                    }
                    Op::CmpXchg(p, c, n) => {
                        w.record(46, &[rel(*p), rel(*c), rel(*n), 0, 6, 1, 6, 0]);
                    }
                }
                if !self.is_void(inst.ty) {
                    inst_id += 1;
                }
            }
            match b.term.expect("unterminated block") {
                Term::Ret => w.record(10, &[]),
                Term::Br(t) => w.record(11, &[target(t)]),
                Term::CondBr(c, t, f) => {
                    let a = abs(c);
                    assert!(a < inst_id);
                    w.record(11, &[target(t), target(f), u64::from(inst_id - a)]);
                }
            }
        }
        w.exit();
        w.exit();
        w.finish()
    }
}

const MODULE_BLOCK: u64 = 8;
const PARAMATTR_BLOCK: u64 = 9;
const PARAMATTR_GROUP_BLOCK: u64 = 10;
const CONSTANTS_BLOCK: u64 = 11;
const FUNCTION_BLOCK: u64 = 12;
const VALUE_SYMTAB_BLOCK: u64 = 14;
const METADATA_BLOCK: u64 = 15;
const TYPE_BLOCK: u64 = 17;

/// Calls `f` with every value `op` reads, in operand order.
fn for_each_operand(op: &Op, mut f: impl FnMut(V)) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            f(*a);
            f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            f(*a);
            f(*b);
            f(*c);
        }
        Op::Call(_, args) => args.iter().copied().for_each(f),
        Op::Phi(inc) => inc.iter().for_each(|x| f(x.0)),
        Op::Gep(_, p, idx) => {
            f(*p);
            idx.iter().copied().for_each(f);
        }
    }
}

fn map_operands(op: &mut Op, mut f: impl FnMut(&mut V)) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            f(a);
            f(b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => f(v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            f(a);
            f(b);
            f(c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(f),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| f(&mut x.0)),
        Op::Gep(_, p, idx) => {
            f(p);
            idx.iter_mut().for_each(f);
        }
    }
}

/// A block's successors (at most two), without allocating.
struct Succs {
    to: [usize; 2],
    len: usize,
}

impl std::ops::Deref for Succs {
    type Target = [usize];
    fn deref(&self) -> &[usize] {
        &self.to[..self.len]
    }
}

fn successors(term: Option<Term>) -> Succs {
    match term {
        Some(Term::Br(t)) => Succs { to: [t, 0], len: 1 },
        Some(Term::CondBr(_, t, f)) => Succs { to: [t, f], len: 2 },
        _ => Succs { to: [0, 0], len: 0 },
    }
}

/// LLVM's signed VBR operand: magnitude shifted left, sign in bit 0.
fn signed(v: i64) -> u64 {
    if v >= 0 {
        (v as u64) << 1
    } else {
        (v.unsigned_abs() << 1) | 1
    }
}

/// The bitstream: little-endian 32-bit words filled from bit 0, written
/// directly into the output byte buffer so `finish()` avoids a second copy.
#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    cur: u64,
    bits: u32,
    /// Per open block: abbreviation width, byte offset right after its length word.
    stack: Vec<(u32, usize)>,
}

impl Writer {
    fn with_capacity(words: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(words.saturating_mul(4)),
            cur: 0,
            bits: 0,
            stack: Vec::with_capacity(4),
        }
    }

    #[inline]
    fn width(&self) -> u32 {
        self.stack.last().map_or(2, |b| b.0)
    }

    #[inline]
    fn flush_word(&mut self) {
        self.bytes.extend_from_slice(&(self.cur as u32).to_le_bytes());
        self.cur >>= 32;
        self.bits -= 32;
    }

    #[inline]
    fn emit(&mut self, v: u64, width: u32) {
        debug_assert!(width <= 32 && (width == 64 || v >> width == 0));
        self.cur |= v << self.bits;
        self.bits += width;
        if self.bits >= 32 {
            self.flush_word();
        }
    }

    #[inline]
    fn vbr(&mut self, mut v: u64, width: u32) {
        let hi = 1u64 << (width - 1);
        if v < hi {
            self.emit(v, width);
            return;
        }
        while v >= hi {
            self.emit((v & (hi - 1)) | hi, width);
            v >>= width - 1;
        }
        self.emit(v, width);
    }

    fn align(&mut self) {
        if self.bits > 0 {
            self.bytes.extend_from_slice(&(self.cur as u32).to_le_bytes());
            self.cur = 0;
            self.bits = 0;
        }
    }

    fn bytes(&mut self, b: &[u8]) {
        for &x in b {
            self.emit(u64::from(x), 8);
        }
    }

    fn enter(&mut self, id: u64, width: u32) {
        self.emit(1, self.width()); // ENTER_SUBBLOCK
        self.vbr(id, 8);
        self.vbr(u64::from(width), 4);
        self.align();
        self.bytes.extend_from_slice(&0u32.to_le_bytes());
        self.stack.push((width, self.bytes.len()));
    }

    fn exit(&mut self) {
        self.emit(0, self.width()); // END_BLOCK
        self.align();
        let (_, start) = self.stack.pop().expect("open block");
        debug_assert_eq!((self.bytes.len() - start) % 4, 0);
        let len_words = ((self.bytes.len() - start) / 4) as u32;
        self.bytes[start - 4..start].copy_from_slice(&len_words.to_le_bytes());
    }

    /// An unabbreviated record.
    fn record(&mut self, code: u64, ops: &[u64]) {
        self.emit(3, self.width());
        self.vbr(code, 6);
        self.vbr(ops.len() as u64, 6);
        for &o in ops {
            self.vbr(o, 6);
        }
    }

    /// An unabbreviated record with `prefix` operands followed by raw bytes
    /// encoded as VBR6 operands (bit-exact with `chars()` without allocating).
    fn record_bytes(&mut self, code: u64, prefix: &[u64], bytes: &[u8]) {
        self.emit(3, self.width());
        self.vbr(code, 6);
        self.vbr((prefix.len() + bytes.len()) as u64, 6);
        for &o in prefix {
            self.vbr(o, 6);
        }
        for &b in bytes {
            if b < 32 {
                self.cur |= u64::from(b) << self.bits;
                self.bits += 6;
            } else if b < 128 {
                let packed = u64::from((b & 31) | 32) | (u64::from(b >> 5) << 6);
                self.cur |= packed << self.bits;
                self.bits += 12;
            } else {
                self.vbr(u64::from(b), 6);
                continue;
            }
            if self.bits >= 32 {
                self.flush_word();
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.align();
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_strict(strict: &[bool], value: V) -> bool {
        let V::Inst(i) = value else { unreachable!() };
        strict[i as usize]
    }

    #[test]
    fn strict_fp_traces_denominator_through_division() {
        let mut m = Module::default();
        let b = m.new_block();
        let float = m.float();
        let ptr = m.global("in", float, 3);
        let [a, x, y] = std::array::from_fn(|_| m.load(b, ptr));
        let one = m.f32(1.0f32.to_bits());
        let product = m.bin(b, Bin::Mul, a, x);
        let denominator = m.bin(b, Bin::Add, product, y);
        let reciprocal = m.bin(b, Bin::SDiv, one, denominator);
        m.cmp(b, pred::UNO, reciprocal, one);

        let strict = m.strict_fp_insts();
        assert!(is_strict(&strict, reciprocal));
        assert!(is_strict(&strict, denominator));
        assert!(is_strict(&strict, product));
    }

    #[test]
    fn strict_fp_traces_both_inputs_of_guarded_output_consumers() {
        for op in [Bin::Add, Bin::Sub, Bin::Mul] {
            let mut s = crate::emit::shader::Shader::new(false);
            let b = s.entry;
            let ptr = s.m.global("in", s.t.f32, 3);
            let [x, y] = std::array::from_fn(|_| s.m.load(b, ptr));
            let one = s.m.f32(1.0f32.to_bits());
            let denominator = s.m.bin(b, Bin::Add, x, one);
            let reciprocal = s.m.bin(b, Bin::SDiv, one, denominator);
            let scale = s.m.bin(b, Bin::Mul, x, y);
            let output = s.m.bin(b, op, reciprocal, scale);
            let zero = s.m.i32(0);
            let col = s.m.i8(0);
            s.op(
                b,
                "storeOutput.f32",
                Attr::NoUnwind,
                s.t.void,
                5,
                &[zero, zero, col, output],
            );
            s.m.set_strict_outputs(vec![0]);

            let strict = s.m.strict_fp_insts();
            assert!(is_strict(&strict, output));
            assert!(is_strict(&strict, denominator));
            assert!(is_strict(&strict, scale));

            // Ordinary shading keeps the local guards without making their inputs strict.
            s.m.set_strict_outputs(vec![]);
            let local = s.m.strict_fp_insts();
            assert!(is_strict(&local, reciprocal));
            assert!(is_strict(&local, output));
            assert!(!is_strict(&local, denominator));
            assert!(!is_strict(&local, scale));
        }
    }

    #[test]
    fn writer_record_bytes_and_finish_match_reference() {
        let payloads: &[(&[u64], &[u8])] = &[
            (&[], b""),
            (&[], b"dxil-ms-dx"),
            (&[0], b"dbg"),
            (&[42, 999], b"dx.op.rawBufferLoad.i32"),
            (&[1], b"\x00\x1f\x20\x7f\x80\xff"),
            (
                &[],
                b"e-m:e-p:32:32-i1:32-i8:32-i16:32-i32:32-i64:64-f16:32-f32:32-f64:64-n8:16:32:64",
            ),
        ];
        for &(prefix, bytes) in payloads {
            let mut w_new = Writer::with_capacity(16);
            w_new.enter(MODULE_BLOCK, 3);
            w_new.record_bytes(6, prefix, bytes);
            w_new.exit();
            let got = w_new.finish();

            let mut w_ref = Writer::default();
            w_ref.enter(MODULE_BLOCK, 3);
            let mut ops = prefix.to_vec();
            ops.extend(bytes.iter().map(|&b| u64::from(b)));
            w_ref.record(6, &ops);
            w_ref.exit();
            let expected = w_ref.finish();
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn primitive_type_cache_preserves_insertion_order_and_single_latches() {
        let mut m = Module::default();
        let f = m.float();
        let i32t = m.int(32);
        let i1t = m.int(1);
        let i8t = m.int(8);
        let void = m.void();
        assert_eq!(
            m.types,
            vec![
                TypeDef::Float,
                TypeDef::Int(32),
                TypeDef::Int(1),
                TypeDef::Int(8),
                TypeDef::Void,
            ]
        );
        assert_eq!(m.float(), f);
        assert_eq!(m.int(32), i32t);
        assert_eq!(m.int(1), i1t);
        assert_eq!(m.int(8), i8t);
        assert_eq!(m.void(), void);

        // Nested loop with shared latch (triggers split_shared_latches + unify_latches).
        let fty = m.func_ty(void, vec![]);
        m.ptr(fty);
        let _main = m.function("main", fty, None, true);
        let entry = m.new_block();
        let outer = m.new_block();
        let inner = m.new_block();
        let latch = m.new_block();
        let exit = m.new_block();
        let zero = m.i32(0);
        let one = m.i32(1);
        let p_outer = m.phi(outer, i32t);
        let p_inner = m.phi(inner, i32t);
        let next = m.bin(latch, Bin::Add, p_inner, one);
        let c1 = m.cmp(latch, pred::IULT, next, one);
        let c2 = m.cmp(outer, pred::EQ, p_outer, zero);
        m.terminate(entry, Term::Br(outer));
        m.terminate(outer, Term::CondBr(c2, inner, exit));
        m.terminate(inner, Term::Br(latch));
        m.terminate(latch, Term::CondBr(c1, inner, outer));
        m.terminate(exit, Term::Ret);
        m.set_phi(p_outer, vec![(zero, entry), (next, latch)]);
        m.set_phi(p_inner, vec![(p_outer, outer), (next, latch)]);

        m.single_latches();
        let bytes = m.write();
        assert!(bytes.starts_with(b"BC\xC0\xDE"));
    }

    #[test]
    fn skip_empty_edges_bypasses_trampoline_and_rewrites_target_phis() {
        let mut m = Module::default();
        let void = m.void();
        let i32t = m.int(32);
        let fty = m.func_ty(void, vec![]);
        m.ptr(fty);
        let _main = m.function("main", fty, None, true);
        let entry = m.new_block();
        let edge_t = m.new_block();
        let edge_f = m.new_block();
        let join = m.new_block();
        let c = m.bool(true);
        let k1 = m.i32(1);
        let k2 = m.i32(2);
        let phi = m.phi(join, i32t);
        m.terminate(entry, Term::CondBr(c, edge_t, edge_f));
        m.terminate(edge_t, Term::Br(join));
        m.terminate(edge_f, Term::Br(join));
        m.terminate(join, Term::Ret);
        m.set_phi(phi, vec![(k1, edge_t), (k2, edge_f)]);

        m.skip_empty_edges();
        // First empty edge is bypassed to `join`; second stays intact because `entry`
        // already has an edge to `join` (triangle with distinct phi incoming values).
        assert!(matches!(m.term(entry), Some(Term::CondBr(_, t, f)) if (t == join && f == edge_f) || (t == edge_t && f == join)));
        let V::Inst(pid) = phi else { unreachable!() };
        let Op::Phi(inc) = &m.insts[pid as usize].op else { unreachable!() };
        assert!(inc.iter().any(|&(_, b)| b == entry));
        assert!(inc.iter().any(|&(_, b)| b == edge_f || b == edge_t));
    }

    #[test]
    fn sdiv_stays_strict_even_with_positive_divisor_bound() {
        let mut m = Module::default();
        let void = m.void();
        let f32t = m.float();
        let i32t = m.int(32);
        let fty = m.func_ty(void, vec![]);
        m.ptr(fty);
        let _main = m.function("main", fty, None, true);
        let entry = m.new_block();
        let fmax_ty = m.func_ty(f32t, vec![i32t, f32t, f32t]);
        let fmax_fn = m.function("dx.op.binary.f32", fmax_ty, None, false);
        let op_fmax = m.i32(35);
        let num = m.f32(1.0_f32.to_bits());
        let eps = m.f32(1e-20_f32.to_bits());
        let denom = m.call(entry, fmax_fn, vec![op_fmax, num, eps]);
        let div = m.bin(entry, Bin::SDiv, num, denom);
        m.terminate(entry, Term::Ret);

        let strict = m.strict_fp_insts();
        let V::Inst(div_idx) = div else { unreachable!() };
        assert!(
            strict[div_idx as usize],
            "f32 division must stay strict even when divisor has a positive lower bound"
        );
    }

    #[test]
    fn surviving_legacy_mul_guard_keeps_multiply_strict() {
        let mut m = Module::default();
        let void = m.void();
        let f32t = m.float();
        let fty = m.func_ty(void, vec![]);
        m.ptr(fty);
        let _main = m.function("main", fty, None, true);
        let entry = m.new_block();
        let ptr = m.global("in", f32t, 3);
        let a = m.load(entry, ptr);
        let b = m.load(entry, ptr);
        let zero = m.f32(0);
        let prod = m.bin(entry, Bin::Mul, a, b);
        let az = m.cmp(entry, pred::OEQ, a, zero);
        let bz = m.cmp(entry, pred::OEQ, b, zero);
        let either = m.bin(entry, Bin::Or, az, bz);
        let guarded = m.select(entry, either, zero, prod);
        m.mark_legacy_mul_guard(guarded);
        let plain = m.bin(entry, Bin::Mul, a, b);
        m.terminate(entry, Term::Ret);

        let strict = m.strict_fp_insts();
        let V::Inst(prod_idx) = prod else { unreachable!() };
        let V::Inst(plain_idx) = plain else { unreachable!() };
        assert!(
            strict[prod_idx as usize],
            "multiply inside surviving legacy-mul guard must never receive fast-math flags"
        );
        assert!(!strict[plain_idx as usize]);
    }
}

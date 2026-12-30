//! Register-pressure rematerialization at far uses for high-pressure Blackwell
//! shaders (`VICTORY_USE_RECOMPUTE`, default ON using measured per-shader table
//! on Blackwell GPUs). Recomputes cheap integer ALU, read-only handle creation,
//! immutable CBV table loads, and read-only buffer loads at far uses instead of
//! keeping them live across hot register-pressure regions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::cbv_remat::{can_revisit_without, is_immutable_host_cbv_handle};
use super::pressure::{HALF_REG, Pressure, natural_loops};
use super::*;

mod measured;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecomputeConfig {
    pub loads: bool,
    pub max_nodes: usize,
    pub max_sites: usize,
    pub min_cross: usize,
    pub hot: usize,
}

impl RecomputeConfig {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let mut it = raw.trim().split(':').map(|t| t.trim().parse::<usize>());
        let mut next = || it.next()?.ok();
        let cfg = Self {
            loads: next()? != 0,
            max_nodes: next()?,
            max_sites: next()?,
            min_cross: next()?,
            hot: next()?,
        };
        (cfg.max_nodes != 0 && cfg.max_sites != 0 && cfg.min_cross != 0).then_some(cfg)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    Tables,
    TablesWide,
    Lanes,
    LanesWide,
    LanesFar,
    LanesPeak,
}

impl Reach {
    pub(crate) const fn config(self) -> RecomputeConfig {
        let (loads, max_nodes, max_sites, min_cross, hot) = match self {
            Self::Tables => (false, 12, 8, 4, 96),
            Self::TablesWide => (false, 12, 32, 2, 64),
            Self::Lanes => (true, 12, 8, 4, 64),
            Self::LanesWide => (true, 16, 32, 2, 64),
            Self::LanesFar => (true, 32, 64, 1, 48),
            Self::LanesPeak => (true, 8, 4, 8, 128),
        };
        RecomputeConfig {
            loads,
            max_nodes,
            max_sites,
            min_cross,
            hot,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecomputeSwitch {
    Off,
    Measured,
    Everywhere(RecomputeConfig),
}

impl RecomputeSwitch {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim) else {
            return Self::Measured;
        };
        match raw.to_ascii_lowercase().as_str() {
            "" | "auto" | "1" | "on" => Self::Measured,
            _ => RecomputeConfig::parse(raw).map_or(Self::Off, Self::Everywhere),
        }
    }

    pub(crate) fn resolve(self, blackwell: bool, hash: u64) -> Option<RecomputeConfig> {
        match self {
            Self::Off => None,
            Self::Measured if blackwell => measured_reach(hash).map(Reach::config),
            Self::Measured => None,
            Self::Everywhere(cfg) => Some(cfg),
        }
    }
}

fn measured_reach(hash: u64) -> Option<Reach> {
    let at = measured::MEASURED
        .binary_search_by_key(&hash, |&(listed, _)| listed)
        .ok()?;
    Some(measured::MEASURED[at].1)
}

pub(crate) fn recompute_config(hash: u64) -> Option<RecomputeConfig> {
    static SWITCH: std::sync::OnceLock<RecomputeSwitch> = std::sync::OnceLock::new();
    SWITCH
        .get_or_init(|| {
            RecomputeSwitch::parse(std::env::var("VICTORY_USE_RECOMPUTE").ok().as_deref())
        })
        .resolve(crate::emit::host_blackwell(), hash)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fixed,
    Alu,
    Handle,
    StaticHandle,
    TableLoad,
    BufferLoad,
    Lane,
}

impl Kind {
    fn aggregate(self) -> bool {
        matches!(self, Self::TableLoad | Self::BufferLoad)
    }
}

struct Plan {
    roots: HashSet<(usize, u32)>,
    clones: HashSet<(usize, u32)>,
}

impl Module {
    fn collect_store_handles(&self) -> HashSet<V> {
        let mut out = HashSet::new();
        for blk in &self.blocks {
            for &id in &blk.body {
                let Op::Call(f, args) = &self.insts[id as usize].op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                let short = name.strip_prefix("dx.op.").unwrap_or(name);
                if (short.starts_with("bufferStore")
                    || short.starts_with("rawBufferStore")
                    || short.starts_with("textureStore")
                    || short.starts_with("atomicBinOp")
                    || short.starts_with("atomicCompareExchange")
                    || short == "bufferUpdateCounter")
                    && let Some(&h) = args.get(1)
                {
                    out.insert(h);
                }
            }
        }
        out
    }

    fn stores_to_no_resource(&self, effects: &[Effect]) -> bool {
        let reached = self.reached();
        self.blocks
            .iter()
            .enumerate()
            .filter(|&(b, _)| reached[b])
            .all(|(_, blk)| {
                blk.body.iter().all(|&i| match &self.insts[i as usize].op {
                    Op::AtomicRmw(..) | Op::CmpXchg(..) => false,
                    Op::Call(f, _) if effects[*f as usize] == Effect::Writes => matches!(
                        write_kind(&self.funcs[*f as usize]),
                        WriteKind::OutputOnly | WriteKind::Barrier
                    ),
                    _ => true,
                })
            })
    }

    fn recompute_kinds(
        &self,
        p: &Pressure,
        loads: bool,
        store_handles: &HashSet<V>,
    ) -> Vec<Kind> {
        let mut kinds = vec![Kind::Fixed; self.insts.len()];
        for &b in &p.tree.order {
            for &id in &self.blocks[b].body {
                kinds[id as usize] = self.recompute_kind(id, &kinds, loads, store_handles);
            }
        }
        kinds
    }

    fn recompute_kind(
        &self,
        id: u32,
        kinds: &[Kind],
        loads: bool,
        store_handles: &HashSet<V>,
    ) -> Kind {
        let inst = &self.insts[id as usize];
        let of = |v: V| match v {
            V::Inst(i) => Some(kinds[i as usize]),
            _ => None,
        };
        match &inst.op {
            Op::Bin(Bin::UDiv | Bin::SDiv | Bin::URem, ..) => Kind::Fixed,
            Op::Bin(..) if self.int_bits(inst.ty).is_some() => Kind::Alu,
            Op::Cmp(_, a, _) if self.int_bits(self.type_of(*a)).is_some() => Kind::Alu,
            Op::Select(..) => Kind::Alu,
            Op::Cast(Cast::Trunc | Cast::ZExt | Cast::SExt | Cast::Bitcast, _) => Kind::Alu,
            Op::Extract(agg, _) if of(*agg).is_some_and(Kind::aggregate) => Kind::Lane,
            Op::Call(f, args) => {
                let func = &self.funcs[*f as usize];
                let name = func.name.strip_prefix("dx.op.").unwrap_or("");
                let constant = |v: &V| !matches!(v, V::Inst(_));
                match name {
                    "createHandleFromBinding" if args.iter().all(constant) => Kind::StaticHandle,
                    "createHandleFromHeap" if args.iter().all(constant) => Kind::StaticHandle,
                    "createHandleFromHeap" => Kind::Handle,
                    "annotateHandle" if !store_handles.contains(&V::Inst(id)) => {
                        match args.get(1).copied().and_then(of) {
                            Some(k @ (Kind::StaticHandle | Kind::Handle)) => k,
                            _ => Kind::Fixed,
                        }
                    }
                    _ if name.starts_with("cbufferLoadLegacy.") => {
                        if args
                            .get(1)
                            .is_some_and(|&h| is_immutable_host_cbv_handle(self, h))
                        {
                            Kind::TableLoad
                        } else {
                            Kind::Fixed
                        }
                    }
                    _ if name.starts_with("rawBufferLoad.") || name.starts_with("bufferLoad.") => {
                        let read_only = args
                            .get(1)
                            .and_then(|&h| self.handle_annotation(h))
                            .is_some_and(|(props, _)| {
                                props & 0x1000 == 0 && matches!(props & 0xff, 10..=12)
                            });
                        if loads && read_only && func.attr == Some(Attr::ReadOnly) {
                            Kind::BufferLoad
                        } else {
                            Kind::Fixed
                        }
                    }
                    _ if func.attr == Some(Attr::ReadNone)
                        && self.int_bits(inst.ty).is_some()
                        && ["binary.", "tertiary.", "unaryBits."]
                            .iter()
                            .any(|p| name.starts_with(p)) =>
                    {
                        Kind::Alu
                    }
                    _ => Kind::Fixed,
                }
            }
            _ => Kind::Fixed,
        }
    }

    pub(super) fn split_recomputable(&mut self, cfg: RecomputeConfig) -> bool {
        if self.blocks.len() < 2 {
            return false;
        }
        let Some(p) = Pressure::new(self) else {
            return false;
        };
        let hot = cfg.hot * HALF_REG;
        let effects = self.effects();
        let store_handles = self.collect_store_handles();
        let kinds = self.recompute_kinds(
            &p,
            cfg.loads && self.stores_to_no_resource(&effects),
            &store_handles,
        );
        let plan = self.plan_recompute(&p, &kinds, cfg, hot);
        if plan.roots.is_empty() {
            return false;
        }
        self.apply_recompute(&plan);
        let effects = self.effects();
        self.drop_dead_insts(&effects);
        true
    }

    fn plan_recompute(
        &self,
        p: &Pressure,
        kinds: &[Kind],
        cfg: RecomputeConfig,
        hot: usize,
    ) -> Plan {
        let n = self.insts.len();
        let loops = natural_loops(&p.tree);
        let loops_of: Vec<Vec<usize>> = (0..self.blocks.len())
            .map(|b| (0..loops.len()).filter(|&l| loops[l][b]).collect())
            .collect();
        let mut revisit: HashMap<(usize, usize), bool> = HashMap::new();
        let mut as_often = |def_b: usize, use_b: usize| -> bool {
            loops_of[use_b]
                .iter()
                .all(|l| loops_of[def_b].binary_search(l).is_ok())
                && !*revisit
                    .entry((use_b, def_b))
                    .or_insert_with(|| can_revisit_without(self, use_b, def_b))
        };

        let mut crossed = vec![0usize; n];
        for &b in &p.tree.order {
            if p.peaks[b] >= hot {
                for &v in &p.live_in[b] {
                    crossed[v as usize] += 1;
                }
            }
        }

        let mut closed = vec![false; n];
        for &b in &p.tree.order {
            for &id in &self.blocks[b].body {
                if matches!(kinds[id as usize], Kind::Fixed) {
                    continue;
                }
                let mut all = true;
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(o) = v {
                        all &= closed[o as usize];
                    }
                });
                closed[id as usize] = all;
            }
        }

        let mut plan = Plan {
            roots: HashSet::new(),
            clones: HashSet::new(),
        };
        for &def_b in &p.tree.order {
            for &root in &self.blocks[def_b].body {
                let kind = kinds[root as usize];
                if matches!(kind, Kind::Fixed | Kind::StaticHandle)
                    || kind.aggregate()
                    || crossed[root as usize] < cfg.min_cross
                {
                    continue;
                }
                let sites: BTreeSet<usize> = p.uses[root as usize]
                    .iter()
                    .filter(|u| u.instruction.is_some() && u.block != def_b)
                    .map(|u| u.block)
                    .collect();
                if sites.is_empty() || sites.len() > cfg.max_sites {
                    continue;
                }
                for use_b in sites {
                    if !as_often(def_b, use_b) {
                        continue;
                    }
                    let mut nodes = Vec::new();
                    if self.plan_chain(
                        p,
                        kinds,
                        &closed,
                        cfg,
                        &plan,
                        &mut as_often,
                        root,
                        use_b,
                        &mut nodes,
                    ) {
                        plan.roots.insert((use_b, root));
                        plan.clones.extend(nodes.into_iter().map(|x| (use_b, x)));
                    }
                }
            }
        }
        plan
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_chain(
        &self,
        p: &Pressure,
        kinds: &[Kind],
        closed: &[bool],
        cfg: RecomputeConfig,
        plan: &Plan,
        as_often: &mut impl FnMut(usize, usize) -> bool,
        x: u32,
        use_b: usize,
        nodes: &mut Vec<u32>,
    ) -> bool {
        if nodes.contains(&x) || plan.clones.contains(&(use_b, x)) {
            return true;
        }
        if nodes.len() >= cfg.max_nodes {
            return false;
        }
        nodes.push(x);
        let mut operands = Vec::new();
        for_each_operand(&self.insts[x as usize].op, |v| {
            if let V::Inst(o) = v
                && !operands.contains(&o)
            {
                operands.push(o);
            }
        });
        for o in operands {
            let kind = kinds[o as usize];
            if kind == Kind::StaticHandle {
                continue;
            }
            let live = p.live_in[use_b].contains(&o);
            let prefers_clone = kind.aggregate() || closed[o as usize] || !live;
            if kind != Kind::Fixed && prefers_clone && as_often(p.defs[o as usize], use_b) {
                let mark = nodes.len();
                if self.plan_chain(p, kinds, closed, cfg, plan, as_often, o, use_b, nodes) {
                    continue;
                }
                nodes.truncate(mark);
            }
            if !live || kind.aggregate() {
                return false;
            }
        }
        true
    }

    fn apply_recompute(&mut self, plan: &Plan) {
        let blocks: BTreeSet<usize> = plan.roots.iter().map(|&(b, _)| b).collect();
        for use_b in blocks {
            let old = std::mem::take(&mut self.blocks[use_b].body);
            let mut body = Vec::with_capacity(old.len() + 16);
            let mut made: BTreeMap<u32, u32> = BTreeMap::new();
            for id in old {
                let mut wanted = Vec::new();
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(o) = v
                        && plan.roots.contains(&(use_b, o))
                    {
                        wanted.push(o);
                    }
                });
                for o in wanted {
                    self.recompute_here(plan, use_b, o, &mut made, &mut body);
                }
                super::map_operands(&mut self.insts[id as usize].op, |v| match v {
                    V::Inst(o) if plan.roots.contains(&(use_b, o)) => V::Inst(made[&o]),
                    _ => v,
                });
                body.push(id);
            }
            self.blocks[use_b].body = body;
        }
    }

    fn recompute_here(
        &mut self,
        plan: &Plan,
        use_b: usize,
        x: u32,
        made: &mut BTreeMap<u32, u32>,
        body: &mut Vec<u32>,
    ) -> u32 {
        if let Some(&copy) = made.get(&x) {
            return copy;
        }
        let mut inst = self.insts[x as usize].clone();
        let mut inputs = Vec::new();
        for_each_operand(&inst.op, |v| {
            if let V::Inst(o) = v
                && plan.clones.contains(&(use_b, o))
            {
                inputs.push(o);
            }
        });
        for o in inputs {
            self.recompute_here(plan, use_b, o, made, body);
        }
        super::map_operands(&mut inst.op, |v| match v {
            V::Inst(o) if plan.clones.contains(&(use_b, o)) => V::Inst(made[&o]),
            _ => v,
        });
        let copy = self.insts.len() as u32;
        self.insts.push(inst);
        body.push(copy);
        made.insert(x, copy);
        copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_table_is_strictly_ascending() {
        assert!(!measured::MEASURED.is_empty());
        assert!(
            measured::MEASURED
                .windows(2)
                .all(|pair| pair[0].0 < pair[1].0)
        );
    }

    #[test]
    fn parses_recompute_switch_and_configs() {
        assert_eq!(RecomputeSwitch::parse(None), RecomputeSwitch::Measured);
        assert_eq!(RecomputeSwitch::parse(Some("0")), RecomputeSwitch::Off);
        assert_eq!(
            RecomputeSwitch::parse(Some("1:16:32:2:64")),
            RecomputeSwitch::Everywhere(Reach::LanesWide.config())
        );
        let (hash, reach) = measured::MEASURED[0];
        assert_eq!(
            RecomputeSwitch::Measured.resolve(true, hash),
            Some(reach.config())
        );
        assert_eq!(RecomputeSwitch::Measured.resolve(false, hash), None);
    }
}

//! Wave32 mesh workgroup folding and mesh output-guard merging.
//! Folds a `32 * passes`-thread (`64`, `96`, or `128` lanes) mesh shader whose
//! lanes never interact (no LDS, no barriers, no quad ops, no cross-lane wave
//! ops other than `waveReadLaneFirst`, no memory writes) into a single 32-lane
//! host warp (`[32, 1, 1]`) executing `passes` iterations (or dynamic trip
//! counts capped to `max(v, p)` when all mesh writes are `tid`-indexed, skipping
//! culled `(0, 0)` meshlets with 0 trips).

use std::collections::{HashMap, HashSet, VecDeque};

use super::{
    Attr, Bin, Module, Op, Term, Ty, V, for_each_operand, map_operands, opt, pred, successors,
};

impl Module {
    /// Every reachable return goes through `block` and no execution can revisit it.
    fn mesh_once(&self, tree: &opt::Tree, block: usize) -> bool {
        let mut saw_return = false;
        for &b in &tree.order {
            if matches!(self.blocks[b].term, Some(Term::Ret)) {
                saw_return = true;
                if !tree.dominates(block, b) {
                    return false;
                }
            }
        }
        let mut seen = vec![false; self.blocks.len()];
        let mut todo = successors(self.blocks[block].term).to_vec();
        while let Some(b) = todo.pop() {
            if b == block {
                return false;
            }
            if !std::mem::replace(&mut seen[b], true) {
                todo.extend_from_slice(&successors(self.blocks[b].term));
            }
        }
        saw_return
    }

    fn mesh_calls(&self, tree: &opt::Tree, name: &str) -> Vec<(usize, u32)> {
        let mut calls = Vec::new();
        for &b in &tree.order {
            for &id in &self.blocks[b].body {
                if let Op::Call(f, _) = self.insts[id as usize].op
                    && self.funcs[f as usize].name == name
                {
                    calls.push((b, id));
                }
            }
        }
        calls
    }

    /// Moves the pure integer suffix of an existing exact all-lane
    /// `setMeshOutputCounts` call up to the block holding its two
    /// `waveReadLaneFirst.i32` broadcasts so mesh-output allocation begins
    /// earlier without changing dynamic counts or broadcasts.
    pub(crate) fn early_mesh_counts(&mut self) -> bool {
        let tree = self.dominator_tree();
        let calls = self.mesh_calls(&tree, "dx.op.setMeshOutputCounts");
        let &[(late, call)] = calls.as_slice() else {
            return false;
        };
        let Op::Call(_, args) = &self.insts[call as usize].op else {
            return false;
        };
        if args.len() != 3 || !self.mesh_once(&tree, late) {
            return false;
        }
        let mut needed: HashSet<V> = HashSet::from([args[1], args[2]]);
        let mut moving = vec![call];
        let body = &self.blocks[late].body;
        let pos = body.iter().position(|&i| i == call).unwrap();
        for &id in body[..pos].iter().rev() {
            if !needed.remove(&V::Inst(id)) {
                continue;
            }
            let op = &self.insts[id as usize].op;
            if !matches!(op, Op::Cmp(32..=41, ..) | Op::Bin(Bin::Or, _, _) | Op::Select(..))
                || self.int_bits(self.insts[id as usize].ty).is_none()
            {
                return false;
            }
            moving.push(id);
            for_each_operand(op, |v| {
                if self.int_k(v).is_none() {
                    needed.insert(v);
                }
            });
        }
        if needed.len() != 2 {
            return false;
        }
        let waves = self.mesh_calls(&tree, "dx.op.waveReadLaneFirst.i32");
        let roots: Vec<_> = waves
            .into_iter()
            .filter(|&(_, id)| needed.contains(&V::Inst(id)))
            .collect();
        let &[(early, _), (other, _)] = roots.as_slice() else {
            return false;
        };
        if early != other
            || early == late
            || !tree.dominates(early, late)
            || !self.mesh_once(&tree, early)
        {
            return false;
        }
        self.blocks[late].body.retain(|id| !moving.contains(id));
        self.blocks[early].body.extend(moving.into_iter().rev());
        debug_assert!(self.well_formed().is_ok());
        true
    }

    fn output_slot(&self, id: u32) -> Option<V> {
        let Op::Call(f, args) = &self.insts[id as usize].op else {
            return None;
        };
        let name = self.funcs[*f as usize].name.as_str();
        (name.starts_with("dx.op.storeVertexOutput")
            || name.starts_with("dx.op.storePrimitiveOutput"))
        .then(|| args.get(5).copied())
        .flatten()
    }

    fn store_diamond(&self, tree: &opt::Tree, head: usize) -> Option<(V, usize, usize, V)> {
        let Some(Term::CondBr(guard, arm, join)) = self.blocks[head].term else {
            return None;
        };
        let slot = self.blocks[arm]
            .body
            .iter()
            .find_map(|&id| self.output_slot(id))?;
        (arm != join
            && tree.preds[arm] == [head]
            && self.blocks[arm].phis.is_empty()
            && matches!(self.blocks[arm].term, Some(Term::Br(to)) if to == join))
        .then_some((guard, arm, join, slot))
    }

    fn escaping_blocks(&self, tree: &opt::Tree) -> Vec<bool> {
        let mut home = vec![usize::MAX; self.insts.len()];
        for &b in &tree.order {
            for &id in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                home[id as usize] = b;
            }
        }
        let mut escapes = vec![false; self.blocks.len()];
        for &b in &tree.order {
            let mut used = |v: V| {
                if let V::Inst(id) = v {
                    let from = home[id as usize];
                    if from != usize::MAX && from != b {
                        escapes[from] = true;
                    }
                }
            };
            for &id in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                for_each_operand(&self.insts[id as usize].op, &mut used);
            }
            if let Some(Term::CondBr(c, ..)) = self.blocks[b].term {
                used(c);
            }
        }
        escapes
    }

    fn mergeable_arm(
        &self,
        effects: &[opt::Effect],
        escapes: &[bool],
        arm: usize,
        slot: V,
    ) -> bool {
        !escapes[arm]
            && self.blocks[arm].body.iter().all(|&id| match self.output_slot(id) {
                Some(at) => at == slot,
                None => self.class(effects, id) == opt::Effect::Pure,
            })
    }

    /// Coalesces consecutive mesh output store diamonds sharing the same guard
    /// predicate and output slot into a single guarded block.
    pub(crate) fn merge_mesh_guards(&mut self) -> bool {
        let tree = self.dominator_tree();
        let effects = self.effects();
        let escapes = self.escaping_blocks(&tree);
        let mut bridged = vec![false; self.blocks.len()];
        let mut runs = Vec::new();
        for &head in &tree.order {
            if bridged[head] {
                continue;
            }
            let Some((guard, arm, mut join, slot)) = self.store_diamond(&tree, head) else {
                continue;
            };
            if !self.mergeable_arm(&effects, &escapes, arm, slot) {
                continue;
            }
            let mut arms = vec![arm];
            while let Some((next_guard, next, after, _)) = self.store_diamond(&tree, join)
                && next_guard == guard
                && self.blocks[join].phis.is_empty()
                && self.blocks[join].body.is_empty()
                && tree.preds[join].len() == 2
                && self.mergeable_arm(&effects, &escapes, next, slot)
            {
                bridged[join] = true;
                arms.push(next);
                join = after;
            }
            if arms.len() > 1 {
                runs.push((head, guard, arms, join));
            }
        }
        for (head, guard, arms, exit) in &runs {
            let (first, last) = (arms[0], arms[arms.len() - 1]);
            let last_bridge = tree.preds[last][0];
            for &arm in &arms[1..] {
                let body = std::mem::take(&mut self.blocks[arm].body);
                self.blocks[first].body.extend(body);
                self.blocks[arm].term = None;
                self.blocks[tree.preds[arm][0]].term = None;
            }
            self.blocks[*head].term = Some(Term::CondBr(*guard, first, *exit));
            self.blocks[first].term = Some(Term::Br(*exit));
            for &phi in &self.blocks[*exit].phis {
                if let Op::Phi(incoming) = &mut self.insts[phi as usize].op {
                    for (_, from) in incoming.iter_mut() {
                        if *from == last {
                            *from = first;
                        } else if *from == last_bridge {
                            *from = *head;
                        }
                    }
                }
            }
        }
        debug_assert!(self.well_formed().is_ok());
        !runs.is_empty()
    }

    /// Folds a `32 * passes`-thread mesh shader (`passes in 2..=4`) into a
    /// single 32-lane warp (`[32, 1, 1]`), returning `Some((preheader, header, latch))`.
    pub(crate) fn fold_mesh_wave32_ex(
        &mut self,
        passes: u32,
        i32t: Ty,
    ) -> Option<(usize, usize, usize)> {
        if crate::emit::mesh_fold_v2_enabled() {
            self.fold_mesh_wave32_dyn(passes, i32t)
        } else if self.fold_mesh_wave32_legacy(passes, i32t) {
            let header = match self.blocks[0].term {
                Some(Term::Br(h)) => h,
                _ => return None,
            };
            let latch = (1..self.blocks.len()).find(|&b| {
                matches!(self.blocks[b].term, Some(Term::CondBr(_, back, _)) if back == header)
            })?;
            Some((0, header, latch))
        } else {
            None
        }
    }

    fn fold_mesh_wave32_dyn(&mut self, passes: u32, i32t: Ty) -> Option<(usize, usize, usize)> {
        if !(2..=4).contains(&passes) || self.blocks.is_empty() {
            return None;
        }
        if self.globals.iter().any(|g| g.init.is_none()) {
            return None;
        }
        if !self.blocks[0].phis.is_empty() {
            return None;
        }
        let old_n = self.blocks.len();
        let reached = self.reached();
        for b in (0..old_n).filter(|&b| reached[b]) {
            if successors(self.blocks[b].term).contains(&0) {
                return None;
            }
        }

        let effects = self.effects();
        let mut counts_info: Option<(usize, u32, V, V)> = None;
        let mut tid_insts: HashSet<u32> = HashSet::default();
        let mut mesh_write_insts: HashSet<u32> = HashSet::default();
        let mut mesh_write_indices: Vec<V> = Vec::new();
        let mut wave_insts: HashSet<u32> = HashSet::default();
        let mut owner = vec![usize::MAX; self.insts.len()];
        let mut ret_count = 0usize;

        for b in (0..old_n).filter(|&b| reached[b]) {
            if matches!(self.blocks[b].term, Some(Term::Ret)) {
                ret_count += 1;
            }
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                owner[i as usize] = b;
                match &self.insts[i as usize].op {
                    Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => return None,
                    Op::Call(f, args) => {
                        let name = self.funcs[*f as usize].name.as_str();
                        let short = name.strip_prefix("dx.op.").unwrap_or(name);
                        let code = args.first().and_then(|&a| self.int_value(a));
                        if code == Some(80)
                            || short == "barrier"
                            || short == "discard"
                            || short.starts_with("bufferStore")
                            || short.starts_with("rawBufferStore")
                            || short.starts_with("textureStore")
                            || short.starts_with("atomic")
                        {
                            return None;
                        }
                        if short.starts_with("quad")
                            || (short.starts_with("wave") && code != Some(118))
                        {
                            return None;
                        }
                        if code == Some(118) {
                            wave_insts.insert(i);
                        }
                        if self.class(&effects, i) == opt::Effect::Writes {
                            let allowed_mesh_write = code == Some(168)
                                || code == Some(169)
                                || short.starts_with("storeVertexOutput")
                                || short.starts_with("storePrimitiveOutput");
                            if !allowed_mesh_write {
                                return None;
                            }
                            if code != Some(168) {
                                mesh_write_insts.insert(i);
                                if code == Some(169) {
                                    if let Some(&idx) = args.get(1) {
                                        mesh_write_indices.push(idx);
                                    } else {
                                        return None;
                                    }
                                } else if short.starts_with("storeVertexOutput")
                                    || short.starts_with("storePrimitiveOutput")
                                {
                                    if let Some(&idx) = args.get(5) {
                                        mesh_write_indices.push(idx);
                                    } else {
                                        return None;
                                    }
                                }
                            }
                        }
                        if code == Some(93) {
                            return None;
                        }
                        if code == Some(95) {
                            let comp = args.get(1).and_then(|&a| self.int_value(a));
                            if comp != Some(0) {
                                return None;
                            }
                            tid_insts.insert(i);
                        } else if code == Some(96) {
                            tid_insts.insert(i);
                        } else if code == Some(168) {
                            if counts_info.is_some() || args.len() != 3 {
                                return None;
                            }
                            counts_info = Some((b, i, args[1], args[2]));
                        }
                    }
                    _ => {}
                }
            }
        }

        let (counts_blk, counts_inst, v_arg, p_arg) = counts_info?;
        if ret_count == 0 || tid_insts.is_empty() {
            return None;
        }

        // 1. Propagate tid-taint across reachable SSA instructions.
        let mut tid_tainted = vec![false; self.insts.len()];
        for &t in &tid_insts {
            tid_tainted[t as usize] = true;
        }
        loop {
            let mut changed = false;
            for b in (0..old_n).filter(|&b| reached[b]) {
                for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                    if tid_tainted[i as usize] {
                        continue;
                    }
                    let mut dep_tid = false;
                    for_each_operand(&self.insts[i as usize].op, |v| {
                        if let V::Inst(d) = v
                            && tid_tainted[d as usize]
                        {
                            dep_tid = true;
                        }
                    });
                    if dep_tid {
                        tid_tainted[i as usize] = true;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        // 2. Discover the single-entry, single-exit acyclic uniform prologue U starting from 0.
        let mut u_interior: HashSet<usize> = HashSet::default();
        let mut cut_candidates: HashSet<usize> = HashSet::default();
        let mut visited: HashSet<usize> = HashSet::default();
        let mut bfs: VecDeque<usize> = VecDeque::new();
        bfs.push_back(0);
        while let Some(b) = bfs.pop_front() {
            if !visited.insert(b) {
                continue;
            }
            let has_mesh_write = self.blocks[b]
                .body
                .iter()
                .any(|id| mesh_write_insts.contains(id));
            if b == counts_blk || has_mesh_write {
                cut_candidates.insert(b);
                continue;
            }
            match self.blocks[b].term {
                Some(Term::Br(dst)) => {
                    u_interior.insert(b);
                    bfs.push_back(dst);
                }
                Some(Term::CondBr(cond, t, f)) => {
                    let cond_tainted = matches!(cond, V::Inst(ci) if tid_tainted[ci as usize]);
                    if cond_tainted {
                        cut_candidates.insert(b);
                    } else {
                        u_interior.insert(b);
                        bfs.push_back(t);
                        bfs.push_back(f);
                    }
                }
                _ => {
                    cut_candidates.insert(b);
                }
            }
        }
        if cut_candidates.len() != 1 {
            return None;
        }
        let cut_blk = *cut_candidates.iter().next().unwrap();
        let mut u_all: HashSet<usize> = u_interior.clone();
        u_all.insert(cut_blk);

        // Reject any outgoing edge from `cut_blk` that loops back into `U`.
        for &s in successors(self.blocks[cut_blk].term).iter() {
            if u_all.contains(&s) {
                return None;
            }
        }

        // Verify acyclicity inside U.
        {
            let mut indeg: HashMap<usize, usize> = u_all.iter().map(|&b| (b, 0)).collect();
            for &b in &u_interior {
                for &s in successors(self.blocks[b].term).iter() {
                    if let Some(d) = indeg.get_mut(&s) {
                        *d += 1;
                    } else {
                        return None;
                    }
                }
            }
            let mut q: VecDeque<usize> = indeg
                .iter()
                .filter_map(|(&b, &d)| (d == 0).then_some(b))
                .collect();
            let mut seen_topo = 0usize;
            while let Some(b) = q.pop_front() {
                seen_topo += 1;
                if u_interior.contains(&b) {
                    for &s in successors(self.blocks[b].term).iter() {
                        if let Some(d) = indeg.get_mut(&s) {
                            *d -= 1;
                            if *d == 0 {
                                q.push_back(s);
                            }
                        }
                    }
                }
            }
            if seen_topo != u_all.len() {
                return None;
            }
        }

        // Verify single entry at 0 and no tid-tainted values inside U \ {0, cut_blk}.
        for b in (0..old_n).filter(|&b| reached[b]) {
            if !u_all.contains(&b) {
                for &s in successors(self.blocks[b].term).iter() {
                    if u_all.contains(&s) {
                        return None;
                    }
                }
            } else if b != 0 && b != cut_blk {
                for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                    if tid_tainted[i as usize] || mesh_write_insts.contains(&i) {
                        return None;
                    }
                    let mut uses_tid = false;
                    for_each_operand(&self.insts[i as usize].op, |v| {
                        if let V::Inst(d) = v
                            && tid_tainted[d as usize]
                        {
                            uses_tid = true;
                        }
                    });
                    if uses_tid {
                        return None;
                    }
                }
            }
        }

        if counts_blk != cut_blk && u_all.contains(&counts_blk) {
            return None;
        }
        for &p in &self.blocks[cut_blk].phis {
            if tid_tainted[p as usize] {
                return None;
            }
        }

        // 3. Collect backward slice S of (v_arg, p_arg) and verify it is 100% uniform.
        let tree = self.dominator_tree();
        if !tree.dominates(cut_blk, counts_blk) {
            return None;
        }
        // Require `counts_blk` to post-dominate `cut_blk` before hoisting.
        if counts_blk != cut_blk {
            let mut visited = vec![false; old_n];
            let mut work = VecDeque::from([cut_blk]);
            visited[cut_blk] = true;
            while let Some(cur) = work.pop_front() {
                if cur == counts_blk {
                    continue;
                }
                let succs = successors(self.blocks[cur].term);
                if succs.is_empty() {
                    return None;
                }
                for &s in succs.iter() {
                    if s < old_n && !visited[s] {
                        visited[s] = true;
                        work.push_back(s);
                    }
                }
            }
        }
        let mut slice_set: HashSet<u32> = HashSet::default();
        let mut work: Vec<V> = vec![v_arg, p_arg];
        while let Some(v) = work.pop() {
            let V::Inst(i) = v else { continue };
            if !slice_set.insert(i) {
                continue;
            }
            if tid_tainted[i as usize] || mesh_write_insts.contains(&i) {
                return None;
            }
            let ob = owner[i as usize];
            if ob == usize::MAX || !reached[ob] {
                return None;
            }
            if !u_all.contains(&ob)
                && (matches!(self.insts[i as usize].op, Op::Phi(_))
                    || wave_insts.contains(&i)
                    || self.class(&effects, i) != opt::Effect::Pure)
            {
                return None;
            }
            for_each_operand(&self.insts[i as usize].op, |op_v| {
                work.push(op_v);
            });
        }

        let hoist_outside: HashSet<u32> = slice_set
            .iter()
            .copied()
            .filter(|&i| !u_all.contains(&owner[i as usize]))
            .collect();
        let mut hoist_order: Vec<u32> = Vec::with_capacity(hoist_outside.len());
        {
            let mut visited_h: HashSet<u32> = HashSet::default();
            let mut stack: Vec<(u32, bool)> = hoist_outside.iter().map(|&i| (i, false)).collect();
            stack.sort_unstable();
            while let Some((i, post)) = stack.pop() {
                if post {
                    hoist_order.push(i);
                    continue;
                }
                if !visited_h.insert(i) {
                    continue;
                }
                stack.push((i, true));
                let mut deps = Vec::new();
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(d) = v
                        && hoist_outside.contains(&d)
                    {
                        deps.push(d);
                    }
                });
                deps.sort_unstable();
                for d in deps {
                    if !visited_h.contains(&d) {
                        stack.push((d, false));
                    }
                }
            }
        }
        for &i in &hoist_order {
            let mut dom_ok = true;
            for_each_operand(&self.insts[i as usize].op, |v| {
                if let V::Inst(d) = v
                    && !hoist_outside.contains(&d)
                {
                    let ob = owner[d as usize];
                    if ob == usize::MAX || !tree.dominates(ob, cut_blk) {
                        dom_ok = false;
                    }
                }
            });
            if !dom_ok {
                return None;
            }
        }

        // 4. Dynamic trip-count capping when every mesh output write index is a `tid_inst`.
        let dynamic_trips = !mesh_write_indices.is_empty()
            && mesh_write_indices
                .iter()
                .all(|v| matches!(v, V::Inst(id) if tid_insts.contains(id)));

        // 5. Partition block 0 and cut_blk into prologue vs loop body.
        let mut move_to_body: Vec<u32> = Vec::new();
        let mut is_moved = vec![false; self.insts.len()];

        if cut_blk != 0 {
            let b0 = std::mem::take(&mut self.blocks[0].body);
            let mut keep_0 = Vec::with_capacity(b0.len());
            for id in b0 {
                if id == counts_inst || tid_insts.contains(&id) {
                    continue;
                }
                let mut dep_moved = false;
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(d) = v
                        && is_moved[d as usize]
                    {
                        dep_moved = true;
                    }
                });
                if tid_tainted[id as usize] || mesh_write_insts.contains(&id) || dep_moved {
                    move_to_body.push(id);
                    is_moved[id as usize] = true;
                } else {
                    keep_0.push(id);
                }
            }
            self.blocks[0].body = keep_0;
        }

        let cut_old_body = std::mem::take(&mut self.blocks[cut_blk].body);
        let cut_old_term = self.blocks[cut_blk].term.take();
        let mut keep_cut = Vec::with_capacity(cut_old_body.len() + hoist_order.len() + 8);
        for id in cut_old_body {
            if id == counts_inst || tid_insts.contains(&id) {
                continue;
            }
            let mut dep_moved = false;
            for_each_operand(&self.insts[id as usize].op, |v| {
                if let V::Inst(d) = v
                    && is_moved[d as usize]
                {
                    dep_moved = true;
                }
            });
            let force_body = tid_tainted[id as usize]
                || mesh_write_insts.contains(&id)
                || dep_moved
                || (cut_blk == 0 && wave_insts.contains(&id) && !slice_set.contains(&id));
            if force_body {
                move_to_body.push(id);
                is_moved[id as usize] = true;
            } else {
                keep_cut.push(id);
            }
        }
        if !hoist_outside.is_empty() || counts_blk != cut_blk {
            for b in (0..old_n).filter(|&b| reached[b] && !u_all.contains(&b)) {
                self.blocks[b]
                    .body
                    .retain(|id| *id != counts_inst && !hoist_outside.contains(id));
            }
        }
        keep_cut.extend(hoist_order);
        keep_cut.push(counts_inst);
        self.blocks[cut_blk].body = keep_cut;

        // 6. Allocate body_entry, loop_header, loop_latch, exit_block.
        let body_entry = self.new_block();
        let loop_header = self.new_block();
        let loop_latch = self.new_block();
        let exit_block = self.new_block();

        for b in (0..old_n).filter(|&b| reached[b] && !u_all.contains(&b)) {
            for &pid in &self.blocks[b].phis {
                if let Op::Phi(inc) = &mut self.insts[pid as usize].op {
                    for (_, from) in inc.iter_mut() {
                        if *from == cut_blk {
                            *from = body_entry;
                        }
                    }
                }
            }
        }
        self.blocks[body_entry].body = move_to_body;
        self.blocks[body_entry].term = cut_old_term;

        // 7. Emit `lane` and trip count in `cut_blk`.
        let fty = self.func_ty(i32t, vec![i32t]);
        self.ptr(fty);
        let flat_fn = self.function(
            "dx.op.flattenedThreadIdInGroup.i32",
            fty,
            Some(Attr::ReadNone),
            false,
        );
        let op96 = self.i32(96);
        let lane = self.call(cut_blk, flat_fn, vec![op96]);

        let (trips, preheader) = if dynamic_trips {
            let max_lanes = passes * 32;
            if let (Some(vc), Some(pc)) = (self.int_value(v_arg), self.int_value(p_arg)) {
                let m = (vc.max(pc) as u32).min(max_lanes);
                let t = (m + 31) >> 5;
                if t == 0 {
                    self.terminate(cut_blk, Term::Br(exit_block));
                } else {
                    self.terminate(cut_blk, Term::Br(loop_header));
                }
                (self.i32(t), cut_blk)
            } else {
                let taken_preheader = self.new_block();
                self.terminate(taken_preheader, Term::Br(loop_header));
                let v_gt_p = self.cmp(cut_blk, pred::IUGT, v_arg, p_arg);
                let max_vp = self.select(cut_blk, v_gt_p, v_arg, p_arg);
                let max_l = self.i32(max_lanes);
                let in_cap = self.cmp(cut_blk, pred::IULT, max_vp, max_l);
                let clamped = self.select(cut_blk, in_cap, max_vp, max_l);
                let k31 = self.i32(31);
                let plus31 = self.bin(cut_blk, Bin::Add, clamped, k31);
                let k5 = self.i32(5);
                let t = self.bin(cut_blk, Bin::LShr, plus31, k5);
                let zero = self.i32(0);
                let has_work = self.cmp(cut_blk, pred::NE, t, zero);
                self.terminate(cut_blk, Term::CondBr(has_work, taken_preheader, exit_block));
                (t, taken_preheader)
            }
        } else {
            self.terminate(cut_blk, Term::Br(loop_header));
            (self.i32(passes), cut_blk)
        };

        // 8. Build loop_header, loop_latch, exit_block.
        let iter = self.phi(loop_header, i32t);
        let five = self.i32(5);
        let base = self.bin(loop_header, Bin::Shl, iter, five);
        let flat = self.bin(loop_header, Bin::Add, lane, base);
        self.terminate(loop_header, Term::Br(body_entry));

        let one = self.i32(1);
        let next_iter = self.bin(loop_latch, Bin::Add, iter, one);
        let cont = self.cmp(loop_latch, pred::IULT, next_iter, trips);
        self.terminate(loop_latch, Term::CondBr(cont, loop_header, exit_block));
        self.terminate(exit_block, Term::Ret);

        let zero = self.i32(0);
        self.set_phi(iter, vec![(zero, preheader), (next_iter, loop_latch)]);

        // 9. Clean unreachable blocks and rewrite tid uses + Ret in body blocks.
        for b in 0..old_n {
            if !reached[b] {
                self.blocks[b].phis.clear();
                self.blocks[b].body.clear();
                self.blocks[b].term = Some(Term::Ret);
                continue;
            }
            if !u_all.contains(&b) {
                self.blocks[b].body.retain(|id| !tid_insts.contains(id));
            }
        }
        for b in (0..old_n)
            .filter(|&b| reached[b] && !u_all.contains(&b))
            .chain(std::iter::once(body_entry))
        {
            if matches!(self.blocks[b].term, Some(Term::Ret)) {
                self.blocks[b].term = Some(Term::Br(loop_latch));
            }
            if let Some(Term::CondBr(ref mut c, _, _)) = self.blocks[b].term
                && let V::Inst(id) = *c
                && tid_insts.contains(&id)
            {
                *c = flat;
            }
            let ids: Vec<u32> = self.blocks[b]
                .phis
                .iter()
                .chain(&self.blocks[b].body)
                .copied()
                .collect();
            for id in ids {
                map_operands(&mut self.insts[id as usize].op, |v| {
                    if let V::Inst(orig) = *v
                        && tid_insts.contains(&orig)
                    {
                        *v = flat;
                    }
                });
            }
        }
        debug_assert!(
            self.well_formed().is_ok(),
            "fold_mesh_wave32_dyn produced malformed SSA: {:?}",
            self.well_formed().err()
        );
        Some((preheader, loop_header, loop_latch))
    }

    fn fold_mesh_wave32_legacy(&mut self, passes: u32, i32t: Ty) -> bool {
        if !(2..=4).contains(&passes) || self.blocks.is_empty() {
            return false;
        }
        if self.globals.iter().any(|g| g.init.is_none()) {
            return false;
        }
        if !self.blocks[0].phis.is_empty() {
            return false;
        }
        let old_n = self.blocks.len();
        let reached = self.reached();
        for b in (0..old_n).filter(|&b| reached[b]) {
            if successors(self.blocks[b].term).contains(&0) {
                return false;
            }
        }

        let effects = self.effects();
        let mut counts_inst: Option<u32> = None;
        let mut tid_insts: HashSet<u32> = HashSet::default();
        let mut ret_count = 0usize;

        for b in (0..old_n).filter(|&b| reached[b]) {
            if matches!(self.blocks[b].term, Some(Term::Ret)) {
                ret_count += 1;
            }
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                match &self.insts[i as usize].op {
                    Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => return false,
                    Op::Call(f, args) => {
                        let name = self.funcs[*f as usize].name.as_str();
                        let short = name.strip_prefix("dx.op.").unwrap_or(name);
                        let code = args.first().and_then(|&a| self.int_value(a));
                        if code == Some(80)
                            || short == "barrier"
                            || short == "discard"
                            || short.starts_with("bufferStore")
                            || short.starts_with("rawBufferStore")
                            || short.starts_with("textureStore")
                            || short.starts_with("atomic")
                        {
                            return false;
                        }
                        if short.starts_with("quad")
                            || (short.starts_with("wave") && code != Some(118))
                        {
                            return false;
                        }
                        if self.class(&effects, i) == opt::Effect::Writes {
                            let allowed_mesh_write = code == Some(168)
                                || code == Some(169)
                                || short.starts_with("storeVertexOutput")
                                || short.starts_with("storePrimitiveOutput");
                            if !allowed_mesh_write {
                                return false;
                            }
                        }
                        if code == Some(93) {
                            return false;
                        }
                        if code == Some(95) {
                            let comp = args.get(1).and_then(|&a| self.int_value(a));
                            if comp != Some(0) {
                                return false;
                            }
                            tid_insts.insert(i);
                        } else if code == Some(96) {
                            tid_insts.insert(i);
                        } else if code == Some(168) {
                            if b != 0 || counts_inst.is_some() || args.len() != 3 {
                                return false;
                            }
                            let v_const = args.get(1).and_then(|&a| self.int_value(a)).is_some();
                            let p_const = args.get(2).and_then(|&a| self.int_value(a)).is_some();
                            if !v_const || !p_const {
                                return false;
                            }
                            counts_inst = Some(i);
                        }
                    }
                    _ => {}
                }
            }
        }

        let Some(counts_inst) = counts_inst else {
            return false;
        };
        if ret_count == 0 || tid_insts.is_empty() {
            return false;
        }

        let old_body = std::mem::take(&mut self.blocks[0].body);
        let old_term = self.blocks[0].term.take();
        let old_entry = self.new_block();

        for b in (1..old_n).filter(|&b| reached[b]) {
            for &pid in &self.blocks[b].phis {
                if let Op::Phi(inc) = &mut self.insts[pid as usize].op {
                    for (_, from) in inc.iter_mut() {
                        if *from == 0 {
                            *from = old_entry;
                        }
                    }
                }
            }
        }

        self.blocks[0].body.push(counts_inst);
        let fty = self.func_ty(i32t, vec![i32t]);
        self.ptr(fty);
        let flat_fn = self.function(
            "dx.op.flattenedThreadIdInGroup.i32",
            fty,
            Some(Attr::ReadNone),
            false,
        );
        let op96 = self.i32(96);
        let lane = self.call(0, flat_fn, vec![op96]);

        let mut hoisted: HashSet<u32> = HashSet::default();
        let mut old_entry_body: Vec<u32> = Vec::with_capacity(old_body.len());
        for inst_id in old_body {
            if inst_id == counts_inst || tid_insts.contains(&inst_id) {
                continue;
            }
            let is_wave_call = matches!(
                &self.insts[inst_id as usize].op,
                Op::Call(f, _) if self.funcs[*f as usize]
                    .name
                    .strip_prefix("dx.op.")
                    .unwrap_or(&self.funcs[*f as usize].name)
                    .starts_with("wave")
            );
            let mut deps_ok = !is_wave_call && self.class(&effects, inst_id) == opt::Effect::Pure;
            if deps_ok {
                for_each_operand(&self.insts[inst_id as usize].op, |v| {
                    if let V::Inst(dep) = v
                        && (tid_insts.contains(&dep) || !hoisted.contains(&dep))
                    {
                        deps_ok = false;
                    }
                });
            }
            if deps_ok {
                self.blocks[0].body.push(inst_id);
                hoisted.insert(inst_id);
            } else {
                old_entry_body.push(inst_id);
            }
        }
        self.blocks[old_entry].body = old_entry_body;
        self.blocks[old_entry].term = old_term;

        let loop_header = self.new_block();
        let loop_latch = self.new_block();
        let exit_block = self.new_block();

        self.terminate(0, Term::Br(loop_header));

        let iter = self.phi(loop_header, i32t);
        let five = self.i32(5);
        let base = self.bin(loop_header, Bin::Shl, iter, five);
        let flat = self.bin(loop_header, Bin::Add, lane, base);
        self.terminate(loop_header, Term::Br(old_entry));

        let one = self.i32(1);
        let next_iter = self.bin(loop_latch, Bin::Add, iter, one);
        let limit = self.i32(passes);
        let cont = self.cmp(loop_latch, pred::IULT, next_iter, limit);
        self.terminate(loop_latch, Term::CondBr(cont, loop_header, exit_block));
        self.terminate(exit_block, Term::Ret);

        let zero = self.i32(0);
        self.set_phi(iter, vec![(zero, 0), (next_iter, loop_latch)]);

        for b in 1..old_n {
            if !reached[b] {
                self.blocks[b].phis.clear();
                self.blocks[b].body.clear();
                self.blocks[b].term = Some(Term::Ret);
                continue;
            }
            self.blocks[b].body.retain(|id| !tid_insts.contains(id));
        }
        for b in (1..old_n)
            .filter(|&b| reached[b])
            .chain(std::iter::once(old_entry))
        {
            if matches!(self.blocks[b].term, Some(Term::Ret)) {
                self.blocks[b].term = Some(Term::Br(loop_latch));
            }
            if let Some(Term::CondBr(ref mut c, _, _)) = self.blocks[b].term
                && let V::Inst(id) = *c
                && tid_insts.contains(&id)
            {
                *c = flat;
            }
            let ids: Vec<u32> = self.blocks[b]
                .phis
                .iter()
                .chain(&self.blocks[b].body)
                .copied()
                .collect();
            for id in ids {
                map_operands(&mut self.insts[id as usize].op, |v| {
                    if let V::Inst(orig) = *v
                        && tid_insts.contains(&orig)
                    {
                        *v = flat;
                    }
                });
            }
        }
        debug_assert!(self.well_formed().is_ok(), "fold_mesh_wave32 produced malformed SSA");
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Attr, Bin, Cast, Term, pred};
    use crate::emit::shader::Shader;

    #[test]
    fn count_motion_keeps_wave_calls_and_refuses_bypass_or_reentry() {
        for kind in 0..3 {
            let mut s = Shader::new(false);
            let e = s.entry;
            let work = s.m.new_block();
            let late = s.m.new_block();
            let exit = s.m.new_block();
            let z = s.m.i32(0);
            let k = s.m.i32(8);
            let v = s.op(e, "waveReadLaneFirst.i32", Attr::NoUnwind, s.t.i32, 118, &[k]);
            let p = s.op(e, "waveReadLaneFirst.i32", Attr::NoUnwind, s.t.i32, 118, &[z]);
            let cond = s.m.cmp(e, pred::EQ, p, z);
            s.m.terminate(e, Term::CondBr(cond, work, late));
            s.m.terminate(work, Term::Br([late, exit, e][kind]));
            let local = s.m.cmp(late, pred::EQ, p, z);
            let v = s.m.select(late, local, v, p);
            s.op(late, "setMeshOutputCounts", Attr::NoUnwind, s.t.void, 168, &[v, p]);
            s.m.terminate(late, Term::Br(exit));
            s.m.terminate(exit, Term::Ret);
            assert_eq!(s.m.early_mesh_counts(), kind == 0);
            let tree = s.m.dominator_tree();
            assert_eq!(
                s.m.mesh_calls(&tree, "dx.op.setMeshOutputCounts")[0].0,
                if kind == 0 { e } else { late }
            );
            assert!(
                s.m.mesh_calls(&tree, "dx.op.waveReadLaneFirst.i32")
                    .iter()
                    .all(|v| v.0 == e)
            );
        }
    }

    #[test]
    fn guarded_mesh_store_diamonds_merge_into_one_block() {
        let mut s = Shader::new(false);
        let (e, void, i32t, f32t) = (s.entry, s.t.void, s.t.i32, s.t.f32);
        let flat = s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
        let (z, k) = (s.m.i32(0), s.m.i32(8));
        let guard = s.m.cmp(e, pred::IULT, flat, k);
        let start = s.m.new_block();
        let exit = s.m.new_block();
        let mut head = start;
        for row in 0..4u32 {
            let arm = s.m.new_block();
            let join = if row == 3 { exit } else { s.m.new_block() };
            s.m.terminate(head, Term::CondBr(guard, arm, join));
            let x = s.m.cast(arm, Cast::Bitcast, flat, f32t);
            let (id, col) = (s.m.i32(row), s.m.i8(0));
            s.op(
                arm,
                "storeVertexOutput.f32",
                Attr::NoUnwind,
                void,
                171,
                &[id, z, col, x, flat],
            );
            let _ = s.m.bin(arm, Bin::Add, flat, k);
            s.m.terminate(arm, Term::Br(join));
            head = join;
        }
        s.m.terminate(e, Term::Br(start));
        s.m.terminate(exit, Term::Ret);
        assert!(s.m.merge_mesh_guards());
        assert!(s.m.well_formed().is_ok());
        let Some(Term::CondBr(_, arm, to_exit)) = s.m.blocks[start].term else {
            panic!("expected merged guard");
        };
        assert_eq!(to_exit, exit);
        let stores: usize = s.m.blocks[arm]
            .body
            .iter()
            .filter(|&&id| s.m.output_slot(id).is_some())
            .count();
        assert_eq!(stores, 4);
    }
}

//! Speculative rewrite transaction and register-pressure trial runner.
//! Guards late structural IR passes against malformed SSA in release builds
//! and fits prefix/skip rewrites inside occupancy limits.

#![allow(dead_code)]
use super::super::{Block, Global};
use super::gfx_flow::Flow;
use super::*;

const MOST_TRIALS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fit {
    Prefix,
    Skip,
}

struct Mark {
    blocks: Vec<Block>,
    insts: Vec<Inst>,
    globals: Vec<Global>,
    consts: usize,
    funcs: usize,
    types: usize,
}

impl Module {
    fn mark(&self) -> Mark {
        Mark {
            blocks: self.blocks.clone(),
            insts: self.insts.clone(),
            globals: self.globals.clone(),
            consts: self.consts.len(),
            funcs: self.funcs.len(),
            types: self.types.len(),
        }
    }

    fn return_to(&mut self, mark: &Mark) {
        self.blocks.clone_from(&mark.blocks);
        self.insts.clone_from(&mark.insts);
        self.globals.clone_from(&mark.globals);
        self.rollback_tables(mark.consts, mark.funcs, mark.types);
    }

    /// Runs `apply` transactionally and rolls back on failure or malformed SSA,
    /// enforcing well-formedness in release builds too.
    pub(crate) fn checked_rewrite(&mut self, apply: impl FnOnce(&mut Self) -> bool) -> bool {
        let mark = self.mark();
        if apply(self) && self.well_formed().is_ok() {
            return true;
        }
        self.return_to(&mark);
        false
    }

    pub(super) fn register_peak(&self) -> usize {
        Flow::new(self).map_or(0, |f| f.peak(self))
    }

    pub(super) fn apply_fitting(
        &mut self,
        offered: usize,
        fit: Fit,
        fits: impl Fn(usize) -> bool,
        apply: impl Fn(&mut Self, &[usize]),
    ) -> (Vec<usize>, Option<usize>) {
        let mark = self.mark();
        let (mut taken, mut peak) = (Vec::new(), None);
        let mut waiting = Vec::new();
        waiting.push(0..offered);
        let mut refused = Vec::new();
        for _ in 0..MOST_TRIALS {
            let Some(next) = waiting.pop().filter(|next| !next.is_empty()) else {
                break;
            };
            let mut tried = taken.clone();
            tried.extend(next.clone());
            let after = (tried != refused).then(|| {
                apply(self, &tried);
                self.register_peak()
            });
            if let Some(after) = after.filter(|&after| fits(after)) {
                (taken, peak) = (tried, Some(after));
                if waiting.is_empty() {
                    return (taken, peak);
                }
            } else if next.len() > 1 {
                refused = tried;
                let half = next.start + next.len() / 2;
                waiting.push(half..next.end);
                waiting.push(next.start..half);
            } else if fit == Fit::Prefix {
                waiting.clear();
            }
            if after.is_some() {
                self.return_to(&mark);
            }
        }
        if !taken.is_empty() {
            apply(self, &taken);
        }
        (taken, peak)
    }
}

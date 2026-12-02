use super::{PARTS, Span, SweepState, copy_key};
use std::collections::BTreeMap;
use std::sync::Arc;

type Update = (u32, Option<Span<u32>>);

fn pass(sweep: &mut SweepState<u32>, operations: impl IntoIterator<Item = Update>) -> (u32, Vec<Span<u32>>) {
    for (slot, range) in operations {
        sweep.set(slot, range);
    }
    let mut last = 0;
    let snapshot = sweep.snapshot(&mut last);
    let (copies, views) = snapshot.counts();
    let mut refreshes = Vec::with_capacity(copies);
    snapshot.for_each(|span| refreshes.push(span.clone()));
    assert_eq!(refreshes.len(), copies);
    (views, refreshes)
}

fn ordered(sweep: (u32, Vec<Span<u32>>)) -> (u32, Vec<(usize, u64, u64)>) {
    let mut spans: Vec<_> = sweep.1.iter().map(|(copy, low, high)| (copy_key(copy), *low, *high)).collect();
    spans.sort_unstable();
    (sweep.0, spans)
}

fn oracle(slots: &BTreeMap<u32, Span<u32>>) -> (u32, Vec<(usize, u64, u64)>) {
    let mut joined = BTreeMap::new();
    for (copy, low, high) in slots.values() {
        let span = joined.entry(copy_key(copy)).or_insert((*low, *high));
        (span.0, span.1) = (span.0.min(*low), span.1.max(*high));
    }
    (slots.len() as u32, joined.into_iter().map(|(key, (low, high))| (key, low, high)).collect())
}

#[test]
fn index_turns_preserve_changed_revisited_and_absent_slots() {
    let a = Arc::new(1);
    let b = Arc::new(2);
    let mut sweep = SweepState::new(false);
    let mut expected = BTreeMap::new();
    for slot in 0..130u32 {
        let span = (if slot % 3 == 0 { b.clone() } else { a.clone() }, u64::from(slot), u64::from(slot + 30));
        sweep.set(slot, Some(span.clone()));
        expected.insert(slot, span);
    }
    for indexed in [true, false, true, false] {
        let part = if indexed { 0 } else { 7 };
        sweep.forget_part(part);
        expected.retain(|slot, _| slot % PARTS as u32 != part);
        let new = (b.clone(), 2048, 4096);
        sweep.set(part, Some(new.clone()));
        expected.insert(part, new);
        sweep.change_backend(indexed);
        assert_eq!(ordered(pass(&mut sweep, std::iter::empty())), oracle(&expected));
    }
}

#[test]
fn indexed_sweep_matches_all_slots_during_rotations_and_recovery() {
    let copies: Vec<_> = (0..32).map(Arc::new).collect();
    let mut sweeps = [SweepState::new(false), SweepState::new(true)];
    let mut slots: BTreeMap<u32, Span<u32>> = BTreeMap::new();
    let mut state = 142u64;
    let mut random = |n: usize| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((state >> 32) as usize) % n
    };
    for frame in 0..192 {
        if frame % 53 == 0 {
            slots.clear();
            for sweep in &mut sweeps {
                sweep.clear();
            }
        }
        let part = frame % PARTS;
        let rotations = if frame % 7 == 0 { 2 } else { 1 };
        for _ in 0..rotations {
            slots.retain(|&slot, _| slot as usize % PARTS != part);
            for sweep in &mut sweeps {
                sweep.forget_part(part as u32);
            }
            for turn in 0..160 {
                let slot = if turn < 100 { (random(120) * PARTS + part) as u32 } else { random(9000) as u32 };
                let range = match random(5) {
                    0 => None,
                    1 => slots.get(&slot).cloned(),
                    2 => slots.get(&slot).map(|(copy, low, high)| (copy.clone(), low.saturating_sub(2), high + 1)),
                    _ => {
                        let low = random(140) as u64;
                        Some((copies[random(copies.len())].clone(), low, low + random(500) as u64))
                    }
                };
                match &range {
                    Some(range) => {
                        slots.insert(slot, range.clone());
                    }
                    None => {
                        slots.remove(&slot);
                    }
                }
                for sweep in &mut sweeps {
                    sweep.set(slot, range.clone());
                }
            }
        }
        let expected = oracle(&slots);
        assert_eq!(ordered(pass(&mut sweeps[0], std::iter::empty())), expected, "legacy mismatch at frame {frame}");
        assert_eq!(ordered(pass(&mut sweeps[1], std::iter::empty())), expected, "indexed mismatch at frame {frame}");
        assert_eq!(
            sweeps[0].slots_where(|c| **c % 5 == 0),
            sweeps[1].slots_where(|c| **c % 5 == 0),
            "slots_where mismatch at frame {frame}"
        );
    }
}

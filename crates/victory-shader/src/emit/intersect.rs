//! The console's ray-tracing node test, `image_bvh_intersect_ray` and
//! `image_bvh64_intersect_ray`, as inline DXIL: the host has no instruction
//! that tests one ray against one node of the title's own structures.
//!
//! [`crate::bvh`] says what the instruction computes. The code made here
//! does its float operations in a fixed order (DXIL float operations carry
//! no fast-math flags, so the host may not reorder or fuse them).
//!
//! The title's nodes are in title memory, named by address: they are read
//! through the host's copies of title memory ([`Lower::memory`]), one look
//! in its directory per node (two for a 128-byte box node).
//!
//! Shape of the code, under the instruction's lane guard:
//!
//! ```text
//! kind = pointer & 7
//! box (4, 5):  4 child pointers; 24 box floats (kind 5) or 24 halves widened (kind 4);
//!              four slab tests; the sorting network
//! triangle (0-3): the id dword, three vertices at the bytes it names; the watertight test
//! other (6, 7): a triangle miss
//! ```
//!
//! Each lane reads only the dwords its node's kind needs: 28 for a 32-bit
//! box node, 16 for a 16-bit one, 10 for a triangle.

use super::{Attr, Bin, Fields, Inst, Lower, Operand, Reg, Term, V, Why, flags, pred};
use crate::bvh;
use crate::resource::BvhNodes;

/// Where the instruction's node is.
#[derive(Clone, Copy)]
enum NodeAt {
    /// At this byte of a raw buffer of the host.
    Buffer { handle: V, byte: V },
    /// In title memory: the raw view of the host copy holding the node's
    /// first 64 bytes and the node's byte in it ([`Lower::memory`]),
    /// and the node's address, for the second half of a 128-byte node.
    Memory { handle: V, byte: V, low: V, high: V },
}

/// The ray operands, as floats.
struct Ray {
    extent: V,
    origin: [V; 3],
    direction: [V; 3],
    inverse: [V; 3],
}

impl<'a> Lower<'a> {
    /// `image_bvh_intersect_ray` and `image_bvh64_intersect_ray`.
    pub(super) fn bvh(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Image {
            data,
            addr,
            rsrc,
            dmask,
            a16,
            d16,
            tfe,
            lwe,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        if *a16 || *d16 || *tfe || *lwe || *dmask != 0xf {
            return Err("a ray-tracing node test with 16-bit operands or a partial result");
        }
        let wide = inst.name() == "image_bvh64_intersect_ray";
        // Operand VGPRs in order: the node pointer (two dwords in the
        // 64-bit form), the ray's extent, origin, direction and inverse
        // direction.
        let mut regs = Vec::new();
        for a in addr {
            if let Operand::Vector { reg, dwords } = *a {
                regs.extend((0..dwords).map(|k| reg + k));
            }
        }
        if regs.len() != if wide { 12 } else { 11 } {
            return Err("a ray-tracing node test's operands");
        }
        let Operand::Vector { reg: dst, .. } = *data else {
            return Err("a ray-tracing node test's result");
        };
        let site = (b, i);
        let nodes = self
            .x
            .res
            .bvh
            .iter()
            .find(|n| n.0 == site)
            .map(|n| n.1)
            .ok_or("an untracked ray-tracing structure")?;
        let (sort, barycentrics) = match nodes {
            BvhNodes::Resource => (true, true),
            BvhNodes::Memory { word1, word3 } => (
                word1 & bvh::BOX_SORT != 0,
                word3 & bvh::RETURN_BARYCENTRICS != 0,
            ),
        };
        if !barycentrics {
            // Mode 0 returns a triangle id and a hit status in the last two
            // dwords; no program of the title asks for it.
            return Err("a ray-tracing structure that returns triangle ids");
        }
        let guard = self.guard(b, i)?;
        let mut x = Vec::with_capacity(regs.len());
        for &r in &regs {
            let v = inst.read(Reg::V(r)).ok_or("an unread operand")?;
            x.push(self.i32_of(v)?);
        }
        let pointer = x[0];
        let pointer_high = wide.then(|| x[1]);
        let f: Vec<V> = x[1 + usize::from(wide)..]
            .iter()
            .map(|&v| self.as_float(v))
            .collect();
        let ray = Ray {
            extent: f[0],
            origin: [f[1], f[2], f[3]],
            direction: [f[4], f[5], f[6]],
            inverse: [f[7], f[8], f[9]],
        };
        enum PendingAt {
            Buffer { handle: V, byte: V },
            Memory { low: V, high: V },
        }
        let c = self.cur;
        let pending = match nodes {
            BvhNodes::Resource => {
                let src = self
                    .descriptors
                    .get(&(site, false))
                    .copied()
                    .ok_or("an untracked ray-tracing structure")?;
                let handle = self.handle(site, src, false, (11, 0))?;
                // (pointer >> 3) << 6 from the buffer's start.
                let (kind_bits, k3) = (self.s.m.i32(!7), self.s.m.i32(3));
                let byte = self.s.m.bin(c, Bin::And, pointer, kind_bits);
                let byte = self.s.m.bin(c, Bin::Shl, byte, k3);
                // Plus the bytes the host's raw view begins early by, as
                // every raw read through a view from a table or the heap
                // (`shader.rs` `SLOT_SHIFTS`).
                let byte = match self.view_shift(src)? {
                    Some(shift) => self.shifted(byte, shift),
                    None => byte,
                };
                PendingAt::Buffer { handle, byte }
            }
            BvhNodes::Memory { .. } => {
                let Operand::Scalar { code, .. } = *rsrc else {
                    return Err("a ray-tracing structure descriptor not in SGPRs");
                };
                let mut words = [pointer; 2];
                for (k, w) in words.iter_mut().enumerate() {
                    let v = inst
                        .read(Reg::S(code + k as u8))
                        .ok_or("an unread operand")?;
                    *w = self.i32_of(v)?;
                }
                let (low, high) = self.bvh_address(words[0], words[1], pointer, pointer_high);
                // Defer `self.memory(low, high, None)` until after rejecting
                // sentinel/miss kinds 6 and 7 (including `bvh::NONE`).
                PendingAt::Memory { low, high }
            }
        };
        let zero = self.s.m.i32(0);
        let gate = self.begin_guarded(guard);
        let head = self.cur;
        let (k4, k6, k7) = (self.s.m.i32(4), self.s.m.i32(6), self.s.m.i32(7));
        let kind = self.s.m.bin(head, Bin::And, pointer, k7);
        let pair = self.s.m.bin(head, Bin::And, pointer, k6);
        let is_box = self.s.m.cmp(head, pred::EQ, pair, k4);
        let is_triangle = self.s.m.cmp(head, pred::IULT, kind, k4);
        let valid_kind = self.s.m.bin(head, Bin::Or, is_box, is_triangle);
        let (lookup_block, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(head, Term::CondBr(valid_kind, lookup_block, join));
        self.cur = lookup_block;
        let at = match pending {
            PendingAt::Buffer { handle, byte } => NodeAt::Buffer { handle, byte },
            PendingAt::Memory { low, high } => {
                // One look for the node's copy, only for active lanes with kind < 6.
                let (handle, byte) = self.memory(low, high, None);
                NodeAt::Memory { handle, byte, low, high }
            }
        };
        let dispatch = self.cur;
        let (box_block, triangle_block) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(dispatch, Term::CondBr(is_box, box_block, triangle_block));
        self.cur = box_block;
        let boxes = self.bvh_boxes(at, kind, &ray, sort);
        let box_end = self.cur;
        self.s.m.terminate(box_end, Term::Br(join));
        self.cur = triangle_block;
        let triangle = self.bvh_triangle(at, kind, &ray);
        let triangle_end = self.cur;
        self.s.m.terminate(triangle_end, Term::Br(join));
        self.cur = join;
        // Kinds 6 and 7 (an instance, a procedural primitive): not known
        // what the console returns; the title's programs do not read it.
        let other = bvh::MISS.map(|f| self.s.m.i32(f.to_bits()));
        let i32t = self.s.t.i32;
        let mut results = Vec::with_capacity(4);
        for k in 0..4 {
            let phi = self.s.m.phi(join, i32t);
            self.s.m.set_phi(
                phi,
                vec![
                    (boxes[k], box_end),
                    (triangle[k], triangle_end),
                    (other[k], head),
                ],
            );
            results.push((phi, zero));
        }
        let results = self.end_guarded(gate, &results);
        for (k, &r) in results.iter().enumerate() {
            self.write(inst, Reg::V(dst + k as u8), r, guard);
        }
        Ok(())
    }

    /// `count` dwords of the node from its byte `base` + `offset` (`base`
    /// computed, `offset` fixed; none of the node's bytes past 127), read
    /// four at a time. Bytes from 64 on end in another block
    /// ([`Lower::memory`]): `self.cur` is where they are.
    fn bvh_node_words(&mut self, at: NodeAt, base: Option<V>, offset: u32, count: u32) -> Vec<V> {
        let (undef, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
        // The second half of a 128-byte node may lie in the next 64 KiB
        // page, which may be in another copy: its own look, made once.
        let mut second = None;
        let mut out = Vec::with_capacity(count as usize);
        for start in (0..count).step_by(4) {
            let n = (count - start).min(4);
            let node_byte = offset + 4 * start;
            let (handle, mut byte) = match at {
                NodeAt::Buffer { handle, byte } => (handle, byte),
                NodeAt::Memory { handle, byte, .. } if node_byte < 64 => (handle, byte),
                NodeAt::Memory { low, high, .. } => *second.get_or_insert_with(|| {
                    let (low, high) = self.address_plus(low, high, 64);
                    // Every lane in this block runs the instruction.
                    let (handle, byte) = self.memory(low, high, None);
                    let k64 = self.s.m.i32(64);
                    (handle, self.s.m.bin(self.cur, Bin::Sub, byte, k64))
                }),
            };
            let c = self.cur;
            if let Some(b) = base {
                byte = self.s.m.bin(c, Bin::Add, byte, b);
            }
            let k = self.s.m.i32(node_byte);
            let byte = self.s.m.bin(c, Bin::Add, byte, k);
            let mask = self.s.m.i8((1u8 << n) - 1);
            let r = self.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                139,
                &[handle, byte, undef, mask, align],
            );
            for k in 0..n {
                let f = self.s.m.extract(c, r, k);
                out.push(self.as_int(f));
            }
        }
        out
    }

    /// The node's title address: the descriptor's
    /// base (dword 0 and the low byte of dword 1, in 256-byte units) plus
    /// `(pointer >> 3) << 6`.
    fn bvh_address(&mut self, word0: V, word1: V, pointer: V, pointer_high: Option<V>) -> (V, V) {
        let c = self.cur;
        let i64t = self.s.m.int(64);
        let (zero, byte) = (self.s.m.i32(0), self.s.m.i32(0xff));
        let base_high = self.s.m.bin(c, Bin::And, word1, byte);
        let base = self.join64(word0, base_high);
        let k8 = self.s.m.int_const(i64t, 8);
        let base = self.s.m.bin(c, Bin::Shl, base, k8);
        let p = self.join64(pointer, pointer_high.unwrap_or(zero));
        let (k3, k6) = (self.s.m.int_const(i64t, 3), self.s.m.int_const(i64t, 6));
        let p = self.s.m.bin(c, Bin::LShr, p, k3);
        let p = self.s.m.bin(c, Bin::Shl, p, k6);
        let a = self.s.m.bin(c, Bin::Add, base, p);
        self.s.flags |= flags::INT64;
        self.split64(a)
    }

    /// The box test: four result dwords, the child pointers of the boxes the
    /// ray enters before its extent ([`bvh::NONE`] for the others), nearest
    /// entry first when `sort`, in child order otherwise; a box whose
    /// minimum x is NaN is switched off. Starts in the current block and
    /// leaves `self.cur` at the block it ends in.
    fn bvh_boxes(&mut self, at: NodeAt, kind: V, ray: &Ray, sort: bool) -> [V; 4] {
        // Load bytes 0..63 once before branching on `kind == 5` (BOX32):
        // bytes 0..15 hold the four child pointers and bytes 16..63 hold either
        // all 24 16-bit box halves (BOX16) or the first 12 32-bit box floats (BOX32).
        let low_words = self.bvh_node_words(at, None, 0, 16);
        let children = &low_words[0..4];
        let low_bounds = &low_words[4..16];
        let head = self.cur;
        let k5 = self.s.m.i32(5);
        let wide = self.s.m.cmp(head, pred::EQ, kind, k5);
        let (wide_block, half_block) = (self.s.m.new_block(), self.s.m.new_block());
        let join = self.s.m.new_block();
        self.s
            .m
            .terminate(head, Term::CondBr(wide, wide_block, half_block));
        // 32-bit floats: first 12 dwords already in `low_bounds`, remaining 12
        // dwords from byte 64..111.
        self.cur = wide_block;
        let k16 = self.s.m.i32(16);
        let hi_words = match at {
            NodeAt::Buffer { .. } => self.bvh_node_words(at, None, 64, 12),
            NodeAt::Memory { handle, byte, low, .. } => {
                // 99.9% of 64-byte-aligned 128-byte BOX32 nodes stay within the
                // same 64 KiB page (`(low & 0xFFFF) < 0xFFC0`): reuse the first
                // half's `(handle, byte)` and skip the second directory lookup.
                let c = self.cur;
                let page_mask = self.s.m.i32(0xffff);
                let page_off = self.s.m.bin(c, Bin::And, low, page_mask);
                let boundary = self.s.m.i32(0xffc0);
                let crosses = self.s.m.cmp(c, pred::IUGE, page_off, boundary);
                let (same_blk, cross_blk, hi_join) =
                    (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
                self.s.m.terminate(c, Term::CondBr(crosses, cross_blk, same_blk));
                self.cur = same_blk;
                let same_words = self.bvh_node_words(NodeAt::Buffer { handle, byte }, None, 64, 12);
                self.s.m.terminate(same_blk, Term::Br(hi_join));
                self.cur = cross_blk;
                let cross_words = self.bvh_node_words(at, None, 64, 12);
                let cross_end = self.cur;
                self.s.m.terminate(cross_end, Term::Br(hi_join));
                self.cur = hi_join;
                let i32t = self.s.t.i32;
                (0..12)
                    .map(|idx| {
                        let phi = self.s.m.phi(hi_join, i32t);
                        self.s
                            .m
                            .set_phi(phi, vec![(same_words[idx], same_blk), (cross_words[idx], cross_end)]);
                        phi
                    })
                    .collect()
            }
        };
        let floats: Vec<V> = low_bounds
            .iter()
            .chain(&hi_words)
            .map(|&w| self.as_float(w))
            .collect();
        // The second half's look ends in a block of its own.
        let wide_end = self.cur;
        self.s.m.terminate(wide_end, Term::Br(join));
        // 16-bit floats: 24 halves in the 12 dwords already loaded in `low_bounds`,
        // the low half of a dword first.
        self.cur = half_block;
        let f32t = self.s.t.f32;
        let mut halves = Vec::with_capacity(24);
        for n in 0..24 {
            let mut h = low_bounds[n / 2];
            if n % 2 == 1 {
                h = self.s.m.bin(half_block, Bin::LShr, h, k16);
            }
            // The conversion reads the low 16 bits.
            halves.push(self.s.op(
                half_block,
                "legacyF16ToF32",
                Attr::ReadNone,
                f32t,
                131,
                &[h],
            ));
        }
        self.s.m.terminate(half_block, Term::Br(join));
        self.cur = join;
        let mut coords = Vec::with_capacity(24);
        for n in 0..24 {
            let phi = self.s.m.phi(join, f32t);
            self.s
                .m
                .set_phi(phi, vec![(floats[n], wide_end), (halves[n], half_block)]);
            coords.push(phi);
        }
        // The inverse direction held finite: an infinite inverse (a
        // direction component of 0) would turn an origin exactly on a box's
        // face into a NaN. (Maximum then minimum: a NaN becomes the lower
        // bound, where a clamp would keep it.)
        let (most, least) = (
            self.s.m.f32(f32::MAX.to_bits()),
            self.s.m.f32((-f32::MAX).to_bits()),
        );
        let inverse = ray.inverse.map(|x| {
            let x = self.binary(35, x, least);
            self.binary(36, x, most)
        });
        let c = join;
        let (none, magnitude, fzero) = (
            self.s.m.i32(bvh::NONE),
            self.s.m.i32(0x7fff_ffff),
            self.s.m.f32(0),
        );
        let mut ids = [none; 4];
        let mut keys = [none; 4];
        for n in 0..4 {
            let bx = &coords[6 * n..6 * n + 6];
            let (mut near, mut far) = ([fzero; 3], [fzero; 3]);
            for a in 0..3 {
                let low = self.s.m.bin(c, Bin::Sub, bx[a], ray.origin[a]);
                let low = self.s.m.bin(c, Bin::Mul, low, inverse[a]);
                let high = self.s.m.bin(c, Bin::Sub, bx[3 + a], ray.origin[a]);
                let high = self.s.m.bin(c, Bin::Mul, high, inverse[a]);
                near[a] = self.binary(36, low, high);
                far[a] = self.binary(35, low, high);
            }
            let enter = self.binary(35, near[0], near[1]);
            let enter = self.binary(35, enter, near[2]);
            let leave = self.binary(36, far[0], far[1]);
            let leave = self.binary(36, leave, far[2]);
            // Clamp enter >= 0.0: an ordered hit then has a nonnegative entry
            // whose magnitude bits (`bits & 0x7FFF_FFFF`) sort identically to
            // float order via unsigned integer compare (`IULT`), with `0xFFFF_FFFF`
            // on miss sorting strictly after every hit.
            let from = self.binary(35, enter, fzero);
            // Ordered compares: a NaN anywhere is a miss.
            let through = self.s.m.cmp(c, pred::OGE, leave, from);
            let before = self.s.m.cmp(c, pred::OLT, enter, ray.extent);
            let off = self.is_nan_f32(bx[0]);
            let on = self.s.m.bool(true);
            let on = self.s.m.bin(c, Bin::Xor, off, on);
            let hit = self.s.m.bin(c, Bin::And, through, before);
            let hit = self.s.m.bin(c, Bin::And, hit, on);
            ids[n] = self.s.m.select(c, hit, children[n], none);
            let enter_bits = self.as_int(from);
            let enter_key = self.s.m.bin(c, Bin::And, enter_bits, magnitude);
            keys[n] = self.s.m.select(c, hit, enter_key, none);
        }
        if sort {
            for (a, b) in [(0, 1), (2, 3), (0, 2), (1, 3), (1, 2)] {
                let swap = self.s.m.cmp(c, pred::IULT, keys[b], keys[a]);
                let (ka, kb) = (keys[a], keys[b]);
                keys[a] = self.s.m.select(c, swap, kb, ka);
                keys[b] = self.s.m.select(c, swap, ka, kb);
                let (ia, ib) = (ids[a], ids[b]);
                ids[a] = self.s.m.select(c, swap, ib, ia);
                ids[b] = self.s.m.select(c, swap, ia, ib);
            }
        }
        ids
    }

    /// The triangle test: four result dwords, made in the current block: the
    /// hit distance's numerator, the denominator, and the numerators of the
    /// weights I and J; [`bvh::MISS`] otherwise. Watertight: the vertices
    /// are sheared so the ray runs along its largest axis, and the signs of
    /// the three edge functions decide, so a ray between two triangles that
    /// share an edge cannot miss both. Any NaN misses, and so does a
    /// triangle seen edge-on.
    fn bvh_triangle(&mut self, at: NodeAt, kind: V, ray: &Ray) -> [V; 4] {
        let c = self.cur;
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        // Fetch all 64 bytes (five 3-float vertices in dwords 0..15 plus the
        // triangle id word in dword 15) as four aligned 16-byte loads on cycle 0,
        // eliminating pointer-chasing stalls behind the id load and unaligned
        // 12-byte vertex loads.
        let words = self.bvh_node_words(at, None, 0, 16);
        let id = words[15];
        let (k0, k1, k2, k3) = (k(self, 0), k(self, 1), k(self, 2), k(self, 3));
        let shift = self.s.m.bin(c, Bin::Shl, kind, k3);
        let id = self.s.m.bin(c, Bin::LShr, id, shift);
        let i = self.s.m.bin(c, Bin::And, id, k3);
        let j = self.s.m.bin(c, Bin::LShr, id, k2);
        let j = self.s.m.bin(c, Bin::And, j, k3);
        let first = self.s.m.bin(c, Bin::Sub, k3, i);
        let first = self.s.m.bin(c, Bin::Sub, first, j);
        let first = self.s.m.bin(c, Bin::And, first, k3);
        // Select the three corner vertices for `kind` in `TRIANGLE_VERTICES`
        // (`[[0,1,2], [1,3,2], [2,3,4], [2,4,0]]`) as raw i32 words before
        // converting to float so unused vertex slots never touch FP ALU.
        let kind0 = self.s.m.cmp(c, pred::EQ, kind, k0);
        let kind1 = self.s.m.cmp(c, pred::EQ, kind, k1);
        let kind2 = self.s.m.cmp(c, pred::EQ, kind, k2);
        let kind3 = self.s.m.cmp(c, pred::EQ, kind, k3);
        let mut corners = [[k0; 3]; 3];
        for a in 0..3 {
            let v = |vi: usize| words[vi * 3 + a];
            // Corner 0: [0, 1, 2, 2]
            let c0 = self.s.m.select(c, kind1, v(1), v(2));
            corners[0][a] = self.s.m.select(c, kind0, v(0), c0);
            // Corner 1: [1, 3, 3, 4]
            let c1 = self.s.m.select(c, kind3, v(4), v(3));
            corners[1][a] = self.s.m.select(c, kind0, v(1), c1);
            // Corner 2: [2, 2, 4, 0]
            let c2 = self.s.m.select(c, kind2, v(4), v(2));
            corners[2][a] = self.s.m.select(c, kind3, v(0), c2);
        }
        let mut p = Vec::with_capacity(3);
        for n in [first, i, j] {
            let is0 = self.s.m.cmp(c, pred::EQ, n, k0);
            let is1 = self.s.m.cmp(c, pred::EQ, n, k1);
            let r: [V; 3] = std::array::from_fn(|a| {
                let w = self.s.m.select(c, is1, corners[1][a], corners[2][a]);
                let w = self.s.m.select(c, is0, corners[0][a], w);
                let f = self.as_float(w);
                self.s.m.bin(c, Bin::Sub, f, ray.origin[a])
            });
            p.push(r);
        }
        // The ray's largest axis z, and x and y after it in an order that
        // keeps the winding.
        let fzero = self.s.m.f32(0);
        let size = ray.direction.map(|d| self.unary(6, d));
        let xy = self.s.m.cmp(c, pred::OGE, size[0], size[1]);
        let xz = self.s.m.cmp(c, pred::OGE, size[0], size[2]);
        let yz = self.s.m.cmp(c, pred::OGE, size[1], size[2]);
        let z0 = self.s.m.bin(c, Bin::And, xy, xz);
        let on = self.s.m.bool(true);
        let not_xy = self.s.m.bin(c, Bin::Xor, xy, on);
        let z1 = self.s.m.bin(c, Bin::And, not_xy, yz);
        // Component (kz + n) % 3 of `q`.
        let pick = |l: &mut Self, q: [V; 3], n: usize| {
            let rest = l.s.m.select(c, z1, q[(1 + n) % 3], q[(2 + n) % 3]);
            l.s.m.select(c, z0, q[n % 3], rest)
        };
        let dz = pick(self, ray.direction, 0);
        let backwards = self.s.m.cmp(c, pred::OLT, dz, fzero);
        // (x, y, z) of `q`: the two after the largest axis, swapped for a
        // ray that runs backwards along it.
        let axes = |l: &mut Self, q: [V; 3]| {
            let (x, y) = (pick(l, q, 1), pick(l, q, 2));
            [
                l.s.m.select(c, backwards, y, x),
                l.s.m.select(c, backwards, x, y),
                pick(l, q, 0),
            ]
        };
        let d = axes(self, ray.direction);
        let sz = pick(self, ray.inverse, 0);
        let sx = self.s.m.bin(c, Bin::Mul, d[0], sz);
        let sy = self.s.m.bin(c, Bin::Mul, d[1], sz);
        let mut sheared = Vec::with_capacity(3);
        for r in p {
            let r = axes(self, r);
            let x = self.s.m.bin(c, Bin::Mul, sx, r[2]);
            let x = self.s.m.bin(c, Bin::Sub, r[0], x);
            let y = self.s.m.bin(c, Bin::Mul, sy, r[2]);
            let y = self.s.m.bin(c, Bin::Sub, r[1], y);
            let z = self.s.m.bin(c, Bin::Mul, sz, r[2]);
            sheared.push((x, y, z));
        }
        let [(ax, ay, az), (bx, by, bz), (cx, cy, cz)] = sheared[..] else {
            unreachable!()
        };
        // p * q - r * s.
        let cross = |l: &mut Self, p: V, q: V, r: V, s: V| {
            let a = l.s.m.bin(c, Bin::Mul, p, q);
            let b = l.s.m.bin(c, Bin::Mul, r, s);
            l.s.m.bin(c, Bin::Sub, a, b)
        };
        let u = cross(self, cx, by, cy, bx);
        let v = cross(self, ax, cy, ay, cx);
        let w = cross(self, bx, ay, by, ax);
        let any = |l: &mut Self, p: u8| {
            let a = l.s.m.cmp(c, p, u, fzero);
            let b = l.s.m.cmp(c, p, v, fzero);
            let d = l.s.m.cmp(c, p, w, fzero);
            let a = l.s.m.bin(c, Bin::Or, a, b);
            l.s.m.bin(c, Bin::Or, a, d)
        };
        let behind = any(self, pred::OLT);
        let before = any(self, pred::OGT);
        let outside = self.s.m.bin(c, Bin::And, behind, before);
        let inside = self.s.m.bin(c, Bin::Xor, outside, on);
        let det = self.s.m.bin(c, Bin::Add, v, w);
        let det = self.s.m.bin(c, Bin::Add, u, det);
        let t = self.s.m.bin(c, Bin::Mul, u, az);
        let t2 = self.s.m.bin(c, Bin::Mul, v, bz);
        let t = self.s.m.bin(c, Bin::Add, t, t2);
        let t2 = self.s.m.bin(c, Bin::Mul, w, cz);
        let t = self.s.m.bin(c, Bin::Add, t, t2);
        // The distance is not negative: the numerator has the
        // denominator's sign (or is 0). Ordered compares: a denominator
        // of 0 or a NaN is a miss.
        let front = self.s.m.cmp(c, pred::OGT, det, fzero);
        let front_ahead = self.s.m.cmp(c, pred::OGE, t, fzero);
        let front = self.s.m.bin(c, Bin::And, front, front_ahead);
        let back = self.s.m.cmp(c, pred::OLT, det, fzero);
        let back_ahead = self.s.m.cmp(c, pred::OLE, t, fzero);
        let back = self.s.m.bin(c, Bin::And, back, back_ahead);
        let ahead = self.s.m.bin(c, Bin::Or, front, back);
        let hit = self.s.m.bin(c, Bin::And, inside, ahead);
        let miss = bvh::MISS.map(|f| self.s.m.f32(f.to_bits()));
        let out = [t, det, v, w];
        std::array::from_fn(|n| {
            let f = self.s.m.select(c, hit, out[n], miss[n]);
            self.as_int(f)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_triangle_corner_offsets_match_vertex_map_times_12() {
        let tables: [u32; 3] = std::array::from_fn(|corner| {
            (0..4).fold(0u32, |t, kd| {
                t | ((12 * bvh::TRIANGLE_VERTICES[kd][corner]) << (8 * kd))
            })
        });
        for kind in 0..4u32 {
            let vmap = bvh::vertex_map(kind);
            let shift = kind << 3;
            for corner in 0..3usize {
                let expected = ((vmap >> (4 * corner)) & 0xf) * 12;
                let actual = (tables[corner] >> shift) & 0xff;
                assert_eq!(actual, expected, "kind={kind}, corner={corner}");
            }
        }
    }

    #[test]
    fn clamped_nonnegative_enter_keys_sort_in_exact_float_order() {
        let samples = [-5.0f32, -0.0, 0.0, 1e-6, 0.5, 1.0, 12.5, f32::MAX, f32::INFINITY];
        let to_key = |enter: f32| -> u32 {
            let clamped = enter.max(0.0);
            clamped.to_bits() & 0x7fff_ffff
        };
        for w in samples.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(
                to_key(a) <= to_key(b),
                "expected key({a}) <= key({b}): {:#x} vs {:#x}",
                to_key(a),
                to_key(b)
            );
            assert!(to_key(a) < bvh::NONE, "hit key must sort before NONE");
        }
        assert_eq!(to_key(-0.0), 0);
        assert_eq!(to_key(0.0), 0);
        assert!(to_key(f32::INFINITY) < bvh::NONE);
    }
}


// c4183d3cbee28e8e, compute: CS_ProjDecalResolve_Vectorized. One group per tile of 8 x 8 pixels in the
// list of tiles the classification left (table 1 +0xa0, a word a tile; b96880482a17f632 wrote it): for
// each pixel the triangle the visibility texture (table 1 +0x60) names is rebuilt from its object's
// index and vertex buffers, its position, normal and a vertex value (the "alpha" below) interpolated at
// the pixel's barycentrics, and the projected decals of the pixel's decal mask (128 bits, in the view's
// record at table 0 +0x500, ANDed with the tile's mask at table 1 +0x80) are applied one by one, lowest
// first: a decal whose box holds the position is projected onto its two axes, its textures sampled
// there (a colour, two masks, a normal map and three single channels, through a material record at
// table 0 +0x300), and colour, normal and four other values are blended into the pixel's. After the
// loop the blended normal is turned by the rotation from the visibility normal to the G-buffer normal,
// and the results are blended into six G-buffer targets (table 1 +0xc0 .. +0x160, read and written in
// place). What each value is (colour, normal, roughness, ...) is inferred from how the code uses it;
// the arithmetic and the addresses are the console's.
//
// Written by hand from the console code (its disassembly; offsets below are the console program's), for
// host waves of any width and any mapping of threads to waves; the translation's DXIL
// was the cross-check. The interface is the
// translation's (README "The one rule"): user data b0 space0, 12 dwords (4: table 0, 5: table 1, 8:
// Other(260), the first group of this part of the dispatch); t252 and t253 space1; the immediate
// sampler s0 (the console's words 0x92, 0x00c00000, 0x14500000, 0 at every sample); views from the
// heap typed as the translation's handles, at the slots it reads, with its clamps. t255 (strides) is in
// the interface and not read.
//
// Lanes and pixels: thread t is console lane t (one wave of 64 on the console). Its pixel is x0 + (t & 1)
// + 2 ((t >> 2) & 3), y0 + ((t >> 1) & 1) + 2 ((t >> 4) & 3) (0x74-0xb4): lanes 4k .. 4k+3 are a 2 x 2
// quad, 4k the top left, 4k+1 right of it, 4k+2 below it.
//
// What the console's one wave shares, and what is left of it here:
// - 0x5c-0x70: the tile's word, read by the first lane; -1 ends the group. Every thread reads the same
//   word and leaves on its own: no barrier.
// - 0xbc-0xd4: a wave with no pixel inside the target ends. Thread 0's pixel is the tile's lowest x and
//   y, so that is "thread 0 is outside", which every thread computes: no barrier.
// - Every other s_cbranch_execz ends the program when no lane is left: here each thread leaves its own
//   work, with no effect on the others (it still meets the barriers below).
// - The waterfall loops (v_readfirstlane_b32 / s_cbranch_execnz) serve one descriptor per pass to the
//   lanes that share it: here each thread reads through its own descriptor (NonUniformResourceIndex).
// - 0x1c30-0x1c78, each round of the decal loop: the tile-wide test "every lane is on the same decal".
//   s80 (0x398) is the number of pixels inside the target; the round takes the first lane still in the
//   loop (s_ff1), reads its 32 w + b (word w of the mask, b its lowest set bit, or -1 when the word is
//   spent: v36 before the view's first decal is added, so two lanes of different views can match) and
//   counts the lanes in the loop that hold the same; equal to s80 makes s[66:67] = exec ("uniform"),
//   else s[70:71] = exec. A lane's sequence of 32 w + b over the rounds is a function of its own four
//   mask words (each round a lane takes one bit or, its word spent, moves to the next word; four moves
//   end it), so the test is "every pixel inside the target is in the loop and its sequence has, at
//   this round, the element lane 0's has" (all inside lanes in the loop makes lane 0, always inside,
//   the first). Here: one barrier (A) publishes lane 0's mask words; each thread walks its own sequence
//   beside lane 0's and ANDs a bit per round (1: same element) into five group words (rounds 0-131: 128
//   bits and 4 word moves at most); a thread inside the target not in the loop ANDs zeros, one outside
//   ANDs nothing. A second barrier (B) and the five words say, per round, whether the round is
//   "uniform". No barrier in the loop.
// - 0x1eb4-0x1f44 (in the loop): ds_swizzle of the pixel's position v16-v18 from quad lanes 0, 1, 2:
//   the console makes position + (lane 1 - lane 0) and position + (lane 2 - lane 0), for the decal's
//   tangent frame. The position is fixed before the loop: it is published at barrier A and the two
//   points made once per thread.
// - 0x27d8-0x28b4 (in the loop): ds_swizzle of v7-v9 (the view vector the depth gives, 0x358) from quad
//   lanes 0, 1, 2, the same way: published at barrier A, the two differences made once.
// - The seven samples of a decal's textures (0x20a8 .. 0x2b08): image_sample (the hardware's coarse
//   derivatives over the quad: lane 1 - lane 0, lane 2 - lane 0) when the round is uniform,
//   image_sample_l at level 0 when it is not (the level is `uniform ? -1 : 0`, and that path is taken
//   only when the round is not uniform). Here SampleGrad, with each quad lane's coordinate computed by
//   this thread: the coordinate is a function of the lane's position (published at barrier A) and the
//   decal's projection (its record, view and material), which this thread has.
// - 0x2e9c-0x2fa8 (after the loop): ds_swizzle of the turned normal (v16, v17, v9), a result of the
//   pixel's whole decal loop, from quad lanes 0, 1, 2, for its variance. No thread can make another's:
//   each publishes its three values and a third barrier (C) is the exchange.
// So: three barriers, none in a loop; group memory: positions, view vectors and turned normals of the
// 64 lanes with a word of flags each, lane 0's mask words, the five round words.
//
// Where the console's value is not defined, and what is taken here:
// - A ds_swizzle or a derivative from a quad lane that is not active reads that lane's register. A lane
//   that has computed the value (the position from 0x1534 on, the view vector from 0x358 on, the turned
//   normal after the loop) gives it here whether or not it is in this round's decal; a lane that never
//   computed it (outside the target, no object in the visibility texel, a failed record test) has a
//   register that holds something else: here the reading thread's own value is used in its place.
//   Not verified on the console: whether ds_swizzle returns zero for an inactive source lane (as the
//   ISA states for ds_permute) rather than its register.
// - The implicit derivatives of a uniform round: the console's neighbour coordinates are what each lane
//   holds in the sample's registers. For a lane on this decal that passed the box test (0x1e78) that is
//   the coordinate it computed, as here. For a lane that failed it, v59 and v79 hold 0 (0x1d30) and the
//   other coordinate registers stale values; here the coordinate is computed at that lane's position for
//   this decal. A lane on the same 32 w + b of another view or decal part (another object) computes its
//   own projection on the console; here this thread's projection is used.
//   A uniform round can also hold a lane that is moving words (its 32 w - 1 equal to another lane's
//   bit 31 of word w - 1): its coordinate registers are stale on the console; here its position is
//   projected like any other.
//
// Arithmetic as the console does it: v_mul_legacy_f32 is mul_legacy (0 times anything is 0),
// v_fma_f32 / v_fmac_f32 / v_fma_mix_f32 is mad, v_mad_legacy_f32 is mul_legacy then an add, the clamp
// modifier is saturate, v_rcp_f32 is 1 / x, v_rsq_f32 rsqrt, v_log_f32 log2, v_exp_f32 exp2, v_cvt_* the
// HLSL conversions; every float value is precise. Strides (12, 48, 8, 1472, 420, 32, 416, 60 bytes) are
// the console's, as the translation takes them from the program's resource list. The clamps are the
// translation's for this host's view heap of 1,000,000 slots.
//
// Kept as the console has it: the vertex value at 0x15a8-0x18a4 is read three times at the triangle's
// first vertex (v19; the second and third indices were consumed by the normals), so it is that vertex's
// value times the sum of the barycentrics.
//
// Not reproduced, as in the translation: the console buffer views' bound on an element index (idxen
// against num_records; here a raw view's size bounds the bytes); v_rcp_f32, v_rsq_f32, v_sqrt_f32,
// v_log_f32, v_exp_f32 and the float-to-int conversions are the host's, which may differ from the
// console's in the last bits and out of range; the host's sampler computes its level from the
// gradients its own way.
//
// Names are from what the console code does with each value; what the title calls them is not known.

cbuffer UserData : register(b0, space0) { uint4 ud[3]; };

// The lists of host view slots view tables are read through (README "Descriptors").
ByteAddressBuffer table_lists : register(t252, space1);
// The bytes (0, 4, 8 or 12) by which the raw view at each host view heap slot begins before the
// console's view (victory_shader::emit::SLOT_SHIFTS): added to every byte offset through a view from
// the heap, except where the sum passes 2^32, as the translation does.
ByteAddressBuffer view_shifts : register(t253, space1);
// The console's immediate sampler (s[0:3] = 0x92, 0x00c00000, 0x14500000, 0 at every sample).
SamplerState decal_sampler : register(s0, space0);

static const uint NULL_SLOT = 999999u;        // the heap's null slot
static const uint TITLE_SLOTS_END = 606782u;  // the null slot that ends the title's slots
static const uint HEAP_VIEW_SLOT = 606783u;   // the raw view of the title's graphics heap
static const uint MAX_BYTE = 2147483584u;     // the translation's bound on a raw byte offset
static const uint MAX_ELEMENT = 134217727u;   // the translation's bound on a typed element index

// The view slot of the descriptor at byte `b` of a table (`table` its user-data dword).
uint table_entry(uint table, uint b) { return table_lists.Load(min(((table + b) >> 5u) << 2u, MAX_BYTE)); }
uint table_slot(uint table, uint b) { return min(table_entry(table, b), NULL_SLOT); }
// The view slot of the descriptor the console loads from the resource heap at byte `b` (s[6:7] + b).
uint heap_slot(uint b) { return min(min(b >> 5u, TITLE_SLOTS_END), NULL_SLOT); }

uint shifted(uint slot, uint off) { uint s = view_shifts.Load(min(slot, 2097151u) * 4u); uint b = off + s; return b < s ? off : b; }
uint at(uint slot, uint off) { return min(shifted(slot, off), MAX_BYTE); }
uint slot_shift(uint slot) { return view_shifts.Load(min(slot, 2097151u) * 4u); }
uint at_s(uint off, uint s) { uint b = off + s; return min(b < s ? off : b, MAX_BYTE); }

ByteAddressBuffer srv(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
ByteAddressBuffer srv_nu(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[NonUniformResourceIndex(i)]; return r; }
RWByteAddressBuffer uav(uint i) { RWByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
Buffer<float4> typed_nu(uint i) { Buffer<float4> r = ResourceDescriptorHeap[NonUniformResourceIndex(i)]; return r; }
Texture2D<float4> tex(uint i) { Texture2D<float4> r = ResourceDescriptorHeap[i]; return r; }
Texture2D<float4> tex_nu(uint i) { Texture2D<float4> r = ResourceDescriptorHeap[NonUniformResourceIndex(i)]; return r; }
RWTexture2D<float4> rwtex(uint i) { RWTexture2D<float4> r = ResourceDescriptorHeap[i]; return r; }

// A table's constant view, by its dword of the table's list (t252): with the top bit set its constants
// lie in the heap view at the offset in its low bits times 16; otherwise the dword is the slot of a raw
// view that begins at them. Row `row` of them (16 bytes).
uint4 table_cbv(uint e, uint row)
{
    bool placed = (e >> 31u) != 0u;
    ByteAddressBuffer b = ResourceDescriptorHeap[min(placed ? HEAP_VIEW_SLOT : e, NULL_SLOT)];
    return b.Load4((placed ? (e << 4u) : 0u) + (row << 4u));
}

// A dword of a buffer view the console reads with s_buffer_load (a raw view here).
float cb_float(uint slot, uint off) { return asfloat(srv(slot).Load(at(slot, off))); }

float mul_legacy(float a, float b) { float p = a * b; return (a == 0.0f || b == 0.0f) ? 0.0f : p; }
float safe_rsqrt(float l) { float r = (l > 0.0f && isfinite(l)) ? rsqrt(l) : 0.0f; return isfinite(r) ? r : 0.0f; }
float safe_sqrt(float x) { return (x > 0.0f && isfinite(x)) ? sqrt(x) : 0.0f; }
float f16lo(uint w) { return f16tof32(w & 0xffffu); }
float f16hi(uint w) { return f16tof32(w >> 16u); }
float ubyte(uint w, uint k) { return float((w >> (8u * k)) & 0xffu); }   // v_cvt_f32_ubyte<k>

static const float K255 = asfloat(0x3b808081u);   // 1 / 255
static const float K4095 = asfloat(0x3a000801u);  // 2 / 4095

// ---------------------------------------------------------------------------------------------------
// The triangle (as in b96880482a17f632, whose console code is the same here: 0x384-0x764 and the vertex
// fetches 0x768-0x1530).

// The three vertex indices of triangle `tri` of the object whose index descriptor is `w0`.
uint3 triangle_indices(uint w0, uint tri)
{
    uint s = heap_slot(w0 << 5u);
    if (int(w0) >= 0) {
        // 0x3c0-0x49c: a typed index buffer, three entries a triangle.
        Buffer<float4> ib = typed_nu(s);
        uint i = 3u * tri; // v_mul_u32_u24; tri < 2^19
        return uint3(asuint(ib.Load(min(i, MAX_ELEMENT)).x), asuint(ib.Load(min(i + 1u, MAX_ELEMENT)).x),
                     asuint(ib.Load(min(i + 2u, MAX_ELEMENT)).x));
    }
    // 0x4a0-0x764: a packed buffer: a header, a dword per triangle (its group and three 7-bit offsets),
    // per group a base, and 16-bit indices.
    ByteAddressBuffer b = srv_nu(s);
    uint sh = slot_shift(s);
    uint2 h0 = b.Load2(at_s(0u, sh));
    uint hdr = ((h0.x << 4u) & 0x1ffff0u) | 12u;
    uint e = b.Load(at_s(hdr + (tri << 2u), sh));
    uint2 h1 = b.Load2(at_s(((e >> 17u) & 0x7ff0u) + 12u, sh));
    uint base = hdr + (h0.y << 2u) + ((((h1.x << 2u) & 0x10000u) | (h1.y & 0xffffu)) << 1u);
    uint3 off = base + uint3((e << 1u) & 0xfeu, (e >> 6u) & 0xfeu, (e >> 13u) & 0xfeu);
    uint3 idx;
    [unroll] for (uint k = 0u; k < 3u; k++) {
        uint w = b.Load(at_s(off[k] & 0x7ffffffcu, sh));
        idx[k] = ((off[k] >> 1u) & 1u) == 1u ? (w >> 16u) : (w & 0xffffu);
    }
    return idx;
}

// The vertex layout of the object whose vertex descriptor is `w1`: words at bytes 0 (positions), 4 (the
// vertex value) and 8 (normals), each a format in bits 0-4, a stride ((w >> 3) & 60) and an offset
// ((w >> 7) & 0x1fffffc); for quantised positions a base (96), an axis order (108) and a scale (112).
struct Vertices
{
    uint slot;
    uint sh;
    uint pos_word, val_word, nrm_word;
    float3 qbase; uint qorder; float3 qscale;
};

uint vertex_offset(uint w, uint i) { return ((w >> 3u) & 60u) * i + ((w >> 7u) & 0x1fffffcu); }

// 0x798-0x9cc (vertex 0; 0xc7c-0xe84, 0x10e4-0x12dc the others): format 3, three floats; format 2, 64 bits
// quantised (24, 24, 16), each a mad of the base and scale, the axes ordered by `qorder`, then reversed;
// any other format, zero.
float3 vertex_position(Vertices v, uint i)
{
    uint fmt = v.pos_word & 31u;
    uint off = vertex_offset(v.pos_word, i);
    ByteAddressBuffer b = srv_nu(v.slot);
    if (fmt == 3u) return asfloat(b.Load3(at_s(off, v.sh)));
    if (fmt != 2u) return float3(0.0f, 0.0f, 0.0f);
    uint2 r = b.Load2(at_s(off, v.sh));
    float x = mad(float(r.x >> 8u), v.qscale.x, v.qbase.x);
    float y = mad(float((r.x & 0xffu) | ((r.y & 0xffffu) << 8u)), v.qscale.y, v.qbase.y); // v_perm_b32 0x0c060500
    float z = mad(float(r.y >> 16u), v.qscale.z, v.qbase.z);
    float3 p = float3(x, y, z);
    if (v.qorder == 1u) p = float3(x, z, y);
    else if (v.qorder != 0u) p = float3(z, y, x);
    return p.zyx;
}

// Octahedral decode of x, y in [-1, 1], normalised (0xa98-0xb20 and the like).
float3 octahedral(float x, float y)
{
    float z = (1.0f - abs(x)) - abs(y);
    float t = saturate(-z);
    float y2 = ((0.0f <= y) ? -t : t) + y;
    float x2 = ((0.0f <= x) ? -t : t) + x;
    float l = mad(z, z, mad(x2, x2, mul_legacy(y2, y2)));
    float r = safe_rsqrt(l);
    float3 n = float3(mul_legacy(x2, r), mul_legacy(y2, r), mul_legacy(r, z));
    return n;
}

// 0x9d0-0xc78 (vertex 0; 0xe88-0x10e0, 0x12e0-0x1530 the others): format 1, octahedral from 10:10 bits (the
// dword negative) or 8:8; format 7, three 10-bit signed-normalised; any other format, zero.
float3 vertex_normal(Vertices v, uint i)
{
    uint fmt = v.nrm_word & 31u;
    if (fmt != 1u && fmt != 7u) return float3(0.0f, 0.0f, 0.0f);
    uint n = srv_nu(v.slot).Load(at_s(vertex_offset(v.nrm_word, i), v.sh));
    const float k10 = asfloat(0x3b002008u); // 2 / 1023
    const float k8 = asfloat(0x3c008081u);  // 2 / 255
    if (fmt == 7u) {
        float3 r = float3(mad(k10, float(n & 0x3ffu), -1.0f), mad(k10, float((n >> 10u) & 0x3ffu), -1.0f),
                                  mad(k10, float((n >> 20u) & 0x3ffu), -1.0f));
        return r;
    }
    if (int(n) < 0)
        return octahedral(mad(k10, float(n & 0x3ffu), -1.0f), mad(k10, float((n >> 10u) & 0x3ffu), -1.0f));
    return octahedral(mad(k8, float(n & 0xffu), -1.0f), mad(k8, float((n >> 8u) & 0xffu), -1.0f));
}

// 0x15a8-0x1894: the vertex value: format 6, byte 3 / 255; format 4, the float 12 bytes on; else zero.
float vertex_value(Vertices v, uint i)
{
    uint fmt = v.val_word & 31u;
    uint off = vertex_offset(v.val_word, i);
    if (fmt == 6u) return mul_legacy(K255, float(srv_nu(v.slot).Load(at_s(off, v.sh)) >> 24u));
    if (fmt == 4u) return asfloat(srv_nu(v.slot).Load(at_s(off + 12u, v.sh)));
    return 0.0f;
}

// ---------------------------------------------------------------------------------------------------
// Group memory.

static const uint HAS_POS = 1u;   // the lane computed its position (0x1534)
static const uint HAS_VIEW = 2u;  // the lane computed its view vector (0x358)
static const uint LIVE = 4u;      // the lane enters the decal loop (passed 0x18a8)

groupshared float3 lane_pos[64];    // v16, v17, v18 (read inside apply_decal for quad UVs)
groupshared uint lane_flags[64];
groupshared uint lane0_mask[4];     // lane 0's mask words (tile & view)
groupshared uint uniform_round[5];  // bit r: round r is uniform (0x1c6c-0x1c78)

float3 quad_pos(uint j, float3 own) { return (lane_flags[j] & HAS_POS) != 0u ? lane_pos[j] : own; }

uint word_of(uint4 m, uint w) { return w == 3u ? m.w : w == 2u ? m.z : w == 1u ? m.y : m.x; }

// ---------------------------------------------------------------------------------------------------
// The decal loop.

// The descriptors of table 0 the loop reads. Group-uniform.
struct Bindings
{
    uint views;   // table 0 +0x500: 1472 bytes a view
    uint decals;  // table 0 +0x220: 420 bytes a decal
    uint mats;    // table 0 +0x300: 32 bytes a material
    uint boxes;   // table 0 +0x760: texture, texel (decal, view) the decal's packed position
    uint views_sh, decals_sh, mats_sh;
};

// What the loop reads of the pixel, made before it.
struct Pixel
{
    float3 pos;        // v16, v17, v18
    float3 pdx, pdy;   // 0x1f30-0x1f44: pos + (quad lane 1 - lane 0), pos + (lane 2 - lane 0)
    float3 qdx, qdy;   // 0x287c-0x28b4: the view vector's lane 1 - lane 0 and lane 2 - lane 0
    float3 nv;         // v3, v4, v2: the visibility texel's normal
    float3 ng;         // v61, v62, v63: the interpolated normal, normalised
    float3 rc;         // v58, v57, v56: 1 / the record's three floats
    float3 dc;         // v66, v65, v64: the colour less rc
    float3 view_origin;
    float3 view_cell;
    float onepart;     // v31: 1 unless the decal part is 1
    uint view;         // v5
    uint part_off;     // v45: 0x5c times the decal part
    uint mask_off;     // v6: 0xc0 + 4 times the mask set
    uint quad;         // the thread's quad lane 0
};

// What the loop blends (0x2c60-0x2cb8).
struct Blend
{
    float3 col;   // v12, v13, v14
    float k67;    // v67
    float a20;    // v20
    float a11;    // v11
    float k42;    // v42
    float m33;    // v33
    float3 n;     // v27, v28, v32
    float k30;    // v30
};

// The decal's projection (0x1f58-0x2018): origin O, axes A and B, scales R.z and R.w.
struct Projection { float3 o, a, b; float rz, rw; };

// The decal coordinates u, v (clamped) at a point (0x1f9c-0x2018).
float2 project(Projection m, float3 p)
{
    float rx = p.x - m.o.x, ry = p.y - m.o.y, rz = p.z - m.o.z;
    float da = mad(m.a.z, rz, mad(m.a.x, rx, mul_legacy(m.a.y, ry)));
    float db = mad(m.b.z, -rz, -mad(m.b.x, rx, mul_legacy(m.b.y, ry)));
    float2 uv = float2(saturate(mul_legacy(da, m.rz)), saturate(mul_legacy(m.rw, db)));
    return uv;
}

// A texture coordinate from u, v: (scale.x (u + offset.x), scale.y (v + offset.y)).
float2 coord(float2 uv, float2 off, float2 scale)
{
    float2 c = float2(mul_legacy(scale.x, uv.x + off.x), mul_legacy(scale.y, uv.y + off.y));
    return c;
}

// The quad's u, v of a uniform round: at quad lanes 0, 1, 2.
struct QuadUV { float2 l0, l1, l2; };

// A sample of a decal texture (descriptor word `w`, the console's heap byte w << 5): with the quad's
// coarse derivatives in a uniform round, at level 0 in another.
float4 decal_sample(uint w, float2 uv, float2 off, float2 scale, bool one_decal, QuadUV q)
{
    Texture2D<float4> t = tex_nu(heap_slot(w << 5u));
    float2 c = coord(uv, off, scale);
    [branch] if (one_decal) {
        float2 c0 = coord(q.l0, off, scale);
        float2 gx = coord(q.l1, off, scale) - c0;
        float2 gy = coord(q.l2, off, scale) - c0;
        return t.SampleGrad(decal_sampler, c, gx, gy);
    }
    return t.SampleLevel(decal_sampler, c, 0.0f);
}

// 0x1c9c-0x2cb8: decal `d` at the pixel; blends into `acc` when the decal's box holds the position.
void apply_decal(Bindings g, Pixel p, uint d, bool one_decal, inout Blend acc)
{
    ByteAddressBuffer views = srv(g.views);
    ByteAddressBuffer decals = srv(g.decals);
    ByteAddressBuffer mats = srv(g.mats);
    uint vr = p.view * 1472u, dr = d * 420u, P = p.part_off;

    // 0x1ca0-0x1e78: load only the sphere-cull fields before the box test.
    float d0 = asfloat(decals.Load(at_s(dr, g.decals_sh)));
    float scale = asfloat(decals.Load(at_s(dr + 12u, g.decals_sh)));
    uint wc0x = decals.Load(at_s(dr + 0xc0u + P, g.decals_sh));
    uint box = asuint(tex(g.boxes).Load(int3(int(d0), int(p.view), 0)).x);
    float inv = 1.0f / mad(f16lo(wc0x), scale, 0.0f);           // v_fma_mix_f32, v_rcp_f32
    float by = float((box >> 11u) & 0x3ffu) + 0.5f;
    float bx = float(box >> 21u) + 0.5f;
    float cy = mad(p.view_cell.y, by, p.view_origin.y);         // v100
    float bz = float(box & 0x7ffu) + 0.5f;
    float cx = mad(p.view_cell.x, bx, p.view_origin.x);         // v104
    float cz = mad(p.view_cell.z, bz, p.view_origin.z);         // v101
    float sy = mul_legacy(p.pos.y - cy, inv);
    float sx = mul_legacy(p.pos.x - cx, inv);
    float sz = mul_legacy(p.pos.z - cz, inv);
    float d2 = mad(sz, sz, mad(sx, sx, mul_legacy(sy, sy)));    // v83
    if (!(1.0f > d2)) return;

    // Post-cull loads needed for projection, colour and mask evaluation.
    uint3 mat_w93 = decals.Load3(at_s(dr + 0x90u + P, g.decals_sh)); // mat (+0x90), flags (+0x94), w93 (+0x98)
    uint mat = mat_w93.x;
    bool atlas = (mat_w93.y & 1u) == 0u;
    uint w93 = mat_w93.z;
    uint4 wb08 = decals.Load4(at_s(dr + 0xb0u + P, g.decals_sh));    // wb0 (+0xb0..+0xb4), wb8 (+0xb8..+0xbc)
    uint2 wb0 = wb08.xy;
    uint2 wb8 = wb08.zw;

    // 0x1e8c-0x2058: the projection and u, v.
    float3 A = asfloat(decals.Load3(at_s(dr + 32u, g.decals_sh)));  // v89, v90, v91
    float3 B = asfloat(decals.Load3(at_s(dr + 48u, g.decals_sh)));  // v105, v106, v107
    float4 R = asfloat(decals.Load4(at_s(dr + 0xdcu + P, g.decals_sh)));  // v85 .. v88
    uint mr = mat * 32u;
    uint4 mat1 = mats.Load4(at_s(mr + 16u, g.mats_sh));             // m16, m20, m24, m28
    uint m16 = mat1.x, m20 = mat1.y, m24 = mat1.z, m28 = mat1.w;
    uint m0 = mats.Load(at_s(mr, g.mats_sh));
    float ox_ = mad(R.x, B.x, mad(-R.y, A.x, cx));
    float oy_ = mad(R.x, B.y, mad(-R.y, A.y, cy));
    float oz_ = mad(R.x, B.z, mad(-R.y, A.z, cz));
    Projection pr;
    pr.o = float3(ox_, oy_, oz_); pr.a = A; pr.b = B; pr.rz = R.z; pr.rw = R.w;
    float2 uv = project(pr, p.pos);                            // v99, v100

    QuadUV q;
    q.l0 = uv; q.l1 = uv; q.l2 = uv;
    [branch] if (one_decal) {
        q.l0 = project(pr, quad_pos(p.quad, p.pos));
        q.l1 = project(pr, quad_pos(p.quad + 1u, p.pos));
        q.l2 = project(pr, quad_pos(p.quad + 2u, p.pos));
    }

    // 0x1f4c-0x2178: the colour.
    uint n93 = w93 & 0xffu, n24 = m24 & 31u;
    float2 off1 = float2(float(n93 & ((1u << n24) - 1u)), float(n93 >> n24));   // v85, v86
    float2 sc1 = float2(mul_legacy(K255, ubyte(m24, 2u)), mul_legacy(K255, ubyte(m24, 3u)));  // v79, v110
    float4 t1 = decal_sample(m0, uv, off1, sc1, one_decal, q);   // v88 .. v91

    // 0x2180-0x2450: two masks, from the material's second texture at three places of an atlas.
    uint n28 = m28 & 31u, mask28 = (1u << n28) - 1u;                       // v104, v105 (v_bfm_b32)
    float2 sc2 = float2(mul_legacy(K255, ubyte(m28, 2u)), mul_legacy(K255, ubyte(m28, 3u)));  // v102, v103
    float ma = t1.w;   // v38
    if (atlas) {
        uint b = (w93 >> 8u) & 0xffu;
        ma = decal_sample(m16, uv, float2(float(b & mask28), float(b >> n28)), sc2, one_decal, q).x;
    }
    float h0 = f16lo(wb0.x), h1 = f16hi(wb0.x), h2 = f16lo(wb0.y);
    ma = saturate(mul_legacy((-1.0f + h0) + ma, 1.0f / h0));
    ma = saturate(mul_legacy(ma - h1, 1.0f / (h2 - h1)));
    float mb = 1.0f;   // v80
    float g3 = f16hi(wb8.y);   // v97
    if (0.0f < g3 || g3 < 0.0f) {      // v_cmpx_lg_f32
        uint b2_ = (w93 >> 16u) & 0xffu;
        float t3 = decal_sample(m16, uv, float2(float(b2_ & mask28), float(b2_ >> n28)), sc2, one_decal, q).x;
        float g0 = f16lo(wb8.x), g1 = f16hi(wb8.x), g2 = f16lo(wb8.y);
        mb = saturate(mul_legacy((-1.0f + g0) + t3, 1.0f / g0));
        mb = saturate(mul_legacy(mb - g1, 1.0f / (g2 - g1)));
    }
    float am = mul_legacy(mb, ma);   // v38 from 0x244c
    if (am == 0.0f) return;

    float mc = t1.w;                 // v80 from 0x2450
    if (atlas) {
        uint b = w93 >> 24u;
        mc = decal_sample(m16, uv, float2(float(b & mask28), float(b >> n28)), sc2, one_decal, q).x;
    }

    // Load remaining decal fields only for visible (am > 0) pixels.
    uint3 wa0 = decals.Load3(at_s(dr + 0xa0u + P, g.decals_sh));    // v71, v72, v73
    uint3 wc0_yzw = decals.Load3(at_s(dr + 0xc4u + P, g.decals_sh));// v75, v76, v77
    uint3 wd08 = decals.Load3(at_s(dr + 0xd0u + P, g.decals_sh));   // wd0 (+0xd0..+0xd4), wd8 (+0xd8)
    uint2 wd0 = wd08.xy;
    uint wd8 = wd08.z;
    float f69h = f16hi(wd0.x);                                      // v40
    float f70l = f16lo(wd0.y), f70h = f16hi(wd0.y);                 // v45, v47
    float f75l = f16lo(wc0_yzw.x);                                  // v92
    float f77l = f16lo(wc0_yzw.z), f77h = f16hi(wc0_yzw.z);         // v50, v43
    float d8b1 = mul_legacy(K255, ubyte(wd8, 1u));                  // v54
    float d8b2 = mul_legacy(K255, ubyte(wd8, 2u));                  // v74
    float d8b3 = mul_legacy(K255, ubyte(wd8, 3u));                  // v78
    float d8b0 = mul_legacy(K255, ubyte(wd8, 0u));                  // v52

    // 0x2554-0x25e8.
    float e93 = mad(asfloat(0x3f733333u), f75l, 0.0f);
    float fe = 1.0f;   // v94
    if (f75l > e93) fe = saturate(mul_legacy(f75l - mc, 1.0f / mad(asfloat(0x3d4cccd0u), f75l, 0.0f)));
    uint flags28 = decals.Load(at_s(dr + 28u, g.decals_sh));   // v93
    float fe2 = mad(-fe, f77h, 1.0f);              // v92
    float ww = f77l;                               // v50
    if (((flags28 >> 3u) & 1u) == 1u) ww = mad(asfloat(views.Load(at_s(vr + p.mask_off, g.views_sh))), f77l, 0.0f);

    // 0x25f4-0x27b8: two two-channel textures.
    uint2 m48 = mats.Load2(at_s(mr + 4u, g.mats_sh));
    uint m4 = m48.x, m8 = m48.y;
    float2 t5 = decal_sample(m8, uv, off1, sc1, one_decal, q).xy;
    float s77 = saturate(f16lo(wa0.z) + t5.x);
    float s73 = saturate(f16hi(wa0.z) + t5.y);
    float2 t6 = decal_sample(m4, uv, off1, sc1, one_decal, q).xy;

    // 0x27b8-0x29e8: the decal's normal in the tangent frame.
    float ex_x = p.pdx.x - ox_, ex_y = p.pdx.y - oy_, ex_z = p.pdx.z - oz_;
    float ey_x = p.pdy.x - ox_, ey_y = p.pdy.y - oy_, ey_z = p.pdy.z - oz_;
    float dax = mad(A.z, ex_z, mad(A.x, ex_x, mul_legacy(A.y, ex_y)));   // v108
    float dbx = mad(B.z, ex_z, mad(B.x, ex_x, mul_legacy(B.y, ex_y)));   // v102
    float day = mad(A.z, ey_z, mad(A.x, ey_x, mul_legacy(A.y, ey_y)));   // v90
    float dby = mad(B.z, ey_z, mad(B.x, ey_x, mul_legacy(B.y, ey_y)));   // v106
    float dux = mad(dax, R.z, -uv.x);    // v84
    float dvx = mad(-R.w, dbx, -uv.y);   // v85
    float duy = mad(day, R.z, -uv.x);    // v87
    float dvy = mad(-R.w, dby, -uv.y);   // v86
    float nx = mad(t6.x, 2.0f, -1.0f);   // v94
    float3 E = asfloat(decals.Load3(at_s(dr + 16u, g.decals_sh)));   // v97, v98, v99
    uint w140 = decals.Load(at_s(dr + 140u, g.decals_sh));           // v95
    float r81 = mad(t1.w, f16hi(wb0.y), 0.0f);
    float r83 = d2 + asfloat(0xbf266666u);   // - 0.65
    float ny = mad(t6.y, 2.0f, -1.0f);       // v96
    float r109 = mad(nx, f16lo(wd0.x), 0.0f);
    float r91 = mad(K255, f16lo(wa0.x), 0.0f);
    r81 = mul_legacy(r81, am);
    r83 = saturate(mul_legacy(asfloat(0x4036db6eu), -r83) + 1.0f);   // v_mad_legacy_f32 clamp
    float r110 = mad(-ny, ny, 1.0f);
    float r69 = mad(ny, f16lo(wd0.x), 0.0f);
    float r71 = mad(K255, f16hi(wa0.x), 0.0f);
    r81 = mul_legacy(r81, r83);
    r110 = mad(-nx, nx, r110);
    float r94 = mad(K255, f16lo(wa0.y), 0.0f);
    float xx = p.qdx.x, xy = p.qdx.y, xz = p.qdx.z;   // v83, v104, v96
    float yx = p.qdy.x, yy = p.qdy.y, yz = p.qdy.z;   // v101, v105, v100
    float t103 = mul_legacy(xz, p.nv.z);
    float t106 = mul_legacy(yx, p.nv.x);
    float t107 = mul_legacy(xx, p.nv.y);
    float c83 = mad(xx, p.nv.x, -t103);
    t103 = mul_legacy(xy, p.nv.x);
    float t108 = mul_legacy(yy, p.nv.z);
    float c106 = mad(yz, p.nv.z, -t106);
    float c104 = mad(xy, p.nv.z, -t107);
    float u107 = mul_legacy(c83, duy);
    float u83 = mul_legacy(c83, dvy);
    float t100 = mul_legacy(yz, p.nv.y);
    float c96 = mad(xz, p.nv.y, -t103);
    float u103 = mul_legacy(c104, duy);
    float c101 = mad(yx, p.nv.y, -t108);
    float u104 = mul_legacy(c104, dvy);
    u107 = mad(c106, dux, u107);
    u83 = mad(c106, dvx, u83);
    float c100 = mad(yy, p.nv.x, -t100);
    float u87 = mul_legacy(c96, duy);
    float u86 = mul_legacy(c96, dvy);
    u103 = mad(c101, dux, u103);
    u104 = mad(c101, dvx, u104);
    float l96 = mul_legacy(u83, u83);
    float l101 = mul_legacy(u107, u107);
    u86 = mad(c100, dvx, u86);
    u87 = mad(c100, dux, u87);
    float r102 = max(asfloat(0x38d1b717u), r110);
    l96 = mad(u104, u104, l96);
    l101 = mad(u103, u103, l101);
    float v85 = mul_legacy(u107, r109);
    float v100 = mul_legacy(u103, r109);
    float v84 = sqrt(r102);
    l96 = mad(u86, u86, l96);
    l101 = mad(u87, u87, l101);
    float v102 = mul_legacy(u87, r109);
    float v103 = mul_legacy(r91, t1.x);
    float o91 = mad(s77, f16hi(wc0_yzw.y), 0.0f);
    float v71 = mul_legacy(r71, t1.y);
    float v87 = rsqrt(max(l101, l96));
    v84 = max(asfloat(0x38d1b717u), mul_legacy(v84, am));
    if (isinf(v87)) v87 = 0.0f;   // v_cmp_class_f32 0x204
    float v83 = mul_legacy(v87, u83);
    v85 = mul_legacy(v85, v87);
    float v96 = mul_legacy(v100, v87);
    float v88 = mul_legacy(v87, u104);
    v100 = mul_legacy(v102, v87);
    v85 = mad(r69, v83, v85);
    v83 = mul_legacy(v87, u86);
    v96 = mad(r69, v88, v96);
    float o88 = mad(s73, f16hi(wc0_yzw.y), 0.0f);
    float v73 = mul_legacy(r94, t1.z);
    v85 = mad(v84, p.nv.y, v85);
    v100 = mad(r69, v83, v100);
    v96 = mad(v84, p.nv.x, v96);
    float l69 = mul_legacy(v85, v85);
    v100 = mad(v84, p.nv.z, v100);
    l69 = mad(v96, v96, l69);
    l69 = mad(v100, v100, l69);
    l69 = safe_rsqrt(l69);
    float o86 = mul_legacy(l69, v85);
    float o87 = mul_legacy(l69, v96);
    float o84 = mul_legacy(l69, v100);

    // 0x29f0-0x2a58: the colour and the weights.
    float v77 = mul_legacy(E.y, p.ng.y);
    float fb1 = ubyte(w140, 1u), fb2 = ubyte(w140, 2u), fb0 = ubyte(w140, 0u);
    v77 = mad(E.x, p.ng.x, v77);
    float o90 = mul_legacy(v71, fb1);
    float v54 = mad(-v71, fb1, d8b1);
    float o89 = mul_legacy(v73, fb2);
    float v74 = mad(-v73, fb2, d8b2);
    v77 = saturate(mad(E.z, p.ng.z, v77));
    float o99 = mul_legacy(v103, fb0);
    float v52 = mad(-v103, fb0, d8b0);
    o90 = mad(v54, d8b3, o90);
    float v69 = saturate(v77 + v77);
    o89 = mad(v74, d8b3, o89);
    o99 = mad(v52, d8b3, o99);
    v69 = mul_legacy(r81, v69);
    float o85 = mul_legacy(v69, ww);
    float v50 = mad(v69, f16hi(wc0_yzw.y), 0.0f);

    // 0x2a60-0x2b9c: a single channel and the weights it gives.
    float t7 = decal_sample(m20, uv, off1, sc1, one_decal, q).x;   // v52
    float w54 = mad(f16lo(wc0_yzw.y), f16hi(wa0.y), 0.0f);
    float t7c = 1.0f - t7;
    float w71 = mad(am, f16hi(wc0_yzw.x), 0.0f);
    w54 = mul_legacy(w54, v69);
    float w72 = mul_legacy(t7c, v50);
    float o59 = mad(-w71, fe2, 1.0f);
    float o102 = mul_legacy(w54, t7c);
    float w52 = mad(asfloat(0x3f733333u), f70h, 0.0f);
    float o79 = ((flags28 >> 4u) & 1u) == 1u ? w72 : v50;
    float w50 = 1.0f;
    if (f70h > w52) w50 = saturate(mul_legacy(f70h - mc, 1.0f / mad(asfloat(0x3d4cccd0u), f70h, 0.0f)));

    // 0x2ba4-0x2c44: the colour's weight against the pixel's own colour.
    uint2 w300 = decals.Load2(at_s(dr + 300u, g.decals_sh));
    float z36 = mad(-w50, f77h, 1.0f);
    z36 = mad(-z36, am, 1.0f);
    float z38 = mul_legacy(z36, p.onepart);
    float z36b = f69h - f16hi(w300.x);
    float z43 = f70l - f16lo(w300.y);
    float z40 = mad(z38, z36b, f16hi(w300.x));
    float z36c = mad(z38, z43, f16lo(w300.y));
    if (0.0f < z40) {
        float lg = mad(z38, p.dc.y, p.rc.y);
        float lr = mad(z38, p.dc.x, p.rc.x);
        float lb = mad(z38, p.dc.z, p.rc.z);
        float zr = 1.0f / z40;
        float lum = mul_legacy(asfloat(0x3f372474u), lg);
        lum = mad(asfloat(0x3e59999au), lr, lum);
        lum = saturate(mad(asfloat(0x3d93a92au), lb, lum));
        float z38c = 1.0f - z36c;
        zr = saturate(mul_legacy(zr, lum));
        z36c = mad(zr, z38c, z36c);
        o99 = mul_legacy(z36c, o99);
        o90 = mul_legacy(z36c, o90);
        o89 = mul_legacy(z36c, o89);
    }

    // 0x2c60-0x2cb8: the blend.
    float b36 = o99 - acc.col.x, b38 = o90 - acc.col.y, b40 = o89 - acc.col.z;
    float b43 = 1.0f - o102, b45 = 1.0f - o79;
    float3 col = acc.col;
    col.x = mad(o102, b36, col.x);
    float c36 = o91 - acc.a20;
    col.y = mad(o102, b38, col.y);
    float c38 = o88 - acc.a11;
    col.z = mad(o102, b40, col.z);
    float c40 = o84 - acc.n.x;
    float k67 = mul_legacy(b43, acc.k67);
    float a20 = mad(o79, c36, acc.a20);
    float c36b = o87 - acc.n.y;
    float a11 = mad(o79, c38, acc.a11);
    float c38b = o86 - acc.n.z;
    float c43 = 1.0f - o85;
    float k42 = mul_legacy(b45, acc.k42);
    float m33 = min(acc.m33, o59);
    float b28 = mad(o85, c36b, acc.n.y);
    float b32 = mad(o85, c38b, acc.n.z);
    float b27 = mad(o85, c40, acc.n.x);
    float k30 = mul_legacy(c43, acc.k30);
    acc.col = col; acc.k67 = k67; acc.a20 = a20; acc.a11 = a11; acc.k42 = k42; acc.m33 = m33;
    acc.n = float3(b27, b28, b32); acc.k30 = k30;
}

// ---------------------------------------------------------------------------------------------------

// sRGB to linear (0x18cc-0x1988) and back (0x3130-0x31e8).
float to_linear(float c)
{
    float r;
    if (asfloat(0x3d25aee6u) < c)
        r = exp2(mul_legacy(asfloat(0x4019999au), log2(mul_legacy(asfloat(0x3f72a76fu), c + asfloat(0x3d6147aeu)))));
    else
        r = mul_legacy(asfloat(0x3d9e8391u), c);
    return r;
}
float to_srgb(float c)
{
    float r;
    if (asfloat(0x3b4d2e1cu) < c)
        r = mad(exp2(mul_legacy(asfloat(0x3ed55555u), log2(c))), asfloat(0x3f870a3du), asfloat(0xbd6147aeu));
    else
        r = mul_legacy(asfloat(0x414eb852u), c);
    return r;
}

[numthreads(64, 1, 1)]
void main(uint3 group_id : SV_GroupID, uint t : SV_GroupIndex)
{
    uint table0 = ud[1].x, table1 = ud[1].y;

    // 0x1c-0x70: the tile's word, at the constants' z * w - 1 - group in the list.
    uint cbv = table_entry(table1, 416u);
    uint4 c0 = table_cbv(cbv, 0u);
    uint tiles = table_slot(table1, 160u);
    uint tile = c0.w * c0.z + ~(group_id.x + ud[2].x);
    uint word = uav(tiles).Load(at(tiles, tile * 4u));
    if (word == 0xffffffffu) return;

    // 0x74-0xd4: the pixel; the group ends when no pixel of the tile is inside the target (c0.x, c0.y).
    uint x0 = (word << 3u) & 0x7fff8u, y0 = ((word >> 16u) & 0xffffu) << 3u;
    if (c0.x <= x0 || c0.y <= y0) return;
    uint px = x0 | (t & 1u) | (((t >> 2u) & 3u) << 1u);
    uint py = y0 + (((t >> 1u) & 1u) | (((t >> 4u) & 3u) << 1u));
    bool inside = !(c0.x <= px || c0.y <= py);
    uint2 xy = uint2(px, py);

    uint consts = table_slot(table1, 64u);   // read with s_buffer_load: a raw view

    bool has_view = false, has_pos = false, live = false;
    float3 view_vec = 0.0f;   // v7, v8, v9
    float3 nv = 0.0f;         // v3, v4, v2
    Pixel p = (Pixel)0;
    uint4 masks = 0u;                 // the tile's mask & the view's, per word
    uint first_decal = 0u;            // v26
    float alpha = 0.0f;       // v21
    float4 col = 0.0f;        // v12, v13, v14 (linear), v15
    bool blend_ok = false;            // v19 == 0
    uint nb_pack = 0u;                // packed 24-bit G-buffer normal (decoded only if decal modifies normal)

    if (inside) {
        // 0xd8-0x16c.
        uint tile_mask_slot = table_slot(table1, 128u);
        uint4 tile_mask = uav(tile_mask_slot).Load4(at(tile_mask_slot, tile * 16u));   // v113 .. v116
        uint4 vis = asuint(tex(table_slot(table1, 96u)).Load(int3(px, py, 0)));
        float fx = float(px), fy = float(py);
        ByteAddressBuffer consts_buf = srv(consts);
        uint consts_sh = slot_shift(consts);
        float4 c44_50 = asfloat(consts_buf.Load4(at_s(0x44u, consts_sh))); // s34, s35, s32, s33
        float s32 = c44_50.z, s33 = c44_50.w;
        float ndc_y = mad(-(fy + fy), s33, 1.0f);    // v3 at 0x158
        float ndc_x = mad(fx + fx, s32, -1.0f);      // v16 at 0x160
        if (vis.y != 0u) {
            // 0x174-0x37c.
            bool has_obj = (vis.y & 0xffffu) != 0u;
            float4 c08_14 = asfloat(consts_buf.Load4(at_s(0x08u, consts_sh))); // s8, s9, s10, s11
            float4 c18_24 = asfloat(consts_buf.Load4(at_s(0x18u, consts_sh))); // s12, s13, s14, s15
            float3 c28_30 = asfloat(consts_buf.Load3(at_s(0x28u, consts_sh))); // s20, s21, s22
            float s34 = c44_50.x, s35 = c44_50.y;
            float s8 = c08_14.x, s9 = c08_14.y, s10 = c08_14.z, s11 = c08_14.w;
            float s12 = c18_24.x, s13 = c18_24.y, s14 = c18_24.z, s15 = c18_24.w;
            float s20 = c28_30.x, s21 = c28_30.y, s22 = c28_30.z;
            float gx = s34 * (s32 * (fx + 0.5f)), gy = s35 * (s33 * (fy + 0.5f));   // v_mul_f32
            float depth = tex(table_slot(table0, 2368u)).Load(int3(uint(gx), uint(gy), 0)).x;
            float vx = mad(s20, ndc_x, mad(ndc_y, s21, s22));             // v21
            float vy = mad(s13, ndc_x, mad(ndc_y, s14, s15));             // v22
            float vz = mad(s10, ndc_x, mad(ndc_y, s11, s12));             // v23
            float vs_denom = (s9 + 1.0f) - depth;
            float vs = (vs_denom != 0.0f && isfinite(vs_denom)) ? mul_legacy(s8, 1.0f / vs_denom) : 0.0f;      // v24
            view_vec = float3(mul_legacy(vs, vx), mul_legacy(vs, vy), mul_legacy(vs, vz));
            has_view = all(isfinite(view_vec));

            if (has_obj) {
                uint obj = (vis.y & 0xffffu) - 1u;
                uint inst = vis.y >> 16u;
                uint instances = table_slot(table0, 1376u), objects = table_slot(table0, 3456u);
                uint key_views = table_slot(table0, 960u);
                uint4 c1 = table_cbv(cbv, 1u);
                nv = octahedral(mad(asfloat(0x3c008081u), float(vis.z >> 24u), -1.0f),
                                mad(asfloat(0x3c008081u), float(vis.w >> 24u), -1.0f));
                uint2 inst_28_32 = srv(instances).Load2(at(instances, inst * 48u + 28u));
                uint inst28 = inst_28_32.x;
                uint key = inst_28_32.y & 0xffffu;
                uint3 obj_w = uav(objects).Load3(at(objects, obj * 12u));
                uint w0 = obj_w.x, w1 = obj_w.y, fields = obj_w.z;
                uint mask_set = (fields & c1.x) >> (firstbitlow(c1.x) & 31u);
                uint view = srv(key_views).Load(at(key_views, key * 8u));
                const float k24 = asfloat(0x33800001u);
                float bz = float(vis.z & 0xffffffu), bw = float(vis.w & 0xffffffu);
                float b0 = saturate(mul_legacy(k24, bz));                      // v14
                float b1 = saturate(mul_legacy(k24, bw));                      // v12
                float b2 = saturate(mul_legacy(-bz, k24) + 1.0f) - b1;         // v13
                uint part = (fields & c1.y) >> (firstbitlow(c1.y) & 31u);              // v11

                if (!(key == 0u || view == 0xffffffffu || 63u < mask_set)) {
                    // 0x384-0x1530: the triangle's position at the pixel.
                    uint3 idx = triangle_indices(w0, vis.x & 0x7ffffu);
                    Vertices v;
                    v.slot = heap_slot(w1 << 5u);
                    v.sh = slot_shift(v.slot);
                    ByteAddressBuffer vb = srv_nu(v.slot);
                    uint3 vhdr = vb.Load3(at_s(0u, v.sh));
                    v.pos_word = vhdr.x; v.val_word = vhdr.y; v.nrm_word = vhdr.z;
                    v.qbase = 0.0f; v.qorder = 0u; v.qscale = 0.0f;
                    if ((v.pos_word & 31u) == 2u) {
                        uint4 qw = vb.Load4(at_s(96u, v.sh));
                        v.qbase = asfloat(qw.xyz); v.qorder = qw.w;
                        v.qscale = asfloat(vb.Load3(at_s(112u, v.sh)));
                    }
                    float3 p0 = vertex_position(v, idx.x), p1 = vertex_position(v, idx.y), p2 = vertex_position(v, idx.z);
                    float3 pos;
                    [unroll] for (uint c = 0u; c < 3u; c++) {
                        pos[c] = mad(p2[c], b2, mad(p1[c], b1, mul_legacy(p0[c], b0)));
                    }
                    p.pos = pos;
                    has_pos = true;
                    // 0x1580-0x18a8: the vertex value, at the first vertex three times.
                    float a0 = vertex_value(v, idx.x);
                    alpha = mad(a0, b2, mad(a0, b1, mul_legacy(a0, b0)));

                    if (0.0f < alpha) {
                        live = true;
                        float3 n0 = vertex_normal(v, idx.x), n1 = vertex_normal(v, idx.y), n2 = vertex_normal(v, idx.z);
                        float3 nrm;
                        [unroll] for (uint c = 0u; c < 3u; c++) {
                            nrm[c] = mad(n2[c], b2, mad(n1[c], b1, mul_legacy(n0[c], b0)));
                        }
                        // 0x18b0-0x19fc: the target's colour and the material byte in its w.
                        float4 c = rwtex(table_slot(table1, 352u))[xy];
                        uint m = uint(mul_legacy(asfloat(0x437f0000u), c.w));
                        col = float4(to_linear(c.x), to_linear(c.y), to_linear(c.z), c.w);
                        uint m5 = m & 31u, m28 = m & 28u;
                        uint f19 = 0u;
                        if (!(m28 == 0u || m28 == 4u || m28 == 8u || (m & 15u) == 12u)) {
                            f19 = 0x2000u;
                            if (m5 != 29u) f19 = (m5 - 21u < 2u && 7u < m5 - 13u) ? 0x400u : 0u;
                        }
                        blend_ok = f19 == 0u;

                        // 0x1a00-0x1c24.
                        uint rec20 = table_slot(table0, 32u), rec180 = table_slot(table0, 384u), views = table_slot(table0, 1280u);
                        uint views_sh = slot_shift(views);
                        ByteAddressBuffer views_buf = srv(views);
                        uint vr_init = view * 1472u;
                        p.onepart = part != 1u ? 1.0f : 0.0f;
                        p.part_off = 0x5cu * part;
                        float nl = safe_rsqrt(mad(nrm.z, nrm.z, mad(nrm.x, nrm.x, mul_legacy(nrm.y, nrm.y))));
                        p.ng = float3(mul_legacy(nl, nrm.x), mul_legacy(nl, nrm.y), mul_legacy(nl, nrm.z));
                        uint ri = srv(rec20).Load(at(rec20, (inst28 >> 16u) * 416u + 356u));
                        float4 nb = rwtex(table_slot(table1, 320u))[xy];   // .y, .z, .w (dmask 0xe)
                        float3 rec = asfloat(srv(rec180).Load3(at(rec180, ri * 60u)));
                        uint4 vmask = views_buf.Load4(at_s(vr_init + (mask_set << 4u) + 448u, views_sh));
                        p.view_origin = asfloat(views_buf.Load3(at_s(vr_init + 128u, views_sh)));
                        float3 vext = asfloat(views_buf.Load3(at_s(vr_init + 144u, views_sh)));
                        p.view_cell = float3(mul_legacy(asfloat(0x3a001002u), vext.x),
                                             mul_legacy(asfloat(0x3a802008u), vext.y),
                                             mul_legacy(asfloat(0x3a001002u), vext.z));
                        first_decal = views_buf.Load(at_s(vr_init + 160u, views_sh));
                        uint e6 = uint(mul_legacy(asfloat(0x437f0000u), nb.y));
                        uint e20 = uint(mul_legacy(asfloat(0x437f0000u), nb.z));
                        uint e27 = uint(mul_legacy(asfloat(0x437f0000u), nb.w));
                        nb_pack = (e27 << 16u) | (e20 << 8u) | e6;
                        p.mask_off = (mask_set << 2u) + 0xc0u;
                        float3 rcp_ = float3(1.0f / rec.x, 1.0f / rec.y, 1.0f / rec.z);
                        p.rc = rcp_;
                        float3 dc_ = float3(col.x - rcp_.x, col.y - rcp_.y, col.z - rcp_.z);
                        p.dc = dc_;
                        masks = tile_mask & vmask;
                        p.view = view;
                        p.nv = nv;
                    }
                }
            }
        }
    }

    // Intra-quad wave exchanges (every 2x2 quad lies within 4 contiguous lanes of one wave).
    uint qWave = WaveGetLaneIndex() & ~3u;
    uint my_flags = (has_pos ? HAS_POS : 0u) | (has_view ? HAS_VIEW : 0u) | (live ? LIVE : 0u);
    uint qf0 = WaveReadLaneAt(my_flags, qWave);
    uint qf1 = WaveReadLaneAt(my_flags, qWave + 1u);
    uint qf2 = WaveReadLaneAt(my_flags, qWave + 2u);
    float3 qp0 = WaveReadLaneAt(p.pos, qWave), qp1 = WaveReadLaneAt(p.pos, qWave + 1u), qp2 = WaveReadLaneAt(p.pos, qWave + 2u);
    float3 qv0 = WaveReadLaneAt(view_vec, qWave), qv1 = WaveReadLaneAt(view_vec, qWave + 1u), qv2 = WaveReadLaneAt(view_vec, qWave + 2u);

    // Barrier A: positions for apply_decal quad UVs, flags, lane 0's mask words, and round words.
    lane_pos[t] = p.pos;
    lane_flags[t] = my_flags;
    if (t == 0u) { lane0_mask[0] = masks.x; lane0_mask[1] = masks.y; lane0_mask[2] = masks.z; lane0_mask[3] = masks.w; }
    if (t < 5u) uniform_round[t] = 0xffffffffu;
    GroupMemoryBarrierWithGroupSync();

    p.quad = t & ~3u;
    if (live) {
        // 0x1eb4-0x1f44 and 0x27d8-0x28b4: the quad's lanes 0, 1, 2 (via intra-wave reads, zero LDS).
        float3 q0 = (qf0 & HAS_POS) != 0u ? qp0 : p.pos;
        float3 q1 = (qf1 & HAS_POS) != 0u ? qp1 : p.pos;
        float3 q2 = (qf2 & HAS_POS) != 0u ? qp2 : p.pos;
        float3 pdx = (q1 - q0) + p.pos, pdy = (q2 - q0) + p.pos;
        p.pdx = pdx; p.pdy = pdy;
        float3 w0 = (qf0 & HAS_VIEW) != 0u ? qv0 : view_vec;
        float3 w1 = (qf1 & HAS_VIEW) != 0u ? qv1 : view_vec;
        float3 w2 = (qf2 & HAS_VIEW) != 0u ? qv2 : view_vec;
        float3 qdx = w1 - w0, qdy = w2 - w0;
        p.qdx = qdx; p.qdy = qdy;
    }
    // 0x1c30-0x1c78 for every round: this lane's element against lane 0's (wave-reduced to 1 atomic/wave).
    uint ur0 = 0xffffffffu, ur1 = 0xffffffffu, ur2 = 0xffffffffu, ur3 = 0xffffffffu, ur4 = 0xffffffffu;
    bool l0_live = (lane_flags[0] & LIVE) != 0u;
    uint4 m0 = uint4(lane0_mask[0], lane0_mask[1], lane0_mask[2], lane0_mask[3]);
    bool same_as_l0 = live && l0_live && all(masks == m0);
    if (!WaveActiveAllTrue(!inside || same_as_l0)) {
        if (inside && !same_as_l0) {
            if (live && l0_live) {
                uint bw0 = 0u, bw1 = 0u, bw2 = 0u, bw3 = 0u, bw4 = 0u;
                uint wt = 0u, bt = masks.x, wz = 0u, bz = m0.x;
                [loop] for (uint r = 0u; r < 132u; r++) {
                    if (wt > 3u || wz > 3u) break;
                    if ((wt << 5u) + firstbitlow(bt) == (wz << 5u) + firstbitlow(bz)) {
                        uint bit = 1u << (r & 31u);
                        uint rw = r >> 5u;
                        if (rw == 0u)      bw0 |= bit;
                        else if (rw == 1u) bw1 |= bit;
                        else if (rw == 2u) bw2 |= bit;
                        else if (rw == 3u) bw3 |= bit;
                        else               bw4 |= bit;
                    }
                    if (bt != 0u) bt &= bt - 1u; else { wt++; bt = word_of(masks, wt); }
                    if (bz != 0u) bz &= bz - 1u; else { wz++; bz = word_of(m0, wz); }
                }
                ur0 = bw0; ur1 = bw1; ur2 = bw2; ur3 = bw3; ur4 = bw4;
            } else {
                ur0 = 0u; ur1 = 0u; ur2 = 0u; ur3 = 0u; ur4 = 0u;
            }
        }
    }
    ur0 = WaveActiveBitAnd(ur0); ur1 = WaveActiveBitAnd(ur1);
    ur2 = WaveActiveBitAnd(ur2); ur3 = WaveActiveBitAnd(ur3);
    ur4 = WaveActiveBitAnd(ur4);
    if (WaveIsFirstLane()) {
        InterlockedAnd(uniform_round[0], ur0);
        InterlockedAnd(uniform_round[1], ur1);
        InterlockedAnd(uniform_round[2], ur2);
        InterlockedAnd(uniform_round[3], ur3);
        InterlockedAnd(uniform_round[4], ur4);
    }
    // Barrier B: the round words.
    GroupMemoryBarrierWithGroupSync();

    Blend acc;
    acc.col = col.xyz; acc.k67 = 1.0f; acc.a20 = 0.0f; acc.a11 = 0.0f; acc.k42 = 1.0f; acc.m33 = 1.0f;
    acc.n = 0.0f; acc.k30 = 1.0f;
    float r16 = 0.0f, r17 = 0.0f, r9 = 0.0f;   // the turned normal
    float pv5 = 0.0f, pv6 = 0.0f, pv7 = 0.0f, pv8 = 0.0f;
    if (live) {
        // 0x1c30-0x2cbc: the decal loop; each round takes one bit of the mask, or moves to the next word.
        Bindings g;
        g.views = table_slot(table0, 1280u);
        g.decals = table_slot(table0, 544u);
        g.mats = table_slot(table0, 768u);
        g.boxes = table_slot(table0, 1888u);
        g.views_sh = slot_shift(g.views);
        g.decals_sh = slot_shift(g.decals);
        g.mats_sh = slot_shift(g.mats);
        uint w = 0u, bits = masks.x, r = 0u;
        [loop] while (true) {
            if (bits == 0u) {
                w++; r++;
                if (w > 3u) break;
                bits = word_of(masks, w);
                continue;
            }
            uint b = firstbitlow(bits);
            bits ^= 1u << b;
            bool one_decal = ((uniform_round[r >> 5u] >> (r & 31u)) & 1u) != 0u;
            r++;
            apply_decal(g, p, (w << 5u) + b + first_decal, one_decal, acc);
        }

        // 0x2cc0-0x2e98: the blended normal, turned by the rotation from the visibility normal to the
        // G-buffer normal (scaled by the blend's weight).
        float l23 = mad(acc.n.x, acc.n.x, mad(acc.n.y, acc.n.y, mul_legacy(acc.n.z, acc.n.z)));
        pv5 = mul_legacy(1.0f - acc.k42, alpha);
        pv6 = mul_legacy(1.0f - acc.k30, alpha);
        pv7 = mul_legacy(1.0f - acc.k67, alpha);
        float rot_w = mul_legacy(acc.m33, alpha);
        pv8 = 1.0f - rot_w;
        if (asfloat(0x3727c5acu) < l23) {
            float rl = rsqrt(l23);
            r16 = mul_legacy(rl, acc.n.y); r17 = mul_legacy(rl, acc.n.z); r9 = mul_legacy(rl, acc.n.x);
            float qx_nb = mad(K4095, float(nb_pack & 0xfffu), -1.0f);
            float qy_nb = mad(K4095, float((nb_pack >> 12u) & 0xfffu), -1.0f);
            float qz_nb = (1.0f - abs(qx_nb)) - abs(qy_nb);
            float qt_nb = saturate(-qz_nb);
            float qy2_nb = ((0.0f <= qy_nb) ? -qt_nb : qt_nb) + qy_nb;
            float qx2_nb = ((0.0f <= qx_nb) ? -qt_nb : qt_nb) + qx_nb;
            float ql_nb = safe_rsqrt(mad(qz_nb, qz_nb, mad(qx2_nb, qx2_nb, mul_legacy(qy2_nb, qy2_nb))));
            float nb_y = mul_legacy(qy2_nb, ql_nb);
            float nb_x = mul_legacy(qx2_nb, ql_nb);   // v22
            float nb_zz = mul_legacy(ql_nb, qz_nb);   // v18
            float dd = mad(nv.z, nb_zz, mad(nv.x, nb_x, mul_legacy(nv.y, nb_y)));   // v24
            float q21 = 0.0f, q23 = 0.0f, q25 = 0.0f, q26 = 0.0f;
            if (asfloat(0x38d1b717u) <= abs(-1.0f + dd)) {
                float dp = 1.0f + dd;
                float bx_ = nb_x, by_ = nb_y, bz_ = nb_zz;
                if (asfloat(0x38d1b717u) > abs(dp)) {
                    bool zmax = abs(nv.z) > abs(nv.x) && abs(nv.z) > abs(nv.y);
                    by_ = zmax ? 1.0f : 0.0f; bz_ = zmax ? 0.0f : 1.0f; bx_ = 0.0f;
                }
                float t23 = mul_legacy(by_, nv.z), t24 = mul_legacy(bz_, nv.x), t27 = mul_legacy(bx_, nv.y);
                q21 = -1.0f + dp;
                q25 = mad(bz_, nv.y, -t23);
                q26 = mad(bx_, nv.z, -t24);
                q23 = mad(by_, nv.x, -t27);
            }
            float e2 = mul_legacy(q26, rot_w), e4 = mul_legacy(q25, rot_w), e10 = mad(q21, rot_w, 1.0f), e18 = mul_legacy(q23, rot_w);
            float el = safe_rsqrt(mad(e18, e18, mad(e10, e10, mad(e4, e4, mul_legacy(e2, e2)))));
            float qx = mul_legacy(el, e2), qy = mul_legacy(el, e4), qz = mul_legacy(el, e18), qw = mul_legacy(e10, el);
            float f22 = mul_legacy(qx, r16), f21 = mul_legacy(qy, r9), f23 = mul_legacy(qz, r17);
            float f10 = mad(qy, r17, -f22), f21b = mad(qz, r16, -f21), f22b = mad(qx, r9, -f23);
            f10 = mad(qw, r9, f10); f21b = mad(qw, r17, f21b); f22b = mad(qw, r16, f22b);
            float g3 = mul_legacy(f10, qy), g23 = mul_legacy(f21b, qz);
            g3 = mad(f22b, qz, -g3);
            float g10 = mad(f10, qx, -g23);
            float g2 = mul_legacy(f22b, qx);
            r17 = mad(2.0f, g3, r17);
            r16 = mad(2.0f, g10, r16);
            g2 = mad(f21b, qy, -g2);
            r9 = mad(2.0f, g2, r9);
        }
    }

    // Intra-quad turned normal exchange via wave reads (eliminates Barrier C and 768 B LDS).
    float3 own_turned = float3(r16, r17, r9);
    float3 tl0 = WaveReadLaneAt(own_turned, qWave);
    float3 tl1 = WaveReadLaneAt(own_turned, qWave + 1u);
    float3 tl2 = WaveReadLaneAt(own_turned, qWave + 2u);
    float3 turned_l0 = (qf0 & LIVE) != 0u ? tl0 : own_turned;
    float3 turned_l1 = (qf1 & LIVE) != 0u ? tl1 : own_turned;
    float3 turned_l2 = (qf2 & LIVE) != 0u ? tl2 : own_turned;
    if (!live) return;

    float f8 = blend_ok ? pv8 : 0.0f;
    bool write_col = (acc.a20 != 0.0f) || any(acc.col != col.xyz);
    if (!write_col && pv5 == 0.0f && pv6 == 0.0f && pv7 == 0.0f && f8 == 0.0f) return;

    // 0x2e9c-0x3360: compute and blend only the G-buffer targets whose weights are non-zero.
    uint cb2 = table_slot(table0, 736u);
    uint cb2_sh = slot_shift(cb2);
    ByteAddressBuffer cb2_buf = srv(cb2);

    if (write_col) {
        float keep = saturate(1.0f - acc.a20);
        float out_r = mul_legacy(keep, acc.col.x);
        float out_g = mul_legacy(keep, acc.col.y);
        float out_b = mul_legacy(keep, acc.col.z);
        rwtex(table_slot(table1, 352u))[xy] = float4(to_srgb(out_r), to_srgb(out_g), to_srgb(out_b), col.w);
    }

    if (pv5 != 0.0f) {
        float s4 = asfloat(cb2_buf.Load(at_s(0x620u, cb2_sh)));
        float3 l0 = turned_l0, l1 = turned_l1, l2 = turned_l2;
        float dy17 = l2.y - l0.y, dx17 = l1.y - l0.y, dy16 = l2.x - l0.x, dx16 = l1.x - l0.x;
        float dy9 = l2.z - l0.z, dx9 = l1.z - l0.z;
        float sum_y = mad(dy9, dy9, mad(dy16, dy16, mul_legacy(dy17, dy17)));
        float sum_x = mad(dx9, dx9, mad(dx16, dx16, mul_legacy(dx17, dx17)));
        float rv = mul_legacy(0.15915494f, sum_y + sum_x);
        float u9 = min(asfloat(0x3e3851ecu), mul_legacy(rv, s4 + 1.0f));
        float o11 = saturate(1.0f - (safe_sqrt(u9) + acc.a11));
        RWTexture2D<float4> t140 = rwtex(table_slot(table1, 320u));
        float4 l = t140[xy];
        l.x = mad(o11 - l.x, pv5, l.x);
        t140[xy] = l;
        RWTexture2D<float4> t120 = rwtex(table_slot(table1, 288u));
        l = t120[xy];
        t120[xy] = float4(mad(pv5, -l.x, l.x), mad(pv5, -l.y, l.y), mad(pv5, -l.z, l.z), mul_legacy(l.w, 1.0f - pv5));
    }

    if (pv7 != 0.0f) {
        float2 s23 = asfloat(cb2_buf.Load2(at_s(0x6c0u, cb2_sh)));
        float ds = s23.y - s23.x;
        float f24 = (ds != 0.0f && isfinite(ds)) ? (1.0f / ds) : 0.0f;
        if (!isfinite(f24)) f24 = 0.0f;
        float mx = max(max(acc.col.x, acc.col.y), acc.col.z) - s23.x;
        float r21 = saturate(mul_legacy(isinf(f24) ? abs(f24) : f24, mx));
        const float k0416 = asfloat(0xbd2a64c3u);
        float w22 = mad(k0416, r21, 1.0f);
        float o13 = safe_sqrt(1.0f - safe_sqrt(mad(acc.a20, -mad(k0416, r21, acc.col.x), w22)));
        float o12 = safe_sqrt(1.0f - safe_sqrt(mad(acc.a20, -mad(k0416, r21, acc.col.y), w22)));
        float o9  = safe_sqrt(1.0f - safe_sqrt(mad(-mad(k0416, r21, acc.col.z), acc.a20, w22)));
        RWTexture2D<float4> te0 = rwtex(table_slot(table1, 224u));
        float4 l = te0[xy];
        l.x = mad(o13 - l.x, pv7, l.x); l.y = mad(o12 - l.y, pv7, l.y); l.z = mad(o9 - l.z, pv7, l.z);
        te0[xy] = l;
    }

    if (f8 != 0.0f) {
        RWTexture2D<float4> t100 = rwtex(table_slot(table1, 256u));
        float4 l = t100[xy];
        float s8c = asfloat(cb2_buf.Load(at_s(0x134u, cb2_sh)));
        float y7 = mad(l.x, 2.0f, -1.0f);
        float y9 = mul_legacy(asfloat(0x40384a12u), abs(y7));
        y7 = mul_legacy(y9, y7);
        y9 = 1.0f / mul_legacy(asfloat(0x40384a12u), s8c);
        float y8 = mul_legacy(mul_legacy(s8c, y7), f8);
        y7 = mul_legacy(mad(y7, s8c, -y8), y9);
        y8 = sqrt(abs(y7));
        y7 = asfloat((asuint(y7) & 0x80000000u) | (asuint(y8) & 0x7fffffffu));   // v_bfi_b32
        l.x = saturate(mad(y7, 0.5f, 0.5f));
        t100[xy] = l;
    }

    if (pv6 != 0.0f) {
        float l1sum = (abs(r17) + abs(r16)) + abs(r9);
        float hr = (l1sum > 0.0f && isfinite(l1sum)) ? (1.0f / l1sum) : 0.0f;
        if (!isfinite(hr)) hr = 0.0f;
        float k3 = mul_legacy(r16, hr), k4 = mul_legacy(r17, hr), k10 = saturate(mul_legacy(r9, -hr));
        k3 = mad(r16, hr, (0.0f <= k3) ? k10 : -k10);
        k4 = mad(r17, hr, (0.0f <= k4) ? k10 : -k10);
        uint ex = uint(mad(asfloat(0x44fff000u), k3, asfloat(0x44fff000u)));
        uint ey = uint(mad(asfloat(0x44fff000u), k4, asfloat(0x44fff000u)));
        uint packed = (ey << 12u) | ex;
        uint lo = (((packed >> 8u) & 0xffu) << 8u) | (ex & 0xffu);
        uint hi = (((packed >> 16u) & 0xffu) << 16u) | lo;
        float dx_ = mad(K4095, float(lo & 0xfffu), -1.0f);
        float dy_ = mad(K4095, float((hi >> 12u) & 0xfffu), -1.0f);
        float oz_ = (1.0f - abs(dx_)) - abs(dy_);
        float ot = saturate(-oz_);
        float oy2 = ((0.0f <= dy_) ? -ot : ot) + dy_;
        float ox2 = ((0.0f <= dx_) ? -ot : ot) + dx_;
        float ol = mad(oz_, oz_, mad(ox2, ox2, mul_legacy(oy2, oy2)));
        float orr = safe_rsqrt(ol);
        float h18 = mul_legacy(0.5f, orr);
        float enc_z = mad(mul_legacy(0.5f, oz_), orr, 0.5f);
        float enc_y = mad(h18, oy2, 0.5f);
        float enc_x = mad(h18, ox2, 0.5f);
        RWTexture2D<float4> tc0 = rwtex(table_slot(table1, 192u));
        float4 l = tc0[xy];
        l.w = mul_legacy(l.w, 1.0f - pv6);
        l.x = mad(enc_x - l.x, pv6, l.x); l.y = mad(enc_y - l.y, pv6, l.y); l.z = mad(enc_z - l.z, pv6, l.z);
        tc0[xy] = l;
    }
}

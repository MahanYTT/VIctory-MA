// c07823591d4c66c0, compute (64 x 1 x 1). Offsets are the console program's.
//
// What it does, as its reads and writes show it. A group is one console wave of 64 lanes. It takes (s7 << 1) + (v0
// >> 2): two records a group, lanes with v0 < 4 the first, v0 >= 4 the second, of a buffer of 12-byte records
// (table 1 +0x100, buffer_load_dwordx2 idxen at 0xa4): word 0 a coarse cell (bits 0-13 x, 14-23 y) at which
// single-channel textures of table 1 (+0x20, +0x40, +0x60, +0xa0, +0xc0, +0xe0) are read, word 1 a tile in units
// of 8 pixels. Each lane is a pixel: x = (word1 << 3 & 0x7fff8) | ((v0 & 3) << 1), y = (word1 >> 16 << 3) + v1
// (0x9c-0xfc): a group is two tiles, each 4 lanes wide (every second column of 8) and 8 rows. The output, the
// RWTexture2D of table 1 +0x120, and the texture of table 1 +0x80 are atlases of such tiles: a lane's place is x =
// w ((c - 256) % n) | (v0 & 3) (0x658, 0x23f0), y = 8 ((c - 256) / n) + v1, c the cell's value at +0xc0, n the
// dword at +0x50 and w 8, or 4 where bit 0 of the dword at +0x88 is set (table 0 +0x1640's constants). A lane
// whose cell value at +0xa0 converts to 0 (0x5e0) stores at once (0x670): 6 bits round(63 sqrt(v)) and above them
// 2 bits min(round(k), 3), of its own value v and class k (from the cell's textures, or from the atlas at +0x80
// where c is above 255: 6 bits value, 2 bits class). Every other lane reads its pixel's normal (table 0 +0x1240,
// 12:12 octahedral in three unorm8 channels) and depth (table 0 +0xdc0), and takes eight taps at offsets rotated
// by an angle from a 3 x 3 pattern of nibbles (0x18476352) at its pixel plus the dwords at +0x5fc of table 0
// +0x300's constants. A tap reads the cell textures at its cell, and the atlas at +0x80 where that cell's c is
// above 255; it counts where the relative difference of its depth to the pixel's (with the dwords at +8 of table 1
// +0's constants) is below a bound made from the normal. The lane stores the weighted means of value and class the
// same way (0x242c). The lanes whose cell value at +0xa0 is above 10 and whose class is 0 (0x21b8, 0x21e8, 0x220c)
// blend with in-bounds same-tile-half stride-2 neighbours within 0.25% relative depth via LDS (`xch`, `xch_z`).
//
// Departure from the console code (issue #2806): the shadow-mask atlas byte is the layer's layout,
// round(63 sqrt(v)) << 2 | min(class, 3), where the console's is min(class, 3) << 6 | round(63 sqrt(v)), in every
// store and read of it here; the tiled lighting reads the byte as a plain visibility (byte / 255), which the
// console's layout breaks into blocks.
//
// Structured optimization pass over the decompiled kernel:
// - Radius-0 lanes early-out before loading normals, depth, or running any of the 8 taps (while keeping the
//   single group-wide barrier uniform).
// - Dual-kernel split: Gaussian mode computes 2 `exp2()` calls total (down from 18) with no trig/jitter loads;
//   rotated Poisson mode computes 1 `cos`/`sin` pair with no `exp2()`.
// - Depth rejection runs BEFORE cell/atlas texture loads and 64-bit magic division, using the algebraically
//   equivalent reciprocal-free form `abs(mad(-abs_r0, abs(z_bias - d_tap), 1.0f)) < tol` (eliminating 16 SFU rcp).
// - Center-cell + 1-entry neighbor-cell metadata & atlas-origin cache avoids redundant cell loads & 64-bit divides.
// - Signed floor-div-by-8 (`nx >> 3`, `nx & 7`), vectorized `Load2`/`Load3`, and 5 exact in-bounds bilateral taps.
//
// Departure from the console code: the atlas the lighting reads gets lit_byte of
// the packed byte (shadow_atlas_byte.hlsli).
#include "shadow_atlas_byte.hlsli"

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };

ByteAddressBuffer heap_ByteAddressBuffer(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
RWByteAddressBuffer heap_RWByteAddressBuffer(uint i) { RWByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
Texture2D<float4> heap_Texture2D_float4(uint i) { Texture2D<float4> r = ResourceDescriptorHeap[i]; return r; }
RWTexture2D<float4> heap_RWTexture2D_float4(uint i) { RWTexture2D<float4> r = ResourceDescriptorHeap[i]; return r; }

groupshared uint xch[64];
groupshared float xch_z[64];

float mul_legacy(float a, float b) { return (a == 0.0f || b == 0.0f) ? 0.0f : (a * b); }
float fmax0(float x) { uint u = asuint(x); return ((u & 0x7fffffffu) == 0u) ? 0.0f : max(0.0f, x); }
float fmin_t(float a, float b) { uint o = asuint(a) | asuint(b); return ((o & 0x7fffffffu) == 0u) ? asfloat(o) : min(a, b); }
float fmax_t(float a, float b) { uint o = asuint(a) | asuint(b); return ((o & 0x7fffffffu) == 0u) ? asfloat(asuint(a) & asuint(b)) : max(a, b); }

void atlas_origin(uint c_cell, uint n_cols, uint64_t magic, uint tile_w, out uint ax, out uint ay)
{
    uint idx = c_cell + 4294967040u;
    uint q = uint((uint64_t(idx) * magic) >> 32ull);
    uint rem = idx - (q * n_cols);
    if (n_cols <= rem) { q += 1u; rem -= n_cols; }
    if (n_cols <= rem) { q += 1u; rem -= n_cols; }
    ax = tile_w * rem;
    ay = q << 3u;
}

float unpack_atlas_sample(uint raw, out float cls_out)
{
    uint c = raw & 3u;
    float f = float((raw >> 2u) & 255u);
    float s = (f == 0.0f) ? 0.0f : (0.01587301678955554962158203125f * f);
    cls_out = float(c);
    return s * s;
}

[WaveSize(32)]
[numthreads(64, 1, 1)]
void main(uint3 gid : SV_GroupID, uint lane : SV_GroupIndex)
{
    uint4 u1 = ud[1u];
    uint v0 = lane & 7u;
    uint v1 = (lane >> 3u) & 7u;
    uint sub_x = v0 & 3u;
    uint t0 = u1.x;
    uint t1 = u1.y;

    // Table 1 descriptors used on the fast/common path.
    uint tl_1_32  = table_lists.Load(((t1 + 32u)  >> 5u) << 2u);
    uint tl_1_64  = table_lists.Load(((t1 + 64u)  >> 5u) << 2u);
    uint tl_1_96  = table_lists.Load(((t1 + 96u)  >> 5u) << 2u);
    uint tl_1_128 = table_lists.Load(((t1 + 128u) >> 5u) << 2u);
    uint tl_1_160 = table_lists.Load(((t1 + 160u) >> 5u) << 2u);
    uint tl_1_192 = table_lists.Load(((t1 + 192u) >> 5u) << 2u);
    uint tl_1_224 = table_lists.Load(((t1 + 224u) >> 5u) << 2u);
    uint tl_1_256 = table_lists.Load(((t1 + 256u) >> 5u) << 2u);
    uint tl_1_288 = table_lists.Load(((t1 + 288u) >> 5u) << 2u);

    // Tile record (2 records per group, 12 bytes each).
    uint rec_off = (((gid.x + u1.w) << 1u) + (v0 >> 2u)) * 12u;
    uint rec_shift = ((tl_1_256 >> 31u) != 0u) ? (tl_1_256 << 4u) : view_shifts.Load(min(tl_1_256, 2097151u) << 2u);
    uint rec_sum = rec_off + rec_shift;
    uint rec_byte = min((rec_sum < rec_shift) ? rec_off : rec_sum, 2147483584u) & ~3u;
    uint2 rec = heap_RWByteAddressBuffer(min(tl_1_256, 999999u)).Load2(rec_byte);

    uint cell_x = rec.x & 16383u;
    uint cell_y = (rec.x >> 14u) & 1023u;
    uint px = ((rec.y << 3u) & 524280u) | (sub_x << 1u);
    uint py = ((rec.y >> 16u) << 3u) + v1;

    // Atlas layout constants (table 0 +0x1640).
    uint tl_0_5696 = table_lists.Load(((t0 + 5696u) >> 5u) << 2u);
    bool p5696 = (tl_0_5696 >> 31u) != 0u;
    uint b5696 = p5696 ? (tl_0_5696 << 4u) : 0u;
    ByteAddressBuffer cb5696 = heap_ByteAddressBuffer(min(p5696 ? 606783u : tl_0_5696, 999999u));
    uint n_cols = cb5696.Load(min(b5696 + 80u, 2147483584u) & ~3u);
    uint flags136 = cb5696.Load((min(b5696 + 128u, 2147483584u) & ~3u) + 8u);
    uint tile_w = ((flags136 & 1u) != 0u) ? 4u : 8u;
    float inv_scale = 1.0f / (((flags136 & 1u) != 0u) ? 15.0f : 255.0f);
    float rcp_n = 1.0f / float(n_cols);
    uint m0 = uint((rcp_n == 0.0f) ? 0.0f : (4294966784.0f * rcp_n));
    uint64_t magic = uint64_t(m0 + uint((uint64_t(m0) * uint64_t((-n_cols) * m0)) >> 32ull));

    Texture2D<float4> tex32  = heap_Texture2D_float4(min(tl_1_32,  999999u));
    Texture2D<float4> tex64  = heap_Texture2D_float4(min(tl_1_64,  999999u));
    Texture2D<float4> tex96  = heap_Texture2D_float4(min(tl_1_96,  999999u));
    Texture2D<float4> tex128 = heap_Texture2D_float4(min(tl_1_128, 999999u));
    Texture2D<float4> tex160 = heap_Texture2D_float4(min(tl_1_160, 999999u));
    Texture2D<float4> tex192 = heap_Texture2D_float4(min(tl_1_192, 999999u));
    Texture2D<float4> tex224 = heap_Texture2D_float4(min(tl_1_224, 999999u));
    RWTexture2D<float4> out_tex = heap_RWTexture2D_float4(min(tl_1_288, 999999u));

    uint c_cell = asuint(tex192.Load(int3(cell_x, cell_y, 0)).x);
    uint c96 = asuint(tex96.Load(int3(cell_x, cell_y, 0)).x);
    float radius_f = float(int(asuint(tex160.Load(int3(cell_x, cell_y, 0)).x)));
    uint radius_u = uint(radius_f);

    uint out_ax, out_ay;
    atlas_origin(c_cell, n_cols, magic, tile_w, out_ax, out_ay);
    uint out_x = out_ax | sub_x;
    uint out_y = out_ay + v1;

    bool use_direct = (c96 < 256u) && (((asuint(tex64.Load(int3(cell_x, cell_y, 0)).x) >> 2u) & 1u) != 0u);
    float center_val;
    float center_cls;
    if (use_direct)
    {
        center_val = mul_legacy(float(c96), inv_scale);
        center_cls = float(asuint(tex224.Load(int3(cell_x, cell_y, 0)).x));
    }
    else if (c_cell == 4294967295u)
    {
        center_val = 0.0f;
        center_cls = 0.0f;
    }
    else if (c_cell <= 255u)
    {
        center_val = mul_legacy(float(c_cell), inv_scale);
        center_cls = float(asuint(tex32.Load(int3(cell_x, cell_y, 0)).x));
    }
    else
    {
        uint a = asuint(tex128.Load(int3(out_x, out_y, 0)).x);
        center_val = unpack_atlas_sample(a, center_cls);
    }

    uint filtered_val_u = 0u;
    float final_cls = center_cls;
    float min_cls = 0.0f;
    float z0 = 0.0f;
    bool do_bilat = false;

    if (radius_u == 0u)
    {
        uint q_cls = min(uint(0.5f + center_cls), 3u);
        uint packed = lit_byte((uint(mad(63.0f, sqrt(center_val), 0.5f)) << 2u) | q_cls);
        out_tex[uint2(out_x, out_y)] = asfloat(uint4(packed, packed, packed, packed));
        xch[lane] = 0u;
        xch_z[lane] = 0.0f;
    }
    else
    {
        uint cls_u = uint(center_cls);
        min_cls = float(cls_u);
        do_bilat = (cls_u == 0u) && (10.0f < radius_f);

        // Normal decode + view-space axis foreshortening for anisotropic kernel radii (rx, ry).
        uint tl_0_4672 = table_lists.Load(((t0 + 4672u) >> 5u) << 2u);
        uint tl_1_320  = table_lists.Load(((t1 + 320u)  >> 5u) << 2u);
        float4 n_raw = heap_Texture2D_float4(min(tl_0_4672, 999999u)).Load(int3(px, py, 0));
        uint n_rg = (uint(mul_legacy(255.0f, n_raw.z)) << 8u) | uint(mul_legacy(255.0f, n_raw.y));
        float ox = mad(0.0004884005174972116947174072265625f, float(n_rg & 4095u), -1.0f);
        float oy = mad(0.0004884005174972116947174072265625f, float((((uint(mul_legacy(255.0f, n_raw.w)) << 16u) | n_rg) >> 12u) & 4095u), -1.0f);
        float nz = (1.0f - abs(ox)) - abs(oy);
        float wrap = clamp(-nz, 0.0f, 1.0f);
        float nx = ((0.0f <= ox) ? -wrap : wrap) + ox;
        float ny = ((0.0f <= oy) ? -wrap : wrap) + oy;
        float inv_len = rsqrt(mad(nz, nz, mad(nx, nx, ny * ny)));
        float3 nrm = float3(mul_legacy(nx, inv_len), mul_legacy(ny, inv_len), mul_legacy(inv_len, nz));

        bool p320 = (tl_1_320 >> 31u) != 0u;
        uint b320 = p320 ? (tl_1_320 << 4u) : 0u;
        ByteAddressBuffer cb320 = heap_ByteAddressBuffer(min(p320 ? 606783u : tl_1_320, 999999u));
        float3 row0 = asfloat(cb320.Load3(min(b320 + 128u, 2147483584u) & ~3u));
        float3 row1 = asfloat(cb320.Load3(min(b320 + 144u, 2147483584u) & ~3u));

        float d0 = abs(mad(row0.z, nrm.z, mad(row0.x, nrm.x, mul_legacy(row0.y, nrm.y))));
        float d1 = abs(mad(row1.z, nrm.z, mad(row1.x, nrm.x, mul_legacy(row1.y, nrm.y))));
        float p0 = mad(-mul_legacy(0.0187292993068695068359375f, d0), d0 * d0, mad(0.074261002242565155029296875f, d0 * d0, mad(-0.212114393711090087890625f, d0, 1.570728778839111328125f)));
        float p1 = mad(-mul_legacy(0.0187292993068695068359375f, d1), d1 * d1, mad(0.074261002242565155029296875f, d1 * d1, mad(-0.212114393711090087890625f, d1, 1.570728778839111328125f)));
        float rad_k = mul_legacy(0.636619746685028076171875f, radius_f);
        float s0 = mul_legacy(rad_k, sqrt(1.0f - d0));
        float s1 = mul_legacy(rad_k, sqrt(1.0f - d1));
        float rx = mad(0.25f, mad(p0, -s0, radius_f), mul_legacy(s0, p0));
        float ry = mad(0.25f, mad(p1, -s1, radius_f), mul_legacy(s1, p1));
        float max_r = fmax_t(rx, ry);

        bool use_gauss = (cls_u != 0u) && (max_r <= 3.0f);
        bool use_tap_w = (cls_u > 1u) || use_gauss;

        // Depth setup (single reciprocal for the center pixel; 0 reciprocals across all 8 taps).
        uint tl_0_3520 = table_lists.Load(((t0 + 3520u) >> 5u) << 2u);
        uint tl_1_0    = table_lists.Load((t1 >> 5u) << 2u);
        Texture2D<float4> depth_tex = heap_Texture2D_float4(min(tl_0_3520, 999999u));
        float depth_c = depth_tex.Load(int3(px, py, 0)).x;

        bool p10 = (tl_1_0 >> 31u) != 0u;
        uint b10 = p10 ? (tl_1_0 << 4u) : view_shifts.Load(min(tl_1_0, 2097151u) << 2u);
        ByteAddressBuffer cb10 = heap_ByteAddressBuffer(min(p10 ? 606783u : tl_1_0, 999999u));
        uint off8  = min(((8u + b10) < b10) ? 8u : (8u + b10), 2147483584u) & ~3u;
        uint off12 = min(((12u + b10) < b10) ? 12u : (12u + b10), 2147483584u) & ~3u;
        float z_scale = abs(asfloat(cb10.Load(off8)));
        float z_bias  = asfloat(cb10.Load(off12)) + 1.0f;
        float abs_r0  = abs(1.0f / (z_bias - depth_c));
        z0 = mul_legacy(z_scale, abs_r0);
        float tol_base = mul_legacy(0.000624999986030161380767822265625f, max_r);

        // Precompute center-cell cached values for fast same-cell tap lookups.
        float c_direct_val = use_direct ? mul_legacy(0.0039215688593685626983642578125f, float(c96)) : 0.0f;
        uint lc_x = 0xffffffffu, lc_y = 0xffffffffu;
        bool lc_use_direct = false;
        float lc_direct_val = 0.0f, lc_direct_cls = 0.0f;
        uint lc_c_cell = 0u;
        float lc_flat_val = 0.0f, lc_flat_cls = 0.0f;
        uint lc_ax = 0u, lc_ay = 0u;

        // Dual-kernel branch: Gaussian computes 2 exp2 calls total; Poisson computes 1 cos/sin pair.
        float w_sum;
        float val_acc;
        float cls_acc;
        float ex = 0.0f, ey = 0.0f;
        float gw_x2 = 0.0f, gw_y2 = 0.0f, gw_d1 = 0.0f;
        float cos_a = 1.0f, sin_a = 0.0f;

        if (use_gauss)
        {
            ex = exp2(mul_legacy(-1.082021236419677734375f, rx * rx));
            ey = exp2(mul_legacy(-1.082021236419677734375f, ry * ry));
            float gx0 = fmax0(1.0f - ex);
            float gy0 = fmax0(1.0f - ey);
            w_sum = mul_legacy(gy0, gx0);
            gw_x2 = mul_legacy(gy0, fmax0(0.0497870743274688720703125f - ex));
            gw_y2 = mul_legacy(fmax0(0.0497870743274688720703125f - ey), gx0);
            gw_d1 = mul_legacy(fmax0(0.4723665714263916015625f - ey), fmax0(0.4723665714263916015625f - ex));
        }
        else
        {
            w_sum = 1.0f;
            uint tl_0_768 = table_lists.Load(((t0 + 768u) >> 5u) << 2u);
            bool p768 = (tl_0_768 >> 31u) != 0u;
            uint b768 = p768 ? (tl_0_768 << 4u) : view_shifts.Load(min(tl_0_768, 2097151u) << 2u);
            ByteAddressBuffer cb768 = heap_ByteAddressBuffer(min(p768 ? 606783u : tl_0_768, 999999u));
            uint off_jx = min(((1532u + b768) < b768) ? 1532u : (1532u + b768), 2147483584u) & ~3u;
            uint off_jy = min(((1536u + b768) < b768) ? 1536u : (1536u + b768), 2147483584u) & ~3u;
            float jx = float(cb768.Load(off_jx) + px);
            float jx3 = mul_legacy(0.3333333432674407958984375f, jx);
            float fx = frac(jx3);
            fx = (fx >= 1.0f) ? 0.999999940395355224609375f : fx;
            float sx = (jx3 >= -jx3) ? fx : -fx;
            float jy = float(cb768.Load(off_jy) + py);
            float jy3 = mul_legacy(0.3333333432674407958984375f, jy);
            float fy = frac(jy3);
            fy = (fy >= 1.0f) ? 0.999999940395355224609375f : fy;
            float sy = (jy3 >= -jy3) ? fy : -fy;
            uint pat_idx = uint(int(mad(9.0f, sy, mul_legacy(3.0f, sx))));
            float nib = (pat_idx != 0u) ? mul_legacy(0.100000001490116119384765625f, float((407331666u >> ((28u & ((pat_idx << 2u) + 28u)) & 31u)) & 15u)) : asfloat(1063675494u);
            float ang = mad(nib, 1.111111164093017578125f, 0.0555555559694766998291015625f);
            float turns = mad(ang, 0.15915493667125701904296875f, -trunc(mul_legacy(0.15915493667125701904296875f, ang)));
            float red = (turns == 0.0f) ? turns : (turns - round(turns));
            float rad = red * 6.283185482025146484375f;
            float ared = abs(red);
            cos_a = (ared == 0.25f) ? 0.0f : cos(rad);
            sin_a = (ared == 0.5f)  ? 0.0f : sin(rad);
        }

        val_acc = mul_legacy(w_sum, center_val);
        cls_acc = mul_legacy(w_sum, center_cls);

        const float2 POISSON_OFS[8] = {
            float2( 0.313111007213592529296875f,   -0.10134445130825042724609375f),
            float2(-0.60394322872161865234375f,     0.049870558083057403564453125f),
            float2( 0.8396389484405517578125f,      0.52641427516937255859375f),
            float2( 0.4471255838871002197265625f,  -0.875667273998260498046875f),
            float2(-0.02762223966419696807861328125f, 0.79643714427947998046875f),
            float2(-0.468128502368927001953125f,   -0.56900775432586669921875f),
            float2(-0.547572433948516845703125f,    0.8035190105438232421875f),
            float2( 0.0500929355621337890625f,     -0.537361204624176025390625f)
        };
        const uint POISSON_W_BITS[8] = {
            1061509495u, 1056763324u, 1038038256u, 1039084608u,
            1050357204u, 1052373454u, 1040364752u, 1057976426u
        };
        const uint POISSON_TOL_BITS[8] = {
            1051230278u, 1058742972u, 1065202428u, 1065071634u,
            1061946032u, 1060937907u, 1064889446u, 1057630512u
        };
        const int2 GAUSS_OFS[8] = {
            int2(-2, 0), int2(2, 0), int2(0, -2), int2(0, 2),
            int2(-1, -1), int2(1, 1), int2(1, -1), int2(-1, 1)
        };
        float gauss_w[8] = { gw_x2, gw_x2, gw_y2, gw_y2, gw_d1, gw_d1, gw_d1, gw_d1 };

        [unroll]
        for (uint ti = 0u; ti < 8u; ++ti)
        {
            int dx, dy;
            float tap_tol;
            float tap_w;
            if (use_gauss)
            {
                dx = GAUSS_OFS[ti].x;
                dy = GAUSS_OFS[ti].y;
                tap_tol = tol_base;
                tap_w = gauss_w[ti];
            }
            else
            {
                float2 po = POISSON_OFS[ti];
                float rx_o = mad(-po.y, sin_a, mul_legacy(po.x, cos_a));
                float ry_o = mad(po.x, sin_a, mul_legacy(po.y, cos_a));
                dx = int(mul_legacy(rx, rx_o));
                dy = int(mul_legacy(ry, ry_o));
                tap_tol = mul_legacy(asfloat(POISSON_TOL_BITS[ti]), tol_base);
                tap_w = use_tap_w ? asfloat(POISSON_W_BITS[ti]) : 1.0f;
            }

            // Depth rejection FIRST — skips all cell/atlas texture loads and 64-bit divides on misses.
            float d_tap = depth_tex.Load(int3(uint(int(px) + dx), uint(int(py) + dy), 0)).x;
            bool depth_ok = (z_scale > 0.0f) && (abs(mad(-abs_r0, abs(z_bias - d_tap), 1.0f)) < tap_tol);
            if (depth_ok)
            {
                int nx_i = int(sub_x) + dx;
                int ny_i = int(v1) + dy;
                uint tap_cx = cell_x + uint(nx_i >> 3);
                uint tap_cy = cell_y + uint(ny_i >> 3);
                uint intra_x = uint(nx_i) & 7u;
                uint intra_y = uint(ny_i) & 7u;

                float tap_val;
                float tap_cls;
                if (tap_cx == cell_x && tap_cy == cell_y)
                {
                    if (use_direct)
                    {
                        tap_val = c_direct_val;
                        tap_cls = center_cls;
                    }
                    else if (c_cell == 4294967295u)
                    {
                        tap_val = center_val;
                        tap_cls = 0.0f;
                    }
                    else if (c_cell <= 255u)
                    {
                        tap_val = center_val;
                        tap_cls = center_cls;
                    }
                    else
                    {
                        uint a = asuint(tex128.Load(int3(out_ax + intra_x, out_ay + intra_y, 0)).x);
                        tap_val = unpack_atlas_sample(a, tap_cls);
                    }
                }
                else if (tap_cx == lc_x && tap_cy == lc_y)
                {
                    if (lc_use_direct)
                    {
                        tap_val = lc_direct_val;
                        tap_cls = lc_direct_cls;
                    }
                    else if (lc_c_cell == 4294967295u)
                    {
                        tap_val = center_val;
                        tap_cls = 0.0f;
                    }
                    else if (lc_c_cell <= 255u)
                    {
                        tap_val = lc_flat_val;
                        tap_cls = lc_flat_cls;
                    }
                    else
                    {
                        uint a = asuint(tex128.Load(int3(lc_ax + intra_x, lc_ay + intra_y, 0)).x);
                        tap_val = unpack_atlas_sample(a, tap_cls);
                    }
                }
                else
                {
                    uint n96 = asuint(tex96.Load(int3(tap_cx, tap_cy, 0)).x);
                    bool n_direct = (n96 < 256u) && (((asuint(tex64.Load(int3(tap_cx, tap_cy, 0)).x) >> 2u) & 1u) != 0u);
                    lc_x = tap_cx;
                    lc_y = tap_cy;
                    lc_use_direct = n_direct;
                    if (n_direct)
                    {
                        lc_direct_val = mul_legacy(0.0039215688593685626983642578125f, float(n96));
                        lc_direct_cls = float(asuint(tex224.Load(int3(tap_cx, tap_cy, 0)).x));
                        tap_val = lc_direct_val;
                        tap_cls = lc_direct_cls;
                    }
                    else
                    {
                        lc_c_cell = asuint(tex192.Load(int3(tap_cx, tap_cy, 0)).x);
                        if (lc_c_cell == 4294967295u)
                        {
                            tap_val = center_val;
                            tap_cls = 0.0f;
                        }
                        else if (lc_c_cell <= 255u)
                        {
                            lc_flat_val = mul_legacy(inv_scale, float(lc_c_cell));
                            lc_flat_cls = float(asuint(tex32.Load(int3(tap_cx, tap_cy, 0)).x));
                            tap_val = lc_flat_val;
                            tap_cls = lc_flat_cls;
                        }
                        else
                        {
                            atlas_origin(lc_c_cell, n_cols, magic, tile_w, lc_ax, lc_ay);
                            uint a = asuint(tex128.Load(int3(lc_ax + intra_x, lc_ay + intra_y, 0)).x);
                            tap_val = unpack_atlas_sample(a, tap_cls);
                        }
                    }
                }

                w_sum += tap_w;
                val_acc = mad(tap_val, tap_w, val_acc);
                cls_acc = mad(tap_cls, tap_w, cls_acc);
                min_cls = fmin_t(tap_cls, min_cls);
            }
        }

        if (w_sum == 0.0f)
        {
            filtered_val_u = asuint(center_val);
            final_cls = center_cls;
        }
        else
        {
            float inv_w = 1.0f / w_sum;
            filtered_val_u = asuint(mul_legacy(inv_w, val_acc));
            final_cls = mul_legacy(inv_w, cls_acc);
        }

        xch[lane] = filtered_val_u;
        xch_z[lane] = z0;
    }

    // 0x220c-0x23e4: depth-aware bilateral 3x3 stride-2 LDS filter over the lane's 4 x 8 tile half.
    GroupMemoryBarrierWithGroupSync();

    if (radius_u != 0u)
    {
        uint out_val_u = filtered_val_u;
        if (do_bilat)
        {
            float bilat_sum = asfloat(filtered_val_u);
            float bilat_cnt = 1.0f;
            float tol_z = 0.0025f * z0;
            uint px_n = v0 ^ 2u; // Exact single in-bounds horizontal stride-2 neighbour in the 4-wide half.

            // Horizontal neighbour at same row (always in bounds).
            {
                uint idx = (v1 << 3u) | px_n;
                float nz = xch_z[idx];
                if (nz > 0.0f && abs(nz - z0) < tol_z)
                {
                    float nv = asfloat(xch[idx]);
                    if (nv >= 0.0f && nv <= 1.0f) { bilat_sum += nv; bilat_cnt += 1.0f; }
                }
            }
            if (v1 >= 2u)
            {
                uint row_up = (v1 - 2u) << 3u;
                uint idx0 = row_up | v0;
                float nz0 = xch_z[idx0];
                if (nz0 > 0.0f && abs(nz0 - z0) < tol_z)
                {
                    float nv = asfloat(xch[idx0]);
                    if (nv >= 0.0f && nv <= 1.0f) { bilat_sum += nv; bilat_cnt += 1.0f; }
                }
                uint idx1 = row_up | px_n;
                float nz1 = xch_z[idx1];
                if (nz1 > 0.0f && abs(nz1 - z0) < tol_z)
                {
                    float nv = asfloat(xch[idx1]);
                    if (nv >= 0.0f && nv <= 1.0f) { bilat_sum += nv; bilat_cnt += 1.0f; }
                }
            }
            if (v1 <= 5u)
            {
                uint row_dn = (v1 + 2u) << 3u;
                uint idx0 = row_dn | v0;
                float nz0 = xch_z[idx0];
                if (nz0 > 0.0f && abs(nz0 - z0) < tol_z)
                {
                    float nv = asfloat(xch[idx0]);
                    if (nv >= 0.0f && nv <= 1.0f) { bilat_sum += nv; bilat_cnt += 1.0f; }
                }
                uint idx1 = row_dn | px_n;
                float nz1 = xch_z[idx1];
                if (nz1 > 0.0f && abs(nz1 - z0) < tol_z)
                {
                    float nv = asfloat(xch[idx1]);
                    if (nv >= 0.0f && nv <= 1.0f) { bilat_sum += nv; bilat_cnt += 1.0f; }
                }
            }
            out_val_u = asuint(saturate(bilat_sum / bilat_cnt));
        }

        uint q_cls = (min_cls == 0.0f) ? 0u : min(uint(0.5f + final_cls), 3u);
        uint packed = lit_byte((min(uint(mad(63.0f, sqrt(saturate(asfloat(out_val_u))), 0.5f)), 63u) << 2u) | q_cls);
        out_tex[uint2(out_x, out_y)] = asfloat(uint4(packed, packed, packed, packed));
    }
}

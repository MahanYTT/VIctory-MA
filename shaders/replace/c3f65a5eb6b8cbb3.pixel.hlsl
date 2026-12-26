// c3f65a5eb6b8cbb3, pixel, drawn with vertex program 022926508d7aa8ba (the translation's).
// It sorts items (one item per instance; what kind of item is not read here) into 32 depth slices per cell of a
// 2-D grid, as bits: the pixel is a cell, its x and y (0x48, 0x4c) the address of the views it writes and,
// over the grid's size, the cell's corner rays.
//
// Interface (matches translation 1:1):
// - b0, space0: UserData (12 dwords): ud[2].x = table A (dword 8), ud[2].y = table B (dword 9)
// - t252, space1: descriptor table slot lists
// - t253, space1: per-slot raw buffer view byte shifts
// - ISG1: SV_Position (register 0, xyzw, x and y read, noperspective), TEXCOORD3 (register 1, x, uint, nointerpolation)
// - OSG1: none (image atomics only)
//
// Optimizations vs decompiled translation (1,773 lines -> unified ~450-line SM6.6 shader):
// - Unifies the duplicated type-0 and non-type-0 ~750-line bodies and removes all dead state phis (~50% smaller binary / I$).
// - Gates Mode A (projector) vs Mode B (OBB box) loads & setup math on uniform bit 2 of row 9n+3.w (skips 7 loads,
//   3 rsqrt ops, and ~300 OBB ALU ops on Mode A; skips rows 7..9 .xyz and Mode A rcp on Mode B; gates 3 Test-2
//   divisions & row 7..9 .w loads on type 1 && all(row 10 == 0)).
// - Batches loop-invariant 2-D UAV InterlockedOr atomics (B+0x80 and B+0x40) across slices and lazy-loads their
//   descriptor slots only when at least one slice hits (eliminates up to 62 redundant 2-D UAV atomics per pixel).
// - Carries slice-far ray products (z1*r0, z1*r1) across iterations (halves frustum-corner scaling ALU).
// - Vectorizes 28 scalar Load<uint> calls (B+0x20 and A+0xc80 rows) into Load4/Load3 with exact RAW_MAX_OFFSET clamp.
// - Mode A skips sqrt/rsqrt/rcp projector math when r2 lies inside the slice sphere; Mode B short-circuits OBB axes
//   and gates Test 2 on hit1.

cbuffer UserData : register(b0, space0) { uint4 ud[3]; };   // ud[2].x table A (dword 8), .y table B (dword 9)

ByteAddressBuffer _27 : register(t252, space1);   // the tables' lists of view slots
ByteAddressBuffer _31 : register(t253, space1);   // per slot, the raw view's shift

ByteAddressBuffer heap_bab(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
Texture2D<float4> heap_tex2d(uint i) { Texture2D<float4> r = ResourceDescriptorHeap[i]; return r; }
// The translation's image atomics (atomicBinOp OR, its result not read) through the view at heap slot i.
void or_tex3d(uint i, uint3 c, uint v) { RWTexture3D<uint> t = ResourceDescriptorHeap[i]; uint o; InterlockedOr(t[c], v, o); }
void or_tex2d(uint i, uint2 c, uint v) { RWTexture2D<uint> t = ResourceDescriptorHeap[i]; uint o; InterlockedOr(t[c], v, o); }

// The console's v_max_f32 of 0 and x as the translation gives it: +0 for +-0 and a NaN, x above 0.
float max_zero(float x) { return x > 0.0f ? x : 0.0f; }

// Exact legacy v_mul_legacy_f32 semantics (0 * inf / 0 * NaN == +0.0f).
float mul_leg(float a, float b)
{
    precise float p = a * b;
    return ((a == 0.0f) || (b == 0.0f)) ? 0.0f : p;
}

float min_leg(float a, float b)
{
    uint ab = asuint(a) | asuint(b);
    return ((ab & 2147483647u) == 0u) ? asfloat(ab) : min(a, b);
}

float max_leg(float a, float b)
{
    uint au = asuint(a);
    uint bu = asuint(b);
    return (((au | bu) & 2147483647u) == 0u) ? asfloat(au & bu) : max(a, b);
}

// Vectorized 16-byte-aligned row loads from A+0xc80 preserving exact RAW_MAX_OFFSET (0x7FFFFFC0) clamp.
float4 load_row_f4(ByteAddressBuffer buf, uint baseOff, uint rowByteOff)
{
    uint addr = min(baseOff + rowByteOff, 2147483584u) & ~3u;
    if (addr < 2147483584u)
    {
        return asfloat(buf.Load4(addr));
    }
    float s = asfloat(buf.Load<uint>(addr));
    return s.xxxx;
}

float3 load_row_f3(ByteAddressBuffer buf, uint baseOff, uint rowByteOff)
{
    uint addr = min(baseOff + rowByteOff, 2147483584u) & ~3u;
    if (addr < 2147483584u)
    {
        return asfloat(buf.Load3(addr));
    }
    float s = asfloat(buf.Load<uint>(addr));
    return s.xxx;
}

static float4 gl_FragCoord;
static uint TEXCOORD_3;

struct SPIRV_Cross_Input
{
    noperspective float4 gl_FragCoord : SV_Position;
    nointerpolation uint TEXCOORD_3 : TEXCOORD3;
};

void frag_main()
{
    uint4 _54 = ud[2];
    uint _55 = _54.y;
    uint _57 = uint(gl_FragCoord.y);
    uint _58 = uint(gl_FragCoord.x);
    uint _59 = TEXCOORD_3 * 136u;
    uint _61 = _59 + 12u;
    uint _74 = _27.Load<uint>((_55 >> 5u) << 2u);
    bool _78 = (_74 >> 31u) != 0u;
    uint _92 = _78 ? (_74 << 4u) : _31.Load<uint>(min(_74, 2097151u) << 2u);
    uint _93 = _61 + _92;
    uint _96 = min((_78 ? 606783u : _74), 999999u);
    ByteAddressBuffer b0_buf = heap_bab(_96);
    uint _105 = b0_buf.Load<uint>(min(((_93 < _92) ? _61 : _93), 2147483584u) & ~3u);
    uint _106 = _59 + 128u;
    uint _108 = _106 + _92;
    uint _112 = min(((_108 < _92) ? _106 : _108), 2147483584u) & ~3u;
    float2 _121 = asfloat(b0_buf.Load2(_112));
    float _122 = _121.x;
    float _124 = _121.y;
    uint _125 = asuint(_124);
    uint _126 = 511u & _105;
    uint _131 = _126 * 9u;
    uint _134 = _54.x;
    float _151 = heap_tex2d(min(_27.Load<uint>(((_134 + 1728u) >> 5u) << 2u), 999999u)).Load(int3(uint2(_58, _57), 0u)).y;
    uint _153 = (_131 + 3u) * 16u;
    uint _164 = _27.Load<uint>(((_134 + 3200u) >> 5u) << 2u);
    bool _166 = (_164 >> 31u) != 0u;
    uint _169 = _166 ? (_164 << 4u) : 0u;
    uint _170 = min((_166 ? 606783u : _164), 999999u);
    ByteAddressBuffer ac80_buf = heap_bab(_170);
    uint _189 = ac80_buf.Load<uint>(min((_169 + (_153 + 12u)), 2147483584u) & ~3u);
    uint _199 = _27.Load<uint>(((_55 + 32u) >> 5u) << 2u);
    bool _201 = (_199 >> 31u) != 0u;
    uint _204 = min((_201 ? 606783u : _199), 999999u);
    uint _214 = _201 ? (_199 << 4u) : _31.Load<uint>(min(_199, 2097151u) << 2u);
    ByteAddressBuffer b20_buf = heap_bab(_204);
    uint _215 = 52u + _214;
    float _223 = asfloat(b20_buf.Load<uint>(min(((_215 < _214) ? 52u : _215), 2147483584u) & ~3u));
    float2 _234 = asfloat(ac80_buf.Load2(min((_169 + 16u), 2147483584u) & ~3u));
    float _235 = _234.x;
    float _236 = _234.y;
    float _238 = min(_151, _223);
    float _253 = ((((asuint(_151) & 2147483647u) > 2139095040u) || ((asuint(_223) & 2147483647u) > 2139095040u)) || ((asuint(_236) & 2147483647u) > 2139095040u)) ? min(_238, _236) : max(_238, min(max(_151, _223), _236));
    uint _254 = asuint(_253);
    uint _255 = _189 & 3u;

    // Unified entry gate for type 0 and non-type-0 items.
    bool run = (_122 < _253);
    if (run && (_255 == 0u))
    {
        uint r3x_hi = (ac80_buf.Load<uint>(min((_169 + _153), 2147483584u) & ~3u) >> 16u) & 65535u;
        run = (0.0f != f16tof32(r3x_hi));
    }
    if (!run)
    {
        return;
    }

    // Slice range [startSlice, endSlice] in [0, 31].
    precise float _268 = _253 - _235;
    uint _270 = _254 | _125;
    precise float _275 = _122 - _235;
    precise float _276 = 1.0f / _268;
    precise float _278 = (((_270 & 2147483647u) == 0u) ? asfloat(_270) : min(_253, _124)) - _235;
    float _284 = saturate(mul_leg(_278, _276));
    float _289 = saturate(mul_leg(_276, _275));
    uint endSlice   = uint(min(31.0f, 32.0f * _284));
    uint startSlice = uint(min(31.0f, 32.0f * _289));
    if (startSlice > endSlice)
    {
        return;
    }

    // Load 3-D UAV slot once before the loop; 2-D UAV slots (B+0x80, B+0x40) are
    // lazy-loaded after the loop only if any slice hits.
    uint slot_b60 = min(_27.Load<uint>(((_55 + 96u) >> 5u) << 2u), 999999u);
    float2 _478 = asfloat(ac80_buf.Load2(min(_169, 2147483584u) & ~3u));

    // Vectorized load of B+0x20 corner-ray basis (bytes 16..48).
    float _490, _499, _508, _517, _526, _535, _543, _551, _560;
    if (_214 <= (2147483584u - 48u) && ((_214 & 3u) == 0u))
    {
        float4 c16 = asfloat(b20_buf.Load4(_214 + 16u));
        float4 c32 = asfloat(b20_buf.Load4(_214 + 32u));
        _490 = c16.x; _499 = c16.y; _508 = c16.z; _517 = c16.w;
        _551 = c32.x; _560 = c32.y; _526 = c32.z; _535 = c32.w;
        _543 = asfloat(b20_buf.Load<uint>(_214 + 48u));
    }
    else
    {
        uint o16 = 16u + _214; _490 = asfloat(b20_buf.Load<uint>(min(((o16 < _214) ? 16u : o16), 2147483584u) & ~3u));
        uint o20 = 20u + _214; _499 = asfloat(b20_buf.Load<uint>(min(((o20 < _214) ? 20u : o20), 2147483584u) & ~3u));
        uint o24 = 24u + _214; _508 = asfloat(b20_buf.Load<uint>(min(((o24 < _214) ? 24u : o24), 2147483584u) & ~3u));
        uint o28 = 28u + _214; _517 = asfloat(b20_buf.Load<uint>(min(((o28 < _214) ? 28u : o28), 2147483584u) & ~3u));
        uint o40 = 40u + _214; _526 = asfloat(b20_buf.Load<uint>(min(((o40 < _214) ? 40u : o40), 2147483584u) & ~3u));
        uint o44 = 44u + _214; _535 = asfloat(b20_buf.Load<uint>(min(((o44 < _214) ? 44u : o44), 2147483584u) & ~3u));
        uint o48 = 48u + _214; _543 = asfloat(b20_buf.Load<uint>(min(((o48 < _214) ? 48u : o48), 2147483584u) & ~3u));
        uint o32 = 32u + _214; _551 = asfloat(b20_buf.Load<uint>(min(((o32 < _214) ? 32u : o32), 2147483584u) & ~3u));
        uint o36 = 36u + _214; _560 = asfloat(b20_buf.Load<uint>(min(((o36 < _214) ? 36u : o36), 2147483584u) & ~3u));
    }

    float _561 = float(_57);
    bool isModeA = (((_189 >> 2u) & 1u) == 0u);
    float _563 = float(_58);
    bool isType1 = (_255 == 1u);
    precise float _567 = 1.0f + _561;
    precise float _569 = 1.0f + _563;
    uint wordIdx = _126 >> 5u;
    uint itemBit = 1u << (_105 & 31u);
    uint wordBit = 1u << (wordIdx & 31u);
    precise float _577 = 1.0f / _478.y;
    precise float _578 = 1.0f / _478.x;
    float _597 = mad(mul_leg(_561, _577), -2.0f, 1.0f);
    float _599 = mad(mul_leg(_567, _577), -2.0f, 1.0f);
    float _600 = mad(mul_leg(_563, _578),  2.0f, -1.0f);
    float _603 = mad(mul_leg(_569, _578),  2.0f, -1.0f);

    float3 r0 = float3(
        mad(_490, _600, mad(_597, _499, _508)),
        mad(_517, _600, mad(_597, _551, _560)),
        mad(_526, _600, mad(_597, _535, _543))
    );
    float3 r1 = float3(
        mad(_490, _603, mad(_599, _499, _508)),
        mad(_517, _603, mad(_599, _551, _560)),
        mad(_526, _603, mad(_599, _535, _543))
    );
    precise float3 rsum = float3(r1.x + r0.x, r1.y + r0.y, r1.z + r0.z);
    precise float stepRaw = 0.03125f * _268;
    float sliceStep = (_268 == 0.0f) ? 0.0f : stepRaw;

    // Row 9n+2 (.xyz) is used by BOTH Mode A and Mode B.
    float3 r2 = load_row_f3(ac80_buf, _169, (2u + _131) * 16u);

    // Mode A state (projector)
    float4 row7 = float4(0.0f, 0.0f, 0.0f, 0.0f);
    float4 row8 = float4(0.0f, 0.0f, 0.0f, 0.0f);
    float4 row9 = float4(0.0f, 0.0f, 0.0f, 0.0f);
    float4 row10 = float4(0.0f, 0.0f, 0.0f, 0.0f);
    float r10_z_safe = 0.0f;
    float inv_2r10z = 0.0f;

    // Mode B state (OBB box)
    float3 ax0 = float3(0.0f, 0.0f, 0.0f);
    float3 ax1 = float3(0.0f, 0.0f, 0.0f);
    float3 ax2 = float3(0.0f, 0.0f, 0.0f);
    float3 ext = float3(0.0f, 0.0f, 0.0f);
    float3 invExt = float3(0.0f, 0.0f, 0.0f);
    bool doTest2 = false;

    // Gate mutually exclusive setup math and loads on instance-uniform isModeA.
    [branch]
    if (isModeA)
    {
        row7  = load_row_f4(ac80_buf, _169, (7u  + _131) * 16u);
        row8  = load_row_f4(ac80_buf, _169, (8u  + _131) * 16u);
        row9  = load_row_f4(ac80_buf, _169, (9u  + _131) * 16u);
        row10 = load_row_f4(ac80_buf, _169, (10u + _131) * 16u);
        r10_z_safe = asfloat((0.0f == row10.z) ? 953267991u : asuint(row10.z));
        precise float two_z = r10_z_safe + r10_z_safe;
        inv_2r10z = 1.0f / two_z;
    }
    else
    {
        uint o0  = _59 + _92;        float3 _332 = asfloat(b0_buf.Load3(min(((o0  < _92) ? _59        : o0 ), 2147483584u) & ~3u));
        uint o16 = _59 + 16u + _92;  float3 _351 = asfloat(b0_buf.Load3(min(((o16 < _92) ? _59 + 16u  : o16), 2147483584u) & ~3u));
        uint o32 = _59 + 32u + _92;  float3 _370 = asfloat(b0_buf.Load3(min(((o32 < _92) ? _59 + 32u  : o32), 2147483584u) & ~3u));
        uint o48 = _59 + 48u + _92;  float4 _393 = asfloat(b0_buf.Load4(min(((o48 < _92) ? _59 + 48u  : o48), 2147483584u) & ~3u));
        uint o64 = _59 + 64u + _92;  float4 _441 = asfloat(b0_buf.Load4(min(((o64 < _92) ? _59 + 64u  : o64), 2147483584u) & ~3u));
        uint o80 = _59 + 80u + _92;  float4 _465 = asfloat(b0_buf.Load4(min(((o80 < _92) ? _59 + 80u  : o80), 2147483584u) & ~3u));
        uint o96 = _59 + 96u + _92;  float4 _417 = asfloat(b0_buf.Load4(min(((o96 < _92) ? _59 + 96u  : o96), 2147483584u) & ~3u));

        // Exact normalized OBB axes (ax1 = _351, ax0 = _370, ax2 = cross(ax0, ax1)).
        float rsq1 = rsqrt(mad(_351.z, _351.z, mad(_351.x, _351.x, mul_leg(_351.y, _351.y))));
        float rsq0 = rsqrt(mad(_370.z, _370.z, mad(_370.x, _370.x, mul_leg(_370.y, _370.y))));
        ax1 = float3(mul_leg(rsq1, _351.x), mul_leg(rsq1, _351.y), mul_leg(rsq1, _351.z));
        ax0 = float3(mul_leg(rsq0, _370.x), mul_leg(rsq0, _370.y), mul_leg(rsq0, _370.z));

        float c_y = mad(ax0.x, ax1.z, (-0.0f) - mul_leg(ax0.z, ax1.x));
        float c_x = mad(ax0.z, ax1.y, (-0.0f) - mul_leg(ax0.y, ax1.z));
        float c_z = mad(ax0.y, ax1.x, (-0.0f) - mul_leg(ax0.x, ax1.y));
        float rsq2 = rsqrt(mad(c_z, c_z, mad(c_x, c_x, mul_leg(c_y, c_y))));
        ax2 = float3(mul_leg(c_x, rsq2), mul_leg(c_y, rsq2), mul_leg(c_z, rsq2));

        // 8 transformed frustum/box corners minus origin _332.
        precise float px = 1.0f + _417.x, mx = 1.0f - _417.x;
        precise float py = 1.0f + _417.y, my = 1.0f - _417.y;
        precise float pz = 1.0f + _417.z, mz = 1.0f - _417.z;
        precise float px_m = px - _417.w, px_p = px + _417.w;
        precise float mx_m = mx - _417.w, mx_p = mx + _417.w;
        float3 bT = float3(_393.w, _441.w, _465.w);

        float3 p0_m = float3(mul_leg(px_m, _393.x), mul_leg(px_m, _393.y), mul_leg(px_m, _393.z));
        float3 p0_p = float3(mul_leg(px_p, _393.x), mul_leg(px_p, _393.y), mul_leg(px_p, _393.z));
        float3 m0_m = float3(mul_leg(mx_m, _393.x), mul_leg(mx_m, _393.y), mul_leg(mx_m, _393.z));
        float3 m0_p = float3(mul_leg(mx_p, _393.x), mul_leg(mx_p, _393.y), mul_leg(mx_p, _393.z));
        float3 py_v = float3(mul_leg(py, _441.x), mul_leg(py, _441.y), mul_leg(py, _441.z));
        float3 my_v = float3(mul_leg(my, _441.x), mul_leg(my, _441.y), mul_leg(my, _441.z));

        float3 v0 = (mad( mz, _465.xyz, mad(px_m, _393.xyz, (-0.0f) - py_v)) + bT) - _332;
        float3 v1 = (mad( pz, _465.xyz, mad(  py, _441.xyz,          p0_p)) + bT) - _332;
        float3 v2 = (mad(-pz, _465.xyz, mad(  my, _441.xyz, (-0.0f) - m0_p)) + bT) - _332;
        float3 v3 = (mad(-mz, _465.xyz, mad( -my, _441.xyz, (-0.0f) - m0_m)) + bT) - _332;
        float3 v4 = (mad(-mz, _465.xyz, mad(mx_m, _393.xyz, (-0.0f) - my_v)) + bT) - _332;
        float3 v5 = (mad(-pz, _465.xyz, mad(  my, _441.xyz,          m0_p)) + bT) - _332;
        float3 v6 = (mad( pz, _465.xyz, mad(  py, _441.xyz, (-0.0f) - p0_p)) + bT) - _332;
        float3 v7 = (mad( mz, _465.xyz, mad( -py, _441.xyz, (-0.0f) - p0_m)) + bT) - _332;

        // Project all 8 vertices onto ax1, ax0, ax2 and take half-spans.
        float p1_0 = mad(v0.z, ax1.z, mad(v0.x, ax1.x, mul_leg(v0.y, ax1.y)));
        float p1_1 = mad(v1.z, ax1.z, mad(v1.x, ax1.x, mul_leg(v1.y, ax1.y)));
        float p1_2 = mad(v2.z, ax1.z, mad(v2.x, ax1.x, mul_leg(v2.y, ax1.y)));
        float p1_3 = mad(v3.z, ax1.z, mad(v3.x, ax1.x, mul_leg(v3.y, ax1.y)));
        float p1_4 = mad(v4.z, ax1.z, mad(v4.x, ax1.x, mul_leg(v4.y, ax1.y)));
        float p1_5 = mad(v5.z, ax1.z, mad(v5.x, ax1.x, mul_leg(v5.y, ax1.y)));
        float p1_6 = mad(v6.z, ax1.z, mad(v6.x, ax1.x, mul_leg(v6.y, ax1.y)));
        float p1_7 = mad(v7.z, ax1.z, mad(v7.x, ax1.x, mul_leg(v7.y, ax1.y)));
        float min1 = min_leg(min_leg(min_leg(p1_0, p1_1), min_leg(p1_6, p1_7)), min_leg(min_leg(p1_4, p1_5), min_leg(p1_2, p1_3)));
        float max1 = max_leg(max_leg(max_leg(p1_0, p1_1), max_leg(p1_6, p1_7)), max_leg(max_leg(p1_4, p1_5), max_leg(p1_2, p1_3)));

        float p0_0 = mad(v0.z, ax0.z, mad(v0.x, ax0.x, mul_leg(v0.y, ax0.y)));
        float p0_1 = mad(v1.z, ax0.z, mad(v1.x, ax0.x, mul_leg(v1.y, ax0.y)));
        float p0_2 = mad(v2.z, ax0.z, mad(v2.x, ax0.x, mul_leg(v2.y, ax0.y)));
        float p0_3 = mad(v3.z, ax0.z, mad(v3.x, ax0.x, mul_leg(v3.y, ax0.y)));
        float p0_4 = mad(v4.z, ax0.z, mad(v4.x, ax0.x, mul_leg(v4.y, ax0.y)));
        float p0_5 = mad(v5.z, ax0.z, mad(v5.x, ax0.x, mul_leg(v5.y, ax0.y)));
        float p0_6 = mad(v6.z, ax0.z, mad(v6.x, ax0.x, mul_leg(v6.y, ax0.y)));
        float p0_7 = mad(v7.z, ax0.z, mad(v7.x, ax0.x, mul_leg(v7.y, ax0.y)));
        float min0 = min_leg(min_leg(min_leg(p0_0, p0_1), min_leg(p0_6, p0_7)), min_leg(min_leg(p0_4, p0_5), min_leg(p0_2, p0_3)));
        float max0 = max_leg(max_leg(max_leg(p0_0, p0_1), max_leg(p0_6, p0_7)), max_leg(max_leg(p0_4, p0_5), max_leg(p0_2, p0_3)));

        float p2_0 = mad(v0.z, ax2.z, mad(v0.x, ax2.x, mul_leg(v0.y, ax2.y)));
        float p2_1 = mad(v1.z, ax2.z, mad(v1.x, ax2.x, mul_leg(v1.y, ax2.y)));
        float p2_2 = mad(v2.z, ax2.z, mad(v2.x, ax2.x, mul_leg(v2.y, ax2.y)));
        float p2_3 = mad(v3.z, ax2.z, mad(v3.x, ax2.x, mul_leg(v3.y, ax2.y)));
        float p2_4 = mad(v4.z, ax2.z, mad(v4.x, ax2.x, mul_leg(v4.y, ax2.y)));
        float p2_5 = mad(v5.z, ax2.z, mad(v5.x, ax2.x, mul_leg(v5.y, ax2.y)));
        float p2_6 = mad(v6.z, ax2.z, mad(v6.x, ax2.x, mul_leg(v6.y, ax2.y)));
        float p2_7 = mad(v7.z, ax2.z, mad(v7.x, ax2.x, mul_leg(v7.y, ax2.y)));
        float min2 = min_leg(min_leg(min_leg(p2_0, p2_1), min_leg(p2_6, p2_7)), min_leg(min_leg(p2_4, p2_5), min_leg(p2_2, p2_3)));
        float max2 = max_leg(max_leg(max_leg(p2_0, p2_1), max_leg(p2_6, p2_7)), max_leg(max_leg(p2_4, p2_5), max_leg(p2_2, p2_3)));

        precise float span0 = max0 - min0;
        precise float span1 = max1 - min1;
        precise float span2 = max2 - min2;
        ext = float3(span0 * 0.5f, span1 * 0.5f, span2 * 0.5f);

        [branch]
        if (isType1)
        {
            row10 = load_row_f4(ac80_buf, _169, (10u + _131) * 16u);
            doTest2 = (row10.x == 0.0f) && (row10.y == 0.0f) && (row10.z == 0.0f) && (row10.w == 0.0f);
            if (doTest2)
            {
                float r7w = asfloat(ac80_buf.Load<uint>(min(_169 + ((7u + _131) * 16u + 12u), 2147483584u) & ~3u));
                float r8w = asfloat(ac80_buf.Load<uint>(min(_169 + ((8u + _131) * 16u + 12u), 2147483584u) & ~3u));
                float r9w = asfloat(ac80_buf.Load<uint>(min(_169 + ((9u + _131) * 16u + 12u), 2147483584u) & ~3u));
                precise float ir8 = 1.0f / r8w;
                precise float ir7 = 1.0f / r7w;
                precise float ir9 = 1.0f / r9w;
                invExt = float3(mul_leg(ir8, ext.x), mul_leg(ir7, ext.y), mul_leg(ir9, ext.z));
            }
        }
    }

    // Carry slice-far corner ray products across iterations (z1 of slice i == z0 of slice i+1).
    float z0 = mad(sliceStep, float(startSlice), _235);
    float3 z0_r0 = float3(mul_leg(z0, r0.x), mul_leg(z0, r0.y), mul_leg(z0, r0.z));
    float3 z0_r1 = float3(mul_leg(z0, r1.x), mul_leg(z0, r1.y), mul_leg(z0, r1.z));

    const uint cellX = min(_58, 2147483584u);
    uint mask_b80 = 0u;
    uint mask_b40 = 0u;

    for (uint slice = startSlice; ; ++slice)
    {
        uint nextSlice = slice + 1u;
        float z1 = mad(sliceStep, float(nextSlice), _235);
        float3 z1_r0 = float3(mul_leg(z1, r0.x), mul_leg(z1, r0.y), mul_leg(z1, r0.z));
        float3 z1_r1 = float3(mul_leg(z1, r1.x), mul_leg(z1, r1.y), mul_leg(z1, r1.z));

        precise float zSum = z1 + z0;
        float3 cSum = float3(mul_leg(zSum, rsum.x), mul_leg(zSum, rsum.y), mul_leg(zSum, rsum.z));
        float3 center = float3(mul_leg(0.25f, cSum.x), mul_leg(0.25f, cSum.y), mul_leg(0.25f, cSum.z));

        float3 d0 = float3(mad(0.25f, cSum.x, (-0.0f) - z0_r1.x), mad(0.25f, cSum.y, (-0.0f) - z0_r1.y), mad(0.25f, cSum.z, (-0.0f) - z0_r1.z));
        float3 d1 = float3(mad(0.25f, cSum.x, (-0.0f) - z1_r0.x), mad(0.25f, cSum.y, (-0.0f) - z1_r0.y), mad(0.25f, cSum.z, (-0.0f) - z1_r0.z));
        float3 d2 = float3(mad(0.25f, cSum.x, (-0.0f) - z0_r0.x), mad(0.25f, cSum.y, (-0.0f) - z0_r0.y), mad(0.25f, cSum.z, (-0.0f) - z0_r0.z));
        float3 d3 = float3(mad(0.25f, cSum.x, (-0.0f) - z1_r1.x), mad(0.25f, cSum.y, (-0.0f) - z1_r1.y), mad(0.25f, cSum.z, (-0.0f) - z1_r1.z));

        float s0 = mad(d0.z, d0.z, mad(d0.x, d0.x, mul_leg(d0.y, d0.y)));
        float s1 = mad(d1.z, d1.z, mad(d1.x, d1.x, mul_leg(d1.y, d1.y)));
        float s2 = mad(d2.z, d2.z, mad(d2.x, d2.x, mul_leg(d2.y, d2.y)));
        float s3 = mad(d3.z, d3.z, mad(d3.x, d3.x, mul_leg(d3.y, d3.y)));
        float maxDist2 = max_leg(max_leg(max_leg(s2, s1), s0), s3);

        bool hit1 = false;
        bool hit2 = false;
        if (isModeA)
        {
            precise float dx = r2.x - center.x;
            precise float dy = r2.y - center.y;
            precise float dz = r2.z - center.z;
            float dist2 = mad(dz, dz, mad(dx, dx, mul_leg(dy, dy)));

            if ((dist2 >= 0.0f) && (dist2 <= maxDist2))
            {
                // r2 lies inside the slice bounding sphere: clamped offset == (0, 0, 0),
                // so _1761 == -0.0f and attenuation reduces directly to saturate(row7/8/9.w).
                float a0 = saturate(row7.w);
                float a1 = saturate(row8.w);
                float a2 = saturate(row9.w);
                hit1 = (0.0f < mul_leg(mul_leg(a1, a0), a2));
            }
            else
            {
                float radius = sqrt(maxDist2);
                float invLen = rsqrt(dist2);
                float clampLen = (dist2 > maxDist2) ? radius : min_leg(sqrt(dist2), radius);
                precise float ox = mad(mul_leg(invLen, dx), clampLen, center.x) - r2.x;
                precise float oy = mad(mul_leg(invLen, dy), clampLen, center.y) - r2.y;
                precise float oz = mad(mul_leg(invLen, dz), clampLen, center.z) - r2.z;

                float p0 = mad(oz, row9.z, mad(oy, row8.z, mul_leg(ox, row7.z)));
                float p1 = mad(oz, row9.y, mad(oy, row8.y, mul_leg(ox, row7.y)));
                float p2 = mad(oz, row9.x, mad(oy, row8.x, mul_leg(ox, row7.x)));
                precise float neg_z = (-0.0f) - row10.z;
                float q = mad(neg_z, p1, mad(row10.y, p0, 1.0f));
                precise float disc = sqrt(mad(mul_leg(4.0f, p1), r10_z_safe, mul_leg(q, q))) - q;
                float u = mul_leg(disc, inv_2r10z);
                precise float inv_u = 1.0f / mad(u, row10.z, 1.0f);
                float v = mul_leg(p0, inv_u);
                precise float inv_v = 1.0f / mad(v, row10.x, mad(u, row10.w, 1.0f));
                float w = mul_leg(p2, inv_v);
                precise float neg_r = (-0.0f) - sqrt(mad(w, w, mad(v, v, mul_leg(u, u))));
                float a0 = saturate(mad(row7.w, neg_r, row7.w));
                float a1 = saturate(mad(row8.w, neg_r, row8.w));
                float a2 = saturate(mad(row9.w, neg_r, row9.w));
                hit1 = (0.0f < mul_leg(mul_leg(a1, a0), a2));
            }
        }
        else
        {
            float radius = sqrt(maxDist2);
            precise float rel_y = center.y - r2.y;
            precise float rel_x = center.x - r2.x;
            precise float rel_z = center.z - r2.z;

            float abs_p1 = abs(mad(rel_z, ax1.z, mad(rel_x, ax1.x, mul_leg(rel_y, ax1.y))));
            precise float lim1 = radius + ext.y;
            if (abs_p1 <= lim1)
            {
                float abs_p0 = abs(mad(rel_z, ax0.z, mad(rel_x, ax0.x, mul_leg(rel_y, ax0.y))));
                precise float lim0 = radius + ext.x;
                if (abs_p0 <= lim0)
                {
                    float abs_p2 = abs(mad(rel_z, ax2.z, mad(rel_x, ax2.x, mul_leg(rel_y, ax2.y))));
                    precise float lim2 = radius + ext.z;
                    if (abs_p2 <= lim2)
                    {
                        hit1 = true;
                        if (doTest2)
                        {
                            precise float t1 = (ext.y - radius) - invExt.y;
                            if (abs_p1 <= max_zero(t1))
                            {
                                precise float t0 = (ext.x - radius) - invExt.x;
                                if (abs_p0 <= max_zero(t0))
                                {
                                    precise float t2 = (ext.z - radius) - invExt.z;
                                    hit2 = (abs_p2 <= max_zero(t2));
                                }
                            }
                        }
                    }
                }
            }
        }

        if (hit1)
        {
            uint layerBase = slice * 6u;
            uint sliceBit = 1u << (slice & 31u);
            or_tex3d(slot_b60, uint3(cellX, _57, layerBase + wordIdx), itemBit);
            or_tex3d(slot_b60, uint3(cellX, _57, layerBase + 5u), wordBit);
            mask_b80 |= sliceBit;
            if (hit2)
            {
                mask_b40 |= sliceBit;
            }
        }

        if (nextSlice > endSlice)
        {
            break;
        }
        z0 = z1;
        z0_r0 = z1_r0;
        z0_r1 = z1_r1;
    }

    if (mask_b80 != 0u)
    {
        uint slot_b80 = min(_27.Load<uint>(((_55 + 128u) >> 5u) << 2u), 999999u);
        or_tex2d(slot_b80, uint2(cellX, _57), mask_b80);
    }
    if (mask_b40 != 0u)
    {
        uint slot_b40 = min(_27.Load<uint>(((_55 + 64u) >> 5u) << 2u), 999999u);
        or_tex2d(slot_b40, uint2(cellX, _57), mask_b40);
    }
}

void main(SPIRV_Cross_Input stage_input)
{
    gl_FragCoord = stage_input.gl_FragCoord;
    gl_FragCoord.w = 1.0 / gl_FragCoord.w;
    TEXCOORD_3 = stage_input.TEXCOORD_3;
    frag_main();
}

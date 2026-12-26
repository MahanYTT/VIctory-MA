// 51ada146938b49a2, compute: RaytraceShadows_Shared.
//
// The layer's translation of the console program with its query sites as host ray queries (the translator's
// substitution of the walks, emit/sites.rs, by the program's entry in emit/sites/table.rs), turned into
// HLSL (dxil-spirv, then SPIRV-Cross) with its bindings restored as
// the translation makes them (README "Bindings"): heap views through ResourceDescriptorHeap typed as the
// translation's handles, at the slots it reads from the table lists (t252 space1), with this host's view
// heap clamps (null slot 999999); user data b0 space0, 20 dwords as the translation without a table entry
// numbers them (the substituted translation numbers every dword the code reads the same); each RayQuery
// with the flags the DXIL allocates it with; [WaveSize(32)] [numthreads(32, 1, 1)]; the structure views in
// 51ada146938b49a2.compute.views (view 0 at t248 space1, table at root parameter 1 dword 32; view 1 at t249
// space1, table at root parameter 1 dword 8). Every name is a number of the decompile. Each TraceRayInline
// is marked with its site.
//
// The reading of the sites:
//
// # Query sites: 51ada146938b49a2 (RaytraceShadows_Shared) [V unless marked]
// Offsets are the console program's. Branch targets are offset + 4 + 4 · simm16. Wave32, 32-bit node
// tests (top level walked by the wave, bottom level per lane), three sites, no candidate body. Accepted:
// `RT-HOST 51ada146938b49a2: 3 sites as host ray queries, in place of the walks`.
//
// ## The program
// Per thread one shadow ray: origin v4-v6, direction v8-v10 = -(CB +0x110) of the constant buffer at table +0 (0x5f8-0x614),
// the same in every lane; t max the input SGPR s8 as a float (0x5ec) [I: a root constant]; t min v7 = 0.01 · v7
// (0x5e4), written by no walk. The lanes with v13 == -1 (v9 < 1.0, 0x5a0) and either v8 == -1 or s9 == 0 run no
// walk (0x5ac-0x5d0). The input SGPR s9 (0x5b0, 0x5bc, 0x5f0, 0x61c) chooses:
// - s9 != 0: site 1 against the first structure; then, on its lanes with no committed triangle (v14 == 0, 0x121c)
//   and v13 != -1 (0x1224), site 2 against the second structure;
// - s9 == 0 (`s_cbranch_vccnz` at 0x61c to 0x1ee0): site 3 against the second structure alone.
// The result is stored per thread with `buffer_store_format_xyzw` (0x1e70, 0x1ed4), only where the committed
// pointer's kind is not 0 (0x1e20-0x1e3c, 0x1e84-0x1e9c, 0x2ad0-0x2ae8).
//
// ## Views
// - Table +0x80: `s_load_dwordx4 s[0:3], s[10:11], 0x80` at 0x620; site 1.
// - Table +0x20: `s_load_dwordx4 s[4:7], s[10:11], 0x20` at 0x5dc; sites 2 and 3 (s4, s5 not written between, base
//   `s_lshr_b64 s[16:17], s[4:5], 8` at 0x1234 and 0x1ee0).
//
// ## The sites
//
// | | Site 1 | Site 2 | Site 3 |
// |---|---|---|---|
// | View load | 0x620 | 0x5dc | 0x5dc |
// | Root (reg), skip -> X | 0x66c (s33), 0x688 | 0x1250 (s33), 0x1288 | 0x1efc (s27), 0x1f34 |
// | E (entered from); back edges | 0x6c0 (0x6bc); 0xcbc, 0x11fc, 0x1214 | 0x12c0 (0x12bc); 0x18c4, 0x1e04, 0x1e1c | 0x1f70 (0x1f6c); 0x2574, 0x2ab4, 0x2acc |
// | X | 0x1218 (s_branch 0x1200, fall-through 0x1214) | 0x1e20 (s_branch 0x1e08, fall-through 0x1e1c) | 0x2ad0 (fall-through 0x2acc) |
// | Node tests | 0x718; 0xdc8 | 0x1318; 0x19d0 | 0x1fc8; 0x2680 |
// | Ray: t max; origin; dir | v22; v4 v5 v6; v8 v9 v10 | v11; same | v11; same |
// | Mask | +48 < 0 (`s_cmp_lt_i32 s0, 0`, 0x90c): 0x80 | +48 bit 30 (0x150c-0x1514): 0x40 | +48 bit 30 (0x21bc-0x21c4): 0x40 |
// | Cull multiplier | 0 (`v_mul_i32_i24_e32 v34, 0, v34`, 0xd40): none | 1 (0x1948): back faces | 1 (0x25f8): back faces |
// | Flags | FORCE_OPAQUE \| ACCEPT_FIRST_HIT_AND_END_SEARCH | + CULL_BACK_FACING_TRIANGLES | + CULL_BACK_FACING_TRIANGLES |
// | t min (test) | v7 (0x1040) | v7 (0x1c48) | v7 (0x28f8) |
// | Commit (action 3/0) | 0x1054 | 0x1c5c | 0x290c |
// | Outputs | v14 Hit | v13 Hit | v12 Hit |
// | Count (not read after X) | v19 | v18 | v18 |
// | Field loads, body | none | none | none |
//
// - The cull multiplier is formed into the walk state's bits 2-3 (site 1 0xd2c-0xd50) and read on the triangle path
//   (`v_bfe_i32 v38, v33, 2, 2`, 0x1018) against the sign of the denominator (0x1024, 0x1034). The state's bits 4-5
//   (the instance flags & 12) are not read on the triangle path, and no opaque test or candidate path exists: every
//   triangle with t min <= t < t max that the cull keeps is committed: FORCE_OPAQUE.
// - Accept first: a commit sets the action v42 (site 1) to 0 (`v_cndmask_b32_e64 v42, 3, 0, vcc_lo`); the committed
//   pointer v14 = v21 (the popped node pointer, 0xe1c), t v22 (0x1060).
//
// ## After X
// The committed pointer only: `v_and_b32 4, vP` and `!= 0` into 0 none / 1 triangle / 2 other, tested against 0
// (site 1's also `v_cmpx_eq_u32 0, v14` at 0x121c). No instance, t, barycentric or field read.

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
cbuffer _44_46 : register(b0, space0)
{
    float4 _46_m0[5] : packoffset(c0);
};

// The host top level of structure view 0 (table at root parameter 1, dword 32; site 1).
uniform RaytracingAccelerationStructure _39 : register(t248, space1);
// The host top level of structure view 1 (table at root parameter 1, dword 8; sites 2, 3).
uniform RaytracingAccelerationStructure _40 : register(t249, space1);

// The views the code takes from the view heap by index, typed as the translation's handles.
Buffer<float4> heap_Buffer_float4(uint i) { Buffer<float4> r = ResourceDescriptorHeap[i]; return r; }
ByteAddressBuffer heap_ByteAddressBuffer(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
RWBuffer<float4> heap_RWBuffer_float4(uint i) { RWBuffer<float4> r = ResourceDescriptorHeap[i]; return r; }
Texture2D<float4> heap_Texture2D_float4(uint i) { Texture2D<float4> r = ResourceDescriptorHeap[i]; return r; }

static uint3 gl_WorkGroupID;
static uint gl_LocalInvocationIndex;
struct SPIRV_Cross_Input
{
    uint3 gl_WorkGroupID : SV_GroupID;
    uint gl_LocalInvocationIndex : SV_GroupIndex;
};

uint table_slot_u(uint table_base, uint off)
{
    return table_lists.Load<uint>(min(((table_base + off) >> 5u) << 2u, 2147483584u) & ~3u);
}

uint shift_for_slot(uint slot)
{
    return view_shifts.Load<uint>(min(min(slot, 2097151u) << 2u, 2147483584u) & ~3u);
}

uint raw_off_u(uint off, uint sh)
{
    uint s = off + sh;
    return min((s < sh) ? off : s, 2147483584u) & ~3u;
}

ByteAddressBuffer cbv_buf_u(uint entry, out uint base)
{
    bool placed = (entry >> 31u) != 0u;
    base = placed ? (entry << 4u) : 0u;
    return heap_ByteAddressBuffer(min(placed ? 606783u : entry, 999999u));
}

void comp_main()
{
    uint _70 = gl_LocalInvocationIndex & 31u;
    uint4 _75 = asuint(_46_m0[1u]);
    uint _76 = _75.y;
    uint _108 = _75.z;
    uint _109 = _75.x;
    uint4 _113 = asuint(_46_m0[2u]);

    // Wave-uniform descriptor slots & tile header load.
    uint _tileListSlot = min(table_slot_u(_76, 64u), 999999u);
    uint _101 = WaveReadLaneFirst(asuint(heap_Buffer_float4(_tileListSlot).Load(min(gl_WorkGroupID.x + asuint(_46_m0[3u]).x, 134217727u)).x));
    bool lane_ok = ((_101 >> 27u) + 4294967295u) >= _70;

    uint _pixBufSlot  = min(table_slot_u(_76, 96u), 999999u);
    uint _gbufSlot    = min(table_slot_u(_76, 192u), 999999u);

    uint _153 = 0u;
    uint _155 = 0u;
    uint _179 = 0xffffffffu;
    bool pixel_ok = false;
    if (lane_ok)
    {
        uint _151 = asuint(heap_Buffer_float4(_pixBufSlot).Load(min((_101 & 134217727u) + _70, 134217727u)).x);
        _153 = _151 >> 16u;
        _155 = _151 & 65535u;
        _179 = asuint(heap_Texture2D_float4(_gbufSlot).Load(int3(uint2(_155, _153), 0u)).x);
        pixel_ok = (_179 != 4294967295u) && ((2818572288u & _179) == 2281701376u);
    }
    if (!WaveActiveAnyTrue(pixel_ok))
    {
        return;
    }

    // Hoist ALL wave-uniform descriptor indirections & vectorized CBV loads out of divergent pixel_ok.
    uint _cb4128Base;
    ByteAddressBuffer _cb4128 = cbv_buf_u(table_slot_u(_109, 4128u), _cb4128Base);
    uint _c254Off = (_108 == 0u) ? 0u : ((_108 == 1u) ? 16u : 32u);
    uint _c327Off = (_108 == 0u) ? 48u : ((_108 == 1u) ? 64u : 80u);
    float _254f = asfloat(_cb4128.Load<uint>(min(_cb4128Base + _c254Off, 2147483584u) & ~3u));
    float _327f = asfloat(_cb4128.Load<uint>(min(_cb4128Base + _c327Off, 2147483584u) & ~3u));
    bool  _sameRes = (_254f == _327f);
    uint  _scaleX = 0u;
    uint  _scaleY = 0u;
    uint2 _jitterOff = uint2(0u, 0u);
    if (!_sameRes)
    {
        uint _333 = (_108 << 4u) | 8u;
        uint _334 = (_108 + 3u) << 4u;
        uint _396 = (_108 + 32u) << 4u;
        float2 _j0 = asfloat(_cb4128.Load2(min(_cb4128Base + (_333 & ~3u), 2147483584u) & ~3u));
        float2 _j1 = asfloat(_cb4128.Load2(min(_cb4128Base + (_334 & ~3u), 2147483584u) & ~3u));
        float _382 = _j1.y * _j0.y;
        float _388 = _j1.x * _j0.x;
        _scaleY = uint(round(((_j1.y == 0.0f) || (_j0.y == 0.0f)) ? 0.0f : _382));
        _scaleX = uint(round(((_j1.x == 0.0f) || (_j0.x == 0.0f)) ? 0.0f : _388));
        _jitterOff = _cb4128.Load2(min(_cb4128Base + (_396 & ~3u), 2147483584u) & ~3u);
    }
    float _rowStride = asfloat(_cb4128.Load<uint>(min(_cb4128Base + ((_108 << 4u) & ~3u), 2147483584u) & ~3u));

    uint _depthSlot = min(table_slot_u(_76, 224u), 999999u);
    uint _outSlot   = min(table_slot_u(_76, 256u), 999999u);
    RWBuffer<float4> _outBuf = heap_RWBuffer_float4(_outSlot);

    uint _camSlot = min(table_slot_u(_76, 160u), 999999u);
    uint _camSh   = shift_for_slot(_camSlot);
    ByteAddressBuffer _camBuf = heap_ByteAddressBuffer(_camSlot);
    float3 _camX = asfloat(_camBuf.Load3(raw_off_u(16u, _camSh)));
    float3 _camY = asfloat(_camBuf.Load3(raw_off_u(28u, _camSh)));
    float3 _camZ = asfloat(_camBuf.Load3(raw_off_u(40u, _camSh)));
    float2 _camS = asfloat(_camBuf.Load2(raw_off_u(76u, _camSh)));

    uint _cb288Base;
    ByteAddressBuffer _cb288 = cbv_buf_u(table_slot_u(_76, 288u), _cb288Base);
    float4 _691 = asfloat(_cb288.Load4(min(_cb288Base + 592u, 2147483584u) & ~3u));
    float4 _712 = asfloat(_cb288.Load4(min(_cb288Base + 608u, 2147483584u) & ~3u));
    float4 _733 = asfloat(_cb288.Load4(min(_cb288Base + 624u, 2147483584u) & ~3u));
    float4 _754 = asfloat(_cb288.Load4(min(_cb288Base + 640u, 2147483584u) & ~3u));

    float2 _c940 = 0.0f, _c952 = 0.0f, _c964 = 0.0f;
    float2 _c977 = 0.0f, _c989 = 0.0f, _c1002 = 0.0f;
    float2 _c1015 = 0.0f, _c1027 = 0.0f, _c1040 = 0.0f;
    if (_75.w == 0u)
    {
        _c940  = asfloat(_cb288.Load2(min(_cb288Base + 0u,   2147483584u) & ~3u));
        _c952  = asfloat(_cb288.Load2(min(_cb288Base + 16u,  2147483584u) & ~3u));
        _c964  = asfloat(_cb288.Load2(min(_cb288Base + 32u,  2147483584u) & ~3u));
        _c977  = asfloat(_cb288.Load2(min(_cb288Base + 144u, 2147483584u) & ~3u));
        _c989  = asfloat(_cb288.Load2(min(_cb288Base + 160u, 2147483584u) & ~3u));
        _c1002 = asfloat(_cb288.Load2(min(_cb288Base + 176u, 2147483584u) & ~3u));
        _c1015 = asfloat(_cb288.Load2(min(_cb288Base + 208u, 2147483584u) & ~3u));
        _c1027 = asfloat(_cb288.Load2(min(_cb288Base + 224u, 2147483584u) & ~3u));
        _c1040 = asfloat(_cb288.Load2(min(_cb288Base + 240u, 2147483584u) & ~3u));
    }

    uint _cb0Slot = min(table_slot_u(_76, 0u), 999999u);
    uint _cb0Sh   = shift_for_slot(_cb0Slot);
    float3 _lightDir = 0.0f - asfloat(heap_ByteAddressBuffer(_cb0Slot).Load3(raw_off_u(272u, _cb0Sh)));
    bool _lightDirValid = !any(isnan(_lightDir));
    float _1145 = float(_113.x);
    bool _1119 = (_113.y == 0u);

    if (!pixel_ok)
    {
        return;
    }

    uint _445;
    uint _446;
    if (_sameRes)
    {
        _445 = _155;
        _446 = _153;
    }
    else
    {
        uint _415 = _scaleY * _153;
        uint _417 = _scaleX * _155;
        uint _420 = 1013904223u + (_415 * 1664525u);
        uint _424 = 1013904223u + ((_420 + _417) * 1664525u);
        uint _427 = (_424 * 1664525u) + _420;
        uint _429 = (_427 >> 16u) ^ _427;
        uint _432 = ((_424 >> 16u) ^ _424) + (_429 * 1664525u);
        uint _434 = (_432 * 1664525u) + _429;
        _445 = (1u & (((_432 >> 16u) ^ _432) + _jitterOff.x)) + _417;
        _446 = (1u & (((_434 >> 16u) ^ _434) + _jitterOff.y)) + _415;
    }

    float _540 = (float(_446) + 0.5f) * 2.0f;
    float _543 = (float(_445) + 0.5f) * 2.0f;
    float _544 = mad(0.0004884005174972116947174072265625f, float(4095u & _179), -1.0f);
    float _547 = mad(0.0004884005174972116947174072265625f, float((_179 >> 12u) & 4095u), -1.0f);
    float _548 = mad(_rowStride, float(_153), float(_155));
    float _577 = heap_Texture2D_float4(_depthSlot).Load(int3(uint2(_155, _153), 0u)).x;
    float _654 = (1.0f - abs(_544)) - abs(_547);
    float _598 = 3.0f * _548;
    float _759 = (-0.0f) - _654;
    float _767 = clamp(((asuint(_759) & 2147483647u) == 0u) ? _759 : max(_759, _759), 0.0f, 1.0f);
    uint _768 = min(uint((_548 == 0.0f) ? 0.0f : _598), 134217727u);
    uint _771 = asuint(_outBuf[_768].x);
    float _774 = (-0.0f) - _767;
    float _779 = ((0.0f <= _544) ? _774 : _767) + _544;
    float _781 = mad((-0.0f) - _540, _camS.y, 1.0f);
    float _782 = mad(_543, _camS.x, -1.0f);
    float _783 = ((0.0f <= _547) ? _774 : _767) + _547;
    float _787 = _783 * _783;
    bool _788 = _783 == 0.0f;
    float _790 = mad(_camY.x, _782, mad(_781, _camY.y, _camY.z));
    float _791 = mad(_camX.x, _782, mad(_781, _camX.y, _camX.z));
    float _792 = mad(_camZ.x, _782, mad(_781, _camZ.y, _camZ.z));
    float _794 = _790 * _790;
    bool _795 = _790 == 0.0f;
    float _799 = rsqrt(mad(_654, _654, mad(_779, _779, _788 ? 0.0f : _787)));
    float _801 = rsqrt(mad(_792, _792, mad(_791, _791, _795 ? 0.0f : _794)));
    bool _803 = _799 == 0.0f;
    float _805 = (_788 || _803) ? 0.0f : (_783 * _799);
    float _809 = ((_779 == 0.0f) || _803) ? 0.0f : (_779 * _799);
    float _813 = (_803 || (_654 == 0.0f)) ? 0.0f : (_799 * _654);
    bool _815 = _801 == 0.0f;
    float _817 = (_815 || _795) ? 0.0f : (_801 * _790);
    bool _819 = _791 == 0.0f;
    bool _823 = _792 == 0.0f;
    bool _828 = _805 == 0.0f;
    float _833 = mad((_815 || _823) ? 0.0f : (_801 * _792), _813, mad((_815 || _819) ? 0.0f : (_801 * _791), _809, ((_817 == 0.0f) || _828) ? 0.0f : (_817 * _805))) * 2.0f;
    bool _835 = _833 == 0.0f;
    float _846 = (-0.0f) - ((_835 || _828) ? 0.0f : (_833 * _805));
    float _848 = (-0.0f) - ((_835 || (_813 == 0.0f)) ? 0.0f : (_833 * _813));
    float _850 = (-0.0f) - ((_835 || (_809 == 0.0f)) ? 0.0f : (_833 * _809));
    bool _853 = _577 == 0.0f;
    float _871 = f16tof32(32767u & _771);
    float _872 = mad(_871, mad(_801, _791, _850), (_853 || _819) ? 0.0f : (_577 * _791));
    float _875 = mad(_871, mad(_801, _790, _846), (_853 || _795) ? 0.0f : (_577 * _790));
    float _876 = mad(_871, mad(_801, _792, _848), (_853 || _823) ? 0.0f : (_577 * _792));

    bool _882 = _872 == 0.0f;
    float _893 = _754.x + mad(_733.x, _876, mad(_712.x, _875, ((_691.x == 0.0f) || _882) ? 0.0f : (_691.x * _872)));
    float _894 = _754.w + mad(_733.w, _876, mad(_712.w, _875, ((_691.w == 0.0f) || _882) ? 0.0f : (_691.w * _872)));
    bool _1118 = false;
    if (abs(_893) < _894)
    {
        float _909 = _754.y + mad(_733.y, _876, mad(_712.y, _875, ((_691.y == 0.0f) || _882) ? 0.0f : (_691.y * _872)));
        float _910 = _754.z + mad(_733.z, _876, mad(_712.z, _875, ((_691.z == 0.0f) || _882) ? 0.0f : (_691.z * _872)));
        _1118 = (abs(_909) < _894) && (0.0f <= _910);
    }
    bool _1120;
    if (_75.w != 0u)
    {
        _1120 = _1118;
    }
    else
    {
        float _1053 = mad(_c964.x, _876, mad(_c952.x, _875, ((_c940.x == 0.0f) || _882) ? 0.0f : (_c940.x * _872)));
        float _1054 = mad(_c964.y, _876, mad(_c952.y, _875, ((_c940.y == 0.0f) || _882) ? 0.0f : (_c940.y * _872)));
        float _1061 = abs(mad(_c977.x, _1053, _c1015.x));
        float _1062 = abs(mad(_c977.y, _1054, _c1015.y));
        uint _1064 = asuint(_1061), _1065 = asuint(_1062);
        float _1071 = (((_1064 | _1065) & 2147483647u) == 0u) ? asfloat(_1064 & _1065) : max(_1061, _1062);
        float _1073 = abs(mad(_c1002.x, _1053, _c1040.x));
        float _1074 = abs(mad(_c1002.y, _1054, _c1040.y));
        uint _1076 = asuint(_1073), _1077 = asuint(_1074);
        float _1083 = (((_1076 | _1077) & 2147483647u) == 0u) ? asfloat(_1076 & _1077) : max(_1073, _1074);
        float _1085 = abs(mad(_c989.x, _1053, _c1027.x));
        float _1086 = abs(mad(_c989.y, _1054, _c1027.y));
        uint _1088 = asuint(_1085), _1089 = asuint(_1086);
        float _1095 = (((_1088 | _1089) & 2147483647u) == 0u) ? asfloat(_1088 & _1089) : max(_1085, _1086);
        uint _1098 = asuint(_1071) | asuint(_1095);
        float _1102 = ((_1098 & 2147483647u) == 0u) ? asfloat(_1098) : min(_1071, _1095);
        uint _1105 = asuint(_1102) | asuint(_1083);
        _1120 = 1.0f > mad(((_1105 & 2147483647u) == 0u) ? asfloat(_1105) : min(_1102, _1083), 16.666667938232421875f, -7.0f);
    }

    if (!(_1118 ? _1120 : (_1120 && _1119)))
    {
        float _1141 = 0.00999999977648258209228515625f * _871;
        // Clamp the ray start to +0 but keep NaN for the ordered interval test.
        float _1144 = (_1141 > 0.0f || isnan(_1141)) ? _1141 : 0.0f;
        float3 _rayOrg = float3(_872, _875, _876);
        bool _rayValid = _lightDirValid && (_1144 <= _1145) && !any(isnan(_rayOrg));

        bool _hit = false;
        if (_rayValid)
        {
            RayDesc _ray = { _rayOrg, _1144, _lightDir, _1145 };
            if (_1119)
            {
                // Wave-uniform s9 == 0: site 3 against structure view 1 alone.
                RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH | RAY_FLAG_CULL_BACK_FACING_TRIANGLES | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> _q;
                _q.TraceRayInline(_40, 21u, 64u, _ray);
                _q.Proceed();
                _hit = (_q.CommittedStatus() == 1u);
            }
            else
            {
                // Wave-uniform s9 != 0: site 1 against structure view 0, then site 2 on miss when !_1120.
                RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> _q1;
                _q1.TraceRayInline(_39, 5u, 128u, _ray);
                _q1.Proceed();
                _hit = (_q1.CommittedStatus() == 1u);
                if (!_hit && !_1120)
                {
                    RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH | RAY_FLAG_CULL_BACK_FACING_TRIANGLES | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> _q2;
                    _q2.TraceRayInline(_40, 21u, 64u, _ray);
                    _q2.Proceed();
                    _hit = (_q2.CommittedStatus() == 1u);
                }
            }
        }
        if (_hit)
        {
            _outBuf[_768] = asfloat(_771 | 32768u).xxxx;
        }
    }
}

[WaveSize(32)]
[numthreads(32, 1, 1)]
void main(SPIRV_Cross_Input stage_input)
{
    gl_WorkGroupID = stage_input.gl_WorkGroupID;
    gl_LocalInvocationIndex = stage_input.gl_LocalInvocationIndex;
    comp_main();
}

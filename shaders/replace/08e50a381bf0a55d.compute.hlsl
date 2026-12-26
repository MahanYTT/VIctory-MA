// 08e50a381bf0a55d, compute: RaytraceVBuffer_RayBinning_ShaderBinning_Shared, the V-buffer of traced
// hits (32-bit node-test form, no far structure).
//
// The layer's translation of the console program, turned into HLSL with its walks of the console's
// ray-tracing structure left in (dxil-spirv, then SPIRV-Cross),
// with its bindings restored as the translation makes them (README "Bindings": heap views through
// ResourceDescriptorHeap typed as the translation's handles, at the slots the translation reads from the
// table lists, t252 space1; user data b0 space0 20 dwords; [WaveSize(32)] [numthreads(32, 1, 1)]), and
// these changes, each marked where it is (after its binned-ray prologue the program is
// 0fa0a1fcb90a8d21's, converted the same way):
// - the three walks (sites 1-3) are host ray
//   queries of structure views 0 and 1, t248 and t249 space1 (08e50a381bf0a55d.compute.views). Each takes
//   the ray the code holds at the walk's entry: origin o + 0 d (sites 1, 2) or o (site 3), direction d
//   (_830, _826, _834), t min 0, t max 10000. The roots before them (header +48) are the constant 1; the
//   walks' group-shared stack is not declared.
//   - site 1 (path A, _189 == 2): view 0 (table at root parameter 1, dword 32; console +0x80).
//     RAY_FLAG_CULL_BACK_FACING_TRIANGLES (the console's cull multiplier 1), mask _800, 0xC5 on this path
//     (the console tests instance +48 & mask << 24). A non-opaque candidate in [0, the committed t) runs
//     the console's body (family A: the record R & 0x1000 / 0x800 / bit 9 / 0x3C000, the alpha test through
//     the record's UV buffer and texture) inside the Proceed() loop and commits where its decision _10671
//     is -1; the records it keeps (_8218, _8226, _8234, _8236, _8242, _8244, _8246 and the alpha counter
//     _8248) are carried from candidate to candidate. Opaque candidates commit as the walk's opaque path
//     does. After X the code reads: _10951 the committed t (10000 on a miss), _10950 the kind (0xFE front,
//     0xFF back; 0 on a miss), _10957/_10954 the barycentrics I/J, _10952/_10958 the triangle and instance
//     pointers (1 on a hit, 0 on a miss), the records (_10949, _10953, _10955, _10956, _10959-_10961) and the
//     iteration count _10948 (rq1_n); _10962 is walk state no code reads;
//   - site 2 (path B): the same view, flags, ray and t range; mask _800, 0xD5 on this path; the body is
//     family B (R & 0x200 / 0x800 / 0x3C000), decision _5074, records _2785, _2797, _2803, _2805, _2809,
//     _2811 and the counter _2813. After X: _5343 t, _5342 kind, _5344/_5347 I/J, _5346/_5350 the pointers,
//     the records (_5341, _5345, _5348, _5349, _5351, _5352), the count _5340 (rq2_n); _5353 is walk state;
//   - site 3: view 1 (dword 56; console +0xE0). RAY_FLAG_FORCE_NON_OPAQUE (the console's opacity is the
//     constant 2; its cull multiplier 0: no culling), mask 0xFF (the console tests instance +48 >
//     0xFFFFFF). Its inline body, for a candidate in [0, the committed t): a front face (kind 0xFE) is not
//     taken and lowers the nearest front t _14406; a back face commits. After X the code reads _17079 the
//     committed t, _17080 the front t, _17081 the count (rq3_n) and _17082 the triangle pointer (1 on a hit;
//     _17083 is walk state);
//     nothing reads structure memory after it;
// - in the bodies of sites 1 and 2 the wave's candidate instance (console s73, s79: the 32-bit form walks
//   the top level with the whole wave) is each lane's own candidate: its pointer (_6724, _1271) and the
//   candidate triangle pointer (_8229, _2794) are 1, and every read through the instance's address is the
//   candidate's field: instance +48 InstanceID, +52 contribution, +60 base 0, triangle +48
//   GeometryIndex << 8, +52/+56 PrimitiveIndex. The candidate's t, barycentrics and kind are the query's
//   (kind 0xFE for a front face);
// - in those bodies the UV buffer is read through the lane's own record +16 (_10204, _4376) and, in site 1,
//   the vertex stride from the lane's own UV buffer header +12 (_10230), not the first active lane's: on the
//   console a wave's lanes are in one instance, on the host they are not; the console's waterfall loops over
//   the wave's textures (the texture size reads) are one read of the lane's own texture;
// - the structure reads after sites 1 and 2 are the committed hit's fields: instance +52 contribution, +60
//   base 0, +112 InstanceIndex, +0/+16/+32 the rows of ObjectToWorld3x4 (the three dwords of each the code
//   reads), triangle +48 GeometryIndex << 8, +52/+56 PrimitiveIndex; the header +60 word is 8355711 and the
//   triangle +60 order byte 0x09, as 6d7fe7745ab9c6d8 gives them (the vertices used as read, slot s holding
//   vertex s);
// - the hit triangle's vertex reads after sites 1 and 2 are the layer's copy of the committed hit's triangle
//   (.views "positions"): the branch (the position test, console `4 > (7 & pointer)`) is taken when the
//   committed hit's instance has a copy that holds its (geometry, primitive), and the console's three loads,
//   at 12 x slot with the order byte 0x09, are the copy's vertices: the load through the order byte's bits
//   1:0 vertex 1 (+12), the 66072 term vertex 0 (+0), bits 3:2 vertex 2 (+24). The normal, the instance
//   transform and the facing test are the title's code. It also counts lanes (u252, from byte 34000; README
//   "Ray tracing"): blocks 0 (site 1) and 1 (site 2), 12 and 13 the facing test;
// - the title's stop: each walk counts its passes per lane (console v21 at sites 1 and 2, v31 at site 3: 0 at
//   E, one more at each top-level pass of the wave and at each of the lane's bottom-level node tests) and,
//   after each bottom-level node test, leaves the walk with its committed hit as it stands where the cap is
//   <= the count (`v_cmp_le_u32 s67, count`: site 1 0x1E4C, site 2 0x35B4, site 3 0x61B4; s67 = cb +0x1AC,
//   _1005, which the title sets to 0xFFFF). Each candidate loop counts per lane, one per candidate from 0
//   (rq1_n, rq2_n, rq3_n), and before a candidate's body ends the query (Abort()) and leaves where _1005 <=
//   the count, so a capped lane has run as many bodies as the cap, as on the console. The count is the walk's
//   count at X (_10948, _5340, _17081), which the code after tests against _1005 as the title does (0x3714,
//   0x3DD0, 0x6294: a capped lane takes the hit path); the all-ones flag the walk sets at the compare is read
//   only inside the walk. A pass of the console's walk is a node visit and a pass of the loop a candidate,
//   and a ray has at most as many candidates as node visits (unless the host offers a triangle twice, which
//   D3D allows), so this stop never ends a ray the console would not have ended; it may let one go on that
//   the console would have ended. The translator's cap flags (false at sites 1 and 2, site 3's the one it
//   came in with) are its guard on the walks' loops, which the queries do not have;
// - the title memory by address (t254, t255, u253), which only the walks and the reads above used, is not
//   declared: no memory_copy_* call is left.
// The rest is the translation as it came: every name is a number of the decompile; the program's stores,
// their targets and their count are the translation's.
//
// Not established:
// - that the host's facing (CandidateTriangleFrontFace, with the instance's flags) and back-face culling
//   are the console's kind and cull test for every instance state word (its bits 1 and 2-3): the same
//   identification as 6d7fe7745ab9c6d8's;
// - the candidates come in another order than the console's walk visits them: the records the bodies keep
//   and site 3's nearest front t depend on that order as the console's own do.


// Force all geometry opaque on hardware traversal to prevent RTX 0x887A0005/0x887A0006 hangs.
uint force_opaque(uint f) { return (f & ~2u) | 1u; }

static uint _591;

bool is_nonfinite_bits(float v)
{
    return (asuint(v) & 0x7F800000u) == 0x7F800000u;
}

bool any_nonfinite3(float3 v)
{
    return is_nonfinite_bits(v.x) || is_nonfinite_bits(v.y) || is_nonfinite_bits(v.z);
}

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
// The host top level of structure view 0 (table at root parameter 1, dword 32, console +0x80: sites 1, 2).
RaytracingAccelerationStructure scene0 : register(t248, space1);
// The host top level of structure view 1 (table at root parameter 1, dword 56, console +0xE0: site 3).
RaytracingAccelerationStructure scene1 : register(t249, space1);
// The layer's copies of its bottom levels' triangle positions (crates/victory-gpu/src/rt.rs, Range):
// a copy is dword 0 the geometries G, dwords 1..G each geometry's first triangle, dword G + 1 the
// triangles, then from byte 4 (G + 2) 36 bytes a triangle: its vertices' float3 in index order,
// in the bottom level's space. Read only.
RWByteAddressBuffer rt_pool : register(u254, space1);
// The instance array of the top level at t248: per instance index, the pool offset of the copy of
// its bottom level, or all ones. Read only.
RWByteAddressBuffer rt_instances0 : register(u248, space1);
// The counters: from byte RT_COUNTS_AT, block b (0 site 1, 1 site 2) at dword 3b lanes at its
// position test, 3b + 1 lanes with positions, 3b + 2 normals of length 0; dword 12 lanes at the
// facing test, 13 lanes passing it.
RWByteAddressBuffer rt_counts : register(u252, space1);
#define RT_NONE 4294967295u
#define RT_COUNTS_AT 34000u
// The pool address of triangle `primitive` of geometry `geometry` in the copy at `copy`, or
// RT_NONE (no copy, or no such triangle in it).
uint rt_triangle(uint copy, uint geometry, uint primitive)
{
    if (copy == RT_NONE)
        return RT_NONE;
    uint geometries = rt_pool.Load(copy);
    if (geometry >= geometries)
        return RT_NONE;
    uint2 first = rt_pool.Load2(copy + 4u + 4u * geometry);
    if (primitive >= first.y - first.x)
        return RT_NONE;
    return copy + 4u * (geometries + 2u) + 36u * (first.x + primitive);
}
// Diagnostic builds add the active lanes where `lanes` holds to counter `i`, once a wave.
void rt_count(uint i, bool lanes)
{
#ifdef VICTORY_RT_COUNTS
    uint n = WaveActiveCountBits(lanes);
    if (WaveIsFirstLane() && n != 0u)
    {
        uint was;
        rt_counts.InterlockedAdd(RT_COUNTS_AT + 4u * i, n, was);
    }
#endif
}
cbuffer _63_65 : register(b0, space0)
{
    float4 _65_m0[5] : packoffset(c0);
};

SamplerState _68 : register(s0, space0);
SamplerState _69 : register(s1, space0);

// The views the code takes from the view heap by index, typed as the translation's handles.
Buffer<float4> heap_Buffer_float4(uint i) { Buffer<float4> r = ResourceDescriptorHeap[i]; return r; }
ByteAddressBuffer heap_ByteAddressBuffer(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
RWBuffer<float4> heap_RWBuffer_float4(uint i) { RWBuffer<float4> r = ResourceDescriptorHeap[i]; return r; }
RWByteAddressBuffer heap_RWByteAddressBuffer(uint i) { RWByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
RWTexture2D<float4> heap_RWTexture2D_float4(uint i) { RWTexture2D<float4> r = ResourceDescriptorHeap[i]; return r; }
Texture2D<float4> heap_Texture2D_float4(uint i) { Texture2D<float4> r = ResourceDescriptorHeap[i]; return r; }

static uint3 gl_WorkGroupID;
static uint gl_LocalInvocationIndex;
struct SPIRV_Cross_Input
{
    uint3 gl_WorkGroupID : SV_GroupID;
    uint gl_LocalInvocationIndex : SV_GroupIndex;
};


uint2 spvTextureSize(Texture2D<float4> Tex, uint Level, out uint Param)
{
    uint2 ret;
    Tex.GetDimensions(Level, ret.x, ret.y, Param);
    return ret;
}

uint spvPackHalf2x16(float2 value)
{
    uint2 Packed = f32tof16(value);
    return Packed.x | (Packed.y << 16);
}

float2 spvUnpackHalf2x16(uint value)
{
    return f16tof32(uint2(value & 0xffff, value >> 16));
}

void comp_main()
{
    uint4 _152 = asuint(_65_m0[3u]);
    uint _163 = WaveGetLaneIndex();
    uint4 _168 = asuint(_65_m0[1u]);
    uint _169 = _168.y;
    uint _189 = _168.z;
    uint _195 = WaveReadLaneFirst(asuint(heap_Buffer_float4(min(WaveReadLaneFirst(table_lists.Load<uint>(min((((_169 + 64u) >> 5u) << 2u), 2147483584u))), 999999u)).Load(min((gl_WorkGroupID.x + _152.x), 134217727u)).x));
    bool _201 = ((_195 >> 27u) + 4294967295u) >= _163;
    uint _202 = _168.x;
    uint _203 = _152.y;
    uint _204 = _152.z;
    uint _205 = _152.w;
    uint4 _208 = asuint(_65_m0[2u]);
    uint4 _214 = asuint(_65_m0[4u]);
    // Hoist dispatch-uniform constant-buffer descriptors above divergent control flow.
    uint _574 = min((((_202 + 4128u) >> 5u) << 2u), 2147483584u);
    uint tbl_4128_raw = WaveReadLaneFirst(table_lists.Load<uint>(_574));
    bool tbl_4128_hi = (tbl_4128_raw >> 31u) != 0u;
    uint tbl_4128_base = tbl_4128_hi ? (tbl_4128_raw << 4u) : 0u;
    ByteAddressBuffer cb_4128 = heap_ByteAddressBuffer(min(tbl_4128_hi ? 606783u : tbl_4128_raw, 999999u));
    uint tbl_672_raw = WaveReadLaneFirst(table_lists.Load<uint>(min((((_169 + 672u) >> 5u) << 2u), 2147483584u)));
    bool tbl_672_hi = (tbl_672_raw >> 31u) != 0u;
    uint tbl_672_base = tbl_672_hi ? (tbl_672_raw << 4u) : 0u;
    ByteAddressBuffer cb_672 = heap_ByteAddressBuffer(min(tbl_672_hi ? 606783u : tbl_672_raw, 999999u));
    uint _240;
    uint _241;
    if (_201)
    {
        uint _235 = asuint(heap_Buffer_float4(min(WaveReadLaneFirst(table_lists.Load<uint>(min((((_169 + 96u) >> 5u) << 2u), 2147483584u))), 999999u)).Load(min(((_195 & 134217727u) + _163), 134217727u)).x);
        _240 = 65535u & _235;
        _241 = _235 >> 16u;
    }
    else
    {
        _240 = 0u;
        _241 = 0u;
    }
    uint _18489;
    uint _18490;
    if (_201)
    {
        bool _256 = _189 == 0u;
        bool _257 = _189 != 0u;
        float4 _258 = heap_RWTexture2D_float4(min(WaveReadLaneFirst(table_lists.Load<uint>(min((((_169 + 640u) >> 5u) << 2u), 2147483584u))), 999999u))[uint2(_240, _241)].xxxx;
        uint _262 = asuint(_258.x);
        uint _off_a = min(_189, 2u) * 16u;
        uint _336 = cb_4128.Load(min(tbl_4128_base + _off_a, 2147483584u) & ~3u);
        uint _409 = cb_4128.Load(min(tbl_4128_base + _off_a + 48u, 2147483584u) & ~3u);
        uint _519;
        uint _520;
        if (asfloat(_336) == asfloat(_409))
        {
            _519 = _241;
            _520 = _240;
        }
        else
        {
            uint _415 = (_189 << 4u) | 8u;
            uint _417 = (_189 + 3u) << 4u;
            float _465 = asfloat(cb_4128.Load(min(tbl_4128_base + ((_415 + 4u) & 4294967292u), 2147483584u) & ~3u)) * asfloat(cb_4128.Load(min(tbl_4128_base + ((_417 + 4u) & 4294967292u), 2147483584u) & ~3u));
            float _466 = asfloat(cb_4128.Load(min(tbl_4128_base + (_415 & 4294967292u), 2147483584u) & ~3u)) * asfloat(cb_4128.Load(min(tbl_4128_base + (_417 & 4294967292u), 2147483584u) & ~3u));
            uint _470 = (_189 + 32u) << 4u;
            uint _490 = uint(round(_465)) * _241;
            uint _491 = uint(round(_466)) * _240;
            uint _494 = 1013904223u + (_490 * 1664525u);
            uint _498 = 1013904223u + ((_494 + _491) * 1664525u);
            uint _501 = (_498 * 1664525u) + _494;
            uint _503 = (_501 >> 16u) ^ _501;
            uint _506 = ((_498 >> 16u) ^ _498) + (_503 * 1664525u);
            uint _508 = (_506 * 1664525u) + _503;
            _519 = (1u & (((_508 >> 16u) ^ _508) + cb_4128.Load(min(tbl_4128_base + ((_470 + 4u) & 4294967292u), 2147483584u) & ~3u))) + _490;
            _520 = (1u & (((_506 >> 16u) ^ _506) + cb_4128.Load(min(tbl_4128_base + (_470 & 4294967292u), 2147483584u) & ~3u))) + _491;
        }
        uint _19871;
        uint _19877;
        if (4294967295u != _262)
        {
            uint _524 = _262 >> 30u;
            uint _19870;
            uint _19876;
            if ((1u == (1u & (_262 >> 29u))) || (0u == (2u & _524)))
            {
                _19870 = 65535u;
                _19876 = 65535u;
            }
            else
            {
                uint _535 = min((((_169 + 192u) >> 5u) << 2u), 2147483584u);
                uint _540 = WaveReadLaneFirst(table_lists.Load<uint>(_535));
                uint _541 = min(_540, 999999u);
                uint _551 = WaveReadLaneFirst(view_shifts.Load<uint>(min(min(_540, 2097151u) << 2u, 2147483584u)));
                ByteAddressBuffer cb_541 = heap_ByteAddressBuffer(_541);
                uint _590_byte = min(tbl_4128_base + 704u, 2147483584u) & ~3u;
                uint3 _602_yzw = (_590_byte <= 2147483572u)
                    ? cb_4128.Load3(_590_byte + 4u)
                    : uint3(cb_4128.Load(_590_byte + 4u), cb_4128.Load(_590_byte + 8u), cb_4128.Load(_590_byte + 12u));
                bool _610 = _189 == 2u;
                float _614 = 0.5f + float(_519);
                float _618 = 0.00024420025874860584735870361328125f * float(4095u & _262);
                float _620 = 0.00024420025874860584735870361328125f * float((_262 >> 12u) & 4095u);
                bool _621 = _189 == 1u;
                bool _622 = 3u == _524;
                float _625 = mad(_618, 2.0f, -1.0f);
                float _628 = mad(_620, 2.0f, -1.0f);
                float4 _655 = heap_Texture2D_float4(min(WaveReadLaneFirst(table_lists.Load<uint>(min((((_169 + 320u) >> 5u) << 2u), 2147483584u))), 999999u)).Load(int3(uint2(_240, _241), 0u));
                float _657 = _655.x;
                uint _658 = asuint(_657);
                float _731 = 0.5f + float(_520);
                float _733 = (1.0f - abs(_625)) - abs(_628);
                float _747 = saturate(-_733);
                float _751 = -_747;
                uint _754 = 134217728u & _262;
                uint4 _m0, _m1;
                uint _m2;
                float2 _inv_res;
                if (((_551 & 3u) == 0u) && (_551 <= (2147483584u - 80u)))
                {
                    _m0 = cb_541.Load4(_551 + 16u);
                    _m1 = cb_541.Load4(_551 + 32u);
                    _m2 = cb_541.Load(_551 + 48u);
                    _inv_res = asfloat(cb_541.Load2(_551 + 76u));
                }
                else
                {
                    uint _o16 = 16u + _551, _o20 = 20u + _551, _o24 = 24u + _551, _o28 = 28u + _551;
                    uint _o32 = 32u + _551, _o36 = 36u + _551, _o40 = 40u + _551, _o44 = 44u + _551;
                    uint _o48 = 48u + _551, _o76 = 76u + _551, _o80 = 80u + _551;
                    _m0 = uint4(
                        cb_541.Load(min(((_o16 < _551) ? 16u : _o16), 2147483584u) & ~3u),
                        cb_541.Load(min(((_o20 < _551) ? 20u : _o20), 2147483584u) & ~3u),
                        cb_541.Load(min(((_o24 < _551) ? 24u : _o24), 2147483584u) & ~3u),
                        cb_541.Load(min(((_o28 < _551) ? 28u : _o28), 2147483584u) & ~3u));
                    _m1 = uint4(
                        cb_541.Load(min(((_o32 < _551) ? 32u : _o32), 2147483584u) & ~3u),
                        cb_541.Load(min(((_o36 < _551) ? 36u : _o36), 2147483584u) & ~3u),
                        cb_541.Load(min(((_o40 < _551) ? 40u : _o40), 2147483584u) & ~3u),
                        cb_541.Load(min(((_o44 < _551) ? 44u : _o44), 2147483584u) & ~3u));
                    _m2 = cb_541.Load(min(((_o48 < _551) ? 48u : _o48), 2147483584u) & ~3u);
                    _inv_res = asfloat(uint2(
                        cb_541.Load(min(((_o76 < _551) ? 76u : _o76), 2147483584u) & ~3u),
                        cb_541.Load(min(((_o80 < _551) ? 80u : _o80), 2147483584u) & ~3u)));
                }
                float _756 = _inv_res.y * _614;
                float _757 = _inv_res.x * _731;
                float _758 = _625 + ((0.0f <= _625) ? _751 : _747);
                float _759 = _628 + ((0.0f <= _628) ? _751 : _747);
                uint _760 = _610 ? _602_yzw.z : (_621 ? _602_yzw.y : _602_yzw.x);
                float _763 = mad(_756, -2.0f, 1.0f);
                float _765 = mad(_757, 2.0f, -1.0f);
                uint _769 = _760 & 255u;
                uint _777 = (_760 >> 8u) & 255u;
                float _786 = mad(asfloat(_m0.w), _765, mad(asfloat(_m1.x), _763, asfloat(_m1.y)));
                float _787 = mad(asfloat(_m0.x), _765, mad(asfloat(_m0.y), _763, asfloat(_m0.z)));
                float _788 = mad(asfloat(_m1.z), _765, mad(asfloat(_m1.w), _763, asfloat(_m2)));
                bool _794 = 0u == (268435456u & _262);
                uint _800 = _610 ? 197u : 213u;
                float3 _dir_raw = float3(_758, _759, _733);
                float3 _dir_in = _dir_raw * rsqrt(dot(_dir_raw, _dir_raw));
                float _805 = _dir_in.x;
                float _801 = _dir_in.y;
                float _804 = _dir_in.z;
                float3 _pos_ws = float3(_787, _786, _788);
                float3 _n_unit = _pos_ws * rsqrt(dot(_pos_ws, _pos_ws));
                float _810 = -_n_unit.x;
                float _808 = -_n_unit.y;
                float _812 = -_n_unit.z;
                float3 _rq_d = reflect(_n_unit, _dir_in);
                float _830 = _rq_d.x;
                float _826 = _rq_d.y;
                float _834 = _rq_d.z;
                float3 _hit_ws = _pos_ws * _657;
                float3 _rq_o = mad(-0.0005000000237487256526947021484375f, _hit_ws, _hit_ws);
                float _848 = _rq_o.x;
                float _851 = _rq_o.y;
                float _854 = _rq_o.z;
                bool _862 = _622 ? false : (_257 ? false : (!(0u == _754)));
                float _871 = float(_862 ? min(_777, 1u) : _777);
                float _872 = rcp(spvUnpackHalf2x16((_760 >> 16u) & 65535u).x);
                float _873 = float(_862 ? min(_769, 1u) : _769) - _871;
                uint _879 = uint(ceil(mad(_873, saturate(_657 * _872), _871)));
                uint _915 = 0u;
                if (!((1u == (1u & (_262 >> 27u))) ? (!(0u != _879)) : true))
                {
                    uint _w608 = cb_4128.Load((min(tbl_4128_base + 608u, 2147483584u) & ~3u) + 8u);
                    _915 = ((((1u << (_189 & 31u)) & _w608) & 2147483647u) != 0u) ? 4294967295u : 0u;
                }
                uint _1005 = cb_4128.Load((min(tbl_4128_base + 416u, 2147483584u) & ~3u) + 12u);
                uint _1010 = min((((_202 + 576u) >> 5u) << 2u), 2147483584u);
                // Unified opaque hardware RayQuery path (merges former Site 1 & Site 2).
                uint _12166 = 0u;
                uint _12167 = 31u;
                uint _12168 = 4294967295u;
                uint _12169 = _879;
                uint _12170 = 0u;
                uint _12171 = 4294967295u;
                uint _12172 = 0u;
                uint _12173 = 4294967295u;
                uint _12174 = 0u;
                uint _12175 = 4294967295u;
                uint _12176 = 3212836864u;
                uint _12177 = 0u;
                uint _12178 = 0u;
                uint _12179 = 0u;
                uint _12180 = 0u;
                uint _12181 = 0u;
                uint _12182 = 0u;
                bool _19689 = true;
                bool _20617 = false;
                if (!any_nonfinite3(_rq_o))
                {
                    bool _rq_hit = false;
                    float _rq_t = 10000.0f;
                    float2 _rq_bary = float2(0.0f, 0.0f);
                    bool _rq_front = false;
                    uint _rq_contrib = 0u;
                    uint _rq_index = 0u;
                    uint _rq_geom = 0u;
                    uint _rq_prim = 0u;
                    float3x3 _rq_o2w = (float3x3)0;
                    if (!any_nonfinite3(_rq_d))
                    {
                        RayDesc rq_ray = { _rq_o, 0.0f, _rq_d, 10000.0f };
                        RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_CULL_BACK_FACING_TRIANGLES | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> rq;
                        rq.TraceRayInline(scene0, force_opaque(RAY_FLAG_NONE), _800, rq_ray);
                        rq.Proceed();
                        if (rq.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
                        {
                            _rq_hit = true;
                            _rq_t = rq.CommittedRayT();
                            _rq_bary = rq.CommittedTriangleBarycentrics();
                            _rq_front = rq.CommittedTriangleFrontFace();
                            _rq_contrib = rq.CommittedInstanceContributionToHitGroupIndex();
                            _rq_index = rq.CommittedInstanceIndex();
                            _rq_geom = rq.CommittedGeometryIndex();
                            _rq_prim = rq.CommittedPrimitiveIndex();
                            float3x4 _o2w = rq.CommittedObjectToWorld3x4();
                            _rq_o2w = float3x3(_o2w[0].xyz, _o2w[1].xyz, _o2w[2].xyz);
                        }
                    }
                    const bool _cap0 = (_1005 == 0u);
                    _12179 = uint(10000.0f <= _rq_t);
                    if (_rq_hit || _cap0)
                    {
                        if (_rq_hit)
                        {
                            const uint _rt_cnt_base = _610 ? 0u : 3u;
                            const uint _tri = rt_triangle(rt_instances0.Load(4u * _rq_index), _rq_geom, _rq_prim);
                            const bool _has_tri = (_tri != RT_NONE);
                            rt_count(_rt_cnt_base + 0u, true);
                            rt_count(_rt_cnt_base + 1u, _has_tri);
                            if (_has_tri)
                            {
                                const uint4 _p0 = rt_pool.Load4(_tri);
                                const uint4 _p1 = rt_pool.Load4(_tri + 16u);
                                const uint _p2 = rt_pool.Load(_tri + 32u);
                                const float3 _v0 = asfloat(_p0.xyz);
                                const float3 _v1 = asfloat(uint3(_p0.w, _p1.xy));
                                const float3 _v2 = asfloat(uint3(_p1.zw, _p2));
                                const float3 _raw_n = cross(_v1 - _v0, _v2 - _v0);
                                rt_count(_rt_cnt_base + 2u, !(dot(_raw_n, _raw_n) > 0.0f));
                                const float3 _e1 = normalize(_v1 - _v0);
                                const float3 _e2 = normalize(_v2 - _v0);
                                const float3 _n_obj = normalize(cross(_e1, _e2));
                                const float3 _n_ws = mul(_rq_o2w, _n_obj);
                                const float _s = _rq_front ? 1.0f : -1.0f;
                                // Preserves exact swizzle: _12180 = y, _12181 = x, _12182 = z.
                                _12180 = asuint(_s * _n_ws.y);
                                _12181 = asuint(_s * _n_ws.x);
                                _12182 = asuint(_s * _n_ws.z);
                            }
                        }
                        _12168 = _cap0 ? 1023u : _rq_geom;
                        _12169 = _cap0 ? (_203 & 4294967040u) : 56u;
                        _12171 = _cap0 ? 4294967295u : (65535u & _rq_index);
                        _12172 = _rq_hit ? asuint(_rq_bary.y) : 0u;
                        _12173 = _rq_hit ? ((_rq_geom & 16777215u) + (16777215u & _rq_contrib)) : 0u;
                        _12174 = _cap0 ? 0u : uint(_rq_front);
                        _12175 = _cap0 ? 4294967295u : _rq_prim;
                        _12176 = _cap0 ? 3212836864u : asuint(_rq_t);
                        _12177 = 1u;
                        _12178 = _rq_hit ? asuint(_rq_bary.x) : 0u;
                    }
                    else
                    {
                        _12169 = 0u;
                    }
                }
                bool _19687;
                uint _19869;
                uint _19875;
                if (_19689)
                {
                    uint _12186 = min((((_202 + 640u) >> 5u) << 2u), 2147483584u);
                    uint _12191 = min((((_202 + 800u) >> 5u) << 2u), 2147483584u);
                    uint _12196 = min((((_169 + 384u) >> 5u) << 2u), 2147483584u);
                    bool _12198 = _189 != 2u;
                    uint _12762 = _12169;
                    bool _20619 = _20617;
                    bool _19717 = true;
                    uint _19868;
                    uint _19874;
                    bool _20628;
                    if (_19717)
                    {
                        bool _12763 = 0u == _12177;
                        bool _12764 = 1023u == _12168;
                        uint _12786;
                        uint _12787;
                        uint _12788;
                        uint _12789;
                        uint _12790;
                        uint _12791;
                        uint _12792;
                        if (_12763 ? false : (!_12764))
                        {
                            _12786 = asuint(_810);
                            _12787 = asuint(_808);
                            _12788 = asuint(_812);
                            _12789 = _519;
                            _12790 = _520;
                            _12791 = _12762;
                            _12792 = _12176;
                        }
                        else
                        {
                            _12786 = cb_4128.Load(min(tbl_4128_base + 624u, 2147483584u) & ~3u);
                            _12787 = 65535u;
                            _12788 = 0u;
                            _12789 = 3212836864u;
                            _12790 = 3212836864u;
                            _12791 = 0u;
                            _12792 = 3212836864u;
                        }
                        uint _17900;
                        uint _17901;
                        uint _17902;
                        uint _17903;
                        uint _17904;
                        uint _17905;
                        uint _17906;
                        uint _17907;
                        bool _19721;
                        bool _20627;
                        if (_12763 || _12764)
                        {
                            _17900 = _658;
                            _17901 = _12786;
                            _17902 = _12787;
                            _17903 = _12788;
                            _17904 = _12789;
                            _17905 = _12790;
                            _17906 = _12791;
                            _17907 = _12179;
                            _20627 = _20619;
                            _19721 = true;
                        }
                        else
                        {
                            uint _12812 = cb_4128.Load(min(tbl_4128_base + 384u, 2147483584u) & ~3u);
                            uint _12832 = min(tbl_672_base + 352u, 2147483584u) >> 2u;
                            float4 _12845 = asfloat(cb_672.Load4(_12832 * 4u));
                            uint _12852 = min(tbl_672_base + 368u, 2147483584u) >> 2u;
                            float4 _12865 = asfloat(cb_672.Load4(_12852 * 4u));
                            uint _12872 = min(tbl_672_base + 384u, 2147483584u) >> 2u;
                            float4 _12885 = asfloat(cb_672.Load4(_12872 * 4u));
                            uint _12893 = min(tbl_672_base + 400u, 2147483584u) >> 2u;
                            float4 _12906 = asfloat(cb_672.Load4(_12893 * 4u));
                            float _12911 = asfloat(_12792);
                            float _12912 = _830 * _12911;
                            float _12913 = _12912 + _848;
                            float _12914 = _834 * _12911;
                            float _12915 = _12914 + _854;
                            uint _12920 = (12616645u * ((_12790 << 8u) >> 8u)) + 1013904223u;
                            uint _12924 = (12616645u * ((_12789 << 8u) >> 8u)) + 1013904223u;
                            float _12925 = _826 * _12911;
                            float _12926 = _12925 + _851;
                            float _12928 = _12845.w * _12913;
                            float _12930 = _12845.x * _12913;
                            float _12932 = _12845.y * _12913;
                            uint _12933 = 1013904223u + (((_12812 & 8u) & 16777215u) * 12616645u);
                            float _12934 = _12865.w * _12926;
                            float _12935 = _12934 + _12928;
                            uint _12937 = (_12924 << 8u) >> 8u;
                            uint _12939 = (_12933 << 8u) >> 8u;
                            uint _12941 = (_12937 * _12939) + _12920;
                            float _12942 = _12865.x * _12926;
                            float _12943 = _12942 + _12930;
                            float _12944 = _12865.y * _12926;
                            float _12945 = _12944 + _12932;
                            float _12946 = _12845.z * _12913;
                            float _12947 = _12885.w * _12915;
                            float _12948 = _12947 + _12935;
                            uint _12950 = (_12941 << 8u) >> 8u;
                            uint _12952 = (_12950 * _12939) + _12924;
                            float _12954 = _12885.x * _12915;
                            float _12955 = _12954 + _12943;
                            float _12956 = _12865.z * _12926;
                            float _12957 = _12956 + _12946;
                            float _12958 = _12885.y * _12915;
                            float _12959 = _12958 + _12945;
                            uint _12963 = (_12950 * ((_12952 << 8u) >> 8u)) + _12933;
                            float _12966 = _12906.w + _12948;
                            float _12968 = _12885.z * _12915;
                            float _12969 = _12968 + _12957;
                            float _12972 = _12906.y + _12959;
                            float _12973 = 0.25f * _830;
                            float _12977 = _12906.z + _12969;
                            float _12979 = 1.0f / _12966;
                            float _12980 = _12906.x + _12955;
                            float _12981 = 0.25f * _826;
                            float _12991 = _12972 * _12979;
                            float _12992 = _12980 * _12979;
                            float _12993 = 0.25f * _834;
                            float _12997 = _12977 * _12979;
                            float _12998 = (-0.0f) - _12991;
                            float _12999 = _12998 * 0.5f;
                            float _13000 = _12999 + 0.5f;
                            uint _13001 = asuint(_13000);
                            float _13002 = _12992 * 0.5f;
                            float _13003 = _13002 + 0.5f;
                            uint _13004 = asuint(_13003);
                            float _13005 = 5.9604644775390625e-08f * float(16777215u & ((((((_12952 >> 12u) ^ _12952) << 8u) >> 8u) * ((((_12963 >> 12u) ^ _12963) << 8u) >> 8u)) + ((_12941 >> 12u) ^ _12941)));
                            uint _13031;
                            if (_256)
                            {
                                uint _13011 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                bool _13013 = (_13011 >> 31u) != 0u;
                                uint _13017 = min((_13013 ? 606783u : _13011), 999999u);
                                _13031 = (asfloat(uint4(_591, _591, _591, heap_ByteAddressBuffer(_13017).Load<uint>(((min(((_13013 ? (_13011 << 4u) : 0u) + 752u), 2147483584u) >> 2u) + 3u) * 4 + 0))).w > _13005) ? 4294967295u : 0u;
                            }
                            else
                            {
                                _13031 = 4294967295u;
                            }
                            bool _13032 = 4294967295u == _13031;
                            uint _13052;
                            if (_208.y == 0u)
                            {
                                _13052 = 0u;
                            }
                            else
                            {
                                _13052 = (_13032 && ((0.0f < _12997) && ((clamp(((_13004 & 2147483647u) == 0u) ? _13003 : max(_13003, _13003), 0.0f, 1.0f) == _13003) && (clamp(((_13001 & 2147483647u) == 0u) ? _13000 : max(_13000, _13000), 0.0f, 1.0f) == _13000)))) ? 4294967295u : 0u;
                            }
                            uint _13611;
                            uint _13612;
                            uint _13613;
                            if (4294967295u == _13052)
                            {
                                uint _13071 = asuint(asfloat(table_lists.Load<uint>((_535 >> 2u) * 4 + 0)));
                                uint _13072 = min(_13071, 999999u);
                                uint _13081 = asuint(asfloat(view_shifts.Load<uint>((min((min(_13071, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                uint _13082 = 8u + _13081;
                                float _13089 = asfloat(heap_ByteAddressBuffer(_13072).Load<uint>((min(((_13082 < _13081) ? 8u : _13082), 2147483584u) >> 2u) * 4 + 0));
                                uint _13090 = 12u + _13081;
                                float4 _13101 = heap_Texture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_202 + 3008u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u)).GatherRed(_69, float2(_13003, _13000));
                                float _13102 = _13101.x;
                                float _13104 = _13101.y;
                                float _13106 = _13101.z;
                                float _13108 = _13101.w;
                                float _13110 = asfloat(heap_ByteAddressBuffer(_13072).Load<uint>((min(((_13090 < _13081) ? 12u : _13090), 2147483584u) >> 2u) * 4 + 0)) + 1.0f;
                                float _13125 = asfloat(_12787);
                                float _13126 = _826 * _13125;
                                float _13133 = asfloat(_12786);
                                float _13134 = _830 * _13133;
                                float _13135 = _13134 + _13126;
                                float _13136 = _13110 - min(min(min(_13102, _13104), _13106), _13108);
                                float _13137 = asfloat(_12788);
                                float _13138 = _834 * _13137;
                                float _13139 = _13138 + _13135;
                                float _13140 = 1.0f / _13136;
                                float _13141 = _13089 * _13140;
                                float _13142 = (-0.0f) - _13089;
                                float _13143 = _13142 * _13140;
                                float _13144 = _13143 + _12966;
                                float _13145 = 0.100000001490116119384765625f * _13141;
                                float _13148 = 0.00999999977648258209228515625f * _13005;
                                float _13153 = (_13032 && (abs(_13144) < _13145)) ? 1.0f : 0.0f;
                                uint _13272;
                                if ((_13153 != 0.0f) && (_13139 > _13148))
                                {
                                    uint _13160 = asuint(asfloat(table_lists.Load<uint>((_535 >> 2u) * 4 + 0)));
                                    uint _13161 = min(_13160, 999999u);
                                    uint _13170 = asuint(asfloat(view_shifts.Load<uint>((min((min(_13160, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                    uint _13171 = 68u + _13170;
                                    uint _13179 = 72u + _13170;
                                    float _13201 = asfloat(heap_ByteAddressBuffer(_13161).Load<uint>((min(((_13171 < _13170) ? 68u : _13171), 2147483584u) >> 2u) * 4 + 0)) * _13003;
                                    float _13202 = asfloat(heap_ByteAddressBuffer(_13161).Load<uint>((min(((_13179 < _13170) ? 72u : _13179), 2147483584u) >> 2u) * 4 + 0)) * _13000;
                                    float4 _13205 = heap_Texture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_169 + 288u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u)).Load(int3(uint2(uint(int(_13201)), uint(int(_13202))), 0u));
                                    float _13210 = 255.0f * _13205.x;
                                    float _13212 = 255.0f * _13205.y;
                                    float _13213 = 255.0f * _13205.z;
                                    uint _13218 = (uint(_13212) << 8u) | uint(_13210);
                                    float _13226 = 0.00024420025874860584735870361328125f * float(4095u & _13218);
                                    float _13227 = 0.00024420025874860584735870361328125f * float((((uint(_13213) << 16u) | _13218) >> 12u) & 4095u);
                                    float _13228 = _13226 * 2.0f;
                                    float _13229 = _13228 + (-1.0f);
                                    float _13230 = _13227 * 2.0f;
                                    float _13231 = _13230 + (-1.0f);
                                    float _13233 = 1.0f - abs(_13229);
                                    float _13236 = _13233 - abs(_13231);
                                    float _13237 = (-0.0f) - _13236;
                                    float _13243 = saturate(_13237);
                                    float _13244 = (-0.0f) - _13243;
                                    float _13247 = _13231 + ((0.0f <= _13231) ? _13244 : _13243);
                                    float _13249 = _13229 + ((0.0f <= _13229) ? _13244 : _13243);
                                    float _13250 = _13247 * _13247;
                                    float _13251 = _13249 * _13249;
                                    float _13252 = _13251 + _13250;
                                    float _13253 = _13236 * _13236;
                                    float _13254 = _13253 + _13252;
                                    float _13255 = rsqrt(_13254);
                                    float _13256 = _13247 * _13255;
                                    float _13257 = _13249 * _13255;
                                    float _13258 = _13236 * _13255;
                                    float _13259 = _13256 * _826;
                                    float _13260 = (-0.0f) - _830;
                                    float _13261 = (-0.0f) - _13259;
                                    float _13262 = _13257 * _13260;
                                    float _13263 = _13262 + _13261;
                                    float _13264 = (-0.0f) - _13258;
                                    float _13265 = _834 * _13264;
                                    float _13266 = _13265 + _13263;
                                    float _13270 = (0.0f < _13266) ? _13153 : 0.0f;
                                    _13272 = asuint(_13270);
                                }
                                else
                                {
                                    _13272 = asuint(_13153);
                                }
                                uint _13276 = 1013904223u + (((_12812 & 7u) & 16777215u) * 12616645u);
                                uint _13278 = (_13276 << 8u) >> 8u;
                                uint _13280 = (_12937 * _13278) + _12920;
                                uint _13282 = (_13280 << 8u) >> 8u;
                                uint _13284 = (_13282 * _13278) + _12924;
                                uint _13289 = (_13282 * ((_13284 << 8u) >> 8u)) + _13276;
                                uint _13301 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                bool _13303 = (_13301 >> 31u) != 0u;
                                uint _13307 = min((_13303 ? 606783u : _13301), 999999u);
                                float _13323 = _13003 * 2.0f;
                                float _13324 = _13323 + (-1.0f);
                                float _13325 = _13000 * 2.0f;
                                float _13326 = _13325 + (-1.0f);
                                uint _13327 = asuint(_13326);
                                float _13329 = abs(_13324);
                                float _13330 = abs(_13326);
                                float _13341 = asfloat(heap_ByteAddressBuffer(_13307).Load<uint>((min(((_13303 ? (_13301 << 4u) : 0u) + ((((_189 + 3u) << 4u) | 8u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)) * (-2.0f);
                                float _13342 = _13341 + 1.0f;
                                float _13343 = (-5.9604644775390625e-08f) * float(16777215u & ((((((_13284 >> 12u) ^ _13284) << 8u) >> 8u) * ((((_13289 >> 12u) ^ _13289) << 8u) >> 8u)) + ((_13280 >> 12u) ^ _13280)));
                                float _13345 = 0.100000001490116119384765625f * _13343;
                                float _13346 = _13345 + _13342;
                                float _13351 = (max(_13329, _13330) < _13346) ? asfloat(_13272) : 0.0f;
                                uint _20023;
                                uint _20024;
                                uint _20025;
                                if (0.0f < _13351)
                                {
                                    uint _13585;
                                    uint _13586;
                                    if (_256)
                                    {
                                        uint _13358 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                        bool _13360 = (_13358 >> 31u) != 0u;
                                        uint _13364 = min((_13360 ? 606783u : _13358), 999999u);
                                        uint _20026;
                                        uint _20027;
                                        if (asuint(asfloat(uint3(_591, _591, heap_ByteAddressBuffer(_13364).Load<uint>(((min(((_13360 ? (_13358 << 4u) : 0u) + 672u), 2147483584u) >> 2u) + 2u) * 4 + 0))).z) != 0u)
                                        {
                                            _20026 = 1u;
                                            _20027 = _13327;
                                        }
                                        else
                                        {
                                            uint _13394 = asuint(asfloat(table_lists.Load<uint>((_535 >> 2u) * 4 + 0)));
                                            uint _13395 = min(_13394, 999999u);
                                            uint _13404 = asuint(asfloat(view_shifts.Load<uint>((min((min(_13394, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                            uint _13405 = 76u + _13404;
                                            uint _13413 = 80u + _13404;
                                            float4 _13422 = heap_Texture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_202 + 2112u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u)).SampleLevel(_69, float2(_13003, _13000), 0.0f);
                                            float _13426 = asfloat(heap_ByteAddressBuffer(_13395).Load<uint>((min(((_13413 < _13404) ? 80u : _13413), 2147483584u) >> 2u) * 4 + 0)) * _13422.y;
                                            float _13427 = _13426 + _13000;
                                            float _13429 = asfloat(heap_ByteAddressBuffer(_13395).Load<uint>((min(((_13405 < _13404) ? 76u : _13405), 2147483584u) >> 2u) * 4 + 0)) * _13422.x;
                                            float _13430 = _13429 + _13003;
                                            float _13436 = saturate(_13427);
                                            bool _13443 = _13436 == _13427;
                                            bool _13444 = (_13430 >= 0.0f) && (_13430 <= 1.0f);
                                            uint _13581;
                                            uint _13582;
                                            if (_13443 ? (!_13444) : true)
                                            {
                                                _13581 = 0u;
                                                _13582 = asuint(_13436);
                                            }
                                            else
                                            {
                                                uint _13463 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                                bool _13465 = (_13463 >> 31u) != 0u;
                                                uint _13469 = min((_13465 ? 606783u : _13463), 999999u);
                                                float2 _13479 = asfloat(uint2(_591, heap_ByteAddressBuffer(_13469).Load<uint>(((min(((_13465 ? (_13463 << 4u) : 0u) + 768u), 2147483584u) >> 2u) + 1u) * 4 + 0)));
                                                float _13480 = _13479.y;
                                                float4 _13483 = heap_Texture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_169 + 256u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u)).GatherRed(_69, float2(_13430, _13427));
                                                const float eps_13530 = 9.9999997473787516355514526367188e-06f;
                                                float _13489 = abs(_13483.x) + _13480;
                                                float _13492 = abs(_13483.y) + _13480;
                                                float _13495 = abs(_13483.z) + _13480;
                                                float _13498 = abs(_13483.w) + _13480;
                                                float _13534 = _13498 - _13141;
                                                float _13539 = abs(_13489 - _13141) * rcp(max(eps_13530, _13489));
                                                float _13543 = abs(_13492 - _13141) * rcp(max(eps_13530, _13492));
                                                float _13546 = abs(_13495 - _13141) * rcp(max(eps_13530, _13495));
                                                float _13549 = abs(_13534) * rcp(max(eps_13530, _13498));
                                                float min_err_13566 = min(min(min(_13539, _13543), _13546), _13549);
                                                _13581 = (_13443 && _13444 && !(0.125f < min_err_13566)) ? 4294967295u : 0u;
                                                _13582 = asuint(_13534);
                                            }
                                            _20026 = uint(4294967295u == _13581);
                                            _20027 = _13582;
                                        }
                                        _13585 = _20026;
                                        _13586 = _20027;
                                    }
                                    else
                                    {
                                        _13585 = 1u;
                                        _13586 = _13327;
                                    }
                                    bool _13587 = 0u != _13585;
                                    float _13589 = asfloat(_12180) * _13125;
                                    float _13594 = asfloat(_12181) * _13133;
                                    float _13595 = _13594 + asfloat(_13587 ? asuint(_13589) : _12787);
                                    float _13600 = asfloat(_12182) * _13137;
                                    float _13601 = _13600 + asfloat(_13587 ? asuint(_13595) : _12787);
                                    rt_count(12u, _13587);
                                    rt_count(13u, _13587 && (0.100000001490116119384765625f <= _13601));
                                    uint _13608 = _13587 ? ((_13587 && (0.100000001490116119384765625f <= asfloat(_13587 ? asuint(_13601) : _12787))) ? 4294967295u : 0u) : 0u;
                                    _20023 = uint(4294967295u == _13608);
                                    _20024 = _13608;
                                    _20025 = _13586;
                                }
                                else
                                {
                                    _20023 = 0u;
                                    _20024 = asuint(_13351);
                                    _20025 = _13327;
                                }
                                _13611 = _20023;
                                _13612 = _20024;
                                _13613 = _20025;
                            }
                            else
                            {
                                _13611 = 0u;
                                _13612 = _12924;
                                _13613 = asuint(_12966);
                            }
                            uint _17148;
                            uint _17149;
                            uint _17150;
                            uint _17151;
                            uint _17152;
                            uint _17153;
                            bool _19723;
                            bool _20626;
                            if (0u == _13611)
                            {
                                uint _13615 = 16383u & _12173;
                                uint _13616 = _13615 * 116u;
                                uint _13621 = asuint(asfloat(table_lists.Load<uint>((_1010 >> 2u) * 4 + 0)));
                                uint _13629 = asuint(asfloat(view_shifts.Load<uint>((min((min(_13621, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                uint _13630 = _13616 + _13629;
                                uint _13633 = min(_13621, 999999u);
                                uint _13640 = asuint(asfloat(heap_ByteAddressBuffer(_13633).Load<uint>((min(((_13630 < _13629) ? _13616 : _13630), 2147483584u) >> 2u) * 4 + 0)));
                                uint _13833;
                                uint _13834;
                                if (4290772992u > _13640)
                                {
                                    uint _13643 = _13616 + 4u;
                                    uint _13648 = asuint(asfloat(table_lists.Load<uint>((_1010 >> 2u) * 4 + 0)));
                                    uint _13656 = asuint(asfloat(view_shifts.Load<uint>((min((min(_13648, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                    uint _13657 = _13643 + _13656;
                                    uint _13660 = min(_13648, 999999u);
                                    uint _13667 = asuint(asfloat(heap_ByteAddressBuffer(_13660).Load<uint>((min(((_13657 < _13656) ? _13643 : _13657), 2147483584u) >> 2u) * 4 + 0)));
                                    uint _13697;
                                    uint _13698;
                                    if (_208.x == 0u)
                                    {
                                        _13697 = 65535u;
                                        _13698 = _13615;
                                    }
                                    else
                                    {
                                        uint _13693;
                                        uint _13694;
                                        if (_622)
                                        {
                                            uint _13673 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                            bool _13675 = (_13673 >> 31u) != 0u;
                                            uint _13679 = min((_13675 ? 606783u : _13673), 999999u);
                                            uint _20021;
                                            uint _20022;
                                            if ((asuint(asfloat(heap_ByteAddressBuffer(_13679).Load<uint>((min(((_13675 ? (_13673 << 4u) : 0u) + 704u), 2147483584u) >> 2u) * 4 + 0))) & (1u << ((_189 & 31u) & 31u))) != 0u)
                                            {
                                                _20021 = 65535u;
                                                _20022 = _13615;
                                            }
                                            else
                                            {
                                                _20021 = _13615;
                                                _20022 = 65535u;
                                            }
                                            _13693 = _20021;
                                            _13694 = _20022;
                                        }
                                        else
                                        {
                                            _13693 = _13615;
                                            _13694 = _13612;
                                        }
                                        _13697 = _13693;
                                        _13698 = (!_622) ? 65535u : _13694;
                                    }
                                    if (!((0u != ((_13667 & 512u) | _754)) ? (!(0u == (272u & _13667))) : true))
                                    {
                                        uint _13715 = asuint(asfloat(table_lists.Load<uint>((min((((_169 + 160u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                        uint _13716 = min(_13715, 999999u);
                                        uint _13725 = asuint(asfloat(view_shifts.Load<uint>((min((min(_13715, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                        uint _13730 = ((32767u & _12171) * 64u) + 48u;
                                        uint _13731 = _13730 + _13725;
                                        uint _13739 = asuint(asfloat(heap_ByteAddressBuffer(_13716).Load<uint>((min(((_13731 < _13725) ? _13730 : _13731), 2147483584u) >> 2u) * 4 + 0)));
                                        if (0u != ((_13739 & 1073741824u) | (1u & _13640)))
                                        {
                                            uint _13752 = asuint(asfloat(table_lists.Load<uint>((min((((_202 + 32u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                            uint _13753 = min(_13752, 999999u);
                                            uint _13762 = asuint(asfloat(view_shifts.Load<uint>((min((min(_13752, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                            uint _13765 = (_13739 >> 10u) & 8191u;
                                            uint _13771 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                            bool _13773 = (_13771 >> 31u) != 0u;
                                            uint _13777 = min((_13773 ? 606783u : _13771), 999999u);
                                            uint _13797 = asuint(asfloat(table_lists.Load<uint>((min((((_169 + 416u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                            uint _13798 = min(_13797, 999999u);
                                            uint _13807 = asuint(asfloat(view_shifts.Load<uint>((min((min(_13797, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                            uint _13809 = (_13765 * 68u) + 24u;
                                            uint _13810 = _13809 + _13762;
                                            uint _13819 = _13765 * 8u;
                                            uint _13820 = _13819 + _13807;
                                            heap_RWByteAddressBuffer(_13798).Store<uint>((min(((_13820 < _13807) ? _13819 : _13820), 2147483584u) >> 2u) * 4 + 0, asuint(asfloat(heap_ByteAddressBuffer(_13753).Load<uint>((min(((_13810 < _13762) ? _13809 : _13810), 2147483584u) >> 2u) * 4 + 0))));
                                            uint _13826 = _13819 + 4u;
                                            uint _13827 = _13826 + _13807;
                                            heap_RWByteAddressBuffer(_13798).Store<uint>((min(((_13827 < _13807) ? _13826 : _13827), 2147483584u) >> 2u) * 4 + 0, asuint(asfloat(uint3(_591, _591, heap_ByteAddressBuffer(_13777).Load<uint>(((min(((_13773 ? (_13771 << 4u) : 0u) + 768u), 2147483584u) >> 2u) + 2u) * 4 + 0))).z));
                                        }
                                    }
                                    _13833 = _13698;
                                    _13834 = _13697;
                                }
                                else
                                {
                                    _13833 = 65535u;
                                    _13834 = 65535u;
                                }
                                uint _13839 = table_lists.Load<uint>((_12191 >> 2u) * 4 + 0);
                                uint _13840 = min(_13839, 999999u);
                                uint _13849 = view_shifts.Load<uint>(min(_13839, 2097151u) << 2u);
                                ByteAddressBuffer bab_13840 = heap_ByteAddressBuffer(_13840);
                                uint _13850 = 1588u + _13849;
                                uint _13858 = 1592u + _13849;
                                uint _13866 = 1596u + _13849;
                                uint _13874 = 1600u + _13849;
                                float _13881 = asfloat(bab_13840.Load<uint>(min(((_13874 < _13849) ? 1600u : _13874), 2147483584u) & ~3u));
                                uint _13882 = 1680u + _13849;
                                uint _13939_hoist = 1840u + _13849;
                                uint max_step_13840 = bab_13840.Load<uint>(min(((_13939_hoist < _13849) ? 1840u : _13939_hoist), 2147483584u) & ~3u) + 4294967295u;
                                float _13890 = _12913 - ((_830 == 0.0f) ? 0.0f : _12973);
                                float _13891 = _12926 - ((_826 == 0.0f) ? 0.0f : _12981);
                                float _13892 = _12915 - ((_834 == 0.0f) ? 0.0f : _12993);
                                uint _13894 = asuint(mad(_13881, _13890, asfloat(bab_13840.Load<uint>(min(((_13850 < _13849) ? 1588u : _13850), 2147483584u) & ~3u))));
                                uint _13896 = asuint(mad(asfloat(bab_13840.Load<uint>(min(((_13882 < _13849) ? 1680u : _13882), 2147483584u) & ~3u)), _13892, asfloat(bab_13840.Load<uint>(min(((_13866 < _13849) ? 1596u : _13866), 2147483584u) & ~3u))));
                                uint _13898 = asuint(mad(_13881, _13891, asfloat(bab_13840.Load<uint>(min(((_13858 < _13849) ? 1592u : _13858), 2147483584u) & ~3u))));
                                uint _13901;
                                _13901 = 0u;
                                bool _19725;
                                bool _20620;
                                uint _13899 = 0u;
                                uint _13903 = _13896;
                                uint _13905 = _13898;
                                uint _13907 = _13894;
                                float _13909;
                                float _13912;
                                float _13915;
                                uint _13918;
                                uint _13919;
                                uint _13920;
                                bool _13923;
                                for (;;)
                                {
                                    _13909 = asfloat(_13907);
                                    _13912 = asfloat(_13905);
                                    _13915 = asfloat(_13903);
                                    _13918 = 2147483647u & _13907;
                                    _13919 = 2147483647u & _13905;
                                    _13920 = 2147483647u & _13903;
                                    _13923 = (abs(_13909) < 1.0f) && (abs(_13912) < 1.0f) && (abs(_13915) < 1.0f);
                                    if (!_13923 && (max_step_13840 > _13901))
                                    {
                                        uint _13902 = _13901 + 1u;
                                        uint _17835 = _13902 << 4u;
                                        uint _17836 = _17835 + 1588u;
                                        uint _17837 = _17835 + 1680u;
                                        uint _17853 = _17836 + _13849;
                                        uint _17888 = _17837 + _13849;
                                        float4 _17853_v;
                                        if (_17853 >= _13849 && _17853 <= 2147483572u && ((_13849 & 3u) == 0u))
                                        {
                                            _17853_v = asfloat(bab_13840.Load4(_17853));
                                        }
                                        else
                                        {
                                            uint _17861 = _17836 + 4u;
                                            uint _17862 = _17861 + _13849;
                                            uint _17870 = _17836 + 8u;
                                            uint _17871 = _17870 + _13849;
                                            uint _17879 = _17836 + 12u;
                                            uint _17880 = _17879 + _13849;
                                            _17853_v = asfloat(uint4(
                                                bab_13840.Load<uint>(min(((_17853 < _13849) ? _17836 : _17853), 2147483584u) & ~3u),
                                                bab_13840.Load<uint>(min(((_17862 < _13849) ? _17861 : _17862), 2147483584u) & ~3u),
                                                bab_13840.Load<uint>(min(((_17871 < _13849) ? _17870 : _17871), 2147483584u) & ~3u),
                                                bab_13840.Load<uint>(min(((_17880 < _13849) ? _17879 : _17880), 2147483584u) & ~3u)));
                                        }
                                        uint _13900 = _13899 + 1u;
                                        if (_13900 < 4096u)
                                        {
                                            _13899 = _13900;
                                            _13901 = _13902;
                                            _13903 = asuint(mad(asfloat(bab_13840.Load<uint>(min(((_17888 < _13849) ? _17837 : _17888), 2147483584u) & ~3u)), _13892, _17853_v.z));
                                            _13905 = asuint(mad(_17853_v.w, _13891, _17853_v.y));
                                            _13907 = asuint(mad(_17853_v.w, _13890, _17853_v.x));
                                            continue;
                                        }
                                        else
                                        {
                                            _20620 = true;
                                            _19725 = false;
                                            break;
                                        }
                                    }
                                    else
                                    {
                                        _20620 = false;
                                        _19725 = true;
                                        break;
                                    }
                                }
                                uint _19907;
                                uint _19910;
                                uint _19913;
                                uint _19916;
                                uint _19919;
                                uint _19922;
                                bool _20625;
                                bool _20654;
                                if (_19725)
                                {
                                    uint _14309;
                                    uint _14310;
                                    if ((1.0f < asfloat(_13918)) || ((1.0f < asfloat(_13919)) || (1.0f < asfloat(_13920))))
                                    {
                                        _14309 = _13920;
                                        _14310 = _13613;
                                    }
                                    else
                                    {
                                        uint _13976 = 1420u + _13849;
                                        uint _13984 = bab_13840.Load<uint>(min(((_13976 < _13849) ? 1420u : _13976), 2147483584u) & ~3u);
                                        uint _13985 = 1424u + _13849;
                                        uint _13993 = bab_13840.Load<uint>(min(((_13985 < _13849) ? 1424u : _13985), 2147483584u) & ~3u);
                                        float _13994 = mad(_13915, 0.5f, 0.5f);
                                        float _13995 = mad(_13909, 0.5f, 0.5f);
                                        float _13996 = float(_13993);
                                        float _13997 = float(_13984);
                                        float _13999 = _13996 * _13994;
                                        float _14003 = ((_13996 == 0.0f) || (_13994 == 0.0f)) ? 0.0f : _13999;
                                        float _14004 = mad(_13912, 0.5f, 0.5f);
                                        uint _14006 = uint(int(mad(_13996, _13994, -0.5f)));
                                        float _14008 = _13997 * _14004;
                                        bool _14009 = _13997 == 0.0f;
                                        float _14012 = (_14009 || (_14004 == 0.0f)) ? 0.0f : _14008;
                                        uint _14014 = uint(int(mad(_13997, _13995, -0.5f)));
                                        float _14015 = _13997 * _13995;
                                        float _14018 = (_14009 || (_13995 == 0.0f)) ? 0.0f : _14015;
                                        uint _14019 = uint(int(mad(_13997, _14004, -0.5f)));
                                        uint _14098 = 1u + _14006;
                                        uint _14025 = 4294967295u;
                                        uint _14027 = 4294967295u;
                                        uint _14029 = 4294967295u;
                                        float best_14031 = 0.0f;
                                        const float3 base_14043 = float3(0.5f - _14012, 0.5f - _14018, 0.5f - _14003);
                                        const float3 neg_d_14069 = float3(-_826, -_830, -_834);
                                        [unroll]
                                        for (uint iz = 0u; iz < 2u; ++iz)
                                        {
                                            uint cz = _14014 + iz;
                                            if (cz >= _13984)
                                                continue;
                                            [unroll]
                                            for (uint iy = 0u; iy < 2u; ++iy)
                                            {
                                                uint cy = _14019 + iy;
                                                if (cy >= _13984)
                                                    continue;
                                                [unroll]
                                                for (uint ix = 0u; ix < 2u; ++ix)
                                                {
                                                    uint cx = _14006 + ix;
                                                    if (cx >= _13993 || (int(4294967295u) >= int((cx | cz) | cy)))
                                                        continue;
                                                    float3 v = base_14043 + float3(float(int(cy)), float(int(cz)), float(int(cx)));
                                                    float dp = dot(v, neg_d_14069);
                                                    if (dp > -1e-6f)
                                                    {
                                                        float len2 = dot(v, v);
                                                        if (len2 > 0.0f)
                                                        {
                                                            float inv_l = rsqrt(len2);
                                                            float score = clamp(dot(v * inv_l, neg_d_14069), 0.0f, 1.0f);
                                                            if (score > best_14031)
                                                            {
                                                                best_14031 = score;
                                                                _14025 = cx;
                                                                _14027 = cy;
                                                                _14029 = cz;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        uint _14031 = asuint(best_14031);
                                        uint _20003;
                                        uint _20004;
                                        if (4294967295u != _14029)
                                        {
                                            uint _14290 = _13993 * _14027;
                                            heap_RWBuffer_float4(min(asuint(asfloat(table_lists.Load<uint>((_12196 >> 2u) * 4 + 0))), 999999u))[min((((_14025 + (((_13984 * uint(float(_13901))) * _13984) * _13993)) + _14290) + ((_13993 * _14029) * _13984)), 134217727u)] = 8.9683101716788292539118693330555e-44f.xxxx;
                                            _20003 = 64u;
                                            _20004 = _14290;
                                        }
                                        else
                                        {
                                            _20003 = asuint(_14012);
                                            _20004 = _14098;
                                        }
                                        _14309 = _20003;
                                        _14310 = _20004;
                                    }
                                    bool _14311 = 500.0f > _657;
                                    uint _19906;
                                    uint _19909;
                                    uint _19912;
                                    uint _19915;
                                    uint _19918;
                                    uint _19921;
                                    bool _20624;
                                    bool _20653;
                                    if (_794 ? (_12198 ? false : (!_14311)) : true)
                                    {
                                        _19906 = _658;
                                        _19909 = _13833;
                                        _19912 = _13834;
                                        _19915 = 0u;
                                        _19918 = 0u;
                                        _19921 = _14310;
                                        _20624 = _20620;
                                        _20653 = true;
                                    }
                                    else
                                    {
                                        // site 3 (console E 0x56C0, X 0x6290): the walk as a host ray query of structure view 1 (t249).
                                        // The root (header +48) is the constant 1, so the walk's skip of a root <= 0 is not taken. Ray: origin
                                        // (_848, _851, _854), direction (_830, _826, _834), t min 0, t max 10000, mask 0xFF, no culling,
                                        // every triangle non-opaque (state bits 4-5 = 2). Its inline body: a front face (kind 0xFE) is not
                                        // taken and keeps the nearest front t in _14406; a back face commits.
                                        uint _17079;
                                        uint _17080;
                                        uint _17081;
                                        uint _17082;
                                        uint _17083;
                                        bool _19727;
                                        bool _20623;
                                        bool rq3_hit = false;
                                        uint rq3_n = 0u;  // the walk's iteration count (console v31): the candidates the loop ran
                                        float rq3_t = 0.0f;
                                        {
                                            uint _14404 = 1176256512u;
                                            uint _14406 = 1176256512u;
                                            float3 rq_o = float3(_848, _851, _854);
                                            float3 rq_d = float3(_830, _826, _834);
                                            float rq_tmax = asfloat(_14404);
                                            if ((0.0f < rq_tmax) && !any(isnan(rq_o)) && !any(isnan(rq_d)))
                                            {
                                                RayDesc rq_ray = { rq_o, 0.0f, rq_d, rq_tmax };
                                                RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> rq;
                                                rq.TraceRayInline(scene1, force_opaque(RAY_FLAG_FORCE_NON_OPAQUE), 255u, rq_ray);
                                                rq.Proceed();
                                                if (rq.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
                                                {
                                                    rq3_hit = true;
                                                    rq3_t = rq.CommittedRayT();
                                                }
                                            }
                                            // At X: the committed t or t max, the nearest front t, the iteration count (the loop's), the triangle pointer
                                            // (1 on a hit); the translator's cap flag as it came in.
                                            _17079 = rq3_hit ? asuint(rq3_t) : _14404;
                                            _17080 = _14406;
                                            _17081 = rq3_n;
                                            _17082 = rq3_hit ? 1u : 0u;
                                            _17083 = _14310;  // walk state, not read (dead in the compiled program)
                                            _20623 = _20620;
                                            _19727 = true;
                                        }
                                        uint _19905;
                                        uint _19908;
                                        uint _19911;
                                        uint _19914;
                                        uint _19917;
                                        uint _19920;
                                        bool _20652;
                                        if (_19727)
                                        {
                                            bool _17085 = _1005 <= _17081;
                                            bool _17090 = 0u != ((0u != _17082) ? ((4u > (4u & _17082)) ? 1u : 2u) : 0u);
                                            uint _17142;
                                            if (_17085 ? false : (!_17090))
                                            {
                                                _17142 = 0u;
                                            }
                                            else
                                            {
                                                uint _17097 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                                bool _17099 = (_17097 >> 31u) != 0u;
                                                uint _17103 = min((_17099 ? 606783u : _17097), 999999u);
                                                uint _17108 = min(((_17099 ? (_17097 << 4u) : 0u) + 720u), 2147483584u) >> 2u;
                                                float2 _17115 = asfloat(uint2(heap_ByteAddressBuffer(_17103).Load<uint>(_17108 * 4 + 0), heap_ByteAddressBuffer(_17103).Load<uint>((_17108 + 1u) * 4 + 0)));
                                                float _17116 = _17115.x;
                                                float _17118 = _17116 + _12911;
                                                float _17119 = _12911 - _17116;
                                                float _17121 = asfloat(_17080);
                                                bool _17122 = _17118 > _17121;
                                                float _17123 = asfloat(_17079);
                                                bool _17124 = _17119 < _17123;
                                                bool _17126 = _17122 ? (!_17124) : true;
                                                bool _17128 = _17085 ? _17126 : (_17090 && _17126);
                                                float _17129 = _12911 - _17115.y;
                                                bool _17135 = (_17123 < _17121) && (_17123 >= asfloat(_17128 ? asuint(_17129) : asuint(_17119)));
                                                bool _17137 = _17122 ? (_17124 ? false : _17135) : _17135;
                                                _17142 = _17128 ? ((_17085 ? _17137 : (_17090 && _17137)) ? 4294967295u : 0u) : 4294967295u;
                                            }
                                            _19905 = _17079;
                                            _19908 = _13833;
                                            _19911 = _13834;
                                            _19914 = uint(4294967295u == _17142);
                                            _19917 = 0u;
                                            _19920 = _17083;
                                            _20652 = true;
                                        }
                                        else
                                        {
                                            _19905 = _591;
                                            _19908 = _591;
                                            _19911 = _591;
                                            _19914 = _591;
                                            _19917 = _591;
                                            _19920 = _591;
                                            _20652 = false;
                                        }
                                        _19906 = _19905;
                                        _19909 = _19908;
                                        _19912 = _19911;
                                        _19915 = _19914;
                                        _19918 = _19917;
                                        _19921 = _19920;
                                        _20624 = _20623;
                                        _20653 = _20652;
                                    }
                                    _19907 = _19906;
                                    _19910 = _19909;
                                    _19913 = _19912;
                                    _19916 = _19915;
                                    _19919 = _19918;
                                    _19922 = _19921;
                                    _20625 = _20624;
                                    _20654 = _20653;
                                }
                                else
                                {
                                    _19907 = _591;
                                    _19910 = _591;
                                    _19913 = _591;
                                    _19916 = _591;
                                    _19919 = _591;
                                    _19922 = _591;
                                    _20625 = _20620;
                                    _20654 = false;
                                }
                                _17148 = _19907;
                                _17149 = _19910;
                                _17150 = _19913;
                                _17151 = _19916;
                                _17152 = _19919;
                                _17153 = _19922;
                                _20626 = _20625;
                                _19723 = _20654;
                            }
                            else
                            {
                                _17148 = _658;
                                _17149 = 65535u;
                                _17150 = 65535u;
                                _17151 = 0u;
                                _17152 = _12179;
                                _17153 = _13613;
                                _20626 = _20619;
                                _19723 = true;
                            }
                            uint _19887;
                            uint _19889;
                            uint _19891;
                            uint _19893;
                            uint _19895;
                            uint _19897;
                            uint _19899;
                            uint _19901;
                            bool _20651;
                            if (_19723)
                            {
                                uint _19886;
                                uint _19888;
                                uint _19890;
                                uint _19892;
                                uint _19894;
                                uint _19896;
                                uint _19898;
                                uint _19900;
                                if (_256)
                                {
                                    uint _17155 = (16383u & _12173) * 116u;
                                    uint _17156 = _17155 + 4u;
                                    uint _17161 = asuint(asfloat(table_lists.Load<uint>((_1010 >> 2u) * 4 + 0)));
                                    uint _17169 = asuint(asfloat(view_shifts.Load<uint>((min((min(_17161, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                    uint _17170 = _17156 + _17169;
                                    uint _17173 = min(_17161, 999999u);
                                    uint _17180 = asuint(asfloat(heap_ByteAddressBuffer(_17173).Load<uint>((min(((_17170 < _17169) ? _17156 : _17170), 2147483584u) >> 2u) * 4 + 0)));
                                    uint _17722;
                                    uint _17723;
                                    uint _17724;
                                    if (0u == (304u & _17180))
                                    {
                                        uint _17184 = _17155 + 20u;
                                        uint _17189 = asuint(asfloat(table_lists.Load<uint>((_1010 >> 2u) * 4 + 0)));
                                        uint _17197 = asuint(asfloat(view_shifts.Load<uint>((min((min(_17189, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                        uint _17198 = _17184 + _17197;
                                        uint _17201 = min(_17189, 999999u);
                                        uint _17208 = asuint(asfloat(heap_ByteAddressBuffer(_17201).Load<uint>((min(((_17198 < _17197) ? _17184 : _17198), 2147483584u) >> 2u) * 4 + 0)));
                                        uint _17209 = _17155 + 88u;
                                        uint _17211 = _17209 + _17197;
                                        uint _17219 = asuint(asfloat(heap_ByteAddressBuffer(_17201).Load<uint>((min(((_17211 < _17197) ? _17209 : _17211), 2147483584u) >> 2u) * 4 + 0)));
                                        bool _17221 = 0u != _17208;
                                        uint _17225 = _17219 >> 9u;
                                        uint _17226 = _17219 >> 18u;
                                        float _17229 = float(510u & _17219);
                                        float _17237 = float(510u & _17225);
                                        float _17240 = float(510u & _17226);
                                        float _17241 = asfloat(((_17219 >> 27u) + 103u) << 23u);
                                        float _17243 = asfloat((1u == (1u & _17219)) ? 3212836864u : 1065353216u);
                                        float _17244 = _17243 * _17229;
                                        float _17248 = ((_17243 == 0.0f) || (_17229 == 0.0f)) ? 0.0f : _17244;
                                        float _17251 = asfloat((1u == (1u & _17225)) ? 3212836864u : 1065353216u);
                                        float _17252 = _17251 * _17237;
                                        float _17256 = ((_17251 == 0.0f) || (_17237 == 0.0f)) ? 0.0f : _17252;
                                        bool _17258 = 0u == (8u & _17180);
                                        float _17259 = _17248 * _17241;
                                        bool _17261 = _17241 == 0.0f;
                                        float _17265 = _17256 * _17241;
                                        float _17270 = asfloat((1u == (1u & _17226)) ? 3212836864u : 1065353216u);
                                        float _17271 = _17270 * _17240;
                                        float _17275 = ((_17270 == 0.0f) || (_17240 == 0.0f)) ? 0.0f : _17271;
                                        float _17277 = _17275 * _17241;
                                        uint _19902;
                                        uint _19903;
                                        uint _19904;
                                        if (_17221 ? (!_17258) : true)
                                        {
                                            _19902 = asuint(((_17275 == 0.0f) || _17261) ? 0.0f : _17277);
                                            _19903 = asuint(((_17256 == 0.0f) || _17261) ? 0.0f : _17265);
                                            _19904 = asuint(((_17248 == 0.0f) || _17261) ? 0.0f : _17259);
                                        }
                                        else
                                        {
                                            uint _17284 = _17155 + 12u;
                                            uint _17289 = asuint(asfloat(table_lists.Load<uint>((_1010 >> 2u) * 4 + 0)));
                                            uint _17297 = asuint(asfloat(view_shifts.Load<uint>((min((min(_17289, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                            uint _17298 = _17284 + _17297;
                                            uint _17301 = min(_17289, 999999u);
                                            uint _17309 = _17155 + 24u;
                                            uint _17310 = _17309 + _17297;
                                            uint _17318 = asuint(asfloat(heap_ByteAddressBuffer(_17301).Load<uint>((min(((_17310 < _17297) ? _17309 : _17310), 2147483584u) >> 2u) * 4 + 0)));
                                            uint _17319 = _17155 + 28u;
                                            uint _17320 = _17319 + _17297;
                                            uint _17324 = min(((_17320 < _17297) ? _17319 : _17320), 2147483584u) >> 2u;
                                            float2 _17331 = asfloat(uint2(heap_ByteAddressBuffer(_17301).Load<uint>(_17324 * 4 + 0), heap_ByteAddressBuffer(_17301).Load<uint>((_17324 + 1u) * 4 + 0)));
                                            uint _17333 = asuint(_17331.x);
                                            uint _17335 = asuint(_17331.y);
                                            float _17336 = asfloat(_12178);
                                            float _17337 = 1.0f - _17336;
                                            float _17338 = asfloat(_12172);
                                            float _17339 = _17337 - _17338;
                                            uint _17340 = asuint(asfloat(heap_ByteAddressBuffer(_17301).Load<uint>((min(((_17298 < _17297) ? _17284 : _17298), 2147483584u) >> 2u) * 4 + 0))) << 5u;
                                            bool _17341 = int(0u) > int(_17318);
                                            uint _17496;
                                            uint _17497;
                                            uint _17498;
                                            uint _17499;
                                            uint _17500;
                                            if (_17341)
                                            {
                                                uint _17343 = min((_17340 >> 5u), 606782u);
                                                uint _17344 = min(_17343, 999999u);
                                                [loop]
                                                for (;;)
                                                {
                                                    uint lane_id = WaveReadLaneFirst(_17344);
                                                    if (_17344 == lane_id)
                                                    {
                                                        uint sh_17348 = view_shifts.Load<uint>(min(_17343, 2097151u) << 2u);
                                                        ByteAddressBuffer bab_id = heap_ByteAddressBuffer(NonUniformResourceIndex(lane_id));
                                                        uint _17355 = min(sh_17348, 2147483584u) >> 2u;
                                                        uint2 _17362_u = uint2(bab_id.Load<uint>(_17355 * 4u), bab_id.Load<uint>((_17355 + 1u) * 4u));
                                                        uint _17369 = ((_17362_u.x << 4u) & 2097136u) | 12u;
                                                        uint _17371 = (_12175 << 2u) + _17369;
                                                        uint _17377 = _17371 + sh_17348;
                                                        uint _17385 = bab_id.Load<uint>(min(((_17377 < sh_17348) ? _17371 : _17377), 2147483584u) & ~3u);
                                                        uint _17393 = 12u + (32752u & (_17385 >> 17u));
                                                        uint _17394 = _17393 + sh_17348;
                                                        uint _17398 = min(((_17394 < sh_17348) ? _17393 : _17394), 2147483584u) >> 2u;
                                                        uint2 _17405_u = uint2(bab_id.Load<uint>(_17398 * 4u), bab_id.Load<uint>((_17398 + 1u) * 4u));
                                                        uint _17419 = (_17369 + (_17362_u.y << 2u)) + ((((_17405_u.x << 2u) & 65536u) | (65535u & _17405_u.y)) << 1u);
                                                        uint _17420 = _17419 + (254u & (_17385 << 1u));
                                                        uint _17421 = 2147483644u & _17420;
                                                        uint _17427 = _17421 + sh_17348;
                                                        uint _17435 = bab_id.Load<uint>(min(((_17427 < sh_17348) ? _17421 : _17427), 2147483584u) & ~3u);
                                                        uint _17441 = 1u & (_17420 >> 1u);
                                                        uint _17442 = _17419 + (254u & (_17385 >> 6u));
                                                        uint _17444 = 2147483644u & _17442;
                                                        uint _17453 = _17444 + sh_17348;
                                                        uint _17461 = bab_id.Load<uint>(min(((_17453 < sh_17348) ? _17444 : _17453), 2147483584u) & ~3u);
                                                        uint _17468 = _17419 + (254u & (_17385 >> 13u));
                                                        uint _17470 = 2147483644u & _17468;
                                                        uint _17479 = _17470 + sh_17348;
                                                        uint _17487 = bab_id.Load<uint>(min(((_17479 < sh_17348) ? _17470 : _17479), 2147483584u) & ~3u);
                                                        uint _17491 = 1u & (_17468 >> 1u);
                                                        _17496 = _17491;
                                                        _17497 = _17441;
                                                        _17498 = (1u == _17491) ? (_17487 >> 16u) : (65535u & _17487);
                                                        _17499 = (1u == (1u & (_17442 >> 1u))) ? (_17461 >> 16u) : (65535u & _17461);
                                                        _17500 = (1u == _17441) ? (_17435 >> 16u) : (65535u & _17435);
                                                        break;
                                                    }
                                                }
                                            }
                                            else
                                            {
                                                _17496 = _17340;
                                                _17497 = _17318;
                                                _17498 = asuint(_17275);
                                                _17499 = asuint(_17241);
                                                _17500 = _17153;
                                            }
                                            uint _17524;
                                            uint _17525;
                                            uint _17526;
                                            if (_17341)
                                            {
                                                _17524 = _17498;
                                                _17525 = _17499;
                                                _17526 = _17500;
                                            }
                                            else
                                            {
                                                uint _17504 = (2147483647u & _17497) + ((_12175 << 1u) + _12175);
                                                uint _17507 = min((_17496 >> 5u), 606782u);
                                                Buffer<float4> buf_17507 = heap_Buffer_float4(NonUniformResourceIndex(_17507));
                                                _17524 = asuint(buf_17507.Load(min((2u + _17504), 134217727u)).x);
                                                _17525 = asuint(buf_17507.Load(min((1u + _17504), 134217727u)).x);
                                                _17526 = asuint(buf_17507.Load(min(_17504, 134217727u)).x);
                                            }
                                            uint _17533 = min((_17208 & 0x07ffffffu), 606782u);
                                            Buffer<float4> buf_17533 = heap_Buffer_float4(NonUniformResourceIndex(_17533));
                                            uint _17539 = asuint(buf_17533.Load(min((1u + ((_17526 + _17333) * _17335)), 134217727u)).x);
                                            uint _17542 = _17539 >> 9u;
                                            uint _17543 = _17539 >> 18u;
                                            float _17553 = float(510u & _17539);
                                            float _17557 = asfloat(((_17539 >> 27u) + 103u) << 23u);
                                            float _17559 = float(510u & _17542);
                                            float _17560 = float(510u & _17543);
                                            float _17566 = ((_17557 == 0.0f) || (_17339 == 0.0f)) ? 0.0f : (_17557 * _17339);
                                            float _17588 = (1u == (1u & _17539)) ? -1.0f : 1.0f;
                                            float _17589 = (_17566 * _17553) * _17588;
                                            float _17594 = (1u == (1u & _17542)) ? -1.0f : 1.0f;
                                            float _17595 = (_17566 * _17559) * _17594;
                                            float _17600 = (1u == (1u & _17543)) ? -1.0f : 1.0f;
                                            float _17601 = (_17566 * _17560) * _17600;
                                            uint _17609 = asuint(buf_17533.Load(min((1u + ((_17525 + _17333) * _17335)), 134217727u)).x);
                                            uint _17612 = _17609 >> 18u;
                                            uint _17613 = _17609 >> 9u;
                                            float _17627 = asfloat(((_17609 >> 27u) + 103u) << 23u);
                                            float _17641 = ((_17627 == 0.0f) || (_17336 == 0.0f)) ? 0.0f : (_17627 * _17336);
                                            uint _17667 = asuint(buf_17533.Load(min((1u + ((_17524 + _17333) * _17335)), 134217727u)).x);
                                            uint _17670 = _17667 >> 9u;
                                            uint _17671 = _17667 >> 18u;
                                            float _17685 = asfloat(((_17667 >> 27u) + 103u) << 23u);
                                            float _17696 = ((_17685 == 0.0f) || (_17338 == 0.0f)) ? 0.0f : (_17685 * _17338);
                                            _19902 = asuint(mad(_17696 * float(510u & _17671), (1u == (1u & _17671)) ? -1.0f : 1.0f, mad(_17641 * float(510u & _17612), (1u == (1u & _17612)) ? -1.0f : 1.0f, _17601)));
                                            _19903 = asuint(mad(_17696 * float(510u & _17670), (1u == (1u & _17670)) ? -1.0f : 1.0f, mad(_17641 * float(510u & _17613), (1u == (1u & _17613)) ? -1.0f : 1.0f, _17595)));
                                            _19904 = asuint(mad(_17696 * float(510u & _17667), (1u == (1u & _17667)) ? -1.0f : 1.0f, mad(_17641 * float(510u & _17609), (1u == (1u & _17609)) ? -1.0f : 1.0f, _17589)));
                                        }
                                        _17722 = _19902;
                                        _17723 = _19903;
                                        _17724 = _19904;
                                    }
                                    else
                                    {
                                        _17722 = 0u;
                                        _17723 = 0u;
                                        _17724 = 0u;
                                    }
                                    uint _17725 = 2147483647u & _17724;
                                    uint _17726 = 2147483647u & _17723;
                                    uint _17727 = 2147483647u & _17722;
                                    float _17753 = min(max(asfloat(_17725), 0.0f), 65408.0f);
                                    float _17763 = min(max(asfloat(_17726), 0.0f), 65408.0f);
                                    float _17773 = min(max(asfloat(_17727), 0.0f), 65408.0f);
                                    uint _17809 = 125845504u + asuint(max(max(max(1.52587890625e-05f, _17753), _17763), _17773));
                                    uint _17813 = 2139095040u & _17809;
                                    float _17814 = asfloat(_17813);
                                    float _17815 = _17814 + _17763;
                                    float _17817 = _17814 + _17773;
                                    float _17821 = _17814 + _17753;
                                    heap_RWTexture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_169 + 544u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u))[uint2(_240, _241)] = asfloat((((((0.0f <= asfloat(_17723)) ? 0u : 512u) | uint(!(0.0f <= asfloat(_17724)))) | ((0.0f <= asfloat(_17722)) ? 0u : 262144u)) | (510u & asuint(_17821))) | (4294704128u & (((asuint(_17817) << 18u) | ((_17813 << 4u) + 268435456u)) | (asuint(_17815) << 9u)))).xxxx;
                                    _19886 = _17809;
                                    _19888 = _17149;
                                    _19890 = _17150;
                                    _19892 = _17151;
                                    _19894 = _13004;
                                    _19896 = _13001;
                                    _19898 = _13611;
                                    _19900 = _17152;
                                }
                                else
                                {
                                    _19886 = _17148;
                                    _19888 = _17149;
                                    _19890 = _17150;
                                    _19892 = _17151;
                                    _19894 = _13004;
                                    _19896 = _13001;
                                    _19898 = _13611;
                                    _19900 = _17152;
                                }
                                _19887 = _19886;
                                _19889 = _19888;
                                _19891 = _19890;
                                _19893 = _19892;
                                _19895 = _19894;
                                _19897 = _19896;
                                _19899 = _19898;
                                _19901 = _19900;
                                _20651 = true;
                            }
                            else
                            {
                                _19887 = _591;
                                _19889 = _591;
                                _19891 = _591;
                                _19893 = _591;
                                _19895 = _591;
                                _19897 = _591;
                                _19899 = _591;
                                _19901 = _591;
                                _20651 = false;
                            }
                            _17900 = _19887;
                            _17901 = _19889;
                            _17902 = _19891;
                            _17903 = _19893;
                            _17904 = _19895;
                            _17905 = _19897;
                            _17906 = _19899;
                            _17907 = _19901;
                            _20627 = _20626;
                            _19721 = _20651;
                        }
                        uint _19867;
                        uint _19873;
                        if (_19721)
                        {
                            uint _17917 = min(asuint(asfloat(table_lists.Load<uint>((min((((_169 + 576u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u);
                            heap_RWTexture2D_float4(_17917)[uint2(_240, _241)] = asfloat(_12792).xxxx;
                            uint _17984;
                            if (_256)
                            {
                                uint _17970 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                bool _17972 = (_17970 >> 31u) != 0u;
                                uint _17976 = min((_17972 ? 606783u : _17970), 999999u);
                                _17984 = asuint(asfloat(heap_ByteAddressBuffer(_17976).Load<uint>((min((_17972 ? (_17970 << 4u) : 0u), 2147483584u) >> 2u) * 4 + 0)));
                            }
                            else
                            {
                                uint _19885;
                                if (_621)
                                {
                                    uint _17951 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                    bool _17953 = (_17951 >> 31u) != 0u;
                                    uint _17957 = min((_17953 ? 606783u : _17951), 999999u);
                                    _19885 = asuint(asfloat(heap_ByteAddressBuffer(_17957).Load<uint>((min(((_17953 ? (_17951 << 4u) : 0u) + 16u), 2147483584u) >> 2u) * 4 + 0)));
                                }
                                else
                                {
                                    uint _17932 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                    bool _17934 = (_17932 >> 31u) != 0u;
                                    uint _17938 = min((_17934 ? 606783u : _17932), 999999u);
                                    _19885 = asuint(asfloat(heap_ByteAddressBuffer(_17938).Load<uint>((min(((_17934 ? (_17932 << 4u) : 0u) + 32u), 2147483584u) >> 2u) * 4 + 0)));
                                }
                                _17984 = _19885;
                            }
                            uint _17988 = min((((_169 + 512u) >> 5u) << 2u), 2147483584u);
                            float _17992 = mad(asfloat(_17984), float(_241), float(_240));
                            float _17993 = 3.0f * _17992;
                            uint _17997 = uint((_17992 == 0.0f) ? 0.0f : _17993);
                            bool _17998 = 0u == _17906;
                            uint _18126;
                            uint _18127;
                            uint _18128;
                            if (_17998)
                            {
                                float _17999 = asfloat(_12178);
                                float _18000 = 2047.0f * _17999;
                                float _18004 = asfloat(_12172);
                                float _18005 = 2047.0f * _18004;
                                uint _18011 = _12170 << 10u;
                                uint fp16_mag_18035 = (isnan(asfloat(_12792))
                                    ? ((((_12792 & 2147483647u) >> 13u) & 1023u) | 32256u)
                                    : f32tof16(abs(asfloat(_12792)))) & 32767u;
                                uint _18090 = 268433408u & (_12175 << 11u);
                                uint _18111 = min(asuint(asfloat(table_lists.Load<uint>((_17988 >> 2u) * 4 + 0))), 999999u);
                                heap_RWBuffer_float4(_18111)[min(_17997, 134217727u)] = asfloat((((uint((_18004 == 0.0f) ? 0.0f : _18005) << 16u) | (_12167 << 27u)) | ((0u != _17907) ? 32768u : 0u)) | fp16_mag_18035).xxxx;
                                heap_RWBuffer_float4(_18111)[min((1u + _17997), 134217727u)] = asfloat(((130048u & _18011) | (_12171 << 17u)) | (1023u & _12168)).xxxx;
                                heap_RWBuffer_float4(_18111)[min((2u + _17997), 134217727u)] = asfloat((((((0u != _12177) ? 2147483648u : 0u) | ((0u != _12174) ? 1073741824u : 0u)) | uint((_17999 == 0.0f) ? 0.0f : _18000)) | _18090) | ((0u != _17903) ? 268435456u : 0u)).xxxx;
                                heap_RWBuffer_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_169 + 448u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u))[min(uint(_17992), 134217727u)] = asfloat(_12166).xxxx;
                                _18126 = _18011;
                                _18127 = _18090;
                                _18128 = _12166;
                            }
                            else
                            {
                                _18126 = _17904;
                                _18127 = _17905;
                                _18128 = _12167;
                            }
                            uint _18455;
                            uint _18456;
                            if (_17998)
                            {
                                _18455 = _17901;
                                _18456 = _17902;
                            }
                            else
                            {
                                uint _18421;
                                if (int(4294967295u) < int(_12166))
                                {
                                    bool _18130 = 31u == _18128;
                                    uint _18391;
                                    if (_18130)
                                    {
                                        uint _19884;
                                        if (1u == (1u & (_262 >> 26u)))
                                        {
                                            float _18131 = asfloat(_18126);
                                            float _18133 = asfloat(_18127);
                                            uint _19883;
                                            if (((-1.0f) != _18131) ? (!((-1.0f) != _18133)) : true)
                                            {
                                                _19883 = 3296329728u;
                                            }
                                            else
                                            {
                                                uint _18141 = asuint(asfloat(table_lists.Load<uint>((_535 >> 2u) * 4 + 0)));
                                                uint _18142 = min(_18141, 999999u);
                                                uint _18151 = asuint(asfloat(view_shifts.Load<uint>((min((min(_18141, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                                uint _18152 = 68u + _18151;
                                                uint _18160 = 72u + _18151;
                                                uint _18172 = min((((_202 + 4224u) >> 5u) << 2u), 2147483584u);
                                                uint _18177 = asuint(asfloat(table_lists.Load<uint>((_18172 >> 2u) * 4 + 0)));
                                                bool _18179 = (_18177 >> 31u) != 0u;
                                                uint _18183 = min((_18179 ? 606783u : _18177), 999999u);
                                                float _18195 = asfloat(heap_ByteAddressBuffer(_18142).Load<uint>((min(((_18152 < _18151) ? 68u : _18152), 2147483584u) >> 2u) * 4 + 0)) * _18131;
                                                float _18196 = asfloat(heap_ByteAddressBuffer(_18142).Load<uint>((min(((_18160 < _18151) ? 72u : _18160), 2147483584u) >> 2u) * 4 + 0)) * _18133;
                                                uint _18197 = uint(_18195);
                                                uint _18198 = uint(_18196);
                                                uint _18220;
                                                if (asfloat(uint2(_591, heap_ByteAddressBuffer(_18183).Load<uint>(((min(((_18179 ? (_18177 << 4u) : 0u) + 2832u), 2147483584u) >> 2u) + 1u) * 4 + 0))).y == (-1.0f))
                                                {
                                                    _18220 = 3296329728u;
                                                }
                                                else
                                                {
                                                    uint _18204 = asuint(asfloat(table_lists.Load<uint>((_18172 >> 2u) * 4 + 0)));
                                                    bool _18206 = (_18204 >> 31u) != 0u;
                                                    uint _18210 = min((_18206 ? 606783u : _18204), 999999u);
                                                    _18220 = asuint(asfloat(heap_ByteAddressBuffer(_18210).Load<uint>((min(((_18206 ? (_18204 << 4u) : 0u) + 2352u), 2147483584u) >> 2u) * 4 + 0)));
                                                }
                                                float4 _18248 = heap_Texture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_202 + 4000u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u)).Load(int3(uint2(_18197, _18198), 0u));
                                                float _18250 = _18248.x;
                                                float4 _18251 = heap_Texture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_202 + 2432u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u)).Load(int3(uint2(_18197, _18198), 0u));
                                                float _18253 = _18251.x;
                                                bool _18254 = 0.0f < _18250;
                                                bool _18255 = 0.0f < _18253;
                                                uint _19882;
                                                if (_18254 ? false : (!_18255))
                                                {
                                                    _19882 = _18220;
                                                }
                                                else
                                                {
                                                    bool _18258 = _18253 > _18250;
                                                    bool _18259 = !_18258;
                                                    uint _18292;
                                                    if (_18254 ? _18259 : (_18255 ? _18259 : true))
                                                    {
                                                        _18292 = _18220;
                                                    }
                                                    else
                                                    {
                                                        uint _18271 = asuint(asfloat(table_lists.Load<uint>((min((((_202 + 896u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                                        uint _18272 = min(_18271, 999999u);
                                                        uint _18281 = asuint(asfloat(view_shifts.Load<uint>((min((min(_18271, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                                        uint _18282 = 880u + _18281;
                                                        _18292 = asuint(asfloat(heap_ByteAddressBuffer(_18272).Load<uint>((min(((_18282 < _18281) ? 880u : _18282), 2147483584u) >> 2u) * 4 + 0)));
                                                    }
                                                    uint _19881;
                                                    if (_18254 ? _18258 : (_18255 ? _18258 : true))
                                                    {
                                                        _19881 = _18292;
                                                    }
                                                    else
                                                    {
                                                        uint _18299 = asuint(asfloat(table_lists.Load<uint>((_535 >> 2u) * 4 + 0)));
                                                        uint _18300 = min(_18299, 999999u);
                                                        uint _18309 = asuint(asfloat(view_shifts.Load<uint>((min((min(_18299, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                                        uint _18310 = 8u + _18309;
                                                        float _18317 = asfloat(heap_ByteAddressBuffer(_18300).Load<uint>((min(((_18310 < _18309) ? 8u : _18310), 2147483584u) >> 2u) * 4 + 0));
                                                        uint _18318 = 12u + _18309;
                                                        uint _18326 = 40u + _18309;
                                                        uint _18334 = 44u + _18309;
                                                        uint _18342 = 48u + _18309;
                                                        uint _18358 = asuint(asfloat(table_lists.Load<uint>((min((((_169 + 672u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                                        bool _18360 = (_18358 >> 31u) != 0u;
                                                        uint _18364 = min((_18360 ? 606783u : _18358), 999999u);
                                                        float _18376 = asfloat(heap_ByteAddressBuffer(_18300).Load<uint>((min(((_18318 < _18309) ? 12u : _18318), 2147483584u) >> 2u) * 4 + 0)) + 1.0f;
                                                        float _18377 = _18376 - _18250;
                                                        float _18379 = 1.0f / _18377;
                                                        float _18382 = _18317 * _18379;
                                                        float _18387 = (-0.0f) - asfloat(uint3(_591, _591, heap_ByteAddressBuffer(_18364).Load<uint>(((min(((_18360 ? (_18358 << 4u) : 0u) + 192u), 2147483584u) >> 2u) + 2u) * 4 + 0))).z;
                                                        _19881 = asuint(mad(((_18317 == 0.0f) || (_18379 == 0.0f)) ? 0.0f : _18382, mad(asfloat(heap_ByteAddressBuffer(_18300).Load<uint>((min(((_18326 < _18309) ? 40u : _18326), 2147483584u) >> 2u) * 4 + 0)), mad(_18131, 2.0f, -1.0f), mad(mad(_18133, -2.0f, 1.0f), asfloat(heap_ByteAddressBuffer(_18300).Load<uint>((min(((_18334 < _18309) ? 44u : _18334), 2147483584u) >> 2u) * 4 + 0)), asfloat(heap_ByteAddressBuffer(_18300).Load<uint>((min(((_18342 < _18309) ? 48u : _18342), 2147483584u) >> 2u) * 4 + 0)))), _18387));
                                                    }
                                                    _19882 = _19881;
                                                }
                                                _19883 = _19882;
                                            }
                                            _19884 = _19883;
                                        }
                                        else
                                        {
                                            _19884 = 3296329728u;
                                        }
                                        _18391 = _19884;
                                    }
                                    else
                                    {
                                        _18391 = 3296329728u;
                                    }
                                    uint _19880;
                                    if (_18130)
                                    {
                                        _19880 = _18391;
                                    }
                                    else
                                    {
                                        uint _18392 = _18128 * 4u;
                                        uint _18397 = asuint(asfloat(table_lists.Load<uint>((_12186 >> 2u) * 4 + 0)));
                                        uint _18405 = asuint(asfloat(view_shifts.Load<uint>((min((min(_18397, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                                        uint _18406 = _18392 + _18405;
                                        uint _18409 = min(_18397, 999999u);
                                        _19880 = asuint(spvUnpackHalf2x16(asuint(asfloat(heap_ByteAddressBuffer(_18409).Load<uint>((min(((_18406 < _18405) ? _18392 : _18406), 2147483584u) >> 2u) * 4 + 0))) & 65535u).x);
                                    }
                                    _18421 = _19880;
                                }
                                else
                                {
                                    _18421 = 3296329728u;
                                }
                                uint _18426 = asuint(asfloat(table_lists.Load<uint>((_574 >> 2u) * 4 + 0)));
                                bool _18428 = (_18426 >> 31u) != 0u;
                                uint _18432 = min((_18428 ? 606783u : _18426), 999999u);
                                uint _18447 = min(asuint(asfloat(table_lists.Load<uint>((_17988 >> 2u) * 4 + 0))), 999999u);
                                heap_RWBuffer_float4(_18447)[min(_17997, 134217727u)] = asfloat(_18421).xxxx;
                                heap_RWBuffer_float4(_18447)[min((1u + _17997), 134217727u)] = 0.0f.xxxx;
                                _18455 = asuint(asfloat(heap_ByteAddressBuffer(_18432).Load<uint>((min(((_18428 ? (_18426 << 4u) : 0u) + 752u), 2147483584u) >> 2u) * 4 + 0)));
                                _18456 = 65535u;
                            }
                            uint _18460 = min((((_169 + 608u) >> 5u) << 2u), 2147483584u);
                            bool _18461 = 65535u == _18456;
                            uint _18475;
                            uint _18476;
                            if (_18461)
                            {
                                uint _19878;
                                if (65535u != _18455)
                                {
                                    heap_RWTexture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((_18460 >> 2u) * 4 + 0))), 999999u))[uint2(_240, _241)] = asfloat(_18455).xxxx;
                                    _19878 = _18455;
                                }
                                else
                                {
                                    _19878 = 65535u;
                                }
                                _18475 = _19878;
                                _18476 = 65535u;
                            }
                            else
                            {
                                _18475 = _18455;
                                _18476 = _18456;
                            }
                            uint _19866;
                            uint _19872;
                            if (_18461)
                            {
                                _19866 = _18475;
                                _19872 = _18476;
                            }
                            else
                            {
                                heap_RWTexture2D_float4(min(asuint(asfloat(table_lists.Load<uint>((_18460 >> 2u) * 4 + 0))), 999999u))[uint2(_240, _241)] = asfloat(32768u | _18476).xxxx;
                                _19866 = _18475;
                                _19872 = _18476;
                            }
                            _19867 = _19866;
                            _19873 = _19872;
                        }
                        else
                        {
                            _19867 = _591;
                            _19873 = _591;
                        }
                        _19868 = _19867;
                        _19874 = _19873;
                        _20628 = _20627;
                    }
                    else
                    {
                        _19868 = _591;
                        _19874 = _591;
                        _20628 = _20619;
                    }
                    _19869 = _19868;
                    _19875 = _19874;
                    _19687 = _20628;
                }
                else
                {
                    _19869 = _591;
                    _19875 = _591;
                    _19687 = _20617;
                }
                if (_19687)
                {
                    return;
                }
                _19870 = _19869;
                _19876 = _19875;
            }
            _19871 = _19870;
            _19877 = _19876;
        }
        else
        {
            _19871 = 65535u;
            _19877 = 65535u;
        }
        _18489 = _19871;
        _18490 = _19877;
    }
    else
    {
        _18489 = 65535u;
        _18490 = 65535u;
    }
    // SM6.5 WaveMatch coalescing: 1 atomic per distinct valid bin in the wave (replaces O(32) loop).
    uint _18494 = min((((_169 + 352u) >> 5u) << 2u), 2147483584u);
    if (_18490 != 65535u)
    {
        uint4 m0 = WaveMatch(_18490);
        uint first0 = (m0.x != 0u) ? firstbitlow(m0.x) : (32u + firstbitlow(m0.y));
        if (first0 == WaveGetLaneIndex())
        {
            uint _18519 = _18490 * 4u;
            uint _18524 = table_lists.Load(_18494);
            uint _18532 = view_shifts.Load(min(min(_18524, 2097151u) << 2u, 2147483584u));
            uint _18533 = _18519 + _18532;
            uint _18541;
            heap_RWByteAddressBuffer(min(_18524, 999999u)).InterlockedAdd(min((_18533 < _18532) ? _18519 : _18533, 2147483584u) & ~3u, countbits(m0.x) + countbits(m0.y), _18541);
        }
    }
    uint _18555 = min((((_169 + 480u) >> 5u) << 2u), 2147483584u);
    if (_18489 != 65535u)
    {
        uint4 m1 = WaveMatch(_18489);
        uint first1 = (m1.x != 0u) ? firstbitlow(m1.x) : (32u + firstbitlow(m1.y));
        if (first1 == WaveGetLaneIndex())
        {
            uint _18580 = _18489 * 4u;
            uint _18585 = table_lists.Load(_18555);
            uint _18593 = view_shifts.Load(min(min(_18585, 2097151u) << 2u, 2147483584u));
            uint _18594 = _18580 + _18593;
            uint _18602;
            heap_RWByteAddressBuffer(min(_18585, 999999u)).InterlockedAdd(min((_18594 < _18593) ? _18580 : _18594, 2147483584u) & ~3u, countbits(m1.x) + countbits(m1.y), _18602);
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

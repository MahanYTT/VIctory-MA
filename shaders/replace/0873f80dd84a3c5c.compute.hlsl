// 0873f80dd84a3c5c, compute: (name not recorded).
//
// The layer's translation of the console program with its query sites as host ray queries (the translator's
// substitution of the walks, emit/sites.rs, by the program's entry in emit/sites/table.rs), turned into
// HLSL (dxil-spirv, then SPIRV-Cross) with its bindings restored as
// the translation makes them (README "Bindings"): heap views through ResourceDescriptorHeap typed as the
// translation's handles, at the slots it reads from the table lists (t252 space1), with this host's view
// heap clamps (null slot 999999); user data b0 space0, 20 dwords as the translation without a table entry
// numbers them (the substituted translation numbers every dword the code reads the same); each RayQuery
// with the flags the DXIL allocates it with; [WaveSize(32)] [numthreads(32, 1, 1)]; the structure views in
// 0873f80dd84a3c5c.compute.views (view 0 at t248 space1, table at root parameter 1 dword 32; view 1 at t249
// space1, table at root parameter 1 dword 8). Every name is a number of the decompile. Each TraceRayInline
// is marked with its site.
//
// The reading of the sites (the comments of the program's entry in emit/sites/table.rs):
//
// CS_RaytraceShadows_Mixed (wave32, 64-bit node test). Per thread a shadow ray from the
// pixel's position, moved along its normal by a distance h the pixel's record holds,
// towards the light (direction the negated constant vector at +0x110 of the constant
// buffer at table +0, the same in every lane; t max a root constant; t min a hundredth
// of h, in v7, which no walk writes). By a uniform root constant either the first
// structure's query, then the second structure's for the lanes it missed that the
// shadow test before it does not settle; or the second structure's query alone. Each
// walk keeps the committed triangle's node pointer (0 before the walk), leaves at the
// first commit, and the code after it reads the pointer only to form 0 for none, 1 for
// a triangle and 2 for another node type (its bit 2) and to test that against 0. The
// node tests' descriptors are constants made in the walk; the nodes' addresses are the
// view's base address shifted plus the node pointer.
//
// Site 1 (entry 0x6e0):
//   First structure: view at table +0x80 (s[0:3], loaded at 0x62c); the root
//   pointer loaded at 0x6b0 from header +48. Entered at 0x6e0 (from 0x6d4); 0x6d8,
//   which puts EXEC back, only by the back edge from 0xddc; leaves to 0xde0, which
//   puts back the EXEC saved before the walk. Ray as the node test at 0x930 names
//   it, copied from the prologue's before E. Instance mask: bit 31 of the
//   instance's +48 (0xa78), mask bit 7. The cull multiplier at 0xbe8 is 0: no
//   culling. No opaque test on the triangle path (force opaque); a commit ends the
//   lane's walk (0xca0: accept the first hit). A triangle is taken at
//   v7 <= t (0xc80) and t < t max. The committed pointer is v15.
//
// Site 2 (entry 0xf30):
//   Second structure, alone: view at table +0x20 (s[4:7], loaded at 0x5dc); the
//   root pointer loaded at 0xec0. Entered at 0xf30 (from 0xf24); 0xf28 only by the
//   back edge from 0x162c; leaves to 0x1630, which puts EXEC back. Node test at
//   0x1180. Mask: bit 30 (0x12c8), mask bit 6. The cull multiplier at 0x1438 is 1:
//   a negative denominator, a back face, is rejected: cull back faces. Force opaque,
//   first hit as the first walk; t min v7 (0x14d0). The committed pointer is v14.
//
// Site 3 (entry 0x1660):
//   Second structure after the first: the same view load as the site before; the
//   root pointer loaded at 0xe30. Entered at 0x1660 (from 0xe8c); 0x1658 only by
//   the back edge from 0x1d6c; leaves to 0x1d70, which puts EXEC back. Node test at
//   0x18b0. Mask bit 30 (0x19f8); cull multiplier 1 (0x1b78): cull back faces; t min
//   v7 (0x1c10). The committed pointer is v14. This walk writes registers the first
//   one writes, among them v15; the lanes that hit at the first site skip this one
//   and read the first site's v15 after it.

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
    uint _74 = gl_LocalInvocationIndex & 31u;
    uint4 _79 = asuint(_46_m0[1u]);
    uint _80 = _79.y;
    uint _112 = _79.z;
    uint _113 = _79.x;
    uint4 _117 = asuint(_46_m0[2u]);

    // Wave-uniform descriptor slots & tile header load.
    uint _tileListSlot = min(table_slot_u(_80, 64u), 999999u);
    uint _105 = WaveReadLaneFirst(asuint(heap_Buffer_float4(_tileListSlot).Load(min(gl_WorkGroupID.x + asuint(_46_m0[3u]).x, 134217727u)).x));
    bool lane_ok = ((_105 >> 27u) + 4294967295u) >= _74;

    uint _pixBufSlot = min(table_slot_u(_80, 96u), 999999u);
    uint _gbufSlot   = min(table_slot_u(_80, 192u), 999999u);

    uint _157 = 0u;
    uint _159 = 0u;
    uint _183 = 0xffffffffu;
    bool pixel_ok = false;
    if (lane_ok)
    {
        uint _155 = asuint(heap_Buffer_float4(_pixBufSlot).Load(min((_105 & 134217727u) + _74, 134217727u)).x);
        _157 = _155 >> 16u;
        _159 = _155 & 65535u;
        _183 = asuint(heap_Texture2D_float4(_gbufSlot).Load(int3(uint2(_159, _157), 0u)).x);
        pixel_ok = (_183 != 4294967295u) && ((2818572288u & _183) == 2281701376u);
    }
    if (!WaveActiveAnyTrue(pixel_ok))
    {
        return;
    }

    // Hoist ALL wave-uniform descriptor indirections & vectorized CBV loads out of divergent pixel_ok.
    uint _cb4128Base;
    ByteAddressBuffer _cb4128 = cbv_buf_u(table_slot_u(_113, 4128u), _cb4128Base);
    uint _c258Off = (_112 == 0u) ? 0u : ((_112 == 1u) ? 16u : 32u);
    uint _c331Off = (_112 == 0u) ? 48u : ((_112 == 1u) ? 64u : 80u);
    float _258f = asfloat(_cb4128.Load<uint>(min(_cb4128Base + _c258Off, 2147483584u) & ~3u));
    float _331f = asfloat(_cb4128.Load<uint>(min(_cb4128Base + _c331Off, 2147483584u) & ~3u));
    bool  _sameRes = (_258f == _331f);
    uint  _scaleX = 0u;
    uint  _scaleY = 0u;
    uint2 _jitterOff = uint2(0u, 0u);
    if (!_sameRes)
    {
        uint _337 = (_112 << 4u) | 8u;
        uint _338 = (_112 + 3u) << 4u;
        uint _400 = (_112 + 32u) << 4u;
        float2 _j0 = asfloat(_cb4128.Load2(min(_cb4128Base + (_337 & ~3u), 2147483584u) & ~3u));
        float2 _j1 = asfloat(_cb4128.Load2(min(_cb4128Base + (_338 & ~3u), 2147483584u) & ~3u));
        float _386 = _j1.y * _j0.y;
        float _392 = _j1.x * _j0.x;
        _scaleY = uint(round(((_j1.y == 0.0f) || (_j0.y == 0.0f)) ? 0.0f : _386));
        _scaleX = uint(round(((_j1.x == 0.0f) || (_j0.x == 0.0f)) ? 0.0f : _392));
        _jitterOff = _cb4128.Load2(min(_cb4128Base + (_400 & ~3u), 2147483584u) & ~3u);
    }
    float _rowStride = asfloat(_cb4128.Load<uint>(min(_cb4128Base + ((_112 << 4u) & ~3u), 2147483584u) & ~3u));

    uint _depthSlot = min(table_slot_u(_80, 224u), 999999u);
    uint _outSlot   = min(table_slot_u(_80, 256u), 999999u);
    RWBuffer<float4> _outBuf = heap_RWBuffer_float4(_outSlot);

    uint _camSlot = min(table_slot_u(_80, 160u), 999999u);
    uint _camSh   = shift_for_slot(_camSlot);
    ByteAddressBuffer _camBuf = heap_ByteAddressBuffer(_camSlot);
    float3 _camX = asfloat(_camBuf.Load3(raw_off_u(16u, _camSh)));
    float3 _camY = asfloat(_camBuf.Load3(raw_off_u(28u, _camSh)));
    float3 _camZ = asfloat(_camBuf.Load3(raw_off_u(40u, _camSh)));
    float2 _camS = asfloat(_camBuf.Load2(raw_off_u(76u, _camSh)));

    uint _cb288Base;
    ByteAddressBuffer _cb288 = cbv_buf_u(table_slot_u(_80, 288u), _cb288Base);
    float4 _695 = asfloat(_cb288.Load4(min(_cb288Base + 592u, 2147483584u) & ~3u));
    float4 _716 = asfloat(_cb288.Load4(min(_cb288Base + 608u, 2147483584u) & ~3u));
    float4 _737 = asfloat(_cb288.Load4(min(_cb288Base + 624u, 2147483584u) & ~3u));
    float4 _758 = asfloat(_cb288.Load4(min(_cb288Base + 640u, 2147483584u) & ~3u));

    float2 _c944 = 0.0f, _c956 = 0.0f, _c968 = 0.0f;
    float2 _c981 = 0.0f, _c993 = 0.0f, _c1006 = 0.0f;
    float2 _c1019 = 0.0f, _c1031 = 0.0f, _c1044 = 0.0f;
    if (_79.w == 0u)
    {
        _c944  = asfloat(_cb288.Load2(min(_cb288Base + 0u,   2147483584u) & ~3u));
        _c956  = asfloat(_cb288.Load2(min(_cb288Base + 16u,  2147483584u) & ~3u));
        _c968  = asfloat(_cb288.Load2(min(_cb288Base + 32u,  2147483584u) & ~3u));
        _c981  = asfloat(_cb288.Load2(min(_cb288Base + 144u, 2147483584u) & ~3u));
        _c993  = asfloat(_cb288.Load2(min(_cb288Base + 160u, 2147483584u) & ~3u));
        _c1006 = asfloat(_cb288.Load2(min(_cb288Base + 176u, 2147483584u) & ~3u));
        _c1019 = asfloat(_cb288.Load2(min(_cb288Base + 208u, 2147483584u) & ~3u));
        _c1031 = asfloat(_cb288.Load2(min(_cb288Base + 224u, 2147483584u) & ~3u));
        _c1044 = asfloat(_cb288.Load2(min(_cb288Base + 240u, 2147483584u) & ~3u));
    }

    uint _cb0Slot = min(table_slot_u(_80, 0u), 999999u);
    uint _cb0Sh   = shift_for_slot(_cb0Slot);
    float3 _lightDir = 0.0f - asfloat(heap_ByteAddressBuffer(_cb0Slot).Load3(raw_off_u(272u, _cb0Sh)));
    bool _lightDirValid = !any(isnan(_lightDir));
    float _1149 = float(_117.x);
    bool _1123 = (_117.y == 0u);

    if (!pixel_ok)
    {
        return;
    }

    uint _449;
    uint _450;
    if (_sameRes)
    {
        _449 = _159;
        _450 = _157;
    }
    else
    {
        uint _419 = _scaleY * _157;
        uint _421 = _scaleX * _159;
        uint _424 = 1013904223u + (_419 * 1664525u);
        uint _428 = 1013904223u + ((_424 + _421) * 1664525u);
        uint _431 = (_428 * 1664525u) + _424;
        uint _433 = (_431 >> 16u) ^ _431;
        uint _436 = ((_428 >> 16u) ^ _428) + (_433 * 1664525u);
        uint _438 = (_436 * 1664525u) + _433;
        _449 = (1u & (((_436 >> 16u) ^ _436) + _jitterOff.x)) + _421;
        _450 = (1u & (((_438 >> 16u) ^ _438) + _jitterOff.y)) + _419;
    }

    float _544 = (float(_450) + 0.5f) * 2.0f;
    float _547 = (float(_449) + 0.5f) * 2.0f;
    float _548 = mad(0.0004884005174972116947174072265625f, float(4095u & _183), -1.0f);
    float _551 = mad(0.0004884005174972116947174072265625f, float((_183 >> 12u) & 4095u), -1.0f);
    float _552 = mad(_rowStride, float(_157), float(_159));
    float _581 = heap_Texture2D_float4(_depthSlot).Load(int3(uint2(_159, _157), 0u)).x;
    float _658 = (1.0f - abs(_548)) - abs(_551);
    float _602 = 3.0f * _552;
    float _763 = (-0.0f) - _658;
    float _771 = clamp(((asuint(_763) & 2147483647u) == 0u) ? _763 : max(_763, _763), 0.0f, 1.0f);
    uint _772 = min(uint((_552 == 0.0f) ? 0.0f : _602), 134217727u);
    uint _775 = asuint(_outBuf[_772].x);
    float _778 = (-0.0f) - _771;
    float _783 = ((0.0f <= _548) ? _778 : _771) + _548;
    float _785 = mad((-0.0f) - _544, _camS.y, 1.0f);
    float _786 = mad(_547, _camS.x, -1.0f);
    float _787 = ((0.0f <= _551) ? _778 : _771) + _551;
    float _791 = _787 * _787;
    bool _792 = _787 == 0.0f;
    float _794 = mad(_camY.x, _786, mad(_785, _camY.y, _camY.z));
    float _795 = mad(_camX.x, _786, mad(_785, _camX.y, _camX.z));
    float _796 = mad(_camZ.x, _786, mad(_785, _camZ.y, _camZ.z));
    float _798 = _794 * _794;
    bool _799 = _794 == 0.0f;
    float _803 = rsqrt(mad(_658, _658, mad(_783, _783, _792 ? 0.0f : _791)));
    float _805 = rsqrt(mad(_796, _796, mad(_795, _795, _799 ? 0.0f : _798)));
    bool _807 = _803 == 0.0f;
    float _809 = (_792 || _807) ? 0.0f : (_787 * _803);
    float _813 = ((_783 == 0.0f) || _807) ? 0.0f : (_783 * _803);
    float _817 = (_807 || (_658 == 0.0f)) ? 0.0f : (_803 * _658);
    bool _819 = _805 == 0.0f;
    float _821 = (_819 || _799) ? 0.0f : (_805 * _794);
    bool _823 = _795 == 0.0f;
    bool _827 = _796 == 0.0f;
    bool _832 = _809 == 0.0f;
    float _837 = mad((_819 || _827) ? 0.0f : (_805 * _796), _817, mad((_819 || _823) ? 0.0f : (_805 * _795), _813, ((_821 == 0.0f) || _832) ? 0.0f : (_821 * _809))) * 2.0f;
    bool _839 = _837 == 0.0f;
    float _850 = (-0.0f) - ((_839 || _832) ? 0.0f : (_837 * _809));
    float _852 = (-0.0f) - ((_839 || (_817 == 0.0f)) ? 0.0f : (_837 * _817));
    float _854 = (-0.0f) - ((_839 || (_813 == 0.0f)) ? 0.0f : (_837 * _813));
    bool _857 = _581 == 0.0f;
    float _875 = f16tof32(32767u & _775);
    float _876 = mad(_875, mad(_805, _795, _854), (_857 || _823) ? 0.0f : (_581 * _795));
    float _879 = mad(_875, mad(_805, _794, _850), (_857 || _799) ? 0.0f : (_581 * _794));
    float _880 = mad(_875, mad(_805, _796, _852), (_857 || _827) ? 0.0f : (_581 * _796));

    bool _886 = _876 == 0.0f;
    float _897 = _758.x + mad(_737.x, _880, mad(_716.x, _879, ((_695.x == 0.0f) || _886) ? 0.0f : (_695.x * _876)));
    float _898 = _758.w + mad(_737.w, _880, mad(_716.w, _879, ((_695.w == 0.0f) || _886) ? 0.0f : (_695.w * _876)));
    bool _1122 = false;
    if (abs(_897) < _898)
    {
        float _913 = _758.y + mad(_737.y, _880, mad(_716.y, _879, ((_695.y == 0.0f) || _886) ? 0.0f : (_695.y * _876)));
        float _914 = _758.z + mad(_737.z, _880, mad(_716.z, _879, ((_695.z == 0.0f) || _886) ? 0.0f : (_695.z * _876)));
        _1122 = (abs(_913) < _898) && (0.0f <= _914);
    }
    bool _1124;
    if (_79.w != 0u)
    {
        _1124 = _1122;
    }
    else
    {
        float _1057 = mad(_c968.x, _880, mad(_c956.x, _879, ((_c944.x == 0.0f) || _886) ? 0.0f : (_c944.x * _876)));
        float _1058 = mad(_c968.y, _880, mad(_c956.y, _879, ((_c944.y == 0.0f) || _886) ? 0.0f : (_c944.y * _876)));
        float _1065 = abs(mad(_c981.x, _1057, _c1019.x));
        float _1066 = abs(mad(_c981.y, _1058, _c1019.y));
        uint _1068 = asuint(_1065), _1069 = asuint(_1066);
        float _1075 = (((_1068 | _1069) & 2147483647u) == 0u) ? asfloat(_1068 & _1069) : max(_1065, _1066);
        float _1077 = abs(mad(_c1006.x, _1057, _c1044.x));
        float _1078 = abs(mad(_c1006.y, _1058, _c1044.y));
        uint _1080 = asuint(_1077), _1081 = asuint(_1078);
        float _1087 = (((_1080 | _1081) & 2147483647u) == 0u) ? asfloat(_1080 & _1081) : max(_1077, _1078);
        float _1089 = abs(mad(_c993.x, _1057, _c1031.x));
        float _1090 = abs(mad(_c993.y, _1058, _c1031.y));
        uint _1092 = asuint(_1089), _1093 = asuint(_1090);
        float _1099 = (((_1092 | _1093) & 2147483647u) == 0u) ? asfloat(_1092 & _1093) : max(_1089, _1090);
        uint _1102 = asuint(_1075) | asuint(_1099);
        float _1106 = ((_1102 & 2147483647u) == 0u) ? asfloat(_1102) : min(_1075, _1099);
        uint _1109 = asuint(_1106) | asuint(_1087);
        _1124 = 1.0f > mad(((_1109 & 2147483647u) == 0u) ? asfloat(_1109) : min(_1106, _1087), 16.666667938232421875f, -7.0f);
    }

    if (!(_1122 ? _1124 : (_1124 && _1123)))
    {
        float _1145 = 0.00999999977648258209228515625f * _875;
        // Clamp the ray start to +0 but keep NaN for the ordered interval test.
        float _1148 = (_1145 > 0.0f || isnan(_1145)) ? _1145 : 0.0f;
        float3 _rayOrg = float3(_876, _879, _880);
        bool _rayValid = _lightDirValid && (_1148 <= _1149) && !any(isnan(_rayOrg));

        bool _hit = false;
        if (_rayValid)
        {
            RayDesc _ray = { _rayOrg, _1148, _lightDir, _1149 };
            if (_1123)
            {
                // Wave-uniform s9 == 0: site 2 against structure view 1 alone.
                RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH | RAY_FLAG_CULL_BACK_FACING_TRIANGLES | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> _q;
                _q.TraceRayInline(_40, 21u, 64u, _ray);
                _q.Proceed();
                _hit = (_q.CommittedStatus() == 1u);
            }
            else
            {
                // Wave-uniform s9 != 0: site 1 against structure view 0, then site 3 on miss when !_1124.
                RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> _q1;
                _q1.TraceRayInline(_39, 5u, 128u, _ray);
                _q1.Proceed();
                _hit = (_q1.CommittedStatus() == 1u);
                if (!_hit && !_1124)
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
            _outBuf[_772] = asfloat(_775 | 32768u).xxxx;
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

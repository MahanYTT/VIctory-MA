// 0f9382de73901605, compute: ScreenProbes_TraceRays_BVH_Shared_ShaderBinning. Its console code is f76abe011ea678b3's (the
// listings differ only in the container's words at 0x00-0x14), and this file is that program's replacement.
// The screen probes' rays through the scene's ray-tracing structure: one walk per probe ray whose candidate body is the
// shader-binning record lookup (site 1), then two walks with a facing body (sites 2 and 3).
//
// The layer's translation of the console program turned into HLSL with its walks left in (bindings as the translation
// makes them, README "Bindings"; [WaveSize(32)] [numthreads(64, 1, 1)]: the console's wave of 64 as two host waves,
// whose exchanges through group-shared words 1024 to 1026 and their barriers are the translation's), with these
// changes, each marked where it is (`// site N`; offsets are the console listing's):
// - site 1, the walk from E 0x868 to X 0x12f0: a host ray query of structure view 0 (t248, the view at +0x20 of the
//   table at root parameter 1, 0f9382de73901605.compute.views), RAY_FLAG_CULL_BACK_FACING_TRIANGLES (the walk's
//   cull multiplier 1 at 0xd90, with the instance's own facing flags), instance mask 0xda (0xc14), t min 0, and the ray
//   the code holds at E (origin P + 1e-4 * direction, the probe direction, t max). Its candidate body, the record
//   lookup (0xea4-0x117c), runs in the Proceed loop for each non-opaque candidate and commits where its decision does
//   (v62 == -1, 0x117c); it reads the candidate's t and, through the candidate's pointers (1 here), the instance's
//   +48 (InstanceID), +52 (contribution to the hit group index), +60 (0) and the triangle's +48 (geometry index << 8)
//   and +52/+56 (primitive index), each the query's candidate value. The code after X reads of the walk: the
//   committed triangle and instance pointers (1 on a hit, 0 on a miss), t (the committed t, else t max at E), the hit
//   kind (0xFE front, 0xFF back), the barycentrics I and J (bary.x, bary.y), the cap flag (the stop, below), and the
//   body's running values (v16/v20, v22, v29/v30, v38/v40), which the body carries from candidate to candidate as the
//   walk does; its loads through the committed pointers are the committed hit's instance +52 (contribution), +60 (0),
//   +112 (InstanceIndex) and triangle +48 (geometry index << 8), +52/+56 (primitive index).
// - sites 2 and 3, the walks from E 0x1678 to X 0x1e00 and from E 0x1fc8 to X 0x2750, for the lanes that enter
//   them: host ray queries of structure view 1 (t249, +0x80 of the same table), RAY_FLAG_FORCE_NON_OPAQUE (cull
//   multiplier 0 at 0x1b98 / 0x24e8, force field 8 at 0x1b9c / 0x24ec), instance mask 0xff (instance +48 > 0xffffff,
//   0x1a2c / 0x237c), t min 0, origin P, the probe direction, t max 10000. Each facing body (C 0x1c9c / 0x25ec) runs in
//   the Proceed loop for every candidate: it keeps the least t of the front faces met (v25 / v27) and commits back
//   faces (J, the select at 0x1cb0 / 0x2600); the instance's winding bit it XORs into the facing is 0 and the facing
//   is the query's CandidateTriangleFrontFace, which holds the instance's flip. The code after X reads the committed
//   triangle pointer (1 / 0), t (the committed t, else 10000), the front-face least t and the cap flag (the stop,
//   below); it loads nothing through the walk's pointers.
// - The stop, the same at the three sites: the console's walk counts its passes in a scalar register (site 1 s69 from
//   0x818, site 2 s56 from 0x164c, site 3 s27 from 0x1f9c), adds 1 each pass and, when the cap is at most the count
//   (`s_cmp_le_u32` s68, count at 0xa2c / 0x1840 / 0x2190), leaves with its cap flag all ones (v44 / v46 / v48, else
//   0). The cap s68 is the dword at +0x78 of the pass constants (the view at +0x180 of the table at root parameter 1,
//   loaded at 0x5a4), which the title sets to 0xFFFF; here it is _1165, the program's own load of that dword. Each
//   Proceed loop counts the candidates it is entered for from 0 and, before the body runs for one, adds 1 and tests
//   _1165 <= the count; at the cap it sets the site's flag (_1499 / _5042 / _7532) to all ones, ends the query
//   (Abort) and leaves, the committed hit as it stands. The code after X reads the flag as the console's does; it
//   does not read the count. The console's count is one for the wave of 64, but every lane enters the walk at E with
//   the others and only leaves it, one pass a round for each lane still in, so for a lane still walking the wave's
//   count is the lane's own pass count; the host's count is the lane's own, in either of the two host waves. A pass
//   of the console's walk is a node visit and a pass of the candidate loop is a candidate, and a ray meets at most
//   as many candidates as it visits nodes: the host's stop never ends a ray the console's would not have ended; it
//   may let one go on that the console's would have ended.
// - The walks' other registers keep their values at E: followed per lane through the console code from each X, with
//   the other walks as queries, no lane reads one before writing it.
// - The root loads before the walks (header +48) are gone; so are the walks' group-shared stacks and the six LDS
//   meetings between the program's first exchange and its last exchanges, which ordered only the stacks; with the
//   walks goes the translation's bound on their loops (4096 passes).
// - Title memory by address (t254, u253), which only the walks and the loads through their pointers read, is not
//   declared (the host still binds it): no memory_copy_* read is left. The stores are the translation's.
// Not established: that the host's facing (CandidateTriangleFrontFace and the back-face cull) is the console's
// (the sign of the walk's triangle-test denominator, the instance's winding bit); that the ray flags the walks'
// multipliers select are those named above, which rests on the 9ac4b1d124bf5473 reading of the same code.
// Not established either: that no running value of the record body at site 1 takes the candidate's instance
// address, which the body still computes from the view's address words and the candidate's pointers (1): the
// compiler finds that address reaching the running values through the body's if-converted selects, in arms the
// candidate's own conditions were not followed through to rule out. The walk's other registers reach the bodies
// only in arms the candidate does not take (the compiled body does not depend on them).


// Force all geometry opaque on hardware traversal to prevent RTX 0x887A0005/0x887A0006 hangs.
uint force_opaque(uint f) { return (f & ~2u) | 1u; }

static uint _737;

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
// The host top level of structure view 0 (the table at root parameter 1, +0x20: site 1).
RaytracingAccelerationStructure scene0 : register(t248, space1);
// The host top level of structure view 1 (the table at root parameter 1, +0x80: sites 2 and 3).
RaytracingAccelerationStructure scene1 : register(t249, space1);
cbuffer _44_46 : register(b0, space0)
{
    float4 _46_m0[4] : packoffset(c0);
};


// The views the code takes from the view heap by index, typed as the translation's handles.
Buffer<float4> heap_Buffer_float4(uint i) { Buffer<float4> r = ResourceDescriptorHeap[i]; return r; }
ByteAddressBuffer heap_ByteAddressBuffer(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
RWBuffer<float4> heap_RWBuffer_float4(uint i) { RWBuffer<float4> r = ResourceDescriptorHeap[i]; return r; }
RWByteAddressBuffer heap_RWByteAddressBuffer(uint i) { RWByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }

static uint3 gl_WorkGroupID;
static uint gl_LocalInvocationIndex;
struct SPIRV_Cross_Input
{
    uint3 gl_WorkGroupID : SV_GroupID;
    uint gl_LocalInvocationIndex : SV_GroupIndex;
};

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
    uint4 _63 = asuint(_46_m0[2u]);
    uint _65 = gl_WorkGroupID.x + _63.x;
    uint _81 = gl_LocalInvocationIndex;
    uint4 _86 = asuint(_46_m0[1u]);
    uint _87 = _86.y;
    uint _90 = _86.x;
    uint _91 = _63.y;
    uint _92 = _63.z;
    uint _93 = _63.w;
    uint4 _96 = asuint(_46_m0[3u]);
    uint _97 = _96.x;
    uint _98 = _96.y;
    uint _100 = gl_LocalInvocationIndex;
    uint _101 = _100 & 63u;
    uint _11312;
    uint _11313;
    uint _11314;
    uint _11315;
    if (_65 == 4294967295u)
    {
        _11312 = 65535u;
        _11313 = 0u;
        _11314 = 0u;
        _11315 = 0u;
    }
    else
    {
        uint _134 = (_65 << 7u) + _81;
        uint _135 = _65 * 12u;
        uint _137 = min(_134, 134217727u);
        uint _141 = asuint(heap_Buffer_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_90 + 224u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u)).Load(_137).x);
        uint _151 = asuint(asfloat(table_lists.Load<uint>((min((((_87 + 160u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _152 = min(_151, 999999u);
        uint _163 = asuint(asfloat(view_shifts.Load<uint>((min((min(_151, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _169 = _135 + _163;
        ByteAddressBuffer _buf152 = heap_ByteAddressBuffer(_152);
        uint3 _w152 = _buf152.Load3(min(((_169 < _163) ? _135 : _169), 2147483584u) & ~3u);
        uint _177 = _w152.x;
        float _186 = asfloat(_w152.y);
        uint _w189 = _w152.z;
        bool _198 = !(_186 >= 0.0f);
        bool _200 = 1073741823u < _141;
        uint _206 = min((((_90 + 608u) >> 5u) << 2u), 2147483584u);
        uint _211 = min((((_90 + 896u) >> 5u) << 2u), 2147483584u);
        uint _221 = asuint(asfloat(table_lists.Load<uint>((min((((_87 + 96u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _222 = min(_221, 999999u);
        uint _231 = asuint(asfloat(view_shifts.Load<uint>((min((min(_221, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        ByteAddressBuffer _buf222 = heap_ByteAddressBuffer(_222);
        bool _237 = _198 ? false : (!_200);
        float _252 = 0.5f + asfloat(_237 ? asuint(float((_177 >> 13u) & 8191u)) : 0u);
        float _260 = 0.5f + asfloat(_237 ? asuint(float(_177 & 8191u)) : 0u);
        uint _271 = _237 ? asuint(mad(0.0002441704273223876953125f, asfloat(_237 ? asuint(float(_237 ? (8191u & _141) : 0u)) : 0u), -1.0f)) : _141;
        uint _275 = _237 ? asuint(mad(0.0002441704273223876953125f, asfloat(_237 ? asuint(float(_237 ? ((_141 >> 13u) & 8191u) : _141)) : 0u), -1.0f)) : 0u;
        uint _303 = 76u + _231;
        float2 _w311_320 = asfloat(_buf222.Load2(min(((_303 < _231) ? 76u : _303), 2147483584u) & ~3u));
        float _311 = _w311_320.x;
        float _320 = _w311_320.y;
        uint _321 = 16u + _231;
        uint _348 = 28u + _231;
        uint _276 = 40u + _231;
        float3 _m222_0 = asfloat(_buf222.Load3(min(((_321 < _231) ? 16u : _321), 2147483584u) & ~3u));
        float3 _m222_1 = asfloat(_buf222.Load3(min(((_348 < _231) ? 28u : _348), 2147483584u) & ~3u));
        float3 _m222_2 = asfloat(_buf222.Load3(min(((_276 < _231) ? 40u : _276), 2147483584u) & ~3u));
        float _374 = asfloat(_271);
        float _376 = 1.0f - abs(_374);
        uint _382 = _237 ? (2147483647u & _271) : 0u;
        float _387 = asfloat(_275);
        float _389 = asfloat(_237 ? asuint(_376) : 0u) - abs(_387);
        float _392 = asfloat(_237 ? asuint(_389) : 0u);
        float _394 = 1.0f - abs(_392);
        float _397 = _320 + _320;
        float _400 = _311 + _311;
        float _404 = (-0.0f) - asfloat(_237 ? asuint(_397) : 0u);
        float _415 = asfloat(_237 ? asuint(mad(_404, asfloat(_237 ? asuint(_252) : 0u), 1.0f)) : 0u);
        float _425 = asfloat(_237 ? asuint(mad(asfloat(_237 ? asuint(_400) : 4294967295u), asfloat(_237 ? asuint(_260) : 0u), -1.0f)) : 0u);
        float _438 = asfloat(_237 ? asuint(mad(_m222_0.x, _425, asfloat(_237 ? asuint(mad(_415, _m222_0.y, _m222_0.z)) : 0u))) : 0u);
        float _439 = _186 * _438;
        bool _440 = _186 == 0.0f;
        float _446 = asfloat(_237 ? asuint(mad(_m222_1.x, _425, asfloat(_237 ? asuint(mad(_415, _m222_1.y, _m222_1.z)) : 4294967295u))) : 4294967295u);
        float _447 = _186 * _446;
        float _453 = asfloat(_237 ? asuint(mad(_m222_2.x, _425, asfloat(_237 ? asuint(mad(_415, _m222_2.y, _m222_2.z)) : 4294967295u))) : 4294967295u);
        float _454 = _186 * _453;
        uint _460 = _237 ? 0u : 4294967295u;
        float _461 = asfloat(_237 ? asuint(_394) : 0u);
        bool _466 = _198 ? false : (_200 ? false : ((0.0f < _461) || (0.0f > _461)));
        float _467 = 1.0f / _461;
        float _472 = asfloat(_237 ? (2147483647u & _275) : 31u) - asfloat(_382);
        uint _479 = _466 ? asuint(mad(asfloat(_466 ? asuint(_472) : _382), asfloat(_466 ? asuint(_467) : _460), 1.0f)) : _382;
        float _480 = asfloat(_479);
        float _481 = 0.785398185253143310546875f * _480;
        uint _486 = _466 ? asuint((_480 == 0.0f) ? 0.0f : _481) : _460;
        float _487 = asfloat(_486);
        float _488 = 0.15915493667125701904296875f * _487;
        float _494 = (-0.0f) - _461;
        uint _510 = _177 >> 26u;
        bool _512 = (_w189 & 117440512u) == 50331648u;
        float _515 = (-0.0f) - asfloat(_237 ? asuint(trunc(asfloat(_237 ? asuint((_487 == 0.0f) ? 0.0f : _488) : 31u))) : 31u);
        bool _520 = (_510 & 4u) == 0u;
        float _521 = asfloat(_237 ? asuint(mad(_487, 0.15915493667125701904296875f, _515)) : 31u);
        float _523 = _521 - round(_521);
        float _525 = (_521 == 0.0f) ? _521 : _523;
        float _526 = _525 * 6.283185482025146484375f;
        float _529 = abs(_525);
        uint _534 = _237 ? asuint((_529 == 0.25f) ? 0.0f : cos(_526)) : _486;
        float _535 = asfloat(_237 ? asuint(sqrt(asfloat(_237 ? asuint(mad(_494, _461, 2.0f)) : _479))) : _479);
        float _536 = _535 * _461;
        uint _545 = _237 ? asuint(mad(_494, _461, 1.0f)) : 0u;
        uint _550 = _237 ? asuint((_529 == 0.5f) ? 0.0f : sin(_526)) : 31u;
        uint _552 = _237 ? (2147483647u & _534) : 4294967295u;
        float _558 = (-0.0f) - abs(asfloat(_534));
        float _565 = asfloat(_237 ? asuint((_198 ? false : (_200 ? false : (0.0f > _374))) ? _558 : asfloat(_552)) : _141);
        float _566 = asfloat(_237 ? asuint(((_535 == 0.0f) || (_461 == 0.0f)) ? 0.0f : _536) : _479);
        float _567 = _565 * _566;
        bool _569 = _566 == 0.0f;
        uint _573 = _237 ? asuint(((_565 == 0.0f) || _569) ? 0.0f : _567) : _141;
        float _579 = (-0.0f) - abs(asfloat(_550));
        uint _584 = _237 ? (2147483647u & _545) : 31u;
        float _586 = asfloat(_237 ? asuint((_198 ? false : (_200 ? false : (0.0f > _387))) ? _579 : asfloat(_237 ? (2147483647u & _550) : _486)) : 0u);
        float _587 = _586 * _566;
        uint _592 = _237 ? asuint(((_586 == 0.0f) || _569) ? 0.0f : _587) : 0u;
        float _599 = (-0.0f) - abs(asfloat(_545));
        uint _602 = _237 ? asuint((_198 ? false : (_200 ? false : (0.0f > _392))) ? _599 : asfloat(_584)) : 0u;
        uint _685;
        uint _686;
        uint _687;
        if (_198 ? false : (_200 ? false : (_512 ? (!_520) : true)))
        {
            _685 = _545;
            _686 = _237 ? 0u : _479;
            _687 = _584;
        }
        else
        {
            uint _623 = _237 ? asuint(heap_Buffer_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_87 + 64u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u)).Load(_137).x) : 0u;
            uint _633 = asuint(asfloat(table_lists.Load<uint>((min((((_87 + 384u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
            bool _635 = (_633 >> 31u) != 0u;
            uint _640 = min((_635 ? 606783u : _633), 999999u);
            uint _645 = min(((_635 ? (_633 << 4u) : 0u) + 272u), 2147483584u) >> 2u;
            float4 _658 = asfloat(uint4(heap_ByteAddressBuffer(_640).Load<uint>(_645 * 4 + 0), heap_ByteAddressBuffer(_640).Load<uint>((_645 + 1u) * 4 + 0), heap_ByteAddressBuffer(_640).Load<uint>((_645 + 2u) * 4 + 0), heap_ByteAddressBuffer(_640).Load<uint>((_645 + 3u) * 4 + 0)));
            float _659 = _658.x;
            float _663 = _658.y - _659;
            float _666 = asfloat(_623);
            uint _670 = _237 ? asuint(clamp(mad(_666, _658.z, _658.w), 0.0f, 1.0f)) : 31u;
            uint _675 = _237 ? asuint(mad(asfloat(_237 ? asuint(_663) : _479), asfloat(_670), _659)) : _479;
            uint _678 = _675 | _623;
            _685 = _623;
            _686 = _237 ? asuint(((_678 & 2147483647u) == 0u) ? asfloat(_678) : min(asfloat(_675), _666)) : _479;
            _687 = _670;
        }
        uint _688 = _237 ? 1034147594u : _685;
        uint _694 = _237 ? 0u : _687;
        uint _700 = _237 ? ((_198 ? false : (_200 ? false : (_512 && _520))) ? _688 : 1017370378u) : _685;
        uint _705 = (_198 ? false : (_200 ? false : ((119u < _81) && ((1u & _510) == 1u)))) ? _700 : _686;
        uint _706 = _237 ? _705 : _685;
        float _708 = asfloat(_706);
        bool _711 = _198 ? false : (_200 ? false : (0.0f == _708));
        float _712 = asfloat(_237 ? asuint((_440 || (_446 == 0.0f)) ? 0.0f : _447) : 0u);
        float _713 = _712 * _712;
        bool _714 = _712 == 0.0f;
        uint _721 = min((((_87 + 384u) >> 5u) << 2u), 2147483584u);
        uint _726 = asuint(asfloat(table_lists.Load<uint>((_721 >> 2u) * 4 + 0)));
        bool _728 = (_726 >> 31u) != 0u;
        uint _732 = min((_728 ? 606783u : _726), 999999u);
        uint _base721 = _728 ? (_726 << 4u) : 0u;
        ByteAddressBuffer _buf721 = heap_ByteAddressBuffer(_732);
        float _746 = asfloat(_237 ? asuint((_440 || (_438 == 0.0f)) ? 0.0f : _439) : 0u);
        float _751 = asfloat(_237 ? asuint((_440 || (_453 == 0.0f)) ? 0.0f : _454) : 0u);
        uint _759 = _711 ? asuint(rsqrt(asfloat(_711 ? asuint(mad(_751, _751, asfloat(_711 ? asuint(mad(_746, _746, asfloat(_711 ? asuint(_714 ? 0.0f : _713) : _694))) : _694))) : _694))) : 3212836864u;
        float _761 = asfloat(_759);
        float _762 = _746 * _761;
        bool _764 = _761 == 0.0f;
        float _769 = _712 * _761;
        uint _773 = _711 ? asuint((_714 || _764) ? 0.0f : _769) : _552;
        float _774 = _751 * _761;
        uint _779 = _711 ? asuint(((_751 == 0.0f) || _764) ? 0.0f : _774) : 0u;
        float _780 = asfloat(_711 ? asuint(((_746 == 0.0f) || _764) ? 0.0f : _762) : _694);
        float _781 = (-0.0f) - asfloat(_buf721.Load<uint>(((min((_base721 + 96u), 2147483584u) >> 2u) + 1u) * 4 + 0));
        float _782 = _780 * _781;
        bool _784 = _781 == 0.0f;
        uint _788 = _711 ? asuint(((_780 == 0.0f) || _784) ? 0.0f : _782) : (_237 ? 0u : _486);
        float _789 = asfloat(_773);
        float _790 = _789 * _781;
        uint _795 = _711 ? asuint(((_789 == 0.0f) || _784) ? 0.0f : _790) : (_237 ? 0u : _686);
        float _796 = asfloat(_779);
        float _797 = _796 * _781;
        uint _802 = _711 ? asuint(((_796 == 0.0f) || _784) ? 0.0f : _797) : _694;
        uint _807 = asuint(asfloat(table_lists.Load<uint>((_211 >> 2u) * 4 + 0)));
        uint _808 = min(_807, 999999u);
        uint _817 = asuint(asfloat(view_shifts.Load<uint>((min((min(_807, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        ByteAddressBuffer _buf211 = heap_ByteAddressBuffer(_808);
        uint _lim1836 = _buf211.Load<uint>((min(((1836u + _817 < _817) ? 1836u : (1836u + _817)), 2147483584u) >> 2u) * 4u) + 4294967295u;
        uint _lim1840 = _buf211.Load<uint>((min(((1840u + _817 < _817) ? 1840u : (1840u + _817)), 2147483584u) >> 2u) * 4u) + 4294967295u;
        uint _818 = 1200u + _817;
        uint _854 = 1292u + _817;
        float4 _c1200_0 = asfloat(_buf211.Load4(min(((_818 < _817) ? 1200u : _818), 2147483584u) & ~3u));
        float _c1292_0 = asfloat(_buf211.Load<uint>((min(((_854 < _817) ? 1292u : _854), 2147483584u) >> 2u) * 4u));
        float _863 = asfloat(_573);
        float _867 = asfloat(_592);
        float _871 = asfloat(_602);
        float _879 = asfloat(_237 ? asuint(mad(_708, _863, _746)) : 0u) + asfloat(_788);
        uint _881 = _237 ? asuint(_879) : 0u;
        float _884 = asfloat(_237 ? asuint(mad(_708, _867, _712)) : 0u) + asfloat(_795);
        uint _886 = _237 ? asuint(_884) : 0u;
        float _889 = asfloat(_237 ? asuint(mad(_708, _871, _751)) : 0u) + asfloat(_802);
        uint _891 = _237 ? asuint(_889) : 0u;
        float _892 = asfloat(_881);
        float _896 = asfloat(_891);
        float _900 = asfloat(_886);
        uint _910 = _237 ? asuint(mad(_c1200_0.w, _892, _c1200_0.x)) : _802;
        uint _912 = _237 ? asuint(mad(_c1200_0.w, _900, _c1200_0.y)) : _788;
        uint _914 = _237 ? asuint(mad(_c1292_0, _896, _c1200_0.z)) : _773;
        uint _917;
        bool _963;
        bool _11925;
        bool _12284;
        uint _904 = 0u;
        uint _906 = 0u;
        uint _908 = _795;
        uint _916 = _779;
        bool _918 = _237;
        bool _920 = _237;
        uint _909;
        float _922;
        bool _924;
        float _925;
        bool _927;
        float _928;
        bool _930;
        uint _931;
        for (;;)
        {
            _922 = asfloat(_910);
            _924 = abs(_922) > 1.0f;
            _925 = asfloat(_912);
            _927 = abs(_925) > 1.0f;
            _928 = asfloat(_914);
            _930 = abs(_928) > 1.0f;
            _909 = _918 ? _906 : _908;
            _931 = _918 ? 0u : _916;
            _917 = (_918 && (_924 || (_927 || _930))) ? ((_lim1836 > _906) ? 4294967295u : 0u) : _931;
            _963 = 4294967295u == _917;
            if (_918 ? (_963 && _920) : _920)
            {
                uint _907 = _906 + 1u;
                uint _11244 = _907 << 4u;
                uint _11245 = _11244 + 1200u;
                uint _11246 = _11244 + 1292u;
                uint _11262 = _11245 + _817;
                uint _11297 = _11246 + _817;
                float4 _row = asfloat(_buf211.Load4(min(((_11262 < _817) ? _11245 : _11262), 2147483584u) & ~3u));
                float _sz = asfloat(_buf211.Load<uint>((min(((_11297 < _817) ? _11246 : _11297), 2147483584u) >> 2u) * 4u));
                bool _919 = _918 && _963;
                uint _905 = _904 + 1u;
                bool _921 = _918 ? _963 : true;
                if (_905 < 4096u)
                {
                    _904 = _905;
                    _906 = _907;
                    _908 = _909;
                    _910 = _919 ? asuint(mad(_row.w, _892, _row.x)) : _910;
                    _912 = _919 ? asuint(mad(_row.w, _900, _row.y)) : _912;
                    _914 = _919 ? asuint(mad(_sz, _896, _row.z)) : _914;
                    _916 = _917;
                    _918 = _919;
                    _920 = _921;
                    continue;
                }
                else
                {
                    _12284 = true;
                    _11925 = false;
                    break;
                }
            }
            else
            {
                _12284 = false;
                _11925 = true;
                break;
            }
        }
        bool _11923;
        uint _11948;
        uint _11953;
        uint _11958;
        uint _11963;
        if (_11925)
        {
            uint _968 = _237 ? asuint(mad(_922, 0.5f, 0.5f)) : _910;
            uint _971 = _237 ? asuint(mad(_925, 0.5f, 0.5f)) : _912;
            uint _974 = _237 ? asuint(mad(_928, 0.5f, 0.5f)) : _914;
            float _975 = asfloat(_968);
            bool _976 = 1.0f < _975;
            float _977 = asfloat(_971);
            bool _978 = 1.0f < _977;
            float _979 = asfloat(_974);
            bool _980 = 1.0f < _979;
            bool _1014 = (0.0f <= _977) && ((0.0f <= _975) && ((0.0f <= _979) && ((_510 & 8u) != 0u)));
            bool _1019 = _198 ? false : (_200 ? false : (_976 ? false : (_978 ? false : (_980 ? false : _1014))));
            uint _1038 = 1032u + _817;
            float2 _c160 = asfloat(_buf721.Load2(min((_base721 + 160u), 2147483584u) & ~3u));
            float _1065 = _c160.x;
            uint _1071 = 1052u + (_1019 ? ((_1019 ? uint(int(asfloat(_1019 ? asuint(float(_909)) : _909))) : _909) << 4u) : _909);
            uint _1073 = _1071 + _817;
            float _1086 = 3.4641015529632568359375f * _1065;
            uint _1091 = _1019 ? asuint((_1065 == 0.0f) ? 0.0f : _1086) : _971;
            float _1093 = 1.0f / asfloat(_1019 ? asuint(float(_buf211.Load<uint>((min(((_1038 < _817) ? 1032u : _1038), 2147483584u) >> 2u) * 4u))) : _968);
            uint _1095 = _1019 ? asuint(_1093) : _968;
            float _1096 = asfloat(_1091);
            float _1097 = asfloat(_1019 ? _buf211.Load<uint>((min(((_1073 < _817) ? _1071 : _1073), 2147483584u) >> 2u) * 4u) : _909);
            float _1098 = _1096 * _1097;
            uint _1104 = _1019 ? asuint(((_1096 == 0.0f) || (_1097 == 0.0f)) ? 0.0f : _1098) : _909;
            float _1105 = asfloat(_1104);
            float _1106 = asfloat(_1095);
            float _1107 = _1105 * _1106;
            uint _1141;
            if (_198 || (_200 || (_976 || (_978 || (_980 || _1014)))))
            {
                _1141 = _1019 ? asuint(((_1105 == 0.0f) || (_1106 == 0.0f)) ? 0.0f : _1107) : ((_198 ? false : (_200 ? false : (_976 || (_978 || _980)))) ? asuint(_c160.y) : 65535u);
            }
            else
            {
                _1141 = asuint(_c160.y);
            }
            uint _1165 = _buf721.Load<uint>(((min((_base721 + 112u), 2147483584u) >> 2u) + 2u) * 4u);
            bool _1193 = isnan(asfloat(_881));
            bool _1215 = isnan(asfloat(_886));
            bool _1239 = isnan(asfloat(_891));
            uint _1243 = _237 ? 4294967295u : _914;
            bool _1256 = _198 ? false : (_200 ? false : (_1193 ? false : (_1215 ? false : (!_1239))));
            uint _4824;
            uint _4825;
            uint _4826;
            uint _4827;
            uint _4828;
            uint _4829;
            uint _4830;
            uint _4831;
            uint _4832;
            uint _4833;
            uint _4834;
            uint _4835;
            uint _4836;
            uint _4837;
            uint _4838;
            uint _4839;
            uint _4840;
            uint _4841;
            uint _4842;
            uint _4843;
            uint _4844;
            uint _4845;
            uint _4846;
            uint _4847;
            uint _4848;
            uint _4849;
            uint _4850;
            uint _4851;
            uint _4852;
            uint _4853;
            uint _4854;
            uint _4855;
            uint _4856;
            uint _4857;
            uint _4858;
            uint _4859;
            uint _4860;
            uint _4861;
            uint _4862;
            uint _4863;
            uint _4864;
            uint _4865;
            uint _4866;
            uint _4867;
            uint _4868;
            uint _4869;
            uint _4870;
            bool _11927;
            bool _12288;
            if (_198 || (_200 || (_1193 || (_1215 || (_1239 || isinf(asfloat(_886)) || isinf(asfloat(_881)) || isinf(asfloat(_891)))))))
            {
                _4824 = _1256 ? 0u : (_237 ? 0u : _1104);
                _4825 = _1256 ? 31u : (_237 ? 31u : _1095);
                _4826 = _1256 ? 4294967295u : (_237 ? 4294967295u : _1091);
                _4827 = _1256 ? 4294967295u : _1243;
                _4828 = _1256 ? 0u : (_237 ? 0u : _917);
                _4829 = 0u;
                _4830 = 4294967295u;
                _4831 = _1256 ? 3212836864u : (_237 ? 3212836864u : _759);
                _4832 = 0u;
                _4833 = 0u;
                _4834 = 0u;
                _4835 = 0u;
                _4836 = _1141;
                _4837 = 0u;
                _4838 = 0u;
                _4839 = 0u;
                _4840 = 0u;
                _4841 = 0u;
                _4842 = 0u;
                _4843 = 0u;
                _4844 = _1256 ? 4294967295u : (_237 ? 4294967295u : 0u);
                _4845 = 0u;
                _4846 = 0u;
                _4847 = 0u;
                _4848 = 0u;
                _4849 = 0u;
                _4850 = 0u;
                _4851 = 0u;
                _4852 = 0u;
                _4853 = 0u;
                _4854 = 0u;
                _4855 = 0u;
                _4856 = 0u;
                _4857 = 0u;
                _4858 = 0u;
                _4859 = 0u;
                _4860 = 0u;
                _4861 = 0u;
                _4862 = 0u;
                _4863 = 0u;
                _4864 = 0u;
                _4865 = 0u;
                _4866 = 0u;
                _4867 = 0u;
                _4868 = 0u;
                _4869 = 0u;
                _4870 = 0u;
                _12288 = _12284;
                _11927 = true;
            }
            else
            {
                uint _12075;
                uint _12079;
                uint _12083;
                uint _12087;
                uint _12091;
                uint _12095;
                uint _12099;
                uint _12103;
                uint _12107;
                uint _12111;
                uint _12115;
                uint _12119;
                uint _12123;
                uint _12127;
                uint _12131;
                uint _12135;
                uint _12139;
                uint _12143;
                uint _12147;
                uint _12151;
                uint _12155;
                uint _12159;
                uint _12163;
                uint _12167;
                uint _12171;
                uint _12175;
                uint _12179;
                uint _12183;
                uint _12187;
                uint _12191;
                uint _12195;
                uint _12199;
                uint _12203;
                uint _12207;
                uint _12211;
                uint _12215;
                uint _12219;
                uint _12223;
                uint _12227;
                uint _12231;
                uint _12235;
                uint _12239;
                uint _12243;
                uint _12247;
                uint _12251;
                uint _12255;
                uint _12259;
                bool _12287;
                bool _12303;
                if (any(!isfinite(float3(asfloat(_592), asfloat(_573), asfloat(_602)))))
                {
                    _12075 = 0u;
                    _12079 = 31u;
                    _12083 = 4294967295u;
                    _12087 = 4294967295u;
                    _12091 = 0u;
                    _12095 = 0u;
                    _12099 = 4294967295u;
                    _12103 = 3212836864u;
                    _12107 = 0u;
                    _12111 = 0u;
                    _12115 = 0u;
                    _12119 = 0u;
                    _12123 = _1141;
                    _12127 = 0u;
                    _12131 = 0u;
                    _12135 = 0u;
                    _12139 = 0u;
                    _12143 = 0u;
                    _12147 = 0u;
                    _12151 = 0u;
                    _12155 = 4294967295u;
                    _12159 = 0u;
                    _12163 = 0u;
                    _12167 = 0u;
                    _12171 = 0u;
                    _12175 = 0u;
                    _12179 = 0u;
                    _12183 = 0u;
                    _12187 = 0u;
                    _12191 = 0u;
                    _12195 = 0u;
                    _12199 = 0u;
                    _12203 = 0u;
                    _12207 = 0u;
                    _12211 = 0u;
                    _12215 = 0u;
                    _12219 = 0u;
                    _12223 = 0u;
                    _12227 = 0u;
                    _12231 = 0u;
                    _12235 = 0u;
                    _12239 = 0u;
                    _12243 = 0u;
                    _12247 = 0u;
                    _12251 = 0u;
                    _12255 = 0u;
                    _12259 = 0u;
                    _12287 = _12284;
                    _12303 = true;
                }
                else
                {
                    uint _12074;
                    uint _12078;
                    uint _12082;
                    uint _12086;
                    uint _12090;
                    uint _12094;
                    uint _12098;
                    uint _12102;
                    uint _12106;
                    uint _12110;
                    uint _12114;
                    uint _12118;
                    uint _12122;
                    uint _12126;
                    uint _12130;
                    uint _12134;
                    uint _12138;
                    uint _12142;
                    uint _12146;
                    uint _12150;
                    uint _12154;
                    uint _12158;
                    uint _12162;
                    uint _12166;
                    uint _12170;
                    uint _12174;
                    uint _12178;
                    uint _12182;
                    uint _12186;
                    uint _12190;
                    uint _12194;
                    uint _12198;
                    uint _12202;
                    uint _12206;
                    uint _12210;
                    uint _12214;
                    uint _12218;
                    uint _12222;
                    uint _12226;
                    uint _12230;
                    uint _12234;
                    uint _12238;
                    uint _12242;
                    uint _12246;
                    uint _12250;
                    uint _12254;
                    uint _12258;
                    bool _12286;
                    bool _12302;
                    {
                        float _1355 = mad(9.9999997473787516355514526367188e-05f, _863, _892);
                        uint _1357 = asuint(_1355);
                        float _1358 = mad(9.9999997473787516355514526367188e-05f, _867, _900);
                        uint _1359 = asuint(_1358);
                        float _1360 = mad(9.9999997473787516355514526367188e-05f, _871, _896);
                        uint _1361 = asuint(_1360);
                        uint _1362 = (0.0f <= asfloat(_1141)) ? _1141 : 1176256512u;
                        uint _1364 = _93 & 4294967040u;
                        uint _1366 = _97 & 255u;
                        uint _1367 = _1364 | 48u;
                        uint _1377 = uint((uint64_t(_93) | (uint64_t(_97 & 65535u) << 32ull)) >> 8ull);
                        uint _1416 = asuint(asfloat((1u)));
                        uint _1425 = (_101 < 32u) ? 0u : (_101 - 32u);
                        uint _1433 = (countbits((_1425 >= 32u) ? 4294967295u : ((1u << (_1425 & 31u)) - 1u)) + countbits((_101 >= 32u) ? 4294967295u : ((1u << (_101 & 31u)) - 1u))) << 2u;
                        uint _1439;
                        uint _1445;
                        uint _1447;
                        uint _1449;
                        uint _1453;
                        uint _1457;
                        uint _1459;
                        uint _1477;
                        uint _1479;
                        uint _1481;
                        uint _1483;
                        uint _1485;
                        uint _1489;
                        uint _1493;
                        uint _1495;
                        uint _1497;
                        uint _1499;
                        uint _1501;
                        uint _1503;
                        uint _1505;
                        uint _1507;
                        uint _1509;
                        uint _1511;
                        uint _1513;
                        uint _1515;
                        uint _1517;
                        uint _1519;
                        uint _1521;
                        uint _4298;
                        uint _1441;
                        uint _1443;
                        uint _1451;
                        uint _1455;
                        uint _1461;
                        uint _1463;
                        uint _1465;
                        uint _1467;
                        uint _1469;
                        uint _1471;
                        uint _1473;
                        uint _1475;
                        uint _1487;
                        uint _1491;
                        uint _1523;
                        uint _1525;
                        uint _1527;
                        uint _1529;
                        uint _1531;
                        uint _1533;
                        uint _1535;
                        bool _11929;
                        bool _12285;
                        uint _1436 = 0u;
                        uint _1438 = 0u;
                        uint _1440 = 0u;
                        uint _1442 = 1176256512u;
                        uint _1444 = 0u;
                        uint _1446 = 0u;
                        uint _1448 = 0u;
                        uint _1450 = 31u;
                        uint _1452 = _1433;
                        uint _1454 = 1176256512u;
                        uint _1456 = _1357;
                        uint _1458 = _1359;
                        uint _1460 = _1362;
                        uint _1462 = 0u;
                        uint _1464 = 0u;
                        uint _1466 = 0u;
                        uint _1468 = 1176256512u;
                        uint _1470 = 0u;
                        uint _1472 = 0u;
                        uint _1474 = 0u;
                        uint _1476 = 4294967295u;
                        uint _1478 = 0u;
                        uint _1480 = 0u;
                        uint _1482 = 0u;
                        uint _1484 = _1361;
                        uint _1486 = 1176256512u;
                        uint _1488 = _573;
                        uint _1490 = 0u;
                        uint _1492 = _592;
                        uint _1494 = _602;
                        uint _1496 = _1416;
                        uint _1498 = 0u;
                        uint _1500 = _1377;
                        uint _1502 = 0u;
                        uint _1504 = _1416;
                        uint _1506 = 0u;
                        uint _1508 = 0u;
                        uint _1510 = 0u;
                        uint _1512 = 0u;
                        uint _1514 = 0u;
                        uint _1516 = 4294967295u;
                        uint _1518 = 4294967295u;
                        uint _1520 = 4294967295u;
                        uint _1522 = 0u;
                        uint _1524 = 0u;
                        uint _1526 = 0u;
                        uint _1528 = 0u;
                        uint _1530 = 0u;
                        uint _1532 = 0u;
                        uint _1534 = 0u;
                        bool _1536;
                        // site 1: the walk of console E 0x868 (head 0x860, back edge 0x12ec only) to X 0x12f0, as a host ray query of
                        // structure view 0 (t248). Every value the code after X reads of the walk is given below; the walk's own
                        // registers keep their values at E (the code after X does not read them).
                        _1479 = _1478;
                        _1481 = _1480;
                        _1483 = _1482;
                        _1485 = _1484;
                        _1489 = _1488;
                        _1493 = _1492;
                        _1495 = _1494;
                        _1497 = _1496;
                        _1501 = _1500;
                        _1503 = _1502;
                        _1505 = _1504;
                        _1507 = _1506;
                        _1509 = _1508;
                        _1511 = _1510;
                        _1513 = _1512;
                        _1515 = _1514;
                        _1517 = _1516;
                        _1519 = _1518;
                        _1521 = _1520;
                        _1523 = _1522;
                        _1525 = _1524;
                        _1527 = _1526;
                        _4298 = 0u;
                        _1443 = _1442; _1451 = _1450; _1455 = _1454; _1469 = _1468; _1471 = _1470; _1487 = _1486; _1491 = _1490;
                        _1461 = _1460; _1463 = _1462; _1465 = _1464; _1467 = _1466; _1473 = _1472; _1475 = _1474;
                        _1499 = 0u;
                        uint rq1_contribution = 0u;
                        uint rq1_geometry = 0u;
                        uint rq1_instance_index = 0u;
                        uint rq1_primitive = 0u;
                        {
                            float3 rq_origin = float3(asfloat(_1456), asfloat(_1458), asfloat(_1484));
                            float3 rq_direction = float3(asfloat(_1488), asfloat(_1492), asfloat(_1494));
                            float rq_tmax = asfloat(_1460);
                            if ((0.0f <= rq_tmax) && !any(isnan(rq_origin)) && !any(isnan(rq_direction)))
                            {
                                RayDesc rq_ray = { rq_origin, 0.0f, rq_direction, rq_tmax };
                                RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_CULL_BACK_FACING_TRIANGLES | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> rq1;
                                rq1.TraceRayInline(scene0, force_opaque(RAY_FLAG_CULL_BACK_FACING_TRIANGLES), 218u, rq_ray);
                                rq1.Proceed();
                                if (rq1.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
                                {
                                    _1467 = 1u;
                                    _1475 = 1u;
                                    _1461 = asuint(rq1.CommittedRayT());
                                    _1463 = rq1.CommittedTriangleFrontFace() ? 254u : 255u;
                                    _1465 = asuint(rq1.CommittedTriangleBarycentrics().x);
                                    _1473 = asuint(rq1.CommittedTriangleBarycentrics().y);
                                    rq1_contribution = rq1.CommittedInstanceContributionToHitGroupIndex();
                                    rq1_geometry = rq1.CommittedGeometryIndex();
                                    rq1_instance_index = rq1.CommittedInstanceIndex();
                                    rq1_primitive = rq1.CommittedPrimitiveIndex();
                                }
                            }
                        }
                        _12285 = false;
                        _11929 = true;
                        uint _12073;
                        uint _12077;
                        uint _12081;
                        uint _12085;
                        uint _12089;
                        uint _12093;
                        uint _12097;
                        uint _12101;
                        uint _12105;
                        uint _12109;
                        uint _12113;
                        uint _12117;
                        uint _12121;
                        uint _12125;
                        uint _12129;
                        uint _12133;
                        uint _12137;
                        uint _12141;
                        uint _12145;
                        uint _12149;
                        uint _12153;
                        uint _12157;
                        uint _12161;
                        uint _12165;
                        uint _12169;
                        uint _12173;
                        uint _12177;
                        uint _12181;
                        uint _12185;
                        uint _12189;
                        uint _12193;
                        uint _12197;
                        uint _12201;
                        uint _12205;
                        uint _12209;
                        uint _12213;
                        uint _12217;
                        uint _12221;
                        uint _12225;
                        uint _12229;
                        uint _12233;
                        uint _12237;
                        uint _12241;
                        uint _12245;
                        uint _12249;
                        uint _12253;
                        uint _12257;
                        bool _12301;
                        if (_11929)
                        {
                            float _4302 = asfloat(_1461);
                            uint _4305 = (asfloat(_1443) <= _4302) ? _1451 : 31u;
                            uint _4310 = uint(asfloat(_1455) <= _4302);
                            uint _4313 = (asfloat(_1487) < _4302) ? _1491 : 0u;
                            bool _4314 = 0u != _1467;
                            bool _4316 = 4294967295u == _1499;
                            bool _4317 = 0u != (_4314 ? ((4u > (4u & _1467)) ? 1u : 2u) : 0u);
                            uint _12072;
                            uint _12076;
                            uint _12080;
                            uint _12084;
                            uint _12088;
                            uint _12092;
                            uint _12096;
                            uint _12100;
                            uint _12104;
                            uint _12108;
                            uint _12112;
                            uint _12116;
                            uint _12120;
                            uint _12124;
                            uint _12128;
                            uint _12132;
                            uint _12136;
                            uint _12140;
                            uint _12144;
                            uint _12148;
                            uint _12152;
                            uint _12156;
                            uint _12160;
                            uint _12164;
                            uint _12168;
                            uint _12172;
                            uint _12176;
                            uint _12180;
                            uint _12184;
                            uint _12188;
                            uint _12192;
                            uint _12196;
                            uint _12200;
                            uint _12204;
                            uint _12208;
                            uint _12212;
                            uint _12216;
                            uint _12220;
                            uint _12224;
                            uint _12228;
                            uint _12232;
                            uint _12236;
                            uint _12240;
                            uint _12244;
                            uint _12248;
                            uint _12252;
                            uint _12256;
                            if (_4316 ? false : (!_4317))
                            {
                                _12072 = _4313;
                                _12076 = _4305;
                                _12080 = 4294967295u;
                                _12084 = 4294967295u;
                                _12088 = 0u;
                                _12092 = 0u;
                                _12096 = 4294967295u;
                                _12100 = 3212836864u;
                                _12104 = 0u;
                                _12108 = 0u;
                                _12112 = 0u;
                                _12116 = _4310;
                                _12120 = _1461;
                                _12124 = _1463;
                                _12128 = _1465;
                                _12132 = _1467;
                                _12136 = _1469;
                                _12140 = _1471;
                                _12144 = _1473;
                                _12148 = _1475;
                                _12152 = 4294967295u;
                                _12156 = _1479;
                                _12160 = _1481;
                                _12164 = _1483;
                                _12168 = _1485;
                                _12172 = _1487;
                                _12176 = _1489;
                                _12180 = _1491;
                                _12184 = _1493;
                                _12188 = _1495;
                                _12192 = _1497;
                                _12196 = _1499;
                                _12200 = _1501;
                                _12204 = _4298;
                                _12208 = _1503;
                                _12212 = _1505;
                                _12216 = _1507;
                                _12220 = _1509;
                                _12224 = _1511;
                                _12228 = _1513;
                                _12232 = _1515;
                                _12236 = _1517;
                                _12240 = _1519;
                                _12244 = _1521;
                                _12248 = _1523;
                                _12252 = _1525;
                                _12256 = _1527;
                            }
                            else
                            {
                                uint64_t _4322 = uint64_t(_1475 >> 3u) << 6ull;
                                uint _4323 = uint(_4322);
                                uint _4325 = uint(_4322 >> 32ull);
                                uint _4326 = _4323 + _1364;
                                bool _4327 = _4326 < _4323;
                                uint _4330 = _1366 + _4325;
                                uint _4332 = _4330 + uint(_4316 ? _4327 : (_4317 && _4327));
                                bool _4333 = 0u != _1475;
                                uint _4334 = 52u | _4326;
                                uint _4337 = (_4332 & 255u) << 16u;
                                uint _4369 = (rq1_contribution);
                                bool _4373 = _4314 && _4333;
                                bool _4375 = _4316 ? _4373 : (_4317 && _4373);
                                uint _4376 = 60u | _4326;
                                uint _4377 = _4375 ? _4376 : 0u;
                                uint _4379 = _1467 >> 3u;
                                uint _4417 = (0u);
                                uint64_t _4425 = (uint64_t(_4375 ? _4379 : 4294967295u) | (uint64_t(_4375 ? 0u : _4334) << 32ull)) << 6ull;
                                uint _4429 = _4375 ? uint(_4425) : 4294967295u;
                                uint _4430 = _4375 ? uint(_4425 >> 32ull) : _4334;
                                uint64_t _4432 = uint64_t(_4375 ? asuint(asfloat(_4417)) : 0u) << 8ull;
                                uint _4436 = _4375 ? uint(_4432) : 0u;
                                uint _4438 = _4436 + _4429;
                                bool _4442 = _4314 && (_4333 && (_4438 < _4436));
                                uint _4450 = _4375 ? (48u | (_4375 ? _4438 : 0u)) : 0u;
                                uint _4486 = (rq1_geometry << 8u);
                                uint _4491 = _4375 ? ((_4375 ? asuint(asfloat(_4486)) : 0u) >> 8u) : 0u;
                                uint _4495 = (_4316 ? _4316 : (_4317 && _4316)) ? 1023u : 0u;
                                bool _4496 = !_4316;
                                bool _4498 = _4314 && (_4333 && _4496);
                                bool _4500 = _4316 ? _4498 : (_4317 && _4498);
                                uint _4501 = _4500 ? _4376 : _4495;
                                uint64_t _4549 = (uint64_t(_4500 ? _4379 : _4429) | (uint64_t(_4500 ? 0u : _4430) << 32ull)) << 6ull;
                                uint64_t _4559 = (uint64_t(_4500 ? asuint(asfloat((0u))) : _4495) | (uint64_t(_4500 ? 0u : _4491) << 32ull)) << 8ull;
                                uint _4563 = _4500 ? uint(_4559) : _4495;
                                uint _4565 = _4563 + (_4500 ? uint(_4549) : 0u);
                                bool _4570 = _4314 && (_4333 && (_4316 ? false : (_4565 < _4563)));
                                uint _4578 = _4500 ? (48u | (_4500 ? _4565 : _4495)) : _4495;
                                uint _4614 = (rq1_geometry << 8u);
                                uint _4620 = 7u & _1467;
                                uint _4621 = _1364 | 112u;
                                bool _4623 = _4316 ? _4496 : (_4317 && _4496);
                                uint _4624 = _4621 + _4323;
                                uint _4626 = _4623 ? _4624 : 4294967295u;
                                uint _4632 = _4623 ? (_4330 + uint(_4316 ? false : (_4317 && (_4316 ? false : (_4624 < _4621))))) : 0u;
                                uint _4668 = (rq1_instance_index);
                                uint _4674 = _4500 ? _4376 : 3212836864u;
                                uint64_t _4723 = (uint64_t(_4500 ? _4379 : 4294967295u) | (uint64_t(_4500 ? 0u : 3212836864u) << 32ull)) << 6ull;
                                bool _4731 = _4314 && (_4333 && (_4316 ? false : (2u > _4620)));
                                uint _4735 = _4500 ? ((_4316 ? _4731 : (_4317 && _4731)) ? (_4500 ? ((_4620 << 2u) + 52u) : _4332) : 52u) : _4332;
                                uint _4736 = _4735 + (_4500 ? uint(_4723) : 4294967295u);
                                uint _4738 = _4500 ? _4736 : 4294967295u;
                                bool _4741 = _4314 && (_4333 && (_4316 ? false : (_4736 < _4735)));
                                uint _4746 = _4500 ? ((_4500 ? uint(_4723 >> 32ull) : 3212836864u) + uint(_4316 ? _4741 : (_4317 && _4741))) : 3212836864u;
                                uint64_t _4751 = (uint64_t(_4500 ? asuint(asfloat((0u))) : _4632) | (uint64_t(_4500 ? 0u : _4326) << 32ull)) << 8ull;
                                uint _4757 = _4738 + (_4500 ? uint(_4751) : _4632);
                                uint _4759 = _4500 ? _4757 : _4632;
                                bool _4762 = _4314 && (_4333 && (_4316 ? false : (_4757 < _4738)));
                                float _4810 = 9.9999997473787516355514526367188e-05f + _4302;
                                _12072 = _4313;
                                _12076 = _4305;
                                _12080 = _4500 ? ((_4500 ? asuint(asfloat(_4614)) : _4495) >> 8u) : _4495;
                                _12084 = _4623 ? (65535u & (_4623 ? asuint(asfloat(_4668)) : 4294967295u)) : 4294967295u;
                                _12088 = _4623 ? ((_4316 ? false : (_4317 && (_4316 ? false : (asfloat(_1469) <= _4302)))) ? _1471 : 0u) : _4759;
                                _12092 = _1473;
                                _12096 = _4500 ? asuint(asfloat((rq1_primitive))) : 4294967295u;
                                _12100 = _4623 ? asuint(_4810) : _4746;
                                _12104 = _1465;
                                _12108 = _4623 ? uint(_4316 ? false : (_4317 && (_4316 ? false : (254u == _1463)))) : 0u;
                                _12112 = 1u;
                                _12116 = _4310;
                                _12120 = _1461;
                                _12124 = _1463;
                                _12128 = _1465;
                                _12132 = _1467;
                                _12136 = _1469;
                                _12140 = _1471;
                                _12144 = _1473;
                                _12148 = _1475;
                                _12152 = _4491 + (16777215u & asuint(asfloat(_4369)));
                                _12156 = _4323;
                                _12160 = _4325;
                                _12164 = _1483;
                                _12168 = _1485;
                                _12172 = _1487;
                                _12176 = _1489;
                                _12180 = _1491;
                                _12184 = _1493;
                                _12188 = _1495;
                                _12192 = _1497;
                                _12196 = _1499;
                                _12200 = _1501;
                                _12204 = _4298;
                                _12208 = _1503;
                                _12212 = _1505;
                                _12216 = _1507;
                                _12220 = _1509;
                                _12224 = _1511;
                                _12228 = _1513;
                                _12232 = _1515;
                                _12236 = _1517;
                                _12240 = _1519;
                                _12244 = _1521;
                                _12248 = _1523;
                                _12252 = _1525;
                                _12256 = _1527;
                            }
                            _12073 = _12072;
                            _12077 = _12076;
                            _12081 = _12080;
                            _12085 = _12084;
                            _12089 = _12088;
                            _12093 = _12092;
                            _12097 = _12096;
                            _12101 = _12100;
                            _12105 = _12104;
                            _12109 = _12108;
                            _12113 = _12112;
                            _12117 = _12116;
                            _12121 = _12120;
                            _12125 = _12124;
                            _12129 = _12128;
                            _12133 = _12132;
                            _12137 = _12136;
                            _12141 = _12140;
                            _12145 = _12144;
                            _12149 = _12148;
                            _12153 = _12152;
                            _12157 = _12156;
                            _12161 = _12160;
                            _12165 = _12164;
                            _12169 = _12168;
                            _12173 = _12172;
                            _12177 = _12176;
                            _12181 = _12180;
                            _12185 = _12184;
                            _12189 = _12188;
                            _12193 = _12192;
                            _12197 = _12196;
                            _12201 = _12200;
                            _12205 = _12204;
                            _12209 = _12208;
                            _12213 = _12212;
                            _12217 = _12216;
                            _12221 = _12220;
                            _12225 = _12224;
                            _12229 = _12228;
                            _12233 = _12232;
                            _12237 = _12236;
                            _12241 = _12240;
                            _12245 = _12244;
                            _12249 = _12248;
                            _12253 = _12252;
                            _12257 = _12256;
                            _12301 = true;
                        }
                        else
                        {
                            _12073 = _737;
                            _12077 = _737;
                            _12081 = _737;
                            _12085 = _737;
                            _12089 = _737;
                            _12093 = _737;
                            _12097 = _737;
                            _12101 = _737;
                            _12105 = _737;
                            _12109 = _737;
                            _12113 = _737;
                            _12117 = _737;
                            _12121 = _737;
                            _12125 = _737;
                            _12129 = _737;
                            _12133 = _737;
                            _12137 = _737;
                            _12141 = _737;
                            _12145 = _737;
                            _12149 = _737;
                            _12153 = _737;
                            _12157 = _737;
                            _12161 = _737;
                            _12165 = _737;
                            _12169 = _737;
                            _12173 = _737;
                            _12177 = _737;
                            _12181 = _737;
                            _12185 = _737;
                            _12189 = _737;
                            _12193 = _737;
                            _12197 = _737;
                            _12201 = _737;
                            _12205 = _737;
                            _12209 = _737;
                            _12213 = _737;
                            _12217 = _737;
                            _12221 = _737;
                            _12225 = _737;
                            _12229 = _737;
                            _12233 = _737;
                            _12237 = _737;
                            _12241 = _737;
                            _12245 = _737;
                            _12249 = _737;
                            _12253 = _737;
                            _12257 = _737;
                            _12301 = false;
                        }
                        _12074 = _12073;
                        _12078 = _12077;
                        _12082 = _12081;
                        _12086 = _12085;
                        _12090 = _12089;
                        _12094 = _12093;
                        _12098 = _12097;
                        _12102 = _12101;
                        _12106 = _12105;
                        _12110 = _12109;
                        _12114 = _12113;
                        _12118 = _12117;
                        _12122 = _12121;
                        _12126 = _12125;
                        _12130 = _12129;
                        _12134 = _12133;
                        _12138 = _12137;
                        _12142 = _12141;
                        _12146 = _12145;
                        _12150 = _12149;
                        _12154 = _12153;
                        _12158 = _12157;
                        _12162 = _12161;
                        _12166 = _12165;
                        _12170 = _12169;
                        _12174 = _12173;
                        _12178 = _12177;
                        _12182 = _12181;
                        _12186 = _12185;
                        _12190 = _12189;
                        _12194 = _12193;
                        _12198 = _12197;
                        _12202 = _12201;
                        _12206 = _12205;
                        _12210 = _12209;
                        _12214 = _12213;
                        _12218 = _12217;
                        _12222 = _12221;
                        _12226 = _12225;
                        _12230 = _12229;
                        _12234 = _12233;
                        _12238 = _12237;
                        _12242 = _12241;
                        _12246 = _12245;
                        _12250 = _12249;
                        _12254 = _12253;
                        _12258 = _12257;
                        _12286 = _12285;
                        _12302 = _12301;
                    }
                    _12075 = _12074;
                    _12079 = _12078;
                    _12083 = _12082;
                    _12087 = _12086;
                    _12091 = _12090;
                    _12095 = _12094;
                    _12099 = _12098;
                    _12103 = _12102;
                    _12107 = _12106;
                    _12111 = _12110;
                    _12115 = _12114;
                    _12119 = _12118;
                    _12123 = _12122;
                    _12127 = _12126;
                    _12131 = _12130;
                    _12135 = _12134;
                    _12139 = _12138;
                    _12143 = _12142;
                    _12147 = _12146;
                    _12151 = _12150;
                    _12155 = _12154;
                    _12159 = _12158;
                    _12163 = _12162;
                    _12167 = _12166;
                    _12171 = _12170;
                    _12175 = _12174;
                    _12179 = _12178;
                    _12183 = _12182;
                    _12187 = _12186;
                    _12191 = _12190;
                    _12195 = _12194;
                    _12199 = _12198;
                    _12203 = _12202;
                    _12207 = _12206;
                    _12211 = _12210;
                    _12215 = _12214;
                    _12219 = _12218;
                    _12223 = _12222;
                    _12227 = _12226;
                    _12231 = _12230;
                    _12235 = _12234;
                    _12239 = _12238;
                    _12243 = _12242;
                    _12247 = _12246;
                    _12251 = _12250;
                    _12255 = _12254;
                    _12259 = _12258;
                    _12287 = _12286;
                    _12303 = _12302;
                }
                _4824 = _12075;
                _4825 = _12079;
                _4826 = _12083;
                _4827 = _12087;
                _4828 = _12091;
                _4829 = _12095;
                _4830 = _12099;
                _4831 = _12103;
                _4832 = _12107;
                _4833 = _12111;
                _4834 = _12115;
                _4835 = _12119;
                _4836 = _12123;
                _4837 = _12127;
                _4838 = _12131;
                _4839 = _12135;
                _4840 = _12139;
                _4841 = _12143;
                _4842 = _12147;
                _4843 = _12151;
                _4844 = _12155;
                _4845 = _12159;
                _4846 = _12163;
                _4847 = _12167;
                _4848 = _12171;
                _4849 = _12175;
                _4850 = _12179;
                _4851 = _12183;
                _4852 = _12187;
                _4853 = _12191;
                _4854 = _12195;
                _4855 = _12199;
                _4856 = _12203;
                _4857 = _12207;
                _4858 = _12211;
                _4859 = _12215;
                _4860 = _12219;
                _4861 = _12223;
                _4862 = _12227;
                _4863 = _12231;
                _4864 = _12235;
                _4865 = _12239;
                _4866 = _12243;
                _4867 = _12247;
                _4868 = _12251;
                _4869 = _12255;
                _4870 = _12259;
                _12288 = _12287;
                _11927 = _12303;
            }
            uint _11947;
            uint _11952;
            uint _11957;
            uint _11962;
            bool _12299;
            if (_11927)
            {
                bool _4871 = 0u == _4834;
                bool _4872 = 1023u == _4826;
                bool _4873 = 0u != _4834;
                uint _4878 = asuint(asfloat(table_lists.Load<uint>((_721 >> 2u) * 4 + 0)));
                bool _4880 = (_4878 >> 31u) != 0u;
                uint _4884 = min((_4880 ? 606783u : _4878), 999999u);
                bool _4896 = _4871 || _4872;
                bool _4898 = _198 ? false : (_200 ? false : _4896);
                uint _4899 = _4898 ? 0u : _4837;
                uint _7312;
                uint _7313;
                uint _7314;
                uint _7315;
                uint _7316;
                uint _7317;
                uint _7318;
                uint _7319;
                uint _7320;
                uint _7321;
                uint _7322;
                uint _7323;
                uint _7324;
                uint _7325;
                uint _7326;
                uint _7327;
                uint _7328;
                uint _7329;
                uint _7330;
                uint _7331;
                uint _7332;
                uint _7333;
                uint _7334;
                uint _7335;
                uint _7336;
                uint _7337;
                uint _7338;
                uint _7339;
                uint _7340;
                uint _7341;
                uint _7342;
                uint _7343;
                uint _7344;
                uint _7345;
                bool _11931;
                bool _12290;
                if (_198 ? false : (_200 ? false : (_520 ? false : _4896)))
                {
                    _7312 = _4835;
                    _7313 = _4836;
                    _7314 = _4899;
                    _7315 = _4838;
                    _7316 = _4839;
                    _7317 = _4840;
                    _7318 = _4841;
                    _7319 = _4842;
                    _7320 = _4843;
                    _7321 = _4844;
                    _7322 = _4845;
                    _7323 = _4846;
                    _7324 = _4847;
                    _7325 = _4848;
                    _7326 = _4849;
                    _7327 = _4850;
                    _7328 = _4851;
                    _7329 = _4852;
                    _7330 = _4853;
                    _7331 = _4854;
                    _7332 = _4855;
                    _7333 = _4856;
                    _7334 = _4857;
                    _7335 = _4858;
                    _7336 = _4859;
                    _7337 = _4860;
                    _7338 = _4861;
                    _7339 = _4862;
                    _7340 = _4863;
                    _7341 = _4864;
                    _7342 = _4865;
                    _7343 = _4866;
                    _7344 = _4867;
                    _7345 = _4868;
                    _12290 = _12288;
                    _11931 = true;
                }
                else
                {
                    uint _4903 = _91 & 4294967040u;
                    uint _4904 = _92 & 255u;
                    uint _4907 = _4898 ? (_4903 | 48u) : _4835;
                    uint _4908 = _4898 ? 4294967295u : _4858;
                    uint _4947 = asuint(asfloat((1u)));
                    uint _4948 = _4898 ? _4947 : _4852;
                    uint _4961 = uint((uint64_t(_91) | (uint64_t(_92 & 65535u) << 32ull)) >> 8ull);
                    uint _4962 = _4898 ? 0u : _4855;
                    uint _4963 = _4898 ? _4961 : _4853;
                    uint _4964 = _4898 ? 4294967295u : _4860;
                    uint _4967 = (_101 < 32u) ? 0u : (_101 - 32u);
                    uint _4976 = _4898 ? 1176256512u : _4835;
                    uint _4977 = _4898 ? 4294967295u : _4859;
                    uint _4978 = _4898 ? 0u : _4839;
                    uint _4979 = _4898 ? 0u : _4838;
                    uint _4981 = _4898 ? ((_4898 ? (countbits((_4967 >= 32u) ? 4294967295u : ((1u << (_4967 & 31u)) - 1u)) + (_4898 ? countbits((_101 >= 32u) ? 4294967295u : ((1u << (_101 & 31u)) - 1u)) : _4835)) : _4836) << 2u) : _4840;
                    uint _4982 = _4898 ? 1176256512u : _4836;
                    uint _4983 = _4898 ? _573 : _4841;
                    uint _4984 = _4898 ? _592 : _4843;
                    uint _4985 = _4898 ? _602 : _4846;
                    uint _4986 = _4898 ? _881 : _4842;
                    uint _4987 = _4898 ? _886 : _4844;
                    uint _4988 = _4898 ? _891 : _4851;
                    uint _4989 = _4898 ? 0u : _4845;
                    uint _4992 = _4898 ? _4947 : _4856;
                    uint _4996;
                    uint _5002;
                    uint _5004;
                    uint _5008;
                    uint _5010;
                    uint _5012;
                    uint _5014;
                    uint _5016;
                    uint _5018;
                    uint _5020;
                    uint _5022;
                    uint _5024;
                    uint _5026;
                    uint _5028;
                    uint _5030;
                    uint _5032;
                    uint _5034;
                    uint _5036;
                    uint _5038;
                    uint _5040;
                    uint _5042;
                    uint _5044;
                    uint _5046;
                    uint _5048;
                    uint _5050;
                    uint _5052;
                    uint _5054;
                    uint _5056;
                    uint _5058;
                    uint _5060;
                    uint _5062;
                    uint _5064;
                    bool _7212;
                    uint _4998;
                    uint _5000;
                    uint _5006;
                    bool _11933;
                    bool _12289;
                    uint _4993 = 0u;
                    uint _4995 = 0u;
                    uint _4997 = _4976;
                    uint _4999 = _4982;
                    uint _5001 = _4899;
                    uint _5003 = _4979;
                    uint _5005 = _4978;
                    uint _5007 = _4981;
                    uint _5009 = _4983;
                    uint _5011 = _4986;
                    uint _5013 = _4984;
                    uint _5015 = _4987;
                    uint _5017 = _4989;
                    uint _5019 = _4985;
                    uint _5021 = _4847;
                    uint _5023 = _4848;
                    uint _5025 = _4849;
                    uint _5027 = _4850;
                    uint _5029 = _4988;
                    uint _5031 = _4948;
                    uint _5033 = _4963;
                    uint _5035 = _4854;
                    uint _5037 = _4962;
                    uint _5039 = _4992;
                    uint _5041 = _4857;
                    uint _5043 = _4908;
                    uint _5045 = _4977;
                    uint _5047 = _4964;
                    uint _5049 = _4861;
                    uint _5051 = _4862;
                    uint _5053 = _4863;
                    uint _5055 = _4864;
                    uint _5057 = _4865;
                    uint _5059 = _4866;
                    uint _5061 = _4867;
                    uint _5063 = _4868;
                    bool _5065 = _4898;
                    bool _5067 = _4898;
                    uint _5069;
                    bool _5070;
                    // site 2: the walk of console E 0x1678 (head 0x1670, back edge 0x1dfc only) to X 0x1e00, as a host ray
                    // query of structure view 1 (t249), for the lanes that enter it (_4898). The lanes that do not keep every
                    // register as it was; the others the outputs below, and the walk's own registers their values at E.
                    _5002 = _5001;
                    _5004 = _5003;
                    _5008 = _5007;
                    _5010 = _5009;
                    _5012 = _5011;
                    _5014 = _5013;
                    _5016 = _5015;
                    _5018 = _5017;
                    _5020 = _5019;
                    _5022 = _5021;
                    _5024 = _5023;
                    _5026 = _5025;
                    _5028 = _5027;
                    _5030 = _5029;
                    _5032 = _5031;
                    _5034 = _5033;
                    _5036 = _5035;
                    _5038 = _5037;
                    _5040 = _5039;
                    _5044 = _5043;
                    _5046 = _5045;
                    _5048 = _5047;
                    _5050 = _5049;
                    _5052 = _5051;
                    _5054 = _5053;
                    _5056 = _5055;
                    _5058 = _5057;
                    _5060 = _5059;
                    _5062 = _5061;
                    _5064 = _5063;
                    _4998 = _4997;
                    _5006 = _5005;
                    _5000 = _4999;
                    _5042 = _5041;
                    if (_4898)
                    {
                        _5042 = 0u;
                        float3 rq_origin = float3(asfloat(_5011), asfloat(_5015), asfloat(_5029));
                        float3 rq_direction = float3(asfloat(_5009), asfloat(_5013), asfloat(_5019));
                        float rq_tmax = asfloat(_4997);
                        if ((0.0f <= rq_tmax) && !any(isnan(rq_origin)) && !any(isnan(rq_direction)))
                        {
                            RayDesc rq_ray = { rq_origin, 0.0f, rq_direction, rq_tmax };
                            RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> rq2;
                            rq2.TraceRayInline(scene1, force_opaque(RAY_FLAG_FORCE_NON_OPAQUE), 255u, rq_ray);
                            rq2.Proceed();
                            if (rq2.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
                            {
                                _5006 = 1u;
                                _4998 = asuint(rq2.CommittedRayT());
                            }
                        }
                    }
                    _12289 = false;
                    _11933 = true;
                    uint _12014;
                    uint _12015;
                    uint _12016;
                    uint _12017;
                    uint _12018;
                    uint _12019;
                    uint _12020;
                    uint _12021;
                    uint _12022;
                    uint _12023;
                    uint _12024;
                    uint _12025;
                    uint _12026;
                    uint _12027;
                    uint _12028;
                    uint _12029;
                    uint _12030;
                    uint _12031;
                    uint _12032;
                    uint _12033;
                    uint _12034;
                    uint _12035;
                    uint _12036;
                    uint _12037;
                    uint _12038;
                    uint _12039;
                    uint _12040;
                    uint _12041;
                    uint _12042;
                    uint _12043;
                    uint _12044;
                    uint _12045;
                    uint _12046;
                    uint _12047;
                    bool _12304;
                    if (_11933)
                    {
                        bool _7215 = 0u != _5006;
                        bool _7216 = 4294967295u == _5042;
                        uint _7217 = _4898 ? 0u : _5004;
                        uint _7218 = _4898 ? 0u : _5002;
                        uint _7223 = asuint(asfloat(table_lists.Load<uint>((_721 >> 2u) * 4 + 0)));
                        bool _7225 = (_7223 >> 31u) != 0u;
                        uint _7228 = _7225 ? (_7223 << 4u) : 0u;
                        uint _7229 = min((_7225 ? 606783u : _7223), 999999u);
                        float4 _7239 = asfloat(uint4(_737, _737, _737, heap_ByteAddressBuffer(_7229).Load<uint>(((min((_7228 + 448u), 2147483584u) >> 2u) + 3u) * 4 + 0)));
                        float _7240 = _7239.w;
                        float _7251 = asfloat(_4998);
                        float _7252 = asfloat(_5000);
                        bool _7254 = _7215 || _7216;
                        bool _7258 = _198 ? false : (_200 ? false : (_4871 ? _7254 : (_4872 && _7254)));
                        float _7259 = 0.001000000047497451305389404296875f + _7240;
                        float _7263 = 0.001000000047497451305389404296875f - _7240;
                        uint _7265 = _7258 ? asuint(_7263) : _5006;
                        float _7266 = 0.001000000047497451305389404296875f - asfloat(uint4(_737, _737, _737, heap_ByteAddressBuffer(_7229).Load<uint>(((min((_7228 + 480u), 2147483584u) >> 2u) + 3u) * 4 + 0))).w;
                        bool _7270 = asfloat(_7258 ? asuint(_7259) : _7218) > _7252;
                        bool _7272 = asfloat(_7265) < _7251;
                        bool _7274 = _7251 >= asfloat(_7258 ? asuint(_7266) : _7217);
                        bool _7276 = _7215 ? _7274 : (_7216 && _7274);
                        uint _7282 = _7258 ? uint(_198 ? false : (_200 ? false : (_4871 ? _7276 : (_4872 && _7276)))) : _7218;
                        bool _7286 = (_7251 < _7252) ? (_7270 ? (_7272 || _7274) : _7274) : (_7270 && _7272);
                        bool _7288 = _7215 ? _7286 : (_7216 && _7286);
                        uint _7294 = _7258 ? ((_198 ? false : (_200 ? false : (_4871 ? _7288 : (_4872 && _7288)))) ? 4294967295u : 0u) : _7217;
                        bool _7295 = 4294967295u == _7294;
                        bool _7303 = _7295 && (0u != _7282);
                        _12014 = _4898 ? uint(_198 ? false : (_200 ? false : (_4871 ? _7303 : (_4872 && _7303)))) : _4998;
                        _12015 = _5000;
                        _12016 = _4898 ? uint(_198 ? false : (_200 ? false : (_4871 ? _7295 : (_4872 && _7295)))) : _7282;
                        _12017 = _7294;
                        _12018 = _7265;
                        _12019 = _5008;
                        _12020 = _5010;
                        _12021 = _5012;
                        _12022 = _5014;
                        _12023 = _5016;
                        _12024 = _5018;
                        _12025 = _5020;
                        _12026 = _5022;
                        _12027 = _5024;
                        _12028 = _5026;
                        _12029 = _5028;
                        _12030 = _5030;
                        _12031 = _5032;
                        _12032 = _5034;
                        _12033 = _5036;
                        _12034 = _5038;
                        _12035 = _5040;
                        _12036 = _5042;
                        _12037 = _5044;
                        _12038 = _5046;
                        _12039 = _5048;
                        _12040 = _5050;
                        _12041 = _5052;
                        _12042 = _5054;
                        _12043 = _5056;
                        _12044 = _5058;
                        _12045 = _5060;
                        _12046 = _5062;
                        _12047 = _5064;
                        _12304 = true;
                    }
                    else
                    {
                        _12014 = _737;
                        _12015 = _737;
                        _12016 = _737;
                        _12017 = _737;
                        _12018 = _737;
                        _12019 = _737;
                        _12020 = _737;
                        _12021 = _737;
                        _12022 = _737;
                        _12023 = _737;
                        _12024 = _737;
                        _12025 = _737;
                        _12026 = _737;
                        _12027 = _737;
                        _12028 = _737;
                        _12029 = _737;
                        _12030 = _737;
                        _12031 = _737;
                        _12032 = _737;
                        _12033 = _737;
                        _12034 = _737;
                        _12035 = _737;
                        _12036 = _737;
                        _12037 = _737;
                        _12038 = _737;
                        _12039 = _737;
                        _12040 = _737;
                        _12041 = _737;
                        _12042 = _737;
                        _12043 = _737;
                        _12044 = _737;
                        _12045 = _737;
                        _12046 = _737;
                        _12047 = _737;
                        _12304 = false;
                    }
                    _7312 = _12014;
                    _7313 = _12015;
                    _7314 = _12016;
                    _7315 = _12017;
                    _7316 = _12018;
                    _7317 = _12019;
                    _7318 = _12020;
                    _7319 = _12021;
                    _7320 = _12022;
                    _7321 = _12023;
                    _7322 = _12024;
                    _7323 = _12025;
                    _7324 = _12026;
                    _7325 = _12027;
                    _7326 = _12028;
                    _7327 = _12029;
                    _7328 = _12030;
                    _7329 = _12031;
                    _7330 = _12032;
                    _7331 = _12033;
                    _7332 = _12034;
                    _7333 = _12035;
                    _7334 = _12036;
                    _7335 = _12037;
                    _7336 = _12038;
                    _7337 = _12039;
                    _7338 = _12040;
                    _7339 = _12041;
                    _7340 = _12042;
                    _7341 = _12043;
                    _7342 = _12044;
                    _7343 = _12045;
                    _7344 = _12046;
                    _7345 = _12047;
                    _12290 = _12289;
                    _11931 = _12304;
                }
                uint _11946;
                uint _11951;
                uint _11956;
                uint _11961;
                bool _12298;
                if (_11931)
                {
                    uint _7346 = _4898 ? asuint(asfloat(uint4(_737, _737, _737, heap_ByteAddressBuffer(_4884).Load<uint>(((min(((_4880 ? (_4878 << 4u) : 0u) + 64u), 2147483584u) >> 2u) + 3u) * 4 + 0))).w) : _7313;
                    bool _7348 = _4871 ? false : (!_4872);
                    bool _7350 = _198 ? false : (_200 ? false : _7348);
                    uint _7351 = 16383u & _7321;
                    uint _7353 = _7350 ? _7351 : _7346;
                    uint _7354 = _7353 * 116u;
                    uint _7359 = asuint(asfloat(table_lists.Load<uint>((_206 >> 2u) * 4 + 0)));
                    uint _7367 = asuint(asfloat(view_shifts.Load<uint>((min((min(_7359, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                    uint _7368 = _7354 + _7367;
                    uint _7371 = min(_7359, 999999u);
                    uint _7379 = _7350 ? asuint(asfloat(heap_ByteAddressBuffer(_7371).Load<uint>((min(((_7368 < _7367) ? _7354 : _7368), 2147483584u) >> 2u) * 4 + 0))) : _7314;
                    uint _7382 = _7350 ? 0u : _7314;
                    uint _9795;
                    uint _9796;
                    uint _9797;
                    uint _9798;
                    uint _9799;
                    uint _9800;
                    uint _9801;
                    bool _11935;
                    bool _12292;
                    if (_198 ? false : (_200 ? false : (_520 ? false : _7348)))
                    {
                        _9795 = _7382;
                        _9796 = _7315;
                        _9797 = _7316;
                        _9798 = _7326;
                        _9799 = _7327;
                        _9800 = _7328;
                        _9801 = _7329;
                        _12292 = _12290;
                        _11935 = true;
                    }
                    else
                    {
                        uint _7392 = _91 & 4294967040u;
                        uint _7393 = _92 & 255u;
                        uint _7396 = _7350 ? (_7392 | 48u) : _7314;
                        uint _7397 = _7350 ? 0u : _7316;
                        uint _7398 = _7350 ? 4294967295u : _7337;
                        uint _7437 = asuint(asfloat((1u)));
                        uint _7438 = _7350 ? _7437 : _7331;
                        uint _7451 = uint((uint64_t(_91) | (uint64_t(_92 & 65535u) << 32ull)) >> 8ull);
                        uint _7452 = _7350 ? 0u : _7334;
                        uint _7453 = _7350 ? _7451 : _7332;
                        uint _7454 = _7350 ? 4294967295u : _7339;
                        uint _7457 = (_101 < 32u) ? 0u : (_101 - 32u);
                        uint _7466 = _7350 ? 1176256512u : _7314;
                        uint _7467 = _7350 ? 4294967295u : _7338;
                        uint _7468 = _7350 ? 0u : _7318;
                        uint _7469 = _7350 ? 0u : _7317;
                        uint _7471 = _7350 ? ((_7350 ? (countbits((_7457 >= 32u) ? 4294967295u : ((1u << (_7457 & 31u)) - 1u)) + (_7350 ? countbits((_101 >= 32u) ? 4294967295u : ((1u << (_101 & 31u)) - 1u)) : _7314)) : _7315) << 2u) : _7319;
                        uint _7472 = _7350 ? 1176256512u : _7315;
                        uint _7473 = _7350 ? _573 : _7320;
                        uint _7474 = _7350 ? _592 : _7322;
                        uint _7475 = _7350 ? _602 : _7325;
                        uint _7476 = _7350 ? _881 : _7321;
                        uint _7477 = _7350 ? _886 : _7323;
                        uint _7478 = _7350 ? _891 : _7330;
                        uint _7479 = _7350 ? 0u : _7324;
                        uint _7482 = _7350 ? _7437 : _7335;
                        uint _7486;
                        uint _7492;
                        uint _7494;
                        uint _7498;
                        uint _7500;
                        uint _7502;
                        uint _7504;
                        uint _7506;
                        uint _7508;
                        uint _7510;
                        uint _7512;
                        uint _7514;
                        uint _7516;
                        uint _7518;
                        uint _7520;
                        uint _7522;
                        uint _7524;
                        uint _7526;
                        uint _7528;
                        uint _7530;
                        uint _7532;
                        uint _7534;
                        uint _7536;
                        uint _7538;
                        uint _7540;
                        uint _7542;
                        uint _7544;
                        uint _7546;
                        uint _7548;
                        uint _7550;
                        uint _7552;
                        uint _7554;
                        bool _9702;
                        uint _7488;
                        uint _7490;
                        uint _7496;
                        bool _11937;
                        bool _12291;
                        uint _7483 = 0u;
                        uint _7485 = 0u;
                        uint _7487 = _7466;
                        uint _7489 = _7472;
                        uint _7491 = _7397;
                        uint _7493 = _7469;
                        uint _7495 = _7468;
                        uint _7497 = _7471;
                        uint _7499 = _7473;
                        uint _7501 = _7476;
                        uint _7503 = _7474;
                        uint _7505 = _7477;
                        uint _7507 = _7479;
                        uint _7509 = _7475;
                        uint _7511 = _7326;
                        uint _7513 = _7327;
                        uint _7515 = _7328;
                        uint _7517 = _7329;
                        uint _7519 = _7478;
                        uint _7521 = _7438;
                        uint _7523 = _7453;
                        uint _7525 = _7333;
                        uint _7527 = _7452;
                        uint _7529 = _7482;
                        uint _7531 = _7336;
                        uint _7533 = _7398;
                        uint _7535 = _7467;
                        uint _7537 = _7454;
                        uint _7539 = _7340;
                        uint _7541 = _7341;
                        uint _7543 = _7342;
                        uint _7545 = _7343;
                        uint _7547 = _7344;
                        uint _7549 = _7345;
                        uint _7551 = _4869;
                        uint _7553 = _4870;
                        bool _7555 = _7350;
                        bool _7557 = _7350;
                        uint _7559;
                        bool _7560;
                        // site 3: the walk of console E 0x1fc8 (head 0x1fc0, back edge 0x274c only) to X 0x2750, as a host ray
                        // query of structure view 1 (t249), for the lanes that enter it (_7350). The lanes that do not keep every
                        // register as it was; the others the outputs below, and the walk's own registers their values at E.
                        _7492 = _7491;
                        _7494 = _7493;
                        _7512 = _7511;
                        _7514 = _7513;
                        _7516 = _7515;
                        _7518 = _7517;
                        _7488 = _7487;
                        _7496 = _7495;
                        _7490 = _7489;
                        _7532 = _7531;
                        if (_7350)
                        {
                            _7532 = 0u;
                            float3 rq_origin = float3(asfloat(_7501), asfloat(_7505), asfloat(_7519));
                            float3 rq_direction = float3(asfloat(_7499), asfloat(_7503), asfloat(_7509));
                            float rq_tmax = asfloat(_7487);
                            if ((0.0f <= rq_tmax) && !any(isnan(rq_origin)) && !any(isnan(rq_direction)))
                            {
                                RayDesc rq_ray = { rq_origin, 0.0f, rq_direction, rq_tmax };
                                RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> rq3;
                                rq3.TraceRayInline(scene1, force_opaque(RAY_FLAG_FORCE_NON_OPAQUE), 255u, rq_ray);
                                rq3.Proceed();
                                if (rq3.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
                                {
                                    _7496 = 1u;
                                    _7488 = asuint(rq3.CommittedRayT());
                                }
                            }
                        }
                        _12291 = false;
                        _11937 = true;
                        uint _11983;
                        uint _11984;
                        uint _11985;
                        uint _11986;
                        uint _11987;
                        uint _11988;
                        uint _11989;
                        bool _12305;
                        if (_11937)
                        {
                            bool _9705 = 0u != _7496;
                            bool _9706 = 4294967295u == _7532;
                            uint _9707 = _7350 ? 0u : _7492;
                            uint _9712 = asuint(asfloat(table_lists.Load<uint>((_721 >> 2u) * 4 + 0)));
                            bool _9714 = (_9712 >> 31u) != 0u;
                            uint _9718 = min((_9714 ? 606783u : _9712), 999999u);
                            float4 _9727 = asfloat(uint4(_737, _737, _737, heap_ByteAddressBuffer(_9718).Load<uint>(((min(((_9714 ? (_9712 << 4u) : 0u) + 448u), 2147483584u) >> 2u) + 3u) * 4 + 0)));
                            float _9728 = _9727.w;
                            bool _9733 = _198 ? false : (_200 ? false : (_4871 ? false : (_4872 ? false : (_9705 || _9706))));
                            float _9734 = asfloat(_4831);
                            float _9735 = _9734 - _9728;
                            float _9738 = _9728 + _9734;
                            float _9742 = asfloat(_7488);
                            bool _9743 = asfloat(_9733 ? asuint(_9735) : _7494) < _9742;
                            float _9745 = asfloat(_7490);
                            bool _9746 = asfloat(_9733 ? asuint(_9738) : _9707) > _9745;
                            bool _9748 = _9743 && _9746;
                            uint _9785;
                            if (_198 || (_200 || (_4871 || (_4872 || (_9705 ? _9748 : (_9706 ? _9748 : true))))))
                            {
                                _9785 = _9733 ? 4294967295u : _9707;
                            }
                            else
                            {
                                uint _9759 = asuint(asfloat(table_lists.Load<uint>((_721 >> 2u) * 4 + 0)));
                                bool _9761 = (_9759 >> 31u) != 0u;
                                uint _9765 = min((_9761 ? 606783u : _9759), 999999u);
                                float _9777 = _9734 - asfloat(uint4(_737, _737, _737, heap_ByteAddressBuffer(_9765).Load<uint>(((min(((_9761 ? (_9759 << 4u) : 0u) + 480u), 2147483584u) >> 2u) + 3u) * 4 + 0))).w;
                                bool _9779 = (_9742 < _9745) && (_9742 >= _9777);
                                bool _9781 = _9743 ? (_9746 ? false : _9779) : _9779;
                                _9785 = (_9705 ? _9781 : (_9706 && _9781)) ? 4294967295u : 0u;
                            }
                            _11983 = _7350 ? uint(_198 ? false : (_200 ? false : (_4871 ? false : (_4872 ? false : (4294967295u == _9785))))) : _7488;
                            _11984 = _7490;
                            _11985 = _9785;
                            _11986 = _7512;
                            _11987 = _7514;
                            _11988 = _7516;
                            _11989 = _7518;
                            _12305 = true;
                        }
                        else
                        {
                            _11983 = _737;
                            _11984 = _737;
                            _11985 = _737;
                            _11986 = _737;
                            _11987 = _737;
                            _11988 = _737;
                            _11989 = _737;
                            _12305 = false;
                        }
                        _9795 = _11983;
                        _9796 = _11984;
                        _9797 = _11985;
                        _9798 = _11986;
                        _9799 = _11987;
                        _9800 = _11988;
                        _9801 = _11989;
                        _12292 = _12291;
                        _11935 = _12305;
                    }
                    uint _11945;
                    uint _11950;
                    uint _11955;
                    uint _11960;
                    bool _12297;
                    if (_11935)
                    {
                        uint _11111;
                        uint _11112;
                        uint _11113;
                        uint _11114;
                        bool _11939;
                        bool _12296;
                        if (_198 || (_200 || (!_4873)))
                        {
                            _11111 = _886;
                            _11112 = _4831;
                            _11113 = _237 ? 0u : _9796;
                            _11114 = _9797;
                            _12296 = _12292;
                            _11939 = true;
                        }
                        else
                        {
                            uint _9821 = 1588u + _817;
                            uint _9857 = 1680u + _817;
                            float4 _c1588_0 = asfloat(_buf211.Load4(min(((_9821 < _817) ? 1588u : _9821), 2147483584u) & ~3u));
                            float _c1680_0 = asfloat(_buf211.Load<uint>((min(((_9857 < _817) ? 1680u : _9857), 2147483584u) >> 2u) * 4u));
                            float _9866 = asfloat(_4831);
                            float _9867 = mad(_9866, _863, _892);
                            float _9868 = mad(_9866, _867, _900);
                            float _9870 = mad(_9866, _871, _896);
                            float _9871 = mad(-0.25f, _863, _9867);
                            float _9874 = mad(-0.25f, _867, _9868);
                            float _9876 = mad(-0.25f, _871, _9870);
                            uint _9886 = 0u;
                            uint _9888 = asuint(mad(_c1680_0, _9876, _c1588_0.z));
                            uint _9890 = asuint(mad(_c1588_0.w, _9874, _c1588_0.y));
                            uint _9892 = asuint(mad(_c1588_0.w, _9871, _c1588_0.x));
                            uint _9936;
                            bool _11941;
                            bool _12293;
                            uint _9884 = 0u;
                            float _9894;
                            bool _9896;
                            float _9897;
                            bool _9899;
                            float _9900;
                            bool _9902;
                            uint _9903;
                            uint _9904;
                            uint _9905;
                            for (;;)
                            {
                                _9894 = asfloat(_9892);
                                _9896 = abs(_9894) >= 1.0f;
                                _9897 = asfloat(_9890);
                                _9899 = abs(_9897) >= 1.0f;
                                _9900 = asfloat(_9888);
                                _9902 = abs(_9900) >= 1.0f;
                                _9903 = 2147483647u & _9892;
                                _9904 = 2147483647u & _9890;
                                _9905 = 2147483647u & _9888;
                                _9936 = (_9896 || (_9899 || _9902)) ? ((_lim1840 > _9886) ? 4294967295u : 0u) : 0u;
                                if (4294967295u == _9936)
                                {
                                    uint _9887 = _9886 + 1u;
                                    uint _11046 = _9887 << 4u;
                                    uint _11047 = _11046 + 1588u;
                                    uint _11048 = _11046 + 1680u;
                                    uint _11064 = _11047 + _817;
                                    uint _11099 = _11048 + _817;
                                    float4 _row = asfloat(_buf211.Load4(min(((_11064 < _817) ? _11047 : _11064), 2147483584u) & ~3u));
                                    float _sz = asfloat(_buf211.Load<uint>((min(((_11099 < _817) ? _11048 : _11099), 2147483584u) >> 2u) * 4u));
                                    uint _9885 = _9884 + 1u;
                                    if (_9885 < 4096u)
                                    {
                                        _9884 = _9885;
                                        _9886 = _9887;
                                        _9888 = asuint(mad(_sz, _9876, _row.z));
                                        _9890 = asuint(mad(_row.w, _9874, _row.y));
                                        _9892 = asuint(mad(_row.w, _9871, _row.x));
                                        continue;
                                    }
                                    else
                                    {
                                        _12293 = true;
                                        _11941 = false;
                                        break;
                                    }
                                }
                                else
                                {
                                    _12293 = false;
                                    _11941 = true;
                                    break;
                                }
                            }
                            uint _11966;
                            uint _11969;
                            uint _11972;
                            uint _11975;
                            bool _12295;
                            bool _12308;
                            if (_11941)
                            {
                                uint _9959 = 1420u + _817;
                                uint2 _w9968 = _buf211.Load2(min(((_9959 < _817) ? 1420u : _9959), 2147483584u) & ~3u);
                                uint _9968 = _w9968.x;
                                uint _9978 = _w9968.y;
                                bool _9981 = (1.0f < asfloat(_9903)) ? false : ((1.0f < asfloat(_9904)) ? false : (!(1.0f < asfloat(_9905))));
                                uint _10050 = 4294967295u;
                                uint _10052 = 4294967295u;
                                uint _10054 = 4294967295u;
                                uint _10056 = 0u;
                                uint _10021 = _9888;
                                uint _10010 = _9904;
                                if (_9981)
                                {
                                    float _f9987 = mad(_9894, 0.5f, 0.5f);
                                    float _f9999 = mad(_9900, 0.5f, 0.5f);
                                    float _f10022 = mad(_9897, 0.5f, 0.5f);
                                    float _f9978 = float(_9978);
                                    float _f9968 = float(_9968);
                                    float _f10010 = ((_f9978 == 0.0f) || (_f9999 == 0.0f)) ? 0.0f : (_f9978 * _f9999);
                                    float _f10032 = ((_f9968 == 0.0f) || (_f10022 == 0.0f)) ? 0.0f : (_f9968 * _f10022);
                                    float _f10041 = ((_f9968 == 0.0f) || (_f9987 == 0.0f)) ? 0.0f : (_f9968 * _f9987);
                                    _10010 = asuint(_f10010);
                                    _10021 = uint(int(mad(_f9978, _f9999, -0.5f)));
                                    uint _10035 = uint(int(mad(_f9968, _f9987, -0.5f)));
                                    uint _10044 = uint(int(mad(_f9968, _f10022, -0.5f)));
                                    float _best = 0.0f;
                                    float3 _neg_dir = float3(-_863, -_867, -_871);
                                    float _ox = 0.5f - _f10041;
                                    float _oy = 0.5f - _f10032;
                                    float _oz = 0.5f - _f10010;
                                    [unroll] for (uint _ix = 0u; _ix < 2u; ++_ix)
                                    {
                                        uint _cx = _10035 + _ix;
                                        if (_cx >= _9968) continue;
                                        float _vx = _ox + float(int(_cx));
                                        [unroll] for (uint _iy = 0u; _iy < 2u; ++_iy)
                                        {
                                            uint _cy = _10044 + _iy;
                                            if (_cy >= _9968) continue;
                                            float _vy = _oy + float(int(_cy));
                                            [unroll] for (uint _iz = 0u; _iz < 2u; ++_iz)
                                            {
                                                uint _cz = _10021 + _iz;
                                                if (_cz >= _9978 || int(_cx | _cy | _cz) < 0) continue;
                                                float _vz = _oz + float(int(_cz));
                                                float _d = mad(_neg_dir.z, _vz, mad(_neg_dir.x, _vx, ((_neg_dir.y == 0.0f) || (_vy == 0.0f)) ? 0.0f : (_neg_dir.y * _vy)));
                                                if (_d > 0.0f)
                                                {
                                                    float _inv = rsqrt(mad(_vz, _vz, mad(_vx, _vx, (_vy == 0.0f) ? 0.0f : (_vy * _vy))));
                                                    float _sc = clamp(_d * _inv, 0.0f, 1.0f);
                                                    if (_sc > _best)
                                                    {
                                                        _best = _sc;
                                                        _10050 = _cz;
                                                        _10052 = _cy;
                                                        _10054 = _cx;
                                                        _10056 = asuint(_sc);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if (_10054 != 4294967295u)
                                    {
                                        uint _10414 = _10050 + (((_9968 * uint(float(_9886))) * _9968) * _9978);
                                        uint _10416 = (_10414 + (_9978 * _10052)) + ((_9978 * _10054) * _9968);
                                        heap_RWBuffer_float4(min(table_lists.Load<uint>((min((((_87 + 224u) >> 5u) << 2u), 2147483584u) >> 2u) * 4u), 999999u))[min(_10416, 134217727u)] = 8.9683101716788292539118693330555e-44f.xxxx;
                                    }
                                }
                                uint _10420 = _9886;
                                uint _10421 = _10050;
                                uint _10422 = _10052;
                                uint _10423 = _10054;
                                uint _10424 = _10056;
                                uint _10425 = _10021;
                                float _10444 = _9866 + _708;
                                uint _10445 = asuint(_10444);
                                bool _10446 = 32.0f > _186;
                                bool _10448 = _c160.x >= _10444;
                                bool _10504 = _10446 && _10448;
                                uint _10510 = _10504 ? asuint(mad(_c1200_0.w, _9868, _c1200_0.y)) : _706;
                                uint _10513 = _10504 ? asuint(mad(_c1292_0, _9870, _c1200_0.z)) : _10420;
                                uint _10522 = _10504 ? asuint(mad(_c1200_0.w, _9867, _c1200_0.x)) : _10421;
                                uint _10529;
                                bool _10575;
                                bool _11943;
                                bool _12294;
                                uint _10514 = 0u;
                                uint _10516 = 0u;
                                uint _10518 = _10510;
                                uint _10520 = _10513;
                                uint _10524 = _10422;
                                uint _10526 = _10423;
                                uint _10528 = _10424;
                                bool _10530 = _10504;
                                bool _10532 = _10504;
                                uint _10525;
                                uint _10527;
                                float _10534;
                                float _10537;
                                uint _10540;
                                float _10541;
                                bool _10546;
                                for (;;)
                                {
                                    _10534 = asfloat(_10522);
                                    _10537 = asfloat(_10518);
                                    _10525 = _10530 ? _10516 : _10524;
                                    _10540 = _10530 ? 0u : _10528;
                                    _10541 = asfloat(_10520);
                                    _10546 = _10530 && ((abs(_10534) > 1.0f) || ((abs(_10537) > 1.0f) || (abs(_10541) > 1.0f)));
                                    _10527 = _10530 ? (_10546 ? 4294967295u : 0u) : _10526;
                                    _10529 = _10546 ? ((_lim1836 > _10516) ? 4294967295u : 0u) : _10540;
                                    _10575 = 4294967295u == _10529;
                                    if (_10530 ? (_10575 && _10532) : _10532)
                                    {
                                        uint _10517 = _10516 + 1u;
                                        uint _10978 = _10517 << 4u;
                                        uint _10979 = _10978 + 1200u;
                                        uint _10980 = _10978 + 1292u;
                                        uint _10996 = _10979 + _817;
                                        uint _11031 = _10980 + _817;
                                        float4 _row = asfloat(_buf211.Load4(min(((_10996 < _817) ? _10979 : _10996), 2147483584u) & ~3u));
                                        float _sz = asfloat(_buf211.Load<uint>((min(((_11031 < _817) ? _10980 : _11031), 2147483584u) >> 2u) * 4u));
                                        bool _10531 = _10530 && _10575;
                                        uint _10515 = _10514 + 1u;
                                        bool _10533 = _10530 ? _10575 : true;
                                        if (_10515 < 4096u)
                                        {
                                            _10514 = _10515;
                                            _10516 = _10517;
                                            _10518 = _10531 ? asuint(mad(_row.w, _9868, _row.y)) : _10518;
                                            _10520 = _10531 ? asuint(mad(_sz, _9870, _row.z)) : _10520;
                                            _10522 = _10531 ? asuint(mad(_row.w, _9867, _row.x)) : _10522;
                                            _10524 = _10525;
                                            _10526 = _10527;
                                            _10528 = _10529;
                                            _10530 = _10531;
                                            _10532 = _10533;
                                            continue;
                                        }
                                        else
                                        {
                                            _12294 = true;
                                            _11943 = false;
                                            break;
                                        }
                                    }
                                    else
                                    {
                                        _12294 = false;
                                        _11943 = true;
                                        break;
                                    }
                                }
                                uint _11965;
                                uint _11968;
                                uint _11971;
                                uint _11974;
                                bool _12307;
                                if (_11943)
                                {
                                    uint _11964;
                                    uint _11967;
                                    uint _11970;
                                    uint _11973;
                                    if (_10446 ? (_10448 ? (4294967295u == _10527) : true) : true)
                                    {
                                        _11964 = asuint(_9868);
                                        _11967 = _10445;
                                        _11970 = _4834;
                                        _11973 = _10522;
                                    }
                                    else
                                    {
                                        uint _10596 = 1032u + _817;
                                        uint2 _w10604 = _buf211.Load2(min(((_10596 < _817) ? 1032u : _10596), 2147483584u) & ~3u);
                                        uint _10604 = _w10604.x;
                                        uint _10614 = _w10604.y;
                                        float _10635 = asfloat(_buf721.Load<uint>(((min((_base721 + 112u), 2147483584u) >> 2u) + 1u) * 4u));
                                        float _10637 = mad(_10541, 0.5f, 0.5f);
                                        uint _10642 = min((((_90 + 3776u) >> 5u) << 2u), 2147483584u);
                                        float _10644 = mad(_10534, 0.5f, 0.5f);
                                        uint _10645 = uint(float(_10525));
                                        float _10646 = float(_10614);
                                        float _10647 = float(_10604);
                                        float _10653 = ((_10646 == 0.0f) || (_10637 == 0.0f)) ? 0.0f : (_10646 * _10637);
                                        float _10654 = mad(_10537, 0.5f, 0.5f);
                                        uint _10656 = uint(int(mad(_10646, _10637, -0.5f)));
                                        float _10662 = ((_10647 == 0.0f) || (_10654 == 0.0f)) ? 0.0f : (_10647 * _10654);
                                        uint _10663 = uint(int(mad(_10647, _10644, -0.5f)));
                                        float _10667 = ((_10647 == 0.0f) || (_10644 == 0.0f)) ? 0.0f : (_10647 * _10644);
                                        uint _10668 = uint(int(mad(_10647, _10654, -0.5f)));
                                        RWBuffer<float4> _uav_mark = heap_RWBuffer_float4(min(table_lists.Load<uint>((_10642 >> 2u) * 4u), 999999u));
                                        uint _base_mark = ((_10604 * _10645) * _10604) * _10614;
                                        float3 _neg_dir = float3(-_863, -_867, -_871);
                                        float _ox = 0.5f - _10667;
                                        float _oy = 0.5f - _10662;
                                        float _oz = 0.5f - _10653;
                                        [unroll] for (uint _ix = 0u; _ix < 2u; ++_ix)
                                        {
                                            uint _cx = _10663 + _ix;
                                            if (_cx >= _10604) continue;
                                            float _vx = _ox + float(int(_cx));
                                            uint _mx = _base_mark + ((_10614 * _cx) * _10604);
                                            [unroll] for (uint _iy = 0u; _iy < 2u; ++_iy)
                                            {
                                                uint _cy = _10668 + _iy;
                                                if (_cy >= _10604) continue;
                                                float _vy = _oy + float(int(_cy));
                                                uint _mxy = _mx + (_10614 * _cy);
                                                [unroll] for (uint _iz = 0u; _iz < 2u; ++_iz)
                                                {
                                                    uint _cz = _10656 + _iz;
                                                    if (_cz >= _10614 || int(_cx | _cy | _cz) < 0) continue;
                                                    float _vz = _oz + float(int(_cz));
                                                    float _d = mad(_neg_dir.z, _vz, mad(_neg_dir.x, _vx, ((_neg_dir.y == 0.0f) || (_vy == 0.0f)) ? 0.0f : (_neg_dir.y * _vy)));
                                                    if (0.0f < _d)
                                                    {
                                                        _uav_mark[min(_mxy + _cz, 134217727u)] = _10635.xxxx;
                                                    }
                                                }
                                            }
                                        }
                                        _11964 = _10656;
                                        _11967 = _10445;
                                        _11970 = _4834;
                                        _11973 = _10663;
                                    }
                                    _11965 = _11964;
                                    _11968 = _11967;
                                    _11971 = _11970;
                                    _11974 = _11973;
                                    _12307 = true;
                                }
                                else
                                {
                                    _11965 = _737;
                                    _11968 = _737;
                                    _11971 = _737;
                                    _11974 = _737;
                                    _12307 = false;
                                }
                                _11966 = _11965;
                                _11969 = _11968;
                                _11972 = _11971;
                                _11975 = _11974;
                                _12295 = _12294;
                                _12308 = _12307;
                            }
                            else
                            {
                                _11966 = _737;
                                _11969 = _737;
                                _11972 = _737;
                                _11975 = _737;
                                _12295 = _12293;
                                _12308 = false;
                            }
                            _11111 = _11966;
                            _11112 = _11969;
                            _11113 = _11972;
                            _11114 = _11975;
                            _12296 = _12295;
                            _11939 = _12308;
                        }
                        uint _11944;
                        uint _11949;
                        uint _11954;
                        uint _11959;
                        if (_11939)
                        {
                            float _11119 = asfloat(_4829);
                            float _11120 = 2047.0f * _11119;
                            float _11185 = asfloat(_4832);
                            float _11186 = 2047.0f * _11185;
                            uint _11210 = (_134 << 1u) + _134;
                            uint _11222 = min(asuint(asfloat(table_lists.Load<uint>((min((((_87 + 288u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u);
                            RWBuffer<float4> _uav11222 = heap_RWBuffer_float4(_11222);
                            _uav11222[min(_11210, 134217727u)] = asfloat((((_4825 << 27u) | ((0u != _7312) ? 32768u : 0u)) | (uint((_11119 == 0.0f) ? 0.0f : _11120) << 16u)) | (32767u & f32tof16(asfloat(_11112)))).xxxx;
                            _uav11222[min((1u + _11210), 134217727u)] = asfloat(((130048u & (_4828 << 10u)) | (_4827 << 17u)) | (1023u & _4826)).xxxx;
                            _uav11222[min((2u + _11210), 134217727u)] = asfloat((((((0u != _9795) ? 268435456u : 0u) | ((0u != _4833) ? 1073741824u : 0u)) | ((0u != _11113) ? 2147483648u : 0u)) | uint((_11185 == 0.0f) ? 0.0f : _11186)) | (268433408u & (_4830 << 11u))).xxxx;
                            heap_RWBuffer_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_87 + 320u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u))[_137] = asfloat(_4824).xxxx;
                            _11944 = _7350 ? ((_198 ? false : (_200 ? false : (_4871 ? false : (_4872 ? false : (4290772992u > _7379))))) ? _7353 : 65535u) : _7346;
                            _11949 = _11210;
                            _11954 = _11113;
                            _11959 = _11114;
                        }
                        else
                        {
                            _11944 = _737;
                            _11949 = _737;
                            _11954 = _737;
                            _11959 = _737;
                        }
                        _11945 = _11944;
                        _11950 = _11949;
                        _11955 = _11954;
                        _11960 = _11959;
                        _12297 = _12296;
                    }
                    else
                    {
                        _11945 = _737;
                        _11950 = _737;
                        _11955 = _737;
                        _11960 = _737;
                        _12297 = _12292;
                    }
                    _11946 = _11945;
                    _11951 = _11950;
                    _11956 = _11955;
                    _11961 = _11960;
                    _12298 = _12297;
                }
                else
                {
                    _11946 = _737;
                    _11951 = _737;
                    _11956 = _737;
                    _11961 = _737;
                    _12298 = _12290;
                }
                _11947 = _11946;
                _11952 = _11951;
                _11957 = _11956;
                _11962 = _11961;
                _12299 = _12298;
            }
            else
            {
                _11947 = _737;
                _11952 = _737;
                _11957 = _737;
                _11962 = _737;
                _12299 = _12288;
            }
            _11948 = _11947;
            _11953 = _11952;
            _11958 = _11957;
            _11963 = _11962;
            _11923 = _12299;
        }
        else
        {
            _11948 = _737;
            _11953 = _737;
            _11958 = _737;
            _11963 = _737;
            _11923 = _12284;
        }
        if (_11923)
        {
            return;
        }
        _11312 = _11948;
        _11313 = _11953;
        _11314 = _11958;
        _11315 = _11963;
    }
    bool _11316 = 65535u != _11312;
    if (_11316)
    {
        heap_RWBuffer_float4(min(asuint(asfloat(table_lists.Load<uint>((min((((_87 + 256u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), 999999u))[min((_65 << 7u) + _81, 134217727u)] = float4(asfloat(_11312), asfloat(_11312), asfloat(_11312), asfloat(_11312));
        uint _11353 = min((((_87 + 192u) >> 5u) << 2u), 2147483584u);
        uint _11430 = table_lists.Load<uint>((_11353 >> 2u) * 4u);
        uint _11438 = view_shifts.Load<uint>(min(_11430, 2097151u) << 2u);
        RWByteAddressBuffer _dst_bins = heap_RWByteAddressBuffer(min(_11430, 999999u));
        uint4 _m = WaveMatch(_11312);
        uint _leader = (_m.x != 0u) ? firstbitlow(_m.x) : (firstbitlow(_m.y) + 32u);
        if (WaveGetLaneIndex() == _leader)
        {
            uint _cnt = countbits(_m.x) + countbits(_m.y);
            uint _off = _11312 * 4u;
            uint _addr = _off + _11438;
            _dst_bins.InterlockedAdd((min(((_addr < _11438) ? _off : _addr), 2147483584u) >> 2u) * 4u, _cnt);
        }
    }
}

[WaveSize(32)]
[numthreads(64, 1, 1)]
void main(SPIRV_Cross_Input stage_input)
{
    gl_WorkGroupID = stage_input.gl_WorkGroupID;
    gl_LocalInvocationIndex = stage_input.gl_LocalInvocationIndex;
    comp_main();
}

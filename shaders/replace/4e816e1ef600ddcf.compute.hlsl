// 4e816e1ef600ddcf, compute: TraceShadowRays_Fullres (wave64, 64-bit node test; one query site, no candidate
// body). Per pixel of an 8 x 8 tile one shadow ray from the pixel's position toward the light of the tile's
// record, t max the light distance less the record's margins, clipped to the light's box where the record has
// one, less a normal-bias term (0x124c-0x13b4); an any-hit search. The tile's lanes then reduce the occluder
// distances (minimum) and visibilities (sums) and write the tile's results.
//
// The layer's translation of the console program without a table entry, its walk left in, turned into HLSL
// (dxil-spirv, then SPIRV-Cross) with its bindings restored as
// the translation makes them (README "Bindings"): heap views through ResourceDescriptorHeap typed as the
// translation's handles, with this host's view heap clamps (null slot 999999); user data b0 space0, 12
// dwords; [WaveSize(32)] [numthreads(64, 1, 1)]: the console wave of 64 lanes (the group) runs as two host
// waves of 32, each taking its first console lane from a group-shared counter behind the entry's barrier.
// (A structural comparison of that text with the translation differs in one count, raw stores 22
// against 26, with the dwords stored equal, 42: the translation's two stores of three dwords, 0x1ed8 onward,
// are three stores each here.) These changes, each marked where it is:
// - site 1 (console E 0x1460, X 0x1c18, node test 0x1700):
//   the walk is one host query of structure view 0 at t248 space1 (4e816e1ef600ddcf.compute.views: the
//   view at console slot 1 +0x60, loaded at 0x138c, root parameter 1 dword 24). Flags FORCE_OPAQUE |
//   ACCEPT_FIRST_HIT_AND_END_SEARCH | CULL_BACK_FACING_TRIANGLES (the cull multiplier at 0x19f8 is 1; the
//   triangle path 0x1a4c-0x1ad8 commits without an opaque test; a commit sets v31 to 0 and the lane leaves the
//   walk at 0x1c08); mask 0xc0 (instance +48 above 0x3fffffff, 0x186c); t min 0 (a triangle is rejected at
//   t < 0, 0x1aa0, or t >= t max, 0x1ab4). The ray is the one the code holds at E: origin v47-v49, direction
//   v50 v51 v5, t max v8; traced in the lanes that run the walk (the translation's region predicate, its
//   console exec there), under the translator's guard of a substituted site (no NaN, t min <= t max; else a
//   miss). What the code after X reads of what the walk wrote, and what each became:
//   v9 (committed triangle pointer, 0 at E): 1 on a hit, else 0; read only as the hit test (0x1c1c-0x1c38:
//   v5 = 0, or 1 by its bit 2).
//   v8 (t max, which the commit shortens): CommittedRayT on a hit, else t max at E (v28 at 0x1c54).
//   v34 (all ones where the walk stopped at the iteration cap): 0, see below.
//   No load through a node pointer follows X. The other registers the walk changes (v5, v10, v28, v31) are
//   written after X before any read in the lanes that walked; in the others (the translation's flattened
//   region) they keep their values at E, as the translation's walk keeps them.
//   The root load before E (header +48, 0x1414), the walk's stack bottom (0x1440) and the walk's group-shared
//   stack go with the walk, and so do the three meetings of the host waves that served only it (around the
//   stack bottom's write, and at the walk region's exit). The four meetings around the program's own LDS
//   accesses stay (dword 0: the write at 0xc4, the read at 0x1ef0, the write at 0x2238, the read at 0x2334);
//   the group-shared array is that dword and the host waves' counter.
// - the iteration cap. The walk counts its passes per console wave (s11, 0x162c) and past 0xfffe (0x1634)
//   ends the walk with v34 all ones in every lane still walking; the code after X takes such a lane as a hit
//   (0x1c40-0x1c50): v28 its current t max, v31 0 (shadowed). A host query has no cap and runs to its
//   first hit or a miss: no lane is shadowed for reaching the cap.
// - title memory by address (t254 memory_pages, u253 memory_faults, the copies through memory_copy_*), which
//   only the walk read, is not declared: no read of title memory by address is left.
// The rest is the translation as it came: every name is a number of the decompile; the stores (two of three
// dwords, four texture stores, four atomics) are the translation's.
//
// Not established: the cross-lane code after X is the translation's, and its ballots, minimum and sums are
// each host wave's over its 32 lanes where the console's are over the wave's 64; whether the tile's results
// then stand for both halves. The translation's read at 0x1ef0 (_6363) runs in every lane, at the address
// register's value in the lanes outside the console's exec there, past the group-shared array (in the
// translation as here); only lane 0's code uses what it reads.

static bool _7550;

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
cbuffer _56_58 : register(b0, space0)
{
    float4 _58_m0[3] : packoffset(c0);
};

SamplerState _61 : register(s0, space0);

// The views the code takes from the view heap by index, typed as the translation's handles.
Buffer<float4> heap_Buffer_float4(uint i) { Buffer<float4> r = ResourceDescriptorHeap[i]; return r; }
ByteAddressBuffer heap_ByteAddressBuffer(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
RWBuffer<float4> heap_RWBuffer_float4(uint i) { RWBuffer<float4> r = ResourceDescriptorHeap[i]; return r; }
RWByteAddressBuffer heap_RWByteAddressBuffer(uint i) { RWByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
RWTexture2D<float4> heap_RWTexture2D_float4(uint i) { RWTexture2D<float4> r = ResourceDescriptorHeap[i]; return r; }
Texture2D<float4> heap_Texture2D_float4(uint i) { Texture2D<float4> r = ResourceDescriptorHeap[i]; return r; }

// The host top level of structure view 0 (table at root parameter 1, dword 24: console slot 1 +0x60; site 1).
RaytracingAccelerationStructure _scene0 : register(t248, space1);

uint shifted_off(uint off, uint shift)
{
    uint sum = off + shift;
    return min((sum < shift) ? off : sum, 2147483584u) & ~3u;
}

uint table_slot(uint byte_off)
{
    return table_lists.Load(min((byte_off >> 5u) << 2u, 2147483584u) & ~3u);
}

uint slot_shift(uint raw_slot)
{
    return view_shifts.Load(min(min(raw_slot, 2097151u) << 2u, 2147483584u) & ~3u);
}

static const uint kMatFlags[32] = {
    0u,      1u,      4u,      2u,      64u,     16u,     128u,    8u,
    4096u,   512u,    16384u,  32768u,  98304u,  5u,      32769u,  98305u,
    3u,      4097u,   12u,     44u,     10u,     1058u,   1570u,   576u,
    32832u,  33280u,  135168u, 135184u, 262144u, 8224u,   0u,      0u
};

// The translator's guard of a substituted site: no NaN among t min, t max, origin and direction, and
// t min <= t max; a lane whose ray fails it misses.
bool ray_valid(RayDesc r)
{
    return !(isnan(r.TMin) || isnan(r.TMax) || any(isnan(r.Origin)) || any(isnan(r.Direction))) && r.TMin <= r.TMax;
}

static uint3 gl_WorkGroupID;
static uint gl_LocalInvocationIndex;
struct SPIRV_Cross_Input
{
    uint3 gl_WorkGroupID : SV_GroupID;
    uint gl_LocalInvocationIndex : SV_GroupIndex;
};

// Dword 0: the program's own (console LDS dword 0); dwords 1..10: cross-wave tile reduction partials
// (min occluder dist, vis sum, vis^2 sum, min quantized vis, max quantized vis for waves 0 and 1).
groupshared uint _65[11];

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
    uint4 _78 = asuint(_58_m0[1u]);
    uint _94 = gl_LocalInvocationIndex & ~31u;
    uint _204 = gl_LocalInvocationIndex & 63u;
    uint _96 = _204 & 7u;
    uint _101 = (_204 >> 3u) & 7u;
    uint _102 = _78.y;
    uint _121 = table_slot(_102 + 224u);
    uint _122 = min(_121, 999999u);
    uint _134 = slot_shift(_121);
    uint _136 = _78.x;
    uint _171 = (gl_WorkGroupID.x + _78.w) * 8u;
    uint2 _185_u = heap_RWByteAddressBuffer(_122).Load2(shifted_off(_171, _134));
    uint _187 = _185_u.x;
    uint _189 = _185_u.y;
    bool _190 = (_204 == 0u);
    uint _191 = _189;
    uint _192 = _187;
    uint4 _208 = asuint(_58_m0[2u]);
    uint _209 = _208.x;
    uint _210 = _208.y;
    uint _211 = _208.z;
    if (_190)
    {
        _65[0u] = _192;
    }
    uint _216 = (_191 >> 11u) & 2047u;
    uint _222 = table_slot(_102 + 128u);
    uint _223 = min(_222, 999999u);
    uint _233 = slot_shift(_222);
    ByteAddressBuffer b_223 = heap_ByteAddressBuffer(_223);
    float2 c_08 = asfloat(b_223.Load2(shifted_off(8u, _233)));
    float _241 = c_08.x;
    float c_12 = c_08.y;
    float4 c_16 = asfloat(b_223.Load4(shifted_off(16u, _233)));
    float4 c_32 = asfloat(b_223.Load4(shifted_off(32u, _233)));
    float  c_48 = asfloat(b_223.Load(shifted_off(48u, _233)));
    float4 c_68 = asfloat(b_223.Load4(shifted_off(68u, _233)));
    uint _332 = (_216 << 3u) + _101;
    float _341 = c_68.x;
    uint _369 = _191 & 2047u;
    uint _370 = ((_191 >> 22u) & 511u) << 9u;
    uint _373 = (_369 << 3u) + _96;
    float _374 = float(_332);
    uint _375 = asuint(_374);
    uint s_144 = table_slot(_136 + 864u);
    uint sh_144 = slot_shift(s_144);
    ByteAddressBuffer b_144 = heap_ByteAddressBuffer(min(s_144, 999999u));
    uint s_139 = table_slot(_136);
    uint sh_139 = slot_shift(s_139);
    ByteAddressBuffer b_139 = heap_ByteAddressBuffer(min(s_139, 999999u));
    uint raw_6159 = table_slot(_136 + 5696u);
    bool hi_6159 = (raw_6159 >> 31u) != 0u;
    uint base_6159 = hi_6159 ? (raw_6159 << 4u) : 0u;
    ByteAddressBuffer b_6159 = heap_ByteAddressBuffer(min(hi_6159 ? 606783u : raw_6159, 999999u));
    uint raw_5568 = table_slot(_136 + 5568u);
    bool hi_5568 = (raw_5568 >> 31u) != 0u;
    uint base_5568 = hi_5568 ? (raw_5568 << 4u) : 0u;
    ByteAddressBuffer b_5568 = heap_ByteAddressBuffer(min(hi_5568 ? 606783u : raw_5568, 999999u));
    uint4 l_pos = b_144.Load4(shifted_off(_370, sh_144));
    float _398 = asfloat(l_pos.x);
    uint _399 = l_pos.x;
    float _409 = asfloat(l_pos.y);
    uint _410 = l_pos.y;
    float _419 = asfloat(l_pos.z);
    uint _420 = l_pos.z;
    uint _430 = l_pos.w;
    float _431 = float(_373);
    float _433 = 0.5f + _374;
    uint _435 = asuint(_433);
    float _436 = 0.5f + _431;
    uint _437 = asuint(_436);
    float _438 = _433 + _433;
    float _439 = _436 + _436;
    float _440 = (-0.0f) - _438;
    float _442 = mad(_440, c_68.w, 1.0f);
    float _444 = mad(_439, c_68.z, -1.0f);
    float _449 = mad(c_16.x, _444, mad(c_16.y, _442, c_16.z));
    float _451 = mad(c_16.w, _444, mad(c_32.x, _442, c_32.y));
    uint _452 = asuint(_451);
    float _453 = mad(c_32.z, _444, mad(_442, c_32.w, c_48));
    float4 _475 = heap_Texture2D_float4(min(table_slot(_136 + 2336u), 999999u)).Load(int3(uint2(_373, _332), 0u));
    float _477 = _475.w;
    float4 _486 = heap_Texture2D_float4(min(table_slot(_136 + 4672u), 999999u)).Load(int3(uint2(_373, _332), 0u));
    float _488 = _486.y;
    float _489 = _486.z;
    float _490 = _486.w;
    float4 _499 = heap_Texture2D_float4(min(table_slot(_136 + 4000u), 999999u)).Load(int3(uint2(_373, _332), 0u));
    float _501 = _499.x;
    float _503 = _499.y;
    uint _504 = asuint(_503);
    float _505 = _499.z;
    uint _506 = asuint(_505);
    float _507 = _499.w;
    uint _508 = asuint(_507);
    float4 _517 = heap_Texture2D_float4(min(table_slot(_136 + 5056u), 999999u)).Load(int3(uint2(_373, _332), 0u));
    float _519 = _517.x;
    uint _520 = asuint(_519);
    float _521 = _517.y;
    uint _522 = asuint(_521);
    float _523 = _517.z;
    uint _524 = asuint(_523);
    uint _526 = asuint(_517.w);
    float _527 = 255.0f * _477;
    float _532 = 255.0f * _488;
    float _535 = 255.0f * _489;
    float _538 = 255.0f * _490;
    uint _544 = 31u & uint((_477 == 0.0f) ? 0.0f : _527);
    uint _546 = (uint((_489 == 0.0f) ? 0.0f : _535) << 8u) | uint((_488 == 0.0f) ? 0.0f : _532);
    float _556 = mad(0.0004884005174972116947174072265625f, float(4095u & _546), -1.0f);
    float _558 = mad(0.0004884005174972116947174072265625f, float((((uint((_490 == 0.0f) ? 0.0f : _538) << 16u) | _546) >> 12u) & 4095u), -1.0f);
    float _560 = 1.0f - abs(_556);
    float _564 = _560 - abs(_558);
    float _565 = (-0.0f) - _564;
    float _572 = clamp(((asuint(_565) & 2147483647u) == 0u) ? _565 : max(_565, _565), 0.0f, 1.0f);
    float _573 = (-0.0f) - _572;
    float _576 = ((0.0f <= _556) ? _573 : _572) + _556;
    float _577 = ((0.0f <= _558) ? _573 : _572) + _558;
    float _579 = _577 * _577;
    bool _580 = _577 == 0.0f;
    float _584 = rsqrt(mad(_564, _564, mad(_576, _576, _580 ? 0.0f : _579)));
    float _585 = _576 * _584;
    bool _587 = _584 == 0.0f;
    float _589 = ((_576 == 0.0f) || _587) ? 0.0f : _585;
    uint _590 = asuint(_589);
    float _591 = 255.0f * _505;
    float _594 = _584 * _564;
    float _597 = (_587 || (_564 == 0.0f)) ? 0.0f : _594;
    uint _598 = asuint(_597);
    float _599 = 255.0f * _507;
    float _602 = _577 * _584;
    float _604 = (_580 || _587) ? 0.0f : _602;
    uint _605 = asuint(_604);
    uint _607 = uint((_507 == 0.0f) ? 0.0f : _599);
    uint _609 = (_607 << 8u) | uint((_505 == 0.0f) ? 0.0f : _591);
    uint _678 = kMatFlags[_544];
    uint _677 = (_544 == 27u) ? 135184u : ((_544 == 26u || _544 >= 30u) ? 0u : _607);
    float _693 = c_12 + 1.0f;
    float _694 = 1.0f - _503;
    uint _695 = asuint(_694);
    float _696 = _693 - heap_Texture2D_float4(min(table_slot(_136 + 3520u), 999999u)).Load(int3(uint2(_373, _332), 0u)).x;
    uint _697 = 128u & _678;
    float _698 = 1.0f / _696;
    float _699 = _241 * _698;
    float _703 = ((_241 == 0.0f) || (_698 == 0.0f)) ? 0.0f : _699;
    float _704 = _703 * _449;
    bool _705 = _703 == 0.0f;
    float _708 = (_705 || (_449 == 0.0f)) ? 0.0f : _704;
    float _710 = _703 * _451;
    float _713 = (_705 || (_451 == 0.0f)) ? 0.0f : _710;
    float _715 = _703 * _453;
    float _718 = (_705 || (_453 == 0.0f)) ? 0.0f : _715;
    bool _720 = 0u == _697;
    uint _734 = 9216u & _678;
    uint _736 = _720 ? _734 : asuint(_453);
    float4 _737 = 0.0f;
    if (_720)
    {
        _737 = heap_Texture2D_float4(min(table_slot(_136 + 3008u), 999999u)).Load(int3(uint2(_373, _332), 0u));
    }
    uint _745 = _720 ? asuint(_737.y) : _697;
    uint _746 = _720 ? asuint(_737.z) : 0u;
    uint _747 = _720 ? asuint(_737.w) : 0u;
    bool _748 = 0u == _736;
    uint _751 = (_720 && _748) ? (5u & _678) : _736;
    bool _752 = 5u == _751;
    uint _760 = (_720 && (_748 && (!_752))) ? (32769u & _678) : _751;
    bool _761 = 32769u == _760;
    uint _766 = (_720 && (_748 && (_752 ? false : _761))) ? _678 : ((_720 && (_748 && _752)) ? _678 : 0u);
    uint _811;
    uint _812;
    if (_720 ? (_748 ? (_752 || _761) : true) : true)
    {
        _811 = _760;
        _812 = _766;
    }
    else
    {
        uint _770 = 3u & _678;
        bool _771 = 3u == _770;
        uint _772 = _771 ? _678 : _766;
        uint _7592;
        uint _7598;
        if (_771)
        {
            _7592 = _770;
            _7598 = _772;
        }
        else
        {
            uint _773 = 4097u & _678;
            bool _774 = 4097u == _773;
            uint _775 = _774 ? _678 : _772;
            uint _7591;
            uint _7597;
            if (_774)
            {
                _7591 = _773;
                _7597 = _775;
            }
            else
            {
                uint _776 = 12u & _678;
                bool _777 = 12u == _776;
                uint _778 = 16u | _678;
                uint _779 = _777 ? _778 : _776;
                bool _781 = 0.0f < asfloat(_747);
                uint _788 = _777 ? ((_720 && (_748 && (_752 ? false : (_761 ? false : (_777 && _781))))) ? _779 : _678) : _775;
                uint _7590;
                uint _7596;
                if (_777)
                {
                    _7590 = _779;
                    _7596 = _788;
                }
                else
                {
                    uint _789 = 10u & _678;
                    bool _790 = 10u == _789;
                    uint _791 = _790 ? _778 : _789;
                    uint _7589;
                    uint _7595;
                    if (_790)
                    {
                        _7589 = _791;
                        _7595 = _790 ? ((_720 && (_748 && (_752 ? false : (_761 ? false : (_790 && _781))))) ? _791 : _678) : _788;
                    }
                    else
                    {
                        uint _799 = 32832u & _678;
                        uint _7588;
                        uint _7594;
                        if (32832u != _799)
                        {
                            uint _801 = 21009u & _678;
                            uint _7587;
                            uint _7593;
                            if (0u == _801)
                            {
                                _7587 = _778;
                                _7593 = (_720 && (_748 && (_752 ? false : (_761 ? false : ((0u != _678) && _781))))) ? _778 : _678;
                            }
                            else
                            {
                                _7587 = _801;
                                _7593 = _678;
                            }
                            _7588 = _7587;
                            _7594 = _7593;
                        }
                        else
                        {
                            _7588 = _799;
                            _7594 = _678;
                        }
                        _7589 = _7588;
                        _7595 = _7594;
                    }
                    _7590 = _7589;
                    _7596 = _7595;
                }
                _7591 = _7590;
                _7597 = _7596;
            }
            _7592 = _7591;
            _7598 = _7597;
        }
        _811 = _7592;
        _812 = _7598;
    }
    bool _841 = _720 && (!_748);
    uint _845 = 8192u & _678;
    uint _847 = _841 ? _845 : 0u;
    uint _850 = _841 ? uint(asfloat(_841 ? asuint(mad(_341, _374, _431)) : _811)) : _811;
    uint _861 = _526;
    float4 _862 = 0.0f;
    if (_841)
    {
        _861 = asuint(heap_Buffer_float4(min(table_slot(_136 + 416u), 999999u)).Load(min(_850 >> 5u, 134217727u)).x);
        _862 = heap_Texture2D_float4(min(table_slot(_136 + 3488u), 999999u)).Load(int3(uint2(_373, _332), 0u));
    }
    uint _875 = _841 ? asuint(_862.w) : 0u;
    uint _877 = _841 ? ((_841 ? (1u << (_850 & 31u)) : _811) & _861) : _811;
    float _878 = asfloat(_841 ? asuint(_862.x) : _504);
    float _879 = 255.0f * _878;
    float _884 = asfloat(_841 ? asuint(_862.y) : _506);
    float _885 = 255.0f * _884;
    float _890 = asfloat(_841 ? asuint(_862.z) : _508);
    float _891 = 255.0f * _890;
    float _897 = 1.0f - asfloat(_875);
    uint _899 = _841 ? asuint(_897) : 0u;
    uint _908 = _841 ? (((_841 ? uint(asfloat(_841 ? asuint((_884 == 0.0f) ? 0.0f : _885) : _506)) : _506) << 8u) | (_841 ? uint(asfloat(_841 ? asuint((_878 == 0.0f) ? 0.0f : _879) : _504)) : _504)) : _504;
    float _934 = asfloat(_841 ? asuint(mad(0.0004884005174972116947174072265625f, asfloat(_841 ? asuint(float(_841 ? (4095u & _908) : _504)) : _504), -1.0f)) : _504);
    float _936 = 1.0f - abs(_934);
    float _939 = asfloat(_841 ? asuint(mad(0.0004884005174972116947174072265625f, asfloat(_841 ? asuint(float(_841 ? (((_841 ? (((_841 ? uint(asfloat(_841 ? asuint((_890 == 0.0f) ? 0.0f : _891) : _508)) : _506) << 16u) | _908) : _506) >> 12u) & 4095u) : _506)) : _506), -1.0f)) : _506);
    float _943 = asfloat(_841 ? asuint(_936) : _508) - abs(_939);
    uint _945 = _841 ? asuint(_943) : _812;
    float _946 = asfloat(_945);
    float _947 = (-0.0f) - _946;
    float _958 = asfloat(_841 ? asuint(clamp(((asuint(_947) & 2147483647u) == 0u) ? _947 : max(_947, _947), 0.0f, 1.0f)) : _508);
    float _959 = (-0.0f) - _958;
    float _965 = asfloat(_841 ? asuint((_720 && (_748 ? false : (0.0f <= _939))) ? _959 : _958) : _452) + _939;
    uint _972 = _841 ? asuint((_720 && (_748 ? false : (0.0f <= _934))) ? _959 : _958) : _508;
    float _973 = asfloat(_841 ? asuint(_965) : _506);
    float _974 = _973 * _973;
    bool _975 = _973 == 0.0f;
    float _980 = asfloat(_972) + _934;
    uint _982 = _841 ? asuint(_980) : 0u;
    float _983 = asfloat(_982);
    uint _991 = _841 ? asuint(mad(_946, _946, asfloat(_841 ? asuint(mad(_983, _983, asfloat(_841 ? asuint(_975 ? 0.0f : _974) : _452))) : _452))) : _452;
    uint _995 = _841 ? asuint(rsqrt(asfloat(_991))) : 0u;
    float _996 = asfloat(_995);
    float _997 = _973 * _996;
    bool _998 = _996 == 0.0f;
    uint _1002 = _841 ? asuint((_975 || _998) ? 0.0f : _997) : _504;
    float _1003 = _996 * _946;
    uint _1008 = _841 ? asuint((_998 || (_946 == 0.0f)) ? 0.0f : _1003) : 0u;
    float _1009 = _983 * _996;
    uint _1014 = _841 ? asuint(((_983 == 0.0f) || _998) ? 0.0f : _1009) : _506;
    bool _1015 = 0u == _847;
    bool _1017 = _720 && (_748 ? false : _1015);
    uint _1025 = _1017 ? (1u & (_1017 ? (_678 >> 10u) : _875)) : _995;
    uint _1027 = _1017 ? _590 : 0u;
    bool _1028 = 1u == _1025;
    bool _1031 = _720 && (_748 ? false : (_1015 && _1028));
    float _1032 = 255.0f * _501;
    float _1037 = 255.0f * _521;
    float _1042 = 255.0f * _519;
    uint _1050 = _1031 ? 1065353216u : 0u;
    uint _1061 = _1031 ? uint(asfloat(_1031 ? asuint((_521 == 0.0f) ? 0.0f : _1037) : _522)) : _695;
    uint _1063 = _1031 ? 0u : asuint(_501);
    uint _1073 = _1031 ? (((_1031 ? (_1061 << 8u) : _522) & 1792u) | (_1031 ? uint(asfloat(_1031 ? asuint((_519 == 0.0f) ? 0.0f : _1042) : _520)) : _520)) : _522;
    float _1077 = 1.0f - asfloat(_747);
    uint _1078 = asuint(_1077);
    uint _1086 = _1031 ? ((_720 && (_748 ? false : (_1015 && (_1028 && (0u == (_1031 ? (8u & _1061) : _520)))))) ? _524 : 0u) : _520;
    bool _1087 = 2047u != _1073;
    bool _1111 = _720 && (_748 ? false : (_1015 && (_1028 && _1087)));
    float3 _1131 = 0.0f;
    float3 _1156 = 0.0f;
    if (_1111)
    {
        uint _1097 = table_slot(_136 + 992u);
        uint _1107 = slot_shift(_1097);
        ByteAddressBuffer b_1098 = heap_ByteAddressBuffer(min(_1097, 999999u));
        uint _1115 = _1073 * 32u;
        _1131 = asfloat(b_1098.Load3(shifted_off(_1115, _1107)));
        _1156 = asfloat(b_1098.Load3(shifted_off(_1115 + 12u, _1107)));
    }
    uint _1140 = _1111 ? asuint(_1131.z) : 0u;
    uint _1159 = _1111 ? asuint(_1156.x) : (_1031 ? 0u : (_1017 ? 0u : _982));
    uint _1162 = _1111 ? asuint(_1156.y) : (_1031 ? 0u : _1025);
    uint _1165 = _1111 ? asuint(_1156.z) : (_1031 ? 1065353216u : _847);
    float _1166 = asfloat(_1111 ? asuint(_1131.y) : 0u);
    float _1167 = asfloat(_1162);
    float _1168 = _1166 * _1167;
    bool _1169 = _1166 == 0.0f;
    bool _1170 = _1167 == 0.0f;
    float _1175 = asfloat(_1111 ? asuint(_1131.x) : 0u);
    float _1176 = asfloat(_1159);
    float _1181 = asfloat(_1140);
    float _1182 = asfloat(_1165);
    uint _1186 = _1111 ? asuint(mad(_1181, _1182, asfloat(_1111 ? asuint(mad(_1175, _1176, asfloat(_1111 ? asuint((_1169 || _1170) ? 0.0f : _1168) : _1027))) : _1027))) : _1027;
    float _1188 = (-0.0f) - asfloat(_1186);
    float _1198 = asfloat(_1111 ? asuint(mad(_1167, _1188, _1166)) : 0u);
    float _1199 = _1198 * _1198;
    bool _1200 = _1198 == 0.0f;
    float _1204 = asfloat(_1111 ? asuint(mad(_1176, _1188, _1175)) : _1050);
    float _1209 = asfloat(_1111 ? asuint(mad(_1182, _1188, _1181)) : _1063);
    float _1218 = asfloat(_1111 ? asuint(rsqrt(asfloat(_1111 ? asuint(mad(_1209, _1209, asfloat(_1111 ? asuint(mad(_1204, _1204, asfloat(_1111 ? asuint(_1200 ? 0.0f : _1199) : _1050))) : _1050))) : _1050))) : 0u);
    float _1219 = _1204 * _1218;
    bool _1221 = _1218 == 0.0f;
    uint _1225 = _1111 ? asuint(((_1204 == 0.0f) || _1221) ? 0.0f : _1219) : _1050;
    float _1226 = _1182 * _1175;
    float _1233 = _1198 * _1218;
    uint _1237 = _1111 ? asuint((_1200 || _1221) ? 0.0f : _1233) : 0u;
    float _1238 = _1167 * _1181;
    float _1244 = _1209 * _1218;
    uint _1249 = _1111 ? asuint(((_1209 == 0.0f) || _1221) ? 0.0f : _1244) : _1063;
    float _1251 = (-0.0f) - asfloat(_1111 ? asuint(((_1182 == 0.0f) || (_1175 == 0.0f)) ? 0.0f : _1226) : _1050);
    float _1256 = (-0.0f) - asfloat(_1111 ? asuint((_1170 || (_1181 == 0.0f)) ? 0.0f : _1238) : 0u);
    float _1260 = _1176 * _1166;
    float _1266 = asfloat(_1111 ? asuint(mad(_1176, _1181, _1251)) : _1050);
    float _1267 = _1266 * _1266;
    bool _1268 = _1266 == 0.0f;
    float _1273 = (-0.0f) - asfloat(_1111 ? asuint(((_1176 == 0.0f) || _1169) ? 0.0f : _1260) : 0u);
    uint _1276 = _1111 ? asuint(mad(_1167, _1175, _1273)) : 0u;
    float _1277 = asfloat(_1111 ? asuint(mad(_1182, _1166, _1256)) : 0u);
    float _1282 = asfloat(_1276);
    uint _1286 = _1111 ? asuint(mad(_1282, _1282, asfloat(_1111 ? asuint(mad(_1277, _1277, asfloat(_1111 ? asuint(_1268 ? 0.0f : _1267) : 0u))) : 0u))) : 0u;
    uint _1290 = _1111 ? asuint(rsqrt(asfloat(_1286))) : 0u;
    float _1291 = asfloat(_1290);
    float _1292 = _1277 * _1291;
    bool _1294 = _1291 == 0.0f;
    uint _1298 = _1111 ? asuint(((_1277 == 0.0f) || _1294) ? 0.0f : _1292) : 0u;
    float _1299 = _1266 * _1291;
    uint _1303 = _1111 ? asuint((_1268 || _1294) ? 0.0f : _1299) : _1050;
    float _1304 = _1282 * _1291;
    uint _1309 = _1111 ? asuint(((_1282 == 0.0f) || _1294) ? 0.0f : _1304) : 0u;
    uint _1443;
    uint _1444;
    uint _1445;
    uint _1446;
    uint _1447;
    uint _1448;
    uint _1449;
    if (_720 ? (_748 || (_1015 ? (_1028 ? (_1087 ? (!(1.0f > _523)) : true) : true) : true)) : true)
    {
        _1443 = _991;
        _1444 = _1111 ? _598 : (_1031 ? _598 : (_1017 ? _678 : _945));
        _1445 = _1286;
        _1446 = _1111 ? _605 : (_1031 ? _605 : 0u);
        _1447 = _1111 ? _590 : (_1031 ? _590 : (_1017 ? _605 : 0u));
        _1448 = _1276;
        _1449 = _1186;
    }
    else
    {
        float2 _1346_zw = asfloat(b_5568.Load2((min(base_5568 + 48u, 2147483584u) & ~3u) + 8u));
        float _1347 = _1346_zw.x;
        float _1348 = _1346_zw.y;
        float _1362 = 1.0f - _523;
        float _1364 = asfloat(_745);
        float _1365 = _1348 * _1364;
        bool _1366 = _1348 == 0.0f;
        float _1370 = asfloat(_746);
        float _1371 = _1348 * _1370;
        float4 _1378 = heap_Texture2D_float4(min(table_slot(_136 + 1472u), 999999u)).SampleLevel(_61, float2((_1366 || (_1364 == 0.0f)) ? 0.0f : _1365, (_1366 || (_1370 == 0.0f)) ? 0.0f : _1371), 0.0f);
        float _1382 = mad(_1378.y, 2.0f, -1.0f);
        float _1384 = mad(_1378.x, 2.0f, -1.0f);
        float _1385 = _1347 * _1382;
        bool _1386 = _1347 == 0.0f;
        float _1389 = (_1386 || (_1382 == 0.0f)) ? 0.0f : _1385;
        float _1390 = _1347 * _1384;
        float _1393 = (_1386 || (_1384 == 0.0f)) ? 0.0f : _1390;
        float _1394 = asfloat(_1303);
        float _1395 = _1389 * _1394;
        bool _1396 = _1389 == 0.0f;
        float _1400 = asfloat(_1298);
        float _1401 = _1389 * _1400;
        float _1405 = asfloat(_1309);
        float _1406 = _1389 * _1405;
        float _1411 = mad(_1393, asfloat(_1237), (_1396 || (_1394 == 0.0f)) ? 0.0f : _1395);
        float _1417 = mad(_1411, _1362, _604);
        float _1419 = mad(mad(_1393, asfloat(_1225), (_1396 || (_1400 == 0.0f)) ? 0.0f : _1401), _1362, _589);
        float _1420 = mad(mad(_1393, asfloat(_1249), (_1396 || (_1405 == 0.0f)) ? 0.0f : _1406), _1362, _597);
        float _1422 = _1417 * _1417;
        bool _1423 = _1417 == 0.0f;
        float _1427 = rsqrt(mad(_1420, _1420, mad(_1419, _1419, _1423 ? 0.0f : _1422)));
        float _1428 = _1419 * _1427;
        bool _1430 = _1427 == 0.0f;
        float _1434 = _1417 * _1427;
        float _1438 = _1420 * _1427;
        _1443 = asuint(_1417);
        _1444 = asuint(((_1420 == 0.0f) || _1430) ? 0.0f : _1438);
        _1445 = asuint(_1411);
        _1446 = asuint((_1423 || _1430) ? 0.0f : _1434);
        _1447 = asuint(((_1419 == 0.0f) || _1430) ? 0.0f : _1428);
        _1448 = asuint(_1420);
        _1449 = asuint(_1362);
    }
    float _1451 = asfloat(_1446);
    float _1452 = asfloat(_1002) - _1451;
    float _1456 = asfloat(_1447);
    float _1457 = asfloat(_1014) - _1456;
    uint _1459 = _1031 ? asuint(_1457) : _524;
    float _1461 = asfloat(_1444);
    float _1462 = asfloat(_1008) - _1461;
    uint _1464 = _1031 ? asuint(_1462) : _861;
    float _1465 = asfloat(_1086);
    float _1469 = asfloat(_899);
    uint _1472 = _1031 ? asuint(mad(asfloat(_1031 ? asuint(_1452) : _1002), _1469, _1451)) : _1446;
    uint _1481 = _1031 ? _598 : (_1017 ? _598 : _972);
    float _1483 = asfloat(_1472);
    float _1484 = _1483 * _1483;
    bool _1485 = _1483 == 0.0f;
    float _1489 = asfloat(_1031 ? asuint(mad(asfloat(_1459), _1469, _1456)) : _1447);
    float _1494 = asfloat(_1031 ? asuint(mad(asfloat(_1464), _1469, _1461)) : _1444);
    uint _1502 = _1031 ? asuint(rsqrt(asfloat(_1031 ? asuint(mad(_1494, _1494, asfloat(_1031 ? asuint(mad(_1489, _1489, asfloat(_1031 ? asuint(_1485 ? 0.0f : _1484) : _1443))) : _1443))) : _1443))) : _1443;
    float _1503 = asfloat(_1502);
    float _1504 = _1503 * _1489;
    bool _1505 = _1503 == 0.0f;
    uint _1510 = _1031 ? asuint((_1505 || (_1489 == 0.0f)) ? 0.0f : _1504) : _1014;
    float _1511 = _1503 * _1494;
    uint _1516 = _1031 ? asuint((_1505 || (_1494 == 0.0f)) ? 0.0f : _1511) : _1008;
    float _1517 = _1503 * _1483;
    uint _1521 = _1031 ? asuint((_1505 || _1485) ? 0.0f : _1517) : _1002;
    uint _1522 = 1u | _678;
    uint _1523 = _1031 ? _1522 : _1444;
    bool _1529 = _720 && (_748 ? false : (_1015 && (_1028 && ((0.01960784383118152618408203125f < _1465) && _1087))));
    float3 _1566 = 0.0f;
    if (_1529)
    {
        _1566 = asfloat(b_5568.Load3(min(base_5568 + 80u, 2147483584u) & ~3u));
    }
    float _1567 = _1566.x;
    float _1568 = _1566.y;
    float _1569 = _1566.z;
    float _1570 = asfloat(_1529 ? asuint(mad(asfloat(_746), 2.0f, -1.0f)) : _1073);
    float _1571 = _1570 * _1570;
    float _1576 = asfloat(_1237);
    float _1577 = asfloat(_1529 ? asuint(mad(asfloat(_745), 2.0f, -1.0f)) : _1481);
    float _1578 = _1576 * _1577;
    bool _1580 = _1577 == 0.0f;
    float _1585 = asfloat(_1225);
    float _1586 = _1585 * _1577;
    float _1592 = asfloat(_1249);
    float _1593 = _1592 * _1577;
    float _1622 = asfloat(_1529 ? asuint(mad(asfloat(_1303), _1570, asfloat(_1529 ? asuint(((_1576 == 0.0f) || _1580) ? 0.0f : _1578) : _746))) : _746);
    float _1623 = _1622 * _1622;
    float _1628 = asfloat(_1529 ? asuint(mad(asfloat(_1298), _1570, asfloat(_1529 ? asuint(((_1585 == 0.0f) || _1580) ? 0.0f : _1586) : _1523))) : _1523);
    float _1633 = asfloat(_1529 ? asuint(sqrt(asfloat(_1529 ? asuint(mad(_1577, _1577, asfloat(_1529 ? asuint((_1570 == 0.0f) ? 0.0f : _1571) : _745))) : _745))) : _745);
    float _1634 = _1567 * _1633;
    float _1642 = asfloat(_1529 ? asuint(mad(asfloat(_1309), _1570, asfloat(_1529 ? asuint(((_1592 == 0.0f) || _1580) ? 0.0f : _1593) : _1459))) : _1459);
    float _1655 = asfloat(_1529 ? asuint(log2(asfloat(_1529 ? asuint(clamp(((_1567 == 0.0f) || (_1633 == 0.0f)) ? 0.0f : _1634, 0.0f, 1.0f)) : _1073))) : _1073);
    float _1656 = _1569 * _1655;
    float _1663 = (-0.0f) - _1622;
    float _1664 = asfloat(_1529 ? asuint(rsqrt(asfloat(_1529 ? asuint(mad(_1642, _1642, asfloat(_1529 ? asuint(mad(_1628, _1628, asfloat(_1529 ? asuint((_1622 == 0.0f) ? 0.0f : _1623) : _1249))) : _1249))) : _1249))) : _1502);
    float _1665 = (-0.0f) - _1167;
    float _1673 = (-0.0f) - _1628;
    float _1674 = (-0.0f) - _1176;
    float _1678 = (-0.0f) - _1642;
    float _1679 = (-0.0f) - _1182;
    float _1683 = asfloat(_1529 ? asuint(mad(_1663, _1664, _1665)) : _746);
    float _1684 = _1568 * _1683;
    bool _1685 = _1568 == 0.0f;
    float _1694 = asfloat(_1529 ? asuint(mad(_1673, _1664, _1674)) : _1249);
    float _1695 = _1568 * _1694;
    float _1704 = asfloat(_1529 ? asuint(mad(_1678, _1664, _1679)) : _1459);
    float _1705 = _1568 * _1704;
    float _1715 = (-0.0f) - asfloat(_1529 ? asuint(exp2(asfloat(_1529 ? asuint(((_1569 == 0.0f) || (_1655 == 0.0f)) ? 0.0f : _1656) : _1073))) : _1073);
    uint _1720 = _1529 ? asuint(mad(_1715, asfloat(_1529 ? asuint((_1685 || (_1683 == 0.0f)) ? 0.0f : _1684) : _1523), asfloat(_1529 ? asuint(mad(_1568, _1683, _1167)) : _1162))) : _1162;
    uint _1721 = 2053u | _678;
    uint _1728 = _1529 ? asuint(mad(_1715, asfloat(_1529 ? asuint((_1685 || (_1694 == 0.0f)) ? 0.0f : _1695) : _745), asfloat(_1529 ? asuint(mad(_1568, _1694, _1176)) : _1159))) : _1159;
    uint _1734 = _1529 ? asuint(mad(_1715, asfloat(_1529 ? asuint((_1685 || (_1704 == 0.0f)) ? 0.0f : _1705) : _746), asfloat(_1529 ? asuint(mad(_1568, _1704, _1182)) : _1165))) : _1165;
    float _1735 = asfloat(_1720);
    float _1736 = _1735 * _1735;
    float _1742 = asfloat(_1728);
    float _1747 = asfloat(_1734);
    float _1757 = asfloat(_1529 ? asuint(rsqrt(asfloat(_1529 ? asuint(mad(_1747, _1747, asfloat(_1529 ? asuint(mad(_1742, _1742, asfloat(_1529 ? asuint((_1735 == 0.0f) ? 0.0f : _1736) : _1459))) : _1459))) : _1459))) : _1073);
    float _1758 = (-0.0f) - _604;
    uint _1761 = _1529 ? asuint(mad(_1735, _1757, _1758)) : _1502;
    float _1762 = (-0.0f) - _589;
    float _1766 = (-0.0f) - _597;
    uint _1769 = _1529 ? asuint(mad(_1747, _1757, _1766)) : _1073;
    uint _1774 = _1529 ? asuint(mad(asfloat(_1761), _1465, asfloat(_1529 ? _605 : _1459))) : _1459;
    uint _1779 = _1529 ? asuint(mad(asfloat(_1529 ? asuint(mad(_1742, _1757, _1762)) : _1249), _1465, asfloat(_1529 ? _590 : _746))) : _746;
    float _1785 = asfloat(_1774);
    float _1786 = _1785 * _1785;
    bool _1787 = _1785 == 0.0f;
    float _1791 = asfloat(_1779);
    float _1796 = asfloat(_1529 ? asuint(mad(asfloat(_1769), _1465, asfloat(_1529 ? _598 : _745))) : _745);
    uint _1800 = _1529 ? asuint(mad(_1796, _1796, asfloat(_1529 ? asuint(mad(_1791, _1791, asfloat(_1529 ? asuint(_1787 ? 0.0f : _1786) : _1249))) : _1249))) : _1249;
    float _1801 = asfloat(_1800);
    uint _1804 = _1529 ? asuint(rsqrt(_1801)) : _1086;
    float _1805 = asfloat(_1804);
    float _1806 = _1791 * _1805;
    bool _1808 = _1805 == 0.0f;
    float _1813 = _1785 * _1805;
    float _1818 = _1796 * _1805;
    bool _1827 = _720 && (_748 ? false : (!_1015));
    float _1828 = 255.0f * _1805;
    uint _1833 = 16u | _678;
    uint _1834 = _1827 ? _1833 : (_1529 ? _1721 : _1523);
    bool _1841 = _720 && (_748 ? false : (_1015 ? false : (0u != _877)));
    uint _1843 = _1827 ? (_1841 ? _899 : 0u) : _1804;
    uint _1846 = _1827 ? (((_1827 ? uint(asfloat(_1827 ? asuint(_1808 ? 0.0f : _1828) : _1804)) : _1769) & 128u) | _877) : _1769;
    bool _1850 = _720 && (_748 ? false : (_1015 ? false : (0u != _1846)));
    float _1851 = 255.0f * _1801;
    uint _1855 = _1850 ? asuint((_1801 == 0.0f) ? 0.0f : _1851) : _677;
    uint _1858 = _1850 ? uint(asfloat(_1855)) : _677;
    uint _1861 = _1850 ? ((_1858 >> 6u) & 1u) : (_1827 ? 0u : (_1031 ? (((_1031 ? uint(asfloat(_1031 ? asuint((_501 == 0.0f) ? 0.0f : _1032) : _695)) : _695) >> 6u) & 1u) : (_1017 ? 0u : _875)));
    uint _1862 = _1827 ? _1078 : (_1031 ? _1078 : _695);
    float _1865 = asfloat(_1521) - _604;
    float _1869 = asfloat(_1510) - _589;
    float _1873 = asfloat(_1516) - _597;
    uint _1876 = _1841 ? _899 : (_1827 ? 0u : (_1031 ? _899 : _1728));
    float _1877 = asfloat(_1843);
    uint _1881 = _1841 ? asuint(mad(_1877, asfloat(_1841 ? asuint(_1865) : _1858), _604)) : _1858;
    uint _1885 = _1841 ? asuint(mad(_1877, asfloat(_1841 ? asuint(_1869) : _1846), _589)) : _1846;
    uint _1889 = _1841 ? asuint(mad(_1877, asfloat(_1841 ? asuint(_1873) : _1774), _597)) : _1843;
    float _1890 = asfloat(_1881);
    float _1891 = _1890 * _1890;
    bool _1892 = _1890 == 0.0f;
    float _1896 = asfloat(_1885);
    float _1901 = asfloat(_1889);
    uint _1905 = _1841 ? asuint(mad(_1901, _1901, asfloat(_1841 ? asuint(mad(_1896, _1896, asfloat(_1841 ? asuint(_1892 ? 0.0f : _1891) : _1464))) : _1464))) : _1464;
    float _1906 = asfloat(_1905);
    uint _1909 = _1841 ? asuint(rsqrt(_1906)) : _1774;
    float _1910 = asfloat(_1909);
    float _1911 = _1910 * _1896;
    bool _1912 = _1910 == 0.0f;
    uint _1917 = _1841 ? asuint((_1912 || (_1896 == 0.0f)) ? 0.0f : _1911) : _1510;
    float _1918 = _1910 * _1890;
    uint _1922 = _1841 ? asuint((_1912 || _1892) ? 0.0f : _1918) : _1521;
    float _1923 = _1910 * _1901;
    uint _1928 = _1841 ? asuint((_1912 || (_1901 == 0.0f)) ? 0.0f : _1923) : _1516;
    uint _1929 = _1827 ? _598 : (_1529 ? asuint(((_1796 == 0.0f) || _1808) ? 0.0f : _1818) : _1481);
    uint _1930 = _1827 ? _605 : (_1529 ? asuint((_1787 || _1808) ? 0.0f : _1813) : (_1031 ? _605 : _1447));
    uint _1931 = _1827 ? _590 : (_1529 ? asuint(((_1791 == 0.0f) || _1808) ? 0.0f : _1806) : (_1031 ? _590 : _1449));
    uint _1934 = _841 ? (1024u & _1834) : asuint(_577);
    uint _1936 = _841 ? (_1934 | _877) : _590;
    bool _1937 = 0u != _1936;
    bool _1939 = _720 && (_748 ? false : _1937);
    uint _1940 = _1939 ? _1078 : _1936;
    uint _1946 = _1939 ? ((_720 && (_748 ? false : (_1937 && (0u != _1934)))) ? _1940 : _1862) : _1862;
    uint _1988;
    uint _1989;
    uint _1990;
    uint _1991;
    uint _1992;
    if (_720 ? (_748 || (_1937 ? (!(0u != _1861)) : true)) : true)
    {
        _1988 = _1934;
        _1989 = _1940;
        _1990 = _1929;
        _1991 = _1930;
        _1992 = _1931;
    }
    else
    {
        float _1953 = asfloat(_1930);
        float _1954 = asfloat(_1922) - _1953;
        float _1956 = asfloat(_1931);
        float _1957 = asfloat(_1917) - _1956;
        float _1958 = asfloat(_1876);
        float _1959 = mad(_1958, _1954, _1953);
        float _1961 = asfloat(_1929);
        float _1962 = asfloat(_1928) - _1961;
        float _1963 = mad(_1958, _1957, _1956);
        float _1964 = _1959 * _1959;
        bool _1965 = _1959 == 0.0f;
        float _1967 = mad(_1958, _1962, _1961);
        float _1969 = mad(_1967, _1967, mad(_1963, _1963, _1965 ? 0.0f : _1964));
        float _1971 = rsqrt(_1969);
        float _1973 = _1971 * _1963;
        bool _1974 = _1971 == 0.0f;
        float _1979 = _1971 * _1959;
        float _1983 = _1971 * _1967;
        _1988 = asuint(_1971);
        _1989 = asuint(_1969);
        _1990 = asuint((_1974 || (_1967 == 0.0f)) ? 0.0f : _1983);
        _1991 = asuint((_1974 || _1965) ? 0.0f : _1979);
        _1992 = asuint((_1974 || (_1963 == 0.0f)) ? 0.0f : _1973);
    }
    uint _1993 = _841 ? _1990 : _598;
    uint _1994 = _841 ? _1991 : _605;
    uint _1995 = _841 ? _1992 : _1989;
    uint _1996 = _720 ? 0u : _1889;
    uint _1997 = _720 ? 1065353216u : _1885;
    uint _1998 = _720 ? _1834 : _678;
    bool _2000 = !_720;
    float _2007 = asfloat(_2000 ? asuint(mad(_1910, 2.0f, -1.0f)) : _877);
    float _2009 = 1.0f - abs(_2007);
    float _2012 = asfloat(_2000 ? asuint(mad(_1906, 2.0f, -1.0f)) : _1996);
    float _2016 = asfloat(_2000 ? asuint(_2009) : _1997) - abs(_2012);
    float _2019 = asfloat(_2000 ? asuint(_2016) : _1997);
    float _2020 = (-0.0f) - _2019;
    float _2030 = asfloat(_2000 ? asuint(clamp(((asuint(_2020) & 2147483647u) == 0u) ? _2020 : max(_2020, _2020), 0.0f, 1.0f)) : _1909);
    float _2031 = (-0.0f) - _2030;
    float _2037 = asfloat(_2000 ? asuint((_720 ? false : (0.0f <= _2012)) ? _2031 : _2030) : _1905) + _2012;
    float _2045 = asfloat(_2000 ? asuint((_720 ? false : (0.0f <= _2007)) ? _2031 : _2030) : _1909) + _2007;
    float _2048 = asfloat(_2000 ? asuint(_2037) : _1996);
    float _2049 = _2048 * _2048;
    bool _2050 = _2048 == 0.0f;
    float _2054 = asfloat(_2000 ? asuint(_2045) : _877);
    uint _2062 = _2000 ? asuint(mad(_2019, _2019, asfloat(_2000 ? asuint(mad(_2054, _2054, asfloat(_2000 ? asuint(_2050 ? 0.0f : _2049) : _1909))) : _1909))) : _1909;
    float _2067 = asfloat(_2000 ? asuint(rsqrt(asfloat(_2062))) : _1905);
    float _2068 = _2054 * _2067;
    bool _2070 = _2067 == 0.0f;
    uint _2074 = _2000 ? asuint(((_2054 == 0.0f) || _2070) ? 0.0f : _2068) : (_720 ? 0u : _1988);
    float _2075 = _2048 * _2067;
    uint _2079 = _2000 ? asuint((_2050 || _2070) ? 0.0f : _2075) : _1996;
    float _2080 = _2067 * _2019;
    uint _2085 = _2000 ? asuint((_2070 || (_2019 == 0.0f)) ? 0.0f : _2080) : _1997;
    float _2086 = _409 - _713;
    float _2087 = _398 - _708;
    uint _2088 = asuint(_2087);
    float _2089 = _419 - _718;
    bool _2091 = _341 <= _431;
    bool _2092 = c_68.y <= _374;
    float _2093 = _2086 * _2086;
    float _2098 = sqrt(mad(_2089, _2089, mad(_2087, _2087, (_2086 == 0.0f) ? 0.0f : _2093)));
    bool _2099 = _2091 || _2092;
    uint _2100 = _2099 ? 0u : asuint(_431);
    uint _2101 = _370 + 16u;
    uint _2102 = _2099 ? 3296329728u : asuint(_2089);
    uint _2104 = _2099 ? _2101 : asuint(_449);
    uint _2105 = _2099 ? 0u : _1800;
    uint _2131 = b_144.Load(shifted_off(_370 + 136u, sh_144));
    uint3 l_hdr = b_144.Load3(shifted_off(_2101, sh_144));
    uint _2140 = l_hdr.x;
    uint _2150 = l_hdr.y;
    uint _2160 = l_hdr.z;
    bool _2162 = _2091 ? false : (!_2092);
    float _2170 = (-0.0f) - spvUnpackHalf2x16(_2131).x;
    float _2181 = 1.0f / asfloat(_2162 ? asuint(mad(spvUnpackHalf2x16(_2131 >> 16u).x, 1.0f, _2170)) : _2100);
    float _2184 = asfloat(_2162 ? asuint(mad(_2098, 1.0f, _2170)) : _375);
    float _2185 = asfloat(_2162 ? asuint(_2181) : _2100);
    float _2186 = _2184 * _2185;
    uint _6079;
    uint _6080;
    uint _6081;
    uint _6082;
    uint _6083;
    uint _6084;
    uint _6085;
    uint _6086;
    if ((_2160 & 268435456u) == 0u)
    {
        _6079 = _2104;
        _6080 = _609;
        _6081 = _435;
        _6082 = _437;
        _6083 = _373;
        _6084 = _332;
        _6085 = _2162 ? 3296329728u : _2102;
        _6086 = _2162 ? 1065353216u : _2105;
    }
    else
    {
        uint _2248 = _2162 ? asuint(heap_Texture2D_float4(min(table_slot(_136 + 1728u), 999999u)).Load(int3(uint2(_373, _332), 0u)).y) : _373;
        float2 _2250 = spvUnpackHalf2x16(_2150 >> 16u);
        float _2251 = _2250.x;
        float2 _2262 = spvUnpackHalf2x16(_2150);
        float _2263 = _2262.x;
        float _2268 = asfloat(_2162 ? asuint(float((b_144.Load(shifted_off(_370 + 64u, sh_144)) >> 24u) & 255u)) : _375);
        float _2269 = 0.0039215688593685626983642578125f * _2268;
        uint _2274 = _2162 ? asuint((_2268 == 0.0f) ? 0.0f : _2269) : _1761;
        float2 _2275 = spvUnpackHalf2x16(_2160);
        float _2276 = _2275.x;
        uint _2285 = _2162 ? ((_2091 ? false : (_2092 ? false : ((1.0f > asfloat(_1946)) && (1u == (_2162 ? (1u & (_2162 ? (_1998 >> 10u) : _2102)) : _2102))))) ? (_2162 ? (522239u & _1998) : _1946) : _1998) : _375;
        float _2290 = asfloat(_2162 ? asuint(rsqrt(asfloat(_2162 ? asuint(mad(_2276, _2276, asfloat(_2162 ? asuint(mad(_2263, _2263, asfloat(_2162 ? asuint(mad(_2251, _2251, 0.0f)) : _332))) : _332))) : _332))) : _332);
        uint _2296 = _2162 ? asuint(mad(_2290, _2263, 0.0f)) : _1779;
        float _2301 = asfloat(_2274);
        uint _2304 = _2162 ? asuint(mad(asfloat(_2162 ? asuint(mad(_2290, _2251, 0.0f)) : _2088), _2301, _409)) : _2088;
        float _2316 = asfloat(_2304) - _713;
        uint _2318 = _2162 ? asuint(_2316) : _410;
        float _2320 = asfloat(_2162 ? asuint(mad(asfloat(_2296), _2301, _398)) : _399) - _708;
        uint _2322 = _2162 ? asuint(_2320) : _747;
        float _2324 = asfloat(_2162 ? asuint(mad(asfloat(_2162 ? asuint(mad(_2290, _2276, 0.0f)) : _332), _2301, _419)) : _332) - _718;
        uint _2326 = _2162 ? asuint(_2324) : _1990;
        float _2331 = asfloat(_2318);
        float _2332 = _2331 * _2331;
        bool _2333 = _2331 == 0.0f;
        float _2343 = asfloat(_2322);
        uint _2349 = _2162 ? (1u & (_2162 ? (_2285 >> 7u) : _375)) : _375;
        bool _2351 = 1u == (_2162 ? (1u & (_2162 ? (_2285 >> 4u) : _399)) : _1881);
        float _2352 = asfloat(_2326);
        uint _2356 = _2162 ? asuint(mad(_2352, _2352, asfloat(_2162 ? asuint(mad(_2343, _2343, asfloat(_2162 ? asuint(_2333 ? 0.0f : _2332) : _420))) : _420))) : _420;
        bool _2357 = 1u == _2349;
        float _2358 = asfloat(_2356);
        uint _2361 = _2162 ? asuint(rsqrt(_2358)) : _2102;
        uint _2364 = _2162 ? asuint(sqrt(_2358)) : _1881;
        float _2365 = asfloat(_2361);
        float _2366 = _2352 * _2365;
        bool _2367 = _2352 == 0.0f;
        bool _2368 = _2365 == 0.0f;
        uint _2376 = _2162 ? (3u & _2248) : _399;
        float _2377 = _2343 * _2365;
        bool _2378 = _2343 == 0.0f;
        bool _2384 = 1u != _2376;
        float _2385 = _2331 * _2365;
        bool _2393 = _2091 ? false : (_2092 ? false : ((0u == (_2162 ? (128u & _1998) : _1881)) || (5u == (_2162 ? (7u & _2248) : _332))));
        uint _2395 = _2162 ? (_2393 ? _1995 : _2074) : _399;
        uint _2399 = _2162 ? (_2393 ? _1993 : _2085) : _2074;
        uint _2902;
        uint _2903;
        uint _2904;
        uint _2905;
        uint _2906;
        uint _2907;
        uint _2908;
        uint _2909;
        uint _2910;
        uint _2911;
        uint _2912;
        uint _2913;
        uint _2914;
        uint _2915;
        uint _2916;
        uint _2917;
        uint _2918;
        uint _2919;
        if ((_2140 & 261632u) == 261632u)
        {
            _2902 = _2104;
            _2903 = _2274;
            _2904 = _435;
            _2905 = _437;
            _2906 = _2162 ? asuint((_2378 || _2368) ? 0.0f : _2377) : _373;
            _2907 = _2162 ? asuint((_2333 || _2368) ? 0.0f : _2385) : _332;
            _2908 = _2349;
            _2909 = _1994;
            _2910 = _2356;
            _2911 = _2079;
            _2912 = _2085;
            _2913 = _2062;
            _2914 = _2304;
            _2915 = _2318;
            _2916 = _2361;
            _2917 = _2296;
            _2918 = _2322;
            _2919 = _2162 ? asuint((_2367 || _2368) ? 0.0f : _2366) : 0u;
        }
        else
        {
            uint _2410 = table_slot(_136 + 768u);
            uint _2411 = min(_2410, 999999u);
            uint _2420 = slot_shift(_2410);
            float _2422 = 1.0f / asfloat(_2364);
            float _2449 = asfloat(_2162 ? asuint(_2422) : _373);
            float _2450 = _2352 * _2449;
            bool _2451 = _2449 == 0.0f;
            uint _2455 = _2162 ? asuint((_2367 || _2451) ? 0.0f : _2450) : _435;
            float _2456 = _2331 * _2449;
            uint _2460 = _2162 ? asuint((_2333 || _2451) ? 0.0f : _2456) : _2104;
            float _2461 = _2343 * _2449;
            uint _2465 = _2162 ? asuint((_2378 || _2451) ? 0.0f : _2461) : _1994;
            float _2467 = 1.0f / asfloat(_2162 ? asuint((((953267991u | _2356) & 2147483647u) == 0u) ? asfloat(953267991u & _2356) : max(9.9999997473787516355514526367188e-05f, _2358)) : _420);
            float _2481 = asfloat(_2455);
            uint _2496 = _2162 ? ((12616645u * (((_2162 ? uint(_433) : _332) << 8u) >> 8u)) + 1013904223u) : _332;
            uint _2497 = (((_2140 >> 9u) & 511u) * 136u) + 96u;
            bool _2500 = _2091 ? false : (_2092 ? false : (0.9900000095367431640625f > abs(_2481)));
            float _2527 = asfloat(b_139.Load(shifted_off(_2497, sh_139)));
            float _2528 = asfloat(_2162 ? (_2500 ? 0u : 1065353216u) : _1761);
            float _2529 = asfloat(_2460);
            float _2530 = _2528 * _2529;
            bool _2531 = _2528 == 0.0f;
            bool _2532 = _2529 == 0.0f;
            float _2537 = asfloat(_2162 ? (_2500 ? 1065353216u : 0u) : _2085);
            float _2538 = _2529 * _2537;
            uint _2547 = 1013904223u + ((heap_ByteAddressBuffer(_2411).Load(shifted_off(1520u, _2420)) & 16777215u) * 12616645u);
            uint _2551 = (_2547 << 8u) >> 8u;
            uint _2554 = _2162 ? ((((_2496 << 8u) >> 8u) * _2551) + (_2162 ? ((12616645u * (((_2162 ? uint(_436) : _437) << 8u) >> 8u)) + 1013904223u) : _375)) : _373;
            float _2555 = _2528 * _2481;
            bool _2556 = _2481 == 0.0f;
            uint _2562 = (_2554 << 8u) >> 8u;
            uint _2565 = _2162 ? ((_2562 * _2551) + _2496) : _332;
            float _2566 = asfloat(_2465);
            float _2568 = (-0.0f) - asfloat(_2162 ? asuint((_2531 || _2556) ? 0.0f : _2555) : _375);
            float _2572 = asfloat(_2162 ? asuint((_2532 || (_2537 == 0.0f)) ? 0.0f : _2538) : _2062);
            float _2573 = _2572 * _2572;
            uint _2579 = _2162 ? (_2554 >> 12u) : _747;
            float _2580 = asfloat(_2162 ? asuint(mad(spvUnpackHalf2x16(_430 >> 16u).x, 0.3333333432674407958984375f, 0.0f)) : _2088);
            float _2581 = _2527 * _2580;
            uint _2587 = _2162 ? asuint(((_2527 == 0.0f) || (_2580 == 0.0f)) ? 0.0f : _2581) : _2088;
            uint _2592 = _2162 ? ((_2562 * ((_2565 << 8u) >> 8u)) + _2547) : _410;
            float _2595 = asfloat(_2162 ? asuint(mad(_2537, _2566, _2568)) : _375);
            uint _2617 = _2162 ? ((_2162 ? (_2565 >> 12u) : _1761) ^ _2565) : _332;
            float _2618 = asfloat(_2162 ? asuint((_2531 || _2532) ? 0.0f : _2530) : _2079);
            float _2623 = asfloat(_2162 ? asuint((((1008981770u | _2587) & 2147483647u) == 0u) ? asfloat(1008981770u & _2587) : max(0.00999999977648258209228515625f, asfloat(_2587))) : _2088);
            float _2624 = _2623 * _2623;
            float _2635 = asfloat(_2162 ? asuint((_2623 == 0.0f) ? 0.0f : _2624) : _1761);
            float _2636 = asfloat(_2162 ? asuint(_2467) : _420);
            float _2637 = _2635 * _2636;
            uint _2643 = _2162 ? asuint(((_2635 == 0.0f) || (_2636 == 0.0f)) ? 0.0f : _2637) : _420;
            uint _2647 = ((_2162 ? ((_2162 ? (_2592 >> 12u) : _1779) ^ _2592) : _410) << 8u) >> 8u;
            uint _2650 = _2162 ? ((((_2617 << 8u) >> 8u) * _2647) + (_2162 ? (_2579 ^ _2554) : _373)) : _373;
            float _2656 = asfloat(_2162 ? asuint(rsqrt(asfloat(_2162 ? asuint(mad(_2618, _2618, asfloat(_2162 ? asuint(mad(_2595, _2595, asfloat(_2162 ? asuint((_2572 == 0.0f) ? 0.0f : _2573) : _2085))) : _2085))) : _2085))) : _2085);
            float _2657 = _2595 * _2656;
            bool _2659 = _2656 == 0.0f;
            float _2664 = _2618 * _2656;
            uint _2669 = _2162 ? asuint(((_2618 == 0.0f) || _2659) ? 0.0f : _2664) : _375;
            float _2672 = (-0.0f) - _2572;
            float _2673 = _2656 * _2672;
            float _2681 = asfloat(_2162 ? asuint(((_2595 == 0.0f) || _2659) ? 0.0f : _2657) : _332);
            float _2682 = _2681 * _2481;
            bool _2683 = _2681 == 0.0f;
            float _2688 = asfloat(_2669);
            float _2689 = _2688 * _2566;
            bool _2690 = _2688 == 0.0f;
            uint _2698 = _2162 ? asuint(float(_2162 ? (16777215u & _2650) : _2079)) : _1946;
            float _2699 = asfloat(_2162 ? asuint((_2659 || (_2672 == 0.0f)) ? 0.0f : _2673) : _373);
            float _2700 = _2699 * _2529;
            bool _2701 = _2699 == 0.0f;
            uint _2705 = _2162 ? asuint((_2701 || _2532) ? 0.0f : _2700) : _1761;
            uint _2708 = _2162 ? asuint(float(_2162 ? (16777215u & (_2162 ? ((((_2650 << 8u) >> 8u) * _2647) + _2617) : _410)) : _2088)) : _2102;
            float _2714 = (-0.0f) - asfloat(_2162 ? asuint((_2683 || _2556) ? 0.0f : _2682) : _2085);
            uint _2717 = _2162 ? asuint(mad(_2688, _2529, _2714)) : _437;
            float _2719 = (-0.0f) - asfloat(_2162 ? asuint((_2690 || (_2566 == 0.0f)) ? 0.0f : _2689) : _410);
            uint _2722 = _2162 ? asuint(mad(_2699, _2481, _2719)) : _2079;
            uint _2727 = _2162 ? asuint(mad(1.1920928955078125e-07f, asfloat(_2698), -1.0f)) : _2088;
            uint _2731 = _2162 ? asuint(mad(1.1920928955078125e-07f, asfloat(_2708), -1.0f)) : _410;
            float _2733 = (-0.0f) - asfloat(_2705);
            uint _2736 = _2162 ? asuint(mad(_2681, _2566, _2733)) : _2085;
            float _2737 = asfloat(_2727);
            float _2739 = asfloat(_2731);
            bool _2741 = abs(_2737) > abs(_2739);
            bool _2743 = _2091 ? false : (_2092 ? false : _2741);
            float _2744 = 1.0f / _2737;
            float _2747 = asfloat(_2743 ? asuint(_2744) : _2698);
            float _2748 = _2739 * _2747;
            uint _2754 = _2743 ? asuint(((_2739 == 0.0f) || (_2747 == 0.0f)) ? 0.0f : _2748) : _2731;
            float _2755 = asfloat(_2754);
            float _2756 = 0.785398185253143310546875f * _2755;
            uint _2761 = _2743 ? asuint((_2755 == 0.0f) ? 0.0f : _2756) : _2698;
            bool _2764 = _2091 ? false : (_2092 ? false : (!_2741));
            float _2765 = 1.0f / _2755;
            float _2768 = asfloat(_2764 ? asuint(_2765) : _2761);
            float _2769 = _2737 * _2768;
            uint _2781 = _2764 ? asuint(mad(asfloat(_2764 ? asuint(((_2737 == 0.0f) || (_2768 == 0.0f)) ? 0.0f : _2769) : _2727), -0.785398185253143310546875f, 1.57079637050628662109375f)) : _2761;
            uint _2782 = _2764 ? _2754 : _2727;
            float _2783 = asfloat(_2781);
            float _2784 = 0.15915493667125701904296875f * _2783;
            float _2790 = asfloat(_2782);
            float _2791 = asfloat(_2162 ? asuint(sqrt(asfloat(_2643))) : _2062);
            float _2792 = _2790 * _2791;
            uint _2798 = _2162 ? asuint(((_2790 == 0.0f) || (_2791 == 0.0f)) ? 0.0f : _2792) : _2062;
            float _2804 = (-0.0f) - asfloat(_2162 ? asuint(trunc(asfloat(_2162 ? asuint((_2783 == 0.0f) ? 0.0f : _2784) : _2754))) : _2754);
            float _2808 = asfloat(_2162 ? asuint(mad(_2783, 0.15915493667125701904296875f, _2804)) : _2754);
            float _2810 = _2808 - round(_2808);
            float _2812 = (_2808 == 0.0f) ? _2808 : _2810;
            float _2813 = _2812 * 6.283185482025146484375f;
            float _2816 = abs(_2812);
            float _2827 = asfloat(_2798);
            float _2828 = asfloat(_2162 ? asuint((_2816 == 0.5f) ? 0.0f : sin(_2813)) : _2781);
            float _2829 = _2827 * _2828;
            bool _2830 = _2827 == 0.0f;
            uint _2835 = _2162 ? asuint((_2830 || (_2828 == 0.0f)) ? 0.0f : _2829) : _2782;
            float _2836 = asfloat(_2162 ? asuint((_2816 == 0.25f) ? 0.0f : cos(_2813)) : _2754);
            float _2837 = _2827 * _2836;
            uint _2842 = _2162 ? asuint((_2830 || (_2836 == 0.0f)) ? 0.0f : _2837) : _1779;
            float _2843 = asfloat(_2835);
            float _2844 = (-0.0f) - _2843;
            float _2848 = asfloat(_2842);
            float _2849 = _2848 * _2699;
            bool _2850 = _2848 == 0.0f;
            float _2855 = (-0.0f) - _2848;
            float _2860 = _2848 * _2681;
            float _2865 = _2848 * _2688;
            uint _2873 = _2162 ? asuint(sqrt(asfloat(_2162 ? asuint(mad(_2855, _2848, asfloat(_2162 ? asuint(mad(_2844, _2843, 1.0f)) : _2754))) : _2754))) : _2754;
            float _2874 = asfloat(_2873);
            _2902 = _2460;
            _2903 = _2705;
            _2904 = _2455;
            _2905 = _2717;
            _2906 = _2162 ? asuint(mad(_2843, asfloat(_2717), asfloat(_2162 ? asuint(mad(_2874, _2566, asfloat(_2162 ? asuint((_2850 || _2701) ? 0.0f : _2849) : _373))) : _373))) : _373;
            _2907 = _2162 ? asuint(mad(_2843, asfloat(_2722), asfloat(_2162 ? asuint(mad(_2874, _2529, asfloat(_2162 ? asuint((_2850 || _2683) ? 0.0f : _2860) : _332))) : _332))) : _332;
            _2908 = _2669;
            _2909 = _2465;
            _2910 = _2643;
            _2911 = _2722;
            _2912 = _2736;
            _2913 = _2798;
            _2914 = _2835;
            _2915 = _2873;
            _2916 = _2708;
            _2917 = _2842;
            _2918 = _2579;
            _2919 = _2162 ? asuint(mad(_2843, asfloat(_2736), asfloat(_2162 ? asuint(mad(_2874, _2481, asfloat(_2162 ? asuint((_2850 || _2690) ? 0.0f : _2865) : 0u))) : 0u))) : 0u;
        }
        uint _2920 = _2162 ? 0u : _2905;
        bool _2921 = 65535u != _609;
        bool _2963 = _2091 ? false : (_2092 ? false : _2921);
        uint _2989 = _609;
        if (_2963)
        {
            uint _2932 = table_slot(_136 + 1344u);
            uint _2942 = slot_shift(_2932);
            uint _2951 = table_slot(_136 + 224u);
            uint _2961 = slot_shift(_2951);
            uint _2965 = (_609 * 48u) + 12u;
            uint _2979 = ((heap_ByteAddressBuffer(min(_2932, 999999u)).Load(shifted_off(_2965, _2942)) >> 16u) * 32u) + 24u;
            _2989 = heap_ByteAddressBuffer(min(_2951, 999999u)).Load(shifted_off(_2979, _2961));
        }
        uint _2994 = _2963 ? asuint(float((_2989 >> 24u) & 255u)) : _2904;
        uint _2997 = _2963 ? (4194304u & _2989) : _609;
        float _2998 = asfloat(_2994);
        float _2999 = 0.0039215688593685626983642578125f * _2998;
        uint _3003 = _2963 ? asuint((_2998 == 0.0f) ? 0.0f : _2999) : _2904;
        uint _3010 = _2963 ? ((_2091 ? false : (_2092 ? false : (_2921 && (0u == _2997)))) ? _3003 : 1028443341u) : _2920;
        float _3011 = asfloat(_2907);
        float _3012 = asfloat(_2162 ? (_2393 ? _1994 : _2079) : _2105);
        float _3013 = _3011 * _3012;
        float _3020 = asfloat(_2906);
        float _3021 = asfloat(_2395);
        float _3026 = asfloat(_2919);
        float _3027 = asfloat(_2399);
        float _3032 = asfloat(_2162 ? asuint(mad(_3026, _3027, asfloat(_2162 ? asuint(mad(_3020, _3021, asfloat(_2162 ? asuint(((_3011 == 0.0f) || (_3012 == 0.0f)) ? 0.0f : _3013) : _2908))) : _2908))) : _2908);
        bool _3033 = 0.0f > _3032;
        bool _3039 = _2091 ? false : (_2092 ? false : (_2351 ? (_2357 ? _3033 : (_2384 && _3033)) : (_2357 && _3033)));
        uint _3040 = _3039 ? 3184315597u : _2902;
        uint _3045 = _3039 ? asuint(mad(-0.100000001490116119384765625f, _3021, _708)) : asuint(_708);
        uint _3048 = _3039 ? asuint(mad(-0.100000001490116119384765625f, _3012, _713)) : asuint(_713);
        uint _3051 = _3039 ? asuint(mad(-0.100000001490116119384765625f, _3027, _718)) : asuint(_718);
        uint _3052 = _3039 ? 0u : _2997;
        bool _3053 = !_3033;
        bool _3059 = _2091 ? false : (_2092 ? false : (_2351 ? (_2357 ? _3053 : (_2384 ? _3053 : true)) : (_2357 ? _3053 : true)));
        float _3060 = 0.0024999999441206455230712890625f * _703;
        uint _3068 = _3059 ? ((_2091 ? false : (_2092 ? false : (1u == _2376))) ? 0u : (_3059 ? asuint(_705 ? 0.0f : _3060) : _3052)) : _3052;
        float _3079 = (((990057071u | _3068) & 2147483647u) == 0u) ? asfloat(990057071u & _3068) : max(0.00200000009499490261077880859375f, asfloat(_3068));
        uint _3081 = asuint(_3079);
        uint _3089 = _3059 ? asuint((((_3081 | _3010) & 2147483647u) == 0u) ? asfloat(_3081 & _3010) : max(_3079, asfloat(_3010))) : _3040;
        float _3095 = asfloat(_3089);
        uint _3099 = _3059 ? asuint(mad(_3095, _3027, asfloat(_3051))) : _3051;
        uint _3103 = _3059 ? asuint(mad(_3095, _3012, asfloat(_3048))) : _3048;
        uint _3107 = _3059 ? asuint(mad(_3095, _3021, asfloat(_3045))) : _3045;
        uint _3109 = _3059 ? (1u ^ (_3059 ? uint(_2091 || (_2092 || ((1u == (_2162 ? (1u & (_2162 ? (_2285 >> 10u) : _332)) : _332)) || _3053))) : _3052)) : _3052;
        bool _3110 = 0u != _3109;
        uint _3111 = _2162 ? 0u : _2105;
        uint _3112 = _2162 ? 3296329728u : _2916;
        uint _7553;
        uint _7554;
        uint _7555;
        uint _7556;
        uint _7557;
        uint _7558;
        uint _7559;
        uint _7560;
        if (WaveActiveAnyTrue(_2162 && (!_3110)))
        {
            float _3192 = (-0.0f) - spvUnpackHalf2x16(b_144.Load(shifted_off(_370 + 104u, sh_144))).x;
            uint _3195 = _2162 ? asuint(mad(asfloat(_2364), 1.0f, _3192)) : _3109;
            uint4 l_box = b_144.Load4(shifted_off(_370 + 496u, sh_144));
            uint _3658;
            uint _3659;
            uint _3660;
            uint _3661;
            uint _3662;
            uint _3663;
            uint _3664;
            uint _3665;
            uint _3666;
            uint _3667;
            uint _3668;
            uint _3669;
            if (l_box.w == 0u)
            {
                _3658 = _2903;
                _3659 = _3195;
                _3660 = _2399;
                _3661 = _1995;
                _3662 = _2909;
                _3663 = _2364;
                _3664 = _2395;
                _3665 = _2910;
                _3666 = _2911;
                _3667 = _2912;
                _3668 = _2913;
                _3669 = _2914;
            }
            else
            {
                float4 m_r0 = asfloat(b_144.Load4(shifted_off(_370 + 448u, sh_144)));
                float4 m_r1 = asfloat(b_144.Load4(shifted_off(_370 + 464u, sh_144)));
                float4 m_r2 = asfloat(b_144.Load4(shifted_off(_370 + 480u, sh_144)));
                float _3223 = m_r0.x, _3232 = m_r0.y, _3241 = m_r0.z, _3250 = m_r0.w;
                float _3259 = m_r1.x, _3268 = m_r1.y, _3277 = m_r1.z, _3286 = m_r1.w;
                float _3294 = m_r2.x, _3303 = m_r2.y, _3312 = m_r2.z, _3321 = m_r2.w;
                uint _3330 = table_slot(_102 + 448u);
                bool _3332 = (_3330 >> 31u) != 0u;
                uint _3336 = min((_3332 ? 606783u : _3330), 999999u);
                float3 _3351 = asfloat(heap_ByteAddressBuffer(_3336).Load3(min(((_3332 ? (_3330 << 4u) : 0u) + 192u), 2147483584u) & ~3u));
                float _3355 = _3223 * _3020;
                bool _3356 = _3223 == 0.0f;
                bool _3357 = _3020 == 0.0f;
                float _3362 = _3259 * _3020;
                bool _3363 = _3259 == 0.0f;
                float _3368 = _3294 * _3020;
                bool _3369 = _3294 == 0.0f;
                float _3399 = 1.0f / asfloat(_2162 ? asuint(mad(_3241, _3026, asfloat(_2162 ? asuint(mad(_3232, _3011, asfloat(_2162 ? asuint((_3356 || _3357) ? 0.0f : _3355) : _2074))) : _2074))) : _2074);
                float _3403 = asfloat(_3107) - _3351.x;
                float _3407 = asfloat(_3103) - _3351.y;
                float _3411 = asfloat(_3099) - _3351.z;
                float _3415 = 1.0f / asfloat(_2162 ? asuint(mad(_3277, _3026, asfloat(_2162 ? asuint(mad(_3268, _3011, asfloat(_2162 ? asuint((_3363 || _3357) ? 0.0f : _3362) : _2903))) : _2903))) : _2903);
                float _3419 = asfloat(l_box.x) + asfloat(_2162 ? asuint(_3403) : _1881);
                float _3423 = asfloat(l_box.y) + asfloat(_2162 ? asuint(_3407) : _399);
                float _3427 = asfloat(l_box.z) + asfloat(_2162 ? asuint(_3411) : _2910);
                float _3431 = 1.0f / asfloat(_2162 ? asuint(mad(_3312, _3026, asfloat(_2162 ? asuint(mad(_3303, _3011, asfloat(_2162 ? asuint((_3369 || _3357) ? 0.0f : _3368) : _2909))) : _2909))) : _2909);
                float _3434 = asfloat(_2162 ? asuint(_3419) : _1881);
                float _3435 = _3223 * _3434;
                bool _3436 = _3434 == 0.0f;
                float _3441 = _3259 * _3434;
                float _3446 = _3294 * _3434;
                float _3451 = asfloat(_2162 ? asuint(_3423) : _399);
                float _3464 = asfloat(_2162 ? asuint(_3427) : _2910);
                float _3477 = (-0.0f) - _3250;
                float _3478 = asfloat(_2162 ? asuint(mad(_3241, _3464, asfloat(_2162 ? asuint(mad(_3232, _3451, asfloat(_2162 ? asuint((_3356 || _3436) ? 0.0f : _3435) : _2911))) : _2911))) : _2911);
                float _3479 = _3477 - _3478;
                float _3482 = (-0.0f) - _3286;
                float _3483 = asfloat(_2162 ? asuint(mad(_3277, _3464, asfloat(_2162 ? asuint(mad(_3268, _3451, asfloat(_2162 ? asuint((_3363 || _3436) ? 0.0f : _3441) : _2912))) : _2912))) : _2912);
                float _3484 = _3482 - _3483;
                float _3487 = (-0.0f) - _3321;
                float _3488 = asfloat(_2162 ? asuint(mad(_3312, _3464, asfloat(_2162 ? asuint(mad(_3303, _3451, asfloat(_2162 ? asuint((_3369 || _3436) ? 0.0f : _3446) : _1881))) : _1881))) : _1881);
                float _3489 = _3487 - _3488;
                float _3492 = _3250 - _3478;
                float _3495 = _3286 - _3483;
                float _3498 = _3321 - _3488;
                uint _3500 = _2162 ? asuint(_3498) : _1881;
                float _3501 = asfloat(_2162 ? asuint(_3399) : _2074);
                float _3502 = asfloat(_2162 ? asuint(_3479) : _399);
                float _3503 = _3501 * _3502;
                bool _3504 = _3501 == 0.0f;
                uint _3509 = _2162 ? asuint((_3504 || (_3502 == 0.0f)) ? 0.0f : _3503) : _399;
                float _3510 = asfloat(_2162 ? asuint(_3415) : _1995);
                float _3511 = asfloat(_2162 ? asuint(_3484) : _2910);
                float _3512 = _3510 * _3511;
                bool _3513 = _3510 == 0.0f;
                uint _3518 = _2162 ? asuint((_3513 || (_3511 == 0.0f)) ? 0.0f : _3512) : _2910;
                float _3519 = asfloat(_2162 ? asuint(_3431) : _2909);
                float _3520 = asfloat(_2162 ? asuint(_3489) : _2913);
                float _3521 = _3519 * _3520;
                bool _3522 = _3519 == 0.0f;
                uint _3527 = _2162 ? asuint((_3522 || (_3520 == 0.0f)) ? 0.0f : _3521) : _2913;
                float _3528 = asfloat(_2162 ? asuint(_3492) : _2911);
                float _3529 = _3501 * _3528;
                uint _3534 = _2162 ? asuint((_3504 || (_3528 == 0.0f)) ? 0.0f : _3529) : _2074;
                float _3535 = asfloat(_2162 ? asuint(_3495) : _2912);
                float _3536 = _3510 * _3535;
                uint _3541 = _2162 ? asuint((_3513 || (_3535 == 0.0f)) ? 0.0f : _3536) : _1995;
                float _3542 = asfloat(_3500);
                float _3543 = _3519 * _3542;
                uint _3548 = _2162 ? asuint((_3522 || (_3542 == 0.0f)) ? 0.0f : _3543) : _2909;
                float _3549 = asfloat(_3509);
                float _3550 = asfloat(_3534);
                uint _3552 = _3509 | _3534;
                bool _3554 = (_3552 & 2147483647u) == 0u;
                uint _3558 = _2162 ? asuint(_3554 ? asfloat(_3552) : min(_3549, _3550)) : _2914;
                float _3559 = asfloat(_3518);
                float _3560 = asfloat(_3541);
                uint _3562 = _3518 | _3541;
                bool _3564 = (_3562 & 2147483647u) == 0u;
                uint _3568 = _2162 ? asuint(_3564 ? asfloat(_3562) : min(_3559, _3560)) : _2911;
                float _3569 = asfloat(_3527);
                float _3570 = asfloat(_3548);
                uint _3572 = _3527 | _3548;
                bool _3574 = (_3572 & 2147483647u) == 0u;
                uint _3578 = _2162 ? asuint(_3574 ? asfloat(_3572) : min(_3569, _3570)) : _2912;
                uint _3584 = _2162 ? asuint(_3554 ? asfloat(_3509 & _3534) : max(_3549, _3550)) : _2074;
                uint _3590 = _2162 ? asuint(_3564 ? asfloat(_3518 & _3541) : max(_3559, _3560)) : _1995;
                uint _3596 = _2162 ? asuint(_3574 ? asfloat(_3527 & _3548) : max(_3569, _3570)) : _2909;
                float _3606 = (((_3558 | _3568) & 2147483647u) == 0u) ? asfloat(_3558 & _3568) : max(asfloat(_3558), asfloat(_3568));
                uint _3608 = asuint(_3606);
                uint _3616 = _2162 ? asuint((((_3608 | _3578) & 2147483647u) == 0u) ? asfloat(_3608 & _3578) : max(_3606, asfloat(_3578))) : _2911;
                uint _3621 = _3584 | _3590;
                float _3625 = ((_3621 & 2147483647u) == 0u) ? asfloat(_3621) : min(asfloat(_3584), asfloat(_3590));
                uint _3628 = asuint(_3625) | _3596;
                uint _3642 = _2162 ? ((_2091 ? false : (_2092 ? false : (asfloat(_2162 ? asuint(((_3628 & 2147483647u) == 0u) ? asfloat(_3628) : min(_3625, asfloat(_3596))) : _2074) >= asfloat(_3616)))) ? _3616 : 3212836864u) : _2074;
                float _3644 = asfloat(_3642);
                uint _3646 = _3195 | _3642;
                uint _3652 = _2162 ? asuint(((_3646 & 2147483647u) == 0u) ? asfloat(_3646) : min(asfloat(_3195), _3644)) : _2903;
                _3658 = _3652;
                _3659 = _2162 ? ((_2091 ? false : (_2092 ? false : (0.0f > _3644))) ? _3195 : _3652) : _3109;
                _3660 = _3642;
                _3661 = _3590;
                _3662 = _3596;
                _3663 = _3500;
                _3664 = _3509;
                _3665 = _3518;
                _3666 = _3616;
                _3667 = _3578;
                _3668 = _3527;
                _3669 = _3558;
            }
            uint _3672 = (_2091 ? false : (_2092 ? false : _3110)) ? 0u : _3659;
            uint _3673 = _2162 ? _3672 : _3659;
            uint _3674 = _2162 ? 4294967295u : _1861;
            uint _3676 = _2162 ? 0u : _3662;
            uint _3677 = _2162 ? _3099 : _1140;
            uint _3678 = _2162 ? _3103 : _1290;
            float _3680 = (-0.0f) - abs(_3032);
            uint _3684 = _2162 ? asuint(mad(_3680, _3095, asfloat(_3673))) : _3659;
            uint _3685 = _2162 ? 4294967295u : _1834;
            uint _3686 = _2162 ? 4294967295u : _1876;
            uint _3687 = _2162 ? _3107 : _1448;
            uint _3688 = _2162 ? _2919 : _3089;
            uint _3689 = _2162 ? _2907 : _899;
            uint _3690 = _2162 ? _2906 : _1992;
            // site 1 (console E 0x1460, X 0x1c18): the walk is one host query of structure view 0 (t248, slot 1 +0x60),
            // RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH | RAY_FLAG_CULL_BACK_FACING_TRIANGLES,
            // mask 0xc0, t min 0, in the lanes the walk runs in (_2162, the region's lanes; the others keep every value
            // as the translation's walk keeps them, their values at E). The ray the code holds at E: origin _3107 _3103
            // _3099 (v47-v49), direction _2906 _2907 _2919 (v50 v51 v5), t max _3684 (v8). What the code after X reads:
            // _3785 (v9, committed triangle pointer, 0 at E) 1 on a hit, else 0; _3783 (v8) the committed t on a hit,
            // else t max at E; _3823 (v34, all ones at the iteration cap) 0: a query has no cap. _3779 (v5), _3787 (v10),
            // _3811 (v28) and _3817 (v31) are read after X only in the lanes that did not walk: their values at E.
            // _7549, the translator's loop guard: as for a walk that ended.
            uint _3779 = _3688;
            uint _3783 = _3684;
            uint _3785 = _2162 ? 0u : _3003;
            uint _3787 = _2162 ? 0u : _3010;
            uint _3811 = _3112;
            uint _3817 = _3111;
            uint _3823 = _2162 ? 0u : _2326;
            bool _7549 = true;
            RayDesc _ray1 = {float3(asfloat(_3107), asfloat(_3103), asfloat(_3099)), 0.0f, float3(asfloat(_2906), asfloat(_2907), asfloat(_2919)), asfloat(_3684)};
            if (_2162 && ray_valid(_ray1))
            {
                RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH | RAY_FLAG_CULL_BACK_FACING_TRIANGLES | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> _q1;
                _q1.TraceRayInline(_scene0, 0u, 192u, _ray1);
                _q1.Proceed();
                if (_q1.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
                {
                    _3783 = asuint(_q1.CommittedRayT());
                    _3785 = 1u;
                }
            }
            uint _6064;
            uint _6071;
            uint _6076;
            if (_7549)
            {
                // (the meeting after the walk's region goes with the walk's stack)
                _6064 = _2162 ? ((_2091 ? false : (_2092 ? false : (0u != _3785))) ? (_2162 ? ((_2091 ? false : (_2092 ? false : (4u > (_2162 ? (4u & _3785) : _3779)))) ? 1u : 2u) : _3779) : 0u) : _3779;
                bool _6067 = (4294967295u == _3823) || (0u != _6064);
                _6071 = _2162 ? ((_2091 ? false : (_2092 ? false : _6067)) ? _3783 : 3296329728u) : _3811;
                _6076 = _2162 ? ((_2091 ? false : (_2092 ? false : (_3110 || _6067))) ? 0u : 1065353216u) : _3817;
            }
            else
            {
                return;
            }
            _7553 = _6064;
            _7554 = _3783;
            _7555 = _3785;
            _7556 = _3787;
            _7557 = _2906;
            _7558 = _2907;
            _7559 = _6071;
            _7560 = _6076;
        }
        else
        {
            _7553 = _3089;
            _7554 = _3109;
            _7555 = _3003;
            _7556 = _3010;
            _7557 = _2906;
            _7558 = _2907;
            _7559 = _3112;
            _7560 = _3111;
        }
        _6079 = _7553;
        _6080 = _7554;
        _6081 = _7555;
        _6082 = _7556;
        _6083 = _7557;
        _6084 = _7558;
        _6085 = _7559;
        _6086 = _7560;
    }
    uint _6087 = _2162 ? _2101 : _6079;
    uint _6088 = WaveReadLaneFirst(_6087);
    float _6089 = 1.0f / _2098;
    float _6093 = mad(spvUnpackHalf2x16(_430 >> 16u).x, 0.3333333432674407958984375f, 0.0f);
    float _6094 = asfloat(_6085);
    float _6123 = _6094 * _6089;
    float _6127 = ((_6094 == 0.0f) || (_6089 == 0.0f)) ? 0.0f : _6123;
    uint _6131 = (((b_144.Load(shifted_off(_6088, sh_144)) >> 9u) & 511u) * 136u) + 96u;
    float _6154 = asfloat(b_139.Load(shifted_off(_6131, sh_139)));
    float _6177 = asfloat(b_6159.Load(min(base_6159 + 192u, 2147483584u) & ~3u));
    float _6178 = _6154 * _6093;
    float _6182 = ((_6154 == 0.0f) || (_6093 == 0.0f)) ? 0.0f : _6178;
    uint _6183 = asuint(_6182);
    float _6184 = _6177 * _703;
    float _6194 = (((1008981770u | _6183) & 2147483647u) == 0u) ? asfloat(1008981770u & _6183) : max(0.00999999977648258209228515625f, _6182);
    float _6195 = 1.0f / (((_6177 == 0.0f) || _705) ? 0.0f : _6184);
    float _6196 = _6127 * _6194;
    float _6200 = ((_6127 == 0.0f) || (_6194 == 0.0f)) ? 0.0f : _6196;
    float _6205 = ((asuint(_6200) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _6200);
    float _6206 = _6205 * _6195;
    float w_min_d = WaveActiveMin(asfloat((((-1000.0f) < _6094) || ((-1000.0f) > _6094)) ? asuint(((_6205 == 0.0f) || (_6195 == 0.0f)) ? 0.0f : _6206) : 1176256512u));
    uint _6290 = b_6159.Load((min(base_6159 + 128u, 2147483584u) & ~3u) + 8u);
    float _6293 = asfloat(_2162 ? asuint(clamp(((_2184 == 0.0f) || (_2185 == 0.0f)) ? 0.0f : _2186, 0.0f, 1.0f)) : _2100) + asfloat(_6086);
    float _6294 = clamp(_6293, 0.0f, 1.0f);
    uint _6296 = 1u & _6290;
    float _6301 = asfloat((_6296 == 1u) ? 1097859072u : 1132396544u);
    uint _6315 = uint(mad(_6294, _6301, 0.5f));
    float w_sum_v = WaveActiveSum(_6294);
    float _6330 = _6294 * _6294;
    float _6332 = (_6294 == 0.0f) ? 0.0f : _6330;
    float w_sum_v2 = WaveActiveSum(_6332);
    uint w_min_q = WaveActiveMin(_6315);
    uint w_max_q = WaveActiveMax(_6315);
    if (WaveGetLaneIndex() == 0u)
    {
        uint w_id = _94 >> 5u;
        _65[1u + w_id] = asuint(w_min_d);
        _65[3u + w_id] = asuint(w_sum_v);
        _65[5u + w_id] = asuint(w_sum_v2);
        _65[7u + w_id] = w_min_q;
        _65[9u + w_id] = w_max_q;
    }
    GroupMemoryBarrierWithGroupSync();
    if (_190)
    {
        float _6215 = min(asfloat(_65[1u]), asfloat(_65[2u]));
        float _6329 = asfloat(_65[3u]) + asfloat(_65[4u]);
        float _6334 = asfloat(_65[5u]) + asfloat(_65[6u]);
        bool _6384 = min(_65[7u], _65[8u]) != max(_65[9u], _65[10u]);
        uint _6268 = 0u;
        if ((_191 >> 31u) == 0u)
        {
            _6268 = ((4.0f < asfloat(((10000.0f < _6215) || (10000.0f > _6215)) ? asuint(float(uint(_6215))) : 0u)) && (((b_144.Load(shifted_off(_370 + 140u, sh_144)) >> 1u) & 1u) == 0u)) ? 4294967295u : 0u;
        }
        uint s_6343 = table_slot(_102 + 64u);
        uint sh_6353 = slot_shift(s_6343);
        uint _6355 = (b_144.Load(shifted_off(_370 + 84u, sh_144)) & 511u) << 3u;
        uint2 _6373_83 = heap_ByteAddressBuffer(min(s_6343, 999999u)).Load2(shifted_off(_6355, sh_6353));
        uint _6373 = _6373_83.x;
        uint _6383 = _6373_83.y;
        uint s_6360 = table_slot(_102 + 160u);
        uint h_6360 = min(s_6360, 999999u);
        uint sh_6360 = slot_shift(s_6360);
        RWByteAddressBuffer rw_6360 = heap_RWByteAddressBuffer(h_6360);
        uint s_6388 = table_slot(_102 + 192u);
        uint sh_6388 = slot_shift(s_6388);
        RWByteAddressBuffer rw_6388 = heap_RWByteAddressBuffer(min(s_6388, 999999u));
        bool _6389 = 4294967295u == _6268;
        bool _6390 = 255u < _192;
        uint _6399 = uint(int(_6373 + (uint(int(_6373) >> int(31u)) >> 29u)) >> int(3u)) + _369;
        uint _6400 = uint(int(_6383 + (uint(int(_6383) >> int(31u)) >> 29u)) >> int(3u)) + _216;
        if (!_6390)
        {
            uint _6520 = asuint(heap_RWBuffer_float4(h_6360)[3u].x);
            float _6529 = 0.015625f;
            float _6530 = _6334 * _6529;
            float _6537 = _6329 * _6529;
            float _6543 = (_6329 == 0.0f) ? 0.0f : _6537;
            float _6544 = (-0.0f) - _6543;
            uint _6564 = 0u;
            uint _6565 = 0u;
            uint _6566 = 0u;
            uint _6567 = 0u;
            if (_6384 && _6389)
            {
                _6564 = (_216 << 16u) | _369;
                _6565 = reversebits(64u);
                _6566 = (_6400 << 14u) & 16760832u;
                _6567 = _6399 & 16383u;
            }
            uint _6834 = 4294967295u;
            if (_6384 && !(asfloat(_6520) >= mad(_6544, _6543, (_6334 == 0.0f) ? 0.0f : _6530)))
            {
                uint _6693;
                rw_6360.InterlockedAdd(shifted_off(0u, sh_6360), 1u, _6693);
                bool _6694 = b_6159.Load((min(base_6159 + 80u, 2147483584u) & ~3u) + 4u) > _6693;
                if (_6694)
                {
                    uint _6719;
                    rw_6360.InterlockedMax(shifted_off(4u, sh_6360), _6693, _6719);
                    if (_6389)
                    {
                        uint _6768;
                        rw_6360.InterlockedAdd(shifted_off(16u, sh_6360), 1u, _6768);
                        uint _6800 = (_6566 | _6567) | _6565;
                        rw_6388.Store3(shifted_off(_6768 * 12u, sh_6388), uint3(_6800, _6564, 0u));
                    }
                    _6834 = _6693;
                }
            }
            bool _6836 = 4294967295u == _6834;
            uint _6847 = (!_6836) ? (256u + _6834) : uint(mad(_6543, _6301, 0.5f));
            _65[0u] = _6847;
            uint out_tile = _6847;
            if (_6836)
            {
                float _6866 = 1.0f / _6301;
                float _6900 = float(_6847);
                float _6902 = _6900 * _6866;
                float _6909 = float(_192);
                float _6910 = _6909 * _6866;
                uint _6917 = (b_144.Load(shifted_off(_6087, sh_144)) >> 9u) & 511u;
                uint _6920 = (_6917 * 136u) + 104u;
                float _6946 = 1.0f - asfloat(b_139.Load(shifted_off(_6920, sh_139)));
                float _6947 = _6946 * 2.0f;
                float _6987 = (_6917 != 511u) ? clamp(_6947, 0.0f, 1.0f) : 1.0f;
                float _6953 = (-1.0f) + ((_6900 == 0.0f) ? 0.0f : _6902);
                float _6981 = 0.0039215688593685626983642578125f * _6953;
                float _6986 = (_6953 == 0.0f) ? 0.0f : _6981;
                float _6988 = _6986 * _6987;
                float _7005 = (_6909 == 0.0f) ? 0.0f : _6910;
                float _7006 = mad(((_6986 == 0.0f) || (_6987 == 0.0f)) ? 0.0f : _6988, float((b_144.Load(shifted_off(_370 + 96u, sh_144)) >> 24u) & 255u), 1.0f);
                float _7007 = _7005 * _7006;
                out_tile = uint(mad(_6301, ((_7005 == 0.0f) || (_7006 == 0.0f)) ? 0.0f : _7007, 0.5f));
            }
            heap_RWTexture2D_float4(min(table_slot(_102 + 384u), 999999u))[uint2(_6399, _6400)] = asfloat(out_tile).xxxx;
        }
        else if (_6389)
        {
            uint _6455;
            rw_6360.InterlockedAdd(shifted_off(16u, sh_6360), 1u, _6455);
            rw_6388.Store3(shifted_off(_6455 * 12u, sh_6388), uint3((((_6400 & 1023u) | 2048u) << 14u) | (_6399 & 16383u), (_216 << 16u) | _369, 0u));
        }
    }
    GroupMemoryBarrierWithGroupSync();
    uint tile_state = _65[0u];
    if (!(256u > tile_state))
    {
        uint _7059 = b_6159.Load(min(base_6159 + 80u, 2147483584u) & ~3u);
        RWTexture2D<float4> rw_7064 = heap_RWTexture2D_float4(min(table_slot(_102 + 320u), 999999u));
        float _7065 = 1.0f / _6301;
        float _7066 = float(_192);
        uint _7070 = _96 >> (_6296 & 31u);
        float _7073 = 1.0f / float(_7059);
        float _7074 = 4294966784.0f * _7073;
        uint _7079 = WaveReadLaneFirst(uint((_7073 == 0.0f) ? 0.0f : _7074));
        float _7080 = _7066 * _7065;
        uint _7085 = asuint(((_7066 == 0.0f) || (_7065 == 0.0f)) ? 0.0f : _7080);
        uint _7094 = (4u & (~(_6290 << 2u))) + 4u;
        uint _7095 = _7079 + uint((uint64_t(_7079) * uint64_t((-_7059) * _7079)) >> 32ull);
        uint _7154;
        uint _7155;
        if (_192 < 256u)
        {
            _7154 = _7085;
            _7155 = _7085;
        }
        else
        {
            uint _7097 = _192 + 4294967040u;
            uint _7102 = uint((uint64_t(_7097) * uint64_t(_7095)) >> 32ull);
            uint _7105 = _7097 - (_7102 * _7059);
            bool _7106 = _7059 <= _7105;
            uint _7107 = _7106 ? (_7102 + 1u) : _7102;
            uint _7112 = (_7059 <= (_7106 ? (_7105 - _7059) : _7105)) ? (_7107 + 1u) : _7107;
            uint _7132 = asuint(rw_7064[uint2((_7094 * (_7097 - (_7112 * _7059))) + _7070, (_7112 << 3u) + _101)].x);
            uint _7551;
            uint _7552;
            if (_6296 == 0u)
            {
                float _7149 = float(_7132);
                float _7150 = 0.0039215688593685626983642578125f * _7149;
                uint _7153 = asuint((_7149 == 0.0f) ? 0.0f : _7150);
                _7551 = _7153;
                _7552 = _7153;
            }
            else
            {
                float _7137 = float((15u & _7132) & 255u);
                float _7139 = float(((_7132 >> 4u) & 15u) & 255u);
                float _7140 = 0.066666670143604278564453125f * _7137;
                float _7145 = 0.066666670143604278564453125f * _7139;
                _7551 = asuint((_7139 == 0.0f) ? 0.0f : _7145);
                _7552 = asuint((_7137 == 0.0f) ? 0.0f : _7140);
            }
            _7154 = _7551;
            _7155 = _7552;
        }
        uint _7156 = WaveReadLaneFirst(_6087);
        uint _7157 = 4294967040u + tile_state;
        uint _7186 = uint((uint64_t(_7157) * uint64_t(_7095)) >> 32ull);
        uint _7188 = _7157 - (_7186 * _7059);
        bool _7190 = _7059 <= _7188;
        uint _7192 = WaveReadLaneFirst(_7190 ? (_7188 - _7059) : _7188);
        uint _7195 = WaveReadLaneFirst(_7190 ? (1u + _7186) : _7186);
        uint _7198 = (_7059 <= _7192) ? (_7195 + 1u) : _7195;
        uint _7200 = (b_144.Load(shifted_off(_7156, sh_144)) >> 9u) & 511u;
        uint _7203 = (_7198 << 3u) + _101;
        uint _7207 = (_7094 * (_7157 - (_7198 * _7059))) + _7070;
        if (_6296 == 0u)
        {
            rw_7064[uint2(_7207, _7203)] = asfloat(uint(mad(255.0f, _6294, 0.5f))).xxxx;
        }
        else
        {
            uint _7209 = (_7200 * 136u) + 104u;
            float _7233 = 1.0f - asfloat(b_139.Load(shifted_off(_7209, sh_139)));
            float _7234 = _7233 * 2.0f;
            float _7240 = (-1.0f) + _6294;
            uint _7265 = 1u & _96;
            float _7266 = 0.0039215688593685626983642578125f * _7240;
            float _7268 = (_7240 == 0.0f) ? 0.0f : _7266;
            float _7269 = asfloat((_7200 != 511u) ? asuint(clamp(_7234, 0.0f, 1.0f)) : 1065353216u);
            float _7270 = _7268 * _7269;
            float _7278 = mad(((_7268 == 0.0f) || (_7269 == 0.0f)) ? 0.0f : _7270, float((b_144.Load(shifted_off(_370 + 96u, sh_144)) >> 24u) & 255u), 1.0f);
            float _7279 = asfloat(_7155);
            float _7280 = _7278 * _7279;
            bool _7282 = _7279 == 0.0f;
            float _7284 = ((_7278 == 0.0f) || _7282) ? 0.0f : _7280;
            uint _7285 = asuint(_7284);
            uint _7295 = WaveReadLaneAt(_7285, (WaveGetLaneIndex() & 4294967292u) | ((177u >> ((WaveGetLaneIndex() & 3u) << 1u)) & 3u));
            bool _7296 = 0u == _7265;
            float _7297 = _7284 * _7279;
            float _7304 = asfloat(_7295);
            float _7305 = asfloat(_7154);
            float _7306 = _7304 * _7305;
            uint _7335 = ((_7296 ? uint(asfloat(_7296 ? asuint(mad(15.0f, asfloat(_7296 ? asuint(clamp(((_7304 == 0.0f) || (_7305 == 0.0f)) ? 0.0f : _7306, 0.0f, 1.0f)) : _7295), 0.5f)) : _7295)) : _7295) << 4u) | (_7296 ? uint(asfloat(_7296 ? asuint(mad(15.0f, asfloat(_7296 ? asuint(clamp(((_7284 == 0.0f) || _7282) ? 0.0f : _7297, 0.0f, 1.0f)) : _7285), 0.5f)) : _7285)) : _7155);
            if (_7296)
            {
                float4 out_pair = asfloat(_7335).xxxx;
                rw_7064[uint2(_7207, _7203)] = out_pair;
                heap_RWTexture2D_float4(min(table_slot(_102 + 352u), 999999u))[uint2(_7207, _7203)] = out_pair;
            }
            return;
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

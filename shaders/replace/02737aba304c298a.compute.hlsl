
// 02737aba304c298a, compute: ComputeClosestDepth. Per thread eight rays from a record's position (or a point
// offset along its frame) along directions spread around its normal; the thread stores the largest t of the rays
// that hit a back face where more than 6 of the 8 did, else 0.
//
// The layer's translation of the console program without a table entry, its walk left in, turned into HLSL
// (dxil-spirv, then SPIRV-Cross) with its bindings restored as the
// translation makes them (README "Bindings": heap views through ResourceDescriptorHeap typed as the translation's
// handles, with this host's view heap clamps, null slot 999999; user data b0 space0, 12 dwords; [WaveSize(32)]
// [numthreads(32, 1, 1)]), with these changes. Every other name is a number of the decompile. Offsets below are of the
// console code's listing.
//
// - Site 1 (`// site 1`): the walk of the console's structure (32-bit form: the top level walked by the whole
//   wave, node test 0x450, the bottom level per lane, node test 0xb08; E 0x3f8, X 0xfc0), with the root load
//   before it (header +48, 0x374, and its test 0x39c, which skips the walk as a miss), is one host ray query
//   of structure view 0, t248 space1 (02737aba304c298a.compute.views: the table at root parameter 1, dword 0,
//   the console's s_load_dwordx4 s[16:19] at 0x98), with the ray the code holds at E: origin v24, v23, v22,
//   direction v37, v36, v35 (= v20, v21, v19, 0x3dc-0x3e4), t max v25 = min(1, the record's half at 0x368),
//   t min v26 (the record's +104 low half, 0x3c4; the walk's test t >= v26 at 0xda4).
//   Flags RAY_FLAG_CULL_NON_OPAQUE (0x80): the cull multiplier at 0xa78 is 0 (no face culled), and only a
//   triangle the instance flags (0xa6c) and the triangle's opaque bit (0xd44, 0xd54) make opaque is tested
//   (0xd7c); a commit does not end the walk (closest hit). Mask 0xd5 (instance +48 & 0xd5000000, 0x644).
//   The ray is traced where it is valid (no NaN among origin and direction, t min <= t max), as the
//   translator's substitution does; elsewhere a miss.
//   What the code after X reads of what the walk wrote, and what it became:
//   - v28, the committed triangle's pointer (0 at E): 1 on a hit, 0 on a miss. Read only as `== 0` (0xfc4).
//   - v25, the walk's t max that each commit shortens: CommittedRayT() on a hit, else its value at E.
//   - v18, the hit kind (0xfe front, 0xff back, from the denominator's sign xor the instance's
//     counter-clockwise bit, 0xdc0-0xde0): 0xfe where CommittedTriangleFrontFace() (whose front face holds
//     the instance's winding), else 0xff, on a hit; its value at E on a miss (each ray enters with the
//     previous ray's, 0 before the first). Read as `== 0xfe` (0xfe0): a front face does not count.
//   - v33, the walk's node-test count (0 at E): 0. The console stops the bottom level past 0xfffe (0xedc), and
//     the code after X counts a ray that committed nothing and whose count passed 0xfffe as it counts a
//     back-face hit (0xfc4: v28 == 0 and v33 > 0xfffe; its t max at E enters the max). A host query has no
//     iteration cap and gives the closest opaque hit of the whole structure, so no ray is counted for the cap;
//     a ray the console capped counts here only if its closest hit is a back face. The cap is the console walk's bound on node
//     tests of the console's tree (the constant 0xfffe), a property of that walk and not of the scene; the host
//     structure is another tree and its traversal is not counted.
//   The other registers the walk wrote are read after X only by the walk of the next ray; the query does not
//   read them.
// - The walk's group-shared stack (_46) and its lane-stack registers go with the walk; the program reads no title
//   memory by address: memory_pages (t254) and memory_faults (u253) are not declared (README "Ray tracing": they
//   stay bound), and no memory_copy_* read is left.
// - The stores are the translation's: one dword per thread to the view at slot 1 +0x20 (0x1000-0x1010).
//
// Not established: how often the console's cap of 0xfffe node tests is reached for this pass's rays (it would
// show as rays counted there and not here).

static bool _3734;
static uint _3772;
static int _3866;

ByteAddressBuffer table_lists : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
cbuffer _40_42 : register(b0, space0)
{
    float4 _42_m0[3] : packoffset(c0);
};


// The host top level of structure view 0 (the table at root parameter 1, dword 0; site 1).
RaytracingAccelerationStructure scene0 : register(t248, space1);


Buffer<float4> heap_Buffer_float4(uint i) { Buffer<float4> r = ResourceDescriptorHeap[i]; return r; }
ByteAddressBuffer heap_ByteAddressBuffer(uint i) { ByteAddressBuffer r = ResourceDescriptorHeap[i]; return r; }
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

void eval_dir_lut_word(uint _364, bool wantDisk, out float3 trig_and_z, out float2 disk)
{
    float _372 = 0.5f + float((_364 >> 8u) & 255u);
    float _374 = 0.5f + float(_364 & 255u);
    float _376 = 0.00390625f * _372;
    float _381 = (-0.0f) - trunc((_372 == 0.0f) ? 0.0f : _376);
    float _382 = mad(0.00390625f, _372, _381);
    float _384 = _382 - round(_382);
    float _386 = (_382 == 0.0f) ? _382 : _384;
    float _387 = _386 * 6.283185482025146484375f;
    float _390 = abs(_386);
    float _s387, _c387;
    sincos(_387, _s387, _c387);
    float _393 = (_390 == 0.25f) ? 0.0f : _c387;
    float _397 = (_390 == 0.5f) ? 0.0f : _s387;
    trig_and_z = float3(_393, _397, _374);

    disk = float2(0.0f, 0.0f);
    if (wantDisk)
    {
        float _435 = 0.5f + float((_364 >> 16u) & 255u);
        float _451 = 0.5f + float((_364 >> 24u) & 255u);
        uint  _452 = asuint(_451);
        float _466 = mad(0.0078125f, _435, -1.0f);
        uint  _469 = asuint(_466);
        float _470 = mad(0.0078125f, _451, -1.0f);
        bool  _483 = abs(_466) > abs(_470);
        float _484 = 1.0f / _466;
        float _487 = asfloat(_483 ? asuint(_484) : _452);
        float _488 = _470 * _487;
        uint  _494 = _483 ? asuint(((_470 == 0.0f) || (_487 == 0.0f)) ? 0.0f : _488) : asuint(_470);
        float _495 = asfloat(_494);
        float _496 = 0.785398185253143310546875f * _495;
        uint  _501 = _483 ? asuint((_495 == 0.0f) ? 0.0f : _496) : _452;
        bool  _502 = !_483;
        float _503 = 1.0f / _495;
        float _506 = asfloat(_502 ? asuint(_503) : _501);
        float _507 = _466 * _506;
        float _521 = asfloat(_502 ? asuint(mad(asfloat(_502 ? asuint(((_466 == 0.0f) || (_506 == 0.0f)) ? 0.0f : _507) : _469), -0.785398185253143310546875f, 1.57079637050628662109375f)) : _501);
        float _522 = 0.15915493667125701904296875f * _521;
        float _527 = (-0.0f) - trunc((_521 == 0.0f) ? 0.0f : _522);
        float _528 = mad(_521, 0.15915493667125701904296875f, _527);
        float _530 = _528 - round(_528);
        float _532 = (_528 == 0.0f) ? _528 : _530;
        float _533 = _532 * 6.283185482025146484375f;
        float _535 = abs(_532);
        float _s533, _c533;
        sincos(_533, _s533, _c533);
        float _537 = (_535 == 0.25f) ? 0.0f : _c533;
        float _540 = (_535 == 0.5f) ? 0.0f : _s533;
        float _541 = asfloat(_502 ? _494 : _469);
        float _542 = _537 * _541;
        bool  _544 = _541 == 0.0f;
        float _546 = ((_537 == 0.0f) || _544) ? 0.0f : _542;
        float _547 = _540 * _541;
        float _550 = ((_540 == 0.0f) || _544) ? 0.0f : _547;
        disk = float2(_546, _550);
    }
}

void comp_main()
{
    uint4 _59 = asuint(_42_m0[1u]);
    uint _64 = WaveReadLaneFirst(gl_LocalInvocationIndex);
    uint _73 = _59.x;
    uint _81 = min((((_73 + 864u) >> 5u) << 2u), 2147483584u);
    uint _88 = WaveReadLaneFirst(table_lists.Load((_81 >> 2u) * 4u));
    uint _89 = min(_88, 999999u);
    uint _101 = WaveReadLaneFirst(view_shifts.Load((min((min(_88, 2097151u) << 2u), 2147483584u) >> 2u) * 4u));
    ByteAddressBuffer recBuf = heap_ByteAddressBuffer(_89);
    uint _103 = ((gl_WorkGroupID.x + _59.z) << 5u) + (((_64 & 4294967264u) + WaveGetLaneIndex()) % 32u);
    uint _108 = _103 * 512u;
    uint _109 = _108 + 20u;
    uint _111 = _109 + _101;
    uint _116 = min(((_111 < _101) ? _109 : _111), 2147483584u) >> 2u;
    float2 _125 = asfloat(recBuf.Load2(_116 * 4u));
    uint _127 = asuint(_125.x);
    uint _129 = asuint(_125.y);
    uint _3475;
    uint _3476;
    if ((1073741824u > _129) ? false : (!(1073741824u == (3221225472u & _129))))
    {
        _3475 = 0u;
        _3476 = 0u;
    }
    else
    {
        uint _156 = _101;
        uint _157 = _108 + _156;
        uint _163 = min(((_157 < _156) ? _108 : _157), 2147483584u) >> 2u;
        float4 _176 = asfloat(recBuf.Load4(_163 * 4u));
        float _177 = _176.x;
        uint _178 = asuint(_177);
        float _179 = _176.y;
        uint _180 = asuint(_179);
        float _181 = _176.z;
        uint _182 = asuint(_181);
        // Merge record +32..+47 (previously 3 separate loads) into a single aligned Load4,
        // and reuse already-loaded _129 (+24) instead of reloading +24.
        uint _185 = _108 + 32u;
        uint _186 = _185 + _156;
        uint _190 = min(((_186 < _156) ? _185 : _186), 2147483584u) >> 2u;
        uint4 rec32 = recBuf.Load4(_190 * 4u);
        uint _199 = rec32.x;
        uint _344 = 3221225472u & _129;
        bool _399 = 1073741824u == _344;
        float _rec40_half = _399 ? spvUnpackHalf2x16(rec32.z).x : 0.0f;
        float _246 = spvUnpackHalf2x16(rec32.w & 65535u).x;

        uint _295 = _108 + 104u;
        uint _310 = _295 + _156;
        uint _316 = min(((_310 < _156) ? _295 : _310), 2147483584u) >> 2u;
        uint2 _323_u = recBuf.Load2(_316 * 4u);
        uint _325 = _323_u.x;
        bool _345 = 0u != ((_323_u.y >> 22u) & 1u);

        float _238 = spvUnpackHalf2x16((asuint(_176.w) >> 16u) & 65535u).x;
        uint _239 = asuint(_238);
        uint _632 = 1065353216u | _239;
        uint _638 = asuint(((_632 & 2147483647u) == 0u) ? asfloat(_632) : min(1.0f, _238));
        float _687 = spvUnpackHalf2x16(_325 & 65535u).x;
        // Clamp the ray start to +0 but keep NaN for the ordered interval test.
        float site1_tmin = (_687 > 0.0f || isnan(_687)) ? _687 : 0.0f;
        float site1_tmax = asfloat(_638);

        if (!(site1_tmin <= site1_tmax) || (!_399 && any(isnan(float3(_177, _179, _181)))))
        {
            _3475 = 0u;
            _3476 = 0u;
        }
        else
        {
            float _216 = spvUnpackHalf2x16(_127 >> 16u).x;
            uint _223 = min((((_73 + 1312u) >> 5u) << 2u), 2147483584u);
            float _225 = spvUnpackHalf2x16(_127).x;
            float _228 = spvUnpackHalf2x16(_129).x;
            float _230 = rsqrt(mad(_228, _228, mad(_225, _225, mad(_216, _216, 0.0f))));
            float _231 = mad(_230, _225, 0.0f);
            float _232 = mad(_230, _216, 0.0f);
            float _233 = mad(_230, _228, 0.0f);
            float _242 = spvUnpackHalf2x16(_199 >> 16u).x;
            float _248 = spvUnpackHalf2x16(_199).x;
            float _251 = spvUnpackHalf2x16(rec32.y).x;
            float _253 = rsqrt(mad(_251, _251, mad(_248, _248, mad(_242, _242, 0.0f))));
            float _254 = mad(_253, _248, 0.0f);
            float _255 = mad(_253, _251, 0.0f);
            float _256 = mad(_253, _242, 0.0f);
            float _257 = _254 * _232;
            bool _258 = _254 == 0.0f;
            bool _259 = _232 == 0.0f;
            float _262 = _255 * _231;
            bool _263 = _255 == 0.0f;
            bool _264 = _231 == 0.0f;
            float _267 = _256 * _233;
            bool _268 = _256 == 0.0f;
            bool _269 = _233 == 0.0f;
            float _272 = (-0.0f) - ((_258 || _259) ? 0.0f : _257);
            float _274 = mad(_256, _231, _272);
            float _275 = (-0.0f) - ((_263 || _264) ? 0.0f : _262);
            float _276 = mad(_254, _233, _275);
            float _277 = (-0.0f) - ((_268 || _269) ? 0.0f : _267);
            float _278 = mad(_255, _232, _277);
            Buffer<float4> dirLut = heap_Buffer_float4(min(WaveReadLaneFirst(table_lists.Load((_223 >> 2u) * 4u)), 999999u));

            uint _3743 = 0u;
            uint _3745 = 0u;
            uint _281 = 0u;
            uint _283 = 0u;
            uint _285 = 0u;
            for (;;)
            {
                uint dirIdx = ((_345 ? 1664u : 0u) | (_281 << 14u)) | (_345 ? 5u : 0u);
                float3 trig_and_z;
                float2 disk;
                if (WaveActiveAllEqual(_345))
                {
                    uint uword = WaveReadLaneFirst(asuint(dirLut.Load(min(dirIdx, 134217727u)).x));
                    bool wantDisk = WaveActiveAnyTrue(_399);
                    eval_dir_lut_word(uword, wantDisk, trig_and_z, disk);
                    trig_and_z = WaveReadLaneFirst(trig_and_z);
                    disk = WaveReadLaneFirst(disk);
                }
                else
                {
                    uint lword = asuint(dirLut.Load(min(dirIdx, 134217727u)).x);
                    eval_dir_lut_word(lword, _399, trig_and_z, disk);
                }
                float _393 = trig_and_z.x;
                float _397 = trig_and_z.y;
                float _374 = trig_and_z.z;

                float3 site1_origin;
                float3 site1_direction;
                if (_399)
                {
                    float _426 = 0.00390625f * _374;
                    float _438 = mad(_rec40_half, (_374 == 0.0f) ? 0.0f : _426, mad(-0.00390625f, _374, 1.0f));
                    float _442 = (-0.0f) - _438;
                    float _444 = _438 * _231;
                    bool  _445 = _438 == 0.0f;
                    float _448 = _438 * _233;
                    float _453 = sqrt(mad(_442, _438, 1.0f));
                    float _454 = _393 * _453;
                    bool  _456 = _453 == 0.0f;
                    float _458 = ((_393 == 0.0f) || _456) ? 0.0f : _454;
                    float _459 = _438 * _232;
                    float _462 = _397 * _453;
                    float _465 = ((_397 == 0.0f) || _456) ? 0.0f : _462;
                    float _546 = disk.x;
                    float _550 = disk.y;
                    float _551 = _546 * _254;
                    bool  _552 = _546 == 0.0f;
                    float _555 = _546 * _256;
                    float _558 = _546 * _255;
                    site1_direction = float3(
                        mad(_465, _254, mad(_458, _278, (_445 || _264) ? 0.0f : _444)),
                        mad(_465, _256, mad(_458, _276, (_445 || _259) ? 0.0f : _459)),
                        mad(_465, _255, mad(_458, _274, (_445 || _269) ? 0.0f : _448)));
                    site1_origin = float3(
                        mad(mad(_550, _278, (_552 || _258) ? 0.0f : _551), _246, _177),
                        mad(mad(_550, _276, (_552 || _268) ? 0.0f : _555), _246, _179),
                        mad(mad(_550, _274, (_552 || _263) ? 0.0f : _558), _246, _181));
                }
                else
                {
                    float _582 = mad(-0.0078125f, _374, 1.0f);
                    float _583 = (-0.0f) - _582;
                    uint  _586 = asuint(mad(_583, _582, 1.0f));
                    float _600 = sqrt(((_586 & 2147483647u) == 0u) ? 0.0f : max(0.0f, asfloat(_586)));
                    bool  _603 = _600 == 0.0f;
                    site1_direction = float3(
                        ((_393 == 0.0f) || _603) ? 0.0f : (_393 * _600),
                        ((_397 == 0.0f) || _603) ? 0.0f : (_397 * _600),
                        _582);
                    site1_origin = float3(_177, _179, _181);
                }

                // site 1 (console E 0x3f8, X 0xfc0): structure view 0, flags RAY_FLAG_CULL_NON_OPAQUE, mask 0xd5.
                bool  site1_hit   = false;
                float site1_t     = 0.0f;
                bool  site1_front = false;
                if (!any(isnan(site1_origin)) && !any(isnan(site1_direction)))
                {
                    RayDesc site1_ray = {site1_origin, site1_tmin, site1_direction, site1_tmax};
                    RayQuery<RAY_FLAG_CULL_NON_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> site1_q;
                    site1_q.TraceRayInline(scene0, 128u, 213u, site1_ray);
                    site1_q.Proceed();
                    site1_hit = site1_q.CommittedStatus() == COMMITTED_TRIANGLE_HIT;
                    [branch]
                    if (site1_hit)
                    {
                        site1_t = site1_q.CommittedRayT();
                        site1_front = site1_q.CommittedTriangleFrontFace();
                    }
                }
                uint _282 = _281 + 1u;
                bool backface_hit = site1_hit && !site1_front;
                uint _286 = backface_hit ? (1u + _285) : _285;
                uint _3453 = asuint(site1_t);
                uint _284 = backface_hit
                    ? asuint((((_3453 | _283) & 2147483647u) == 0u) ? asfloat(_3453 & _283) : max(asfloat(_3453), asfloat(_283)))
                    : _283;
                // Output is non-zero only if >= 7 of 8 rays hit a back face; break as soon as 2+ fail.
                if ((_282 - _286) >= 2u)
                {
                    _3743 = 0u;
                    _3745 = 0u;
                    break;
                }
                if (_282 == 8u)
                {
                    _3743 = _284;
                    _3745 = _286;
                    break;
                }
                _281 = _282;
                _283 = _284;
                _285 = _286;
            }
            _3475 = _3743;
            _3476 = _3745;
        }
    }
    uint _3482 = (_103 * 8u) + 4u;
    uint _3487 = WaveReadLaneFirst(table_lists.Load((min((((_59.y + 32u) >> 5u) << 2u), 2147483584u) >> 2u) * 4u));
    uint _3495 = WaveReadLaneFirst(view_shifts.Load((min((min(_3487, 2097151u) << 2u), 2147483584u) >> 2u) * 4u));
    uint _3496 = _3482 + _3495;
    uint _3499 = min(_3487, 999999u);
    heap_RWByteAddressBuffer(_3499).Store<uint>((min(((_3496 < _3495) ? _3482 : _3496), 2147483584u) >> 2u) * 4 + 0, (6.0f < float(_3476)) ? _3475 : 0u);
}

[WaveSize(32)]
[numthreads(32, 1, 1)]
void main(SPIRV_Cross_Input stage_input)
{
    gl_WorkGroupID = stage_input.gl_WorkGroupID;
    gl_LocalInvocationIndex = stage_input.gl_LocalInvocationIndex;
    comp_main();
}

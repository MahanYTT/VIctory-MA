// 940c2635dc1312f4, compute: Screen-Space Radiance Probe GI sampling — SSS/translucent tile pass
// (tile list 1: reservoir resampling, L2 SH irradiance with bent-normal cone clamping,
//  material/SSS translucency decode + back-lit RGB9E5 probe radiance, distant sky fallback,
//  and octahedral specular probes).
// #1 non-replaced every-frame compute shader (0.243 ms avg / 0.458 ms max, 28/33 windows).
//
// Interface (matches translation 1:1):
// - b0, space0: UserData (8 dwords): ud[1].x = tab0, ud[1].y = tab1, ud[1].z = USER_GROUP_BASE (Other(260))
// - t252, space1: descriptor table slot lists
// - t253, space1: per-slot raw buffer view byte shifts
// - s0, s1, space0: immediate static samplers
// - ResourceDescriptorHeap: CBVs, raw SRVs, Buffer<float4>, Texture2D<float4>
// - u0.., space2: RWTexture2D<float4> outputs as descriptor-table UAVs (.tuavs)
//
// Optimizations vs translated DXIL (3,889 IR insts, 124 raw loads, 51 tex ops, 215 selects, 300 branches):
// - Native [WaveSize(32)] [numthreads(8, 4, 1)] (1 exact Ampere wave per thread group).
// - Collapses 27-branch matId flag switch + 50-block SSS decode tree (~950 IR insts) into 2 bitmask checks
//   + lazy matId==19 profile fetch; eliminates dead matId 21/22/29 path (tab0+384 bitmask buffer, env+1500,
//   and 4 dead SSS profile loads).
// - Collapses 3x duplicated probe-grid reservoir loops (~900 IR insts) into a single unified 6-pass loop
//   with loop-invariant grid/depth/shift terms hoisted outside.
// - Collapses 3x duplicated 27-FMad L2 SH evaluators (~600 IR insts) into a single unified [loop] evaluator.
// - Collapses 5x unrolled translucent RGB9E5 probe fetches into one compact [loop] (skipped if transTint==0).
// - Collapses 2x duplicated octahedral specular probe atlas samplers into one [loop] sharing the probe
//   tangent basis, tile coordinates, and atlas metadata.
// - Coalesces tab1/tab0 descriptor table loads and buffer loads (camBuf, giBuf, envBuf, cbMain, probeBuf).

cbuffer UserData : register(b0, space0)
{
    uint4 ud[2];
};

cbuffer CbMain : register(b128, space1)
{
    uint4 cbMain_d[32];
};

cbuffer CbTile : register(b129, space1)
{
    uint4 cbTile_d[181];
};

cbuffer CbCam : register(b130, space1)
{
    uint4 cbCam_d[13];
};

ByteAddressBuffer camBuf : register(t128, space1);
ByteAddressBuffer giBuf  : register(t129, space1);
ByteAddressBuffer envBuf : register(t130, space1);
ByteAddressBuffer expBuf : register(t131, space1);

ByteAddressBuffer probeBuf         : register(t0,  space2);
ByteAddressBuffer shBuf            : register(t1,  space2);
ByteAddressBuffer sssBuf           : register(t2,  space2);
Buffer<float4>    tileListBuf      : register(t3,  space2);
Texture2D<float4> depthTex         : register(t4,  space2);
Texture2D<float4> tileMaskTex      : register(t5,  space2);
Texture2D<float4> altDepthTex      : register(t6,  space2);
Texture2D<float4> gbufMatTex       : register(t7,  space2);
Texture2D<float4> gbufCTex         : register(t8,  space2);
Texture2D<float4> gbufDTex         : register(t9,  space2);
Texture2D<float4> gbufExtraTex     : register(t10, space2);
Texture2D<float4> gbufETex         : register(t11, space2);
Texture2D<float4> gbufNormRoughTex : register(t12, space2);
Texture2D<float4> hfTexA           : register(t13, space2);
Texture2D<float4> hfTexB           : register(t14, space2);
Buffer<float4>    noiseBuf         : register(t15, space2);
Texture2D<float4> bentNormTex      : register(t16, space2);
Buffer<float4>    transProbeBuf    : register(t17, space2);
Texture2D<float4> skyMapTex        : register(t18, space2);
Buffer<float4>    probeAgeBuf      : register(t19, space2);
Texture2D<float4> giFlagsTex       : register(t20, space2);
Texture2D<float4> probeAtlasTex    : register(t21, space2);
Texture2D<float4> gbufSpecNormTex  : register(t22, space2);
Buffer<float4>    probeColorBuf    : register(t23, space2);

// Output textures: descriptor-table UAVs (`.tuavs`, space2), one per tab1 entry the
// program stores to (uavTab1_<byte offset of the entry>). The host binds the view the
// title's table names there, or a null UAV of the dimension when it holds none.
RWTexture2D<float4> uavTab1_352 : register(u0, space2);
RWTexture2D<float4> uavTab1_384 : register(u1, space2);
RWTexture2D<float4> uavTab1_416 : register(u2, space2);
RWTexture2D<float4> uavTab1_448 : register(u3, space2);
RWTexture2D<float4> uavTab1_480 : register(u4, space2);
RWTexture2D<float4> uavTab1_512 : register(u5, space2);

ByteAddressBuffer t_tables : register(t252, space1);

SamplerState s0 : register(s0, space0);
SamplerState s1 : register(s1, space0);

static const uint NULL_VIEW_SLOT = 999999u;
static const uint RAW_MAX_OFFSET = 2147483584u;
static const uint BUF_MAX_INDEX  = 134217727u;

static const float INV_PI      = 0.318309873f;
static const float THREE_BY_PI = 0.954929531f;

uint srv_bias(uint idx)
{
    return ((ud[1].w >> (idx << 1u)) & 3u) << 2u;
}

uint tsrv_bias(uint idx)
{
    return ((ud[1].w >> (30u - (idx << 1u))) & 3u) << 2u;
}

uint table_word_at(uint table_dw_base, uint entry_byte_off)
{
    return t_tables.Load(table_dw_base + (entry_byte_off >> 3u));
}

uint raw_off(uint base_off, uint off)
{
    uint sum = base_off + off;
    return min(select(sum < base_off, off, sum), RAW_MAX_OFFSET);
}

float3 safe_normalize(float3 v, float3 fallback)
{
    float l2 = dot(v, v);
    return (l2 > 0.0f) ? (v * rsqrt(l2)) : fallback;
}

float safe_pow(float base, float exponent)
{
    if (base <= 0.0f)
    {
        return (exponent == 0.0f) ? 1.0f : 0.0f;
    }
    return exp2(exponent * log2(base));
}

float3 decode_oct24(float3 rgb)
{
    uint3 n8 = uint3(255.0f * rgb);
    uint n24 = n8.x | (n8.y << 8u) | (n8.z << 16u);
    float2 e = mad(0.000488400517f, float2(n24 & 4095u, (n24 >> 12u) & 4095u), -1.0f);
    float nz = 1.0f - abs(e.x) - abs(e.y);
    float t  = saturate(-nz);
    float2 xy = e + select(e >= 0.0f, -t, t);
    return safe_normalize(float3(xy, nz), float3(0.0f, 0.0f, 1.0f));
}

float3 decode_norm8x3(uint w)
{
    float3 n = mad(0.00784313772f, float3(w & 255u, (w >> 8u) & 255u, (w >> 16u) & 255u), -1.0f);
    return safe_normalize(n, float3(0.0f, 0.0f, 1.0f));
}

float3 reconstruct_ray(float2 ndc, float4 cam8, float4 cam24, float3 cam40)
{
    return float3(
        mad(cam8.z,  ndc.x, mad(cam8.w,  ndc.y, cam24.x)),
        mad(cam24.y, ndc.x, mad(cam24.z, ndc.y, cam24.w)),
        mad(cam40.x, ndc.x, mad(cam40.y, ndc.y, cam40.z)));
}

uint pack_rgb9e5(float3 rgb)
{
    float3 c = min(max(rgb, 0.0f), 65408.0f);
    float maxC = max(1.52587891e-05f, max(c.x, max(c.y, c.z)));
    uint e = (asuint(maxC) + 125845504u) & 2139095040u;
    float bias = asfloat(e);
    uint r = asuint(bias + c.x) & 511u;
    uint g = asuint(bias + c.y);
    uint b = asuint(bias + c.z);
    return ((e << 4u) + 268435456u) | (b << 18u) | (g << 9u) | r;
}

float3 unpack_rgb9e5(uint w)
{
    float scale = exp2((float)((int)(w >> 27u) - 24));
    return float3(w & 511u, (w >> 9u) & 511u, (w >> 18u) & 511u) * scale;
}

float hash24_to_unit(uint seed)
{
    uint h = seed & 16777215u;
    h = h * 12616645u + 1013904223u;
    h ^= (h >> 12u);
    h = (h & 16777215u) * 12616645u + 1289706101u;
    h ^= (h >> 12u);
    h = (h & 16777215u) * 12616645u + 1640531513u;
    h = (h & 16777215u) ^ (h >> 12u);
    return (float)h * 5.96046448e-08f;
}

struct SHBasis
{
    float b0, b1, b2, b3, b4, b5, b6, b7, b8;
};

float3 eval_probe_sh(uint shBase, int probeIdx, SHBasis b)
{
    uint elemOff = asuint(probeIdx) * 56u;
    uint4 u0 = shBuf.Load4(raw_off(shBase, elemOff));
    uint4 u1 = shBuf.Load4(raw_off(shBase, elemOff + 16u));
    uint4 u2 = shBuf.Load4(raw_off(shBase, elemOff + 32u));
    uint2 u3 = shBuf.Load2(raw_off(shBase, elemOff + 48u));

    float3 r0 = float3(f16tof32(u0.x),        f16tof32(u0.x >> 16u), f16tof32(u0.y));
    float3 r1 = float3(f16tof32(u0.y >> 16u), f16tof32(u0.w >> 16u), f16tof32(u1.y >> 16u));
    float3 r2 = float3(f16tof32(u0.z),        f16tof32(u0.z >> 16u), f16tof32(u0.w));
    float3 r3 = float3(f16tof32(u1.x),        f16tof32(u1.x >> 16u), f16tof32(u1.y));
    float3 r4 = float3(f16tof32(u1.z),        f16tof32(u1.z >> 16u), f16tof32(u1.w));
    float3 r5 = float3(f16tof32(u2.x),        f16tof32(u2.x >> 16u), f16tof32(u2.y));
    float3 r6 = float3(f16tof32(u2.z),        f16tof32(u2.z >> 16u), f16tof32(u2.w));
    float3 r7 = float3(f16tof32(u1.w >> 16u), f16tof32(u2.y >> 16u), f16tof32(u2.w >> 16u));
    float3 r8 = float3(f16tof32(u3.x),        f16tof32(u3.x >> 16u), f16tof32(u3.y));

    float3 acc = r0 * b.b0;
    acc = mad(r1, b.b1, acc);
    acc = mad(r2, b.b2, acc);
    acc = mad(r3, b.b3, acc);
    acc = mad(r4, b.b4, acc);
    acc = mad(r5, b.b5, acc);
    acc = mad(r6, b.b6, acc);
    acc = mad(r7, b.b7, acc);
    acc = mad(r8, b.b8, acc);
    return max(0.0f, acc);
}

[WaveSize(32)]
[numthreads(8, 4, 1)]
void main(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint groupId = gid.x + ud[1].z;
    const uint t1Base  = (ud[1].y >> 5u) << 2u;

    // 1. Load main CBV, full-res viewport dimensions, and resolve tile list 1 pixel coordinate.
    const uint camBias = srv_bias(0u);
    float4 cam68 = asfloat(camBuf.Load4(camBias + 68u));

    uint4 cbMain496 = cbMain_d[31];
    const int   maxLayers        = asint(cbMain496.y);
    const uint  checkerboardMode = cbMain496.z;
    const float bentPowDefault   = asfloat(cbMain496.w);

    uint tilesW = ((uint)cam68.x + 15u) >> 4u;
    uint tilesH = ((uint)cam68.y + 15u) >> 4u;
    uint shiftAmt = select(checkerboardMode != 0u, 2u, 3u);
    uint maskAmt  = select(checkerboardMode != 0u, 2u, 6u);
    uint tileIdx  = tilesW * tilesH + (groupId >> shiftAmt);

    uint tileWord = WaveReadLaneFirst(asuint(tileListBuf[min(tileIdx, BUF_MAX_INDEX)].x));

    uint localX = ((groupId << 3u) & 8u) + gtid.x;
    uint localY = ((groupId & maskAmt) << 1u) + gtid.y;
    uint pixX   = (tileWord & 65535u) + localX;
    uint pixY   = (tileWord >> 16u) + select(checkerboardMode != 0u, ((tileWord + localX) & 1u) + (localY << 1u), localY);
    const uint2 pix = uint2(pixX, pixY);

    float4 screenParams = asfloat(cbMain_d[1]);
    if (((float)pixX > screenParams.x - 1.0f) | ((float)pixY > screenParams.y - 1.0f))
    {
        return;
    }

    uint2 cbMain32zw = cbMain_d[2].zw; // +32 .zw
    const uint frameIndex = cbMain32zw.x;
    const uint packFlag   = cbMain32zw.y;

    // 2. Optional 16x16 tile skip mask first (wave-uniform scalarized), then depth == 0 -> unified early clear.
    uint2 tileEnable = cbTile_d[157].zw; // +2512 .zw
    bool doClear = false;
    if ((tileEnable.x != 0u) && (tileEnable.y != 0u))
    {
        uint2 tileCoord = pix >> 4u;
        uint tm = (WaveActiveAllEqual(tileCoord.x) && WaveActiveAllEqual(tileCoord.y))
            ? WaveReadLaneFirst(asuint(tileMaskTex.Load(int3(tileCoord, 0)).x))
            : asuint(tileMaskTex.Load(int3(tileCoord, 0)).x);
        doClear = (tm != 0u);
    }
    float depth = doClear ? 0.0f : depthTex.Load(int3(pix, 0)).x;
    if (!doClear)
    {
        doClear = (depth == 0.0f);
    }

    if (doClear)
    {
        if (packFlag != 0u)
        {
            RWTexture2D<float4> outDiffP = uavTab1_480;
            outDiffP[pix] = 0.0f;
        }
        else
        {
            RWTexture2D<float4> outDiffU = uavTab1_448;
            outDiffU[pix] = 0.0f;
        }
        uavTab1_352[pix] = 0.0f;
        uavTab1_384[pix] = 0.0f;
        uavTab1_416[pix] = 0.0f;
        if (((pixX | pixY) & 1u) == 0u)
        {
            uavTab1_512[pix >> 1u] = 0.0f;
        }
        return;
    }

    // 3. Reconstruct camera ray, full-res depth, world position, and G-buffer flags.
    const float2 uv = saturate((float2(pix) + 0.5f) * screenParams.zw);

    float4 cam8  = asfloat(camBuf.Load4(camBias + 8u));
    float4 cam24 = asfloat(camBuf.Load4(camBias + 24u));
    float3 cam40 = asfloat(camBuf.Load3(camBias + 40u));

    float2 fullPixF = cam68.xy * uv;
    uint2  fullPix  = uint2(fullPixF);
    float2 fullNdc  = float2(
        mad(cam68.z + cam68.z, (float)fullPix.x + 0.5f, -1.0f),
        mad(-(cam68.w + cam68.w), (float)fullPix.y + 0.5f, 1.0f));
    float3 rayDir  = reconstruct_ray(fullNdc, cam8, cam24, cam40);

    bool useAltDepth = (cbMain_d[20].y & 1u) != 0u;
    float fullDepth = useAltDepth
        ? abs(altDepthTex.Load(int3(fullPix, 0)).x)
        : (all(fullPix == pix) ? depth : depthTex.Load(int3(fullPix, 0)).x);

    float linearZ    = cam8.x / ((cam8.y + 1.0f) - fullDepth);
    float invLinearZ = 1.0f / linearZ;
    float3 posRel    = rayDir * linearZ;

    // 4. Compact material/SSS translucency decode (verified bit-exact across all 32 matIds).
    const uint giBias  = srv_bias(1u);
    const uint envBias = srv_bias(2u);

    uint  gbufMatY    = asuint(gbufMatTex.Load(int3(fullPix, 0)).y);
    bool  isFoliage   = ((gbufMatY >> 3u) & 1u) != 0u;
    float foliageMask = select(isFoliage, 1.0f, 0.0f);

    bool   hasTrans  = false;
    bool   isSub3    = false;
    float  sssThick  = 0.0f;
    float3 transTint = 0.0f;

    if (((gbufMatY & 3u) != 1u) & ((gbufMatY & 7u) != 4u))
    {
        uint  matId  = ((uint)(255.0f * gbufCTex.Load(int3(fullPix, 0)).w)) & 31u;
        float gbufDw = gbufDTex.Load(int3(fullPix, 0)).w;

        [branch]
        if (matId == 19u)
        {
            hasTrans = true;
            sssThick = gbufDw;
            float2 extraZW = gbufExtraTex.Load(int3(fullPix, 0)).zw;
            uint val16 = ((uint)(255.0f * extraZW.y) << 8u) + (uint)(255.0f * extraZW.x);
            uint profIdx = envBuf.Load(envBias + select(val16 > 32767u, 1504u, 1508u));

            uint sssBase = tsrv_bias(2u);
            uint profOff = profIdx * 48u;
            float3 sssRGB = asfloat(sssBuf.Load3(raw_off(sssBase, profOff + 16u))) * 0.00100000005f;
            if (any(sssRGB > 0.0f))
            {
                float3 p36 = asfloat(sssBuf.Load3(raw_off(sssBase, profOff + 36u)));
                float d = lerp(p36.y, p36.z, safe_pow(max(1.0f - sssThick, 0.0f), p36.x));
                float3 e = exp2((-0.48089835f * d) / max(9.99999975e-05f, sssRGB));
                transTint = (0.25f * e * mad(e, e, 3.0f)) * THREE_BY_PI;
            }
        }
        else
        {
            uint matBit = 1u << matId;
            bool alwaysTrans = (matBit & 0x181400A0u) != 0u; // matId in {5, 7, 18, 20, 27, 28}
            bool condTrans   = ((matBit & 0x0000181Cu) != 0u) & (gbufDw > 0.0f); // matId in {2, 3, 4, 11, 12}
            hasTrans = alwaysTrans | condTrans;
            if (hasTrans)
            {
                bool doScalar = (matId == 5u) | (matId == 27u) | (gbufDw > 0.0f);
                if (doScalar)
                {
                    float oneMinusEy = 1.0f - gbufETex.Load(int3(fullPix, 0)).y;
                    float thickIn = select(
                        matId == 27u,
                        (float)(((uint)(255.0f * gbufDw) >> 4u) & 15u) * 0.0666666701f,
                        gbufDw);
                    sssThick = saturate(oneMinusEy * thickIn);
                    float s = 0.200000003f * sssThick;
                    if (s > 0.0f)
                    {
                        float a = saturate(sssThick + sssThick);
                        float e = exp2(mad(a * a, 0.0913706869f, -0.0961796716f) / max(9.99999975e-05f, s));
                        float v = (0.25f * e * mad(e, e, 3.0f)) * THREE_BY_PI;
                        transTint = v.xxx;
                    }
                }
            }
        }
        isSub3 = hasTrans & ((gbufMatY & 7u) == 3u);
    }

    // 5. Decode G-buffer normal/roughness, blue noise, and jittered probe grid pos
    //    (worldPos + heightfield tint deferred past the probe loop to shrink live VGPRs).
    float4 normRough = gbufNormRoughTex.Load(int3(pix, 0));
    float3 N = decode_oct24(normRough.xyz);
    float  roughLin = (float)(((uint)(255.0f * normRough.w)) & 127u) * 0.00787401572f;
    float  roughSq  = max(0.00100000005f, roughLin * roughLin);

    uint3 gridMeta = giBuf.Load3(giBias + 1796u); // gridW, gridH, cellSize
    const uint  gridW     = gridMeta.x;
    const uint  gridH     = gridMeta.y;
    const float cellSizeF = (float)gridMeta.z;

    uint noiseIdx  = (pixX & 127u) | ((pixY << 7u) & 16256u) | ((frameIndex << 14u) & 114688u);
    uint noiseWord = asuint(noiseBuf[noiseIdx].x);
    float2 bnXY    = ((float2(noiseWord & 255u, (noiseWord >> 8u) & 255u) + 0.5f) * 0.00390625f) * 2.0f - 1.0f;
    uint   bnZBits = asuint(((float)((noiseWord >> 16u) & 255u) + 0.5f) * 0.00390625f);

    float  jitterScale = asfloat(cbMain_d[6].z); // +96 .z
    float2 jitterDir   = bnXY * jitterScale;
    uint2  jitPix      = uint2(mad(cellSizeF, jitterDir, fullPixF));
    float2 jitNdc      = float2(
        mad(cam68.z + cam68.z, (float)jitPix.x + 0.5f, -1.0f),
        mad(-(cam68.w + cam68.w), (float)jitPix.y + 0.5f, 1.0f));
    float3 jitRay   = reconstruct_ray(jitNdc, cam8, cam24, cam40);
    float  jitDepth = useAltDepth
        ? abs(altDepthTex.Load(int3(jitPix, 0)).x)
        : depthTex.Load(int3(jitPix, 0)).x;
    float  jitZ     = cam8.x / ((cam8.y + 1.0f) - jitDepth);
    float3 jitPos   = jitRay * jitZ;

    float negPlaneD = -dot(posRel, N);
    float relPlaneD = abs(dot(jitPos, N) + negPlaneD) * invLinearZ;
    float jitAtten  = mad(exp2(-10000.0f * (relPlaneD * relPlaneD)), 0.75f, 0.25f);
    float2 gridPos  = mad(jitAtten, jitterDir, fullPixF / cellSizeF);

    // 6. Unified 6-pass probe-grid reservoir sampling (2x2 footprint + 2 fallback neighbors).
    const uint probeBase = tsrv_bias(0u);

    int4   topIdx    = int4(-1, -1, -1, -1);
    float4 topWeight = 0.0f;
    int    bestFallbackIdx   = -1;
    float  bestFallbackScore = 0.0f;
    int    risIdx            = -1;
    float  risWeightSum      = 0.0f;
    uint3  selProbeRaw       = 0u;

    if (maxLayers > 0)
    {
        const int    maxGridX       = (int)gridW - 1;
        const int    maxGridY       = (int)gridH - 1;
        const uint   gridStride     = gridW * gridH;
        const uint   probeStepBytes = gridStride * 12u;
        const float2 gridSizeF      = float2((float)gridW, (float)gridH);
        const float  invSafeZ       = 1.0f / max(9.99999975e-06f, linearZ);
        const int    layerCap       = min(maxLayers, 4096);
        // Project ray basis onto N and hoist affine probe-coordinate transforms once outside the loop.
        const float3 rayNDot = float3(
            dot(float3(cam8.z,  cam24.y, cam40.x), N),
            dot(float3(cam8.w,  cam24.z, cam40.y), N),
            dot(float3(cam24.x, cam24.w, cam40.z), N));
        const float2 gridStep      = gridSizeF * cam68.zw;
        const float2 gridBias      = mad(0.5f, gridStep, -gridPos);
        const float2 rayPlaneScale = float2(2.0f * rayNDot.x * cam68.z, -2.0f * rayNDot.y * cam68.w);
        const float  rayPlaneBias  = rayNDot.z + rayNDot.x * (cam68.z - 1.0f) + rayNDot.y * (1.0f - cam68.w);

        const int2   baseCell = int2(gridPos - 0.5f);
        const int2   curCell  = int2(gridPos);
        const float2 cellDiff = (0.5f - gridPos) + floor(gridPos);
        const int    stepX    = select(cellDiff.x < 0.0f, -1, select(cellDiff.x > 0.0f, 1, 0));
        const int    stepY    = select(cellDiff.y < 0.0f, -1, select(cellDiff.y > 0.0f, 1, 0));
        uint  minSlot = 0u;
        float minW    = 0.0f;
        float minLogW = 0.0f;

        [loop]
        for (uint pass = 0u; pass < 6u; ++pass)
        {
            if ((pass >= 4u) & (risWeightSum != 0.0f))
            {
                break;
            }

            int cx = select(pass < 4u, baseCell.x + (int)(pass >> 1u), select(pass == 4u, curCell.x + stepX, curCell.x));
            int cy = select(pass < 4u, baseCell.y + (int)(pass & 1u),  select(pass == 4u, curCell.y,         curCell.y + stepY));
            uint cellIdx  = (uint)clamp(cy, 0, maxGridY) * gridW + (uint)clamp(cx, 0, maxGridX);
            uint probeIdx = cellIdx;
            uint probeOff = cellIdx * 12u;

            [loop]
            for (int layer = 0; layer < layerCap; ++layer)
            {
                uint3 pRaw = probeBuf.Load3(raw_off(probeBase, probeOff));
                float pZ = asfloat(pRaw.y);
                if (pZ < 0.0f)
                {
                    break;
                }

                uint pWord0 = pRaw.x;
                float absDz  = abs(pZ - linearZ);
                float wDepth = saturate(mad(-1.33333337f, absDz * invSafeZ, 1.0f));

                float ndot = 0.0f;
                bool haveNdot = false;
                if (risWeightSum == 0.0f)
                {
                    float3 pN = decode_norm8x3(pRaw.z);
                    ndot = max(0.0f, dot(pN, N));
                    haveNdot = true;
                    float fbScore = max(0.5f, ndot) / (absDz + 1.0f);
                    if (fbScore > bestFallbackScore)
                    {
                        bestFallbackScore = fbScore;
                        bestFallbackIdx   = (int)probeIdx;
                        selProbeRaw       = pRaw;
                    }
                }

                if ((wDepth > 0.0f) && (!haveNdot || (ndot > 0.0f)))
                {
                    float2 pCoord  = float2(pWord0 & 8191u, (pWord0 >> 13u) & 8191u);
                    float  pDotN   = (dot(rayPlaneScale, pCoord) + rayPlaneBias) * pZ;
                    float  pPlaneD = abs(pDotN + negPlaneD) * invLinearZ;
                    float  pPlane2 = pPlaneD * pPlaneD;
                    // IEEE-754 binary32: exp2(-500000 * 0.00031) == 0.0f strictly.
                    if (pPlane2 < 0.00031f)
                    {
                        if (!haveNdot)
                        {
                            // Every encoded component is >= 1/255 in magnitude, so len2 > 0 always.
                            float3 pNraw = mad(0.00784313772f, float3(pRaw.z & 255u, (pRaw.z >> 8u) & 255u, (pRaw.z >> 16u) & 255u), -1.0f);
                            float ndotRaw = dot(pNraw, N);
                            if (ndotRaw > 0.0f)
                            {
                                ndot = ndotRaw * rsqrt(dot(pNraw, pNraw));
                            }
                        }

                        if (ndot > 0.0f)
                        {
                            float2 dGrid = mad(gridStep, pCoord, gridBias);
                            // Fuse spatial + plane exponentials into one SFU exp2.
                            float expArg = mad(-500000.0f, pPlane2, -2.88539004f * dot(dGrid, dGrid));
                            float wGeo   = (expArg > -149.0f) ? exp2(expArg) : 0.0f;
                            float w      = ((ndot * ndot) * wGeo) * wDepth;

                            if (w > 0.0f)
                            {
                                risWeightSum += w;
                                float u = hash24_to_unit(probeIdx + bnZBits);
                                if (u * risWeightSum < w)
                                {
                                    risIdx      = (int)probeIdx;
                                    selProbeRaw = pRaw;
                                }

                                bool take = (u > 0.0f) && ((minW <= 0.0f) || (log2(u) > w * minLogW));
                                if (take)
                                {
                                    topIdx    = select(uint4(0u, 1u, 2u, 3u) == minSlot, (int)probeIdx, topIdx);
                                    topWeight = select(uint4(0u, 1u, 2u, 3u) == minSlot, w,             topWeight);
                                    minSlot = 0u; minW = topWeight.x;
                                    if (topWeight.y < minW) { minSlot = 1u; minW = topWeight.y; }
                                    if (topWeight.z < minW) { minSlot = 2u; minW = topWeight.z; }
                                    if (topWeight.w < minW) { minSlot = 3u; minW = topWeight.w; }
                                    if (minW > 0.0f) minLogW = log2(minW);
                                }
                            }
                        }
                    }
                }

                if ((pWord0 & 0x80000000u) == 0u)
                {
                    break;
                }
                probeIdx += gridStride;
                probeOff += probeStepBytes;
            }
        }
    }

    const bool noProbeFound  = (risWeightSum == 0.0f);
    const int  selectedProbe = select(risIdx != -1, risIdx, bestFallbackIdx);

    // 7. 5-tap bent-normal cross filter (Wave32 shuffles for interior 8x4 lanes when non-checkerboard).
    int2 maxPix = int2(screenParams.xy) - 1;
    int2 pI = int2(pix);
    float3 bnC  = mad(bentNormTex.Load(int3(pI, 0)).xyz, 2.0f, -1.0f);
    float4 bnCL = float4(bnC, length(bnC));
    float4 bnRL, bnLL, bnDL, bnUL;
    if (checkerboardMode == 0u)
    {
        uint lane       = WaveGetLaneIndex();
        uint activeMask = WaveActiveBallot(true).x;

        uint lR = (gtid.x < 7u) ? (lane + 1u) : lane;
        uint lL = (gtid.x > 0u) ? (lane - 1u) : lane;
        uint lD = (gtid.y < 3u) ? (lane + 8u) : lane;
        uint lU = (gtid.y > 0u) ? (lane - 8u) : lane;

        bool okR = (gtid.x < 7u) && ((activeMask & (1u << lR)) != 0u);
        bool okL = (gtid.x > 0u) && ((activeMask & (1u << lL)) != 0u);
        bool okD = (gtid.y < 3u) && ((activeMask & (1u << lD)) != 0u);
        bool okU = (gtid.y > 0u) && ((activeMask & (1u << lU)) != 0u);

        bnRL = WaveReadLaneAt(bnCL, okR ? lR : lane);
        bnLL = WaveReadLaneAt(bnCL, okL ? lL : lane);
        bnDL = WaveReadLaneAt(bnCL, okD ? lD : lane);
        bnUL = WaveReadLaneAt(bnCL, okU ? lU : lane);

        if (!okR) { float3 v = mad(bentNormTex.Load(int3(min(pI.x + 1, maxPix.x), pI.y, 0)).xyz, 2.0f, -1.0f); bnRL = float4(v, length(v)); }
        if (!okL) { float3 v = mad(bentNormTex.Load(int3(max(pI.x - 1, 0),        pI.y, 0)).xyz, 2.0f, -1.0f); bnLL = float4(v, length(v)); }
        if (!okD) { float3 v = mad(bentNormTex.Load(int3(pI.x, min(pI.y + 1, maxPix.y), 0)).xyz, 2.0f, -1.0f); bnDL = float4(v, length(v)); }
        if (!okU) { float3 v = mad(bentNormTex.Load(int3(pI.x, max(pI.y - 1, 0),        0)).xyz, 2.0f, -1.0f); bnUL = float4(v, length(v)); }
    }
    else
    {
        float3 vR = mad(bentNormTex.Load(int3(min(pI.x + 1, maxPix.x), pI.y, 0)).xyz, 2.0f, -1.0f);
        float3 vL = mad(bentNormTex.Load(int3(max(pI.x - 1, 0),        pI.y, 0)).xyz, 2.0f, -1.0f);
        float3 vD = mad(bentNormTex.Load(int3(pI.x, min(pI.y + 1, maxPix.y), 0)).xyz, 2.0f, -1.0f);
        float3 vU = mad(bentNormTex.Load(int3(pI.x, max(pI.y - 1, 0),        0)).xyz, 2.0f, -1.0f);
        bnRL = float4(vR, length(vR));
        bnLL = float4(vL, length(vL));
        bnDL = float4(vD, length(vD));
        bnUL = float4(vU, length(vU));
    }

    float wR = select(dot(bnRL.xyz, N) > 0.0f, 0.800000012f, 0.0f);
    float wL = select(dot(bnLL.xyz, N) > 0.0f, 0.800000012f, 0.0f);
    float wD = select(dot(bnDL.xyz, N) > 0.0f, 0.800000012f, 0.0f);
    float wU = select(dot(bnUL.xyz, N) > 0.0f, 0.800000012f, 0.0f);

    float invBnW   = 1.0f / (1.0f + wR + wL + wD + wU);
    float3 bnAvg   = (bnC + wR * bnRL.xyz + wL * bnLL.xyz + wD * bnDL.xyz + wU * bnUL.xyz) * invBnW;
    float bnLenAvg = (bnCL.w + wR * bnRL.w + wL * bnLL.w + wD * bnDL.w + wU * bnUL.w) * invBnW;
    float3 bentVec = safe_normalize(bnAvg, float3(0.0f, 0.0f, 0.0f)) * bnLenAvg;
    float  bentLen = length(bentVec);

    float4 cbMain224 = asfloat(cbMain_d[14]);
    float3 shDir   = N;
    float  aoFinal = bentLen;
    float  coneCos = -1.0f;
    if (bentLen < 1.0f)
    {
        float camScale = asfloat(cbCam_d[5].y); // +80 .y
        float distT    = saturate(0.0500000007f * camScale * cam68.y * invLinearZ);
        float pExp     = lerp(cbMain224.x, select(isFoliage, cbMain224.y, bentPowDefault), distT);
        aoFinal        = safe_pow(bentLen, pExp);

        float aoWeight = asfloat(cbMain_d[13].w); // +208 .w
        if (hasTrans)
        {
            float aoWeightTrans = asfloat(cbMain_d[15].z); // +240 .z
            aoWeight = lerp(aoWeight, aoWeightTrans, saturate(sssThick + sssThick));
        }
        float aoBlend = mad(aoWeight, aoFinal - 1.0f, 1.0f);
        coneCos       = saturate(1.0f - aoBlend);
        if (aoBlend > 0.0f)
        {
            float3 bentUnit = (aoFinal > 0.0f) ? (bentVec / aoFinal) : float3(0.0f, 0.0f, 0.0f);
            shDir = safe_normalize(lerp(bentUnit, N, aoBlend), N);
        }
    }

    float c2 = coneCos * coneCos;
    float oneMinusC2 = 1.0f - c2;
    float z1 = 0.488602519f * mad(-c2, coneCos, 1.0f);
    float z2 = mad(3.0f, mad(-c2, c2, 1.0f), -2.0f * oneMinusC2);

    SHBasis shB;
    shB.b0 = 0.886227012f * oneMinusC2;
    shB.b1 = (2.09439516f * shDir.x) * z1;
    shB.b2 = (2.09439516f * shDir.y) * z1;
    shB.b3 = (2.09439516f * shDir.z) * z1;
    shB.b4 = (0.858085513f * shDir.x * shDir.z) * z2;
    shB.b5 = (0.858085513f * shDir.y * shDir.z) * z2;
    shB.b6 = (0.858085513f * shDir.x * shDir.y) * z2;
    shB.b7 = (0.429042757f * (shDir.x * shDir.x - shDir.y * shDir.y)) * z2;
    shB.b8 = mad(shDir.z * shDir.z, 0.743123889f, -0.247707963f) * z2;

    // 8. Unified L2 SH evaluation across top-4 probes (fallback evaluated only if sum == 0).
    const uint shBase = tsrv_bias(1u);

    float3 shAcc  = 0.0f;
    float  shWSum = 0.0f;

    [unroll]
    for (uint k = 0u; k < 4u; ++k)
    {
        int pid  = (k == 0u) ? topIdx.x    : (k == 1u) ? topIdx.y    : (k == 2u) ? topIdx.z    : topIdx.w;
        float pw = (k == 0u) ? topWeight.x : (k == 1u) ? topWeight.y : (k == 2u) ? topWeight.z : topWeight.w;
        if ((pw > 0.0f) & (pid != -1))
        {
            float3 rgb = eval_probe_sh(shBase, pid, shB);
            float3 comp = select(rgb > 1.0f, sqrt(rgb), rgb);
            shAcc  = mad(comp, pw, shAcc);
            shWSum += pw;
        }
    }

    float2 expCur = asfloat(expBuf.Load2(srv_bias(3u)));

    float3 diffIrr;
    if (shWSum > 0.0f)
    {
        float3 avg = shAcc / shWSum;
        float3 expanded = select(avg > 1.0f, avg * avg, avg);
        diffIrr = (expanded * INV_PI) * expCur.x;
    }
    else
    {
        float3 fallbackSh = eval_probe_sh(shBase, selectedProbe, shB);
        diffIrr = (fallbackSh * INV_PI) * expCur.x;
    }

    // 9. Translucent back-lit RGB9E5 probe radiance (only when hasTrans && non-zero transTint).
    [branch]
    if (hasTrans & any(transTint > 0.0f))
    {
        float3 transAcc  = 0.0f;
        float  transWSum = 0.0f;

        [unroll]
        for (uint k = 0u; k < 4u; ++k)
        {
            int pid  = (k == 0u) ? topIdx.x    : (k == 1u) ? topIdx.y    : (k == 2u) ? topIdx.z    : topIdx.w;
            float pw = (k == 0u) ? topWeight.x : (k == 1u) ? topWeight.y : (k == 2u) ? topWeight.z : topWeight.w;
            if (pw > 0.0f)
            {
                float3 rgb = unpack_rgb9e5(asuint(transProbeBuf[min(asuint(pid), BUF_MAX_INDEX)].x));
                transAcc  = mad(rgb, pw, transAcc);
                transWSum += pw;
            }
        }

        float3 transIrr = (transWSum > 0.0f)
            ? (transAcc / transWSum)
            : unpack_rgb9e5(asuint(transProbeBuf[min(asuint(selectedProbe), BUF_MAX_INDEX)].x));
        diffIrr = mad(transIrr * transTint, expCur.x, diffIrr);
    }

    // 10. Distant ambient tint, sky fallback, and deferred heightfield tint (post-loop to keep VGPRs low).
    float3 worldPos = posRel - asfloat(cbCam_d[12].xyz);
    float4 cbMain416  = asfloat(cbMain_d[26]);
    float  cbMain464z = asfloat(cbMain_d[29].z); // +464 .z
    float  distFade   = lerp(
        saturate(mad(linearZ, cbMain416.x, cbMain416.y)),
        saturate(mad(linearZ, cbMain416.z, cbMain416.w)),
        cbMain464z);

    float3 ambientTint = asfloat(giBuf.Load3(giBias + 2016u));
    diffIrr = mad(ambientTint, distFade * foliageMask, diffIrr);

    float skyWeight = asfloat(giBuf.Load(giBias + 1860u));
    if (skyWeight > 0.0f)
    {
        float2 cbMain432  = asfloat(cbMain_d[27].xy);
        float  skyExp     = asfloat(giBuf.Load(giBias + 1868u));
        float  skyLodMax  = asfloat(cbTile_d[138].w); // +2208 .w
        float4 skyUVXform = asfloat(cbTile_d[139]);
        float3 envSkyTint = asfloat(envBuf.Load3(envBias + 1276u));

        float hTerm  = safe_pow(saturate(mad(worldPos.z, cbMain432.x, cbMain432.y)), skyExp);
        float skyLod = skyLodMax * saturate(1.0f - hTerm);
        float2 skyUV = mad(skyUVXform.zw, worldPos.xy, skyUVXform.xy);

        float3 skySample = skyMapTex.SampleLevel(s1, skyUV, skyLod).xyz;

        float4 skyCircle = asfloat(cbTile_d[141]);
        float3 skyAdd    = asfloat(cbTile_d[180].yzw); // +2880 .yzw

        float skyGain  = skyWeight * (distFade * aoFinal);
        float nzBias   = 0.100000001f - N.z;
        float nzWeight = mad(saturate(1.0f - nzBias), hTerm, saturate(nzBias));
        float3 skyContrib = (mad(skySample, skyGain, skyAdd) * envSkyTint) * nzWeight;

        float radialFade = 1.0f;
        if (skyCircle.z != -1.0f)
        {
            float dist2D = length(worldPos.xy - skyCircle.xy);
            float t = saturate(mad(skyCircle.z, dist2D, -skyCircle.w) / (1.0f - skyCircle.w));
            radialFade = mad(t * t, mad(-2.0f, t, 3.0f), 9.99999975e-05f);
        }
        diffIrr = mad(skyContrib, radialFade, diffIrr);
    }

    float  hfMinZ = asfloat(envBuf.Load(envBias + 1744u));
    float3 hfP0   = asfloat(envBuf.Load3(envBias + 1756u)); // maxZ, scaleX, scaleY
    float2 hfBias = asfloat(envBuf.Load2(envBias + 1772u));
    float4 gi1944 = asfloat(giBuf.Load4(giBias + 1944u)); // fogSlope, fogBias, hfFadeRange, hfStrength
    float4 gi1960 = asfloat(giBuf.Load4(giBias + 1960u)); // tintA.rgb, tintB.r
    float4 gi1976 = asfloat(giBuf.Load4(giBias + 1976u)); // tintB.g, tintB.b, unused, hfHeightBias

    float2 hfUV   = mad(hfP0.yz, worldPos.xy, hfBias);
    float hfTex0  = hfTexA.SampleLevel(s0, hfUV, 0.0f).x;
    float hfTex1  = hfTexB.SampleLevel(s0, hfUV, 0.0f).x;

    float invHfRange = 1.0f / gi1944.z;
    invHfRange = select(isinf(invHfRange), abs(invHfRange), invHfRange);
    float hfDelta = mad(-(hfP0.x - hfMinZ), hfTex0, worldPos.z - hfMinZ) - gi1976.w;
    float tHeight = saturate(mad(-gi1944.z, hfTex1, hfDelta) * invHfRange);
    float tDist   = max(0.0f, (1.0f - foliageMask) - saturate(mad(linearZ, gi1944.x, gi1944.y)));
    float3 tintC  = lerp(gi1960.xyz, float3(gi1960.w, gi1976.xy), tDist);
    float  tMask  = saturate(hfTex1 * gi1944.w);
    float3 hfTint = lerp(1.0f, tintC, tMask * (1.0f - tHeight));

    float3 diffFinal = (diffIrr * hfTint) * expCur.y;
    if (packFlag != 0u)
    {
        RWTexture2D<float4> outDiffP = uavTab1_480;
        outDiffP[pix] = asfloat(pack_rgb9e5(diffFinal)).xxxx;
    }
    else
    {
        RWTexture2D<float4> outDiffU = uavTab1_448;
        outDiffU[pix] = float4(diffFinal, 0.0f);
    }

    // 11. Store GI roughness/probe-age metadata (and prefetch probeColorBuf for even pixels).
    const uint probeMetaIdx = min(asuint(selectedProbe), BUF_MAX_INDEX);
    const bool isEvenPix    = ((pixX | pixY) & 1u) == 0u;
    uint  ageByte  = asuint(probeAgeBuf[probeMetaIdx].y);
    uint  p16Early = isEvenPix ? asuint(probeColorBuf[probeMetaIdx].x) : 0u;
    float agePow   = asfloat(cbMain_d[8].x);
    float ageVal   = safe_pow(max(mad(-0.00392156886f, (float)ageByte, 1.0f), 0.0f), agePow);

    float bentDotN = saturate(1.17647052f * dot(shDir * bentLen, N));
    uint  metaWord = select(noProbeFound, 128u, 0u) | ((uint)(7.0f * bentDotN) << 4u) | (uint)(15.0f * ageVal);
    RWTexture2D<float4> outMetaTex = uavTab1_352;
    outMetaTex[pix] = float4(asfloat(metaWord), 0.0f, 0.0f, 0.0f);

    // 12. Specular octahedral probe atlas lookups (unified [loop] sharing tangent basis & probe header).
    uint giFlags = asuint(giFlagsTex.Load(int3(pix, 0)).y);
    const bool doSpec1 = (giFlags & 4u) != 0u;
    const bool doSpec2 = ((giFlags >> 3u) & 1u) != 0u;

    RWTexture2D<float4> outSpec1Tex = uavTab1_384;
    if (!doSpec1)
    {
        outSpec1Tex[pix] = 0.0f;
    }
    if (!doSpec2)
    {
        uavTab1_416[pix] = 0.0f;
    }

    if (doSpec1 | doSpec2)
    {
        float3 viewDir      = safe_normalize(select(linearZ < 0.0f, -posRel, posRel), float3(0.0f, 0.0f, 1.0f));
        float2 invAtlasSize = asfloat(giBuf.Load2(giBias + 1812u));
        float  mipScale     = asfloat(cbMain_d[16].y); // +256 .y
        float3 pN           = decode_norm8x3(selProbeRaw.z);

        // Shared Frisvad/Duff tangent basis and atlas tile origin for both specular lobes.
        float s        = select(pN.z >= 0.0f, 1.0f, -1.0f);
        float invDenom = 1.0f / (pN.z + s);
        float a        = pN.y * invDenom;
        float b        = pN.x * invDenom;
        float ab       = a * pN.x;
        float3 basisX  = float3(mad(b, s * pN.x, -1.0f), s * ab, s * pN.x);
        float3 basisY  = float3(ab, mad(a, pN.y, -s), pN.y);
        float2 tileXY  = float2((float)((asuint(selectedProbe) << 3u) & 2040u), (float)((asuint(selectedProbe) >> 5u) & 134217720u));

        [loop]
        for (uint sp = 0u; sp < 2u; ++sp)
        {
            if (select(sp == 0u, !doSpec1, !doSpec2))
            {
                continue;
            }

            float3 surfN = N;
            float  rSq   = roughSq;
            if (sp == 0u)
            {
                float4 specNR = gbufSpecNormTex.Load(int3(pix, 0));
                surfN = decode_oct24(specNR.xyz);
                rSq   = max(0.00100000005f, specNR.w * specNR.w);
            }

            float3 R  = mad(surfN, -2.0f * dot(viewDir, surfN), viewDir);
            float  lx = dot(R, basisX);
            float  ly = dot(R, basisY);
            float  lz = dot(R, pN);

            float ax = abs(lx);
            float ay = abs(ly);
            float t  = min(ax, ay) / (max(ax, ay) + 5.42101086e-20f);
            float poly = mad(t, -0.0251390971f, 0.0419038832f);
            poly = mad(poly, t, 0.08817707f);
            poly = mad(poly, t, -0.247333735f);
            poly = mad(poly, t, 0.00615720171f);
            poly = mad(poly, t, 0.636226535f);
            float phi = select(ax < ay, mad(-poly, t, 0.999995947f), mad(poly, t, 4.06758545e-06f));

            float r  = sqrt(1.0f - abs(lz));
            float v  = r * phi;
            float u  = mad(r, -phi, r);
            float eu = asfloat(asuint(select(lz < 0.0f, 1.0f - v, u)) ^ (asuint(lx) & 0x80000000u));
            float ev = asfloat(asuint(select(lz < 0.0f, 1.0f - u, v)) ^ (asuint(ly) & 0x80000000u));
            float2 octUV = mad(float2(eu + ev, eu - ev), 0.5f, 0.5f);

            float mipF    = min(2.0f, log2(mad(8.0f, max(0.0f, mad(mipScale, rSq, -0.125f)), 1.0f)));
            float mip0    = floor(mipF);
            float mip1    = mip0 + 1.0f;
            float mipFrac = mipF - mip0;

            uint m0u = (uint)mip0;
            float res0 = (float)(8u >> m0u);
            float invRes0 = 0.125f * (float)(1u << m0u);
            float2 uv0 = mad(8.0f * clamp(octUV * res0, 0.5f, res0 - 0.5f), invRes0, tileXY) * invAtlasSize;
            float3 s0rgb = probeAtlasTex.SampleLevel(s0, uv0, mip0).xyz;

            float3 specRGB = s0rgb;
            if (mipFrac > 0.0f)
            {
                uint m1u = (uint)mip1;
                float res1 = (float)(8u >> m1u);
                float invRes1 = 0.125f * (float)(1u << m1u);
                float2 uv1 = mad(8.0f * clamp(octUV * res1, 0.5f, res1 - 0.5f), invRes1, tileXY) * invAtlasSize;
                float3 s1rgb = probeAtlasTex.SampleLevel(s0, uv1, mip1).xyz;
                specRGB = lerp(s0rgb, s1rgb, mipFrac);
            }
            specRGB = max(specRGB, 0.0f);
            specRGB = select(isfinite(specRGB), specRGB, 0.0f);
            if (sp == 0u)
            {
                float e2  = exp2(-0.0577078015f * max(0.0f, linearZ));
                float th  = (1.0f - e2) / (1.0f + e2);
                float2 specAo = isSub3
                    ? asfloat(cbMain_d[15].xy)
                    : cbMain224.zw;
                float aoExp   = max(specAo.x, specAo.y * (th * th));
                float aoScale = safe_pow(saturate(bentDotN), aoExp);
                outSpec1Tex[pix] = float4(specRGB * aoScale, 0.0f);
            }
            else
            {
                RWTexture2D<float4> outSpec2Tex = uavTab1_416;
                outSpec2Tex[pix] = float4(specRGB, 0.0f);
            }
        }
    }

    // 13. Half-resolution 6-5-5 probe depth-offset output (even pixels only).
    if (isEvenPix)
    {
        float2 pNdc = float2(
            mad(cam68.z + cam68.z, (float)(selProbeRaw.x & 8191u) + 0.5f, -1.0f),
            mad(-(cam68.w + cam68.w), (float)((selProbeRaw.x >> 13u) & 8191u) + 0.5f, 1.0f));
        float pRayZ = mad(cam40.x, pNdc.x, mad(cam40.y, pNdc.y, cam40.z));
        float dz    = mad(-pRayZ, asfloat(selProbeRaw.y), posRel.z);

        float invRange = asfloat(cbTile_d[172].w); // +2752 .w
        uint p16 = p16Early;

        float c0 = saturate((float)(p16 & 63u) * 0.0158730168f);
        float c1 = saturate((float)((p16 >> 6u) & 31u) * 0.0322580636f);
        float c2 = saturate((float)((p16 >> 11u) & 31u) * 0.0322580636f);
        c0 = saturate(mad(invRange, c0, dz) / invRange);

        uint packed16 = (uint)(63.0f * c0) | ((uint)(31.0f * c1) << 6u) | ((uint)(31.0f * c2) << 11u);
        RWTexture2D<float4> outHalfTex = uavTab1_512;
        outHalfTex[pix >> 1u] = asfloat(packed16).xxxx;
    }
}

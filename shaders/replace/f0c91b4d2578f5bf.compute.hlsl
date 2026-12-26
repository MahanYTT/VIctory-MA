// f0c91b4d2578f5bf, compute: CS_GenerateMaterialMasks
// Generates per-pixel material classification, specular normal+roughness, diffuse normal+roughness,
// half-res 2x2 quad bitmask, and GI/RT-reflection flags from the GBuffer + water/env buffers.
// #2 non-replaced every-frame compute shader (0.160 ms avg / 0.271 ms max, 28/33 windows).
//
// Interface (matches translation 1:1):
// - b0, space0: UserData (8 dwords): ud[1].x = tab0, ud[1].y = tab1, ud[1].z = rootConst0
// - t252, space1: descriptor table slot lists
// - t253, space1: per-slot raw buffer view byte shifts
// - s0, space0: immediate static sampler
// - ResourceDescriptorHeap: CBVs, raw SRVs, Buffer<float4>, Texture2D<float4>
// - u0.., space2: RWTexture2D<float4> outputs as descriptor-table UAVs (.tuavs)
//
// Optimizations vs translated DXIL (4,508 IR insts, 121 raw loads, 29 tex ops, 340 selects, 418 branches):
// - Native [WaveSize(32)] [numthreads(64, 1, 1)]: eliminates Wave64 LDS emulation completely!
//   Every 2x2 Morton quad (lanes 4k..4k+3) lives inside one Wave32, so quad reduction uses native
//   WaveReadLaneAt(v, lane ^ 1) / WaveReadLaneAt(v, lane ^ 2) with zero barriers or groupshared memory.
// - Replaces two duplicated 27-branch matId switches with a single 32-entry MAT_FLAGS lookup table.
// - Guards the entire GBuffer decode + material unpacker under `if (active)` so sky/skipped pixels
//   in mixed tiles skip 10+ texture loads while still participating in the post-decode quad reduction.
// - Eliminates 100% dead tangent/ONB branches (matId 11/24/25, L994/L2588 tangents, L2717) and defers
//   bitangent cross(T, N) to the anisotropic bent-normal path (only when rtFlag && lobe==0 && bit2).
// - Collapses 3x duplicated planar-frustum + 8x duplicated RT stochastic acceptance blocks (~900 IR insts)
//   into one helper; short-circuits frustum plane loads unless envBuf[352] == 1.0.
// - Collapses duplicated L4428 secondary-lobe selection into `hasSecLobe = (lobeSec != -1) || hasSss`.
// - Defers the 160-inst Fresnel/wet/underwater albedo darkening chain into the rare smooth non-RT branch
//   (`!rtFlag && specRoughAdj < 0.05 && (lobe == 0 || lobe == 3)`).
// - Coalesces contiguous tab1/tab0 descriptor loads and camBuf/cb5504 buffer loads.

cbuffer UserData : register(b0, space0)
{
    uint4 ud[2];
};

cbuffer CbTile : register(b128, space1)
{
    uint4 cbTile_d[158];
};

cbuffer Cb5696 : register(b129, space1)
{
    uint4 cb5696_d[4];
};

cbuffer Cb5504 : register(b130, space1)
{
    uint4 cb5504_d[47];
};

cbuffer Cb5568 : register(b131, space1)
{
    uint4 cb5568_d[6];
};

cbuffer CbCam : register(b132, space1)
{
    uint4 cbCam_d[13];
};

ByteAddressBuffer camBuf : register(t128, space1);
ByteAddressBuffer matBuf : register(t129, space1);
ByteAddressBuffer envBuf : register(t130, space1);

ByteAddressBuffer eyeBuf        : register(t0,  space2);
ByteAddressBuffer b0            : register(t1,  space2);
ByteAddressBuffer b1            : register(t2,  space2);
ByteAddressBuffer b2            : register(t3,  space2);
Texture2D<float4> depthTex      : register(t4,  space2);
Texture2D<float4> tileMaskTex   : register(t5,  space2);
Texture2D<float4> gb0Tex        : register(t6,  space2);
Texture2D<float4> gb1Tex        : register(t7,  space2);
Texture2D<float4> waterMaskTex  : register(t8,  space2);
Texture2D<float4> altDepthTex   : register(t9,  space2);
Texture2D<float4> gbNormTex     : register(t10, space2);
Texture2D<float4> gbSpecTex     : register(t11, space2);
Texture2D<float4> gbMetaTex     : register(t12, space2);
Texture2D<float4> gbAuxTex      : register(t13, space2);
Texture2D<float4> gbExtTex      : register(t14, space2);
Texture2D<float4> wD0Tex        : register(t15, space2);
Texture2D<float4> wD1Tex        : register(t16, space2);
Buffer<float4>    bitBuf        : register(t17, space2);
Texture2D<float4> eyeMicroTex   : register(t18, space2);
Texture2D<float4> waterMask2Tex : register(t19, space2);

// Output textures: descriptor-table UAVs (`.tuavs`, space2), one per tab1 entry the
// program stores to (uavTab1_<byte offset of the entry>). The host binds the view the
// title's table names there, or a null UAV of the dimension when it holds none.
RWTexture2D<float4> uavTab1_32 : register(u0, space2);
RWTexture2D<float4> uavTab1_64 : register(u1, space2);
RWTexture2D<float4> uavTab1_96 : register(u2, space2);
RWTexture2D<float4> uavTab1_128 : register(u3, space2);
RWTexture2D<float4> uavTab1_160 : register(u4, space2);
RWTexture2D<float4> uavTab1_192 : register(u5, space2);
RWTexture2D<float4> uavTab1_224 : register(u6, space2);

ByteAddressBuffer t_tables : register(t252, space1);

SamplerState s0 : register(s0, space0);

static const uint NULL_VIEW_SLOT = 999999u;
static const uint RAW_MAX_OFFSET = 2147483584u;
static const uint BUF_MAX_INDEX  = 134217727u;

static const uint MAT_FLAGS[32] = {
    0u, 1u, 4u, 2u, 64u, 16u, 128u, 8u,
    4096u, 512u, 16384u, 32768u, 98304u, 5u, 32769u, 98305u,
    3u, 4097u, 12u, 44u, 10u, 1058u, 1570u, 576u,
    32832u, 33280u, 135168u, 135184u, 262144u, 8224u, 0u, 0u
};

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

uint raw_off_dyn(uint base_off, uint off)
{
    return min(max(off, base_off + off), RAW_MAX_OFFSET);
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

float3 decode_oct_snorm2(float2 e)
{
    float nz = 1.0f - abs(e.x) - abs(e.y);
    float t  = saturate(-nz);
    float2 xy = e + select(e >= 0.0f, -t, t);
    return safe_normalize(float3(xy, nz), float3(0.0f, 0.0f, 1.0f));
}

float3 decode_oct24(float3 rgb)
{
    uint3 n8 = uint3(255.0f * rgb);
    uint n24 = n8.x | (n8.y << 8u) | (n8.z << 16u);
    float2 e = mad(0.000488400517f, float2(n24 & 4095u, (n24 >> 12u) & 4095u), -1.0f);
    return decode_oct_snorm2(e);
}

float3 encode_oct24(float3 n)
{
    float l1 = abs(n.x) + abs(n.y) + abs(n.z);
    if (l1 <= 0.0f)
    {
        n = float3(0.0f, 0.0f, 1.0f);
        l1 = 1.0f;
    }
    float invL1 = 1.0f / l1;
    float2 p = n.xy * invL1;
    float t  = saturate(-n.z * invL1);
    float2 o = p + select(p >= 0.0f, t, -t);
    uint2 u  = uint2(mad(2047.5f, o, 2047.5f));
    uint p24 = (u.y << 12u) | u.x;
    return float3(p24 & 255u, (p24 >> 8u) & 255u, (p24 >> 16u) & 255u) * 0.00392156886f;
}

void build_onb(float3 n, out float s, out float b1x, out float b2x, out float b2y)
{
    s = (n.z >= 0.0f) ? 1.0f : -1.0f;
    float inv = 1.0f / (s + n.z);
    b1x = mad((s * n.x) * n.x, inv, -1.0f);
    b2x = (inv * n.y) * n.x;
    b2y = mad(inv * n.y, n.y, -s);
}

float3 rot_onb_1bit(float3 n, float v, bool swapBit)
{
    float s, b1x, b2x, b2y;
    build_onb(n, s, b1x, b2x, b2y);
    float a  = 0.707106769f * v;
    float b  = sqrt(mad(-a, a, 1.0f));
    float c0 = swapBit ? b : a;
    float c1 = swapBit ? a : b;
    return float3(
        mad(b2x, c1, b1x * c0),
        mad(b2y, c1, (c0 * s) * b2x),
        mad(c1, n.y, c0 * (s * n.x)));
}

float3 ts_hemi_oct_to_world(float3 n, float2 g)
{
    float s, b1x, b2x, b2y;
    build_onb(n, s, b1x, b2x, b2y);
    float2 uv = mad(g, 2.0f, -1.0f);
    float x = (uv.x + uv.y) * 0.5f;
    float y = (uv.x - uv.y) * 0.5f;
    float z = 1.0f - abs(x) - abs(y);
    float3 ts = safe_normalize(float3(x, y, z), float3(0.0f, 0.0f, 1.0f));
    return float3(
        mad(b1x, ts.x, mad(b2x, ts.y, ts.z * n.x)),
        mad(ts.x * s, b2x, mad(b2y, ts.y, ts.z * n.y)),
        mad(ts.z, n.z, mad(ts.x, s * n.x, ts.y * n.y)));
}

void unpack_1bit_coat(float v, out float coatW, out float coatF0)
{
    uint q1 = (uint)mad(1.99218738f, v, 0.00392156886f);
    coatW  = saturate(2.00787401f * mad(-0.501960814f, (float)q1, v));
    coatF0 = (q1 != 0u) ? 0.0799999982f : 0.0399999991f;
}

static const float SRGB5_LUT[32] = {
    0.0f, 0.00249675405f, 0.00537053822f, 0.00952947885f, 0.0151335038f, 0.0222988781f, 0.0311300866f, 0.0417225659f,
    0.0541645698f, 0.068538405f, 0.0849214569f, 0.103386812f, 0.124003984f, 0.146839246f, 0.171955884f, 0.199414894f,
    0.229274765f, 0.261592031f, 0.296421379f, 0.333815575f, 0.373825997f, 0.416502565f, 0.461893618f, 0.510046422f,
    0.561007023f, 0.614820421f, 0.671530306f, 0.731179774f, 0.793810844f, 0.859464407f, 0.928180993f, 1.0f
};

float decode_srgb5(uint c)
{
    return SRGB5_LUT[c & 31u];
}

float3 decode_rgb555_srgb(uint p16)
{
    return float3(
        decode_srgb5(p16 & 31u),
        decode_srgb5((p16 >> 5u) & 31u),
        decode_srgb5((p16 >> 10u) & 31u));
}

float eval_ign(float2 coord, float frameF)
{
    float2 p = mad(5.58823776f, frameF, coord);
    return frac(52.9829178f * frac(mad(0.0671105608f, p.x, 0.00583714992f * p.y)));
}

bool eval_planar_frustum(
    uint envBias,
    float farPlane, float nearPlane, float depth, float3 ray)
{
    if (asfloat(envBuf.Load(envBias + 352u)) != 1.0f)
    {
        return false;
    }
    float linZ = (farPlane * nearPlane) / mad(farPlane - nearPlane, depth, nearPlane);
    float3 pos = ray * linZ;

    float3 p0n = asfloat(envBuf.Load3(envBias + 524u));
    float  p0d = asfloat(envBuf.Load(envBias + 540u));
    if (abs(dot(pos, p0n) + p0d) > 0.100000001f)
    {
        return false;
    }

    [unroll]
    for (uint i = 0u; i < 4u; ++i)
    {
        float4 pl = asfloat(envBuf.Load4(envBias + 756u + i * 16u));
        if (dot(pos, pl.xyz) + pl.w <= 0.0f)
        {
            return false;
        }
    }
    return true;
}

bool eval_rt_stochastic(
    uint frameIdx5504, float2 pCenter,
    bool gbufBit3, float3 V, float3 specN,
    float specRoughAdj, float roughCurve, float4 rtCurve)
{
    float4 cb256 = asfloat(cb5504_d[16]);
    float ign = eval_ign(pCenter, (float)((frameIdx5504 & 7u) + 4u));
    float ndv = dot(V, specN);
    float2 sc = gbufBit3 ? rtCurve.xy : rtCurve.zw;
    float2 c2 = gbufBit3 ? cb256.xy   : cb256.zw;
    float t1 = saturate(mad(ndv + specRoughAdj, sc.x, sc.y)) * roughCurve;
    float t2 = saturate(mad(c2.x, specRoughAdj, c2.y));
    return max(t2, t1) > ign;
}

[WaveSize(32)]
[numthreads(64, 1, 1)]
void main(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex)
{
    const uint t1Base = (ud[1].y >> 5u) << 2u;

    // 8x8 Morton Z-order decode: every 4 contiguous lanes (4k..4k+3) form one 2x2 pixel quad.
    const uint localX = (tid & 1u) | ((tid >> 1u) & 2u) | ((tid >> 2u) & 4u);
    const uint localY = ((tid >> 1u) & 1u) | ((tid >> 2u) & 2u) | ((tid >> 3u) & 4u);
    const uint2 pix = (gid.xy << 3u) + uint2(localX, localY);

    uint tileMaskEnable = cbTile_d[157].z; // +2512 .z

    // Every 8x8 group lies strictly inside one 16x16 tile (`pix >> 4 == gid.xy >> 1`).
    // Check the group-uniform tile mask first to skip all 64 depth loads on masked tiles.
    bool tileSkip = false;
    if (tileMaskEnable != 0u)
    {
        tileSkip = WaveReadLaneFirst(asuint(tileMaskTex.Load(int3(gid.xy >> 1u, 0)).x) != 0u);
    }

    float depth = tileSkip ? 0.0f : depthTex.Load(int3(pix, 0)).x;

    const uint camBias = srv_bias(0u);
    // Hoist wave-uniform viewport params once for both inactive and active paths.
    const float4 cam68 = asfloat(camBuf.Load4(camBias + 68u)); // .xy = vpWH, .zw = invWH

    const bool active = (depth != 0.0f) & !tileSkip;
    if (!active)
    {
        uint2 clampedPix = uint2(min(float2(pix), cam68.xy - 1.0f));
        RWTexture2D<float4> outMatClass = uavTab1_64;
        RWTexture2D<float4> outGiFlags  = uavTab1_192;
        outMatClass[pix] = 1.0f;
        uavTab1_96[pix]  = float4(0.5f, 0.5f, 1.0f, 1.0f);
        uavTab1_160[pix] = float4(0.5f, 0.5f, 1.0f, 0.0f);
        RWTexture2D<float4> outClr224 = uavTab1_224;
        RWTexture2D<float4> outClr128 = uavTab1_128;
        outClr224[clampedPix] = 0.0f;
        outClr128[clampedPix] = 0.0f;
        outGiFlags[pix] = 0.0f;
    }

    if (!WaveActiveAnyTrue(active))
    {
        return;
    }

    // Wave-uniform root SRV biases and constants hoisted out of divergent `if (active)` for SGPR/ULDC scalarization.
    const uint matBias = srv_bias(1u);
    const uint envBias = srv_bias(2u);
    const float wetThresh = f16tof32(matBuf.Load(matBias + 504u) >> 16u);
    float wetScale = 1.0f / (0.503921568f - wetThresh);
    wetScale = select(isinf(wetScale), abs(wetScale), wetScale);
    const uint2  maskDim   = envBuf.Load2(envBias + 900u);
    const float  env1608   = asfloat(envBuf.Load(envBias + 1608u));
    const bool   envFlag   = (env1608 < 0.999000013f)
        ? true
        : (asfloat(envBuf.Load(envBias + 1612u)) > 0.00100000005f);
    const uint   flags5696 = cb5696_d[3].w; // +48 .w
    const float4 cam16     = asfloat(camBuf.Load4(camBias + 16u));
    const float4 cam32     = asfloat(camBuf.Load4(camBias + 32u));
    const float3 cam48     = asfloat(camBuf.Load3(camBias + 48u)); // .x = r2z, .y = nearPlane, .z = farPlane (56)
    const uint4  cb5504_384 = cb5504_d[24];
    const uint   frame1520 = envBuf.Load(envBias + 1520u);
    const float  roughBias = asfloat(cb5504_d[26].x);
    const float4 cb736     = asfloat(cb5504_d[46]);
    const uint   rtEnable  = cb5504_d[31].w; // +496 .w
    const uint   rtFilterMode = cb5504_d[43].z; // +688 .z

    // Only 2 scalars survive across the quad reduction (drops live state from 58 VGPRs -> 4).
    uint qHas = 0u;
    uint qBit = 0u;

    if (active)
    {
        uint matId = 0u;
        uint flags2 = 0u;
        uint gbufType = 0u;
        bool gbufBit3 = false;
        bool isType2 = false;
        bool waterMaskBit = false;
        const uint frameIdx5504 = cb5504_384.x;
        const float nearPlane = cam48.y;
        const float farPlane  = cam48.z;
        float2 pCenter = float2(0.0f, 0.0f);
        float3 ray = float3(0.0f, 0.0f, 0.0f);
        float3 V = float3(0.0f, 0.0f, 0.0f);

        float3 Nbase = float3(0.0f, 0.0f, 1.0f);
        float3 Ncoat = float3(0.0f, 0.0f, 1.0f); // also holds Nfuzz for matId 6 (bit 128 excludes bit 0)
        float3 Nwet  = float3(0.0f, 0.0f, 1.0f);
        float3 Ndiff = float3(0.0f, 0.0f, 1.0f);
        float3 Tvec  = float3(0.0f, 0.0f, 1.0f);
        float3 baseColor = float3(0.0f, 0.0f, 0.0f);
        float3 sssEff = float3(1.0f, 1.0f, 1.0f);
        uint sssBit15 = 0u;

        float rMainOrCar = 0.0f;
        float rSss = 0.0f;
        float rCoat = 0.0f;
        float rWet = 0.0f;
        float wetRaw_out = 0.0f;
        float wetEff = 0.0f;
        float waterDepth = 0.0f;
        float auxInvY = 0.0f;
        float coatWEff = 0.0f;
        float coatF0Eff = 0.0399999991f;
        float anisoClamped = 0.0f;
        uint lobe0 = 0u;
        bool hasSecLobe = false;

        // Issue ALL GBuffer + water-mask loads up front (deferring outMatClass UAV store to end to overlap loads).
        float4 gb0    = gb0Tex.Load(int3(pix, 0));
        float4 gb1    = gb1Tex.Load(int3(pix, 0));
        float4 gbNorm = gbNormTex.Load(int3(pix, 0));
        float4 gbSpec = gbSpecTex.Load(int3(pix, 0));
        uint   gbMetaY = asuint(gbMetaTex.Load(int3(pix, 0)).y);
        float4 gbAux  = gbAuxTex.Load(int3(pix, 0));
        uint2  wmCoord0 = uint2(min(maskDim.x - 1u, pix.x), min(maskDim.y - 1u, pix.y >> 4u));
        uint   waterWord = asuint(waterMaskTex.Load(int3(wmCoord0, 0)).x);
        float  depthWater = (cb5504_384.z != 0u) ? abs(altDepthTex.Load(int3(pix, 0)).x) : depth;

        matId = ((uint)(255.0f * gb0.w)) & 31u;
        uint matFlags = MAT_FLAGS[matId];
        float4 gbExt  = ((matFlags & 0x248Du) != 0u) ? gbExtTex.Load(int3(pix, 0)) : 0.0f;
        float wetRaw = 1.0f - gb1.w;
        float wetMask = saturate(wetScale * wetRaw);

        waterMaskBit = (waterWord & (1u << (pix.y & 15u))) != 0u;

        uint matClass = matId;
        if ((flags5696 & 2u) != 0u)
        {
            uint addOff = select(waterMaskBit, 60u,
                select((wetMask > 0.0f) | (((matFlags >> 10u) & 1u) != 0u), 30u,
                select(envFlag, 90u, 0u)));
            matClass = matId + addOff;
        }

        // Reconstruct camera ray.
        pCenter = float2(pix) + 0.5f;
        float2 ndc = float2(
            mad(2.0f * pCenter.x, cam68.z, -1.0f),
            mad(-2.0f * pCenter.y, cam68.w, 1.0f));
        ray = float3(
            mad(cam16.x, ndc.x, mad(ndc.y, cam16.y, cam16.z)),
            mad(cam16.w, ndc.x, mad(ndc.y, cam32.x, cam32.y)),
            mad(cam32.z, ndc.x, mad(ndc.y, cam32.w, cam48.x)));

        gbufBit3 = ((gbMetaY >> 3u) & 1u) != 0u;
        gbufType = gbMetaY & 7u;
        isType2  = (gbufType == 2u);
        uint aux16 = ((uint)(255.0f * gbAux.z)) | (((uint)(255.0f * gbAux.w)) << 8u);

        // Title specular F0 decode: x^2 * (2 - x^2), not x^2 * (2 - x).
        float3 specSq  = gbSpec.xyz * gbSpec.xyz;
        float3 baseAlb = specSq * (2.0f - specSq);
        float  rough0  = 1.0f - gbNorm.x;
        float3 N       = decode_oct24(gbNorm.yzw);
        bool   nwetReady = false;
        auxInvY        = 1.0f - gbAux.y;

        // Underwater depth computation (only when waterMaskBit is set).
        if (waterMaskBit)
        {
            float camNegZ = asfloat(cbCam_d[12].z); // +192 .z

            float waterPlaneZ = asfloat(cbTile_d[147].x);
            if (waterPlaneZ == -1.0f)
            {
                waterPlaneZ = asfloat(cbTile_d[116].w); // +1856 .w
            }
            float fn = farPlane * nearPlane;
            float fmn = farPlane - nearPlane;
            float worldZOff = (fn / mad(fmn, depthWater, nearPlane)) * ray.z;

            float wD0 = wD0Tex.Load(int3(pix, 0)).x;
            float wD1 = wD1Tex.Load(int3(pix, 0)).x;

            float surfZ = -1000.0f;
            if ((wD0 > 0.0f) | (wD1 > 0.0f))
            {
                if (wD1 > wD0)
                {
                    surfZ = asfloat(envBuf.Load(envBias + 880u));
                }
                else
                {
                    float lz = fn / mad(fmn, wD0, nearPlane);
                    surfZ = mad(lz, ray.z, -camNegZ);
                }
            }
            float refZ = (surfZ != -1000.0f) ? surfZ : waterPlaneZ;
            waterDepth = max(max((camNegZ - worldZOff) + refZ, 0.0f), 9.99999975e-05f);
        }

        // Material unpacker (unified replacement for L848..L2659).
        uint   flags        = matFlags;
        baseColor           = baseAlb;
        Nbase               = N;
        Ncoat               = N;
        Ndiff               = N;
        wetRaw_out          = wetRaw;
        float  coatRough    = 0.0f;
        float  aniso        = 0.0f;
        uint   anisoSignBit = 0u;
        float  coatW        = 0.0f;
        float  coatF0       = 0.0399999991f;
        float  sssRough     = 0.0f;
        float  carRough     = 0.0f;
        float3 sssRgb       = float3(0.0f, 0.0f, 0.0f);
        float  foliageScale = 0.0f;

        if ((matFlags & 128u) != 0u)
        {
            // Foliage / hair-card (matId 6; tangent is dead since bit 2 == 0).
            baseColor    = waterMaskBit ? float3(0.00583526213f, 0.00583526213f, 0.00583526213f)
                                        : float3(0.0464609563f,  0.0464609563f,  0.0464609563f);
            foliageScale = saturate(21.5234489f * baseAlb.x);
            Ncoat        = decode_oct_snorm2(mad(gbExt.zw, 2.0f, -1.0f));
        }
        else if ((matFlags & 9216u) != 0u)
        {
            // Eye / wet-decal / car-paint paths (matId 21, 22, 29).
            uint pixIdx = (uint)mad(cam68.x, (float)pix.y, (float)pix.x);
            uint pixBit = asuint(bitBuf[min(pixIdx >> 5u, BUF_MAX_INDEX)].x) & (1u << (pixIdx & 31u));

            uint blendFlag = 0u;
            float blendWetW = 0.0f;
            float irisMask = 0.0f;

            if ((matFlags & 8192u) == 0u)
            {
                // Eye / iris (matId 21, 22: bit 10 set).
                uint extR = (uint)(255.0f * gbExt.x);
                uint extG = (uint)(255.0f * gbExt.y);
                uint auxR = (uint)(255.0f * gbAux.x);
                uint eyeIdx = ((extG << 8u) & 1792u) | extR;
                blendFlag = (auxR >> 6u) & 1u;
                irisMask  = ((extG & 8u) == 0u) ? gbExt.z : 0.0f;
                auxInvY   = 1.0f - gbSpec.w;
                blendWetW = wetRaw;

                float3 eyeT = float3(1.0f, 0.0f, 0.0f);
                float3 eyeB = float3(0.0f, 1.0f, 0.0f);
                float3 eyeN = float3(0.0f, 0.0f, 1.0f);
                float3 Neye = N;

                float4 cb48 = asfloat(cb5568_d[3]);
                if (eyeIdx != 2047u)
                {
                    uint eyeBase = tsrv_bias(0u);
                    uint eOff = eyeIdx * 32u;
                    float3 eye0 = asfloat(eyeBuf.Load3(raw_off_dyn(eyeBase, eOff)));
                    float3 eye1 = asfloat(eyeBuf.Load3(raw_off_dyn(eyeBase, eOff + 12u)));
                    eyeN = eye1;
                    eyeT = safe_normalize(eye0 - eye1 * dot(eye0, eye1), float3(1.0f, 0.0f, 0.0f));
                    eyeB = safe_normalize(cross(eye0, eye1), float3(0.0f, 1.0f, 0.0f));

                    if (gbExt.z < 1.0f)
                    {
                        float2 s = mad(eyeMicroTex.SampleLevel(s0, gbSpec.yz * cb48.w, 0.0f).xy, 2.0f, -1.0f);
                        float3 perturb = (cb48.z * s.x) * eyeT + (cb48.z * s.y) * eyeB;
                        Neye = safe_normalize(mad(perturb, 1.0f - gbExt.z, N), N);
                    }
                }

                Nwet       = safe_normalize(lerp(Neye, decode_oct24(gb1.xyz), wetRaw), Neye);
                nwetReady  = true;
                wetRaw_out = lerp(cb48.x, cb48.y, wetRaw);
                coatW      = 1.0f;
                coatRough  = rough0;
                Ncoat      = Neye;

                if ((irisMask > 0.0196078438f) & (eyeIdx != 2047u))
                {
                    float4 cb64 = asfloat(cb5568_d[4]);
                    float3 cb80 = asfloat(cb5568_d[5].xyz);
                    float2 dir2 = mad(gbSpec.yz, 2.0f, -1.0f);
                    float3 radial = safe_normalize(eyeT * dir2.x + eyeB * dir2.y, eyeT);
                    float rPow = safe_pow(saturate(cb80.x * length(dir2)), cb80.z);
                    float3 w = cb80.y * (-radial - eyeN);
                    float3 irisN = safe_normalize(mad(-rPow, w, w + eyeN), eyeN);
                    float3 blendedN = safe_normalize(lerp(N, irisN, irisMask), N);
                    float3 negRad = -radial;
                    Tvec   = safe_normalize(negRad - irisN * dot(negRad, irisN), eyeT);
                    flags  = matFlags | 2053u;
                    rough0 = cb64.x;
                    aniso  = cb64.y;
                    Nbase  = blendedN;
                    Ndiff  = blendedN;

                    // Bit 11 (2048) is set -> apply L2478 iris albedo tint.
                    float lum = dot(gb0.xyz, float3(0.212500006f, 0.715399981f, 0.0720999986f));
                    float lumMask = saturate(333.333344f * (lum - 0.00200000009f));
                    baseColor = lerp(baseAlb.rrr, gb0.xyz, cb64.z * irisMask) * lumMask;
                }
                else
                {
                    flags     = matFlags | 1u;
                    Nbase     = Neye;
                    Ndiff     = N;
                    baseColor = baseAlb.rrr;
                }
            }
            else
            {
                // Car / bit 13 path (matId 29).
                uint extRBit7 = ((uint)(255.0f * gbExt.x)) & 128u;
                blendFlag = ((extRBit7 | pixBit) != 0u) ? ((((uint)(255.0f * gbAux.x)) >> 6u) & 1u) : 0u;

                float carLerp = 0.0f;
                if (((gbMetaY & 3u) == 1u) & (aux16 != 65535u))
                {
                    uint b0Base = tsrv_bias(1u);
                    uint w0 = b0.Load(raw_off_dyn(b0Base, aux16 * 48u + 28u)) >> 16u;
                    uint b1Base = tsrv_bias(2u);
                    uint w1 = b1.Load(min(b1Base + (w0 * 416u + 356u), RAW_MAX_OFFSET));
                    uint b2Base = tsrv_bias(3u);
                    carLerp = asfloat(b2.Load(raw_off_dyn(b2Base, w1 * 60u + 52u)));
                }

                carRough = lerp(rough0, gbExt.y, carLerp);
                auxInvY  = 1.0f - gbSpec.w;
                flags    = matFlags | 16u;

                if (pixBit != 0u)
                {
                    float cb48y = asfloat(cb5568_d[3].y);
                    wetRaw_out = cb48y * wetRaw;
                    Nwet       = safe_normalize(lerp(N, decode_oct24(gb1.xyz), wetRaw), N);
                    nwetReady  = true;
                    blendWetW  = wetRaw;
                }
            }

            if ((((flags & 1024u) | pixBit) != 0u) & (blendFlag != 0u))
            {
                Nbase = safe_normalize(lerp(Nbase, Nwet, blendWetW), Nbase);
                Ndiff = safe_normalize(lerp(Ndiff, Nwet, blendWetW), Ndiff);
            }
        }
        else if ((matFlags & 5u) == 5u)
        {
            // Anisotropic + clearcoat (matId 13).
            uint q2 = (uint)mad(3.98437476f, gbExt.x, 0.00392156886f);
            float rem2 = saturate(4.04761887f * mad(-0.250980407f, (float)q2, gbExt.x));
            anisoSignBit = (q2 >> 1u) & 1u;
            Tvec      = rot_onb_1bit(N, rem2, (q2 & 1u) != 0u);
            Ncoat     = ts_hemi_oct_to_world(N, gbExt.zw);
            unpack_1bit_coat(gbSpec.w, coatW, coatF0);
            coatRough = gbExt.y;
            aniso     = 0.800000012f;
        }
        else if ((matFlags & 32769u) == 32769u)
        {
            // Clearcoat + weave/flake (matId 14, 15).
            if ((matFlags & 65536u) == 0u)
            {
                // matId 14 (tangent is dead since bit 2 == 0).
                unpack_1bit_coat(gbSpec.w, coatW, coatF0);
                coatRough = gbExt.w;
            }
            else
            {
                // matId 15.
                uint u8 = (uint)(255.0f * gbSpec.w);
                coatW     = (float)(u8 & 15u) * 0.0666666701f;
                coatRough = (float)((u8 >> 4u) & 15u) * 0.0666666701f;
                Ncoat     = ts_hemi_oct_to_world(N, gbExt.zw);
                coatF0    = (((uint)(255.0f * gbExt.y)) != 0u) ? 0.0799999982f : 0.0399999991f;
            }
        }
        else if ((matFlags & 3u) == 3u)
        {
            // Skin/fabric + clearcoat (matId 16).
            Ncoat = ts_hemi_oct_to_world(N, gbExt.zw);
            uint u8 = (uint)(255.0f * gbSpec.w);
            coatW     = (float)(u8 & 15u) * 0.0666666701f;
            coatRough = (float)((u8 >> 4u) & 15u) * 0.0666666701f;
            uint q1   = (uint)mad(1.99218738f, gbExt.y, 0.00392156886f);
            coatF0    = (q1 != 0u) ? 0.0799999982f : 0.0399999991f;
        }
        else if ((matFlags & 4097u) == 4097u)
        {
            // Dual-lobe clearcoat (matId 17).
            Ncoat     = ts_hemi_oct_to_world(N, gbExt.zw);
            unpack_1bit_coat(gbSpec.w, coatW, coatF0);
            coatRough = gbExt.y;
        }
        else if ((matFlags & 12u) == 12u)
        {
            // Anisotropic + SSS (matId 18, 19).
            uint q1 = (uint)mad(1.99218738f, gbExt.y, 0.00392156886f);
            aniso = mad(saturate(2.00787401f * mad(-0.501960814f, (float)q1, gbExt.y)), 2.0f, -1.0f);
            Tvec  = rot_onb_1bit(N, gbExt.x, (q1 & 1u) != 0u);
            uint p16 = (((uint)(255.0f * gbExt.w)) << 8u) + (uint)(255.0f * gbExt.z);
            sssRgb   = decode_rgb555_srgb(p16);
            sssBit15 = (p16 > 32767u) ? 1u : 0u;
            if ((matFlags & 32u) == 0u)
            {
                sssRough = asfloat(matBuf.Load(matBias + 316u));
            }
            else
            {
                sssRough  = gbSpec.y;
                baseColor = baseAlb.rrr;
            }
            if (gbSpec.w > 0.0f)
            {
                flags |= 16u;
            }
        }
        else if ((matFlags & 10u) == 10u)
        {
            // SSS cloth/skin (matId 20).
            sssRgb = sqrt(gb0.xyz) * gbExt.w;
            if (gbSpec.w > 0.0f)
            {
                flags |= 16u;
            }
        }
        else if ((matFlags & 32832u) != 32832u)
        {
            // General fallback (matId 0..5, 7..12, 23, 25..28, 30, 31; matId 24 has only dead tangent).
            if ((matFlags & (4096u | 16912u)) == 0u)
            {
                if ((matFlags & 1u) != 0u)
                {
                    // Clearcoat (matId 1).
                    Ncoat = decode_oct24(gbExt.yzw);
                    unpack_1bit_coat(gbSpec.w, coatW, coatF0);
                    coatRough = gbExt.x;
                }
                else if ((matFlags != 0u) && (gbSpec.w > 0.0f))
                {
                    flags |= 16u;
                }
            }
            if ((flags & 4u) != 0u)
            {
                // Anisotropic (matId 2).
                uint q1 = (uint)mad(1.99218738f, gbExt.y, 0.00392156886f);
                aniso = mad(saturate(2.00787401f * mad(-0.501960814f, (float)q1, gbExt.y)), 2.0f, -1.0f);
                Tvec  = rot_onb_1bit(N, gbExt.x, (q1 & 1u) != 0u);
            }
            if ((flags & 8u) != 0u)
            {
                // SSS (matId 7).
                sssRgb   = gbExt.xyz;
                sssRough = gbExt.w;
            }
        }

        // Post-material roughness, wetness, coat, and stochastic lobe selection (L2660..L3066).
        float r0 = saturate(roughBias + rough0);
        float r1 = saturate(roughBias + coatRough);
        V = -safe_normalize(ray, float3(0.0f, 0.0f, 1.0f));

        float wetMask2 = saturate(wetScale * wetRaw_out);
        float anisoSigned = (anisoSignBit != 0u) ? -aniso : aniso;
        anisoClamped = clamp(anisoSigned, -0.949999988f, 0.949999988f) * auxInvY;

        bool hasBit10 = ((flags >> 10u) & 1u) != 0u;
        bool hasBit3  = ((flags >> 3u) & 1u) != 0u;
        bool hasBit0  = (flags & 1u) != 0u;
        bool notUnderwater = (waterDepth <= 0.0f);

        wetEff = hasBit10 ? (wetMask2 * auxInvY) : wetMask2;
        sssEff = hasBit3 ? (sssRgb * auxInvY) : float3(1.0f, 1.0f, 1.0f);
        if (notUnderwater && hasBit3)
        {
            sssEff *= (1.0f - wetEff);
        }
        coatWEff  = hasBit0 ? (coatW * auxInvY) : 0.0f;
        coatF0Eff = hasBit0 ? coatF0 : 0.0399999991f;

        if ((flags & 128u) != 0u)
        {
            baseColor *= max(0.5f, foliageScale);
        }

        flags2 = ((auxInvY < 1.0f) && hasBit10) ? (flags & 522239u) : flags;
        float carRoughEff = (((flags >> 13u) & 1u) != 0u) ? carRough : 0.0f;

        float rBase = 0.0f;
        rSss = 0.0f;
        if ((flags2 & 16384u) == 0u)
        {
            rBase = r0;
            if ((flags2 & 8u) == 0u)
            {
                if ((flags2 & 9344u) == 0u)
                {
                    float3 env1588 = asfloat(envBuf.Load3(envBias + 1588u));
                    float t = saturate(env1588.x + r0);
                    rBase = lerp(t, env1588.y, env1588.z);
                }
            }
            else
            {
                float rOther;
                if (((flags2 >> 1u) & 1u) != 0u)
                {
                    rSss   = asfloat(matBuf.Load(matBias + 312u));
                    rOther = r0;
                }
                else
                {
                    rSss   = r0;
                    rOther = sssRough;
                }
                if (notUnderwater)
                {
                    uint  p448 = matBuf.Load(matBias + 448u);
                    float p428 = asfloat(matBuf.Load(matBias + 428u));
                    float lo   = f16tof32(p448);
                    float hi   = f16tof32(p448 >> 16u);
                    float inv  = 1.0f / (hi - lo);
                    inv = select(isinf(inv), abs(inv), inv);
                    float t = saturate(inv * (wetEff - lo));
                    rOther  = 1.0f - min(0.899999976f, mad(p428, t, 1.0f - rOther));
                }
                rBase = lerp(rSss, rOther, auxInvY);
            }
        }

        float rMain = hasBit0 ? lerp(rBase, max(rBase, r1), coatWEff) : rBase;
        rCoat = hasBit0 ? r1 : 0.0f;
        rMainOrCar = (((flags2 >> 13u) & 1u) != 0u) ? carRoughEff : rMain;

        rWet = 0.0f;
        bool hasWet = (wetEff > 0.0f);
        if (!hasBit10 & hasWet)
        {
            if ((flags2 & 128u) != 0u)
            {
                rWet = mad(-0.399999976f, wetEff, 1.0f);
            }
            else if ((flags2 & 8192u) != 0u)
            {
                float c16w = asfloat(cb5568_d[1].w);
                float c32x = asfloat(cb5568_d[2].x);
                float cw = c32x * wetEff;
                rWet = lerp(rMain, c16w, saturate(cw * cw));
            }
            else
            {
                rWet = mad(rMain, -(wetEff * wetEff), rMain);
            }
        }

        // Stochastic lobe selection (L2987 + L3030 + L3047; also yields L4428 hasSecLobe).
        float ignLobe = eval_ign(float2(pix), (float)((frame1520 + 18u) & 63u));

        bool wetPick = hasWet & ((ignLobe < saturate(5.0f * wetEff)) | hasBit10);
        int  lobeSec = select(wetPick, select(isType2, 3, 0), -1);
        uint lobePri = select(wetPick, select(isType2, 0u, 3u), 0u);
        bool coatPick = ((flags2 & 1025u) == 1u) & (coatWEff > 0.0f) & (ignLobe < saturate(coatWEff + coatWEff));
        bool wetT2 = hasWet & isType2;
        lobePri = select(coatPick, select(wetT2, 3u, select(lobeSec == -1, 2u, lobePri)), lobePri);
        lobeSec = select(coatPick, select(wetT2, 2, select(lobeSec == -1, 0, 2)), lobeSec);

        bool hasSss = ((flags2 & 8u) != 0u) & any(sssEff > 0.0f);
        lobe0      = select(hasSss & (lobeSec == -1), 1u, lobePri);
        hasSecLobe = (lobeSec != -1) | hasSss;
        if ((lobe0 == 3u) & !nwetReady)
        {
            Nwet = decode_oct24(gb1.xyz);
        }

        // Per-pixel contributions to half-res 2x2 quad mask.
        uint qShift = ((pix.x & 1u) << 1u) | ((pix.y & 1u) << 2u);
        qHas = ((gbMetaY & 3u) == 1u) ? 1u : 0u;
        qBit = ((((flags2 >> 6u) & 2u) | ((flags2 >> 10u) & 1u)) ^ 1u) << qShift;

        // Select specular lobe normal & roughness (moved inside `if (active)` so none of the
        // 58 material VGPRs stay live across the quad reduction).
        float3 specN = select(lobe0 == 2u, Ncoat, select(lobe0 == 3u, Nwet, Nbase));
        float  specR = select(lobe0 == 1u, rSss, select(lobe0 == 2u, rCoat, select(lobe0 == 3u, rWet, rMainOrCar)));

        float specRough0 = saturate(roughBias + specR);
        float specRoughAdj = select((lobe0 == 3u) & (wetRaw_out < 0.5f),
            saturate(0.909090877f * (specRough0 + 0.100000001f)),
            specRough0);

        float2 rc = isType2 ? cb736.zw : cb736.xy;
        float roughCurve = saturate(mad(rc.x, specRoughAdj, rc.y));

        float4 rtCurve = asfloat((lobe0 == 3u) ? cb5504_d[12] : cb5504_d[19]);

        // Unified RT reflection acceptance test (replaces 3x frustum + 8x stochastic blocks in L3419..L4242).
        bool rtFlag = true;
        if (rtEnable != 0u)
        {
            if ((flags2 & 1024u) != 0u)
            {
                rtFlag = false;
            }
            else if (((flags2 & 128u) == 0u) & (lobe0 != 1u))
            {
                bool needEval = true;
                if (rtFilterMode != 0u)
                {
                    if ((gbufType == 3u) | ((gbufType == 4u) & ((flags2 & 16u) != 0u) & (specRoughAdj > 0.0f)))
                    {
                        needEval = false;
                    }
                    else if (waterMaskBit)
                    {
                        uint2 maskCoord = uint2(min(maskDim.x - 1u, pix.x), min(maskDim.y - 1u, pix.y >> 4u));
                        uint w2 = asuint(waterMask2Tex.Load(int3(maskCoord, 0)).x);
                        if ((w2 & (1u << (pix.y & 15u))) == 0u)
                        {
                            needEval = false;
                        }
                    }
                }

                if (needEval)
                {
                    if (!((gbufType == 6u) && eval_planar_frustum(envBias, farPlane, nearPlane, depth, ray)))
                    {
                        rtFlag = eval_rt_stochastic(
                            frameIdx5504, pCenter,
                            gbufBit3, V, specN, specRoughAdj, roughCurve, rtCurve);
                    }
                }
            }
        }

        // Anisotropic bent specular normal (lobe0 == 0 guarantees specN == Nbase).
        if (rtFlag & (lobe0 == 0u) & ((flags2 & 4u) != 0u))
        {
            float3 A = (anisoClamped < 0.0f) ? Tvec : safe_normalize(cross(Tvec, specN), Tvec);
            float3 bent = cross(cross(A, V), A);
            float r2 = specRough0 * specRough0;
            float bendW = saturate(5.0f * (r2 * r2)) * abs(anisoClamped);
            specN = safe_normalize(lerp(specN, bent, bendW), specN);
        }

        // Write outMatClass (deferred from top to keep GBuffer loads unblocked), outSpecNormRough, and outDiffNormRough.
        RWTexture2D<float4> outMatClass = uavTab1_64;
        outMatClass[pix] = (float)(matClass & 255u) * 1.52590219e-05f;

        float3 encSpec = encode_oct24(specN);
        RWTexture2D<float4> outSpecNR = uavTab1_96;
        outSpecNR[pix] = float4(encSpec, specRough0);

        float3 diffN = ((flags2 & 128u) == 0u)
            ? Ndiff
            : ((gbufType == 5u) ? safe_normalize(mad(0.99000001f, Nbase, Ncoat), Nbase) : Ncoat);
        float diffW = (float)(((uint)(127.0f * rMainOrCar)) | (flags2 & 128u)) * 0.00392156886f;
        float3 encDiff = all(diffN == specN) ? encSpec : encode_oct24(diffN);
        RWTexture2D<float4> outDiffNR = uavTab1_160;
        outDiffNR[pix] = float4(encDiff, diffW);

        // Pack and write outGiFlags (tab1+192).
        uint giFlags = (lobe0 << 4u) | (hasSecLobe ? 8u : 0u);
        if (rtFlag)
        {
            giFlags |= 4u;
        }
        else
        {
            uint mEff  = (ud[1].z == 1u) ? 30u : matId;
            uint mTest = (((flags2 & 4u) != 0u) & (lobe0 == 0u)) ? mEff : 0u;
            uint low2  = ((mTest == 2u) | (mTest == 30u)) ? 2u : ((mTest == 13u) ? 3u : 1u);
            giFlags   |= low2;

            // Deferred Fresnel/wet/underwater albedo darkening (only needed for mirror-smooth non-RT flag bit 7).
            if ((specRoughAdj < 0.0500000007f) & ((lobe0 - 1u) > 1u))
            {
                float3 alb = baseColor;
                if ((flags2 & 12u) == 12u)
                {
                    float3 c = saturate(25.0f * sssEff * alb);
                    if (sssBit15 != 0u)
                    {
                        float lum = dot(c, float3(0.212500006f, 0.715399981f, 0.0720999986f));
                        float desat = asfloat(matBuf.Load(matBias + 320u));
                        c = lerp(c, lum, desat);
                    }
                    float w = auxInvY;
                    if ((flags2 & 9248u) == 32u)
                    {
                        float s = saturate(33.3333359f * max(sssEff.x, max(sssEff.y, sssEff.z)));
                        w = (s * s) * auxInvY * mad(-2.0f, s, 3.0f);
                    }
                    alb = lerp(alb, c, w);
                }
                // Coat, wet, and underwater Fresnel transforms are strictly darkening
                // (lerp(alb, t*t, w) with t <= sqrt(max(alb, 0)) and w in [0, 1]), so
                // pixels whose albedo is already below the 0.45 threshold cannot reach 1.0.
                if (saturate(2.70270276f * (max(alb.x, max(alb.y, alb.z)) - 0.0799999982f)) == 1.0f)
                {
                    if ((flags2 & 1u) != 0u)
                    {
                        float f  = sqrt(max(coatF0Eff, 0.0f));
                        float k  = (1.0f + f) / max(1.0f - f, 1.0e-5f);
                        float a  = 1.0f - k;
                        float b  = 1.0f + k;
                        float3 sc = sqrt(max(alb, 0.0f));
                        float3 t  = saturate(mad(b, sc, a) / mad(a, sc, b));
                        alb = lerp(alb, t * t, coatWEff);
                    }
                    if (((flags2 & 128u) == 0u) & ((wetEff > 0.0f) | (waterDepth > 0.0f))
                        & (saturate(2.70270276f * (max(alb.x, max(alb.y, alb.z)) - 0.0799999982f)) == 1.0f))
                    {
                        if (wetEff > 0.0f)
                        {
                            float3 sc = sqrt(max(alb, 0.0f));
                            float3 t  = saturate(mad(2.32999992f, sc, -0.330000043f) / mad(-0.330000043f, sc, 2.32999992f));
                            float w   = ((flags2 & 1u) == 0u) ? wetEff : (wetEff * (1.0f - coatWEff));
                            alb = lerp(alb, t * t, w);
                        }
                        if (waterDepth > 0.0f)
                        {
                            float3 sc = sqrt(max(alb, 0.0f));
                            float3 t  = saturate(mad(2.32999992f, sc, -0.330000043f) / mad(-0.330000043f, sc, 2.32999992f));
                            alb = ((flags2 & 1u) == 0u) ? (t * t) : lerp(alb, t * t, 1.0f - coatWEff);
                        }
                    }

                    float maxA = max(alb.x, max(alb.y, alb.z));
                    if (saturate(2.70270276f * (maxA - 0.0799999982f)) == 1.0f)
                    {
                        giFlags |= 128u;
                    }
                }
            }
        }
        RWTexture2D<float4> outGiFlags = uavTab1_192;
        outGiFlags[pix] = asfloat(giFlags);
    }

    // Native quad reduction at uniform wave control flow (2 quad swizzles instead of 4 ds_bpermute ops).
    // qBit occupies bits 0..7; qHas occupies bit 8.
    uint qPack = (qHas << 8u) | qBit;
    qPack |= QuadReadAcrossX(qPack);
    qPack |= QuadReadAcrossY(qPack);

    if ((qPack >= 256u) & (((pix.x | pix.y) & 1u) == 0u))
    {
        RWTexture2D<float4> outHalfQuad = uavTab1_32;
        outHalfQuad[pix >> 1u] = asfloat(qPack & 255u);
    }
}

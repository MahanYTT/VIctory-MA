// 34fb51b8a0312e82, compute: Temporal GI reprojection & accumulation (diffuse, specular, translucent, half-res RGB565).
// Runs every frame in 23/24 windows (0.207 ms avg / 0.318 ms max).
//
// Interface (matches translation 1:1):
// - b0, space0: UserData (8 dwords): ud[1].x = tab0, ud[1].y = tab1
// - t252, space1: descriptor table slot lists
// - t253, space1: per-slot raw buffer view byte shifts
// - s0, s1, space0: immediate static samplers
// - ResourceDescriptorHeap: CBVs, raw SRVs, Texture2D<float4> via tab0 / tab1
// - u0.., space2: RWTexture2D<float4> outputs as descriptor-table UAVs (.tuavs)
//
// Optimizations vs translated DXIL (2,110 IR insts, 83 raw loads, 155 selects, 98 branches):
// - Native [WaveSize(32)] [numthreads(8, 4, 1)] (1 exact Ampere wave per thread group).
// - Coalesces tab1 descriptor table fetches into Load3/Load4 batches (28 scalar loads -> 9).
// - Vectorizes all 4 bilateral reprojection taps into branchless float4 SIMD + single uniform normal check.
// - Skips 5 history/AO texture gathers + HDR blend when disoccluded (wSum <= 0).
// - Replaces branchy gather/shift/surface-class logic with branchless select+dot4.
// - Eliminates redundant CBV/raw/texture re-loads (cbMain+32 4x->1x, cbMain+256 5x->1x,
//   prevExp 3x->1x, cbTonemap+672 3x->1x, expLut/cbTonemap+144 2x->1x).
// - Unifies early-clear path and lazily skips view-ray alignment math unless specular/translucent blends.

cbuffer UserData : register(b0, space0)
{
    uint4 ud[2];
};

cbuffer CbMain : register(b128, space1)
{
    uint4 cbMain_d[33];
};

cbuffer CbTile : register(b129, space1)
{
    uint4 cbTile_d[158];
};

cbuffer CbPrevVP : register(b130, space1)
{
    uint4 cbPrevVP_d[30];
};

cbuffer CbTonemap : register(b131, space1)
{
    uint4 cbTonemap_d[43];
};

ByteAddressBuffer camBuf     : register(t128, space1);
ByteAddressBuffer expBuf     : register(t129, space1);
ByteAddressBuffer prevExpBuf : register(t130, space1);

Texture2D<float4> depthTex       : register(t0,  space2);
Texture2D<float4> tileMaskTex    : register(t1,  space2);
Texture2D<float4> gbufNormTex    : register(t2,  space2);
Texture2D<float4> gbufRoughTex   : register(t3,  space2);
Texture2D<float4> curDiffTex     : register(t4,  space2);
Texture2D<float4> gbufMatTex     : register(t5,  space2);
Texture2D<float4> mvTex          : register(t6,  space2);
Texture2D<float4> prevDepthTex   : register(t7,  space2);
Texture2D<float4> prevNormTex    : register(t8,  space2);
Texture2D<float4> prevMetaTex    : register(t9,  space2);
Texture2D<float4> prevDiffTex    : register(t10, space2);
Texture2D<float4> halfDepthAoTex : register(t11, space2);
Texture2D<float4> giFlagsTex     : register(t12, space2);
Texture2D<float4> expLutTex      : register(t13, space2);
Texture2D<float4> curSpecTex     : register(t14, space2);
Texture2D<float4> prevSpecTex    : register(t15, space2);
Texture2D<float4> curTransTex    : register(t16, space2);
Texture2D<float4> prevTransTex   : register(t17, space2);
Texture2D<float4> curHalfTex     : register(t18, space2);
Texture2D<float4> prevHalfTex    : register(t19, space2);

// Output textures: descriptor-table UAVs (`.tuavs`, space2), one per tab1 entry the
// program stores to (uavTab1_<byte offset of the entry>). The host binds the view the
// title's table names there, or a null UAV of the dimension when it holds none.
RWTexture2D<float4> uavTab1_512 : register(u0, space2);
RWTexture2D<float4> uavTab1_544 : register(u1, space2);
RWTexture2D<float4> uavTab1_576 : register(u2, space2);
RWTexture2D<float4> uavTab1_608 : register(u3, space2);
RWTexture2D<float4> uavTab1_640 : register(u4, space2);
RWTexture2D<float4> uavTab1_672 : register(u5, space2);
RWTexture2D<float4> uavTab1_704 : register(u6, space2);
RWTexture2D<float4> uavTab1_736 : register(u7, space2);
RWTexture2D<float4> uavTab1_768 : register(u8, space2);
RWTexture2D<float4> uavTab1_800 : register(u9, space2);
RWTexture2D<float4> uavTab1_832 : register(u10, space2);

ByteAddressBuffer t_tables : register(t252, space1);

SamplerState s0 : register(s0, space0);
SamplerState s1 : register(s1, space0);

static const uint NULL_VIEW_SLOT = 999999u;

static const float3 LUMA_WEIGHTS = float3(0.212500006f, 0.715399981f, 0.0720999986f);

uint srv_bias(uint idx)
{
    return ((ud[1].w >> (idx << 1u)) & 3u) << 2u;
}

uint table_word_at(uint table_dw_base, uint entry_byte_off)
{
    return t_tables.Load(table_dw_base + (entry_byte_off >> 3u));
}

float3 safe_normalize(float3 v, float3 fallback)
{
    float l2 = dot(v, v);
    return (l2 > 0.0f) ? (v * rsqrt(l2)) : fallback;
}

float3 sanitize_hdr(float3 c)
{
    return select(isfinite(c), max(c, 0.0f), 0.0f);
}

float3 unpack_655(uint v)
{
    return float3(
        saturate((float)(v & 63u) * 0.0158730168f),
        saturate((float)((v >> 6u) & 31u) * 0.0322580636f),
        saturate((float)((v >> 11u) & 31u) * 0.0322580636f));
}

float3 decode_oct(float2 e)
{
    float nz = 1.0f - abs(e.x) - abs(e.y);
    float t  = saturate(-nz);
    float2 xy = e + select(e >= 0.0f, -t, t);
    return safe_normalize(float3(xy, nz), float3(0.0f, 0.0f, 1.0f));
}

float3 decode_gbuf_normal(float3 rgb)
{
    uint3 b = uint3(255.0f * rgb);
    uint v = b.x | (b.y << 8u) | (b.z << 16u);
    return decode_oct(mad(0.000488400517f, float2(v & 4095u, (v >> 12u) & 4095u), -1.0f));
}

uint surface_class(uint matFlags)
{
    const uint id = matFlags & 7u;
    return select((matFlags & 3u) == 1u, 1u,
        select(id == 2u, 2u,
        select((id == 3u) | ((matFlags & 64u) != 0u), 3u, 0u)));
}

// Nearby same-surface neighbourhood gather for disoccluded or young-history pixels:
// - Stationary occluders borrow converged previous-frame light from same-surface neighbours
//   (suppressing dark trails and speckles behind camera-revealed surfaces).
// - Moving occluders use only current-frame nearby surface light so shadows never lag.
struct Nearby
{
    float3 diff;
    float3 spec;
    float  specWeight;
    float3 half655;
    float  halfWeight;
    float  weight;
    float3 fresh;
    float  freshWeight;
    bool   still;
};

Nearby look_nearby(
    uint2 pix,
    float4 screenParams,
    float3 pos,
    float3 N,
    float linearZ,
    uint surfaceClass,
    float4 cam8,
    float4 cam24,
    float3 cam40,
    float2 mvScale,
    float exposure,
    bool history,
    float4 r0,
    float4 r1,
    float4 r2,
    float4 r3)
{
    Nearby o;
    o.diff = 0.0f;
    o.spec = 0.0f;
    o.specWeight = 0.0f;
    o.half655 = 0.0f;
    o.halfWeight = 0.0f;
    o.weight = 0.0f;
    o.fresh = 0.0f;
    o.freshWeight = 0.0f;
    bool stands = false;
    bool moves = false;
    const float radius = 0.026f * screenParams.x;
    const int2 last = int2(screenParams.xy) - 1;
    const float turn = 6.2831853f * frac(52.9829189f * frac(dot(float2(pix), float2(0.06711056f, 0.00583715f))));
    const uint taps = history ? 16u : 8u;
    const float share = history ? 0.0625f : 0.125f;
    // Check depth and plane distance before fetching material, normal, and diffuse
    // textures: most neighbourhood taps fail depth or plane rejection and need not
    // touch those textures, while keeping the loop un-unrolled preserves register
    // occupancy for the majority of pixels that never enter this path.
    [loop]
    for (uint i = 0u; i < taps; ++i)
    {
        float r = sqrt(((float)i + 0.5f) * share);
        float sn, cs;
        sincos(turn + 2.39996323f * (float)i, sn, cs);
        int2 q = int2(round(float2(pix) + radius * r * float2(cs, sn)));
        if (any(q < 0) | any(q > last))
        {
            continue;
        }
        const int3 q3 = int3(q, 0);
        float dq = depthTex.Load(q3).x;
        if (dq == 0.0f)
        {
            continue;
        }
        float2 uvq = (float2(q) + 0.5f) * screenParams.zw;
        float2 mvq = 0.0f;
        if (history)
        {
            mvq = mvTex.SampleLevel(s0, uvq, 0.0f).xy;
        }
        float zq = cam8.x / ((cam8.y + 1.0f) - dq);
        float2 ndcq = float2(mad(uvq.x, 2.0f, -1.0f), mad(uvq.y, -2.0f, 1.0f));
        float3 posq = zq * float3(
            mad(cam8.z,  ndcq.x, mad(cam8.w,  ndcq.y, cam24.x)),
            mad(cam24.y, ndcq.x, mad(cam24.z, ndcq.y, cam24.w)),
            mad(cam40.x, ndcq.x, mad(cam40.y, ndcq.y, cam40.z)));
        bool same = abs(dot(posq - pos, N)) <= 0.012f * linearZ;
        if (!same)
        {
            if (history & (zq < 0.97f * linearZ))
            {
                float2 went = mad(mvScale, mvq, uvq);
                float3 c = posq.x * r0.xyw + posq.y * r1.xyw + posq.z * r2.xyw + r3.xyw;
                float2 stood = (abs(c.z) > 1.0e-6f)
                    ? float2(mad(0.5f, c.x / c.z, 0.5f), mad(-0.5f, c.y / c.z, 0.5f))
                    : float2(0.0f, 0.0f);
                if (!(c.z > 0.0f) || length(went - stood) > 0.002f)
                {
                    moves = true;
                }
                else
                {
                    stands = true;
                }
            }
            continue;
        }
        uint matq = asuint(gbufMatTex.Load(q3).y);
        float3 normq = gbufNormTex.Load(q3).xyz;
        float3 diffq = sanitize_hdr(curDiffTex.Load(q3).xyz * exposure);
        if (surface_class(matq) != surfaceClass)
        {
            continue;
        }
        float nd = dot(decode_gbuf_normal(normq), N);
        if (nd < 0.85f)
        {
            continue;
        }
        float near = (1.15f - r) * nd * nd;
        o.fresh += near * diffq;
        o.freshWeight += near;
        if (!history)
        {
            continue;
        }
        float2 prevq = mad(mvScale, mvq, uvq);
        if (any(prevq <= 0.0f) | any(prevq >= 1.0f))
        {
            continue;
        }
        int3 pq = int3(min(int2(prevq * screenParams.xy), last), 0);
        float signedZ = prevDepthTex.Load(pq).x;
        float pz = abs(signedZ);
        uint meta = asuint(prevMetaTex.Load(pq).x);
        float3 pdiff = sanitize_hdr(prevDiffTex.Load(pq).xyz);
        float3 pspec = sanitize_hdr(prevSpecTex.Load(pq).xyz);
        // The half-res 6-5-5 texel is written by its even/even pixel (section 9).
        // Verify that writer's surface class matches before borrowing its packed light.
        int2 halfCoord = pq.xy >> 1;
        uint phalf = asuint(prevHalfTex.Load(int3(halfCoord, 0)).x);
        uint writerMeta = asuint(prevMetaTex.Load(int3(halfCoord << 1, 0)).x);
        if ((pz == 0.0f) | (abs(pz - zq) > 0.05f * zq))
        {
            continue;
        }
        uint seen = meta & 15u;
        if (((meta >> 6u) != surfaceClass) | (seen < 3u))
        {
            continue;
        }
        float w = (float)seen * near;
        o.diff += w * pdiff;
        if (signedZ < 0.0f)
        {
            o.spec += w * pspec;
            o.specWeight += w;
        }
        if ((writerMeta >> 6u) == surfaceClass)
        {
            o.half655 += w * unpack_655(phalf);
            o.halfWeight += w;
        }
        o.weight += w;
    }
    if (o.weight > 0.0f)
    {
        o.diff *= 1.0f / o.weight;
    }
    if (o.specWeight > 0.0f)
    {
        o.spec *= 1.0f / o.specWeight;
    }
    if (o.halfWeight > 0.0f)
    {
        o.half655 /= o.halfWeight;
    }
    if (o.freshWeight > 0.0f)
    {
        o.fresh /= o.freshWeight;
    }
    o.still = stands & !moves;
    return o;
}

float2 encode_oct_unorm(float3 n)
{
    float l1 = abs(n.x) + abs(n.y) + abs(n.z);
    if (l1 <= 0.0f)
    {
        n = float3(0.0f, 0.0f, 1.0f);
        l1 = 1.0f;
    }
    float invL1 = 1.0f / l1;
    float2 oct = n.xy * invL1;
    float negZ = saturate(-n.z * invL1);
    oct += select(oct >= 0.0f, negZ, -negZ);
    return oct * 0.5f + 0.5f;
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

float3 tonemap_fwd(float3 c, float s)
{
    float3 x = sanitize_hdr(c);
    return x / max(mad(s, dot(x, LUMA_WEIGHTS), 1.0f), 1.0e-5f);
}

float3 tonemap_inv(float3 c, float s)
{
    float3 x = sanitize_hdr(c);
    return x / max(mad(-dot(x, LUMA_WEIGHTS), s, 1.0f), 1.0e-5f);
}

float3 weighted_gather_rgb(float4 w, float4 gR, float4 gG, float4 gB)
{
    bool4 pos = (w > 0.0f) & isfinite(gR) & isfinite(gG) & isfinite(gB);
    return sanitize_hdr(float3(
        dot(select(pos, max(gR, 0.0f), 0.0f), w),
        dot(select(pos, max(gG, 0.0f), 0.0f), w),
        dot(select(pos, max(gB, 0.0f), 0.0f), w)));
}

float3 weighted_gather_rgb_finite(float4 w, float4 gR, float4 gG, float4 gB)
{
    bool4 pos = (w > 0.0f);
    return sanitize_hdr(float3(
        dot(select(pos, max(gR, 0.0f), 0.0f), w),
        dot(select(pos, max(gG, 0.0f), 0.0f), w),
        dot(select(pos, max(gB, 0.0f), 0.0f), w)));
}

[WaveSize(32)]
[numthreads(8, 4, 1)]
void main(uint3 dtid : SV_DispatchThreadID)
{
    const uint2 pix = dtid.xy;
    const float2 pixF = float2(pix);
    const uint t1Base = (ud[1].y >> 5u) << 2u;

    // 1. Load main CBV and screen-bounds early-out.
    float4 screenParams = asfloat(cbMain_d[1]);
    float2 maxCoord = screenParams.xy - 1.0f;
    if ((pixF.x > maxCoord.x) | (pixF.y > maxCoord.y))
    {
        return;
    }

    uint4 cbMain32 = cbMain_d[2];
    const uint enableReproj = cbMain32.x;
    const uint packFlag     = cbMain32.w;

    const uint camBias = srv_bias(0u);

    // 2. Check wave-scalarized 16x16 tile skip mask BEFORE full-res depthTex load (pix >> 4 is group-constant).
    bool doClear = false;
    uint2 tileEnable = cbTile_d[157].zw; // +2512 .zw
    if ((tileEnable.x != 0u) & (tileEnable.y != 0u))
    {
        doClear = (WaveReadLaneFirst(asuint(tileMaskTex.Load(int3(pix >> 4u, 0)).x)) != 0u);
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
            uavTab1_736[pix] = 0.0f;
        }
        else
        {
            uavTab1_704[pix] = 0.0f;
        }

        float clearDepth = asfloat(camBuf.Load(camBias + 56u));
        uavTab1_512[pix] = clearDepth.xxxx;
        uavTab1_544[pix] = 0.0f;
        uavTab1_576[pix] = 0.0f;
        uavTab1_768[pix] = 0.0f;
        if (cbTonemap_d[42].x != 0u)
        {
            uavTab1_608[pix] = 0.0f;
            uavTab1_640[pix] = 0.0f;
        }
        else
        {
            uavTab1_800[pix] = 0.0f;
            uavTab1_672[pix] = 0.0f;
        }
        return;
    }

    // 3. Load only the immediate G-buffer / diffuse SRVs here (defer late history,
    //    specular, translucent, half-res, and UAV descriptor loads to point-of-use
    //    to avoid holding ~20 unused descriptor VGPRs live across bilateral reprojection).
    const float2 uv = saturate((pixF + 0.5f) * screenParams.zw);

    // 4. Load current G-buffer, exposure, camera basis, and motion vector.
    float2 expCur = asfloat(expBuf.Load2(srv_bias(1u)));

    float3 normRGB   = gbufNormTex.Load(int3(pix, 0)).xyz;
    uint   roughWord = asuint(gbufRoughTex.Load(int3(pix, 0)).x);
    uint   matFlags  = asuint(gbufMatTex.Load(int3(pix, 0)).y);
    float3 curDiff   = sanitize_hdr(curDiffTex.Load(int3(pix, 0)).xyz * expCur.x);
    float2 mv        = mvTex.SampleLevel(s0, uv, 0.0f).xy;

    float4 cam8    = asfloat(camBuf.Load4(camBias + 8u));
    float4 cam24   = asfloat(camBuf.Load4(camBias + 24u));
    float3 cam40   = asfloat(camBuf.Load3(camBias + 40u));
    float2 mvScale = asfloat(camBuf.Load2(camBias + 76u));

    // Decode 24-bit packed 12+12 octahedral normal.
    uint3 n8 = uint3(255.0f * normRGB);
    uint n24 = n8.x | (n8.y << 8u) | (n8.z << 16u);
    float2 octRaw = mad(0.000488400517f, float2(n24 & 4095u, (n24 >> 12u) & 4095u), -1.0f);
    float3 N = decode_oct(octRaw);

    // Decode roughness and material surface class (branchless).
    uint roughBits3 = (roughWord >> 4u) & 7u;
    uint roughBits4 = roughWord & 15u;
    bool roughBit7  = ((roughWord >> 7u) & 1u) != 0u;
    float rough3 = (float)roughBits3 * 0.142857149f;
    float rough4 = (float)roughBits4 * 0.0666666701f;

    uint matId3 = matFlags & 7u;
    uint matId2 = matFlags & 3u;
    bool isMat1 = (matId2 == 1u);
    bool isMat2 = (matId3 == 2u);
    bool isMat1Or2 = isMat1 | isMat2;
    uint surfaceClass = surface_class(matFlags);

    // Reconstruct linear depth and view/world-relative position.
    float2 ndc = float2(mad(uv.x, 2.0f, -1.0f), mad(uv.y, -2.0f, 1.0f));
    float linearZ = cam8.x / ((cam8.y + 1.0f) - depth);
    float3 rayDir = float3(
        mad(cam8.z,  ndc.x, mad(cam8.w,  ndc.y, cam24.x)),
        mad(cam24.y, ndc.x, mad(cam24.z, ndc.y, cam24.w)),
        mad(cam40.x, ndc.x, mad(cam40.y, ndc.y, cam40.z)));
    float3 pos = rayDir * linearZ;

    // Reprojected UV and gather coordinates.
    float2 prevUV = mad(mvScale, mv, uv);
    float2 prevPixF = mad(screenParams.xy, prevUV, -0.5f);
    float2 gatherUV = (floor(prevPixF) + 1.0f) * screenParams.zw;

    // 5. Temporal reprojection and diffuse GI accumulation.
    float4 reprojW = 0.0f;
    float4 gPrevDepthRaw = 0.0f;
    float3 diffOut = curDiff;
    float  blendFactor = 0.0f;
    float  specHistFactor = 1.0f;
    int    effHistCount = 1;
    float  negMaxPrevDepth = asfloat(0x80000000u);
    float  prevExp = 0.0f;
    bool   noHistory = true;
    bool   young = false;
    float3 prevComp = 0.0f;

    bool reprojInBounds = (enableReproj != 0u) &
        (abs(mad(prevUV.x, 2.0f, -1.0f)) < 1.0f) &
        (abs(mad(prevUV.y, -2.0f, 1.0f)) < 1.0f);

    if (reprojInBounds)
    {
        gPrevDepthRaw = prevDepthTex.GatherRed(s0, gatherUV);
        float4 gPrevDepth = abs(gPrevDepthRaw);
        uint4  gPrevMeta  = asuint(prevMetaTex.GatherRed(s0, gatherUV));

        // Reproject current position through previous view-projection to gauge parallax speed.
        float4 r0 = asfloat(cbPrevVP_d[26]);
        float4 r1 = asfloat(cbPrevVP_d[27]);
        float4 r2 = asfloat(cbPrevVP_d[28]);
        float4 r3 = asfloat(cbPrevVP_d[29]);

        float3 clipXYW = pos.x * r0.xyw + pos.y * r1.xyw + pos.z * r2.xyw + r3.xyw;
        float2 clipNdc = (abs(clipXYW.z) > 1.0e-6f) ? (clipXYW.xy / clipXYW.z) : float2(0.0f, 0.0f);
        float du = mad(-0.5f, clipNdc.x, prevUV.x - 0.5f);
        float dv = prevUV.y - mad(clipNdc.y, -0.5f, 0.5f);
        float uvDiff = sqrt(du * du + dv * dv);
        float motionFactor = saturate(999.999939f * uvDiff);
        float normalMotionTerm = saturate(250.0f * uvDiff);

        float maxPrevDepth = max(max(gPrevDepth.w, gPrevDepth.z), max(gPrevDepth.x, gPrevDepth.y));
        negMaxPrevDepth = -maxPrevDepth;

        float2 cbMain256 = asfloat(cbMain_d[16].zw); // +256 .zw
        float  depthRejSlow = asfloat(cbMain_d[7].w); // +112 .w
        float  depthRejScale = select(motionFactor > 0.5f, cbMain256.x, depthRejSlow);
        float  depthBias = cbMain256.y;

        uint3 cbMain128 = cbMain_d[8].yzw; // +128 .yzw
        int   maxHistA = asint(cbMain128.x);
        int   maxHistB = asint(cbMain128.y);
        float normalRejParam = asfloat(cbMain128.z);

        // Vectorized 4-tap bilateral reprojection weights (Gather order: .w=(0,0), .z=(1,0), .x=(0,1), .y=(1,1)).
        int2 basePos = int2(prevPixF);
        int2 maxCoordI = int2(maxCoord);
        bool x0Ok = (basePos.x >= 0) & (basePos.x < maxCoordI.x);
        bool x1Ok = ((basePos.x + 1) >= 0) & ((basePos.x + 1) < maxCoordI.x);
        bool y0Ok = (basePos.y >= 0) & (basePos.y < maxCoordI.y);
        bool y1Ok = ((basePos.y + 1) >= 0) & ((basePos.y + 1) < maxCoordI.y);
        bool4 tapValid = and(bool4(x0Ok & y1Ok, x1Ok & y1Ok, x1Ok & y0Ok, x0Ok & y0Ok), (gPrevDepth != 0.0f));

        float invSafeZ = 1.0f / max(9.99999975e-06f, linearZ);
        float4 dz = gPrevDepth - linearZ;
        float4 relDz = min(abs(dz), abs(dz + depthBias)) * invSafeZ;
        uint4  tapClass = gPrevMeta >> 6u;
        float4 tapRough2 = (float4)((gPrevMeta >> 4u) & 3u) * 0.333333343f;
        float4 tapHist = (float4)(gPrevMeta & 15u);

        float4 disocc = select(tapClass == surfaceClass, saturate(relDz * depthRejScale), 1.0f);
        // Low GI passes `normalRejParam == 0.0f` and skips the normal-rejection block below;
        // default confidence to 1.0f so temporal history is not wiped to zero age every frame.
        float accNormalConf = 1.0f;

        if ((normalRejParam > 0.0f) & any(tapValid & (disocc < 1.0f)))
        {
            float4 gPrevNormX = prevNormTex.GatherRed(s0, gatherUV);
            float4 gPrevNormY = prevNormTex.GatherGreen(s0, gatherUV);
            float4 ex = mad(gPrevNormX, 2.0f, -1.0f);
            float4 ey = mad(gPrevNormY, 2.0f, -1.0f);
            float4 nz = 1.0f - abs(ex) - abs(ey);
            float4 t  = saturate(-nz);
            float4 ox = ex + select(ex >= 0.0f, -t, t);
            float4 oy = ey + select(ey >= 0.0f, -t, t);
            float4 invL = rsqrt(max(ox * ox + oy * oy + nz * nz, 1.0e-12f));
            float4 ndot = (ox * N.x + oy * N.y + nz * N.z) * invL;
            disocc = select(ndot < 0.75f, 1.0f, disocc);

            float normalMotionScale = normalRejParam * normalMotionTerm;
            float4 nConf = select(tapValid, saturate(100.0f * ((0.00999999978f - normalMotionScale) + ndot)), 0.0f);
            float maxNConf = max(max(nConf.x, nConf.y), max(nConf.z, nConf.w));
            accNormalConf = select((surfaceClass - 1u) < 2u, maxNConf, select(any(tapValid), 1.0f, 0.0f));
        }

        float2 f = frac(prevPixF);
        float2 omf = 1.0f - f;
        float4 bilinW = float4(omf.x * f.y, f.x * f.y, f.x * omf.y, omf.x * omf.y);
        reprojW = select(tapValid, bilinW * (1.0f - disocc), 0.0f);

        float wSum = reprojW.x + reprojW.y + reprojW.z + reprojW.w;
        if (wSum > 0.0f)
        {
            noHistory = false;
            float invWSum = 1.0f / wSum;
            reprojW *= invWSum;

            float histSum = dot(reprojW, tapHist);
            int histCount = (int)mad(histSum, 1.0f, 0.5f) + 1;

            float4 depthPenalty = mad(-0.5f * saturate(64.0f * relDz), motionFactor, 1.0f);
            float reprojConf = dot(reprojW, depthPenalty) * accNormalConf;

            // Load previous exposure, previous diffuse history, and half-res bilateral AO.
            prevExp = asfloat(prevExpBuf.Load(srv_bias(2u)));

            float4 gDiffR = prevDiffTex.GatherRed(s1, gatherUV);
            float4 gDiffG = prevDiffTex.GatherGreen(s1, gatherUV);
            float4 gDiffB = prevDiffTex.GatherBlue(s1, gatherUV);
            float3 prevDiff = weighted_gather_rgb(reprojW, gDiffR, gDiffG, gDiffB) * prevExp;

            float3 cbMain512 = asfloat(cbMain_d[32].xyz);
            float  useRoughDisocc = asfloat(cbMain_d[13].w); // +208 .w
            float  specHistScale  = asfloat(cbMain_d[30].z); // +480 .z

            float conf = reprojConf;
            if (((matFlags & 23u) != 3u) & (useRoughDisocc > 0.0f) & !roughBit7 & (matId3 != 5u))
            {
                float4 gHalfZ = halfDepthAoTex.GatherGreen(s1, uv);
                float2 halfF = frac(mad(cbMain512.xy, uv, -0.5f));
                float2 halfOmf = 1.0f - halfF;
                float invSafeZ2 = 1.0f / max(0.00100000005f, linearZ);

                float4 halfPass = select(abs(gHalfZ - linearZ) * invSafeZ2 < 0.0500000007f, 1.0f, 0.0f);
                float4 hw = halfPass * float4(
                    halfF.y * halfOmf.x,
                    halfF.x * halfF.y,
                    halfF.x * halfOmf.y,
                    halfOmf.x * halfOmf.y);

                float halfAo = 1.0f;
                if (any(hw > 0.0f))
                {
                    float4 gHalfAo = halfDepthAoTex.GatherRed(s1, uv);
                    halfAo = dot(gHalfAo, hw) / (hw.x + hw.y + hw.z + hw.w);
                }

                float ao1 = saturate(halfAo);
                float ao2 = ao1 * ao1;
                float ao4 = ao2 * ao2;
                float prevRough2 = dot(reprojW, tapRough2);
                float2 cbMain176 = asfloat(cbMain_d[11].zw); // +176 .zw
                float invDenom = 1.0f / (cbMain176.x - cbMain176.y);
                invDenom = select(isinf(invDenom), abs(invDenom), invDenom);
                float roughRamp = saturate((abs(rough3 - prevRough2) - cbMain176.y) * invDenom);
                float roughMod = mad(cbMain512.z, rough3 - 1.0f, 1.0f);
                conf = (reprojConf * ao4) * roughRamp * roughMod;
            }

            float2 cbMain400 = asfloat(cbMain_d[25].xy);
            float roughMod4 = select(isMat1Or2 & (cbMain400.x > 0.0f), mad(cbMain400.y, 1.0f - rough4, rough4), rough4);

            specHistFactor = specHistScale * roughMod4;
            effHistCount = min((int)max(1.0f, 16.0f * conf * specHistFactor), histCount);
            int clampedHist = min(select(isMat1Or2, maxHistB, maxHistA), effHistCount);
            blendFactor = 1.0f - (1.0f / (float)clampedHist);

            // Perceptually compressed HDR temporal blend for diffuse GI.
            // Only treat genuinely young pixels as needing neighbourhood fill; skip
            // surfaces where the title intentionally caps `effHistCount` below `histCount`.
            young = (histCount <= 5) & (effHistCount >= histCount);
            prevComp = select(prevDiff > 1.0f, sqrt(prevDiff), prevDiff);
            float3 curComp  = select(curDiff  > 1.0f, sqrt(curDiff),  curDiff);
            float3 blended  = lerp(curComp, prevComp, blendFactor);
            diffOut = select(blended > 1.0f, blended * blended, blended);
        }
    }

    // 5b. Disoccluded or young-history pixels: gather nearby same-surface neighbours
    //     once; stationary occluders borrow converged history while moving occluders
    //     use fresh current-frame light to avoid trailing shadows.
    float  fillBlend = 0.0f;
    float3 fillSpec = 0.0f;
    bool   haveFillSpec = false;
    float3 fillHalf = 0.0f;
    float  halfBlend = 0.0f;
    const bool fill = (enableReproj != 0u) & noHistory;
    if (young | fill)
    {
        float4 nr0 = 0.0f, nr1 = 0.0f, nr2 = 0.0f, nr3 = 0.0f;
        if (fill)
        {
            nr0 = asfloat(cbPrevVP_d[26]);
            nr1 = asfloat(cbPrevVP_d[27]);
            nr2 = asfloat(cbPrevVP_d[28]);
            nr3 = asfloat(cbPrevVP_d[29]);
        }
        Nearby by = look_nearby(
            pix, screenParams, pos, N, linearZ, surfaceClass,
            cam8, cam24, cam40, mvScale, expCur.x, fill,
            nr0, nr1, nr2, nr3);
        if (young)
        {
            if (by.freshWeight > 1.0f)
            {
                float3 now = lerp(curDiff, by.fresh, 0.85f);
                float3 curComp = select(now > 1.0f, sqrt(now), now);
                float3 blended = lerp(curComp, prevComp, blendFactor);
                diffOut = select(blended > 1.0f, blended * blended, blended);
            }
        }
        else
        {
            if (by.freshWeight > 1.0f)
            {
                diffOut = lerp(curDiff, by.fresh, 0.85f);
            }
            if (by.still & (by.weight > 4.0f))
            {
                prevExp = asfloat(prevExpBuf.Load(srv_bias(2u)));
                fillBlend = 0.9f;
                float3 from = sanitize_hdr(by.diff * prevExp);
                float3 fromComp = select(from > 1.0f, sqrt(from), from);
                float3 curComp  = select(diffOut > 1.0f, sqrt(diffOut), diffOut);
                float3 blended  = lerp(curComp, fromComp, fillBlend);
                diffOut = select(blended > 1.0f, blended * blended, blended);
                haveFillSpec = by.specWeight > 0.0f;
                fillSpec = sanitize_hdr(by.spec * prevExp);
                fillHalf = by.half655;
                halfBlend = (by.halfWeight > 0.0f) ? fillBlend : 0.0f;
                effHistCount = 9;
            }
        }
    }

    // 6. Store diffuse GI, signed linear depth, octahedral normal, and packed history metadata.
    float3 diffFinal = diffOut * expCur.y;
    uint giFlags = asuint(giFlagsTex.Load(int3(pix, 0)).y);
    bool hasSpec  = ((giFlags >> 2u) & 1u) != 0u;
    bool hasTrans = (giFlags & 8u) != 0u;

    if (packFlag != 0u)
    {
        RWTexture2D<float4> outDiffP = uavTab1_736;
        outDiffP[pix] = asfloat(pack_rgb9e5(diffFinal)).xxxx;
    }
    else
    {
        RWTexture2D<float4> outDiffU = uavTab1_704;
        outDiffU[pix] = float4(diffFinal, 0.0f);
    }

    RWTexture2D<float4> outLinearDepth = uavTab1_512;
    RWTexture2D<float4> outMeta        = uavTab1_544;
    RWTexture2D<float4> outNormalOct   = uavTab1_576;

    outLinearDepth[pix] = select(hasSpec, -linearZ, linearZ).xxxx;
    outNormalOct[pix]   = float4(encode_oct_unorm(N), 0.0f, 0.0f);

    uint rough2Packed = (uint)(0.428571463f * (float)roughBits3);
    uint metaWord = (surfaceClass << 6u) | (rough2Packed << 4u) | (uint)min(15, effHistCount);
    outMeta[pix] = asfloat(metaWord).xxxx;

    // Lazily compute shared tonemap parameters and view-ray alignment only when a specular/translucent blend can occur.
    uint packSpecFlag = cbTonemap_d[42].x;

    float specHistBlend = blendFactor * specHistFactor;
    float tonemapScale  = 0.0f;
    float specWeight    = 0.0f;
    if ((hasSpec | hasTrans) & (specHistBlend != 0.0f))
    {
        float3 pr0 = asfloat(cbMain_d[21].xyz);
        float3 pr1 = asfloat(cbMain_d[22].xyz);
        float3 pr2 = asfloat(cbMain_d[23].xyz);
        float2 prevNdc = float2(mad(prevUV.x, 2.0f, -1.0f), mad(prevUV.y, -2.0f, 1.0f));
        float3 prevRay = float3(
            mad(pr0.x, prevNdc.x, mad(pr0.y, prevNdc.y, pr0.z)),
            mad(pr1.x, prevNdc.x, mad(pr1.y, prevNdc.y, pr1.z)),
            mad(pr2.x, prevNdc.x, mad(pr2.y, prevNdc.y, pr2.z)));
        float3 prevScaled = prevRay * negMaxPrevDepth;
        float prevLen2 = dot(prevScaled, prevScaled);
        float curLen2  = dot(pos, pos);
        float viewAlign = 0.0f;
        if ((prevLen2 > 0.0f) & (curLen2 > 0.0f))
        {
            float3 prevDir = prevScaled * rsqrt(prevLen2);
            float3 curDir  = pos * rsqrt(curLen2);
            viewAlign = saturate((-dot(curDir, prevDir) - 0.995000005f) * 200.000198f);
        }
        specWeight = specHistBlend * viewAlign;
        if (specWeight != 0.0f)
        {
            tonemapScale = asfloat(cbTonemap_d[9].x) * WaveReadLaneFirst(expLutTex.Load(int3(0, 0, 0)).x);
        }
    }
    if (hasSpec & (specWeight == 0.0f) & haveFillSpec & (fillBlend > 0.0f))
    {
        tonemapScale = asfloat(cbTonemap_d[9].x) * WaveReadLaneFirst(expLutTex.Load(int3(0, 0, 0)).x);
    }

    // 7. Specular GI temporal accumulation (defer tonemap_fwd/inv until a history blend actually occurs).
    float3 specFinal = 0.0f;
    if (hasSpec)
    {
        float3 specVal = sanitize_hdr(curSpecTex.Load(int3(pix, 0)).xyz * expCur.x);

        if (specWeight != 0.0f)
        {
            // Previous-frame `outLinearDepth` encodes `hasSpec` in its sign bit (`-linearZ`);
            // mask out `+linearZ` (`!hasSpec`) taps so aliased `R9G9B9E5` history bytes from
            // non-specular pixels never bleed into specular accumulation, and skip all 3
            // specular gathers when no valid bilateral tap had specular history last frame.
            float4 specMaskW = select(gPrevDepthRaw < 0.0f, reprojW, 0.0f);
            if (any(specMaskW > 0.0f))
            {
                float4 gSpecR = prevSpecTex.GatherRed(s1, gatherUV);
                float4 gSpecG = prevSpecTex.GatherGreen(s1, gatherUV);
                float4 gSpecB = prevSpecTex.GatherBlue(s1, gatherUV);
                bool4 finiteS = isfinite(gSpecR) & isfinite(gSpecG) & isfinite(gSpecB);
                float4 sw = select(finiteS, specMaskW, 0.0f);
                float swSum = sw.x + sw.y + sw.z + sw.w;
                if (swSum > 0.0f)
                {
                    float3 prevSpec   = (weighted_gather_rgb_finite(sw, gSpecR, gSpecG, gSpecB) / swSum) * prevExp;
                    float3 tmSpec     = tonemap_fwd(specVal, tonemapScale);
                    float3 tmPrevSpec = tonemap_fwd(prevSpec, tonemapScale);
                    specVal = tonemap_inv(lerp(tmSpec, tmPrevSpec, specWeight), tonemapScale);
                }
            }
        }
        else if (haveFillSpec && fillBlend > 0.0f)
        {
            float3 tmSpec     = tonemap_fwd(specVal, tonemapScale);
            float3 tmFillSpec = tonemap_fwd(fillSpec, tonemapScale);
            specVal = tonemap_inv(lerp(tmSpec, tmFillSpec, fillBlend), tonemapScale);
        }

        specFinal = sanitize_hdr(specVal * expCur.y);
    }

    if (packSpecFlag != 0u)
    {
        RWTexture2D<float4> outSpec2P = uavTab1_608;
        outSpec2P[pix] = select(hasSpec, asfloat(pack_rgb9e5(specFinal)).xxxx, 0.0f);
    }
    else
    {
        RWTexture2D<float4> outSpec2U = uavTab1_800;
        outSpec2U[pix] = float4(specFinal, 0.0f);
    }

    RWTexture2D<float4> outSpecAlways = uavTab1_768;
    outSpecAlways[pix] = float4(specFinal, 0.0f);

    // 8. Secondary specular / translucent GI temporal accumulation.
    float3 transFinal = 0.0f;
    if (hasTrans)
    {
        float3 transVal = sanitize_hdr(curTransTex.Load(int3(pix, 0)).xyz * expCur.x);

        if (specWeight != 0.0f)
        {
            float4 gTR = prevTransTex.GatherRed(s1, gatherUV);
            float4 gTG = prevTransTex.GatherGreen(s1, gatherUV);
            float4 gTB = prevTransTex.GatherBlue(s1, gatherUV);
            bool4 finiteT = isfinite(gTR) & isfinite(gTG) & isfinite(gTB);
            float4 tw = select(finiteT & ((gTR + gTG + gTB) > 0.0f), reprojW, 0.0f);
            float twSum = tw.x + tw.y + tw.z + tw.w;
            if (twSum > 0.0f)
            {
                float3 prevTransRaw = weighted_gather_rgb_finite(tw, gTR, gTG, gTB) / twSum;
                if (any(prevTransRaw > 0.0f))
                {
                    float3 tmTrans     = tonemap_fwd(transVal, tonemapScale);
                    float3 tmPrevTrans = tonemap_fwd(prevTransRaw * prevExp, tonemapScale);
                    transVal = tonemap_inv(lerp(tmTrans, tmPrevTrans, specWeight), tonemapScale);
                }
            }
        }

        transFinal = sanitize_hdr(transVal * expCur.y);
    }

    if (packSpecFlag != 0u)
    {
        RWTexture2D<float4> outSpecP = uavTab1_640;
        outSpecP[pix] = select(hasTrans, asfloat(pack_rgb9e5(transFinal)).xxxx, 0.0f);
    }
    else
    {
        RWTexture2D<float4> outSpecU = uavTab1_672;
        outSpecU[pix] = float4(transFinal, 0.0f);
    }

    // 9. Half-resolution 6-5-5 temporal accumulation (even pixels only).
    if (((pix.x | pix.y) & 1u) == 0u)
    {
        uint2 halfPix = pix >> 1u;
        uint cur16 = asuint(curHalfTex.Load(int3(halfPix, 0)).x);
        float3 c = float3(
            saturate((float)(cur16 & 63u) * 0.0158730168f),
            saturate((float)((cur16 >> 6u) & 31u) * 0.0322580636f),
            saturate((float)((cur16 >> 11u) & 31u) * 0.0322580636f));

        if (reprojInBounds & (blendFactor > 0.0f))
        {
            int2 maxHalf = int2(max(0.0f, floor((screenParams.xy - 1.0f) * 0.5f)));
            int2 prevHalfPix = clamp(int2(round(prevPixF * 0.5f)), int2(0, 0), maxHalf);
            uint prev16 = asuint(prevHalfTex.Load(int3(prevHalfPix, 0)).x);
            float3 p = unpack_655(prev16);
            c = mad(blendFactor, p - c, c);
        }
        c = lerp(c, fillHalf, halfBlend);

        uint p0 = (uint)(63.0f * saturate(c.x));
        uint p1 = (uint)(31.0f * saturate(c.y));
        uint p2 = (uint)(31.0f * saturate(c.z));
        uint packed16 = p0 | (p1 << 6u) | (p2 << 11u);

        RWTexture2D<float4> outHalfTex = uavTab1_832;
        outHalfTex[halfPix] = asfloat(packed16).xxxx;
    }
}

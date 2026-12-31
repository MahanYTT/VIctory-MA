// The temporal resolve of the light the screen probes give (CS_ScreenProbes_TemporalResolve), for the programs of that name.
// Each says before it whether it has REFLECTIVE_CAUSTICS, a picture of half the resolution kept over time beside the light:
// 34fb51b8a0312e82 has it and is written out in its own file, 2fc5d11ece80c884 has not and is the same but for that.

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
#if REFLECTIVE_CAUSTICS
Texture2D<float4> curHalfTex     : register(t18, space2);
Texture2D<float4> prevHalfTex    : register(t19, space2);
#endif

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
#if REFLECTIVE_CAUSTICS
RWTexture2D<float4> uavTab1_832 : register(u10, space2);
#endif

SamplerState s0 : register(s0, space0);
SamplerState s1 : register(s1, space0);

static const float3 LUMA_WEIGHTS = float3(0.212500006f, 0.715399981f, 0.0720999986f);

uint srv_bias(uint biases, uint idx)
{
    return ((biases >> (idx << 1u)) & 3u) << 2u;
}

float3 decode_oct(float2 e)
{
    float nz = 1.0f - abs(e.x) - abs(e.y);
    float t  = saturate(-nz);
    float2 xy = e + select(e >= 0.0f, -t, t);
    return normalize(float3(xy, nz));
}

float2 encode_oct_unorm(float3 n)
{
    float invL1 = 1.0f / (abs(n.x) + abs(n.y) + abs(n.z));
    float2 oct = n.xy * invL1;
    float negZ = saturate(-n.z * invL1);
    oct += select(oct >= 0.0f, negZ, -negZ);
    return oct * 0.5f + 0.5f;
}

#if REFLECTIVE_CAUSTICS
float3 unpack_655(uint word)
{
    // Saturate each endpoint before lerp. Otherwise DXC can factor out the
    // reciprocal and change the final 5-bit truncation by one.
    return saturate(float3((float)(word & 63u) * 0.0158730168f,
                           (float)((word >> 6u) & 31u) * 0.0322580636f,
                           (float)((word >> 11u) & 31u) * 0.0322580636f));
}
#endif

uint pack_rgb9e5(float3 rgb)
{
    // All callers pass finite_radiance output (or zero).
    float3 c = min(rgb, 65408.0f);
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
    return c / max(mad(s, dot(c, LUMA_WEIGHTS), 1.0f), 1e-4f);
}

float3 tonemap_inv(float3 c, float s)
{
    return c / max(mad(-dot(c, LUMA_WEIGHTS), s, 1.0f), 1e-4f);
}

// v when every channel is finite, else the fallback.
float3 finite_or(float3 v, float3 fallback)
{
    bool ok = all(isfinite(v));
    return ok ? v : fallback;
}

// Radiance for an HDR target: a texel with any non-finite channel is written as 0, finite values are
// clamped to [0, 65504] (bit-identical for in-range values).
float3 finite_radiance(float3 c)
{
    bool ok = all(isfinite(c));
    return select(ok, min(max(c, 0.0f), 65504.0f), 0.0f);
}

// cos(angle) between N and one previous-frame tap's 8:8 octahedral normal.
float tap_ndot(float gx, float gy, float3 N)
{
    float ex = mad(gx, 2.0f, -1.0f);
    float ey = mad(gy, 2.0f, -1.0f);
    float nz = 1.0f - abs(ex) - abs(ey);
    float t  = saturate(-nz);
    float ox = ex + select(ex >= 0.0f, -t, t);
    float oy = ey + select(ey >= 0.0f, -t, t);
    // Keep the scalar products in this order. A dot3 rewrite can change
    // which side of the 0.75 rejection threshold a tap lands on.
    float invL = rsqrt(ox * ox + oy * oy + nz * nz);
    return (ox * N.x + oy * N.y + nz * N.z) * invL;
}

float3 weighted_gather_rgb(float4 w, float4 gR, float4 gG, float4 gB)
{
    bool4 pos = (w > 0.0f);
    return float3(
        dot(select(pos, gR, 0.0f), w),
        dot(select(pos, gG, 0.0f), w),
        dot(select(pos, gB, 0.0f), w));
}

// Reduce each channel before gathering the next. Only translucency needs
// all twelve samples at once to construct its per-tap mask.
float3 gather_history(Texture2D<float4> tex, float2 uv, float4 w)
{
    bool4 pos = w > 0.0f;
    float r = dot(select(pos, tex.GatherRed(s1, uv), 0.0f), w);
    float g = dot(select(pos, tex.GatherGreen(s1, uv), 0.0f), w);
    float b = dot(select(pos, tex.GatherBlue(s1, uv), 0.0f), w);
    return float3(r, g, b);
}

float half_ao4(float2 uv, float2 halfSize, float linearZ)
{
    float4 gHalfZ = halfDepthAoTex.GatherGreen(s1, uv);
    float2 f = frac(mad(halfSize, uv, -0.5f));
    float2 omf = 1.0f - f;
    float invSafeZ = 1.0f / max(0.00100000005f, linearZ);
    bool4 pass = abs(gHalfZ - linearZ) * invSafeZ < 0.0500000007f;
    float4 hw = select(pass, float4(f.y * omf.x, f.x * f.y, f.x * omf.y, omf.x * omf.y), 0.0f);

    // All weights are nonnegative. Reuse the denominator for the empty test.
    float sum = hw.x + hw.y + hw.z + hw.w;
    if (sum > 0.0f)
    {
        float ao = saturate(dot(halfDepthAoTex.GatherRed(s1, uv), hw) / sum);
        float ao2 = ao * ao;
        return ao2 * ao2;
    }
    return 1.0f;
}

// Two bits per material (low three flag bits), low index first.
// Bit 6 clear: 0,1,2,3,0,1,0,0. Bit 6 set: 3,1,2,3,3,1,3,3.
// Shift both tables by six so the class already occupies metadata bits 6..7.
uint class_bits(uint matFlags)
{
    uint classTable = select((matFlags & 64u) != 0u, 0xf7e7u << 6u, 0x04e4u << 6u);
    return (classTable >> ((matFlags & 7u) * 2u)) & 0xc0u;
}


[WaveSize(32)]
[numthreads(8, 8, 1)]
void main(uint3 dtid : SV_DispatchThreadID)
{
    const uint2 pix = dtid.xy;
    const float2 pixF = float2(pix);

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

    const uint biases = ud[1].w;
    const uint camBias = srv_bias(biases, 0u);

    // 2. Depth == 0 or optional 16x16 tile skip mask -> unified early clear. The mask texel (one per
    //    16x16 tile, so one line per wave) is fetched with depth rather than after it.
    float depth = depthTex.Load(int3(pix, 0)).x;

    uint tileSkip = 0u;
    uint2 tileEnable = cbTile_d[157].zw; // +2512 .zw
    [branch]
    if ((tileEnable.x != 0u) & (tileEnable.y != 0u))
    {
        tileSkip = WaveReadLaneFirst(asuint(tileMaskTex.Load(int3(pix >> 4u, 0)).x));
    }

    [branch]
    if ((depth == 0.0f) | (tileSkip != 0u))
    {
        if (packFlag != 0u)
        {
            RWTexture2D<float4> outDiffP = uavTab1_736;
            RWTexture2D<float4> outSpecP = uavTab1_640;
            outDiffP[pix] = 0.0f;
            outSpecP[pix] = 0.0f;
        }
        else
        {
            RWTexture2D<float4> outDiffU = uavTab1_704;
            RWTexture2D<float4> outSpecU = uavTab1_672;
            outDiffU[pix] = 0.0f;
            outSpecU[pix] = 0.0f;
        }

        float clearDepth = asfloat(camBuf.Load(camBias + 56u));
        RWTexture2D<float4> outLinearDepth = uavTab1_512;
        RWTexture2D<float4> outNormalOct   = uavTab1_576;
        outLinearDepth[pix] = clearDepth.xxxx;
        outNormalOct[pix]   = 0.0f;
        return;
    }

    // 3. Current G-buffer, camera basis and motion vector.
    const float2 uv = saturate((pixF + 0.5f) * screenParams.zw);

    float3 normRGB   = gbufNormTex.Load(int3(pix, 0)).xyz;
    uint   roughBits = asuint(gbufRoughTex.Load(int3(pix, 0)).x);
    uint   matFlags  = asuint(gbufMatTex.Load(int3(pix, 0)).y);

    uint giFlags = asuint(giFlagsTex.Load(int3(pix, 0)).y);
    float2 mv = mvTex.SampleLevel(s0, uv, 0.0f).xy;
    float2 mvScale = asfloat(camBuf.Load2(camBias + 76u));

    // Decode 24-bit packed 12+12 octahedral normal.
    uint3 n8 = uint3(255.0f * normRGB);
    uint n24 = n8.x | (n8.y << 8u) | (n8.z << 16u);
    float2 octRaw = mad(0.000488400517f, float2(n24 & 4095u, (n24 >> 12u) & 4095u), -1.0f);
    float3 N = decode_oct(octRaw);
    // Store the current normal here so N dies at the last bilateral tap.
    uavTab1_576[pix] = float4(encode_oct_unorm(N), 0.0f, 0.0f);

    uint classBits = class_bits(matFlags);

    // Carry the roughness byte, exclusion mask, GI flags and class in one word.
    // Material 5 is always excluded, material 3 only with bit 4 clear.
    uint exclusions = select((matFlags & 16u) != 0u, 0x20u, 0x28u);
    uint material = pack_u8(uint4(roughBits, exclusions >> (matFlags & 7u), giFlags, classBits));

    // Linear depth is also an output. The rest of the camera basis is
    // needed only when a previous-frame tap matches.
    float4 cam8 = asfloat(camBuf.Load4(camBias + 8u));
    float linearZ = cam8.x / ((cam8.y + 1.0f) - depth);

    float2 prevUV = mad(mvScale, mv, uv);
    float2 prevPixF = mad(screenParams.xy, prevUV, -0.5f);
    float2 gatherUV = (floor(prevPixF) + 1.0f) * screenParams.zw;

    // 4. Temporal reprojection and diffuse GI accumulation.
    float4 reprojW = 0.0f;
    bool   didBlend = false;
    float3 prevComp = 0.0f;
    float  blendFactor = 0.0f;
    float  specHistFactor = 1.0f;
    int    effHistCount = 1;
    float viewAlign = 0.0f;
    float  prevExp = 0.0f;

    bool reprojInBounds = (enableReproj != 0u) &
        (abs(mad(prevUV.x, 2.0f, -1.0f)) < 1.0f) &
        (abs(mad(prevUV.y, -2.0f, 1.0f)) < 1.0f);

    uint history = 0xc0c0c0c0u; // four invalid taps
    float4 gPrevDepth = 0.0f;
    [branch]
    if (reprojInBounds)
    {
        gPrevDepth = abs(prevDepthTex.GatherRed(s0, gatherUV));
        uint4  gPrevMeta  = asuint(prevMetaTex.GatherRed(s0, gatherUV));

        // Vectorized 4-tap bilateral reprojection weights (Gather order: .w=(0,0), .z=(1,0), .x=(0,1), .y=(1,1)).
        // A negative tap wraps above any nonnegative signed limit. Add the
        // neighbor offset in uint so a base of -1 still admits tap zero.
        uint2 basePos = asuint(int2(prevPixF));
        uint2 limit = uint2(maxCoord); // Nonnegative after the screen-bounds test.
        bool2 lo = basePos < limit;
        bool2 hi = (basePos + 1u) < limit;
        bool4 tapValid = and(bool4(lo.x & hi.y, hi.x & hi.y, hi.x & lo.y, lo.x & lo.y), (gPrevDepth != 0.0f));

        // Matching taps retain their six payload bits. A class mismatch
        // sets bit 6. Invalid taps also set bit 7, since only those must
        // be excluded from normal confidence. Clamp before packing so
        // arbitrary high metadata bits cannot alias a matching class.
        uint4 classified = min(gPrevMeta ^ classBits, 64u);
        history = pack_u8(select(tapValid, classified, 192u));
    }

    // No matching tap means exactly zero history weight. Skip the previous
    // projection, both normal gathers and the depth filter together.
    [branch]
    if ((history & 0x40404040u) != 0x40404040u)
    {
        float4 cam24 = asfloat(camBuf.Load4(camBias + 24u));
        float3 cam40 = asfloat(camBuf.Load3(camBias + 40u));
        float2 ndc = float2(mad(uv.x, 2.0f, -1.0f), mad(uv.y, -2.0f, 1.0f));
        float3 rayDir = float3(
            mad(cam8.z,  ndc.x, mad(cam8.w,  ndc.y, cam24.x)),
            mad(cam24.y, ndc.x, mad(cam24.z, ndc.y, cam24.w)),
            mad(cam40.x, ndc.x, mad(cam40.y, ndc.y, cam40.z)));
        float3 pos = rayDir * linearZ;

        // Reproject current position through previous view-projection to gauge parallax speed.
        float4 r0 = asfloat(cbPrevVP_d[26]);
        float4 r1 = asfloat(cbPrevVP_d[27]);
        float4 r2 = asfloat(cbPrevVP_d[28]);
        float4 r3 = asfloat(cbPrevVP_d[29]);

        float3 clipXYW = pos.x * r0.xyw + pos.y * r1.xyw + pos.z * r2.xyw + r3.xyw;
        float2 clipNdc = clipXYW.xy / clipXYW.z;
        float du = mad(-0.5f, clipNdc.x, prevUV.x - 0.5f);
        float dv = prevUV.y - mad(clipNdc.y, -0.5f, 0.5f);
        float uvDiff = sqrt(du * du + dv * dv);
        float normalRejParam = asfloat(cbMain_d[8].w);

        // Where nothing is compared below (the parameter is 0 at the lowest setting of the indirect light) the history keeps
        // its weight. The title leaves 0 here, and every frame of that setting then starts from nothing: grain that crawls.
        float accNormalConf = 1.0f;

        [branch]
        if (normalRejParam > 0.0f)
        {
            float4 gPrevNormX = prevNormTex.GatherRed(s0, gatherUV);
            float4 gPrevNormY = prevNormTex.GatherGreen(s0, gatherUV);

            // One tap at a time (the same per-tap expressions the float4 form had), so a tap's decoded
            // normal dies before the next is decoded.
            float4 ndot = float4(
                tap_ndot(gPrevNormX.x, gPrevNormY.x, N),
                tap_ndot(gPrevNormX.y, gPrevNormY.y, N),
                tap_ndot(gPrevNormX.z, gPrevNormY.z, N),
                tap_ndot(gPrevNormX.w, gPrevNormY.w, N));
            // Only classes 1 and 2 use the motion-dependent confidence.
            // Include valid class mismatches here, just as in the original.
            float normalMotionScale = normalRejParam * saturate(250.0f * uvDiff);
            bool4 valid = (history & uint4(0x80u, 0x8000u, 0x800000u, 0x80000000u)) == 0u;
            // The shared ramp is monotone and maps -1 to zero.
            float4 validDot = select(valid, ndot, -1.0f);
            float maxDot = max(max(validDot.x, validDot.y), max(validDot.z, validDot.w));
            float confidence = saturate(100.0f * ((0.00999999978f - normalMotionScale) + maxDot));
            accNormalConf = select((material - 0x40000000u) < 0x80000000u, confidence, 1.0f);
            // Normal rejection sets the same exclusion bit as a class mismatch.
            history |= pack_u8(select(ndot < 0.75f, 64u, 0u));
        }

        float negMaxPrevDepth = -max(max(gPrevDepth.w, gPrevDepth.z), max(gPrevDepth.x, gPrevDepth.y));
        float motionFactor = saturate(999.999939f * uvDiff);
        float2 cbMain256 = asfloat(cbMain_d[16].zw); // +256 .zw
        float  depthRejSlow = asfloat(cbMain_d[7].w); // +112 .w
        float  depthRejScale = select(motionFactor > 0.5f, cbMain256.x, depthRejSlow);
        float  depthBias = cbMain256.y;

        float invSafeZ = 1.0f / max(9.99999975e-06f, linearZ);
        float4 dz = gPrevDepth - linearZ;
        float4 relDz = min(abs(dz), abs(dz + depthBias)) * invSafeZ;

        float4 dzScaled = saturate(relDz * depthRejScale);
        // Invalid taps already have bit 6 set.
        uint4 tapMeta = unpack_u8u32(history);
        float4 weight = select(tapMeta < 64u, 1.0f - dzScaled, 0.0f);

        float2 f = frac(prevPixF);
        float2 omf = 1.0f - f;
        // Preserve the original DXIL multiply order before summing weights.
        reprojW = (weight * float4(f.y, f.x, f.x, omf.x)) * float4(omf.x, f.y, omf.y, omf.y);

        float wSum = reprojW.x + reprojW.y + reprojW.z + reprojW.w;
        [branch]
        if (wSum > 0.0f)
        {
            float invWSum = 1.0f / wSum;
            reprojW *= invWSum;

            // Rejected taps have zero weight regardless of their payload.
            float4 tapHist = (float4)(tapMeta & 15u);
            float histSum = dot(reprojW, tapHist);
            int histCount = (int)mad(histSum, 1.0f, 0.5f) + 1;

            float4 depthPenalty = mad(saturate(64.0f * relDz), -0.5f * motionFactor, 1.0f);
            float reprojConf = dot(reprojW, depthPenalty) * accNormalConf;

            float useRoughDisocc = asfloat(cbMain_d[13].w); // +208 .w
            float conf = reprojConf;
            // Bits 7 and 8 disable roughness rejection. A one-frame cap or
            // zero confidence already forces the effective count to one.
            if ((useRoughDisocc > 0.0f) & ((material & 0x180u) == 0u) &
                (histCount > 1) & (reprojConf > 0.0f))
            {
                float4 tapRough2 = (float4)((tapMeta >> 4u) & 3u) * 0.333333343f;
                float rough3 = (float)((material >> 4u) & 7u) * 0.142857149f;
                float prevRough2 = dot(reprojW, tapRough2);
                float2 cbMain176 = asfloat(cbMain_d[11].zw); // +176 .zw
                float invDenom = 1.0f / (cbMain176.x - cbMain176.y);
                invDenom = select(isinf(invDenom), abs(invDenom), invDenom);
                float roughRamp = saturate((abs(rough3 - prevRough2) - cbMain176.y) * invDenom);
                // Finish consuming tap metadata before either half-resolution
                // gather. A zero ramp makes both gathers unnecessary.
                conf = 0.0f;
                [branch]
                if (roughRamp > 0.0f)
                {
                    float3 cbMain512 = asfloat(cbMain_d[32].xyz);
                    float roughMod = mad(cbMain512.z, rough3 - 1.0f, 1.0f);
                    float ao4 = half_ao4(uv, cbMain512.xy, linearZ);
                    conf = (reprojConf * ao4) * roughRamp * roughMod;
                }
            }

            float2 cbMain400 = asfloat(cbMain_d[25].xy);
            float rough4 = (float)(material & 15u) * 0.0666666701f;
            bool  isMat1Or2 = ((material >> 30u) - 1u) < 2u;
            float roughMod4 = select(isMat1Or2 & (cbMain400.x > 0.0f), mad(cbMain400.y, 1.0f - rough4, rough4), rough4);

            float specHistScale = asfloat(cbMain_d[30].z); // +480 .z
            specHistFactor = specHistScale * roughMod4;
            effHistCount = min((int)max(1.0f, 16.0f * conf * specHistFactor), histCount);
            int2 maxHist = asint(cbMain_d[8].yz);
            int clampedHist = min(select(isMat1Or2, maxHist.y, maxHist.x), effHistCount);
            blendFactor = 1.0f - (1.0f / (float)clampedHist);

            // A one-frame history gives exactly zero weight. Both compressed
            // endpoints are finite after finite_or, so no history fetch is needed.
            // Still run the current texel's compress/expand round trip below.
            [branch]
            if (blendFactor != 0.0f)
            {
                prevExp = asfloat(prevExpBuf.Load(srv_bias(biases, 2u)));

                // Finish both view rays before the diffuse gathers.
                if (((material & 0xc0000u) != 0u) & (blendFactor > 0.0f))
                {
                    float3 pr0 = asfloat(cbMain_d[21].xyz);
                    float3 pr1 = asfloat(cbMain_d[22].xyz);
                    float3 pr2 = asfloat(cbMain_d[23].xyz);
                    // (x + x) - 1 == mad(x, 2, -1) and 1 - (y + y) == mad(y, -2, 1) exactly (doubling is exact); the
                    // different form keeps the bounds test's values from being carried here.
                    float2 prevNdc = float2((prevUV.x + prevUV.x) - 1.0f, 1.0f - (prevUV.y + prevUV.y));
                    float3 prevRay = float3(
                        mad(pr0.x, prevNdc.x, mad(pr0.y, prevNdc.y, pr0.z)),
                        mad(pr1.x, prevNdc.x, mad(pr1.y, prevNdc.y, pr1.z)),
                        mad(pr2.x, prevNdc.x, mad(pr2.y, prevNdc.y, pr2.z)));
                    // A zero vector (no valid previous depth) gives a zero direction, hence viewAlign 0, instead
                    // of NaN.
                    float3 prevV   = prevRay * negMaxPrevDepth;
                    float  prevL2  = dot(prevV, prevV);
                    float3 prevDir = (prevL2 > 1e-12f) ? prevV * rsqrt(prevL2) : float3(0.0f, 0.0f, 0.0f);
                    float3 curDir  = normalize(pos);
                    viewAlign = saturate((-dot(curDir, prevDir) - 0.995000005f) * 200.000198f);
                }

                float3 prevDiff = gather_history(prevDiffTex, gatherUV, reprojW) * prevExp;
                prevComp = select(prevDiff > 1.0f, sqrt(prevDiff), prevDiff);
            }
            didBlend = true;
        }
    }

    // 5. Current exposure and diffuse blend.
    float2 expCur = asfloat(expBuf.Load2(srv_bias(biases, 1u)));
    float3 diffOut = finite_or(curDiffTex.Load(int3(pix, 0)).xyz * expCur.x, 0.0f);
    if (didBlend)
    {
        float3 curComp = select(diffOut > 1.0f, sqrt(diffOut), diffOut);
        float3 blended = lerp(curComp, finite_or(prevComp, curComp), blendFactor);
        diffOut = select(blended > 1.0f, blended * blended, blended);
    }

    // 6. Store diffuse GI, signed linear depth and packed history metadata.
    float3 diffFinal = finite_radiance(diffOut * expCur.y);
    bool hasSpec = (material & 0x40000u) != 0u;
    bool hasTrans = (material & 0x80000u) != 0u;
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
    outLinearDepth[pix] = select(hasSpec, -linearZ, linearZ).xxxx;

    // For 3-bit r, floor(7*r/16) gives the same 0,0,0,1,1,2,2,3
    // as truncating r * 0.428571463. Keep the result in bits 4..5.
    uint surfaceClassBits = material >> 24u;
    uint rough2Packed = (((material >> 4u) & 7u) * 7u) & 0x30u;
    uint metaWord = surfaceClassBits | rough2Packed | (uint)min(15, effHistCount);
    outMeta[pix] = asfloat(metaWord).xxxx;

#if REFLECTIVE_CAUSTICS
    // 7. Half-resolution 6-5-5 temporal accumulation (even pixels only).
    if (((pix.x | pix.y) & 1u) == 0u)
    {
        uint2 halfPix = pix >> 1u;
        uint cur16 = asuint(curHalfTex.Load(int3(halfPix, 0)).x);
        float3 c = unpack_655(cur16);

        // A nonzero blend requires the strict previous-UV bounds test above.
        [branch]
        if (blendFactor != 0.0f)
        {
            uint2 prevHalfPix = uint2(round(prevPixF * 0.5f));
            uint prev16 = asuint(prevHalfTex.Load(int3(prevHalfPix, 0)).x);
            float3 p = unpack_655(prev16);
            c = lerp(c, p, blendFactor);
        }

        uint p0 = (uint)(63.0f * saturate(c.x));
        uint p1 = (uint)(31.0f * saturate(c.y));
        uint p2 = (uint)(31.0f * saturate(c.z));
        uint packed16 = p0 | (p1 << 6u) | (p2 << 11u);

        RWTexture2D<float4> outHalfTex = uavTab1_832;
        outHalfTex[halfPix] = asfloat(packed16).xxxx;
    }
#endif

    // Only specular and translucent paths need the tonemap scale.
    uint packSpecFlag = cbTonemap_d[42].x;

    float tonemapScale = 0.0f;
    if (hasSpec | (hasTrans & (blendFactor > 0.0f)))
        tonemapScale = asfloat(cbTonemap_d[9].x) * expLutTex.Load(int3(0, 0, 0)).x;

    float specBlend = (blendFactor * specHistFactor) * viewAlign;

    // 8. Specular GI temporal accumulation.
    if (hasSpec)
    {
        float3 curSpec = finite_or(curSpecTex.Load(int3(pix, 0)).xyz * expCur.x, 0.0f);
        float3 tmSpec  = tonemap_fwd(curSpec, tonemapScale);

        if (blendFactor > 0.0f)
        {
            float3 prevSpec = gather_history(prevSpecTex, gatherUV, reprojW) * prevExp;
            float3 tmPrevSpec = finite_or(tonemap_fwd(prevSpec, tonemapScale), tmSpec);
            tmSpec = lerp(tmSpec, tmPrevSpec, specBlend);
        }

        float3 specFinal = finite_radiance(tonemap_inv(tmSpec, tonemapScale) * expCur.y);

        if (packSpecFlag != 0u)
        {
            RWTexture2D<float4> outSpec2P = uavTab1_608;
            outSpec2P[pix] = asfloat(pack_rgb9e5(specFinal)).xxxx;
        }
        else
        {
            RWTexture2D<float4> outSpec2U = uavTab1_800;
            outSpec2U[pix] = float4(specFinal, 0.0f);
        }

        RWTexture2D<float4> outSpecAlways = uavTab1_768;
        outSpecAlways[pix] = float4(specFinal, 0.0f);
    }

    // 9. Secondary specular / translucent GI temporal accumulation.
    float3 transFinal = 0.0f;
    if (hasTrans)
    {
        float3 transVal = finite_or(curTransTex.Load(int3(pix, 0)).xyz * expCur.x, 0.0f);

        if (blendFactor > 0.0f)
        {
            float4 gTR = prevTransTex.GatherRed(s1, gatherUV);
            float4 gTG = prevTransTex.GatherGreen(s1, gatherUV);
            float4 gTB = prevTransTex.GatherBlue(s1, gatherUV);
            float4 tw = select((gTR + gTG + gTB) > 0.0f, reprojW, 0.0f);
            float twSum = tw.x + tw.y + tw.z + tw.w;
            if (twSum > 0.0f)
            {
                float3 prevTransRaw = weighted_gather_rgb(tw, gTR, gTG, gTB) / twSum;
                if (any(prevTransRaw > 0.0f))
                {
                    float3 tmTrans     = tonemap_fwd(transVal, tonemapScale);
                    float3 tmPrevTrans = finite_or(tonemap_fwd(prevTransRaw * prevExp, tonemapScale), tmTrans);
                    tmTrans = lerp(tmTrans, tmPrevTrans, specBlend);
                    transVal = tonemap_inv(tmTrans, tonemapScale);
                }
            }
        }

        transFinal = finite_radiance(transVal * expCur.y);
    }

    if (packSpecFlag != 0u)
    {
        RWTexture2D<float4> outSpecP = uavTab1_640;
        // transFinal stays zero when absent, and RGB9E5 encodes black as zero.
        outSpecP[pix] = asfloat(pack_rgb9e5(transFinal)).xxxx;
    }
    else
    {
        RWTexture2D<float4> outSpecU = uavTab1_672;
        outSpecU[pix] = float4(transFinal, 0.0f);
    }
}

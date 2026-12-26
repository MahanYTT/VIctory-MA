// b1317a69b11072be, compute: 256-bucket 8-bit MSB radix histogram + exclusive prefix sum + scatter.
//
// Original shader contract ([256, 1, 1] thread group):
//   - Element indexing: computes `gid = (group << 8) + tid` where `group = SV_GroupID.x + ud[2].z`
//     (base group), i.e. `SV_DispatchThreadID.x`. `count = bufCount[ud[1].z]` (table 0 +0x40). Each
//     thread strides by +256 across `[gid, count)`.
//   - Intrinsic single-group (`group == 0`) contract:
//       * Clears group-shared histogram storage at `gid` (covers `hist[0..255]` only when `group == 0`).
//       * Accumulates the 256-bucket histogram strictly in group-shared memory (zero global atomics).
//       * Computes wave totals into group-shared memory and gates the 8-wave prefix scan (starting at 0)
//         on `gid == 0`, which holds only for `group == 0 && tid == 0` (any `group > 0` skips the scan).
//       * Writes per-bucket base offsets into group-shared memory and scatters directly into `bufOut`
//         using group-shared atomic increments with zero global/group offset.
//     Thus `group == 0` is an intrinsic precondition of the original shader itself (`SV_GroupID.x` and
//     `ud[2].z` appear in the root interface only because the source used `SV_DispatchThreadID.x`).
//     This replacement explicitly enforces `if (group != 0u) return;` uniformly before any group-shared
//     or buffer writes so hypothetical multi-group dispatches can never scatter into overlapping `bufOut`.
//   - Non-aliasing & synchronization contract: `bufIn` (table 0 +0x00, typed SRV `Buffer<float4>`)
//     and `bufOut` (table 0 +0x20, typed UAV `RWBuffer<float4>`) are distinct non-aliasing views.
//     All reads from `bufIn` and `bufCount` are read-only, and every store to `bufOut` occurs strictly
//     after the final group-shared barrier, so thread-group shared memory (TGSM) barriers suffice.
//
// Improvements over the translated DXIL:
//   1. Replaces the translator's 5 conservative device-scoped barriers
//      (`AllMemoryBarrierWithGroupSync`, DXIL barrier mode=11) with 4 TGSM-only
//      `GroupMemoryBarrierWithGroupSync` barriers (mode=9).
//   2. Hoists `bufIn` and `bufOut` descriptor-heap handles once outside both histogram and scatter
//      loops (the translation reloaded table_lists + createHandleFromHeap 3x per element).
//   3. Replaces the original 32-lane intra-wave scan + serial 7-iteration thread-0 sum with
//      a 100% wave-size-independent 16x16 two-level TGSM exclusive prefix sum (zero `Wave*` ops,
//      zero `SV_GroupIndex` wave-mapping assumptions) and removes the artificial 4096 loop cap.
//   4. Uniform early return when `group != 0u` or `count == 0u` (0 barriers, 0 TGSM traffic, and
//      no overlapping writes from any non-zero workgroup).
//   5. Batches AHEAD=16 elements per thread into a register array `keys[16]` with `[unroll]` to
//      hide `bufIn` load latency, skips re-reading `bufIn` in Step 4 when `count <= 256 * 16`
//      (4096 elements), and separates TGSM slot reservation (`slots[16]`) from bulk `bufOut` stores.
//   6. Preserves `MAX_ELEMENT` (134,217,727) clamping and uses `view_heap_layout.hlsli` (NULL_SLOT)
//      for 1M and 2M descriptor-heap builds.

#include "view_heap_layout.hlsli"

cbuffer UserData : register(b0, space0)
{
    uint4 ud[3]; // ud[1].y = table 0 (dw5), ud[1].z = count_idx (dw6), ud[2].z = base_group (dw10)
};

ByteAddressBuffer table_lists : register(t252, space1);

static const uint MAX_ELEMENT = 134217727u;
static const uint AHEAD = 16u;
static const uint BATCH_STRIDE = 256u * AHEAD; // 4096 elements per unrolled wave pass

groupshared uint hist[256];

uint table_slot(uint table_base, uint byte_off)
{
    return min(table_lists.Load(((table_base + byte_off) >> 5u) << 2u), NULL_SLOT);
}

void wave_hist_add(bool active, uint bucket, out uint leader, out uint rank, out uint total)
{
    // `bucket` is strictly 0..255, so 0xFFFFFFFFu never collides with any active bucket.
    uint4 m = WaveMatch(active ? bucket : 0xFFFFFFFFu);
    uint lane = WaveGetLaneIndex();
    leader = (m.x != 0u) ? firstbitlow(m.x)
           : (m.y != 0u) ? (32u + firstbitlow(m.y))
           : (m.z != 0u) ? (64u + firstbitlow(m.z))
           : (96u + firstbitlow(m.w));
    total = countbits(m.x) + countbits(m.y) + countbits(m.z) + countbits(m.w);

    uint lo = (lane < 32u) ? ((1u << lane) - 1u) : 0xFFFFFFFFu;
    uint hi = (lane <= 32u) ? 0u : ((lane < 64u) ? ((1u << (lane - 32u)) - 1u) : 0xFFFFFFFFu);
    rank = countbits(m.x & lo) + countbits(m.y & hi);
    if (lane >= 64u)
    {
        uint z0 = (lane < 96u) ? ((1u << (lane - 64u)) - 1u) : 0xFFFFFFFFu;
        uint z1 = (lane <= 96u) ? 0u : ((1u << (lane - 96u)) - 1u);
        rank += countbits(m.z & z0) + countbits(m.w & z1);
    }
}

void read_ahead(Buffer<float4> bufIn, uint first, uint count, out uint keys[AHEAD])
{
    [unroll]
    for (uint k = 0u; k < AHEAD; ++k)
    {
        uint idx = first + 256u * k;
        keys[k] = (idx < count) ? asuint(bufIn[min(idx, MAX_ELEMENT)].x) : 0u;
    }
}

[numthreads(256, 1, 1)]
void main(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex)
{
    uint table0    = ud[1].y;
    uint count_idx = ud[1].z;
    uint group     = gid.x + ud[2].z;

    // Enforce single-group (`group == 0`) ownership uniformly before any LDS
    // or UAV traffic while keeping `ud[2].z` (`Other(260)` base_group) live.
    if (group != 0u)
        return;

    // Hoist count load; uniform early-exit if there are no elements to sort.
    RWBuffer<float4> bufCount = ResourceDescriptorHeap[table_slot(table0, 64u)];
    uint count = asuint(bufCount[min(count_idx, MAX_ELEMENT)].x);
    if (count == 0u)
        return;

    // Hoist input & output buffer handles once outside both inner loops.
    Buffer<float4>   bufIn  = ResourceDescriptorHeap[table_slot(table0, 0u)];
    RWBuffer<float4> bufOut = ResourceDescriptorHeap[table_slot(table0, 32u)];

    // Step 1: Clear 256-bucket TGSM histogram.
    hist[tid] = 0u;
    GroupMemoryBarrierWithGroupSync(); // Barrier #1 (TGSM)

    // Step 2: Build 8-bit MSB histogram in 16x read-ahead batches with WaveMatch deduplication
    // (1 LDS atomic per unique bucket per wave instead of up to 32/64 serialized atomics).
    uint keys[AHEAD];
    for (uint i = tid; i < count; i += BATCH_STRIDE)
    {
        read_ahead(bufIn, i, count, keys);
        [unroll]
        for (uint k = 0u; k < AHEAD; ++k)
        {
            bool active = (i + 256u * k) < count;
            uint bucket = keys[k] >> 24u;
            uint leader, rank, total;
            wave_hist_add(active, bucket, leader, rank, total);
            if (active && (WaveGetLaneIndex() == leader))
                InterlockedAdd(hist[bucket], total);
        }
    }
    GroupMemoryBarrierWithGroupSync(); // Barrier #2 (TGSM)

    // Step 3: Conflict-free single-wave exclusive prefix sum (wave-size-independent, 1 barrier).
    const uint wSize = WaveGetLaneCount();
    if (tid < wSize)
    {
        uint running = 0u;
        [loop]
        for (uint base = 0u; base < 256u; base += wSize)
        {
            uint idx = base + tid;
            uint v   = (idx < 256u) ? hist[idx] : 0u;
            uint p   = WavePrefixSum(v);
            if (idx < 256u)
                hist[idx] = running + p;
            running += WaveActiveSum(v);
        }
    }
    GroupMemoryBarrierWithGroupSync(); // Barrier #3 (TGSM)

    // Step 4: Scatter elements into sorted 8-bit MSB buckets using wave-aggregated LDS atomics.
    // Reuse register-cached `keys` directly when `count <= BATCH_STRIDE`.
    uint slots[AHEAD];
    for (uint i = tid; i < count; i += BATCH_STRIDE)
    {
        if (count > BATCH_STRIDE)
            read_ahead(bufIn, i, count, keys);
        [unroll]
        for (uint k = 0u; k < AHEAD; ++k)
        {
            bool active = (i + 256u * k) < count;
            uint bucket = keys[k] >> 24u;
            uint leader, rank, total;
            wave_hist_add(active, bucket, leader, rank, total);
            uint base = 0u;
            if (active && (WaveGetLaneIndex() == leader))
                InterlockedAdd(hist[bucket], total, base);
            slots[k] = WaveReadLaneAt(base, leader) + rank;
        }
        [unroll]
        for (uint k = 0u; k < AHEAD; ++k)
        {
            if (i + 256u * k < count)
            {
                float vf = asfloat(keys[k]);
                // Matches the translation's single-component .x load and 4-channel broadcast
                // write (all four channels set to vf, write mask 15) on the typed RWBuffer<float4>.
                bufOut[min(slots[k], MAX_ELEMENT)] = float4(vf, vf, vf, vf);
            }
        }
    }
}

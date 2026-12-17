// One 4x4 output per thread. The descriptor list holds one dword
// per 32-byte guest entry. Entry 3 can also point inside the heap view.
cbuffer UserData : register(b0) { uint4 ud[2]; }
ByteAddressBuffer slots : register(t252, space1);
static const uint MAX_BYTE = 2147483584u;
static const uint MAX_ELEMENT = 134217727u;

uint entry(uint offset) {
    return slots.Load(min(((ud[1].x >> 5) << 2) + offset / 8, MAX_BYTE));
}

#if SCALAR
static const uint A = 0, B = 32, C = 64; // R16_UINT

uint4 load4(RWBuffer<uint4> buf, uint idx, uint remaining, uint r) {
    // Row 0 uses OR for all lanes, row 2 only for lane 1. Odd
    // strides leave no guaranteed low zero bits on rows 1 and 3.
    uint4 v = 0;
    v.x = buf[min(idx, MAX_ELEMENT)].x;
    if (remaining > 1) v.y = buf[min((r & 1) ? idx + 1 : idx | 1, MAX_ELEMENT)].x;
    if (remaining > 2) v.z = buf[min(r ? idx + 2 : idx | 2, MAX_ELEMENT)].x;
    if (remaining > 3) v.w = buf[min(r ? idx + 3 : idx | 3, MAX_ELEMENT)].x;
    return v;
}
#else
static const uint A = 64, B = 0, C = 32; // R16G16B16A16_UINT

uint4 load4(RWBuffer<uint4> buf, uint idx, uint remaining, uint r) {
    return buf[min(idx >> 2, MAX_ELEMENT)];
}
#endif

// Pad by one vector per row. Native halves in shared memory retain
// every input bit, including subnormals and NaN payloads.
groupshared half4 leftTile[TILE][TILE / 4 + 1];
groupshared half4 rightTile[TILE][TILE / 4 + 1];

float4 widen(half4 v) {
    return f16tof32((uint4)asuint16(v));
}

// The translated dot reduces adjacent pairs, odd product first. Each
// cast is an RNE boundary. Widen with LegacyF16ToF32 (131) throughout.
half4 accumulate(float4 a, float4 b0, float4 b1, float4 b2, float4 b3, half4 sum) {
    precise half4 odd1 = (half4)(a.y * b1);
    precise half4 odd3 = (half4)(a.w * b3);
    precise half4 lo = (half4)mad(a.x, b0, widen(odd1));
    precise half4 hi = (half4)mad(a.z, b2, widen(odd3));
    precise half4 dot4 = (half4)(widen(lo) + widen(hi));
    precise half4 next = (half4)(widen(dot4) + widen(sum));
    return next;
}

#if TILE == 32
[numthreads(64, 1, 1)]
#else
[numthreads(16, 16, 1)]
#endif
void main(uint3 group : SV_GroupID, uint tid : SV_GroupIndex) {
    uint tag = entry(96);
    bool indirect = (tag >> 31) != 0;
    ByteAddressBuffer constants = ResourceDescriptorHeap[min(indirect ? HEAP_VIEW_SLOT : tag, NULL_SLOT)];
    uint offset = indirect ? tag << 4 : 0;
    uint4 dims = constants.Load4(min(offset + 16, MAX_BYTE));
    uint M = dims.x, K = dims.y, N = dims.z;
#if !SCALAR
    // A and C rows must start on vector boundaries. Reject malformed
    // strides uniformly, before any shared memory access or full UAV store.
    if ((K | N) & 3) return;
#endif
    uint start = dims.w << 8;
    uint end = min(start + 256, K);
    uint3 bases = constants.Load3(min(offset, MAX_BYTE)).yzx << 3;
    RWBuffer<uint4> left = ResourceDescriptorHeap[min(entry(A), NULL_SLOT)];
    RWBuffer<uint4> right = ResourceDescriptorHeap[min(entry(B), NULL_SLOT)];
    RWBuffer<uint4> output = ResourceDescriptorHeap[min(entry(C), NULL_SLOT)];

    uint x = tid % (TILE / 4), y = tid / (TILE / 4);
    uint row = group.x * TILE + 4 * y;
    uint col = group.y * TILE + 4 * x;
    half4 sums[4] = (half4[4])0;
    // Even an empty split still performs the final C + 0 (signed zero).
    [loop] for (uint ks = start; ks < end; ks += TILE) {
        uint ka = ks + 4 * x;
        [unroll] for (uint r = 0; r < 4; ++r) {
            uint kb = ks + 4 * y + r;
            uint4 a = 0, b = 0;
            if (row + r < M && ka < K)
                a = load4(left, bases.x + (row + r) * K + ka, K - ka, r);
            if (kb < K && col < N)
                b = load4(right, bases.y + kb * N + col, N - col, r);
            leftTile[4 * y + r][x] = asfloat16((uint16_t4)a);
            rightTile[4 * y + r][x] = asfloat16((uint16_t4)b);
        }
        GroupMemoryBarrierWithGroupSync();
        [loop] for (uint k = 0; k < TILE; k += 4) {
            // Load A first so DXC preserves the translated fmul operand
            // order even when both multiplicands carry NaN payloads.
            float4 a[4];
            [unroll] for (uint r = 0; r < 4; ++r)
                a[r] = widen(leftTile[4 * y + r][k / 4]);
            float4 b0 = widen(rightTile[k][x]);
            float4 b1 = widen(rightTile[k + 1][x]);
            float4 b2 = widen(rightTile[k + 2][x]);
            float4 b3 = widen(rightTile[k + 3][x]);
            [unroll] for (uint r = 0; r < 4; ++r)
                sums[r] = accumulate(a[r], b0, b1, b2, b3, sums[r]);
        }
        GroupMemoryBarrierWithGroupSync();
    }

    // Non-atomic C read/modify/write. Split-K dispatches must be serialized.
    [unroll] for (uint r = 0; r < 4; ++r) {
        if (row + r >= M || col >= N) continue;
        uint idx = bases.z + (row + r) * N + col;
#if SCALAR
        [unroll] for (uint j = 0; j < 4; ++j) {
            if (col + j >= N) continue;
            uint at = min((r & 1) == 0 && j == 1 ? (idx | 1) : idx + j, MAX_ELEMENT);
            precise half value = (half)(f16tof32(output[at].x) + f16tof32(asuint16(sums[r][j])));
            output[at] = (uint)asuint16(value);
        }
#else
        uint at = min(idx >> 2, MAX_ELEMENT);
        precise half4 value = (half4)(f16tof32(output[at]) + widen(sums[r]));
        output[at] = (uint4)asuint16(value);
#endif
    }
}

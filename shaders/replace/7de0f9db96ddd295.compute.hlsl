// Split-K FP16 GEMV kernel (7de0f9db96ddd295)
// Native 16-bit half4 arithmetic matching the Strike 1 MatMul trio contract
// (b0 user data, t252,space1 slot list, R16G16B16A16_UINT typed buffers).
// Collapses 27 translated barriers down to 2 barriers while preserving the
// exact binary-tree reduction order over tid.y (32, 16, 8, 4, 2, 1).
#include "view_heap_layout.hlsli"

cbuffer UserData : register(b0) { uint4 ud[2]; }
ByteAddressBuffer slots : register(t252, space1);

static const uint MAX_BYTE = 2147483584u;
static const uint MAX_ELEMENT = 134217727u;
static const uint B_OFF = 0u;
static const uint C_OFF = 4u;
static const uint A_OFF = 8u;
static const uint DIMS_OFF = 12u;

groupshared half4 lds0[64][4];
groupshared half4 lds1[8][4];

uint load_slot(uint table_base, uint off) {
    return slots.Load(min(table_base + off, MAX_BYTE));
}

float4 widen(half4 v) {
    return f16tof32((uint4)asuint16(v));
}

half4 add_h4(half4 x, half4 y) {
    precise half4 r = (half4)(widen(x) + widen(y));
    return r;
}

half4 dot4_h4(half4 a, half4 b0, half4 b1, half4 b2, half4 b3) {
    float4 af = widen(a);
    float4 b0f = widen(b0);
    float4 b1f = widen(b1);
    float4 b2f = widen(b2);
    float4 b3f = widen(b3);
    precise half4 odd1 = (half4)(af.y * b1f);
    precise half4 odd3 = (half4)(af.w * b3f);
    precise half4 lo = (half4)mad(af.x, b0f, widen(odd1));
    precise half4 hi = (half4)mad(af.z, b2f, widen(odd3));
    return add_h4(lo, hi);
}

[numthreads(4, 64, 1)]
void main(uint3 group : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    uint table_base = (ud[1].x >> 5) << 2;
    uint col = ((group.x + ud[1].y) << 4) + (tid.x << 2);

    uint ctag = load_slot(table_base, DIMS_OFF);
    bool indirect = (ctag >> 31) != 0;
    ByteAddressBuffer constants = ResourceDescriptorHeap[min(indirect ? HEAP_VIEW_SLOT : ctag, NULL_SLOT)];
    uint coff = indirect ? (ctag << 4) : 0u;
    uint4 dims = constants.Load4(min(coff + 16u, MAX_BYTE));
    uint M = dims.x, K = dims.y, N = dims.z, split = dims.w;
    uint kb = (split << 8) + (tid.y << 2);

    bool active = (col < N) && (kb < K);
    uint base_c = 0u;
    half4 sum = (half4)0;

    if (active) {
        uint3 bases = constants.Load3(min(coff, MAX_BYTE));
        base_c = bases.x;
        uint base_a = bases.y;
        uint base_b = bases.z;

        RWBuffer<uint4> buf_b = ResourceDescriptorHeap[min(load_slot(table_base, B_OFF), NULL_SLOT)];
        uint b_base = (base_b << 3) + kb * N + col;
        uint4 b0 = buf_b[min(b_base >> 2, MAX_ELEMENT)];
        uint4 b1 = ((kb | 1u) < K) ? buf_b[min((b_base + N) >> 2, MAX_ELEMENT)] : (uint4)0;
        uint4 b2 = ((kb | 2u) < K) ? buf_b[min((b_base + (N << 1)) >> 2, MAX_ELEMENT)] : (uint4)0;
        uint4 b3 = ((kb | 3u) < K) ? buf_b[min((b_base + N * 3u) >> 2, MAX_ELEMENT)] : (uint4)0;

        uint4 a_raw = (uint4)0;
        if (M != 0u) {
            RWBuffer<uint4> buf_a = ResourceDescriptorHeap[min(load_slot(table_base, A_OFF), NULL_SLOT)];
            uint a_idx = ((base_a << 3) + kb) >> 2;
            a_raw = buf_a[min(a_idx, MAX_ELEMENT)];
            uint rem = min(4u, K - kb);
            if (rem == 3u) {
                a_raw.w = 0u;
            } else if (rem == 2u) {
                a_raw.z = 0u;
                a_raw.w = 0u;
            } else if (rem == 1u) {
                a_raw.y = 0u;
                a_raw.z = 0u;
                a_raw.w = 0u;
            }
        }

        sum = dot4_h4(
            asfloat16((uint16_t4)a_raw),
            asfloat16((uint16_t4)b0),
            asfloat16((uint16_t4)b1),
            asfloat16((uint16_t4)b2),
            asfloat16((uint16_t4)b3)
        );
    }

    lds0[tid.y][tid.x] = sum;
    GroupMemoryBarrierWithGroupSync();

    if (tid.y < 8u) {
        uint y = tid.y;
        half4 b0 = add_h4(add_h4(lds0[y][tid.x], lds0[y + 32u][tid.x]), add_h4(lds0[y + 16u][tid.x], lds0[y + 48u][tid.x]));
        half4 b1 = add_h4(add_h4(lds0[y + 8u][tid.x], lds0[y + 40u][tid.x]), add_h4(lds0[y + 24u][tid.x], lds0[y + 56u][tid.x]));
        lds1[y][tid.x] = add_h4(b0, b1);
    }
    GroupMemoryBarrierWithGroupSync();

    if (tid.y == 0u && active) {
        half4 q0 = add_h4(lds1[0][tid.x], lds1[4][tid.x]);
        half4 q1 = add_h4(lds1[1][tid.x], lds1[5][tid.x]);
        half4 q2 = add_h4(lds1[2][tid.x], lds1[6][tid.x]);
        half4 q3 = add_h4(lds1[3][tid.x], lds1[7][tid.x]);

        half4 total = add_h4(add_h4(q0, q2), add_h4(q1, q3));

        RWBuffer<uint4> buf_c = ResourceDescriptorHeap[min(load_slot(table_base, C_OFF), NULL_SLOT)];
        uint c_idx = min(((base_c << 3) + col) >> 2, MAX_ELEMENT);
        half4 old_c = (split != 0u) ? asfloat16((uint16_t4)buf_c[c_idx]) : (half4)0;
        buf_c[c_idx] = (uint4)asuint16(add_h4(old_c, total));
    }
}

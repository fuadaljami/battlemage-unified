// CS_ShadowUnifiedClearRaster (0c028454b58543f0)
// Direct [numthreads(16, 16, 1)] replacement: removes wave-arrival atomicrmw
// slab assignment and collapses 14 console-wave barriers down to 1 barrier
// over wave-active reductions (portable across Wave16/32/64).
#include "view_heap_layout.hlsli"

cbuffer UserData : register(b0) { uint4 ud[2]; }
ByteAddressBuffer slots : register(t252, space1);
ByteAddressBuffer shifts : register(t253, space1);

static const uint MAX_BYTE = 2147483584u;
static const uint MAX_ELEM = 134217727u;

groupshared uint g_flags[16];
groupshared float g_max[16];

uint load_slot(uint table_base, uint byte_off) {
    return slots.Load(min(table_base + byte_off, MAX_BYTE));
}

uint load_shift(uint tag) {
    return (tag >> 31) != 0 ? (tag << 4) : shifts.Load(min(min(tag, 2097151u) << 2, MAX_BYTE));
}

uint add_shifted(uint off, uint shift) {
    uint sum = off + shift;
    return sum < shift ? off : sum;
}

ByteAddressBuffer raw_srv(uint tag) {
    uint slot = (tag >> 31) != 0 ? HEAP_VIEW_SLOT : tag;
    return ResourceDescriptorHeap[min(slot, NULL_SLOT)];
}

RWByteAddressBuffer raw_uav(uint tag) {
    return ResourceDescriptorHeap[min(tag, NULL_SLOT)];
}

float legacy_mul(float a, float b) {
    precise float p = a * b;
    return (a == 0.0f || b == 0.0f) ? 0.0f : p;
}

float fmax_sz(float a, float b) {
    uint ua = asuint(a);
    uint ub = asuint(b);
    return ((ua | ub) & 0x7fffffffu) == 0u ? asfloat(ua & ub) : max(a, b);
}

float fmin_sz(float a, float b) {
    uint ua = asuint(a);
    uint ub = asuint(b);
    return ((ua | ub) & 0x7fffffffu) == 0u ? asfloat(ua | ub) : min(a, b);
}

float box_plane(float rz, float pz, float w, float cur_max) {
    precise float t = mad(rz, pz, w - 0.5f);
    precise float d = asfloat(0xbecccccd) + abs(t);
    precise float c = (asuint(d) & 0x7fffffffu) == 0u ? 0.0f : max(0.0f, d);
    precise float s = legacy_mul(asfloat(0x40a00001u), c);
    return fmax_sz(s, cur_max);
}

[numthreads(16, 16, 1)]
void main(uint3 group : SV_GroupID, uint3 tid : SV_GroupThreadID, uint flat : SV_GroupIndex) {
    uint px = (group.x << 4) + tid.x;
    uint py = (group.y << 4) + tid.y;

    uint t0_base = (ud[1].x >> 5) << 2;
    uint t1_base = (ud[1].y >> 5) << 2;

    uint c_tag = load_slot(t1_base, 28u);
    uint c_off = (c_tag >> 31) != 0 ? (c_tag << 4) : 0u;
    uint3 c = raw_srv(c_tag).Load3(min(c_off, MAX_BYTE));

    uint global_idx = (py * c.z << 4) + px;
    if (global_idx < 25u) {
        uint rows_tag = load_slot(t0_base, 244u);
        uint rows_sh = load_shift(rows_tag);
        raw_uav(rows_tag).Store3(min(add_shifted(global_idx << 5, rows_sh), MAX_BYTE), uint3(0u, 1u, 1u));

        uint pairs_tag = load_slot(t1_base, 4u);
        uint pairs_sh = load_shift(pairs_tag);
        RWByteAddressBuffer pairs = raw_uav(pairs_tag);
        uint pbase = global_idx << 3;
        pairs.Store(min(add_shifted(pbase, pairs_sh), MAX_BYTE), 0u);
        pairs.Store(min(add_shifted(pbase + 4u, pairs_sh), MAX_BYTE), 0u);
    }

    if (global_idx < ((c.y + 1023u) >> 10)) {
        uint bins_tag = load_slot(t1_base, 8u);
        uint bins_sh = load_shift(bins_tag);
        RWByteAddressBuffer bins = raw_uav(bins_tag);
        uint bbase = global_idx * 100u;
        [unroll] for (uint k = 0u; k < 100u; k += 4u) {
            bins.Store(min(add_shifted(bbase + k, bins_sh), MAX_BYTE), 0u);
        }
    }

    Texture2D<float4> texA = ResourceDescriptorHeap[min(load_slot(t0_base, 148u), NULL_SLOT)];
    float val_a = texA.Load(int3(px, py, 0)).x;

    uint s_tag = load_slot(t0_base, 40u);
    uint s_off = load_shift(s_tag);
    ByteAddressBuffer s_buf = raw_srv(s_tag);
    uint mask_sw = s_buf.Load(min(s_off + 1324u, MAX_BYTE));

    RWTexture2D<float4> tex_clr = ResourceDescriptorHeap[min(load_slot(t0_base, 252u), NULL_SLOT)];
    tex_clr[uint2(px, py)] = float4(0.0f, 0.0f, 0.0f, 0.0f);

    float mark_v = ((c.x >> 16) & 1u) != 0 ? asfloat(0x000000ffu) : 0.0f;
    RWTexture2D<float4> tex_mark = ResourceDescriptorHeap[min(load_slot(t1_base, 12u), NULL_SLOT)];
    tex_mark[uint2(px, py)] = mark_v.xxxx;

    bool mask_hit = false;
    if (mask_sw != 0x3f800000u) {
        uint p_tag = load_slot(t1_base, 0u);
        uint p_off = load_shift(p_tag);
        float pitch_f = asfloat(raw_srv(p_tag).Load(min(p_off + 68u, MAX_BYTE)));
        uint pidx = (uint)pitch_f * py + px;
        uint m_tag = load_slot(t0_base, 68u);
        uint m_off = load_shift(m_tag);
        uint mword = raw_srv(m_tag).Load(min(add_shifted((pidx >> 5) << 2, m_off), MAX_BYTE));
        mask_hit = (mword & (1u << (pidx & 31u))) != 0u;
    }

    uint sw_tag = load_slot(t0_base, 280u);
    uint sw_off = (sw_tag >> 31) != 0 ? (sw_tag << 4) : 0u;
    uint sw_on = raw_srv(sw_tag).Load(min(sw_off + 228u, MAX_BYTE)) & 1u;

    float out_val = val_a;
    float val_b = 0.0f;
    bool flagged = false;

    if (sw_on != 0u) {
        Texture2D<float4> texB = ResourceDescriptorHeap[min(load_slot(t0_base, 180u), NULL_SLOT)];
        val_b = texB.Load(int3(px, py, 0)).x;
        bool b_ok = (val_b != 0.0f) && (val_b > val_a);
        bool held_clear = false;
        if (b_ok) {
            uint2 wh = s_buf.Load2(min(s_off + 900u, MAX_BYTE));
            uint hx = min(wh.x - 1u, px);
            uint hy = min(wh.y - 1u, py >> 4);
            Texture2D<uint4> tex_held = ResourceDescriptorHeap[min(load_slot(t0_base, 176u), NULL_SLOT)];
            uint held_word = tex_held.Load(int3(hx, hy, 0)).x;
            held_clear = (held_word & (1u << (py & 15u))) == 0u;
        }
        if (b_ok && held_clear) {
            uint p_tag = load_slot(t1_base, 0u);
            uint p_off = load_shift(p_tag);
            ByteAddressBuffer p_buf = raw_srv(p_tag);
            float4 p0 = asfloat(p_buf.Load4(min(p_off + 8u, MAX_BYTE)));
            float4 p1 = asfloat(p_buf.Load4(min(p_off + 24u, MAX_BYTE)));
            float3 p2 = asfloat(p_buf.Load3(min(p_off + 40u, MAX_BYTE)));
            float2 p3 = asfloat(p_buf.Load2(min(p_off + 76u, MAX_BYTE)));

            uint q_tag = load_slot(t1_base, 20u);
            uint q_off = (q_tag >> 31) != 0 ? (q_tag << 4) : 0u;
            ByteAddressBuffer q_buf = raw_srv(q_tag);

            uint r_tag = load_slot(t1_base, 24u);
            uint r_off = (r_tag >> 31) != 0 ? (r_tag << 4) : 0u;
            ByteAddressBuffer r_buf = raw_srv(r_tag);

            float3 q0 = asfloat(q_buf.Load3(min(q_off, MAX_BYTE)));
            float3 q1 = asfloat(q_buf.Load3(min(q_off + 16u, MAX_BYTE)));
            float3 q2 = asfloat(q_buf.Load3(min(q_off + 32u, MAX_BYTE)));
            float3 r11 = asfloat(r_buf.Load3(min(r_off + 176u, MAX_BYTE)));
            uint q113 = q_buf.Load(min(q_off + 452u, MAX_BYTE));
            uint q34 = q_buf.Load(min(q_off + 136u, MAX_BYTE));
            float q35 = asfloat(q_buf.Load(min(q_off + 140u, MAX_BYTE)));

            precise float fx = (float)px * 2.0f;
            precise float fy = (float)py * 2.0f;
            precise float ny = mad(-fy, p3.y, 1.0f);
            precise float nx = mad(fx, p3.x, -1.0f);
            precise float dz = (p0.y + 1.0f) - val_b;
            precise float inv_dz = 1.0f / dz;
            precise float vx = mad(p0.z, nx, mad(p0.w, ny, p1.x));
            precise float vy = mad(p1.y, nx, mad(p1.z, ny, p1.w));
            precise float vz = mad(p2.x, nx, mad(ny, p2.y, p2.z));
            precise float w = legacy_mul(p0.x, inv_dz);

            precise float cx = mad(w, vx, r11.x);
            precise float cy = mad(w, vy, r11.y);
            precise float cz = mad(w, vz, r11.z);

            precise float wx = mad(q2.x, cz, mad(q1.x, cy, legacy_mul(q0.x, cx)));
            precise float wy = mad(q2.y, cz, mad(q1.y, cy, legacy_mul(q0.y, cx)));
            precise float wz = mad(q2.z, cz, mad(q1.z, cy, legacy_mul(q0.z, cx)));

            float3 m0 = asfloat(q_buf.Load3(min(q_off + 144u, MAX_BYTE)));
            float3 m1 = asfloat(q_buf.Load3(min(q_off + 160u, MAX_BYTE)));
            float3 m2 = asfloat(q_buf.Load3(min(q_off + 176u, MAX_BYTE)));
            float3 m3 = asfloat(q_buf.Load3(min(q_off + 192u, MAX_BYTE)));
            float3 o0 = asfloat(q_buf.Load3(min(q_off + 208u, MAX_BYTE)));
            float3 o1 = asfloat(q_buf.Load3(min(q_off + 224u, MAX_BYTE)));
            float3 o2 = asfloat(q_buf.Load3(min(q_off + 240u, MAX_BYTE)));
            float3 o3 = asfloat(q_buf.Load3(min(q_off + 256u, MAX_BYTE)));

            precise float d0 = fmax_sz(abs(mad(m0.x, wx, o0.x)), abs(mad(m0.y, wy, o0.y)));
            if (q113 != 0u) d0 = box_plane(m0.z, wz, o0.z, d0);
            precise float d1 = fmax_sz(abs(mad(m1.x, wx, o1.x)), abs(mad(m1.y, wy, o1.y)));
            if (q113 != 0u) d1 = box_plane(m1.z, wz, o1.z, d1);
            precise float d2 = fmax_sz(abs(mad(m2.x, wx, o2.x)), abs(mad(m2.y, wy, o2.y)));
            if (q113 != 0u) d2 = box_plane(m2.z, wz, o2.z, d2);
            precise float d3 = fmax_sz(abs(mad(m3.x, wx, o3.x)), abs(mad(m3.y, wy, o3.y)));
            if (q113 != 0u) d3 = box_plane(m3.z, wz, o3.z, d3);

            float k_val = 1.0f;
            if (q34 != 0u) {
                float dm = fmin_sz(fmin_sz(d0, d1), d2);
                int choice = (int)q35;
                float dm_clamped = fmin_sz(1.0f, dm);
                float dm_all = fmin_sz(dm_clamped, d3);
                float chosen = (choice == 3) ? dm_clamped : dm_all;
                precise float scaled = mad(chosen, asfloat(0x41855556u), -6.0f);
                k_val = saturate(scaled);
            }

            uint2 doff = s_buf.Load2(min(s_off + 1532u, MAX_BYTE));
            uint dbase = s_buf.Load(min(s_off + 1520u, MAX_BYTE));
            float ux_raw = legacy_mul(asfloat(0x3eaaaaabu), (float)(doff.x + px));
            float uy_raw = legacy_mul(asfloat(0x3eaaaaabu), (float)(doff.y + py));
            precise float ux_f = frac(ux_raw);
            if (ux_f >= 1.0f) ux_f = asfloat(0x3f7fffffu);
            precise float ux_s = (ux_raw >= -ux_raw) ? ux_f : -ux_f;
            precise float uy_f = frac(uy_raw);
            if (uy_f >= 1.0f) uy_f = asfloat(0x3f7fffffu);
            precise float uy_s = (uy_raw >= -uy_raw) ? uy_f : -uy_f;
            int di = (int)mad(9.0f, uy_s, legacy_mul(3.0f, ux_s));
            uint sum_d = dbase + (uint)di;
            uint q9 = (uint)(((uint64_t)954437177u * (uint64_t)sum_d) >> 32) >> 1;
            uint r9 = sum_d - ((q9 << 3) + q9);
            float dither = (r9 != 0u)
                ? legacy_mul(asfloat(0x3dcccccd), (float)((407331666u >> (((r9 << 2) + 28u) & 28u)) & 15u))
                : asfloat(0x3f666666);

            bool take_b = k_val >= dither;
            out_val = take_b ? val_b : val_a;
            flagged = take_b;
        }
    }

    uint lane_count = WaveGetLaneCount();
    uint wave_id = flat / lane_count;
    bool w_flag = WaveActiveAnyTrue(flagged);
    bool w_mask = WaveActiveAnyTrue(mask_hit);
    float w_max = w_flag ? WaveActiveMax(flagged ? val_b : 0.0f) : 0.0f;

    if (WaveIsFirstLane()) {
        g_flags[wave_id] = (w_flag ? 2u : 0u) | (w_mask ? 1u : 0u);
        g_max[wave_id] = w_max;
    }

    GroupMemoryBarrierWithGroupSync();

    if (flat == 0u) {
        uint n_waves = 256u / lane_count;
        uint or_flags = 0u;
        float max_b = 0.0f;
        [loop] for (uint w = 0u; w < n_waves; ++w) {
            uint wf = g_flags[w];
            or_flags |= wf;
            if ((wf & 2u) != 0u) {
                float m = g_max[w];
                if (m > max_b) max_b = m;
            }
        }
        uint mag = (uint)ceil(legacy_mul(65535.0f, max_b)) & 0xffffu;
        uint tile_word = (or_flags << 16) | mag;
        uint elem = min(c.z * group.y + group.x + (c.y << 1), MAX_ELEM);
        RWBuffer<float4> tile_words = ResourceDescriptorHeap[min(load_slot(t0_base, 240u), NULL_SLOT)];
        tile_words[elem] = asfloat(tile_word).xxxx;
    }

    RWTexture2D<float4> tex_out = ResourceDescriptorHeap[min(load_slot(t1_base, 16u), NULL_SLOT)];
    tex_out[uint2(px, py)] = out_val.xxxx;
}

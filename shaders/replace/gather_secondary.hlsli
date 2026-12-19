// Opt-in secondary CS_Gather_Classified compatibility replacement.
// The two variants share the fog loop. Preserve each classified tile index and
// lookup table extent from its own native program.
// Broadcast only read-only constants indexed through b0 and the table at +3232.
#include "view_heap_layout.hlsli"

static uint _152;

static const uint _83[GATHER_LOOKUP_END + 1u] = { 0u, 2u, 1u, 3u, 0u, 0u, 0u, 1056964608u, 0u, 0u, 0u, 1056964608u, 0u, 0u, 0u, 1056964608u, 1056964608u, 1056964608u, 0u, 1056964608u, 0u, 1056964608u, 0u, 1056964608u, 1056964608u, 1056964608u, 1056964608u, 1056964608u, 0u, 0u, 0u, 3212902400u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u, 3214868480u
#if GATHER_LOOKUP_END == 77
    , 3214868480u, 3214868480u
#endif
};

ByteAddressBuffer heap_raw(uint index) { return ResourceDescriptorHeap[index]; }
ByteAddressBuffer view_tables : register(t252, space1);
ByteAddressBuffer view_shifts : register(t253, space1);
cbuffer GuestUserData : register(b0, space0)
{
    uint4 user_data[2] : packoffset(c0);
};

Buffer<float4> heap_view_15(uint index) { return ResourceDescriptorHeap[index]; }
Texture2D<float4> heap_view_19(uint index) { return ResourceDescriptorHeap[index]; }
Texture2D<uint4> heap_view_23(uint index) { return ResourceDescriptorHeap[index]; }
Texture2DArray<float4> heap_view_27(uint index) { return ResourceDescriptorHeap[index]; }
Texture3D<float4> heap_view_31(uint index) { return ResourceDescriptorHeap[index]; }
Texture3D<uint4> heap_view_35(uint index) { return ResourceDescriptorHeap[index]; }
Texture1D<float4> heap_view_39(uint index) { return ResourceDescriptorHeap[index]; }
RWTexture3D<float4> heap_view_43(uint index) { return ResourceDescriptorHeap[index]; }
RWTexture2D<float4> heap_view_47(uint index) { return ResourceDescriptorHeap[index]; }
SamplerState _68 : register(s0, space0);
SamplerState _69 : register(s1, space0);
SamplerState _70 : register(s2, space0);
SamplerState _71 : register(s3, space0);
SamplerState _72 : register(s4, space0);
SamplerState _73 : register(s5, space0);
SamplerComparisonState _74 : register(s6, space0);

static uint3 gl_WorkGroupID;
static uint3 gl_LocalInvocationID;
struct SPIRV_Cross_Input
{
    uint3 gl_WorkGroupID : SV_GroupID;
    uint3 gl_LocalInvocationID : SV_GroupThreadID;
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

void comp_main()
{
    uint4 _96 = user_data[1u];
    uint _104 = _96.y;
    uint _105 = _96.x;
    uint _119 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 3232u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    bool _123 = (_119 >> 31u) != 0u;
    uint _128 = _123 ? (_119 << 4u) : 0u;
    uint _129 = min((_123 ? HEAP_VIEW_SLOT : _119), NULL_SLOT);
    uint _136 = min((_128 + 432u), 2147483584u) >> 2u;
    float2 _145 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_136 << 2u)));
    uint _159 = asuint(asfloat(uint4(_152, _152, _152, heap_raw(_129).Load<uint>(((min((_128 + 2400u), 2147483584u) >> 2u) + 3u) * 4 + 0))).w);
    uint _163 = min((_128 + 2416u), 2147483584u) >> 2u;
    float2 _170 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_163 << 2u)));
    uint _184 = asuint(asfloat(view_tables.Load<uint>((min((((_104 + 64u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    bool _186 = (_184 >> 31u) != 0u;
    uint _189 = min((_186 ? HEAP_VIEW_SLOT : _184), NULL_SLOT);
    uint _200 = _186 ? (_184 << 4u) : asuint(asfloat(view_shifts.Load<uint>((min((min(_184, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    uint _201 = 40u + _200;
    uint _210 = 44u + _200;
    uint _219 = 48u + _200;
    uint _228 = 52u + _200;
    float _236 = asfloat(heap_raw(_189).Load<uint>((min(((_228 < _200) ? 52u : _228), 2147483584u) >> 2u) * 4 + 0));
    uint _238 = 68u + _200;
    uint _247 = 72u + _200;
    uint _265 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 288u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    bool _267 = (_265 >> 31u) != 0u;
    uint _270 = min((_267 ? HEAP_VIEW_SLOT : _265), NULL_SLOT);
    uint _280 = _267 ? (_265 << 4u) : asuint(asfloat(view_shifts.Load<uint>((min((min(_265, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    uint _281 = 900u + _280;
    uint _291 = 904u + _280;
    uint _301 = 16u + _200;
    uint _310 = 20u + _200;
    uint _319 = 24u + _200;
    uint _328 = 28u + _200;
    uint _337 = 32u + _200;
    uint _346 = 36u + _200;
    uint _358 = asuint(asfloat(heap_raw(_270).Load<uint>((min(((_281 < _280) ? 900u : _281), 2147483584u) >> 2u) * 4 + 0))) + 4294967295u;
    uint _361 = asuint(asfloat(heap_raw(_270).Load<uint>((min(((_291 < _280) ? 904u : _291), 2147483584u) >> 2u) * 4 + 0))) + 4294967295u;
    uint _379 = asuint(heap_view_15(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 32u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT)).Load(min((((asuint(_170.x) * asuint(_170.y)) * GATHER_TILE_STRIDE) + (gl_WorkGroupID.x + _96.w)), 134217727u)).x);
    uint _388 = (((_379 >> 8u) & 255u) << 2u) + gl_LocalInvocationID.y;
    uint _389 = ((_379 << 3u) & 2040u) + gl_LocalInvocationID.x;
    uint _390 = _388 << 1u;
    uint _401 = min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 160u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT);
    float4 _405 = heap_view_19(_401).Load(int3(uint2(_389, _388), 0u));
    float _408 = _405.y;
    uint _409 = asuint(_408);
    uint _410 = _389 << 1u;
    uint _424 = uint((2863311531ull * uint64_t(_389)) >> 32ull) >> 1u;
    uint _425 = uint((2863311531ull * uint64_t(_388)) >> 32ull) >> 1u;
    uint _427 = (_424 << 1u) + _424;
    uint _429 = (_425 << 1u) + _425;
    uint _430 = 1u + _427;
    float4 _431 = heap_view_19(_401).Load(int3(uint2(_427, _429), 0u));
    float _433 = _431.y;
    uint _435 = 2u + _427;
    uint _436 = 1u + _429;
    uint _437 = 2u + _429;
    float4 _438 = heap_view_19(_401).Load(int3(uint2(_430, _429), 0u));
    float _440 = _438.y;
    uint _441 = asuint(_440);
    float4 _442 = heap_view_19(_401).Load(int3(uint2(_435, _429), 0u));
    float _444 = _442.y;
    uint _445 = asuint(_444);
    float4 _446 = heap_view_19(_401).Load(int3(uint2(_427, _436), 0u));
    float _448 = _446.y;
    uint _449 = asuint(_448);
    float4 _450 = heap_view_19(_401).Load(int3(uint2(_430, _436), 0u));
    float _452 = _450.y;
    uint _453 = asuint(_452);
    uint _454 = uint(_405.x);
    bool _456 = 2u == _454;
    bool _457 = 3u == _454;
    uint _461 = (_457 || _456) ? (1u | _390) : _390;
    float4 _462 = heap_view_19(_401).Load(int3(uint2(_427, _437), 0u));
    float _464 = _462.y;
    uint _465 = asuint(_464);
    float4 _466 = heap_view_19(_401).Load(int3(uint2(_435, _436), 0u));
    float _468 = _466.y;
    uint _469 = asuint(_468);
    float4 _470 = heap_view_19(_401).Load(int3(uint2(_430, _437), 0u));
    float _472 = _470.y;
    uint _473 = asuint(_472);
    uint _474 = _457 ? _410 : ((_456 || (1u == _454)) ? (1u | _410) : _410);
    float4 _476 = heap_view_19(_401).Load(int3(uint2(_435, _437), 0u));
    float _478 = _476.y;
    uint _479 = asuint(_478);
    float _485 = ((asuint(_433) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _433);
    uint _486 = asuint(_485);
    precise float _488 = 0.5f + float(_461);
    float _496 = (((_486 | _441) & 2147483647u) == 0u) ? asfloat(_486 & _441) : max(_485, _440);
    uint _498 = asuint(_496);
    float _504 = (((_498 | _445) & 2147483647u) == 0u) ? asfloat(_498 & _445) : max(_496, _444);
    uint _505 = asuint(_504);
    precise float _506 = 0.5f + float(_474);
    precise float _507 = _145.y * _488;
    float _514 = (((_505 | _449) & 2147483647u) == 0u) ? asfloat(_505 & _449) : max(_504, _448);
    uint _516 = asuint(_514);
    float _522 = (((_516 | _453) & 2147483647u) == 0u) ? asfloat(_516 & _453) : max(_514, _452);
    uint _523 = asuint(_522);
    precise float _524 = _145.x * _506;
    precise float _525 = asfloat(heap_raw(_189).Load<uint>((min(((_247 < _200) ? 72u : _247), 2147483584u) >> 2u) * 4 + 0)) * _507;
    precise float _526 = asfloat(heap_raw(_189).Load<uint>((min(((_238 < _200) ? 68u : _238), 2147483584u) >> 2u) * 4 + 0)) * _524;
    uint _527 = uint(_525);
    float _528 = mad(_524, 2.0f, -1.0f);
    uint _531 = uint(_526);
    uint _532 = _527 >> 4u;
    float _562 = (((_523 | _469) & 2147483647u) == 0u) ? asfloat(_523 & _469) : max(_522, _468);
    uint _564 = asuint(_562);
    float _570 = (((_564 | _465) & 2147483647u) == 0u) ? asfloat(_564 & _465) : max(_562, _464);
    uint _571 = asuint(_570);
    float _572 = mad(_507, -2.0f, 1.0f);
    float _581 = (((_571 | _473) & 2147483647u) == 0u) ? asfloat(_571 & _473) : max(_570, _472);
    uint _583 = asuint(_581);
    bool _594 = _408 == ((((_583 | _479) & 2147483647u) == 0u) ? asfloat(_583 & _479) : max(_581, _478));
    float _595 = mad(asfloat(heap_raw(_189).Load<uint>((min(((_301 < _200) ? 16u : _301), 2147483584u) >> 2u) * 4 + 0)), _528, mad(_572, asfloat(heap_raw(_189).Load<uint>((min(((_310 < _200) ? 20u : _310), 2147483584u) >> 2u) * 4 + 0)), asfloat(heap_raw(_189).Load<uint>((min(((_319 < _200) ? 24u : _319), 2147483584u) >> 2u) * 4 + 0))));
    float _596 = mad(asfloat(heap_raw(_189).Load<uint>((min(((_328 < _200) ? 28u : _328), 2147483584u) >> 2u) * 4 + 0)), _528, mad(_572, asfloat(heap_raw(_189).Load<uint>((min(((_337 < _200) ? 32u : _337), 2147483584u) >> 2u) * 4 + 0)), asfloat(heap_raw(_189).Load<uint>((min(((_346 < _200) ? 36u : _346), 2147483584u) >> 2u) * 4 + 0))));
    float _597 = mad(asfloat(heap_raw(_189).Load<uint>((min(((_201 < _200) ? 40u : _201), 2147483584u) >> 2u) * 4 + 0)), _528, mad(_572, asfloat(heap_raw(_189).Load<uint>((min(((_210 < _200) ? 44u : _210), 2147483584u) >> 2u) * 4 + 0)), asfloat(heap_raw(_189).Load<uint>((min(((_219 < _200) ? 48u : _219), 2147483584u) >> 2u) * 4 + 0))));
    uint _678;
    if (0u != (heap_view_23(min(asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2272u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT)).Load(int3(uint2((_358 < _531) ? _358 : _531, (_361 < _532) ? _361 : _532), 0u)).x & (1u << (15u & _527))))
    {
        float4 _617 = heap_view_19(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 128u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT)).GatherRed(_68, float2(_524, _507));
        float _618 = _617.x;
        float _620 = _617.y;
        float _622 = _617.z;
        float _624 = _617.w;
        uint _627 = asuint(_618) | asuint(_620);
        float _631 = ((_627 & 2147483647u) == 0u) ? asfloat(_627) : min(_618, _620);
        uint _634 = asuint(_631) | asuint(_622);
        float _638 = ((_634 & 2147483647u) == 0u) ? asfloat(_634) : min(_631, _622);
        uint _641 = asuint(_638) | asuint(_624);
        float _645 = ((_641 & 2147483647u) == 0u) ? asfloat(_641) : min(_638, _624);
        uint _8812;
        if (0.0f < _645)
        {
            uint _647 = 8u + _200;
            float _654 = asfloat(heap_raw(_189).Load<uint>((min(((_647 < _200) ? 8u : _647), 2147483584u) >> 2u) * 4 + 0));
            uint _655 = 12u + _200;
            precise float _664 = asfloat(heap_raw(_189).Load<uint>((min(((_655 < _200) ? 12u : _655), 2147483584u) >> 2u) * 4 + 0)) + 1.0f;
            precise float _665 = _664 - _645;
            precise float _666 = 1.0f / _665;
            precise float _667 = _654 * _666;
            float _671 = ((_654 == 0.0f) || (_666 == 0.0f)) ? 0.0f : _667;
            _8812 = asuint(((asuint(_671) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _671));
        }
        else
        {
            _8812 = 0u;
        }
        _678 = _8812;
    }
    else
    {
        _678 = 0u;
    }
    precise float _679 = _596 * _596;
    float _681 = mad(_597, _597, mad(_595, _595, _679));
    precise float _682 = 4.0f * _681;
    uint _694 = asuint(asfloat(view_tables.Load<uint>((min((((_104 + 640u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    bool _696 = (_694 >> 31u) != 0u;
    uint _699 = _696 ? (_694 << 4u) : 0u;
    uint _700 = min((_696 ? HEAP_VIEW_SLOT : _694), NULL_SLOT);
    uint _705 = min((_699 + 192u), 2147483584u) >> 2u;
    float3 _716 = asfloat(heap_raw(_700).Load3(_705 << 2u));
    float _717 = _716.x;
    float _718 = _716.y;
    float _719 = _716.z;
    uint _729 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 256u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    bool _731 = (_729 >> 31u) != 0u;
    uint _734 = min((_731 ? HEAP_VIEW_SLOT : _729), NULL_SLOT);
    uint _744 = _731 ? (_729 << 4u) : asuint(asfloat(view_shifts.Load<uint>((min((min(_729, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    uint _745 = 600u + _744;
    float _753 = asfloat(heap_raw(_734).Load<uint>((min(((_745 < _744) ? 600u : _745), 2147483584u) >> 2u) * 4 + 0));
    uint _754 = 604u + _744;
    float _762 = asfloat(heap_raw(_734).Load<uint>((min(((_754 < _744) ? 604u : _754), 2147483584u) >> 2u) * 4 + 0));
    uint _766 = min((_128 + 992u), 2147483584u) >> 2u;
    float3 _776 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_766 << 2u)));
    float _777 = _776.x;
    float _779 = _776.z;
    uint _783 = min((_128 + 2320u), 2147483584u) >> 2u;
    float4 _794 = asfloat(uint4(_152, heap_raw(_129).Load<uint>((_783 + 1u) * 4 + 0), heap_raw(_129).Load<uint>((_783 + 2u) * 4 + 0), heap_raw(_129).Load<uint>((_783 + 3u) * 4 + 0)));
    uint _796 = asuint(_794.y);
    float _797 = _794.z;
    float _798 = _794.w;
    precise float _799 = 0.0f - _717;
    precise float _800 = (-0.0f) - _718;
    precise float _802 = _800 - _762;
    precise float _803 = (-0.0f) - _717;
    precise float _804 = _803 - _753;
    precise float _805 = (-0.0f) - _719;
    precise float _806 = _797 + _805;
    precise float _807 = _776.y + _797;
    precise float _808 = _802 * _802;
    precise float _809 = _804 * _804;
    precise float _810 = _806 * _806;
    precise float _811 = _802 * _596;
    bool _813 = _596 == 0.0f;
    precise float _816 = _807 * _807;
    precise float _817 = 0.0f - _718;
    precise float _818 = _808 + _809;
    precise float _819 = 0.0f - _719;
    precise float _821 = _810 + _818;
    precise float _823 = mad(_806, _597, mad(_804, _595, ((_802 == 0.0f) || _813) ? 0.0f : _811)) * 2.0f;
    precise float _824 = _821 - _816;
    precise float _825 = _824 * _682;
    bool _827 = _682 == 0.0f;
    precise float _830 = (-0.0f) - (((_824 == 0.0f) || _827) ? 0.0f : _825);
    float _831 = mad(_823, _823, _830);
    bool _833 = !(0.0f == _681);
    bool _834 = (0.0f > _831) ? false : _833;
    float _836 = sqrt(_831);
    precise float _837 = _681 + _681;
    precise float _839 = 1.0f / (_834 ? _837 : (-1.0f));
    precise float _840 = (-0.0f) - _823;
    precise float _841 = _840 - _836;
    precise float _842 = _836 - _823;
    precise float _843 = _841 * _839;
    bool _845 = _839 == 0.0f;
    float _848 = _834 ? (((_841 == 0.0f) || _845) ? 0.0f : _843) : (-1.0f);
    uint _849 = asuint(_848);
    precise float _850 = _842 * _839;
    float _854 = _834 ? (((_842 == 0.0f) || _845) ? 0.0f : _850) : (-1.0f);
    uint _855 = asuint(_854);
    precise float _856 = 0.001000000047497451305389404296875f * _819;
    precise float _858 = 0.001000000047497451305389404296875f * _799;
    precise float _859 = 0.001000000047497451305389404296875f * _817;
    uint _869 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 3168u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    bool _871 = (_869 >> 31u) != 0u;
    uint _874 = _871 ? (_869 << 4u) : 0u;
    uint _875 = min((_871 ? HEAP_VIEW_SLOT : _869), NULL_SLOT);
    uint _879 = min((_874 + 32u), 2147483584u) >> 2u;
    float4 _892 = asfloat(heap_raw(_875).Load4(_879 << 2u));
    float _893 = _892.x;
    precise float _897 = _856 - _892.w;
    precise float _898 = _858 - _892.y;
    precise float _899 = _859 - _892.z;
    precise float _900 = _893 + _897;
    precise float _901 = _898 * _898;
    precise float _902 = _899 * _899;
    precise float _903 = _899 * _596;
    precise float _907 = _900 * _900;
    precise float _908 = _902 + _901;
    precise float _909 = _893 * _893;
    precise float _911 = _907 + _908;
    precise float _913 = mad(_900, _597, mad(_898, _595, ((_899 == 0.0f) || _813) ? 0.0f : _903)) * 2.0f;
    precise float _914 = _911 - _909;
    precise float _915 = _914 * _682;
    float _918 = ((_914 == 0.0f) || _827) ? 0.0f : _915;
    precise float _919 = (-0.0f) - _918;
    float _920 = mad(_913, _913, _919);
    bool _922 = (0.0f > _920) ? false : _833;
    float _923 = sqrt(_920);
    precise float _926 = 1.0f / (_922 ? _837 : (-1000.0f));
    precise float _927 = (-0.0f) - _913;
    precise float _928 = _927 - _923;
    precise float _929 = _923 - _913;
    precise float _930 = _929 * _926;
    bool _932 = _926 == 0.0f;
    float _934 = ((_929 == 0.0f) || _932) ? 0.0f : _930;
    float _935 = _922 ? _934 : _918;
    precise float _937 = _928 * _926;
    precise float _941 = 1000.0f * _934;
    float _943 = _922 ? _941 : (-1000.0f);
    precise float _945 = 1000.0f * (((_928 == 0.0f) || _932) ? 0.0f : _937);
    float _946 = _922 ? _945 : (-1000.0f);
    uint _947 = asuint(_946);
    bool _951 = (0.0f < _943) ? (!(0.0f < _946)) : true;
    uint _980;
    uint _981;
    if (_951)
    {
        _980 = asuint(_935);
        _981 = _947;
    }
    else
    {
        uint _953 = 56u + _200;
        bool _962 = asfloat(heap_raw(_189).Load<uint>((min(((_953 < _200) ? 56u : _953), 2147483584u) >> 2u) * 4 + 0)) < _408;
        uint _964 = _409 | _947;
        float _968 = ((_964 & 2147483647u) == 0u) ? asfloat(_964) : min(_408, _946);
        uint _971 = asuint(_968) | asuint(_943);
        _980 = asuint(_962 ? (((_971 & 2147483647u) == 0u) ? asfloat(_971) : min(_968, _943)) : _935);
        _981 = uint(!_962);
    }
    bool _983 = 0u != (_951 ? 1u : _981);
    float _990 = (((_849 | _855) & 2147483647u) == 0u) ? asfloat(_849 & _855) : max(_848, _854);
    uint _995 = _409 | asuint(_990);
    uint _1003 = _983 ? (((0.0f < _848) ? _983 : (0.0f < _854)) ? asuint(((_995 & 2147483647u) == 0u) ? asfloat(_995) : min(_408, _990)) : 0u) : _980;
    uint _1026 = min((_128 + 2048u), 2147483584u) >> 2u;
    float4 _1034 = asfloat(uint4(_152, _152, heap_raw(_129).Load<uint>((_1026 + 2u) * 4 + 0), heap_raw(_129).Load<uint>((_1026 + 3u) * 4 + 0)));
    float _1035 = _1034.z;
    float _1037 = _1034.w;
    uint _1054 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 3200u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
    bool _1056 = (_1054 >> 31u) != 0u;
    uint _1059 = _1056 ? (_1054 << 4u) : 0u;
    uint _1060 = min((_1056 ? HEAP_VIEW_SLOT : _1054), NULL_SLOT);
    uint _1063 = min(_1059, 2147483584u) >> 2u;
    float4 _1071 = asfloat(uint4(_152, _152, heap_raw(_1060).Load<uint>((_1063 + 2u) * 4 + 0), heap_raw(_1060).Load<uint>((_1063 + 3u) * 4 + 0)));
    float _1072 = _1071.z;
    float _1073 = _1071.w;
    uint _1076 = asuint(_1035) | _1003;
    float _1080 = ((_1076 & 2147483647u) == 0u) ? asfloat(_1076) : min(_1035, asfloat(_1003));
    uint _1081 = asuint(_1080);
    precise float _1082 = _1072 * _524;
    bool _1084 = _524 == 0.0f;
    precise float _1087 = _1073 * _507;
    bool _1089 = _507 == 0.0f;
    uint _1092 = uint(((_1072 == 0.0f) || _1084) ? 0.0f : _1082);
    uint _1093 = uint(((_1073 == 0.0f) || _1089) ? 0.0f : _1087);
    uint _1094 = uint(int(asfloat(heap_raw(_129).Load<uint>((min((_128 + 1200u), 2147483584u) >> 2u) * 4 + 0))));
    float4 _1107 = heap_view_19(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 192u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT)).Load(int3(uint2(_1092, _1093), 0u));
    float _1109 = _1107.x;
    uint _1121 = ((uint((uint64_t(_1094) | (uint64_t(uint(int(_1094) >> int(31u))) << 32ull)) << 2ull) + GATHER_LOOKUP_ADDRESS) - GATHER_LOOKUP_ADDRESS) >> 2u;
    uint _1133 = (_159 >> 9u) & 1u;
    precise float _1135 = 0.25f * float(int(_83[(_1121 > GATHER_LOOKUP_END) ? GATHER_LOOKUP_END : _1121]));
    precise float _1137 = _1135 + heap_view_27(min(asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2400u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT)).Load(int4(uint3(63u & _474, 63u & _461, 0u), 0u)).x;
    float _1138 = frac(_1137);
    float _1140 = (_1138 >= 1.0f) ? 0.999999940395355224609375f : _1138;
    uint _1161;
    uint _1162;
    if ((_159 & 512u) == 0u)
    {
        _1161 = 4294967295u;
        _1162 = _1133;
    }
    else
    {
        uint _1157 = asuint(heap_view_19(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 256u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT)).Load(int3(uint2(_389, _388), 0u)).x);
        _1161 = _1157;
        _1162 = _1133 & uint(4294967295u != _1157);
    }
    float _1163 = asfloat(_678);
    bool _1164 = _1163 <= _1080;
    uint _1168 = min((_128 + 1040u), 2147483584u) >> 2u;
    float4 _1176 = asfloat(uint4(_152, _152, heap_raw(_129).Load<uint>((_1168 + 2u) * 4 + 0), heap_raw(_129).Load<uint>((_1168 + 3u) * 4 + 0)));
    float _1177 = _1176.z;
    float _1178 = _1176.w;
    bool _1179 = _1177 < 1.0f;
    uint _7255;
    uint _7256;
    uint _7257;
    uint _7258;
    uint _7259;
    uint _7260;
    uint _7261;
    uint _7262;
    uint _7263;
    uint _7264;
    uint _7265;
    uint _7266;
    uint _7267;
    uint _7268;
    uint _7269;
    uint _7270;
    uint _7271;
    uint _7272;
    uint _7273;
    uint _7274;
    uint _7275;
    bool _8601;
    if (_1179 ? (!_1164) : true)
    {
        _7255 = 0u;
        _7256 = 0u;
        _7257 = 0u;
        _7258 = 0u;
        _7259 = 0u;
        _7260 = 0u;
        _7261 = _678;
        _7262 = 0u;
        _7263 = 0u;
        _7264 = 0u;
        _7265 = 0u;
        _7266 = 1065353216u;
        _7267 = 1065353216u;
        _7268 = 1065353216u;
        _7269 = 0u;
        _7270 = 1065353216u;
        _7271 = 1065353216u;
        _7272 = 1065353216u;
        _7273 = _678;
        _7274 = 0u;
        _7275 = 0u;
        _8601 = true;
    }
    else
    {
        float _1182 = rsqrt(_681);
        precise float _1183 = _1182 * _596;
        bool _1184 = _1182 == 0.0f;
        float _1186 = (_1184 || _813) ? 0.0f : _1183;
        precise float _1187 = _1182 * _595;
        float _1190 = (_1184 || (_595 == 0.0f)) ? 0.0f : _1187;
        precise float _1191 = _1182 * _597;
        float _1194 = (_1184 || (_597 == 0.0f)) ? 0.0f : _1191;
        uint _1198 = min((_128 + 1168u), 2147483584u) >> 2u;
        float3 _1208 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_1198 << 2u)));
        float _1209 = _1208.x;
        float _1210 = _1208.y;
        float _1211 = _1208.z;
        uint _1215 = min((_128 + 1136u), 2147483584u) >> 2u;
        float2 _1222 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_1215 << 2u)));
        float4 _1240 = heap_view_19(min(asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1728u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT)).Load(int3(uint2(_1092, _1093), 0u));
        float _1242 = _1240.y;
        uint _1247 = min((_128 + 2448u), 2147483584u) >> 2u;
        float3 _1257 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_1247 << 2u)));
        float _1258 = _1257.x;
        float _1259 = _1257.y;
        float _1260 = _1257.z;
        uint _1263 = min((_1059 + 16u), 2147483584u) >> 2u;
        float2 _1270 = asfloat(heap_raw(_1060).Load2(_1263 << 2u));
        float _1271 = _1270.x;
        float _1272 = _1270.y;
        precise float _1274 = _1210 * _1186;
        bool _1275 = _1210 == 0.0f;
        bool _1276 = _1186 == 0.0f;
        float _1280 = mad(_1211, _1194, mad(_1209, _1190, (_1275 || _1276) ? 0.0f : _1274));
        float _1282 = min(_1280, -1.0f);
        float _1293 = asfloat(((asuint(_1280) & 2147483647u) > 2139095040u) ? asuint(min(_1282, 1.0f)) : asuint(max(_1282, min(max(_1280, -1.0f), 1.0f))));
        float _1294 = abs(_1293);
        precise float _1298 = 1.0f - _1294;
        precise float _1301 = _1293 + _1293;
        float _1304 = sqrt(_1298);
        float _1305 = mad(_1293, _1293, 1.0f);
        bool _1306 = _1179 && _1164;
        bool _1307 = (0.0f < _1293) && _1306;
        float _1311 = mad(_1294, mad(_1294, mad(_1294, -0.0187292993068695068359375f, 0.074261002242565155029296875f), -0.212114393711090087890625f), 1.570728778839111328125f);
        precise float _1313 = _1304 * _1311;
        uint _1314 = asuint(_1313);
        precise float _1315 = (-0.0f) - _1304;
        uint _1318 = asuint(mad(_1315, _1311, 3.1415927410125732421875f));
        uint _1324 = min((_128 + 2560u), 2147483584u) >> 2u;
        float4 _1337 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_1324 << 2u)));
        float _1338 = _1337.x;
        float _1339 = _1337.y;
        float _1340 = _1337.z;
        float _1341 = _1337.w;
        float4 _1350 = asfloat(uint4(_152, _152, _152, heap_raw(_875).Load<uint>(((min((_874 + 96u), 2147483584u) >> 2u) + 3u) * 4 + 0)));
        float _1351 = _1350.w;
        precise float _1353 = 2.86478900909423828125f * asfloat(((!(_1294 >= 0.0f)) && _1306) ? _1318 : _1314);
        uint _1366 = min(asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1088u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT);
        float4 _1372 = heap_view_19(_1366).SampleLevel(_68, float2(asfloat(_1307 ? 1054867456u : 1058013184u), clamp(_1353, 0.0f, 1.0f)), 0.0f);
        float _1374 = _1372.x;
        float _1375 = _1372.y;
        float _1376 = _1372.z;
        precise float _1377 = _1338 * _1338;
        precise float _1378 = _1351 * _1351;
        precise float _1379 = 1.0f + _1377;
        precise float _1380 = 1.0f + _1378;
        precise float _1381 = 1.0f - _1378;
        precise float _1382 = 1.0f - _1377;
        precise float _1383 = (-0.0f) - _1301;
        precise float _1386 = 2.0f + _1378;
        precise float _1387 = 0.119366206228733062744140625f * _1381;
        precise float _1394 = 0.0596831031143665313720703125f * _1305;
        precise float _1398 = (-0.52359879016876220703125f) + asfloat(((!((-0.0f) >= _1293)) && _1306) ? _1318 : _1314);
        precise float _1400 = 1.5f * log2(mad(_1383, _1338, _1379));
        precise float _1402 = 1.0f / _1386;
        precise float _1403 = 1.5f * log2(mad(_1383, _1351, _1380));
        precise float _1406 = _1387 * _1402;
        float _1410 = ((_1387 == 0.0f) || (_1402 == 0.0f)) ? 0.0f : _1406;
        precise float _1411 = 1.0f / exp2(_1400);
        precise float _1412 = _1410 * _1305;
        float _1415 = ((_1410 == 0.0f) || (_1305 == 0.0f)) ? 0.0f : _1412;
        precise float _1416 = 1.0f / exp2(_1403);
        float _1418 = min(_1242, _236);
        precise float _1435 = _1382 * _1411;
        precise float _1440 = asfloat(((((asuint(_1242) & 2147483647u) > 2139095040u) || ((asuint(_236) & 2147483647u) > 2139095040u)) || ((asuint(_1272) & 2147483647u) > 2139095040u)) ? asuint(min(_1418, _1272)) : asuint(max(_1418, min(max(_1242, _236), _1272)))) - _1271;
        precise float _1441 = 0.079577468335628509521484375f * (((_1382 == 0.0f) || (_1411 == 0.0f)) ? 0.0f : _1435);
        precise float _1443 = _1415 * _1416;
        float _1447 = ((_1415 == 0.0f) || (_1416 == 0.0f)) ? 0.0f : _1443;
        precise float _1448 = 1.90985929965972900390625f * _1398;
        float _1450 = clamp(_1448, 0.0f, 1.0f);
        precise float _1451 = 1.0f / _1440;
        precise float _1452 = _1339 * _1441;
        float _1456 = ((_1339 == 0.0f) || (_1441 == 0.0f)) ? 0.0f : _1452;
        float _1457 = asfloat(_1307 ? asuint(_1222.x) : asuint(_1222.y));
        precise float _1458 = _1457 * _1374;
        bool _1459 = _1457 == 0.0f;
        float _1462 = (_1459 || (_1374 == 0.0f)) ? 0.0f : _1458;
        precise float _1463 = _1457 * _1375;
        float _1466 = (_1459 || (_1375 == 0.0f)) ? 0.0f : _1463;
        precise float _1467 = _1457 * _1376;
        float _1470 = (_1459 || (_1376 == 0.0f)) ? 0.0f : _1467;
        uint _1480;
        uint _1482;
        uint _1484;
        uint _1486;
        uint _1488;
        uint _1490;
        uint _1492;
        uint _1494;
        uint _1496;
        uint _1507;
        uint _1509;
        uint _1511;
        uint _1525;
        uint _1527;
        uint _1498;
        uint _1500;
        uint _1502;
        uint _1504;
        uint _1514;
        uint _1516;
        uint _1518;
        uint _1520;
        uint _1522;
        bool _8603;
        uint _8621;
        uint _8623;
        uint _8625;
        uint _8627;
        uint _8629;
        uint _8631;
        uint _8633;
        uint _8635;
        uint _8637;
        uint _8639;
        uint _8641;
        uint _8643;
        uint _8645;
        uint _8647;
        uint _8649;
        uint _8651;
        uint _8653;
        uint _8655;
        uint _8657;
        uint _1477 = 0u;
        uint _1479 = 0u;
        uint _1481 = 0u;
        uint _1483 = 0u;
        uint _1485 = 0u;
        uint _1487 = 0u;
        uint _1489 = 0u;
        uint _1491 = 0u;
        uint _1493 = 0u;
        uint _1495 = _678;
        uint _1497 = 0u;
        uint _1499 = 0u;
        uint _1501 = 0u;
        uint _1503 = 0u;
        uint _1505 = 1065353216u;
        uint _1508 = 1065353216u;
        uint _1510 = 1065353216u;
        uint _1512 = _678;
        uint _1513 = 0u;
        uint _1515 = 1065353216u;
        uint _1517 = 1065353216u;
        uint _1519 = 1065353216u;
        uint _1521 = _796;
        uint _1523 = 1036831949u;
        uint _1526 = 0u;
        float _1528;
        float _1549;
        uint _1550;
        float _1551;
        float _1558;
        float _1559;
        float _1560;
        float _1561;
        precise float _1562;
        bool _1563;
        uint _1564;
        precise float _1572;
        bool _1573;
        uint _1574;
        float _1575;
        uint _1576;
        float _1577;
        float _1581;
        float _1588;
        bool _1589;
        uint _ht_630__105_2784 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2784u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_1280 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1280u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_2560 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2560u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_2944 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2944u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_2656 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2656u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_768 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 768u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_800 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 800u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_1856 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1856u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_160 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 160u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_1376 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1376u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__104_608 = asuint(asfloat(view_tables.Load<uint>((min((((_104 + 608u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_2048 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2048u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__104_0 = asuint(asfloat(view_tables.Load<uint>((min(((_104 >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_1600 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1600u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_1344 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1344u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_640 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 640u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_2144 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2144u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_192 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 192u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_992 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 992u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_1152 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1152u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_2848 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2848u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_352 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 352u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_2528 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2528u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_2112 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 2112u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_1120 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1120u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__105_1696 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 1696u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__104_384 = asuint(asfloat(view_tables.Load<uint>((min((((_104 + 384u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _ht_630__104_352 = asuint(asfloat(view_tables.Load<uint>((min((((_104 + 352u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _hs_630__104_0 = ((_ht_630__104_0 >> 31u) != 0u) ? (_ht_630__104_0 << 4u) : asuint(asfloat(view_shifts.Load<uint>((min((min(_ht_630__104_0, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _hs_630__105_192 = ((_ht_630__105_192 >> 31u) != 0u) ? (_ht_630__105_192 << 4u) : asuint(asfloat(view_shifts.Load<uint>((min((min(_ht_630__105_192, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        uint _hs_630__105_352 = ((_ht_630__105_352 >> 31u) != 0u) ? (_ht_630__105_352 << 4u) : asuint(asfloat(view_shifts.Load<uint>((min((min(_ht_630__105_352, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
        for (;;)
        {
            _1528 = asfloat(_1512);
            precise float _1529 = _1080 - _1528;
            uint _1530 = asuint(_1529);
            precise float _1531 = 0.0500000007450580596923828125f + _893;
            float _1541 = (((1008981770u | _1530) & 2147483647u) == 0u) ? asfloat(1008981770u & _1530) : max(0.00999999977648258209228515625f, _1529);
            uint _1545 = _1523 | asuint(_1541);
            _1549 = ((_1545 & 2147483647u) == 0u) ? asfloat(_1545) : min(asfloat(_1523), _1541);
            _1550 = asuint(_1549);
            _1551 = mad(_1549, _1140, _1528);
            uint _1554 = asuint(_1551) | _1081;
            _1558 = ((_1554 & 2147483647u) == 0u) ? asfloat(_1554) : min(_1551, _1080);
            _1559 = mad(_1558, _596, _817);
            _1560 = mad(_1558, _595, _799);
            _1561 = mad(_1558, _597, _819);
            _1562 = 0.001000000047497451305389404296875f * _1559;
            _1563 = _1559 == 0.0f;
            _1564 = asuint(_1562);
            precise float _1565 = _797 + _1561;
            precise float _1566 = _1562 * _1562;
            precise float _1567 = _1559 - _762;
            precise float _1568 = _1560 - _753;
            precise float _1569 = _1567 * _1567;
            _1572 = 0.001000000047497451305389404296875f * _1560;
            _1573 = _1560 == 0.0f;
            _1574 = asuint(_1572);
            _1575 = mad(0.001000000047497451305389404296875f, _1561, _893);
            _1576 = asuint(_1575);
            _1577 = sqrt(mad(_1565, _1565, mad(_1568, _1568, _1569)));
            precise float _1580 = _1577 - _797;
            _1581 = sqrt(mad(_1575, _1575, mad(_1572, _1572, _1566)));
            precise float _1582 = _1580 - _777;
            precise float _1583 = _1582 * _779;
            _1588 = clamp(((_1582 == 0.0f) || (_779 == 0.0f)) ? 0.0f : _1583, 0.0f, 1.0f);
            _1589 = _1531 >= _1581;
            uint _1646;
            uint _1647;
            uint _1648;
            if (_1589)
            {
                precise float _1590 = _1581 - _893;
                precise float _1592 = 1.0f / _1581;
                precise float _1593 = _1572 * _1592;
                bool _1595 = _1592 == 0.0f;
                float _1597 = ((_1572 == 0.0f) || _1595) ? 0.0f : _1593;
                precise float _1598 = _1562 * _1592;
                float _1601 = ((_1562 == 0.0f) || _1595) ? 0.0f : _1598;
                precise float _1602 = _1575 * _1592;
                float _1605 = ((_1575 == 0.0f) || _1595) ? 0.0f : _1602;
                precise float _1613 = asfloat(heap_raw(_875).Load<uint>((min((_874 + 80u), 2147483584u) >> 2u) * 4 + 0)) - _893;
                float _1615 = min(_1590, 0.0500000007450580596923828125f);
                precise float _1629 = _893 + asfloat((((asuint(_1590) & 2147483647u) > 2139095040u) || ((asuint(_1613) & 2147483647u) > 2139095040u)) ? asuint(min(_1615, _1613)) : asuint(max(_1615, min(max(_1590, 0.0500000007450580596923828125f), _1613))));
                precise float _1630 = _1629 * _1597;
                bool _1631 = _1629 == 0.0f;
                precise float _1636 = _1629 * _1601;
                precise float _1641 = _1629 * _1605;
                _1646 = asuint((_1631 || (_1605 == 0.0f)) ? 0.0f : _1641);
                _1647 = asuint((_1631 || (_1597 == 0.0f)) ? 0.0f : _1630);
                _1648 = asuint((_1631 || (_1601 == 0.0f)) ? 0.0f : _1636);
            }
            else
            {
                _1646 = _1576;
                _1647 = _1574;
                _1648 = _1564;
            }
            precise float _1649 = _1037 * _1558;
            bool _1651 = _1558 == 0.0f;
            float _1654 = sqrt(((_1037 == 0.0f) || _1651) ? 0.0f : _1649);
            float4 _1671 = heap_view_31(min(_ht_630__105_2784, NULL_SLOT)).SampleLevel(_69, float3(_524, _507, _1654), 0.0f);
            float _1673 = _1671.x;
            float _1674 = _1671.y;
            float _1675 = _1671.z;
            float4 _1690 = heap_view_31(min(_ht_630__105_1280, NULL_SLOT)).SampleLevel(_69, float3(_524, _507, _1654), 0.0f);
            float _1692 = _1690.x;
            float _1693 = _1690.y;
            float _1694 = _1690.z;
            float4 _1708 = heap_view_31(min(_ht_630__105_2560, NULL_SLOT)).SampleLevel(_69, float3(_524, _507, _1654), 0.0f);
            float _1710 = _1708.x;
            float _1711 = _1708.y;
            float _1712 = _1708.z;
            float4 _1727 = heap_view_31(min(_ht_630__105_2944, NULL_SLOT)).SampleLevel(_69, float3(_524, _507, _1654), 0.0f);
            float _1729 = _1727.x;
            float _1730 = _1727.y;
            float _1731 = _1727.z;
            float4 _1746 = heap_view_31(min(_ht_630__105_2656, NULL_SLOT)).SampleLevel(_69, float3(_524, _507, _1654), 0.0f);
            float _1751 = asfloat(_1648);
            precise float _1752 = _1210 * _1751;
            float _1756 = asfloat(_1647);
            float _1758 = asfloat(_1646);
            float _1759 = mad(_1211, _1758, mad(_1209, _1756, (_1275 || (_1751 == 0.0f)) ? 0.0f : _1752));
            precise float _1760 = (-0.0f) - _1759;
            float _1761 = mad(_1760, _1210, _1751);
            float _1762 = mad(_1760, _1209, _1756);
            float _1763 = mad(_1760, _1211, _1758);
            precise float _1765 = _1761 * _1761;
            uint _1769 = min((_874 + 176u), 2147483584u) >> 2u;
            float4 _1780 = asfloat(uint4(_152, heap_raw(_875).Load<uint>((_1769 + 1u) * 4 + 0), heap_raw(_875).Load<uint>((_1769 + 2u) * 4 + 0), heap_raw(_875).Load<uint>((_1769 + 3u) * 4 + 0)));
            float _1782 = _1780.z;
            float _1783 = _1780.w;
            uint _1786 = min((_874 + 192u), 2147483584u) >> 2u;
            float2 _1793 = asfloat(heap_raw(_875).Load2(_1786 << 2u));
            float _1794 = _1793.x;
            uint _1798 = min((_874 + 224u), 2147483584u) >> 2u;
            float3 _1808 = asfloat(heap_raw(_875).Load3(_1798 << 2u));
            float _1809 = _1808.x;
            precise float _1814 = 1.0f - _893;
            uint _1816 = (0.0f < _1759) ? 1065353216u : 0u;
            precise float _1817 = _1809 * _1558;
            float _1821 = clamp(((_1809 == 0.0f) || _1651) ? 0.0f : _1817, 0.0f, 1.0f);
            precise float _1822 = _1814 + sqrt(mad(_1763, _1763, mad(_1762, _1762, _1765)));
            float _1823 = clamp(_1822, 0.0f, 1.0f);
            uint _1824 = asuint(_1823);
            precise float _1825 = _1782 - _1821;
            float _1833 = (((_1816 | _1824) & 2147483647u) == 0u) ? asfloat(_1816 & _1824) : max(asfloat(_1816), _1823);
            precise float _1834 = _1673 * _1394;
            bool _1836 = _1394 == 0.0f;
            precise float _1839 = _1674 * _1394;
            precise float _1843 = _1675 * _1394;
            precise float _1847 = _1692 * _1447;
            bool _1849 = _1447 == 0.0f;
            precise float _1852 = _1693 * _1447;
            precise float _1856 = _1694 * _1447;
            precise float _1860 = _1783 * _1825;
            float _1864 = ((_1783 == 0.0f) || (_1825 == 0.0f)) ? 0.0f : _1860;
            bool _1865 = _1782 > _1821;
            precise float _1866 = _1864 + _1821;
            precise float _1868 = _1782 * _1821;
            float _1872 = ((_1782 == 0.0f) || (_1821 == 0.0f)) ? 0.0f : _1868;
            precise float _1873 = 1.0f / (_1865 ? _1866 : _1864);
            precise float _1874 = _1872 * _1873;
            bool _1879 = !_1865;
            precise float _1880 = 1.00000095367431640625f - _1821;
            precise float _1882 = 1.0f - _1782;
            precise float _1883 = (-1.0f) + _1821;
            precise float _1884 = _1880 - _1864;
            precise float _1886 = _1882 * _1883;
            precise float _1891 = 1.0f / (_1879 ? _1884 : _1873);
            precise float _1894 = _1780.y + (-1.0f);
            precise float _1899 = 9.9999997473787516355514526367188e-05f * mad(_1894, clamp(_1879 ? mad(((_1882 == 0.0f) || (_1883 == 0.0f)) ? 0.0f : _1886, _1891, 1.0f) : (((_1872 == 0.0f) || (_1873 == 0.0f)) ? 0.0f : _1874), 0.0f, 1.0f), 1.0f);
            uint _1902 = 1756u + _280;
            precise float _1911 = _1793.y - _1794;
            uint _1915 = min((_128 + 1152u), 2147483584u) >> 2u;
            float2 _1922 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_1915 << 2u)));
            float _1923 = _1922.x;
            uint _1928 = min((_128 + 2592u), 2147483584u) >> 2u;
            float4 _1941 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_1928 << 2u)));
            float _1942 = _1941.x;
            float _1943 = _1941.y;
            float _1944 = _1941.z;
            float _1945 = _1941.w;
            float _1946 = mad(_1911, clamp(mad(_1577, _1808.y, _1808.z), 0.0f, 1.0f), _1794);
            precise float _1947 = (((_1692 == 0.0f) || _1849) ? 0.0f : _1847) + (((_1673 == 0.0f) || _1836) ? 0.0f : _1834);
            precise float _1948 = (((_1693 == 0.0f) || _1849) ? 0.0f : _1852) + (((_1674 == 0.0f) || _1836) ? 0.0f : _1839);
            precise float _1949 = (((_1694 == 0.0f) || _1849) ? 0.0f : _1856) + (((_1675 == 0.0f) || _1836) ? 0.0f : _1843);
            precise float _1950 = _1899 * _1946;
            float _1954 = ((_1899 == 0.0f) || (_1946 == 0.0f)) ? 0.0f : _1950;
            float _1955 = mad(_1947, _1833, _1746.x);
            float _1956 = mad(_1948, _1833, _1746.y);
            float _1957 = mad(_1949, _1833, _1746.z);
            precise float _1958 = _1954 * _1712;
            bool _1959 = _1954 == 0.0f;
            float _1962 = (_1959 || (_1712 == 0.0f)) ? 0.0f : _1958;
            uint _1963 = asuint(_1962);
            precise float _1964 = _1954 * _1711;
            float _1967 = (_1959 || (_1711 == 0.0f)) ? 0.0f : _1964;
            uint _1968 = asuint(_1967);
            precise float _1969 = _1954 * _1710;
            float _1972 = (_1959 || (_1710 == 0.0f)) ? 0.0f : _1969;
            uint _1973 = asuint(_1972);
            precise float _1974 = _1943 * _1956;
            float _1978 = ((_1943 == 0.0f) || (_1956 == 0.0f)) ? 0.0f : _1974;
            precise float _1979 = _1944 * _1957;
            float _1983 = ((_1944 == 0.0f) || (_1957 == 0.0f)) ? 0.0f : _1979;
            precise float _1984 = _1942 * _1955;
            float _1988 = ((_1942 == 0.0f) || (_1955 == 0.0f)) ? 0.0f : _1984;
            float _1995 = (((_1973 | _1968) & 2147483647u) == 0u) ? asfloat(_1973 & _1968) : max(_1972, _1967);
            uint _1997 = asuint(_1995);
            float _2003 = (((_1997 | _1963) & 2147483647u) == 0u) ? asfloat(_1997 & _1963) : max(_1995, _1962);
            precise float _2004 = _1978 * _1954;
            float _2007 = ((_1978 == 0.0f) || _1959) ? 0.0f : _2004;
            precise float _2008 = _1983 * _1954;
            float _2011 = ((_1983 == 0.0f) || _1959) ? 0.0f : _2008;
            precise float _2012 = _1988 * _1954;
            float _2015 = ((_1988 == 0.0f) || _1959) ? 0.0f : _2012;
            precise float _2016 = _1954 * _1731;
            float _2019 = (_1959 || (_1731 == 0.0f)) ? 0.0f : _2016;
            uint _2020 = asuint(_2019);
            precise float _2021 = _1954 * _1730;
            float _2024 = (_1959 || (_1730 == 0.0f)) ? 0.0f : _2021;
            uint _2025 = asuint(_2024);
            precise float _2026 = _1954 * _1729;
            float _2029 = (_1959 || (_1729 == 0.0f)) ? 0.0f : _2026;
            uint _2030 = asuint(_2029);
            precise float _2031 = _1923 * _2003;
            uint _2364;
            uint _2365;
            uint _2366;
            uint _2367;
            uint _2368;
            uint _2369;
            uint _2370;
            uint _2371;
            uint _2372;
            uint _2373;
            uint _2374;
            uint _2375;
            uint _2376;
            if (asfloat(heap_raw(_270).Load<uint>((min(((_1902 < _280) ? 1756u : _1902), 2147483584u) >> 2u) * 4 + 0)) > _1561)
            {
                float4 _2045 = asfloat(uint4(_152, _152, _152, heap_raw(_129).Load<uint>(((min((_128 + 1968u), 2147483584u) >> 2u) + 3u) * 4 + 0)));
                float _2046 = _2045.w;
                uint _2050 = min((_128 + 2624u), 2147483584u) >> 2u;
                float2 _2057 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_2050 << 2u)));
                float _2061 = clamp(mad(_1558, _2057.x, _2057.y), 0.0f, 1.0f);
                precise float _2062 = _2046 * _2061;
                float _2066 = ((_2046 == 0.0f) || (_2061 == 0.0f)) ? 0.0f : _2062;
                uint _2130;
                uint _2131;
                if (0.0f < _2066)
                {
                    uint _2071 = min((_128 + 2032u), 2147483584u) >> 2u;
                    float3 _2081 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_2071 << 2u)));
                    float3 _2093 = asfloat(uint3(_152, _152, heap_raw(_129).Load<uint>(((min((_128 + 2640u), 2147483584u) >> 2u) + 2u) * 4 + 0)));
                    float _2094 = _2093.z;
                    float4 _2112 = heap_view_31(min(_ht_630__105_768, NULL_SLOT)).SampleLevel(_70, float3(mad(_2094, _1560, _2081.x), mad(_2094, _1559, _2081.y), mad(_2094, _1561, _2081.z)), 0.0f);
                    precise float _2116 = (-0.5f) + _2112.x;
                    precise float _2118 = (-0.5f) + _2112.y;
                    precise float _2119 = _2116 * _2066;
                    bool _2121 = _2066 == 0.0f;
                    precise float _2125 = _2118 * _2066;
                    _2130 = asuint(((_2116 == 0.0f) || _2121) ? 0.0f : _2119);
                    _2131 = asuint(((_2118 == 0.0f) || _2121) ? 0.0f : _2125);
                }
                else
                {
                    _2130 = 0u;
                    _2131 = 0u;
                }
                float _2132 = asfloat(_2130);
                precise float _2133 = _2132 + _1560;
                precise float _2135 = asfloat(_2131) + _1559;
                precise float _2136 = _2132 + _1561;
                uint _2140 = min((_128 + 528u), 2147483584u) >> 2u;
                float2 _2147 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_2140 << 2u)));
                uint _2153 = min((_128 + 544u), 2147483584u) >> 2u;
                float2 _2160 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_2153 << 2u)));
                uint _2180 = 56u + _200;
                precise float _2188 = 1.0f - _2160.y;
                precise float _2190 = 1.0000000116860974230803549289703e-07f + asfloat(uint4(_152, _152, _152, heap_raw(_129).Load<uint>(((min((_128 + 2672u), 2147483584u) >> 2u) + 3u) * 4 + 0))).w;
                precise float _2192 = (-0.0f) - _2147.y;
                precise float _2194 = 1.0f / _2190;
                float4 _2209 = heap_view_19(min(_ht_630__105_800, NULL_SLOT)).SampleLevel(_71, float2(mad(_2147.x, _2133, _2160.x), mad(_2135, _2192, _2188)), 0.0f);
                float _2212 = _2209.y;
                float _2213 = _2209.z;
                precise float _2216 = _2212 - asfloat(heap_raw(_129).Load<uint>((min((_128 + 2864u), 2147483584u) >> 2u) * 4 + 0));
                precise float _2217 = _2209.x - _2136;
                precise float _2219 = _2217 * _2194;
                float _2224 = clamp(((_2217 == 0.0f) || (_2194 == 0.0f)) ? 0.0f : _2219, 0.0f, 1.0f);
                uint _2227 = (_1561 < _2216) ? 0u : 1065353216u;
                precise float _2229 = _2224 * _2213;
                float _2233 = ((_2224 == 0.0f) || (_2213 == 0.0f)) ? 0.0f : _2229;
                uint _2234 = (asfloat(heap_raw(_189).Load<uint>((min(((_2180 < _200) ? 56u : _2180), 2147483584u) >> 2u) * 4 + 0)) < _1528) ? (((_2136 < _2212) && (0.0f < _2212)) ? 1065353216u : 0u) : _1513;
                uint _8798;
                uint _8799;
                uint _8800;
                uint _8801;
                uint _8802;
                uint _8803;
                uint _8804;
                uint _8805;
                uint _8806;
                uint _8807;
                uint _8808;
                uint _8809;
                uint _8810;
                uint _8811;
                if (0.0f < _2233)
                {
                    uint _2239 = min((_128 + 624u), 2147483584u) >> 2u;
                    float3 _2249 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_2239 << 2u)));
                    float _2250 = _2249.x;
                    float _2251 = _2249.y;
                    float _2252 = _2249.z;
                    uint _2256 = min((_128 + 720u), 2147483584u) >> 2u;
                    float2 _2263 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_2256 << 2u)));
                    float _2264 = _2263.x;
                    float _2265 = _2263.y;
                    uint _2269 = min((_128 + 816u), 2147483584u) >> 2u;
                    float3 _2279 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_2269 << 2u)));
                    float _2280 = _2279.x;
                    float _2281 = _2279.y;
                    float _2282 = _2279.z;
                    uint _2286 = min((_128 + 912u), 2147483584u) >> 2u;
                    float3 _2296 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_2286 << 2u)));
                    precise float _2300 = _2280 * _2233;
                    bool _2302 = _2233 == 0.0f;
                    float _2304 = ((_2280 == 0.0f) || _2302) ? 0.0f : _2300;
                    uint _2305 = asuint(_2304);
                    precise float _2306 = _2281 * _2233;
                    float _2309 = ((_2281 == 0.0f) || _2302) ? 0.0f : _2306;
                    uint _2310 = asuint(_2309);
                    precise float _2311 = _2282 * _2233;
                    float _2314 = ((_2282 == 0.0f) || _2302) ? 0.0f : _2311;
                    uint _2315 = asuint(_2314);
                    float _2328 = (((_2305 | _2310) & 2147483647u) == 0u) ? asfloat(_2305 & _2310) : max(_2304, _2309);
                    uint _2330 = asuint(_2328);
                    float _2336 = (((_2330 | _2315) & 2147483647u) == 0u) ? asfloat(_2330 & _2315) : max(_2328, _2314);
                    precise float _2338 = _2250 * _2336;
                    bool _2340 = _2336 == 0.0f;
                    precise float _2344 = _2251 * _2336;
                    precise float _2349 = _2252 * _2336;
                    precise float _2354 = _2264 * _2336;
                    precise float _2359 = _2265 * _2336;
                    _8798 = _2234;
                    _8799 = asuint(mad(_2296.z, _2233, _2019));
                    _8800 = asuint(mad(_2296.y, _2233, _2024));
                    _8801 = asuint(mad(_2296.x, _2233, _2029));
                    _8802 = _2315;
                    _8803 = _2227;
                    _8804 = _2310;
                    _8805 = _2305;
                    _8806 = asuint(((_2252 == 0.0f) || _2340) ? 0.0f : _2349);
                    _8807 = asuint(((_2250 == 0.0f) || _2340) ? 0.0f : _2338);
                    _8808 = asuint(((_2251 == 0.0f) || _2340) ? 0.0f : _2344);
                    _8809 = asuint(_2336);
                    _8810 = asuint(((_2265 == 0.0f) || _2340) ? 0.0f : _2359);
                    _8811 = asuint(((_2264 == 0.0f) || _2340) ? 0.0f : _2354);
                }
                else
                {
                    _8798 = _2234;
                    _8799 = _2020;
                    _8800 = _2025;
                    _8801 = _2030;
                    _8802 = 0u;
                    _8803 = _2227;
                    _8804 = 0u;
                    _8805 = 0u;
                    _8806 = 0u;
                    _8807 = 0u;
                    _8808 = 0u;
                    _8809 = 0u;
                    _8810 = 0u;
                    _8811 = 0u;
                }
                _1514 = _8798;
                _2364 = _8799;
                _2365 = _8800;
                _2366 = _8801;
                _2367 = _8802;
                _2368 = _8803;
                _2369 = _8804;
                _2370 = _8805;
                _2371 = _8806;
                _2372 = _8807;
                _2373 = _8808;
                _2374 = _8809;
                _2375 = _8810;
                _2376 = _8811;
            }
            else
            {
                _1514 = _1513;
                _2364 = _2020;
                _2365 = _2025;
                _2366 = _2030;
                _2367 = 0u;
                _2368 = 1065353216u;
                _2369 = 0u;
                _2370 = 0u;
                _2371 = 0u;
                _2372 = 0u;
                _2373 = 0u;
                _2374 = 0u;
                _2375 = 0u;
                _2376 = 0u;
            }
            precise float _2377 = _1558 - _1271;
            float _2378 = asfloat(_2374);
            precise float _2379 = _2378 + _2003;
            uint _2380 = asuint(_2379);
            precise float _2381 = _719 + _1561;
            precise float _2382 = _718 + _1559;
            precise float _2383 = _2377 * _1451;
            precise float _2389 = _717 + _1560;
            uint _2391 = asuint(mad(_1922.y, _2378, ((_1923 == 0.0f) || (_2003 == 0.0f)) ? 0.0f : _2031));
            uint _2395 = min((_128 + 496u), 2147483584u) >> 2u;
            float4 _2408 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_2395 << 2u)));
            float _2413 = _2408.w;
            uint _2416 = min((_128 + 512u), 2147483584u) >> 2u;
            float4 _2429 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_2416 << 2u)));
            float _2430 = _2429.x;
            float _2431 = _2429.y;
            float _2432 = _2429.z;
            float _2433 = _2429.w;
            precise float _2434 = _2433 * _2378;
            uint _2439 = asuint(((_2433 == 0.0f) || (_2378 == 0.0f)) ? 0.0f : _2434);
            precise float _2440 = 32.0f * clamp(((_2377 == 0.0f) || (_1451 == 0.0f)) ? 0.0f : _2383, 0.0f, 1.0f);
            uint _2442 = uint(_2440);
            uint _2445 = (_2442 << 2u) + (_2442 << 1u);
            uint _2457 = min(_ht_630__105_1856, NULL_SLOT);
            uint _2464 = WaveActiveBitOr(heap_view_35(_2457).Load(int4(uint3(_1092, _1093, 5u + _2445), 0u)).x);
            bool _8605;
            uint _8755;
            uint _8757;
            uint _8759;
            uint _8761;
            uint _8763;
            uint _8765;
            uint _8767;
            uint _8769;
            uint _8771;
            uint _8773;
            uint _8775;
            uint _8777;
            uint _8779;
            uint _8781;
            uint _8783;
            uint _8785;
            uint _8787;
            uint _8789;
            uint _8791;
            uint _8793;
            uint _8795;
            uint _8797;
            if (_2464 == 0u)
            {
                _8755 = _152;
                _8757 = _152;
                _8759 = _152;
                _8761 = _152;
                _8763 = _152;
                _8765 = _152;
                _8767 = _152;
                _8769 = _152;
                _8771 = _152;
                _8773 = _152;
                _8775 = _152;
                _8777 = _152;
                _8779 = _152;
                _8781 = _152;
                _8783 = _152;
                _8785 = _152;
                _8787 = _152;
                _8789 = _152;
                _8791 = _152;
                _8793 = _152;
                _8795 = _152;
                _8797 = _152;
                _8605 = true;
            }
            else
            {
                uint _2466 = firstbithigh(_2464);
                uint _2470 = firstbitlow(_2464);
                uint _2471 = 31u - ((_2466 == 4294967295u) ? 4294967295u : (31u - _2466));
                uint _8754;
                uint _8756;
                uint _8758;
                uint _8760;
                uint _8762;
                uint _8764;
                uint _8766;
                uint _8768;
                uint _8770;
                uint _8772;
                uint _8774;
                uint _8776;
                uint _8778;
                uint _8780;
                uint _8782;
                uint _8784;
                uint _8786;
                uint _8788;
                uint _8790;
                uint _8792;
                uint _8794;
                uint _8796;
                bool _8814;
                if (_2470 > _2471)
                {
                    _8754 = _152;
                    _8756 = _152;
                    _8758 = _152;
                    _8760 = _152;
                    _8762 = _152;
                    _8764 = _152;
                    _8766 = _152;
                    _8768 = _152;
                    _8770 = _152;
                    _8772 = _152;
                    _8774 = _152;
                    _8776 = _152;
                    _8778 = _152;
                    _8780 = _152;
                    _8782 = _152;
                    _8784 = _152;
                    _8786 = _152;
                    _8788 = _152;
                    _8790 = _152;
                    _8792 = _152;
                    _8794 = _152;
                    _8796 = _152;
                    _8814 = true;
                }
                else
                {
                    uint _2476;
                    uint _2478;
                    uint _2480;
                    uint _2482;
                    uint _2484;
                    uint _2486;
                    uint _2488;
                    uint _2490;
                    uint _2492;
                    uint _2494;
                    uint _2496;
                    uint _2498;
                    uint _2500;
                    uint _2502;
                    uint _2504;
                    uint _2506;
                    uint _2508;
                    uint _2510;
                    uint _2512;
                    uint _2514;
                    uint _2516;
                    uint _2518;
                    uint _2520;
                    bool _8609;
                    uint _8659;
                    uint _8661;
                    uint _8663;
                    uint _8665;
                    uint _8667;
                    uint _8669;
                    uint _8671;
                    uint _8673;
                    uint _8675;
                    uint _8677;
                    uint _8679;
                    uint _8681;
                    uint _8683;
                    uint _8685;
                    uint _8687;
                    uint _8689;
                    uint _8691;
                    uint _8693;
                    uint _8695;
                    uint _8697;
                    uint _8699;
                    uint _8701;
                    uint _2473 = 0u;
                    uint _2475 = _2470;
                    uint _2477 = _2364;
                    uint _2479 = _2365;
                    uint _2481 = _2366;
                    uint _2483 = _1963;
                    uint _2485 = _1968;
                    uint _2487 = _1973;
                    uint _2489 = _2367;
                    uint _2491 = _2369;
                    uint _2493 = _2370;
                    uint _2495 = 0u;
                    uint _2497 = 0u;
                    uint _2499 = _2391;
                    uint _2501 = _2371;
                    uint _2503 = 0u;
                    uint _2505 = _2372;
                    uint _2507 = _2373;
                    uint _2509 = 0u;
                    uint _2511 = _2375;
                    uint _2513 = _2376;
                    uint _2515 = _2439;
                    uint _2517 = _2380;
                    uint _2519 = _2380;
                    uint _2525;
                    bool _2526;
                    for (;;)
                    {
                        _2525 = WaveActiveBitOr(heap_view_35(_2457).Load(int4(uint3(_1092, _1093, _2475 + _2445), 0u)).x);
                        _2526 = _2525 == 0u;
                        if (_2526)
                        {
                            _2478 = _2477;
                            _2480 = _2479;
                            _2482 = _2481;
                            _2484 = _2483;
                            _2486 = _2485;
                            _2488 = _2487;
                            _2490 = _2489;
                            _2492 = _2491;
                            _2494 = _2493;
                            _2496 = _2495;
                            _2498 = _2497;
                            _2500 = _2499;
                            _2502 = _2501;
                            _2504 = _2503;
                            _2506 = _2505;
                            _2508 = _2507;
                            _2510 = _2509;
                            _2512 = _2511;
                            _2514 = _2513;
                            _2516 = _2515;
                            _2518 = _2517;
                            _2520 = _2519;
                        }
                        else
                        {
                            uint _2530;
                            uint _2532;
                            uint _2534;
                            uint _2536;
                            uint _2544;
                            uint _2546;
                            uint _2548;
                            uint _2554;
                            uint _2560;
                            uint _2562;
                            uint _2564;
                            uint _2566;
                            uint _2568;
                            uint _2570;
                            uint _2572;
                            uint _2574;
                            uint _2538;
                            uint _2540;
                            uint _2542;
                            uint _2550;
                            uint _2552;
                            uint _2556;
                            uint _2558;
                            bool _8608;
                            bool _8815;
                            uint _2527 = 0u;
                            uint _2529 = _2525;
                            uint _2531 = _2477;
                            uint _2533 = _2479;
                            uint _2535 = _2481;
                            uint _2537 = _2483;
                            uint _2539 = _2485;
                            uint _2541 = _2487;
                            uint _2543 = _2489;
                            uint _2545 = _2491;
                            uint _2547 = _2493;
                            uint _2549 = _2495;
                            uint _2551 = _2497;
                            uint _2553 = _2499;
                            uint _2555 = _2501;
                            uint _2557 = _2503;
                            uint _2559 = _2505;
                            uint _2561 = _2507;
                            uint _2563 = _2509;
                            uint _2565 = _2511;
                            uint _2567 = _2513;
                            uint _2569 = _2515;
                            uint _2571 = _2517;
                            uint _2573 = _2519;
                            uint _2580;
                            uint _2587;
                            float _2602;
                            float _2603;
                            float _2604;
                            float _2607;
                            float _2608;
                            float _2609;
                            uint _2642;
                            uint _2651;
                            uint _2660;
                            uint _2669;
                            uint _2678;
                            float _2709;
                            float _2741;
                            float _2773;
                            bool _2834;
                            float _2853;
                            uint _2854;
                            float _2862;
                            uint _2863;
                            float _2870;
                            uint _2871;
                            for (;;)
                            {
                                uint _2576 = firstbitlow(_2529);
                                uint _2577 = _2576 + (_2475 << 5u);
                                uint _2579 = _2577 << 1u;
                                _2580 = _2577 * 9u;
                                uint _2585 = (_2580 + 2u) << 4u;
                                uint _2586 = (_2580 + 7u) << 4u;
                                _2587 = 1u << (_2576 & 31u);
                                uint _2597 = min(_ht_630__105_160, NULL_SLOT);
                                float4 _2601 = heap_view_15(_2597).Load(min(_2579, 134217727u));
                                _2602 = _2601.x;
                                _2603 = _2601.y;
                                _2604 = _2601.z;
                                float4 _2606 = heap_view_15(_2597).Load(min((_2579 | 1u), 134217727u));
                                _2607 = _2606.x;
                                _2608 = _2606.y;
                                _2609 = _2606.z;
                                _2642 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2585 + 12u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                _2651 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2585 + 16u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                _2660 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2585 + 20u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                _2669 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2585 + 24u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                _2678 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2585 + 28u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                float _2685 = asfloat(heap_raw(_1060).Load<uint>((min((_1059 + (_2586 & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                float _2693 = asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 4u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                float _2701 = asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 8u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                _2709 = asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 12u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                _2741 = asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 28u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                _2773 = asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 44u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                float _2797 = asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 56u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                precise float _2808 = _2389 - asfloat(heap_raw(_1060).Load<uint>((min((_1059 + (_2585 & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                precise float _2809 = _2382 - asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2585 + 4u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                precise float _2810 = _2381 - asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2585 + 8u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0));
                                precise float _2814 = _2701 * _2808;
                                bool _2816 = _2808 == 0.0f;
                                precise float _2819 = _2693 * _2808;
                                precise float _2823 = _2685 * _2808;
                                _2834 = ((_2678 >> 2u) & 1u) != 1u;
                                float _2835 = asfloat(((_2797 < 0.0f) || (_2797 > 0.0f)) ? asuint(_2797) : 953267991u);
                                precise float _2836 = _2835 + _2835;
                                float _2837 = mad(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 40u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), _2810, mad(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 24u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), _2809, ((_2701 == 0.0f) || _2816) ? 0.0f : _2814));
                                float _2838 = mad(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 36u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), _2810, mad(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 20u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), _2809, ((_2693 == 0.0f) || _2816) ? 0.0f : _2819));
                                float _2839 = mad(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 32u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), _2810, mad(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 16u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), _2809, ((_2685 == 0.0f) || _2816) ? 0.0f : _2823));
                                precise float _2840 = 1.0f / _2836;
                                precise float _2842 = 4.0f * _2838;
                                precise float _2843 = (-0.0f) - _2797;
                                float _2844 = mad(_2843, _2838, mad(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 52u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), _2837, 1.0f));
                                precise float _2845 = _2844 * _2844;
                                precise float _2848 = sqrt(mad(_2835, _2842, _2845)) - _2844;
                                precise float _2849 = _2848 * _2840;
                                _2853 = ((_2848 == 0.0f) || (_2840 == 0.0f)) ? 0.0f : _2849;
                                _2854 = asuint(_2853);
                                precise float _2857 = 1.0f / mad(_2853, _2797, 1.0f);
                                precise float _2858 = _2837 * _2857;
                                _2862 = ((_2837 == 0.0f) || (_2857 == 0.0f)) ? 0.0f : _2858;
                                _2863 = asuint(_2862);
                                precise float _2865 = 1.0f / mad(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 48u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), _2862, mad(_2853, asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2586 + 60u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)), 1.0f));
                                precise float _2866 = _2839 * _2865;
                                _2870 = ((_2839 == 0.0f) || (_2865 == 0.0f)) ? 0.0f : _2866;
                                _2871 = asuint(_2870);
                                uint _2880;
                                uint _2881;
                                uint _2882;
                                if (_2834)
                                {
                                    precise float _2875 = _2853 * _2853;
                                    uint _2879 = asuint(sqrt(mad(_2870, _2870, mad(_2862, _2862, _2875))));
                                    _2880 = _2879;
                                    _2881 = _2879;
                                    _2882 = _2879;
                                }
                                else
                                {
                                    _2880 = 2147483647u & _2863;
                                    _2881 = 2147483647u & _2854;
                                    _2882 = 2147483647u & _2871;
                                }
                                _2530 = _2587 ^ _2529;
                                precise float _2884 = (-0.0f) - asfloat(_2882);
                                precise float _2888 = (-0.0f) - asfloat(_2881);
                                precise float _2893 = (-0.0f) - asfloat(_2880);
                                float2 _2898 = spvUnpackHalf2x16((_2642 >> 16u) & 65535u);
                                float _2899 = _2898.x;
                                float _2900 = log2(clamp(mad(_2709, _2884, _2709), 0.0f, 1.0f));
                                float2 _2904 = spvUnpackHalf2x16(_2642 & 65535u);
                                float _2905 = _2904.x;
                                float _2908 = log2(clamp(mad(_2741, _2888, _2741), 0.0f, 1.0f));
                                float2 _2911 = spvUnpackHalf2x16((_2678 >> 16u) & 65535u);
                                float _2912 = _2911.x;
                                float _2922 = log2(clamp(mad(_2773, _2893, _2773), 0.0f, 1.0f));
                                precise float _2923 = _2899 * _2900;
                                float2 _2929 = spvUnpackHalf2x16(_2660 & 65535u);
                                float _2930 = _2929.x;
                                float2 _2932 = spvUnpackHalf2x16((_2660 >> 16u) & 65535u);
                                float _2933 = _2932.x;
                                precise float _2934 = _2905 * _2908;
                                precise float _2943 = _2912 * _2922;
                                float _2949 = clamp(exp2(((_2905 == 0.0f) || (_2908 == 0.0f)) ? 0.0f : _2934), 0.0f, 1.0f);
                                precise float _2950 = 0.0039215688593685626983642578125f * clamp(exp2(((_2899 == 0.0f) || (_2900 == 0.0f)) ? 0.0f : _2923), 0.0f, 1.0f);
                                float _2953 = clamp(exp2(((_2912 == 0.0f) || (_2922 == 0.0f)) ? 0.0f : _2943), 0.0f, 1.0f);
                                float _2955 = float(asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((((_2580 + 6u) << 4u) | 12u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0))) & 255u);
                                precise float _2957 = _2950 * _2949;
                                float _2961 = ((_2950 == 0.0f) || (_2949 == 0.0f)) ? 0.0f : _2957;
                                precise float _2962 = _2961 * _2953;
                                float _2966 = ((_2961 == 0.0f) || (_2953 == 0.0f)) ? 0.0f : _2962;
                                uint _2968 = (_2580 + 4u) << 4u;
                                precise float _2969 = _2955 * _2966;
                                float _2973 = ((_2955 == 0.0f) || (_2966 == 0.0f)) ? 0.0f : _2969;
                                uint _3086;
                                if ((0.0f == _2930) || (10000.0f <= _2933))
                                {
                                    _3086 = asuint(_2973);
                                }
                                else
                                {
                                    uint _2983 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + (_2968 & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                    uint _2992 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2968 + 4u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                    uint _3001 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2968 + 12u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                    precise float _3043 = (-1.0f) + _2973;
                                    float _3045 = clamp(mad(heap_view_31(min(_ht_630__105_1376, NULL_SLOT)).SampleLevel(_72, float3(mad(spvUnpackHalf2x16((_2983 >> 16u) & 65535u).x, _2870, spvUnpackHalf2x16(_2983 & 65535u).x), mad(spvUnpackHalf2x16((_3001 >> 16u) & 65535u).x, _2853, spvUnpackHalf2x16((_2992 >> 16u) & 65535u).x), mad(spvUnpackHalf2x16(_3001 & 65535u).x, _2862, spvUnpackHalf2x16(_2992 & 65535u).x)), 0.0f).x, _2933, _2930), 0.0f, 1.0f);
                                    precise float _3046 = 1.0f / _3045;
                                    uint _3047 = asuint(_3046);
                                    precise float _3048 = _3043 + _3045;
                                    uint _3052 = (_3047 >> 23u) & 255u;
                                    bool _3057 = _3052 == 255u;
                                    bool _3058 = (_3047 & 8388607u) == 0u;
                                    uint _3064 = _3057 ? 9u : ((_3052 == 0u) ? (_3058 ? 6u : 7u) : 8u);
                                    float _3078 = asfloat((((516u >> (((!_3058) && _3057) ? uint((_3047 & 4194304u) != 0u) : (((_3047 >> 31u) != 0u) ? (11u - _3064) : _3064))) & 1u) != 0u) ? (2147483647u & _3047) : _3047);
                                    precise float _3079 = _3078 * _3048;
                                    _3086 = asuint(clamp(((_3078 == 0.0f) || (_3048 == 0.0f)) ? 0.0f : _3079, 0.0f, 1.0f));
                                }
                                float _3090 = asfloat(_3086);
                                precise float _3091 = _2602 * _3090;
                                bool _3093 = _3090 == 0.0f;
                                float _3095 = ((_2602 == 0.0f) || _3093) ? 0.0f : _3091;
                                uint _3096 = asuint(_3095);
                                precise float _3098 = _2603 * _3090;
                                float _3101 = ((_2603 == 0.0f) || _3093) ? 0.0f : _3098;
                                uint _3102 = asuint(_3101);
                                precise float _3103 = _2604 * _3090;
                                float _3106 = ((_2604 == 0.0f) || _3093) ? 0.0f : _3103;
                                uint _3107 = asuint(_3106);
                                precise float _3108 = _2607 * _3090;
                                float _3111 = ((_2607 == 0.0f) || _3093) ? 0.0f : _3108;
                                precise float _3113 = _2608 * _3090;
                                float _3116 = ((_2608 == 0.0f) || _3093) ? 0.0f : _3113;
                                precise float _3118 = _2609 * _3090;
                                float _3121 = ((_2609 == 0.0f) || _3093) ? 0.0f : _3118;
                                float _3129 = (((_3096 | _3102) & 2147483647u) == 0u) ? asfloat(_3096 & _3102) : max(_3095, _3101);
                                uint _3131 = asuint(_3129);
                                float _3137 = (((_3131 | _3107) & 2147483647u) == 0u) ? asfloat(_3131 & _3107) : max(_3129, _3106);
                                uint _3157 = asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((((_2580 + 5u) << 4u) | 12u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0)));
                                float2 _3168 = spvUnpackHalf2x16(_2651 & 65535u);
                                float _3169 = _3168.x;
                                precise float _3170 = 0.0322580635547637939453125f * float((_2678 >> 8u) & 31u);
                                precise float _3172 = 0.0039215688593685626983642578125f * float((_2669 >> 8u) & 255u);
                                precise float _3173 = 0.0039215688593685626983642578125f * float(_2669 & 255u);
                                float2 _3175 = spvUnpackHalf2x16((_2669 >> 16u) & 65535u);
                                float _3176 = _3175.x;
                                precise float _3177 = 0.0322580635547637939453125f * float((_2678 >> 3u) & 31u);
                                precise float _3178 = _3169 * _3137;
                                bool _3180 = _3137 == 0.0f;
                                float _3182 = ((_3169 == 0.0f) || _3180) ? 0.0f : _3178;
                                precise float _3184 = _3172 * _3137;
                                float _3187 = ((_3172 == 0.0f) || _3180) ? 0.0f : _3184;
                                precise float _3190 = _3176 * _3137;
                                float _3193 = ((_3176 == 0.0f) || _3180) ? 0.0f : _3190;
                                precise float _3195 = _3173 * _3137;
                                float _3198 = ((_3173 == 0.0f) || _3180) ? 0.0f : _3195;
                                float2 _3201 = spvUnpackHalf2x16(asuint(asfloat(heap_raw(_1060).Load<uint>((min((_1059 + ((_2968 + 8u) & 4294967292u)), 2147483584u) >> 2u) * 4 + 0))) & 65535u);
                                float _3202 = _3201.x;
                                float2 _3205 = spvUnpackHalf2x16(_3157 & 65535u);
                                float _3206 = _3205.x;
                                float2 _3208 = spvUnpackHalf2x16((_3157 >> 16u) & 65535u);
                                float _3209 = _3208.x;
                                precise float _3211 = _3202 * _3137;
                                float _3214 = ((_3202 == 0.0f) || _3180) ? 0.0f : _3211;
                                precise float _3216 = _3206 * _3137;
                                float _3219 = ((_3206 == 0.0f) || _3180) ? 0.0f : _3216;
                                precise float _3221 = _3209 * _3137;
                                float _3224 = ((_3209 == 0.0f) || _3180) ? 0.0f : _3221;
                                uint _3369;
                                uint _3370;
                                uint _3371;
                                uint _3372;
                                uint _3373;
                                uint _3374;
                                uint _3375;
                                uint _3376;
                                uint _3377;
                                uint _3378;
                                uint _3379;
                                uint _3380;
                                uint _3381;
                                uint _3382;
                                if ((_2678 & 3u) == 0u)
                                {
                                    _2538 = _2537;
                                    _2540 = _2539;
                                    _2542 = _2541;
                                    _2550 = _2549;
                                    _2552 = _2551;
                                    _2556 = _2555;
                                    _2558 = _2557;
                                    _3369 = asuint(_3111);
                                    _3370 = asuint(_3116);
                                    _3371 = asuint(_3121);
                                    _3372 = asuint(_3137);
                                    _3373 = _3096;
                                    _3374 = _3102;
                                    _3375 = _3107;
                                    _3376 = asuint(_3182);
                                    _3377 = asuint(_3193);
                                    _3378 = asuint(_3187);
                                    _3379 = asuint(_3198);
                                    _3380 = asuint(_3219);
                                    _3381 = asuint(_3224);
                                    _3382 = asuint(_3214);
                                }
                                else
                                {
                                    precise float _3226 = 1.0f - _2973;
                                    precise float _3228 = _3095 - asfloat(_2547);
                                    precise float _3230 = _3101 - asfloat(_2545);
                                    precise float _3232 = _3106 - asfloat(_2543);
                                    precise float _3234 = _3111 - asfloat(_2535);
                                    precise float _3236 = _3116 - asfloat(_2533);
                                    precise float _3238 = _3121 - asfloat(_2531);
                                    precise float _3240 = _3182 - asfloat(_2573);
                                    precise float _3242 = _3193 - asfloat(_2553);
                                    precise float _3244 = _3187 - asfloat(_2561);
                                    precise float _3246 = _3198 - asfloat(_2559);
                                    precise float _3248 = _3224 - asfloat(_2567);
                                    precise float _3250 = _3219 - asfloat(_2565);
                                    precise float _3252 = _3214 - asfloat(_2569);
                                    precise float _3254 = _3137 - asfloat(_2571);
                                    precise float _3255 = _3228 * _2973;
                                    bool _3257 = _2973 == 0.0f;
                                    precise float _3261 = _3230 * _2973;
                                    precise float _3266 = _3232 * _2973;
                                    float _3271 = asfloat(_2557);
                                    precise float _3272 = _3226 * _3271;
                                    bool _3273 = _3226 == 0.0f;
                                    float _3278 = asfloat(_2551);
                                    precise float _3279 = _3226 * _3278;
                                    float _3284 = asfloat(_2549);
                                    precise float _3285 = _3226 * _3284;
                                    float _3290 = asfloat(_2541);
                                    precise float _3291 = _3226 * _3290;
                                    float _3296 = asfloat(_2539);
                                    precise float _3297 = _3226 * _3296;
                                    float _3302 = asfloat(_2537);
                                    precise float _3303 = _3226 * _3302;
                                    float _3308 = asfloat(_2555);
                                    precise float _3309 = _3226 * _3308;
                                    precise float _3314 = _3234 * _2973;
                                    precise float _3319 = _3236 * _2973;
                                    precise float _3324 = _3238 * _2973;
                                    precise float _3329 = _3240 * _2973;
                                    precise float _3334 = _3242 * _2973;
                                    precise float _3339 = _3244 * _2973;
                                    precise float _3344 = _3246 * _2973;
                                    precise float _3349 = _3248 * _2973;
                                    precise float _3354 = _3250 * _2973;
                                    precise float _3359 = _3252 * _2973;
                                    precise float _3364 = _3254 * _2973;
                                    _2538 = asuint((_3273 || (_3302 == 0.0f)) ? 0.0f : _3303);
                                    _2540 = asuint((_3273 || (_3296 == 0.0f)) ? 0.0f : _3297);
                                    _2542 = asuint((_3273 || (_3290 == 0.0f)) ? 0.0f : _3291);
                                    _2550 = asuint((_3273 || (_3284 == 0.0f)) ? 0.0f : _3285);
                                    _2552 = asuint((_3273 || (_3278 == 0.0f)) ? 0.0f : _3279);
                                    _2556 = asuint((_3273 || (_3308 == 0.0f)) ? 0.0f : _3309);
                                    _2558 = asuint((_3273 || (_3271 == 0.0f)) ? 0.0f : _3272);
                                    _3369 = asuint(((_3234 == 0.0f) || _3257) ? 0.0f : _3314);
                                    _3370 = asuint(((_3236 == 0.0f) || _3257) ? 0.0f : _3319);
                                    _3371 = asuint(((_3238 == 0.0f) || _3257) ? 0.0f : _3324);
                                    _3372 = asuint(((_3254 == 0.0f) || _3257) ? 0.0f : _3364);
                                    _3373 = asuint(((_3228 == 0.0f) || _3257) ? 0.0f : _3255);
                                    _3374 = asuint(((_3230 == 0.0f) || _3257) ? 0.0f : _3261);
                                    _3375 = asuint(((_3232 == 0.0f) || _3257) ? 0.0f : _3266);
                                    _3376 = asuint(((_3240 == 0.0f) || _3257) ? 0.0f : _3329);
                                    _3377 = asuint(((_3242 == 0.0f) || _3257) ? 0.0f : _3334);
                                    _3378 = asuint(((_3244 == 0.0f) || _3257) ? 0.0f : _3339);
                                    _3379 = asuint(((_3246 == 0.0f) || _3257) ? 0.0f : _3344);
                                    _3380 = asuint(((_3250 == 0.0f) || _3257) ? 0.0f : _3354);
                                    _3381 = asuint(((_3248 == 0.0f) || _3257) ? 0.0f : _3349);
                                    _3382 = asuint(((_3252 == 0.0f) || _3257) ? 0.0f : _3359);
                                }
                                precise float _3385 = asfloat(_2545) + asfloat(_3374);
                                _2546 = asuint(_3385);
                                precise float _3388 = asfloat(_2547) + asfloat(_3373);
                                _2548 = asuint(_3388);
                                float _3389 = asfloat(_2563);
                                precise float _3390 = _3389 - _3177;
                                precise float _3391 = _3177 - _3389;
                                precise float _3394 = asfloat(_2543) + asfloat(_3375);
                                _2544 = asuint(_3394);
                                precise float _3397 = asfloat(_2565) + asfloat(_3380);
                                _2566 = asuint(_3397);
                                precise float _3400 = asfloat(_2567) + asfloat(_3381);
                                _2568 = asuint(_3400);
                                precise float _3403 = asfloat(_2569) + asfloat(_3382);
                                _2570 = asuint(_3403);
                                precise float _3407 = asfloat(_2561) + asfloat(_3378);
                                _2562 = asuint(_3407);
                                precise float _3410 = asfloat(_2559) + asfloat(_3379);
                                _2560 = asuint(_3410);
                                precise float _3413 = asfloat(_2573) + asfloat(_3376);
                                _2574 = asuint(_3413);
                                precise float _3416 = asfloat(_2553) + asfloat(_3377);
                                _2554 = asuint(_3416);
                                precise float _3419 = asfloat(_2531) + asfloat(_3371);
                                _2532 = asuint(_3419);
                                precise float _3422 = asfloat(_2533) + asfloat(_3370);
                                _2534 = asuint(_3422);
                                precise float _3425 = asfloat(_2535) + asfloat(_3369);
                                _2536 = asuint(_3425);
                                precise float _3428 = asfloat(_3372) + asfloat(_2571);
                                _2572 = asuint(_3428);
                                _2564 = asuint(mad(mad(_3170, _3390, _3391), _2973, _3389));
                                if (_2529 == _2587)
                                {
                                    _8815 = false;
                                    _8608 = false;
                                    break;
                                }
                                else
                                {
                                    uint _2528 = _2527 + 1u;
                                    if (_2528 < 4096u)
                                    {
                                        _2527 = _2528;
                                        _2529 = _2530;
                                        _2531 = _2532;
                                        _2533 = _2534;
                                        _2535 = _2536;
                                        _2537 = _2538;
                                        _2539 = _2540;
                                        _2541 = _2542;
                                        _2543 = _2544;
                                        _2545 = _2546;
                                        _2547 = _2548;
                                        _2549 = _2550;
                                        _2551 = _2552;
                                        _2553 = _2554;
                                        _2555 = _2556;
                                        _2557 = _2558;
                                        _2559 = _2560;
                                        _2561 = _2562;
                                        _2563 = _2564;
                                        _2565 = _2566;
                                        _2567 = _2568;
                                        _2569 = _2570;
                                        _2571 = _2572;
                                        _2573 = _2574;
                                        continue;
                                    }
                                    else
                                    {
                                        _8815 = true;
                                        _8608 = true;
                                        break;
                                    }
                                }
                            }
                            if (_8608)
                            {
                                _8609 = _8815;
                                _8659 = _152;
                                _8661 = _152;
                                _8663 = _152;
                                _8665 = _152;
                                _8667 = _152;
                                _8669 = _152;
                                _8671 = _152;
                                _8673 = _152;
                                _8675 = _152;
                                _8677 = _152;
                                _8679 = _152;
                                _8681 = _152;
                                _8683 = _152;
                                _8685 = _152;
                                _8687 = _152;
                                _8689 = _152;
                                _8691 = _152;
                                _8693 = _152;
                                _8695 = _152;
                                _8697 = _152;
                                _8699 = _152;
                                _8701 = _152;
                                break;
                            }
                            _2478 = _2532;
                            _2480 = _2534;
                            _2482 = _2536;
                            _2484 = _2538;
                            _2486 = _2540;
                            _2488 = _2542;
                            _2490 = _2544;
                            _2492 = _2546;
                            _2494 = _2548;
                            _2496 = _2550;
                            _2498 = _2552;
                            _2500 = _2554;
                            _2502 = _2556;
                            _2504 = _2558;
                            _2506 = _2560;
                            _2508 = _2562;
                            _2510 = _2564;
                            _2512 = _2566;
                            _2514 = _2568;
                            _2516 = _2570;
                            _2518 = _2572;
                            _2520 = _2574;
                        }
                        _2476 = _2475 + 1u;
                        if (_2476 > _2471)
                        {
                            _8609 = false;
                            _8659 = _2478;
                            _8661 = _2480;
                            _8663 = _2482;
                            _8665 = _2484;
                            _8667 = _2486;
                            _8669 = _2488;
                            _8671 = _2490;
                            _8673 = _2492;
                            _8675 = _2494;
                            _8677 = _2496;
                            _8679 = _2498;
                            _8681 = _2500;
                            _8683 = _2502;
                            _8685 = _2504;
                            _8687 = _2506;
                            _8689 = _2508;
                            _8691 = _2510;
                            _8693 = _2512;
                            _8695 = _2514;
                            _8697 = _2516;
                            _8699 = _2518;
                            _8701 = _2520;
                            break;
                        }
                        else
                        {
                            uint _2474 = _2473 + 1u;
                            if (_2474 < 4096u)
                            {
                                _2473 = _2474;
                                _2475 = _2476;
                                _2477 = _2478;
                                _2479 = _2480;
                                _2481 = _2482;
                                _2483 = _2484;
                                _2485 = _2486;
                                _2487 = _2488;
                                _2489 = _2490;
                                _2491 = _2492;
                                _2493 = _2494;
                                _2495 = _2496;
                                _2497 = _2498;
                                _2499 = _2500;
                                _2501 = _2502;
                                _2503 = _2504;
                                _2505 = _2506;
                                _2507 = _2508;
                                _2509 = _2510;
                                _2511 = _2512;
                                _2513 = _2514;
                                _2515 = _2516;
                                _2517 = _2518;
                                _2519 = _2520;
                                continue;
                            }
                            else
                            {
                                _8609 = true;
                                _8659 = _2478;
                                _8661 = _2480;
                                _8663 = _2482;
                                _8665 = _2484;
                                _8667 = _2486;
                                _8669 = _2488;
                                _8671 = _2490;
                                _8673 = _2492;
                                _8675 = _2494;
                                _8677 = _2496;
                                _8679 = _2498;
                                _8681 = _2500;
                                _8683 = _2502;
                                _8685 = _2504;
                                _8687 = _2506;
                                _8689 = _2508;
                                _8691 = _2510;
                                _8693 = _2512;
                                _8695 = _2514;
                                _8697 = _2516;
                                _8699 = _2518;
                                _8701 = _2520;
                                break;
                            }
                        }
                    }
                    if (_8609)
                    {
                        _8603 = false;
                        _8621 = _152;
                        _8623 = _152;
                        _8625 = _152;
                        _8627 = _152;
                        _8629 = _152;
                        _8631 = _152;
                        _8633 = _152;
                        _8635 = _152;
                        _8637 = _152;
                        _8639 = _152;
                        _8641 = _152;
                        _8643 = _152;
                        _8645 = _152;
                        _8647 = _152;
                        _8649 = _152;
                        _8651 = _152;
                        _8653 = _152;
                        _8655 = _152;
                        _8657 = _152;
                        break;
                    }
                    _8754 = _8659;
                    _8756 = _8661;
                    _8758 = _8663;
                    _8760 = _8665;
                    _8762 = _8667;
                    _8764 = _8669;
                    _8766 = _8671;
                    _8768 = _8673;
                    _8770 = _8675;
                    _8772 = _8677;
                    _8774 = _8679;
                    _8776 = _8681;
                    _8778 = _8683;
                    _8780 = _8685;
                    _8782 = _8687;
                    _8784 = _8689;
                    _8786 = _8691;
                    _8788 = _8693;
                    _8790 = _8695;
                    _8792 = _8697;
                    _8794 = _8699;
                    _8796 = _8701;
                    _8814 = false;
                }
                _8755 = _8754;
                _8757 = _8756;
                _8759 = _8758;
                _8761 = _8760;
                _8763 = _8762;
                _8765 = _8764;
                _8767 = _8766;
                _8769 = _8768;
                _8771 = _8770;
                _8773 = _8772;
                _8775 = _8774;
                _8777 = _8776;
                _8779 = _8778;
                _8781 = _8780;
                _8783 = _8782;
                _8785 = _8784;
                _8787 = _8786;
                _8789 = _8788;
                _8791 = _8790;
                _8793 = _8792;
                _8795 = _8794;
                _8797 = _8796;
                _8605 = _8814;
            }
            uint _3435;
            uint _3436;
            uint _3437;
            uint _3438;
            uint _3439;
            uint _3440;
            uint _3441;
            uint _3442;
            uint _3443;
            uint _3444;
            uint _3445;
            uint _3446;
            uint _3447;
            uint _3448;
            uint _3449;
            uint _3450;
            uint _3451;
            uint _3452;
            uint _3453;
            uint _3454;
            uint _3455;
            uint _3456;
            if (_8605)
            {
                _3435 = _2364;
                _3436 = _2365;
                _3437 = _2366;
                _3438 = _1963;
                _3439 = _1968;
                _3440 = _1973;
                _3441 = _2367;
                _3442 = _2369;
                _3443 = _2370;
                _3444 = 0u;
                _3445 = 0u;
                _3446 = _2391;
                _3447 = _2371;
                _3448 = 0u;
                _3449 = _2372;
                _3450 = _2373;
                _3451 = 0u;
                _3452 = _2375;
                _3453 = _2376;
                _3454 = _2439;
                _3455 = _2380;
                _3456 = _2380;
            }
            else
            {
                _3435 = _8755;
                _3436 = _8757;
                _3437 = _8759;
                _3438 = _8761;
                _3439 = _8763;
                _3440 = _8765;
                _3441 = _8767;
                _3442 = _8769;
                _3443 = _8771;
                _3444 = _8773;
                _3445 = _8775;
                _3446 = _8777;
                _3447 = _8779;
                _3448 = _8781;
                _3449 = _8783;
                _3450 = _8785;
                _3451 = _8787;
                _3452 = _8789;
                _3453 = _8791;
                _3454 = _8793;
                _3455 = _8795;
                _3456 = _8797;
            }
            float _3457 = asfloat(_3455);
            bool _3458 = 0.0f < _3457;
            precise float _3459 = 1.0f / _3457;
            float _3460 = asfloat(_3446);
            precise float _3461 = _3459 * _3460;
            bool _3462 = _3459 == 0.0f;
            float _3466 = _3458 ? ((_3462 || (_3460 == 0.0f)) ? 0.0f : _3461) : _3460;
            float _3467 = asfloat(_3456);
            precise float _3468 = _3459 * _3467;
            float _3472 = _3458 ? ((_3462 || (_3467 == 0.0f)) ? 0.0f : _3468) : 1.0f;
            uint _3473 = asuint(_3472);
            float _3474 = asfloat(_3454);
            precise float _3475 = _3459 * _3474;
            float _3479 = _3458 ? ((_3462 || (_3474 == 0.0f)) ? 0.0f : _3475) : _3474;
            float _3480 = asfloat(_3453);
            precise float _3481 = _3459 * _3480;
            float _3485 = _3458 ? ((_3462 || (_3480 == 0.0f)) ? 0.0f : _3481) : _3480;
            float _3486 = asfloat(_3452);
            precise float _3487 = _3459 * _3486;
            float _3491 = _3458 ? ((_3462 || (_3486 == 0.0f)) ? 0.0f : _3487) : _3486;
            float _3492 = asfloat(_3449);
            precise float _3493 = _3459 * _3492;
            float _3497 = _3458 ? ((_3462 || (_3492 == 0.0f)) ? 0.0f : _3493) : _3492;
            float _3498 = asfloat(_3450);
            precise float _3499 = _3459 * _3498;
            float _3504 = asfloat(_3447);
            precise float _3505 = _3459 * _3504;
            float _3509 = _3458 ? ((_3462 || (_3504 == 0.0f)) ? 0.0f : _3505) : _3504;
            float _3511 = clamp(mad(_2408.x, _1528, _2408.y), 0.0f, 1.0f);
            uint _3777;
            uint _3778;
            uint _3779;
            uint _3780;
            uint _3781;
            uint _3782;
            if (1.0f > _3511)
            {
                uint _8748;
                uint _8749;
                uint _8750;
                uint _8751;
                uint _8752;
                uint _8753;
                if (((0.0f < _3491) || (0.0f > _3491)) ? (!((0.0f < _3485) || (0.0f > _3485))) : true)
                {
                    _8748 = _3435;
                    _8749 = _3436;
                    _8750 = _3437;
                    _8751 = _3441;
                    _8752 = _3442;
                    _8753 = _3443;
                }
                else
                {
                    precise float _3521 = 1.0f / _3491;
                    uint _3525 = min((_128 + 480u), 2147483584u) >> 2u;
                    float4 _3533 = asfloat(uint4(_152, _152, heap_raw(_129).Load<uint>((_3525 + 2u) * 4 + 0), heap_raw(_129).Load<uint>((_3525 + 3u) * 4 + 0)));
                    float _3534 = _3533.z;
                    float _3535 = _3533.w;
                    precise float _3536 = _3534 * _1560;
                    bool _3537 = _3534 == 0.0f;
                    float _3539 = (_3537 || _1573) ? 0.0f : _3536;
                    uint _3540 = asuint(_2408.z) * 3u;
                    precise float _3541 = _3534 * _1559;
                    float _3543 = (_3537 || _1563) ? 0.0f : _3541;
                    precise float _3545 = _3535 * _1561;
                    float _3549 = ((_3535 == 0.0f) || (_1561 == 0.0f)) ? 0.0f : _3545;
                    precise float _3558 = _2430 * _3479;
                    bool _3560 = _3479 == 0.0f;
                    float _3562 = ((_2430 == 0.0f) || _3560) ? 0.0f : _3558;
                    uint _3564 = ((uint((uint64_t(_3540) | (uint64_t(uint(int(_3540) >> int(31u))) << 32ull)) << 2ull) + (GATHER_LOOKUP_ADDRESS + 16u)) - GATHER_LOOKUP_ADDRESS) >> 2u;
                    uint _3569 = _3540 + 1u;
                    precise float _3570 = _2413 + (-1.0f);
                    precise float _3572 = _2431 * _3479;
                    float _3575 = ((_2431 == 0.0f) || _3560) ? 0.0f : _3572;
                    precise float _3582 = _2432 * _3479;
                    float _3585 = ((_2432 == 0.0f) || _3560) ? 0.0f : _3582;
                    precise float _3587 = _3570 * _3562;
                    bool _3588 = _3570 == 0.0f;
                    bool _3589 = _3562 == 0.0f;
                    uint _3593 = ((uint((uint64_t(_3569) | (uint64_t(uint(int(_3569) >> int(31u))) << 32ull)) << 2ull) + (GATHER_LOOKUP_ADDRESS + 16u)) - GATHER_LOOKUP_ADDRESS) >> 2u;
                    uint _3598 = _3540 + 2u;
                    precise float _3599 = _3570 * _3575;
                    bool _3600 = _3575 == 0.0f;
                    precise float _3604 = (-0.0f) - ((_3588 || _3589) ? 0.0f : _3587);
                    precise float _3612 = _3570 * _3585;
                    bool _3613 = _3585 == 0.0f;
                    precise float _3617 = _2413 * _3562;
                    bool _3618 = _2413 == 0.0f;
                    uint _3622 = ((uint((uint64_t(_3598) | (uint64_t(uint(int(_3598) >> int(31u))) << 32ull)) << 2ull) + (GATHER_LOOKUP_ADDRESS + 16u)) - GATHER_LOOKUP_ADDRESS) >> 2u;
                    uint _3627 = _3540 + 3u;
                    precise float _3628 = _2413 * _3575;
                    precise float _3632 = _2413 * _3585;
                    precise float _3641 = (-0.0f) - ((_3618 || _3589) ? 0.0f : _3617);
                    precise float _3644 = (-0.0f) - ((_3588 || _3600) ? 0.0f : _3599);
                    uint _3647 = ((uint((uint64_t(_3627) | (uint64_t(uint(int(_3627) >> int(31u))) << 32ull)) << 2ull) + (GATHER_LOOKUP_ADDRESS + 16u)) - GATHER_LOOKUP_ADDRESS) >> 2u;
                    uint _3652 = _3540 + 4u;
                    precise float _3653 = (-0.0f) - ((_3618 || _3600) ? 0.0f : _3628);
                    precise float _3656 = (-0.0f) - ((_3588 || _3613) ? 0.0f : _3612);
                    precise float _3664 = (-0.0f) - ((_3618 || _3613) ? 0.0f : _3632);
                    uint _3667 = _3540 + 5u;
                    uint _3669 = ((uint((uint64_t(_3652) | (uint64_t(uint(int(_3652) >> int(31u))) << 32ull)) << 2ull) + (GATHER_LOOKUP_ADDRESS + 16u)) - GATHER_LOOKUP_ADDRESS) >> 2u;
                    uint _3689 = ((uint((uint64_t(_3667) | (uint64_t(uint(int(_3667) >> int(31u))) << 32ull)) << 2ull) + (GATHER_LOOKUP_ADDRESS + 16u)) - GATHER_LOOKUP_ADDRESS) >> 2u;
                    uint _3709 = min(_ht_630__105_1376, NULL_SLOT);
                    float4 _3713 = heap_view_31(_3709).SampleLevel(_72, float3(mad(asfloat(_83[(_3564 > GATHER_LOOKUP_END) ? GATHER_LOOKUP_END : _3564]), _3479, mad(_3539, 4.0f, _3641)), mad(asfloat(_83[(_3593 > GATHER_LOOKUP_END) ? GATHER_LOOKUP_END : _3593]), _3479, mad(_3543, 4.0f, _3653)), mad(asfloat(_83[(_3622 > GATHER_LOOKUP_END) ? GATHER_LOOKUP_END : _3622]), _3479, mad(_3549, 4.0f, _3664))), 0.0f);
                    float _3715 = _3713.x;
                    precise float _3719 = _3715 - _3485;
                    precise float _3720 = heap_view_31(_3709).SampleLevel(_72, float3(mad(asfloat(_83[(_3647 > GATHER_LOOKUP_END) ? GATHER_LOOKUP_END : _3647]), _3479, mad(_3539, 4.0f, _3604)), mad(asfloat(_83[(_3669 > GATHER_LOOKUP_END) ? GATHER_LOOKUP_END : _3669]), _3479, mad(_3543, 4.0f, _3644)), mad(asfloat(_83[(_3689 > GATHER_LOOKUP_END) ? GATHER_LOOKUP_END : _3689]), _3479, mad(_3549, 4.0f, _3656))), 0.0f).x - _3715;
                    float _3721 = mad(_2413, _3720, _3719);
                    precise float _3722 = _3721 * _3521;
                    float _3727 = clamp(((_3721 == 0.0f) || (_3521 == 0.0f)) ? 0.0f : _3722, 0.0f, 1.0f);
                    precise float _3728 = _3727 * _3727;
                    precise float _3729 = (-2.0f) * _3727;
                    precise float _3730 = _3729 + 3.0f;
                    precise float _3732 = _3728 * _3730;
                    precise float _3737 = (-0.0f) - _3728;
                    float _3739 = mad(mad(_3737, _3730, 1.0f), _3511, ((_3728 == 0.0f) || (_3730 == 0.0f)) ? 0.0f : _3732);
                    float _3740 = asfloat(_3443);
                    precise float _3741 = _3739 * _3740;
                    bool _3742 = _3739 == 0.0f;
                    float _3747 = asfloat(_3442);
                    precise float _3748 = _3739 * _3747;
                    float _3753 = asfloat(_3441);
                    precise float _3754 = _3739 * _3753;
                    float _3759 = asfloat(_3437);
                    precise float _3760 = _3739 * _3759;
                    float _3765 = asfloat(_3436);
                    precise float _3766 = _3739 * _3765;
                    float _3771 = asfloat(_3435);
                    precise float _3772 = _3739 * _3771;
                    _8748 = asuint((_3742 || (_3771 == 0.0f)) ? 0.0f : _3772);
                    _8749 = asuint((_3742 || (_3765 == 0.0f)) ? 0.0f : _3766);
                    _8750 = asuint((_3742 || (_3759 == 0.0f)) ? 0.0f : _3760);
                    _8751 = asuint((_3742 || (_3753 == 0.0f)) ? 0.0f : _3754);
                    _8752 = asuint((_3742 || (_3747 == 0.0f)) ? 0.0f : _3748);
                    _8753 = asuint((_3742 || (_3740 == 0.0f)) ? 0.0f : _3741);
                }
                _3777 = _8748;
                _3778 = _8749;
                _3779 = _8750;
                _3780 = _8751;
                _3781 = _8752;
                _3782 = _8753;
            }
            else
            {
                _3777 = _3435;
                _3778 = _3436;
                _3779 = _3437;
                _3780 = _3441;
                _3781 = _3442;
                _3782 = _3443;
            }
            uint _3792 = _ht_630__104_608;
            bool _3794 = (_3792 >> 31u) != 0u;
            uint _3797 = _3794 ? (_3792 << 4u) : 0u;
            uint _3798 = min((_3794 ? HEAP_VIEW_SLOT : _3792), NULL_SLOT);
            uint _3802 = min((_3797 + 528u), 2147483584u) >> 2u;
            float4 _3815 = asfloat(heap_raw(_3798).Load4(_3802 << 2u));
            float _3816 = _3815.x;
            uint _3822 = min((_3797 + 544u), 2147483584u) >> 2u;
            float4 _3835 = asfloat(heap_raw(_3798).Load4(_3822 << 2u));
            float _3836 = _3835.x;
            uint _3843 = min((_3797 + 560u), 2147483584u) >> 2u;
            float4 _3856 = asfloat(heap_raw(_3798).Load4(_3843 << 2u));
            float _3857 = _3856.x;
            precise float _3861 = _3816 * _2389;
            bool _3863 = _2389 == 0.0f;
            precise float _3866 = _3836 * _2389;
            precise float _3870 = _3857 * _2389;
            precise float _3880 = _3815.w + mad(_3815.z, _2381, mad(_3815.y, _2382, ((_3816 == 0.0f) || _3863) ? 0.0f : _3861));
            precise float _3881 = _3835.w + mad(_3835.z, _2381, mad(_3835.y, _2382, ((_3836 == 0.0f) || _3863) ? 0.0f : _3866));
            precise float _3882 = _3856.w + mad(_3856.z, _2381, mad(_3856.y, _2382, ((_3857 == 0.0f) || _3863) ? 0.0f : _3870));
            float _3883 = mad(_3880, 2.0f, -1.0f);
            float _3885 = mad(_3881, 2.0f, -1.0f);
            uint _3891 = 2147483647u & asuint(_3883);
            uint _3892 = 2147483647u & asuint(_3885);
            uint _3930;
            uint _3931;
            uint _3932;
            uint _3933;
            if ((abs(_3885) > 1.0f) || (abs(_3883) > 1.0f))
            {
                _3930 = 1065353216u;
                _3931 = 0u;
                _3932 = 0u;
                _3933 = 0u;
            }
            else
            {
                float4 _3907 = heap_view_19(min(_ht_630__105_2048, NULL_SLOT)).SampleLevel(_68, float2(_3880, _3881), 1.0f);
                precise float _3924 = (-0.89999997615814208984375f) + ((((_3891 | _3892) & 2147483647u) == 0u) ? asfloat(_3891 & _3892) : max(asfloat(_3891), asfloat(_3892)));
                precise float _3926 = 10.0f * _3924;
                _3930 = asuint(clamp(_3926, 0.0f, 1.0f));
                _3931 = asuint(_3907.x);
                _3932 = asuint(_3907.y);
                _3933 = asuint(_3907.z);
            }
            precise float _3936 = (-0.0f) - asfloat(_3931);
            float _3937 = mad(asfloat(_3932), _3882, _3936);
            float _3942 = ((asuint(_3937) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _3937);
            uint _3946 = _3933 | asuint(_3942);
            precise float _3951 = (-1.44269502162933349609375f) * (((_3946 & 2147483647u) == 0u) ? asfloat(_3946) : min(asfloat(_3933), _3942));
            uint _3955 = min((_128 + 1088u), 2147483584u) >> 2u;
            float3 _3963 = asfloat(uint3(_152, heap_raw(_129).Load<uint>((_3955 + 1u) * 4 + 0), heap_raw(_129).Load<uint>((_3955 + 2u) * 4 + 0)));
            uint _3969 = min((_128 + 2960u), 2147483584u) >> 2u;
            float4 _3977 = asfloat(uint4(_152, _152, heap_raw(_129).Load<uint>((_3969 + 2u) * 4 + 0), heap_raw(_129).Load<uint>((_3969 + 3u) * 4 + 0)));
            precise float _3991 = exp2(_3951) + _3963.y;
            float _3992 = clamp(_3991, 0.0f, 1.0f);
            float _3994 = clamp(mad(_1528, _3977.z, _3977.w), 0.0f, 1.0f);
            bool _3995 = asuint(asfloat(uint4(_152, _152, _152, heap_raw(_3798).Load<uint>(((min((_3797 + 48u), 2147483584u) >> 2u) + 3u) * 4 + 0))).w) == 0u;
            precise float _3996 = _3963.z - _3992;
            precise float _3997 = _3994 * _3472;
            bool _3999 = _3472 == 0.0f;
            float _4001 = ((_3994 == 0.0f) || _3999) ? 0.0f : _3997;
            uint _4002 = asuint(_4001);
            float _4004 = mad(_3996, asfloat(_3930), _3992);
            uint _5461;
            uint _5462;
            uint _5463;
            if (_3995)
            {
                _5461 = _4002;
                _5462 = _4002;
                _5463 = _4002;
            }
            else
            {
                uint _8727;
                uint _8732;
                uint _8737;
                if (_1340 > _1551)
                {
                    uint _4013 = _ht_630__104_0;
                    bool _4015 = (_4013 >> 31u) != 0u;
                    uint _4018 = min((_4015 ? HEAP_VIEW_SLOT : _4013), NULL_SLOT);
                    uint _4028 = _hs_630__104_0;
                    uint _4029 = 272u + _4028;
                    uint _4038 = 276u + _4028;
                    uint _4047 = 280u + _4028;
                    precise float _4066 = (-0.0f) - asfloat(heap_raw(_4018).Load<uint>((min(((_4038 < _4028) ? 276u : _4038), 2147483584u) >> 2u) * 4 + 0));
                    precise float _4067 = _1186 * _4066;
                    uint _4072 = min(_3797, 2147483584u) >> 2u;
                    float3 _4082 = asfloat(heap_raw(_3798).Load3(_4072 << 2u));
                    float _4083 = _4082.x;
                    float _4084 = _4082.y;
                    float _4085 = _4082.z;
                    uint _4088 = min((_3797 + 16u), 2147483584u) >> 2u;
                    float3 _4098 = asfloat(heap_raw(_3798).Load3(_4088 << 2u));
                    float _4099 = _4098.x;
                    float _4100 = _4098.y;
                    float _4101 = _4098.z;
                    uint _4104 = min((_3797 + 32u), 2147483584u) >> 2u;
                    float3 _4114 = asfloat(heap_raw(_3798).Load3(_4104 << 2u));
                    float _4115 = _4114.x;
                    float _4116 = _4114.y;
                    float _4117 = _4114.z;
                    float3 _4126 = asfloat(uint3(_152, _152, heap_raw(_3798).Load<uint>(((min((_3797 + 368u), 2147483584u) >> 2u) + 2u) * 4 + 0)));
                    float _4127 = _4126.z;
                    precise float _4128 = asfloat(uint2(_152, heap_raw(_129).Load<uint>(((min((_128 + 2848u), 2147483584u) >> 2u) + 1u) * 4 + 0))).y + (-2.0f);
                    precise float _4129 = (-0.0f) - asfloat(heap_raw(_4018).Load<uint>((min(((_4029 < _4028) ? 272u : _4029), 2147483584u) >> 2u) * 4 + 0));
                    uint _4141 = asuint(asfloat(uint2(_152, heap_raw(_3798).Load<uint>(((min((_3797 + 448u), 2147483584u) >> 2u) + 1u) * 4 + 0))).y);
                    precise float _4142 = (-0.0f) - asfloat(heap_raw(_4018).Load<uint>((min(((_4047 < _4028) ? 280u : _4047), 2147483584u) >> 2u) * 4 + 0));
                    float _4143 = mad(_1194, _4142, mad(_1190, _4129, (_1276 || (_4066 == 0.0f)) ? 0.0f : _4067));
                    uint _4147 = min((_3797 + 208u), 2147483584u) >> 2u;
                    float3 _4157 = asfloat(heap_raw(_3798).Load3(_4147 << 2u));
                    float _4158 = _4157.x;
                    float _4160 = _4157.y;
                    uint _4161 = asuint(_4160);
                    float _4162 = _4157.z;
                    uint _4163 = asuint(_4162);
                    uint _4166 = min((_3797 + 224u), 2147483584u) >> 2u;
                    float3 _4176 = asfloat(heap_raw(_3798).Load3(_4166 << 2u));
                    float _4177 = _4176.x;
                    float _4178 = _4176.y;
                    float _4179 = _4176.z;
                    uint _4183 = min((_3797 + 240u), 2147483584u) >> 2u;
                    float3 _4193 = asfloat(heap_raw(_3798).Load3(_4183 << 2u));
                    float _4194 = _4193.x;
                    float _4195 = _4193.y;
                    float _4196 = _4193.z;
                    uint _4199 = min((_3797 + 256u), 2147483584u) >> 2u;
                    float3 _4209 = asfloat(heap_raw(_3798).Load3(_4199 << 2u));
                    float _4210 = _4209.x;
                    float _4211 = _4209.y;
                    float _4212 = _4209.z;
                    uint _4216 = min((_3797 + 144u), 2147483584u) >> 2u;
                    float3 _4226 = asfloat(heap_raw(_3798).Load3(_4216 << 2u));
                    float _4227 = _4226.x;
                    float _4228 = _4226.y;
                    float _4229 = _4226.z;
                    uint _4232 = min((_3797 + 160u), 2147483584u) >> 2u;
                    float3 _4242 = asfloat(heap_raw(_3798).Load3(_4232 << 2u));
                    float _4243 = _4242.x;
                    float _4244 = _4242.y;
                    float _4245 = _4242.z;
                    uint _4248 = min((_3797 + 176u), 2147483584u) >> 2u;
                    float3 _4258 = asfloat(heap_raw(_3798).Load3(_4248 << 2u));
                    float _4259 = _4258.x;
                    float _4260 = _4258.y;
                    float _4261 = _4258.z;
                    uint _4264 = min((_3797 + 192u), 2147483584u) >> 2u;
                    float3 _4274 = asfloat(heap_raw(_3798).Load3(_4264 << 2u));
                    float _4275 = _4274.x;
                    float _4276 = _4274.y;
                    float _4277 = _4274.z;
                    precise float _4278 = _4143 * _4143;
                    precise float _4282 = _4083 * _2389;
                    bool _4283 = _4083 == 0.0f;
                    precise float _4286 = _4084 * _2389;
                    bool _4287 = _4084 == 0.0f;
                    precise float _4290 = _4085 * _2389;
                    bool _4291 = _4085 == 0.0f;
                    precise float _4294 = _4127 + _4127;
                    precise float _4297 = (-16.0f) + _1528;
                    precise float _4302 = (-0.0f) - mad(mad(_4278, -0.698131024837493896484375f, -0.872663974761962890625f), _4143, 1.57079637050628662109375f);
                    precise float _4303 = 0.3183098733425140380859375f * _4302;
                    precise float _4305 = _4303 + 1.0f;
                    float _4306 = clamp(_4305, 0.0f, 1.0f);
                    precise float _4307 = 0.071428574621677398681640625f * _4297;
                    float _4310 = mad(_4116, _2381, mad(_4100, _2382, (_4287 || _3863) ? 0.0f : _4286));
                    float _4311 = mad(_4115, _2381, mad(_4099, _2382, (_4283 || _3863) ? 0.0f : _4282));
                    float _4312 = mad(_4117, _2381, mad(_4101, _2382, (_4291 || _3863) ? 0.0f : _4290));
                    precise float _4313 = (-0.0f) - _4306;
                    float _4316 = mad(_4228, _4310, _4160);
                    float _4318 = mad(_4227, _4311, _4158);
                    float _4320 = mad(_4229, _4312, _4162);
                    bool _4322 = _4141 != 0u;
                    float _4324 = abs(_4318);
                    float _4325 = abs(_4316);
                    uint _4327 = asuint(_4324);
                    uint _4328 = asuint(_4325);
                    float _4334 = (((_4327 | _4328) & 2147483647u) == 0u) ? asfloat(_4327 & _4328) : max(_4324, _4325);
                    uint _4335 = asuint(_4334);
                    precise float _4337 = 0.5f - _4294;
                    float _4338 = round(mad(mad(_4313, _4128, -1.0f), clamp(_4307, 0.0f, 1.0f), mad(_4306, _4128, 2.0f)));
                    uint _4339 = asuint(_4338);
                    float _4346 = (((1065353216u | _4339) & 2147483647u) == 0u) ? asfloat(1065353216u & _4339) : max(1.0f, _4338);
                    uint _4367;
                    if (_4141 == 0u)
                    {
                        _4367 = _4335;
                    }
                    else
                    {
                        precise float _4347 = (-0.5f) + _4320;
                        precise float _4349 = (-0.4000000059604644775390625f) + abs(_4347);
                        precise float _4356 = 5.000000476837158203125f * (((asuint(_4349) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4349));
                        uint _4358 = asuint(_4356);
                        _4367 = asuint((((_4358 | _4335) & 2147483647u) == 0u) ? asfloat(_4358 & _4335) : max(_4356, _4334));
                    }
                    uint _4382;
                    if (_4337 > asfloat(_4367))
                    {
                        uint _4370 = 1324u + _280;
                        _4382 = (asuint(asfloat(heap_raw(_270).Load<uint>((min(((_4370 < _280) ? 1324u : _4370), 2147483584u) >> 2u) * 4 + 0))) == 1065353216u) ? 9u : 8u;
                    }
                    else
                    {
                        _4382 = 8u;
                    }
                    float _4383 = mad(_4243, _4311, _4177);
                    float _4385 = mad(_4244, _4310, _4178);
                    float _4387 = mad(_4245, _4312, _4179);
                    float _4389 = abs(_4383);
                    float _4390 = abs(_4385);
                    uint _4392 = asuint(_4389);
                    uint _4393 = asuint(_4390);
                    float _4399 = (((_4392 | _4393) & 2147483647u) == 0u) ? asfloat(_4392 & _4393) : max(_4389, _4390);
                    uint _4400 = asuint(_4399);
                    uint _4419;
                    if (_4322)
                    {
                        precise float _4401 = (-0.5f) + _4387;
                        precise float _4403 = (-0.4000000059604644775390625f) + abs(_4401);
                        precise float _4409 = 5.000000476837158203125f * (((asuint(_4403) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4403));
                        uint _4410 = asuint(_4409);
                        _4419 = asuint((((_4410 | _4400) & 2147483647u) == 0u) ? asfloat(_4410 & _4400) : max(_4409, _4399));
                    }
                    else
                    {
                        _4419 = _4400;
                    }
                    uint _4423 = (_4337 > asfloat(_4419)) ? (2u | _4382) : _4382;
                    float _4424 = mad(_4259, _4311, _4194);
                    float _4426 = mad(_4260, _4310, _4195);
                    uint _4427 = asuint(_4426);
                    float _4428 = mad(_4261, _4312, _4196);
                    uint _4429 = asuint(_4428);
                    float _4430 = abs(_4424);
                    float _4431 = abs(_4426);
                    uint _4433 = asuint(_4430);
                    uint _4434 = asuint(_4431);
                    float _4440 = (((_4433 | _4434) & 2147483647u) == 0u) ? asfloat(_4433 & _4434) : max(_4430, _4431);
                    uint _4441 = asuint(_4440);
                    uint _4460;
                    if (_4322)
                    {
                        precise float _4442 = (-0.5f) + _4428;
                        precise float _4444 = (-0.4000000059604644775390625f) + abs(_4442);
                        precise float _4450 = 5.000000476837158203125f * (((asuint(_4444) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4444));
                        uint _4451 = asuint(_4450);
                        _4460 = asuint((((_4451 | _4441) & 2147483647u) == 0u) ? asfloat(_4451 & _4441) : max(_4450, _4440));
                    }
                    else
                    {
                        _4460 = _4441;
                    }
                    float _4465 = mad(_4276, _4310, _4211);
                    float _4467 = mad(_4275, _4311, _4210);
                    uint _4468 = asuint(_4467);
                    float _4469 = mad(_4277, _4312, _4212);
                    float _4471 = abs(_4467);
                    float _4472 = abs(_4465);
                    uint _4474 = asuint(_4471);
                    uint _4475 = asuint(_4472);
                    float _4481 = (((_4474 | _4475) & 2147483647u) == 0u) ? asfloat(_4474 & _4475) : max(_4471, _4472);
                    uint _4482 = asuint(_4481);
                    uint _4501;
                    if (_4322)
                    {
                        precise float _4483 = (-0.5f) + _4469;
                        precise float _4485 = (-0.4000000059604644775390625f) + abs(_4483);
                        precise float _4491 = 5.000000476837158203125f * (((asuint(_4485) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4485));
                        uint _4492 = asuint(_4491);
                        _4501 = asuint((((_4492 | _4482) & 2147483647u) == 0u) ? asfloat(_4492 & _4482) : max(_4491, _4481));
                    }
                    else
                    {
                        _4501 = _4482;
                    }
                    uint _4502 = firstbitlow((_4337 > asfloat(_4460)) ? (4u | _4423) : _4423);
                    bool _4503 = 1u == _4502;
                    bool _4504 = 2u == _4502;
                    bool _4505 = 3u == _4502;
                    precise float _4510 = 0.5f + float(int(_4502));
                    uint _4516 = _4505 ? asuint(_4469) : (_4504 ? _4429 : (_4503 ? asuint(_4387) : asuint(_4320)));
                    precise float _4518 = _4510 + asfloat(_4505 ? asuint(_4465) : (_4504 ? _4427 : (_4503 ? asuint(_4385) : asuint(_4316))));
                    precise float _4520 = 0.5f + asfloat(_4505 ? _4468 : (_4504 ? asuint(_4424) : (_4503 ? asuint(_4383) : asuint(_4318))));
                    uint _4521 = asuint(_4520);
                    precise float _4522 = 0.25f * _4518;
                    uint _4523 = asuint(_4522);
                    bool _4524 = 1.0f < _4346;
                    uint _5335;
                    uint _5336;
                    uint _5337;
                    uint _5338;
                    uint _5339;
                    uint _5340;
                    uint _5341;
                    uint _5342;
                    uint _5343;
                    uint _5344;
                    if (_4524)
                    {
                        precise float _4525 = _1549 + _1528;
                        precise float _4529 = 1.0f / _4346;
                        precise float _4532 = _717 + mad(_1528, _595, _799);
                        precise float _4534 = _718 + mad(_1528, _596, _817);
                        precise float _4535 = _717 + mad(_4525, _595, _799);
                        precise float _4536 = _718 + mad(_4525, _596, _817);
                        precise float _4537 = _719 + mad(_1528, _597, _819);
                        precise float _4538 = _719 + mad(_4525, _597, _819);
                        precise float _4539 = _1140 * _4529;
                        bool _4541 = _4529 == 0.0f;
                        float _4543 = ((_1140 == 0.0f) || _4541) ? 0.0f : _4539;
                        precise float _4544 = _4083 * _4532;
                        bool _4545 = _4532 == 0.0f;
                        precise float _4548 = _4084 * _4532;
                        precise float _4551 = _4085 * _4532;
                        precise float _4554 = _4083 * _4535;
                        bool _4555 = _4535 == 0.0f;
                        precise float _4558 = _4084 * _4535;
                        precise float _4561 = _4085 * _4535;
                        float _4570 = mad(_4115, _4537, mad(_4099, _4534, (_4283 || _4545) ? 0.0f : _4544));
                        float _4571 = mad(_4116, _4537, mad(_4100, _4534, (_4287 || _4545) ? 0.0f : _4548));
                        float _4574 = mad(_4117, _4537, mad(_4101, _4534, (_4291 || _4545) ? 0.0f : _4551));
                        precise float _4576 = (-1.0f) + _1140;
                        precise float _4577 = mad(_4116, _4538, mad(_4100, _4536, (_4287 || _4555) ? 0.0f : _4558)) - _4571;
                        precise float _4578 = mad(_4115, _4538, mad(_4099, _4536, (_4283 || _4555) ? 0.0f : _4554)) - _4570;
                        uint _4579 = asuint(_4578);
                        precise float _4580 = _4576 + _4346;
                        uint _4581 = asuint(_4580);
                        precise float _4582 = mad(_4117, _4538, mad(_4101, _4536, (_4291 || _4555) ? 0.0f : _4561)) - _4574;
                        float _4583 = mad(_4543, _4578, _4570);
                        uint _4584 = asuint(_4583);
                        float _4585 = mad(_4543, _4577, _4571);
                        uint _4586 = asuint(_4585);
                        precise float _4587 = _4580 * _4529;
                        float _4590 = ((_4580 == 0.0f) || _4541) ? 0.0f : _4587;
                        float _4591 = mad(_4543, _4582, _4574);
                        float _4592 = mad(_4227, _4583, _4158);
                        float _4594 = mad(_4228, _4585, _4160);
                        float _4596 = mad(_4590, _4578, _4570);
                        float _4597 = mad(_4590, _4577, _4571);
                        float _4598 = mad(_4590, _4582, _4574);
                        float _4599 = mad(_4229, _4591, _4162);
                        float _4601 = abs(_4592);
                        float _4602 = abs(_4594);
                        uint _4604 = asuint(_4601);
                        uint _4605 = asuint(_4602);
                        float _4611 = (((_4604 | _4605) & 2147483647u) == 0u) ? asfloat(_4604 & _4605) : max(_4601, _4602);
                        uint _4612 = asuint(_4611);
                        uint _4631;
                        if (_4322)
                        {
                            precise float _4613 = (-0.5f) + _4599;
                            precise float _4615 = (-0.4000000059604644775390625f) + abs(_4613);
                            precise float _4621 = 5.000000476837158203125f * (((asuint(_4615) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4615));
                            uint _4622 = asuint(_4621);
                            _4631 = asuint((((_4622 | _4612) & 2147483647u) == 0u) ? asfloat(_4622 & _4612) : max(_4621, _4611));
                        }
                        else
                        {
                            _4631 = _4612;
                        }
                        uint _4645;
                        if (_4337 > asfloat(_4631))
                        {
                            uint _4634 = 1324u + _280;
                            _4645 = (asuint(asfloat(heap_raw(_270).Load<uint>((min(((_4634 < _280) ? 1324u : _4634), 2147483584u) >> 2u) * 4 + 0))) == 1065353216u) ? 9u : 8u;
                        }
                        else
                        {
                            _4645 = 8u;
                        }
                        float _4646 = mad(_4243, _4583, _4177);
                        float _4648 = mad(_4244, _4585, _4178);
                        float _4650 = mad(_4245, _4591, _4179);
                        float _4652 = abs(_4646);
                        float _4653 = abs(_4648);
                        uint _4655 = asuint(_4652);
                        uint _4656 = asuint(_4653);
                        float _4662 = (((_4655 | _4656) & 2147483647u) == 0u) ? asfloat(_4655 & _4656) : max(_4652, _4653);
                        uint _4663 = asuint(_4662);
                        uint _4682;
                        if (_4322)
                        {
                            precise float _4664 = (-0.5f) + _4650;
                            precise float _4666 = (-0.4000000059604644775390625f) + abs(_4664);
                            precise float _4672 = 5.000000476837158203125f * (((asuint(_4666) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4666));
                            uint _4673 = asuint(_4672);
                            _4682 = asuint((((_4673 | _4663) & 2147483647u) == 0u) ? asfloat(_4673 & _4663) : max(_4672, _4662));
                        }
                        else
                        {
                            _4682 = _4663;
                        }
                        uint _4686 = (_4337 > asfloat(_4682)) ? (2u | _4645) : _4645;
                        float _4687 = mad(_4259, _4583, _4194);
                        float _4689 = mad(_4260, _4585, _4195);
                        float _4691 = mad(_4261, _4591, _4196);
                        float _4693 = abs(_4687);
                        float _4694 = abs(_4689);
                        uint _4696 = asuint(_4693);
                        uint _4697 = asuint(_4694);
                        float _4703 = (((_4696 | _4697) & 2147483647u) == 0u) ? asfloat(_4696 & _4697) : max(_4693, _4694);
                        uint _4704 = asuint(_4703);
                        uint _4723;
                        if (_4322)
                        {
                            precise float _4705 = (-0.5f) + _4691;
                            precise float _4707 = (-0.4000000059604644775390625f) + abs(_4705);
                            precise float _4713 = 5.000000476837158203125f * (((asuint(_4707) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4707));
                            uint _4714 = asuint(_4713);
                            _4723 = asuint((((_4714 | _4704) & 2147483647u) == 0u) ? asfloat(_4714 & _4704) : max(_4713, _4703));
                        }
                        else
                        {
                            _4723 = _4704;
                        }
                        float _4728 = mad(_4275, _4583, _4210);
                        float _4730 = mad(_4276, _4585, _4211);
                        float _4732 = mad(_4277, _4591, _4212);
                        float _4734 = abs(_4728);
                        float _4735 = abs(_4730);
                        uint _4737 = asuint(_4734);
                        uint _4738 = asuint(_4735);
                        float _4744 = (((_4737 | _4738) & 2147483647u) == 0u) ? asfloat(_4737 & _4738) : max(_4734, _4735);
                        uint _4745 = asuint(_4744);
                        uint _4764;
                        if (_4322)
                        {
                            precise float _4746 = (-0.5f) + _4732;
                            precise float _4748 = (-0.4000000059604644775390625f) + abs(_4746);
                            precise float _4754 = 5.000000476837158203125f * (((asuint(_4748) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4748));
                            uint _4755 = asuint(_4754);
                            _4764 = asuint((((_4755 | _4745) & 2147483647u) == 0u) ? asfloat(_4755 & _4745) : max(_4754, _4744));
                        }
                        else
                        {
                            _4764 = _4745;
                        }
                        uint _4765 = firstbitlow((_4337 > asfloat(_4723)) ? (4u | _4686) : _4686);
                        bool _4766 = 1u == _4765;
                        bool _4767 = 2u == _4765;
                        bool _4768 = 3u == _4765;
                        precise float _4775 = 0.5f + float(int(_4765));
                        float _4779 = mad(_4227, _4596, _4158);
                        float _4781 = mad(_4228, _4597, _4160);
                        precise float _4785 = _4775 + asfloat(_4768 ? asuint(_4730) : (_4767 ? asuint(_4689) : (_4766 ? asuint(_4648) : asuint(_4594))));
                        float _4786 = mad(_4229, _4598, _4162);
                        precise float _4789 = 0.5f + asfloat(_4768 ? asuint(_4728) : (_4767 ? asuint(_4687) : (_4766 ? asuint(_4646) : asuint(_4592))));
                        float _4790 = abs(_4779);
                        float _4791 = abs(_4781);
                        uint _4793 = asuint(_4790);
                        uint _4794 = asuint(_4791);
                        float _4800 = (((_4793 | _4794) & 2147483647u) == 0u) ? asfloat(_4793 & _4794) : max(_4790, _4791);
                        uint _4801 = asuint(_4800);
                        precise float _4802 = 0.25f * _4785;
                        uint _4821;
                        if (_4322)
                        {
                            precise float _4803 = (-0.5f) + _4786;
                            precise float _4805 = (-0.4000000059604644775390625f) + abs(_4803);
                            precise float _4811 = 5.000000476837158203125f * (((asuint(_4805) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4805));
                            uint _4812 = asuint(_4811);
                            _4821 = asuint((((_4812 | _4801) & 2147483647u) == 0u) ? asfloat(_4812 & _4801) : max(_4811, _4800));
                        }
                        else
                        {
                            _4821 = _4801;
                        }
                        uint _4835;
                        if (_4337 > asfloat(_4821))
                        {
                            uint _4824 = 1324u + _280;
                            _4835 = (asuint(asfloat(heap_raw(_270).Load<uint>((min(((_4824 < _280) ? 1324u : _4824), 2147483584u) >> 2u) * 4 + 0))) == 1065353216u) ? 9u : 8u;
                        }
                        else
                        {
                            _4835 = 8u;
                        }
                        float _4836 = mad(_4243, _4596, _4177);
                        float _4838 = mad(_4244, _4597, _4178);
                        float _4840 = mad(_4245, _4598, _4179);
                        float _4842 = abs(_4836);
                        float _4843 = abs(_4838);
                        uint _4845 = asuint(_4842);
                        uint _4846 = asuint(_4843);
                        float _4852 = (((_4845 | _4846) & 2147483647u) == 0u) ? asfloat(_4845 & _4846) : max(_4842, _4843);
                        uint _4853 = asuint(_4852);
                        uint _4872;
                        if (_4322)
                        {
                            precise float _4854 = (-0.5f) + _4840;
                            precise float _4856 = (-0.4000000059604644775390625f) + abs(_4854);
                            precise float _4862 = 5.000000476837158203125f * (((asuint(_4856) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4856));
                            uint _4863 = asuint(_4862);
                            _4872 = asuint((((_4863 | _4853) & 2147483647u) == 0u) ? asfloat(_4863 & _4853) : max(_4862, _4852));
                        }
                        else
                        {
                            _4872 = _4853;
                        }
                        uint _4876 = (_4337 > asfloat(_4872)) ? (2u | _4835) : _4835;
                        float _4877 = mad(_4259, _4596, _4194);
                        float _4879 = mad(_4260, _4597, _4195);
                        float _4881 = mad(_4261, _4598, _4196);
                        float _4883 = abs(_4877);
                        float _4884 = abs(_4879);
                        uint _4886 = asuint(_4883);
                        uint _4887 = asuint(_4884);
                        float _4893 = (((_4886 | _4887) & 2147483647u) == 0u) ? asfloat(_4886 & _4887) : max(_4883, _4884);
                        uint _4894 = asuint(_4893);
                        uint _4913;
                        if (_4322)
                        {
                            precise float _4895 = (-0.5f) + _4881;
                            precise float _4897 = (-0.4000000059604644775390625f) + abs(_4895);
                            precise float _4903 = 5.000000476837158203125f * (((asuint(_4897) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _4897));
                            uint _4904 = asuint(_4903);
                            _4913 = asuint((((_4904 | _4894) & 2147483647u) == 0u) ? asfloat(_4904 & _4894) : max(_4903, _4893));
                        }
                        else
                        {
                            _4913 = _4894;
                        }
                        float _4917 = asfloat(_4768 ? asuint(_4732) : (_4767 ? asuint(_4691) : (_4766 ? asuint(_4650) : asuint(_4599))));
                        uint _4921 = firstbitlow((_4337 > asfloat(_4913)) ? (4u | _4876) : _4876);
                        bool _4922 = 1u == _4921;
                        bool _4923 = 2u == _4921;
                        bool _4924 = 3u == _4921;
                        precise float _4934 = 0.5f + float(int(_4921));
                        precise float _4942 = _4934 + asfloat(_4924 ? asuint(mad(_4276, _4597, _4211)) : (_4923 ? asuint(_4879) : (_4922 ? asuint(_4838) : asuint(_4781))));
                        uint _4943 = _4924 ? asuint(mad(_4277, _4598, _4212)) : (_4923 ? asuint(_4881) : (_4922 ? asuint(_4840) : asuint(_4786)));
                        precise float _4945 = 0.5f + asfloat(_4924 ? asuint(mad(_4275, _4596, _4210)) : (_4923 ? asuint(_4877) : (_4922 ? asuint(_4836) : asuint(_4779))));
                        precise float _4946 = 0.25f * _4942;
                        uint _8738;
                        uint _8739;
                        uint _8740;
                        uint _8741;
                        uint _8742;
                        uint _8743;
                        uint _8744;
                        uint _8745;
                        uint _8746;
                        uint _8747;
                        if (4294967295u == (((0.0f > _4917) ? false : (!(1.0f < _4917))) ? ((abs(asfloat(_4768 ? _4764 : (_4767 ? _4723 : (_4766 ? _4682 : _4631)))) <= 0.5f) ? 4294967295u : 0u) : 0u))
                        {
                            uint _4999;
                            uint _5000;
                            uint _5001;
                            if (heap_view_19(min(_ht_630__105_1600, NULL_SLOT)).SampleLevel(_73, float2(_4520, _4522), 0.0f).x < asfloat(_4516))
                            {
                                float4 _4991 = heap_view_19(min(_ht_630__105_1344, NULL_SLOT)).SampleLevel(_68, float2(_4520, _4522), 0.0f);
                                _4999 = asuint(_4991.x);
                                _5000 = asuint(_4991.y);
                                _5001 = asuint(_4991.z);
                            }
                            else
                            {
                                _4999 = 1065353216u;
                                _5000 = 1065353216u;
                                _5001 = 1065353216u;
                            }
                            precise float _5002 = (-1.0f) + _4346;
                            bool _5004 = 1.0f < _5002;
                            uint _5014 = min(_ht_630__105_640, NULL_SLOT);
                            uint _5024 = asuint(heap_view_19(_5014).SampleCmpLevelZero(_74, float2(_4789, _4802), _4917).xxxx.x);
                            bool _5025 = _4765 == _4921;
                            uint _5074;
                            uint _5075;
                            uint _5076;
                            uint _5077;
                            uint _5078;
                            uint _5079;
                            if (_5025)
                            {
                                uint _5060;
                                uint _5061;
                                uint _5062;
                                uint _5063;
                                uint _5064;
                                if (_5004)
                                {
                                    bool _8611;
                                    uint _5026 = 0u;
                                    uint _5028 = 1065353216u;
                                    uint _5030 = _5024;
                                    uint _5029;
                                    uint _5031;
                                    uint _5037;
                                    uint _5047;
                                    uint _5049;
                                    bool _5058;
                                    for (;;)
                                    {
                                        precise float _5032 = 1.0f / _5002;
                                        precise float _5033 = _4942 - _4785;
                                        precise float _5034 = _4945 - _4789;
                                        precise float _5036 = asfloat(_4943) - _4917;
                                        _5037 = asuint(_5036);
                                        precise float _5038 = 0.25f * _5033;
                                        float _5039 = asfloat(_5028);
                                        precise float _5040 = _5039 * _5032;
                                        float _5044 = ((_5039 == 0.0f) || (_5032 == 0.0f)) ? 0.0f : _5040;
                                        precise float _5045 = 1.0f + _5039;
                                        _5029 = asuint(_5045);
                                        float _5046 = mad(_5044, _5034, _4789);
                                        _5047 = asuint(_5046);
                                        float _5048 = mad(_5038, _5044, _4802);
                                        _5049 = asuint(_5048);
                                        precise float _5057 = heap_view_19(_5014).SampleCmpLevelZero(_74, float2(_5046, _5048), mad(_5044, _5036, _4917)).xxxx.x + asfloat(_5030);
                                        _5031 = asuint(_5057);
                                        _5058 = _5045 >= _5002;
                                        if (_5058)
                                        {
                                            _8611 = false;
                                            break;
                                        }
                                        else
                                        {
                                            uint _5027 = _5026 + 1u;
                                            if (_5027 < 4096u)
                                            {
                                                _5026 = _5027;
                                                _5028 = _5029;
                                                _5030 = _5031;
                                                continue;
                                            }
                                            else
                                            {
                                                _8611 = true;
                                                break;
                                            }
                                        }
                                    }
                                    if (_8611)
                                    {
                                        _8603 = false;
                                        _8621 = _152;
                                        _8623 = _152;
                                        _8625 = _152;
                                        _8627 = _152;
                                        _8629 = _152;
                                        _8631 = _152;
                                        _8633 = _152;
                                        _8635 = _152;
                                        _8637 = _152;
                                        _8639 = _152;
                                        _8641 = _152;
                                        _8643 = _152;
                                        _8645 = _152;
                                        _8647 = _152;
                                        _8649 = _152;
                                        _8651 = _152;
                                        _8653 = _152;
                                        _8655 = _152;
                                        _8657 = _152;
                                        break;
                                    }
                                    _5060 = _5049;
                                    _5061 = _5047;
                                    _5062 = _5037;
                                    _5063 = _5029;
                                    _5064 = _5031;
                                }
                                else
                                {
                                    _5060 = _4161;
                                    _5061 = _4163;
                                    _5062 = _4581;
                                    _5063 = _4579;
                                    _5064 = _5024;
                                }
                                precise float _5072 = heap_view_19(_5014).SampleCmpLevelZero(_74, float2(_4945, _4946), asfloat(_4943)).xxxx.x + asfloat(_5064);
                                _5074 = asuint(_5072);
                                _5075 = _5060;
                                _5076 = _5061;
                                _5077 = _5062;
                                _5078 = _5063;
                                _5079 = _5064;
                            }
                            else
                            {
                                _5074 = asuint(_4158);
                                _5075 = _4161;
                                _5076 = _4163;
                                _5077 = _4581;
                                _5078 = _4579;
                                _5079 = _5024;
                            }
                            uint _5301;
                            uint _5302;
                            uint _5303;
                            if (_5025)
                            {
                                _5301 = _5074;
                                _5302 = _5079;
                                _5303 = _4516;
                            }
                            else
                            {
                                uint _5290;
                                uint _5291;
                                if (_5004)
                                {
                                    uint _5083;
                                    uint _5085;
                                    uint _5285;
                                    bool _8613;
                                    uint _5080 = 0u;
                                    uint _5082 = _5079;
                                    uint _5084 = 1065353216u;
                                    float _5093;
                                    float _5113;
                                    float _5114;
                                    float _5115;
                                    uint _5118;
                                    uint _5121;
                                    float _5123;
                                    uint _5124;
                                    float _5135;
                                    uint _5136;
                                    for (;;)
                                    {
                                        precise float _5087 = asfloat(_5077) - _1140;
                                        precise float _5088 = 1.0f / _5002;
                                        precise float _5089 = _5087 * _4529;
                                        float _5092 = ((_5087 == 0.0f) || _4541) ? 0.0f : _5089;
                                        _5093 = asfloat(_5084);
                                        precise float _5094 = _5093 * _5088;
                                        float _5098 = ((_5093 == 0.0f) || (_5088 == 0.0f)) ? 0.0f : _5094;
                                        float _5099 = asfloat(_5078);
                                        precise float _5100 = _5099 * _5092;
                                        bool _5102 = _5092 == 0.0f;
                                        precise float _5105 = _4577 * _5092;
                                        precise float _5109 = _4582 * _5092;
                                        _5113 = mad(_5098, ((_5099 == 0.0f) || _5102) ? 0.0f : _5100, _4583);
                                        _5114 = mad(_5098, ((_4577 == 0.0f) || _5102) ? 0.0f : _5105, _4585);
                                        _5115 = mad(_5098, ((_4582 == 0.0f) || _5102) ? 0.0f : _5109, _4591);
                                        float _5117 = mad(_4227, _5113, asfloat(_5074));
                                        _5118 = asuint(_5117);
                                        float _5120 = mad(_4228, _5114, asfloat(_5075));
                                        _5121 = asuint(_5120);
                                        _5123 = mad(_4229, _5115, asfloat(_5076));
                                        _5124 = asuint(_5123);
                                        float _5125 = abs(_5117);
                                        float _5126 = abs(_5120);
                                        uint _5128 = asuint(_5125);
                                        uint _5129 = asuint(_5126);
                                        _5135 = (((_5128 | _5129) & 2147483647u) == 0u) ? asfloat(_5128 & _5129) : max(_5125, _5126);
                                        _5136 = asuint(_5135);
                                        uint _5155;
                                        if (_4322)
                                        {
                                            precise float _5137 = (-0.5f) + _5123;
                                            precise float _5139 = (-0.4000000059604644775390625f) + abs(_5137);
                                            precise float _5145 = 5.000000476837158203125f * (((asuint(_5139) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _5139));
                                            uint _5146 = asuint(_5145);
                                            _5155 = asuint((((_5146 | _5136) & 2147483647u) == 0u) ? asfloat(_5146 & _5136) : max(_5145, _5135));
                                        }
                                        else
                                        {
                                            _5155 = _5136;
                                        }
                                        uint _5169;
                                        if (_4337 > asfloat(_5155))
                                        {
                                            uint _5158 = 1324u + _280;
                                            _5169 = (asuint(asfloat(heap_raw(_270).Load<uint>((min(((_5158 < _280) ? 1324u : _5158), 2147483584u) >> 2u) * 4 + 0))) == 1065353216u) ? 9u : 8u;
                                        }
                                        else
                                        {
                                            _5169 = 8u;
                                        }
                                        float _5170 = mad(_4243, _5113, _4177);
                                        float _5172 = mad(_4244, _5114, _4178);
                                        float _5174 = mad(_4245, _5115, _4179);
                                        float _5176 = abs(_5170);
                                        float _5177 = abs(_5172);
                                        uint _5179 = asuint(_5176);
                                        uint _5180 = asuint(_5177);
                                        float _5186 = (((_5179 | _5180) & 2147483647u) == 0u) ? asfloat(_5179 & _5180) : max(_5176, _5177);
                                        uint _5187 = asuint(_5186);
                                        uint _5206;
                                        if (_4322)
                                        {
                                            precise float _5188 = (-0.5f) + _5174;
                                            precise float _5190 = (-0.4000000059604644775390625f) + abs(_5188);
                                            precise float _5196 = 5.000000476837158203125f * (((asuint(_5190) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _5190));
                                            uint _5197 = asuint(_5196);
                                            _5206 = asuint((((_5197 | _5187) & 2147483647u) == 0u) ? asfloat(_5197 & _5187) : max(_5196, _5186));
                                        }
                                        else
                                        {
                                            _5206 = _5187;
                                        }
                                        uint _5210 = (_4337 > asfloat(_5206)) ? (2u | _5169) : _5169;
                                        float _5211 = mad(_4259, _5113, _4194);
                                        float _5213 = mad(_4260, _5114, _4195);
                                        float _5215 = mad(_4261, _5115, _4196);
                                        float _5217 = abs(_5211);
                                        float _5218 = abs(_5213);
                                        uint _5220 = asuint(_5217);
                                        uint _5221 = asuint(_5218);
                                        float _5227 = (((_5220 | _5221) & 2147483647u) == 0u) ? asfloat(_5220 & _5221) : max(_5217, _5218);
                                        uint _5228 = asuint(_5227);
                                        uint _5247;
                                        if (_4322)
                                        {
                                            precise float _5229 = (-0.5f) + _5215;
                                            precise float _5231 = (-0.4000000059604644775390625f) + abs(_5229);
                                            precise float _5237 = 5.000000476837158203125f * (((asuint(_5231) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _5231));
                                            uint _5238 = asuint(_5237);
                                            _5247 = asuint((((_5238 | _5228) & 2147483647u) == 0u) ? asfloat(_5238 & _5228) : max(_5237, _5227));
                                        }
                                        else
                                        {
                                            _5247 = _5228;
                                        }
                                        precise float _5252 = 1.0f + _5093;
                                        _5085 = asuint(_5252);
                                        uint _5253 = firstbitlow((_4337 > asfloat(_5247)) ? (4u | _5210) : _5210);
                                        bool _5254 = 1u == _5253;
                                        bool _5255 = 2u == _5253;
                                        bool _5256 = 3u == _5253;
                                        precise float _5267 = 0.5f + float(int(_5253));
                                        precise float _5274 = _5267 + asfloat(_5256 ? asuint(mad(_4276, _5114, _4211)) : (_5255 ? asuint(_5213) : (_5254 ? asuint(_5172) : _5121)));
                                        precise float _5277 = 0.5f + asfloat(_5256 ? asuint(mad(_4275, _5113, _4210)) : (_5255 ? asuint(_5211) : (_5254 ? asuint(_5170) : _5118)));
                                        precise float _5278 = 0.25f * _5274;
                                        float4 _5283 = heap_view_19(_5014).SampleCmpLevelZero(_74, float2(_5277, _5278), asfloat(_5256 ? asuint(mad(_4277, _5115, _4212)) : (_5255 ? asuint(_5215) : (_5254 ? asuint(_5174) : _5124)))).xxxx;
                                        float _5284 = _5283.x;
                                        _5285 = asuint(_5284);
                                        precise float _5287 = _5284 + asfloat(_5082);
                                        _5083 = asuint(_5287);
                                        if (_5252 >= _5002)
                                        {
                                            _8613 = false;
                                            break;
                                        }
                                        else
                                        {
                                            uint _5081 = _5080 + 1u;
                                            if (_5081 < 4096u)
                                            {
                                                _5080 = _5081;
                                                _5082 = _5083;
                                                _5084 = _5085;
                                                continue;
                                            }
                                            else
                                            {
                                                _8613 = true;
                                                break;
                                            }
                                        }
                                    }
                                    if (_8613)
                                    {
                                        _8603 = false;
                                        _8621 = _152;
                                        _8623 = _152;
                                        _8625 = _152;
                                        _8627 = _152;
                                        _8629 = _152;
                                        _8631 = _152;
                                        _8633 = _152;
                                        _8635 = _152;
                                        _8637 = _152;
                                        _8639 = _152;
                                        _8641 = _152;
                                        _8643 = _152;
                                        _8645 = _152;
                                        _8647 = _152;
                                        _8649 = _152;
                                        _8651 = _152;
                                        _8653 = _152;
                                        _8655 = _152;
                                        _8657 = _152;
                                        break;
                                    }
                                    _5290 = _5083;
                                    _5291 = _5285;
                                }
                                else
                                {
                                    _5290 = _5079;
                                    _5291 = _4516;
                                }
                                precise float _5299 = heap_view_19(_5014).SampleCmpLevelZero(_74, float2(_4945, _4946), asfloat(_4943)).xxxx.x + asfloat(_5290);
                                _5301 = asuint(_5299);
                                _5302 = _5290;
                                _5303 = _5291;
                            }
                            float _5304 = asfloat(_5301);
                            precise float _5305 = _5304 * _4529;
                            float _5308 = ((_5304 == 0.0f) || _4541) ? 0.0f : _5305;
                            float _5309 = asfloat(_4999);
                            precise float _5310 = _5308 * _5309;
                            bool _5311 = _5308 == 0.0f;
                            float _5316 = asfloat(_5000);
                            precise float _5317 = _5308 * _5316;
                            float _5322 = asfloat(_5001);
                            precise float _5323 = _5308 * _5322;
                            _8738 = _5077;
                            _8739 = _4584;
                            _8740 = _4586;
                            _8741 = _5302;
                            _8742 = asuint(_5002);
                            _8743 = _5303;
                            _8744 = _4943;
                            _8745 = asuint((_5311 || (_5309 == 0.0f)) ? 0.0f : _5310);
                            _8746 = asuint((_5311 || (_5316 == 0.0f)) ? 0.0f : _5317);
                            _8747 = asuint((_5311 || (_5322 == 0.0f)) ? 0.0f : _5323);
                        }
                        else
                        {
                            _8738 = _4581;
                            _8739 = _4584;
                            _8740 = _4586;
                            _8741 = _4521;
                            _8742 = _4523;
                            _8743 = _4516;
                            _8744 = _4943;
                            _8745 = _3473;
                            _8746 = _3473;
                            _8747 = _3473;
                        }
                        _5335 = _8738;
                        _5336 = _8739;
                        _5337 = _8740;
                        _5338 = _8741;
                        _5339 = _8742;
                        _5340 = _8743;
                        _5341 = _8744;
                        _5342 = _8745;
                        _5343 = _8746;
                        _5344 = _8747;
                    }
                    else
                    {
                        _5335 = _4367;
                        _5336 = _4419;
                        _5337 = _4501;
                        _5338 = _4521;
                        _5339 = _4523;
                        _5340 = _4516;
                        _5341 = _4460;
                        _5342 = _4429;
                        _5343 = _4427;
                        _5344 = _4468;
                    }
                    uint _8726;
                    uint _8731;
                    uint _8736;
                    if (_4524)
                    {
                        _8726 = _5342;
                        _8731 = _5343;
                        _8736 = _5344;
                    }
                    else
                    {
                        float _5345 = asfloat(_5340);
                        uint _8725;
                        uint _8730;
                        uint _8735;
                        if (4294967295u == (((1.0f < _5345) ? false : (!(0.0f > _5345))) ? ((abs(asfloat(_4505 ? _5337 : (_4504 ? _5341 : (_4503 ? _5336 : _5335)))) <= 0.5f) ? 4294967295u : 0u) : 0u))
                        {
                            float _5372 = asfloat(_5338);
                            float _5373 = asfloat(_5339);
                            float4 _5375 = heap_view_19(min(_ht_630__105_2144, NULL_SLOT)).SampleLevel(_73, float2(_5372, _5373), 0.0f);
                            uint _8724;
                            uint _8729;
                            uint _8734;
                            if (_5345 <= _5375.y)
                            {
                                uint _5418;
                                uint _5419;
                                uint _5420;
                                if (heap_view_19(min(_ht_630__105_1600, NULL_SLOT)).SampleLevel(_73, float2(_5372, _5373), 0.0f).x < _5345)
                                {
                                    float4 _5410 = heap_view_19(min(_ht_630__105_1344, NULL_SLOT)).SampleLevel(_68, float2(_5372, _5373), 0.0f);
                                    _5418 = asuint(_5410.x);
                                    _5419 = asuint(_5410.y);
                                    _5420 = asuint(_5410.z);
                                }
                                else
                                {
                                    _5418 = 1065353216u;
                                    _5419 = 1065353216u;
                                    _5420 = 1065353216u;
                                }
                                uint _8723;
                                uint _8728;
                                uint _8733;
                                if (_5345 >= _5375.x)
                                {
                                    float4 _5437 = heap_view_19(min(_ht_630__105_640, NULL_SLOT)).SampleCmpLevelZero(_74, float2(_5372, _5373), _5345).xxxx;
                                    float _5438 = _5437.x;
                                    float _5439 = asfloat(_5418);
                                    precise float _5440 = _5438 * _5439;
                                    bool _5441 = _5438 == 0.0f;
                                    float _5446 = asfloat(_5419);
                                    precise float _5447 = _5438 * _5446;
                                    float _5452 = asfloat(_5420);
                                    precise float _5453 = _5438 * _5452;
                                    _8723 = asuint((_5441 || (_5439 == 0.0f)) ? 0.0f : _5440);
                                    _8728 = asuint((_5441 || (_5446 == 0.0f)) ? 0.0f : _5447);
                                    _8733 = asuint((_5441 || (_5452 == 0.0f)) ? 0.0f : _5453);
                                }
                                else
                                {
                                    _8723 = _5418;
                                    _8728 = _5419;
                                    _8733 = _5420;
                                }
                                _8724 = _8723;
                                _8729 = _8728;
                                _8734 = _8733;
                            }
                            else
                            {
                                _8724 = 0u;
                                _8729 = 0u;
                                _8734 = 0u;
                            }
                            _8725 = _8724;
                            _8730 = _8729;
                            _8735 = _8734;
                        }
                        else
                        {
                            _8725 = _3473;
                            _8730 = _3473;
                            _8735 = _3473;
                        }
                        _8726 = _8725;
                        _8731 = _8730;
                        _8736 = _8735;
                    }
                    _8727 = _8726;
                    _8732 = _8731;
                    _8737 = _8736;
                }
                else
                {
                    _8727 = _3473;
                    _8732 = _3473;
                    _8737 = _3473;
                }
                _5461 = _8727;
                _5462 = _8732;
                _5463 = _8737;
            }
            uint _5464 = 1024u + _744;
            float _5472 = asfloat(heap_raw(_734).Load<uint>((min(((_5464 < _744) ? 1024u : _5464), 2147483584u) >> 2u) * 4 + 0));
            uint _5473 = 1028u + _744;
            uint _5490 = _ht_630__105_192;
            bool _5492 = (_5490 >> 31u) != 0u;
            uint _5495 = min((_5492 ? HEAP_VIEW_SLOT : _5490), NULL_SLOT);
            uint _5505 = _hs_630__105_192;
            uint _5506 = 8u + _5505;
            float _5513 = asfloat(heap_raw(_5495).Load<uint>((min(((_5506 < _5505) ? 8u : _5506), 2147483584u) >> 2u) * 4 + 0));
            uint _5514 = 1996u + _744;
            uint _5523 = 2000u + _744;
            uint _5532 = 2004u + _744;
            float _5540 = asfloat(heap_raw(_734).Load<uint>((min(((_5532 < _744) ? 2004u : _5532), 2147483584u) >> 2u) * 4 + 0));
            float _5542 = mad(_5540, _2389, asfloat(heap_raw(_734).Load<uint>((min(((_5514 < _744) ? 1996u : _5514), 2147483584u) >> 2u) * 4 + 0)));
            float _5543 = mad(_5540, _2382, asfloat(heap_raw(_734).Load<uint>((min(((_5523 < _744) ? 2000u : _5523), 2147483584u) >> 2u) * 4 + 0)));
            float _5544 = log2(mad(asfloat(heap_raw(_734).Load<uint>((min(((_5473 < _744) ? 1028u : _5473), 2147483584u) >> 2u) * 4 + 0)), _1551, 1.0f));
            float4 _5559 = heap_view_27(min(_ht_630__105_992, NULL_SLOT)).SampleLevel(_68, float3(_5542, _5543, 0.0f), 0.0f);
            float4 _5577 = heap_view_27(min(_ht_630__105_1152, NULL_SLOT)).SampleLevel(_68, float3(_5542, _5543, 0.0f), 0.0f);
            float _5579 = _5577.x;
            float _5580 = _5577.y;
            float _5581 = _5577.z;
            precise float _5582 = 0.00012500000593718141317367553710938f * _1561;
            bool _5584 = _1561 == 0.0f;
            precise float _5586 = _5472 * _5544;
            float _5590 = ((_5472 == 0.0f) || (_5544 == 0.0f)) ? 0.0f : _5586;
            precise float _5591 = 0.25f * log2(_5582);
            float4 _5608 = heap_view_39(min(_ht_630__105_2848, NULL_SLOT)).SampleLevel(_68, exp2(_5591), 0.0f);
            float _5609 = _5608.x;
            float _5610 = _5608.y;
            float _5611 = _5608.z;
            float4 _5619 = asfloat(uint4(_152, _152, _152, heap_raw(_129).Load<uint>(((min((_128 + 2144u), 2147483584u) >> 2u) + 3u) * 4 + 0)));
            float _5620 = _5619.w;
            uint _5628 = _ht_630__104_0;
            bool _5630 = (_5628 >> 31u) != 0u;
            uint _5633 = min((_5630 ? HEAP_VIEW_SLOT : _5628), NULL_SLOT);
            uint _5643 = _hs_630__104_0;
            uint _5644 = 328u + _5643;
            uint _5653 = 332u + _5643;
            uint _5662 = 336u + _5643;
            precise float _5671 = _5620 * _1561;
            float _5675 = clamp(((_5620 == 0.0f) || _5584) ? 0.0f : _5671, 0.0f, 1.0f);
            precise float _5676 = asfloat(heap_raw(_5633).Load<uint>((min(((_5662 < _5643) ? 336u : _5662), 2147483584u) >> 2u) * 4 + 0)) + (-1.0f);
            precise float _5677 = asfloat(heap_raw(_5633).Load<uint>((min(((_5653 < _5643) ? 332u : _5653), 2147483584u) >> 2u) * 4 + 0)) + (-1.0f);
            precise float _5678 = asfloat(heap_raw(_5633).Load<uint>((min(((_5644 < _5643) ? 328u : _5644), 2147483584u) >> 2u) * 4 + 0)) + (-1.0f);
            float _5679 = asfloat(_3451);
            precise float _5681 = _5559.y - _5580;
            precise float _5682 = _5559.x - _5579;
            precise float _5683 = 0.886227548122406005859375f * _5580;
            precise float _5685 = _5559.z - _5581;
            precise float _5686 = 0.886227548122406005859375f * _5579;
            precise float _5687 = 0.886227548122406005859375f * _5681;
            precise float _5688 = 0.886227548122406005859375f * _5682;
            precise float _5689 = _5513 * _5683;
            bool _5690 = _5513 == 0.0f;
            precise float _5694 = 0.886227548122406005859375f * _5581;
            precise float _5695 = 0.886227548122406005859375f * _5685;
            precise float _5696 = _5513 * _5687;
            precise float _5700 = _5513 * _5686;
            precise float _5704 = _5513 * _5688;
            precise float _5708 = _5513 * _5694;
            float _5712 = mad((_5690 || (_5687 == 0.0f)) ? 0.0f : _5696, _5675, (_5690 || (_5683 == 0.0f)) ? 0.0f : _5689);
            precise float _5713 = _5513 * _5695;
            float _5717 = mad((_5690 || (_5688 == 0.0f)) ? 0.0f : _5704, _5675, (_5690 || (_5686 == 0.0f)) ? 0.0f : _5700);
            uint _5727 = _ht_630__105_352;
            bool _5729 = (_5727 >> 31u) != 0u;
            uint _5732 = min((_5729 ? HEAP_VIEW_SLOT : _5727), NULL_SLOT);
            uint _5742 = _hs_630__105_352;
            uint _5743 = 240u + _5742;
            float _5750 = asfloat(heap_raw(_5732).Load<uint>((min(((_5743 < _5742) ? 240u : _5743), 2147483584u) >> 2u) * 4 + 0));
            uint _5751 = 144u + _5742;
            float _5758 = asfloat(heap_raw(_5732).Load<uint>((min(((_5751 < _5742) ? 144u : _5751), 2147483584u) >> 2u) * 4 + 0));
            uint _5759 = 148u + _5742;
            float _5767 = asfloat(heap_raw(_5732).Load<uint>((min(((_5759 < _5742) ? 148u : _5759), 2147483584u) >> 2u) * 4 + 0));
            uint _5768 = 152u + _5742;
            float _5776 = asfloat(heap_raw(_5732).Load<uint>((min(((_5768 < _5742) ? 152u : _5768), 2147483584u) >> 2u) * 4 + 0));
            precise float _5777 = _5712 * _3472;
            float _5780 = ((_5712 == 0.0f) || _3999) ? 0.0f : _5777;
            float _5782 = mad((_5690 || (_5695 == 0.0f)) ? 0.0f : _5713, _5675, (_5690 || (_5694 == 0.0f)) ? 0.0f : _5708);
            precise float _5783 = _5717 * _3472;
            float _5786 = ((_5717 == 0.0f) || _3999) ? 0.0f : _5783;
            precise float _5789 = asfloat(_5461) - _4001;
            precise float _5791 = asfloat(_5462) - _4001;
            precise float _5792 = _5780 * _5780;
            precise float _5793 = _5782 * _3472;
            float _5796 = ((_5782 == 0.0f) || _3999) ? 0.0f : _5793;
            precise float _5799 = asfloat(_5463) - _4001;
            float _5800 = mad(_1341, _5789, _4001);
            float _5801 = mad(_1341, _5791, _4001);
            float _5804 = sqrt(mad(_5796, _5796, mad(_5786, _5786, _5792)));
            float _5805 = mad(_1341, _5799, _4001);
            uint _5909;
            uint _5910;
            uint _5911;
            if (1.0f > _5590)
            {
                float _5813 = asfloat(heap_raw(_5495).Load<uint>((min(_5505, 2147483584u) >> 2u) * 4 + 0));
                uint _5814 = 1012u + _744;
                precise float _5825 = 1.0f / float(asuint(asfloat(heap_raw(_734).Load<uint>((min(((_5814 < _744) ? 1012u : _5814), 2147483584u) >> 2u) * 4 + 0))));
                precise float _5826 = _5590 - _5825;
                precise float _5828 = (-0.949999988079071044921875f) + _5590;
                precise float _5834 = 19.999996185302734375f * _5828;
                float _5836 = clamp(_5834, 0.0f, 1.0f);
                float4 _5851 = heap_view_31(min(_ht_630__105_2528, NULL_SLOT)).SampleLevel(_68, float3(_524, _507, ((asuint(_5826) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _5826)), 0.0f);
                precise float _5856 = 0.886227548122406005859375f * _5851.z;
                precise float _5858 = 0.886227548122406005859375f * _5851.y;
                precise float _5860 = 0.886227548122406005859375f * _5851.x;
                float _5865 = ((asuint(_5856) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _5856);
                float _5869 = ((asuint(_5858) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _5858);
                float _5873 = ((asuint(_5860) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _5860);
                precise float _5874 = (-0.0f) - _5813;
                precise float _5876 = _5813 * _5865;
                bool _5877 = _5813 == 0.0f;
                precise float _5882 = _5813 * _5869;
                precise float _5887 = _5813 * _5873;
                float _5891 = mad(mad(_5874, _5865, _5782), _5836, (_5877 || (_5865 == 0.0f)) ? 0.0f : _5876);
                float _5892 = mad(mad(_5874, _5869, _5712), _5836, (_5877 || (_5869 == 0.0f)) ? 0.0f : _5882);
                float _5893 = mad(mad(_5874, _5873, _5717), _5836, (_5877 || (_5873 == 0.0f)) ? 0.0f : _5887);
                precise float _5894 = _5891 * _3472;
                precise float _5899 = _5892 * _3472;
                precise float _5904 = _5893 * _3472;
                _5909 = asuint(((_5892 == 0.0f) || _3999) ? 0.0f : _5899);
                _5910 = asuint(((_5893 == 0.0f) || _3999) ? 0.0f : _5904);
                _5911 = asuint(((_5891 == 0.0f) || _3999) ? 0.0f : _5894);
            }
            else
            {
                _5909 = asuint(_5780);
                _5910 = asuint(_5786);
                _5911 = asuint(_5796);
            }
            float _5912 = asfloat(_3782);
            float _5913 = asfloat(_3781);
            float _5914 = asfloat(_3780);
            float _5921 = (((_3782 | _3781) & 2147483647u) == 0u) ? asfloat(_3782 & _3781) : max(_5912, _5913);
            uint _5923 = asuint(_5921);
            uint _5933 = min((_128 + 1104u), 2147483584u) >> 2u;
            float3 _5943 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_5933 << 2u)));
            float _5944 = _5943.x;
            float _5945 = _5943.y;
            float _5946 = _5943.z;
            uint _5950 = min((_128 + 2368u), 2147483584u) >> 2u;
            float4 _5958 = asfloat(uint4(_152, _152, heap_raw(_129).Load<uint>((_5950 + 2u) * 4 + 0), heap_raw(_129).Load<uint>((_5950 + 3u) * 4 + 0)));
            float3 _5969 = asfloat(uint3(_152, _152, heap_raw(_129).Load<uint>(((min((_128 + 2576u), 2147483584u) >> 2u) + 2u) * 4 + 0)));
            float _5970 = _5969.z;
            precise float _5972 = mad(_5958.z, (((_5923 | _3780) & 2147483647u) == 0u) ? asfloat(_5923 & _3780) : max(_5921, _5914), -1.0f) * (-2.0f);
            float _5973 = clamp(_5972, 0.0f, 1.0f);
            precise float _5974 = _5973 * _3466;
            float _5978 = ((_5973 == 0.0f) || (_3466 == 0.0f)) ? 0.0f : _5974;
            precise float _5980 = (-0.0f) - _5978;
            float _5981 = mad(_5980, _5978, 1.0f);
            precise float _5984 = 1.5f * log2(mad(_1383, _5978, mad(_5978, _5978, 1.0f)));
            precise float _5986 = 1.0f / exp2(_5984);
            float _5987 = asfloat(_2368);
            precise float _5988 = _5970 * _5987;
            bool _5990 = _5987 == 0.0f;
            float _5992 = ((_5970 == 0.0f) || _5990) ? 0.0f : _5988;
            float _5993 = asfloat(_5910);
            precise float _5994 = _5992 * _5993;
            bool _5995 = _5992 == 0.0f;
            float _5998 = (_5995 || (_5993 == 0.0f)) ? 0.0f : _5994;
            float _5999 = asfloat(_5909);
            precise float _6000 = _5992 * _5999;
            float _6003 = (_5995 || (_5999 == 0.0f)) ? 0.0f : _6000;
            float _6004 = asfloat(_5911);
            precise float _6005 = _5992 * _6004;
            float _6008 = (_5995 || (_6004 == 0.0f)) ? 0.0f : _6005;
            precise float _6009 = _5981 * _5986;
            precise float _6014 = _1945 * _6003;
            bool _6015 = _1945 == 0.0f;
            precise float _6019 = _1945 * _6008;
            precise float _6023 = _1945 * _5998;
            precise float _6027 = 0.079577468335628509521484375f * (((_5981 == 0.0f) || (_5986 == 0.0f)) ? 0.0f : _6009);
            uint _6053;
            uint _6054;
            uint _6055;
            if (0.0f < _3497)
            {
                precise float _6029 = 0.3125f * (_3458 ? ((_3462 || (_3498 == 0.0f)) ? 0.0f : _3499) : _3498);
                float4 _6032 = heap_view_19(_1366).SampleLevel(_68, float2(_6029, _1450), 0.0f);
                float _6034 = _6032.x;
                float _6035 = _6032.y;
                float _6036 = _6032.z;
                precise float _6037 = _6034 * _3497;
                bool _6039 = _3497 == 0.0f;
                precise float _6043 = _6035 * _3497;
                precise float _6048 = _6036 * _3497;
                _6053 = asuint(((_6036 == 0.0f) || _6039) ? 0.0f : _6048);
                _6054 = asuint(((_6034 == 0.0f) || _6039) ? 0.0f : _6037);
                _6055 = asuint(((_6035 == 0.0f) || _6039) ? 0.0f : _6043);
            }
            else
            {
                _6053 = 0u;
                _6054 = 0u;
                _6055 = 0u;
            }
            bool _6056 = 0.0f < _3509;
            precise float _6057 = 1.25f * _1588;
            float _6059 = clamp(_6057, 0.0f, 1.0f);
            precise float _6060 = _1462 * _3509;
            bool _6062 = _3509 == 0.0f;
            precise float _6065 = _1466 * _3509;
            precise float _6069 = _1470 * _3509;
            float _6073 = asfloat(_6054);
            float _6076 = asfloat(_6055);
            float _6079 = asfloat(_6053);
            precise float _6082 = _2382 * _2382;
            precise float _6083 = _5946 * _4004;
            bool _6085 = _4004 == 0.0f;
            float _6087 = ((_5946 == 0.0f) || _6085) ? 0.0f : _6083;
            precise float _6088 = 1.0f - _4004;
            precise float _6089 = _5945 * _4004;
            float _6092 = ((_5945 == 0.0f) || _6085) ? 0.0f : _6089;
            precise float _6094 = _6092 * _5610;
            float _6098 = ((_6092 == 0.0f) || (_5610 == 0.0f)) ? 0.0f : _6094;
            precise float _6100 = _5750 * _6098;
            bool _6101 = _5750 == 0.0f;
            float _6104 = (_6101 || (_6098 == 0.0f)) ? 0.0f : _6100;
            uint _6108 = min((_128 + 2176u), 2147483584u) >> 2u;
            float3 _6118 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load3(_6108 << 2u)));
            uint _6135 = min((_128 + 2224u), 2147483584u) >> 2u;
            float4 _6148 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_6135 << 2u)));
            uint _6156 = min((_128 + 2240u), 2147483584u) >> 2u;
            float4 _6169 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_6156 << 2u)));
            float _6172 = _6169.z;
            precise float _6175 = 1.0f / asfloat(uint3(_152, _152, heap_raw(_129).Load<uint>(((min((_128 + 2208u), 2147483584u) >> 2u) + 2u) * 4 + 0))).z;
            precise float _6178 = _6169.w - _6172;
            precise float _6181 = _1561 * _6175;
            precise float _6186 = 1.0f + log2((_5584 || (_6175 == 0.0f)) ? 0.0f : _6181);
            precise float _6187 = _5958.w + _6186;
            float4 _6207 = heap_view_19(min(_ht_630__105_2112, NULL_SLOT)).SampleLevel(_71, float2(mad(_6148.z, _1560, _6148.x), mad(_6148.w, _1559, _6148.y)), ((asuint(_6187) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _6187));
            uint _6215 = min((_128 + 2192u), 2147483584u) >> 2u;
            float4 _6226 = asfloat(uint4(_152, heap_raw(_129).Load<uint>((_6215 + 1u) * 4 + 0), heap_raw(_129).Load<uint>((_6215 + 2u) * 4 + 0), heap_raw(_129).Load<uint>((_6215 + 3u) * 4 + 0)));
            float _6229 = _6226.w;
            uint _6233 = min((_128 + 2256u), 2147483584u) >> 2u;
            float4 _6246 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_6233 << 2u)));
            float _6249 = _6246.z;
            float _6250 = _6246.w;
            uint _6254 = min((_128 + 2880u), 2147483584u) >> 2u;
            float4 _6265 = asfloat(uint4(_152, heap_raw(_129).Load<uint>((_6254 + 1u) * 4 + 0), heap_raw(_129).Load<uint>((_6254 + 2u) * 4 + 0), heap_raw(_129).Load<uint>((_6254 + 3u) * 4 + 0)));
            precise float _6269 = _4004 + (-0.5f);
            precise float _6270 = _6269 * 2.0f;
            float _6271 = clamp(_6270, 0.0f, 1.0f);
            precise float _6272 = _5944 * _4004;
            float _6275 = ((_5944 == 0.0f) || _6085) ? 0.0f : _6272;
            float _6276 = mad(_6271, _6056 ? mad(((_1462 == 0.0f) || _6062) ? 0.0f : _6060, _6059, _6073) : _6073, _6027);
            float _6277 = mad(_6271, _6056 ? mad(((_1466 == 0.0f) || _6062) ? 0.0f : _6065, _6059, _6076) : _6076, _6027);
            float _6278 = mad(_6271, _6056 ? mad(((_1470 == 0.0f) || _6062) ? 0.0f : _6069, _6059, _6079) : _6079, _6027);
            precise float _6279 = _6275 * _5609;
            float _6283 = ((_6275 == 0.0f) || (_5609 == 0.0f)) ? 0.0f : _6279;
            float _6284 = mad(0.5f, _6088, _4004);
            precise float _6285 = _5750 * _6283;
            float _6288 = (_6101 || (_6283 == 0.0f)) ? 0.0f : _6285;
            precise float _6289 = _6284 * _1456;
            float _6293 = ((_6284 == 0.0f) || (_1456 == 0.0f)) ? 0.0f : _6289;
            precise float _6295 = _6293 * _5804;
            float _6299 = ((_6293 == 0.0f) || (_5804 == 0.0f)) ? 0.0f : _6295;
            precise float _6300 = 1.0f - mad(_6226.z, _1561, _6226.y);
            float _6302 = mad(_6178, clamp(mad(sqrt(mad(_2381, _2381, mad(_2389, _2389, _6082))), _6169.x, _6169.y), 0.0f, 1.0f), _6172);
            float _6303 = log2(clamp(_6300, 0.0f, 1.0f));
            precise float _6304 = _6087 * _5611;
            float _6308 = ((_6087 == 0.0f) || (_5611 == 0.0f)) ? 0.0f : _6304;
            precise float _6309 = _5750 * _6308;
            float _6312 = (_6101 || (_6308 == 0.0f)) ? 0.0f : _6309;
            precise float _6314 = _6288 * _6276;
            precise float _6319 = _6104 * _6277;
            precise float _6324 = _6229 * _6303;
            precise float _6329 = _6312 * _6278;
            precise float _6334 = _5758 * _6299;
            bool _6336 = _6299 == 0.0f;
            precise float _6339 = _5767 * _6299;
            float _6343 = exp2(((_6229 == 0.0f) || (_6303 == 0.0f)) ? 0.0f : _6324);
            float _6344 = mad(_6118.z, _6207.z, _6265.w);
            float _6345 = mad(_6118.x, _6207.x, _6265.y);
            float _6346 = mad(_6118.y, _6207.y, _6265.z);
            precise float _6347 = _6343 * _6344;
            bool _6348 = _6343 == 0.0f;
            float _6351 = (_6348 || (_6344 == 0.0f)) ? 0.0f : _6347;
            precise float _6352 = _6343 * _6345;
            float _6355 = (_6348 || (_6345 == 0.0f)) ? 0.0f : _6352;
            precise float _6356 = _6343 * _6346;
            float _6359 = (_6348 || (_6346 == 0.0f)) ? 0.0f : _6356;
            precise float _6360 = _5776 * _6299;
            precise float _6364 = _6355 * _6302;
            bool _6366 = _6302 == 0.0f;
            float _6368 = ((_6355 == 0.0f) || _6366) ? 0.0f : _6364;
            precise float _6369 = _6359 * _6302;
            float _6372 = ((_6359 == 0.0f) || _6366) ? 0.0f : _6369;
            precise float _6373 = _6351 * _6302;
            float _6376 = ((_6351 == 0.0f) || _6366) ? 0.0f : _6373;
            uint _6397;
            if (_6249 == (-1.0f))
            {
                _6397 = 1065353216u;
            }
            else
            {
                precise float _6377 = _1559 - _6246.y;
                precise float _6378 = _1560 - _6246.x;
                precise float _6379 = 1.0f - _6250;
                precise float _6380 = _6377 * _6377;
                precise float _6383 = 1.0f / _6379;
                precise float _6384 = (-0.0f) - _6250;
                float _6385 = mad(_6249, sqrt(mad(_6378, _6378, _6380)), _6384);
                precise float _6386 = _6385 * _6383;
                float _6391 = clamp(((_6385 == 0.0f) || (_6383 == 0.0f)) ? 0.0f : _6386, 0.0f, 1.0f);
                precise float _6392 = (-2.0f) * _6391;
                precise float _6393 = _6392 + 3.0f;
                precise float _6394 = _6391 * _6391;
                _6397 = asuint(mad(_6394, _6393, 9.9999997473787516355514526367188e-05f));
            }
            precise float _6398 = (((_6288 == 0.0f) || (_6276 == 0.0f)) ? 0.0f : _6314) + (((_5758 == 0.0f) || _6336) ? 0.0f : _6334);
            precise float _6399 = (-0.25f) + _4004;
            float _6401 = asfloat(_6397);
            precise float _6402 = _6368 * _6401;
            bool _6404 = _6401 == 0.0f;
            float _6406 = ((_6368 == 0.0f) || _6404) ? 0.0f : _6402;
            precise float _6407 = _6372 * _6401;
            float _6410 = ((_6372 == 0.0f) || _6404) ? 0.0f : _6407;
            precise float _6412 = (((_6104 == 0.0f) || (_6277 == 0.0f)) ? 0.0f : _6319) + (((_5767 == 0.0f) || _6336) ? 0.0f : _6339);
            precise float _6413 = (((_6312 == 0.0f) || (_6278 == 0.0f)) ? 0.0f : _6329) + (((_5776 == 0.0f) || _6336) ? 0.0f : _6360);
            precise float _6414 = _2015 * _5800;
            bool _6416 = _5800 == 0.0f;
            float _6418 = ((_2015 == 0.0f) || _6416) ? 0.0f : _6414;
            precise float _6419 = _5800 * _6398;
            float _6423 = asfloat(_3995 ? _3473 : 1065353216u);
            precise float _6424 = _6423 * _6406;
            bool _6425 = _6423 == 0.0f;
            bool _6426 = _6406 == 0.0f;
            precise float _6429 = _6423 * _6410;
            bool _6430 = _6410 == 0.0f;
            precise float _6433 = _6406 * _5987;
            precise float _6436 = _6410 * _5987;
            precise float _6439 = 1.33333337306976318359375f * _6399;
            float _6441 = clamp(_6439, 0.0f, 1.0f);
            precise float _6442 = _6376 * _6401;
            float _6445 = ((_6376 == 0.0f) || _6404) ? 0.0f : _6442;
            float _6447 = mad((_6426 || _5990) ? 0.0f : _6433, _6423, (_6015 || (_5998 == 0.0f)) ? 0.0f : _6023);
            float _6448 = mad((_6430 || _5990) ? 0.0f : _6436, _6423, (_6015 || (_6003 == 0.0f)) ? 0.0f : _6014);
            precise float _6449 = _6418 * _6441;
            bool _6451 = _6441 == 0.0f;
            float _6453 = ((_6418 == 0.0f) || _6451) ? 0.0f : _6449;
            uint _6455 = 1224u + _280;
            float _6463 = asfloat(heap_raw(_270).Load<uint>((min(((_6455 < _280) ? 1224u : _6455), 2147483584u) >> 2u) * 4 + 0));
            precise float _6465 = _2011 * _5805;
            bool _6467 = _5805 == 0.0f;
            float _6469 = ((_2011 == 0.0f) || _6467) ? 0.0f : _6465;
            precise float _6470 = _2007 * _5801;
            bool _6472 = _5801 == 0.0f;
            float _6474 = ((_2007 == 0.0f) || _6472) ? 0.0f : _6470;
            precise float _6475 = _6423 * _6445;
            bool _6476 = _6445 == 0.0f;
            precise float _6479 = _5801 * _6412;
            precise float _6483 = _5805 * _6413;
            precise float _6487 = _6445 * _5987;
            float _6491 = asfloat(_3440);
            precise float _6492 = _6447 * _6491;
            precise float _6497 = _6474 * _6441;
            float _6500 = ((_6474 == 0.0f) || _6451) ? 0.0f : _6497;
            precise float _6502 = _6469 * _6441;
            float _6505 = ((_6469 == 0.0f) || _6451) ? 0.0f : _6502;
            float _6507 = mad((_6476 || _5990) ? 0.0f : _6487, _6423, (_6015 || (_6008 == 0.0f)) ? 0.0f : _6019);
            precise float _6512 = asfloat(_3448) + _6491;
            float _6513 = asfloat(_3439);
            precise float _6514 = _6448 * _6513;
            precise float _6520 = asfloat(_3445) + _6513;
            float _6522 = asfloat(_3438);
            precise float _6523 = _6507 * _6522;
            float _6528 = min(_6453, 0.0f);
            bool _6536 = (asuint(_6463) & 2147483647u) > 2139095040u;
            float _6541 = asfloat((((asuint(_6453) & 2147483647u) > 2139095040u) || _6536) ? asuint(min(_6528, _6463)) : asuint(max(_6528, min(max(_6453, 0.0f), _6463))));
            float _6542 = min(_6500, 0.0f);
            float _6553 = asfloat((((asuint(_6500) & 2147483647u) > 2139095040u) || _6536) ? asuint(min(_6542, _6463)) : asuint(max(_6542, min(max(_6500, 0.0f), _6463))));
            float _6554 = min(_6505, 0.0f);
            float _6565 = asfloat((((asuint(_6505) & 2147483647u) > 2139095040u) || _6536) ? asuint(min(_6554, _6463)) : asuint(max(_6554, min(max(_6505, 0.0f), _6463))));
            precise float _6567 = asfloat(_3444) + _6522;
            precise float _6569 = _6541 * _5987;
            precise float _6574 = _6553 * _5987;
            precise float _6578 = _6565 * _5987;
            float _6583 = mad(((_6541 == 0.0f) || _5990) ? 0.0f : _6569, _6423, mad(mad(mad((_6416 || (_6398 == 0.0f)) ? 0.0f : _6419, mad(_5678, _5679, 1.0f), (_6425 || _6426) ? 0.0f : _6424), _5987, _5998), _5912, ((_6447 == 0.0f) || (_6491 == 0.0f)) ? 0.0f : _6492));
            precise float _6584 = _1549 + _1528;
            _1488 = asuint(_6584);
            precise float _6585 = _6512 + _5912;
            uint _6586 = asuint(_6585);
            precise float _6587 = _6520 + _5913;
            uint _6588 = asuint(_6587);
            precise float _6589 = _6567 + _5914;
            uint _6590 = asuint(_6589);
            float _6591 = asfloat(_1161);
            float _6594 = mad(((_6553 == 0.0f) || _5990) ? 0.0f : _6574, _6423, mad(mad(mad((_6472 || (_6412 == 0.0f)) ? 0.0f : _6479, mad(_5677, _5679, 1.0f), (_6425 || _6430) ? 0.0f : _6429), _5987, _6003), _5913, ((_6448 == 0.0f) || (_6513 == 0.0f)) ? 0.0f : _6514));
            float _6595 = mad(((_6565 == 0.0f) || _5990) ? 0.0f : _6578, _6423, mad(mad(mad((_6467 || (_6413 == 0.0f)) ? 0.0f : _6483, mad(_5676, _5679, 1.0f), (_6425 || _6476) ? 0.0f : _6475), _5987, _6008), _5914, ((_6507 == 0.0f) || (_6522 == 0.0f)) ? 0.0f : _6523));
            float _6602 = (((_6586 | _6588) & 2147483647u) == 0u) ? asfloat(_6586 & _6588) : max(_6585, _6587);
            uint _6604 = asuint(_6602);
            float _6610 = (((_6604 | _6590) & 2147483647u) == 0u) ? asfloat(_6604 & _6590) : max(_6602, _6589);
            uint _6611 = asuint(_6610);
            float _6612 = asfloat(_3779);
            float _6621 = (((897988541u | _3779) & 2147483647u) == 0u) ? asfloat(897988541u & _3779) : max(9.9999999747524270787835121154785e-07f, _6612);
            float _6622 = asfloat(_3778);
            float _6629 = (((897988541u | _3778) & 2147483647u) == 0u) ? asfloat(897988541u & _3778) : max(9.9999999747524270787835121154785e-07f, _6622);
            float _6630 = asfloat(_3777);
            float _6637 = (((897988541u | _3777) & 2147483647u) == 0u) ? asfloat(897988541u & _3777) : max(9.9999999747524270787835121154785e-07f, _6630);
            if ((_6591 < _6584) ? (!(_1528 < _6591)) : true)
            {
                _1498 = _1497;
                _1500 = _1499;
                _1502 = _1501;
                _1504 = _1503;
                _1516 = _1515;
                _1518 = _1517;
                _1520 = _1519;
            }
            else
            {
                precise float _6640 = _6591 - _1528;
                precise float _6641 = 1.0f / _6621;
                precise float _6642 = (-1.44269502162933349609375f) * _6640;
                precise float _6643 = 1.0f / _6629;
                precise float _6644 = _6642 * _6612;
                bool _6645 = _6642 == 0.0f;
                precise float _6649 = _6642 * _6622;
                precise float _6653 = _6642 * _6630;
                precise float _6657 = 1.0f / _6637;
                float _6658 = exp2((_6645 || (_6612 == 0.0f)) ? 0.0f : _6644);
                float _6659 = exp2((_6645 || (_6622 == 0.0f)) ? 0.0f : _6649);
                float _6660 = exp2((_6645 || (_6630 == 0.0f)) ? 0.0f : _6653);
                precise float _6661 = 1.0f - _6658;
                precise float _6662 = 1.0f - _6659;
                precise float _6663 = _6661 * _6583;
                float _6667 = ((_6661 == 0.0f) || (_6583 == 0.0f)) ? 0.0f : _6663;
                float _6668 = asfloat(_1505);
                precise float _6669 = _6658 * _6668;
                precise float _6675 = 1.0f - _6660;
                precise float _6676 = _6662 * _6594;
                float _6680 = ((_6662 == 0.0f) || (_6594 == 0.0f)) ? 0.0f : _6676;
                precise float _6681 = _6667 * _6641;
                precise float _6686 = _6675 * _6595;
                float _6690 = ((_6675 == 0.0f) || (_6595 == 0.0f)) ? 0.0f : _6686;
                precise float _6691 = _6680 * _6643;
                float _6696 = asfloat(_1510);
                precise float _6697 = _6660 * _6696;
                precise float _6706 = _6690 * _6657;
                float _6711 = asfloat(_1508);
                precise float _6712 = _6659 * _6711;
                _1498 = asuint(mad(((_6667 == 0.0f) || (_6641 == 0.0f)) ? 0.0f : _6681, _6668, asfloat(_1481)));
                _1500 = 1u;
                _1502 = asuint(mad(((_6680 == 0.0f) || (_6643 == 0.0f)) ? 0.0f : _6691, _6711, asfloat(_1483)));
                _1504 = asuint(mad(((_6690 == 0.0f) || (_6657 == 0.0f)) ? 0.0f : _6706, _6696, asfloat(_1485)));
                _1516 = asuint(((_6660 == 0.0f) || (_6696 == 0.0f)) ? 0.0f : _6697);
                _1518 = asuint(((_6658 == 0.0f) || (_6668 == 0.0f)) ? 0.0f : _6669);
                _1520 = asuint(((_6659 == 0.0f) || (_6711 == 0.0f)) ? 0.0f : _6712);
            }
            precise float _6724 = (-1.44269502162933349609375f) * _1549;
            precise float _6725 = 1.0f / _6629;
            precise float _6727 = 1.0f + asfloat(_1526);
            _1527 = asuint(_6727);
            precise float _6728 = _6724 * _6612;
            bool _6729 = _6724 == 0.0f;
            precise float _6733 = _6724 * _6622;
            precise float _6737 = _6724 * _6630;
            precise float _6741 = 1.0f / _6637;
            float _6742 = exp2((_6729 || (_6612 == 0.0f)) ? 0.0f : _6728);
            float _6743 = exp2((_6729 || (_6630 == 0.0f)) ? 0.0f : _6737);
            float _6744 = exp2((_6729 || (_6622 == 0.0f)) ? 0.0f : _6733);
            precise float _6745 = 1.0f / _6621;
            precise float _6746 = 1.0f - _6742;
            precise float _6747 = 1.0f - _6743;
            precise float _6748 = 1.0f - _6744;
            precise float _6749 = _6746 * _6583;
            float _6753 = ((_6746 == 0.0f) || (_6583 == 0.0f)) ? 0.0f : _6749;
            precise float _6754 = _6747 * _6595;
            float _6758 = ((_6747 == 0.0f) || (_6595 == 0.0f)) ? 0.0f : _6754;
            precise float _6759 = 1.0f / _1178;
            precise float _6760 = _6748 * _6594;
            float _6764 = ((_6748 == 0.0f) || (_6594 == 0.0f)) ? 0.0f : _6760;
            precise float _6765 = _6753 * _6745;
            float _6769 = ((_6753 == 0.0f) || (_6745 == 0.0f)) ? 0.0f : _6765;
            uint _6770 = asuint(_6769);
            precise float _6771 = _6758 * _6741;
            float _6775 = ((_6758 == 0.0f) || (_6741 == 0.0f)) ? 0.0f : _6771;
            uint _6776 = asuint(_6775);
            precise float _6777 = _6764 * _6725;
            float _6781 = ((_6764 == 0.0f) || (_6725 == 0.0f)) ? 0.0f : _6777;
            uint _6782 = asuint(_6781);
            float _6783 = asfloat(_1505);
            _1482 = asuint(mad(_6769, _6783, asfloat(_1481)));
            precise float _6786 = _6742 * _6783;
            float _6790 = ((_6742 == 0.0f) || (_6783 == 0.0f)) ? 0.0f : _6786;
            _1507 = asuint(_6790);
            float _6791 = asfloat(_1495);
            precise float _6792 = _1528 - _6791;
            float _6793 = asfloat(_1510);
            _1486 = asuint(mad(_6775, _6793, asfloat(_1485)));
            float _6802 = (((_6770 | _6782) & 2147483647u) == 0u) ? asfloat(_6770 & _6782) : max(_6769, _6781);
            uint _6804 = asuint(_6802);
            float _6810 = (((_6804 | _6776) & 2147483647u) == 0u) ? asfloat(_6804 & _6776) : max(_6802, _6775);
            uint _6811 = asuint(_6810);
            float _6812 = asfloat(_1508);
            _1484 = asuint(mad(_6781, _6812, asfloat(_1483)));
            precise float _6815 = _6790 * _6790;
            precise float _6816 = _6584 * _6759;
            bool _6817 = _6584 == 0.0f;
            float _6821 = clamp((_6817 || (_6759 == 0.0f)) ? 0.0f : _6816, 0.0f, 1.0f);
            precise float _6822 = _6744 * _6812;
            float _6826 = ((_6744 == 0.0f) || (_6812 == 0.0f)) ? 0.0f : _6822;
            _1509 = asuint(_6826);
            float _6835 = (((730643660u | _6811) & 2147483647u) == 0u) ? asfloat(730643660u & _6811) : max(9.9999999600419720025001879548654e-13f, _6810);
            precise float _6836 = _6743 * _6793;
            float _6840 = ((_6743 == 0.0f) || (_6793 == 0.0f)) ? 0.0f : _6836;
            _1511 = asuint(_6840);
            precise float _6841 = _6815 * _6815;
            _1494 = asuint(mad(_6835, _1528, asfloat(_1493)));
            precise float _6845 = _6835 + asfloat(_1489);
            _1490 = asuint(_6845);
            _1496 = asuint(mad(_6841, _6792, _6791));
            uint _7089;
            if (1.0f > _6821)
            {
                precise float _6848 = _1260 + (-1.0f);
                uint _6852 = min((_128 + 2464u), 2147483584u) >> 2u;
                float4 _6865 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_6852 << 2u)));
                float _6866 = _6865.x;
                float _6867 = _6865.y;
                float _6869 = _6865.w;
                uint _6873 = min((_128 + 2480u), 2147483584u) >> 2u;
                float4 _6886 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load4(_6873 << 2u)));
                float _6893 = _6886.w;
                float3 _6902 = asfloat(uint3(_152, _152, heap_raw(_129).Load<uint>(((min((_128 + 2496u), 2147483584u) >> 2u) + 2u) * 4 + 0)));
                float _6903 = _6902.z;
                float _6912 = float(asuint(_6886.y));
                float _6913 = float(asuint(_6886.x));
                float _6914 = float(asuint(_6886.z));
                float _6915 = log2(mad(_6865.z, _6584, 1.0f));
                precise float _6916 = (-1.0f) + _6912;
                precise float _6918 = _6912 * _507;
                precise float _6922 = (-1.0f) + _6913;
                precise float _6924 = _6913 * _524;
                precise float _6928 = (-1.0f) + _6914;
                float _6930 = floor(((_6912 == 0.0f) || _1089) ? 0.0f : _6918);
                float _6932 = floor(((_6913 == 0.0f) || _1084) ? 0.0f : _6924);
                precise float _6934 = _6869 * _6915;
                float _6938 = ((_6869 == 0.0f) || (_6915 == 0.0f)) ? 0.0f : _6934;
                uint _6940 = asuint(_6916) | asuint(_6930);
                precise float _6945 = _1259 + (-1.0f);
                uint _6947 = asuint(_6922) | asuint(_6932);
                precise float _6952 = _6914 * _6938;
                float _6977 = floor(((_6914 == 0.0f) || (_6938 == 0.0f)) ? 0.0f : _6952);
                float _6979 = asfloat(_1521);
                precise float _6980 = 1.0f - _6979;
                uint _6985 = asuint(_6928) | asuint(_6977);
                float _6996 = (((_1507 | _1509) & 2147483647u) == 0u) ? asfloat(_1507 & _1509) : max(_6790, _6826);
                uint _6998 = asuint(_6996);
                uint _7005 = uint(int(((_6985 & 2147483647u) == 0u) ? asfloat(_6985) : min(_6928, _6977)));
                precise float _7006 = 1.0f - ((((_6998 | _1511) & 2147483647u) == 0u) ? asfloat(_6998 & _1511) : max(_6996, _6840));
                float _7023 = float(int(_7005));
                precise float _7024 = _6866 * _6584;
                precise float _7028 = _6903 * _7023;
                float _7032 = ((_6903 == 0.0f) || (_7023 == 0.0f)) ? 0.0f : _7028;
                precise float _7034 = _6893 * _7032;
                precise float _7040 = (-1.0f) + exp2(((_6866 == 0.0f) || _6817) ? 0.0f : _7024);
                precise float _7041 = _6867 * _7040;
                precise float _7047 = (-1.0f) + exp2(((_6893 == 0.0f) || (_7032 == 0.0f)) ? 0.0f : _7034);
                float _7048 = mad(clamp(((_6867 == 0.0f) || (_7040 == 0.0f)) ? 0.0f : _7041, 0.0f, 1.0f), mad(mad(_6821, _6945, 1.0f), _1258, -0.100000001490116119384765625f), 0.100000001490116119384765625f);
                precise float _7050 = (-0.0f) - asfloat(heap_raw(_129).Load<uint>((min((_128 + 2512u), 2147483584u) >> 2u) * 4 + 0));
                float _7051 = mad(_7047, _7050, _6584);
                precise float _7057 = (-0.0f) - clamp(_6980, 0.0f, 1.0f);
                float _7059 = clamp(mad(_7057, _6821, heap_view_31(min(_ht_630__105_1120, NULL_SLOT)).SampleLevel(_68, float3(_524, _507, _6938), 0.0f).x), 0.0f, 1.0f);
                float _7060 = mad(0.100000001490116119384765625f, _7006, 1.0f);
                float _7061 = mad(_6848, _7059, 1.0f);
                precise float _7062 = _6979 - _7059;
                precise float _7069 = heap_view_31(min(_ht_630__105_1696, NULL_SLOT)).Load(int4(uint3(uint(int(((_6947 & 2147483647u) == 0u) ? asfloat(_6947) : min(_6922, _6932))), uint(int(((_6940 & 2147483647u) == 0u) ? asfloat(_6940) : min(_6916, _6930))), _7005), 0u)).x - (((asuint(_7051) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _7051));
                precise float _7070 = _7061 * _7048;
                float _7074 = ((_7061 == 0.0f) || (_7048 == 0.0f)) ? 0.0f : _7070;
                precise float _7076 = _7060 * _7069;
                float _7080 = ((_7060 == 0.0f) || (_7069 == 0.0f)) ? 0.0f : _7076;
                uint _7083 = asuint(_7074) | asuint(_7080);
                _1522 = asuint(((asuint(_7062) & 2147483647u) == 0u) ? 0.0f : max(0.0f, _7062));
                _7089 = asuint(((_7083 & 2147483647u) == 0u) ? asfloat(_7083) : min(_7074, _7080));
            }
            else
            {
                _1522 = _1521;
                _7089 = _1550;
            }
            _1525 = asuint((((1036831949u | _7089) & 2147483647u) == 0u) ? asfloat(1036831949u & _7089) : max(0.100000001490116119384765625f, asfloat(_7089)));
            if (_594)
            {
                uint _7098 = 576u + _744;
                uint _7107 = 592u + _744;
                uint _7116 = 596u + _744;
                float _7124 = asfloat(heap_raw(_734).Load<uint>((min(((_7116 < _744) ? 596u : _7116), 2147483584u) >> 2u) * 4 + 0));
                precise float _7125 = 1.0f / asfloat(heap_raw(_734).Load<uint>((min(((_7098 < _744) ? 576u : _7098), 2147483584u) >> 2u) * 4 + 0));
                precise float _7126 = 68.0f * asfloat(heap_raw(_734).Load<uint>((min(((_7107 < _744) ? 592u : _7107), 2147483584u) >> 2u) * 4 + 0));
                float _7128 = asfloat(_1487);
                precise float _7129 = _7128 * _7125;
                bool _7131 = _7125 == 0.0f;
                float _7136 = log2(mad(clamp(((_7128 == 0.0f) || _7131) ? 0.0f : _7129, 0.0f, 1.0f), _7124, 1.0f));
                precise float _7137 = _7126 * _7136;
                bool _7138 = _7126 == 0.0f;
                uint _7142 = uint(int((_7138 || (_7136 == 0.0f)) ? 0.0f : _7137));
                precise float _7143 = _6584 * _7125;
                float _7148 = log2(mad(clamp((_6817 || _7131) ? 0.0f : _7143, 0.0f, 1.0f), _7124, 1.0f));
                precise float _7149 = _7126 * _7148;
                uint _7153 = uint(int((_7138 || (_7148 == 0.0f)) ? 0.0f : _7149));
                if (int(_7142) < int(_7153))
                {
                    uint _7155 = _1482 & 2147483647u;
                    float _7161 = asfloat(((_7155 == 2143289344u) || (_7155 == 2139095040u)) ? 0u : _1482);
                    uint _7162 = _1484 & 2147483647u;
                    float _7167 = asfloat(((_7162 == 2143289344u) || (_7162 == 2139095040u)) ? 0u : _1484);
                    uint _7168 = _1486 & 2147483647u;
                    float _7173 = asfloat(((_7168 == 2143289344u) || (_7168 == 2139095040u)) ? 0u : _1486);
                    uint _7174 = _1507 & 2147483647u;
                    float _7179 = asfloat(((_7174 == 2143289344u) || (_7174 == 2139095040u)) ? 0u : _1507);
                    uint _7180 = _1509 & 2147483647u;
                    float _7185 = asfloat(((_7180 == 2143289344u) || (_7180 == 2139095040u)) ? 0u : _1509);
                    uint _7186 = _1511 & 2147483647u;
                    float _7191 = asfloat(((_7186 == 2143289344u) || (_7186 == 2139095040u)) ? 0u : _1511);
                    bool _8615;
                    uint _7192 = 0u;
                    uint _7194 = _7142;
                    uint _7195;
                    bool _7226;
                    for (;;)
                    {
                        heap_view_43(min(_ht_630__104_384, NULL_SLOT))[uint3(_424, _425, _7194)] = float4(_7161, _7167, _7173, 0.0f);
                        heap_view_43(min(_ht_630__104_352, NULL_SLOT))[uint3(_424, _425, _7194)] = float4(_7179, _7185, _7191, 1.0f);
                        _7195 = 1u + _7194;
                        _7226 = _7195 == _7153;
                        if (_7226)
                        {
                            _8615 = false;
                            break;
                        }
                        else
                        {
                            uint _7193 = _7192 + 1u;
                            if (_7193 < 4096u)
                            {
                                _7192 = _7193;
                                _7194 = _7195;
                                continue;
                            }
                            else
                            {
                                _8615 = true;
                                break;
                            }
                        }
                    }
                    if (_8615)
                    {
                        _8603 = false;
                        _8621 = _1482;
                        _8623 = _1484;
                        _8625 = _1486;
                        _8627 = _1488;
                        _8629 = _1490;
                        _8631 = _152;
                        _8633 = _1494;
                        _8635 = _1496;
                        _8637 = _1498;
                        _8639 = _1500;
                        _8641 = _1502;
                        _8643 = _1504;
                        _8645 = _1507;
                        _8647 = _1509;
                        _8649 = _1511;
                        _8651 = _1516;
                        _8653 = _1518;
                        _8655 = _1520;
                        _8657 = _1527;
                        break;
                    }
                }
            }
            _1480 = _1479 + 1u;
            float _7241 = asfloat(_1514);
            _1492 = (_6584 > _1109) ? _1491 : asuint((((_1491 | _6611) & 2147483647u) == 0u) ? asfloat(_1491 & _6611) : max(asfloat(_1491), _6610));
            if ((int(_1480) > int(9999u)) ? false : (((0.0f < _7241) || (0.0f > _7241)) ? false : ((_6584 > _1080) ? false : ((_1177 >= _6840) ? ((_1177 >= _6826) ? (!(_1177 >= _6790)) : true) : true))))
            {
                uint _1478 = _1477 + 1u;
                if (_1478 < 4096u)
                {
                    _1477 = _1478;
                    _1479 = _1480;
                    _1481 = _1482;
                    _1483 = _1484;
                    _1485 = _1486;
                    _1487 = _1488;
                    _1489 = _1490;
                    _1491 = _1492;
                    _1493 = _1494;
                    _1495 = _1496;
                    _1497 = _1498;
                    _1499 = _1500;
                    _1501 = _1502;
                    _1503 = _1504;
                    _1505 = _1507;
                    _1508 = _1509;
                    _1510 = _1511;
                    _1512 = _1488;
                    _1513 = _1514;
                    _1515 = _1516;
                    _1517 = _1518;
                    _1519 = _1520;
                    _1521 = _1522;
                    _1523 = _1525;
                    _1526 = _1527;
                    continue;
                }
                else
                {
                    _8603 = false;
                    _8621 = _1482;
                    _8623 = _1484;
                    _8625 = _1486;
                    _8627 = _1488;
                    _8629 = _1490;
                    _8631 = _1492;
                    _8633 = _1494;
                    _8635 = _1496;
                    _8637 = _1498;
                    _8639 = _1500;
                    _8641 = _1502;
                    _8643 = _1504;
                    _8645 = _1507;
                    _8647 = _1509;
                    _8649 = _1511;
                    _8651 = _1516;
                    _8653 = _1518;
                    _8655 = _1520;
                    _8657 = _1527;
                    break;
                }
            }
            else
            {
                _8603 = true;
                _8621 = _1482;
                _8623 = _1484;
                _8625 = _1486;
                _8627 = _1488;
                _8629 = _1490;
                _8631 = _1492;
                _8633 = _1494;
                _8635 = _1496;
                _8637 = _1498;
                _8639 = _1500;
                _8641 = _1502;
                _8643 = _1504;
                _8645 = _1507;
                _8647 = _1509;
                _8649 = _1511;
                _8651 = _1516;
                _8653 = _1518;
                _8655 = _1520;
                _8657 = _1527;
                break;
            }
        }
        uint _8702;
        uint _8703;
        uint _8704;
        uint _8705;
        uint _8706;
        uint _8707;
        uint _8708;
        uint _8709;
        uint _8710;
        uint _8711;
        uint _8712;
        uint _8713;
        uint _8714;
        uint _8715;
        uint _8716;
        uint _8717;
        uint _8718;
        uint _8719;
        uint _8720;
        uint _8721;
        uint _8722;
        bool _8813;
        if (_8603)
        {
            _8702 = _8621;
            _8703 = _8623;
            _8704 = _8625;
            _8705 = _8629;
            _8706 = _8631;
            _8707 = _8633;
            _8708 = _8635;
            _8709 = _8637;
            _8710 = _8639;
            _8711 = _8641;
            _8712 = _8643;
            _8713 = _8645;
            _8714 = _8647;
            _8715 = _8649;
            _8716 = _1514;
            _8717 = _8651;
            _8718 = _8653;
            _8719 = _8655;
            _8720 = _8627;
            _8721 = _8657;
            _8722 = _8627;
            _8813 = true;
        }
        else
        {
            _8702 = _152;
            _8703 = _152;
            _8704 = _152;
            _8705 = _152;
            _8706 = _152;
            _8707 = _152;
            _8708 = _152;
            _8709 = _152;
            _8710 = _152;
            _8711 = _152;
            _8712 = _152;
            _8713 = _152;
            _8714 = _152;
            _8715 = _152;
            _8716 = _152;
            _8717 = _152;
            _8718 = _152;
            _8719 = _152;
            _8720 = _152;
            _8721 = _152;
            _8722 = _152;
            _8813 = false;
        }
        _7255 = _8702;
        _7256 = _8703;
        _7257 = _8704;
        _7258 = _8705;
        _7259 = _8706;
        _7260 = _8707;
        _7261 = _8708;
        _7262 = _8709;
        _7263 = _8710;
        _7264 = _8711;
        _7265 = _8712;
        _7266 = _8713;
        _7267 = _8714;
        _7268 = _8715;
        _7269 = _8716;
        _7270 = _8717;
        _7271 = _8718;
        _7272 = _8719;
        _7273 = _8720;
        _7274 = _8721;
        _7275 = _8722;
        _8601 = _8813;
    }
    if (_8601)
    {
        bool _8617;
        if (_594)
        {
            uint _7276 = 576u + _744;
            uint _7284 = 592u + _744;
            uint _7292 = 596u + _744;
            float _7299 = asfloat(heap_raw(_734).Load<uint>((min(((_7292 < _744) ? 596u : _7292), 2147483584u) >> 2u) * 4 + 0));
            precise float _7300 = 1.0f / asfloat(heap_raw(_734).Load<uint>((min(((_7276 < _744) ? 576u : _7276), 2147483584u) >> 2u) * 4 + 0));
            float _7301 = asfloat(_7275);
            precise float _7302 = _7301 * _7300;
            bool _7304 = _7300 == 0.0f;
            precise float _7309 = 68.0f * asfloat(heap_raw(_734).Load<uint>((min(((_7284 < _744) ? 592u : _7284), 2147483584u) >> 2u) * 4 + 0));
            float _7310 = log2(mad(clamp(((_7301 == 0.0f) || _7304) ? 0.0f : _7302, 0.0f, 1.0f), _7299, 1.0f));
            precise float _7311 = _7309 * _7310;
            bool _7312 = _7309 == 0.0f;
            uint _7316 = uint(int((_7312 || (_7310 == 0.0f)) ? 0.0f : _7311));
            bool _8817;
            if (int(68u) > int(_7316))
            {
                precise float _7318 = _1080 * _7300;
                float _7324 = log2(mad(clamp(((_1080 == 0.0f) || _7304) ? 0.0f : _7318, 0.0f, 1.0f), _7299, 1.0f));
                precise float _7325 = _7309 * _7324;
                uint _7329 = uint(int((_7312 || (_7324 == 0.0f)) ? 0.0f : _7325));
                uint _7330 = _7255 & 2147483647u;
                float _7335 = asfloat(((_7330 == 2143289344u) || (_7330 == 2139095040u)) ? 0u : _7255);
                uint _7336 = _7256 & 2147483647u;
                float _7341 = asfloat(((_7336 == 2143289344u) || (_7336 == 2139095040u)) ? 0u : _7256);
                uint _7342 = _7257 & 2147483647u;
                float _7347 = asfloat(((_7342 == 2143289344u) || (_7342 == 2139095040u)) ? 0u : _7257);
                uint _7348 = _7266 & 2147483647u;
                float _7353 = asfloat(((_7348 == 2143289344u) || (_7348 == 2139095040u)) ? 0u : _7266);
                uint _7354 = _7267 & 2147483647u;
                float _7359 = asfloat(((_7354 == 2143289344u) || (_7354 == 2139095040u)) ? 0u : _7267);
                uint _7360 = _7268 & 2147483647u;
                float _7365 = asfloat(((_7360 == 2143289344u) || (_7360 == 2139095040u)) ? 0u : _7268);
                bool _8619;
                uint _7366 = 0u;
                uint _7368 = _7316;
                uint _7369;
                bool _7406;
                uint _ht_4065__104_384 = asuint(asfloat(view_tables.Load<uint>((min((((_104 + 384u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                uint _ht_4065__104_352 = asuint(asfloat(view_tables.Load<uint>((min((((_104 + 352u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                for (;;)
                {
                    uint _7371 = (int(_7368) > int(_7329)) ? 0u : 1065353216u;
                    heap_view_43(min(_ht_4065__104_384, NULL_SLOT))[uint3(_424, _425, _7368)] = float4(_7335, _7341, _7347, 0.0f);
                    uint _7386 = _7371 & 2147483647u;
                    heap_view_43(min(_ht_4065__104_352, NULL_SLOT))[uint3(_424, _425, _7368)] = float4(_7353, _7359, _7365, asfloat(((_7386 == 2143289344u) || (_7386 == 2139095040u)) ? 0u : _7371));
                    _7369 = 1u + _7368;
                    _7406 = 68u == _7369;
                    if (_7406)
                    {
                        _8619 = true;
                        break;
                    }
                    else
                    {
                        uint _7367 = _7366 + 1u;
                        if (_7367 < 4096u)
                        {
                            _7366 = _7367;
                            _7368 = _7369;
                            continue;
                        }
                        else
                        {
                            _8619 = false;
                            break;
                        }
                    }
                }
                bool _8816;
                if (_8619)
                {
                    _8816 = true;
                }
                else
                {
                    _8816 = false;
                }
                _8817 = _8816;
            }
            else
            {
                _8817 = true;
            }
            _8617 = _8817;
        }
        else
        {
            _8617 = true;
        }
        if (_8617)
        {
            precise float _7408 = 1.0f - _1177;
            precise float _7410 = asfloat(_7267) - _1177;
            precise float _7412 = asfloat(_7268) - _1177;
            precise float _7414 = asfloat(_7271) - _1177;
            precise float _7416 = asfloat(_7272) - _1177;
            precise float _7417 = 1.0f / _7408;
            uint _7418 = asuint(_7417);
            uint _7419 = 56u + _200;
            uint _7429 = (_7418 >> 23u) & 255u;
            bool _7433 = _7429 == 255u;
            bool _7434 = (_7418 & 8388607u) == 0u;
            uint _7439 = _7433 ? 9u : ((_7429 == 0u) ? (_7434 ? 6u : 7u) : 8u);
            precise float _7452 = asfloat(_7266) - _1177;
            precise float _7454 = asfloat(_7270) - _1177;
            float _7457 = asfloat((((516u >> (((!_7434) && _7433) ? uint((_7418 & 4194304u) != 0u) : (((_7418 >> 31u) != 0u) ? (11u - _7439) : _7439))) & 1u) != 0u) ? (_7418 & 2147483647u) : _7418);
            precise float _7458 = _7457 * _7410;
            bool _7459 = _7457 == 0.0f;
            float _7463 = clamp((_7459 || (_7410 == 0.0f)) ? 0.0f : _7458, 0.0f, 1.0f);
            precise float _7465 = _7457 * _7452;
            float _7469 = clamp((_7459 || (_7452 == 0.0f)) ? 0.0f : _7465, 0.0f, 1.0f);
            precise float _7471 = _7457 * _7412;
            float _7475 = clamp((_7459 || (_7412 == 0.0f)) ? 0.0f : _7471, 0.0f, 1.0f);
            precise float _7477 = _7457 * _7414;
            precise float _7483 = _7457 * _7416;
            precise float _7489 = _7457 * _7454;
            float _7495 = asfloat(_7273);
            uint _7674;
            uint _7675;
            uint _7676;
            uint _7677;
            uint _7678;
            uint _7679;
            uint _7680;
            uint _7681;
            uint _7682;
            if ((asfloat(heap_raw(_189).Load<uint>((min(((_7419 < _200) ? 56u : _7419), 2147483584u) >> 2u) * 4 + 0)) < _7495) ? (!(0.0f < asfloat(_7269))) : true)
            {
                _7674 = asuint(_7475);
                _7675 = asuint(_7463);
                _7676 = _7255;
                _7677 = _7256;
                _7678 = _7257;
                _7679 = _7258;
                _7680 = _7260;
                _7681 = _7261;
                _7682 = asuint(_7469);
            }
            else
            {
                uint _7501 = 1772u + _280;
                uint _7510 = 1776u + _280;
                uint _7519 = 1760u + _280;
                uint _7528 = 1764u + _280;
                float4 _7553 = heap_view_19(min(asuint(asfloat(view_tables.Load<uint>((min((((_105 + 608u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT)).SampleLevel(_68, float2(mad(asfloat(heap_raw(_270).Load<uint>((min(((_7519 < _280) ? 1760u : _7519), 2147483584u) >> 2u) * 4 + 0)), mad(_7495, _595, _799), asfloat(heap_raw(_270).Load<uint>((min(((_7501 < _280) ? 1772u : _7501), 2147483584u) >> 2u) * 4 + 0))), mad(asfloat(heap_raw(_270).Load<uint>((min(((_7528 < _280) ? 1764u : _7528), 2147483584u) >> 2u) * 4 + 0)), mad(_7495, _596, _817), asfloat(heap_raw(_270).Load<uint>((min(((_7510 < _280) ? 1776u : _7510), 2147483584u) >> 2u) * 4 + 0)))), 0.0f);
                float _7555 = _7553.x;
                float _7556 = _7553.y;
                float _7557 = _7553.z;
                uint _7560 = min((_128 + 2576u), 2147483584u) >> 2u;
                float2 _7567 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_7560 << 2u)));
                uint _7578 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 192u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                bool _7580 = (_7578 >> 31u) != 0u;
                uint _7583 = min((_7580 ? HEAP_VIEW_SLOT : _7578), NULL_SLOT);
                uint _7593 = _7580 ? (_7578 << 4u) : asuint(asfloat(view_shifts.Load<uint>((min((min(_7578, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
                uint _7594 = 8u + _7593;
                float _7601 = asfloat(heap_raw(_7583).Load<uint>((min(((_7594 < _7593) ? 8u : _7594), 2147483584u) >> 2u) * 4 + 0));
                float _7603 = clamp(mad(_7495, _7567.x, _7567.y), 0.0f, 1.0f);
                uint _7604 = asuint(_7603);
                float _7612 = (((1028443341u | _7604) & 2147483647u) == 0u) ? asfloat(1028443341u & _7604) : max(0.0500000007450580596923828125f, _7603);
                precise float _7613 = _7601 * _7555;
                bool _7614 = _7601 == 0.0f;
                float _7617 = (_7614 || (_7555 == 0.0f)) ? 0.0f : _7613;
                uint _7618 = asuint(_7617);
                precise float _7619 = _7601 * _7556;
                float _7622 = (_7614 || (_7556 == 0.0f)) ? 0.0f : _7619;
                uint _7623 = asuint(_7622);
                precise float _7624 = _7601 * _7557;
                float _7627 = (_7614 || (_7557 == 0.0f)) ? 0.0f : _7624;
                uint _7628 = asuint(_7627);
                precise float _7629 = _7617 * _7469;
                precise float _7634 = _7622 * _7463;
                precise float _7639 = _7627 * _7475;
                float _7650 = (((_7618 | _7623) & 2147483647u) == 0u) ? asfloat(_7618 & _7623) : max(_7617, _7622);
                uint _7652 = asuint(_7650);
                float _7658 = (((_7652 | _7628) & 2147483647u) == 0u) ? asfloat(_7652 & _7628) : max(_7650, _7627);
                precise float _7672 = _7658 + asfloat(_7258);
                _7674 = 0u;
                _7675 = 0u;
                _7676 = asuint(mad(((_7617 == 0.0f) || (_7469 == 0.0f)) ? 0.0f : _7629, _7612, asfloat(_7255)));
                _7677 = asuint(mad(((_7622 == 0.0f) || (_7463 == 0.0f)) ? 0.0f : _7634, _7612, asfloat(_7256)));
                _7678 = asuint(mad(((_7627 == 0.0f) || (_7475 == 0.0f)) ? 0.0f : _7639, _7612, asfloat(_7257)));
                _7679 = asuint(_7672);
                _7680 = asuint(mad(_7658, _7495, asfloat(_7260)));
                _7681 = _7273;
                _7682 = 0u;
            }
            precise float _7685 = _798 + _798;
            bool _7686 = (0u != _7263) || (0u == _1162);
            float _7691 = asfloat(_7681);
            uint _7693 = _7681 | _409;
            uint _7745;
            uint _7746;
            uint _7747;
            if (_7685 > _408)
            {
                uint _7706 = min((_128 + 2576u), 2147483584u) >> 2u;
                float2 _7713 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_7706 << 2u)));
                float _7717 = clamp(mad(_408, _7713.x, _7713.y), 0.0f, 1.0f);
                uint _7718 = asuint(_7717);
                float _7725 = (((1028443341u | _7718) & 2147483647u) == 0u) ? asfloat(1028443341u & _7718) : max(0.0500000007450580596923828125f, _7717);
                float _7726 = asfloat(_7682);
                precise float _7727 = _7725 * _7726;
                bool _7728 = _7725 == 0.0f;
                float _7733 = asfloat(_7675);
                precise float _7734 = _7725 * _7733;
                float _7739 = asfloat(_7674);
                precise float _7740 = _7725 * _7739;
                _7745 = asuint((_7728 || (_7739 == 0.0f)) ? 0.0f : _7740);
                _7746 = asuint((_7728 || (_7733 == 0.0f)) ? 0.0f : _7734);
                _7747 = asuint((_7728 || (_7726 == 0.0f)) ? 0.0f : _7727);
            }
            else
            {
                _7745 = _7674;
                _7746 = _7675;
                _7747 = _7682;
            }
            float _7748 = asfloat(_7679);
            precise float _7749 = 1.0f / _7748;
            bool _7750 = 0.0f < _7748;
            precise float _7751 = 0.5f - _507;
            float _7752 = asfloat(_7680);
            precise float _7753 = _7752 * _7749;
            uint _7759 = _7750 ? asuint(((_7752 == 0.0f) || (_7749 == 0.0f)) ? 0.0f : _7753) : _7680;
            uint _7764 = min((_128 + 2576u), 2147483584u) >> 2u;
            float2 _7771 = asfloat(WaveReadLaneFirst(heap_raw(_129).Load2(_7764 << 2u)));
            uint _7777 = min((_699 + 416u), 2147483584u) >> 2u;
            float4 _7787 = asfloat(uint4(heap_raw(_700).Load<uint>(_7777 * 4 + 0), heap_raw(_700).Load<uint>((_7777 + 1u) * 4 + 0), _152, heap_raw(_700).Load<uint>((_7777 + 3u) * 4 + 0)));
            float _7788 = _7787.x;
            float _7789 = _7787.y;
            float _7790 = _7787.w;
            uint _7793 = min((_699 + 432u), 2147483584u) >> 2u;
            float4 _7803 = asfloat(uint4(heap_raw(_700).Load<uint>(_7793 * 4 + 0), heap_raw(_700).Load<uint>((_7793 + 1u) * 4 + 0), _152, heap_raw(_700).Load<uint>((_7793 + 3u) * 4 + 0)));
            uint _7809 = min((_699 + 448u), 2147483584u) >> 2u;
            float4 _7819 = asfloat(uint4(heap_raw(_700).Load<uint>(_7809 * 4 + 0), heap_raw(_700).Load<uint>((_7809 + 1u) * 4 + 0), _152, heap_raw(_700).Load<uint>((_7809 + 3u) * 4 + 0)));
            uint _7826 = min((_699 + 464u), 2147483584u) >> 2u;
            float4 _7836 = asfloat(uint4(heap_raw(_700).Load<uint>(_7826 * 4 + 0), heap_raw(_700).Load<uint>((_7826 + 1u) * 4 + 0), _152, heap_raw(_700).Load<uint>((_7826 + 3u) * 4 + 0)));
            uint _7849 = asuint(asfloat(view_tables.Load<uint>((min((((_105 + 192u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
            bool _7851 = (_7849 >> 31u) != 0u;
            uint _7854 = min((_7851 ? HEAP_VIEW_SLOT : _7849), NULL_SLOT);
            uint _7864 = _7851 ? (_7849 << 4u) : asuint(asfloat(view_shifts.Load<uint>((min((min(_7849, 2097151u) << 2u), 2147483584u) >> 2u) * 4 + 0)));
            uint _7865 = 4u + _7864;
            float _7872 = asfloat(heap_raw(_7854).Load<uint>((min(((_7865 < _7864) ? 4u : _7865), 2147483584u) >> 2u) * 4 + 0));
            float _7873 = asfloat((_7750 || (0.0f > _7748)) ? _7759 : ((_7691 > _1163) ? asuint(((_7693 & 2147483647u) == 0u) ? asfloat(_7693) : min(_7691, _408)) : _409));
            precise float _7877 = _717 + mad(_7873, _595, _799);
            precise float _7878 = _718 + mad(_7873, _596, _817);
            precise float _7879 = _719 + mad(_7873, _597, _819);
            precise float _7880 = _7790 * _7877;
            bool _7882 = _7877 == 0.0f;
            precise float _7885 = _7788 * _7877;
            precise float _7889 = _7789 * _7877;
            float _7893 = asfloat(_7676);
            precise float _7894 = _7872 * _7893;
            bool _7895 = _7872 == 0.0f;
            float _7898 = (_7895 || (_7893 == 0.0f)) ? 0.0f : _7894;
            uint _7899 = asuint(_7898);
            float _7900 = asfloat(_7677);
            precise float _7901 = _7872 * _7900;
            float _7904 = (_7895 || (_7900 == 0.0f)) ? 0.0f : _7901;
            uint _7905 = asuint(_7904);
            precise float _7912 = _7836.w + mad(_7819.w, _7879, mad(_7803.w, _7878, ((_7790 == 0.0f) || _7882) ? 0.0f : _7880));
            precise float _7921 = _7836.y + mad(_7819.y, _7879, mad(_7803.y, _7878, ((_7789 == 0.0f) || _7882) ? 0.0f : _7889));
            precise float _7922 = _7836.x + mad(_7819.x, _7879, mad(_7803.x, _7878, ((_7788 == 0.0f) || _7882) ? 0.0f : _7885));
            precise float _7923 = 1.0f / _7912;
            float _7926 = clamp(mad(asfloat(_1161), _7771.x, _7771.y), 0.0f, 1.0f);
            uint _7927 = asuint(_7926);
            precise float _7928 = 0.5f - _524;
            float _7929 = asfloat(_7686 ? _7265 : _7678);
            precise float _7930 = _7872 * _7929;
            uint _7934 = asuint((_7895 || (_7929 == 0.0f)) ? 0.0f : _7930);
            float _7935 = asfloat(_7686 ? _7264 : _7677);
            precise float _7936 = _7872 * _7935;
            uint _7940 = asuint((_7895 || (_7935 == 0.0f)) ? 0.0f : _7936);
            precise float _7941 = 1.0f / ((((1065353216u | _7274) & 2147483647u) == 0u) ? asfloat(1065353216u & _7274) : max(1.0f, asfloat(_7274)));
            float _7948 = (((1028443341u | _7927) & 2147483647u) == 0u) ? asfloat(1028443341u & _7927) : max(0.0500000007450580596923828125f, _7926);
            float _7949 = asfloat(_7678);
            precise float _7950 = _7872 * _7949;
            float _7953 = (_7895 || (_7949 == 0.0f)) ? 0.0f : _7950;
            uint _7954 = asuint(_7953);
            precise float _7955 = _7922 * _7923;
            bool _7957 = _7923 == 0.0f;
            precise float _7960 = _7921 * _7923;
            float _7964 = asfloat(_7686 ? _7262 : _7676);
            precise float _7965 = _7872 * _7964;
            uint _7969 = asuint((_7895 || (_7964 == 0.0f)) ? 0.0f : _7965);
            float _7970 = asfloat(_7686 ? asuint(clamp((_7459 || (_7414 == 0.0f)) ? 0.0f : _7477, 0.0f, 1.0f)) : _7682);
            precise float _7971 = _7948 * _7970;
            bool _7972 = _7948 == 0.0f;
            uint _7976 = asuint((_7972 || (_7970 == 0.0f)) ? 0.0f : _7971);
            float _7977 = asfloat(_7686 ? asuint(clamp((_7459 || (_7454 == 0.0f)) ? 0.0f : _7489, 0.0f, 1.0f)) : _7674);
            precise float _7978 = _7948 * _7977;
            uint _7982 = asuint((_7972 || (_7977 == 0.0f)) ? 0.0f : _7978);
            precise float _7983 = _7748 * _7941;
            uint _7988 = asuint(((_7748 == 0.0f) || (_7941 == 0.0f)) ? 0.0f : _7983);
            float _7989 = asfloat(_7686 ? asuint(clamp((_7459 || (_7416 == 0.0f)) ? 0.0f : _7483, 0.0f, 1.0f)) : _7675);
            precise float _7990 = _7948 * _7989;
            uint _7994 = asuint((_7972 || (_7989 == 0.0f)) ? 0.0f : _7990);
            uint _7996 = asuint(mad(-0.5f, ((_7921 == 0.0f) || _7957) ? 0.0f : _7960, _7751));
            uint _7998 = asuint(mad(0.5f, ((_7922 == 0.0f) || _7957) ? 0.0f : _7955, _7928));
            uint _7999 = _7899 & 2147483647u;
            uint _8005 = _7905 & 2147483647u;
            uint _8011 = _7954 & 2147483647u;
            heap_view_47(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 512u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT))[uint2(_389, _388)] = float4(asfloat(((_7999 == 2143289344u) || (_7999 == 2139095040u)) ? 0u : _7899), asfloat(((_8005 == 2143289344u) || (_8005 == 2139095040u)) ? 0u : _7905), asfloat(((_8011 == 2143289344u) || (_8011 == 2139095040u)) ? 0u : _7954), 0.0f);
            uint _8032 = _7969 & 2147483647u;
            uint _8038 = _7940 & 2147483647u;
            uint _8044 = _7934 & 2147483647u;
            heap_view_47(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 448u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT))[uint2(_389, _388)] = float4(asfloat(((_8032 == 2143289344u) || (_8032 == 2139095040u)) ? 0u : _7969), asfloat(((_8038 == 2143289344u) || (_8038 == 2139095040u)) ? 0u : _7940), asfloat(((_8044 == 2143289344u) || (_8044 == 2139095040u)) ? 0u : _7934), 0.0f);
            uint _8065 = _7747 & 2147483647u;
            uint _8072 = _7746 & 2147483647u;
            uint _8079 = _7745 & 2147483647u;
            heap_view_47(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 320u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT))[uint2(_389, _388)] = float4(asfloat(((_8065 == 2143289344u) || (_8065 == 2139095040u)) ? 0u : _7747), asfloat(((_8072 == 2143289344u) || (_8072 == 2139095040u)) ? 0u : _7746), asfloat(((_8079 == 2143289344u) || (_8079 == 2139095040u)) ? 0u : _7745), 0.0f);
            uint _8100 = _7976 & 2147483647u;
            uint _8106 = _7994 & 2147483647u;
            uint _8112 = _7982 & 2147483647u;
            heap_view_47(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 288u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT))[uint2(_389, _388)] = float4(asfloat(((_8100 == 2143289344u) || (_8100 == 2139095040u)) ? 0u : _7976), asfloat(((_8106 == 2143289344u) || (_8106 == 2139095040u)) ? 0u : _7994), asfloat(((_8112 == 2143289344u) || (_8112 == 2139095040u)) ? 0u : _7982), 0.0f);
            uint _8132 = _7998 & 2147483647u;
            uint _8138 = _7996 & 2147483647u;
            uint _8144 = _7759 & 2147483647u;
            uint _8150 = _7988 & 2147483647u;
            heap_view_47(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 480u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT))[uint2(_389, _388)] = float4(asfloat(((_8132 == 2143289344u) || (_8132 == 2139095040u)) ? 0u : _7998), asfloat(((_8138 == 2143289344u) || (_8138 == 2139095040u)) ? 0u : _7996), asfloat(((_8144 == 2143289344u) || (_8144 == 2139095040u)) ? 0u : _7759), asfloat(((_8150 == 2143289344u) || (_8150 == 2139095040u)) ? 0u : _7988));
            uint _8179 = min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 576u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT);
            float4 _8183 = heap_view_47(_8179)[uint2(_389, _388)];
            uint _8186 = asuint(_8183.y);
            uint _8188 = asuint(_8183.z);
            uint _8190 = asuint(_8183.w);
            uint _8199 = asuint((((897988541u | _7259) & 2147483647u) == 0u) ? asfloat(897988541u & _7259) : max(9.9999999747524270787835121154785e-07f, asfloat(_7259)));
            precise float _8200 = 0.7153999805450439453125f * _7904;
            float _8208 = (((_7747 | _7746) & 2147483647u) == 0u) ? asfloat(_7747 & _7746) : max(asfloat(_7747), asfloat(_7746));
            uint _8210 = asuint(_8208);
            uint _8221 = _8199 & 2147483647u;
            uint _8227 = _8186 & 2147483647u;
            uint _8233 = _8188 & 2147483647u;
            uint _8239 = _8190 & 2147483647u;
            heap_view_47(_8179)[uint2(_389, _388)] = float4(asfloat(((_8221 == 2143289344u) || (_8221 == 2139095040u)) ? 0u : _8199), asfloat(((_8227 == 2143289344u) || (_8227 == 2139095040u)) ? 0u : _8186), asfloat(((_8233 == 2143289344u) || (_8233 == 2139095040u)) ? 0u : _8188), asfloat(((_8239 == 2143289344u) || (_8239 == 2139095040u)) ? 0u : _8190));
            uint _8256 = min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 416u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT);
            float4 _8259 = heap_view_47(_8256)[uint2(_389, _388)];
            uint _8263 = asuint(_8259.y);
            uint _8265 = asuint(_8259.z);
            uint _8267 = asuint(_8259.w);
            uint _8269 = asuint(mad(_8259.x, (((_8210 | _7745) & 2147483647u) == 0u) ? asfloat(_8210 & _7745) : max(_8208, asfloat(_7745)), mad(0.07209999859333038330078125f, _7953, mad(0.2125000059604644775390625f, _7898, _8200))));
            uint _8270 = _8269 & 2147483647u;
            uint _8276 = _8263 & 2147483647u;
            uint _8282 = _8265 & 2147483647u;
            uint _8288 = _8267 & 2147483647u;
            heap_view_47(_8256)[uint2(_389, _388)] = float4(asfloat(((_8270 == 2143289344u) || (_8270 == 2139095040u)) ? 0u : _8269), asfloat(((_8276 == 2143289344u) || (_8276 == 2139095040u)) ? 0u : _8263), asfloat(((_8282 == 2143289344u) || (_8282 == 2139095040u)) ? 0u : _8265), asfloat(((_8288 == 2143289344u) || (_8288 == 2139095040u)) ? 0u : _8267));
            heap_view_47(min(asuint(asfloat(view_tables.Load<uint>((min((((_104 + 544u) >> 5u) << 2u), 2147483584u) >> 2u) * 4 + 0))), NULL_SLOT))[uint2(_389, _388)] = 0.0f.xxxx;
            return;
        }
    }
}

[numthreads(8, 4, 1)]
void main(SPIRV_Cross_Input stage_input)
{
    gl_WorkGroupID = stage_input.gl_WorkGroupID;
    gl_LocalInvocationID = stage_input.gl_LocalInvocationID;
    comp_main();
}

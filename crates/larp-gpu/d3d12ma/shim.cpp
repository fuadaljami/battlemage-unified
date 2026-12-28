// The layer's use of D3D12 Memory Allocator (D3D12MemAlloc.h, D3D12MemAlloc.cpp: AMD's, v3.3.0, as
// released; LICENSE.txt, NOTICES.txt), as C functions for `larp_gpu::texheap`.
//
// A texture is placed in a piece of a heap in one of the allocator's five size-segregated pools.
// Render and depth targets have a separate pool for the lowest resource heap tier. Non-target pools
// are separated by 4 KiB alignment and size to bound external fragmentation.
// The pools have a fixed heap size. That is what keeps the allocator's own budget rule out: in its
// default pools, and in a pool that sizes its heaps itself, an allocation made while the process is
// over the system's budget gets a heap of its own before the heaps there are looked at
// (`CalcAllocationParams`, `AllocateMemory`), so their free space is never taken again and every
// texture is a heap. A pool with a fixed heap size has no such path. Whether a pool may make a heap
// is the caller's word (`grow`).
//
// A small texture is placed on 4 KiB where the host allows it (`on_4k`): at the default alignment
// every texture takes a multiple of 64 KiB, and most streamed textures are smaller than that. The
// allocator asks for it only on its own `CreateResource` path, which would own the texture; here
// the caller's `AllocateMemory` is given the sizes the device answers. These textures have heaps of
// their own: tens of thousands of pieces of a few KiB, taken and given back among pieces of
// megabytes, leave free space in which no large texture fits, and a heap is then made for one with
// hundreds of megabytes free (a drive as a Series S: 12 heaps made so with 600 to 870 MB free).
//
// The piece is the texture's private data, so it goes back to the allocator when the host destroys
// the texture, whoever held it last. It is held through a `Piece` of this file's, which counts what
// each heap of the pools holds: a heap goes back to the system only once it is empty, so the layer
// moves the textures out of the heaps that hold little (`larp_d3d12ma_sparse`,
// `larp_d3d12ma_relocate`, `crate::mips` `compact`), and those heaps empty. (LarpCity PR #5691.)
//
// No exception leaves this file: exported functions that may allocate catch C++ exceptions and
// translate them into HRESULTs (or empty answers for void functions) so nothing unwinds across
// Rust FFI.
#include "D3D12MemAlloc.h"

#include <dxgi1_4.h>
#include <algorithm>
#include <atomic>
#include <cstring>
#include <mutex>
#include <new>
#include <shared_mutex>
#include <unordered_map>
#include <vector>

// For the tests (`texheap`): the next this many growths of the heaps' counts throw as an
// allocation that fails would. Zero otherwise.
static std::atomic<int> fail_growths{0};

extern "C" void larp_d3d12ma_fail_growths(int count) { fail_growths.store(count, std::memory_order_relaxed); }

// Before each growth of the heaps' counts: throws where the tests asked it to.
static void growth() {
    int left = fail_growths.load(std::memory_order_relaxed);
    while (left > 0) {
        if (fail_growths.compare_exchange_weak(left, left - 1, std::memory_order_relaxed)) throw std::bad_alloc();
    }
}

// What `body` answers, or what it threw, as an HRESULT.
template <class Body>
static HRESULT guarded(Body&& body) noexcept {
    try {
        return body();
    } catch (const std::bad_alloc&) {
        return E_OUTOFMEMORY;
    } catch (...) {
        return E_FAIL;
    }
}

// {5C2E8E1B-93F4-4B0C-A6D1-3E7F0B2A9C44}
static const GUID PIECE = { 0x5c2e8e1b, 0x93f4, 0x4b0c, { 0xa6, 0xd1, 0x3e, 0x7f, 0x0b, 0x2a, 0x9c, 0x44 } };
// {7E4C9A10-4D2B-4B7A-9F3C-6A1E8D5B2C91}
static const GUID ASIDE_KEEP = { 0x7e4c9a10, 0x4d2b, 0x4b7a, { 0x9f, 0x3c, 0x6a, 0x1e, 0x8d, 0x5b, 0x2c, 0x91 } };

namespace D3D12MA {
// D3D12MemAlloc.cpp: the TLSF worst-case search narrowed to the lists that can hold the allocation.
extern std::atomic<bool> g_LarpTlsfNarrowSearch;
}

// `larp_d3d12ma_create`'s flags.
static const UINT32 LARP_D3D12MA_INFO_CACHE = 1;
static const UINT32 LARP_D3D12MA_NARROW_SEARCH = 2;
static const UINT32 LARP_D3D12MA_ASIDE_OFF = 4;
static const UINT32 LARP_D3D12MA_ASIDE_ON = 8;

static const int PC_POOL_BASE = 100;
static const UINT64 PC_BLOCK_64K = 16ULL << 20;
static const UINT64 PC_BLOCK_4K = 2ULL << 20;

// A description as a key: every field, no padding.
struct InfoKey {
    UINT64 words[6];
    bool operator==(const InfoKey& other) const { return std::memcmp(words, other.words, sizeof words) == 0; }
};

struct InfoKeyHash {
    size_t operator()(const InfoKey& key) const {
        UINT64 h = 0xcbf29ce484222325ull;
        for (UINT64 w : key.words) {
            h ^= w;
            h *= 0x100000001b3ull;
            h ^= h >> 29;
        }
        return static_cast<size_t>(h);
    }
};

static InfoKey key_of(const D3D12_RESOURCE_DESC* d) {
    InfoKey k;
    k.words[0] = static_cast<UINT64>(d->Dimension) | static_cast<UINT64>(d->Layout) << 32;
    k.words[1] = d->Alignment;
    k.words[2] = d->Width;
    k.words[3] = static_cast<UINT64>(d->Height) | static_cast<UINT64>(d->DepthOrArraySize) << 32 |
                 static_cast<UINT64>(d->MipLevels) << 48;
    k.words[4] = static_cast<UINT64>(d->Format) | static_cast<UINT64>(d->Flags) << 32;
    k.words[5] = static_cast<UINT64>(d->SampleDesc.Count) | static_cast<UINT64>(d->SampleDesc.Quality) << 32;
    return k;
}

// The most descriptions kept; past it the cache starts again.
static const size_t INFO_KEPT = 16384;

struct Heaps {
    bool cache = false;
    std::shared_mutex infoLock;
    std::unordered_map<InfoKey, D3D12_RESOURCE_ALLOCATION_INFO, InfoKeyHash> infos;
    D3D12MA::Allocator* allocator = nullptr;
    // Size-segregated pools to bound external fragmentation:
    // [0] medium non-RT (<= 1 MiB, 64 KiB aligned) -> block / 2 (32 MiB at 64 MiB block)
    // [1] RT / DS targets                          -> block     (64 MiB at 64 MiB block)
    // [2] tiny 4 KiB-aligned non-RT (<= 128 KiB)   -> block / 4 (16 MiB at 64 MiB block)
    // [3] large non-RT (1 MiB < size <= 4 MiB)     -> block / 2 (32 MiB at 64 MiB block)
    // [4] xlarge non-RT (> 4 MiB)                  -> block     (64 MiB at 64 MiB block)
    D3D12MA::Pool* pools[5] = {};
    UINT64 block = 0;
    // Each pool's heap size, by pool.
    UINT64 sizes[5] = {};
    // Lazy MEMORY_POOL_L0 ASIDE pools (0 bytes allocated until used):
    // [0] 64 KiB non-RT (16 MiB blocks), [1] 4 KiB tiny non-RT (2 MiB blocks).
    D3D12MA::Pool* pc_pools[2] = {};
    UINT64 pc_sizes[2] = { PC_BLOCK_64K, PC_BLOCK_4K };
    D3D12_HEAP_PROPERTIES pc_props = {};
    bool pc_ready = false;
    UINT64 probe_size = 0;
    UINT64 probe_local_delta = 0;
    UINT64 probe_nonlocal_delta = 0;
    UINT32 probe_cpp = 0;
    bool probe_ran = false;
    bool probe_on_wine = false;
    std::atomic<UINT64> aside_committed{0};
    // The bytes of pieces taken in each heap of the card pools [0..5], by heap.
    // (LarpCity PR #5691.)
    std::mutex lock;
    struct Held {
        UINT64 taken = 0;
        int pool = 0;
    };
    std::unordered_map<ID3D12Heap*, Held> taken;
};

static const UINT64 MEDIUM_MOST = 1ULL << 20;  // 1 MiB
static const UINT64 LARGE_MOST  = 4ULL << 20;  // 4 MiB

static D3D12_HEAP_FLAGS holds(int target) {
    return target ? D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES : D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES;
}

// The pool of a non-committed texture: targets apart, then by 4 KiB alignment and size.
// On small cards (block <= 8 MiB), unify 64 KiB non-RT into pool [0] to eliminate
// 1.3 MiB tails in pool [3]; on >= 10 GiB (B580 64 MiB), keep 3-tier segregation.
static int pool_for(bool target, bool on_small, UINT64 size, UINT64 block) {
    if (target) return 1;                 // RT / DS (ALLOW_ONLY_RT_DS_TEXTURES — NEVER mixed!)
    if (on_small) return 2;               // 4 KiB-aligned <= 128 KiB (2 MiB on 8 GB, 16 MiB on B580)
    if (block <= (8ULL << 20)) return 0;  // 8 GB: unified 64K non-RT 4 MiB pool
    if (size <= MEDIUM_MOST) return 0;
    if (size <= LARGE_MOST) return 3;
    return 4;
}

// A pool's heap size for pools of `block` bytes.
// B580 (block = 64 MiB): [32, 64, 16, 32, 64] MiB — bit-for-bit identical.
// Small card (block = 4 MiB): [4, 4, 2, 4, 4] MiB (pools [3]/[4] lazy -> 0 bytes).
static UINT64 block_for_pool(UINT64 block, int pool) {
    if (pool < 0 || pool >= 5) return block;
    const UINT64 tiny_block =
        block >= (16ULL << 20) ? (block / 4) :
        block >= (4ULL << 20)  ? (block / 2) : block;
    const UINT64 med_block =
        block >= (16ULL << 20) ? (block / 2) : block;
    const UINT64 sizes[5] = { med_block, block, tiny_block, med_block, block };
    return sizes[pool];
}

// A texture's piece, as its private data: the allocator's allocation, and for a piece of a pool's
// heap its count in `Heaps::taken`, given back with the piece. (LarpCity PR #5691.)
struct Piece final : IUnknown {
    std::atomic<ULONG> refs{1};
    Heaps* heaps;
    D3D12MA::Allocation* allocation;
    ID3D12Heap* heap;
    UINT64 size;
    // The pool it is of: 0..5 card pool, 100..101 L0 ASIDE pool, -1 heap of its own.
    int pool;

    Piece(Heaps* h, D3D12MA::Allocation* a, int p)
        : heaps(h), allocation(a), heap(a->GetHeap()), size(a->GetSize()), pool(p) {
        if (pool >= 0 && pool < 5) {
            std::lock_guard<std::mutex> g(heaps->lock);
            growth();
            Heaps::Held& held = heaps->taken[heap];
            held.taken += size;
            held.pool = pool;
        }
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** out) override {
        if (IsEqualIID(riid, IID_IUnknown)) {
            *out = static_cast<IUnknown*>(this);
            AddRef();
            return S_OK;
        }
        *out = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return refs.fetch_add(1, std::memory_order_relaxed) + 1; }
    ULONG STDMETHODCALLTYPE Release() override {
        const ULONG left = refs.fetch_sub(1, std::memory_order_acq_rel) - 1;
        if (left == 0) {
            // Decrement/erase `heaps->taken[heap]` BEFORE releasing `allocation` so a concurrent
            // heap destruction and `ID3D12Heap*` pointer reuse cannot be clobbered.
            if (pool >= 0 && pool < 5) {
                try {
                    std::lock_guard<std::mutex> g(heaps->lock);
                    auto it = heaps->taken.find(heap);
                    if (it != heaps->taken.end()) {
                        it->second.taken -= (std::min)(it->second.taken, size);
                        if (it->second.taken == 0) heaps->taken.erase(it);
                    }
                } catch (...) {
                    // Must never throw out of COM Release.
                }
            }
            allocation->Release();
            delete this;
        }
        return left;
    }
};

// Tracks direct CreateCommittedResource textures placed in MEMORY_POOL_L0 ASIDE (> 16 MiB).
struct AsideCommittedKeep final : IUnknown {
    std::atomic<ULONG> refs{1};
    Heaps* heaps;
    UINT64 size;

    AsideCommittedKeep(Heaps* h, UINT64 s) : heaps(h), size(s) {
        heaps->aside_committed.fetch_add(size, std::memory_order_relaxed);
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** out) override {
        if (IsEqualIID(riid, IID_IUnknown)) {
            *out = static_cast<IUnknown*>(this);
            AddRef();
            return S_OK;
        }
        *out = nullptr;
        return E_NOINTERFACE;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return refs.fetch_add(1, std::memory_order_relaxed) + 1; }
    ULONG STDMETHODCALLTYPE Release() override {
        const ULONG left = refs.fetch_sub(1, std::memory_order_acq_rel) - 1;
        if (left == 0) {
            heaps->aside_committed.fetch_sub(size, std::memory_order_relaxed);
            delete this;
        }
        return left;
    }
};

// The piece holding `allocation`, of `pool`; none where it could not be made (its count in
// `Heaps::taken`, or the piece itself, wanted memory there was not), and the allocation is then
// given back, as nothing holds it. Throws nothing.
static Piece* piece_for(Heaps* heaps, D3D12MA::Allocation* allocation, int pool) noexcept {
    try {
        return new Piece(heaps, allocation, pool);
    } catch (...) {
        // A constructor that throws leaves no count behind: the map's growth is the last step.
        allocation->Release();
        return nullptr;
    }
}

// The piece `texture` holds, with a reference; none for a texture not placed here.
static Piece* piece_of(ID3D12Resource* texture) {
    IUnknown* held = nullptr;
    UINT size = sizeof(held);
    if (FAILED(texture->GetPrivateData(PIECE, &size, &held)) || size != sizeof(held) || !held) return nullptr;
    return static_cast<Piece*>(held);
}

// DirectX-Headers exposes the COM return buffer explicitly on Windows GNU.
static D3D12_RESOURCE_ALLOCATION_INFO ask_device(ID3D12Device* device, const D3D12_RESOURCE_DESC* desc);

// Live probe verifying MEMORY_POOL_L0 stays in system RAM (not card VRAM).
// Immediately rejects UMA GPUs, zero-budget local segments, and (on Wine/Proton)
// adapters that fail to charge the NON_LOCAL segment.
static bool stays_off_the_card(ID3D12Device* device, IDXGIAdapter* adapter, Heaps* made) {
    D3D12_FEATURE_DATA_ARCHITECTURE1 arch = {};
    if (FAILED(device->CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE1, &arch, sizeof(arch))) || arch.UMA) {
        return false;
    }
    IDXGIAdapter3* adapter3 = nullptr;
    if (FAILED(adapter->QueryInterface(IID_PPV_ARGS(&adapter3))) || !adapter3) {
        return false;
    }
    DXGI_QUERY_VIDEO_MEMORY_INFO local_before = {};
    DXGI_QUERY_VIDEO_MEMORY_INFO nonlocal_before = {};
    const bool local_ok = SUCCEEDED(adapter3->QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &local_before));
    const bool nonlocal_ok =
        SUCCEEDED(adapter3->QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &nonlocal_before));
    if (!local_ok || local_before.Budget == 0) {
        adapter3->Release();
        return false;
    }
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    const bool on_wine = ntdll && GetProcAddress(ntdll, "wine_get_version") != nullptr;
    made->probe_on_wine = on_wine;

    D3D12_RESOURCE_DESC probe_desc = {};
    probe_desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    probe_desc.Width = 4096;
    probe_desc.Height = 2048;
    probe_desc.DepthOrArraySize = 1;
    probe_desc.MipLevels = 1;
    probe_desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    probe_desc.SampleDesc.Count = 1;
    probe_desc.Layout = D3D12_TEXTURE_LAYOUT_UNKNOWN;
    const D3D12_RESOURCE_ALLOCATION_INFO info = ask_device(device, &probe_desc);
    const UINT64 size = info.SizeInBytes;
    if (size == 0 || size == UINT64_MAX) {
        adapter3->Release();
        return false;
    }
    const UINT64 heap_size = (std::max)(UINT64(32ULL << 20), size);
    const D3D12_CPU_PAGE_PROPERTY props_try[2] = {
        D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
        D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
    };
    bool accepted = false;
    for (D3D12_CPU_PAGE_PROPERTY cpp : props_try) {
        D3D12_HEAP_DESC hd = {};
        hd.SizeInBytes = heap_size;
        hd.Properties.Type = D3D12_HEAP_TYPE_CUSTOM;
        hd.Properties.CPUPageProperty = cpp;
        hd.Properties.MemoryPoolPreference = D3D12_MEMORY_POOL_L0;
        hd.Alignment = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
        hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | D3D12MA_RECOMMENDED_HEAP_FLAGS;

        ID3D12Heap* heap = nullptr;
        HRESULT hr = device->CreateHeap(&hd, IID_PPV_ARGS(&heap));
        if (FAILED(hr)) {
            hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES;
            hr = device->CreateHeap(&hd, IID_PPV_ARGS(&heap));
        }
        if (FAILED(hr) || !heap) continue;

        ID3D12Resource* tex = nullptr;
        hr = device->CreatePlacedResource(heap, 0, &probe_desc, D3D12_RESOURCE_STATE_COMMON, nullptr, IID_PPV_ARGS(&tex));
        if (FAILED(hr) || !tex) {
            heap->Release();
            continue;
        }
        DXGI_QUERY_VIDEO_MEMORY_INFO local_after = {};
        DXGI_QUERY_VIDEO_MEMORY_INFO nonlocal_after = {};
        const bool la_ok = SUCCEEDED(adapter3->QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &local_after));
        const bool na_ok =
            SUCCEEDED(adapter3->QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &nonlocal_after));
        tex->Release();
        heap->Release();
        if (!la_ok) continue;

        const UINT64 local_delta =
            local_after.CurrentUsage > local_before.CurrentUsage ? local_after.CurrentUsage - local_before.CurrentUsage : 0;
        const UINT64 nonlocal_delta =
            (nonlocal_ok && na_ok && nonlocal_after.CurrentUsage > nonlocal_before.CurrentUsage)
                ? nonlocal_after.CurrentUsage - nonlocal_before.CurrentUsage
                : 0;
        made->probe_ran = true;
        made->probe_size = size;
        made->probe_local_delta = local_delta;
        made->probe_nonlocal_delta = nonlocal_delta;
        made->probe_cpp = static_cast<UINT32>(cpp);
        bool ok = local_delta < size / 2;
        if (on_wine) {
            ok = ok && nonlocal_ok && na_ok && nonlocal_before.Budget > 0 && nonlocal_delta >= size / 2;
        }
        if (ok) {
            made->pc_props = hd.Properties;
            accepted = true;
            break;
        }
    }
    adapter3->Release();
    return accepted;
}

// The allocator and its size-segregated pools of heaps.
static HRESULT create(ID3D12Device* device, IDXGIAdapter* adapter, UINT64 block, UINT32 flags, Heaps** heaps) {
    D3D12MA::ALLOCATOR_DESC desc = {};
    desc.pDevice = device;
    desc.pAdapter = adapter;
    // Includes DEFAULT_POOLS_NOT_ZEROED | MSAA_TEXTURES_ALWAYS_COMMITTED (never SINGLETHREADED).
    desc.Flags = D3D12MA_RECOMMENDED_ALLOCATOR_FLAGS;
    Heaps* made = new Heaps();
    made->block = block;
    made->cache = (flags & LARP_D3D12MA_INFO_CACHE) != 0;
    D3D12MA::g_LarpTlsfNarrowSearch.store((flags & LARP_D3D12MA_NARROW_SEARCH) != 0, std::memory_order_relaxed);
    for (int i = 0; i < 5; ++i) made->sizes[i] = block_for_pool(block, i);
    HRESULT hr = D3D12MA::CreateAllocator(&desc, &made->allocator);
    for (int i = 0; SUCCEEDED(hr) && i < 5; ++i) {
        D3D12MA::POOL_DESC pool = {};
        pool.Flags = D3D12MA_RECOMMENDED_POOL_FLAGS;
        pool.HeapProperties.Type = D3D12_HEAP_TYPE_DEFAULT;
        pool.HeapFlags = holds(i == 1) | D3D12MA_RECOMMENDED_HEAP_FLAGS;
        pool.BlockSize = made->sizes[i];
        hr = made->allocator->CreatePool(&pool, &made->pools[i]);
    }
    if (FAILED(hr)) {
        for (D3D12MA::Pool* pool : made->pools)
            if (pool) pool->Release();
        if (made->allocator) made->allocator->Release();
        delete made;
        return hr;
    }
    // Initialize lazy L0 ASIDE pools (0 bytes allocated until spilled into).
    if ((flags & LARP_D3D12MA_ASIDE_OFF) == 0 && stays_off_the_card(device, adapter, made)) {
        HRESULT phr = S_OK;
        for (int i = 0; SUCCEEDED(phr) && i < 2; ++i) {
            D3D12MA::POOL_DESC pool = {};
            pool.Flags = D3D12MA_RECOMMENDED_POOL_FLAGS;
            pool.HeapProperties = made->pc_props;
            pool.HeapFlags = D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | D3D12MA_RECOMMENDED_HEAP_FLAGS;
            pool.BlockSize = made->pc_sizes[i];
            pool.MinBlockCount = 0;
            phr = made->allocator->CreatePool(&pool, &made->pc_pools[i]);
        }
        if (SUCCEEDED(phr)) {
            made->pc_ready = true;
        } else {
            for (D3D12MA::Pool*& p : made->pc_pools) {
                if (p) p->Release();
                p = nullptr;
            }
        }
    }
    *heaps = made;
    return S_OK;
}

extern "C" HRESULT larp_d3d12ma_create(ID3D12Device* device, IDXGIAdapter* adapter, UINT64 block, UINT32 flags, Heaps** heaps) {
    *heaps = nullptr;
    return guarded([&] { return create(device, adapter, block, flags, heaps); });
}

// The most a texture takes at the default alignment for the small alignment to be asked for it.
// The host allows 4 KiB for a texture whose most detailed level is 64 KiB at most, and such a
// texture with all its levels takes under 128 KiB; the device says whether one asked is allowed.
static const UINT64 SMALL_MOST = 128 << 10;

// DirectX-Headers exposes the COM return buffer explicitly on Windows GNU.
static D3D12_RESOURCE_ALLOCATION_INFO ask_device(ID3D12Device* device, const D3D12_RESOURCE_DESC* desc) {
#if defined(_MSC_VER) || !defined(_WIN32)
    return device->GetResourceAllocationInfo(0, 1, desc);
#else
    D3D12_RESOURCE_ALLOCATION_INFO info;
    return *device->GetResourceAllocationInfo(&info, 0, 1, desc);
#endif
}

// What `desc` takes: kept by description with the cache (answers the device refused are not kept).
static D3D12_RESOURCE_ALLOCATION_INFO allocation_info(Heaps* heaps, ID3D12Device* device,
                                                      const D3D12_RESOURCE_DESC* desc) {
    if (!heaps->cache) return ask_device(device, desc);
    const InfoKey key = key_of(desc);
    {
        std::shared_lock<std::shared_mutex> read(heaps->infoLock);
        auto found = heaps->infos.find(key);
        if (found != heaps->infos.end()) return found->second;
    }
    const D3D12_RESOURCE_ALLOCATION_INFO info = ask_device(device, desc);
    if (info.SizeInBytes == UINT64_MAX) return info;
    try {
        std::unique_lock<std::shared_mutex> write(heaps->infoLock);
        if (heaps->infos.size() >= INFO_KEPT) heaps->infos.clear();
        heaps->infos.emplace(key, info);
    } catch (...) {
        // Not kept: asked again next time.
    }
    return info;
}

// Helpers for the layer's unit tests.
extern "C" int larp_d3d12ma_info_key_equal(const D3D12_RESOURCE_DESC* a, const D3D12_RESOURCE_DESC* b) {
    return key_of(a) == key_of(b) ? 1 : 0;
}

extern "C" int larp_d3d12ma_pool_for(int target, int on_small, UINT64 size, UINT64 block) {
    return pool_for(target != 0, on_small != 0, size, block);
}

extern "C" UINT64 larp_d3d12ma_block_for_pool(UINT64 block, int pool) {
    return block_for_pool(block, pool);
}

// What `desc` takes placed on 4 KiB, where that is allowed and is less than `whole` (what it takes
// at the default alignment): `desc` then names that alignment, as the placed texture's description
// must. Not for a target (the host allows those only the default) nor a texture of several samples.
// A host that cannot place on 4 KiB answers with the default alignment, with a size made larger so
// that it can align the texture itself (vkd3d-proton, where the driver wants more), or with no
// size: each leaves `desc` as it was.
static bool on_4k(Heaps* heaps, ID3D12Device* device, D3D12_RESOURCE_DESC* desc, D3D12_RESOURCE_ALLOCATION_INFO* whole) {
    if (whole->SizeInBytes > SMALL_MOST || desc->Alignment != 0 || desc->SampleDesc.Count != 1 ||
        desc->Layout != D3D12_TEXTURE_LAYOUT_UNKNOWN || desc->Dimension == D3D12_RESOURCE_DIMENSION_BUFFER ||
        (desc->Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)))
        return false;
    desc->Alignment = D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT;
    const D3D12_RESOURCE_ALLOCATION_INFO on = allocation_info(heaps, device, desc);
    if (on.SizeInBytes != UINT64_MAX && on.Alignment == D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT &&
        on.SizeInBytes < whole->SizeInBytes) {
        *whole = on;
        return true;
    }
    desc->Alignment = 0;
    return false;
}

// A texture of `desc` in `state` placed at `piece`, which it holds from then on; the piece is given
// back where it cannot be made. (LarpCity PR #5691.)
static HRESULT made_at(Heaps* heaps, ID3D12Device* device, Piece* piece, const D3D12_RESOURCE_DESC* desc,
                       D3D12_RESOURCE_STATES state, ID3D12Resource** texture) {
    (void)heaps;
    *texture = nullptr;
    HRESULT hr = device->CreatePlacedResource(piece->heap, piece->allocation->GetOffset(), desc, state, nullptr,
                                              IID_PPV_ARGS(texture));
    if (SUCCEEDED(hr)) hr = (*texture)->SetPrivateDataInterface(PIECE, piece);
    // The texture holds the piece now; where it does not, this gives the piece back.
    piece->Release();
    if (FAILED(hr) && *texture) {
        (*texture)->Release();
        *texture = nullptr;
    }
    return hr;
}

// Direct CreateCommittedResource for oversized (> block) or MSAA textures so D3D12
// avoids hidden 4 MiB MSAA heap-alignment rounding bloat and preserves native fast-clear/CCS/HiZ.
static HRESULT create_committed(
    ID3D12Device* device,
    const D3D12_HEAP_PROPERTIES& hp,
    const D3D12_RESOURCE_DESC* desc,
    D3D12_RESOURCE_STATES state,
    ID3D12Resource** out)
{
    *out = nullptr;
    D3D12_RESOURCE_DESC d = *desc;
    d.Alignment = 0; // Never carry 4K small-alignment into committed/MSAA CreateCommittedResource.
    // NEVER pass ALLOW_ONLY_* / DENY_* to CreateCommittedResource (E_INVALIDARG per D3D12 spec).
    HRESULT hr = device->CreateCommittedResource(
        &hp, D3D12MA_RECOMMENDED_HEAP_FLAGS, &d, state, nullptr, IID_PPV_ARGS(out));
    if (FAILED(hr)) {
        hr = device->CreateCommittedResource(
            &hp, D3D12_HEAP_FLAG_NONE, &d, state, nullptr, IID_PPV_ARGS(out));
    }
    return hr;
}

// Try placing in free space of existing card pools (`NEVER_ALLOCATE`): primary first,
// then on non-RT textures try remaining active non-RT pools with identical heap flags.
// NEVER cross-allocate into or out of RT/DS pool [1].
static HRESULT try_free_card(Heaps* heaps, const D3D12_RESOURCE_ALLOCATION_INFO* info,
                             bool target, int primary, D3D12MA::Allocation** out, int* out_pool) {
    D3D12MA::ALLOCATION_DESC in = {};
    in.CustomPool = heaps->pools[primary];
    in.Flags = D3D12MA::ALLOCATION_FLAG_STRATEGY_MIN_MEMORY | D3D12MA::ALLOCATION_FLAG_NEVER_ALLOCATE;
    HRESULT hr = heaps->allocator->AllocateMemory(&in, info, out);
    if (SUCCEEDED(hr)) {
        *out_pool = primary;
        return hr;
    }
    if (target) return hr;
    static const int NON_RT_POOLS[4] = { 0, 2, 3, 4 };
    for (int p : NON_RT_POOLS) {
        if (p == primary || !heaps->pools[p] || heaps->sizes[p] < info->SizeInBytes) continue;
        in.CustomPool = heaps->pools[p];
        hr = heaps->allocator->AllocateMemory(&in, info, out);
        if (SUCCEEDED(hr)) {
            *out_pool = p;
            return hr;
        }
    }
    return hr;
}

// Allocate a sampled-only non-RT/non-UAV texture into L0 ASIDE (`pc_pools` or
// `AsideCommittedKeep` when larger than the 16 MiB block). Sets `how = 8` or `how = 10` (`8 | 2`).
static HRESULT alloc_aside(Heaps* heaps, ID3D12Device* device, const D3D12_RESOURCE_DESC* desc,
                           const D3D12_RESOURCE_ALLOCATION_INFO* info, bool on_small,
                           D3D12_RESOURCE_STATES state, ID3D12Resource** texture, UINT32* how) {
    *texture = nullptr;
    if (!heaps->pc_ready) return E_FAIL;
    const int idx = on_small ? 1 : 0;
    if (info->SizeInBytes <= heaps->pc_sizes[idx] && heaps->pc_pools[idx]) {
        D3D12MA::ALLOCATION_DESC in = {};
        in.CustomPool = heaps->pc_pools[idx];
        in.Flags = D3D12MA::ALLOCATION_FLAG_STRATEGY_MIN_MEMORY;
        D3D12MA::Allocation* allocation = nullptr;
        HRESULT hr = heaps->allocator->AllocateMemory(&in, info, &allocation);
        if (FAILED(hr)) return hr;
        Piece* piece = piece_for(heaps, allocation, PC_POOL_BASE + idx);
        if (!piece) return E_OUTOFMEMORY;
        hr = made_at(heaps, device, piece, desc, state, texture);
        if (SUCCEEDED(hr)) *how = 8;
        return hr;
    }
    HRESULT hr = create_committed(device, heaps->pc_props, desc, state, texture);
    if (FAILED(hr)) return hr;
    AsideCommittedKeep* keep = nullptr;
    try {
        keep = new AsideCommittedKeep(heaps, info->SizeInBytes);
    } catch (...) {
        (*texture)->Release();
        *texture = nullptr;
        return E_OUTOFMEMORY;
    }
    hr = (*texture)->SetPrivateDataInterface(ASIDE_KEEP, keep);
    keep->Release();
    if (FAILED(hr)) {
        (*texture)->Release();
        *texture = nullptr;
        return hr;
    }
    *how = 8 | 2;
    return S_OK;
}

// A texture of `desc` in `state`, placed in a piece of `info`'s size and alignment (what the device
// answered for `desc`) of a heap, of the pool of the textures on 4 KiB with `on_small`; `how` as
// `larp_d3d12ma_texture`'s, without the 4.
// `grow`: 0 = card free then grow; 1 = card grow; 2 = card free then ASIDE; 3 = card free/grow then ASIDE.
static HRESULT place(Heaps* heaps, ID3D12Device* device, const D3D12_RESOURCE_DESC* desc,
                     const D3D12_RESOURCE_ALLOCATION_INFO* info, bool on_small, D3D12_RESOURCE_STATES state, int grow,
                     ID3D12Resource** texture, UINT32* how) {
    *texture = nullptr;
    *how = 0;
    const bool target = (desc->Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)) != 0;
    const bool uav = (desc->Flags & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) != 0;
    const bool sampled_only = !target && !uav && desc->SampleDesc.Count <= 1;
    if (desc->SampleDesc.Count > 1) {
        D3D12_HEAP_PROPERTIES hp = {};
        hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        *how = 2;
        return create_committed(device, hp, desc, state, texture);
    }
    // Check ASIDE eligibility BEFORE `info->SizeInBytes > heaps->block` so 2K/4K textures can spill to L0.
    if ((grow == 2 || grow == 3) && sampled_only && heaps->pc_ready) {
        if (info->SizeInBytes <= heaps->block) {
            int primary = pool_for(false, on_small, info->SizeInBytes, heaps->block);
            int chosen = primary;
            D3D12MA::Allocation* allocation = nullptr;
            if (SUCCEEDED(try_free_card(heaps, info, false, primary, &allocation, &chosen))) {
                Piece* piece = piece_for(heaps, allocation, chosen);
                if (!piece) return E_OUTOFMEMORY;
                return made_at(heaps, device, piece, desc, state, texture);
            }
            if (grow == 3) {
                D3D12MA::ALLOCATION_DESC in = {};
                in.CustomPool = heaps->pools[primary];
                in.Flags = D3D12MA::ALLOCATION_FLAG_STRATEGY_MIN_MEMORY;
                if (SUCCEEDED(heaps->allocator->AllocateMemory(&in, info, &allocation))) {
                    Piece* piece = piece_for(heaps, allocation, primary);
                    if (!piece) return E_OUTOFMEMORY;
                    *how = 1;
                    return made_at(heaps, device, piece, desc, state, texture);
                }
            }
        }
        if (SUCCEEDED(alloc_aside(heaps, device, desc, info, on_small, state, texture, how))) {
            return S_OK;
        }
        // L0 allocation failed: fall through to Card path.
    }
    if (info->SizeInBytes > heaps->block) {
        D3D12_HEAP_PROPERTIES hp = {};
        hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        *how = 2;
        return create_committed(device, hp, desc, state, texture);
    }
    D3D12MA::Allocation* allocation = nullptr;
    HRESULT hr;
    int pool = pool_for(target, on_small, info->SizeInBytes, heaps->block);
    if (grow == 1 || grow == 3) {
        D3D12MA::ALLOCATION_DESC in = {};
        in.CustomPool = heaps->pools[pool];
        in.Flags = D3D12MA::ALLOCATION_FLAG_STRATEGY_MIN_MEMORY;
        hr = heaps->allocator->AllocateMemory(&in, info, &allocation);
    } else {
        int chosen = pool;
        hr = try_free_card(heaps, info, target, pool, &allocation, &chosen);
        if (SUCCEEDED(hr)) {
            pool = chosen;
        } else {
            D3D12MA::ALLOCATION_DESC in = {};
            in.CustomPool = heaps->pools[pool];
            in.Flags = D3D12MA::ALLOCATION_FLAG_STRATEGY_MIN_MEMORY;
            hr = heaps->allocator->AllocateMemory(&in, info, &allocation);
            *how = 1;
        }
    }
    if (FAILED(hr)) return hr;
    Piece* piece = piece_for(heaps, allocation, pool);
    if (!piece) return E_OUTOFMEMORY;
    return made_at(heaps, device, piece, desc, state, texture);
}

// A texture of `asked` in `state`, placed in a piece of a heap; `bytes` is the piece's size. With
// `grow` its pool may make a heap for it; without, it is placed in the heaps there are, and only
// where none has room is a heap made all the same (`how` 1: the texture is needed). A texture
// larger than a heap gets a heap of its own (`how` 2). `how` has 4 added for a texture placed on
// 4 KiB, and `saved` is what that took less than the default alignment would have. `how` has 8
// added when allocated in MEMORY_POOL_L0 ASIDE.
static HRESULT texture_placed(Heaps* heaps, ID3D12Device* device, const D3D12_RESOURCE_DESC* asked,
                              D3D12_RESOURCE_STATES state, int grow, ID3D12Resource** texture,
                              UINT64* bytes, UINT32* how, UINT64* saved) {
    D3D12_RESOURCE_DESC desc = *asked;
    const D3D12_RESOURCE_ALLOCATION_INFO whole = allocation_info(heaps, device, &desc);
    if (whole.SizeInBytes == UINT64_MAX) return E_INVALIDARG;
    D3D12_RESOURCE_ALLOCATION_INFO info = whole;
    if (on_4k(heaps, device, &desc, &info)) {
        *bytes = info.SizeInBytes;
        if (SUCCEEDED(place(heaps, device, &desc, &info, true, state, grow, texture, how))) {
            *how += 4;
            *saved = whole.SizeInBytes - info.SizeInBytes;
            return S_OK;
        }
        desc.Alignment = 0;
    }
    *bytes = whole.SizeInBytes;
    return place(heaps, device, &desc, &whole, false, state, grow, texture, how);
}

extern "C" HRESULT larp_d3d12ma_texture(Heaps* heaps, ID3D12Device* device, const D3D12_RESOURCE_DESC* asked,
                                           D3D12_RESOURCE_STATES state, int grow, ID3D12Resource** texture,
                                           UINT64* bytes, UINT32* how, UINT64* saved) {
    *texture = nullptr;
    *how = 0;
    *saved = 0;
    *bytes = 0;
    return guarded([&] { return texture_placed(heaps, device, asked, state, grow, texture, bytes, how, saved); });
}

// Strictly pooled card heaps (`pools[0..5]`): direct `CreateCommittedResource` textures
// (`how & 3 == 2`) are tracked separately via `hostmem::committed_sized`.
extern "C" void larp_d3d12ma_bytes(Heaps* heaps, UINT64* all, UINT64* taken) {
    *all = 0;
    *taken = 0;
    for (D3D12MA::Pool* pool : heaps->pools) {
        if (!pool) continue;
        D3D12MA::Statistics s = {};
        pool->GetStatistics(&s);
        *all += s.BlockBytes;
        *taken += s.AllocationBytes;
    }
}

// Total bytes held in completely empty blocks across all texture pools.
extern "C" UINT64 larp_d3d12ma_empty_bytes(Heaps* heaps) {
    if (!heaps) return 0;
    UINT64 empty = 0;
    for (D3D12MA::Pool* pool : heaps->pools) {
        if (pool) empty += pool->GetEmptyBlockBytes();
    }
    if (heaps->pc_ready) {
        for (D3D12MA::Pool* pool : heaps->pc_pools) {
            if (pool) empty += pool->GetEmptyBlockBytes();
        }
    }
    return empty;
}

// Releases spare empty blocks across texture pools (largest empty pool first)
// until total empty block bytes is at or below `max_bytes`, returning total bytes freed.
extern "C" UINT64 larp_d3d12ma_keep_empty(Heaps* heaps, UINT64 max_bytes) {
    if (!heaps) return 0;
    UINT64 total_freed = 0;
    UINT64 empty = larp_d3d12ma_empty_bytes(heaps);
    while (empty > max_bytes) {
        D3D12MA::Pool* best = nullptr;
        UINT64 best_bytes = 0;
        for (D3D12MA::Pool* pool : heaps->pools) {
            if (!pool) continue;
            const UINT64 b = pool->GetEmptyBlockBytes();
            if (b > best_bytes) {
                best_bytes = b;
                best = pool;
            }
        }
        if (heaps->pc_ready) {
            for (D3D12MA::Pool* pool : heaps->pc_pools) {
                if (!pool) continue;
                const UINT64 b = pool->GetEmptyBlockBytes();
                if (b > best_bytes) {
                    best_bytes = b;
                    best = pool;
                }
            }
        }
        if (!best || best_bytes == 0) break;
        UINT64 freed = 0;
        if (!best->ReleaseOneEmptyBlock(&freed)) break;
        total_freed += freed;
        empty = (freed < empty) ? (empty - freed) : 0;
    }
    return total_freed;
}

// L0 ASIDE bytes (`pc_pools[0..2]` + `aside_committed`), strictly isolated from card stats.
extern "C" void larp_d3d12ma_aside_bytes(Heaps* heaps, UINT64* all, UINT64* taken) {
    *all = 0;
    *taken = 0;
    if (!heaps || !heaps->pc_ready) return;
    for (D3D12MA::Pool* pool : heaps->pc_pools) {
        if (!pool) continue;
        D3D12MA::Statistics s = {};
        pool->GetStatistics(&s);
        *all += s.BlockBytes;
        *taken += s.AllocationBytes;
    }
    const UINT64 committed = heaps->aside_committed.load(std::memory_order_relaxed);
    *all += committed;
    *taken += committed;
}

extern "C" int larp_d3d12ma_has_aside(Heaps* heaps) {
    return (heaps && heaps->pc_ready) ? 1 : 0;
}

extern "C" int larp_d3d12ma_aside_probe(Heaps* heaps, UINT64* size, UINT64* local_delta,
                                         UINT64* nonlocal_delta, UINT32* cpp, int* on_wine) {
    if (!heaps || !heaps->probe_ran) return 0;
    *size = heaps->probe_size;
    *local_delta = heaps->probe_local_delta;
    *nonlocal_delta = heaps->probe_nonlocal_delta;
    *cpp = heaps->probe_cpp;
    *on_wine = heaps->probe_on_wine ? 1 : 0;
    return 1;
}

// The pools' heaps: their count and bytes (a pass over them, for a line said now and then). What
// `larp_d3d12ma_bytes` counts beyond these bytes is in heaps of one texture.
extern "C" void larp_d3d12ma_blocks(Heaps* heaps, UINT64* count, UINT64* bytes) {
    *count = 0;
    *bytes = 0;
    for (D3D12MA::Pool* pool : heaps->pools) {
        D3D12MA::Statistics s = {};
        pool->GetStatistics(&s);
        *count += s.BlockCount;
        *bytes += s.BlockBytes;
    }
}

// Where `texture` lies: the heap of the pools it was placed in (as a number; 0 for a texture with
// a heap of its own or not placed here), the bytes taken in that heap, and the heap's size.
// (LarpCity PR #5691.)
extern "C" void larp_d3d12ma_where(Heaps* heaps, ID3D12Resource* texture, UINT64* heap, UINT64* taken, UINT64* size) {
    *heap = 0;
    *taken = 0;
    *size = 0;
    Piece* piece = piece_of(texture);
    if (!piece) return;
    // A lock that cannot be taken answers as for a texture not placed here.
    guarded([&]() -> HRESULT {
        if (piece->pool >= 0 && piece->pool < 5) {
            std::lock_guard<std::mutex> g(heaps->lock);
            auto it = heaps->taken.find(piece->heap);
            *heap = reinterpret_cast<UINT64>(piece->heap);
            *taken = it == heaps->taken.end() ? 0 : it->second.taken;
            *size = heaps->sizes[piece->pool];
        }
        return S_OK;
    });
    piece->Release();
}

struct SparseCandidate {
    UINT64 taken;
    UINT64 heap;
    int pool;
};

static void classify_heap(UINT64 heap, UINT64 taken, UINT64 size, int pool, UINT64 most,
                          std::vector<SparseCandidate>& found, UINT64 elsewhere[5]) {
    // A target's heap (pool 1) is in the map too; its pieces are never moved.
    if (pool < 0 || pool >= 5 || pool == 1 || size == 0) return;
    if (taken * 1000 <= size * most) {
        growth();
        found.push_back(SparseCandidate{ taken, heap, pool });
    } else {
        elsewhere[pool] += size - (std::min)(taken, size);
    }
}

static void finish_sparse(std::vector<SparseCandidate>& found, const UINT64 elsewhere[5],
                          UINT64* sparse, UINT64 cap, UINT64* count, UINT64* free) {
    // Keep only sparse heaps whose own pool has free space in denser heaps: `relocate` can only
    // move a texture into a denser heap of its own pool.
    bool has_eligible[5] = {};
    found.erase(
        std::remove_if(found.begin(), found.end(), [&](const SparseCandidate& c) {
            if (elsewhere[c.pool] == 0) return true;
            has_eligible[c.pool] = true;
            return false;
        }),
        found.end());
    std::sort(found.begin(), found.end(), [](const SparseCandidate& a, const SparseCandidate& b) {
        return a.taken < b.taken || (a.taken == b.taken && a.heap < b.heap);
    });
    UINT64 total_free = 0;
    for (int p = 0; p < 5; ++p) {
        if (has_eligible[p]) total_free += elsewhere[p];
    }
    // Written only once the list is whole: a failure above leaves the empty answer.
    for (const SparseCandidate& c : found) {
        if (*count == cap) break;
        sparse[(*count)++] = c.heap;
    }
    *free = total_free;
}

// The heaps of the non-target pools that hold no more than `most` thousandths of their size and
// whose own pool has denser heaps with free space (`elsewhere[pool] > 0`), least taken first, at
// most `cap` of them into `sparse` (as numbers, as `larp_d3d12ma_where` gives them); `count` is
// how many. `free` is the sum of `elsewhere[p]` over pools that have at least one eligible sparse
// heap. Where the list could not be grown, no heap is found and nothing is free. (LarpCity PR #5691.)
extern "C" void larp_d3d12ma_sparse(Heaps* heaps, UINT64 most, UINT64* sparse, UINT64 cap, UINT64* count, UINT64* free) {
    *count = 0;
    *free = 0;
    guarded([&]() -> HRESULT {
        std::vector<SparseCandidate> found;
        UINT64 elsewhere[5] = {};
        {
            std::lock_guard<std::mutex> g(heaps->lock);
            for (const auto& [heap, held] : heaps->taken) {
                const UINT64 size = (held.pool >= 0 && held.pool < 5) ? heaps->sizes[held.pool] : 0;
                classify_heap(reinterpret_cast<UINT64>(heap), held.taken, size, held.pool, most, found, elsewhere);
            }
        }
        // Require a contiguous unused hole strictly inside denser destination blocks
        // (`taken > sizes[p] * most / 1000`) large enough for the pool's minimum
        // texture class so large holes in sparse source heaps never masquerade as
        // usable destination space.
        constexpr UINT64 MIN_HOLE[5] = { 64ull << 10, 0, 16ull << 10, 1ull << 20, 4ull << 20 };
        for (int p : {0, 2, 3, 4}) {
            if (elsewhere[p] == 0 || !heaps->pools[p]) continue;
            const UINT64 min_dest_taken = (heaps->sizes[p] * most) / 1000;
            const UINT64 max_hole = heaps->pools[p]->MaxUnusedRangeInDenserBlocks(min_dest_taken);
            if (max_hole < MIN_HOLE[p]) {
                elsewhere[p] = 0;
            }
        }
        finish_sparse(found, elsewhere, sparse, cap, count, free);
        return S_OK;
    });
}

// Unit-test entry point exercising the exact per-pool sparse selection logic on synthetic heaps.
struct TestHeap {
    UINT64 heap;
    UINT64 taken;
    UINT64 size;
    int pool;
};

extern "C" void larp_d3d12ma_sparse_test(const TestHeap* entries, UINT64 n, UINT64 most,
                                         UINT64* sparse, UINT64 cap, UINT64* count, UINT64* free) {
    *count = 0;
    *free = 0;
    guarded([&]() -> HRESULT {
        std::vector<SparseCandidate> found;
        UINT64 elsewhere[5] = {};
        for (UINT64 i = 0; i < n; ++i) {
            classify_heap(entries[i].heap, entries[i].taken, entries[i].size, entries[i].pool, most, found, elsewhere);
        }
        finish_sparse(found, elsewhere, sparse, cap, count, free);
        return S_OK;
    });
}

// A texture like `old` (its description and pool) in `state`, placed in the free space of a heap
// there is that holds at least as much as `old`'s heap holds: no heap is made for it. `old` is
// left as it is; the caller copies it into the new texture and lets it go. Fails (E_FAIL) where
// there is no such place, or `old` was not placed in a non-target pool's heap. (LarpCity PR #5691.)
static HRESULT relocate(Heaps* heaps, ID3D12Device* device, ID3D12Resource* old, D3D12_RESOURCE_STATES state,
                        ID3D12Resource** texture, UINT64* bytes) {
    Piece* from = piece_of(old);
    if (!from) return E_FAIL;
    const int pool = from->pool;
    ID3D12Heap* const old_heap = from->heap;
    from->Release();
    if (pool < 0 || pool >= 5 || pool == 1) return E_FAIL;
#if defined(_MSC_VER) || !defined(_WIN32)
    const D3D12_RESOURCE_DESC desc = old->GetDesc();
#else
    D3D12_RESOURCE_DESC desc;
    old->GetDesc(&desc);
#endif
    const D3D12_RESOURCE_ALLOCATION_INFO info = allocation_info(heaps, device, &desc);
    if (info.SizeInBytes == UINT64_MAX || info.SizeInBytes == 0) return E_FAIL;
    D3D12MA::ALLOCATION_DESC in = {};
    in.CustomPool = heaps->pools[pool];
    in.Flags = D3D12MA::ALLOCATION_FLAG_STRATEGY_MIN_MEMORY | D3D12MA::ALLOCATION_FLAG_NEVER_ALLOCATE;
    D3D12MA::Allocation* allocation = nullptr;
    HRESULT hr = heaps->allocator->AllocateMemory(&in, &info, &allocation);
    if (FAILED(hr)) return hr;
    // Only into a heap that holds at least as much as the one it leaves, or the move frees nothing.
    bool denser = false;
    try {
        if (allocation->GetHeap() != old_heap) {
            std::lock_guard<std::mutex> g(heaps->lock);
            auto at = heaps->taken.find(allocation->GetHeap());
            auto was = heaps->taken.find(old_heap);
            const UINT64 there = at == heaps->taken.end() ? 0 : at->second.taken;
            const UINT64 here = was == heaps->taken.end() ? 0 : was->second.taken;
            denser = there >= here;
        }
    } catch (...) {
        // Nothing holds the allocation yet.
        allocation->Release();
        throw;
    }
    if (!denser) {
        allocation->Release();
        return E_FAIL;
    }
    *bytes = allocation->GetSize();
    Piece* piece = piece_for(heaps, allocation, pool);
    if (!piece) {
        *bytes = 0;
        return E_OUTOFMEMORY;
    }
    return made_at(heaps, device, piece, &desc, state, texture);
}

extern "C" HRESULT larp_d3d12ma_relocate(Heaps* heaps, ID3D12Device* device, ID3D12Resource* old,
                                         D3D12_RESOURCE_STATES state, ID3D12Resource** texture, UINT64* bytes) {
    *texture = nullptr;
    *bytes = 0;
    HRESULT hr = guarded([&] { return relocate(heaps, device, old, state, texture, bytes); });
    if (FAILED(hr)) *bytes = 0;
    return hr;
}

// Move a sampled-only texture between Card (`DEFAULT`) and L0 `ASIDE`:
// `to`: 0 = Card (may grow), 1 = Aside, 2 = CardFree (`NEVER_ALLOCATE` only).
// Rejects RT/DS/UAV/MSAA with E_INVALIDARG. Returns S_FALSE if already in target pool.
static HRESULT move_tex(Heaps* heaps, ID3D12Device* device, ID3D12Resource* old_tex,
                        D3D12_RESOURCE_STATES state, int to, ID3D12Resource** texture,
                        UINT64* bytes, UINT32* how) {
    *texture = nullptr;
    *bytes = 0;
    *how = 0;
    if (!heaps || !device || !old_tex || to < 0 || to > 2) return E_INVALIDARG;
#if defined(_MSC_VER) || !defined(_WIN32)
    D3D12_RESOURCE_DESC desc = old_tex->GetDesc();
#else
    D3D12_RESOURCE_DESC desc;
    old_tex->GetDesc(&desc);
#endif
    const bool target = (desc.Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)) != 0;
    const bool uav = (desc.Flags & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) != 0;
    if (target || uav || desc.SampleDesc.Count != 1) return E_INVALIDARG;

    bool currently_aside = false;
    Piece* from = piece_of(old_tex);
    if (from) {
        currently_aside = (from->pool >= PC_POOL_BASE);
        from->Release();
    } else {
        D3D12_HEAP_PROPERTIES hp = {};
        if (FAILED(old_tex->GetHeapProperties(&hp, nullptr))) return E_INVALIDARG;
        if (hp.Type == D3D12_HEAP_TYPE_CUSTOM && hp.MemoryPoolPreference == D3D12_MEMORY_POOL_L0) {
            currently_aside = true;
        } else if (hp.Type == D3D12_HEAP_TYPE_DEFAULT) {
            currently_aside = false;
        } else {
            return E_INVALIDARG;
        }
    }
    if ((to == 1 && currently_aside) || ((to == 0 || to == 2) && !currently_aside)) {
        return S_FALSE;
    }

    const D3D12_RESOURCE_ALLOCATION_INFO info = allocation_info(heaps, device, &desc);
    if (info.SizeInBytes == UINT64_MAX || info.SizeInBytes == 0) return E_INVALIDARG;
    const bool on_small = (desc.Alignment == D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
    *bytes = info.SizeInBytes;

    if (to == 1) {
        HRESULT hr = alloc_aside(heaps, device, &desc, &info, on_small, state, texture, how);
        if (SUCCEEDED(hr) && on_small) *how += 4;
        return hr;
    }
    if (to == 2) {
        if (info.SizeInBytes > heaps->block) return E_OUTOFMEMORY;
        int primary = pool_for(false, on_small, info.SizeInBytes, heaps->block);
        int chosen = primary;
        D3D12MA::Allocation* allocation = nullptr;
        HRESULT hr = try_free_card(heaps, &info, false, primary, &allocation, &chosen);
        if (FAILED(hr)) return E_OUTOFMEMORY;
        Piece* piece = piece_for(heaps, allocation, chosen);
        if (!piece) return E_OUTOFMEMORY;
        hr = made_at(heaps, device, piece, &desc, state, texture);
        if (SUCCEEDED(hr)) *how = on_small ? 4 : 0;
        return hr;
    }
    HRESULT hr = place(heaps, device, &desc, &info, on_small, state, 1, texture, how);
    if (SUCCEEDED(hr) && on_small) *how += 4;
    return hr;
}

extern "C" HRESULT larp_d3d12ma_move(Heaps* heaps, ID3D12Device* device, ID3D12Resource* old_tex,
                                     int state, int to, ID3D12Resource** texture, UINT64* bytes, UINT32* how) {
    *texture = nullptr;
    *bytes = 0;
    *how = 0;
    HRESULT hr = guarded([&] {
        return move_tex(heaps, device, old_tex, static_cast<D3D12_RESOURCE_STATES>(state), to, texture, bytes, how);
    });
    if (FAILED(hr) || hr == S_FALSE) {
        *bytes = 0;
        *how = 0;
    }
    return hr;
}

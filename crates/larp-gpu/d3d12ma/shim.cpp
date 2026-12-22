// The layer's use of D3D12 Memory Allocator (D3D12MemAlloc.h, D3D12MemAlloc.cpp: AMD's, v3.3.0, as
// released but for the pools' spare heaps, marked "larp's patch"; LICENSE.txt, NOTICES.txt), as C
// functions for `larp_gpu::texheap`.
//
// A texture is placed in a piece of a heap of one of three pools of the allocator's: by what the heap
// may hold (textures that are targets, and those that are not: as the lowest heap tier wants them),
// and the textures placed on 4 KiB apart from the others (below).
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
// the texture, whoever held it last.
//
// A pool may keep a spare heap (`larp_d3d12ma_spare`): made ahead on another thread with the pool's
// lock not held (`Pool::MakeSpareHeap`, larp's patch of the allocator), and kept empty, out of the
// allocator's rule for empty heaps, until a texture that finds no room in the other heaps is placed
// in it. A texture so finds a heap there is, never one made on its own thread.
#include <atomic>
#include <chrono>
#include <cstring>
#include <shared_mutex>
#include <unordered_map>

#include "D3D12MemAlloc.h"

// {5C2E8E1B-93F4-4B0C-A6D1-3E7F0B2A9C44}
static const GUID PIECE = { 0x5c2e8e1b, 0x93f4, 0x4b0c, { 0xa6, 0xd1, 0x3e, 0x7f, 0x0b, 0x2a, 0x9c, 0x44 } };

namespace D3D12MA {
// D3D12MemAlloc.cpp (larp's patch): the allocator's worst-case search of a heap narrowed to the lists
// that can hold the allocation. One for the process: there is one allocator.
extern std::atomic<bool> g_LarpTlsfNarrowSearch;
}

// `larp_d3d12ma_create`'s flags.
static const UINT32 LARP_D3D12MA_INFO_CACHE = 1;
static const UINT32 LARP_D3D12MA_NARROW_SEARCH = 2;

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
    // `LARP_TEXTURE_ALLOC_INFO_CACHE`: what the device answered for a description is kept (`allocation_info`).
    bool cache = false;
    std::shared_mutex info_lock;
    std::unordered_map<InfoKey, D3D12_RESOURCE_ALLOCATION_INFO, InfoKeyHash> infos;
    D3D12MA::Allocator* allocator;
    // [0] textures that are no targets, [1] targets, [2] textures placed on 4 KiB (no targets).
    D3D12MA::Pool* pools[3];
    UINT64 block;
    // Whether a texture has been placed in each pool.
    std::atomic<bool> used[3];
    // `LARP_HEAP_TRIM`: pieces taken best-fit (`larp_d3d12ma_best_fit`), set before the first texture.
    bool best_fit;
};

static D3D12_HEAP_FLAGS holds(int target) {
    return target ? D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES : D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES;
}

// The allocator and its pools of heaps of `block` bytes; `flags` of `LARP_D3D12MA_INFO_CACHE` and
// `LARP_D3D12MA_NARROW_SEARCH`.
extern "C" HRESULT larp_d3d12ma_create(ID3D12Device* device, IDXGIAdapter* adapter, UINT64 block, UINT32 flags,
                                          Heaps** heaps) {
    *heaps = nullptr;
    D3D12MA::ALLOCATOR_DESC desc = {};
    desc.pDevice = device;
    desc.pAdapter = adapter;
    // A heap is not zeroed at its making: a piece holds what the texture before it held anyway.
    desc.Flags = D3D12MA::ALLOCATOR_FLAG_DEFAULT_POOLS_NOT_ZEROED;
    Heaps* made = new Heaps();
    made->block = block;
    made->cache = (flags & LARP_D3D12MA_INFO_CACHE) != 0;
    D3D12MA::g_LarpTlsfNarrowSearch.store((flags & LARP_D3D12MA_NARROW_SEARCH) != 0, std::memory_order_relaxed);
    HRESULT hr = D3D12MA::CreateAllocator(&desc, &made->allocator);
    for (int i = 0; SUCCEEDED(hr) && i < 3; ++i) {
        D3D12MA::POOL_DESC pool = {};
        pool.HeapProperties.Type = D3D12_HEAP_TYPE_DEFAULT;
        pool.HeapFlags = holds(i == 1) | D3D12MA_RECOMMENDED_HEAP_FLAGS;
        pool.BlockSize = block;
        hr = made->allocator->CreatePool(&pool, &made->pools[i]);
        // The name each heap of the pool is given (larp's patch), for a device-removal report.
        static const wchar_t* const NAMES[3] = {L"streamed textures' heap (no targets)", L"streamed textures' heap (targets)",
                                                L"streamed textures' heap (on 4 KiB)"};
        if (SUCCEEDED(hr)) made->pools[i]->SetName(NAMES[i]);
    }
    if (FAILED(hr)) {
        for (D3D12MA::Pool* pool : made->pools)
            if (pool) pool->Release();
        if (made->allocator) made->allocator->Release();
        delete made;
        return hr;
    }
    *heaps = made;
    return S_OK;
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

// What `desc` takes: the device's answer, kept by description with the cache (an answer with no size
// is not kept). The device answers the same for the same description, and a streamed world asks for
// the same few thousand descriptions over and over, each a call into the driver.
static D3D12_RESOURCE_ALLOCATION_INFO allocation_info(Heaps* heaps, ID3D12Device* device,
                                                      const D3D12_RESOURCE_DESC* desc) {
    if (!heaps->cache) return ask_device(device, desc);
    const InfoKey key = key_of(desc);
    {
        std::shared_lock<std::shared_mutex> read(heaps->info_lock);
        auto found = heaps->infos.find(key);
        if (found != heaps->infos.end()) return found->second;
    }
    const D3D12_RESOURCE_ALLOCATION_INFO info = ask_device(device, desc);
    if (info.SizeInBytes == UINT64_MAX) return info;
    try {
        std::unique_lock<std::shared_mutex> write(heaps->info_lock);
        if (heaps->infos.size() >= INFO_KEPT) heaps->infos.clear();
        heaps->infos.emplace(key, info);
    } catch (...) {
        // Not kept: asked again next time.
    }
    return info;
}

// Whether two descriptions are one key of the cache: for the layer's tests.
extern "C" int larp_d3d12ma_info_key_equal(const D3D12_RESOURCE_DESC* a, const D3D12_RESOURCE_DESC* b) {
    return key_of(a) == key_of(b) ? 1 : 0;
}

// The bytes `desc` takes, from the cache: S_FALSE without the cache (the caller asks the device).
extern "C" HRESULT larp_d3d12ma_info_bytes(Heaps* heaps, ID3D12Device* device, const D3D12_RESOURCE_DESC* desc,
                                              UINT64* bytes) {
    if (!heaps->cache) return S_FALSE;
    *bytes = allocation_info(heaps, device, desc).SizeInBytes;
    return S_OK;
}

// What `desc` takes placed on 4 KiB, where that is allowed and is less than `whole` (what it takes
// at the default alignment): `desc` then names that alignment, as the placed texture's description
// must. Not for a target (the host allows those only the default) nor a texture of several samples.
// A host that cannot place on 4 KiB answers with the default alignment, with a size made larger so
// that it can align the texture itself (vkd3d-proton, where the driver wants more), or with no
// size: each leaves `desc` as it was.
static bool on_4k(Heaps* heaps, ID3D12Device* device, D3D12_RESOURCE_DESC* desc,
                  D3D12_RESOURCE_ALLOCATION_INFO* whole) {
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

// A texture of `desc` in `state`, placed in a piece of `info`'s size and alignment (what the device
// answered for `desc`) of a heap, of the pool of the textures on 4 KiB with `on_small`; `how` as
// `larp_d3d12ma_texture`'s, without the 4.
static HRESULT place(Heaps* heaps, ID3D12Device* device, const D3D12_RESOURCE_DESC* desc,
                     const D3D12_RESOURCE_ALLOCATION_INFO* info, bool on_small, D3D12_RESOURCE_STATES state, BOOL grow,
                     ID3D12Resource** texture, UINT32* how, UINT64* alloc_ns) {
    *texture = nullptr;
    *how = 0;
    const int target = (desc->Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)) != 0;
    D3D12MA::Allocation* piece = nullptr;
    HRESULT hr;
    if (info->SizeInBytes > heaps->block) {
        D3D12MA::ALLOCATION_DESC own = {};
        own.HeapType = D3D12_HEAP_TYPE_DEFAULT;
        own.ExtraHeapFlags = holds(target);
        own.Flags = D3D12MA::ALLOCATION_FLAG_COMMITTED;
        hr = heaps->allocator->AllocateMemory(&own, info, &piece);
        *how = 2;
    } else {
        const int p = on_small ? 2 : target;
        D3D12MA::ALLOCATION_DESC in = {};
        in.CustomPool = heaps->pools[p];
        heaps->used[p].store(true, std::memory_order_relaxed);
        const UINT strategy = heaps->best_fit ? D3D12MA::ALLOCATION_FLAG_STRATEGY_MIN_MEMORY : 0;
        in.Flags = (D3D12MA::ALLOCATION_FLAGS)((grow ? D3D12MA::ALLOCATION_FLAG_NONE : D3D12MA::ALLOCATION_FLAG_NEVER_ALLOCATE) | strategy);
        const auto at = std::chrono::steady_clock::now();
        hr = heaps->allocator->AllocateMemory(&in, info, &piece);
        if (FAILED(hr) && !grow) {
            in.Flags = (D3D12MA::ALLOCATION_FLAGS)(D3D12MA::ALLOCATION_FLAG_NONE | strategy);
            hr = heaps->allocator->AllocateMemory(&in, info, &piece);
            *how = 1;
        }
        *alloc_ns += (UINT64)std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now() - at).count();
    }
    if (FAILED(hr)) return hr;
    hr = device->CreatePlacedResource(piece->GetHeap(), piece->GetOffset(), desc, state, nullptr, IID_PPV_ARGS(texture));
    if (SUCCEEDED(hr)) hr = (*texture)->SetPrivateDataInterface(PIECE, piece);
    // The texture holds the piece now; where it does not, this gives the piece back.
    piece->Release();
    if (FAILED(hr) && *texture) {
        (*texture)->Release();
        *texture = nullptr;
    }
    return hr;
}

// A texture of `asked` in `state`, placed in a piece of a heap; `bytes` is the piece's size. With
// `grow` its pool may make a heap for it; without, it is placed in the heaps there are, and only
// where none has room is a heap made all the same (`how` 1: the texture is needed). A texture
// larger than a heap gets a heap of its own (`how` 2). `how` has 4 added for a texture placed on
// 4 KiB, and `saved` is what that took less than the default alignment would have. A texture the
// device said it places on 4 KiB and then does not is placed at the default alignment.
extern "C" HRESULT larp_d3d12ma_texture(Heaps* heaps, ID3D12Device* device, const D3D12_RESOURCE_DESC* asked,
                                           D3D12_RESOURCE_STATES state, BOOL grow, ID3D12Resource** texture,
                                           UINT64* bytes, UINT32* how, UINT64* saved, UINT64* alloc_ns) {
    *texture = nullptr;
    *how = 0;
    *saved = 0;
    *alloc_ns = 0;
    D3D12_RESOURCE_DESC desc = *asked;
    const D3D12_RESOURCE_ALLOCATION_INFO whole = allocation_info(heaps, device, &desc);
    if (whole.SizeInBytes == UINT64_MAX) return E_INVALIDARG;
    D3D12_RESOURCE_ALLOCATION_INFO info = whole;
    if (on_4k(heaps, device, &desc, &info)) {
        *bytes = info.SizeInBytes;
        if (SUCCEEDED(place(heaps, device, &desc, &info, true, state, grow, texture, how, alloc_ns))) {
            *how += 4;
            *saved = whole.SizeInBytes - info.SizeInBytes;
            return S_OK;
        }
        desc.Alignment = 0;
    }
    *bytes = whole.SizeInBytes;
    return place(heaps, device, &desc, &whole, false, state, grow, texture, how, alloc_ns);
}

// A spare heap made for pool `p` (0 to 2, as `Heaps::pools`), on the caller's thread: S_FALSE where
// it has one or no texture was placed in it yet.
extern "C" HRESULT larp_d3d12ma_spare(Heaps* heaps, UINT32 p) {
    if (p >= 3 || !heaps->used[p].load(std::memory_order_relaxed)) return S_FALSE;
    return heaps->pools[p]->MakeSpareHeap();
}

// With `keep`, the pools' empty heaps are kept, not released (larp's patch).
extern "C" void larp_d3d12ma_keep_empty(Heaps* heaps, BOOL keep) {
    for (D3D12MA::Pool* pool : heaps->pools) pool->SetKeepEmptyHeaps(keep);
}

// The pools' spare heaps released.
extern "C" void larp_d3d12ma_drop_spares(Heaps* heaps) {
    for (D3D12MA::Pool* pool : heaps->pools) pool->DropSpareHeap();
}

// `LARP_HEAP_TRIM`: with `on`, pieces are taken best-fit (the allocator's least-memory strategy).
// Called once, before the first texture.
extern "C" void larp_d3d12ma_best_fit(Heaps* heaps, BOOL on) {
    heaps->best_fit = on != FALSE;
}

// `LARP_HEAP_TRIM`: the pools' empty heaps released (not a spare, nor with empty heaps kept), and their
// heaps sorted fullest first, so the next pieces fill those (larp's patch, `Pool::DropEmptyHeaps`).
extern "C" void larp_d3d12ma_drop_empty(Heaps* heaps) {
    for (D3D12MA::Pool* pool : heaps->pools) pool->DropEmptyHeaps();
}

// The pools' spare heaps there are, and those taken by a texture so far.
extern "C" void larp_d3d12ma_spares(Heaps* heaps, UINT64* has, UINT64* taken) {
    *has = 0;
    *taken = 0;
    for (D3D12MA::Pool* pool : heaps->pools) {
        BOOL h = FALSE;
        UINT64 t = 0;
        pool->GetSpareHeaps(&h, &t);
        *has += h ? 1 : 0;
        *taken += t;
    }
}

// The bytes of the allocator's heaps of the card's own memory, and those of them in pieces taken (the
// allocator's own counts; no pass over its heaps).
extern "C" void larp_d3d12ma_bytes(Heaps* heaps, UINT64* all, UINT64* taken) {
    D3D12MA::Budget own = {};
    heaps->allocator->GetBudget(&own, nullptr);
    *all = own.Stats.BlockBytes;
    *taken = own.Stats.AllocationBytes;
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

// For the layer's tests: the same takes and gives of pieces (`steps` of them, from `seed`, with the
// allocator's `strategy` flags) in two blocks of the allocator's, one searched as released and one
// with the narrow search, and how many takes differed between them (where the piece is, or whether
// there is one); -1 if a block cannot be made. `failed` is how many takes found no room. Sets the
// process's narrow search: not for a process with textures placed.
extern "C" int larp_d3d12ma_search_same(UINT32 seed, UINT32 steps, UINT32 strategy, UINT64* failed) {
    *failed = 0;
    D3D12MA::VIRTUAL_BLOCK_DESC desc = {};
    desc.Size = 4 << 20;
    D3D12MA::VirtualBlock* blocks[2] = {nullptr, nullptr};
    if (FAILED(D3D12MA::CreateVirtualBlock(&desc, &blocks[0])) || FAILED(D3D12MA::CreateVirtualBlock(&desc, &blocks[1]))) {
        if (blocks[0]) blocks[0]->Release();
        return -1;
    }
    static const UINT32 KEPT = 512;
    D3D12MA::VirtualAllocation held[2][KEPT] = {};
    bool has[KEPT] = {};
    UINT64 state = seed * 2654435761ull + 1;
    auto next = [&state]() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        return state;
    };
    int differed = 0;
    for (UINT32 i = 0; i < steps; ++i) {
        const UINT32 slot = (UINT32)(next() % KEPT);
        if (has[slot]) {
            for (int b = 0; b < 2; ++b) {
                D3D12MA::g_LarpTlsfNarrowSearch.store(b == 1, std::memory_order_relaxed);
                blocks[b]->FreeAllocation(held[b][slot]);
            }
            has[slot] = false;
            continue;
        }
        static const UINT64 ALIGNMENTS[4] = {1, 256, 4096, 65536};
        D3D12MA::VIRTUAL_ALLOCATION_DESC want = {};
        // Mostly small pieces, now and then one of a size few free blocks have.
        want.Size = 1 + next() % ((next() & 7) == 0 ? (1 << 20) : (48 << 10));
        want.Alignment = ALIGNMENTS[next() & 3];
        want.Flags = (D3D12MA::VIRTUAL_ALLOCATION_FLAGS)strategy;
        UINT64 at[2] = {0, 0};
        HRESULT hr[2];
        for (int b = 0; b < 2; ++b) {
            D3D12MA::g_LarpTlsfNarrowSearch.store(b == 1, std::memory_order_relaxed);
            hr[b] = blocks[b]->Allocate(&want, &held[b][slot], &at[b]);
        }
        if (SUCCEEDED(hr[0]) != SUCCEEDED(hr[1]) || (SUCCEEDED(hr[0]) && at[0] != at[1])) ++differed;
        if (FAILED(hr[0])) ++*failed;
        if (SUCCEEDED(hr[0]) && SUCCEEDED(hr[1])) {
            has[slot] = true;
        } else {
            // Kept in step: a piece only one of them has is given back.
            for (int b = 0; b < 2; ++b)
                if (SUCCEEDED(hr[b])) blocks[b]->FreeAllocation(held[b][slot]);
        }
    }
    D3D12MA::g_LarpTlsfNarrowSearch.store(false, std::memory_order_relaxed);
    for (int b = 0; b < 2; ++b) {
        blocks[b]->Clear();
        blocks[b]->Release();
    }
    return differed;
}

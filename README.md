
# mem_tier_engine

  

`mem_tier_engine` is a Rust 2021 policy and bookkeeping crate for DirectX 12 streaming workloads on Windows. It is intended for runtime translation layers and engines that need one coherent view of GPU VRAM, system memory, asset streaming, and GPU/CPU frame overlap.

  

The library prevents common streaming failure modes: gradual virtual commit growth, VRAM overcommit into shared GPU memory, excess mip residency, per upload allocation churn, unbounded descriptor growth, and CPU stalls caused by waiting after every submission.
  

## Contents

  

| Layer | Components | Purpose |

| --- | --- | --- |

| GPU memory | `SlabPool`, alias planner, descriptor ring, `GpuMemoryController` | Pack placed resources and maintain a safe localmemory working set. |

| Host memory | fixed slabs, `LinearArena`, `ObjectPool`, compression, dedup, upload ring | Reduce fragmentation, duplicate data, virtual commit, and staging churn. |

| Streaming | `StreamingController`, priority queue, prefetching, LOD/audio accounting | Prioritize useful content and reduce low-value work under pressure. |

| OS/runtime | `FenceScheduler`, page hints, Windows bridges, `MemoryTelemetry` | Keep frames in flight and expose the effect of each policy. |

  

## Installation

  

```toml

[dependencies]

mem_tier_engine = { path = "path/to/mem_tier_engine" }

```

  

The crate uses `windows` 0.58 on Windows, along with `ahash`, `blake3`, and `lz4_flex`. Its policy modules do not require an adapter; the Windows bridge is compiled only on Windows.

  

## Architecture

  

```mermaid
flowchart TD
    %% Top: Memory Budget & Frame Graph
    DXGI[DXGI QueryVideoMemoryInfo] --> FG[Frame Graph]
    FG --> SP[Slab Pool / Alias Planner]
    SP --> NH[Native Heap + Placed Resources]

    FG --> GBC[GPU Budget Controller]
    GBC --> EV["Mip Clamp ➔ Cold Unaliased Slab Eviction ➔ Native Evict / MakeResident"]

    %% Bottom: Asset Streaming & Upload Ring
    AR[Asset Requests] --> SC[Streaming Controller]
    SC --> UR[Upload-Ring Offsets]
    UR --> CC[Copy Commands]

    SC --> HS[Host Slabs / LZ4 / Dedup]
    CC --> QFS[Queue Fence Signal]

    HS --> FS[Fence Scheduler]
    QFS --> FS

    %% Subgraph Grouping (Optional visual clarity)
    subgraph Memory_Management [GPU Memory & Residency]
        DXGI
        FG
        SP
        NH
        GBC
        EV
    end

    subgraph Streaming_Pipeline [Asset Streaming & Upload]
        AR
        SC
        UR
        CC
        HS
        QFS
        FS
    end
```


  
At frame start, query the completed native fence and local DXGI budget. Begin a scheduler frame only if its three-slot frame ring is reusable, reset its descriptor cursor, reclaim upload-ring regions whose fences completed, and feed local-memory usage into the GPU controller. At frame end, record the submission fence for descriptor and upload allocations.

  

The policy layer never submits command lists, emits barriers, or calls native `Evict` automatically. The host must apply those operations in the right queue order.

  

## GPU memory

  

### Large slabs and placed resources

  

`SlabPool` suballocates large heap-sized slabs with a coalescing free-range allocator. It returns a `PlacedAllocation` with an allocation ID, slab index, offset, aligned size, and alignment.

  

```rust

use  mem_tier_engine::gpu_memory::{ResourceClass, SlabPool};

  

let  mut  pool = SlabPool::new(256 * 1024 * 1024);

let  allocation = pool.allocate(18 * 1024 * 1024, ResourceClass::Texture);

// Create a native placed resource at `allocation.offset` in heap `allocation.slab`.

pool.free(allocation.id);

```

  

Buffers and normal textures use the normal D3D12 placement alignment of 64 KiB. MSAA textures use 4 MiB alignment. The pool rounds allocation sizes accordingly, then stores free regions in an ordered map and coalesces adjacent released ranges. It uses size-indexed reusable slab candidates, so normal allocation/free work does not scan every resource.

  

The slab index is a policy handle, not a COM object. Maintain a host-side table mapping indices to actual `ID3D12Heap` objects; create an entry when an index first appears. This makes it possible to use the pool with different heap flags and native heap creation policies.

  

### Transient aliasing

  

`plan_aliases` accepts pass-lifetime intervals and packs resources with non-overlapping inclusive lifetimes onto shared backing offsets.

  

```rust

use  mem_tier_engine::gpu_memory::{plan_aliases, ResourceClass, TransientRequest};

  

let  mut  requests = vec![

TransientRequest { key: 1, first_pass: 0, last_pass: 1, bytes: 8 << 20, class: ResourceClass::Texture },

TransientRequest { key: 2, first_pass: 2, last_pass: 4, bytes: 8 << 20, class: ResourceClass::Texture },

];

let (placements, backing_bytes) = plan_aliases(&mut  requests);

```

  

This belongs in render-graph compilation, not on a draw-time hot path. The output is only a layout: before one resource reuses another's memory, the renderer must insert the required D3D12 aliasing barrier and preserve resource-state correctness. A resource ending at pass `N` does not alias a resource beginning at `N`.

  

### Sampler feedback and mip caps

  

`decode_min_mip_opaque` handles `DXGI_FORMAT_SAMPLER_FEEDBACK_MIN_MIP_OPAQUE` readback values. `0xff` denotes an unused sample; valid values are clamped by the texture's mip count and a global cap.

  

The decoder provides the requested mip, not a residency implementation. Aggregate texture feedback at the host layer, add hysteresis to avoid up/down-residency thrash, and decide whether to update tiles or recreate a resource. Under pressure, reduce mip caps before evicting a whole heap: that normally retains visual continuity while releasing significant memory.

  

### Descriptor recycling

  

`DescriptorRing` creates a fixed descriptor capacity per frame slot. `begin_frame` resets a slot only when its prior fence completed, `allocate` refuses overflow, and `seal_frame` records the submission fence.

  

It is a bounded cursor allocator: descriptor tables survive for the whole frame slot and are then recycled. The host still owns native CPU/GPU descriptor heaps and descriptor copies. The ring simply selects safe, bounded offsets instead of allowing process-lifetime descriptor growth.

  

### DXGI budget policy

  

Feed `IDXGIAdapter3::QueryVideoMemoryInfo` values to the controller each frame:

  

```rust

gpu.update_dxgi_usage(video_info.CurrentUsage, video_info.Budget);

let  action = gpu.enforce();

```

  

The default ceiling is 82% of `Budget`, with a configurable minimum. This headroom accounts for transient targets, asynchronous copy work, driver allocations, and delayed DXGI reporting. When above the ceiling, the controller requests mip clamping first, then chooses cold resident heaps using a lazy age heap. Heaps with alias pins are excluded.

  

`BudgetAction` is a decision, not an implicit native action. Apply mip changes and native `ID3D12Device::Evict` operations in the host runtime, then call `mark_resident` only after matching `MakeResident` calls succeed. Call `touch` on use and set alias pins for protected lifetimes; these operations avoid global heap scans.

  

## Host memory

  

### Fixed slabs, linear arenas, and object pools

  

`FixedSlabAllocator` recycles same-sized byte blocks. It fits decoded chunks, packet buffers, and scratch allocations that would otherwise fragment a general allocator.

  

`LinearArena` is an aligned, resettable bump allocator for frame- or task-local temporaries. It retains its high-water capacity; normal frames reuse that capacity instead of allocating. Any returned slice becomes invalid as an arena allocation after `reset`, so do not retain it across the reset boundary.

  

`ObjectPool<T>` stores reusable typed values. It leaves reset semantics to the caller, making it suitable for request records, decode jobs, and structures with expensive backing vectors.

  

### Cold-slab LZ4 compression

  

`HostMemoryController` owns slabs and tracks their age through a lazy age heap.

  

```rust

let  id = host_memory.insert(decoded_bytes, frame_index);

host_memory.touch(id, frame_index);

let  released_bytes = host_memory.compress_cold(frame_index, 120);

```

  

Only slabs that have been idle for the threshold are considered. Data is compressed with `lz4_flex::compress_prepend_size` and replaces raw data only when it is strictly smaller. A read transparently decompresses the slab, restores raw accounting, and refreshes its age. The controller records current raw bytes, current compressed bytes, and cumulative compression savings.

  

Compression itself is proportional to the selected slab's bytes. Run it on workers or in an explicitly budgeted maintenance phase, rather than compressing every candidate during time-critical frame work.

  

### Deduplication and interning

  

`ContentDeduper` uses a Blake3 content hash to find candidates, then performs a byte comparison before sharing an `Arc<[u8]>`. The comparison preserves correctness even in the extremely unlikely case of a hash collision. It tracks total input, unique bytes, and saved bytes.

  

`StringInterner` assigns compact `InternId` values to repeated names and asset paths. Store handles in long-lived request graphs instead of cloning strings. The interner owns values for its lifetime; an application with an unbounded asset namespace should layer generations or purging on top.

  

### Upload staging ring

  

`UploadRing` models a persistently mapped D3D12 upload heap. Allocations are rounded to 256 bytes, matching D3D12 copy placement alignment. Its head and tail are monotonic positions, avoiding the ambiguous full versus empty state of a modulo-only ring.

  

```rust

let  upload = upload_ring.allocate(bytes, signal_fence, completed_fence)

.expect("defer or split the upload when the ring is full");

// Copy to the persistently mapped upload resource at `upload.offset`.

```

  

The ring reclaims data only when its associated fence is complete. If it returns `None`, defer low-priority work, split a large upload, or apply controlled back-pressure. Do not overwrite live data, synchronously wait by default, or create a fallback upload heap per request. Ring capacity must be 256-byte aligned.

  

## Streaming and working-set budgets

  

`StreamingController` uses a binary heap to rank asset requests by visibility, explicit priority, distance, and enqueue order. Visible work wins; at high memory pressure, low-priority invisible requests are dropped before consuming I/O, decompression, or upload bandwidth.

  

```rust

streaming.enqueue(AssetRequest {

asset: AssetId(42), priority: 100, distance_mm: 2_500,

visible: true, bytes: 1 << 20,

});

if  let  Some(next) = streaming.pop_next(total_content_budget) {

// Resolve, decode, and enqueue a fence-gated upload for `next`.

}

```

  

`predict_cell` projects position along velocity for `prefetch_seconds` and returns a cell coordinate. A host may enqueue that cell at reduced priority and stagger removal using `unload_delay_frames`. It is deliberately geometric and generic; occlusion, navigation, and authored prefetch volumes belong in the caller's request policy.

  

`set_mesh_lod` and `drop_mesh_lod` maintain exact aggregate vertex, index, and quantized-geometry totals. `AudioUsage` separately tracks resident decoded bytes and streaming-ring bytes. Compare these totals against `ContentBudget` before accepting a new LOD or audio request, then degrade, shrink, or defer work rather than allowing the working set to grow without limit.

  

## OS and runtime

  

### Three-frame fence scheduler

  

`FenceScheduler` implements `FRAME_LATENCY = 3`. `begin_frame` returns a reusable `FrameToken`; if a slot remains in flight, it returns a token containing the fence that must complete. This path is intentionally non-blocking.

  

```rust

fences.complete_to(native_completed_fence_value());

let  token = match  fences.begin_frame() {

Ok(token) => token,

Err(blocked) => return  defer_frame_work(blocked.wait_for_fence.unwrap()),

};

// Submit commands, signal a monotonically increasing native fence, then:

fences.submit(token, signal_value);

```

  

This avoids waiting after every queue submission. It does not synchronize a native queue automatically: signal the real `ID3D12Fence` after submission and feed the completed value back before beginning future frames.

  

### Windows virtual memory and page hints

  

On Windows, `os_runtime::windows_api` provides thin wrappers for `VirtualAlloc2`, `VirtualFree`, `PrefetchVirtualMemory`, `DiscardVirtualMemory`, local DXGI budget queries, and event-backed `ID3D12Fence` waits. Calls have explicit `unsafe` blocks and local safety comments.

  

`VirtualRange` is not a lifetime-enforcing pointer type. The caller must ensure a range is valid, is not concurrently accessed while discarded or released, and is never used after release. `VirtualMemoryConfig::worker_stack_bytes` exposes a policy value for thread builders without silently changing external worker pools.

  

`PageHintQueue` batches disposable ranges. Add ranges when data can be regenerated or reloaded, then drain only a bounded number per maintenance interval. This limits VM-hint work just as other controllers limit memory-management work.

  

### Telemetry

  

`MemoryTelemetry::collect` combines GPU and host controller state. `include_dedup` adds measured content-deduplication savings.

  

```rust

let  report = MemoryTelemetry::collect(&gpu_memory, &host_memory)

.include_dedup(&deduper);

```

  

Reports include local VRAM usage, budget and policy ceiling, raw/compressed host bytes, compression and dedup savings, eviction/re-residency counts, and integration-supplied alias savings. Emit them to a HUD, trace, or periodic log. High re-residency counts commonly indicate overly aggressive eviction or unstable visibility prediction; sustained pressure should reduce mip targets and background streaming.

  

## End-to-end frame sequence

  

[`examples/usage.rs`](examples/usage.rs) contains a compact policy-only example. A production loop normally does the following:

  

1. Read the completed native queue fence and call `complete_to`.

2. Begin a frame; defer noncritical work or wait only for the reported fence when a slot is busy.

3. Reset the descriptor slot and reclaim upload allocations using the completed fence.

4. Query local DXGI budget, update the GPU controller, and apply its pressure action.

5. Drain high-value streaming work, decode/deduplicate payloads, and allocate upload-ring regions.

6. Record copy/render commands, including required transition and aliasing barriers.

7. Submit work, signal a native fence, seal descriptor usage, and submit the frame token.

8. Periodically compress cold host slabs, process bounded page hints, and emit telemetry.

  

## Performance model

  

Normal hot operations use hash maps, binary heaps, or fixed indexes instead of scanning every allocation. Budget and cold-slab tracking use lazy-invalidated age heaps: stale entries are discarded only when popped. Transient alias planning is intentionally a render-graph compilation operation. Compression and deduplication process bytes, so budget them as worker work.

  

The library uses ordinary mutable Rust ownership. It does not make a renderer automatically thread-safe. Prefer per-worker request production and one deterministic owner that applies memory policy; use synchronization only when multiple threads need shared mutation.

  

## Safety and integration invariants

  

- Do not evict alias-pinned heaps or heaps referenced by in-flight GPU work.

- Do not reuse an upload allocation, descriptor slot, or transient resource before its fence completes.

- Emit D3D12 aliasing barriers when reusing planned memory and normal resource-state barriers around all copies/rendering.

- Treat `BudgetAction` as a request: update residency only after native eviction/residency calls succeed.

- Keep fence values monotonically increasing within the fence domain used to reclaim a ring.

- Treat `VirtualRange` as a caller-owned unsafe contract.

  

## Validation

  

After dependencies are available, run:

  

```powershell

cargo fmt --check

cargo test

cargo check --example usage

```

  

Unit tests cover slab reuse, non-overlapping aliases, descriptor limits, compression round trips, interning, upload-fence reclamation, streaming priority, and frame-slot scheduling.


# NO AI WAS USED TO DEVELOP THIS. THERE MAY BE SOME ERRORS, I WILL ATTEMPT TO HELP IF YOU FIND SOME.

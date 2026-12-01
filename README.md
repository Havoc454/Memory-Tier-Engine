# `rtx_memory_shim`

A Rust D3D12 memory management and texture streaming subsystem designed for Xbox GDK to Windows runtime translation layers. It eliminates common unified to split memory bottlenecks, including oversized CPU staging allocations, duplicate VRAM mappings, PCIe memory spillover stutters, and synchronous GPU to CPU stalls.

---

## Core Architecture

Xbox Series X|S titles assume a **16 GB unified memory pool** with direct 64 KiB physical page aliasing and hardware RDNA2 texture swizzling. Naive Windows PC shims mirror buffers across System RAM and VRAM, detile textures on the CPU, and block on every command submission.

`rtx_memory_shim` solves these four bottlenecks in one unified pipeline:

1. **Persistent Ring-Buffer Upload + GPU Compute Detiling (`GpuDetilePipeline`)**
   * Replaces per-texture CPU staging allocations with a single persistent **64 MiB** `D3D12_HEAP_TYPE_UPLOAD` ring buffer.
   * Copies raw console-tiled bytes directly into write-combined memory and dispatches an HLSL compute shader (`DetileRDNA2.hlsl`) to untile directly into `DEFAULT` heap VRAM.
2. **64 KiB Physical Page Aliasing (`XboxPagePool`)**
   * Uses `CreateReservedResource` and `UpdateTileMappings` backed by a shared `ID3D12Heap` to map Xbox 64 KiB physical page indices 1:1 into D3D12 tiles.
   * Supports virtual address aliasing across multiple resources without duplicating physical VRAM allocations.
3. **O(1) LRU VRAM Budget Enforcement (`MemoryController`)**
   * Queries `IDXGIAdapter3::QueryVideoMemoryInfo` (`DXGI_MEMORY_SEGMENT_GROUP_LOCAL`) at the end of every frame.
   * Caps resident VRAM usage at **82%** of the OS-reported budget, evicting cold resources (`ID3D12Device::Evict`) via an intrusive doubly-linked LRU list before Windows migrates allocations over PCIe into Shared System Memory.
   * Automatically restores evicted resources (`ID3D12Device::MakeResident`) on access.
4. **Non-Blocking Multi-Frame Fence Scheduler (`FrameScheduler`)**
   * Replaces per-submit `WaitForSingleObject` stalls with a **3-frame ring fence** (`FRAME_LATENCY = 3`), allowing CPU frame `N + 1` to record while GPU frame `N` executes.

---

## Requirements

* **OS:** Windows 10 (version 1903+) or Windows 11 with DirectX 12 Agility SDK / WDDM 2.7+
* **GPU:** Direct3D 12 Feature Level 12_0+ with Tiled Resources Tier 1+ support
* **Rust:** Edition 2021 (`rustc 1.75+`)             
* **Shader Compiler:** `dxc.exe` (DirectX Shader Compiler) to compile `DetileRDNA2.hlsl` to DXIL

---

## Setup & Shader Compilation

### 1. Add Dependencies (`Cargo.toml`)
```toml
[dependencies]
windows = { version = "0.58", features = [
    "Win32_Foundation",
    "Win32_Graphics_Direct3D",
    "Win32_Graphics_Direct3D12",
    "Win32_Graphics_Dxgi",
    "Win32_Graphics_Dxgi_Common",
    "Win32_System_Threading",
] }
```

### 2. Compile the Compute Detiling Shader
Compile `DetileRDNA2.hlsl` into a DXIL binary (`detile_cs.cso`) ahead of time so it can be embedded via `include_bytes!`:

```bash
dxc.exe -T cs_6_0 -E CSMain DetileRDNA2.hlsl -Fo shaders/detile_cs.cso
```

**Root Signature Layout expected by `GpuDetilePipeline`:**
* **Slot `0` (32-Bit Constants):** 4 × `u32` (`width`, `height`, `bytes_per_pixel`, `pitch_in_bytes`) bound to `register(b0)`.
* **Slot `1` (Root SRV):** Raw `ByteAddressBuffer` pointing to the ring-buffer offset (`register(t0)`).
* **Slot `2` (Descriptor Table):** `RWTexture2D<float4>` UAV of the destination VRAM texture (`register(u0)`).

---

## Integration Guide

### Initialization
Create `UnifiedMemorySubsystem` once your `ID3D12Device`, `IDXGIAdapter3`, and detile compute PSO/Root Signature are initialized:

```rust
use rtx_memory_shim::memory_pipeline::{
    AllocationMode, DetileConstants, UnifiedMemorySubsystem,
};

let aliased_pool_bytes = 2 * 1024 * 1024 * 1024; // 2 GiB shared 64 KiB physical pool
let mut mem_sys = UnifiedMemorySubsystem::new(
    &device,
    adapter3,
    detile_pso,
    detile_root_sig,
    aliased_pool_bytes,
)?;
```

### Per-Frame Loop
Wrap your frame recording and command queue submission with `begin_frame()` and `end_frame()`:

```rust
unsafe {
    // 1. Wait only if frame (N - 3) is still in flight; reset ring buffer on slot 0
    mem_sys.begin_frame()?;

    // 2. Touch any guest textures bound in descriptor tables this frame
    mem_sys.budget.touch(guest_texture_addr, mem_sys.scheduler.current_frame())?;

    // 3. Submit command lists asynchronously and enforce the 82% VRAM ceiling
    mem_sys.end_frame(&direct_queue, &[Some(cmd_list.into())])?;
}
```

### Uploading & Detiling a Console Texture
```rust
unsafe {
    let constants = DetileConstants {
        width: 2048,
        height: 2048,
        bytes_per_pixel: 4,
        pitch_in_bytes: 2048 * 4,
    };

    let queued = mem_sys.detiler.enqueue_detile(
        &cmd_list,
        raw_rdna2_bytes,
        &dest_vram_texture,
        dest_uav_gpu_handle,
        constants,
    )?;

    if queued {
        mem_sys.budget.register(
            guest_addr,
            dest_vram_texture,
            (2048 * 2048 * 4) as u64,
            AllocationMode::StandardVram,
            mem_sys.scheduler.current_frame(),
        );
    }
}
```

### Mapping Aliased 64 KiB Xbox Pages
```rust
unsafe {
    let reserved_tex = mem_sys.page_pool.create_reserved_texture(&device, &tex_desc)?;
    mem_sys.page_pool.map_pages(&copy_queue, &reserved_tex, &xbox_physical_page_indices);

    mem_sys.budget.register(
        guest_addr,
        reserved_tex,
        (xbox_physical_page_indices.len() * 65_536) as u64,
        AllocationMode::Aliased64kPages,
        mem_sys.scheduler.current_frame(),
    );
}
```

---

## Tuning Constants

Adjust the top-level constants in `src/memory_pipeline.rs` based on target hardware:

| Constant | Default | Purpose |
| :--- | :--- | :--- |
| `FRAME_LATENCY` | `3` | Number of frames allowed in flight before CPU waits on the oldest fence. |
| `UPLOAD_RING_BYTES` | `64 MiB` | Size of the persistent `UPLOAD` heap ring buffer. Increase to `128 MiB` for heavy 4K texture streaming. |
| `BUDGET_CEILING_RATIO` | `0.82` | Target VRAM cap (`82%` of DXGI `Budget`). Lower to `0.75` on 6–8 GB GPUs. |
| `EVICT_IDLE_FRAMES` | `3` | Minimum unused frames before a resident texture becomes eligible for `Evict()`. |

---

## Safety & Synchronization Invariants

* **Ring Buffer Wrapping:** `GpuDetilePipeline` resets `ring_offset` at the start of frame slot `0` (`frame % FRAME_LATENCY == 0`). If a single frame uploads more than `UPLOAD_RING_BYTES`, flush the command list and signal a fence before wrapping so in-flight compute dispatches do not read overwritten bytes.
* **Aliased Resource Eviction:** `MemoryController::enforce_budget()` intentionally skips `AllocationMode::Aliased64kPages` resources so evicting one virtual alias never invalidates physical 64 KiB heap tiles shared by another active resource.
* **Thread Safety:** `FrameScheduler` and `GpuDetilePipeline` implement `Send` for render-thread ownership, but command list recording and `touch()` / `enforce_budget()` calls must remain synchronized with your D3D12 command queue submission thread.


## NO AI WAS USED TO DEVELOP THIS, THERE MAY BE SOME ERRORS. I WILL DO MY BEST TO ASSIST ANYONE WHO NEEDS IT.

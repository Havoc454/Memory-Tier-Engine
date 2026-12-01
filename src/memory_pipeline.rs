use std::collections::{HashMap, VecDeque};
use std::mem::ManuallyDrop;
use std::ptr;
use windows::core::{Interface, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::*;

pub const FRAME_LATENCY: usize = 3;
pub const UPLOAD_RING_BYTES: usize = 64 * 1024 * 1024;
pub const PAGE_SIZE_64K: usize = 65_536;
pub const BUDGET_CEILING_RATIO: f64 = 0.82;
pub const EVICT_IDLE_FRAMES: u64 = 3;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DetileConstants {
    pub width: u32,
    pub height: u32,
    pub bytes_per_pixel: u32,
    pub pitch_in_bytes: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationMode {
    StandardVram,
    Aliased64kPages,
}

struct TrackedResource {
    guest_addr: u64,
    resource: ID3D12Resource,
    size_bytes: u64,
    last_used_frame: u64,
    is_resident: bool,
    mode: AllocationMode,
}

pub struct FrameScheduler {
    fence: ID3D12Fence,
    fence_event: HANDLE,
    slot_fence_values: [u64; FRAME_LATENCY],
    next_fence_value: u64,
    frame_counter: u64,
}

unsafe impl Send for FrameScheduler {}

impl FrameScheduler {
    pub fn new(device: &ID3D12Device) -> Result<Self> {
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE)? };
        let fence_event = unsafe { CreateEventW(None, false, false, None)? };
        Ok(Self {
            fence,
            fence_event,
            slot_fence_values: [0; FRAME_LATENCY],
            next_fence_value: 1,
            frame_counter: 0,
        })
    }

    pub fn current_frame(&self) -> u64 {
        self.frame_counter
    }

    pub fn slot_index(&self) -> usize {
        (self.frame_counter as usize) % FRAME_LATENCY
    }

    pub unsafe fn wait_for_slot_ready(&self) -> Result<()> {
        let target = self.slot_fence_values[self.slot_index()];
        if target > 0 && self.fence.GetCompletedValue() < target {
            self.fence.SetEventOnCompletion(target, self.fence_event)?;
            WaitForSingleObject(self.fence_event, INFINITE);
        }
        Ok(())
    }

    pub unsafe fn submit_and_advance(
        &mut self,
        queue: &ID3D12CommandQueue,
        cmd_lists: &[Option<ID3D12CommandList>],
    ) -> Result<u64> {
        queue.ExecuteCommandLists(cmd_lists);
        let signaled = self.next_fence_value;
        self.next_fence_value += 1;
        queue.Signal(&self.fence, signaled)?;
        self.slot_fence_values[self.slot_index()] = signaled;
        self.frame_counter += 1;
        Ok(signaled)
    }
}

impl Drop for FrameScheduler {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.fence_event);
        }
    }
}

pub struct XboxPagePool {
    heap: ID3D12Heap,
}

impl XboxPagePool {
    pub fn new(device: &ID3D12Device, pool_bytes: u64) -> Result<Self> {
        let aligned_bytes = (pool_bytes + (PAGE_SIZE_64K as u64 - 1)) & !(PAGE_SIZE_64K as u64 - 1);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: aligned_bytes,
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
            Flags: D3D12_HEAP_FLAG_DENY_BUFFERS | D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES,
        };
        let heap: ID3D12Heap = unsafe { device.CreateHeap(&desc)? };
        Ok(Self { heap })
    }

    pub fn create_reserved_texture(
        &self,
        device: &ID3D12Device,
        desc: &D3D12_RESOURCE_DESC,
    ) -> Result<ID3D12Resource> {
        unsafe { device.CreateReservedResource(desc, D3D12_RESOURCE_STATE_COMMON, None) }
    }

    pub unsafe fn map_pages(
        &self,
        copy_queue: &ID3D12CommandQueue,
        reserved: &ID3D12Resource,
        xbox_page_indices: &[u32],
    ) {
        let num_tiles = xbox_page_indices.len() as u32;
        if num_tiles == 0 {
            return;
        }

        let start_coord = D3D12_TILED_RESOURCE_COORDINATE {
            X: 0,
            Y: 0,
            Z: 0,
            Subresource: 0,
        };
        let region_size = D3D12_TILE_REGION_SIZE {
            NumTiles: num_tiles,
            UseBox: BOOL(0),
            Width: 0,
            Height: 0,
            Depth: 0,
        };
        let range_flags = vec![D3D12_TILE_RANGE_FLAG_NONE; num_tiles as usize];
        let tile_counts = vec![1u32; num_tiles as usize];

        copy_queue.UpdateTileMappings(
            reserved,
            Some(&start_coord),
            Some(&region_size),
            Some(&self.heap),
            Some(num_tiles),
            Some(range_flags.as_ptr()),
            Some(xbox_page_indices.as_ptr()),
            Some(tile_counts.as_ptr()),
            D3D12_TILE_MAPPING_FLAG_NONE,
        );
    }
}

pub struct GpuDetilePipeline {
    upload_ring: ID3D12Resource,
    mapped_ptr: *mut u8,
    ring_offset: usize,
    detile_pso: ID3D12PipelineState,
    detile_rs: ID3D12RootSignature,
}

unsafe impl Send for GpuDetilePipeline {}

impl GpuDetilePipeline {
    pub fn new(
        device: &ID3D12Device,
        detile_pso: ID3D12PipelineState,
        detile_rs: ID3D12RootSignature,
    ) -> Result<Self> {
        let heap_props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let res_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: UPLOAD_RING_BYTES as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };

        let upload_ring: ID3D12Resource = unsafe {
            device.CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &res_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
            )?
        };

        let mut mapped_ptr: *mut u8 = ptr::null_mut();
        let read_range = D3D12_RANGE { Begin: 0, End: 0 };
        unsafe {
            upload_ring.Map(
                0,
                Some(&read_range),
                Some(&mut mapped_ptr as *mut *mut u8 as *mut *mut _),
            )?;
        }

        Ok(Self {
            upload_ring,
            mapped_ptr,
            ring_offset: 0,
            detile_pso,
            detile_rs,
        })
    }

    pub fn reset_ring_for_frame(&mut self) {
        self.ring_offset = 0;
    }

    pub unsafe fn enqueue_detile(
        &mut self,
        cmd_list: &ID3D12GraphicsCommandList,
        raw_xbox_bytes: &[u8],
        dest_vram_tex: &ID3D12Resource,
        uav_gpu_handle: D3D12_GPU_DESCRIPTOR_HANDLE,
        constants: DetileConstants,
    ) -> Result<bool> {
        let size = raw_xbox_bytes.len();
        if size == 0 || size > UPLOAD_RING_BYTES {
            return Ok(false);
        }

        let aligned_start = (self.ring_offset + 255) & !255;
        if aligned_start + size > UPLOAD_RING_BYTES {
            self.ring_offset = 0;
        } else {
            self.ring_offset = aligned_start;
        }

        let write_offset = self.ring_offset;
        ptr::copy_nonoverlapping(
            raw_xbox_bytes.as_ptr(),
            self.mapped_ptr.add(write_offset),
            size,
        );
        self.ring_offset = write_offset + size;

        cmd_list.SetPipelineState(&self.detile_pso);
        cmd_list.SetComputeRootSignature(&self.detile_rs);

        cmd_list.SetComputeRoot32BitConstants(
            0,
            4,
            &constants as *const DetileConstants as *const _,
            0,
        );

        let srv_addr = self.upload_ring.GetGPUVirtualAddress() + write_offset as u64;
        cmd_list.SetComputeRootShaderResourceView(1, srv_addr);
        cmd_list.SetComputeRootDescriptorTable(2, uav_gpu_handle);

        cmd_list.Dispatch(constants.width.div_ceil(8), constants.height.div_ceil(8), 1);

        let barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_UNION {
                Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: Some(dest_vram_tex.clone()),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                }),
            },
        };
        cmd_list.ResourceBarrier(&[barrier]);

        Ok(true)
    }
}

impl Drop for GpuDetilePipeline {
    fn drop(&mut self) {
        unsafe {
            let written = D3D12_RANGE {
                Begin: 0,
                End: UPLOAD_RING_BYTES,
            };
            self.upload_ring.Unmap(0, Some(&written));
        }
    }
}

pub struct MemoryController {
    adapter: IDXGIAdapter3,
    device: ID3D12Device,
    entries: Vec<TrackedResource>,
    lru_head: usize,
    lru_tail: usize,
    prev: Vec<usize>,
    next: Vec<usize>,
    free_slots: Vec<usize>,
    addr_to_slot: HashMap<u64, usize>,
}

impl MemoryController {
    pub fn new(adapter: IDXGIAdapter3, device: ID3D12Device) -> Self {
        Self {
            adapter,
            device,
            entries: Vec::new(),
            lru_head: usize::MAX,
            lru_tail: usize::MAX,
            prev: Vec::new(),
            next: Vec::new(),
            free_slots: Vec::new(),
            addr_to_slot: HashMap::new(),
        }
    }

    pub fn register(
        &mut self,
        guest_addr: u64,
        resource: ID3D12Resource,
        size_bytes: u64,
        mode: AllocationMode,
        frame: u64,
    ) {
        if let Some(&slot) = self.addr_to_slot.get(&guest_addr) {
            self.entries[slot].resource = resource;
            self.entries[slot].size_bytes = size_bytes;
            self.entries[slot].mode = mode;
            self.entries[slot].last_used_frame = frame;
            self.entries[slot].is_resident = true;
            self.move_to_front(slot);
            return;
        }

        let slot = if let Some(recycled) = self.free_slots.pop() {
            self.entries[recycled] = TrackedResource {
                guest_addr,
                resource,
                size_bytes,
                last_used_frame: frame,
                is_resident: true,
                mode,
            };
            recycled
        } else {
            let idx = self.entries.len();
            self.entries.push(TrackedResource {
                guest_addr,
                resource,
                size_bytes,
                last_used_frame: frame,
                is_resident: true,
                mode,
            });
            self.prev.push(usize::MAX);
            self.next.push(usize::MAX);
            idx
        };

        self.addr_to_slot.insert(guest_addr, slot);
        self.push_front_new(slot);
    }

    pub unsafe fn touch(&mut self, guest_addr: u64, current_frame: u64) -> Result<()> {
        let Some(&slot) = self.addr_to_slot.get(&guest_addr) else {
            return Ok(());
        };

        self.entries[slot].last_used_frame = current_frame;
        if !self.entries[slot].is_resident {
            let pageable: ID3D12Pageable = self.entries[slot].resource.cast()?;
            self.device.MakeResident(&[Some(pageable)])?;
            self.entries[slot].is_resident = true;
        }

        self.move_to_front(slot);
        Ok(())
    }

    pub unsafe fn enforce_budget(&mut self, current_frame: u64) -> Result<u64> {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        self.adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)?;

        let ceiling = ((info.Budget as f64) * BUDGET_CEILING_RATIO) as u64;
        if info.CurrentUsage <= ceiling {
            return Ok(0);
        }

        let needed_to_free = info.CurrentUsage - ceiling;
        let mut freed = 0u64;
        let mut cursor = self.lru_tail;

        while cursor != usize::MAX && freed < needed_to_free {
            let next_older = self.prev[cursor];
            let entry = &mut self.entries[cursor];

            if entry.is_resident
                && entry.mode == AllocationMode::StandardVram
                && current_frame.saturating_sub(entry.last_used_frame) > EVICT_IDLE_FRAMES
            {
                if let Ok(pageable) = entry.resource.cast::<ID3D12Pageable>() {
                    if self.device.Evict(&[Some(pageable)]).is_ok() {
                        entry.is_resident = false;
                        freed += entry.size_bytes;
                    }
                }
            }
            cursor = next_older;
        }

        Ok(freed)
    }

    fn push_front_new(&mut self, slot: usize) {
        self.prev[slot] = usize::MAX;
        self.next[slot] = self.lru_head;
        if self.lru_head != usize::MAX {
            self.prev[self.lru_head] = slot;
        }
        self.lru_head = slot;
        if self.lru_tail == usize::MAX {
            self.lru_tail = slot;
        }
    }

    fn move_to_front(&mut self, slot: usize) {
        if self.lru_head == slot {
            return;
        }

        let p = self.prev[slot];
        let n = self.next[slot];

        if p != usize::MAX {
            self.next[p] = n;
        }
        if n != usize::MAX {
            self.prev[n] = p;
        }
        if self.lru_tail == slot {
            self.lru_tail = p;
        }

        self.prev[slot] = usize::MAX;
        self.next[slot] = self.lru_head;
        if self.lru_head != usize::MAX {
            self.prev[self.lru_head] = slot;
        }
        self.lru_head = slot;
        if self.lru_tail == usize::MAX {
            self.lru_tail = slot;
        }
    }
}

pub struct UnifiedMemorySubsystem {
    pub scheduler: FrameScheduler,
    pub detiler: GpuDetilePipeline,
    pub page_pool: XboxPagePool,
    pub budget: MemoryController,
}

impl UnifiedMemorySubsystem {
    pub fn new(
        device: &ID3D12Device,
        adapter: IDXGIAdapter3,
        detile_pso: ID3D12PipelineState,
        detile_rs: ID3D12RootSignature,
        aliased_pool_bytes: u64,
    ) -> Result<Self> {
        Ok(Self {
            scheduler: FrameScheduler::new(device)?,
            detiler: GpuDetilePipeline::new(device, detile_pso, detile_rs)?,
            page_pool: XboxPagePool::new(device, aliased_pool_bytes)?,
            budget: MemoryController::new(adapter, device.clone()),
        })
    }

    pub unsafe fn begin_frame(&mut self) -> Result<()> {
        self.scheduler.wait_for_slot_ready()?;
        if self.scheduler.slot_index() == 0 {
            self.detiler.reset_ring_for_frame();
        }
        Ok(())
    }

    pub unsafe fn end_frame(
        &mut self,
        queue: &ID3D12CommandQueue,
        cmd_lists: &[Option<ID3D12CommandList>],
    ) -> Result<u64> {
        let frame_now = self.scheduler.current_frame();
        let fence_val = self.scheduler.submit_and_advance(queue, cmd_lists)?;
        let _ = self.budget.enforce_budget(frame_now)?;
        Ok(fence_val)
    }
}
use crate::FRAME_LATENCY;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameToken {
    pub frame: u64,
    pub slot: usize,
    pub wait_for_fence: Option<u64>,
}
#[derive(Debug)]
pub struct FenceScheduler {
    slots: [u64; FRAME_LATENCY],
    frame: u64,
    completed: u64,
}
impl Default for FenceScheduler {
    fn default() -> Self {
        Self::new()
    }
}
impl FenceScheduler {
    pub fn new() -> Self {
        Self {
            slots: [0; FRAME_LATENCY],
            frame: 0,
            completed: 0,
        }
    }
    pub fn begin_frame(&mut self) -> Result<FrameToken, FrameToken> {
        let slot = (self.frame as usize) % FRAME_LATENCY;
        let pending = self.slots[slot];
        let token = FrameToken {
            frame: self.frame,
            slot,
            wait_for_fence: (pending > self.completed).then_some(pending),
        };
        if token.wait_for_fence.is_some() {
            Err(token)
        } else {
            self.frame += 1;
            Ok(token)
        }
    }
    pub fn submit(&mut self, token: FrameToken, signaled_fence: u64) {
        self.slots[token.slot] = signaled_fence
    }
    pub fn complete_to(&mut self, fence: u64) {
        self.completed = self.completed.max(fence)
    }
    pub fn completed_fence(&self) -> u64 {
        self.completed
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryTelemetry {
    pub vram_usage_bytes: u64,
    pub vram_budget_bytes: u64,
    pub vram_ceiling_bytes: u64,
    pub host_raw_bytes: u64,
    pub host_compressed_bytes: u64,
    pub compression_saved_bytes: u64,
    pub dedup_saved_bytes: u64,
    pub alias_saved_bytes: u64,
    pub evictions: u64,
    pub re_residencies: u64,
}
impl MemoryTelemetry {
    pub fn collect(
        gpu: &crate::gpu_memory::GpuMemoryController,
        host: &crate::ram_allocators::HostMemoryController,
    ) -> Self {
        Self {
            vram_usage_bytes: gpu.current_usage,
            vram_budget_bytes: gpu.budget,
            vram_ceiling_bytes: gpu.ceiling(),
            host_raw_bytes: host.raw_bytes,
            host_compressed_bytes: host.compressed_bytes,
            compression_saved_bytes: host.compression_saved_bytes,
            evictions: gpu.evictions,
            re_residencies: gpu.re_residencies,
            ..Self::default()
        }
    }
    pub fn include_dedup(mut self, deduper: &crate::ram_allocators::ContentDeduper) -> Self {
        self.dedup_saved_bytes = deduper.saved_bytes();
        self
    }
    pub fn host_compression_ratio(self) -> f32 {
        let total = self.host_raw_bytes + self.host_compressed_bytes;
        if total == 0 {
            1.0
        } else {
            self.host_compressed_bytes as f32 / total as f32
        }
    }
    pub fn vram_pressure(self) -> f32 {
        if self.vram_budget_bytes == 0 {
            0.0
        } else {
            self.vram_usage_bytes as f32 / self.vram_budget_bytes as f32
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct VirtualRange {
    pub address: *mut core::ffi::c_void,
    pub bytes: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct VirtualMemoryConfig {
    pub worker_stack_bytes: usize,
}
impl Default for VirtualMemoryConfig {
    fn default() -> Self {
        Self {
            worker_stack_bytes: 2 * 1024 * 1024,
        }
    }
}


#[derive(Default, Debug)]
pub struct PageHintQueue {
    discard: VecDeque<VirtualRange>,
}
impl PageHintQueue {
    pub fn enqueue_discard(&mut self, range: VirtualRange) {
        self.discard.push_back(range)
    }
    pub fn drain(&mut self, max: usize) -> impl Iterator<Item = VirtualRange> + '_ {
        self.discard.drain(..max.min(self.discard.len()))
    }
}

#[cfg(windows)]
pub mod windows_api {
    //! Small, explicit Win32 bridges. GPU ownership remains with the caller.
    use super::VirtualRange;
    use windows::core::Result;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D12::ID3D12Fence;
    use windows::Win32::Graphics::Dxgi::{
        IDXGIAdapter3, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
    };
    use windows::Win32::System::Memory::{
        DiscardVirtualMemory, PrefetchVirtualMemory, VirtualAlloc2, VirtualFree, MEM_COMMIT,
        MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, WIN32_MEMORY_RANGE_ENTRY,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, WaitForSingleObject, INFINITE, WAIT_OBJECT_0,
    };

    pub fn query_local_video_memory(
        adapter: &IDXGIAdapter3,
    ) -> Result<DXGI_QUERY_VIDEO_MEMORY_INFO> {
        // SAFETY: node 0 is the conventional node for a single-node adapter; COM interface is valid by type.
        unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL) }
    }
    pub fn prefetch(range: VirtualRange) -> Result<()> {
        let entry = WIN32_MEMORY_RANGE_ENTRY {
            VirtualAddress: range.address,
            NumberOfBytes: range.bytes,
        };
        // SAFETY: range is provided by the caller and must name currently committed accessible memory.
        unsafe { PrefetchVirtualMemory(HANDLE::default(), &[entry], 0) }
    }
    pub fn discard(range: VirtualRange) -> Result<()> {
        // SAFETY: caller owns range and guarantees no concurrent access while the OS discards its contents.
        unsafe { DiscardVirtualMemory(range.address, range.bytes) }
    }
    pub fn reserve_commit(bytes: usize) -> Result<VirtualRange> {
        // SAFETY: lets Windows select the address; no extended parameters are supplied.
        let address = unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                None,
                bytes,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
                None,
            )
        };
        if address.is_null() {
            Err(windows::core::Error::from_win32())
        } else {
            Ok(VirtualRange { address, bytes })
        }
    }
    pub fn release(range: VirtualRange) -> Result<()> {
        // SAFETY: range was returned by `reserve_commit` and must not be accessed after release.
        unsafe { VirtualFree(range.address, 0, MEM_RELEASE) }
    }
    pub fn wait_fence(fence: &ID3D12Fence, value: u64) -> Result<()> {
        // SAFETY: creates an unnamed auto-reset event; fence signals it before it is waited on and dropped.
        let event = unsafe { CreateEventW(None, false, false, None) }?;
        // SAFETY: event is a live kernel event handle for the duration of this call.
        let set_result = unsafe { fence.SetEventOnCompletion(value, event) };
        if let Err(error) = set_result {
            // SAFETY: the event has not been handed to a pending GPU wait on this path.
            let _ = unsafe { CloseHandle(event) };
            return Err(error);
        }
        // SAFETY: event remains live until this function returns.
        let result = unsafe { WaitForSingleObject(event, INFINITE) };
        // SAFETY: the wait has completed, so neither CPU nor fence uses the event now.
        let _ = unsafe { CloseHandle(event) };
        if result == WAIT_OBJECT_0 {
            Ok(())
        } else {
            Err(windows::core::Error::from_win32())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn does_not_block_early() {
        let mut s = FenceScheduler::new();
        let a = s.begin_frame().unwrap();
        s.submit(a, 9);
        assert!(s.begin_frame().is_ok());
        assert!(s.begin_frame().is_ok());
        assert_eq!(s.begin_frame().unwrap_err().wait_for_fence, Some(9));
    }
}

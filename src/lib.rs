pub mod gpu_memory;
pub mod os_runtime;
pub mod ram_allocators;
pub mod streaming;

pub use gpu_memory::{GpuMemoryConfig, GpuMemoryController};
pub use os_runtime::{FenceScheduler, FrameToken, MemoryTelemetry};
pub use ram_allocators::{HostMemoryController, UploadRing};
pub use streaming::{StreamingConfig, StreamingController};

pub const FRAME_LATENCY: usize = 3;

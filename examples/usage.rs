use mem_tier_engine::{
    gpu_memory::*, os_runtime::MemoryTelemetry, ram_allocators::UploadRing, streaming::*,
    FenceScheduler, GpuMemoryConfig, GpuMemoryController, FRAME_LATENCY,
};

fn main() {
    let mut fences = FenceScheduler::new();
    let mut gpu = GpuMemoryController::new(GpuMemoryConfig::default());
    let mut descriptors = DescriptorRing::new(8_192, FRAME_LATENCY);
    let mut uploads = UploadRing::new(32 * 1024 * 1024);
    let mut streaming =
        StreamingController::new(StreamingConfig::default(), ContentBudget::default());
    streaming.enqueue(AssetRequest {
        asset: AssetId(42),
        priority: 100,
        distance_mm: 500,
        visible: true,
        bytes: 1024,
    });


    let completed_fence = 0;
    let frame = fences
        .begin_frame()
        .expect("defer CPU submission rather than synchronously stalling");
    descriptors
        .begin_frame(frame.frame, completed_fence)
        .unwrap();
    let upload = uploads
        .allocate(65_536, frame.frame + 1, completed_fence)
        .unwrap();
    let _ = upload;
    gpu.update_dxgi_usage(1_000_000_000, 2_000_000_000); // QueryVideoMemoryInfo values.
    let action = gpu.enforce(); // Clamp mips before evicting cold, unaliased slabs.
    let _next = streaming.pop_next(2_000_000_000);
    descriptors.seal_frame(frame.frame, frame.frame + 1);
    fences.submit(frame, frame.frame + 1);
    let telemetry = MemoryTelemetry {
        vram_usage_bytes: gpu.current_usage,
        vram_budget_bytes: gpu.budget,
        vram_ceiling_bytes: gpu.ceiling(),
        evictions: gpu.evictions,
        re_residencies: gpu.re_residencies,
        ..Default::default()
    };
    println!(
        "VRAM pressure {:.1}%, hard evictions {}",
        telemetry.vram_pressure() * 100.0,
        action.hard_evicts
    );
}

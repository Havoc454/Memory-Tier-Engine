use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

#[derive(Clone, Copy, Debug)]
pub struct StreamingConfig {
    pub high_pressure_ratio: f32,
    pub prefetch_seconds: f32,
    pub unload_delay_frames: u64,
}
impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            high_pressure_ratio: 0.9,
            prefetch_seconds: 1.5,
            unload_delay_frames: 30,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}
impl Vec3 {
    pub fn ahead(self, v: Self, seconds: f32) -> Self {
        Self {
            x: self.x + v.x * seconds,
            y: self.y + v.y * seconds,
            z: self.z + v.z * seconds,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct AssetId(pub u64);
#[derive(Clone, Debug)]
pub struct AssetRequest {
    pub asset: AssetId,
    pub priority: i32,
    pub distance_mm: u32,
    pub visible: bool,
    pub bytes: u64,
}
#[derive(Clone, Debug)]
struct Queued {
    request: AssetRequest,
    sequence: u64,
}
impl Ord for Queued {
    fn cmp(&self, o: &Self) -> Ordering {
        (
            self.request.visible,
            self.request.priority,
            Reverse(self.request.distance_mm),
            Reverse(self.sequence),
        )
            .cmp(&(
                o.request.visible,
                o.request.priority,
                Reverse(o.request.distance_mm),
                Reverse(o.sequence),
            ))
    }
}
impl PartialOrd for Queued {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl PartialEq for Queued {
    fn eq(&self, o: &Self) -> bool {
        self.sequence == o.sequence
    }
}
impl Eq for Queued {}
#[derive(Default, Clone, Copy, Debug)]
pub struct ContentBudget {
    pub mesh_bytes: u64,
    pub quantized_geometry_bytes: u64,
    pub audio_resident_bytes: u64,
    pub audio_ring_bytes: u64,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct MeshLodUsage {
    pub vertex_bytes: u64,
    pub index_bytes: u64,
    pub quantized_bytes: u64,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioUsage {
    pub resident_bytes: u64,
    pub ring_bytes: u64,
}
#[derive(Debug)]
pub struct StreamingController {
    config: StreamingConfig,
    queue: BinaryHeap<Queued>,
    next_sequence: u64,
    pub budget: ContentBudget,
    pub resident: HashMap<AssetId, u64>,
    pub used_bytes: u64,
    lods: HashMap<(AssetId, u8), MeshLodUsage>,
    pub mesh_usage: MeshLodUsage,
    pub audio_usage: AudioUsage,
}
impl StreamingController {
    pub fn new(config: StreamingConfig, budget: ContentBudget) -> Self {
        Self {
            config,
            queue: Default::default(),
            next_sequence: 0,
            budget,
            resident: Default::default(),
            used_bytes: 0,
            lods: Default::default(),
            mesh_usage: Default::default(),
            audio_usage: Default::default(),
        }
    }
    pub fn enqueue(&mut self, request: AssetRequest) {
        self.queue.push(Queued {
            request,
            sequence: self.next_sequence,
        });
        self.next_sequence += 1
    }
    pub fn pop_next(&mut self, total_budget: u64) -> Option<AssetRequest> {
        let pressure = if total_budget == 0 {
            1.0
        } else {
            self.used_bytes as f32 / total_budget as f32
        };
        while let Some(q) = self.queue.pop() {
            if pressure >= self.config.high_pressure_ratio
                && !q.request.visible
                && q.request.priority < 0
            {
                continue;
            }
            return Some(q.request);
        }
        None
    }
    pub fn mark_resident(&mut self, id: AssetId, bytes: u64) {
        if let Some(old) = self.resident.insert(id, bytes) {
            self.used_bytes -= old
        }
        self.used_bytes += bytes
    }
    pub fn unload(&mut self, id: AssetId) {
        if let Some(b) = self.resident.remove(&id) {
            self.used_bytes -= b
        }
    }
    
    pub fn set_mesh_lod(&mut self, asset: AssetId, lod: u8, usage: MeshLodUsage) {
        if let Some(old) = self.lods.insert((asset, lod), usage) {
            self.mesh_usage.vertex_bytes -= old.vertex_bytes;
            self.mesh_usage.index_bytes -= old.index_bytes;
            self.mesh_usage.quantized_bytes -= old.quantized_bytes;
        }
        self.mesh_usage.vertex_bytes += usage.vertex_bytes;
        self.mesh_usage.index_bytes += usage.index_bytes;
        self.mesh_usage.quantized_bytes += usage.quantized_bytes;
    }
    pub fn drop_mesh_lod(&mut self, asset: AssetId, lod: u8) {
        if let Some(old) = self.lods.remove(&(asset, lod)) {
            self.mesh_usage.vertex_bytes -= old.vertex_bytes;
            self.mesh_usage.index_bytes -= old.index_bytes;
            self.mesh_usage.quantized_bytes -= old.quantized_bytes;
        }
    }
    pub fn set_audio_usage(&mut self, usage: AudioUsage) {
        self.audio_usage = usage;
    }
    pub fn predict_cell(
        &self,
        position: Vec3,
        velocity: Vec3,
        cell_extent: f32,
    ) -> (i32, i32, i32) {
        let p = position.ahead(velocity, self.config.prefetch_seconds);
        (
            (p.x / cell_extent).floor() as i32,
            (p.y / cell_extent).floor() as i32,
            (p.z / cell_extent).floor() as i32,
        )
    }
    pub fn unload_delay_frames(&self) -> u64 {
        self.config.unload_delay_frames
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visible_wins() {
        let mut s = StreamingController::new(Default::default(), Default::default());
        s.enqueue(AssetRequest {
            asset: AssetId(1),
            priority: 99,
            distance_mm: 1,
            visible: false,
            bytes: 1,
        });
        s.enqueue(AssetRequest {
            asset: AssetId(2),
            priority: 0,
            distance_mm: 1,
            visible: true,
            bytes: 1,
        });
        assert_eq!(s.pop_next(1).unwrap().asset, AssetId(2));
    }
}

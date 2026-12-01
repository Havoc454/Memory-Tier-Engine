use ahash::AHashMap;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

pub const D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT: u64 = 64 * 1024;
pub const D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT: u64 = 4 * 1024 * 1024;
pub const DESCRIPTOR_ALIGNMENT: u32 = 1;

#[inline]
pub fn align_up(value: u64, alignment: u64) -> u64 {
    debug_assert!(alignment.is_power_of_two());
    (value + alignment - 1) & !(alignment - 1)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceClass {
    Buffer,
    Texture,
    MsaaTexture,
}
impl ResourceClass {
    pub const fn alignment(self) -> u64 {
        match self {
            Self::MsaaTexture => D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT,
            _ => D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct AllocationId(u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacedAllocation {
    pub id: AllocationId,
    pub slab: u32,
    pub offset: u64,
    pub size: u64,
    pub alignment: u64,
}


#[derive(Debug, Clone)]
struct RangeAllocator {
    free: BTreeMap<u64, u64>,
    bytes_free: u64,
}
impl RangeAllocator {
    fn new(size: u64) -> Self {
        Self {
            free: BTreeMap::from([(0, size)]),
            bytes_free: size,
        }
    }
    fn allocate(&mut self, size: u64, align: u64) -> Option<u64> {
        let candidate = self.free.iter().find_map(|(&start, &length)| {
            let at = align_up(start, align);
            (at.checked_add(size)? <= start + length).then_some((start, length, at))
        })?;
        let (start, length, at) = candidate;
        self.free.remove(&start);
        if at > start {
            self.free.insert(start, at - start);
        }
        let end = at + size;
        if end < start + length {
            self.free.insert(end, start + length - end);
        }
        self.bytes_free -= size;
        Some(at)
    }
    fn free(&mut self, offset: u64, size: u64) {
        let mut start = offset;
        let mut end = offset + size;
        if let Some((&prior, &prior_len)) = self.free.range(..offset).next_back() {
            if prior + prior_len == offset {
                start = prior;
                self.free.remove(&prior);
            }
        }
        if let Some((&next, _)) = self.free.range(offset..).next() {
            if next == end {
                let len = self.free.remove(&next).unwrap();
                end += len;
            }
        }
        self.free.insert(start, end - start);
        self.bytes_free += size;
    }
}

#[derive(Debug)]
struct HeapSlab {
    bytes: u64,
    free: RangeAllocator,
    live: u32,
}

#[derive(Debug)]
pub struct SlabPool {
    slab_bytes: u64,
    slabs: Vec<HeapSlab>,
    allocations: AHashMap<AllocationId, PlacedAllocation>,
    reusable: BTreeMap<u64, Vec<u32>>,
    next_id: u64,
}
impl SlabPool {
    pub fn new(slab_bytes: u64) -> Self {
        assert!(slab_bytes >= D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT);
        Self {
            slab_bytes,
            slabs: Vec::new(),
            allocations: AHashMap::new(),
            reusable: BTreeMap::new(),
            next_id: 1,
        }
    }
    pub fn allocate(&mut self, bytes: u64, class: ResourceClass) -> PlacedAllocation {
        let alignment = class.alignment();
        let size = align_up(bytes.max(1), alignment);
        let key = size.next_power_of_two();
        let candidate = self
            .reusable
            .range_mut(key..)
            .find_map(|(_, v)| v.pop())
            .filter(|&i| self.slabs[i as usize].free.bytes_free >= size);
        let (slab_index, offset) = if let Some(index) = candidate {
            let slab = &mut self.slabs[index as usize];
            if let Some(offset) = slab.free.allocate(size, alignment) {
                (index, offset)
            } else {
                let i = self.slabs.len() as u32;
                self.slabs.push(HeapSlab {
                    bytes: self.slab_bytes.max(size),
                    free: RangeAllocator::new(self.slab_bytes.max(size)),
                    live: 0,
                });
                let offset = self.slabs[i as usize]
                    .free
                    .allocate(size, alignment)
                    .expect("new slab fits its requested allocation");
                (i, offset)
            }
        } else {
            let i = self.slabs.len() as u32;
            self.slabs.push(HeapSlab {
                bytes: self.slab_bytes.max(size),
                free: RangeAllocator::new(self.slab_bytes.max(size)),
                live: 0,
            });
            let offset = self.slabs[i as usize]
                .free
                .allocate(size, alignment)
                .expect("new slab fits its requested allocation");
            (i, offset)
        };
        let slab = &mut self.slabs[slab_index as usize];
        slab.live += 1;
        if slab.free.bytes_free >= D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT {
            self.reusable
                .entry(slab.free.bytes_free.next_power_of_two())
                .or_default()
                .push(slab_index);
        }
        let result = PlacedAllocation {
            id: AllocationId(self.next_id),
            slab: slab_index,
            offset,
            size,
            alignment,
        };
        self.next_id += 1;
        self.allocations.insert(result.id, result);
        result
    }
    pub fn free(&mut self, id: AllocationId) -> Option<PlacedAllocation> {
        let a = self.allocations.remove(&id)?;
        let slab = &mut self.slabs[a.slab as usize];
        slab.free.free(a.offset, a.size);
        slab.live -= 1;
        self.reusable
            .entry(slab.free.bytes_free.next_power_of_two())
            .or_default()
            .push(a.slab);
        Some(a)
    }
    pub fn slab_count(&self) -> usize {
        self.slabs.len()
    }
    pub fn reserved_bytes(&self) -> u64 {
        self.slabs.iter().map(|s| s.bytes).sum()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransientRequest {
    pub key: u32,
    pub first_pass: u32,
    pub last_pass: u32,
    pub bytes: u64,
    pub class: ResourceClass,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AliasPlacement {
    pub key: u32,
    pub offset: u64,
    pub bytes: u64,
}

pub fn plan_aliases(requests: &mut [TransientRequest]) -> (Vec<AliasPlacement>, u64) {
    requests.sort_by_key(|r| r.first_pass);
    let mut active: Vec<(u32, u64, u64)> = Vec::new();
    let mut free = RangeAllocator::new(0);
    let mut capacity = 0;
    let mut out = Vec::with_capacity(requests.len());
    for r in requests {
        let mut i = 0;
        while i < active.len() {
            if active[i].0 < r.first_pass {
                let (_, off, bytes) = active.swap_remove(i);
                free.free(off, bytes);
            } else {
                i += 1;
            }
        }
        let bytes = align_up(r.bytes.max(1), r.class.alignment());
        let offset = free
            .allocate(bytes, r.class.alignment())
            .unwrap_or_else(|| {
                let o = align_up(capacity, r.class.alignment());
                capacity = o + bytes;
                o
            });
        active.push((r.last_pass, offset, bytes));
        out.push(AliasPlacement {
            key: r.key,
            offset,
            bytes,
        });
    }
    (out, capacity)
}


pub fn decode_min_mip_opaque(value: u8, mip_count: u8, global_max_mip: u8) -> Option<u8> {
    (value != u8::MAX).then(|| value.min(mip_count.saturating_sub(1)).min(global_max_mip))
}

#[derive(Debug)]
pub struct DescriptorRing {
    capacity: u32,
    slots: Vec<DescriptorSlot>,
}
#[derive(Debug, Default)]
struct DescriptorSlot {
    cursor: u32,
    fence: u64,
}
impl DescriptorRing {
    pub fn new(capacity_per_frame: u32, frames: usize) -> Self {
        assert!(frames > 0);
        Self {
            capacity: capacity_per_frame,
            slots: (0..frames).map(|_| DescriptorSlot::default()).collect(),
        }
    }
    pub fn begin_frame(&mut self, frame: u64, completed_fence: u64) -> Result<(), &'static str> {
        let s = &mut self.slots[frame as usize % self.slots.len()];
        if s.fence > completed_fence {
            return Err("descriptor frame slot still in flight");
        }
        s.cursor = 0;
        Ok(())
    }
    pub fn allocate(&mut self, frame: u64, count: u32) -> Option<u32> {
        let s = &mut self.slots[frame as usize % self.slots.len()];
        let increment = count.checked_mul(DESCRIPTOR_ALIGNMENT)?;
        (s.cursor.checked_add(increment)? <= self.capacity).then(|| {
            let base = s.cursor;
            s.cursor += increment;
            base
        })
    }
    pub fn seal_frame(&mut self, frame: u64, fence: u64) {
        self.slots[frame as usize % self.slots.len()].fence = fence;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct GpuMemoryConfig {
    pub budget_ratio: f32,
    pub minimum_budget_bytes: u64,
}
impl Default for GpuMemoryConfig {
    fn default() -> Self {
        Self {
            budget_ratio: 0.82,
            minimum_budget_bytes: 256 * 1024 * 1024,
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct BudgetAction {
    pub clamp_mips: bool,
    pub evicted_bytes: u64,
    pub hard_evicts: u32,
}
#[derive(Clone, Copy, Debug)]
struct TrackedHeap {
    bytes: u64,
    resident: bool,
    alias_pins: u32,
    touched: u64,
}

#[derive(Debug)]
pub struct GpuMemoryController {
    config: GpuMemoryConfig,
    heaps: AHashMap<u32, TrackedHeap>,
    cold: BinaryHeap<Reverse<(u64, u32)>>,
    pub current_usage: u64,
    pub budget: u64,
    pub evictions: u64,
    pub re_residencies: u64,
}
impl GpuMemoryController {
    pub fn new(config: GpuMemoryConfig) -> Self {
        assert!((0.0..=1.0).contains(&config.budget_ratio));
        Self {
            config,
            heaps: AHashMap::new(),
            cold: BinaryHeap::new(),
            current_usage: 0,
            budget: 0,
            evictions: 0,
            re_residencies: 0,
        }
    }
    pub fn track_heap(&mut self, id: u32, bytes: u64, frame: u64) {
        self.heaps.insert(
            id,
            TrackedHeap {
                bytes,
                resident: true,
                alias_pins: 0,
                touched: frame,
            },
        );
        self.cold.push(Reverse((frame, id)));
    }
    pub fn touch(&mut self, id: u32, frame: u64) {
        if let Some(h) = self.heaps.get_mut(&id) {
            h.touched = frame;
            self.cold.push(Reverse((frame, id)));
        }
    }
    pub fn set_alias_pins(&mut self, id: u32, pins: u32) {
        if let Some(h) = self.heaps.get_mut(&id) {
            h.alias_pins = pins;
        }
    }
    pub fn update_dxgi_usage(&mut self, current_usage: u64, budget: u64) {
        self.current_usage = current_usage;
        self.budget = budget;
    }
    pub fn ceiling(&self) -> u64 {
        ((self.budget as f64 * self.config.budget_ratio as f64) as u64)
            .max(self.config.minimum_budget_bytes.min(self.budget))
    }
    pub fn enforce(&mut self) -> BudgetAction {
        let ceiling = self.ceiling();
        if self.current_usage <= ceiling {
            return BudgetAction::default();
        }
        let mut action = BudgetAction {
            clamp_mips: true,
            ..Default::default()
        };
        let mut predicted = self.current_usage;
        while predicted > ceiling {
            let Some(Reverse((stamp, id))) = self.cold.pop() else {
                break;
            };
            let Some(h) = self.heaps.get_mut(&id) else {
                continue;
            };
            if h.touched != stamp || !h.resident || h.alias_pins != 0 {
                continue;
            }
            h.resident = false;
            predicted = predicted.saturating_sub(h.bytes);
            action.evicted_bytes += h.bytes;
            action.hard_evicts += 1;
            self.evictions += 1;
        }
        action
    }
    pub fn mark_resident(&mut self, id: u32, frame: u64) {
        if let Some(h) = self.heaps.get_mut(&id) {
            if !h.resident {
                h.resident = true;
                self.re_residencies += 1;
            }
            h.touched = frame;
            self.cold.push(Reverse((frame, id)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slab_reuses_hole() {
        let mut p = SlabPool::new(8 * 1024 * 1024);
        let a = p.allocate(10, ResourceClass::Buffer);
        p.free(a.id);
        let b = p.allocate(10, ResourceClass::Buffer);
        assert_eq!(a.slab, b.slab);
        assert_eq!(a.offset, b.offset);
    }
    #[test]
    fn aliases_non_overlapping() {
        let mut v = vec![
            TransientRequest {
                key: 1,
                first_pass: 0,
                last_pass: 1,
                bytes: 1,
                class: ResourceClass::Buffer,
            },
            TransientRequest {
                key: 2,
                first_pass: 2,
                last_pass: 3,
                bytes: 1,
                class: ResourceClass::Buffer,
            },
        ];
        let (p, _) = plan_aliases(&mut v);
        assert_eq!(p[0].offset, p[1].offset);
    }
    #[test]
    fn descriptor_ring_bounded() {
        let mut r = DescriptorRing::new(4, 3);
        r.begin_frame(0, 0).unwrap();
        assert_eq!(r.allocate(0, 4), Some(0));
        assert_eq!(r.allocate(0, 1), None);
    }
}

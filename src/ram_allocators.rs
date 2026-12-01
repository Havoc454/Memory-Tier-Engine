
use ahash::AHashMap;
use lz4_flex::{compress_prepend_size, decompress_size_prepended};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct SlabId(u32);
#[derive(Debug)]
struct HostSlab {
    raw: Option<Vec<u8>>,
    compressed: Option<Vec<u8>>,
    last_used: u64,
}

#[derive(Debug, Default)]
pub struct HostMemoryController {
    slabs: AHashMap<SlabId, HostSlab>,
    ages: BinaryHeap<Reverse<(u64, SlabId)>>,
    next: u32,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
    pub compression_saved_bytes: u64,
}
impl HostMemoryController {
    pub fn insert(&mut self, bytes: Vec<u8>, frame: u64) -> SlabId {
        let id = SlabId(self.next);
        self.next += 1;
        self.raw_bytes += bytes.len() as u64;
        self.slabs.insert(
            id,
            HostSlab {
                raw: Some(bytes),
                compressed: None,
                last_used: frame,
            },
        );
        self.ages.push(Reverse((frame, id)));
        id
    }
    pub fn touch(&mut self, id: SlabId, frame: u64) {
        if let Some(s) = self.slabs.get_mut(&id) {
            s.last_used = frame;
            self.ages.push(Reverse((frame, id)));
        }
    }
    pub fn read(&mut self, id: SlabId, frame: u64) -> Option<&[u8]> {
        let slab = self.slabs.get_mut(&id)?;
        if slab.raw.is_none() {
            let data = decompress_size_prepended(slab.compressed.as_ref()?).ok()?;
            self.compressed_bytes -= slab.compressed.as_ref().unwrap().len() as u64;
            self.raw_bytes += data.len() as u64;
            slab.compressed = None;
            slab.raw = Some(data);
        }
        slab.last_used = frame;
        self.ages.push(Reverse((frame, id)));
        slab.raw.as_deref()
    }
    pub fn compress_cold(&mut self, frame: u64, idle_frames: u64) -> u64 {
        let mut saved = 0;
        while let Some(Reverse((stamp, id))) = self.ages.peek().copied() {
            if frame.saturating_sub(stamp) < idle_frames {
                break;
            }
            self.ages.pop();
            let Some(s) = self.slabs.get_mut(&id) else {
                continue;
            };
            if s.last_used != stamp {
                continue;
            }
            let Some(raw) = s.raw.take() else { continue };
            let compressed = compress_prepend_size(&raw);
            if compressed.len() < raw.len() {
                saved += (raw.len() - compressed.len()) as u64;
                self.compression_saved_bytes += (raw.len() - compressed.len()) as u64;
                self.raw_bytes -= raw.len() as u64;
                self.compressed_bytes += compressed.len() as u64;
                s.compressed = Some(compressed);
            } else {
                s.raw = Some(raw);
            }
        }
        saved
    }
    pub fn compression_ratio(&self) -> f32 {
        let total = self.raw_bytes + self.compressed_bytes;
        if total == 0 {
            1.0
        } else {
            self.compressed_bytes as f32 / total as f32
        }
    }
}

#[derive(Debug)]
pub struct FixedSlabAllocator {
    block_size: usize,
    free: Vec<Vec<u8>>,
}
impl FixedSlabAllocator {
    pub fn new(block_size: usize) -> Self {
        assert!(block_size > 0);
        Self {
            block_size,
            free: Vec::new(),
        }
    }
    pub fn acquire(&mut self) -> Vec<u8> {
        self.free.pop().unwrap_or_else(|| vec![0; self.block_size])
    }
    pub fn release(&mut self, mut block: Vec<u8>) {
        if block.len() == self.block_size {
            block.fill(0);
            self.free.push(block)
        }
    }
}


#[derive(Debug, Default)]
pub struct LinearArena {
    data: Vec<u8>,
    cursor: usize,
}
impl LinearArena {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            data: Vec::with_capacity(capacity),
            cursor: 0,
        }
    }
    pub fn allocate(&mut self, bytes: usize, alignment: usize) -> Option<&mut [u8]> {
        if !alignment.is_power_of_two() {
            return None;
        }
        let at = (self.cursor + alignment - 1) & !(alignment - 1);
        let end = at.checked_add(bytes)?;
        if end > self.data.len() {
            self.data.resize(end, 0)
        }
        self.cursor = end;
        Some(&mut self.data[at..end])
    }
    pub fn reset(&mut self) {
        self.cursor = 0
    }
    pub fn used(&self) -> usize {
        self.cursor
    }
}

#[derive(Debug, Default)]
pub struct ObjectPool<T> {
    ready: Vec<T>,
}
impl<T> ObjectPool<T> {
    pub fn take_or(&mut self, make: impl FnOnce() -> T) -> T {
        self.ready.pop().unwrap_or_else(make)
    }
    pub fn recycle(&mut self, value: T) {
        self.ready.push(value)
    }
    pub fn len(&self) -> usize {
        self.ready.len()
    }
}

#[derive(Default, Debug)]
pub struct ContentDeduper {
    blocks: HashMap<[u8; 32], Vec<Arc<[u8]>>>,
    pub input_bytes: u64,
    pub unique_bytes: u64,
}
impl ContentDeduper {
    pub fn intern(&mut self, data: &[u8]) -> Arc<[u8]> {
        self.input_bytes += data.len() as u64;
        let key = *blake3::hash(data).as_bytes();
        let candidates = self.blocks.entry(key).or_default();
        if let Some(x) = candidates.iter().find(|x| x.as_ref() == data) {
            return x.clone();
        }
        let x: Arc<[u8]> = Arc::from(data);
        self.unique_bytes += data.len() as u64;
        candidates.push(x.clone());
        x
    }
    pub fn saved_bytes(&self) -> u64 {
        self.input_bytes.saturating_sub(self.unique_bytes)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct InternId(u32);
#[derive(Default, Debug)]
pub struct StringInterner {
    ids: AHashMap<Arc<str>, InternId>,
    values: Vec<Arc<str>>,
}
impl StringInterner {
    pub fn intern(&mut self, value: &str) -> InternId {
        if let Some(&i) = self.ids.get(value) {
            return i;
        }
        let v: Arc<str> = Arc::from(value);
        let id = InternId(self.values.len() as u32);
        self.ids.insert(v.clone(), id);
        self.values.push(v);
        id
    }
    pub fn get(&self, id: InternId) -> Option<&str> {
        self.values.get(id.0 as usize).map(AsRef::as_ref)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UploadAllocation {
    pub offset: u64,
    pub size: u64,
}
#[derive(Clone, Copy, Debug)]
struct InFlightUpload {
    end: u64,
    fence: u64,
}

#[derive(Debug)]
pub struct UploadRing {
    capacity: u64,
    head: u64,
    tail: u64,
    in_flight: std::collections::VecDeque<InFlightUpload>,
}
impl UploadRing {
    pub fn new(capacity: u64) -> Self {
        assert!(capacity > 0);
        assert_eq!(
            capacity % 256,
            0,
            "upload capacity must be 256-byte aligned"
        );
        Self {
            capacity,
            head: 0,
            tail: 0,
            in_flight: Default::default(),
        }
    }
    pub fn reclaim(&mut self, completed_fence: u64) {
        while self
            .in_flight
            .front()
            .is_some_and(|x| x.fence <= completed_fence)
        {
            self.tail = self.in_flight.pop_front().unwrap().end;
        }
    }
    pub fn allocate(
        &mut self,
        bytes: u64,
        fence: u64,
        completed_fence: u64,
    ) -> Option<UploadAllocation> {
        self.reclaim(completed_fence);
        let size = bytes.max(1).checked_add(255)? & !255;
        if size > self.capacity {
            return None;
        }
        self.head = self.head.checked_add(255)? & !255;
        let mut offset = self.head % self.capacity;
        if offset + size > self.capacity {
            self.head = self.head.checked_add(self.capacity - offset)?;
            offset = 0;
        }
        let end = self.head.checked_add(size)?;
        if end.saturating_sub(self.tail) > self.capacity {
            return None;
        }
        self.head = end;
        self.in_flight.push_back(InFlightUpload { end, fence });
        Some(UploadAllocation { offset, size })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cold_data_compresses() {
        let mut h = HostMemoryController::default();
        let id = h.insert(vec![0; 4096], 0);
        assert!(h.compress_cold(10, 3) > 0);
        assert_eq!(h.read(id, 11).unwrap().len(), 4096)
    }
    #[test]
    fn interning_is_stable() {
        let mut i = StringInterner::default();
        assert_eq!(i.intern("a"), i.intern("a"))
    }
    #[test]
    fn upload_requires_fence() {
        let mut r = UploadRing::new(512);
        assert!(r.allocate(300, 1, 0).is_some());
        assert!(r.allocate(300, 2, 0).is_none());
        assert!(r.allocate(300, 2, 1).is_some())
    }
}

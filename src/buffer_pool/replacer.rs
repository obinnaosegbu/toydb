/// Tracks which frames may be evicted and picks the least recently used one.
///
/// A frame is *evictable* when nothing is using it (pin count 0). Recency is
/// the time it became evictable. The buffer pool calls:
///   - `mark_evictable(f)`   when a frame's pin count drops to 0
///   - `mark_unevictable(f)` when a frame gets pinned
///   - `evict()`             when it needs a victim
///
/// Implemented as a doubly linked list stored in a `Vec` indexed by frame id,
/// so every operation is O(1).
pub struct LruReplacer {
    nodes: Vec<Node>,
    /// Least recently used end: the next victim.
    lru: Option<usize>,
    /// Most recently used end.
    mru: Option<usize>,
    len: usize,
}

/// List links for one frame.
#[derive(Clone, Copy, Default)]
struct Node {
    prev: Option<usize>,
    next: Option<usize>,
    linked: bool,
}

impl LruReplacer {
    /// `capacity` is the number of frames in the buffer pool.
    pub fn new(capacity: usize) -> Self {
        Self {
            nodes: vec![Node::default(); capacity],
            lru: None,
            mru: None,
            len: 0,
        }
    }

    /// The frame is no longer in use. It becomes the most recently used
    /// evictable frame. Does nothing if it is already evictable (keeps its place).
    ///
    /// Panics if `frame` is not below the capacity.
    pub fn mark_evictable(&mut self, frame: usize) {
        if !self.nodes[frame].linked {
            self.push_mru(frame);
        }
    }

    /// The frame is in use now and must not be evicted. Does nothing if it
    /// was not evictable.
    ///
    /// Panics if `frame` is not below the capacity.
    pub fn mark_unevictable(&mut self, frame: usize) {
        if self.nodes[frame].linked {
            self.unlink(frame);
        }
    }

    /// Removes and returns the least recently used evictable frame.
    pub fn evict(&mut self) -> Option<usize> {
        let victim = self.lru?;
        self.unlink(victim);
        Some(victim)
    }

    /// How many frames can currently be evicted.
    pub fn evictable_count(&self) -> usize {
        self.len
    }

    /// Appends an unlinked frame at the most recently used end.
    fn push_mru(&mut self, frame: usize) {
        let old_mru = self.mru;
        self.nodes[frame] = Node {
            prev: old_mru,
            next: None,
            linked: true,
        };
        match old_mru {
            Some(m) => self.nodes[m].next = Some(frame),
            None => self.lru = Some(frame), // The list was empty.
        }
        self.mru = Some(frame);
        self.len += 1;
    }

    /// Removes a linked frame, joining its neighbours.
    fn unlink(&mut self, frame: usize) {
        let Node { prev, next, .. } = self.nodes[frame];
        match prev {
            Some(p) => self.nodes[p].next = next,
            None => self.lru = next,
        }
        match next {
            Some(n) => self.nodes[n].prev = prev,
            None => self.mru = prev,
        }
        self.nodes[frame] = Node::default();
        self.len -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_in_lru_order() {
        let mut r = LruReplacer::new(4);
        r.mark_evictable(2);
        r.mark_evictable(0);
        r.mark_evictable(3);
        assert_eq!(r.evict(), Some(2));
        assert_eq!(r.evict(), Some(0));
        assert_eq!(r.evict(), Some(3));
        assert_eq!(r.evict(), None);
    }

    #[test]
    fn marking_evictable_twice_keeps_position() {
        let mut r = LruReplacer::new(3);
        r.mark_evictable(0);
        r.mark_evictable(1);
        r.mark_evictable(0); // already evictable, must not move
        assert_eq!(r.evictable_count(), 2);
        assert_eq!(r.evict(), Some(0));
    }

    #[test]
    fn unevictable_frames_are_skipped() {
        let mut r = LruReplacer::new(3);
        r.mark_evictable(0);
        r.mark_evictable(1);
        r.mark_evictable(2);
        r.mark_unevictable(0); // head
        r.mark_unevictable(1); // middle after the first removal
        assert_eq!(r.evictable_count(), 1);
        assert_eq!(r.evict(), Some(2));
        assert_eq!(r.evict(), None);
    }

    #[test]
    fn mark_unevictable_on_absent_frame_is_noop() {
        let mut r = LruReplacer::new(2);
        r.mark_unevictable(1);
        assert_eq!(r.evictable_count(), 0);
        assert_eq!(r.evict(), None);
    }

    #[test]
    fn evicted_frame_can_be_reinserted() {
        let mut r = LruReplacer::new(2);
        r.mark_evictable(0);
        assert_eq!(r.evict(), Some(0));
        r.mark_evictable(0);
        assert_eq!(r.evict(), Some(0));
    }
}

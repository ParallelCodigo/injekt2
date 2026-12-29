//! Only pages that were free in the last published generation or past its
//! high-water mark are writable. Retired IDs enter the next free list.
use super::*;
use std::collections::{HashMap, HashSet, VecDeque};

/// Decoded pages shared by clones. The tag identifies the committed file state they belong
/// to. `order` tracks insertion order for eviction.
#[derive(Default)]
pub(super) struct Cache {
    pub tag: Option<Meta>,
    slots: Vec<u8>,
    active: usize,
    nodes: HashMap<u64, Arc<Node>>,
    order: VecDeque<u64>,
}
impl Cache {
    pub fn count(&self) -> usize {
        self.nodes.len()
    }
    fn remember(&mut self, id: u64, node: Arc<Node>, capacity: usize) -> Option<(u64, Arc<Node>)> {
        if capacity == 0 {
            return None;
        }
        // Only a new ID enters the queue. Updating a page in place must not create a second
        // queue entry that could evict the same ID twice.
        if self.nodes.insert(id, node).is_none() {
            self.order.push_back(id);
            if self.order.len() > capacity {
                let old = self.order.pop_front().unwrap();
                return self.nodes.remove(&old).map(|entry| (old, entry));
            }
        }
        None
    }
}
/// Working state for one locked operation. The metadata in `m` can move ahead of the
/// published root while a writer prepares a batch.
pub(super) struct Tree<'a> {
    pub path: &'a Path,
    pub file: File,
    pub m: Meta,
    pub opts: &'a PagedOptions,
    pub cache: &'a mut Cache,
    /// IDs private to this batch. Updating them again cannot change the published tree.
    allocated: HashSet<u64>,
    /// IDs no longer needed by the new tree. Keep the previous root usable if the
    /// current write stops before the new root is published.
    retired: HashSet<u64>,
    /// Reusable IDs taken from an earlier free list and still available to this batch.
    spare: Vec<u64>,
    /// Cached pages whose newest contents still need to reach the file.
    dirty: HashSet<u64>,
}
impl<'a> Tree<'a> {
    pub fn start(
        path: &'a Path,
        mut file: File,
        opts: &'a PagedOptions,
        cache: &'a mut Cache,
        verify: bool,
    ) -> Result<Self> {
        let prev = cache.tag.take();
        let saved = if verify {
            None
        } else {
            prev.map(|m| (m, cache.active))
        };
        let (m, active) = Meta::read(&mut file, path, &mut cache.slots, saved)?;
        cache.active = active;
        limit("paged file bytes", m.bytes(), opts.max_file_bytes)?;
        // A page ID can be reused after a commit. When the root changes, an old cached page
        // with the right number can still contain the wrong data.
        if verify || prev != Some(m) {
            cache.nodes.clear();
            cache.order.clear();
        }
        // A panic or error leaves the cache untagged. Only a successful
        // operation attaches a generation to its cached uncommitted pages.
        Ok(Self {
            path,
            file,
            m,
            opts,
            cache,
            allocated: HashSet::new(),
            retired: HashSet::new(),
            spare: Vec::new(),
            dirty: HashSet::new(),
        })
    }
    fn capacity(&self) -> usize {
        self.opts.cache_bytes / self.m.size
    }
    pub fn load(&mut self, id: u64) -> Result<Arc<Node>> {
        let off = self.m.offset(id)?;
        // Arc::clone shares the decoded page. A caller can keep reading this page even if a
        // later lookup evicts it from the cache.
        if let Some(node) = self.cache.nodes.get(&id) {
            return Ok(node.clone());
        }
        let mut b = vec![0; self.m.size];
        self.file
            .seek(SeekFrom::Start(off))
            .and_then(|_| self.file.read_exact(&mut b))
            .map_err(|e| ioerr("read INJ4 page", self.path, e))?;
        let node = Arc::new(Node::decode(&self.m, id, &b)?);
        self.remember(id, node.clone())?;
        Ok(node)
    }
    fn extend(&mut self) -> Result<u64> {
        limit(
            "paged file bytes",
            add(self.m.bytes(), self.m.size as u64)?,
            self.opts.max_file_bytes,
        )?;
        self.m.pages += 1;
        Ok(self.m.pages)
    }
    /// Prefer reusable space from the previous commit. Grow the file only when the current
    /// operation runs out of spare IDs.
    fn allocate(&mut self) -> Result<u64> {
        if self.spare.is_empty() && self.m.free != 0 {
            let page = self.m.free;
            let node = self.load(page)?;
            let Node::Free(next, ids) = node.as_ref() else {
                return Err(bad(self.m.offset(page)?, "expected free-list page"));
            };
            // The list page itself is metadata. Its entries are reusable now, but the page
            // describing them stays intact until the new root is published.
            self.m.free = *next;
            self.spare.extend_from_slice(ids);
            self.retire(page)?;
        }
        let id = match self.spare.pop() {
            Some(id) => id,
            None => self.extend()?,
        };
        if self.retired.contains(&id) || !self.allocated.insert(id) {
            return Err(bad(self.m.offset(id)?, "duplicate allocation"));
        }
        Ok(id)
    }
    pub fn retire(&mut self, id: u64) -> Result<()> {
        if !self.retired.insert(id) {
            return Err(bad(self.m.offset(id)?, "page retired twice"));
        }
        Ok(())
    }
    fn remember(&mut self, id: u64, node: Arc<Node>) -> Result<()> {
        if let Some((old, evicted)) = self.cache.remember(id, node, self.capacity()) {
            // A clean page can be forgotten. Write a changed page before dropping its last
            // cached copy so the next lookup sees this batch’s edits.
            if self.dirty.remove(&old) {
                self.persist(old, &evicted)?
            }
        }
        Ok(())
    }
    // Coalesce repeated edits on a private path. A cache eviction may
    // spill an uncommitted page, but it is not yet reachable from disk.
    fn write(&mut self, id: u64, page: Node) -> Result<()> {
        if self.capacity() == 0 {
            return self.persist(id, &page);
        }
        self.remember(id, Arc::new(page))?;
        self.dirty.insert(id);
        Ok(())
    }
    fn persist(&mut self, id: u64, page: &Node) -> Result<()> {
        let b = page.encode(&self.m, id)?;
        let off = self.m.offset(id)?;
        self.file
            .seek(SeekFrom::Start(off))
            .and_then(|_| self.file.write_all(&b))
            .map_err(|e| ioerr("write INJ4 page", self.path, e))?;

        Ok(())
    }
    /// Within one batch, pages that were never published may be updated in place.
    pub fn save(&mut self, old: u64, page: Node) -> Result<u64> {
        let id = if old != 0 && self.allocated.contains(&old) {
            old
        } else {
            // If a published page is being replaced, leave it intact until commit.
            // A brand-new page (old == 0) only needs a fresh ID.
            if old != 0 {
                self.retire(old)?
            }
            self.allocate()?
        };
        self.write(id, page)?;
        Ok(id)
    }
    fn freelist(&mut self) -> Result<()> {
        let capacity = self.m.chunk() / 8;
        // The untouched suffix remains reachable. Use spare IDs for new
        // free-list pages first, and never overwrite a page just retired.
        let mut left = std::mem::take(&mut self.spare);
        let mut dead: Vec<_> = self.retired.drain().collect();
        while !dead.is_empty() || !left.is_empty() {
            let page = if left.len() + dead.len() > 1 && !left.is_empty() {
                left.pop().unwrap()
            } else {
                self.extend()?
            };
            let mut ids = Vec::new();
            while ids.len() < capacity {
                let Some(id) = dead.pop().or_else(|| left.pop()) else {
                    break;
                };
                ids.push(id);
            }
            self.write(page, Node::Free(self.m.free, ids))?;
            self.m.free = page;
        }
        Ok(())
    }
    pub fn begin(&mut self) -> Result<()> {
        use std::hash::{BuildHasher, RandomState};
        self.m.generation = add(self.m.generation, 1)?;
        // Recovery can revisit a generation number with a different payload.
        self.m.nonce = RandomState::new().hash_one(self.m.generation);
        Ok(())
    }
    /// Publish a complete batch in two syncs. The first makes the pages durable. The second
    /// makes the root that points to them durable.
    pub fn commit(&mut self) -> Result<()> {
        self.freelist()?;
        let mut ids: Vec<_> = self.dirty.drain().collect();
        // Flush pages in file order, even though the dirty set has no fixed order.
        ids.sort_unstable();
        for id in ids {
            let page = self
                .cache
                .nodes
                .get(&id)
                .ok_or(bad(0, "missing dirty page"))?
                .clone();
            self.persist(id, &page)?;
        }
        self.file
            .sync_all()
            .map_err(|e| ioerr("sync INJ4 pages", self.path, e))?;
        // Switch slots only after the pages are synced. If the new slot is torn, a reader
        // can still select the previous complete root.
        let slot = 1 - self.cache.active;
        let off = (slot * SLOT) as u64;
        let header = self.m.encode();
        self.file
            .seek(SeekFrom::Start(off))
            .and_then(|_| self.file.write_all(&header))
            .and_then(|_| self.file.sync_all())
            .map_err(|e| ioerr("publish INJ4 root", self.path, e))?;
        self.cache.active = slot;
        self.cache.slots[slot * SLOT..(slot + 1) * SLOT].copy_from_slice(&header);
        Ok(())
    }
}

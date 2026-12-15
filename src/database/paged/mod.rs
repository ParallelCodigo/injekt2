//! INJ4 page-indexed storage. No change to pre-2.0 file formats.
use super::*;
use std::{
    collections::BTreeMap,
    io::Read,
    sync::{Arc, Mutex},
};
mod codec;
mod pages;
mod tree;
use codec::*;
use pages::{Cache, Tree};

/// Limits for the page engine. Page size applies only when creating a file.
#[derive(Clone, Debug)]
pub struct PagedOptions {
    pub page_size: usize,
    /// Number of encoded page bytes to cache. Decoded objects have additional overhead.
    pub cache_bytes: usize,
    pub max_file_bytes: u64,
    pub max_value_bytes: u64,
    pub max_batch_edits: u64,
    pub max_batch_bytes: u64,
    pub read_only: bool,
    pub create_if_missing: bool,
    pub lock_timeout: Option<Duration>,
}
impl Default for PagedOptions {
    fn default() -> Self {
        Self {
            page_size: 4096,
            cache_bytes: 8 * 1024 * 1024,
            max_file_bytes: 1 << 40,
            max_value_bytes: 16 * 1024 * 1024,
            max_batch_edits: 1_000_000,
            max_batch_bytes: 256 * 1024 * 1024,
            read_only: false,
            create_if_missing: true,
            lock_timeout: Some(Duration::from_secs(5)),
        }
    }
}
impl PagedOptions {
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.page_size, 4096 | 8192 | 16384)
            || self.max_file_bytes < DATA
            || self.max_value_bytes > u32::MAX as u64
            || self.max_value_bytes > isize::MAX as u64
        {
            return Err(Error::InvalidConfig("invalid page size or limits"));
        }
        Ok(())
    }
    pub fn read_only() -> Self {
        Self {
            read_only: true,
            create_if_missing: false,
            ..Default::default()
        }
    }
}
/// Final edit wins. Text and binary values are stored natively.
#[derive(Debug, Clone)]
pub enum PageEdit {
    Put(String, Value),
    Remove(String),
}
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct PageReport {
    pub page_size: usize,
    pub generation: u64,
    pub pages: u64,
    pub committed_bytes: u64,
    pub entries: u64,
    pub height: usize,
    pub leaves: u64,
    pub branches: u64,
    pub overflow_pages: u64,
    pub free_pages: u64,
    pub free_list_pages: u64,
}
/// INJ4 local database with a persistent copy-on-write B+ tree.
/// Operations coordinate through the same sidecar as the legacy engines.
#[doc = include_str!("../../../PAGED.md")]
#[derive(Clone)]
pub struct PagedDatabase {
    path: PathBuf,
    opts: PagedOptions,
    cache: Arc<Mutex<Cache>>,
}
impl fmt::Debug for PagedDatabase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagedDatabase")
            .field("path", &self.path)
            .field("options", &self.opts)
            .finish_non_exhaustive()
    }
}
impl PagedDatabase {
    fn handle(path: &Path, opts: PagedOptions) -> Result<Self> {
        opts.validate()?;
        Ok(Self {
            path: canonical(path)?,
            opts,
            cache: Default::default(),
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, PagedOptions::default())
    }
    pub fn open_with(path: impl AsRef<Path>, opts: PagedOptions) -> Result<Self> {
        let db = Self::handle(path.as_ref(), opts)?;
        {
            let create = db.opts.create_if_missing && !db.opts.read_only;
            let _guard = lock(&db.path, create, db.opts.lock_timeout)?;
            if !exists(&db.path)? {
                if !create {
                    return Err(Error::Missing(db.path.clone()));
                }
                db.initialize(vec![])?;
            }
        }
        db.access(false, false, |t| {
            if t.m.root != 0
                && !matches!(t.load(t.m.root)?.as_ref(), Node::Leaf(_) | Node::Branch(_))
            {
                return Err(bad(0, "invalid INJ4 root"));
            }
            Ok(())
        })?;
        Ok(db)
    }
    /// Atomic copy migration. Reject duplicate keys and refuse to overwrite
    /// an existing destination. Rows must fit the configured batch limits.
    pub fn create_new(path: impl AsRef<Path>, opts: PagedOptions, rows: TypedRows) -> Result<Self> {
        let db = Self::handle(path.as_ref(), opts)?;
        if db.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _guard = lock(&db.path, true, db.opts.lock_timeout)?;
        if exists(&db.path)? {
            return Err(Error::AlreadyExists(db.path.clone()));
        }
        db.initialize(rows)?;
        Ok(db)
    }
    fn initialize(&self, mut rows: TypedRows) -> Result<()> {
        let path = &self.path;
        let opts = &self.opts;
        limit("batch edits", rows.len() as u64, opts.max_batch_edits)?;
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if rows.windows(2).any(|x| x[0].0 == x[1].0) {
            return Err(Error::InvalidConfig("duplicate INJ4 key"));
        }
        let total = rows
            .iter()
            .try_fold(0, |n, (k, v)| add(n, k.len() as u64 + v.byte_len() as u64))?;
        limit("batch bytes", total, opts.max_batch_bytes)?;
        let temp = reliability::temporary(path);
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .open(&temp)
            .map_err(|e| ioerr("create INJ4", path, e))?;
        let result = (|| {
            let header = Meta::new(opts.page_size).encode();
            f.write_all(&header)
                .and_then(|_| f.write_all(&header))
                .and_then(|_| f.rewind())
                .map_err(|e| ioerr("initialize root slots", path, e))?;
            if rows.is_empty() {
                f.sync_all().map_err(|e| ioerr("sync INJ4", path, e))?;
                drop(f)
            } else {
                let mut cache = Cache::default();
                let mut t = Tree::start(path, f, opts, &mut cache, false)?;
                t.begin()?;
                for (k, v) in rows {
                    t.modify(k, Some(v))?;
                }
                t.commit()?;
                // Both initial slots must describe the imported data.
                t.file
                    .rewind()
                    .and_then(|_| t.file.write_all(&t.m.encode()))
                    .and_then(|_| t.file.sync_all())
                    .map_err(|e| ioerr("sync imported root", path, e))?;
            }
            fs::hard_link(&temp, path).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Error::AlreadyExists(path.to_owned())
                } else {
                    ioerr("link INJ4", path, e)
                }
            })?;
            #[cfg(unix)]
            reliability::sync_parent(path).map_err(|e| ioerr("sync INJ4 directory", path, e))?;
            Ok(())
        })();
        let _ = fs::remove_file(temp);
        result
    }
    fn access<T>(
        &self,
        write: bool,
        verify: bool,
        run: impl FnOnce(&mut Tree<'_>) -> Result<T>,
    ) -> Result<T> {
        if write && self.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _guard = lock(&self.path, write, self.opts.lock_timeout)?;
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .open(&self.path)
            .map_err(|e| ioerr("open INJ4", &self.path, e))?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut t = Tree::start(&self.path, file, &self.opts, &mut cache, verify)?;
        if write {
            t.begin()?;
        }
        let result = run(&mut t)?;
        if write {
            t.commit()?;
        }
        t.cache.tag = Some(t.m);
        Ok(result)
    }
    pub fn len(&self) -> Result<u64> {
        self.access(false, false, |t| Ok(t.m.entries))
    }
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    pub fn page_size(&self) -> Result<usize> {
        self.access(false, false, |t| Ok(t.m.size))
    }
    pub fn max_key_bytes(&self) -> Result<usize> {
        self.access(false, false, |t| Ok(t.m.max_key()))
    }
    pub fn cached_pages(&self) -> usize {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).count()
    }
    pub fn clear_cache(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Cache::default()
    }
    pub fn get(&self, key: &str) -> Result<Option<Value>> {
        self.access(false, false, |t| t.get(key))
    }
    /// All reads observe one locked generation.
    pub fn get_many<K: AsRef<str>>(&self, keys: &[K]) -> Result<Vec<Option<Value>>> {
        self.access(false, false, |t| {
            keys.iter().map(|k| t.get(k.as_ref())).collect()
        })
    }
    pub fn put(&self, key: impl Into<String>, value: Value) -> Result<()> {
        self.batch([PageEdit::Put(key.into(), value)])
    }
    pub fn remove(&self, key: impl Into<String>) -> Result<()> {
        self.batch([PageEdit::Remove(key.into())])
    }
    /// Commit edits under one new root. Input runs before the exclusive lock.
    pub fn batch(&self, edits: impl IntoIterator<Item = PageEdit>) -> Result<()> {
        if self.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let mut pending = BTreeMap::new();
        let mut bytes = 0;
        for (i, edit) in edits.into_iter().enumerate() {
            limit("batch edits", i as u64 + 1, self.opts.max_batch_edits)?;
            let (k, v) = match edit {
                PageEdit::Put(k, v) => (k, Some(v)),
                PageEdit::Remove(k) => (k, None),
            };
            let n = v.as_ref().map_or(0, |v| v.byte_len() as u64);
            limit("value bytes", n, self.opts.max_value_bytes)?;
            bytes = add(bytes, k.len() as u64 + n)?;
            limit("batch bytes", bytes, self.opts.max_batch_bytes)?;
            pending.insert(k, v);
        }
        if pending.is_empty() {
            return Ok(());
        }
        self.access(true, false, |t| {
            for (k, v) in pending {
                t.modify(k, v)?;
            }
            Ok(())
        })
    }
    /// Half-open lexical range. Return false from the callback to stop.
    /// The shared lock is held throughout. Do not reenter this database.
    pub fn visit_range(
        &self,
        start: &str,
        end: Option<&str>,
        mut visit: impl FnMut(&str, Value) -> Result<bool>,
    ) -> Result<()> {
        if end.is_some_and(|end| start > end) {
            return Err(Error::InvalidConfig("range start exceeds end"));
        }
        self.access(false, false, |t| {
            t.walk(t.m.root, start, 0, &mut visit, &|k| {
                end.is_none_or(|e| k < e)
            })
            .map(drop)
        })
    }
    pub fn range(&self, start: &str, end: &str) -> Result<TypedRows> {
        let mut rows = vec![];
        self.visit_range(start, Some(end), |k, v| {
            rows.push((k.into(), v));
            Ok(true)
        })?;
        Ok(rows)
    }
    pub fn prefix(&self, prefix: &str) -> Result<TypedRows> {
        self.access(false, false, |t| {
            let mut rows = vec![];
            t.walk(
                t.m.root,
                prefix,
                0,
                &mut |k, v| {
                    rows.push((k.into(), v));
                    Ok(true)
                },
                &|k| k.starts_with(prefix),
            )?;
            Ok(rows)
        })
    }
    /// Full validation, including tree heights, branch fences, overflow
    /// chains and the disjointness and completeness of the free list.
    pub fn inspect(&self) -> Result<PageReport> {
        self.access(false, true, |t| t.verify())
    }
}

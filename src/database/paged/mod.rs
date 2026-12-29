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
    /// Size of each data page in bytes. Choose 4096 (default), 8192 or 16384. Existing
    /// databases keep the size in their header.
    pub page_size: usize,
    /// Number of encoded page bytes to cache. Decoded objects have additional overhead.
    pub cache_bytes: usize,
    /// Maximum committed file length, including both root slots and reusable pages.
    /// Defaults to 1 TiB.
    pub max_file_bytes: u64,
    /// Maximum size of one value in bytes (16 MiB by default), checked on writes and when
    /// reading a value.
    pub max_value_bytes: u64,
    /// How many edits one batch may receive, including repeated keys. Defaults to
    /// 1,000,000.
    pub max_batch_edits: u64,
    /// Maximum sum of input key and value bytes in a batch (256 MiB by default). A removal
    /// still counts its key.
    pub max_batch_bytes: u64,
    /// Set to `true` to reject writes and require an existing database.
    pub read_only: bool,
    /// Create a missing file on open if writes are allowed. Enabled by default.
    pub create_if_missing: bool,
    /// How long to wait for the file lock. Defaults to five seconds. `None` waits
    /// indefinitely.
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
    /// Check settings before touching the filesystem.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidConfig`] for an unsupported page size, a file budget too
    /// small for the two root slots, or a value limit that cannot fit the format or
    /// platform.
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
    /// Return default limits with writes and automatic creation disabled. Pass these
    /// options to [`PagedDatabase::open_with`] to avoid creating a file after a typo.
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
    /// Store the value under this key, replacing any previous value.
    Put(String, Value),
    /// Delete this key if present. An absent key is allowed.
    Remove(String),
}
/// What [`PagedDatabase::inspect`] found in the committed tree.
///
/// A **page** is a fixed-size block of the file. The tree uses some blocks to find keys and
/// others to hold data. Deleted rows can leave reusable space, so `pages` can stay the same
/// even when `entries` falls.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct PageReport {
    /// Bytes in each data page, as recorded in this file.
    pub page_size: usize,
    /// Commit number in the selected root slot. One batch can change many rows at once.
    pub generation: u64,
    /// All committed pages after the two root slots, including free pages.
    pub pages: u64,
    /// Logical file length in bytes. An interrupted write can leave extra bytes on disk.
    pub committed_bytes: u64,
    /// Number of live key-value pairs, counted by visiting the leaves.
    pub entries: u64,
    /// Levels from the root to a leaf. Zero for an empty tree, one for a single leaf.
    pub height: usize,
    /// Pages containing sorted keys and their values or references to larger values.
    pub leaves: u64,
    /// Pages that route a search to child pages.
    pub branches: u64,
    /// Pages holding chunks of values too large to store in a leaf.
    pub overflow_pages: u64,
    /// Unused page IDs available for future writes.
    pub free_pages: u64,
    /// Pages that store the list of available IDs. These are separate from `free_pages`.
    pub free_list_pages: u64,
}
/// A local key-value database with unique text keys and typed values.
///
/// A B+ tree is a sorted index. Reads follow a short path of pages to a key.
/// Writes build a replacement path and publish it when the batch is ready.
/// Clones share the page cache. Each operation locks the file independently.
///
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
    /// Borrow the resolved path of the data file. This does not include the lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Open an INJ4 database, creating an empty one if the file is missing.
    ///
    /// Use a writable local directory that already exists. A relative path starts in the
    /// current working directory. See [`Self::open_with`] for limits and errors.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, PagedOptions::default())
    }
    /// Open with explicit settings. A read-only handle still needs access to the writable
    /// `.injekt-lock` file beside the database.
    ///
    /// Opening checks the root metadata and root page. Use [`Self::inspect`] to check the
    /// rest of the tree.
    ///
    /// # Errors
    ///
    /// Missing files return [`Error::Missing`] when creation is disabled. Invalid settings,
    /// a damaged root, lock timeouts and filesystem failures also return errors.
    pub fn open_with(path: impl AsRef<Path>, opts: PagedOptions) -> Result<Self> {
        let db = Self::handle(path.as_ref(), opts)?;
        {
            let create = db.opts.create_if_missing && !db.opts.read_only;
            // Serialize creation so two first-time openers cannot initialize the same path.
            // Release this guard before access() acquires its own shared lock.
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
    ///
    /// # Errors
    ///
    /// Returns [`Error::AlreadyExists`] if the destination exists, [`Error::ReadOnly`] for
    /// read-only options, or [`Error::InvalidConfig`] for duplicate keys. The filesystem
    /// must support hard links. After a sync error, check the destination before retrying.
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
        // Sorting brings duplicate keys together. Reject them before creating a file so a
        // migration cannot silently lose a row.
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
            // A new file starts with two identical roots. A later commit replaces just one
            // slot, leaving a fallback if the write is interrupted.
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
            // The completed temporary file gets a second name. Creating the link fails if
            // the destination appeared while the import was running.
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
        // The file lock coordinates processes. The mutex below protects the page cache
        // shared by clones in this process. Always take them in this order.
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
        // The closure can build new pages, but only commit() makes them reachable. An early
        // return here also leaves the cache without a valid generation tag.
        let result = run(&mut t)?;
        if write {
            t.commit()?;
        }
        t.cache.tag = Some(t.m);
        Ok(result)
    }
    /// Read the count of distinct keys from the current root without visiting every row.
    pub fn len(&self) -> Result<u64> {
        self.access(false, false, |t| Ok(t.m.entries))
    }
    /// Return `true` when the database has no keys. An empty database still has a header.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    /// Read the actual page size in bytes, including when another size was requested at
    /// open.
    pub fn page_size(&self) -> Result<usize> {
        self.access(false, false, |t| Ok(t.m.size))
    }
    /// Return the maximum UTF-8 byte length of a key. For 4096-byte pages the limit is 992
    /// bytes. Check `key.len()` because one character can take several bytes.
    pub fn max_key_bytes(&self) -> Result<usize> {
        self.access(false, false, |t| Ok(t.m.max_key()))
    }
    /// Count decoded pages currently held in memory by this handle and its clones.
    pub fn cached_pages(&self) -> usize {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).count()
    }
    /// Release cached pages for this handle and its clones. Stored data stays on disk.
    pub fn clear_cache(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Cache::default()
    }
    /// Read a value by exact key. The returned [`Value`] belongs to the caller.
    ///
    /// `Ok(None)` means the key was absent. A failed read returns `Err` so you can
    /// distinguish a missing note from a damaged file.
    ///
    /// ```rust
    /// use injekt2::database::{PagedDatabase, Result, Value};
    /// # fn main() -> Result<()> {
    /// # let dir = std::env::temp_dir().join(format!("injekt2-lookup.inj4-{}", std::process::id()));
    /// # std::fs::create_dir(&dir).unwrap();
    /// let path = "lookup.inj4";
    /// # let path = dir.join(path);
    /// let db = PagedDatabase::open(&path)?;
    /// db.put("note/1", Value::Text("Buy limes".into()))?;
    /// assert_eq!(db.get("note/1")?, Some(Value::Text("Buy limes".into())));
    /// db.remove("note/1")?;
    /// assert_eq!(db.get("note/1")?, None);
    /// # std::fs::remove_file(&path).unwrap();
    /// # std::fs::remove_file(dir.join("lookup.inj4.injekt-lock")).unwrap();
    /// # std::fs::remove_dir(dir).unwrap();
    /// # Ok(()) }
    /// ```
    pub fn get(&self, key: &str) -> Result<Option<Value>> {
        self.access(false, false, |t| t.get(key))
    }
    /// All reads observe one locked generation.
    /// The output follows the input order, including duplicate requests. Missing keys keep
    /// their position as `None`. An error fails the entire call.
    pub fn get_many<K: AsRef<str>>(&self, keys: &[K]) -> Result<Vec<Option<Value>>> {
        self.access(false, false, |t| {
            keys.iter().map(|k| t.get(k.as_ref())).collect()
        })
    }
    /// Insert a new key or replace its value in one commit. Use [`Self::batch`] to commit
    /// several related changes together.
    ///
    /// # Errors
    ///
    /// Returns an error for read-only handles, exceeded limits, or a failed lock, read or
    /// write. After a sync failure, reopen and check the value before retrying.
    pub fn put(&self, key: impl Into<String>, value: Value) -> Result<()> {
        self.batch([PageEdit::Put(key.into(), value)])
    }
    /// Remove a key if present. A missing key is allowed. The operation still requires
    /// write access. Freed space can be reused, so the file may keep its size.
    pub fn remove(&self, key: impl Into<String>) -> Result<()> {
        self.batch([PageEdit::Remove(key.into())])
    }
    /// Commit edits under one new root. Input runs before the exclusive lock.
    ///
    /// If a key appears more than once, its last edit wins. All inputs count toward the
    /// limits. An empty batch on a writable handle makes no commit.
    ///
    /// # Errors
    ///
    /// A rejected edit prevents publication of the whole batch. If syncing the new root
    /// fails, reopen and verify the result before retrying.
    ///
    /// # Example
    ///
    /// ```rust
    /// use injekt2::database::{PageEdit, PagedDatabase, Result, Value};
    /// # fn main() -> Result<()> {
    /// # let dir = std::env::temp_dir().join(format!("injekt2-batch.inj4-{}", std::process::id()));
    /// # std::fs::create_dir(&dir).unwrap();
    /// let path = "batch.inj4";
    /// # let path = dir.join(path);
    /// let db = PagedDatabase::open(&path)?;
    /// db.batch([
    ///     PageEdit::Put("note/2".into(), Value::Text("Tea".into())),
    ///     PageEdit::Put("note/1".into(), Value::Text("Milk".into())),
    ///     PageEdit::Remove("note/2".into()),
    /// ])?;
    /// let notes = db.get_many(&["note/2", "note/1"])?;
    /// assert_eq!(notes, [None, Some(Value::Text("Milk".into()))]);
    /// # std::fs::remove_file(&path).unwrap();
    /// # std::fs::remove_file(dir.join("batch.inj4.injekt-lock")).unwrap();
    /// # std::fs::remove_dir(dir).unwrap();
    /// # Ok(()) }
    /// ```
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
            // A later edit for the same key replaces the earlier one in this map. Charge
            // both edits above so repeated keys cannot bypass the input budget.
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
    /// Read one matching row at a time without collecting an entire range.
    /// The callback holds a shared lock. Do not call this database again inside it.
    ///
    /// Visit keys in ascending order from `start` (included) to `end` (excluded). `None`
    /// continues through the last key. Return `Ok(true)` to keep reading, `Ok(false)` to
    /// finish successfully, or `Err` to propagate a failure.
    ///
    /// # Errors
    ///
    /// A start above the end returns [`Error::InvalidConfig`]. File errors and callback
    /// errors stop the scan immediately.
    ///
    /// # Example
    ///
    /// ```rust
    /// use injekt2::database::{PagedDatabase, Result, Value};
    /// # fn main() -> Result<()> {
    /// # let dir = std::env::temp_dir().join(format!("injekt2-scan.inj4-{}", std::process::id()));
    /// # std::fs::create_dir(&dir).unwrap();
    /// let path = "scan.inj4";
    /// # let path = dir.join(path);
    /// let db = PagedDatabase::open(&path)?;
    /// db.put("b", Value::Binary(vec![2]))?;
    /// db.put("a", Value::Binary(vec![1]))?;
    /// let mut first = None;
    /// db.visit_range("a", None, |key, _| {
    ///     first = Some(key.to_owned());
    ///     Ok(false) // Only the first match is needed.
    /// })?;
    /// assert_eq!(first.as_deref(), Some("a"));
    /// # std::fs::remove_file(&path).unwrap();
    /// # std::fs::remove_file(dir.join("scan.inj4.injekt-lock")).unwrap();
    /// # std::fs::remove_dir(dir).unwrap();
    /// # Ok(()) }
    /// ```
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
    /// Collect rows in key order with `start <= key < end`. For example, `range("a", "c")`
    /// includes `"a"` and `"b"` but excludes `"c"`. Equal bounds give an empty vector.
    /// Reversed bounds return [`Error::InvalidConfig`]. Use [`Self::visit_range`] for large
    /// results.
    pub fn range(&self, start: &str, end: &str) -> Result<TypedRows> {
        let mut rows = vec![];
        self.visit_range(start, Some(end), |k, v| {
            rows.push((k.into(), v));
            Ok(true)
        })?;
        Ok(rows)
    }
    /// Collect every key-value pair whose key starts with `prefix`, in key order. `"note/"`
    /// matches `"note/1"` and `"note/2"`. An empty prefix loads every row.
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
    ///
    /// This reads the tree from disk and tracks visited page IDs in memory. Use it for
    /// diagnostics. [`Self::len`] is cheaper if you only want the entry count.
    ///
    /// # Errors
    ///
    /// Returns an error for inconsistent pages, exceeded limits or file access failures. No
    /// pages are repaired or deleted.
    pub fn inspect(&self) -> Result<PageReport> {
        self.access(false, true, |t| t.verify())
    }
}

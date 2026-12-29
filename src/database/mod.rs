//! File-backed storage with explicit formats. To start a new project, see
//! [`PagedDatabase`] and the [five-minute quick start](crate).
//!
//! | Handle | File format | Key behavior |
//! | --- | --- | --- |
//! | [`PagedDatabase`] | INJ4 | Unique keys, sorted reads, text or bytes |
//! | [`JournalDatabase`] | IJ31 | Unique keys, groups of edits appended together |
//! | [`TypedDatabase`] | INJ3 | Ordered snapshots with duplicate keys and typed values |
//! | [`Database`] | INJ2 or legacy text | Ordered text rows, including duplicates |
//!
//! Use the engine that created your file. Changing its extension does not convert it.
//! A **snapshot** stores the rows at one point in time. A **journal** records later
//! edits. A **checkpoint** combines the two into a fresh base for future reads.
//!
//! Reads and writes use a neighboring `.injekt-lock` file. Leave it in place.
//! A shared lock lets readers work together. An exclusive lock lets a writer
//! finish before another operation can observe its changes.
mod cache;
mod config;
mod journal;
pub use journal::{Durability, JournalDatabase, JournalEdit, JournalReport};
mod operations;
mod paged;
pub use paged::{PageEdit, PageReport, PagedDatabase, PagedOptions};
mod scan;
mod typed;
use crate::{reliability, shard::TErrors, storage};
use operations::Snapshot;
use std::{
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
pub use typed::{TypedDatabase, TypedRows, Value};

/// The result of a database operation. `Result<T>` holds either `Ok(T)` or an [`Error`].
/// Inside a function returning this type, `?` forwards failures to its caller.
pub type Result<T> = std::result::Result<T, Error>;
/// Owned `(key, value)` text pairs in row order. A vector can keep several rows with the
/// same key. See [`TypedRows`] for mixed text and binary values.
pub type Rows = Vec<(String, String)>;

/// Structured failure with context, including original OS error where available.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A filesystem operation failed. Inspect `source` for the operating system error.
    Io {
        /// The step that failed, such as opening the file or syncing a snapshot.
        operation: &'static str,
        /// Path associated with the failed operation.
        path: PathBuf,
        /// Underlying error, including its [`std::io::ErrorKind`].
        source: io::Error,
    },
    /// A failure reported by the shared INJ2 storage routines.
    Storage(TErrors),
    /// The file failed validation. Check that you opened it with the correct engine before
    /// attempting recovery.
    Corrupt {
        /// Byte position associated with the problem. Zero can indicate a file-wide issue.
        offset: u64,
        /// Which format rule failed, such as an invalid length or checksum.
        reason: &'static str,
    },
    /// An input, file or projected change exceeded a resource budget.
    Limit {
        /// Name of the resource, including the unit when measured in bytes.
        resource: &'static str,
        /// Maximum value allowed for this operation.
        limit: u64,
        /// Observed or projected total, including the portion within the limit.
        actual: u64,
    },
    /// A conflicting lock was still held when the configured wait expired.
    LockTimeout {
        /// Database whose lock could not be acquired.
        path: PathBuf,
        /// Configured wait budget. A zero duration requests a single immediate attempt.
        timeout: Duration,
    },
    /// A write was attempted through a read-only handle.
    ReadOnly,
    /// Creating this destination would overwrite an existing file.
    AlreadyExists(PathBuf),
    /// The required database was absent at this path.
    Missing(PathBuf),
    /// An option or argument was invalid. The message describes which constraint failed.
    InvalidConfig(&'static str),
    /// [`Database::get_bytes`] found text that does not use the expected tagged lowercase
    /// hex format.
    InvalidBinary,
    /// A typed read requested a different value kind than the one stored.
    TypeMismatch {
        /// Kind requested by the caller, such as text.
        expected: &'static str,
        /// Kind of the stored value, such as binary.
        actual: &'static str,
    },
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                operation,
                path,
                source,
            } => write!(f, "{operation} {}: {source}", path.display()),
            Self::Storage(e) => write!(f, "storage: {e}"),
            Self::Corrupt { offset, reason } => {
                write!(f, "corrupt database at byte {offset}: {reason}")
            }
            Self::Limit {
                resource,
                limit,
                actual,
            } => write!(f, "{resource} limit {limit} exceeded by {actual}"),
            Self::LockTimeout { path, timeout } => {
                write!(f, "lock timeout after {timeout:?}: {}", path.display())
            }
            Self::ReadOnly => write!(f, "database is read-only"),
            Self::AlreadyExists(p) => write!(f, "destination exists: {}", p.display()),
            Self::Missing(p) => write!(f, "database missing: {}", p.display()),
            Self::InvalidConfig(s) => write!(f, "invalid configuration: {s}"),
            Self::InvalidBinary => write!(f, "value is not canonical Injekt hex-encoded binary"),
            Self::TypeMismatch { expected, actual } => {
                write!(f, "expected {expected}, found {actual}")
            }
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Storage(e) => Some(e),
            _ => None,
        }
    }
}
impl From<TErrors> for Error {
    fn from(e: TErrors) -> Self {
        Self::Storage(e)
    }
}
fn ioerr(op: &'static str, path: &Path, source: io::Error) -> Error {
    Error::Io {
        operation: op,
        path: path.to_owned(),
        source,
    }
}
fn limit(resource: &'static str, actual: u64, max: u64) -> Result<()> {
    if actual > max {
        Err(Error::Limit {
            resource,
            limit: max,
            actual,
        })
    } else {
        Ok(())
    }
}
fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b)
        .ok_or(Error::InvalidConfig("size overflow"))
}

/// Limits bound encoded bytes, record counts and decoded payload, not process RSS.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Maximum file size in bytes, including metadata and stored history.
    pub max_file_bytes: u64,
    /// UTF-8 bytes allowed in one key. Use `key.len()` to check a string.
    pub max_key_bytes: u64,
    /// Bytes allowed in one stored value. INJ2 counts the encoded text for binary helpers.
    pub max_value_bytes: u64,
    /// Maximum live rows, including duplicates in engines that preserve them.
    pub max_entries: u64,
    /// Maximum stored records, including edits that have since been superseded.
    pub max_records: u64,
    /// Maximum number of input operations in a checked batch.
    pub max_batch_edits: u64,
    /// Combined bytes of live keys and values before record headers or allocation overhead.
    pub max_live_bytes: u64,
    /// Budget for key bytes in the index. An INJ2 scan also counts keys in earlier records.
    pub max_index_key_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 256 * 1024 * 1024,
            max_key_bytes: 1024 * 1024,
            max_value_bytes: 16 * 1024 * 1024,
            max_entries: 1_000_000,
            max_records: 2_000_000,
            max_batch_edits: 1_000_000,
            max_live_bytes: 256 * 1024 * 1024,
            max_index_key_bytes: 64 * 1024 * 1024,
        }
    }
}
impl Limits {
    /// Check that the configured bounds are consistent and fit the file format.
    pub fn validate(&self) -> Result<()> {
        if self.max_file_bytes < storage::SNAPSHOT_HEADER as u64
            || self.max_file_bytes > usize::MAX as u64
            || self.max_key_bytes >= u32::MAX as u64 - 2
            || self.max_value_bytes >= u32::MAX as u64 - 2
            || self.max_entries > self.max_records
        {
            return Err(Error::InvalidConfig(
                "inconsistent or unrepresentable limits",
            ));
        }
        Ok(())
    }
    fn fields(&self, k: &str, v: &str) -> Result<()> {
        limit("key bytes", k.len() as u64, self.max_key_bytes)?;
        limit("value bytes", v.len() as u64, self.max_value_bytes)
    }
    fn projected(&self, count: u64, live: u64, keys: u64, row_overhead: u64) -> Result<u64> {
        // A snapshot needs room for every live byte, a per-row prefix and one file header.
        // Check the arithmetic before allocating or writing anything.
        limit("entries", count, self.max_entries)?;
        limit("records", count, self.max_records)?;
        limit("live bytes", live, self.max_live_bytes)?;
        limit("index key bytes", keys, self.max_index_key_bytes)?;
        let size = add(
            add(
                live,
                count
                    .checked_mul(row_overhead)
                    .ok_or(Error::InvalidConfig("size overflow"))?,
            )?,
            storage::SNAPSHOT_HEADER as u64,
        )?;
        limit("file bytes", size, self.max_file_bytes)?;
        Ok(size)
    }
    fn rows(&self, rows: &[(String, String)]) -> Result<u64> {
        limit("entries", rows.len() as u64, self.max_entries)?;
        limit("records", rows.len() as u64, self.max_records)?;
        let (mut bytes, mut keys) = (0, 0);
        for (k, v) in rows {
            self.fields(k, v)?;
            keys = add(keys, k.len() as u64)?;
            bytes = add(bytes, add(k.len() as u64, v.len() as u64)?)?;
        }
        self.projected(rows.len() as u64, bytes, keys, String::ROW_OVERHEAD)
    }
}
/// Settings for [`Database`], [`TypedDatabase`] and [`JournalDatabase`].
///
/// Defaults allow writing and use a five-second lock timeout. Use [`Options::read_only`] to
/// inspect an existing file, or [`PagedOptions`] for INJ4.
#[derive(Clone, Debug)]
pub struct Options {
    /// Reject writes through this handle. The lock file still needs to be writable.
    pub read_only: bool,
    /// Let INJ2 and IJ31 create a missing database on writable opens. INJ3 uses
    /// [`TypedDatabase::create_new`] explicitly.
    pub create_if_missing: bool,
    /// Allow automatic checkpoints as the journal grows. A checkpoint folds old edits into
    /// a fresh snapshot. Hard limits can still trigger one when this is off.
    pub auto_checkpoint: bool,
    /// Journal growth threshold in bytes. IJ31 also waits for growth to reach the base
    /// size. The default threshold is 1 MiB.
    pub checkpoint_threshold: u64,
    /// Maximum wait for a file lock. `None` allows a blocking wait.
    pub lock_timeout: Option<Duration>,
    /// Resource budgets applied when reading and writing this database.
    pub limits: Limits,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            read_only: false,
            create_if_missing: true,
            auto_checkpoint: true,
            checkpoint_threshold: 1024 * 1024,
            lock_timeout: Some(Duration::from_secs(5)),
            limits: Limits::default(),
        }
    }
}
impl Options {
    /// Check the limits and checkpoint policy without touching the filesystem.
    pub fn validate(&self) -> Result<()> {
        self.limits.validate()?;
        if self.auto_checkpoint && self.checkpoint_threshold == 0 {
            return Err(Error::InvalidConfig(
                "checkpoint threshold must be positive",
            ));
        }
        Ok(())
    }
}
/// Collect options for one path before opening the file. Chain settings from left to right,
/// then call [`Self::open`] for text or [`Self::open_typed`] for an INJ3 snapshot.
///
/// ```rust
/// use injekt2::database::Database;
/// use std::time::Duration;
/// let plan = Database::builder("notes.dat")
///     .read_only(true)
///     .lock_timeout(Duration::from_millis(250));
/// assert!(plan.configuration().read_only);
/// ```
#[derive(Clone, Debug)]
pub struct Builder {
    path: PathBuf,
    options: Options,
}
impl Builder {
    /// Require an existing database and reject writes when `value` is `true`.
    pub fn read_only(mut self, value: bool) -> Self {
        self.options.read_only = value;
        self
    }
    /// Choose whether a writable text open may create a missing file.
    pub fn create_if_missing(mut self, value: bool) -> Self {
        self.options.create_if_missing = value;
        self
    }
    /// Enable or disable threshold-based checkpoints on single text edits.
    pub fn auto_checkpoint(mut self, value: bool) -> Self {
        self.options.auto_checkpoint = value;
        self
    }
    /// Request a checkpoint once the INJ2 journal reaches `bytes`. Use a positive value
    /// with automatic checkpoints.
    pub fn checkpoint_threshold(mut self, bytes: u64) -> Self {
        self.options.checkpoint_threshold = bytes;
        self
    }
    /// Set the lock wait budget. `Duration::ZERO` fails immediately on contention.
    pub fn lock_timeout(mut self, timeout: Duration) -> Self {
        self.options.lock_timeout = Some(timeout);
        self
    }
    /// Wait without a timeout for the file lock. Avoid reentering the database from a
    /// locked callback.
    pub fn blocking_lock(mut self) -> Self {
        self.options.lock_timeout = None;
        self
    }
    /// Replace only the resource budgets. Other settings stay as configured.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.options.limits = limits;
        self
    }
    /// Replace all options, including any settings made earlier in the chain.
    pub fn options(mut self, options: Options) -> Self {
        self.options = options;
        self
    }
    /// Validate the settings and open a text database. See [`Database::open_with`] for
    /// errors.
    pub fn open(self) -> Result<Database> {
        Database::open_with(self.path, self.options)
    }
}
/// Text storage format detected by an INJ2 scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// An INJ2 snapshot with checksums and optional appended edits.
    Native,
    /// An older text file without the native snapshot header.
    Legacy,
}
/// State of the bytes checked by [`Database::inspect`]. A corrupt complete record returns
/// an error instead of a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Integrity {
    /// Every byte belongs to a valid snapshot or record.
    Clean,
    /// The file ends partway through a record. The valid prefix can still be read.
    RecoverableTail,
}
/// Counts and byte sizes from a full scan of a text database.
///
/// `entry_count` answers how many rows you can read now. `records` also includes history,
/// so it can grow after repeated edits to a single key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statistics {
    /// Which text format the scanner recognized.
    pub format: Format,
    /// Whether the scanner reached the end of the file cleanly.
    pub integrity: Integrity,
    /// Live rows, counting repeated keys separately.
    pub entry_count: u64,
    /// Unique keys among those rows.
    pub distinct_keys: u64,
    /// Complete records processed, including superseded writes and deletions.
    pub records: u64,
    /// Total file length including any incomplete final record.
    pub file_bytes: u64,
    /// Size of the native base snapshot and header, or zero for legacy data.
    pub snapshot_bytes: u64,
    /// Valid bytes after the base snapshot. Includes all valid bytes for legacy data.
    pub journal_bytes: u64,
    /// Length of the readable prefix, including the base snapshot.
    pub valid_bytes: u64,
    /// Bytes past the last valid record that [`Database::recover_tail`] can trim.
    pub recoverable_tail_bytes: u64,
    /// Combined UTF-8 length of live keys and values, excluding format overhead.
    pub live_payload_bytes: u64,
}
/// Batch edits are applied in order to one atomic snapshot. Insert skips
/// duplicates, Put replaces the first match, Remove deletes all matches.
#[derive(Clone, Debug)]
pub enum BatchEdit {
    /// Append the pair only if its key is absent.
    Insert(String, String),
    /// Replace the first match in place or append a new row.
    Put(String, String),
    /// Delete every occurrence of the supplied key.
    Remove(String),
    /// Remove all rows at this point in the batch. Later edits may add new rows.
    Clear,
}
/// An INJ2 text database that keeps rows in insertion order.
///
/// [`Self::get`] reads the first match. [`Self::get_all`] keeps duplicates. A single edit
/// usually appends a journal record. A batch writes one snapshot containing the resulting
/// rows.
///
/// Try inserting the same key twice and then explicitly updating it.
///
/// ```rust
/// use injekt2::database::{Database, Result};
/// # fn main() -> Result<()> {
/// # let dir = std::env::temp_dir().join(format!("injekt2-settings.dat-{}", std::process::id()));
/// # std::fs::create_dir(&dir).unwrap();
/// let path = "settings.dat";
/// # let path = dir.join(path);
/// let db = Database::open(&path)?;
/// assert!(db.insert("theme", "dark")?);
/// assert!(!db.insert("theme", "light")?); // Already present.
/// assert!(db.put("theme", "light")?);
/// assert!(!db.put("theme", "light")?); // Already identical.
/// assert_eq!(db.get("theme")?.as_deref(), Some("light"));
/// # std::fs::remove_file(&path).unwrap();
/// # std::fs::remove_file(dir.join("settings.dat.injekt-lock")).unwrap();
/// # std::fs::remove_dir(dir).unwrap();
/// # Ok(()) }
/// ```
#[derive(Clone, Debug)]
pub struct Database {
    cache: cache::Cache<scan::Indexed>,
    path: PathBuf,
    options: Options,
}
fn canonical(path: &Path) -> Result<PathBuf> {
    let p = reliability::canonical_database(path).map_err(|e| ioerr("resolve path", path, e))?;
    if p.to_string_lossy()
        .to_ascii_lowercase()
        .ends_with(".injekt-lock")
    {
        return Err(Error::InvalidConfig("reserved lock sidecar path"));
    }
    Ok(p)
}
fn lock(path: &Path, exclusive: bool, timeout: Option<Duration>) -> Result<File> {
    // A checkpoint can replace the data file. A separate lock file keeps readers and
    // writers coordinating on the same object across that replacement.
    let side = reliability::sibling(path, ".injekt-lock");
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&side)
        .map_err(|e| ioerr("open lock", &side, e))?;
    if let Some(timeout) = timeout {
        let start = Instant::now();
        loop {
            match if exclusive {
                f.try_lock()
            } else {
                f.try_lock_shared()
            } {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    let elapsed = start.elapsed();
                    if elapsed >= timeout {
                        return Err(Error::LockTimeout {
                            path: path.to_owned(),
                            timeout,
                        });
                    }
                    std::thread::sleep(
                        Duration::from_millis(2).min(timeout.saturating_sub(elapsed)),
                    );
                }
                Err(TryLockError::Error(e)) => return Err(ioerr("lock", &side, e)),
            }
        }
    } else {
        (if exclusive { f.lock() } else { f.lock_shared() })
            .map_err(|e| ioerr("lock", &side, e))?;
    }
    Ok(f)
}
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.is_file() {
                return Err(Error::InvalidConfig("regular database files only"));
            }
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(ioerr("metadata", path, e)),
    }
}
fn publish_rows(
    path: &Path,
    rows: &[(String, String)],
    limits: &Limits,
    new_only: bool,
) -> Result<()> {
    publish_rows_format(path, rows, limits, new_only, false)
}
fn publish_rows_format(
    path: &Path,
    rows: &[(String, String)],
    limits: &Limits,
    new_only: bool,
    legacy: bool,
) -> Result<()> {
    limits.rows(rows)?;
    if new_only && exists(path)? {
        return Err(Error::AlreadyExists(path.to_owned()));
    }
    let temp = reliability::temporary(path);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| ioerr("create temporary snapshot", &temp, e))?;
    let result = (|| {
        let mut w = BufWriter::new(file);
        storage::write_snapshot_bounded(&mut w, rows, legacy)?;
        w.flush().map_err(|e| ioerr("flush snapshot", &temp, e))?;
        w.get_ref()
            .sync_all()
            .map_err(|e| ioerr("sync snapshot", &temp, e))?;
        drop(w);
        // All cooperating processes honor the destination lock. A hard link
        // gives create-new publication even if another program creates the path.
        if new_only {
            fs::hard_link(&temp, path).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Error::AlreadyExists(path.to_owned())
                } else {
                    ioerr("publish new snapshot", path, e)
                }
            })?;
            #[cfg(unix)]
            reliability::sync_parent(path)
                .map_err(|e| ioerr("sync parent after publication", path, e))?;
            let _ = fs::remove_file(&temp);
        } else {
            reliability::publish(&temp, path).map_err(|e| ioerr("publish snapshot", path, e))?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}
impl Database {
    /// Start configuring a text database at `path`. This step performs no file I/O.
    pub fn builder(path: impl AsRef<Path>) -> Builder {
        Builder::new(path)
    }
    /// Open or create a text database using [`Options::default`]. The parent directory must
    /// exist. See [`Self::open_with`] for errors.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::builder(path).open()
    }
    /// Resolve `path`, check `options` and build an index of the text records.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Missing`] if the database is absent and creation is disabled.
    /// Opening can also fail on invalid limits, malformed data, lock contention or I/O
    /// errors. Read-only access still uses a writable lock file.
    pub fn open_with(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let path = canonical(path.as_ref())?;
        let db = Self {
            path,
            options,
            cache: Default::default(),
        };
        let _guard = db.guard(!db.options.read_only && db.options.create_if_missing)?;
        if !exists(&db.path)? {
            if db.options.read_only || !db.options.create_if_missing {
                return Err(Error::Missing(db.path.clone()));
            }
            publish_rows(&db.path, &[], &db.options.limits, true)?;
        }
        db.indexed()?;
        Ok(db)
    }
    /// Borrow the resolved database path used for future operations.
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Borrow the settings used to open this handle.
    pub fn options(&self) -> &Options {
        &self.options
    }
    fn guard(&self, write: bool) -> Result<File> {
        if write && self.options.read_only {
            return Err(Error::ReadOnly);
        }
        lock(&self.path, write, self.options.lock_timeout)
    }
    fn scan(&self) -> Result<scan::Scan> {
        scan::Scan::open(&self.path, &self.options.limits)
    }
    /// Discard the shared read index. The next lookup repeats validation.
    pub fn clear_cache(&self) {
        self.cache.clear()
    }
    fn indexed(&self) -> Result<scan::Scan> {
        scan::Scan::indexed(&self.path, &self.options.limits, &self.cache)
    }
    /// Always perform a full integrity scan.
    pub fn inspect(&self) -> Result<Statistics> {
        let _g = self.guard(false)?;
        self.clear_cache();
        Ok(self.scan()?.stats)
    }
    /// Alias for [`Self::inspect`]. This scans the entire file even if a cached index
    /// exists.
    pub fn statistics(&self) -> Result<Statistics> {
        self.inspect()
    }
    /// Count live rows, including duplicate keys. For the unique count, see
    /// [`Statistics::distinct_keys`].
    pub fn len(&self) -> Result<u64> {
        let _g = self.guard(false)?;
        Ok(self.indexed()?.stats.entry_count)
    }
    /// Check whether there are any live rows. Deleted records can still occupy space.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    /// Read the first matching text value as an owned string. `Ok(None)` means no match. An
    /// empty string is still a value. Use [`Self::get_all`] for every match.
    pub fn get(&self, key: &str) -> Result<Option<String>> {
        let _g = self.guard(false)?;
        let mut s = self.indexed()?;
        s.get(key)
    }
    /// Check for an exact key in the index without retrieving its value.
    pub fn contains_key(&self, key: &str) -> Result<bool> {
        let _g = self.guard(false)?;
        Ok(self.indexed()?.contains(key))
    }
    /// Visits live entries in insertion order, including duplicate keys.
    /// Validates the entire file first, then retrieves one value at a time.
    /// Holds a shared lock through the callback; do not reenter this database.
    pub fn for_each(&self, mut visitor: impl FnMut(&str, &str) -> Result<()>) -> Result<()> {
        let _g = self.guard(false)?;
        self.scan()?.visit(|k, v| visitor(k, v))
    }
    /// Load all live pairs into memory in insertion order. For one value at a time, use
    /// [`Self::for_each`].
    pub fn entries(&self) -> Result<Rows> {
        let _g = self.guard(false)?;
        self.scan()?.collect()
    }
    /// Collect rows whose keys start with `prefix` in insertion order. An empty prefix
    /// matches every row.
    pub fn prefix(&self, prefix: &str) -> Result<Rows> {
        let _g = self.guard(false)?;
        self.indexed()?.select(prefix, |k| k.starts_with(prefix))
    }
    /// Collect rows with `start <= key < end` in insertion order. Reversed bounds return
    /// [`Error::InvalidConfig`].
    pub fn range(&self, start: &str, end: &str) -> Result<Rows> {
        if start > end {
            return Err(Error::InvalidConfig("range start exceeds end"));
        }
        let _g = self.guard(false)?;
        self.indexed()?.select(start, |k| k < end)
    }
    /// Add a pair only if the key is absent. `Ok(true)` means inserted. `Ok(false)` leaves
    /// the existing value untouched. Use [`Self::put`] to replace it.
    pub fn insert(&self, key: impl Into<String>, value: impl Into<String>) -> Result<bool> {
        self.single(BatchEdit::Insert(key.into(), value.into()))
    }
    /// Replace the first matching value or append a new pair. Returns `true` if the
    /// contents changed and `false` if the first value already matched.
    ///
    /// # Errors
    ///
    /// Writes can fail on read-only handles, validation or limit failures, lock timeouts
    /// and I/O errors. If a sync fails, verify the stored value before retrying.
    pub fn put(&self, key: impl Into<String>, value: impl Into<String>) -> Result<bool> {
        self.single(BatchEdit::Put(key.into(), value.into()))
    }
    /// Delete all rows with this key. Returns `true` if at least one row was removed and
    /// `false` if the key was absent.
    pub fn remove(&self, key: impl Into<String>) -> Result<bool> {
        self.single(BatchEdit::Remove(key.into()))
    }
    /// Replace the data with an empty snapshot, keeping the database file. This removes
    /// every live row.
    pub fn clear(&self) -> Result<()> {
        self.batch([BatchEdit::Clear])
    }
    fn single(&self, edit: BatchEdit) -> Result<bool> {
        let _g = self.guard(true)?;
        let mut s = self.scan()?;
        let stats = s.stats.clone();
        let history_keys = s.key_bytes();
        validate_edit(&edit, &self.options.limits)?;
        let key = match &edit {
            BatchEdit::Insert(k, _) | BatchEdit::Put(k, _) | BatchEdit::Remove(k) => k,
            BatchEdit::Clear => unreachable!(),
        };
        // Put changes only the first duplicate. Remove deletes them all. Keep both sizes so
        // we can check the projected live data without loading every value.
        let (matches, first_value, all_values) = s.matching_sizes(key);
        let key_len = key.len() as u64;
        let mut entries = stats.entry_count;
        let mut live = stats.live_payload_bytes;
        let mut live_keys = s.live_key_bytes();
        match &edit {
            BatchEdit::Insert(_, v) | BatchEdit::Put(_, v) => {
                if matches == 0 {
                    entries = add(entries, 1)?;
                    live_keys = add(live_keys, key_len)?;
                    live = add(live, add(key_len, v.len() as u64)?)?;
                } else if matches!(&edit, BatchEdit::Insert(..)) {
                    return Ok(false);
                } else {
                    if s.get(key)?.as_deref() == Some(v.as_str()) {
                        return Ok(false);
                    }
                    live = add(live - first_value, v.len() as u64)?;
                }
            }
            BatchEdit::Remove(_) => {
                if matches == 0 {
                    return Ok(false);
                }
                entries -= matches;
                let keys = matches * key_len;
                live_keys -= keys;
                live -= keys + all_values;
            }
            BatchEdit::Clear => unreachable!(),
        }
        self.options
            .limits
            .projected(entries, live, live_keys, String::ROW_OVERHEAD)?;
        let change = match &edit {
            BatchEdit::Insert(k, v) => storage::Change::Insert(k, v),
            BatchEdit::Put(k, v) => storage::Change::Upsert(k, v),
            BatchEdit::Remove(k) => storage::Change::Delete(k),
            BatchEdit::Clear => unreachable!(),
        };
        let bytes = change.encode()?;
        let new_len = add(stats.valid_bytes, bytes.len() as u64)?;
        let new_key_len = match &edit {
            BatchEdit::Insert(k, _) | BatchEdit::Put(k, _) | BatchEdit::Remove(k) => k.len() as u64,
            BatchEdit::Clear => 0,
        };
        // A small edit can fit in the live data budget but overflow the journal. Rebuild
        // the snapshot in that case so old history stops counting against the limit.
        let needs_compact = stats.format == Format::Legacy
            || new_len > self.options.limits.max_file_bytes
            || stats.records >= self.options.limits.max_records
            || add(history_keys, new_key_len)? > self.options.limits.max_index_key_bytes
            || (self.options.auto_checkpoint
                && new_len.saturating_sub(stats.snapshot_bytes)
                    >= self.options.checkpoint_threshold);
        if needs_compact {
            let mut rows = s.collect()?;
            drop(s);
            apply(&mut rows, &edit);
            publish_rows(&self.path, &rows, &self.options.limits, false)?;
        } else {
            drop(s);
            let mut f = OpenOptions::new()
                .write(true)
                .open(&self.path)
                .map_err(|e| ioerr("open journal", &self.path, e))?;
            if stats.recoverable_tail_bytes > 0 {
                // Resume at the last complete record. Appending past an unfinished record
                // would hide the next valid edit from the reader.
                f.set_len(stats.valid_bytes)
                    .map_err(|e| ioerr("truncate torn tail", &self.path, e))?;
            }
            f.seek(SeekFrom::Start(stats.valid_bytes))
                .map_err(|e| ioerr("seek journal", &self.path, e))?;
            if let Err(e) = f.write_all(&bytes).and_then(|_| f.sync_all()) {
                let _ = f.set_len(stats.valid_bytes).and_then(|_| f.sync_all());
                return Err(ioerr("append and sync journal", &self.path, e));
            }
        }
        Ok(true)
    }
    /// Apply all edits to a single atomic snapshot. Returns no partial changes
    /// on validation failure. Caller-supplied iterator runs under exclusive lock.
    /// Do not call the same database inside the iterator. A later edit sees the result of
    /// earlier edits in the batch.
    pub fn batch(&self, edits: impl IntoIterator<Item = BatchEdit>) -> Result<()> {
        let _g = self.guard(true)?;
        let mut s = self.scan()?;
        let rows = s.collect()?;
        drop(s);
        let mut state = BatchState::new(rows);
        for (i, edit) in edits.into_iter().enumerate() {
            limit(
                "batch edits",
                i as u64 + 1,
                self.options.limits.max_batch_edits,
            )?;
            validate_edit(&edit, &self.options.limits)?;
            state.apply(edit, &self.options.limits)?;
        }
        publish_rows(&self.path, &state.finish(), &self.options.limits, false)
    }
    /// Create a new database atomically, without overwriting an existing path.
    pub fn create_new(
        path: impl AsRef<Path>,
        options: Options,
        rows: &[(String, String)],
    ) -> Result<Self> {
        options.validate()?;
        if options.read_only {
            return Err(Error::ReadOnly);
        }
        let path = canonical(path.as_ref())?;
        let db = Self {
            path,
            options,
            cache: Default::default(),
        };
        let _g = db.guard(true)?;
        publish_rows(&db.path, rows, &db.options.limits, true)?;
        Ok(db)
    }
    /// Edit a fully validated committed snapshot under the configured exclusive lock.
    /// The callback must not reenter this database. A callback error or limit
    /// violation prevents publication. All writes use the existing atomic format.
    /// This callback is trusted Rust code; limits constrain the committed result,
    /// not arbitrary allocations performed inside the callback.
    ///
    /// The callback receives a private vector of rows. Return `Ok(value)` to publish your
    /// edits and receive `value` back. Return `Err(error)` to abandon them.
    ///
    /// ```rust
    /// use injekt2::database::{Database, Result};
    /// # fn main() -> Result<()> {
    /// # let dir = std::env::temp_dir().join(format!("injekt2-transaction.dat-{}", std::process::id()));
    /// # std::fs::create_dir(&dir).unwrap();
    /// let path = "transaction.dat";
    /// # let path = dir.join(path);
    /// let db = Database::open(&path)?;
    /// let count = db.transaction(|rows| {
    ///     rows.push(("shopping".into(), "tea".into()));
    ///     rows.push(("shopping".into(), "milk".into()));
    ///     Ok(rows.len())
    /// })?;
    /// assert_eq!(count, 2);
    /// assert_eq!(db.get_all("shopping")?, ["tea", "milk"]);
    /// # std::fs::remove_file(&path).unwrap();
    /// # std::fs::remove_file(dir.join("transaction.dat.injekt-lock")).unwrap();
    /// # std::fs::remove_dir(dir).unwrap();
    /// # Ok(()) }
    /// ```
    pub fn transaction<T>(&self, edit: impl FnOnce(&mut Rows) -> Result<T>) -> Result<T> {
        self.edit_snapshot(|rows| edit(rows).map(Snapshot::Publish))
    }
    fn edit_snapshot<T>(&self, edit: impl FnOnce(&mut Rows) -> Result<Snapshot<T>>) -> Result<T> {
        let _g = self.guard(true)?;
        let mut scan = self.scan()?;
        let mut rows = scan.collect()?;
        drop(scan);
        match edit(&mut rows)? {
            Snapshot::Keep(value) => Ok(value),
            Snapshot::Publish(value) => {
                publish_rows(&self.path, &rows, &self.options.limits, false)?;
                Ok(value)
            }
        }
    }
    /// Rewrite all live rows as one synced INJ2 snapshot. This folds in journal edits and
    /// discards obsolete records. Requires write access.
    pub fn checkpoint(&self) -> Result<()> {
        // Even with no edits, batch() writes a fresh snapshot of the live rows.
        self.batch(std::iter::empty())
    }
    /// Recover only an incomplete trailing record, after full validation.
    /// Complete corruption is never silently repaired.
    pub fn recover_tail(&self) -> Result<u64> {
        let _g = self.guard(true)?;
        let s = self.scan()?;
        let stats = s.stats.clone();
        drop(s);
        if stats.recoverable_tail_bytes > 0 {
            let f = OpenOptions::new()
                .write(true)
                .open(&self.path)
                .map_err(|e| ioerr("open for recovery", &self.path, e))?;
            f.set_len(stats.valid_bytes)
                .and_then(|_| f.sync_all())
                .map_err(|e| ioerr("recover tail", &self.path, e))?;
        }
        Ok(stats.recoverable_tail_bytes)
    }
    /// Creates a consistent compacted native backup without overwriting.
    pub fn backup(&self, destination: impl AsRef<Path>) -> Result<()> {
        let rows = self.entries()?;
        let dest = canonical(destination.as_ref())?;
        let _g = lock(&dest, true, self.options.lock_timeout)?;
        publish_rows(&dest, &rows, &self.options.limits, true)
    }
    /// Export a validated logical snapshot in the original legacy text format.
    pub fn export_legacy(&self, destination: impl AsRef<Path>) -> Result<()> {
        let rows = self.entries()?;
        let dest = canonical(destination.as_ref())?;
        let _g = lock(&dest, true, self.options.lock_timeout)?;
        publish_rows_format(&dest, &rows, &self.options.limits, true, true)
    }
    /// Restore a validated backup into a new destination, never overwrite.
    pub fn restore(
        backup: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        options: Options,
    ) -> Result<Self> {
        options.validate()?;
        if options.read_only {
            return Err(Error::ReadOnly);
        }
        let mut source_options = options.clone();
        source_options.read_only = true;
        source_options.create_if_missing = false;
        let source = Self::open_with(backup, source_options)?;
        source.backup(destination.as_ref())?;
        Self::open_with(destination, options)
    }
    /// Explicit binary encoding in the existing UTF-8 value format.
    /// Text APIs see the encoded value; no automatic interpretation of text.
    pub fn put_bytes(&self, key: impl Into<String>, bytes: &[u8]) -> Result<bool> {
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let n = (bytes.len() as u64)
            .checked_mul(2)
            .and_then(|n| n.checked_add(BINARY_TAG.len() as u64))
            .ok_or(Error::InvalidConfig("binary length overflow"))?;
        limit("value bytes", n, self.options.limits.max_value_bytes)?;
        let mut value = String::with_capacity(n as usize);
        value.push_str(BINARY_TAG);
        const HEX: &[u8] = b"0123456789abcdef";
        for &b in bytes {
            value.push(HEX[(b >> 4) as usize] as char);
            value.push(HEX[(b & 15) as usize] as char);
        }
        self.put(key, value)
    }
    /// Read the first value written with [`Self::put_bytes`]. A missing key gives
    /// `Ok(None)`. Ordinary text or malformed hex gives [`Error::InvalidBinary`].
    pub fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        // transpose turns an optional decode result into a fallible optional value. A
        // missing key stays absent while a decoding error reaches the caller.
        self.get(key)?.map(|v| decode_binary(&v)).transpose()
    }
}
const BINARY_TAG: &str = "injekt:hex:v1:";
fn decode_binary(s: &str) -> Result<Vec<u8>> {
    let s = s
        .strip_prefix(BINARY_TAG)
        .ok_or(Error::InvalidBinary)?
        .as_bytes();
    if s.len() % 2 != 0 {
        return Err(Error::InvalidBinary);
    }
    fn nib(b: u8) -> Result<u8> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            _ => Err(Error::InvalidBinary),
        }
    }
    s.chunks_exact(2)
        .map(|b| Ok(nib(b[0])? << 4 | nib(b[1])?))
        .collect()
}
fn apply(rows: &mut Rows, edit: &BatchEdit) -> bool {
    match edit {
        BatchEdit::Insert(k, v) => {
            if rows.iter().any(|p| p.0 == *k) {
                false
            } else {
                rows.push((k.clone(), v.clone()));
                true
            }
        }
        BatchEdit::Put(k, v) => {
            if let Some(p) = rows.iter_mut().find(|p| p.0 == *k) {
                if p.1 == *v {
                    return false;
                }
                p.1 = v.clone();
            } else {
                rows.push((k.clone(), v.clone()));
            }
            true
        }
        BatchEdit::Remove(k) => {
            let n = rows.len();
            rows.retain(|p| p.0 != *k);
            rows.len() != n
        }
        BatchEdit::Clear => {
            let changed = !rows.is_empty();
            rows.clear();
            changed
        }
    }
}

fn validate_edit(edit: &BatchEdit, l: &Limits) -> Result<()> {
    match edit {
        BatchEdit::Insert(k, v) | BatchEdit::Put(k, v) => l.fields(k, v),
        BatchEdit::Remove(k) => limit("key bytes", k.len() as u64, l.max_key_bytes),
        BatchEdit::Clear => Ok(()),
    }
}

/// Both snapshot formats use the same ordered batch index. INJ3 adds a type tag.
trait Payload {
    const ROW_OVERHEAD: u64;
    fn byte_len(&self) -> usize;
}
impl Payload for String {
    const ROW_OVERHEAD: u64 = 8;
    fn byte_len(&self) -> usize {
        self.len()
    }
}
// Each key points to positions in the ordered row vector. Multiple positions preserve
// duplicates without making every lookup scan the entire vector.
struct BatchState<V> {
    rows: Vec<Option<(String, V)>>,
    keys: std::collections::HashMap<String, Vec<usize>>,
    count: u64,
    live: u64,
    key_bytes: u64,
}
impl<V: Payload> BatchState<V> {
    fn new(rows: Vec<(String, V)>) -> Self {
        let mut s = Self {
            rows: vec![],
            keys: Default::default(),
            count: 0,
            live: 0,
            key_bytes: 0,
        };
        for (k, v) in rows {
            s.insert(k, v);
        }
        s
    }
    fn insert(&mut self, k: String, v: V) {
        self.count += 1;
        self.live += k.len() as u64 + v.byte_len() as u64;
        self.key_bytes += k.len() as u64;
        self.keys
            .entry(k.clone())
            .or_default()
            .push(self.rows.len());
        self.rows.push(Some((k, v)));
    }
    fn set(&mut self, k: String, v: V, replace: bool) {
        if let Some(ids) = self.keys.get(&k) {
            if replace {
                let row = self.rows[ids[0]].as_mut().unwrap();
                self.live = self.live - row.1.byte_len() as u64 + v.byte_len() as u64;
                row.1 = v;
            }
        } else {
            self.insert(k, v);
        }
    }
    fn remove(&mut self, key: &str) {
        if let Some(ids) = self.keys.remove(key) {
            for i in ids {
                // Leave a hole instead of shifting later rows and invalidating their
                // positions.
                let (k, v) = self.rows[i].take().unwrap();
                self.count -= 1;
                self.live -= k.len() as u64 + v.byte_len() as u64;
                self.key_bytes -= k.len() as u64;
            }
        }
    }
    fn check(&mut self, l: &Limits) -> Result<()> {
        l.projected(self.count, self.live, self.key_bytes, V::ROW_OVERHEAD)?;
        // When holes dominate, compact once and rebuild the positions together. The extra
        // allowance avoids frequent rebuilds for small batches.
        if self.rows.len() as u64 > self.count.saturating_mul(2).saturating_add(1024) {
            let rows = std::mem::take(&mut self.rows)
                .into_iter()
                .flatten()
                .collect();
            *self = Self::new(rows);
        }
        Ok(())
    }
    fn finish(self) -> Vec<(String, V)> {
        self.rows.into_iter().flatten().collect()
    }
}

impl BatchState<String> {
    fn apply(&mut self, edit: BatchEdit, limits: &Limits) -> Result<()> {
        match edit {
            BatchEdit::Insert(k, v) => self.set(k, v, false),
            BatchEdit::Put(k, v) => self.set(k, v, true),
            BatchEdit::Remove(k) => self.remove(&k),
            BatchEdit::Clear => *self = Self::new(Vec::new()),
        }
        self.check(limits)
    }
}

//! IJ31 is an explicit successor to typed snapshots. Keys are unique.
//! A transaction is a length-protected CRC frame. No edit is visible until
//! the entire frame and its footer validate under the database lock.
use super::*;
use std::{
    collections::BTreeMap,
    hash::{BuildHasher, RandomState},
    io::{BufReader, Read},
    sync::{Arc, Mutex},
};

const HEADER: u64 = 48;
const FRAME: u64 = 28;
const MAGIC: &[u8; 4] = b"IJ31";
const START: &[u8; 4] = b"TX01";
const END: &[u8; 4] = b"END1";

/// An ordered edit in an atomic typed journal batch. Last edit per key wins.
#[derive(Debug, Clone)]
pub enum JournalEdit {
    /// Insert or replace a typed value. A later edit to this key can override it.
    Put(String, Value),
    /// Remove this key if present. Later edits can put it back.
    Remove(String),
}
type Changes = BTreeMap<String, Option<Value>>;
/// Where to find one live value. Keeping offsets lets the index skip storing whole values
/// in memory.
#[derive(Debug, Clone, Copy)]
struct Location {
    offset: u64,
    n: u32,
    kind: u8,
    crc: u32,
}
#[derive(Debug, Default)]
struct State {
    rows: BTreeMap<String, Location>,
    end: u64,
    base: u64,
    records: u64,
    live: u64,
    keys: u64,
}
impl State {
    fn cost(&self) -> u64 {
        self.keys
            .saturating_add((self.rows.len() as u64).saturating_mul(128))
    }

    fn install(&mut self, key: String, value: Option<Location>) {
        let k = key.len() as u64;
        // Subtract the old entry first. A replacement changes the live byte count, and a
        // removal stops here without installing a new location.
        if let Some(old) = self.rows.remove(&key) {
            self.keys -= k;
            self.live -= k + old.n as u64;
        }
        if let Some(loc) = value {
            self.keys += k;
            self.live += k + loc.n as u64;
            self.rows.insert(key, loc);
        }
    }
    fn check(&self, l: &Limits) -> Result<()> {
        l.projected(self.rows.len() as u64, self.live, self.keys, 9)?;
        limit("records", self.records, l.max_records)
    }
    fn projected(&self, delta: &Changes, l: &Limits) -> Result<u64> {
        let (mut count, mut live, mut keys) = (self.rows.len() as u64, self.live, self.keys);
        for (k, v) in delta {
            let n = k.len() as u64;
            if let Some(old) = self.rows.get(k) {
                count -= 1;
                keys -= n;
                live -= n + old.n as u64;
            }
            if let Some(v) = v {
                count += 1;
                keys = add(keys, n)?;
                live = add(live, add(n, v.byte_len() as u64)?)?;
            }
        }
        let size = add(FRAME, l.projected(count, live, keys, 9)?)?;
        limit("file bytes", size, l.max_file_bytes)?;
        Ok(size)
    }
}

fn bad(offset: u64, reason: &'static str) -> Error {
    Error::Corrupt { offset, reason }
}
fn word(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}
fn long(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}
fn header(base: u64) -> [u8; 48] {
    let mut h = [0; 48];
    let seed = RandomState::new();
    h[..4].copy_from_slice(&storage::SNAPSHOT.to_le_bytes());
    h[4..8].copy_from_slice(MAGIC);
    h[8..16].copy_from_slice(&seed.hash_one(0u8).to_le_bytes());
    h[16..24].copy_from_slice(&seed.hash_one(1u8).to_le_bytes());
    h[24..32].copy_from_slice(&base.to_le_bytes());
    h[32..40].copy_from_slice(&(!base).to_le_bytes());
    let crc = storage::checksum(&h[..44]);
    h[44..].copy_from_slice(&crc.to_le_bytes());
    h
}
/// Reconstruct the live index from the base and complete frames. `state.end` always points
/// just past the last validated frame. A short final append leaves it unchanged.
fn replay(f: &mut File, path: &Path, len: u64, l: &Limits) -> Result<State> {
    limit("file bytes", len, l.max_file_bytes)?;
    if len < HEADER + FRAME {
        return Err(bad(0, "truncated IJ31 base"));
    }
    f.rewind().map_err(|e| ioerr("rewind journal", path, e))?;
    let mut r = BufReader::new(f);
    let mut read = |b: &mut [u8]| r.read_exact(b).map_err(|e| ioerr("read journal", path, e));
    let mut h = [0; 48];
    read(&mut h)?;
    let base = long(&h[24..]);
    if h[..4] != storage::SNAPSHOT.to_le_bytes()
        || &h[4..8] != MAGIC
        || long(&h[32..]) != !base
        || word(&h[44..]) != storage::checksum(&h[..44])
        || base > len
        || base < HEADER + FRAME
    {
        return Err(bad(0, "invalid IJ31 header"));
    }
    let mut state = State {
        base,
        end: HEADER,
        ..State::default()
    };
    while state.end < len {
        let start = state.end;
        let left = len - start;
        let mut prefix = [0; 20];
        let got = left.min(20) as usize;
        read(&mut prefix[..got])?;
        let m = got.min(4);
        if prefix[..m] != START[..m] {
            return Err(bad(start, "bad transaction marker"));
        }
        if got < 20 {
            if got > 12 && (12..got).any(|i| prefix[i] != !prefix[i - 8]) {
                return Err(bad(start, "damaged partial length"));
            }
            break;
        }
        let size = long(&prefix[4..]);
        // The length is stored twice, once with every bit flipped. A mismatch signals
        // damage before the reader trusts the size or allocates memory.
        if long(&prefix[12..]) != !size || size > u64::MAX - FRAME {
            return Err(bad(start, "bad transaction length"));
        }
        if start == HEADER && size + FRAME != base - HEADER {
            return Err(bad(start, "invalid base frame"));
        }
        // A plausible length beyond the end means the last append did not finish. Stop
        // before parsing any of its edits.
        if size + FRAME > left {
            break;
        }
        let mut pos = start + 20;
        let end = pos + size;
        let mut crc = u32::MAX;
        while pos < end {
            if end - pos < 9 {
                return Err(bad(pos, "short edit"));
            }
            let mut b = [0; 9];
            read(&mut b)?;
            let kind = b[0];
            let k = word(&b[1..]) as u64;
            let n = word(&b[5..]) as u64;
            if kind > 2 || (kind == 2 && n != 0) || k + n > end - pos - 9 {
                return Err(bad(pos, "invalid edit"));
            }
            limit("key bytes", k, l.max_key_bytes)?;
            limit("value bytes", n, l.max_value_bytes)?;
            state.records += 1;
            limit("records", state.records, l.max_records)?;
            let mut kb = vec![0; k as usize];
            let mut vb = vec![0; n as usize];
            read(&mut kb)?;
            read(&mut vb)?;
            for bytes in [b.as_slice(), &kb, &vb] {
                crc = storage::crc_update(crc, bytes)
            }
            let key = String::from_utf8(kb).map_err(|_| bad(pos, "invalid key"))?;
            if kind == 0 && std::str::from_utf8(&vb).is_err() {
                return Err(bad(pos, "invalid text"));
            }
            // Skip the nine-byte edit prefix and the key. This offset lets get() jump
            // directly to the first byte of the value.
            let loc = Location {
                offset: pos + 9 + k,
                n: n as u32,
                kind,
                crc: storage::checksum(&vb),
            };
            state.install(key, (kind != 2).then_some(loc));
            pos += 9 + k + n;
        }
        let mut footer = [0; 8];
        read(&mut footer)?;
        // Only the local replay state has seen these edits. A bad footer discards that
        // state by returning an error before the caller can cache it.
        if word(&footer) != !crc || &footer[4..] != END {
            return Err(bad(start, "invalid transaction footer"));
        }
        state.end = end + 8;
        state.check(l)?;
    }
    Ok(state)
}
fn read_value(f: &mut File, path: &Path, loc: Location) -> Result<Value> {
    let mut b = vec![0; loc.n as usize];
    f.seek(SeekFrom::Start(loc.offset))
        .and_then(|_| f.read_exact(&mut b))
        .map_err(|e| ioerr("read journal value", path, e))?;
    if storage::checksum(&b) != loc.crc {
        return Err(bad(loc.offset, "value checksum"));
    }
    if loc.kind == 0 {
        Ok(Value::Text(
            String::from_utf8(b).map_err(|_| bad(loc.offset, "invalid text"))?,
        ))
    } else {
        Ok(Value::Binary(b))
    }
}
fn measure(delta: &Changes) -> Result<u64> {
    delta.iter().try_fold(FRAME, |size, (k, v)| {
        add(
            size,
            9 + k.len() as u64 + v.as_ref().map_or(0, |x| x.byte_len() as u64),
        )
    })
}
struct FrameWriter<W: Write> {
    writer: W,
    crc: u32,
    pos: u64,
    end: u64,
}
impl<W: Write> FrameWriter<W> {
    fn new(mut writer: W, start: u64, bytes: u64) -> io::Result<Self> {
        let n = bytes - FRAME;
        writer.write_all(START)?;
        writer.write_all(&n.to_le_bytes())?;
        writer.write_all(&(!n).to_le_bytes())?;
        Ok(Self {
            writer,
            crc: u32::MAX,
            pos: start + 20,
            end: start + bytes - 8,
        })
    }
    fn edit(&mut self, k: &str, v: Option<&Value>) -> io::Result<Option<Location>> {
        // Kinds 0 and 1 carry text or bytes. Kind 2 is a deletion, so an empty byte vector
        // can still represent a real value.
        let (kind, data) = v.map_or((2, &[][..]), Value::parts);
        let mut b = [0; 9];
        b[0] = kind;
        b[1..5].copy_from_slice(&(k.len() as u32).to_le_bytes());
        b[5..].copy_from_slice(&(data.len() as u32).to_le_bytes());
        for part in [b.as_slice(), k.as_bytes(), data] {
            self.writer.write_all(part)?;
            self.crc = storage::crc_update(self.crc, part);
        }
        self.pos += 9 + k.len() as u64;
        let loc = v.map(|_| Location {
            offset: self.pos,
            n: data.len() as u32,
            kind,
            crc: storage::checksum(data),
        });
        self.pos += data.len() as u64;
        Ok(loc)
    }
    fn finish(mut self) -> io::Result<()> {
        if self.pos != self.end {
            return Err(io::Error::other("inconsistent journal payload size"));
        }
        self.writer.write_all(&(!self.crc).to_le_bytes())?;
        self.writer.write_all(END)?;
        self.writer.flush()
    }
}
fn write_frame(
    w: &mut impl Write,
    start: u64,
    delta: &Changes,
    bytes: u64,
) -> io::Result<Vec<(String, Option<Location>)>> {
    let mut frame = FrameWriter::new(w, start, bytes)?;
    let mut edits = Vec::with_capacity(delta.len());
    for (k, v) in delta {
        edits.push((k.clone(), frame.edit(k, v.as_ref())?))
    }
    frame.finish()?;
    Ok(edits)
}

fn publish(path: &Path, rows: &Changes, l: &Limits, source: Option<(&State, File)>) -> Result<()> {
    let new = source.is_none();
    let size = match &source {
        Some((s, _)) => s.projected(rows, l)?,
        None => State::default().projected(rows, l)?,
    };
    let temp = reliability::temporary(path);
    let file = File::create_new(&temp).map_err(|e| ioerr("create journal", path, e))?;
    let result = (|| {
        let mut w = BufWriter::new(file);
        let err = |e| ioerr("write journal base", path, e);
        w.write_all(&header(size)).map_err(err)?;
        let mut frame = FrameWriter::new(&mut w, HEADER, size - HEADER).map_err(err)?;
        // Reuse the live offset index and load at most one old value at a time.
        if let Some((state, mut f)) = source {
            for (k, &loc) in &state.rows {
                if !rows.contains_key(k) {
                    let value = read_value(&mut f, path, loc)?;
                    frame.edit(k, Some(&value)).map_err(err)?;
                }
            }
        }
        for (k, v) in rows {
            if v.is_some() {
                frame.edit(k, v.as_ref()).map_err(err)?;
            }
        }
        frame.finish().map_err(err)?;
        w.get_ref().sync_all().map_err(err)?;
        drop(w);
        if new {
            fs::hard_link(&temp, path).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Error::AlreadyExists(path.to_owned())
                } else {
                    ioerr("link journal", path, e)
                }
            })?;
            #[cfg(unix)]
            reliability::sync_parent(path).map_err(|e| ioerr("sync directory", path, e))?;
        } else {
            reliability::publish(&temp, path).map_err(|e| ioerr("replace journal", path, e))?
        }
        Ok(())
    })();
    let _ = fs::remove_file(temp);
    result
}

type CachedState = Option<(reliability::Stamp, State)>;
/// A local IJ31 journal with one text or binary value per key.
/// Writers use the same locking protocol as INJ2. Opening never converts a file.
///
/// Use this engine for frequent small changes. It keeps keys and file positions in memory
/// and reads the actual values on demand. A **frame** groups edits in one record with a
/// checksum. A **checkpoint** rewrites the current data into a fresh base to keep the
/// history from growing indefinitely.
///
/// New handles use [`Durability::Immediate`]. Read [`Self::with_durability`] before
/// changing when writes are synced.
#[derive(Clone)]
pub struct JournalDatabase {
    durability: Durability,
    cache_budget: u64,
    path: PathBuf,
    options: Options,
    cache: Arc<Mutex<CachedState>>,
}
impl fmt::Debug for JournalDatabase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalDatabase")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}
/// Sync policy for journal appends. Creation, checkpoint and repair always sync.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Durability {
    /// Flush file data and metadata before returning.
    #[default]
    Immediate,
    /// Request a data sync, including metadata required to retrieve it.
    DataOnly,
    /// Flush userspace buffers. An OS/power failure can lose acknowledged writes.
    /// Call [`JournalDatabase::sync`] to request a durable boundary.
    Deferred,
}
impl Durability {
    fn sync(self, f: &File) -> io::Result<()> {
        match self {
            Self::Immediate => f.sync_all(),
            Self::DataOnly => f.sync_data(),
            Self::Deferred => Ok(()),
        }
    }
}
/// Storage and index measurements returned by [`JournalDatabase::inspect`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalReport {
    /// Bytes through the last complete, validated transaction, including the base.
    pub valid_bytes: u64,
    /// Incomplete bytes a call to [`JournalDatabase::recover_tail`] could remove.
    pub recoverable_tail_bytes: u64,
    /// File header plus the initial frame written at creation or the last checkpoint.
    pub base_bytes: u64,
    /// Total length of live keys and values, with no record headers or obsolete values.
    pub live_bytes: u64,
    /// Number of distinct keys that currently have a value.
    pub entries: u64,
    /// Number of individual edits processed, including base rows, overwritten keys and
    /// removals. A single transaction may contain several edits.
    pub records: u64,
    /// Estimate for retaining the active key index, including an allowance per key. Actual
    /// memory use varies.
    pub estimated_index_bytes: u64,
}
impl JournalDatabase {
    /// Return this handle with a new sync policy for future appends. Already cloned handles
    /// keep their own policy.
    ///
    /// With [`Durability::Deferred`], a successful write can still be lost on a power
    /// failure. Call [`Self::sync`] before treating a group of deferred writes as durable.
    #[must_use]
    pub fn with_durability(mut self, policy: Durability) -> Self {
        self.durability = policy;
        self
    }
    /// Read the current append policy. New handles start with [`Durability::Immediate`].
    pub fn durability(&self) -> Durability {
        self.durability
    }
    /// Limit index retention between operations. This is an estimate, not
    /// a process memory limit. Zero forces full validation on every access.
    #[must_use]
    pub fn with_cache_budget(mut self, bytes: u64) -> Self {
        self.cache = Default::default();
        self.cache_budget = bytes;
        self
    }
    /// Forget the retained index for this handle and its cache-sharing clones. The next
    /// read rebuilds it from the journal.
    pub fn clear_cache(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    /// Estimate bytes held by the retained index. Returns zero if there is no cached index
    /// or it has no entries.
    pub fn cached_index_bytes(&self) -> u64 {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |(_, s)| s.cost())
    }
    /// Make prior deferred commits durable under the writer lock.
    pub fn sync(&self) -> Result<()> {
        self.access(true, |_, f, _| {
            f.sync_all()
                .map_err(|e| ioerr("sync journal", &self.path, e))?;
            Ok(((), true))
        })
    }
    /// Always re-read and validate the complete journal.
    pub fn inspect(&self) -> Result<JournalReport> {
        self.check(false)
    }
    /// Validate first, then discard only an incomplete trailing transaction.
    /// Returns the number of bytes removed. A complete frame with a bad checksum is an
    /// error and is left in place.
    pub fn recover_tail(&self) -> Result<u64> {
        Ok(self.check(true)?.recoverable_tail_bytes)
    }
    fn check(&self, repair: bool) -> Result<JournalReport> {
        if repair && self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let _guard = lock(&self.path, repair, self.options.lock_timeout)?;
        self.clear_cache();
        let mut f = OpenOptions::new()
            .read(true)
            .write(repair)
            .open(&self.path)
            .map_err(|e| ioerr("open journal", &self.path, e))?;
        let len = f
            .metadata()
            .map_err(|e| ioerr("journal metadata", &self.path, e))?
            .len();
        let s = replay(&mut f, &self.path, len, &self.options.limits)?;
        let tail = len - s.end;
        if repair && tail > 0 {
            f.set_len(s.end)
                .and_then(|_| f.sync_all())
                .map_err(|e| ioerr("recover tail", &self.path, e))?;
        }
        Ok(JournalReport {
            valid_bytes: s.end,
            recoverable_tail_bytes: tail,
            base_bytes: s.base,
            live_bytes: s.live,
            entries: s.rows.len() as u64,
            records: s.records,
            estimated_index_bytes: s.cost(),
        })
    }
    /// Visit live rows in key order with one decoded value at a time.
    /// Do not reenter this database from the callback.
    pub fn for_each(&self, mut visit: impl FnMut(&str, &Value) -> Result<()>) -> Result<()> {
        self.access(false, |s, mut f, _| {
            for (k, &loc) in &s.rows {
                visit(k, &read_value(&mut f, &self.path, loc)?)?
            }
            Ok(((), true))
        })
    }

    /// Borrow the resolved path of the journal file.
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Open an IJ31 journal with default limits. Create an empty one if the path is
    /// missing. The parent directory must already exist.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, Options::default())
    }
    /// Open a journal and build the key index by replaying its complete transactions. Use
    /// [`Options::read_only`] to require an existing file and disable writes.
    ///
    /// # Errors
    ///
    /// Invalid settings, a missing required file, failed locks, I/O failures, budget
    /// violations and corrupt complete records all fail the open. An incomplete final
    /// append can be inspected with [`Self::inspect`].
    pub fn open_with(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let db = Self {
            durability: Durability::default(),
            cache_budget: u64::MAX,
            path: canonical(path.as_ref())?,
            options,
            cache: Default::default(),
        };
        {
            let create = db.options.create_if_missing && !db.options.read_only;
            let _guard = lock(&db.path, create, db.options.lock_timeout)?;
            if !exists(&db.path)? {
                if !create {
                    return Err(Error::Missing(db.path.clone()));
                }
                publish(&db.path, &Changes::new(), &db.options.limits, None)?;
            }
        }
        db.len()?;
        Ok(db)
    }
    /// Copy typed rows into a new file. Reject duplicate keys without
    /// modifying the source or publishing a partial destination.
    pub fn create_new(path: impl AsRef<Path>, options: Options, rows: TypedRows) -> Result<Self> {
        options.validate()?;
        if options.read_only {
            return Err(Error::ReadOnly);
        }
        let path = canonical(path.as_ref())?;
        let mut initial = Changes::new();
        for (k, v) in rows {
            validate(&k, Some(&v), &options.limits)?;
            if initial.insert(k, Some(v)).is_some() {
                return Err(Error::InvalidConfig("duplicate journal key"));
            }
        }
        {
            let _guard = lock(&path, true, options.lock_timeout)?;
            publish(&path, &initial, &options.limits, None)?;
        }
        Self::open_with(path, options)
    }
    fn stamp(&self) -> Result<reliability::Stamp> {
        reliability::stamp(&self.path)
            .map_err(|e| ioerr("read journal generation", &self.path, e))?
            .ok_or_else(|| Error::Missing(self.path.clone()))
    }
    fn access<T>(
        &self,
        write: bool,
        run: impl FnOnce(&mut State, File, u64) -> Result<(T, bool)>,
    ) -> Result<T> {
        if write && self.options.read_only {
            return Err(Error::ReadOnly);
        }
        let _guard = lock(&self.path, write, self.options.lock_timeout)?;
        let mut slot = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let stamp = self.stamp()?;
        let mut f = OpenOptions::new()
            .read(true)
            .write(write)
            .open(&self.path)
            .map_err(|e| ioerr("open journal", &self.path, e))?;
        // Take the index out of the cache while it is being updated. If replay or the
        // operation fails, a partially changed index cannot be reused.
        let mut state = match slot.take() {
            Some((saved, s)) if saved == stamp => s,
            _ => replay(&mut f, &self.path, stamp.len, &self.options.limits)?,
        };
        let (value, keep) = run(&mut state, f, stamp.len)?;
        if keep && self.cache_budget > 0 && state.cost() <= self.cache_budget {
            if !write {
                *slot = Some((stamp, state))
            } else if let Ok(current) = self.stamp() {
                *slot = Some((current, state))
            }
        }
        Ok(value)
    }
    /// Count distinct live keys. Replacing a value does not increase this count.
    pub fn len(&self) -> Result<u64> {
        self.access(false, |s, _, _| Ok((s.rows.len() as u64, true)))
    }
    /// Return `true` if no key has a live value, even if the journal still contains
    /// history.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    /// Read an owned value by exact key. An absent or deleted key returns `Ok(None)`. A
    /// failed read or checksum check returns an error.
    pub fn get(&self, key: &str) -> Result<Option<Value>> {
        self.access(false, |s, mut f, _| {
            Ok((
                s.rows
                    .get(key)
                    .map(|&loc| read_value(&mut f, &self.path, loc))
                    .transpose()?,
                true,
            ))
        })
    }
    /// Load all live pairs into memory in ascending key order. Use [`Self::for_each`] to
    /// work with one decoded value at a time.
    pub fn entries(&self) -> Result<TypedRows> {
        self.access(false, |s, mut f, _| {
            let mut rows = Vec::with_capacity(s.rows.len());
            for (k, &loc) in &s.rows {
                rows.push((k.clone(), read_value(&mut f, &self.path, loc)?))
            }
            Ok((rows, true))
        })
    }
    /// Insert or replace one text or binary value using this handle’s sync policy. See
    /// [`Self::batch`] for failures and multi-key writes.
    pub fn put(&self, key: impl Into<String>, value: Value) -> Result<()> {
        self.batch([JournalEdit::Put(key.into(), value)])
    }
    /// Record a deletion. An absent key is allowed. Old data can remain in the file until a
    /// checkpoint.
    pub fn remove(&self, key: impl Into<String>) -> Result<()> {
        self.batch([JournalEdit::Remove(key.into())])
    }
    /// Commit a group of edits together, with one final value per key.
    ///
    /// The last edit for each key wins. Each input counts against the budget before
    /// duplicate keys are combined. A checkpoint may fold these changes directly into a new
    /// base.
    ///
    /// # Errors
    ///
    /// Read-only handles, invalid data, exceeded limits, lock failures and I/O errors
    /// prevent a successful return. After a sync error, reopen and verify before retrying.
    ///
    /// # Example
    ///
    /// ```rust
    /// use injekt2::database::{JournalDatabase, JournalEdit, Result, Value};
    /// # fn main() -> Result<()> {
    /// # let dir = std::env::temp_dir().join(format!("injekt2-tasks.ij31-{}", std::process::id()));
    /// # std::fs::create_dir(&dir).unwrap();
    /// let path = "tasks.ij31";
    /// # let path = dir.join(path);
    /// let db = JournalDatabase::open(&path)?;
    /// db.put("todo", Value::Text("Test backups".into()))?;
    /// db.batch([
    ///     JournalEdit::Remove("todo".into()),
    ///     JournalEdit::Put("done".into(), Value::Text("Test backups".into())),
    /// ])?;
    /// assert_eq!(db.get("todo")?, None);
    /// assert_eq!(db.len()?, 1);
    /// db.checkpoint()?;
    /// assert_eq!(db.get("done")?, Some(Value::Text("Test backups".into())));
    /// # std::fs::remove_file(&path).unwrap();
    /// # std::fs::remove_file(dir.join("tasks.ij31.injekt-lock")).unwrap();
    /// # std::fs::remove_dir(dir).unwrap();
    /// # Ok(()) }
    /// ```
    pub fn batch(&self, edits: impl IntoIterator<Item = JournalEdit>) -> Result<()> {
        let l = &self.options.limits;
        let mut delta = Changes::new();
        let mut bytes = 0u64;
        for (i, op) in edits.into_iter().enumerate() {
            limit("batch edits", i as u64 + 1, l.max_batch_edits)?;
            let (k, v) = match op {
                JournalEdit::Put(k, v) => (k, Some(v)),
                JournalEdit::Remove(k) => (k, None),
            };
            validate(&k, v.as_ref(), l)?;
            bytes = add(
                bytes,
                9 + k.len() as u64 + v.as_ref().map_or(0, |v| v.byte_len() as u64),
            )?;
            limit("batch bytes", bytes, l.max_file_bytes)?;
            // The sorted map keeps one final action per key. `None` means delete, which is
            // different from storing a zero-length value.
            delta.insert(k, v);
        }
        self.commit(delta, false)
    }
    /// Rebuild a fresh synced base, dropping obsolete frames.
    pub fn checkpoint(&self) -> Result<()> {
        self.commit(Changes::new(), true)
    }
    fn commit(&self, delta: Changes, force: bool) -> Result<()> {
        let l = &self.options.limits;
        self.access(true, |s, mut f, len| {
            if !force && delta.is_empty() {
                return Ok(((), true));
            }
            s.projected(&delta, l)?;
            let bytes = measure(&delta)?;
            let end = add(s.end, bytes)?;
            let records = add(s.records, delta.len() as u64)?;
            // Compacting before the append can avoid hitting a hard limit. Waiting for at
            // least one base worth of growth also limits how often large files are
            // rewritten.
            if force
                || end > l.max_file_bytes
                || records > l.max_records
                || (self.options.auto_checkpoint
                    && end - s.base >= self.options.checkpoint_threshold.max(s.base))
            {
                publish(&self.path, &delta, l, Some((s, f)))?;
                return Ok(((), false));
            }
            if len != s.end {
                f.set_len(s.end)
                    .map_err(|e| ioerr("trim incomplete frame", &self.path, e))?;
            }
            f.seek(SeekFrom::Start(s.end))
                .map_err(|e| ioerr("seek journal", &self.path, e))?;
            let result = write_frame(&mut BufWriter::new(&f), s.end, &delta, bytes)
                .and_then(|edits| self.durability.sync(&f).map(|_| edits));
            let changes = match result {
                Ok(c) => c,
                Err(e) => {
                    let _ = f.set_len(s.end).and_then(|_| f.sync_all());
                    return Err(ioerr("append journal batch", &self.path, e));
                }
            };
            // The offsets become safe for subsequent reads only after the entire frame and
            // the requested sync have succeeded.
            for (k, v) in changes {
                s.install(k, v)
            }
            s.end = end;
            s.records = records;
            Ok(((), true))
        })
    }
}
fn validate(k: &str, v: Option<&Value>, l: &Limits) -> Result<()> {
    limit("key bytes", k.len() as u64, l.max_key_bytes)?;
    if let Some(v) = v {
        limit("value bytes", v.byte_len() as u64, l.max_value_bytes)?
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct FailingWriter(usize);
    impl Write for FailingWriter {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::other("injected write error"));
            }
            let n = b.len().min(self.0);
            self.0 -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn every_short_write_is_reported() {
        let delta = Changes::from([
            ("a".into(), Some(Value::Binary(vec![0, 255]))),
            ("b".into(), None),
        ]);
        let bytes = measure(&delta).unwrap();
        for i in 0..bytes {
            assert!(write_frame(&mut FailingWriter(i as usize), HEADER, &delta, bytes).is_err());
        }
        assert!(write_frame(&mut FailingWriter(bytes as usize), HEADER, &delta, bytes).is_ok());
    }
}

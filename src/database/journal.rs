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
    Put(String, Value),
    Remove(String),
}
type Changes = BTreeMap<String, Option<Value>>;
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
    fn install(&mut self, key: String, value: Option<Location>) {
        let k = key.len() as u64;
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
        if long(&prefix[12..]) != !size || size > u64::MAX - FRAME {
            return Err(bad(start, "bad transaction length"));
        }
        if start == HEADER && size + FRAME != base - HEADER {
            return Err(bad(start, "invalid base frame"));
        }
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
fn write_frame(
    w: &mut impl Write,
    start: u64,
    delta: &Changes,
    bytes: u64,
) -> io::Result<Vec<(String, Option<Location>)>> {
    let size = bytes - FRAME;
    w.write_all(START)?;
    w.write_all(&size.to_le_bytes())?;
    w.write_all(&(!size).to_le_bytes())?;
    let mut crc = u32::MAX;
    let mut pos = start + 20;
    let mut edits = Vec::with_capacity(delta.len());
    for (k, v) in delta {
        let (kind, data) = v.as_ref().map_or((2, &[][..]), Value::parts);
        let mut b = [0; 9];
        b[0] = kind;
        b[1..5].copy_from_slice(&(k.len() as u32).to_le_bytes());
        b[5..].copy_from_slice(&(data.len() as u32).to_le_bytes());
        for part in [b.as_slice(), k.as_bytes(), data] {
            w.write_all(part)?;
            crc = storage::crc_update(crc, part);
        }
        pos += 9 + k.len() as u64;
        edits.push((
            k.clone(),
            v.as_ref().map(|_| Location {
                offset: pos,
                n: data.len() as u32,
                kind,
                crc: storage::checksum(data),
            }),
        ));
        pos += data.len() as u64;
    }
    w.write_all(&(!crc).to_le_bytes())?;
    w.write_all(END)?;
    w.flush()?;
    Ok(edits)
}

fn publish(path: &Path, rows: &Changes, l: &Limits, new: bool) -> Result<()> {
    let size = State::default().projected(rows, l)?;
    let temp = reliability::temporary(path);
    let file = File::create_new(&temp).map_err(|e| ioerr("create journal", path, e))?;
    let result = (|| {
        let mut w = BufWriter::new(file);
        w.write_all(&header(size))
            .and_then(|_| write_frame(&mut w, HEADER, rows, size - HEADER))
            .and_then(|_| w.get_ref().sync_all())
            .map_err(|e| ioerr("write journal base", path, e))?;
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
/// An opt-in IJ31 typed key/value store. Cooperating processes use the
/// same lock protocol as INJ2. Opening never changes existing formats.
#[derive(Clone)]
pub struct JournalDatabase {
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
impl JournalDatabase {
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, Options::default())
    }
    pub fn open_with(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let db = Self {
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
                publish(&db.path, &Changes::new(), &db.options.limits, true)?;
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
            publish(&path, &initial, &options.limits, true)?;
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
        let mut state = match slot.take() {
            Some((saved, s)) if saved == stamp => s,
            _ => replay(&mut f, &self.path, stamp.len, &self.options.limits)?,
        };
        let (value, keep) = run(&mut state, f, stamp.len)?;
        if keep {
            if !write {
                *slot = Some((stamp, state))
            } else if let Ok(current) = self.stamp() {
                *slot = Some((current, state))
            }
        }
        Ok(value)
    }
    pub fn len(&self) -> Result<u64> {
        self.access(false, |s, _, _| Ok((s.rows.len() as u64, true)))
    }
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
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
    pub fn entries(&self) -> Result<TypedRows> {
        self.access(false, |s, mut f, _| {
            let mut rows = Vec::with_capacity(s.rows.len());
            for (k, &loc) in &s.rows {
                rows.push((k.clone(), read_value(&mut f, &self.path, loc)?))
            }
            Ok((rows, true))
        })
    }
    pub fn put(&self, key: impl Into<String>, value: Value) -> Result<()> {
        self.batch([JournalEdit::Put(key.into(), value)])
    }
    pub fn remove(&self, key: impl Into<String>) -> Result<()> {
        self.batch([JournalEdit::Remove(key.into())])
    }
    /// Commit all edits in a single synced frame, with one final value per key.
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
            delta.insert(k, v);
        }
        self.commit(delta, false)
    }
    /// Rebuild a fresh synced base, dropping obsolete frames.
    pub fn checkpoint(&self) -> Result<()> {
        self.commit(Changes::new(), true)
    }
    fn commit(&self, mut delta: Changes, force: bool) -> Result<()> {
        let l = &self.options.limits;
        self.access(true, |s, mut f, len| {
            if !force && delta.is_empty() {
                return Ok(((), true));
            }
            s.projected(&delta, l)?;
            let bytes = measure(&delta)?;
            let end = add(s.end, bytes)?;
            let records = add(s.records, delta.len() as u64)?;
            if force
                || end > l.max_file_bytes
                || records > l.max_records
                || (self.options.auto_checkpoint
                    && end - s.base >= self.options.checkpoint_threshold.max(s.base))
            {
                for (k, &loc) in &s.rows {
                    if !delta.contains_key(k) {
                        delta.insert(k.clone(), Some(read_value(&mut f, &self.path, loc)?));
                    }
                }
                delta.retain(|_, v| v.is_some());
                drop(f);
                publish(&self.path, &delta, l, false)?;
                return Ok(((), false));
            }
            if len != s.end {
                f.set_len(s.end)
                    .map_err(|e| ioerr("trim incomplete frame", &self.path, e))?;
            }
            f.seek(SeekFrom::Start(s.end))
                .map_err(|e| ioerr("seek journal", &self.path, e))?;
            let result = write_frame(&mut BufWriter::new(&f), s.end, &delta, bytes)
                .and_then(|edits| f.sync_all().map(|_| edits));
            let changes = match result {
                Ok(c) => c,
                Err(e) => {
                    let _ = f.set_len(s.end).and_then(|_| f.sync_all());
                    return Err(ioerr("append journal batch", &self.path, e));
                }
            };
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

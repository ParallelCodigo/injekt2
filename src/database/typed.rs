//! Opt-in raw typed snapshot format. Existing INJ2 files remain unchanged.
//! INJ3 is deliberately rejected by legacy readers rather than silently losing bytes.
use super::*;
use std::io::Read;
/// A stored value with its kind preserved across reads. Used by [`TypedDatabase`],
/// [`JournalDatabase`] and [`PagedDatabase`].
///
/// The same bytes can mean different things. The type you choose on write determines which
/// pattern matches on read.
///
/// ```rust
/// use injekt2::database::Value;
/// let text = Value::Text("A".into());
/// let bytes = Value::Binary(vec![65]);
/// assert_ne!(text, bytes);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// Owned UTF-8 text. Use `Value::Text("hello".into())` for a string literal.
    Text(String),
    /// Raw bytes. The vector may be empty or contain bytes that are invalid UTF-8.
    Binary(Vec<u8>),
}
impl Value {
    pub(super) fn parts(&self) -> (u8, &[u8]) {
        // The format stores a one-byte tag. Borrowing the payload here lets the writer
        // measure or serialize it without copying it first.
        match self {
            Self::Text(v) => (0, v.as_bytes()),
            Self::Binary(v) => (1, v),
        }
    }
}
/// A vector of owned `(key, value)` pairs. INJ3 preserves their order and duplicates. INJ4
/// and IJ31 require unique keys when importing.
pub type TypedRows = Vec<(String, Value)>;
impl Payload for Value {
    const ROW_OVERHEAD: u64 = 9;
    fn byte_len(&self) -> usize {
        self.parts().1.len()
    }
}
/// A complete INJ3 snapshot of text keys and typed values, in row order.
///
/// Choose this for small datasets that need raw bytes or duplicate keys. Every change
/// publishes a complete replacement snapshot. Group related changes with
/// [`Self::transaction`] to pay that cost once.
///
/// Use [`Self::create_new`] for the first write and [`Self::open_existing`] on later runs.
#[derive(Clone, Debug)]
pub struct TypedDatabase {
    cache: cache::Cache<std::collections::HashMap<String, Value>>,
    path: PathBuf,
    options: Options,
}
const HEADER: usize = storage::SNAPSHOT_HEADER;
pub(super) fn size(rows: &[(String, Value)], l: &Limits) -> Result<u64> {
    let n = rows.len() as u64;
    limit("entries", n, l.max_entries)?;
    limit("records", n, l.max_records)?;
    let (mut keys, mut live) = (0, 0);
    for (k, v) in rows {
        let (_, b) = v.parts();
        limit("key bytes", k.len() as u64, l.max_key_bytes)?;
        limit("value bytes", b.len() as u64, l.max_value_bytes)?;
        keys = add(keys, k.len() as u64)?;
        live = add(live, add(k.len() as u64, b.len() as u64)?)?;
    }
    l.projected(n, live, keys, Value::ROW_OVERHEAD)
}
fn load(path: &Path, l: &Limits) -> Result<TypedRows> {
    let mut f = File::open(path).map_err(|e| ioerr("open typed snapshot", path, e))?;
    let metadata = f.metadata().map_err(|e| ioerr("metadata", path, e))?;
    if !metadata.is_file() {
        return Err(Error::InvalidConfig("regular database files only"));
    }
    let len = metadata.len();
    limit("file bytes", len, l.max_file_bytes)?;
    let bad = |offset, reason| Error::Corrupt { offset, reason };
    if len < HEADER as u64 {
        return Err(bad(0, "truncated typed header"));
    }
    let mut h = [0; HEADER];
    f.read_exact(&mut h)
        .map_err(|e| ioerr("read typed header", path, e))?;
    if h[..4] != storage::SNAPSHOT.to_le_bytes()
        || &h[4..8] != b"INJ3"
        || storage::checksum(&h[..44]) != u32::from_le_bytes(h[44..48].try_into().unwrap())
    {
        return Err(bad(0, "not a valid INJ3 typed snapshot"));
    }
    let payload = u64::from_le_bytes(h[24..32].try_into().unwrap());
    if !payload != u64::from_le_bytes(h[32..40].try_into().unwrap())
        || payload != len - HEADER as u64
    {
        return Err(bad(24, "typed payload length mismatch"));
    }
    let mut pos = HEADER as u64;
    let mut crc = u32::MAX;
    let mut rows = vec![];
    let (mut live, mut keys) = (0, 0);
    let mut r = std::io::BufReader::new(f);
    while pos < len {
        if len - pos < 9 {
            return Err(bad(pos, "truncated typed record"));
        }
        // Every record starts with four bytes of key length, one type byte, and four bytes
        // of value length. Validate them before allocating either buffer.
        let mut prefix = [0; 9];
        r.read_exact(&mut prefix)
            .map_err(|e| ioerr("read typed record", path, e))?;
        crc = storage::crc_update(crc, &prefix);
        pos += 9;
        let k = u32::from_le_bytes(prefix[..4].try_into().unwrap()) as u64;
        let v = u32::from_le_bytes(prefix[5..9].try_into().unwrap()) as u64;
        if prefix[4] > 1 || add(k, v)? > len - pos {
            return Err(bad(pos - 9, "invalid typed field length or kind"));
        }
        limit("key bytes", k, l.max_key_bytes)?;
        limit("value bytes", v, l.max_value_bytes)?;
        keys = add(keys, k)?;
        live = add(live, add(k, v)?)?;
        limit("index key bytes", keys, l.max_index_key_bytes)?;
        limit("live bytes", live, l.max_live_bytes)?;
        limit("entries", rows.len() as u64 + 1, l.max_entries)?;
        limit("records", rows.len() as u64 + 1, l.max_records)?;
        let mut kb = vec![0; k as usize];
        let mut vb = vec![0; v as usize];
        r.read_exact(&mut kb)
            .and_then(|_| r.read_exact(&mut vb))
            .map_err(|e| ioerr("read typed fields", path, e))?;
        crc = storage::crc_update(storage::crc_update(crc, &kb), &vb);
        let key = String::from_utf8(kb).map_err(|_| bad(pos, "invalid typed key UTF-8"))?;
        // The stored tag decides how to decode the payload. Binary data that happens to be
        // valid UTF-8 must still come back as bytes.
        let value = if prefix[4] == 0 {
            Value::Text(
                String::from_utf8(vb).map_err(|_| bad(pos + k, "invalid typed text UTF-8"))?,
            )
        } else {
            Value::Binary(vb)
        };
        rows.push((key, value));
        pos += k + v;
    }
    if !crc != u32::from_le_bytes(h[40..44].try_into().unwrap()) {
        return Err(bad(40, "typed payload checksum"));
    }
    Ok(rows)
}
fn publish_typed(path: &Path, rows: &TypedRows, l: &Limits, new_only: bool) -> Result<()> {
    let total = size(rows, l)?;
    if new_only && exists(path)? {
        return Err(Error::AlreadyExists(path.to_owned()));
    }
    let temp = reliability::temporary(path);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| ioerr("create typed snapshot", &temp, e))?;
    let result = (|| {
        let mut w = BufWriter::new(file);
        let io = |e| ioerr("write typed snapshot", &temp, e);
        // Reserve the header and stream the rows once. We can fill in the final checksum by
        // seeking back after the last row.
        w.write_all(&[0; HEADER]).map_err(io)?;
        let mut crc = u32::MAX;
        for (k, v) in rows {
            let (kind, b) = v.parts();
            let mut p = [0; 9];
            p[..4].copy_from_slice(&(k.len() as u32).to_le_bytes());
            p[4] = kind;
            p[5..].copy_from_slice(&(b.len() as u32).to_le_bytes());
            for part in [&p[..], k.as_bytes(), b] {
                w.write_all(part).map_err(io)?;
                crc = storage::crc_update(crc, part);
            }
        }
        let mut h = Vec::with_capacity(HEADER);
        use std::hash::{BuildHasher, RandomState};
        let random = RandomState::new();
        h.extend_from_slice(&storage::SNAPSHOT.to_le_bytes());
        h.extend_from_slice(b"INJ3");
        h.extend_from_slice(&random.hash_one(0u8).to_le_bytes());
        h.extend_from_slice(&random.hash_one(1u8).to_le_bytes());
        let n = total - HEADER as u64;
        h.extend_from_slice(&n.to_le_bytes());
        h.extend_from_slice(&(!n).to_le_bytes());
        h.extend_from_slice(&(!crc).to_le_bytes());
        h.extend_from_slice(&storage::checksum(&h).to_le_bytes());
        w.seek(SeekFrom::Start(0))
            .and_then(|_| w.write_all(&h))
            .and_then(|_| w.flush())
            .and_then(|_| w.get_ref().sync_all())
            .map_err(io)?;
        drop(w);
        if new_only {
            fs::hard_link(&temp, path).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Error::AlreadyExists(path.to_owned())
                } else {
                    ioerr("publish typed snapshot", path, e)
                }
            })?;
            #[cfg(unix)]
            reliability::sync_parent(path).map_err(|e| ioerr("sync typed parent", path, e))?;
            let _ = fs::remove_file(&temp);
        } else {
            reliability::publish(&temp, path)
                .map_err(|e| ioerr("publish typed snapshot", path, e))?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}
impl TypedDatabase {
    /// Write the supplied rows to a new INJ3 file, preserving duplicate keys. Pass
    /// `&vec![]` to start empty.
    ///
    /// # Errors
    ///
    /// Returns [`Error::AlreadyExists`] if the destination exists or [`Error::ReadOnly`]
    /// for read-only options. Limits, locking and file publication can also fail.
    ///
    /// # Example
    ///
    /// ```rust
    /// use injekt2::database::{Options, Result, TypedDatabase, Value};
    /// # fn main() -> Result<()> {
    /// # let dir = std::env::temp_dir().join(format!("injekt2-profile.inj3-{}", std::process::id()));
    /// # std::fs::create_dir(&dir).unwrap();
    /// let path = "profile.inj3";
    /// # let path = dir.join(path);
    /// let rows = vec![
    ///     ("name".into(), Value::Text("Ana".into())),
    ///     ("icon".into(), Value::Binary(vec![0, 255])),
    /// ];
    /// let db = TypedDatabase::create_new(&path, Options::default(), &rows)?;
    /// assert_eq!(db.get_text("name")?.as_deref(), Some("Ana"));
    /// assert_eq!(db.get_bytes("icon")?, Some(vec![0, 255]));
    /// assert_eq!(db.get_text("nickname")?, None);
    /// # std::fs::remove_file(&path).unwrap();
    /// # std::fs::remove_file(dir.join("profile.inj3.injekt-lock")).unwrap();
    /// # std::fs::remove_dir(dir).unwrap();
    /// # Ok(()) }
    /// ```
    pub fn create_new(path: impl AsRef<Path>, options: Options, rows: &TypedRows) -> Result<Self> {
        options.validate()?;
        if options.read_only {
            return Err(Error::ReadOnly);
        }
        let db = Self {
            cache: Default::default(),
            path: canonical(path.as_ref())?,
            options,
        };
        let _g = db.guard(true)?;
        publish_typed(&db.path, rows, &db.options.limits, true)?;
        Ok(db)
    }
    /// Open and validate an existing INJ3 snapshot. The file must already exist even when
    /// [`Options::create_if_missing`] is enabled.
    ///
    /// # Errors
    ///
    /// Opening fails for missing or unreadable files, incompatible formats, checksum
    /// failures, lock timeouts and invalid or exceeded limits.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let db = Self {
            cache: Default::default(),
            path: canonical(path.as_ref())?,
            options,
        };
        db.entries()?;
        Ok(db)
    }
    /// Borrow the resolved path to the snapshot file.
    pub fn path(&self) -> &Path {
        &self.path
    }
    fn guard(&self, write: bool) -> Result<File> {
        if write && self.options.read_only {
            return Err(Error::ReadOnly);
        }
        lock(&self.path, write, self.options.lock_timeout)
    }
    /// Read a fresh, validated copy of all rows, including duplicates, in file order. The
    /// complete snapshot must fit in memory.
    pub fn entries(&self) -> Result<TypedRows> {
        let _g = self.guard(false)?;
        load(&self.path, &self.options.limits)
    }
    /// Release cached first-match values shared by this handle and its clones.
    pub fn clear_cache(&self) {
        self.cache.clear()
    }

    pub(super) fn indexed(
        &self,
    ) -> Result<std::sync::Arc<std::collections::HashMap<String, Value>>> {
        let _g = self.guard(false)?;
        self.cache.read(&self.path, b"INJ3", || {
            let mut first = std::collections::HashMap::new();
            for (k, v) in load(&self.path, &self.options.limits)? {
                // or_insert preserves the first occurrence of each key. Loading all entries
                // still returns every duplicate in the original order.
                first.entry(k).or_insert(v);
            }
            Ok(first)
        })
    }
    /// Clone the first matching value, or return `Ok(None)` if the key is absent. Use
    /// [`Self::get_all`] to read duplicates or [`Self::get_text`] to require text.
    pub fn get(&self, key: &str) -> Result<Option<Value>> {
        Ok(self.indexed()?.get(key).cloned())
    }
    /// Edit a private copy of the ordered rows under one exclusive lock. Return `Ok(value)`
    /// to publish the snapshot and get `value` back. Avoid calling the same database from
    /// the callback because it is already locked.
    ///
    /// # Errors
    ///
    /// A callback error or an invalid final snapshot prevents publication. Lock, read-only
    /// and filesystem errors are also returned to the caller.
    pub fn transaction<T>(&self, edit: impl FnOnce(&mut TypedRows) -> Result<T>) -> Result<T> {
        self.edit_snapshot(|rows| edit(rows).map(Snapshot::Publish))
    }
    pub(super) fn edit_snapshot<T>(
        &self,
        edit: impl FnOnce(&mut TypedRows) -> Result<Snapshot<T>>,
    ) -> Result<T> {
        let _g = self.guard(true)?;
        let mut rows = load(&self.path, &self.options.limits)?;
        match edit(&mut rows)? {
            // Conditional edits can report a result without rewriting the file. Only
            // Publish hands the private copy to the snapshot writer.
            Snapshot::Keep(value) => Ok(value),
            Snapshot::Publish(value) => {
                publish_typed(&self.path, &rows, &self.options.limits, false)?;
                Ok(value)
            }
        }
    }
    /// Read the configuration used for this typed handle.
    pub fn options(&self) -> &Options {
        &self.options
    }
    /// Replace the first matching value or append a new row. Other duplicates keep their
    /// positions. Use [`Self::insert`] to leave existing values alone.
    pub fn put(&self, key: impl Into<String>, value: Value) -> Result<()> {
        let key = key.into();
        self.transaction(|rows| {
            if let Some(p) = rows.iter_mut().find(|p| p.0 == key) {
                p.1 = value;
            } else {
                rows.push((key, value));
            }
            Ok(())
        })
    }
    /// Remove every row matching `key` and publish the resulting snapshot. An absent key is
    /// allowed.
    pub fn remove(&self, key: &str) -> Result<()> {
        self.transaction(|rows| {
            rows.retain(|p| p.0 != key);
            Ok(())
        })
    }
    /// Copy the validated rows into a new INJ3 file. A read-only source is allowed. An
    /// existing destination returns [`Error::AlreadyExists`].
    pub fn backup(&self, destination: impl AsRef<Path>) -> Result<()> {
        let rows = self.entries()?;
        let mut o = self.options.clone();
        o.read_only = false;
        Self::create_new(destination, o, &rows)?;
        Ok(())
    }
    /// Explicit copy of all text values; decode legacy hex only when requested.
    pub fn migrate_text(
        source: &Database,
        destination: impl AsRef<Path>,
        options: Options,
        decode_legacy_hex: bool,
    ) -> Result<Self> {
        let rows = source
            .entries()?
            .into_iter()
            .map(|(k, v)| {
                let value = if decode_legacy_hex && v.starts_with(BINARY_TAG) {
                    Value::Binary(decode_binary(&v)?)
                } else {
                    Value::Text(v)
                };
                Ok((k, value))
            })
            .collect::<Result<TypedRows>>()?;
        Self::create_new(destination, options, &rows)
    }
}

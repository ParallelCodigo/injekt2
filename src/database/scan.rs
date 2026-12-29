//! Bounded streaming validation and an in-memory index of key/value offsets.
use super::*;
use std::sync::Arc;
use std::{
    collections::BTreeMap,
    io::{BufReader, Read},
};

const FRAME: u32 = u32::MAX - 1;
const JOURNAL: u32 = u32::MAX;
const HEADER: usize = storage::SNAPSHOT_HEADER;
/// A live INJ2 row in the read index. Keep the key for searches and the value’s offset and
/// length for a later read.
#[derive(Debug)]
struct Row {
    key: String,
    offset: u64,
    len: u64,
}
struct Reader {
    file: BufReader<File>,
    path: PathBuf,
    pos: u64,
}
impl Reader {
    fn seek(&mut self, pos: u64) -> Result<()> {
        self.file
            .seek(SeekFrom::Start(pos))
            .map_err(|e| ioerr("seek", &self.path, e))?;
        self.pos = pos;
        Ok(())
    }
    fn raw(&mut self, b: &mut [u8]) -> Result<()> {
        self.file
            .read_exact(b)
            .map_err(|e| ioerr("read", &self.path, e))?;
        self.pos = add(self.pos, b.len() as u64)?;
        Ok(())
    }
    fn u32(&mut self, end: u64) -> Result<Option<u32>> {
        if end.saturating_sub(self.pos) < 4 {
            return Ok(None);
        }
        let mut b = [0; 4];
        self.raw(&mut b)?;
        Ok(Some(u32::from_le_bytes(b)))
    }
    /// Read a length-prefixed UTF-8 field. `known` supplies the length when the caller
    /// already read it while detecting the record type. `None` in the result means the
    /// available bytes ended before the field did.
    fn field(
        &mut self,
        end: u64,
        maximum: u64,
        resource: &'static str,
        known: Option<u32>,
        crc: &mut u32,
    ) -> Result<Option<(String, u64)>> {
        let Some(n) = (match known {
            Some(n) => Some(n),
            None => self.u32(end)?,
        }) else {
            return Ok(None);
        };
        if end.saturating_sub(self.pos) < n as u64 {
            return Ok(None);
        }
        // Check both the file boundary and the configured budget before trusting a length
        // from disk as an allocation size.
        limit(resource, n as u64, maximum)?;
        let offset = self.pos;
        let mut b = vec![0; n as usize];
        self.raw(&mut b)?;
        *crc = storage::crc_update(storage::crc_update(*crc, &n.to_le_bytes()), &b);
        let text = String::from_utf8(b).map_err(|_| Error::Corrupt {
            offset,
            reason: "invalid UTF-8 field",
        })?;
        Ok(Some((text, offset)))
    }
    fn value(&mut self, offset: u64, len: u64) -> Result<String> {
        self.seek(offset)?;
        let mut b = vec![0; len as usize];
        self.raw(&mut b)?;
        String::from_utf8(b).map_err(|_| Error::Corrupt {
            offset,
            reason: "invalid UTF-8 value",
        })
    }
}
/// The vector preserves insertion order. The map points from a key to all its positions,
/// which makes first-match reads and delete-all operations agree on duplicates.
struct Index {
    rows: Vec<Option<Row>>,
    keys: BTreeMap<String, Vec<usize>>,
    records: u64,
    key_bytes: u64,
}
impl Index {
    fn new() -> Self {
        Self {
            rows: vec![],
            keys: BTreeMap::new(),
            records: 0,
            key_bytes: 0,
        }
    }
    fn count(&mut self, k: &str, l: &Limits) -> Result<()> {
        self.records = add(self.records, 1)?;
        limit("records", self.records, l.max_records)?;
        self.key_bytes = add(self.key_bytes, k.len() as u64)?;
        limit("index key bytes", self.key_bytes, l.max_index_key_bytes)
    }
    fn apply(&mut self, op: u8, k: String, offset: u64, len: u64, l: &Limits) -> Result<()> {
        // Count physical records before applying them. Replacing a value costs another
        // record even when the number of visible rows stays the same.
        self.count(&k, l)?;
        match op {
            1 => {
                if let Some(indices) = self.keys.get(&k) {
                    let i = indices[0];
                    self.rows[i] = Some(Row {
                        key: k,
                        offset,
                        len,
                    });
                } else {
                    self.insert(k, offset, len);
                }
            }
            2 => {
                if let Some(indices) = self.keys.remove(&k) {
                    for i in indices {
                        // Clearing a slot leaves every other stored position valid.
                        // Iterators skip the empty slots when reconstructing the live rows.
                        self.rows[i] = None;
                    }
                }
            }
            3 => self.insert(k, offset, len),
            _ => {
                return Err(Error::Corrupt {
                    offset,
                    reason: "unknown operation",
                });
            }
        }
        Ok(())
    }
    fn insert(&mut self, k: String, offset: u64, len: u64) {
        self.keys
            .entry(k.clone())
            .or_default()
            .push(self.rows.len());
        self.rows.push(Some(Row {
            key: k,
            offset,
            len,
        }));
    }
}
pub(super) struct Indexed {
    index: Arc<Index>,
    stats: Statistics,
}
pub(super) struct Scan {
    reader: Reader,
    index: Arc<Index>,
    pub(super) stats: Statistics,
}
fn corrupt(offset: u64, reason: &'static str) -> Error {
    Error::Corrupt { offset, reason }
}
impl Scan {
    pub(super) fn indexed(path: &Path, l: &Limits, cache: &cache::Cache<Indexed>) -> Result<Self> {
        let saved = cache.read(path, b"INJ2", || {
            let s = Self::open(path, l)?;
            Ok(Indexed {
                index: s.index,
                stats: s.stats,
            })
        })?;
        let file = File::open(path).map_err(|e| ioerr("open indexed data", path, e))?;
        Ok(Self {
            reader: Reader {
                file: BufReader::new(file),
                path: path.to_owned(),
                pos: 0,
            },
            index: saved.index.clone(),
            stats: saved.stats.clone(),
        })
    }

    // Walk only the requested key span, then restore insertion order.
    pub(super) fn select(&mut self, start: &str, matches: impl Fn(&str) -> bool) -> Result<Rows> {
        use std::ops::Bound::{Included, Unbounded};
        let mut positions: Vec<usize> = self
            .index
            .keys
            .range::<str, _>((Included(start), Unbounded))
            .take_while(|(k, _)| matches(k))
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        // The map found keys in lexical order. Sorting their row numbers returns matches in
        // the order they were originally inserted.
        positions.sort_unstable();
        positions
            .into_iter()
            .map(|i| {
                let row = self.index.rows[i].as_ref().unwrap();
                Ok((row.key.clone(), self.reader.value(row.offset, row.len)?))
            })
            .collect()
    }

    /// Scan the snapshot and replay later records into a fresh index. Errors leave the
    /// caller without an index, so an invalid file cannot become a cached result.
    pub(super) fn open(path: &Path, l: &Limits) -> Result<Self> {
        let file = File::open(path).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Error::Missing(path.to_owned())
            } else {
                ioerr("open database", path, e)
            }
        })?;
        let meta = file.metadata().map_err(|e| ioerr("metadata", path, e))?;
        if !meta.is_file() {
            return Err(Error::InvalidConfig("regular database files only"));
        }
        let len = meta.len();
        limit("file bytes", len, l.max_file_bytes)?;
        let mut r = Reader {
            file: BufReader::new(file),
            path: path.to_owned(),
            pos: 0,
        };
        let mut prefix = [0; 8];
        let n = len.min(8) as usize;
        r.raw(&mut prefix[..n])?;
        r.seek(0)?;
        // Either half of the native signature warrants checking the header. A damaged
        // marker must not silently turn a native file into legacy records.
        let native = (n >= 4 && prefix[..4] == storage::SNAPSHOT.to_le_bytes())
            || (n == 8 && &prefix[4..] == b"INJ2");
        let mut index = Index::new();
        let mut base = 0;
        let mut valid = 0;
        if native {
            if len < HEADER as u64 {
                return Err(corrupt(0, "incomplete snapshot header"));
            }
            let mut h = [0; HEADER];
            r.raw(&mut h)?;
            if h[..4] != storage::SNAPSHOT.to_le_bytes()
                || &h[4..8] != b"INJ2"
                || storage::checksum(&h[..44]) != u32::from_le_bytes(h[44..48].try_into().unwrap())
            {
                return Err(corrupt(0, "snapshot header checksum or marker"));
            }
            let size = u64::from_le_bytes(h[24..32].try_into().unwrap());
            if !size != u64::from_le_bytes(h[32..40].try_into().unwrap()) {
                return Err(corrupt(24, "snapshot length complement"));
            }
            base = (HEADER as u64)
                .checked_add(size)
                .ok_or_else(|| corrupt(24, "snapshot length overflow"))?;
            if base > len {
                return Err(corrupt(24, "truncated snapshot payload"));
            }
            let mut crc = u32::MAX;
            while r.pos < base {
                let start = r.pos;
                let Some((k, _)) = r.field(base, l.max_key_bytes, "key bytes", None, &mut crc)?
                else {
                    return Err(corrupt(start, "truncated snapshot key"));
                };
                let Some((v, off)) =
                    r.field(base, l.max_value_bytes, "value bytes", None, &mut crc)?
                else {
                    return Err(corrupt(start, "truncated snapshot value"));
                };
                index.apply(3, k, off, v.len() as u64, l)?;
            }
            if !crc != u32::from_le_bytes(h[40..44].try_into().unwrap()) {
                return Err(corrupt(40, "snapshot payload checksum"));
            }
            valid = base;
        }
        while r.pos < len {
            let start = r.pos;
            // A partial marker may be the start of an interrupted append. Only accept that
            // explanation if all available bytes match the expected marker.
            if native && len - start < 4 {
                let mut b = [0; 4];
                let n = (len - start) as usize;
                r.raw(&mut b[..n])?;
                if b[..n] != FRAME.to_le_bytes()[..n] {
                    return Err(corrupt(start, "invalid partial journal marker"));
                }
                break;
            }
            let Some(mark) = r.u32(len)? else {
                break;
            };
            if native && mark != FRAME {
                return Err(corrupt(start, "invalid journal marker"));
            }
            if mark == FRAME {
                let Some(n) = r.u32(len)? else {
                    break;
                };
                let Some(inverse) = r.u32(len)? else {
                    break;
                };
                if inverse != !n {
                    return Err(corrupt(start, "frame length complement"));
                }
                if len - r.pos < (n as u64) + 4 {
                    break;
                }
                let max = add(add(l.max_key_bytes, l.max_value_bytes)?, 9)?;
                limit("frame payload bytes", n as u64, max)?;
                let payload_offset = r.pos;
                let mut bytes = vec![0; n as usize];
                r.raw(&mut bytes)?;
                let stored = r.u32(len)?.unwrap();
                if storage::checksum(&bytes) != stored {
                    return Err(corrupt(start, "journal payload checksum"));
                }
                let (op, k, v) = parse_body(&bytes, l, start)?;
                // The returned value borrows bytes inside the frame. Convert its position
                // relative to that buffer into an absolute file offset for later reads.
                let (off, vlen) = match v {
                    Some(v) => (
                        payload_offset + (v.as_ptr() as usize - bytes.as_ptr() as usize) as u64,
                        v.len() as u64,
                    ),
                    None => (0, 0),
                };
                index.apply(op, k.into(), off, vlen, l)?;
            } else if mark == JOURNAL {
                if r.pos == len {
                    break;
                }
                let mut op = [0];
                r.raw(&mut op)?;
                if !matches!(op[0], 1 | 2) {
                    return Err(corrupt(start, "invalid legacy journal operation"));
                }
                let mut crc = u32::MAX;
                let Some((k, _)) = r.field(len, l.max_key_bytes, "key bytes", None, &mut crc)?
                else {
                    break;
                };
                let (off, n) = if op[0] == 1 {
                    let Some((v, off)) =
                        r.field(len, l.max_value_bytes, "value bytes", None, &mut crc)?
                    else {
                        break;
                    };
                    (off, v.len() as u64)
                } else {
                    (0, 0)
                };
                index.apply(op[0], k, off, n, l)?;
            } else if mark == storage::SNAPSHOT {
                return Err(corrupt(start, "unexpected snapshot marker"));
            } else {
                let mut crc = u32::MAX;
                let Some((k, _)) =
                    r.field(len, l.max_key_bytes, "key bytes", Some(mark), &mut crc)?
                else {
                    break;
                };
                let Some((v, off)) =
                    r.field(len, l.max_value_bytes, "value bytes", None, &mut crc)?
                else {
                    break;
                };
                index.apply(3, k, off, v.len() as u64, l)?;
            }
            // Advance only after a whole record validates. Every early break leaves valid
            // at the last point where a future append can safely resume.
            valid = r.pos;
        }
        let mut count = 0;
        let mut live = 0;
        // Count only the surviving rows. Earlier values of overwritten keys still
        // contribute to file size and record count, but no longer to live data.
        for row in index.rows.iter().flatten() {
            count = add(count, 1)?;
            live = add(live, add(row.key.len() as u64, row.len)?)?;
        }
        limit("entries", count, l.max_entries)?;
        limit("live bytes", live, l.max_live_bytes)?;
        let stats = Statistics {
            format: if native {
                Format::Native
            } else {
                Format::Legacy
            },
            integrity: if len == valid {
                Integrity::Clean
            } else {
                Integrity::RecoverableTail
            },
            entry_count: count,
            distinct_keys: index.keys.len() as u64,
            records: index.records,
            file_bytes: len,
            snapshot_bytes: base,
            journal_bytes: valid - base,
            valid_bytes: valid,
            recoverable_tail_bytes: len - valid,
            live_payload_bytes: live,
        };
        Ok(Self {
            reader: r,
            index: Arc::new(index),
            stats,
        })
    }
    pub(super) fn matching_sizes(&self, key: &str) -> (u64, u64, u64) {
        let Some(ids) = self.index.keys.get(key) else {
            return (0, 0, 0);
        };
        let first = self.index.rows[ids[0]].as_ref().unwrap().len;
        let total = ids
            .iter()
            .map(|i| self.index.rows[*i].as_ref().unwrap().len)
            .sum();
        (ids.len() as u64, first, total)
    }
    pub(super) fn live_key_bytes(&self) -> u64 {
        self.index
            .rows
            .iter()
            .flatten()
            .map(|r| r.key.len() as u64)
            .sum()
    }
    pub(super) fn key_bytes(&self) -> u64 {
        self.index.key_bytes
    }
    pub(super) fn contains(&self, key: &str) -> bool {
        self.index.keys.contains_key(key)
    }
    pub(super) fn into_keys(self) -> Vec<String> {
        self.index
            .rows
            .iter()
            .flatten()
            .map(|row| row.key.clone())
            .collect()
    }
    pub(super) fn values(&mut self) -> Result<Vec<String>> {
        self.index
            .rows
            .iter()
            .flatten()
            .map(|row| self.reader.value(row.offset, row.len))
            .collect()
    }
    pub(super) fn get_all(&mut self, key: &str) -> Result<Vec<String>> {
        let Some(indices) = self.index.keys.get(key) else {
            return Ok(Vec::new());
        };
        indices
            .iter()
            .map(|&i| {
                let row = self.index.rows[i].as_ref().unwrap();
                self.reader.value(row.offset, row.len)
            })
            .collect()
    }
    pub(super) fn get(&mut self, key: &str) -> Result<Option<String>> {
        let Some(indices) = self.index.keys.get(key) else {
            return Ok(None);
        };
        let row = self.index.rows[indices[0]].as_ref().unwrap();
        self.reader.value(row.offset, row.len).map(Some)
    }
    pub(super) fn visit(&mut self, mut f: impl FnMut(&str, &str) -> Result<()>) -> Result<()> {
        for row in self.index.rows.iter().flatten() {
            let value = self.reader.value(row.offset, row.len)?;
            f(&row.key, &value)?;
        }
        Ok(())
    }
    pub(super) fn collect(&mut self) -> Result<Rows> {
        let mut rows = Vec::with_capacity(self.stats.entry_count as usize);
        self.visit(|k, v| {
            rows.push((k.into(), v.into()));
            Ok(())
        })?;
        Ok(rows)
    }
}
fn parse_body<'a>(
    mut b: &'a [u8],
    l: &Limits,
    start: u64,
) -> Result<(u8, &'a str, Option<&'a str>)> {
    let Some((&op, rest)) = b.split_first() else {
        return Err(corrupt(start, "empty frame"));
    };
    b = rest;
    if !matches!(op, 1..=3) {
        return Err(corrupt(start, "unknown frame operation"));
    }
    fn field<'a>(
        b: &mut &'a [u8],
        max: u64,
        resource: &'static str,
        start: u64,
    ) -> Result<&'a str> {
        let (head, rest) = b
            .split_at_checked(4)
            .ok_or_else(|| corrupt(start, "missing field length"))?;
        let n = u32::from_le_bytes(head.try_into().unwrap()) as usize;
        let (text, rest) = rest
            .split_at_checked(n)
            .ok_or_else(|| corrupt(start, "missing field bytes"))?;
        limit(resource, n as u64, max)?;
        *b = rest;
        std::str::from_utf8(text).map_err(|_| corrupt(start, "invalid UTF-8 frame"))
    }
    let k = field(&mut b, l.max_key_bytes, "key bytes", start)?;
    let v = if op == 2 {
        None
    } else {
        Some(field(&mut b, l.max_value_bytes, "value bytes", start)?)
    };
    if !b.is_empty() {
        return Err(corrupt(start, "trailing bytes in frame"));
    }
    Ok((op, k, v))
}

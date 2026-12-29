//! All integers are little endian. Slots live at fixed offsets regardless of
//! page size, so either one can independently bootstrap a damaged peer.
use super::*;
use std::hash::{BuildHasher, RandomState};
use std::io::Read;
pub(super) const SLOT: usize = 4096;
pub(super) const DATA: u64 = 2 * SLOT as u64;
pub(super) const OVERHEAD: usize = 32;
pub(super) fn bad(offset: u64, reason: &'static str) -> Error {
    Error::Corrupt { offset, reason }
}
fn u32at(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}
fn u64at(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}
fn seal(b: &mut [u8]) {
    // The last four bytes hold the checksum of everything before them, including padding.
    // The checksum cannot include itself.
    let n = b.len() - 4;
    let crc = storage::checksum(&b[..n]);
    b[n..].copy_from_slice(&crc.to_le_bytes());
}
fn valid(b: &[u8]) -> bool {
    let n = b.len() - 4;
    storage::checksum(&b[..n]) == u32at(&b[n..])
}
/// The instructions for finding one committed tree. Two copies live at the start of the
/// file. Each has its own generation number and checksum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Meta {
    pub size: usize,
    pub uuid: [u8; 16],
    pub nonce: u64,
    pub generation: u64,
    pub root: u64,
    pub pages: u64,
    pub entries: u64,
    pub free: u64,
}
impl Meta {
    pub fn new(size: usize) -> Self {
        let seed = RandomState::new();
        let mut uuid = [0; 16];
        uuid[..8].copy_from_slice(&seed.hash_one(0u8).to_le_bytes());
        uuid[8..].copy_from_slice(&seed.hash_one(1u8).to_le_bytes());
        Self {
            size,
            uuid,
            nonce: seed.hash_one(2u8),
            generation: 0,
            root: 0,
            pages: 0,
            entries: 0,
            free: 0,
        }
    }
    pub fn encode(&self) -> [u8; SLOT] {
        let mut b = [0; SLOT];
        b[..4].copy_from_slice(&storage::SNAPSHOT.to_le_bytes());
        b[4..8].copy_from_slice(b"INJ4");
        b[8..12].copy_from_slice(&(self.size as u32).to_le_bytes());
        b[12..16].copy_from_slice(&1u32.to_le_bytes());
        b[16..32].copy_from_slice(&self.uuid);
        for (i, x) in [
            self.generation,
            self.root,
            self.pages,
            self.entries,
            self.free,
            self.nonce,
        ]
        .iter()
        .enumerate()
        {
            b[32 + i * 8..40 + i * 8].copy_from_slice(&x.to_le_bytes());
        }
        seal(&mut b);
        b
    }
    fn decode(b: &[u8]) -> Option<Self> {
        if b[..4] != storage::SNAPSHOT.to_le_bytes()
            || &b[4..8] != b"INJ4"
            || !valid(b)
            || u32at(&b[12..]) != 1
        {
            return None;
        }
        let m = Self {
            size: u32at(&b[8..]) as usize,
            uuid: b[16..32].try_into().unwrap(),
            nonce: u64at(&b[72..]),
            generation: u64at(&b[32..]),
            root: u64at(&b[40..]),
            pages: u64at(&b[48..]),
            entries: u64at(&b[56..]),
            free: u64at(&b[64..]),
        };
        if !matches!(m.size, 4096 | 8192 | 16384)
            || m.pages > (u64::MAX - DATA) / m.size as u64
            || m.root > m.pages
            || m.free > m.pages
            || (m.root == 0) != (m.entries == 0)
        {
            return None;
        }
        Some(m)
    }
    /// Read both root slots under the lock. Return the chosen metadata and the slot that
    /// must be preserved while the next version is written.
    pub fn read(
        f: &mut File,
        path: &Path,
        saved: &mut Vec<u8>,
        previous: Option<(Self, usize)>,
    ) -> Result<(Self, usize)> {
        let mut b = [0; 2 * SLOT];
        let len = f.metadata().map_err(|e| ioerr("read size", path, e))?.len();
        if len < DATA {
            return Err(bad(0, "truncated INJ4 slots"));
        }
        f.read_exact(&mut b)
            .map_err(|e| ioerr("read slots", path, e))?;
        // A byte-for-byte match under the file lock lets us reuse both
        // validated checksums. Never rely on mtime or file length alone.
        if let Some((m, slot)) = previous {
            if b.as_slice() == saved.as_slice() && m.bytes() <= len {
                return Ok((m, slot));
            }
        }
        let a = Self::decode(&b[..SLOT]);
        let z = Self::decode(&b[SLOT..]);
        // A torn slot may be unusable. If both decode, check that they describe the same
        // file before comparing their commit numbers.
        let m = match (a, z) {
            (None, None) => return Err(bad(0, "no valid INJ4 slot")),
            (Some(x), None) | (None, Some(x)) => x,
            (Some(x), Some(y)) => {
                if x.uuid != y.uuid || x.size != y.size || (x.generation == y.generation && x != y)
                {
                    return Err(bad(0, "inconsistent slots"));
                }
                if x.generation >= y.generation { x } else { y }
            }
        };
        // A file can extend beyond the selected commit after an interrupted write. Only a
        // file shorter than the committed extent is truncated.
        if m.bytes() > len {
            return Err(bad(len, "truncated INJ4 pages"));
        }
        saved.clear();
        saved.extend_from_slice(&b);
        // Even when a header is damaged, preserve the surviving slot
        // until the next root has been completely synced.
        let active = if a == Some(m) && z == Some(m) {
            (m.generation % 2) as usize
        } else {
            usize::from(a != Some(m))
        };
        Ok((m, active))
    }
    pub fn bytes(&self) -> u64 {
        DATA + self.pages * self.size as u64
    }
    /// Convert a one-based page ID to a byte position. Page 1 starts immediately after the
    /// two root slots. Zero is reserved for a missing link.
    pub fn offset(&self, id: u64) -> Result<u64> {
        if id == 0 || id > self.pages {
            return Err(bad(0, "page id out of range"));
        }
        Ok(DATA + (id - 1) * self.size as u64)
    }
    pub fn max_key(&self) -> usize {
        self.size / 4 - 32
    }
    pub fn chunk(&self) -> usize {
        // Each overflow page also needs eight bytes for the link to the next chunk.
        self.size - OVERHEAD - 8
    }
    pub fn inline(&self) -> usize {
        self.size / 8
    }
}
/// A leaf value. Small values live in `inline`. Larger ones store the ID of the first
/// overflow page in `head` and keep the full byte length in `len`.
#[derive(Clone, Debug)]
pub(super) struct Cell {
    pub kind: u8,
    pub len: u32,
    pub head: u64,
    pub inline: Vec<u8>,
}
pub(super) type Links = Vec<(String, u64)>;
/// The four page layouts. The tag in the encoded header determines which layout to read.
#[derive(Clone, Debug)]
pub(super) enum Node {
    /// Sorted keys paired with their stored values.
    Leaf(Vec<(String, Cell)>),
    /// Sorted maximum keys paired with the corresponding child IDs.
    Branch(Links),
    /// Next overflow page ID and this chunk of a large value.
    Blob(u64, Vec<u8>),
    /// Next list page ID and a group of reusable page IDs.
    Free(u64, Vec<u64>),
}
pub(super) trait Item {
    fn weight(&self) -> usize;
}
impl Item for Cell {
    fn weight(&self) -> usize {
        13 + self.inline.len()
    }
}
impl Item for u64 {
    fn weight(&self) -> usize {
        8
    }
}
pub(super) fn weight<T: Item>(item: &(String, T)) -> usize {
    2 + item.0.len() + item.1.weight()
}
fn key(out: &mut Vec<u8>, k: &str) {
    out.extend_from_slice(&(k.len() as u16).to_le_bytes());
    out.extend_from_slice(k.as_bytes());
}
fn num(out: &mut Vec<u8>, n: u64) {
    out.extend_from_slice(&n.to_le_bytes())
}
/// A shrinking slice of unread page data. `off` tracks the corresponding file position for
/// error messages.
struct Cursor<'a> {
    b: &'a [u8],
    off: u64,
}
impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.b.len() < n {
            return Err(bad(self.off, "short page field"));
        }
        let (a, b) = self.b.split_at(n);
        self.b = b;
        self.off += n as u64;
        Ok(a)
    }
    fn id(&mut self, m: &Meta, nullable: bool) -> Result<u64> {
        let id = u64at(self.take(8)?);
        if (!nullable && id == 0) || id > m.pages {
            return Err(bad(self.off, "bad page reference"));
        }
        Ok(id)
    }
    fn key(&mut self, m: &Meta) -> Result<String> {
        let len = u16::from_le_bytes(self.take(2)?.try_into().unwrap()) as usize;
        if len > m.max_key() {
            return Err(bad(self.off, "key too large"));
        }
        let s = self.take(len)?;
        Ok(std::str::from_utf8(s)
            .map_err(|_| bad(self.off, "invalid key UTF-8"))?
            .to_owned())
    }
}
impl Node {
    pub fn encode(&self, m: &Meta, id: u64) -> Result<Vec<u8>> {
        let mut b = Vec::with_capacity(m.size);
        b.resize(OVERHEAD - 4, 0);
        let (kind, count) = match self {
            Self::Leaf(rows) => {
                for (k, v) in rows {
                    key(&mut b, k);
                    b.push(v.kind);
                    b.extend_from_slice(&v.len.to_le_bytes());
                    num(&mut b, v.head);
                    b.extend_from_slice(&v.inline);
                }
                (1, rows.len())
            }
            Self::Branch(rows) => {
                for (k, id) in rows {
                    key(&mut b, k);
                    num(&mut b, *id)
                }
                (2, rows.len())
            }
            Self::Blob(next, data) => {
                num(&mut b, *next);
                b.extend_from_slice(data);
                (3, data.len())
            }
            Self::Free(next, ids) => {
                num(&mut b, *next);
                for id in ids {
                    num(&mut b, *id)
                }
                (4, ids.len())
            }
        };
        if b.len() > m.size - 4 || count == 0 {
            return Err(Error::InvalidConfig("empty or oversized page"));
        }
        let used = b.len() as u32;
        b[0] = kind;
        b[2..4].copy_from_slice(&(count as u16).to_le_bytes());
        b[4..8].copy_from_slice(&used.to_le_bytes());
        b[8..16].copy_from_slice(&id.to_le_bytes());
        b[16..24].copy_from_slice(&m.generation.to_le_bytes());
        b.resize(m.size, 0);
        seal(&mut b);
        Ok(b)
    }
    pub fn decode(m: &Meta, id: u64, b: &[u8]) -> Result<Self> {
        let off = m.offset(id)?;
        // An unchanged subtree can legitimately come from an older generation. A page from
        // a later one cannot belong to this root.
        if !valid(b) || u64at(&b[8..]) != id || u64at(&b[16..]) > m.generation {
            return Err(bad(off, "bad page checksum, identity or generation"));
        }
        let n = u16::from_le_bytes(b[2..4].try_into().unwrap()) as usize;
        let end = u32at(&b[4..]) as usize;
        if n == 0 || !(OVERHEAD - 4..=m.size - 4).contains(&end) {
            return Err(bad(off, "invalid page header"));
        }
        // Leave out both the fixed header and unused padding. All subsequent reads are
        // bounded by the encoded payload length.
        let mut c = Cursor {
            b: &b[OVERHEAD - 4..end],
            off: off + OVERHEAD as u64 - 4,
        };
        let page = match b[0] {
            1 => {
                let mut rows = Vec::new();
                for _ in 0..n {
                    let key = c.key(m)?;
                    let kind = c.take(1)?[0];
                    let len = u32at(c.take(4)?);
                    let head = c.id(m, true)?;
                    // The size determines whether a value must be inline. A conflicting
                    // pointer would make the reader interpret the following bytes in the
                    // wrong layout.
                    if kind > 1 || (head == 0) != (len as usize <= m.inline()) {
                        return Err(bad(off, "invalid value pointer"));
                    }
                    let inline = if head == 0 {
                        c.take(len as usize)?.to_vec()
                    } else {
                        vec![]
                    };
                    rows.push((
                        key,
                        Cell {
                            kind,
                            len,
                            head,
                            inline,
                        },
                    ));
                }
                if rows.windows(2).any(|r| r[0].0 >= r[1].0) {
                    return Err(bad(off, "unordered leaf"));
                }
                Self::Leaf(rows)
            }
            2 => {
                let mut links = Vec::new();
                for _ in 0..n {
                    links.push((c.key(m)?, c.id(m, false)?));
                }
                if links.windows(2).any(|r| r[0].0 >= r[1].0) {
                    return Err(bad(off, "unordered branch"));
                }
                Self::Branch(links)
            }
            3 => Self::Blob(c.id(m, true)?, c.take(n)?.to_vec()),
            4 => {
                let next = c.id(m, true)?;
                let mut ids = Vec::new();
                for _ in 0..n {
                    ids.push(c.id(m, false)?);
                }
                Self::Free(next, ids)
            }
            _ => return Err(bad(off, "invalid page type")),
        };
        // Even with a valid checksum, a wrong item count can leave unparsed bytes. Require
        // the declared count and payload length to agree.
        if !c.b.is_empty() {
            return Err(bad(off, "trailing page payload"));
        }
        Ok(page)
    }
}

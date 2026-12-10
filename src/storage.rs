//! Legacy records, checksummed commits, and checksummed snapshots.

use crate::shard::TErrors;
use std::collections::{HashMap, hash_map::Entry};
use std::io::{Seek, SeekFrom, Write};

const JOURNAL: u32 = u32::MAX;
const FRAME: u32 = u32::MAX - 1;
pub(crate) const SNAPSHOT: u32 = u32::MAX - 2;
const UPSERT: u8 = 1;
const DELETE: u8 = 2;
const INSERT: u8 = 3;
const SNAPSHOT_MAGIC: [u8; 4] = *b"INJ2";

pub(crate) enum Change<'a> {
    Insert(&'a str, &'a str),
    Upsert(&'a str, &'a str),
    Delete(&'a str),
}

impl Change<'_> {
    pub(crate) fn encode(&self) -> Result<Vec<u8>, TErrors> {
        let mut payload = Vec::new();
        match self {
            Self::Insert(key, value) => {
                payload.push(INSERT);
                put_field(&mut payload, key)?;
                put_field(&mut payload, value)?;
            }
            Self::Upsert(key, value) => {
                payload.push(UPSERT);
                put_field(&mut payload, key)?;
                put_field(&mut payload, value)?;
            }
            Self::Delete(key) => {
                payload.push(DELETE);
                put_field(&mut payload, key)?;
            }
        }
        let len = u32::try_from(payload.len()).map_err(|_| TErrors::WriteBytesError)?;
        let mut bytes = Vec::with_capacity(payload.len() + 16);
        bytes.extend_from_slice(&FRAME.to_le_bytes());
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(&(!len).to_le_bytes());
        bytes.extend_from_slice(&payload);
        bytes.extend_from_slice(&checksum(&payload).to_le_bytes());
        Ok(bytes)
    }

    pub(crate) fn apply(&self, pairs: &mut Vec<(String, String)>) {
        match self {
            Self::Insert(key, value) => pairs.push(((*key).into(), (*value).into())),
            Self::Upsert(key, value) => {
                if let Some((_, existing)) = pairs.iter_mut().find(|(k, _)| k.as_str() == *key) {
                    *existing = (*value).into();
                } else {
                    pairs.push(((*key).into(), (*value).into()));
                }
            }
            Self::Delete(key) => pairs.retain(|(k, _)| k.as_str() != *key),
        }
    }
}

fn field_len(field: &str) -> Result<[u8; 4], TErrors> {
    let len = u32::try_from(field.len()).map_err(|_| TErrors::WriteBytesError)?;
    if len >= SNAPSHOT {
        return Err(TErrors::WriteBytesError);
    }
    Ok(len.to_le_bytes())
}

fn put_field(out: &mut Vec<u8>, field: &str) -> Result<(), TErrors> {
    out.extend_from_slice(&field_len(field)?);
    out.extend_from_slice(field.as_bytes());
    Ok(())
}

fn take<'a>(input: &mut &'a [u8], count: usize) -> Option<&'a [u8]> {
    let (head, rest) = input.split_at_checked(count)?;
    *input = rest;
    Some(head)
}

fn length(input: &mut &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(take(input, 4)?.try_into().ok()?))
}

fn field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let count = length(input)?;
    take(input, count as usize)
}

// An incomplete final frame is recoverable. A fully present header or
// payload that fails validation is corruption, not a tail we may discard.
fn next_change<'a>(input: &mut &'a [u8]) -> Result<Option<Change<'a>>, TErrors> {
    let Some(prefix) = length(input) else {
        return Ok(None);
    };
    if prefix == FRAME {
        let Some(len) = length(input) else {
            return Ok(None);
        };
        let Some(inverse) = length(input) else {
            return Ok(None);
        };
        if inverse != !len {
            return Err(TErrors::CorruptData);
        }
        let Some(payload) = take(input, len as usize) else {
            return Ok(None);
        };
        let Some(stored_crc) = length(input) else {
            return Ok(None);
        };
        if stored_crc != checksum(payload) {
            return Err(TErrors::CorruptData);
        }
        let mut body = payload;
        let change = parse_payload(&mut body, true)?.ok_or(TErrors::CorruptData)?;
        if !body.is_empty() {
            return Err(TErrors::CorruptData);
        }
        return Ok(Some(change));
    }
    if prefix == JOURNAL {
        return parse_payload(input, false);
    }
    if prefix == SNAPSHOT {
        return Err(TErrors::CorruptData);
    }
    let Some(key) = take(input, prefix as usize) else {
        return Ok(None);
    };
    let Some(value) = field(input) else {
        return Ok(None);
    };
    Ok(Some(Change::Insert(text(key)?, text(value)?)))
}

fn text(bytes: &[u8]) -> Result<&str, TErrors> {
    std::str::from_utf8(bytes).map_err(|_| TErrors::CorruptData)
}

fn parse_payload<'a>(
    input: &mut &'a [u8],
    allow_insert: bool,
) -> Result<Option<Change<'a>>, TErrors> {
    let Some(op) = take(input, 1).map(|b| b[0]) else {
        return Ok(None);
    };
    if !(op == UPSERT || op == DELETE || (allow_insert && op == INSERT)) {
        return Err(TErrors::CorruptData);
    }
    let Some(key) = field(input) else {
        return Ok(None);
    };
    if op == DELETE {
        return Ok(Some(Change::Delete(text(key)?)));
    }
    let Some(value) = field(input) else {
        return Ok(None);
    };
    if op == INSERT {
        return Ok(Some(Change::Insert(text(key)?, text(value)?)));
    }
    Ok(Some(Change::Upsert(text(key)?, text(value)?)))
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut x = i as u32;
        let mut j = 0;
        while j < 8 {
            x = if x & 1 == 1 {
                (x >> 1) ^ 0xEDB8_8320
            } else {
                x >> 1
            };
            j += 1;
        }
        table[i] = x;
        i += 1;
    }
    table
}
const CRC_TABLE: [u32; 256] = crc_table();

fn crc_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC_TABLE[((crc as u8) ^ byte) as usize];
    }
    crc
}
fn checksum(bytes: &[u8]) -> u32 {
    !crc_update(u32::MAX, bytes)
}

pub(crate) const SNAPSHOT_HEADER: usize = 4 + 4 + 16 + 8 + 8 + 4 + 4;

/// Writes a native snapshot. The header checksum protects its extent and
/// generation; a separate checksum protects the full legacy-encoded payload.
pub(crate) fn write_snapshot(
    writer: &mut (impl Write + Seek),
    pairs: &[(String, String)],
    legacy: bool,
) -> Result<(), TErrors> {
    if !legacy {
        writer
            .write_all(&[0; SNAPSHOT_HEADER])
            .map_err(|_| TErrors::WriteBytesError)?;
    }
    let mut size = 0u64;
    let mut crc = u32::MAX;
    for (key, value) in pairs {
        for value in [key, value] {
            let len = field_len(value)?;
            writer
                .write_all(&len)
                .and_then(|_| writer.write_all(value.as_bytes()))
                .map_err(|_| TErrors::WriteBytesError)?;
            if !legacy {
                size += 4 + value.len() as u64;
                crc = crc_update(crc_update(crc, &len), value.as_bytes());
            }
        }
    }
    if !legacy {
        use std::hash::{BuildHasher, RandomState};
        let random = RandomState::new();
        let mut header = Vec::with_capacity(SNAPSHOT_HEADER);
        header.extend_from_slice(&SNAPSHOT.to_le_bytes());
        header.extend_from_slice(&SNAPSHOT_MAGIC);
        header.extend_from_slice(&random.hash_one(0u8).to_le_bytes());
        header.extend_from_slice(&random.hash_one(1u8).to_le_bytes());
        header.extend_from_slice(&size.to_le_bytes());
        header.extend_from_slice(&(!size).to_le_bytes());
        header.extend_from_slice(&(!crc).to_le_bytes());
        header.extend_from_slice(&checksum(&header).to_le_bytes());
        writer
            .seek(SeekFrom::Start(0))
            .and_then(|_| writer.write_all(&header))
            .map_err(|_| TErrors::WriteBytesError)?;
    }
    Ok(())
}

fn snapshot_payload(bytes: &[u8]) -> Result<Option<(&[u8], &[u8])>, TErrors> {
    let marker = bytes.get(..4) == Some(&SNAPSHOT.to_le_bytes());
    let magic = bytes.get(4..8) == Some(&SNAPSHOT_MAGIC);
    if !marker && !magic {
        return Ok(None);
    }
    if !marker || !magic {
        return Err(TErrors::CorruptData);
    }
    let Some((header, remaining)) = bytes.split_at_checked(SNAPSHOT_HEADER) else {
        return Err(TErrors::CorruptData);
    };
    let slice = |a, b| header.get(a..b).ok_or(TErrors::CorruptData);
    let stored = u32::from_le_bytes(slice(44, 48)?.try_into().unwrap());
    if checksum(&header[..44]) != stored {
        return Err(TErrors::CorruptData);
    }
    let size = u64::from_le_bytes(slice(24, 32)?.try_into().unwrap());
    let inverse = u64::from_le_bytes(slice(32, 40)?.try_into().unwrap());
    if inverse != !size {
        return Err(TErrors::CorruptData);
    }
    let size = usize::try_from(size).map_err(|_| TErrors::CorruptData)?;
    let (payload, tail) = remaining
        .split_at_checked(size)
        .ok_or(TErrors::CorruptData)?;
    let crc = u32::from_le_bytes(slice(40, 44)?.try_into().unwrap());
    if checksum(payload) != crc {
        return Err(TErrors::CorruptData);
    }
    Ok(Some((payload, tail)))
}

type Pairs = Vec<(String, String)>;

pub(crate) fn replay(bytes: &[u8]) -> Result<(Pairs, u64, u64), TErrors> {
    let native = snapshot_payload(bytes)?;
    let (mut input, tail) = native.unwrap_or((bytes, &[]));
    let base_len = native.map_or(0, |(payload, _)| SNAPSHOT_HEADER + payload.len());
    let mut in_snapshot = native.is_some();
    let mut valid = 0;
    // Borrow text from the read buffer while replaying; allocate strings only
    // for the final live records. Track duplicates to preserve legacy order
    // and the existing first-update / delete-all behavior.
    let mut entries = Vec::<Option<(&str, &str)>>::new();
    let mut first = HashMap::new();
    let mut duplicates = HashMap::<&str, Vec<usize>>::new();
    loop {
        if input.is_empty() {
            if !in_snapshot {
                break;
            }
            in_snapshot = false;
            valid = base_len;
            input = tail;
            if input.is_empty() {
                break;
            }
        }
        if native.is_some() && !in_snapshot {
            let prefix = FRAME.to_le_bytes();
            let seen = input.len().min(prefix.len());
            if input[..seen] != prefix[..seen] {
                return Err(TErrors::CorruptData);
            }
        }
        let Some(change) = next_change(&mut input)? else {
            if in_snapshot {
                return Err(TErrors::CorruptData);
            }
            break;
        };
        if in_snapshot && !matches!(change, Change::Insert(..)) {
            return Err(TErrors::CorruptData);
        }
        match change {
            Change::Insert(key, value) => {
                let index = entries.len();
                match first.entry(key) {
                    Entry::Vacant(slot) => {
                        slot.insert(index);
                    }
                    Entry::Occupied(_) => duplicates.entry(key).or_default().push(index),
                }
                entries.push(Some((key, value)));
            }
            Change::Upsert(key, value) => {
                let index = *first.entry(key).or_insert(entries.len());
                if index == entries.len() {
                    entries.push(Some((key, value)));
                } else {
                    entries[index] = Some((key, value));
                }
            }
            Change::Delete(key) => {
                if let Some(index) = first.remove(key) {
                    entries[index] = None;
                }
                if let Some(indices) = duplicates.remove(key) {
                    for index in indices {
                        entries[index] = None;
                    }
                }
            }
        }
        if !in_snapshot {
            valid = bytes.len() - input.len();
        }
    }
    Ok((
        entries
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
        valid as u64,
        base_len as u64,
    ))
}

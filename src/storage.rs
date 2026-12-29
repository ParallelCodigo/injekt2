//! Legacy records, checksummed commits, and checksummed snapshots.

use crate::shard::TErrors;
use std::collections::{HashMap, hash_map::Entry};
use std::io::{Seek, SeekFrom, Write};

// These three prefixes are reserved. Ordinary records begin with a key length, so a length
// must never equal one of these markers.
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
    /// Encode one INJ2 append record. The operation byte says how to apply the following
    /// key and optional value during replay.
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
        // The frame adds four 4-byte words around the payload. The marker identifies the
        // format, the length and its complement guard the boundary, and the checksum covers
        // the edit.
        let mut bytes = Vec::with_capacity(payload.len() + 16);
        bytes.extend_from_slice(&FRAME.to_le_bytes());
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(&(!len).to_le_bytes());
        bytes.extend_from_slice(&payload);
        bytes.extend_from_slice(&checksum(&payload).to_le_bytes());
        Ok(bytes)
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

/// Borrow the next `count` bytes and advance the caller’s slice. Returning `None` lets the
/// caller distinguish a short input from a complete but invalid field.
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
        // A frame contains exactly one edit. Leftover bytes mean its declared size and its
        // contents disagree.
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

pub(crate) fn crc_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC_TABLE[((crc as u8) ^ byte) as usize];
    }
    crc
}
pub(crate) fn checksum(bytes: &[u8]) -> u32 {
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
    // Leave space for the native header. Streaming the rows gives us the final length and
    // checksum without holding a second copy of the entire snapshot.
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
        // A new identifier distinguishes this snapshot from an older one, even if both
        // occupy the same number of bytes.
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

/// Separate a validated native snapshot from the journal bytes that follow it. A file with
/// neither native marker is passed to the legacy reader.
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

/// Reconstruct ordered rows from the file. The other two results are the number of valid
/// bytes and the end of the base snapshot. A legacy file has no native base.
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
            // The snapshot was checksummed as a unit. From here on each journal frame must
            // prove its own integrity before it counts as committed.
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
            // A snapshot has an exact length, so a short record inside it is damage. Only
            // the final append can be incomplete after an interrupted write.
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
                    // Keep row positions stable while removing this key. The final
                    // flatten() skips these holes and preserves the order of the remaining
                    // rows.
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

/// Parse only checksummed native append frames, validating the whole supplied
/// tail before the caller applies any of them. A torn final frame is ignored.
pub(crate) fn parse_journal_tail(bytes: &[u8]) -> Result<(Vec<Change<'_>>, u64), TErrors> {
    let mut input = bytes;
    let mut valid = 0;
    let mut changes = Vec::new();
    while !input.is_empty() {
        let prefix = FRAME.to_le_bytes();
        let seen = input.len().min(4);
        if input[..seen] != prefix[..seen] {
            return Err(TErrors::CorruptData);
        }
        let Some(change) = next_change(&mut input)? else {
            break;
        };
        changes.push(change);
        valid = bytes.len() - input.len();
    }
    Ok((changes, valid as u64))
}

// The polynomial operator for zlib-compatible CRC-32 concatenation.
fn gf_times(matrix: &[u32; 32], mut v: u32) -> u32 {
    let mut sum = 0;
    let mut i = 0;
    while v != 0 {
        if v & 1 != 0 {
            sum ^= matrix[i];
        }
        v >>= 1;
        i += 1;
    }
    sum
}
fn gf_square(m: &[u32; 32]) -> [u32; 32] {
    std::array::from_fn(|i| gf_times(m, m[i]))
}
fn combine_crc(mut left: u32, right: u32, mut len: u64) -> u32 {
    if len == 0 {
        return left;
    }
    let mut odd = [0; 32];
    odd[0] = 0xEDB88320;
    for (i, x) in odd.iter_mut().enumerate().skip(1) {
        *x = 1 << (i - 1);
    }
    let mut even = gf_square(&odd);
    odd = gf_square(&even);
    loop {
        even = gf_square(&odd);
        if len & 1 != 0 {
            left = gf_times(&even, left);
        }
        len >>= 1;
        if len == 0 {
            break;
        }
        odd = gf_square(&even);
        if len & 1 != 0 {
            left = gf_times(&odd, left);
        }
        len >>= 1;
        if len == 0 {
            break;
        }
    }
    left ^ right
}
const CHUNK_LIMIT: usize = 4 * 1024 * 1024;
const PARALLEL_THRESHOLD: usize = 16 * 1024 * 1024;
fn encode_chunk(
    pairs: &[(String, String)],
    size: usize,
    legacy: bool,
) -> Result<(Vec<u8>, u32), TErrors> {
    let mut bytes = Vec::with_capacity(size);
    for (k, v) in pairs {
        put_field(&mut bytes, k)?;
        put_field(&mut bytes, v)?;
    }
    let crc = if legacy { 0 } else { checksum(&bytes) };
    Ok((bytes, crc))
}
/// Ordered serialization in waves of up to four workers, each with at most
/// 4 MiB of encoded data. Oversized records use the streaming fallback.
pub(crate) fn write_snapshot_bounded(
    writer: &mut (impl Write + Seek),
    pairs: &[(String, String)],
    legacy: bool,
) -> Result<(), TErrors> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(4);
    if workers < 2 {
        return write_snapshot(writer, pairs, legacy);
    }
    let mut total = 0usize;
    for (k, v) in pairs {
        let _ = field_len(k)?;
        let _ = field_len(v)?;
        let size = 8usize
            .checked_add(k.len())
            .and_then(|n| n.checked_add(v.len()))
            .ok_or(TErrors::WriteBytesError)?;
        if size > CHUNK_LIMIT {
            return write_snapshot(writer, pairs, legacy);
        }
        total = total.checked_add(size).ok_or(TErrors::WriteBytesError)?;
    }
    if total < PARALLEL_THRESHOLD {
        return write_snapshot(writer, pairs, legacy);
    }
    write_parallel(writer, pairs, legacy, workers, total)
}
fn write_parallel(
    writer: &mut (impl Write + Seek),
    pairs: &[(String, String)],
    legacy: bool,
    workers: usize,
    total: usize,
) -> Result<(), TErrors> {
    if !legacy {
        writer
            .write_all(&[0; SNAPSHOT_HEADER])
            .map_err(|_| TErrors::WriteBytesError)?;
    }
    let mut pos = 0;
    let mut crc = 0;
    while pos < pairs.len() {
        let mut chunks = Vec::with_capacity(workers);
        for _ in 0..workers {
            if pos == pairs.len() {
                break;
            }
            let start = pos;
            let mut size = 0;
            while pos < pairs.len() {
                let (k, v) = &pairs[pos];
                let n = 8 + k.len() + v.len();
                if size + n > CHUNK_LIMIT {
                    break;
                }
                size += n;
                pos += 1;
            }
            if pos == start {
                return Err(TErrors::WriteBytesError);
            }
            chunks.push((&pairs[start..pos], size));
        }
        std::thread::scope(|scope| -> Result<(), TErrors> {
            let tasks: Vec<_> = chunks
                .into_iter()
                .map(|(rows, size)| scope.spawn(move || encode_chunk(rows, size, legacy)))
                .collect();
            // Workers can finish in any order. Join in input order so the bytes on disk,
            // duplicate-key behavior and combined checksum match the sequential writer.
            for task in tasks {
                let (bytes, part_crc) = task.join().map_err(|_| TErrors::WriteBytesError)??;
                writer
                    .write_all(&bytes)
                    .map_err(|_| TErrors::WriteBytesError)?;
                if !legacy {
                    crc = combine_crc(crc, part_crc, bytes.len() as u64);
                }
            }
            Ok(())
        })?;
    }
    if !legacy {
        use std::hash::{BuildHasher, RandomState};
        let random = RandomState::new();
        let size = total as u64;
        let mut header = Vec::with_capacity(SNAPSHOT_HEADER);
        header.extend_from_slice(&SNAPSHOT.to_le_bytes());
        header.extend_from_slice(&SNAPSHOT_MAGIC);
        header.extend_from_slice(&random.hash_one(0u8).to_le_bytes());
        header.extend_from_slice(&random.hash_one(1u8).to_le_bytes());
        header.extend_from_slice(&size.to_le_bytes());
        header.extend_from_slice(&(!size).to_le_bytes());
        header.extend_from_slice(&crc.to_le_bytes());
        header.extend_from_slice(&checksum(&header).to_le_bytes());
        writer
            .seek(SeekFrom::Start(0))
            .and_then(|_| writer.write_all(&header))
            .map_err(|_| TErrors::WriteBytesError)?;
    }
    Ok(())
}
#[cfg(test)]
mod optimization_tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn crc_combine_matches_stream() {
        for a in [b"".as_slice(), b"abc", b"longer input"] {
            for b in [b"".as_slice(), b"def", b"another segment"] {
                assert_eq!(
                    combine_crc(checksum(a), checksum(b), b.len() as u64),
                    checksum(&[a, b].concat())
                );
            }
        }
    }
    #[test]
    fn parallel_snapshot_exact_payload() {
        let pairs: Vec<_> = (0..40)
            .map(|i| (format!("key{i}"), "é".repeat(130000)))
            .collect();
        let total: usize = pairs.iter().map(|(k, v)| 8 + k.len() + v.len()).sum();
        for legacy in [false, true] {
            let mut a = Cursor::new(Vec::new());
            let mut b = Cursor::new(Vec::new());
            write_snapshot(&mut a, &pairs, legacy).unwrap();
            write_parallel(&mut b, &pairs, legacy, 4, total).unwrap();
            let (a, b) = (a.into_inner(), b.into_inner());
            let offset = if legacy { 0 } else { SNAPSHOT_HEADER };
            assert_eq!(&a[offset..], &b[offset..]);
            assert_eq!(replay(&b).unwrap().0, pairs);
        }
    }
}

#[cfg(test)]
#[test]
#[ignore]
fn benchmark_snapshot_serialization() {
    use std::{
        fs,
        io::BufWriter,
        time::{Instant, SystemTime, UNIX_EPOCH},
    };
    let path = std::env::temp_dir().join(format!(
        "injekt-serialize-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    for n in [16000usize, 64000] {
        let pairs: Vec<_> = (0..n)
            .map(|i| (format!("key{i:08}"), "x".repeat(1024)))
            .collect();
        let total: usize = pairs.iter().map(|(k, v)| 8 + k.len() + v.len()).sum();
        let mut times = [vec![], vec![]];
        for rep in 0..6 {
            for mode in [rep % 2, 1 - rep % 2] {
                let p = path.join(format!("{n}-{rep}-{mode}.dat"));
                let t = Instant::now();
                let mut writer = BufWriter::new(fs::File::create_new(&p).unwrap());
                if mode == 0 {
                    write_snapshot(&mut writer, &pairs, false).unwrap();
                } else {
                    write_snapshot_bounded(&mut writer, &pairs, false).unwrap();
                }
                writer.flush().unwrap();
                writer.get_ref().sync_all().unwrap();
                drop(writer);
                let ms = t.elapsed().as_secs_f64() * 1000.;
                let bytes = fs::read(&p).unwrap();
                assert_eq!(replay(&bytes).unwrap().0, pairs);
                fs::remove_file(p).unwrap();
                if rep > 0 {
                    times[mode].push(ms);
                }
            }
        }
        for x in &mut times {
            x.sort_by(f64::total_cmp);
        }
        println!(
            "SNAPSHOT payload={total} workers={} sequential {:.3} ms adaptive {:.3} ms",
            std::thread::available_parallelism().unwrap(),
            times[0][2],
            times[1][2]
        );
    }
    fs::remove_dir_all(path).unwrap();
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod storage_tests;

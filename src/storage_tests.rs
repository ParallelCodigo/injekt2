//! White-box storage tests, independent wire-format fixtures and deterministic fuzzing.
use super::*;
use std::io::{self, Cursor, Seek, SeekFrom, Write};

fn rows() -> Vec<(String, String)> {
    vec![
        ("dup".into(), "first".into()),
        ("".into(), "".into()),
        ("dup".into(), "second".into()),
        ("é😀\0".into(), "\n\t値".into()),
    ]
}
fn snapshot(rows: &[(String, String)]) -> Vec<u8> {
    let mut c = Cursor::new(Vec::new());
    write_snapshot(&mut c, rows, false).unwrap();
    c.into_inner()
}
fn independent_crc(b: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &x in b {
        crc ^= x as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb88320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
fn fixture_frame(body: &[u8]) -> Vec<u8> {
    let n = body.len() as u32;
    let mut f = vec![];
    f.extend_from_slice(&0xfffffffeu32.to_le_bytes());
    f.extend_from_slice(&n.to_le_bytes());
    f.extend_from_slice(&(!n).to_le_bytes());
    f.extend_from_slice(body);
    f.extend_from_slice(&independent_crc(body).to_le_bytes());
    f
}
fn frame() -> Vec<u8> {
    fixture_frame(b"\x01\x03\0\0\0dup\x03\0\0\0new")
}
fn bad(bytes: &[u8]) {
    assert!(
        matches!(replay(bytes), Err(TErrors::CorruptData)),
        "accepted invalid fixture: {bytes:02x?}"
    );
}
#[test]
fn crc_standard_vectors() {
    assert_eq!(checksum(b""), 0);
    assert_eq!(checksum(b"123456789"), 0xcbf43926);
    assert_eq!(
        checksum(b"The quick brown fox jumps over the lazy dog"),
        0x414fa339
    );
    for n in 0..256 {
        let b: Vec<_> = (0..n).map(|i| (i * 31 + 7) as u8).collect();
        assert_eq!(checksum(&b), independent_crc(&b));
    }
}
#[test]
fn independent_frame_encoding() {
    assert_eq!(Change::Upsert("dup", "new").encode().unwrap(), frame());
    let mut b = snapshot(&rows());
    b.extend(frame());
    let r = replay(&b).unwrap();
    assert_eq!(r.0[0], ("dup".into(), "new".into()));
    assert_eq!(r.0[2].1, "second");
    assert_eq!(r.1, b.len() as u64);
}
#[test]
fn every_byte_of_native_snapshot_is_checksummed() {
    let data = snapshot(&rows());
    for i in 0..data.len() {
        for bit in 0..8 {
            let mut b = data.clone();
            b[i] ^= 1 << bit;
            bad(&b);
        }
    }
}
#[test]
fn every_byte_of_complete_frame_detects_bit_flip() {
    let base = snapshot(&rows());
    let f = frame();
    for i in 0..f.len() {
        for bit in 0..8 {
            let mut b = base.clone();
            let mut corrupt = f.clone();
            corrupt[i] ^= 1 << bit;
            b.extend(corrupt);
            bad(&b);
        }
    }
}
#[test]
fn every_torn_frame_boundary_recovers_exact_prefix() {
    let mut base = snapshot(&rows());
    base.extend(Change::Insert("committed", "yes").encode().unwrap());
    let model = replay(&base).unwrap().0;
    for f in [
        frame(),
        Change::Delete("dup").encode().unwrap(),
        Change::Insert("🙂", "a\0b").encode().unwrap(),
    ] {
        for cut in 0..f.len() {
            let mut b = base.clone();
            b.extend_from_slice(&f[..cut]);
            let r = replay(&b).unwrap();
            assert_eq!(r.0, model);
            assert_eq!(r.1, base.len() as u64);
            let (changes, valid) = parse_journal_tail(&f[..cut]).unwrap();
            assert!(changes.is_empty());
            assert_eq!(valid, 0);
        }
    }
}
#[test]
fn truncated_snapshot_rejects_incomplete_native_header_and_payload() {
    let b = snapshot(&rows());
    for n in 4..b.len() {
        bad(&b[..n]);
    }
    // Prefixes shorter than four bytes are ambiguous with legacy torn records.
    for n in 0..4 {
        let r = replay(&b[..n]).unwrap();
        assert!(r.0.is_empty());
    }
}
#[test]
fn valid_crc_invalid_payload_is_rejected() {
    let base = snapshot(&rows());
    for body in [
        b"".as_slice(),
        b"\x99",
        b"\x01",
        b"\x02\x01\0\0\0\xff",
        b"\x02\x01\0\0\0kextra",
        b"\x03\xff\xff\xff\xff",
        b"\x01\x01\0\0\0k\x01\0\0\0\xff",
    ] {
        let f = fixture_frame(body);
        let mut b = base.clone();
        b.extend(&f);
        bad(&b);
        assert!(parse_journal_tail(&f).is_err());
    }
}
#[test]
fn legacy_fixture_and_native_tail_protocol() {
    let legacy = b"\x01\0\0\0a\x01\0\0\0x\x01\0\0\0a\x01\0\0\0y";
    let r = replay(legacy).unwrap();
    assert_eq!(
        r.0,
        vec![("a".into(), "x".into()), ("a".into(), "y".into())]
    );
    assert_eq!(r.2, 0);
    let mut b = snapshot(&rows());
    b.extend_from_slice(legacy);
    bad(&b);
    let invalid = b"\x01\0\0\0\xff\x00\0\0\0";
    bad(invalid);
}
#[test]
fn crc_combine_all_splits_and_associative() {
    let data: Vec<_> = (0..2048).map(|i| (i * 17 + 11) as u8).collect();
    let expected = independent_crc(&data);
    for split in 0..=data.len() {
        assert_eq!(
            combine_crc(
                checksum(&data[..split]),
                checksum(&data[split..]),
                (data.len() - split) as u64
            ),
            expected
        );
    }
    let (a, b, c) = (&data[..100], &data[100..200], &data[200..]);
    let ab = combine_crc(checksum(a), checksum(b), b.len() as u64);
    assert_eq!(combine_crc(ab, checksum(c), c.len() as u64), expected);
}
#[test]
fn serial_parallel_boundaries_and_large_record_fallback() {
    for size in [0, 1, CHUNK_LIMIT - 10, CHUNK_LIMIT, CHUNK_LIMIT + 1] {
        let rows = vec![("k".into(), "x".repeat(size)), ("".into(), "".into())];
        let mut a = Cursor::new(Vec::new());
        let mut b = Cursor::new(Vec::new());
        write_snapshot(&mut a, &rows, false).unwrap();
        write_snapshot_bounded(&mut b, &rows, false).unwrap();
        assert_eq!(
            &a.get_ref()[SNAPSHOT_HEADER..],
            &b.get_ref()[SNAPSHOT_HEADER..]
        );
        assert_eq!(replay(b.get_ref()).unwrap().0, rows);
    }
    let rows: Vec<_> = (0..18)
        .map(|i| (format!("k{i}"), "x".repeat(1024 * 1024)))
        .collect();
    let total: usize = rows.iter().map(|(k, v)| 8 + k.len() + v.len()).sum();
    let mut a = Cursor::new(Vec::new());
    write_snapshot(&mut a, &rows, false).unwrap();
    for workers in [1, 2, 3, 4] {
        let mut b = Cursor::new(Vec::new());
        write_parallel(&mut b, &rows, false, workers, total).unwrap();
        assert_eq!(&a.get_ref()[24..44], &b.get_ref()[24..44]);
        assert_eq!(&a.get_ref()[48..], &b.get_ref()[48..]);
        assert_eq!(replay(b.get_ref()).unwrap().0, rows);
    }
}
struct FaultWriter {
    inner: Cursor<Vec<u8>>,
    remaining: usize,
    fail_seek: bool,
}
impl Write for FaultWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::Error::other("injected write failure"));
        }
        let n = b.len().min(self.remaining);
        self.remaining -= n;
        self.inner.write(&b[..n])
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Seek for FaultWriter {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        if self.fail_seek {
            return Err(io::Error::other("injected seek failure"));
        }
        self.inner.seek(p)
    }
}
#[test]
fn injected_write_and_seek_errors_propagate() {
    for remaining in [0, 1, 47, 48, 49, 70] {
        let mut w = FaultWriter {
            inner: Cursor::new(vec![]),
            remaining,
            fail_seek: false,
        };
        assert!(matches!(
            write_snapshot(&mut w, &rows(), false),
            Err(TErrors::WriteBytesError)
        ));
    }
    let mut w = FaultWriter {
        inner: Cursor::new(vec![]),
        remaining: usize::MAX,
        fail_seek: true,
    };
    assert!(matches!(
        write_snapshot(&mut w, &rows(), false),
        Err(TErrors::WriteBytesError)
    ));
    let rows = rows();
    let total = rows.iter().map(|(k, v)| 8 + k.len() + v.len()).sum();
    let mut w = FaultWriter {
        inner: Cursor::new(vec![]),
        remaining: 50,
        fail_seek: false,
    };
    assert!(write_parallel(&mut w, &rows, false, 2, total).is_err());
}
#[test]
fn deterministic_parser_fuzz_no_panics() {
    let mut rng = 0xcafe1234deadbeefu64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let base = snapshot(&rows());
    for i in 0..20000 {
        let mut b = if i % 2 == 0 {
            (0..next() % 257).map(|_| next() as u8).collect::<Vec<_>>()
        } else {
            let mut b = base.clone();
            let n = next() as usize % b.len();
            b[n] ^= next() as u8;
            b.truncate(next() as usize % (b.len() + 1));
            b
        };
        if i % 5 == 0 {
            b.extend_from_slice(&frame());
        }
        if let Ok((pairs, valid, start)) = replay(&b) {
            assert!(start <= valid && valid <= b.len() as u64);
            let out = snapshot(&pairs);
            assert_eq!(replay(&out).unwrap().0, pairs);
        }
        let _ = parse_journal_tail(&b);
    }
}

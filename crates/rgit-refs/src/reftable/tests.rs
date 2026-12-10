// SPDX-License-Identifier: MIT
//! Unit tests of the reftable format. The expectations come from
//! `Documentation/technical/reftable.adoc` and from what the reference git
//! writes and reads; `tests/reftable_format.rs` compares whole files with
//! the ones git writes, these tests pin the single rules of the format
//! down: record encodings, blocks, tables, merging and the stack.

use std::sync::Arc;

use rgit_fs::SharedRepository;
use rgit_hash::{HashKind, ObjectId};

use super::FormatError;
use super::block::{BLOCK_INDEX, BLOCK_LOG, BLOCK_OBJ, BLOCK_REF, Block, BlockWriter};
use super::merged::{self, Merged};
use super::record::{
    Cursor, IndexRecord, LogRecord, LogUpdate, ObjRecord, RefRecord, RefValue, get_varint, log_key,
    put_varint, split_log_key,
};
use super::stack::{ReftableOptions, Stack, StackError, suggest_compaction};
use super::table::{Table, footer_size, header_size};
use super::writer::{WriteError, WriteOptions, Writer};

fn id(kind: HashKind, n: u32) -> ObjectId {
    let mut raw = vec![0u8; kind.byte_len()];
    raw[..4].copy_from_slice(&n.to_be_bytes());
    // Spread the value over the whole id so that prefixes differ late.
    for (i, b) in raw.iter_mut().enumerate().skip(4) {
        *b = (n as u8).wrapping_mul(31).wrapping_add(i as u8);
    }
    ObjectId::from_bytes(kind, &raw).unwrap()
}

fn sha1(n: u32) -> ObjectId {
    id(HashKind::Sha1, n)
}

fn direct(name: &str, update_index: u64, n: u32) -> RefRecord {
    RefRecord {
        name: name.as_bytes().to_vec(),
        update_index,
        value: RefValue::Direct(sha1(n)),
    }
}

fn deletion(name: &str, update_index: u64) -> RefRecord {
    RefRecord {
        name: name.as_bytes().to_vec(),
        update_index,
        value: RefValue::Deletion,
    }
}

fn log(name: &str, update_index: u64, n: u32, message: &str) -> LogRecord {
    LogRecord {
        refname: name.as_bytes().to_vec(),
        update_index,
        update: Some(LogUpdate {
            old: sha1(n),
            new: sha1(n + 1),
            name: b"A U Thor".to_vec(),
            email: b"author@example.com".to_vec(),
            time: 1_700_000_000 + update_index,
            tz_offset: 60,
            message: message.as_bytes().to_vec(),
        }),
    }
}

fn opts(block_size: u32) -> WriteOptions {
    WriteOptions {
        block_size,
        ..WriteOptions::new(HashKind::Sha1)
    }
}

fn write(
    options: WriteOptions,
    min: u64,
    max: u64,
    refs: &[RefRecord],
    logs: &[LogRecord],
) -> Vec<u8> {
    let mut w = Writer::new(options, min, max);
    for r in refs {
        w.add_ref(r).unwrap();
    }
    for l in logs {
        w.add_log(l).unwrap();
    }
    w.finish().unwrap()
}

fn table(data: Vec<u8>) -> Arc<Table> {
    Arc::new(Table::parse("t.ref", data).unwrap())
}

fn all_refs(t: &Arc<Table>) -> Vec<RefRecord> {
    let mut it = t.refs();
    let mut out = Vec::new();
    while let Some(r) = it.next_record().unwrap() {
        out.push(r);
    }
    out
}

fn all_logs(t: &Arc<Table>) -> Vec<LogRecord> {
    let mut it = t.logs();
    let mut out = Vec::new();
    while let Some(r) = it.next_record().unwrap() {
        out.push(r);
    }
    out
}

fn many_refs(n: usize) -> Vec<RefRecord> {
    (0..n)
        .map(|i| direct(&format!("refs/heads/branch-{i:05}"), 1, i as u32 + 1))
        .collect()
}

mod basics {
    use super::*;

    #[test]
    fn varint_boundaries() {
        // One byte up to 127, then the pack file offset encoding where
        // every continuation adds one before shifting.
        let cases: [(u64, &[u8]); 7] = [
            (0, &[0x00]),
            (127, &[0x7f]),
            (128, &[0x80, 0x00]),
            (129, &[0x80, 0x01]),
            (255, &[0x80, 0x7f]),
            (16511, &[0xff, 0x7f]),
            (16512, &[0x80, 0x80, 0x00]),
        ];
        for (value, bytes) in cases {
            let mut out = Vec::new();
            put_varint(&mut out, value);
            assert_eq!(out, bytes, "encoding of {value}");
            assert_eq!(get_varint(bytes), Some((value, bytes.len())));
        }
    }

    #[test]
    fn varint_overflow_and_truncation() {
        // Eleven continuation bytes do not fit 64 bits.
        let long = [0xffu8; 11];
        assert_eq!(get_varint(&long), None);
        let mut max = Vec::new();
        put_varint(&mut max, u64::MAX);
        assert_eq!(get_varint(&max), Some((u64::MAX, max.len())));
        // Cut anywhere in the middle: not a varint.
        for cut in 0..max.len() {
            assert_eq!(get_varint(&max[..cut]), None, "cut at {cut}");
        }
        assert_eq!(get_varint(&[]), None);
        // Trailing bytes are not part of the value.
        assert_eq!(get_varint(&[0x05, 0xff]), Some((5, 1)));
    }

    #[test]
    fn varint_round_trip_dense() {
        let mut v = 0u64;
        while v < (1 << 40) {
            let mut out = Vec::new();
            put_varint(&mut out, v);
            assert_eq!(get_varint(&out), Some((v, out.len())));
            v = v * 3 + 1;
        }
    }

    #[test]
    fn key_prefix_compression() {
        // "refs/heads/main" then "refs/heads/master": 13 bytes shared.
        let mut data = Vec::new();
        put_varint(&mut data, 0);
        put_varint(&mut data, (15 << 3) | 1);
        data.extend_from_slice(b"refs/heads/main");
        put_varint(&mut data, 13);
        put_varint(&mut data, (4 << 3) | 2);
        data.extend_from_slice(b"ster");
        let mut cur = Cursor::new(&data, 0);
        let mut key = Vec::new();
        assert_eq!(cur.key(&mut key), Ok(1));
        assert_eq!(key, b"refs/heads/main");
        assert_eq!(cur.key(&mut key), Ok(2));
        assert_eq!(key, b"refs/heads/master");
    }

    #[test]
    fn key_prefix_longer_than_previous_key_is_corrupt() {
        let mut data = Vec::new();
        put_varint(&mut data, 5);
        put_varint(&mut data, 1 << 3);
        data.push(b'x');
        let mut cur = Cursor::new(&data, 0);
        let mut key = b"abc".to_vec();
        assert!(matches!(cur.key(&mut key), Err(FormatError::Corrupt(_))));
        // The first record of a block starts from an empty key.
        let mut cur = Cursor::new(&data, 0);
        assert!(matches!(
            cur.key(&mut Vec::new()),
            Err(FormatError::Corrupt(_))
        ));
    }

    #[test]
    fn key_with_missing_suffix_is_truncated() {
        let mut data = Vec::new();
        put_varint(&mut data, 0);
        put_varint(&mut data, 10 << 3);
        data.extend_from_slice(b"abc");
        let mut cur = Cursor::new(&data, 0);
        assert_eq!(cur.key(&mut Vec::new()), Err(FormatError::Truncated));
    }

    #[test]
    fn cursor_reads_strings_and_ids() {
        let mut data = Vec::new();
        put_varint(&mut data, 3);
        data.extend_from_slice(b"abc");
        data.extend_from_slice(sha1(7).as_bytes());
        let mut cur = Cursor::new(&data, 0);
        assert_eq!(cur.string(), Ok(&b"abc"[..]));
        assert_eq!(cur.oid(HashKind::Sha1), Ok(sha1(7)));
        assert_eq!(cur.bytes(1), Err(FormatError::Truncated));
        // A length that does not fit the data.
        let mut data = Vec::new();
        put_varint(&mut data, u64::MAX);
        assert_eq!(Cursor::new(&data, 0).string(), Err(FormatError::Truncated));
    }

    #[test]
    fn header_and_footer_sizes() {
        assert_eq!(header_size(1), 24);
        assert_eq!(header_size(2), 28);
        assert_eq!(footer_size(1), 68);
        assert_eq!(footer_size(2), 72);
    }
}

mod record {
    use super::*;

    fn ref_round_trip(rec: &RefRecord, min: u64, kind: HashKind) {
        let mut value = Vec::new();
        rec.encode_value(&mut value, min).unwrap();
        let mut cur = Cursor::new(&value, 0);
        let back =
            RefRecord::decode_value(&mut cur, &rec.name, rec.value_type(), kind, min).unwrap();
        assert_eq!(&back, rec);
        assert_eq!(cur.at, value.len(), "the whole value is consumed");
    }

    #[test]
    fn ref_record_round_trip() {
        for kind in HashKind::ALL {
            let recs = [
                RefRecord {
                    name: b"refs/heads/a".to_vec(),
                    update_index: 5,
                    value: RefValue::Deletion,
                },
                RefRecord {
                    name: b"refs/heads/b".to_vec(),
                    update_index: 5,
                    value: RefValue::Direct(id(kind, 1)),
                },
                RefRecord {
                    name: b"refs/tags/v1".to_vec(),
                    update_index: 9,
                    value: RefValue::Peeled(id(kind, 2), id(kind, 3)),
                },
                RefRecord {
                    name: b"HEAD".to_vec(),
                    update_index: 7,
                    value: RefValue::Symbolic(b"refs/heads/main".to_vec()),
                },
            ];
            for rec in &recs {
                ref_round_trip(rec, 5, kind);
            }
        }
    }

    #[test]
    fn ref_record_update_index_is_stored_as_delta() {
        let mut value = Vec::new();
        direct("refs/heads/x", 12, 1)
            .encode_value(&mut value, 10)
            .unwrap();
        assert_eq!(value[0], 2);
        assert_eq!(&value[1..], sha1(1).as_bytes());
        // A deletion has the delta and nothing else.
        let mut value = Vec::new();
        deletion("refs/heads/x", 10)
            .encode_value(&mut value, 10)
            .unwrap();
        assert_eq!(value, [0]);
        // Below the minimum there is no delta.
        assert_eq!(
            direct("refs/heads/x", 9, 1).encode_value(&mut Vec::new(), 10),
            None
        );
    }

    #[test]
    fn ref_value_types() {
        assert_eq!(deletion("a", 1).value_type(), 0);
        assert_eq!(direct("a", 1, 1).value_type(), 1);
        let peeled = RefRecord {
            name: b"a".to_vec(),
            update_index: 1,
            value: RefValue::Peeled(sha1(1), sha1(2)),
        };
        assert_eq!(peeled.value_type(), 2);
        let sym = RefRecord {
            name: b"a".to_vec(),
            update_index: 1,
            value: RefValue::Symbolic(b"b".to_vec()),
        };
        assert_eq!(sym.value_type(), 3);
        assert!(deletion("a", 1).is_deletion());
        assert!(!direct("a", 1, 1).is_deletion());
    }

    #[test]
    fn ref_record_decode_invalid_value_type() {
        for value_type in 4..8 {
            let data = [0u8; 80];
            let mut cur = Cursor::new(&data, 0);
            let err =
                RefRecord::decode_value(&mut cur, b"a", value_type, HashKind::Sha1, 0).unwrap_err();
            assert!(matches!(err, FormatError::Corrupt(_)), "type {value_type}");
        }
    }

    #[test]
    fn ref_record_decode_truncated() {
        let mut value = Vec::new();
        direct("a", 1, 1).encode_value(&mut value, 1).unwrap();
        for cut in 0..value.len() {
            let mut cur = Cursor::new(&value[..cut], 0);
            assert!(
                RefRecord::decode_value(&mut cur, b"a", 1, HashKind::Sha1, 1).is_err(),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn symbolic_ref_may_be_empty_or_binary() {
        for target in [&b""[..], b"refs/heads/\xff\x00x"] {
            let rec = RefRecord {
                name: b"HEAD".to_vec(),
                update_index: 3,
                value: RefValue::Symbolic(target.to_vec()),
            };
            ref_round_trip(&rec, 3, HashKind::Sha1);
        }
    }

    #[test]
    fn log_record_round_trip() {
        for kind in HashKind::ALL {
            let mut rec = log("refs/heads/main", 4, 1, "commit: x\n");
            if let Some(u) = &mut rec.update {
                u.old = id(kind, 1);
                u.new = id(kind, 2);
                u.tz_offset = -330;
                u.time = u64::MAX >> 8;
                u.message = b"".to_vec();
            }
            let mut value = Vec::new();
            rec.encode_value(&mut value);
            let key = rec.key();
            let mut cur = Cursor::new(&value, 0);
            let back = LogRecord::decode_value(&mut cur, &key, rec.value_type(), kind).unwrap();
            assert_eq!(back, rec);
            assert_eq!(cur.at, value.len());
        }
    }

    #[test]
    fn log_record_deletion_has_no_value() {
        let rec = LogRecord {
            refname: b"refs/heads/main".to_vec(),
            update_index: 4,
            update: None,
        };
        assert_eq!(rec.value_type(), 0);
        let mut value = Vec::new();
        rec.encode_value(&mut value);
        assert!(value.is_empty());
        let key = rec.key();
        let back =
            LogRecord::decode_value(&mut Cursor::new(&value, 0), &key, 0, HashKind::Sha1).unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn log_record_decode_rejects_bad_input() {
        let key = log_key(b"refs/heads/main", 1);
        let data = [0u8; 200];
        let err = LogRecord::decode_value(&mut Cursor::new(&data, 0), &key, 2, HashKind::Sha1)
            .unwrap_err();
        assert!(matches!(err, FormatError::Corrupt(_)));
        // A key without the NUL byte and the inverted update index.
        let err = LogRecord::decode_value(
            &mut Cursor::new(&data, 0),
            b"refs/heads/main",
            0,
            HashKind::Sha1,
        )
        .unwrap_err();
        assert!(matches!(err, FormatError::Corrupt(_)));
    }

    #[test]
    fn log_key_layout_and_order() {
        let key = log_key(b"refs/heads/a", 1);
        assert_eq!(&key[..12], b"refs/heads/a");
        assert_eq!(key[12], 0);
        assert_eq!(&key[13..], (u64::MAX - 1).to_be_bytes());
        // Newest entry of a reference first, references by name.
        let mut keys = [
            log_key(b"refs/heads/b", 1),
            log_key(b"refs/heads/a", 1),
            log_key(b"refs/heads/a", 300),
            log_key(b"refs/heads/a", 2),
        ];
        keys.sort();
        let order: Vec<_> = keys.iter().map(|k| split_log_key(k).unwrap()).collect();
        assert_eq!(
            order,
            [
                (&b"refs/heads/a"[..], 300),
                (&b"refs/heads/a"[..], 2),
                (&b"refs/heads/a"[..], 1),
                (&b"refs/heads/b"[..], 1),
            ]
        );
        // A name that is a prefix of another sorts by the NUL byte first.
        assert!(log_key(b"refs/heads/a", 1) < log_key(b"refs/heads/a/b", 9));
    }

    #[test]
    fn split_log_key_needs_the_separator() {
        assert_eq!(split_log_key(b""), None);
        assert_eq!(split_log_key(&[1u8; 9]), None);
        let key = log_key(b"", 7);
        assert_eq!(split_log_key(&key), Some((&b""[..], 7)));
    }

    #[test]
    fn obj_record_counts() {
        // One to seven positions live in the three extra bits.
        for n in 1..=7u64 {
            let rec = ObjRecord {
                prefix: vec![0xab, 0xcd],
                offsets: (0..n).map(|i| 100 + 50 * i).collect(),
            };
            assert_eq!(rec.value_type() as u64, n);
            let mut value = Vec::new();
            rec.encode_value(&mut value);
            let back =
                ObjRecord::decode_value(&mut Cursor::new(&value, 0), &rec.prefix, rec.value_type())
                    .unwrap();
            assert_eq!(back, rec);
        }
        // Eight and more carry their count as a varint; zero says "too
        // many to list".
        for n in [0u64, 8, 9, 200] {
            let rec = ObjRecord {
                prefix: vec![1, 2, 3],
                offsets: (0..n).map(|i| 4096 * (i + 1)).collect(),
            };
            assert_eq!(rec.value_type(), 0);
            let mut value = Vec::new();
            rec.encode_value(&mut value);
            let mut cur = Cursor::new(&value, 0);
            let back = ObjRecord::decode_value(&mut cur, &rec.prefix, 0).unwrap();
            assert_eq!(back, rec);
            assert_eq!(cur.at, value.len());
        }
    }

    #[test]
    fn obj_record_positions_are_delta_encoded() {
        let rec = ObjRecord {
            prefix: vec![0, 1],
            offsets: vec![0x1000, 0x1100, 0x1180],
        };
        let mut value = Vec::new();
        rec.encode_value(&mut value);
        let mut expect = Vec::new();
        put_varint(&mut expect, 0x1000);
        put_varint(&mut expect, 0x100);
        put_varint(&mut expect, 0x80);
        assert_eq!(value, expect);
    }

    #[test]
    fn index_record_round_trip() {
        let rec = IndexRecord {
            last_key: b"refs/heads/zzz".to_vec(),
            offset: 123_456,
        };
        let mut value = Vec::new();
        rec.encode_value(&mut value);
        let back = IndexRecord::decode_value(&mut Cursor::new(&value, 0), &rec.last_key).unwrap();
        assert_eq!(back, rec);
    }
}

mod block {
    use super::*;

    /// Adds `keys` to a fresh ref block with the given restart interval
    /// and returns it parsed.
    fn build(keys: &[Vec<u8>], interval: usize, block_size: usize) -> Block {
        let mut w = BlockWriter::new(BLOCK_REF, block_size, 0, interval);
        for k in keys {
            let mut value = Vec::new();
            direct("x", 1, 1).encode_value(&mut value, 1).unwrap();
            assert!(w.add(k, 1, &value), "{}", String::from_utf8_lossy(k));
        }
        let (bytes, len) = w.finish().unwrap();
        assert_eq!(bytes.len(), len);
        Block::parse(&bytes, 0, 0, bytes.len(), 20).unwrap()
    }

    fn names(n: usize) -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| format!("refs/heads/b{i:03}").into_bytes())
            .collect()
    }

    #[test]
    fn restart_points_follow_the_interval() {
        let b = build(&names(40), 16, 4096);
        // Records 0, 16 and 32 start a restart; no record shares a prefix
        // with its predecessor otherwise at those places.
        assert_eq!(b.restart_count(), 3);
        let b = build(&names(40), 1, 4096);
        assert_eq!(b.restart_count(), 40);
        let b = build(&names(5), 100, 4096);
        assert_eq!(b.restart_count(), 1);
    }

    #[test]
    fn block_header_holds_type_and_length() {
        let mut w = BlockWriter::new(BLOCK_REF, 4096, 0, 16);
        assert!(w.add(b"refs/heads/a", 0, &[0]));
        let (bytes, len) = w.finish().unwrap();
        assert_eq!(bytes[0], b'r');
        assert_eq!(
            usize::from(bytes[1]) << 16 | usize::from(bytes[2]) << 8 | usize::from(bytes[3]),
            len
        );
        // One restart at offset 4, count 1 at the very end.
        assert_eq!(&bytes[len - 5..len], [0, 0, 4, 0, 1]);
    }

    #[test]
    fn a_record_that_does_not_fit_leaves_the_block_as_it_was() {
        let mut w = BlockWriter::new(BLOCK_REF, 64, 0, 16);
        assert!(w.add(b"a", 0, &[0]));
        let before = w.entries();
        assert!(!w.add(&[b'b'; 100], 0, &[0]));
        assert_eq!(w.entries(), before);
        assert_eq!(w.last_key(), b"a");
        assert!(w.add(b"b", 0, &[0]));
        let (bytes, _) = w.finish().unwrap();
        assert!(bytes.len() <= 64);
    }

    #[test]
    fn blocks_fill_up_to_their_size() {
        let mut w = BlockWriter::new(BLOCK_REF, 128, 0, 16);
        let mut n = 0;
        while w.add(format!("refs/heads/branch-{n:04}").as_bytes(), 0, &[0]) {
            n += 1;
        }
        let (bytes, len) = w.finish().unwrap();
        assert!(len <= 128);
        assert!(len > 128 - 40, "block is nearly full: {len}");
        let b = Block::parse(&bytes, 0, 0, len, 20).unwrap();
        assert_eq!(b.len, len);
        let mut pos = b.start();
        let mut count = 0;
        while b.next_key(&mut pos).unwrap().is_some() {
            let mut cur = b.cursor(&pos);
            cur.varint().unwrap();
            pos.at = cur.at;
            count += 1;
        }
        assert_eq!(count, n);
    }

    #[test]
    fn seek_finds_the_first_key_not_less() {
        for interval in [1, 2, 3, 16] {
            let keys = names(50);
            let b = build(&keys, interval, 4096);
            for (i, k) in keys.iter().enumerate() {
                let mut pos = b.seek(k).unwrap();
                assert!(b.next_key(&mut pos).unwrap().is_some());
                assert_eq!(&pos.key, k, "exact match, interval {interval}");
                // Just below: the same record.
                if i > 0 {
                    let mut below = keys[i - 1].clone();
                    below.push(0);
                    let mut pos = b.seek(&below).unwrap();
                    b.next_key(&mut pos).unwrap();
                    assert_eq!(&pos.key, k, "{i} below");
                }
                // Just above: the next record or the end.
                let mut above = k.clone();
                above.push(0);
                let mut pos = b.seek(&above).unwrap();
                let got = b.next_key(&mut pos).unwrap().map(|_| pos.key.clone());
                assert_eq!(
                    got.as_ref(),
                    keys.get(i + 1),
                    "{i} above, interval {interval}"
                );
            }
        }
    }

    #[test]
    fn seek_before_first_and_after_last() {
        let keys = names(10);
        let b = build(&keys, 4, 4096);
        let mut pos = b.seek(b"").unwrap();
        b.next_key(&mut pos).unwrap();
        assert_eq!(pos.key, keys[0]);
        assert_eq!(b.first_key().unwrap(), keys[0]);
        let mut pos = b.seek(b"zzz").unwrap();
        assert_eq!(b.next_key(&mut pos).unwrap(), None);
    }

    #[test]
    fn log_blocks_are_deflated_and_read_back() {
        let mut w = BlockWriter::new(BLOCK_LOG, 4096, 0, 4);
        let recs: Vec<LogRecord> = (0..30)
            .map(|i| {
                log(
                    "refs/heads/main",
                    100 - i,
                    i as u32 * 2,
                    "commit: some message\n",
                )
            })
            .collect();
        for r in &recs {
            let mut value = Vec::new();
            r.encode_value(&mut value);
            assert!(w.add(&r.key(), r.value_type(), &value));
        }
        let (bytes, written) = w.finish().unwrap();
        assert_eq!(bytes.len(), written);
        let b = Block::parse(&bytes, 0, 0, bytes.len(), 20).unwrap();
        assert_eq!(b.typ, BLOCK_LOG);
        assert!(b.len > bytes.len(), "stored length is the inflated one");
        assert_eq!(b.stored, bytes.len());
        let mut pos = b.start();
        let mut got = Vec::new();
        while let Some(extra) = b.next_key(&mut pos).unwrap() {
            let mut cur = b.cursor(&pos);
            got.push(LogRecord::decode_value(&mut cur, &pos.key, extra, HashKind::Sha1).unwrap());
            pos.at = cur.at;
        }
        assert_eq!(got, recs);
    }

    #[test]
    fn log_block_with_corrupt_deflate_stream_is_rejected() {
        let mut w = BlockWriter::new(BLOCK_LOG, 4096, 0, 16);
        let r = log("refs/heads/main", 1, 1, "x\n");
        let mut value = Vec::new();
        r.encode_value(&mut value);
        assert!(w.add(&r.key(), 1, &value));
        let (mut bytes, _) = w.finish().unwrap();
        let n = bytes.len();
        bytes[n / 2] ^= 0xff;
        bytes[n - 3] ^= 0xff;
        let err = Block::parse(&bytes, 0, 0, bytes.len(), 20).unwrap_err();
        assert!(matches!(err, FormatError::Corrupt(_)), "{err:?}");
        // The inflated size has to match the length in the header.
        let (mut bytes, _) = {
            let mut w = BlockWriter::new(BLOCK_LOG, 4096, 0, 16);
            assert!(w.add(&r.key(), 1, &value));
            w.finish().unwrap()
        };
        bytes[3] = bytes[3].wrapping_add(7);
        assert!(Block::parse(&bytes, 0, 0, bytes.len(), 20).is_err());
    }

    #[test]
    fn corrupt_block_lengths_are_rejected() {
        let b = {
            let mut w = BlockWriter::new(BLOCK_REF, 4096, 0, 16);
            assert!(w.add(b"refs/heads/a", 0, &[0]));
            w.finish().unwrap().0
        };
        // Shorter than header plus restart count.
        let mut short = b.clone();
        short[1..4].copy_from_slice(&[0, 0, 3]);
        assert!(matches!(
            Block::parse(&short, 0, 0, short.len(), 20),
            Err(FormatError::Corrupt(_))
        ));
        // Longer than the section.
        let mut long = b.clone();
        long[1..4].copy_from_slice(&[0, 0xff, 0xff]);
        assert_eq!(
            Block::parse(&long, 0, 0, long.len(), 20).unwrap_err(),
            FormatError::Truncated
        );
        // An empty file has no block either.
        assert_eq!(
            Block::parse(&[], 0, 0, 0, 20).unwrap_err(),
            FormatError::Truncated
        );
    }

    #[test]
    fn corrupt_restart_count_is_rejected() {
        let mut w = BlockWriter::new(BLOCK_REF, 4096, 0, 16);
        assert!(w.add(b"refs/heads/a", 0, &[0]));
        let (mut bytes, len) = w.finish().unwrap();
        // More restart offsets than the block can hold.
        bytes[len - 2..].copy_from_slice(&0xffffu16.to_be_bytes());
        assert!(matches!(
            Block::parse(&bytes, 0, 0, bytes.len(), 20),
            Err(FormatError::Corrupt(_))
        ));
    }

    #[test]
    fn corrupt_restart_offset_is_rejected_when_used() {
        let keys = names(5);
        let mut w = BlockWriter::new(BLOCK_REF, 4096, 0, 16);
        for k in &keys {
            assert!(w.add(k, 0, &[0]));
        }
        let (mut bytes, len) = w.finish().unwrap();
        // Point the only restart offset beyond the records.
        bytes[len - 5..len - 2].copy_from_slice(&[0x00, 0x0f, 0xff]);
        let b = Block::parse(&bytes, 0, 0, bytes.len(), 20).unwrap();
        assert!(matches!(
            b.seek(b"refs/heads/b002"),
            Err(FormatError::Corrupt(_))
        ));
    }

    #[test]
    fn block_of_the_first_section_counts_offsets_from_the_file_start() {
        let mut w = BlockWriter::new(BLOCK_REF, 4096, 24, 16);
        assert!(w.add(b"refs/heads/a", 0, &[0]));
        let (bytes, len) = w.finish().unwrap();
        // The bytes written leave out the 24 byte file header, but the
        // length and the restart offset include it.
        assert_eq!(len, 24 + 4 + 15 + 3 + 2 - 2 + 2);
        assert_eq!(bytes.len(), len - 24);
        assert_eq!(&bytes[bytes.len() - 5..], [0, 0, 28, 0, 1]);
    }

    #[test]
    fn object_and_index_blocks_parse_like_the_others() {
        for typ in [BLOCK_OBJ, BLOCK_INDEX] {
            let mut w = BlockWriter::new(typ, 4096, 0, 16);
            assert!(w.add(b"\x01\x02", 1, &[5]));
            assert!(w.add(b"\x01\x03", 1, &[6]));
            let (bytes, _) = w.finish().unwrap();
            let b = Block::parse(&bytes, 0, 0, bytes.len(), 20).unwrap();
            assert_eq!(b.typ, typ);
            assert_eq!(b.first_key().unwrap(), b"\x01\x02");
        }
    }
}

mod readwrite {
    use super::*;

    #[test]
    fn empty_table_has_only_header_and_footer() {
        for kind in HashKind::ALL {
            let o = WriteOptions::new(kind);
            let data = Writer::new(o, 1, 1).finish().unwrap();
            let version = if kind == HashKind::Sha1 { 1 } else { 2 };
            assert_eq!(data.len(), header_size(version) + footer_size(version));
            assert_eq!(&data[..4], b"REFT");
            assert_eq!(data[4], version);
            let t = table(data);
            assert_eq!(t.version(), version);
            assert_eq!(t.hash_kind(), kind);
            assert!(!t.has_refs());
            assert!(!t.has_logs());
            assert!(all_refs(&t).is_empty());
            assert!(all_logs(&t).is_empty());
            assert!(t.blocks().unwrap().is_empty());
            assert!(
                t.seek_ref(b"refs/heads/a")
                    .unwrap()
                    .next_record()
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn header_fields() {
        let data = write(opts(4096), 7, 9, &[direct("refs/heads/a", 8, 1)], &[]);
        assert_eq!(&data[..4], b"REFT");
        assert_eq!(data[4], 1);
        assert_eq!(&data[5..8], [0, 0x10, 0]);
        assert_eq!(&data[8..16], 7u64.to_be_bytes());
        assert_eq!(&data[16..24], 9u64.to_be_bytes());
        // The footer repeats the header.
        let fs = footer_size(1);
        assert_eq!(&data[data.len() - fs..data.len() - fs + 24], &data[..24]);
        let t = table(data);
        assert_eq!((t.min_update_index(), t.max_update_index()), (7, 9));
        assert_eq!(t.block_size(), 4096);
    }

    #[test]
    fn sha256_tables_are_version_two_with_the_hash_id() {
        let o = WriteOptions::new(HashKind::Sha256);
        let rec = RefRecord {
            name: b"refs/heads/a".to_vec(),
            update_index: 1,
            value: RefValue::Direct(id(HashKind::Sha256, 5)),
        };
        let data = write(o, 1, 1, std::slice::from_ref(&rec), &[]);
        assert_eq!(data[4], 2);
        assert_eq!(&data[24..28], b"s256");
        let t = table(data);
        assert_eq!(t.hash_kind(), HashKind::Sha256);
        assert_eq!(all_refs(&t), [rec]);
    }

    #[test]
    fn the_first_restart_offset_is_after_the_header() {
        let data = write(opts(4096), 1, 1, &[direct("refs/heads/a", 1, 1)], &[]);
        let t = table(data.clone());
        let blocks = t.blocks().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].typ, BLOCK_REF);
        assert_eq!(blocks[0].offset, 0);
        let end = 24 + blocks[0].len - 24;
        // The offsets of the first block count from the file start, so the
        // first restart is at 28: 24 bytes of header and 4 of block header.
        assert_eq!(&data[end - 5..end - 2], [0, 0, 28]);
        let o = WriteOptions::new(HashKind::Sha256);
        let data = write(o, 1, 1, &[], &[]);
        assert_eq!(data.len(), 28 + 72);
    }

    #[test]
    fn refs_round_trip_in_one_block() {
        let refs = vec![
            direct("refs/heads/a", 1, 1),
            deletion("refs/heads/b", 1),
            RefRecord {
                name: b"refs/heads/c".to_vec(),
                update_index: 2,
                value: RefValue::Symbolic(b"refs/heads/a".to_vec()),
            },
            RefRecord {
                name: b"refs/tags/t".to_vec(),
                update_index: 2,
                value: RefValue::Peeled(sha1(8), sha1(9)),
            },
        ];
        let t = table(write(opts(4096), 1, 2, &refs, &[]));
        assert_eq!(all_refs(&t), refs);
        assert_eq!(t.blocks().unwrap().len(), 1);
        // Small tables carry neither index nor object blocks.
        assert_eq!(t.obj_id_len(), 0);
        assert!(t.objs().unwrap().is_empty());
    }

    #[test]
    fn many_refs_span_aligned_blocks_with_an_index() {
        let refs = many_refs(2000);
        let data = write(opts(4096), 1, 1, &refs, &[]);
        let t = table(data.clone());
        let blocks = t.blocks().unwrap();
        let refs_blocks = blocks.iter().filter(|b| b.typ == BLOCK_REF).count();
        assert!(refs_blocks > 3);
        assert!(blocks.iter().any(|b| b.typ == BLOCK_INDEX));
        assert!(blocks.iter().any(|b| b.typ == BLOCK_OBJ));
        // Blocks sit at multiples of the block size.
        for b in &blocks[1..] {
            assert_eq!(b.offset % 4096, 0, "{b:?}");
            assert!(b.len <= 4096);
        }
        assert_eq!(all_refs(&t), refs);
        // Every name is found through the index.
        for r in refs.iter().step_by(37) {
            let mut it = t.seek_ref(&r.name).unwrap();
            assert_eq!(it.next_record().unwrap().as_ref(), Some(r));
        }
        // And the iteration continues across block borders.
        let mut it = t.seek_ref(&refs[1990].name).unwrap();
        let mut n = 0;
        while it.next_record().unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 10);
    }

    #[test]
    fn small_block_sizes_still_round_trip() {
        let refs = many_refs(300);
        let t = table(write(opts(512), 1, 1, &refs, &[]));
        assert_eq!(t.block_size(), 512);
        assert_eq!(all_refs(&t), refs);
    }

    #[test]
    fn seek_semantics() {
        let refs = many_refs(100);
        let t = table(write(opts(512), 1, 1, &refs, &[]));
        // Before the first name.
        let mut it = t.seek_ref(b"").unwrap();
        assert_eq!(it.next_record().unwrap().as_ref(), Some(&refs[0]));
        // Between two names: the next one.
        let mut it = t.seek_ref(b"refs/heads/branch-00010x").unwrap();
        assert_eq!(it.next_record().unwrap().as_ref(), Some(&refs[11]));
        // After the last name.
        let mut it = t.seek_ref(b"refs/heads/zzz").unwrap();
        assert_eq!(it.next_record().unwrap(), None);
        // Seeking again on the same table starts over.
        let mut it = t.seek_ref(&refs[50].name).unwrap();
        assert_eq!(it.next_record().unwrap().as_ref(), Some(&refs[50]));
        assert_eq!(it.next_record().unwrap().as_ref(), Some(&refs[51]));
    }

    #[test]
    fn writer_demands_ascending_names() {
        let mut w = Writer::new(opts(4096), 1, 1);
        w.add_ref(&direct("refs/heads/b", 1, 1)).unwrap();
        assert_eq!(
            w.add_ref(&direct("refs/heads/b", 1, 1)),
            Err(WriteError::OutOfOrder)
        );
        assert_eq!(
            w.add_ref(&direct("refs/heads/a", 1, 1)),
            Err(WriteError::OutOfOrder)
        );
        w.add_ref(&direct("refs/heads/c", 1, 1)).unwrap();
        // References after a log record are refused too.
        w.add_log(&log("refs/heads/c", 1, 1, "x\n")).unwrap();
        assert_eq!(
            w.add_ref(&direct("refs/heads/d", 1, 1)),
            Err(WriteError::OutOfOrder)
        );
    }

    #[test]
    fn writer_demands_descending_update_index_per_ref_in_the_log() {
        let mut w = Writer::new(opts(4096), 1, 5);
        w.add_log(&log("refs/heads/a", 2, 1, "x\n")).unwrap();
        assert_eq!(
            w.add_log(&log("refs/heads/a", 3, 1, "x\n")),
            Err(WriteError::OutOfOrder)
        );
        assert_eq!(
            w.add_log(&log("refs/heads/a", 2, 1, "x\n")),
            Err(WriteError::OutOfOrder)
        );
        w.add_log(&log("refs/heads/a", 1, 1, "x\n")).unwrap();
        w.add_log(&log("refs/heads/b", 5, 1, "x\n")).unwrap();
    }

    #[test]
    fn update_index_must_lie_in_the_range_of_the_table() {
        let mut w = Writer::new(opts(4096), 5, 7);
        assert_eq!(w.add_ref(&direct("a", 8, 1)), Err(WriteError::UpdateIndex));
        assert_eq!(w.add_ref(&direct("a", 4, 1)), Err(WriteError::UpdateIndex));
        w.add_ref(&direct("a", 5, 1)).unwrap();
        w.add_ref(&direct("b", 7, 1)).unwrap();
    }

    #[test]
    fn an_empty_name_sorts_first() {
        let mut w = Writer::new(opts(4096), 1, 1);
        w.add_ref(&direct("", 1, 1)).unwrap();
        w.add_ref(&direct("a", 1, 1)).unwrap();
        let t = table(w.finish().unwrap());
        let names: Vec<_> = all_refs(&t).into_iter().map(|r| r.name).collect();
        assert_eq!(names, [b"".to_vec(), b"a".to_vec()]);
    }

    #[test]
    fn an_entry_larger_than_a_block_is_refused() {
        let mut w = Writer::new(opts(64), 1, 1);
        let name = "refs/heads/".to_string() + &"x".repeat(100);
        assert_eq!(
            w.add_ref(&direct(&name, 1, 1)),
            Err(WriteError::EntryTooLarge)
        );
        let mut w = Writer::new(opts(64), 1, 1);
        let big = log("refs/heads/a", 1, 1, &"m".repeat(500));
        assert_eq!(w.add_log(&big), Err(WriteError::EntryTooLarge));
    }

    #[test]
    fn restart_interval_one_makes_every_record_a_restart() {
        let o = WriteOptions {
            restart_interval: 1,
            ..opts(4096)
        };
        let refs = many_refs(10);
        let t = table(write(o, 1, 1, &refs, &[]));
        assert_eq!(t.blocks().unwrap()[0].restarts, 10);
        assert_eq!(all_refs(&t), refs);
        let t = table(write(opts(4096), 1, 1, &refs, &[]));
        assert_eq!(t.blocks().unwrap()[0].restarts, 1);
    }

    #[test]
    fn log_only_table_starts_with_a_log_block_after_the_header() {
        let logs = vec![
            log("refs/heads/a", 2, 1, "second\n"),
            log("refs/heads/a", 1, 5, "first\n"),
            log("refs/heads/b", 1, 9, "other\n"),
        ];
        let data = write(opts(4096), 1, 2, &[], &logs);
        assert_eq!(data[24], BLOCK_LOG);
        let t = table(data);
        assert!(!t.has_refs());
        assert!(t.has_logs());
        assert_eq!(all_logs(&t), logs);
        assert!(all_refs(&t).is_empty());
        let blocks = t.blocks().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].typ, BLOCK_LOG);
    }

    #[test]
    fn logs_follow_the_ref_section() {
        let refs = many_refs(5);
        let logs: Vec<_> = (0..5)
            .map(|i| log(&format!("refs/heads/branch-{i:05}"), 1, i + 1, "created\n"))
            .collect();
        let t = table(write(opts(4096), 1, 1, &refs, &logs));
        assert!(t.has_refs() && t.has_logs());
        assert_eq!(all_refs(&t), refs);
        assert_eq!(all_logs(&t), logs);
        let types: Vec<u8> = t.blocks().unwrap().iter().map(|b| b.typ).collect();
        assert_eq!(types, [BLOCK_REF, BLOCK_LOG]);
    }

    #[test]
    fn many_log_blocks_get_an_index_and_can_be_sought() {
        let logs: Vec<_> = (0..600u64)
            .map(|i| {
                log(
                    &format!("refs/heads/b{i:04}"),
                    1,
                    i as u32,
                    &"message ".repeat(8),
                )
            })
            .collect();
        let t = table(write(opts(1024), 1, 1, &[], &logs));
        let blocks = t.blocks().unwrap();
        assert!(blocks.iter().filter(|b| b.typ == BLOCK_LOG).count() > 3);
        assert!(blocks.iter().any(|b| b.typ == BLOCK_INDEX));
        assert_eq!(all_logs(&t), logs);
        for l in logs.iter().step_by(23) {
            let mut it = t.seek_log(&l.key()).unwrap();
            assert_eq!(it.next_record().unwrap().as_ref(), Some(l));
        }
        let mut it = t.seek_log(&log_key(b"refs/heads/b0599", 0)).unwrap();
        assert_eq!(it.next_record().unwrap(), None);
    }

    #[test]
    fn log_values_survive_extremes() {
        let mut rec = log("refs/heads/main", 1, 1, "");
        rec.update_index = u64::MAX - 1;
        if let Some(u) = &mut rec.update {
            u.time = u64::MAX;
            u.tz_offset = i16::MIN;
            u.name = Vec::new();
            u.email = vec![0xff, 0xfe];
        }
        let t = table(write(
            opts(4096),
            1,
            u64::MAX,
            &[],
            std::slice::from_ref(&rec),
        ));
        assert_eq!(all_logs(&t), [rec]);
    }

    #[test]
    fn log_deletion_markers_round_trip() {
        let mut logs = vec![log("refs/heads/a", 3, 1, "x\n")];
        logs.push(LogRecord {
            refname: b"refs/heads/a".to_vec(),
            update_index: 2,
            update: None,
        });
        let t = table(write(opts(4096), 1, 3, &[], &logs));
        assert_eq!(all_logs(&t), logs);
    }

    #[test]
    fn log_block_with_flipped_bytes_makes_reading_fail() {
        let logs: Vec<_> = (0..20u64)
            .map(|i| log(&format!("refs/heads/b{i:02}"), 1, i as u32, "message\n"))
            .collect();
        let data = write(opts(4096), 1, 1, &[], &logs);
        let mid = 24 + (data.len() - 24 - footer_size(1)) / 2;
        let mut broken = data.clone();
        broken[mid] ^= 0x55;
        let t = Arc::new(Table::parse("t.ref", broken).unwrap());
        let mut it = t.logs();
        let mut failed = false;
        loop {
            match it.next_record() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        assert!(failed);
    }

    #[test]
    fn object_blocks_index_by_shortest_unique_prefix() {
        let refs = many_refs(500);
        let t = table(write(opts(1024), 1, 1, &refs, &[]));
        let len = t.obj_id_len();
        assert!((2..20).contains(&len), "{len}");
        let objs = t.objs().unwrap();
        assert!(!objs.is_empty());
        let mut seen = std::collections::BTreeSet::new();
        for o in &objs {
            assert_eq!(o.prefix.len(), len);
            assert!(seen.insert(o.prefix.clone()), "prefixes are unique");
            assert!(o.offsets.windows(2).all(|w| w[0] < w[1]));
        }
        // Each reference block position lists the objects that block holds.
        let blocks = t.blocks().unwrap();
        let ref_offsets: Vec<u64> = blocks
            .iter()
            .filter(|b| b.typ == BLOCK_REF)
            .map(|b| b.offset)
            .collect();
        for o in &objs {
            for off in &o.offsets {
                assert!(ref_offsets.contains(off), "{off} is a ref block");
            }
        }
        // Every object's record names the block that holds its reference.
        let firsts: Vec<(u64, Vec<u8>)> = ref_offsets
            .iter()
            .map(|&off| {
                let first = Block::parse(
                    t.bytes(),
                    off as usize,
                    if off == 0 { 24 } else { 0 },
                    t.bytes().len(),
                    20,
                )
                .unwrap()
                .first_key()
                .unwrap();
                (off, first)
            })
            .collect();
        for r in refs.iter().step_by(11) {
            let RefValue::Direct(oid) = &r.value else {
                unreachable!()
            };
            let o = objs
                .iter()
                .find(|o| oid.as_bytes().starts_with(&o.prefix))
                .expect("object has a record");
            let holder = firsts
                .iter()
                .rfind(|(_, first)| *first <= r.name)
                .unwrap()
                .0;
            assert!(
                o.offsets.contains(&holder),
                "{} in block {holder}",
                String::from_utf8_lossy(&r.name)
            );
        }
    }

    #[test]
    fn no_object_blocks_without_the_option() {
        let o = WriteOptions {
            index_objects: false,
            ..opts(1024)
        };
        let t = table(write(o, 1, 1, &many_refs(500), &[]));
        assert_eq!(t.obj_id_len(), 0);
        assert!(t.objs().unwrap().is_empty());
        assert!(t.blocks().unwrap().iter().all(|b| b.typ != BLOCK_OBJ));
    }

    #[test]
    fn two_names_for_one_object_share_a_record() {
        let rec = |n: &str| RefRecord {
            name: n.as_bytes().to_vec(),
            update_index: 1,
            value: RefValue::Direct(sha1(1)),
        };
        // Enough neighbours to need an index (and so object blocks).
        let mut refs = many_refs(400);
        refs.push(rec("refs/zzz/a"));
        refs.push(rec("refs/zzz/b"));
        let t = table(write(opts(512), 1, 1, &refs, &[]));
        let objs = t.objs().unwrap();
        let hits: Vec<_> = objs
            .iter()
            .filter(|o| sha1(1).as_bytes().starts_with(&o.prefix))
            .collect();
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].offsets.is_empty());
    }

    #[test]
    fn peeled_tags_index_both_objects() {
        let mut refs = many_refs(400);
        refs.push(RefRecord {
            name: b"refs/tags/v1".to_vec(),
            update_index: 1,
            value: RefValue::Peeled(sha1(9001), sha1(9002)),
        });
        let t = table(write(opts(512), 1, 1, &refs, &[]));
        let objs = t.objs().unwrap();
        for n in [9001, 9002] {
            assert!(
                objs.iter()
                    .any(|o| sha1(n).as_bytes().starts_with(&o.prefix)),
                "{n}"
            );
        }
    }

    #[test]
    fn corrupt_tables_are_rejected() {
        let good = write(opts(4096), 1, 1, &many_refs(10), &[]);
        assert!(Table::parse("t", good.clone()).is_ok());
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            ("short", b"REFT".to_vec()),
            ("magic", {
                let mut d = good.clone();
                d[0] = b'X';
                d
            }),
            ("version", {
                let mut d = good.clone();
                d[4] = 3;
                d
            }),
            ("version 0", {
                let mut d = good.clone();
                d[4] = 0;
                d
            }),
            ("header and footer differ", {
                let mut d = good.clone();
                d[10] ^= 1;
                d
            }),
            ("footer crc", {
                let mut d = good.clone();
                let n = d.len();
                d[n - 1] ^= 1;
                d
            }),
            ("footer field", {
                let mut d = good.clone();
                let n = d.len();
                d[n - 20] ^= 1;
                d
            }),
            (
                "no footer",
                good[..good.len() - footer_size(1) + 4].to_vec(),
            ),
        ];
        for (what, data) in cases {
            assert!(Table::parse("t", data).is_err(), "{what}");
        }
    }

    #[test]
    fn unknown_hash_id_is_rejected() {
        let o = WriteOptions::new(HashKind::Sha256);
        let mut data = write(o, 1, 1, &[], &[]);
        for at in [24, data.len() - footer_size(2) + 24] {
            data[at..at + 4].copy_from_slice(b"md5x");
        }
        // The footer checksum no longer matches either way.
        assert!(Table::parse("t", data).is_err());
        // A consistent file with an unknown id is refused for the id.
        let mut data = write(o, 1, 1, &[], &[]);
        let n = data.len();
        for at in [24, n - footer_size(2) + 24] {
            data[at..at + 4].copy_from_slice(b"md5x");
        }
        let crc = crc32fast::hash(&data[n - 72..n - 4]);
        data[n - 4..].copy_from_slice(&crc.to_be_bytes());
        assert!(matches!(
            Table::parse("t", data),
            Err(FormatError::Corrupt("unknown hash function"))
        ));
    }

    #[test]
    fn section_positions_beyond_the_file_are_rejected() {
        let mut data = write(opts(4096), 1, 1, &many_refs(10), &[]);
        let n = data.len();
        // ref_index_position.
        data[n - 68 + 24..n - 68 + 32].copy_from_slice(&(1u64 << 40).to_be_bytes());
        let crc = crc32fast::hash(&data[n - 68..n - 4]);
        data[n - 4..].copy_from_slice(&crc.to_be_bytes());
        assert!(matches!(
            Table::parse("t", data),
            Err(FormatError::Corrupt(_))
        ));
    }

    #[test]
    fn truncated_block_data_fails_on_read_not_on_parse() {
        let good = write(opts(4096), 1, 1, &many_refs(50), &[]);
        let n = good.len();
        let fs = footer_size(1);
        // Keep header and footer, drop the middle of the only block.
        let mut cut = good[..60].to_vec();
        cut.extend_from_slice(&good[n - fs..]);
        let t = Arc::new(Table::parse("t", cut).unwrap());
        let mut it = t.refs();
        let mut result = Ok(Some(direct("a", 1, 1)));
        while let Ok(Some(_)) = result {
            result = it.next_record();
        }
        assert!(result.is_err());
    }
}

mod merging {
    use super::*;

    fn stack_of(tables: Vec<Vec<u8>>) -> Vec<Arc<Table>> {
        tables.into_iter().map(table).collect()
    }

    #[test]
    fn newest_table_wins() {
        let t = stack_of(vec![
            write(
                opts(4096),
                1,
                1,
                &[direct("refs/heads/a", 1, 1), direct("refs/heads/b", 1, 2)],
                &[],
            ),
            write(opts(4096), 2, 2, &[direct("refs/heads/a", 2, 3)], &[]),
        ]);
        let a = merged::read_ref(&t, b"refs/heads/a").unwrap().unwrap();
        assert_eq!(a.value, RefValue::Direct(sha1(3)));
        assert_eq!(a.update_index, 2);
        let b = merged::read_ref(&t, b"refs/heads/b").unwrap().unwrap();
        assert_eq!(b.value, RefValue::Direct(sha1(2)));
        assert!(merged::read_ref(&t, b"refs/heads/c").unwrap().is_none());
    }

    #[test]
    fn a_deletion_hides_older_records() {
        let t = stack_of(vec![
            write(
                opts(4096),
                1,
                1,
                &[direct("refs/heads/a", 1, 1), direct("refs/heads/b", 1, 2)],
                &[],
            ),
            write(opts(4096), 2, 2, &[deletion("refs/heads/a", 2)], &[]),
        ]);
        assert!(merged::read_ref(&t, b"refs/heads/a").unwrap().is_none());
        let live = merged::refs_with_prefix(&t, b"refs/").unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].name, b"refs/heads/b");
        // The merged stream still yields the deletion record.
        let mut m = merged::merged_refs(&t, b"").unwrap();
        let first = m.next_record().unwrap().unwrap();
        assert!(first.is_deletion());
    }

    #[test]
    fn a_ref_recreated_after_deletion_is_live_again() {
        let t = stack_of(vec![
            write(opts(4096), 1, 1, &[direct("refs/heads/a", 1, 1)], &[]),
            write(opts(4096), 2, 2, &[deletion("refs/heads/a", 2)], &[]),
            write(opts(4096), 3, 3, &[direct("refs/heads/a", 3, 7)], &[]),
        ]);
        let a = merged::read_ref(&t, b"refs/heads/a").unwrap().unwrap();
        assert_eq!(a.value, RefValue::Direct(sha1(7)));
    }

    #[test]
    fn merged_stream_is_sorted_and_unique() {
        let t = stack_of(vec![
            write(
                opts(4096),
                1,
                1,
                &[direct("a", 1, 1), direct("c", 1, 2), direct("e", 1, 3)],
                &[],
            ),
            write(
                opts(4096),
                2,
                2,
                &[direct("b", 2, 4), direct("c", 2, 5), direct("f", 2, 6)],
                &[],
            ),
            write(
                opts(4096),
                3,
                3,
                &[direct("c", 3, 7), direct("d", 3, 8)],
                &[],
            ),
        ]);
        let mut m = merged::merged_refs(&t, b"").unwrap();
        let mut got = Vec::new();
        while let Some(r) = m.next_record().unwrap() {
            got.push((String::from_utf8(r.name).unwrap(), r.update_index));
        }
        let expect: Vec<(String, u64)> =
            [("a", 1), ("b", 2), ("c", 3), ("d", 3), ("e", 1), ("f", 2)]
                .into_iter()
                .map(|(n, u)| (n.to_string(), u))
                .collect();
        assert_eq!(got, expect);
    }

    #[test]
    fn merged_seek_starts_at_the_name() {
        let t = stack_of(vec![
            write(
                opts(4096),
                1,
                1,
                &[direct("a", 1, 1), direct("c", 1, 2)],
                &[],
            ),
            write(
                opts(4096),
                2,
                2,
                &[direct("b", 2, 4), direct("d", 2, 5)],
                &[],
            ),
        ]);
        for (from, first) in [("", "a"), ("b", "b"), ("bb", "c"), ("d", "d")] {
            let mut m = merged::merged_refs(&t, from.as_bytes()).unwrap();
            assert_eq!(
                m.next_record().unwrap().unwrap().name,
                first.as_bytes(),
                "{from}"
            );
        }
        let mut m = merged::merged_refs(&t, b"e").unwrap();
        assert!(m.next_record().unwrap().is_none());
        // Reading past the end stays at the end.
        assert!(m.next_record().unwrap().is_none());
    }

    #[test]
    fn refs_with_prefix_stops_at_the_end_of_the_prefix() {
        let t = stack_of(vec![write(
            opts(4096),
            1,
            1,
            &[
                direct("refs/heads/a", 1, 1),
                direct("refs/tags/a", 1, 2),
                direct("refs/tagz", 1, 3),
            ],
            &[],
        )]);
        let got = merged::refs_with_prefix(&t, b"refs/tags/").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(merged::refs_with_prefix(&t, b"refs/").unwrap().len(), 3);
        assert!(merged::refs_with_prefix(&t, b"x").unwrap().is_empty());
        assert!(merged::refs_with_prefix(&[], b"").unwrap().is_empty());
    }

    #[test]
    fn single_record_and_empty_inputs() {
        let t = stack_of(vec![write(opts(4096), 1, 1, &[direct("a", 1, 1)], &[])]);
        let mut m = merged::merged_refs(&t, b"").unwrap();
        assert!(m.next_record().unwrap().is_some());
        assert!(m.next_record().unwrap().is_none());
        let empty: Merged<crate::reftable::table::RefIter> = Merged::new(Vec::new());
        let mut empty = empty;
        assert!(empty.next_record().unwrap().is_none());
    }

    #[test]
    fn tables_with_only_logs_do_not_contribute_refs() {
        let t = stack_of(vec![
            write(opts(4096), 1, 1, &[], &[log("a", 1, 1, "x\n")]),
            write(opts(4096), 2, 2, &[direct("a", 2, 1)], &[]),
        ]);
        let mut m = merged::merged_refs(&t, b"").unwrap();
        assert_eq!(m.next_record().unwrap().unwrap().update_index, 2);
        assert!(m.next_record().unwrap().is_none());
    }

    #[test]
    fn logs_merge_newest_first_and_deletions_hide() {
        let t = stack_of(vec![
            write(
                opts(4096),
                1,
                2,
                &[],
                &[
                    log("a", 2, 3, "two\n"),
                    log("a", 1, 1, "one\n"),
                    log("b", 1, 5, "b\n"),
                ],
            ),
            write(
                opts(4096),
                3,
                3,
                &[],
                &[
                    log("a", 3, 5, "three\n"),
                    // Deletes the entry of update index 2.
                    LogRecord {
                        refname: b"a".to_vec(),
                        update_index: 2,
                        update: None,
                    },
                ],
            ),
        ]);
        let got = merged::logs_of(&t, b"a").unwrap();
        let idx: Vec<u64> = got.iter().map(|l| l.update_index).collect();
        assert_eq!(idx, [3, 1]);
        assert_eq!(merged::logs_of(&t, b"b").unwrap().len(), 1);
        assert!(merged::logs_of(&t, b"c").unwrap().is_empty());
        // A name that is a prefix of another does not leak entries.
        assert!(merged::logs_of(&t, b"").unwrap().is_empty());
        assert_eq!(
            merged::log_names(&t).unwrap(),
            [b"a".to_vec(), b"b".to_vec()]
        );
    }

    #[test]
    fn seek_log_multiple_times() {
        let logs: Vec<_> = (0..40u64)
            .map(|i| log(&format!("r{i:02}"), 1, i as u32, "m\n"))
            .collect();
        let t = table(write(opts(256), 1, 1, &[], &logs));
        for round in 0..3 {
            for i in (0..40).rev().step_by(7) {
                let mut it = t.seek_log(&logs[i].key()).unwrap();
                assert_eq!(
                    it.next_record().unwrap().as_ref(),
                    Some(&logs[i]),
                    "round {round}"
                );
            }
        }
    }
}

mod stacks {
    use super::*;

    fn open(dir: &std::path::Path) -> Arc<Stack> {
        let s = Stack::open(dir, HashKind::Sha1);
        s.set_options(ReftableOptions {
            auto_compact: false,
            ..ReftableOptions::default()
        });
        s
    }

    /// Appends one table with a single reference.
    fn push(stack: &Arc<Stack>, name: &str, n: u32) -> u64 {
        let locked = stack.lock(SharedRepository::default()).unwrap();
        let idx = locked.next_update_index();
        let mut w = Writer::new(locked.write_options(), idx, idx);
        w.add_ref(&direct(name, idx, n)).unwrap();
        locked.add_table(&w.finish().unwrap(), idx, idx).unwrap();
        idx
    }

    /// A stack that has not read the directory yet. Stacks are shared by
    /// directory, so the path is spelled differently from the one the
    /// writer used.
    fn fresh_stack(dir: &std::path::Path, kind: HashKind) -> Arc<Stack> {
        let other = dir.join("..").join(dir.file_name().unwrap());
        Stack::open(other, kind)
    }

    fn list(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("tables.list"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn an_absent_stack_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir.path().join("reftable"));
        assert!(s.tables().unwrap().is_empty());
        assert!(!s.needs_compaction().unwrap());
    }

    #[test]
    fn update_indices_count_up() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        assert_eq!(push(&s, "refs/heads/a", 1), 1);
        assert_eq!(push(&s, "refs/heads/b", 2), 2);
        assert_eq!(push(&s, "refs/heads/c", 3), 3);
        let tables = s.tables().unwrap();
        assert_eq!(tables.len(), 3);
        // The names carry the update index range: 0x… - 0x….
        let names = list(dir.path());
        assert_eq!(names.len(), 3);
        assert!(
            names[0].starts_with("0x000000000001-0x000000000001-"),
            "{}",
            names[0]
        );
        assert!(
            names[2].starts_with("0x000000000003-0x000000000003-"),
            "{}",
            names[2]
        );
        assert!(names.iter().all(|n| n.ends_with(".ref")));
        for n in &names {
            assert!(dir.path().join(n).is_file());
        }
    }

    #[test]
    fn reads_see_the_newest_state() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        push(&s, "refs/heads/a", 1);
        let t1 = s.tables().unwrap();
        push(&s, "refs/heads/b", 2);
        let t2 = s.tables().unwrap();
        assert_eq!(t1.len(), 1);
        assert_eq!(t2.len(), 2);
        // The old tables are shared, not read again.
        assert!(Arc::ptr_eq(&t1[0], &t2[0]));
        // A second handle on the directory sees the same list.
        let other = Stack::open(dir.path().join("."), HashKind::Sha1);
        assert_eq!(other.tables().unwrap().len(), 2);
    }

    #[test]
    fn a_held_lock_makes_writers_fail() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        s.set_options(ReftableOptions {
            auto_compact: false,
            lock_timeout: rgit_fs::Timeout::After(std::time::Duration::from_millis(0)),
            ..ReftableOptions::default()
        });
        let held = s.lock(SharedRepository::default()).unwrap();
        assert!(matches!(
            s.lock(SharedRepository::default()),
            Err(StackError::Locked)
        ));
        assert!(dir.path().join("tables.list.lock").exists());
        drop(held);
        assert!(!dir.path().join("tables.list.lock").exists());
        // Dropping without a commit changed nothing.
        assert!(s.tables().unwrap().is_empty());
        s.lock(SharedRepository::default()).unwrap();
    }

    #[test]
    fn touch_creates_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        s.lock(SharedRepository::default())
            .unwrap()
            .touch()
            .unwrap();
        assert!(dir.path().join("tables.list").is_file());
        assert!(list(dir.path()).is_empty());
    }

    #[test]
    fn compact_all_merges_and_drops_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        push(&s, "refs/heads/a", 1);
        push(&s, "refs/heads/b", 2);
        {
            let locked = s.lock(SharedRepository::default()).unwrap();
            let idx = locked.next_update_index();
            let mut w = Writer::new(locked.write_options(), idx, idx);
            w.add_ref(&deletion("refs/heads/a", idx)).unwrap();
            locked.add_table(&w.finish().unwrap(), idx, idx).unwrap();
        }
        assert_eq!(s.tables().unwrap().len(), 3);
        s.compact_all(SharedRepository::default(), None).unwrap();
        let tables = s.tables().unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(
            (tables[0].min_update_index(), tables[0].max_update_index()),
            (1, 3)
        );
        let recs = all_refs(&tables[0]);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].name, b"refs/heads/b");
        // Only the new table is left in the directory.
        let files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".ref"))
            .collect();
        assert_eq!(files, list(dir.path()));
    }

    #[test]
    fn compact_partial_range_keeps_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        push(&s, "refs/heads/a", 1);
        {
            let locked = s.lock(SharedRepository::default()).unwrap();
            let idx = locked.next_update_index();
            let mut w = Writer::new(locked.write_options(), idx, idx);
            w.add_ref(&deletion("refs/heads/a", idx)).unwrap();
            locked.add_table(&w.finish().unwrap(), idx, idx).unwrap();
        }
        push(&s, "refs/heads/b", 3);
        push(&s, "refs/heads/c", 4);
        // Merge the tables of update indices 2..=4 only.
        s.lock(SharedRepository::default())
            .unwrap()
            .compact(1, 4, false)
            .unwrap();
        let tables = s.tables().unwrap();
        assert_eq!(tables.len(), 2);
        let recs = all_refs(&tables[1]);
        assert!(
            recs.iter().any(|r| r.is_deletion()),
            "deletion kept above table 0"
        );
        // The view as a whole is unchanged.
        assert!(
            merged::read_ref(&tables, b"refs/heads/a")
                .unwrap()
                .is_none()
        );
        assert!(
            merged::read_ref(&tables, b"refs/heads/c")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn compaction_skips_a_table_that_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        for (i, n) in ["a", "b", "c", "d"].iter().enumerate() {
            push(&s, &format!("refs/heads/{n}"), i as u32);
        }
        let names = list(dir.path());
        std::fs::write(dir.path().join(format!("{}.lock", names[1])), b"").unwrap();
        // Strict: refused.
        assert!(matches!(
            s.lock(SharedRepository::default())
                .unwrap()
                .compact(0, 4, false),
            Err(StackError::Locked)
        ));
        // Lenient: the tables above the locked one are merged.
        s.lock(SharedRepository::default())
            .unwrap()
            .compact(0, 4, true)
            .unwrap();
        let after = list(dir.path());
        assert_eq!(after.len(), 3);
        assert_eq!(&after[..2], &names[..2]);
    }

    #[test]
    fn auto_compaction_keeps_geometric_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let s = Stack::open(dir.path(), HashKind::Sha1);
        s.set_options(ReftableOptions::default());
        for i in 0..40 {
            let locked = s.lock(SharedRepository::default()).unwrap();
            let idx = locked.next_update_index();
            let mut w = Writer::new(locked.write_options(), idx, idx);
            w.add_ref(&direct(&format!("refs/heads/b{i:03}"), idx, i))
                .unwrap();
            let data = w.finish().unwrap();
            let locked = {
                locked.add_table(&data, idx, idx).unwrap();
                s.lock(SharedRepository::default()).unwrap()
            };
            locked.auto_compact().unwrap();
        }
        let tables = s.tables().unwrap();
        // 40 tables of one record would be 40 files; the heuristic keeps
        // about log2 of them.
        assert!(tables.len() <= 8, "{}", tables.len());
        let all = merged::refs_with_prefix(&tables, b"refs/").unwrap();
        assert_eq!(all.len(), 40);
        assert!(!s.needs_compaction().unwrap());
    }

    #[test]
    fn a_missing_table_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        push(&s, "refs/heads/a", 1);
        let names = list(dir.path());
        std::fs::remove_file(dir.path().join(&names[0])).unwrap();
        let fresh = fresh_stack(dir.path(), HashKind::Sha1);
        assert!(fresh.tables().is_err());
    }

    #[test]
    fn a_table_of_the_wrong_object_format_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        push(&s, "refs/heads/a", 1);
        let other = fresh_stack(dir.path(), HashKind::Sha256);
        assert!(matches!(
            other.tables(),
            Err(StackError::HashMismatch(_)) | Err(StackError::Format { .. })
        ));
    }

    #[test]
    fn a_corrupt_table_is_reported_with_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        push(&s, "refs/heads/a", 1);
        let names = list(dir.path());
        std::fs::write(dir.path().join(&names[0]), b"garbage garbage garbage").unwrap();
        let fresh = fresh_stack(dir.path(), HashKind::Sha1);
        match fresh.tables() {
            Err(StackError::Format { path, .. }) => assert!(path.ends_with(&names[0])),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn compaction_suggestions() {
        // Nothing to do for sizes that already grow geometrically.
        assert_eq!(suggest_compaction(&[512, 128, 32, 8, 2], 2), None);
        assert_eq!(suggest_compaction(&[1000, 1], 2), None);
        assert_eq!(suggest_compaction(&[100, 40, 20], 2), None);
        // Two equal tables are merged.
        assert_eq!(suggest_compaction(&[10, 10], 2), Some((0, 2)));
        // A factor of zero means the default.
        assert_eq!(suggest_compaction(&[10, 10], 0), Some((0, 2)));
        assert_eq!(suggest_compaction(&[1000, 1, 1], 0), Some((1, 3)));
        // Huge sizes do not overflow.
        let _ = suggest_compaction(&[u64::MAX, u64::MAX, u64::MAX], 2);
        assert_eq!(suggest_compaction(&[1, u64::MAX / 2], 2), Some((0, 2)));
    }

    #[test]
    fn merging_the_suggested_range_converges() {
        let mut seed = 12345u64;
        for _ in 0..200 {
            let mut sizes: Vec<u64> = (0..12)
                .map(|_| {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    1 + (seed >> 33) % 300
                })
                .collect();
            for factor in [2u64, 3, 5] {
                let mut s = sizes.clone();
                let mut rounds = 0;
                while let Some((start, end)) = suggest_compaction(&s, factor) {
                    assert!(start < end && end <= s.len() && end - start >= 2);
                    let sum: u64 = s[start..end].iter().sum();
                    s.splice(start..end, [sum]);
                    rounds += 1;
                    assert!(rounds < 20, "does not converge: {sizes:?}");
                }
                // What is left is geometric.
                for w in s.windows(2) {
                    assert!(w[0] >= w[1] * factor, "{s:?} with factor {factor}");
                }
            }
            sizes.clear();
        }
    }
}

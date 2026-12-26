//! The per-record WAL payload cap (ADR-0650, the capacity family's
//! `CapacityKind::WalPayload` kind since ADR-0494) and the preflight
//! proofs around it: a record that crosses the cap is refused before any
//! frame is written, a structurally invalid frame length fails every read
//! path loudly while an overrunning length reads as the torn tail it
//! indistinguishably is, and a stale preflight proof never writes a frame.

use super::accounting::fat_record;
use super::*;
use relate_core::CapacityKind;

#[test]
fn the_frame_format_bounds_the_scanner_zero_loudly_overruns_as_torn_tails() {
    // A zero length is the one length the frame format itself cannot mean:
    // with a nonzero crc field it fails every read path loudly, a `Storage`
    // error naming the length — deliberately NOT the typed cap variant
    // (ADR-0492: a corrupt segment is not a refused commit). An all-zero
    // header run is the unsynced length extension tolerated as a torn tail.
    let vfs = Arc::new(MemoryVfs::new());
    write_magic(&*vfs, "00000001.log", MAGIC, true).unwrap();
    let mut f = vfs.open("00000001.log", VfsOpen::append_create()).unwrap();
    f.write_all(&1u32.to_le_bytes()).unwrap();
    f.write_all(&0u32.to_le_bytes()).unwrap();
    let err = Wal::open(vfs, "", 0)
        .err()
        .unwrap_or_else(|| panic!("a zero length must fail the open"));
    assert!(matches!(err, Error::Storage(_)), "{err}");
    assert!(
        err.to_string().contains("invalid WAL payload length 0"),
        "{err}"
    );
    // A length the file cannot complete — a crash mid-frame or a corrupt
    // header, and under ADR-0650 any length up to the format's 32-bit
    // field, since a store may legitimately hold records larger than a
    // later open's admission cap — is an incomplete payload: a torn tail,
    // never a per-open-cap corruption refusal (a valid record written
    // under a bigger cap must still open). A writable open trims it; the
    // replay paths answer the records before it.
    for len in [Error::WAL_PAYLOAD_CAP_BYTES as u32 + 1, u32::MAX] {
        let vfs = Arc::new(MemoryVfs::new());
        write_magic(&*vfs, "00000001.log", MAGIC, true).unwrap();
        write_header(&*vfs, "00000001.log", len);
        let (wal, trimmed) = Wal::open_with_report(
            Arc::clone(&vfs) as Arc<dyn Vfs>,
            "",
            0,
            Error::WAL_PAYLOAD_CAP_BYTES,
        )
        .unwrap_or_else(|e| panic!("length {len} must open: {e}"));
        assert_eq!(trimmed.len(), 1, "length {len}: the tail is trimmed");
        assert_eq!(wal.lsn, 0);
        assert_eq!(wal.replay(0).unwrap().len(), 0);
    }
    let vfs = Arc::new(MemoryVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
    append_n(&mut wal, 1);
    write_header(&*vfs, "00000001.log", u32::MAX);
    // The live handle read the segment at open; replay answers the records
    // before the overrunning frame, which is the torn tail it is.
    assert_eq!(wal.replay(0).unwrap().len(), 1);
}

#[test]
fn wal_oversize_append_leaves_lsn_and_file_unchanged() {
    use relate_core::Value;
    let (dir, mut wal) = file_wal();
    let before = std::fs::metadata(dir.path().join("00000001.log"))
        .unwrap()
        .len();
    let ops = [RedoOp::SetNodeProp {
        id: 1,
        key: "large".to_string(),
        value: Value::String("x".repeat(Error::WAL_PAYLOAD_CAP_BYTES as usize).into()),
    }];
    // ADR-0494: the refusal is the capacity family's WalPayload kind —
    // the memory-limit class, its message naming the record and the cap —
    // not a `Storage` prose message to scan back.
    let err = wal.append_record(1, &ops).unwrap_err();
    assert!(
        matches!(
            &err,
            Error::Capacity {
                kind: CapacityKind::WalPayload,
                ..
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("single WAL record"), "{err}");
    assert!(
        err.to_string()
            .contains("per-commit WAL payload cap is 256 MB"),
        "{err}"
    );
    assert_eq!(wal.lsn, 0);
    assert_eq!(wal.commits, 0);
    assert_eq!(wal.bytes, MAGIC.len() as u64);
    assert_eq!(
        std::fs::metadata(dir.path().join("00000001.log"))
            .unwrap()
            .len(),
        before
    );
    assert_eq!(wal.append_commit(2, &[]).unwrap(), 1);
}

#[test]
fn preflighted_append_rejects_stale_proof_before_first_frame() {
    let mut wal = Wal::memory();
    let stale = wal.preflight_record(1, 1, &[]).unwrap();
    wal.append_commit(1, &[]).unwrap();
    assert!(wal.append_preflighted(stale).is_err());
    assert_eq!(wal.lsn, 1);
    assert_eq!(wal.replay(0).unwrap().len(), 1);
    wal.append_commit(2, &[]).unwrap(); // deterministic errors did not poison
}

#[test]
fn a_cap_the_frame_format_cannot_encode_refuses_the_constructor() {
    // The guard fires before any segment byte is created — a truncating
    // bound must never reach the append path — with the same refusal
    // sentence the open-time resolver renders for the knob's own spelling
    // (ADR-0650).
    let over = MAX_RECORD_PAYLOAD + 1;
    let err = Wal::open_notifying(
        Arc::new(MemoryVfs::new()) as Arc<dyn Vfs>,
        "",
        0,
        over,
        &mut |_| {},
    )
    .err()
    .unwrap_or_else(|| panic!("a cap over the frame bound must refuse the open"));
    assert!(matches!(err, Error::Semantic(_)), "{err}");
    assert!(err.to_string().contains("32 bits"), "{err}");
    assert!(err.to_string().contains("WAL payload cap"), "{err}");
    // The read-only constructor and both encoders run the same guard.
    let err = Wal::open_readonly(Arc::new(MemoryVfs::new()) as Arc<dyn Vfs>, "", 0, over)
        .err()
        .unwrap_or_else(|| panic!("a cap over the frame bound must refuse the read-only open"));
    assert!(err.to_string().contains("32 bits"), "{err}");
    let err = EncodedOps::encode_unmetered(&[], over).unwrap_err();
    assert!(err.to_string().contains("32 bits"), "{err}");
}

#[test]
fn the_append_boundary_refuses_a_record_encoded_against_a_larger_cap() {
    // The append boundary is the handle's own admission (ADR-0650): a
    // caller that encoded its record against another bound — a bigger
    // ad-hoc cap, or a direct construction — cannot append a frame this
    // store's resolved cap would have refused at encode.
    let vfs = Arc::new(MemoryVfs::new()) as Arc<dyn Vfs>;
    let (wal, trimmed) = Wal::open_notifying(vfs, "wal", 0, 2048, &mut |_| {}).unwrap();
    assert!(trimmed.is_empty(), "a fresh store holds no torn tail");
    let ops = [RedoOp::SetNodeProp {
        id: 1,
        key: "large".to_string(),
        value: relate_core::Value::String("x".repeat(4096).into()),
    }];
    let encoded = EncodedOps::encode_unmetered(&ops, MAX_RECORD_PAYLOAD).unwrap();
    let err = wal
        .preflight_encoded(1, 1, encoded)
        .err()
        .unwrap_or_else(|| panic!("a 4 KiB record must cross the 2048-byte cap"));
    assert!(
        matches!(
            &err,
            Error::Capacity {
                kind: CapacityKind::WalPayload,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(wal.lsn, 0);
    assert_eq!(wal.replay(0).unwrap().len(), 0);
}

#[test]
fn preflight_encoded_cap_check_accounts_for_stamped_header_bytes() {
    let ops = [RedoOp::SetNodeProp {
        id: 1,
        key: "k".to_string(),
        value: relate_core::Value::String("a".repeat(80).into()),
    }];
    let encoded_for_len = EncodedOps::encode_unmetered(&ops, MAX_RECORD_PAYLOAD).unwrap();
    let stamped = encoded_for_len.stamp(1, 1);
    let stamped_len = stamped.payload().len() as u64;
    let body_only_len = stamped_len - stamped.header_len() as u64;
    let tight_cap = body_only_len + 4;
    assert!(body_only_len < tight_cap && tight_cap < stamped_len);

    let vfs = Arc::new(MemoryVfs::new()) as Arc<dyn Vfs>;
    let (wal, _) = Wal::open_notifying(vfs, "wal", 0, tight_cap, &mut |_| {}).unwrap();
    let encoded = EncodedOps::encode_unmetered(&ops, MAX_RECORD_PAYLOAD).unwrap();
    let err = wal.preflight_encoded(1, 1, encoded).err().unwrap();
    assert!(
        matches!(
            &err,
            Error::Capacity {
                kind: CapacityKind::WalPayload,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(wal.lsn, 0);
}

#[test]
fn a_record_exactly_at_the_cap_is_written_and_one_byte_over_is_refused() {
    // A refusal reports the length it measured, and the stamped payload (the
    // one the cap bounds) is longer than the encoding: chase the reported
    // length upward until the record fits, which is its exact stamped size.
    let ops = fat_record(1_000);
    let wal_with_cap = |cap: u64| {
        Wal::open_with_report(Arc::new(MemoryVfs::new()), "wal", 0, cap)
            .unwrap()
            .0
    };
    let mut len = 1;
    while let Some(err) = wal_with_cap(len).preflight_record(1, 1, &ops).err() {
        let Error::Capacity { used, .. } = err else {
            panic!("a capacity refusal, got {err}");
        };
        assert!(used > len, "the reported length exceeds the cap it broke");
        len = used;
    }

    let mut at_cap = wal_with_cap(len);
    assert_eq!(
        at_cap.append_record(1, &ops).unwrap().lsn,
        1,
        "a payload of exactly the cap fits"
    );

    let under = wal_with_cap(len - 1);
    let Some(err) = under.preflight_record(1, 1, &ops).err() else {
        panic!("one byte over the cap must be refused");
    };
    assert!(
        matches!(err, Error::Capacity { .. }),
        "a typed capacity refusal, got {err}"
    );
}

#[test]
fn a_proof_with_the_right_timestamp_but_the_wrong_lsn_is_refused_and_writes_nothing() {
    let mut wal = Wal::memory();
    let proofs = wal
        .preflight_group([
            (
                5,
                EncodedOps::encode_unmetered(&[], Error::WAL_PAYLOAD_CAP_BYTES).unwrap(),
            ),
            (
                6,
                EncodedOps::encode_unmetered(&[], Error::WAL_PAYLOAD_CAP_BYTES).unwrap(),
            ),
        ])
        .unwrap();
    let mut proofs = proofs.into_iter();
    let first = proofs.next().unwrap();
    let second = proofs.next().unwrap();

    // `second` is for lsn 2 with an advancing timestamp: only its lsn is wrong
    // while the log is still empty.
    assert!(wal.append_preflighted(second).is_err());
    assert_eq!(wal.lsn, 0);
    assert_eq!(wal.replay(0).unwrap().len(), 0);

    assert_eq!(wal.append_preflighted(first).unwrap().lsn, 1);
    assert_eq!(
        wal.replay(0)
            .unwrap()
            .iter()
            .map(|r| r.lsn)
            .collect::<Vec<_>>(),
        vec![1]
    );
}

#[test]
fn a_stamped_payload_exactly_at_the_cap_is_admitted_and_one_byte_over_is_refused() {
    // The encoding is made under the default cap so only the preflight's own
    // check of the stamped payload (the lsn and commit timestamp it adds)
    // decides against the wal's cap.
    let encode =
        || EncodedOps::encode_unmetered(&fat_record(64), Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    let mut wal = Wal::memory();
    let len = wal
        .preflight_encoded(1, 1, encode())
        .unwrap()
        .encoded
        .payload()
        .len() as u64;

    wal.payload_cap = len;
    let proof = wal
        .preflight_encoded(1, 1, encode())
        .expect("a payload exactly at the cap fits");
    assert_eq!(proof.encoded.payload().len() as u64, len);
    assert_eq!(wal.append_preflighted(proof).unwrap().lsn, 1);

    wal.payload_cap = len - 1;
    let Err(err) = wal.preflight_encoded(2, 2, encode()) else {
        panic!("one byte over the cap must be refused");
    };
    assert!(
        matches!(
            &err,
            Error::Capacity {
                kind: CapacityKind::WalPayload,
                used,
                limit,
            } if *used == len && *limit == len - 1
        ),
        "one byte over the cap is a WalPayload capacity refusal naming both: {err}"
    );
}

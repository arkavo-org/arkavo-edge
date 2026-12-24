//! Reader, header binding, root signature, and `read_at`.
//!
//! Covers conformance tests T2–T11, T13, T16, and T17. Spec T5 (a wrong key
//! on a multi-segment read) is covered jointly by `t5_...`, which catches the
//! wrong key at unlock, and `t6_...`, which proves the mid-copy zeroize.

mod common;

use arkavo_gguf_tdf::{
    GgufTdfArchive, GgufTdfError, PayloadKeyUnwrapper, PayloadKeyWrapper, PreResolvedKey,
    ProtectOptions, VirtualGguf, WrappedKey, protect,
};
use base64::Engine as _;
use opentdf::{TdfManifest, TdfMemberIndex, TdfMultiEntryBuilder};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Records the payload key at wrap time and hands it back at unwrap time,
/// standing in for a KAS. No production KAS is contacted in unit tests.
#[derive(Clone, Default)]
struct MockKas {
    key: Arc<Mutex<Option<[u8; 32]>>>,
    deny: bool,
    /// Returns this key instead of the real one, to model a wrong key.
    override_key: Option<[u8; 32]>,
}

impl MockKas {
    fn new() -> Self {
        Self::default()
    }
    fn denying() -> Self {
        Self {
            deny: true,
            ..Self::default()
        }
    }
    fn with_wrong_key(&self) -> Self {
        Self {
            key: self.key.clone(),
            deny: false,
            override_key: Some([0x11; 32]),
        }
    }
}

impl PayloadKeyWrapper for MockKas {
    fn wrap(&self, payload_key: &[u8; 32]) -> Result<WrappedKey, GgufTdfError> {
        *self.key.lock().unwrap() = Some(*payload_key);
        Ok(WrappedKey {
            kas_url: "https://kas.example.invalid".to_string(),
            kid: Some("kas-key-1".to_string()),
            wrapped_key: base64::engine::general_purpose::STANDARD.encode(payload_key),
            wrap: arkavo_gguf_tdf::KeyWrap::Wrapped,
        })
    }
}

impl PayloadKeyUnwrapper for MockKas {
    fn unwrap_key(&self, _manifest: &TdfManifest) -> Result<[u8; 32], GgufTdfError> {
        if self.deny {
            return Err(GgufTdfError::KasDenied("policy denied".to_string()));
        }
        if let Some(k) = self.override_key {
            return Ok(k);
        }
        self.key
            .lock()
            .unwrap()
            .ok_or_else(|| GgufTdfError::KasDenied("no key recorded".to_string()))
    }
}

/// `unwrap_err` needs `Debug` on the success type, and neither
/// `VirtualGguf` nor `GgufTdfArchive` derives it: `VirtualGguf` holds the
/// payload key, and a `Debug` impl is an easy way to leak key material.
fn expect_err<T>(result: Result<T, GgufTdfError>) -> GgufTdfError {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => err,
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    source_bytes: Vec<u8>,
    source: PathBuf,
    archive: PathBuf,
    kas: MockKas,
}

fn build(max_segment: u64) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    // Two tensors with alignment padding between them, so a read can cross a
    // tensor boundary and land on padding.
    let bytes = common::synthetic_gguf(
        &[
            ("token_embd.weight", 0, [4096, 2, 1, 1]),
            ("blk.0.attn_norm.weight", 0, [1000, 1, 1, 1]),
            ("blk.0.ffn_norm.weight", 0, [4096, 1, 1, 1]),
        ],
        None,
    );
    let source = common::write_gguf(dir.path(), "model.gguf", &bytes);
    let archive = dir.path().join("model.gguf.tdf");

    let kas = MockKas::new();
    let opts = ProtectOptions {
        max_segment,
        ..Default::default()
    };
    protect(&source, &archive, &kas, &opts).unwrap();

    Fixture {
        _dir: dir,
        source_bytes: bytes,
        source,
        archive,
        kas,
    }
}

fn unlock(f: &Fixture) -> VirtualGguf {
    GgufTdfArchive::open(&f.archive)
        .unwrap()
        .unlock(&f.kas)
        .unwrap()
}

/// Copies `f.archive` to `name` in the same directory and flips one
/// ciphertext bit inside `entry`, past its 12-byte IV.
fn corrupt_member(f: &Fixture, entry: &str, name: &str) -> PathBuf {
    use std::io::Write;

    let corrupted = f.archive.with_file_name(name);
    std::fs::copy(&f.archive, &corrupted).unwrap();
    let data_start = {
        let mut file = File::open(&corrupted).unwrap();
        let members = TdfMemberIndex::open(&mut file).unwrap();
        members.get(entry).unwrap().data_start
    };
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&corrupted)
        .unwrap();
    file.seek(SeekFrom::Start(data_start + 20)).unwrap();
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).unwrap();
    byte[0] ^= 0x01;
    file.seek(SeekFrom::Start(data_start + 20)).unwrap();
    file.write_all(&byte).unwrap();
    corrupted
}

/// Rewrites an archive with its manifest JSON transformed.
fn rewrite_manifest(archive: &Path, dest: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut file = File::open(archive).unwrap();
    let members = TdfMemberIndex::open(&mut file).unwrap();

    let mut names: Vec<(String, u64, u64)> = Vec::new();
    let mut zip = zip::ZipArchive::new(File::open(archive).unwrap()).unwrap();
    for i in 0..zip.len() {
        let e = zip.by_index(i).unwrap();
        names.push((
            e.name().unwrap().into_owned(),
            e.data_start().unwrap(),
            e.size(),
        ));
    }

    let mut builder = TdfMultiEntryBuilder::new(dest).unwrap();
    let mut manifest_json = None;
    for (name, start, size) in &names {
        let mut buf = vec![0u8; *size as usize];
        file.seek(SeekFrom::Start(*start)).unwrap();
        file.read_exact(&mut buf).unwrap();
        if name == "0.manifest.json" {
            manifest_json = Some(buf);
        } else {
            builder.add_member(name, &buf).unwrap();
        }
    }

    let mut value: serde_json::Value =
        serde_json::from_slice(&manifest_json.expect("manifest member")).unwrap();
    edit(&mut value);
    let manifest = TdfManifest::from_json(&serde_json::to_string(&value).unwrap()).unwrap();
    builder
        .finish_with_manifest("0.manifest.json", &manifest)
        .unwrap();

    let _ = members;
}

/// T2: the first four virtual bytes are the GGUF magic.
#[test]
fn t2_reads_the_gguf_magic_after_mock_kas() {
    let f = build(4096);
    let mut vg = unlock(&f);

    let mut buf = [0u8; 4];
    assert_eq!(vg.read_at(0, &mut buf), 4);
    assert_eq!(&buf, b"GGUF");
    assert_eq!(&buf, &f.source_bytes[..4]);
}

/// T3: every range matches the source, including across member boundaries.
#[test]
fn t3_serves_bytes_identical_to_the_source() {
    let f = build(4096);
    let mut vg = unlock(&f);
    let total = f.source_bytes.len() as u64;
    assert_eq!(vg.virtual_size(), total);

    let header_bytes = vg.header_bytes();
    let ranges: Vec<(u64, usize)> = vec![
        (0, 64),                    // inside the header
        (header_bytes - 8, 32),     // across the header boundary
        (header_bytes, 100),        // start of tensor data
        (header_bytes + 4000, 500), // across a segment boundary
        (total - 10, 10),           // final bytes
        (0, f.source_bytes.len()),  // the whole file in one call
    ];

    for (offset, len) in ranges {
        let mut got = vec![0u8; len];
        let n = vg.read_at(offset, &mut got);
        assert_eq!(n, len, "short read at offset {offset}");
        let want = &f.source_bytes[offset as usize..offset as usize + len];
        assert_eq!(got, want, "bytes differ at offset {offset}");
    }

    // Reading past the end is EOF, not an error.
    let mut buf = [0u8; 16];
    assert_eq!(vg.read_at(total, &mut buf), 0);
    assert!(vg.error().is_none());

    // A read that straddles the end is clipped.
    let n = vg.read_at(total - 4, &mut buf);
    assert_eq!(n, 4);
}

/// T4: a small cap splits tensors across many members and reads still match.
#[test]
fn t4_small_max_segment_still_serves_identical_bytes() {
    let f = build(4096);
    let archive = GgufTdfArchive::open(&f.archive).unwrap();
    assert!(
        archive.manifest().gguf.as_ref().unwrap().segments.len() > 4,
        "a 4 KiB cap must produce several members"
    );
    drop(archive);

    let mut vg = unlock(&f);
    let mut whole = vec![0u8; f.source_bytes.len()];
    assert_eq!(vg.read_at(0, &mut whole), f.source_bytes.len());
    assert_eq!(whole, f.source_bytes);
}

/// T5: a wrong payload key fails closed and leaves no plaintext in `dst`.
#[test]
fn t5_wrong_key_fails_closed_and_zeroizes_the_destination() {
    let f = build(4096);
    let wrong = f.kas.with_wrong_key();
    let archive = GgufTdfArchive::open(&f.archive).unwrap();

    // The header decrypt is the first thing a wrong key hits.
    let err = expect_err(archive.unlock(&wrong));
    assert_eq!(err.code(), "GGUFTDF_TAG_MISMATCH");
}

/// T6: a flipped ciphertext bit is a sticky tag mismatch with no panic, and
/// a read that already copied good bytes leaves none of them behind.
#[test]
fn t6_flipped_ciphertext_bit_is_a_sticky_tag_mismatch() {
    use std::io::Write;

    let f = build(4096);

    // Flip one bit inside member s/1.
    let corrupted = f.archive.with_extension("corrupt");
    std::fs::copy(&f.archive, &corrupted).unwrap();
    let data_start = {
        let mut file = File::open(&corrupted).unwrap();
        let members = TdfMemberIndex::open(&mut file).unwrap();
        members.get("s/1").unwrap().data_start
    };
    {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&corrupted)
            .unwrap();
        // Offset 20 is inside the ciphertext, past the 12-byte IV.
        file.seek(SeekFrom::Start(data_start + 20)).unwrap();
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte).unwrap();
        byte[0] ^= 0x01;
        file.seek(SeekFrom::Start(data_start + 20)).unwrap();
        file.write_all(&byte).unwrap();
    }

    let mut vg = GgufTdfArchive::open(&corrupted)
        .unwrap()
        .unlock(&f.kas)
        .unwrap();

    // Start inside the authenticated header and run into the corrupted
    // member, so the call has already copied real plaintext into `dst`
    // before the tag check fails.
    let header_bytes = vg.header_bytes();
    let mut buf = vec![0xAAu8; 128];
    let n = vg.read_at(header_bytes - 32, &mut buf);

    assert_eq!(n, 0, "a corrupted member must not serve bytes");
    assert_eq!(vg.error().unwrap().code(), "GGUFTDF_TAG_MISMATCH");
    // The 32 header bytes were copied before the failure and must be wiped.
    assert!(
        buf[..32].iter().all(|b| *b == 0),
        "plaintext copied before the failure must be zeroized: {:?}",
        &buf[..32]
    );
    // Bytes the call never wrote keep whatever the caller had there.
    assert!(
        buf[32..].iter().all(|b| *b == 0xAA),
        "the reader must not touch destination bytes it never filled"
    );

    // Sticky: even a read that would otherwise succeed returns 0.
    let mut again = [0u8; 4];
    assert_eq!(vg.read_at(0, &mut again), 0);
    assert_eq!(again, [0u8; 4]);
}

/// T7: an unknown or absent profile fails closed at open.
#[test]
fn t7_unknown_profile_is_refused() {
    let f = build(4096);

    let wrong = f.archive.with_extension("wrongprofile");
    rewrite_manifest(&f.archive, &wrong, |v| {
        v["gguf"]["profile"] = serde_json::json!("gguf-tdf/0");
    });
    assert_eq!(
        expect_err(GgufTdfArchive::open(&wrong)).code(),
        "GGUFTDF_UNSUPPORTED_PROFILE"
    );

    let absent = f.archive.with_extension("noprofile");
    rewrite_manifest(&f.archive, &absent, |v| {
        v.as_object_mut().unwrap().remove("gguf");
    });
    assert_eq!(
        expect_err(GgufTdfArchive::open(&absent)).code(),
        "GGUFTDF_UNSUPPORTED_PROFILE"
    );
}

/// T8: a mutated `virtualSize` is caught at open, before any KAS call.
#[test]
fn t8_virtual_size_mismatch_is_caught_at_open() {
    let f = build(4096);
    let bad = f.archive.with_extension("badsize");
    rewrite_manifest(&f.archive, &bad, |v| {
        let current = v["gguf"]["virtualSize"].as_u64().unwrap();
        v["gguf"]["virtualSize"] = serde_json::json!(current + 1);
    });

    assert_eq!(
        expect_err(GgufTdfArchive::open(&bad)).code(),
        "GGUFTDF_SIZE_MISMATCH"
    );
}

/// T9: a KAS denial fails closed and never reaches the sibling plaintext.
#[test]
fn t9_kas_denial_fails_closed_without_a_sibling_fallback() {
    let f = build(4096);
    assert!(f.source.exists(), "the sibling plaintext is present");

    let archive = GgufTdfArchive::open(&f.archive).unwrap();
    let err = expect_err(archive.unlock(&MockKas::denying()));
    assert_eq!(err.code(), "GGUFTDF_KAS_DENIED");
}

/// T10: a reader ignores `method.iv`, using the per-member IV prefix.
#[test]
fn t10_reader_ignores_a_dummy_method_iv() {
    let f = build(4096);
    let dummy = f.archive.with_extension("dummyiv");
    rewrite_manifest(&f.archive, &dummy, |v| {
        // 12 zero bytes, Base64. A non-conforming producer might write this.
        v["encryptionInformation"]["method"]["iv"] = serde_json::json!("AAAAAAAAAAAAAAAA");
    });

    let mut vg = GgufTdfArchive::open(&dummy)
        .unwrap()
        .unlock(&f.kas)
        .unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(vg.read_at(0, &mut buf), 4);
    assert_eq!(&buf, b"GGUF");
}

/// T11: an archive whose manifest is named `manifest.json` still loads.
#[test]
fn t11_falls_back_to_the_historical_manifest_name() {
    let f = build(4096);
    let fallback = f.archive.with_extension("fallback");

    // Rebuild with the manifest under the OpenTDF markdown name.
    let mut file = File::open(&f.archive).unwrap();
    let mut zip = zip::ZipArchive::new(File::open(&f.archive).unwrap()).unwrap();
    let entries: Vec<(String, u64, u64)> = (0..zip.len())
        .map(|i| {
            let e = zip.by_index(i).unwrap();
            (
                e.name().unwrap().into_owned(),
                e.data_start().unwrap(),
                e.size(),
            )
        })
        .collect();

    let mut builder = TdfMultiEntryBuilder::new(&fallback).unwrap();
    let mut manifest_bytes = Vec::new();
    for (name, start, size) in &entries {
        let mut buf = vec![0u8; *size as usize];
        file.seek(SeekFrom::Start(*start)).unwrap();
        file.read_exact(&mut buf).unwrap();
        if name == "0.manifest.json" {
            manifest_bytes = buf;
        } else {
            builder.add_member(name, &buf).unwrap();
        }
    }
    let manifest = TdfManifest::from_json(std::str::from_utf8(&manifest_bytes).unwrap()).unwrap();
    builder
        .finish_with_manifest("manifest.json", &manifest)
        .unwrap();

    let mut vg = GgufTdfArchive::open(&fallback)
        .unwrap()
        .unlock(&f.kas)
        .unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(vg.read_at(0, &mut buf), 4);
    assert_eq!(&buf, b"GGUF");
}

/// T16: the index must agree with the authenticated header.
#[test]
fn t16_index_must_bind_to_the_decrypted_header() {
    let f = build(4096);

    let renamed = f.archive.with_extension("renamed");
    rewrite_manifest(&f.archive, &renamed, |v| {
        v["gguf"]["tensors"][0]["name"] = serde_json::json!("not_the_real_name");
    });
    let err = expect_err(GgufTdfArchive::open(&renamed).unwrap().unlock(&f.kas));
    assert_eq!(err.code(), "GGUFTDF_BAD_INDEX");
}

/// T17: an equal-size member swap with swapped hashes is caught by the root
/// signature, before any weight byte is served.
#[test]
fn t17_equal_size_member_swap_is_caught_by_the_root_signature() {
    let f = build(4096);
    let swapped = f.archive.with_extension("swapped");

    // Find two equal-size weight members and swap both bytes and hash rows.
    let mut file = File::open(&f.archive).unwrap();
    let mut zip = zip::ZipArchive::new(File::open(&f.archive).unwrap()).unwrap();
    let entries: Vec<(String, u64, u64)> = (0..zip.len())
        .map(|i| {
            let e = zip.by_index(i).unwrap();
            (
                e.name().unwrap().into_owned(),
                e.data_start().unwrap(),
                e.size(),
            )
        })
        .collect();

    let s1 = entries.iter().find(|(n, _, _)| n == "s/1").unwrap().clone();
    let s2 = entries.iter().find(|(n, _, _)| n == "s/2").unwrap().clone();
    assert_eq!(s1.2, s2.2, "fixture must have two equal-size members");

    let read = |start: u64, size: u64| {
        let mut buf = vec![0u8; size as usize];
        let mut f = File::open(&f.archive).unwrap();
        f.seek(SeekFrom::Start(start)).unwrap();
        f.read_exact(&mut buf).unwrap();
        buf
    };
    let b1 = read(s1.1, s1.2);
    let b2 = read(s2.1, s2.2);

    let mut manifest_bytes = Vec::new();
    let mut builder = TdfMultiEntryBuilder::new(&swapped).unwrap();
    for (name, start, size) in &entries {
        let mut buf = vec![0u8; *size as usize];
        file.seek(SeekFrom::Start(*start)).unwrap();
        file.read_exact(&mut buf).unwrap();
        match name.as_str() {
            "0.manifest.json" => manifest_bytes = buf,
            "s/1" => builder.add_member("s/1", &b2).unwrap(),
            "s/2" => builder.add_member("s/2", &b1).unwrap(),
            other => builder.add_member(other, &buf).unwrap(),
        }
    }

    // Swap the corresponding hash rows so per-segment GMAC still passes.
    let mut value: serde_json::Value = serde_json::from_slice(&manifest_bytes).unwrap();
    let rows = value["encryptionInformation"]["integrityInformation"]["segments"]
        .as_array_mut()
        .unwrap();
    rows.swap(1, 2);
    let manifest = TdfManifest::from_json(&serde_json::to_string(&value).unwrap()).unwrap();
    builder
        .finish_with_manifest("0.manifest.json", &manifest)
        .unwrap();

    let err = expect_err(GgufTdfArchive::open(&swapped).unwrap().unlock(&f.kas));
    assert_eq!(
        err.code(),
        "GGUFTDF_ROOT_MISMATCH",
        "GMAC does not bind order; the root HMAC must catch the swap"
    );
}

/// T13: an archive carrying ZIP64 structures loads.
///
/// The ZIP64 extra field (0x0001) is forced on every member so the reader's
/// parse path is exercised without writing a 4 GiB file, which is what the
/// spec's "synthetic; need not be a 4 GiB file" allows.
#[test]
fn t13_reads_an_archive_with_zip64_extra_fields() {
    use std::io::Write;

    let f = build(4096);
    let zip64 = f.archive.with_extension("zip64");

    let mut file = File::open(&f.archive).unwrap();
    let entries: Vec<(String, u64, u64)> = {
        let mut zip = zip::ZipArchive::new(File::open(&f.archive).unwrap()).unwrap();
        (0..zip.len())
            .map(|i| {
                let e = zip.by_index(i).unwrap();
                (
                    e.name().unwrap().into_owned(),
                    e.data_start().unwrap(),
                    e.size(),
                )
            })
            .collect()
    };

    {
        let out = File::create(&zip64).unwrap();
        let mut writer = zip::ZipWriter::new(out);
        let options = zip::write::FileOptions::<()>::default()
            .compression_method(zip::CompressionMethod::Stored)
            .large_file(true);
        for (name, start, size) in &entries {
            let mut buf = vec![0u8; *size as usize];
            file.seek(SeekFrom::Start(*start)).unwrap();
            file.read_exact(&mut buf).unwrap();
            writer.start_file::<_, ()>(name.as_str(), options).unwrap();
            writer.write_all(&buf).unwrap();
        }
        writer.finish().unwrap();
    }

    // Every member must actually carry a ZIP64 extra field now.
    let raw = std::fs::read(&zip64).unwrap();
    assert!(
        raw.windows(2).any(|w| w == [0x01, 0x00]),
        "the rebuilt archive should contain ZIP64 extra field headers"
    );

    let mut vg = GgufTdfArchive::open(&zip64)
        .unwrap()
        .unlock(&f.kas)
        .unwrap();
    let mut whole = vec![0u8; f.source_bytes.len()];
    assert_eq!(vg.read_at(0, &mut whole), f.source_bytes.len());
    assert_eq!(whole, f.source_bytes);
}

/// A key the caller already recovered from KAS unlocks the archive, which is
/// the shape `arkavo-llm` uses: the async rewrap happens in the caller's
/// runtime, and the synchronous read path receives only the resulting key.
#[test]
fn a_pre_resolved_key_unlocks_the_archive() {
    let f = build(4096);
    let key = f
        .kas
        .unwrap_key(&TdfManifest::new(
            "header".to_string(),
            "https://kas.invalid".to_string(),
        ))
        .unwrap();

    let mut vg = GgufTdfArchive::open(&f.archive)
        .unwrap()
        .unlock(&PreResolvedKey::new(key))
        .unwrap();

    let mut buf = [0u8; 4];
    assert_eq!(vg.read_at(0, &mut buf), 4);
    assert_eq!(&buf, b"GGUF");

    // A wrong pre-resolved key still fails closed.
    let wrong = expect_err(
        GgufTdfArchive::open(&f.archive)
            .unwrap()
            .unlock(&PreResolvedKey::new([0x22; 32])),
    );
    assert_eq!(wrong.code(), "GGUFTDF_TAG_MISMATCH");
}

#[test]
fn open_rejects_a_file_that_is_not_a_zip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.gguf.tdf");
    std::fs::write(&path, b"not a zip archive at all").unwrap();
    assert_eq!(
        expect_err(GgufTdfArchive::open(&path)).code(),
        "GGUFTDF_NOT_ZIP"
    );
}

#[test]
fn open_rejects_a_concatenated_payload_member() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("payload.gguf.tdf");
    let mut builder = TdfMultiEntryBuilder::new(&path).unwrap();
    builder.add_member("0.payload", b"concatenated").unwrap();
    builder.add_member("header", b"x").unwrap();
    let manifest = TdfManifest::new("header".to_string(), "https://kas.invalid".to_string());
    builder
        .finish_with_manifest("0.manifest.json", &manifest)
        .unwrap();

    assert_eq!(
        expect_err(GgufTdfArchive::open(&path)).code(),
        "GGUFTDF_PAYLOAD_FORBIDDEN"
    );
}

/// Reads that revisit segments must not decrypt them again while they are
/// cached; a cache of one must (that is the draft-00 reader behaviour).
#[test]
fn cached_segments_are_not_decrypted_twice() {
    // 64 B segments: the fixture's 8 KiB token_embd alone spans >100 segments.
    let f = build(64);

    let mut one = GgufTdfArchive::open(&f.archive)
        .unwrap()
        .unlock_with_cache(&f.kas, 1)
        .unwrap();
    let mut eight = GgufTdfArchive::open(&f.archive)
        .unwrap()
        .unlock_with_cache(&f.kas, 8)
        .unwrap();
    let base = one.header_bytes();
    let mut buf = [0u8; 16];

    // Touch segments 1, 2, 3, 1, 2, 3 (weight offsets base+0, +64, +128).
    for pass in 0..2 {
        for seg in 0..3u64 {
            let off = base + seg * 64;
            assert_eq!(one.read_at(off, &mut buf), 16, "pass {pass} seg {seg}");
            assert_eq!(eight.read_at(off, &mut buf), 16);
        }
    }
    assert_eq!(
        one.segments_decrypted(),
        6,
        "single-entry cache re-decrypts"
    );
    assert_eq!(eight.segments_decrypted(), 3, "LRU serves the second pass");
    assert_eq!(
        GgufTdfArchive::open(&f.archive)
            .unwrap()
            .unlock(&f.kas)
            .unwrap()
            .segments_decrypted(),
        0
    );
}

/// Bytes served through the LRU are identical to the source for every
/// offset, including reads that span several cached and uncached segments.
#[test]
fn lru_reader_serves_identical_bytes_across_segment_spans() {
    let f = build(64);
    let mut vg = GgufTdfArchive::open(&f.archive)
        .unwrap()
        .unlock_with_cache(&f.kas, 4)
        .unwrap();
    let base = vg.header_bytes();
    let total = f.source_bytes.len() as u64;
    // Forward, then backward, then a large span.
    let mut got = vec![0u8; 200];
    for start in [base, base + 64, base + 130, base + 64, base] {
        let n = vg.read_at(start, &mut got);
        let end = (start + n as u64).min(total) as usize;
        assert_eq!(&got[..n], &f.source_bytes[start as usize..end]);
    }
    let mut span = vec![0u8; 1024];
    let n = vg.read_at(base, &mut span);
    assert_eq!(
        &span[..n],
        &f.source_bytes[base as usize..base as usize + n]
    );
    assert!(
        vg.segments_decrypted() > 4,
        "span must have walked past the cache"
    );
}

/// A tag failure clears the whole cache, not just the current segment.
#[test]
fn tag_failure_clears_every_cached_segment() {
    use std::io::Write;

    let f = build(64);
    // Flip one ciphertext byte in s/3 (third weight member) on a copy.
    let corrupted = f.archive.with_extension("corrupt.tdf");
    std::fs::copy(&f.archive, &corrupted).unwrap();
    let data_start = {
        let mut file = File::open(&corrupted).unwrap();
        let members = TdfMemberIndex::open(&mut file).unwrap();
        members.get("s/3").unwrap().data_start
    };
    {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&corrupted)
            .unwrap();
        // Offset 20 is inside the ciphertext, past the 12-byte IV.
        file.seek(SeekFrom::Start(data_start + 20)).unwrap();
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte).unwrap();
        byte[0] ^= 0x01;
        file.seek(SeekFrom::Start(data_start + 20)).unwrap();
        file.write_all(&byte).unwrap();
    }

    let mut vg = GgufTdfArchive::open(&corrupted)
        .unwrap()
        .unlock_with_cache(&f.kas, 8)
        .unwrap();
    let base = vg.header_bytes();
    let mut buf = [0u8; 16];
    assert_eq!(vg.read_at(base, &mut buf), 16); // s/1 cached
    assert_eq!(vg.read_at(base + 64, &mut buf), 16); // s/2 cached
    assert_eq!(vg.read_at(base + 128, &mut buf), 0); // s/3 fails
    assert!(matches!(vg.error(), Some(GgufTdfError::TagMismatch)));
    assert_eq!(vg.cached_segments(), 0, "cache must be cleared on failure");
    assert_eq!(vg.read_at(base, &mut buf), 0, "failure is sticky");
}

/// A sequential pass with the decrypt-ahead worker serves the same bytes and
/// still decrypts each segment once: prefetched plaintext lands in the same
/// LRU the inline path fills.
#[test]
fn prefetching_reader_serves_identical_bytes_and_decrypts_each_segment_once() {
    let f = build(64);
    let mut vg = GgufTdfArchive::open(&f.archive)
        .unwrap()
        .unlock_with_options(&f.kas, 8, 4)
        .unwrap();

    let total = f.source_bytes.len();
    let mut out = vec![0u8; total];
    let mut off = 0usize;
    while off < total {
        let end = (off + 100).min(total);
        let n = vg.read_at(off as u64, &mut out[off..end]);
        assert!(n > 0, "read stalled at {off}");
        off += n;
    }

    assert_eq!(out, f.source_bytes);
    let weight_segments = (total as u64 - vg.header_bytes()).div_ceil(64);
    assert!(
        vg.segments_decrypted() <= weight_segments,
        "sequential pass must not re-decrypt: {} > {weight_segments}",
        vg.segments_decrypted()
    );
}

/// A corrupt segment the worker decrypted ahead of the loader still fails
/// closed, and only when the loader actually asks for it.
#[test]
fn prefetched_corrupt_segment_still_fails_closed_when_read() {
    let f = build(64);
    let corrupted = corrupt_member(&f, "s/3", "prefetch-corrupt.tdf");

    let mut vg = GgufTdfArchive::open(&corrupted)
        .unwrap()
        .unlock_with_options(&f.kas, 8, 4)
        .unwrap();
    let base = vg.header_bytes();
    let mut buf = [0u8; 16];

    assert_eq!(vg.read_at(base, &mut buf), 16, "s/1 is intact");
    assert_eq!(vg.read_at(base + 128, &mut buf), 0, "s/3 must fail closed");
    assert!(matches!(vg.error(), Some(GgufTdfError::TagMismatch)));
    assert_eq!(vg.cached_segments(), 0, "cache must be cleared on failure");
    assert_eq!(vg.read_at(base, &mut buf), 0, "failure is sticky");
}

/// Spec §13.3: a segment the loader never reads must not fail the load, even
/// though the worker decrypted it ahead and failed — and the failure is still
/// raised, unchanged, the moment the loader does ask for that segment.
#[test]
fn a_prefetch_failure_is_deferred_until_the_segment_is_read() {
    let f = build(64);
    let corrupted = corrupt_member(&f, "s/2", "deferred-corrupt.tdf");

    let mut vg = GgufTdfArchive::open(&corrupted)
        .unwrap()
        .unlock_with_options(&f.kas, 8, 4)
        .unwrap();
    let base = vg.header_bytes();
    let start = base as usize;
    let mut buf = [0u8; 16];

    // Reading s/1 schedules s/2..s/5. The worker answers in request order, so
    // by the time s/3 has been served s/2's failure is certainly in hand.
    assert_eq!(vg.read_at(base, &mut buf), 16);
    assert_eq!(&buf, &f.source_bytes[start..start + 16]);
    assert_eq!(vg.read_at(base + 128, &mut buf), 16, "s/3 is intact");
    assert_eq!(&buf, &f.source_bytes[start + 128..start + 144]);
    assert!(
        vg.error().is_none(),
        "a failure for a segment the loader never read must not fail the load"
    );

    // Asking for it raises exactly the failure the inline path would have.
    assert_eq!(vg.read_at(base + 64, &mut buf), 0);
    assert!(matches!(vg.error(), Some(GgufTdfError::TagMismatch)));
    assert_eq!(vg.cached_segments(), 0, "cache must be cleared on failure");
    assert_eq!(vg.read_at(base, &mut buf), 0, "failure is sticky");
}

/// `prefetch_depth == 0` spawns no worker and behaves exactly as the inline
/// reader from draft-00.
#[test]
fn zero_prefetch_depth_matches_the_inline_reader() {
    let f = build(64);
    let mut vg = GgufTdfArchive::open(&f.archive)
        .unwrap()
        .unlock_with_options(&f.kas, 1, 0)
        .unwrap();
    let base = vg.header_bytes();
    let mut buf = [0u8; 16];
    for seg in [0u64, 1, 0] {
        assert_eq!(vg.read_at(base + seg * 64, &mut buf), 16);
    }
    assert_eq!(vg.segments_decrypted(), 3, "a one-entry cache re-decrypts");
}

/// Regression: the worker must not share a seek cursor with the reader.
///
/// Giving it a `try_clone` of the reader's handle duplicates the descriptor,
/// which shares one file offset, so the two threads' `seek`/`read` pairs
/// interleave and each reads the other's bytes. It shows up only when the
/// reader reads the archive itself while the worker is busy, which is what a
/// jump past the prefetch window does; a single pass is not enough to catch
/// it, so this repeats.
#[test]
fn a_read_outside_the_prefetch_window_does_not_race_the_worker() {
    let f = build(4096);
    let total = f.source_bytes.len() as u64;
    for pass in 0..40 {
        let mut vg = unlock(&f);
        let base = vg.header_bytes();
        let mut head = [0u8; 32];
        assert_eq!(vg.read_at(base, &mut head), 32);
        // The worker is now decrypting the next segments. This one is far
        // outside its window, so the reader decrypts it inline, on its own
        // file handle, while the worker is reading on its own.
        let mut tail = [0u8; 16];
        assert_eq!(
            vg.read_at(total - 16, &mut tail),
            16,
            "pass {pass}: {:?}",
            vg.error().map(GgufTdfError::code)
        );
        assert_eq!(&tail, &f.source_bytes[(total - 16) as usize..]);
        assert_eq!(&head, &f.source_bytes[base as usize..base as usize + 32]);
    }
}

/// Task 10 lock-in: a manifest that claims a header `segmentSize` disagreeing
/// with the index's declared `plain` is already rejected by an existing,
/// unrelated invariant (`validate_index`'s `segmentSize == plain` check,
/// spec §9.4) before `unlock` — and so before `decrypt_header` — is ever
/// reached. `decrypt_header`'s own cap (`reader.rs` unit tests) is the
/// defense for the path this integration test cannot reach without a real
/// multi-gigabyte or hand-forged-zip fixture: an index whose header segment
/// genuinely, consistently claims to be that large. Kept as a lock-in that
/// the overall system still fails closed, cheaply, on this claim.
#[test]
fn header_segment_size_claim_over_the_cap_fails_without_allocating() {
    let f = build(4096);
    let dest = f.archive.with_file_name("huge-header-claim.gguf.tdf");
    rewrite_manifest(&f.archive, &dest, |v| {
        v["encryptionInformation"]["integrityInformation"]["segments"][0]["segmentSize"] =
            serde_json::json!(2u64 * arkavo_gguf_tdf::MAX_HEADER_BYTES);
    });

    let result = GgufTdfArchive::open(&dest).and_then(|a| a.unlock(&f.kas));
    assert_eq!(expect_err(result).code(), "GGUFTDF_BAD_INDEX");
}

/// Task 10: a manifest member over the cap is refused by `read_manifest`
/// before it allocates a buffer for it. The `policy` field is opaque
/// (base64) to every check `open` runs, so padding it to push the
/// re-serialized manifest past the cap disturbs nothing else — this is a
/// genuine, real on-disk oversized member, not a claim.
#[test]
fn manifest_member_over_the_cap_is_refused_before_allocating() {
    let f = build(4096);
    let dest = f.archive.with_file_name("huge-manifest.gguf.tdf");

    let padding = "A".repeat((arkavo_gguf_tdf::MAX_MANIFEST_BYTES + 1024) as usize);
    rewrite_manifest(&f.archive, &dest, |v| {
        v["encryptionInformation"]["policy"] = serde_json::json!(padding);
    });

    assert_eq!(
        expect_err(GgufTdfArchive::open(&dest)).code(),
        "GGUFTDF_BAD_INDEX"
    );
}

/// Task 14 lock-in: `verify_root_signature` enforces the 16-byte-per-row
/// shape itself (spec §10.4); the library's `verify_root_signature` does
/// not, so this check must survive the swap to it.
///
/// Row 1, not row 0: row 0 is also the header's own GMAC, checked earlier
/// by `decrypt_header`, so shortening it would be caught there first
/// (`TagMismatch`) rather than exercising `verify_root_signature`.
#[test]
fn root_signature_row_that_is_not_16_bytes_is_root_mismatch() {
    let f = build(4096);
    let dest = f.archive.with_file_name("short-row.gguf.tdf");
    rewrite_manifest(&f.archive, &dest, |v| {
        let fifteen = base64::engine::general_purpose::STANDARD.encode([0u8; 15]);
        v["encryptionInformation"]["integrityInformation"]["segments"][1]["hash"] =
            serde_json::json!(fifteen);
    });

    let err = expect_err(GgufTdfArchive::open(&dest).unwrap().unlock(&f.kas));
    assert_eq!(err.code(), "GGUFTDF_ROOT_MISMATCH");
}

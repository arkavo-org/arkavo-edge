//! Header-only GGUF v3 metadata reader.
//!
//! Reads magic, version, counts and the `general.*` keys that name a model, so
//! a weights file can be described without loading its tensors. Everything in
//! the header is untrusted input: no buffer is sized from a declared length
//! until that length has been checked against both a fixed cap and the bytes
//! the file really has left.
//!
//! This is deliberately not `arkavo-gguf-tdf`'s parser. That one returns
//! alignment and tensor layout for the protect path and brings OpenTDF and zip
//! with it; this crate needs three keys and must stay light enough for every
//! agent to link.

use crate::{AttestationError, Result};
use std::io::{Read, Seek, SeekFrom};

const GGUF_MAGIC: [u8; 4] = *b"GGUF";

/// The only container version accepted, matching `arkavo-gguf-tdf`, so a file
/// cannot be describable here yet rejected on the protected-load path.
const GGUF_VERSION: u32 = 3;

/// Largest string this reader will materialize. GGUF caps metadata keys at
/// 65535 bytes and `arkavo-gguf-tdf` applies the same bound; a longer key or
/// `general.*` value is a malformed or hostile file.
pub const MAX_STRING_BYTES: u64 = 65_535;

/// Smallest encoding of one key/value pair: an empty key (8-byte length), a
/// 4-byte type tag and a 1-byte value. Rejects a forged pair count up front.
const MIN_KV_BYTES: u64 = 13;

/// A string is at least its 8-byte length prefix.
const MIN_STRING_BYTES: u64 = 8;

/// GGUF metadata value type tags, per the GGUF specification.
mod value_type {
    pub const UINT8: u32 = 0;
    pub const INT8: u32 = 1;
    pub const UINT16: u32 = 2;
    pub const INT16: u32 = 3;
    pub const UINT32: u32 = 4;
    pub const INT32: u32 = 5;
    pub const FLOAT32: u32 = 6;
    pub const BOOL: u32 = 7;
    pub const STRING: u32 = 8;
    pub const ARRAY: u32 = 9;
    pub const UINT64: u32 = 10;
    pub const INT64: u32 = 11;
    pub const FLOAT64: u32 = 12;
}

/// Descriptive metadata read from a GGUF header.
///
/// These are the file's own claims about itself. Nothing here is checked
/// against the tensors, so a file can name any architecture or model it likes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GgufMetadata {
    pub version: u32,
    pub tensor_count: u64,
    pub architecture: Option<String>,
    pub name: Option<String>,
    pub file_type: Option<u32>,
}

impl GgufMetadata {
    /// Human-readable quantization label derived from `general.file_type`.
    pub fn quantization(&self) -> Option<String> {
        self.file_type.map(file_type_name)
    }
}

/// Parse the metadata block of a GGUF stream, starting from its first byte.
pub fn parse<R: Read + Seek>(reader: &mut R) -> Result<GgufMetadata> {
    let mut header = Header::open(reader)?;

    if header.read_array::<4>()? != GGUF_MAGIC {
        return Err(AttestationError::Model("not a GGUF file".to_string()));
    }
    let version = header.read_u32()?;
    if version != GGUF_VERSION {
        return Err(AttestationError::Model(format!(
            "unsupported GGUF version {version}; only version {GGUF_VERSION} is read"
        )));
    }
    let tensor_count = header.read_u64()?;
    let kv_count = header.read_u64()?;
    if kv_count > header.remaining / MIN_KV_BYTES {
        return Err(malformed(format!(
            "{kv_count} metadata pairs declared, more than the file can hold"
        )));
    }

    let mut meta = GgufMetadata {
        version,
        tensor_count,
        ..GgufMetadata::default()
    };
    for _ in 0..kv_count {
        let key = header.read_string()?;
        let vt = header.read_u32()?;
        match key.as_str() {
            "general.architecture" => meta.architecture = Some(header.expect_string(vt, &key)?),
            "general.name" => meta.name = Some(header.expect_string(vt, &key)?),
            "general.file_type" => meta.file_type = Some(header.expect_u32(vt, &key)?),
            _ => header.skip_value(vt)?,
        }
    }
    Ok(meta)
}

/// A GGUF stream plus the number of bytes it has left.
///
/// Seeking past the end of a file succeeds, so a skip that trusted a declared
/// length would accept a truncated header. Every read and skip is charged
/// against `remaining` first, which also bounds each loop by the file's size.
struct Header<'a, R> {
    reader: &'a mut R,
    remaining: u64,
}

impl<'a, R: Read + Seek> Header<'a, R> {
    fn open(reader: &'a mut R) -> Result<Self> {
        let remaining = reader.seek(SeekFrom::End(0)).map_err(malformed)?;
        reader.seek(SeekFrom::Start(0)).map_err(malformed)?;
        Ok(Self { reader, remaining })
    }

    /// Reserve `n` bytes of the stream, failing if the file is shorter.
    fn charge(&mut self, n: u64) -> Result<()> {
        self.remaining = self.remaining.checked_sub(n).ok_or_else(|| {
            malformed(format!(
                "truncated: {n} bytes declared, {} left in the file",
                self.remaining
            ))
        })?;
        Ok(())
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.charge(N as u64)?;
        let mut buf = [0u8; N];
        self.reader.read_exact(&mut buf).map_err(malformed)?;
        Ok(buf)
    }

    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read_array()?))
    }

    fn read_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.read_array()?))
    }

    /// GGUF strings are UTF-8 with a `u64` length prefix and no terminator.
    fn read_string(&mut self) -> Result<String> {
        let len = self.read_u64()?;
        if len > MAX_STRING_BYTES {
            return Err(malformed(format!(
                "string of {len} bytes exceeds the {MAX_STRING_BYTES}-byte limit"
            )));
        }
        self.charge(len)?;
        // `len` is at most MAX_STRING_BYTES and no more than the file holds.
        let mut buf = vec![0u8; len as usize];
        self.reader.read_exact(&mut buf).map_err(malformed)?;
        String::from_utf8(buf).map_err(|e| malformed(format!("string is not UTF-8: {e}")))
    }

    fn expect_string(&mut self, vt: u32, key: &str) -> Result<String> {
        if vt != value_type::STRING {
            return Err(malformed(format!(
                "key '{key}' expected a string, got value type {vt}"
            )));
        }
        self.read_string()
    }

    fn expect_u32(&mut self, vt: u32, key: &str) -> Result<u32> {
        if vt != value_type::UINT32 {
            return Err(malformed(format!(
                "key '{key}' expected a uint32, got value type {vt}"
            )));
        }
        self.read_u32()
    }

    /// Move past `n` bytes without reading them.
    fn skip(&mut self, n: u64) -> Result<()> {
        self.charge(n)?;
        let offset = i64::try_from(n).map_err(|_| malformed("offset too large"))?;
        // `seek_relative` keeps a `BufReader`'s buffer, which matters for the
        // hundred-thousand-entry token tables real headers carry.
        self.reader.seek_relative(offset).map_err(malformed)
    }

    /// A skipped string is never buffered, so only the file's length bounds
    /// it: chat templates may legitimately exceed the cap on materialized ones.
    fn skip_string(&mut self) -> Result<()> {
        let len = self.read_u64()?;
        self.skip(len)
    }

    /// Advance past a value of type `vt` without interpreting it.
    fn skip_value(&mut self, vt: u32) -> Result<()> {
        if let Some(width) = scalar_width(vt) {
            return self.skip(width);
        }
        match vt {
            value_type::STRING => self.skip_string(),
            value_type::ARRAY => self.skip_array(),
            _ => Err(malformed(format!("unknown value type {vt}"))),
        }
    }

    fn skip_array(&mut self) -> Result<()> {
        let elem_type = self.read_u32()?;
        let count = self.read_u64()?;
        if let Some(width) = scalar_width(elem_type) {
            let total = count
                .checked_mul(width)
                .ok_or_else(|| malformed("array size overflows"))?;
            return self.skip(total);
        }
        if elem_type != value_type::STRING {
            // Covers nested arrays, which `arkavo-gguf-tdf` rejects too.
            return Err(malformed(format!(
                "unsupported array element type {elem_type}"
            )));
        }
        if count > self.remaining / MIN_STRING_BYTES {
            return Err(malformed(format!(
                "array of {count} strings declared, more than the file can hold"
            )));
        }
        for _ in 0..count {
            self.skip_string()?;
        }
        Ok(())
    }
}

/// Byte width of a fixed-size scalar value type, or `None` for variable types.
fn scalar_width(vt: u32) -> Option<u64> {
    Some(match vt {
        value_type::UINT8 | value_type::INT8 | value_type::BOOL => 1,
        value_type::UINT16 | value_type::INT16 => 2,
        value_type::UINT32 | value_type::INT32 | value_type::FLOAT32 => 4,
        value_type::UINT64 | value_type::INT64 | value_type::FLOAT64 => 8,
        _ => return None,
    })
}

/// Map a `general.file_type` (`llama_ftype`) enum value to a quantization name.
fn file_type_name(ft: u32) -> String {
    let name = match ft {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        19 => "IQ2_XXS",
        20 => "IQ2_XS",
        21 => "Q2_K_S",
        22 => "IQ3_XS",
        23 => "IQ3_XXS",
        24 => "IQ1_S",
        25 => "IQ4_NL",
        26 => "IQ3_S",
        27 => "IQ3_M",
        28 => "IQ2_S",
        29 => "IQ2_M",
        30 => "IQ4_XS",
        31 => "IQ1_M",
        32 => "BF16",
        _ => return format!("ftype-{ft}"),
    };
    name.to_string()
}

fn malformed(detail: impl std::fmt::Display) -> AttestationError {
    AttestationError::Model(format!("malformed GGUF header: {detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkavo_test_macros::spec;
    use std::io::Cursor;

    fn put_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    /// Magic, version 3, `tensor_count`, `kv_count`: the fixed 24-byte prefix.
    fn prefix(tensor_count: u64, kv_count: u64) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&GGUF_MAGIC);
        b.extend_from_slice(&GGUF_VERSION.to_le_bytes());
        b.extend_from_slice(&tensor_count.to_le_bytes());
        b.extend_from_slice(&kv_count.to_le_bytes());
        b
    }

    /// A prefix followed by one pair whose key is `k` and whose type is `vt`;
    /// the caller appends the value bytes under test.
    fn one_kv(k: &str, vt: u32) -> Vec<u8> {
        let mut b = prefix(0, 1);
        put_str(&mut b, k);
        b.extend_from_slice(&vt.to_le_bytes());
        b
    }

    fn array_header(elem_type: u32, count: u64) -> Vec<u8> {
        let mut b = one_kv("some.array", value_type::ARRAY);
        b.extend_from_slice(&elem_type.to_le_bytes());
        b.extend_from_slice(&count.to_le_bytes());
        b
    }

    fn parse_err(bytes: Vec<u8>) -> String {
        parse(&mut Cursor::new(bytes)).unwrap_err().to_string()
    }

    /// A GGUF v3 header exercising scalar, string, scalar-array and
    /// string-array value types so the skip path is covered.
    fn synthetic_gguf() -> Vec<u8> {
        let mut b = prefix(291, 6);

        put_str(&mut b, "general.architecture");
        b.extend_from_slice(&value_type::STRING.to_le_bytes());
        put_str(&mut b, "llama");

        put_str(&mut b, "general.name");
        b.extend_from_slice(&value_type::STRING.to_le_bytes());
        put_str(&mut b, "Test Model");

        put_str(&mut b, "general.file_type");
        b.extend_from_slice(&value_type::UINT32.to_le_bytes());
        b.extend_from_slice(&15u32.to_le_bytes());

        put_str(&mut b, "llama.scalar_array");
        b.extend_from_slice(&value_type::ARRAY.to_le_bytes());
        b.extend_from_slice(&value_type::UINT32.to_le_bytes());
        b.extend_from_slice(&3u64.to_le_bytes());
        b.extend_from_slice(&[0u8; 12]);

        put_str(&mut b, "tokenizer.ggml.tokens");
        b.extend_from_slice(&value_type::ARRAY.to_le_bytes());
        b.extend_from_slice(&value_type::STRING.to_le_bytes());
        b.extend_from_slice(&2u64.to_le_bytes());
        put_str(&mut b, "a");
        put_str(&mut b, "bb");

        put_str(&mut b, "tokenizer.chat_template");
        b.extend_from_slice(&value_type::STRING.to_le_bytes());
        put_str(&mut b, "{{ messages }}");
        b
    }

    #[test]
    #[spec("ATT-008")]
    fn parses_general_metadata() {
        let meta = parse(&mut Cursor::new(synthetic_gguf())).expect("parse");
        assert_eq!(meta.version, 3);
        assert_eq!(meta.tensor_count, 291);
        assert_eq!(meta.architecture.as_deref(), Some("llama"));
        assert_eq!(meta.name.as_deref(), Some("Test Model"));
        assert_eq!(meta.file_type, Some(15));
        assert_eq!(meta.quantization().as_deref(), Some("Q4_K_M"));
    }

    #[test]
    #[spec("ATT-008")]
    fn parses_from_the_start_wherever_the_reader_was_left() {
        let mut cursor = Cursor::new(synthetic_gguf());
        cursor.set_position(7);
        assert_eq!(parse(&mut cursor).expect("parse").tensor_count, 291);
    }

    #[test]
    #[spec("ATT-008")]
    fn skipped_string_may_exceed_the_materialized_cap() {
        let mut b = one_kv("tokenizer.chat_template", value_type::STRING);
        let long = "x".repeat(MAX_STRING_BYTES as usize + 1);
        put_str(&mut b, &long);
        assert!(parse(&mut Cursor::new(b)).is_ok());
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_bad_magic() {
        assert!(parse_err(b"NOPE____".to_vec()).contains("not a GGUF"));
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_versions_other_than_three() {
        for version in [0u32, 1, 2, 4, 3u32.swap_bytes()] {
            let mut b = prefix(0, 0);
            b[4..8].copy_from_slice(&version.to_le_bytes());
            let err = parse_err(b);
            assert!(
                err.contains(&format!("unsupported GGUF version {version}")),
                "{err}"
            );
        }
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_truncated_prefix() {
        let b = prefix(0, 0);
        for len in [0, 3, 4, 8, 16, 23] {
            let err = parse_err(b[..len].to_vec());
            assert!(err.contains("truncated"), "{len}: {err}");
        }
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_key_longer_than_the_cap() {
        for len in [MAX_STRING_BYTES + 1, u64::MAX] {
            let mut b = prefix(0, 1);
            b.extend_from_slice(&len.to_le_bytes());
            // Enough bytes follow that only the cap can reject the length.
            b.extend_from_slice(&[b'k'; 32]);
            assert!(parse_err(b).contains("exceeds the 65535-byte limit"));
        }
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_general_value_longer_than_the_cap() {
        let mut b = one_kv("general.name", value_type::STRING);
        b.extend_from_slice(&(MAX_STRING_BYTES + 1).to_le_bytes());
        b.extend_from_slice(&vec![b'n'; MAX_STRING_BYTES as usize + 1]);
        assert!(parse_err(b).contains("exceeds the 65535-byte limit"));
    }

    /// The declared length is within the cap, so only the file's real length
    /// stops a 64 KiB buffer being allocated for three bytes of input.
    #[test]
    #[spec("ATT-008")]
    fn rejects_string_longer_than_the_file() {
        let mut b = one_kv("general.name", value_type::STRING);
        b.extend_from_slice(&MAX_STRING_BYTES.to_le_bytes());
        b.extend_from_slice(b"abc");
        let err = parse_err(b);
        assert!(
            err.contains("truncated: 65535 bytes declared, 3 left"),
            "{err}"
        );
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_forged_pair_count() {
        for count in [2, u64::MAX] {
            let mut b = prefix(0, count);
            b.extend_from_slice(&[0u8; 13]);
            assert!(parse_err(b).contains("more than the file can hold"));
        }
    }

    /// Seeking past the end of a stream succeeds, so each of these would parse
    /// as a complete header if skips were not charged against the file length.
    #[test]
    #[spec("ATT-008")]
    fn rejects_truncation_inside_a_skipped_value() {
        let mut scalar = one_kv("some.u64", value_type::UINT64);
        scalar.extend_from_slice(&[0u8; 7]);

        let mut string = one_kv("some.string", value_type::STRING);
        string.extend_from_slice(&(1u64 << 30).to_le_bytes());
        string.extend_from_slice(b"short");

        let mut scalar_array = array_header(value_type::UINT32, 1 << 40);
        scalar_array.extend_from_slice(&[0u8; 12]);

        let mut string_array = array_header(value_type::STRING, 2);
        put_str(&mut string_array, "a");
        string_array.extend_from_slice(&9u64.to_le_bytes());
        string_array.extend_from_slice(b"bb");

        for b in [scalar, string, scalar_array, string_array] {
            let err = parse_err(b);
            assert!(err.contains("truncated"), "{err}");
        }
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_scalar_array_whose_size_overflows() {
        let b = array_header(value_type::UINT64, u64::MAX);
        assert!(parse_err(b).contains("array size overflows"));
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_forged_string_array_count() {
        let mut b = array_header(value_type::STRING, u64::MAX);
        b.extend_from_slice(&[0u8; 64]);
        assert!(parse_err(b).contains("more than the file can hold"));
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_nested_array_and_unknown_types() {
        let nested = array_header(value_type::ARRAY, 1);
        assert!(parse_err(nested).contains("unsupported array element type 9"));

        let unknown_elem = array_header(13, 1);
        assert!(parse_err(unknown_elem).contains("unsupported array element type 13"));

        let unknown = one_kv("some.key", 13);
        assert!(parse_err(unknown).contains("unknown value type 13"));
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_general_key_of_the_wrong_type() {
        let mut name = one_kv("general.name", value_type::UINT32);
        name.extend_from_slice(&7u32.to_le_bytes());
        assert!(parse_err(name).contains("expected a string"));

        let mut file_type = one_kv("general.file_type", value_type::STRING);
        put_str(&mut file_type, "Q4_K_M");
        assert!(parse_err(file_type).contains("expected a uint32"));
    }

    #[test]
    #[spec("ATT-008")]
    fn rejects_string_that_is_not_utf8() {
        let mut b = one_kv("general.name", value_type::STRING);
        b.extend_from_slice(&2u64.to_le_bytes());
        b.extend_from_slice(&[0xff, 0xfe]);
        assert!(parse_err(b).contains("not UTF-8"));
    }

    #[test]
    #[spec("ATT-008")]
    fn unknown_file_type_falls_back() {
        assert_eq!(file_type_name(9999), "ftype-9999");
    }
}

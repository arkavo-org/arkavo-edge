//! Content-addressed description of a model weights file.
//!
//! [`FileModelAttestor`] hashes a weights file with BLAKE3 and reads the names
//! its GGUF header declares. The result, [`ModelEvidence`], is a stable key
//! for "the same weights" and an input a verifier can compare against
//! reference values.
//!
//! It is **not** an attestation result. The evidence is unsigned, bound to no
//! key, nonce or device, and says nothing about which weights a process has
//! in memory: this code hashes whatever file the caller points it at, and the
//! runtime fields are the caller's own words. In the terms of
//! `docs/swarm-trust-model.md` it is a local process self-report, which must
//! never be normalized into a verified or measured-runtime claim. Only a
//! verifier that measures the weights itself, or receives this digest inside
//! a quote signed by an attested key, can turn it into one. Nothing in this
//! crate's policy or verifier modules consumes it.

use crate::gguf;
use crate::{AttestationError, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The inference runtime a caller says executes a model's weights.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRuntime {
    LlamaCpp,
    Mlx,
    Other(String),
}

impl ModelRuntime {
    /// Stable lowercase label used in SPIRE selectors and SPIFFE paths.
    pub fn label(&self) -> &str {
        match self {
            ModelRuntime::LlamaCpp => "llama.cpp",
            ModelRuntime::Mlx => "mlx",
            ModelRuntime::Other(s) => s,
        }
    }

    /// Resolve a runtime from a user-supplied label, accepting common spellings.
    pub fn from_label(s: &str) -> Self {
        match s.to_ascii_lowercase().replace(['-', '_'], ".").as_str() {
            "llama.cpp" | "llamacpp" | "llama" => ModelRuntime::LlamaCpp,
            "mlx" => ModelRuntime::Mlx,
            _ => ModelRuntime::Other(s.to_string()),
        }
    }
}

/// On-disk weights container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFormat {
    Gguf,
    Safetensors,
    Unknown,
}

impl ModelFormat {
    fn label(self) -> &'static str {
        match self {
            ModelFormat::Gguf => "gguf",
            ModelFormat::Safetensors => "safetensors",
            ModelFormat::Unknown => "unknown",
        }
    }
}

/// Unsigned, self-reported description of a weights file.
///
/// Only `weights_digest` and `weights_size` are computed from the bytes.
/// `model_id`, `architecture`, `quantization`, `gguf_version` and
/// `tensor_count` repeat what the file's header declares, and `runtime` and
/// `runtime_version` repeat what the caller passed in. Anyone can construct or
/// deserialize a value with any contents, so holding one proves nothing: a
/// relying party must appraise it against its own reference values before
/// granting anything on its strength. See the module documentation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEvidence {
    /// Logical model identifier (GGUF `general.name`, else the file stem).
    pub model_id: String,
    /// Content address of the weights file: `blake3:<64 hex chars>`.
    pub weights_digest: String,
    /// Number of bytes hashed into `weights_digest`.
    pub weights_size: u64,
    /// On-disk weights format.
    pub format: ModelFormat,
    /// Runtime the caller says executes the weights.
    pub runtime: ModelRuntime,
    /// Runtime build identifier (engine commit or version), as the caller gave it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_version: Option<String>,
    /// Model architecture declared by the GGUF `general.architecture` key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    /// Quantization scheme declared by the GGUF `general.file_type` key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    /// GGUF container version, when the file is GGUF.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gguf_version: Option<u32>,
    /// Tensor count declared in the GGUF header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tensor_count: Option<u64>,
    /// Unix timestamp (seconds) of the local clock when the file was hashed.
    pub timestamp: i64,
}

impl ModelEvidence {
    /// Candidate SPIRE workload selectors for this description.
    ///
    /// Each entry is a `model:<key>:<value>` string, the shape a SPIRE
    /// workload attestor plugin registered under the type `model` would emit.
    /// They are candidates only: a plugin has to measure the workload's
    /// weights itself, since selectors copied from a workload's own report
    /// would let it choose its identity.
    pub fn spire_selectors(&self) -> Vec<String> {
        let mut selectors = vec![
            format!("model:id:{}", self.model_id),
            format!("model:weights:{}", self.weights_digest),
            format!("model:format:{}", self.format.label()),
            format!("model:runtime:{}", self.runtime.label()),
        ];
        if let Some(v) = &self.runtime_version {
            selectors.push(format!("model:runtime-version:{v}"));
        }
        if let Some(a) = &self.architecture {
            selectors.push(format!("model:arch:{a}"));
        }
        if let Some(q) = &self.quantization {
            selectors.push(format!("model:quant:{q}"));
        }
        selectors
    }

    /// A SPIFFE ID an issuer could assign to an agent running this model.
    ///
    /// Shape: `spiffe://<trust_domain>/model/<arch>/<model-id>/<digest-prefix>`,
    /// each path segment normalized to a URL-safe form. This is a naming
    /// proposal; it carries no SVID and authenticates nobody.
    pub fn spiffe_id(&self, trust_domain: &str) -> String {
        let arch = self.architecture.as_deref().unwrap_or("unknown");
        let digest_prefix: String = self
            .weights_digest
            .strip_prefix("blake3:")
            .unwrap_or(&self.weights_digest)
            .chars()
            .take(16)
            .collect();
        format!(
            "spiffe://{}/model/{}/{}/{}",
            trust_domain.trim_matches('/'),
            path_segment(arch),
            path_segment(&self.model_id),
            digest_prefix,
        )
    }
}

/// Produces a [`ModelEvidence`] self-report for a model.
///
/// "Attest" follows the RATS sense of an attester supplying evidence; the
/// appraisal that would make it trustworthy is a verifier's job, not this
/// trait's.
pub trait ModelAttestor {
    fn attest(&self) -> Result<ModelEvidence>;
}

/// Describes a model from a weights file on disk.
pub struct FileModelAttestor {
    weights_path: PathBuf,
    runtime: ModelRuntime,
    runtime_version: Option<String>,
}

impl FileModelAttestor {
    pub fn new(weights_path: impl Into<PathBuf>, runtime: ModelRuntime) -> Self {
        Self {
            weights_path: weights_path.into(),
            runtime,
            runtime_version: None,
        }
    }

    /// Record the runtime build identifier (engine commit or version string).
    pub fn with_runtime_version(mut self, version: impl Into<String>) -> Self {
        self.runtime_version = Some(version.into());
        self
    }
}

impl ModelAttestor for FileModelAttestor {
    fn attest(&self) -> Result<ModelEvidence> {
        let path = self.weights_path.as_path();
        let err = |e| read_err(path, e);

        // One handle for sniffing, header parsing and hashing, so the names
        // and the digest describe the same file even if the path is replaced
        // while this runs.
        let mut reader = BufReader::new(File::open(path).map_err(err)?);
        let format = detect_format(&mut reader, path).map_err(err)?;
        let gguf_meta = match format {
            ModelFormat::Gguf => Some(gguf::parse(&mut reader)?),
            ModelFormat::Safetensors | ModelFormat::Unknown => None,
        };
        reader.seek(SeekFrom::Start(0)).map_err(err)?;
        let (weights_digest, weights_size) = digest(&mut reader).map_err(err)?;

        let model_id = gguf_meta
            .as_ref()
            .and_then(|m| m.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| file_stem(path));

        Ok(ModelEvidence {
            model_id,
            weights_digest,
            weights_size,
            format,
            runtime: self.runtime.clone(),
            runtime_version: self.runtime_version.clone(),
            architecture: gguf_meta.as_ref().and_then(|m| m.architecture.clone()),
            quantization: gguf_meta
                .as_ref()
                .and_then(gguf::GgufMetadata::quantization),
            gguf_version: gguf_meta.as_ref().map(|m| m.version),
            tensor_count: gguf_meta.as_ref().map(|m| m.tensor_count),
            timestamp: now_unix(),
        })
    }
}

/// GGUF is recognized by its magic; safetensors has none, so its extension is
/// the only hint.
fn detect_format<R: Read>(reader: &mut R, path: &Path) -> std::io::Result<ModelFormat> {
    let mut magic = Vec::with_capacity(4);
    reader.take(4).read_to_end(&mut magic)?;
    if magic == b"GGUF" {
        return Ok(ModelFormat::Gguf);
    }
    if path.extension().and_then(|e| e.to_str()) == Some("safetensors") {
        return Ok(ModelFormat::Safetensors);
    }
    Ok(ModelFormat::Unknown)
}

/// Stream a reader through BLAKE3, returning `(digest, bytes hashed)`.
fn digest<R: Read>(reader: &mut R) -> std::io::Result<(String, u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut size = 0u64;
    let mut buf = [0u8; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((format!("blake3:{}", hasher.finalize().to_hex()), size))
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| "model".to_string())
}

/// Normalize a string into a single URL-safe SPIFFE path segment.
fn path_segment(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    // SPIFFE forbids the relative segments "." and "..", and `general.name`
    // comes straight from an untrusted file.
    if trimmed.chars().all(|c| c == '.') {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn read_err(path: &Path, e: std::io::Error) -> AttestationError {
    AttestationError::Model(format!("{}: {e}", path.display()))
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkavo_test_macros::spec;
    use std::io::Write;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn put_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    /// A minimal but valid GGUF v3 header for `llama` / `Q4_K_M`.
    fn synthetic_gguf() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"GGUF");
        b.extend_from_slice(&3u32.to_le_bytes()); // version
        b.extend_from_slice(&128u64.to_le_bytes()); // tensor_count
        b.extend_from_slice(&3u64.to_le_bytes()); // kv_count
        put_str(&mut b, "general.architecture");
        b.extend_from_slice(&8u32.to_le_bytes());
        put_str(&mut b, "llama");
        put_str(&mut b, "general.name");
        b.extend_from_slice(&8u32.to_le_bytes());
        put_str(&mut b, "Ministral 3 8B");
        put_str(&mut b, "general.file_type");
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(&15u32.to_le_bytes());
        b
    }

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(suffix: &str, bytes: &[u8]) -> Self {
            // Tests run in parallel and several create the same suffix, so the
            // name needs more than a clock reading to stay unique.
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let mut path = std::env::temp_dir();
            path.push(format!(
                "arkavo-model-attest-{}-{}-{suffix}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut file = File::create(&path).expect("create temp file");
            file.write_all(bytes).expect("write temp file");
            TempFile(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    #[spec("ATT-009")]
    fn runtime_label_and_parsing() {
        assert_eq!(ModelRuntime::LlamaCpp.label(), "llama.cpp");
        assert_eq!(ModelRuntime::Mlx.label(), "mlx");
        assert_eq!(
            ModelRuntime::from_label("llama-cpp"),
            ModelRuntime::LlamaCpp
        );
        assert_eq!(ModelRuntime::from_label("MLX"), ModelRuntime::Mlx);
        assert_eq!(
            ModelRuntime::from_label("vllm"),
            ModelRuntime::Other("vllm".to_string())
        );
        assert_eq!(ModelRuntime::Other("vllm".to_string()).label(), "vllm");
    }

    #[test]
    #[spec("ATT-009")]
    fn attests_gguf_model() {
        let tmp = TempFile::new("model.gguf", &synthetic_gguf());
        let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::LlamaCpp)
            .with_runtime_version("b9999")
            .attest()
            .expect("attest");

        assert_eq!(evidence.format, ModelFormat::Gguf);
        assert_eq!(evidence.model_id, "Ministral 3 8B");
        assert_eq!(evidence.architecture.as_deref(), Some("llama"));
        assert_eq!(evidence.quantization.as_deref(), Some("Q4_K_M"));
        assert_eq!(evidence.gguf_version, Some(3));
        assert_eq!(evidence.tensor_count, Some(128));
        assert_eq!(evidence.runtime_version.as_deref(), Some("b9999"));
        assert!(evidence.timestamp > 0);
    }

    #[test]
    #[spec("ATT-007")]
    fn digest_covers_the_whole_file_including_the_parsed_header() {
        let bytes = synthetic_gguf();
        let tmp = TempFile::new("model.gguf", &bytes);
        let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::LlamaCpp)
            .attest()
            .unwrap();
        assert_eq!(
            evidence.weights_digest,
            format!("blake3:{}", blake3::hash(&bytes).to_hex())
        );
        assert_eq!(evidence.weights_size, bytes.len() as u64);
    }

    #[test]
    #[spec("ATT-007")]
    fn digest_spans_more_than_one_read_buffer() {
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let tmp = TempFile::new("weights.bin", &bytes);
        let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::Mlx)
            .attest()
            .unwrap();
        assert_eq!(
            evidence.weights_digest,
            format!("blake3:{}", blake3::hash(&bytes).to_hex())
        );
        assert_eq!(evidence.weights_size, 200_000);
    }

    #[test]
    #[spec("ATT-007")]
    fn digest_is_deterministic_and_content_addressed() {
        let tmp = TempFile::new("weights.bin", b"deterministic weights payload");
        let first = FileModelAttestor::new(tmp.path(), ModelRuntime::Mlx)
            .attest()
            .unwrap();
        let second = FileModelAttestor::new(tmp.path(), ModelRuntime::Mlx)
            .attest()
            .unwrap();
        assert_eq!(first.weights_digest, second.weights_digest);

        let other = TempFile::new("weights.bin", b"deterministic weights pbyload");
        let third = FileModelAttestor::new(other.path(), ModelRuntime::Mlx)
            .attest()
            .unwrap();
        assert_ne!(first.weights_digest, third.weights_digest);
    }

    #[test]
    #[spec("ATT-009")]
    fn attests_safetensors_without_gguf_fields() {
        let tmp = TempFile::new("weights.safetensors", b"\x00\x01safetensors body");
        let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::Mlx)
            .attest()
            .unwrap();
        assert_eq!(evidence.format, ModelFormat::Safetensors);
        assert_eq!(evidence.runtime.label(), "mlx");
        assert!(evidence.architecture.is_none());
        assert!(evidence.gguf_version.is_none());
        assert!(evidence.runtime_version.is_none());
        // No GGUF name: model_id falls back to the file stem.
        assert!(evidence.model_id.ends_with("weights"));
    }

    #[test]
    #[spec("ATT-009")]
    fn unknown_format_for_unrecognized_or_tiny_file() {
        for bytes in [&b"not a known model container"[..], b"GG", b""] {
            let tmp = TempFile::new("blob.bin", bytes);
            let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::LlamaCpp)
                .attest()
                .unwrap();
            assert_eq!(evidence.format, ModelFormat::Unknown);
            assert_eq!(evidence.weights_size, bytes.len() as u64);
        }
    }

    /// A file that claims to be GGUF but is not parseable yields no evidence,
    /// rather than a digest paired with names the header never established.
    #[test]
    #[spec("ATT-009")]
    fn malformed_gguf_is_an_error_not_partial_evidence() {
        let mut bytes = synthetic_gguf();
        bytes.truncate(bytes.len() - 2);
        let tmp = TempFile::new("model.gguf", &bytes);
        let err = FileModelAttestor::new(tmp.path(), ModelRuntime::LlamaCpp)
            .attest()
            .unwrap_err();
        assert!(err.to_string().contains("malformed GGUF header"), "{err}");
    }

    #[test]
    #[spec("ATT-007")]
    fn missing_file_is_an_error() {
        let result =
            FileModelAttestor::new("/nonexistent/arkavo/model.gguf", ModelRuntime::LlamaCpp)
                .attest();
        assert!(matches!(result, Err(AttestationError::Model(_))));
    }

    #[test]
    #[spec("ATT-010")]
    fn spire_selectors_cover_all_evidence_fields() {
        let tmp = TempFile::new("model.gguf", &synthetic_gguf());
        let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::LlamaCpp)
            .with_runtime_version("b9999")
            .attest()
            .unwrap();
        let selectors = evidence.spire_selectors();
        assert!(selectors.contains(&"model:id:Ministral 3 8B".to_string()));
        assert!(selectors.contains(&"model:format:gguf".to_string()));
        assert!(selectors.contains(&"model:runtime:llama.cpp".to_string()));
        assert!(selectors.contains(&"model:runtime-version:b9999".to_string()));
        assert!(selectors.contains(&"model:arch:llama".to_string()));
        assert!(selectors.contains(&"model:quant:Q4_K_M".to_string()));
        assert!(selectors.contains(&format!("model:weights:{}", evidence.weights_digest)));
    }

    #[test]
    #[spec("ATT-010")]
    fn spire_selectors_omit_absent_optional_fields() {
        let tmp = TempFile::new("weights.bin", b"opaque");
        let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::Mlx)
            .attest()
            .unwrap();
        let selectors = evidence.spire_selectors();
        assert_eq!(selectors.len(), 4);
        assert!(!selectors.iter().any(|s| s.starts_with("model:arch:")));
        assert!(
            !selectors
                .iter()
                .any(|s| s.starts_with("model:runtime-version:"))
        );
    }

    #[test]
    #[spec("ATT-011")]
    fn spiffe_id_is_url_safe_and_normalized() {
        let tmp = TempFile::new("model.gguf", &synthetic_gguf());
        let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::LlamaCpp)
            .attest()
            .unwrap();
        let id = evidence.spiffe_id("agents.arkavo.com");
        assert!(id.starts_with("spiffe://agents.arkavo.com/model/llama/ministral-3-8b/"));
        assert!(!id.contains(' '));
        // The trailing segment is the first 16 hex characters of the digest.
        assert_eq!(
            id.rsplit('/').next().unwrap(),
            &evidence.weights_digest["blake3:".len()..][..16]
        );
    }

    #[test]
    #[spec("ATT-011")]
    fn spiffe_id_uses_unknown_for_absent_or_unusable_segments() {
        let tmp = TempFile::new("weights.bin", b"opaque");
        let mut evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::Mlx)
            .attest()
            .unwrap();
        // ".." and "." would be relative path segments, which SPIFFE forbids.
        for hostile in ["../ /", "..", ".", "///", ""] {
            evidence.model_id = hostile.to_string();
            let id = evidence.spiffe_id("agents.arkavo.com/");
            assert!(
                id.starts_with("spiffe://agents.arkavo.com/model/unknown/unknown/"),
                "{hostile:?} gave {id}"
            );
        }
    }

    #[test]
    #[spec("ATT-009")]
    fn evidence_serde_round_trip() {
        let tmp = TempFile::new("model.gguf", &synthetic_gguf());
        let evidence = FileModelAttestor::new(tmp.path(), ModelRuntime::LlamaCpp)
            .with_runtime_version("b9999")
            .attest()
            .unwrap();
        let json = serde_json::to_string(&evidence).unwrap();
        let restored: ModelEvidence = serde_json::from_str(&json).unwrap();
        assert_eq!(evidence, restored);
    }
}

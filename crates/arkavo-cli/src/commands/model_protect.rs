//! `arkavo model protect` — wrap a GGUF into a KAS-gated `.gguf.tdf`.
//!
//! The payload key is wrapped to the KAS's ML-KEM-1024 key and to no other
//! kind: a KAS that has none, or answers with another key, wraps nothing.
//!
//! Fetching the KAS public key is the one asynchronous step; the wrap itself
//! is synchronous and streams the source a segment at a time, so a 12 GiB
//! model never lands in memory.

use anyhow::{Context, Result, bail};
use arkavo_gguf_tdf::{DEFAULT_MAX_SEGMENT, MlKemWrapper, ProtectOptions, protect};
use std::path::{Path, PathBuf};

/// Default KAS when the caller does not name one.
const DEFAULT_KAS_URL: &str = "https://platform.arkavo.net";

/// Arguments for the protect subcommand.
pub struct ProtectArgs<'a> {
    pub path: &'a Path,
    pub output: Option<&'a Path>,
    pub kas_url: Option<&'a str>,
    pub max_segment: Option<u64>,
    pub attributes: &'a [String],
    pub delete_source: bool,
}

/// Default output path: `<source>.tdf`, giving `model.gguf.tdf`.
pub fn default_output(source: &Path) -> PathBuf {
    let mut name = source.as_os_str().to_os_string();
    name.push(".tdf");
    PathBuf::from(name)
}

/// Same posture as the identity client: active TLS profile, no redirects, bounded wait.
/// `validate_kas_url` runs on the URL we dial; following a redirect would
/// silently move the wrap to a host it never checked.
pub(crate) fn kas_http_client() -> Result<reqwest::Client> {
    arkavo_tls::kas_http_client(std::time::Duration::from_secs(30))
        .context("failed to initialize TLS HTTP client for KAS")
}

pub async fn run(args: ProtectArgs<'_>) -> Result<()> {
    if !args.path.exists() {
        bail!("model not found: {}", args.path.display());
    }
    let source_name = args.path.to_string_lossy();
    if source_name.to_lowercase().ends_with(".gguf.tdf") {
        bail!("{source_name} is already protected");
    }

    let dest = args
        .output
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_output(args.path));
    if dest.exists() {
        bail!(
            "{} already exists; remove it or pass --output",
            dest.display()
        );
    }

    let kas_url = args.kas_url.unwrap_or(DEFAULT_KAS_URL);

    // The resolved URL can come from a remote well-known document.
    let config = opentdf::kas_discovery::OpentdfConfiguration::for_kas_connect(kas_url);
    let endpoints = opentdf::kas_discovery::KasEndpoints::from_config(&config)
        .with_context(|| format!("cannot resolve KAS endpoints for {kas_url}"))?;

    let http = kas_http_client()?;
    // This fetch names the algorithm and takes only an ML-KEM-1024 key back.
    let kas_key =
        opentdf::kas_key::fetch_kas_mlkem_public_key_connect(&endpoints.public_key_url, &http)
            .await
            .with_context(|| {
                format!(
                    "cannot fetch the KAS ML-KEM-1024 public key from {}",
                    endpoints.public_key_url
                )
            })?;

    let wrapper = MlKemWrapper::new(kas_url, kas_key.kid.clone(), kas_key.public_key)
        .with_context(|| format!("cannot wrap to the key {kas_url} serves"))?;
    let opts = ProtectOptions {
        max_segment: args.max_segment.unwrap_or(DEFAULT_MAX_SEGMENT),
        attributes: args.attributes.to_vec(),
        ..Default::default()
    };

    println!("Protecting {} ...", args.path.display());
    let report = protect(args.path, &dest, &wrapper, &opts)
        .with_context(|| format!("cannot protect {}", args.path.display()))?;

    // `protect` already reopened the archive and unlocked it with the fresh
    // payload key before returning; this guard is so the delete below never
    // fires on a report the CLI did not itself check.
    if !report.verified_header {
        bail!(
            "wrote {} but the read-back check did not run; the source was not deleted",
            dest.display()
        );
    }

    println!("  wrote      {}", dest.display());
    println!("  verified   archive read back and header authenticated (KAS rewrap not exercised)");
    println!("  segments   {}", report.segments);
    println!("  header     {} bytes", report.header_bytes);
    println!("  virtual    {} bytes", report.virtual_size);
    println!("  archive    {} bytes", report.archive_bytes);
    println!("  kas        {kas_url} (ML-KEM-1024, kid {})", kas_key.kid);
    if opts.attributes.is_empty() {
        println!("  policy     no data attributes; anyone the KAS admits can load this");
    } else {
        for attribute in &opts.attributes {
            println!("  attribute  {attribute}");
        }
    }

    if args.delete_source {
        std::fs::remove_file(args.path)
            .with_context(|| format!("cannot delete {}", args.path.display()))?;
        println!(
            "  removed    {} (archive read back and header authenticated; KAS rewrap not exercised)",
            args.path.display()
        );
    } else {
        println!(
            "  kept       {} (pass --delete-source to remove it)",
            args.path.display()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_kas_is_platform() {
        assert_eq!(DEFAULT_KAS_URL, "https://platform.arkavo.net");
    }

    /// The key fetch must not follow a redirect: a 3xx from the KAS host must
    /// surface as an error, never as a key from wherever Location points.
    #[tokio::test]
    async fn kas_key_fetch_does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            let _ = s.shutdown().await;
        });
        let http = kas_http_client().unwrap();
        let resp = http
            .get(format!("http://{addr}/kas.AccessService/PublicKey"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            302,
            "redirect must be returned, not followed"
        );
    }

    /// The smallest file `protect` accepts: magic, version 3, no tensors, no
    /// metadata, padded to the default 32-byte alignment.
    fn minimal_gguf() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"GGUF");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.resize(32, 0);
        out
    }

    const PUBLIC_KEY_PATH: &str = "/kas.AccessService/PublicKey";

    fn args<'a>(source: &'a Path, kas_url: &'a str, delete_source: bool) -> ProtectArgs<'a> {
        ProtectArgs {
            path: source,
            output: None,
            kas_url: Some(kas_url),
            max_segment: None,
            attributes: &[],
            delete_source,
        }
    }

    /// The request names the algorithm, and the archive is wrapped to the
    /// key that came back: its holder, and nobody else, recovers a payload
    /// key that opens the model.
    #[arkavo_test_macros::spec("TDF-012")]
    #[tokio::test]
    async fn protect_asks_for_the_ml_kem_1024_key_and_wraps_to_it() {
        use base64::Engine as _;
        use wiremock::matchers::{body_json, header, method, path};

        let kas =
            opentdf_kas::KasMlKemKeypair::generate(opentdf_crypto::MlKemLevel::Kem1024).unwrap();
        let server = wiremock::MockServer::start().await;
        // A request of any other shape meets no mock and gets a 404.
        wiremock::Mock::given(method("POST"))
            .and(path(PUBLIC_KEY_PATH))
            .and(header("connect-protocol-version", "1"))
            .and(body_json(serde_json::json!({ "algorithm": "mlkem:1024" })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "publicKey": kas.public_key_pem(),
                    "kid": "mlkem-1024-k1",
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("model.gguf");
        std::fs::write(&source, minimal_gguf()).unwrap();

        run(args(&source, &server.uri(), false)).await.unwrap();

        let archive = arkavo_gguf_tdf::GgufTdfArchive::open(&default_output(&source)).unwrap();
        let key_access = &archive.manifest().encryption_information.key_access;
        assert_eq!(key_access.len(), 1);
        assert_eq!(key_access[0].access_type, "mlkem-wrapped");
        assert_eq!(key_access[0].kid.as_deref(), Some("mlkem-1024-k1"));
        assert_eq!(key_access[0].url, server.uri());

        let wrapped = base64::engine::general_purpose::STANDARD
            .decode(&key_access[0].wrapped_key)
            .unwrap();
        let payload_key: [u8; 32] = opentdf_kas::mlkem_unwrap(&wrapped, &kas)
            .unwrap()
            .as_slice()
            .try_into()
            .expect("a 32-byte payload key");
        let mut model = archive
            .unlock(&arkavo_gguf_tdf::PreResolvedKey::new(payload_key))
            .unwrap();
        let mut read_back = vec![0u8; 32];
        assert_eq!(model.read_at(0, &mut read_back), 32);
        assert_eq!(read_back, minimal_gguf());
        assert!(source.exists(), "the source is kept unless asked otherwise");
    }

    /// A KAS that answers the ML-KEM request with a key of another kind is
    /// not wrapped to, whatever it calls the key.
    #[arkavo_test_macros::spec("TDF-012")]
    #[tokio::test]
    async fn a_kas_that_answers_with_another_kind_of_key_wraps_nothing() {
        use wiremock::matchers::{method, path};

        let classical = opentdf_kas::KasEcKeypair::generate().unwrap();
        let smaller =
            opentdf_kas::KasMlKemKeypair::generate(opentdf_crypto::MlKemLevel::Kem768).unwrap();
        for served in [classical.public_key_pem(), smaller.public_key_pem()] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(method("POST"))
                .and(path(PUBLIC_KEY_PATH))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "publicKey": served,
                        "kid": "k1",
                    }),
                ))
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("model.gguf");
            std::fs::write(&source, minimal_gguf()).unwrap();

            let err = run(args(&source, &server.uri(), true))
                .await
                .expect_err("only an ML-KEM-1024 key is wrapped to");

            assert!(format!("{err:#}").contains("ML-KEM-1024"), "got: {err:#}");
            assert!(!default_output(&source).exists(), "no archive is written");
            assert!(source.exists(), "the source is not deleted");
        }
    }

    /// A KAS with no ML-KEM key to serve is not asked for another kind.
    #[arkavo_test_macros::spec("TDF-012")]
    #[tokio::test]
    async fn a_kas_with_no_ml_kem_key_wraps_nothing() {
        use wiremock::matchers::{method, path};

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path(PUBLIC_KEY_PATH))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("not found"))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("model.gguf");
        std::fs::write(&source, minimal_gguf()).unwrap();

        let err = run(args(&source, &server.uri(), true))
            .await
            .expect_err("nothing to wrap to");

        assert!(format!("{err:#}").contains("ML-KEM-1024"), "got: {err:#}");
        assert!(!default_output(&source).exists(), "no archive is written");
        assert!(source.exists(), "the source is not deleted");
    }

    /// The key id is the only thing that tells the KAS which key opens the
    /// archive, so a key served without one is not wrapped to.
    #[arkavo_test_macros::spec("TDF-012")]
    #[tokio::test]
    async fn an_ml_kem_key_without_a_key_id_wraps_nothing() {
        use wiremock::matchers::{method, path};

        let kas =
            opentdf_kas::KasMlKemKeypair::generate(opentdf_crypto::MlKemLevel::Kem1024).unwrap();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path(PUBLIC_KEY_PATH))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "publicKey": kas.public_key_pem(),
                    "kid": "",
                })),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("model.gguf");
        std::fs::write(&source, minimal_gguf()).unwrap();

        let err = run(args(&source, &server.uri(), true))
            .await
            .expect_err("a key with no id cannot be named in the archive");

        assert!(format!("{err:#}").contains("key id"), "got: {err:#}");
        assert!(!default_output(&source).exists(), "no archive is written");
        assert!(source.exists(), "the source is not deleted");
    }

    #[test]
    fn default_output_appends_tdf_to_the_whole_name() {
        assert_eq!(
            default_output(Path::new("/models/Mixtral-8x7B-v0.1-KQ2.gguf")),
            PathBuf::from("/models/Mixtral-8x7B-v0.1-KQ2.gguf.tdf")
        );
        // The extension is appended, not replaced.
        assert_eq!(
            default_output(Path::new("model.gguf")),
            PathBuf::from("model.gguf.tdf")
        );
    }

    #[tokio::test]
    async fn refuses_a_missing_source() {
        let err = run(ProtectArgs {
            path: Path::new("/nonexistent/model.gguf"),
            output: None,
            kas_url: None,
            max_segment: None,
            attributes: &[],
            delete_source: false,
        })
        .await
        .expect_err("a missing model must not be wrapped");
        assert!(err.to_string().contains("model not found"), "got: {err}");
    }

    #[tokio::test]
    async fn refuses_an_already_protected_source() {
        let dir = tempfile::tempdir().unwrap();
        let already = dir.path().join("model.gguf.tdf");
        std::fs::write(&already, b"PK\x03\x04").unwrap();

        let err = run(ProtectArgs {
            path: &already,
            output: None,
            kas_url: None,
            max_segment: None,
            attributes: &[],
            delete_source: false,
        })
        .await
        .expect_err("double-wrapping must be refused");
        assert!(err.to_string().contains("already protected"), "got: {err}");
    }

    #[tokio::test]
    async fn refuses_to_overwrite_an_existing_archive() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("model.gguf");
        let dest = dir.path().join("model.gguf.tdf");
        std::fs::write(&source, b"GGUF").unwrap();
        std::fs::write(&dest, b"PK\x03\x04").unwrap();

        let err = run(ProtectArgs {
            path: &source,
            output: None,
            kas_url: None,
            max_segment: None,
            attributes: &[],
            delete_source: false,
        })
        .await
        .expect_err("an existing archive must not be clobbered");
        assert!(err.to_string().contains("already exists"), "got: {err}");
    }
}

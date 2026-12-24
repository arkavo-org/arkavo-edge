//! A model sealed to a KAS's ML-KEM-1024 key opens through the rewrap call.
//!
//! The KAS is a local mock that does what the OpenTDF platform KAS does for
//! an `mlkem-wrapped` key access object: decapsulate with its private key,
//! check the policy binding, and return the payload key wrapped to the
//! session key the client sent. No real service is contacted.

#![cfg(feature = "llama-cpp")]
#![allow(clippy::disallowed_methods)] // #[tokio::test] expands to Runtime::block_on

use std::sync::{Arc, Mutex};

use arkavo_gguf_tdf::{
    GgufTdfArchive, GgufTdfError, KeyWrap, MlKemWrapper, PayloadKeyWrapper, PreResolvedKey,
    ProtectOptions, WrappedKey, protect,
};
use arkavo_router::{ProtectedLoadError, recover_payload_key};
use arkavo_test_macros::spec;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use opentdf_crypto::MlKemLevel;
use opentdf_kas::{
    KasMlKemKeypair, client_public_key_level, mlkem_rewrap_for_client, mlkem_unwrap,
    verify_standard_policy_binding,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const REWRAP_PATH: &str = "/kas.AccessService/Rewrap";
const KID: &str = "mlkem-1024-k1";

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

/// What the mock KAS was sent.
#[derive(Default)]
struct Seen {
    bearer: String,
    client_key_level: Option<MlKemLevel>,
    access_type: String,
    kid: String,
    asked: bool,
}

/// The unsigned rewrap request carried in the signed request token.
fn rewrap_request(req: &Request) -> Value {
    let body: Value = serde_json::from_slice(&req.body).expect("JSON body");
    let token = body["signedRequestToken"].as_str().expect("request token");
    let payload = token.split('.').nth(1).expect("token payload");
    let claims: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).expect("base64url"))
            .expect("token claims");
    serde_json::from_str(claims["requestBody"].as_str().expect("requestBody"))
        .expect("requestBody JSON")
}

async fn kas_holding(kas: Arc<KasMlKemKeypair>, seen: Arc<Mutex<Seen>>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(REWRAP_PATH))
        .respond_with(move |req: &Request| {
            let request = rewrap_request(req);
            let client_key = request["clientPublicKey"].as_str().expect("client key");
            let policy = request["requests"][0]["policy"]["body"]
                .as_str()
                .expect("policy body");
            let kao = &request["requests"][0]["keyAccessObjects"][0]["keyAccessObject"];
            {
                let mut seen = seen.lock().unwrap();
                seen.bearer = req
                    .headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                seen.client_key_level = client_public_key_level(client_key);
                seen.access_type = kao["type"].as_str().unwrap_or_default().to_string();
                seen.kid = kao["kid"].as_str().unwrap_or_default().to_string();
                seen.asked = true;
            }

            let wrapped = STANDARD
                .decode(kao["wrappedKey"].as_str().expect("wrappedKey"))
                .expect("base64 wrappedKey");
            let Ok(payload_key) = mlkem_unwrap(&wrapped, &kas) else {
                return ResponseTemplate::new(400).set_body_string("bad request");
            };
            verify_standard_policy_binding(
                &payload_key,
                policy,
                kao["policyBinding"]["hash"].as_str().expect("binding"),
            )
            .expect("policy binding");
            let for_client =
                mlkem_rewrap_for_client(&payload_key, client_key).expect("an ML-KEM session key");
            ResponseTemplate::new(200).set_body_json(json!({
                "responses": [{
                    "policyId": "policy",
                    "results": [{
                        "keyAccessObjectId": "kao-0",
                        "status": "permit",
                        "kasWrappedKey": STANDARD.encode(for_client),
                    }]
                }],
                "sessionPublicKey": "",
            }))
        })
        .mount(&server)
        .await;
    server
}

#[spec("TDF-012")]
#[tokio::test]
async fn a_model_sealed_with_ml_kem_opens_through_the_kas() {
    let kas = Arc::new(KasMlKemKeypair::generate(MlKemLevel::Kem1024).unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let server = kas_holding(Arc::clone(&kas), Arc::clone(&seen)).await;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("model.gguf");
    std::fs::write(&source, minimal_gguf()).unwrap();
    let sealed = dir.path().join("model.gguf.tdf");
    let wrapper = MlKemWrapper::new(server.uri(), KID, kas.public_key_pem()).unwrap();
    protect(&source, &sealed, &wrapper, &ProtectOptions::default()).unwrap();

    let archive = GgufTdfArchive::open(&sealed).unwrap();
    let payload_key = recover_payload_key(archive.manifest(), "the-bearer", &server.uri())
        .await
        .unwrap();

    let mut model = archive.unlock(&PreResolvedKey::new(payload_key)).unwrap();
    let mut read_back = vec![0u8; 32];
    assert_eq!(model.read_at(0, &mut read_back), 32);
    assert_eq!(read_back, minimal_gguf());

    let seen = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(seen.bearer, "Bearer the-bearer");
    assert_eq!(seen.access_type, "mlkem-wrapped");
    assert_eq!(seen.kid, KID);
    assert_eq!(
        seen.client_key_level,
        Some(MlKemLevel::Kem1024),
        "the payload key comes back under an ML-KEM-1024 session key"
    );
}

/// A model sealed to one KAS key is not opened by a KAS that holds another.
#[spec("TDF-012")]
#[tokio::test]
async fn a_kas_without_the_key_does_not_open_the_model() {
    let sealed_to = KasMlKemKeypair::generate(MlKemLevel::Kem1024).unwrap();
    let held = Arc::new(KasMlKemKeypair::generate(MlKemLevel::Kem1024).unwrap());
    let server = kas_holding(held, Arc::new(Mutex::new(Seen::default()))).await;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("model.gguf");
    std::fs::write(&source, minimal_gguf()).unwrap();
    let sealed = dir.path().join("model.gguf.tdf");
    let wrapper = MlKemWrapper::new(server.uri(), KID, sealed_to.public_key_pem()).unwrap();
    protect(&source, &sealed, &wrapper, &ProtectOptions::default()).unwrap();

    let archive = GgufTdfArchive::open(&sealed).unwrap();
    let err = recover_payload_key(archive.manifest(), "the-bearer", &server.uri())
        .await
        .expect_err("no payload key without the KAS key");

    assert!(matches!(err, ProtectedLoadError::Other(_)), "{err}");
}

/// Stands in for the RSA wrap older archives carry; only the type matters.
struct ClassicalWrap(String);

impl PayloadKeyWrapper for ClassicalWrap {
    fn wrap(&self, payload_key: &[u8; 32]) -> Result<WrappedKey, GgufTdfError> {
        Ok(WrappedKey {
            kas_url: self.0.clone(),
            kid: Some("rsa-k1".to_string()),
            wrapped_key: STANDARD.encode(payload_key),
            wrap: KeyWrap::Wrapped,
        })
    }
}

/// Archives sealed before ML-KEM keep the request they always made, so a
/// KAS that still holds their key answers as before.
#[spec("TDF-012")]
#[tokio::test]
async fn an_archive_with_a_classical_wrap_keeps_its_classical_session_key() {
    let kas = Arc::new(KasMlKemKeypair::generate(MlKemLevel::Kem1024).unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let server = kas_holding(kas, Arc::clone(&seen)).await;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("model.gguf");
    std::fs::write(&source, minimal_gguf()).unwrap();
    let sealed = dir.path().join("model.gguf.tdf");
    let wrapper = ClassicalWrap(server.uri());
    protect(&source, &sealed, &wrapper, &ProtectOptions::default()).unwrap();

    let archive = GgufTdfArchive::open(&sealed).unwrap();
    // The mock holds no key for this archive; what it was asked is the point.
    let _ = recover_payload_key(archive.manifest(), "the-bearer", &server.uri()).await;

    let seen = std::mem::take(&mut *seen.lock().unwrap());
    assert!(seen.asked, "the KAS was asked");
    assert_eq!(seen.access_type, "wrapped");
    assert_eq!(seen.kid, "rsa-k1");
    assert_eq!(seen.client_key_level, None, "not an ML-KEM session key");
}

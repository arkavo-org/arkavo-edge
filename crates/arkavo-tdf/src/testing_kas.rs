//! A KAS for tests: an ML-KEM-1024 keypair held in the test process.
//!
//! Sealing needs a KAS's ML-KEM-1024 key, and tests must not ask a real KAS
//! for one. [`TestKasKey`] hands the seal a key directly, or serves it from
//! a local server for code that only takes a KAS URL, and opens what was
//! sealed to it the way a KAS and a TDF reader do together.

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use opentdf_crypto::MlKemLevel;
use opentdf_kas::{KasMlKemKeypair, mlkem_unwrap, verify_standard_policy_binding};
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::kas_wrap_key::KasWrapKey;
use crate::types::{IntegrityInformation, KeyAccessObject, TdfManifest};

/// The path a KAS serves its public key at over ConnectRPC.
pub const PUBLIC_KEY_PATH: &str = "/kas.AccessService/PublicKey";

/// The id the test key is served under.
pub const TEST_KID: &str = "test-mlkem-1024";

/// An ML-KEM-1024 KAS keypair for tests.
pub struct TestKasKey {
    keypair: KasMlKemKeypair,
}

impl TestKasKey {
    /// A fresh keypair.
    ///
    /// # Panics
    /// If key generation fails, which a test cannot recover from.
    #[must_use]
    pub fn generate() -> Self {
        Self {
            keypair: KasMlKemKeypair::generate(MlKemLevel::Kem1024)
                .expect("ML-KEM-1024 key generation"),
        }
    }

    /// The public half, as a seal takes it.
    ///
    /// # Panics
    /// Never for a generated key; the key and its id are well formed.
    #[must_use]
    pub fn wrap_key(&self) -> KasWrapKey {
        KasWrapKey::new(TEST_KID, self.keypair.public_key_pem()).expect("a well-formed test key")
    }

    /// The public key PEM.
    #[must_use]
    pub fn public_key_pem(&self) -> &str {
        self.keypair.public_key_pem()
    }

    /// A local server that answers the `mlkem:1024` public key request with
    /// this key, and any other request with a 404. Its `uri()` is the KAS
    /// URL to seal against.
    pub async fn serve(&self) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(PUBLIC_KEY_PATH))
            .and(body_json(serde_json::json!({ "algorithm": "mlkem:1024" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "publicKey": self.keypair.public_key_pem(),
                "kid": TEST_KID,
            })))
            .mount(&server)
            .await;
        server
    }

    /// Opens `manifest` with the private half: unwraps the payload key as a
    /// KAS does, checks the policy binding, then decrypts and verifies the
    /// payload as a TDF-JSON reader does.
    ///
    /// # Errors
    /// Says which step refused, for a manifest not sealed to this key or
    /// one a standard reader would not open.
    pub fn open(&self, manifest: &TdfManifest) -> Result<Vec<u8>, String> {
        let info = &manifest.encryption_information;
        let [key_access] = info.key_access.as_slice() else {
            return Err(format!("{} key access objects", info.key_access.len()));
        };
        if key_access.access_type != "mlkem-wrapped" {
            return Err(format!("key access type {}", key_access.access_type));
        }
        if key_access.kid.as_deref() != Some(TEST_KID) {
            return Err(format!("key id {:?}", key_access.kid));
        }
        let wrapped = BASE64
            .decode(&key_access.wrapped_key)
            .map_err(|e| format!("wrappedKey is not base64: {e}"))?;
        let payload_key =
            mlkem_unwrap(&wrapped, &self.keypair).map_err(|e| format!("unwrap: {e}"))?;
        verify_standard_policy_binding(&payload_key, &info.policy, &key_access.policy_binding.hash)
            .map_err(|e| format!("policy binding: {e}"))?;
        open_with_payload_key(manifest, &payload_key)
    }
}

/// Decrypt a manifest's payload with its payload key.
///
/// Every segment and the root signature are checked, as a standard TDF
/// reader does. For a test that got the key some other way, such as
/// through a KAS rewrap.
///
/// # Errors
/// Says which step refused.
pub fn open_with_payload_key(
    manifest: &TdfManifest,
    payload_key: &[u8],
) -> Result<Vec<u8>, String> {
    let info = &manifest.encryption_information;
    let integrity = info
        .integrity_information
        .as_ref()
        .ok_or("no integrity information")?;
    let length = BASE64
        .decode(&manifest.payload.value)
        .map_err(|e| format!("payload is not base64: {e}"))?
        .len() as u64;
    let document = opentdf::jsonrpc::TdfJson {
        tdf: "json".to_string(),
        version: "1.0.0".to_string(),
        created: None,
        manifest: opentdf::jsonrpc::TdfJsonManifest {
            encryption_information: opentdf::EncryptionInformation {
                encryption_type: info.key_type.clone(),
                key_access: info
                    .key_access
                    .iter()
                    .map(KeyAccessObject::to_opentdf)
                    .collect(),
                method: opentdf::EncryptionMethod {
                    algorithm: info.method.algorithm.clone(),
                    is_streamable: info.method.is_streamable,
                    iv: info.method.iv.clone(),
                },
                integrity_information: to_opentdf(integrity),
                policy: info.policy.clone(),
            },
            assertions: None,
        },
        payload: opentdf::jsonrpc::JsonPayload {
            payload_type: manifest.payload.payload_type.clone(),
            protocol: manifest.payload.protocol.clone(),
            mime_type: Some(manifest.payload.mime_type.clone()),
            is_encrypted: true,
            length: Some(length),
            value: manifest.payload.value.clone(),
        },
    };
    document
        .decrypt_with_key(payload_key)
        .map_err(|e| format!("decrypt: {e}"))
}

fn to_opentdf(info: &IntegrityInformation) -> opentdf::IntegrityInformation {
    opentdf::IntegrityInformation {
        root_signature: opentdf::RootSignature {
            alg: info.root_signature.alg.clone(),
            sig: info.root_signature.sig.clone(),
        },
        segment_hash_alg: info.segment_hash_alg.clone(),
        segments: info
            .segments
            .iter()
            .map(|segment| opentdf::Segment {
                hash: segment.hash.clone(),
                segment_size: segment.segment_size,
                encrypted_segment_size: segment.encrypted_segment_size,
            })
            .collect(),
        segment_size_default: info.segment_size_default,
        encrypted_segment_size_default: info.encrypted_segment_size_default,
    }
}

//! TDF sealing with opentdf-rs.
//!
//! Enable with the `opentdf` feature flag.
//!
//! A seal wraps its payload key to the KAS's ML-KEM-1024 key and to no other
//! kind. The service therefore needs that key: it asks the KAS for it on the
//! first seal, or is given it with [`OpenTdfService::with_kas_key`].

// `decrypt` still assembles opentdf's deprecated inline envelope; sealing
// uses the current `TdfJson` builder.
#![allow(deprecated)]

use std::sync::Arc;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::OnceCell;

use crate::error::TdfError;
use crate::kas_wrap_key::{KasWrapKey, fetch_kas_key};
use crate::traits::{TdfDecryptor, TdfEncryptor};
use crate::types::{
    EncryptionInformation, EncryptionMethod, InlinePayload, IntegrityInformation, KeyAccessObject,
    Policy, PolicyBinding, RootSignature, Segment, TdfManifest,
};

/// The key access `type` of a payload key wrapped with ML-KEM.
const MLKEM_WRAPPED: &str = "mlkem-wrapped";

/// Configuration for OpenTDF service.
#[derive(Debug, Clone)]
pub struct OpenTdfConfig {
    /// KAS URL for key access
    pub kas_url: String,
    /// Segment size for large file encryption (default: 2MB)
    pub segment_size: usize,
}

impl OpenTdfConfig {
    /// Create config with KAS URL.
    #[must_use]
    pub fn new(kas_url: impl Into<String>) -> Self {
        Self {
            kas_url: kas_url.into(),
            segment_size: 2 * 1024 * 1024, // 2MB default
        }
    }

    /// Set segment size for large file encryption.
    #[must_use]
    pub fn with_segment_size(mut self, size: usize) -> Self {
        self.segment_size = size;
        self
    }
}

impl Default for OpenTdfConfig {
    fn default() -> Self {
        Self {
            // The only published production KAS name; `kas.arkavo.net` has no
            // DNS record, so a default pointing there wraps unrecoverable TDFs.
            kas_url: "https://platform.arkavo.net".to_string(),
            segment_size: 2 * 1024 * 1024,
        }
    }
}

impl KeyAccessObject {
    /// Edge's view of an opentdf key access entry. `encryptedMetadata` and
    /// `ephemeralPublicKey` have no counterpart here and are not kept; an
    /// ML-KEM wrap has neither.
    pub(crate) fn from_opentdf(ka: &opentdf::KeyAccess) -> Self {
        Self {
            access_type: ka.access_type.clone(),
            url: ka.url.clone(),
            kid: ka.kid.clone(),
            protocol: ka.protocol.clone(),
            wrapped_key: ka.wrapped_key.clone(),
            policy_binding: PolicyBinding {
                alg: ka.policy_binding.alg.clone(),
                hash: ka.policy_binding.hash.clone(),
            },
            sid: ka.sid.clone(),
        }
    }

    /// The opentdf key access entry a decrypt or KAS rewrap sends.
    pub(crate) fn to_opentdf(&self) -> opentdf::KeyAccess {
        opentdf::KeyAccess {
            access_type: self.access_type.clone(),
            url: self.url.clone(),
            kid: self.kid.clone(),
            protocol: self.protocol.clone(),
            wrapped_key: self.wrapped_key.clone(),
            policy_binding: opentdf::PolicyBinding {
                alg: self.policy_binding.alg.clone(),
                hash: self.policy_binding.hash.clone(),
            },
            encrypted_metadata: None,
            schema_version: Some("1.0".to_string()),
            ephemeral_public_key: None,
            sid: self.sid.clone(),
        }
    }
}

impl IntegrityInformation {
    fn from_opentdf(info: &opentdf::IntegrityInformation) -> Self {
        Self {
            root_signature: RootSignature {
                alg: info.root_signature.alg.clone(),
                sig: info.root_signature.sig.clone(),
            },
            segment_hash_alg: info.segment_hash_alg.clone(),
            segments: info
                .segments
                .iter()
                .map(|segment| Segment {
                    hash: segment.hash.clone(),
                    segment_size: segment.segment_size,
                    encrypted_segment_size: segment.encrypted_segment_size,
                })
                .collect(),
            segment_size_default: info.segment_size_default,
            encrypted_segment_size_default: info.encrypted_segment_size_default,
        }
    }
}

/// TDF service implementation using opentdf-rs.
///
/// Seals with AES-256-GCM and wraps the payload key to the KAS's
/// ML-KEM-1024 key.
#[derive(Debug, Clone)]
pub struct OpenTdfService {
    config: OpenTdfConfig,
    /// The KAS key seals wrap to, fetched once per service. Clones share it.
    kas_key: Arc<OnceCell<KasWrapKey>>,
}

impl OpenTdfService {
    /// Create a new OpenTDF service with configuration. The KAS is asked for
    /// its ML-KEM-1024 key on the first seal.
    #[must_use]
    pub fn new(config: OpenTdfConfig) -> Self {
        Self {
            config,
            kas_key: Arc::new(OnceCell::new()),
        }
    }

    /// Create with KAS URL using defaults.
    #[must_use]
    pub fn with_kas_url(kas_url: impl Into<String>) -> Self {
        Self::new(OpenTdfConfig::new(kas_url))
    }

    /// Create for a KAS whose key the caller already holds, so sealing
    /// contacts nothing.
    #[must_use]
    pub fn with_kas_key(kas_url: impl Into<String>, key: KasWrapKey) -> Self {
        Self {
            config: OpenTdfConfig::new(kas_url),
            kas_key: Arc::new(OnceCell::new_with(Some(key))),
        }
    }

    /// The key seals wrap to. A fetch that fails is not remembered, so the
    /// next seal asks again.
    async fn kas_key(&self) -> Result<&KasWrapKey, TdfError> {
        self.kas_key
            .get_or_try_init(|| fetch_kas_key(&self.config.kas_url))
            .await
    }

    /// Convert arkavo-tdf Policy to opentdf Policy.
    ///
    /// Every attribute must parse. Dropping one that does not would bind the
    /// ciphertext to a weaker policy than the caller asked for, so a typo in an
    /// FQN would silently release data the restriction was meant to protect.
    fn to_opentdf_policy(policy: &Policy) -> Result<opentdf::Policy, TdfError> {
        let body = policy
            .attributes
            .iter()
            .map(|attr| {
                let fqn = opentdf::fqn::AttributeFqn::parse(&attr.attribute).map_err(|e| {
                    TdfError::Policy(format!("Invalid attribute FQN '{}': {e}", attr.attribute))
                })?;
                Ok(opentdf::AttributePolicy::condition(
                    fqn.to_identifier(),
                    opentdf::Operator::In,
                    opentdf::AttributeValue::StringArray(attr.values.clone()),
                ))
            })
            .collect::<Result<Vec<_>, TdfError>>()?;

        Ok(opentdf::Policy::new(
            policy
                .id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            body,
            policy.dissemination.clone(),
        ))
    }
}

impl Default for OpenTdfService {
    fn default() -> Self {
        Self::new(OpenTdfConfig::default())
    }
}

#[async_trait]
impl TdfEncryptor for OpenTdfService {
    async fn encrypt(&self, plaintext: &[u8], policy: &Policy) -> Result<TdfManifest, TdfError> {
        // The policy is checked before the KAS is asked for anything.
        let opentdf_policy = Self::to_opentdf_policy(policy)?;
        let kas_key = self.kas_key().await?;

        let sealed = opentdf::jsonrpc::TdfJson::encrypt(plaintext)
            .kas_url(&self.config.kas_url)
            .kas_public_key(kas_key.public_key_pem())
            .kas_key_id(kas_key.kid())
            .policy(opentdf_policy)
            .build()
            .map_err(|e| TdfError::Encryption(format!("opentdf encryption failed: {e}")))?;

        let info = sealed.manifest.encryption_information;
        // The builder picks the wrap from the key it is handed. Anything but
        // an ML-KEM wrap here means the key was not what this service takes.
        if info
            .key_access
            .iter()
            .any(|key_access| key_access.access_type != MLKEM_WRAPPED)
        {
            return Err(TdfError::Encryption(
                "the payload key was not wrapped with ML-KEM-1024".to_string(),
            ));
        }

        Ok(TdfManifest::new(
            EncryptionInformation {
                key_type: info.encryption_type,
                key_access: info
                    .key_access
                    .iter()
                    .map(KeyAccessObject::from_opentdf)
                    .collect(),
                method: EncryptionMethod {
                    algorithm: info.method.algorithm,
                    iv: info.method.iv,
                    is_streamable: info.method.is_streamable,
                },
                integrity_information: Some(IntegrityInformation::from_opentdf(
                    &info.integrity_information,
                )),
                policy: info.policy,
            },
            InlinePayload {
                payload_type: sealed.payload.payload_type,
                mime_type: sealed
                    .payload
                    .mime_type
                    .unwrap_or_else(|| "application/octet-stream".to_string()),
                protocol: sealed.payload.protocol,
                value: sealed.payload.value,
            },
        ))
    }

    async fn encrypt_stream<R>(
        &self,
        mut reader: R,
        policy: &Policy,
    ) -> Result<TdfManifest, TdfError>
    where
        R: AsyncRead + Send + Unpin,
    {
        // Read entire stream into memory for encryption
        // For truly streaming encryption, would need opentdf streaming support
        let mut buffer = Vec::new();
        reader.read_to_end(&mut buffer).await?;
        self.encrypt(&buffer, policy).await
    }
}

#[async_trait]
impl TdfDecryptor for OpenTdfService {
    async fn decrypt(&self, manifest: &TdfManifest) -> Result<Vec<u8>, TdfError> {
        // Create opentdf TdfJsonRpc from manifest
        let opentdf_manifest = opentdf::jsonrpc::TdfManifestInline {
            payload: opentdf::jsonrpc::InlinePayload {
                payload_type: manifest.payload.payload_type.clone(),
                mime_type: manifest.payload.mime_type.clone(),
                protocol: manifest.payload.protocol.clone(),
                value: manifest.payload.value.clone(),
                is_encrypted: true,
            },
            encryption_information: opentdf::EncryptionInformation {
                encryption_type: manifest.encryption_information.key_type.clone(),
                key_access: manifest
                    .encryption_information
                    .key_access
                    .iter()
                    .map(KeyAccessObject::to_opentdf)
                    .collect(),
                method: opentdf::EncryptionMethod {
                    algorithm: manifest.encryption_information.method.algorithm.clone(),
                    is_streamable: manifest.encryption_information.method.is_streamable,
                    iv: manifest.encryption_information.method.iv.clone(),
                },
                integrity_information: opentdf::IntegrityInformation {
                    root_signature: opentdf::RootSignature {
                        alg: "HS256".to_string(),
                        sig: String::new(),
                    },
                    segment_hash_alg: "GMAC".to_string(),
                    segments: vec![],
                    segment_size_default: 0,
                    encrypted_segment_size_default: 0,
                },
                policy: manifest.encryption_information.policy.clone(),
            },
            schema_version: Some("1.1.0".to_string()),
        };

        let _envelope = opentdf::jsonrpc::TdfJsonRpc {
            manifest: opentdf_manifest,
            version: manifest.version.clone(),
        };

        // Decryption requires payload key from KAS
        // The envelope would be used with KasClient to get the key
        Err(TdfError::Decryption(
            "Decryption requires KAS client - use decrypt_with_kas".to_string(),
        ))
    }

    async fn decrypt_stream<W>(
        &self,
        manifest: &TdfManifest,
        mut writer: W,
    ) -> Result<u64, TdfError>
    where
        W: AsyncWrite + Send + Unpin,
    {
        let plaintext = self.decrypt(manifest).await?;
        writer.write_all(&plaintext).await?;
        Ok(plaintext.len() as u64)
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::PolicyBuilder;
    use crate::testing_kas::{TEST_KID, TestKasKey};
    use arkavo_test_macros::spec;
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64};

    /// A service for a KAS whose key the test holds, so sealing contacts
    /// nothing, with the private half to open what it seals.
    fn sealer() -> (OpenTdfService, TestKasKey) {
        let kas = TestKasKey::generate();
        let service = OpenTdfService::with_kas_key("https://kas.example.com", kas.wrap_key());
        (service, kas)
    }

    fn role_policy() -> Policy {
        PolicyBuilder::new()
            .attribute("https://arkavo.net/attr/role", &["admin"])
            .build()
            .unwrap()
    }

    #[test]
    fn default_kas_is_the_published_platform_host() {
        assert_eq!(
            OpenTdfConfig::default().kas_url,
            "https://platform.arkavo.net"
        );
    }

    #[spec("TDF-001")]
    #[tokio::test]
    async fn tdf_001_encrypt_data_with_policy() {
        let (service, _kas) = sealer();
        let policy = PolicyBuilder::new()
            .attribute("https://arkavo.net/attr/role", &["admin"])
            .build()
            .unwrap();
        let plaintext = b"TDF-001 secret payload";

        let manifest = service.encrypt(plaintext, &policy).await.unwrap();

        assert_eq!(
            manifest.encryption_information.method.algorithm,
            "AES-256-GCM"
        );
        assert!(!manifest.encryption_information.key_access.is_empty());

        let key_access = &manifest.encryption_information.key_access[0];
        assert_eq!(key_access.access_type, "mlkem-wrapped");
        assert_eq!(key_access.kid.as_deref(), Some(TEST_KID));
        assert_eq!(key_access.protocol, "kas");
        assert!(!key_access.wrapped_key.is_empty());
        assert!(!key_access.policy_binding.hash.is_empty());
        assert_eq!(key_access.policy_binding.alg, "HS256");

        assert_eq!(manifest.payload.payload_type, "inline");
        assert!(!manifest.payload.value.is_empty());
        let ciphertext = BASE64
            .decode(&manifest.payload.value)
            .expect("payload is base64");
        assert_ne!(ciphertext, plaintext.to_vec());

        let policy_json = BASE64
            .decode(&manifest.encryption_information.policy)
            .expect("policy is base64");
        let embedded_policy: serde_json::Value =
            serde_json::from_slice(&policy_json).expect("policy is JSON");
        let policy_str = embedded_policy.to_string();
        assert!(policy_str.contains("arkavo.net"));
        assert!(policy_str.contains("role"));
        assert!(policy_str.contains("admin"));
    }

    #[spec("TDF-001")]
    #[tokio::test]
    async fn encrypt_returns_a_self_describing_manifest_a_reader_can_verify() {
        let (service, _kas) = sealer();
        let policy = PolicyBuilder::new()
            .attribute("https://arkavo.net/attr/role", &["admin"])
            .dissemination(&["user@example.com"])
            .build()
            .unwrap();
        let plaintext = b"manifest shape";

        let manifest = service.encrypt(plaintext, &policy).await.unwrap();

        // Exactly one key access object, pointing at the configured KAS
        assert_eq!(manifest.encryption_information.key_access.len(), 1);
        assert_eq!(
            manifest.encryption_information.key_access[0].url,
            "https://kas.example.com"
        );

        // The embedded policy is the policy the caller supplied
        let policy_json = BASE64
            .decode(&manifest.encryption_information.policy)
            .expect("policy is base64");
        let policy_text = String::from_utf8(policy_json).expect("policy is UTF-8 JSON");
        assert!(policy_text.contains("admin"));
        assert!(policy_text.contains("user@example.com"));

        // AES-256-GCM appends a 16-byte tag, so the ciphertext is at least
        // plaintext + tag long regardless of where the IV is carried
        let ciphertext = BASE64
            .decode(&manifest.payload.value)
            .expect("payload is base64");
        assert!(ciphertext.len() >= plaintext.len() + 16);

        // A reader checks the payload against the segment hash and the root
        // signature, so both travel with the manifest.
        let wire = serde_json::to_value(&manifest).unwrap();
        let integrity = &wire["encryptionInformation"]["integrityInformation"];
        assert_eq!(integrity["segmentHashAlg"], "GMAC");
        assert_eq!(integrity["segments"].as_array().map(Vec::len), Some(1));
        assert!(
            integrity["rootSignature"]["sig"]
                .as_str()
                .is_some_and(|sig| !sig.is_empty())
        );
    }

    /// The seal is real: the KAS that holds the key recovers the payload
    /// key, the policy binding holds, and a TDF-JSON reader gets the
    /// plaintext back after checking the payload's integrity.
    #[spec("TDF-013")]
    #[tokio::test]
    async fn what_is_sealed_opens_with_the_kas_key_and_no_other() {
        let (service, kas) = sealer();
        let plaintext = b"sealed to the KAS's ML-KEM-1024 key";

        let manifest = service.encrypt(plaintext, &role_policy()).await.unwrap();

        assert_eq!(kas.open(&manifest).unwrap(), plaintext);
        let other = TestKasKey::generate();
        let refused = other.open(&manifest).unwrap_err();
        assert!(refused.starts_with("unwrap"), "{refused}");
    }

    /// The key id and the integrity information are what a KAS and a reader
    /// need; a manifest that crossed JSON still opens.
    #[spec("TDF-013")]
    #[tokio::test]
    async fn a_sealed_manifest_opens_after_a_json_round_trip() {
        let (service, kas) = sealer();
        let manifest = service
            .encrypt(b"over the wire", &role_policy())
            .await
            .unwrap();

        let json = serde_json::to_string(&manifest).unwrap();
        let received: TdfManifest = serde_json::from_str(&json).unwrap();

        assert_eq!(received, manifest);
        assert_eq!(kas.open(&received).unwrap(), b"over the wire");
    }

    /// Manifests written before the key id and integrity information were
    /// kept carry neither field, and still parse.
    #[spec("TDF-013")]
    #[test]
    fn a_manifest_without_the_new_fields_still_parses() {
        let older = serde_json::json!({
            "encryptionInformation": {
                "type": "split",
                "keyAccess": [{
                    "type": "wrapped",
                    "url": "https://kas.example.com",
                    "protocol": "kas",
                    "wrappedKey": "d3JhcHBlZA==",
                    "policyBinding": { "alg": "HS256", "hash": "aGFzaA==" }
                }],
                "method": { "algorithm": "AES-256-GCM", "iv": "aXY=", "isStreamable": true },
                "policy": "e30="
            },
            "payload": {
                "type": "inline",
                "mimeType": "application/octet-stream",
                "protocol": "base64",
                "value": "Y2lwaGVy"
            },
            "version": "3.0.0"
        });

        let manifest: TdfManifest = serde_json::from_value(older.clone()).unwrap();

        assert_eq!(manifest.encryption_information.key_access[0].kid, None);
        assert_eq!(manifest.encryption_information.integrity_information, None);
        assert_eq!(serde_json::to_value(&manifest).unwrap(), older);
    }

    /// A service that was not handed the key asks the KAS for it, naming the
    /// algorithm, once for all its seals.
    #[spec("TDF-013")]
    #[tokio::test]
    async fn the_kas_is_asked_for_its_ml_kem_1024_key_once() {
        let kas = TestKasKey::generate();
        let server = kas.serve().await;
        let service = OpenTdfService::with_kas_url(server.uri());

        let first = service.encrypt(b"one", &role_policy()).await.unwrap();
        let second = service
            .clone()
            .encrypt(b"two", &role_policy())
            .await
            .unwrap();

        assert_eq!(kas.open(&first).unwrap(), b"one");
        assert_eq!(kas.open(&second).unwrap(), b"two");
        assert_eq!(first.encryption_information.key_access[0].url, server.uri());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "one key fetch for the service");
        assert_eq!(requests[0].url.path(), crate::testing_kas::PUBLIC_KEY_PATH);
    }

    /// Nothing is sealed to a key of another kind, a smaller ML-KEM
    /// parameter set, or for a KAS that serves no ML-KEM key.
    #[spec("TDF-013")]
    #[tokio::test]
    async fn a_kas_without_an_ml_kem_1024_key_seals_nothing() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let classical = opentdf_kas::KasEcKeypair::generate().unwrap();
        let smaller =
            opentdf_kas::KasMlKemKeypair::generate(opentdf_crypto::MlKemLevel::Kem768).unwrap();
        let answers = [
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "publicKey": classical.public_key_pem(), "kid": "k1",
            })),
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "publicKey": smaller.public_key_pem(), "kid": "k1",
            })),
            ResponseTemplate::new(404).set_body_string("not found"),
        ];
        for answer in answers {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(crate::testing_kas::PUBLIC_KEY_PATH))
                .respond_with(answer)
                .mount(&server)
                .await;
            let service = OpenTdfService::with_kas_url(server.uri());

            let err = service
                .encrypt(b"not sealed", &role_policy())
                .await
                .expect_err("only an ML-KEM-1024 key is sealed to");

            assert!(matches!(err, TdfError::Kas(_)), "{err:?}");
            assert!(err.to_string().contains("ML-KEM-1024"), "{err}");
        }
    }

    /// A KAS that could not be reached is asked again by the next seal.
    #[spec("TDF-013")]
    #[tokio::test]
    async fn a_failed_key_fetch_is_not_remembered() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let kas = TestKasKey::generate();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(crate::testing_kas::PUBLIC_KEY_PATH))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(crate::testing_kas::PUBLIC_KEY_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "publicKey": kas.public_key_pem(), "kid": TEST_KID,
            })))
            .mount(&server)
            .await;
        let service = OpenTdfService::with_kas_url(server.uri());

        service
            .encrypt(b"first", &role_policy())
            .await
            .expect_err("the KAS did not serve its key");
        let manifest = service.encrypt(b"second", &role_policy()).await.unwrap();

        assert_eq!(kas.open(&manifest).unwrap(), b"second");
    }

    #[spec("TDF-013")]
    #[test]
    fn a_wrap_key_must_be_ml_kem_and_carry_its_id() {
        let kas = TestKasKey::generate();
        let classical = opentdf_kas::KasEcKeypair::generate().unwrap();

        assert!(KasWrapKey::new("k1", kas.public_key_pem()).is_ok());
        for kid in ["", "  "] {
            assert!(matches!(
                KasWrapKey::new(kid, kas.public_key_pem()),
                Err(TdfError::Kas(_))
            ));
        }
        assert!(matches!(
            KasWrapKey::new("k1", classical.public_key_pem()),
            Err(TdfError::Kas(_))
        ));
    }

    /// A key handed to the service is held to the same rule as a fetched
    /// one: a smaller ML-KEM parameter set is not sealed to.
    #[spec("TDF-013")]
    #[tokio::test]
    async fn a_supplied_ml_kem_768_key_seals_nothing() {
        let smaller =
            opentdf_kas::KasMlKemKeypair::generate(opentdf_crypto::MlKemLevel::Kem768).unwrap();
        let key = KasWrapKey::new("k1", smaller.public_key_pem()).unwrap();
        let service = OpenTdfService::with_kas_key("https://kas.example.com", key);

        let err = service
            .encrypt(b"not sealed", &role_policy())
            .await
            .expect_err("ML-KEM-768 is not sealed to");

        assert!(matches!(err, TdfError::Encryption(_)), "{err:?}");
    }

    #[spec("TDFS-001")]
    #[tokio::test]
    async fn encrypt_basic() {
        let (service, _kas) = sealer();
        let policy = PolicyBuilder::new()
            .attribute("https://test.com/attr/level", &["secret"])
            .build()
            .unwrap();

        let plaintext = b"Hello, OpenTDF!";
        let manifest = service.encrypt(plaintext, &policy).await.unwrap();

        assert_eq!(manifest.version, "3.0.0");
        assert_eq!(manifest.payload.payload_type, "inline");
        assert_eq!(
            manifest.encryption_information.method.algorithm,
            "AES-256-GCM"
        );
        assert!(!manifest.payload.value.is_empty());
    }

    #[spec("TDFS-001")]
    #[tokio::test]
    async fn encrypt_with_dissemination() {
        let (service, _kas) = sealer();
        let policy = PolicyBuilder::new()
            .attribute("https://arkavo.net/attr/access", &["allowed"])
            .dissemination(&["user@example.com", "admin@example.com"])
            .build()
            .unwrap();

        let manifest = service.encrypt(b"Sensitive data", &policy).await.unwrap();

        assert_eq!(manifest.encryption_information.key_type, "split");
        assert!(!manifest.encryption_information.key_access.is_empty());
    }

    #[spec("TDFS-001")]
    #[tokio::test]
    async fn encrypt_stream() {
        use std::io::Cursor;

        let (service, _kas) = sealer();
        let policy = PolicyBuilder::new()
            .attribute("https://test.com/attr/type", &["document"])
            .build()
            .unwrap();

        let data = b"Streaming data for encryption";
        let reader = Cursor::new(data.to_vec());

        let manifest = service.encrypt_stream(reader, &policy).await.unwrap();

        assert!(!manifest.payload.value.is_empty());
    }

    /// Regression for #700: a malformed FQN used to be dropped during
    /// conversion, so the TDF was sealed under the remaining, narrower policy.
    #[tokio::test]
    async fn encrypt_refuses_a_policy_with_a_malformed_attribute() {
        let (service, _kas) = sealer();
        // Both FQNs pass PolicyBuilder's URL check; the second lacks the
        // `/attr/` segment an attribute FQN requires.
        let policy = PolicyBuilder::new()
            .attribute("https://arkavo.net/attr/role", &["admin"])
            .attribute("https://arkavo.net/clearance", &["secret"])
            .build()
            .unwrap();

        let err = service
            .encrypt(b"must not be sealed under a weaker policy", &policy)
            .await
            .expect_err("a malformed attribute must fail encryption");
        match err {
            TdfError::Policy(msg) => assert!(
                msg.contains("https://arkavo.net/clearance"),
                "the error should name the offending FQN: {msg}"
            ),
            other => panic!("expected a policy error, got {other:?}"),
        }

        let stream_err = service
            .encrypt_stream(std::io::Cursor::new(b"streamed".to_vec()), &policy)
            .await
            .expect_err("the streaming path must refuse the same policy");
        assert!(matches!(stream_err, TdfError::Policy(_)));
    }

    #[test]
    fn policy_conversion_keeps_every_valid_attribute() {
        let policy = PolicyBuilder::new()
            .attribute("https://arkavo.net/attr/role", &["admin"])
            .attribute("https://arkavo.net/attr/clearance", &["secret"])
            .build()
            .unwrap();

        let converted = OpenTdfService::to_opentdf_policy(&policy).expect("valid policy");
        assert_eq!(converted.body.attributes.len(), 2);
    }

    #[spec("TDFS-003")]
    #[tokio::test]
    async fn manifest_serialization() {
        let (service, _kas) = sealer();
        let policy = PolicyBuilder::new()
            .attribute("https://test.com/attr/test", &["value"])
            .build()
            .unwrap();

        let manifest = service.encrypt(b"Test data", &policy).await.unwrap();

        // Serialize and deserialize
        let json = serde_json::to_string(&manifest).unwrap();
        let deserialized: TdfManifest = serde_json::from_str(&json).unwrap();

        assert_eq!(manifest.version, deserialized.version);
        assert_eq!(manifest.payload.value, deserialized.payload.value);
    }

    #[spec("TDF-010")]
    #[test]
    fn key_access_conversion_keeps_the_split_id() {
        let mut ka = KeyAccessObject::new(
            "https://kas.example.com",
            "d3JhcHBlZA==",
            PolicyBinding::new("aGFzaA=="),
        );
        ka.sid = Some("split-1".to_string());

        ka.kid = Some("kas-key-1".to_string());

        let upstream = ka.to_opentdf();
        assert_eq!(upstream.sid.as_deref(), Some("split-1"));
        assert_eq!(upstream.kid.as_deref(), Some("kas-key-1"));
        assert_eq!(KeyAccessObject::from_opentdf(&upstream), ka);
    }

    #[spec("TDF-011")]
    #[tokio::test]
    async fn encrypt_writes_the_spec_policy_binding() {
        let (service, _kas) = sealer();
        let policy = PolicyBuilder::new()
            .attribute("https://arkavo.net/attr/role", &["admin"])
            .build()
            .unwrap();

        let manifest = service.encrypt(b"bound", &policy).await.unwrap();
        let binding = &manifest.encryption_information.key_access[0].policy_binding;

        assert_eq!(binding.alg, "HS256");
        assert_eq!(binding.hash.len(), 44);
        assert_eq!(
            BASE64.decode(&binding.hash).unwrap().len(),
            32,
            "Base64 of the raw MAC, not of its hex"
        );
    }
}

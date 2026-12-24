//! The payload key of a model sealed for a KAS is wrapped with ML-KEM-1024.
//!
//! The KAS here is a keypair held by the test: it opens `wrappedKey` the way
//! a KAS does for an `mlkem-wrapped` key access object. Nothing is fetched.

mod common;

use arkavo_gguf_tdf::{
    GgufTdfArchive, GgufTdfError, KeyWrap, MlKemWrapper, PayloadKeyWrapper, PreResolvedKey,
    ProtectOptions, WrappedKey, protect,
};
use arkavo_test_macros::spec;
use base64::Engine as _;
use opentdf_crypto::MlKemLevel;
use opentdf_kas::{KasEcKeypair, KasMlKemKeypair, mlkem_unwrap};

const KAS_URL: &str = "https://kas.example.invalid";
const KID: &str = "mlkem-1024-k1";

fn model(dir: &std::path::Path) -> (std::path::PathBuf, Vec<u8>) {
    let bytes = common::synthetic_gguf(
        &[
            ("token_embd.weight", 0, [4096, 2, 1, 1]),
            ("blk.0.attn_norm.weight", 0, [1000, 1, 1, 1]),
        ],
        None,
    );
    (common::write_gguf(dir, "model.gguf", &bytes), bytes)
}

#[spec("TDF-012")]
#[test]
fn a_model_is_wrapped_to_the_kas_ml_kem_1024_key() {
    let kas = KasMlKemKeypair::generate(MlKemLevel::Kem1024).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (source, plaintext) = model(dir.path());
    let archive = dir.path().join("model.gguf.tdf");

    let wrapper = MlKemWrapper::new(KAS_URL, KID, kas.public_key_pem()).unwrap();
    protect(&source, &archive, &wrapper, &ProtectOptions::default()).unwrap();

    let opened = GgufTdfArchive::open(&archive).unwrap();
    let key_access = &opened.manifest().encryption_information.key_access;
    assert_eq!(key_access.len(), 1);
    let kao = &key_access[0];
    assert_eq!(kao.access_type, "mlkem-wrapped");
    assert!(
        kao.is_mlkem_wrapped(),
        "opentdf reads the type the same way"
    );
    assert_eq!(kao.kid.as_deref(), Some(KID));
    assert_eq!(kao.url, KAS_URL);
    assert!(kao.ephemeral_public_key.is_none());

    // What the KAS does with the object: decapsulate with its private key.
    let wrapped = base64::engine::general_purpose::STANDARD
        .decode(&kao.wrapped_key)
        .unwrap();
    let payload_key: [u8; 32] = mlkem_unwrap(&wrapped, &kas)
        .unwrap()
        .as_slice()
        .try_into()
        .expect("a 32-byte payload key");

    let mut gguf = opened.unlock(&PreResolvedKey::new(payload_key)).unwrap();
    let mut read_back = vec![0u8; plaintext.len()];
    assert_eq!(gguf.read_at(0, &mut read_back), plaintext.len());
    assert_eq!(read_back, plaintext);
}

#[spec("TDF-012")]
#[test]
fn another_kas_cannot_open_the_wrapped_key() {
    let kas = KasMlKemKeypair::generate(MlKemLevel::Kem1024).unwrap();
    let other = KasMlKemKeypair::generate(MlKemLevel::Kem1024).unwrap();
    let wrapper = MlKemWrapper::new(KAS_URL, KID, kas.public_key_pem()).unwrap();

    let wrapped = wrapper.wrap(&[7u8; 32]).unwrap();
    let der = base64::engine::general_purpose::STANDARD
        .decode(&wrapped.wrapped_key)
        .unwrap();

    assert_eq!(mlkem_unwrap(&der, &kas).unwrap().as_slice(), [7u8; 32]);
    assert!(mlkem_unwrap(&der, &other).is_err());
}

#[spec("TDF-012")]
#[test]
fn a_smaller_ml_kem_key_is_refused() {
    let kas = KasMlKemKeypair::generate(MlKemLevel::Kem768).unwrap();
    let wrapper = MlKemWrapper::new(KAS_URL, KID, kas.public_key_pem()).unwrap();

    let err = wrapper.wrap(&[7u8; 32]).unwrap_err();

    assert!(matches!(err, GgufTdfError::KasDenied(_)), "{err}");
    assert!(err.to_string().contains("ML-KEM-1024"), "{err}");
}

#[spec("TDF-012")]
#[test]
fn a_key_that_is_not_ml_kem_is_refused() {
    let kas = KasEcKeypair::generate().unwrap();
    let wrapper = MlKemWrapper::new(KAS_URL, KID, kas.public_key_pem()).unwrap();

    let err = wrapper.wrap(&[7u8; 32]).unwrap_err();

    assert!(matches!(err, GgufTdfError::KasDenied(_)), "{err}");
}

#[spec("TDF-012")]
#[test]
fn a_refused_key_leaves_no_archive() {
    let kas = KasEcKeypair::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (source, _) = model(dir.path());
    let archive = dir.path().join("model.gguf.tdf");
    let wrapper = MlKemWrapper::new(KAS_URL, KID, kas.public_key_pem()).unwrap();

    let err = protect(&source, &archive, &wrapper, &ProtectOptions::default()).unwrap_err();

    assert!(matches!(err, GgufTdfError::KasDenied(_)), "{err}");
    assert!(
        !archive.exists(),
        "nothing is written for a key not wrapped"
    );
}

#[spec("TDF-012")]
#[test]
fn the_wrapper_needs_the_kas_key_id() {
    let kas = KasMlKemKeypair::generate(MlKemLevel::Kem1024).unwrap();

    for kid in ["", "  "] {
        let Err(err) = MlKemWrapper::new(KAS_URL, kid, kas.public_key_pem()) else {
            panic!("a wrapper with key id {kid:?} must be refused");
        };
        assert!(matches!(err, GgufTdfError::KasDenied(_)), "{err}");
    }
}

/// Claims an ML-KEM wrap without naming the key, which no KAS could open.
struct Unnamed;

impl PayloadKeyWrapper for Unnamed {
    fn wrap(&self, _payload_key: &[u8; 32]) -> Result<WrappedKey, GgufTdfError> {
        Ok(WrappedKey {
            kas_url: KAS_URL.to_string(),
            kid: None,
            wrapped_key: String::new(),
            wrap: KeyWrap::MlKem1024,
        })
    }
}

#[spec("TDF-012")]
#[test]
fn the_writer_refuses_an_ml_kem_wrap_that_names_no_key() {
    let dir = tempfile::tempdir().unwrap();
    let (source, _) = model(dir.path());
    let archive = dir.path().join("model.gguf.tdf");

    let err = protect(&source, &archive, &Unnamed, &ProtectOptions::default()).unwrap_err();

    assert!(matches!(err, GgufTdfError::BadIndex(_)), "{err}");
    assert!(!archive.exists());
}

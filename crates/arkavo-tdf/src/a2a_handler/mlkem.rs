//! The agent KAS's ML-KEM-1024 key.
//!
//! New seals wrap their payload key with ML-KEM-1024, so an agent that is
//! its own KAS holds such a key beside its EC P-256 one: it publishes the
//! public half for `mlkem:1024`, opens `mlkem-wrapped` keys with the private
//! half, and releases a payload key only under the caller's own ML-KEM-1024
//! session key, so the key never travels under a classical one.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use opentdf_crypto::MlKemLevel;
use opentdf_kas::{
    KasMlKemKeypair, client_public_key_level, mlkem_rewrap_for_client, mlkem_unwrap,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::KasError;

/// The algorithm name `kas.publicKey` serves the ML-KEM key under.
pub const MLKEM_1024_ALGORITHM: &str = "mlkem:1024";

/// The key access type of a payload key wrapped to an ML-KEM key.
pub const MLKEM_WRAPPED_KEY_TYPE: &str = "mlkem-wrapped";

/// An agent KAS's ML-KEM-1024 keypair and the id it is published under.
pub struct KasMlKemKey {
    keypair: KasMlKemKeypair,
    kid: String,
}

impl KasMlKemKey {
    /// Generate a fresh keypair.
    pub fn generate() -> Result<Self, KasError> {
        KasMlKemKeypair::generate(MlKemLevel::Kem1024)
            .map(Self::from_keypair)
            .map_err(|e| KasError::CryptoError(format!("ML-KEM-1024 key generation: {e}")))
    }

    /// Load from the bytes [`private_key_bytes`](Self::private_key_bytes)
    /// returned: the FIPS 203 expanded decapsulation key, 3,168 bytes.
    pub fn from_private_key_bytes(bytes: &[u8]) -> Result<Self, KasError> {
        KasMlKemKeypair::from_private_key_bytes(MlKemLevel::Kem1024, bytes)
            .map(Self::from_keypair)
            .map_err(|e| KasError::InvalidKeyFormat(format!("ML-KEM-1024 private key: {e}")))
    }

    /// Load from stored bytes the caller no longer needs, which are wiped
    /// once the key is built.
    pub fn from_stored_bytes(bytes: Vec<u8>) -> Result<Self, KasError> {
        let bytes = Zeroizing::new(bytes);
        Self::from_private_key_bytes(&bytes)
    }

    /// The id comes from the public key, so a seal names the exact key it
    /// was wrapped to and a replaced key is never mistaken for the old one.
    fn from_keypair(keypair: KasMlKemKeypair) -> Self {
        let digest = Sha256::digest(keypair.public_key_bytes());
        let kid = format!("mlkem1024-{}", hex::encode(&digest[..8]));
        Self { keypair, kid }
    }

    /// The private key, for the caller to keep between runs.
    pub fn private_key_bytes(&self) -> &[u8] {
        self.keypair.private_key_bytes()
    }

    /// The public key as SubjectPublicKeyInfo PEM.
    pub fn public_key_pem(&self) -> &str {
        self.keypair.public_key_pem()
    }

    /// The id this key is published under.
    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// Recover the payload key an `mlkem-wrapped` key access object carries.
    pub(super) fn unwrap_dek(
        &self,
        wrapped_key_base64: &str,
    ) -> Result<Zeroizing<Vec<u8>>, KasError> {
        let wrapped = STANDARD
            .decode(wrapped_key_base64)
            .map_err(|e| KasError::CryptoError(format!("Invalid wrapped key: {e}")))?;
        mlkem_unwrap(&wrapped, &self.keypair).map_err(|e| KasError::CryptoError(e.to_string()))
    }
}

/// Refuse a session key that is not ML-KEM-1024.
///
/// Checked before the payload key is recovered: a key sealed with ML-KEM-1024
/// is not handed back under an RSA, EC or smaller ML-KEM key.
pub(super) fn require_mlkem_1024_session_key(client_public_key_pem: &str) -> Result<(), KasError> {
    match client_public_key_level(client_public_key_pem) {
        Some(MlKemLevel::Kem1024) => Ok(()),
        _ => Err(KasError::InvalidKeyFormat(
            "an mlkem-wrapped key is released only to an ML-KEM-1024 session key".to_string(),
        )),
    }
}

/// Wrap a recovered payload key to the caller's ML-KEM-1024 session key.
pub(super) fn rewrap_for_client(
    dek: &[u8],
    client_public_key_pem: &str,
) -> Result<String, KasError> {
    mlkem_rewrap_for_client(dek, client_public_key_pem)
        .map(|der| STANDARD.encode(der))
        .map_err(|e| KasError::CryptoError(e.to_string()))
}

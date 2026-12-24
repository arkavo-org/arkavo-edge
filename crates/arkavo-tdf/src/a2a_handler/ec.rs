//! The agent KAS's EC P-256 key: NanoTDF-compatible unwrap and rewrap.

use arkavo_crypto::{KasEcKeypair, KasEcPublicKey};
use base64::{Engine as _, engine::general_purpose};
use hkdf::Hkdf;
use opentdf_kas::{
    KasEcKeypair as KasServerKeypair, NanoTdfVersion, compute_nanotdf_salt, custom_ecdh,
    detect_nanotdf_version, ec_unwrap, p256,
};
use sha2::Sha256;
use zeroize::Zeroizing;

use super::KasError;

/// Wrapper for EC P-256 keypair used in KAS operations.
///
/// Wraps opentdf_kas::KasEcKeypair to provide full NanoTDF-compatible
/// key rewrapping with HKDF key derivation and AES-GCM encryption.
pub struct KasKeypair {
    keypair: KasEcKeypair,
    server_keypair: KasServerKeypair,
}

impl KasKeypair {
    /// Generate a new random EC P-256 keypair.
    ///
    /// # Panics
    ///
    /// Panics if the generated keypair bytes are invalid (should never happen).
    pub fn generate() -> Self {
        let keypair = KasEcKeypair::generate();
        let server_keypair = KasServerKeypair::from_private_key_bytes(&keypair.secret_bytes())
            .expect("generated keypair should be valid");
        Self {
            keypair,
            server_keypair,
        }
    }

    /// Create from secret key bytes (32 bytes).
    pub fn from_secret_bytes(bytes: &[u8]) -> Result<Self, KasError> {
        let keypair = KasEcKeypair::from_secret_bytes(bytes)
            .map_err(|e| KasError::InvalidKeyFormat(e.to_string()))?;
        let server_keypair = KasServerKeypair::from_private_key_bytes(bytes)
            .map_err(|e| KasError::CryptoError(e.to_string()))?;
        Ok(Self {
            keypair,
            server_keypair,
        })
    }

    /// Get the public key as base64-encoded SEC1 uncompressed format.
    pub fn public_key_base64(&self) -> String {
        self.keypair.public_key_base64()
    }

    /// Get the secret key bytes for persistence.
    pub fn secret_bytes(&self) -> Vec<u8> {
        self.keypair.secret_bytes()
    }

    /// Rewrap a key using NanoTDF-compatible ECDH + HKDF + AES-GCM.
    ///
    /// For TDF NanoTDF format, this performs:
    /// 1. Parse the NanoTDF header to extract ephemeral public key
    /// 2. Perform ECDH between KAS private key and TDF ephemeral key
    /// 3. Derive DEK using HKDF with version-based salt
    /// 4. Perform ECDH with client's public key to get session secret
    /// 5. Rewrap DEK for transport using AES-GCM
    ///
    /// Returns base64-encoded (nonce || ciphertext || tag).
    pub fn rewrap(
        &self,
        wrapped_key_base64: &str,
        client_public_key_base64: &str,
    ) -> Result<String, KasError> {
        let header_bytes = decode_header(wrapped_key_base64)?;

        // Parse client's EC public key for session ECDH
        let client_public = KasEcPublicKey::from_base64(client_public_key_base64)
            .map_err(|e| KasError::InvalidKeyFormat(format!("Invalid client public key: {e}")))?;

        // Compute session shared secret with client
        let session_shared_secret = Zeroizing::new(self.keypair.diffie_hellman(&client_public));

        // Use kas_server for full rewrap with HKDF + AES-GCM
        let rewrapped = ec_unwrap(
            &header_bytes,
            ephemeral_key(&header_bytes),
            self.server_keypair.private_key(),
            &session_shared_secret,
        )
        .map_err(|e| KasError::CryptoError(e.to_string()))?;

        Ok(rewrapped)
    }

    /// Recover the DEK a wrapped key carries.
    ///
    /// `ec_unwrap` derives the DEK internally and never returns it, so this
    /// repeats its derivation: ECDH with the header's ephemeral key, then
    /// HKDF-SHA256 salted by the header's NanoTDF version. The policy binding
    /// is checked against this key, so it must stay the same derivation.
    pub(super) fn unwrap_dek(
        &self,
        wrapped_key_base64: &str,
    ) -> Result<Zeroizing<[u8; 32]>, KasError> {
        let header_bytes = decode_header(wrapped_key_base64)?;
        let ephemeral = p256::PublicKey::from_sec1_bytes(ephemeral_key(&header_bytes))
            .map_err(|e| KasError::CryptoError(format!("Invalid ephemeral key: {e}")))?;
        let shared = Zeroizing::new(
            custom_ecdh(self.server_keypair.private_key(), &ephemeral)
                .map_err(|e| KasError::CryptoError(e.to_string()))?,
        );
        let salt = compute_nanotdf_salt(
            detect_nanotdf_version(&header_bytes).unwrap_or(NanoTdfVersion::V12),
        );

        let mut dek = Zeroizing::new([0u8; 32]);
        Hkdf::<Sha256>::new(Some(&salt), &shared)
            .expand(b"", dek.as_mut())
            .map_err(|e| KasError::CryptoError(format!("DEK derivation: {e}")))?;
        Ok(dek)
    }
}

/// Bytes this KAS reads from a wrapped-key header: the 3-byte NanoTDF magic
/// and version, then the 33-byte compressed P-256 ephemeral key.
const HEADER_LEN: usize = 36;

/// Decode a base64 wrapped-key header, refusing one too short to hold the
/// ephemeral key.
fn decode_header(wrapped_key_base64: &str) -> Result<Vec<u8>, KasError> {
    let header_bytes = general_purpose::STANDARD
        .decode(wrapped_key_base64)
        .map_err(|e| KasError::CryptoError(format!("Invalid wrapped key: {e}")))?;
    if header_bytes.len() < HEADER_LEN {
        return Err(KasError::CryptoError(
            "Header too short for NanoTDF".to_string(),
        ));
    }
    Ok(header_bytes)
}

/// The compressed ephemeral key in a header `decode_header` accepted.
fn ephemeral_key(header_bytes: &[u8]) -> &[u8] {
    &header_bytes[3..HEADER_LEN]
}

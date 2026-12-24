//! Payload-key wrap and rewrap boundaries.
//!
//! The profile keeps KAS behind two narrow traits so the packer and the
//! reader can be tested against a mock without a production KAS, and so the
//! crate does not force a KAS client on callers that supply their own.

use crate::error::GgufTdfError;
use opentdf::TdfManifest;

/// How a payload key is wrapped. It is written as the key access object's
/// `type`, which is what tells the key's holder how to open `wrappedKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyWrap {
    /// `wrapped`: OpenTDF's default type. This profile writes it for a key
    /// held outside a KAS, such as one in local custody.
    Wrapped,
    /// `mlkem-wrapped`: ML-KEM-1024 to a KAS key, in the OpenTDF platform's
    /// `MLKEMWrappedKey` envelope.
    MlKem1024,
}

impl KeyWrap {
    /// The key access object `type` for this wrap.
    pub fn access_type(self) -> &'static str {
        match self {
            Self::Wrapped => "wrapped",
            Self::MlKem1024 => "mlkem-wrapped",
        }
    }
}

/// A payload key wrapped to a KAS public key.
#[derive(Debug, Clone)]
pub struct WrappedKey {
    /// Absolute KAS base URL, with no trailing `/v1/rewrap`.
    pub kas_url: String,
    /// KAS key id, for rotation. Recorded when the KAS reports one. An
    /// ML-KEM wrap must carry it: the KAS finds its key by this id alone.
    pub kid: Option<String>,
    /// Base64 of the wrapped payload key.
    pub wrapped_key: String,
    /// How `wrapped_key` was produced.
    pub wrap: KeyWrap,
}

/// Wraps a freshly generated payload key for the archive being written.
pub trait PayloadKeyWrapper {
    /// Wraps `payload_key` (32 bytes) to the KAS public key.
    ///
    /// Implementations must not log, persist, or transmit the plaintext key.
    fn wrap(&self, payload_key: &[u8; 32]) -> Result<WrappedKey, GgufTdfError>;
}

/// Recovers the payload key for an archive being read.
pub trait PayloadKeyUnwrapper {
    /// Performs the OpenTDF KAS rewrap for `manifest` and returns the 32-byte
    /// payload key.
    ///
    /// Every failure — network, authn, authz, policy deny, binding mismatch —
    /// must surface as [`GgufTdfError::KasDenied`] so the caller fails closed
    /// rather than reaching for a sibling plaintext model.
    fn unwrap_key(&self, manifest: &TdfManifest) -> Result<[u8; 32], GgufTdfError>;
}

/// A payload key already recovered from KAS by the caller.
///
/// KAS rewrap is asynchronous and this crate's read path is not, so callers
/// perform the round-trip with their own runtime and hand the result here.
/// The key is zeroized when this value is dropped.
pub struct PreResolvedKey(zeroize::Zeroizing<[u8; 32]>);

impl PreResolvedKey {
    pub fn new(payload_key: [u8; 32]) -> Self {
        Self(zeroize::Zeroizing::new(payload_key))
    }
}

impl PayloadKeyUnwrapper for PreResolvedKey {
    fn unwrap_key(&self, _manifest: &TdfManifest) -> Result<[u8; 32], GgufTdfError> {
        Ok(*self.0)
    }
}

/// Wraps the payload key to a KAS's ML-KEM-1024 public key, the one wrap
/// this profile writes for a KAS.
///
/// The caller fetches the KAS public key (an async round-trip) and supplies
/// the PEM plus the key id it came from.
#[cfg(feature = "kas")]
pub struct MlKemWrapper {
    kas_url: String,
    kid: String,
    public_key_pem: String,
}

#[cfg(feature = "kas")]
impl MlKemWrapper {
    /// `kid` is required: a KAS refuses an `mlkem-wrapped` key access object
    /// that does not name its key, so an archive written without one could
    /// never be opened.
    pub fn new(
        kas_url: impl Into<String>,
        kid: impl Into<String>,
        public_key_pem: impl Into<String>,
    ) -> Result<Self, GgufTdfError> {
        let kid = kid.into();
        if kid.trim().is_empty() {
            return Err(GgufTdfError::KasDenied(
                "the KAS gave no key id for its ML-KEM key".to_string(),
            ));
        }
        Ok(Self {
            kas_url: kas_url.into(),
            kid,
            public_key_pem: public_key_pem.into(),
        })
    }
}

#[cfg(feature = "kas")]
impl PayloadKeyWrapper for MlKemWrapper {
    /// Fails for any key that is not ML-KEM-1024, a smaller ML-KEM parameter
    /// set included.
    fn wrap(&self, payload_key: &[u8; 32]) -> Result<WrappedKey, GgufTdfError> {
        let wrapped = opentdf::wrap_key_with_mlkem(&self.public_key_pem, payload_key)
            .map_err(|e| GgufTdfError::KasDenied(format!("cannot wrap to the KAS key: {e}")))?;
        Ok(WrappedKey {
            kas_url: self.kas_url.clone(),
            kid: Some(self.kid.clone()),
            wrapped_key: wrapped,
            wrap: KeyWrap::MlKem1024,
        })
    }
}

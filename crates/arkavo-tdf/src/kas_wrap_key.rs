//! The KAS key a seal wraps its payload key to.

use std::time::Duration;

use crate::error::TdfError;

/// How long a KAS has to answer with its public key.
const KAS_KEY_TIMEOUT: Duration = Duration::from_secs(30);

/// A KAS's ML-KEM public key and the id the KAS knows it by.
#[derive(Debug, Clone)]
pub struct KasWrapKey {
    kid: String,
    public_key_pem: String,
}

impl KasWrapKey {
    /// Refuses a key that is not ML-KEM and a key with no id: the first
    /// would be wrapped to with another algorithm, and a KAS cannot open a
    /// wrap that does not name its key.
    pub fn new(
        kid: impl Into<String>,
        public_key_pem: impl Into<String>,
    ) -> Result<Self, TdfError> {
        let kid = kid.into();
        let public_key_pem = public_key_pem.into();
        if kid.trim().is_empty() {
            return Err(TdfError::Kas(
                "the KAS gave no key id for its ML-KEM key".to_string(),
            ));
        }
        if !opentdf::is_mlkem_public_key_pem(&public_key_pem) {
            return Err(TdfError::Kas(
                "the KAS key is not an ML-KEM public key".to_string(),
            ));
        }
        Ok(Self {
            kid,
            public_key_pem,
        })
    }

    /// The id the KAS knows this key by.
    #[must_use]
    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// The key as a `SubjectPublicKeyInfo` PEM.
    #[must_use]
    pub fn public_key_pem(&self) -> &str {
        &self.public_key_pem
    }

    /// Asks the KAS at `kas_url` for its ML-KEM-1024 key. The request names the
    /// algorithm and only that kind of key is taken back; redirects are not
    /// followed, so the key comes from the host that was asked.
    pub(crate) async fn fetch(kas_url: &str) -> Result<Self, TdfError> {
        let config = opentdf::kas_discovery::OpentdfConfiguration::for_kas_connect(kas_url);
        let endpoints =
            opentdf::kas_discovery::KasEndpoints::from_config(&config).map_err(|e| {
                TdfError::Kas(format!("cannot resolve KAS endpoints for {kas_url}: {e}"))
            })?;
        let http = arkavo_tls::kas_http_client(KAS_KEY_TIMEOUT)
            .map_err(|e| TdfError::Kas(format!("cannot build the KAS HTTP client: {e}")))?;
        let key =
            opentdf::kas_key::fetch_kas_mlkem_public_key_connect(&endpoints.public_key_url, &http)
                .await
                .map_err(|e| {
                    TdfError::Kas(format!(
                        "cannot fetch the KAS ML-KEM-1024 public key from {}: {e}",
                        endpoints.public_key_url
                    ))
                })?;
        KasWrapKey::new(key.kid, key.public_key)
    }
}

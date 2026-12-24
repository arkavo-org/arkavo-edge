//! Identity session errors and KAS-denied message mapping.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    Interactive,
    Never,
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("login required; {0}")]
    LoginRequired(String),
    #[error("access denied by user")]
    AccessDenied,
    #[error("passkey login is only supported on macOS with Arkavo Creator")]
    Unsupported,
    #[error("untrusted identity endpoint: {0}")]
    UntrustedIdentityEndpoint(String),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Token(String),
    /// Identity answered a refresh with `invalid_grant`: the refresh token
    /// is spent, expired or revoked, and only a new sign-in replaces it.
    /// Every other refresh failure leaves the stored sign-in usable.
    #[error("identity no longer accepts the stored sign-in: {0}")]
    RefreshRejected(String),
    #[error("{0}")]
    Store(String),
    #[error("timed out waiting for Arkavo Creator")]
    TimedOut,
}

impl IdentityError {
    pub fn kas_denied_message(&self) -> String {
        let rest = match self {
            Self::Unsupported => {
                "login required; install Arkavo Creator and run 'arkavo login'".to_string()
            }
            Self::LoginRequired(reason) => format!("login required; {reason}"),
            Self::TimedOut => "login required; timed out waiting for Arkavo Creator".to_string(),
            Self::AccessDenied => "access denied by user".to_string(),
            Self::UntrustedIdentityEndpoint(_) => "untrusted identity endpoint".to_string(),
            Self::RefreshRejected(_) => "login required; run 'arkavo login'".to_string(),
            Self::Transport(e) | Self::Token(e) | Self::Store(e) => e.clone(),
        };
        format!("GGUFTDF_KAS_DENIED: {rest}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkavo_test_macros::spec;

    #[spec("IDS-020")]
    #[test]
    fn kas_denied_messages_match_the_spec_table() {
        assert_eq!(
            IdentityError::Unsupported.kas_denied_message(),
            "GGUFTDF_KAS_DENIED: login required; install Arkavo Creator and run 'arkavo login'"
        );
        assert_eq!(
            IdentityError::LoginRequired("run 'arkavo login'".into()).kas_denied_message(),
            "GGUFTDF_KAS_DENIED: login required; run 'arkavo login'"
        );
        assert_eq!(
            IdentityError::TimedOut.kas_denied_message(),
            "GGUFTDF_KAS_DENIED: login required; timed out waiting for Arkavo Creator"
        );
        assert_eq!(
            IdentityError::AccessDenied.kas_denied_message(),
            "GGUFTDF_KAS_DENIED: access denied by user"
        );
        assert_eq!(
            IdentityError::UntrustedIdentityEndpoint("evil.example".into()).kas_denied_message(),
            "GGUFTDF_KAS_DENIED: untrusted identity endpoint"
        );
        assert_eq!(
            IdentityError::Transport("connection reset".into()).kas_denied_message(),
            "GGUFTDF_KAS_DENIED: connection reset"
        );
    }

    #[spec("IDS-020")]
    #[test]
    fn kas_denied_passes_token_and_store_messages_verbatim() {
        assert_eq!(
            IdentityError::Token("missing access_token".into()).kas_denied_message(),
            "GGUFTDF_KAS_DENIED: missing access_token"
        );
        assert_eq!(
            IdentityError::Store("parse token file: bad json".into()).kas_denied_message(),
            "GGUFTDF_KAS_DENIED: parse token file: bad json"
        );
    }
}

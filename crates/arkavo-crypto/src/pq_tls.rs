//! Post-quantum TLS key exchange for every rustls connection Edge makes.
//!
//! aws-lc-rs, with ML-KEM-1024 first (CNSA 2.0), then the X25519MLKEM768
//! hybrid, then classical groups so a peer that has not moved yet still
//! connects. Two Edge ends, or Edge and another Arkavo service, settle on
//! ML-KEM-1024. A server without it costs one extra round trip, because rustls
//! sends a key share for the first group only.
//!
//! [`install_default`] makes this the process-wide rustls default, which every
//! `ClientConfig::builder()` and reqwest client picks up (reqwest falls back to
//! ring only when no default is installed). The iroh endpoint takes
//! [`provider`] directly.

use rustls::crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs};

/// Key-exchange groups, most preferred first.
pub const KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    aws_lc_rs::kx_group::MLKEM1024,
    aws_lc_rs::kx_group::X25519MLKEM768,
    aws_lc_rs::kx_group::X25519,
    aws_lc_rs::kx_group::SECP384R1,
    aws_lc_rs::kx_group::SECP256R1,
];

/// The aws-lc-rs provider with [`KX_GROUPS`].
pub fn provider() -> CryptoProvider {
    CryptoProvider {
        kx_groups: KX_GROUPS.to_vec(),
        ..aws_lc_rs::default_provider()
    }
}

/// Installs [`provider`] as the process-wide rustls default. Call first thing
/// in `main`. Returns false when another default was already installed.
pub fn install_default() -> bool {
    provider().install_default().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn mlkem1024_leads_then_the_hybrid() {
        let names: Vec<NamedGroup> = provider().kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(
            names[..2],
            [NamedGroup::MLKEM1024, NamedGroup::X25519MLKEM768]
        );
    }
}

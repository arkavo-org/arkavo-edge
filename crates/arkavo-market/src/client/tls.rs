//! The market's TLS: it completes a handshake only over ML-KEM key exchange.

use std::sync::Arc;
use std::time::Duration;

use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::{ClientConfig, RootCertStore};

use crate::MarketError;

/// The HTTP client for the market, trusting the public web's roots.
pub(super) fn http_client() -> Result<reqwest::Client, MarketError> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    http_client_trusting(roots)
}

/// The TLS configuration is built here rather than left to reqwest, which
/// without a process-wide provider falls back to one that has no ML-KEM, and
/// the market refuses every group that provider offers.
fn http_client_trusting(roots: RootCertStore) -> Result<reqwest::Client, MarketError> {
    let provider = CryptoProvider {
        kx_groups: kx_groups(),
        ..aws_lc_rs::default_provider()
    };
    let tls = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| MarketError::Tls(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// The groups the market accepts, ahead of the provider's own. The first
/// group is the one a key share is sent for, so the hybrid leads: a market
/// that takes it answers without a second round trip. The classical groups
/// stay behind it for a local market that has no ML-KEM.
fn kx_groups() -> Vec<&'static dyn SupportedKxGroup> {
    let mut groups: Vec<&'static dyn SupportedKxGroup> =
        vec![kx_group::X25519MLKEM768, kx_group::MLKEM1024];
    for group in aws_lc_rs::DEFAULT_KX_GROUPS {
        if !groups.iter().any(|listed| listed.name() == group.name()) {
            groups.push(*group);
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    // #[tokio::test] expands to Runtime::block_on; harmless in tests.
    #![allow(clippy::disallowed_methods)]

    use std::net::SocketAddr;

    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{NamedGroup, ServerConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    /// A server with the market's TLS policy: TLS 1.3 and only `groups`.
    /// It serves one connection and reports the group it agreed on.
    async fn market_like(
        groups: Vec<&'static dyn SupportedKxGroup>,
    ) -> (SocketAddr, RootCertStore, JoinHandle<Option<NamedGroup>>) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = CertificateDer::from(cert.cert);
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
        let mut roots = RootCertStore::empty();
        roots.add(cert_der.clone()).unwrap();

        let provider = CryptoProvider {
            kx_groups: groups,
            ..aws_lc_rs::default_provider()
        };
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let served = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.ok()?;
            let mut stream = acceptor.accept(tcp).await.ok()?;
            let group = stream.get_ref().1.negotiated_key_exchange_group()?.name();
            // The request has no body and fits one record; any of it is
            // enough to answer.
            let mut request = [0u8; 1024];
            let _read = stream.read(&mut request).await.ok()?;
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                .await
                .ok()?;
            stream.shutdown().await.ok()?;
            Some(group)
        });
        (addr, roots, served)
    }

    fn url(addr: SocketAddr) -> String {
        format!("https://localhost:{}/", addr.port())
    }

    /// Regression: the client reqwest built on its own offered X25519, P-256
    /// and P-384, and the market's new TLS policy refuses all three.
    #[tokio::test]
    async fn reaches_a_market_that_accepts_only_ml_kem() {
        let (addr, roots, served) =
            market_like(vec![kx_group::MLKEM1024, kx_group::X25519MLKEM768]).await;

        let response = http_client_trusting(roots)
            .unwrap()
            .get(url(addr))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        assert_eq!(served.await.unwrap(), Some(NamedGroup::X25519MLKEM768));
    }

    #[tokio::test]
    async fn falls_back_to_pure_ml_kem() {
        let (addr, roots, served) = market_like(vec![kx_group::MLKEM1024]).await;

        http_client_trusting(roots)
            .unwrap()
            .get(url(addr))
            .send()
            .await
            .unwrap();

        assert_eq!(served.await.unwrap(), Some(NamedGroup::MLKEM1024));
    }

    #[tokio::test]
    async fn still_reaches_a_classical_market() {
        let (addr, roots, served) = market_like(vec![kx_group::X25519]).await;

        http_client_trusting(roots)
            .unwrap()
            .get(url(addr))
            .send()
            .await
            .unwrap();

        assert_eq!(served.await.unwrap(), Some(NamedGroup::X25519));
    }

    /// The control for the tests above: the same server turns away a client
    /// that offers what the old one did, so a pass means ML-KEM was used.
    #[tokio::test]
    async fn the_server_refuses_a_classical_client() {
        let (addr, roots, served) =
            market_like(vec![kx_group::MLKEM1024, kx_group::X25519MLKEM768]).await;
        let provider = CryptoProvider {
            kx_groups: vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1],
            ..aws_lc_rs::default_provider()
        };
        let tls = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let classical = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .build()
            .unwrap();

        assert!(classical.get(url(addr)).send().await.is_err());
        assert_eq!(served.await.unwrap(), None);
    }

    #[test]
    fn offers_the_markets_groups_first_and_each_group_once() {
        let names: Vec<NamedGroup> = kx_groups().iter().map(|group| group.name()).collect();

        assert_eq!(
            names[..2],
            [NamedGroup::X25519MLKEM768, NamedGroup::MLKEM1024]
        );
        assert!(names.contains(&NamedGroup::X25519));
        let mut unique = names.clone();
        unique.sort_by_key(|name| u16::from(*name));
        unique.dedup();
        assert_eq!(unique.len(), names.len());
    }
}

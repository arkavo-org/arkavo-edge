//! Integration tests for KAS-gated delegation via SwarmKit trusted roots
//!
//! Regression coverage for KAS trusted roots previously being dropped:
//! the server used to build `KasA2aHandler::new(vec![], ...)`, so every
//! `kas.rewrap` failed with `NoTrustedRoot`. These tests drive the full
//! path: kit `runtime.kas.trusted_roots` -> `KasYamlConfig.trusted_roots` ->
//! `trusted_roots_from_config` -> `KasA2aHandler::handle_rewrap`.

#![cfg(feature = "kas")]
#![allow(clippy::disallowed_methods)] // Tokio test entrypoint owns its runtime.

use arkavo_crypto::{AgentKeypair, KasEcKeypair, KasEcPublicKey};
use arkavo_server::server::handlers::kas::trusted_roots_from_config;
use arkavo_tdf::{
    Attribute, DelegationError, DelegationToken, KasA2aConfig, KasA2aHandler, KasError, KasKeypair,
    KasRewrapRequest, Policy, PolicyBinding,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{Duration, Utc};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

const ROLE_ADMIN_FQN: &str = "https://arkavo.net/attr/role/value/admin";

struct ChainFixture {
    root_did: String,
    caller_did: String,
    delegation_token: String,
}

/// Build a two-level delegation chain (root -> intermediate -> caller)
/// signed with real Ed25519 keypairs.
fn make_chain() -> ChainFixture {
    let root_key = AgentKeypair::generate();
    let root_did = root_key.public_key().to_did_key();
    let intermediate_key = AgentKeypair::generate();
    let intermediate_did = intermediate_key.public_key().to_did_key();
    let caller_key = AgentKeypair::generate();
    let caller_did = caller_key.public_key().to_did_key();

    let mut parent = DelegationToken {
        issuer_did: root_did.clone(),
        subject_did: intermediate_did.clone(),
        entitlements: vec![ROLE_ADMIN_FQN.to_string()],
        expires_at: Utc::now() + Duration::hours(1),
        signature: String::new(),
        parent: None,
    };
    parent.signature = BASE64.encode(root_key.sign(&parent.payload_bytes().unwrap()));

    let mut leaf = DelegationToken {
        issuer_did: intermediate_did,
        subject_did: caller_did.clone(),
        entitlements: vec![ROLE_ADMIN_FQN.to_string()],
        expires_at: Utc::now() + Duration::hours(1),
        signature: String::new(),
        parent: Some(Box::new(parent)),
    };
    leaf.signature = BASE64.encode(intermediate_key.sign(&leaf.payload_bytes().unwrap()));

    ChainFixture {
        root_did,
        caller_did,
        delegation_token: leaf.to_json().unwrap(),
    }
}

/// Load a SwarmKit kit whose `runtime.kas` block trusts the given root DIDs
/// and return the KAS config the server builds from it.
fn load_kas_config(trusted_root_dids: &[&str]) -> arkavo_router::KasYamlConfig {
    // An empty list must stay an explicit `[]`: a bare `trusted_roots:` is YAML null.
    let mut roots_yaml = if trusted_root_dids.is_empty() {
        String::from("      []\n")
    } else {
        String::new()
    };
    for did in trusted_root_dids {
        writeln!(
            roots_yaml,
            "      - did: \"{did}\"\n        name: \"Test Root\""
        )
        .unwrap();
    }
    let content = format!(
        r#"spec_version: "1.0.0"
kit:
  id: ""
  name: "kas-agent"
  version: "0.1.0"
  authors:
    - did: "did:web:example.com"
  created: "2026-04-29T00:00:00Z"
  nonce: "thz1Cz8aWOUURbyQQfvA0Q"
objective:
  goal: "rewrap keys for delegated callers"
roles:
  - id: agent
    role_type: operator
    agent_provisioning: {{}}
    skills: []
    mcp_tools: []
    handoffs: []
coordination:
  topology: hub-spoke
  protocol: a2a-jsonrpc-2.0
  routing:
    strategy: static
constraints:
  global_budget:
    max_wallclock_seconds: 60
    max_total_tokens: 8000
    max_cost_usd: 0.01
  data_classifications: ["public"]
  network:
    egress_allowed: false
    egress_allowlist: []
completion:
  rules: ["done"]
  on_failure: abort
  max_retries: 0
provenance:
  signatures:
    - signer_did: "did:web:example.com"
      algorithm: ed25519
      signature: "AAA"
runtime:
  kas:
    enabled: true
    key_id: test-key
    algorithm: ec:secp256r1
    trusted_roots:
{roots_yaml}"#
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kas-agent.swarmkit.yaml");
    std::fs::write(&path, content).unwrap();

    let kit = arkavo_swarmkit::load_kit_file(&path).unwrap();
    let agent_config = arkavo_router::agent_config_from_runtime(&kit.config);
    agent_config.kas.expect("kas config should parse")
}

/// A rewrap request for `kas`, sealed as a NanoTDF v1.2 writer seals one:
/// the DEK comes from ECDH with an ephemeral key and HKDF salted with
/// SHA-256("L1L"), and the policy binding is Base64(HMAC-SHA256(DEK, policy)).
fn make_rewrap_request(delegation_token: String, kas: &KasKeypair) -> KasRewrapRequest {
    let kas_public = KasEcPublicKey::from_base64(&kas.public_key_base64()).unwrap();
    let ephemeral = KasEcKeypair::generate();
    let mut header = b"L1L".to_vec();
    header.extend_from_slice(&ephemeral.public_key_sec1_compressed());

    let salt = Sha256::digest(b"L1L");
    let mut dek = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&salt), &ephemeral.diffie_hellman(&kas_public))
        .expand(b"", &mut dek)
        .unwrap();

    let policy = Policy {
        id: Some("test-policy".to_string()),
        attributes: vec![Attribute::new("https://arkavo.net/attr/role", &["admin"])],
        dissemination: vec![],
    };
    let policy = BASE64.encode(serde_json::to_string(&policy).unwrap());
    let mut mac = Hmac::<Sha256>::new_from_slice(&dek).unwrap();
    mac.update(policy.as_bytes());

    let client_key = KasEcKeypair::generate();

    KasRewrapRequest {
        wrapped_key: BASE64.encode(header),
        policy_binding: PolicyBinding::new(&BASE64.encode(mac.finalize().into_bytes())),
        policy,
        delegation_token,
        client_public_key: client_key.public_key_base64(),
        key_type: None,
        kid: None,
    }
}

#[tokio::test]
async fn rewrap_succeeds_when_chain_terminates_at_configured_root() {
    let chain = make_chain();
    let kas_config = load_kas_config(&[&chain.root_did]);
    let trusted_roots = trusted_roots_from_config(&kas_config);
    assert_eq!(trusted_roots.len(), 1);
    assert_eq!(trusted_roots[0].did, chain.root_did);

    let mut handler = KasA2aHandler::new(trusted_roots, KasA2aConfig::default());
    let kas = KasKeypair::generate();
    let request = make_rewrap_request(chain.delegation_token, &kas);
    handler.set_keypair(kas);
    let response = handler.handle_rewrap(request, &chain.caller_did).await;

    assert!(
        response.is_ok(),
        "rewrap should succeed: {:?}",
        response.err()
    );
    assert!(!response.unwrap().entity_wrapped_key.is_empty());
}

#[tokio::test]
async fn rewrap_denied_when_chain_terminates_at_unknown_root() {
    let chain = make_chain();
    // Configure a root that is not the chain's issuer.
    let unknown_root = AgentKeypair::generate().public_key().to_did_key();
    let kas_config = load_kas_config(&[&unknown_root]);
    let trusted_roots = trusted_roots_from_config(&kas_config);

    let mut handler = KasA2aHandler::new(trusted_roots, KasA2aConfig::default());
    let kas = KasKeypair::generate();
    let request = make_rewrap_request(chain.delegation_token, &kas);
    handler.set_keypair(kas);
    let result = handler.handle_rewrap(request, &chain.caller_did).await;

    assert!(matches!(
        result,
        Err(KasError::Delegation(DelegationError::NoTrustedRoot))
    ));
}

#[tokio::test]
async fn rewrap_denied_when_no_roots_configured() {
    // Regression guard for the original deny-all behavior: without
    // trusted_roots in the kit the handler must keep denying.
    let chain = make_chain();
    let kas_config = load_kas_config(&[]);
    let trusted_roots = trusted_roots_from_config(&kas_config);
    assert!(trusted_roots.is_empty());

    let mut handler = KasA2aHandler::new(trusted_roots, KasA2aConfig::default());
    let kas = KasKeypair::generate();
    let request = make_rewrap_request(chain.delegation_token, &kas);
    handler.set_keypair(kas);
    let result = handler.handle_rewrap(request, &chain.caller_did).await;

    assert!(matches!(
        result,
        Err(KasError::Delegation(DelegationError::NoTrustedRoot))
    ));
}

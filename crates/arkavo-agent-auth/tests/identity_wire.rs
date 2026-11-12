//! The token exchange, the owner's authorize and the agent's agreement
//! against identity's wire format.
//!
//! The bodies here are written as authnz-rs sends them (`src/agent.rs`,
//! `ChallengeResponse` and `TokenResponse`; `docs/agent-credentials-contract.md`
//! v3 for authorize, claim and confirm), not built from this crate's own
//! types: a test that serializes the client's struct agrees with the client
//! whatever the server does. The mock checks each proof the way identity
//! does, from the contract's wording of the signed bytes.

// `#[tokio::test]` expands to `Runtime::block_on`, which `.clippy.toml`
// disallows in the product, where nesting runtimes can panic.
#![allow(clippy::disallowed_methods)]

use arkavo_agent_auth::{AgentAuthClient, AgentAuthConfig, AgentAuthError, Delegation, OwnerId};
use arkavo_crypto::{AgentKeypair, AgentPublicKey};
use arkavo_test_macros::spec;
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const MARKET_REQUEST: &str = "https://arkavo.net/attr/market/value/request";

async fn identity_with_challenge() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/challenge"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "challenge": STANDARD.encode([7u8; 32]),
            "nonce": "nonce-1",
        })))
        .mount(&server)
        .await;
    server
}

fn client(server: &MockServer) -> AgentAuthClient {
    AgentAuthClient::with_config(AgentAuthConfig::new(server.uri()).with_max_retries(0)).unwrap()
}

/// Regression: identity answers `expires_at` as Unix seconds, and the client
/// read it as an RFC 3339 string, so no token identity issued could be parsed.
#[tokio::test]
async fn mint_reads_the_token_response_identity_sends() {
    let server = identity_with_challenge().await;
    let expires_at = chrono::Utc::now().timestamp() + 900;
    Mock::given(method("POST"))
        .and(path("/agents/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token": "2D3ShEOhASag",
            "expires_at": expires_at,
            "entitlements": [MARKET_REQUEST],
        })))
        .mount(&server)
        .await;

    let keypair = AgentKeypair::generate();
    let token = client(&server).mint(&keypair).await.unwrap();

    assert_eq!(token.token, "2D3ShEOhASag");
    assert_eq!(token.did, keypair.public_key().to_did_key());
    assert_eq!(token.expires_at.timestamp(), expires_at);
    assert_eq!(token.entitlements, [MARKET_REQUEST]);
    assert!(!token.is_expired());
}

/// Regression: the default host was `100.arkavo.net`, which serves no agent
/// endpoints; they live on identity.
#[test]
fn the_default_host_is_identity() {
    assert_eq!(
        AgentAuthConfig::default().base_url,
        "https://identity.arkavo.net"
    );
}

/// Identity's 403 bodies say why it will not issue a token (quarantined,
/// appraisal expired, delegation revoked). They are final, so the client
/// reports the text and does not ask again.
#[tokio::test]
async fn a_refusal_is_reported_in_identity_words_and_not_retried() {
    let server = MockServer::start().await;
    let refusal = "Forbidden: agent appraisal expired; it needs a fresh appraisal";
    Mock::given(method("GET"))
        .and(path("/agents/challenge"))
        .respond_with(ResponseTemplate::new(403).set_body_string(refusal))
        .mount(&server)
        .await;
    let client =
        AgentAuthClient::with_config(AgentAuthConfig::new(server.uri()).with_max_retries(3))
            .unwrap();

    let err = client.mint(&AgentKeypair::generate()).await.unwrap_err();

    assert!(matches!(&err, AgentAuthError::Refused(text) if text == refusal));
    assert!(err.to_string().contains(refusal), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// A refusal at the token step is as final as one at the challenge.
#[tokio::test]
async fn a_refusal_at_the_token_step_is_reported_too() {
    let server = identity_with_challenge().await;
    Mock::given(method("POST"))
        .and(path("/agents/token"))
        .respond_with(ResponseTemplate::new(403).set_body_string("Workload quarantined"))
        .mount(&server)
        .await;

    let err = client(&server)
        .mint(&AgentKeypair::generate())
        .await
        .unwrap_err();

    assert!(matches!(&err, AgentAuthError::Refused(text) if text == "Workload quarantined"));
}

const OWNER: &str = "0b9f6a52-3c1d-4e7a-9f55-2d8c1a7e4b90";
const OTHER_OWNER: &str = "7d1e2f30-4a5b-4c6d-8e9f-a0b1c2d3e4f5";
const WAITING: &str = "Forbidden: agent has not confirmed its owner";

fn owner() -> OwnerId {
    OwnerId::parse(OWNER).unwrap()
}

fn did(keypair: &AgentKeypair) -> String {
    keypair.public_key().to_did_key()
}

fn market_delegation(keypair: &AgentKeypair) -> Delegation {
    Delegation {
        agent_did: did(keypair),
        name: "Arkavo Edge".to_string(),
        entitlements: vec![MARKET_REQUEST.to_string()],
        short_lived: true,
    }
}

/// Identity's check of a proof: `<unix_ts>.<signature>`, dated within 300 s,
/// signed by the key in the DID over the message for that date.
fn proof_holds(agent_did: &str, proof: &Value, message: impl Fn(&str) -> String) -> bool {
    let Some((ts, signature)) = proof.as_str().and_then(|p| p.split_once('.')) else {
        return false;
    };
    let Ok(dated) = ts.parse::<i64>() else {
        return false;
    };
    if (chrono::Utc::now().timestamp() - dated).abs() > 300 {
        return false;
    }
    let (Ok(key), Ok(signature)) = (
        AgentPublicKey::from_did_key(agent_did),
        URL_SAFE_NO_PAD.decode(signature),
    ) else {
        return false;
    };
    key.verify(message(ts).as_bytes(), &signature).is_ok()
}

fn agrees_to(agent_did: &str, owner: &str, proof: &Value) -> bool {
    proof_holds(agent_did, proof, |ts| {
        format!("arkavo-agent-owner\n{owner}\n{agent_did}\n{ts}")
    })
}

fn asks_who_claims(agent_did: &str, proof: &Value) -> bool {
    proof_holds(agent_did, proof, |ts| {
        format!("arkavo-agent-claim\n{agent_did}\n{ts}")
    })
}

fn body(request: &Request) -> Value {
    serde_json::from_slice(&request.body).expect("a JSON body")
}

fn claim_body(agent_did: &str, state: &str, confirmed: bool) -> Value {
    json!({
        "agent": agent_did,
        "owner": OWNER,
        "owner_username": "alice",
        "name": "build agent",
        "entitlements": [MARKET_REQUEST],
        "state": state,
        "appraised_until": 1_790_043_200,
        "confirmed": confirmed,
    })
}

/// The owner's authorize, as contract v3 words it: the owner's sign-in token
/// as a Bearer, the delegation, and the agent key's agreement to that owner.
/// The mock answers as identity does: 400 for a proof that does not hold,
/// and otherwise until when the agent may mint.
#[spec("AAUTH-007")]
#[tokio::test]
async fn authorize_sends_the_delegation_with_the_keys_agreement_to_the_owner() {
    let keypair = AgentKeypair::generate();
    let agent = did(&keypair);
    let server = MockServer::start().await;
    let expected = agent.clone();
    Mock::given(method("POST"))
        .and(path("/agents/authorize"))
        .and(header("authorization", "Bearer owner-token"))
        .respond_with(move |request: &Request| {
            let sent = body(request);
            let mut rest = sent.clone();
            let proof = rest
                .as_object_mut()
                .and_then(|fields| fields.remove("proof"))
                .unwrap_or(Value::Null);
            let delegation = json!({
                "agent_did": expected,
                "name": "Arkavo Edge",
                "entitlements": [MARKET_REQUEST],
                "short_lived": true,
            });
            if rest != delegation {
                return ResponseTemplate::new(422).set_body_string("unexpected body");
            }
            if !agrees_to(&expected, OWNER, &proof) {
                return ResponseTemplate::new(400).set_body_string("Invalid proof");
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "success": true,
                "message": "Agent authorized successfully",
                "agent": expected,
                "state": "eligible",
                "state_version": 1,
                "appraised_until": 1_790_043_200,
                "confirmed": true,
            }))
        })
        .mount(&server)
        .await;

    let authorized = client(&server)
        .authorize(
            "owner-token",
            &owner(),
            &keypair,
            &market_delegation(&keypair),
        )
        .await
        .unwrap();

    assert_eq!(authorized.appraised_until.timestamp(), 1_790_043_200);
}

/// The agreement is the key's own: a delegation that names another agent is
/// refused here, before identity or the owner's token is involved.
#[spec("AAUTH-007")]
#[tokio::test]
async fn authorize_refuses_a_delegation_for_another_key() {
    let server = MockServer::start().await;
    let keypair = AgentKeypair::generate();
    let other = market_delegation(&AgentKeypair::generate());

    let err = client(&server)
        .authorize("owner-token", &owner(), &keypair, &other)
        .await
        .unwrap_err();

    assert!(matches!(err, AgentAuthError::AuthorizeRequest(_)), "{err}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// Identity's 403 says what the owner has to change (an entitlement they do
/// not hold, a quarantined agent), so its words reach the owner.
#[tokio::test]
async fn a_refused_authorize_is_reported_in_identity_words() {
    let server = MockServer::start().await;
    let refusal =
        "Entitlement 'https://arkavo.ai/attr/tdf/value/decrypt' is not held by the delegator";
    Mock::given(method("POST"))
        .and(path("/agents/authorize"))
        .respond_with(ResponseTemplate::new(403).set_body_string(refusal))
        .mount(&server)
        .await;

    let keypair = AgentKeypair::generate();
    let err = client(&server)
        .authorize(
            "owner-token",
            &owner(),
            &keypair,
            &market_delegation(&keypair),
        )
        .await
        .unwrap_err();

    assert!(matches!(&err, AgentAuthError::AuthorizeRefused(text) if text == refusal));
    assert!(err.to_string().contains(refusal), "{err}");
}

/// A 401 means the passkey sign-in behind the token is too old (identity
/// wants one from the last hour). The owner can fix that; a retry cannot.
#[tokio::test]
async fn a_stale_sign_in_is_told_apart_from_a_refusal() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents/authorize"))
        .respond_with(ResponseTemplate::new(401).set_body_string("Unauthorized"))
        .mount(&server)
        .await;

    let keypair = AgentKeypair::generate();
    let err = client(&server)
        .authorize(
            "owner-token",
            &owner(),
            &keypair,
            &market_delegation(&keypair),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(err, AgentAuthError::OwnerSignInRejected(_)),
        "{err}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// An answer for a different agent, or one that is not `eligible`, is not
/// the authorization that was asked for. That includes a claim identity
/// left waiting for the agent: nothing can be minted under it.
#[spec("AAUTH-007")]
#[tokio::test]
async fn an_answer_that_is_not_this_agent_in_force_is_not_taken_as_success() {
    let keypair = AgentKeypair::generate();
    for (agent, state, confirmed) in [
        ("did:key:z6MkOther".to_string(), "eligible", true),
        (did(&keypair), "unassessed", false),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/agents/authorize"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": true,
                "message": "Waiting for the agent to confirm its owner",
                "agent": agent,
                "state": state,
                "state_version": 1,
                "appraised_until": 1_790_043_200,
                "confirmed": confirmed,
            })))
            .mount(&server)
            .await;

        let err = client(&server)
            .authorize(
                "owner-token",
                &owner(),
                &keypair,
                &market_delegation(&keypair),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, AgentAuthError::InvalidResponse(_)), "{err}");
    }
}

/// A claim that waits for the agent stops issuance with its own pinned
/// body. It is told apart from every other refusal because it is the one
/// the person at the agent can lift, and it is not retried.
#[spec("AAUTH-008")]
#[tokio::test]
async fn a_waiting_claim_is_told_apart_from_other_refusals() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/challenge"))
        .respond_with(ResponseTemplate::new(403).set_body_string(WAITING))
        .mount(&server)
        .await;

    let retrying =
        AgentAuthClient::with_config(AgentAuthConfig::new(server.uri()).with_max_retries(2))
            .unwrap();
    let err = retrying.mint(&AgentKeypair::generate()).await.unwrap_err();

    assert!(matches!(err, AgentAuthError::OwnerNotConfirmed), "{err}");
    assert!(err.to_string().contains("arkavo agent confirm"), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// Asking who claims the key: the question is signed by the key and agrees
/// to nothing, and the answer names the owner the agreement would cover.
#[spec("AAUTH-008")]
#[tokio::test]
async fn claim_asks_with_the_keys_question_and_reads_who_claims_it() {
    let keypair = AgentKeypair::generate();
    let agent = did(&keypair);
    let server = MockServer::start().await;
    let expected = agent.clone();
    Mock::given(method("POST"))
        .and(path("/agents/claim"))
        .respond_with(move |request: &Request| {
            let sent = body(request);
            if sent["agent_did"] != expected.as_str() || sent.as_object().unwrap().len() != 2 {
                return ResponseTemplate::new(422).set_body_string("unexpected body");
            }
            // An agreement in place of the question must not pass.
            if !asks_who_claims(&expected, &sent["proof"])
                || agrees_to(&expected, OWNER, &sent["proof"])
            {
                return ResponseTemplate::new(401).set_body_string("Invalid proof: signature");
            }
            ResponseTemplate::new(200).set_body_json(claim_body(&expected, "unassessed", false))
        })
        .mount(&server)
        .await;

    let claim = client(&server)
        .claim(&keypair)
        .await
        .unwrap()
        .expect("a claim");

    assert_eq!(claim.agent, agent);
    assert_eq!(claim.owner, owner());
    assert_eq!(claim.owner_username, "alice");
    assert_eq!(claim.name, "build agent");
    assert_eq!(claim.entitlements, [MARKET_REQUEST]);
    assert_eq!(claim.state, "unassessed");
    assert_eq!(claim.appraised_until.unwrap().timestamp(), 1_790_043_200);
    assert!(!claim.confirmed);
}

/// 404 is an answer, not a failure: nobody claims the key.
#[spec("AAUTH-008")]
#[tokio::test]
async fn nobody_claiming_the_key_is_not_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents/claim"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Delegation not found"))
        .mount(&server)
        .await;

    let claim = client(&server).claim(&AgentKeypair::generate()).await;

    assert!(matches!(claim, Ok(None)), "{claim:?}");
}

/// A proof identity does not accept is most often a clock that is off, so
/// the error says so; a claim about another key, or one whose owner is not
/// an account id, is not a claim on this agent.
#[spec("AAUTH-008")]
#[tokio::test]
async fn a_claim_that_cannot_be_trusted_is_refused() {
    let keypair = AgentKeypair::generate();

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents/claim"))
        .respond_with(ResponseTemplate::new(401).set_body_string("Invalid proof: more than 300 s"))
        .mount(&server)
        .await;
    let err = client(&server).claim(&keypair).await.unwrap_err();
    assert!(matches!(&err, AgentAuthError::ProofRejected(_)), "{err}");
    assert!(err.to_string().contains("clock"), "{err}");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents/claim"))
        .respond_with(ResponseTemplate::new(200).set_body_json(claim_body(
            "did:key:z6MkOther",
            "unassessed",
            false,
        )))
        .mount(&server)
        .await;
    let err = client(&server).claim(&keypair).await.unwrap_err();
    assert!(matches!(err, AgentAuthError::InvalidResponse(_)), "{err}");

    let server = MockServer::start().await;
    let mut forged = claim_body(&did(&keypair), "unassessed", false);
    forged["owner"] = json!("alice\narkavo-agent-owner");
    Mock::given(method("POST"))
        .and(path("/agents/claim"))
        .respond_with(ResponseTemplate::new(200).set_body_json(forged))
        .mount(&server)
        .await;
    assert!(client(&server).claim(&keypair).await.is_err());
}

/// The agent's agreement: the owner the person approved, signed for by the
/// key, and the claim in force afterwards.
#[spec("AAUTH-008")]
#[tokio::test]
async fn confirm_sends_the_keys_agreement_to_the_approved_owner() {
    let keypair = AgentKeypair::generate();
    let agent = did(&keypair);
    let server = MockServer::start().await;
    let expected = agent.clone();
    Mock::given(method("POST"))
        .and(path("/agents/confirm"))
        .respond_with(move |request: &Request| {
            let sent = body(request);
            if sent["agent_did"] != expected.as_str()
                || sent["owner"] != OWNER
                || sent.as_object().unwrap().len() != 3
            {
                return ResponseTemplate::new(422).set_body_string("unexpected body");
            }
            if !agrees_to(&expected, OWNER, &sent["proof"]) {
                return ResponseTemplate::new(401).set_body_string("Invalid proof: signature");
            }
            ResponseTemplate::new(200).set_body_json(claim_body(&expected, "eligible", true))
        })
        .mount(&server)
        .await;

    let claim = client(&server).confirm(&keypair, &owner()).await.unwrap();

    assert_eq!(claim.owner, owner());
    assert_eq!(claim.state, "eligible");
    assert!(claim.confirmed);
}

/// The person approved one owner. When another account holds the claim by
/// the time the agreement arrives, or none does, identity answers 404 and
/// nothing was agreed: the claim has to be read and approved again.
#[spec("AAUTH-008")]
#[tokio::test]
async fn confirm_reports_a_claim_that_changed_under_it() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents/confirm"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Delegation not found"))
        .mount(&server)
        .await;

    let err = client(&server)
        .confirm(&AgentKeypair::generate(), &owner())
        .await
        .unwrap_err();

    assert!(matches!(err, AgentAuthError::ClaimChanged), "{err}");
}

/// An answer that names another owner, or that does not record the
/// agreement, is not the confirmation that was asked for. A quarantined
/// key keeps identity's words.
#[spec("AAUTH-008")]
#[tokio::test]
async fn confirm_takes_only_its_own_agreement_as_success() {
    let keypair = AgentKeypair::generate();
    let agent = did(&keypair);

    let mut another_owner = claim_body(&agent, "eligible", true);
    another_owner["owner"] = json!(OTHER_OWNER);
    for answer in [another_owner, claim_body(&agent, "unassessed", false)] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/agents/confirm"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
        let err = client(&server)
            .confirm(&keypair, &owner())
            .await
            .unwrap_err();
        assert!(matches!(err, AgentAuthError::InvalidResponse(_)), "{err}");
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents/confirm"))
        .respond_with(ResponseTemplate::new(403).set_body_string("Workload quarantined"))
        .mount(&server)
        .await;
    let err = client(&server)
        .confirm(&keypair, &owner())
        .await
        .unwrap_err();
    assert!(matches!(&err, AgentAuthError::Refused(text) if text == "Workload quarantined"));
}

/// Any `did:key`: revoking is about the owner, so the key signs nothing.
const REVOKED_AGENT: &str = "did:key:z6MkhaXgBZDvotDkL5257faiztiGiC2QtKLGpbnnEGta2doK";

/// The owner's revoke, as identity 0.37.0 words it: the owner's sign-in token
/// as a Bearer on `DELETE /agents/delegations/{did}`, answered 204.
#[spec("AAUTH-009")]
#[tokio::test]
async fn revoke_presents_the_owners_sign_in_for_this_agent() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path(format!("/agents/delegations/{REVOKED_AGENT}")))
        .and(header("authorization", "Bearer owner-token"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    client(&server)
        .revoke("owner-token", REVOKED_AGENT)
        .await
        .unwrap();
}

/// Only the owner may revoke. Identity's contract does not pin the body of
/// that refusal (this one is a stand-in), so whatever it says reaches the
/// owner unchanged.
#[spec("AAUTH-009")]
#[tokio::test]
async fn a_refused_revoke_is_reported_in_identity_words() {
    let server = MockServer::start().await;
    let refusal = "Forbidden";
    Mock::given(method("DELETE"))
        .and(path(format!("/agents/delegations/{REVOKED_AGENT}")))
        .respond_with(ResponseTemplate::new(403).set_body_string(refusal))
        .mount(&server)
        .await;

    let err = client(&server)
        .revoke("owner-token", REVOKED_AGENT)
        .await
        .unwrap_err();

    assert!(matches!(&err, AgentAuthError::RevokeRefused(text) if text == refusal));
    assert!(err.to_string().contains(refusal), "{err}");
}

/// Revoking wants the same fresh passkey sign-in as authorizing, and a retry
/// cannot supply one.
#[spec("AAUTH-009")]
#[tokio::test]
async fn a_stale_sign_in_stops_a_revoke_without_a_retry() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path(format!("/agents/delegations/{REVOKED_AGENT}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Invalid token"))
        .mount(&server)
        .await;
    let client =
        AgentAuthClient::with_config(AgentAuthConfig::new(server.uri()).with_max_retries(3))
            .unwrap();

    let err = client
        .revoke("owner-token", REVOKED_AGENT)
        .await
        .unwrap_err();

    assert!(
        matches!(err, AgentAuthError::OwnerSignInRejected(_)),
        "{err}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// The DID becomes a path segment, so anything that is not a plain `did:key`
/// is refused before identity is called.
#[spec("AAUTH-009")]
#[tokio::test]
async fn a_did_that_would_change_the_path_is_never_sent() {
    let server = MockServer::start().await;

    for did in [
        "",
        "did:web:example.com",
        "did:key:z6Mk/../../authorize",
        "did:key:z6Mk?x=1",
        "did:key:z6Mk abc",
    ] {
        let err = client(&server)
            .revoke("owner-token", did)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AgentAuthError::RevokeRequest(_)),
            "{did:?}: {err}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

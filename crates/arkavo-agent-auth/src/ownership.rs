//! Who an agent acts for: the owner's authorize, and the agent key's
//! agreement to that owner (authnz-rs `docs/agent-credentials-contract.md`
//! v3). Minting tokens under the delegation this establishes is
//! [`crate::client`]'s part.

use crate::{
    client::AgentAuthClient,
    error::AgentAuthError,
    proof::{self, OwnerId},
    types::{AuthorizeRequest, AuthorizeResponse, Authorized, Claim, Delegation},
};
use arkavo_crypto::AgentKeypair;

/// What a failed claim or confirm becomes. Neither is retried: the person
/// at the agent is deciding, and a repeat changes no answer here.
async fn claim_failure(response: reqwest::Response) -> AgentAuthError {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    match status {
        reqwest::StatusCode::UNAUTHORIZED => AgentAuthError::ProofRejected(body),
        reqwest::StatusCode::FORBIDDEN => AgentAuthError::Refused(body),
        _ => AgentAuthError::ClaimRequest(format!("Server returned status {status}: {body}")),
    }
}

/// A claim identity sent, once it is known to be about this key.
async fn read_claim(response: reqwest::Response, did: &str) -> Result<Claim, AgentAuthError> {
    let claim: Claim = response.json().await?;
    if claim.agent != did {
        return Err(AgentAuthError::InvalidResponse(format!(
            "identity answered for agent {}",
            claim.agent
        )));
    }
    Ok(claim)
}

impl AgentAuthClient {
    /// Authorize this agent for the owner whose sign-in `owner_token` is.
    ///
    /// `owner_token` is an identity access token carrying `agents:delegate`,
    /// from a passkey sign-in no more than an hour old, and `owner` is the
    /// account it was issued to. It is the owner's decision, so this is never
    /// retried: a refusal or a stale sign-in needs the owner, not another
    /// attempt.
    ///
    /// The agent's key agrees to that owner in the same request. Identity
    /// puts a delegation in force only once the key has agreed, and the
    /// program that holds both the key and the owner's sign-in is the one
    /// place where the agreement can travel with the authorize.
    pub async fn authorize(
        &self,
        owner_token: &str,
        owner: &OwnerId,
        keypair: &AgentKeypair,
        delegation: &Delegation,
    ) -> Result<Authorized, AgentAuthError> {
        let did = keypair.public_key().to_did_key();
        if delegation.agent_did != did {
            return Err(AgentAuthError::AuthorizeRequest(
                "the delegation names an agent other than this key's".into(),
            ));
        }
        let url = format!("{}/agents/authorize", self.config.base_url);
        let response = self
            .http_client
            .post(&url)
            .bearer_auth(owner_token)
            .json(&AuthorizeRequest {
                delegation,
                proof: proof::owner_agreement(keypair, owner, chrono::Utc::now().timestamp()),
            })
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(match status {
                reqwest::StatusCode::FORBIDDEN => AgentAuthError::AuthorizeRefused(body),
                reqwest::StatusCode::UNAUTHORIZED => AgentAuthError::OwnerSignInRejected(body),
                _ => AgentAuthError::AuthorizeRequest(format!(
                    "Server returned status {status}: {body}"
                )),
            });
        }

        let answer: AuthorizeResponse = response.json().await?;
        if answer.agent != did || answer.state != "eligible" {
            return Err(AgentAuthError::InvalidResponse(format!(
                "identity answered for agent {} in state {}",
                answer.agent, answer.state
            )));
        }
        tracing::info!(event = "auth_decision", action = "permit", subject = %answer.agent, "Agent authorized by its owner");
        Ok(Authorized {
            appraised_until: answer.appraised_until,
        })
    }

    /// Revoke an agent's delegation as its owner.
    ///
    /// `owner_token` is the owner's `agents:delegate` sign-in token, as for
    /// [`Self::authorize`]. Identity answers the same for a delegation that
    /// was already revoked, so revoking twice is not an error. Never retried:
    /// a refusal is the owner's to act on.
    pub async fn revoke(&self, owner_token: &str, agent_did: &str) -> Result<(), AgentAuthError> {
        // The DID becomes a path segment of a request that carries the
        // owner's token, so it must be nothing but a `did:key`.
        let key = agent_did.strip_prefix("did:key:").unwrap_or_default();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(AgentAuthError::RevokeRequest(format!(
                "not a did:key: {agent_did:?}"
            )));
        }

        let url = format!("{}/agents/delegations/{agent_did}", self.config.base_url);
        let response = self
            .http_client
            .delete(&url)
            .bearer_auth(owner_token)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(match status {
                reqwest::StatusCode::FORBIDDEN => AgentAuthError::RevokeRefused(body),
                reqwest::StatusCode::UNAUTHORIZED => AgentAuthError::OwnerSignInRejected(body),
                _ => AgentAuthError::RevokeRequest(format!(
                    "Server returned status {status}: {body}"
                )),
            });
        }
        tracing::info!(event = "auth_decision", action = "revoke", subject = %agent_did, "Agent delegation revoked by its owner");
        Ok(())
    }

    /// Ask identity who claims this agent's key.
    ///
    /// `None` when nobody does: no account has authorized the key, or the
    /// claim was withdrawn or has run out. Asking agrees to nothing, and only
    /// the key's holder gets an answer.
    pub async fn claim(&self, keypair: &AgentKeypair) -> Result<Option<Claim>, AgentAuthError> {
        let did = keypair.public_key().to_did_key();
        let url = format!("{}/agents/claim", self.config.base_url);
        let response = self
            .http_client
            .post(&url)
            .json(&serde_json::json!({
                "agent_did": did,
                "proof": proof::claim_question(keypair, chrono::Utc::now().timestamp()),
            }))
            .send()
            .await?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(claim_failure(response).await);
        }
        read_claim(response, &did).await.map(Some)
    }

    /// Agree, with this agent's key, to act for `owner`.
    ///
    /// The caller has shown the claim to the person at the agent and has
    /// their approval of that owner: this is the agent's half of an
    /// authorization, and nothing in an agent loop may give it. The answer
    /// is the claim as it stands afterwards.
    pub async fn confirm(
        &self,
        keypair: &AgentKeypair,
        owner: &OwnerId,
    ) -> Result<Claim, AgentAuthError> {
        let did = keypair.public_key().to_did_key();
        let url = format!("{}/agents/confirm", self.config.base_url);
        let response = self
            .http_client
            .post(&url)
            .json(&serde_json::json!({
                "agent_did": did,
                "owner": owner,
                "proof": proof::owner_agreement(keypair, owner, chrono::Utc::now().timestamp()),
            }))
            .send()
            .await?;

        // Identity answers 404 when the account that claims the key is no
        // longer the one agreed to, as well as when nobody claims it.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(AgentAuthError::ClaimChanged);
        }
        if !response.status().is_success() {
            return Err(claim_failure(response).await);
        }
        let claim = read_claim(response, &did).await?;
        if &claim.owner != owner || !claim.confirmed {
            return Err(AgentAuthError::InvalidResponse(
                "identity did not record the agreement to this owner".into(),
            ));
        }
        tracing::info!(event = "auth_decision", action = "permit", subject = %did, owner = %owner, "Agent agreed to its owner");
        Ok(claim)
    }
}

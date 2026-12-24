//! What the agent's key signs for identity besides a challenge: its
//! agreement to an owner, and its question of who claims it (authnz-rs
//! `docs/agent-credentials-contract.md` v3, "The agent's agreement to its
//! owner").
//!
//! Every proof is `<unix_ts>.<base64url-no-pad Ed25519 signature>`. The
//! signed bytes open with a line naming the purpose, so one message can
//! never be taken for the other or for a challenge.

use crate::error::AgentAuthError;
use arkavo_crypto::AgentKeypair;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::fmt;

/// An owner's account id as the agreement names it: a UUID, hyphenated and
/// lower case, without the `arkavo:` prefix an access token's `sub` carries.
///
/// The id is one line of the bytes the agent's key signs. Holding it to
/// this exact shape is what keeps anything else, a line break above all,
/// out of a message signed with that key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OwnerId(String);

impl OwnerId {
    /// Read an owner id as identity sends it in a claim, or as a person
    /// types it.
    pub fn parse(raw: &str) -> Result<Self, AgentAuthError> {
        let hyphen = |i: usize| matches!(i, 8 | 13 | 18 | 23);
        let well_formed = raw.len() == 36
            && raw.bytes().enumerate().all(|(i, b)| {
                if hyphen(i) {
                    b == b'-'
                } else {
                    matches!(b, b'0'..=b'9' | b'a'..=b'f')
                }
            });
        if well_formed {
            Ok(Self(raw.to_owned()))
        } else {
            Err(AgentAuthError::InvalidResponse(
                "an owner id is a lower-case hyphenated UUID".into(),
            ))
        }
    }

    /// The owner an identity access token was issued to: its `sub`, with or
    /// without the `arkavo:` prefix.
    pub fn from_subject(sub: &str) -> Result<Self, AgentAuthError> {
        Self::parse(sub.strip_prefix("arkavo:").unwrap_or(sub))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OwnerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for OwnerId {
    type Error = AgentAuthError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl From<OwnerId> for String {
    fn from(owner: OwnerId) -> Self {
        owner.0
    }
}

fn sign(keypair: &AgentKeypair, unix_ts: i64, message: &str) -> String {
    let signature = URL_SAFE_NO_PAD.encode(keypair.sign(message.as_bytes()));
    format!("{unix_ts}.{signature}")
}

/// The key's agreement to act for `owner`, dated `unix_ts`.
///
/// Sent with an authorize or a confirm. It names the owner, so no other
/// account can use it, and identity accepts it only within five minutes of
/// its date.
pub(crate) fn owner_agreement(keypair: &AgentKeypair, owner: &OwnerId, unix_ts: i64) -> String {
    let did = keypair.public_key().to_did_key();
    sign(
        keypair,
        unix_ts,
        &format!("arkavo-agent-owner\n{owner}\n{did}\n{unix_ts}"),
    )
}

/// The key's question of who claims it, dated `unix_ts`. It agrees to
/// nothing.
pub(crate) fn claim_question(keypair: &AgentKeypair, unix_ts: i64) -> String {
    let did = keypair.public_key().to_did_key();
    sign(
        keypair,
        unix_ts,
        &format!("arkavo-agent-claim\n{did}\n{unix_ts}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkavo_test_macros::spec;

    const OWNER: &str = "0b9f6a52-3c1d-4e7a-9f55-2d8c1a7e4b90";
    const NOW: i64 = 1_800_000_000;

    fn verified(keypair: &AgentKeypair, proof: &str, message: &str) -> bool {
        let (ts, signature) = proof.split_once('.').expect("<ts>.<signature>");
        assert_eq!(ts, NOW.to_string());
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .expect("base64url, no pad");
        keypair
            .public_key()
            .verify(message.as_bytes(), &signature)
            .is_ok()
    }

    /// The bytes are the contract's, to the line: identity verifies exactly
    /// these and nothing near them.
    #[spec("AAUTH-007")]
    #[test]
    fn the_signed_messages_are_contract_v3() {
        let keypair = AgentKeypair::generate();
        let did = keypair.public_key().to_did_key();
        let owner = OwnerId::parse(OWNER).unwrap();

        let agreement = owner_agreement(&keypair, &owner, NOW);
        assert!(verified(
            &keypair,
            &agreement,
            &format!("arkavo-agent-owner\n{OWNER}\n{did}\n{NOW}")
        ));

        let question = claim_question(&keypair, NOW);
        assert!(verified(
            &keypair,
            &question,
            &format!("arkavo-agent-claim\n{did}\n{NOW}")
        ));
    }

    /// Asking who claims the key must never double as agreeing to them.
    #[spec("AAUTH-007")]
    #[test]
    fn a_question_is_not_an_agreement() {
        let keypair = AgentKeypair::generate();
        let did = keypair.public_key().to_did_key();
        let question = claim_question(&keypair, NOW);
        assert!(!verified(
            &keypair,
            &question,
            &format!("arkavo-agent-owner\n{OWNER}\n{did}\n{NOW}")
        ));
    }

    #[spec("AAUTH-007")]
    #[test]
    fn an_owner_id_is_exactly_a_lower_case_hyphenated_uuid() {
        assert_eq!(OwnerId::parse(OWNER).unwrap().as_str(), OWNER);
        assert_eq!(
            OwnerId::from_subject(&format!("arkavo:{OWNER}")).unwrap(),
            OwnerId::parse(OWNER).unwrap()
        );
        assert_eq!(
            OwnerId::from_subject(OWNER).unwrap(),
            OwnerId::parse(OWNER).unwrap()
        );

        for bad in [
            "",
            "alice",
            &OWNER.to_uppercase(),
            &OWNER.replace('-', ""),
            &format!("{OWNER}\n"),
            &format!("{}\n{}", &OWNER[..17], &OWNER[18..]),
            &format!("arkavo:{OWNER}"),
            &format!("{OWNER}0"),
        ] {
            assert!(OwnerId::parse(bad).is_err(), "accepted {bad:?}");
        }
    }

    /// A claim whose owner is not a UUID is refused as it is read, before
    /// anything could be signed over it.
    #[spec("AAUTH-007")]
    #[test]
    fn an_owner_id_is_checked_when_it_is_read_from_json() {
        let ok: OwnerId = serde_json::from_str(&format!("\"{OWNER}\"")).unwrap();
        assert_eq!(ok.as_str(), OWNER);
        assert!(serde_json::from_str::<OwnerId>("\"someone\\nelse\"").is_err());
    }
}

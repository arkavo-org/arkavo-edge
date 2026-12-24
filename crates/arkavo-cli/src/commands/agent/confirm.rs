//! `arkavo agent confirm`: the agent's key agrees to the account that asked
//! to own it.
//!
//! An owner who authorizes this agent from another device does it without
//! the agent's key, and identity holds that as a claim until the key agrees.
//! The agreement is the agent's half of the authorization, so it is given
//! only after the person at this machine has seen who is asking. Like
//! `authorize`, this is not a tool and nothing in the agent loop reaches it:
//! an agent that could agree by itself would accept any account that asked.

use arkavo_agent_auth::{AgentAuthClient, AgentAuthConfig, Claim, OwnerId};
use arkavo_crypto::AgentKeypair;
use std::io::{BufRead, IsTerminal, Write};

const HELP: &str = "Agree to the account that asked to own this machine's agent

USAGE:
    arkavo agent confirm [--owner <ACCOUNT-ID>]

When an owner authorizes this agent from another device (for example by
scanning the QR code that `arkavo agent run --trust` shows), the agent cannot
act for them until its own key agrees. This command shows who is asking and
what they would let the agent do, and agrees only once you approve.

Agree only to an account you expect. The account ID is what the agreement
covers; the user name beside it is a label that account chose.

OPTIONS:
    --owner <ACCOUNT-ID>  Agree without asking, and only if this is the
                          account that claims the agent. For use where there
                          is no terminal to answer on
    -h, --help            Show this help";

/// How the person at the agent approves an owner.
#[derive(Debug, PartialEq, Eq)]
enum Approval {
    /// Show the claim and ask on the terminal.
    Ask,
    /// They named the owner beforehand; agree to that account and no other.
    Named(OwnerId),
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Confirm(Approval),
}

fn refuse(message: &str) -> String {
    format!("{message}\nRun 'arkavo agent confirm --help' for usage")
}

/// Decide what to do before identity is asked anything.
fn plan(args: &[String]) -> Result<Invocation, String> {
    let mut approval = Approval::Ask;
    let mut help = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-h" | "--help" | "help" => help = true,
            "--owner" => {
                let id = rest
                    .next()
                    .ok_or_else(|| refuse("--owner needs an account ID"))?;
                let owner = OwnerId::parse(id).map_err(|_| {
                    refuse(&format!(
                        "'{}' is not an account ID (a lower-case UUID)",
                        printable(id)
                    ))
                })?;
                approval = Approval::Named(owner);
            }
            other => return Err(refuse(&format!("unexpected argument '{other}'"))),
        }
    }
    Ok(if help {
        Invocation::Help
    } else {
        Invocation::Confirm(approval)
    })
}

/// A label from identity, safe to print: user names, agent names and
/// entitlements are chosen by other accounts, and a terminal acts on control
/// characters and on the invisible ones that reorder or hide text.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || reorders_or_hides(c) {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

/// Format characters a terminal does not show but may act on: the
/// bidirectional marks, embeddings, overrides and isolates, which can move
/// the rest of a line around a label, and the zero-width characters.
const fn reorders_or_hides(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn describe(claim: &Claim) -> String {
    let mut lines = vec![
        format!("    Agent:        {}", printable(&claim.agent)),
        format!("    Owner:        {}", claim.owner),
        format!(
            "    User name:    {} (a label, not an identity)",
            printable(&claim.owner_username)
        ),
        format!("    Agent label:  {}", printable(&claim.name)),
        "    It may:".to_string(),
    ];
    lines.extend(
        claim
            .entitlements
            .iter()
            .map(|e| format!("        {}", printable(e))),
    );
    lines.join("\n")
}

/// What became of the claim.
#[derive(Debug)]
enum Outcome {
    /// The key had agreed to this owner before; nothing was sent.
    AlreadyAgreed(Claim),
    Agreed(Claim),
}

/// Read the claim, get the person's approval of its owner, and agree.
///
/// `ask` is shown the claim and answers whether the person approves. It is
/// consulted only under [`Approval::Ask`]; a named owner is compared with
/// the claim's and never asked about. Nothing is sent to identity's confirm
/// endpoint unless one of the two approves the account that claims the key.
async fn confirm_claim(
    identity: &AgentAuthClient,
    keypair: &AgentKeypair,
    approval: Approval,
    ask: impl FnOnce(&Claim) -> bool,
) -> Result<Outcome, Box<dyn std::error::Error>> {
    let Some(claim) = identity.claim(keypair).await? else {
        return Err(
            "No account has asked to own this agent, or its request was withdrawn or \
             has run out. The owner authorizes the agent first; then run this command again."
                .into(),
        );
    };
    // A named owner is checked first, so `--owner` never reports success
    // for an agent that acts for another account, agreed already or not.
    if let Approval::Named(owner) = &approval
        && *owner != claim.owner
    {
        return Err(format!(
            "The account that claims this agent is {}, not {owner}. Nothing was agreed.",
            claim.owner
        )
        .into());
    }
    if claim.confirmed {
        return Ok(Outcome::AlreadyAgreed(claim));
    }
    if matches!(approval, Approval::Ask) && !ask(&claim) {
        return Err("Nothing was agreed.".into());
    }
    Ok(Outcome::Agreed(
        identity.confirm(keypair, &claim.owner).await?,
    ))
}

/// Ask on the terminal. Anything but a typed `yes` declines, and so does a
/// session with no terminal: a piped answer is not a person's approval.
fn ask_on_terminal(claim: &Claim) -> bool {
    println!("{}\n", describe(claim));
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "There is no terminal to answer on. To agree, name the account: \
             arkavo agent confirm --owner {}",
            claim.owner
        );
        return false;
    }
    print!("Let this account own the agent? Type yes to agree: ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer).is_ok() && is_yes(&answer)
}

fn is_yes(answer: &str) -> bool {
    answer.trim().eq_ignore_ascii_case("yes")
}

fn report(outcome: &Outcome) -> String {
    let (lead, claim) = match outcome {
        Outcome::AlreadyAgreed(claim) => ("This agent has already agreed to its owner", claim),
        Outcome::Agreed(claim) => ("Agreed", claim),
    };
    let until = claim.appraised_until.map(|t| {
        t.with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M %:z")
            .to_string()
    });
    match (claim.state.as_str(), until) {
        ("eligible", Some(until)) => format!(
            "{lead}. The agent can act for {} until {until}; the owner renews it by \
             authorizing again.",
            claim.owner
        ),
        ("eligible", None) => format!("{lead}. The agent can act for {}.", claim.owner),
        (state, _) => format!(
            "{lead}. The agent cannot act for {} yet: identity reports it as {}. The owner \
             authorizes it again to renew.",
            claim.owner,
            printable(state)
        ),
    }
}

// Both `Handle::block_on` and `Runtime::block_on` are disallowed by
// `.clippy.toml` (nesting a runtime inside a runtime can panic). This is a
// CLI entry point: it reuses an ambient runtime when one exists and only
// builds its own otherwise.
#[allow(clippy::disallowed_methods)]
pub(super) fn execute(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let approval = match plan(args)? {
        Invocation::Help => {
            println!("{HELP}");
            return Ok(());
        }
        Invocation::Confirm(approval) => approval,
    };
    let run_async = run(approval);
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(run_async),
        Err(_) => tokio::runtime::Runtime::new()?.block_on(run_async),
    }
}

async fn run(approval: Approval) -> Result<(), Box<dyn std::error::Error>> {
    let keypair = arkavo_registration::load_or_create_agent_keypair()?;
    // The person decides once: a refusal is theirs to act on, not to retry.
    let identity = AgentAuthClient::with_config(AgentAuthConfig::default().with_max_retries(0))?;
    println!("An account has to be approved here before this agent acts for it.\n");
    let outcome = confirm_claim(&identity, &keypair, approval, ask_on_terminal).await?;
    println!("{}", report(&outcome));
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use arkavo_test_macros::spec;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const OWNER: &str = "0b9f6a52-3c1d-4e7a-9f55-2d8c1a7e4b90";
    const OTHER: &str = "7d1e2f30-4a5b-4c6d-8e9f-a0b1c2d3e4f5";

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    fn owner(id: &str) -> OwnerId {
        OwnerId::parse(id).unwrap()
    }

    fn claim_json(keypair: &AgentKeypair, state: &str, confirmed: bool) -> serde_json::Value {
        json!({
            "agent": keypair.public_key().to_did_key(),
            "owner": OWNER,
            "owner_username": "alice",
            "name": "build agent",
            "entitlements": ["https://arkavo.net/attr/market/value/request"],
            "state": state,
            "appraised_until": 1_790_043_200,
            "confirmed": confirmed,
        })
    }

    /// A mock identity holding a claim on `keypair` that waits, and
    /// answering a confirm with the claim in force.
    async fn identity_with_waiting_claim(keypair: &AgentKeypair) -> (MockServer, AgentAuthClient) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/agents/claim"))
            .respond_with(ResponseTemplate::new(200).set_body_json(claim_json(
                keypair,
                "unassessed",
                false,
            )))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/agents/confirm"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(claim_json(keypair, "eligible", true)),
            )
            .mount(&server)
            .await;
        let client =
            AgentAuthClient::with_config(AgentAuthConfig::new(server.uri()).with_max_retries(0))
                .unwrap();
        (server, client)
    }

    async fn confirms_sent(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/agents/confirm")
            .count()
    }

    #[spec("AAUTH-008")]
    #[test]
    fn the_owner_can_be_named_and_must_be_an_account_id() {
        assert_eq!(plan(&[]), Ok(Invocation::Confirm(Approval::Ask)));
        assert_eq!(
            plan(&args(&["--owner", OWNER])),
            Ok(Invocation::Confirm(Approval::Named(owner(OWNER))))
        );
        assert_eq!(plan(&args(&["--owner", OWNER, "-h"])), Ok(Invocation::Help));
        for bad in [
            args(&["--owner"]),
            args(&["--owner", "alice"]),
            args(&["--yes"]),
        ] {
            assert!(plan(&bad).is_err(), "{bad:?}");
        }
    }

    /// Only a typed `yes` is an approval.
    #[spec("AAUTH-008")]
    #[test]
    fn only_yes_agrees() {
        for yes in ["yes", "YES\n", "  Yes  "] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "y", "no", "yes please", "ok"] {
            assert!(!is_yes(no), "{no:?}");
        }
    }

    /// The claim is shown before anything is agreed, and the approval is for
    /// the owner it names.
    #[spec("AAUTH-008")]
    #[tokio::test]
    async fn an_approved_claim_is_agreed_to() {
        let keypair = AgentKeypair::generate();
        let (server, identity) = identity_with_waiting_claim(&keypair).await;

        let mut shown = None;
        let outcome = confirm_claim(&identity, &keypair, Approval::Ask, |claim| {
            shown = Some(claim.owner.clone());
            true
        })
        .await
        .unwrap();

        assert_eq!(shown, Some(owner(OWNER)));
        assert!(matches!(&outcome, Outcome::Agreed(claim) if claim.confirmed));
        assert!(report(&outcome).starts_with("Agreed. The agent can act for"));
        assert_eq!(confirms_sent(&server).await, 1);
    }

    /// Declining sends identity nothing: the claim stays as it was.
    #[spec("AAUTH-008")]
    #[tokio::test]
    async fn a_declined_claim_is_not_agreed_to() {
        let keypair = AgentKeypair::generate();
        let (server, identity) = identity_with_waiting_claim(&keypair).await;

        let err = confirm_claim(&identity, &keypair, Approval::Ask, |_| false)
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "Nothing was agreed.");
        assert_eq!(confirms_sent(&server).await, 0);
    }

    /// A named owner is an approval of that account alone, and stands in for
    /// the question: the person is not asked, and another account's claim is
    /// left alone.
    #[spec("AAUTH-008")]
    #[tokio::test]
    async fn a_named_owner_agrees_only_to_that_account() {
        let keypair = AgentKeypair::generate();
        let (server, identity) = identity_with_waiting_claim(&keypair).await;
        let never = |_: &Claim| -> bool { panic!("a named owner is not asked about") };

        let err = confirm_claim(&identity, &keypair, Approval::Named(owner(OTHER)), never)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(OWNER), "{err}");
        assert!(err.to_string().contains("Nothing was agreed"), "{err}");
        assert_eq!(confirms_sent(&server).await, 0);

        let outcome = confirm_claim(&identity, &keypair, Approval::Named(owner(OWNER)), never)
            .await
            .unwrap();
        assert!(matches!(outcome, Outcome::Agreed(_)));
        assert_eq!(confirms_sent(&server).await, 1);
    }

    /// With nobody claiming the key there is nothing to show or agree to.
    #[spec("AAUTH-008")]
    #[tokio::test]
    async fn no_claim_is_reported_and_nothing_is_asked() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/agents/claim"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Delegation not found"))
            .mount(&server)
            .await;
        let identity =
            AgentAuthClient::with_config(AgentAuthConfig::new(server.uri()).with_max_retries(0))
                .unwrap();

        let err = confirm_claim(&identity, &AgentKeypair::generate(), Approval::Ask, |_| {
            panic!("there is no claim to ask about")
        })
        .await
        .unwrap_err();

        assert!(err.to_string().contains("No account has asked"), "{err}");
        assert_eq!(confirms_sent(&server).await, 0);
    }

    /// An agreement already given is reported, not asked for or sent again.
    #[spec("AAUTH-008")]
    #[tokio::test]
    async fn an_agreement_already_given_is_left_alone() {
        let keypair = AgentKeypair::generate();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/agents/claim"))
            .respond_with(ResponseTemplate::new(200).set_body_json(claim_json(
                &keypair,
                "suspended",
                true,
            )))
            .mount(&server)
            .await;
        let identity =
            AgentAuthClient::with_config(AgentAuthConfig::new(server.uri()).with_max_retries(0))
                .unwrap();

        let outcome = confirm_claim(&identity, &keypair, Approval::Ask, |_| {
            panic!("an agreed claim is not asked about")
        })
        .await
        .unwrap();

        assert!(matches!(outcome, Outcome::AlreadyAgreed(_)));
        let said = report(&outcome);
        assert!(said.contains("already agreed"), "{said}");
        assert!(said.contains("suspended"), "{said}");
        assert_eq!(confirms_sent(&server).await, 0);
    }

    /// Regression: an agent that had already agreed to its owner answered
    /// `--owner <another account>` with success, so a script naming the
    /// account it expects was told the agent acts for it.
    #[spec("AAUTH-008")]
    #[tokio::test]
    async fn a_named_owner_that_is_not_the_agreed_one_is_refused() {
        let keypair = AgentKeypair::generate();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/agents/claim"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(claim_json(&keypair, "eligible", true)),
            )
            .mount(&server)
            .await;
        let identity =
            AgentAuthClient::with_config(AgentAuthConfig::new(server.uri()).with_max_retries(0))
                .unwrap();

        let err = confirm_claim(&identity, &keypair, Approval::Named(owner(OTHER)), |_| {
            panic!("a named owner is never asked about")
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains(OWNER), "{err}");
        assert!(err.to_string().contains("Nothing was agreed"), "{err}");

        let outcome = confirm_claim(&identity, &keypair, Approval::Named(owner(OWNER)), |_| {
            panic!("a named owner is never asked about")
        })
        .await
        .unwrap();
        assert!(matches!(outcome, Outcome::AlreadyAgreed(_)));
        assert_eq!(confirms_sent(&server).await, 0);
    }

    /// Regression: text-direction and zero-width characters are not control
    /// characters, so a label could carry them and reorder its own line.
    #[spec("AAUTH-008")]
    #[test]
    fn labels_are_printed_without_characters_that_reorder_or_hide_text() {
        let keypair = AgentKeypair::generate();
        let mut body = claim_json(&keypair, "unassessed", false);
        body["owner_username"] = json!("alice\u{202e}ytitnedi na\u{2066}\u{200f}");
        body["name"] = json!("build\u{200b}\u{feff}\u{061c}agent");
        let claim: Claim = serde_json::from_value(body).unwrap();

        let shown = describe(&claim);

        assert!(!shown.chars().any(reorders_or_hides), "{shown:?}");
        assert!(
            shown.contains("alice\u{fffd}ytitnedi na\u{fffd}\u{fffd} (a label"),
            "{shown:?}"
        );
        assert!(
            shown.contains("build\u{fffd}\u{fffd}\u{fffd}agent"),
            "{shown:?}"
        );
    }

    /// Labels come from other accounts and are printed to a terminal.
    #[spec("AAUTH-008")]
    #[test]
    fn labels_are_printed_without_control_characters() {
        let keypair = AgentKeypair::generate();
        let mut body = claim_json(&keypair, "unassessed", false);
        body["owner_username"] = json!("alice\u{1b}[2J\rbob");
        body["name"] = json!("build\nOwner: someone-else");
        let claim: Claim = serde_json::from_value(body).unwrap();

        let shown = describe(&claim);

        assert!(
            !shown.chars().any(|c| c.is_control() && c != '\n'),
            "{shown:?}"
        );
        assert_eq!(shown.lines().count(), 6, "{shown}");
        assert!(shown.contains(&format!("Owner:        {OWNER}")), "{shown}");
    }
}

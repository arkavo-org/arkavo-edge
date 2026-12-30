use arkavo_protocol::agent_specialization::RoleContext;
use arkavo_protocol::auth::{AuthBackend, MultiAuthBackend};
use arkavo_protocol::error::{A2aError, Result};
use arkavo_protocol::mcp_registry::McpRegistry;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

/// Stash for the most recent SwarmKit role context this agent was specialized into.
///
/// Updated when an `agent.specialize` RPC succeeds; the agent's task
/// loop reads it to tag every tool outcome with `flight_id` +
/// `role_id` so the orchestrator's per-role DecisionTrace receives
/// correctly-attributed events.
///
/// `None` until specialization runs; cleared by future agent_idle (out of
/// scope for this slice).
#[derive(Debug, Default)]
pub struct RoleSpecializationStore {
    inner: RwLock<Option<RoleContext>>,
}

impl RoleSpecializationStore {
    pub async fn set(&self, ctx: RoleContext) {
        *self.inner.write().await = Some(ctx);
    }

    pub async fn get(&self) -> Option<RoleContext> {
        self.inner.read().await.clone()
    }

    pub async fn clear(&self) {
        *self.inner.write().await = None;
    }
}

/// Metadata about the current agent
#[derive(Debug, Clone, Default)]
pub struct AgentMetadata {
    pub name: String,
    pub purpose: String,
    pub model: String,
    pub mode: arkavo_protocol::agent_config::AgentMode,
    pub endpoint: String,
    pub api_keys: std::collections::HashMap<String, String>,
    /// DID:key identifier derived from the agent's device keypair.
    /// Shared across all protocols (A2A, gossip, metrics, UCP).
    pub did: Option<String>,
    /// ES256-signed delegation JWT binding human DID → agent DID.
    pub delegation_jwt: Option<String>,
    /// Entitlements granted via human delegation (from JWT scope claim).
    pub delegated_entitlements: Vec<String>,
    /// Bare MCP tool names this agent is granted by its SwarmKit role
    /// (from `persona.mcp_tools`). Empty for an unspecialized agent (no
    /// filtering applied). When non-empty, the agent loop filters its
    /// `ToolRegistry` to exactly this set — least-privilege (design D9).
    pub granted_tools: Vec<String>,
    /// Whether the agent may host image generation, from its kit role's
    /// `mcp_tools` grants (ASSET-010). Read once, when the asset service
    /// starts.
    pub image_generation: super::assets::Hosting,
    /// Whether this agent has been specialized into a SwarmKit role.
    /// Distinguishes "unspecialized" from "specialized with zero tool grants"
    /// so a zero-grant role yields zero tools, not the full registry.
    pub specialized: bool,
    /// How many times a role an orchestrator assigns has started or ended.
    /// The agent loop forgets its conversation and tool memory when this
    /// moves, so what one role saw does not reach the next.
    pub role_changes: u64,
    /// Authored per-MTok pricing table received in a specialization bundle.
    /// Applied to the agent's `Router` so its live spend-plane gate prices
    /// cloud arms from the manifest (the pricing home) instead of the built-in
    /// static estimate. Empty for an unspecialized agent → static fallback.
    pub manifest_pricing: Vec<arkavo_budget::provider_costs::PricingEntry>,
    /// Id of the kit role this process was started as. `None` for an agent
    /// started without a kit. A hot reload re-reads this role from the kit;
    /// a multi-role kit runs one process per role, and each of them watches
    /// the same file.
    pub role_id: Option<String>,
    /// Short description of what the agent does, from the kit role's
    /// `description`. This, never `purpose`, is what the agent card carries:
    /// the card is served to anyone who can reach the endpoint, and
    /// `purpose` is the text the model runs under.
    pub description: Option<String>,
}

/// Default location for a newly created kit file when the server starts
/// with no kit configured yet. Mirrors the historical default write
/// location of `.arkavo/AGENTS.md`.
pub(super) const DEFAULT_KIT_PATH: &str = ".arkavo/agent.swarmkit.yaml";

/// Resolve the server's SwarmKit kit file path using the same discovery
/// order the boot path uses (`arkavo_router::load_agent_config` →
/// `arkavo_swarmkit::load_discovered_kit`): `ARKAVO_SWARMKIT_PATH`, then
/// `.arkavo/*.swarmkit.yaml`, then cwd. Returns `None` when no kit exists
/// yet (fresh install), or discovery is ambiguous/unsupported (multiple
/// kits, AGENTS.md-only) — callers decide the missing-kit policy (`get`
/// errors, `update` creates at [`DEFAULT_KIT_PATH`]).
pub(super) fn resolve_kit_path() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    resolve_kit_path_in(&cwd)
}

/// [`resolve_kit_path`] with an explicit working directory, so callers
/// (tests included) don't depend on the process's current directory.
pub(super) fn resolve_kit_path_in(cwd: &Path) -> Option<PathBuf> {
    arkavo_swarmkit::discover_kit_path(cwd).ok()
}

/// Basename of a resolved kit path, used as the backup-file naming prefix
/// (`<kit_filename>.<timestamp>.backup`).
pub(super) fn kit_filename_of(kit_path: &Path) -> String {
    kit_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "kit".to_string())
}

/// Validate configuration content as a SwarmKit kit manifest.
pub(super) fn validate_kit_yaml(content: &str) -> std::result::Result<(), String> {
    arkavo_swarmkit::parse_yaml(content)
        .map(|_| ())
        .map_err(|e| format!("Kit parse error: {e}"))
}

/// Validate a manifest submitted through `agent.config.update`.
///
/// On top of [`validate_kit_yaml`], the manifest must carry a `kit.id`.
/// Parsing verifies a `kit.id` against the manifest's content but skips the
/// check when the id is empty, which is how a manifest is authored before
/// its id is computed. A manifest arriving over RPC is not being authored
/// here: without an id there is nothing tying it to the content its producer
/// signed off on, so it is refused.
pub(super) fn validate_kit_update(content: &str) -> std::result::Result<(), String> {
    let manifest =
        arkavo_swarmkit::parse_yaml(content).map_err(|e| format!("Kit parse error: {e}"))?;
    if manifest.kit.id.is_empty() {
        let expected = arkavo_swarmkit::kit_id_for(&manifest)
            .map_err(|e| format!("Kit id could not be computed: {e}"))?;
        return Err(format!(
            "kit.id is empty; an update must carry the id of its content ({expected})"
        ));
    }
    Ok(())
}

/// Reject a backup filename that could escape `.arkavo/backups` once joined
/// onto that directory: empty, containing a path separator, or containing
/// `..`. Backup filenames are always generated by `handle_config_update`
/// itself (`{kit_filename}.{timestamp}.backup`), so a legitimate filename
/// never needs any of these characters — an RPC-supplied `backup_filename`
/// that does is rejected before `handle_config_restore` ever joins it onto
/// the backup directory.
pub(super) fn is_safe_backup_filename(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && !name.contains("..")
}

/// Returns the kit's declared model as a display string when it does not
/// match the currently running model hint, `None` when they agree.
///
/// The kit expresses local edge models as family/size (e.g. `ministral`/`3B`)
/// while the router hint is a flat string (e.g. `"ministral-3b"`); the
/// mapping table between the two lives in the CLI's kit model_map, so
/// hot-reload cannot recompute the hint — it can only detect divergence (by
/// comparing the hint's name tokens) and warn that a restart is needed. A
/// role that names a router model id directly (`gpt-6-astra`) is compared by
/// the arm both names resolve to, since aliases and tier suffixes make its
/// tokens unreliable.
pub(super) fn pending_model_change(
    family: &str,
    size: Option<&str>,
    current_model: &str,
) -> Option<String> {
    let declared_id = size.map_or_else(|| family.to_string(), |s| format!("{family}-{s}"));
    // When the router knows both names its answer is final: the token match
    // below would call `grok 4.7` and `grok-4.7-xhigh` the same model.
    if let (Some(declared), Some(running)) = (
        arkavo_router::ModelChoice::from_name(&declared_id),
        arkavo_router::ModelChoice::from_name(current_model),
    ) {
        return (declared != running).then(|| match size {
            Some(size) => format!("{family} {size}"),
            None => family.to_string(),
        });
    }
    let current = current_model.to_lowercase();
    let family_lc = family.to_lowercase();
    // Tokens, not substrings: `3b` must not match inside `13b`, nor `llama`
    // inside `codellama`. `.` stays in-token so `qwen3.5` and `0.6b` survive.
    let tokens: Vec<&str> = current
        .split(['-', '_', '/', ':', ' '])
        .filter(|t| !t.is_empty())
        .collect();
    // A family token may carry a trailing generation number (`gemma4`,
    // `qwen3.5`) but not further letters (`gemmax` is another family).
    let family_matches = tokens.iter().any(|t| {
        t.strip_prefix(family_lc.as_str()).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|c| c.is_ascii_digit() || c == '.')
        })
    });
    let size_matches = size.is_none_or(|s| {
        let s = s.to_lowercase();
        tokens.iter().any(|t| *t == s)
    });
    if family_matches && size_matches {
        return None;
    }
    Some(match size {
        Some(size) => format!("{family} {size}"),
        None => family.to_string(),
    })
}

/// The role a reload applies to an agent started as `role_id`.
///
/// An agent started as a kit role keeps that role: if the kit no longer has
/// it the reload fails, because taking over another role's instructions
/// would change what the agent is without anyone asking for it. An agent
/// started without a kit has no role to keep and gets the kit's first role,
/// the one a restart would run.
fn reload_role<'a>(
    runtime_config: &'a arkavo_swarmkit::AgentRuntimeConfig,
    role_id: Option<&str>,
) -> Result<Option<&'a arkavo_swarmkit::RoleRuntimeView>> {
    let Some(role_id) = role_id else {
        return Ok(runtime_config.primary_role());
    };
    runtime_config
        .roles
        .iter()
        .find(|role| role.role_id == role_id)
        .map(Some)
        .ok_or_else(|| {
            A2aError::Configuration(format!(
                "Kit has no role {role_id:?}, the role this agent is running; \
                 restart the agent to run another role"
            ))
        })
}

/// System-style purpose string for `role`: the kit objective followed by the
/// role's skill instructions.
fn purpose_for_role(
    objective_goal: &str,
    role: Option<&arkavo_swarmkit::RoleRuntimeView>,
) -> String {
    let mut parts = vec![objective_goal];
    if let Some(role) = role
        && !role.skill_instructions.is_empty()
    {
        parts.push(&role.skill_instructions);
    }
    parts.join("\n\n")
}

/// Update [`AgentMetadata`] from the kit role this agent runs, then handle
/// the kit-level MCP server list the same way the legacy AGENTS.md reload
/// did (clear stale connections, log servers needing a restart).
///
/// Shared by the `agent.config.update` RPC path and the kit file watcher —
/// both hot-reload the same file, just from different triggers. Does not
/// touch the filesystem: callers supply already-read file content.
pub(super) async fn apply_kit_reload(
    content: &str,
    agent_metadata: &Arc<RwLock<AgentMetadata>>,
    mcp_registry: &McpRegistry,
) -> Result<()> {
    if content.trim().is_empty() {
        return Err(A2aError::Configuration("Kit file is empty".to_string()));
    }

    let manifest = arkavo_swarmkit::parse_yaml(content)
        .map_err(|e| A2aError::Configuration(format!("Failed to parse kit: {e}")))?;
    let runtime_config = arkavo_swarmkit::agent_runtime_config_from_manifest(&manifest);

    if runtime_config.objective_goal.trim().is_empty() {
        return Err(A2aError::Configuration(
            "Kit objective.goal cannot be empty".to_string(),
        ));
    }

    {
        let mut metadata = agent_metadata.write().await;
        let role = reload_role(&runtime_config, metadata.role_id.as_deref())?;
        metadata.purpose = purpose_for_role(&runtime_config.objective_goal, role);
        if let Some(role) = role {
            metadata.description.clone_from(&role.description);
        }
        // The endpoint is left alone: a reload does not move the listener,
        // so the address the server bound is still the one to advertise,
        // whatever `runtime.listen` says now.
        if let Some(listen) = &runtime_config.runtime.listen {
            info!("  Kit listen address '{listen}' takes effect on restart");
        }

        info!("Updated agent metadata for '{}'", metadata.name);
        info!("  Purpose: {}", metadata.purpose);
        info!("  Endpoint: {}", metadata.endpoint);

        // The kit's declared model cannot be hot-applied (the family/size →
        // router-hint mapping lives in the CLI's model_map, and adapter
        // recreation is not implemented); surface divergence instead of
        // silently freezing the running model.
        if let Some(role) = role
            && let Some(family) = &role.model_family
            && let Some(declared) =
                pending_model_change(family, role.model_size.as_deref(), &metadata.model)
        {
            warn!(
                "Kit declares model '{}' but agent is running '{}'; model changes take effect on restart",
                declared, metadata.model
            );
        }
    }

    if !runtime_config.runtime.mcp_servers.is_empty() {
        info!("MCP server configuration changed, clearing existing connections");
        mcp_registry.clear_connections().await;

        for mcp_server in &runtime_config.runtime.mcp_servers {
            info!("MCP server '{}' needs restart:", mcp_server.name);
            if let Some(cmd) = &mcp_server.command {
                info!("  Command: {} {:?}", cmd, mcp_server.args);
            } else if let Some(url) = &mcp_server.url {
                info!("  URL: {}", url);
            }
        }

        warn!("MCP servers cleared. Manual restart required for full MCP reload");
    }

    info!("Kit hot-reload completed successfully");
    Ok(())
}

/// Reload configuration from the kit file watcher.
pub(super) async fn reload_configuration_for_watcher(
    content: &str,
    agent_metadata: Arc<RwLock<AgentMetadata>>,
    mcp_registry: Arc<McpRegistry>,
) -> Result<()> {
    apply_kit_reload(content, &agent_metadata, &mcp_registry).await
}

/// Build delegation-JWT verification config from the environment.
///
/// - `ARKAVO_DELEGATION_PUBLIC_KEY_PEM`: trusted authnz-rs ES256 public key,
///   either inline PEM (literal `\n` sequences are expanded) or a path to a
///   PEM file.
/// - `ARKAVO_ALLOW_UNVERIFIED_DELEGATION=1|true`: INSECURE escape hatch that
///   accepts delegation JWT claims without signature verification. Dev/test
///   only — any forged token can grant entitlements. Never set in production.
///
/// With neither set the registration service fails closed: delegation
/// entitlements are never granted.
///
/// Returns an error when the env var names a key file that cannot be read —
/// a configured-but-unreadable key must fail startup, not silently run with
/// no trusted key (which hides the operator's misconfiguration).
pub(super) fn delegation_config_from_env()
-> arkavo_protocol::Result<arkavo_protocol::DelegationConfig> {
    let mut config = arkavo_protocol::DelegationConfig::default();

    if let Ok(raw) = std::env::var("ARKAVO_DELEGATION_PUBLIC_KEY_PEM") {
        let pem = if raw.contains("-----BEGIN") {
            raw.replace("\\n", "\n")
        } else {
            std::fs::read_to_string(&raw).map_err(|e| {
                arkavo_protocol::A2aError::Configuration(format!(
                    "Failed to read delegation public key from '{raw}': {e}"
                ))
            })?
        };
        config.trusted_public_keys_pem.push(pem);
    }

    let allow_unverified = std::env::var("ARKAVO_ALLOW_UNVERIFIED_DELEGATION")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if allow_unverified {
        warn!(
            "INSECURE: ARKAVO_ALLOW_UNVERIFIED_DELEGATION is set; delegation JWTs are \
             accepted without signature verification"
        );
        config.allow_unverified = true;
    }

    Ok(config)
}

/// Backend that verifies the bearer token a client presents to `chat_open`.
///
/// No identity issuer key is configured for session tokens, so the backend
/// trusts no issuer and rejects every token. Verifying against a shared secret
/// compiled into the binary would let anyone who reads the source mint a
/// session under any identity.
pub(super) fn session_auth_backend() -> Arc<dyn AuthBackend> {
    Arc::new(MultiAuthBackend::new())
}

/// Clean up old configuration backups for the given kit filename.
pub(super) async fn cleanup_old_backups(
    backup_dir: &std::path::Path,
    keep_count: usize,
    kit_filename: &str,
) {
    if let Ok(mut entries) = tokio::fs::read_dir(backup_dir).await {
        let mut backups = Vec::new();
        let prefix = format!("{kit_filename}.");

        while let Ok(Some(entry)) = entries.next_entry().await {
            if let Ok(metadata) = entry.metadata().await
                && metadata.is_file()
            {
                let filename = entry.file_name().to_string_lossy().to_string();
                if filename.starts_with(&prefix) && filename.ends_with(".backup") {
                    backups.push((entry.path(), metadata.modified().ok()));
                }
            }
        }

        // Sort by modification time, newest first
        backups.sort_by_key(|b| std::cmp::Reverse(b.1));

        // Remove old backups
        for (path, _) in backups.iter().skip(keep_count) {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use arkavo_protocol::auth::JwtClaims;
    use jsonwebtoken::{EncodingKey, Header, encode};

    const MINIMAL_KIT_YAML: &str = r#"
spec_version: "1.0.0"
kit:
  id: ""
  name: "hello"
  version: "0.1.0"
  authors:
    - did: "did:web:example.com"
  created: "2026-04-29T00:00:00Z"
  expires: "2026-05-29T00:00:00Z"
  nonce: "thz1Cz8aWOUURbyQQfvA0Q"
objective:
  goal: "say hello"
roles:
  - id: agent
    role_type: operator
    agent_provisioning: {}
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
"#;

    #[test]
    fn validate_kit_yaml_accepts_valid_kit() {
        assert!(validate_kit_yaml(MINIMAL_KIT_YAML).is_ok());
    }

    #[test]
    fn validate_kit_yaml_rejects_invalid_yaml() {
        let err = validate_kit_yaml("not: valid: yaml: at: all:").unwrap_err();
        assert!(err.contains("Kit parse error"));
    }

    #[test]
    fn is_safe_backup_filename_accepts_generated_shape() {
        assert!(is_safe_backup_filename(
            "agent.swarmkit.yaml.2026-04-29-120000.backup"
        ));
    }

    #[test]
    fn is_safe_backup_filename_rejects_traversal_and_empty() {
        for bad in [
            "../../etc/hostname",
            "..\\..\\etc\\hostname",
            "../escaped.backup",
            "",
        ] {
            assert!(!is_safe_backup_filename(bad), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn resolve_kit_path_in_finds_single_kit_in_arkavo_dir() {
        let dir = tempfile::tempdir().unwrap();
        let arkavo_dir = dir.path().join(".arkavo");
        std::fs::create_dir_all(&arkavo_dir).unwrap();
        std::fs::write(arkavo_dir.join("agent.swarmkit.yaml"), MINIMAL_KIT_YAML).unwrap();

        let path = resolve_kit_path_in(dir.path()).expect("kit should be discovered");
        assert!(path.ends_with("agent.swarmkit.yaml"));
    }

    #[test]
    fn resolve_kit_path_in_returns_none_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve_kit_path_in(dir.path()).is_none());
    }

    #[tokio::test]
    async fn apply_kit_reload_updates_purpose_from_kit() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata {
            name: "agent".to_string(),
            ..Default::default()
        }));
        let mcp_registry = McpRegistry::new();

        apply_kit_reload(MINIMAL_KIT_YAML, &agent_metadata, &mcp_registry)
            .await
            .expect("valid kit should reload");

        let metadata = agent_metadata.read().await;
        assert_eq!(metadata.purpose, "say hello");
    }

    /// MINIMAL_KIT_YAML with two roles that carry their own instructions
    /// and models.
    fn two_role_kit_yaml() -> String {
        let roles = r#"roles:
  - id: planner
    role_type: operator
    agent_provisioning:
      model:
        family: "ministral"
        size: "8B"
    skills:
      - id: "skill:identity"
        version: "0.1.0"
        source: inline
        payload:
          name: identity
          description: "System identity"
          instructions: "You are the planner role."
          resources: []
    mcp_tools: []
    handoffs: []
  - id: worker
    role_type: operator
    agent_provisioning:
      model:
        family: "ministral"
        size: "3B"
    skills:
      - id: "skill:identity"
        version: "0.1.0"
        source: inline
        payload:
          name: identity
          description: "System identity"
          instructions: "You are the worker role."
          resources: []
    mcp_tools: []
    handoffs: []
"#;
        let single_role = r#"roles:
  - id: agent
    role_type: operator
    agent_provisioning: {}
    skills: []
    mcp_tools: []
    handoffs: []
"#;
        assert!(MINIMAL_KIT_YAML.contains(single_role));
        MINIMAL_KIT_YAML.replacen(single_role, roles, 1)
    }

    /// Regression: a reload always applied the kit's first role, so every
    /// process of a multi-role kit took on the first role's instructions
    /// the first time the kit file changed.
    #[tokio::test]
    async fn apply_kit_reload_keeps_the_role_the_agent_was_started_as() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata {
            name: "worker".to_string(),
            role_id: Some("worker".to_string()),
            purpose: "You are the worker role.".to_string(),
            ..Default::default()
        }));
        let mcp_registry = McpRegistry::new();

        apply_kit_reload(&two_role_kit_yaml(), &agent_metadata, &mcp_registry)
            .await
            .expect("valid kit should reload");

        let metadata = agent_metadata.read().await;
        assert_eq!(metadata.purpose, "say hello\n\nYou are the worker role.");
        assert!(!metadata.purpose.contains("planner"));
    }

    /// Regression: a reload replaced the advertised endpoint with the kit's
    /// `runtime.listen`, an address the running server never bound.
    #[tokio::test]
    async fn apply_kit_reload_keeps_the_bound_endpoint() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata {
            name: "agent".to_string(),
            role_id: Some("agent".to_string()),
            endpoint: "http://127.0.0.1:8431".to_string(),
            ..Default::default()
        }));
        let mcp_registry = McpRegistry::new();
        let kit =
            MINIMAL_KIT_YAML.replacen("kit:", "runtime:\n  listen: \"0.0.0.0:9000\"\nkit:", 1);

        apply_kit_reload(&kit, &agent_metadata, &mcp_registry)
            .await
            .expect("valid kit should reload");

        assert_eq!(
            agent_metadata.read().await.endpoint,
            "http://127.0.0.1:8431"
        );
    }

    /// The published description follows the kit like the purpose does, and
    /// never takes the instructions' place.
    #[tokio::test]
    async fn apply_kit_reload_updates_the_description_from_the_running_role() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata {
            name: "worker".to_string(),
            role_id: Some("worker".to_string()),
            description: Some("Old description".to_string()),
            ..Default::default()
        }));
        let mcp_registry = McpRegistry::new();
        let kit = two_role_kit_yaml().replacen(
            "  - id: worker\n    role_type: operator\n",
            "  - id: worker\n    role_type: operator\n    description: \"Does the work\"\n",
            1,
        );
        assert!(kit.contains("Does the work"));

        apply_kit_reload(&kit, &agent_metadata, &mcp_registry)
            .await
            .expect("valid kit should reload");

        let metadata = agent_metadata.read().await;
        assert_eq!(metadata.description.as_deref(), Some("Does the work"));
        assert!(metadata.purpose.contains("You are the worker role."));
    }

    #[tokio::test]
    async fn apply_kit_reload_fails_when_the_running_role_left_the_kit() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata {
            name: "reviewer".to_string(),
            role_id: Some("reviewer".to_string()),
            purpose: "You are the reviewer role.".to_string(),
            ..Default::default()
        }));
        let mcp_registry = McpRegistry::new();

        let err = apply_kit_reload(&two_role_kit_yaml(), &agent_metadata, &mcp_registry)
            .await
            .expect_err("a reload must not move the agent to another role");

        assert!(err.to_string().contains("reviewer"), "{err}");
        let metadata = agent_metadata.read().await;
        assert_eq!(metadata.purpose, "You are the reviewer role.");
    }

    #[tokio::test]
    async fn apply_kit_reload_gives_an_agent_started_without_a_kit_the_first_role() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata {
            name: "host-folder".to_string(),
            role_id: None,
            ..Default::default()
        }));
        let mcp_registry = McpRegistry::new();

        apply_kit_reload(&two_role_kit_yaml(), &agent_metadata, &mcp_registry)
            .await
            .expect("valid kit should reload");

        let metadata = agent_metadata.read().await;
        assert_eq!(metadata.purpose, "say hello\n\nYou are the planner role.");
    }

    #[tokio::test]
    async fn apply_kit_reload_rejects_empty_content() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata::default()));
        let mcp_registry = McpRegistry::new();

        let err = apply_kit_reload("   ", &agent_metadata, &mcp_registry)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    /// MINIMAL_KIT_YAML with the primary role declaring a model.
    const KIT_YAML_WITH_MODEL: &str = r#"
spec_version: "1.0.0"
kit:
  id: ""
  name: "hello"
  version: "0.1.0"
  authors:
    - did: "did:web:example.com"
  created: "2026-04-29T00:00:00Z"
  expires: "2026-05-29T00:00:00Z"
  nonce: "thz1Cz8aWOUURbyQQfvA0Q"
objective:
  goal: "say hello"
roles:
  - id: agent
    role_type: operator
    agent_provisioning:
      model:
        family: "ministral"
        size: "8B"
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
"#;

    #[test]
    fn pending_model_change_none_when_hint_matches_kit_model() {
        assert_eq!(
            pending_model_change("ministral", Some("3B"), "ministral-3b"),
            None
        );
        assert_eq!(
            pending_model_change("gemma", Some("E2B"), "gemma4-e2b"),
            None
        );
        assert_eq!(pending_model_change("qwen", None, "qwen3.5-9b"), None);
        assert_eq!(
            pending_model_change("qwen", Some("0.6B"), "qwen3-0.6b"),
            None
        );
        assert_eq!(
            pending_model_change("ministral", Some("13B"), "ministral-13b"),
            None
        );
    }

    #[test]
    fn pending_model_change_none_when_kit_names_the_running_cloud_model() {
        assert_eq!(
            pending_model_change("gpt-6-astra", None, "gpt-6-astra"),
            None
        );
        assert_eq!(pending_model_change("grok", Some("4.7"), "grok-4.7"), None);
        assert_eq!(
            pending_model_change("gpt-6-astra", None, "ministral-3b"),
            Some("gpt-6-astra".to_string())
        );
    }

    #[test]
    fn pending_model_change_flags_a_different_variant_the_router_distinguishes() {
        // Regression: both names resolved to different models, then the token
        // fallback saw `grok` and `4.7` inside `grok-4.7-xhigh` and matched.
        assert_eq!(
            pending_model_change("grok", Some("4.7"), "grok-4.7-xhigh"),
            Some("grok 4.7".to_string())
        );
    }

    #[test]
    fn pending_model_change_does_not_match_size_or_family_substrings() {
        // Regression: substring matching treated `3b` as present in `13b`.
        assert_eq!(
            pending_model_change("ministral", Some("3B"), "ministral-13b"),
            Some("ministral 3B".to_string())
        );
        assert_eq!(
            pending_model_change("llama", None, "codellama-7b"),
            Some("llama".to_string())
        );
        assert_eq!(
            pending_model_change("gemma", None, "gemmax-2b"),
            Some("gemma".to_string())
        );
    }

    #[test]
    fn pending_model_change_matches_case_insensitively_and_keeps_kit_spelling() {
        assert_eq!(
            pending_model_change("Ministral", Some("3B"), "MINISTRAL-3B"),
            None
        );
        assert_eq!(
            pending_model_change("Ministral", Some("8B"), "ministral-3b"),
            Some("Ministral 8B".to_string())
        );
    }

    #[test]
    fn pending_model_change_flags_divergent_kit_model() {
        assert_eq!(
            pending_model_change("ministral", Some("8B"), "ministral-3b"),
            Some("ministral 8B".to_string())
        );
        assert_eq!(
            pending_model_change("gemma", Some("12B"), "ministral-3b"),
            Some("gemma 12B".to_string())
        );
        // Empty running hint (router decides) still diverges from an
        // explicit kit declaration.
        assert_eq!(
            pending_model_change("ministral", Some("3B"), ""),
            Some("ministral 3B".to_string())
        );
    }

    #[tokio::test]
    async fn apply_kit_reload_leaves_model_unchanged_on_kit_model_change() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata {
            name: "agent".to_string(),
            model: "ministral-3b".to_string(),
            ..Default::default()
        }));
        let mcp_registry = McpRegistry::new();

        // Kit declares ministral 8B — divergent from the running 3B hint.
        apply_kit_reload(KIT_YAML_WITH_MODEL, &agent_metadata, &mcp_registry)
            .await
            .expect("valid kit should reload");

        let metadata = agent_metadata.read().await;
        assert_eq!(
            metadata.model, "ministral-3b",
            "hot-reload must not rewrite the running model hint"
        );
        // The divergence is flagged (via warn!) using this helper — assert
        // the same inputs the reload path passes it produce a flag.
        assert!(pending_model_change("ministral", Some("8B"), &metadata.model).is_some());
    }

    #[tokio::test]
    async fn apply_kit_reload_rejects_invalid_yaml() {
        let agent_metadata = Arc::new(RwLock::new(AgentMetadata::default()));
        let mcp_registry = McpRegistry::new();

        let err = apply_kit_reload("not: valid: yaml: at: all:", &agent_metadata, &mcp_registry)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to parse kit"));
    }

    fn hs256_token(secret: &str) -> String {
        let now = chrono::Utc::now().timestamp();
        let claims = JwtClaims {
            sub: "attacker-chosen-identity".to_string(),
            exp: Some(now + 3600),
            iat: Some(now),
            scopes: Some(vec!["admin".to_string()]),
            additional: serde_json::Map::new(),
        };
        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("HS256 encoding of plain claims cannot fail")
    }

    /// Regression for #708: the server verified session tokens with the
    /// literal secret `change-me-in-production`, so anyone could forge one.
    #[tokio::test]
    async fn session_backend_rejects_token_signed_with_former_hardcoded_secret() {
        let forged = hs256_token("change-me-in-production");
        let result = session_auth_backend().validate_token(&forged).await;
        assert!(
            result.is_err(),
            "a token signed with a secret published in source must never authenticate"
        );
    }

    #[tokio::test]
    async fn session_backend_rejects_tokens_when_no_issuer_is_configured() {
        let backend = session_auth_backend();
        for token in [hs256_token(""), hs256_token("any-secret"), String::new()] {
            assert!(backend.validate_token(&token).await.is_err());
        }
    }
}

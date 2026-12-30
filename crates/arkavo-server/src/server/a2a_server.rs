use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

use arkavo_events::{Event, EventPayload, EventWriter, EventWriterConfig};
use arkavo_hrm::{Conductor, store::InMemoryTaskStore};
use arkavo_llm::LlmClientAdapter;
#[cfg(feature = "llama-cpp")]
use arkavo_llm::ModelRegistry;
use jsonrpsee::server::middleware::http::ProxyGetRequestLayer;
use jsonrpsee::server::{ServerBuilder, ServerHandle};

// SECURITY FIX (CRI-001): NoOpAuthBackend removed
// Use JwtAuthBackend or MultiAuthBackend for production
#[cfg(any(feature = "kas", feature = "iroh"))]
use arkavo_device_identity::subordinate_key::SubordinateKey;
use arkavo_device_identity::subordinate_key::Voucher;
use arkavo_device_identity::workload_key::WorkloadKey;
use arkavo_protocol::chat_session;
use arkavo_protocol::config::{BufferConfig, ServerConfig};
use arkavo_protocol::error::{A2aError, Result};
use arkavo_protocol::mcp_registry::McpRegistry;
use arkavo_protocol::metrics::MetricsCollector;
use arkavo_protocol::rate_limit::RateLimiter;
use arkavo_tasks::task_executor::{TaskExecutor, TaskExecutorConfig};
use arkavo_tasks::task_store::{SqliteTaskStore, TaskStore};

use super::bind_addr::{bind_socket_addr, endpoint_url};
use super::config_helpers::{AgentMetadata, reload_configuration_for_watcher};
use super::learning_bus::LearningBus;
use super::startup::{AgentPlan, run_startup_planning_phase};
use super::tool_memory::ToolMemory;
use super::{A2aRpcImpl, A2aRpcServer};

#[cfg(feature = "kas")]
use arkavo_tdf::KasA2aHandler;

pub struct A2aServer {
    config: ServerConfig,
    buffer_config: BufferConfig,
    mcp_registry: Arc<McpRegistry>,
    agent_metadata: Arc<tokio::sync::RwLock<AgentMetadata>>,
    /// SwarmKit role assignment slot, populated when an `agent.specialize`
    /// RPC succeeds.
    role_specialization: Arc<crate::server::config_helpers::RoleSpecializationStore>,
    /// Bundle decryptor used by `agent.specialize`. Set to a real
    /// KAS-backed implementation by the binary that constructs the
    /// server; defaults to a stub that always rejects so a misconfigured
    /// agent never accidentally accepts a bundle.
    bundle_decryptor: Arc<dyn crate::server::handlers::specialization::BundleDecryptor>,
    llm_adapter: Arc<tokio::sync::RwLock<Option<Arc<LlmClientAdapter>>>>,
    /// Model registry for multi-model inference support
    #[cfg(feature = "llama-cpp")]
    model_registry: Arc<tokio::sync::RwLock<Option<Arc<ModelRegistry>>>>,
    router: Arc<tokio::sync::RwLock<Option<Arc<arkavo_router::Router>>>>,
    tool_registry: Arc<tokio::sync::RwLock<Option<Arc<arkavo_mcp_tools::ToolRegistry>>>>,
    event_writer: Arc<tokio::sync::RwLock<Option<Arc<EventWriter>>>>,
    session_id: String,
    event_sequence: Arc<tokio::sync::RwLock<u64>>,
    file_watcher_handle: Arc<tokio::sync::RwLock<Option<tokio::task::JoinHandle<()>>>>,
    #[allow(dead_code)]
    #[allow(clippy::type_complexity)]
    mcp_reload_callback: Arc<tokio::sync::RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>,
    conductor: Arc<tokio::sync::RwLock<Arc<Conductor<InMemoryTaskStore>>>>,
    agent_plan: Arc<tokio::sync::RwLock<AgentPlan>>,
    planning_completed: Arc<std::sync::atomic::AtomicBool>,
    agent_memory: Arc<tokio::sync::RwLock<ToolMemory>>,
    /// Learning bus for gossip-based learning propagation
    learning_bus: Arc<tokio::sync::RwLock<Option<Arc<LearningBus>>>>,
    /// The agent's account key (#766), which signs its card
    workload_key: Arc<tokio::sync::RwLock<Option<Arc<WorkloadKey>>>>,
    /// Sign the statements the card carries for the agent's other keys
    key_vouchers: Arc<tokio::sync::RwLock<Vec<Arc<Voucher>>>>,
    /// The KAS key the agent keeps across restarts (TDFS-016)
    #[cfg(feature = "kas")]
    kas_key: Arc<tokio::sync::RwLock<Option<Arc<SubordinateKey>>>>,
    /// The iroh endpoint key the agent keeps across restarts (IROH-013)
    #[cfg(feature = "iroh")]
    iroh_key: Arc<tokio::sync::RwLock<Option<Arc<SubordinateKey>>>>,
    /// Budget manager loaded from SwarmKit config
    budget_manager: Arc<tokio::sync::RwLock<Option<Arc<arkavo_budget::BudgetManager>>>>,
    /// Cached SwarmKit agent config to avoid repeated discovery reads
    agent_config: Arc<tokio::sync::RwLock<arkavo_router::AgentConfig>>,
    /// Federated memory service for ABAC-scoped cross-agent retrieval
    federated_memory: Arc<tokio::sync::RwLock<Option<Arc<arkavo_memory::FederatedMemoryService>>>>,
    /// Agent cycle counter shared with the RPC impl for learning/status
    orchestrator_tick: Arc<std::sync::atomic::AtomicU64>,
    /// Per-agent compute budget (specialists check before each cycle)
    compute_budget: arkavo_budget::SharedComputeBudget,
    /// Total system RAM detected at startup (bytes)
    total_ram_bytes: u64,
    /// Mesh state for A2A peer delegation (shared between orchestrator and RPC)
    mesh_state: Arc<arkavo_mcp_mesh::MeshToolsState>,
    /// Event sender for injecting A2A messages into the agent loop
    agent_event_tx:
        Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<super::agent_event::AgentEvent>>>>,
    /// Guard: true while the orchestrator cycle is running inference.
    /// Notification handler skips conductor calls when active to avoid GPU contention.
    inference_active: Arc<std::sync::atomic::AtomicBool>,
    /// Published snapshot of the agent's ConversationWindow for @context introspection
    context_snapshot: Arc<tokio::sync::RwLock<Option<serde_json::Value>>>,
    /// Shared Iroh P2P node for TDF blob transport (one per agent)
    #[cfg(feature = "iroh")]
    iroh_node: Arc<tokio::sync::RwLock<Option<Arc<arkavo_tdf_iroh::IrohNode>>>>,
    /// Image generation and delivery, set up once the data plane is up
    assets: Arc<tokio::sync::RwLock<Option<Arc<super::assets::AssetService>>>>,
    /// How this agent takes roles from an orchestrator, taken at start
    specialist_config: std::sync::Mutex<Option<super::swarmkit::SpecialistConfig>>,
}

impl A2aServer {
    pub fn new(config: ServerConfig) -> Self {
        Self::with_buffer_config(config, BufferConfig::default())
    }

    pub fn with_buffer_config(config: ServerConfig, buffer_config: BufferConfig) -> Self {
        Self {
            config,
            buffer_config,
            mcp_registry: Arc::new(McpRegistry::new()),
            agent_metadata: Arc::new(tokio::sync::RwLock::new(AgentMetadata::default())),
            role_specialization: Arc::new(
                crate::server::config_helpers::RoleSpecializationStore::default(),
            ),
            bundle_decryptor: Arc::new(
                crate::server::handlers::specialization::UnconfiguredBundleDecryptor,
            ),
            llm_adapter: Arc::new(tokio::sync::RwLock::new(None)),
            #[cfg(feature = "llama-cpp")]
            model_registry: Arc::new(tokio::sync::RwLock::new(None)),
            router: Arc::new(tokio::sync::RwLock::new(None)),
            tool_registry: Arc::new(tokio::sync::RwLock::new(None)),
            event_writer: Arc::new(tokio::sync::RwLock::new(None)),
            session_id: uuid::Uuid::new_v4().to_string(),
            event_sequence: Arc::new(tokio::sync::RwLock::new(0)),
            file_watcher_handle: Arc::new(tokio::sync::RwLock::new(None)),
            mcp_reload_callback: Arc::new(tokio::sync::RwLock::new(None)),
            conductor: Arc::new(tokio::sync::RwLock::new(Arc::new(Conductor::new(
                InMemoryTaskStore::new(),
            )))),
            agent_plan: Arc::new(tokio::sync::RwLock::new(AgentPlan::default())),
            planning_completed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            agent_memory: Arc::new(tokio::sync::RwLock::new(ToolMemory::new(10))),
            learning_bus: Arc::new(tokio::sync::RwLock::new(None)),
            workload_key: Arc::new(tokio::sync::RwLock::new(None)),
            key_vouchers: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            #[cfg(feature = "kas")]
            kas_key: Arc::new(tokio::sync::RwLock::new(None)),
            #[cfg(feature = "iroh")]
            iroh_key: Arc::new(tokio::sync::RwLock::new(None)),
            budget_manager: Arc::new(tokio::sync::RwLock::new(None)),
            agent_config: Arc::new(tokio::sync::RwLock::new(
                arkavo_router::load_agent_config().unwrap_or_default(),
            )),
            federated_memory: Arc::new(tokio::sync::RwLock::new(None)),
            orchestrator_tick: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            compute_budget: arkavo_budget::new_shared_compute_budget(),
            total_ram_bytes: {
                let mut sys = sysinfo::System::new();
                sys.refresh_memory();
                sys.total_memory()
            },
            mesh_state: Arc::new(arkavo_mcp_mesh::MeshToolsState::new()),
            agent_event_tx: Arc::new(tokio::sync::Mutex::new(None)),
            inference_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            context_snapshot: Arc::new(tokio::sync::RwLock::new(None)),
            #[cfg(feature = "iroh")]
            iroh_node: Arc::new(tokio::sync::RwLock::new(None)),
            assets: Arc::new(tokio::sync::RwLock::new(None)),
            specialist_config: std::sync::Mutex::new(None),
        }
    }

    /// Inject a SwarmKit specialization-bundle decryptor. Production
    /// binaries call this with a KAS-backed `OpenTdfService` wrapper;
    /// the default is a stub that rejects all bundles. Callable before
    /// the RPC server starts and during construction.
    pub fn set_bundle_decryptor(
        &mut self,
        decryptor: Arc<dyn crate::server::handlers::specialization::BundleDecryptor>,
    ) {
        self.bundle_decryptor = decryptor;
    }

    /// Read the current SwarmKit role assignment, if any. The agent
    /// loop consults this on every cycle so tool outcomes are tagged
    /// for the right per-role DecisionTrace on the orchestrator's
    /// flight.
    pub fn role_specialization(
        &self,
    ) -> &Arc<crate::server::config_helpers::RoleSpecializationStore> {
        &self.role_specialization
    }

    /// Set the key the agent's identity is, so its card goes out signed
    pub async fn set_workload_key(&self, key: Arc<WorkloadKey>) {
        *self.workload_key.write().await = Some(key);
    }

    /// Set the vouchers whose statements the card carries, one for each key
    /// the agent uses besides its workload key
    pub async fn set_key_vouchers(&self, vouchers: Vec<Arc<Voucher>>) {
        *self.key_vouchers.write().await = vouchers;
    }

    /// Set the KAS key the agent keeps, so TDFs wrapped to it still open
    /// after a restart
    #[cfg(feature = "kas")]
    pub async fn set_kas_key(&self, key: Arc<SubordinateKey>) {
        *self.kas_key.write().await = Some(key);
    }

    /// Set the iroh endpoint key the agent keeps, so its endpoint id
    /// survives a restart
    #[cfg(feature = "iroh")]
    pub async fn set_iroh_key(&self, key: Arc<SubordinateKey>) {
        *self.iroh_key.write().await = Some(key);
    }

    /// The public key the agent gives for TDF, base64 SEC1: the one its KAS
    /// rewraps with, kept across restarts. None until a KAS key is set.
    pub async fn tdf_public_key(&self) -> Option<String> {
        #[cfg(feature = "kas")]
        return self
            .kas_key
            .read()
            .await
            .as_deref()
            .and_then(super::handlers::kas::tdf_public_key);
        #[cfg(not(feature = "kas"))]
        None
    }

    pub fn mcp_registry(&self) -> Arc<McpRegistry> {
        self.mcp_registry.clone()
    }

    /// Get the shared Iroh P2P node (if started).
    #[cfg(feature = "iroh")]
    pub async fn iroh_node(&self) -> Option<Arc<arkavo_tdf_iroh::IrohNode>> {
        self.iroh_node.read().await.clone()
    }

    /// Set the learning bus for gossip-based learning
    pub async fn set_learning_bus(&self, bus: Arc<LearningBus>) {
        *self.learning_bus.write().await = Some(bus);
    }

    /// Get the learning bus reference
    pub async fn learning_bus(&self) -> Option<Arc<LearningBus>> {
        self.learning_bus.read().await.clone()
    }

    /// Initialize the model registry for multi-model support
    #[cfg(feature = "llama-cpp")]
    pub async fn initialize_model_registry(&self) -> Arc<ModelRegistry> {
        let registry = Arc::new(ModelRegistry::new());
        *self.model_registry.write().await = Some(registry.clone());
        info!("Model registry initialized for multi-model support");
        registry
    }

    /// Get the model registry if initialized
    #[cfg(feature = "llama-cpp")]
    pub async fn model_registry(&self) -> Option<Arc<ModelRegistry>> {
        self.model_registry.read().await.clone()
    }

    /// Load a model into the registry
    #[cfg(feature = "llama-cpp")]
    pub async fn load_model(&self, name: &str, path: &str) -> Result<()> {
        let registry = self.model_registry.read().await.clone();
        let registry = registry
            .ok_or_else(|| A2aError::Configuration("Model registry not initialized".to_string()))?;

        registry
            .load(name, path)
            .map_err(|e| A2aError::Configuration(format!("Failed to load model: {e}")))?;

        info!("Model '{}' loaded from '{}' into registry", name, path);
        Ok(())
    }

    /// Unload a model from the registry
    #[cfg(feature = "llama-cpp")]
    pub async fn unload_model(&self, name: &str) -> bool {
        let registry = self.model_registry.read().await.clone();
        if let Some(registry) = registry {
            let removed = registry.unload_model(name);
            if removed {
                info!("Model '{}' unloaded from registry", name);
            }
            removed
        } else {
            false
        }
    }

    /// Get list of loaded models
    #[cfg(feature = "llama-cpp")]
    pub async fn list_loaded_models(&self) -> Vec<String> {
        let registry = self.model_registry.read().await.clone();
        registry.map(|r| r.model_names()).unwrap_or_default()
    }

    /// URL of the configured bind address. An address that does not parse
    /// keeps its configured spelling: it is only ever displayed, because
    /// `start_with_port` refuses to bind it.
    fn configured_endpoint(&self) -> String {
        bind_socket_addr(&self.config.bind_address, self.config.port).map_or_else(
            |_| format!("http://{}:{}", self.config.bind_address, self.config.port),
            endpoint_url,
        )
    }

    pub async fn set_agent_metadata(
        &self,
        name: String,
        purpose: String,
        model: String,
        mode: arkavo_protocol::agent_config::AgentMode,
        did: Option<String>,
    ) {
        let mut metadata = self.agent_metadata.write().await;
        metadata.name.clone_from(&name);
        metadata.purpose = purpose;
        metadata.model.clone_from(&model);
        metadata.mode = mode;
        metadata.endpoint = self.configured_endpoint();
        metadata.did = did;
        drop(metadata);

        // Always initialize router for task execution via HRM conductor
        // Router is required by execute_with_conductor regardless of model
        info!("Initializing router for task execution");
        self.initialize_router().await;
        self.build_tool_registry().await;

        // LLM inference is handled by the Router's embedded llama.cpp via
        // route_with_tools_hinted(). No separate LLM adapter needed.
    }

    /// Record the kit role this process was started as, so a hot reload of
    /// the kit re-reads that role. `None` for an agent started without a kit.
    pub async fn set_agent_role(&self, role_id: Option<String>) {
        self.agent_metadata.write().await.role_id = role_id;
    }

    /// Let an orchestrator assign this agent roles (SwarmKit draft-02 §7).
    /// Takes effect when the server starts, after the asset service, since
    /// a role decides whether the agent serves image generation.
    pub fn set_specialist(&self, config: super::swarmkit::SpecialistConfig) {
        *self
            .specialist_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(config);
    }

    /// Whether this agent may host image generation, from its kit role's
    /// grants (ASSET-010). Takes effect when the server starts.
    pub async fn set_image_generation_hosting(&self, hosting: super::assets::Hosting) {
        self.agent_metadata.write().await.image_generation = hosting;
    }

    /// Set the URL clients are told to connect to. `start_with_addr` sets
    /// it to the bound address; a caller that bound a wildcard address
    /// replaces it with an address other machines can reach.
    pub async fn set_advertised_endpoint(&self, endpoint: String) {
        self.agent_metadata.write().await.endpoint = endpoint;
    }

    /// Set the short description the agent card publishes. The card never
    /// carries the agent's purpose.
    pub async fn set_agent_description(&self, description: Option<String>) {
        self.agent_metadata.write().await.description = description;
    }

    pub async fn set_api_keys(&self, api_keys: std::collections::HashMap<String, String>) {
        let mut metadata = self.agent_metadata.write().await;
        metadata.api_keys = api_keys;
    }

    pub async fn initialize_event_writer(&self) -> Result<()> {
        use arkavo_events::writer::EventWriterBuilder;
        use std::time::Duration;

        let config = EventWriterConfig {
            buffer_size: 10_000,
            flush_interval: Duration::from_millis(100),
            batch_size: 200,
        };

        let writer = EventWriterBuilder::new()
            .with_config(config)
            .add_handler(move |events| {
                for event in events {
                    tracing::debug!(
                        event_type = %event.event_type(),
                        session_id = %event.session_id,
                        "Event captured"
                    );
                }
            })
            .build();

        *self.event_writer.write().await = Some(Arc::new(writer));
        self.emit_session_started().await?;
        Ok(())
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    async fn next_sequence(&self) -> u64 {
        let mut seq = self.event_sequence.write().await;
        let current = *seq;
        *seq += 1;
        current
    }

    async fn emit_session_started(&self) -> Result<()> {
        if let Some(writer) = self.event_writer.read().await.as_ref() {
            let metadata = self.agent_metadata.read().await;
            let capabilities = vec![
                "a2a-protocol".to_string(),
                "mcp-integration".to_string(),
                "chat-streaming".to_string(),
            ];

            let sequence = self.next_sequence().await;
            let event = Event::new(
                self.session_id.clone(),
                sequence,
                metadata.name.clone(),
                EventPayload::SessionStarted {
                    capabilities: Some(capabilities),
                    metadata: Some(
                        [
                            (
                                "model".to_string(),
                                serde_json::Value::String(metadata.model.clone()),
                            ),
                            (
                                "purpose".to_string(),
                                serde_json::Value::String(metadata.purpose.clone()),
                            ),
                            (
                                "endpoint".to_string(),
                                serde_json::Value::String(metadata.endpoint.clone()),
                            ),
                        ]
                        .into_iter()
                        .collect(),
                    ),
                },
            );

            writer.write(event).await.map_err(|e| {
                A2aError::Internal(format!("Failed to write session started event: {e}"))
            })?;
        }
        Ok(())
    }

    /// Resolve model hint from SwarmKit.
    ///
    /// Returns the model specified in the agent's configuration. The router's
    /// ModelSelector memory budget (set from hint size) prevents Thompson
    /// Sampling from exploring models far beyond this hint.
    /// The asset service for this agent, given its data-plane node. The
    /// memory budget leaves room for the chat model the agent keeps
    /// resident: the one its config names, else the router's default.
    async fn start_assets(
        &self,
        node: Option<Arc<arkavo_tdf_iroh::IrohNode>>,
        router: Option<&Arc<arkavo_router::Router>>,
    ) -> Option<Arc<super::assets::AssetService>> {
        let resident = self
            .resolve_model_hint()
            .await
            .map(|m| m.size_bytes())
            .filter(|&bytes| bytes > 0)
            .or_else(|| router.map(|r| r.default_chat_model().size_bytes()))
            .unwrap_or(0);
        let (identity, hosting) = {
            let metadata = self.agent_metadata.read().await;
            let identity = super::assets::Identity {
                agent_id: metadata.name.clone(),
                did: metadata.did.clone(),
            };
            (identity, metadata.image_generation)
        };
        super::assets::AssetService::for_agent(
            node,
            Some(self.mesh_state.clone()),
            identity,
            resident,
            hosting,
        )
        .await
    }

    /// The service that takes roles from an orchestrator, when the CLI set
    /// one up. A binding that cannot be read leaves the agent taking none,
    /// rather than open to whoever assigns one first.
    async fn start_specialist(
        &self,
        assets: Option<Arc<super::assets::AssetService>>,
    ) -> Option<Arc<super::swarmkit::SpecialistService>> {
        let config = self
            .specialist_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()?;
        match super::swarmkit::SpecialistService::open(config, self.agent_metadata.clone(), assets)
            .await
        {
            Ok(service) => Some(service),
            Err(e) => {
                warn!("this agent takes no role from an orchestrator: {e}");
                None
            }
        }
    }

    async fn resolve_model_hint(&self) -> Option<arkavo_router::ModelChoice> {
        let metadata = self.agent_metadata.read().await;
        let choice = arkavo_router::ModelChoice::from_name(&metadata.model)?;
        Some(choice)
    }

    async fn initialize_router(&self) {
        // Check for offline mode (local models only)
        let offline_mode = std::env::var("ARKAVO_OFFLINE").is_ok();
        if offline_mode {
            info!("Initializing router in OFFLINE mode (local models only)");
        } else {
            info!("Initializing router for dynamic model selection");
        }

        // Use cached SwarmKit-derived config for preflight, budget, KAS
        let agent_config = self.agent_config.read().await.clone();

        // Build the budget manager up front so the router can both enforce the
        // live remaining cap (spend plane) and adopt the configured cloud policy.
        let budget_manager = if let Some(ref budget_yaml) = agent_config.budget {
            let budget_config = build_budget_config(budget_yaml);
            match arkavo_budget::BudgetManager::new(budget_config).await {
                Ok(manager) => Some(Arc::new(manager)),
                Err(e) => {
                    warn!("Failed to initialize budget manager: {}", e);
                    None
                }
            }
        } else {
            None
        };
        let cloud_policy = agent_config
            .budget
            .as_ref()
            .and_then(|b| b.cloud_policy.as_deref())
            .and_then(arkavo_budget::CloudPolicy::parse)
            .unwrap_or_default();

        let router_result = if offline_mode {
            arkavo_router::Router::new_offline().await
        } else {
            arkavo_router::Router::new().await
        };

        match router_result {
            Ok(router) => {
                // Spend plane: adopt the configured cloud policy and the live
                // budget tracker so cloud escalation honors policy + cap.
                let router = router.with_cloud_policy(cloud_policy);
                let router = if let Some(ref manager) = budget_manager {
                    router.with_budget_tracker(manager.tracker())
                } else {
                    router
                };

                // Wire preflight from SwarmKit runtime.preflight
                let router = if let Some(ref pf) = agent_config.preflight {
                    let moderator = arkavo_router::build_moderator_from_config(pf);
                    let count = moderator.len();
                    if count > 0 {
                        info!("Preflight: {} policies loaded from SwarmKit", count);
                    }
                    router.with_preflight(moderator)
                } else {
                    router
                };

                // Attach advisor persistence (SQLite-backed learned adjustments)
                let router = match Self::create_advisor_store().await {
                    Some(store) => {
                        info!("✓ Advisor persistence enabled");
                        router.with_advisor_store(store).await
                    }
                    None => router,
                };

                // Wire TDF audit encryption from SwarmKit runtime.kas
                #[cfg(feature = "kas")]
                let router = if let Some(ref kas) = agent_config.kas {
                    // Each agent is its own KAS -- records are sealed to its own
                    // ML-KEM-1024 key, not to a cloud service's.
                    let audit_key = if kas.enabled {
                        Self::audit_wrap_key()
                    } else {
                        None
                    };
                    if let Some(audit_key) = audit_key {
                        let tdf_config = arkavo_router::TdfAuditConfig {
                            kas_url: self.configured_endpoint(),
                            agent_id: agent_config
                                .name
                                .clone()
                                .unwrap_or_else(|| "unknown-agent".to_string()),
                        };
                        let encryptor = arkavo_router::MessageEncryptor::new(tdf_config, audit_key);
                        info!("TDF audit encryption enabled for cloud-bound prompts");
                        let router = router.with_tdf_encryptor(encryptor);
                        if let Some(store) = Self::create_tdf_audit_store().await {
                            info!("✓ TDF audit persistence enabled");
                            router.with_tdf_audit_store(store)
                        } else {
                            router
                        }
                    } else {
                        router
                    }
                } else {
                    router
                };

                let router = Arc::new(router);

                // Set per-agent memory budget from the model hint so Thompson
                // Sampling only considers models at or below the configured size.
                // Cap = hint size exactly. This prevents loading oversized models
                // (e.g. qwen3.5-27b at 23 GB when hint is glm-4.7-flash at 20 GB).
                {
                    let metadata = self.agent_metadata.read().await;
                    if let Some(hint) = arkavo_router::ModelChoice::from_name(&metadata.model) {
                        let hint_bytes = hint.size_bytes();
                        if hint_bytes > 0 {
                            let cap = hint_bytes;
                            router.set_memory_budget(cap);
                            info!(
                                model = hint.name(),
                                hint_mb = hint_bytes / (1024 * 1024),
                                budget_mb = cap / (1024 * 1024),
                                "Router model budget set from kit model hint"
                            );
                        }
                    }
                }

                *self.router.write().await = Some(router.clone());
                info!(
                    "✓ Successfully initialized router (offline={})",
                    offline_mode
                );

                // Store the budget manager built up front (also wired into the
                // router above for live-cap spend enforcement).
                if let Some(manager) = budget_manager {
                    *self.budget_manager.write().await = Some(manager);
                    info!("Budget enforcement loaded from SwarmKit runtime");
                }

                // Set router on learning bus for LLM-based synthesis
                if let Some(bus) = self.learning_bus.read().await.as_ref() {
                    bus.set_router(router.clone()).await;
                    info!("✓ Router configured for learning synthesis");

                    // Load kit identity / skill text into policy cache at startup
                    if agent_config.name.is_some() {
                        let kit_lessons = Self::read_kit_lesson_content();
                        if !kit_lessons.is_empty() {
                            bus.load_kit_lessons(&kit_lessons).await;
                        }
                    }
                }

                // Initialize federated memory service for cross-agent retrieval
                if let Some(svc) = Self::create_federated_memory_service().await {
                    *self.federated_memory.write().await = Some(svc);
                }
            }
            Err(e) => {
                error!(error = %e, "✗ Failed to initialize router");
            }
        }
    }

    /// Read kit purpose + skill instructions for teaching lesson injection.
    fn read_kit_lesson_content() -> String {
        let cwd = match std::env::current_dir() {
            Ok(p) => p,
            Err(_) => return String::new(),
        };
        match arkavo_swarmkit::load_discovered_kit(&cwd) {
            Ok(discovered) => discovered.config.purpose_text(),
            Err(_) => String::new(),
        }
    }

    /// Create the advisor state store alongside the workspace memory DB.
    async fn create_advisor_store() -> Option<arkavo_memory::AdvisorStateStore> {
        let db_path = if std::path::Path::new(".arkavo").exists() {
            std::path::PathBuf::from(".arkavo/memory_server/advisor.db")
        } else {
            return None;
        };

        match arkavo_memory::AdvisorStateStore::new(&db_path).await {
            Ok(store) => Some(store),
            Err(e) => {
                tracing::warn!("Advisor persistence unavailable: {e}");
                None
            }
        }
    }

    /// The public half of this agent's KAS ML-KEM-1024 key, for sealing
    /// audit records. Without it no record could be opened later, so audit
    /// encryption stays off and the reason is logged.
    #[cfg(feature = "kas")]
    fn audit_wrap_key() -> Option<arkavo_tdf::KasWrapKey> {
        let wrap_key = super::handlers::kas::load_or_create_mlkem_key().and_then(|key| {
            arkavo_tdf::KasWrapKey::new(key.kid(), key.public_key_pem()).map_err(|e| e.to_string())
        });
        match wrap_key {
            Ok(wrap_key) => Some(wrap_key),
            Err(e) => {
                warn!("TDF audit encryption is off: the KAS ML-KEM-1024 key is unavailable: {e}");
                None
            }
        }
    }

    /// Create the TDF audit store for persisting encryption manifests.
    #[cfg(feature = "kas")]
    async fn create_tdf_audit_store() -> Option<arkavo_memory::TdfAuditStore> {
        let db_path = if std::path::Path::new(".arkavo").exists() {
            std::path::PathBuf::from(".arkavo/memory_server/tdf_audit.db")
        } else {
            return None;
        };

        match arkavo_memory::TdfAuditStore::new(&db_path).await {
            Ok(store) => Some(store),
            Err(e) => {
                tracing::warn!("TDF audit persistence unavailable: {e}");
                None
            }
        }
    }

    /// Create the federated memory service for ABAC-scoped cross-agent retrieval.
    async fn create_federated_memory_service() -> Option<Arc<arkavo_memory::FederatedMemoryService>>
    {
        let db_path = if std::path::Path::new(".arkavo").exists() {
            std::path::PathBuf::from(".arkavo/memory_server/federated.db")
        } else {
            return None;
        };

        match arkavo_memory::FederatedMemoryService::new(&db_path).await {
            Ok(svc) => {
                info!("✓ Federated memory service enabled");
                Some(Arc::new(svc))
            }
            Err(e) => {
                tracing::warn!("Federated memory unavailable: {e}");
                None
            }
        }
    }

    async fn build_tool_registry(&self) {
        info!("Building tool registry from MCP connections");
        // Use empty registry - agents only get tools from their configured MCP servers
        // This enables small models (ministral-3b) to work with focused tool sets
        let mut tool_registry = arkavo_mcp_tools::ToolRegistry::empty();

        // Project MCP tools into the registry
        match self.mcp_registry.list_all_tools().await {
            Ok(tools) => {
                info!("Projecting {} tools from MCP servers", tools.len());
                for tool in tools {
                    info!("  - {} (from MCP)", tool.name);
                }
            }
            Err(e) => {
                warn!("Failed to list tools from MCP servers: {}", e);
            }
        }

        // Register router tools (list_models) for model discovery
        if let Some(router) = self.router.read().await.as_ref() {
            arkavo_router::tools::register_tools(&mut tool_registry, router.clone());
        }

        // Register mesh orchestration tools for agent coordination
        let mesh_state = Arc::new(arkavo_mcp_mesh::MeshToolsState::new());
        arkavo_mcp_mesh::register_tools(&mut tool_registry, mesh_state);

        // Register HRM orchestration tools (Conductor API)
        let hrm_state = Arc::new(tokio::sync::RwLock::new(
            arkavo_hrm::tools::HrmToolsState::new(),
        ));
        arkavo_hrm::tools::register_tools(&mut tool_registry, hrm_state);

        // Register UCP payment tools for AI agent commerce
        match arkavo_budget::BudgetTracker::new(arkavo_budget::BudgetConfig::default()).await {
            Ok(tracker) => {
                let ucp_budget_tracker = Arc::new(tracker);
                let ucp_state = Arc::new(tokio::sync::RwLock::new(arkavo_ucp::UcpState::new(
                    ucp_budget_tracker,
                )));
                arkavo_ucp::register_tools(&mut tool_registry, ucp_state);
            }
            Err(e) => {
                warn!("UCP tools disabled: failed to create budget tracker: {e}");
            }
        }

        // Asking the market for a purchase the owner then pays
        arkavo_market::register_tools(&mut tool_registry);

        // Register Claude Agent SDK tools (entitlement-gated, requires OAuth)
        #[cfg(feature = "claude-agent")]
        {
            use arkavo_mcp_claude::{ClaudeCodeCapability, ClaudeCodeConfig};

            let claude_config = ClaudeCodeConfig::default();
            if claude_config.enabled && arkavo_mcp_claude::is_auth_available() {
                let event_writer = Arc::new(EventWriter::new(EventWriterConfig::default()));
                match ClaudeCodeCapability::new(
                    claude_config,
                    "arkavo-server".to_string(),
                    event_writer,
                    None,
                    None,
                ) {
                    Ok(capability) => {
                        let capability = Arc::new(capability);
                        if let Err(e) = capability.prepare().await {
                            warn!("Claude MCP tools not ready: {e}");
                        } else {
                            arkavo_mcp_claude::register_tools(&mut tool_registry, capability);
                            info!("Claude MCP tools registered");
                        }
                    }
                    Err(e) => {
                        warn!("Claude MCP tools disabled: {e}");
                    }
                }
            } else if claude_config.enabled {
                debug!("Claude MCP tools skipped: no API key or cached OAuth token");
            }
        }

        *self.tool_registry.write().await = Some(Arc::new(tool_registry));
        info!("✓ Tool registry built");
    }

    pub async fn start_file_watcher(&self) -> Result<()> {
        use notify::{Event, EventKind, RecursiveMode, Watcher};
        use std::sync::mpsc::channel;
        use std::time::Duration;

        self.stop_file_watcher().await;

        let Some(config_path) = super::config_helpers::resolve_kit_path() else {
            info!("No SwarmKit kit found, skipping file watcher setup");
            return Ok(());
        };

        let (tx, rx) = channel();
        let mut watcher = notify::recommended_watcher(tx)
            .map_err(|e| A2aError::Internal(format!("Failed to create file watcher: {e}")))?;

        watcher
            .watch(&config_path, RecursiveMode::NonRecursive)
            .map_err(|e| A2aError::Internal(format!("Failed to watch kit file: {e}")))?;

        info!("File watcher started for {:?}", config_path);

        let agent_metadata = self.agent_metadata.clone();
        let mcp_registry = self.mcp_registry.clone();
        let watch_path = config_path.clone();

        let handle = tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Handle::current();
            let mut last_reload = std::time::Instant::now();
            let _watcher = watcher;

            loop {
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(Ok(Event {
                        kind: EventKind::Modify(_),
                        ..
                    })) if last_reload.elapsed() > Duration::from_secs(1) => {
                        info!("Kit file modified, triggering hot-reload");

                        let agent_metadata_clone = agent_metadata.clone();
                        let mcp_registry_clone = mcp_registry.clone();
                        let path_clone = watch_path.clone();

                        #[allow(clippy::disallowed_methods)]
                        rt.block_on(async move {
                            match tokio::fs::read_to_string(&path_clone).await {
                                Ok(content) => {
                                    match reload_configuration_for_watcher(
                                        &content,
                                        agent_metadata_clone,
                                        mcp_registry_clone,
                                    )
                                    .await
                                    {
                                        Ok(_) => {
                                            info!(
                                                "Configuration hot-reload completed successfully"
                                            );
                                        }
                                        Err(e) => {
                                            error!("Configuration hot-reload failed: {}", e);
                                            error!(
                                                "Agent will continue with existing configuration"
                                            );
                                        }
                                    }
                                }
                                Err(e) => error!("Failed to read kit file for hot-reload: {}", e),
                            }
                        });
                        last_reload = std::time::Instant::now();
                    }
                    Ok(Err(e)) => warn!("File watcher error: {}", e),
                    Err(_) => {}
                    _ => {}
                }
            }
        });

        *self.file_watcher_handle.write().await = Some(handle);
        Ok(())
    }

    pub async fn stop_file_watcher(&self) {
        if let Some(handle) = self.file_watcher_handle.write().await.take() {
            handle.abort();
            info!("File watcher stopped");
        }
    }

    pub async fn start_notification_handler(
        &self,
        system_prompt: String,
    ) -> Option<tokio::task::JoinHandle<()>> {
        use std::sync::atomic::Ordering;

        let router_guard = self.router.read().await;
        let router = match router_guard.clone() {
            Some(r) => r,
            None => {
                eprintln!("[Notifications] Cannot start: no router configured");
                return None;
            }
        };
        drop(router_guard);

        let mcp_registry = self.mcp_registry.clone();
        let conductor = self.conductor.read().await.clone();
        let mut notification_rx = mcp_registry.subscribe_notifications();

        let planning_completed = self.planning_completed.clone();
        let agent_plan = self.agent_plan.clone();
        let agent_event_tx = self.agent_event_tx.clone();

        if std::env::var("ARKAVO_DEBUG").is_ok() {
            eprintln!("[Notifications] Starting push-based notification handler");
        }

        let handle = tokio::spawn(async move {
            loop {
                match notification_rx.recv().await {
                    Ok(notification) => {
                        if std::env::var("ARKAVO_DEBUG").is_ok() {
                            eprintln!(
                                "[Notifications] Received: server={} method={}",
                                notification.server, notification.method
                            );
                        }

                        let event_str = serde_json::to_string(&notification.params)
                            .unwrap_or_else(|_| "{}".to_string());

                        if event_str.contains("\"result\":{}")
                            || event_str.contains("\"content\":[]")
                            || event_str.contains("\"isError\":true")
                        {
                            continue;
                        }

                        // Skip if orchestrator cycle is actively using the GPU
                        // inference_active gate removed — event sends are instant (no GPU).
                        // Notifications queue in the channel and coalesce at the next cycle.

                        let tools = mcp_registry.list_all_tools().await.unwrap_or_default();
                        let should_plan = !planning_completed.load(Ordering::SeqCst)
                            && !system_prompt.is_empty()
                            && !tools.is_empty();

                        if should_plan {
                            eprintln!("[Planning] Conditions met - starting startup planning");
                            planning_completed.store(true, Ordering::SeqCst);

                            let plan = run_startup_planning_phase(
                                &system_prompt,
                                &router,
                                &mcp_registry,
                                &conductor,
                            )
                            .await;

                            *agent_plan.write().await = plan;
                            eprintln!("[Planning] Agent startup planning complete");
                        }

                        // Route notification through the agent event loop instead of
                        // spawning a separate conductor call. The event appears in the
                        // next cycle's prompt as ## Incoming Messages.
                        if let Some(event_tx) = agent_event_tx.lock().await.clone() {
                            use super::agent_event::{AgentEvent, CorrelationId};
                            let correlation_id = CorrelationId(uuid::Uuid::new_v4());
                            let _ = event_tx
                                .send(AgentEvent::Notification {
                                    server: notification.server.clone(),
                                    event_data: event_str.clone(),
                                    correlation_id,
                                })
                                .await;
                            debug!(
                                "Notification routed to event loop: {} ({} chars)",
                                notification.method,
                                event_str.len()
                            );
                        } else {
                            debug!("Notification dropped: no event channel");
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        warn!("Notification handler lagged, missed {} messages", n);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        info!("Notification channel closed, stopping handler");
                        break;
                    }
                }
            }
        });

        Some(handle)
    }

    /// Rebuild tool registry from MCP connections
    ///
    /// Fixes race condition where tools are queried before MCP servers connect.
    /// Called just before server start to ensure all MCP tools are registered.
    async fn rebuild_tool_registry(&self) {
        use super::mcp_bridge::McpBridgeTool;

        let mcp_tools = match self.mcp_registry.list_all_tools().await {
            Ok(tools) => tools,
            Err(e) => {
                warn!("Failed to list MCP tools for rebuild: {}", e);
                return;
            }
        };

        if mcp_tools.is_empty() {
            debug!("No MCP tools to register");
            return;
        }

        info!(
            "Rebuilding tool registry with {} MCP tools",
            mcp_tools.len()
        );

        let mut tool_registry = arkavo_mcp_tools::ToolRegistry::empty();

        for tool in mcp_tools {
            let tool_name = tool.name.clone();
            let bridge = McpBridgeTool::new(self.mcp_registry.clone(), tool);
            tool_registry.register(&tool_name, Box::new(bridge));
        }

        *self.tool_registry.write().await = Some(Arc::new(tool_registry));
    }

    /// Start the server and return the handle along with the actual bound port
    pub async fn start(&self) -> Result<ServerHandle> {
        let (handle, _actual_port) = self.start_with_port().await?;
        Ok(handle)
    }

    /// Start the server and return both the handle and the actual bound port
    /// This is useful when binding to port 0 for dynamic port allocation
    pub async fn start_with_port(&self) -> Result<(ServerHandle, u16)> {
        let (handle, bound_addr) = self.start_with_addr().await?;
        Ok((handle, bound_addr.port()))
    }

    /// Start the server and return the handle with the address it bound:
    /// the configured IP, and the port the OS assigned when the configured
    /// port was 0. Callers that tell clients where to connect need both.
    pub async fn start_with_addr(&self) -> Result<(ServerHandle, SocketAddr)> {
        let addr: SocketAddr = bind_socket_addr(&self.config.bind_address, self.config.port)?;

        info!("Starting A2A server on {}", addr);

        // Rebuild tool registry now that MCP servers have been registered
        self.rebuild_tool_registry().await;

        let server_cfg = jsonrpsee::server::ServerConfig::builder()
            .max_connections(self.config.max_connections as u32)
            .build();
        let proxy_layer = ProxyGetRequestLayer::new([
            ("/.well-known/agent.json", "agent_card"),
            ("/health", "health"),
        ])
        .map_err(|e| A2aError::Transport(format!("Failed to create proxy layer: {e}")))?;
        let server = ServerBuilder::with_config(server_cfg)
            .set_http_middleware(
                tower::ServiceBuilder::new()
                    .layer(super::browser_origin::RefuseBrowserOriginLayer)
                    .layer(proxy_layer),
            )
            .build(addr)
            .await
            .map_err(|e| A2aError::Transport(format!("Failed to build server: {e}")))?;

        // Get the actual bound address (important when using port 0)
        let actual_addr = server
            .local_addr()
            .map_err(|e| A2aError::Transport(format!("Failed to get local address: {e}")))?;
        let actual_port = actual_addr.port();

        if self.config.port == 0 {
            info!("Server bound to dynamic port: {}", actual_port);
        }

        // Until now the endpoint was the configured address, port 0
        // included. The agent card must name an address a client can use.
        self.agent_metadata.write().await.endpoint = endpoint_url(actual_addr);
        super::operator_notices::OperatorNotices::global()
            .identify(&self.agent_metadata.read().await.name);

        let rate_limiter = Arc::new(RateLimiter::new(self.config.rate_limit.clone()));
        let metrics = Arc::new(MetricsCollector::new(self.config.metrics_enabled));
        let llm_adapter = self.llm_adapter.read().await.clone();
        let router = self.router.read().await.clone();
        let tool_registry = self.tool_registry.read().await.clone();

        // Create shared learning context for chat — updated from LearningBus
        let learning_context: Arc<tokio::sync::RwLock<String>> =
            Arc::new(tokio::sync::RwLock::new(String::new()));
        if let Some(bus) = self.learning_bus().await {
            let lc = learning_context.clone();
            tokio::spawn(async move {
                let mut iterations = 0u64;
                loop {
                    iterations += 1;
                    if iterations > 1_000_000 {
                        tracing::warn!(
                            "Learning context updater reached iteration limit, stopping"
                        );
                        break;
                    }
                    let guidance = bus.get_behavior_guidance(None).await;
                    let trends = bus.get_quality_trends().await;
                    let lesson_count = bus.behavior_lesson_count().await;

                    let mut ctx = String::new();
                    if !guidance.is_empty() {
                        ctx.push_str("Lessons learned:\n");
                        ctx.push_str(&guidance);
                        ctx.push('\n');
                    }
                    if !trends.is_empty() {
                        use std::fmt::Write;
                        let _ = write!(ctx, "Quality trends: {} tracked. ", trends.len());
                    }
                    if lesson_count > 0 {
                        use std::fmt::Write;
                        let _ = write!(ctx, "Total lessons: {lesson_count}. ");
                    }
                    // Cap at 512 tokens (~2048 chars)
                    ctx.truncate(2048);
                    *lc.write().await = ctx;
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                }
            });
        }

        // Create shared task context for chat — updated from ToolMemory (recent actions + last observed state)
        let task_context: Arc<tokio::sync::RwLock<String>> =
            Arc::new(tokio::sync::RwLock::new(String::new()));
        {
            let tc = task_context.clone();
            let agent_memory = self.agent_memory.clone();
            tokio::spawn(async move {
                let mut iterations = 0u64;
                loop {
                    iterations += 1;
                    if iterations > 1_000_000 {
                        tracing::warn!("Task context updater reached iteration limit, stopping");
                        break;
                    }
                    let memory = agent_memory.read().await;
                    let mut ctx = String::new();

                    // Include last observed state (environment state)
                    if let Some(state) = memory.last_observe_full() {
                        use std::fmt::Write;
                        let _ = write!(ctx, "## Current Observed State\n{state}\n");
                    }

                    // Include control signals (dedup, errors, setup state)
                    if let Some(signals) = memory.format_control_signals() {
                        ctx.push_str(&signals);
                    }

                    drop(memory);

                    // Cap to avoid exceeding context limits (floor to char boundary)
                    if ctx.len() > 4096 {
                        let mut end = 4096;
                        while !ctx.is_char_boundary(end) {
                            end -= 1;
                        }
                        ctx.truncate(end);
                    }
                    *tc.write().await = ctx;
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            });
        }

        let chat_sessions = if let Some(router_instance) = router.clone() {
            info!(
                "✓ ChatSessionManager will be created WITH Router (dynamic model selection + quality gates + tools)"
            );
            let mut mgr = chat_session::ChatSessionManager::with_config(
                None,
                Some(router_instance),
                tool_registry.clone(),
                3600,
                self.buffer_config.clone(),
            );
            mgr.set_learning_context(learning_context.clone());
            mgr.set_task_context(task_context.clone());

            // Inject agent purpose from SwarmKit as system prompt for chat context
            {
                let metadata = self.agent_metadata.read().await;
                mgr.set_system_prompt(metadata.purpose.clone());
            }

            // Wire teaching intent from chat → learning bus
            if let Some(bus) = self.learning_bus().await {
                let (teaching_tx, mut teaching_rx) =
                    tokio::sync::mpsc::channel::<chat_session::ChatTeachingEvent>(64);
                mgr.set_teaching_tx(teaching_tx);
                tokio::spawn(async move {
                    while let Some(evt) = teaching_rx.recv().await {
                        match evt {
                            chat_session::ChatTeachingEvent::Instruction { text, scope } => {
                                bus.inject_human_instruction(&text, scope, "chat").await;
                            }
                            chat_session::ChatTeachingEvent::Correction { text, trace_id } => {
                                bus.record_human_correction(&text, trace_id, None).await;
                            }
                            chat_session::ChatTeachingEvent::Reinforcement { trace_id } => {
                                bus.record_human_reinforcement(trace_id).await;
                            }
                        }
                    }
                });
                info!("✓ Human teaching wired: chat → learning bus");
            }

            Arc::new(mgr)
        } else if llm_adapter.is_some() {
            info!("✓ ChatSessionManager will be created WITH LLM adapter");
            Arc::new(chat_session::ChatSessionManager::with_config(
                llm_adapter.clone(),
                None,
                None,
                3600,
                self.buffer_config.clone(),
            ))
        } else {
            warn!(
                "✗ ChatSessionManager will be created WITHOUT LLM adapter or router - messages will fail!"
            );
            Arc::new(chat_session::ChatSessionManager::with_config(
                None,
                None,
                None,
                3600,
                self.buffer_config.clone(),
            ))
        };

        let task_store: Arc<dyn TaskStore> =
            match &self.config.task_store_path {
                Some(path) => {
                    let task_store_path = std::path::Path::new(path);
                    Arc::new(SqliteTaskStore::new(task_store_path).await.map_err(|e| {
                        A2aError::Internal(format!("Failed to create task store: {e}"))
                    })?)
                }
                None => Arc::new(SqliteTaskStore::new_in_memory().await.map_err(|e| {
                    A2aError::Internal(format!("Failed to create in-memory task store: {e}"))
                })?),
            };

        let task_executor = Arc::new(TaskExecutor::with_metrics(
            task_store.clone(),
            TaskExecutorConfig::default(),
            metrics.clone(),
        ));

        task_executor
            .start()
            .map_err(|e| A2aError::Internal(format!("Failed to start task executor: {e}")))?;

        // Start shared Iroh P2P node for TDF blob transport
        #[cfg(feature = "iroh")]
        {
            let config = match self.iroh_key.read().await.as_deref() {
                Some(kept) => {
                    arkavo_tdf_iroh::IrohNodeConfig::default().with_key_seed(kept.secret())
                }
                None => arkavo_tdf_iroh::IrohNodeConfig::default(),
            };
            let node = Arc::new(arkavo_tdf_iroh::IrohNode::new(config));
            match node.start().await {
                Ok(()) => {
                    info!("Iroh P2P node started for TDF blob transport");
                    *self.iroh_node.write().await = Some(node);
                }
                Err(e) => {
                    warn!("Failed to start Iroh P2P node: {e}");
                }
            }
        }

        #[cfg(feature = "iroh")]
        let node = self.iroh_node.read().await.clone();
        #[cfg(not(feature = "iroh"))]
        let node = None;
        let assets = self.start_assets(node, router.as_ref()).await;
        self.assets.write().await.clone_from(&assets);
        let swarmkit = self.start_specialist(assets.clone()).await;

        let trust_init = super::trust_init::init_trust_service().await;
        let trust_service = trust_init.as_ref().map(|t| t.service.clone());
        let learning_bus_for_rpc = self.learning_bus.read().await.clone();
        // Spawn the trust input sync once both the trust service and the
        // learning signals it consumes are available. Without this loop,
        // trust/query returns SubjectNotFound for every subject.
        if let (Some(init), Some(bus), Some(rt)) = (
            trust_init.as_ref(),
            learning_bus_for_rpc.as_ref(),
            router.as_ref(),
        ) {
            // Fire-and-forget — the loop runs for the lifetime of the
            // process. Dropping the JoinHandle does not abort the task.
            // created_at comes from the keypair file mtime so tenure
            // persists across restarts.
            drop(super::trust_sync::spawn_trust_sync(
                init.service.clone(),
                bus.clone(),
                rt.clone(),
                init.created_at,
            ));
        }
        // Install the trust service into the process-global slot so the
        // conductor's tool loop can emit behavior.trace without param
        // threading. install() is idempotent across A2aServer restarts —
        // the second start in the same process keeps the first service.
        if let Some(ts) = trust_service.as_ref() {
            let _ = arkavo_trust::install(ts.clone());
        }

        let rpc_impl = A2aRpcImpl {
            rate_limiter,
            metrics,
            mcp_registry: self.mcp_registry.clone(),
            agent_metadata: self.agent_metadata.clone(),
            role_specialization: self.role_specialization.clone(),
            bundle_decryptor: self.bundle_decryptor.clone(),
            llm_adapter,
            chat_sessions,
            task_store,
            task_executor,
            event_writer: self.event_writer.read().await.clone(),
            session_id: self.session_id.clone(),
            event_sequence: self.event_sequence.clone(),
            auth_backend: super::config_helpers::session_auth_backend(),
            registration_service: Arc::new(arkavo_agent::registration::RegistrationService::new()),
            conductor: self.conductor.read().await.clone(),
            router,
            learning_bus: learning_bus_for_rpc,
            public_key: self.tdf_public_key().await,
            budget_manager: self.budget_manager.read().await.clone(),
            orchestrator_tick: self.orchestrator_tick.clone(),
            compute_budget: self.compute_budget.clone(),
            mesh_state: Some(self.mesh_state.clone()),
            agent_memory: self.agent_memory.clone(),
            model_hint: self.resolve_model_hint().await,
            trust_service,
            #[cfg(feature = "kas")]
            kas_handler: {
                let agent_config = self.agent_config.read().await;
                let (kas_config, trusted_roots) = match agent_config.kas.as_ref() {
                    Some(k) => (
                        arkavo_tdf::KasA2aConfig {
                            key_id: k.key_id.clone().unwrap_or_else(|| "kas-key-1".to_string()),
                            algorithm: k
                                .algorithm
                                .clone()
                                .unwrap_or_else(|| "ec:secp256r1".to_string()),
                        },
                        super::handlers::kas::trusted_roots_from_config(k),
                    ),
                    None => (arkavo_tdf::KasA2aConfig::default(), Vec::new()),
                };
                let mut handler = KasA2aHandler::new(trusted_roots, kas_config);
                if let Some(keypair) =
                    super::handlers::kas::kas_keypair(self.kas_key.read().await.as_deref())
                {
                    handler.set_keypair(keypair);
                }
                match super::handlers::kas::load_or_create_mlkem_key() {
                    Ok(key) => handler.set_mlkem_key(key),
                    Err(e) => warn!(
                        "KAS has no ML-KEM-1024 key, so it serves none and opens no \
                         mlkem-wrapped key: {e}"
                    ),
                }
                Some(Arc::new(handler))
            },
            #[cfg(feature = "kas")]
            tdf_offer_store: Arc::new(super::handlers::tdf_share::TdfOfferStore::new()),
            agent_event_tx: self.agent_event_tx.clone(),
            context_snapshot: self.context_snapshot.clone(),
            #[cfg(feature = "iroh")]
            iroh_node: self.iroh_node.read().await.clone(),
            assets,
            swarmkit,
            workload_key: self.workload_key.read().await.clone(),
            key_vouchers: self.key_vouchers.read().await.clone(),
        };

        if let Err(e) = self.start_file_watcher().await {
            warn!("Failed to start file watcher: {}", e);
        }

        let mut rpc_module = rpc_impl.into_rpc();
        let withheld =
            super::local_only::restrict_to_bound_address(&mut rpc_module, actual_addr.ip())?;
        if !withheld.is_empty() {
            warn!(
                "A2A server is bound to {}, which is reachable from the network; \
                 not serving {}",
                actual_addr,
                withheld.join(", ")
            );
        }

        let handle = server.start(rpc_module);

        info!("A2A server started successfully on {}", actual_addr);
        info!(
            "Agent Card available at {}/.well-known/agent.json",
            endpoint_url(actual_addr)
        );

        Ok((handle, actual_addr))
    }

    /// Start the autonomous orchestrator loop.
    ///
    /// Called by the agent CLI after startup when the agent has MCP tools configured
    /// (i.e., it's an orchestrator). Specialists don't call this.
    ///
    /// Loop: observe → plan → delegate → execute → sleep → repeat
    pub async fn start_orchestrator_loop(&self) {
        let router_guard = self.router.read().await;
        let router = match router_guard.clone() {
            Some(r) => r,
            None => {
                warn!("Cannot start orchestrator loop: no router configured");
                return;
            }
        };
        drop(router_guard);

        let conductor = self.conductor.read().await.clone();
        let mcp_registry = self.mcp_registry.clone();
        let agent_memory = self.agent_memory.clone();
        let learning_bus = self.learning_bus.read().await.clone();
        let mesh_state = self.mesh_state.clone();
        let compute_budget = self.compute_budget.clone();
        let model_hint = self.resolve_model_hint().await;
        let orchestrator_tick = self.orchestrator_tick.clone();
        let has_mcp_tools = self
            .mcp_registry
            .list_all_tools()
            .await
            .map(|tools| !tools.is_empty())
            .unwrap_or(false);
        let total_ram_bytes = self.total_ram_bytes;
        let metadata = self.agent_metadata.read().await;
        let self_agent_id = metadata.name.clone();
        let commander_model = metadata.model.clone();
        let purpose = metadata.purpose.clone();
        let agent_mode = metadata.mode.clone();
        drop(metadata);

        #[cfg(feature = "iroh")]
        let iroh_node = self.iroh_node.read().await.clone();

        info!(
            mode = ?agent_mode,
            "Starting agent loop"
        );

        let (event_tx, event_rx) = tokio::sync::mpsc::channel::<super::agent_event::AgentEvent>(32);

        // Store the event sender so the message handler can inject A2A messages
        *self.agent_event_tx.lock().await = Some(event_tx);

        let config = super::agent_loop::AgentLoopConfig {
            conductor,
            router,
            mcp_registry,
            agent_memory,
            learning_bus,
            mesh_state,
            compute_budget,
            model_hint,
            purpose,
            orchestrator_tick,
            has_mcp_tools,
            tool_loop_budget: None,
            total_ram_bytes,
            self_agent_id,
            commander_model,
            agent_mode,
            inference_active: self.inference_active.clone(),
            context_snapshot: self.context_snapshot.clone(),
            agent_metadata: self.agent_metadata.clone(),
            #[cfg(feature = "iroh")]
            iroh_node,
            assets: self.assets.read().await.clone(),
        };

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            config.mesh_state.discover_peers().await;
            super::agent_loop::run_agent_loop(config, event_rx).await;
        });
    }

    /// Release GPU resources for graceful shutdown.
    ///
    /// Must be called before std::process::exit() to ensure Metal
    /// residency sets are properly cleaned up.
    ///
    /// Uses timeouts to prevent deadlocks if locks are held during shutdown.
    pub async fn cleanup_gpu_resources(&self) {
        use tokio::time::{Duration, timeout};

        info!("Releasing GPU resources for graceful shutdown");

        const TIMEOUT_MS: u64 = 5000; // 5 second timeout for each lock
        let timeout_duration = Duration::from_millis(TIMEOUT_MS);

        // Clear router (holds TaskClassifier -> LlamaCppProvider -> LlamaModel)
        match timeout(timeout_duration, self.router.write()).await {
            Ok(mut guard) => {
                *guard = None;
                info!("Router cleared");
            }
            Err(_) => {
                warn!(
                    "Timeout acquiring router write lock during cleanup (lock held > {}ms)",
                    TIMEOUT_MS
                );
            }
        }

        // Clear LLM adapter (may hold model references)
        match timeout(timeout_duration, self.llm_adapter.write()).await {
            Ok(mut guard) => {
                *guard = None;
                info!("LLM adapter cleared");
            }
            Err(_) => {
                warn!(
                    "Timeout acquiring LLM adapter write lock during cleanup (lock held > {}ms)",
                    TIMEOUT_MS
                );
            }
        }

        info!("GPU resources released");

        // Stop Iroh P2P node
        #[cfg(feature = "iroh")]
        {
            match timeout(timeout_duration, self.iroh_node.write()).await {
                Ok(mut guard) => {
                    if let Some(node) = guard.take() {
                        if let Err(e) = node.stop().await {
                            warn!("Failed to stop Iroh node: {e}");
                        } else {
                            info!("Iroh P2P node stopped");
                        }
                    }
                }
                Err(_) => {
                    warn!(
                        "Timeout acquiring Iroh node write lock during cleanup (lock held > {}ms)",
                        TIMEOUT_MS
                    );
                }
            }
        }
    }
}

/// Convert kit budget YAML to BudgetConfig for the budget manager
fn build_budget_config(yaml: &arkavo_router::BudgetYamlConfig) -> arkavo_budget::BudgetConfig {
    let mut config = arkavo_budget::BudgetConfig::default();

    if let Some(session_cost) = yaml.max_cost_per_session {
        config.limits.session_limit = Some(arkavo_budget::TokenCost::from_dollars(session_cost));
    }
    if let Some(daily_cost) = yaml.max_cost_per_day {
        config.limits.daily_limit = Some(arkavo_budget::TokenCost::from_dollars(daily_cost));
    }
    if let Some(policy) = yaml
        .cloud_policy
        .as_deref()
        .and_then(arkavo_budget::CloudPolicy::parse)
    {
        config.cloud_policy = policy;
    }

    config
}

#[cfg(test)]
mod dedup_tests {
    use arkavo_test_macros::spec;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    /// Hash context components the same way the orchestrator does:
    /// actions + specialist context + errors + dead-man category (not cycle number)
    fn context_hash(actions: &str, specialist: &str, errors: &str, no_action_ticks: u32) -> u64 {
        let mut hasher = DefaultHasher::new();
        actions.hash(&mut hasher);
        specialist.hash(&mut hasher);
        errors.hash(&mut hasher);
        no_action_ticks.min(5).hash(&mut hasher);
        hasher.finish()
    }

    #[spec("SRV-009")]
    #[test]
    fn test_same_context_different_ticks_same_hash() {
        let h1 = context_hash("action-a: OK", "", "", 3);
        let h2 = context_hash("action-a: OK", "", "", 3);
        assert_eq!(h1, h2, "identical context must produce identical hash");
    }

    #[spec("SRV-009")]
    #[test]
    fn test_different_actions_different_hash() {
        let h1 = context_hash("action-a: OK", "", "", 3);
        let h2 = context_hash("action-b: started", "", "", 3);
        assert_ne!(h1, h2);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_specialist_response_changes_hash() {
        let h1 = context_hash("action-a: OK", "", "", 5);
        let h2 = context_hash("action-a: OK", "peer-1: new recommendation", "", 5);
        assert_ne!(h1, h2, "new specialist advice must change hash");
    }

    #[spec("SRV-009")]
    #[test]
    fn test_dead_man_category_caps_at_5() {
        // Ticks 5, 6, 7... all hash the same (capped at 5)
        let h5 = context_hash("", "", "", 5);
        let h6 = context_hash("", "", "", 6);
        let h99 = context_hash("", "", "", 99);
        assert_eq!(h5, h6);
        assert_eq!(h5, h99);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_dedup_logic_skips_when_stuck() {
        let mut last_hash: u64 = 0;
        let mut consecutive_dupes: u32 = 0;
        let consecutive_no_action: u32 = 3;
        let mut executed = Vec::new();

        for cycle in 1..=10 {
            let hash = context_hash("action-a: status OK", "", "", consecutive_no_action);

            if hash == last_hash && consecutive_no_action >= 2 {
                consecutive_dupes += 1;
                if consecutive_dupes % 5 != 0 {
                    continue;
                }
            } else {
                consecutive_dupes = 0;
            }
            last_hash = hash;
            executed.push(cycle);
        }

        // Cycle 1 executes (first, no previous hash)
        // Cycles 2-5 skipped (duplicate context, no action)
        // Cycle 6 executes (every 5th allowed through)
        assert_eq!(executed, vec![1, 6]);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_dedup_resets_on_new_specialist_advice() {
        let mut last_hash: u64 = 0;
        let mut consecutive_dupes: u32 = 0;
        let consecutive_no_action: u32 = 5;
        let mut executed = Vec::new();

        let contexts: Vec<(&str, &str)> = vec![
            ("action-a: OK", ""),
            ("action-a: OK", ""),
            ("action-a: OK", ""),
            ("action-a: OK", "peer-1: new recommendation"), // new specialist advice
            ("action-a: OK", "peer-1: new recommendation"),
            ("action-a: OK", "peer-1: new recommendation"),
        ];

        for (i, (actions, specialist)) in contexts.iter().enumerate() {
            let hash = context_hash(actions, specialist, "", consecutive_no_action);
            if hash == last_hash && consecutive_no_action >= 2 {
                consecutive_dupes += 1;
                if consecutive_dupes % 5 != 0 {
                    continue;
                }
            } else {
                consecutive_dupes = 0;
            }
            last_hash = hash;
            executed.push(i);
        }

        // cycle 0: first context — executes
        // cycle 1-2: duplicate — skipped
        // cycle 3: new specialist advice — executes (reset)
        // cycle 4-5: duplicate — skipped
        assert_eq!(executed, vec![0, 3]);
    }
}

/// The A2A server serves requests it did not originate, so it must never own a
/// consent prompter: a chat manager that could ask would put the question on
/// the server's own console and park a remote client's request on it.
#[cfg(test)]
mod cloud_consent_tests {
    use super::*;
    use arkavo_test_macros::spec;

    /// Both shapes this file builds: the router-backed manager that serves real
    /// client requests, and the no-router fallback. `with_config` is the only
    /// constructor either uses, and a prompter can only arrive afterwards
    /// through `set_cloud_consent_prompt`, which appears nowhere in this crate.
    #[spec("ASTRA-004")]
    #[tokio::test]
    async fn the_server_builds_chat_managers_that_cannot_prompt() {
        // Injected availability keeps the fixture off the host's model cache.
        let router = arkavo_router::Router::new_offline()
            .await
            .expect("an offline router needs no credentials")
            .with_selector(arkavo_router::ModelSelector::with_availability(
                arkavo_router::ProviderAvailability::default(),
                false,
            ))
            .await;
        let registry = Arc::new(arkavo_mcp_tools::ToolRegistry::empty());

        let with_router = chat_session::ChatSessionManager::with_config(
            None,
            Some(Arc::new(router)),
            Some(registry),
            3600,
            BufferConfig::default(),
        );
        assert!(
            !with_router.has_cloud_consent_prompt(),
            "the manager that serves A2A clients must have no way to read the server's console"
        );
        with_router.shutdown().await;

        let fallback = chat_session::ChatSessionManager::with_config(
            None,
            None,
            None,
            3600,
            BufferConfig::default(),
        );
        assert!(
            !fallback.has_cloud_consent_prompt(),
            "the no-router fallback must not read the server's console either"
        );
        fallback.shutdown().await;
    }
}

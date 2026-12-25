use std::sync::Arc;

use tracing::{debug, error, info, warn};

use crate::server::tool_memory::ToolMemory;
use arkavo_tdf_iroh::DataRef;

mod completions;
mod cycle_prompt;
use cycle_prompt::PROACTIVE_ANALYSIS_MARKER;

/// Absolute safety limit for agent cycles to prevent runaway loops.
/// At a 5-second minimum tick interval, this allows ~6 days of continuous operation.
const MAX_AGENT_CYCLES: u64 = 100_000;

/// Configuration for the agent orchestrator loop.
///
/// Bundles all shared state that the orchestrator needs, avoiding deep
/// closure captures and making the loop testable in isolation.
pub struct AgentLoopConfig {
    pub conductor: Arc<arkavo_hrm::Conductor<arkavo_hrm::store::InMemoryTaskStore>>,
    pub router: Arc<arkavo_router::Router>,
    pub mcp_registry: Arc<arkavo_protocol::mcp_registry::McpRegistry>,
    pub agent_memory: Arc<tokio::sync::RwLock<ToolMemory>>,
    pub learning_bus: Option<Arc<super::learning_bus::LearningBus>>,
    pub mesh_state: Arc<arkavo_mcp_mesh::MeshToolsState>,
    pub compute_budget: arkavo_budget::SharedComputeBudget,
    pub model_hint: Option<arkavo_router::ModelChoice>,
    pub purpose: String,
    pub orchestrator_tick: Arc<std::sync::atomic::AtomicU64>,
    pub has_mcp_tools: bool,
    pub tool_loop_budget: Option<u32>,
    pub total_ram_bytes: u64,
    pub self_agent_id: String,
    pub commander_model: String,
    pub agent_mode: arkavo_protocol::agent_config::AgentMode,
    /// Shared flag: set true during conductor inference to gate notification handler
    pub inference_active: Arc<std::sync::atomic::AtomicBool>,
    /// Published snapshot of the ConversationWindow for @context introspection
    pub context_snapshot: Arc<tokio::sync::RwLock<Option<serde_json::Value>>>,
    /// Shared agent metadata — read each cycle for the SwarmKit grant set
    /// so the registry can be filtered after specialization (design D9).
    pub agent_metadata: Arc<tokio::sync::RwLock<crate::server::config_helpers::AgentMetadata>>,
    #[cfg(feature = "iroh")]
    pub iroh_node: Option<Arc<arkavo_tdf_iroh::IrohNode>>,
    /// Image generation and delivery, when the agent has a data plane.
    pub assets: Option<Arc<super::assets::AssetService>>,
}

// --- Registry build helpers ---

/// Build the full (unfiltered) tool registry from config sources. The
/// images generate_image starts go to `outbox`, for the cycle's reply.
async fn build_full_registry(
    config: &AgentLoopConfig,
    outbox: &Arc<arkavo_image_gen::Outbox>,
) -> arkavo_mcp_tools::ToolRegistry {
    use arkavo_mcp_tools::ToolRegistry;
    let mut registry = ToolRegistry::empty();
    if let Ok(mcp_tools) = config.mcp_registry.list_all_tools().await {
        for tool in mcp_tools {
            let tool_name = tool.name.clone();
            let bridge = super::mcp_bridge::McpBridgeTool::new(config.mcp_registry.clone(), tool);
            registry.register(&tool_name, Box::new(bridge));
        }
    }
    register_own_tools(&mut registry, &config.mesh_state);
    if let Some(assets) = &config.assets {
        assets.register_tools(&mut registry, outbox.clone());
    }
    #[cfg(feature = "iroh")]
    if let Some(ref node) = config.iroh_node {
        arkavo_mcp_tools::iroh_data::register_iroh_tools(&mut registry, node.clone());
    }
    // Agent-driven SwarmKit apply: the swarm-apply feature brings the
    // KAS-backed encryptor and the long-lived Iroh data-plane node, so staged
    // bundles stay fetchable for the agent process's lifetime.
    #[cfg(feature = "swarm-apply")]
    if let Some(ref node) = config.iroh_node {
        registry.register(
            "apply_swarmkit",
            Box::new(super::swarm_apply_tool::SwarmApplyTool::new(
                config.mesh_state.clone(),
                node.clone(),
                config.self_agent_id.clone(),
            )),
        );
    }
    registry
}

/// The tools the agent offers on its own account, beside what its MCP
/// servers and data plane bring.
fn register_own_tools(
    registry: &mut arkavo_mcp_tools::ToolRegistry,
    mesh_state: &Arc<arkavo_mcp_mesh::MeshToolsState>,
) {
    arkavo_mcp_mesh::register_tools(registry, mesh_state.clone());
    super::operator_notices::register(registry, super::operator_notices::OperatorNotices::global());
    arkavo_market::register_tools(registry);
}

/// What a role may call: its grants, and telling the operator something is
/// wrong, which every role can do (SRV-016).
fn role_grants(granted: &std::collections::HashSet<String>) -> std::collections::HashSet<String> {
    let mut granted = granted.clone();
    granted.insert(super::operator_notices::NOTIFY_OPERATOR.to_string());
    granted
}

/// Derive a registry filtered to the SwarmKit grant set.
async fn derive_filtered_registry(
    config: &AgentLoopConfig,
    outbox: &Arc<arkavo_image_gen::Outbox>,
    granted: &std::collections::HashSet<String>,
) -> Arc<arkavo_mcp_tools::ToolRegistry> {
    let mut registry = build_full_registry(config, outbox).await;
    registry.retain_granted(&role_grants(granted));
    Arc::new(registry)
}

/// The images this cycle's generate_image calls started, taken so the next
/// cycle starts with none.
fn cycle_assets(
    config: &AgentLoopConfig,
    outbox: &arkavo_image_gen::Outbox,
) -> super::assets::Assets {
    let jobs = outbox.take();
    config
        .assets
        .as_ref()
        .map_or_else(super::assets::Assets::default, |service| {
            super::assets::Assets::of(service, jobs)
        })
}

// --- Main event loop ---

/// Runs the unified agent orchestrator loop with a `tokio::select!` event loop.
///
/// Replaces the inline loop body from `a2a_server.rs` with a proper event-driven
/// architecture. A2A messages arrive via `agent_event_rx`, tick-based cycles
/// drive the orchestrator, and conversation history persists across cycles.
#[allow(clippy::too_many_lines)]
pub async fn run_agent_loop(
    config: AgentLoopConfig,
    mut agent_event_rx: tokio::sync::mpsc::Receiver<super::agent_event::AgentEvent>,
) {
    use super::agent_cycle_reply::{
        answer_waiters, drain_pending_messages, outcome_for_cycle, reject_pending,
    };
    use super::agent_event::{AgentEvent, CycleId, MessagePriority, PendingMessage};
    use std::sync::atomic::Ordering::Relaxed;

    // --- State initialization ---

    let mut cycle: u64 = 0;
    let mut consecutive_no_action_cycles: u32 = 0;
    let mut last_broadcast_cycle: u64 = 0;
    let mut consecutive_timeouts: u32 = 0;
    let mut last_cycle_prompt_hash: u64 = 0;
    let mut consecutive_duplicate_prompts: u32 = 0;

    // Token estimator: use real tokenizer when llama.cpp is available
    #[cfg(feature = "llama-cpp")]
    let estimator: Arc<dyn crate::server::token_estimator::TokenEstimator> = {
        match config.router.any_loaded_model() {
            Some(model) => Arc::new(crate::server::token_estimator::LlamaTokenEstimator::new(
                model,
            )),
            None => Arc::new(crate::server::token_estimator::MockEstimator),
        }
    };
    #[cfg(not(feature = "llama-cpp"))]
    let estimator: Arc<dyn crate::server::token_estimator::TokenEstimator> =
        Arc::new(crate::server::token_estimator::MockEstimator);

    let min_context = config.router.min_feasible_context_size();
    let mut conversation =
        crate::server::conversation_window::ConversationWindow::new(min_context, estimator);
    // A role an orchestrator assigns changes the agent's purpose while the
    // loop runs (SKD-011), so each cycle looks for a change to it. A role
    // that ends puts the agent's own purpose back.
    // A role resumed at startup is already in place when the loop starts.
    let (mut assigned_purpose, mut role_changes) = {
        let meta = config.agent_metadata.read().await;
        (meta.purpose.clone(), meta.role_changes)
    };
    let mut purpose = if assigned_purpose.is_empty() {
        config.purpose.clone()
    } else {
        assigned_purpose.clone()
    };
    conversation.set_system_message(arkavo_llm::Message::system(&purpose));
    let mut pending_messages: Vec<PendingMessage> = Vec::new();
    // Whether anything queued for the next cycle is a task someone delegated,
    // as opposed to a commander's state broadcast. Every tick empties the
    // queue, by serving it or by refusing it, so every tick takes this flag.
    let mut delegated_task_queued = false;

    // Build initial tool registry (unfiltered). Filtering by grant set is done
    // lazily on first cycle after specialization (design D9).
    // Every cycle's generate_image calls land here; the cycle's reply takes
    // them, so a reply never carries another cycle's images (ASSET-008).
    let outbox = Arc::new(arkavo_image_gen::Outbox::default());
    let full_registry = Arc::new(build_full_registry(&config, &outbox).await);
    info!(
        "Agent loop: cached {} tools for reuse across cycles",
        full_registry.list_tools().len()
    );
    let mut active_registry = full_registry.clone();
    let mut active_grant_hash: u64 = 0; // 0 = unfiltered

    // Adaptive tick interval
    let mut cycle_interval_secs: u64 = 5;
    let mut tick_interval =
        tokio::time::interval(std::time::Duration::from_secs(cycle_interval_secs));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    if config.agent_mode == arkavo_protocol::agent_config::AgentMode::Specialist {
        info!("Specialist mode: proactive advisory loop with mesh tools");
    }

    // --- Select loop ---

    loop {
        tokio::select! {
            _ = tick_interval.tick() => {
                // === TICK BRANCH: Execute one orchestrator cycle ===
                // Gate notifications for the entire cycle, not just the conductor call
                config.inference_active.store(true, std::sync::atomic::Ordering::SeqCst);
                cycle += 1;
                config.orchestrator_tick.store(cycle, Relaxed);
                let serving_delegated_task = std::mem::take(&mut delegated_task_queued);

                if cycle >= MAX_AGENT_CYCLES {
                    error!(
                        "Agent reached absolute cycle limit ({MAX_AGENT_CYCLES}), shutting down loop"
                    );
                    reject_pending(
                        &mut pending_messages,
                        CycleId(cycle),
                        "agent loop reached its cycle limit and is shutting down",
                    );
                    break;
                }

                // Requests cannot be served without an identity to serve them
                // under, and cannot be served at all once the compute budget is
                // gone. Both are terminal for anything already queued: leaving
                // it queued is what makes a requester wait on silence.
                let (assigned, changes) = {
                    let meta = config.agent_metadata.read().await;
                    (meta.purpose.clone(), meta.role_changes)
                };
                if changes != role_changes {
                    role_changes = changes;
                    conversation.clear_history();
                    config.agent_memory.write().await.reset();
                    consecutive_no_action_cycles = 0;
                    consecutive_duplicate_prompts = 0;
                    last_cycle_prompt_hash = 0;
                    info!("Role changed: conversation and tool memory cleared");
                }
                if assigned != assigned_purpose {
                    purpose = if assigned.is_empty() {
                        config.purpose.clone()
                    } else {
                        assigned.clone()
                    };
                    assigned_purpose = assigned;
                    conversation.set_system_message(arkavo_llm::Message::system(&purpose));
                    info!("Purpose changed with this agent's role; system prompt updated");
                }
                if purpose.is_empty() {
                    reject_pending(
                        &mut pending_messages,
                        CycleId(cycle),
                        "agent has no configured purpose",
                    );
                    continue;
                }

                // 1. Budget gate (specialists only)
                if !config.has_mcp_tools {
                    let budget = config.compute_budget.read().await;
                    let snapshot = budget.snapshot();
                    if !snapshot.has_remaining {
                        drop(budget);
                        // Refusing a requester is the anomaly; an idle
                        // agent with no budget left is not (#759).
                        if !pending_messages.is_empty() {
                            super::operator_notices::OperatorNotices::global().raise(
                                super::operator_notices::Anomaly {
                                    key: "compute-budget-exhausted".into(),
                                    severity: arkavo_protocol::operator_notice::NoticeSeverity::Warning,
                                    title: "Compute budget spent".into(),
                                    text: "Requests to this agent are refused until its compute budget refreshes.".into(),
                                    focus: Some(arkavo_protocol::operator_notice::NoticeFocus {
                                        view: "budget".into(),
                                        agent: None,
                                        task: None,
                                    }),
                                    details: vec![super::operator_notices::detail(
                                        "Refused",
                                        format!("{} request(s)", pending_messages.len()),
                                    )],
                                },
                            );
                        }
                        reject_pending(
                            &mut pending_messages,
                            CycleId(cycle),
                            "compute budget exhausted",
                        );
                        continue;
                    }
                }

                // 1b. Re-derive the registry to the agent's granted tool set when
                // specialization has set/changed it. Memoized on a grant hash so
                // this is not per-cycle work when the set hasn't changed.
                let (granted_set, specialized): (std::collections::HashSet<String>, bool) = {
                    let meta = config.agent_metadata.read().await;
                    (meta.granted_tools.iter().cloned().collect(), meta.specialized)
                };
                let grant_hash = {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    // Sort names for deterministic hash regardless of HashSet order
                    let mut names: Vec<&str> = granted_set.iter().map(String::as_str).collect();
                    names.sort_unstable();
                    for name in &names {
                        name.hash(&mut h);
                    }
                    h.finish()
                };
                if specialized && grant_hash != active_grant_hash {
                    active_registry =
                        derive_filtered_registry(&config, &outbox, &granted_set).await;
                    active_grant_hash = grant_hash;
                    info!(
                        granted = granted_set.len(),
                        tools = active_registry.list_tools().len(),
                        "Specialized: registry filtered to granted tool set"
                    );
                } else if !specialized && active_grant_hash != 0 {
                    // Released: the agent has every tool again.
                    active_registry = full_registry.clone();
                    active_grant_hash = 0;
                    info!("Released: registry restored to every tool");
                }

                // 2. Drain gossip completions into specialist_context
                if let Some(ref bus) = config.learning_bus {
                    for notice in bus.drain_task_completions().await {
                        completions::accept_pushed(&config.mesh_state, notice).await;
                    }
                }

                let completed = config.mesh_state.collect_completed().await;

                for c in &completed {
                    if let Some(ref snap) = c.budget_snapshot
                        && (snap.status == "exhausted" || snap.status == "passive")
                    {
                        info!(
                            agent_id = %c.agent_id,
                            status = %snap.status,
                            remaining_inferences = snap.remaining_inferences,
                            "Specialist budget {} — skipping broadcast this cycle",
                            snap.status
                        );
                    }
                }

                let specialist_context = if completed.is_empty() {
                    String::new()
                } else {
                    use std::fmt::Write as _;
                    let mut ctx =
                        String::from("\n\n## Specialist Responses (ready — EXECUTE these now)\n");
                    for c in &completed {
                        let _ = write!(
                            ctx,
                            "### From {} specialist ({}ms):\n{}\n\n",
                            c.agent_id, c.response_latency_ms, c.response
                        );
                    }
                    ctx.push_str(
                        "IMPORTANT: The above specialist advice is ready. \
                         Skip CONSULT/MONITOR steps and go straight to EXECUTE \
                         Execute the recommended actions NOW.\n",
                    );
                    info!(
                        "Injecting {} specialist response(s) into cycle prompt",
                        completed.len()
                    );
                    ctx
                };

                // 3. Drain pending_messages into message block + send CycleReceipts.
                // The outcome channels stay open until this cycle ends: whatever
                // happens next, these requesters get an answer.
                let drained = drain_pending_messages(&mut pending_messages, CycleId(cycle));
                let message_block = drained.block;
                let cycle_waiters = drained.waiters;
                let served_requester = !cycle_waiters.is_empty();
                for (sender, receipt) in drained.receipts {
                    let _ = sender.send(receipt);
                }

                // 4. Build control signals from ToolMemory (Phase 3: control-signals-only)
                let memory_guard = config.agent_memory.read().await;
                let control_signals = memory_guard.format_control_signals();
                let memory_entry_count = memory_guard.entry_count();
                // Baseline for "did *this* cycle run any tools", read again after
                // the cycle. ToolMemory spans cycles, so its summary only stands
                // in as this cycle's answer when the count moved.
                let tools_recorded_before = memory_guard.total_recorded();
                drop(memory_guard);
                if let Some(ref signals) = control_signals {
                    info!(
                        memory_entries = memory_entry_count,
                        signals_len = signals.len(),
                        "ToolMemory control signals for cycle {cycle}"
                    );
                }

                // 5. Assemble cycle prompt
                let pushed_to_act = cycle_prompt::dead_man_switch_applies(&config.agent_mode);
                let dead_man_warning = match consecutive_no_action_cycles {
                    _ if !pushed_to_act => String::new(),
                    3..=4 => "\n\nWARNING: You have NOT taken any action for 3 cycles. \
                              You MUST take an action NOW. \
                              Pick the most urgent alert and act on it.\n"
                        .to_string(),
                    5.. => {
                        let mem_guard = config.agent_memory.read().await;
                        let recent_types = mem_guard.recent_action_types();
                        drop(mem_guard);
                        let avoid = if recent_types.is_empty() {
                            String::new()
                        } else {
                            format!(
                                " You have been repeating: {}. Try a DIFFERENT action type.",
                                recent_types.join(", ")
                            )
                        };
                        format!(
                            "\n\nCRITICAL: You have NOT acted for {consecutive_no_action_cycles}+ cycles.{avoid} \
                             Do NOT think or reason. Skip any thought blocks. \
                             Immediately call ONE tool with concrete parameters.\n"
                        )
                    }
                    _ => String::new(),
                };

                let cycle_prompt = cycle_prompt::assemble(&cycle_prompt::CycleInputs {
                    specialist_context: &specialist_context,
                    dead_man_warning: &dead_man_warning,
                    message_block: &message_block,
                    has_mcp_tools: config.has_mcp_tools,
                    serving_delegated_task,
                });

                // Skip empty cycles — "Continue." with no new information just
                // burns inference. Wait for incoming messages or state
                // broadcasts from the orchestrator.
                if cycle_prompt::is_idle(
                    &config.agent_mode,
                    config.has_mcp_tools,
                    cycle,
                    &cycle_prompt,
                    !cycle_waiters.is_empty(),
                ) {
                    info!(
                        "Agent cycle {cycle}: skipping empty specialist cycle (no incoming state)"
                    );
                    continue;
                }

                // 6. Duplicate prompt detection
                let prompt_hash = {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    specialist_context.hash(&mut hasher);
                    control_signals.hash(&mut hasher);
                    message_block.hash(&mut hasher);
                    consecutive_no_action_cycles.min(5).hash(&mut hasher);
                    hasher.finish()
                };
                if prompt_hash == last_cycle_prompt_hash
                    && consecutive_no_action_cycles >= 2
                    && cycle_waiters.is_empty()
                {
                    consecutive_duplicate_prompts += 1;
                    if !consecutive_duplicate_prompts.is_multiple_of(5) {
                        info!(
                            "Agent cycle {cycle}: skipping duplicate prompt \
                             ({consecutive_duplicate_prompts} consecutive, \
                             no action for {consecutive_no_action_cycles} cycles)"
                        );
                        continue;
                    }
                } else {
                    consecutive_duplicate_prompts = 0;
                }
                last_cycle_prompt_hash = prompt_hash;

                // 7. Push user message to ConversationWindow (unconditionally)
                conversation.push(arkavo_llm::Message::user(&cycle_prompt));

                // 8. Build messages via conversation.build_messages()
                let messages = conversation
                    .build_messages(control_signals.as_deref());

                info!(
                    "Agent cycle {cycle}: executing (history_len={})",
                    conversation.history_len()
                );
                let start = std::time::Instant::now();

                // 9. Execute via conductor with Some(messages)
                let tool_loop_budget = if config.has_mcp_tools {
                    None
                } else {
                    Some(&config.compute_budget)
                };
                let granted_opt: Option<&std::collections::HashSet<String>> =
                    if !specialized { None } else { Some(&granted_set) };
                // Boxed so the loop's own future stays small enough for its
                // caller to hold: the conductor's future is large, and each
                // branch below would otherwise store it inline.
                let conductor_cycle = Box::pin(super::conductor::execute_with_conductor_and_learning(
                    &config.conductor,
                    &config.router,
                    &config.mcp_registry,
                    cycle_prompt.clone(),
                    None,
                    None,
                    config.learning_bus.as_ref(),
                    Some(&config.agent_memory),
                    Some(purpose.as_str()), // in messages too, but needed for classification_content hint
                    Some(&config.mesh_state),
                    config.model_hint.as_ref(),
                    None,
                    tool_loop_budget,
                    Some(messages),
                    true, // skip complexity — orchestrator cycles are always single tasks
                    Some(active_registry.clone()),
                    granted_opt,
                    #[cfg(feature = "iroh")]
                    config.iroh_node.as_ref(),
                ));
                // A requester's cycle ends on the model's text. Only a cycle
                // nobody asked for is pushed on toward a tool call.
                let cycle_result = if cycle_waiters.is_empty() {
                    conductor_cycle.await
                } else {
                    super::conductor_parallel::for_requester(conductor_cycle).await
                };
                match cycle_result {
                    Ok(result) => {
                        let elapsed = start.elapsed();

                        // 10. Push assistant response (on success only)
                        // When the conductor returns empty text (tool-only response),
                        // build a summary from ToolMemory so the ConversationWindow
                        // retains what happened — enabling cross-cycle planning.
                        let (assistant_content, ran_tools_this_cycle) = {
                            let mem = config.agent_memory.read().await;
                            let ran = mem.total_recorded() > tools_recorded_before;
                            let content = if result.is_empty() {
                                mem.format_recent_for_context().unwrap_or_default()
                            } else {
                                result.clone()
                            };
                            (content, ran)
                        };
                        // The requester gets the assistant text, or the same
                        // tool-activity summary the window records when the
                        // model answered with tool calls only. That summary
                        // covers earlier cycles too, so it is only an answer
                        // when this cycle actually ran tools; otherwise the
                        // cycle had nothing to show and says so.
                        let cycle_answer = if result.is_empty() && !ran_tools_this_cycle {
                            String::new()
                        } else {
                            assistant_content.clone()
                        };
                        conversation
                            .push(arkavo_llm::Message::assistant(&assistant_content));

                        // Update context snapshot for @context introspection
                        {
                            let snapshot = conversation.snapshot_messages();
                            let total_tokens = conversation.total_tokens_est();
                            let budget_tokens = conversation.budget_tokens();
                            let json = serde_json::json!({
                                "cycle": cycle,
                                "totalTokens": total_tokens,
                                "budgetTokens": budget_tokens,
                                "messages": snapshot,
                            });
                            *config.context_snapshot.write().await = Some(json);
                        }

                        // 11. Update timeout/action tracking
                        let memory_guard = config.agent_memory.read().await;
                        let had_action = memory_guard.had_meaningful_action();

                        // 13. State broadcast every 3 cycles
                        if cycle - last_broadcast_cycle >= 3 {
                            let mesh = config.mesh_state.clone();
                            let data = memory_guard
                                .last_observe_full()
                                .map(|v| v.to_string())
                                .unwrap_or_default();
                            let cmd_model = config.commander_model.clone();
                            let own_id = config.self_agent_id.clone();
                            let total_ram = config.total_ram_bytes;
                            #[cfg(feature = "iroh")]
                            let iroh_for_broadcast = config.iroh_node.clone();
                            tokio::spawn(async move {
                                mesh.discover_peers().await;
                                let peer_count = mesh.agent_addresses.read().await.len();
                                info!(
                                    peer_count,
                                    data_len = data.len(),
                                    "Broadcast check: peers={peer_count}, data_len={}",
                                    data.len()
                                );
                                let per_agent_bytes = compute_per_agent_bytes_static(
                                    total_ram,
                                    &cmd_model,
                                    peer_count,
                                );
                                if !data.is_empty() {
                                    #[cfg(feature = "iroh")]
                                    let reference = if data.len() > 4000 {
                                        stage_on_iroh(iroh_for_broadcast.as_ref(), &data).await
                                    } else {
                                        None
                                    };
                                    #[cfg(not(feature = "iroh"))]
                                    let reference: Option<DataRef> = None;

                                    broadcast_state_to_peers(
                                        &mesh,
                                        &data,
                                        per_agent_bytes,
                                        &own_id,
                                        reference.as_ref(),
                                    )
                                    .await;
                                } else {
                                    info!("No observation data — refreshing budgets only");
                                    refresh_specialist_budgets(&mesh, per_agent_bytes, &own_id)
                                        .await;
                                }
                            });
                            last_broadcast_cycle = cycle;
                        }
                        drop(memory_guard);

                        consecutive_no_action_cycles = cycle_prompt::idle_streak(
                            consecutive_no_action_cycles,
                            had_action,
                            pushed_to_act,
                            served_requester,
                        );
                        if consecutive_no_action_cycles == 0 {
                            consecutive_duplicate_prompts = 0;
                        } else if consecutive_no_action_cycles >= 3 {
                            warn!(
                                "Dead-man's switch: {} consecutive ticks without meaningful action",
                                consecutive_no_action_cycles
                            );
                        }

                        // 12. Degenerate reset (8+ no-action cycles)
                        if consecutive_no_action_cycles >= 8 {
                            warn!(
                                "Context reset: {} ticks without action — clearing short-term memory",
                                consecutive_no_action_cycles
                            );
                            let mut mem = config.agent_memory.write().await;
                            mem.clear();
                            drop(mem);
                            conversation.clear_history();
                            conversation
                                .set_system_message(arkavo_llm::Message::system(&purpose));
                            consecutive_no_action_cycles = 0;
                            consecutive_duplicate_prompts = 0;

                            if let Some(ref bus) = config.learning_bus {
                                bus.add_fast_lesson(
                                    "orchestrator",
                                    "8 consecutive ticks produced no meaningful action. \
                                     The conversation context may be stale. On the next cycle, \
                                     observe the current state first, \
                                     then pick ONE concrete action from the most urgent need.",
                                )
                                .await;
                            }
                        }

                        // Adaptive cycle interval
                        let elapsed_secs = elapsed.as_secs();
                        if elapsed_secs >= 60 {
                            consecutive_timeouts += 1;
                        } else if elapsed_secs >= 30 {
                            consecutive_timeouts = consecutive_timeouts.saturating_sub(1);
                        } else {
                            consecutive_timeouts = 0;
                        }

                        info!(
                            "Agent cycle {cycle} completed in {:.1}s: {} chars",
                            elapsed.as_secs_f64(),
                            result.len(),
                        );
                        answer_waiters(
                            cycle_waiters,
                            &outcome_for_cycle(&Ok(cycle_answer), cycle_assets(&config, &outbox)),
                        );
                    }
                    Err(e) => {
                        // User msg already pushed (step 7), no assistant response
                        if pushed_to_act {
                            consecutive_no_action_cycles += 1;
                        }
                        consecutive_timeouts += 1;
                        warn!("Agent cycle {cycle} failed: {e}");
                        answer_waiters(
                            cycle_waiters,
                            &outcome_for_cycle(&Err(e), cycle_assets(&config, &outbox)),
                        );
                    }
                }
                config.inference_active.store(false, std::sync::atomic::Ordering::SeqCst);

                // 14. Update adaptive interval (only when changed)
                let new_interval = match consecutive_timeouts {
                    0 => 5,
                    1 => 15,
                    2 => 30,
                    _ => 60,
                };
                if new_interval != cycle_interval_secs {
                    cycle_interval_secs = new_interval;
                    tick_interval =
                        tokio::time::interval(std::time::Duration::from_secs(cycle_interval_secs));
                    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                }
                info!(consecutive_timeouts, cycle_interval_secs, "Next cycle interval");
            }
            Some(event) = agent_event_rx.recv() => {
                // === EVENT BRANCH: Route incoming messages to pending_messages ===
                match event {
                    AgentEvent::IncomingMessage {
                        sender,
                        content,
                        task_id,
                        correlation_id,
                        reply,
                        outcome,
                    } => {
                        delegated_task_queued |= !cycle_prompt::is_proactive_advisory(&content);
                        pending_messages.push(PendingMessage {
                            content: format!(
                                "[msg correlation_id={} from={}] {}",
                                correlation_id.0, sender, content
                            ),
                            task_id: Some(task_id),
                            correlation_id,
                            reply: Some(reply),
                            outcome: Some(outcome),
                            priority: MessagePriority::Normal,
                        });
                        tick_interval.reset();
                    }
                    AgentEvent::HumanOverride {
                        instruction,
                        correlation_id,
                        reply,
                        outcome,
                    } => {
                        delegated_task_queued = true;
                        pending_messages.insert(
                            0,
                            PendingMessage {
                                content: format!(
                                    "[msg correlation_id={} from=human] {}",
                                    correlation_id.0, instruction
                                ),
                                task_id: None,
                                correlation_id,
                                reply: Some(reply),
                                outcome: Some(outcome),
                                priority: MessagePriority::Override,
                            },
                        );
                        tick_interval.reset();
                    }
                    AgentEvent::Notification {
                        server,
                        event_data,
                        correlation_id,
                    } => {
                        pending_messages.push(PendingMessage {
                            content: format!("[event from={server}] {event_data}"),
                            task_id: None,
                            correlation_id,
                            reply: None,
                            // Push notifications have no requester to answer.
                            outcome: None,
                            priority: MessagePriority::Normal,
                        });
                        // Don't reset tick — let events accumulate and coalesce
                    }
                    AgentEvent::Shutdown => {
                        reject_pending(
                            &mut pending_messages,
                            CycleId(cycle),
                            "agent loop is shutting down",
                        );
                        break;
                    }
                }
            }
        }
    }
    // The channel receivers outlive this loop, so anything still queued has to
    // be refused here rather than dropped without a word.
    reject_pending(
        &mut pending_messages,
        CycleId(cycle),
        "agent loop exited before serving this message",
    );
    info!("Agent loop exiting");
}

// --- Urgency detection ---

/// Detect urgency level from game state observation text.
///
/// Tries structured JSON first (looks for an `alerts` array), then falls back
/// to keyword frequency scanning for threat-related terms.
pub(super) fn detect_urgency(observe_data: &str) -> arkavo_budget::UrgencyLevel {
    use arkavo_budget::UrgencyLevel;

    if let Ok(v) = serde_json::from_str::<serde_json::Value>(observe_data)
        && let Some(alerts) = v.pointer("/alerts").and_then(|a| a.as_array())
    {
        return match alerts.len() {
            0..=1 => UrgencyLevel::Low,
            2..=4 => UrgencyLevel::Medium,
            5..=9 => UrgencyLevel::High,
            _ => UrgencyLevel::Critical,
        };
    }

    let lower = observe_data.to_lowercase();
    let count: usize = [
        "raid", "attack", "threat", "alert", "fire", "bleed", "danger",
    ]
    .iter()
    .map(|kw| lower.matches(kw).count())
    .sum();
    match count {
        0..=1 => UrgencyLevel::Low,
        2..=4 => UrgencyLevel::Medium,
        5..=9 => UrgencyLevel::High,
        _ => UrgencyLevel::Critical,
    }
}

/// Compact a large observation for broadcast to peers.
///
/// Generic strategy: if the JSON has a "Delta" key (changes since last state),
/// extract only that. Otherwise truncate to `max_chars`. Domain-specific
/// filtering is the specialist's job via its own system prompt.
pub(super) fn compact_observation(obs: &str, max_chars: usize) -> String {
    if obs.len() <= max_chars {
        return obs.to_string();
    }
    // Prefer the Delta section — it contains only what changed
    if let Some(delta_start) = obs.find("\"Delta\":{") {
        let subset = &obs[delta_start..];
        if let Some(end) = super::conductor_tool_loop::find_matching_brace(subset) {
            let delta = &subset[..=end];
            if delta.len() <= max_chars {
                return format!("{{{delta}}}");
            }
        }
    }
    // Fallback: truncate with a note. An observation is JSON built from tool
    // output and can end anywhere in a UTF-8 scalar.
    let cut = max_chars.saturating_sub(30);
    format!(
        "{}...(truncated {} bytes)",
        arkavo_llm::char_boundary_prefix(obs, cut),
        obs.len()
    )
}

// --- Peer state broadcast ---

/// Compute per-agent memory budget from total system RAM.
///
/// Reserves 8GB for the OS and subtracts the commander's model weight,
/// then divides evenly among specialists. Returns at least 512MB.
pub(super) fn compute_per_agent_bytes_static(
    total_ram: u64,
    commander_model: &str,
    count: usize,
) -> u64 {
    const OS_RESERVE: u64 = 8 * 1024 * 1024 * 1024; // 8 GB
    const FLOOR: u64 = 512 * 1024 * 1024; // 512 MB min
    let commander_bytes = arkavo_router::ModelChoice::from_name(commander_model)
        .map(|m| m.size_bytes())
        .unwrap_or(0);
    let available = total_ram
        .saturating_sub(OS_RESERVE)
        .saturating_sub(commander_bytes);
    if count == 0 {
        return available.max(FLOOR);
    }
    (available / count as u64).max(FLOOR)
}

/// Refresh specialist budgets without sending observation data.
///
/// Called when the commander hasn't produced a game observation yet but specialists
/// need their budgets refreshed to avoid staying passive indefinitely.
pub(super) async fn refresh_specialist_budgets(
    mesh_state: &Arc<arkavo_mcp_mesh::MeshToolsState>,
    per_agent_bytes: u64,
    self_agent_id: &str,
) {
    let peer_ids: Vec<String> = mesh_state
        .agent_addresses
        .read()
        .await
        .keys()
        .filter(|id| id.as_str() != self_agent_id)
        .cloned()
        .collect();

    if peer_ids.is_empty() {
        return;
    }

    for agent_id in &peer_ids {
        let pending = mesh_state
            .pending_delegations
            .read()
            .await
            .iter()
            .filter(|d| d.agent_id == *agent_id)
            .count() as u32;
        let allocation = arkavo_budget::BudgetPolicy::allocate(
            arkavo_budget::UrgencyLevel::Low,
            pending,
            per_agent_bytes,
        );
        // Only propagate budget allocation — no LLM work needed when no game state exists
        match send_advisory_task(mesh_state, agent_id, "", Some(&allocation)).await {
            Ok(_) => info!(
                max_inferences = allocation.max_inferences,
                max_memory_mb = allocation.max_memory_bytes / (1024 * 1024),
                per_agent_bytes,
                "Budget refreshed for {agent_id}"
            ),
            Err(e) => warn!("Could not reach {agent_id}: {e}"),
        }
    }
}

/// How long a broadcast state stays fetchable: specialists fetch it in
/// their next cycle, and a newer broadcast supersedes it within minutes.
#[cfg(feature = "iroh")]
const BROADCAST_RETENTION: std::time::Duration = std::time::Duration::from_mins(10);

/// Stage state on the Iroh data plane for peers to fetch by reference.
#[cfg(feature = "iroh")]
pub(super) async fn stage_on_iroh(
    iroh_node: Option<&Arc<arkavo_tdf_iroh::IrohNode>>,
    data: &str,
) -> Option<DataRef> {
    let node = iroh_node?;
    let transport = arkavo_tdf_iroh::IrohTransport::new(node.clone());
    match transport
        .stage_ref(
            "state",
            "text/plain; charset=utf-8",
            data.as_bytes(),
            BROADCAST_RETENTION,
        )
        .await
    {
        Ok(reference) => {
            info!(
                data_len = data.len(),
                ticket_len = reference.ticket.len(),
                "Staged data on Iroh for P2P fetch"
            );
            Some(reference)
        }
        Err(e) => {
            warn!("Iroh stage failed, falling back to A2A: {e}");
            None
        }
    }
}

/// The advisory task a specialist gets for `observation`: its summary, and
/// the reference to the full state when it was staged.
fn advisory_task(observation: &str, reference: Option<&DataRef>) -> String {
    let compacted = compact_observation(observation, 2000);
    match reference.and_then(|r| serde_json::to_string(r).ok()) {
        Some(reference) => format!(
            "{PROACTIVE_ANALYSIS_MARKER} — Full state available via Iroh P2P.\n\
             Call iroh_fetch with these arguments to get the full data: \
             {{\"reference\": {reference}}}\n\n\
             Summary: {compacted}\n\n\
             Respond with urgent action recommendations ONLY if you see \
             problems in your domain. If everything looks fine, respond \
             with 'No issues detected.'"
        ),
        None => format!(
            "{PROACTIVE_ANALYSIS_MARKER} — Review this state update and respond \
             with urgent action recommendations ONLY if you see problems \
             in your domain of expertise.\n\
             If everything looks fine, respond with 'No issues detected.'\n\n\
             {compacted}"
        ),
    }
}

/// Broadcast observation state to all discovered peer agents for proactive analysis.
///
/// Computes per-specialist budget allocations dynamically based on game urgency
/// and each specialist's pending task backlog.
pub(super) async fn broadcast_state_to_peers(
    mesh_state: &Arc<arkavo_mcp_mesh::MeshToolsState>,
    observation: &str,
    per_agent_bytes: u64,
    self_agent_id: &str,
    reference: Option<&DataRef>,
) {
    let peer_ids: Vec<String> = mesh_state
        .agent_addresses
        .read()
        .await
        .keys()
        .filter(|id| id.as_str() != self_agent_id)
        .cloned()
        .collect();

    if peer_ids.is_empty() {
        let all_ids: Vec<String> = mesh_state
            .agent_addresses
            .read()
            .await
            .keys()
            .cloned()
            .collect();
        warn!(
            self_id = %self_agent_id,
            all_agents = ?all_ids,
            "No peers to broadcast to (all filtered as self)"
        );
        return;
    }

    info!(peer_count = peer_ids.len(), peers = ?peer_ids, "Broadcasting state to specialists");

    let urgency = detect_urgency(observation);
    let task = advisory_task(observation, reference);

    for agent_id in &peer_ids {
        let pending = mesh_state
            .pending_delegations
            .read()
            .await
            .iter()
            .filter(|d| d.agent_id == *agent_id)
            .count() as u32;

        // Back off if specialist already has pending work — don't pile on tasks
        if pending >= 2 {
            info!(
                agent_id = %agent_id,
                pending,
                "Skipping broadcast to {agent_id} — already has {pending} pending tasks"
            );
            continue;
        }

        let allocation = arkavo_budget::BudgetPolicy::allocate(urgency, pending, per_agent_bytes);
        match send_advisory_task(mesh_state, agent_id, &task, Some(&allocation)).await {
            Ok(_) => info!(
                ?urgency,
                pending,
                max_inferences = allocation.max_inferences,
                ttl_secs = allocation.ttl_secs,
                "Budget allocated to {agent_id}"
            ),
            Err(e) => warn!("Could not reach {agent_id}: {e}"),
        }
    }
}

/// Send an advisory task to a specialist via message/send RPC.
///
/// Lightweight — short timeout, no retries. Tracks PendingDelegation
/// so `collect_completed()` picks up the response.
pub(super) async fn send_advisory_task(
    mesh_state: &Arc<arkavo_mcp_mesh::MeshToolsState>,
    agent_id: &str,
    task: &str,
    budget_allocation: Option<&arkavo_budget::BudgetAllocation>,
) -> std::result::Result<(), String> {
    use arkavo_protocol::transport::TlsConfig;
    use arkavo_protocol::types::{Message, MessagePart, MessageSendRequest, MessageSendResponse};
    use arkavo_protocol::{
        A2aEndpoint, A2aRequest, A2aResponse, A2aTransport, HttpTransport, TransportConfig,
    };

    // Empty task = budget-only refresh. Skip the RPC call that would trigger
    // idle LLM inference on the specialist side.
    if task.is_empty() {
        debug!(agent_id, "Budget-only refresh — no task content to send");
        return Ok(());
    }

    let address = {
        let addrs = mesh_state.agent_addresses.read().await;
        addrs.get(agent_id).cloned()
    };
    let address = match address {
        Some(a) => a,
        None => return Err(format!("Agent {agent_id} not discovered")),
    };

    let transport_config = TransportConfig {
        timeout_ms: 10000,
        max_retries: 0,
        tls_config: TlsConfig {
            require_tls: false,
            ..Default::default()
        },
        ..Default::default()
    };

    let transport = Arc::new(HttpTransport::new(transport_config).map_err(|e| e.to_string())?);

    let endpoint = A2aEndpoint {
        url: address.clone(),
        agent_id: agent_id.to_string(),
        public_key: None,
    };

    transport
        .connect(&endpoint)
        .await
        .map_err(|e| e.to_string())?;

    let mut meta = serde_json::json!({
        "source": "state_broadcast",
        "task_type": "advisory"
    });
    if let Some(alloc) = budget_allocation {
        meta["budget_allocation"] = serde_json::to_value(alloc).unwrap_or_default();
    }

    let message = Message {
        parts: vec![MessagePart::Text {
            content: task.to_string(),
        }],
        metadata: Some(meta),
    };

    let send_request = MessageSendRequest {
        message,
        task_id: None,
    };

    let rpc_request = A2aRequest::new("message/send", serde_json::json!([send_request]));

    let response = transport
        .send_request(rpc_request)
        .await
        .map_err(|e| e.to_string())?;
    let _ = transport.close().await;

    match response {
        A2aResponse::Success { result, .. } => {
            let send_response: MessageSendResponse =
                serde_json::from_value(result).map_err(|e| e.to_string())?;

            if !send_response.task_id.is_empty() {
                mesh_state.pending_delegations.write().await.push(
                    arkavo_mcp_mesh::PendingDelegation {
                        task_id: send_response.task_id,
                        agent_id: agent_id.to_string(),
                        address,
                        sent_at: std::time::Instant::now(),
                    },
                );
            }
            Ok(())
        }
        A2aResponse::Error { error, .. } => Err(format!("{}: {}", error.code, error.message)),
    }
}

#[cfg(test)]
mod broadcast_tests {
    use super::*;
    use arkavo_test_macros::spec;

    #[spec("SRV-005")]
    #[tokio::test]
    async fn test_broadcast_skips_when_no_peers() {
        let mesh = Arc::new(arkavo_mcp_mesh::MeshToolsState::new());
        broadcast_state_to_peers(&mesh, r#"{"data":"test"}"#, 0, "self", None).await;
        assert!(mesh.pending_delegations.read().await.is_empty());
    }

    #[spec("SRV-005")]
    #[tokio::test]
    async fn test_broadcast_creates_task_per_peer() {
        let mesh = Arc::new(arkavo_mcp_mesh::MeshToolsState::new());
        mesh.agent_addresses
            .write()
            .await
            .insert("peer-a".to_string(), "http://127.0.0.1:19999".to_string());
        mesh.agent_addresses
            .write()
            .await
            .insert("peer-b".to_string(), "http://127.0.0.1:19998".to_string());

        broadcast_state_to_peers(&mesh, r#"{"state":"test"}"#, 0, "self", None).await;
        assert!(mesh.pending_delegations.read().await.is_empty());
    }

    /// SRV-013: a staged state reaches specialists as the iroh_fetch
    /// arguments carrying its reference, next to the summary.
    #[spec("SRV-013")]
    #[test]
    fn test_advisory_task_carries_the_reference() {
        let reference = DataRef {
            name: "state".to_string(),
            ticket: "blobticket".to_string(),
            content_hash: "a".repeat(64),
            size: 5000,
            media_type: "text/plain; charset=utf-8".to_string(),
        };
        let task = advisory_task("hp: 3/10", Some(&reference));
        let args = task
            .split("full data: ")
            .nth(1)
            .and_then(|rest| rest.lines().next())
            .unwrap();
        let args: serde_json::Value = serde_json::from_str(args).unwrap();
        assert_eq!(
            serde_json::from_value::<DataRef>(args["reference"].clone()).unwrap(),
            reference
        );
        assert!(task.contains("Summary: hp: 3/10"), "{task}");
        assert!(!advisory_task("hp: 3/10", None).contains("iroh_fetch"));
    }

    /// SRV-013: the full state is staged as a reference that fetches it
    /// back; with no data-plane node there is nothing to stage.
    #[cfg(feature = "iroh")]
    #[spec("SRV-013")]
    #[tokio::test]
    async fn test_stage_on_iroh_hands_out_a_reference() {
        let state = "x".repeat(5000);
        assert!(stage_on_iroh(None, &state).await.is_none());

        let node = arkavo_tdf_iroh::IrohNode::memory().await.unwrap();
        let reference = stage_on_iroh(Some(&node), &state).await.unwrap();
        assert_eq!(reference.name, "state");
        assert_eq!(reference.size, 5000);
        assert_eq!(reference.media_type, "text/plain; charset=utf-8");
        let transport = arkavo_tdf_iroh::IrohTransport::new(node.clone());
        let fetched = transport
            .fetch_ref(&reference, arkavo_tdf_iroh::FetchPolicy::default())
            .await
            .unwrap();
        assert_eq!(fetched, state.as_bytes());
        node.stop().await.unwrap();
    }

    #[spec("SRV-001")]
    #[test]
    fn test_dynamic_memory_128gb_3_specialists() {
        let total_ram = 128 * 1024 * 1024 * 1024_u64; // 128 GB
        let commander_size = arkavo_router::ModelChoice::from_name("glm-4.7-flash")
            .unwrap()
            .size_bytes(); // ~20 billion bytes
        let per_agent = compute_per_agent_bytes_static(total_ram, "glm-4.7-flash", 3);
        let os_reserve = 8 * 1024 * 1024 * 1024_u64;
        let expected = (total_ram - os_reserve - commander_size) / 3;
        assert_eq!(per_agent, expected);
        // Must be well above the 512MB floor (~37 GB)
        assert!(per_agent > 30 * 1024 * 1024 * 1024);
    }

    #[spec("SRV-001")]
    #[test]
    fn test_dynamic_memory_floor_enforced() {
        // Tiny system: 4 GB total, large commander model, many specialists
        let total_ram = 4 * 1024 * 1024 * 1024_u64;
        let per_agent = compute_per_agent_bytes_static(total_ram, "glm-4.7-flash", 10);
        // Should hit the 512MB floor
        assert_eq!(per_agent, 512 * 1024 * 1024);
    }
}

#[cfg(test)]
mod urgency_tests {
    use super::*;
    use arkavo_budget::UrgencyLevel;
    use arkavo_test_macros::spec;

    #[spec("SRV-009")]
    #[test]
    fn test_detect_urgency_json_alerts_low() {
        let data = r#"{"alerts":[],"colonists":[{"name":"Jess"}]}"#;
        assert_eq!(detect_urgency(data), UrgencyLevel::Low);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_detect_urgency_json_alerts_medium() {
        let data = r#"{"alerts":["cold snap","food shortage","crop blight"]}"#;
        assert_eq!(detect_urgency(data), UrgencyLevel::Medium);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_detect_urgency_json_alerts_high() {
        let data = r#"{"alerts":["a","b","c","d","e","f","g"]}"#;
        assert_eq!(detect_urgency(data), UrgencyLevel::High);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_detect_urgency_json_alerts_critical() {
        let alerts: Vec<String> = (0..12).map(|i| format!("alert_{i}")).collect();
        let data = serde_json::json!({"alerts": alerts}).to_string();
        assert_eq!(detect_urgency(&data), UrgencyLevel::Critical);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_detect_urgency_keyword_fallback() {
        let data = "Colony is under raid! Attack from the north. Fire in storage.";
        assert_eq!(detect_urgency(data), UrgencyLevel::Medium);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_detect_urgency_no_threats() {
        let data = "All colonists are happy. Resources are plentiful.";
        assert_eq!(detect_urgency(data), UrgencyLevel::Low);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_detect_urgency_keyword_critical() {
        let data = "raid attack threat alert fire bleed danger raid attack threat alert";
        assert_eq!(detect_urgency(data), UrgencyLevel::Critical);
    }

    #[spec("SRV-009")]
    #[test]
    fn test_detect_urgency_json_without_alerts_key() {
        let data = r#"{"colonists":3,"resources":{"wood":50}}"#;
        assert_eq!(detect_urgency(data), UrgencyLevel::Low);
    }

    /// The truncating fallback runs on arbitrary tool output, which can end
    /// anywhere in a UTF-8 scalar.
    #[test]
    fn compact_observation_is_safe_for_multibyte_text() {
        let compacted = compact_observation(&"界".repeat(200), 130);
        // The note reserves 30 bytes, so 100 remain: 33 whole three-byte scalars.
        assert_eq!(compacted.matches('界').count(), 33);
        assert!(compacted.ends_with("...(truncated 600 bytes)"));
        assert_eq!(compact_observation("small", 130), "small");
    }
}

#[cfg(test)]
mod grant_hash_tests {
    use std::collections::HashSet;
    use std::hash::{Hash, Hasher};

    fn hash_of(set: &HashSet<String>) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let mut sorted: Vec<&String> = set.iter().collect();
        sorted.sort();
        sorted.hash(&mut h);
        h.finish()
    }

    #[test]
    fn grant_hash_is_order_independent() {
        let a: HashSet<String> = ["git_diff", "gh_pr_review"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let b: HashSet<String> = ["gh_pr_review", "git_diff"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(hash_of(&a), hash_of(&b));
    }

    #[test]
    fn different_grants_differ() {
        let a: HashSet<String> = ["git_diff"].iter().map(|s| s.to_string()).collect();
        let b: HashSet<String> = ["github_pr_create"].iter().map(|s| s.to_string()).collect();
        assert_ne!(hash_of(&a), hash_of(&b));
    }
}

#[cfg(test)]
mod own_tools_tests {
    use super::*;

    fn names(registry: &arkavo_mcp_tools::ToolRegistry) -> Vec<String> {
        registry.list_tools().into_iter().map(|t| t.name).collect()
    }

    /// The loop is where a person's "buy it" reaches the model, so the ask
    /// has to be among the tools it is offered there.
    #[test]
    fn the_loop_offers_the_market_ask() {
        let mut registry = arkavo_mcp_tools::ToolRegistry::empty();
        register_own_tools(
            &mut registry,
            &Arc::new(arkavo_mcp_mesh::MeshToolsState::new()),
        );

        let offered = names(&registry);
        assert!(offered.contains(&arkavo_market::MARKET_REQUEST_TOOL.to_string()));
        assert!(offered.contains(&super::super::operator_notices::NOTIFY_OPERATOR.to_string()));
    }

    /// Asking for a purchase in the owner's name is a privilege a role has to
    /// be granted, unlike telling the operator something is wrong.
    #[test]
    fn a_role_without_the_grant_is_not_offered_the_market_ask() {
        let mesh = Arc::new(arkavo_mcp_mesh::MeshToolsState::new());
        let mut registry = arkavo_mcp_tools::ToolRegistry::empty();
        register_own_tools(&mut registry, &mesh);
        registry.retain_granted(&role_grants(&std::collections::HashSet::new()));
        assert_eq!(
            names(&registry),
            [super::super::operator_notices::NOTIFY_OPERATOR]
        );

        let mut registry = arkavo_mcp_tools::ToolRegistry::empty();
        register_own_tools(&mut registry, &mesh);
        let granted = [arkavo_market::MARKET_REQUEST_TOOL.to_string()].into();
        registry.retain_granted(&role_grants(&granted));
        assert!(names(&registry).contains(&arkavo_market::MARKET_REQUEST_TOOL.to_string()));
    }
}

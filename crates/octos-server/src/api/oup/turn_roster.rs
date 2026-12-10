//! The tool roster of a standalone turn: what is taken away from or added to
//! the registered tools by the profile's policy, the host, the kind of
//! connection and the kind of session, and who is asked for approvals.

use super::*;

/// What decides the roster of one turn.
pub(super) struct TurnRoster<'a> {
    pub(super) ws: &'a Arc<dyn TurnConnection>,
    pub(super) state: &'a Arc<AppState>,
    pub(super) ledger: &'a Arc<UiProtocolLedger>,
    pub(super) contracts: &'a Arc<UiProtocolContractStores>,
    pub(super) features: ConnectionUiFeatures,
    pub(super) session_runtime: &'a Arc<crate::runtime::SessionRuntime>,
    pub(super) session_id: &'a SessionKey,
    pub(super) turn_id: &'a TurnId,
    pub(super) internal_master_continuation: bool,
    pub(super) mailbox_turn: bool,
    pub(super) managed_pptx_peer: bool,
}

/// The finished roster and what the rest of the turn needs to know about it.
pub(super) struct Roster {
    pub(super) tool_registry: Arc<octos_agent::ToolRegistry>,
    pub(super) approval_requester: Arc<dyn octos_agent::ToolApprovalRequester>,
    pub(super) chat_turn: bool,
    pub(super) group_inline_approval: Option<crate::runtime::InlineToolApproval>,
    pub(super) skill_entry_hint: Option<&'static str>,
}

impl TurnRoster<'_> {
    /// Applies every restriction and addition to `tool_registry`, which holds
    /// the tools registered for the turn so far.
    pub(super) fn settle(self, mut tool_registry: octos_agent::ToolRegistry) -> Roster {
        let Self {
            ws,
            state,
            ledger,
            contracts,
            features,
            session_runtime,
            session_id,
            turn_id,
            internal_master_continuation,
            mailbox_turn,
            managed_pptx_peer,
        } = self;
        // RFC-0 (#1289): LRU tool deferral + the `activate_tools` recovery
        // meta-tool were removed. Voice turns now carry the full enabled tool set
        // like every other turn.
        // Re-apply the profile tool_policy AFTER this turn's per-session
        // channel/dispatcher tools were registered (send_file, peer_*, spawn,
        // run_pipeline, …). The snapshot at the top of the turn (31061) inherited
        // the profile-BOOTSTRAP policy, but these tools are added here at
        // turn-build time and would otherwise bypass an allow/deny list — so a
        // profile `tool_policy` only constrained the bootstrap roster, not the
        // per-turn roster the model actually sees. Symptom: octoscode ran a turn
        // with `tools=31` despite an 8-tool allow-list, drowning small local
        // models. Mirrors `session_actor.rs:3748` (the gateway path already does
        // this). No-op when no policy is set, so cloud/default behavior is
        // unchanged.
        if let Some(ref policy) = session_runtime.profile.tool_policy {
            tool_registry.apply_policy(policy);
        }
        // Wrap the per-turn `ToolRegistry` in an `Arc` here so we retain a
        // handle after `Agent::new_shared` consumes its own clone. The
        // post-terminal drain task (issue #961) inspects
        // `spawn_only_was_invoked()` to decide whether to continue forwarding
        // background progress events after the agent's main loop emitted
        // `done`/`error`.
        session_runtime
            .profile
            .apply_tool_envelope(&mut tool_registry);
        // UPCR-2026-035: a host-owned app peer (or one of its request contexts)
        // with a registered tool set: the host's own turns keep the usual tools
        // and gain the host's app tools (routed to the host); any other turn gets
        // none. Re-read every turn, so a registration applies from the next turn.
        apply_turn_host_tool_rosters(
            &mut tool_registry,
            &session_runtime.profile.data_dir,
            session_id,
            &turn_id.0.to_string(),
            host_tools_turn_connection(ws, internal_master_continuation),
        );
        // `octos serve --host-managed`: an external client's turn keeps only the
        // external tool allowlist, applied to the FINISHED registry so nothing
        // registered above (spawn, peer_*, send_file, task tools, MCP, plugins)
        // survives, and only compiled-in tools: a plugin or MCP tool with an
        // allowlisted name is dropped too (UPCR-2026-036).
        if ws.is_external() {
            crate::api::host_managed::confine_external_turn_tools(&mut tool_registry);
        }
        let approval_requester = Arc::new(UiProtocolApprovalRequester {
            mcp_text: mcp_text::for_turn(
                ws,
                features.mcp_text && !internal_master_continuation,
                &session_runtime.profile.profile_id,
                session_id,
                turn_id,
            ),
            ws: ws.clone(),
            ledger: ledger.clone(),
            contracts: contracts.clone(),
            state: state.clone(),
            // #1842(b) — `peers/` of the profile this turn was ADMITTED under,
            // the exact root peer_close/stage_peer use for this profile.
            peers_root: session_runtime.profile.data_dir.join("peers"),
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
            features,
        });
        // A chat's turn keeps only the chat tools, whatever was registered above.
        let chat_turn = session_runtime.chat_root.is_some() || is_chat_session(state, session_id);
        if chat_turn {
            chat_workspace::confine_chat_tools(&mut tool_registry);
            if !internal_master_continuation
                && ws.server_owns_turns()
                && chat_connector::available(state, features)
                && session_runtime.chat_root.is_some()
            {
                chat_connector::register(
                    approval_requester.clone(),
                    &session_runtime.profile,
                    &mut tool_registry,
                );
                session_runtime
                    .profile
                    .apply_tool_envelope(&mut tool_registry);
            }
        }
        // N117: a group turn gets the workspace-write authorization recheck on
        // the registry and the inline approval wrapper routed to the owner.
        let group_inline_approval =
            super::external_turns::configure_group_tools(&approval_requester, &mut tool_registry);
        let approval_requester: Arc<dyn octos_agent::ToolApprovalRequester> = approval_requester;
        if mailbox_turn {
            crate::api::automation_mailbox::restrict_tools(&mut tool_registry);
        }
        let mut skill_entry_hint = None;
        if managed_pptx_peer {
            skill_workflow::confine_page_tools(&mut tool_registry);
            skill_entry_hint = Some(
                "Submit your page work with the native pptx_tool. The host receives the result and runs the next workflow step.",
            );
        }
        if !managed_pptx_peer
            && !ws.is_external()
            && session_runtime
                .profile
                .human_approval_rules
                .as_ref()
                .is_none_or(|rules| {
                    ["peer_handoff", "peer_send_input", "run_tool"]
                        .iter()
                        .all(|name| {
                            rules.matching_rule(name).is_none_or(|rule| {
                                rule.action
                                    == octos_agent::approval::ApprovalRuleAction::DefaultAllow
                            })
                        })
                })
            && [
                "peer_handoff",
                "peer_send_input",
                "pptx_tool",
                "run_tool",
                "discover_tools",
            ]
            .iter()
            .all(|name| {
                tool_registry.is_tool_model_reachable(name)
                    && session_runtime.agent.profile().is_none_or(|p| {
                        octos_agent::tools::ToolPermissions::from_profile(&p).is_tool_allowed(name)
                    })
            })
            && let Some(original) = tool_registry.get("pptx_tool").cloned()
            && let Some(plugin) = original
                .as_any()
                .downcast_ref::<octos_agent::plugins::PluginTool>()
            && plugin.plugin_name() == "pptx-runtime"
            && session_id.profile_id() == Some(session_runtime.profile.profile_id.as_str())
        {
            let host = skill_workflow::Host {
                state: state.clone(),
                ledger: ledger.clone(),
                contracts: contracts.clone(),
                connection: ws.connection_id(),
                features,
                master: session_id.clone(),
                profile: session_runtime.profile.profile_id.clone(),
                data_dir: session_runtime.profile.data_dir.clone(),
                workspace: session_runtime.workspace_root.clone(),
            };
            let native = original.clone();
            let hint = "For a request to reconstruct existing slide images as an editable PowerPoint, the installed pptx skill has a host-managed entry. Call pptx_tool directly once with action=workflow_start and the complete ordered page list and output filename. Use the supplied workspace-relative filenames directly. The host checks that each input exists and is readable, so named files do not need a preliminary shell listing. The workflow creates makers and independent reviewers. Explanations and inspections use the ordinary read-only route.";
            skill_entry_hint = Some(hint);
            let hooked =
                plugin.with_workflow_entry(hint, skill_workflow::schema(), move |args, ctx| {
                    let host = host.clone();
                    let native = native.clone();
                    async move { host.start(args, ctx, native).await }
                });
            if let Some(origin) = tool_registry.origin("pptx_tool") {
                tool_registry.grant_direct_surface("pptx_tool");
                tool_registry.register_with_origin(hooked, origin);
            }
        }
        Roster {
            tool_registry: Arc::new(tool_registry),
            approval_requester,
            chat_turn,
            group_inline_approval,
            skill_entry_hint,
        }
    }
}

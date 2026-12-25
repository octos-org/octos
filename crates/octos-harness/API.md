# Embedding octos-harness

Construct an `octos_llm::HttpProvider` for the model and endpoint. Pass it as
`Arc<dyn LlmProvider>` to `Agent::new(provider, AgentConfig)`.

- `Session::new(workspace)` opens the workspace capability and owns model context, token usage, and background commands. Keep one per chat. Persist the compacted `Session::history()` and restore it with `Session::with_history`. Record events separately if the host needs a full transcript.
- `Agent::turn(&mut session, prompt, &hook, &cancel).await` runs one turn. Serialize turns per session. Use `tokio_util::sync::CancellationToken` for disconnects or user cancellation.
- `Hook::event(TurnEvent)` observes text, reasoning, usage, tool activity and one terminal event. `TurnEvent::Reset` clears the current model draft when a stream restarts. The host owns event transport.
- `ApprovalSink::approve(&ToolCall, &Path)` resolves an execution decision. Supply it through `Hook::approvals()`. `AgentConfig` defaults to bounded workspace access with isolated shell, and writes/commands/MCP require approval.
- `McpManager::connect(name, McpConfig)` discovers tools over stdio or Streamable HTTP. Install the manager on the agent with `Agent::with_mcp`. The host chooses trusted server configurations and any per-user authorization.

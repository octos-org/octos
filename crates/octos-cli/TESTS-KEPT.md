# octos-cli tests kept

Tracking: #3069. This is the allow-list for the later deletion pass, not a general request to add or restore tests. Except for explicitly marked restoration rows, every row names a test discovered on main (`ed914b5fc`). All rows, including the T-0550 security representatives and T-0562 contract restorations, are verified with `cargo +1.97.1 test -p octos-cli --tests --no-default-features --features api -- --list`.

Categories: **1** cross-system; **2** cross-feature; **3** authorization/security; **4** recovery/data/concurrency/protocol framing; **5** intentional design invariant. Unit rows are exact libtest names. Integration rows use `tests/<target>.rs::<exact libtest name>` so equally short names in different targets cannot be confused.

A test belongs here only when its row states the behavior that would be lost. Structural shape, constants, getters, parameter permutations, and duplicate branch enumeration do not qualify.

## Category 3 security subclasses (fixed five-row audit)

| Subclass | Exact test representative |
|---|---|
| 路径穿越 | `tests/build_output_dir_validation.rs::should_reject_traversal_and_absolute_paths_without_creating_output` |
| 沙箱逃逸 | `tests/mcp_serve_integration.rs::should_block_shell_write_outside_workspace_via_sandbox` |
| 鉴权/权限 | `tests/preview_auth.rs::preview_auth_and_profile_header_boundaries_fail_closed`; `api::solo_auth::tests::solo_create_403_when_opt_in_disabled` |

## Restored security representatives (T-0550)

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `commands::skills::execution_gate_tests::npm_source_scripts_do_not_run_without_the_operator_opt_in` | A skill shipping `package.json` does not spawn `npm install` (arbitrary postinstall scripts) without `OCTOS_SKILLS_NPM_INSTALL=1`, leaving no node_modules or lockfile artifacts. |
| 3 | `commands::skills::execution_gate_tests::cargo_source_build_is_denied_without_spawning_or_mutating_the_manifest` | A remote skill shipping `Cargo.toml` does not spawn `cargo build` (arbitrary build.rs) without `OCTOS_SKILLS_CARGO_BUILD=1`, leaving the manifest and target/ untouched. |
| 3 | `commands::skills::execution_gate_tests::explicitly_allowed_cargo_source_build_still_produces_the_local_binary` | The explicit local-development opt-in still performs the source build and produces the expected platform binary (`main`/`main.exe`). |
| 3 | `commands::skills::execution_gate_tests::allowed_lifecycle_failure_rolls_back_the_partial_install` | A local-path skill whose allowed lifecycle fails rolls back the partial install directory so re-install starts clean. |
| 3 | `api::solo_auth::tests::solo_create_403_when_opt_in_disabled` | Loopback alone cannot bypass the explicit solo opt-in; the real handler returns 403. |
| 3 | `tests/preview_auth.rs::http_otp_login_bearer_and_invalid_credentials` | Real HTTP static-OTP verification mints a bearer accepted by `/api/auth/me`; missing/wrong bearer gets 401. |
| 3 | `tests/preview_auth.rs::preview_auth_and_profile_header_boundaries_fail_closed` | Real preview routes allow own bearer, reject missing auth/cross-tenant access, and deny a trusted-hop forged X-Profile-Id without content leak. |
| 3 | `tests/preview_auth.rs::preview_signed_unknown_expired_and_revoked_tokens_fail_closed` | Signed-preview unknown/expired tokens return 404 and a revoked issuer returns 403 through the real router. |
| 3 | `tests/preview_auth.rs::preview_signed_cap_returns_429_with_retry_after` | The same-bearer token cap fails at 429 with `Retry-After: 60` after all in-cap mints succeed. |
| 3 | `tests/build_output_dir_validation.rs::should_reject_traversal_and_absolute_paths_without_creating_output` | Build-output metadata rejects relative/normalized traversal and absolute paths without creating output. |
| 3 | `tests/build_output_dir_validation.rs::should_reject_symlink_escape_after_build_without_following_target` | A built-output symlink to an outside directory is rejected without following or modifying the target. |
| 3 | `tests/build_output_dir_validation.rs::should_return_400_not_200_on_invalid` | The real preview build error mapping returns 400 without leaking local paths. |
| 3 | `tests/auth_work_secret_cli.rs::issue_stdout_stays_the_secret_and_list_never_shows_the_token` | Real CLI issue stdout is exactly the encoded secret and list output shows only the grant, never its raw token. |
| 3 | `tests/session_ingress_work_secret.rs::work_secret_ws_rejects_malformed_wrong_session_and_expiry` | Real TCP/WebSocket handshakes reject malformed tokens with 401, wrong-session tokens with 403, and expired tokens with 401. |
| 3 | `tests/session_permission_ownership.rs::should_enforce_session_ownership_for_permission_and_status_methods` | Real ordinary-user WebSockets in solo and non-solo modes reject cross-profile SET/LIST/raw-status without mutation, reject empty/unknown IDs, preserve owner/admin access, and bind no-runtime raw records to their durable owner, including default-topic aliases, bounded long IDs, and fail-closed bare-first/alias-first flat-alias or segmented upgrade records without ownership evidence. |
| 3 | `runtime::session_ownership::tests::should_retry_a_claim_after_a_crash_left_only_a_stale_temp_file` | A crash before owner-marker publication leaves only an inert temporary file; retry claims and owner checks still work, while another profile cannot take ownership. |
| 3 | `tests/session_ingress_work_secret.rs::work_secret_permission_methods_require_an_existing_exact_session` | An exact work-secret grant can read/update an existing session without a prior open, while an unknown granted session fails closed. |
| 4 | `tests/session_permission_persistence.rs::should_preserve_explicit_permissions_across_real_core_restart`; `tests/session_permission_persistence.rs::should_revalidate_persisted_relaxations_when_restarting_non_solo` | Real Core processes preserve explicit mode/network/approval across restart using base and explicit-default spellings, reject write failures and corrupt/partial records, and revalidate solo relaxations on non-solo recovery. |
| 4 | `runtime::session_permissions::tests::should_use_one_identity_for_base_and_explicit_default_topic`; `runtime::session_permissions::tests::should_not_publish_stale_cold_read_after_set_or_delete`; `runtime::session_permissions::tests::should_bound_long_base_and_topic_sidecars_and_reload_cold`; `runtime::session_permissions::tests::should_keep_hashed_permission_paths_disjoint_from_literal_ids`; `runtime::cache::tests::should_invalidate_base_and_explicit_default_bootstrap_generations` | Base/default aliases share durable identity and dual runtime invalidation, cold reads cannot republish old permissions, long sidecars cold-reload safely without literal-hash deletion collisions, alias downgrades rebuild a read-only sandbox, cancelled SETs still anchor and invalidate within the bounded 64-task commit group, and delegated delete clears valid or corrupt scoped sidecars before success even on a transcript-free retry. |
| 3 | `tests/serve_host_managed.rs::serve_host_managed::serve_host_managed_external_capabilities_match_permission_denials` | Real stdin external credentials omit permission SET/LIST/feature from hello/config/open and live/replayed SessionOpened notifications while direct calls still fail with `external_method_denied`; host capabilities remain available. |

## OUP transport and real connection lifecycle

| Cat. | Exact test | Guard |
|---|---|---|
| 4 | `context_manager::tests::should_not_record_history_twice_when_a_turn_opens_with_a_new_runtime_note` | A turn that opens with a new runtime note commits its prompt behind that note, so the model prompt holds each row once instead of the whole conversation twice. |

## Session turn service (T-0636, `docs/IM_REMOTE_CONTROL.md` §14)

Each test sends the same requests through the WebSocket handler and straight to `SessionTurnService` (no socket) on twin fixtures and compares replies, ledger rows and stores.

| Cat. | Exact test | Guard |
|---|---|---|

## External turns (T-0637, `docs/IM_REMOTE_CONTROL.md` §14)

`ExternalTurns` runs turns on the ledger-only connection against a real serve runtime, its durable ledger and existing chats, with a scripted model.

| Cat. | Exact test | Guard |
|---|---|---|

## IM bridge core (T-0653, `docs/IM_REMOTE_CONTROL.md` §14)

`ServeImBridge` runs a bound direct chat's messages as external turns against a real serve runtime and an existing chat, with a scripted model and a fake channel.

| Cat. | Exact test | Guard |
|---|---|---|
| 1 | `api::ui_protocol_transport::im_bridge::tests::a_bound_message_runs_once_and_its_result_goes_back_to_its_chat` | A bound message's text alone reaches the model, its reply goes back to its message, and a redelivery runs and sends nothing; `/status` and `/stop` act on the bridge's own turn, a `/stop`'s decision stands when it is delivered again after a delayed earlier message started a turn, and a late `/stop` does not reach a turn a later message started. |
| 3 | `api::ui_protocol_transport::im_bridge::tests::a_revoked_chat_gets_no_result` | A turn whose chat is revoked while it runs sends nothing, and the chat's next message is refused. |
| 3 | `api::ui_protocol_transport::im_bridge::tests::a_deleted_chat_runs_nothing_more` | A chat deleted after its turn was admitted ends that turn before the model runs, instead of running it as an ordinary session; a message after the delete is refused because the chat is gone. |

## IM config and bot owner (T-0654, `docs/IM_REMOTE_CONTROL.md` §7, §11)

`serve.im` is made into bridges at serve start against a real serve runtime and existing chats; a bot's owner lock is taken by its id.

| Cat. | Exact test | Guard |
|---|---|---|

## IM Telegram transport (T-0663, `docs/IM_REMOTE_CONTROL.md` §9, §14)

A `serve.im` bot's Telegram transport against a local fake Bot API server (not Telegram), a real serve runtime and an existing chat.

| Cat. | Exact test | Guard |
|---|---|---|

## Peer host tools and shared history

| Cat. | Exact test | Guard |
|---|---|---|

## Peer purge State 1 durable rescan (T-0398)

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `peers::purge::tests::state1_intent_requires_owner_token_and_the_same_unfinished_generation` | Originators, forged/unknown tokens and a later finalized generation cannot turn a durable intent into deletion authority. |
| 3 | `peers::purge::tests::display_name_retry_skips_another_owners_intent` | A same-named intent belonging to another originator/token cannot shadow the authorized generation during recovery. |
| 4 | `peers::purge::tests::expired_state1_intent_is_removed_and_cannot_authorize_retry` | An expired durable intent is cleaned up and cannot resume deletion. |

## Session actor recovery, persistence, and cancellation

| Cat. | Exact test | Guard |
|---|---|---|
| 1 | `session_actor::tests::supervisor_failure_signal_generates_recovery_continuation_end_to_end` | A real supervisor failure reaches the durable recovery continuation path. |
| 4 | `session_actor::tests::session_actor_note_persist_failure_no_phantom_and_retry_recovers` | Failed note persistence neither fabricates success nor prevents a later retry. |
| 4 | `session_actor::tests::test_persist_child_session_lifecycle_marks_orphaned_terminal_events` | Terminal child output cannot be lost when its parent no longer exists. |
| 4 | `session_actor::tests::test_persist_child_session_lifecycle_repairs_join_when_terminal_arrives_first` | Out-of-order terminal arrival still repairs the parent/child lifecycle join. |
| 2 | `session_actor::tests::cancel_task_reaches_earlier_turn_supervisor_after_a_later_turn_registers` | Cancellation targets the original supervisor even after later turn registration. |
| 4 | `session_actor::tests::test_speculative_overflow_concurrent` | Concurrent speculative overflow cannot corrupt or reorder committed session output. |
| 4 | `session_actor::tests::late_background_result_persists_with_originating_thread_id_not_derived_from_latest_user` | Late results stay bound to their originating thread rather than a newer user turn. |
| 4 | `session_actor::tests::recovery_turn_preserves_originating_client_message_id_from_failure_signal` | Recovery retains client-message correlation across the failure boundary. |
| 3 | `session_actor::tests::session_task_query_store_hides_absolute_output_paths` | Task query responses do not disclose server-local absolute paths. |
| 4 | `session_actor::tests::background_failure_recovery_capped_at_max_retries` | Persistent background failure cannot create an unbounded recovery loop. |
| 4 | `session_actor::tests::test_profile_session_keys_are_persisted_separately` | Equal session text in different profiles cannot share durable history. |
| 4 | `session_actor::tests::test_agent_error_persists_to_history` | Agent failure remains visible in durable history instead of vanishing. |
| 4 | `session_actor::tests::starting_delete_fails_queue_and_ignores_late_construction` | Deleting a Starting actor fails its queued messages and a late construction cannot resurrect it. |
| 4 | `session_actor::tests::starting_dispatch_releases_api_admission_for_delete` | Real ApiChannel HTTP DELETE acquires its write lease, removes Starting, and leaves the late construction disconnected. |
| 4 | `session_actor::tests::construction_replays_fifo_before_actor_start_and_bounds_queue` | Construction replay is FIFO and gated, and the 33rd queued message gets a retryable busy error without deadlocking. |
| 4 | `session_actor::tests::actor_run_waits_for_start_gate_before_inbox` | A real SessionActor does no model work for queued input until the dispatcher opens its start gate. |
| 4 | `session_actor::tests::publish_panic_fails_queued_turn_retryable` | A publish panic closes and drains the queued inbox into explicit retryable error completions instead of success or silent loss. |
| 4 | `session_actor::tests::delete_during_publish_cancels_before_model_and_allows_replacement` | Delete during accepted publication fences hydration/model work and permits a fresh generation after cleanup. |
| 4 | `session_actor::tests::deleting_session_rejects_without_parking_unrelated_dispatch` | Deletion-held construction fencing rejects immediately without factory consumption or dispatcher wait while an unrelated session still dispatches and constructs. |
| 4 | `session_actor::tests::publish_and_factory_share_construction_permits` | Factory and publish blocking I/O share the same eight permits in both directions; neither can bypass the other. |
| 4 | `session_actor::tests::sixty_fifth_start_is_busy_and_only_eight_factories_run` | The 65th Starting actor is rejected immediately, deleted starts still consume outstanding capacity, and at most eight blocking factories run concurrently. |
| 4 | `session_actor::tests::closed_respawn_respects_outstanding_capacity` | A closed Running actor cannot bypass the global construction limit when respawning. |
| 4 | `session_actor::tests::cancelled_parts_fail_queue_and_allow_retry` | Cancelled construction parts never become Running; queued work is retryable and a later generation succeeds. |
| 4 | `session_actor::tests::factory_panic_fails_queue_and_dispatcher_recovers` | A factory panic fails queued work, clears the slot, and does not kill later dispatch or retries. |
| 4 | `session_actor::tests::factory_panic_returns_correlated_api_completion`; `session_actor::tests::saturated_starting_actor_rejects_without_blocking_other_sessions`; `session_actor::tests::stalled_outbound_bounds_rejection_delivery_and_backpressures_admission`; `session_actor::tests::factory_panic_holds_delivery_permit_until_outbound_drains`; `session_actor::tests::startup_rejection_preserves_shared_api_stream_for_earlier_thread` | Startup rejection carries a correlated API terminal completion, bounded delivery permits cap stalled-outbound fallback tasks/senders and preserve construction lifetime, admission resumes after drain, and a rejected thread cannot close earlier requests on the shared real `/chat` stream. |
| 4 | `session_actor::tests::shutdown_fails_starting_queue_and_discards_late_parts` | Shutdown fails Starting queues and discards late parts without publishing them. |
| 4 | `session_actor::tests::stale_generation_never_consumes_replacement_queue` | A stale construction cannot consume or overwrite the replacement generation's queued work. |

## DOT retirement and native-research replacement

These rows were restored from #2691's focused runtime validation after T-0562
found that the later broad deletion pass had removed them. They pin a deliberate
product contract, not the deleted DOT implementation. See
`docs/DOT_PIPELINE_RETIREMENT.md`.

| Cat. | Exact test | Guard |
|---|---|---|
| 5 | `runtime::profile::tests::profile_runtime_does_not_expose_dot_pipeline` | #2691's retirement survives old on-disk graphs, profile bootstrap, plugin reload, and session construction; model-facing `discover_tools(name=run_pipeline)` reports unknown/unavailable. |
| 2 | `runtime::profile::tests::native_research_synthesis_is_retained_for_plugin_reload` | Profile credential resolution and plugin reload still compose to supply the native-research synthesis provider/model/credential after a real plugin-layer rebuild. Matching-route and credential-isolation units remain retained in `octos-services/TESTS-KEPT.md`. |

## ACP, MCP, work-secret, and real-process integration

| Cat. | Exact test | Guard |
|---|---|---|
| 1 | `tests/acp_integration.rs::should_stream_assistant_message_and_end_turn_when_driven_through_acp_initialize_new_session_prompt` | The real ACP initialize/new/prompt chain streams the assistant update and terminal stop reason. |
| 4 | `tests/acp_integration.rs::should_accumulate_conversation_history_across_multiple_prompts` | ACP multi-turn prompts retain the actual accumulated conversation history. |
| 4 | `tests/acp_integration.rs::should_restore_a_conversation_through_session_load` | ACP session/load restores an existing conversation rather than starting empty. |
| 3 | `tests/acp_integration.rs::should_sanitize_stored_history_when_loading_a_session` | ACP replay sanitizes persisted history before exposing it to the client. |
| 1 | `tests/mcp_serve_integration.rs::should_execute_real_agent_session_via_mcp_dispatch_and_return_artifact` | MCP dispatch drives a real agent session through artifact production. |
| 4 | `tests/mcp_serve_integration.rs::should_return_typed_failure_on_session_failed_via_mcp` | Agent failure crosses MCP as a typed failure rather than a false successful result. |
| 3 | `tests/mcp_serve_integration.rs::should_not_leak_internal_iteration_messages_via_dispatch` | Internal agent iterations are not exposed through the MCP dispatch boundary. |
| 3 | `tests/mcp_serve_integration.rs::should_block_shell_write_outside_workspace_via_sandbox` | A real MCP-driven shell call cannot write outside its sandboxed workspace. |
| 4 | `tests/serve_host_managed.rs::serve_host_managed::serve_host_managed_stops_when_the_host_closes_stdin` | Closing the host's stdin stops the real host-managed server (UPCR-2026-036). |
| 4 | `tests/serve_host_managed.rs::serve_host_managed::serve_host_managed_stops_when_its_host_is_sigkilled` | Even SIGKILL of the host cannot leave an orphaned host-managed server. |
| 3 | `tests/serve_host_managed.rs::serve_host_managed::serve_host_managed_refuses_an_external_turn_reusing_a_host_turn_id` | An external process cannot take over host work by reusing its turn id. |
| 3 | `tests/serve_host_managed.rs::serve_host_managed::serve_host_managed_gives_an_external_turn_only_the_allowlisted_tools` | The real server enforces the external turn tool allow-list. |
| 4 | `tests/serve_sigterm.rs::serve_sigterm::serve_sigterm_reaps_gateway_children` | SIGTERM of the real server reaps steady-state gateway children (#2086). |
| 4 | `tests/serve_sigterm.rs::serve_sigterm::serve_sigterm_during_startup_reaps_gateways` | SIGTERM during the auto-start window neither orphans gateways nor starts the remainder. |
| 4 | `tests/serve_sigterm.rs::serve_sigterm::serve_sigterm_with_open_sse_stream_still_reaps_gateways` | An open SSE stream cannot prevent process shutdown and child reaping. |
| 3 | `tests/session_ingress_work_secret.rs::work_secret_ws_round_trip_and_revocation_close` | One real work-secret socket rejects raw `session/goal/set` with -32600, allows typed `session/status.get` with `active=false`, then closes with Policy/`session_ingress_revoked` after revocation. |
| 3 | `tests/session_ingress_work_secret.rs::work_secret_ws_client_hello_advertises_only_callable_methods` | Work-secret capability advertisement matches the methods the connection may actually call. |
| 1 | `tests/serve_workspace_team.rs::serve_workspace_team_shared_identity_two_clients_message_and_disconnect` | Two real workspace-team clients share identity and survive one client's disconnect. |
| 1 | `tests/steer_integration.rs::olp_ctrl_steer_subprocess_cli_writes_sidecar_and_marker` | The real CLI subprocess writes the steer sidecar and completion marker. |
| 4 | `tests/serve_ws_liveness.rs::serve_ws_liveness::serve_ws_liveness_closes_fully_silent_connection` | The real server closes a fully silent WebSocket instead of leaking it. |
| 4 | `tests/serve_ws_liveness.rs::serve_ws_liveness::serve_ws_liveness_answers_every_pipelined_request_id` | Real pipelined WebSocket requests retain one response per request id. |

| 3 | `contracts::diff::tests::hunk_content_lines_starting_with_dashes_and_pluses_are_not_file_headers` | Hunk content `--`/`++` (SQL/Lua/Haskell comments) is consumed by declared counts, not swallowed as a file header; line numbers stay correct. |
| 3 | `contracts::diff::tests::consecutive_special_lines_and_multi_file_do_not_cross_hunks` | Consecutive special lines and a real next file header do not cross hunks. |
| 3 | `contracts::diff::tests::empty_hunk_is_kept_without_lines` | An empty hunk (0,0 counts) is kept with no lines and no spurious file header. |
| 3 | `contracts::diff::tests::git_diff_paths_preserve_spaces_renames_and_quoted_utf8` | Git header with ordinary spaces / ` b/` substring / rename keeps correct files.path/old_path, not split at the first space. |
| 3 | `contracts::diff::tests::diff_git_paths_decode_quoted_paths_before_stripping_prefixes` | Quoted and mixed unquoted-a/+quoted-b/ headers decode without chopping the quoted path at a space. |
| 3 | `contracts::diff::tests::diff_git_paths_reject_malformed_quoted_headers` | Malformed quoted headers (trailing garbage, unterminated) fail closed instead of mislabelling. |
| 1 | `contracts::diff::tests::real_git_preview_preserves_tracked_untracked_and_rename_paths` | Real `git diff` on a space-bearing repo keeps files.path/old_path true to the actual file. |
| 3 | `contracts::sanitize::tests::sanitize_display_path_does_not_fold_dotdot_formed_by_control_removal` | Control removal cannot create a new `..` label collision; newline/CR/ESC/C1 and nested traversal stay visibly separate. |
| 3 | `contracts::sanitize::tests::sanitize_display_path_combines_traversal_and_unicode` | Literal `..` folds before bidi control removal; a control-bearing segment is not collapsed a second time. |
| 3 | `contracts::sanitize::tests::sanitize_display_path_preserves_spaces_and_utf8` | Ordinary spaces and UTF-8 path labels are not over-sanitized. |
## Office path validation

| Cat. | Exact test | Guard |
|---|---|---|
| 2 | `commands::office::tests::accept_changes_rejects_non_utf8_input_with_context` | Non-UTF-8 Office paths produce the structured Office-path/UTF-8 error without creating output; APFS still exercises the command when fixture creation returns EILSEQ. |

## Follow-up restored representative chains

These five rows close independent real-path gaps identified during lead re-review. They restore only representative behavior, not the deleted parameter variants.

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `tests/serve_solo_gateway_guard.rs::serve_solo_gateway_guard::solo_serve_refuses_manual_gateway_starts` | Solo serve rejects every manual gateway-start route and never spawns a child that could steal the profile's single-writer data-dir lock (#2546). |
| 2 | `tests/serve_solo_gateway_guard.rs::serve_solo_gateway_guard::non_solo_serve_still_starts_gateways_manually` | Non-solo manual start still spawns the disabled profile's gateway, proving the solo guard does not over-block. |
| 4 | `tests/serve_broken_pipe.rs::serve_broken_pipe::serve_shutdown_broken_pipe_cleanup_marker_observed` | Real EPIPE during shutdown still runs cleanup and exits cleanly; the same test also pins graceful-shutdown-before-gateway-stop ordering. |
| 1 | `tests/smart_home_ws_e2e.rs::smart_home_device_command_posts_to_real_bridge` | A real UI-protocol WebSocket drives profile smart-home configuration through the real bridge and returns the device response. |
| 4 | `api::handlers::session_mutation_tests::session_mutation_unreachable_gateway_preserves_only_actual_local_success` | Port 0 guarantees gateway refusal without a bind/drop race; actual local success survives, while any 404/non-502 mapping still fails. |
| 4 | `autonomy::agent_orchestrator::goal_task_row_reconcile_tests::should_leave_the_binding_alone_when_a_live_incarnation_still_owns_the_task` | A real post-fence settle attempt is positively acknowledged and parked while restore reconcile runs; its generation survives and the released chain completes the owed row. |

## Reviewed skill install (T-0556, UPCR-2026-R48CB467B)

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `commands::skills::reviewed_install_tests::should_install_exactly_the_reviewed_commit_and_report_it_on_reread` | The installed tree is the reviewed commit even after the branch drifts, and the on-disk receipt + list re-read report that actual commit. |
| 3 | `commands::skills::reviewed_install_tests::should_fail_closed_when_the_registry_entry_is_swapped` | Six labeled cases (swapped repo/commit/review, uncovered artifact, stale review, foreign platform) fail closed with their exact error kind and no published tree. |
| 3 | `commands::skills::reviewed_install_tests::should_install_signed_raw_and_archived_binaries_with_actual_digests` | One reviewed signing chain installs both raw and archived payloads, reports their actual digest/source commit on receipt + list, sets executable perms, and always extracts archive payloads to `main` without honoring member paths. |
| 3 | `commands::skills::reviewed_install_tests::should_fail_closed_on_artifact_substitution` | Served-bytes swaps (digest) and rogue-key signatures both fail closed before any publish. |
| 3 | `commands::skills::reviewed_install_tests::should_refuse_a_skill_tree_containing_symlinks` | A symlink in the reviewed tree aborts the install, so no escape target is ever read or published (unix). |
| 4 | `commands::skills::reviewed_install_tests::should_protect_the_existing_install_on_refusal_or_failure` | An existing install survives both a no-force refusal and a failed forced reinstall byte-for-byte. |
| 4 | `commands::skills::reviewed_install_tests::should_roll_back_a_published_install_and_restore_the_previous_one` | A post-publish failure restores the previous install; confirming consumes the backup; remove is the explicit inverse and reinstall uses a fresh non-forced review-bound request. |
| 3 | `commands::skills::reviewed_install_tests::should_not_let_a_dev_registration_outlive_the_skill_it_was_made_for` | A dev registration ends with its skill: a reviewed replacement moves the record away with the old folder, a receipt overrides a record that is still there, a rollback restores the dev skill, a commit leaves no record, and a plain forced install (also over the record of a hand-deleted folder) installs an installed skill even when its tree carries the same marker. A registration that cannot be removed or moved (read-only registry folder) makes the plain and the reviewed install fail and leaves the dev skill as it was. |
| 3 | `commands::skills::reviewed_install_tests::should_reject_traversal_and_unknown_packages` | Traversal-shaped package names and unknown packages are refused before any filesystem or network work. |
| 5 | `commands::skills::reviewed_install_tests::should_project_review_provenance_into_the_search_result` | The registry search projection exposes exactly the identity fields the install request must bind. |

## Skill development from source (Relax JIT, experimental)

| Cat. | Exact test | Guard |
|---|---|---|
| 5 | `commands::skills_dev::tests::the_binary_carries_exactly_the_patches_the_setup_script_applies` | The patch list compiled into the binary for `octos skills jit setup` equals the `*.patch` files `scripts/jit/setup-relax.sh` applies; a patch added to the folder alone would give an installed Octos a different Relax than a checkout builds. |
| 2 | `commands::skills_dev::tests::a_new_skill_passes_manifest_validation_and_never_overwrites` | The starter crate from `octos skills new` passes the same strict manifest validation an install applies, with every placeholder filled in; an existing folder and a name with a path separator are refused. |
| 3 | `skill_dev_tool::tests::skill_dev_stays_in_the_workspace_and_does_nothing_without_an_approval` | The agent's `skill_dev` tool refuses a crate reached through a link out of the workspace, an absolute path outside it and the folder above, for every action; and with no approval channel or a denied approval it compiles, runs and registers nothing. |
| 3 | `skill_dev_tool::tests::check_and_run_reach_the_crate_only_through_the_session_sandbox` | `check` and `run` hand the Relax command to the session's sandbox with the session workspace as cwd and return what the sandbox's process printed; without a sandbox on the call, or with one that refuses, nothing is started; a stand-in Relax that leaves a trace proves the tool never starts it itself. |
| 4 | `skill_dev_tool::tests::an_early_end_stops_every_process_the_call_started` | Real processes: at the time limit, on an interrupt and when the call's future is dropped, a grandchild that would write a marker a second later is killed with its process group. |
| 3 | `skill_dev_tool::tests::skill_dev_is_offered_only_on_an_opted_in_server_with_a_runtime` | Through the real registry: the tool is absent for an unset, `0`, empty or other flag value, without a Relax binary, and on a host-scoped server; it is present only for `1` with a runtime. |

## Authenticated catalog bootstrap (T-0404, UPCR-2026-R9631FCFB)

| Cat. | Exact test | Guard |
|---|---|---|

## Durable session work mode (T-0595, UPCR-2026-R6982BEFC)

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `runtime::chat_workspace::server_root_tests::should_refuse_server_root_overlapping_profile_or_workspace` | Startup refuses a server-level chats root overlapping an existing legacy chats root or a workspace at/below that root, while allowing a standard ancestor workspace whose precomputed hidden set covers the root; a failed legacy-root reservation propagates. |
| 3 | `runtime::chat_workspace::server_root_tests::should_allow_main_profile_data_dir_equal_state_home` | A legacy `_main` profile whose data directory is the state home can still start because the server root is the sibling `chat-workspaces` root, not the profile's legacy `chats` root. |
| 3 | `runtime::chat_workspace::server_root_tests::should_move_pre_release_server_chats_root_on_startup` | A pre-release `<state home>/chats` server root moves to `<state home>/chat-workspaces` with its chat data intact. |
| 3 | `runtime::chat_workspace::server_root_tests::should_refuse_moving_server_chats_root_containing_profile` | Startup refuses to move a pre-release server root that contains a configured profile data directory, leaving the profile and old root untouched. |
| 3 | `runtime::chat_workspace::server_root_tests::should_refuse_moving_server_chats_root_over_existing_data` | Startup refuses to move a pre-release server root when the new root already has data, leaving both roots untouched. |
| 3 | `runtime::chat_workspace::server_root_tests::should_refuse_moving_server_chats_root_through_symlinks` | Startup refuses migration through a source or destination symlink, leaving the link and target contents untouched. |
| 3 | `runtime::chat_workspace::server_root_tests::should_recreate_missing_server_root_before_command` | A missing known-empty server chats root is recreated privately before command wrapping and its new identity is recorded; after it gains a chat, rename keeps commands blocked until the renamed root is restored. |
| 3 | `runtime::chat_workspace::server_root_tests::should_refuse_server_root_inside_command_roots` | A missing server chats root is not recreated when the current command's workspace/read root can reach inside it. |
| 3 | `runtime::chat_workspace::server_root_tests::should_refuse_renamed_server_root_inside_command_roots` | A renamed populated server chats root keeps unrelated and ancestor commands blocked; a replacement directory or symlink cannot be blessed for a second profile, and every command wrap validates identity until the original directory is restored. |
| 3 | `runtime::chat_workspace::server_root_tests::should_refuse_renamed_legacy_root_without_exposing_it` | A renamed legacy chats root stays registered and makes the following command refuse, so the renamed content is not exposed. |
| 3 | `runtime::chat_workspace::server_root_tests::should_unreserve_deleted_legacy_profile_root` | Deleting a legacy profile removes its process-wide chats-root reservation, so strict hidden-root resolution does not refuse unrelated profiles' commands after the deletion. |
| 3 | `runtime::chat_workspace::server_root_tests::should_refuse_no_sandbox_command_started_before_runtime_profile` | With no sandbox, the fixed shared server root makes a command started before a runtime-created Profile refuse instead of reading that profile's first chat; a reverse legacy-root mutation makes the test fail. |
| 3 | `runtime::chat_workspace::server_root_tests::should_hide_new_profile_chat_from_bwrap_command` | On Linux hosts with bubblewrap, a command started in an ancestor of the shared root writes a readiness marker, then still cannot see the runtime Profile's first chat; hosts without namespace support report the backend unavailable instead of claiming a pass. |
| 3 | `runtime::chat_workspace::server_root_tests::should_hide_new_profile_chat_from_macos_command` | On macOS, a command started in an ancestor of the shared root writes a readiness marker, then remains under the precomputed seatbelt denial while the first chat appears. |
| 3 | `runtime::chat_workspace::server_root_tests::should_route_a_fresh_profile_to_the_server_root_after_every_restart` | Startup registration without pre-upgrade chat data never marks a fresh profile legacy, so repeated in-process restarts keep every new chat under the server-level root and the legacy root stays empty. |
| 3 | `runtime::chat_workspace::server_root_tests::should_not_treat_an_empty_legacy_dir_as_pre_upgrade_data` | An empty legacy chats directory left by an older startup is not evidence of pre-upgrade chats; the profile's first chat still goes to the server-level root. |
| 4 | `tests/chat_workspace_restart.rs::should_keep_new_chats_in_the_server_root_across_real_restarts` | Real Core processes on one data dir: a fresh profile's chats land in the server-level root with 0700 folders across three restarts, artifacts persist in place, a code session cannot open inside a chat folder, and the legacy root never gains content; reverting the registration check turns this red with the first chat in the legacy root (F-0634-1). |
| 4 | `tests/chat_workspace_restart.rs::should_keep_an_upgraded_profile_on_its_legacy_root_across_real_restarts` | Real Core processes on one data dir: a planted pre-upgrade chat resolves in place across restarts, and the upgraded profile's new chats stay beside it in the legacy root with the same hiding rules. |

## T-0589 inventory closure and healthy WS liveness

The earlier 28-item grouping had five OUP entries: four are direct memory RPC tests and `peer_checkpoint...` is a separate ownership/protocol guard below. Every previously unlisted test now has an explicit retained category and behavior guard; no file-level grouping or deletion is used.

| Cat. | Exact test | Guard |
|---|---|---|
| 2 | `qos_catalog::tests::should_preserve_per_profile_credential_pool_in_config_from_profile` | Profile flattening preserves the profile's own credential ids, redb state path, strategy, and cooldown instead of sharing the primary pool. |
| 5 | `qos_catalog::tests::should_leave_credential_pool_absent_for_profile_without_override` | Missing or empty pool config intentionally preserves legacy single-credential behavior. |
| 5 | `qos_catalog::tests::should_select_profile_pool_deterministically_and_prefer_default` | Ambiguous pools select the lexicographically smallest key, while an explicit `default` takes precedence. |
| 4 | `qos_catalog::tests::should_restore_profile_pool_state_across_restart_via_production_builder` | Reopening production builders restores the owning profile's cursor, cooldown, and failure counts without cross-profile credential leakage. |
| 2 | `qos_catalog::tests::should_wire_pool_and_classifier_into_router_when_configured` | Every provider slot receives the configured pool and router-level classifier, including the actual chat routing callback. |
| 4 | `qos_catalog::tests::should_rotate_credential_on_401_and_429_through_production_builder` | Both 401 and 429 cool the failed credential and rotate to another while recording the failure. |
| 5 | `qos_catalog::tests::should_leave_router_unwired_when_config_absent_or_disabled` | Absent credentials and disabled content routing intentionally leave acquisition and classification unwired. |
| 5 | `memory_consolidate::direct::tests::should_list_no_entries_for_missing_or_legacy_files` | Missing and legacy unlabelled memory files intentionally produce an empty direct-entry list. |
| 2 | `memory_consolidate::direct::tests::should_land_edit_verbatim_with_id_unchanged` | Direct edits preserve the id and sibling entries, append the kernel date stamp, and chain the returned version. |
| 4 | `memory_consolidate::direct::tests::should_report_not_found_for_unknown_id_and_change_nothing` | Unknown direct edit/delete ids return NotFound without changing memory. |
| 3 | `memory_consolidate::direct::tests::should_reject_content_that_cannot_form_one_entry_block` | Empty or multi-block caller content is refused without changing memory. |
| 4 | `memory_consolidate::direct::tests::should_delete_entry_and_cascade_to_archives_and_backups` | Direct delete scrubs matching archive/backup copies while retaining unrelated entries. |
| 4 | `memory_consolidate::direct::tests::should_keep_other_entries_intact_when_delete_scrubs_shared_lines` | Shared fact lines are scrubbed without deleting another entry's independent content. |
| 4 | `memory_consolidate::direct::tests::should_refuse_stale_delete_and_change_nothing` | A stale direct delete fails with VersionConflict and leaves memory unchanged. |
| 4 | `memory_consolidate::direct::tests::should_never_clobber_a_direct_delete_with_a_concurrent_consolidation` | A direct delete serialized behind consolidation conflicts honestly, then succeeds with the fresh version instead of being lost. |
| 4 | `memory_consolidate::direct::tests::should_keep_a_delete_that_landed_before_the_consolidation_started` | A delete completed before consolidation is not resurrected by the older model snapshot. |
| 4 | `memory_consolidate::stuck_ask_tests::should_park_an_ask_the_model_never_honors_after_three_backed_off_merges` | A user's ask the merge model never honors (#3253) is retried at most three times with backoff that survives restarts, then parked visibly (`memory/request` answers `failed`) and kept, while token use stops and no other note is quarantined. |
| 4 | `commands::oup_peers::tests::terminal_restore_reconnects_same_peer_without_replaying_brief` | Terminal restore reconnects the same peer without replaying its original brief. |
| 3 | `commands::oup_peers::tests::terminal_restore_ignores_foreign_closed_and_other_workspace_peers` | Restore excludes closed, foreign, and other-workspace peers instead of crossing tenant/workspace boundaries. |
| 4 | `commands::oup_peers::tests::terminal_restore_never_guesses_legacy_or_missing_fenced_workspace` | Missing or legacy fenced workspace evidence fails closed rather than guessing a restore target. |
| 2 | `commands::gateway::profile_factory::tests::should_wire_pool_and_classifier_in_profile_factory_router` | Profile-factory wiring attaches the pool/classifier and fail-closed fallback construction preserves operation/provider context. |
| 3 | `commands::gateway::profile_factory::tests::should_isolate_credentials_when_profile_falls_back` | Real profile/strong builders, shared serve/gateway builder and the constructor used by gateway/child auto-registration must not send primary credentials to a different provider (chat or local discovery) or accept missing fallback credentials; own/default/OAuth keys, keyless local, same-family aliases and explicit sharing remain valid. Distinct endpoints within a family, including registered OpenAI proxies and aliases, require an exact selector unaffected by family login or sibling key names; two loopback services check chat/probe headers, path-only changes, missing/empty/reversed aliases, exact process-env selection over a sibling config-map key, same-endpoint alias compatibility and anonymous local versus missing explicit local credentials. |
| 3 | `qos_catalog::tests::should_scope_inherited_keys_to_effective_fallback_endpoints` | Implicit fallback credential sharing follows resolved endpoint defaults, trailing slashes, aliases and protocol roots; omitted URLs must not equate a proxy with a public endpoint. No external requests. |
| 4 | `tests/serve_ws_liveness.rs::serve_ws_liveness::serve_ws_liveness_keeps_ponging_client_open_past_deadline` | A real application-idle WS client answers each binary Ping with Pong and remains open past the idle deadline, proving inbound Pong refreshes `last_inbound`; fully-silent close and pipelined ids stay separate. |

### Equivalent duplicate scenarios (not separately retained)

| Duplicate removed in T-0589 | Stronger retained coverage | Assertion-level equivalence |
|---|---|---|
| `qos_catalog::tests::should_isolate_credential_pools_between_profiles` | `qos_catalog::tests::should_restore_profile_pool_state_across_restart_via_production_builder` | The restart test performs the same production-builder A/401 rotation and initial B acquisition, then reopens both pools and asserts A-only failure state and B-only ids/zero failures. The removed test's additional Arc-pointer/file-exists checks are structural, not another behavioral outcome. |

## Host-scoped execution follow-up (#3260 / T-0606)

| Category | Exact test | Boundary retained |
| --- | --- | --- |
| 3 | `runtime::host_scope::tests::shared_host_sandbox_discards_profile_overrides_and_credential_paths` | Host constraints replace ambient overrides; the actual sandbox refuses unsupported non-macOS hosts instead of falling back to unconfined execution. |
| 3 | `tests/serve_host_scoped.rs::should_reject_host_scope_without_network_fence_or_independent_instance` | The real stdio server requires no-network and a separate canonical instance directory. |
| 3 | `tests/serve_host_scoped.rs::should_confine_real_stdio_sessions_to_the_host_profile_and_workspace` | Real session dispatch pins the profile, installs confined read/list/write tools, rejects ancestor symlinks, and refuses network-widened bootstrap while ordinary workspace I/O succeeds. |

## CLI cron identity (T-0303)

| Cat. | Exact test | Guard |
|---|---|---|
| 4 | `commands::cron::tests::should_create_distinct_ids_and_remove_only_one_job` | Sequential creations have distinct IDs and removing one keeps all other schedules/state. |
| 4 | `commands::cron::tests::should_refuse_ambiguous_historical_ids_without_writing` | Duplicate historical IDs and missing targets fail before any write. |
| 4 | `commands::cron::tests::should_preserve_other_jobs_raw_bytes_across_add_and_remove` | Add/remove preserve unrelated legacy job bytes, omitted defaults and unknown fields. |
| 4 | `commands::cron::tests::should_retry_an_occupied_id_and_refuse_unreadable_snapshots` | An occupied candidate is regenerated, while corrupt/unreadable snapshots cannot be treated as an empty ID namespace. |

## Explicit chat → profile routing (#1506)

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `commands::gateway::tests::should_refuse_only_misresolved_explicit_profile_routes` | Only an operator-pinned (explicit map) route whose target failed to resolve is refused; heuristic routes keep their legacy fallback and a resolved target dispatches — an explicit mapping can never silently land on the default profile. |

## Standard cron weekdays (T-0263 / UPCR-058)

Creation admission also retains these persistence regressions (T-0323):

| Category | Test | Contract |
| --- | --- | --- |
| 4 | `commands::cron::creation_tests::creation_rejects_unschedulable_cli_cron_without_writing` | Rejected CLI expressions leave empty/existing stores byte-identical; spaced fields, shorthand and valid explicit years remain supported. |
| 4 | `cron_tool::tests::creation_rejects_unschedulable_tool_cron_without_writing` | Actual tool creation rejects impossible dates, exhausted years, DST gaps and invalid zones without changing disk or live job count. |

| Cat. | Exact test | Guard |
|---|---|---|
| 1 | `cron_tool::tests::cron_tool_and_natural_requests_keep_the_requested_weekday` | Raw tool (including internally spaced fields) and Matrix natural-language input persist the requested dates; invalid weekday leaves disk unchanged. |

## Invalid cron timestamps (T-0302)

| Cat. | Exact test | Guard |
|---|---|---|

## Native peer reopen/fork durable resume (octos#2026, T-0411)

| Cat. | Exact test | Guard |
|---|---|---|
| 4 | `peers::reopen_fork_tests::should_reopen_a_closed_peer_preserving_work_and_refusing_unauthorized_or_open` | Reopen clears ONLY the close marker: brief, committed results, unfinished notes and originator survive; non-originator refused with no state change; reopening an OPEN peer refused (crash/restart consistency); synthesis stamp restored at the committed round so old results do not re-fire. |
| 4 | `peers::reopen_fork_tests::should_stamp_a_legacy_bare_result_peer_on_reopen` | A legacy peer with only the bare `result.md` (no numbered versions) is stamped at delivered round 1 on reopen, so its old result cannot re-arm synthesis after the last-peer close reset. |
| 3 | `peers::reopen_fork_tests::should_fork_a_new_identity_with_scoped_inheritance_and_no_authority_carryover` | Fork mints a NEW identity inheriting brief/workspace/owner but NOT closed state, result history or the task-id binding; source untouched; non-originator refused; independent lifecycles. |
| 4 | `peers::reopen_fork_tests::should_fork_unique_addresses_inherit_budget_and_refuse_a_fenced_source` | Two unnamed forks get distinct slugs and NO shared display name (unambiguous name resolution); the budget LIMIT is inherited without the usage ledger; a fenced source is refused with no half-staged dir. |
| 3 | `peers::reopen_fork_tests::should_refuse_reopen_and_fork_when_the_source_is_purge_owned` | A slug tombstone (unfinalized OR finalized) or a live purge intent/recovery blocks BOTH reopen and fork; the purge's close marker survives and no residue brief is inherited. |
| 5 | `peers::reopen_fork_tests::should_fork_with_an_explicit_new_name` | An explicit fork name is honored and a duplicate explicit name is refused with no side effects. |

## First-turn task inputs (UPCR-2026-RBC0874AA)

| Cat. | Exact test | Guard |
|---|---|---|
| 4 | `peers::first_inputs::tests::should_record_the_declaration_as_given_when_every_required_input_is_there` | The declaration recorded beside the brief reads back equal (kind, optional, pin), and the staging note states each input's readiness. |
| 5 | `peers::first_inputs::tests::should_tell_a_fenced_peers_master_why_an_uncommitted_input_is_not_there` | Refusing a fenced peer's missing required input says the worktree holds only committed files, and records nothing. |
| 4 | `peers::first_inputs::tests::should_report_a_corrupt_declaration_instead_of_reading_it_as_none` | An unreadable recorded declaration is an error, never "no inputs", so a peer is not started silently without them. |
| 3 | `peers::first_inputs::tests::should_hide_staging_input_facts_from_a_denied_chat_path` | A staged declaration into a hidden chats path with a wrong sha256 is left for the peer's own scope; the staging note carries no existence, size, or digest fact. |
| 3 | `peers::first_inputs::tests::should_hide_send_input_facts_from_a_denied_chat_path` | A send-time declaration into a hidden chats path with a wrong sha256 is checked through the peer scope and never returns the file's size, content, or digest. |
| 2 | `goal_tool::declared_inputs_tests::should_offer_task_inputs_to_the_planner_and_carry_them_onto_the_task` | `goal_plan` tells the keeper what declaring a task input does, and a declared input reaches the planned task. |
| 5 | `goal_tool::declared_inputs_tests::should_reject_plan_when_a_tasks_inputs_are_malformed` | A plan with a malformed `inputs` (not a list, no path, unknown field) is rejected naming the task, instead of planning a task that silently lacks them. |

## Durable worktree-task recovery (coding pilot, #3337)

| Cat. | Exact test | Guard |
|---|---|---|
| 5 | `goal_tool::tests::should_make_the_named_command_an_acceptance_criterion_when_task_names_a_failing_test` | A planned task that names a failing test is accepted on exactly that command: it becomes the task's acceptance criterion and the task points at it. |
| 5 | `goal_tool::tests::should_name_the_listed_criterion_when_failing_test_is_also_an_acceptance_command` | A failing test that is also listed as an acceptance command is one criterion, not two, so its recorded run on the base and its run on the fix are the same command. |
| 4 | `goal_tool::tests::should_leave_task_ordinary_when_no_failing_test_is_named` | A plan that omits `failing_test`, or sends it as `null`, still plans an ordinary task instead of being refused. |
| 5 | `goal_tool::tests::should_reject_plan_when_failing_test_is_not_a_command_string` | An empty or non-string `failing_test` refuses the plan and names the task, rather than planning an ordinary task that skips the failing-base check. |
| 5 | `goal_tool::tests::should_describe_failing_test_in_the_plan_tool_schema` | The plan tool tells the keeper model which grant a failing test needs; without it such tasks are planned and then refused at dispatch. |
| 1 | `tests/serve_host_managed.rs::serve_host_managed::serve_host_managed_recovers_a_fleet_task_after_the_server_is_sigkilled` | A real server killed with SIGKILL in the middle of a fleet task is followed by one that, with nobody connected, commits, verifies and delivers what the dead worker left without calling the worker's model (macOS, real sandbox). |

## Agent/peer profile-scoped delivery (#2081, UPCR-2026-R8C3A1D2E)

| Cat. | Exact test | Guard |
|---|---|---|

## /app deprecation (RFC #3262, step 1)

| Cat. | Exact test | Guard |
|---|---|---|

## Goal-ledger billing correctness (#2083/#2084)

| Cat. | Exact test | Guard |
|---|---|---|
| 4 | `autonomy::agent_orchestrator::tests::should_settle_a_live_charge_additively_into_the_existing_ledger_row` | A live turn charge settles against a stable counter base, so spend survives a writer whose in-memory base lags the row; a row-less first charge creates the row from that base instead of losing the delta. |
| 4 | `autonomy::agent_orchestrator::tests::should_settle_an_autonomous_turn_charge_additively_into_the_ledger` | The autonomous `record_goal_turn` accountant settles the turn's spend additively into the durable row when handed the profile data dir, so a continuation charged on a stale restored base is not dropped by the next absolute transition sync; a `None` dir skips the durable settle while the in-memory charge still lands (#2083). |
| 4 | `autonomy::agent_orchestrator::tests::should_count_a_live_charge_once_in_either_snapshot_and_charge_order` | Driving the production transition sync and additive offload in both commit orders counts one five-token/five-second turn exactly once; snapshot-first regressed from 25 to 30 before the fix. |
| 3 | `autonomy::agent_orchestrator::tests::should_evict_only_dead_tombstones_when_the_cap_is_reached` | The cleared-goal tombstone cap evicts only entries whose turn is provably dead (in-flight marker gone); when every parked turn is still alive the map grows past the cap rather than dropping a legitimate late charge (#2084). |

## Peer handoffs of one turn (UPCR-2026-R9EE04597)

| Cat. | Exact test | Guard |
|---|---|---|
| 5 | `peers::handoff_tests::should_stage_every_peer_a_turn_hands_off_however_many` | One turn that hands off six peers through the tool the serve path wires gets all six staged, each with its `peer/staged` event; a fifth handoff used to be refused. |

## Windows deploy PATH self-check (#1483B)

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `commands::doctor::tests::should_cover_fresh_windows_path_and_deploy_root_in_install_candidates` | A fresh Windows PATH still yields install.ps1's default `~/.octos/bin`; HOME and USERPROFILE are scanned independently when they differ and deduped when equal, empty values are ignored, a custom OCTOS_PREFIX wins first, and deploy.ps1's default `C:\octos\bin` is scanned on Windows only. |
| 3 | `commands::doctor::tests::should_locate_an_off_path_install_and_point_at_its_directory` | A binary present only in the install dir is enumerated as `off PATH` (not "none found") and is not a warning, so doctor points at the exact directory to add to PATH. |

## Conversation episode handoff (T-0405, UPCR-2026-R3553E72B)

| Cat. | Exact test | Guard |
|---|---|---|
| 4 | `session_actor::conversation_episode_bridge_tests::gateway_bridge_hands_installed_compaction_to_conversation_memory` | The real gateway prompt-context bridge hands its installed compaction summary to the session's Conversation memory exactly once. |
| 4 | `conversation_episode::tests::handoff_writes_one_episode_per_session_across_bridges_and_restarts` | Both bridge shapes converge on one durable Conversation episode across repeated handoffs and cold re-reads; a real second compaction cannot replace the first summary, and a different session, profile, or workspace receives a distinct episode. |
| 4 | `conversation_episode::tests::concurrent_handoffs_converge_on_one_episode` | Concurrent compaction handoffs atomically insert once and do not duplicate recall/embedding work. |
| 4 | `conversation_episode::tests::pre_turn_handoff_takes_only_an_installed_compaction` | The pre-turn/direct producer hands off an already-installed compaction even when no in-loop bridge compaction fires, and a compaction whose durable snapshot failed cannot become the authoritative Conversation episode. |
| 4 | `conversation_episode::tests::degraded_handoffs_deduplicate_recall_and_embed_work` | Canonical and degraded handles suppress duplicate recall/embedding work in both orders; canonical backfills behind a completed degraded handoff, and reopened handles retain completion-based idempotency. |
| 4 | `conversation_episode::tests::incomplete_handoffs_are_retried_after_permit_drop` | Dropping canonical or degraded permits without completion retries downstream work after reopen and only then publishes completion; interrupted handoffs are not falsely acknowledged, and a completed handoff is not repeated after the real redb store is reopened. |
| 5 | `conversation_episode::tests::handoff_is_a_noop_without_compaction_memory_or_embedder` | No compaction, disabled memory, or a missing embedder cannot create an invisible or spurious Conversation episode. |

## MCP HTTP slow clients and connection cap (#1598)

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `commands::mcp_serve::http_limit_tests::slow_clients_time_out_and_connections_are_capped` | An unauthenticated client that connects and sends nothing cannot hold a connection slot (HTTP/1-only, header read timeout). Connections over the cap wait instead of being served, and an authenticated client trickling its body gets 408 instead of pinning the slot. |

## Diff-preview untracked fallback TOCTOU (#1646)

| Cat. | Exact test | Guard |
|---|---|---|
| 3 | `api::ui_protocol_transport::file_mutation_diff_toctou_tests::untracked_preview_never_follows_a_parent_swapped_after_validation` | After the canonical containment check, swapping a repo directory for an outside symlink cannot put outside bytes into the untracked-file preview; the in-repo file still renders as an added file, and an untracked FIFO is refused without blocking in `open()`. |

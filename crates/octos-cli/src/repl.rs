//! Interactive REPL commands, `/review` diff-review workflow, and prefix-scoped approvals
//! for `octos chat`.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;

use eyre::Result;
use octos_harness::{
    ExecPolicyDecision, ExecPolicyRules, Session, ToolCall, discover_extensions,
    discover_prompt_commands, suggest_exec_scope, try_expand_slash_command,
};
use octos_server::{harness_backend::convert_history, workspace_checkpoints::CheckpointManager};
use octos_store::Store;

pub(crate) enum ReplAction {
    Exit,
    Handled,
    RunPrompt { display: String, prompt: String },
}

/// Evaluate a CLI approval prompt supporting single-use (`y`), command-prefix (`p`),
/// full-tool (`a`), or deny (`N`) decisions.
pub(crate) fn prompt_cli_approval(
    call: &ToolCall,
    cwd: &Path,
    session_scopes: &Mutex<HashSet<String>>,
) -> bool {
    let exec_cmd = (call.name == "exec_command")
        .then(|| {
            call.arguments["cmd"]
                .as_str()
                .or_else(|| call.arguments["command"].as_str())
        })
        .flatten();

    {
        let guard = session_scopes.lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains(&call.name) {
            return true;
        }
        if let Some(cmd) = exec_cmd {
            let rules = ExecPolicyRules::from_approval_scopes(guard.iter().map(String::as_str));
            if matches!(rules.evaluate(cmd), ExecPolicyDecision::Allow(_)) {
                return true;
            }
        }
    }

    let suggested = exec_cmd.and_then(suggest_exec_scope);
    if let Some(ref scope) = suggested {
        let prefix = scope
            .strip_prefix(octos_harness::exec_policy::EXEC_SCOPE_PREFIX)
            .unwrap_or(scope);
        eprint!(
            "Allow {} in {} with {}? [y] once / [p] allow `{}` (session) / [a] allow tool / [N] deny: ",
            call.name,
            cwd.display(),
            call.arguments,
            prefix
        );
    } else {
        eprint!(
            "Allow {} in {} with {}? [y] once / [a] allow tool (session) / [N] deny: ",
            call.name,
            cwd.display(),
            call.arguments
        );
    }
    let _ = io::stderr().flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => true,
        "p" | "prefix" => {
            if let Some(scope) = suggested {
                session_scopes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(scope);
                true
            } else {
                false
            }
        }
        "a" | "always" | "all" => {
            session_scopes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(call.name.clone());
            true
        }
        _ => false,
    }
}

/// Handle a built-in REPL slash command or expand a `.octos/commands/*.md` prompt template.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_repl_input(
    raw: &str,
    workspace: &Path,
    data_dir: &Path,
    session: &mut Session,
    store: Option<&Store>,
    session_id: Option<&str>,
    checkpoints: &CheckpointManager,
) -> Result<ReplAction> {
    let trimmed = raw.trim();
    if matches!(trimmed, "/exit" | "/quit") {
        return Ok(ReplAction::Exit);
    }
    if trimmed == "/help" {
        eprintln!(
            "Built-in commands:\n\
             \x20 /help                     Show this help\n\
             \x20 /commands                 List project & user .octos/commands/*.md templates\n\
             \x20 /plan                     Show current structured plan checklist\n\
             \x20 /tree                     Show session message tree & branches\n\
             \x20 /switch <msg_id|root>     Switch active branch leaf in this session\n\
             \x20 /checkpoints              List persistent workspace file checkpoints\n\
             \x20 /restore <checkpoint_id>  Restore workspace files to a checkpoint\n\
             \x20 /extensions               List loaded workspace/user JS extensions\n\
             \x20 /review [base_ref]        Run a focused code review on the current git diff\n\
             \x20 /exit | /quit             Exit interactive chat"
        );
        return Ok(ReplAction::Handled);
    }
    if trimmed == "/commands" {
        let cmds = discover_prompt_commands(workspace, Some(data_dir));
        if cmds.is_empty() {
            eprintln!(
                "No custom commands found in .octos/commands/ or {}/commands/.",
                data_dir.display()
            );
        } else {
            for cmd in cmds {
                let hint = cmd
                    .info
                    .argument_hint
                    .as_deref()
                    .map(|h| format!(" {h}"))
                    .unwrap_or_default();
                eprintln!(
                    "  /{}{} [{}] — {}",
                    cmd.info.name, hint, cmd.info.source, cmd.info.description
                );
            }
        }
        return Ok(ReplAction::Handled);
    }
    if trimmed == "/plan" {
        let items = session.plan();
        if items.is_empty() {
            eprintln!("No active plan recorded in this session.");
        } else {
            for item in items {
                let mark = match item.status.as_str() {
                    "completed" => "[x]",
                    "in_progress" => "[>]",
                    _ => "[ ]",
                };
                eprintln!("  {mark} {}", item.step);
            }
        }
        return Ok(ReplAction::Handled);
    }
    if trimmed == "/extensions" {
        let exts = discover_extensions(workspace, Some(data_dir));
        if exts.is_empty() {
            eprintln!("No JS extensions loaded.");
        } else {
            for ext in exts {
                let info = ext.info();
                eprintln!(
                    "  {} [{}] tools={:?} hooks={:?}",
                    info.name, info.source, info.tools, info.hooks
                );
            }
        }
        return Ok(ReplAction::Handled);
    }
    if trimmed == "/tree" {
        match (store, session_id) {
            (Some(s), Some(sid)) => {
                let tree = s.get_session_tree(sid)?;
                if tree.nodes.is_empty() {
                    eprintln!("Session tree is empty.");
                } else {
                    for node in tree.nodes {
                        let active = if tree.active_leaf_id.as_deref() == Some(node.id.as_str()) {
                            "*"
                        } else if node.is_active_path {
                            "|"
                        } else {
                            " "
                        };
                        eprintln!(
                            "  {active} #{} [{}] {} — {}",
                            node.seq, node.role, node.id, node.preview
                        );
                        if let Some(sum) = node.branch_summary {
                            eprintln!("      summary: {sum}");
                        }
                    }
                }
            }
            _ => eprintln!("Pass --session <id> (or run in a tracked session) to inspect /tree."),
        }
        return Ok(ReplAction::Handled);
    }
    if let Some(rest) = trimmed.strip_prefix("/switch") {
        let arg = rest.trim();
        if arg.is_empty() {
            eprintln!("Usage: /switch <message_id|root>");
            return Ok(ReplAction::Handled);
        }
        match (store, session_id) {
            (Some(s), Some(sid)) => {
                let target = if arg.eq_ignore_ascii_case("root") {
                    None
                } else {
                    Some(arg)
                };
                let sw = s.switch_session_branch(sid, target, None)?;
                session.replace_history(convert_history(&sw.messages));
                eprintln!(
                    "Switched active branch to {} ({} messages active).",
                    sw.active_leaf_id.as_deref().unwrap_or("root"),
                    sw.messages.len()
                );
            }
            _ => eprintln!("Pass --session <id> to switch branches."),
        }
        return Ok(ReplAction::Handled);
    }
    if trimmed == "/checkpoints" {
        match session_id {
            Some(sid) => {
                let list = checkpoints.list_checkpoints(sid);
                if list.is_empty() {
                    eprintln!("No workspace checkpoints recorded for session `{sid}`.");
                } else {
                    for chk in list {
                        eprintln!(
                            "  {} ({} changed) — {}",
                            chk.checkpoint_id, chk.changed_files, chk.label
                        );
                    }
                }
            }
            None => eprintln!("Pass --session <id> to list checkpoints."),
        }
        return Ok(ReplAction::Handled);
    }
    if let Some(rest) = trimmed.strip_prefix("/restore") {
        let chk_id = rest.trim();
        if chk_id.is_empty() {
            eprintln!("Usage: /restore <checkpoint_id>");
            return Ok(ReplAction::Handled);
        }
        match session_id {
            Some(sid) => {
                let res = checkpoints.restore_checkpoint(sid, chk_id)?;
                eprintln!(
                    "Restored checkpoint `{}` (removed {} added, restored {} modified, recreated {} deleted).",
                    res.checkpoint_id,
                    res.removed_added_files.len(),
                    res.restored_modified_files.len(),
                    res.recreated_deleted_files.len()
                );
            }
            None => eprintln!("Pass --session <id> to restore checkpoints."),
        }
        return Ok(ReplAction::Handled);
    }
    if trimmed == "/review" || trimmed.starts_with("/review ") {
        let base_ref = trimmed.strip_prefix("/review").unwrap_or("").trim();
        let prompt = build_review_prompt(base_ref);
        return Ok(ReplAction::RunPrompt {
            display: trimmed.to_string(),
            prompt,
        });
    }
    if let Some((info, expanded)) = try_expand_slash_command(trimmed, workspace, Some(data_dir)) {
        eprintln!("[command /{} ({})]", info.name, info.source);
        return Ok(ReplAction::RunPrompt {
            display: trimmed.to_string(),
            prompt: expanded,
        });
    }

    Ok(ReplAction::RunPrompt {
        display: trimmed.to_string(),
        prompt: trimmed.to_string(),
    })
}

pub(crate) fn build_review_prompt(base_ref: &str) -> String {
    let diff_cmd = if base_ref.is_empty() {
        "git status --short && git diff HEAD".to_string()
    } else {
        format!("git status --short && git diff {base_ref}...HEAD")
    };
    format!(
        "Perform a thorough, high-signal code review of the current workspace changes.\n\
         1. Run `{diff_cmd}` (read-only inspection) and inspect any modified files in full where context matters.\n\
         2. Focus strictly on real defects: correctness bugs, security/authorization flaws, race conditions, data loss, and regressions.\n\
         3. Report findings ranked by severity (Critical / High / Medium / Low) with exact `path:line` references, concrete impact, and minimal fix suggestions. If no substantive issues exist, state that clearly without inventing nitpicks."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repl_expands_review_and_custom_commands_and_switches_tree() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".octos/commands")).unwrap();
        std::fs::write(
            ws.join(".octos/commands/check.md"),
            "---\ndescription: Run targeted check\n---\nVerify crate $1 thoroughly.",
        )
        .unwrap();

        let store = Store::open(&data).unwrap();
        let (sess, _) = store
            .open_or_create_session(
                Some("ses_cli"),
                "local",
                "local",
                &ws.to_string_lossy(),
                None,
                None,
            )
            .unwrap();
        let m1 = store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "user",
                "first",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        let _m2 = store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "assistant",
                "reply",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();

        let checkpoints = CheckpointManager::new(data.clone());
        let mut session = Session::new(&ws).unwrap();

        match handle_repl_input(
            "/review main",
            &ws,
            &data,
            &mut session,
            Some(&store),
            Some(&sess.session_id),
            &checkpoints,
        )
        .unwrap()
        {
            ReplAction::RunPrompt { prompt, .. } => {
                assert!(prompt.contains("git diff main...HEAD"))
            }
            _ => panic!("expected RunPrompt for /review"),
        }

        match handle_repl_input(
            "/check octos-kernel",
            &ws,
            &data,
            &mut session,
            Some(&store),
            Some(&sess.session_id),
            &checkpoints,
        )
        .unwrap()
        {
            ReplAction::RunPrompt { prompt, .. } => {
                assert_eq!(prompt, "Verify crate octos-kernel thoroughly.")
            }
            _ => panic!("expected RunPrompt for /check"),
        }

        match handle_repl_input(
            &format!("/switch {}", m1.id),
            &ws,
            &data,
            &mut session,
            Some(&store),
            Some(&sess.session_id),
            &checkpoints,
        )
        .unwrap()
        {
            ReplAction::Handled => assert_eq!(session.history().len(), 1),
            _ => panic!("expected Handled for /switch"),
        }
    }
}

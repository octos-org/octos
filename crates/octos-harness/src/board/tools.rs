//! Model-visible agent blackboard tools (`board_*`).

use async_trait::async_trait;
use octos_kernel::{Output, Tools};
use octos_llm::{ToolCall, ToolSpec};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{BoardHandle, BoardTaskStatus, MAX_BOARD_READ_LIMIT};

pub const BOARD_TOOL_NAMES: &[&str] = &[
    "board_post",
    "board_read",
    "board_task_create",
    "board_task_list",
    "board_task_claim",
    "board_task_update",
];

pub(crate) struct BoardTools<'a> {
    pub(crate) handle: &'a BoardHandle,
    pub(crate) allowed: Option<&'a [String]>,
}

fn spec(name: &str, description: &str, required: &[&str], properties: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters: json!({
            "type": "object",
            "properties": properties,
            "required": required,
        }),
    }
}

fn all_board_specs() -> Vec<ToolSpec> {
    let string = json!({"type": "string"});
    let int = json!({"type": "integer", "minimum": 0});
    vec![
        spec(
            "board_post",
            "Post a concise finding, plan update, or handoff note to the shared agent blackboard. Supports `@mentions` (to wake collaborating peers) and optional `oasp_anchor_id` (to relay an OASP semantic KV anchor for zero-recompute fork).",
            &["topic", "body"],
            json!({
                "topic": {
                    "type": "string",
                    "description": "Short topic tag (e.g. `findings`, `architecture`, `review`, `handoff`)."
                },
                "body": {
                    "type": "string",
                    "description": "Concise markdown body with verified facts, paths, or decisions (max 32 KiB)."
                },
                "mentions": {
                    "type": "array",
                    "items": string,
                    "description": "Optional agent/peer slugs to notify (inline `@slug` in body is also extracted)."
                },
                "oasp_anchor_id": {
                    "type": "string",
                    "description": "Optional OASP semantic anchor boundary_id to share with collaborating agents."
                }
            }),
        ),
        spec(
            "board_read",
            "Read posts from the shared agent blackboard incrementally since `since_seq` (bounded to at most 50 posts per call).",
            &[],
            json!({
                "since_seq": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Return posts with `seq > since_seq` (default 0)."
                },
                "topic": {
                    "type": "string",
                    "description": "Optional exact topic filter."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_BOARD_READ_LIMIT,
                    "description": "Maximum number of posts to return (default 20, max 50)."
                }
            }),
        ),
        spec(
            "board_task_create",
            "Create a shared task node in the blackboard task DAG (max 256 tasks per board). Specify `blocked_by` task IDs for dependencies and `write_scopes` for files/directories the task will modify.",
            &["title"],
            json!({
                "title": string,
                "description": string,
                "blocked_by": {
                    "type": "array",
                    "items": string,
                    "description": "Task IDs on this board that must be `completed` before this task can be claimed."
                },
                "write_scopes": {
                    "type": "array",
                    "items": string,
                    "description": "Workspace-relative file or directory paths this task plans to modify (used for advisory overlap warnings)."
                }
            }),
        ),
        spec(
            "board_task_list",
            "List tasks on the shared blackboard, optionally filtered by `status` or `owner`, including each task's `revision` needed for CAS claim/update.",
            &[],
            json!({
                "status": {
                    "type": "string",
                    "enum": ["open", "in_progress", "blocked", "completed", "failed"]
                },
                "owner": string
            }),
        ),
        spec(
            "board_task_claim",
            "Claim an open/blocked task using optimistic CAS (`expected_revision`). Fails cleanly if revision changed or if any `blocked_by` dependency is not yet completed; returns advisory `scope_warnings` if another in-progress task overlaps `write_scopes`.",
            &["task_id", "expected_revision"],
            json!({
                "task_id": string,
                "expected_revision": int
            }),
        ),
        spec(
            "board_task_update",
            "Update a blackboard task's status (`open`, `blocked`, `completed`, `failed`) and `result_summary` using optimistic CAS (`expected_revision`).",
            &["task_id", "expected_revision", "status"],
            json!({
                "task_id": string,
                "expected_revision": int,
                "status": {
                    "type": "string",
                    "enum": ["open", "in_progress", "blocked", "completed", "failed"]
                },
                "result_summary": string
            }),
        ),
    ]
}

fn json_ok(val: Value) -> Output {
    let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
    crate::tools::Output::text(text).into()
}

fn str_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[async_trait]
impl Tools for BoardTools<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = all_board_specs();
        if let Some(allowed) = self.allowed {
            specs.retain(|s| allowed.iter().any(|name| name == &s.name));
        }
        specs
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        matches!(call.name.as_str(), "board_read" | "board_task_list")
    }

    async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
        if let Some(allowed) = self.allowed
            && !allowed.iter().any(|name| name == &call.name)
        {
            return Output::error(format!("tool `{}` is unavailable", call.name));
        }
        match call.name.as_str() {
            "board_post" => {
                let Some(topic) = call.arguments["topic"].as_str() else {
                    return Output::error("board_post requires `topic`");
                };
                let Some(body) = call.arguments["body"].as_str() else {
                    return Output::error("board_post requires `body`");
                };
                let mentions = str_list(&call.arguments, "mentions");
                let anchor = call.arguments["oasp_anchor_id"].as_str();
                match self.handle.post(topic, body, &mentions, anchor) {
                    Ok(post) => json_ok(json!({ "post": post })),
                    Err(err) => Output::error(err.to_string()),
                }
            }
            "board_read" => {
                let since_seq = call.arguments["since_seq"].as_u64().unwrap_or(0);
                let topic = call.arguments["topic"].as_str();
                let limit = call.arguments["limit"]
                    .as_u64()
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(20);
                match self.handle.read(since_seq, topic, limit) {
                    Ok(posts) => {
                        let last_seq = posts.last().map_or(since_seq, |p| p.seq);
                        json_ok(json!({
                            "board_id": self.handle.board_id(),
                            "last_seq": last_seq,
                            "posts": posts,
                        }))
                    }
                    Err(err) => Output::error(err.to_string()),
                }
            }
            "board_task_create" => {
                let Some(title) = call.arguments["title"].as_str() else {
                    return Output::error("board_task_create requires `title`");
                };
                let description = call.arguments["description"].as_str().unwrap_or("");
                let blocked_by = str_list(&call.arguments, "blocked_by");
                let write_scopes = str_list(&call.arguments, "write_scopes");
                match self
                    .handle
                    .task_create(title, description, &blocked_by, &write_scopes)
                {
                    Ok(task) => json_ok(json!({ "task": task })),
                    Err(err) => Output::error(err.to_string()),
                }
            }
            "board_task_list" => {
                let status = match call.arguments.get("status").and_then(Value::as_str) {
                    Some(raw) => match BoardTaskStatus::parse(raw) {
                        Ok(s) => Some(s),
                        Err(err) => return Output::error(err.to_string()),
                    },
                    None => None,
                };
                let owner = call.arguments["owner"].as_str();
                match self.handle.task_list(status, owner) {
                    Ok(tasks) => json_ok(json!({
                        "board_id": self.handle.board_id(),
                        "tasks": tasks,
                    })),
                    Err(err) => Output::error(err.to_string()),
                }
            }
            "board_task_claim" => {
                let Some(task_id) = call.arguments["task_id"].as_str() else {
                    return Output::error("board_task_claim requires `task_id`");
                };
                let Some(expected_revision) = call.arguments["expected_revision"].as_u64() else {
                    return Output::error("board_task_claim requires integer `expected_revision`");
                };
                match self.handle.task_claim(task_id, expected_revision) {
                    Ok(outcome) => json_ok(json!({
                        "task": outcome.task,
                        "scope_warnings": outcome.scope_warnings,
                    })),
                    Err(err) => Output::error(err.to_string()),
                }
            }
            "board_task_update" => {
                let Some(task_id) = call.arguments["task_id"].as_str() else {
                    return Output::error("board_task_update requires `task_id`");
                };
                let Some(expected_revision) = call.arguments["expected_revision"].as_u64() else {
                    return Output::error("board_task_update requires integer `expected_revision`");
                };
                let Some(status_raw) = call.arguments["status"].as_str() else {
                    return Output::error("board_task_update requires `status`");
                };
                let status = match BoardTaskStatus::parse(status_raw) {
                    Ok(s) => s,
                    Err(err) => return Output::error(err.to_string()),
                };
                let result_summary = call.arguments["result_summary"].as_str();
                match self
                    .handle
                    .task_update(task_id, expected_revision, status, result_summary)
                {
                    Ok(task) => json_ok(json!({ "task": task })),
                    Err(err) => Output::error(err.to_string()),
                }
            }
            other => Output::error(format!("unknown board tool `{other}`")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::board::{BoardNotifier, BoardPost, BoardTask};

    struct CountingNotifier {
        posts: AtomicUsize,
        tasks: AtomicUsize,
    }

    impl BoardNotifier for CountingNotifier {
        fn on_post(&self, _post: &BoardPost) {
            self.posts.fetch_add(1, Ordering::Relaxed);
        }
        fn on_task_updated(&self, _task: &BoardTask) {
            self.tasks.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn board_tools_support_posts_dag_cas_and_notifications() {
        let notifier = Arc::new(CountingNotifier {
            posts: AtomicUsize::new(0),
            tasks: AtomicUsize::new(0),
        });
        let handle = BoardHandle::in_memory("b1", "lead").with_notifier(notifier.clone());
        let tools = BoardTools {
            handle: &handle,
            allowed: None,
        };
        let cancel = CancellationToken::new();

        // Post with mention + anchor.
        let post_out = tools
            .run(
                &ToolCall {
                    id: "c1".into(),
                    name: "board_post".into(),
                    arguments: json!({
                        "topic": "findings",
                        "body": "Check @reviewer on auth flow",
                        "oasp_anchor_id": "anc-42"
                    }),
                    invalid_arguments: false,
                    signature: None,
                },
                &cancel,
            )
            .await;
        assert!(!post_out.is_error);
        assert!(handle.has_anchor("anc-42"));
        assert_eq!(notifier.posts.load(Ordering::Relaxed), 1);

        // Create two tasks where task 2 depends on task 1.
        let t1_out = tools
            .run(
                &ToolCall {
                    id: "c2".into(),
                    name: "board_task_create".into(),
                    arguments: json!({
                        "title": "Audit store",
                        "write_scopes": ["crates/octos-store/src"]
                    }),
                    invalid_arguments: false,
                    signature: None,
                },
                &cancel,
            )
            .await;
        assert!(!t1_out.is_error);
        let t1_json: Value = serde_json::from_str(match &t1_out.content[0] {
            octos_llm::Block::Text { text } => text,
            _ => panic!("expected text"),
        })
        .unwrap();
        let t1_id = t1_json["task"]["id"].as_str().unwrap().to_string();

        let t2_out = tools
            .run(
                &ToolCall {
                    id: "c3".into(),
                    name: "board_task_create".into(),
                    arguments: json!({
                        "title": "Patch server",
                        "blocked_by": [t1_id],
                        "write_scopes": ["crates/octos-store/src/board.rs"]
                    }),
                    invalid_arguments: false,
                    signature: None,
                },
                &cancel,
            )
            .await;
        assert!(!t2_out.is_error);
        let t2_json: Value = serde_json::from_str(match &t2_out.content[0] {
            octos_llm::Block::Text { text } => text,
            _ => panic!("expected text"),
        })
        .unwrap();
        let t2_id = t2_json["task"]["id"].as_str().unwrap().to_string();

        // Claiming t2 fails because t1 is not completed.
        let blocked_claim = tools
            .run(
                &ToolCall {
                    id: "c4".into(),
                    name: "board_task_claim".into(),
                    arguments: json!({ "task_id": t2_id, "expected_revision": 1 }),
                    invalid_arguments: false,
                    signature: None,
                },
                &cancel,
            )
            .await;
        assert!(blocked_claim.is_error);

        // Claim & complete t1, then claim t2.
        let claim1 = tools
            .run(
                &ToolCall {
                    id: "c5".into(),
                    name: "board_task_claim".into(),
                    arguments: json!({ "task_id": t1_id, "expected_revision": 1 }),
                    invalid_arguments: false,
                    signature: None,
                },
                &cancel,
            )
            .await;
        assert!(!claim1.is_error);

        let complete1 = tools
            .run(
                &ToolCall {
                    id: "c6".into(),
                    name: "board_task_update".into(),
                    arguments: json!({
                        "task_id": t1_id,
                        "expected_revision": 2,
                        "status": "completed",
                        "result_summary": "Done"
                    }),
                    invalid_arguments: false,
                    signature: None,
                },
                &cancel,
            )
            .await;
        assert!(!complete1.is_error);

        let claim2 = tools
            .run(
                &ToolCall {
                    id: "c7".into(),
                    name: "board_task_claim".into(),
                    arguments: json!({ "task_id": t2_id, "expected_revision": 1 }),
                    invalid_arguments: false,
                    signature: None,
                },
                &cancel,
            )
            .await;
        assert!(!claim2.is_error);
        assert_eq!(notifier.tasks.load(Ordering::Relaxed), 5);
    }
}

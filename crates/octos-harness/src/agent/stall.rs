use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;

use octos_kernel::Output;
use octos_llm::ToolCall;
use serde_json::Value;

use crate::{context, tools};

const REPEAT_WINDOW: usize = 12;
pub(super) const REPEAT_THRESHOLD: u8 = 3;
const MAX_MARKER_OUTPUT_BYTES: usize = 512;

/// Conservatively check that a shell prefix consists solely of read-only inspection
/// commands with no redirections, command substitutions, or backgrounding.
pub(crate) fn is_read_only_shell_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut segments: Vec<&str> = Vec::new();
    let mut seg_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'\n' | b'\r') {
            return false;
        }
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if !in_single && b == b'\\' {
            escape = true;
            i += 1;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && (b == b'`' || (b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(')) {
            return false;
        }
        if !in_single && !in_double {
            if matches!(b, b'>' | b'<' | b'(' | b')') {
                return false;
            }
            if b == b';' {
                segments.push(&prefix[seg_start..i]);
                seg_start = i + 1;
            } else if b == b'&' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                    segments.push(&prefix[seg_start..i]);
                    seg_start = i + 2;
                    i += 2;
                    continue;
                }
                return false;
            } else if b == b'|' {
                segments.push(&prefix[seg_start..i]);
                if i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                    seg_start = i + 2;
                    i += 2;
                    continue;
                }
                seg_start = i + 1;
            }
        }
        i += 1;
    }
    if in_single || in_double || escape {
        return false;
    }
    segments.push(&prefix[seg_start..]);
    if segments.is_empty() {
        return false;
    }
    for seg in segments {
        let seg = seg.trim();
        let Some(word) = seg.split_ascii_whitespace().next() else {
            return false;
        };
        if !matches!(
            word,
            "cd" | "pwd"
                | "ls"
                | "cat"
                | "head"
                | "tail"
                | "grep"
                | "egrep"
                | "fgrep"
                | "wc"
                | "cut"
                | "tr"
                | "stat"
                | "which"
                | "nl"
                | "dirname"
                | "basename"
                | "realpath"
                | "readlink"
                | "echo"
                | "printf"
                | "test"
                | "["
        ) {
            return false;
        }
    }
    true
}

/// Fail-closed check whether a shell command is purely read-only inspection
/// (for exploration-budget tracking: read-only shell commands must NOT reset
/// consecutive read-only exploration budgets, even though `exec_command` still
/// goes through normal approval/serialization).
pub(crate) fn is_read_only_shell_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut segments: Vec<&str> = Vec::new();
    let mut seg_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'\n' | b'\r') {
            return false;
        }
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if !in_single && b == b'\\' {
            escape = true;
            i += 1;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && (b == b'`' || (b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(')) {
            return false;
        }
        if !in_single && !in_double {
            if matches!(b, b'>' | b'<' | b'(' | b')') {
                return false;
            }
            if b == b';' {
                segments.push(&trimmed[seg_start..i]);
                seg_start = i + 1;
            } else if b == b'&' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                    segments.push(&trimmed[seg_start..i]);
                    seg_start = i + 2;
                    i += 2;
                    continue;
                }
                return false;
            } else if b == b'|' {
                segments.push(&trimmed[seg_start..i]);
                if i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                    seg_start = i + 2;
                    i += 2;
                    continue;
                }
                seg_start = i + 1;
            }
        }
        i += 1;
    }
    if in_single || in_double || escape {
        return false;
    }
    segments.push(&trimmed[seg_start..]);
    if segments.is_empty() {
        return false;
    }
    segments.into_iter().all(is_read_only_shell_segment)
}

fn is_read_only_shell_segment(seg: &str) -> bool {
    let mut tokens = seg.split_ascii_whitespace();
    let Some(mut word) = tokens.next() else {
        return false;
    };
    // Skip leading `VAR=val` env assignments (rejecting PATH/LD_*/DYLD_*).
    while let Some((k, _)) = word.split_once('=') {
        if k.is_empty()
            || matches!(k, "PATH" | "IFS")
            || k.starts_with("LD_")
            || k.starts_with("DYLD_")
        {
            return false;
        }
        let Some(next) = tokens.next() else {
            return false;
        };
        word = next;
    }
    let rest: Vec<&str> = tokens.collect();
    match word {
        "cd" | "pwd" | "ls" | "cat" | "head" | "tail" | "grep" | "egrep" | "fgrep" | "rg"
        | "ag" | "fd" | "wc" | "cut" | "tr" | "stat" | "which" | "nl" | "dirname" | "basename"
        | "realpath" | "readlink" | "echo" | "printf" | "test" | "[" | "file" | "tree" | "du"
        | "df" | "uname" | "id" | "whoami" | "date" | "diff" | "cmp" | "comm" | "uniq" | "jq"
        | "bat" | "less" | "more" => true,
        "sort" => !rest
            .iter()
            .any(|t| *t == "-o" || t.starts_with("-o") || t.starts_with("--output")),
        "sed" => !rest
            .iter()
            .any(|t| *t == "-i" || t.starts_with("-i") || t.starts_with("--in-place")),
        "awk" => !seg.contains("system(") && !seg.contains("getline"),
        "find" => !rest.iter().any(|t| {
            matches!(
                *t,
                "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-delete"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        "git" => is_read_only_git(&rest),
        _ => false,
    }
}

fn is_read_only_git(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == "-C" || a == "--git-dir" || a == "--work-tree" {
            i += 2;
            continue;
        }
        if a == "-c" || a.starts_with("--config") {
            return false;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return match a {
            "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "grep"
            | "blame" | "describe" | "shortlog" | "cat-file" | "rev-list" | "merge-base" => true,
            "branch" => !args[i + 1..].iter().any(|f| {
                matches!(
                    *f,
                    "-d" | "-D" | "-m" | "-M" | "-c" | "-C" | "--delete" | "--move" | "--copy"
                )
            }),
            "tag" => {
                args[i + 1..].is_empty()
                    || args[i + 1..]
                        .iter()
                        .all(|f| matches!(*f, "-l" | "--list" | "-n" | "--sort"))
            }
            _ => false,
        };
    }
    false
}

/// Strip a trailing bare static-literal marker `echo` clause (e.g. `; echo END97`,
/// `&& echo "DONE 1"`) from a conservatively read-only shell command.
/// Rejects mutating prefixes, flags (`-n`, `'-n'`), globs/expansions, and multi-token args.
pub(super) fn strip_trailing_marker_echo(cmd: &str) -> Option<(&str, String)> {
    let trimmed = cmd.trim_end().trim_end_matches(';').trim_end();
    let bytes = trimmed.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut last_sep: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if !in_single && b == b'\\' {
            escape = true;
            i += 1;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if b == b';' {
                last_sep = Some((i, i + 1));
            } else if b == b'&' && i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                last_sep = Some((i, i + 2));
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    if in_single || in_double || escape {
        return None;
    }
    let (sep_start, sep_end) = last_sep?;
    let prefix = trimmed[..sep_start].trim();
    let tail = trimmed[sep_end..].trim();
    if prefix.is_empty() || !is_read_only_shell_prefix(prefix) {
        return None;
    }
    let rest = tail.strip_prefix("echo")?;
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let arg_raw = rest.trim();
    if arg_raw.is_empty() || arg_raw.contains(['\n', '\r']) {
        return None;
    }
    let marker = if arg_raw.len() >= 2 && arg_raw.starts_with('\'') && arg_raw.ends_with('\'') {
        let inner = &arg_raw[1..arg_raw.len() - 1];
        if inner.contains('\'') {
            return None;
        }
        inner.to_owned()
    } else if arg_raw.len() >= 2 && arg_raw.starts_with('"') && arg_raw.ends_with('"') {
        let inner = &arg_raw[1..arg_raw.len() - 1];
        if inner.contains(['"', '\\', '$', '`']) {
            return None;
        }
        inner.to_owned()
    } else {
        // Unquoted marker must be a single static token without shell metacharacters or globs.
        if arg_raw.chars().any(|ch| {
            ch.is_ascii_whitespace()
                || matches!(
                    ch,
                    '\'' | '"'
                        | '\\'
                        | '$'
                        | '`'
                        | '>'
                        | '<'
                        | '|'
                        | '&'
                        | ';'
                        | '('
                        | ')'
                        | '*'
                        | '?'
                        | '['
                        | ']'
                        | '~'
                        | '{'
                        | '}'
                        | '#'
                )
        }) {
            return None;
        }
        arg_raw.to_owned()
    };
    if marker.is_empty() || marker.starts_with('-') {
        return None;
    }
    Some((prefix, marker))
}

struct RecentCall {
    key: (String, Value),
    outcome: (bool, String),
    executions: u8,
    skips: u8,
    marker: Option<(Value, (bool, String))>,
}

#[derive(Default)]
pub(super) struct RepeatTracker {
    /// An explicitly named destination is work the user asked for.
    pub(super) instruction: Option<String>,
    /// Each execution carries forward its count while the previous occurrence
    /// is still in the window. A six-step cycle only fits twice in 12 entries.
    recent: VecDeque<RecentCall>,
    /// Separate bounded window of recently seen successful `exec_command`
    /// `(key, outcome)` pairs so alternating two fixed successful commands (A, B, A, B...)
    /// cannot endlessly reset novelty. Cleared only on explicit file writes.
    seen_execs: VecDeque<((String, Value), (bool, String))>,
    /// Separate bounded window of recently seen verified `(skeleton, outcome)` pairs so
    /// interleaved already-seen commands cannot reset marker-echo stagnation. Cleared only
    /// on explicit file writes; never resurrects evicted `marker_skips`.
    seen_markers: VecDeque<(Value, (bool, String))>,
    /// Skip counts for marker-echo stagnation loops; cleared on progress, changed output, or eviction.
    marker_skips: HashMap<Value, u8>,
}

impl RepeatTracker {
    #[cfg(test)]
    pub(super) fn clear_all(&mut self) {
        self.recent.clear();
        self.seen_execs.clear();
        self.seen_markers.clear();
        self.marker_skips.clear();
    }

    // Separate from permission checks. Shell commands participate in loop
    // detection regardless of the access they require to run.
    fn tracks_query_progress(call: &ToolCall) -> bool {
        matches!(call.name.as_str(), "read_file" | "search")
            || (call.name == "exec_command" && call.arguments.get("job_id").is_none())
    }

    /// Use the same command and directory for both supported spellings.
    /// The original call still goes to authorization and execution unchanged.
    fn arguments(call: &ToolCall) -> Value {
        let mut args = canonical(&call.arguments);
        if call.name == "exec_command"
            && let Some(fields) = args.as_object_mut()
            && !fields.contains_key("job_id")
        {
            for (name, alias) in [("cmd", "command"), ("cwd", "workdir")] {
                if let Some(value) = fields.remove(alias)
                    && !fields.get(name).is_some_and(Value::is_string)
                {
                    fields.insert(name.into(), value);
                }
            }
            if fields.get("cwd").and_then(Value::as_str) == Some(".") {
                fields.remove("cwd");
            }
        }
        args
    }

    fn raw_output_text(output: &Output) -> String {
        let mut text = String::new();
        for block in &output.content {
            if let octos_llm::Block::Text { text: chunk } = block {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(chunk);
            }
        }
        text
    }

    fn observed_output(call: &ToolCall, output: &Output) -> (bool, String) {
        let mut text = Self::raw_output_text(output);
        // Spill files have a new name for every execution. Normalize only the
        // generated header in the digest, leaving the actual tool output intact.
        if call.name == "exec_command"
            && text.starts_with("Exit: ")
            && let Some((status, rest)) = text.split_once('\n')
            && let Some(header) = rest.lines().next()
            && header.starts_with("[output truncated (showing tail of ")
            && header.ends_with(" — inspect with read_file/search]")
        {
            static SPILL_NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"octos-cmd-[0-9]+-[0-9]+\.log").unwrap()
            });
            if let Some(name) = SPILL_NAME.find(header) {
                let start = status.len() + 1;
                text.replace_range(start + name.start()..start + name.end(), "octos-cmd.log");
            }
        }
        // File reads, searches and command output already have byte limits.
        // A change in the middle is progress even if both ends are unchanged.
        // MCP text is already bounded by the transport. Keep the middle of a
        // readback too, since that is often the only part an edit changes.
        if !Self::tracks_query_progress(call) && !call.name.starts_with("mcp__") {
            context::truncate(&mut text, 512);
        }
        (output.is_error, text)
    }

    fn marker_skeleton(call: &ToolCall) -> Option<(Value, String)> {
        if call.name != "exec_command" || tools::read_only(call) {
            return None;
        }
        let cmd = call
            .arguments
            .get("cmd")
            .and_then(Value::as_str)
            .or_else(|| call.arguments.get("command").and_then(Value::as_str))?;
        let (prefix, marker) = strip_trailing_marker_echo(cmd)?;
        let mut args = Self::arguments(call);
        if let Some(obj) = args.as_object_mut() {
            obj.insert("cmd".into(), Value::String(prefix.to_owned()));
        }
        Some((args, marker))
    }

    /// Return the exact, un-truncated underlying output ONLY when the trailing non-empty line
    /// matches `marker` and the remaining output fits completely within `MAX_MARKER_OUTPUT_BYTES`.
    fn marker_outcome_digest(output: &Output, marker: &str) -> Option<(bool, String)> {
        let raw = Self::raw_output_text(output);
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        let stripped = match trimmed.rsplit_once('\n') {
            Some((head, last)) if last == marker => head,
            None if trimmed == marker => "",
            _ => return None,
        };
        if stripped.len() > MAX_MARKER_OUTPUT_BYTES {
            return None;
        }
        Some((output.is_error, stripped.to_owned()))
    }

    /// Consecutive successes with the same result can stall in two ways:
    /// repeated extensions of old text, or an identical proposal that ignores
    /// the feedback from a skipped call.
    pub(super) fn stalled_query(&self, call: &ToolCall) -> bool {
        if !Self::tracks_query_progress(call) || call.invalid_arguments {
            return false;
        }
        let Some(last) = self.recent.back() else {
            return false;
        };
        let count = usize::from(REPEAT_THRESHOLD);
        if self.recent.len() < count || last.outcome.0 || last.outcome.1.is_empty() {
            return false;
        }
        let args = Self::arguments(call);
        let mut next = &args;
        for prev in self.recent.iter().rev().take(count) {
            let ignored_feedback = last.skips > 0 && prev.key.1 == *next;
            if prev.key.0 != call.name
                || prev.outcome != last.outcome
                || !(ignored_feedback || appends_old_text(&call.name, &prev.key.1, next))
            {
                return false;
            }
            next = &prev.key.1;
        }
        true
    }

    /// Detect when EVERY call in a multi-call concurrent read-only batch is
    /// already a repeated/stalled query with unchanged results, catching
    /// parallel read-only exploration loops that single-call `[call]` checks miss.
    pub(super) fn stalled_batch(&self, calls: &[ToolCall]) -> bool {
        if calls.len() < 2 {
            return false;
        }
        if !calls
            .iter()
            .all(|c| Self::tracks_query_progress(c) && !c.invalid_arguments)
        {
            return false;
        }
        calls.iter().all(|call| {
            let key = (call.name.clone(), Self::arguments(call));
            self.recent
                .iter()
                .rev()
                .find(|prev| prev.key == key)
                .is_some_and(|prev| prev.executions >= REPEAT_THRESHOLD)
        })
    }

    /// A new destination alone can hide a repeating create/inspect cycle.
    /// Require the producer to have returned the changed argument and the
    /// following tool to have consumed it. Compare the full inspection text.
    pub(super) fn repeated_delivery(&self, call: &ToolCall, workspace: &Path) -> usize {
        let Some(args) = call.arguments.as_object() else {
            return 0;
        };
        if !call.name.starts_with("mcp__") || call.invalid_arguments || args.len() < 2 {
            return 0;
        }
        let Some(last) = self.recent.back() else {
            return 0;
        };
        if last.key.0 == call.name || last.outcome.0 || last.outcome.1.is_empty() {
            return 0;
        }
        let mut recent = self.recent.iter().rev();
        let mut count = 0;
        while let (Some(read), Some(write)) = (recent.next(), recent.next()) {
            if write.key.0 != call.name
                || write.outcome.0
                || read.key.0 != last.key.0
                || read.outcome != last.outcome
            {
                break;
            }
            let (Some(old), Some(inputs)) = (write.key.1.as_object(), read.key.1.as_object())
            else {
                break;
            };
            if old.len() != args.len() {
                break;
            }
            let mut changes = old.iter().filter(|(k, value)| args.get(*k) != Some(*value));
            let Some((field, Value::String(previous))) = changes.next() else {
                break;
            };
            let Some(Value::String(destination)) = args.get(field) else {
                break;
            };
            if changes.next().is_some()
                || previous.is_empty()
                || destination.is_empty()
                || self
                    .instruction
                    .as_ref()
                    .is_some_and(|s| s.contains(destination))
                || !write.outcome.1.contains(previous)
                || !inputs
                    .values()
                    .any(|v| v.as_str() == Some(previous.as_str()))
            {
                break;
            }
            // A query or remote ID echoed by two tools is not a saved file.
            // A deleted local output can legitimately need to be regenerated.
            if count == 0 {
                let saved = crate::workspace::Workspace::new(workspace)
                    .and_then(|ws| ws.locate(Path::new(previous), true))
                    .and_then(|path| path.file_metadata());
                if !matches!(saved, Ok(Some(_))) {
                    break;
                }
            }
            count += 1;
        }
        count
    }

    fn is_query_tool(name: &str) -> bool {
        !matches!(
            name,
            "exec_command" | "write_file" | "edit_file" | "apply_patch"
        )
    }

    pub(super) fn check(
        &mut self,
        call: &ToolCall,
        stop: &mut bool,
        nudge_temp: &mut bool,
    ) -> Option<tools::Output> {
        if *stop {
            return Some(tools::Output::error(
                "turn stopped after repeated identical calls",
            ));
        }
        if tools::is_job_poll(call) {
            return None;
        }
        let key = (call.name.clone(), Self::arguments(call));
        if let Some(previous) = self.recent.iter_mut().rev().find(|prev| prev.key == key)
            && previous.executions >= REPEAT_THRESHOLD
        {
            previous.skips += 1;
            if previous.skips >= 3 {
                *stop = true;
                return Some(tools::Output::error("too many identical tool calls"));
            }
            *nudge_temp = true;
            return Some(tools::Output::error(
                "repeated identical tool call skipped; do not call this tool with the same arguments again — change your query/approach or answer directly from the evidence already gathered",
            ));
        }
        if let Some((skeleton_key, _)) = Self::marker_skeleton(call) {
            let latest_marker = self
                .recent
                .iter()
                .rev()
                .filter_map(|entry| entry.marker.as_ref())
                .find(|(past_key, _)| past_key == &skeleton_key)
                .map(|(_, sig)| sig);
            let marker_no_progress = match latest_marker {
                Some(target_sig) => self
                    .recent
                    .iter()
                    .rev()
                    .filter_map(|entry| entry.marker.as_ref())
                    .filter(|(past_key, _)| past_key == &skeleton_key)
                    .take_while(|(_, sig)| sig == target_sig)
                    .count(),
                None => 0,
            };
            if marker_no_progress >= 4 {
                let skip_count = self.marker_skips.entry(skeleton_key).or_insert(0);
                *skip_count += 1;
                if *skip_count >= 3 {
                    *stop = true;
                    return Some(tools::Output::error(
                        "too many equivalent shell calls with unchanged output",
                    ));
                }
                *nudge_temp = true;
                return Some(tools::Output::error(
                    "repeated equivalent shell command skipped (differs only by trailing echo marker with unchanged output); use the previous result and change your approach",
                ));
            }
        }
        None
    }

    pub(super) fn record(&mut self, call: &ToolCall, output: &Output) {
        if tools::is_job_poll(call) {
            return;
        }
        let wrote = matches!(
            call.name.as_str(),
            "write_file" | "edit_file" | "apply_patch"
        );
        if wrote && !output.is_error {
            self.recent.clear();
            self.seen_execs.clear();
            self.seen_markers.clear();
            self.marker_skips.clear();
            return;
        }
        let key = (call.name.clone(), Self::arguments(call));
        let outcome = Self::observed_output(call, output);
        let marker_entry = Self::marker_skeleton(call).and_then(|(sk, marker)| {
            Self::marker_outcome_digest(output, &marker).map(|ss| (sk, ss))
        });
        let repeated_marker = marker_entry
            .as_ref()
            .is_some_and(|(sk, ss)| self.seen_markers.iter().any(|(k, s)| k == sk && s == ss));
        // A successful new command can change the workspace. Keep the window
        // when the model only appended old text or changed a trailing echo marker
        // and got the same result.
        let novel_exec = call.name == "exec_command"
            && !output.is_error
            && !repeated_marker
            && !self
                .seen_execs
                .iter()
                .any(|(k, s)| k == &key && s == &outcome);
        if novel_exec {
            let repeated_extension = self.recent.back().is_some_and(|prev| {
                prev.key.0 == call.name
                    && prev.outcome == outcome
                    && appends_old_text(&call.name, &prev.key.1, &key.1)
            });
            if !repeated_extension {
                self.recent.clear();
                self.marker_skips.clear();
            }
            self.seen_execs.push_back((key.clone(), outcome.clone()));
            if self.seen_execs.len() > REPEAT_WINDOW {
                self.seen_execs.pop_front();
            }
            if let Some((sk, ss)) = marker_entry.as_ref() {
                self.seen_markers.push_back((sk.clone(), ss.clone()));
                if self.seen_markers.len() > REPEAT_WINDOW {
                    self.seen_markers.pop_front();
                }
            }
        } else if let Some((sk, ss)) = marker_entry.as_ref() {
            let prev_marker_sig = self
                .recent
                .iter()
                .rev()
                .filter_map(|entry| entry.marker.as_ref())
                .find(|(k, _)| k == sk)
                .map(|(_, s)| s);
            if prev_marker_sig != Some(ss) {
                self.marker_skips.remove(sk);
            }
        }
        // Live search results can shuffle on an unchanged query. For shell commands
        // and file mutations a changed result starts a new run.
        let executions = self
            .recent
            .iter()
            .rev()
            .find(|prev| prev.key == key)
            .filter(|prev| Self::is_query_tool(&call.name) || prev.outcome == outcome)
            .map_or(1, |prev| prev.executions.saturating_add(1));
        self.recent.push_back(RecentCall {
            key,
            outcome,
            executions,
            skips: 0,
            marker: marker_entry,
        });
        if self.recent.len() > REPEAT_WINDOW
            && let Some(evicted) = self.recent.pop_front()
            && let Some((evicted_marker_key, _)) = evicted.marker
            && !self.recent.iter().any(|entry| {
                entry
                    .marker
                    .as_ref()
                    .is_some_and(|(k, _)| k == &evicted_marker_key)
            })
        {
            self.marker_skips.remove(&evicted_marker_key);
        }
    }
}

/// Exactly one string argument grew by repeating text it already contained.
pub(super) fn appends_old_text(tool: &str, previous: &Value, next: &Value) -> bool {
    let (Some(previous), Some(next)) = (previous.as_object(), next.as_object()) else {
        return false;
    };
    if previous.len() != next.len() {
        return false;
    }
    let mut changed = false;
    for (key, old) in previous {
        let Some(new) = next.get(key) else {
            return false;
        };
        if old == new {
            continue;
        }
        let (Some(old), Some(new)) = (old.as_str(), new.as_str()) else {
            return false;
        };
        if changed
            || (tool == "exec_command" && key != "cmd")
            || !new
                .strip_prefix(old)
                .is_some_and(|suffix| old.contains(suffix))
        {
            return false;
        }
        changed = true;
    }
    changed
}

pub(super) fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map
                .iter()
                .map(|(key, value)| (key.clone(), canonical(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
        value => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::is_read_only_shell_command;

    #[test]
    fn read_only_shell_classifier_accepts_inspection_and_rejects_mutations() {
        for ro in [
            "ls -la",
            "cat src/lib.rs | head -n 40",
            "rg 'foo' crates/ && wc -l Cargo.toml",
            "find . -name '*.rs' | sort | uniq",
            "git status",
            "git log -n 5 --oneline",
            "git diff HEAD~1",
            "sed -n '1,20p' README.md",
            "jq '.version' package.json",
        ] {
            assert!(is_read_only_shell_command(ro), "expected read-only: {ro}");
        }
        for mutating in [
            "echo hi > out.txt",
            "touch foo.txt",
            "rm -rf tmp",
            "sed -i 's/a/b/g' file.txt",
            "sort -o out.txt in.txt",
            "find . -name '*.tmp' -delete",
            "find . -exec rm {} +",
            "git checkout -b new-branch",
            "git branch -D old",
            "git commit -m 'msg'",
            "cargo test",
            "cat $(touch pwn)",
        ] {
            assert!(
                !is_read_only_shell_command(mutating),
                "expected mutating/non-read-only: {mutating}"
            );
        }
    }
}

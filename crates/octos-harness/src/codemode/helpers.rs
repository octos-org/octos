//! Pure-Rust native host helpers exposed to `run_code` as `globalThis.helpers`.
//!
//! Offloads heavy parsing, regex scanning, Markdown table extraction, JSONPath querying,
//! and numeric statistics from the Boa JS interpreter to compiled native Rust code
//! (`deny(unsafe_code)` compatible, zero filesystem/network access, bounded input sizes).

use std::collections::{HashMap, HashSet};

use boa_engine::{Context, JsArgs, JsNativeError, JsResult, JsValue, NativeFunction, js_string};
use regex::RegexBuilder;
use serde_json::{Map, Value, json};

const MAX_HELPER_INPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_HELPER_ROWS: usize = 100_000;
const MAX_REGEX_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn register_helpers(ctx: &mut Context) -> JsResult<()> {
    ctx.register_global_builtin_callable(
        js_string!("__octos_parse_csv"),
        2,
        NativeFunction::from_fn_ptr(native_parse_csv),
    )?;
    ctx.register_global_builtin_callable(
        js_string!("__octos_parse_jsonl"),
        2,
        NativeFunction::from_fn_ptr(native_parse_jsonl),
    )?;
    ctx.register_global_builtin_callable(
        js_string!("__octos_grep"),
        3,
        NativeFunction::from_fn_ptr(native_grep),
    )?;
    ctx.register_global_builtin_callable(
        js_string!("__octos_json_path"),
        2,
        NativeFunction::from_fn_ptr(native_json_path),
    )?;
    ctx.register_global_builtin_callable(
        js_string!("__octos_stats"),
        1,
        NativeFunction::from_fn_ptr(native_stats),
    )?;
    ctx.register_global_builtin_callable(
        js_string!("__octos_markdown_tables"),
        1,
        NativeFunction::from_fn_ptr(native_markdown_tables),
    )?;
    ctx.register_global_builtin_callable(
        js_string!("__octos_extract_links"),
        1,
        NativeFunction::from_fn_ptr(native_extract_links),
    )?;
    ctx.register_global_builtin_callable(
        js_string!("__octos_chunk_text"),
        2,
        NativeFunction::from_fn_ptr(native_chunk_text),
    )?;
    ctx.register_global_builtin_callable(
        js_string!("__octos_strip_line_numbers"),
        1,
        NativeFunction::from_fn_ptr(native_strip_line_numbers),
    )?;
    Ok(())
}

pub(crate) const HELPERS_BOOTSTRAP_JS: &str = "\
globalThis.helpers = Object.freeze({\n\
  parseCsv: (text, opts = {}) => __octos_parse_csv(text, opts),\n\
  parseJsonl: (text, opts = {}) => __octos_parse_jsonl(text, opts),\n\
  grep: (text, pattern, opts = {}) => __octos_grep(text, pattern, opts),\n\
  jsonPath: (data, path) => __octos_json_path(data, path),\n\
  stats: (values) => __octos_stats(values),\n\
  markdownTables: (text) => __octos_markdown_tables(text),\n\
  extractLinks: (text) => __octos_extract_links(text),\n\
  chunkText: (text, opts = {}) => __octos_chunk_text(text, opts),\n\
  stripLineNumbers: (text) => __octos_strip_line_numbers(text),\n\
});\n";

fn arg_string_bounded(args: &[JsValue], idx: usize, ctx: &mut Context) -> JsResult<String> {
    let val = args.get_or_undefined(idx);
    if val.is_undefined() || val.is_null() {
        return Err(JsNativeError::typ()
            .with_message("expected string argument")
            .into());
    }
    let text = val.to_string(ctx)?.to_std_string_escaped();
    if text.len() > MAX_HELPER_INPUT_BYTES {
        return Err(JsNativeError::range()
            .with_message(format!(
                "input text exceeds {MAX_HELPER_INPUT_BYTES}-byte helper limit"
            ))
            .into());
    }
    Ok(text)
}

fn arg_options(args: &[JsValue], idx: usize, ctx: &mut Context) -> JsResult<Value> {
    match args.get(idx) {
        Some(v) if !v.is_undefined() && !v.is_null() => {
            Ok(v.to_json(ctx)?.unwrap_or_else(|| json!({})))
        }
        _ => Ok(json!({})),
    }
}

fn native_parse_csv(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let text = arg_string_bounded(args, 0, ctx)?;
    let opts = arg_options(args, 1, ctx)?;
    let value =
        parse_csv_impl(&text, &opts).map_err(|msg| JsNativeError::range().with_message(msg))?;
    JsValue::from_json(&value, ctx)
}

fn native_parse_jsonl(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let text = arg_string_bounded(args, 0, ctx)?;
    let opts = arg_options(args, 1, ctx)?;
    let value =
        parse_jsonl_impl(&text, &opts).map_err(|msg| JsNativeError::syntax().with_message(msg))?;
    JsValue::from_json(&value, ctx)
}

fn native_grep(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let text = arg_string_bounded(args, 0, ctx)?;
    let pattern = arg_string_bounded(args, 1, ctx)?;
    let opts = arg_options(args, 2, ctx)?;
    let value = grep_impl(&text, &pattern, &opts)
        .map_err(|msg| JsNativeError::syntax().with_message(msg))?;
    JsValue::from_json(&value, ctx)
}

fn native_json_path(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let data = args
        .get_or_undefined(0)
        .to_json(ctx)?
        .unwrap_or(Value::Null);
    let path = arg_string_bounded(args, 1, ctx)?;
    let value =
        json_path_impl(&data, &path).map_err(|msg| JsNativeError::syntax().with_message(msg))?;
    JsValue::from_json(&value, ctx)
}

fn native_stats(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let raw = args
        .get_or_undefined(0)
        .to_json(ctx)?
        .unwrap_or(Value::Null);
    let value = stats_impl(&raw).map_err(|msg| JsNativeError::typ().with_message(msg))?;
    JsValue::from_json(&value, ctx)
}

fn native_markdown_tables(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let text = arg_string_bounded(args, 0, ctx)?;
    let value = markdown_tables_impl(&text);
    JsValue::from_json(&value, ctx)
}

fn native_extract_links(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let text = arg_string_bounded(args, 0, ctx)?;
    let value = extract_links_impl(&text);
    JsValue::from_json(&value, ctx)
}

fn native_chunk_text(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let text = arg_string_bounded(args, 0, ctx)?;
    let opts = arg_options(args, 1, ctx)?;
    let value = chunk_text_impl(&text, &opts);
    JsValue::from_json(&value, ctx)
}

fn native_strip_line_numbers(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let text = arg_string_bounded(args, 0, ctx)?;
    let stripped = strip_read_file_line_numbers(&text);
    Ok(JsValue::from(boa_engine::JsString::from(stripped.as_ref())))
}

fn parse_numbered_line(line: &str) -> Option<(u64, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let sep = trimmed.find(" | ")?;
    let num_str = &trimmed[..sep];
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num = num_str.parse::<u64>().ok()?;
    Some((num, &trimmed[sep + 3..]))
}

/// Strip `read_file`'s sequential `    1 | ` line-number prefixes (and optional trailing
/// `[truncated ...]` / `[showing lines ...]` footer) when every numbered line follows the
/// exact sequential `read_file` format. Returns borrowed input unchanged otherwise.
pub(crate) fn strip_read_file_line_numbers(raw: &str) -> std::borrow::Cow<'_, str> {
    let lines: Vec<&str> = raw.lines().collect();
    if lines.is_empty() {
        return std::borrow::Cow::Borrowed(raw);
    }
    let Some((first_num, _)) = parse_numbered_line(lines[0]) else {
        return std::borrow::Cow::Borrowed(raw);
    };
    let mut expected = first_num;
    let mut stripped = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        if let Some((num, rest)) = parse_numbered_line(line)
            && num == expected
        {
            stripped.push(rest);
            expected += 1;
            continue;
        }
        // Allow read_file's trailing metadata footer line(s) like `[...]` or blank tail.
        let is_trailing_footer = idx == lines.len() - 1
            && (line.trim().is_empty()
                || (line.trim().starts_with('[') && line.trim().ends_with(']')));
        if is_trailing_footer {
            continue;
        }
        return std::borrow::Cow::Borrowed(raw);
    }
    if stripped.is_empty() {
        std::borrow::Cow::Borrowed(raw)
    } else {
        std::borrow::Cow::Owned(stripped.join("\n"))
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust implementations (directly unit-tested and called from JS VM)
// ---------------------------------------------------------------------------

pub(crate) fn parse_csv_impl(raw: &str, opts: &Value) -> Result<Value, String> {
    let normalized = strip_read_file_line_numbers(raw);
    let raw = normalized.as_ref();
    let delim_str = opts["delimiter"].as_str().unwrap_or(",");
    let mut delim_chars = delim_str.chars();
    let delimiter = delim_chars
        .next()
        .filter(|_| delim_chars.next().is_none())
        .ok_or_else(|| "delimiter must be a single character".to_string())?;
    let use_headers = opts["headers"].as_bool().unwrap_or(true);
    let trim_cells = opts["trim"].as_bool().unwrap_or(false);
    let skip_empty = opts["skipEmpty"].as_bool().unwrap_or(true);
    let max_rows = opts["maxRows"]
        .as_u64()
        .unwrap_or(50_000)
        .clamp(1, MAX_HELPER_ROWS as u64) as usize;

    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();

    let push_field = |row: &mut Vec<String>, field: &mut String, trim: bool| {
        let cell = if trim {
            field.trim().to_string()
        } else {
            std::mem::take(field)
        };
        field.clear();
        row.push(cell);
    };

    let finish_row =
        |records: &mut Vec<Vec<String>>, row: &mut Vec<String>, skip_empty: bool| -> bool {
            let empty = row.iter().all(|c| c.trim().is_empty());
            if !(skip_empty && empty) {
                records.push(std::mem::take(row));
                return true;
            }
            row.clear();
            false
        };

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        if ch == '"' && field.is_empty() {
            in_quotes = true;
        } else if ch == delimiter {
            push_field(&mut row, &mut field, trim_cells);
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            push_field(&mut row, &mut field, trim_cells);
            finish_row(&mut records, &mut row, skip_empty);
            if records.len() >= max_rows + usize::from(use_headers) {
                break;
            }
        } else {
            field.push(ch);
        }
    }
    if (!field.is_empty() || !row.is_empty()) && records.len() < max_rows + usize::from(use_headers)
    {
        push_field(&mut row, &mut field, trim_cells);
        finish_row(&mut records, &mut row, skip_empty);
    }

    if !use_headers {
        let arr = records
            .into_iter()
            .take(max_rows)
            .map(|r| Value::Array(r.into_iter().map(Value::String).collect()))
            .collect();
        return Ok(Value::Array(arr));
    }

    let Some(raw_headers) = records.first().cloned() else {
        return Ok(Value::Array(Vec::new()));
    };
    let mut seen: HashMap<String, usize> = HashMap::new();
    let headers: Vec<String> = raw_headers
        .into_iter()
        .enumerate()
        .map(|(idx, h)| {
            let base = h.trim();
            let base = if base.is_empty() {
                format!("col_{idx}")
            } else {
                base.to_string()
            };
            let count = seen.entry(base.clone()).or_insert(0);
            *count += 1;
            if *count == 1 {
                base
            } else {
                format!("{base}_{}", *count)
            }
        })
        .collect();

    let rows = records
        .into_iter()
        .skip(1)
        .take(max_rows)
        .map(|rec| {
            let mut obj = Map::with_capacity(headers.len());
            for (idx, h) in headers.iter().enumerate() {
                let val = rec.get(idx).cloned().unwrap_or_default();
                obj.insert(h.clone(), Value::String(val));
            }
            if rec.len() > headers.len() {
                for (extra_idx, val) in rec.into_iter().enumerate().skip(headers.len()) {
                    obj.insert(format!("col_{extra_idx}"), Value::String(val));
                }
            }
            Value::Object(obj)
        })
        .collect();
    Ok(Value::Array(rows))
}

pub(crate) fn parse_jsonl_impl(raw: &str, opts: &Value) -> Result<Value, String> {
    let normalized = strip_read_file_line_numbers(raw);
    let raw = normalized.as_ref();
    let skip_invalid = opts["skipInvalid"].as_bool().unwrap_or(false);
    let max_rows = opts["maxRows"]
        .as_u64()
        .unwrap_or(50_000)
        .clamp(1, MAX_HELPER_ROWS as u64) as usize;
    let mut rows = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => {
                rows.push(v);
                if rows.len() >= max_rows {
                    break;
                }
            }
            Err(err) if !skip_invalid => {
                return Err(format!("invalid JSON on line {}: {err}", idx + 1));
            }
            Err(_) => {}
        }
    }
    Ok(Value::Array(rows))
}

pub(crate) fn grep_impl(text: &str, pattern: &str, opts: &Value) -> Result<Value, String> {
    let ignore_case = opts["ignoreCase"].as_bool().unwrap_or(false);
    let multiline = opts["multiline"].as_bool().unwrap_or(false);
    let max_matches = opts["maxMatches"].as_u64().unwrap_or(500).clamp(1, 5_000) as usize;
    let context = opts["context"].as_u64().unwrap_or(0).clamp(0, 10) as usize;

    let re = RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .multi_line(multiline)
        .size_limit(MAX_REGEX_BYTES)
        .dfa_size_limit(MAX_REGEX_BYTES)
        .build()
        .map_err(|err| format!("invalid regex: {err}"))?;

    let lines: Vec<&str> = text.lines().collect();
    let mut matches = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = re.captures(line) {
            let whole = caps.get(0).map_or("", |m| m.as_str());
            let groups: Vec<Value> = caps
                .iter()
                .skip(1)
                .map(|m| match m {
                    Some(g) => Value::String(g.as_str().to_string()),
                    None => Value::Null,
                })
                .collect();
            let mut item = json!({
                "line": idx + 1,
                "text": *line,
                "match": whole,
                "groups": groups,
            });
            if context > 0 {
                let start = idx.saturating_sub(context);
                let end = (idx + 1 + context).min(lines.len());
                item["before"] = json!(&lines[start..idx]);
                item["after"] = json!(&lines[idx + 1..end]);
            }
            matches.push(item);
            if matches.len() >= max_matches {
                break;
            }
        }
    }
    Ok(Value::Array(matches))
}

#[derive(Debug, Clone)]
enum PathStep {
    Field(String),
    Index(usize),
    Wildcard,
    RecursiveField(String),
}

fn parse_json_path(path: &str) -> Result<Vec<PathStep>, String> {
    let mut s = path.trim();
    if let Some(stripped) = s.strip_prefix('$') {
        s = stripped;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut steps = Vec::new();
    while i < bytes.len() {
        if bytes[i] == b'.' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'.' {
                i += 2;
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                let name = &s[start..i];
                if name.is_empty() {
                    return Err("recursive descent `..` requires a field name".into());
                }
                steps.push(PathStep::RecursiveField(name.to_string()));
            } else {
                i += 1;
                if i < bytes.len() && bytes[i] == b'*' {
                    i += 1;
                    steps.push(PathStep::Wildcard);
                } else {
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                        i += 1;
                    }
                    let name = &s[start..i];
                    if !name.is_empty() {
                        steps.push(PathStep::Field(name.to_string()));
                    }
                }
            }
        } else if bytes[i] == b'[' {
            let end = s[i + 1..]
                .find(']')
                .ok_or_else(|| "unclosed `[` in jsonPath".to_string())?
                + i
                + 1;
            let inner = s[i + 1..end].trim();
            if inner == "*" {
                steps.push(PathStep::Wildcard);
            } else if (inner.starts_with('"') && inner.ends_with('"') && inner.len() >= 2)
                || (inner.starts_with('\'') && inner.ends_with('\'') && inner.len() >= 2)
            {
                steps.push(PathStep::Field(inner[1..inner.len() - 1].to_string()));
            } else if let Ok(idx) = inner.parse::<usize>() {
                steps.push(PathStep::Index(idx));
            } else {
                return Err(format!("invalid bracket segment `[{inner}]` in jsonPath"));
            }
            i = end + 1;
        } else if bytes[i] == b'*' {
            i += 1;
            steps.push(PathStep::Wildcard);
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                i += 1;
            }
            steps.push(PathStep::Field(s[start..i].to_string()));
        }
    }
    Ok(steps)
}

fn collect_recursive<'a>(node: &'a Value, field: &str, out: &mut Vec<&'a Value>) {
    match node {
        Value::Object(map) => {
            if let Some(v) = map.get(field) {
                out.push(v);
            }
            for child in map.values() {
                collect_recursive(child, field, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_recursive(child, field, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn json_path_impl(data: &Value, path: &str) -> Result<Value, String> {
    let steps = parse_json_path(path)?;
    let mut current: Vec<&Value> = vec![data];
    for step in &steps {
        let mut next = Vec::new();
        for node in current {
            match step {
                PathStep::Field(k) => {
                    if let Value::Object(map) = node
                        && let Some(v) = map.get(k)
                    {
                        next.push(v);
                    }
                }
                PathStep::Index(idx) => {
                    if let Value::Array(arr) = node
                        && let Some(v) = arr.get(*idx)
                    {
                        next.push(v);
                    }
                }
                PathStep::Wildcard => match node {
                    Value::Array(arr) => next.extend(arr.iter()),
                    Value::Object(map) => next.extend(map.values()),
                    _ => {}
                },
                PathStep::RecursiveField(k) => collect_recursive(node, k, &mut next),
            }
            if next.len() >= MAX_HELPER_ROWS {
                break;
            }
        }
        current = next;
        if current.is_empty() {
            break;
        }
    }
    Ok(Value::Array(current.into_iter().cloned().collect()))
}

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (pct / 100.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let frac = rank - lo as f64;
    sorted[lo] + (sorted[hi] - sorted[lo]) * frac
}

pub(crate) fn stats_impl(raw: &Value) -> Result<Value, String> {
    let arr = raw
        .as_array()
        .ok_or_else(|| "helpers.stats expects an array of numbers".to_string())?;
    let mut nums: Vec<f64> = Vec::with_capacity(arr.len());
    for v in arr {
        if let Some(n) = v.as_f64() {
            if n.is_finite() {
                nums.push(n);
            }
        } else if let Some(s) = v.as_str()
            && let Ok(n) = s.trim().replace(',', "").parse::<f64>()
            && n.is_finite()
        {
            nums.push(n);
        }
    }
    if nums.is_empty() {
        return Ok(json!({
            "count": 0,
            "sum": 0.0,
            "mean": Value::Null,
            "median": Value::Null,
            "min": Value::Null,
            "max": Value::Null,
            "stdev": Value::Null,
        }));
    }
    nums.sort_by(|a, b| a.total_cmp(b));
    let count = nums.len();
    let sum: f64 = nums.iter().sum();
    let mean = sum / count as f64;
    let variance = nums.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / count as f64;
    let stdev = variance.sqrt();
    Ok(json!({
        "count": count,
        "sum": sum,
        "mean": mean,
        "median": percentile(&nums, 50.0),
        "min": nums[0],
        "max": nums[count - 1],
        "stdev": stdev,
        "p10": percentile(&nums, 10.0),
        "p25": percentile(&nums, 25.0),
        "p75": percentile(&nums, 75.0),
        "p90": percentile(&nums, 90.0),
        "p95": percentile(&nums, 95.0),
        "p99": percentile(&nums, 99.0),
    }))
}

fn split_md_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let stripped = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let stripped = stripped.strip_suffix('|').unwrap_or(stripped);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in stripped.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '|' {
            cells.push(current.trim().to_string());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    cells.push(current.trim().to_string());
    cells
}

fn is_md_separator_row(line: &str) -> bool {
    if !line.contains('|') {
        return false;
    }
    let cells = split_md_row(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty()
                && t.chars().all(|ch| ch == '-' || ch == ':' || ch == ' ')
                && t.contains('-')
        })
}

pub(crate) fn markdown_tables_impl(text: &str) -> Value {
    let normalized = strip_read_file_line_numbers(text);
    let lines: Vec<&str> = normalized.lines().collect();
    let mut tables = Vec::new();
    let mut i = 0;
    while i + 1 < lines.len() {
        if lines[i].contains('|') && is_md_separator_row(lines[i + 1]) {
            let headers = split_md_row(lines[i]);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                let cells = split_md_row(lines[i]);
                let mut obj = Map::with_capacity(headers.len());
                for (idx, h) in headers.iter().enumerate() {
                    obj.insert(
                        h.clone(),
                        Value::String(cells.get(idx).cloned().unwrap_or_default()),
                    );
                }
                rows.push(Value::Object(obj));
                i += 1;
            }
            tables.push(json!({
                "headers": headers,
                "rows": rows,
            }));
        } else {
            i += 1;
        }
    }
    Value::Array(tables)
}

pub(crate) fn extract_links_impl(text: &str) -> Value {
    let md_re = RegexBuilder::new(r"\[([^\]]{0,200})\]\((https?://[^\s)]+)\)")
        .size_limit(MAX_REGEX_BYTES)
        .build()
        .expect("static markdown link regex");
    let bare_re = RegexBuilder::new(r"https?://[^\s<>)\]]+")
        .size_limit(MAX_REGEX_BYTES)
        .build()
        .expect("static bare link regex");

    let mut seen: HashSet<String> = HashSet::new();
    let mut links = Vec::new();

    for caps in md_re.captures_iter(text) {
        let label = caps.get(1).map_or("", |m| m.as_str()).trim();
        let url = caps
            .get(2)
            .map_or("", |m| m.as_str())
            .trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if seen.insert(url.to_string()) {
            links.push(json!({ "url": url, "label": label }));
        }
    }
    for m in bare_re.find_iter(text) {
        let url = m
            .as_str()
            .trim_end_matches(['.', ',', ';', ':', '!', '?', '"', '\'']);
        if seen.insert(url.to_string()) {
            links.push(json!({ "url": url, "label": "" }));
        }
    }
    Value::Array(links)
}

pub(crate) fn chunk_text_impl(text: &str, opts: &Value) -> Value {
    let max_chars = opts["maxChars"]
        .as_u64()
        .unwrap_or(4_000)
        .clamp(64, 100_000) as usize;
    let overlap = opts["overlap"]
        .as_u64()
        .unwrap_or(200)
        .min((max_chars / 2) as u64) as usize;

    let chars: Vec<(usize, char)> = text.char_indices().collect();
    if chars.len() <= max_chars {
        return json!([text]);
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let hard_end = (start + max_chars).min(chars.len());
        let mut end = hard_end;
        if hard_end < chars.len() {
            // Prefer splitting on a newline in the second half of the window.
            let min_break = start + max_chars / 2;
            for pos in (min_break..hard_end).rev() {
                if chars[pos].1 == '\n' {
                    end = pos + 1;
                    break;
                }
            }
        }
        let byte_start = chars[start].0;
        let byte_end = if end < chars.len() {
            chars[end].0
        } else {
            text.len()
        };
        chunks.push(Value::String(text[byte_start..byte_end].to_string()));
        if end >= chars.len() {
            break;
        }
        start = end.saturating_sub(overlap).max(start + 1);
    }
    Value::Array(chunks)
}

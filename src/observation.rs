//! Bounded, redacted native execution observation facts.
//!
//! Records only structured facts observed from an already-validated AGY NDJSON stream
//! (source/step correlation, redacted command summary, known exit code, sandbox bypass
//! requests, truncation/unknown flags, and factual post-edit ordering). Never parses shell
//! syntax, never classifies build/test commands, and never claims final verification.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::execution::StreamMetadataCounts;

pub const NATIVE_OBSERVATION_SCHEMA: &str = "pairtern.native.observation.v2";
pub const MAX_RECORDED_COMMAND_FACTS: usize = 16;
pub const MAX_COMMAND_SUMMARY_BYTES: usize = 160;
pub const MAX_RESPONSE_EXCERPT_BYTES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseExcerpt {
    pub untrusted: bool,
    pub text: String,
    pub truncated: bool,
    pub original_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCommandFact {
    pub source: String,
    pub step_index: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlated_step_index: Option<u64>,
    pub correlated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_summary: Option<String>,
    pub command_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub exit_code_unknown: bool,
    pub bypass_sandbox_requested: bool,
    pub ran_before_last_file_mutation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeObservationSummary {
    pub schema: String,
    pub source: String,
    pub untrusted_native_observation: bool,
    pub independent_proof: bool,
    pub claims_final_verification: bool,
    pub benign_metadata_events: usize,
    pub benign_metadata_fields: usize,
    pub stderr_bytes_observed: u64,
    pub total_command_steps: usize,
    pub omitted_command_facts: usize,
    pub command_facts_truncated: bool,
    pub sandbox_bypass_requested: bool,
    pub bypass_request_count: usize,
    pub has_unknown_exit_code: bool,
    pub has_uncorrelated_status: bool,
    pub file_mutation_after_last_command: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_file_mutation_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_command_step: Option<u64>,
    pub command_facts: Vec<NativeCommandFact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_response_excerpt: Option<ResponseExcerpt>,
}

#[derive(Debug, Default)]
struct StepCache {
    tool_name: String,
    call_id: Option<String>,
    command_line: Option<String>,
    command_id: Option<String>,
    bypass_sandbox: bool,
}

#[derive(Debug)]
struct PendingCommandFact {
    source: &'static str,
    step_index: u64,
    seq: u64,
    correlated_step_index: Option<u64>,
    correlated: bool,
    command_summary: Option<String>,
    command_truncated: bool,
    exit_code: Option<i32>,
    exit_code_unknown: bool,
    bypass_sandbox_requested: bool,
    call_id: Option<String>,
    output_handle_for_correlation: Option<String>,
}

pub(crate) fn is_file_mutating_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "write_file"
            | "write_to_file"
            | "edit_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "create_file"
            | "delete_file"
            | "apply_patch"
            | "patch_file"
            | "update_file"
            | "save_file"
            | "move_file"
            | "rename_file"
    ) || lower.starts_with("write_")
        || lower.starts_with("edit_")
        || lower.starts_with("replace_")
        || lower.starts_with("multi_replace_")
        || lower.starts_with("create_")
        || lower.starts_with("delete_")
        || lower.starts_with("patch_")
        || lower.starts_with("apply_")
}

pub(crate) fn is_file_reading_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "read_file"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "list_dir"
            | "find_by_name"
            | "grep_search"
            | "search_files"
            | "open_file"
            | "cat_file"
    ) || lower.starts_with("read_")
        || lower.starts_with("view_")
        || lower.starts_with("list_")
        || lower.starts_with("find_")
        || lower.starts_with("grep_")
        || lower.starts_with("search_")
}

pub(crate) fn truncate_utf8_with_ellipsis(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    if max_bytes <= 3 {
        return (".".repeat(max_bytes), true);
    }
    let budget = max_bytes - 3;
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let prefix = s[..end].trim_end();
    (format!("{prefix}..."), true)
}

fn is_secret_keyword(lower: &str) -> bool {
    [
        "secret",
        "token",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "private_key",
        "credential",
        "authorization",
        "access_key",
        "bearer",
        "cookie",
        "session_key",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

pub(crate) fn is_secret_token(tok: &str) -> bool {
    let stripped = tok.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']' | '{' | '}'
        )
    });
    if stripped.is_empty() {
        return false;
    }
    let lower = stripped.to_ascii_lowercase();
    if is_secret_keyword(&lower) {
        return true;
    }
    if [
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "akia",
        "asia",
        "xoxb-",
        "xoxp-",
        "aiza",
        "ya29.",
        "-----begin",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    if stripped.starts_with("eyJ")
        && stripped.len() >= 20
        && stripped.bytes().filter(|&b| b == b'.').count() == 2
    {
        return true;
    }
    false
}

pub(crate) fn is_secret_label(tok: &str) -> bool {
    let lower = tok
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | '['))
        .to_ascii_lowercase();
    if lower == "bearer" || lower == "basic" {
        return true;
    }
    if lower.ends_with(':') || lower.ends_with('=') {
        let key = lower.trim_end_matches([':', '=']);
        return is_secret_keyword(key);
    }
    false
}

pub(crate) fn redact_and_normalize_text(raw: &str, strip_fenced_blocks: bool) -> (String, bool) {
    let mut had_omitted_code = false;
    let processed = if strip_fenced_blocks {
        let mut out = String::with_capacity(raw.len());
        let mut in_fence: Option<&str> = None;
        for line in raw.lines() {
            let trimmed = line.trim_start();
            if let Some(fence) = in_fence {
                if trimmed.starts_with(fence) {
                    in_fence = None;
                }
                continue;
            }
            if trimmed.starts_with("```") {
                in_fence = Some("```");
                had_omitted_code = true;
                out.push_str(" [CODE_OMITTED] ");
                continue;
            }
            if trimmed.starts_with("~~~") {
                in_fence = Some("~~~");
                had_omitted_code = true;
                out.push_str(" [CODE_OMITTED] ");
                continue;
            }
            out.push_str(line);
            out.push(' ');
        }
        out
    } else {
        raw.to_string()
    };

    let cleaned: String = processed
        .chars()
        .map(|c| {
            if c.is_control() || c == '\t' || c == '\r' || c == '\n' {
                ' '
            } else {
                c
            }
        })
        .collect();

    let mut tokens: Vec<&str> = Vec::new();
    let mut redact_next = false;
    for tok in cleaned.split_whitespace() {
        if redact_next {
            tokens.push("[REDACTED]");
            redact_next = false;
            continue;
        }
        if is_secret_label(tok) {
            tokens.push("[REDACTED]");
            redact_next = true;
            continue;
        }
        if is_secret_token(tok) {
            tokens.push("[REDACTED]");
            continue;
        }
        tokens.push(tok);
    }

    (tokens.join(" "), had_omitted_code)
}

fn build_response_excerpt(raw: &str) -> ResponseExcerpt {
    let original_bytes = raw.len();
    let (sanitized, had_omitted_code) = redact_and_normalize_text(raw, true);
    let (text, length_truncated) =
        truncate_utf8_with_ellipsis(&sanitized, MAX_RESPONSE_EXCERPT_BYTES);
    ResponseExcerpt {
        untrusted: true,
        text,
        truncated: length_truncated || had_omitted_code,
        original_bytes,
    }
}

fn sanitize_command_summary(cmd: &str) -> (Option<String>, bool) {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return (None, false);
    }
    let (sanitized, _) = redact_and_normalize_text(trimmed, false);
    let (bounded, truncated) = truncate_utf8_with_ellipsis(&sanitized, MAX_COMMAND_SUMMARY_BYTES);
    (Some(bounded), truncated)
}

fn split_output_header(output: &str) -> &str {
    for marker in [
        "\r\nCommand output:\r\n",
        "\nCommand output:\n",
        "\nCommand output:\r\n",
        "\r\nCommand output:\n",
    ] {
        if let Some(pos) = output.find(marker) {
            return &output[..pos];
        }
    }
    if output.starts_with("Command output:") {
        return "";
    }
    output
}

fn parse_signed_int_prefix(s: &str) -> Option<i32> {
    let trimmed = s.trim_start();
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        if (idx == 0 && (ch == '-' || ch == '+')) || ch.is_ascii_digit() {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    trimmed[..end].parse::<i32>().ok()
}

pub(crate) fn parse_known_exit_code(
    output: Option<&str>,
    structured_exit: Option<i32>,
) -> (Option<i32>, bool) {
    let parsed_from_header = output.and_then(|raw| {
        let header = split_output_header(raw);
        let lower = header.to_ascii_lowercase();
        for needle in [
            "command exited with code ",
            "exited with code ",
            "exit code: ",
            "exit code ",
            "exit status: ",
            "exit status ",
        ] {
            if let Some(pos) = lower.find(needle) {
                let after = &header[pos + needle.len()..];
                if let Some(code) = parse_signed_int_prefix(after) {
                    return Some(code);
                }
            }
        }
        None
    });

    match (parsed_from_header, structured_exit) {
        (Some(a), Some(b)) if a != b => (None, true),
        (Some(a), _) => (Some(a), false),
        (None, Some(b)) => (Some(b), false),
        (None, None) => (None, true),
    }
}

fn extract_str_field<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<&'a str> {
    for &key in keys {
        if let Some(s) = obj.get(key).and_then(serde_json::Value::as_str) {
            return Some(s);
        }
    }
    None
}

fn extract_bool_field(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> bool {
    for &key in keys {
        match obj.get(key) {
            Some(serde_json::Value::Bool(true)) => return true,
            Some(serde_json::Value::String(s)) if s.trim().eq_ignore_ascii_case("true") => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn extract_i32_field(
    obj: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<i32> {
    for &key in keys {
        if let Some(v) = obj.get(key).and_then(serde_json::Value::as_i64)
            && let Ok(code) = i32::try_from(v)
        {
            return Some(code);
        }
    }
    None
}

/// Extracts bounded, redacted native observation facts from an already-validated AGY NDJSON
/// stream. Never parses shell commands into verification verdicts or claims final verification.
pub fn extract_native_observation(
    ndjson: &str,
    metadata: StreamMetadataCounts,
    stderr_bytes_observed: u64,
) -> NativeObservationSummary {
    let mut step_cache: BTreeMap<u64, StepCache> = BTreeMap::new();
    let mut seq: u64 = 0;
    let mut last_file_mutation_seq: Option<u64> = None;
    let mut last_file_mutation_step: Option<u64> = None;
    let mut last_command_seq: Option<u64> = None;
    let mut last_command_step: Option<u64> = None;
    let mut facts: Vec<PendingCommandFact> = Vec::new();
    let mut final_response: Option<String> = None;

    for line in ndjson.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(event) = value.get("event").and_then(serde_json::Value::as_str) else {
            continue;
        };

        if event == "result" {
            if let Some(resp) = value
                .get("result")
                .and_then(|r| r.get("response"))
                .and_then(serde_json::Value::as_str)
            {
                final_response = Some(resp.to_string());
            }
            continue;
        }
        if event != "step_update" {
            continue;
        }
        let Some(update) = value
            .get("step_update")
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        let step_type = update
            .get("step_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if step_type != "tool" {
            continue;
        }
        let Some(step_index) = update.get("step_index").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let state = update
            .get("state")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");

        let tool_info = update
            .get("tool_info")
            .and_then(serde_json::Value::as_object);
        let tool_name = update
            .get("tool_name")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                tool_info
                    .and_then(|ti| ti.get("name"))
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or("");
        let call_id = extract_str_field(update, &["call_id", "tool_call_id", "id"]).or_else(|| {
            tool_info.and_then(|ti| extract_str_field(ti, &["call_id", "tool_call_id", "id"]))
        });
        let params = tool_info
            .and_then(|ti| ti.get("parameters"))
            .and_then(serde_json::Value::as_object);

        let entry = step_cache.entry(step_index).or_default();
        if !tool_name.is_empty() {
            entry.tool_name = tool_name.to_string();
        }
        if entry.call_id.is_none()
            && let Some(cid) = call_id
        {
            entry.call_id = Some(cid.to_string());
        }
        if let Some(p) = params {
            if let Some(cmd) =
                extract_str_field(p, &["CommandLine", "command_line", "command", "cmd"])
            {
                entry.command_line = Some(cmd.to_string());
            }
            if let Some(cid) = extract_str_field(
                p,
                &["CommandId", "command_id", "TaskId", "task_id", "Id", "id"],
            ) {
                let trimmed = cid.trim();
                if !trimmed.is_empty() {
                    entry.command_id = Some(trimmed.to_string());
                }
            }
            if extract_bool_field(p, &["BypassSandbox", "bypass_sandbox"]) {
                entry.bypass_sandbox = true;
            }
        }
        if let Some(ti) = tool_info
            && extract_bool_field(ti, &["BypassSandbox", "bypass_sandbox"])
        {
            entry.bypass_sandbox = true;
        }

        if state != "DONE" {
            continue;
        }

        seq += 1;
        let cached = step_cache.remove(&step_index).unwrap_or_default();
        let resolved_tool = cached.tool_name.as_str();

        if is_file_mutating_tool(resolved_tool) {
            last_file_mutation_seq = Some(seq);
            last_file_mutation_step = Some(step_index);
            continue;
        }

        let output = tool_info.and_then(|ti| {
            extract_str_field(ti, &["output", "Output"]).or_else(|| {
                ti.get("result")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|r| extract_str_field(r, &["output", "Output"]))
            })
        });
        let structured_exit = tool_info.and_then(|ti| {
            extract_i32_field(ti, &["exit_code", "ExitCode"]).or_else(|| {
                ti.get("result")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|r| extract_i32_field(r, &["exit_code", "ExitCode"]))
            })
        });

        if resolved_tool == "run_command" {
            let (command_summary, command_truncated) =
                sanitize_command_summary(cached.command_line.as_deref().unwrap_or(""));
            let (exit_code, exit_code_unknown) = parse_known_exit_code(output, structured_exit);
            last_command_seq = Some(seq);
            last_command_step = Some(step_index);

            facts.push(PendingCommandFact {
                source: "run_command",
                step_index,
                seq,
                correlated_step_index: None,
                correlated: true,
                command_summary,
                command_truncated,
                exit_code,
                exit_code_unknown,
                bypass_sandbox_requested: cached.bypass_sandbox,
                call_id: cached.call_id,
                output_handle_for_correlation: exit_code_unknown
                    .then(|| output.unwrap_or("").to_string()),
            });
        } else if resolved_tool == "command_status" {
            let target_id = cached.command_id.as_deref();
            let matched_idx = target_id.and_then(|id| {
                facts.iter().rposition(|obs| {
                    obs.source == "run_command"
                        && (obs.call_id.as_deref() == Some(id)
                            || obs
                                .output_handle_for_correlation
                                .as_deref()
                                .is_some_and(|raw| raw.contains(id)))
                })
            });
            let (exit_code, exit_code_unknown) = parse_known_exit_code(output, structured_exit);
            last_command_seq = Some(seq);
            last_command_step = Some(step_index);

            if let Some(idx) = matched_idx {
                let prior_step = facts[idx].step_index;
                let inherited_summary = facts[idx].command_summary.clone();
                let inherited_truncated = facts[idx].command_truncated;
                let bypass = facts[idx].bypass_sandbox_requested || cached.bypass_sandbox;
                if facts[idx].exit_code_unknown && !exit_code_unknown {
                    facts[idx].exit_code = exit_code;
                    facts[idx].exit_code_unknown = false;
                }
                if cached.bypass_sandbox {
                    facts[idx].bypass_sandbox_requested = true;
                }
                facts.push(PendingCommandFact {
                    source: "command_status",
                    step_index,
                    seq,
                    correlated_step_index: Some(prior_step),
                    correlated: true,
                    command_summary: inherited_summary,
                    command_truncated: inherited_truncated,
                    exit_code,
                    exit_code_unknown,
                    bypass_sandbox_requested: bypass,
                    call_id: cached.call_id,
                    output_handle_for_correlation: None,
                });
            } else {
                let (command_summary, command_truncated) = match target_id {
                    Some(id) => sanitize_command_summary(&format!("command_status {id}")),
                    None => (None, false),
                };
                facts.push(PendingCommandFact {
                    source: "command_status",
                    step_index,
                    seq,
                    correlated_step_index: None,
                    correlated: false,
                    command_summary,
                    command_truncated,
                    exit_code,
                    exit_code_unknown,
                    bypass_sandbox_requested: cached.bypass_sandbox,
                    call_id: cached.call_id,
                    output_handle_for_correlation: None,
                });
            }
        }
    }

    let total_command_steps = facts.len();
    let bypass_request_count = facts.iter().filter(|f| f.bypass_sandbox_requested).count();
    let has_unknown_exit_code = facts.iter().any(|f| f.exit_code_unknown);
    let has_uncorrelated_status = facts.iter().any(|f| !f.correlated);
    let file_mutation_after_last_command = match (last_file_mutation_seq, last_command_seq) {
        (Some(edit_seq), Some(cmd_seq)) => edit_seq > cmd_seq,
        _ => false,
    };

    let command_facts_truncated = total_command_steps > MAX_RECORDED_COMMAND_FACTS;
    let omitted_command_facts = total_command_steps.saturating_sub(MAX_RECORDED_COMMAND_FACTS);
    let command_facts: Vec<NativeCommandFact> = facts
        .into_iter()
        .skip(omitted_command_facts)
        .map(|f| NativeCommandFact {
            source: f.source.to_string(),
            step_index: f.step_index,
            correlated_step_index: f.correlated_step_index,
            correlated: f.correlated,
            command_summary: f.command_summary,
            command_truncated: f.command_truncated,
            exit_code: f.exit_code,
            exit_code_unknown: f.exit_code_unknown,
            bypass_sandbox_requested: f.bypass_sandbox_requested,
            ran_before_last_file_mutation: last_file_mutation_seq
                .is_some_and(|edit_seq| f.seq < edit_seq),
        })
        .collect();

    NativeObservationSummary {
        schema: NATIVE_OBSERVATION_SCHEMA.to_string(),
        source: "agy_stream_json".to_string(),
        untrusted_native_observation: true,
        independent_proof: false,
        claims_final_verification: false,
        benign_metadata_events: metadata.benign_metadata_events,
        benign_metadata_fields: metadata.benign_metadata_fields,
        stderr_bytes_observed,
        total_command_steps,
        omitted_command_facts,
        command_facts_truncated,
        sandbox_bypass_requested: bypass_request_count > 0,
        bypass_request_count,
        has_unknown_exit_code,
        has_uncorrelated_status,
        file_mutation_after_last_command,
        last_file_mutation_step,
        last_command_step,
        command_facts,
        final_response_excerpt: final_response.as_deref().map(build_response_excerpt),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SESSION: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

    fn init_line() -> String {
        json!({
            "event": "init",
            "conversation_id": SESSION,
            "init": {
                "model": "gemini-4-neon-high",
                "permission_mode": "request-review",
                "cwd": r"D:\wt"
            }
        })
        .to_string()
    }

    fn tool_pair(
        step: u64,
        name: &str,
        params: serde_json::Value,
        output: Option<&str>,
        exit_code: Option<i32>,
    ) -> [String; 2] {
        let active = json!({
            "event": "step_update",
            "conversation_id": SESSION,
            "step_update": {
                "conversation_id": SESSION,
                "step_index": step,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": name,
                "call_id": format!("call-{step}"),
                "tool_info": { "name": name, "parameters": params }
            }
        })
        .to_string();
        let mut info = serde_json::Map::new();
        info.insert("name".to_string(), json!(name));
        info.insert("parameters".to_string(), params);
        if let Some(out) = output {
            info.insert("output".to_string(), json!(out));
        }
        if let Some(code) = exit_code {
            info.insert("exit_code".to_string(), json!(code));
        }
        let done = json!({
            "event": "step_update",
            "conversation_id": SESSION,
            "step_update": {
                "conversation_id": SESSION,
                "step_index": step,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": name,
                "call_id": format!("call-{step}"),
                "tool_info": info
            }
        })
        .to_string();
        [active, done]
    }

    fn result_line(resp: &str) -> String {
        json!({
            "event": "result",
            "conversation_id": SESSION,
            "result": {
                "conversation_id": SESSION,
                "status": "SUCCESS",
                "response": resp,
                "finished_reason": "stop"
            }
        })
        .to_string()
    }

    #[test]
    fn observation_records_facts_correlation_unknown_exit_and_bypass_without_claiming_verification()
    {
        let mut lines = vec![init_line()];
        lines.extend(tool_pair(
            1,
            "write_file",
            json!({"Path": "src/lib.rs"}),
            None,
            None,
        ));
        lines.extend(tool_pair(
            2,
            "run_command",
            json!({"CommandLine": "cargo test --frozen", "BypassSandbox": false}),
            Some("Command running in background.\nCommand ID: bg-77\n"),
            None,
        ));
        lines.extend(tool_pair(
            3,
            "command_status",
            json!({"CommandId": "bg-77"}),
            Some("Status: DONE\nCommand exited with code 0.\n\nCommand output:\nRAW_STDOUT_DO_NOT_STORE\n"),
            None,
        ));
        lines.extend(tool_pair(
            4,
            "command_status",
            json!({"CommandId": "orphan-99"}),
            Some("Status: DONE\nNo exit code reported.\n"),
            None,
        ));
        lines.extend(tool_pair(
            5,
            "run_command",
            json!({"CommandLine": "cargo clippy", "BypassSandbox": true}),
            Some("Command exited with code 101.\n"),
            Some(101),
        ));
        lines.push(result_line("Updated src/lib.rs and checked output."));

        let obs = extract_native_observation(
            &lines.join("\n"),
            StreamMetadataCounts {
                benign_metadata_events: 2,
                benign_metadata_fields: 3,
            },
            512,
        );
        assert_eq!(obs.schema, NATIVE_OBSERVATION_SCHEMA);
        assert!(obs.untrusted_native_observation);
        assert!(!obs.independent_proof);
        assert!(!obs.claims_final_verification);
        assert_eq!(obs.benign_metadata_events, 2);
        assert_eq!(obs.benign_metadata_fields, 3);
        assert_eq!(obs.stderr_bytes_observed, 512);
        assert_eq!(obs.total_command_steps, 4);
        assert!(obs.sandbox_bypass_requested);
        assert_eq!(obs.bypass_request_count, 1);
        assert!(obs.has_unknown_exit_code);
        assert!(obs.has_uncorrelated_status);
        assert!(!obs.file_mutation_after_last_command);

        assert_eq!(obs.command_facts[0].step_index, 2);
        assert_eq!(obs.command_facts[0].exit_code, Some(0));
        assert!(!obs.command_facts[0].exit_code_unknown);
        assert_eq!(obs.command_facts[1].source, "command_status");
        assert_eq!(obs.command_facts[1].correlated_step_index, Some(2));
        assert!(obs.command_facts[1].correlated);
        assert_eq!(obs.command_facts[1].exit_code, Some(0));
        assert!(!obs.command_facts[2].correlated);
        assert!(obs.command_facts[2].exit_code_unknown);
        assert_eq!(obs.command_facts[3].exit_code, Some(101));
        assert!(obs.command_facts[3].bypass_sandbox_requested);

        let serialized = serde_json::to_string(&obs).unwrap();
        assert!(!serialized.contains("RAW_STDOUT_DO_NOT_STORE"));
    }

    #[test]
    fn observation_flags_stale_commands_after_later_file_edit_and_conflicting_exit_codes() {
        let mut lines = vec![init_line()];
        lines.extend(tool_pair(
            1,
            "run_command",
            json!({"CommandLine": "cargo test"}),
            Some("Command exited with code 0.\n"),
            Some(1), // conflict between header (0) and structured (1) => unknown!
        ));
        lines.extend(tool_pair(
            2,
            "edit_file",
            json!({"Path": "src/lib.rs"}),
            None,
            None,
        ));
        lines.push(result_line("Edited file after command."));

        let obs = extract_native_observation(&lines.join("\n"), StreamMetadataCounts::default(), 0);
        assert!(obs.file_mutation_after_last_command);
        assert_eq!(obs.last_command_step, Some(1));
        assert_eq!(obs.last_file_mutation_step, Some(2));
        assert!(obs.command_facts[0].ran_before_last_file_mutation);
        assert_eq!(obs.command_facts[0].exit_code, None);
        assert!(obs.command_facts[0].exit_code_unknown);
        assert!(obs.has_unknown_exit_code);
    }

    #[test]
    fn observation_redacts_secrets_and_truncates_bounds() {
        let mut lines = vec![init_line()];
        for i in 1..=20u64 {
            let cmd = format!(
                "tool --token ghp_supersecret1234567890 OPENAI_API_KEY=sk-abcdef12345 {}",
                "a".repeat(200)
            );
            lines.extend(tool_pair(
                i,
                "run_command",
                json!({"CommandLine": cmd}),
                Some("Command exited with code 0.\n\nCommand output:\nLEAKED_STDOUT_LINE\n"),
                Some(0),
            ));
        }
        let resp = format!(
            "Done Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig secret_token=abc\n```rust\nfn private_code() {{}}\n```\n{}",
            "summary ".repeat(100)
        );
        lines.push(result_line(&resp));

        let obs = extract_native_observation(&lines.join("\n"), StreamMetadataCounts::default(), 0);
        assert_eq!(obs.total_command_steps, 20);
        assert_eq!(obs.omitted_command_facts, 4);
        assert!(obs.command_facts_truncated);
        assert_eq!(obs.command_facts.len(), MAX_RECORDED_COMMAND_FACTS);
        for fact in &obs.command_facts {
            assert!(fact.command_truncated);
            let text = fact.command_summary.as_deref().unwrap();
            assert!(text.len() <= MAX_COMMAND_SUMMARY_BYTES);
            assert!(text.contains("[REDACTED]"));
        }
        let excerpt = obs.final_response_excerpt.as_ref().unwrap();
        assert!(excerpt.untrusted);
        assert!(excerpt.truncated);
        assert!(excerpt.text.len() <= MAX_RESPONSE_EXCERPT_BYTES);
        let serialized = serde_json::to_string(&obs).unwrap();
        for forbidden in [
            "ghp_supersecret1234567890",
            "sk-abcdef12345",
            "eyJhbGciOiJIUzI1NiJ9",
            "private_code",
            "LEAKED_STDOUT_LINE",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }
}

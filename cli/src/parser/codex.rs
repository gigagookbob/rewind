// Codex CLI session log (.jsonl) parser.
//
// Codex JSONL uses a nested payload structure unlike Claude Code.
// Two-stage parsing: CodexRawEntry(loose) → CodexEntry(structured).

#![allow(dead_code)]

use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use super::{TokenCounts, roots};

// === Stage 1: Loose parsing types ===

/// Loose representation of a single JSONL line.
/// Keeps payload as serde_json::Value for flexibility.
#[derive(Debug, Deserialize)]
pub struct CodexRawEntry {
    pub timestamp: DateTime<Utc>,
    #[serde(rename = "type")]
    pub entry_type: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

// === Stage 2: Structured enum types ===

/// Categorizes each Codex log entry into meaningful variants.
/// Requires two-stage conversion because Codex has "type" at both
/// the top level and inside the payload.
#[derive(Debug)]
pub enum CodexEntry {
    /// Session start metadata: session ID, working directory, model provider
    SessionMeta {
        timestamp: DateTime<Utc>,
        session_id: String,
        cwd: String,
        model_provider: String,
        /// How the session was started, when `source` is a string: `cli`,
        /// `vscode`, or `exec`. A subagent's `source` is an object and
        /// leaves this empty.
        source: Option<String>,
        subagent_source: Option<String>,
        agent_role: Option<String>,
        agent_nickname: Option<String>,
        /// `source.subagent.thread_spawn.parent_thread_id`: the session that
        /// spawned this one.
        parent_thread_id: Option<String>,
        /// `source.subagent.thread_spawn.agent_path`: this agent's address in
        /// inter-agent messages, e.g. "/root/ada".
        agent_path: Option<String>,
        text: String,
    },
    /// User input message
    UserMessage {
        source_location: Option<super::SourceLocation>,
        timestamp: DateTime<Utc>,
        /// Typed text only: `event_msg` `message`, or `input_text` blocks
        /// without app-injected context.
        text: String,
    },
    /// Assistant (AI) text response
    AssistantMessage {
        source_location: Option<super::SourceLocation>,
        timestamp: DateTime<Utc>,
        /// `output_text` blocks only. Also a subagent's final result.
        text: String,
    },
    /// Message between agents of one multi-agent run (`response_item` of type
    /// `agent_message`). A subagent receives its task this way.
    AgentMessage {
        timestamp: DateTime<Utc>,
        /// Receiving agent's path, e.g. "/root/ada".
        recipient: String,
        /// `input_text` blocks only; encrypted blocks are skipped.
        text: String,
    },
    /// Function (tool) call by the AI
    FunctionCall {
        timestamp: DateTime<Utc>,
        name: String,
        text: String,
    },
    Usage {
        timestamp: DateTime<Utc>,
        event: UsageEvent,
        text: String,
    },
    /// Unknown or unhandled entry
    Other {
        timestamp: DateTime<Utc>,
        entry_type: String,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UsageEvent {
    TurnStarted(Option<String>),
    TurnContext {
        id: Option<String>,
        model: Option<String>,
    },
    Response {
        id: String,
        turn_id: String,
        tokens: TokenCounts,
        thread_total: Option<TokenCounts>,
    },
    Cumulative {
        total: TokenCounts,
        last: Option<TokenCounts>,
    },
}

impl UsageEvent {
    pub fn entry_type(&self) -> &'static str {
        match self {
            Self::TurnContext { .. } => "turn_context",
            Self::Response { .. } => "token_usage_record",
            Self::TurnStarted(_) | Self::Cumulative { .. } => "event_msg",
        }
    }
}

fn token_counts(value: &serde_json::Value) -> Option<TokenCounts> {
    // Codex reports cached_input_tokens as part of input_tokens.
    Some(TokenCounts::new(
        value["input_tokens"].as_u64()?,
        value["output_tokens"].as_u64()?,
    ))
}

fn parse_usage_event(entry_type: &str, payload: &serde_json::Value) -> Option<UsageEvent> {
    match (entry_type, payload["type"].as_str()) {
        ("turn_context", _) => Some(UsageEvent::TurnContext {
            id: optional_non_empty_string(&payload["turn_id"]),
            model: optional_non_empty_string(&payload["model"]),
        }),
        ("event_msg", Some("task_started")) => Some(UsageEvent::TurnStarted(
            optional_non_empty_string(&payload["turn_id"]),
        )),
        ("token_usage_record", _) => Some(UsageEvent::Response {
            id: optional_non_empty_string(&payload["response_id"])?,
            turn_id: optional_non_empty_string(&payload["turn_id"])?,
            tokens: token_counts(&payload["usage"])?,
            thread_total: token_counts(&payload["thread_token_usage"]),
        }),
        ("event_msg", Some("token_count")) => {
            let info = &payload["info"];
            Some(UsageEvent::Cumulative {
                total: token_counts(&info["total_token_usage"])?,
                last: token_counts(&info["last_token_usage"]),
            })
        }
        _ => None,
    }
}

/// Classifies Codex sessions from explicit SessionMeta metadata only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexSessionKind {
    Interactive,
    /// Spawned by another Codex session.
    Subagent,
    /// Started without a person at the prompt (`codex exec`, the SDK).
    Automated,
}

/// `session_meta.source` of non-interactive runs. Verified on 16 local
/// rollouts: all come from `codex exec`, the TypeScript SDK, or one-shot
/// calls the desktop app makes itself, and none has more than a few turns
/// typed by a person.
const SOURCE_EXEC: &str = "exec";

fn collect_json_string_leaves(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => {
            if !s.trim().is_empty() {
                out.push(s.clone());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_string_leaves(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for value in map.values() {
                collect_json_string_leaves(value, out);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

fn join_unique_lines(parts: &[String]) -> String {
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            lines.push(trimmed.to_string());
        }
    }
    lines.join("\n")
}

fn extract_payload_text(payload: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    collect_json_string_leaves(payload, &mut parts);
    join_unique_lines(&parts)
}

fn optional_non_empty_string(value: &serde_json::Value) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.to_string())
}

/// `response_item` payload type for inter-agent messages. Verified: all 50
/// forked subagent rollouts receive their task as the first `agent_message`
/// whose `recipient` is their own `agent_path`.
const PAYLOAD_AGENT_MESSAGE: &str = "agent_message";

/// `response_item` payload types that record a tool call; both carry the
/// tool in `name`. Verified locally: since October 2026 the `exec` tool is
/// logged as `custom_tool_call` (6,694 lines) next to 3,269 `function_call`
/// lines for the other tools.
const TOOL_CALL_PAYLOAD_TYPES: [&str; 2] = ["function_call", "custom_tool_call"];

/// `session_meta` fields sent as the `[META]` line: where the session ran.
/// Verified on 141 local `session_meta` lines: the rest is Codex's own
/// `base_instructions` (~21,500 chars each), account and window ids,
/// versions, and timestamps.
const SESSION_META_PROMPT_FIELDS: [&str; 6] = [
    "/cwd",
    "/git/branch",
    "/git/repository_url",
    "/id",
    "/model_provider",
    // A subagent's `source` is an object; only the string form is kept.
    "/source",
];

fn session_meta_text(payload: &serde_json::Value) -> String {
    let parts: Vec<String> = SESSION_META_PROMPT_FIELDS
        .iter()
        .filter_map(|pointer| payload.pointer(pointer)?.as_str())
        .map(str::to_string)
        .collect();
    join_unique_lines(&parts)
}

/// Reads one string field of `source.subagent.thread_spawn`.
fn thread_spawn_field(payload: &serde_json::Value, field: &str) -> Option<String> {
    payload
        .get("source")?
        .get("subagent")?
        .get("thread_spawn")?
        .get(field)
        .and_then(optional_non_empty_string)
}

/// Joins the text of `input_text` blocks in a payload's `content` array.
fn extract_input_text_blocks(payload: &serde_json::Value) -> String {
    let Some(content) = payload["content"].as_array() else {
        return String::new();
    };
    content
        .iter()
        .filter(|block| block["type"].as_str() == Some("input_text"))
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_subagent_source(payload: &serde_json::Value) -> Option<String> {
    let source = payload.get("source")?.as_object()?;
    let subagent = source.get("subagent")?;
    match subagent {
        serde_json::Value::String(_) => optional_non_empty_string(subagent),
        // ThreadSpawn and Other carry nested metadata rather than a unit string.
        serde_json::Value::Object(details) if !details.is_empty() => Some(subagent.to_string()),
        _ => None,
    }
}

/// Returns `Subagent` if any `SessionMeta` entry carries an explicit hard
/// signal (`source.subagent`, `agent_role`, or `agent_nickname`), then
/// `Automated` if any says `source: "exec"`; otherwise `Interactive`.
/// Conservative by design: a single signal in any merged entry classifies
/// the whole session.
pub fn classify_codex_session(entries: &[CodexEntry]) -> CodexSessionKind {
    let mut kind = CodexSessionKind::Interactive;
    for entry in entries {
        let CodexEntry::SessionMeta {
            source,
            subagent_source,
            agent_role,
            agent_nickname,
            ..
        } = entry
        else {
            continue;
        };
        if subagent_source.is_some() || agent_role.is_some() || agent_nickname.is_some() {
            return CodexSessionKind::Subagent;
        }
        if source.as_deref() == Some(SOURCE_EXEC) {
            kind = CodexSessionKind::Automated;
        }
    }
    kind
}

impl CodexEntry {
    /// Converts a CodexRawEntry into a structured CodexEntry variant.
    /// Missing fields default to empty strings since the Codex JSONL schema
    /// is unofficial and may vary across versions.
    pub fn from_raw(raw: CodexRawEntry) -> Self {
        let ts = raw.timestamp;
        let entry_type = raw.entry_type;
        let payload = &raw.payload;
        let payload_text = extract_payload_text(payload);
        if let Some(event) = parse_usage_event(&entry_type, payload) {
            return CodexEntry::Usage {
                timestamp: ts,
                event,
                text: payload_text,
            };
        }

        match entry_type.as_str() {
            "session_meta" => {
                let session_id = payload["id"].as_str().unwrap_or_default().to_string();
                let cwd = payload["cwd"].as_str().unwrap_or_default().to_string();
                let model_provider = payload["model_provider"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let subagent_source = extract_subagent_source(payload);
                let agent_role = payload
                    .get("agent_role")
                    .and_then(optional_non_empty_string);
                let agent_nickname = payload
                    .get("agent_nickname")
                    .and_then(optional_non_empty_string);
                CodexEntry::SessionMeta {
                    timestamp: ts,
                    session_id,
                    cwd,
                    model_provider,
                    source: payload.get("source").and_then(optional_non_empty_string),
                    subagent_source,
                    agent_role,
                    agent_nickname,
                    parent_thread_id: thread_spawn_field(payload, "parent_thread_id"),
                    agent_path: thread_spawn_field(payload, "agent_path"),
                    text: session_meta_text(payload),
                }
            }
            // Other payload strings (`images` data URLs, local file paths,
            // `kind`) are not what the user typed.
            "event_msg" if payload["type"].as_str() == Some("user_message") => {
                CodexEntry::UserMessage {
                    source_location: None,
                    timestamp: ts,
                    text: payload["message"]
                        .as_str()
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                }
            }
            "response_item"
                if payload["type"].as_str() == Some("message")
                    && payload["role"].as_str() == Some("user") =>
            {
                let text = extract_codex_input_text(payload);
                if text.is_empty() {
                    CodexEntry::Other {
                        timestamp: ts,
                        entry_type,
                        text,
                    }
                } else {
                    CodexEntry::UserMessage {
                        source_location: None,
                        timestamp: ts,
                        text,
                    }
                }
            }
            "response_item"
                if payload["type"].as_str() == Some("message")
                    && payload["role"].as_str() == Some("assistant") =>
            {
                // Verified: besides `output_text`, all 1,867 local answers
                // carry only ids, `phase`, `status`, and type names.
                CodexEntry::AssistantMessage {
                    source_location: None,
                    timestamp: ts,
                    text: extract_codex_output_text(payload).trim().to_string(),
                }
            }
            "response_item" if payload["type"].as_str() == Some(PAYLOAD_AGENT_MESSAGE) => {
                CodexEntry::AgentMessage {
                    timestamp: ts,
                    recipient: payload["recipient"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    text: extract_input_text_blocks(payload),
                }
            }
            "response_item"
                if payload["type"]
                    .as_str()
                    .is_some_and(|kind| TOOL_CALL_PAYLOAD_TYPES.contains(&kind)) =>
            {
                let name = payload["name"].as_str().unwrap_or_default().to_string();
                let text = join_unique_lines(&[name.clone(), payload_text.clone()]);
                CodexEntry::FunctionCall {
                    timestamp: ts,
                    name,
                    text,
                }
            }
            _ => CodexEntry::Other {
                timestamp: ts,
                entry_type,
                text: payload_text,
            },
        }
    }
}

/// Desktop rollouts store user turns as input_text blocks. Context injected
/// by the app is not a user decision and must not become journal material.
fn extract_codex_input_text(payload: &serde_json::Value) -> String {
    let Some(content) = payload["content"].as_array() else {
        return String::new();
    };
    content
        .iter()
        .filter(|block| block["type"].as_str() == Some("input_text"))
        .filter_map(|block| block["text"].as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .filter(|text| {
            let injected_context = text.starts_with("<environment_context>")
                || text.starts_with("<external_codex_apps_open_page>")
                || (text.starts_with("# AGENTS.md instructions")
                    && text.contains("<INSTRUCTIONS>"));
            !injected_context
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extracts text from output_text blocks in the payload's content array.
fn extract_codex_output_text(payload: &serde_json::Value) -> String {
    let Some(content) = payload["content"].as_array() else {
        return String::new();
    };

    content
        .iter()
        .filter(|block| block["type"].as_str() == Some("output_text"))
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
}

// === File discovery ===

/// Returns all existing Codex session roots in priority order.
/// Priority: config overrides -> CODEX_HOME -> native home -> WSL Windows homes.
pub fn discover_codex_session_roots(config_roots: Option<&[String]>) -> Vec<PathBuf> {
    let home = dirs::home_dir();
    discover_codex_session_roots_with_home(
        config_roots,
        home.as_deref(),
        std::env::var_os("CODEX_HOME").map(PathBuf::from).as_deref(),
    )
}

fn discover_codex_session_roots_with_home(
    config_roots: Option<&[String]>,
    home: Option<&Path>,
    codex_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(roots) = config_roots {
        candidates.extend(
            roots
                .iter()
                .map(|r| crate::config::expand_tilde_with_home(r, home)),
        );
    }

    if let Some(codex_home) = codex_home {
        candidates.push(codex_home.join("sessions"));
    }

    if let Some(home) = home {
        candidates.push(home.join(".codex").join("sessions"));
    }

    if cfg!(target_os = "linux") && roots::is_wsl_environment() {
        for win_home in roots::wsl_windows_home_candidates() {
            candidates.push(win_home.join(".codex").join("sessions"));
        }
    }

    roots::dedupe_existing_paths(candidates)
}

/// Backward-compatible single-root API.
pub fn discover_codex_sessions_dir() -> Result<PathBuf, super::ParseError> {
    if let Some(root) = discover_codex_session_roots(None).into_iter().next() {
        return Ok(root);
    }

    let home = dirs::home_dir().ok_or("Could not determine home directory")?;
    Ok(home.join(".codex").join("sessions"))
}

/// Lists session files for a specific date.
/// Codex stores sessions in YYYY/MM/DD/ subdirectories.
pub fn list_session_files_for_date(
    sessions_dir: &Path,
    date: NaiveDate,
) -> Result<Vec<PathBuf>, super::ParseError> {
    let date_path = sessions_dir
        .join(date.format("%Y").to_string())
        .join(date.format("%m").to_string())
        .join(date.format("%d").to_string());

    if !date_path.exists() {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    for entry in std::fs::read_dir(&date_path)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && is_rollout_file(&path) {
            files.push(path);
        }
    }

    Ok(files)
}

/// Folder name of a Codex sessions root (`<codex home>/sessions`).
const SESSIONS_DIR: &str = "sessions";
/// Folder next to `sessions/` holding rollouts of archived sessions.
/// Verified locally: 10 rollouts, flat (no date folders), none of them also
/// present under `sessions/`.
const ARCHIVED_SESSIONS_DIR: &str = "archived_sessions";

/// Lists rollouts in the archive folder beside `sessions_dir`, sorted by
/// name. A root not named `sessions` (a custom config root) has no known
/// archive folder, and a missing folder gives nothing. Callers check actual
/// activity, as with rollouts from date folders.
pub fn list_archived_session_files(sessions_dir: &Path) -> Vec<PathBuf> {
    if sessions_dir
        .file_name()
        .is_none_or(|name| name != SESSIONS_DIR)
    {
        return Vec::new();
    }
    let Some(codex_home) = sessions_dir.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(codex_home.join(ARCHIVED_SESSIONS_DIR)) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_rollout_file(path))
        .collect();
    files.sort();
    files
}

const ROLLOUT_SUFFIX: &str = ".jsonl";
/// Codex compresses rollouts it is done writing to `<name>.jsonl.zst`.
/// Verified locally: 1,089 of 1,091 rollouts are stored this way.
const COMPRESSED_SUFFIX: &str = ".zst";

/// True for `*.jsonl` and `*.jsonl.zst`. A compressed rollout is left out
/// while its plain twin still exists, so one rollout is never read twice.
fn is_rollout_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name.ends_with(ROLLOUT_SUFFIX) {
        return true;
    }
    name.strip_suffix(COMPRESSED_SUFFIX).is_some_and(|plain| {
        plain.ends_with(ROLLOUT_SUFFIX) && !path.with_file_name(plain).exists()
    })
}

/// Opens a rollout for line-by-line reading. A `.zst` rollout is decompressed
/// while it is read, so the whole file is never held in memory.
fn open_rollout_reader(path: &Path) -> Result<Box<dyn BufRead>, super::ParseError> {
    let file = std::fs::File::open(path)?;
    let compressed = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(COMPRESSED_SUFFIX));
    if compressed {
        let decoder = zstd::stream::read::Decoder::new(file)?;
        Ok(Box::new(std::io::BufReader::new(decoder)))
    } else {
        Ok(Box::new(std::io::BufReader::new(file)))
    }
}

/// Reads only the `session_meta` entries at the top of a rollout and stops at
/// the first other entry. Used for rollouts with no activity on the target
/// date: their id and spawn info still link subagents to parents, but their
/// body (3 GB locally once decompressed) is not needed.
pub fn parse_codex_session_meta_head(path: &Path) -> Result<Vec<CodexEntry>, super::ParseError> {
    let mut entries = Vec::new();
    for line in open_rollout_reader(path)?.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<CodexRawEntry>(&line) else {
            break;
        };
        let entry = CodexEntry::from_raw(raw);
        if !matches!(entry, CodexEntry::SessionMeta { .. }) {
            break;
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// Rollouts stay in their start-date folder when resumed. Scan all valid
/// date folders up to the target UTC day; callers check actual activity.
pub fn list_session_files_for_local_date(
    sessions_dir: &Path,
    local_date: NaiveDate,
) -> Result<Vec<PathBuf>, super::ParseError> {
    let last_date = super::utc_dates_for_local_date(local_date)?
        .into_iter()
        .max()
        .ok_or("Missing UTC date window")?;
    let mut dates = Vec::new();
    if !sessions_dir.exists() {
        return Ok(Vec::new());
    }
    for year in std::fs::read_dir(sessions_dir)?.flatten() {
        let Ok(y) = year.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(months) = std::fs::read_dir(year.path()) else {
            continue;
        };
        for month in months.flatten() {
            let Ok(m) = month.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(days) = std::fs::read_dir(month.path()) else {
                continue;
            };
            for day in days.flatten() {
                let Ok(d) = day.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if let Some(date) = NaiveDate::from_ymd_opt(y, m, d)
                    && date <= last_date
                {
                    dates.push(date);
                }
            }
        }
    }
    dates.sort();
    dates.dedup();
    let mut files = Vec::new();
    for date in dates {
        let mut day_files = list_session_files_for_date(sessions_dir, date)?;
        day_files.sort();
        files.extend(day_files);
    }
    Ok(files)
}

/// Extracts the local date from a CodexEntry's timestamp.
pub fn entry_local_date(entry: &CodexEntry) -> Option<NaiveDate> {
    entry_timestamp(entry).map(|ts| ts.with_timezone(&chrono::Local).date_naive())
}

/// Returns UTC timestamp for timestamp-bearing Codex entries.
pub fn entry_timestamp(entry: &CodexEntry) -> Option<DateTime<Utc>> {
    match entry {
        CodexEntry::SessionMeta { timestamp, .. }
        | CodexEntry::UserMessage { timestamp, .. }
        | CodexEntry::AssistantMessage { timestamp, .. }
        | CodexEntry::AgentMessage { timestamp, .. }
        | CodexEntry::FunctionCall { timestamp, .. }
        | CodexEntry::Usage { timestamp, .. }
        | CodexEntry::Other { timestamp, .. } => Some(*timestamp),
    }
}

/// Filters Codex entries to only those belonging to the given local date.
/// SessionMeta entries are always preserved regardless of date, because
/// they carry session metadata needed by `summarize_codex_entries`.
pub fn filter_entries_by_local_date(entries: Vec<CodexEntry>, date: NaiveDate) -> Vec<CodexEntry> {
    let window = super::local_date_to_utc_window(date).ok();

    entries
        .into_iter()
        .filter(|entry| {
            matches!(entry, CodexEntry::SessionMeta { .. })
                || entry_timestamp(entry).is_some_and(|ts| {
                    if let Some(window) = window {
                        window.contains(ts)
                    } else {
                        // Fallback if local midnight resolution fails unexpectedly.
                        ts.with_timezone(&chrono::Local).date_naive() == date
                    }
                })
        })
        .collect()
}

/// Parses a rollout (`.jsonl` or `.jsonl.zst`) into a vector of CodexEntry.
/// Skips invalid lines with a warning.
pub fn parse_codex_jsonl_file(path: &Path) -> Result<Vec<CodexEntry>, super::ParseError> {
    let reader = open_rollout_reader(path)?;
    let mut entries = Vec::new();
    let mut response_user_indices = HashSet::new();
    let mut event_users: HashMap<String, Vec<DateTime<Utc>>> = HashMap::new();

    for (line_num, line_result) in reader.lines().enumerate() {
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }

        match serde_json::from_str::<CodexRawEntry>(&line) {
            Ok(raw) => {
                let response_user = raw.entry_type == "response_item"
                    && raw.payload["type"].as_str() == Some("message")
                    && raw.payload["role"].as_str() == Some("user");
                if raw.entry_type == "event_msg"
                    && raw.payload["type"].as_str() == Some("user_message")
                    && let Some(text) = raw.payload["message"].as_str()
                {
                    event_users
                        .entry(text.trim().to_string())
                        .or_default()
                        .push(raw.timestamp);
                }
                if response_user {
                    response_user_indices.insert(entries.len());
                }
                let mut entry = CodexEntry::from_raw(raw);
                match &mut entry {
                    CodexEntry::UserMessage {
                        source_location, ..
                    }
                    | CodexEntry::AssistantMessage {
                        source_location, ..
                    } => {
                        *source_location = Some(super::SourceLocation::new(path, line_num + 1));
                    }
                    _ => {}
                }
                entries.push(entry);
            }
            Err(err) => {
                eprintln!(
                    "Warning: Failed to parse line {} in {}: {}",
                    line_num + 1,
                    path.display(),
                    err
                );
            }
        }
    }

    // Older rollouts may record the same turn in both formats. Keep their
    // event_msg copy, while preserving later identical questions and turns
    // from a resumed session that switched to the newer format.
    Ok(entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            if response_user_indices.contains(&index)
                && let CodexEntry::UserMessage {
                    timestamp, text, ..
                } = &entry
                && event_users.get_mut(text.trim()).is_some_and(|times| {
                    let matched = times
                        .iter()
                        .position(|time| (*timestamp - *time).num_milliseconds().abs() <= 5_000);
                    if let Some(index) = matched {
                        times.swap_remove(index);
                        true
                    } else {
                        false
                    }
                })
            {
                None
            } else {
                Some(entry)
            }
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CodexEntryFingerprint {
    SessionMeta {
        timestamp_millis: i64,
        session_id: String,
        cwd: String,
        model_provider: String,
        source: Option<String>,
        subagent_source: Option<String>,
        agent_role: Option<String>,
        agent_nickname: Option<String>,
        parent_thread_id: Option<String>,
        agent_path: Option<String>,
        text: String,
    },
    UserMessage {
        timestamp_millis: i64,
        text: String,
    },
    AssistantMessage {
        timestamp_millis: i64,
        text: String,
    },
    AgentMessage {
        timestamp_millis: i64,
        recipient: String,
        text: String,
    },
    FunctionCall {
        timestamp_millis: i64,
        name: String,
        text: String,
    },
    Other {
        timestamp_millis: i64,
        entry_type: String,
        text: String,
    },
}

fn entry_fingerprint(entry: &CodexEntry) -> CodexEntryFingerprint {
    match entry {
        CodexEntry::SessionMeta {
            timestamp,
            session_id,
            cwd,
            model_provider,
            source,
            subagent_source,
            agent_role,
            agent_nickname,
            parent_thread_id,
            agent_path,
            text,
        } => CodexEntryFingerprint::SessionMeta {
            timestamp_millis: timestamp.timestamp_millis(),
            session_id: session_id.clone(),
            cwd: cwd.clone(),
            model_provider: model_provider.clone(),
            source: source.clone(),
            subagent_source: subagent_source.clone(),
            agent_role: agent_role.clone(),
            agent_nickname: agent_nickname.clone(),
            parent_thread_id: parent_thread_id.clone(),
            agent_path: agent_path.clone(),
            text: text.clone(),
        },
        CodexEntry::UserMessage {
            timestamp, text, ..
        } => CodexEntryFingerprint::UserMessage {
            timestamp_millis: timestamp.timestamp_millis(),
            text: text.clone(),
        },
        CodexEntry::AssistantMessage {
            timestamp, text, ..
        } => CodexEntryFingerprint::AssistantMessage {
            timestamp_millis: timestamp.timestamp_millis(),
            text: text.clone(),
        },
        CodexEntry::AgentMessage {
            timestamp,
            recipient,
            text,
        } => CodexEntryFingerprint::AgentMessage {
            timestamp_millis: timestamp.timestamp_millis(),
            recipient: recipient.clone(),
            text: text.clone(),
        },
        CodexEntry::FunctionCall {
            timestamp,
            name,
            text,
        } => CodexEntryFingerprint::FunctionCall {
            timestamp_millis: timestamp.timestamp_millis(),
            name: name.clone(),
            text: text.clone(),
        },
        // Usage events keep the same analysis deduplication rules as before.
        CodexEntry::Usage {
            timestamp,
            event,
            text,
        } => CodexEntryFingerprint::Other {
            timestamp_millis: timestamp.timestamp_millis(),
            entry_type: event.entry_type().to_string(),
            text: text.clone(),
        },
        CodexEntry::Other {
            timestamp,
            entry_type,
            text,
        } => CodexEntryFingerprint::Other {
            timestamp_millis: timestamp.timestamp_millis(),
            entry_type: entry_type.clone(),
            text: text.clone(),
        },
    }
}

/// Dedupe Codex entries by fingerprint.
pub fn dedupe_entries(entries: Vec<CodexEntry>) -> Vec<CodexEntry> {
    let mut seen: HashSet<CodexEntryFingerprint> = HashSet::new();
    let mut deduped = Vec::new();

    for entry in entries {
        let fingerprint = entry_fingerprint(&entry);
        if seen.insert(fingerprint) {
            deduped.push(entry);
        }
    }

    deduped
}

/// Sorts entries by timestamp while keeping non-timestamp entries at the end.
pub fn sort_entries_by_timestamp(entries: &mut [CodexEntry]) {
    entries.sort_by(|a, b| match (entry_timestamp(a), entry_timestamp(b)) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
}

// === Session summary ===

/// Summary of a single Codex session.
#[derive(Debug)]
pub struct CodexSessionSummary {
    pub session_id: String,
    pub cwd: String,
    pub model_provider: String,
    pub user_count: usize,
    pub assistant_count: usize,
    pub function_call_count: usize,
}

/// Builds a session summary from parsed entries.
/// Uses the first SessionMeta for session info; defaults to empty strings if absent.
pub fn summarize_codex_entries(entries: &[CodexEntry]) -> CodexSessionSummary {
    let mut summary = CodexSessionSummary {
        session_id: String::new(),
        cwd: String::new(),
        model_provider: String::new(),
        user_count: 0,
        assistant_count: 0,
        function_call_count: 0,
    };

    for entry in entries {
        match entry {
            CodexEntry::SessionMeta {
                session_id,
                cwd,
                model_provider,
                ..
            } => {
                if summary.session_id.is_empty() {
                    summary.session_id.clone_from(session_id);
                    summary.cwd.clone_from(cwd);
                    summary.model_provider.clone_from(model_provider);
                }
            }
            CodexEntry::UserMessage { .. } => summary.user_count += 1,
            CodexEntry::AssistantMessage { .. } => summary.assistant_count += 1,
            CodexEntry::FunctionCall { .. } => summary.function_call_count += 1,
            CodexEntry::AgentMessage { .. }
            | CodexEntry::Usage { .. }
            | CodexEntry::Other { .. } => {}
        }
    }

    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_local_date_discovers_old_rollouts_but_not_future_folders() {
        let base = std::env::temp_dir().join(format!("rwd_old_folders_{}", std::process::id()));
        let old = base.join("2025/12/31");
        let future = base.join("2099/01/03");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&future).unwrap();
        let old_file = old.join("rollout-old.jsonl");
        std::fs::write(&old_file, "").unwrap();
        std::fs::write(future.join("rollout-future.jsonl"), "").unwrap();
        let files =
            list_session_files_for_local_date(&base, NaiveDate::from_ymd_opt(2099, 1, 1).unwrap())
                .unwrap();
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(files, vec![old_file]);
    }

    const USER_LINE: &str = r#"{"timestamp":"2099-01-01T12:01:00Z","type":"event_msg","payload":{"type":"user_message","message":"hello"}}"#;

    fn write_zst(path: &Path, text: &str) {
        let compressed = zstd::encode_all(text.as_bytes(), 0).expect("compress");
        std::fs::write(path, compressed).expect("write zst");
    }

    #[test]
    fn test_list_session_files_for_date_includes_zst_rollouts() {
        let base = std::env::temp_dir().join(format!("rwd_zst_listing_{}", std::process::id()));
        let day = base.join("2099/01/01");
        std::fs::create_dir_all(&day).unwrap();
        for name in [
            "rollout-a.jsonl",
            "rollout-b.jsonl.zst",
            "rollout-c.jsonl",
            // Same rollout in both forms: only the plain one is read.
            "rollout-c.jsonl.zst",
            "notes.txt",
            "other.zst",
        ] {
            std::fs::write(day.join(name), "").unwrap();
        }
        let mut files =
            list_session_files_for_date(&base, NaiveDate::from_ymd_opt(2099, 1, 1).unwrap())
                .unwrap();
        files.sort();
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(
            files,
            vec![
                day.join("rollout-a.jsonl"),
                day.join("rollout-b.jsonl.zst"),
                day.join("rollout-c.jsonl"),
            ]
        );
    }

    #[test]
    fn test_list_archived_session_files_reads_folder_next_to_sessions() {
        let base =
            std::env::temp_dir().join(format!("rwd_archived_listing_{}", std::process::id()));
        let sessions = base.join("sessions");
        let archived = base.join("archived_sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archived).unwrap();
        for name in ["rollout-b.jsonl.zst", "rollout-a.jsonl", "notes.txt"] {
            std::fs::write(archived.join(name), "").unwrap();
        }
        // A root with another name has no known archive folder beside it.
        let custom = base.join("custom-root");
        std::fs::create_dir_all(&custom).unwrap();

        let files = list_archived_session_files(&sessions);
        let from_custom = list_archived_session_files(&custom);
        std::fs::remove_dir_all(&base).unwrap();

        assert_eq!(
            files,
            vec![
                archived.join("rollout-a.jsonl"),
                archived.join("rollout-b.jsonl.zst"),
            ]
        );
        assert!(from_custom.is_empty());
    }

    #[test]
    fn test_parse_codex_jsonl_file_reads_zst_rollout() {
        let path = std::env::temp_dir().join(format!(
            "rwd-codex-compressed-{}.jsonl.zst",
            std::process::id()
        ));
        write_zst(&path, &format!("{USER_LINE}\n"));
        let entries = parse_codex_jsonl_file(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let [CodexEntry::UserMessage { text, .. }] = entries.as_slice() else {
            panic!("expected one user entry, got {entries:?}")
        };
        assert_eq!(text, "hello");
    }

    #[test]
    fn test_parse_codex_session_meta_head_stops_at_first_other_entry() {
        let meta = |id: &str| {
            format!(
                r#"{{"timestamp":"2099-01-01T12:00:00Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/p","model_provider":"openai"}}}}"#
            )
        };
        let log = format!("{}\n{USER_LINE}\n{}\n", meta("own"), meta("later"));
        let dir = std::env::temp_dir();
        let plain = dir.join(format!("rwd-codex-head-{}.jsonl", std::process::id()));
        let compressed = dir.join(format!("rwd-codex-head-{}.jsonl.zst", std::process::id()));
        std::fs::write(&plain, &log).unwrap();
        write_zst(&compressed, &log);
        for path in [&plain, &compressed] {
            let entries = parse_codex_session_meta_head(path).unwrap();
            std::fs::remove_file(path).unwrap();
            let [CodexEntry::SessionMeta { session_id, .. }] = entries.as_slice() else {
                panic!("expected only the leading meta, got {entries:?}")
            };
            assert_eq!(session_id, "own");
        }
    }

    #[test]
    fn test_source_location_survives_codex_deduplication() {
        let path =
            std::env::temp_dir().join(format!("rwd-codex-location-{}.jsonl", std::process::id()));
        std::fs::write(&path, "\n{\"timestamp\":\"2026-10-31T00:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"keep it simple\"}}\n").unwrap();
        let entries = dedupe_entries(parse_codex_jsonl_file(&path).unwrap());
        let CodexEntry::UserMessage {
            source_location, ..
        } = &entries[0]
        else {
            panic!("user entry")
        };
        assert_eq!(source_location.as_ref().unwrap().line, 2);
        assert_eq!(source_location.as_ref().unwrap().path, path);
        std::fs::remove_file(path).unwrap();
    }
    use std::io::Write;

    #[test]
    fn test_parse_session_meta_entry() {
        let json = r#"{"timestamp":"2026-03-16T09:00:00Z","type":"session_meta","payload":{"id":"sess-abc","cwd":"/home/user/project","model_provider":"openai"}}"#;
        let raw: CodexRawEntry = serde_json::from_str(json).unwrap();
        let entry = CodexEntry::from_raw(raw);

        if let CodexEntry::SessionMeta {
            session_id,
            cwd,
            model_provider,
            ..
        } = entry
        {
            assert_eq!(session_id, "sess-abc");
            assert_eq!(cwd, "/home/user/project");
            assert_eq!(model_provider, "openai");
        } else {
            panic!("Expected SessionMeta variant");
        }
    }

    #[test]
    fn test_parse_session_meta_text_keeps_only_session_context() {
        let json = r#"{"timestamp":"2026-10-25T09:00:00Z","type":"session_meta","payload":{"id":"sess-abc","session_id":"sess-abc","timestamp":"2026-10-25T09:00:00Z","cwd":"/home/user/project","originator":"Codex Desktop","cli_version":"0.164.0","source":"vscode","thread_source":"user","model_provider":"openai","creator_account_id":"acct-marker","creator_user_id":"user-marker","context_window":{"window_id":"window-marker"},"history_mode":"paginated","runtime_workspace_roots":["/home/user/other"],"base_instructions":{"text":"You are Codex. INSTRUCTIONS-MARKER","provenance":{"type":"model","model":"gpt-5.5"}},"git":{"commit_hash":"0123456789abcdef0123456789abcdef01234567","branch":"feat/login","repository_url":"https://github.com/example/project.git"}}}"#;
        let entry = CodexEntry::from_raw(serde_json::from_str(json).unwrap());

        if let CodexEntry::SessionMeta { text, .. } = entry {
            assert_eq!(
                text,
                "/home/user/project\nfeat/login\nhttps://github.com/example/project.git\nsess-abc\nopenai\nvscode"
            );
        } else {
            panic!("Expected SessionMeta variant");
        }
    }

    #[test]
    fn test_parse_session_meta_text_skips_object_source() {
        let json = r#"{"timestamp":"2026-10-25T09:00:00Z","type":"session_meta","payload":{"id":"sess-sub","cwd":"/project","model_provider":"openai","source":{"subagent":{"thread_spawn":{"parent_thread_id":"sess-parent","agent_path":"/root/ada"}}}}}"#;
        let entry = CodexEntry::from_raw(serde_json::from_str(json).unwrap());

        if let CodexEntry::SessionMeta { text, .. } = entry {
            assert_eq!(text, "/project\nsess-sub\nopenai");
        } else {
            panic!("Expected SessionMeta variant");
        }
    }

    #[test]
    fn test_parse_session_meta_entry_preserves_subagent_metadata() {
        let json = r#"{"timestamp":"2026-04-22T09:00:00Z","type":"session_meta","payload":{"id":"sess-sub","cwd":"/Users/jinwoohan/.codex/memories","model_provider":"openai","source":{"subagent":"memory_consolidation"},"agent_role":"memory builder","agent_nickname":"Morpheus"}}"#;
        let raw: CodexRawEntry = serde_json::from_str(json).unwrap();
        let entry = CodexEntry::from_raw(raw);

        if let CodexEntry::SessionMeta {
            session_id,
            cwd,
            model_provider,
            subagent_source,
            agent_role,
            agent_nickname,
            ..
        } = entry
        {
            assert_eq!(session_id, "sess-sub");
            assert_eq!(cwd, "/Users/jinwoohan/.codex/memories");
            assert_eq!(model_provider, "openai");
            assert_eq!(subagent_source.as_deref(), Some("memory_consolidation"));
            assert_eq!(agent_role.as_deref(), Some("memory builder"));
            assert_eq!(agent_nickname.as_deref(), Some("Morpheus"));
        } else {
            panic!("Expected SessionMeta variant");
        }
    }

    #[test]
    fn test_parse_session_meta_entry_ignores_string_source_for_subagent_detection() {
        let json = r#"{"timestamp":"2026-04-22T09:00:00Z","type":"session_meta","payload":{"id":"sess-cli","cwd":"/Users/jinwoohan/workspace/repos/personal/rwd","model_provider":"openai","source":"cli"}}"#;
        let raw: CodexRawEntry = serde_json::from_str(json).unwrap();
        let entry = CodexEntry::from_raw(raw);

        if let CodexEntry::SessionMeta {
            subagent_source,
            agent_role,
            agent_nickname,
            ..
        } = entry
        {
            assert_eq!(subagent_source, None);
            assert_eq!(agent_role, None);
            assert_eq!(agent_nickname, None);
        } else {
            panic!("Expected SessionMeta variant");
        }
    }

    #[test]
    fn test_parse_session_meta_entry_reads_thread_spawn_link() {
        let json = r#"{"timestamp":"2026-10-21T13:34:55Z","type":"session_meta","payload":{"id":"child","forked_from_id":"parent","cwd":"/p","model_provider":"openai","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent","depth":1,"agent_path":"/root/ada","agent_nickname":"Ada","agent_role":null}}},"agent_nickname":"Ada","agent_path":"/root/ada"}}"#;
        let entry = CodexEntry::from_raw(serde_json::from_str(json).unwrap());

        if let CodexEntry::SessionMeta {
            session_id,
            subagent_source,
            agent_nickname,
            parent_thread_id,
            agent_path,
            ..
        } = entry
        {
            assert_eq!(session_id, "child");
            assert!(subagent_source.is_some());
            assert_eq!(agent_nickname.as_deref(), Some("Ada"));
            assert_eq!(parent_thread_id.as_deref(), Some("parent"));
            assert_eq!(agent_path.as_deref(), Some("/root/ada"));
        } else {
            panic!("Expected SessionMeta variant");
        }
    }

    #[test]
    fn test_parse_session_meta_entry_without_thread_spawn_has_no_link() {
        let json = r#"{"timestamp":"2026-04-22T09:00:00Z","type":"session_meta","payload":{"id":"sess-sub","cwd":"/p","model_provider":"openai","source":{"subagent":"memory_consolidation"}}}"#;
        let entry = CodexEntry::from_raw(serde_json::from_str(json).unwrap());
        assert!(matches!(
            entry,
            CodexEntry::SessionMeta {
                parent_thread_id: None,
                agent_path: None,
                ..
            }
        ));
    }

    #[test]
    fn test_parse_agent_message_reads_recipient_and_input_text() {
        let json = r#"{"timestamp":"2026-10-21T13:35:00Z","type":"response_item","payload":{"type":"agent_message","id":"m1","author":"/root","recipient":"/root/ada","content":[{"type":"encrypted_content","encrypted_content":"OPAQUE"},{"type":"input_text","text":"Check the parser"}],"internal_chat_message_metadata_passthrough":{}}}"#;
        let entry = CodexEntry::from_raw(serde_json::from_str(json).unwrap());
        if let CodexEntry::AgentMessage {
            recipient, text, ..
        } = entry
        {
            assert_eq!(recipient, "/root/ada");
            assert_eq!(text, "Check the parser");
        } else {
            panic!("Expected AgentMessage variant");
        }
    }

    #[test]
    fn test_parse_assistant_message_keeps_only_output_text() {
        let json = r#"{"timestamp":"2026-03-16T09:02:00Z","type":"response_item","payload":{"type":"message","role":"assistant","id":"msg_1","phase":"final_answer","status":"completed","internal_chat_message_metadata_passthrough":{"turn_id":"019d0000-0000-7000-8000-000000000001","content_item_kinds":["unknown"]},"content":[{"type":"output_text","text":"Found two"},{"type":"output_text","text":" edge cases"}]}}"#;
        let entry = CodexEntry::from_raw(serde_json::from_str(json).unwrap());
        if let CodexEntry::AssistantMessage { text, .. } = entry {
            assert_eq!(text, "Found two edge cases");
        } else {
            panic!("Expected AssistantMessage variant");
        }
    }

    fn make_session_meta_entry(
        session_id: &str,
        cwd: &str,
        subagent_source: Option<&str>,
        agent_role: Option<&str>,
        agent_nickname: Option<&str>,
    ) -> CodexEntry {
        use chrono::TimeZone;

        CodexEntry::SessionMeta {
            timestamp: chrono::Utc.with_ymd_and_hms(2026, 4, 22, 9, 0, 0).unwrap(),
            session_id: session_id.to_string(),
            cwd: cwd.to_string(),
            model_provider: "openai".to_string(),
            source: None,
            subagent_source: subagent_source.map(str::to_string),
            agent_role: agent_role.map(str::to_string),
            agent_nickname: agent_nickname.map(str::to_string),
            parent_thread_id: None,
            agent_path: None,
            text: "subagent".to_string(),
        }
    }

    #[test]
    fn test_classify_codex_session_kind_interactive_when_only_suspicious_cwd_present() {
        let entries = vec![make_session_meta_entry(
            "interactive",
            "/Users/jinwoohan/.codex/worktrees/1234/rwd",
            None,
            None,
            None,
        )];

        assert_eq!(
            classify_codex_session(&entries),
            CodexSessionKind::Interactive
        );
    }

    #[test]
    fn test_classify_codex_session_exec_source_is_automated() {
        let meta = |source: &str| {
            let json = format!(
                r#"{{"timestamp":"2026-04-22T09:00:00Z","type":"session_meta","payload":{{"id":"s","cwd":"/p","model_provider":"openai","source":"{source}"}}}}"#
            );
            CodexEntry::from_raw(serde_json::from_str(&json).expect("meta"))
        };

        assert_eq!(
            classify_codex_session(&[meta("exec")]),
            CodexSessionKind::Automated
        );
        for interactive in ["cli", "vscode"] {
            assert_eq!(
                classify_codex_session(&[meta(interactive)]),
                CodexSessionKind::Interactive
            );
        }
    }

    #[test]
    fn test_classify_codex_session_kind_uses_subagent_source_only() {
        let entries = vec![make_session_meta_entry(
            "subagent-source",
            "/Users/jinwoohan/workspace/repos/personal/rwd",
            Some("memory_consolidation"),
            None,
            None,
        )];

        assert_eq!(classify_codex_session(&entries), CodexSessionKind::Subagent);
    }

    #[test]
    fn test_classify_codex_session_kind_uses_agent_role_only() {
        let entries = vec![make_session_meta_entry(
            "subagent-role",
            "/Users/jinwoohan/.codex/memories",
            None,
            Some("memory builder"),
            None,
        )];

        assert_eq!(classify_codex_session(&entries), CodexSessionKind::Subagent);
    }

    #[test]
    fn test_classify_codex_session_kind_uses_agent_nickname_only() {
        let entries = vec![make_session_meta_entry(
            "subagent-nickname",
            "/Users/jinwoohan/.codex/memories",
            None,
            None,
            Some("Morpheus"),
        )];

        assert_eq!(classify_codex_session(&entries), CodexSessionKind::Subagent);
    }

    #[test]
    fn test_parse_user_message_from_event_msg_keeps_only_message() {
        let json = r#"{"timestamp":"2026-03-16T09:01:00Z","type":"event_msg","payload":{"type":"user_message","message":"fix the bug","kind":"plain","images":["data:image/png;base64,AAAA"],"local_images":["/tmp/shot.png"],"text_elements":[]}}"#;
        let raw: CodexRawEntry = serde_json::from_str(json).unwrap();
        let entry = CodexEntry::from_raw(raw);

        if let CodexEntry::UserMessage { text, .. } = entry {
            assert_eq!(text, "fix the bug");
        } else {
            panic!("Expected UserMessage variant");
        }
    }

    #[test]
    fn test_parse_assistant_message_from_response_item() {
        let json = r#"{"timestamp":"2026-03-16T09:02:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Sure, I'll fix it."},{"type":"output_text","text":" Done."}]}}"#;
        let raw: CodexRawEntry = serde_json::from_str(json).unwrap();
        let entry = CodexEntry::from_raw(raw);

        if let CodexEntry::AssistantMessage { text, .. } = entry {
            assert!(text.contains("Sure, I'll fix it."));
            assert!(text.contains("Done."));
        } else {
            panic!("Expected AssistantMessage variant");
        }
    }

    #[test]
    fn test_parse_custom_tool_call_as_function_call() {
        let json = r#"{"timestamp":"2026-11-01T09:00:00Z","type":"response_item","payload":{"type":"custom_tool_call","id":"ctc_1","status":"completed","call_id":"call_1","name":"exec","input":"const r = await tools.exec_command({cmd:\"ls\"});"}}"#;
        let raw: CodexRawEntry = serde_json::from_str(json).expect("raw entry");

        let CodexEntry::FunctionCall { name, .. } = CodexEntry::from_raw(raw) else {
            panic!("custom_tool_call should parse as FunctionCall")
        };
        assert_eq!(name, "exec");
    }

    #[test]
    fn test_parse_function_call_from_response_item() {
        let json = r#"{"timestamp":"2026-03-16T09:03:00Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}"}}"#;
        let raw: CodexRawEntry = serde_json::from_str(json).unwrap();
        let entry = CodexEntry::from_raw(raw);

        if let CodexEntry::FunctionCall { name, .. } = entry {
            assert_eq!(name, "shell");
        } else {
            panic!("Expected FunctionCall variant");
        }
    }

    #[test]
    fn test_parse_unknown_entry_returns_other() {
        let json =
            r#"{"timestamp":"2026-03-16T09:04:00Z","type":"unknown_future_type","payload":{}}"#;
        let raw: CodexRawEntry = serde_json::from_str(json).unwrap();
        let entry = CodexEntry::from_raw(raw);
        assert!(matches!(entry, CodexEntry::Other { .. }));
    }

    #[test]
    fn test_discover_codex_sessions_dir_returns_path() {
        let result = discover_codex_sessions_dir();
        assert!(result.is_ok());
        let path = result.unwrap();
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some("sessions"));
    }

    #[test]
    fn test_discover_codex_session_roots_keeps_config_priority() {
        let base = std::env::temp_dir().join(format!(
            "rwd_test_codex_roots_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));
        let first = base.join("first");
        let second = base.join("second");
        std::fs::create_dir_all(&first).expect("first dir");
        std::fs::create_dir_all(&second).expect("second dir");

        let overrides = vec![
            first.to_string_lossy().to_string(),
            second.to_string_lossy().to_string(),
            first.to_string_lossy().to_string(),
        ];
        let roots = discover_codex_session_roots(Some(&overrides));
        assert!(roots.starts_with(&[first.clone(), second.clone()]));

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn test_list_session_files_for_date_with_temp_dir() {
        let base = std::env::temp_dir().join(format!(
            "rwd_test_codex_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let date_dir = base.join("2026").join("03").join("16");
        std::fs::create_dir_all(&date_dir).unwrap();

        let f1 = date_dir.join("session1.jsonl");
        let f2 = date_dir.join("session2.jsonl");
        let f3 = date_dir.join("not_a_session.txt");
        std::fs::File::create(&f1).unwrap();
        std::fs::File::create(&f2).unwrap();
        std::fs::File::create(&f3).unwrap();

        let date = NaiveDate::from_ymd_opt(2026, 3, 16).unwrap();
        let files = list_session_files_for_date(&base, date).unwrap();

        assert_eq!(files.len(), 2);
        assert!(
            files
                .iter()
                .all(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        );

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn test_parse_codex_jsonl_file_with_mixed_entries() {
        let base = std::env::temp_dir().join(format!(
            "rwd_test_codex_parse_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        let file_path = base.join("test.jsonl");
        let mut file = std::fs::File::create(&file_path).unwrap();

        writeln!(file, r#"{{"timestamp":"2026-03-16T09:00:00Z","type":"session_meta","payload":{{"id":"s1","cwd":"/p","model_provider":"openai"}}}}"#).unwrap();
        writeln!(file, r#"{{"timestamp":"2026-03-16T09:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"hello"}}}}"#).unwrap();
        writeln!(file, r#"{{"timestamp":"2026-03-16T09:02:00Z","type":"response_item","payload":{{"type":"function_call","name":"shell","arguments":"{{}}"}}}}"#).unwrap();
        writeln!(file, "not valid json").unwrap();

        let entries = parse_codex_jsonl_file(&file_path).unwrap();

        assert_eq!(entries.len(), 3);
        assert!(matches!(entries[0], CodexEntry::SessionMeta { .. }));
        assert!(matches!(entries[1], CodexEntry::UserMessage { .. }));
        assert!(matches!(entries[2], CodexEntry::FunctionCall { .. }));

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn test_dedupe_entries_removes_exact_duplicates() {
        use chrono::TimeZone;
        let ts = chrono::Utc.with_ymd_and_hms(2026, 3, 16, 12, 0, 0).unwrap();
        let entries = vec![
            CodexEntry::SessionMeta {
                timestamp: ts,
                session_id: "s1".to_string(),
                cwd: "/p".to_string(),
                model_provider: "openai".to_string(),
                source: None,
                subagent_source: None,
                agent_role: None,
                agent_nickname: None,
                parent_thread_id: None,
                agent_path: None,
                text: "s1\n/p\nopenai".to_string(),
            },
            CodexEntry::UserMessage {
                source_location: None,
                timestamp: ts,
                text: "hello".to_string(),
            },
            CodexEntry::UserMessage {
                source_location: None,
                timestamp: ts,
                text: "hello".to_string(),
            },
        ];

        let deduped = dedupe_entries(entries);
        assert_eq!(deduped.len(), 2);
    }

    #[test]
    fn test_summarize_codex_entries_counts_correctly() {
        let raws = [
            r#"{"timestamp":"2026-03-16T09:00:00Z","type":"session_meta","payload":{"id":"sess-xyz","cwd":"/project","model_provider":"openai"}}"#,
            r#"{"timestamp":"2026-03-16T09:01:00Z","type":"event_msg","payload":{"type":"user_message","message":"msg1"}}"#,
            r#"{"timestamp":"2026-03-16T09:02:00Z","type":"event_msg","payload":{"type":"user_message","message":"msg2"}}"#,
            r#"{"timestamp":"2026-03-16T09:03:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}"#,
            r#"{"timestamp":"2026-03-16T09:04:00Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}"}}"#,
            r#"{"timestamp":"2026-03-16T09:05:00Z","type":"response_item","payload":{"type":"function_call","name":"write_file","arguments":"{}"}}"#,
        ];

        let entries: Vec<CodexEntry> = raws
            .iter()
            .map(|s| CodexEntry::from_raw(serde_json::from_str::<CodexRawEntry>(s).unwrap()))
            .collect();

        let summary = summarize_codex_entries(&entries);

        assert_eq!(summary.session_id, "sess-xyz");
        assert_eq!(summary.cwd, "/project");
        assert_eq!(summary.model_provider, "openai");
        assert_eq!(summary.user_count, 2);
        assert_eq!(summary.assistant_count, 1);
        assert_eq!(summary.function_call_count, 2);
    }

    #[test]
    fn test_work_summary_object_stringify() {
        let json = r#"{"sessions":[{"session_id":"s1","work_summary":{"main":"요약","detail":"상세"},"decisions":[],"curiosities":[],"corrections":[]}]}"#;
        let parsed: serde_json::Value = serde_json::from_str(json).unwrap();
        let ws = &parsed["sessions"][0]["work_summary"];
        assert!(ws.is_object());
    }

    #[test]
    fn test_filter_entries_by_local_date_keeps_today_only() {
        use chrono::TimeZone;
        let yesterday_ts = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();
        let today_ts = chrono::Utc.with_ymd_and_hms(2026, 3, 16, 12, 0, 0).unwrap();
        let today_local = today_ts.with_timezone(&chrono::Local).date_naive();

        let entries = vec![
            CodexEntry::SessionMeta {
                timestamp: yesterday_ts,
                session_id: "s1".to_string(),
                cwd: "/p".to_string(),
                model_provider: "openai".to_string(),
                source: None,
                subagent_source: None,
                agent_role: None,
                agent_nickname: None,
                parent_thread_id: None,
                agent_path: None,
                text: "s1\n/p\nopenai".to_string(),
            },
            CodexEntry::UserMessage {
                source_location: None,
                timestamp: yesterday_ts,
                text: "old msg".to_string(),
            },
            CodexEntry::AssistantMessage {
                source_location: None,
                timestamp: yesterday_ts,
                text: "old reply".to_string(),
            },
            CodexEntry::UserMessage {
                source_location: None,
                timestamp: today_ts,
                text: "new msg".to_string(),
            },
            CodexEntry::AssistantMessage {
                source_location: None,
                timestamp: today_ts,
                text: "new reply".to_string(),
            },
        ];

        let filtered = filter_entries_by_local_date(entries, today_local);

        assert_eq!(filtered.len(), 3);
        assert!(matches!(filtered[0], CodexEntry::SessionMeta { .. }));
        assert!(matches!(filtered[1], CodexEntry::UserMessage { .. }));
        if let CodexEntry::UserMessage { text, .. } = &filtered[1] {
            assert_eq!(text, "new msg");
        }
        assert!(matches!(filtered[2], CodexEntry::AssistantMessage { .. }));
    }

    #[test]
    fn test_filter_entries_by_local_date_no_today_entries() {
        use chrono::TimeZone;
        let yesterday_ts = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();
        let today_ts = chrono::Utc.with_ymd_and_hms(2026, 3, 16, 12, 0, 0).unwrap();
        let today_local = today_ts.with_timezone(&chrono::Local).date_naive();

        let entries = vec![
            CodexEntry::SessionMeta {
                timestamp: yesterday_ts,
                session_id: "s1".to_string(),
                cwd: "/p".to_string(),
                model_provider: "openai".to_string(),
                source: None,
                subagent_source: None,
                agent_role: None,
                agent_nickname: None,
                parent_thread_id: None,
                agent_path: None,
                text: "s1\n/p\nopenai".to_string(),
            },
            CodexEntry::UserMessage {
                source_location: None,
                timestamp: yesterday_ts,
                text: "old msg".to_string(),
            },
        ];

        let filtered = filter_entries_by_local_date(entries, today_local);

        assert_eq!(filtered.len(), 1);
        assert!(matches!(filtered[0], CodexEntry::SessionMeta { .. }));
    }

    #[test]
    fn test_filter_entries_by_local_date_same_day_keeps_all() {
        use chrono::TimeZone;
        let today_ts = chrono::Utc.with_ymd_and_hms(2026, 3, 16, 12, 0, 0).unwrap();
        let today_local = today_ts.with_timezone(&chrono::Local).date_naive();

        let entries = vec![
            CodexEntry::SessionMeta {
                timestamp: today_ts,
                session_id: "s1".to_string(),
                cwd: "/p".to_string(),
                model_provider: "openai".to_string(),
                source: None,
                subagent_source: None,
                agent_role: None,
                agent_nickname: None,
                parent_thread_id: None,
                agent_path: None,
                text: "s1\n/p\nopenai".to_string(),
            },
            CodexEntry::UserMessage {
                source_location: None,
                timestamp: today_ts,
                text: "msg".to_string(),
            },
            CodexEntry::AssistantMessage {
                source_location: None,
                timestamp: today_ts,
                text: "reply".to_string(),
            },
            CodexEntry::FunctionCall {
                timestamp: today_ts,
                name: "shell".to_string(),
                text: "shell".to_string(),
            },
        ];

        let filtered = filter_entries_by_local_date(entries, today_local);
        assert_eq!(filtered.len(), 4);
    }

    #[test]
    fn test_filter_entries_by_local_date_respects_half_open_window_boundaries() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 4, 11).expect("valid date");
        let window = crate::parser::local_date_to_utc_window(date).expect("utc window");

        let entries = vec![
            CodexEntry::SessionMeta {
                timestamp: window.start_utc,
                session_id: "s1".to_string(),
                cwd: "/p".to_string(),
                model_provider: "openai".to_string(),
                source: None,
                subagent_source: None,
                agent_role: None,
                agent_nickname: None,
                parent_thread_id: None,
                agent_path: None,
                text: "s1\n/p\nopenai".to_string(),
            },
            CodexEntry::UserMessage {
                source_location: None,
                timestamp: window.start_utc - chrono::Duration::nanoseconds(1),
                text: "before_start".to_string(),
            },
            CodexEntry::UserMessage {
                source_location: None,
                timestamp: window.start_utc,
                text: "at_start".to_string(),
            },
            CodexEntry::AssistantMessage {
                source_location: None,
                timestamp: window.end_utc - chrono::Duration::nanoseconds(1),
                text: "before_end".to_string(),
            },
            CodexEntry::AssistantMessage {
                source_location: None,
                timestamp: window.end_utc,
                text: "at_end".to_string(),
            },
        ];

        let filtered = filter_entries_by_local_date(entries, date);
        assert!(matches!(filtered[0], CodexEntry::SessionMeta { .. }));

        let kept_texts: Vec<&str> = filtered
            .iter()
            .filter_map(|entry| match entry {
                CodexEntry::UserMessage { text, .. }
                | CodexEntry::AssistantMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(kept_texts, vec!["at_start", "before_end"]);
    }
    #[test]
    fn test_parse_user_message_from_response_item_input_text() {
        let raw = serde_json::from_str::<CodexRawEntry>(r#"{"timestamp":"2026-10-20T09:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"최근 대화로 일지를 만들어줘"}]}}"#).expect("raw entry");
        let entry = CodexEntry::from_raw(raw);
        assert!(
            matches!(entry, CodexEntry::UserMessage { text, .. } if text == "최근 대화로 일지를 만들어줘")
        );
    }

    #[test]
    fn test_parse_response_item_user_skips_injected_context_blocks() {
        let raw = serde_json::from_str::<CodexRawEntry>(r##"{"timestamp":"2026-10-20T09:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions\n<INSTRUCTIONS>rules</INSTRUCTIONS>"},{"type":"input_text","text":"<environment_context>context</environment_context>"},{"type":"input_text","text":"<external_codex_apps_open_page>{\"page_id\":null}</external_codex_apps_open_page>"},{"type":"input_text","text":"실제 질문"}]}}"##).expect("raw entry");
        assert!(
            matches!(CodexEntry::from_raw(raw), CodexEntry::UserMessage { text, .. } if text == "실제 질문")
        );
    }

    #[test]
    fn test_parse_codex_jsonl_file_dedupes_legacy_echo_keeps_later_user_turns() {
        let path = std::env::temp_dir().join(format!(
            "rwd-user-format-{}.jsonl",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let lines = [
            r#"{"timestamp":"2026-10-20T09:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"계속해줘"}]}}"#,
            r#"{"timestamp":"2026-10-20T09:00:00.100Z","type":"event_msg","payload":{"type":"user_message","message":"계속해줘"}}"#,
            r#"{"timestamp":"2026-10-20T09:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"계속해줘"}]}}"#,
            r#"{"timestamp":"2026-10-20T09:01:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"계속해줘"}]}}"#,
            r#"{"timestamp":"2026-10-20T09:02:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"다음 작업"}]}}"#,
        ];
        std::fs::write(&path, lines.join("\n")).expect("fixture");
        let entries = parse_codex_jsonl_file(&path).expect("parsed");
        std::fs::remove_file(path).expect("cleanup");
        let summary = summarize_codex_entries(&entries);
        assert_eq!(summary.user_count, 4);
        assert!(entries.iter().any(
            |entry| matches!(entry, CodexEntry::UserMessage { text, .. } if text == "다음 작업")
        ));
    }

    #[test]
    fn test_discover_codex_session_roots_expands_tilde_in_config_roots() {
        let base = std::env::temp_dir().join(format!("rwd_tilde_codex_{}", std::process::id()));
        let custom = base.join("custom-codex");
        std::fs::create_dir_all(&custom).expect("create custom root");
        let roots = discover_codex_session_roots_with_home(
            Some(&["~/custom-codex".to_string()]),
            Some(&base),
            None,
        );
        std::fs::remove_dir_all(&base).ok();
        assert_eq!(roots, vec![custom]);
    }
}

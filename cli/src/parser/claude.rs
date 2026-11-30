// Claude Code session log (.jsonl) parser.
//
// Each line in a JSONL file is an independent JSON object, differentiated by the "type" field.
// Uses serde for automatic JSON-to-struct deserialization.

#![allow(dead_code)]

use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use super::{ModelUsage, TokenCounts, roots};

// === Data type definitions ===

/// Each line in a JSONL file, dispatched by the "type" field.
/// rename_all = "kebab-case" maps PascalCase variants to kebab-case
/// (e.g., FileHistorySnapshot -> "file-history-snapshot").
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum LogEntry {
    User(UserEntry),
    Assistant(AssistantEntry),
    Progress(ProgressEntry),
    System(SystemEntry),
    #[serde(rename = "file-history-snapshot")]
    FileHistorySnapshot(FileHistorySnapshotEntry),
    // Catch-all for unknown log types to prevent parse failures on new entry types.
    #[serde(untagged)]
    Other(serde_json::Value),
}

/// User message entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserEntry {
    #[serde(skip)]
    pub source_location: Option<super::SourceLocation>,
    pub timestamp: DateTime<Utc>,
    pub session_id: String,
    pub uuid: String,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub message: Option<serde_json::Value>,
    /// Marks Task-tool subagent turns. When true, the entry belongs to a
    /// nested agent invocation rather than the parent interactive session.
    #[serde(default)]
    pub is_sidechain: bool,
    /// Context Claude Code injects as a user turn (skill bodies, command
    /// caveats); not typed by the user.
    #[serde(default)]
    pub is_meta: bool,
    /// Summary Claude Code writes when it compacts a conversation.
    #[serde(default)]
    pub is_compact_summary: bool,
    /// Structured result of the tool this entry answers. Only the fields a
    /// Task/Agent subagent run carries are kept (see `subagent_tool_result`).
    #[serde(default)]
    pub tool_use_result: Option<ToolUseResult>,
}

/// `toolUseResult` on a user entry. Other tools store plain strings or
/// unrelated objects here; those land in `Other` and are dropped.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ToolUseResult {
    Fields(ToolUseResultFields),
    Other(serde::de::IgnoredAny),
}

/// The `toolUseResult` fields a subagent run records. Verified: all 24
/// parent-side subagent results carry `agentId` and `prompt`; the 18 sync
/// runs also carry `agentType` and `content` text blocks.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolUseResultFields {
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub content: Option<serde_json::Value>,
}

/// Parent-side view of one subagent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentToolResult {
    pub agent_id: String,
    pub agent_type: Option<String>,
    /// Task the parent sent.
    pub prompt: String,
    /// Final answer text; empty for async launches.
    pub content: String,
}

/// Returns the subagent run this user entry reports, if any.
pub fn subagent_tool_result(entry: &UserEntry) -> Option<SubagentToolResult> {
    let Some(ToolUseResult::Fields(fields)) = &entry.tool_use_result else {
        return None;
    };
    let agent_id = fields.agent_id.as_deref()?.trim();
    if agent_id.is_empty() {
        return None;
    }
    let content = match &fields.content {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    Some(SubagentToolResult {
        agent_id: agent_id.to_string(),
        agent_type: fields
            .agent_type
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        prompt: fields.prompt.clone().unwrap_or_default(),
        content,
    })
}

/// Assistant (AI) response entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantEntry {
    #[serde(skip)]
    pub source_location: Option<super::SourceLocation>,
    pub timestamp: DateTime<Utc>,
    pub session_id: String,
    pub uuid: String,
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    pub request_id: Option<String>,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub message: Option<AssistantMessage>,
    #[serde(default)]
    pub is_sidechain: bool,
}

/// Detailed structure of an assistant message.
#[derive(Debug, Clone, Deserialize)]
pub struct AssistantMessage {
    #[serde(default, deserialize_with = "super::deserialize_optional_field")]
    pub id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

/// Block types that can appear in an assistant message's content array.
/// Dispatched by the "type" field; rename_all = "snake_case" maps PascalCase to snake_case
/// (e.g., ToolUse -> "tool_use").
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Thinking {
        #[serde(default)]
        thinking: Option<String>,
    },
    Text {
        #[serde(default)]
        text: Option<String>,
    },
    ToolUse {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        input: Option<serde_json::Value>,
    },
    ToolResult {
        #[serde(default)]
        content: Option<serde_json::Value>,
    },
    // Catches unknown block types so parsing doesn't fail on new additions.
    #[serde(other)]
    Unknown,
}

/// API token usage.
/// Total input tokens = input_tokens + cache_creation_input_tokens + cache_read_input_tokens.
#[derive(Debug, Clone, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    /// Input tokens newly stored in the cache.
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    /// Input tokens read from the cache.
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

impl AssistantEntry {
    fn recorded_usage(&self) -> Option<(&str, Option<&str>, TokenCounts)> {
        let message = self.message.as_ref()?;
        let usage = message.usage.as_ref()?;
        let input = usage
            .input_tokens?
            .saturating_add(usage.cache_creation_input_tokens)
            .saturating_add(usage.cache_read_input_tokens);
        let output = usage.output_tokens?;
        let model = message
            .model
            .as_deref()
            .filter(|name| !name.trim().is_empty());
        // Claude Code logs status messages as zero-token synthetic responses.
        if model == Some("<synthetic>") && input == 0 && output == 0 {
            return None;
        }
        let id = [message.id.as_deref(), self.request_id.as_deref()]
            .into_iter()
            .flatten()
            .find(|id| !id.is_empty())
            .unwrap_or(&self.uuid);
        Some((
            id,
            model.filter(|name| *name != "<synthetic>"),
            TokenCounts::new(input, output),
        ))
    }
}

/// Progress entry (agent task progress, etc.).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEntry {
    pub timestamp: DateTime<Utc>,
    pub session_id: String,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub is_sidechain: bool,
}

/// System entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemEntry {
    pub timestamp: DateTime<Utc>,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// File history snapshot entry (no detailed analysis needed).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHistorySnapshotEntry {
    #[serde(default)]
    pub message_id: Option<String>,
}

/// Summary information for a session log.
#[derive(Debug)]
pub struct SessionSummary {
    pub session_id: String,
    pub user_count: usize,
    pub assistant_count: usize,
    pub tool_use_count: usize,
    pub model_usage: ModelUsage,
}

// === File discovery functions ===

/// Returns all existing Claude project roots in priority order.
/// Priority: config overrides -> native home -> WSL Windows homes.
pub fn discover_claude_log_roots(config_roots: Option<&[String]>) -> Vec<PathBuf> {
    let home = dirs::home_dir();
    discover_claude_log_roots_with_home(config_roots, home.as_deref())
}

fn discover_claude_log_roots_with_home(
    config_roots: Option<&[String]>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(roots) = config_roots {
        candidates.extend(
            roots
                .iter()
                .map(|r| crate::config::expand_tilde_with_home(r, home)),
        );
    }

    if let Some(home) = home {
        candidates.push(home.join(".claude").join("projects"));
    }

    if cfg!(target_os = "linux") && roots::is_wsl_environment() {
        for win_home in roots::wsl_windows_home_candidates() {
            candidates.push(win_home.join(".claude").join("projects"));
        }
    }

    roots::dedupe_existing_paths(candidates)
}

/// Backward-compatible single-root API.
pub fn discover_log_dir() -> Result<PathBuf, super::ParseError> {
    discover_claude_log_roots(None)
        .into_iter()
        .next()
        .ok_or("Claude projects directory not found".into())
}

/// Returns all project directories under one Claude root.
pub fn list_project_dirs_in_root(base: &Path) -> Result<Vec<PathBuf>, super::ParseError> {
    let mut dirs = Vec::new();

    for entry in std::fs::read_dir(base)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }

    Ok(dirs)
}

/// Returns all .jsonl files in the given project directory.
pub fn list_session_files(project_dir: &Path) -> Result<Vec<PathBuf>, super::ParseError> {
    let mut files = Vec::new();

    for entry in std::fs::read_dir(project_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && let Some(ext) = path.extension()
            && ext == "jsonl"
        {
            files.push(path);
        }
    }

    Ok(files)
}

/// Subagent record file name prefix: `agent-<agentId>.jsonl`.
pub const SUBAGENT_FILE_PREFIX: &str = "agent-";
/// Folder under `subagents/` that holds workflow-spawned records.
/// Verified: 39 of 63 record files sit in `subagents/workflows/<id>/`.
const SUBAGENT_WORKFLOWS_DIR: &str = "workflows";
/// `subagents/` is at most two levels deep (`workflows/<id>/`); the limit also
/// stops symlink loops.
const SUBAGENT_DIR_MAX_DEPTH: usize = 3;

/// Lists `agent-*.jsonl` record files under a session's `subagents/` folder,
/// sorted by path. The flag is true for files under `subagents/workflows/`.
/// A missing or unreadable folder yields an empty list.
pub fn list_subagent_files(subagents_dir: &Path) -> Vec<(PathBuf, bool)> {
    let mut files = Vec::new();
    collect_subagent_files(subagents_dir, false, 0, &mut files);
    files.sort();
    files
}

fn collect_subagent_files(
    dir: &Path,
    in_workflows: bool,
    depth: usize,
    out: &mut Vec<(PathBuf, bool)>,
) {
    if depth >= SUBAGENT_DIR_MAX_DEPTH {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let workflows =
                in_workflows || (depth == 0 && entry.file_name() == SUBAGENT_WORKFLOWS_DIR);
            collect_subagent_files(&path, workflows, depth + 1, out);
        } else if path.extension().is_some_and(|ext| ext == "jsonl")
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(SUBAGENT_FILE_PREFIX))
        {
            out.push((path, in_workflows));
        }
    }
}

// === JSONL parsing functions ===

/// Reads a JSONL file and returns a vector of LogEntries.
/// Lines that fail to parse are skipped with a warning on stderr.
pub fn parse_jsonl_file(path: &Path) -> Result<Vec<LogEntry>, super::ParseError> {
    let file = std::fs::File::open(path)?;
    let reader = std::io::BufReader::new(file);
    let mut entries = Vec::new();

    for (line_num, line_result) in reader.lines().enumerate() {
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }

        match serde_json::from_str::<LogEntry>(&line) {
            Ok(mut entry) => {
                let location = Some(super::SourceLocation::new(path, line_num + 1));
                match &mut entry {
                    LogEntry::User(e) => e.source_location = location,
                    LogEntry::Assistant(e) => e.source_location = location,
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

    Ok(entries)
}

// === Filtering and summary functions ===

/// Extracts the timestamp from a LogEntry, if available.
pub fn entry_timestamp(entry: &LogEntry) -> Option<DateTime<Utc>> {
    match entry {
        LogEntry::User(e) => Some(e.timestamp),
        LogEntry::Assistant(e) => Some(e.timestamp),
        LogEntry::Progress(e) => Some(e.timestamp),
        LogEntry::System(e) => Some(e.timestamp),
        LogEntry::FileHistorySnapshot(_) | LogEntry::Other(_) => None,
    }
}

/// Filters entries to only those matching the given date (in local timezone).
pub fn filter_entries_by_date(entries: Vec<LogEntry>, date: NaiveDate) -> Vec<LogEntry> {
    let window = super::local_date_to_utc_window(date).ok();

    entries
        .into_iter()
        .filter(|entry| match entry_timestamp(entry) {
            Some(ts) => {
                if let Some(window) = window {
                    window.contains(ts)
                } else {
                    // Fallback if local midnight resolution fails unexpectedly.
                    ts.with_timezone(&chrono::Local).date_naive() == date
                }
            }
            None => false,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ClaudeEntryFingerprint {
    User {
        session_id: String,
        uuid: String,
    },
    Assistant {
        session_id: String,
        uuid: String,
    },
    Progress {
        session_id: String,
        timestamp_millis: i64,
    },
    System {
        session_id: String,
        timestamp_millis: i64,
    },
    FileHistorySnapshot {
        message_id: String,
    },
    Other {
        value: String,
    },
}

fn entry_fingerprint(entry: &LogEntry) -> ClaudeEntryFingerprint {
    match entry {
        LogEntry::User(e) => ClaudeEntryFingerprint::User {
            session_id: e.session_id.clone(),
            uuid: e.uuid.clone(),
        },
        LogEntry::Assistant(e) => ClaudeEntryFingerprint::Assistant {
            session_id: e.session_id.clone(),
            uuid: e.uuid.clone(),
        },
        LogEntry::Progress(e) => ClaudeEntryFingerprint::Progress {
            session_id: e.session_id.clone(),
            timestamp_millis: e.timestamp.timestamp_millis(),
        },
        LogEntry::System(e) => ClaudeEntryFingerprint::System {
            session_id: e.session_id.clone().unwrap_or_default(),
            timestamp_millis: e.timestamp.timestamp_millis(),
        },
        LogEntry::FileHistorySnapshot(e) => ClaudeEntryFingerprint::FileHistorySnapshot {
            message_id: e.message_id.clone().unwrap_or_default(),
        },
        LogEntry::Other(v) => ClaudeEntryFingerprint::Other {
            value: v.to_string(),
        },
    }
}

/// Dedupe Claude entries by stable per-entry fingerprints.
pub fn dedupe_entries(entries: Vec<LogEntry>) -> Vec<LogEntry> {
    let mut seen: HashSet<ClaudeEntryFingerprint> = HashSet::new();
    let mut deduped = Vec::new();

    for entry in entries {
        let fingerprint = entry_fingerprint(&entry);
        if seen.insert(fingerprint) {
            deduped.push(entry);
        }
    }

    deduped
}

/// Session counts separated by interaction type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionClassCounts {
    pub interactive: usize,
    pub automated: usize,
}

/// Result of applying Claude automation session filtering.
#[derive(Debug, Clone)]
pub struct SessionFilterResult {
    pub entries: Vec<LogEntry>,
    pub counts: SessionClassCounts,
}

const AUTOMATED_ENTRYPOINTS: &[&str] = &["sdk-cli"];
const AUTOMATION_PROMPT_HINTS: &[&str] = &["run exactly one bash command"];
const AUTOMATION_CWD_HINTS: &[&str] = &["/.claude/hooks", "/.claude/hook"];

fn has_automation_hint(text: &str, hints: &[&str]) -> bool {
    let lower = text.to_ascii_lowercase();
    hints.iter().any(|hint| lower.contains(hint))
}

/// Checks only the prompt the user sent: a string `content` or its top-level
/// `text` blocks. Tool results, injected context, and compaction summaries are
/// skipped, so a session that merely reads or discusses the hint phrase is not
/// mistaken for an automated one.
fn user_prompt_has_automation_hint(entry: &UserEntry) -> bool {
    if entry.is_meta || entry.is_compact_summary {
        return false;
    }
    let Some(content) = entry.message.as_ref().and_then(|m| m.get("content")) else {
        return false;
    };
    if let Some(text) = content.as_str() {
        return has_automation_hint(text, AUTOMATION_PROMPT_HINTS);
    }
    content.as_array().is_some_and(|blocks| {
        blocks.iter().any(|block| {
            block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                && block
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|text| has_automation_hint(text, AUTOMATION_PROMPT_HINTS))
        })
    })
}

fn is_automated_entry(entry: &LogEntry) -> bool {
    match entry {
        LogEntry::User(e) => {
            e.entrypoint
                .as_deref()
                .is_some_and(|v| AUTOMATED_ENTRYPOINTS.contains(&v))
                || e.cwd
                    .as_deref()
                    .is_some_and(|cwd| has_automation_hint(cwd, AUTOMATION_CWD_HINTS))
                || user_prompt_has_automation_hint(e)
        }
        LogEntry::Assistant(e) => {
            e.entrypoint
                .as_deref()
                .is_some_and(|v| AUTOMATED_ENTRYPOINTS.contains(&v))
                || e.cwd
                    .as_deref()
                    .is_some_and(|cwd| has_automation_hint(cwd, AUTOMATION_CWD_HINTS))
        }
        LogEntry::Progress(e) => {
            e.entrypoint
                .as_deref()
                .is_some_and(|v| AUTOMATED_ENTRYPOINTS.contains(&v))
                || e.cwd
                    .as_deref()
                    .is_some_and(|cwd| has_automation_hint(cwd, AUTOMATION_CWD_HINTS))
        }
        LogEntry::System(_) | LogEntry::FileHistorySnapshot(_) | LogEntry::Other(_) => false,
    }
}

fn entry_session_id(entry: &LogEntry) -> Option<&str> {
    match entry {
        LogEntry::User(e) => Some(&e.session_id),
        LogEntry::Assistant(e) => Some(&e.session_id),
        LogEntry::Progress(e) => Some(&e.session_id),
        LogEntry::System(e) => e.session_id.as_deref(),
        LogEntry::FileHistorySnapshot(_) | LogEntry::Other(_) => None,
    }
}

/// Returns true when the entry came from a Task-tool subagent turn.
///
/// Sidechain entries share the parent's `session_id` but represent work done
/// by a nested agent. We exclude them so subagent activity does not double up
/// the session count or inflate the parent's token totals.
fn entry_is_sidechain(entry: &LogEntry) -> bool {
    match entry {
        LogEntry::User(e) => e.is_sidechain,
        LogEntry::Assistant(e) => e.is_sidechain,
        LogEntry::Progress(e) => e.is_sidechain,
        LogEntry::System(_) | LogEntry::FileHistorySnapshot(_) | LogEntry::Other(_) => false,
    }
}

/// Filters automated Claude sessions from entries unless explicitly included.
///
/// Subagent (sidechain) entries are always dropped before counting, so a
/// session that consists entirely of Task-tool turns disappears from the
/// totals rather than appearing as an extra parent session.
pub fn filter_automated_sessions(
    entries: Vec<LogEntry>,
    include_automated: bool,
) -> SessionFilterResult {
    let entries: Vec<LogEntry> = entries
        .into_iter()
        .filter(|entry| !entry_is_sidechain(entry))
        .collect();

    let automated_session_ids: HashSet<String> = entries
        .iter()
        .filter(|entry| is_automated_entry(entry))
        .filter_map(entry_session_id)
        .map(ToString::to_string)
        .collect();

    let all_session_ids: HashSet<String> = entries
        .iter()
        .filter_map(entry_session_id)
        .map(ToString::to_string)
        .collect();

    let counts = SessionClassCounts {
        interactive: all_session_ids
            .len()
            .saturating_sub(automated_session_ids.len()),
        automated: automated_session_ids.len(),
    };

    let filtered_entries = if include_automated || automated_session_ids.is_empty() {
        entries
    } else {
        entries
            .into_iter()
            .filter(|entry| {
                entry_session_id(entry)
                    .map(|session_id| !automated_session_ids.contains(session_id))
                    .unwrap_or(true)
            })
            .collect()
    };

    SessionFilterResult {
        entries: filtered_entries,
        counts,
    }
}

/// Groups target-day entries by session, counting each model response once.
pub fn summarize_entries<'a>(
    entries: &'a [LogEntry],
    prior_entries: impl Iterator<Item = &'a LogEntry>,
) -> Vec<SessionSummary> {
    let mut sessions: HashMap<String, SessionSummary> = HashMap::new();
    // A response split across midnight belongs to the day it was first recorded.
    let prior_responses: HashSet<_> = prior_entries
        .filter_map(|entry| match entry {
            LogEntry::Assistant(assistant) => {
                let (id, _, _) = assistant.recorded_usage()?;
                (!id.is_empty()).then_some((assistant.session_id.as_str(), id))
            }
            _ => None,
        })
        .collect();
    let mut responses = HashMap::<_, (Option<&str>, TokenCounts)>::new();

    for entry in entries {
        let session_id = match entry {
            LogEntry::User(e) => &e.session_id,
            LogEntry::Assistant(e) => &e.session_id,
            LogEntry::Progress(e) => &e.session_id,
            LogEntry::System(_) | LogEntry::FileHistorySnapshot(_) | LogEntry::Other(_) => continue,
        };

        let summary = sessions
            .entry(session_id.clone())
            .or_insert_with(|| SessionSummary {
                session_id: session_id.clone(),
                user_count: 0,
                assistant_count: 0,
                tool_use_count: 0,
                model_usage: ModelUsage::default(),
            });

        match entry {
            LogEntry::User(_) => summary.user_count += 1,
            LogEntry::Assistant(e) => {
                summary.assistant_count += 1;
                if let Some(msg) = &e.message {
                    for block in &msg.content {
                        if matches!(block, ContentBlock::ToolUse { .. }) {
                            summary.tool_use_count += 1;
                        }
                    }
                }
                if let Some((id, model, tokens)) = e.recorded_usage() {
                    let key = (e.session_id.as_str(), id);
                    if id.is_empty() {
                        summary.model_usage.record(model, tokens);
                    } else if !prior_responses.contains(&key) {
                        responses
                            .entry(key)
                            .and_modify(|(known_model, total)| {
                                // Streamed blocks may repeat cumulative usage from the same response.
                                *known_model = known_model.or(model);
                                total.input = total.input.max(tokens.input);
                                total.output = total.output.max(tokens.output);
                            })
                            .or_insert((model, tokens));
                    }
                }
            }
            LogEntry::Progress(_) => {}
            _ => {}
        }
    }

    for ((session_id, _), (model, tokens)) in responses {
        if let Some(session) = sessions.get_mut(session_id) {
            session.model_usage.record(model, tokens);
        }
    }
    sessions.into_values().collect()
}

// === Unit tests ===

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_source_location_counts_blank_and_invalid_lines() {
        let path =
            std::env::temp_dir().join(format!("rwd-claude-location-{}.jsonl", std::process::id()));
        std::fs::write(&path, "\ninvalid\n{\"type\":\"user\",\"timestamp\":\"2026-10-31T00:00:00Z\",\"sessionId\":\"s1\",\"uuid\":\"u1\",\"message\":{\"content\":\"Use a simple function\"}}\n").unwrap();
        let entries = parse_jsonl_file(&path).unwrap();
        let LogEntry::User(user) = &entries[0] else {
            panic!("user entry")
        };
        let location = user.source_location.as_ref().unwrap();
        assert_eq!(location.path, path);
        assert_eq!(location.line, 3);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_parse_user_entry_returns_user_variant() {
        let json = r#"{"type":"user","sessionId":"abc-12345","timestamp":"2026-03-11T13:06:07.215Z","uuid":"def-456","message":{"role":"user","content":"hello"}}"#;
        let entry: LogEntry = serde_json::from_str(json).unwrap();
        assert!(matches!(entry, LogEntry::User(_)));
    }

    #[test]
    fn test_parse_assistant_entry_with_text_content() {
        let json = r#"{"type":"assistant","sessionId":"abc-12345","timestamp":"2026-03-11T13:06:11.990Z","uuid":"ghi-789","message":{"model":"claude-opus-4-6","role":"assistant","content":[{"type":"text","text":"Hello world"}],"usage":{"input_tokens":100,"output_tokens":50}}}"#;
        let entry: LogEntry = serde_json::from_str(json).unwrap();
        if let LogEntry::Assistant(a) = entry {
            let msg = a.message.unwrap();
            assert_eq!(msg.content.len(), 1);
            assert!(matches!(msg.content[0], ContentBlock::Text { .. }));
            let usage = msg.usage.unwrap();
            assert_eq!(usage.input_tokens, Some(100));
            assert_eq!(usage.output_tokens, Some(50));
        } else {
            panic!("Expected Assistant entry");
        }
    }

    #[test]
    fn test_parse_assistant_entry_with_tool_use() {
        let json = r#"{"type":"assistant","sessionId":"abc-12345","timestamp":"2026-03-11T13:06:11.990Z","uuid":"ghi-789","message":{"role":"assistant","content":[{"type":"tool_use","name":"Read","id":"toolu_123","input":{"file_path":"test.rs"}}]}}"#;
        let entry: LogEntry = serde_json::from_str(json).unwrap();
        if let LogEntry::Assistant(a) = entry {
            let msg = a.message.unwrap();
            assert!(
                matches!(&msg.content[0], ContentBlock::ToolUse { name, .. } if name.as_deref() == Some("Read"))
            );
        } else {
            panic!("Expected Assistant entry");
        }
    }

    #[test]
    fn test_parse_progress_entry_returns_progress_variant() {
        let json = r#"{"type":"progress","sessionId":"abc-12345","timestamp":"2026-03-11T13:06:12.895Z","uuid":"jkl-012","data":{"type":"hook_progress"}}"#;
        let entry: LogEntry = serde_json::from_str(json).unwrap();
        assert!(matches!(entry, LogEntry::Progress(_)));
    }

    #[test]
    fn test_parse_file_history_snapshot() {
        let json = r#"{"type":"file-history-snapshot","messageId":"abc-123","snapshot":{"messageId":"abc-123","trackedFileBackups":{},"timestamp":"2026-03-11T13:06:07.216Z"},"isSnapshotUpdate":false}"#;
        let entry: LogEntry = serde_json::from_str(json).unwrap();
        assert!(matches!(entry, LogEntry::FileHistorySnapshot(_)));
    }

    fn user_entry(json: &str) -> UserEntry {
        match serde_json::from_str::<LogEntry>(json).expect("user entry") {
            LogEntry::User(entry) => entry,
            other => panic!("Expected User entry, got {other:?}"),
        }
    }

    #[test]
    fn test_subagent_tool_result_reads_sync_agent_fields() {
        let entry = user_entry(
            r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:00:00Z","uuid":"u1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"x"}]},"toolUseResult":{"status":"completed","agentId":"a1","agentType":"Explore","prompt":"find x","content":[{"type":"text","text":"found"},{"type":"text","text":"x"}],"totalTokens":10}}"#,
        );
        let result = subagent_tool_result(&entry).expect("subagent result");
        assert_eq!(result.agent_id, "a1");
        assert_eq!(result.agent_type.as_deref(), Some("Explore"));
        assert_eq!(result.prompt, "find x");
        assert_eq!(result.content, "found\nx");
    }

    #[test]
    fn test_subagent_tool_result_async_launch_has_no_content() {
        let entry = user_entry(
            r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:00:00Z","uuid":"u1","toolUseResult":{"isAsync":true,"status":"async_launched","agentId":"a2","prompt":"run it","outputFile":"/tmp/x"}}"#,
        );
        let result = subagent_tool_result(&entry).expect("subagent result");
        assert_eq!(result.agent_id, "a2");
        assert_eq!(result.agent_type, None);
        assert_eq!(result.content, "");
    }

    #[test]
    fn test_subagent_tool_result_ignores_other_tool_results() {
        for tool_use_result in [
            r#""Error: file not found""#,
            r#"{"stdout":"ok","stderr":"","interrupted":false}"#,
            r#"{"agentId":"","prompt":"empty id"}"#,
            r#"{"file":{"filePath":"a.rs","content":"fn main() {}"}}"#,
        ] {
            let entry = user_entry(&format!(
                r#"{{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:00:00Z","uuid":"u1","toolUseResult":{tool_use_result}}}"#
            ));
            assert!(
                subagent_tool_result(&entry).is_none(),
                "{tool_use_result} is not a subagent result"
            );
        }
    }

    #[test]
    fn test_list_subagent_files_finds_plain_and_workflow_records() {
        let base = std::env::temp_dir().join(format!(
            "rwd_test_claude_subagent_files_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));
        let subagents = base.join("subagents");
        let workflow = subagents.join("workflows").join("wf_1");
        std::fs::create_dir_all(&workflow).expect("workflow dir");
        for path in [
            subagents.join("agent-a1.jsonl"),
            subagents.join("agent-a1.meta.json"),
            subagents.join("notes.jsonl"),
            workflow.join("agent-w1.jsonl"),
        ] {
            std::fs::write(path, "").expect("file");
        }

        let files = list_subagent_files(&subagents);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(
            files,
            vec![
                (subagents.join("agent-a1.jsonl"), false),
                (workflow.join("agent-w1.jsonl"), true),
            ]
        );
        assert!(list_subagent_files(&base.join("missing")).is_empty());
    }

    #[test]
    fn test_parse_invalid_json_returns_error() {
        let bad_json = "this is not json";
        let result = serde_json::from_str::<LogEntry>(bad_json);
        assert!(result.is_err());
    }

    #[test]
    fn test_summarize_entries_counts_messages() {
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:00:00Z","uuid":"u1"}"#,
            )
            .unwrap(),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:01:00Z","uuid":"u2"}"#,
            )
            .unwrap(),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-03-11T10:00:30Z","uuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"hello"}],"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            )
            .unwrap(),
        ];
        let summaries = summarize_entries(&entries, std::iter::empty());
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].user_count, 2);
        assert_eq!(summaries[0].assistant_count, 1);
        assert_eq!(
            summaries[0].model_usage.total(),
            Some(TokenCounts::new(10, 5))
        );
    }

    #[test]
    fn test_filter_entries_by_date_filters_correctly() {
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:00:00Z","uuid":"u1"}"#,
            )
            .unwrap(),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-10T10:00:00Z","uuid":"u2"}"#,
            )
            .unwrap(),
        ];
        let date = NaiveDate::from_ymd_opt(2026, 3, 11).unwrap();
        let filtered = filter_entries_by_date(entries, date);
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn test_discover_claude_log_roots_keeps_config_priority() {
        let base = std::env::temp_dir().join(format!(
            "rwd_test_claude_roots_{}",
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

        let roots = discover_claude_log_roots(Some(&overrides));
        assert!(roots.starts_with(&[first.clone(), second.clone()]));

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn test_dedupe_entries_uses_session_and_uuid_for_user_entries() {
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:00:00Z","uuid":"dup"}"#,
            )
            .expect("first"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:05:00Z","uuid":"dup"}"#,
            )
            .expect("duplicate"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:10:00Z","uuid":"unique"}"#,
            )
            .expect("unique"),
        ];

        let deduped = dedupe_entries(entries);
        assert_eq!(deduped.len(), 2);
    }

    #[test]
    fn test_filter_automated_sessions_excludes_sdk_session_by_default() {
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:00:00Z","uuid":"u1","entrypoint":"sdk-cli","message":{"content":"Run exactly one Bash command"}}"#,
            )
            .expect("sdk user"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-03-11T10:00:10Z","uuid":"a1","entrypoint":"sdk-cli","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
            )
            .expect("sdk assistant"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s2","timestamp":"2026-03-11T11:00:00Z","uuid":"u2","entrypoint":"cli","message":{"content":"normal chat"}}"#,
            )
            .expect("cli user"),
        ];

        let filtered = filter_automated_sessions(entries, false);
        let summaries = summarize_entries(&filtered.entries, std::iter::empty());

        assert_eq!(filtered.counts.interactive, 1);
        assert_eq!(filtered.counts.automated, 1);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].session_id, "s2");
    }

    #[test]
    fn test_filter_automated_sessions_includes_automated_with_flag() {
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s1","timestamp":"2026-03-11T10:00:00Z","uuid":"u1","entrypoint":"sdk-cli"}"#,
            )
            .expect("sdk user"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s2","timestamp":"2026-03-11T11:00:00Z","uuid":"u2","entrypoint":"cli"}"#,
            )
            .expect("cli user"),
        ];

        let filtered = filter_automated_sessions(entries, true);
        let summaries = summarize_entries(&filtered.entries, std::iter::empty());

        assert_eq!(filtered.counts.interactive, 1);
        assert_eq!(filtered.counts.automated, 1);
        assert_eq!(summaries.len(), 2);
    }

    #[test]
    fn test_filter_automated_sessions_detects_prompt_and_cwd_signals() {
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s3","timestamp":"2026-03-11T12:00:00Z","uuid":"u3","entrypoint":"cli","message":{"content":"Run exactly one Bash command and return output only."}}"#,
            )
            .expect("prompt automated"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"progress","sessionId":"s4","timestamp":"2026-03-11T12:05:00Z","entrypoint":"cli","cwd":"/home/example/.claude/hooks/post-tool"}"#,
            )
            .expect("cwd automated"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s5","timestamp":"2026-03-11T12:10:00Z","uuid":"u5","entrypoint":"cli","message":{"content":"normal chat"}}"#,
            )
            .expect("interactive"),
        ];

        let filtered = filter_automated_sessions(entries, false);
        let summaries = summarize_entries(&filtered.entries, std::iter::empty());

        assert_eq!(filtered.counts.interactive, 1);
        assert_eq!(filtered.counts.automated, 2);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].session_id, "s5");
    }

    #[test]
    fn test_filter_automated_sessions_detects_prompt_in_user_text_block() {
        let entries = vec![serde_json::from_str::<LogEntry>(
            r#"{"type":"user","sessionId":"s6","timestamp":"2026-03-11T12:00:00Z","uuid":"u6","entrypoint":"cli","message":{"role":"user","content":[{"type":"text","text":"Run exactly one Bash command and return output only."}]}}"#,
        )
        .expect("text block prompt")];

        let filtered = filter_automated_sessions(entries, false);

        assert_eq!(filtered.counts.automated, 1);
        assert!(filtered.entries.is_empty());
    }

    #[test]
    fn test_filter_automated_sessions_ignores_prompt_hint_outside_user_text() {
        // An interactive session that read rwd's own test code (tool results),
        // loaded a skill (isMeta), and was compacted (isCompactSummary). The
        // hint phrase appears only in those Claude Code-written entries.
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s7","timestamp":"2026-03-11T12:00:00Z","uuid":"u7a","entrypoint":"claude-desktop","message":{"role":"user","content":"why is this test failing?"}}"#,
            )
            .expect("human prompt"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s7","timestamp":"2026-03-11T12:01:00Z","uuid":"u7b","entrypoint":"claude-desktop","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"\"content\":\"Run exactly one Bash command\""}]}}"#,
            )
            .expect("string tool result"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s7","timestamp":"2026-03-11T12:02:00Z","uuid":"u7c","entrypoint":"claude-desktop","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"Run exactly one Bash command"}]}]}}"#,
            )
            .expect("block tool result"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s7","timestamp":"2026-03-11T12:03:00Z","uuid":"u7d","entrypoint":"claude-desktop","isMeta":true,"message":{"role":"user","content":[{"type":"text","text":"Skill body: Run exactly one Bash command"}]}}"#,
            )
            .expect("meta"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"s7","timestamp":"2026-03-11T12:04:00Z","uuid":"u7e","entrypoint":"claude-desktop","isCompactSummary":true,"message":{"role":"user","content":"Summary: discussed the run exactly one Bash command hint"}}"#,
            )
            .expect("compact summary"),
        ];

        let filtered = filter_automated_sessions(entries, false);

        assert_eq!(filtered.counts.interactive, 1);
        assert_eq!(filtered.counts.automated, 0);
        assert_eq!(filtered.entries.len(), 5);
    }

    #[test]
    fn test_filter_automated_sessions_drops_inline_sidechain_entries() {
        // Parent session with one sidechain (Task subagent) turn mixed in.
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"parent","timestamp":"2026-03-11T13:00:00Z","uuid":"p1","entrypoint":"cli","isSidechain":false,"message":{"content":"hello"}}"#,
            )
            .expect("parent user"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"assistant","sessionId":"parent","timestamp":"2026-03-11T13:00:05Z","uuid":"sub-a1","entrypoint":"cli","isSidechain":true,"message":{"role":"assistant","content":[{"type":"text","text":"subagent reply"}]}}"#,
            )
            .expect("sidechain assistant"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"parent","timestamp":"2026-03-11T13:00:10Z","uuid":"p2","entrypoint":"cli","isSidechain":false,"message":{"content":"continue"}}"#,
            )
            .expect("parent follow-up"),
        ];

        let filtered = filter_automated_sessions(entries, false);
        let summaries = summarize_entries(&filtered.entries, std::iter::empty());

        assert_eq!(filtered.counts.interactive, 1);
        assert_eq!(filtered.counts.automated, 0);
        // Sidechain assistant turn is dropped, so the parent session has 2 user
        // entries and 0 assistant entries.
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].session_id, "parent");
        assert_eq!(summaries[0].user_count, 2);
        assert_eq!(summaries[0].assistant_count, 0);
    }

    #[test]
    fn test_filter_automated_sessions_drops_subagent_only_session_from_count() {
        // A file that contains only sidechain entries (e.g. an `agent-*.jsonl`
        // file that somehow leaked into the discovery path) should not show up
        // as a counted session at all.
        let entries = vec![
            serde_json::from_str::<LogEntry>(
                r#"{"type":"user","sessionId":"sub-only","timestamp":"2026-03-11T14:00:00Z","uuid":"s1","entrypoint":"cli","isSidechain":true,"message":{"content":"task spec"}}"#,
            )
            .expect("sidechain user"),
            serde_json::from_str::<LogEntry>(
                r#"{"type":"assistant","sessionId":"sub-only","timestamp":"2026-03-11T14:00:05Z","uuid":"s2","entrypoint":"cli","isSidechain":true,"message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#,
            )
            .expect("sidechain assistant"),
        ];

        let filtered = filter_automated_sessions(entries, false);
        let summaries = summarize_entries(&filtered.entries, std::iter::empty());

        assert_eq!(filtered.counts.interactive, 0);
        assert_eq!(filtered.counts.automated, 0);
        assert!(summaries.is_empty());
    }

    #[test]
    fn test_discover_claude_log_roots_expands_tilde_in_config_roots() {
        let base = std::env::temp_dir().join(format!("rwd_tilde_claude_{}", std::process::id()));
        let custom = base.join("custom-claude");
        std::fs::create_dir_all(&custom).expect("create custom root");
        let roots = discover_claude_log_roots_with_home(
            Some(&["~/custom-claude".to_string()]),
            Some(&base),
        );
        std::fs::remove_dir_all(&base).ok();
        assert_eq!(roots, vec![custom]);
    }
}

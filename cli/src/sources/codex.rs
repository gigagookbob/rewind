//! Codex adapter: reads `<root>/YYYY/MM/DD/rollout-*.jsonl` session logs,
//! including the `.jsonl.zst` form Codex compresses finished rollouts into
//! and archived sessions in `<root>/../archived_sessions/`.
//! Subagent rollouts are not sessions; their task and result are spliced
//! into the interactive parent's prompt.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, NaiveDate, Utc};

use super::subagent::{self, SubagentRun};
use super::{CollectContext, CollectedSession, SourceAdapter, SourceCollection, SourceFingerprint};
use crate::parser::codex::{self, CodexEntry, UsageEvent};
use crate::{analyzer, config, parser};

/// Exclusion reason for sessions spawned by another Codex session.
pub const EXCLUDED_SUBAGENT: &str = "subagent";
/// Exclusion reason for `codex exec` and SDK runs.
pub const EXCLUDED_AUTOMATED: &str = "automated";
/// Name used when a subagent rollout has no `agent_nickname`.
const SUBAGENT_NAME_DEFAULT: &str = "subagent";
/// Steps followed up `parent_thread_id` links. Measured chains are at most 2
/// deep (45 depth-1, 5 depth-2); the cap only guards against cycles.
const MAX_SUBAGENT_CHAIN: usize = 8;

#[derive(Debug, Default)]
pub struct CodexAdapter {
    /// Fixed roots for tests; `None` discovers roots from config, `CODEX_HOME`, and home.
    roots: Option<Vec<PathBuf>>,
}

impl CodexAdapter {
    pub const ID: &'static str = "codex";

    /// Reads only the given roots, skipping config overrides and home discovery.
    #[cfg(test)]
    pub fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self { roots: Some(roots) }
    }

    fn resolve_roots(&self, config: Option<&config::Config>) -> Vec<PathBuf> {
        match &self.roots {
            Some(roots) => parser::roots::dedupe_existing_paths(roots.clone()),
            None => codex::discover_codex_session_roots(root_overrides(config)),
        }
    }
}

fn root_overrides(config: Option<&config::Config>) -> Option<&[String]> {
    config
        .and_then(|cfg| cfg.input.as_ref())
        .and_then(|input| input.codex_roots.as_deref())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SessionMergeKey {
    SessionId(String),
    RootAndFile {
        root: PathBuf,
        rollout_filename: String,
    },
}

impl SourceAdapter for CodexAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn collect(&self, ctx: &CollectContext) -> Result<SourceCollection, parser::ParseError> {
        let roots = self.resolve_roots(ctx.config);
        let window = parser::local_date_to_utc_window(ctx.date)?;

        let mut merged_entries: HashMap<SessionMergeKey, Vec<CodexEntry>> = HashMap::new();
        for root in &roots {
            let Ok(mut session_files) = codex::list_session_files_for_local_date(root, ctx.date)
            else {
                continue;
            };
            // Archiving a session moves its rollout out of the date folders.
            session_files.extend(codex::list_archived_session_files(root));

            for file in session_files {
                // A rollout last written before the target date holds no
                // activity for it; only its session meta is read.
                let parsed = if super::modified_before(&file, window.start_utc) {
                    codex::parse_codex_session_meta_head(&file)
                } else {
                    codex::parse_codex_jsonl_file(&file)
                };
                let Ok(entries) = parsed else {
                    continue;
                };
                let entries: Vec<_> = entries
                    .into_iter()
                    .filter(|entry| {
                        codex::entry_timestamp(entry).is_some_and(|ts| ts < window.end_utc)
                    })
                    .collect();
                let summary = codex::summarize_codex_entries(&entries);

                let merge_key = if !summary.session_id.is_empty() {
                    SessionMergeKey::SessionId(summary.session_id)
                } else {
                    let rollout_filename = file
                        .file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| file.to_string_lossy().to_string());
                    SessionMergeKey::RootAndFile {
                        root: root.clone(),
                        rollout_filename,
                    }
                };

                merged_entries.entry(merge_key).or_default().extend(entries);
            }
        }

        let mut subagent_rollouts = Vec::new();
        let mut excluded_automated = 0;
        let mut sessions = Vec::new();
        for (merge_key, mut entries) in merged_entries {
            let kind = codex::classify_codex_session(&entries);
            // `codex exec` and SDK runs have nobody at the prompt; like
            // Claude's automated sessions they stay out unless asked for.
            if kind == codex::CodexSessionKind::Automated && !ctx.include_automated {
                let active_today = activity_timestamps(&entries).any(|ts| window.contains(ts));
                if active_today {
                    excluded_automated += 1;
                }
                continue;
            }
            let is_subagent = kind == codex::CodexSessionKind::Subagent;
            let model_usage = if is_subagent {
                parser::ModelUsage::default()
            } else {
                collect_model_usage(&entries, window)
            };
            entries = codex::dedupe_entries(entries);
            codex::sort_entries_by_timestamp(&mut entries);
            if is_subagent {
                let own_id = match merge_key {
                    SessionMergeKey::SessionId(id) => Some(id),
                    SessionMergeKey::RootAndFile { .. } => None,
                };
                subagent_rollouts.push((own_id, entries));
                continue;
            }
            let history = analyzer::evidence::codex_source_messages(&entries, &[]);
            let day_entries = codex::filter_entries_by_local_date(entries, ctx.date);
            let mut summary = codex::summarize_codex_entries(&day_entries);
            let is_fallback_id = summary.session_id.is_empty()
                && matches!(merge_key, SessionMergeKey::RootAndFile { .. });
            if summary.session_id.is_empty() {
                summary.session_id = fallback_session_id(&merge_key);
            }
            if summary.user_count > 0 || summary.assistant_count > 0 {
                sessions.push(PendingCodexSession {
                    summary,
                    is_fallback_id,
                    entries: day_entries,
                    history,
                    model_usage,
                });
            }
        }

        sessions.sort_by(|left, right| {
            let left_first = activity_timestamps(&left.entries).min();
            let right_first = activity_timestamps(&right.entries).min();
            match (left_first, right_first) {
                (Some(left), Some(right)) => left.cmp(&right),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
            .then_with(|| left.summary.session_id.cmp(&right.summary.session_id))
        });
        ensure_unique_session_ids(&mut sessions);

        let interactive_ids: HashSet<&str> = sessions
            .iter()
            .map(|session| session.summary.session_id.as_str())
            .collect();
        let attachment = attach_subagents(&subagent_rollouts, &interactive_ids, ctx.date);

        let entry_count = sessions.iter().map(|session| session.entries.len()).sum();
        let mut collected = Vec::with_capacity(sessions.len());
        for session in sessions {
            let lines = attachment
                .runs_by_parent
                .get(&session.summary.session_id)
                .map(|runs| subagent::subagent_lines(runs))
                .unwrap_or_default();
            let mut task = analyzer::build_codex_session_task(
                &session.entries,
                &session.summary.session_id,
                Self::ID,
                &lines,
            )?;
            analyzer::context::prepend_reference(&mut task, session.history, window);
            collected.push(CollectedSession {
                task,
                first_activity: activity_timestamps(&session.entries).min(),
                last_activity: activity_timestamps(&session.entries).max(),
                model_usage: session.model_usage,
            });
        }

        Ok(SourceCollection {
            roots,
            fingerprint: SourceFingerprint {
                input_digest: None,
                session_count: collected.len(),
                entry_count,
            },
            sessions: collected,
            excluded: vec![
                (
                    EXCLUDED_SUBAGENT,
                    subagent_rollouts
                        .iter()
                        .filter(|(_, entries)| {
                            entries
                                .iter()
                                .filter_map(codex::entry_timestamp)
                                .any(|ts| window.contains(ts))
                        })
                        .count(),
                ),
                (EXCLUDED_AUTOMATED, excluded_automated),
            ],
            verbose_lines: vec![crate::messages::verbose::subagents(
                self.display_name(),
                attachment.attached,
                attachment.unattached,
            )],
        })
    }
}

struct PendingCodexSession {
    summary: codex::CodexSessionSummary,
    is_fallback_id: bool,
    entries: Vec<CodexEntry>,
    history: Vec<analyzer::evidence::SourceMessage>,
    model_usage: parser::ModelUsage,
}

fn collect_model_usage(
    entries: &[CodexEntry],
    window: parser::UtcDateWindow,
) -> parser::ModelUsage {
    let mut seen_events = HashSet::new();
    let mut events: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry {
            CodexEntry::Usage {
                timestamp, event, ..
            } => Some((*timestamp, event)),
            _ => None,
        })
        .filter(|event| seen_events.insert(*event))
        .collect();
    events.sort_by_key(|(timestamp, _)| *timestamp);

    let mut models_by_turn = HashMap::new();
    let mut turn = None;
    for (_, event) in &events {
        match event {
            UsageEvent::TurnStarted(id) => turn = id.as_deref(),
            UsageEvent::TurnContext { id, model } => {
                turn = id.as_deref().or(turn);
                if let Some(turn) = turn {
                    models_by_turn.insert(turn, model.as_deref());
                }
            }
            _ => {}
        }
    }

    let starts_today = entries
        .iter()
        .filter_map(|entry| match entry {
            CodexEntry::SessionMeta { timestamp, .. } => Some(*timestamp),
            _ => None,
        })
        .min()
        .is_some_and(|start| window.contains(start));
    let model_for_turn = |id: &str| models_by_turn.get(id).copied().flatten();
    let mut usage = parser::ModelUsage::default();
    let mut seen_responses = HashSet::new();
    let mut pending_responses = Vec::new();
    let mut turn = None;
    let mut model = None;
    let mut previous_total = None;
    for (timestamp, event) in events {
        match event {
            UsageEvent::TurnStarted(id) => {
                pending_responses.clear();
                turn = id.as_deref();
                model = turn.and_then(model_for_turn);
            }
            UsageEvent::TurnContext { id, model: name } => {
                turn = id.as_deref().or(turn);
                model = name.as_deref();
            }
            UsageEvent::Response {
                id,
                turn_id,
                tokens,
                thread_total,
            } => {
                if seen_responses.insert(id.as_str()) {
                    if turn.is_none() || turn == Some(turn_id.as_str()) {
                        pending_responses.push((*tokens, *thread_total));
                    }
                    if window.contains(timestamp) {
                        usage.record(model_for_turn(turn_id), *tokens);
                    }
                }
            }
            UsageEvent::Cumulative { total, last } => {
                let previous = previous_total.replace(*total);
                if previous == Some(*total) {
                    continue;
                }
                let delta = match previous {
                    Some(previous) => token_delta(*total, previous),
                    None => starts_today.then_some(*total),
                };
                // Newer rollouts can emit both records for one response.
                let duplicate = pending_responses.iter().any(|(tokens, response_total)| {
                    *response_total == Some(*total)
                        || *last == Some(*tokens)
                        || delta == Some(*tokens)
                });
                pending_responses.clear();
                if !duplicate
                    && window.contains(timestamp)
                    && let Some(tokens) = last.or(delta)
                {
                    usage.record(model, tokens);
                }
            }
        }
    }
    usage
}

fn token_delta(
    total: parser::TokenCounts,
    previous: parser::TokenCounts,
) -> Option<parser::TokenCounts> {
    Some(parser::TokenCounts::new(
        total.input.checked_sub(previous.input)?,
        total.output.checked_sub(previous.output)?,
    ))
}

fn fallback_session_id(merge_key: &SessionMergeKey) -> String {
    match merge_key {
        SessionMergeKey::SessionId(id) => id.clone(),
        SessionMergeKey::RootAndFile {
            rollout_filename, ..
        } => std::path::Path::new(rollout_filename)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .unwrap_or("codex-session")
            .to_string(),
    }
}

fn ensure_unique_session_ids(sessions: &mut [PendingCodexSession]) {
    let mut used: HashSet<String> = sessions
        .iter()
        .filter(|session| !session.is_fallback_id)
        .map(|session| session.summary.session_id.clone())
        .collect();
    for session in sessions.iter_mut() {
        if !session.is_fallback_id {
            continue;
        }
        if used.insert(session.summary.session_id.clone()) {
            continue;
        }
        let base = session.summary.session_id.clone();
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base}-{suffix}");
            if used.insert(candidate.clone()) {
                session.summary.session_id = candidate;
                break;
            }
            suffix += 1;
        }
    }
}

/// Subagent runs grouped by the interactive session they belong to.
struct SubagentAttachment {
    runs_by_parent: HashMap<String, Vec<SubagentRun>>,
    attached: usize,
    /// Runs whose `parent_thread_id` chain reaches no session of the day.
    unattached: usize,
}

/// What a subagent rollout's own `session_meta` says about its spawn.
struct SpawnInfo<'a> {
    parent_thread_id: Option<&'a str>,
    agent_path: Option<&'a str>,
    nickname: Option<&'a str>,
}

/// Links each subagent rollout to its interactive parent by following
/// `parent_thread_id` up through other subagents (depth 2 and beyond).
fn attach_subagents(
    rollouts: &[(Option<String>, Vec<CodexEntry>)],
    interactive_ids: &HashSet<&str>,
    date: NaiveDate,
) -> SubagentAttachment {
    let infos: Vec<Option<SpawnInfo>> = rollouts
        .iter()
        .map(|(own_id, entries)| own_id.as_deref().and_then(|id| own_spawn_info(entries, id)))
        .collect();
    let parent_of: HashMap<&str, &str> = rollouts
        .iter()
        .zip(&infos)
        .filter_map(|((own_id, _), info)| {
            Some((own_id.as_deref()?, info.as_ref()?.parent_thread_id?))
        })
        .collect();

    let mut runs_by_parent: HashMap<String, Vec<SubagentRun>> = HashMap::new();
    let mut unattached = 0;
    let window = crate::parser::local_date_to_utc_window(date).ok();
    for ((_, entries), info) in rollouts.iter().zip(&infos) {
        let at = activity_timestamps(entries)
            .filter(|ts| window.is_some_and(|w| w.contains(*ts)))
            .min();
        let Some(at) = at else { continue };
        let root = info
            .as_ref()
            .and_then(|info| info.parent_thread_id)
            .and_then(|parent| resolve_interactive_parent(parent, &parent_of, interactive_ids));
        let (Some(info), Some(root)) = (info, root) else {
            unattached += 1;
            continue;
        };
        let (task, result) = subagent_task_and_result(entries, info.agent_path);
        runs_by_parent
            .entry(root.to_string())
            .or_default()
            .push(SubagentRun {
                name: info.nickname.unwrap_or(SUBAGENT_NAME_DEFAULT).to_string(),
                task,
                result,
                at,
            });
    }

    let mut attached = 0;
    runs_by_parent.retain(|_, runs| {
        *runs = subagent::keep_target_date(std::mem::take(runs), date);
        attached += runs.len();
        !runs.is_empty()
    });
    SubagentAttachment {
        runs_by_parent,
        attached,
        unattached,
    }
}

/// Reads the `session_meta` line of the rollout itself. Forked rollouts also
/// carry a copy of the parent's `session_meta`, which is skipped here.
fn own_spawn_info<'a>(entries: &'a [CodexEntry], own_id: &str) -> Option<SpawnInfo<'a>> {
    entries.iter().find_map(|entry| match entry {
        CodexEntry::SessionMeta {
            session_id,
            agent_nickname,
            parent_thread_id,
            agent_path,
            ..
        } if session_id == own_id => Some(SpawnInfo {
            parent_thread_id: parent_thread_id.as_deref(),
            agent_path: agent_path.as_deref(),
            nickname: agent_nickname.as_deref(),
        }),
        _ => None,
    })
}

fn resolve_interactive_parent<'a>(
    mut current: &'a str,
    parent_of: &HashMap<&'a str, &'a str>,
    interactive_ids: &HashSet<&str>,
) -> Option<&'a str> {
    for _ in 0..MAX_SUBAGENT_CHAIN {
        if interactive_ids.contains(current) {
            return Some(current);
        }
        current = parent_of.get(current)?;
    }
    None
}

/// Task = first `agent_message` sent to this agent; result = last answer
/// after it. Forked rollouts start with a copy of the parent's history, so
/// nothing before that message belongs to the subagent. Rollouts without
/// such a message (older format, no copied history) use the first user text.
fn subagent_task_and_result(entries: &[CodexEntry], agent_path: Option<&str>) -> (String, String) {
    let to_me = agent_path.and_then(|path| {
        entries
            .iter()
            .enumerate()
            .find_map(|(index, entry)| match entry {
                CodexEntry::AgentMessage {
                    recipient, text, ..
                } if recipient == path => Some((index, text.clone())),
                _ => None,
            })
    });
    let (task, own_entries) = match to_me {
        Some((index, text)) => (text, &entries[index + 1..]),
        None => {
            let first_user = entries.iter().find_map(|entry| match entry {
                CodexEntry::UserMessage { text, .. } if !text.trim().is_empty() => {
                    Some(text.clone())
                }
                _ => None,
            });
            (first_user.unwrap_or_default(), entries)
        }
    };
    let result = own_entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            CodexEntry::AssistantMessage { text, .. } if !text.is_empty() => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default();
    (task, result)
}

/// Returns timestamps of conversation activity, skipping `SessionMeta`.
///
/// Session metadata can carry the session start time from a previous day,
/// so it must not stretch the displayed activity range.
fn activity_timestamps(entries: &[CodexEntry]) -> impl Iterator<Item = DateTime<Utc>> + '_ {
    entries.iter().filter_map(|entry| match entry {
        CodexEntry::UserMessage { timestamp, .. }
        | CodexEntry::AssistantMessage { timestamp, .. }
        | CodexEntry::FunctionCall { timestamp, .. } => Some(*timestamp),
        CodexEntry::SessionMeta { .. }
        | CodexEntry::AgentMessage { .. }
        | CodexEntry::Usage { .. }
        | CodexEntry::Other { .. } => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "{prefix}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ))
    }

    fn date() -> chrono::NaiveDate {
        // Far-future date so nothing collides with real logs.
        chrono::NaiveDate::from_ymd_opt(2099, 1, 1).expect("date")
    }

    const YEAR_2000_SECS: u64 = 946_684_800;

    fn set_modified(file: &std::path::Path, secs_since_epoch: u64) {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_since_epoch);
        std::fs::File::options()
            .write(true)
            .open(file)
            .expect("open rollout")
            .set_modified(time)
            .expect("set modified time");
    }

    /// Fixtures are dated 2099 but written now, which would make every one
    /// look unmodified since the target date. This stamps them as written on
    /// that date, except files a test deliberately marked as old.
    fn stamp_as_written_on_target_date(dir: &std::path::Path) {
        let year_2000 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(YEAR_2000_SECS);
        let target = parser::local_date_to_utc_window(date()).expect("window");
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stamp_as_written_on_target_date(&path);
            } else if entry.metadata().and_then(|meta| meta.modified()).ok() != Some(year_2000) {
                // One day past the window covers tests that target 2099-01-02.
                set_modified(&path, (target.end_utc.timestamp() + 86_400) as u64);
            }
        }
    }

    fn collect(roots: Vec<PathBuf>) -> SourceCollection {
        for root in &roots {
            stamp_as_written_on_target_date(root);
        }
        CodexAdapter::with_roots(roots)
            .collect(&CollectContext {
                date: date(),
                config: None,
                include_automated: false,
            })
            .expect("collect")
    }

    #[test]
    fn test_resumed_old_rollout_keeps_daily_activity_and_prior_evidence_across_roots() {
        let base = unique_temp_dir("rwd_resumed_rollout");
        let root_a = base.join("a");
        let root_b = base.join("b");
        let old = root_a.join("2025/12/31");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(root_b.join("2099/01/01")).unwrap();
        let w = parser::local_date_to_utc_window(date()).unwrap();
        let before = w.start_utc - chrono::Duration::seconds(1);
        let today = w.start_utc;
        let meta = serde_json::json!({"timestamp":before,"type":"session_meta","payload":{"id":"resumed","cwd":"/p"}});
        let user = |at, text| serde_json::json!({"timestamp":at,"type":"event_msg","payload":{"type":"user_message","message":text}});
        let assistant = |at, text| serde_json::json!({"timestamp":at,"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}});
        let lines = [
            meta.clone(),
            assistant(before, "Use A because it is small"),
            user(today, "Use B instead"),
            user(w.end_utc, "FUTURE"),
        ];
        let log = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let file = old.join("rollout-resumed.jsonl");
        std::fs::write(&file, &log).unwrap();
        std::fs::write(root_b.join("2099/01/01/rollout-copy.jsonl"), &log).unwrap();
        // An old session with no target-day activity must stay out.
        std::fs::write(
            old.join("rollout-inactive.jsonl"),
            [
                meta.to_string().replace("resumed", "inactive"),
                user(before, "INACTIVE").to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        let collection = collect(vec![root_a, root_b]);
        assert_eq!(collection.sessions.len(), 1);
        assert_eq!(collection.fingerprint.entry_count, 2); // metadata and today's user
        let session = &collection.sessions[0];
        assert_eq!(session.first_activity, Some(today));
        assert_eq!(session.last_activity, Some(today));
        assert!(!session.task.prompt_text.contains("FUTURE"));
        assert!(!session.task.prompt_text.contains("INACTIVE"));
        let (_, catalog) = analyzer::evidence::annotate_messages(
            &session.task.messages,
            &session.task.evidence_sources,
        );
        assert_eq!(catalog.len(), 2);
        assert!(catalog["m1"].is_reference);
        assert_eq!(catalog["m1"].location.line, 2);
        assert_eq!(catalog["m1"].timestamp, Some(before));
        let current = catalog
            .values()
            .find(|source| !source.is_reference)
            .unwrap();
        assert_eq!(current.location.line, 3);
        assert_eq!(current.text, "Use B instead");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn test_collect_counts_codex_model_changes_and_ignores_cumulative_repeats() {
        use serde_json::json;

        let root = unique_temp_dir("rwd_test_codex_model_usage");
        let directory = root.join("2098/12/31");
        std::fs::create_dir_all(&directory).unwrap();
        let window = parser::local_date_to_utc_window(date()).unwrap();
        let day = window.start_utc;
        let before = day - chrono::Duration::seconds(1);
        let after = day + chrono::Duration::seconds(1);
        let new_turn = day + chrono::Duration::seconds(2);
        let turn = |timestamp, model| json!({"timestamp": timestamp, "type": "turn_context", "payload": {"model": model}});
        let count = |timestamp, total_input, total_output, last_input, last_output| {
            json!({"timestamp": timestamp, "type": "event_msg", "payload": {"type": "token_count",
            "info": {
                "total_token_usage": {"input_tokens": total_input, "output_tokens": total_output},
                "last_token_usage": {"input_tokens": last_input, "output_tokens": last_output}
            }}})
        };
        let record = |id, input, output| {
            json!({"timestamp": new_turn, "type": "token_usage_record", "payload": {
                "response_id": id, "turn_id": "new-turn",
                "usage": {"input_tokens": input, "output_tokens": output}
            }})
        };
        let entries = [
            json!({"timestamp": before, "type": "session_meta", "payload": {"id": "s1"}}),
            turn(before, "codex-a"),
            count(before, 100, 20, 100, 20),
            json!({"timestamp": day, "type": "event_msg",
                "payload": {"type": "user_message", "message": "question"}}),
            count(day, 110, 22, 10, 2),
            turn(after, "codex-b"),
            count(after, 110, 22, 10, 2),
            count(after, 140, 26, 30, 4),
            json!({"timestamp": new_turn, "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "new-turn"}}),
            count(new_turn, 146, 28, 6, 2),
            record("response-one", 7, 3),
            json!({"timestamp": new_turn, "type": "turn_context",
                "payload": {"model": "codex-c"}}),
            count(new_turn, 153, 31, 7, 3),
            record("response-two", 9, 1),
            count(window.end_utc, 190, 35, 50, 9),
        ];
        std::fs::write(
            directory.join("rollout-usage.jsonl"),
            entries.map(|entry| entry.to_string()).join("\n"),
        )
        .unwrap();
        let collection = collect(vec![root.clone()]);
        assert_eq!(
            collection.sessions[0]
                .model_usage
                .iter()
                .collect::<Vec<_>>(),
            vec![
                (Some("codex-a"), parser::TokenCounts::new(10, 2)),
                (Some("codex-b"), parser::TokenCounts::new(30, 4)),
                (Some("codex-c"), parser::TokenCounts::new(22, 6)),
            ]
        );
        assert_eq!(collection.fingerprint.entry_count, 10);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_collect_counts_first_cumulative_snapshot_for_new_session() {
        let root = unique_temp_dir("rwd_test_codex_cumulative_only");
        let directory = root.join("2099/01/01");
        std::fs::create_dir_all(&directory).unwrap();
        let day = parser::local_date_to_utc_window(date()).unwrap().start_utc;
        let log = [
            serde_json::json!({"timestamp": day, "type": "session_meta", "payload": {"id": "s1"}}),
            serde_json::json!({"timestamp": day, "type": "event_msg",
                "payload": {"type": "user_message", "message": "question"}}),
            serde_json::json!({"timestamp": day, "type": "event_msg", "payload": {"type": "token_count",
                "info": {"total_token_usage": {"input_tokens": 10, "output_tokens": 2}}}}),
        ];
        std::fs::write(
            directory.join("rollout-usage.jsonl"),
            log.map(|entry| entry.to_string()).join("\n"),
        )
        .unwrap();
        let collection = collect(vec![root.clone()]);
        assert_eq!(
            collection.sessions[0].model_usage.total(),
            Some(parser::TokenCounts::new(10, 2))
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_today_subagent_resolves_through_an_inactive_old_parent() {
        let base = unique_temp_dir("rwd_old_parent_chain");
        let old = base.join("2025/12/31");
        let current = base.join("2099/01/01");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        write_codex_rollout(&old.join("rollout-main.jsonl"), "main", "/p", "");
        let inactive = old.join("rollout-middle.jsonl");
        write_codex_rollout(
            &inactive,
            "middle",
            "/p",
            r#", "source":{"subagent":{"thread_spawn":{"parent_thread_id":"main","agent_path":"/middle"}}}"#,
        );
        let log = std::fs::read_to_string(&inactive)
            .unwrap()
            .replace("2099-01-01", "2098-12-30");
        std::fs::write(&inactive, log).unwrap();
        let leaf = current.join("rollout-leaf.jsonl");
        write_codex_rollout(
            &leaf,
            "leaf",
            "/p",
            r#", "source":{"subagent":{"thread_spawn":{"parent_thread_id":"middle","agent_path":"/leaf"}}}"#,
        );
        let log = std::fs::read_to_string(&leaf)
            .unwrap()
            .replace("done", "LEAF_RESULT");
        std::fs::write(&leaf, log).unwrap();
        let collection = collect(vec![base.clone()]);
        assert_eq!(collection.sessions.len(), 1);
        assert_eq!(
            collection.excluded,
            vec![(EXCLUDED_SUBAGENT, 1), (EXCLUDED_AUTOMATED, 0)]
        );
        assert!(
            collection.sessions[0]
                .task
                .prompt_text
                .contains("LEAF_RESULT")
        );
        assert_eq!(collection.fingerprint.entry_count, 3);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// Rewinds the file's modification time to long before the target date.
    fn mark_unmodified_since_2000(file: &std::path::Path) {
        set_modified(file, YEAR_2000_SECS);
    }

    fn compress_rollout(file: &std::path::Path) -> PathBuf {
        let compressed = PathBuf::from(format!("{}.zst", file.display()));
        let bytes = zstd::encode_all(std::fs::File::open(file).expect("rollout"), 0)
            .expect("compress rollout");
        std::fs::write(&compressed, bytes).expect("write zst");
        std::fs::remove_file(file).expect("remove plain rollout");
        compressed
    }

    #[test]
    fn test_collect_reads_archived_rollout_once() {
        let base = unique_temp_dir("rwd_test_sources_codex_archived");
        let sessions = base.join("sessions");
        let day_dir = sessions.join("2099/01/01");
        let archived = base.join("archived_sessions");
        std::fs::create_dir_all(&day_dir).unwrap();
        std::fs::create_dir_all(&archived).unwrap();
        write_codex_rollout(
            &archived.join("rollout-archived.jsonl"),
            "codex-archived",
            "/p",
            "",
        );
        // The same session left in both places must not be counted twice.
        write_codex_rollout(&day_dir.join("rollout-both.jsonl"), "codex-both", "/p", "");
        write_codex_rollout(&archived.join("rollout-both.jsonl"), "codex-both", "/p", "");
        // `collect` only stamps files under the root; the archive sits beside it.
        stamp_as_written_on_target_date(&base);

        let collection = collect(vec![sessions]);
        std::fs::remove_dir_all(base).unwrap();

        let mut ids: Vec<&str> = collection
            .sessions
            .iter()
            .map(|session| session.task.session_id.as_str())
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["codex-archived", "codex-both"]);
        // Three entries per session; a doubled session would add three more.
        assert_eq!(collection.fingerprint.entry_count, 6);
    }

    #[test]
    fn test_collect_reads_compressed_rollout() {
        let base = unique_temp_dir("rwd_test_sources_codex_zst");
        let day_dir = base.join("2099/01/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let plain = day_dir.join("rollout-compressed.jsonl");
        write_codex_rollout(&plain, "codex-zst", "/p", "");
        compress_rollout(&plain);

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(base).unwrap();

        assert_eq!(collection.sessions.len(), 1);
        assert_eq!(collection.sessions[0].task.session_id, "codex-zst");
        assert!(collection.sessions[0].task.prompt_text.contains("hello"));
    }

    #[test]
    fn test_collect_skips_body_of_rollout_unmodified_since_target_date() {
        let base = unique_temp_dir("rwd_test_sources_codex_unmodified");
        let day_dir = base.join("2099/01/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let stale = day_dir.join("rollout-stale.jsonl");
        write_codex_rollout(&stale, "codex-stale", "/p", "");
        // Cannot happen with real logs; it shows the body was never opened.
        mark_unmodified_since_2000(&stale);

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(base).unwrap();

        assert!(collection.sessions.is_empty());
    }

    #[test]
    fn test_today_subagent_resolves_through_a_compressed_parent_unmodified_since_target_date() {
        let base = unique_temp_dir("rwd_old_compressed_parent_chain");
        let old = base.join("2025/12/31");
        let current = base.join("2099/01/01");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        write_codex_rollout(&old.join("rollout-main.jsonl"), "main", "/p", "");
        let inactive = old.join("rollout-middle.jsonl");
        write_codex_rollout(
            &inactive,
            "middle",
            "/p",
            r#", "source":{"subagent":{"thread_spawn":{"parent_thread_id":"main","agent_path":"/middle"}}}"#,
        );
        let log = std::fs::read_to_string(&inactive)
            .unwrap()
            .replace("2099-01-01", "2098-12-30");
        std::fs::write(&inactive, log).unwrap();
        mark_unmodified_since_2000(&compress_rollout(&inactive));
        let leaf = current.join("rollout-leaf.jsonl");
        write_codex_rollout(
            &leaf,
            "leaf",
            "/p",
            r#", "source":{"subagent":{"thread_spawn":{"parent_thread_id":"middle","agent_path":"/leaf"}}}"#,
        );
        let log = std::fs::read_to_string(&leaf)
            .unwrap()
            .replace("done", "LEAF_RESULT");
        std::fs::write(&leaf, log).unwrap();

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(base).unwrap();

        assert_eq!(collection.sessions.len(), 1);
        assert_eq!(
            collection.excluded,
            vec![(EXCLUDED_SUBAGENT, 1), (EXCLUDED_AUTOMATED, 0)]
        );
        assert!(
            collection.sessions[0]
                .task
                .prompt_text
                .contains("LEAF_RESULT")
        );
    }

    fn write_codex_rollout(file: &std::path::Path, session_id: &str, cwd: &str, extra_meta: &str) {
        let mut handle = std::fs::File::create(file).expect("rollout file");
        writeln!(
            handle,
            r#"{{"timestamp":"2099-01-01T12:00:00Z","type":"session_meta","payload":{{"id":"{session_id}","cwd":"{cwd}","model_provider":"openai"{extra_meta}}}}}"#
        )
        .expect("session meta");
        writeln!(
            handle,
            r#"{{"timestamp":"2099-01-01T12:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"hello"}}}}"#
        )
        .expect("user message");
        writeln!(
            handle,
            r#"{{"timestamp":"2099-01-01T12:02:00Z","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"done"}}]}}}}"#
        )
        .expect("assistant message");
    }

    #[test]
    fn test_collect_merges_sessions_by_id_across_roots() {
        let base = unique_temp_dir("rwd_test_sources_codex_multi_root");
        let root_a = base.join("codex-a");
        let root_b = base.join("codex-b");
        let day_dir_a = root_a.join("2099").join("01").join("01");
        let day_dir_b = root_b.join("2099").join("01").join("01");
        std::fs::create_dir_all(&day_dir_a).expect("day a");
        std::fs::create_dir_all(&day_dir_b).expect("day b");

        let mut file_a = std::fs::File::create(day_dir_a.join("rollout-a.jsonl")).expect("file a");
        writeln!(
            file_a,
            r#"{{"timestamp":"2099-01-01T12:00:00Z","type":"session_meta","payload":{{"id":"codex-s1","cwd":"/p","model_provider":"openai"}}}}"#
        )
        .expect("meta a");
        writeln!(
            file_a,
            r#"{{"timestamp":"2099-01-01T12:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"hello"}}}}"#
        )
        .expect("user a");

        let mut file_b = std::fs::File::create(day_dir_b.join("rollout-b.jsonl")).expect("file b");
        writeln!(
            file_b,
            r#"{{"timestamp":"2099-01-01T12:00:00Z","type":"session_meta","payload":{{"id":"codex-s1","cwd":"/p","model_provider":"openai"}}}}"#
        )
        .expect("meta b");
        writeln!(
            file_b,
            r#"{{"timestamp":"2099-01-01T12:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"hello"}}}}"#
        )
        .expect("user duplicate");
        writeln!(
            file_b,
            r#"{{"timestamp":"2099-01-01T12:02:00Z","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"done"}}]}}}}"#
        )
        .expect("assistant b");

        let collection = collect(vec![root_a.clone(), root_b.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.roots, vec![root_a, root_b]);
        assert_eq!(collection.sessions.len(), 1);
        let task = &collection.sessions[0].task;
        assert_eq!(task.session_id, "codex-s1");
        let user_count = task.messages.iter().filter(|(r, _)| r == "USER").count();
        let assistant_count = task
            .messages
            .iter()
            .filter(|(r, _)| r == "ASSISTANT")
            .count();
        assert_eq!(user_count, 1);
        assert_eq!(assistant_count, 1);
        let (_, catalog) =
            analyzer::evidence::annotate_messages(&task.messages, &task.evidence_sources);
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog["m2"].text, "hello");
        assert_eq!(catalog["m2"].location.line, 2);
        assert_eq!(catalog["m3"].location.line, 3);
    }

    /// One `codex exec` run and one session typed in the CLI.
    fn write_exec_and_interactive(day_dir: &std::path::Path) {
        std::fs::create_dir_all(day_dir).expect("day dir");
        write_codex_rollout(
            &day_dir.join("rollout-exec.jsonl"),
            "codex-exec",
            "/p",
            r#","source":"exec""#,
        );
        write_codex_rollout(
            &day_dir.join("rollout-cli.jsonl"),
            "codex-cli",
            "/p",
            r#","source":"cli""#,
        );
    }

    fn session_ids(collection: &SourceCollection) -> Vec<&str> {
        collection
            .sessions
            .iter()
            .map(|session| session.task.session_id.as_str())
            .collect()
    }

    #[test]
    fn test_collect_excludes_exec_sessions_by_default() {
        let base = unique_temp_dir("rwd_test_sources_codex_exec_excluded");
        write_exec_and_interactive(&base.join("2099/01/01"));

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(session_ids(&collection), vec!["codex-cli"]);
        assert_eq!(
            collection.excluded,
            vec![(EXCLUDED_SUBAGENT, 0), (EXCLUDED_AUTOMATED, 1)]
        );
    }

    #[test]
    fn test_collect_includes_exec_sessions_with_flag() {
        let base = unique_temp_dir("rwd_test_sources_codex_exec_included");
        write_exec_and_interactive(&base.join("2099/01/01"));
        stamp_as_written_on_target_date(&base);

        let collection = CodexAdapter::with_roots(vec![base.clone()])
            .collect(&CollectContext {
                date: date(),
                config: None,
                include_automated: true,
            })
            .expect("collect");
        std::fs::remove_dir_all(&base).ok();

        let mut ids = session_ids(&collection);
        ids.sort();
        assert_eq!(ids, vec!["codex-cli", "codex-exec"]);
        assert_eq!(
            collection.excluded,
            vec![(EXCLUDED_SUBAGENT, 0), (EXCLUDED_AUTOMATED, 0)]
        );
    }

    #[test]
    fn test_collect_excludes_explicit_subagent_sessions() {
        let base = unique_temp_dir("rwd_test_sources_codex_subagent_excluded");
        let root = base.join("codex-root");
        let day_dir = root.join("2099").join("01").join("01");
        std::fs::create_dir_all(&day_dir).expect("day dir");
        write_codex_rollout(
            &day_dir.join("rollout-subagent.jsonl"),
            "codex-subagent-1",
            "/Users/jinwoohan/.codex/memories",
            r#","source":{"subagent":"memory_consolidation"},"agent_role":"memory builder","agent_nickname":"Morpheus""#,
        );

        let collection = collect(vec![root.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.roots, vec![root]);
        assert!(collection.sessions.is_empty());
        assert_eq!(
            collection.excluded,
            vec![(EXCLUDED_SUBAGENT, 1), (EXCLUDED_AUTOMATED, 0)]
        );
        assert_eq!(collection.fingerprint, SourceFingerprint::default());
    }

    #[test]
    fn test_collect_excludes_mixed_session_id_when_merged_session_is_subagent() {
        let base = unique_temp_dir("rwd_test_sources_codex_mixed_session_id_subagent");
        let root_a = base.join("codex-a");
        let root_b = base.join("codex-b");
        let day_dir_a = root_a.join("2099").join("01").join("01");
        let day_dir_b = root_b.join("2099").join("01").join("01");
        std::fs::create_dir_all(&day_dir_a).expect("day a");
        std::fs::create_dir_all(&day_dir_b).expect("day b");

        let mut file_a = std::fs::File::create(day_dir_a.join("rollout-a.jsonl")).expect("file a");
        writeln!(
            file_a,
            r#"{{"timestamp":"2099-01-01T12:00:00Z","type":"session_meta","payload":{{"id":"codex-mixed-1","cwd":"/Users/jinwoohan/.codex/memories","model_provider":"openai","source":{{"subagent":"memory_consolidation"}},"agent_role":"memory builder","agent_nickname":"Morpheus"}}}}"#
        )
        .expect("subagent meta");
        writeln!(
            file_a,
            r#"{{"timestamp":"2099-01-01T12:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"hello from subagent"}}}}"#
        )
        .expect("subagent user");

        let mut file_b = std::fs::File::create(day_dir_b.join("rollout-b.jsonl")).expect("file b");
        writeln!(
            file_b,
            r#"{{"timestamp":"2099-01-01T12:00:00Z","type":"session_meta","payload":{{"id":"codex-mixed-1","cwd":"/Users/jinwoohan/workspace/repos/personal/rwd","model_provider":"openai","source":"cli"}}}}"#
        )
        .expect("interactive meta");
        writeln!(
            file_b,
            r#"{{"timestamp":"2099-01-01T12:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"hello from interactive"}}}}"#
        )
        .expect("interactive user");
        writeln!(
            file_b,
            r#"{{"timestamp":"2099-01-01T12:02:00Z","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"done"}}]}}}}"#
        )
        .expect("interactive assistant");

        let collection = collect(vec![root_a.clone(), root_b.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.roots, vec![root_a, root_b]);
        assert!(collection.sessions.is_empty());
    }

    #[test]
    fn test_collect_keeps_worktree_interactive_sessions_without_hard_signal() {
        let base = unique_temp_dir("rwd_test_sources_codex_worktree_interactive");
        let root = base.join("codex-root");
        let day_dir = root.join("2099").join("01").join("01");
        std::fs::create_dir_all(&day_dir).expect("day dir");

        let worktree_cwd = "/Users/jinwoohan/.codex/worktrees/1234/rwd";
        write_codex_rollout(
            &day_dir.join("rollout-interactive.jsonl"),
            "codex-worktree-1",
            worktree_cwd,
            r#","source":"cli""#,
        );

        let collection = collect(vec![root.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.roots, vec![root]);
        assert_eq!(collection.sessions.len(), 1);
        let task = &collection.sessions[0].task;
        assert_eq!(task.session_id, "codex-worktree-1");
        // The session metadata (with the worktree cwd) stays first in the prompt.
        assert_eq!(task.messages.first().map(|(r, _)| r.as_str()), Some("META"));
        assert!(task.messages[0].1.contains(worktree_cwd));
        assert_eq!(
            collection.excluded,
            vec![(EXCLUDED_SUBAGENT, 0), (EXCLUDED_AUTOMATED, 0)]
        );
    }

    #[test]
    fn test_collect_excludes_nested_thread_spawn_source() {
        let base = unique_temp_dir("rwd_test_sources_codex_nested_subagent");
        let root = base.join("codex-root");
        let day_dir = root.join("2099/01/01");
        std::fs::create_dir_all(&day_dir).expect("day dir");
        write_codex_rollout(
            &day_dir.join("rollout-nested-subagent.jsonl"),
            "nested-subagent",
            "/project",
            r#","source":{"subagent":{"thread_spawn":{"parent_thread_id":"019d0000-0000-7000-8000-000000000001","depth":1}}}"#,
        );

        let collection = collect(vec![root]);
        std::fs::remove_dir_all(base).expect("cleanup");

        assert!(
            collection.sessions.is_empty(),
            "nested subagent metadata must exclude the session without a role or nickname"
        );
    }

    #[test]
    fn test_collect_sample_builds_fixed_prompt_text() {
        let base = unique_temp_dir("rwd_test_sources_codex_fixed_prompt");
        let day_dir = base.join("2099/01/01");
        std::fs::create_dir_all(&day_dir).expect("day dir");
        write_codex_rollout(
            &day_dir.join("rollout-fixed.jsonl"),
            "codex-fixed",
            "/project",
            r#","source":"cli""#,
        );

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.sessions.len(), 1);
        assert_eq!(
            collection.sessions[0].task.prompt_text,
            "[Session: codex-fixed]\n\
             [META] /project\ncodex-fixed\nopenai\ncli\n\
             [USER] hello\n\
             [ASSISTANT] done\n"
        );
        assert_eq!(
            collection.fingerprint,
            SourceFingerprint {
                input_digest: None,
                session_count: 1,
                entry_count: 3,
            }
        );
    }

    fn subagent_meta(ts: &str, id: &str, parent: &str, path: &str, nickname: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"{id}","forked_from_id":"{parent}","cwd":"/project","model_provider":"openai","history_mode":"paginated","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"{parent}","depth":1,"agent_path":"{path}","agent_nickname":"{nickname}","agent_role":null}}}}}},"agent_nickname":"{nickname}","agent_path":"{path}"}}}}"#
        )
    }

    fn agent_message(ts: &str, author: &str, recipient: &str, text: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"response_item","payload":{{"type":"agent_message","author":"{author}","recipient":"{recipient}","content":[{{"type":"input_text","text":"{text}"}}]}}}}"#
        )
    }

    fn assistant(ts: &str, text: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"{text}"}}]}}}}"#
        )
    }

    /// Interactive parent `codex-parent` and its forked subagent `codex-child`
    /// (Ada), whose rollout starts with a copy of the parent's history.
    fn write_parent_and_forked_child(day_dir: &std::path::Path) {
        std::fs::create_dir_all(day_dir).expect("day dir");
        std::fs::write(
            day_dir.join("rollout-parent.jsonl"),
            [
                r#"{"timestamp":"2099-01-01T12:00:00Z","type":"session_meta","payload":{"id":"codex-parent","cwd":"/project","model_provider":"openai","source":"cli"}}"#.to_string(),
                r#"{"timestamp":"2099-01-01T12:01:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"PARENT_FIRST_QUESTION"}]}}"#.to_string(),
                r#"{"timestamp":"2099-01-01T12:02:00Z","type":"response_item","payload":{"type":"function_call","name":"spawn_agent","arguments":"{\"message\":\"SPAWN_ARG_MARKER\"}"}}"#.to_string(),
                agent_message("2099-01-01T12:10:00Z", "/root/ada", "/root", "CHILD_REPORT_COPY"),
                assistant("2099-01-01T12:11:00Z", "Thanks, merged."),
            ]
            .join("\n"),
        )
        .expect("parent rollout");
        std::fs::write(
            day_dir.join("rollout-child.jsonl"),
            [
                subagent_meta("2099-01-01T12:02:00.100Z", "codex-child", "codex-parent", "/root/ada", "Ada"),
                r#"{"timestamp":"2099-01-01T12:02:00.200Z","type":"session_meta","payload":{"id":"codex-parent","cwd":"/project","model_provider":"openai","source":"cli"}}"#.to_string(),
                r#"{"timestamp":"2099-01-01T12:02:00.300Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"PARENT_FIRST_QUESTION"}]}}"#.to_string(),
                assistant("2099-01-01T12:02:00.400Z", "COPIED_PARENT_ANSWER"),
                agent_message("2099-01-01T12:02:01Z", "/root", "/root/ada", "Check parser edge cases"),
                assistant("2099-01-01T12:03:00Z", "SUBAGENT_MIDDLE_TEXT"),
                r#"{"timestamp":"2099-01-01T12:04:00Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"TOOL_ARG_MARKER\"}"}}"#.to_string(),
                assistant("2099-01-01T12:09:00Z", "Found two edge cases"),
            ]
            .join("\n"),
        )
        .expect("child rollout");
    }

    #[test]
    fn test_collect_attaches_forked_subagent_task_and_result_to_parent() {
        let base = unique_temp_dir("rwd_test_sources_codex_subagent_attach");
        write_parent_and_forked_child(&base.join("2099/01/01"));

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.sessions.len(), 1);
        let task = &collection.sessions[0].task;
        assert_eq!(task.session_id, "codex-parent");
        let prompt = &task.prompt_text;
        assert!(
            prompt.contains(
                "[TOOL] spawn_agent\n\
                 [SUBAGENT] Ada: Check parser edge cases\n\
                 [SUBAGENT_RESULT] Found two edge cases\n\
                 [EVENT:response_item]\n"
            ),
            "{prompt}"
        );
        for marker in [
            "COPIED_PARENT_ANSWER",
            "SUBAGENT_MIDDLE_TEXT",
            "TOOL_ARG_MARKER",
            "SPAWN_ARG_MARKER",
            "CHILD_REPORT_COPY",
        ] {
            assert!(!prompt.contains(marker), "{marker} leaked:\n{prompt}");
        }
        assert_eq!(prompt.matches("PARENT_FIRST_QUESTION").count(), 1);
    }

    #[test]
    fn test_collect_subagents_stay_out_of_codex_session_count_and_fingerprint() {
        let base = unique_temp_dir("rwd_test_sources_codex_subagent_count");
        write_parent_and_forked_child(&base.join("2099/01/01"));

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(
            collection.fingerprint,
            SourceFingerprint {
                input_digest: None,
                session_count: 1,
                entry_count: 5,
            }
        );
        assert_eq!(
            collection.excluded,
            vec![(EXCLUDED_SUBAGENT, 1), (EXCLUDED_AUTOMATED, 0)]
        );
        assert_eq!(
            collection.verbose_lines,
            vec!["[discover] Codex subagents: 1 attached".to_string()]
        );
    }

    #[test]
    fn test_collect_attaches_nested_subagent_to_interactive_parent() {
        let base = unique_temp_dir("rwd_test_sources_codex_subagent_nested");
        let day_dir = base.join("2099/01/01");
        write_parent_and_forked_child(&day_dir);
        std::fs::write(
            day_dir.join("rollout-grandchild.jsonl"),
            [
                subagent_meta(
                    "2099-01-01T12:05:00Z",
                    "codex-grandchild",
                    "codex-child",
                    "/root/ada/bo",
                    "Bo",
                ),
                agent_message(
                    "2099-01-01T12:05:01Z",
                    "/root/ada",
                    "/root/ada/bo",
                    "Dig deeper",
                ),
                assistant("2099-01-01T12:06:00Z", "Deep result"),
            ]
            .join("\n"),
        )
        .expect("grandchild rollout");

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.sessions.len(), 1);
        let prompt = &collection.sessions[0].task.prompt_text;
        assert!(
            prompt.contains(
                "[SUBAGENT_RESULT] Found two edge cases\n\
                 [SUBAGENT] Bo: Dig deeper\n\
                 [SUBAGENT_RESULT] Deep result\n\
                 [EVENT:response_item]\n"
            ),
            "{prompt}"
        );
        assert_eq!(
            collection.excluded,
            vec![(EXCLUDED_SUBAGENT, 2), (EXCLUDED_AUTOMATED, 0)]
        );
    }

    #[test]
    fn test_collect_counts_subagent_without_parent_session_in_verbose_only() {
        let base = unique_temp_dir("rwd_test_sources_codex_subagent_orphan");
        let day_dir = base.join("2099/01/01");
        write_parent_and_forked_child(&day_dir);
        std::fs::write(
            day_dir.join("rollout-orphan.jsonl"),
            [
                subagent_meta(
                    "2099-01-01T13:00:00Z",
                    "codex-orphan",
                    "missing-parent",
                    "/root/zed",
                    "Zed",
                ),
                agent_message("2099-01-01T13:00:01Z", "/root", "/root/zed", "ORPHAN_TASK"),
                assistant("2099-01-01T13:01:00Z", "ORPHAN_RESULT"),
            ]
            .join("\n"),
        )
        .expect("orphan rollout");

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(&base).ok();

        let prompt = &collection.sessions[0].task.prompt_text;
        assert!(!prompt.contains("ORPHAN_TASK"));
        assert!(!prompt.contains("ORPHAN_RESULT"));
        assert_eq!(
            collection.verbose_lines,
            vec![
                "[discover] Codex subagents: 1 attached, 1 not attached (no parent session found)"
                    .to_string()
            ]
        );
    }

    #[test]
    fn test_collect_subagent_without_agent_message_uses_first_user_text() {
        let base = unique_temp_dir("rwd_test_sources_codex_subagent_legacy");
        let day_dir = base.join("2099/01/01");
        write_parent_and_forked_child(&day_dir);
        std::fs::write(
            day_dir.join("rollout-legacy.jsonl"),
            [
                subagent_meta("2099-01-01T12:20:00Z", "codex-legacy", "codex-parent", "/root/rex", "Rex"),
                r##"{"timestamp":"2099-01-01T12:20:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>ctx</environment_context>"},{"type":"input_text","text":"Legacy task"}]}}"##.to_string(),
                assistant("2099-01-01T12:21:00Z", "Legacy result"),
            ]
            .join("\n"),
        )
        .expect("legacy rollout");

        let collection = collect(vec![base.clone()]);
        std::fs::remove_dir_all(&base).ok();

        let prompt = &collection.sessions[0].task.prompt_text;
        assert!(
            prompt.contains("[SUBAGENT] Rex: Legacy task\n[SUBAGENT_RESULT] Legacy result\n"),
            "{prompt}"
        );
    }

    #[test]
    fn test_collect_activity_range_ignores_previous_day_session_meta() {
        use chrono::TimeZone;

        let local = |day: u32, hour: u32, minute: u32| {
            chrono::Local
                .with_ymd_and_hms(2099, 1, day, hour, minute, 0)
                .earliest()
                .expect("local time")
                .with_timezone(&Utc)
                .to_rfc3339()
        };
        let base = unique_temp_dir("rwd_test_sources_codex_activity");
        let target = chrono::NaiveDate::from_ymd_opt(2099, 1, 2).expect("date");
        // Write the file under every UTC day the local target day touches.
        let utc_days = crate::parser::utc_dates_for_local_date(target).expect("utc days");
        let day_dir = base.join(utc_days[0].format("%Y/%m/%d").to_string());
        std::fs::create_dir_all(&day_dir).expect("day dir");
        std::fs::write(
            day_dir.join("rollout-activity.jsonl"),
            [
                format!(
                    r#"{{"timestamp":"{}","type":"session_meta","payload":{{"id":"s1","cwd":"/tmp","model_provider":"openai"}}}}"#,
                    local(1, 23, 28)
                ),
                format!(
                    r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"user_message","message":"hello"}}}}"#,
                    local(2, 0, 10)
                ),
                format!(
                    r#"{{"timestamp":"{}","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"done"}}]}}}}"#,
                    local(2, 20, 44)
                ),
            ]
            .join("\n"),
        )
        .expect("write rollout");

        stamp_as_written_on_target_date(&base);
        let collection = CodexAdapter::with_roots(vec![base.clone()])
            .collect(&CollectContext {
                date: target,
                config: None,
                include_automated: false,
            })
            .expect("collect");
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.sessions.len(), 1);
        let session = &collection.sessions[0];
        let to_local = |ts: Option<DateTime<Utc>>| {
            ts.expect("activity")
                .with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string()
        };
        assert_eq!(to_local(session.first_activity), "00:10");
        assert_eq!(to_local(session.last_activity), "20:44");
        assert_eq!(session.model_usage.total(), None);
    }

    #[test]
    fn test_collect_assigns_unique_fallback_ids_when_session_meta_is_missing() {
        let base = unique_temp_dir("rwd_test_codex_missing_meta");
        let root_a = base.join("root-a");
        let root_b = base.join("root-b");
        let day_a = root_a.join("2099/01/01");
        let day_b = root_b.join("2099/01/01");
        std::fs::create_dir_all(&day_a).unwrap();
        std::fs::create_dir_all(&day_b).unwrap();

        let body = |msg: &str| {
            [
                format!(
                    r#"{{"timestamp":"2099-01-01T12:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"{msg}"}}}}"#
                ),
                assistant("2099-01-01T12:02:00Z", "ok"),
            ]
            .join("\n")
        };

        std::fs::write(day_a.join("rollout-alpha.jsonl"), body("first")).unwrap();
        std::fs::write(day_a.join("rollout-beta.jsonl"), body("second")).unwrap();
        std::fs::write(day_b.join("rollout-alpha.jsonl"), body("third")).unwrap();

        let collection = collect(vec![root_a, root_b]);
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(collection.sessions.len(), 3);
        let ids: HashSet<&str> = collection
            .sessions
            .iter()
            .map(|s| s.task.session_id.as_str())
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.iter().all(|id| !id.is_empty()));
    }
}

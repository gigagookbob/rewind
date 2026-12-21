//! Slack text workflow built from cached daily analyses.

use super::collection::collect_sources;
use super::display::{RESET, YELLOW};
use super::resolve_lang;
use crate::{analyzer, cache, config, sources};

#[derive(Debug, PartialEq, Eq)]
enum CacheDecision {
    ReuseFresh,
    ReuseStale {
        cached_total: usize,
        current_total: usize,
    },
    Refresh(RefreshReason),
}

#[derive(Debug, PartialEq, Eq)]
enum RefreshReason {
    NoCacheFlag,
    MissingCache,
    IncompatibleTimezone,
    IncompatibleSettings,
    EmptyCache,
}

fn cached_session_count(cached: &cache::TodayCache) -> usize {
    cached
        .sources
        .iter()
        .map(|(_, analysis)| analysis.sessions.len())
        .sum()
}

/// Decides whether `rwd slack` can reuse today's cache or must refresh via `rwd today`.
///
/// Reuses compatible caches even when logs grew after the last analysis, so background
/// sessions do not force a full re-analysis.
fn decide_cache_action(
    cached: Option<&cache::TodayCache>,
    today: chrono::NaiveDate,
    fingerprints: &cache::FingerprintTable,
    current_settings: &cache::AnalysisSettings,
    no_cache: bool,
) -> CacheDecision {
    if no_cache {
        return CacheDecision::Refresh(RefreshReason::NoCacheFlag);
    }
    let Some(cached) = cached else {
        return CacheDecision::Refresh(RefreshReason::MissingCache);
    };
    if !cache::is_timezone_compatible(cached, today) {
        return CacheDecision::Refresh(RefreshReason::IncompatibleTimezone);
    }
    if !cache::is_settings_compatible(cached, current_settings) {
        return CacheDecision::Refresh(RefreshReason::IncompatibleSettings);
    }
    if cached_session_count(cached) == 0 {
        return CacheDecision::Refresh(RefreshReason::EmptyCache);
    }
    if cache::fingerprints_match(cached, fingerprints) {
        return CacheDecision::ReuseFresh;
    }
    CacheDecision::ReuseStale {
        cached_total: cache::total_entry_count(&cached.source_fingerprints),
        current_total: cache::total_entry_count(fingerprints),
    }
}

/// Loads today's analysis cache, reusing compatible caches even when logs grew
/// since the last run, and returning freshly analyzed sources directly when a
/// refresh is required.
async fn load_cache_or_analyze(
    today: chrono::NaiveDate,
    lang: &config::Lang,
    no_cache: bool,
    config: &config::Config,
) -> Result<Option<Vec<(String, analyzer::AnalysisResult)>>, Box<dyn std::error::Error>> {
    let run = collect_sources(
        &sources::registered_adapters(),
        &sources::CollectContext {
            date: today,
            config: Some(config),
            include_automated: false,
        },
    );
    if !run.failures.is_empty() {
        return Err("Cannot verify cached analysis against current session logs".into());
    }
    if run.session_count() == 0 {
        return Ok(None);
    }
    let fingerprints = run.fingerprint_table();
    let current_settings = cache::AnalysisSettings::from_config(config, lang);
    let cached = if no_cache {
        None
    } else {
        cache::load_cache(today)
    };

    match decide_cache_action(
        cached.as_ref(),
        today,
        &fingerprints,
        &current_settings,
        no_cache,
    ) {
        CacheDecision::ReuseFresh => {
            if let Some(cached) = cached {
                return Ok(Some(
                    prepare_cache_for_sharing(cached, &run, Some(config)).sources,
                ));
            }
        }
        CacheDecision::ReuseStale {
            cached_total,
            current_total,
        } => {
            eprintln!(
                "{YELLOW}{}{RESET}",
                crate::messages::status::cache_stale(cached_total, current_total)
            );
            eprintln!(
                "{YELLOW}{}{RESET}",
                crate::messages::status::SLACK_USING_STALE_CACHE_HINT
            );
            eprintln!();
            if let Some(cached) = cached {
                return Ok(Some(
                    prepare_cache_for_sharing(cached, &run, Some(config)).sources,
                ));
            }
        }
        CacheDecision::Refresh(reason) => {
            match reason {
                RefreshReason::MissingCache => {
                    println!("{}", crate::messages::error::NO_CACHE);
                }
                RefreshReason::IncompatibleTimezone => {
                    eprintln!(
                        "{YELLOW}{}{RESET}",
                        crate::messages::status::CACHE_STALE_TIMEZONE
                    );
                }
                RefreshReason::NoCacheFlag
                | RefreshReason::IncompatibleSettings
                | RefreshReason::EmptyCache => {}
            }
            let force_refresh = no_cache || matches!(reason, RefreshReason::EmptyCache);
            return super::today::run_today_sources(
                false,
                Some(lang.to_string()),
                today,
                force_refresh,
                false,
            )
            .await;
        }
    }

    Ok(None)
}

/// Use the same local project and source checks as the today cache display.
fn prepare_cache_for_sharing(
    mut cached: cache::TodayCache,
    run: &super::collection::CollectionRun,
    config: Option<&config::Config>,
) -> cache::TodayCache {
    cached.sources = super::today::prepare_cached_sources(
        &cached,
        run,
        config.is_none_or(|c| c.is_redactor_enabled()),
    );
    cached
}

/// Opaque per-run project keys avoid sending directories or merging equal names.
///
/// Shared text keeps each unknown-project session apart (`merge_unknown` false).
/// The note's day summary puts them under one heading, as the note body does.
pub(super) fn collect_work_summaries(
    sources: &[(String, analyzer::AnalysisResult)],
    merge_unknown: bool,
) -> String {
    use crate::analyzer::retrospective::Project;
    use std::collections::{HashMap, HashSet};
    let project = |session: &analyzer::insight::SessionInsight| {
        session
            .project
            .as_ref()
            .and_then(|p| Project::from_directories([p.directory.as_str()]))
    };
    let mut names: HashMap<String, HashSet<Project>> = HashMap::new();
    for (_, analysis) in sources {
        for session in &analysis.sessions {
            if let Some(p) = project(session) {
                names.entry(p.name().into()).or_default().insert(p);
            }
        }
    }
    let mut keys = HashMap::new();
    let mut unknown_key = None;
    let mut next_key = 1;
    let mut records = Vec::new();
    for (source_name, analysis) in sources {
        for session in &analysis.sessions {
            let (key, label) = if let Some(p) = project(session) {
                let key = *keys.entry(p.clone()).or_insert_with(|| {
                    let key = next_key;
                    next_key += 1;
                    key
                });
                let label = if names.get(p.name()).is_some_and(|set| set.len() > 1) {
                    format!("{} (project {key})", p.name())
                } else {
                    p.name().to_string()
                };
                (key, label)
            } else if merge_unknown {
                let key = *unknown_key.get_or_insert_with(|| {
                    let key = next_key;
                    next_key += 1;
                    key
                });
                (key, "Project unknown / 프로젝트 미확인".to_string())
            } else {
                let key = next_key;
                next_key += 1;
                (
                    key,
                    format!("Project unknown / 프로젝트 미확인 (session {key})"),
                )
            };
            records.push(serde_json::json!({
                "project_key": format!("p{key}"), "project_label":label,
                "source":source_name, "session_id":session.session_id,
                "task_title":session.task_title.as_ref().map(|t| &t.text),
                "work_summary":session.work_summary,
            }));
        }
    }
    if records.is_empty() {
        String::new()
    } else {
        serde_json::Value::Array(records).to_string()
    }
}

/// Generates a Slack-ready message from today's analysis.
///
/// Loads today's cache (running `run_today()` first if needed), sends every
/// session's work_summary to the LLM with SLACK_PROMPT, then prints the result
/// and copies it to the clipboard. Nothing is saved to Obsidian.
pub(crate) async fn run_slack(
    lang_flag: Option<String>,
    target_date: chrono::NaiveDate,
    no_cache: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut loaded_config = Some(config::load_required_config()?);
    let lang = resolve_lang(&lang_flag, &mut loaded_config)?;
    let active_config = loaded_config
        .as_ref()
        .ok_or(crate::messages::error::NO_CONFIG)?;
    let today = target_date;

    let Some(sources) = load_cache_or_analyze(today, &lang, no_cache, active_config).await? else {
        println!("{}", crate::messages::error::NO_SESSIONS);
        return Ok(());
    };

    let summaries_text = collect_work_summaries(&sources, false);
    if summaries_text.is_empty() {
        println!("{}", crate::messages::error::NO_SESSIONS);
        return Ok(());
    }

    println!("{}", crate::messages::status::SLACK_GENERATING);
    let slack_message = analyzer::analyze_slack(&summaries_text, &lang).await?;

    println!("\n{slack_message}");

    copy_to_clipboard(&slack_message);
    println!("\n{}", crate::messages::status::COPIED_TO_CLIPBOARD);

    Ok(())
}

/// Copies text to the system clipboard. macOS: pbcopy, Linux: xclip.
fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("pbcopy")
    } else {
        let mut c = Command::new("xclip");
        c.arg("-selection").arg("clipboard");
        c
    };

    if let Ok(mut child) = cmd.stdin(Stdio::piped()).spawn() {
        if let Some(stdin) = child.stdin.as_mut() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_work_summaries_keep_project_identity_without_transmitting_paths() {
        let session = |id: &str, path: Option<&str>| {
            serde_json::json!({
                "session_id":id,"work_summary":"work", "decisions":[],"curiosities":[],"corrections":[],
                "project":path.map(|p| serde_json::json!({"directory":p}))
            })
        };
        let cached: cache::TodayCache = serde_json::from_value(serde_json::json!({
            "date":"2099-01-01", "sources":[
                ["Claude Code", {"sessions":[session("a",Some("/private/a/app")),session("b",Some("/private/b/app")),session("u",None)]}],
                ["Codex", {"sessions":[session("c",Some("/private/a/app")),session("v",None)]}]
            ]
        })).unwrap();
        let text = collect_work_summaries(&cached.sources, false);
        assert!(!text.contains("/private/"));
        let rows: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(rows[0]["project_key"], rows[3]["project_key"]);
        assert_ne!(rows[0]["project_key"], rows[1]["project_key"]);
        assert_ne!(rows[0]["project_label"], rows[1]["project_label"]);
        assert_ne!(rows[2]["project_key"], rows[4]["project_key"]);
        assert_eq!(rows[3]["source"], "Codex");
        assert_eq!(rows[3]["session_id"], "c");
        // The day summary groups unknown-project sessions under one plain label.
        let merged: serde_json::Value =
            serde_json::from_str(&collect_work_summaries(&cached.sources, true)).unwrap();
        assert_eq!(merged[2]["project_key"], merged[4]["project_key"]);
        assert_eq!(merged[2]["project_label"], merged[4]["project_label"]);
        assert!(
            !merged[2]["project_label"]
                .as_str()
                .unwrap()
                .contains("session")
        );
        assert_ne!(merged[0]["project_key"], merged[1]["project_key"]);
        assert!(rows[0].get("questions").is_none());
        assert!(rows[0].get("follow_ups").is_none());
    }
}

#[cfg(test)]
mod cache_project_tests {
    use super::*;

    #[test]
    fn test_slack_uses_current_local_project_instead_of_cached_or_ai_identity() {
        let cached: cache::TodayCache = serde_json::from_value(serde_json::json!({
            "date":"2099-01-01", "sources":[["Codex",{"sessions":[{
                "session_id":"s1","work_summary":"work","decisions":[],"curiosities":[],"corrections":[],
                "project":{"directory":"/impostor/app"}, "task_title":{"text":"unverified","evidence":[]}
            }]}]]
        })).unwrap();
        let run = super::super::collection::CollectionRun {
            failures: vec![],
            sources: vec![super::super::collection::CollectedSource {
                id: "codex",
                display_name: "Codex",
                collection: sources::SourceCollection {
                    sessions: vec![sources::CollectedSession {
                        task: analyzer::SessionTask {
                            project: analyzer::retrospective::Project::from_directories([
                                "/actual/app",
                            ]),
                            source: "codex",
                            session_id: "s1".into(),
                            prompt_text: String::new(),
                            messages: vec![],
                            evidence_sources: vec![],
                            estimated_tokens: 0,
                        },
                        first_activity: None,
                        last_activity: None,
                        model_usage: Default::default(),
                    }],
                    ..sources::SourceCollection::default()
                },
            }],
        };
        let prepared = prepare_cache_for_sharing(cached, &run, None);
        assert_eq!(
            prepared.sources[0].1.sessions[0]
                .project
                .as_ref()
                .unwrap()
                .directory,
            "/actual/app"
        );
        assert!(prepared.sources[0].1.sessions[0].task_title.is_none());
        let text = collect_work_summaries(&prepared.sources, false);
        assert!(
            !text.contains("/actual/")
                && !text.contains("/impostor/")
                && !text.contains("unverified")
        );
    }
}

#[cfg(test)]
mod cache_decision_tests {
    use super::*;
    use chrono::NaiveDate;
    use std::collections::BTreeMap;

    fn sample_date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2099, 1, 1).unwrap()
    }

    fn sample_settings() -> cache::AnalysisSettings {
        cache::AnalysisSettings {
            lang: config::Lang::Ko,
            provider: "anthropic".into(),
            model: "claude-sonnet".into(),
            redactor_enabled: true,
            anthropic_workspace_id: None,
        }
    }

    fn fingerprint_table(entry_count: usize) -> cache::FingerprintTable {
        let mut table = BTreeMap::new();
        table.insert(
            "codex".into(),
            sources::SourceFingerprint {
                input_digest: Some(format!("digest-{entry_count}")),
                session_count: 1,
                entry_count,
            },
        );
        table
    }

    fn sample_cache(
        entry_count: usize,
        has_sessions: bool,
        settings: cache::AnalysisSettings,
        timezone_key: Option<String>,
    ) -> cache::TodayCache {
        let sessions = if has_sessions {
            vec![serde_json::json!({
                "session_id": "s1",
                "work_summary": "work",
                "decisions": [],
                "curiosities": [],
                "corrections": []
            })]
        } else {
            vec![]
        };
        let mut cached: cache::TodayCache = serde_json::from_value(serde_json::json!({
            "date": "2099-01-01",
            "sources": [["Codex", { "sessions": sessions }]]
        }))
        .unwrap();
        cached.source_fingerprints = fingerprint_table(entry_count);
        cached.timezone_window_key = timezone_key;
        cached.settings = Some(settings);
        cached
    }

    #[test]
    fn test_decide_cache_action_reuses_fresh_cache_when_fingerprints_match() {
        let today = sample_date();
        let settings = sample_settings();
        let cached = sample_cache(
            100,
            true,
            settings.clone(),
            cache::timezone_window_key(today),
        );
        let current = fingerprint_table(100);

        assert_eq!(
            decide_cache_action(Some(&cached), today, &current, &settings, false),
            CacheDecision::ReuseFresh
        );
    }

    #[test]
    fn test_decide_cache_action_reuses_stale_cache_when_only_fingerprints_differ() {
        let today = sample_date();
        let settings = sample_settings();
        let cached = sample_cache(
            9647,
            true,
            settings.clone(),
            cache::timezone_window_key(today),
        );
        let current = fingerprint_table(9795);

        assert_eq!(
            decide_cache_action(Some(&cached), today, &current, &settings, false),
            CacheDecision::ReuseStale {
                cached_total: 9647,
                current_total: 9795,
            }
        );
    }

    #[test]
    fn test_decide_cache_action_refreshes_when_no_cache_flag_is_set() {
        let today = sample_date();
        let settings = sample_settings();
        let cached = sample_cache(
            100,
            true,
            settings.clone(),
            cache::timezone_window_key(today),
        );
        let current = fingerprint_table(100);

        assert_eq!(
            decide_cache_action(Some(&cached), today, &current, &settings, true),
            CacheDecision::Refresh(RefreshReason::NoCacheFlag)
        );
    }

    #[test]
    fn test_decide_cache_action_refreshes_when_cache_is_missing() {
        let today = sample_date();
        let settings = sample_settings();
        let current = fingerprint_table(100);

        assert_eq!(
            decide_cache_action(None, today, &current, &settings, false),
            CacheDecision::Refresh(RefreshReason::MissingCache)
        );
    }

    #[test]
    fn test_decide_cache_action_refreshes_when_timezone_or_settings_differ() {
        let today = sample_date();
        let settings = sample_settings();
        let current = fingerprint_table(100);

        let wrong_tz = sample_cache(100, true, settings.clone(), Some("wrong-tz".into()));
        assert_eq!(
            decide_cache_action(Some(&wrong_tz), today, &current, &settings, false),
            CacheDecision::Refresh(RefreshReason::IncompatibleTimezone)
        );

        let mut other_settings = settings.clone();
        other_settings.lang = config::Lang::En;
        let wrong_settings =
            sample_cache(100, true, other_settings, cache::timezone_window_key(today));
        assert_eq!(
            decide_cache_action(Some(&wrong_settings), today, &current, &settings, false),
            CacheDecision::Refresh(RefreshReason::IncompatibleSettings)
        );
    }

    #[test]
    fn test_decide_cache_action_refreshes_when_cache_has_no_sessions() {
        let today = sample_date();
        let settings = sample_settings();
        let cached = sample_cache(
            100,
            false,
            settings.clone(),
            cache::timezone_window_key(today),
        );
        let current = fingerprint_table(100);

        assert_eq!(
            decide_cache_action(Some(&cached), today, &current, &settings, false),
            CacheDecision::Refresh(RefreshReason::EmptyCache)
        );
    }
}

// Caches today's analysis results to avoid redundant LLM calls.
// Reuses previous results when entry count hasn't changed.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::analyzer::insight::AnalysisResult;
use crate::sources::SourceFingerprint;

pub type CacheError = Box<dyn std::error::Error>;

/// Update check cache. Stored at ~/.rwd/cache/update-check.json.
#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateCheckCache {
    pub checked_at: chrono::DateTime<chrono::Utc>,
    /// Latest version found at check time (e.g., "0.6.0")
    pub latest_version: String,
}

/// Analysis-affecting configuration recorded inside `TodayCache`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisSettings {
    pub lang: crate::config::Lang,
    pub provider: String,
    pub model: String,
    pub redactor_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_workspace_id: Option<String>,
}

impl AnalysisSettings {
    pub fn from_config(config: &crate::config::Config, lang: &crate::config::Lang) -> Self {
        let model = match config.llm.provider.as_str() {
            "anthropic" => crate::analyzer::anthropic::MODEL,
            "openai" => crate::analyzer::openai::MODEL,
            "google" => config.llm.google_model.as_deref().unwrap_or(""),
            _ => "",
        }
        .to_string();
        let anthropic_workspace_id = if config.llm.provider == "anthropic" {
            config.llm.anthropic_workspace_id().ok().flatten()
        } else {
            None
        };
        Self {
            lang: lang.clone(),
            provider: config.llm.provider.clone(),
            model,
            redactor_enabled: config.is_redactor_enabled(),
            anthropic_workspace_id,
        }
    }
}

/// Cached analysis data for a single day.
#[derive(Debug, Serialize, Deserialize)]
pub struct TodayCache {
    pub date: String,
    /// Per-source counts keyed by adapter id. Sources with no sessions are left out.
    ///
    /// Legacy caches stored fixed Claude/Codex counts instead; they load with an
    /// empty table, never match, and are re-analyzed once.
    #[serde(default)]
    pub source_fingerprints: FingerprintTable,
    /// Local-day UTC window key for cache safety across timezone changes.
    ///
    /// Format: "<start_utc_rfc3339>..<end_utc_rfc3339>".
    /// Legacy caches may not have this field.
    #[serde(default)]
    pub timezone_window_key: Option<String>,
    /// Settings under which `sources` were analyzed; `None` in legacy caches.
    #[serde(default)]
    pub settings: Option<AnalysisSettings>,
    /// Per-source analysis results.
    pub sources: Vec<(String, AnalysisResult)>,
    /// Day digest shown on top of the note. Caches written before it existed
    /// load as None and get one generated on the next run.
    #[serde(default)]
    pub day_summary: Option<String>,
}

/// Source fingerprints keyed by adapter id, in stable order for JSON output.
pub type FingerprintTable = BTreeMap<String, SourceFingerprint>;

/// Builds the table compared against the cache.
///
/// Sources with zero sessions are skipped, so an adapter that found nothing
/// (e.g. a newly added agent) does not invalidate existing caches.
pub fn fingerprint_table<'a>(
    items: impl IntoIterator<Item = (&'a str, &'a SourceFingerprint)>,
) -> FingerprintTable {
    items
        .into_iter()
        .filter(|(_, fingerprint)| fingerprint.session_count > 0)
        .map(|(id, fingerprint)| (id.to_string(), fingerprint.clone()))
        .collect()
}

/// Returns whether cached analysis covers exactly the current sessions.
pub fn fingerprints_match(cache: &TodayCache, current: &FingerprintTable) -> bool {
    cache.source_fingerprints == *current
}

/// Sums entry counts across sources (for stale-cache messages).
pub fn total_entry_count(table: &FingerprintTable) -> usize {
    table
        .values()
        .map(|fingerprint| fingerprint.entry_count)
        .sum()
}

/// Returns a timezone-aware cache identity for a local date.
///
/// The key is derived from the local [00:00, next 00:00) window represented in UTC.
/// It changes when timezone/daylight-saving rules change.
pub fn timezone_window_key(date: NaiveDate) -> Option<String> {
    let window = crate::parser::local_date_to_utc_window(date).ok()?;
    Some(format!(
        "{}..{}",
        window.start_utc.to_rfc3339(),
        window.end_utc.to_rfc3339()
    ))
}

/// Returns whether a cached result is compatible with the current local timezone rules.
///
/// Legacy caches without timezone metadata are treated as incompatible when the current
/// key can be computed, forcing one-time refresh to prevent wrong cache reuse.
pub fn is_timezone_compatible(cache: &TodayCache, date: NaiveDate) -> bool {
    match timezone_window_key(date) {
        Some(current_key) => cache.timezone_window_key.as_deref() == Some(current_key.as_str()),
        // If the current timezone window cannot be resolved, fall back to existing behavior.
        None => true,
    }
}

/// Returns whether cached results were generated under the current analysis settings.
/// Legacy caches without `settings` return `false` to trigger a one-time refresh.
pub fn is_settings_compatible(cache: &TodayCache, current: &AnalysisSettings) -> bool {
    cache.settings.as_ref() == Some(current)
}

/// Returns cache directory path: ~/.rwd/cache/
fn cache_dir() -> Result<PathBuf, CacheError> {
    let home = dirs::home_dir().ok_or(crate::messages::error::HOME_DIR_NOT_FOUND)?;
    let dir = home.join(".rwd").join("cache");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Cache file path: ~/.rwd/cache/today-YYYY-MM-DD.json
fn cache_path(date: NaiveDate) -> Result<PathBuf, CacheError> {
    Ok(cache_dir()?.join(format!("today-{date}.json")))
}

/// Loads cache. Returns None on missing file or parse failure (cache miss is normal).
pub fn load_cache(date: NaiveDate) -> Option<TodayCache> {
    let path = cache_path(date).ok()?;
    let content = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Saves cache as pretty-printed JSON for easy debugging.
pub fn save_cache(cache: &TodayCache, date: NaiveDate) -> Result<(), CacheError> {
    let path = cache_path(date)?;
    let json = serde_json::to_string_pretty(cache)?;
    std::fs::write(&path, json)?;
    Ok(())
}

/// Update check cache path: ~/.rwd/cache/update-check.json
fn update_check_path() -> Result<PathBuf, CacheError> {
    Ok(cache_dir()?.join("update-check.json"))
}

/// Loads update check cache. Returns None on missing/corrupted file.
pub fn load_update_check() -> Option<UpdateCheckCache> {
    let path = update_check_path().ok()?;
    load_update_check_from(&path)
}

/// Loads update check cache from a specific path (for testability).
fn load_update_check_from(path: &std::path::Path) -> Option<UpdateCheckCache> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Saves update check cache.
pub fn save_update_check(cache: &UpdateCheckCache) -> Result<(), CacheError> {
    let path = update_check_path()?;
    save_update_check_to(cache, &path)
}

/// Saves update check cache to a specific path (for testability).
fn save_update_check_to(
    cache: &UpdateCheckCache,
    path: &std::path::Path,
) -> Result<(), CacheError> {
    let json = serde_json::to_string_pretty(cache)?;
    std::fs::write(path, json)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legacy_insights_stay_readable_without_claiming_verified_evidence() {
        let json = r#"{"date":"2026-10-31","sources":[["Claude Code",{"sessions":[{
            "session_id":"old-session","work_summary":"old summary",
            "decisions":[{"what":"old decision","why":"old reason"}],
            "curiosities":[],"corrections":[{"model_said":"proposal","user_corrected":"rejection"}],
            "til":[{"title":"old learning","detail":"old detail"}]
        }]}]]}"#;
        let cache: TodayCache = serde_json::from_str(json).unwrap();
        let session = &cache.sources[0].1.sessions[0];
        assert!(session.decisions[0].evidence.is_empty());
        assert!(session.til[0].evidence.is_empty());
        assert_eq!(
            session.corrections[0].kind,
            crate::analyzer::insight::CorrectionKind::Unknown
        );
        let md = crate::output::render_combined_markdown(
            &[("Claude Code", &cache.sources[0].1)],
            NaiveDate::from_ymd_opt(2026, 10, 31).unwrap(),
        );
        assert!(md.contains("old decision"));
        assert!(md.contains("old learning"));
        assert!(md.contains("근거 미확인"));
        assert!(md.contains("분류 미확인"));
        assert!(!md.contains("Factual correction"));
    }

    fn empty_today_cache(date: &str, timezone_window_key: Option<String>) -> TodayCache {
        TodayCache {
            date: date.to_string(),
            source_fingerprints: FingerprintTable::new(),
            timezone_window_key,
            settings: None,
            sources: Vec::new(),
            day_summary: None,
        }
    }

    fn fingerprint(session_count: usize, entry_count: usize) -> SourceFingerprint {
        SourceFingerprint {
            input_digest: None,
            session_count,
            entry_count,
        }
    }

    #[test]
    fn test_update_check_cache_serialize_deserialize_roundtrip() {
        let cache = UpdateCheckCache {
            checked_at: chrono::Utc::now(),
            latest_version: "0.6.0".to_string(),
        };
        let json = serde_json::to_string_pretty(&cache).expect("serialize");
        let loaded: UpdateCheckCache = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(loaded.latest_version, "0.6.0");
    }

    #[test]
    fn test_update_check_save_then_load_roundtrip() {
        let temp_dir = std::env::temp_dir().join("rwd_test_update_check");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).expect("create dir");
        let path = temp_dir.join("update-check.json");

        let cache = UpdateCheckCache {
            checked_at: chrono::Utc::now(),
            latest_version: "0.7.0".to_string(),
        };

        save_update_check_to(&cache, &path).expect("save");
        let loaded = load_update_check_from(&path);
        assert!(loaded.is_some());
        assert_eq!(loaded.unwrap().latest_version, "0.7.0");

        std::fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_update_check_load_returns_none_when_file_missing() {
        let path = std::env::temp_dir().join("rwd_test_nonexistent_update_check.json");
        let _ = std::fs::remove_file(&path);
        let loaded = load_update_check_from(&path);
        assert!(loaded.is_none());
    }

    #[test]
    fn test_legacy_cache_json_loads_without_fingerprints_and_never_matches() {
        let json = r#"{
  "date":"2026-04-11",
  "claude_entry_count":10,
  "codex_session_count":2,
  "codex_entry_count":7,
  "sources":[]
}"#;
        let loaded: TodayCache = serde_json::from_str(json).expect("deserialize legacy cache");
        assert!(loaded.source_fingerprints.is_empty());
        assert!(loaded.timezone_window_key.is_none());

        let claude = fingerprint(1, 10);
        let codex = fingerprint(2, 7);
        let current = fingerprint_table([("claude", &claude), ("codex", &codex)]);
        assert!(!fingerprints_match(&loaded, &current));
    }

    #[test]
    fn test_new_cache_json_roundtrip_keeps_fingerprints_matching() {
        let claude = fingerprint(2, 40);
        let codex = fingerprint(1, 9);
        let current = fingerprint_table([("claude", &claude), ("codex", &codex)]);
        let mut cache = empty_today_cache("2026-04-11", Some("key".to_string()));
        cache.source_fingerprints = current.clone();

        let json = serde_json::to_string_pretty(&cache).expect("serialize");
        let loaded: TodayCache = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(loaded.source_fingerprints, current);
        assert!(fingerprints_match(&loaded, &current));
        assert_eq!(total_entry_count(&loaded.source_fingerprints), 49);

        let grown = fingerprint(1, 10);
        let changed = fingerprint_table([("claude", &claude), ("codex", &grown)]);
        assert!(!fingerprints_match(&loaded, &changed));
    }

    #[test]
    fn test_fingerprint_table_skips_sources_without_sessions() {
        let claude = fingerprint(1, 3);
        let empty = fingerprint(0, 0);
        let table = fingerprint_table([("claude", &claude), ("antigravity", &empty)]);

        assert_eq!(table.len(), 1);
        assert_eq!(table.get("claude"), Some(&claude));
        assert!(!table.contains_key("antigravity"));
    }

    #[test]
    fn test_timezone_window_key_has_start_and_end() {
        let date = NaiveDate::from_ymd_opt(2026, 4, 11).expect("valid date");
        let key = timezone_window_key(date).expect("timezone window key");
        let parts: Vec<&str> = key.split("..").collect();
        assert_eq!(parts.len(), 2);
        assert!(!parts[0].is_empty());
        assert!(!parts[1].is_empty());
    }

    #[test]
    fn test_is_timezone_compatible_requires_timezone_key() {
        let date = NaiveDate::from_ymd_opt(2026, 4, 11).expect("valid date");
        let Some(current_key) = timezone_window_key(date) else {
            // If timezone window resolution fails, compatibility falls back to true by design.
            let cache = empty_today_cache("2026-04-11", None);
            assert!(is_timezone_compatible(&cache, date));
            return;
        };

        let legacy_cache = empty_today_cache("2026-04-11", None);
        assert!(!is_timezone_compatible(&legacy_cache, date));

        let compatible_cache = empty_today_cache("2026-04-11", Some(current_key.clone()));
        assert!(is_timezone_compatible(&compatible_cache, date));

        let incompatible_cache = empty_today_cache("2026-04-11", Some("wrong".to_string()));
        assert!(!is_timezone_compatible(&incompatible_cache, date));
    }

    #[test]
    fn test_is_settings_compatible_detects_setting_changes() {
        let mut config = crate::config::Config {
            llm: crate::config::LlmConfig {
                provider: "anthropic".into(),
                openai_api_key: String::new(),
                anthropic_api_key: "sk-ant".into(),
                anthropic_workspace_id: Some("wrkspc_one".into()),
                google_api_key: String::new(),
                google_model: None,
                legacy_api_key: String::new(),
            },
            output: crate::config::OutputConfig {
                path: "/tmp/vault".into(),
            },
            redactor: None,
            lang: Some(crate::config::Lang::Ko),
            input: None,
        };
        let base = AnalysisSettings::from_config(&config, &crate::config::Lang::Ko);
        let mut cache = empty_today_cache("2026-11-24", None);
        assert!(!is_settings_compatible(&cache, &base));

        cache.settings = Some(base.clone());
        assert!(is_settings_compatible(&cache, &base));

        let en = AnalysisSettings::from_config(&config, &crate::config::Lang::En);
        assert!(!is_settings_compatible(&cache, &en));

        config.redactor = Some(crate::config::RedactorConfig { enabled: false });
        let unredacted = AnalysisSettings::from_config(&config, &crate::config::Lang::Ko);
        assert!(!is_settings_compatible(&cache, &unredacted));

        config.redactor = None;
        config.llm.anthropic_workspace_id = Some("wrkspc_two".into());
        let other_ws = AnalysisSettings::from_config(&config, &crate::config::Lang::Ko);
        assert!(!is_settings_compatible(&cache, &other_ws));

        config.llm.provider = "openai".into();
        let openai = AnalysisSettings::from_config(&config, &crate::config::Lang::Ko);
        assert!(!is_settings_compatible(&cache, &openai));
        assert!(openai.anthropic_workspace_id.is_none());
    }
}

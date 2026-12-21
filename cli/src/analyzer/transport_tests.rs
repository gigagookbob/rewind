//! Fake transport receives the same built HTTP requests as production.

use super::provider::{LlmProvider, OutboundRequest, ProviderKind};
use super::{AnalyzerError, ApiUsage};
use crate::config::Lang;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub(super) struct Recording(Arc<Mutex<Recorded>>);

#[derive(Default)]
struct Recorded {
    requests: Vec<OutboundRequest>,
    responses: VecDeque<Result<String, String>>,
    anthropic_responses: VecDeque<String>,
    openai_responses: VecDeque<String>,
    google_responses: VecDeque<String>,
}

impl Recording {
    pub(super) fn send(
        &self,
        request: OutboundRequest,
    ) -> Result<(String, ApiUsage), AnalyzerError> {
        let mut state = self.0.lock().unwrap();
        let raw_kind = match &request {
            OutboundRequest::Anthropic(_) => "anthropic",
            OutboundRequest::OpenAi(_) => "openai",
            OutboundRequest::Google(_) => "google",
        };
        state.requests.push(request);
        if raw_kind == "anthropic"
            && let Some(raw) = state.anthropic_responses.pop_front()
        {
            return super::anthropic::decode_test_response(&raw);
        }
        if raw_kind == "openai"
            && let Some(raw) = state.openai_responses.pop_front()
        {
            return super::openai::decode_test_response(&raw);
        }
        if raw_kind == "google"
            && let Some(raw) = state.google_responses.pop_front()
        {
            return super::google::decode_test_response(&raw);
        }
        state
            .responses
            .pop_front()
            .expect("fake response required")
            .map(|text| (text, ApiUsage::default()))
            .map_err(Into::into)
    }

    pub(super) fn payloads(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .requests
            .iter()
            .map(|request| match request {
                OutboundRequest::Anthropic(r)
                | OutboundRequest::OpenAi(r)
                | OutboundRequest::Google(r) => {
                    String::from_utf8(r.body().unwrap().as_bytes().unwrap().to_vec()).unwrap()
                }
            })
            .collect()
    }

    pub(super) fn set_anthropic_responses(&self, responses: Vec<String>) {
        self.0.lock().unwrap().anthropic_responses = responses.into();
    }

    pub(super) fn set_openai_responses(&self, responses: Vec<String>) {
        self.0.lock().unwrap().openai_responses = responses.into();
    }
}

pub(super) fn fake_provider(
    kind: ProviderKind,
    enabled: bool,
    responses: Vec<Result<String, String>>,
) -> (LlmProvider, Recording) {
    let recording = Recording::default();
    recording.0.lock().unwrap().responses = responses.into();
    let mut provider = LlmProvider::new(kind, enabled);
    if matches!(provider.kind, ProviderKind::Google) {
        provider.google_model = Some(super::google::AVAILABLE_MODELS[0].to_string());
    }
    provider.recording = Some(recording.clone());
    (provider, recording)
}

fn kinds() -> Vec<ProviderKind> {
    vec![
        ProviderKind::Anthropic,
        ProviderKind::OpenAi,
        ProviderKind::Google,
    ]
}

#[tokio::test]
async fn test_anthropic_workspace_config_reaches_every_analysis_request() {
    let root = std::env::temp_dir().join(format!("rwd-workspace-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    for workspace in [None, Some("wrkspc_test123")] {
        let setting = workspace.map_or(String::new(), |id| {
            format!("anthropic_workspace_id = '{id}'\n")
        });
        std::fs::write(&path, format!(
            "[llm]\nprovider = 'anthropic'\nanthropic_api_key = 'test-key'\n{setting}[output]\npath = '/synthetic'\n"
        )).unwrap();
        let (mut provider, key) = super::provider::load_provider_from_path(&path).unwrap();
        let recording = Recording::default();
        recording.0.lock().unwrap().responses = vec![Ok("ok".into()); 3].into();
        provider.recording = Some(recording.clone());
        provider
            .call_analysis_api(&key, "hello", 1, &Lang::En, 100_000)
            .await
            .unwrap();
        provider
            .call_slack_api(&key, "hello", &Lang::En)
            .await
            .unwrap();
        provider
            .call_day_summary_api(&key, "hello", &Lang::En)
            .await
            .unwrap();
        for request in &recording.0.lock().unwrap().requests {
            let OutboundRequest::Anthropic(request) = request else {
                panic!("wrong provider")
            };
            assert_eq!(
                request
                    .headers()
                    .get("anthropic-workspace-id")
                    .map(|v| v.to_str().unwrap()),
                workspace
            );
            assert_eq!(request.headers()["x-api-key"], "test-key");
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn test_explicit_disable_keeps_all_input_and_system_prompt_is_also_protected() {
    let secret = format!("sk-ant-{}", "b".repeat(40));
    for kind in kinds() {
        for enabled in [true, false] {
            let (provider, recorded) = fake_provider(kind.clone(), enabled, vec![Ok("ok".into())]);
            provider
                .call_text_api("synthetic-auth", &secret, &secret, 1, 10_000)
                .await
                .unwrap();
            let payload = &recorded.payloads()[0];
            assert_eq!(payload.contains(&secret), !enabled);
            assert_eq!(
                payload.matches("[REDACTED:API_KEY]").count(),
                if enabled { 2 } else { 0 }
            );
        }
    }
}

#[tokio::test]
async fn test_expansion_is_checked_before_transport_without_truncation() {
    let text = "xoxb-a ".repeat(100);
    for kind in kinds() {
        let budget = super::prompt::estimate_tokens(&format!("system\n{text}"));
        let (provider, recorded) = fake_provider(kind.clone(), true, vec![]);
        let error = provider
            .call_text_api("auth", "system", &text, 1, budget)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no conversation text was truncated")
        );
        assert!(recorded.payloads().is_empty());
        let (provider, recorded) = fake_provider(kind, false, vec![Ok("ok".into())]);
        provider
            .call_text_api("auth", "system", &text, 1, budget)
            .await
            .unwrap();
        assert!(recorded.payloads()[0].contains(&text));
    }
}

#[test]
fn test_missing_invalid_or_unreadable_config_never_disables_protection() {
    let root = std::env::temp_dir().join(format!("rwd-redaction-config-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    assert!(super::provider::load_provider_from_path(&root.join("missing")).is_err());
    assert!(super::provider::load_provider_from_path(&root).is_err());
    let base = "[llm]\nprovider = 'openai'\n[output]\npath = '/synthetic'\n";
    for (extra, expected) in [
        ("", true),
        ("[redactor]\nenabled = true", true),
        ("[redactor]\nenabled = false", false),
    ] {
        std::fs::write(&path, format!("{base}{extra}")).unwrap();
        let (provider, _) = super::provider::load_provider_from_path(&path).unwrap();
        assert_eq!(provider.redactor_enabled(), expected);
    }
    let malformed = format!("{base}[redactor]\nenabled = 'sk-proj-{}'", "a".repeat(40));
    std::fs::write(&path, &malformed).unwrap();
    let error = super::provider::load_provider_from_path(&path)
        .err()
        .unwrap()
        .to_string();
    assert!(!error.contains("sk-proj-"));
    let invalid_provider = format!(
        "[llm]\nprovider = 'sk-proj-{}'\n[output]\npath = '/synthetic'",
        "a".repeat(40)
    );
    std::fs::write(&path, invalid_provider).unwrap();
    assert!(
        !super::provider::load_provider_from_path(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("sk-proj-")
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn test_budget_counts_real_prompt_wrappers_and_content_after_masking() {
    for kind in kinds() {
        let system = "system instruction";
        let input = "[Source chunk 123/456; chronological order]\n[USER] xoxb-a";
        let (provider, recorded) = fake_provider(kind, true, vec![Ok("ok".into())]);
        let masked = crate::redactor::redact_text(input).0;
        let exact = provider.estimate_input_tokens(system, &masked);
        assert!(
            provider
                .call_text_api("auth", system, input, 1, exact - 1)
                .await
                .is_err()
        );
        provider
            .call_text_api("auth", system, input, 1, exact)
            .await
            .unwrap();
        assert_eq!(recorded.payloads().len(), 1);
        assert!(recorded.payloads()[0].contains("[REDACTED:SLACK_TOKEN]"));
    }
}

#[tokio::test]
async fn test_all_provider_payloads_mask_cache_summaries_and_keep_authentication() {
    let secret = format!("sk-proj-{}", "a".repeat(40));
    for kind in kinds() {
        let (provider, recorded) =
            fake_provider(kind, true, vec![Ok("day".into()), Ok("slack".into())]);
        provider
            .call_day_summary_api(&secret, &format!("old cache {secret}"), &Lang::Ko)
            .await
            .unwrap();
        provider
            .call_slack_api(&secret, &format!("old cache {secret}"), &Lang::En)
            .await
            .unwrap();
        let payloads = recorded.payloads();
        assert_eq!(payloads.len(), 2);
        for payload in payloads {
            assert!(!payload.contains(&secret));
            assert!(payload.contains("[REDACTED:API_KEY]"));
        }
        for request in &recorded.0.lock().unwrap().requests {
            match request {
                OutboundRequest::Anthropic(r) => assert_eq!(r.headers()["x-api-key"], secret),
                OutboundRequest::OpenAi(r) => {
                    assert_eq!(r.headers()["authorization"], format!("Bearer {secret}"))
                }
                OutboundRequest::Google(r) => assert_eq!(r.headers()["x-goog-api-key"], secret),
            }
        }
    }
}

#[test]
fn test_removed_codex_provider_config_is_rejected_with_guidance() {
    let root = std::env::temp_dir().join(format!("rwd-removed-codex-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    std::fs::write(
        &path,
        "[llm]\nprovider = 'codex'\ncodex_model = 'gpt-5.4'\ncodex_reasoning_effort = 'xhigh'\n[output]\npath = '/synthetic'\n",
    )
    .unwrap();
    let error = super::provider::load_provider_from_path(&path)
        .err()
        .unwrap()
        .to_string();
    assert_eq!(error, crate::messages::error::CODEX_PROVIDER_REMOVED);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn test_anthropic_analysis_request_sets_json_schema_and_text_requests_omit_it() {
    let (provider, recorded) = fake_provider(
        ProviderKind::Anthropic,
        true,
        vec![Ok("{}".into()), Ok("day".into()), Ok("slack".into())],
    );
    provider
        .call_analysis_api("auth", "hello", 128, &Lang::Ko, 100_000)
        .await
        .unwrap();
    provider
        .call_day_summary_api("auth", "hello", &Lang::Ko)
        .await
        .unwrap();
    provider
        .call_slack_api("auth", "hello", &Lang::Ko)
        .await
        .unwrap();

    let payloads: Vec<serde_json::Value> = recorded
        .payloads()
        .into_iter()
        .map(|p| serde_json::from_str(&p).unwrap())
        .collect();
    assert_eq!(payloads.len(), 3);

    let format = &payloads[0]["output_config"]["format"];
    assert_eq!(format["type"], "json_schema");
    assert!(format["schema"]["$defs"]["evidence"].is_object());
    assert_eq!(format["schema"]["additionalProperties"], false);
    assert!(payloads[1].get("output_config").is_none());
    assert!(payloads[2].get("output_config").is_none());
}

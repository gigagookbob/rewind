// Google AI Studio (Gemini Developer API) client.

use super::planner::RateLimits;
use serde::{Deserialize, Serialize};

const API_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models";

/// Supported Google AI Studio models that users must explicitly choose from.
pub const AVAILABLE_MODELS: &[&str] = &[
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
];

/// Validates a user-selected Google model against `AVAILABLE_MODELS`.
pub fn parse_model(value: &str) -> Result<String, super::AnalyzerError> {
    let trimmed = value.trim();
    if AVAILABLE_MODELS.contains(&trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(crate::messages::config::unsupported_google_model(trimmed).into())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateContentRequest {
    system_instruction: Content,
    contents: Vec<Content>,
    generation_config: GenerationConfig,
}

#[derive(Serialize)]
struct Content {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<Part>,
}

#[derive(Serialize)]
struct Part {
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerationConfig {
    max_output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_mime_type: Option<String>,
}

impl GenerateContentRequest {
    fn new(
        system_prompt: &str,
        conversation_text: &str,
        max_tokens: u32,
        json_output: bool,
    ) -> Self {
        Self {
            system_instruction: Content {
                role: None,
                parts: vec![Part {
                    text: system_prompt.to_string(),
                }],
            },
            contents: vec![Content {
                role: Some("user".to_string()),
                parts: vec![Part {
                    text: conversation_text.to_string(),
                }],
            }],
            generation_config: GenerationConfig {
                max_output_tokens: max_tokens,
                // Plain-text prompts (day summary, Slack, chunk summaries) must omit JSON mode.
                response_mime_type: json_output.then(|| "application/json".to_string()),
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerateContentResponse {
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(default)]
    usage_metadata: Option<UsageMetadata>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    #[serde(default)]
    content: Option<ResponseContent>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ResponseContent {
    #[serde(default)]
    parts: Vec<ResponsePart>,
}

#[derive(Deserialize)]
struct ResponsePart {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageMetadata {
    #[serde(default)]
    prompt_token_count: u64,
    #[serde(default)]
    candidates_token_count: u64,
}

pub(super) fn build_request(
    api_key: &str,
    model: &str,
    system_prompt: &str,
    conversation_text: &str,
    max_tokens: u32,
    json_output: bool,
) -> Result<reqwest::Request, super::AnalyzerError> {
    let model = parse_model(model)?;
    let url = format!("{API_BASE_URL}/{model}:generateContent");
    let client = reqwest::Client::new();
    let body =
        GenerateContentRequest::new(system_prompt, conversation_text, max_tokens, json_output);

    Ok(client
        .post(url)
        .header("x-goog-api-key", api_key)
        .header("Content-Type", "application/json")
        .json(&body)
        .build()?)
}

pub(super) async fn send_request(
    request: reqwest::Request,
) -> Result<(String, super::ApiUsage), super::AnalyzerError> {
    let response = reqwest::Client::new().execute(request).await?;

    let status = response.status();
    if !status.is_success() {
        return Err(crate::messages::error::google_api_request_failed(
            &status,
            "response body omitted",
        )
        .into());
    }

    let parsed: GenerateContentResponse = response.json().await?;
    decode_response(parsed)
}

fn decode_response(
    response: GenerateContentResponse,
) -> Result<(String, super::ApiUsage), super::AnalyzerError> {
    let usage = response
        .usage_metadata
        .map(|u| super::ApiUsage {
            input_tokens: u.prompt_token_count,
            output_tokens: u.candidates_token_count,
        })
        .unwrap_or_default();

    let candidate = response
        .candidates
        .first()
        .ok_or(crate::messages::error::GOOGLE_EMPTY_CANDIDATES)?;

    if candidate.finish_reason.as_deref() == Some("MAX_TOKENS") {
        return Err(super::OutputTruncated { usage }.into());
    }

    let text: String = candidate
        .content
        .as_ref()
        .map(|content| {
            content
                .parts
                .iter()
                .filter_map(|part| part.text.as_deref())
                .collect()
        })
        .unwrap_or_default();

    if text.is_empty() {
        return Err(crate::messages::error::API_NO_TEXT_BLOCK.into());
    }

    Ok((text, usage))
}

#[cfg(test)]
pub(super) fn decode_test_response(
    raw: &str,
) -> Result<(String, super::ApiUsage), super::AnalyzerError> {
    decode_response(serde_json::from_str(raw)?)
}

/// Google AI Studio does not expose RPM/TPM limits in response headers,
/// so fall back to default rate limits without making an extra billable request.
pub async fn probe_google_rate_limits() -> Option<RateLimits> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_model_accepts_listed_models_and_rejects_others() {
        for model in AVAILABLE_MODELS {
            assert_eq!(parse_model(model).unwrap(), *model);
        }
        assert!(parse_model("").is_err());
        assert!(parse_model("gemini-1.5-pro").is_err());
    }

    #[test]
    fn test_build_request_uses_header_auth_and_json_mode() {
        let request = build_request(
            "AIza-test-key",
            "gemini-2.5-flash",
            "Return JSON",
            "daily work",
            256,
            true,
        )
        .unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(request.headers()["x-goog-api-key"], "AIza-test-key");
        let body: serde_json::Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "Return JSON");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "daily work");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 256);
        assert_eq!(
            body["generationConfig"]["responseMimeType"],
            "application/json"
        );
    }

    #[test]
    fn test_text_request_omits_json_response_mime_type() {
        let request =
            GenerateContentRequest::new("Summarize as plain text", "daily work", 128, false);
        let value = serde_json::to_value(request).expect("serialized request");
        assert!(value["generationConfig"].get("responseMimeType").is_none());
    }

    #[test]
    fn test_decode_response_returns_text_and_usage() {
        let json = r#"{
            "candidates": [
                {
                    "content": {
                        "parts": [
                            { "text": "{\"sessions\": []}" }
                        ]
                    },
                    "finishReason": "STOP"
                }
            ],
            "usageMetadata": {
                "promptTokenCount": 14,
                "candidatesTokenCount": 9
            }
        }"#;
        let (text, usage) = decode_test_response(json).unwrap();
        assert_eq!(text, r#"{"sessions": []}"#);
        assert_eq!(usage.input_tokens, 14);
        assert_eq!(usage.output_tokens, 9);
    }

    #[test]
    fn test_decode_response_max_tokens_returns_truncated() {
        let json = r#"{
            "candidates": [
                {
                    "content": { "parts": [{ "text": "{\"sessions\":[" }] },
                    "finishReason": "MAX_TOKENS"
                }
            ],
            "usageMetadata": { "promptTokenCount": 12, "candidatesTokenCount": 4096 }
        }"#;
        let err = decode_test_response(json).unwrap_err();
        assert!(
            err.downcast_ref::<super::super::OutputTruncated>()
                .is_some()
        );
        assert!(err.to_string().contains("4096"));
    }

    #[test]
    fn test_decode_response_empty_candidates_fails() {
        let err = decode_test_response(r#"{"candidates": []}"#)
            .unwrap_err()
            .to_string();
        assert_eq!(err, crate::messages::error::GOOGLE_EMPTY_CANDIDATES);
    }
}

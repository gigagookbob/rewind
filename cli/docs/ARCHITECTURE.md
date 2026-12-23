# Architecture — rwd

## Core Flow

```
rwd today:       CLI entry → source adapters (log discovery, JSONL parsing, session tasks) → cache check → LLM provider call (Anthropic or OpenAI API) → day summary from work_summaries (DAY_PROMPT) → Markdown generation → Obsidian Vault save
rwd today --dry-run: CLI entry → source adapters → per-source session list → exit (no LLM provider, cache, or Markdown)
rwd today -b:    CLI entry → spawn background worker → exit immediately → OS notification on completion
rwd slack:       CLI entry → cache load → collect work_summaries → LLM API (SLACK_PROMPT) → clipboard copy
```

## Extracted Insights

- User's decision branches (why A over B)
- Things the user was curious or confused about
- Model errors corrected by the user
- Context switches between sessions (which project, which task)

### 회고 근거의 연결

파서는 사용자 발언과 AI 응답에 `SourceLocation { path, line }`을 붙입니다. 위치는 로그 페이로드에서 받지 않고 파일을 읽을 때 정합니다. 날짜 필터, 중복 제거와 시간순 정렬 뒤에도 선택된 원본 위치를 보존합니다. Codex의 중복 사용자 기록과 여러 루트에서 발견한 같은 기록은 기존 중복 제거 규칙으로 선택한 파일과 줄을 가리킵니다.

`SessionTask.evidence_sources`는 분석 입력의 발언 순번, 원래 대화 텍스트, 압축된 입력 텍스트와 원본 위치를 로컬에서 보관합니다. 서브에이전트 줄을 끼워 넣을 때도 발언 순번을 같이 계산하므로 문장이 같다는 이유로 다른 위치를 연결하지 않습니다. 실제 API 입력에는 파일 위치 대신 `[mN]` ID만 붙입니다. 긴 세션을 요약하는 프롬프트에도 ID와 짧은 원문 인용을 보존하도록 지시합니다.

긴 발언을 조각으로 나눌 때는 역할과 ID 길이도 추정 토큰 상한과 문자 상한에 포함합니다. 한 발언이 여러 조각으로 나뉘면 모든 부분에 같은 ID를 붙여 원래 위치를 유지합니다. 역할, ID와 최소 내용도 담을 수 없는 상한은 오류로 반환합니다. 토큰 수는 기존의 문자 수 기반 추정값이며 실제 공급자의 토큰 계산과는 다를 수 있습니다.

`Decision`, `TilItem`, `Correction`의 `evidence`는 `message_id`, `quote`, 로컬에서 연결한 `location`, `role`, `timestamp`와 `is_reference`를 담습니다. 공급자는 ID와 인용만 반환하며 Codex의 출력 스키마도 이 두 필드만 허용합니다. 공통 실행기는 모든 공급자의 분석 응답을 파싱한 뒤 같은 세션의 ID와 인용을 대조합니다. 인용은 원래 대화와 압축 또는 마스킹된 입력 양쪽에 연속된 부분 문자열로 있어야 합니다. 검사를 통과하지 못한 근거가 하나라도 있으면 해당 항목을 제외합니다. 결정과 TIL에는 사용자 근거, 정정에는 AI와 사용자 양쪽 근거를 요구합니다. `SourceMessage.message_index`로 인용한 모든 AI 발언이 모든 사용자 정정 발언보다 먼저 나왔는지 검사합니다. 원본 파일의 줄 번호나 인용 배열의 순서로 대화 순서를 추정하지 않습니다.

`Correction.kind`는 `factual_error`, `preference_change`, `unknown`입니다. 한국어와 영어 프롬프트가 사실 주장 정정과 선호 또는 접근 방식 변경을 구분하도록 지시합니다. 누락된 값과 알 수 없는 값은 `unknown`으로 읽으며, 정정 내용을 독립적으로 사실 확인했다는 의미로 쓰지 않습니다.

기존 캐시와 JSON 결과는 Serde 기본값으로 읽습니다. 누락된 `evidence`는 빈 배열이며 근거 미확인으로 표시합니다. 예전 결과를 새로 검증한 것처럼 승격하지 않습니다. 여러 날 세션 정책이 없는 구 캐시는 다음 분석 명령에서 재분석합니다. 새 결과에는 검사를 통과한 인용과 위치를 캐시하고 터미널과 Markdown에 표시합니다.

`rwd today`의 캐시 재사용 경로는 `prepare_cached_sources`에서 같은 입력 소스와 세션의 현재 발언을 찾고 `revalidate_cached_session`으로 근거를 다시 검사합니다. ID, 발언자, 인용, 파일 경로와 줄 번호, 시각과 참고 구분이 모두 일치해야 위치를 유지합니다. 정정은 대화 순서도 검사합니다. 하나라도 불일치하면 해당 항목 전체의 위치와 발언자 표시를 지우고, 정정 종류도 `unknown`으로 바꿉니다. 원래 설명과 인용은 보존하며, 현재 위치로 추정해서 옮기거나 예전 미확인 근거에 위치를 새로 붙이지 않습니다. 이 검사는 현재 마스킹 설정도 적용합니다. 표시용 결과만 조정하므로 캐시 파일은 덮어쓰지 않으며, 이 함수의 근거 불일치만으로는 외부 AI를 다시 호출하지 않습니다. 실제 입력 지문의 변경은 아래 캐시 정책으로 처리합니다.

검증 범위는 합성 로그의 위치 보존, 인용 대조, 분류 값과 기본값, 캐시 저장과 복원, 출력 표시입니다. 실제 AI의 추출과 분류 정확도는 별도로 측정해야 합니다. 인용의 존재를 검사하는 코드는 이유와 학습의 의미가 맞는지 판정하지 않습니다.

## 긴 세션의 후반 보존

`summarizer::split_into_chunks`는 입력 순서대로 발언을 나눕니다. `chunk_input_budgets`는 중간 요약 프롬프트와 원래 조각 번호를 위한 여유를 먼저 빼고, 호출당 추정 입력 30,000토큰과 `RateLimits.input_tokens_per_minute` 중 작은 값을 적용합니다. Codex는 `max_conversation_chars_with_prompt`가 반환한 문자 상한도 적용합니다. 역할과 원문 ID까지 포함해 나누므로 큰 발언 하나도 상한을 넘지 않습니다. 이 값은 애플리케이션의 추정 입력 상한이며 모델별 실제 토큰 계산이나 전역 할당량을 보장하지 않습니다.

`MAX_CHUNKS_PER_SESSION = 3`을 유지합니다. 세 조각 이하는 모두, 네 조각 이상은 첫 조각과 마지막 두 조각을 선택합니다. 중간 요약과 최종 조립 순서는 원래 조각 번호 순서입니다. 조각마다 원래 번호와 전체 수를 전달하며, 합친 입력에는 합성 요약 표제를 붙입니다. 한국어와 영어 프롬프트는 이전 선택, 변경과 마지막 상태를 구별하고 최종 정정의 대상과 근거를 함께 보존하도록 지시합니다. 원문 ID를 유지한 인용만 기존 `evidence::validate`에서 원래 발언과 위치에 연결할 수 있습니다. 합성 설명에 새 ID를 부여하지 않습니다.

각 조각의 `InputFragment`는 본문과 역할, 원래 발언 순번을 로컬에서 보관합니다. `ChunkSummary.source_fragments`에는 실제로 선택한 조각의 부분만 담습니다. `evidence::validate_summary`는 발언 순번으로 원문을 찾고, 인용이 같은 발언의 선택된 부분 하나 안에 있는지 확인한 뒤 기존 원문 대조와 정정 순서 검사를 적용합니다. 서로 떨어진 부분을 이어 인용을 만들지 않으며, 본문에 적힌 가짜 ID로 다른 발언의 위치를 빌리지 않습니다. 현재 마스킹 설정도 근거 대조에 적용합니다.

`ChunkSummary.coverage_notice`는 제외한 범위를 담습니다. 공통 실행기는 모델 응답의 근거를 검사한 뒤 이 안내를 `work_summary` 앞에 직접 붙입니다. 그래서 모델이 안내를 생략해도 터미널 결과, JSON 캐시와 Markdown에 남고 별도 저장 필드는 필요하지 않습니다. 분석 응답에 해당 세션이 없으면 오류를 반환하며, 누락 범위 표시가 없는 세 조각 이하의 요약과 직접 분석에도 같은 검사를 적용합니다. 기존 캐시의 범위를 추측해서 새 표시를 붙이지 않습니다. 구 캐시는 여러 날 세션 정책에 따라 다음 명령에서 갱신합니다.

각 중간 요약은 최대 2,000토큰을 요청합니다. 마지막 중간 요약 뒤에도 최종 분석 호출을 위한 대기 시간을 둡니다. 공급자 오류나 빈 요약은 부분 성공으로 바꾸지 않고 반환합니다. 합친 요약은 최종 마스킹 뒤에 재시도 안내와 세션 표제를 포함한 입력 길이를 검사하고, 한도를 넘으면 오류를 냅니다. 기존 429 또는 JSON 오류 재시도는 한 번이며 실행 시도당 최대 세 번의 중간 요약과 한 번의 최종 분석을 반복할 수 있습니다.

직접 분석 여부도 재시도 안내를 포함한 실제 프롬프트의 길이로 정합니다. 모든 최종 분석 요청은 `prepare_analysis_input`에서 마스킹을 적용한 뒤 추정 토큰과 공급자 문자 상한을 다시 검사합니다. 마스킹 문구 때문에 입력이 길어져도 상한을 넘긴 채 호출하지 않습니다.

중간 구간은 여전히 빠질 수 있으며 부분 분석 표시에 해당 번호를 명시합니다. 실제 모델의 의미 보존은 합성 입력 기반 처리 범위 테스트와 별개입니다. 중간 요약 경로의 기존 마스킹 누락은 이 변경에서 해결하지 않습니다.

## 분석 응답의 구조 강제와 출력 한도

Anthropic 최종 세션 분석 요청(`call_analysis_api`)은 `output_config.format`에 `type: "json_schema"`를 지정해 토큰 디코딩 단계에서 JSON 문법과 필수 구조를 강제합니다. 컴파일 문법 크기 제한을 넘지 않도록 `evidence` 정의를 `$defs`로 공유하고, 화면에 표시하지 않는 이전 호환 필드(`curiosities`, `follow_ups`)는 스키마에서 제외합니다. 일일 요약, Slack 문구 생성, 중간 요약과 한도 조회(`probe`) 같은 일반 텍스트 요청에는 `output_config`를 붙이지 않습니다.

파서(`analyzer/insight.rs`, `analyzer/retrospective.rs`)도 이중 방어로 선택 필드와 컬렉션의 누락 및 `null` 값을 빈 기본값으로 처리하며, `serde_json::Deserializer`로 앞뒤 부가 텍스트나 코드 펜스 사이의 첫 완전 JSON 객체를 추출합니다. 파싱 실패 시에는 본문을 노출하지 않고 실패 유형(`syntax`, `truncated`, `schema`, `io`)과 위치만 기록합니다.

Anthropic 응답의 `stop_reason`이 `max_tokens`이면 본문을 파싱하지 않고 `OutputTruncated` 오류를 반환합니다. 이 오류는 종료 사유와 출력 토큰 수만 표시하며 응답 본문을 기록하지 않습니다. 최종 세션 분석은 4,096토큰으로 시작하고, 이 오류에 한해 같은 입력으로 출력 한도를 두 배씩 늘려 재시도합니다. 현재 Anthropic 경로의 상한은 32,000토큰이므로 최대 네 번 호출합니다. 성공 시 이 과정의 토큰 사용량을 합산합니다. 상한에서도 잘리면 실패하며 결과를 저장하지 않습니다.

이 재시도는 일반 JSON 형식 오류와 구분합니다. JSON 형식 오류와 429 오류에 대한 기존 세션 재시도는 각각 선택된 경로에서 한 번만 진행합니다. 출력 한도 재시도는 준비된 최종 입력만 다시 보내므로 중간 요약을 반복하지 않습니다. 일반 텍스트 요약이나 Slack 생성에서 잘린 응답은 오류로 반환하며 자동으로 한도를 늘리지 않습니다.

## 성공한 세션의 개별 저장

`analyzer/session_cache.rs`는 날짜별 디렉터리에 검증이 끝난 `AnalysisResult`와 저장 키만 기록합니다. 키는 세션 입력과 모든 근거 메타데이터, 분석 공급자 설정과 출력 스키마, 프롬프트, 언어, 날짜와 시간대, 앱 버전과 저장 정책 버전의 SHA-256 해시입니다. 원문은 해시 계산에만 사용하고 저장하지 않으며 API 키는 계산에도 포함하지 않습니다. 기존 의존성 목록에 있던 `ring`과 `tempfile`을 같은 버전의 직접 의존성으로 사용합니다. 검증 규칙이나 분석 의미가 바뀌면 저장 정책 버전도 갱신해야 합니다.

`run_cached_task`는 일치하는 저장 결과가 있으면 API 호출 없이 반환합니다. 결과는 원래 부분 분석 안내를 유지합니다. 입력이 같아도 호출 한도 등 실행 조건이 달라질 수 있으므로 더 넓은 범위로 다시 분석하려면 `--no-cache`를 사용합니다. 없거나 손상된 파일, 다른 저장 키나 세션 ID는 재사용하지 않습니다. 새 분석은 근거 검증, 프로젝트 지정과 분석 범위 안내가 끝난 뒤 저장합니다. Unix에서는 새 디렉터리는 `0700`, 파일은 `0600` 권한이며 같은 디렉터리의 임시 파일을 완성한 뒤 원자적으로 교체합니다. 저장 실패는 경고로 알리고 완료한 분석 자체는 반환합니다.

실행기는 첫 오류 뒤에도 같은 계획의 모든 작업을 끝까지 수집합니다. 성공한 세션은 즉시 저장하며 전체 계획이 끝난 뒤 첫 오류를 반환합니다. 다른 입력 소스는 기존 순서대로 처리하므로 앞선 소스가 실패하면 아직 시작하지 않은 소스는 다음 실행에서 처리합니다. 일일 Markdown과 일일 캐시는 전체 성공 뒤에만 저장합니다. 따라서 실패한 일일 분석을 `slack`이 완성된 결과로 읽지 않습니다. 기존 일일 캐시의 재사용 정책은 유지하며, `--no-cache`는 두 종류의 캐시 읽기를 모두 건너뛰고 성공한 결과를 새로 저장합니다.

## 여러 날 이어지는 세션

Codex는 대상 날짜 종료 전 UTC 날짜 폴더를 모두 탐색하고 발언 시각으로 당일 자료를 고릅니다. 수정 시각에 의존하지 않아 오래된 폴더에 재개한 로그도 읽습니다. 전체 과거 파일을 읽는 비용은 남습니다. 과거 서브에이전트 메타 정보는 비활성 중간 부모를 찾는 데도 사용하지만 당일 활동과 세션 수에는 포함하지 않습니다. 모든 출처와 서브에이전트 결과에서 대상 날짜 종료 이후 내용은 제거합니다.

`analyzer/context.rs`는 같은 세션의 원문 근거 중 당일 시작 이전의 사용자와 답변을 최신 순서로 최대 12개, 참고 표시를 포함해 합계 4,000자까지 고릅니다. 넘치는 발언은 끝부분을 남기고 시간순으로 당일 메시지 앞에 붙입니다. Claude 과거 자료도 자동 세션과 inline sidechain 제외 정책을 따릅니다. 참고는 내부 추론과 도구 출력이 아닌 보이는 발언만 사용합니다. `SourceMessage`의 시각과 `is_reference`는 로컬 자료로 정하며 모델이 바꿀 수 없습니다.

참고를 앞에 붙일 때 당일 근거의 메시지 순번도 같이 이동합니다. 긴 발언을 나누는 모든 부분에는 원래 ID와 참고 시각을 반복합니다. 기존 첫 조각과 마지막 두 조각 선택, 선택한 원문 부분 검사와 최종 입력 상한을 유지합니다. 작은 한도에서는 과거 이유와 초반 당일 내용이 빠질 수 있습니다. 결정, 학습과 정정은 당일 사용자 근거가 있어야 하며 과거 AI와 오늘 사용자 근거의 시간순 정정도 허용합니다. 설명의 의미와 철회 판정은 모델 지시로 처리하며 로컬 검사가 보장하지 않습니다.

`commands/collection.rs`는 메시지, 근거 위치와 시각, 참고 구분을 표준 `Hash`와 `DefaultHasher`로 해시해 `SourceFingerprint.input_digest`에 `multi-day-v1` 정책 접두어와 저장합니다. `Hash`는 자료의 내용을 계산기에 넣는 표준 동작이고 이 해시는 변경 감지용이며 보안 서명이 아닙니다. 새 의존성 없이 동일 입력의 재사용을 판단하려는 선택입니다. Rust 버전이나 플랫폼이 바뀌어 해시가 달라지면 캐시가 한 번 더 갱신될 수 있습니다. 세션 수와 기록 수는 당일 통계로 유지합니다. 구 지문은 기본값 `None`으로 읽어 새 입력과 불일치합니다. `slack`도 재수집 후 동일한 지문과 시간대를 검사합니다. 어댑터 수집이 실패하거나 갱신 뒤 유효한 캐시가 없으면 오래된 작업 요약을 재사용하지 않고 오류를 반환합니다.

## Two-Stage Processing

1. **Parsing stage (rule-based)**: Transforms log files into structured data
   - Who said what (user / assistant)
   - Tool invocations
   - Error occurrences
   - Undo/correction patterns

2. **Analysis stage (LLM-based)**: Sends structured data to LLM for insight extraction
   - Uses structured data (not raw logs) to minimize information loss

## Input Sources

Each agent's logs are read by one source adapter in `src/sources/`. An adapter implements `SourceAdapter` (`id`, `display_name`, `collect`) and turns the logs for one local date into a `SourceCollection`:

- `roots`: log folders that exist on this machine (shown by `-v`, `--dry-run`, and `rwd doctor`)
- `sessions`: analysis-ready `SessionTask`s with activity range and optional token usage
- `excluded`: sessions dropped on purpose, by reason (`automated`, `subagent`, `print-mode`)
- `fingerprint`: session and entry counts, stored per adapter id in the cache to decide whether to re-analyze
- `verbose_lines`: extra diagnostics printed with `-v`

`registered_adapters()` returns the adapters in display order: Claude Code, Codex, Antigravity. `commands/`, the cache, and `doctor.rs` only walk this list and never call a source-specific parser. If one adapter fails, its name is printed as a warning and the other sources are still analyzed. Adding an agent means a new file in `src/sources/`, one line in `registered_adapters()`, and one settings struct in `config.rs`.

Dependency direction: `commands` and `doctor` → `sources` → `parser` and `analyzer`. `analyzer` does not know about `sources`.

### Claude Code

- Adapter: `sources/claude.rs` (id `claude`)
- Log location: `~/.claude/projects/` subdirectory JSONL files
- Format: Each line is an independent JSON object
- Excluded: automated sessions (SDK runs, hooks) unless `--include-automated` or `[input.claude] include_automated = true`
- Subagents: records in `<project>/<session>/subagents/agent-<agentId>.jsonl` (workflow ones in `subagents/workflows/<id>/`) are not sessions. The first user text and the last assistant text go into the parent prompt where the parent got the tool result with the same `agentId`, or at the record's first timestamp. Without a record file, the parent's `toolUseResult.prompt` and `content` are used

### Codex

- Adapter: `sources/codex.rs` (id `codex`)
- Log location: `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`, also compressed as `.jsonl.zst`; archived sessions in `~/.codex/archived_sessions/` (flat)
- Format: Each line is `{"timestamp", "type", "payload"}` JSON object
- Entry types: session_meta, response_item, event_msg, turn_context
- Parser: Two-stage conversion (CodexRawEntry → CodexEntry)
- Prompt text: user lines hold only the typed text (`event_msg` `message`, or `input_text` blocks without app-injected context) and answer lines only the `output_text` blocks. Other payload strings (ids, `phase`, `status`, image references) are dropped. The `[META]` line keeps only `cwd`, `git.branch`, `git.repository_url`, `id`, `model_provider`, and a string `source` from `session_meta` (`SESSION_META_PROMPT_FIELDS`); `base_instructions` and account ids are dropped
- Excluded: sessions with explicit subagent metadata in `session_meta`
- Excluded: automated sessions (`session_meta.source` is `exec`: `codex exec` and SDK runs) unless `--include-automated`
- Subagents: attached to the interactive parent by following `source.subagent.thread_spawn.parent_thread_id` (through other subagents if needed). Forked rollouts start with a copy of the parent's history, so the task is the first `agent_message` whose `recipient` is the subagent's `agent_path`, and the result is the last answer after it

### Subagent lines

`sources/subagent.rs` turns each parent session's subagent runs into `[SUBAGENT] <name>: <task>` and `[SUBAGENT_RESULT] <answer>` lines. Both texts go through `compact_log_like`, then tasks are capped at 2,000 characters each and 6,000 per session, and answers at 8,000 each and 24,000 per session; longer text keeps its first two thirds and last third around a `[... N자 생략 ...]` marker. The prompt builders in `analyzer/prompt.rs` take these as time-stamped lines (`TimedLine`) and put each before the first parent message stamped later, so `analyzer` still does not know about `sources`. Subagents never enter the session count or the cache fingerprint.

### Antigravity

- Adapter: `sources/antigravity.rs` (id `antigravity`), parser: `parser/antigravity.rs`
- Log location: `<brain>/<conversation id>/.system_generated/logs/transcript_full.jsonl` under these `brain` folders, in order: `[input.antigravity] roots`, `~/.gemini/antigravity-cli/brain` (agy CLI), `~/.gemini/antigravity/brain` (Antigravity app), `~/.gemini/antigravity-ide/brain` (Antigravity IDE), and the same folders under Windows homes in WSL
- Format: Each line is one conversation step with `step_index`, `type`, `created_at` (UTC), `content`, `thinking`, `tool_calls`. Missing or unknown fields and broken or half-written lines are skipped
- Read steps: `USER_INPUT` (only the text inside `<USER_REQUEST>`) and `PLANNER_RESPONSE` (thinking and answer as one `ASSISTANT` line, tool names as `TOOL` lines). Tool arguments, tool outputs, and every other step type are not sent to the LLM
- Session: one conversation folder; the same id under several folders is merged by `step_index`. Steps are filtered by `created_at`; files not modified since the target date start are not opened
- Excluded as `print-mode`: agy conversations whose id is missing from `~/.gemini/antigravity-cli/history.jsonl` and that have at most one user input (non-interactive `agy -p` runs). App and IDE folders are never excluded. Only `conversationId` and `workspace` are read from `history.jsonl`; typed prompt text (`display`) is never read
- Project path: resolved read-only from `<data_dir>/conversation_summaries.db` (`workspace_uris` column), falling back to `<data_dir>/conversations/<conversation id>.db` (`trajectory_metadata_blob` `id = 'main'`) when missing or omitted (such as `antigravity-ide`), and then `history.jsonl` (`workspace`). `file://` URIs are percent-decoded (and mapped to `/mnt/<drive>/...` under WSL) before passing to `Project::from_directories`. Conversations with no workspace (`outside-of-project`) stay ungrouped
- Not read: `transcript.jsonl` (truncated copy), `chunks/` (split copy), step tables/payloads inside `conversations/*.db`, `*.pb`, and credential or settings files under `~/.gemini`
- No token usage is recorded, so the info box shows no token totals for this source
- Settings: `[input.antigravity] enabled` (default `true`), `roots`, `include_print_mode` (default `false`)

## Project Structure

```
rwd/
├── Cargo.toml
├── CLAUDE.md
├── prompts/             # LLM prompt templates (EN/KO)
├── docs/
│   ├── ARCHITECTURE.md  # This document
│   ├── MILESTONES.md
│   └── CONVENTIONS.md
├── src/
│   ├── main.rs          # CLI 진입점과 명령 분기
│   ├── cli.rs           # clap-based CLI definitions
│   ├── commands/        # 명령 실행 흐름
│   │   ├── mod.rs       # 날짜와 언어 선택, 명령 진입점
│   │   ├── today.rs     # 일일 로그 수집, 분석, 캐시와 저장
│   │   ├── slack.rs     # Slack용 글 생성, 클립보드 복사
│   │   ├── collection.rs# 등록된 어댑터를 차례로 불러 결과와 실패를 모음
│   │   ├── display.rs   # 정보 상자, --dry-run 세션 목록 출력
│   │   ├── insights.rs  # 하루 요약과 -v 세션별 상세 출력
│   │   └── background.rs# 백그라운드 프로세스, 잠금과 알림
│   ├── sources/         # 에이전트별 로그 어댑터 (SourceAdapter)
│   │   ├── mod.rs       # 어댑터 계약, 공통 타입, registered_adapters
│   │   ├── claude.rs    # Claude Code 세션 수집, subagents/ 기록 붙이기
│   │   ├── codex.rs     # Codex 세션 수집, 서브에이전트를 부모 세션에 붙이기
│   │   ├── subagent.rs  # 서브에이전트 줄 만들기와 길이 상한
│   │   └── antigravity.rs # Antigravity 대화 수집, agy -p 실행 빼기
│   ├── doctor.rs        # 설치, 설정과 로그 폴더 진단
│   ├── messages.rs      # Centralized user-facing strings
│   ├── config.rs        # 설정 타입, 파일 저장, 이전 형식 변환과 값 해석
│   ├── config/
│   │   ├── commands.rs  # 초기 설정과 명령으로 설정값 변경
│   │   ├── interactive.rs # 대화형 설정 메뉴와 입력 취소
│   │   ├── auth.rs      # 인증 상태 확인, 키 검증과 마스킹
│   │   ├── vault.rs     # Obsidian 경로 탐색과 WSL 경로 처리
│   │   └── reset.rs     # 설정, 캐시와 worker 상태 초기화
│   ├── parser/          # Log parsing modules
│   │   ├── mod.rs
│   │   ├── claude.rs    # Claude Code log parser
│   │   ├── codex.rs     # Codex log parser
│   │   ├── antigravity.rs # Antigravity transcript_full.jsonl and agy history.jsonl reader
│   │   └── roots.rs     # Root dedupe and WSL Windows home discovery
│   ├── analyzer/        # Structured data → LLM insight extraction
│   │   ├── mod.rs       # 세션 작업 생성, 실행계획과 분석 진입점
│   │   ├── executor.rs  # 병렬 실행, 재시도와 결과 순서 복원
│   │   ├── anthropic.rs # Anthropic Claude API client
│   │   ├── insight.rs   # Response parsing
│   │   ├── openai.rs    # OpenAI API client
│   │   ├── planner.rs   # Execution plan generation
│   │   ├── prompt.rs    # Prompt construction
│   │   ├── provider.rs  # LlmProvider enum, provider selection
│   │   ├── session_cache.rs # Per-session checkpoint storage
│   │   └── summarizer.rs# Chunk summarization
│   ├── output/          # Markdown generation and file saving
│   │   ├── mod.rs
│   │   └── markdown.rs
│   ├── redactor/        # Sensitive data masking
│   │   ├── mod.rs       # Public API: redact_text(), RedactResult
│   │   └── patterns.rs  # Built-in patterns (LazyLock initialized)
│   ├── cache.rs         # Analysis result caching
│   └── update.rs        # Self-update via GitHub Releases
└── tests/
```

## Core Dependencies

| Crate        | Purpose              |
| ------------ | -------------------- |
| `clap`       | CLI parsing          |
| `regex`      | Regex matching       |
| `serde`      | Serialization        |
| `serde_json` | JSON/JSONL parsing   |
| `reqwest`    | HTTP client          |
| `tokio`      | Async runtime        |
| `chrono`     | Date/time handling   |
| `dialoguer`  | Interactive prompts  |
| `notify-rust`| OS notifications     |

//! Terminal rendering of the analyzed day: a short digest by default, and
//! every session in detail with `-v`.

use super::display::{
    BRIGHT_BLUE, CYAN, DIM, RESET, YELLOW, terminal_width, unicode_display_width,
};
use crate::analyzer::AnalysisResult;
use crate::analyzer::insight::SessionInsight;
use crate::analyzer::retrospective::Project;
use crate::config::Lang;
use crate::messages::display as text;
use crate::output::{plain, retrospective};

/// Wraps text to `width` columns. The first line starts with `first` and the
/// others with `rest`, so a wrapped bullet stays aligned under its own text.
/// Control characters are dropped because the text comes from an LLM.
fn wrap_text(text: &str, first: &str, rest: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut indent = first;
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in plain(paragraph).split_whitespace() {
            let used = unicode_display_width(indent) + unicode_display_width(&line);
            if !line.is_empty() {
                if used + 1 + unicode_display_width(word) > width {
                    lines.push(format!("{indent}{line}"));
                    line.clear();
                    indent = rest;
                } else {
                    line.push(' ');
                }
            }
            // Paths and URLs can be longer than a line, so words may split too.
            let mut used = unicode_display_width(indent) + unicode_display_width(&line);
            for c in word.chars() {
                let char_width = unicode_display_width(c.encode_utf8(&mut [0; 4]));
                if !line.is_empty() && used + char_width > width {
                    lines.push(format!("{indent}{line}"));
                    line.clear();
                    indent = rest;
                    used = unicode_display_width(indent);
                }
                line.push(c);
                used += char_width;
            }
        }
        if !line.is_empty() {
            lines.push(format!("{indent}{line}"));
            indent = rest;
        }
    }
    lines
}

/// Prints the digest, or every session in detail with `-v`.
pub(super) fn print_insights(
    sources: &[(&str, &AnalysisResult)],
    day_summary: Option<&str>,
    lang: &Lang,
    verbose: bool,
) {
    let width = terminal_width();
    let lines = if verbose {
        detail_lines(sources, day_summary, lang, width)
    } else {
        digest_lines(sources, day_summary, lang, width)
    };
    for line in lines {
        println!("{line}");
    }
}

/// Printed after the note is saved, so the path stays on the last line.
pub(super) fn print_footer(
    sources: &[(&str, &AnalysisResult)],
    note: &std::path::Path,
    lang: &Lang,
) {
    for line in footer_lines(sources, note, lang) {
        println!("{line}");
    }
}

/// Lines of the default output: the day summary and unresolved questions.
/// Without a day summary, session titles and summaries take its place.
fn digest_lines(
    sources: &[(&str, &AnalysisResult)],
    day_summary: Option<&str>,
    lang: &Lang,
    width: usize,
) -> Vec<String> {
    let groups = crate::output::project_groups(sources);
    let mut lines = vec![
        String::new(),
        format!(
            "{CYAN}  {}{RESET}",
            text::for_lang(text::DAY_SUMMARY_LABEL, lang)
        ),
    ];
    if let Some(summary) = day_summary.map(str::trim).filter(|s| !s.is_empty()) {
        lines.extend(summary_lines(summary, width));
    } else {
        for (project, sessions) in &groups {
            let name = project_name(project.as_ref(), groups.keys(), lang);
            lines.extend(project_heading(&name));
            for (_, session) in sessions {
                lines.extend(wrap_text(
                    session_title(session, lang),
                    "  - ",
                    "    ",
                    width,
                ));
                lines.extend(wrap_text(&session.work_summary, "    ", "    ", width));
            }
        }
    }

    let mut questions = Vec::new();
    for (project, sessions) in &groups {
        let name = project_name(project.as_ref(), groups.keys(), lang);
        for question in sessions
            .iter()
            .flat_map(|(_, session)| retrospective::unresolved_questions(session))
        {
            let line = format!("{} ({name})", question.question);
            questions.extend(wrap_text(&line, "  - ", "    ", width));
        }
    }
    if !questions.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "{YELLOW}  {}{RESET}",
            text::for_lang(text::QUESTIONS_LABEL, lang)
        ));
        lines.extend(questions);
    }
    lines
}

/// The day summary is Markdown for the note; headings read better bare here.
fn summary_lines(summary: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for line in summary.lines().map(str::trim) {
        if let Some(project) = line.strip_prefix("### ") {
            lines.extend(project_heading(project));
        } else if let Some(item) = line.strip_prefix("- ") {
            lines.extend(wrap_text(item, "  - ", "    ", width));
        } else {
            lines.extend(wrap_text(line, "  ", "  ", width));
        }
    }
    lines
}

fn project_heading(name: &str) -> [String; 2] {
    [
        String::new(),
        format!("{BRIGHT_BLUE}  {}{RESET}", plain(name)),
    ]
}

/// The folder name, with its path only when another project shares the name.
fn project_name<'a>(
    project: Option<&Project>,
    all: impl Iterator<Item = &'a Option<Project>>,
    lang: &Lang,
) -> String {
    let Some(project) = project else {
        return text::for_lang(&crate::output::project_label(None), lang).to_string();
    };
    let same_name = all.flatten().filter(|p| p.name() == project.name()).count();
    if same_name > 1 {
        project.label()
    } else {
        project.name().to_string()
    }
}

/// Only the fixed "unknown" title is bilingual; a real title is kept whole.
fn session_title<'a>(session: &'a SessionInsight, lang: &Lang) -> &'a str {
    let title = retrospective::title(session);
    if session.task_title.is_some() {
        title
    } else {
        text::for_lang(title, lang)
    }
}

/// Lines of the `-v` output: every session with its decisions and evidence.
/// Sessions with only a summary take one bullet.
fn detail_lines(
    sources: &[(&str, &AnalysisResult)],
    day_summary: Option<&str>,
    lang: &Lang,
    width: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(summary) = day_summary.map(str::trim).filter(|s| !s.is_empty()) {
        let label = text::for_lang(text::DAY_SUMMARY_LABEL, lang);
        lines.push(String::new());
        lines.push(format!("{CYAN}  {label}{RESET}"));
        lines.extend(summary_lines(summary, width));
    }
    for (project, sessions) in crate::output::project_groups(sources) {
        let label = crate::output::project_label(project.as_ref());
        let label = match project {
            Some(_) => label.as_str(),
            None => text::for_lang(&label, lang),
        };
        lines.push(String::new());
        lines.push(format!("{CYAN}  ┌─ Project: {}{RESET}", plain(label)));
        let (short, full): (Vec<_>, Vec<_>) = sessions
            .into_iter()
            .partition(|(_, session)| crate::output::is_short_session(session));
        for (source_name, session) in full {
            lines.extend(session_lines(source_name, session, lang, width));
        }
        if !short.is_empty() {
            lines.push(String::new());
        }
        for (source_name, session) in short {
            let title = session_title(session, lang);
            let line = format!("{title} ({source_name}): {}", session.work_summary);
            lines.extend(wrap_text(&line, "  - ", "    ", width));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "{CYAN}  └{}{RESET}",
        "─".repeat(width.saturating_sub(3))
    ));
    let note = text::for_lang(text::ATTRIBUTION_NOTE, lang);
    lines.extend(colored(DIM, wrap_text(note, "  ", "  ", width)));
    lines
}

fn session_lines(
    source_name: &str,
    session: &SessionInsight,
    lang: &Lang,
    width: usize,
) -> Vec<String> {
    let label = |text: &str| format!("{YELLOW}  {text}{RESET}");
    let evidence = |proofs| {
        crate::output::display_evidence(proofs)
            .lines()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    let mut lines = vec![
        String::new(),
        format!(
            "{BRIGHT_BLUE}  ▸ {}{RESET}  {DIM}{}{RESET}",
            plain(session_title(session, lang)),
            plain(source_name)
        ),
        format!("  Session: {}", plain(&session.session_id)),
    ];
    lines.extend(wrap_text(&session.work_summary, "  ", "  ", width));

    if !session.decisions.is_empty() {
        lines.push(String::new());
        lines.push(label(text::for_lang(text::DECISIONS_LABEL, lang)));
        for d in &session.decisions {
            lines.extend(wrap_text(&d.what, "  - ", "    ", width));
            // The model leaves `why` empty when no reason was stated.
            lines.extend(colored(DIM, wrap_text(&d.why, "    → ", "      ", width)));
            lines.extend(evidence(&d.evidence));
        }
    }
    if !session.corrections.is_empty() {
        lines.push(String::new());
        lines.push(label(text::for_lang(text::CORRECTIONS_LABEL, lang)));
        for c in &session.corrections {
            lines.push(format!("  - {}", text::for_lang(c.kind.label(), lang)));
            lines.extend(wrap_text(&c.model_said, "    AI: ", "        ", width));
            lines.extend(wrap_text(
                &c.user_corrected,
                "    User: ",
                "          ",
                width,
            ));
            lines.extend(evidence(&c.evidence));
        }
    }
    let questions: Vec<_> = retrospective::unresolved_questions(session).collect();
    if !questions.is_empty() {
        lines.push(String::new());
        lines.push(label(text::for_lang(text::QUESTIONS_LABEL, lang)));
        for q in questions {
            let status = text::for_lang(q.status_label(), lang);
            let line = format!("{} ({status})", q.question);
            lines.extend(wrap_text(&line, "  - ", "    ", width));
            lines.extend(evidence(&q.evidence));
        }
    }
    for til in crate::output::shown_til(session) {
        lines.push(String::new());
        lines.extend(wrap_text(&til.title, "  TIL: ", "       ", width));
        lines.extend(wrap_text(&til.detail, "    ", "    ", width));
        lines.extend(evidence(&til.evidence));
    }
    lines
}

fn colored(color: &str, lines: Vec<String>) -> impl Iterator<Item = String> {
    lines
        .into_iter()
        .map(move |line| format!("{color}{line}{RESET}"))
}

/// Counts what the note holds, then points to it.
fn footer_lines(
    sources: &[(&str, &AnalysisResult)],
    note: &std::path::Path,
    lang: &Lang,
) -> Vec<String> {
    let sessions: Vec<_> = sources.iter().flat_map(|(_, a)| &a.sessions).collect();
    let counts = text::day_counts(
        sessions.len(),
        sessions.iter().map(|s| s.decisions.len()).sum(),
        sessions.iter().map(|s| s.corrections.len()).sum(),
        sessions
            .iter()
            .map(|s| crate::output::shown_til(s).count())
            .sum(),
        lang,
    );
    // The path is never wrapped, so it can be copied as one piece.
    vec![
        String::new(),
        format!("  {counts}"),
        format!("  {}", text::full_note(&note.display(), lang)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wrap_text_keeps_indent_and_width_for_korean() {
        let lines = wrap_text("가나다 라마바 사아자", "  - ", "    ", 17);
        assert_eq!(lines, vec!["  - 가나다 라마바", "    사아자"]);
        assert!(lines.iter().all(|l| unicode_display_width(l) <= 17));
    }

    #[test]
    fn test_wrap_text_breaks_word_longer_than_line() {
        assert_eq!(
            wrap_text("ab /very/long/path", "- ", "  ", 8),
            vec!["- ab", "  /very/", "  long/p", "  ath"]
        );
    }

    #[test]
    fn test_wrap_text_keeps_paragraphs_and_drops_control_characters() {
        assert_eq!(
            wrap_text("one\n\ntwo \x1b[31mred", "- ", "  ", 40),
            vec!["- one", "  two [31mred"]
        );
    }

    #[test]
    fn test_wrap_text_survives_terminal_narrower_than_indent() {
        assert_eq!(
            wrap_text("가나", "    ", "    ", 2),
            vec!["    가", "    나"]
        );
        assert!(wrap_text(" \n ", "- ", "  ", 40).is_empty());
    }

    fn analysis(sessions: serde_json::Value) -> AnalysisResult {
        serde_json::from_value(serde_json::json!({ "sessions": sessions })).unwrap()
    }

    /// Joined lines without color codes, so tests read like the screen.
    fn screen(lines: Vec<String>) -> String {
        console::strip_ansi_codes(&lines.join("\n")).into_owned()
    }

    fn busy_day() -> AnalysisResult {
        let til = serde_json::json!({"title":"t","detail":"d"});
        let mut day = analysis(serde_json::json!([{
            "session_id": "s1",
            "task_title": {"text": "로그인 수정"},
            "work_summary": "세션 요약 문장",
            "decisions": [{"what": "JWT 사용", "why": ""}],
            "curiosities": [], "corrections": [],
            "questions": [
                {"question": "만료 시간은?"},
                {"question": "답을 들은 질문", "updates": [{"kind": "answer"}]}
            ],
            "til": [til, til, til, til]
        }]));
        day.sessions[0].project =
            crate::analyzer::retrospective::Project::from_directories(["/work/app"]);
        day
    }

    #[test]
    fn test_digest_shows_summary_and_open_questions_without_session_details() {
        let day = busy_day();
        let summary = "### app\n- 로그인을 고쳤다.\n";
        let text = screen(digest_lines(
            &[("Codex", &day)],
            Some(summary),
            &Lang::Ko,
            80,
        ));
        assert_eq!(
            text,
            "\n  오늘 한 일\n\n  app\n  - 로그인을 고쳤다.\n\n  풀리지 않은 질문\n  - 만료 시간은? (app)"
        );
    }

    #[test]
    fn test_digest_falls_back_to_sessions_when_day_summary_is_missing() {
        let mut day = busy_day();
        day.sessions[0].questions.clear();
        for missing in [None, Some(" \n")] {
            let text = screen(digest_lines(&[("Codex", &day)], missing, &Lang::En, 80));
            assert_eq!(
                text,
                "\n  Today\n\n  app\n  - 로그인 수정\n    세션 요약 문장"
            );
        }
    }

    #[test]
    fn test_digest_names_unknown_project_and_same_named_projects() {
        use crate::analyzer::retrospective::Project;
        let mut day = busy_day();
        day.sessions[0].task_title = None;
        let mut other = day.sessions[0].clone();
        other.project = Project::from_directories(["/fork/app"]);
        let mut unknown = day.sessions[0].clone();
        unknown.project = None;
        day.sessions.extend([other, unknown]);
        let text = screen(digest_lines(&[("Codex", &day)], None, &Lang::Ko, 80));
        for expected in [
            "  app (/work/app)\n",
            "  app (/fork/app)\n",
            "  프로젝트 미확인\n",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(text.contains("  - 작업 제목 미확인\n"), "{text}");
    }

    #[test]
    fn test_footer_counts_match_the_note_and_skip_zero() {
        let day = busy_day();
        let note = std::path::Path::new("/vault/2099-01-01.md");
        assert_eq!(
            screen(footer_lines(&[("Codex", &day)], note, &Lang::Ko)),
            "\n  세션 1개, 결정 1개, TIL 3개\n  전체 기록: /vault/2099-01-01.md"
        );
        assert_eq!(
            screen(footer_lines(&[("A", &day), ("B", &day)], note, &Lang::En)),
            "\n  2 sessions, 2 decisions, 6 TIL\n  Full note: /vault/2099-01-01.md"
        );
    }

    #[test]
    fn test_detail_keeps_every_item_in_one_language_within_width() {
        let mut day = busy_day();
        day.sessions[0].decisions[0].why = "세션 서버를 따로 두지 않으려고 ".repeat(5);
        day.sessions[0].corrections = serde_json::from_value(serde_json::json!([
            {"kind": "factual_error", "model_said": "틀린 말", "user_corrected": "맞는 말"}
        ]))
        .unwrap();
        let lines = detail_lines(&[("Codex", &day)], Some("### app\n- 요약"), &Lang::Ko, 60);
        for line in lines.iter().filter(|l| l.contains("세션 서버")) {
            assert!(unicode_display_width(&console::strip_ansi_codes(line)) <= 60);
        }
        let text = screen(lines);
        for expected in [
            "오늘 한 일",
            "Project: app (/work/app)",
            "▸ 로그인 수정  Codex",
            "Session: s1",
            "  주요 결정\n  - JWT 사용\n    → 세션 서버를",
            "  - 사실 오류 정정\n    AI: 틀린 말",
            "User: 맞는 말",
            "만료 시간은? (답변 및 해결 미확인)",
            "TIL: t\n    d",
            "AI 해석이며",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("Key Decisions"));
    }
}

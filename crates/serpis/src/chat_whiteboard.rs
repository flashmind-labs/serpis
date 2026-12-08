//! Whiteboard Defense: high-level ownership check of what an agent built in a chat.
//!
//! Inspired by Mitchell Hashimoto's "whiteboard defense": never line-level code trivia, always
//! the decisions and failure modes you must own to ship customer-facing work ("why X instead of
//! Y?", "what happens if an actor behaves maliciously?", "what data structure and why?", "where
//! does this fail?").
//!
//! Runs either in the same chat (keeps the prompt cache warm, remembers rejected alternatives,
//! works on local and remote chats) or in a fresh read-only examiner chat (optionally on another
//! vendor's model to eliminate author blind spots). Both ground questions in the real `git diff`.
//!
//! Triggered on demand (Defend on a report, `chat-whiteboard`, or `/skill:whiteboard`), or
//! offered via a non-blocking checkpoint nudge when a finished report touches sensitive domains,
//! follows enough code edits/files, or is flagged by the agent with `**Whiteboard:** <reason>`.
//! PoC mode silences nudges per chat.

use std::collections::HashSet;

use serde_json::{Value, json};
use serpis_ai::AssistantContent;
use serpis_proto::Entry;

use crate::buffer::BufferId;
use crate::buffers::chat::ChatBuffer;
use crate::editor::Editor;
use crate::theme::Face;

/// Custom session entry key storing per-chat whiteboard state (PoC mode, dismissed nudges,
/// started/ended defenses, fresh-examiner links, and applied/dismissed changes). Kept in the
/// session file so it survives restarts and remote chats.
pub const ENTRY: &str = "serpis-whiteboard";

/// Built-in high-risk domains checked against touched file paths and report text when
/// `chat-whiteboard-nudge` is `"auto"`.
const BUILTIN_SENSITIVE: &[(&str, &[&str])] = &[
    ("auth", &["auth", "oauth", "jwt", "session", "acl", "rbac", "permission", "login", "passwd", "password"]),
    ("crypto", &["crypto", "secret", "token", "cipher", "tls", "cert", "hmac", "signing"]),
    ("migrations/data", &["migration", "migrate", "schema", ".sql", "postgres", "sqlite", "mysql", "database", "/db/"]),
    ("concurrency", &["lock", "mutex", "rwlock", "atomic", "queue", "worker", "race", "concurren", "semaphore", "deadlock"]),
    ("payments", &["billing", "payment", "stripe", "checkout", "invoice", "ledger"]),
    ("exec/sandbox", &["sandbox", "shell", "ssh", "policy", "firewall", "proxy"]),
];

/// How the agent conducts the defense.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Direct colleague-at-a-whiteboard check: crisp verdict, then next question.
    #[default]
    Defense,
    /// Guided tutor: gives a focused hint / follow-up probe on gaps before revealing the answer.
    Socratic,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Defense => "defense",
            Mode::Socratic => "socratic",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Defense => "Defense",
            Mode::Socratic => "Socratic",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "defense" | "whiteboard" | "direct" => Some(Mode::Defense),
            "socratic" | "tutor" | "guided" => Some(Mode::Socratic),
            _ => None,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Mode::Defense => Mode::Socratic,
            Mode::Socratic => Mode::Defense,
        }
    }
}

/// How the person's answer to a question was assessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Solid,
    Partial,
    Gap,
    /// What the person expected differs from what the code does: a spec/behavior mismatch.
    Misaligned,
    Explained,
}

impl Verdict {
    pub fn name(self) -> &'static str {
        match self {
            Verdict::Solid => "solid",
            Verdict::Partial => "partial",
            Verdict::Gap => "gap",
            Verdict::Misaligned => "misaligned",
            Verdict::Explained => "explained",
        }
    }

    pub fn badge(self) -> (&'static str, Face) {
        match self {
            Verdict::Solid => ("SOLID", Face::BadgeGood),
            Verdict::Partial => ("PARTIAL", Face::BadgeWarn),
            Verdict::Gap => ("GAP", Face::BadgeWarn),
            Verdict::Misaligned => ("MISALIGNED", Face::BadgeBad),
            Verdict::Explained => ("EXPLAINED", Face::Meta),
        }
    }

    pub fn mark(self) -> (&'static str, Face) {
        match self {
            Verdict::Solid => ("✓", Face::ToolOk),
            Verdict::Partial => ("~", Face::MetaWarn),
            Verdict::Gap => ("!", Face::Warning),
            Verdict::Misaligned => ("✗", Face::ToolError),
            Verdict::Explained => ("○", Face::Meta),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let lower = s.trim().to_lowercase();
        let word = lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').next().unwrap_or("");
        match word {
            "solid" | "strong" | "correct" | "accurate" | "good" | "clear" => Some(Verdict::Solid),
            "partial" | "partly" | "close" | "mostly" => Some(Verdict::Partial),
            "gap" | "missed" | "missing" | "unclear" | "incorrect" => Some(Verdict::Gap),
            "misaligned" | "mismatch" | "diverged" | "conflict" => Some(Verdict::Misaligned),
            "explained" | "skipped" | "skip" | "reviewed" => Some(Verdict::Explained),
            _ => None,
        }
    }
}

/// Final outcome of a Whiteboard Defense.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ready,
    NeedsReview,
    ChangesWanted,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Ready => "ready",
            Outcome::NeedsReview => "needs_review",
            Outcome::ChangesWanted => "changes_wanted",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Outcome::Ready => "Ready",
            Outcome::NeedsReview => "Needs review",
            Outcome::ChangesWanted => "Changes wanted",
        }
    }

    pub fn badge(self) -> (&'static str, Face) {
        match self {
            Outcome::Ready => ("Ready", Face::BadgeGood),
            Outcome::NeedsReview => ("Needs review", Face::BadgeWarn),
            Outcome::ChangesWanted => ("Changes wanted", Face::BadgeBad),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let lower = s.trim().trim_matches('*').trim().to_lowercase();
        if lower.starts_with("changes wanted") || lower.starts_with("changes requested") || lower.starts_with("misaligned") || lower.starts_with("not ready") {
            Some(Outcome::ChangesWanted)
        } else if lower.starts_with("needs review") || lower.starts_with("partly ready") || lower.starts_with("partial") || lower.starts_with("gaps") {
            Some(Outcome::NeedsReview)
        } else if lower.starts_with("ready") || lower.starts_with("solid") || lower.starts_with("passed") || lower.starts_with("clear") {
            Some(Outcome::Ready)
        } else {
            None
        }
    }
}

/// One question posed by the agent during a Whiteboard Defense.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub index: usize,
    pub total: usize,
    pub topic: String,
    pub body: String,
}

/// Assessment of the person's previous answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub verdict: Verdict,
    pub note: String,
}

/// Final wrap-up of a Whiteboard Defense.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub outcome: Outcome,
    pub headline: String,
    pub sections: Vec<(String, String)>,
}

impl Summary {
    /// Bullet items under `## Changes wanted`, if any.
    pub fn changes_wanted(&self) -> Vec<String> {
        self.sections
            .iter()
            .find(|(t, _)| t.eq_ignore_ascii_case("changes wanted"))
            .map(|(_, body)| extract_bullets(body))
            .unwrap_or_default()
    }
}

/// A parsed Whiteboard Defense assistant turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Turn {
    pub assessment: Option<Assessment>,
    pub question: Option<Question>,
    pub summary: Option<Summary>,
    /// Any prose outside the parsed verdict / question / summary blocks.
    pub extra: String,
}

/// Setup form open in the composer before starting a defense.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    /// The report entry being defended (None: the whole session so far).
    pub entry: Option<usize>,
    pub mode: Mode,
    pub questions: usize,
    /// Run in a fresh read-only examiner chat (optionally another vendor's model) instead of
    /// this chat.
    pub fresh: bool,
    /// Model for a fresh examiner (`provider/id`); None uses this chat's model.
    pub model: Option<String>,
}

/// Options for starting a defense immediately (from commands/Lua or the form).
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub entry: Option<usize>,
    pub mode: Option<Mode>,
    pub questions: Option<usize>,
    pub focus: String,
    pub fresh: bool,
    pub model: Option<String>,
}

/// A defense currently in progress in this chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Active {
    pub entry: Option<usize>,
    pub started_at: usize,
    pub mode: Mode,
    pub total: usize,
    pub current: Option<Question>,
    pub verdicts: Vec<(String, Verdict)>,
    pub last_assessment: Option<Assessment>,
}

/// A completed defense in this chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completed {
    pub report_entry: Option<usize>,
    pub summary_entry: usize,
    pub outcome: Outcome,
    pub verdicts: Vec<(String, Verdict)>,
    pub changes_wanted: Vec<String>,
}

/// A fresh-examiner defense launched from this chat into a separate `*whiteboard*` chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshRun {
    pub report_entry: Option<usize>,
    pub examiner: String,
    pub model: Option<String>,
    pub mode: Mode,
    pub questions: usize,
    pub outcome: Option<Outcome>,
}

/// In a fresh examiner chat: the author chat it was launched from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceChat {
    pub chat: String,
    pub entry: Option<usize>,
}

/// Actionable `## Changes wanted` items from the latest finished defense, waiting for one-click
/// handoff (either applied here or sent back to the author chat).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingChanges {
    pub summary_entry: usize,
    pub items: Vec<String>,
    /// Set when this is a fresh examiner chat: send the changes back to this author chat.
    pub author_chat: Option<String>,
}

/// A non-blocking checkpoint nudge offering a Whiteboard Defense on a finished report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nudge {
    pub entry: usize,
    pub reason: String,
    pub agent_suggested: bool,
    pub edits: usize,
    pub files: usize,
    pub tools: usize,
    pub sensitive: Vec<String>,
}

/// Computed Whiteboard Defense state for a chat.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub poc: bool,
    pub active: Option<Active>,
    pub completed: Vec<Completed>,
    pub fresh_runs: Vec<FreshRun>,
    pub source: Option<SourceChat>,
    pub pending_changes: Option<PendingChanges>,
    pub nudge: Option<Nudge>,
}

impl State {
    /// Latest completed defense outcome targeting report `entry` (in-chat or fresh examiner).
    pub fn outcome_for(&self, entry: usize) -> Option<Outcome> {
        let in_chat = self.completed.iter().rev().find(|c| c.report_entry == Some(entry)).map(|c| c.outcome);
        let fresh = self.fresh_runs.iter().rev().find(|r| r.report_entry == Some(entry)).and_then(|r| r.outcome);
        fresh.or(in_chat)
    }

    /// Latest fresh examiner launched for report `entry`, if any.
    pub fn fresh_for(&self, entry: usize) -> Option<&FreshRun> {
        self.fresh_runs.iter().rev().find(|r| r.report_entry == Some(entry))
    }
}

// ---------------------------------------------------------------------------------------------
// Parsing reports and whiteboard turns
// ---------------------------------------------------------------------------------------------

/// Extract an agent-emitted `**Whiteboard:** <reason>` (or `Whiteboard: <reason>`) line from a
/// report, returning the trimmed one-line reason.
pub fn report_flag(text: &str) -> Option<String> {
    for line in text.lines() {
        let t = line.trim();
        let stripped = t.strip_prefix("> ").unwrap_or(t).trim();
        let plain = stripped.trim_start_matches("**");
        let lower = plain.to_lowercase();
        if let Some(rest) = lower.strip_prefix("whiteboard") {
            let after = &plain["whiteboard".len()..];
            let after = after.trim_start_matches("**");
            if let Some(reason) = after.strip_prefix(':').or_else(|| after.strip_prefix(" —")).or_else(|| after.strip_prefix(" -")) {
                let reason = reason.trim().trim_start_matches("**").trim_end_matches("**").trim();
                if !reason.is_empty() && !rest.starts_with(" defense") {
                    return Some(reason.to_string());
                }
            }
        }
    }
    None
}

/// Extract top-level list items (`- `, `* `, `1. `, `1) `) from a markdown section body.
fn extract_bullets(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let top = !line.starts_with(' ') && !line.starts_with('\t');
        if top {
            let digits = t.chars().take_while(char::is_ascii_digit).count();
            let numbered = (digits > 0).then(|| t[digits..].strip_prefix(". ").or_else(|| t[digits..].strip_prefix(") "))).flatten();
            if let Some(rest) = numbered.or_else(|| t.strip_prefix("- ")).or_else(|| t.strip_prefix("* ")) {
                let item = rest.trim();
                if !item.is_empty() && !item.eq_ignore_ascii_case("none") && !item.eq_ignore_ascii_case("none.") {
                    out.push(item.to_string());
                }
                continue;
            }
        }
        if let Some(last) = out.last_mut() {
            last.push(' ');
            last.push_str(t);
        }
    }
    out
}

/// Parse a `## Whiteboard N/M · Topic` (or `### Whiteboard N/M — Topic`, `## Whiteboard N of M: Topic`)
/// heading line. Returns `(index, total, topic)`.
fn parse_question_heading(line: &str) -> Option<(usize, usize, String)> {
    let t = line.trim();
    let rest = t.strip_prefix("## ").or_else(|| t.strip_prefix("### "))?.trim();
    let lower = rest.to_lowercase();
    if !lower.starts_with("whiteboard") {
        return None;
    }
    let after = rest["whiteboard".len()..].trim();
    // Don't confuse `## Whiteboard Defense: Ready` with a question heading.
    if after.to_lowercase().starts_with("defense") {
        return None;
    }
    let after = after.strip_prefix("Question").or_else(|| after.strip_prefix("question")).unwrap_or(after).trim();
    let after = after.strip_prefix('#').unwrap_or(after).trim();
    fn digits(s: &str) -> Option<(usize, &str)> {
        let len = s.chars().take_while(char::is_ascii_digit).count();
        if len == 0 {
            return None;
        }
        let n = s[..len].parse::<usize>().ok()?;
        Some((n, &s[len..]))
    }
    let (index, rem) = digits(after)?;
    let rem = rem.trim_start();
    let (total, rem) = if let Some(r) = rem.strip_prefix('/') {
        digits(r.trim_start())?
    } else if let Some(r) = rem.strip_prefix("of ").or_else(|| rem.strip_prefix("OF ")) {
        digits(r.trim_start())?
    } else {
        (0, rem)
    };
    let topic = rem
        .trim_start()
        .trim_start_matches(['·', '—', '–', '-', ':', '|'])
        .trim()
        .to_string();
    let topic = if topic.is_empty() { "Design".into() } else { topic };
    Some((index, total, topic))
}

/// Parse a `## Whiteboard Defense: <Outcome>` heading line.
fn parse_summary_heading(line: &str) -> Option<Outcome> {
    let t = line.trim();
    let rest = t.strip_prefix("## ").or_else(|| t.strip_prefix("### "))?.trim();
    let lower = rest.to_lowercase();
    let after = if lower.starts_with("whiteboard defense") {
        &rest["whiteboard defense".len()..]
    } else {
        return None;
    };
    let after = after.trim().trim_start_matches([':', '—', '–', '-', '·']).trim();
    Outcome::parse(after)
}

/// Parse a `**Verdict:** <Word> — <note>` line.
fn parse_verdict_line(line: &str) -> Option<Assessment> {
    let t = line.trim();
    let plain = t.trim_start_matches("**");
    if !plain.to_lowercase().starts_with("verdict") {
        return None;
    }
    let after = &plain["verdict".len()..];
    let after = after.trim_start_matches("**").trim_start();
    let after = after.strip_prefix(':')?.trim_start().trim_start_matches("**").trim_start();
    let verdict = Verdict::parse(after)?;
    let word_len = after.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').map(char::len_utf8).sum::<usize>();
    let note = after[word_len..]
        .trim_start_matches("**")
        .trim_start()
        .trim_start_matches(['—', '–', '-', ':', '·'])
        .trim()
        .to_string();
    Some(Assessment { verdict, note })
}

/// Parse an assistant message as a Whiteboard Defense turn (verdict, question, summary, or a
/// combination). Returns `None` for ordinary chat messages and normal task reports.
pub fn parse_turn(text: &str) -> Option<Turn> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut assessment: Option<Assessment> = None;
    let mut verdict_idx: Option<usize> = None;
    let mut question_start: Option<(usize, usize, usize, String)> = None;
    let mut summary_start: Option<(usize, Outcome)> = None;

    for (i, line) in lines.iter().enumerate() {
        if assessment.is_none()
            && question_start.is_none()
            && summary_start.is_none()
            && let Some(a) = parse_verdict_line(line)
        {
            assessment = Some(a);
            verdict_idx = Some(i);
            continue;
        }
        if summary_start.is_none()
            && let Some(outcome) = parse_summary_heading(line)
        {
            summary_start = Some((i, outcome));
            continue;
        }
        if question_start.is_none()
            && summary_start.is_none()
            && let Some((index, total, topic)) = parse_question_heading(line)
        {
            question_start = Some((i, index, total, topic));
        }
    }

    if assessment.is_none() && question_start.is_none() && summary_start.is_none() {
        return None;
    }

    let first_block = [question_start.as_ref().map(|q| q.0), summary_start.map(|s| s.0)].into_iter().flatten().min().unwrap_or(lines.len());
    let extra = if let Some(vi) = verdict_idx {
        let before = lines[..vi].join("\n").trim().to_string();
        let between = if vi + 1 < first_block { lines[vi + 1..first_block].join("\n").trim().to_string() } else { String::new() };
        [before, between].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n")
    } else if first_block > 0 {
        lines[..first_block].join("\n").trim().to_string()
    } else {
        String::new()
    };

    let question = question_start.map(|(start, index, total, topic)| {
        let end = summary_start.map(|(s, _)| s).unwrap_or(lines.len());
        let body = lines[start + 1..end].join("\n").trim().to_string();
        Question { index, total, topic, body }
    });

    let summary = summary_start.map(|(start, outcome)| {
        let rest = lines[start + 1..].join("\n");
        let rest = rest.trim();
        let (headline, body) = match rest.find("\n## ") {
            Some(pos) => (rest[..pos].trim().to_string(), &rest[pos + 1..]),
            None if rest.starts_with("## ") => (String::new(), rest),
            None => (rest.to_string(), ""),
        };
        let sections = if body.is_empty() {
            Vec::new()
        } else {
            body.split("\n## ")
                .map(|part| {
                    let part = part.strip_prefix("## ").unwrap_or(part);
                    let (title, content) = part.split_once('\n').unwrap_or((part, ""));
                    (title.trim().to_string(), content.trim().to_string())
                })
                .filter(|(t, _)| !t.is_empty())
                .collect()
        };
        Summary { outcome, headline, sections }
    });

    Some(Turn { assessment, question, summary, extra })
}

/// Verdict mark for a bullet under `## Covered` (e.g. `- **Tradeoff:** Solid — ...`).
pub fn verdict_mark(text: &str) -> Option<(&'static str, Face)> {
    let after = text.split_once(':').map_or(text, |(_, r)| r).trim();
    Verdict::parse(after).map(Verdict::mark)
}

// ---------------------------------------------------------------------------------------------
// Prompts sent to the agent
// ---------------------------------------------------------------------------------------------

/// Build the message that starts an in-chat Whiteboard Defense via `/skill:<skill>`.
pub fn start_prompt(skill: &str, opts: &Options, report_opening: Option<&str>) -> String {
    let mode = opts.mode.unwrap_or_default();
    let count = opts.questions.unwrap_or(4).clamp(1, 10);
    let scope = match report_opening.filter(|s| !s.is_empty()) {
        Some(open) => format!("Focus on the work in your report starting \"{open}\" and the decisions behind it."),
        None => "Focus on the work we have done so far in this session and the decisions behind it.".into(),
    };
    let mode_line = match mode {
        Mode::Defense => "Mode: defense (direct colleague-at-a-whiteboard check; crisp verdict, then next question).",
        Mode::Socratic => "Mode: socratic (guided tutor; on a partial answer or gap, give one focused hint or probe before revealing the full answer).",
    };
    let mut out = format!(
        "/skill:{skill} Start a Whiteboard Defense with {count} questions.\n\n{mode_line}\n{scope}\nFirst inspect the actual diff on disk (`git diff HEAD` or recent commits) so your questions are grounded in the real code, not just memory.\n\nAsk question 1 now."
    );
    let focus = opts.focus.trim();
    if !focus.is_empty() {
        out.push_str(&format!("\n\nExtra focus from me: {focus}"));
    }
    out
}

/// Build the message that starts a fresh read-only examiner Whiteboard Defense in a separate chat.
pub fn fresh_prompt(skill: &str, opts: &Options, report: Option<&str>) -> String {
    let mode = opts.mode.unwrap_or_default();
    let count = opts.questions.unwrap_or(4).clamp(1, 10);
    let mode_line = match mode {
        Mode::Defense => "Mode: defense (direct colleague-at-a-whiteboard check; crisp verdict, then next question).",
        Mode::Socratic => "Mode: socratic (guided tutor; on a partial answer or gap, give one focused hint or probe before revealing the full answer).",
    };
    let mut out = format!(
        "/skill:{skill} You are a **fresh examiner** running a read-only Whiteboard Defense with {count} questions.\n\n{mode_line}\nAnother agent wrote the changes in this checkout. Do not modify any files. First inspect `git diff HEAD` (and `git status --short` or recent commits if changes are already committed) and read the relevant code yourself so you catch blind spots the author missed.\n"
    );
    if let Some(r) = report.map(str::trim).filter(|r| !r.is_empty()) {
        out.push_str(&format!("\n<report>\n{r}\n</report>\n"));
    }
    let focus = opts.focus.trim();
    if !focus.is_empty() {
        out.push_str(&format!("\nExtra focus from me: {focus}\n"));
    }
    out.push_str("\nAsk question 1 now.");
    out
}

pub fn explain_prompt(q: Option<&Question>) -> String {
    match q {
        Some(q) => format!(
            "Explain question {}/{} ({}) clearly in 2–3 sentences, mark its verdict as `Explained`, and move on to the next question (or the final summary if that was the last one).",
            q.index,
            q.total.max(q.index),
            q.topic
        ),
        None => "Explain this clearly in 2–3 sentences, mark its verdict as `Explained`, and move on to the next question.".into(),
    }
}

pub fn skip_prompt(q: Option<&Question>) -> String {
    match q {
        Some(q) => format!(
            "Skip question {}/{} ({}), mark it `Explained` in one line, and ask the next question (or give the final summary if that was the last one).",
            q.index,
            q.total.max(q.index),
            q.topic
        ),
        None => "Skip this question and move on to the next one.".into(),
    }
}

pub fn change_prompt(note: &str) -> String {
    let note = note.trim();
    if note.is_empty() {
        "That behavior is not what I want — let's change the code to match what I expected, then continue (or wrap up) the Whiteboard Defense.".into()
    } else {
        format!("That behavior is not what I want — change the code so that: {note}\n\nThen continue (or wrap up) the Whiteboard Defense.")
    }
}

pub fn apply_changes_prompt(items: &[String]) -> String {
    let mut out = String::from("From the Whiteboard Defense, please make these changes to the code:\n");
    for item in items {
        out.push_str(&format!("\n- {item}"));
    }
    out
}

pub fn end_prompt() -> String {
    "End the Whiteboard Defense here and write the final `## Whiteboard Defense:` summary based on what we covered so far.".into()
}

// ---------------------------------------------------------------------------------------------
// Complexity & risk heuristic + session state analysis
// ---------------------------------------------------------------------------------------------

fn is_edit_tool(name: &str) -> bool {
    let lower = name.to_lowercase();
    matches!(
        lower.as_str(),
        "edit" | "write" | "multiedit" | "edit_file" | "write_file" | "write_to_file" | "replace_file_content" | "multi_replace_file_content" | "apply_patch" | "notebookedit"
    ) || lower.ends_with("__edit")
        || lower.ends_with("__write")
}

/// Extract file path(s) touched by an edit/write/patch tool call's arguments.
fn extract_tool_paths(args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["path", "file_path", "file", "TargetFile", "filename"] {
        if let Some(p) = args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            out.push(p.to_string());
        }
    }
    if let Some(arr) = args.get("paths").and_then(Value::as_array) {
        for v in arr {
            if let Some(p) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(p.to_string());
            }
        }
    }
    // apply_patch / diff payloads.
    for key in ["patch", "input", "raw"] {
        if let Some(text) = args.get(key).and_then(Value::as_str) {
            for line in text.lines() {
                let p = line
                    .strip_prefix("*** Update File: ")
                    .or_else(|| line.strip_prefix("*** Add File: "))
                    .or_else(|| line.strip_prefix("*** Delete File: "))
                    .or_else(|| line.strip_prefix("+++ b/"));
                if let Some(p) = p.map(str::trim).filter(|s| !s.is_empty()) {
                    out.push(p.to_string());
                }
            }
        }
    }
    out
}

/// Match sensitive domains against touched file paths and report text.
/// If `custom_patterns` is non-empty, those strings are also checked as domain tags.
fn detect_sensitive(paths: &[String], report: &str, custom_patterns: &[String]) -> Vec<String> {
    let mut haystack = String::new();
    for p in paths {
        haystack.push_str(&p.to_lowercase());
        haystack.push('\n');
    }
    let report_lower = report.to_lowercase();
    let mut found = Vec::new();
    for (label, needles) in BUILTIN_SENSITIVE {
        // File path match is strong; report text match requires a word-ish boundary (checked via
        // substring on path or distinct token in report).
        let in_path = needles.iter().any(|n| haystack.contains(n));
        let in_report = !in_path
            && needles.iter().any(|n| {
                if n.starts_with('.') || n.starts_with('/') {
                    report_lower.contains(n)
                } else {
                    report_lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w.starts_with(n))
                }
            });
        if in_path || in_report {
            found.push((*label).to_string());
        }
    }
    for pat in custom_patterns {
        let p = pat.trim().to_lowercase();
        if p.is_empty() {
            continue;
        }
        if (haystack.contains(&p) || report_lower.contains(&p)) && !found.iter().any(|f| f.eq_ignore_ascii_case(&p)) {
            found.push(pat.trim().to_string());
        }
    }
    found
}

fn assistant_text(e: &Entry) -> Option<String> {
    let Entry::Assistant { blocks, .. } = e else { return None };
    let mut parts = Vec::new();
    for b in blocks {
        if let AssistantContent::Text { text, .. } = b
            && !text.trim().is_empty()
        {
            parts.push(text.as_str());
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// True when assistant entry `ei` ends a run (not streaming, no tool calls, and not immediately
/// followed by a tool entry before the next user prompt).
fn is_finished_reply(entries: &[Entry], ei: usize, running: bool) -> bool {
    let Entry::Assistant { blocks, streaming, .. } = &entries[ei] else { return false };
    if *streaming {
        return false;
    }
    if blocks.iter().any(|b| matches!(b, AssistantContent::ToolCall(_))) {
        return false;
    }
    for next in &entries[ei + 1..] {
        match next {
            Entry::Tool { .. } => return false,
            Entry::Assistant { .. } => return false,
            Entry::User { queued: false, .. } | Entry::Info { tone: serpis_proto::Tone::OwnTurn, .. } => return true,
            _ => {}
        }
    }
    !running
}

fn count_section_items(report: &str, heading: &str) -> usize {
    let mut in_section = false;
    let mut count = 0;
    for line in report.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            in_section = h.trim().eq_ignore_ascii_case(heading);
            continue;
        }
        if !in_section || line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let t = line.trim();
        let digits = t.chars().take_while(char::is_ascii_digit).count();
        let numbered = digits > 0 && (t[digits..].starts_with(". ") || t[digits..].starts_with(") "));
        if numbered || t.starts_with("- ") || t.starts_with("* ") {
            count += 1;
        }
    }
    count
}

#[derive(Debug, Clone)]
struct StartMark {
    at: usize,
    entry: Option<usize>,
    mode: Mode,
    questions: usize,
}

/// Analyze a chat's transcript + custom session entries to derive:
/// - whether PoC mode is on
/// - any active in-progress defense (auto-closed if abandoned for new tasks/reports)
/// - all completed defenses (in-chat or fresh examiners)
/// - any pending `## Changes wanted` ready for one-click handoff
/// - whether a non-blocking checkpoint nudge should be shown on the latest report
#[allow(clippy::too_many_arguments)]
pub fn analyze(
    entries: &[Entry],
    custom: &[(String, Value)],
    reports: &[(usize, String)],
    running: bool,
    enabled: bool,
    nudge_mode: &str,
    threshold: usize,
    sensitive_extra: &[String],
) -> State {
    let mut poc = false;
    let mut dismissed: HashSet<usize> = HashSet::new();
    let mut resolved_changes: HashSet<usize> = HashSet::new();
    let mut starts: Vec<StartMark> = Vec::new();
    let mut ended_at: Option<usize> = None;
    let mut fresh_runs: Vec<FreshRun> = Vec::new();
    let mut source: Option<SourceChat> = None;

    for (k, v) in custom {
        if k != ENTRY {
            continue;
        }
        match v["kind"].as_str().unwrap_or("") {
            "poc" => poc = v["on"].as_bool().unwrap_or(false),
            "dismiss" => {
                if let Some(e) = v["entry"].as_u64() {
                    dismissed.insert(e as usize);
                }
            }
            "dismiss_changes" | "applied_changes" => {
                if let Some(e) = v["summary_entry"].as_u64() {
                    resolved_changes.insert(e as usize);
                }
            }
            "started" => {
                let at = v["at"].as_u64().unwrap_or(0) as usize;
                let entry = v["entry"].as_u64().map(|e| e as usize);
                let mode = v["mode"].as_str().and_then(Mode::parse).unwrap_or_default();
                let questions = v["questions"].as_u64().unwrap_or(4) as usize;
                starts.push(StartMark { at, entry, mode, questions });
            }
            "ended" => {
                let at = v["at"].as_u64().unwrap_or(0) as usize;
                ended_at = Some(ended_at.map_or(at, |prev| prev.max(at)));
            }
            "fresh" => {
                let examiner = v["examiner"].as_str().unwrap_or("").to_string();
                if !examiner.is_empty() {
                    fresh_runs.push(FreshRun {
                        report_entry: v["entry"].as_u64().map(|e| e as usize),
                        examiner,
                        model: v["model"].as_str().map(str::to_string),
                        mode: v["mode"].as_str().and_then(Mode::parse).unwrap_or_default(),
                        questions: v["questions"].as_u64().unwrap_or(4) as usize,
                        outcome: None,
                    });
                }
            }
            "fresh_done" => {
                let examiner = v["examiner"].as_str().unwrap_or("");
                let outcome = v["outcome"].as_str().and_then(Outcome::parse);
                if let Some(run) = fresh_runs.iter_mut().rev().find(|r| r.examiner == examiner) {
                    run.outcome = outcome;
                }
            }
            "source" => {
                let chat = v["chat"].as_str().unwrap_or("").to_string();
                if !chat.is_empty() {
                    source = Some(SourceChat { chat, entry: v["entry"].as_u64().map(|e| e as usize) });
                }
            }
            _ => {}
        }
    }

    let mut completed: Vec<Completed> = Vec::new();
    let mut active: Option<Active> = None;
    let mut non_wb_turns: usize = 0;

    let mut start_iter = starts.iter().peekable();
    let mut last_defense_end_entry: usize = 0;

    for (ei, e) in entries.iter().enumerate() {
        while let Some(s) = start_iter.peek() {
            if s.at <= ei {
                if ended_at.is_none_or(|end| s.at >= end) {
                    active = Some(Active {
                        entry: s.entry,
                        started_at: s.at,
                        mode: s.mode,
                        total: s.questions,
                        current: None,
                        verdicts: Vec::new(),
                        last_assessment: None,
                    });
                    non_wb_turns = 0;
                }
                start_iter.next();
            } else {
                break;
            }
        }
        if let Some(end) = ended_at
            && ei >= end
            && active.as_ref().is_some_and(|a| a.started_at < end)
        {
            last_defense_end_entry = last_defense_end_entry.max(end);
            active = None;
            non_wb_turns = 0;
        }

        let Some(text) = assistant_text(e) else { continue };
        let Some(turn) = parse_turn(&text) else {
            // Abandonment detection: if an active defense is open and the agent produces a new
            // shaped task report or two consecutive finished non-whiteboard replies, close it
            // automatically so the composer bar never gets stuck.
            if active.is_some() && is_finished_reply(entries, ei, running) {
                if crate::buffers::chat::shaped_report(&text).is_some() {
                    active = None;
                    non_wb_turns = 0;
                } else {
                    non_wb_turns += 1;
                    if non_wb_turns >= 2 {
                        last_defense_end_entry = last_defense_end_entry.max(ei);
                        active = None;
                        non_wb_turns = 0;
                    }
                }
            }
            continue;
        };

        non_wb_turns = 0;
        if active.is_none() {
            let report_entry = reports.iter().rev().find(|(re, _)| *re < ei).map(|(re, _)| *re);
            let total = turn.question.as_ref().map(|q| q.total).filter(|t| *t > 0).unwrap_or(4);
            active = Some(Active {
                entry: report_entry,
                started_at: ei,
                mode: Mode::Defense,
                total,
                current: None,
                verdicts: Vec::new(),
                last_assessment: None,
            });
        }

        if let Some(a) = active.as_mut() {
            if let Some(assess) = &turn.assessment {
                let topic = a.current.as_ref().map(|q| q.topic.clone()).unwrap_or_else(|| format!("Q{}", a.verdicts.len() + 1));
                a.verdicts.push((topic, assess.verdict));
                a.last_assessment = Some(assess.clone());
            }
            if let Some(q) = &turn.question {
                if q.total > 0 {
                    a.total = q.total;
                }
                a.current = Some(q.clone());
            }
            if let Some(sum) = &turn.summary {
                let done = Completed {
                    report_entry: a.entry,
                    summary_entry: ei,
                    outcome: sum.outcome,
                    verdicts: a.verdicts.clone(),
                    changes_wanted: sum.changes_wanted(),
                };
                completed.push(done);
                last_defense_end_entry = last_defense_end_entry.max(ei);
                active = None;
            }
        }
    }

    for s in start_iter {
        if ended_at.is_none_or(|end| s.at >= end) {
            active = Some(Active {
                entry: s.entry,
                started_at: s.at,
                mode: s.mode,
                total: s.questions,
                current: None,
                verdicts: Vec::new(),
                last_assessment: None,
            });
        }
    }
    if let Some(end) = ended_at
        && active.as_ref().is_some_and(|a| a.started_at < end)
    {
        last_defense_end_entry = last_defense_end_entry.max(end);
        active = None;
    }

    // Pending `## Changes wanted` handoff from the latest completed defense (only when idle,
    // no newer user message after the summary, and not yet applied/dismissed).
    let pending_changes = if enabled && !running && active.is_none() {
        completed.last().and_then(|c| {
            if c.changes_wanted.is_empty() || resolved_changes.contains(&c.summary_entry) {
                return None;
            }
            let newer_user = entries.iter().skip(c.summary_entry + 1).any(|e| matches!(e, Entry::User { .. }));
            if newer_user {
                return None;
            }
            Some(PendingChanges {
                summary_entry: c.summary_entry,
                items: c.changes_wanted.clone(),
                author_chat: source.as_ref().map(|s| s.chat.clone()),
            })
        })
    } else {
        None
    };

    // Checkpoint nudge: only when enabled, idle, not in PoC mode, not a fresh examiner itself,
    // no active defense, and nudge_mode != "off".
    let nudge = if enabled && !running && !poc && source.is_none() && active.is_none() && nudge_mode != "off" {
        reports.last().and_then(|(re, text)| {
            let re = *re;
            let already_defended = re <= last_defense_end_entry
                || completed.iter().any(|c| c.report_entry == Some(re))
                || fresh_runs.iter().any(|r| r.report_entry == Some(re));
            if dismissed.contains(&re) || already_defended {
                return None;
            }
            let since = last_defense_end_entry;
            let mut edits = 0usize;
            let mut tools = 0usize;
            let mut touched: Vec<String> = Vec::new();
            let mut seen_paths: HashSet<String> = HashSet::new();
            for entry in entries.iter().take(re).skip(since) {
                if let Entry::Tool { name, args, .. } = entry {
                    tools += 1;
                    if is_edit_tool(name) {
                        edits += 1;
                        for p in extract_tool_paths(args) {
                            if seen_paths.insert(p.clone()) {
                                touched.push(p);
                            }
                        }
                    }
                }
            }
            let files = touched.len();
            let sensitive = detect_sensitive(&touched, text, sensitive_extra);
            if let Some(reason) = report_flag(text) {
                return Some(Nudge { entry: re, reason, agent_suggested: true, edits, files, tools, sensitive });
            }
            if nudge_mode != "auto" {
                return None;
            }
            let threshold = threshold.max(1);
            let changed = count_section_items(text, "Changed");
            let needs_you = count_section_items(text, "Needs you");
            let file_threshold = threshold.min(3).max(2);
            let sensitive_hit = edits >= 1 && !sensitive.is_empty();
            let complex = sensitive_hit || edits >= threshold || files >= file_threshold || (tools >= threshold * 3 && changed >= 2) || (edits >= 2 && needs_you >= 1);
            if !complex {
                return None;
            }
            let reason = if sensitive_hit {
                let domains = sensitive.iter().take(2).cloned().collect::<Vec<_>>().join(" & ");
                let scope = if files > 1 {
                    format!(" ({files} files, {edits} edit{})", if edits == 1 { "" } else { "s" })
                } else {
                    format!(" ({edits} edit{})", if edits == 1 { "" } else { "s" })
                };
                format!("Touched {domains}{scope} — worth checking the tradeoffs?")
            } else {
                let mut parts = Vec::new();
                if edits > 0 {
                    if files > 1 {
                        parts.push(format!("{edits} edit{} across {files} files", if edits == 1 { "" } else { "s" }));
                    } else {
                        parts.push(format!("{edits} edit{}", if edits == 1 { "" } else { "s" }));
                    }
                }
                if changed > 0 {
                    parts.push(format!("{changed} change{}", if changed == 1 { "" } else { "s" }));
                } else if tools > 0 && edits == 0 {
                    parts.push(format!("{tools} tool steps"));
                }
                if needs_you > 0 {
                    parts.push(format!("{needs_you} decision{} for you", if needs_you == 1 { "" } else { "s" }));
                }
                format!("{} in this run — worth checking the tradeoffs?", parts.join(", "))
            };
            Some(Nudge { entry: re, reason, agent_suggested: false, edits, files, tools, sensitive })
        })
    } else {
        None
    };

    State { poc, active, completed, fresh_runs, source, pending_changes, nudge }
}

// ---------------------------------------------------------------------------------------------
// Fresh read-only examiner launch & handoff between chats
// ---------------------------------------------------------------------------------------------

/// Start a fresh read-only Whiteboard Defense in a dedicated `*whiteboard*` chat (in the same
/// checkout, optionally on another vendor's model to avoid author echo-chamber bias).
pub fn start_fresh(ed: &mut Editor, source_buf: BufferId, mut opts: Options) -> anyhow::Result<()> {
    if !ed.var_bool("chat-whiteboard") {
        anyhow::bail!("Whiteboard Defense is off (chat-whiteboard)");
    }
    let (source_chat, cwd, local, source_model, report_text, report_entry) = ed
        .with_buffer_as::<ChatBuffer, _>(source_buf, |c, ed| {
            let entry = opts.entry.or_else(|| c.reports(ed).last().map(|(e, _)| *e));
            let text = entry.and_then(|e| c.report_text(e));
            (c.chat_id(), c.state_now().cwd, c.node.local(), c.state_now().model, text, entry)
        })
        .ok_or_else(|| anyhow::anyhow!("Not a chat buffer"))?;
    if !local {
        anyhow::bail!("Fresh-agent Whiteboard Defense on a remote machine isn't supported yet; run in-chat instead");
    }
    let mode = opts.mode.or_else(|| ed.var_str("chat-whiteboard-mode").as_deref().and_then(Mode::parse)).unwrap_or_default();
    let questions = opts.questions.unwrap_or_else(|| ed.var("chat-whiteboard-questions").and_then(Value::as_u64).unwrap_or(4) as usize).clamp(1, 10);
    opts.entry = report_entry;
    opts.mode = Some(mode);
    opts.questions = Some(questions);
    let model = opts
        .model
        .clone()
        .or_else(|| ed.var_str("chat-whiteboard-fresh-model").filter(|m| !m.is_empty()))
        .or(source_model);
    let skill = ed.var_str("chat-whiteboard-skill").filter(|s| !s.is_empty()).unwrap_or_else(|| "whiteboard".into());
    let prompt = fresh_prompt(&skill, &opts, report_text.as_deref());
    let opening = report_text.as_deref().map(crate::chat_review::opening_of).unwrap_or_else(|| "session".into());

    let mut params = json!({"cwd": cwd});
    if let Some(m) = &model {
        params["model"] = json!(m);
    }
    let examiner_buf = ed.create_buffer("chat", Some("*whiteboard*"), &params)?;
    let title = format!("Whiteboard · {opening}");
    let examiner_chat = ed
        .with_buffer_as::<ChatBuffer, _>(examiner_buf, |c, ed| {
            c.append_entry(ENTRY, json!({"kind": "source", "chat": source_chat, "entry": report_entry}));
            c.append_entry(
                ENTRY,
                json!({
                    "kind": "started",
                    "at": 0,
                    "entry": report_entry,
                    "mode": mode.as_str(),
                    "questions": questions,
                }),
            );
            c.submit(ed, prompt, false);
            c.set_session_name(&title);
            c.chat_id()
        })
        .unwrap_or_default();
    if let Some(m) = ed.meta_mut(examiner_buf) {
        m.name = title;
    }
    ed.with_buffer_as::<ChatBuffer, _>(source_buf, |c, _| {
        c.append_entry(
            ENTRY,
            json!({
                "kind": "fresh",
                "entry": report_entry,
                "examiner": examiner_chat,
                "model": model,
                "mode": mode.as_str(),
                "questions": questions,
            }),
        );
    });
    ed.show_buffer(examiner_buf);
    ed.message(format!("Starting fresh Whiteboard Defense with {}…", model.as_deref().unwrap_or("the default model")));
    let hook_payload = json!({"chat": source_chat, "examiner": examiner_chat, "fresh": true, "entry": report_entry.map(|e| e + 1), "mode": mode.as_str(), "questions": questions});
    ed.run_hook("chat-whiteboard-started", &hook_payload);
    Ok(())
}

/// Propagate a fresh examiner's final outcome back to its source author chat (if open).
pub fn notify_source_done(ed: &mut Editor, source_chat: &str, examiner_chat: &str, outcome: Outcome) {
    if let Some(buf) = crate::remote::chat_buffer(ed, crate::remote::LOCAL, source_chat) {
        ed.with_buffer_as::<ChatBuffer, _>(buf, |c, _| {
            c.append_entry(ENTRY, json!({"kind": "fresh_done", "examiner": examiner_chat, "outcome": outcome.name()}));
        });
    }
}

/// Send `## Changes wanted` items from a fresh examiner chat back to its original author chat.
pub fn send_changes_to_author(ed: &mut Editor, author_chat: &str, items: &[String]) -> anyhow::Result<()> {
    let Some(buf) = crate::remote::chat_buffer(ed, crate::remote::LOCAL, author_chat) else {
        anyhow::bail!("The author's chat is closed");
    };
    let prompt = apply_changes_prompt(items);
    ed.show_buffer(buf);
    ed.with_buffer_as::<ChatBuffer, _>(buf, |c, ed| c.submit(ed, prompt, false));
    ed.message(format!("Sent {} requested change{} to the author's chat", items.len(), if items.len() == 1 { "" } else { "s" }));
    Ok(())
}

/// Open the fresh examiner chat `examiner` if it is open.
pub fn open_examiner(ed: &mut Editor, examiner: &str) -> anyhow::Result<()> {
    match crate::remote::chat_buffer(ed, crate::remote::LOCAL, examiner) {
        Some(b) => {
            ed.show_buffer(b);
            Ok(())
        }
        None => anyhow::bail!("That Whiteboard Defense chat is closed"),
    }
}

/// Convert `State` (and an optional open setup form) into JSON for Lua (`serpis.chat.whiteboard()`).
pub fn to_json(state: &State, form: Option<(&Form, &str)>) -> Value {
    json!({
        "poc": state.poc,
        "active": state.active.as_ref().map(|a| json!({
            "entry": a.entry.map(|e| e + 1),
            "mode": a.mode.as_str(),
            "total": a.total,
            "question": a.current.as_ref().map(|q| json!({
                "index": q.index,
                "total": q.total,
                "topic": q.topic,
                "body": q.body,
            })),
            "verdicts": a.verdicts.iter().map(|(t, v)| json!({"topic": t, "verdict": v.name()})).collect::<Vec<_>>(),
            "last_verdict": a.last_assessment.as_ref().map(|x| x.verdict.name()),
        })),
        "completed": state.completed.iter().map(|c| json!({
            "entry": c.report_entry.map(|e| e + 1),
            "summary_entry": c.summary_entry + 1,
            "outcome": c.outcome.name(),
            "verdicts": c.verdicts.iter().map(|(t, v)| json!({"topic": t, "verdict": v.name()})).collect::<Vec<_>>(),
            "changes_wanted": c.changes_wanted,
        })).collect::<Vec<_>>(),
        "fresh_runs": state.fresh_runs.iter().map(|r| json!({
            "entry": r.report_entry.map(|e| e + 1),
            "examiner": r.examiner,
            "model": r.model,
            "mode": r.mode.as_str(),
            "questions": r.questions,
            "outcome": r.outcome.map(Outcome::name),
        })).collect::<Vec<_>>(),
        "pending_changes": state.pending_changes.as_ref().map(|p| json!({
            "summary_entry": p.summary_entry + 1,
            "items": p.items,
            "author_chat": p.author_chat,
        })),
        "nudge": state.nudge.as_ref().map(|n| json!({
            "entry": n.entry + 1,
            "reason": n.reason,
            "agent_suggested": n.agent_suggested,
            "edits": n.edits,
            "files": n.files,
            "tools": n.tools,
            "sensitive": n.sensitive,
        })),
        "form": form.map(|(f, focus)| json!({
            "entry": f.entry.map(|e| e + 1),
            "mode": f.mode.as_str(),
            "questions": f.questions,
            "fresh": f.fresh,
            "model": f.model,
            "focus": focus,
        })),
    })
}

// ---------------------------------------------------------------------------------------------
// Settings, commands, and keybindings
// ---------------------------------------------------------------------------------------------

pub fn install(ed: &mut Editor) {
    use crate::commands::{current_chat, with_chat};
    let o = crate::editor::BUILTIN;

    ed.defvar(
        "chat-whiteboard",
        json!(true),
        "Whiteboard Defense: test your high-level ownership of what an agent built (tradeoffs, failure modes, adversarial cases, data structures, invariants), one question at a time (chat-whiteboard, Defend on reports). Off: no Defend button, no nudges, and agents don't get the whiteboard skill.",
    );
    ed.defvar(
        "chat-whiteboard-nudge",
        json!("auto"),
        "When serpis offers a non-blocking Whiteboard Defense nudge after a finished report: \"auto\" (when sensitive domains are touched, enough edits/files accumulated, or the agent itself flagged the report), \"agent\" (only when the agent flagged it with **Whiteboard:**), or \"off\" (on-demand only).",
    );
    ed.defvar(
        "chat-whiteboard-mode",
        json!("defense"),
        "Default Whiteboard Defense mode: \"defense\" (direct colleague check) or \"socratic\" (guided tutor that probes before revealing answers).",
    );
    ed.defvar(
        "chat-whiteboard-questions",
        json!(4),
        "Default number of questions in a Whiteboard Defense (1 to 10).",
    );
    ed.defvar(
        "chat-whiteboard-threshold",
        json!(4),
        "Number of code-editing tool calls since the last defense before chat-whiteboard-nudge=\"auto\" offers a checkpoint nudge on a finished report.",
    );
    ed.defvar(
        "chat-whiteboard-sensitive",
        json!([]),
        "Extra path or topic patterns (beyond built-in auth, crypto, migrations/data, concurrency, payments, exec/sandbox) that trigger a Whiteboard Defense nudge in \"auto\" mode when edited.",
    );
    ed.defvar(
        "chat-whiteboard-fresh-model",
        Value::Null,
        "Default model (\"provider/id\") for fresh-agent Whiteboard Defenses; nil uses the chat's model (picking another vendor catches more blind spots).",
    );
    ed.defvar(
        "chat-whiteboard-skill",
        json!("whiteboard"),
        "The skill sent by name when starting a Whiteboard Defense: serpis's own (skills/whiteboard), or one of yours by that name or another.",
    );

    ed.define_command(
        "chat-whiteboard",
        "Start a Whiteboard Defense on this chat (or its latest report). With no param, set it up in the composer first (mode, question count, in-chat vs. fresh agent, optional focus); with {mode, questions, focus, entry, fresh, model}, each optional, start it now (entry: 1-based report entry).",
        o,
        |ed, a| {
            if !ed.var_bool("chat-whiteboard") {
                anyhow::bail!("Whiteboard Defense is off (chat-whiteboard)");
            }
            if a.params.is_empty() {
                return with_chat(ed, |c, ed| c.open_whiteboard_form(ed, None));
            }
            let p = a.params.first().cloned().unwrap_or(Value::Null);
            let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string).filter(|s| !s.is_empty());
            let opts = Options {
                entry: p.get("entry").and_then(Value::as_u64).map(|e| e.saturating_sub(1) as usize),
                mode: s("mode").as_deref().and_then(Mode::parse),
                questions: p.get("questions").and_then(Value::as_u64).map(|n| n as usize),
                focus: s("focus").unwrap_or_default(),
                fresh: p.get("fresh").and_then(Value::as_bool).unwrap_or(false),
                model: s("model"),
            };
            if opts.fresh {
                let buf = current_chat(ed).ok_or_else(|| anyhow::anyhow!("Not in a chat buffer"))?;
                return start_fresh(ed, buf, opts);
            }
            with_chat(ed, |c, ed| c.start_whiteboard(ed, opts))
        },
    );

    ed.define_command("chat-whiteboard-form-submit", "Start the Whiteboard Defense set up in the composer, with what you typed as its focus.", o, |ed, _| {
        with_chat(ed, |c, ed| c.submit_whiteboard_form(ed))
    });
    ed.define_command("chat-whiteboard-form-cancel", "Drop the Whiteboard Defense being set up in the composer.", o, |ed, _| {
        with_chat(ed, |c, _| {
            c.cancel_whiteboard_form();
        })
    });
    ed.define_command("chat-whiteboard-form-escape", "In vim's insert state, back to normal; otherwise drop the Whiteboard Defense being set up.", o, |ed, _| {
        let id = ed.current_buffer();
        if crate::packages::vim::state_of(ed, id).is_some_and(|s| s == crate::packages::vim::State::Insert) {
            crate::packages::vim::set_state(ed, id, crate::packages::vim::State::Normal);
            return Ok(());
        }
        with_chat(ed, |c, _| {
            c.cancel_whiteboard_form();
        })
    });
    ed.define_command("chat-whiteboard-form-mode", "Switch the Whiteboard Defense mode being set up (\"defense\" or \"socratic\"; none toggles).", o, |ed, a| {
        let set = a.str(0).and_then(Mode::parse);
        with_chat(ed, |c, _| {
            if let Some(f) = c.whiteboard_form_mut() {
                f.mode = set.unwrap_or_else(|| f.mode.toggle());
            }
        })
    });
    ed.define_command("chat-whiteboard-form-questions", "Change the question count of the Whiteboard Defense being set up (param: count; none cycles 3, 4, 5, 6).", o, |ed, a| {
        let set = a.params.first().and_then(Value::as_u64).map(|n| (n as usize).clamp(1, 10));
        with_chat(ed, |c, _| {
            if let Some(f) = c.whiteboard_form_mut() {
                f.questions = set.unwrap_or_else(|| match f.questions {
                    ..=2 => 3,
                    3 => 4,
                    4 => 5,
                    5 => 6,
                    _ => 3,
                });
            }
        })
    });
    ed.define_command("chat-whiteboard-form-examiner", "Toggle whether the Whiteboard Defense being set up runs in this chat or in a fresh read-only examiner chat (param: \"fresh\" or \"in-chat\").", o, |ed, a| {
        let set = a.str(0).map(|s| s.eq_ignore_ascii_case("fresh"));
        with_chat(ed, |c, ed| {
            let local = c.node.local();
            let chat_model = c.state_now().model;
            if let Some(f) = c.whiteboard_form_mut() {
                let want = set.unwrap_or(!f.fresh);
                if want && !local {
                    ed.message("Fresh-agent defense is only available on local chats");
                    return;
                }
                f.fresh = want;
                if f.fresh && f.model.is_none() {
                    f.model = ed.var_str("chat-whiteboard-fresh-model").filter(|m| !m.is_empty()).or(chat_model);
                }
            }
        })
    });
    ed.define_command("chat-whiteboard-form-model", "Choose the model for a fresh-agent Whiteboard Defense (param: provider/model-id; none opens picker with other vendors first).", o, |ed, a| {
        if let Some(spec) = a.str(0).map(str::to_string) {
            return with_chat(ed, |c, _| {
                if let Some(f) = c.whiteboard_form_mut() {
                    f.fresh = true;
                    f.model = Some(spec);
                }
            });
        }
        let id = current_chat(ed).ok_or_else(|| anyhow::anyhow!("Not in a chat buffer"))?;
        let ours = ed.with_buffer_as::<ChatBuffer, _>(id, |c, _| c.state_now().model).flatten();
        let vendor = crate::chat_challenge::vendor_of;
        let ours_vendor = ours.as_deref().map(vendor).unwrap_or_default();
        let configured = ed.registry.configured_providers();
        let mut specs: Vec<(String, String)> = ed
            .registry
            .models()
            .into_iter()
            .filter(|m| configured.contains(&m.provider) && serpis_ai::api::chat_api(&m.api))
            .map(|m| (format!("{}/{}", m.provider, m.id), m.display_name().to_string()))
            .collect();
        specs.sort_by_key(|(spec, _)| (vendor(spec) == ours_vendor, spec.clone()));
        let cands = specs
            .into_iter()
            .map(|(spec, name)| {
                let other = vendor(&spec) != ours_vendor;
                crate::minibuffer::Candidate::new(spec).detail(if other { format!("{name}  · another vendor") } else { name })
            })
            .collect();
        ed.completing_read("Examiner's model: ", cands, true, move |ed, c, _| {
            let Some(c) = c else { return };
            ed.with_buffer_as::<ChatBuffer, _>(id, |chat, _| {
                if let Some(f) = chat.whiteboard_form_mut() {
                    f.fresh = true;
                    f.model = Some(c.value);
                }
            });
        });
        Ok(())
    });

    ed.define_command("chat-whiteboard-explain", "During a Whiteboard Defense, ask the agent to explain the current question and move on.", o, |ed, _| {
        with_chat(ed, |c, ed| c.whiteboard_explain(ed))
    });
    ed.define_command("chat-whiteboard-skip", "During a Whiteboard Defense, skip the current question and move on.", o, |ed, _| {
        with_chat(ed, |c, ed| c.whiteboard_skip(ed))
    });
    ed.define_command("chat-whiteboard-change", "During a Whiteboard Defense, ask the agent to change the code to match what you expected (optional param: what to change).", o, |ed, a| {
        let note = a.str(0).unwrap_or("").to_string();
        with_chat(ed, |c, ed| c.whiteboard_change(ed, &note))
    });
    ed.define_command("chat-whiteboard-end", "End the active Whiteboard Defense now and ask for the final summary.", o, |ed, _| {
        with_chat(ed, |c, ed| c.whiteboard_end(ed))
    });
    ed.define_command("chat-whiteboard-cancel", "Close the active Whiteboard Defense bar immediately without sending a message to the agent.", o, |ed, _| {
        with_chat(ed, |c, ed| c.whiteboard_cancel_active(ed))
    });
    ed.define_command("chat-whiteboard-apply-changes", "Apply the `## Changes wanted` items from the latest finished Whiteboard Defense (in this chat, or sent back to the author's chat for a fresh examiner).", o, |ed, _| {
        with_chat(ed, |c, ed| c.whiteboard_apply_changes(ed))
    });
    ed.define_command("chat-whiteboard-dismiss-changes", "Dismiss the pending `## Changes wanted` bar from the latest Whiteboard Defense.", o, |ed, _| {
        with_chat(ed, |c, ed| c.whiteboard_dismiss_changes(ed))
    });
    ed.define_command("chat-whiteboard-open", "Show the fresh-agent Whiteboard Defense chat for this chat (optional param: examiner chat id).", o, |ed, a| {
        if let Some(ex) = a.str(0) {
            return open_examiner(ed, ex);
        }
        let ex = with_chat(ed, |c, ed| c.whiteboard_state(ed).fresh_runs.last().map(|r| r.examiner.clone()))?;
        let Some(ex) = ex else { anyhow::bail!("No fresh Whiteboard Defense for this chat") };
        open_examiner(ed, &ex)
    });
    ed.define_command("chat-whiteboard-dismiss", "Dismiss the current Whiteboard Defense checkpoint nudge for this report.", o, |ed, _| {
        with_chat(ed, |c, ed| c.whiteboard_dismiss_nudge(ed))
    });
    ed.define_command(
        "chat-whiteboard-toggle-poc",
        "Toggle PoC / experiment mode on this chat: silences Whiteboard Defense nudges here (param: true or false).",
        o,
        |ed, a| {
            let set = a.params.first().and_then(Value::as_bool);
            with_chat(ed, |c, ed| c.whiteboard_toggle_poc(ed, set))
        },
    );

    for (k, c) in [
        ("RET", "chat-whiteboard-form-submit"),
        ("C-RET", "chat-whiteboard-form-submit"),
        ("C-c C-c", "chat-whiteboard-form-submit"),
        ("C-c C-k", "chat-whiteboard-form-cancel"),
        ("ESC", "chat-whiteboard-form-escape"),
        ("M-m", "chat-whiteboard-form-mode"),
        ("M-q", "chat-whiteboard-form-questions"),
        ("M-e", "chat-whiteboard-form-examiner"),
        ("M-v", "chat-whiteboard-form-model"),
    ] {
        ed.bind("chat-whiteboarding", k, c, o);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Entry {
        Entry::User { text: text.into(), images: Vec::new(), queued: false }
    }

    fn assistant(text: &str) -> Entry {
        Entry::Assistant {
            blocks: vec![AssistantContent::Text { text: text.into(), text_signature: None }],
            model: "mock/m".into(),
            streaming: false,
            continuation: false,
            usage: None,
            error: None,
            cache: None,
            elapsed_ms: None,
        }
    }

    fn tool(name: &str, args: Value) -> Entry {
        Entry::Tool {
            id: "t".into(),
            name: name.into(),
            args,
            partial: None,
            result: None,
            elapsed_ms: None,
            running_ms: None,
            ask: None,
            task: None,
            steps: Vec::new(),
        }
    }

    #[test]
    fn report_flag_is_extracted() {
        let r = "Done: switched queue claims to optimistic locking.\n\n**Whiteboard:** optimistic locking vs. transactions under burst contention.\n\n## Changed\n- Updated `claim_next`.\n";
        assert_eq!(report_flag(r).as_deref(), Some("optimistic locking vs. transactions under burst contention."));
        assert_eq!(report_flag("Done: fixed typo in README."), None);
        assert_eq!(report_flag("## Whiteboard Defense: Ready\nLooks solid."), None);
    }

    #[test]
    fn parses_question_verdict_summary_and_changes_wanted() {
        let q1 = "## Whiteboard 1/4 · Tradeoff\n\nWhy did we pick optimistic concurrency over a serializable transaction here?";
        let t1 = parse_turn(q1).expect("q1");
        assert_eq!(t1.assessment, None);
        assert_eq!(
            t1.question,
            Some(Question {
                index: 1,
                total: 4,
                topic: "Tradeoff".into(),
                body: "Why did we pick optimistic concurrency over a serializable transaction here?".into(),
            })
        );
        assert_eq!(t1.summary, None);

        let end = "**Verdict:** Misaligned — duplicate deliveries currently return 409, not 200.\n\n## Whiteboard Defense: Changes wanted\n\nClear grasp of the queue model, one webhook contract mismatch to fix.\n\n## Covered\n- **Tradeoff:** Solid — optimistic locking.\n- **Adversarial:** Misaligned — duplicate webhook status code.\n\n## Changes wanted\n- Return 200 on duplicate webhook deliveries.\n- Tighten the lease timeout from 60s to 30s.\n";
        let te = parse_turn(end).expect("summary");
        assert_eq!(te.assessment.as_ref().map(|a| a.verdict), Some(Verdict::Misaligned));
        let sum = te.summary.expect("has summary");
        assert_eq!(sum.outcome, Outcome::ChangesWanted);
        assert_eq!(
            sum.changes_wanted(),
            vec!["Return 200 on duplicate webhook deliveries.", "Tighten the lease timeout from 60s to 30s."]
        );

        assert_eq!(parse_turn("Done: retries work.\n\n## Changed\n- Added backoff."), None);
        assert_eq!(parse_turn("Sure, let me check that file."), None);
    }

    #[test]
    fn nudge_detects_sensitive_domains_and_file_breadth_and_respects_poc() {
        let report_plain = "Done: updated helper formatting.\n\n## Changed\n- Cleaned up helper.\n";
        let report_flagged = "Done: updated cache.\n\n**Whiteboard:** eviction policy under burst reads.\n";

        // 1. Single benign edit: no nudge.
        let entries = vec![tool("edit", json!({"path": "src/format.rs"})), assistant(report_plain)];
        assert_eq!(analyze(&entries, &[], &[(1, report_plain.into())], false, true, "auto", 4, &[]).nudge, None);

        // 2. Single edit touching a sensitive path (auth): nudges and names the domain.
        let entries_auth = vec![tool("edit", json!({"path": "src/auth/jwt.rs"})), assistant(report_plain)];
        let st_auth = analyze(&entries_auth, &[], &[(1, report_plain.into())], false, true, "auto", 4, &[]);
        let n = st_auth.nudge.expect("sensitive nudge");
        assert!(!n.agent_suggested);
        assert!(n.sensitive.contains(&"auth".to_string()), "{:?}", n.sensitive);
        assert!(n.reason.contains("auth"), "{}", n.reason);

        // 3. Custom sensitive pattern via setting.
        let entries_custom = vec![tool("edit", json!({"path": "src/consensus/raft.rs"})), assistant(report_plain)];
        let st_custom = analyze(&entries_custom, &[], &[(1, report_plain.into())], false, true, "auto", 4, &["raft".into()]);
        assert!(st_custom.nudge.as_ref().is_some_and(|n| n.sensitive.contains(&"raft".to_string())));

        // 4. Multi-file breadth (3 distinct benign files edited) triggers even below 4 edits.
        let entries_files = vec![
            tool("edit", json!({"path": "src/a.rs"})),
            tool("edit", json!({"path": "src/b.rs"})),
            tool("write", json!({"file_path": "src/c.rs"})),
            assistant(report_plain),
        ];
        let st_files = analyze(&entries_files, &[], &[(3, report_plain.into())], false, true, "auto", 4, &[]);
        assert!(st_files.nudge.as_ref().is_some_and(|n| n.files == 3 && n.edits == 3));

        // 5. Agent-flagged report works in "agent" mode too; PoC silences everything.
        let entries_flag = vec![tool("edit", json!({"path": "src/a.rs"})), assistant(report_flagged)];
        assert!(analyze(&entries_flag, &[], &[(1, report_flagged.into())], false, true, "agent", 4, &[]).nudge.is_some());
        let poc = vec![(ENTRY.into(), json!({"kind": "poc", "on": true}))];
        assert_eq!(analyze(&entries_flag, &poc, &[(1, report_flagged.into())], false, true, "auto", 4, &[]).nudge, None);
    }

    #[test]
    fn abandoned_defense_auto_closes_on_new_report_or_two_normal_turns() {
        let report1 = "Done: added rate limiter.\n\n## Changed\n- Sliding window.\n";
        let q1 = "## Whiteboard 1/3 · Tradeoff\n\nWhy sliding window over token bucket?";
        let report2 = "Done: refactored the sidebar layout.\n\n## Changed\n- Fixed padding.\n";

        let custom = vec![(ENTRY.into(), json!({"kind": "started", "at": 1, "entry": 0, "mode": "defense", "questions": 3}))];
        // A new shaped task report immediately closes the abandoned defense.
        let entries = vec![assistant(report1), assistant(q1), user("Actually refactor the sidebar first."), assistant(report2)];
        let st = analyze(&entries, &custom, &[(0, report1.into()), (3, report2.into())], false, true, "auto", 4, &[]);
        assert_eq!(st.active, None, "new task report must auto-close abandoned defense");

        // Two consecutive non-whiteboard replies also auto-close.
        let entries_two = vec![
            assistant(report1),
            assistant(q1),
            user("Wait, what does foo do?"),
            assistant("`foo` parses the header."),
            user("And bar?"),
            assistant("`bar` formats the footer."),
        ];
        let st_two = analyze(&entries_two, &custom, &[(0, report1.into())], false, true, "auto", 4, &[]);
        assert_eq!(st_two.active, None, "two normal replies must auto-close abandoned defense");

        // One normal clarification turn keeps the defense alive (e.g. a Socratic side question).
        let entries_one = vec![assistant(report1), assistant(q1), user("Wait, what does foo do?"), assistant("`foo` parses the header.")];
        let st_one = analyze(&entries_one, &custom, &[(0, report1.into())], false, true, "auto", 4, &[]);
        assert!(st_one.active.is_some(), "a single aside shouldn't drop the defense prematurely");
    }

    #[test]
    fn pending_changes_handoff_tracks_and_clears_when_applied_or_dismissed() {
        let report = "Done: added webhook handler.\n";
        let q1 = "## Whiteboard 1/1 · Adversarial\n\nWhat happens on duplicate delivery?";
        let end = "**Verdict:** Misaligned — returns 409 instead of 200.\n\n## Whiteboard Defense: Changes wanted\n\nOne mismatch.\n\n## Changes wanted\n- Return 200 on duplicate deliveries.\n";
        let custom = vec![(ENTRY.into(), json!({"kind": "started", "at": 1, "entry": 0, "mode": "defense", "questions": 1}))];
        let entries = vec![assistant(report), assistant(q1), user("Should return 200"), assistant(end)];
        let st = analyze(&entries, &custom, &[(0, report.into())], false, true, "auto", 4, &[]);
        assert_eq!(st.active, None);
        let pending = st.pending_changes.expect("pending changes");
        assert_eq!(pending.summary_entry, 3);
        assert_eq!(pending.items, vec!["Return 200 on duplicate deliveries."]);

        let applied = vec![
            custom[0].clone(),
            (ENTRY.into(), json!({"kind": "applied_changes", "summary_entry": 3})),
        ];
        assert_eq!(analyze(&entries, &applied, &[(0, report.into())], false, true, "auto", 4, &[]).pending_changes, None);
    }
}

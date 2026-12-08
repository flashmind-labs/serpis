//! Whiteboard Defense: high-level ownership check of what an agent built in a chat.
//!
//! Inspired by Mitchell Hashimoto's "whiteboard defense": never line-level code trivia, always
//! the decisions and failure modes you must own to ship customer-facing work ("why X instead of
//! Y?", "what happens if an actor behaves maliciously?", "what data structure and why?", "where
//! does this fail?").
//!
//! Runs either in the same chat (keeps the prompt cache warm, remembers rejected alternatives,
//! works on local and remote chats) or in a fresh examiner chat (optionally on another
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

/// Built-in high-risk domains, when `chat-whiteboard-nudge` is `"auto"`: each a word (or its
/// plural, -s or -es) of an edited file's path, split at anything not a letter or digit. Whole words only,
/// so `author.rs`, `block.rs` and `Cargo.lock` don't count; words this codebase uses for other
/// things (session, token, shell, checkout) aren't in the lists.
const BUILTIN_SENSITIVE: &[(&str, &[&str])] = &[
    ("auth", &["auth", "authn", "authz", "oauth", "oauth2", "jwt", "acl", "rbac", "permission", "login", "passwd", "password"]),
    ("crypto", &["crypto", "secret", "cipher", "tls", "cert", "hmac", "signing", "encrypt", "decrypt"]),
    ("migrations/data", &["migration", "migrate", "schema", "sql", "postgres", "sqlite", "mysql", "database", "db"]),
    ("concurrency", &["mutex", "rwlock", "atomic", "semaphore", "deadlock", "concurrency", "concurrent"]),
    ("payments", &["billing", "payment", "stripe", "invoice", "ledger"]),
    ("exec/sandbox", &["sandbox", "seccomp", "firewall"]),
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

    /// One of the five words skills/whiteboard gives (any case, maybe in `**` or backticks),
    /// at the start of `s`.
    pub fn parse(s: &str) -> Option<Self> {
        let word = s.trim_start().trim_start_matches(['*', '`']).split(|c: char| !c.is_ascii_alphabetic()).next()?;
        match word.to_ascii_lowercase().as_str() {
            "solid" => Some(Verdict::Solid),
            "partial" => Some(Verdict::Partial),
            "gap" => Some(Verdict::Gap),
            "misaligned" => Some(Verdict::Misaligned),
            "explained" => Some(Verdict::Explained),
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

    /// One of the three outcomes skills/whiteboard gives (any case), at the start of `s`. Also
    /// reads back [`Outcome::name`].
    pub fn parse(s: &str) -> Option<Self> {
        let lower = s.trim().trim_matches(['*', '`']).trim().to_lowercase();
        [Outcome::ChangesWanted, Outcome::NeedsReview, Outcome::Ready]
            .into_iter()
            .find(|o| lower.starts_with(&o.label().to_lowercase()) || lower == o.name())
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
    /// Fixed question count (1..=10), or None for Auto (the agent sizes M to fit the scope).
    pub questions: Option<usize>,
    /// Run in a fresh examiner chat (optionally another vendor's model) instead of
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
    /// Transcript length in the author chat when the fresh examiner was launched (used to
    /// advance the nudge baseline even when no prior report was targeted).
    pub at: Option<usize>,
    pub examiner: String,
    pub model: Option<String>,
    pub mode: Mode,
    pub questions: Option<usize>,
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
    /// The assistant entries that are defense turns (drawn as its cards, never a report).
    pub turns: HashSet<usize>,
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

/// The reason in a report's `**Whiteboard:** <reason>` line (the whiteboard_rule's shape), if
/// it has one.
pub fn report_flag(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix("**Whiteboard:**"))
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_string)
}

/// The text under a report's `## <heading>`, up to the next `## `.
fn section(report: &str, heading: &str) -> String {
    let mut out = Vec::new();
    let mut inside = false;
    for line in report.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            inside = h.trim().eq_ignore_ascii_case(heading);
            continue;
        }
        if inside {
            out.push(line);
        }
    }
    out.join("\n")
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

/// Parse a `## Whiteboard N/M · Topic` heading line (skills/whiteboard's shape). Returns
/// `(index, total, topic)`.
fn parse_question_heading(line: &str) -> Option<(usize, usize, String)> {
    let rest = line.trim().strip_prefix("## Whiteboard ")?;
    let (nums, topic) = rest.split_once('·').unwrap_or((rest, ""));
    let (index, total) = nums.trim().split_once('/')?;
    let (index, total) = (index.trim().parse().ok()?, total.trim().parse().ok()?);
    let topic = topic.trim();
    Some((index, total, if topic.is_empty() { "Design".into() } else { topic.to_string() }))
}

/// Parse a `## Whiteboard Defense: <Outcome>` heading line.
fn parse_summary_heading(line: &str) -> Option<Outcome> {
    Outcome::parse(line.trim().strip_prefix("## Whiteboard Defense:")?)
}

/// Parse a `**Verdict:** <Word> — <note>` line.
fn parse_verdict_line(line: &str) -> Option<Assessment> {
    let after = line.trim().strip_prefix("**Verdict:**")?.trim_start().trim_start_matches(['*', '`']);
    let verdict = Verdict::parse(after)?;
    let word_len = after.chars().take_while(char::is_ascii_alphabetic).count();
    let note = after[word_len..].trim_start_matches(['*', '`']).trim_start().trim_start_matches(['—', '–', '-', ':', '.']).trim().to_string();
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

/// The skill a defense is started with (chat-whiteboard-skill).
pub fn skill_name(ed: &Editor) -> String {
    ed.var_str("chat-whiteboard-skill").filter(|s| !s.is_empty()).unwrap_or_else(|| "whiteboard".into())
}

/// Parse a question-count value: `"auto"` / `0` / `null` → `None` (Auto), `1..=10` → `Some(n)`.
pub fn parse_questions(v: &Value) -> Option<usize> {
    if let Some(n) = v.as_u64() {
        return (n > 0).then(|| (n as usize).clamp(1, 10));
    }
    if let Some(s) = v.as_str() {
        if s.trim().eq_ignore_ascii_case("auto") {
            return None;
        }
        if let Ok(n) = s.trim().parse::<usize>() {
            return (n > 0).then(|| n.clamp(1, 10));
        }
    }
    None
}

/// Default question count from `chat-whiteboard-questions` (`None` = Auto).
pub fn default_questions(ed: &Editor) -> Option<usize> {
    ed.var("chat-whiteboard-questions").and_then(parse_questions)
}

fn questions_json(q: Option<usize>) -> Value {
    match q {
        Some(n) => json!(n),
        None => json!("auto"),
    }
}

/// How the agent is told the mode, at the start.
fn mode_line(mode: Mode) -> &'static str {
    match mode {
        Mode::Defense => "Mode: defense (direct colleague-at-a-whiteboard check; crisp verdict, then next question).",
        Mode::Socratic => "Mode: socratic (guided tutor; on a partial answer or gap, give one focused hint or probe before revealing the full answer).",
    }
}

fn count_clause(questions: Option<usize>) -> String {
    match questions.map(|n| n.clamp(1, 10)) {
        Some(n) => format!("with {n} question{}", if n == 1 { "" } else { "s" }),
        None => "(pick the number of questions M to fit the real scope — typically 2–3 for a focused change, 4–6 for a larger or riskier one; never pad with filler questions)".into(),
    }
}

/// Build the message that starts an in-chat Whiteboard Defense via `/skill:<skill>`.
pub fn start_prompt(skill: &str, opts: &Options, report_opening: Option<&str>) -> String {
    let count = count_clause(opts.questions);
    let scope = match report_opening.filter(|s| !s.is_empty()) {
        Some(open) => format!("Focus on the work in your report starting \"{open}\" and the decisions behind it."),
        None => "Focus on the work we have done so far in this session and the decisions behind it.".into(),
    };
    let mode_line = mode_line(opts.mode.unwrap_or_default());
    let mut out = format!(
        "/skill:{skill} Start a Whiteboard Defense {count}.\n\n{mode_line}\n{scope}\nFirst inspect the actual diff on disk (`git diff HEAD` or recent commits) so your questions are grounded in the real code, not just memory.\n\nAsk question 1 now."
    );
    let focus = opts.focus.trim();
    if !focus.is_empty() {
        out.push_str(&format!("\n\nExtra focus from me: {focus}"));
    }
    out
}

/// Build the message that starts a fresh examiner's Whiteboard Defense in a separate chat. It is
/// told not to edit; it works in the author's checkout with its usual tools, so nothing stops it.
pub fn fresh_prompt(skill: &str, opts: &Options, report: Option<&str>) -> String {
    let count = count_clause(opts.questions);
    let mode_line = mode_line(opts.mode.unwrap_or_default());
    let mut out = format!(
        "/skill:{skill} You are a **fresh examiner** running a read-only Whiteboard Defense {count}.\n\n{mode_line}\nAnother agent wrote the changes in this checkout. Do not modify any files. First inspect `git diff HEAD` (and `git status --short` or recent commits if changes are already committed) and read the relevant code yourself so you catch blind spots the author missed.\n"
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

const APPLY_CHANGES_PREFIX: &str = "From the Whiteboard Defense, please make these changes to the code:";

pub fn apply_changes_prompt(items: &[String]) -> String {
    let mut out = String::from(APPLY_CHANGES_PREFIX);
    out.push('\n');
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

/// The words of `s`, lowercased: split at anything not a letter or digit.
fn words(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase)
}

/// The sensitive domains the edited `paths` touch: a built-in domain's word (or its plural) is
/// a word of a path; one of `custom_patterns` is in a path, or a word of the report.
fn detect_sensitive(paths: &[String], report: &str, custom_patterns: &[String]) -> Vec<String> {
    let path_words: HashSet<String> = paths.iter().flat_map(|p| words(p)).collect();
    let mut found: Vec<String> = BUILTIN_SENSITIVE
        .iter()
        .filter(|(_, needles)| needles.iter().any(|n| path_words.contains(*n) || path_words.contains(&format!("{n}s")) || path_words.contains(&format!("{n}es"))))
        .map(|(label, _)| (*label).to_string())
        .collect();
    let paths_lower: Vec<String> = paths.iter().map(|p| p.to_lowercase()).collect();
    let report_words: HashSet<String> = words(report).collect();
    for pat in custom_patterns {
        let p = pat.trim().to_lowercase();
        if p.is_empty() || found.iter().any(|f| f.eq_ignore_ascii_case(&p)) {
            continue;
        }
        if paths_lower.iter().any(|path| path.contains(&p)) || report_words.contains(&p) {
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

/// Where a defense starts: a `started` mark serpis wrote, or `/skill:<skill>` typed by hand.
#[derive(Debug, Clone)]
struct StartMark {
    at: usize,
    entry: Option<usize>,
    mode: Mode,
    questions: usize,
    typed: bool,
}

/// What a chat's `serpis-whiteboard` session entries say.
#[derive(Debug, Clone, Default)]
struct Marks {
    poc: bool,
    dismissed: HashSet<usize>,
    resolved_changes: HashSet<usize>,
    starts: Vec<StartMark>,
    /// Where defenses were closed by hand (×), in order.
    ends: Vec<usize>,
    fresh_runs: Vec<FreshRun>,
    source: Option<SourceChat>,
}

fn marks(custom: &[(String, Value)]) -> Marks {
    let mut m = Marks::default();
    for (k, v) in custom {
        if k != ENTRY {
            continue;
        }
        match v["kind"].as_str().unwrap_or("") {
            "poc" => m.poc = v["on"].as_bool().unwrap_or(false),
            "dismiss" => {
                if let Some(e) = v["entry"].as_u64() {
                    m.dismissed.insert(e as usize);
                }
            }
            "dismiss_changes" | "applied_changes" => {
                if let Some(e) = v["summary_entry"].as_u64() {
                    m.resolved_changes.insert(e as usize);
                }
            }
            "started" => m.starts.push(StartMark {
                at: v["at"].as_u64().unwrap_or(0) as usize,
                entry: v["entry"].as_u64().map(|e| e as usize),
                mode: v["mode"].as_str().and_then(Mode::parse).unwrap_or_default(),
                questions: parse_questions(&v["questions"]).unwrap_or(0),
                typed: false,
            }),
            "ended" => m.ends.push(v["at"].as_u64().unwrap_or(0) as usize),
            "fresh" => {
                let examiner = v["examiner"].as_str().unwrap_or("").to_string();
                if !examiner.is_empty() {
                    m.fresh_runs.push(FreshRun {
                        report_entry: v["entry"].as_u64().map(|e| e as usize),
                        at: v["at"].as_u64().map(|e| e as usize),
                        examiner,
                        model: v["model"].as_str().map(str::to_string),
                        mode: v["mode"].as_str().and_then(Mode::parse).unwrap_or_default(),
                        questions: parse_questions(&v["questions"]),
                        outcome: None,
                    });
                }
            }
            "fresh_done" => {
                let examiner = v["examiner"].as_str().unwrap_or("");
                let outcome = v["outcome"].as_str().and_then(Outcome::parse);
                if let Some(run) = m.fresh_runs.iter_mut().rev().find(|r| r.examiner == examiner) {
                    run.outcome = outcome;
                }
            }
            "source" => {
                let chat = v["chat"].as_str().unwrap_or("").to_string();
                if !chat.is_empty() {
                    m.source = Some(SourceChat { chat, entry: v["entry"].as_u64().map(|e| e as usize) });
                }
            }
            _ => {}
        }
    }
    m.ends.sort_unstable();
    m
}

/// A chat's defenses as its transcript and marks give them, before its reports are known (they
/// need [`Scan::turns`]).
#[derive(Debug, Clone, Default)]
pub struct Scan {
    marks: Marks,
    active: Option<Active>,
    completed: Vec<Completed>,
    /// When each completed defense started (as `completed`).
    completed_at: Vec<usize>,
    last_end: usize,
    /// Finished replies since the active defense's last turn that weren't turns.
    asides: usize,
    /// The assistant entries that are defense turns: only messages written while a defense is
    /// on count, so an ordinary reply that happens to start `**Verdict:**` stays a reply.
    pub turns: HashSet<usize>,
}

impl Scan {
    /// A defense starts (a typed `/skill:` and the mark serpis wrote for the same start are one
    /// defense: the mark knows its mode).
    fn open(&mut self, s: &StartMark) {
        if let Some(a) = self.active.as_mut()
            && a.current.is_none()
            && a.verdicts.is_empty()
        {
            if !s.typed {
                a.entry = s.entry;
                a.mode = s.mode;
                a.total = s.questions;
            }
            return;
        }
        self.active = Some(Active { entry: s.entry, started_at: s.at, mode: s.mode, total: s.questions, current: None, verdicts: Vec::new(), last_assessment: None });
        self.asides = 0;
    }

    /// Closed by hand at `at`: the defense started before it ends.
    fn close(&mut self, at: usize) {
        if self.active.as_ref().is_some_and(|a| a.started_at < at) {
            self.active = None;
            self.last_end = self.last_end.max(at);
        }
    }

    /// Apply the starts and ends at or before `upto`, in order (an end first at the same place).
    fn advance(&mut self, starts: &[StartMark], si: &mut usize, ni: &mut usize, upto: usize) {
        loop {
            let end = self.marks.ends.get(*ni).copied().filter(|at| *at <= upto);
            let start = starts.get(*si).filter(|s| s.at <= upto);
            match (end, start) {
                (Some(end), Some(s)) if end > s.at => {
                    self.open(s);
                    *si += 1;
                }
                (Some(end), _) => {
                    self.close(end);
                    *ni += 1;
                }
                (None, Some(s)) => {
                    self.open(s);
                    *si += 1;
                }
                (None, None) => break,
            }
        }
    }
}

/// Walk a chat's transcript and its `serpis-whiteboard` entries: which messages are defense
/// turns, the defense going on, and the ones that finished. A defense starts where serpis
/// started one or `/skill:<skill>` was typed, and ends at its summary, when closed by hand, or
/// when abandoned (a new task report, or two finished replies that aren't turns).
pub fn scan(entries: &[Entry], custom: &[(String, Value)], running: bool, skill: &str) -> Scan {
    let mut s = Scan { marks: marks(custom), ..Default::default() };
    let mut starts = std::mem::take(&mut s.marks.starts);
    let typed = format!("/skill:{skill}");
    for (i, e) in entries.iter().enumerate() {
        if let Entry::User { text, .. } = e
            && let Some(rest) = text.trim_start().strip_prefix(&typed)
            && rest.chars().next().is_none_or(char::is_whitespace)
        {
            starts.push(StartMark { at: i, entry: None, mode: Mode::Defense, questions: 0, typed: true });
        }
    }
    // At the same place, what was typed first: the mark then fills in its mode.
    starts.sort_by_key(|m| (m.at, !m.typed));
    let (mut si, mut ni) = (0, 0);
    for (ei, e) in entries.iter().enumerate() {
        s.advance(&starts, &mut si, &mut ni, ei);
        if s.active.is_none() {
            continue;
        }
        let Some(text) = assistant_text(e) else { continue };
        let Some(turn) = parse_turn(&text) else {
            // Abandoned: a new task report, or a second aside in a row, closes it, so the
            // composer's bar never gets stuck.
            if is_finished_reply(entries, ei, running) {
                if crate::buffers::chat::shaped_report(&text).is_some() {
                    s.active = None;
                } else {
                    s.asides += 1;
                    if s.asides >= 2 {
                        s.last_end = s.last_end.max(ei);
                        s.active = None;
                    }
                }
            }
            continue;
        };
        s.turns.insert(ei);
        s.asides = 0;
        let Some(a) = s.active.as_mut() else { continue };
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
            s.completed.push(Completed { report_entry: a.entry, summary_entry: ei, outcome: sum.outcome, verdicts: a.verdicts.clone(), changes_wanted: sum.changes_wanted() });
            s.completed_at.push(a.started_at);
            s.last_end = s.last_end.max(ei);
            s.active = None;
        }
    }
    // Marks past the transcript's end: the prompt that starts it isn't back yet.
    s.advance(&starts, &mut si, &mut ni, usize::MAX);
    s
}

/// A chat's Whiteboard Defense state from its [`scan`] and its reports (entry, text):
/// - whether PoC mode is on
/// - any active in-progress defense, and all completed ones (in-chat or fresh examiners)
/// - any pending `## Changes wanted` ready for one-click handoff
/// - whether a non-blocking checkpoint nudge should be shown on the latest report
#[allow(clippy::too_many_arguments)]
pub fn analyze(
    scan: Scan,
    entries: &[Entry],
    reports: &[(usize, String)],
    running: bool,
    enabled: bool,
    nudge_mode: &str,
    threshold: usize,
    sensitive_extra: &[String],
) -> State {
    let Scan { marks, mut active, mut completed, completed_at, last_end: last_defense_end_entry, turns, .. } = scan;
    let Marks { poc, dismissed, resolved_changes, fresh_runs, source, .. } = marks;
    // A defense started with no report named (typed by hand) is on the report before it.
    let before = |at: usize| reports.iter().rev().find(|(re, _)| *re < at).map(|(re, _)| *re);
    if let Some(a) = active.as_mut() {
        a.entry = a.entry.or_else(|| before(a.started_at));
    }
    for (c, at) in completed.iter_mut().zip(completed_at) {
        c.report_entry = c.report_entry.or_else(|| before(at));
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

    // True when report `re` is the direct reply to an `Apply changes` handoff from a defense.
    let is_apply_changes_report = |re: usize| {
        entries[..re]
            .iter()
            .rev()
            .find_map(|e| match e {
                Entry::User { text, queued: false, .. } => Some(text.trim_start().starts_with(APPLY_CHANGES_PREFIX)),
                _ => None,
            })
            .unwrap_or(false)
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
            // Baseline for counting NEW work: the latest resolved point before `re` (completed or
            // closed in-chat defense, fresh examiner defense, dismissed nudge, or an earlier
            // `Apply changes` report whose edits came from a defense the person just completed).
            let mut baseline: Option<usize> = (last_defense_end_entry > 0).then_some(last_defense_end_entry);
            let mut bump = |pt: usize| {
                if pt < re {
                    baseline = Some(baseline.map_or(pt, |b| b.max(pt)));
                }
            };
            for r in &fresh_runs {
                if let Some(e) = r.report_entry {
                    bump(e);
                }
                if let Some(at) = r.at {
                    bump(at.saturating_sub(1));
                }
            }
            for &d in &dismissed {
                bump(d);
            }
            for &(prev_re, _) in reports {
                if prev_re < re && is_apply_changes_report(prev_re) {
                    bump(prev_re);
                }
            }
            let start = baseline.map_or(0, |b| b + 1);
            // Paths already edited before the baseline: re-editing an already-defended sensitive
            // file during follow-up tweaks shouldn't re-trigger the 1-edit sensitive-domain nudge.
            let prior_paths: HashSet<String> = entries
                .iter()
                .take(start)
                .filter_map(|e| match e {
                    Entry::Tool { name, args, .. } if is_edit_tool(name) => Some(extract_tool_paths(args)),
                    _ => None,
                })
                .flatten()
                .collect();
            let mut edits = 0usize;
            let mut tools = 0usize;
            let mut touched: Vec<String> = Vec::new();
            let mut seen_paths: HashSet<String> = HashSet::new();
            for entry in entries.iter().take(re).skip(start) {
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
            let new_touched: Vec<String> = touched.iter().filter(|p| !prior_paths.contains(*p)).cloned().collect();
            let sensitive = detect_sensitive(&new_touched, text, sensitive_extra);
            if let Some(reason) = report_flag(text) {
                return Some(Nudge { entry: re, reason, agent_suggested: true, edits, files, tools, sensitive });
            }
            if nudge_mode != "auto" || is_apply_changes_report(re) {
                return None;
            }
            let threshold = threshold.max(1);
            let changed = extract_bullets(&section(text, "Changed")).len();
            let needs_you = extract_bullets(&section(text, "Needs you")).len();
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

    State { poc, active, completed, fresh_runs, source, pending_changes, nudge, turns }
}

// ---------------------------------------------------------------------------------------------
// Fresh examiner launch & handoff between chats
// ---------------------------------------------------------------------------------------------

/// Start a fresh examiner's Whiteboard Defense in a dedicated `*whiteboard*` chat (in the same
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
    let questions = opts.questions.map(|n| n.clamp(1, 10));
    opts.entry = report_entry;
    opts.mode = Some(mode);
    opts.questions = questions;
    let model = opts
        .model
        .clone()
        .or_else(|| ed.var_str("chat-whiteboard-fresh-model").filter(|m| !m.is_empty()))
        .or(source_model);
    let skill = skill_name(ed);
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
                    "questions": questions_json(questions),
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
        let at = c.entry_count();
        c.append_entry(
            ENTRY,
            json!({
                "kind": "fresh",
                "entry": report_entry,
                "at": at,
                "examiner": examiner_chat,
                "model": model,
                "mode": mode.as_str(),
                "questions": questions_json(questions),
            }),
        );
    });
    ed.show_buffer(examiner_buf);
    ed.message(format!("Starting fresh Whiteboard Defense with {}…", model.as_deref().unwrap_or("the default model")));
    let hook_payload = json!({"chat": source_chat, "examiner": examiner_chat, "fresh": true, "entry": report_entry.map(|e| e + 1), "mode": mode.as_str(), "questions": questions_json(questions)});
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
            "questions": questions_json(r.questions),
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
            "questions": questions_json(f.questions),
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
        json!("auto"),
        "Default number of questions in a Whiteboard Defense: \"auto\" (the agent sizes M to fit the scope, typically 2–3 for a focused change or 4–6 for a larger one), or a fixed number from 1 to 10.",
    );
    ed.defvar(
        "chat-whiteboard-threshold",
        json!(4),
        "Number of code-editing tool calls since the last defense before chat-whiteboard-nudge=\"auto\" offers a checkpoint nudge on a finished report.",
    );
    ed.defvar(
        "chat-whiteboard-sensitive",
        json!([]),
        "Extra sensitive patterns (beyond the built-in auth, crypto, migrations/data, concurrency, payments and exec/sandbox words): one found anywhere in an edited file's path, or as a word of the report, triggers a Whiteboard Defense nudge in \"auto\" mode.",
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
            let questions = match p.get("questions") {
                Some(v) => parse_questions(v),
                None => default_questions(ed),
            };
            let opts = Options {
                entry: p.get("entry").and_then(Value::as_u64).map(|e| e.saturating_sub(1) as usize),
                mode: s("mode").as_deref().and_then(Mode::parse),
                questions,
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
    ed.define_command("chat-whiteboard-form-questions", "Change the question count of the Whiteboard Defense being set up (param: \"auto\" or 1..10; none cycles Auto, 3, 4, 5, 6).", o, |ed, a| {
        let given = a.params.first().cloned();
        with_chat(ed, |c, _| {
            if let Some(f) = c.whiteboard_form_mut() {
                f.questions = match given.as_ref() {
                    Some(v) => parse_questions(v),
                    None => match f.questions {
                        None => Some(3),
                        Some(..=2) => Some(3),
                        Some(3) => Some(4),
                        Some(4) => Some(5),
                        Some(5) => Some(6),
                        Some(_) => None,
                    },
                };
            }
        })
    });
    ed.define_command("chat-whiteboard-form-examiner", "Toggle whether the Whiteboard Defense being set up runs in this chat or in a fresh examiner chat, told not to edit the checkout it shares (param: \"fresh\" or \"in-chat\").", o, |ed, a| {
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

    fn state(entries: &[Entry], custom: &[(String, Value)], reports: &[(usize, String)], nudge: &str, sensitive: &[String]) -> State {
        analyze(scan(entries, custom, false, "whiteboard"), entries, reports, false, true, nudge, 4, sensitive)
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
        assert_eq!(state(&entries, &[], &[(1, report_plain.into())], "auto", &[]).nudge, None);

        // 2. Single edit touching a sensitive path (auth): nudges and names the domain.
        let entries_auth = vec![tool("edit", json!({"path": "src/auth/jwt.rs"})), assistant(report_plain)];
        let st_auth = state(&entries_auth, &[], &[(1, report_plain.into())], "auto", &[]);
        let n = st_auth.nudge.expect("sensitive nudge");
        assert!(!n.agent_suggested);
        assert!(n.sensitive.contains(&"auth".to_string()), "{:?}", n.sensitive);
        assert!(n.reason.contains("auth"), "{}", n.reason);

        // 3. Custom sensitive pattern via setting.
        let entries_custom = vec![tool("edit", json!({"path": "src/consensus/raft.rs"})), assistant(report_plain)];
        let st_custom = state(&entries_custom, &[], &[(1, report_plain.into())], "auto", &["raft".into()]);
        assert!(st_custom.nudge.as_ref().is_some_and(|n| n.sensitive.contains(&"raft".to_string())));

        // 4. Multi-file breadth (3 distinct benign files edited) triggers even below 4 edits.
        let entries_files = vec![
            tool("edit", json!({"path": "src/a.rs"})),
            tool("edit", json!({"path": "src/b.rs"})),
            tool("write", json!({"file_path": "src/c.rs"})),
            assistant(report_plain),
        ];
        let st_files = state(&entries_files, &[], &[(3, report_plain.into())], "auto", &[]);
        assert!(st_files.nudge.as_ref().is_some_and(|n| n.files == 3 && n.edits == 3));

        // 5. Agent-flagged report works in "agent" mode too; PoC silences everything.
        let entries_flag = vec![tool("edit", json!({"path": "src/a.rs"})), assistant(report_flagged)];
        assert!(state(&entries_flag, &[], &[(1, report_flagged.into())], "agent", &[]).nudge.is_some());
        let poc = vec![(ENTRY.into(), json!({"kind": "poc", "on": true}))];
        assert_eq!(state(&entries_flag, &poc, &[(1, report_flagged.into())], "auto", &[]).nudge, None);
    }

    #[test]
    fn abandoned_defense_auto_closes_on_new_report_or_two_normal_turns() {
        let report1 = "Done: added rate limiter.\n\n## Changed\n- Sliding window.\n";
        let q1 = "## Whiteboard 1/3 · Tradeoff\n\nWhy sliding window over token bucket?";
        let report2 = "Done: refactored the sidebar layout.\n\n## Changed\n- Fixed padding.\n";

        let custom = vec![(ENTRY.into(), json!({"kind": "started", "at": 1, "entry": 0, "mode": "defense", "questions": 3}))];
        // A new shaped task report immediately closes the abandoned defense.
        let entries = vec![assistant(report1), assistant(q1), user("Actually refactor the sidebar first."), assistant(report2)];
        let st = state(&entries, &custom, &[(0, report1.into()), (3, report2.into())], "auto", &[]);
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
        let st_two = state(&entries_two, &custom, &[(0, report1.into())], "auto", &[]);
        assert_eq!(st_two.active, None, "two normal replies must auto-close abandoned defense");

        // One normal clarification turn keeps the defense alive (e.g. a Socratic side question).
        let entries_one = vec![assistant(report1), assistant(q1), user("Wait, what does foo do?"), assistant("`foo` parses the header.")];
        let st_one = state(&entries_one, &custom, &[(0, report1.into())], "auto", &[]);
        assert!(st_one.active.is_some(), "a single aside shouldn't drop the defense prematurely");
    }

    #[test]
    fn pending_changes_handoff_tracks_and_clears_when_applied_or_dismissed() {
        let report = "Done: added webhook handler.\n";
        let q1 = "## Whiteboard 1/1 · Adversarial\n\nWhat happens on duplicate delivery?";
        let end = "**Verdict:** Misaligned — returns 409 instead of 200.\n\n## Whiteboard Defense: Changes wanted\n\nOne mismatch.\n\n## Changes wanted\n- Return 200 on duplicate deliveries.\n";
        let custom = vec![(ENTRY.into(), json!({"kind": "started", "at": 1, "entry": 0, "mode": "defense", "questions": 1}))];
        let entries = vec![assistant(report), assistant(q1), user("Should return 200"), assistant(end)];
        let st = state(&entries, &custom, &[(0, report.into())], "auto", &[]);
        assert_eq!(st.active, None);
        let pending = st.pending_changes.expect("pending changes");
        assert_eq!(pending.summary_entry, 3);
        assert_eq!(pending.items, vec!["Return 200 on duplicate deliveries."]);

        let applied = vec![
            custom[0].clone(),
            (ENTRY.into(), json!({"kind": "applied_changes", "summary_entry": 3})),
        ];
        assert_eq!(state(&entries, &applied, &[(0, report.into())], "auto", &[]).pending_changes, None);
    }

    #[test]
    fn only_messages_during_a_defense_are_turns() {
        let review = "**Verdict:** Good approach overall, two nits.\n\n## Whiteboard 1/2 · Notes\n\nNothing else.";
        // No defense started: an ordinary reply, whatever it looks like.
        let st = state(&[user("review this"), assistant(review)], &[], &[], "auto", &[]);
        assert!(st.turns.is_empty() && st.active.is_none(), "{st:?}");
        // `/skill:whiteboard` typed by hand starts one.
        let q1 = "## Whiteboard 1/2 · Tradeoff\n\nWhy a mutex here?";
        let st = state(&[user("/skill:whiteboard go"), assistant(q1)], &[], &[], "auto", &[]);
        assert_eq!(st.turns, HashSet::from([1]));
        assert_eq!(st.active.as_ref().and_then(|a| a.current.as_ref()).map(|q| q.index), Some(1));
        // Another skill's name that starts the same doesn't.
        assert!(state(&[user("/skill:whiteboarding go"), assistant(q1)], &[], &[], "auto", &[]).turns.is_empty());
        // Only the skill's exact words: "Good" isn't a verdict.
        assert_eq!(parse_turn("**Verdict:** Good approach overall."), None);
        assert_eq!(Verdict::parse("**Solid** — yes"), Some(Verdict::Solid));
    }

    #[test]
    fn each_close_by_hand_ends_its_own_defense() {
        let q = "## Whiteboard 1/2 · Tradeoff\n\nWhy?";
        let started = |at: usize| (ENTRY.to_string(), json!({"kind": "started", "at": at, "mode": "socratic", "questions": 2}));
        let ended = |at: usize| (ENTRY.to_string(), json!({"kind": "ended", "at": at}));
        let entries = vec![user("/skill:whiteboard a"), assistant(q), user("/skill:whiteboard b"), assistant(q), user("later"), assistant("Plain answer.")];
        // Started at 0, closed at 2; started at 2, closed at 4: nothing is on after 4.
        let custom = vec![started(0), ended(2), started(2), ended(4)];
        let st = state(&entries, &custom, &[], "auto", &[]);
        assert_eq!(st.active, None);
        assert_eq!(st.turns, HashSet::from([1, 3]));
        // The second start alone stays on, with the mark's mode (it and the typed prompt are one).
        let st = state(&entries[..4], &custom[..3], &[], "auto", &[]);
        assert_eq!(st.active.as_ref().map(|a| (a.started_at, a.mode, a.total)), Some((2, Mode::Socratic, 2)));
    }

    #[test]
    fn sensitive_domains_are_whole_words_of_edited_paths() {
        let paths = |ps: &[&str]| ps.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let report = "Done: the author's session tokens and shell are certainly fine; a lock and a race.";
        assert!(detect_sensitive(&paths(&["Cargo.lock", "src/blocks.rs", "src/author.rs", "src/sessions.rs", "src/trace.rs"]), report, &[]).is_empty());
        assert_eq!(detect_sensitive(&paths(&["src/auth/jwt.rs", "db/migrations/0001_init.sql"]), "", &[]), vec!["auth", "migrations/data"]);
        assert_eq!(detect_sensitive(&paths(&["src/sync/mutexes.rs"]), "", &[]), vec!["concurrency"]);
        // Custom patterns: anywhere in a path, or a word of the report.
        assert_eq!(detect_sensitive(&paths(&["src/consensus/raft_log.rs"]), "", &["raft".into()]), vec!["raft"]);
        assert_eq!(detect_sensitive(&[], "Reworked the raft leader election.", &["raft".into()]), vec!["raft"]);
        assert!(detect_sensitive(&[], "Reworked the aircraft code.", &["raft".into()]).is_empty());
    }

    #[test]
    fn prompts_support_auto_and_fixed_question_counts() {
        let auto_p = start_prompt("whiteboard", &Options::default(), None);
        assert!(auto_p.contains("pick the number of questions M to fit the real scope"), "{auto_p}");
        assert!(!auto_p.contains("with 4 questions"), "{auto_p}");

        let fixed_p = start_prompt("whiteboard", &Options { questions: Some(3), ..Default::default() }, None);
        assert!(fixed_p.contains("with 3 questions"), "{fixed_p}");

        let fresh_auto = fresh_prompt("whiteboard", &Options::default(), None);
        assert!(fresh_auto.contains("pick the number of questions M"), "{fresh_auto}");

        assert_eq!(parse_questions(&json!("auto")), None);
        assert_eq!(parse_questions(&json!(0)), None);
        assert_eq!(parse_questions(&json!(5)), Some(5));
        assert_eq!(parse_questions(&json!(99)), Some(10));
    }

    #[test]
    fn nudge_does_not_retrigger_after_dismiss_fresh_defense_or_apply_changes() {
        let report1 = "Done: updated helper.\n\n## Changed\n- Touched a, b, c.\n";
        let report2 = "Done: small follow-up tweak.\n\n## Changed\n- Tweaked one line.\n";

        // 1. After dismissing a nudge (`Not now`), a small follow-up report doesn't re-count old edits.
        let entries = vec![
            tool("edit", json!({"path": "src/a.rs"})),
            tool("edit", json!({"path": "src/b.rs"})),
            tool("edit", json!({"path": "src/c.rs"})),
            assistant(report1),
            user("Rename that variable."),
            tool("edit", json!({"path": "src/a.rs"})),
            assistant(report2),
        ];
        let dismissed = vec![(ENTRY.into(), json!({"kind": "dismiss", "entry": 3}))];
        let st = state(&entries, &dismissed, &[(3, report1.into()), (6, report2.into())], "auto", &[]);
        assert_eq!(st.nudge, None, "dismissal must advance baseline past entry 3");

        // 2. After a fresh examiner defense, a small follow-up in the author chat doesn't re-count old edits.
        let fresh = vec![(ENTRY.into(), json!({"kind": "fresh", "entry": 3, "at": 4, "examiner": "ex1", "mode": "defense", "questions": "auto"}))];
        let st_fresh = state(&entries, &fresh, &[(3, report1.into()), (6, report2.into())], "auto", &[]);
        assert_eq!(st_fresh.nudge, None, "fresh defense must advance baseline past entry 3");

        // 3. Re-editing an already-defended sensitive file (1 tweak) doesn't re-trigger sensitive_hit,
        //    whereas touching a brand-new sensitive file DOES nudge.
        let auth_report = "Done: updated jwt.\n";
        let q1 = "## Whiteboard 1/1 · Tradeoff\n\nWhy short TTL?";
        let end = "**Verdict:** Solid — limits replay window.\n\n## Whiteboard Defense: Ready\n\nClear.\n";
        let entries_same = vec![
            tool("edit", json!({"path": "src/auth/jwt.rs"})),
            assistant(auth_report),
            user("/skill:whiteboard"),
            assistant(q1),
            user("Limits replay."),
            assistant(end),
            user("Tighten comment in jwt.rs"),
            tool("edit", json!({"path": "src/auth/jwt.rs"})),
            assistant(report2),
        ];
        let st_same = state(&entries_same, &[], &[(1, auth_report.into()), (8, report2.into())], "auto", &[]);
        assert_eq!(st_same.nudge, None, "re-editing an already-defended sensitive file shouldn't re-nag on 1 edit");

        let mut entries_new_sens = entries_same.clone();
        entries_new_sens[7] = tool("edit", json!({"path": "src/crypto/signing.rs"}));
        let st_new = state(&entries_new_sens, &[], &[(1, auth_report.into()), (8, report2.into())], "auto", &[]);
        assert!(st_new.nudge.as_ref().is_some_and(|n| n.sensitive.contains(&"crypto".to_string())));

        // 4. An `Apply changes` turn (even with 4 edits) doesn't immediately re-nudge, and its edits
        //    don't leak into the next small follow-up either.
        let apply = apply_changes_prompt(&["Return 200 on duplicate deliveries.".into()]);
        let entries_apply = vec![
            tool("edit", json!({"path": "src/a.rs"})),
            assistant(auth_report),
            user("/skill:whiteboard"),
            assistant(q1),
            user("Should return 200."),
            assistant(end),
            user(&apply),
            tool("edit", json!({"path": "src/x.rs"})),
            tool("edit", json!({"path": "src/y.rs"})),
            tool("edit", json!({"path": "src/z.rs"})),
            tool("edit", json!({"path": "src/w.rs"})),
            assistant(report1),
        ];
        let st_apply = state(&entries_apply, &[], &[(1, auth_report.into()), (11, report1.into())], "auto", &[]);
        assert_eq!(st_apply.nudge, None, "Apply changes reply shouldn't immediately nudge");

        let mut entries_after_apply = entries_apply;
        entries_after_apply.push(user("One tiny doc tweak."));
        entries_after_apply.push(tool("edit", json!({"path": "src/x.rs"})));
        entries_after_apply.push(assistant(report2));
        let st_after = state(&entries_after_apply, &[], &[(1, auth_report.into()), (11, report1.into()), (14, report2.into())], "auto", &[]);
        assert_eq!(st_after.nudge, None, "edits from Apply changes shouldn't leak into the next small follow-up");
    }
}

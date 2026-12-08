//! What a serpis node and its clients say to each other.
//!
//! A chat runs in one place, its node (a headless serpis on this machine or on a box), and any
//! number of clients show it: the GUI, the iOS app. The node keeps the transcript; clients keep
//! a copy that it updates with [`Splice`]s: "from entry N on, the transcript is now these". While
//! a response streams, only the last entry or two change, so a splice is small, and a client
//! that joins late gets everything as one splice from 0.
//!
//! A transcript [`Entry`] is what a chat shows, not what it sends to the model: it includes
//! notices (compaction, cache misses), queued messages and errors, so every client shows the
//! same chat without running any of the chat's logic itself. How an entry is folded is the
//! viewer's choice and is not part of it.

pub mod wire;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serpis_ai::{AssistantContent, ToolResultMessage, Usage};

/// One item of a chat's transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    User {
        text: String,
        /// Sent while the agent ran: it steers the run, and has not been read yet.
        queued: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
    Assistant {
        blocks: Vec<AssistantContent>,
        model: String,
        streaming: bool,
        /// Continues the previous assistant entry (text after a tool call in the same turn).
        continuation: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache: Option<CacheHit>,
        /// How long the response took: from the run starting (the message being sent) to this
        /// reply's end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
    },
    Tool {
        id: String,
        name: String,
        args: Value,
        /// Output so far, while it runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<ToolResultMessage>,
        /// How long it has been running, when the splice was made (clients count on from there).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        running_ms: Option<u64>,
        /// How long it took, once done.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
        /// Waiting for the person to allow it (a [`wire::Request::Answer`] decides).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ask: Option<Ask>,
        /// The work it started on the side (Claude Code's background commands and agents), as
        /// it goes: still running after the call itself returned, or done.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<Box<Task>>,
        /// What a subagent it started said and did, in order: its replies and tool calls.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        steps: Vec<Entry>,
    },
    Info {
        text: String,
        tone: Tone,
    },
}

impl Entry {
    /// This entry and, for a tool call, everything in the steps of the subagent it started,
    /// depth first.
    pub fn walk(&self) -> Vec<&Entry> {
        let mut out = vec![self];
        if let Entry::Tool { steps, .. } = self {
            out.extend(steps.iter().flat_map(Entry::walk));
        }
        out
    }

    /// Whether this is tool call `id`, or holds it among its steps.
    pub fn holds_tool(&self, id: &str) -> bool {
        self.walk().iter().any(|e| matches!(e, Entry::Tool { id: i, .. } if i == id))
    }
}

/// Tool call `id`, among `entries` or their subagents' steps (the latest first).
pub fn find_tool<'a>(entries: &'a [Entry], id: &str) -> Option<&'a Entry> {
    entries.iter().rev().flat_map(Entry::walk).find(|e| matches!(e, Entry::Tool { id: i, .. } if i == id))
}

/// [`find_tool`], to change it. `entries` is searched from the end.
pub fn find_tool_mut<'a>(entries: &'a mut [Entry], id: &str) -> Option<&'a mut Entry> {
    let i = entries.iter().rposition(|e| e.holds_tool(id))?;
    let e = &mut entries[i];
    if matches!(e, Entry::Tool { id: i, .. } if i == id) {
        return Some(e);
    }
    match e {
        Entry::Tool { steps, .. } => find_tool_mut(steps, id),
        _ => None,
    }
}

/// Work an agent runs on the side of a tool call: a command in the background, a subagent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    /// `bash` (a command) or `agent` (a subagent).
    pub kind: String,
    pub description: String,
    /// `running`, `completed`, `failed` or `stopped`.
    pub status: String,
    /// It runs on while the agent does other things (else the tool call waits for it).
    #[serde(default)]
    pub background: bool,
    /// What it did, once done (or a line on what it is doing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The tool it is using now (a subagent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    #[serde(default)]
    pub tool_uses: u64,
    #[serde(default)]
    pub tokens: u64,
    /// How long it has run (or ran).
    #[serde(default)]
    pub duration_ms: u64,
    /// The end of what a command has printed so far (plain text, its last lines), and the size
    /// of all of it in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub output_bytes: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Task {
    pub fn running(&self) -> bool {
        self.status == "running"
    }
}

/// Where an agent's account stands against its usage limits (Claude Code's subscription
/// windows), as last reported.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    /// `allowed`, `allowed_warning` (close to a limit) or `rejected` (at it: requests are
    /// refused until it resets).
    pub status: String,
    /// When the window resets, in unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    /// Which window: `five_hour`, `seven_day`, `seven_day_opus`, `seven_day_sonnet`, …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// How full it is, 0 to 1 (past 1 when usage ran over).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization: Option<f64>,
}

impl Limit {
    pub fn reached(&self) -> bool {
        self.status == "rejected"
    }

    /// The window in words: "session limit", "weekly limit", "weekly Opus limit".
    pub fn name(&self) -> String {
        match self.kind.as_deref() {
            Some("five_hour") | None => "session limit".into(),
            Some("seven_day") => "weekly limit".into(),
            Some("seven_day_opus") => "weekly Opus limit".into(),
            Some("seven_day_sonnet") => "weekly Sonnet limit".into(),
            Some("overage" | "seven_day_overage_included") => "extra usage limit".into(),
            Some(k) => format!("{} limit", k.replace('_', " ")),
        }
    }
}

/// A tool call waiting for the person's go-ahead (Claude Code's permission prompts).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    /// What allowing it "always" would allow, when the agent offers that: "edits in this
    /// session", "Bash(git status:*) in this project".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always: Option<String>,
}

/// The answer to an [`Ask`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decision {
    Allow,
    /// Allow it, and what [`Ask::always`] says from now on.
    Always,
    /// Refuse it, telling the agent `message` (else that the person said no).
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// What the person chose for the questions a tool asks (Claude Code's `AskUserQuestion`):
    /// each question's text to its answer (an option's label, several comma-separated, or
    /// their own words).
    Answers { answers: std::collections::BTreeMap<String, String> },
    /// Approve the plan it asks to carry out (Claude Code's `ExitPlanMode`), going on in
    /// permission mode `mode` (`default`, `acceptEdits`, `auto`, ...). A `Deny` keeps it
    /// planning, with what should change.
    Plan { mode: String },
}

/// An image in a user message, as the model received it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub mime: String,
    /// Base64.
    pub data: String,
}

/// How a response used the prompt cache.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "share", rename_all = "snake_case")]
pub enum CacheHit {
    /// Nothing to read yet.
    New,
    /// Read this share of the prompt from the cache.
    Hit(f64),
    Miss,
}

/// What kind of notice an [`Entry::Info`] is, for its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    /// Small secondary text (compaction, resume markers).
    Meta,
    /// A notice worth a look (a cache miss).
    MetaWarn,
    Warning,
    Error,
    /// Where the agent went on by itself (work it left running finished): a run of its own
    /// starts here, not part of the one before. Shown as `Meta`.
    OwnTurn,
}

/// The transcript from entry `from` on is now `entries` (anything after it is gone).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Splice {
    pub from: usize,
    pub entries: Vec<Entry>,
}

impl Splice {
    /// Apply to a client's copy of the transcript.
    pub fn apply(self, transcript: &mut Vec<Entry>) {
        transcript.truncate(self.from.min(transcript.len()));
        transcript.extend(self.entries);
    }
}

/// The chat around its transcript: what a header, a sidebar row or a chat list shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatState {
    pub title: String,
    /// `provider/id`.
    pub model: Option<String>,
    pub thinking: String,
    pub running: bool,
    pub compacting: bool,
    /// What the agent is doing now: `bash cargo test`, `thinking`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    pub cwd: String,
    pub session_id: String,
    /// The whole conversation's usage.
    pub usage: Usage,
    /// Context the conversation fills, and the model's window.
    pub context: (Option<u64>, u64),
    /// Where the agent compacts its context by itself, in tokens (Claude Code's), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacts_at: Option<u64>,
    /// How many times its context was compacted.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub compactions: u64,
    /// `cache 94% · warm 41m`, when anything was cached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// The session file on the chat's machine, once written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Custom session entries (`serpis.chat.append`): (type, data), oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom: Vec<(String, serde_json::Value)>,
    /// The prompt cache in detail: {hit_rate, state, left, misses}.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub cache_info: serde_json::Value,
    /// A turn cut off by the node stopping continues when it starts again (the chat's own
    /// choice, else its node's `chat-keep-going`).
    #[serde(default = "yes")]
    pub keep_going: bool,
    /// Claude Code's permission mode, for a chat on it: `default`, `acceptEdits`, `plan`,
    /// `auto`, `dontAsk` or `bypassPermissions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// How much the reply being written has thought so far (an estimate), while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_tokens: Option<u64>,
    /// Its usage limits, as Claude Code last reported them (while that still applies: until
    /// the window resets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<Limit>,
    /// When the chat goes on by itself, in unix seconds: it stopped at a usage limit, and
    /// continues once that resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues_at: Option<i64>,
}

fn yes() -> bool {
    true
}

impl Default for ChatState {
    fn default() -> Self {
        ChatState {
            title: String::new(),
            model: None,
            thinking: String::new(),
            running: false,
            compacting: false,
            step: None,
            cwd: String::new(),
            session_id: String::new(),
            usage: Default::default(),
            context: (None, 0),
            compacts_at: None,
            compactions: 0,
            cache: None,
            last_error: None,
            session: None,
            custom: Vec::new(),
            cache_info: serde_json::Value::Null,
            keep_going: true,
            permission_mode: None,
            thinking_tokens: None,
            limit: None,
            continues_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(text: &str) -> Entry {
        Entry::Info { text: text.into(), tone: Tone::Meta }
    }

    #[test]
    fn splices_replace_the_tail() {
        let mut t = vec![info("a"), info("b"), info("c")];
        Splice { from: 1, entries: vec![info("B")] }.apply(&mut t);
        assert_eq!(t, vec![info("a"), info("B")]);
        // A splice past the end (a client that missed nothing) appends.
        Splice { from: 9, entries: vec![info("d")] }.apply(&mut t);
        assert_eq!(t, vec![info("a"), info("B"), info("d")]);
        Splice { from: 0, entries: vec![] }.apply(&mut t);
        assert!(t.is_empty());
    }

    #[test]
    fn entries_survive_json() {
        let entries = vec![
            Entry::User { text: "hi".into(), queued: true, images: vec![Image { mime: "image/png".into(), data: "AAAA".into() }] },
            Entry::Assistant {
                blocks: vec![AssistantContent::Text { text: "hello".into(), text_signature: None }],
                model: "m".into(),
                streaming: false,
                continuation: false,
                usage: Some(Usage::default()),
                error: None,
                cache: Some(CacheHit::Hit(0.94)),
                elapsed_ms: Some(12_400),
            },
            Entry::Tool { id: "1".into(), name: "bash".into(), args: serde_json::json!({"command": "ls"}), partial: Some("a\n".into()), result: None, running_ms: Some(1200), elapsed_ms: None, ask: None, task: None, steps: vec![] },
            Entry::Info { text: "Compacted".into(), tone: Tone::MetaWarn },
        ];
        let s = Splice { from: 3, entries };
        let back: Splice = serpis_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }
}

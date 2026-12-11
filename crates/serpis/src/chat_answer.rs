//! Answering an agent's questions (Claude Code's `AskUserQuestion`, Codex's `requestUserInput`,
//! Antigravity's choices) in the composer: the question and its options above the prompt, picked
//! with a click or M-1…M-9, or answered in your own words typed in the prompt.

use serde_json::Value;

/// The questions being answered, one at a time.
pub struct Form {
    /// The tool call they belong to.
    pub tool: String,
    pub questions: Vec<Value>,
    /// The question shown.
    pub at: u32,
    /// Each question's picked options, as bits.
    pub picks: Vec<u32>,
    /// Each question's own words (the prompt holds the shown question's).
    pub typed: Vec<String>,
}

impl Form {
    pub fn new(tool: String, args: &Value) -> Form {
        let questions = args["questions"].as_array().cloned().unwrap_or_default();
        let n = questions.len();
        Form { tool, questions, at: 0, picks: vec![0; n], typed: vec![String::new(); n] }
    }

    pub fn question(&self) -> &Value {
        &self.questions[self.at as usize]
    }

    pub fn last(&self) -> bool {
        self.at as usize + 1 >= self.questions.len()
    }

    /// Question `at`'s answer: its picks' labels, then its own words, comma-separated.
    pub fn answer(&self, at: usize, typed: &str) -> Option<String> {
        let q = &self.questions[at];
        let picks = self.picks[at];
        let mut parts: Vec<&str> = options(q).iter().enumerate().filter(|(i, _)| picks.checked_shr(*i as u32).is_some_and(|p| p & 1 != 0)).map(|(_, o)| o["label"].as_str().unwrap_or("")).collect();
        let typed = typed.trim();
        if !typed.is_empty() && other(q) {
            parts.push(typed);
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

pub fn options(q: &Value) -> &[Value] {
    q["options"].as_array().map(Vec::as_slice).unwrap_or(&[])
}

pub fn multi(q: &Value) -> bool {
    q["multiSelect"].as_bool() == Some(true)
}

/// Whether it takes an answer in your own words (`"other": false`: only its options).
pub fn other(q: &Value) -> bool {
    q["other"].as_bool() != Some(false) || options(q).is_empty()
}

pub fn install(ed: &mut crate::editor::Editor) {
    use crate::commands::with_chat;
    let o = crate::editor::BUILTIN;
    ed.define_command(
        "chat-answer-pick",
        "Pick an option of the question being answered (M-1…M-9: that one): a question of one choice goes on to the next, one of several toggles it. Param: its number.",
        o,
        |ed, a| {
            let n = a.params.first().and_then(Value::as_u64).or_else(|| a.str(0).and_then(|s| s.parse().ok())).or_else(|| match a.keys.last().map(|k| &k.key) {
                Some(crate::keys::Key::Char(c)) => c.to_digit(10).map(u64::from),
                _ => None,
            });
            let Some(n) = n.filter(|n| (1..=32).contains(n)) else {
                ed.message("Which option? 1 to 9");
                return Ok(());
            };
            with_chat(ed, |c, ed| c.answer_pick(ed, n as u32 - 1))
        },
    );
    ed.define_command("chat-answer-next", "Answer the question shown with what is picked or typed, and go on to the next (the last sends the answers).", o, |ed, _| with_chat(ed, |c, ed| c.answer_next(ed)));
    ed.define_command("chat-answer-previous", "Back to the previous question being answered.", o, |ed, _| with_chat(ed, |c, _| c.answer_previous()));
    for d in 1..=9 {
        ed.bind("chat-answering", &format!("M-{d}"), "chat-answer-pick", o);
    }
    for (k, c) in [("RET", "chat-answer-next"), ("M-n", "chat-answer-next"), ("M-p", "chat-answer-previous")] {
        ed.bind("chat-answering", k, c, o);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answers_join_picks_and_own_words() {
        let args = json!({"questions": [
            {"question": "Sizes?", "multiSelect": true, "options": [{"label": "S"}, {"label": "M"}, {"label": "L"}]},
            {"question": "Pick", "other": false, "options": [{"label": "A"}]},
        ]});
        let mut f = Form::new("t".into(), &args);
        assert_eq!(f.answer(0, ""), None);
        f.picks[0] = 0b101;
        assert_eq!(f.answer(0, " XL "), Some("S, L, XL".into()));
        f.at = 1;
        assert!(f.last());
        assert_eq!(f.answer(1, "mine"), None, "only its options");
    }
}

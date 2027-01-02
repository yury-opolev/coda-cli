//! The requests of the engine as cards in the chat. A card can allow something only when the chat shows all of its
//! text. A bridge of before cuts a long one, so it gets another card, which can only refuse.

use coda_proto::messages::server_method;
use coda_render::text::visible;
use serde_json::{json, Value};

use crate::remote::requests::{visible_line, REFUSE};
use crate::state::PendingPrompt;

/// So many characters of a text a bridge of before shows for sure. It shows 4,000, and the marks that it puts in
/// place of secrets can make a text longer.
const SHOWN_CHARS: usize = 3_800;
const START_CHARS: usize = 400;
const TOOL_CHARS: usize = 100;

pub(super) struct Card {
    pub method: &'static str,
    pub params: Value,
    can_allow: bool,
}

impl Card {
    /// `is_cut`: only the start of the text is here. `takes_long`: the chat shows a text of each length to its
    /// end. The options stay as they are, because the answer is one of them.
    pub fn of(prompt: &PendingPrompt, is_cut: bool, takes_long: bool) -> Self {
        let (method, mut params, text, what) = match prompt {
            PendingPrompt::Permission { tool, preview } => {
                let text = visible(preview).0;
                let name: String = visible_line(tool).chars().take(TOOL_CHARS).collect();
                let params = json!({ "toolName": visible(tool).0, "inputPreview": text });
                (server_method::PERMISSION, params, text, format!("Allow {name}?"))
            }
            PendingPrompt::PlanApproval { plan } => {
                let text = visible(plan).0;
                (server_method::PLAN_APPROVAL, json!({ "plan": text }), text, "Approve this plan?".to_owned())
            }
            PendingPrompt::Question { question, options, multi_select, allow_free_text, .. } => {
                let params = json!({
                    "question": visible(question).0, "options": options, "multiSelect": multi_select,
                    "allowFreeText": allow_free_text, "isCut": is_cut,
                });
                return Self { method: server_method::QUESTION, params, can_allow: true };
            }
        };
        let length = text.chars().count();
        if takes_long || (length <= SHOWN_CHARS && !is_cut) {
            params["isCut"] = json!(is_cut);
            return Self { method, params, can_allow: !is_cut };
        }
        let why = if is_cut {
            "Only the start of it reached Coda, so nobody can allow it. You can refuse it here.".to_owned()
        } else {
            let length = grouped(length);
            format!("The text has {length} characters, too many for this card. You can refuse it here, or allow it at the computer.")
        };
        let start: String = text.chars().take(START_CHARS).collect();
        let question = format!("{what} {why}\n\nIt begins:\n{start}");
        let params = json!({
            "question": question, "options": [REFUSE], "multiSelect": false, "allowFreeText": false, "isCut": false,
        });
        Self { method: server_method::QUESTION, params, can_allow: false }
    }

    /// The decision in `answer`; `None` when it does not fit the card.
    pub fn decision(&self, prompt: &PendingPrompt, answer: &Value) -> Option<(bool, Option<String>)> {
        if let PendingPrompt::Question { .. } = prompt {
            return Some((true, Some(answer.get("answer")?.as_str()?.to_owned())));
        }
        let key = if matches!(prompt, PendingPrompt::Permission { .. }) { "allow" } else { "approve" };
        let is_refused = answer.get("answer").and_then(Value::as_str) == Some(REFUSE);
        let allowed = if is_refused && !self.can_allow { false } else { answer.get(key)?.as_bool()? };
        (self.can_allow || !allowed).then_some((allowed, None))
    }
}

/// `12,345`.
fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

//! What a step was (#84), as the app says: a stable code, and maybe
//! display text and a little data, saved and sent with the step.

use serde_json::{Map, Value};

/// What a step was (#84): set when it's made, never changed, the same on
/// every replica.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Action {
    /// A stable id the app picks for the kind of action, e.g.
    /// `"highlight.add"`. currens keeps it and never reads it.
    pub code: String,
    /// Display text, if the app wants one kept. An app should rather show
    /// one made from `code`, so an undo menu can be translated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A small JSON object for the app: a stroke count, a colour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Map<String, Value>>,
}

impl Action {
    /// An action with `code`, and no text or data.
    pub fn new(code: &str) -> Self {
        Action {
            code: code.to_string(),
            text: None,
            data: None,
        }
    }

    /// With display text `text`.
    pub fn text(mut self, text: &str) -> Self {
        self.text = Some(text.to_string());
        self
    }

    /// With data `data`.
    pub fn data(mut self, data: Map<String, Value>) -> Self {
        self.data = Some(data);
        self
    }
}

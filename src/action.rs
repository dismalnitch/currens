//! What a step was (#84), as the app says: a stable code, and maybe
//! display text and a little data, saved and sent with the step.

use crate::codec::{Codec, DecodeError, get_bytes, get_str, get_usize, put_str, put_usize};

/// What a step was (#84): set when it's made, never changed, the same on
/// every replica.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    /// A stable id the app picks for the kind of action, e.g.
    /// `"highlight.add"`. currens keeps it and never reads it.
    pub code: String,
    /// Display text, if the app wants one kept. An app should rather show
    /// one made from `code`, so an undo menu can be translated.
    pub text: Option<String>,
    /// A little data of the app's, in bytes of its own: a stroke count, a
    /// colour.
    pub data: Option<Vec<u8>>,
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
    pub fn data(mut self, data: &[u8]) -> Self {
        self.data = Some(data.to_vec());
        self
    }
}

/// The code; then flags, 1 if there's text and 2 if there's data; then
/// each there is, after its length.
impl Codec for Action {
    fn encode(&self, out: &mut Vec<u8>) {
        put_str(out, &self.code);
        out.push(u8::from(self.text.is_some()) | u8::from(self.data.is_some()) << 1);
        if let Some(text) = &self.text {
            put_str(out, text);
        }
        if let Some(data) = &self.data {
            put_usize(out, data.len());
            out.extend_from_slice(data);
        }
    }

    fn decode(input: &mut &[u8]) -> Result<Self, DecodeError> {
        let code = get_str(input)?.to_string();
        let flags = u8::decode(input)?;
        if flags > 3 {
            return Err(DecodeError::Invalid("an action with parts this version doesn't know"));
        }
        let text = if flags & 1 != 0 { Some(get_str(input)?.to_string()) } else { None };
        let data = if flags & 2 != 0 {
            let n = get_usize(input)?;
            Some(get_bytes(input, n)?.to_vec())
        } else {
            None
        };
        Ok(Action { code, text, data })
    }
}

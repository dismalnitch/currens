//! Chunks as JSON, for people to read when something's wrong.

use serde_json::{Value, json};

use crate::items::Element;
use crate::chunk::{ChunkError, Holds};
use crate::codec::Codec;
use crate::encode::dump_chunk;
use crate::state::stored;

/// Every whole chunk in `bytes`, in order, as JSON: what its label says,
/// and of one of edits, each run spelled out, its items read as `T`.
pub fn dump<T: Element + Codec + serde::Serialize>(bytes: &[u8]) -> Result<Value, ChunkError> {
    let stored = stored(bytes)?;
    let chunks = stored.chunks.iter().map(|raw| {
        let l = &raw.label;
        let spans = |s: &[crate::chunk::Span]| s.iter().map(|s| json!([s.writer, s.from, s.to])).collect::<Vec<_>>();
        let mut out = json!({
            "holds": format!("{:?}", l.holds).to_lowercase(),
            "bytes": raw.bytes.len(),
            "document": String::from_utf8_lossy(&l.document),
            "edits": spans(&l.edits),
            "follows": spans(&l.follows),
        });
        if let Some(p) = &l.part {
            out["part"] = json!([p.from, p.to, p.of]);
        } else if l.holds == Holds::Edits {
            match dump_chunk::<T>(&raw.names, raw.contents) {
                Ok(contents) => out["contents"] = contents,
                Err(e) => out["malformed"] = json!(e.to_string()),
            }
        }
        out
    });
    let chunks: Vec<Value> = chunks.collect();
    Ok(json!({ "chunks": chunks, "damaged": stored.damaged, "malformed": stored.malformed }))
}

//! Values (#69): what a map key holds (#70), and later a list's items
//! (#82). Written in the core log's binary (see `encode.rs`), tagged:
//!
//! ```text
//! value = tag (byte), then
//!         0 null, 1 false, 2 true: nothing
//!         3 integer:       zigzag varint
//!         4 float:         8 bytes, little-endian
//!         5 string:        length, UTF-8
//!         6 bytes:         length, the bytes
//!         7 blob (#72):    a 32-byte hash
//!         8 reference:     a ref: an item, a container, a tree node
//!         9 new container: its kind (0 text, 1 map, 2 list; 3 tree
//!                          reserved, unused since #71 built trees of
//!                          maps in lists): the event holding it creates
//!                          it. In a list, only a map: a tree's node
//! ```
//!
//! Tags a reader doesn't know are refused, as new op kinds are.

/// What kind of structure a container is (#69).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ContainerKind {
    /// A sequence of items edited as the root text is: inserts, deletes,
    /// undos and pastes.
    Text,
    /// Keys to values, the latest write to a key winning (#70).
    Map,
    /// A sequence of values (#82): inserts, deletes, undos and copies, as
    /// a text's, with an item moved by a delete and a copy shown once.
    List,
    /// A tree (#71, #115): nodes moved by Kleppmann's rule, each with
    /// its fields in a map.
    Tree,
}

impl ContainerKind {
    pub(crate) fn code(self) -> u64 {
        match self {
            ContainerKind::Text => 0,
            ContainerKind::Map => 1,
            ContainerKind::List => 2,
            ContainerKind::Tree => 3,
        }
    }

    pub(crate) fn from_code(code: u64) -> Option<Self> {
        match code {
            0 => Some(ContainerKind::Text),
            1 => Some(ContainerKind::Map),
            2 => Some(ContainerKind::List),
            3 => Some(ContainerKind::Tree),
            _ => None,
        }
    }
}

/// A value in a map (#70).
#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    /// Content beside the log, by its hash (#72).
    Blob([u8; 32]),
    /// An event: an item, a tree node, or a container (the event that made
    /// it). An undo that puts a container back names it this way, so it's
    /// the same container.
    Ref(crate::Lv),
    /// A new container of this kind, made by the event holding this value:
    /// its id is that event (#69).
    New(ContainerKind),
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        use Value::*;
        match (self, other) {
            (Null, Null) => true,
            (Bool(a), Bool(b)) => a == b,
            (Int(a), Int(b)) => a == b,
            // By bits, so a value always equals itself, NaN too.
            (Float(a), Float(b)) => a.to_bits() == b.to_bits(),
            (Str(a), Str(b)) => a == b,
            (Bytes(a), Bytes(b)) => a == b,
            (Blob(a), Blob(b)) => a == b,
            (Ref(a), Ref(b)) => a == b,
            (New(a), New(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Value {}

impl Value {
    pub(crate) fn map(self, f: impl Fn(crate::Lv) -> crate::Lv) -> Value {
        match self {
            Value::Ref(lv) => Value::Ref(f(lv)),
            v => v,
        }
    }
}

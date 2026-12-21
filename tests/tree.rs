//! Trees (#71, #115) in the log: a container of its own, whose one event
//! is a move of a node under a parent at a key.

use currens::{ContainerKind, OpLog, TreeParent, TreeState, Value};

/// A tree with nodes x and y at the top, y moved under x, x's field set,
/// and y deleted: every kind of move.
fn a_tree() -> (OpLog<char>, TreeState) {
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let mut ts = TreeState::new();
    let v = log.add_set(None, a, &[], "t", Value::New(ContainerKind::Tree));
    let x = ts.create(&mut log, v[0], a, TreeParent::Root, 0)[0];
    let y = ts.create(&mut log, v[0], a, TreeParent::Root, 1)[0];
    ts.move_node(&mut log, y, a, TreeParent::Node(x), 0);
    let p = log.version().to_vec();
    log.add_set(Some(x), a, &p, "name", Value::Str("x".into()));
    ts.delete(&mut log, y, a);
    (log, ts)
}

#[test]
fn a_chunk_of_moves_reads_back_byte_for_byte() {
    let (log, ts) = a_tree();
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    let mut back = OpLog::<char>::new();
    assert_eq!(back.decode_chunk(&bytes), Ok(6));
    let mut again = Vec::new();
    back.view().encode_chunk(0..back.len(), &mut again);
    assert_eq!(again, bytes);
    let mut ts2 = TreeState::new();
    ts2.catch_up(back.view());
    assert_eq!(ts2.children(0, TreeParent::Root), ts.children(0, TreeParent::Root));
    assert_eq!(ts2.children(0, TreeParent::Root), [1]);
    assert_eq!(ts2.parent(back.view(), 2), Some(TreeParent::Trash));
    assert_eq!(back.view().container_kind(1), Some(ContainerKind::Map), "a node's fields are a map");
    assert!(back.view().is_tree_node(1) && !back.view().is_tree_node(3));
}

#[test]
fn decoding_refuses_a_move_of_what_isnt_a_node() {
    let (log, _) = a_tree();
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    // Find y's move under x: tag 10 with a target, flags 3 (a node, under
    // a node), then two back-references.
    let tree_tag = (10 << 1) | 1;
    let at = bytes.windows(3).position(|w| w[0] == tree_tag && w[2] == 3).expect("the move");
    let mut b = bytes.clone();
    // Its node: back 2 is y; back 1 would be x's... make it the tree
    // itself (back 3 from event 3 is event 0).
    b[at + 3] = 3 << 1;
    let mut log = OpLog::<char>::new();
    assert_eq!(log.decode_chunk(&b), Err(currens::codec::DecodeError::Invalid("a move of something that isn't a node of its tree")));
}

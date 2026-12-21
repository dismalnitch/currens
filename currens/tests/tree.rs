//! Trees (#71) in the log: a node is a map a list's insert makes, and a
//! move to another list is a reference to it put there.

use currens::{ContainerKind, OpLog, Placed, Value};

#[test]
fn a_chunk_with_a_node_reads_back_byte_for_byte() {
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let roots = log.add_set(None, a, &[], "roots", Value::New(ContainerKind::List));
    let n = log.add_list_insert(roots[0], a, &roots, 0, vec![Value::New(ContainerKind::Map)]);
    let k = log.add_set(Some(n[0]), a, &n, "kids", Value::New(ContainerKind::List));
    let c = log.add_list_insert(k[0], a, &k, 0, vec![Value::New(ContainerKind::Map)]);
    // c to the roots: a reference to it there.
    let v = log.tree_move(c[0], a, &c, roots[0], 1);
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    // compression, agents, "a", 5 runs:
    //   set "roots" to a new list (9, 2)
    //   values in the roots (target 1): pos 0, count 1, a new map (9, 1)
    //   set "kids" in that node (target 2) to a new list
    //   values in kids (target 3): a new map
    //   values in the roots (target 1): pos 1, count 1, a reference (8)
    //   to the chunk's event 3 (6, back 3)
    // then the table: 3 containers, the chunk's events 0, 1 and 2.
    assert_eq!(
        bytes,
        [
            0, 1, 1, b'a', 5, 0, 0, 0, 14, 5, b'r', b'o', b'o', b't', b's', 9, 2, 0, 0, 1, 2, 19,
            1, 0, 1, 9, 1, 0, 0, 1, 2, 15, 2, 4, b'k', b'i', b'd', b's', 9, 2, 0, 0, 1, 2, 19, 3,
            0, 1, 9, 1, 0, 0, 1, 2, 19, 1, 1, 1, 8, 2, 3, 0, 2, 4
        ]
    );
    let mut back = OpLog::<char>::new();
    assert_eq!(back.decode_chunk(&bytes), Ok(5));
    let mut again = Vec::new();
    back.view().encode_chunk(0..back.len(), &mut again);
    assert_eq!(again, bytes);
    assert!(back.view().is_node(1) && back.view().is_node(3));
    let placed = back.view().placement(back.version());
    assert_eq!(placed[&3], Placed { list: 0, place: 4 });
    assert_eq!(placed[&1], Placed { list: 0, place: 1 });
    assert_eq!(back.view().list(0, back.version()).len(), 2);
    assert!(
        back.view().list(2, back.version()).is_empty(),
        "c left kids, hidden there"
    );
    assert_eq!(back.view().list_owner(2), Some(1));
    assert_eq!(back.view().list_owner(0), None);
    let _ = v;
}

#[test]
fn moves_making_a_cycle_at_once_skip_the_later() {
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let b = log.agent("b");
    let roots = log.add_set(None, a, &[], "roots", Value::New(ContainerKind::List));
    let x = log.add_list_insert(roots[0], a, &roots, 0, vec![Value::New(ContainerKind::Map)]);
    let y = log.add_list_insert(roots[0], a, &x, 1, vec![Value::New(ContainerKind::Map)]);
    let xk = log.add_set(Some(x[0]), a, &y, "kids", Value::New(ContainerKind::List));
    let yk = log.add_set(Some(y[0]), a, &xk, "kids", Value::New(ContainerKind::List));
    // At once: a puts x under y, b puts y under x.
    let one = log.tree_move(x[0], a, &yk, yk[0], 0);
    let two = log.tree_move(y[0], b, &yk, xk[0], 0);
    let mut both = one.clone();
    both.extend(&two);
    let placed = log.view().placement(&both);
    // Each move alone goes through.
    assert_eq!(log.view().placement(&one)[&x[0]].list, yk[0]);
    assert_eq!(log.view().placement(&two)[&y[0]].list, xk[0]);
    // Together, one is skipped: its node stays a root.
    let (xl, yl) = (placed[&x[0]].list, placed[&y[0]].list);
    assert!(
        (xl == yk[0] && yl == roots[0]) || (yl == xk[0] && xl == roots[0]),
        "{xl} {yl}"
    );
    assert!(!log.view().can_place(x[0], xk[0], &both));
}

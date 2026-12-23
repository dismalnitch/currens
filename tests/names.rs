//! Step actions and users in chunks (#84): beside the step ends.

use currens::{Action, OpLog};

fn named() -> (OpLog<char>, Vec<u8>) {
    let mut log = OpLog::new();
    let a = log.agent("a");
    assert!(log.set_user(a, "ana"));
    log.begin_group(a);
    log.name_step(a, Action::new("title.add").text("Add title"));
    log.add_insert(None, a, &[], 0, "xy".chars());
    log.end_group(a);
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    (log, bytes)
}

fn find(bytes: &[u8], what: &str) -> usize {
    bytes
        .windows(what.len())
        .position(|w| w == what.as_bytes())
        .expect("in the chunk")
}

#[test]
fn an_action_rides_beside_its_step_end_and_a_user_beside_its_agent() {
    let (log, bytes) = named();
    assert!(find(&bytes, "ana") < find(&bytes, "title.add"));
    let mut back = OpLog::<char>::new();
    back.decode_chunk(&bytes).unwrap();
    let a = back.agent("a");
    assert_eq!(back.step_name(a, 1).unwrap().code, "title.add");
    assert_eq!(back.user(a), Some("ana"));
    assert_eq!(back.step_history(), log.step_history());
    // And through pull.
    let mut pulled = OpLog::<char>::new();
    pulled.pull(back.view());
    let a = pulled.agent("a");
    assert_eq!(pulled.step_name(a, 1), back.step_name(a, 1));
    assert_eq!(pulled.user(a), Some("ana"));
}

#[test]
fn an_action_or_user_already_held_never_changes() {
    let (_, bytes) = named();
    let mut log = OpLog::<char>::new();
    log.decode_chunk(&bytes).unwrap();
    let mut other = bytes.clone();
    let at = find(&other, "Add title");
    other[at] = b'O'; // "Odd title": the same step, said otherwise
    let at = find(&other, "ana");
    other[at] = b'e'; // "ena"
    log.decode_chunk(&other).unwrap();
    let a = log.agent("a");
    assert_eq!(
        log.step_name(a, 1).unwrap().text.as_deref(),
        Some("Add title")
    );
    assert_eq!(log.user(a), Some("ana"));
}

/// One writer's plain steps, each after the last, say nothing but where
/// they end.
#[test]
fn plain_steps_take_a_byte_each() {
    let mut log = OpLog::new();
    let a = log.agent("a");
    let mut v = Vec::new();
    for k in 0..5 {
        log.begin_group(a);
        v = log.add_insert(None, a, &v, k, "x".chars());
        log.end_group(a);
    }
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    // No labels, one agent, the first, five ends, each one past the last.
    assert!(bytes.ends_with(&[0, 1, 0, 5, 0, 2, 2, 2, 2]));
}

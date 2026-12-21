//! Step actions and users in chunks (#84): beside the step ends, in the
//! extension.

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

fn refused(bytes: &[u8]) -> &'static str {
    match OpLog::<char>::new().decode_chunk(bytes) {
        Err(currens::codec::DecodeError::Invalid(why)) => why,
        other => panic!("not refused: {:?}", other.map(|_| ())),
    }
}

#[test]
fn an_action_rides_beside_its_step_end_and_a_user_beside_its_agent() {
    let (log, bytes) = named();
    let at = find(
        &bytes,
        r#""labels":{"a":{"1":{"code":"title.add","text":"Add title"}}}"#,
    );
    assert!(find(&bytes, r#""steps":{"a":[1]}"#) < at);
    assert!(at < find(&bytes, r#""agents":{"a":{"user":"ana"}}"#));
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
fn decoding_refuses_an_action_for_an_end_the_chunk_doesnt_carry() {
    let (_, mut bytes) = named();
    let at = find(&bytes, r#"{"1":{"code""#);
    bytes[at + 2] = b'0'; // it now says seq 0, which ends no step
    assert_eq!(
        refused(&bytes),
        "a step's name for an end the chunk doesn't carry"
    );
}

#[test]
fn decoding_refuses_an_action_with_no_code_and_a_user_for_no_agent() {
    let (_, bytes) = named();
    let mut b = bytes.clone();
    let at = find(&b, r#""code""#);
    b[at + 1] = b'k'; // "kode": no code
    assert_eq!(refused(&b), "an extension that isn't the JSON it should be");
    let mut b = bytes.clone();
    let at = find(&b, r#""agents":{"a""#);
    b[at + 11] = b'z'; // a user for agent "z", which the chunk doesn't name
    assert_eq!(refused(&b), "a user for an agent the chunk doesn't name");
}

#[test]
fn an_action_or_user_already_held_never_changes() {
    let (_, bytes) = named();
    let mut log = OpLog::<char>::new();
    log.decode_chunk(&bytes).unwrap();
    let mut other = bytes.clone();
    let at = find(&other, "Add title");
    other[at] = b'O'; // "Odd title": the same step, said otherwise
    let at = find(&other, r#""user":"ana""#);
    other[at + 8] = b'e'; // "ena"
    log.decode_chunk(&other).unwrap();
    let a = log.agent("a");
    assert_eq!(
        log.step_name(a, 1).unwrap().text.as_deref(),
        Some("Add title")
    );
    assert_eq!(log.user(a), Some("ana"));
}

//! Step actions and users (#84): a step can carry what the app says it
//! was (a stable code, maybe display text and a little data), saved and
//! sent with the step, and each writer the user it writes for. Read back
//! from the history and for the undo menu.

use currens::text::serde_json::{Map, json};
use currens::text::{Action, Changes, MapId, Step, Doc, Value};

fn send(made: &Changes, to: &mut Doc) {
    let got = to
        .receive(made.send.as_ref().expect("something to send"))
        .unwrap();
    assert!(got.reply.is_empty());
}

fn step(writer: &str, user: Option<&str>, code: Option<&str>) -> Step {
    Step {
        writer: writer.into(),
        user: user.map(str::to_string),
        action: code.map(Action::new),
    }
}

#[test]
fn a_step_says_what_it_was_and_who_for_on_every_replica() {
    let mut a = Doc::new_for("ana@phone", "ana");
    let mut b = Doc::new_for("bo@laptop", "bo");
    let mut data = Map::new();
    data.insert("strokes".into(), json!(3));
    let action = Action::new("title.add").text("Add title").data(data);
    a.begin_group_named(action.clone());
    let one = a.content_mut().insert(0, "Night").unwrap();
    let two = a
        .set(MapId::ROOT, "title", Value::Str("Night".into()))
        .unwrap();
    let end = a.end_group();
    let plain = a.content_mut().insert(5, "!").unwrap();
    for made in [&one, &two, &end, &plain] {
        send(made, &mut b);
    }
    let want = [
        Step {
            action: Some(action),
            ..step("ana@phone", Some("ana"), None)
        },
        step("ana@phone", Some("ana"), None),
    ];
    assert_eq!(a.history(), want);
    assert_eq!(b.history(), want);
    assert_eq!(b.user_of("ana@phone"), Some("ana"));
    assert_eq!(b.user_of("bo@laptop"), Some("bo"));
    assert_eq!(b.user_of("cy"), None);
}

#[test]
fn the_undo_menu_says_what_it_would_undo() {
    let mut a = Doc::new("ana");
    let _ = a.content_mut().insert(0, "x").unwrap();
    a.begin_group_named(Action::new("highlight.add").text("Add highlight"));
    let _ = a.content_mut().insert(1, "y").unwrap();
    let _ = a.end_group();
    let code = |a: Option<Action>| a.map(|a| a.code);
    assert_eq!(code(a.undo_action()).as_deref(), Some("highlight.add"));
    assert_eq!(
        a.undo_action().unwrap().text.as_deref(),
        Some("Add highlight")
    );
    assert_eq!(a.redo_action(), None);
    let _ = a.undo().unwrap();
    // The step before has none; redo would bring back the one that has.
    assert_eq!(a.undo_action(), None);
    assert_eq!(code(a.redo_action()).as_deref(), Some("highlight.add"));
    let _ = a.redo().unwrap();
    assert_eq!(a.redo_action(), None);
    // The redo is a step of its own now; undoing it undoes the step again.
    assert!(a.undo().is_some());
    assert_eq!(a.content().unwrap().to_string(), "x");
}

#[test]
fn an_action_is_set_once_and_an_empty_step_has_none() {
    let mut a = Doc::new("ana");
    a.begin_group_named(Action::new("first"));
    a.name_step(Action::new("second"));
    let _ = a.content_mut().insert(0, "x").unwrap();
    let _ = a.end_group();
    a.begin_group_named(Action::new("nothing"));
    let _ = a.end_group();
    let _ = a.content_mut().insert(1, "y").unwrap();
    assert_eq!(
        a.history(),
        [step("ana", None, Some("second")), step("ana", None, None)]
    );
}

#[test]
fn a_user_is_said_once() {
    let mut a = Doc::new_for("ana@phone", "ana");
    assert!(!a.set_user("someone else"));
    assert!(a.set_user("ana"));
    let _ = a.content_mut().insert(0, "x").unwrap();
    let mut file = Vec::new();
    a.save(&mut file);
    // Opened again by the same writer, the file's user stays.
    let b = Doc::open_for("ana@phone", "mallory", &file).unwrap();
    assert_eq!(b.user_of("ana@phone"), Some("ana"));
}

#[test]
fn actions_and_users_survive_a_file() {
    let mut a = Doc::new_for("ana@phone", "ana");
    a.begin_group_named(Action::new("write"));
    let _ = a.content_mut().insert(0, "words").unwrap();
    let _ = a.end_group();
    let mut file = Vec::new();
    a.save(&mut file);
    // A step made after the save goes in the next.
    a.begin_group_named(Action::new("more"));
    let _ = a.content_mut().insert(5, "!").unwrap();
    let _ = a.end_group();
    a.save(&mut file);
    let b = Doc::open("bo", &file).unwrap();
    assert_eq!(
        b.history(),
        [
            step("ana@phone", Some("ana"), Some("write")),
            step("ana@phone", Some("ana"), Some("more"))
        ]
    );
}

#[test]
#[should_panic(expected = "a step is named inside its group")]
fn a_step_is_named_inside_its_group() {
    Doc::new("ana").name_step(Action::new("nope"));
}

#[test]
fn a_lost_end_is_repaired_by_saying_hello() {
    let mut a = Doc::new("ana");
    let mut b = Doc::new("bo");
    a.begin_group_named(Action::new("typing"));
    let one = a.content_mut().insert(0, "ab").unwrap();
    send(&one, &mut b);
    // The end's message is lost: b has every event, but not that the
    // step ended, or what it was.
    let _lost = a.end_group();
    assert_eq!(b.history(), []);
    // Hello brings it, though nothing's missing.
    let got = a.receive(&b.hello()).unwrap();
    for m in got.reply {
        let _ = b.receive(&m).unwrap();
    }
    assert_eq!(b.history(), [step("ana", None, Some("typing"))]);
}

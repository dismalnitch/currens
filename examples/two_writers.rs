//! Two writers on one document, talking in messages: the whole interface
//! in a page. `cargo run --example two_writers`.

use currens::text::{Changes, Edit, MapId, Doc, Value};

/// Carries messages between two replicas until neither has more to say,
/// printing what each editor is told.
fn talk(a: &mut Doc, b: &mut Doc) {
    let mut to_b = vec![a.hello()];
    let mut to_a = vec![b.hello()];
    while !to_a.is_empty() || !to_b.is_empty() {
        for m in std::mem::take(&mut to_b) {
            let got = b.receive(&m).expect("a good message");
            report("b", &got.changes.content);
            to_a.extend(got.reply);
        }
        for m in std::mem::take(&mut to_a) {
            let got = a.receive(&m).expect("a good message");
            report("a", &got.changes.content);
            to_b.extend(got.reply);
        }
    }
}

fn report(who: &str, edits: &[Edit]) {
    for e in edits {
        println!("  {who}'s editor: {e:?}");
    }
}

/// Hands what one replica just made to the other, as a relay would.
fn send(made: Changes, to: &mut Doc, who: &str) {
    let got = to.receive(&made.send.expect("something new")).expect("a good message");
    report(who, &got.changes.content);
    for (map, keys) in &got.changes.maps {
        println!("  {who}'s editor: keys {keys:?} of {map:?} were written");
    }
}

fn main() {
    let mut ana = Doc::new("ana@laptop");
    let mut bo = Doc::new("bo@tablet");

    // Before they've met, what each edit returns can go nowhere: saying
    // hello brings it over.
    let draft = "Chapter one\nIt was a dark night.\nChapter two\nThe end.\n";
    let _ = ana.content_mut().insert(0, draft).unwrap();
    // A mark is a number on a character, for the app to give a meaning to:
    // here, 1 is where a chapter starts.
    let two_at = draft.find("Chapter two").unwrap();
    let (one, _) = ana.content_mut().mark(0, 1).unwrap();
    let (two, _) = ana.content_mut().mark(two_at, 1).unwrap();
    println!("ana writes two chapters; they meet:");
    talk(&mut ana, &mut bo);

    // Ana's caret at the end of "dark"; at the same time, Bo swaps the
    // chapters and Ana adds a word.
    let dark = draft.find("dark").unwrap() + "dark".len();
    let caret = ana.content_mut().anchor(dark).unwrap();
    let two_there = bo.content().unwrap().marks()[1].at;
    let moved = bo.content_mut().move_text(two_there..draft.len(), 0).unwrap();
    let typed = ana.content_mut().insert(dark, " and stormy").unwrap();
    println!("\nbo swaps the chapters while ana types; each sends what it made:");
    send(moved, &mut ana, "a");
    send(typed, &mut bo, "b");

    // Beside the text, every document has a map.
    let titled = bo
        .set(MapId::ROOT, "title", Value::Str("A dark night".into()))
        .unwrap();
    println!("\nbo gives it a title:");
    send(titled, &mut ana, "a");
    println!("  ana reads the title: {:?}", ana.get(MapId::ROOT, "title"));

    println!("\nboth now read:\n{}", ana.content().unwrap());
    assert_eq!(ana.content().unwrap().to_string(), bo.content().unwrap().to_string());
    println!("ana's caret is at byte {:?}", ana.content().unwrap().position(&caret));
    let at = |id| ana.content().unwrap().marks().iter().find(|m| m.id == id).map(|m| m.at);
    println!("chapter one starts at {:?}, chapter two at {:?}", at(one), at(two));

    let mut file = Vec::new();
    ana.save(&mut file);
    let reopened = Doc::open("ana@laptop", &file).unwrap();
    println!(
        "saved and opened again: {} bytes of file, same text: {}",
        file.len(),
        reopened.content().unwrap().to_string() == ana.content().unwrap().to_string()
    );
}

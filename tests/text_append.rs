//! Keeping a text's file by appending to it (`open_to_append`, `append`):
//! each save adds only what changed, a snapshot now and then, and a save
//! cut off by a crash loses nothing that came before it, nor anything
//! appended after the file is cut back to its good bytes.

use currens::OpenedDoc;
use currens::text::Doc;

/// Appends `text`'s save to `file`.
fn keep(text: &mut Doc, file: &mut Vec<u8>, snapshot: bool) {
    let more = text.append(snapshot);
    file.extend_from_slice(&more);
}

#[test]
fn appended_saves_open_as_the_text() {
    let mut t = Doc::new("ana");
    let mut file = Vec::new();
    let _ = t.content_mut().insert(0, "one").unwrap();
    keep(&mut t, &mut file, false);
    let _ = t.content_mut().insert(3, " two").unwrap();
    keep(&mut t, &mut file, true);
    let _ = t.content_mut().insert(7, " three").unwrap();
    keep(&mut t, &mut file, false);
    // The last save had no snapshot: opening reads the history after the
    // last one again.
    let OpenedDoc { doc: back, good, .. } = Doc::open_to_append("bo", &file).unwrap();
    assert_eq!(back.content().unwrap().to_string(), "one two three");
    assert_eq!(good, file.len());
    // And a whole save of the same text says the same.
    let mut whole = Vec::new();
    t.save(&mut whole);
    assert_eq!(Doc::open("bo", &whole).unwrap().content().unwrap().to_string(), "one two three");
}

#[test]
fn a_save_without_a_snapshot_costs_what_changed() {
    let mut t = Doc::new("ana");
    let mut file = Vec::new();
    let _ = t.content_mut().insert(0, &"word ".repeat(2_000)).unwrap();
    keep(&mut t, &mut file, true);
    let before = file.len();
    let _ = t.content_mut().insert(0, "x").unwrap();
    keep(&mut t, &mut file, false);
    assert!(file.len() - before < 100, "an edit of one letter added {} bytes", file.len() - before);
    // With a snapshot, the text comes again.
    let _ = t.content_mut().insert(0, "y").unwrap();
    let with = t.append(true);
    assert!(with.len() > 5_000);
    // Nothing changed: nothing to append, without a snapshot.
    assert!(t.append(false).is_empty());
}

#[test]
fn appending_carries_on_from_an_opened_file() {
    let mut t = Doc::new("ana");
    let mut file = Vec::new();
    let _ = t.content_mut().insert(0, "one").unwrap();
    t.save(&mut file);
    let OpenedDoc { doc: mut again, good, .. } = Doc::open_to_append("ana@2", &file).unwrap();
    assert_eq!(good, file.len());
    let _ = again.content_mut().insert(3, " two").unwrap();
    keep(&mut again, &mut file, false);
    assert_eq!(Doc::open("bo", &file).unwrap().content().unwrap().to_string(), "one two");
}

#[test]
fn a_save_cut_off_loses_only_itself() {
    let mut t = Doc::new("ana");
    let mut file = Vec::new();
    let _ = t.content_mut().insert(0, "one").unwrap();
    keep(&mut t, &mut file, true);
    let whole = file.len();
    let _ = t.content_mut().insert(3, " two").unwrap();
    let more = t.append(false);
    // A crash partway through writing the second save.
    file.extend_from_slice(&more[..more.len() / 2]);
    let OpenedDoc { doc: mut back, good, damaged, .. } = Doc::open_to_append("ana@2", &file).unwrap();
    assert!(damaged);
    assert_eq!(back.content().unwrap().to_string(), "one");
    assert_eq!(good, whole, "the good bytes end where the cut-off save began");
    // Cut back to the good bytes, what's appended next is read.
    file.truncate(good);
    let _ = back.content_mut().insert(3, " again").unwrap();
    keep(&mut back, &mut file, false);
    assert_eq!(Doc::open("bo", &file).unwrap().content().unwrap().to_string(), "one again");
}

#[test]
fn a_new_texts_first_append_is_a_whole_file() {
    let mut t = Doc::new("ana");
    let _ = t.content_mut().insert(0, "hello").unwrap();
    let file = t.append(false);
    assert_eq!(Doc::open("bo", &file).unwrap().content().unwrap().to_string(), "hello");
}

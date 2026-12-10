use injekt2::local::{Blob, BlobCollection};
use std::ptr;

#[test]
fn push_and_extend_keep_order_and_borrowed_content() {
    let pairs = [("theme".to_string(), "dark".to_string())];
    let mut first = Blob::new("ui", "preferences");
    first.append_content(&pairs);
    let mut collection = BlobCollection::new();

    assert!(collection.is_empty());
    collection.push(first);
    collection.extend([Blob::new("build", "release"), Blob::new("ui", "colors")]);

    assert_eq!(collection.len(), 3);
    assert_eq!(collection.as_slice()[1].get_title(), "release");
    assert!(ptr::eq(
        collection
            .get("preferences")
            .unwrap()
            .search_content("theme")
            .unwrap(),
        pairs.as_slice(),
    ));
    assert_eq!(
        collection.iter().map(Blob::get_title).collect::<Vec<_>>(),
        ["preferences", "release", "colors"],
    );
    assert_eq!(
        collection
            .by_label("ui")
            .map(Blob::get_title)
            .collect::<Vec<_>>(),
        ["preferences", "colors"],
    );
    assert_eq!(collection.by_label("UI").count(), 0);
}

#[test]
fn title_operations_use_the_first_match_without_reordering() {
    let mut collection = BlobCollection::default();
    collection.extend([
        Blob::new("first", "same"),
        Blob::new("middle", "between"),
        Blob::new("last", "same"),
    ]);

    collection
        .get_mut("same")
        .unwrap()
        .set_label("edited".into());
    let replaced = collection
        .replace("same", Blob::new("new", "renamed"))
        .unwrap();
    assert_eq!(replaced.get_label(), "edited");
    assert_eq!(collection.as_slice()[0].get_title(), "renamed");
    assert_eq!(collection.get("same").unwrap().get_label(), "last");

    let removed = collection.remove("same").unwrap();
    assert_eq!(removed.get_label(), "last");
    assert_eq!(
        collection.iter().map(Blob::get_title).collect::<Vec<_>>(),
        ["renamed", "between"],
    );
}

#[test]
fn a_missing_title_does_not_change_the_collection() {
    let mut collection = BlobCollection::default();
    collection.push(Blob::new("ui", "Settings"));

    assert!(collection.get("settings").is_none());
    assert!(collection.get_mut("missing").is_none());
    assert!(
        collection
            .replace("missing", Blob::new("ui", "new"))
            .is_none()
    );
    assert!(collection.remove("missing").is_none());
    assert_eq!(collection.len(), 1);
    assert_eq!(collection.as_slice()[0].get_title(), "Settings");
}

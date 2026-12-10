use injekt2::local::{Blob, LocalFile, LocalFileCollection};
use injekt2::shard::TErrors;
use std::ptr;

fn pair(key: &str, value: &str) -> (String, String) {
    (key.into(), value.into())
}

#[test]
fn stores_and_searches_borrowed_slices_without_cloning() {
    let first = [pair("theme", "dark"), pair("language", "es")];
    let second = [pair("account", "isaiah")];
    let mut blob = Blob::new("settings", "profile");
    blob.append_content(&first);
    blob.extend_content([second.as_slice()]);

    assert_eq!(blob.get_label(), "settings");
    assert_eq!(blob.get_title(), "profile");
    assert!(ptr::eq(blob.get_content()[0], first.as_slice()));
    let found = blob.search_content("theme").unwrap();
    assert!(ptr::eq(found, first.as_slice()));
    assert_eq!(blob.search_content("language"), None);
    assert_eq!(blob.iter_pairs().count(), 3);
}

#[test]
fn replaces_only_the_first_matching_title_and_keeps_its_position() {
    let empty = [];
    let first = [pair("key", "old")];
    let duplicate = [pair("key", "other")];
    let replacement = [pair("renamed", "new")];
    let mut blob = Blob::default();
    blob.set_content(vec![&empty, &first, &duplicate]);

    blob.update_content("key", &replacement).unwrap();

    assert_eq!(blob.get_content().len(), 3);
    assert!(ptr::eq(blob.get_content()[1], replacement.as_slice()));
    assert!(ptr::eq(
        blob.search_content("key").unwrap(),
        duplicate.as_slice()
    ));
    assert_eq!(blob.search_content("renamed"), Some(replacement.as_slice()));
}

#[test]
fn missing_titles_leave_the_blob_unchanged() {
    let empty = [];
    let replacement = [pair("new", "value")];
    let mut blob = Blob::default();
    blob.append_content(&empty);

    assert!(blob.search_content("missing").is_none());
    assert!(blob.remove_by_title("missing").is_none());
    assert_eq!(
        blob.update_content("missing", &replacement),
        Err(TErrors::PairNotFound)
    );
    assert_eq!(blob.get_content(), &[empty.as_slice()]);
}

#[test]
fn removes_by_title_or_by_exact_content() {
    let first = [pair("key", "first")];
    let equal = [pair("key", "first")];
    let different = [pair("key", "different")];
    let remaining = [pair("other", "keep")];
    let mut blob = Blob::default();
    blob.set_content(vec![&first, &different, &equal, &remaining]);

    assert!(ptr::eq(
        blob.remove_by_title("key").unwrap(),
        first.as_slice()
    ));
    blob.append_content(&first);
    blob.delete_content(&equal);
    assert_eq!(
        blob.get_content(),
        &[different.as_slice(), remaining.as_slice()]
    );
}

#[test]
fn collection_view_borrows_local_files_in_order() {
    let collection = LocalFileCollection {
        label: "config".into(),
        files: vec![
            LocalFile {
                title: "first.dat".into(),
                content: vec![pair("a", "1")],
            },
            LocalFile {
                title: "second.dat".into(),
                content: vec![pair("b", "2")],
            },
        ],
    };
    let blob = Blob::from_collection("all settings", &collection);

    assert_eq!(blob.get_label(), "config");
    assert!(ptr::eq(
        blob.get_content()[1],
        collection.files[1].get_content()
    ));
    let keys: Vec<_> = blob.iter_pairs().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, ["a", "b"]);
}

#[test]
fn a_replacement_may_be_empty() {
    let original = [pair("a", "1")];
    let mut blob = Blob::new("initial", "untitled");
    blob.set_label("updated".into());
    blob.set_title("empty section".into());
    blob.append_content(&original);
    blob.update_content("a", &[]).unwrap();

    assert_eq!(blob.get_label(), "updated");
    assert_eq!(blob.get_title(), "empty section");
    assert_eq!(blob.get_content().len(), 1);
    assert!(blob.get_content()[0].is_empty());
    assert!(blob.search_content("a").is_none());
}

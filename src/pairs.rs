//! Shared ordering and duplicate-key rules for owned rows.

/// Renaming is all-or-nothing. Merging into an existing key is never implicit.
pub(crate) fn rename_key<V>(rows: &mut [(String, V)], old: &str, new: &str) -> bool {
    // Check the whole destination first. Otherwise a conflict discovered late in the loop
    // could leave only some duplicate rows renamed.
    if old == new || rows.iter().any(|(k, _)| k == new) {
        return false;
    }
    let mut changed = false;
    for (k, _) in rows {
        if k == old {
            // Reuse the key’s allocation when the new name fits. Values and row positions
            // stay unchanged.
            k.clear();
            k.push_str(new);
            changed = true;
        }
    }
    changed
}

/// Remove all rows whose keys begin with `prefix` and return how many were removed. The
/// empty string is a prefix of every key.
pub(crate) fn remove_prefix<V>(rows: &mut Vec<(String, V)>, prefix: &str) -> usize {
    let before = rows.len();
    rows.retain(|(k, _)| !k.starts_with(prefix));
    before - rows.len()
}

/// Build owned pairs from borrowed strings or take ownership of existing strings.
pub(crate) fn collect<K: Into<String>, V: Into<String>>(
    pairs: impl IntoIterator<Item = (K, V)>,
) -> Vec<(String, String)> {
    pairs
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect()
}

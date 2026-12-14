//! Shared ordering and duplicate-key rules for owned rows.

/// Renaming is all-or-nothing. Merging into an existing key is never implicit.
pub(crate) fn rename_key<V>(rows: &mut [(String, V)], old: &str, new: &str) -> bool {
    if old == new || rows.iter().any(|(k, _)| k == new) {
        return false;
    }
    let mut changed = false;
    for (k, _) in rows {
        if k == old {
            k.clear();
            k.push_str(new);
            changed = true;
        }
    }
    changed
}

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

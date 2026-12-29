//! Indexed operations on the in-memory contents only.
use super::KnownFile;
use crate::{database::Rows, pairs};

impl KnownFile {
    /// Create an indexed handle without opening or modifying the path.
    /// Duplicate keys keep their input order.
    pub fn from_entries<K: Into<String>, V: Into<String>>(
        path: impl Into<String>,
        entries: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let mut file = Self::new(path);
        file.set_contents(pairs::collect(entries));
        file
    }

    /// Cached row count, including duplicates.
    pub fn len(&self) -> usize {
        self.content.len()
    }

    /// Whether the in-memory view has no rows.
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// Number of unique cached keys.
    pub fn distinct_keys(&self) -> usize {
        self.index.len()
    }

    /// Check the in-memory index without reading the file.
    pub fn contains_key(&self, key: &str) -> bool {
        self.index.contains_key(key)
    }

    /// Borrow the first cached value for this exact key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.find_index(key).map(|i| self.content[i].1.as_str())
    }

    /// Mutate the first value without exposing its indexed key for mutation.
    /// Use [`Self::rename_key`] to change a key so future lookups see the new name.
    ///
    /// ```rust
    /// use injekt2::file_manip::KnownFile;
    /// let mut cache = KnownFile::from_entries("prefs.dat", [("theme", "dark")]);
    /// if let Some(value) = cache.get_mut("theme") {
    ///     *value = "light".into();
    /// }
    /// assert_eq!(cache.get("theme"), Some("light"));
    /// ```
    pub fn get_mut(&mut self, key: &str) -> Option<&mut String> {
        let i = self.find_index(key)?;
        Some(&mut self.content[i].1)
    }

    /// Iterate over keys in row order, including duplicates.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &str> {
        self.content.iter().map(|p| p.0.as_str())
    }

    /// Iterate over cached values in row order.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &str> {
        self.content.iter().map(|p| p.1.as_str())
    }

    /// Borrow every matching value in row order, including duplicates.
    pub fn values_for<'s>(&'s self, key: &'s str) -> impl Iterator<Item = &'s str> + 's {
        self.content
            .iter()
            .filter_map(move |(k, v)| (k == key).then_some(v.as_str()))
    }

    /// Borrow rows whose exact keys start with the prefix, in row order.
    pub fn prefix<'s>(
        &'s self,
        prefix: &'s str,
    ) -> impl Iterator<Item = &'s (String, String)> + 's {
        self.content
            .iter()
            .filter(move |(k, _)| k.starts_with(prefix))
    }

    /// Append only when absent. Returns true if a row was inserted.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) -> bool {
        let key = key.into();
        if self.contains_key(&key) {
            return false;
        }
        self.append_contents(key, value.into());
        true
    }

    /// Replace the first match in place, returning its former value, or append.
    pub fn put(&mut self, key: impl Into<String>, value: impl Into<String>) -> Option<String> {
        let key = key.into();
        if let Some(slot) = self.get_mut(&key) {
            return Some(std::mem::replace(slot, value.into()));
        }
        self.append_contents(key, value.into());
        None
    }

    /// Rename every occurrence in place. Returns false for missing, identical
    /// or occupied destinations. The on-disk file is unchanged.
    pub fn rename_key(&mut self, old: &str, new: &str) -> bool {
        if !pairs::rename_key(&mut self.content, old, new) {
            return false;
        }
        self.reindex();
        true
    }

    /// Remove matching cached rows and return their count. An empty prefix matches all.
    pub fn remove_prefix(&mut self, prefix: &str) -> usize {
        let count = pairs::remove_prefix(&mut self.content, prefix);
        // Removing rows can shift all later positions. Rebuild the lookup index only when
        // at least one row was removed.
        if count != 0 {
            self.reindex();
        }
        count
    }

    /// Move out the cached rows and empty the index without changing the path.
    pub fn take_contents(&mut self) -> Rows {
        self.index.clear();
        std::mem::take(&mut self.content)
    }
}

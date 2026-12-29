//! Owned rows live here. To share a read-only view without copying the strings,
//! borrow a file or group as a blob.
use super::{Blob, Instance, LocalFile, LocalFileCollection, TErrors};
use crate::{database::Rows, pairs};

impl LocalFile {
    /// Create an empty, named, in-memory file.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            content: Vec::new(),
        }
    }

    /// Collect owned or borrowed strings without trimming or losing duplicates.
    ///
    /// ```
    /// use injekt2::local::LocalFile;
    /// let mut file = LocalFile::from_entries("colors", [("sky", "blue"), ("sky", "gray")]);
    /// assert_eq!(file.put("sky", "red").as_deref(), Some("blue"));
    /// assert_eq!(file.values_for("sky").collect::<Vec<_>>(), ["red", "gray"]);
    /// ```
    pub fn from_entries<K: Into<String>, V: Into<String>>(
        title: impl Into<String>,
        entries: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Self {
            title: title.into(),
            content: pairs::collect(entries),
        }
    }

    /// Copy the refreshed view, including valid staged edits, without consuming the instance.
    /// Invalid filenames and refresh conflicts are returned to the caller.
    /// If the instance still has unsaved rows, the copy includes those rows. Editing
    /// the returned file does not update the original instance.
    pub fn from_instance(instance: &mut Instance) -> Result<Self, TErrors> {
        let title = instance.get_file_name()?;
        let content = instance.entries()?.to_vec();
        Ok(Self { title, content })
    }

    /// Number of rows, including duplicates.
    pub fn len(&self) -> usize {
        self.content.len()
    }

    /// Whether the file contains no rows.
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// Iterate over ordered pairs by reference.
    pub fn iter(&self) -> std::slice::Iter<'_, (String, String)> {
        self.content.iter()
    }

    /// Borrow keys in row order, including duplicates.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &str> {
        self.iter().map(|p| p.0.as_str())
    }

    /// Borrow values in row order.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &str> {
        self.iter().map(|p| p.1.as_str())
    }

    /// Check for an exact key.
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Borrow the first value matching an exact key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.iter().find(|p| p.0 == key).map(|p| p.1.as_str())
    }

    /// Mutably borrow the first value matching an exact key.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut String> {
        self.content
            .iter_mut()
            .find(|p| p.0 == key)
            .map(|p| &mut p.1)
    }

    /// Borrow every value matching this exact key, preserving duplicates.
    pub fn values_for<'s>(&'s self, key: &'s str) -> impl Iterator<Item = &'s str> + 's {
        self.iter()
            .filter_map(move |(k, v)| (k == key).then_some(v.as_str()))
    }

    /// Borrow rows whose keys start with a prefix, in row order.
    pub fn prefix<'s>(
        &'s self,
        prefix: &'s str,
    ) -> impl Iterator<Item = &'s (String, String)> + 's {
        self.iter().filter(move |(k, _)| k.starts_with(prefix))
    }

    /// Append a pair only if its key is absent.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) -> bool {
        let key = key.into();
        if self.contains_key(&key) {
            return false;
        }
        self.content.push((key, value.into()));
        true
    }

    /// Replace only the first match in place or append. Returns the old value.
    /// The legacy `update_content` operation still collapses all duplicates.
    pub fn put(&mut self, key: impl Into<String>, value: impl Into<String>) -> Option<String> {
        let key = key.into();
        if let Some(slot) = self.get_mut(&key) {
            return Some(std::mem::replace(slot, value.into()));
        }
        self.content.push((key, value.into()));
        None
    }

    /// Rename all occurrences without merging with an existing destination.
    pub fn rename_key(&mut self, old: &str, new: &str) -> bool {
        pairs::rename_key(&mut self.content, old, new)
    }

    /// Remove all matches and return the number of removed pairs.
    pub fn remove(&mut self, key: &str) -> usize {
        let before = self.len();
        self.content.retain(|p| p.0 != key);
        before - self.len()
    }

    /// Remove rows by key prefix. The empty prefix matches all rows.
    pub fn remove_prefix(&mut self, prefix: &str) -> usize {
        pairs::remove_prefix(&mut self.content, prefix)
    }

    /// Empty the file while keeping its title and capacity.
    pub fn clear(&mut self) {
        self.content.clear();
    }

    /// Consume the file and return its ordered rows without cloning the strings.
    pub fn into_entries(self) -> Rows {
        self.content
    }
}

impl LocalFileCollection {
    /// Create an empty, labeled group.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            files: Vec::new(),
        }
    }

    /// Take ownership of files in input order. Duplicate titles are allowed.
    pub fn from_files(
        label: impl Into<String>,
        files: impl IntoIterator<Item = LocalFile>,
    ) -> Self {
        Self {
            label: label.into(),
            files: files.into_iter().collect(),
        }
    }

    /// Number of files, including empty ones.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether there are no files.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Borrow files in their stored order.
    pub fn iter(&self) -> std::slice::Iter<'_, LocalFile> {
        self.files.iter()
    }

    /// Borrow each file for editing in place.
    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, LocalFile> {
        self.files.iter_mut()
    }

    /// Find the first file with the given title.
    pub fn get(&self, title: &str) -> Option<&LocalFile> {
        self.iter().find(|file| file.title == title)
    }

    /// Edit the first file with the given title.
    pub fn get_mut(&mut self, title: &str) -> Option<&mut LocalFile> {
        self.iter_mut().find(|file| file.title == title)
    }

    /// Whether any file has this exact title.
    pub fn contains_title(&self, title: &str) -> bool {
        self.get(title).is_some()
    }

    /// Find all files with this title in storage order.
    pub fn by_title<'s>(&'s self, title: &'s str) -> impl Iterator<Item = &'s LocalFile> + 's {
        self.iter().filter(move |f| f.title == title)
    }

    /// Visit each file containing the given key once.
    pub fn by_key<'s>(&'s self, key: &'s str) -> impl Iterator<Item = &'s LocalFile> + 's {
        self.iter().filter(move |f| f.contains_key(key))
    }

    /// Replace the first match in place, returning the previous file.
    pub fn replace(&mut self, title: &str, file: LocalFile) -> Option<LocalFile> {
        Some(std::mem::replace(self.get_mut(title)?, file))
    }

    /// Remove the first file with this title and preserve the remaining order.
    pub fn remove(&mut self, title: &str) -> Option<LocalFile> {
        let i = self.iter().position(|f| f.title == title)?;
        Some(self.files.remove(i))
    }

    /// Total rows across all files, including duplicates.
    pub fn pair_count(&self) -> usize {
        self.iter().map(LocalFile::len).sum()
    }

    /// Visit borrowed pairs in file order, then row order.
    pub fn iter_pairs(&self) -> impl Iterator<Item = &(String, String)> {
        // Each file supplies its own iterator. flat_map presents them as one stream of
        // borrowed pairs without creating a second collection.
        self.iter().flat_map(LocalFile::iter)
    }

    /// View all files as one blob, borrowing one slice per file.
    ///
    /// ```rust
    /// use injekt2::local::{LocalFile, LocalFileCollection};
    /// let mut group = LocalFileCollection::new("recipes");
    /// group.append_files(LocalFile::from_entries("soup", [("salt", "1 tsp")]));
    /// let view = group.as_blob("ingredients");
    /// assert_eq!(view.get("salt"), Some("1 tsp"));
    /// ```
    pub fn as_blob(&self, title: impl Into<String>) -> Blob<'_> {
        Blob::from_collection(title, self)
    }

    /// Remove every file without changing the group label.
    pub fn clear(&mut self) {
        self.files.clear();
    }
}

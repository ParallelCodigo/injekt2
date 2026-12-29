//! A blob stores references to slices. The lifetime `'a` describes how long the source
//! rows are available. A shorter borrow of the view itself can use a separate lifetime.
use super::{Blob, BlobCollection, LocalFile, LocalFileCollection};

impl<'a> Blob<'a> {
    /// Borrow ordered slices, including empty ones. No pairs are copied.
    pub fn from_slices(
        label: impl Into<String>,
        title: impl Into<String>,
        slices: impl IntoIterator<Item = &'a [(String, String)]>,
    ) -> Self {
        Self {
            label: label.into(),
            title: title.into(),
            content: slices.into_iter().collect(),
        }
    }

    /// Borrow a single file as one slice and use its title for this blob.
    pub fn from_file(label: impl Into<String>, file: &'a LocalFile) -> Self {
        Self::from_slices(label, file.get_title(), [file.get_content()])
    }

    /// Number of slices, including empty ones. See [`Blob::pair_count`] for rows.
    pub fn len(&self) -> usize {
        self.content.len()
    }

    /// Whether there are no slices, even empty ones.
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// Total number of pairs without flattening or cloning them.
    pub fn pair_count(&self) -> usize {
        self.content.iter().map(|s| s.len()).sum()
    }

    /// Borrow the first matching value anywhere in any slice.
    /// [`Blob::search_content`] only compares the first key of each slice.
    ///
    /// ```rust
    /// use injekt2::local::{Blob, LocalFile};
    /// let file = LocalFile::from_entries("prefs", [("font", "mono"), ("size", "12")]);
    /// let view = Blob::from_file("app", &file);
    /// assert_eq!(view.get("size"), Some("12")); // Searches every row.
    /// assert!(view.search_content("size").is_none()); // First key is "font".
    /// ```
    pub fn get(&self, key: &str) -> Option<&'a str> {
        self.iter_pairs().find(|p| p.0 == key).map(|p| p.1.as_str())
    }

    /// Check for an exact key in any row.
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Borrow all matching values in slice order, then row order.
    pub fn values_for<'s>(&'s self, key: &'s str) -> impl Iterator<Item = &'a str> + 's {
        self.iter_pairs()
            .filter_map(move |(k, v)| (k == key).then_some(v.as_str()))
    }

    /// Borrow matching rows in order without allocating a result vector.
    pub fn prefix<'s>(
        &'s self,
        prefix: &'s str,
    ) -> impl Iterator<Item = &'a (String, String)> + 's {
        self.iter_pairs()
            .filter(move |(k, _)| k.starts_with(prefix))
    }

    /// Borrow all keys, including duplicates.
    pub fn keys(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.iter_pairs().map(|p| p.0.as_str())
    }

    /// Borrow all values in pair order.
    pub fn values(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.iter_pairs().map(|p| p.1.as_str())
    }

    /// Clone all pairs into an independent owned file with this blob's title.
    /// The result owns its rows. It can outlive the source files, and editing it does not
    /// affect them.
    pub fn to_local_file(&self) -> LocalFile {
        LocalFile {
            title: self.title.clone(),
            content: self.iter_pairs().cloned().collect(),
        }
    }

    /// Drop the slice references, leaving metadata and source data unchanged.
    pub fn clear(&mut self) {
        self.content.clear();
    }
}

impl<'a> BlobCollection<'a> {
    /// Take ownership of an ordered set of borrowed views.
    pub fn from_blobs(blobs: impl IntoIterator<Item = Blob<'a>>) -> Self {
        Self {
            collection: blobs.into_iter().collect(),
        }
    }

    /// Create one blob per file with the original label and file titles.
    /// The underlying rows stay borrowed, even across duplicate titles.
    ///
    /// ```
    /// use injekt2::local::{BlobCollection, LocalFile, LocalFileCollection};
    /// let files = LocalFileCollection::from_files("settings", [
    ///     LocalFile::from_entries("app", [("theme", "dark")]),
    ///     LocalFile::from_entries("editor", [("theme", "light")]),
    /// ]);
    /// let views = BlobCollection::from_files(&files);
    /// assert_eq!(views.values_for("theme").collect::<Vec<_>>(), ["dark", "light"]);
    /// ```
    pub fn from_files(files: &'a LocalFileCollection) -> Self {
        Self::from_blobs(
            files
                .iter()
                .map(|file| Blob::from_file(files.get_label(), file)),
        )
    }

    /// Mutably borrow the views. Source rows remain immutable.
    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, Blob<'a>> {
        self.collection.iter_mut()
    }

    /// Check for at least one matching blob title.
    pub fn contains_title(&self, title: &str) -> bool {
        self.get(title).is_some()
    }

    /// Visit all blobs with this title, including subsequent matches.
    pub fn by_title<'s>(&'s self, title: &'s str) -> impl Iterator<Item = &'s Blob<'a>> + 's {
        self.iter().filter(move |b| b.title == title)
    }

    /// Visit each blob containing this key once.
    pub fn by_key<'s>(&'s self, key: &'s str) -> impl Iterator<Item = &'s Blob<'a>> + 's {
        self.iter().filter(move |b| b.contains_key(key))
    }

    /// Count all pairs across all views.
    pub fn pair_count(&self) -> usize {
        self.iter().map(Blob::pair_count).sum()
    }

    /// Visit all borrowed rows in blob, slice and pair order.
    pub fn iter_pairs(&self) -> impl Iterator<Item = &'a (String, String)> + '_ {
        self.iter().flat_map(Blob::iter_pairs)
    }

    /// Visit all values matching a key across the collection.
    pub fn values_for<'s>(&'s self, key: &'s str) -> impl Iterator<Item = &'a str> + 's {
        self.iter_pairs()
            .filter_map(move |(k, v)| (k == key).then_some(v.as_str()))
    }

    /// Remove all views with the given label and return how many were removed.
    pub fn remove_by_label(&mut self, label: &str) -> usize {
        let before = self.len();
        self.collection.retain(|blob| blob.label != label);
        before - self.len()
    }

    /// Drop all views without modifying their source rows.
    pub fn clear(&mut self) {
        self.collection.clear();
    }
}

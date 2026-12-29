//! Key-oriented operations leave the legacy active pair alone.
use super::{Change, Instance, Logger, LoggerActions, TErrors};

impl Instance {
    /// Open or create a database and immediately load its entries.
    /// Unlike [`Instance::init`], the cache is populated before returning.
    pub fn open(path: impl Into<String>) -> Result<Self, TErrors> {
        let mut db = Self::init(path)?;
        db.read_data()?;
        Ok(db)
    }

    /// Refresh once and borrow the ordered rows, including any current staged edits.
    pub fn entries(&mut self) -> Result<&[(String, String)], TErrors> {
        self.read_data()?;
        Ok(self.get_file_content())
    }

    /// Count rows after refresh, including duplicates.
    pub fn len(&mut self) -> Result<usize, TErrors> {
        Ok(self.entries()?.len())
    }

    /// Check for an empty database after refresh.
    pub fn is_empty(&mut self) -> Result<bool, TErrors> {
        Ok(self.entries()?.is_empty())
    }

    /// Refresh and check an exact key. Reads do not allocate log entries.
    pub fn contains_key(&mut self, key: &str) -> Result<bool, TErrors> {
        self.read_data()?;
        Ok(self.file.contains_key(key))
    }

    /// Refresh and borrow the first exact match without logging or trimming it.
    /// Use [`Instance::get_cached_value`] to skip the refresh.
    pub fn get(&mut self, key: &str) -> Result<Option<&str>, TErrors> {
        self.read_data()?;
        Ok(self.file.get(key))
    }

    /// Refresh once and borrow first matches in request order, including misses.
    pub fn get_many<K: AsRef<str>>(
        &mut self,
        keys: impl IntoIterator<Item = K>,
    ) -> Result<Vec<Option<&str>>, TErrors> {
        self.read_data()?;
        Ok(keys
            .into_iter()
            .map(|key| self.file.get(key.as_ref()))
            .collect())
    }

    /// Persist an exact pair only if absent. Returns true on insertion.
    /// Commit or discard staged edits before using direct writes.
    pub fn insert(&mut self, key: &str, value: &str) -> Result<bool, TErrors> {
        self.write_keyed(Change::Insert(key, value))
    }

    /// Replace the first value or append an exact pair. Returns true on change.
    /// Commit or discard staged edits before using direct writes.
    ///
    /// # Errors
    ///
    /// Returns [`TErrors::SnapshotConflict`] if local edits are pending. Call
    /// [`Self::write_all`] to save them or [`Self::discard_pending`] to abandon them.
    /// Locking, validation and write failures are also reported.
    pub fn put(&mut self, key: &str, value: &str) -> Result<bool, TErrors> {
        self.write_keyed(Change::Upsert(key, value))
    }

    /// Delete all matches for an exact key. Returns true on change.
    /// Commit or discard staged edits before using direct writes.
    pub fn remove(&mut self, key: &str) -> Result<bool, TErrors> {
        self.write_keyed(Change::Delete(key))
    }

    fn write_keyed(&mut self, change: Change<'_>) -> Result<bool, TErrors> {
        if self.snapshot_pending {
            return Err(TErrors::SnapshotConflict);
        }
        let _lock = self.file.lock(true)?;
        // Check for duplicates only after refreshing under the writer lock. Another process
        // may have inserted the key since the last read.
        self.refresh_locked()?;
        let (action, key, value) = match change {
            Change::Insert(k, v) => {
                if self.file.contains_key(k) {
                    return Ok(false);
                }
                (LoggerActions::Added, k, v)
            }
            Change::Upsert(k, v) => match self.file.get(k) {
                Some(old) if old == v => return Ok(false),
                Some(_) => (LoggerActions::Updated, k, v),
                None => (LoggerActions::Added, k, v),
            },
            Change::Delete(k) => {
                let Some(old) = self.file.get(k) else {
                    return Ok(false);
                };
                (LoggerActions::Deleted, k, old)
            }
        };
        // Copy the previous value for a deletion while it is still available. Add the log
        // entry only after the disk operation succeeds.
        let entry = self.log.then(|| (key.to_owned(), value.to_owned()));
        let result = self.file.persist_change(change, false);
        self.finish_change(result)?;
        if let Some(pair) = entry {
            self.logger.run_logger(action, pair);
        }
        Ok(true)
    }

    /// Whether there is an uncommitted in-memory snapshot.
    pub fn has_pending_changes(&self) -> bool {
        self.snapshot_pending
    }

    /// Refresh first, then stage an exact upsert. Returns the previous first value.
    /// Use [`Instance::write_all`] to commit the staged snapshot.
    ///
    /// ```no_run
    /// use injekt2::shard::{Instance, TErrors};
    /// # fn main() -> Result<(), TErrors> {
    /// let mut db = Instance::open("settings.dat")?;
    /// db.stage_put("color", "blue")?;
    /// db.stage_remove("old-color")?;
    /// assert!(db.has_pending_changes());
    /// db.write_all()?;
    /// # Ok(()) }
    /// ```
    pub fn stage_put(
        &mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Option<String>, TErrors> {
        self.read_data()?;
        let old = self.file.put(key, value);
        self.snapshot_pending = true;
        Ok(old)
    }

    /// Refresh and stage removal of every match, returning the number removed.
    /// If no rows matched, this call does not create new pending work. Earlier staged edits
    /// still need a commit or discard.
    pub fn stage_remove(&mut self, key: &str) -> Result<usize, TErrors> {
        self.read_data()?;
        let before = self.file.len();
        self.file.remove_contents(key);
        let removed = before - self.file.len();
        // A no-op removal must not clear the pending flag set by an earlier staged edit.
        self.snapshot_pending |= removed != 0;
        Ok(removed)
    }

    /// Discard staged rows and reload the current file, even after a conflict.
    /// If loading fails, the pending rows are preserved. Returns false if none were staged.
    pub fn discard_pending(&mut self) -> Result<bool, TErrors> {
        if !self.snapshot_pending {
            return Ok(false);
        }
        let _lock = self.file.lock(false)?;
        let stamp = self.file.current_stamp()?;
        self.file.reload(stamp)?;
        self.snapshot_pending = false;
        self.content_stale = false;
        Ok(true)
    }

    /// Move out the log, leaving a fresh one with the same logging setting.
    pub fn take_logger(&mut self) -> Logger {
        std::mem::take(&mut self.logger)
    }

    /// Drop logged pairs while retaining the logger's capacity and enabled setting.
    pub fn clear_log(&mut self) {
        self.logger.clear();
    }
}

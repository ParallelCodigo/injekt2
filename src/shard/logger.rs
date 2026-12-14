use super::{Logger, LoggerActions};
use crate::database::Rows;

impl Logger {
    /// Start with four empty buckets. No storage is allocated until logging.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserve space for this many pairs in each of the four buckets.
    pub fn with_capacity(per_action: usize) -> Self {
        Self {
            read: Vec::with_capacity(per_action),
            added: Vec::with_capacity(per_action),
            deleted: Vec::with_capacity(per_action),
            updated: Vec::with_capacity(per_action),
        }
    }

    /// Number of pairs across all actions.
    pub fn len(&self) -> usize {
        self.read.len() + self.added.len() + self.deleted.len() + self.updated.len()
    }

    /// Whether every bucket is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrow an action's entries in the order they were recorded.
    pub fn entries(&self, action: LoggerActions) -> &[(String, String)] {
        match action {
            LoggerActions::Read => &self.read,
            LoggerActions::Added => &self.added,
            LoggerActions::Deleted => &self.deleted,
            LoggerActions::Updated => &self.updated,
        }
    }

    pub(super) fn bucket_mut(&mut self, action: LoggerActions) -> &mut Rows {
        match action {
            LoggerActions::Read => &mut self.read,
            LoggerActions::Added => &mut self.added,
            LoggerActions::Deleted => &mut self.deleted,
            LoggerActions::Updated => &mut self.updated,
        }
    }

    /// Number of entries for a single action.
    pub fn count(&self, action: LoggerActions) -> usize {
        self.entries(action).len()
    }

    /// Values recorded for a key within one bucket, oldest first.
    pub fn values_for<'s>(
        &'s self,
        action: LoggerActions,
        key: &'s str,
    ) -> impl DoubleEndedIterator<Item = &'s str> + 's {
        self.entries(action)
            .iter()
            .filter_map(move |(k, v)| (k == key).then_some(v.as_str()))
    }

    /// Move a single bucket out without cloning pairs or disturbing other actions.
    pub fn take(&mut self, action: LoggerActions) -> Rows {
        std::mem::take(self.bucket_mut(action))
    }

    /// Move another logger's entries to the end of each corresponding bucket.
    pub fn append(&mut self, other: &mut Self) {
        self.read.append(&mut other.read);
        self.added.append(&mut other.added);
        self.deleted.append(&mut other.deleted);
        self.updated.append(&mut other.updated);
    }

    /// Drop every entry while keeping the bucket allocations for reuse.
    pub fn clear(&mut self) {
        self.read.clear();
        self.added.clear();
        self.deleted.clear();
        self.updated.clear();
    }
}

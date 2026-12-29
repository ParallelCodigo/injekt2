//! Bulk access and conditional changes.

use super::*;
use crate::pairs;
use std::borrow::Borrow;

/// A failed condition must not rewrite the snapshot or discard the journal.
pub(super) enum Snapshot<T> {
    /// Return the callback result without replacing the file.
    Keep(T),
    /// Write the edited rows first, then return the callback result.
    Publish(T),
}

fn compare_exchange<V: PartialEq + Borrow<Q>, Q: ?Sized + PartialEq>(
    rows: &mut Vec<(String, V)>,
    key: &str,
    expected: Option<&Q>,
    new: V,
) -> Snapshot<bool> {
    match rows.iter_mut().find(|(k, _)| k == key) {
        Some((_, current)) if Some(V::borrow(current)) == expected => {
            // The result reports whether the comparison matched. An identical replacement
            // is a success even though there is nothing to publish.
            if *current == new {
                return Snapshot::Keep(true);
            }
            *current = new;
        }
        None if expected.is_none() => rows.push((key.to_owned(), new)),
        _ => return Snapshot::Keep(false),
    }
    Snapshot::Publish(true)
}

fn rename<V: Payload>(
    rows: &mut [(String, V)],
    old: &str,
    new: &str,
    limits: &Limits,
) -> Result<Snapshot<bool>> {
    // One long replacement can be multiplied across many duplicate keys.
    // Check the complete projected size before allocating any replacement.
    if new.len() > old.len() {
        let (mut keys, mut live) = (0, 0);
        let mut matched = false;
        for (k, v) in rows.iter() {
            if k == new {
                return Ok(Snapshot::Keep(false));
            }
            let key_len = if k == old {
                matched = true;
                new.len()
            } else {
                k.len()
            } as u64;
            keys = add(keys, key_len)?;
            live = add(live, add(key_len, v.byte_len() as u64)?)?;
        }
        if !matched {
            return Ok(Snapshot::Keep(false));
        }
        limit("key bytes", new.len() as u64, limits.max_key_bytes)?;
        limits.projected(rows.len() as u64, live, keys, V::ROW_OVERHEAD)?;
    }
    if pairs::rename_key(rows, old, new) {
        Ok(Snapshot::Publish(true))
    } else {
        Ok(Snapshot::Keep(false))
    }
}

fn remove_prefix<V>(rows: &mut Vec<(String, V)>, prefix: &str) -> Snapshot<u64> {
    match pairs::remove_prefix(rows, prefix) {
        0 => Snapshot::Keep(0),
        n => Snapshot::Publish(n as u64),
    }
}

impl Database {
    /// Open an existing text database without permitting writes or file creation.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, Options::read_only())
    }

    /// Open an existing writable text database, failing if the path is missing.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, Options::existing())
    }

    /// Return live keys in entry order, including duplicates, using the validated index.
    pub fn keys(&self) -> Result<Vec<String>> {
        let _g = self.guard(false)?;
        Ok(self.indexed()?.into_keys())
    }

    /// Read ordered live values without copying keys into the result.
    pub fn values(&self) -> Result<Vec<String>> {
        let _g = self.guard(false)?;
        self.indexed()?.values()
    }

    /// Read every value for one key in entry order, including duplicates.
    pub fn get_all(&self, key: &str) -> Result<Vec<String>> {
        let _g = self.guard(false)?;
        self.indexed()?.get_all(key)
    }

    /// Read first matches from one validated snapshot, in request order.
    /// Missing keys yield `None`. The iterator runs under a shared lock and
    /// must not reenter the database. Size the request to fit the result in memory.
    pub fn get_many<K: AsRef<str>>(
        &self,
        keys: impl IntoIterator<Item = K>,
    ) -> Result<Vec<Option<String>>> {
        let _g = self.guard(false)?;
        let mut scan = self.indexed()?;
        keys.into_iter().map(|k| scan.get(k.as_ref())).collect()
    }

    /// Atomically insert absent keys. The first occurrence wins.
    /// The iterator runs under the same exclusive lock as [`Database::batch`].
    pub fn insert_many<K: Into<String>, V: Into<String>>(
        &self,
        rows: impl IntoIterator<Item = (K, V)>,
    ) -> Result<()> {
        self.batch(
            rows.into_iter()
                .map(|(k, v)| BatchEdit::Insert(k.into(), v.into())),
        )
    }

    /// Atomically upsert first matches in order. The last input for each key wins.
    /// The iterator runs under the same exclusive lock as [`Database::batch`].
    ///
    /// ```no_run
    /// use injekt2::database::{Database, Result};
    /// # fn main() -> Result<()> {
    /// let db = Database::open("settings.dat")?;
    /// db.put_many([("theme", "dark"), ("language", "es")])?;
    /// assert!(db.compare_exchange("theme", Some("dark"), "light")?);
    /// let values = db.get_many(["theme", "language"])?;
    /// assert_eq!(values, [Some("light".into()), Some("es".into())]);
    /// # Ok(()) }
    /// ```
    pub fn put_many<K: Into<String>, V: Into<String>>(
        &self,
        rows: impl IntoIterator<Item = (K, V)>,
    ) -> Result<()> {
        self.batch(
            rows.into_iter()
                .map(|(k, v)| BatchEdit::Put(k.into(), v.into())),
        )
    }

    /// Atomically remove every occurrence of each requested key.
    /// The iterator runs under the same exclusive lock as [`Database::batch`].
    pub fn remove_many<K: Into<String>>(&self, keys: impl IntoIterator<Item = K>) -> Result<()> {
        self.batch(keys.into_iter().map(|k| BatchEdit::Remove(k.into())))
    }

    /// Atomically set the first value if it equals `expected`, or insert if
    /// `expected` is `None` and the key is absent. Returns whether it matched.
    /// A mismatch or identical replacement leaves the file byte-for-byte unchanged.
    ///
    /// A useful case is claiming a key only if nobody has set it yet. The check and write
    /// run under the same lock, so another writer cannot slip between them.
    ///
    /// ```no_run
    /// use injekt2::database::{Database, Result};
    /// # fn main() -> Result<()> {
    /// let db = Database::open("jobs.dat")?;
    /// if db.compare_exchange("job/42", None, "running")? {
    ///     println!("Claimed job 42");
    /// }
    /// # Ok(()) }
    /// ```
    pub fn compare_exchange(
        &self,
        key: &str,
        expected: Option<&str>,
        new: impl Into<String>,
    ) -> Result<bool> {
        let new = new.into();
        self.edit_snapshot(|rows| Ok(compare_exchange(rows, key, expected, new)))
    }

    /// Rename all matching rows in one snapshot, preserving order.
    /// Returns false for an absent source, identical names or an occupied destination.
    pub fn rename_key(&self, old: &str, new: &str) -> Result<bool> {
        self.edit_snapshot(|rows| rename(rows, old, new, &self.options().limits))
    }

    /// Atomically remove rows whose keys start with `prefix`, returning their count.
    /// An empty prefix matches every row.
    pub fn remove_prefix(&self, prefix: &str) -> Result<u64> {
        self.edit_snapshot(|rows| Ok(remove_prefix(rows, prefix)))
    }
}

impl TypedDatabase {
    /// Open an existing INJ3 database without permitting writes through this handle.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        Self::open(path, Options::read_only())
    }

    /// Open an existing writable INJ3 database with the default resource limits.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        Self::open(path, Options::existing())
    }

    /// Count all entries in a fully validated typed snapshot.
    pub fn len(&self) -> Result<u64> {
        Ok(self.entries()?.len() as u64)
    }

    /// Check for an empty typed snapshot after validation.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.entries()?.is_empty())
    }

    /// Check whether the exact key occurs in a validated snapshot.
    pub fn contains_key(&self, key: &str) -> Result<bool> {
        Ok(self.indexed()?.contains_key(key))
    }

    /// Return every key in row order, including duplicates.
    pub fn keys(&self) -> Result<Vec<String>> {
        Ok(self.entries()?.into_iter().map(|p| p.0).collect())
    }

    /// Return text and binary values in row order.
    pub fn values(&self) -> Result<Vec<Value>> {
        Ok(self.entries()?.into_iter().map(|p| p.1).collect())
    }

    /// Return all values for one key, preserving duplicate order and type.
    pub fn get_all(&self, key: &str) -> Result<Vec<Value>> {
        Ok(self
            .entries()?
            .into_iter()
            .filter(|p| p.0 == key)
            .map(|p| p.1)
            .collect())
    }

    /// Read first matches from one snapshot, preserving input order and misses.
    /// Repeated requests each receive an owned copy of the value.
    pub fn get_many<K: AsRef<str>>(
        &self,
        keys: impl IntoIterator<Item = K>,
    ) -> Result<Vec<Option<Value>>> {
        let first = self.indexed()?;
        Ok(keys
            .into_iter()
            .map(|k| first.get(k.as_ref()).cloned())
            .collect())
    }

    /// Select by key prefix in snapshot order, preserving binary values.
    pub fn prefix(&self, prefix: &str) -> Result<TypedRows> {
        let mut rows = self.entries()?;
        rows.retain(|(key, _)| key.starts_with(prefix));
        Ok(rows)
    }

    /// Half-open lexical key range `[start, end)` in original snapshot order.
    pub fn range(&self, start: &str, end: &str) -> Result<TypedRows> {
        if start > end {
            return Err(Error::InvalidConfig("range start exceeds end"));
        }
        let mut rows = self.entries()?;
        rows.retain(|(key, _)| key.as_str() >= start && key.as_str() < end);
        Ok(rows)
    }

    /// Insert a new typed row only if its key is absent.
    pub fn insert(&self, key: impl Into<String>, value: Value) -> Result<bool> {
        let key = key.into();
        self.compare_exchange(&key, None, value)
    }

    /// Upsert text without interpreting any binary encoding prefix.
    pub fn put_text(&self, key: impl Into<String>, text: impl Into<String>) -> Result<()> {
        self.put(key, Value::Text(text.into()))
    }

    /// Read text, distinguishing missing keys from binary values.
    /// An absent key returns `Ok(None)`. A stored binary value returns
    /// [`Error::TypeMismatch`], even if its bytes happen to form valid UTF-8.
    pub fn get_text(&self, key: &str) -> Result<Option<String>> {
        match self.get(key)? {
            Some(Value::Text(s)) => Ok(Some(s)),
            Some(Value::Binary(_)) => Err(Error::TypeMismatch {
                expected: "text",
                actual: "binary",
            }),
            None => Ok(None),
        }
    }

    /// Read raw bytes without ever interpreting a text string as binary.
    /// An absent key returns `Ok(None)`. A stored text value returns
    /// [`Error::TypeMismatch`]. Use [`Self::get`] when either kind is acceptable.
    pub fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match self.get(key)? {
            Some(Value::Binary(b)) => Ok(Some(b)),
            Some(Value::Text(_)) => Err(Error::TypeMismatch {
                expected: "binary",
                actual: "text",
            }),
            None => Ok(None),
        }
    }

    /// Upsert raw bytes without hex encoding, taking ownership of a supplied vector.
    pub fn put_bytes(&self, key: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Result<()> {
        self.put(key, Value::Binary(bytes.into()))
    }

    /// Update the first matching value only when both its type and payload match.
    /// Expecting `None` requires an absent key. The result reports a match.
    pub fn compare_exchange(
        &self,
        key: &str,
        expected: Option<&Value>,
        new: Value,
    ) -> Result<bool> {
        self.edit_snapshot(|rows| Ok(compare_exchange(rows, key, expected, new)))
    }

    /// Rename all occurrences, preserving order and refusing to merge keys.
    /// Returns false if the source is missing or the destination already exists.
    pub fn rename_key(&self, old: &str, new: &str) -> Result<bool> {
        self.edit_snapshot(|rows| rename(rows, old, new, &self.options().limits))
    }

    /// Remove all rows matching the prefix in one snapshot. An empty prefix matches all.
    pub fn remove_prefix(&self, prefix: &str) -> Result<u64> {
        self.edit_snapshot(|rows| Ok(remove_prefix(rows, prefix)))
    }

    /// Atomically remove all rows, leaving a valid empty typed snapshot.
    pub fn clear(&self) -> Result<()> {
        self.remove_prefix("").map(|_| ())
    }

    /// Atomically insert only absent keys in input order. The first value wins.
    /// The iterator runs under an exclusive lock and must not reenter this database.
    pub fn insert_many<K: Into<String>>(
        &self,
        rows: impl IntoIterator<Item = (K, Value)>,
    ) -> Result<()> {
        self.set_many(rows, false)
    }

    /// Atomically upsert first matches in input order. The last input per key wins.
    /// The iterator runs under an exclusive lock and must not reenter this database.
    pub fn put_many<K: Into<String>>(
        &self,
        rows: impl IntoIterator<Item = (K, Value)>,
    ) -> Result<()> {
        self.set_many(rows, true)
    }

    fn set_many<K: Into<String>>(
        &self,
        rows: impl IntoIterator<Item = (K, Value)>,
        replace: bool,
    ) -> Result<()> {
        self.bulk(rows, |state, (key, value), limits| {
            let key = key.into();
            limit("key bytes", key.len() as u64, limits.max_key_bytes)?;
            limit(
                "value bytes",
                value.byte_len() as u64,
                limits.max_value_bytes,
            )?;
            state.set(key, value, replace);
            Ok(())
        })
    }

    /// Atomically remove every occurrence of the supplied keys.
    /// The iterator runs under an exclusive lock and must not reenter this database.
    pub fn remove_many<K: AsRef<str>>(&self, keys: impl IntoIterator<Item = K>) -> Result<()> {
        self.bulk(keys, |state, key, limits| {
            let key = key.as_ref();
            limit("key bytes", key.len() as u64, limits.max_key_bytes)?;
            state.remove(key);
            Ok(())
        })
    }

    fn bulk<T>(
        &self,
        edits: impl IntoIterator<Item = T>,
        mut apply: impl FnMut(&mut BatchState<Value>, T, &Limits) -> Result<()>,
    ) -> Result<()> {
        let limits = &self.options().limits;
        self.transaction(|rows| {
            // Move the private snapshot into the batch index without cloning each value. If
            // an edit fails, the transaction drops this working copy.
            let mut state = BatchState::new(std::mem::take(rows));
            for (i, edit) in edits.into_iter().enumerate() {
                limit("batch edits", i as u64 + 1, limits.max_batch_edits)?;
                apply(&mut state, edit, limits)?;
                state.check(limits)?;
            }
            *rows = state.finish();
            Ok(())
        })
    }
}

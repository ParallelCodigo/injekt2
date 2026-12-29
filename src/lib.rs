//! A local key-value store for Rust. Save text or raw bytes in a file and look them
//! up by name. A new application can start with [`database::PagedDatabase`].
//! For an existing file, use the [format guide](database) to choose its reader.
//!
#![doc = include_str!("../QUICKSTART.md")]
//!
//! ## Other ways to work with data
//!
//! - [`database::JournalDatabase`] appends groups of edits to a typed journal.
//! - [`database::TypedDatabase`] stores an ordered snapshot with typed values.
//! - [`database::Database`] provides configurable text storage for INJ2 files.
//! - [`local::LocalFile`] and [`local::Blob`] let you work in memory.
//!
//! ## Using an existing INJ2 file with [`shard::Instance`]
//!
//! `Instance` keeps rows in memory. Call `read_data` to refresh the cache.
//! Single-key changes normally append a record. Cooperating writers use a lock file.
//! Use [`shard::Instance::write_all`] to force a checkpoint, or
//! [`shard::Instance::export_legacy`] for an older Injekt reader.
//!
//! Here is how the original active-key interface inserts, updates and deletes a pair.
//!
//! ```no_run
//! use injekt2::shard::Instance;
//!
//! let mut db = Instance::default();
//!
//! db.set_key_value("name".to_string(), "Alice".to_string());
//! db.write_pair().unwrap();
//!
//! db.set_key_value("name".to_string(), "Bob".to_string());
//! db.update_pair().unwrap();
//!
//! db.set_key("name".to_string());
//! db.delete_pair().unwrap();
//! ```
pub mod database;
mod pairs;
mod reliability;
mod storage;

/// Cached INJ2 access and optional operation logs.
///
/// Start with [`shard::Instance::open`] to load existing rows. Use `get` and `put` for one
/// key at a time. If you stage several edits with `stage_put`, call `write_all` to save
/// them or `discard_pending` to load the disk version again.
pub mod shard {
    mod instance;
    mod logger;

    use crate::{
        file_manip::KnownFile,
        storage::{self, Change},
    };

    /// Errors reported by the cached INJ2 interface and its in-memory helpers.
    ///
    /// Fallible operations return a `Result` with this error type.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use injekt2::shard::{Instance, TErrors};
    ///
    /// let mut db = Instance::default();
    /// db.set_key_value("city".to_string(), "Madrid".to_string());
    ///
    /// match db.write_pair() {
    ///     Ok(()) => println!("Written successfully"),
    ///     Err(TErrors::FileCreateError) => eprintln!("Could not create the file"),
    ///     Err(e) => eprintln!("Unexpected error: {e}"),
    /// }
    /// ```
    #[non_exhaustive]
    #[derive(Debug, PartialEq)]
    pub enum TErrors {
        /// The file exists but contains no data.
        ContentsEmpty,
        /// Failed to read bytes from the file.
        ReadBytesError,
        /// Failed to write bytes to the file.
        WriteBytesError,
        /// A key index lookup returned no result.
        IndexError,
        /// A general file I/O error occurred.
        FileIOError,
        /// The file could not be created.
        FileCreateError,
        /// The path does not contain a file name.
        FilePathError,
        /// Failed to flush the file buffer.
        FlushError,
        /// Failed to create the temporary `.tmp` file.
        TempCreate,
        /// Failed to replace the `.tmp` file with the `.dat` file.
        TempReplace,
        /// Failed to rename a file.
        RenameError,
        /// The requested pair or slice was not found.
        PairNotFound,
        /// A local snapshot changed while this instance had staged edits.
        SnapshotConflict,
        /// A complete record or snapshot failed validation.
        CorruptData,
    }

    impl std::fmt::Display for TErrors {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::ContentsEmpty => write!(f, "database file exists but contains no data"),
                Self::ReadBytesError => write!(f, "failed to read from the database file"),
                Self::WriteBytesError => write!(f, "failed to write to the database file"),
                Self::IndexError => write!(f, "key not found in the database"),
                Self::FileIOError => write!(f, "a file I/O error occurred"),
                Self::FileCreateError => write!(f, "failed to create the database file"),
                Self::FilePathError => write!(f, "failed to read path of file"),
                Self::FlushError => write!(f, "failed to flush the write buffer"),
                Self::TempCreate => write!(f, "failed to create the temporary file"),
                Self::TempReplace => write!(
                    f,
                    "failed to rename the temporary file to the database file"
                ),
                Self::RenameError => write!(f, "failed to rename the file"),
                Self::PairNotFound => write!(f, "failed to find pair"),
                Self::SnapshotConflict => write!(
                    f,
                    "database changed; reopen it before retrying staged edits"
                ),
                Self::CorruptData => write!(f, "database record or snapshot is corrupt"),
            }
        }
    }

    impl std::error::Error for TErrors {}

    /// Determines which log bucket a recorded operation is placed into.
    ///
    /// Pass one of these variants to [`Logger::run_logger`] to route a
    /// `(key, value)` pair into the correct log list.
    ///
    /// # Example
    ///
    /// ```
    /// use injekt2::shard::{Logger, LoggerActions};
    ///
    /// let mut logger = Logger::default();
    /// logger.run_logger(
    ///     LoggerActions::Added,
    ///     ("username".to_string(), "alice".to_string()),
    /// );
    /// assert_eq!(logger.get_added().len(), 1);
    /// ```
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum LoggerActions {
        /// Log a read operation.
        Read,
        /// Log an add operation.
        Added,
        /// Log a delete operation.
        Deleted,
        /// Log an update operation.
        Updated,
    }

    /// In-memory lists of operations grouped by action for the current session.
    ///
    /// Each label of operation (read, added, deleted, updated) is stored in
    /// its own `Vec<(String, String)>`. The logger is embedded inside [`Instance`]
    /// and receives logged writes when logging is enabled. Record reads explicitly
    /// with [`Self::add_read`]. The log is separate from the on-disk journal.
    ///
    /// # Example
    ///
    /// ```
    /// use injekt2::shard::Logger;
    ///
    /// let mut logger = Logger::default();
    /// logger.add_add(("key".to_string(), "value".to_string()));
    /// assert_eq!(logger.get_added(), [("key".to_string(), "value".to_string())]);
    /// ```
    pub struct Logger {
        read: Vec<(String, String)>,
        added: Vec<(String, String)>,
        deleted: Vec<(String, String)>,
        updated: Vec<(String, String)>,
    }

    impl Default for Logger {
        /// Creates a new [`Logger`] with all buckets empty.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let logger = Logger::default();
        /// assert!(logger.get_read().is_empty());
        /// assert!(logger.get_added().is_empty());
        /// assert!(logger.get_deleted().is_empty());
        /// assert!(logger.get_updated().is_empty());
        /// ```
        fn default() -> Self {
            Self {
                read: Vec::new(),
                added: Vec::new(),
                deleted: Vec::new(),
                updated: Vec::new(),
            }
        }
    }

    impl Logger {
        /// Returns a slice of all key-value pairs that were read during this session.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let mut logger = Logger::default();
        /// logger.add_read(("name".to_string(), "Alice".to_string()));
        /// assert_eq!(logger.get_read(), [("name".to_string(), "Alice".to_string())]);
        /// ```
        pub fn get_read(&self) -> &[(String, String)] {
            &self.read
        }

        /// Returns a slice of all key-value pairs that were added during this session.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let mut logger = Logger::default();
        /// logger.add_add(("age".to_string(), "30".to_string()));
        /// assert_eq!(logger.get_added(), [("age".to_string(), "30".to_string())]);
        /// ```
        pub fn get_added(&self) -> &[(String, String)] {
            &self.added
        }

        /// Returns a slice of all key-value pairs that were deleted during this session.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let mut logger = Logger::default();
        /// logger.add_deleted(("city".to_string(), "Madrid".to_string()));
        /// assert_eq!(logger.get_deleted(), [("city".to_string(), "Madrid".to_string())]);
        /// ```
        pub fn get_deleted(&self) -> &[(String, String)] {
            &self.deleted
        }

        /// Returns a slice of all key-value pairs that were updated during this session.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let mut logger = Logger::default();
        /// logger.add_updated(("score".to_string(), "99".to_string()));
        /// assert_eq!(logger.get_updated(), [("score".to_string(), "99".to_string())]);
        /// ```
        pub fn get_updated(&self) -> &[(String, String)] {
            &self.updated
        }

        /// Records a key-value pair as having been read.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let mut logger = Logger::default();
        /// logger.add_read(("name".to_string(), "Alice".to_string()));
        /// assert_eq!(logger.get_read().len(), 1);
        /// ```
        pub fn add_read(&mut self, val: (String, String)) {
            self.read.push(val);
        }

        /// Records a key-value pair as having been added.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let mut logger = Logger::default();
        /// logger.add_add(("name".to_string(), "Alice".to_string()));
        /// assert_eq!(logger.get_added().len(), 1);
        /// ```
        pub fn add_add(&mut self, val: (String, String)) {
            self.added.push(val);
        }

        /// Records a key-value pair as having been deleted.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let mut logger = Logger::default();
        /// logger.add_deleted(("name".to_string(), "Alice".to_string()));
        /// assert_eq!(logger.get_deleted().len(), 1);
        /// ```
        pub fn add_deleted(&mut self, val: (String, String)) {
            self.deleted.push(val);
        }

        /// Records a key-value pair as having been updated.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::Logger;
        ///
        /// let mut logger = Logger::default();
        /// logger.add_updated(("name".to_string(), "Bob".to_string()));
        /// assert_eq!(logger.get_updated().len(), 1);
        /// ```
        pub fn add_updated(&mut self, val: (String, String)) {
            self.updated.push(val);
        }

        /// Routes a key-value pair into the correct log bucket based on `logger_action`.
        ///
        /// This is a convenience wrapper around the individual `add_*` methods.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::shard::{Logger, LoggerActions};
        ///
        /// let mut logger = Logger::default();
        /// logger.run_logger(LoggerActions::Deleted, ("name".to_string(), "Alice".to_string()));
        /// assert_eq!(logger.get_deleted().len(), 1);
        /// ```
        pub fn run_logger(&mut self, logger_action: LoggerActions, val: (String, String)) {
            self.bucket_mut(logger_action).push(val);
        }
    }

    /// A cached view of an INJ2 text database.
    ///
    /// `Instance` wraps a [`KnownFile`] and exposes high-level operations such as
    /// writing, reading, updating, and deleting key-value pairs. It also embeds a
    /// [`Logger`] for optional write logging and explicitly recorded reads.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use injekt2::shard::Instance;
    ///
    /// let mut db = Instance::default();
    /// db.set_key_value("language".to_string(), "Rust".to_string());
    /// db.write_pair().unwrap();
    /// ```
    pub struct Instance {
        file: KnownFile,
        key: String,
        value: String,
        log: bool,
        logger: Logger,
        // A new handle knows its path before it knows the file contents. A stale cache must
        // be refreshed before it can be used for a committed write.
        content_stale: bool,
        // Staged edits belong to the caller. Refreshing over them would silently discard
        // work, so a changed file is reported as a conflict.
        snapshot_pending: bool,
    }

    impl Default for Instance {
        /// Creates a new [`Instance`] backed by `./default.dat`.
        ///
        /// Logging is enabled by default. The file is created on disk if it does
        /// not already exist.
        ///
        /// # Panics
        ///
        /// Panics if `./default.dat` cannot be created or opened.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let db = Instance::default();
        /// ```
        fn default() -> Self {
            Self {
                file: KnownFile::init("./default.dat".to_string())
                    .expect("Unable to initiate KnownFile"),
                key: String::new(),
                value: String::new(),
                log: true,
                logger: Logger::default(),
                content_stale: true,
                snapshot_pending: false,
            }
        }
    }

    impl Instance {
        /// Creates a new [`Instance`] backed by the file at `path`.
        ///
        /// The file is created on disk if it does not already exist. If it already
        /// exists it is left untouched. Logging is enabled by default.
        ///
        /// Use [`Self::open`] to load rows immediately. `init` starts with an empty cache
        /// until a refresh, so [`Self::get_cached_value`] can miss a key that is already on
        /// disk.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors::FileCreateError`] if the file cannot be created.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::init("./mydb.dat").unwrap();
        /// db.set_key_value("name".to_string(), "Alice".to_string());
        /// db.write_pair().unwrap();
        /// ```
        pub fn init(path: impl Into<String>) -> Result<Self, TErrors> {
            Ok(Self {
                file: KnownFile::init(path.into())?,
                key: String::new(),
                value: String::new(),
                log: true,
                logger: Logger::default(),
                content_stale: true,
                snapshot_pending: false,
            })
        }

        /// Appends the current `key` and `value` of the instance into the in-memory
        /// content of the underlying [`KnownFile`].
        ///
        /// This does **not** write to disk. Call [`Instance::write_all`] to persist.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_key_value("country".to_string(), "Spain".to_string());
        /// db.kv_to_contents();
        /// assert_eq!(db.get_file().get_contents().len(), 1);
        /// ```
        pub fn kv_to_contents(&mut self) {
            self.file
                .append_contents(self.key.clone(), self.value.clone());
            self.snapshot_pending = true;
        }

        /// Sets both the active `key` and `value` in a single call.
        ///
        /// Leading and trailing whitespace is stripped from both before storing.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_key_value("animal".to_string(), "cat".to_string());
        /// assert_eq!(db.get_key(), "animal");
        /// assert_eq!(db.get_value(), "cat");
        /// ```
        pub fn set_key_value(&mut self, key: String, value: String) {
            let key_trimmed = key.trim();
            self.key = if key_trimmed.len() == key.len() {
                key
            } else {
                key_trimmed.to_string()
            };
            let value_trimmed = value.trim();
            self.value = if value_trimmed.len() == value.len() {
                value
            } else {
                value_trimmed.to_string()
            };
        }

        /// Sets the active key used by the next database operation.
        ///
        /// Leading and trailing whitespace is stripped before storing.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_key("color".to_string());
        /// assert_eq!(db.get_key(), "color");
        /// ```
        pub fn set_key(&mut self, key: String) {
            let trimmed = key.trim();
            self.key = if trimmed.len() == key.len() {
                key
            } else {
                trimmed.to_string()
            };
        }

        /// Sets the active value used by the next database operation.
        ///
        /// Leading and trailing whitespace is stripped before storing.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_value("blue".to_string());
        /// assert_eq!(db.get_value(), "blue");
        /// ```
        pub fn set_value(&mut self, value: String) {
            let trimmed = value.trim();
            self.value = if trimmed.len() == value.len() {
                value
            } else {
                trimmed.to_string()
            };
        }

        /// Sets the file path directly on the underlying [`KnownFile`].
        ///
        /// This is a lower-level alternative to [`Instance::set_file`] when only the path
        /// needs to change. Note: changing the path does **not** move the file on disk.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_file_path("./other.dat".to_string());
        /// assert_eq!(db.get_file_path(), "./other.dat");
        /// ```
        pub fn set_file_path(&mut self, path: String) {
            self.file.retarget(path);
            self.snapshot_pending = true;
            self.content_stale = true;
        }

        /// Replaces the in-memory content of the underlying [`KnownFile`] directly.
        ///
        /// This does **not** write to disk. Use [`Instance::write_all`] to
        /// persist the current in-memory contents.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_file_content(vec![("key".to_string(), "value".to_string())]);
        /// assert_eq!(db.get_file_content().len(), 1);
        /// ```
        pub fn set_file_content(&mut self, content: Vec<(String, String)>) {
            self.file.set_contents(content);
            self.snapshot_pending = true;
        }

        /// Returns a reference to the file path stored in the underlying [`KnownFile`].
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let db = Instance::default();
        /// assert_eq!(db.get_file_path(), "./default.dat");
        /// ```
        pub fn get_file_path(&self) -> &str {
            &self.file.path
        }

        /// Returns the database path as a [`std::path::Path`].
        pub fn get_file_path_as_path(&self) -> &std::path::Path {
            std::path::Path::new(self.get_file_path())
        }

        /// Returns the last component of the path, or `FilePathError` if absent.
        pub fn get_file_name(&self) -> Result<String, TErrors> {
            let Some(file_name) = self.get_file_path_as_path().file_name() else {
                return Err(TErrors::FilePathError);
            };

            Ok(file_name.display().to_string())
        }

        /// Return the first cached value matching a key in expected constant time.
        /// This skips the disk refresh. Use [`Self::get`] when another writer may have committed.
        pub fn get_cached_value(&self, key: &str) -> Option<&str> {
            self.file
                .find_index(key)
                .map(|i| self.file.content[i].1.as_str())
        }
        /// Revalidate the entire on-disk database, including already cached bytes.
        /// Pending staged edits are never silently discarded.
        pub fn verify_and_refresh(&mut self) -> Result<(), TErrors> {
            let _lock = self.file.lock(false)?;
            if self.snapshot_pending {
                return Err(TErrors::SnapshotConflict);
            }
            let stamp = self.file.current_stamp()?;
            self.file.reload(stamp)?;
            self.content_stale = false;
            Ok(())
        }
        /// Returns a slice of the in-memory content from the underlying [`KnownFile`].
        ///
        /// Each element is a `(key, value)` tuple. The slice reflects the last state loaded
        /// from disk (via [`Instance::read_data`]) plus any pending in-memory changes.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_file_content(vec![("lang".to_string(), "Rust".to_string())]);
        /// assert_eq!(db.get_file_content()[0].0, "lang");
        /// ```
        pub fn get_file_content(&self) -> &[(String, String)] {
            &self.file.content
        }

        /// Adds one pair to the in-memory contents without writing to disk.
        pub fn append_file_content(&mut self, pair: (String, String)) {
            let (key, value) = pair;
            self.file.append_contents(key, value);
            self.snapshot_pending = true;
        }

        /// Copies pairs into the in-memory contents without writing to disk.
        pub fn extend_file_content(&mut self, content: &[(String, String)]) {
            self.file.extend_contents(content);
            self.snapshot_pending = true;
        }

        fn search_pair_by_key(&self, key: &str) -> bool {
            self.file.find_index(key).is_some()
        }

        /// Removes all matching pairs from memory, or returns `PairNotFound`.
        pub fn remove_file_content(&mut self, key: String) -> Result<(), TErrors> {
            if !self.search_pair_by_key(&key) {
                return Err(TErrors::PairNotFound);
            }
            self.file.remove_contents(&key);
            self.snapshot_pending = true;

            Ok(())
        }

        /// Replaces the first matching pair in memory, or returns `IndexError`.
        pub fn update_file_content(&mut self, pair: (String, String)) -> Result<(), TErrors> {
            let (key, value) = pair.clone();

            self.file.update_by_key(key, value)?;
            self.snapshot_pending = true;

            Ok(())
        }

        /// Deletes the database file at the current path from disk.
        ///
        /// Clears the cached and staged contents after the deletion succeeds.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors::FileIOError`] if the file cannot be removed (for example,
        /// if it does not exist or the process lacks permission).
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_key_value("temp".to_string(), "data".to_string());
        /// db.write_pair().unwrap();
        ///
        /// // Remove the file from disk entirely
        /// db.file_blank().unwrap();
        /// ```
        pub fn file_blank(&mut self) -> Result<(), TErrors> {
            let _lock = self.file.lock(true)?;
            self.file.blank()?;
            self.file.truncate_contents();
            self.file.stamp = None;
            self.content_stale = true;
            self.snapshot_pending = false;
            Ok(())
        }

        /// Replaces the underlying [`KnownFile`] with a new one.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let mut db = Instance::default();
        /// let new_file = KnownFile::new("./other.dat");
        /// db.set_file(new_file);
        /// ```
        pub fn set_file(&mut self, mut file: KnownFile) {
            file.stamp = file.current_stamp().ok().flatten();
            self.file = file;
            self.snapshot_pending = true;
            self.content_stale = true;
        }

        /// Enables or disables automatic logging of database operations.
        ///
        /// When enabled, the internal [`Logger`] receives entries for writes.
        /// For example, `write_pair` logs an insertion but skips a duplicate key.
        /// Record reads separately with [`Logger::add_read`].
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_log(false);
        /// assert_eq!(db.get_log(), false);
        /// ```
        pub fn set_log(&mut self, log: bool) {
            self.log = log;
        }

        /// Returns whether logging is currently enabled.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let db = Instance::default();
        /// assert_eq!(db.get_log(), true); // logging is on by default
        /// ```
        pub fn get_log(&self) -> bool {
            self.log
        }

        /// Replaces the internal [`Logger`] with the provided one.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::{Instance, Logger};
        ///
        /// let mut db = Instance::default();
        /// let fresh_logger = Logger::default();
        /// db.set_logger(fresh_logger);
        /// ```
        pub fn set_logger(&mut self, logger: Logger) {
            self.logger = logger;
        }

        /// Returns a reference to the internal [`Logger`].
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_key_value("x".to_string(), "1".to_string());
        /// db.write_pair().unwrap();
        ///
        /// let logger = db.get_logger();
        /// assert_eq!(logger.get_added().len(), 1);
        /// ```
        pub fn get_logger(&self) -> &Logger {
            &self.logger
        }

        /// Returns a reference to the active key.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_key("planet".to_string());
        /// assert_eq!(db.get_key(), "planet");
        /// ```
        pub fn get_key(&self) -> &str {
            &self.key
        }

        /// Returns a reference to the active value.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_value("Earth".to_string());
        /// assert_eq!(db.get_value(), "Earth");
        /// ```
        pub fn get_value(&self) -> &str {
            &self.value
        }

        /// Returns a reference to the underlying [`KnownFile`].
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let db = Instance::default();
        /// let file = db.get_file();
        /// assert_eq!(file.get_path(), "./default.dat");
        /// ```
        pub fn get_file(&self) -> &KnownFile {
            &self.file
        }

        /// Writes the active key-value pair to the database file.
        ///
        /// Loads the file if needed, then appends one record. An existing key
        /// is left untouched; use [`Instance::update_pair`] to change its value.
        ///
        /// If logging is enabled the pair is recorded in the `added` log bucket.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors`] if reading or writing the file fails.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_key_value("fruit".to_string(), "apple".to_string());
        /// db.write_pair().unwrap();
        ///
        /// // Writing the same key again is a no-op
        /// db.set_value("banana".to_string());
        /// db.write_pair().unwrap();
        ///
        /// let contents = db.get_file().get_contents();
        /// assert_eq!(contents[0].1, "apple");
        /// ```
        pub fn write_pair(&mut self) -> Result<(), TErrors> {
            let _lock = self.file.lock(true)?;
            self.refresh_locked()?;
            // The legacy write_pair operation inserts only. Use update_pair to overwrite
            // the active key, or put to pass the key and value directly.
            if self.search_vec() {
                return Ok(());
            }
            let result = self.file.persist_change(
                Change::Insert(&self.key, &self.value),
                self.snapshot_pending,
            );
            self.finish_change(result)?;
            if self.log {
                self.logger.add_add((self.key.clone(), self.value.clone()));
            }
            Ok(())
        }

        /// Reads the database file from disk and updates the in-memory content.
        ///
        /// Refreshes the cached view when another cooperating instance commits.
        /// Replays only new native journal frames when the generation is unchanged.
        /// Use [`Self::verify_and_refresh`] for a complete checksum scan of cached disk bytes.
        /// If staged memory edits would hide a newer disk version, returns
        /// [`TErrors::SnapshotConflict`] without discarding those edits.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors::ReadBytesError`] if the file exists but cannot be read.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.read_data().unwrap();
        /// // db.get_file().get_contents() now reflects what is on disk
        /// ```
        pub fn read_data(&mut self) -> Result<(), TErrors> {
            let _lock = self.file.lock(false)?;
            self.refresh_locked()
        }

        // The caller holds the shared or exclusive database lock.
        fn refresh_locked(&mut self) -> Result<(), TErrors> {
            let stamp = self.file.current_stamp()?;
            if self.snapshot_pending {
                if stamp != self.file.stamp
                    || (self.content_stale
                        && stamp.is_some_and(|s| {
                            s.len != 0
                                && !(s.len == storage::SNAPSHOT_HEADER as u64
                                    && s.header[..4] == storage::SNAPSHOT.to_le_bytes())
                        }))
                {
                    return Err(TErrors::SnapshotConflict);
                }
                return Ok(());
            }
            // A longer file with the same snapshot may only need the appended records. If
            // that cannot be established, rebuild the cache from the beginning.
            if self.content_stale || stamp != self.file.stamp {
                if self.content_stale || !self.file.try_replay_tail(stamp)? {
                    self.file.reload(stamp)?;
                }
                self.content_stale = false;
            }
            Ok(())
        }

        fn finish_change(&mut self, result: Result<(), TErrors>) -> Result<(), TErrors> {
            if result.is_err() {
                self.content_stale = true;
                return result;
            }
            self.snapshot_pending = false;
            self.content_stale = false;
            // A successful append is already synced. A failed automatic
            // checkpoint must not report the committed change as a failure.
            if self.file.should_compact() && self.file.create_file().is_err() {
                self.content_stale = true;
            }
            Ok(())
        }

        /// Returns `true` if the active key already exists in the in-memory content.
        ///
        /// All keys are pre-trimmed on entry via the setter methods, so a direct
        /// equality comparison is sufficient.
        fn search_vec(&self) -> bool {
            self.file.find_index(&self.key).is_some()
        }

        /// Deletes the key-value pair identified by the active key from the database.
        ///
        /// Loads the file if needed, then appends a deletion marker when the key
        /// exists. If logging is enabled, records the deleted pair or a message
        /// that the key was not found.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors`] if reading or writing the file fails.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        ///
        /// db.set_key_value("temp".to_string(), "42".to_string());
        /// db.write_pair().unwrap();
        ///
        /// db.set_key("temp".to_string());
        /// db.delete_pair().unwrap();
        ///
        /// db.read_data().unwrap();
        /// assert!(db.get_file().get_contents().is_empty());
        /// ```
        pub fn delete_pair(&mut self) -> Result<(), TErrors> {
            let _lock = self.file.lock(true)?;
            self.refresh_locked()?;
            let previous = self
                .file
                .find_index(&self.key)
                .map(|i| &self.file.content[i]);
            let logged_value = self.log.then(|| match previous {
                Some((_, value)) => value.clone(),
                None if self.file.content.is_empty() => "DB is empty".into(),
                None => format!("DB read. Does not contain: {}", self.key),
            });
            if previous.is_some() || self.snapshot_pending {
                let result = self
                    .file
                    .persist_change(Change::Delete(&self.key), self.snapshot_pending);
                self.finish_change(result)?;
            }
            if let Some(value) = logged_value {
                self.logger.add_deleted((self.key.clone(), value));
            }
            Ok(())
        }

        /// Updates the value for the active key, or inserts the pair if the key
        /// does not yet exist.
        ///
        /// Loads the file if needed, then appends a single update record. If
        /// logging is enabled, the pair is recorded in the `updated` bucket.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors`] if reading or writing the file fails.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        ///
        /// // Insert a new pair
        /// db.set_key_value("score".to_string(), "10".to_string());
        /// db.write_pair().unwrap();
        ///
        /// // Update the existing pair
        /// db.set_key_value("score".to_string(), "99".to_string());
        /// db.update_pair().unwrap();
        ///
        /// db.read_data().unwrap();
        /// let contents = db.get_file().get_contents();
        /// assert_eq!(contents[0].1, "99");
        /// ```
        pub fn update_pair(&mut self) -> Result<(), TErrors> {
            let _lock = self.file.lock(true)?;
            self.refresh_locked()?;
            let result = self.file.persist_change(
                Change::Upsert(&self.key, &self.value),
                self.snapshot_pending,
            );
            self.finish_change(result)?;
            if self.log {
                self.logger
                    .add_updated((self.key.clone(), self.value.clone()));
            }
            Ok(())
        }

        /// Compacts the latest committed data, or writes explicitly staged contents.
        ///
        /// Returns [`TErrors::SnapshotConflict`] instead of overwriting newer changes
        /// made by another instance while local edits were staged.
        pub fn write_all(&mut self) -> Result<(), TErrors> {
            let _lock = self.file.lock(true)?;
            if self.snapshot_pending {
                if self.file.current_stamp()? != self.file.stamp {
                    return Err(TErrors::SnapshotConflict);
                }
            } else {
                self.refresh_locked()?;
            }
            self.file.create_file()?;
            self.snapshot_pending = false;
            self.content_stale = false;
            Ok(())
        }

        /// Applies several in-memory changes and publishes them as one durable snapshot.
        ///
        /// The callback runs under the exclusive file lock. If it returns an error
        /// or panics, no snapshot is published. Do not call another Injekt operation
        /// on the same file from inside the callback.
        ///
        /// A successful callback returns the value you receive after publication. Use the
        /// `rows` argument for all edits so they are saved as a group.
        pub fn transaction<T>(
            &mut self,
            edit: impl FnOnce(&mut Vec<(String, String)>) -> Result<T, TErrors>,
        ) -> Result<T, TErrors> {
            let _lock = self.file.lock(true)?;
            self.refresh_locked()?;
            // Give the callback a copy. Its edits must stay out of the live cache until the
            // complete snapshot has been written successfully.
            let mut next = KnownFile::new(self.file.get_path());
            next.set_contents(self.file.content.clone());
            let value = edit(&mut next.content)?;
            next.reindex();
            next.create_file()?;
            self.file = next;
            self.snapshot_pending = false;
            self.content_stale = false;
            Ok(value)
        }

        /// Exports a snapshot to a new file readable by older Injekt versions.
        ///
        /// Refuses to replace an existing destination. The export does not
        /// include integrity checks or edit history.
        pub fn export_legacy(&mut self, path: impl AsRef<std::path::Path>) -> Result<(), TErrors> {
            self.read_data()?;
            self.file.export_legacy(path.as_ref())
        }
    }
}

/// The in-memory path, row buffer and lookup index used by [`shard::Instance`].
///
/// [`file_manip::KnownFile::new`] records a path without opening it. Editing its rows only
/// updates memory. Use an `Instance` for reading or writing the database on disk.
pub mod file_manip {
    mod entries;

    use std::fs::File;
    use std::io::BufWriter;
    use std::io::{Seek, SeekFrom, Write};
    use std::path::Path;

    use crate::{
        reliability::{self, Stamp},
        shard::TErrors,
        storage::{self, Change},
    };

    /// Low-level file handle that stores a path, and the parsed in-memory content
    /// of a `.dat` database file.
    ///
    /// Public row edits update the buffer. Use [`crate::shard::Instance`] to
    /// coordinate disk access and publish changes.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use injekt2::shard::Instance;
    ///
    /// let mut db = Instance::default();
    /// db.set_key_value("hello".to_string(), "world".to_string());
    /// db.write_pair().unwrap();
    /// ```
    pub struct KnownFile {
        pub(crate) path: String,
        pub(crate) content: Vec<(String, String)>,
        index: std::collections::HashMap<String, usize>,
        // disk_len includes an incomplete append, valid_len stops at the last good record,
        // and base_len marks where the journal begins.
        disk_len: u64,
        valid_len: u64,
        base_len: u64,
        pub(crate) stamp: Option<Stamp>,
    }

    impl KnownFile {
        pub(crate) fn reindex(&mut self) {
            self.index.clear();
            self.index.reserve(self.content.len());
            for (i, (key, _)) in self.content.iter().enumerate() {
                // Keep the first position for lookup. Later duplicates still live in
                // content and remain visible during ordered iteration.
                if !self.index.contains_key(key) {
                    self.index.insert(key.clone(), i);
                }
            }
        }
        pub(crate) fn find_index(&self, key: &str) -> Option<usize> {
            self.index.get(key).copied()
        }
        fn apply_indexed(&mut self, change: Change<'_>) {
            match change {
                Change::Insert(k, v) => self.append_contents(k.into(), v.into()),
                Change::Upsert(k, v) => {
                    if let Some(i) = self.find_index(k) {
                        self.content[i].1 = v.into();
                    } else {
                        self.append_contents(k.into(), v.into());
                    }
                }
                Change::Delete(k) => self.remove_contents(k),
            }
        }
        pub(crate) fn try_replay_tail(&mut self, stamp: Option<Stamp>) -> Result<bool, TErrors> {
            let (Some(old), Some(new)) = (self.stamp, stamp) else {
                return Ok(false);
            };
            // Native generation is immutable under the cooperating writer protocol.
            // Shrinks, same-length edits, legacy data and replaced snapshots reload.
            if old.header != new.header
                || old.header[..4] != storage::SNAPSHOT.to_le_bytes()
                || self.base_len < storage::SNAPSHOT_HEADER as u64
                || self.valid_len < self.base_len
                || self.disk_len != old.len
                || new.len <= old.len
                || self.valid_len > old.len
            {
                return Ok(false);
            }
            use std::io::Read;
            let mut f = File::open(&self.path).map_err(|_| TErrors::ReadBytesError)?;
            f.seek(SeekFrom::Start(self.valid_len))
                .map_err(|_| TErrors::ReadBytesError)?;
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes)
                .map_err(|_| TErrors::ReadBytesError)?;
            if bytes.len() as u64 != new.len - self.valid_len {
                return Err(TErrors::SnapshotConflict);
            }
            // Validate the entire new tail before mutating the live cache.
            let (changes, consumed) = storage::parse_journal_tail(&bytes)?;
            for change in changes {
                self.apply_indexed(change);
            }
            self.valid_len += consumed;
            self.disk_len = new.len;
            self.stamp = Some(new);
            Ok(true)
        }
        /// Creates an empty, in-memory handle for `path` without opening a file.
        pub fn new(path: impl Into<String>) -> Self {
            Self {
                path: path.into(),
                content: Vec::new(),
                index: Default::default(),
                disk_len: 0,
                valid_len: 0,
                base_len: 0,
                stamp: None,
            }
        }

        /// Creates a new [`KnownFile`] for the given path.
        ///
        /// If the file does not exist it is created as an empty file. If it already
        /// exists it is left untouched. The in-memory `content` always starts empty;
        /// call [`KnownFile::read_file`] to populate it from disk.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors`] if locking, reading metadata, or file creation fails.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let db = Instance::default();
        /// assert_eq!(db.get_file().get_path(), "./default.dat");
        /// assert!(db.get_file().get_contents().is_empty());
        /// ```
        pub(crate) fn init(path: String) -> Result<Self, TErrors> {
            let mut handle = Self::new(path);
            let _lock = handle.lock(true)?;
            match handle.current_stamp()? {
                Some(stamp) => handle.stamp = Some(stamp),
                None => handle.create_file()?,
            }
            Ok(handle)
        }

        pub(crate) fn lock(&self, exclusive: bool) -> Result<File, TErrors> {
            reliability::lock(self.get_path_path(), exclusive).map_err(|_| TErrors::FileIOError)
        }

        pub(crate) fn current_stamp(&self) -> Result<Option<Stamp>, TErrors> {
            reliability::stamp(self.get_path_path()).map_err(|_| TErrors::FileIOError)
        }

        pub(crate) fn retarget(&mut self, path: String) {
            self.path = path;
            self.stamp = self.current_stamp().ok().flatten();
        }

        pub(crate) fn reload(&mut self, stamp: Option<Stamp>) -> Result<(), TErrors> {
            if stamp.is_some() {
                self.read_file()?;
            } else {
                self.truncate_contents();
                self.disk_len = 0;
                self.valid_len = 0;
                self.base_len = 0;
            }
            self.stamp = stamp;
            Ok(())
        }

        /// Deletes the file at `self.path` from disk.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors::FileIOError`] if the file cannot be removed.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.file_blank().unwrap(); // file is now removed from disk
        /// ```
        pub(crate) fn blank(&self) -> Result<(), TErrors> {
            reliability::remove_database(self.get_path_path()).map_err(|_| TErrors::FileIOError)
        }

        /// Clears the in-memory content vector without touching the file on disk.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let mut kf = KnownFile::new("./data.dat");
        /// kf.append_contents("a".to_string(), "1".to_string());
        /// kf.truncate_contents();
        /// assert!(kf.get_contents().is_empty());
        /// ```
        pub fn truncate_contents(&mut self) {
            self.content.clear();
            self.index.clear();
        }

        /// Writes and syncs the in-memory snapshot to a temporary sibling file.
        ///
        /// Each entry is serialised in a binary length-prefixed format:
        /// - 4 bytes (u32, little-endian): byte length of the key
        /// - N bytes: key encoded as UTF-8
        /// - 4 bytes (u32, little-endian): byte length of the value
        /// - M bytes: value encoded as UTF-8
        ///
        /// The writer requires a new temporary path. An existing file is never
        /// truncated, and the destination is replaced only after a successful sync.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors`] if the temp file cannot be created, written, or flushed.
        fn run_temp(&self, temp: &Path, legacy: bool) -> Result<u64, TErrors> {
            let temp_file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(temp)
                .map_err(|_| TErrors::TempCreate)?;
            let mut writer = BufWriter::new(temp_file);
            storage::write_snapshot_bounded(&mut writer, &self.content, legacy)?;
            writer.flush().map_err(|_| TErrors::FlushError)?;
            writer
                .get_ref()
                .sync_all()
                .map_err(|_| TErrors::FlushError)?;
            writer
                .get_ref()
                .metadata()
                .map(|m| m.len())
                .map_err(|_| TErrors::FileIOError)
        }

        pub(crate) fn create_file(&mut self) -> Result<(), TErrors> {
            let target = reliability::canonical_database(self.get_path_path())
                .map_err(|_| TErrors::FilePathError)?;
            let temp = reliability::temporary(&target);
            let len = self.publish_snapshot(&target, &temp, false)?;
            self.disk_len = len;
            self.valid_len = len;
            self.base_len = len;
            self.stamp = self.current_stamp().ok().flatten();
            Ok(())
        }

        pub(crate) fn export_legacy(&self, destination: &Path) -> Result<(), TErrors> {
            let lock = reliability::lock(destination, true).map_err(|_| TErrors::FileIOError)?;
            let target =
                reliability::canonical_database(destination).map_err(|_| TErrors::FilePathError)?;
            if reliability::stamp(&target)
                .map_err(|_| TErrors::FileIOError)?
                .is_some()
            {
                return Err(TErrors::FileCreateError);
            }
            let temp = reliability::temporary(&target);
            self.publish_snapshot(&target, &temp, true)?;
            drop(lock);
            Ok(())
        }

        fn publish_snapshot(
            &self,
            target: &Path,
            temp: &Path,
            legacy: bool,
        ) -> Result<u64, TErrors> {
            let result = self.run_temp(temp, legacy).and_then(|len| {
                reliability::publish(temp, target).map_err(|_| TErrors::TempReplace)?;
                Ok(len)
            });
            if result.is_err() && result != Err(TErrors::TempCreate) {
                let _ = std::fs::remove_file(temp);
            }
            result
        }

        pub(crate) fn should_compact(&self) -> bool {
            self.valid_len.saturating_sub(self.base_len) >= self.base_len.max(1024 * 1024)
        }

        pub(crate) fn persist_change(
            &mut self,
            change: Change<'_>,
            snapshot: bool,
        ) -> Result<(), TErrors> {
            // A staged buffer can contain many edits. A single journal entry would describe
            // only the last one, so save the entire buffer in that case.
            if snapshot || self.base_len == 0 {
                let mut updated = Self::new(&self.path);
                updated.set_contents(self.content.clone());
                updated.apply_indexed(change);
                updated.create_file()?;
                *self = updated;
            } else {
                if self.stamp.is_none() {
                    self.create_file()?;
                }
                // Sync the append before changing the cache. If writing fails, callers must
                // never see a new value merely because it was requested.
                self.append_change(&change)?;
                self.apply_indexed(change);
                self.stamp = self.current_stamp().ok().flatten();
            }
            Ok(())
        }

        fn append_change(&mut self, change: &Change<'_>) -> Result<(), TErrors> {
            let bytes = change.encode()?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&self.path)
                .map_err(|_| TErrors::WriteBytesError)?;
            let actual = file.metadata().map_err(|_| TErrors::FileIOError)?.len();
            if actual != self.disk_len {
                return Err(TErrors::SnapshotConflict);
            }
            // Discard only the incomplete suffix identified during replay. Starting a new
            // frame after those bytes would make it unreadable.
            if self.valid_len != actual {
                file.set_len(self.valid_len)
                    .map_err(|_| TErrors::WriteBytesError)?;
                self.disk_len = self.valid_len;
            }
            file.seek(SeekFrom::Start(self.valid_len))
                .map_err(|_| TErrors::WriteBytesError)?;
            let result = file
                .write_all(&bytes)
                .map_err(|_| TErrors::WriteBytesError)
                .and_then(|_| file.sync_all().map_err(|_| TErrors::FlushError));
            if let Err(err) = result {
                // A later open can still recover a partial trailing frame.
                let _ = file.set_len(self.valid_len).and_then(|_| file.sync_all());
                return Err(err);
            }
            self.valid_len += bytes.len() as u64;
            self.disk_len = self.valid_len;
            Ok(())
        }

        /// Reads the `.dat` file from disk and updates the in-memory content.
        ///
        /// The file is opened fresh by path on every call, so the result always
        /// reflects the current state on disk regardless of previous writes.
        /// Replays length-prefixed records and incremental edits in file order.
        /// An incomplete final record is ignored and removed on the next append;
        /// complete records with invalid UTF-8 are rejected.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors::ReadBytesError`] if the file cannot be opened or read.
        /// Returns [`TErrors::CorruptData`] if a complete frame fails verification.
        ///
        /// # Example
        ///
        /// ```no_run
        /// use injekt2::shard::Instance;
        ///
        /// let mut db = Instance::default();
        /// db.set_key_value("lang".to_string(), "Rust".to_string());
        /// db.write_pair().unwrap();
        ///
        /// // A new instance reading the same file from disk
        /// let mut db2 = Instance::default();
        /// db2.read_data().unwrap();
        /// assert_eq!(db2.get_file().get_contents()[0].0, "lang");
        /// ```
        pub(crate) fn read_file(&mut self) -> Result<(), TErrors> {
            let bytes = std::fs::read(&self.path).map_err(|_| TErrors::ReadBytesError)?;
            let (content, valid_len, base_len) = storage::replay(&bytes)?;
            self.set_contents(content);
            self.disk_len = bytes.len() as u64;
            self.valid_len = valid_len;
            self.base_len = base_len;
            Ok(())
        }

        /// Returns a reference to the file path.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let kf = KnownFile::new("./mydb.dat");
        /// assert_eq!(kf.get_path(), "./mydb.dat");
        /// ```
        pub fn get_path(&self) -> &str {
            &self.path
        }

        /// Borrow the stored path as a [`Path`] so you can call methods such as
        /// `file_name()` without allocating a new string.
        pub fn get_path_path(&self) -> &Path {
            std::path::Path::new(self.get_path())
        }

        /// Replaces the stored file path.
        ///
        /// Note: changing the path does **not** move the file on disk.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let mut kf = KnownFile::new("./old.dat");
        /// kf.set_path("./new.dat".to_string());
        /// assert_eq!(kf.get_path(), "./new.dat");
        /// ```
        pub fn set_path(&mut self, path: String) {
            self.path = path;
        }

        /// Returns a slice of the full in-memory content vector.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let mut kf = KnownFile::new("./data.dat");
        /// kf.append_contents("a".to_string(), "1".to_string());
        /// assert_eq!(kf.get_contents(), [("a".to_string(), "1".to_string())]);
        /// ```
        pub fn get_contents(&self) -> &[(String, String)] {
            &self.content
        }

        /// Replaces the entire in-memory content vector.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let mut kf = KnownFile::new("./data.dat");
        /// kf.set_contents(vec![("x".to_string(), "10".to_string())]);
        /// assert_eq!(kf.get_contents().len(), 1);
        /// ```
        pub fn set_contents(&mut self, content: Vec<(String, String)>) {
            self.content = content;
            self.reindex();
        }

        /// Appends a single key-value pair to the in-memory content.
        ///
        /// This does **not** write to disk. To persist a handle's contents, pass it
        /// to [`crate::shard::Instance::set_file`] and call
        /// [`crate::shard::Instance::write_all`].
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let mut kf = KnownFile::new("./data.dat");
        /// kf.append_contents("version".to_string(), "1.0".to_string());
        /// assert_eq!(kf.get_contents().len(), 1);
        /// ```
        pub fn append_contents(&mut self, key: String, value: String) {
            self.index.entry(key.clone()).or_insert(self.content.len());
            self.content.push((key, value));
        }

        /// Copy all supplied pairs to the end of the in-memory buffer in order. Duplicate
        /// keys are preserved and the first match stays indexed. No file is written.
        pub fn extend_contents(&mut self, content: &[(String, String)]) {
            for (k, v) in content {
                self.append_contents(k.clone(), v.clone());
            }
        }

        /// Removes all entries whose key matches `key` from the in-memory content.
        ///
        /// This does **not** write to disk. To persist a handle's contents, pass it
        /// to [`crate::shard::Instance::set_file`] and call
        /// [`crate::shard::Instance::write_all`].
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let mut kf = KnownFile::new("./data.dat");
        /// kf.append_contents("keep".to_string(), "this".to_string());
        /// kf.append_contents("remove".to_string(), "me".to_string());
        /// kf.remove_contents("remove");
        /// assert_eq!(kf.get_contents().len(), 1);
        /// assert_eq!(kf.get_contents()[0].0, "keep");
        /// ```
        pub fn remove_contents(&mut self, key: &str) {
            if self.index.contains_key(key) {
                self.content.retain(|(x, _)| x != key);
                self.reindex();
            }
        }

        /// Updates the value of an existing key in-place, preserving its position
        /// in the content vector. If the key does not exist,
        /// [`TErrors::IndexError`] is returned.
        ///
        /// This does **not** write to disk. To persist a handle's contents, pass it
        /// to [`crate::shard::Instance::set_file`] and call
        /// [`crate::shard::Instance::write_all`].
        ///
        /// # Errors
        ///
        /// Returns [`TErrors::IndexError`] if the key is not found in the in-memory content.
        ///
        /// # Example
        ///
        /// ```
        /// use injekt2::file_manip::KnownFile;
        ///
        /// let mut kf = KnownFile::new("./data.dat");
        /// kf.append_contents("score".to_string(), "10".to_string());
        /// kf.update_by_key("score".to_string(), "99".to_string()).unwrap();
        /// assert_eq!(kf.get_contents()[0].1, "99");
        /// ```
        pub fn update_by_key(&mut self, key: String, new_value: String) -> Result<(), TErrors> {
            let Some(key_index) = self.find_index(&key) else {
                return Err(TErrors::IndexError);
            };

            self.content[key_index] = (key, new_value);

            Ok(())
        }
    }
}

/// In-memory files, collections, and borrowed views of their key-value pairs.
///
/// A [`local::LocalFile`] owns its strings. A [`local::Blob`] borrows slices of existing
/// rows, so its source files must stay alive while the view is in use. Use
/// [`local::Blob::to_local_file`] when you need an independent copy.
pub mod local {
    mod blobs;
    mod files;

    use crate::shard::TErrors;

    use super::shard::Instance;

    /// A labeled collection of owned in-memory files.
    pub struct LocalFileCollection {
        /// A name for the whole collection, such as `"settings"`.
        pub label: String,
        /// Files in insertion order. Several files may share a title.
        pub files: Vec<LocalFile>,
    }

    impl LocalFileCollection {
        /// Rename the group in memory without changing any file titles.
        pub fn set_label(&mut self, label: String) {
            self.label = label
        }

        /// Replace the entire file list by taking ownership of `files`. The label stays the
        /// same.
        pub fn set_files(&mut self, files: Vec<LocalFile>) {
            self.files = files
        }

        /// Borrow the group label without copying the string.
        pub fn get_label(&self) -> &str {
            &self.label
        }

        /// Borrow the ordered file list. An empty collection returns an empty slice.
        pub fn get_files(&self) -> &[LocalFile] {
            &self.files
        }

        /// Move one file to the end of the group, even if its title already exists.
        pub fn append_files(&mut self, file: LocalFile) {
            self.files.push(file);
        }

        /// Clone each supplied file and append the copies. The caller keeps the originals.
        pub fn extend_files(&mut self, files: &[LocalFile]) {
            self.files.extend_from_slice(files);
        }
    }

    /// An owned, named set of key-value pairs held in memory.
    ///
    /// The title is a label. Creating a `LocalFile` never opens a path. Use
    /// [`Self::from_instance`] to copy a refreshed database view.
    ///
    /// ```rust
    /// use injekt2::local::LocalFile;
    /// let mut notes = LocalFile::from_entries("notes", [("tag", "red"), ("tag", "blue")]);
    /// assert_eq!(notes.get("tag"), Some("red"));
    /// notes.update_content(("tag".into(), "green".into()));
    /// assert_eq!(notes.len(), 1); // Both old tags were replaced.
    /// ```
    #[derive(Clone)]
    pub struct LocalFile {
        /// Name used to find the file in a [`LocalFileCollection`].
        pub title: String,
        /// Owned key-value pairs, preserving row order and repeated keys.
        pub content: Vec<(String, String)>,
    }

    /// Consume an instance and copy its current cache without refreshing from disk.
    ///
    /// # Panics
    ///
    /// Panics if the instance path has no usable filename. Use [`LocalFile::from_instance`]
    /// to refresh and handle errors explicitly.
    impl From<Instance> for LocalFile {
        fn from(value: Instance) -> Self
        where
            Self: Sized,
        {
            let Ok(title) = value.get_file_name() else {
                panic!("TErrors::FilePathError")
            };

            let content = value.get_file_content().to_vec();

            Self { title, content }
        }
    }

    impl LocalFile {
        /// Borrow the title without copying it.
        pub fn get_title(&self) -> &str {
            &self.title
        }

        /// Borrow every pair in order. Use [`Self::get`] for a single key.
        pub fn get_content(&self) -> &[(String, String)] {
            &self.content
        }

        /// Change only the in-memory title. This does not rename anything on disk.
        pub fn set_title(&mut self, title: String) {
            self.title = title
        }

        /// Replace all rows with copies of `content`, leaving the caller’s slice unchanged.
        pub fn set_content(&mut self, content: &[(String, String)]) {
            self.content = content.to_vec()
        }

        /// Move one pair to the end, preserving any earlier rows with the same key.
        pub fn append_content(&mut self, pair: (String, String)) {
            self.content.push(pair);
        }

        /// Append copies of all supplied pairs in slice order.
        pub fn extend_content(&mut self, pairs: &[(String, String)]) {
            self.content.extend_from_slice(pairs);
        }

        /// Remove every row with this exact key. Other rows keep their relative order.
        pub fn delete_content(&mut self, key: String) {
            self.content.retain(|(x, _)| *x != key);
        }

        /// Remove every match and append `pair` at the end. For an in-place update that
        /// preserves later duplicates, use [`Self::put`].
        pub fn update_content(&mut self, pair: (String, String)) {
            self.content.retain(|(key, _)| pair.0 != *key);
            self.append_content(pair);
        }

        /// Clones both in-memory buffers without reading from disk.
        pub fn dual_read(
            &mut self,
            instance: Instance,
        ) -> (Vec<(String, String)>, Vec<(String, String)>) {
            let local_data = self.get_content().to_vec();
            let instance_data = instance.get_file_content().to_vec();
            (local_data, instance_data)
        }
        /// Appends locally, then attempts to write the pair through the instance.
        /// The two steps are independent. A disk failure leaves the local addition in
        /// place, and an existing key can cause the instance to skip the insert.
        pub fn dual_write(
            &mut self,
            mut instance: Instance,
            pair: (String, String),
        ) -> Result<(), TErrors> {
            let (key, value) = pair.clone();
            self.append_content(pair);
            instance.set_key_value(key, value);
            instance.write_pair()?;
            self.dual_check(&instance)
        }
        /// Removes matching local pairs, then deletes the key on disk.
        /// The local removal stays in effect even if the disk operation returns an error.
        pub fn dual_delete(
            &mut self,
            mut instance: Instance,
            pair: (String, String),
        ) -> Result<(), TErrors> {
            let (key, value) = pair;
            self.delete_content(key.clone());
            instance.set_key_value(key, value);
            instance.delete_pair()?;
            Ok(())
        }
        /// Updates local contents, then updates the existing in-memory and on-disk pair.
        /// The local change happens first. If the instance cache lacks the key, this
        /// returns [`TErrors::IndexError`] with the local change still in place.
        pub fn dual_update(
            &mut self,
            mut instance: Instance,
            pair: (String, String),
        ) -> Result<(), TErrors> {
            let (key, value) = pair.clone();
            self.update_content(pair);
            if !instance
                .get_file_content()
                .iter()
                .any(|(existing, _)| existing == &key)
            {
                return Err(TErrors::IndexError);
            }
            instance.set_key_value(key, value);
            instance.update_pair()?;

            Ok(())
        }

        /// Compares the local file content with the instance's content, returning an error if they do not match.
        pub fn dual_check(&self, instance: &Instance) -> Result<(), TErrors> {
            for (key, value) in instance.get_file_content() {
                if let Some(existing) = self.get(key) {
                    if existing != value {
                        return Err(TErrors::IndexError);
                    }
                } else {
                    return Err(TErrors::IndexError);
                }
            }
            Ok(())
        }
    }

    /// An ordered collection of named blobs.
    ///
    /// The collection owns the blobs, but the slices inside each [`Blob`]
    /// remain borrowed. Titles and labels are case-sensitive. Duplicate titles
    /// are allowed; title-based operations use the first match.
    ///
    /// ```
    /// use injekt2::local::{Blob, BlobCollection};
    ///
    /// let settings = [("theme".to_owned(), "dark".to_owned())];
    /// let mut blob = Blob::new("ui", "preferences");
    /// blob.append_content(&settings);
    ///
    /// let mut blobs = BlobCollection::new();
    /// blobs.push(blob);
    /// assert_eq!(
    ///     blobs.get("preferences").unwrap().search_content("theme"),
    ///     Some(settings.as_slice()),
    /// );
    /// ```
    #[derive(Debug, Default)]
    pub struct BlobCollection<'a> {
        /// Blobs in insertion order.
        pub collection: Vec<Blob<'a>>,
    }

    impl<'a> BlobCollection<'a> {
        /// Creates an empty collection.
        pub fn new() -> Self {
            Self::default()
        }

        /// Returns the number of blobs.
        pub fn len(&self) -> usize {
            self.collection.len()
        }

        /// Returns whether the collection has no blobs.
        pub fn is_empty(&self) -> bool {
            self.collection.is_empty()
        }

        /// Returns the blobs in insertion order.
        pub fn as_slice(&self) -> &[Blob<'a>] {
            &self.collection
        }

        /// Adds one blob to the end of the collection.
        pub fn push(&mut self, blob: Blob<'a>) {
            self.collection.push(blob);
        }

        /// Adds blobs to the end of the collection in iterator order.
        pub fn extend(&mut self, blobs: impl IntoIterator<Item = Blob<'a>>) {
            self.collection.extend(blobs);
        }

        /// Iterates over the blobs in insertion order.
        pub fn iter(&self) -> std::slice::Iter<'_, Blob<'a>> {
            self.collection.iter()
        }

        /// Returns the first blob whose title matches, or `None`.
        pub fn get(&self, title: &str) -> Option<&Blob<'a>> {
            self.iter().find(|blob| blob.get_title() == title)
        }

        /// Returns mutable access to the first blob whose title matches, or `None`.
        pub fn get_mut(&mut self, title: &str) -> Option<&mut Blob<'a>> {
            self.collection
                .iter_mut()
                .find(|blob| blob.get_title() == title)
        }

        /// Iterates over blobs with the given label in insertion order.
        pub fn by_label<'b>(&'b self, label: &'b str) -> impl Iterator<Item = &'b Blob<'a>> + 'b {
            self.iter().filter(move |blob| blob.get_label() == label)
        }

        /// Replaces the first matching blob in place and returns the previous one.
        ///
        /// Returns `None` without changing the collection when the title is absent.
        pub fn replace(&mut self, title: &str, blob: Blob<'a>) -> Option<Blob<'a>> {
            let slot = self.get_mut(title)?;
            Some(std::mem::replace(slot, blob))
        }

        /// Removes and returns the first blob whose title matches.
        ///
        /// The other blobs keep their relative order. An absent title returns `None`.
        pub fn remove(&mut self, title: &str) -> Option<Blob<'a>> {
            let index = self.iter().position(|blob| blob.get_title() == title)?;
            Some(self.collection.remove(index))
        }
    }

    /// A named, ordered group of borrowed key-value slices.
    ///
    /// The source data must outlive the blob. Adding or replacing a slice does not
    /// clone its pairs or strings. Lookup by title uses the key of the first pair
    /// in each slice, not this blob's title or a source file's title. Empty slices
    /// can be stored, but are skipped by title-based operations.
    ///
    /// # Example
    ///
    /// ```
    /// use injekt2::local::{Blob, LocalFile};
    ///
    /// let file = LocalFile {
    ///     title: "preferences.dat".into(),
    ///     content: vec![("theme".into(), "dark".into())],
    /// };
    /// let mut blob = Blob::new("ui", "preferences");
    /// blob.append_content(file.get_content());
    /// assert_eq!(blob.search_content("theme"), Some(file.get_content()));
    /// ```
    #[derive(Debug, Default)]
    pub struct Blob<'a> {
        /// The label used to group or categorize this blob.
        pub label: String,
        /// The name of this blob, independent of the titles of its slices.
        pub title: String,
        /// Borrowed slices in insertion order.
        pub content: Vec<&'a [(String, String)]>,
    }

    impl<'a> Blob<'a> {
        /// Creates an empty blob with the given label and title.
        pub fn new(label: impl Into<String>, title: impl Into<String>) -> Self {
            Self {
                label: label.into(),
                title: title.into(),
                content: Vec::new(),
            }
        }

        /// Borrows each file's contents in collection order, using the collection's label.
        pub fn from_collection(
            title: impl Into<String>,
            collection: &'a LocalFileCollection,
        ) -> Self {
            Self {
                label: collection.get_label().to_owned(),
                title: title.into(),
                // Each slice points into a source file. Only the vector of references is
                // new, so even a large collection can be viewed without copying all its
                // strings.
                content: collection
                    .get_files()
                    .iter()
                    .map(LocalFile::get_content)
                    .collect(),
            }
        }

        /// Replaces this blob's label.
        pub fn set_label(&mut self, label: String) {
            self.label = label;
        }

        /// Replaces this blob's title.
        pub fn set_title(&mut self, title: String) {
            self.title = title;
        }

        /// Replaces all stored slices without copying their contents.
        pub fn set_content(&mut self, content: Vec<&'a [(String, String)]>) {
            self.content = content;
        }

        /// Returns this blob's label.
        pub fn get_label(&self) -> &str {
            &self.label
        }

        /// Returns this blob's title.
        pub fn get_title(&self) -> &str {
            &self.title
        }

        /// Returns the borrowed slices in insertion order.
        pub fn get_content(&self) -> &[&'a [(String, String)]] {
            &self.content
        }

        /// Appends one slice without copying its contents.
        pub fn append_content(&mut self, content: &'a [(String, String)]) {
            self.content.push(content);
        }

        /// Appends slices in iterator order without copying their contents.
        pub fn extend_content(
            &mut self,
            content: impl IntoIterator<Item = &'a [(String, String)]>,
        ) {
            self.content.extend(content);
        }

        /// Removes every slice whose pairs equal `content`.
        pub fn delete_content(&mut self, content: &[(String, String)]) {
            self.content.retain(|stored| *stored != content);
        }

        /// Returns the first slice whose first pair has the given key.
        pub fn search_content(&self, title: impl AsRef<str>) -> Option<&'a [(String, String)]> {
            self.content_index(title.as_ref())
                .map(|index| self.content[index])
        }

        /// Removes and returns the first slice whose first pair has the given key.
        pub fn remove_by_title(
            &mut self,
            title: impl AsRef<str>,
        ) -> Option<&'a [(String, String)]> {
            let index = self.content_index(title.as_ref())?;
            Some(self.content.remove(index))
        }

        /// Iterates over every pair in slice order without allocating a new vector.
        pub fn iter_pairs(&self) -> impl Iterator<Item = &'a (String, String)> + '_ {
            self.content.iter().flat_map(|slice| slice.iter())
        }

        /// Replaces the first slice that matches `title`, preserving its position.
        ///
        /// Future lookup uses the replacement slice's first key. An empty replacement
        /// remains stored but cannot be found by title.
        ///
        /// # Errors
        ///
        /// Returns [`TErrors::PairNotFound`] if no slice matches, leaving the blob unchanged.
        pub fn update_content(
            &mut self,
            title: impl AsRef<str>,
            content: &'a [(String, String)],
        ) -> Result<(), TErrors> {
            let index = self
                .content_index(title.as_ref())
                .ok_or(TErrors::PairNotFound)?;
            self.content[index] = content;
            Ok(())
        }

        fn content_index(&self, title: &str) -> Option<usize> {
            // A slice has no separate title field. Its first key is the lookup name, which
            // is why an empty slice never matches.
            self.content
                .iter()
                .position(|slice| slice.first().is_some_and(|(key, _)| key == title))
        }
    }
}

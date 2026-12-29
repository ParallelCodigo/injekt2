//! Configuration, validation and inspection without writing a database.
use super::*;

impl Limits {
    /// Set a total file budget in bytes, leaving all other defaults in force.
    /// Call `validate` to check a budget before opening a file.
    ///
    /// This sets the encoded file budget, including headers. The other limits still apply,
    /// so increasing this value alone will not increase the maximum size of one value.
    ///
    /// ```rust
    /// use injekt2::database::{Limits, Result};
    /// # fn main() -> Result<()> {
    /// let limits = Limits::for_file_bytes(4096);
    /// limits.validate()?;
    /// let bytes = limits.check_rows(&[("theme".into(), "dark".into())])?;
    /// assert!(bytes <= 4096);
    /// # Ok(()) }
    /// ```
    pub fn for_file_bytes(bytes: u64) -> Self {
        Self {
            max_file_bytes: bytes,
            ..Self::default()
        }
    }

    /// Check one text pair against the key and value byte limits.
    /// This does not include other rows, headers or the journal.
    pub fn check_pair(&self, key: &str, value: &str) -> Result<()> {
        self.validate()?;
        self.fields(key, value)
    }

    /// Validate a complete INJ2 snapshot and return its encoded size in bytes.
    pub fn check_rows(&self, rows: &[(String, String)]) -> Result<u64> {
        self.validate()?;
        self.rows(rows)
    }

    /// Validate a complete INJ3 snapshot and return its encoded size in bytes.
    pub fn check_typed_rows(&self, rows: &[(String, Value)]) -> Result<u64> {
        self.validate()?;
        typed::size(rows, self)
    }
}

impl Options {
    /// Require an existing database and permit writes to it.
    pub fn existing() -> Self {
        Self {
            create_if_missing: false,
            ..Self::default()
        }
    }

    /// Require an existing database and disallow writes through this handle.
    /// The database file stays unchanged. Coordinating with other processes can still
    /// require creating a lock file beside it.
    pub fn read_only() -> Self {
        Self {
            read_only: true,
            ..Self::existing()
        }
    }

    /// Use custom resource limits while preserving the other options.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Start a builder with a copy of this configuration for a given path.
    pub fn builder(&self, path: impl AsRef<Path>) -> Builder {
        Builder::new(path).options(self.clone())
    }
}

impl Builder {
    /// Prepare a database path with the default options. No file is opened.
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_owned(),
            options: Options::default(),
        }
    }

    /// The requested path, before filesystem resolution.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Inspect the accumulated options before opening a database.
    pub fn configuration(&self) -> &Options {
        &self.options
    }

    /// Check the options without opening the database or creating its lock.
    pub fn validate(&self) -> Result<()> {
        self.options.validate()
    }

    /// Publish an initial INJ2 snapshot. An existing file is never overwritten.
    pub fn create_new(self, rows: &[(String, String)]) -> Result<Database> {
        Database::create_new(self.path, self.options, rows)
    }

    /// Open an existing INJ3 snapshot. Typed files always require explicit creation.
    pub fn open_typed(self) -> Result<TypedDatabase> {
        TypedDatabase::open(self.path, self.options)
    }

    /// Publish an initial INJ3 snapshot without overwriting an existing file.
    ///
    /// ```no_run
    /// use injekt2::database::{Builder, Result, Value};
    /// # fn main() -> Result<()> {
    /// let db = Builder::new("profile.inj3").create_typed(&vec![])?;
    /// db.put_many([
    ///     ("name", Value::Text("Ana".into())),
    ///     ("photo", Value::Binary(vec![0, 255])),
    /// ])?;
    /// assert_eq!(db.get_bytes("photo")?, Some(vec![0, 255]));
    /// # Ok(()) }
    /// ```
    pub fn create_typed(self, rows: &TypedRows) -> Result<TypedDatabase> {
        TypedDatabase::create_new(self.path, self.options, rows)
    }
}

impl Statistics {
    /// Validate an existing text database once using the default limits.
    /// The shared lock may create a lock sidecar, but never creates the database.
    pub fn read(path: impl AsRef<Path>) -> Result<Self> {
        Database {
            cache: Default::default(),
            path: canonical(path.as_ref())?,
            options: Options::read_only(),
        }
        .inspect()
    }

    /// Whether all physical bytes passed validation.
    pub fn is_clean(&self) -> bool {
        self.integrity == Integrity::Clean
    }

    /// Whether an incomplete suffix can be removed by [`Database::recover_tail`].
    pub fn has_recoverable_tail(&self) -> bool {
        self.integrity == Integrity::RecoverableTail
    }

    /// Live entries beyond the first occurrence of each key.
    pub fn duplicate_count(&self) -> u64 {
        self.entry_count.saturating_sub(self.distinct_keys)
    }

    /// Bytes required for a compact native snapshot, including field lengths.
    /// Saturates for manually constructed statistics exceeding the u64 range.
    /// The estimate counts the native header, two length fields per row and each live key
    /// and value. It excludes old edits that a checkpoint discards.
    pub fn checkpoint_bytes(&self) -> u64 {
        self.live_payload_bytes
            .saturating_add(self.entry_count.saturating_mul(String::ROW_OVERHEAD))
            .saturating_add(storage::SNAPSHOT_HEADER as u64)
    }

    /// Bytes a checkpoint would save, including any torn tail. Zero if it would grow.
    pub fn reclaimable_bytes(&self) -> u64 {
        self.file_bytes.saturating_sub(self.checkpoint_bytes())
    }
}

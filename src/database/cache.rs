//! One generation per handle family. Callers hold a database lock while
//! matching the stamp and accessing the file. No file handle survives a call.
use super::*;
use std::sync::{Arc, Mutex};

type Slot<T> = Option<(reliability::Stamp, Arc<T>)>;
/// Clones share the same slot through the outer `Arc`. An inner `Arc` lets readers keep
/// using a completed index after the mutex has been released.
pub(super) struct Cache<T>(Arc<Mutex<Slot<T>>>);
impl<T> Clone for Cache<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }
}
impl<T> fmt::Debug for Cache<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cache")
    }
}
impl<T> Cache<T> {
    pub(super) fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    /// Reuse the index when the file stamp still matches. Otherwise call `build` under the
    /// mutex so two readers do not build the same index at once.
    pub(super) fn read(
        &self,
        path: &Path,
        magic: &[u8; 4],
        build: impl FnOnce() -> Result<T>,
    ) -> Result<Arc<T>> {
        let stamp = reliability::stamp(path)
            .map_err(|e| ioerr("read generation", path, e))?
            .ok_or_else(|| Error::Missing(path.to_owned()))?;
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((saved, index)) = &*slot {
            if *saved == stamp {
                return Ok(index.clone());
            }
        }
        // Clear the old slot first. If rebuilding fails, the next read must validate the
        // file again instead of returning an obsolete index.
        *slot = None;
        let index = Arc::new(build()?);
        // Only native headers carry the generation information used for reuse. A legacy
        // file can be read, but its index is rebuilt on each access.
        if stamp.header[..4] == storage::SNAPSHOT.to_le_bytes() && &stamp.header[4..8] == magic {
            *slot = Some((stamp, index.clone()));
        }
        Ok(index)
    }
}

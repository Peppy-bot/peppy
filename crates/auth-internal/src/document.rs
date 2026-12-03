//! The json5 documents this crate keeps on disk: the credentials
//! ([`crate::storage`]), the enrollment record ([`crate::enrollment`]) and the
//! selection ([`crate::selection`]). Each one carries a schema version, and there
//! is one reader per document, for one version: a file of another version is
//! rejected, and the message names what the user does to write the document anew.

use std::path::Path;

use serde::{Serialize, de::DeserializeOwned};

use crate::error::{Error, Result};
use daemon_config::fs_perms::restrict_file;

/// A document with a schema version.
pub(crate) trait Versioned {
    /// The one version this crate reads and writes.
    const VERSION: u32;
    /// The kind of document, as a message names it: `credentials`,
    /// `enrollment`, `selection`.
    const WHAT: &'static str;
    /// What the user does when the document at `path` cannot be read, so that
    /// a command writes it anew.
    fn remedy(path: &Path) -> String;

    /// The version the file carries; `0` when it carries none.
    fn version(&self) -> u32;
}

/// Reads the document at `path`. `Ok(None)` when the file is absent. An error
/// when it is present but does not parse or is of another version; the
/// message names the remedy.
pub(crate) fn load<T: DeserializeOwned + Versioned>(path: &Path) -> Result<Option<T>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Io(e)),
    };
    let document: T = serde_json5::from_str(&content).map_err(|e| {
        Error::Auth(format!(
            "failed to parse {}: {e}; {}",
            path.display(),
            T::remedy(path)
        ))
    })?;
    if document.version() != T::VERSION {
        return Err(Error::Auth(format!(
            "{} file {} is an unsupported format (v{}, expected v{}); {}",
            T::WHAT,
            path.display(),
            document.version(),
            T::VERSION,
            T::remedy(path)
        )));
    }
    Ok(Some(document))
}

/// Writes `document` to `path` atomically and owner-only, as [`publish`] does.
pub(crate) fn save<T: Serialize + Versioned>(path: &Path, document: &T) -> Result<()> {
    let content = json5_pretty::to_string_pretty(document)
        .map_err(|e| Error::Auth(format!("failed to serialize the {}: {e}", T::WHAT)))?;
    publish(path, &content)
}

/// Writes `content` to `path` atomically and owner-only. Every file this crate
/// writes is a secret or sits next to one under `conf/`, and the explicit
/// chmod keeps the mode whatever mode the staging file is created with.
pub(crate) fn publish(path: &Path, content: &str) -> Result<()> {
    config::atomic_write::publish_atomic(path, |tmp| {
        std::fs::write(tmp, content)?;
        restrict_file(tmp)
    })?;
    Ok(())
}

/// Removes the file at `path`. Absent is not an error: there is then no
/// document.
pub(crate) fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::Io(e)),
    }
}

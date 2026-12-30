use config::atomic_write::publish_atomic;
use daemon_config::consts::PeppyDirs;
use peppylib::write_access::WriteEpoch;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::Path;

// The first block begins at 2^48, above Unix millisecond IDs through year 9999.
const FIRST_EPOCH: u32 = 1 << 16;

/// Checks that the next daemon has a range of write IDs without reserving it.
pub fn check_write_epoch(dirs: &PeppyDirs) -> io::Result<()> {
    next_epoch(&dirs.write_epoch_path()).map(|_| ())
}

fn storage_error(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "Cannot access the write epoch at {} ({error}). Check disk space and the daemon's \
             access to the file and its directory. Preserve the last reserved range.",
            path.display()
        ),
    )
}

fn next_epoch(path: &Path) -> io::Result<u32> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(FIRST_EPOCH),
        Err(error) => return Err(storage_error(path, &error)),
    };
    let invalid = || {
        io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Invalid write epoch at {}. Stop the daemon and all connected consumers. \
                 Restore only the last reserved range. Deleting the file or restoring an \
                 older range can repeat write IDs.",
                path.display()
            ),
        )
    };
    let previous = u32::from_le_bytes(bytes.try_into().map_err(|_| invalid())?);
    if previous < FIRST_EPOCH {
        return Err(invalid());
    }
    previous.checked_add(1).ok_or_else(|| {
        io::Error::other(format!(
            "Write epochs exhausted at {}. Keep the file. Stop the daemon and all connected \
             consumers, then use a new `PEPPY_HOME` with a new `core_node_name`.",
            path.display()
        ))
    })
}

/// The daemon singleton lock spans the read, publication and directory sync,
/// including on an in-process restart. The daemon issues grants only after all three.
pub(super) fn reserve(dirs: &PeppyDirs) -> io::Result<WriteEpoch> {
    let path = dirs.write_epoch_path();
    let epoch = next_epoch(&path)?;
    publish_atomic(&path, |tmp| fs::write(tmp, epoch.to_le_bytes()))
        .and_then(|_| File::open(dirs.root())?.sync_all())
        .map_err(|error| storage_error(&path, &error))?;
    Ok(WriteEpoch(epoch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_starts_reserve_disjoint_ranges_without_a_clock() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = PeppyDirs::new(temp.path());
        let first = reserve(&dirs).unwrap();
        let next = reserve(&dirs).unwrap();
        assert!(next.base() > first.base() + u64::from(u32::MAX));
    }

    #[test]
    fn an_unreadable_or_exhausted_reservation_stops_startup() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = PeppyDirs::new(temp.path());
        let path = dirs.write_epoch_path();
        for record in [
            b"bad".as_slice(),
            &0u32.to_le_bytes(),
            &u32::MAX.to_le_bytes(),
        ] {
            fs::write(&path, record).unwrap();
            reserve(&dirs).unwrap_err();
            assert_eq!(fs::read(&path).unwrap(), record);
        }
    }
}

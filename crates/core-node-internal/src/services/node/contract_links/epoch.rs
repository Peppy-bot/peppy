use config::atomic_write::publish_atomic;
use daemon_config::consts::PeppyDirs;
use peppylib::write_access::WriteEpoch;
use std::fs::{self, File};
use std::io::{self, ErrorKind};

// The first block begins at 2^48, above Unix millisecond IDs through year 9999.
const FIRST_EPOCH: u32 = 1 << 16;

/// The daemon singleton lock spans the read, publication and directory sync,
/// including on an in-process restart. The daemon issues grants only after all three.
pub(super) fn reserve(dirs: &PeppyDirs) -> io::Result<WriteEpoch> {
    reserve_in(dirs).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "Cannot reserve write IDs in {}: {error}",
                dirs.write_epoch_path().display()
            ),
        )
    })
}

fn reserve_in(dirs: &PeppyDirs) -> io::Result<WriteEpoch> {
    let path = dirs.write_epoch_path();
    let invalid = || io::Error::new(ErrorKind::InvalidData, "invalid write epoch");
    let epoch = match fs::read(&path) {
        Ok(bytes) => {
            let previous = u32::from_le_bytes(bytes.try_into().map_err(|_| invalid())?);
            if previous < FIRST_EPOCH {
                return Err(invalid());
            }
            previous
                .checked_add(1)
                .ok_or_else(|| io::Error::other("the daemon has exhausted its write epochs"))?
        }
        Err(error) if error.kind() == ErrorKind::NotFound => FIRST_EPOCH,
        Err(error) => return Err(error),
    };
    publish_atomic(&path, |tmp| fs::write(tmp, epoch.to_le_bytes()))?;
    File::open(dirs.root())?.sync_all()?;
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

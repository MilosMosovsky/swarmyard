//! One Swarmyard at a time. After a login macOS may start the app twice: once
//! for "Open at login" and once because it was open before.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};
use swarmyard::store::default_db_path;

/// After an update the old app starts the new one just before it ends.
const HANDOVER: Duration = Duration::from_secs(10);

/// Holds the place of the one running app until it is dropped.
pub struct Only(#[expect(dead_code, reason = "the lock ends with the file")] Option<File>);

/// Nothing when another copy is running. A lock that cannot be made is no
/// reason to stay away.
pub fn claim() -> Option<Only> {
    claim_at(&default_db_path().with_file_name("desktop.lock"), HANDOVER)
}

fn claim_at(path: &Path, wait: Duration) -> Option<Only> {
    let open = || {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
    };
    let file = match open() {
        Ok(file) => file,
        Err(err) => {
            eprintln!("swarmyard-desktop: {}: {err}", path.display());
            return Some(Only(None));
        }
    };
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Some(Only(Some(file))),
            Err(TryLockError::WouldBlock) if start.elapsed() < wait => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Error(err)) => {
                eprintln!("swarmyard-desktop: lock {}: {err}", path.display());
                return Some(Only(None));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_copy_goes_away_and_a_new_one_waits_for_the_old_one() {
        let dir = std::env::temp_dir().join(format!("swarmyard-single-{}", std::process::id()));
        let path = dir.join("state/desktop.lock");
        let first = claim_at(&path, Duration::ZERO).unwrap();
        assert!(claim_at(&path, Duration::ZERO).is_none());

        let old = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(first);
        });
        assert!(claim_at(&path, HANDOVER).is_some());
        old.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}

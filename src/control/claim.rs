use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

/// Errors produced when acquiring a process-level desktop actuation claim.
#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    #[error("Another acting FountainDive process already holds {0}")]
    Busy(PathBuf),
    #[error("Failed to acquire desktop claim at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Process-level advisory file lock (`runtime.lock`) enforcing at most one acting host.
#[derive(Debug)]
pub struct DesktopClaim {
    _file: File,
    path: PathBuf,
}

impl DesktopClaim {
    /// Non-blockingly acquires `runtime.lock` under `runtime_dir`.
    ///
    /// The lock file is never unlinked on drop so inode identity remains stable
    /// across concurrent contenders; the OS releases the lock when the fd closes.
    pub fn try_acquire(runtime_dir: &Path) -> Result<Self, ClaimError> {
        std::fs::create_dir_all(runtime_dir).map_err(|source| ClaimError::Io {
            path: runtime_dir.to_path_buf(),
            source,
        })?;
        let path = runtime_dir.join("runtime.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| ClaimError::Io {
                path: path.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file, path }),
            Err(TryLockError::WouldBlock) => Err(ClaimError::Busy(path)),
            Err(TryLockError::Error(source)) => Err(ClaimError::Io { path, source }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

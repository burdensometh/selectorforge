use crate::{Error, Result};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

const LOCK_NAME: &str = "LOCK";

pub(super) struct DirectoryLock {
    path: PathBuf,
}

impl DirectoryLock {
    pub(super) fn at(root: &Path) -> Self {
        Self { path: root.join(LOCK_NAME) }
    }

    pub(super) fn shared(&self) -> Result<Guard> {
        let file = self.open(false, false)?;
        file.lock_shared().map_err(|error| Error::io("lock database for snapshot", &self.path, error))?;
        Ok(Guard { _file: file })
    }

    pub(super) fn exclusive(&self) -> Result<Guard> {
        let file = self.open(true, false)?;
        file.lock().map_err(|error| Error::io("lock database for writer", &self.path, error))?;
        Ok(Guard { _file: file })
    }

    pub(super) fn initialize(&self) -> Result<Guard> {
        let file = self.open(true, true)?;
        file.lock().map_err(|error| Error::io("lock initializing database", &self.path, error))?;
        Ok(Guard { _file: file })
    }

    fn open(&self, exclusive: bool, create: bool) -> Result<File> {
        OpenOptions::new()
            .read(true)
            .write(exclusive)
            .create(create)
            .truncate(false)
            .open(&self.path)
            .map_err(|error| Error::io("open database lock", &self.path, error))
    }
}

pub(super) struct Guard {
    _file: File,
}

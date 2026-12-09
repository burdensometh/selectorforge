use super::identity::DatabaseIdentity;
use super::locks::DirectoryLock;
use super::{ReadView, replay};
use crate::journal::{Archive, Boundary, CommitReceipt, Journal, Transaction};
use crate::primary::Batch;
use crate::segment::{Layout, Manifest, PhysicalFile, PublishBoundary};
use crate::{Error, Result, Sequence};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopPoint {
    Wal(Boundary),
    Segment(PublishBoundary),
}

impl StopPoint {
    pub fn name(self) -> &'static str {
        match self {
            Self::Wal(Boundary::PartialBody) => "partial-body",
            Self::Wal(Boundary::BodySynced) => "body-synced",
            Self::Wal(Boundary::PartialSeal) => "partial-seal",
            Self::Wal(Boundary::SealSynced) => "seal-synced",
            Self::Segment(PublishBoundary::RowsInstalled) => "rows-installed",
            Self::Segment(PublishBoundary::PostingsInstalled) => "postings-installed",
            Self::Segment(PublishBoundary::ManifestStaged) => "manifest-staged",
            Self::Segment(PublishBoundary::ManifestPublished) => "manifest-published",
        }
    }

    pub fn points() -> [Self; 8] {
        [
            Self::Wal(Boundary::PartialBody),
            Self::Wal(Boundary::BodySynced),
            Self::Wal(Boundary::PartialSeal),
            Self::Wal(Boundary::SealSynced),
            Self::Segment(PublishBoundary::RowsInstalled),
            Self::Segment(PublishBoundary::PostingsInstalled),
            Self::Segment(PublishBoundary::ManifestStaged),
            Self::Segment(PublishBoundary::ManifestPublished),
        ]
    }
}

impl fmt::Display for StopPoint {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(self.name())
    }
}

impl FromStr for StopPoint {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::points().into_iter().find(|point| point.name() == value)
            .ok_or_else(|| Error::Input(format!("unknown stop point {value}")))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Maintenance {
    Flush,
    Compact,
}

#[derive(Clone, Debug)]
pub struct Database {
    root: PathBuf,
    pub(super) journal: Journal,
    pub(super) layout: Layout,
}

impl Database {
    fn at(root: &Path) -> Self {
        Self { root: root.to_owned(), journal: Journal::at(root), layout: Layout::at(root) }
    }

    pub fn initialize(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        fs::create_dir_all(root).map_err(|error| Error::io("create database directory", root, error))?;
        let database = Self::at(root);
        let _guard = database.lock().initialize()?;
        match fs::metadata(database.layout.manifest_path()) {
            Ok(_) => {
                replay::load(&database.layout, &database.journal)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !database.layout.physical_files(&Manifest::default())?.is_empty() {
                    return Err(Error::Corrupt("refusing initialization over existing segments without manifest".into()));
                }
                match fs::metadata(database.journal.path()) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => database.journal.create()?,
                    Ok(metadata) if metadata.len() == 0 => {}
                    Ok(_) => return Err(Error::Corrupt("refusing initialization over nonempty WAL without manifest".into())),
                    Err(error) => return Err(Error::io("stat WAL", database.journal.path(), error)),
                }
                database.layout.initialize()?;
            }
            Err(error) => return Err(Error::io("stat manifest", &database.layout.manifest_path(), error)),
        }
        DatabaseIdentity::ensure(root)?;
        Ok(database)
    }

    pub fn open(root: impl AsRef<Path>) -> Self {
        Self::at(root.as_ref())
    }

    /// The stable identity of this database directory, created on demand.
    ///
    /// Continuations embed this identifier and are sealed with its key. Two
    /// databases never share an identity, so a credential from one database is
    /// rejected by the other even if both hold identical sequences and keys.
    pub fn identity(&self) -> Result<DatabaseIdentity> {
        match DatabaseIdentity::load(&self.root) {
            Ok(identity) => Ok(identity),
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                // Serialize first-time creation against other writers.
                let _guard = self.lock().exclusive()?;
                DatabaseIdentity::ensure(&self.root)
            }
            Err(other) => Err(other),
        }
    }

    /// Capture the latest committed view and its pinned snapshot.
    pub fn snapshot_at(&self, sequence: Sequence) -> Result<ReadView> {
        self.snapshot()?.at(sequence)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(super) fn lock(&self) -> DirectoryLock {
        DirectoryLock::at(&self.root)
    }

    pub fn snapshot(&self) -> Result<ReadView> {
        let _guard = self.lock().shared()?;
        let state = replay::load(&self.layout, &self.journal)?;
        Ok(ReadView::new(state))
    }

    pub fn commit(&self, batch: &Batch) -> Result<CommitReceipt> {
        self.commit_observed(batch, |_| Ok(()))
    }

    pub fn commit_observed(
        &self,
        batch: &Batch,
        mut observer: impl FnMut(StopPoint) -> Result<()>,
    ) -> Result<CommitReceipt> {
        let _guard = self.lock().exclusive()?;
        let state = replay::load(&self.layout, &self.journal)?;
        let prepared = batch.prepare(&state.primary, state.archive.commits)?;
        let transaction = Transaction::new(&state.primary, prepared, state.archive.commits)?;
        self.journal.append(state.archive, &transaction, |boundary| observer(StopPoint::Wal(boundary)))
    }

    pub fn maintain(&self, action: Maintenance) -> Result<Manifest> {
        self.maintain_observed(action, |_| Ok(()))
    }

    pub fn maintain_observed(
        &self,
        action: Maintenance,
        mut observer: impl FnMut(StopPoint) -> Result<()>,
    ) -> Result<Manifest> {
        let _guard = self.lock().exclusive()?;
        let state = replay::load(&self.layout, &self.journal)?;
        self.layout.publish(
            &state.manifest,
            &state.primary,
            &state.index,
            state.archive.commits,
            action == Maintenance::Compact,
            |boundary| observer(StopPoint::Segment(boundary)),
        )
    }

    pub fn trim_tail(&self) -> Result<u64> {
        let _guard = self.lock().exclusive()?;
        let state = replay::load(&self.layout, &self.journal)?;
        self.journal.trim(state.archive)
    }

    pub fn files(&self) -> Result<Vec<PhysicalFile>> {
        let _guard = self.lock().shared()?;
        let manifest = self.layout.read_manifest()?;
        self.layout.physical_files(&manifest)
    }

    pub fn collect(&self) -> Result<Vec<PhysicalFile>> {
        let _guard = self.lock().exclusive()?;
        let state = replay::load(&self.layout, &self.journal)?;
        self.layout.collect(&state.manifest)
    }

    pub fn receipt(&self, sequence: crate::Sequence) -> Result<Option<(Transaction, CommitReceipt)>> {
        let _guard = self.lock().shared()?;
        self.journal.receipt(sequence)
    }

    pub fn archived(
        &self,
        visit: impl FnMut(Transaction, CommitReceipt) -> Result<()>,
    ) -> Result<Archive> {
        let _guard = self.lock().shared()?;
        self.journal.replay(visit)
    }
}

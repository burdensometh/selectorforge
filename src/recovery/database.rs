use super::locks::DirectoryLock;
use super::{ReadView, replay};
use crate::journal::{Archive, Boundary, CommitReceipt, Journal, Transaction};
use crate::posting::Index;
use crate::primary::Batch;
use crate::segment::{Layout, Manifest, PhysicalFile, PublishBoundary};
use crate::{Error, Result};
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
        Ok(database)
    }

    pub fn open(root: impl AsRef<Path>) -> Self {
        Self::at(root.as_ref())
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
        // Publishing rows/postings while the derived index is unavailable would
        // write posting segments that claim coverage they do not hold, pushing
        // the posting watermark past queryable data. Require a rebuild first.
        if !state.index.is_available() {
            return Err(Error::Unavailable(
                "attribute index is unavailable; run rebuild before flush or compact".into(),
            ));
        }
        self.layout.publish(
            &state.manifest,
            &state.primary,
            &state.index,
            state.archive.commits,
            action == Maintenance::Compact,
            |boundary| observer(StopPoint::Segment(boundary)),
        )
    }

    /// Rebuild the derived posting index in place from the primary row
    /// history, materializing the whole row history and a freshly derived
    /// posting history as one new generation. The publication is atomic: if
    /// the process exits before the manifest is published, reopening keeps the
    /// previous (possibly unavailable) index and the rebuild can be retried;
    /// if it exits after, the new complete index is used. Because the manifest
    /// names the new pair only when both files are installed and synced, the
    /// posting watermark never advances past what can actually be queried.
    pub fn rebuild_index(&self) -> Result<Manifest> {
        self.rebuild_observed(|_| Ok(()))
    }

    pub fn rebuild_observed(
        &self,
        mut observer: impl FnMut(StopPoint) -> Result<()>,
    ) -> Result<Manifest> {
        let _guard = self.lock().exclusive()?;
        let state = replay::load(&self.layout, &self.journal)?;
        let target = state.archive.commits;
        // Derive postings for the entire retained history directly from the
        // primary row versions, which are authoritative and independently
        // checksummed. This does not consult the damaged posting files at all.
        let events = crate::posting::from_history(&state.primary, target);
        let index = Index::from_events(events)?;
        self.layout.publish(
            &state.manifest,
            &state.primary,
            &index,
            target,
            true,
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

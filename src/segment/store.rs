use super::file::{RunReader, RunWriter};
use super::{Coverage, Manifest, Pair, RunInfo, Side};
use crate::journal::{frame, records};
use crate::posting::{Event, Index, from_history};
use crate::primary::{Key, Primary};
use crate::{Error, Result, Sequence};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};

const MANIFEST_NAME: &str = "MANIFEST";
const MANIFEST_TEMP: &str = "MANIFEST.next";
const MANIFEST_RECORD: u8 = 20;
const MAX_MANIFEST: u32 = 512 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishBoundary {
    RowsInstalled,
    PostingsInstalled,
    ManifestStaged,
    ManifestPublished,
}

#[derive(Clone, Debug)]
pub struct PhysicalFile {
    pub name: String,
    pub bytes: u64,
    pub generation: u64,
    pub side: Side,
    pub live: bool,
    pub staging: bool,
}

#[derive(Clone, Debug)]
pub struct Loaded {
    pub manifest: Manifest,
    pub primary: Primary,
    pub index: Index,
}

#[derive(Clone, Debug)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    pub fn at(root: &Path) -> Self {
        Self { root: root.to_owned() }
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.root.join(MANIFEST_NAME)
    }

    pub(crate) fn initialize(&self) -> Result<()> {
        self.store_manifest(&Manifest::default(), &mut |_| Ok(()))
    }

    pub fn read_manifest(&self) -> Result<Manifest> {
        let path = self.manifest_path();
        let file = File::open(&path).map_err(|error| Error::io("open manifest", &path, error))?;
        let size = file.metadata().map_err(|error| Error::io("stat manifest", &path, error))?.len();
        let mut file = BufReader::new(file);
        match frame::read(&mut file, &path, size, MAX_MANIFEST)? {
            frame::ReadFrame::Complete(record)
                if record.kind == MANIFEST_RECORD && record.end == size =>
            {
                Manifest::decode(&record.payload)
            }
            _ => Err(frame::corrupt(&path, 0, "invalid manifest frame")),
        }
    }

    pub fn load(&self) -> Result<Loaded> {
        let manifest = self.read_manifest()?;
        let mut primary = Primary::default();
        let mut index = Index::default();
        for pair in manifest.runs() {
            self.read_rows(*pair, &mut primary)?;
            let events = self.read_postings(*pair)?;
            index.add_segment(pair.generation, events)?;
        }
        Ok(Loaded { manifest, primary, index })
    }

    fn read_rows(&self, pair: Pair, primary: &mut Primary) -> Result<()> {
        let path = self.path(pair.generation, Side::Rows);
        let mut reader = RunReader::open(&path, Side::Rows, pair.generation, pair.rows)?;
        let mut last: Option<(Key, Sequence)> = None;
        while let Some(record) = reader.next()? {
            let (key, version) = records::read_version(&record.payload)?;
            let order = (&key, version.seq);
            reader.check_sequence(&record, version.seq)?;
            if last.as_ref().is_some_and(|(previous, seq)| (previous, *seq) >= order) {
                return Err(frame::corrupt(&path, record.start, "row segment is not strictly ordered"));
            }
            last = Some((key.clone(), version.seq));
            primary.insert(key, version)?;
        }
        Ok(())
    }

    fn read_postings(&self, pair: Pair) -> Result<Vec<Event>> {
        let path = self.path(pair.generation, Side::Postings);
        let mut reader = RunReader::open(&path, Side::Postings, pair.generation, pair.postings)?;
        let mut events = Vec::new();
        while let Some(record) = reader.next()? {
            let event = records::read_event_bytes(&record.payload)?;
            reader.check_sequence(&record, event.seq)?;
            events.push(event);
        }
        Ok(events)
    }

    pub(crate) fn publish(
        &self,
        manifest: &Manifest,
        primary: &Primary,
        index: &Index,
        target: Sequence,
        compact: bool,
        mut phase: impl FnMut(PublishBoundary) -> Result<()>,
    ) -> Result<Manifest> {
        let (row_after, posting_after) = if compact {
            (0, 0)
        } else {
            (manifest.through(Side::Rows), manifest.through(Side::Postings))
        };
        if target == 0 || (!compact && row_after == target && posting_after == target) {
            return Ok(manifest.clone());
        }
        if target <= row_after || target <= posting_after {
            return Err(Error::Conflict("publication target must advance both segment streams".into()));
        }
        let generation = manifest.next_generation()?;
        let row_coverage = Coverage::checked(row_after, target)?;
        let posting_coverage = Coverage::checked(posting_after, target)?;

        let rows = self.write_rows(generation, row_coverage, primary)?;
        phase(PublishBoundary::RowsInstalled)?;
        let postings = self.write_postings(generation, posting_coverage, index)?;
        phase(PublishBoundary::PostingsInstalled)?;
        let pair = Pair { generation, rows, postings };
        let next = if compact {
            manifest.replaced(pair)?
        } else {
            manifest.extended(pair)?
        };
        self.store_manifest(&next, &mut phase)?;
        Ok(next)
    }

    /// Rewrites both sorted streams so that they hold only the history needed by
    /// a reader whose oldest visible sequence is `target`. Versions at or below
    /// `target` collapse to the single version in effect at that point (so
    /// still-valid pre-boundary attributes and tombstones survive as a baseline),
    /// while every later version is preserved. The posting stream is regenerated
    /// from the collapsed rows, so adds, removals, and re-insertions across the
    /// boundary keep their exact meaning. The boundary is recorded in the
    /// manifest so later opens and readers honour it.
    pub(crate) fn retain(
        &self,
        manifest: &Manifest,
        primary: &Primary,
        head: Sequence,
        target: Sequence,
    ) -> Result<Manifest> {
        if target > head {
            return Err(Error::Unavailable(format!(
                "retention boundary {target} is above head {head}"
            )));
        }
        if target < manifest.retained() {
            return Err(Error::Conflict(format!(
                "retention boundary {target} is below the existing boundary {}",
                manifest.retained()
            )));
        }
        if target == manifest.retained() {
            return Ok(manifest.clone());
        }
        if head == 0 {
            if target != 0 {
                return Err(Error::Unavailable("cannot retain history above an empty archive".into()));
            }
            return Ok(manifest.clone());
        }

        let retained = primary.retain(target);
        let events = from_history(&retained, head);
        let mut index = Index::default();
        index.add_replay(events)?;

        let generation = manifest.next_generation()?;
        let coverage = Coverage::checked(0, head)?;
        let rows = self.write_rows(generation, coverage, &retained)?;
        let postings = self.write_postings(generation, coverage, &index)?;
        let pair = Pair { generation, rows, postings };
        let next = Manifest::retained_pair(pair, target)?;
        self.store_manifest(&next, &mut |_| Ok(()))?;
        Ok(next)
    }

    fn write_rows(&self, generation: u64, coverage: Coverage, primary: &Primary) -> Result<RunInfo> {
        let staging = self.stage_path(generation, Side::Rows);
        remove_stage(&staging)?;
        let mut writer = RunWriter::create(&staging, Side::Rows, generation, coverage)?;
        for (key, version) in primary.window(coverage.after, coverage.through) {
            writer.append(version.seq, &records::version(key, version)?)?;
        }
        self.finish_run(writer, &staging, generation, Side::Rows)
    }

    fn write_postings(&self, generation: u64, coverage: Coverage, index: &Index) -> Result<RunInfo> {
        let staging = self.stage_path(generation, Side::Postings);
        remove_stage(&staging)?;
        let mut writer = RunWriter::create(&staging, Side::Postings, generation, coverage)?;
        for event in index.window(coverage.after, coverage.through) {
            writer.append(event.seq, &records::event_bytes(event)?)?;
        }
        self.finish_run(writer, &staging, generation, Side::Postings)
    }

    fn finish_run(&self, writer: RunWriter, staging: &Path, generation: u64, side: Side) -> Result<RunInfo> {
        let metadata = writer.finish()?;
        let target = self.path(generation, side);
        fs::rename(staging, &target).map_err(|error| Error::io("install segment", &target, error))?;
        sync_directory(&self.root)?;
        Ok(metadata)
    }

    fn store_manifest(
        &self,
        manifest: &Manifest,
        phase: &mut impl FnMut(PublishBoundary) -> Result<()>,
    ) -> Result<()> {
        let staged = self.root.join(MANIFEST_TEMP);
        remove_stage(&staged)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|error| Error::io("stage manifest", &staged, error))?;
        frame::write(&mut file, &staged, MANIFEST_RECORD, &manifest.encode()?)?;
        file.flush().and_then(|()| file.sync_all()).map_err(|error| Error::io("sync manifest", &staged, error))?;
        phase(PublishBoundary::ManifestStaged)?;
        let target = self.manifest_path();
        fs::rename(&staged, &target).map_err(|error| Error::io("publish manifest", &target, error))?;
        sync_directory(&self.root)?;
        phase(PublishBoundary::ManifestPublished)
    }

    fn path(&self, generation: u64, side: Side) -> PathBuf {
        self.root.join(run_name(generation, side))
    }

    fn stage_path(&self, generation: u64, side: Side) -> PathBuf {
        self.root.join(format!("{}.stage", run_name(generation, side)))
    }

    pub fn physical_files(&self, manifest: &Manifest) -> Result<Vec<PhysicalFile>> {
        let live: BTreeSet<_> = manifest.runs().iter().map(|pair| pair.generation).collect();
        let entries = fs::read_dir(&self.root).map_err(|error| Error::io("list segments", &self.root, error))?;
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| Error::io("read segment entry", &self.root, error))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some((generation, side, staging)) = parse_run_name(&name) else {
                continue;
            };
            let file_type = entry.file_type().map_err(|error| Error::io("stat segment entry", &entry.path(), error))?;
            if !file_type.is_file() {
                continue;
            }
            let bytes = entry.metadata().map_err(|error| Error::io("stat segment length", &entry.path(), error))?.len();
            files.push(PhysicalFile { name, bytes, generation, side, live: !staging && live.contains(&generation), staging });
        }
        files.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        Ok(files)
    }

    pub(crate) fn collect(&self, manifest: &Manifest) -> Result<Vec<PhysicalFile>> {
        let mut removed = Vec::new();
        for file in self.physical_files(manifest)? {
            if !file.live {
                remove_stage(&self.root.join(&file.name))?;
                removed.push(file);
            }
        }
        remove_stage(&self.root.join(MANIFEST_TEMP))?;
        sync_directory(&self.root)?;
        Ok(removed)
    }
}

fn run_name(generation: u64, side: Side) -> String {
    format!("seg-{generation:020}-{}.sst", side.label())
}

fn parse_run_name(name: &str) -> Option<(u64, Side, bool)> {
    let (base, staging) = name.strip_suffix(".stage").map_or((name, false), |base| (base, true));
    let (seq, suffix) = base.strip_prefix("seg-")?.split_once('-')?;
    let side = match suffix {
        "rows.sst" => Side::Rows,
        "postings.sst" => Side::Postings,
        _ => return None,
    };
    let generation = seq.parse::<u64>().ok()?;
    if generation == 0 || run_name(generation, side) != base {
        return None;
    }
    Some((generation, side, staging))
}

pub(crate) fn sync_directory(root: &Path) -> Result<()> {
    File::open(root).and_then(|directory| directory.sync_all())
        .map_err(|error| Error::io("sync database directory", root, error))
}

fn remove_stage(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::io("remove unreferenced database file", path, error)),
    }
}

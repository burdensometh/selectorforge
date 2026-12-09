use super::{Database, ReadView};
use crate::journal::Archive;
use crate::segment::{Layout, PhysicalFile, Side};
use crate::{Result, Sequence};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ByteTally {
    pub files: u64,
    pub bytes: u64,
}

impl ByteTally {
    fn add(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes += bytes;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamInventory {
    pub side: Side,
    pub through: Sequence,
    pub stored_records: u64,
    pub replayed_records: u64,
    pub live: ByteTally,
    pub retired: ByteTally,
    pub staging: ByteTally,
}

impl StreamInventory {
    fn from_view(view: &ReadView, side: Side) -> Self {
        let manifest = view.manifest();
        let mut stream = Self {
            side,
            through: manifest.through(side),
            stored_records: 0,
            replayed_records: 0,
            live: ByteTally::default(),
            retired: ByteTally::default(),
            staging: ByteTally::default(),
        };
        for pair in manifest.runs() {
            stream.stored_records += pair.run(side).records;
        }
        let archive = view.archive();
        let total_records = match side {
            Side::Rows => archive.row_events,
            Side::Postings => archive.posting_events,
        };
        stream.replayed_records = total_records - stream.stored_records;
        stream
    }

    fn account(&mut self, file: &PhysicalFile) {
        if file.staging {
            self.staging.add(file.bytes);
        } else if file.live {
            self.live.add(file.bytes);
        } else {
            self.retired.add(file.bytes);
        }
    }
}

#[derive(Clone, Debug)]
pub struct Inventory {
    pub generation: u64,
    pub retained: Sequence,
    pub archive: Archive,
    pub rows: StreamInventory,
    pub index: StreamInventory,
    pub files: Vec<PhysicalFile>,
}

impl Database {
    pub fn inventory(&self) -> Result<Inventory> {
        let _guard = self.lock().shared()?;
        let view = ReadView::new(super::replay::load(&self.layout, &self.journal)?);
        let files = Layout::at(self.root()).physical_files(view.manifest())?;
        let mut rows = StreamInventory::from_view(&view, Side::Rows);
        let mut index = StreamInventory::from_view(&view, Side::Postings);
        for file in &files {
            match file.side {
                Side::Rows => rows.account(file),
                Side::Postings => index.account(file),
            }
        }
        Ok(Inventory {
            generation: view.manifest().generation(),
            retained: view.manifest().retained(),
            archive: view.archive(),
            rows,
            index,
            files,
        })
    }
}

use super::Transaction;
use super::binary::{Decoder, Encoder};
use super::frame::{self, Frame, ReadFrame};
use crate::{Error, Result, Sequence};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const BODY: u8 = 1;
const SEAL: u8 = 2;
const SEAL_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Boundary {
    PartialBody,
    BodySynced,
    PartialSeal,
    SealSynced,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tail {
    Clean,
    PartialFrame { offset: u64 },
    Unsealed { body_offset: u64, partial_seal: Option<u64> },
}

impl Tail {
    pub fn label(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::PartialFrame { .. } => "partial-frame",
            Self::Unsealed { partial_seal: None, .. } => "unsealed",
            Self::Unsealed { partial_seal: Some(_), .. } => "partial-seal",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Archive {
    pub size: u64,
    pub valid_bytes: u64,
    pub commits: Sequence,
    pub row_events: u64,
    pub posting_events: u64,
    pub tail: Tail,
}

impl Archive {
    fn empty(size: u64) -> Self {
        Self {
            size,
            valid_bytes: 0,
            commits: 0,
            row_events: 0,
            posting_events: 0,
            tail: Tail::Clean,
        }
    }

    pub fn tail_bytes(&self) -> u64 {
        self.size - self.valid_bytes
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommitReceipt {
    pub sequence: Sequence,
    pub body_start: u64,
    pub end: u64,
}

#[derive(Clone, Copy)]
struct Seal {
    seq: Sequence,
    body_start: u64,
    body_end: u64,
    body_crc: u32,
}

impl Seal {
    fn encode(self) -> Vec<u8> {
        let mut writer = Encoder::default();
        writer.u8(SEAL_VERSION);
        writer.u64(self.seq);
        writer.u64(self.body_start);
        writer.u64(self.body_end);
        writer.u32(self.body_crc);
        writer.finish()
    }

    fn parse(payload: &[u8]) -> Result<Self> {
        let mut reader = Decoder::new(payload);
        if reader.u8()? != SEAL_VERSION {
            return Err(Error::Corrupt("unsupported WAL seal version".into()));
        }
        let value = Self {
            seq: reader.u64()?,
            body_start: reader.u64()?,
            body_end: reader.u64()?,
            body_crc: reader.u32()?,
        };
        reader.finish()?;
        Ok(value)
    }

    fn binds(self, body: &Frame, next: Sequence) -> bool {
        self.seq == next
            && self.body_start == body.start
            && self.body_end == body.end
            && self.body_crc == body.checksum
    }
}

#[derive(Clone, Debug)]
pub struct Journal {
    path: PathBuf,
}

impl Journal {
    pub fn at(root: &Path) -> Self {
        Self { path: root.join("events.wal") }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn create(&self) -> Result<()> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
            .and_then(|file| file.sync_all())
            .map_err(|error| Error::io("create WAL", &self.path, error))
    }

    pub fn replay(
        &self,
        mut visit: impl FnMut(Transaction, CommitReceipt) -> Result<()>,
    ) -> Result<Archive> {
        let file = File::open(&self.path).map_err(|error| Error::io("open WAL", &self.path, error))?;
        let size = file.metadata().map_err(|error| Error::io("stat WAL", &self.path, error))?.len();
        let mut reader = BufReader::new(file);
        let mut archive = Archive::empty(size);
        let mut pending: Option<Frame> = None;

        loop {
            match frame::read(&mut reader, &self.path, size, frame::MAX_FRAME)? {
                ReadFrame::End => {
                    if let Some(body) = pending {
                        archive.tail = Tail::Unsealed { body_offset: body.start, partial_seal: None };
                    }
                    return Ok(archive);
                }
                ReadFrame::Partial { offset } => {
                    archive.tail = if let Some(body) = pending {
                        Tail::Unsealed { body_offset: body.start, partial_seal: Some(offset) }
                    } else {
                        Tail::PartialFrame { offset }
                    };
                    return Ok(archive);
                }
                ReadFrame::Complete(record) if record.kind == BODY => {
                    if pending.is_some() {
                        return Err(frame::corrupt(&self.path, record.start, "body after unsealed body"));
                    }
                    pending = Some(record);
                }
                ReadFrame::Complete(record) if record.kind == SEAL => {
                    let body = pending.take().ok_or_else(|| {
                        frame::corrupt(&self.path, record.start, "seal without matching body")
                    })?;
                    let seal = Seal::parse(&record.payload)?;
                    let seq = archive.commits.checked_add(1).ok_or_else(|| Error::Corrupt("WAL sequence overflow".into()))?;
                    if !seal.binds(&body, seq) {
                        return Err(frame::corrupt(&self.path, record.start, "seal does not bind next transaction"));
                    }
                    let transaction = Transaction::decode(&body.payload)?;
                    if transaction.sequence() != seq {
                        return Err(frame::corrupt(&self.path, body.start, "transaction sequence differs from seal"));
                    }
                    archive.row_events += transaction.rows.changes.len() as u64;
                    archive.posting_events += transaction.postings.len() as u64;
                    visit(transaction, CommitReceipt { sequence: seq, body_start: body.start, end: record.end })?;
                    archive.commits = seq;
                    archive.valid_bytes = record.end;
                }
                ReadFrame::Complete(record) => {
                    return Err(frame::corrupt(&self.path, record.start, "unknown WAL frame type"));
                }
            }
        }
    }

    pub fn receipt(&self, sequence: Sequence) -> Result<Option<(Transaction, CommitReceipt)>> {
        if sequence == 0 {
            return Ok(None);
        }
        let mut found = None;
        self.replay(|transaction, receipt| {
            if receipt.sequence == sequence {
                found = Some((transaction, receipt));
            }
            Ok(())
        })?;
        Ok(found)
    }

    pub(crate) fn trim(&self, state: Archive) -> Result<u64> {
        if state.tail == Tail::Clean {
            return Ok(0);
        }
        let file = self.open_edit(state.size)?;
        file.set_len(state.valid_bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| Error::io("trim WAL tail", &self.path, error))?;
        Ok(state.tail_bytes())
    }

    pub(crate) fn append(
        &self,
        archive: Archive,
        transaction: &Transaction,
        mut phase: impl FnMut(Boundary) -> Result<()>,
    ) -> Result<CommitReceipt> {
        let expected = archive.commits.checked_add(1).ok_or_else(|| Error::Limit("WAL sequence exhausted".into()))?;
        let seq = transaction.sequence();
        if expected != seq {
            return Err(Error::Conflict(format!("WAL requires {expected}, received {seq}")));
        }

        let payload = transaction.encode()?;
        let body = frame::encode(BODY, &payload)?;
        let start = archive.valid_bytes;
        let body_end = start + body.len() as u64;
        let binding = Seal {
            seq,
            body_start: start,
            body_end,
            body_crc: u32::from_le_bytes(body[12..16].try_into().expect("frame CRC")),
        };
        let seal = frame::encode(SEAL, &binding.encode())?;

        let mut file = self.open_edit(archive.size)?;
        if archive.tail != Tail::Clean {
            file.set_len(start).map_err(|error| Error::io("trim before append", &self.path, error))?;
        }
        file.seek(SeekFrom::Start(start)).map_err(|error| Error::io("seek append", &self.path, error))?;
        self.append_frame(&mut file, &body, Boundary::PartialBody, Boundary::BodySynced, &mut phase)?;
        self.append_frame(&mut file, &seal, Boundary::PartialSeal, Boundary::SealSynced, &mut phase)?;
        Ok(CommitReceipt { sequence: seq, body_start: start, end: body_end + seal.len() as u64 })
    }

    fn append_frame(
        &self,
        file: &mut File,
        bytes: &[u8],
        partial: Boundary,
        complete: Boundary,
        phase: &mut impl FnMut(Boundary) -> Result<()>,
    ) -> Result<()> {
        let split = bytes.len() / 2;
        file.write_all(&bytes[..split]).map_err(|error| Error::io("append WAL frame prefix", &self.path, error))?;
        phase(partial)?;
        file.write_all(&bytes[split..])
            .and_then(|()| file.sync_data())
            .map_err(|error| Error::io("sync WAL frame", &self.path, error))?;
        phase(complete)
    }

    fn open_edit(&self, expected_size: u64) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .map_err(|error| Error::io("open WAL for write", &self.path, error))?;
        let size = file.metadata().map_err(|error| Error::io("stat WAL before write", &self.path, error))?.len();
        if size != expected_size {
            return Err(Error::Conflict("WAL length changed since replay".into()));
        }
        Ok(file)
    }
}

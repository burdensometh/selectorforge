use super::{Coverage, RunInfo, Side};
use crate::journal::binary::{Crc32, Decoder, Encoder};
use crate::journal::frame::{self, Frame, ReadFrame};
use crate::{Error, Result, Sequence};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

const FORMAT: u8 = 1;
pub(crate) const MAX_PAYLOAD: u32 = 128 * 1024;
pub(crate) const HEADER: u8 = 10;
pub(crate) const DATA: u8 = 11;
pub(crate) const FOOTER: u8 = 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Descriptor {
    side: Side,
    generation: u64,
    coverage: Coverage,
}

impl Descriptor {
    fn encode(self) -> Vec<u8> {
        let mut encoder = Encoder::default();
        encoder.u8(FORMAT);
        encoder.u8(self.side.number());
        encoder.u64(self.generation);
        encoder.u64(self.coverage.after);
        encoder.u64(self.coverage.through);
        encoder.finish()
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut decoder = Decoder::new(bytes);
        if decoder.u8()? != FORMAT {
            return Err(Error::Corrupt("unsupported segment version".into()));
        }
        let side = Side::from_number(decoder.u8()?)?;
        let generation = decoder.u64()?;
        let after = decoder.u64()?;
        let through = decoder.u64()?;
        decoder.finish()?;
        Ok(Self { side, generation, coverage: Coverage::checked(after, through)? })
    }
}

struct Contents {
    count: u64,
    digest: Crc32,
}

impl Contents {
    fn new() -> Self {
        Self { count: 0, digest: Crc32::default() }
    }

    fn add(&mut self, bytes: &[u8]) {
        self.count += 1;
        self.digest.update(&(bytes.len() as u32).to_le_bytes());
        self.digest.update(bytes);
    }

    fn footer(&self) -> Vec<u8> {
        let mut encoder = Encoder::default();
        encoder.u64(self.count);
        encoder.u32(self.digest.finish());
        encoder.finish()
    }

    fn verify(&self, payload: &[u8], path: &Path) -> Result<()> {
        let mut decoder = Decoder::new(payload);
        let count = decoder.u64()?;
        let digest = decoder.u32()?;
        decoder.finish()?;
        if count != self.count || digest != self.digest.finish() {
            return Err(Error::Corrupt(format!("{}: segment footer differs from records", path.display())));
        }
        Ok(())
    }
}

pub(crate) struct RunWriter {
    path: PathBuf,
    descriptor: Descriptor,
    file: BufWriter<File>,
    contents: Contents,
}

impl RunWriter {
    pub(crate) fn create(path: &Path, side: Side, generation: u64, coverage: Coverage) -> Result<Self> {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .map_err(|error| Error::io("create segment", path, error))?;
        let descriptor = Descriptor { side, generation, coverage };
        let mut file = BufWriter::new(file);
        frame::write(&mut file, path, HEADER, &descriptor.encode())?;
        Ok(Self { path: path.to_owned(), descriptor, file, contents: Contents::new() })
    }

    pub(crate) fn append(&mut self, seq: Sequence, payload: &[u8]) -> Result<()> {
        if !self.descriptor.coverage.contains(seq) {
            return Err(Error::Corrupt(format!("segment record {seq} outside coverage")));
        }
        if payload.len() > MAX_PAYLOAD as usize {
            return Err(Error::Limit("segment record exceeds payload limit".into()));
        }
        frame::write(&mut self.file, &self.path, DATA, payload)?;
        self.contents.add(payload);
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<RunInfo> {
        frame::write(&mut self.file, &self.path, FOOTER, &self.contents.footer())?;
        self.file.flush().map_err(|error| Error::io("flush segment", &self.path, error))?;
        self.file.get_ref().sync_all().map_err(|error| Error::io("sync segment", &self.path, error))?;
        let bytes = self.file.get_ref().metadata().map_err(|error| Error::io("stat segment", &self.path, error))?.len();
        Ok(RunInfo {
            coverage: self.descriptor.coverage,
            records: self.contents.count,
            digest: self.contents.digest.finish(),
            bytes,
        })
    }
}

pub(crate) struct RunReader {
    path: PathBuf,
    descriptor: Descriptor,
    file: BufReader<File>,
    metadata: RunInfo,
    contents: Contents,
    finished: bool,
}

impl RunReader {
    pub(crate) fn open(path: &Path, side: Side, generation: u64, metadata: RunInfo) -> Result<Self> {
        let file = File::open(path).map_err(|error| Error::io("open segment", path, error))?;
        let actual_size = file.metadata().map_err(|error| Error::io("stat segment", path, error))?.len();
        if actual_size != metadata.bytes {
            return Err(Error::Corrupt(format!(
                "{}: expected {} bytes, found {actual_size}",
                path.display(), metadata.bytes
            )));
        }
        let mut file = BufReader::new(file);
        let header = match frame::read(&mut file, path, actual_size, MAX_PAYLOAD)? {
            ReadFrame::Complete(record) if record.kind == HEADER => record,
            _ => return Err(frame::corrupt(path, 0, "missing segment header")),
        };
        let descriptor = Descriptor::decode(&header.payload)?;
        if descriptor != (Descriptor { side, generation, coverage: metadata.coverage }) {
            return Err(frame::corrupt(path, 0, "segment header differs from manifest"));
        }
        Ok(Self { path: path.to_owned(), descriptor, file, metadata, contents: Contents::new(), finished: false })
    }

    pub(crate) fn next(&mut self) -> Result<Option<Frame>> {
        if self.finished {
            return Ok(None);
        }
        let next = frame::read(&mut self.file, &self.path, self.metadata.bytes, MAX_PAYLOAD)?;
        match next {
            ReadFrame::Complete(record) if record.kind == DATA => {
                if self.contents.count >= self.metadata.records {
                    return Err(frame::corrupt(&self.path, record.start, "too many segment records"));
                }
                self.contents.add(&record.payload);
                Ok(Some(record))
            }
            ReadFrame::Complete(record) if record.kind == FOOTER => {
                self.contents.verify(&record.payload, &self.path)?;
                if self.contents.digest.finish() != self.metadata.digest || self.contents.count != self.metadata.records {
                    return Err(frame::corrupt(&self.path, record.start, "footer differs from manifest"));
                }
                if self.file.stream_position().map_err(|error| Error::io("position segment", &self.path, error))? != self.metadata.bytes {
                    return Err(frame::corrupt(&self.path, record.end, "segment data after footer"));
                }
                self.finished = true;
                Ok(None)
            }
            ReadFrame::Complete(record) => Err(frame::corrupt(&self.path, record.start, "unexpected segment frame")),
            ReadFrame::Partial { offset } => Err(frame::corrupt(&self.path, offset, "partial segment frame")),
            ReadFrame::End => Err(frame::corrupt(&self.path, self.metadata.bytes, "missing segment footer")),
        }
    }

    pub(crate) fn check_sequence(&self, record: &Frame, seq: Sequence) -> Result<()> {
        if !self.descriptor.coverage.contains(seq) {
            return Err(frame::corrupt(&self.path, record.start, "segment sequence outside coverage"));
        }
        Ok(())
    }
}

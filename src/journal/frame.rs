use super::binary::Crc32;
use crate::{Error, Result};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(crate) const HEADER_SIZE: u64 = 16;
pub(crate) const MAGIC: [u8; 4] = *b"SFR1";
pub(crate) const MAX_FRAME: u32 = 32 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Frame {
    pub(crate) kind: u8,
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) checksum: u32,
    pub(crate) payload: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum ReadFrame {
    Complete(Frame),
    End,
    Partial { offset: u64 },
}

fn header(kind: u8, payload: &[u8]) -> Result<[u8; HEADER_SIZE as usize]> {
    let size = u32::try_from(payload.len()).map_err(|_| Error::Limit("frame size overflow".into()))?;
    if size > MAX_FRAME {
        return Err(Error::Limit(format!("frame size exceeds {MAX_FRAME} bytes")));
    }
    let mut header = [0; HEADER_SIZE as usize];
    header[..4].copy_from_slice(&MAGIC);
    header[4] = kind;
    header[8..12].copy_from_slice(&size.to_le_bytes());
    let mut checksum = Crc32::default();
    checksum.update(&header[..12]);
    checksum.update(payload);
    header[12..].copy_from_slice(&checksum.finish().to_le_bytes());
    Ok(header)
}

pub(crate) fn encode(kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
    let header = header(kind, payload)?;
    let mut bytes = Vec::with_capacity(header.len() + payload.len());
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(payload);
    Ok(bytes)
}

pub(crate) fn write(
    writer: &mut impl Write,
    path: &Path,
    kind: u8,
    payload: &[u8],
) -> Result<()> {
    let header = header(kind, payload)?;
    writer
        .write_all(&header)
        .and_then(|()| writer.write_all(payload))
        .map_err(|error| Error::io("write frame", path, error))
}

pub(crate) fn read(
    reader: &mut (impl Read + Seek),
    path: &Path,
    size: u64,
    max_payload: u32,
) -> Result<ReadFrame> {
    let start = reader.stream_position().map_err(|error| Error::io("seek", path, error))?;
    let available = size.checked_sub(start).ok_or_else(|| Error::Corrupt("read beyond frame file".into()))?;
    if available == 0 {
        return Ok(ReadFrame::End);
    }
    if available < HEADER_SIZE {
        let mut prefix = [0; HEADER_SIZE as usize];
        let prefix = &mut prefix[..available as usize];
        reader.read_exact(prefix).map_err(|error| Error::io("read partial header", path, error))?;
        validate_prefix(prefix, path, start)?;
        return Ok(ReadFrame::Partial { offset: start });
    }
    let mut header = [0; HEADER_SIZE as usize];
    reader.read_exact(&mut header).map_err(|error| Error::io("read frame header", path, error))?;
    validate_prefix(&header, path, start)?;
    let length = u32::from_le_bytes(header[8..12].try_into().expect("length word"));
    if length > max_payload.min(MAX_FRAME) {
        return Err(corrupt(path, start, "frame length exceeds configured limit"));
    }
    let length_with_header = HEADER_SIZE + u64::from(length);
    if available < length_with_header {
        reader.seek(SeekFrom::Start(start)).map_err(|error| Error::io("seek partial frame", path, error))?;
        return Ok(ReadFrame::Partial { offset: start });
    }
    let mut payload = vec![0; length as usize];
    reader.read_exact(&mut payload).map_err(|error| Error::io("read frame body", path, error))?;
    let checksum = u32::from_le_bytes(header[12..].try_into().expect("checksum word"));
    let mut verify = Crc32::default();
    verify.update(&header[..12]);
    verify.update(&payload);
    if verify.finish() != checksum {
        return Err(corrupt(path, start, "frame checksum mismatch"));
    }
    Ok(ReadFrame::Complete(Frame {
        kind: header[4],
        start,
        end: start + length_with_header,
        checksum,
        payload,
    }))
}

fn validate_prefix(bytes: &[u8], path: &Path, offset: u64) -> Result<()> {
    let magic_prefix = bytes.len().min(MAGIC.len());
    if bytes[..magic_prefix] != MAGIC[..magic_prefix] {
        return Err(corrupt(path, offset, "invalid frame signature"));
    }
    if bytes.len() > 5 {
        let padding_end = bytes.len().min(8);
        if bytes[5..padding_end].iter().any(|&byte| byte != 0) {
            return Err(corrupt(path, offset, "invalid frame padding"));
        }
    }
    Ok(())
}

pub(crate) fn corrupt(path: &Path, offset: u64, message: &str) -> Error {
    Error::Corrupt(format!("{} byte {offset}: {message}", path.display()))
}

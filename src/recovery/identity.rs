//! Stable database identity and the keyed authenticator used to seal read
//! continuations.
//!
//! Every initialized database directory carries an `IDENTITY` file holding a
//! random identifier and a secret sealing key. Continuations embed the
//! identifier and are authenticated with the key, so a credential minted by
//! one database is rejected by any other database even when both happen to
//! hold the same sequence numbers and row keys.

use crate::journal::binary::{Decoder, Encoder};
use crate::journal::frame::{self, ReadFrame};
use crate::{Error, Result};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const IDENTITY_FILE: &str = "IDENTITY";
const IDENTITY_TEMP: &str = "IDENTITY.next";
const IDENTITY_FORMAT: u8 = 1;
const IDENTITY_RECORD: u8 = 21;
const IDENTITY_PAYLOAD_MAX: u32 = 128;
const IDENTITY_BYTES: usize = 16;

/// The stable identity and sealing key of one database directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DatabaseIdentity {
    id: [u8; IDENTITY_BYTES],
    key: [u8; IDENTITY_BYTES],
}

impl DatabaseIdentity {
    /// The public identifier embedded in every continuation.
    pub fn id(&self) -> [u8; IDENTITY_BYTES] {
        self.id
    }

    /// Load the identity of an already initialized database.
    pub fn load(root: &Path) -> Result<Self> {
        read_identity(root)
    }

    /// Create the identity if it does not yet exist and return the stored one.
    pub(crate) fn ensure(root: &Path) -> Result<Self> {
        match read_identity(root) {
            Ok(identity) => Ok(identity),
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                match write_identity(root) {
                    Ok(identity) => Ok(identity),
                    // Another process won the creation race; read its result.
                    Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::AlreadyExists => {
                        read_identity(root)
                    }
                    Err(other) => Err(other),
                }
            }
            Err(other) => Err(other),
        }
    }

    pub(crate) fn authenticate(&self, message: &[u8]) -> [u8; 8] {
        let mut sip = Sip::new(&self.key);
        sip.hash(b"selectorforge-continuation");
        sip.hash(message);
        sip.finish().to_le_bytes()
    }
}

fn read_identity(root: &Path) -> Result<DatabaseIdentity> {
    let path = root.join(IDENTITY_FILE);
    let file = File::open(&path).map_err(|error| Error::io("open database identity", &path, error))?;
    let size = file
        .metadata()
        .map_err(|error| Error::io("stat database identity", &path, error))?
        .len();
    let mut reader = BufReader::new(file);
    match frame::read(&mut reader, &path, size, IDENTITY_PAYLOAD_MAX)? {
        ReadFrame::Complete(record) if record.kind == IDENTITY_RECORD && record.end == size => {
            decode_identity(&record.payload, &path)
        }
        _ => Err(frame::corrupt(&path, 0, "invalid database identity frame")),
    }
}

fn write_identity(root: &Path) -> Result<DatabaseIdentity> {
    let identity = DatabaseIdentity::generate();
    let staged = root.join(IDENTITY_TEMP);
    remove_if_present(&staged)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|error| Error::io("create database identity", &staged, error))?;
    frame::write(&mut file, &staged, IDENTITY_RECORD, &identity.encode())?;
    file.flush()
        .and_then(|()| file.sync_all())
        .map_err(|error| Error::io("sync database identity", &staged, error))?;
    let target = root.join(IDENTITY_FILE);
    std::fs::rename(&staged, &target).map_err(|error| Error::io("publish database identity", &target, error))?;
    File::open(root)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| Error::io("sync database directory", root, error))?;
    Ok(identity)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::io("remove stale database identity", path, error)),
    }
}

impl DatabaseIdentity {
    fn generate() -> Self {
        let mut bytes = [0u8; IDENTITY_BYTES * 2];
        if fill_random(&mut bytes).is_err() {
            fallback_bytes(&mut bytes);
        }
        let mut id = [0u8; IDENTITY_BYTES];
        let mut key = [0u8; IDENTITY_BYTES];
        id.copy_from_slice(&bytes[..IDENTITY_BYTES]);
        key.copy_from_slice(&bytes[IDENTITY_BYTES..]);
        Self { id, key }
    }

    fn encode(self) -> Vec<u8> {
        let mut encoder = Encoder::default();
        encoder.u8(IDENTITY_FORMAT);
        encoder.bytes(&self.id);
        encoder.bytes(&self.key);
        encoder.finish()
    }
}

fn decode_identity(payload: &[u8], path: &Path) -> Result<DatabaseIdentity> {
    let mut decoder = Decoder::new(payload);
    if decoder.u8()? != IDENTITY_FORMAT {
        return Err(Error::Corrupt(format!("{}: unsupported identity version", path.display())));
    }
    let mut id = [0u8; IDENTITY_BYTES];
    id.copy_from_slice(decoder.take(IDENTITY_BYTES)?);
    let mut key = [0u8; IDENTITY_BYTES];
    key.copy_from_slice(decoder.take(IDENTITY_BYTES)?);
    decoder.finish()?;
    Ok(DatabaseIdentity { id, key })
}

fn fill_random(bytes: &mut [u8]) -> std::io::Result<()> {
    let mut source = File::open("/dev/urandom")?;
    source.read_exact(bytes)
}

fn fallback_bytes(bytes: &mut [u8]) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos ^ ((std::process::id() as u64) << 32) | 1;
    for chunk in bytes.chunks_mut(8) {
        state = state.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        value ^= value >> 31;
        let raw = value.to_le_bytes();
        chunk.copy_from_slice(&raw[..chunk.len()]);
    }
}

/// SipHash-2-4 with a 128-bit key, used as a keyed authenticator.
struct Sip {
    v0: u64,
    v1: u64,
    v2: u64,
    v3: u64,
}

impl Sip {
    fn new(key: &[u8; IDENTITY_BYTES]) -> Self {
        let k0 = u64::from_le_bytes(key[..8].try_into().expect("key half"));
        let k1 = u64::from_le_bytes(key[8..].try_into().expect("key half"));
        Self {
            v0: 0x736f6d6570736575 ^ k0,
            v1: 0x646f72616e646f6d ^ k1,
            v2: 0x6c7967656e657261 ^ k0,
            v3: 0x7465646279746573 ^ k1,
        }
    }

    fn round(&mut self) {
        self.v0 = self.v0.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(13);
        self.v1 ^= self.v0;
        self.v0 = self.v0.rotate_left(32);
        self.v2 = self.v2.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(16);
        self.v3 ^= self.v2;
        self.v0 = self.v0.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(21);
        self.v3 ^= self.v0;
        self.v2 = self.v2.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(17);
        self.v1 ^= self.v2;
        self.v2 = self.v2.rotate_left(32);
    }

    fn compress(&mut self, block: u64) {
        self.v3 ^= block;
        self.round();
        self.round();
        self.v0 ^= block;
    }

    fn hash(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in chunks.by_ref() {
            let block = u64::from_le_bytes(chunk.try_into().expect("eight bytes"));
            self.compress(block);
        }
        let tail = chunks.remainder();
        let mut block = (bytes.len() as u64) << 56;
        for (index, byte) in tail.iter().enumerate() {
            block |= (*byte as u64) << (index * 8);
        }
        self.compress(block);
    }

    fn finish(mut self) -> u64 {
        self.v2 ^= 0xff;
        self.round();
        self.round();
        self.round();
        self.round();
        self.v0 ^ self.v1 ^ self.v2 ^ self.v3
    }
}

/// Constant-time comparison of two equally sized tags.
pub(crate) fn tags_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from_digit((byte >> 4) as u32, 16).expect("high nibble"));
        output.push(char::from_digit((byte & 0xf) as u32, 16).expect("low nibble"));
    }
    output
}

pub(crate) fn unhex(text: &str, label: &str) -> Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return Err(Error::Input(format!("invalid {label} encoding")));
    }
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = hex_digit(pair[0]).ok_or_else(|| Error::Input(format!("invalid {label} encoding")))?;
        let low = hex_digit(pair[1]).ok_or_else(|| Error::Input(format!("invalid {label} encoding")))?;
        output.push(high << 4 | low);
    }
    Ok(output)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

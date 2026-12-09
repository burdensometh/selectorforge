use crate::{Error, Result};

#[derive(Debug, Default)]
pub(crate) struct Encoder {
    bytes: Vec<u8>,
}

impl Encoder {
    pub(crate) fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    pub(crate) fn u32(&mut self, value: u32) {
        self.bytes.extend(value.to_le_bytes());
    }

    pub(crate) fn u64(&mut self, value: u64) {
        self.bytes.extend(value.to_le_bytes());
    }

    pub(crate) fn bytes(&mut self, value: &[u8]) {
        self.bytes.extend_from_slice(value);
    }

    pub(crate) fn sized(&mut self, size: usize) -> Result<()> {
        self.u32(u32::try_from(size).map_err(|_| Error::Limit("record too long".into()))?);
        Ok(())
    }

    pub(crate) fn string(&mut self, value: &str) -> Result<()> {
        self.sized(value.len())?;
        self.bytes.extend(value.as_bytes());
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.bytes.len()
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

pub(crate) struct Decoder<'a> {
    source: &'a [u8],
    cursor: usize,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(source: &'a [u8]) -> Self {
        Self { source, cursor: 0 }
    }

    pub(crate) fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        let stop = self.cursor.checked_add(size).ok_or_else(|| Error::Corrupt("record offset overflow".into()))?;
        let part = self
            .source
            .get(self.cursor..stop)
            .ok_or_else(|| Error::Corrupt(format!("record truncated at byte {}", self.cursor)))?;
        self.cursor = stop;
        Ok(part)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?
            .try_into()
            .map_err(|_| Error::Corrupt("invalid fixed-width field".into()))
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        Ok(self.fixed::<1>()?[0])
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.fixed()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.fixed()?))
    }

    pub(crate) fn sized(&mut self, max: usize) -> Result<usize> {
        let size = self.u32()? as usize;
        if size > max {
            return Err(Error::Corrupt(format!("field of {size} exceeds limit {max}")));
        }
        Ok(size)
    }

    pub(crate) fn string(&mut self, max: usize) -> Result<String> {
        let size = self.sized(max)?;
        let bytes = self.take(size)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| Error::Corrupt("invalid UTF-8".into()))
    }

    pub(crate) fn finish(self) -> Result<()> {
        if self.cursor != self.source.len() {
            return Err(Error::Corrupt(format!(
                "{} trailing bytes in record",
                self.source.len() - self.cursor
            )));
        }
        Ok(())
    }
}

const POLYNOMIAL: u32 = 0xedb88320;

const fn table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = (value & 1).wrapping_neg();
            value = (value >> 1) ^ (POLYNOMIAL & mask);
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = table();

#[derive(Clone, Copy, Debug)]
pub(crate) struct Crc32(u32);

impl Default for Crc32 {
    fn default() -> Self {
        Self(u32::MAX)
    }
}

impl Crc32 {
    pub(crate) fn update(&mut self, data: &[u8]) {
        for byte in data {
            self.0 = (self.0 >> 8) ^ CRC32_TABLE[((self.0 as u8) ^ byte) as usize];
        }
    }

    pub(crate) fn finish(self) -> u32 {
        !self.0
    }
}


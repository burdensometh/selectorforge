use std::io::{self, Write};

pub enum Json {
    Null,
    Bool(bool),
    Number(u64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(&'static str, Json)>),
}

impl Json {
    pub fn object(entries: impl IntoIterator<Item = (&'static str, Json)>) -> Self {
        Self::Object(entries.into_iter().collect())
    }

    pub fn array(elements: impl IntoIterator<Item = Json>) -> Self {
        Self::Array(elements.into_iter().collect())
    }

    pub fn write_line(&self, out: &mut impl Write) -> io::Result<()> {
        self.write(out)?;
        out.write_all(b"\n")?;
        out.flush()
    }

    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Null => out.write_all(b"null"),
            Self::Bool(true) => out.write_all(b"true"),
            Self::Bool(false) => out.write_all(b"false"),
            Self::Number(value) => write!(out, "{value}"),
            Self::String(value) => write_string(out, value),
            Self::Array(elements) => {
                out.write_all(b"[")?;
                for (index, element) in elements.iter().enumerate() {
                    comma(out, index)?;
                    element.write(out)?;
                }
                out.write_all(b"]")
            }
            Self::Object(entries) => {
                out.write_all(b"{")?;
                for (index, (key, value)) in entries.iter().enumerate() {
                    comma(out, index)?;
                    write_string(out, key)?;
                    out.write_all(b":")?;
                    value.write(out)?;
                }
                out.write_all(b"}")
            }
        }
    }
}

fn comma(out: &mut impl Write, index: usize) -> io::Result<()> {
    if index > 0 {
        out.write_all(b",")?;
    }
    Ok(())
}

fn write_string(out: &mut impl Write, value: &str) -> io::Result<()> {
    out.write_all(b"\"")?;
    let mut copied = 0;
    for (index, character) in value.char_indices() {
        let escape: &[u8] = match character {
            '"' => b"\\\"",
            '\\' => b"\\\\",
            '\n' => b"\\n",
            '\r' => b"\\r",
            '\t' => b"\\t",
            '\u{0008}' => b"\\b",
            '\u{000c}' => b"\\f",
            '\u{0000}'..='\u{001f}' => {
                out.write_all(&value.as_bytes()[copied..index])?;
                write!(out, "\\u{:04x}", character as u32)?;
                copied = index + character.len_utf8();
                continue;
            }
            _ => continue,
        };
        out.write_all(&value.as_bytes()[copied..index])?;
        out.write_all(escape)?;
        copied = index + character.len_utf8();
    }
    out.write_all(&value.as_bytes()[copied..])?;
    out.write_all(b"\"")
}

impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<u64> for Json {
    fn from(value: u64) -> Self {
        Self::Number(value)
    }
}

impl From<usize> for Json {
    fn from(value: usize) -> Self {
        Self::Number(value as u64)
    }
}

impl From<u32> for Json {
    fn from(value: u32) -> Self {
        Self::Number(u64::from(value))
    }
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

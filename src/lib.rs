#![forbid(unsafe_code)]

pub mod journal;
pub mod posting;
pub mod primary;
pub mod recovery;
pub mod segment;
pub mod select;

use std::fmt;
use std::io;
use std::path::Path;

pub type Result<T> = std::result::Result<T, Error>;
pub type Sequence = u64;

#[derive(Debug)]
pub enum Error {
    Input(String),
    Conflict(String),
    Corrupt(String),
    Limit(String),
    Unavailable(String),
    Io { operation: &'static str, path: String, source: io::Error },
}

impl Error {
    pub fn io(operation: &'static str, path: &Path, source: io::Error) -> Self {
        Self::Io {
            operation,
            path: path.display().to_string(),
            source,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Input(_) => "input",
            Self::Conflict(_) => "conflict",
            Self::Corrupt(_) => "corrupt",
            Self::Limit(_) => "limit",
            Self::Unavailable(_) => "unavailable",
            Self::Io { .. } => "io",
        }
    }

    pub(crate) fn stored(self, context: &str) -> Self {
        match self {
            Self::Input(message) | Self::Limit(message) => {
                Self::Corrupt(format!("{context}: {message}"))
            }
            other => other,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(message)
            | Self::Conflict(message)
            | Self::Corrupt(message)
            | Self::Limit(message)
            | Self::Unavailable(message) => write!(output, "{}: {message}", self.code()),
            Self::Io { operation, path, source } => {
                write!(output, "{operation} {path}: {source}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

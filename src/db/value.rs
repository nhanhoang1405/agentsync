//! Values exchanged with the statements shared by every backend.

use anyhow::{Result, bail};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Value {
    Text(String),
    Int(i64),
    Blob(Vec<u8>),
    Null,
}

impl Value {
    pub fn text(self) -> Result<String> {
        match self {
            Self::Text(text) => Ok(text),
            // MySQL reports TEXT columns as binary.
            Self::Blob(bytes) => Ok(String::from_utf8(bytes)?),
            Self::Int(_) | Self::Null => bail!("expected stored text"),
        }
    }

    pub fn bytes(self) -> Result<Vec<u8>> {
        match self {
            Self::Blob(bytes) => Ok(bytes),
            Self::Text(text) => Ok(text.into_bytes()),
            Self::Int(_) | Self::Null => bail!("expected stored content"),
        }
    }

    pub fn int(self) -> Result<i64> {
        match self {
            Self::Int(number) => Ok(number),
            _ => bail!("expected a stored number"),
        }
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<i64> for Value {
    fn from(number: i64) -> Self {
        Self::Int(number)
    }
}

/// Take the next column of a row returned by `Database::query`.
pub(super) fn next(row: &mut std::vec::IntoIter<Value>) -> Value {
    row.next().unwrap_or(Value::Null)
}

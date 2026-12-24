use std::fmt;

pub type Result<T> = std::result::Result<T, MagicError>;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "type", content = "message")]
pub enum MagicError {
    Io(String),
    UnsupportedFormat(String),
    InvalidSignature(String),
    CorruptedData(String),
    ParseError(String),
    ExtractError(String),
    WriteError(String),
    Cancelled(String),
}

impl fmt::Display for MagicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MagicError::Io(s) => write!(f, "IO error: {}", s),
            MagicError::UnsupportedFormat(s) => write!(f, "Unsupported format: {}", s),
            MagicError::InvalidSignature(s) => write!(f, "Invalid signature: {}", s),
            MagicError::CorruptedData(s) => write!(f, "Corrupted data: {}", s),
            MagicError::ParseError(s) => write!(f, "Parse error: {}", s),
            MagicError::ExtractError(s) => write!(f, "Extract error: {}", s),
            MagicError::WriteError(s) => write!(f, "Write error: {}", s),
            MagicError::Cancelled(s) => write!(f, "Cancelled: {}", s),
        }
    }
}

impl std::error::Error for MagicError {}

impl From<std::io::Error> for MagicError {
    fn from(e: std::io::Error) -> Self {
        MagicError::Io(e.to_string())
    }
}

impl From<binrw::Error> for MagicError {
    fn from(e: binrw::Error) -> Self {
        match e {
            binrw::Error::BadMagic { pos, found } => MagicError::InvalidSignature(format!(
                "at offset {}: expected magic, got {:?}",
                pos, found
            )),
            binrw::Error::AssertFail { pos, message } => {
                MagicError::CorruptedData(format!("at offset {}: {}", pos, message))
            }
            binrw::Error::Io(io) => MagicError::Io(io.to_string()),
            _ => MagicError::ParseError(e.to_string()),
        }
    }
}

impl From<anyhow::Error> for MagicError {
    fn from(e: anyhow::Error) -> Self {
        MagicError::ExtractError(e.to_string())
    }
}

impl From<walkdir::Error> for MagicError {
    fn from(e: walkdir::Error) -> Self {
        let msg = e.to_string();
        match e.into_io_error() {
            Some(io) => MagicError::Io(io.to_string()),
            None => MagicError::ParseError(msg),
        }
    }
}

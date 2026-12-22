//! Crate-wide error type. Store functions return these; the API layer maps them
//! to HTTP statuses with generic messages so no SQL / path / stack detail leaks
//! to clients (§7.2).

use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("not found")]
    NotFound,
    /// Client error with a message that is safe to show.
    #[error("{0}")]
    Invalid(String),
    /// State conflict with a message that is safe to show.
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("unauthorized")]
    Unauthorized,
    /// Generic, non-enumerating authentication failure (§7.4).
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("too many attempts, try again later")]
    Locked,
    /// Everything is being moved to another database (§2.4).
    #[error("{}", filetag_shared::MOVING)]
    Moving,
    #[error("path escapes root")]
    PathEscape,
    #[error("is a directory")]
    IsDir,
    #[error("database error: {0}")]
    Db(rusqlite::Error),
    #[error("io error: {0}")]
    Io(std::io::Error),
    #[error("internal error: {0}")]
    Internal(String),
}

impl Error {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::Invalid(msg.into())
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Error::Conflict(msg.into())
    }
    pub fn forbidden() -> Self {
        Error::Forbidden("forbidden".into())
    }
    pub fn internal(msg: impl std::fmt::Display) -> Self {
        Error::Internal(msg.to_string())
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        match e {
            rusqlite::Error::QueryReturnedNoRows => Error::NotFound,
            other => Error::Db(other),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind as K;
        match e.kind() {
            // Below a file, or longer than any name can be: not there either.
            K::NotFound | K::NotADirectory | K::InvalidFilename => Error::NotFound,
            _ => Error::Io(e),
        }
    }
}

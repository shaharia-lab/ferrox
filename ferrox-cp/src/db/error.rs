/// Errors returned by the repository layer.
#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    /// A record with a conflicting unique key already exists.
    #[error("conflict: {0}")]
    Conflict(String),

    /// The requested record does not exist.
    #[error("not found: {0}")]
    NotFound(String),

    /// The record refers to a client that does not exist.
    #[error("{0}")]
    UnknownClient(String),

    /// An unexpected database error occurred.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

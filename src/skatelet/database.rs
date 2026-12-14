pub(crate) mod peer;
pub(crate) mod resource;
pub(crate) mod tombstone;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("{0}")]
    SqlxError(#[from] sqlx::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

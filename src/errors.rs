//! # Application Error Handling

use axum::{
    extract::rejection::JsonRejection,
    http::{
        header::{InvalidHeaderName, InvalidHeaderValue},
        method::InvalidMethod,
        StatusCode,
    },
};
use lettre::{address::AddressError, transport::smtp};

use crate::{controller::ErrorDetail, depcheck, validation::ModelValidationErrors};

/*
backtrace principles:
- use a plan warapper variant with no 'from' conversion
- hand-code "From" conversion and force capture there with 'bt', which
  will wrap and create backtrace only if RUST_BACKTRACE=1.
costs:
- when RUST_BACKTRACE is not set, we don't pay for the capture and we dont pay for printing.

 */
impl From<serde_json::Error> for Error {
    fn from(val: serde_json::Error) -> Self {
        Self::JSON(val).bt()
    }
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("{inner}\n{backtrace}")]
    WithBacktrace {
        inner: Box<Self>,
        backtrace: Box<std::backtrace::Backtrace>,
    },

    #[error("{0}")]
    Message(String),

    #[error(
        "error while running worker: no queue provider populated in context. Did you configure \
         BackgroundQueue and connection details in `queue` in your config file?"
    )]
    QueueProviderMissing,

    #[error("task not found: '{0}'")]
    TaskNotFound(String),

    #[error(transparent)]
    Scheduler(#[from] crate::scheduler::Error),

    #[error(transparent)]
    Axum(#[from] axum::http::Error),

    #[error(transparent)]
    Tera(#[from] tera::Error),

    #[error(transparent)]
    JSON(serde_json::Error),

    #[error(transparent)]
    JsonRejection(#[from] JsonRejection),

    #[error("cannot parse `{1}`: {0}")]
    YAMLFile(#[source] serde_yaml::Error, String),

    #[error(transparent)]
    YAML(#[from] serde_yaml::Error),

    #[error(transparent)]
    EnvVar(#[from] std::env::VarError),

    #[error("Error sending email: '{0}'")]
    EmailSender(#[from] lettre::error::Error),

    #[error("Error sending email (smtp): '{0}'")]
    Smtp(#[from] smtp::Error),

    #[error("Worker error: {0}")]
    Worker(String),

    #[error(transparent)]
    IO(#[from] std::io::Error),

    #[cfg(feature = "with-db")]
    #[error(transparent)]
    DB(#[from] sea_orm::DbErr),

    #[error(transparent)]
    ParseAddress(#[from] AddressError),

    #[error("{0}")]
    Hash(String),

    // API
    #[error("{0}")]
    Unauthorized(String),

    // API
    #[error("not found")]
    NotFound,

    #[error("{0}")]
    BadRequest(String),

    #[error("")]
    CustomError(StatusCode, ErrorDetail),

    #[error("internal server error")]
    InternalServerError,

    #[error("service overloaded: {0}")]
    Overloaded(String),

    #[error("operation timed out: {0}")]
    Timeout(String),

    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),

    #[error(transparent)]
    InvalidHeaderValue(#[from] InvalidHeaderValue),

    #[error(transparent)]
    InvalidHeaderName(#[from] InvalidHeaderName),

    #[error(transparent)]
    InvalidMethod(#[from] InvalidMethod),

    #[error(transparent)]
    TaskJoinError(#[from] tokio::task::JoinError),

    #[cfg(feature = "with-db")]
    // Model
    #[error(transparent)]
    Model(#[from] crate::model::ModelError),

    #[cfg(feature = "bg_redis")]
    #[error(transparent)]
    Redis(#[from] redis::RedisError),

    #[cfg(any(feature = "bg_pg", feature = "bg_sqlt"))]
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),

    #[error(transparent)]
    Storage(#[from] crate::storage::StorageError),

    #[error(transparent)]
    Cache(#[from] crate::cache::CacheError),

    #[cfg(debug_assertions)]
    #[error(transparent)]
    Generators(#[from] pipi_gen::Error),

    #[error(transparent)]
    VersionCheck(#[from] depcheck::VersionCheckError),

    #[error(transparent)]
    SemVer(#[from] semver::Error),

    #[error(transparent)]
    Any(#[from] Box<dyn std::error::Error + Send + Sync>),

    #[error(transparent)]
    Validation(#[from] ModelValidationErrors),

    #[error(transparent)]
    AxumFormRejection(#[from] axum::extract::rejection::FormRejection),
}

impl From<taozi::Infallible> for Error {
    fn from(val: taozi::Infallible) -> Self {
        match val {}
    }
}

impl From<taozi::SpawnError> for Error {
    fn from(val: taozi::SpawnError) -> Self {
        Self::Message(format!("actor spawn failed: {val}"))
    }
}

impl From<taozi::ParseRefError> for Error {
    fn from(val: taozi::ParseRefError) -> Self {
        Self::Message(format!("invalid actor path: {val}"))
    }
}

impl From<taozi::ParseNodeNameError> for Error {
    fn from(val: taozi::ParseNodeNameError) -> Self {
        Self::Message(format!("invalid actor node name: {val}"))
    }
}

impl Error {
    /// Convert a [`taozi::SendError`] into a structured Pipi runtime error.
    pub fn from_send_error<M>(err: taozi::SendError<M>) -> Self {
        match err {
            taozi::SendError::MailboxFull(_) => Self::Overloaded("actor mailbox full".to_string()),
            taozi::SendError::Closed(_) => Self::ServiceUnavailable("target actor stopped".into()),
            taozi::SendError::NotFound(_) => {
                Self::ServiceUnavailable("target actor not found".into())
            }
            taozi::SendError::SystemShutdown(_) => {
                Self::ServiceUnavailable("actor system shutting down".into())
            }
        }
    }

    /// Convert a [`taozi::CallError`] into a Pipi error, preserving domain rejections.
    pub fn from_call_error<M, R: Into<Self>>(err: taozi::CallError<M, R>) -> Self {
        match err {
            taozi::CallError::Rejected(rej) => rej.into(),
            taozi::CallError::Send(send_err) => Self::from_send_error(send_err),
            taozi::CallError::Timeout
            | taozi::CallError::Failed(taozi::CallFailure::Unresponsive) => {
                Self::Timeout("actor call timed out".to_string())
            }
            taozi::CallError::Failed(failure) => {
                Self::ServiceUnavailable(format!("actor call failed: {failure}"))
            }
            taozi::CallError::Canceled => {
                Self::ServiceUnavailable("actor call was canceled".to_string())
            }
            taozi::CallError::SelfCall => Self::InternalServerError,
        }
    }

    pub fn wrap(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Any(Box::new(err)) //.bt()
    }

    pub fn msg(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Message(err.to_string()) //.bt()
    }
    #[must_use]
    pub fn string(s: &str) -> Self {
        Self::Message(s.to_string())
    }
    #[must_use]
    pub fn bt(self) -> Self {
        let backtrace = std::backtrace::Backtrace::capture();
        match backtrace.status() {
            std::backtrace::BacktraceStatus::Disabled
            | std::backtrace::BacktraceStatus::Unsupported => self,
            _ => Self::WithBacktrace {
                inner: Box::new(self),
                backtrace: Box::new(backtrace),
            },
        }
    }
}

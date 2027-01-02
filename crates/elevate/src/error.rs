use crate::Invalid;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    /// This system has no elevation.
    Unavailable,
    /// The user said no to the prompt. A decision, not a failure to report.
    Cancelled,
    /// The request was wrong before anybody was asked.
    Invalid(Invalid),
    /// Windows didn't start the helper.
    Launch(io::Error),
    /// The helper ended, or answered nonsense, or never came.
    Helper(String),
    /// It was still working when the time was over. It may finish yet.
    TimedOut,
    /// Those before `index` are done, this one failed, later ones didn't start.
    Operation { index: usize, failure: Failure },
    /// Without elevation, and not for lack of rights.
    Direct(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => write!(f, "administrator rights are not available on this system"),
            Self::Cancelled => write!(f, "the administrator prompt was cancelled"),
            Self::Invalid(invalid) => write!(f, "{invalid}"),
            Self::Launch(error) => write!(f, "starting the administrator helper: {error}"),
            Self::Helper(what) => write!(f, "the administrator helper {what}"),
            Self::TimedOut => write!(f, "the administrator helper did not finish in time"),
            Self::Operation { failure, .. } => write!(f, "{failure}"),
            Self::Direct(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Launch(error) | Self::Direct(error) => Some(error),
            _ => None,
        }
    }
}

/// Why an operation failed in the helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Failure {
    /// The helper doesn't do this: a link, another folder, a wrong path.
    Refused(String),
    /// Not signed by its maker, or changed since.
    Unsigned(String),
    /// `code` is the system's.
    System {
        what: String,
        code: Option<i32>,
        message: String,
    },
    /// The program that was run says it failed.
    ExitCode(i32),
    TimedOut,
}

impl Failure {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn system(what: impl Into<String>, error: &io::Error) -> Self {
        Self::System { what: what.into(), code: error.raw_os_error(), message: error.to_string() }
    }
}

impl From<Invalid> for Failure {
    fn from(invalid: Invalid) -> Self {
        Self::Refused(invalid.to_string())
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => write!(f, "refused: {why}"),
            Self::Unsigned(path) => write!(f, "{path} doesn't have the signature of its maker"),
            Self::System { what, message, .. } => write!(f, "{what}: {message}"),
            Self::ExitCode(code) => write!(f, "the setup program ended with code {code}"),
            Self::TimedOut => write!(f, "the setup program did not finish in time"),
        }
    }
}

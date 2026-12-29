use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ExitCode {
    Ok = 0,
    Runtime = 1,
    Usage = 2,
    Rejected = 3,
}

#[derive(Debug)]
pub struct UnzippyError {
    pub code: ExitCode,
    pub message: String,
    pub entry: Option<String>,
}

impl UnzippyError {
    pub fn runtime(msg: impl Into<String>) -> Self {
        Self {
            code: ExitCode::Runtime,
            message: msg.into(),
            entry: None,
        }
    }

    pub fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: ExitCode::Usage,
            message: msg.into(),
            entry: None,
        }
    }

    pub fn rejected(msg: impl Into<String>) -> Self {
        Self {
            code: ExitCode::Rejected,
            message: msg.into(),
            entry: None,
        }
    }

    pub fn with_entry(mut self, name: impl Into<String>) -> Self {
        self.entry = Some(name.into());
        self
    }

    pub fn runtime_entry(name: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            code: ExitCode::Runtime,
            message: msg.into(),
            entry: Some(name.into()),
        }
    }

    pub fn rejected_entry(name: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            code: ExitCode::Rejected,
            message: msg.into(),
            entry: Some(name.into()),
        }
    }
}

impl fmt::Display for UnzippyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref entry) = self.entry {
            write!(f, "{entry}: {}", self.message)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for UnzippyError {}

pub type Result<T> = std::result::Result<T, UnzippyError>;

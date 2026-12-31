use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub chapter: Option<String>,
    pub step: Option<String>,
    pub level: ProgressLevel,
    pub message: String,
}

impl Progress {
    pub fn info(chapter: Option<&str>, step: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            chapter: chapter.map(str::to_owned),
            step: step.map(str::to_owned),
            level: ProgressLevel::Info,
            message: message.into(),
        }
    }

    pub fn warning(chapter: Option<&str>, step: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            chapter: chapter.map(str::to_owned),
            step: step.map(str::to_owned),
            level: ProgressLevel::Warning,
            message: message.into(),
        }
    }

    pub fn error(chapter: Option<&str>, step: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            chapter: chapter.map(str::to_owned),
            step: step.map(str::to_owned),
            level: ProgressLevel::Error,
            message: message.into(),
        }
    }
}

pub trait ProgressSink: Send + Sync {
    fn emit(&self, event: Progress);
}

pub struct TerminalProgress;

impl ProgressSink for TerminalProgress {
    fn emit(&self, event: Progress) {
        match event.level {
            ProgressLevel::Info => println!("{}", event.message),
            ProgressLevel::Warning | ProgressLevel::Error => eprintln!("{}", event.message),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_flag_shares_state_across_clones() {
        let flag = CancelFlag::new();
        let cloned = flag.clone();
        assert!(!flag.is_cancelled());
        assert!(!cloned.is_cancelled());

        cloned.cancel();
        assert!(flag.is_cancelled());
        assert!(cloned.is_cancelled());
    }

    #[test]
    fn progress_constructors_set_expected_fields() {
        let info = Progress::info(Some("24"), Some("download"), "đang tải");
        assert_eq!(info.chapter.as_deref(), Some("24"));
        assert_eq!(info.step.as_deref(), Some("download"));
        assert_eq!(info.level, ProgressLevel::Info);
        assert_eq!(info.message, "đang tải");

        let warn = Progress::warning(Some("24"), Some("language_check"), "cảnh báo");
        assert_eq!(warn.level, ProgressLevel::Warning);

        let err = Progress::error(None, None, "lỗi");
        assert_eq!(err.chapter, None);
        assert_eq!(err.step, None);
        assert_eq!(err.level, ProgressLevel::Error);
    }
}

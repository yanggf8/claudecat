//! A command that stands for days goes on as the claudecat installed since: an install puts
//! another file in the place of the program, while a process that runs keeps the old one.

use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

/// The program file this process was started from.
pub(crate) struct Installed {
    path: PathBuf,
    file: (u64, u64),
}

impl Installed {
    pub(crate) fn running() -> Option<Self> {
        let path = std::env::current_exe().ok()?;
        let file = Self::file(&path)?;
        Some(Self { path, file })
    }

    fn file(path: &Path) -> Option<(u64, u64)> {
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    }

    /// Whether another file stands in its place; not while there is none.
    pub(crate) fn replaced(&self) -> bool {
        Self::file(&self.path).is_some_and(|now| now != self.file)
    }

    /// Goes on as the installed program, with the same arguments and pid. Returns only where it
    /// cannot be run.
    pub(crate) fn run(&self) -> std::io::Error {
        std::process::Command::new(&self.path)
            .args(std::env::args_os().skip(1))
            .exec()
    }
}

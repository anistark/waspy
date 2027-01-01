//! The Python version a program is compiled for.
//!
//! One build of Waspy answers as several versions of CPython. The target is
//! [`crate::CompilerOptions::target_version`], and it is the whole version:
//! what that version changed answers its way, and what it does not have yet
//! is refused with a hint naming the version that does ([`needs`]).
//!
//! The target of the compilation under way is kept here for every stage, as
//! `core::data_files` keeps its data files. Rust code asks [`current`];
//! library code written in Python (`ir::pystdlib`, `ir::embedded`) tests
//! `sys.version_info`, as a program does, and `core::version_checks` keeps
//! the branch the target takes.

use std::cell::Cell;
use std::fmt;
use std::str::FromStr;

/// A version of Python a program can be compiled for
/// ([`crate::CompilerOptions::target_version`]).
///
/// Versions are ordered, so `version >= PythonVersion::Py314` holds for 3.14
/// and everything after it.
///
/// ```
/// use waspy::PythonVersion;
///
/// let version: PythonVersion = "3.14".parse()?;
/// assert_eq!(version, PythonVersion::Py314);
/// assert!(version > PythonVersion::default());
/// assert!("2.7".parse::<PythonVersion>().is_err());
/// # Ok::<(), waspy::UnknownPythonVersion>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[non_exhaustive]
pub enum PythonVersion {
    /// Python 3.13, the default.
    #[default]
    Py313,
    /// Python 3.14, a preview ([`PythonVersion::preview_notes`]).
    Py314,
    /// Python 3.15, a preview ([`PythonVersion::preview_notes`]).
    Py315,
}

impl PythonVersion {
    /// Every version a program can be compiled for, oldest first.
    pub const ALL: &'static [PythonVersion] = &[Self::Py313, Self::Py314, Self::Py315];

    /// The minor version: 14 for Python 3.14.
    pub fn minor(self) -> u32 {
        match self {
            Self::Py313 => 13,
            Self::Py314 => 14,
            Self::Py315 => 15,
        }
    }

    /// What still answers as an earlier version when compiling for this one,
    /// one sentence each. A version with any is a preview: the compiler
    /// warns with this list. What a version adds and Waspy does not have yet
    /// is not here, since it is refused.
    pub fn preview_notes(self) -> Vec<&'static str> {
        CHANGED
            .iter()
            .filter(|(since, _)| *since <= self)
            .map(|(_, note)| *note)
            .collect()
    }

    /// Whether some answers are still an earlier version's.
    pub fn is_preview(self) -> bool {
        !self.preview_notes().is_empty()
    }
}

/// What a version changed that Waspy does not answer its way yet, and the
/// version that changed it. An entry goes when its item on the board is done.
const CHANGED: &[(PythonVersion, &str)] = &[
    (
        PythonVersion::Py314,
        "textwrap.dedent() leaves a blank line's whitespace other than spaces and tabs",
    ),
    (
        PythonVersion::Py314,
        "the error for an unhashable dict key or set member has 3.13's wording",
    ),
    (
        PythonVersion::Py315,
        "datetime.strptime() accepts %d with no year",
    ),
    (
        PythonVersion::Py315,
        "argparse does not suggest a correction for a mistyped argument, and a single-dash long \
         option (-foo) needs dest=",
    ),
];

impl fmt::Display for PythonVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "3.{}", self.minor())
    }
}

/// The error for a version [`PythonVersion`] does not have, from parsing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownPythonVersion(String);

impl fmt::Display for UnknownPythonVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let known: Vec<String> = PythonVersion::ALL.iter().map(|v| v.to_string()).collect();
        write!(
            f,
            "cannot compile for Python '{}': the versions are {}",
            self.0,
            known.join(", ")
        )
    }
}

impl std::error::Error for UnknownPythonVersion {}

impl FromStr for PythonVersion {
    type Err = UnknownPythonVersion;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|v| v.to_string() == text)
            .ok_or_else(|| UnknownPythonVersion(text.to_string()))
    }
}

thread_local! {
    /// The target of the compilation on this thread.
    static TARGET: Cell<PythonVersion> = const { Cell::new(PythonVersion::Py313) };
}

/// Puts back the target that was current, when a compilation ends.
pub(crate) struct Scope {
    previous: PythonVersion,
}

impl Drop for Scope {
    fn drop(&mut self) {
        TARGET.with(|t| t.set(self.previous));
    }
}

/// Compile for `version` until the scope is dropped.
pub(crate) fn scope(version: PythonVersion) -> Scope {
    Scope {
        previous: TARGET.with(|t| t.replace(version)),
    }
}

/// The version the program is being compiled for.
pub(crate) fn current() -> PythonVersion {
    TARGET.with(Cell::get)
}

/// The refusal of `what`, which Python has from `version` on.
pub(crate) fn needs(what: &str, version: PythonVersion) -> String {
    format!(
        "{what} needs Python {version}, and this is compiled for {}. Hint: compile with \
         --python {version}",
        current()
    )
}

/// Warn that the target is a preview, with what it does not answer yet.
pub(crate) fn warn_preview(version: PythonVersion) {
    let notes = version.preview_notes();
    if !notes.is_empty() {
        crate::log_warn!(
            "Python {version} is a preview target. Not its answers yet: {}",
            notes.join("; ")
        );
    }
}

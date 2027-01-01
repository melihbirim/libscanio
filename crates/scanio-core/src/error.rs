//! One error type for the whole crate.
//!
//! Callers in Python, Node.js, C and the CLI see [`Error::name`], so the names
//! are part of the public interface.

use std::fmt;
use std::io;

macro_rules! errors {
    ($($name:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Error { $($name),+ }

        impl Error {
            pub fn name(self) -> &'static str {
                match self { $(Error::$name => stringify!($name)),+ }
            }
        }
    };
}

errors! {
    // Input data
    EmptyFile,
    // A pipe or a device. Input is read more than once.
    NotAFile,
    // A carriage return outside quotes that no line break follows.
    UnsupportedLineEnding,
    // CSV files that are read as one table.
    ColumnsDiffer,
    // Only between the engine and the Python package.
    RaggedRows,
    UnterminatedQuote,
    RecordTooLarge,
    TooManyFields,
    InvalidChunkSize,
    InvalidUtf8,
    ColumnTooLarge,
    // JSON
    InvalidJson,
    MalformedJsonArray,
    InvalidJSON,
    ExpectedQuote,
    MalformedKey,
    ExpectedColon,
    UnexpectedEnd,
    MalformedString,
    UnexpectedToken,
    SyntaxError,
    UnexpectedEndOfInput,
    DuplicateField,
    UnknownField,
    MissingField,
    Overflow,
    InvalidEscape,
    InvalidUnicodeEscape,
    TooDeep,
    // Requests
    UnknownColumn,
    // `at` names no list of the first object.
    UnknownList,
    // `at` is for an input that is one object.
    SeveralObjects,
    BadSchema,
    BadPredicate,
    InvalidWhere,
    InvalidBatchSize,
    ValidatorAlreadyStarted,
    CallbackFailed,
    OutOfMemory,
    // Operating system
    FileNotFound,
    AccessDenied,
    PermissionDenied,
    IsDir,
    NotDir,
    PathAlreadyExists,
    NameTooLong,
    NoSpaceLeft,
    SymLinkLoop,
    BadPathName,
    ProcessFdQuotaExceeded,
    SystemFdQuotaExceeded,
    InputOutput,
    BrokenPipe,
    FileBusy,
    FileTooBig,
    ReadOnlyFileSystem,
    SystemResources,
    WriteFailed,
    Unexpected,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        use io::ErrorKind as K;
        #[cfg(unix)]
        match e.raw_os_error() {
            Some(1) => return Error::PermissionDenied,
            Some(13) => return Error::AccessDenied,
            Some(23) => return Error::SystemFdQuotaExceeded,
            Some(24) => return Error::ProcessFdQuotaExceeded,
            Some(5) => return Error::InputOutput,
            _ => {}
        }
        match e.kind() {
            K::NotFound => Error::FileNotFound,
            K::PermissionDenied => Error::AccessDenied,
            K::AlreadyExists => Error::PathAlreadyExists,
            K::IsADirectory => Error::IsDir,
            K::NotADirectory => Error::NotDir,
            K::InvalidFilename => Error::NameTooLong,
            K::StorageFull => Error::NoSpaceLeft,
            K::BrokenPipe => Error::BrokenPipe,
            K::ReadOnlyFilesystem => Error::ReadOnlyFileSystem,
            K::ExecutableFileBusy => Error::FileBusy,
            K::OutOfMemory => Error::SystemResources,
            // A path with an interior NUL byte.
            K::InvalidInput => Error::BadPathName,
            #[cfg(target_os = "linux")]
            _ if e.raw_os_error() == Some(40) => Error::SymLinkLoop,
            #[cfg(target_os = "macos")]
            _ if e.raw_os_error() == Some(62) => Error::SymLinkLoop,
            _ => Error::Unexpected,
        }
    }
}

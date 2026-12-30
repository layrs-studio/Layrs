//! What several commands read from their arguments and request files.
use crate::error::{CliError, error};
use std::{
    fmt::Display,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

/// The bytes of `path`, refused as `too_large` past `limit`.
pub(crate) fn read_bounded(
    path: impl AsRef<Path>,
    limit: u64,
    too_large: &str,
) -> Result<Vec<u8>, CliError> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(error)?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() as u64 > limit {
        return Err(CliError::usage(too_large));
    }
    Ok(bytes)
}

/// An optional argument through its own parser.
pub(crate) fn optional<'a, T, E: Display>(
    argument: &'a Option<String>,
    parse: impl FnOnce(&'a str) -> Result<T, E>,
) -> Result<Option<T>, CliError> {
    argument.as_deref().map(parse).transpose().map_err(error)
}

/// A folder or file named on the command line, as an absolute path.
pub(crate) fn absolute(path: &Path) -> Result<PathBuf, CliError> {
    layrs_store_local::absolute(path).map_err(error)
}

/// `absolute`, for a request that carries text.
pub(crate) fn absolute_text(path: &Path) -> Result<String, CliError> {
    let path = absolute(path)?.into_os_string().into_string();
    path.map_err(|_| CliError::usage("the path must be UTF-8"))
}

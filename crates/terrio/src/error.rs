//! Errors returned by terrio.

/// Whether an I/O adapter retained a failed Terrio HTTP request as its cause.
pub(crate) fn is_http_io(error: &std::io::Error) -> bool {
    matches!(error.get_ref().and_then(|source| source.downcast_ref::<Error>()), Some(Error::Http(_) | Error::Tls(_)))
}

/// A terrio error.
///
/// New variants may be added in minor releases: match with a wildcard arm.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A file system or network I/O error.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// An error from a raster format driver.
    #[error("{0}")]
    Raster(#[from] crate::raster::RasterError),
    /// An error from a vector format driver.
    #[error("{0}")]
    Vector(#[from] crate::vector::GeoError),
    /// A coordinate reference system could not be parsed or used.
    #[error("coordinate reference system: {0}")]
    Crs(String),
    /// An HTTP request failed.
    #[error("HTTP: {0}")]
    Http(String),
    /// A TLS protocol failure during an HTTPS request, including certificate verification,
    /// handshakes and record processing. Missing or malformed URL hosts and TLS configuration
    /// errors, such as an unreadable CA bundle, are `Error::Http`. A certificate name mismatch
    /// is a TLS verification failure.
    #[error("TLS: {0}")]
    Tls(String),
    /// The dataset's format is not recognized, or the operation is not supported for it.
    #[error("{0}")]
    Unsupported(String),
    /// An argument or option is invalid.
    #[error("{0}")]
    InvalidArgument(String),
    /// Reading a document would exceed a resource budget or available allocation capacity.
    /// This refusal is terminal: the optional GDAL fallback must not retry it.
    #[error("{0}")]
    ResourceLimit(String),
    /// A decoded payload exceeded a decoded-byte limit: a PMTiles directory, metadata or tile
    /// (`PmTilesReadLimits`), a GeoTIFF chunk or tag value (`TiffReadLimits`), or a
    /// bounded VSI file read (after archive decompression). This refusal is never retried
    /// through the optional GDAL fallback.
    #[error("{resource} exceeds decoded-byte limit {limit}{}", decoded_limit_hint(.resource))]
    DecodedLimitExceeded {
        /// The payload kind (directory, metadata, tile, TIFF chunk/tag, or VSI file).
        resource: &'static str,
        /// The maximum allowed decoded bytes.
        limit: usize,
    },
    /// A dataset was found but its contents are not valid.
    #[error("{0}")]
    InvalidData(String),
    /// The operation was cancelled by its progress callback, a cancel token, or a deadline.
    #[error("the operation was cancelled")]
    Cancelled,
}

/// What raises the limit of a [`Error::DecodedLimitExceeded`] refusal, when an option does: a GeoTIFF
/// chunk's limit is `TERRIO_TIFF_MAX_CHUNK_BYTES` for readers opened without explicit limits.
fn decoded_limit_hint(resource: &str) -> &'static str {
    if resource == crate::cog::TIFF_CHUNK_RESOURCE {
        "; for a trusted file, raise it with the TERRIO_TIFF_MAX_CHUNK_BYTES option (a byte count) when opened without explicit limits; otherwise raise TiffReadLimits"
    } else {
        ""
    }
}

impl Error {
    /// Whether this error refuses a resource budget or allocation. Such errors are terminal:
    /// the optional GDAL fallback must neither retry them nor hide them behind another error.
    pub fn is_resource_refusal(&self) -> bool {
        matches!(self, Self::ResourceLimit(_) | Self::DecodedLimitExceeded { .. })
            || matches!(self, Self::Io(error) if error.kind() == std::io::ErrorKind::OutOfMemory)
    }

    /// The error of a driver this build leaves out: terrio was built without `feature`.
    #[allow(dead_code)]
    pub(crate) fn disabled(feature: &str) -> Error {
        Error::Unsupported(format!("built without the `{feature}` feature"))
    }

    /// This error, naming `path` when it is an I/O error that `path` itself causes: a local file
    /// that does not exist (an error of kind `NotFound`, or `InvalidFilename` for a name the system
    /// does not allow, such as one holding a `:` on Windows) or a directory (an I/O error of any kind),
    /// which the operating system's messages ("No such file or directory (os error 2)", "Is a
    /// directory (os error 21)") do not name. Other errors are returned as they are: those of
    /// another file a dataset refers to (a VRT's source), those whose message names `path` already,
    /// and those of archive members and remote datasets, whose URL may hold a signature. `path` is
    /// named as [`crate::vfs::shown_local_path`] shows it. The variant and the I/O error's kind,
    /// which picks the Python exception, are kept; the OS error code is not (`raw_os_error` gives
    /// `None` for an error named here), as an I/O error with a message of its own has none.
    pub(crate) fn naming_local_file(self, path: &str) -> Error {
        let Error::Io(e) = self else { return self };
        let caused_by_path = match crate::vfs::Location::parse(path) {
            crate::vfs::Location::Local(file) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidFilename) => {
                !file.exists()
            }
            crate::vfs::Location::Local(file) => file.is_dir(),
            _ => false,
        };
        let shown = crate::vfs::shown_local_path(path);
        // Named already: in quotes, as here and in other messages of terrio.
        if !caused_by_path || e.to_string().contains(&format!("'{shown}'")) {
            return Error::Io(e);
        }
        Error::Io(std::io::Error::new(e.kind(), format!("'{shown}': {e}")))
    }
}

#[cfg(feature = "crs-fallback")]
impl From<wbprojection::ProjectionError> for Error {
    fn from(e: wbprojection::ProjectionError) -> Self {
        Error::Crs(e.to_string())
    }
}

impl From<terrio_crs::Error> for Error {
    fn from(error: terrio_crs::Error) -> Self {
        match error {
            terrio_crs::Error::Crs(message) | terrio_crs::Error::MissingGrid(message) | terrio_crs::Error::NoOperation(message) => {
                Self::Crs(message)
            }
            terrio_crs::Error::InvalidArgument(message) => Self::InvalidArgument(message),
            terrio_crs::Error::Io(error) => Self::Io(error),
            other => Self::Crs(other.to_string()),
        }
    }
}

impl From<zip::result::ZipError> for Error {
    fn from(e: zip::result::ZipError) -> Self {
        Error::InvalidData(format!("zip: {e}"))
    }
}

/// A result with a terrio [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::Error;
    use std::io::ErrorKind;

    /// A TLS or HTTP failure wrapped in an `io::Error` (a body stream's error) is still an HTTP
    /// I/O error, so it is not turned into `InvalidData` by the TIFF readers.
    #[test]
    fn tls_and_http_failures_wrapped_in_io_errors_are_http_io() {
        for inner in [Error::Http("status 503".into()), Error::Tls("certificate expired".into())] {
            let wrapped = std::io::Error::other(inner);
            assert!(super::is_http_io(&wrapped), "{wrapped:?}");
        }
        assert!(!super::is_http_io(&std::io::Error::other(Error::InvalidData("x".into()))));
    }

    /// An I/O error about an existing file that is not a directory (it cannot be read), or about a
    /// URL, which may hold a signature, keeps its message. The errors named, and those named
    /// already, are tested through `open_raster` and `validate_cog`
    /// (`dataset::tests::local_open_errors_name_the_path`).
    #[test]
    fn io_errors_the_path_does_not_cause_keep_their_message() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.tif");
        std::fs::write(&file, b"x").unwrap();
        let url = "https://example.com/missing.tif?sig=secret";
        for (path, kind) in [(file.to_str().unwrap(), ErrorKind::PermissionDenied), (url, ErrorKind::NotFound)] {
            let error = Error::Io(std::io::Error::new(kind, "the operating system's message")).naming_local_file(path);
            assert!(
                matches!(&error, Error::Io(e) if e.kind() == kind && e.to_string() == "the operating system's message"),
                "{path}: {error:?}"
            );
        }
    }

    /// A name the system does not allow, as Windows refuses one holding a `:`, is named as a missing
    /// file is, without the `user:password@` of a name written as a location.
    #[test]
    fn a_name_the_system_does_not_allow_is_named_without_its_userinfo() {
        for prefix in ["s3://", "/vsis3/"] {
            let path = format!("{prefix}user:FAKE-TOKEN@bucket/dem.tif");
            let error = Error::Io(std::io::Error::new(ErrorKind::InvalidFilename, "the name is incorrect")).naming_local_file(&path);
            assert!(matches!(&error, Error::Io(e) if e.kind() == ErrorKind::InvalidFilename), "{error:?}");
            assert_eq!(error.to_string(), format!("'{prefix}bucket/dem.tif': the name is incorrect"));
        }
    }

    /// A relative path that is also a word of the operating system's message ("No" in "No such
    /// file or directory") is named: only the path in quotes counts as named already.
    #[test]
    fn a_path_that_is_a_word_of_the_message_is_named() {
        let error = Error::Io(std::io::Error::from_raw_os_error(2)).naming_local_file("No");
        assert!(matches!(&error, Error::Io(e) if e.kind() == ErrorKind::NotFound && e.to_string().starts_with("'No': ")), "{error:?}");
    }
}

// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Read-only OGC Web Feature Services, using GDAL 3.13.3 as the behavior reference.
//! GetFeature responses use the native GML and GeoJSON readers.

use crate::{Error, Result};

/// The decoded value of a case-insensitive OGC KVP parameter.
#[cfg(remote)]
pub(crate) fn parameter<'a>(url: &'a str, key: &str) -> Option<std::borrow::Cow<'a, str>> {
    url.split('#').next()?.split_once('?')?.1.split('&').find_map(|pair| {
        pair.split_once('=')
            .filter(|(name, _)| crate::vfs::decode_query_component(name).eq_ignore_ascii_case(key))
            .map(|(_, value)| crate::vfs::decode_query_component(value))
    })
}

/// An explicit WFS GetFeature request, rather than a file whose server may use ranges.
#[cfg(remote)]
pub(crate) fn is_feature_request(url: &str) -> bool {
    parameter(url, "request").is_some_and(|request| request.eq_ignore_ascii_case("GetFeature"))
        && parameter(url, "service").is_none_or(|service| service.eq_ignore_ascii_case("WFS"))
}

/// The WFS versions this client reads.
pub(crate) const VERSIONS: [&str; 4] = ["1.0.0", "1.1.0", "2.0.0", "2.0.2"];

/// Native WFS open options, used by Rust, CLI/MCP and Python.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WfsOpenOptions {
    /// Features requested per page. The default is 1000.
    pub page_size: usize,
    /// Paging override. By default enabled for WFS 2 services that advertise
    /// `ImplementsResultPaging`, as GDAL 3.13.3 does, and disabled otherwise.
    pub paging: Option<bool>,
    /// When a server ignores STARTINDEX and repeats a page, read the layer again with one
    /// unpaged request and a warning instead of failing (default true).
    pub paging_fallback: bool,
    /// Estimated retained vector bytes across selected layers (default 1 GiB).
    pub max_vector_bytes: usize,
    /// The WFS version requested in GetCapabilities, overriding a VERSION in the URL.
    pub version: Option<String>,
    /// The SRSNAME requested in GetFeature, overriding each layer's advertised default CRS.
    pub srs_name: Option<String>,
}

impl Default for WfsOpenOptions {
    fn default() -> Self {
        Self { page_size: 1000, paging: None, paging_fallback: true, max_vector_bytes: 1 << 30, version: None, srs_name: None }
    }
}

impl WfsOpenOptions {
    /// Sets WFS_PAGE_SIZE, WFS_PAGING, WFS_PAGING_FALLBACK, WFS_MAX_VECTOR_BYTES, WFS_VERSION
    /// or WFS_SRSNAME.
    ///
    /// Args:
    ///     key: The option name, case-insensitive.
    ///     value: The option value.
    ///
    /// Returns:
    ///     Whether the key is a WFS option.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        let positive = || {
            value
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| Error::InvalidArgument(format!("{key} must be a positive integer")))
        };
        match key.to_ascii_uppercase().as_str() {
            "WFS_PAGE_SIZE" => self.page_size = positive()?,
            "WFS_PAGING" => self.paging = Some(crate::tiles::parse_bool(value)?),
            "WFS_PAGING_FALLBACK" => self.paging_fallback = crate::tiles::parse_bool(value)?,
            "WFS_MAX_VECTOR_BYTES" => self.max_vector_bytes = positive()?,
            "WFS_VERSION" => self.version = Some(validate_version(value)?.to_string()),
            "WFS_SRSNAME" => self.srs_name = Some(validate_srs_name(value)?.to_string()),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

impl WfsOpenOptions {
    /// The requested version, trimmed and checked as [`WfsOpenOptions::set`] checks it, for a
    /// field that may also have been assigned directly.
    ///
    /// Returns:
    ///     The version, if one is set, or an error naming the supported versions.
    pub(crate) fn checked_version(&self) -> Result<Option<&str>> {
        self.version.as_deref().map(validate_version).transpose()
    }

    /// The requested SRSNAME, trimmed and checked as [`WfsOpenOptions::set`] checks it, for a
    /// field that may also have been assigned directly.
    ///
    /// Returns:
    ///     The SRSNAME, if one is set, or an error for an unrecognized CRS.
    pub(crate) fn checked_srs_name(&self) -> Result<Option<&str>> {
        self.srs_name.as_deref().map(validate_srs_name).transpose()
    }
}

/// A WFS_VERSION value, trimmed, if it is one of [`VERSIONS`].
///
/// Args:
///     value: The option value.
///
/// Returns:
///     The trimmed version, or an error naming the supported versions.
fn validate_version(value: &str) -> Result<&str> {
    let version = value.trim();
    if VERSIONS.contains(&version) {
        Ok(version)
    } else {
        Err(Error::InvalidArgument(format!("WFS_VERSION must be one of {}", VERSIONS.join(", "))))
    }
}

/// A WFS_SRSNAME value, trimmed, if it names a CRS that GML reading recognizes.
///
/// Args:
///     value: The option value.
///
/// Returns:
///     The trimmed SRSNAME, or an error for an empty or unrecognized CRS.
fn validate_srs_name(value: &str) -> Result<&str> {
    let srs = value.trim();
    if srs.is_empty() || super::gml::parse_srs_name(srs).is_err() {
        return Err(Error::InvalidArgument(format!("WFS_SRSNAME {srs:?} is not a recognized CRS")));
    }
    Ok(srs)
}

/// A capabilities document, distinguished from GML feature data by its root.
pub(crate) fn is_capabilities(bytes: &[u8]) -> bool {
    has_root(bytes, &["WFS_Capabilities"])
}

#[cfg(remote)]
pub(crate) fn is_exception(bytes: &[u8]) -> bool {
    has_root(bytes, &["ExceptionReport", "ServiceExceptionReport", "ServiceException"])
}

fn has_root(bytes: &[u8], names: &[&str]) -> bool {
    let mut reader = quick_xml::Reader::from_reader(bytes);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e)) => {
                return names.contains(&e.local_name().as_ref());
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
}

/// Whether a path names a WFS endpoint (`WFS:` or a GetCapabilities URL), whose reads accept
/// feature limits and bounding boxes as GetFeature parameters.
///
/// Args:
///     path: The dataset name.
///
/// Returns:
///     True for a WFS service endpoint.
pub fn is_service(path: &str) -> bool {
    service_target(path).is_some()
}

/// The endpoint of a WFS: name or an unprefixed SERVICE=WFS capabilities URL.
pub(crate) fn service_target(path: &str) -> Option<&str> {
    let path = path.trim();
    if path.get(..4).is_some_and(|prefix| prefix.eq_ignore_ascii_case("WFS:")) {
        return Some(&path[4..]);
    }
    #[cfg(remote)]
    if (path.starts_with("https://") || path.starts_with("http://"))
        && parameter(path, "service").is_some_and(|v| v.eq_ignore_ascii_case("WFS"))
        && parameter(path, "request").is_none_or(|v| v.eq_ignore_ascii_case("GetCapabilities"))
    {
        return Some(path);
    }
    None
}

#[cfg(remote)]
#[path = "wfs_client.rs"]
mod client;
#[cfg(remote)]
pub use client::{ServiceInfo, ServiceLayerInfo};
#[cfg(remote)]
pub(crate) use client::{capabilities_head, feature_exception, info, list_layers, open};

#[cfg(all(test, remote))]
mod tests {
    use super::*;

    #[test]
    fn encoded_ogc_parameter_names_and_values_are_decoded_once() {
        assert!(is_feature_request("https://example.test/ows?SER%56ICE=%57FS&%52EQUEST=Get%46eature"));
        let url = "https://example.test/ows?SERVICE=%57FS&REQUEST=Get%43apabilities";
        assert_eq!(service_target(url), Some(url));
        assert_eq!(parameter("https://example.test/ows?v=%2520", "v").as_deref(), Some("%20"));
        assert_eq!(parameter("https://example.test/ows?v=a+b", "v").as_deref(), Some("a b"));
    }
}

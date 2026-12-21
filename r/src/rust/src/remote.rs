// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! HTTP network statistics, `/vsicurl/` cache, and prefix-scoped HTTP options.

#[cfg(any(all(feature = "remote", not(target_family = "wasm")), target_family = "wasm"))]
use savvy::{OwnedListSexp, OwnedRealSexp};
use savvy::{OwnedStringSexp, Sexp, savvy};

#[cfg(all(feature = "remote", not(target_family = "wasm")))]
fn stats_entry_sexp(requests: u64, bytes: u64, sent_bytes: u64) -> savvy::Result<OwnedListSexp> {
    let mut out = OwnedListSexp::new(3, true)?;
    let mut rc = OwnedRealSexp::new(1)?;
    rc.set_elt(0, requests as f64)?;
    out.set_name_and_value(0, "request_count", rc)?;
    let mut rb = OwnedRealSexp::new(1)?;
    rb.set_elt(0, bytes as f64)?;
    out.set_name_and_value(1, "received_bytes", rb)?;
    let mut sb = OwnedRealSexp::new(1)?;
    sb.set_elt(0, sent_bytes as f64)?;
    out.set_name_and_value(2, "sent_bytes", sb)?;
    Ok(out)
}

#[cfg(all(not(feature = "remote"), not(target_family = "wasm")))]
fn remote_disabled() -> savvy::Error {
    savvy::Error::new("terrio was built without the `remote` feature")
}

#[savvy]
pub fn tr_network_stats_impl() -> savvy::Result<Sexp> {
    #[cfg(all(feature = "remote", not(target_family = "wasm")))]
    {
        let total = terrio::http::fetch_stats();
        let hosts_map = terrio::http::fetch_stats_by_host();
        let files_map = terrio::http::fetch_stats_by_file();

        let mut out = OwnedListSexp::new(5, true)?;
        let mut rc = OwnedRealSexp::new(1)?;
        rc.set_elt(0, total.requests as f64)?;
        out.set_name_and_value(0, "request_count", rc)?;
        let mut rb = OwnedRealSexp::new(1)?;
        rb.set_elt(0, total.bytes as f64)?;
        out.set_name_and_value(1, "received_bytes", rb)?;
        let mut sb = OwnedRealSexp::new(1)?;
        sb.set_elt(0, total.sent_bytes as f64)?;
        out.set_name_and_value(2, "sent_bytes", sb)?;

        let mut hosts_sexp = OwnedListSexp::new(hosts_map.len(), true)?;
        for (i, (k, s)) in hosts_map.into_iter().enumerate() {
            let entry = stats_entry_sexp(s.requests, s.bytes, s.sent_bytes)?;
            hosts_sexp.set_name_and_value(i, &k, entry)?;
        }
        out.set_name_and_value(3, "hosts", hosts_sexp)?;

        let mut files_sexp = OwnedListSexp::new(files_map.len(), true)?;
        for (i, (k, s)) in files_map.into_iter().enumerate() {
            let entry = stats_entry_sexp(s.requests, s.bytes, s.sent_bytes)?;
            files_sexp.set_name_and_value(i, &k, entry)?;
        }
        out.set_name_and_value(4, "files", files_sexp)?;

        Ok(out.into())
    }
    #[cfg(target_family = "wasm")]
    {
        let mut out = OwnedListSexp::new(5, true)?;
        let mut rc = OwnedRealSexp::new(1)?;
        rc.set_elt(0, 0.0)?;
        out.set_name_and_value(0, "request_count", rc)?;
        let mut rb = OwnedRealSexp::new(1)?;
        rb.set_elt(0, 0.0)?;
        out.set_name_and_value(1, "received_bytes", rb)?;
        let mut sb = OwnedRealSexp::new(1)?;
        sb.set_elt(0, 0.0)?;
        out.set_name_and_value(2, "sent_bytes", sb)?;
        let hosts_sexp = OwnedListSexp::new(0, true)?;
        out.set_name_and_value(3, "hosts", hosts_sexp)?;
        let files_sexp = OwnedListSexp::new(0, true)?;
        out.set_name_and_value(4, "files", files_sexp)?;
        Ok(out.into())
    }
    #[cfg(all(not(feature = "remote"), not(target_family = "wasm")))]
    {
        Err(remote_disabled())
    }
}

#[savvy]
pub fn tr_reset_network_stats_impl() -> savvy::Result<()> {
    #[cfg(all(feature = "remote", not(target_family = "wasm")))]
    {
        terrio::http::reset_fetch_stats();
        Ok(())
    }
    #[cfg(target_family = "wasm")]
    {
        Ok(())
    }
    #[cfg(all(not(feature = "remote"), not(target_family = "wasm")))]
    {
        Err(remote_disabled())
    }
}

#[savvy]
pub fn tr_clear_http_cache_impl() -> savvy::Result<()> {
    #[cfg(all(feature = "remote", not(target_family = "wasm")))]
    {
        terrio::http::clear_cache();
        Ok(())
    }
    #[cfg(target_family = "wasm")]
    {
        Ok(())
    }
    #[cfg(all(not(feature = "remote"), not(target_family = "wasm")))]
    {
        Err(remote_disabled())
    }
}

#[savvy]
#[allow(unused_variables)]
pub fn tr_set_path_specific_option_impl(prefix: &str, key: &str, value: &str, clear: bool) -> savvy::Result<()> {
    #[cfg(all(feature = "remote", not(target_family = "wasm")))]
    {
        terrio::http::set_path_specific_option(prefix, key, if clear { None } else { Some(value) });
        Ok(())
    }
    #[cfg(target_family = "wasm")]
    {
        Ok(())
    }
    #[cfg(all(not(feature = "remote"), not(target_family = "wasm")))]
    {
        Err(remote_disabled())
    }
}

#[savvy]
#[allow(unused_variables)]
pub fn tr_get_path_specific_option_impl(path: &str, key: &str) -> savvy::Result<Sexp> {
    #[cfg(all(feature = "remote", not(target_family = "wasm")))]
    {
        let val = terrio::http::path_specific_option(path, key);
        let mut out = OwnedStringSexp::new(1)?;
        match val {
            Some(v) => out.set_elt(0, &v)?,
            None => out.set_na(0)?,
        }
        Ok(out.into())
    }
    #[cfg(target_family = "wasm")]
    {
        let mut out = OwnedStringSexp::new(1)?;
        out.set_na(0)?;
        Ok(out.into())
    }
    #[cfg(all(not(feature = "remote"), not(target_family = "wasm")))]
    {
        Err(remote_disabled())
    }
}

#[savvy]
#[allow(unused_variables)]
pub fn tr_clear_path_specific_options_impl(prefix: &str, has_prefix: bool) -> savvy::Result<()> {
    #[cfg(all(feature = "remote", not(target_family = "wasm")))]
    {
        terrio::http::clear_path_specific_options(if has_prefix { Some(prefix) } else { None });
        Ok(())
    }
    #[cfg(target_family = "wasm")]
    {
        Ok(())
    }
    #[cfg(all(not(feature = "remote"), not(target_family = "wasm")))]
    {
        Err(remote_disabled())
    }
}

#[savvy]
pub fn tr_redact_location_impl(path: &str) -> savvy::Result<Sexp> {
    let redacted = crate::adapter::redact_diagnostic_text(path);
    let mut out = OwnedStringSexp::new(1)?;
    out.set_elt(0, &redacted)?;
    Ok(out.into())
}

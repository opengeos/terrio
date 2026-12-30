// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Links from a written document (a virtual point cloud, a STAC item) to the local files it
//! describes, relative to its folder.

use crate::Result;
use std::path::{Component, Path, PathBuf};

/// Resolves the path of an output document by resolving its parent directory through the filesystem before
/// appending the file name, so symbolic links are resolved before any `..` components.
pub(crate) fn resolve_output(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    let Some(file_name) = abs.file_name() else {
        return resolve_existing_prefix(&abs);
    };
    let parent = abs.parent().unwrap_or(Path::new("."));
    Ok(resolve_existing_prefix(parent)?.join(file_name))
}

/// Canonicalizes `path`, or its deepest existing ancestor when trailing normal components do not
/// exist yet. Never lexically collapses `..` across symbolic links or missing directories.
fn resolve_existing_prefix(path: &Path) -> Result<PathBuf> {
    if let Ok(real) = std::fs::canonicalize(path) {
        return Ok(real);
    }
    let mut cur = path;
    let mut tail = Vec::new();
    while let Some(name) = cur.file_name() {
        let Some(parent) = cur.parent() else { break };
        tail.push(name.to_os_string());
        cur = parent;
        if let Ok(mut real) = std::fs::canonicalize(cur) {
            for part in tail.into_iter().rev() {
                real.push(part);
            }
            return Ok(real);
        }
    }
    Ok(path.to_path_buf())
}

/// `path` relative to `folder`, with `/` separators; `path` itself when they share no root (as on
/// two Windows drives). Both are resolved.
pub(crate) fn relative(path: &Path, folder: &Path) -> String {
    let (to, from): (Vec<_>, Vec<_>) = (path.components().collect(), folder.components().collect());
    let shared = to.iter().zip(&from).take_while(|(a, b)| same_name(a, b)).count();
    if shared == 0 {
        let s = path.to_string_lossy();
        if let Some(share) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{share}");
        }
        return s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
    }
    // QGIS resolves only the links that start with `./`, those that go up included.
    let mut parts = vec![".".to_string()];
    parts.extend(std::iter::repeat_n("..".to_string(), from.len() - shared));
    parts.extend(to[shared..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

/// Whether two path components name the same file: ignoring case on Windows.
fn same_name(a: &Component, b: &Component) -> bool {
    if cfg!(windows) { a.as_os_str().eq_ignore_ascii_case(b.as_os_str()) } else { a == b }
}

//! World files (`.wld`, `.pgw`-style): the georeferencing GDAL's PNG, JPEG and WebP drivers read
//! and write beside an image.

use super::common;
use crate::Result;
use crate::raster::Raster;
use std::path::Path;

/// The geotransform of a world file next to `path` (`.wld`, or `.pgw`-style).
pub(crate) fn read_world_file(path: &Path) -> Option<[f64; 6]> {
    if crate::config::sidecars_disabled() {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mut candidates = vec!["wld".to_string()];
    if let (Some(first), Some(last)) = (ext.chars().next(), ext.chars().last()) {
        candidates.push(format!("{first}{last}w"));
        candidates.push(format!("{ext}w"));
    }
    let text = candidates.iter().find_map(|e| std::fs::read_to_string(common::sibling(path, e)).ok())?;
    let v: Vec<f64> = text.split_whitespace().filter_map(|s| s.parse().ok()).collect();
    if v.len() < 6 {
        return None;
    }
    // World files give the centre of the top-left pixel.
    Some([v[4] - v[0] / 2.0 - v[2] / 2.0, v[0], v[2], v[5] - v[1] / 2.0 - v[3] / 2.0, v[1], v[3]])
}

/// Removes any world file (`.wld`) beside `path` after an image without a geotransform
/// (`georeferenced` false, `GEOREFERENCED=NO`) and without a CRS is written there: one an earlier
/// write left would georeference the new image. World files are named after the image's stem, so
/// `a.png` and `a.jpg` share `a.wld`: this also removes a sibling image's shared file.
/// A removal that fails reports an error after the image has been written.
pub(crate) fn remove_stale_world_file(r: &Raster, path: &Path, georeferenced: bool) -> Result<()> {
    if common::writes_georeferencing(r, georeferenced) {
        return Ok(());
    }
    match std::fs::remove_file(path.with_extension("wld")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Writes a world file (`.wld`) for a raster, unless it has neither a geotransform
/// (`georeferenced` false, `GEOREFERENCED=NO`) nor a CRS (see [`remove_stale_world_file`]).
pub(crate) fn write_world_file(r: &Raster, path: &Path, georeferenced: bool) -> Result<()> {
    if !common::writes_georeferencing(r, georeferenced) {
        return Ok(());
    }
    let (dx, dy) = (r.cell_size_x, -r.cell_size_y);
    let text = format!("{dx}\n0\n0\n{dy}\n{}\n{}\n", r.x_min + dx / 2.0, r.y_max() + dy / 2.0);
    common::write_replacing(path.with_extension("wld"), text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_world_file_handles_non_ascii_and_empty_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("map.é");
        std::fs::write(&img, b"").unwrap();
        assert_eq!(read_world_file(&img), None);
        let img2 = dir.path().join("map.图");
        std::fs::write(&img2, b"").unwrap();
        assert_eq!(read_world_file(&img2), None);
        // Empty extension still resolves a sibling `.wld` file.
        let empty_ext = dir.path().join("emptyext.");
        std::fs::write(&empty_ext, b"").unwrap();
        std::fs::write(dir.path().join("emptyext.wld"), "1.0\n0.0\n0.0\n-1.0\n10.5\n20.5\n").unwrap();
        assert_eq!(read_world_file(&empty_ext), Some([10.0, 1.0, 0.0, 21.0, 0.0, -1.0]));
    }
}

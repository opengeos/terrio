//! Where a raster is written as a Zarr store: its files are named, created and removed here.

use super::super::zarr_store;
use crate::{Result, memfs};
use std::path::{Path, PathBuf};

/// A file or directory of a store being written, on disk or in memory.
#[derive(Debug)]
pub(super) struct Destination(PathBuf);

impl Destination {
    pub(super) fn new(path: &Path) -> Self {
        Self(path.to_path_buf())
    }

    /// The place `rel` (`/`-separated) below this one.
    pub(super) fn join(&self, rel: &str) -> Self {
        Self(rel.split('/').fold(self.0.clone(), |path, name| path.join(name)))
    }

    /// The name of the array of a raster written to this store: the store's stem, or `data`.
    pub(super) fn array_name(&self) -> String {
        // `...zarr` has the stem `..`, and `..zarr` the stem `.`: arrays outside the store, or the store itself.
        let stem = self.0.file_stem().and_then(|s| s.to_str()).filter(|s| !matches!(*s, "." | ".."));
        stem.unwrap_or("data").to_string()
    }

    /// The name messages give it.
    pub(super) fn shown(&self) -> String {
        self.0.display().to_string()
    }

    pub(super) fn exists(&self) -> bool {
        memfs::exists(&self.0)
    }

    pub(super) fn create_dir(&self) -> Result<()> {
        Ok(memfs::create_dir_all(&self.0)?)
    }

    /// Creates the directory a file is in.
    pub(super) fn create_parent(&self) -> Result<()> {
        self.0.parent().map_or(Ok(()), |parent| Ok(memfs::create_dir_all(parent)?))
    }

    pub(super) fn write(&self, bytes: Vec<u8>) -> Result<()> {
        Ok(memfs::write(&self.0, bytes)?)
    }

    /// Writes a metadata document.
    pub(super) fn write_document(&self, doc: &serde_json::Value) -> Result<()> {
        self.write(serde_json::to_string_pretty(doc).unwrap_or_default().into_bytes())
    }

    /// Removes a chunk's file if there is one, so that readers give the fill value it holds.
    pub(super) fn remove_file(&self) -> Result<()> {
        if memfs::is_virtual(&self.0) {
            memfs::remove_file(&self.0);
            return Ok(());
        }
        match std::fs::remove_file(&self.0) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Removes the directory and what it holds.
    pub(super) fn remove_all(&self) -> Result<()> {
        Ok(memfs::remove_dir_all(&self.0)?)
    }

    /// The array or group there, to read.
    pub(super) fn reader(&self) -> zarr_store::Node {
        zarr_store::Node::local(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use crate::raster::{DataType, Raster, RasterConfig, RasterData};
    use crate::{RasterDataset, RasterWriteOptions, ZarrWriter};

    /// A store named with dots only before its extension keeps its array in it, beside its metadata, written
    /// whole or by blocks, with overviews or not, and reads back.
    #[test]
    fn a_store_named_with_dots_writes_nothing_beside_it() {
        let config = RasterConfig { cols: 70, rows: 50, bands: 1, data_type: DataType::U16, ..Default::default() };
        let values = RasterData::U16((0..3500).collect());
        let source = RasterDataset::new(Raster::from_data_native(config, values.clone()).unwrap(), false);
        for (name, format) in ["...zarr", "..zarr"].into_iter().flat_map(|n| [(n, "ZARR_V2"), (n, "ZARR_V3")]) {
            for overviews in ["NONE", "2"] {
                for blocks in [false, true] {
                    let what = format!("{name} {format} {overviews} {blocks}");
                    let co = [("FORMAT", format), ("OVERVIEW_LEVELS", overviews)];
                    let options = RasterWriteOptions {
                        creation_options: co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                        ..Default::default()
                    };
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join(name);
                    let path = path.to_str().unwrap();
                    if blocks {
                        let writer = ZarrWriter::create(path, &source, &options).unwrap();
                        writer.write_block([0, 0, 0], [1, 50, 70], &values).unwrap();
                        writer.finish().unwrap();
                    } else {
                        crate::write_raster_dataset(&source, path, &options).unwrap();
                    }
                    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "{what}");
                    assert!(std::path::Path::new(path).join("data").is_dir(), "{what}");
                    let read = crate::open_raster(path).unwrap();
                    assert!(matches!((&read.raster.data, &values), (RasterData::U16(a), RasterData::U16(b)) if a == b), "{what}");
                }
            }
        }
    }
}

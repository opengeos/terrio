//! Lazy ERDAS Imagine (`.img`, HFA) window reads, `.ige` spill files, internal / `.rrd` / `.aux`
//! / `.ovr` overviews, and pixel-type / georeferencing parity with GDAL 3.13.3.

use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use terrio::formats::RasterDriver;
use terrio::ops::Resampling;
use terrio::ops::overview::{OverviewOptions, add_overviews};
use terrio::{DataType, LazyRaster, RasterDataset, ResampledReadOptions, Window, WindowOptions};
use wbraster::raster::RasterData;

/// Minimal pure-Rust HFA file builder for deterministic unit/integration tests without GDAL.
struct HfaBuilder {
    buf: Vec<u8>,
    root_children: Vec<u32>,
}

struct BuiltLayer {
    node_off: u32,
    children: Vec<u32>,
}

impl HfaBuilder {
    fn new() -> Self {
        let mut buf = vec![0u8; 256];
        buf[..15].copy_from_slice(b"EHFA_HEADER_TAG");
        buf[16..20].copy_from_slice(&32u32.to_le_bytes());
        // Header at 32: root node at 100.
        buf[40..44].copy_from_slice(&100u32.to_le_bytes());
        // Root node at 100..220.
        buf[188..192].copy_from_slice(b"root");
        Self { buf, root_children: Vec::new() }
    }

    fn alloc(&mut self, bytes: &[u8]) -> u32 {
        let off = self.buf.len() as u32;
        self.buf.extend_from_slice(bytes);
        off
    }

    fn alloc_node(&mut self, name: &str, kind: &str, data: u32, data_size: u32) -> u32 {
        let mut node = [0u8; 120];
        node[16..20].copy_from_slice(&data.to_le_bytes());
        node[20..24].copy_from_slice(&data_size.to_le_bytes());
        let nb = name.as_bytes();
        node[24..24 + nb.len().min(63)].copy_from_slice(&nb[..nb.len().min(63)]);
        let kb = kind.as_bytes();
        node[88..88 + kb.len().min(31)].copy_from_slice(&kb[..kb.len().min(31)]);
        self.alloc(&node)
    }

    fn link_children(&mut self, parent: u32, children: &[u32]) {
        if let Some(&first) = children.first() {
            let p = parent as usize;
            self.buf[p + 12..p + 16].copy_from_slice(&first.to_le_bytes());
            for pair in children.windows(2) {
                let cur = pair[0] as usize;
                self.buf[cur..cur + 4].copy_from_slice(&pair[1].to_le_bytes());
            }
        }
    }

    fn add_edms_state(&mut self, blocks: &[(Vec<u8>, bool, bool)]) -> u32 {
        let mut offs = Vec::with_capacity(blocks.len());
        for (bytes, valid, compressed) in blocks {
            let off = if *valid { self.alloc(bytes) } else { 0 };
            offs.push((off, bytes.len() as u32, *valid, *compressed));
        }
        let n = blocks.len() as u32;
        let mut dms = vec![0u8; 22 + blocks.len() * 14];
        dms[0..4].copy_from_slice(&n.to_le_bytes());
        dms[14..18].copy_from_slice(&n.to_le_bytes());
        for (k, (off, len, valid, comp)) in offs.into_iter().enumerate() {
            let e = 22 + 14 * k;
            dms[e + 2..e + 6].copy_from_slice(&off.to_le_bytes());
            dms[e + 6..e + 10].copy_from_slice(&len.to_le_bytes());
            dms[e + 10..e + 12].copy_from_slice(&(u16::from(valid)).to_le_bytes());
            dms[e + 12..e + 14].copy_from_slice(&(u16::from(comp)).to_le_bytes());
        }
        let d = self.alloc(&dms);
        self.alloc_node("RasterDMS", "Edms_State", d, dms.len() as u32)
    }

    fn add_external_dms(&mut self, ige_name: &str, lh: u64, ld: u64, stack_count: u32, stack_idx: u32) -> u32 {
        let mut fname = ige_name.as_bytes().to_vec();
        fname.push(0);
        let mut data = Vec::new();
        data.extend((fname.len() as u32).to_le_bytes());
        data.extend(8u32.to_le_bytes());
        data.extend(&fname);
        data.extend(lh.to_le_bytes());
        data.extend(ld.to_le_bytes());
        data.extend(stack_count.to_le_bytes());
        data.extend(stack_idx.to_le_bytes());
        let d = self.alloc(&data);
        self.alloc_node("ExternalRasterDMS", "ImgExternalRaster", d, data.len() as u32)
    }

    fn add_nodata_f64(&mut self, value: f64) -> u32 {
        let mut data = vec![0u8; 28];
        data[0..4].copy_from_slice(&1u32.to_le_bytes());
        data[16..18].copy_from_slice(&10u16.to_le_bytes()); // EPT_f64
        data[20..28].copy_from_slice(&value.to_le_bytes());
        let d = self.alloc(&data);
        self.alloc_node("Eimg_NonInitializedValue", "Eimg_NonInitializedValue", d, data.len() as u32)
    }

    fn add_map_info(&mut self, ulx: f64, uly: f64, lrx: f64, lry: f64, pw: f64, ph: f64) -> u32 {
        let pname = b"TestProj\0";
        let mut data = Vec::new();
        data.extend((pname.len() as u32).to_le_bytes());
        data.extend(8u32.to_le_bytes());
        data.extend(pname);
        // UL coordinate (8-byte ptr + 16-byte xy)
        data.extend([0u8; 8]);
        data.extend(ulx.to_le_bytes());
        data.extend(uly.to_le_bytes());
        // LR coordinate (8-byte ptr + 16-byte xy)
        data.extend([0u8; 8]);
        data.extend(lrx.to_le_bytes());
        data.extend(lry.to_le_bytes());
        // Pixel size (8-byte ptr + 16-byte wh)
        data.extend([0u8; 8]);
        data.extend(pw.to_le_bytes());
        data.extend(ph.to_le_bytes());
        let d = self.alloc(&data);
        self.alloc_node("Map_Info", "Eprj_MapInfo", d, data.len() as u32)
    }

    fn add_projection_x(&mut self, wkt: &str) -> u32 {
        let mut data = b"PE_COORDSYS\0".to_vec();
        data.extend_from_slice(wkt.as_bytes());
        data.push(0);
        let d = self.alloc(&data);
        self.alloc_node("ProjectionX", "Eprj_MapProjection842", d, data.len() as u32)
    }

    fn add_rrd_names_list(&mut self, entries: &[&str]) -> u32 {
        let alg = b"IMAGINE 2X2 Resampling\0";
        let mut data = Vec::new();
        data.extend((alg.len() as u32).to_le_bytes());
        data.extend(0u32.to_le_bytes());
        data.extend(alg);
        data.extend((entries.len() as u32).to_le_bytes());
        data.extend(0u32.to_le_bytes());
        for entry in entries {
            let mut s = entry.as_bytes().to_vec();
            s.push(0);
            data.extend((s.len() as u32).to_le_bytes());
            data.extend(0u32.to_le_bytes());
            data.extend(&s);
        }
        let d = self.alloc(&data);
        self.alloc_node("RRDNamesList", "Eimg_RRDNamesList", d, data.len() as u32)
    }

    fn add_layer_node(&mut self, name: &str, kind: &str, size: (u32, u32), ept: u16, block: (u32, u32)) -> BuiltLayer {
        let mut data = [0u8; 20];
        data[0..4].copy_from_slice(&size.0.to_le_bytes());
        data[4..8].copy_from_slice(&size.1.to_le_bytes());
        data[8..10].copy_from_slice(&1u16.to_le_bytes());
        data[10..12].copy_from_slice(&ept.to_le_bytes());
        data[12..16].copy_from_slice(&block.0.to_le_bytes());
        data[16..20].copy_from_slice(&block.1.to_le_bytes());
        let d = self.alloc(&data);
        let node_off = self.alloc_node(name, kind, d, 20);
        BuiltLayer { node_off, children: Vec::new() }
    }

    fn add_empty_layer_node(&mut self, name: &str) -> BuiltLayer {
        let node_off = self.alloc_node(name, "Eimg_Layer", 0, 0);
        BuiltLayer { node_off, children: Vec::new() }
    }

    fn finish_layer(&mut self, layer: BuiltLayer, attach_to_root: bool) -> u32 {
        self.link_children(layer.node_off, &layer.children);
        if attach_to_root {
            self.root_children.push(layer.node_off);
        }
        layer.node_off
    }

    fn finish(mut self) -> Vec<u8> {
        let children = self.root_children.clone();
        self.link_children(100, &children);
        self.buf
    }
}

#[cfg(target_os = "linux")]
fn proc_status_kib(key: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn current_rss_kib() -> Option<u64> {
    proc_status_kib("VmRSS:")
}

#[test]
fn large_over_2gib_sparse_ige_reads_window_under_64_mib() {
    // 25,000 x 25,000 Float32 = 2,500,000,000 bytes (> 2 GiB!), 64x64 blocks (391 x 391 blocks).
    let cols = 25_000u32;
    let rows = 25_000u32;
    let bw = 64u32;
    let bh = 64u32;
    let across = cols.div_ceil(bw) as u64;
    let down = rows.div_ceil(bh) as u64;
    let row_bytes = across.div_ceil(8);
    let bitmap_bytes = down * row_bytes;
    let header_off = 49u64;
    let data_off = header_off + 20 + bitmap_bytes;
    let block_bytes = u64::from(bw) * u64::from(bh) * 4;
    let total_ige_len = data_off + across * down * block_bytes;
    assert!(total_ige_len > 2u64 << 30, "test file must exceed 2 GiB, got {total_ige_len}");

    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("huge.img");
    let ige_path = dir.path().join("huge.ige");

    // Build sparse .ige file with valid-flags bitmap: only blocks (0, 0) and (313, 313) valid!
    {
        let mut f = std::fs::File::create(&ige_path).unwrap();
        let mut hdr = vec![0u8; header_off as usize];
        hdr[..26].copy_from_slice(b"ERDAS_IMG_EXTERNAL_RASTER\0");
        hdr[26] = 1;
        hdr[27..31].copy_from_slice(&1u32.to_le_bytes());
        hdr[31..35].copy_from_slice(&cols.to_le_bytes());
        hdr[35..39].copy_from_slice(&rows.to_le_bytes());
        hdr[39..43].copy_from_slice(&bw.to_le_bytes());
        hdr[43..47].copy_from_slice(&bh.to_le_bytes());
        hdr[47..49].copy_from_slice(&3u16.to_le_bytes());
        f.write_all(&hdr).unwrap();

        let mut layer_hdr = [0u8; 20];
        layer_hdr[0..8].copy_from_slice(&1u64.to_le_bytes());
        layer_hdr[8..12].copy_from_slice(&(down as u32).to_le_bytes());
        layer_hdr[12..16].copy_from_slice(&(across as u32).to_le_bytes());
        layer_hdr[18..20].copy_from_slice(&3u16.to_le_bytes());
        f.write_all(&layer_hdr).unwrap();

        let mut bitmap = vec![0u8; bitmap_bytes as usize];
        // Mark block (0, 0) and block (313, 313) valid.
        bitmap[0] |= 1;
        bitmap[(313 * row_bytes + (313 >> 3)) as usize] |= 1 << (313 & 7);
        f.write_all(&bitmap).unwrap();

        // Write block (0, 0) filled with 123.5f32.
        let blk0: Vec<u8> = std::iter::repeat_n(123.5f32.to_le_bytes(), (bw * bh) as usize).flatten().collect();
        f.seek(SeekFrom::Start(data_off)).unwrap();
        f.write_all(&blk0).unwrap();

        // Write block (313, 313) filled with 456.25f32 (pixel x=20032, y=20032).
        let blk_far: Vec<u8> = std::iter::repeat_n(456.25f32.to_le_bytes(), (bw * bh) as usize).flatten().collect();
        let far_k = 313 * across + 313;
        f.seek(SeekFrom::Start(data_off + far_k * block_bytes)).unwrap();
        f.write_all(&blk_far).unwrap();

        // Set logical length > 2 GiB (sparse on filesystem!).
        f.set_len(total_ige_len).unwrap();
    }

    // Build small .img header referencing huge.ige.
    let mut b = HfaBuilder::new();
    let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (cols, rows), 9, (bw, bh));
    let ext = b.add_external_dms("huge.ige", header_off, data_off, 1, 0);
    let nd = b.add_nodata_f64(-9999.0);
    let mi = b.add_map_info(15.0, 25000.0 * 30.0 - 15.0, 25000.0 * 30.0 - 15.0, 15.0, 30.0, 30.0);
    layer.children.extend([ext, nd, mi]);
    b.finish_layer(layer, true);
    std::fs::write(&img_path, b.finish()).unwrap();

    #[cfg(target_os = "linux")]
    let rss_before = current_rss_kib();

    let mut lazy = LazyRaster::open(img_path.to_str().unwrap()).unwrap();
    assert!(lazy.is_lazy());
    assert!(lazy.reads_by_window());
    assert_eq!(lazy.driver(), RasterDriver::HFA);
    assert_eq!((lazy.width(), lazy.height()), (25_000, 25_000));
    assert_eq!(lazy.block_size(), Some((64, 64)));
    assert_eq!(lazy.nodata(), Some(-9999.0));
    assert_eq!(lazy.file_list().unwrap().len(), 2);

    // Read a 512x512 window covering block (313, 313) at (20032, 20032) plus unallocated neighbours!
    let win = lazy.read_window(Window::new(20_000, 20_000, 512, 512), &WindowOptions::default()).unwrap();
    let RasterData::F32(vals) = &win.raster.data else { panic!("expected F32") };
    assert_eq!(vals.len(), 512 * 512);
    // Pixel (20000, 20000) is in unallocated block (312, 312) -> nodata (-9999.0).
    assert_eq!(vals[0], -9999.0);
    // Pixel (20032, 20032) -> window offset (32, 32) is in block (313, 313) -> 456.25!
    assert_eq!(vals[32 * 512 + 32], 456.25);
    assert_eq!(vals[95 * 512 + 95], 456.25);
    // Pixel (20096, 20032) -> window offset (96, 32) is in unallocated block (314, 313) -> -9999.0.
    assert_eq!(vals[32 * 512 + 96], -9999.0);

    // Also read a 512x512 window at (0, 0).
    let win0 = lazy.read_window(Window::new(0, 0, 512, 512), &WindowOptions::default()).unwrap();
    let RasterData::F32(vals0) = &win0.raster.data else { panic!("expected F32") };
    assert_eq!(vals0[0], 123.5);
    assert_eq!(vals0[63 * 512 + 63], 123.5);
    assert_eq!(vals0[64], -9999.0);

    #[cfg(target_os = "linux")]
    if let (Some(before), Some(after)) = (rss_before, current_rss_kib()) {
        let delta_kib = after.saturating_sub(before);
        let hwm_kib = proc_status_kib("VmHWM:").unwrap_or(after);
        eprintln!("2.5 GiB sparse .ige: RSS before={before} KiB, after={after} KiB, delta={delta_kib} KiB, VmHWM={hwm_kib} KiB");
        assert!(delta_kib < 64 * 1024, "512x512 window of >2 GiB HFA grew RSS by {delta_kib} KiB (limit 64 MiB)");
    }
}

#[test]
fn internal_rrd_and_ovr_overviews_and_order_match_gdal() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Internal overviews listed in RRDNamesList order [4, 2] (non-descending order preserved!).
    let int_path = dir.path().join("internal.img");
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 9, (8, 8));
        let blk_base: Vec<u8> = (0..64u32).flat_map(|v| (v as f32).to_le_bytes()).collect();
        let dms = b.add_edms_state(&vec![(blk_base, true, false); 4]);

        let mut ov2 = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 9, (8, 8));
        let blk2: Vec<u8> = (0..64u32).flat_map(|_| 22.5f32.to_le_bytes()).collect();
        let dms2 = b.add_edms_state(&[(blk2, true, false)]);
        ov2.children.push(dms2);
        let ov2_off = b.finish_layer(ov2, false);

        let mut ov4 = b.add_layer_node("_ss_4_", "Eimg_Layer_SubSample", (4, 4), 9, (4, 4));
        let blk4: Vec<u8> = (0..16u32).flat_map(|_| 44.25f32.to_le_bytes()).collect();
        let dms4 = b.add_edms_state(&[(blk4, true, false)]);
        ov4.children.push(dms4);
        let ov4_off = b.finish_layer(ov4, false);

        // RRDNamesList intentionally orders _ss_4_ before _ss_2_, while children have _ss_2_ first.
        let rrd_list = b.add_rrd_names_list(&["internal.img(:Layer_1:_ss_4_)", "internal.img(:Layer_1:_ss_2_)"]);
        base.children.extend([dms, ov2_off, ov4_off, rrd_list]);
        b.finish_layer(base, true);
        std::fs::write(&int_path, b.finish()).unwrap();
    }

    let mut lazy = LazyRaster::open(int_path.to_str().unwrap()).unwrap();
    assert!(lazy.is_lazy());
    assert_eq!(lazy.overviews(), vec![(4, 4), (8, 8)]);
    let d0 = lazy.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(d0.raster.data.to_f64_vec(), vec![44.25; 16]);
    let d1 = lazy.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(1) }).unwrap();
    assert_eq!(d1.raster.data.to_f64_vec(), vec![22.5; 64]);

    // Shared handle retains lazy windows and overviews.
    let mut shared = lazy.shared();
    assert!(shared.is_lazy());
    assert_eq!(shared.overviews(), vec![(4, 4), (8, 8)]);
    let ds_shared = shared.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ds_shared.raster.data.to_f64_vec(), vec![44.25; 16]);

    // Same file opened from memory bytes keeps internal overviews lazily!
    let mut mem = terrio::memory::open_raster_lazy_bytes(std::fs::read(&int_path).unwrap(), "internal.img").unwrap();
    assert!(mem.is_lazy());
    assert_eq!(mem.overviews(), vec![(4, 4), (8, 8)]);
    let dm = mem.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(dm.raster.data.to_f64_vec(), vec![44.25; 16]);

    // 2. External .rrd sidecar (including renamed .img + .rrd pair!).
    let rrd_img_orig = dir.path().join("orig.img");
    let rrd_sidecar_orig = dir.path().join("orig.rrd");
    {
        let mut r = HfaBuilder::new();
        let mut l1 = r.add_empty_layer_node("Layer_1");
        let mut ov2 = r.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 9, (8, 8));
        let blk2: Vec<u8> = (0..64u32).flat_map(|_| 77.5f32.to_le_bytes()).collect();
        let dms2 = r.add_edms_state(&[(blk2, true, false)]);
        ov2.children.push(dms2);
        let ov2_off = r.finish_layer(ov2, false);
        l1.children.push(ov2_off);
        r.finish_layer(l1, true);
        std::fs::write(&rrd_sidecar_orig, r.finish()).unwrap();

        let mut m = HfaBuilder::new();
        let mut base = m.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 9, (8, 8));
        let blk: Vec<u8> = (0..64u32).flat_map(|_| 1.0f32.to_le_bytes()).collect();
        let dms = m.add_edms_state(&vec![(blk, true, false); 4]);
        let rrd_list = m.add_rrd_names_list(&["orig.rrd(:Layer_1:_ss_2_)"]);
        base.children.extend([dms, rrd_list]);
        m.finish_layer(base, true);
        std::fs::write(&rrd_img_orig, m.finish()).unwrap();
    }
    let renamed_img = dir.path().join("renamed.img");
    let renamed_rrd = dir.path().join("renamed.rrd");
    std::fs::rename(&rrd_img_orig, &renamed_img).unwrap();
    std::fs::rename(&rrd_sidecar_orig, &renamed_rrd).unwrap();

    let mut lazy_rrd = LazyRaster::open(renamed_img.to_str().unwrap()).unwrap();
    assert!(lazy_rrd.is_lazy());
    assert_eq!(lazy_rrd.overviews(), vec![(8, 8)]);
    let ov_rrd = lazy_rrd.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov_rrd.raster.data.to_f64_vec(), vec![77.5; 64]);

    // 3. External .ovr GeoTIFF sidecar!
    let ovr_img = dir.path().join("with_ovr.img");
    {
        let mut m = HfaBuilder::new();
        let mut base = m.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 9, (8, 8));
        let blk: Vec<u8> = (0..64u32).flat_map(|_| 5.0f32.to_le_bytes()).collect();
        let dms = m.add_edms_state(&vec![(blk, true, false); 4]);
        base.children.push(dms);
        m.finish_layer(base, true);
        std::fs::write(&ovr_img, m.finish()).unwrap();
    }
    // Create a matching GeoTIFF .ovr with terrio's own GeoTIFF writer + overviews.
    let ovr_path = dir.path().join("with_ovr.img.ovr");
    let cfg = wbraster::RasterConfig { cols: 8, rows: 8, bands: 1, data_type: DataType::F32, ..Default::default() };
    let ovr_raster = wbraster::Raster::from_data_native(cfg, RasterData::F32(vec![99.5; 64])).unwrap();
    terrio::write_raster(
        &ovr_raster,
        ovr_path.to_str().unwrap(),
        &terrio::RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() },
    )
    .unwrap();
    add_overviews(ovr_path.to_str().unwrap(), &OverviewOptions { levels: vec![2], resampling: Resampling::Nearest, ..Default::default() })
        .unwrap();

    let mut lazy_ovr = LazyRaster::open(ovr_img.to_str().unwrap()).unwrap();
    assert!(lazy_ovr.is_lazy());
    assert_eq!(lazy_ovr.overviews(), vec![(8, 8), (4, 4)]);
    let ov0 = lazy_ovr.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov0.raster.data.to_f64_vec(), vec![99.5; 64]);
    let ov1 = lazy_ovr.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(1) }).unwrap();
    assert_eq!(ov1.raster.data.to_f64_vec(), vec![99.5; 16]);

    // Resampled read automatically uses the overview!
    let resampled = lazy_ovr
        .read_resampled(&ResampledReadOptions {
            window: Some((0.0, 0.0, 16.0, 16.0)),
            size: (4, 4),
            bands: vec![1],
            resampling: Resampling::Nearest,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(resampled.raster.data.to_f64_vec(), vec![99.5; 16]);
}

#[test]
fn respects_allowed_drivers_and_declared_limits() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("policy.img");
    let mut b = HfaBuilder::new();
    let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (100, 100), 9, (64, 64));
    let dms = b.add_edms_state(&vec![(vec![], false, false); 4]);
    layer.children.push(dms);
    b.finish_layer(layer, true);
    std::fs::write(&p, b.finish()).unwrap();
    let ps = p.to_str().unwrap();

    // Disallowing HFA refuses LazyRaster::open and memory::open_raster_lazy_bytes.
    let scope = HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()))]);
    terrio::config::push_scope(scope);
    let err = LazyRaster::open(ps).unwrap_err();
    assert!(err.to_string().contains("HFA"), "{err}");
    let err_mem = terrio::memory::open_raster_lazy_bytes(std::fs::read(&p).unwrap(), "policy.img").unwrap_err();
    assert!(err_mem.to_string().contains("HFA"), "{err_mem}");
    terrio::config::pop_scope();

    // TERRIO_MAX_DECLARED_BYTES refuses 100x100x4 = 40,000 bytes when limit is 39,999.
    let scope = HashMap::from([("TERRIO_MAX_DECLARED_BYTES".to_string(), Some("39999".to_string()))]);
    terrio::config::push_scope(scope);
    let err = LazyRaster::open(ps).unwrap_err();
    assert!(err.is_resource_refusal(), "{err:?}");
    terrio::config::pop_scope();

    let scope = HashMap::from([("TERRIO_MAX_DECLARED_BYTES".to_string(), Some("40000".to_string()))]);
    terrio::config::push_scope(scope);
    assert!(LazyRaster::open(ps).unwrap().is_lazy());
    terrio::config::pop_scope();
}

#[test]
fn sub_byte_and_complex_types_and_projection_x() {
    let dir = tempfile::tempdir().unwrap();

    // 1-bit, 2-bit, 4-bit uncompressed + NBITS metadata.
    for (ept, nbits, expected_row) in [
        (0u16, 1u16, vec![0u8, 1, 0, 0, 1, 1, 0, 1]),    // 0xB2 LSB-first
        (1u16, 2u16, vec![2u8, 0, 3, 2, 0, 3, 1, 1]),    // 0xB2, 0x5C LSB-first
        (2u16, 4u16, vec![2u8, 11, 12, 5, 5, 14, 9, 3]), // 0xB2, 0x5C, 0xE5, 0x39 LSB-first
    ] {
        let p = dir.path().join(format!("sub_{nbits}.img"));
        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (8, 1), ept, (8, 1));
        let dms = b.add_edms_state(&[(vec![0xB2, 0x5C, 0xE5, 0x39], true, false)]);
        let wkt = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#;
        let px = b.add_projection_x(wkt);
        layer.children.extend([dms, px]);
        b.finish_layer(layer, true);
        std::fs::write(&p, b.finish()).unwrap();

        let mut lazy = LazyRaster::open(p.to_str().unwrap()).unwrap();
        assert!(lazy.is_lazy());
        assert_eq!(lazy.crs().epsg, Some(4326));
        assert_eq!(lazy.sample_bits(), Some(nbits));
        assert_eq!(lazy.band_metadata_item(1, "NBITS", "IMAGE_STRUCTURE").as_deref(), Some(nbits.to_string().as_str()));
        let ds = lazy.read().unwrap();
        assert_eq!(
            ds.metadata_domains
                .iter()
                .find(|(b, name, _)| *b == Some(0) && name == "IMAGE_STRUCTURE")
                .and_then(|(_, _, items)| items.iter().find(|(k, _)| k == "NBITS"))
                .map(|(_, v)| v.as_str()),
            Some(nbits.to_string().as_str())
        );
        let RasterData::U8(v) = ds.raster.data else { panic!("expected U8") };
        assert_eq!(v, expected_row, "nbits={nbits}");
    }

    // Complex CFloat32 (ept=11) with one valid block and one unallocated block.
    let pc = dir.path().join("cplx.img");
    let mut b = HfaBuilder::new();
    let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (4, 2), 11, (2, 2));
    let mut blk = Vec::new();
    for k in 0..4 {
        blk.extend((k as f32 + 1.5).to_le_bytes()); // real
        blk.extend((-(k as f32) - 0.5).to_le_bytes()); // imag
    }
    let dms = b.add_edms_state(&[(blk, true, false), (vec![], false, false)]);
    let nd = b.add_nodata_f64(-999.5);
    layer.children.extend([dms, nd]);
    b.finish_layer(layer, true);
    std::fs::write(&pc, b.finish()).unwrap();

    let mut lazy = LazyRaster::open(pc.to_str().unwrap()).unwrap();
    assert!(lazy.is_lazy());
    assert!(lazy.is_complex());
    assert_eq!(lazy.band_count(), 2);
    assert_eq!(lazy.data_type(), DataType::F32);
    let ds = lazy.read().unwrap();
    assert!(ds.complex);
    let RasterData::F32(v) = ds.raster.data else { panic!("expected F32") };
    // Band 1 (real): row 0 = [1.5, 2.5, -999.5, -999.5], row 1 = [3.5, 4.5, -999.5, -999.5].
    // Band 2 (imag): row 0 = [-0.5, -1.5, 0.0, 0.0], row 1 = [-2.5, -3.5, 0.0, 0.0].
    assert_eq!(v, vec![1.5, 2.5, -999.5, -999.5, 3.5, 4.5, -999.5, -999.5, -0.5, -1.5, 0.0, 0.0, -2.5, -3.5, 0.0, 0.0]);
}

/// Live parity check against a GDAL 3.13.3 generated corpus (set `TERRIO_HFA_GDAL_CORPUS` to the
/// directory containing `manifest.json`).
#[test]
fn matches_live_gdal_313_corpus() {
    let Ok(corpus_dir) = std::env::var("TERRIO_HFA_GDAL_CORPUS") else {
        return;
    };
    let manifest_text = std::fs::read_to_string(Path::new(&corpus_dir).join("manifest.json")).unwrap();
    let entries: Vec<serde_json::Value> = serde_json::from_str(&manifest_text).unwrap();
    assert!(!entries.is_empty());

    let assert_data_eq = |got: &RasterData, expected_bytes: &[u8], label: &str| match got {
        RasterData::U8(v) => assert_eq!(v.as_slice(), expected_bytes, "{label}"),
        RasterData::I8(v) => {
            let exp: Vec<i8> = expected_bytes.iter().map(|&b| b as i8).collect();
            assert_eq!(v, &exp, "{label}");
        }
        RasterData::U16(v) => {
            let exp: Vec<u16> = expected_bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
            assert_eq!(v, &exp, "{label}");
        }
        RasterData::I16(v) => {
            let exp: Vec<i16> = expected_bytes.as_chunks::<2>().0.iter().copied().map(i16::from_le_bytes).collect();
            assert_eq!(v, &exp, "{label}");
        }
        RasterData::U32(v) => {
            let exp: Vec<u32> = expected_bytes.as_chunks::<4>().0.iter().copied().map(u32::from_le_bytes).collect();
            assert_eq!(v, &exp, "{label}");
        }
        RasterData::I32(v) => {
            let exp: Vec<i32> = expected_bytes.as_chunks::<4>().0.iter().copied().map(i32::from_le_bytes).collect();
            assert_eq!(v, &exp, "{label}");
        }
        RasterData::F32(v) => {
            let exp: Vec<f32> = expected_bytes.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect();
            assert_eq!(v.len(), exp.len(), "{label} len");
            for (i, (&a, &b)) in v.iter().zip(&exp).enumerate() {
                if a.is_nan() && b.is_nan() {
                    continue;
                }
                assert_eq!(a.to_bits(), b.to_bits(), "{label} pixel {i}: got {a} vs expected {b}");
            }
        }
        RasterData::F64(v) => {
            let exp: Vec<f64> = expected_bytes.as_chunks::<8>().0.iter().copied().map(f64::from_le_bytes).collect();
            assert_eq!(v.len(), exp.len(), "{label} len");
            for (i, (&a, &b)) in v.iter().zip(&exp).enumerate() {
                if a.is_nan() && b.is_nan() {
                    continue;
                }
                assert_eq!(a.to_bits(), b.to_bits(), "{label} pixel {i}: got {a} vs expected {b}");
            }
        }
        _ => panic!("unexpected data type for {label}"),
    };

    for entry in &entries {
        let name = entry["name"].as_str().unwrap();
        let path = entry["path"].as_str().unwrap();
        let exp_w = entry["width"].as_u64().unwrap() as usize;
        let exp_h = entry["height"].as_u64().unwrap() as usize;
        let exp_bands = entry["bands"].as_u64().unwrap() as usize;
        let exp_complex = entry["complex"].as_bool().unwrap();
        let exp_comp_bands = if exp_complex { exp_bands * 2 } else { exp_bands };

        #[cfg(target_os = "linux")]
        let rss_before = if name == "huge_2_5gb" { current_rss_kib() } else { None };

        let mut lazy = LazyRaster::open(path).unwrap_or_else(|e| panic!("{name}: open failed: {e}"));
        assert!(lazy.is_lazy(), "{name}: expected is_lazy() == true");
        assert!(lazy.reads_by_window(), "{name}: expected reads_by_window() == true");
        assert_eq!(lazy.driver(), RasterDriver::HFA, "{name}");
        assert_eq!((lazy.width(), lazy.height()), (exp_w, exp_h), "{name}: dims");
        assert_eq!(lazy.is_complex(), exp_complex, "{name}: complex");
        assert_eq!(lazy.band_count(), exp_comp_bands, "{name}: bands");

        let exp_blk = (entry["block"][0].as_u64().unwrap() as usize, entry["block"][1].as_u64().unwrap() as usize);
        assert_eq!(lazy.block_size(), Some(exp_blk), "{name}: block_size");

        // Geotransform
        if let Some(gt_arr) = entry["gt"].as_array() {
            assert!(lazy.geotransform_present(), "{name}: geotransform_present");
            let got_gt = lazy.geo_transform();
            for i in 0..6 {
                let exp = gt_arr[i].as_f64().unwrap();
                assert!((got_gt[i] - exp).abs() <= 1e-8 * exp.abs().max(1.0), "{name}: gt[{i}] got={} exp={exp}", got_gt[i]);
            }
        } else {
            assert!(!lazy.geotransform_present(), "{name}: expected unreferenced");
        }

        // CRS EPSG
        if let Some(epsg) = entry["epsg"].as_u64() {
            assert_eq!(lazy.crs().epsg, Some(epsg as u32), "{name}: epsg");
        }

        // Nodata per band
        let nodatas = entry["nodatas"].as_array().unwrap();
        for (bi, nd) in nodatas.iter().enumerate() {
            let comp_band = if exp_complex { bi * 2 + 1 } else { bi + 1 };
            let got_nd = lazy.band_nodata(comp_band);
            match nd.as_f64() {
                None => assert!(got_nd.is_none(), "{name} band {}: expected None, got {got_nd:?}", bi + 1),
                Some(exp_nd) => {
                    let g = got_nd.unwrap_or_else(|| panic!("{name} band {}: expected {exp_nd}, got None", bi + 1));
                    if !(exp_nd.is_nan() && g.is_nan()) {
                        assert!((g - exp_nd).abs() <= 1e-6 * exp_nd.abs().max(1.0), "{name} band {}: got {g} exp {exp_nd}", bi + 1);
                    }
                }
            }
        }

        // Overviews order and sizes
        let exp_ovrs: Vec<(usize, usize)> = entry["overviews"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| (o["width"].as_u64().unwrap() as usize, o["height"].as_u64().unwrap() as usize))
            .collect();
        assert_eq!(lazy.overviews(), exp_ovrs, "{name}: overviews order/sizes");

        // Full read + NBITS + eager open_raster parity
        if let Some(full_bin) = entry["full_bin"].as_str() {
            let exp_bytes = std::fs::read(full_bin).unwrap();
            let ds: RasterDataset = lazy.read().unwrap_or_else(|e| panic!("{name}: lazy.read failed: {e}"));
            assert_data_eq(&ds.raster.data, &exp_bytes, &format!("{name} full (lazy)"));
            if let Some(nbits) = entry["nbits"].as_u64() {
                let nbits_str = nbits.to_string();
                assert_eq!(lazy.sample_bits(), Some(nbits as u16), "{name}: lazy sample_bits");
                assert_eq!(
                    lazy.band_metadata_item(1, "NBITS", "IMAGE_STRUCTURE").as_deref(),
                    Some(nbits_str.as_str()),
                    "{name}: lazy NBITS"
                );
                assert_eq!(
                    ds.metadata_domains
                        .iter()
                        .find(|(b, name, _)| *b == Some(0) && name == "IMAGE_STRUCTURE")
                        .and_then(|(_, _, items)| items.iter().find(|(k, _)| k == "NBITS"))
                        .map(|(_, v)| v.as_str()),
                    Some(nbits_str.as_str()),
                    "{name}: ds NBITS"
                );
            }
            let eager = terrio::open_raster(path).unwrap_or_else(|e| panic!("{name}: open_raster failed: {e}"));
            assert_data_eq(&eager.raster.data, &exp_bytes, &format!("{name} full (eager)"));
        }

        // Overview pixel parity
        for (oi, ov) in entry["overviews"].as_array().unwrap().iter().enumerate() {
            if let Some(ov_bin) = ov["bin"].as_str() {
                let ow = ov["width"].as_u64().unwrap() as usize;
                let oh = ov["height"].as_u64().unwrap() as usize;
                let exp_bytes = std::fs::read(ov_bin).unwrap();
                let ov_ds = lazy
                    .read_window(Window::new(0, 0, ow, oh), &WindowOptions { bands: Vec::new(), overview: Some(oi) })
                    .unwrap_or_else(|e| panic!("{name}: overview {oi} failed: {e}"));
                assert_data_eq(&ov_ds.raster.data, &exp_bytes, &format!("{name} overview {oi}"));
            }
        }

        // Window read parity
        for (wi, wobj) in entry["windows"].as_array().unwrap().iter().enumerate() {
            let x = wobj["x"].as_u64().unwrap() as usize;
            let y = wobj["y"].as_u64().unwrap() as usize;
            let ww = wobj["w"].as_u64().unwrap() as usize;
            let wh = wobj["h"].as_u64().unwrap() as usize;
            let exp_bytes = std::fs::read(wobj["bin"].as_str().unwrap()).unwrap();
            let win_ds = lazy
                .read_window(Window::new(x, y, ww, wh), &WindowOptions::default())
                .unwrap_or_else(|e| panic!("{name}: window {wi} failed: {e}"));
            assert_data_eq(&win_ds.raster.data, &exp_bytes, &format!("{name} window {wi}"));
        }

        #[cfg(target_os = "linux")]
        if let (Some(before), Some(after)) = (rss_before, current_rss_kib()) {
            let delta_kib = after.saturating_sub(before);
            eprintln!("huge_2_5gb (GDAL 3.13.3 2.5 GiB .ige): RSS delta = {delta_kib} KiB");
            assert!(delta_kib < 64 * 1024, "huge_2_5gb RSS delta {delta_kib} KiB exceeded 64 MiB");
        }
    }
    eprintln!("ALL {} GDAL 3.13.3 HFA datasets matched byte-for-byte!", entries.len());
}

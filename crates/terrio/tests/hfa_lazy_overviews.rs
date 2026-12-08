//! Lazy ERDAS Imagine (`.img`, HFA) window reads, `.ige` spill files, internal / `.rrd` / `.aux`
//! / `.ovr` overviews, and pixel-type / georeferencing parity with GDAL 3.13.3.

use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use terrio::formats::RasterDriver;
use terrio::ops::Resampling;
use terrio::ops::overview::{OverviewOptions, add_overviews};
use terrio::raster::RasterData;
use terrio::{DataType, LazyRaster, RasterDataset, ResampledReadOptions, Window, WindowOptions};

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
        let data_off = self.buf.len() as u32;
        self.add_external_dms_with_soff(ige_name, data_off + 8, lh, ld, stack_count, stack_idx)
    }

    fn add_external_dms_with_soff(&mut self, ige_name: &str, soff: u32, lh: u64, ld: u64, stack_count: u32, stack_idx: u32) -> u32 {
        let mut fname = ige_name.as_bytes().to_vec();
        fname.push(0);
        let mut data = Vec::new();
        data.extend((fname.len() as u32).to_le_bytes());
        data.extend(soff.to_le_bytes());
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
        self.add_map_info_with_units(ulx, uly, lrx, lry, pw, ph, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_map_info_with_units(&mut self, ulx: f64, uly: f64, lrx: f64, lry: f64, pw: f64, ph: f64, units: Option<&str>) -> u32 {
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
        if let Some(u) = units {
            let mut ub = u.as_bytes().to_vec();
            ub.push(0);
            data.extend((ub.len() as u32).to_le_bytes());
            data.extend(0u32.to_le_bytes());
            data.extend(&ub);
        }
        let d = self.alloc(&data);
        self.alloc_node("Map_Info", "Eprj_MapInfo", d, data.len() as u32)
    }

    fn add_xform_poly(&mut self, name: &str, m: [f64; 4], t: [f64; 2]) -> u32 {
        let mut data = vec![0u8; 136];
        data[0..4].copy_from_slice(&1i32.to_le_bytes()); // order 1
        data[4..8].copy_from_slice(&2i32.to_le_bytes()); // 2 inputs
        data[8..12].copy_from_slice(&2i32.to_le_bytes()); // 2 outputs
        data[12..16].copy_from_slice(&3i32.to_le_bytes()); // 3 terms
        data[68..76].copy_from_slice(&m[0].to_le_bytes());
        data[76..84].copy_from_slice(&m[1].to_le_bytes());
        data[84..92].copy_from_slice(&m[2].to_le_bytes());
        data[92..100].copy_from_slice(&m[3].to_le_bytes());
        data[120..128].copy_from_slice(&t[0].to_le_bytes());
        data[128..136].copy_from_slice(&t[1].to_le_bytes());
        let d = self.alloc(&data);
        self.alloc_node(name, "Efga_Polynomial", d, data.len() as u32)
    }

    fn add_xform_header(&mut self, children: &[u32]) -> u32 {
        let hdr = self.alloc_node("MapToPixelXForm", "Exfr_GenericXFormHeader", 0, 0);
        self.link_children(hdr, children);
        hdr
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
fn proc_status_kib(key: &str) -> Result<u64, String> {
    let status = std::fs::read_to_string("/proc/self/status").map_err(|e| format!("failed to read /proc/self/status: {e}"))?;
    let rest = status.lines().find_map(|line| line.strip_prefix(key)).ok_or_else(|| format!("/proc/self/status is missing '{key}'"))?;
    let token = rest.split_whitespace().next().ok_or_else(|| format!("/proc/self/status '{key}' line has no value"))?;
    token.parse::<u64>().map_err(|e| format!("failed to parse '{key}' value '{token}': {e}"))
}

#[cfg(target_os = "linux")]
fn peak_rss_kib(stage: &str) -> u64 {
    proc_status_kib("VmHWM:").unwrap_or_else(|err| panic!("failed to measure Linux VmHWM {stage}: {err}"))
}

fn verify_sparse_ige_windows(img_path: &Path) {
    #[cfg(target_os = "linux")]
    let hwm_before = peak_rss_kib("before opening sparse .ige");

    let mut lazy = LazyRaster::open(img_path.to_str().unwrap()).unwrap();
    assert!(lazy.is_lazy());
    assert!(lazy.reads_by_window());
    assert_eq!(lazy.driver(), RasterDriver::HFA);
    assert_eq!((lazy.width(), lazy.height()), (25_000, 25_000));
    assert_eq!(lazy.block_size(), Some((64, 64)));
    assert_eq!(lazy.nodata(), Some(-9999.0));
    assert_eq!(lazy.file_list().unwrap().len(), 2);

    // Read a 512x512 window covering block (313, 313) at (20032, 20032) plus unallocated neighbours.
    let win = lazy.read_window(Window::new(20_000, 20_000, 512, 512), &WindowOptions::default()).unwrap();
    let RasterData::F32(vals) = &win.raster.data else { panic!("expected F32") };
    assert_eq!(vals.len(), 512 * 512);
    // Pixel (20000, 20000) is in unallocated block (312, 312) -> nodata (-9999.0).
    assert_eq!(vals[0], -9999.0);
    // Pixel (20032, 20032) -> window offset (32, 32) is in block (313, 313) -> 456.25.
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
    {
        let hwm_after = peak_rss_kib("after reading sparse .ige windows");
        let delta_kib = hwm_after.saturating_sub(hwm_before);
        eprintln!("2.5 GiB sparse .ige (child): VmHWM before={hwm_before} KiB, after={hwm_after} KiB, delta={delta_kib} KiB");
        assert!(delta_kib < 64 * 1024, "512x512 window of >2 GiB HFA grew peak RSS (VmHWM) by {delta_kib} KiB (limit 64 MiB)");
    }
}

#[test]
fn large_over_2gib_sparse_ige_reads_window_under_64_mib() {
    // Child-process entry point so `VmHWM` measures peak RSS cleanly from a fresh address space.
    if let Ok(path) = std::env::var("TERRIO_HFA_SPARSE_IGE_CHILD") {
        verify_sparse_ige_windows(Path::new(&path));
        return;
    }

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

    // Build small .img header referencing huge.ige (with a realistic nonzero file-relative pointer).
    let mut b = HfaBuilder::new();
    let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (cols, rows), 9, (bw, bh));
    let ext = b.add_external_dms("huge.ige", header_off, data_off, 1, 0);
    let nd = b.add_nodata_f64(-9999.0);
    let mi = b.add_map_info(15.0, 25000.0 * 30.0 - 15.0, 25000.0 * 30.0 - 15.0, 15.0, 30.0, 30.0);
    layer.children.extend([ext, nd, mi]);
    b.finish_layer(layer, true);
    std::fs::write(&img_path, b.finish()).unwrap();

    #[cfg(target_os = "linux")]
    {
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "large_over_2gib_sparse_ige_reads_window_under_64_mib", "--nocapture"])
            .env("TERRIO_HFA_SPARSE_IGE_CHILD", &img_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "sparse .ige peak-RSS child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[cfg(not(target_os = "linux"))]
    verify_sparse_ige_windows(&img_path);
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
    let cfg = terrio::raster::RasterConfig { cols: 8, rows: 8, bands: 1, data_type: DataType::F32, ..Default::default() };
    let ovr_raster = terrio::raster::Raster::from_data_native(cfg, RasterData::F32(vec![99.5; 64])).unwrap();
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

#[test]
fn sub_byte_unallocated_block_fill_matches_gdal() {
    // GDAL 3.13.3 (`frmts/hfa/hfaband.cpp` `NullBlock`) fills unallocated sub-byte blocks with
    // packed bits representable by the layer's stored type (1, 3, 15 when nodata=255), while
    // keeping the declared nodata metadata unchanged.
    let dir = tempfile::tempdir().unwrap();
    for (ept, nbits, nd, expected_unalloc) in [
        (0u16, 1u16, 255.0, 1u8),
        (0u16, 1u16, 0.0, 0u8),
        (1u16, 2u16, 255.0, 3u8),
        (1u16, 2u16, 2.0, 2u8),
        (2u16, 4u16, 255.0, 15u8),
        (2u16, 4u16, 5.0, 5u8),
    ] {
        let p = dir.path().join(format!("unalloc_{nbits}_{}.img", nd as i64));
        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (8, 1), ept, (8, 1));
        let dms = b.add_edms_state(&[(vec![], false, false)]);
        let nodata = b.add_nodata_f64(nd);
        layer.children.extend([dms, nodata]);
        b.finish_layer(layer, true);
        std::fs::write(&p, b.finish()).unwrap();

        let mut lazy = LazyRaster::open(p.to_str().unwrap()).unwrap();
        assert_eq!(lazy.nodata(), Some(nd), "nbits={nbits} nd={nd}");
        let ds = lazy.read().unwrap();
        assert_eq!(ds.nodata(), Some(nd), "nbits={nbits} nd={nd}");
        let RasterData::U8(vals) = ds.raster.data else { panic!("expected U8") };
        assert_eq!(vals, vec![expected_unalloc; 8], "nbits={nbits} nd={nd}");
    }
}

#[test]
fn map_info_arcseconds_and_multistep_xform_match_gdal() {
    let dir = tempfile::tempdir().unwrap();

    // 1. `Map_Info.units == "ds"` (arcseconds) divides all 6 geotransform coefficients by 3600,
    // matching GDAL 3.13.3 (`hfaopen.cpp`). 30-arcsecond cell at -120° W, 40° N:
    // ulx = -120*3600 + 15, uly = 40*3600 - 15, pw = ph = 30 -> gt = [-120, 1/120, 0, 40, 0, -1/120].
    let p_ds = dir.path().join("arcsec.img");
    {
        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (4, 4), 3, (4, 4));
        let dms = b.add_edms_state(&[(vec![0u8; 16], true, false)]);
        let mi = b.add_map_info_with_units(
            -120.0 * 3600.0 + 15.0,
            40.0 * 3600.0 - 15.0,
            -120.0 * 3600.0 + 105.0,
            40.0 * 3600.0 - 105.0,
            30.0,
            30.0,
            Some("ds"),
        );
        layer.children.extend([dms, mi]);
        b.finish_layer(layer, true);
        std::fs::write(&p_ds, b.finish()).unwrap();
    }
    let lazy_ds = LazyRaster::open(p_ds.to_str().unwrap()).unwrap();
    let gt = lazy_ds.geo_transform();
    let expected = [-120.0, 1.0 / 120.0, 0.0, 40.0, 0.0, -1.0 / 120.0];
    for i in 0..6 {
        assert!((gt[i] - expected[i]).abs() < 1e-12, "ds gt[{i}] got={} exp={}", gt[i], expected[i]);
    }

    // `"dd"` (degrees) and `"meters"` are left unchanged.
    for unit in ["dd", "meters"] {
        let pu = dir.path().join(format!("unit_{unit}.img"));
        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (4, 4), 3, (4, 4));
        let dms = b.add_edms_state(&[(vec![0u8; 16], true, false)]);
        let mi = b.add_map_info_with_units(15.0, 105.0, 105.0, 15.0, 30.0, 30.0, Some(unit));
        layer.children.extend([dms, mi]);
        b.finish_layer(layer, true);
        std::fs::write(&pu, b.finish()).unwrap();
        let lu = LazyRaster::open(pu.to_str().unwrap()).unwrap();
        assert_eq!(lu.geo_transform(), [0.0, 30.0, 0.0, 120.0, 0.0, -30.0], "unit={unit}");
    }

    // 2. Single-step `MapToPixelXForm` (`XForm0`) publishes the inverted affine; adding a second
    // step (`XForm1`) suppresses the affine, matching GDAL 3.13.3.
    let p_xf1 = dir.path().join("xform_single.img");
    {
        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (4, 4), 3, (4, 4));
        let dms = b.add_edms_state(&[(vec![0u8; 16], true, false)]);
        let xf0 = b.add_xform_poly("XForm0", [0.5, 0.0, 0.0, -0.5], [-50.5, 99.5]);
        let hdr = b.add_xform_header(&[xf0]);
        layer.children.extend([dms, hdr]);
        b.finish_layer(layer, true);
        std::fs::write(&p_xf1, b.finish()).unwrap();
    }
    let l1 = LazyRaster::open(p_xf1.to_str().unwrap()).unwrap();
    assert!(l1.geotransform_present());
    assert_eq!(l1.geo_transform(), [100.0, 2.0, 0.0, 200.0, 0.0, -2.0]);

    let p_xf2 = dir.path().join("xform_two_steps.img");
    {
        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (4, 4), 3, (4, 4));
        let dms = b.add_edms_state(&[(vec![0u8; 16], true, false)]);
        let xf0 = b.add_xform_poly("XForm0", [0.5, 0.0, 0.0, -0.5], [-50.5, 99.5]);
        let xf1 = b.add_xform_poly("XForm1", [2.0, 0.0, 0.0, 2.0], [1.0, -1.0]);
        let hdr = b.add_xform_header(&[xf0, xf1]);
        layer.children.extend([dms, hdr]);
        b.finish_layer(layer, true);
        std::fs::write(&p_xf2, b.finish()).unwrap();
    }
    let l2 = LazyRaster::open(p_xf2.to_str().unwrap()).unwrap();
    assert!(!l2.geotransform_present());
}

#[test]
fn overview_per_band_fallback_direct_sort_and_aux_rrd_probe() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Two-band `.img`: band 1 has `RRDNamesList` (8x8), band 2 has only a direct
    // `Eimg_Layer_SubSample` child (8x8). Fallback is per-band so both bands expose 8x8.
    let p_mixed = dir.path().join("mixed_ovrs.img");
    {
        let mut b = HfaBuilder::new();
        let blk_base = vec![1u8; 64];

        let mut b1 = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (8, 8));
        let dms1 = b.add_edms_state(&vec![(blk_base.clone(), true, false); 4]);
        let mut ov1 = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let ov1_dms = b.add_edms_state(&[(vec![11u8; 64], true, false)]);
        ov1.children.push(ov1_dms);
        let ov1_off = b.finish_layer(ov1, false);
        let rrd1 = b.add_rrd_names_list(&["mixed_ovrs.img(:Layer_1:_ss_2_)"]);
        b1.children.extend([dms1, ov1_off, rrd1]);
        b.finish_layer(b1, true);

        let mut b2 = b.add_layer_node("Layer_2", "Eimg_Layer", (16, 16), 3, (8, 8));
        let dms2 = b.add_edms_state(&vec![(blk_base, true, false); 4]);
        let mut ov2 = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let ov2_dms = b.add_edms_state(&[(vec![22u8; 64], true, false)]);
        ov2.children.push(ov2_dms);
        let ov2_off = b.finish_layer(ov2, false);
        b2.children.extend([dms2, ov2_off]);
        b.finish_layer(b2, true);

        std::fs::write(&p_mixed, b.finish()).unwrap();
    }
    let mut l_mixed = LazyRaster::open(p_mixed.to_str().unwrap()).unwrap();
    assert_eq!(l_mixed.overviews(), vec![(8, 8)]);
    let ov = l_mixed.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1, 2], overview: Some(0) }).unwrap();
    let RasterData::U8(v) = ov.raster.data else { panic!("expected U8") };
    assert!(v[..64].iter().all(|&x| x == 11));
    assert!(v[64..].iter().all(|&x| x == 22));

    // 2. Direct `Eimg_Layer_SubSample` children without `RRDNamesList` stored as [4x4, 8x8] are
    // stably sorted by decreasing width -> [(8, 8), (4, 4)], matching GDAL 3.13.3.
    let p_direct = dir.path().join("direct_unsorted.img");
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (8, 8));
        let dms = b.add_edms_state(&vec![(vec![1u8; 64], true, false); 4]);

        let mut ov4 = b.add_layer_node("_ss_4_", "Eimg_Layer_SubSample", (4, 4), 3, (4, 4));
        let dms4 = b.add_edms_state(&[(vec![44u8; 16], true, false)]);
        ov4.children.push(dms4);
        let ov4_off = b.finish_layer(ov4, false);

        let mut ov2 = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms2 = b.add_edms_state(&[(vec![88u8; 64], true, false)]);
        ov2.children.push(dms2);
        let ov2_off = b.finish_layer(ov2, false);

        base.children.extend([dms, ov4_off, ov2_off]);
        b.finish_layer(base, true);
        std::fs::write(&p_direct, b.finish()).unwrap();
    }
    let mut l_direct = LazyRaster::open(p_direct.to_str().unwrap()).unwrap();
    assert_eq!(l_direct.overviews(), vec![(8, 8), (4, 4)]);
    let ov0 = l_direct.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov0.raster.data.to_f64_vec(), vec![88.0; 64]);
    let ov1 = l_direct.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(1) }).unwrap();
    assert_eq!(ov1.raster.data.to_f64_vec(), vec![44.0; 16]);

    // 3. `scene.img` + `scene.aux` (no `RRDNamesList` or direct subsamples) + sibling `scene.rrd`
    // (with `Layer_1` -> `_ss_4_`, `_ss_2_`) probes `scene.rrd` under the matching layer name.
    let p_scene = dir.path().join("scene.img");
    let p_aux = dir.path().join("scene.aux");
    let p_rrd = dir.path().join("scene.rrd");
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (8, 8));
        let dms = b.add_edms_state(&vec![(vec![5u8; 64], true, false); 4]);
        base.children.push(dms);
        b.finish_layer(base, true);
        std::fs::write(&p_scene, b.finish()).unwrap();

        let mut a = HfaBuilder::new();
        let l_aux = a.add_empty_layer_node("Layer_1");
        a.finish_layer(l_aux, true);
        std::fs::write(&p_aux, a.finish()).unwrap();

        let mut r = HfaBuilder::new();
        let mut l_rrd = r.add_empty_layer_node("Layer_1");
        let mut ov4 = r.add_layer_node("_ss_4_", "Eimg_Layer_SubSample", (4, 4), 3, (4, 4));
        let dms4 = r.add_edms_state(&[(vec![40u8; 16], true, false)]);
        ov4.children.push(dms4);
        let ov4_off = r.finish_layer(ov4, false);
        let mut ov2 = r.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms2 = r.add_edms_state(&[(vec![80u8; 64], true, false)]);
        ov2.children.push(dms2);
        let ov2_off = r.finish_layer(ov2, false);
        l_rrd.children.extend([ov4_off, ov2_off]);
        r.finish_layer(l_rrd, true);
        std::fs::write(&p_rrd, r.finish()).unwrap();
    }
    let mut l_scene = LazyRaster::open(p_scene.to_str().unwrap()).unwrap();
    assert_eq!(l_scene.overviews(), vec![(8, 8), (4, 4)]);
    let ov0 = l_scene.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov0.raster.data.to_f64_vec(), vec![80.0; 64]);
}

#[test]
fn pam_geotransform_sets_geotransform_present_and_nested_crs_and_base_read_resilience() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Unreferenced `.img` reports `geotransform_present() == false`; adding a PAM `.aux.xml`
    // with a north-up `<GeoTransform>` sets `geotransform_present() == true`.
    let p_unref = dir.path().join("unref.img");
    {
        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (4, 4), 3, (4, 4));
        let dms = b.add_edms_state(&[(vec![7u8; 16], true, false)]);
        // Also nest `ProjectionX` inside an intermediate metadata container node to verify
        // recursive CRS discovery without touching pixel blocks.
        let wkt = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#;
        let px = b.add_projection_x(wkt);
        let container = b.alloc_node("NestedMeta", "CustomMeta", 0, 0);
        b.link_children(container, &[px]);
        layer.children.extend([dms, container]);
        b.finish_layer(layer, true);
        std::fs::write(&p_unref, b.finish()).unwrap();
    }
    let l_unref = LazyRaster::open(p_unref.to_str().unwrap()).unwrap();
    assert!(!l_unref.geotransform_present());
    assert_eq!(l_unref.crs().epsg, Some(4326));
    let files_no_pam = l_unref.file_list().unwrap();
    assert!(!files_no_pam.iter().any(|f| f.ends_with(".aux.xml")), "unexpected .aux.xml in file_list: {files_no_pam:?}");

    let pam_path = dir.path().join("unref.img.aux.xml");
    std::fs::write(&pam_path, r#"<PAMDataset><GeoTransform>100.0, 2.0, 0.0, 200.0, 0.0, -2.0</GeoTransform></PAMDataset>"#).unwrap();
    let l_pam = LazyRaster::open(p_unref.to_str().unwrap()).unwrap();
    assert!(l_pam.geotransform_present());
    assert_eq!(l_pam.geo_transform(), [100.0, 2.0, 0.0, 200.0, 0.0, -2.0]);
    let files_with_pam = l_pam.file_list().unwrap();
    assert_eq!(
        files_with_pam.iter().filter(|f| f.ends_with("unref.img.aux.xml")).count(),
        1,
        "expected unref.img.aux.xml once in file_list: {files_with_pam:?}"
    );

    // When sidecars are disabled (`GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`), PAM is neither
    // applied nor reported in `file_list()`.
    {
        let mut opts = std::collections::HashMap::new();
        opts.insert("GDAL_DISABLE_READDIR_ON_OPEN".to_string(), Some("EMPTY_DIR".to_string()));
        terrio::config::push_scope(opts);
        let l_disabled = LazyRaster::open(p_unref.to_str().unwrap());
        terrio::config::pop_scope();
        let l_disabled = l_disabled.unwrap();
        assert!(!l_disabled.geotransform_present());
        let files_disabled = l_disabled.file_list().unwrap();
        assert!(
            !files_disabled.iter().any(|f| f.ends_with(".aux.xml")),
            "sidecars disabled must omit .aux.xml from file_list: {files_disabled:?}"
        );
    }

    // 2. Whole base read (`open_raster` -> `hfa::read`) succeeds even if a referenced `.rrd` has
    // a readable root node pointing to a truncated child node past EOF.
    let p_base = dir.path().join("base_ok.img");
    let p_bad_rrd = dir.path().join("base_ok.rrd");
    {
        let mut r = HfaBuilder::new();
        // Set root node's `child` pointer (at offset 100 + 12 = 112) to an out-of-bounds offset.
        r.buf[112..116].copy_from_slice(&999_999u32.to_le_bytes());
        std::fs::write(&p_bad_rrd, r.buf).unwrap();

        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (4, 4), 3, (4, 4));
        let dms = b.add_edms_state(&[(vec![42u8; 16], true, false)]);
        let rrd_list = b.add_rrd_names_list(&["base_ok.rrd(:Layer_1:_ss_2_)"]);
        layer.children.extend([dms, rrd_list]);
        b.finish_layer(layer, true);
        std::fs::write(&p_base, b.finish()).unwrap();
    }
    let ds = terrio::open_raster(p_base.to_str().unwrap()).unwrap();
    let RasterData::U8(v) = ds.raster.data else { panic!("expected U8") };
    assert_eq!(v, vec![42u8; 16]);
}

#[test]
fn two_band_ige_spill_reads_shared_validity_bitmap_for_all_bands() {
    // GDAL 3.13.3 writes the same `layerStackValidFlagsOffset` into every band's
    // `ExternalRasterDMS` and reads the validity bitmap at that offset without adding
    // `layerStackIndex` (which applies only to pixel slots).
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("stack2.img");
    let ige_path = dir.path().join("stack2.ige");

    // 2 bands, 4 x 2 pixels, 2 x 2 blocks -> 2 blocks across x 1 block down (row_bytes = 1).
    let header_off = 49u64;
    let entry_bytes = 21u64; // 20-byte header + 1-byte bitmap
    let data_off = header_off + 2 * entry_bytes;
    let mut ige = vec![0u8; data_off as usize + 2 * 2 * 4];
    ige[..27].copy_from_slice(b"ERDAS_IMG_EXTERNAL_RASTER\0\x01");
    // Entry 0 (at `header_off`): block 0 valid, block 1 invalid (0x01).
    let e0 = header_off as usize;
    ige[e0 + 8..e0 + 12].copy_from_slice(&1u32.to_le_bytes()); // n_rows = 1
    ige[e0 + 12..e0 + 16].copy_from_slice(&2u32.to_le_bytes()); // n_cols = 2
    ige[e0 + 20] = 0x01;
    // Entry 1 (second interleaved map): block 0 invalid, block 1 valid (0x02).
    let e1 = (header_off + entry_bytes) as usize;
    ige[e1 + 8..e1 + 12].copy_from_slice(&1u32.to_le_bytes());
    ige[e1 + 12..e1 + 16].copy_from_slice(&2u32.to_le_bytes());
    ige[e1 + 20] = 0x02;
    // Pixel slots: (block_k * 2 + band_idx) * 4 bytes:
    //   block 0, band 0 -> 11; block 0, band 1 -> 21
    //   block 1, band 0 -> 12; block 1, band 1 -> 22
    let d0 = data_off as usize;
    ige[d0..d0 + 4].fill(11);
    ige[d0 + 4..d0 + 8].fill(21);
    ige[d0 + 8..d0 + 12].fill(12);
    ige[d0 + 12..d0 + 16].fill(22);
    std::fs::write(&ige_path, &ige).unwrap();

    let mut b = HfaBuilder::new();
    for (idx, (name, nd)) in [("Layer_1", 255.0), ("Layer_2", 254.0)].into_iter().enumerate() {
        let mut layer = b.add_layer_node(name, "Eimg_Layer", (4, 2), 3, (2, 2));
        let dms = b.add_external_dms("stack2.ige", header_off, data_off, 2, idx as u32);
        let nd_node = b.add_nodata_f64(nd);
        layer.children.extend([dms, nd_node]);
        b.finish_layer(layer, true);
    }
    std::fs::write(&img_path, b.finish()).unwrap();

    let mut lazy = LazyRaster::open(img_path.to_str().unwrap()).unwrap();
    let b1 = lazy.read_window(Window::new(0, 0, 4, 2), &WindowOptions { bands: vec![1], overview: None }).unwrap();
    let b2 = lazy.read_window(Window::new(0, 0, 4, 2), &WindowOptions { bands: vec![2], overview: None }).unwrap();
    // Both bands must read entry 0 (block 0 valid, block 1 unallocated -> band nodata).
    assert_eq!(b1.raster.data.to_f64_vec(), vec![11.0, 11.0, 255.0, 255.0, 11.0, 11.0, 255.0, 255.0]);
    assert_eq!(b2.raster.data.to_f64_vec(), vec![21.0, 21.0, 254.0, 254.0, 21.0, 21.0, 254.0, 254.0]);
}

#[test]
fn aux_named_overview_preserved_when_other_band_falls_back_to_rrd() {
    // Band 1 in `.aux` names an 8x8 overview via `Eimg_RRDNamesList` stored in `.aux` itself, while
    // band 2 has no named/direct overview in `.aux`. The sibling `.rrd` supplies an 8x8 direct
    // subsample for `Layer_2` (and none for `Layer_1`). Band 1's named AUX overview must be kept
    // and combined with band 2's RRD subsample.
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("mixed_aux.img");
    let aux_path = dir.path().join("mixed_aux.aux");
    let rrd_path = dir.path().join("mixed_aux.rrd");

    // Base 2-band 16x16 `.img` without overviews.
    {
        let mut b = HfaBuilder::new();
        for (name, val) in [("Layer_1", 10u8), ("Layer_2", 20u8)] {
            let mut l = b.add_layer_node(name, "Eimg_Layer", (16, 16), 3, (16, 16));
            let dms = b.add_edms_state(&[(vec![val; 256], true, false)]);
            l.children.push(dms);
            b.finish_layer(l, true);
        }
        std::fs::write(&img_path, b.finish()).unwrap();
    }

    // `.aux`: Layer_1 has RRDNamesList -> `mixed_aux.aux(:Layer_1:CustomOvr)` (8x8 filled with 77);
    // Layer_2 has no overviews at all.
    {
        let mut b = HfaBuilder::new();
        let mut l1 = b.add_empty_layer_node("Layer_1");
        let mut ov1 = b.add_layer_node("CustomOvr", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms1 = b.add_edms_state(&[(vec![77u8; 64], true, false)]);
        ov1.children.push(dms1);
        let ov1_off = b.finish_layer(ov1, false);
        let rrd_list = b.add_rrd_names_list(&["mixed_aux.aux(:Layer_1:CustomOvr)"]);
        l1.children.extend([rrd_list, ov1_off]);
        b.finish_layer(l1, true);

        let l2 = b.add_empty_layer_node("Layer_2");
        b.finish_layer(l2, true);
        std::fs::write(&aux_path, b.finish()).unwrap();
    }

    // `.rrd`: Layer_1 has NO subsamples; Layer_2 has a direct 8x8 subsample filled with 88.
    {
        let mut b = HfaBuilder::new();
        let l1 = b.add_empty_layer_node("Layer_1");
        b.finish_layer(l1, true);

        let mut l2 = b.add_empty_layer_node("Layer_2");
        let mut ov2 = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms2 = b.add_edms_state(&[(vec![88u8; 64], true, false)]);
        ov2.children.push(dms2);
        let ov2_off = b.finish_layer(ov2, false);
        l2.children.push(ov2_off);
        b.finish_layer(l2, true);
        std::fs::write(&rrd_path, b.finish()).unwrap();
    }

    let mut lazy = LazyRaster::open(img_path.to_str().unwrap()).unwrap();
    assert_eq!(lazy.overviews(), vec![(8, 8)]);
    let ov_b1 = lazy.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    let ov_b2 = lazy.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![2], overview: Some(0) }).unwrap();
    assert_eq!(ov_b1.raster.data.to_f64_vec(), vec![77.0; 64]);
    assert_eq!(ov_b2.raster.data.to_f64_vec(), vec![88.0; 64]);
    let files = lazy.file_list().unwrap();
    assert!(files.iter().any(|f| f.ends_with("mixed_aux.aux")), "file_list missing .aux: {files:?}");
    assert!(files.iter().any(|f| f.ends_with("mixed_aux.rrd")), "file_list missing .rrd: {files:?}");
}

#[test]
fn south_up_pam_geotransform_preserves_orientation_and_extent() {
    // Sidecar PAM `<GeoTransform>` with a positive row step (`[100, 2, 0, 200, 0, 2]` on a 2x4
    // raster) places the extent at y 200..208 and keeps file-order rows matching GDAL 3.13.3.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("southup.img");
    {
        let mut b = HfaBuilder::new();
        let mut layer = b.add_layer_node("Layer_1", "Eimg_Layer", (2, 4), 3, (2, 4));
        let dms = b.add_edms_state(&[(vec![10, 11, 20, 21, 30, 31, 40, 41], true, false)]);
        layer.children.push(dms);
        b.finish_layer(layer, true);
        std::fs::write(&p, b.finish()).unwrap();
    }
    let pam_path = dir.path().join("southup.img.aux.xml");
    std::fs::write(&pam_path, r#"<PAMDataset><GeoTransform>100.0, 2.0, 0.0, 200.0, 0.0, 2.0</GeoTransform></PAMDataset>"#).unwrap();

    // Whole-file open (`open_raster`).
    let ds = terrio::open_raster(p.to_str().unwrap()).unwrap();
    assert_eq!(ds.geotransform_present, Some(true));
    assert_eq!(ds.geo_transform(), [100.0, 2.0, 0.0, 200.0, 0.0, 2.0]);
    assert_eq!((ds.raster.x_min, ds.raster.y_min, ds.raster.y_max()), (100.0, 200.0, 208.0));
    assert_eq!(ds.raster.data.to_f64_vec(), vec![10.0, 11.0, 20.0, 21.0, 30.0, 31.0, 40.0, 41.0]);

    // Lazy open + windowed read.
    let mut lazy = LazyRaster::open(p.to_str().unwrap()).unwrap();
    assert!(lazy.geotransform_present());
    assert_eq!(lazy.geo_transform(), [100.0, 2.0, 0.0, 200.0, 0.0, 2.0]);
    let win = lazy.read_window(Window::new(0, 1, 2, 2), &WindowOptions::default()).unwrap();
    assert_eq!(win.geo_transform(), [100.0, 2.0, 0.0, 202.0, 0.0, 2.0]);
    assert_eq!((win.raster.x_min, win.raster.y_min, win.raster.y_max()), (100.0, 202.0, 206.0));
    assert_eq!(win.raster.data.to_f64_vec(), vec![20.0, 21.0, 30.0, 31.0]);
}

#[test]
fn parenthesized_filename_preserves_rrd_names_list_order() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("scene (2025).img");
    let mut b = HfaBuilder::new();
    let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (8, 8));
    let dms = b.add_edms_state(&vec![(vec![1u8; 64], true, false); 4]);

    let mut ov4 = b.add_layer_node("_ss_4_", "Eimg_Layer_SubSample", (4, 4), 3, (4, 4));
    let dms4 = b.add_edms_state(&[(vec![44u8; 16], true, false)]);
    ov4.children.push(dms4);
    let ov4_off = b.finish_layer(ov4, false);

    let mut ov2 = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
    let dms2 = b.add_edms_state(&[(vec![88u8; 64], true, false)]);
    ov2.children.push(dms2);
    let ov2_off = b.finish_layer(ov2, false);

    // List 4x4 BEFORE 8x8 in `Eimg_RRDNamesList`. Splitting on `(` would break on `(2025)` and
    // fall back to direct-child descending width order `[(8, 8), (4, 4)]`.
    let rrd_list = b.add_rrd_names_list(&["scene (2025).img(:Layer_1:_ss_4_)", "scene (2025).img(:Layer_1:_ss_2_)"]);
    base.children.extend([dms, rrd_list, ov4_off, ov2_off]);
    b.finish_layer(base, true);
    std::fs::write(&p, b.finish()).unwrap();

    let mut lazy = LazyRaster::open(p.to_str().unwrap()).unwrap();
    assert_eq!(lazy.overviews(), vec![(4, 4), (8, 8)]);
    let ov0 = lazy.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov0.raster.data.to_f64_vec(), vec![44.0; 16]);
    let ov1 = lazy.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(1) }).unwrap();
    assert_eq!(ov1.raster.data.to_f64_vec(), vec![88.0; 64]);
}

#[test]
fn overview_unallocated_blocks_use_native_nodata_while_metadata_inherits_base() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Base Byte band declares nodata=255.
    //    - Overview 0 (`_ss_2_`, via RRDNamesList): NO native nodata, unallocated block -> fills
    //      pixels with 0 (GDAL 3.13.3 `hfaopen.cpp`), while reporting inherited metadata nodata 255.
    //    - Overview 1 (`_ss_4_`, via RRDNamesList): explicit native nodata=123, unallocated block
    //      -> fills pixels with 123 AND reports metadata nodata 123.
    let p_named = dir.path().join("ovr_nodata_named.img");
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (16, 16));
        let dms = b.add_edms_state(&[(vec![10u8; 256], true, false)]);
        let base_nd = b.add_nodata_f64(255.0);

        let mut ov2 = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms2 = b.add_edms_state(&[(Vec::new(), false, false)]);
        ov2.children.push(dms2);
        let ov2_off = b.finish_layer(ov2, false);

        let mut ov4 = b.add_layer_node("_ss_4_", "Eimg_Layer_SubSample", (4, 4), 3, (4, 4));
        let dms4 = b.add_edms_state(&[(Vec::new(), false, false)]);
        let ov4_nd = b.add_nodata_f64(123.0);
        ov4.children.extend([dms4, ov4_nd]);
        let ov4_off = b.finish_layer(ov4, false);

        let rrd_list = b.add_rrd_names_list(&["ovr_nodata_named.img(:Layer_1:_ss_2_)", "ovr_nodata_named.img(:Layer_1:_ss_4_)"]);
        base.children.extend([dms, base_nd, rrd_list, ov2_off, ov4_off]);
        b.finish_layer(base, true);
        std::fs::write(&p_named, b.finish()).unwrap();
    }
    let mut l_named = LazyRaster::open(p_named.to_str().unwrap()).unwrap();
    assert_eq!(l_named.band_nodata(1), Some(255.0));
    assert_eq!(l_named.level_band_nodata(&[1], Some(0)), vec![Some(255.0)]);
    assert_eq!(l_named.level_band_nodata(&[1], Some(1)), vec![Some(123.0)]);
    let ov0 = l_named.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov0.band_nodata(1), Some(255.0));
    assert_eq!(ov0.raster.data.to_f64_vec(), vec![0.0; 64]);
    let ov1 = l_named.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(1) }).unwrap();
    assert_eq!(ov1.band_nodata(1), Some(123.0));
    assert_eq!(ov1.raster.data.to_f64_vec(), vec![123.0; 16]);

    // 2. Same check for direct `Eimg_Layer_SubSample` discovery (no `RRDNamesList`).
    let p_direct = dir.path().join("ovr_nodata_direct.img");
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (16, 16));
        let dms = b.add_edms_state(&[(vec![10u8; 256], true, false)]);
        let base_nd = b.add_nodata_f64(255.0);

        let mut ov2 = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms2 = b.add_edms_state(&[(Vec::new(), false, false)]);
        ov2.children.push(dms2);
        let ov2_off = b.finish_layer(ov2, false);

        base.children.extend([dms, base_nd, ov2_off]);
        b.finish_layer(base, true);
        std::fs::write(&p_direct, b.finish()).unwrap();
    }
    let mut l_direct = LazyRaster::open(p_direct.to_str().unwrap()).unwrap();
    let ov0 = l_direct.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov0.band_nodata(1), Some(255.0));
    assert_eq!(ov0.raster.data.to_f64_vec(), vec![0.0; 64]);

    // 3. Same check for `.aux` + sibling `.rrd` fallback discovery.
    let p_aux_img = dir.path().join("ovr_nodata_rrd.img");
    let p_aux = dir.path().join("ovr_nodata_rrd.aux");
    let p_rrd = dir.path().join("ovr_nodata_rrd.rrd");
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (16, 16));
        let dms = b.add_edms_state(&[(vec![10u8; 256], true, false)]);
        let base_nd = b.add_nodata_f64(255.0);
        base.children.extend([dms, base_nd]);
        b.finish_layer(base, true);
        std::fs::write(&p_aux_img, b.finish()).unwrap();

        let mut a = HfaBuilder::new();
        let l_aux = a.add_empty_layer_node("Layer_1");
        a.finish_layer(l_aux, true);
        std::fs::write(&p_aux, a.finish()).unwrap();

        let mut r = HfaBuilder::new();
        let mut l_rrd = r.add_empty_layer_node("Layer_1");
        let mut ov2 = r.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms2 = r.add_edms_state(&[(Vec::new(), false, false)]);
        ov2.children.push(dms2);
        let ov2_off = r.finish_layer(ov2, false);
        l_rrd.children.push(ov2_off);
        r.finish_layer(l_rrd, true);
        std::fs::write(&p_rrd, r.finish()).unwrap();
    }
    let mut l_rrd = LazyRaster::open(p_aux_img.to_str().unwrap()).unwrap();
    let ov0 = l_rrd.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov0.band_nodata(1), Some(255.0));
    assert_eq!(ov0.raster.data.to_f64_vec(), vec![0.0; 64]);
}

#[test]
fn sibling_rrd_takes_precedence_over_unnamed_direct_aux_overviews() {
    let dir = tempfile::tempdir().unwrap();
    let p_img = dir.path().join("scene.img");
    let p_aux = dir.path().join("scene.aux");
    let p_rrd = dir.path().join("scene.rrd");

    // Base 16x16 `.img` without overviews.
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (16, 16));
        let dms = b.add_edms_state(&[(vec![5u8; 256], true, false)]);
        base.children.push(dms);
        b.finish_layer(base, true);
        std::fs::write(&p_img, b.finish()).unwrap();
    }

    // `scene.aux`: NO `Eimg_RRDNamesList`, has an unnamed direct 4x4 subsample (value 44).
    {
        let mut a = HfaBuilder::new();
        let mut l_aux = a.add_empty_layer_node("Layer_1");
        let mut ov4 = a.add_layer_node("_ss_4_", "Eimg_Layer_SubSample", (4, 4), 3, (4, 4));
        let dms4 = a.add_edms_state(&[(vec![44u8; 16], true, false)]);
        ov4.children.push(dms4);
        let ov4_off = a.finish_layer(ov4, false);
        l_aux.children.push(ov4_off);
        a.finish_layer(l_aux, true);
        std::fs::write(&p_aux, a.finish()).unwrap();
    }

    // Without `.rrd`, unnamed direct `.aux` 4x4 is used as fallback.
    let mut l_aux_only = LazyRaster::open(p_img.to_str().unwrap()).unwrap();
    assert_eq!(l_aux_only.overviews(), vec![(4, 4)]);
    let ov_fallback = l_aux_only.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov_fallback.raster.data.to_f64_vec(), vec![44.0; 16]);

    // Add sibling `scene.rrd` with an 8x8 subsample (value 88) under `Layer_1`: GDAL 3.13.3
    // probes `.rrd` BEFORE considering unnamed direct `.aux` subsamples.
    {
        let mut r = HfaBuilder::new();
        let mut l_rrd = r.add_empty_layer_node("Layer_1");
        let mut ov2 = r.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms2 = r.add_edms_state(&[(vec![88u8; 64], true, false)]);
        ov2.children.push(dms2);
        let ov2_off = r.finish_layer(ov2, false);
        l_rrd.children.push(ov2_off);
        r.finish_layer(l_rrd, true);
        std::fs::write(&p_rrd, r.finish()).unwrap();
    }
    let mut l_with_rrd = LazyRaster::open(p_img.to_str().unwrap()).unwrap();
    assert_eq!(l_with_rrd.overviews(), vec![(8, 8)]);
    let ov_rrd = l_with_rrd.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov_rrd.raster.data.to_f64_vec(), vec![88.0; 64]);
}

#[test]
fn external_named_reference_takes_precedence_over_local_node_and_missing_recovers_via_rrd() {
    let dir = tempfile::tempdir().unwrap();

    // 1. `scene.img` has a local `:Layer_1:_ss_2_` (value 11) AND names `other.img(:Layer_1:_ss_2_)`.
    // When `other.img` exists (value 77), the exact external reference wins over local recovery.
    let p_scene = dir.path().join("scene.img");
    let p_other = dir.path().join("other.img");
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (16, 16));
        let dms = b.add_edms_state(&[(vec![5u8; 256], true, false)]);
        let mut ov_local = b.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms_local = b.add_edms_state(&[(vec![11u8; 64], true, false)]);
        ov_local.children.push(dms_local);
        let ov_local_off = b.finish_layer(ov_local, false);
        let rrd_list = b.add_rrd_names_list(&["other.img(:Layer_1:_ss_2_)"]);
        base.children.extend([dms, rrd_list, ov_local_off]);
        b.finish_layer(base, true);
        std::fs::write(&p_scene, b.finish()).unwrap();

        let mut o = HfaBuilder::new();
        let mut l_other = o.add_empty_layer_node("Layer_1");
        let mut ov_ext = o.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms_ext = o.add_edms_state(&[(vec![77u8; 64], true, false)]);
        ov_ext.children.push(dms_ext);
        let ov_ext_off = o.finish_layer(ov_ext, false);
        l_other.children.push(ov_ext_off);
        o.finish_layer(l_other, true);
        std::fs::write(&p_other, o.finish()).unwrap();
    }
    let mut l_ext = LazyRaster::open(p_scene.to_str().unwrap()).unwrap();
    assert_eq!(l_ext.overviews(), vec![(8, 8)]);
    let ov = l_ext.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov.raster.data.to_f64_vec(), vec![77.0; 64]);

    // Removing `other.img` triggers renamed-file local recovery to `scene.img`'s `:Layer_1:_ss_2_`.
    std::fs::remove_file(&p_other).unwrap();
    let mut l_renamed = LazyRaster::open(p_scene.to_str().unwrap()).unwrap();
    assert_eq!(l_renamed.overviews(), vec![(8, 8)]);
    let ov_local = l_renamed.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov_local.raster.data.to_f64_vec(), vec![11.0; 64]);

    // 2. Missing named `.aux` reference (`old.aux(:Layer_1:_ss_2_)`) recovers via sibling `.rrd`
    // (matching GDAL 3.13.3 `hfaband.cpp`), regardless of the missing reference's extension.
    let p_missing_aux = dir.path().join("recover.img");
    let p_recover_rrd = dir.path().join("recover.rrd");
    {
        let mut b = HfaBuilder::new();
        let mut base = b.add_layer_node("Layer_1", "Eimg_Layer", (16, 16), 3, (16, 16));
        let dms = b.add_edms_state(&[(vec![9u8; 256], true, false)]);
        let rrd_list = b.add_rrd_names_list(&["old.aux(:Layer_1:_ss_2_)"]);
        base.children.extend([dms, rrd_list]);
        b.finish_layer(base, true);
        std::fs::write(&p_missing_aux, b.finish()).unwrap();

        let mut r = HfaBuilder::new();
        let mut l_rrd = r.add_empty_layer_node("Layer_1");
        let mut ov2 = r.add_layer_node("_ss_2_", "Eimg_Layer_SubSample", (8, 8), 3, (8, 8));
        let dms2 = r.add_edms_state(&[(vec![66u8; 64], true, false)]);
        ov2.children.push(dms2);
        let ov2_off = r.finish_layer(ov2, false);
        l_rrd.children.push(ov2_off);
        r.finish_layer(l_rrd, true);
        std::fs::write(&p_recover_rrd, r.finish()).unwrap();
    }
    let mut l_rec = LazyRaster::open(p_missing_aux.to_str().unwrap()).unwrap();
    assert_eq!(l_rec.overviews(), vec![(8, 8)]);
    let ov_rec = l_rec.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov_rec.raster.data.to_f64_vec(), vec![66.0; 64]);

    // 3. When `old.aux` exists with an invalid HFA header (unopenable), recovery still retries
    // sibling `recover.rrd`; when `old.aux` is a valid HFA file lacking the requested node, it
    // does NOT retry `recover.rrd`.
    let p_old_aux = dir.path().join("old.aux");
    std::fs::write(&p_old_aux, b"not an HFA file").unwrap();
    let mut l_corrupt = LazyRaster::open(p_missing_aux.to_str().unwrap()).unwrap();
    assert_eq!(l_corrupt.overviews(), vec![(8, 8)]);
    let ov_corrupt = l_corrupt.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(ov_corrupt.raster.data.to_f64_vec(), vec![66.0; 64]);

    let mut valid_empty_aux = HfaBuilder::new();
    let l_empty = valid_empty_aux.add_empty_layer_node("Layer_1");
    valid_empty_aux.finish_layer(l_empty, true);
    std::fs::write(&p_old_aux, valid_empty_aux.finish()).unwrap();
    let l_missing_node = LazyRaster::open(p_missing_aux.to_str().unwrap()).unwrap();
    assert!(l_missing_node.overviews().is_empty());

    // 4. When `old.aux` has a valid HFA header/root (root at byte 100) and `Layer_1` (first
    // allocation at byte 256) has a corrupt child pointer past EOF (field at offset +12 = byte
    // 268), traversal degrades to `MissingNode` instead of aborting `LazyRaster::open`.
    let mut corrupt_ptr_aux = HfaBuilder::new();
    let l_empty2 = corrupt_ptr_aux.add_empty_layer_node("Layer_1");
    let layer_off = corrupt_ptr_aux.finish_layer(l_empty2, true) as usize;
    assert_eq!(layer_off, 256);
    let mut bytes = corrupt_ptr_aux.finish();
    bytes[layer_off + 12..layer_off + 16].copy_from_slice(&0x7fff_ffffu32.to_le_bytes());
    std::fs::write(&p_old_aux, &bytes).unwrap();
    let mut l_corrupt_node = LazyRaster::open(p_missing_aux.to_str().unwrap()).unwrap();
    assert!(l_corrupt_node.overviews().is_empty());
    let base_px = l_corrupt_node.read_window(Window::new(0, 0, 16, 16), &WindowOptions { bands: vec![1], overview: None }).unwrap();
    assert_eq!(base_px.raster.data.to_f64_vec(), vec![9.0; 256]);
}

/// Live parity check against a GDAL 3.13.3 generated corpus (set `TERRIO_HFA_GDAL_CORPUS` to the
/// directory containing `manifest.json` and run with `--ignored`).
#[test]
#[ignore = "requires TERRIO_HFA_GDAL_CORPUS generated with live GDAL 3.13.3"]
fn matches_gdal_corpus() {
    if let Ok(path) = std::env::var("TERRIO_HFA_CORPUS_HUGE_CHILD") {
        #[cfg(target_os = "linux")]
        let hwm_before = peak_rss_kib("before opening huge_2_5gb");
        let mut lazy = LazyRaster::open(&path).unwrap();
        let _ = lazy.read_window(Window::new(0, 0, 512, 512), &WindowOptions::default()).unwrap();
        #[cfg(target_os = "linux")]
        {
            let hwm_after = peak_rss_kib("after reading huge_2_5gb window");
            let delta_kib = hwm_after.saturating_sub(hwm_before);
            eprintln!("huge_2_5gb (child): VmHWM before={hwm_before} KiB, after={hwm_after} KiB, delta={delta_kib} KiB");
            assert!(delta_kib < 64 * 1024, "huge_2_5gb peak RSS delta {delta_kib} KiB exceeded 64 MiB");
        }
        return;
    }

    let corpus_dir = std::env::var("TERRIO_HFA_GDAL_CORPUS").expect("TERRIO_HFA_GDAL_CORPUS must be set for ignored GDAL corpus test");
    let manifest_text = std::fs::read_to_string(Path::new(&corpus_dir).join("manifest.json")).unwrap();
    let entries: Vec<serde_json::Value> = serde_json::from_str(&manifest_text).unwrap();
    assert!(!entries.is_empty());

    let parse_gdal_type = |name: &str| -> (DataType, bool) {
        match name {
            "Byte" => (DataType::U8, false),
            "Int8" => (DataType::I8, false),
            "UInt16" => (DataType::U16, false),
            "Int16" => (DataType::I16, false),
            "UInt32" => (DataType::U32, false),
            "Int32" => (DataType::I32, false),
            "Float32" => (DataType::F32, false),
            "Float64" => (DataType::F64, false),
            "CFloat32" => (DataType::F32, true),
            "CFloat64" => (DataType::F64, true),
            other => panic!("unexpected gdal_type '{other}' in manifest"),
        }
    };

    let assert_data_eq = |expected_dt: DataType, got: &RasterData, expected_bytes: &[u8], label: &str| match (expected_dt, got) {
        (DataType::U8, RasterData::U8(v)) => {
            assert_eq!(expected_bytes.len(), v.len() * size_of::<u8>(), "{label} byte len");
            assert_eq!(v.as_slice(), expected_bytes, "{label}");
        }
        (DataType::I8, RasterData::I8(v)) => {
            assert_eq!(expected_bytes.len(), v.len() * size_of::<i8>(), "{label} byte len");
            let exp: Vec<i8> = expected_bytes.iter().map(|&b| b as i8).collect();
            assert_eq!(v, &exp, "{label}");
        }
        (DataType::U16, RasterData::U16(v)) => {
            assert_eq!(expected_bytes.len(), v.len() * size_of::<u16>(), "{label} byte len");
            let (chunks, rem) = expected_bytes.as_chunks::<2>();
            assert!(rem.is_empty(), "{label} trailing bytes");
            let exp: Vec<u16> = chunks.iter().copied().map(u16::from_le_bytes).collect();
            assert_eq!(v, &exp, "{label}");
        }
        (DataType::I16, RasterData::I16(v)) => {
            assert_eq!(expected_bytes.len(), v.len() * size_of::<i16>(), "{label} byte len");
            let (chunks, rem) = expected_bytes.as_chunks::<2>();
            assert!(rem.is_empty(), "{label} trailing bytes");
            let exp: Vec<i16> = chunks.iter().copied().map(i16::from_le_bytes).collect();
            assert_eq!(v, &exp, "{label}");
        }
        (DataType::U32, RasterData::U32(v)) => {
            assert_eq!(expected_bytes.len(), v.len() * size_of::<u32>(), "{label} byte len");
            let (chunks, rem) = expected_bytes.as_chunks::<4>();
            assert!(rem.is_empty(), "{label} trailing bytes");
            let exp: Vec<u32> = chunks.iter().copied().map(u32::from_le_bytes).collect();
            assert_eq!(v, &exp, "{label}");
        }
        (DataType::I32, RasterData::I32(v)) => {
            assert_eq!(expected_bytes.len(), v.len() * size_of::<i32>(), "{label} byte len");
            let (chunks, rem) = expected_bytes.as_chunks::<4>();
            assert!(rem.is_empty(), "{label} trailing bytes");
            let exp: Vec<i32> = chunks.iter().copied().map(i32::from_le_bytes).collect();
            assert_eq!(v, &exp, "{label}");
        }
        (DataType::F32, RasterData::F32(v)) => {
            assert_eq!(expected_bytes.len(), v.len() * size_of::<f32>(), "{label} byte len");
            let (chunks, rem) = expected_bytes.as_chunks::<4>();
            assert!(rem.is_empty(), "{label} trailing bytes");
            let exp: Vec<f32> = chunks.iter().copied().map(f32::from_le_bytes).collect();
            assert_eq!(v.len(), exp.len(), "{label} len");
            for (i, (&a, &b)) in v.iter().zip(&exp).enumerate() {
                if a.is_nan() && b.is_nan() {
                    continue;
                }
                assert_eq!(a.to_bits(), b.to_bits(), "{label} pixel {i}: got {a} vs expected {b}");
            }
        }
        (DataType::F64, RasterData::F64(v)) => {
            assert_eq!(expected_bytes.len(), v.len() * size_of::<f64>(), "{label} byte len");
            let (chunks, rem) = expected_bytes.as_chunks::<8>();
            assert!(rem.is_empty(), "{label} trailing bytes");
            let exp: Vec<f64> = chunks.iter().copied().map(f64::from_le_bytes).collect();
            assert_eq!(v.len(), exp.len(), "{label} len");
            for (i, (&a, &b)) in v.iter().zip(&exp).enumerate() {
                if a.is_nan() && b.is_nan() {
                    continue;
                }
                assert_eq!(a.to_bits(), b.to_bits(), "{label} pixel {i}: got {a} vs expected {b}");
            }
        }
        (exp, got) => panic!("{label}: expected {exp:?}, got {:?}", got.data_type()),
    };

    for entry in &entries {
        let name = entry["name"].as_str().unwrap();
        let path = entry["path"].as_str().unwrap();
        let exp_w = entry["width"].as_u64().unwrap() as usize;
        let exp_h = entry["height"].as_u64().unwrap() as usize;
        let exp_bands = entry["bands"].as_u64().unwrap() as usize;
        let gdal_type_name = entry["gdal_type"].as_str().unwrap_or_else(|| panic!("{name}: missing gdal_type in manifest"));
        let (exp_dt, exp_complex) = parse_gdal_type(gdal_type_name);
        assert_eq!(entry["complex"].as_bool().unwrap(), exp_complex, "{name}: manifest complex flag mismatch");
        let exp_comp_bands = if exp_complex { exp_bands * 2 } else { exp_bands };

        let mut lazy = LazyRaster::open(path).unwrap_or_else(|e| panic!("{name}: open failed: {e}"));
        assert!(lazy.is_lazy(), "{name}: expected is_lazy() == true");
        assert!(lazy.reads_by_window(), "{name}: expected reads_by_window() == true");
        assert_eq!(lazy.driver(), RasterDriver::HFA, "{name}");
        assert_eq!((lazy.width(), lazy.height()), (exp_w, exp_h), "{name}: dims");
        assert_eq!(lazy.data_type(), exp_dt, "{name}: data_type");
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
            assert_data_eq(exp_dt, &ds.raster.data, &exp_bytes, &format!("{name} full (lazy)"));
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
            assert_data_eq(exp_dt, &eager.raster.data, &exp_bytes, &format!("{name} full (eager)"));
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
                assert_data_eq(exp_dt, &ov_ds.raster.data, &exp_bytes, &format!("{name} overview {oi}"));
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
            assert_data_eq(exp_dt, &win_ds.raster.data, &exp_bytes, &format!("{name} window {wi}"));
        }

        #[cfg(target_os = "linux")]
        if name == "huge_2_5gb" {
            let exe = std::env::current_exe().unwrap();
            let out = std::process::Command::new(exe)
                .args(["--exact", "matches_gdal_corpus", "--ignored", "--nocapture"])
                .env("TERRIO_HFA_CORPUS_HUGE_CHILD", path)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "huge_2_5gb peak-RSS child failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    eprintln!("ALL {} GDAL 3.13.3 HFA datasets matched byte-for-byte!", entries.len());
}

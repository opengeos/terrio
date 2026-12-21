//! `clip_lazy` of a remote tiled GeoTIFF fetches only the tiles the clip needs.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use terrio::ops::raster_clip::{ClipExtent, RasterClipOptions, clip, clip_lazy};
use terrio::{DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions};

/// Serves `data` at `/x.tif` on a local port, with range requests. Returns the URL.
fn serve(data: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x.tif", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                    let (a, b) = v.trim().split_once('-').unwrap();
                    range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                }
            }
            let (a, b) = range.unwrap_or((0, data.len() - 1));
            let b = b.min(data.len() - 1);
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                b - a + 1,
                data.len()
            );
            let _ = stream.write_all(&[head.into_bytes(), data[a..=b].to_vec()].concat());
        }
    });
    url
}

#[test]
fn small_bbox_clip_of_a_remote_tiled_geotiff_fetches_a_fraction_of_the_file() {
    let cfg = RasterConfig {
        cols: 2048,
        rows: 2048,
        bands: 1,
        x_min: 500000.0,
        y_min: 4_400_000.0,
        cell_size: 10.0,
        cell_size_y: Some(10.0),
        nodata: 255.0,
        data_type: DataType::U8,
        crs: terrio::raster::CrsInfo::from_epsg(32613),
        metadata: vec![],
    };
    // Noise, so that DEFLATE leaves the tiles most of their size.
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let v: Vec<f64> = (0..2048 * 2048)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 250) as f64
        })
        .collect();
    let ds = RasterDataset::new(Raster::from_data(cfg, v).unwrap(), true);
    let o = RasterWriteOptions { tile_size: Some(256), compression: Some("DEFLATE".into()), ..Default::default() };
    let bytes = terrio::memory::write_raster_bytes(&ds, "big.tif", &o).unwrap();
    let len = bytes.len() as u64;
    let url = serve(bytes);

    // 200 m x 200 m: 20x20 pixels in one tile of 64.
    let c = RasterClipOptions {
        extent: ClipExtent::Bbox([510_000.0, 4_410_000.0, 510_200.0, 4_410_200.0], None),
        only_bbox: false,
        allow_outside: false,
        add_alpha: false,
    };
    let before = terrio::http::fetch_stats();
    let mut remote = terrio::open_raster_lazy(&url).unwrap();
    let (got, mask) = clip_lazy(&mut remote, &c).unwrap();
    assert!(mask.is_none());
    let after = terrio::http::fetch_stats();
    let (bytes_fetched, requests) = (after.bytes - before.bytes, after.requests - before.requests);
    println!("file {len} bytes; clip_lazy fetched {bytes_fetched} bytes in {requests} requests");
    assert!(bytes_fetched < len / 20, "{bytes_fetched} of {len} bytes fetched");

    let want = clip(&ds, &c).unwrap();
    assert_eq!((got.raster.cols, got.raster.rows), (want.raster.cols, want.raster.rows));
    assert_eq!(got.geo_transform(), want.geo_transform());
    assert_eq!(got.raster.data.to_f64_vec(), want.raster.data.to_f64_vec());
}

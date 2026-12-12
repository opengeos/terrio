fn main() {
    println!("cargo::rustc-check-cfg=cfg(remote)");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=data/epsg.tsv.zst");
    println!("cargo::rerun-if-changed=data/crs_catalog.tsv.zst");
    let wasm = std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "wasm"));
    if std::env::var_os("CARGO_FEATURE_GRID_TRANSPORT").is_some() && !wasm {
        println!("cargo::rustc-cfg=remote");
    }
    let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set"));
    let epsg = zrip::decompress(include_bytes!("data/epsg.tsv.zst")).expect("data/epsg.tsv.zst is a Zstandard frame");
    assert!(std::str::from_utf8(&epsg).is_ok(), "data/epsg.tsv.zst holds UTF-8 text");
    // WebAssembly modules hold the EPSG table in chunks that compress on their own, with an index
    // of the entries (src/epsg.rs `chunked`); tests check them against the whole text.
    std::fs::write(out_dir.join("epsg_chunks.bin"), chunked(&epsg)).expect("the EPSG chunks are written to OUT_DIR");
    // Native builds embed the EPSG table and CRS catalog decompressed (src/epsg.rs `epsg_text`,
    // src/catalog.rs `catalog_text`); WebAssembly modules keep the catalog compressed.
    if !wasm {
        std::fs::write(out_dir.join("epsg.tsv"), &epsg).expect("the EPSG table is written to OUT_DIR");
        let catalog = zrip::decompress(include_bytes!("data/crs_catalog.tsv.zst")).expect("data/crs_catalog.tsv.zst is a Zstandard frame");
        assert!(std::str::from_utf8(&catalog).is_ok(), "data/crs_catalog.tsv.zst holds UTF-8 text");
        std::fs::write(out_dir.join("crs_catalog.tsv"), catalog).expect("the CRS catalog is written to OUT_DIR");
    }
}

/// The text of the EPSG table (lines `kind<TAB>key<TAB>...`) cut into chunks of about 128 KiB on
/// line boundaries, each a Zstandard frame of its own, and an index of the lines a lookup of a CRS
/// needs: the CRSs (`C`), the transformations they list (`O`, whose `N` line, the name PROJ
/// reports, stays in its chunk), the deprecated CRSs (`X`), and the compound (`K`) and vertical (`V`)
/// CRSs, which a lookup of a CRS asks the table whether it is. All integers are little-endian:
/// the chunk count n, the length of the text, n + 1 offsets of the frames in the data that ends the blob, then for each
/// of the kinds `C`, `O`, `X`, `K`, `V` the number m of its lines, their keys in ascending order (u32) and
/// the chunks that hold them (u16).
fn chunked(text: &[u8]) -> Vec<u8> {
    const CHUNK: usize = 128 << 10;
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut index: [Vec<(u32, u16)>; 5] = Default::default();
    let (mut start, mut end) = (0, 0);
    let cut = |from: usize, to: usize, frames: &mut Vec<Vec<u8>>| {
        let frame = zrip::compress(&text[from..to], 4).expect("a chunk compresses");
        assert!(zrip::decompress(&frame).is_ok_and(|d| d == text[from..to]), "a chunk decompresses to its text");
        frames.push(frame);
    };
    for line in text.split_inclusive(|b| *b == b'\n') {
        // A chunk ends before a line that is not the `N` line of the one before it.
        if end - start >= CHUNK && !line.starts_with(b"N\t") {
            cut(start, end, &mut frames);
            start = end;
        }
        if let Some(slot) = b"COXKV".iter().position(|k| line.first() == Some(k)).filter(|_| line.get(1) == Some(&b'\t')) {
            let key =
                line[2..].split(|b| *b == b'\t').next().and_then(|k| std::str::from_utf8(k).ok()?.parse().ok()).expect("a numeric key");
            index[slot].push((key, u16::try_from(frames.len()).expect("fewer than 65536 chunks")));
        }
        end += line.len();
    }
    cut(start, end, &mut frames);
    let mut blob = Vec::new();
    blob.extend((frames.len() as u32).to_le_bytes());
    blob.extend((text.len() as u32).to_le_bytes());
    let mut offset = 0u32;
    for frame in &frames {
        blob.extend(offset.to_le_bytes());
        offset += frame.len() as u32;
    }
    blob.extend(offset.to_le_bytes());
    for lines in &mut index {
        lines.sort_unstable();
        assert!(lines.windows(2).all(|w| w[0].0 != w[1].0), "a key is on one line");
        blob.extend((lines.len() as u32).to_le_bytes());
        blob.extend(lines.iter().flat_map(|(k, _)| k.to_le_bytes()));
        blob.extend(lines.iter().flat_map(|(_, c)| c.to_le_bytes()));
    }
    frames.iter().for_each(|f| blob.extend(f));
    blob
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(remote)");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=data/epsg.tsv.zst");
    println!("cargo::rerun-if-changed=data/crs_catalog.tsv.zst");
    let wasm = std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "wasm"));
    if std::env::var_os("CARGO_FEATURE_GRID_TRANSPORT").is_some() && !wasm {
        println!("cargo::rustc-cfg=remote");
    }
    // Native builds embed the EPSG table and CRS catalog decompressed (src/epsg.rs `epsg_text`,
    // src/catalog.rs `catalog_text`); WebAssembly modules keep them compressed.
    if !wasm {
        let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set"));
        for (src, name, bytes) in [
            ("data/epsg.tsv.zst", "epsg.tsv", include_bytes!("data/epsg.tsv.zst").as_slice()),
            ("data/crs_catalog.tsv.zst", "crs_catalog.tsv", include_bytes!("data/crs_catalog.tsv.zst").as_slice()),
        ] {
            let text = zrip::decompress(bytes).unwrap_or_else(|e| panic!("{src} is a Zstandard frame: {e}"));
            assert!(std::str::from_utf8(&text).is_ok(), "{src} holds UTF-8 text");
            std::fs::write(out_dir.join(name), text).unwrap_or_else(|e| panic!("failed to write {name} to OUT_DIR: {e}"));
        }
    }
}

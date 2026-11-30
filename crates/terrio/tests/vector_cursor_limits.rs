//! The FlatGeobuf buffer may store one geometry once and reference it many times.
#![cfg(fs)]

use flatbuffers::FlatBufferBuilder;
use flatgeobuf::{Feature, FeatureArgs, Geometry, GeometryArgs, GeometryType, Header, HeaderArgs};
use std::io::Write;
use terrio::Error;
use terrio::vector::cursor::{CursorLimits, FeatureCursor, GeometryRead};

fn shared_lines(coordinates: usize, copies: usize) -> tempfile::NamedTempFile {
    let mut file = tempfile::Builder::new().suffix(".fgb").tempfile().unwrap();
    let mut b = FlatBufferBuilder::new();
    let header = Header::create(
        &mut b,
        &HeaderArgs { geometry_type: GeometryType::GeometryCollection, features_count: 1, index_node_size: 0, ..Default::default() },
    );
    b.finish_size_prefixed(header, None);
    file.write_all(b"fgb\x03fgb\0").unwrap();
    file.write_all(b.finished_data()).unwrap();
    b.reset();
    let xy = b.create_vector(&vec![0.0; 2 * coordinates]);
    let line = Geometry::create(&mut b, &GeometryArgs { type_: GeometryType::LineString, xy: Some(xy), ..Default::default() });
    let parts = b.create_vector(&vec![line; copies]);
    let group = Geometry::create(&mut b, &GeometryArgs { parts: Some(parts), ..Default::default() });
    let feature = Feature::create(&mut b, &FeatureArgs { geometry: Some(group), ..Default::default() });
    b.finish_size_prefixed(feature, None);
    file.write_all(b.finished_data()).unwrap();
    file
}

fn assert_budget_refusal(path: &std::path::Path, limits: CursorLimits) {
    let mut cursor = FeatureCursor::open(path, None, limits).unwrap();
    let batch = cursor.read_batch(1, GeometryRead::Omit).unwrap().unwrap();
    let error = cursor.reread(&batch.features[0].locator, GeometryRead::Decode).unwrap_err();
    assert!(matches!(error, Error::ResourceLimit(_)), "{error}");
    assert!(error.to_string().starts_with("decoded feature allocation"), "{error}");
    let mut decode = FeatureCursor::open(path, None, limits).unwrap();
    assert!(matches!(decode.read_batch(1, GeometryRead::Decode), Err(Error::ResourceLimit(_))));
}

#[test]
fn shared_geometry_is_charged_for_each_occurrence() {
    let limits = CursorLimits { max_batch_bytes: 24 << 10, ..Default::default() };
    let single = shared_lines(256, 1);
    let mut cursor = FeatureCursor::open(single.path(), None, limits).unwrap();
    assert!(cursor.read_batch(1, GeometryRead::Decode).unwrap().is_some());
    let shared = shared_lines(256, 3);
    assert!(shared.as_file().metadata().unwrap().len() < 5 << 10);
    assert_budget_refusal(shared.path(), limits);
}

#[cfg(target_os = "linux")]
#[test]
fn shared_geometry_refusal_fits_under_process_memory_limit() {
    const CHILD: &str = "TERRIO_TEST_CURSOR_SHARED_GEOMETRY_CHILD";
    if let Some(path) = std::env::var_os(CHILD) {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let mapped: libc::rlim_t =
            status.lines().find_map(|line| line.strip_prefix("VmSize:")?.split_whitespace().next()?.parse().ok()).unwrap();
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        let no_core = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: getrlimit reads into a valid output pointer, and the limit changes apply only
        // to the isolated test process spawned for this one fixture.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_AS, &mut limit), 0);
            limit.rlim_cur = mapped.saturating_mul(1024).saturating_add(48 << 20).min(limit.rlim_max);
            assert_eq!(libc::setrlimit(libc::RLIMIT_CORE, &no_core), 0);
            assert_eq!(libc::setrlimit(libc::RLIMIT_AS, &limit), 0);
        }
        assert_budget_refusal(std::path::Path::new(&path), Default::default());
        return;
    }
    // About 4 MiB on disk, 72 MiB of owned coordinates if the six references are expanded.
    let file = shared_lines(256 << 10, 6);
    assert!(file.as_file().metadata().unwrap().len() < 5 << 20);
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "shared_geometry_refusal_fits_under_process_memory_limit", "--nocapture"])
        .env(CHILD, file.path())
        .output()
        .unwrap();
    assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
}

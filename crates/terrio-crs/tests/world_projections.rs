//! The world projections terrio ports from PROJ's spherical ones (Robinson, the three Winkels,
//! Gall, Gauss-Schreiber transverse Mercator, Foucaut sinusoidal, McBryde-Thomas flat-polar
//! sinusoidal, Putniņš P4′, Eckert IV, Natural Earth, Murdoch II and Tissot) against PROJ, on a
//! sphere and on WGS 84 (those of `spherical.rs` have theirs in `proj_strings.rs`; here, the whole
//! globe and beyond). The reference points are pyproj's (PROJ 9.9.0), from
//! `scripts/gen_world_projection_points.py`, from the geographic CRS on the same figure, so that
//! no datum transformation is involved: forward within 1 mm, and the inverse of PROJ's projected
//! points within 1e-9°.

use std::path::Path;

use terrio_crs::{SpatialRef, Transformer};

/// A projected CRS and its points: longitude, latitude, PROJ's x and y (infinite where PROJ
/// refuses the point) and PROJ's inverse of that x and y.
struct Case {
    crs: String,
    points: Vec<[f64; 6]>,
}

fn cases() -> Vec<Case> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/world_projections.tsv");
    let text = std::fs::read_to_string(path).unwrap();
    let mut cases: Vec<Case> = Vec::new();
    for line in text.lines() {
        if let Some(crs) = line.strip_prefix("# +proj=") {
            cases.push(Case { crs: format!("+proj={crs}"), points: Vec::new() });
            continue;
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let v: Vec<f64> = line.split('\t').map(|c| c.parse().unwrap()).collect();
        let inv = if v.len() == 6 { [v[4], v[5]] } else { [v[0], v[1]] };
        cases.last_mut().unwrap().points.push([v[0], v[1], v[2], v[3], inv[0], inv[1]]);
    }
    cases
}

/// The geographic CRS on the figure of a projected CRS.
fn geog(crs: &str) -> &'static str {
    if crs.contains("+R=6371000") { "+proj=longlat +R=6371000 +no_defs" } else { "+proj=longlat +datum=WGS84 +no_defs" }
}

/// The difference between two longitudes in degrees, across the antimeridian.
fn dlon(a: f64, b: f64) -> f64 {
    ((a - b + 180.0).rem_euclid(360.0) - 180.0).abs()
}

fn check(case: &Case) -> usize {
    let proj = SpatialRef::from_proj4(&case.crs).unwrap();
    let geog = SpatialRef::from_proj4(geog(&case.crs)).unwrap();
    let fwd = Transformer::new(&geog, &proj).unwrap();
    let inv = Transformer::new(&proj, &geog).unwrap();
    let crs = &case.crs;
    for &[lon, lat, x, y, ilon, ilat] in &case.points {
        if !x.is_finite() {
            let r = fwd.transform(lon, lat);
            assert!(r.is_err() || !r.unwrap().0.is_finite(), "{crs}: forward of ({lon}, {lat}), which PROJ refuses, succeeded");
            continue;
        }
        let (tx, ty) = fwd.transform(lon, lat).unwrap_or_else(|e| panic!("{crs}: forward of ({lon}, {lat}): {e}"));
        assert!((tx - x).abs() < 1e-3 && (ty - y).abs() < 1e-3, "{crs}: forward ({lon}, {lat}): ({tx}, {ty}), PROJ ({x}, {y})");
        match inv.transform(x, y) {
            Ok((tlon, tlat)) if ilon.is_finite() => {
                // At a pole every longitude is the pole's, and the latitude, an arcsine of about
                // ±1 for some, moves by 1e-6° with the last bit of y.
                // PROJ's result, or the point itself: an iterative inverse terrio runs to a tighter
                // tolerance than PROJ (Winkel II) lands nearer the point.
                let pole = lat.abs() == 90.0;
                let near = |lo: f64, la: f64| (pole || dlon(tlon, lo) < 1e-9) && (tlat - la).abs() < if pole { 1e-5 } else { 1e-9 };
                assert!(near(ilon, ilat) || near(lon, lat), "{crs}: inverse ({x}, {y}): ({tlon}, {tlat}), PROJ ({ilon}, {ilat})");
            }
            // PROJ refuses some points on the antimeridian, by rounding: terrio may too, or find
            // the point.
            Ok((tlon, tlat)) => {
                assert!(
                    dlon(tlon, lon) < 1e-9 && (tlat - lat).abs() < 1e-9,
                    "{crs}: inverse ({x}, {y}): ({tlon}, {tlat}), point ({lon}, {lat})"
                )
            }
            Err(e) => assert!(!ilon.is_finite(), "{crs}: inverse ({x}, {y}): {e}, PROJ ({ilon}, {ilat})"),
        }
    }
    case.points.len()
}

/// Every projection of the table, by its `+proj` name.
fn check_all(name: &str) {
    let prefix = format!("+proj={name} ");
    let mut n = 0;
    let mut figures = 0;
    for case in cases().iter().filter(|c| c.crs.starts_with(&prefix)) {
        n += check(case);
        figures += 1;
    }
    assert!(figures >= 2 && n > 200, "{name}: only {n} points in {figures} CRSs");
}

#[test]
fn robinson_matches_proj() {
    check_all("robin");
}

#[test]
fn robinson_refuses_points_past_the_poles() {
    let robin = SpatialRef::from_proj4("+proj=robin +R=6371000 +units=m +no_defs").unwrap();
    let geog = SpatialRef::from_proj4("+proj=longlat +R=6371000 +no_defs").unwrap();
    let inv = Transformer::new(&robin, &geog).unwrap();
    // |y| / (1.3523 R) past 1.000001.
    for y in [1.3523 * 6371000.0 * 1.00001, -1.3523 * 6371000.0 * 1.0001] {
        let r = inv.transform(0.0, y);
        assert!(r.is_err() || !r.unwrap().0.is_finite(), "inverse of (0, {y}) succeeded");
    }
    // Between 1 and 1.000001: the pole.
    let (_, lat) = inv.transform(0.0, 1.3523 * 6371000.0 * 1.0000005).unwrap();
    assert_eq!(lat, 90.0);
}

#[test]
fn winkel_tripel_matches_proj() {
    check_all("wintri");
}

#[test]
fn winkel_i_matches_proj() {
    check_all("wink1");
}

#[test]
fn winkel_ii_matches_proj() {
    check_all("wink2");
}

#[test]
fn gall_stereographic_matches_proj() {
    check_all("gall");
}

#[test]
fn gauss_schreiber_transverse_mercator_matches_proj() {
    check_all("gstmerc");
}

#[test]
fn foucaut_sinusoidal_matches_proj() {
    check_all("fouc_s");
}

#[test]
fn mcbryde_thomas_flat_polar_sinusoidal_matches_proj() {
    check_all("mbtfps");
}

#[test]
fn putnins_p4p_matches_proj() {
    check_all("putp4p");
}

#[test]
fn eckert_iv_matches_proj() {
    check_all("eck4");
}

#[test]
fn natural_earth_matches_proj() {
    check_all("natearth");
}

/// An inverse case: x, y and PROJ's longitude and latitude, `None` where PROJ refuses the point
/// (outside the projection domain).
type InverseCase = (f64, f64, Option<(f64, f64)>);

/// `+proj={name} +a=6400000`, the sphere of PROJ's own tests, against PROJ's points: forward
/// within 0.1 mm, as there, and inverse within 1e-9°.
fn check_on_sphere(name: &str, fwd: &[[f64; 4]], inv: &[InverseCase]) {
    let proj = SpatialRef::from_proj4(&format!("+proj={name} +a=6400000")).unwrap();
    let geog = SpatialRef::from_proj4("+proj=longlat +a=6400000").unwrap();
    let to_proj = Transformer::new(&geog, &proj).unwrap();
    let to_geog = Transformer::new(&proj, &geog).unwrap();
    for &[lon, lat, x, y] in fwd {
        let (tx, ty) = to_proj.transform(lon, lat).unwrap();
        assert!((tx - x).abs() < 1e-4 && (ty - y).abs() < 1e-4, "{name}: forward ({lon}, {lat}): ({tx}, {ty}), PROJ ({x}, {y})");
    }
    for &(x, y, expect) in inv {
        let got = to_geog.transform(x, y).ok().filter(|(lon, lat)| lon.is_finite() && lat.is_finite());
        match (got, expect) {
            (Some((lon, lat)), Some((elon, elat))) => {
                assert!(
                    (lon - elon).abs() < 1e-9 && (lat - elat).abs() < 1e-9,
                    "{name}: inverse ({x}, {y}): ({lon}, {lat}), PROJ ({elon}, {elat})"
                )
            }
            (None, None) => {}
            _ => panic!("{name}: inverse ({x}, {y}): {got:?}, PROJ {expect:?}"),
        }
    }
}

/// PROJ 9.9.0's own test values (`test/gie/builtins.gie`).
#[test]
fn eckert_iv_matches_proj_gie() {
    let (x, y) = (188646.389356416, 132268.540174065);
    let (pole, edge) = (8489602.74033281, 16979205.4807);
    let fwd = [
        [2.0, 1.0, x, y],
        [2.0, -1.0, x, -y],
        [-2.0, 1.0, -x, y],
        [-2.0, -1.0, -x, -y],
        [-180.0, 90.0, -8489602.7403, 8489602.7403],
        [180.0, 90.0, 8489602.7403, 8489602.7403],
        [-180.0, 0.0, -edge, 0.0],
        [180.0, 0.0, edge, 0.0],
        [-180.0, -90.0, -8489602.7403, -8489602.7403],
        [180.0, -90.0, 8489602.7403, -8489602.7403],
    ];
    let (lon, lat) = (0.002120241, 0.000756015);
    let inv = [
        (200.0, 100.0, Some((lon, lat))),
        (200.0, -100.0, Some((lon, -lat))),
        (-200.0, 100.0, Some((-lon, lat))),
        (-200.0, -100.0, Some((-lon, -lat))),
        (-pole, pole, Some((-180.0, 90.0))),
        (-8489602.75, pole, None),
        (pole, pole, Some((180.0, 90.0))),
        (8489602.75, pole, None),
        (0.0, 8489602.75, None),
        (-edge, 0.0, Some((-180.0, 0.0))),
        (-16979205.49, 0.0, None),
        (edge, 0.0, Some((180.0, 0.0))),
        (16979205.49, 0.0, None),
        (-pole, -pole, Some((-180.0, -90.0))),
        (-8489602.75, -pole, None),
        (pole, -pole, Some((180.0, -90.0))),
        (8489602.75, -pole, None),
        (0.0, -8489602.75, None),
    ];
    check_on_sphere("eck4", &fwd, &inv);
}

/// PROJ 9.9.0's own test values (`test/gie/builtins.gie`).
#[test]
fn natural_earth_matches_proj_gie() {
    let (x, y) = (194507.265257889, 112508.737358295);
    let fwd = [[2.0, 1.0, x, y], [2.0, -1.0, x, -y], [-2.0, 1.0, -x, y], [-2.0, -1.0, -x, -y]];
    let (lon, lat) = (0.002056383, 0.000888824);
    let inv = [
        (200.0, 100.0, Some((lon, lat))),
        (200.0, -100.0, Some((lon, -lat))),
        (-200.0, 100.0, Some((-lon, lat))),
        (-200.0, -100.0, Some((-lon, -lat))),
    ];
    check_on_sphere("natearth", &fwd, &inv);
}

/// Within about 0.005° of a pole, where Newton's method stalls, PROJ 9.9.0 (pyproj 3.8.0,
/// `+proj=eck4 +a=6400000`) puts Eckert IV's points on the pole line, without the (1 + cos θ)
/// factor of x; 89.99° still converges.
#[test]
fn eckert_iv_puts_points_near_a_pole_on_its_pole_line_as_proj_does() {
    let pole = 8489602.740332814;
    let fwd = [
        [180.0, 89.999, pole, pole],
        [-180.0, -89.998, -pole, -pole],
        [45.0, 89.997, 2122400.6850832035, pole],
        [180.0, 89.99, 8491582.436392464, 8489602.509509496],
    ];
    let inv = [
        (pole, pole, Some((180.0, 90.0))),
        (-pole, -pole, Some((-180.0, -90.0))),
        (2122400.6850832035, pole, Some((45.0, 90.0))),
        (8491582.436392464, 8489602.509509496, Some((180.0, 89.99000000001735))),
    ];
    check_on_sphere("eck4", &fwd, &inv);
}

/// Past Natural Earth's outline, PROJ 9.9.0 (pyproj 3.8.0, `+proj=natearth +a=6400000`) reads a
/// northing beyond the pole line on it, which its polynomial puts at 90.0045°, and wraps an
/// easting beyond the antimeridian.
#[test]
fn natural_earth_inverse_past_its_outline_matches_proj() {
    let pole = 90.00446955581562;
    let inv = [
        (0.0, 10013696.395717902, Some((0.0, pole))),
        (0.0, -10013696.395717902, Some((0.0, -pole))),
        (1000000.0, 13655040.53961532, Some((18.683698179163176, pole))),
        (18381785.341789857, 0.0, Some((-170.99999999999994, 0.0))),
        (-18381785.341789857, 0.0, Some((170.99999999999994, 0.0))),
    ];
    check_on_sphere("natearth", &[], &inv);
}

#[test]
fn murdoch_ii_matches_proj() {
    check_all("murd2");
}

#[test]
fn tissot_matches_proj() {
    check_all("tissot");
}

#[test]
fn invalid_parameters_are_refused() {
    for crs in [
        "+proj=murd2 +lat_1=20 +R=6371000",
        "+proj=tissot +lat_2=60 +R=6371000",
        "+proj=tissot +lat_1=20 +lat_2=20 +R=6371000",
        "+proj=murd2 +lat_1=-20 +lat_2=20 +R=6371000",
        "+proj=fouc_s +n=1.5 +R=6371000",
        "+proj=fouc_s +n=-0.1 +R=6371000",
        "+proj=hammer +W=0 +R=6371000",
        "+proj=hammer +M=0 +R=6371000",
        "+proj=lagrng +W=0 +R=6371000",
        "+proj=lagrng +lat_1=90 +R=6371000",
        "+proj=loxim +lat_1=90 +R=6371000",
        "+proj=tpeqd +lat_1=40 +lon_1=10 +lat_2=40 +lon_2=10 +R=6371000",
    ] {
        assert!(SpatialRef::from_proj4(crs).is_err(), "{crs} was accepted");
    }
}

/// The projections of `spherical.rs` and the conics and sinusoidal of `projections.rs` ported with
/// them.
const SPHERICAL: &[&str] = &[
    "aitoff",
    "collg",
    "crast",
    "eck1",
    "eck2",
    "eck3",
    "eck5",
    "eck6",
    "fahey",
    "fouc",
    "hammer",
    "hammer +W=0.25 +M=1.5",
    "hatano",
    "kav5",
    "kav7",
    "lagrng",
    "lagrng +W=3 +lat_1=30",
    "loxim +lat_1=40",
    "mbt_s",
    "mbtfpp",
    "mbtfpq",
    "natearth2",
    "nell",
    "nell_h",
    "patterson",
    "putp1",
    "putp2",
    "putp3",
    "putp3p",
    "putp5",
    "putp5p",
    "putp6",
    "putp6p",
    "qua_aut",
    "times",
    "tobmerc",
    "wag1",
    "wag2",
    "wag3 +lat_ts=35",
    "wag6",
    "tpeqd +lat_1=40 +lon_1=-100 +lat_2=45 +lon_2=-80",
    "euler +lat_1=30 +lat_2=50",
    "murd1 +lat_1=30 +lat_2=50",
    "murd3 +lat_1=30 +lat_2=50",
    "vitk1 +lat_1=30 +lat_2=50",
];

/// Both ways over the whole globe, up to its edges. (The conics and the two-point equidistant are
/// not one to one there: a hemisphere of them, away from the pole and the cut.)
#[test]
fn spherical_projections_read_back_the_points_they_project() {
    for proj in SPHERICAL {
        let conic = ["euler", "murd", "vitk", "tpeqd"].iter().any(|m| proj.starts_with(m));
        let (lon_0, lons, lats) = if conic { (-90.0, 80, 5..=80) } else { (0.0, 179, -88..=88) };
        let crs = format!("+proj={proj} +lon_0={lon_0} +R=6371000 +units=m +no_defs");
        let (geog, crs) = (SpatialRef::from_proj4("+proj=longlat +R=6371000 +no_defs").unwrap(), SpatialRef::from_proj4(&crs).unwrap());
        let (fwd, inv) = (Transformer::new(&geog, &crs).unwrap(), Transformer::new(&crs, &geog).unwrap());
        for lat in lats.step_by(4) {
            for dlon in (-lons..=lons).step_by(8) {
                let (lon, lat) = (lon_0 + f64::from(dlon), f64::from(lat));
                let (x, y) = fwd.transform(lon, lat).unwrap_or_else(|e| panic!("{proj} {lon} {lat}: {e}"));
                let (lon2, lat2) = inv.transform(x, y).unwrap_or_else(|e| panic!("{proj} {lon} {lat} from {x} {y}: {e}"));
                assert!(dlon_m(lon2, lon, lat) < 1e-2 && (lat2 - lat).abs() < 1e-7, "{proj} {lon} {lat}: {lon2} {lat2}");
            }
        }
    }
}

fn dlon_m(a: f64, b: f64, lat: f64) -> f64 {
    dlon(a, b).abs().to_radians() * lat.to_radians().cos() * 6371000.0
}

/// Far outside the map, as PROJ 9.9.0, and without looping.
#[test]
fn spherical_projections_refuse_points_far_outside_their_map() {
    for proj in ["eck6", "qua_aut", "kav5", "mbt_s", "crast", "mbtfpp", "mbtfpq", "hatano", "collg", "putp2", "tcea"] {
        let crs = SpatialRef::from_proj4(&format!("+proj={proj} +R=6371000 +units=m +no_defs")).unwrap();
        let inv = Transformer::new(&crs, &SpatialRef::from_proj4("+proj=longlat +R=6371000 +no_defs").unwrap()).unwrap();
        for (x, y) in [(3.2e7, 3.1e7), (-3.2e7, 2.9e7), (3.2e7, -3.3e7)] {
            assert!(inv.transform(x, y).is_err(), "{proj}: {x} {y}");
        }
    }
}

/// Around the Aitoff map, PROJ reads the world a second time; GDAL's warp leaves it empty.
#[test]
fn aitoff_refuses_the_ring_around_its_map() {
    let geog = SpatialRef::from_proj4("+proj=longlat +R=6371000 +no_defs").unwrap();
    let edge = 6371000.0 * std::f64::consts::PI;
    let inv = |s: &str| Transformer::new(&SpatialRef::from_proj4(&format!("+proj=aitoff +R=6371000 {s}")).unwrap(), &geog).unwrap();
    assert!(dlon(inv("").transform(edge, 0.0).unwrap().0, 180.0).abs() < 1e-9);
    assert!(inv("").transform(edge * 1.01, 0.0).is_err());
    assert!(dlon(inv("+over").transform(edge * 1.01, 0.0).unwrap().0, 181.8).abs() < 1e-9);
}

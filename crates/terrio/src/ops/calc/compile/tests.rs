// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Compiled expressions against the interpreter: random expressions over random inputs of
//! every data type (with nodata values, NaN, infinities and the ends of each type's range),
//! then each typing rule on its own. Every comparison is of the bits of every output pixel
//! (any NaN equal to any other), the output type and the nodata value; an error must be the
//! same error.

use super::super::{CalcInput, CalcNodata, CalcOptions, calc_with};
use crate::ops::{Grid, build_raster_data};
use crate::raster::{DataType, RasterData};
use crate::{RasterDataset, Result};
use std::cell::Cell;

thread_local! {
    /// Bands that `calc` evaluated with a compiled program on this thread.
    pub(crate) static COMPILED: Cell<usize> = const { Cell::new(0) };
}

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
}

const TYPES: [DataType; 10] = [
    DataType::U8,
    DataType::I8,
    DataType::U16,
    DataType::I16,
    DataType::U32,
    DataType::I32,
    DataType::U64,
    DataType::I64,
    DataType::F32,
    DataType::F64,
];

/// Pixels of a type: the ends of its range and values around 0, mixed with random ones.
fn pixels(rng: &mut Rng, dt: DataType, n: usize) -> RasterData {
    macro_rules! ints {
        ($t:ty, $v:ident) => {{
            let edges: Vec<$t> = [0i128, 1, -1, 2, 3, 7, -7, 100, 127, -128, 128, 200, 255, 256, -129, 32767, -32768, 65535]
                .into_iter()
                .filter_map(|x| <$t>::try_from(x).ok())
                .chain([<$t>::MIN, <$t>::MAX, <$t>::MIN.wrapping_add(1), <$t>::MAX - 1])
                .collect();
            RasterData::$v(
                (0..n)
                    .map(|_| match rng.below(4) {
                        0 => rng.next() as $t,
                        1 => (rng.below(21) as i64 - 10) as $t,
                        _ => *rng.pick(&edges),
                    })
                    .collect(),
            )
        }};
    }
    macro_rules! floats {
        ($t:ty, $v:ident) => {{
            let edges: Vec<$t> = vec![
                0.0,
                -0.0,
                1.0,
                -1.0,
                0.5,
                -0.5,
                2.5,
                -2.5,
                <$t>::NAN,
                <$t>::INFINITY,
                <$t>::NEG_INFINITY,
                <$t>::MIN_POSITIVE,
                1e-45 as $t,
                3.4e38 as $t,
                -3.4e38 as $t,
                <$t>::MAX,
                65504.0,
                65520.0,
                255.5,
                -128.5,
                1e10,
                4294967296.0,
                9.3e18,
                1.0e19,
            ];
            RasterData::$v(
                (0..n)
                    .map(|_| match rng.below(4) {
                        0 => <$t>::from_bits(rng.next() as _),
                        1 => ((rng.next() % 2_000_001) as f64 / 1000.0 - 1000.0) as $t,
                        _ => *rng.pick(&edges),
                    })
                    .collect(),
            )
        }};
    }
    match dt {
        DataType::U8 => ints!(u8, U8),
        DataType::I8 => ints!(i8, I8),
        DataType::U16 => ints!(u16, U16),
        DataType::I16 => ints!(i16, I16),
        DataType::U32 => ints!(u32, U32),
        DataType::I32 => ints!(i32, I32),
        DataType::U64 => ints!(u64, U64),
        DataType::I64 => ints!(i64, I64),
        DataType::F32 => floats!(f32, F32),
        DataType::F64 => floats!(f64, F64),
    }
}

/// A raster of one band, with a nodata value among its pixels (exact in `f64`).
fn raster(rng: &mut Rng, dt: DataType, w: usize, h: usize, with_nodata: bool) -> RasterDataset {
    let data = pixels(rng, dt, w * h);
    let nodata = with_nodata.then(|| {
        let v = data.to_f64_vec();
        let pick = v[rng.below(v.len())];
        if pick.is_finite() && (pick as i64 as f64 == pick || dt == DataType::F32 || dt == DataType::F64) { pick } else { 0.0 }
    });
    let grid = Grid { width: w, height: h, geo_transform: [0.0, 1.0, 0.0, h as f64, 0.0, -1.0] };
    build_raster_data(grid, data, 1, nodata, &crate::crs::SpatialRef::default()).unwrap()
}

/// The bits of every pixel, the same for every NaN: Rust does not specify the sign and payload
/// of the NaN that arithmetic on NaNs gives.
fn bits(d: &RasterData) -> Vec<u64> {
    match d {
        RasterData::U8(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::I8(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::U16(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::I16(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::U32(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::I32(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::U64(v) => v.clone(),
        RasterData::I64(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::F32(v) => v.iter().map(|x| if x.is_nan() { f32::NAN } else { *x }.to_bits() as u64).collect(),
        RasterData::F64(v) => v.iter().map(|x| if x.is_nan() { f64::NAN } else { *x }.to_bits()).collect(),
    }
}

fn same(a: &Result<RasterDataset>, b: &Result<RasterDataset>) -> std::result::Result<(), String> {
    match (a, b) {
        (Ok(a), Ok(b)) => {
            if a.raster.data_type != b.raster.data_type {
                return Err(format!("types {:?} and {:?}", a.raster.data_type, b.raster.data_type));
            }
            if a.nodata().map(f64::to_bits) != b.nodata().map(f64::to_bits) {
                return Err(format!("nodata {:?} and {:?}", a.nodata(), b.nodata()));
            }
            let (x, y) = (bits(&a.raster.data), bits(&b.raster.data));
            match x.iter().zip(&y).position(|(p, q)| p != q) {
                Some(i) => Err(format!("pixel {i}: {:#x} and {:#x}", x[i], y[i])),
                None if x.len() != y.len() => Err("lengths".into()),
                None => Ok(()),
            }
        }
        (Err(a), Err(b)) if a.to_string() == b.to_string() => Ok(()),
        (a, b) => Err(format!("{:?} and {:?}", a.as_ref().err().map(|e| e.to_string()), b.as_ref().err().map(|e| e.to_string()))),
    }
}

/// Compares the two engines; returns whether the compiled one ran.
pub(crate) fn check(inputs: &[CalcInput], o: &CalcOptions) -> bool {
    let before = COMPILED.with(Cell::get);
    let run = |compiled| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| calc_with(inputs, o, compiled)))
            .unwrap_or_else(|_| panic!("{:?} panicked (compiled: {compiled})", o.calc))
    };
    let compiled = run(true);
    let ran = COMPILED.with(Cell::get) > before;
    let interpreted = run(false);
    if let Err(e) = same(&compiled, &interpreted) {
        let types: Vec<_> = inputs.iter().map(|i| (i.name.clone(), i.ds.raster.data_type, i.ds.nodata())).collect();
        panic!("{:?} over {types:?} (output {:?}, nodata {:?}, hide {}): {e}", o.calc, o.output_type, o.nodata, o.hide_nodata);
    }
    ran
}

const NAMES: [&str; 3] = ["A", "B", "C"];
const TYPE_NAMES: [&str; 12] =
    ["bool", "uint8", "int8", "uint16", "int16", "uint32", "int32", "uint64", "int64", "float16", "float32", "float64"];

fn leaf(rng: &mut Rng) -> String {
    const LITERALS: [&str; 34] = [
        "0",
        "1",
        "2",
        "3",
        "-1",
        "7",
        "100",
        "127",
        "128",
        "200",
        "255",
        "256",
        "300",
        "-129",
        "65535",
        "65536",
        "2147483647",
        "4294967296",
        "9223372036854775807",
        "18446744073709551615",
        "0.5",
        "2.0",
        "-1.5",
        "1e10",
        "3.4e38",
        "1e300",
        "nan",
        "inf",
        "-0.0",
        "0.1",
        "True",
        "False",
        "pi",
        "float32(2.5)",
    ];
    if rng.below(5) < 3 { rng.pick(&NAMES).to_string() } else { rng.pick(&LITERALS).to_string() }
}

/// A random expression.
fn expr(rng: &mut Rng, depth: usize) -> String {
    if depth == 0 || rng.below(5) == 0 {
        return leaf(rng);
    }
    let mut e = || expr(rng, depth - 1);
    let (a, b, c) = (e(), e(), e());
    const BIN: [&str; 16] = ["+", "-", "*", "/", "//", "%", "**", "&", "|", "^", "<", "<=", ">", ">=", "==", "!="];
    const UN: [&str; 30] = [
        "abs",
        "sqrt",
        "exp",
        "log",
        "log10",
        "sin",
        "arctan",
        "tanh",
        "cbrt",
        "degrees",
        "rint",
        "fabs",
        "reciprocal",
        "floor",
        "ceil",
        "trunc",
        "round",
        "isnan",
        "isinf",
        "isfinite",
        "signbit",
        "sign",
        "square",
        "negative",
        "positive",
        "invert",
        "logical_not",
        "expm1",
        "log1p",
        "arccosh",
    ];
    const BIN_FN: [&str; 17] = [
        "minimum",
        "maximum",
        "fmin",
        "fmax",
        "fmod",
        "arctan2",
        "hypot",
        "copysign",
        "logical_and",
        "logical_or",
        "logical_xor",
        "add",
        "subtract",
        "multiply",
        "divide",
        "floor_divide",
        "power",
    ];
    match rng.below(14) {
        0..=3 => format!("({a} {} {b})", rng.pick(&BIN)),
        4 => format!("({a} ** {})", rng.pick(&["2", "0.5", "-1", "1", "2.0", "3", "0"])),
        5 => format!("({}{a})", rng.pick(&["-", "~", "+", "not "])),
        6 => format!("({a} {} {b} {} {c})", rng.pick(&["<", "<=", "=="]), rng.pick(&["<", ">=", "!="])),
        7 => format!("({a} {} {b})", rng.pick(&["and", "or"])),
        8 => format!("where({a}, {b}, {c})"),
        9 => format!("clip({a}, {b}, {c})"),
        // `signbit` and `copysign` read the sign of a NaN, which is not specified: not of NaNs.
        10 => match *rng.pick(&UN) {
            "signbit" => format!("signbit(where(isnan({a}), 0, {a}))"),
            f => format!("{f}({a})"),
        },
        11 => match *rng.pick(&BIN_FN) {
            "copysign" => format!("copysign({a}, where(isnan({b}), 0, {b}))"),
            f => format!("{f}({a}, {b})"),
        },
        12 => match rng.below(4) {
            0 => format!("{a}.astype({})", rng.pick(&TYPE_NAMES)),
            1 => format!("{}({a})", rng.pick(&TYPE_NAMES[1..])),
            2 => format!("round({a}, {})", rng.pick(&["1", "2", "-1", "-2", "0", "decimals=3"])),
            _ => format!("{}({a}, {b}, {c})", rng.pick(&["min", "max"])),
        },
        _ => format!("({a} {} {b})", rng.pick(&["+", "-", "*", "/"])),
    }
}

fn input<'a>(name: &str, ds: &'a RasterDataset) -> CalcInput<'a> {
    CalcInput { name: name.into(), ds, band: 1 }
}

/// Random expressions over random inputs: the same pixels (bits), type, nodata value or error.
/// `TERRIO_CALC_CASES` and `TERRIO_CALC_SEED` set the number of cases (1500) and the seed, for
/// longer runs.
#[test]
fn random_expressions_match_the_interpreter() {
    let env = |k: &str, default: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(default);
    let mut rng = Rng(env("TERRIO_CALC_SEED", 0x9e37_79b9_7f4a_7c15) | 1);
    let (mut cases, mut compiled) = (0, 0);
    for case in 0..env("TERRIO_CALC_CASES", 1500) {
        // Most rasters span several blocks (and a partial one); some are a few pixels.
        let (w, h) = if case % 4 == 0 { (1 + rng.below(9), 1 + rng.below(4)) } else { (67, 70) };
        let rasters: Vec<RasterDataset> = (0..3)
            .map(|_| {
                let (dt, nodata) = (*rng.pick(&TYPES), rng.below(3) == 0);
                raster(&mut rng, dt, w, h, nodata)
            })
            .collect();
        let depth = 1 + rng.below(4);
        let inputs: Vec<CalcInput> = NAMES.iter().zip(&rasters).map(|(n, d)| input(n, d)).collect();
        let o = CalcOptions {
            calc: vec![expr(&mut rng, depth)],
            output_type: if rng.below(2) == 0 { None } else { Some(*rng.pick(&TYPES)) },
            nodata: *rng.pick(&[
                CalcNodata::Default,
                CalcNodata::None,
                CalcNodata::Value(-9999.0),
                CalcNodata::Value(f64::NAN),
                CalcNodata::Value(1e40),
            ]),
            hide_nodata: rng.below(4) == 0,
            ..Default::default()
        };
        cases += 1;
        compiled += check(&inputs, &o) as usize;
    }
    // Many random expressions are errors (a boolean `-`, an integer out of range...), which
    // only the interpreter reports; most others compile.
    println!("{compiled} of {cases} cases compiled");
    assert!(compiled * 2 > cases, "{compiled} of {cases} compiled");
}

/// Each typing rule of the interpreter, compiled: NumPy's promotion, NEP 50's weak Python
/// numbers, wrapping integer arithmetic, integer division by zero, `float16` results,
/// conversions, nodata masking and blending, and GDAL's conversion to the output type.
#[test]
fn typing_rules_compile_and_match_the_interpreter() {
    let mut rng = Rng(42);
    let cases: &[(&str, &[DataType])] = &[
        // Promotion of two arrays (u8 + i16 is i16, u16 + i16 is i32, u64 + i64 is f64...).
        ("A + B", &[DataType::U8, DataType::I16]),
        ("A + B", &[DataType::U16, DataType::I16]),
        ("A + B", &[DataType::U32, DataType::I32]),
        ("A + B", &[DataType::U64, DataType::I64]),
        ("A * B", &[DataType::I8, DataType::F32]),
        ("A - B", &[DataType::I32, DataType::F32]),
        ("A - B", &[DataType::F32, DataType::F64]),
        // Weak Python numbers: `A + 1` keeps A's type, a float makes integers float64, a
        // number out of the type's range is an error, comparisons with one are exact.
        ("A + 1", &[DataType::U8]),
        ("A * 0.5", &[DataType::U16]),
        ("A + 1.5", &[DataType::F32]),
        ("A + 300", &[DataType::U8]),
        ("A > 300", &[DataType::U8]),
        ("A <= -1", &[DataType::U32]),
        ("A == 18446744073709551615", &[DataType::I64]),
        ("A * 1e300", &[DataType::F32]),
        // Wrapping integer arithmetic.
        ("A + B", &[DataType::U8, DataType::U8]),
        ("A * B", &[DataType::I32, DataType::I32]),
        ("-A", &[DataType::I8]),
        ("~A", &[DataType::U16]),
        ("abs(A)", &[DataType::I64]),
        ("A ** 3", &[DataType::I16]),
        ("A ** B", &[DataType::I16, DataType::U8]),
        ("square(A)", &[DataType::U32]),
        // Division: integers by zero give 0 (`//`, `%`, `fmod`), `/` is float64, floats
        // follow IEEE 754 and Python's floored division and modulo.
        ("A // B", &[DataType::I16, DataType::I16]),
        ("A % B", &[DataType::I32, DataType::I8]),
        ("fmod(A, B)", &[DataType::I64, DataType::I64]),
        ("A // 0", &[DataType::U8]),
        ("A / B", &[DataType::U8, DataType::I16]),
        ("A // B", &[DataType::F32, DataType::F32]),
        ("A % B", &[DataType::F64, DataType::F32]),
        ("A / 0", &[DataType::F32]),
        // float16: functions of 8-bit integers, float32 of 16-bit ones; casts and powers.
        ("sqrt(A)", &[DataType::U8]),
        ("sqrt(A)", &[DataType::I16]),
        ("log(A) + 1", &[DataType::I8]),
        ("arctan2(A, B)", &[DataType::U8, DataType::I8]),
        ("A.astype(float16) * B", &[DataType::F32, DataType::U8]),
        ("float16(A) ** 0.5", &[DataType::F64]),
        ("float16(A) ** -1", &[DataType::I32]),
        ("float16(A) + float16(B)", &[DataType::F32, DataType::F64]),
        ("round(float16(A), 2)", &[DataType::F32]),
        // Conversions: float to integer (NaN, out of range), 64-bit integers to float.
        ("A.astype(int16)", &[DataType::F32]),
        ("A.astype(uint32)", &[DataType::F64]),
        ("A.astype(float32)", &[DataType::I64]),
        ("A.astype(bool) + B", &[DataType::F32, DataType::U8]),
        // Comparisons and logic with NaN.
        ("(A < B) | (A != A)", &[DataType::F32, DataType::F32]),
        ("A > 0 and B < 0 or not A", &[DataType::F64, DataType::I8]),
        ("where(A > B, A, B - 1)", &[DataType::F32, DataType::I16]),
        ("where(A, 1, 2)", &[DataType::F32]),
        ("clip(A, 0, 300)", &[DataType::U8]),
        ("minimum(A, B)", &[DataType::F32, DataType::F32]),
        ("fmax(A, B)", &[DataType::F64, DataType::F32]),
        ("max(A, B, 0.5)", &[DataType::I16, DataType::U8]),
        ("(B.astype(float32) - A) / (B.astype(float32) + A)", &[DataType::U16, DataType::U16]),
        ("(B - A) / (B + A)", &[DataType::U16, DataType::U16]),
        ("A ** 2", &[DataType::F32]),
        ("A ** 0.5", &[DataType::F32]),
    ];
    for (calc, types) in cases {
        for nodata in [false, true] {
            for (output_type, out_nodata) in [
                (None, CalcNodata::Default),
                (Some(DataType::U8), CalcNodata::Default),
                (Some(DataType::I16), CalcNodata::Value(-32768.0)),
                (Some(DataType::F32), CalcNodata::Value(f64::NAN)),
                (Some(DataType::U64), CalcNodata::Default),
                (None, CalcNodata::None),
            ] {
                let rasters: Vec<RasterDataset> = types.iter().map(|t| raster(&mut rng, *t, 67, 70, nodata)).collect();
                let inputs: Vec<CalcInput> = NAMES.iter().zip(&rasters).map(|(n, d)| input(n, d)).collect();
                let o = CalcOptions { calc: vec![calc.to_string()], output_type, nodata: out_nodata, ..Default::default() };
                let ran = check(&inputs, &o);
                // `A + 300` is an error, which the interpreter reports.
                assert!(ran || *calc == "A + 300", "{calc} over {types:?} did not compile");
            }
        }
    }
}

/// Nodata blending as `gdal_calc.py` blends: a masked pixel is `result * 0 + nodata`, so it
/// is NaN where the result is NaN or infinite.
#[test]
fn masked_pixels_blend_infinite_results_to_nan() {
    let grid = Grid { width: 4, height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
    let a = build_raster_data(grid, RasterData::F32(vec![0.0, 1.0, -5.0, 2.0]), 1, Some(-5.0), &Default::default()).unwrap();
    let b = build_raster_data(grid, RasterData::F32(vec![0.0, 0.0, 0.0, -5.0]), 1, Some(-5.0), &Default::default()).unwrap();
    let o = CalcOptions { calc: vec!["A / B".into()], ..Default::default() };
    let inputs = [input("A", &a), input("B", &b)];
    assert!(check(&inputs, &o));
    let out = calc_with(&inputs, &o, true).unwrap();
    let RasterData::F32(v) = &out.raster.data else { panic!("float32") };
    assert!(v[0].is_nan() && v[1] == f32::INFINITY);
    // A masked pixel whose quotient is infinite (-5 / 0, A's nodata) is NaN, not the nodata
    // value; one whose quotient is finite (2 / -5, B's nodata) is the nodata value.
    assert!(v[2].is_nan());
    assert_eq!(v[3], f32::MAX);
}

/// The nodata masks of many inputs count towards a program's size: `A` over 512 inputs with
/// nodata is left to the interpreter, which gives the same output.
#[test]
fn masks_of_many_inputs_bound_a_program() {
    let grid = Grid { width: 2, height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
    let a = build_raster_data(grid, RasterData::F64(vec![1.0, -5.0]), 1, Some(-5.0), &Default::default()).unwrap();
    let names: Vec<String> = (0..512).map(|i| format!("I{i}")).collect();
    let mut inputs: Vec<CalcInput> = names.iter().map(|n| input(n, &a)).collect();
    inputs[0].name = "A".into();
    let o = CalcOptions { calc: vec!["A".into()], ..Default::default() };
    assert!(!check(&inputs, &o), "512 masks were compiled");
    assert!(check(&inputs[..64], &o), "64 masks were not compiled");
}

/// A raster whose declared type is not the type of its values is left to the interpreter,
/// which reads the values it holds, instead of panicking.
#[test]
fn a_declared_type_unlike_the_values_is_interpreted() {
    let grid = Grid { width: 2, height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
    let mut a = build_raster_data(grid, RasterData::U8(vec![7, 8]), 1, None, &Default::default()).unwrap();
    a.raster.data_type = DataType::I16;
    let o = CalcOptions { calc: vec!["A".into()], ..Default::default() };
    assert!(!check(&[input("A", &a)], &o));
}

/// The expressions of the real-data comparison (`ops::calc::engines`, with `TERRIO_TEST_DATA`)
/// compile over inputs of its files' types: Byte bands with nodata 0 (Landsat), Int16 without
/// nodata (SRTM) and Float64 with NaN nodata (a DEM). This checks it without the files. (The
/// tests of `tests/dem_calc_real_data.rs` check `calc` against GDAL 3.12's outputs, and cannot
/// see which engine ran.)
#[test]
fn the_real_data_expressions_compile() {
    let grid = Grid { width: 67, height: 70, geo_transform: [0.0, 1.0, 0.0, 70.0, 0.0, -1.0] };
    let mut rng = Rng(7);
    let band = |rng: &mut Rng, dt: DataType, nodata: Option<f64>| {
        build_raster_data(grid, pixels(rng, dt, 67 * 70), 1, nodata, &Default::default()).unwrap()
    };
    let (red, nir) = (band(&mut rng, DataType::U8, Some(0.0)), band(&mut rng, DataType::U8, Some(0.0)));
    for (expr, ty) in [
        ("(B.astype(float32) - A) / (B.astype(float32) + A)", Some(DataType::F32)),
        ("(B - A) / (B + A)", None),
        ("where((B - A) / (B + A) > 0.3, 2, where((B - A) / (B + A) > 0.1, 1, 0))", Some(DataType::U8)),
        ("A + B", None),
        ("clip(B * 1.0 / maximum(A, 1), 0, 10)", Some(DataType::F32)),
        ("sqrt(A * A + B * B) // 3", Some(DataType::I16)),
    ] {
        let o = CalcOptions { calc: vec![expr.into()], output_type: ty, ..Default::default() };
        assert!(check(&[input("A", &red), input("B", &nir)], &o), "{expr} over Byte bands did not compile");
    }
    for dem in [band(&mut rng, DataType::I16, None), band(&mut rng, DataType::F64, Some(f64::NAN))] {
        for (expr, ty) in [
            ("where(A > 2000, A / 7, -A)", None),
            ("where(A > 500, A - 500, 0)", None),
            ("(A > 250) * 1 + (A > 500) * 1 + (A > 1000) * 1", Some(DataType::U8)),
            ("round(A * 3.28084, 1)", Some(DataType::F32)),
            ("clip((A - 100) / 10, 0, 254)", Some(DataType::U8)),
            ("A ** 2 % 1000 - log1p(abs(A))", None),
        ] {
            let o = CalcOptions { calc: vec![expr.into()], output_type: ty, ..Default::default() };
            let t = dem.raster.data_type;
            assert!(check(&[input("A", &dem)], &o), "{expr} over {t:?} did not compile");
        }
    }
}

/// A name used as `astype`'s type is a type, not a read of the input of that name: an
/// expression reading no input is folded as the interpreter evaluates it (a pixel was 8388610
/// instead of 8388609 when `astype(8388609, float32)` was computed in a float32 register).
#[test]
fn type_names_are_not_reads_of_inputs_of_that_name() {
    let mut rng = Rng(19);
    let a = raster(&mut rng, DataType::F32, 5, 3, false);
    for calc in ["astype(8388609, float32) + float32(0)", "astype(8388609, dtype=float32) + 0", "astype(16777217, float64) * 1"] {
        for output_type in [Some(DataType::I32), None] {
            let o = CalcOptions { calc: vec![calc.into()], output_type, ..Default::default() };
            assert!(check(&[input("float32", &a)], &o), "{calc} ({output_type:?}) did not compile");
        }
    }
    // A real read of the input named `float32` still compiles.
    let o = CalcOptions { calc: vec!["astype(float32, float64) + float32".into()], ..Default::default() };
    assert!(check(&[input("float32", &a)], &o));
}

/// `signbit` and `copysign` read the sign of a NaN, which Rust does not specify for a NaN that
/// arithmetic makes (`A / A` of a zero): over such values they are left to the interpreter, so
/// both engines give the same finite result. Over inputs as stored they compile.
#[test]
fn signs_of_made_nans_are_left_to_the_interpreter() {
    let grid = Grid { width: 4, height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
    let nan = f32::from_bits(0xffc0_0001);
    let a = build_raster_data(grid, RasterData::F32(vec![0.0, 2.0, nan, -1.0]), 1, None, &Default::default()).unwrap();
    for calc in ["signbit(A / A)", "copysign(1, A / A)", "copysign(A, sqrt(A))", "signbit(A - A) * 1"] {
        let o = CalcOptions { calc: vec![calc.into()], ..Default::default() };
        assert!(!check(&[input("A", &a)], &o), "{calc} was compiled");
    }
    for calc in ["signbit(A)", "copysign(2, A)", "copysign(A * 3, A)"] {
        let o = CalcOptions { calc: vec![calc.into()], ..Default::default() };
        assert!(check(&[input("A", &a)], &o), "{calc} did not compile");
    }
}

/// Without an output nodata value, the inputs' nodata masks are not built: `A` over 512 inputs
/// with nodata compiles.
#[test]
fn no_masks_without_an_output_nodata() {
    let grid = Grid { width: 2, height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
    let a = build_raster_data(grid, RasterData::F64(vec![1.0, -5.0]), 1, Some(-5.0), &Default::default()).unwrap();
    let names: Vec<String> = (0..512).map(|i| format!("I{i}")).collect();
    let mut inputs: Vec<CalcInput> = names.iter().map(|n| input(n, &a)).collect();
    inputs[0].name = "A".into();
    let o = CalcOptions { calc: vec!["A".into()], nodata: CalcNodata::None, ..Default::default() };
    assert!(check(&inputs, &o));
}

/// The compiled engine copies a stored NaN's bits (sign and payload) where it does no
/// arithmetic, as the interpreter does.
#[test]
fn nans_pass_through_with_their_bits() {
    let grid = Grid { width: 3, height: 1, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
    let nans = [f64::from_bits(0xfff8_0000_0000_1234), f64::from_bits(0x7ff8_dead_beef_0001), 1.5];
    let a = build_raster_data(grid, RasterData::F64(nans.to_vec()), 1, None, &Default::default()).unwrap();
    let o = CalcOptions { calc: vec!["A".into()], nodata: CalcNodata::None, ..Default::default() };
    assert!(check(&[input("A", &a)], &o));
    for compiled in [true, false] {
        let out = calc_with(&[input("A", &a)], &o, compiled).unwrap();
        let RasterData::F64(v) = &out.raster.data else { panic!("float64") };
        let got: Vec<u64> = v.iter().map(|x| x.to_bits()).collect();
        assert_eq!(got, nans.map(f64::to_bits), "compiled: {compiled}");
    }
}

/// Inputs of a type that is not loaded from a slice (`float16`, `bool`) are left to the
/// interpreter.
#[test]
fn inputs_of_types_without_slices_are_interpreted() {
    use super::super::expr::Expr;
    let e = Expr::parse("A + 1").unwrap();
    for (dt, compiled) in [(super::DType::F16, false), (super::DType::Bool, false), (super::DType::F32, true)] {
        let inputs = [super::Input { name: "A".into(), dt, nodata: Some(0.0) }];
        assert_eq!(super::compile(&e, &inputs, Some(&super::Val::Float(-1.0))).is_some(), compiled, "{dt:?}");
    }
}

/// Common subexpressions are computed once.
#[test]
fn common_subexpressions_are_shared() {
    use super::super::expr::Expr;
    let e = Expr::parse("where(where((A - B) > 0.5, A - B, 0) > 2.0, 3, where(where((A - B) > 0.5, A - B, 0) > 1.0, 2, 1))").unwrap();
    let inputs = ["A", "B"].map(|n| super::Input { name: n.into(), dt: super::DType::F32, nodata: None });
    let p = super::compile(&e, &inputs, None).unwrap();
    // A, B, A - B, > 0.5, where, > 2.0, > 1.0, and the inner and outer wheres: no node twice.
    assert!(p.nodes.len() <= 10, "{:?}", p.nodes);
    // The shared `where((A - B) > 0.5, A - B, 0)` is computed once: three selects in all.
    let selects = p.nodes.iter().filter(|n| matches!(n.instr, super::Instr::Select(..))).count();
    assert_eq!(selects, 3, "{:?}", p.nodes);
    // Each instruction is distinct.
    for (i, n) in p.nodes.iter().enumerate() {
        assert!(p.nodes[..i].iter().all(|m| format!("{m:?}") != format!("{n:?}")), "{n:?} twice in {:?}", p.nodes);
    }
}

/// The steps of an expression share registers: a sum of any number of terms takes as many, and none is
/// written while its result is still to be read.
#[test]
fn steps_share_registers() {
    use super::super::expr::Expr;
    let inputs = [super::Input { name: "A".into(), dt: super::DType::F32, nodata: Some(-9999.0) }];
    let nodata = super::Val::Float(255.0);
    let program = |terms: usize| {
        let sum: Vec<String> = (0..terms).map(|i| format!("(A>{i})*1")).collect();
        super::compile(&Expr::parse(&sum.join("+")).unwrap(), &inputs, Some(&nodata)).unwrap()
    };
    let (few, many) = (program(3), program(40));
    assert!(many.nodes.len() > 100);
    assert_eq!(few.registers.len(), many.registers.len());
    assert!(many.registers.len() <= 10, "{:?}", many.registers);
    // The node whose result each register holds.
    let mut held = vec![None; many.registers.len()];
    for (i, node) in many.nodes.iter().enumerate() {
        assert!(node.instr.takes().all(|r| held[many.slots[r]] == Some(r) && many.slots[r] != many.slots[i]), "{i}: {node:?}");
        assert_eq!(many.registers[many.slots[i]], node.dt);
        held[many.slots[i]] = Some(i);
    }
    assert_eq!(held[many.slots[many.out]], Some(many.out));
}

/// Rasters of several parallel parts, and one whose last chunk has one pixel (evaluated by the
/// interpreter, where an array of one pixel is a number).
#[test]
fn large_rasters_match_the_interpreter() {
    let mut rng = Rng(7);
    let o = |calc: &str| CalcOptions { calc: vec![calc.into()], ..Default::default() };
    let (a, b) = (raster(&mut rng, DataType::F32, 1021, 771, true), raster(&mut rng, DataType::I16, 1021, 771, true));
    let inputs = [input("A", &a), input("B", &b)];
    assert!(check(&inputs, &o("where(A > B, A - B, B / 7)")));
    let mut values: Vec<f32> = (0..262_145).map(|i| (i % 97) as f32).collect();
    let grid = Grid { width: 1, height: values.len(), geo_transform: [0.0, 1.0, 0.0, 0.0, 0.0, -1.0] };
    let a = build_raster_data(grid, RasterData::F32(values.clone()), 1, None, &Default::default()).unwrap();
    *values.last_mut().unwrap() = 0.5;
    let b = build_raster_data(grid, RasterData::F32(values), 1, None, &Default::default()).unwrap();
    assert!(!check(&[input("A", &a), input("B", &b)], &o("A ** B")));
}

/// Integer results of every type (the ends of its range included) written to every output type,
/// narrower ones clamping: the same pixels as the interpreter writes.
#[test]
fn integer_results_convert_to_every_output_type_like_the_interpreter() {
    let mut rng = Rng(11);
    for dt in TYPES.into_iter().filter(|t| !matches!(t, DataType::F32 | DataType::F64)) {
        let (a, b) = (raster(&mut rng, dt, 67, 70, false), raster(&mut rng, dt, 67, 70, true));
        let inputs = [input("A", &a), input("B", &b)];
        for out in TYPES {
            for calc in ["A", "A + B", "A * B - 3"] {
                let o = CalcOptions { calc: vec![calc.into()], output_type: Some(out), ..Default::default() };
                assert!(check(&inputs, &o), "{calc} of {dt:?} to {out:?} did not compile");
            }
        }
    }
}

/// Integer unary operations and comparisons (whose booleans are written as 0 or 1) of every input
/// type written to every output type: the same pixels as the interpreter writes.
#[test]
fn integer_unary_operations_and_comparisons_match_the_interpreter() {
    let mut rng = Rng(19);
    for dt in TYPES.into_iter().filter(|t| !matches!(t, DataType::F32 | DataType::F64)) {
        let (a, b) = (raster(&mut rng, dt, 67, 70, false), raster(&mut rng, dt, 67, 70, true));
        let inputs = [input("A", &a), input("B", &b)];
        for out in TYPES {
            for calc in ["abs(A)", "-A", "~A", "sign(A)", "abs(A) > 100", "A < B"] {
                let o = CalcOptions { calc: vec![calc.into()], output_type: Some(out), ..Default::default() };
                assert!(check(&inputs, &o), "{calc} of {dt:?} to {out:?} did not compile");
            }
        }
    }
}

/// Boolean results of floating-point inputs holding NaN, with and without nodata, written to
/// integer and floating-point output types: 0 or 1, never a NaN, as the interpreter writes them.
#[test]
fn float_comparisons_with_nan_match_the_interpreter() {
    let mut rng = Rng(23);
    for dt in [DataType::F32, DataType::F64] {
        for with_nodata in [false, true] {
            let (a, b) = (raster(&mut rng, dt, 67, 70, with_nodata), raster(&mut rng, dt, 67, 70, with_nodata));
            let inputs = [input("A", &a), input("B", &b)];
            for out in [DataType::U8, DataType::I16, DataType::F32, DataType::F64] {
                for hide_nodata in [false, true] {
                    for calc in ["A < B", "A == A", "A != A", "(A > 0) & (B > 0)", "~(A > 0)", "where(A > 0, A > 1, B > 1)"] {
                        let o = CalcOptions { calc: vec![calc.into()], output_type: Some(out), hide_nodata, ..Default::default() };
                        assert!(check(&inputs, &o), "{calc} of {dt:?} to {out:?} did not compile");
                    }
                }
            }
        }
    }
}

/// Every band of one input, each with its own nodata value, with a band of another.
#[test]
fn all_bands_match_the_interpreter() {
    let mut rng = Rng(11);
    let (w, h) = (67, 70);
    for dt in [DataType::U8, DataType::I16, DataType::F32] {
        let grid = Grid { width: w, height: h, geo_transform: [0.0, 1.0, 0.0, h as f64, 0.0, -1.0] };
        let mut a = build_raster_data(grid, pixels(&mut rng, dt, 3 * w * h), 3, None, &Default::default()).unwrap();
        a.band_nodata = vec![Some(0.0), Some(7.0), None];
        let b = raster(&mut rng, DataType::U16, w, h, true);
        for calc in ["A + B", "where(A > 2, A, B)"] {
            let o = CalcOptions { calc: vec![calc.into()], all_bands: Some("A".into()), ..Default::default() };
            assert!(check(&[input("A", &a), input("B", &b)], &o));
        }
    }
}

/// Inputs named as constants, functions and data types.
#[test]
fn inputs_named_as_constants_functions_and_types_match_the_interpreter() {
    let mut rng = Rng(13);
    let (a, b) = (raster(&mut rng, DataType::I16, 67, 70, false), raster(&mut rng, DataType::F32, 67, 70, true));
    for (name, calc) in
        [("e", "e + pi"), ("pi", "pi * e"), ("int8", "B.astype(int8) + int8"), ("sqrt", "sqrt(sqrt) + B"), ("nan", "nan > 0")]
    {
        let o = CalcOptions { calc: vec![calc.into()], ..Default::default() };
        assert!(check(&[input(name, &a), input("B", &b)], &o), "{calc} with an input named {name} did not compile");
    }
}

/// The compiler runs on the caller's stack, to a depth bounded by [`MAX_NODES`](super::MAX_NODES):
/// from a thread with a 1 MiB stack, the deepest expression it accepts (a left spine of 127
/// additions, 255 nodes, in chains short enough for the parser) compiles, one more addition is
/// declined, and the parser's deepest expression (2016 additions) is declined before any
/// recursion.
#[test]
#[cfg(not(target_family = "wasm"))]
fn large_expressions_are_left_to_the_interpreter() {
    use super::super::expr::Expr;
    let compiled = |terms: usize| {
        let e = Expr::parse(&vec!["A"; terms].join(" or ")).unwrap();
        super::compile(&e, &[super::Input { name: "A".into(), dt: super::DType::U8, nodata: None }], None).is_some()
    };
    assert!(compiled(super::MAX_NODES - 1) && !compiled(super::MAX_NODES));
    // 120 nested additions (241 nodes) compile; the 2016 additions of the 64-deep expression do
    // not.
    let nested = |outer: usize| (64 - outer..64).rev().fold("A".to_string(), |s, d| format!("({s}{})", "+A".repeat(63 - d)));
    let run = move || {
        let mut rng = Rng(17);
        let a = raster(&mut rng, DataType::U8, 67, 70, false);
        let o = CalcOptions { calc: vec![nested(16)], ..Default::default() };
        assert!(check(&[input("A", &a)], &o));
        // 127 additions down one left spine (255 nodes, the most that compile) compile; 128 do not.
        let spine = |additions: usize| format!("{}{}", nested(16), "+A".repeat(additions - 120));
        let o = CalcOptions { calc: vec![spine(127)], ..Default::default() };
        assert!(check(&[input("A", &a)], &o));
        let o = CalcOptions { calc: vec![spine(128)], ..Default::default() };
        assert!(!check(&[input("A", &a)], &o));
        let deep = Expr::parse(&nested(64)).unwrap();
        assert_eq!(deep.names(), vec!["A"]);
        assert!(super::compile(&deep, &[super::Input { name: "A".into(), dt: super::DType::U8, nodata: None }], None).is_none());
        let lookup = |_: &str| Some(super::super::eval::Val::Int(1));
        assert!(matches!(super::super::eval::Evaluator { lookup: &lookup }.eval(&deep).unwrap(), super::super::eval::Val::Int(2017)));
    };
    std::thread::Builder::new().stack_size(1 << 20).spawn(run).unwrap().join().unwrap();
}

/// The interpreter's typing functions read only the types of the stand-ins they are given: an
/// empty array types as an array of values.
#[test]
fn proxies_carry_only_types() {
    use super::super::eval::{self, Arr, DType, Data, Val};
    let empty = |dt| Val::Arr(Arr { dt, data: Data::B(Vec::new()) });
    let full = |dt: DType| Val::Arr(Arr { dt, data: Data::F(vec![1.0; 3]) });
    for (a, b) in [(DType::U8, DType::I16), (DType::F32, DType::I64), (DType::Bool, DType::F16), (DType::U64, DType::I8)] {
        assert_eq!(eval::result_type(&[&empty(a), &empty(b)]).ok(), eval::result_type(&[&full(a), &full(b)]).ok(), "{a:?} {b:?}");
        assert_eq!(eval::function_type(&empty(a), &empty(b)).ok(), eval::function_type(&full(a), &full(b)).ok(), "{a:?} {b:?}");
        assert_eq!(eval::result_type(&[&empty(a), &Val::Float(2.5)]).ok(), eval::result_type(&[&full(a), &Val::Float(2.5)]).ok(), "{a:?}");
    }
}

/// Each function the compiler accepts is one the interpreter's loops know: a name missing there
/// would panic at run time.
#[test]
fn compiled_functions_are_the_interpreters() {
    use super::super::eval::Fl;
    for f in super::FUNCTIONS {
        assert!(<f64 as Fl>::map_unary(f, &[0.5f64], |x| x, |x| x, &mut Vec::new()).is_some(), "{f} (float64)");
        assert!(<f32 as Fl>::map_unary(f, &[0.5f32], |x| x, |x| x, &mut Vec::new()).is_some(), "{f} (float32)");
    }
}

/// Floating-point functions and operators of two booleans: promoted as the interpreter promotes
/// them (the compiler's boolean arithmetic declines any operation that has no boolean form).
#[test]
fn float_operations_of_booleans_match_the_interpreter() {
    let mut rng = Rng(23);
    let (a, b) = (raster(&mut rng, DataType::U8, 9, 7, false), raster(&mut rng, DataType::U8, 9, 7, false));
    for calc in [
        "copysign(A > 3, B > 5)",
        "fmin(A > 3, B > 5)",
        "fmax(A > 3, B > 5)",
        "arctan2(A > 3, B > 5)",
        "hypot(A > 3, B > 5)",
        "(A > 3) / (B > 5)",
        "(A > 3) ^ (B > 5)",
    ] {
        let o = CalcOptions { calc: vec![calc.into()], ..Default::default() };
        assert!(check(&[input("A", &a), input("B", &b)], &o), "{calc} did not compile");
    }
}

/// Float results written to every integer type round half away from zero (half up to an
/// unsigned type) in the result's float type, saturate at the type's range and give 0 for NaN,
/// as the interpreter converts them: halves, values just under and over a half, each type's
/// limits and the next values past them, infinities, NaN and signed zeros, in Float32 and Float64.
#[test]
fn float_results_round_and_saturate_to_integer_outputs_as_the_interpreter() {
    let mut values = vec![
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        0.5,
        -0.5,
        1.5,
        -1.5,
        2.5,
        -2.5,
        0.49999997,
        -0.49999997,
        0.5000001,
        1e30,
        -1e30,
        f32::MAX as f64,
        1e300,
        -1e300,
        f64::MIN_POSITIVE,
    ];
    for dt in [DataType::U8, DataType::I8, DataType::U16, DataType::I16, DataType::U32, DataType::I32, DataType::U64, DataType::I64] {
        let (lo, hi) = crate::ops::type_range(dt);
        for limit in [lo, hi] {
            values.extend([limit, limit - 0.5, limit + 0.5, limit - 0.4999, limit + 0.4999, limit - 1.0, limit + 1.0]);
        }
    }
    let (w, h) = (values.len(), 1);
    let grid = Grid { width: w, height: h, geo_transform: [0.0, 1.0, 0.0, 1.0, 0.0, -1.0] };
    for source in [DataType::F32, DataType::F64] {
        let data = match source {
            DataType::F32 => RasterData::F32(values.iter().map(|v| *v as f32).collect()),
            _ => RasterData::F64(values.clone()),
        };
        let ds = build_raster_data(grid, data, 1, None, &crate::crs::SpatialRef::default()).unwrap();
        for output_type in
            [DataType::U8, DataType::I8, DataType::U16, DataType::I16, DataType::U32, DataType::I32, DataType::U64, DataType::I64]
        {
            let o = CalcOptions {
                calc: vec!["A * 1.0".into()],
                output_type: Some(output_type),
                nodata: CalcNodata::None,
                ..Default::default()
            };
            assert!(check(&[input("A", &ds)], &o), "{source:?} to {output_type:?} compiled");
        }
    }
}

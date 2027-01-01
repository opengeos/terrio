// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdal_translate.rst
// No code is translated from these sources.

//! `terrio translate`.

use super::rasterout::{OutputArgs, srs};
use std::ffi::OsString;
use terrio::ops::overview::OverviewSelection;
use terrio::ops::translate::{Scale, Size, TranslateOptions, translate_path_to_file};
use terrio::ops::{Resampling, parse_data_type};

fn flag_arity(s: &str) -> Option<usize> {
    if let Some(arity) = super::global_flag_arity(s) {
        return Some(arity);
    }
    match s {
        "-b" | "--band" | "--ot" | "--projwin-srs" | "-r" | "--resampling" | "--overview" | "--ovr" | "--exponent" | "--a-nodata"
        | "--a-srs" | "-f" | "--format" | "--of" | "--compress" | "--tile-size" | "--co" | "--metadata" | "--mo" => Some(1),
        "--outsize" | "--tr" => Some(2),
        "--srcwin" | "--projwin" | "--a-ullr" => Some(4),
        "--bigtiff" | "-h" | "--help" | "-V" | "--version" => Some(0),
        _ => None,
    }
}

/// Rewrites `terrio translate ... --scale [s0 s1] <input> <output>` so that positional
/// `<input>` and `<output>` arguments following a 0- or 2-argument `--scale` are not
/// consumed by clap as scale numbers.
pub fn rewrite_args(args: Vec<OsString>) -> Vec<OsString> {
    let words = super::command_words(&args);
    let sub_idx = match words.as_slice() {
        [(idx, "translate"), ..] | [(_, "raster"), (idx, "translate"), ..] => *idx,
        _ => return args,
    };
    let mut out = Vec::with_capacity(args.len());
    out.extend_from_slice(&args[..=sub_idx]);
    let mut pos_before = 0usize;
    let mut i = sub_idx + 1;
    while i < args.len() {
        let s = args[i].to_str();
        if s == Some("--") {
            out.extend_from_slice(&args[i..]);
            break;
        }
        if let Some(arity) = s.and_then(flag_arity) {
            let end = (i + 1 + arity).min(args.len());
            out.extend_from_slice(&args[i..end]);
            i = end;
            continue;
        }
        if s == Some("--scale") {
            let mut k = 0usize;
            while k < 4 && i + 1 + k < args.len() && args[i + 1 + k].to_str().is_some_and(|t| t.parse::<f64>().is_ok()) {
                k += 1;
            }
            let mut m = k;
            while i + 1 + m < args.len() && args[i + 1 + m].to_str().is_some_and(|t| !t.starts_with('-')) {
                m += 1;
            }
            // Count positional arguments after this `--scale` span.
            let mut pos_after = 0usize;
            let mut j = i + 1 + m;
            while j < args.len() {
                let sj = args[j].to_str();
                if sj == Some("--") {
                    pos_after += args.len() - (j + 1);
                    break;
                }
                if let Some(arity) = sj.and_then(flag_arity) {
                    j += 1 + arity;
                } else if sj.is_some_and(|t| t.starts_with('-')) {
                    j += 1;
                } else {
                    pos_after += 1;
                    j += 1;
                }
            }
            let need = 2usize.saturating_sub(pos_before + pos_after);
            let scale_len = if need > 0 && m >= need && matches!(m - need, 0 | 2 | 4) && m - need <= k {
                Some(m - need)
            } else if matches!(k, 0 | 2) && (1..=2).contains(&(m - k)) {
                Some(k)
            } else {
                None
            };
            if let Some(s_len) = scale_len
                && s_len < m
                && s_len < 4
            {
                out.extend_from_slice(&args[i + 1 + s_len..i + 1 + m]);
                out.extend_from_slice(&args[i..i + 1 + s_len]);
                pos_before += m - s_len;
                i += 1 + m;
                continue;
            }
        }
        if s.is_some_and(|t| !t.starts_with('-')) {
            pos_before += 1;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

#[derive(clap::Args)]
pub struct Args {
    /// The input raster.
    input: String,
    /// The output path.
    output: String,
    /// A band to keep, from 1; repeat for several.
    #[arg(short = 'b', long = "band")]
    bands: Vec<usize>,
    /// The output data type (Byte, Int16, UInt16, Int32, UInt32, Float32, Float64...).
    #[arg(long)]
    ot: Option<String>,
    /// A window in pixels.
    #[arg(action = clap::ArgAction::Set, long, num_args = 4, value_names = ["XOFF", "YOFF", "XSIZE", "YSIZE"], allow_negative_numbers = true)]
    srcwin: Option<Vec<f64>>,
    /// A window in georeferenced coordinates (or `--projwin-srs`).
    #[arg(action = clap::ArgAction::Set, long, num_args = 4, value_names = ["ULX", "ULY", "LRX", "LRY"], allow_negative_numbers = true)]
    projwin: Option<Vec<f64>>,
    /// The CRS of `--projwin`.
    #[arg(long = "projwin-srs", value_name = "CRS")]
    projwin_srs: Option<String>,
    /// The output size, in pixels or as a percentage (`50%`); 0 keeps the aspect ratio.
    #[arg(action = clap::ArgAction::Set, long, num_args = 2, value_names = ["WIDTH", "HEIGHT"])]
    outsize: Option<Vec<String>>,
    /// The output resolution. XRES is negative for a raster mirrored east to west.
    #[arg(action = clap::ArgAction::Set, long, num_args = 2, value_names = ["XRES", "YRES"], allow_negative_numbers = true)]
    tr: Option<Vec<f64>>,
    /// Resampling when resizing: near, bilinear, cubic, cubicspline, lanczos, average, rms, mode.
    #[arg(short = 'r', long = "resampling")]
    resampling: Option<String>,
    /// Source overview, as gdal_translate -ovr: AUTO (the one GDAL's RasterIO chooses for the
    /// output size), AUTO-n, NONE, or a level numbered from 0, read alone.
    #[arg(long, alias = "ovr", default_value = "AUTO")]
    overview: String,
    /// Rescale values: `--scale` (band min/max to the type's range), `--scale SRC_MIN SRC_MAX`, or
    /// `--scale SRC_MIN SRC_MAX DST_MIN DST_MAX`.
    #[arg(action = clap::ArgAction::Set, long, num_args = 0..=4, allow_negative_numbers = true)]
    scale: Option<Vec<f64>>,
    /// Apply a power function when rescaling.
    #[arg(long)]
    exponent: Option<f64>,
    /// Assign a nodata value, or `none` to remove it.
    #[arg(long = "a-nodata", allow_hyphen_values = true)]
    a_nodata: Option<String>,
    /// Assign a CRS.
    #[arg(long = "a-srs", value_name = "CRS")]
    a_srs: Option<String>,
    /// Assign the bounds.
    #[arg(action = clap::ArgAction::Set, long = "a-ullr", num_args = 4, value_names = ["ULX", "ULY", "LRX", "LRY"], allow_negative_numbers = true)]
    a_ullr: Option<Vec<f64>>,
    #[command(flatten)]
    out: OutputArgs,
}

pub fn run(a: Args) -> terrio::Result<()> {
    let overview = OverviewSelection::parse(&a.overview)?;
    let four = |v: &Option<Vec<f64>>| v.as_ref().map(|v| (v[0], v[1], v[2], v[3]));
    let scale = match a.scale.as_deref() {
        None => None,
        Some([]) => Some(Scale::default()),
        Some([s0, s1]) => Some(Scale { src: Some((*s0, *s1)), dst: None }),
        Some([s0, s1, d0, d1]) => Some(Scale { src: Some((*s0, *s1)), dst: Some((*d0, *d1)) }),
        Some(_) => return Err(terrio::Error::InvalidArgument("--scale takes 0, 2 or 4 values".into())),
    };
    let assign_nodata = match a.a_nodata.as_deref() {
        None => None,
        Some(s) if s.eq_ignore_ascii_case("none") => Some(None),
        Some(s) => Some(Some(s.parse().map_err(|_| terrio::Error::InvalidArgument(format!("invalid nodata value '{s}'")))?)),
    };
    let out_size = match &a.outsize {
        Some(v) => Some((Size::parse(&v[0])?, Size::parse(&v[1])?)),
        None => None,
    };
    let o = TranslateOptions {
        bands: a.bands,
        output_type: a.ot.as_deref().map(parse_data_type).transpose()?,
        src_win: four(&a.srcwin),
        proj_win: four(&a.projwin),
        proj_win_srs: srs(&a.projwin_srs)?,
        out_size,
        resolution: a.tr.as_ref().map(|v| (v[0], v[1])),
        resampling: a.resampling.as_deref().map(Resampling::parse).transpose()?,
        scale,
        exponent: a.exponent,
        assign_nodata,
        assign_srs: srs(&a.a_srs)?,
        assign_ullr: four(&a.a_ullr),
    };
    super::quiet_write(&a.output, || translate_path_to_file(&a.input, &o, overview, &a.output, &a.out.options()?))
}

#[cfg(test)]
mod tests {
    use super::rewrite_args;

    /// Rewriting must consume exactly the values the independently defined clap parser accepts.
    #[test]
    fn rewrite_arities_match_parser_options() {
        let command = <super::Args as clap::Args>::augment_args(clap::Command::new("translate"));
        for argument in command.get_arguments() {
            if argument.get_id() == "scale" || !argument.get_action().takes_values() {
                continue;
            }
            if argument.get_long().is_none() && argument.get_short().is_none() {
                continue;
            }
            let arity = argument.get_num_args().map_or(1, |range| {
                assert_eq!(range.min_values(), range.max_values(), "{} has variable arity", argument.get_id());
                range.max_values()
            });
            let longs = argument.get_long().into_iter().chain(argument.get_all_aliases().unwrap_or_default());
            for flag in longs {
                assert_eq!(super::flag_arity(&format!("--{flag}")), Some(arity), "--{flag}");
            }
            let shorts = argument.get_short().into_iter().chain(argument.get_all_short_aliases().unwrap_or_default());
            for flag in shorts {
                assert_eq!(super::flag_arity(&format!("-{flag}")), Some(arity), "-{flag}");
            }
        }
    }

    /// A raster mirrored east to west has a negative pixel width.
    #[test]
    fn a_resolution_can_be_negative() {
        let command = <super::Args as clap::Args>::augment_args(clap::Command::new("translate"));
        let matches = command.try_get_matches_from(["translate", "--tr", "-60", "60", "in.tif", "out.tif"]).unwrap();
        assert_eq!(matches.get_many::<f64>("tr").unwrap().copied().collect::<Vec<_>>(), [-60.0, 60.0]);
    }

    #[test]
    fn rewrites_scale_before_positional_paths() {
        for (input, expected) in [
            (
                vec!["terrio", "raster", "translate", "--scale", "in.tif", "out.tif"],
                vec!["terrio", "raster", "translate", "in.tif", "out.tif", "--scale"],
            ),
            (
                vec!["terrio", "translate", "--scale", "--", "in.tif", "out.tif"],
                vec!["terrio", "translate", "--scale", "--", "in.tif", "out.tif"],
            ),
            (
                vec!["terrio", "translate", "--ot", "Byte", "--scale", "in.tif", "out.tif"],
                vec!["terrio", "translate", "--ot", "Byte", "in.tif", "out.tif", "--scale"],
            ),
            (
                vec!["terrio", "translate", "--scale", "0", "1000", "in.tif", "out.tif"],
                vec!["terrio", "translate", "in.tif", "out.tif", "--scale", "0", "1000"],
            ),
            (
                vec!["terrio", "translate", "--scale", "0", "1000", "0", "255", "in.tif", "out.tif"],
                vec!["terrio", "translate", "--scale", "0", "1000", "0", "255", "in.tif", "out.tif"],
            ),
            (vec!["terrio", "translate", "--scale", "1e3", "out.tif"], vec!["terrio", "translate", "1e3", "out.tif", "--scale"]),
            (
                vec!["terrio", "translate", "--scale", "0", "1000", "1e3", "out.tif"],
                vec!["terrio", "translate", "1e3", "out.tif", "--scale", "0", "1000"],
            ),
            (
                vec!["terrio", "translate", "in.tif", "--a-nodata", "--scale", "none", "out.tif"],
                vec!["terrio", "translate", "in.tif", "--a-nodata", "--scale", "none", "out.tif"],
            ),
            (
                vec!["terrio", "info", "translate", "--scale", "0", "1000", "in.tif"],
                vec!["terrio", "info", "translate", "--scale", "0", "1000", "in.tif"],
            ),
        ] {
            let out: Vec<String> =
                rewrite_args(input.into_iter().map(Into::into).collect()).into_iter().map(|s| s.into_string().unwrap()).collect();
            assert_eq!(out, expected);
        }
    }
}

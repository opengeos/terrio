//! Shared pipeline parsing and execution. This module contains no algorithms.
use terrio::ops::pipeline::{InputKind, Pipeline, PipelineData, SavedOutputPolicy};
use terrio::{Error, Result};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum InputKindArg {
    Auto,
    Raster,
    Vector,
}

impl From<InputKindArg> for InputKind {
    fn from(kind: InputKindArg) -> Self {
        match kind {
            InputKindArg::Auto => Self::Auto,
            InputKindArg::Raster => Self::Raster,
            InputKindArg::Vector => Self::Vector,
        }
    }
}

#[derive(clap::Args)]
pub struct Args {
    /// Load a .gdalg.json definition instead of supplying steps.
    /// Saved write and checkpoint destinations are discarded unless explicitly allowed.
    #[arg(long, conflicts_with = "arguments")]
    load: Option<String>,
    /// Trust a loaded definition's write and overwrite options, including named checkpoints.
    #[arg(long)]
    allow_saved_outputs: bool,
    /// Save a GDAL-readable pipeline definition without evaluating the input.
    #[arg(long, conflicts_with = "output")]
    save: Option<String>,
    /// Replace or append the final output destination (useful with --load).
    #[arg(long)]
    output: Option<String>,
    /// Explicit input family: auto, raster or vector.
    #[arg(long, value_enum)]
    input_kind: Option<InputKindArg>,
    /// Replace the final output if it exists. Also available on each write step.
    #[arg(long)]
    overwrite: bool,
    /// Steps separated by !. Supported: read, filter, select, clip, resize,
    /// reproject, set-type, buffer, simplify, segmentize, swap-xy, dissolve,
    /// as-features, rasterize, materialize and write. Quote expressions as one argument.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    arguments: Vec<String>,
}
pub fn run(args: Args) -> Result<()> {
    let outputs = if args.allow_saved_outputs { SavedOutputPolicy::Allow } else { SavedOutputPolicy::Discard };
    let mut plan = if let Some(path) = args.load {
        Pipeline::open_with_output_policy(&path, outputs)?
    } else if args.arguments.len() == 1 && args.arguments[0].to_ascii_lowercase().ends_with(".gdalg.json") {
        Pipeline::open_with_output_policy(&args.arguments[0], outputs)?
    } else {
        if args.allow_saved_outputs {
            return Err(Error::InvalidArgument("--allow-saved-outputs requires a loaded GDALG definition".into()));
        }
        Pipeline::from_tokens(&args.arguments)?
    };
    if let Some(kind) = args.input_kind {
        plan = plan.with_kind(kind.into());
    }
    if let Some(save) = args.save {
        plan = plan.with_output(&save, Some("GDALG"), args.overwrite);
    } else if let Some(output) = args.output {
        plan = plan.with_output(&output, None, args.overwrite);
    } else if args.overwrite {
        plan = plan.overwrite_output()?;
    }
    let result = plan.run()?;
    let value = match result.data {
        None => serde_json::json!({"type":"saved-pipeline","outputs":result.output_names()}),
        Some(PipelineData::Raster(ref reader)) => {
            serde_json::json!({"type":"raster","width":reader.width(),"height":reader.height(),"bands":reader.band_count(),"outputs":result.output_names()})
        }
        Some(PipelineData::Vector(ref layers)) => {
            serde_json::json!({"type":"vector","layers":layers.iter().map(|l|serde_json::json!({"name":l.name,"features":l.features.len()})).collect::<Vec<_>>(),"outputs":result.output_names()})
        }
    };
    println!("{}", serde_json::to_string_pretty(&value).map_err(|e| Error::InvalidData(e.to_string()))?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::{Args, Parser};
    use terrio::ops::pipeline::InputKind as CoreInputKind;

    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        args: super::Args,
    }

    #[test]
    fn input_kind_exposes_possible_values_and_parses_all() {
        let cmd = super::Args::augment_args(clap::Command::new("pipeline"));
        let values: Vec<_> = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == "input_kind")
            .expect("missing input_kind arg")
            .get_value_parser()
            .possible_values()
            .into_iter()
            .flatten()
            .map(|v| v.get_name().to_string())
            .collect();
        assert_eq!(values, ["auto", "raster", "vector"]);

        let omitted = Wrap::try_parse_from(["pipeline"]).unwrap();
        assert_eq!(omitted.args.input_kind.map(CoreInputKind::from), None);

        for (raw, expected) in [("auto", CoreInputKind::Auto), ("raster", CoreInputKind::Raster), ("vector", CoreInputKind::Vector)] {
            let parsed = Wrap::try_parse_from(["pipeline", "--input-kind", raw]).unwrap_or_else(|e| panic!("failed to parse {raw}: {e}"));
            assert_eq!(parsed.args.input_kind.map(CoreInputKind::from), Some(expected));
        }

        for bad in ["bad", "Raster", "AUTO"] {
            assert!(Wrap::try_parse_from(["pipeline", "--input-kind", bad]).is_err(), "expected {bad} to fail");
        }
    }
}

//! Joining the fields of a layer to the features of another by their location.
use super::processing::{VectorInput, VectorOutput};
use terrio::ops::spatial_join::SpatialJoin;
use terrio::ops::vector_filter::{VectorTranslateOptions, translate_owned};
use terrio::{Error, Result};

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    input: VectorInput,
    /// The vector dataset whose fields are joined, in the CRS of the input. It is held in memory.
    right: String,
    #[command(flatten)]
    output: VectorOutput,
    /// The layer of RIGHT to use, when it has several.
    #[arg(long)]
    right_layer: Option<String>,
    /// What a feature of the input must be to one of RIGHT: intersects (they have a point in common),
    /// within or contains.
    #[arg(long, default_value = "intersects", value_parser = ["intersects", "within", "contains"])]
    predicate: String,
    /// The features written: inner (those with a match) or left (all, the fields joined null in those
    /// without a match).
    #[arg(long, default_value = "inner", value_parser = ["inner", "left"])]
    how: String,
}

pub fn run(a: Args) -> Result<()> {
    a.output.check_new()?;
    let (predicate, how) = (a.predicate.parse()?, a.how.parse()?);
    let open = terrio::VectorOpenOptions { layers: a.right_layer.into_iter().collect(), ..Default::default() };
    let join = match super::quiet(|| SpatialJoin::from_parquet(&a.right, &open, predicate, how)) {
        Some(join) => join,
        None => {
            let layers = super::quiet(|| terrio::open_vector(&a.right, &open))?.into_resolved_layers();
            let [right] = layers.try_into().map_err(|layers: Vec<_>| {
                Error::InvalidArgument(format!("RIGHT has {} layers: choose one with --right-layer", layers.len()))
            })?;
            SpatialJoin::new(&right, predicate, how)
        }
    };
    let translate = VectorTranslateOptions { join: Some(join), ..Default::default() };
    if super::vector_geom::stream(&a.input, &a.output, translate.clone(), false)? {
        return Ok(());
    }
    a.output.write(translate_owned(a.input.open()?, &translate)?)
}

// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! `terrio vpc`: virtual point clouds, as `pdal_wrench build_vpc` writes them.

use terrio::{Result, pointcloud};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Vpc,
}

#[derive(clap::Subcommand)]
#[command(defer = true)]
enum Vpc {
    /// Index point cloud tiles in a .vpc file.
    ///
    /// The tiles must share a CRS.
    Build {
        /// LAS, LAZ or COPC files, EPT datasets, or folders of LAS and LAZ files. `@FILE` reads
        /// input paths from FILE, one per line.
        #[arg(required = true, num_args = 1.., value_name = "INPUT")]
        inputs: Vec<String>,
        /// The .vpc file to write.
        #[arg(short = 'o', long)]
        output: String,
    },
}

pub fn run(args: Args) -> Result<()> {
    match args.command {
        Vpc::Build { inputs, output } => {
            let inputs = super::expand_file_lists(&inputs)?;
            let tiles = pointcloud::build_vpc(&inputs, &output)?;
            println!("wrote {tiles} tiles to {output}");
            Ok(())
        }
    }
}

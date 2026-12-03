# Corrected JPEG XL encoder snapshot

These private modules adapt the lossless encoder of zune-jpegxl 0.5.2
(`https://github.com/etemesi254/zune-image/tree/dev/crates/zune-jpegxl`, copyright
zune-image developers, licensed MIT OR Apache-2.0 OR Zlib and used here under MIT), file
for file: `src/{bit_depth,bit_writer,color_convert,encoder,errors}.rs`, and `src/lib.rs`
as `mod.rs`.

`ChunkEncoder::encode_rle` joins a long zero run's extra bits, its LZ77 token's prefix code
and symbol 0's prefix code before writing them. zune-jpegxl 0.5.2 joins them in a `u32`;
together they can need up to 37 bits, so the top bits were lost and the group's bitstream
could not be decoded. Tiles of noise beside a large uniform area, such as an image smaller
than its tile with zero padding, were written unreadable for terrio and GDAL alike
(opengeos/terrio#1355). The snapshot builds the code in a `u64`, as zune-image's commit
97557d0 (zune-image issue #511) does after 0.5.2.

Two writer allocations are also larger for 16-bit samples, which panicked in
`BitWriter::flush` when a tile's codes overran them (zune-image issue #502): each sample is
given 25 bits, not 24, since a YCoCg chroma residual takes 17 extra bits after an 8-bit prefix
code; and a single group's header writer, which also takes the group's first channel, is sized
at that width rather than at 16 bits a sample, as zune-image's commit e06b44f does after 0.5.2.
Only the reserved sizes change: the bytes written are the same.

`encode_inner` keeps only the sequential group loop of the crate's `no_std` build. Before,
terrio ran 0.5.2's `std` runner with the `threads` feature, which another dependency enables:
a tile of several groups was encoded on up to two scoped threads. Each group writes to its own
bit writers, joined in order, so the bytes are the same; terrio compresses tiles in parallel.
The `std` and `threads` variants and the doc examples are omitted. Paths point at this
module, `alloc` at `std`. Error messages are written with `write!` rather than `writeln!`, so
they end without a newline. Each file's header keeps the source's copyright line and adds the
holder named by the crate's LICENSE-MIT. The snapshot
remains inside the published terrio crate so the correction survives Cargo packaging.

Terrio also writes more channels: `JxlSimpleEncoder::with_channels` takes gray or RGB
colour channels (RGB coded in YCoCg, as before) and extra channels, each alpha or optional
(`kOptional`), as libtiff's JPEG XL codec writes the extra samples of a TIFF for GDAL. Each extra
channel's info is written explicitly (8-bit alpha keeps the default one), with the image's bit
depth; channels past the fourth share the fourth's context, as the MA tree's `channel > 2` leaf
gives them. Rows are filled by `fill_row_channels` for the layouts zune-jpegxl 0.5.2 has no
routine for and for gray and alpha, which zune-jpegxl read as signed 16-bit samples. Gray, RGB and
8-bit RGBA images are encoded as before; 16-bit alpha now declares its 16 bits explicitly, where
zune-jpegxl declared the default 8-bit alpha. At most 4096 extra channels are written, the
header's `1 + u(12)` count.

`jpeg_xl_tiles_of_noise_over_uniform_runs_read_back`,
`jpeg_xl_uint16_tiles_of_the_widest_codes_read_back` and, with GDAL 3.13.3,
`gdal_reads_jpeg_xl_tiles_of_noise_over_uniform_runs` in `gtiff_write.rs` cover the corrections.
`jpeg_xl_tiles_hold_the_samples_besides_the_colour_ones_as_extra_channels` and, with GDAL 3.13.3,
`gdal_reads_interleaved_jpeg_and_jpeg_xl_tiles_of_two_bands_or_more` cover the extra channels.
Remove this snapshot when a zune-jpegxl release includes them all.

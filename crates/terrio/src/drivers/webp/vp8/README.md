# Corrected VP8 encoder snapshot

These private modules adapt the lossy encoder from webp-rust 0.3.2
(`https://github.com/mith-mmk/webp-rust`, MIT, copyright 2026 MITH@mmk):

- `mod.rs`, `api.rs`, `predict.rs`, `bitstream.rs`: `src/encoder/lossy/`.
- `bool_writer.rs`: `src/encoder/vp8_bool_writer.rs`.

The token encoder omits coefficients for every skipped macroblock. Upstream's
`compute_skip_probability` sometimes suppresses the corresponding skip flag
when fewer than about two percent of the blocks are skipped. The decoder then
consumes the next block's coefficients for the skipped block and loses alignment.
Terrio always emits the skip probability when at least one block is skipped.

Upstream's `quantize_coefficient` also rounds every DC residual half a step up
(`(|c| + q/2) / q`). On flat regions, a block whose DC prediction misses the
target by roughly half a quantization step emits a full step in the opposite
direction, causing alternating 16x16 macroblock checkerboards across the image.
Terrio quantizes DC coefficients (`quantize_dc_coefficient`) to minimize the
reconstructed pixel shift and suppresses +/-1 DC residuals on flat blocks unless
they improve reconstructed error by more than one pixel level.

Only the fast method-zero entry point is used. Decoder tables and types come
from the pinned webp-rust dependency. The container writer uses ordinary Vec
operations, and unused public configuration/container/alpha wrappers are omitted.
Terrio's existing outer encoder handles alpha. The snapshot remains inside the
published Terrio crate so the correction survives Cargo packaging; it does not
depend on a workspace-only registry patch or a separately published fork.

The Rust skip-flag and flat-color regressions, `python/tests/test_webp_writer.py`,
and `python/tests/test_webp_lossy_damage.py` cover these corrections. Remove this
snapshot when the dependency exposes both fixes, after verifying the quality
matrix and independent decoders.

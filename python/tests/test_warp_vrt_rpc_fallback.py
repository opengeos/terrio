# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Automatic VRT `<Metadata domain="RPC">` fallback in `terrio.warp` (#2504)."""

from __future__ import annotations

from pathlib import Path

import numpy as np

import terrio


def _coeff_line(one_based_index: int, value: str = "1") -> str:
    items = ["0"] * 20
    items[one_based_index - 1] = value
    return " ".join(items)


def test_warp_uses_vrt_rpc_metadata_domain_when_unreferenced(tmp_path: Path) -> None:
    """Automatic warp uses a valid VRT RPC metadata domain and ignores a truncated one."""
    raw_tif = tmp_path / "raw.tif"
    data = np.arange(1, 17, dtype="float64").reshape((1, 4, 4))
    terrio.Raster.from_array(data, (0.0, 1.0, 0.0, 4.0, 0.0, -1.0)).write(
        str(raw_tif), options={"GEOREFERENCED": "NO"}
    )

    rpc_items = {
        "LINE_OFF": "2",
        "SAMP_OFF": "2",
        "LAT_OFF": "45",
        "LONG_OFF": "10",
        "HEIGHT_OFF": "0",
        "LINE_SCALE": "2",
        "SAMP_SCALE": "2",
        "LAT_SCALE": "0.02",
        "LONG_SCALE": "0.02",
        "HEIGHT_SCALE": "500",
        "LINE_NUM_COEFF": _coeff_line(3, "-1"),
        "LINE_DEN_COEFF": _coeff_line(1, "1"),
        "SAMP_NUM_COEFF": _coeff_line(2, "1"),
        "SAMP_DEN_COEFF": _coeff_line(1, "1"),
    }
    mdi_xml = "\n".join(f'    <MDI key="{k}">{v}</MDI>' for k, v in rpc_items.items())
    vrt_path = tmp_path / "rpc.vrt"
    vrt_path.write_text(
        f'<VRTDataset rasterXSize="4" rasterYSize="4">\n'
        f'  <Metadata domain="RPC">\n{mdi_xml}\n  </Metadata>\n'
        f'  <VRTRasterBand dataType="Float64" band="1">\n'
        f"    <SimpleSource>\n"
        f'      <SourceFilename relativeToVRT="1">{raw_tif.name}</SourceFilename>\n'
        f"      <SourceBand>1</SourceBand>\n"
        f"    </SimpleSource>\n"
        f"  </VRTRasterBand>\n"
        f"</VRTDataset>\n",
        encoding="utf-8",
    )

    auto_warped = terrio.warp(str(vrt_path), tr=(0.01, 0.01))
    explicit_warped = terrio.warp(str(vrt_path), tr=(0.01, 0.01), rpc=rpc_items)
    assert auto_warped.crs is not None and "4326" in str(auto_warped.crs)
    np.testing.assert_allclose(auto_warped.bounds, (9.975, 44.985, 10.015, 45.025), atol=1e-6)
    np.testing.assert_allclose(auto_warped.read(1), explicit_warped.read(1), atol=1e-12)

    # Truncated RPC metadata domain is ignored on the automatic path rather than zero-padded.
    bad_items = dict(rpc_items, LINE_NUM_COEFF="0 0 -1")
    bad_mdi = "\n".join(f'    <MDI key="{k}">{v}</MDI>' for k, v in bad_items.items())
    bad_vrt = tmp_path / "bad_rpc.vrt"
    bad_vrt.write_text(
        f'<VRTDataset rasterXSize="4" rasterYSize="4">\n'
        f'  <Metadata domain="RPC">\n{bad_mdi}\n  </Metadata>\n'
        f'  <VRTRasterBand dataType="Float64" band="1">\n'
        f"    <SimpleSource>\n"
        f'      <SourceFilename relativeToVRT="1">{raw_tif.name}</SourceFilename>\n'
        f"      <SourceBand>1</SourceBand>\n"
        f"    </SimpleSource>\n"
        f"  </VRTRasterBand>\n"
        f"</VRTDataset>\n",
        encoding="utf-8",
    )
    unreferenced_warped = terrio.warp(str(bad_vrt), ts=(4, 4))
    assert unreferenced_warped.crs is None
    assert unreferenced_warped.bounds == (0.0, -4.0, 4.0, 0.0)
    np.testing.assert_array_equal(unreferenced_warped.read(1), data[0])

"""clip_raster: `gdal raster clip` results (GDAL 3.13.3) on a 40x30 UTM raster."""

import numpy as np
import pytest

import terrio

# Triangle vertices are off pixel corners: GDAL's warp-cutline burn differs from ours on corners.
TRIANGLE_UTM = "POLYGON((500055 4439930,500257 4439881,500155 4439760,500055 4439930))"
TRIANGLE_FC = (
    '{"type":"FeatureCollection","crs":{"type":"name","properties":{"name":"EPSG:32613"}},"features":[{"type":"Feature",'
    '"properties":{},"geometry":{"type":"Polygon","coordinates":[[[500055,4439930],[500257,4439881],[500155,4439760],[500055,4439930]]]}}]}'
)
TRIANGLE_WGS = (
    "POLYGON((-104.999354634 40.109673318,-104.996984401 40.109231808,"
    "-104.998181283 40.108141667,-104.999354634 40.109673318))"
)


@pytest.fixture(scope="module")
def src():
    values = (np.arange(1200) % 200 + 1).astype(np.uint8).reshape(1, 30, 40)
    return terrio.Raster.from_array(
        values, (500000.0, 10.0, 0.0, 4440000.0, 0.0, -10.0), "EPSG:32613", nodata=255
    )


def summary(r):
    a = r.read(1)
    t = r.transform
    return (
        r.width,
        r.height,
        r.count,
        (t[0], t[3]),
        int((a != 255).sum()),
        int(a.astype(np.int64).sum()),
    )


def test_bbox_in_raster_crs_snaps_outward(src):
    out = terrio.clip_raster(src, bbox=[500055, 4439720, 500255, 4439900])
    assert summary(out) == (21, 18, 1, (500050.0, 4439900.0), 378, 33768)


def test_bbox_in_other_crs_uses_densified_bounds(src):
    out = terrio.clip_raster(
        src, bbox=[-104.9993, 40.1081, -104.9970, 40.1097], bbox_crs="EPSG:4326"
    )
    assert summary(out) == (21, 19, 1, (500050.0, 4439940.0), 399, 39984)


def test_only_bbox_of_other_crs_geometry_keeps_its_envelope(src):
    out = terrio.clip_raster(src, geometry=TRIANGLE_WGS, geometry_crs="EPSG:4326", only_bbox=True)
    assert summary(out) == (21, 17, 1, (500050.0, 4439930.0), 357, 35112)


@pytest.mark.parametrize(
    ("wkt", "crs"), [(TRIANGLE_UTM, "EPSG:32613"), (TRIANGLE_WGS, "EPSG:4326")]
)
def test_mask_keeps_touched_pixels_and_sets_the_rest_to_nodata(src, wkt, crs):
    out = terrio.clip_raster(src, geometry=wkt, geometry_crs=crs)
    assert summary(out)[:5] == (21, 17, 1, (500050.0, 4439930.0), 183)
    assert out.nodata == 255


def test_mask_sum_matches_gdal(src):
    assert (
        summary(terrio.clip_raster(src, geometry=TRIANGLE_UTM, geometry_crs="EPSG:32613"))[5]
        == 61904
    )


def test_geometry_without_crs_is_in_the_raster_crs(src):
    out = terrio.clip_raster(src, geometry=TRIANGLE_UTM)
    assert summary(out)[4] == 183


def test_like_geojson_polygon_is_the_region(src):
    out = terrio.clip_raster(src, like=TRIANGLE_FC)
    assert summary(out)[:5] == (21, 17, 1, (500050.0, 4439930.0), 183)


def test_add_alpha_is_opaque_inside_the_region(src):
    out = terrio.clip_raster(src, geometry=TRIANGLE_UTM, add_alpha=True)
    a = out.read()
    assert (a.shape, int((a[1] != 0).sum()), int(a[0].astype(np.int64).sum())) == (
        (2, 17, 21),
        183,
        17534,
    )


def test_bbox_with_add_alpha_has_alpha_band(src):
    a = terrio.clip_raster(src, bbox=[500055, 4439720, 500255, 4439900], add_alpha=True).read()
    assert (a.shape, int((a[1] != 0).sum())) == ((2, 18, 21), 378)


def test_bbox_outside_the_raster_errors_unless_allowed(src):
    bbox = [499900, 4439600, 500255, 4439900]
    with pytest.raises(ValueError, match="within the source|outside"):
        terrio.clip_raster(src, bbox=bbox)
    out = terrio.clip_raster(src, bbox=bbox, allow_bbox_outside_source=True)
    assert summary(out) == (36, 30, 1, (499900.0, 4439900.0), 520, 191420)


def test_mask_outside_the_raster_errors_unless_allowed(src):
    wkt = "POLYGON((499950 4439930,500257 4439881,500155 4439760,499950 4439930))"
    with pytest.raises(ValueError, match="within the source|outside"):
        terrio.clip_raster(src, geometry=wkt)
    out = terrio.clip_raster(src, geometry=wkt, allow_bbox_outside_source=True)
    assert summary(out)[:5] == (31, 17, 1, (499950.0, 4439930.0), 242)


def test_dst_is_written_and_returned_raster_matches(src, tmp_path):
    path = str(tmp_path / "clip.tif")
    out = terrio.clip_raster(src, path, geometry=TRIANGLE_UTM)
    assert summary(terrio.open_raster(path)) == summary(out)


@pytest.mark.parametrize(
    "kwargs",
    [
        {},
        {"bbox": [0, 0, 1, 1], "geometry": TRIANGLE_UTM},
        {"bbox": [500055, 4439720, 500255, 4439900], "geometry_crs": "EPSG:4326"},
        {"geometry": TRIANGLE_UTM, "bbox_crs": "EPSG:4326"},
        {"bbox": [500055, 4439720, 500255, 4439900], "like_layer": "x"},
    ],
)
def test_region_arguments_are_checked(src, kwargs):
    with pytest.raises(ValueError):
        terrio.clip_raster(src, **kwargs)


def test_warp_cutline_all_touched_keeps_a_superset_of_centre_pixels(src):
    kwargs = {"cutline": TRIANGLE_UTM, "crop_to_cutline": True, "dstnodata": 255}
    centre = terrio.warp(src, **kwargs).read(1)
    touched = terrio.warp(src, cutline_all_touched=True, **kwargs).read(1)
    assert centre.shape == touched.shape
    assert ((centre != 255) <= (touched != 255)).all() and (touched != 255).sum() > (
        centre != 255
    ).sum()


def test_path_src_clips_like_the_raster(src, tmp_path):
    path = str(tmp_path / "src.tif")
    src.write(path)
    out = terrio.clip_raster(path, geometry=TRIANGLE_UTM)
    assert summary(out) == (21, 17, 1, (500050.0, 4439930.0), 183, 61904)
    assert summary(out) == summary(terrio.clip_raster(src, geometry=TRIANGLE_UTM))

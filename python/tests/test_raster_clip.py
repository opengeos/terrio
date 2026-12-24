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


def test_an_inverted_or_empty_bbox_is_refused(src):
    for bbox in ([500255, 4439720, 500055, 4439900], [500055, 4439720, 500055, 4439900]):
        with pytest.raises(ValueError):
            terrio.clip_raster(src, bbox=bbox)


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


def test_warp_crop_to_cutline_all_touched_grows_to_the_touched_pixels(src):
    # gdalwarp -cutline c.geojson -crop_to_cutline [-wo CUTLINE_ALL_TOUCHED=YES] (GDAL 3.13.3)
    kwargs = {"cutline": TRIANGLE_UTM, "crop_to_cutline": True}
    centre = terrio.warp(src, **kwargs)
    assert summary(centre) == (19, 17, 1, (500060.0, 4439930.0), 148, 58799)
    touched = terrio.warp(src, cutline_all_touched=True, **kwargs)
    assert summary(touched) == (21, 17, 1, (500050.0, 4439930.0), 183, 61904)
    # The centre pixels are among the touched ones, one column in from the wider grid's edges.
    assert (touched.read(1)[:, 1:-1] != 255)[centre.read(1) != 255].all()


def test_path_src_clips_like_the_raster(src, tmp_path):
    path = str(tmp_path / "src.tif")
    src.write(path)
    out = terrio.clip_raster(path, geometry=TRIANGLE_UTM)
    assert summary(out) == (21, 17, 1, (500050.0, 4439930.0), 183, 61904)
    assert summary(out) == summary(terrio.clip_raster(src, geometry=TRIANGLE_UTM))


@pytest.fixture
def masked_path(tmp_path):
    """A 64x64 GeoTIFF with an internal mask: the left 10 columns and a block are invalid."""
    import terrio.rio as rio
    from terrio.rio.transform import from_origin

    mask = np.full((64, 64), 255, "uint8")
    mask[:, :10] = 0
    mask[20:30, 15:50] = 0
    path = str(tmp_path / "masked.tif")
    pixels = (np.arange(4096) % 200 + 1).astype("uint8").reshape(1, 64, 64)
    with rio.open(
        path, "w", driver="GTiff", width=64, height=64, count=1, dtype="uint8", crs="EPSG:32631",
        transform=from_origin(500000, 4500000, 10, 10), tiled=True, blockxsize=16, blockysize=16,
    ) as dst:  # fmt: skip
        dst.write(pixels)
        dst.write_mask(mask)
    return path, pixels[0], mask


BBOX = (500050.0, 4499700.0, 500250.0, 4499900.0)  # columns 5..25, rows 10..30


def test_bbox_clip_of_a_masked_source_keeps_the_window_mask_in_a_geotiff(masked_path, tmp_path):
    import terrio.rio as rio

    path, pixels, mask = masked_path
    out = str(tmp_path / "out.tif")
    terrio.clip_raster(path, out, bbox=BBOX)
    with rio.open(out) as d:
        assert np.array_equal(d.read(1), pixels[10:30, 5:25])
        assert np.array_equal(d.read_masks(1), mask[10:30, 5:25])


def test_bbox_clip_of_a_masked_source_refuses_a_format_without_masks(masked_path, tmp_path):
    path, _, _ = masked_path
    with pytest.raises(Exception, match="does not preserve dataset masks; write GeoTIFF or COG"):
        terrio.clip_raster(path, str(tmp_path / "out.png"), bbox=BBOX)
    assert not (tmp_path / "out.png").exists()


def test_polygon_clip_of_a_masked_source_makes_the_masked_pixels_nodata(masked_path):
    path, pixels, mask = masked_path
    # A triangle (an axis-aligned rectangle would be a bbox clip) over columns 0..30, rows 10..40.
    tri = "POLYGON((500000 4499600,500300 4499600,500000 4499900,500000 4499600))"
    out = terrio.clip_raster(path, geometry=tri, geometry_crs="EPSG:32631")
    got = out.read(1)
    assert got.shape == (30, 30)
    sub = mask[10:40, 0:30] == 0
    assert (got[sub] == 0).all()  # no nodata value: 0
    assert (got[~sub] != 0).any()


@pytest.mark.parametrize("opened", ["path", "lazy", "whole"])
def test_bbox_clip_of_a_masked_source_returns_the_window_mask(masked_path, tmp_path, opened):
    path, pixels, mask = masked_path
    source = path if opened == "path" else terrio.open_raster(path, lazy=opened == "lazy")
    for dst in (None, str(tmp_path / "out.tif")):
        out = terrio.clip_raster(source, dst, bbox=BBOX)
        assert np.array_equal(out.read(1), pixels[10:30, 5:25])
        assert np.array_equal(out.read_mask(), mask[10:30, 5:25])


@pytest.mark.parametrize("lazy", [True, False])
def test_an_opened_raster_clips_with_its_mask_as_its_path_does(masked_path, tmp_path, lazy):
    import terrio.rio as rio

    path, pixels, mask = masked_path
    raster = terrio.open_raster(path, lazy=lazy)
    out = str(tmp_path / "opened.tif")
    terrio.clip_raster(raster, out, bbox=BBOX)
    with rio.open(out) as d:
        assert np.array_equal(d.read(1), pixels[10:30, 5:25])
        assert np.array_equal(d.read_masks(1), mask[10:30, 5:25])
    tri = "POLYGON((500000 4499600,500300 4499600,500000 4499900,500000 4499600))"
    a = terrio.clip_raster(raster, geometry=tri, geometry_crs="EPSG:32631").read(1)
    b = terrio.clip_raster(path, geometry=tri, geometry_crs="EPSG:32631").read(1)
    assert np.array_equal(a, b)
    assert (a[mask[10:40, 0:30] == 0] == 0).all()


def test_writing_dst_keeps_a_template_that_is_its_mask_sidecar(src, tmp_path):
    # The template is `{dst}.msk`, which writing `dst` deletes unless it is an input of the clip.
    template = tmp_path / "o.tif.msk"
    terrio.clip_raster(
        src, str(template), bbox=(500000.0, 4439700.0, 500400.0, 4440000.0), format="GTiff"
    )
    dst = str(tmp_path / "o.tif")
    src.write(dst)  # so the clip below replaces an existing file, which removes its stale sidecars
    terrio.clip_raster(src, dst, like=str(template))
    assert template.exists()


def test_clip_of_a_template_with_a_point_next_to_a_polygon_warns(src, tmp_path):
    import json

    ring = [[500055, 4439930], [500257, 4439881], [500155, 4439760], [500055, 4439930]]
    features = [
        {
            "type": "Feature",
            "properties": {},
            "geometry": {"type": "Polygon", "coordinates": [ring]},
        },
        {
            "type": "Feature",
            "properties": {},
            "geometry": {"type": "Point", "coordinates": [500350, 4439720]},
        },
    ]
    like = {
        "type": "FeatureCollection",
        "crs": {"type": "name", "properties": {"name": "EPSG:32613"}},
        "features": features,
    }
    path = tmp_path / "like.geojson"
    path.write_text(json.dumps(like))
    with pytest.warns(UserWarning, match="non-polygonal geometry"):
        terrio.clip_raster(src, like=str(path))
    with pytest.warns(UserWarning, match="non-polygonal geometry"):
        terrio.clip_vector(str(path), like=str(path))


def test_a_template_collection_with_a_point_widens_only_bbox_and_cannot_mask(src):
    # GDAL 3.13.3: only_bbox gives 30x21 at (500050, 4439930); a mask fails
    # ("Cannot open GEOMETRYCOLLECTION").
    import json

    gj = json.dumps(
        {
            "type": "FeatureCollection",
            "crs": {"type": "name", "properties": {"name": "EPSG:32613"}},
            "features": [
                {
                    "type": "Feature",
                    "properties": {},
                    "geometry": {
                        "type": "GeometryCollection",
                        "geometries": [
                            {
                                "type": "Polygon",
                                "coordinates": [
                                    [
                                        [500055, 4439930],
                                        [500257, 4439881],
                                        [500155, 4439760],
                                        [500055, 4439930],
                                    ]
                                ],
                            },
                            {"type": "Point", "coordinates": [500350, 4439720]},
                        ],
                    },
                }
            ],
        }
    )
    out = terrio.clip_raster(src, like=gj, only_bbox=True)
    assert (out.width, out.height) == (30, 21)
    assert out.transform[0] == 500050.0 and out.transform[3] == 4439930.0
    with pytest.raises(Exception, match="cutline"):
        terrio.clip_raster(src, like=gj)


def test_warp_and_clip_keep_metadata_items_unless_told_not_to(src, tmp_path):
    path = str(tmp_path / "items.tif")
    src.write(path, metadata={"SENSOR": "ETM"})

    def sensor(r):
        return dict(r.metadata).get("SENSOR")

    assert sensor(terrio.warp(path, t_srs="EPSG:4326")) == "ETM"
    assert sensor(terrio.warp(path, t_srs="EPSG:4326", copy_metadata=False)) is None
    assert sensor(terrio.clip_raster(path, bbox=[500055, 4439720, 500255, 4439900])) == "ETM"
    assert sensor(terrio.clip_raster(path, geometry=TRIANGLE_UTM)) == "ETM"

"""PAM metadata comparisons are judged by their metadata, not by pixel fields they never set."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import conformance


def test_matching_metadata_is_identical_without_pixel_fields():
    assert conformance.classify_metadata({"name": "PAM PNG sidecar", "same_metadata": True}) == (conformance.IDENTICAL, "")


def test_differing_metadata_or_an_error_differs():
    status, detail = conformance.classify_metadata({"same_metadata": False, "differences": [{"band": 1}]})
    assert status == conformance.DIFFERS and "metadata differs" in detail
    status, detail = conformance.classify_metadata({"error": "RuntimeError: boom"})
    assert status == conformance.DIFFERS and "boom" in detail
    # A result that never compared metadata is not taken as identical.
    assert conformance.classify_metadata({})[0] == conformance.DIFFERS


def test_pixel_classifier_would_reject_metadata_only_results():
    # Why the suite has its own classifier: the pixel one requires a size comparison.
    assert conformance.classify_raster({"same_metadata": True})[0] == conformance.DIFFERS


def test_real_files_that_did_not_run_are_not_compared():
    status, detail = conformance.classify_metadata({"name": "PAM real files", "not_compared": "no raster with a sidecar"})
    assert (status, detail) == (conformance.NOT_COMPARED, "no raster with a sidecar")

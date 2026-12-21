"""Failed commands and missing evidence must not pass VSI comparisons."""

import os
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import compare_vsi_with_gdal as comparison
import conformance


class VsiConformanceTests(unittest.TestCase):
    def test_empty_killed_comparison_is_an_error(self):
        context = SimpleNamespace(data="data", terrio="terrio", remote=False)
        with patch.object(conformance.shutil, "which", return_value="gdal"), patch.object(conformance, "run", return_value=(-9, "", "")):
            suite = conformance.suite_vsi(context)
        self.assertIn("-9", suite.error)
        self.assertFalse(suite.cases)

    def test_zip_transfer_always_records_missing_or_failed_evidence(self):
        for code, stderr, status in [
            (1, "4 HTTP request(s), 32000 bytes", "differs"),
            (0, "no statistics", "differs"),
            (0, "4 HTTP request(s), 32000 bytes", "within tolerance"),
            (0, "4 HTTP request(s), 200000 bytes", "differs"),
        ]:
            with self.subTest(code=code, stderr=stderr), patch.object(comparison, "RESULTS", []) as results:
                comparison.record_zip_transfer(subprocess.CompletedProcess([], code, stderr=stderr))
                self.assertEqual(len(results), 1)
                self.assertEqual(results[0]["status"], status)

    def check_sync_failure(self, exit_code, existing_synced):
        store = comparison.S3()
        for bucket in ("gdal", "terrio"):
            store.objects[f"{bucket}/data/file"] = (b"data", 0)
            if existing_synced:
                store.objects[f"{bucket}/synced/file"] = (b"previous result", 0)

        def injected_command(command, env=None):
            is_sync = "sync" in command
            return subprocess.CompletedProcess(command, exit_code if is_sync else 0, stdout="[]", stderr="injected sync failure")

        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "source"
            source.mkdir()
            (source / "file").write_bytes(b"actual source")
            (source / "second").write_bytes(b"second source")
            with (
                patch.object(comparison, "S3", return_value=store),
                patch.object(comparison, "run", side_effect=injected_command),
                patch.object(comparison, "listing", return_value=[]),
                patch.object(comparison, "compare_listing"),
                patch.object(comparison, "compare_trees"),
                patch.object(comparison, "RESULTS", []) as results,
            ):
                comparison.s3_cases("fake-terrio", source, Path(directory))
                sync = next(row for row in results if row["name"] == "S3 sync (timestamp), then again")
                self.assertEqual(sync["status"], "differs")

    def test_failed_sync_cannot_pass_with_matching_old_objects(self):
        self.check_sync_failure(exit_code=1, existing_synced=True)

    def test_success_exit_cannot_pass_with_two_empty_prefixes(self):
        self.check_sync_failure(exit_code=0, existing_synced=False)

    def _listing_from_disk(self, root: Path) -> list[dict]:
        entries = []
        for dirpath, dirnames, filenames in os.walk(root):
            base = Path(dirpath)
            for name in sorted(dirnames):
                p = base / name
                entries.append({"name": p.relative_to(root).as_posix(), "type": "directory"})
            for name in sorted(filenames):
                p = base / name
                st = p.stat()
                entries.append(
                    {
                        "name": p.relative_to(root).as_posix(),
                        "type": "file",
                        "size": st.st_size,
                        "last_modification_date": str(st.st_mtime_ns),
                    }
                )
        return entries

    def test_compare_listing_retries_when_local_file_changes_mid_listing(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            stable = root / "stable.tif"
            sidecar = root / "sample.nc.aux.xml"
            stable.write_bytes(b"stable")
            sidecar.write_bytes(b"v1")
            calls = []

            def fake_listing(tool, path, env=None, extra=None):
                calls.append(tool[0])
                out = self._listing_from_disk(Path(path))
                # Mutate sidecar right after the first terrio listing, before the first gdal listing.
                if len(calls) == 1:
                    sidecar.write_bytes(b"v2-longer")
                    os.utime(sidecar, ns=(sidecar.stat().st_atime_ns, sidecar.stat().st_mtime_ns + 2_000_000_000))
                return out

            with (
                patch.object(comparison, "listing", side_effect=fake_listing),
                patch.object(comparison, "_sleep"),
                patch.object(comparison, "RESULTS", []) as results,
            ):
                comparison.compare_listing("local test", "fake-terrio", str(root))
                self.assertEqual(len(results), 1)
                self.assertEqual(results[0]["status"], "identical")
                self.assertEqual(len(calls), 4)

    def test_compare_listing_fails_when_mutated_file_never_settles(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "stable.tif").write_bytes(b"stable")
            sidecar = root / "sample.nc.aux.xml"
            sidecar.write_bytes(b"v0")
            calls = []

            def fake_listing(tool, path, env=None, extra=None):
                calls.append(tool[0])
                out = self._listing_from_disk(Path(path))
                # Mutate sidecar between every terrio and gdal call.
                if tool[0] == "fake-terrio":
                    sidecar.write_bytes(b"x" * (len(calls) + 5))
                    os.utime(sidecar, ns=(sidecar.stat().st_atime_ns, sidecar.stat().st_mtime_ns + 2_000_000_000))
                return out

            with (
                patch.object(comparison, "listing", side_effect=fake_listing),
                patch.object(comparison, "_sleep"),
                patch.object(comparison, "RESULTS", []) as results,
            ):
                comparison.compare_listing("local test", "fake-terrio", str(root))
                self.assertEqual(len(results), 1)
                self.assertEqual(results[0]["status"], "differs")
                self.assertIn("local directory changed during listing", results[0]["detail"])
                self.assertEqual(len(calls), 6)

    def test_compare_listing_fails_immediately_on_real_difference_without_mutation(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "stable.tif").write_bytes(b"stable")
            calls = []

            def fake_listing(tool, path, env=None, extra=None):
                calls.append(tool[0])
                out = self._listing_from_disk(Path(path))
                if tool[0] == "fake-terrio":
                    out[0]["size"] = 999999
                return out

            with (
                patch.object(comparison, "listing", side_effect=fake_listing),
                patch.object(comparison, "_sleep"),
                patch.object(comparison, "RESULTS", []) as results,
            ):
                comparison.compare_listing("local test", "fake-terrio", str(root))
                self.assertEqual(len(results), 1)
                self.assertEqual(results[0]["status"], "differs")
                self.assertEqual(len(calls), 2)

    def test_compare_listing_mutation_does_not_mask_difference_in_unchanged_file(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "stable.tif").write_bytes(b"stable")
            sidecar = root / "sample.nc.aux.xml"
            sidecar.write_bytes(b"v0")

            def fake_listing(tool, path, env=None, extra=None):
                out = self._listing_from_disk(Path(path))
                if tool[0] == "fake-terrio":
                    for row in out:
                        if row["name"] == "stable.tif":
                            row["size"] = 999999
                    sidecar.write_bytes(sidecar.read_bytes() + b"!")
                    os.utime(sidecar, ns=(sidecar.stat().st_atime_ns, sidecar.stat().st_mtime_ns + 2_000_000_000))
                return out

            with (
                patch.object(comparison, "listing", side_effect=fake_listing),
                patch.object(comparison, "_sleep"),
                patch.object(comparison, "RESULTS", []) as results,
            ):
                comparison.compare_listing("local test", "fake-terrio", str(root))
                self.assertEqual(len(results), 1)
                self.assertEqual(results[0]["status"], "differs")
                self.assertIn("stable.tif", results[0]["detail"])

    def test_compare_listing_cannot_pass_when_all_entries_mutated(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            only = root / "only.aux.xml"
            only.write_bytes(b"v0")

            def fake_listing(tool, path, env=None, extra=None):
                out = self._listing_from_disk(Path(path))
                if tool[0] == "fake-terrio":
                    only.write_bytes(only.read_bytes() + b"!")
                    os.utime(only, ns=(only.stat().st_atime_ns, only.stat().st_mtime_ns + 2_000_000_000))
                return out

            with (
                patch.object(comparison, "listing", side_effect=fake_listing),
                patch.object(comparison, "_sleep"),
                patch.object(comparison, "RESULTS", []) as results,
            ):
                comparison.compare_listing("local test", "fake-terrio", str(root))
                self.assertEqual(len(results), 1)
                self.assertEqual(results[0]["status"], "differs")

    def test_compare_listing_records_snapshot_runtime_error_as_differs(self):
        with tempfile.TemporaryDirectory() as directory:
            with (
                patch.object(comparison, "_local_tree_snapshot", side_effect=RuntimeError("Symlink loop")),
                patch.object(comparison, "RESULTS", []) as results,
            ):
                comparison.compare_listing("local test", "fake-terrio", directory)
                self.assertEqual(len(results), 1)
                self.assertEqual(results[0]["status"], "differs")
                self.assertIn("Symlink loop", results[0]["detail"])

    def test_run_suites_serializes_data_writers_before_scanners_and_preserves_order(self):
        names = ["summaries", "subdatasets", "histograms", "vsi", "pam-metadata", "cad"]
        lock = threading.Lock()
        active: set[str] = set()
        completed: set[str] = set()
        writer_overlap = False
        scanner_before_all_writers_done = False
        max_concurrent = 0
        other_ran_with_writer = False
        other_entered = threading.Event()
        first_writer_entered = threading.Event()
        second_writer_entered = threading.Event()
        scanner_entered = threading.Event()

        def runner(name: str) -> str:
            nonlocal writer_overlap, scanner_before_all_writers_done, max_concurrent, other_ran_with_writer
            with lock:
                if name in conformance.DATA_WRITING_SUITES and (active & conformance.DATA_WRITING_SUITES):
                    writer_overlap = True
                if name in conformance.DATA_SCANNING_SUITES and not conformance.DATA_WRITING_SUITES <= completed:
                    scanner_before_all_writers_done = True
                active.add(name)
                max_concurrent = max(max_concurrent, len(active))
                if (active & conformance.DATA_WRITING_SUITES) and (active - conformance.DATA_WRITING_SUITES):
                    other_ran_with_writer = True
            if name == "summaries":
                first_writer_entered.set()
                other_entered.wait(timeout=5.0)
                # Hold briefly to expose any regressed concurrent dispatch of the second writer or a scanner.
                second_writer_entered.wait(timeout=0.05)
                scanner_entered.wait(timeout=0.05)
            elif name == "subdatasets":
                second_writer_entered.set()
                # Hold briefly to expose any regressed concurrent dispatch of a scanner.
                scanner_entered.wait(timeout=0.05)
            elif name in conformance.DATA_SCANNING_SUITES:
                scanner_entered.set()
            elif name == "histograms":
                first_writer_entered.wait(timeout=5.0)
                with lock:
                    if active & conformance.DATA_WRITING_SUITES:
                        other_ran_with_writer = True
                other_entered.set()
            with lock:
                active.remove(name)
                completed.add(name)
            return f"done:{name}"

        results = conformance.run_suites(names, runner, jobs=4)
        self.assertEqual(results, [f"done:{n}" for n in names])
        self.assertFalse(writer_overlap)
        self.assertFalse(scanner_before_all_writers_done)
        self.assertTrue(other_ran_with_writer)
        self.assertGreaterEqual(max_concurrent, 2)

    def test_run_suites_single_job_no_writers_and_registry_membership(self):
        self.assertEqual(
            conformance.run_suites(["vsi", "cad"], lambda n: n.upper(), jobs=1),
            ["VSI", "CAD"],
        )
        self.assertEqual(
            conformance.run_suites(["vsi", "pam-metadata", "cad"], lambda n: n.upper(), jobs=3),
            ["VSI", "PAM-METADATA", "CAD"],
        )
        self.assertFalse(conformance.DATA_WRITING_SUITES & conformance.DATA_SCANNING_SUITES)
        self.assertTrue(conformance.DATA_WRITING_SUITES <= set(conformance.SUITES))
        self.assertTrue(conformance.DATA_SCANNING_SUITES <= set(conformance.SUITES))

    def test_run_suites_propagates_runner_exception(self):
        def failing(name: str) -> str:
            if name == "summaries":
                raise RuntimeError("boom")
            return name

        with self.assertRaisesRegex(RuntimeError, "boom"):
            conformance.run_suites(["summaries", "vsi", "cad"], failing, jobs=2)


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Unit tests for ci/saw_mvp_bins.py. Run: python3 ci/test_saw_mvp_bins.py"""
import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("bmb", Path(__file__).with_name("saw_mvp_bins.py"))
bmb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bmb)


def package(name, *targets, pid=None):
    return {
        "name": name,
        "id": pid or f"path+file:///{name}#0.0.0",
        "targets": [{"name": t, "kind": [k]} for t, k in targets],
    }


METADATA = {
    "packages": [
        package("sawbones-host", ("sawbones_host", "lib"), ("sawd", "bin"), ("saw-tool", "bin")),
        package("sawbones-lib-only", ("sawbones_lib_only", "lib")),
        package("outside", ("outside", "bin"), pid="registry+outside#1.0.0"),
        {
            "name": "driver-host",
            "id": "path+file:///driver-host#0.0.0",
            "targets": [
                {"name": "spawn", "kind": ["bin"]},
                {"name": "sim", "kind": ["bin"], "required-features": ["sim-driver"]},
                {"name": "under-test", "kind": ["bin"], "required-features": ["tests"]},
            ],
        },
        {
            "name": "tests-only",
            "id": "path+file:///tests-only#0.0.0",
            "targets": [{"name": "t", "kind": ["bin"], "required-features": ["tests"]}],
        },
    ],
    "workspace_members": [
        "path+file:///sawbones-host#0.0.0",
        "path+file:///sawbones-lib-only#0.0.0",
        "path+file:///driver-host#0.0.0",
        "path+file:///tests-only#0.0.0",
    ],
}


class ReadList(unittest.TestCase):
    def test_comments_and_blank_lines_are_dropped(self):
        text = "# header\n\nsawbones-host  # the host\n   \nsawbones-other\n"
        self.assertEqual(bmb.read_list(text), ["sawbones-host", "sawbones-other"])

    def test_the_shipped_list_parses(self):
        names = bmb.read_list(Path(__file__).with_name("saw-mvp-bins.txt").read_text())
        self.assertIn("sawbones-mvp-host", names)

    def test_a_repeat_is_refused(self):
        with self.assertRaises(bmb.ListError):
            bmb.read_list("a\nb\na\n")

    def test_odd_characters_are_refused(self):
        for bad in ["a b", "a;rm", "../x", "x" * 65, "$(id)"]:
            with self.subTest(bad=bad), self.assertRaises(bmb.ListError):
                bmb.read_list(bad + "\n")

    def test_an_empty_list_is_empty(self):
        self.assertEqual(bmb.read_list("# nothing yet\n"), [])


class Plan(unittest.TestCase):
    def test_binaries_of_a_listed_member_are_built_in_order(self):
        build, skipped = bmb.plan(["sawbones-host"], METADATA)
        self.assertEqual(build, [("sawbones-host", ["saw-tool", "sawd"])])
        self.assertEqual(skipped, [])

    def test_a_missing_package_is_reported_and_fails_the_run(self):
        build, skipped = bmb.plan(["sawbones-mvp-host", "sawbones-host"], METADATA)
        self.assertEqual([p for p, _ in build], ["sawbones-host"])
        self.assertEqual(skipped, [("sawbones-mvp-host", "not in the workspace yet")])
        self.assertEqual(
            bmb.problems(build, skipped), ["sawbones-mvp-host: not in the workspace yet"]
        )

    def test_a_package_without_binaries_fails_the_run(self):
        build, skipped = bmb.plan(["sawbones-lib-only", "sawbones-host"], METADATA)
        self.assertEqual(len(bmb.problems(build, skipped)), 1)

    def test_regression_629_binaries_that_need_a_feature_are_not_built(self):
        build, skipped = bmb.plan(["driver-host"], METADATA)
        self.assertEqual(build, [("driver-host", ["spawn"])])
        self.assertEqual(skipped, [])

    def test_a_package_with_only_feature_binaries_fails_the_run(self):
        build, skipped = bmb.plan(["tests-only"], METADATA)
        self.assertEqual(skipped, [("tests-only", "has no binary target")])

    def test_regression_629_the_shipped_list_has_the_spawner_and_the_drivers(self):
        names = bmb.read_list(Path(__file__).with_name("saw-mvp-bins.txt").read_text())
        for name in ["sawbones-driver-host", "saw-driver-owon-xdm", "saw-driver-sysfs-sensors"]:
            self.assertIn(name, names)

    def test_nothing_to_build_fails_the_run(self):
        self.assertEqual(len(bmb.problems([], [])), 1)

    def test_all_listed_and_built_passes(self):
        build, skipped = bmb.plan(["sawbones-host"], METADATA)
        self.assertEqual(bmb.problems(build, skipped), [])

    def test_main_exits_1_when_a_listed_package_is_missing(self):
        import json, subprocess, tempfile, unittest.mock as mock
        with tempfile.TemporaryDirectory() as d:
            lst = Path(d) / "list.txt"
            lst.write_text("sawbones-mvp-host\n")
            meta = mock.Mock(stdout=json.dumps(METADATA).encode())
            with mock.patch.object(subprocess, "run", return_value=meta) as run:
                self.assertEqual(bmb.main(["x", str(lst), str(Path(d) / "out")]), 1)
            # It failed before it built anything: only `cargo metadata` ran.
            self.assertEqual(run.call_count, 1)

    def test_a_package_without_binaries_is_skipped(self):
        build, skipped = bmb.plan(["sawbones-lib-only"], METADATA)
        self.assertEqual(build, [])
        self.assertEqual(skipped, [("sawbones-lib-only", "has no binary target")])

    def test_a_non_member_is_never_built(self):
        build, skipped = bmb.plan(["outside"], METADATA)
        self.assertEqual(build, [])
        self.assertEqual(skipped, [("outside", "not in the workspace yet")])


class StaticDrivers(unittest.TestCase):
    def test_regression_534_driver_packages_are_built_static_and_the_rest_are_not(self):
        self.assertTrue(bmb.is_driver("saw-driver-owon-xdm"))
        self.assertFalse(bmb.is_driver("sawbones-driver-host"))
        self.assertFalse(bmb.is_driver("sawbones-mvp-host"))

    def test_regression_534_a_driver_build_has_crt_static_and_an_explicit_target(self):
        env = bmb.driver_env({"RUSTFLAGS": "-D warnings", "CARGO_ENCODED_RUSTFLAGS": "x"})
        self.assertEqual(env["RUSTFLAGS"], "-D warnings -C target-feature=+crt-static")
        self.assertNotIn("CARGO_ENCODED_RUSTFLAGS", env)
        self.assertEqual(bmb.driver_env({})["RUSTFLAGS"], "-C target-feature=+crt-static")
        command = bmb.build_command("saw-driver-brain", ["saw-driver-brain"], "aarch64-unknown-linux-gnu")
        self.assertIn("--target", command)
        self.assertNotIn("--target", bmb.build_command("sawbones-mvp-host", ["sawd"]))


class Summary(unittest.TestCase):
    def test_rows_for_built_and_skipped(self):
        text = bmb.summary(
            [("sawbones-host", "sawd", 1234, "ab" * 32)],
            [("sawbones-mvp-host", "not in the workspace yet")],
        )
        self.assertIn("| `sawbones-host` | `sawd` | 1234 | `" + "ab" * 32 + "` |", text)
        self.assertIn("| `sawbones-mvp-host` | skipped: not in the workspace yet | | |", text)

    def test_an_empty_list_still_prints_a_row(self):
        self.assertIn("(none listed)", bmb.summary([], []))


if __name__ == "__main__":
    unittest.main()

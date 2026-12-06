#!/usr/bin/env python3
"""Tests for ci/smoke_sawd.py's checkers. Run: python3 ci/test_smoke_sawd.py"""
import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("smoke", Path(__file__).with_name("smoke_sawd.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)


class Checkers(unittest.TestCase):
    def test_every_checker_accepts_good_and_refuses_canned_bad_replies(self):
        smoke.self_test()

    def test_a_status_with_no_instrument_serving_is_refused(self):
        with self.assertRaises(smoke.Broken):
            smoke.check_orient("unit: sawd (simulated) at T: 8 instrument(s), 0 serving, 0 starting, 0 withheld")

    def test_a_status_with_a_withheld_reading_is_refused(self):
        with self.assertRaises(smoke.Broken):
            smoke.check_orient("unit: sawd (simulated) at T: 8 instrument(s), 8 serving, 0 starting, 3 withheld")

    def test_ten_or_twenty_withheld_are_refused(self):
        for n in ("10", "20", "100"):
            with self.subTest(n=n), self.assertRaises(smoke.Broken):
                smoke.check_orient(
                    f"unit: sawd (simulated) at T: 12 instrument(s), 8 serving, 0 starting, {n} withheld"
                )

    def test_zero_withheld_with_many_serving_passes(self):
        smoke.check_orient("unit: sawd (simulated) at T: 20 instrument(s), 10 serving, 0 starting, 0 withheld")

    def test_an_error_text_with_no_error_flag_is_refused_by_content(self):
        with self.assertRaises(smoke.Broken):
            smoke.check_read("invalid arguments for read: it takes instrument")

    def test_regression_629_a_driver_version_in_inventory_is_accepted(self):
        # #629: an instrument run by a driver names its version ("0.1.0") in the
        # inventory row; the shape check took it for a v:/pv: version token.
        smoke._sterile("inventory", {"instruments": [{"driver": {"name": "sysfs.sensors", "version": "0.1.0"}}]})
        with self.assertRaises(smoke.Broken):
            smoke._sterile("inventory", {"instruments": [{"driver": {"version": "0.1.0 rm"}}]})
        with self.assertRaises(smoke.Broken):
            smoke._sterile("orient", {"version": "0.1.0"})


if __name__ == "__main__":
    unittest.main()

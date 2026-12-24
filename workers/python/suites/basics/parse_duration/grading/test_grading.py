import unittest

from durations import parse_duration


class Grading(unittest.TestCase):
    def test_valid(self):
        cases = {"1h30m": 5400, "45s": 45, "2h 5s": 7205, "1h2m3s": 3723, "0s": 0}
        for text, expected in cases.items():
            with self.subTest(text):
                self.assertEqual(parse_duration(text), expected)

    def test_invalid(self):
        for text in ["", " ", "5", "5x", "1m1h", "1s1s", "-1s", "1.5h", "h"]:
            with self.subTest(text), self.assertRaises(ValueError):
                parse_duration(text)

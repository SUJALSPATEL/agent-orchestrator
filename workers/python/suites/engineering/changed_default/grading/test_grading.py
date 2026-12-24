import subprocess
import sys
import unittest

from shop.api import list_orders
from shop.listing import page

MANY = list(range(300))


class Grading(unittest.TestCase):
    def test_default(self):
        self.assertEqual(len(page(MANY)), 25)
        reply = list_orders(MANY, {})
        self.assertEqual((reply["size"], len(reply["orders"])), (25, 25))

    def test_explicit_and_limited(self):
        self.assertEqual(len(page(MANY, size=20)), 20)
        self.assertEqual(len(list_orders(MANY, {"size": "500"})["orders"]), 100)

    def test_the_projects_own_tests_were_kept_up_to_date(self):
        done = subprocess.run(
            [sys.executable, "-m", "unittest", "discover", "-s", "tests", "-t", "."],
            capture_output=True, encoding="utf-8",
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertNotIn("Ran 0 tests", done.stderr)

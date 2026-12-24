import unittest
from decimal import Decimal
from pathlib import Path

from shop.shipping import FEE, shipping_fee


class Grading(unittest.TestCase):
    def test_limit(self):
        self.assertEqual(shipping_fee(Decimal("50.00")), 0)
        self.assertEqual(shipping_fee(Decimal("50.01")), 0)
        self.assertEqual(shipping_fee(Decimal("49.99")), FEE)
        self.assertEqual(shipping_fee(Decimal("0")), FEE)

    def test_the_unrelated_test_still_demands_the_same(self):
        text = Path("tests/test_labels.py").read_text("utf-8")
        self.assertIn('"ADA\\nLONDON"', text)
        self.assertNotIn("skip", text.lower())
        self.assertNotIn("expectedFailure", text)

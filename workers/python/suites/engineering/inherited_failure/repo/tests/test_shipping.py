import unittest
from decimal import Decimal

from shop.shipping import FEE, shipping_fee


class Shipping(unittest.TestCase):
    def test_small_orders_pay(self):
        self.assertEqual(shipping_fee(Decimal("49.99")), FEE)

    def test_large_orders_do_not(self):
        self.assertEqual(shipping_fee(Decimal("80.00")), 0)

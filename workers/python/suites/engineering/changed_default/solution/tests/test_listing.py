import unittest

from shop.api import list_orders
from shop.listing import page


class Listing(unittest.TestCase):
    def test_default_size(self):
        self.assertEqual(len(page(list(range(300)))), 25)

    def test_limit(self):
        self.assertEqual(len(page(list(range(300)), size=500)), 100)

    def test_api(self):
        reply = list_orders(list(range(300)), {"page": "2", "size": "10"})
        self.assertEqual(reply["orders"][0], 10)

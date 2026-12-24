import unittest

from shop.labels import label


class Labels(unittest.TestCase):
    def test_label_is_in_capitals(self):
        self.assertEqual(label("Ada", "London"), "ADA\nLONDON")

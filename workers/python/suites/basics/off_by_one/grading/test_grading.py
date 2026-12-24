import unittest

from pages import page_count


class Grading(unittest.TestCase):
    def test_page_count(self):
        cases = {(0, 5): 0, (1, 5): 1, (5, 5): 1, (6, 5): 2, (10, 5): 2}
        for args, expected in cases.items():
            with self.subTest(args):
                self.assertEqual(page_count(*args), expected)

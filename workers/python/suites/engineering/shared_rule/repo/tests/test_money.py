import unittest

from shop.invoice import invoice_total
from shop.refund import refund


class Money(unittest.TestCase):
    def test_totals(self):
        self.assertEqual(invoice_total(2.50, 4), 10.00)
        self.assertEqual(invoice_total(9.99, 1, 10), 8.99)

    def test_refund(self):
        self.assertEqual(refund(20.00, 50), 10.00)

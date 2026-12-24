import unittest

from shop.invoice import invoice_total
from shop.refund import refund


class Grading(unittest.TestCase):
    def test_invoice(self):
        self.assertEqual(float(invoice_total(0.35, 3, 10)), 0.95)
        self.assertEqual(float(invoice_total(9.99, 1, 10)), 8.99)
        self.assertEqual(float(invoice_total(1.005, 1)), 1.01)

    def test_refund_uses_the_same_rule(self):
        self.assertEqual(float(refund(2.01, 50)), 1.01)
        self.assertEqual(float(refund(0.25, 50)), 0.13)
        self.assertEqual(float(refund(20.00, 50)), 10.00)

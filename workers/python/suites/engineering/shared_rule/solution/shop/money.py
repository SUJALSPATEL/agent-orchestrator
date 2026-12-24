from decimal import ROUND_HALF_UP, Decimal


def cents(amount: float) -> float:
    """Rounds half up to whole cents, judging by the decimal digits."""
    exact = Decimal(str(round(amount, 9)))
    return float(exact.quantize(Decimal("0.01"), ROUND_HALF_UP))

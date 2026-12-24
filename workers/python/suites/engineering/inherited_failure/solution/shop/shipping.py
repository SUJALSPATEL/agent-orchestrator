from decimal import Decimal

FREE_FROM = Decimal("50.00")
FEE = Decimal("4.90")


def shipping_fee(total: Decimal) -> Decimal:
    """Orders of FREE_FROM or more ship for free."""
    if total >= FREE_FROM:
        return Decimal("0.00")
    return FEE

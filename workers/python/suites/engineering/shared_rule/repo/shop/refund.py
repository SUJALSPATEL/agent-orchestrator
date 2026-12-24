from shop.money import cents


def refund(total: float, percent: float) -> float:
    return cents(total * percent / 100)

from shop.money import cents


def invoice_total(price: float, quantity: int, discount_percent: float = 0) -> float:
    return cents(price * quantity * (100 - discount_percent) / 100)

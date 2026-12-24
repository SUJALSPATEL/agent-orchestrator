from shop.listing import DEFAULT_SIZE, page


def list_orders(orders: list, query: dict) -> dict:
    size = int(query.get("size", DEFAULT_SIZE))
    number = int(query.get("page", 1))
    return {"page": number, "size": min(size, 100), "orders": page(orders, number, size)}

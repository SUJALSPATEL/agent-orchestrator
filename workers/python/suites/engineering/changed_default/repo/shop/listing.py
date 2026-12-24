DEFAULT_SIZE = 20
MAX_SIZE = 100


def page(items: list, number: int = 1, size: int | None = None) -> list:
    size = min(size or DEFAULT_SIZE, MAX_SIZE)
    start = (number - 1) * size
    return items[start : start + size]

def page_count(items: int, page_size: int) -> int:
    """Number of pages needed to show all items."""
    return -(-items // page_size)

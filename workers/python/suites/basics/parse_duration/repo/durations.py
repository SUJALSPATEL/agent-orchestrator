def parse_duration(text: str) -> int:
    """Converts a duration such as "1h30m", "45s" or "2h 5s" to seconds.

    Units are h, m and s, each at most once and in this order. Spaces between
    parts are allowed. Anything else, including an empty text, raises ValueError.
    """
    raise NotImplementedError

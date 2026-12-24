import re


def parse_duration(text: str) -> int:
    """Converts a duration such as "1h30m", "45s" or "2h 5s" to seconds.

    Units are h, m and s, each at most once and in this order. Spaces between
    parts are allowed. Anything else, including an empty text, raises ValueError.
    """
    found = re.fullmatch(r"(?:(\d+)h)? *(?:(\d+)m)? *(?:(\d+)s)?", text)
    if not found or not any(found.groups()):
        raise ValueError(f"not a duration: {text!r}")
    hours, minutes, seconds = (int(part or 0) for part in found.groups())
    return hours * 3600 + minutes * 60 + seconds

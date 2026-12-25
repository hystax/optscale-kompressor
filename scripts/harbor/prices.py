"""List prices of the models the Harbor runs use, and what one request cost.

One table for every script here, so a price change lands in all of them.
Standard library only.
"""

PRICE = {  # $/MTok: input, cache read, 5m write, 1h write, output
    "claude-opus-5-5": (4.0, 0.20, 5.0, 8.0, 20.0),
    "claude-opus-5": (5.0, 0.50, 6.25, 10.0, 25.0),
    "claude-opus-4-8": (5.0, 0.50, 6.25, 10.0, 25.0),
    "claude-sonnet-5-5": (2.0, 0.20, 2.5, 4.0, 10.0),
    "claude-haiku-5-5": (0.10, 0.01, 0.125, 0.20, 0.50),
}

USAGE = ("prompt_tokens", "cache_read_tokens", "cache_write_tokens", "completion_tokens")


def row_dollars(row, model=None):
    """What one `proxy_requests` row cost, or None if its model has no price.

    `model` stands in for a row that did not record its own. A row with no
    usage at all cost nothing whatever its model, so it is 0.0, not None.

    One-hour writes cost 2x input, five-minute ones 1.25x; the split is
    recorded from schema v11, and `cache_write_1h_tokens` is a share OF
    `cache_write_tokens`, not an addition to it. Without it every write is
    priced five-minute, which under-prices a run that asked for one-hour
    entries.
    """
    if not any(row.get(field) for field in USAGE):
        return 0.0
    price = PRICE.get(row.get("model") or model or "")
    if price is None:
        return None
    inp, read, w5, w1h, out = price
    written = row.get("cache_write_tokens") or 0
    hour = min(row.get("cache_write_1h_tokens") or 0, written)
    return ((row.get("prompt_tokens") or 0) * inp
            + (row.get("cache_read_tokens") or 0) * read
            + (written - hour) * w5 + hour * w1h
            + (row.get("completion_tokens") or 0) * out) / 1e6

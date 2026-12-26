"""An index's fields in a fold (SPEC §215.6)."""


def nocase(path: str) -> dict[str, str]:
    """The field at `path` without its case, for `ensure_index` and
    `drop_index`: the index `nocase(path) = …` in a filter reads."""
    return {"nocase": path}


def noaccent(path: str) -> dict[str, str]:
    """The field at `path` without its case and accents, for
    `ensure_index` and `drop_index`: the index `noaccent(path) = …` and
    `order by noaccent(path)` in a filter read."""
    return {"noaccent": path}

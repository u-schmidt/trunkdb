#!/usr/bin/env python3
"""Writes tables.rs, the folds' tables (SPEC §214.5), from Python's own
Unicode data: `python3 src/fold/tables.py > src/fold/tables.rs`.

Run once, for the Unicode version the file names. A table a release has
shipped never changes: an index may hold keys made with it (SPEC §214.5).
A newer Unicode version is a new fold beside these."""
import sys
import unicodedata as u

LATIN = [(0x61, 0x7A), (0xDF, 0xF6), (0xF8, 0x24F), (0x250, 0x2AF),
         (0x1E00, 0x1EFF), (0x2C60, 0x2C7F), (0xA722, 0xA7FF), (0xAB30, 0xAB64)]
# Letters Unicode doesn't take apart.
EXTRA = {"ø": "o", "ł": "l", "đ": "d", "ħ": "h", "ŧ": "t", "ı": "i",
         "æ": "ae", "œ": "oe"}


def latin(c):
    return any(lo <= ord(c) <= hi for lo, hi in LATIN)


def plain(c):
    """A folded character without its marks, if a Latin letter."""
    base, *marks = u.normalize("NFD", c)
    if not latin(base) or not all(u.combining(m) for m in marks):
        return c
    return EXTRA.get(base, base)


every = [chr(i) for i in range(sys.maxunicode + 1) if not 0xD800 <= i < 0xE000]
one, several = [], []
for c in every:
    folded = c.casefold()
    if folded != c:
        (one if len(folded) == 1 else several).append((ord(c), folded))

# Runs of characters `step` apart, each moved by the same distance.
runs = []
for c, folded in one:
    by = ord(folded) - c
    if runs:
        lo, hi, step, moved = runs[-1]
        if moved == by and (c - hi == step or (lo == hi and c - hi <= 2)):
            runs[-1] = (lo, c, c - hi, by)
            continue
    runs.append((c, c, 1, by))

marked = [(ord(c), plain(c)) for c in every if c.casefold() == c and plain(c) != c]


def text(s):
    return '"' + "".join(c if " " < c < "\x7f" else f"\\u{{{ord(c):x}}}" for c in s) + '"'


print(f"""//! Written by `tables.py` from Unicode {u.unidata_version}, never by hand, and never
//! changed once released (SPEC §214.5).

/// Characters whose case folding is one other: the first and the last of
/// a run, how far apart they are, and how far each moves.
#[rustfmt::skip]
pub(super) const ONE: [(u32, u32, u32, i32); {len(runs)}] = [""")
for lo, hi, step, by in runs:
    print(f"    (0x{lo:x}, 0x{hi:x}, {step}, {by}),")
print(f"""];

/// Characters whose case folding is several.
#[rustfmt::skip]
pub(super) const SEVERAL: [(u32, &str); {len(several)}] = [""")
for c, folded in several:
    print(f"    (0x{c:x}, {text(folded)}),")
print(f"""];

/// Latin letters with a mark, case folded, and the letters without it.
#[rustfmt::skip]
pub(super) const MARKED: [(u32, &str); {len(marked)}] = [""")
for c, folded in marked:
    print(f"    (0x{c:x}, {text(folded)}),")
print("];")

"""A helper that the test of the set review of OpenCodeReview reads.

This file exists only on the branch `test/ocr-set-review-probe`, whose pull
request tests the review of FRAMEWORK-330 and closes without a merge.
"""

from __future__ import annotations


def last_lines(lines: list[str], count: int) -> list[str]:
    """Return the last `count` lines of `lines`, and no line when `count` is 0
    or less."""
    if count <= 0:
        return []
    return lines[-count:]


def first_lines(lines: list[str], count: int) -> list[str]:
    """Return the first `count` lines of `lines`, and no line when `count` is 0
    or less."""
    if count <= 0:
        return []
    return lines[:count]


def no_lines() -> list[str]:
    """Return no line."""
    return []

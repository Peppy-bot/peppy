"""Tests for the local Ubuntu archive."""

from unittest.mock import patch

from .ubuntu_archive import package_file


def test_package_bytes_are_identical_across_clock_ticks() -> None:
    with patch("time.time", return_value=1):
        snapshot = package_file("hello", "1.0", "amd64")
    with patch("time.time", return_value=2):
        mirror = package_file("hello", "1.0", "amd64")

    assert snapshot == mirror

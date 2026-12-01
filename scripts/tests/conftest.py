"""Shared fixtures for release script tests."""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any
from unittest.mock import patch

import httpx
import pytest
import respx

from .helpers import DOCKER_MARK, skip_docker_tests, skip_marked
from .install_helpers import DISPOSABLE_HOST_VARIABLE, is_disposable_host

INSTALL_MARK = "install"


def pytest_configure(config: pytest.Config) -> None:
    """Register the suite's custom markers."""
    config.addinivalue_line(
        "markers",
        f"{INSTALL_MARK}: marks tests that run install.sh on this machine "
        "(minutes each, vs milliseconds for the mocked suite)",
    )
    config.addinivalue_line(
        "markers",
        f"{DOCKER_MARK}: marks tests that run a container with Docker and change "
        "nothing on this machine (seconds each)",
    )


def pytest_collection_modifyitems(
    config: pytest.Config, items: list[pytest.Item]
) -> None:
    """Skip the tests that this machine cannot run.

    The install tests change the machine they run on and install the release
    archive of its platform, so they run only where the environment says the
    machine is discarded after the run. Everywhere else, a developer's laptop
    included, they skip.

    The Docker tests skip on a machine that cannot run a container with
    Docker, unless the environment says that they must run there (see
    `skip_docker_tests`).
    """
    if not is_disposable_host():
        skip_marked(
            items,
            INSTALL_MARK,
            "install.sh tests change this machine; they run only where "
            f"{DISPOSABLE_HOST_VARIABLE}=1 declares it disposable",
        )
    skip_docker_tests(items)


@pytest.fixture()
def no_prompts() -> Iterator[None]:
    """Fail the test at any prompt."""
    with (
        patch("functions.cli.Prompt.ask", side_effect=AssertionError("prompted")),
        patch("functions.cli.Confirm.ask", side_effect=AssertionError("prompted")),
    ):
        yield


@pytest.fixture()
def mock_api() -> respx.MockRouter:
    """A respx mock router for httpx requests."""
    with respx.mock(assert_all_called=False) as router:
        yield router


@pytest.fixture()
def github_client(mock_api: respx.MockRouter) -> httpx.Client:
    """An httpx.Client that routes through the respx mock."""
    return httpx.Client(
        headers={
            "Authorization": "Bearer test-token",
            "X-GitHub-Api-Version": "2022-11-28",
        },
        follow_redirects=True,
        timeout=10.0,
    )


@pytest.fixture()
def fake_release_response() -> dict[str, Any]:
    """A dict matching a GitHub release API response."""
    return {
        "id": 12345,
        "html_url": "https://github.com/test-owner/test-repo/releases/tag/v0.1.0",
        "tag_name": "v0.1.0",
        "name": "v0.1.0",
        "body": "Release notes content",
        "published_at": "2025-06-15T10:00:00Z",
        "created_at": "2025-06-15T09:00:00Z",
        "assets": [],
    }

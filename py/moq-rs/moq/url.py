"""Credential-safe URL helpers."""

from moq_ffi import moq_extract_jwt, moq_redact_url

__all__ = ["extract_jwt", "redact_url"]


def redact_url(url: str) -> str:
    """Remove userinfo, query parameters, and fragments while retaining the path."""
    return moq_redact_url(url)


def extract_jwt(url: str) -> str | None:
    """Return the first non-empty ``jwt`` query parameter, if present."""
    return moq_extract_jwt(url)

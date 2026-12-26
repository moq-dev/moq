"""Logging configuration for the underlying Rust layer."""

from __future__ import annotations

from moq_ffi import moq_log_level


def log_level(level: str = "info") -> None:
    """Set the log level of the underlying Rust layer, which writes to stderr.

    `level` is one of "error", "warn", "info", "debug", "trace" (empty string
    defaults to "info"). Errors are logged until you call it. Can only be called
    once per process; calling it again raises `moq.Error`. The `RUST_LOG`
    environment variable overrides it, and `RUST_LOG=off` logs nothing.
    """
    moq_log_level(level)

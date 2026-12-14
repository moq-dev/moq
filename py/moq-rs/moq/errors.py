"""Classification helpers for the errors raised across the FFI boundary."""

from __future__ import annotations

from moq_ffi import MoqError, moq_error_is_auth, moq_error_is_shutdown, moq_error_retry
from moq_ffi import MoqProtocolError as ProtocolError
from moq_ffi import MoqRetry as Retry
from moq_ffi._uniffi.moq import (
    _uniffi_rust_call,
    _UniffiFfiConverterString,
    _UniffiFfiConverterTypeMoqError,
    _UniffiLib,
)


def _display(self: MoqError) -> str:
    # moq-ffi exports MoqError's Display, but upstream uniffi's Python template
    # renders no traits on errors, so call the exported method directly.
    return _UniffiFfiConverterString.lift(
        _uniffi_rust_call(
            _UniffiLib.uniffi_moq_ffi_fn_method_moqerror_uniffi_trait_display,
            _UniffiFfiConverterTypeMoqError.lower(self),
        )
    )


MoqError.__str__ = _display


def is_shutdown(err: BaseException) -> bool:
    """True for `Cancelled` and `Closed`, which arise from graceful shutdown
    rather than actual failures.

    Useful for breaking out of an `async for` without treating the expected
    end-of-stream error as a problem.
    """
    return isinstance(err, MoqError) and moq_error_is_shutdown(err)


def is_auth(err: BaseException) -> bool:
    """True for HTTP 401/403, an expired or malformed token, a protocol Unauthorized
    or Expired session close, and a track revocation.

    Unlike a transport failure, retrying without new credentials won't help, so
    callers should surface these rather than reconnect.
    """
    return isinstance(err, MoqError) and moq_error_is_auth(err)


def retry(err: BaseException) -> Retry | None:
    """What to do after a request failed with ``err``, or None if ``err`` is not a moq error.

    ``Retry.SAME`` asks the same source again, ``Retry.REROUTE`` needs another route, and
    ``Retry.NEVER`` repeats on every attempt. A session close answers ``SAME`` whatever its
    code, so check :func:`is_auth` before reconnecting.
    """
    if isinstance(err, MoqError):
        return moq_error_retry(err)
    return None


def protocol_error(err: BaseException) -> ProtocolError | None:
    """The structured protocol failure, or None if `err` is not one.

    A protocol error carries the peer's session or stream scope, the verbatim
    wire code, a known kind when recognized, and a diagnostic message.
    """
    if isinstance(err, MoqError.Protocol):
        return err.details
    return None

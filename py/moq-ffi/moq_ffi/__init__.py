"""Raw UniFFI bindings for the Media over QUIC Rust crates.

This package exposes the auto-generated bindings exactly as uniffi-bindgen
emits them (the `Moq`-prefixed classes). It is the native foundation that the
ergonomic `moq` wrapper builds on. Most callers want `moq`, not this.

The compiled cdylib plus generated bindings live in the private `_uniffi`
submodule; everything public is re-exported here.
"""

import atexit
import ctypes
import os
import sys

from ._uniffi import *  # noqa: F403
from ._uniffi import moq as _generated
from ._uniffi.moq import _UniffiLib

# Rust runtime workers wake awaiting coroutines through a ctypes
# callback, and CPython (before 3.14) kills a foreign thread that touches the
# interpreter once finalization has begun: pthread_exit, whose unwind aborts in
# Rust. atexit runs before finalization, after the program's own handlers, so
# join the workers here. Calls after this point resolve as cancelled.
_UniffiLib.moq_ffi_shutdown.argtypes = ()
_UniffiLib.moq_ffi_shutdown.restype = None
atexit.register(_UniffiLib.moq_ffi_shutdown)

_UniffiLib.moq_ffi_started.argtypes = ()
_UniffiLib.moq_ffi_started.restype = ctypes.c_bool


class _Forked:
    """Stands in for the native library in a child forked after the runtime started."""

    def __getattr__(self, name: str):
        # Inherited handles are still garbage collected: leak them, since the parent owns
        # the threads their release would wait on.
        if name.startswith("uniffi_moq_ffi_fn_free_"):
            return lambda *_: None
        raise RuntimeError(
            "moq can't be used in a process forked after its parent used it: "
            'use the "spawn" multiprocessing start method, or fork before using moq'
        )


def _after_fork() -> None:
    # The child has the runtime's memory but none of its threads, so a native call, or the
    # exit hook joining them, would hang. Before the runtime starts there is nothing to lose
    # and the child starts its own.
    if _UniffiLib.moq_ffi_started():
        atexit.unregister(_UniffiLib.moq_ffi_shutdown)
        # The generated code looks its library up in this global on every call. One already
        # awaiting at the fork keeps the real functions, and never resolves.
        _generated._UniffiLib = _Forked()


# Windows has no fork.
if sys.platform != "win32":
    os.register_at_fork(after_in_child=_after_fork)

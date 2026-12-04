"""ctypes bridge to the irisp_embed shared library.

Why ctypes instead of PyO3: the wheel stays pure Python, so one package works
for every CPython version/ABI on a platform and the build only needs `cargo`.
The C ABI is the same contract the C++ binding uses.
"""

import ctypes
import os
import sys
from pathlib import Path

TOOL_FN = ctypes.CFUNCTYPE(
    ctypes.c_int32,
    ctypes.c_void_p,
    ctypes.c_char_p,
    ctypes.POINTER(ctypes.c_void_p),
    ctypes.POINTER(ctypes.c_void_p),
)
APPROVAL_FN = ctypes.CFUNCTYPE(
    ctypes.c_int32,
    ctypes.c_void_p,
    ctypes.c_char_p,
    ctypes.POINTER(ctypes.c_void_p),
)
EVENT_FN = ctypes.CFUNCTYPE(None, ctypes.c_void_p, ctypes.c_char_p)


def _library_names():
    if sys.platform == "win32":
        return ["irisp_embed.dll"]
    if sys.platform == "darwin":
        return ["libirisp_embed.dylib", "libirisp_embed.so"]
    return ["libirisp_embed.so"]


def _candidates():
    override = os.environ.get("IRISP_EMBED_LIB")
    if override:
        yield Path(override)
    here = Path(__file__).resolve().parent
    for name in _library_names():
        yield here / "lib" / name
    # development checkout: embed/target/release
    root = here.parents[2] if len(here.parents) > 2 else here
    for name in _library_names():
        yield root / "target" / "release" / name
        yield root / "dist" / "lib" / name


_lib = None


def lib():
    global _lib
    if _lib is not None:
        return _lib

    errors = []
    for path in _candidates():
        if not path.is_file():
            continue
        try:
            loaded = ctypes.CDLL(str(path))
            _configure(loaded)
            _lib = loaded
            return _lib
        except OSError as exc:  # pragma: no cover - platform specific
            errors.append("%s: %s" % (path, exc))

    hint = "; ".join(errors) if errors else "no libirisp_embed found"
    raise OSError(
        "irisp_embed native library not found (%s). Build it with "
        "`cargo build -p irisp-embed-ffi --release` or set IRISP_EMBED_LIB." % hint
    )


def _configure(loaded):
    loaded.irisp_agent_new.argtypes = [
        ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    loaded.irisp_agent_new.restype = ctypes.c_void_p

    loaded.irisp_agent_register_tool.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    loaded.irisp_agent_register_tool.restype = ctypes.c_int32

    loaded.irisp_agent_set_approval.argtypes = [
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    loaded.irisp_agent_set_approval.restype = ctypes.c_int32

    loaded.irisp_agent_run.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.POINTER(ctypes.c_void_p),
    ]
    loaded.irisp_agent_run.restype = ctypes.c_int32

    loaded.irisp_agent_cancel.argtypes = [ctypes.c_void_p]
    loaded.irisp_agent_cancel.restype = None
    loaded.irisp_agent_reset.argtypes = [ctypes.c_void_p]
    loaded.irisp_agent_reset.restype = None

    loaded.irisp_agent_tool_names.argtypes = [ctypes.c_void_p]
    loaded.irisp_agent_tool_names.restype = ctypes.c_void_p
    loaded.irisp_agent_history.argtypes = [ctypes.c_void_p]
    loaded.irisp_agent_history.restype = ctypes.c_void_p

    loaded.irisp_agent_free.argtypes = [ctypes.c_void_p]
    loaded.irisp_agent_free.restype = None

    loaded.irisp_string_new.argtypes = [ctypes.c_char_p]
    loaded.irisp_string_new.restype = ctypes.c_void_p
    loaded.irisp_string_free.argtypes = [ctypes.c_void_p]
    loaded.irisp_string_free.restype = None

    loaded.irisp_version.argtypes = []
    loaded.irisp_version.restype = ctypes.c_void_p


def callback_ptr(callback):
    """Turn a CFunctionType into a plain pointer (or NULL)."""
    if callback is None:
        return None
    return ctypes.cast(callback, ctypes.c_void_p)


def take_string(pointer):
    """Copy and release a Rust-allocated string."""
    if not pointer:
        return ""
    try:
        return ctypes.string_at(pointer).decode("utf-8", "replace")
    finally:
        lib().irisp_string_free(pointer)

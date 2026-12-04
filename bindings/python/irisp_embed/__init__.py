"""irisp_embed — embeddable AI agent.

    from irisp_embed import Agent

    agent = Agent(base_url="http://127.0.0.1:8080/v1", model="gpt-4o-mini",
                  api_key="sk-...")
    agent.on_event = lambda event: print(event.type, event.data)
    print(agent.run("你好").text)

The heavy lifting (streaming, tool loop, MCP) happens in Rust; this module is a
thin wrapper over the C ABI.
"""

import ctypes
import json
import threading
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, List, Optional

from ._ffi import APPROVAL_FN, EVENT_FN, TOOL_FN, callback_ptr, lib, take_string

__all__ = ["Agent", "Event", "RunResult", "EmbedError", "version", "__version__"]
__version__ = "0.1.0"


class EmbedError(Exception):
    """Structured error raised by the agent core."""

    def __init__(self, payload):
        if isinstance(payload, str):
            try:
                payload = json.loads(payload)
            except json.JSONDecodeError:
                payload = {"code": "internal", "message": payload}
        self.code = payload.get("code", "internal")
        self.message = payload.get("message", "")
        self.retryable = bool(payload.get("retryable", False))
        super().__init__("%s: %s" % (self.code, self.message))


@dataclass(frozen=True)
class Event:
    """One streaming event. `data` mirrors the Rust event payload."""

    type: str
    data: Dict[str, Any]
    run_id: str = ""
    seq: int = 0
    ts_ms: int = 0

    @classmethod
    def from_dict(cls, payload):
        return cls(
            type=payload.get("type", ""),
            data=payload.get("data") or {},
            run_id=payload.get("run_id", ""),
            seq=int(payload.get("seq") or 0),
            ts_ms=int(payload.get("ts_ms") or 0),
        )


@dataclass
class RunResult:
    text: str = ""
    reasoning: str = ""
    usage: Dict[str, Any] = field(default_factory=dict)
    turns: int = 0
    tool_calls: int = 0
    cancelled: bool = False
    duration_ms: int = 0
    raw: Dict[str, Any] = field(default_factory=dict)


def version():
    return take_string(lib().irisp_version())


class Agent:
    """One agent instance == one in-memory session.

    Safe to share between threads for `cancel()`; `run()` must not be called
    concurrently on the same instance.
    """

    def __init__(self, config=None, **options):
        if config is None:
            merged = {}
        elif isinstance(config, str):
            merged = json.loads(config)
        elif isinstance(config, dict):
            merged = dict(config)
        else:
            raise TypeError("config must be a dict, JSON string or None")
        merged.update(options)
        if "base_url" not in merged or "model" not in merged:
            raise ValueError("base_url and model are required")

        self._handle = None
        self._lock = threading.Lock()
        self._tool_callbacks = []
        # Every callback object handed to Rust is kept alive: the native side
        # only stores the raw function pointer, so dropping the ctypes wrapper
        # while a run is in flight would jump into freed trampoline memory.
        self._approval_callbacks = []
        self._approval_callback = None
        self._approval_handler = None
        self.on_event: Optional[Callable[[Event], None]] = None

        payload = json.dumps(merged, ensure_ascii=False).encode("utf-8")
        error = ctypes.c_void_p()
        handle = lib().irisp_agent_new(payload, ctypes.byref(error))
        if not handle:
            raise EmbedError(take_string(error))
        self._handle = handle

    # ------------------------------------------------------------- lifecycle

    def close(self):
        with self._lock:
            if self._handle:
                lib().irisp_agent_free(self._handle)
                self._handle = None

    def __enter__(self):
        return self

    def __exit__(self, *exc_info):
        self.close()

    def __del__(self):  # pragma: no cover - best effort
        try:
            self.close()
        except Exception:
            pass

    # ---------------------------------------------------------------- tools

    def register_tool(self, name, description, parameters, handler):
        """Register a Python function as a model tool.

        `handler(args: dict) -> dict | str`; raising turns into a tool error that
        the model sees as the tool result.
        """

        spec = json.dumps(
            {"name": name, "description": description, "parameters": parameters},
            ensure_ascii=False,
        ).encode("utf-8")

        def trampoline(_user_data, args_json, out_result, out_error):
            try:
                args = json.loads(args_json.decode("utf-8")) if args_json else {}
                result = handler(args)
                if isinstance(result, str):
                    text = result
                else:
                    text = json.dumps(result, ensure_ascii=False)
                out_result[0] = lib().irisp_string_new(text.encode("utf-8"))
                return 0
            except Exception as exc:  # deliver the failure to the model
                out_error[0] = lib().irisp_string_new(str(exc).encode("utf-8"))
                return 1

        callback = TOOL_FN(trampoline)
        # keep a strong reference for the lifetime of the agent
        self._tool_callbacks.append(callback)

        error = ctypes.c_void_p()
        code = lib().irisp_agent_register_tool(
            self._handle, spec, callback_ptr(callback), None, ctypes.byref(error)
        )
        if code != 0:
            raise EmbedError(take_string(error))

    def set_approval(self, handler):
        """Approve risky builtin tools (write_file / shell).

        `handler(request: dict) -> bool | (bool, str)`. Without a handler they
        are denied by default.
        """

        if handler is None:
            # Clear the native pointer first, then release the Python wrapper.
            error = ctypes.c_void_p()
            lib().irisp_agent_set_approval(
                self._handle, None, None, ctypes.byref(error)
            )
            self._approval_handler = None
            self._approval_callback = None
            self._approval_callbacks.clear()
            return

        def trampoline(_user_data, request_json, out_reason):
            try:
                request = json.loads(request_json.decode("utf-8")) if request_json else {}
                decision = handler(request)
                if isinstance(decision, tuple):
                    allowed, reason = decision[0], (decision[1] if len(decision) > 1 else "")
                else:
                    allowed, reason = bool(decision), ""
                if allowed:
                    return 1
                if reason:
                    out_reason[0] = lib().irisp_string_new(str(reason).encode("utf-8"))
                return 0
            except Exception as exc:
                out_reason[0] = lib().irisp_string_new(str(exc).encode("utf-8"))
                return 0

        callback = APPROVAL_FN(trampoline)
        error = ctypes.c_void_p()
        code = lib().irisp_agent_set_approval(
            self._handle, callback_ptr(callback), None, ctypes.byref(error)
        )
        if code != 0:
            raise EmbedError(take_string(error))
        # The core has switched to the new callback; keeping every old wrapper
        # alive would leak one ctypes callback per replacement.
        self._approval_callbacks[:] = [callback]
        self._approval_callback = callback
        self._approval_handler = handler

    # ------------------------------------------------------------------ run

    def run(self, prompt, on_event=None):
        """Blocking run. Returns `RunResult`.

        Events are delivered synchronously on this thread. For asyncio use
        `await agent.run_async(prompt)`.
        """

        sink = on_event or self.on_event
        callback = None
        if sink is not None:
            def trampoline(_user_data, event_json):
                try:
                    payload = json.loads(event_json.decode("utf-8"))
                except (ValueError, AttributeError):
                    return
                try:
                    sink(Event.from_dict(payload))
                except Exception:  # host callback errors must not kill the run
                    pass

            callback = EVENT_FN(trampoline)

        result_ptr = ctypes.c_void_p()
        error_ptr = ctypes.c_void_p()
        code = lib().irisp_agent_run(
            self._handle,
            prompt.encode("utf-8"),
            callback_ptr(callback),
            None,
            ctypes.byref(result_ptr),
            ctypes.byref(error_ptr),
        )
        if code != 0:
            raise EmbedError(take_string(error_ptr))
        return self._to_result(json.loads(take_string(result_ptr)))

    async def run_async(self, prompt, on_event=None):
        import asyncio

        return await asyncio.to_thread(self.run, prompt, on_event)

    # ------------------------------------------------------------- utilities

    def cancel(self):
        if self._handle:
            lib().irisp_agent_cancel(self._handle)

    def reset(self):
        if self._handle:
            lib().irisp_agent_reset(self._handle)

    def _query_json(self, function) -> Any:
        if not self._handle:
            raise EmbedError({"code": "invalid_config", "message": "agent is closed"})
        pointer = function(self._handle)
        if not pointer:
            raise EmbedError(
                {"code": "invalid_config", "message": "agent handle is not valid (already freed?)"}
            )
        return json.loads(take_string(pointer))

    def tool_names(self) -> List[str]:
        return self._query_json(lib().irisp_agent_tool_names)

    def history(self) -> List[Dict[str, Any]]:
        return self._query_json(lib().irisp_agent_history)

    @staticmethod
    def _to_result(payload):
        return RunResult(
            text=payload.get("text", ""),
            reasoning=payload.get("reasoning", ""),
            usage=payload.get("usage") or {},
            turns=int(payload.get("turns") or 0),
            tool_calls=int(payload.get("tool_calls") or 0),
            cancelled=bool(payload.get("cancelled")),
            duration_ms=int(payload.get("duration_ms") or 0),
            raw=payload,
        )

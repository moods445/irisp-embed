#!/usr/bin/env python3
"""Deterministic OpenAI-compatible streaming server for tests.

Behaviour is driven by markers inside the last user message:

  USE_TOOL:<name>:<json-args>   -> emits one tool call and finish_reason=tool_calls
  REASON                        -> emits reasoning_content deltas before the text
  CANCEL                        -> streams slowly so the host can cancel mid-run
  SLOW                          -> delays 3s before responding
  ERROR                         -> emits an SSE error frame (rate limit)
  default                       -> streams `echo: <prompt>`

The server also emits `: keepalive` comments and a final chunk carrying `usage`,
matching the real providers the agent is tested against.
"""

import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOOL_ECHO = {
    "type": "function",
    "function": {
        "name": "echo",
        "description": "echo text back",
        "parameters": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
}

TOOL_WRITE = {
    "type": "function",
    "function": {
        "name": "write_file",
        "description": "write a file",
        "parameters": {
            "type": "object",
            "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
            "required": ["path", "content"],
        },
    },
}


def sse(payload):
    return f"data: {json.dumps(payload, ensure_ascii=False)}\n\n".encode()


def chunk(delta, finish=None, usage=None):
    body = {
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": int(time.time()),
        "model": "mock-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    }
    if usage is not None:
        body["usage"] = usage
    return body


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args):  # keep test output clean
        pass

    def do_GET(self):
        if self.path.rstrip("/").endswith("/models"):
            body = json.dumps(
                {"object": "list", "data": [{"id": "mock-model", "object": "model"}]}
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_error(404)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        try:
            request = json.loads(raw or b"{}")
        except json.JSONDecodeError:
            self.send_error(400, "invalid json")
            return

        messages = request.get("messages") or []
        last = next((m for m in reversed(messages) if m.get("role") == "user"), {})
        # only the newest message counts: a historical tool message must not
        # hijack a fresh prompt
        newest = messages[-1] if messages else {}
        last_tool = newest if newest.get("role") == "tool" else None
        prompt = last.get("content") or ""
        if isinstance(prompt, list):
            prompt = " ".join(part.get("text", "") for part in prompt if isinstance(part, dict))

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()

        try:
            self.stream(prompt, last_tool, request)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def stream(self, prompt, last_tool, request):
        self.wfile.write(b": keepalive\n\n")
        self.wfile.flush()

        if last_tool is not None:
            text = f"tool result: {last_tool.get('content', '')}"
            for piece in [text[i : i + 8] for i in range(0, len(text), 8)]:
                self.wfile.write(sse(chunk({"content": piece})))
                self.wfile.flush()
            self.finish("stop")
            return

        if prompt.startswith("USE_TOOL:"):
            _, name, args = prompt.split(":", 2)
            call = {
                "index": 0,
                "id": "call_mock_1",
                "type": "function",
                "function": {"name": name, "arguments": args},
            }
            self.wfile.write(sse(chunk({"role": "assistant", "content": ""})))
            # split the arguments to exercise incremental assembly
            half = len(args) // 2
            self.wfile.write(
                sse(
                    chunk(
                        {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_mock_1",
                                    "type": "function",
                                    "function": {"name": name, "arguments": args[:half]},
                                }
                            ]
                        }
                    )
                )
            )
            self.wfile.write(
                sse(
                    chunk(
                        {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "function": {"arguments": args[half:]},
                                }
                            ]
                        }
                    )
                )
            )
            self.wfile.write(sse(chunk({}, finish="tool_calls")))
            self.wfile.write(sse(chunk({}, usage={"prompt_tokens": 12, "completion_tokens": 7, "total_tokens": 19, "completion_tokens_details": {"reasoning_tokens": 3}})))
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
            return

        if prompt == "ERROR":
            self.wfile.write(
                sse({"error": {"message": "七牛云: rate limit reached for RPM", "type": "api_error"}})
            )
            self.wfile.flush()
            return

        if prompt == "SLOW":
            time.sleep(3)

        text = f"echo: {prompt}"
        if prompt.startswith("REASON"):
            for piece in ["先想", "一下"]:
                self.wfile.write(sse(chunk({"reasoning_content": piece})))
                self.wfile.flush()
                time.sleep(0.01)

        step = 3 if prompt == "CANCEL" else 8
        for i in range(0, len(text), step):
            self.wfile.write(sse(chunk({"content": text[i : i + step]})))
            self.wfile.flush()
            if prompt == "CANCEL":
                time.sleep(0.2)
        self.finish("stop", usage={"prompt_tokens": 5, "completion_tokens": len(text), "total_tokens": 5 + len(text)})

    def finish(self, reason, usage=None):
        self.wfile.write(sse(chunk({}, finish=reason, usage=usage)))
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def main():
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 0
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print(json.dumps({"port": server.server_address[1]}), flush=True)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        thread.join()
    except KeyboardInterrupt:
        server.shutdown()


if __name__ == "__main__":
    main()

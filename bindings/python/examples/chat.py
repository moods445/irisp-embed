#!/usr/bin/env python3
"""CLI chat example.

    IRISP_BASE_URL=http://127.0.0.1:8080/v1 IRISP_MODEL=gpt-4o-mini \
    IRISP_API_KEY=sk-... python examples/chat.py
"""

import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from irisp_embed import Agent, EmbedError  # noqa: E402


def main():
    base_url = os.environ.get("IRISP_BASE_URL")
    model = os.environ.get("IRISP_MODEL")
    if not base_url or not model:
        print("set IRISP_BASE_URL and IRISP_MODEL", file=sys.stderr)
        return 1

    agent = Agent(
        base_url=base_url,
        model=model,
        api_key=os.environ.get("IRISP_API_KEY", ""),
        workspace_root=os.getcwd(),
    )

    def on_event(event):
        if event.type == "reasoning_delta":
            print("\033[2m%s\033[0m" % event.data["text"], end="", flush=True)
        elif event.type == "text_delta":
            print(event.data["text"], end="", flush=True)
        elif event.type == "tool_call_start":
            print("\n[tool] %s %s" % (event.data["name"], event.data["arguments"]))

    def on_approval(request):
        answer = input(
            "\n[approval] %s (%s) 允许？[y/N] " % (request["tool"], request["risk"])
        )
        return (answer.strip().lower() == "y", "用户在终端拒绝")

    agent.on_event = on_event
    agent.set_approval(on_approval)

    try:
        while True:
            try:
                prompt = input("\n> ").strip()
            except EOFError:
                break
            if not prompt:
                break
            try:
                result = agent.run(prompt)
                print("\n\n[usage] %s" % result.usage)
            except EmbedError as error:
                print("\nerror: %s (retryable=%s)" % (error.code, error.retryable))
    finally:
        agent.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

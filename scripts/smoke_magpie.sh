#!/usr/bin/env bash
# Real-model smoke test against the local Magpie proxy configured in opencode.
# Secrets never live in this repo: they are read from the opencode config at
# runtime.
#
#   scripts/smoke_magpie.sh                                   # qnaigc/qiniu/conatus-free
#   IRISP_MODEL=qnaigc/tencent/hy3-preview scripts/smoke_magpie.sh
set -euo pipefail

cd "$(dirname "$0")/.."
CONFIG="${OPENCODE_CONFIG:-$HOME/.config/opencode/opencode.json}"

if [ ! -f "$CONFIG" ]; then
  echo "opencode config not found: $CONFIG" >&2
  exit 1
fi

read -r BASE_URL API_KEY DEFAULT_MODEL < <(
  python3 - "$CONFIG" <<'PY'
import json
import sys

config = json.load(open(sys.argv[1]))
providers = config.get("providers") or config["provider"]
magpie = providers["magpie"]["settings"]
print(magpie["baseURL"], magpie["apiKey"], config.get("model", "qnaigc/qiniu/conatus-free"))
PY
)

export IRISP_BASE_URL="${IRISP_BASE_URL:-$BASE_URL}"
export IRISP_API_KEY="${IRISP_API_KEY:-$API_KEY}"
export IRISP_MODEL="${IRISP_MODEL:-$DEFAULT_MODEL}"

echo "==> base_url=$IRISP_BASE_URL model=$IRISP_MODEL"

PYTHONPATH=bindings/python python3 - <<'PY'
import os
from irisp_embed import Agent

agent = Agent(
    base_url=os.environ["IRISP_BASE_URL"],
    model=os.environ["IRISP_MODEL"],
    api_key=os.environ["IRISP_API_KEY"],
    timeout_ms=120000,
    max_turns=3,
)

reasoning = []
text = []


def on_event(event):
    if event.type == "reasoning_delta":
        reasoning.append(event.data["text"])
    elif event.type == "text_delta":
        text.append(event.data["text"])
    elif event.type == "tool_call_start":
        print("[tool]", event.data["name"], event.data["arguments"])


result = agent.run("用一句话介绍你自己", on_event=on_event)
print("reasoning:", "".join(reasoning)[:200])
print("text:", result.text)
print("usage:", result.usage)
print("turns:", result.turns, "cancelled:", result.cancelled)
PY

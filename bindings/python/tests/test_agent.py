"""Python binding tests. They run against embed/scripts/mock_openai_server.py."""

import json
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest

from irisp_embed import Agent, EmbedError, Event

SCRIPTS = Path(__file__).resolve().parents[3] / "scripts"


def _start_mock():
    process = subprocess.Popen(
        [sys.executable, str(SCRIPTS / "mock_openai_server.py"), "0"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    line = process.stdout.readline()
    port = json.loads(line)["port"]
    return process, "http://127.0.0.1:%d/v1" % port


@pytest.fixture(scope="module")
def base_url():
    process, url = _start_mock()
    yield url
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:  # pragma: no cover
        process.kill()


def agent(base_url, **extra):
    config = {
        "base_url": base_url,
        "model": "mock-model",
        "tools": {"builtin": False},
        "timeout_ms": 20000,
    }
    config.update(extra)
    return Agent(config)


def test_streams_text_and_reasoning(base_url):
    client = agent(base_url)
    events = []
    result = client.run("REASON 你好", on_event=events.append)

    assert result.text == "echo: REASON 你好"
    assert "先想" in result.reasoning
    types = [event.type for event in events]
    assert "reasoning_delta" in types
    assert "text_delta" in types
    assert types[-1] == "done"
    assert result.usage["total_tokens"] == 5 + len(result.text)


def test_on_event_attribute_is_used(base_url):
    client = agent(base_url)
    seen = []
    client.on_event = lambda event: seen.append((event.type, event.seq))
    client.run("hi")
    assert seen and seen[0][0] == "text_delta"
    parsed = Event.from_dict({"type": "x", "seq": 2, "data": {"a": 1}})
    assert parsed.type == "x" and parsed.seq == 2 and parsed.data == {"a": 1}


def test_tool_roundtrip(base_url):
    client = agent(base_url)
    calls = []

    def echo(args):
        calls.append(args)
        return {"text": args["text"]}

    client.register_tool(
        "echo",
        "echo text",
        {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
        echo,
    )
    events = []
    result = client.run('USE_TOOL:echo:{"text":"py"}', on_event=events.append)

    assert calls == [{"text": "py"}]
    assert result.text.startswith("tool result: ")
    assert json.loads(result.text[len("tool result: ") :]) == {"text": "py"}
    assert result.tool_calls == 1
    start = [e for e in events if e.type == "tool_call_start"][0]
    assert start.data["name"] == "echo"
    assert start.data["source"] == "host"


def test_tool_exception_is_returned_to_the_model(base_url):
    client = agent(base_url)

    def boom(_args):
        raise RuntimeError("工具炸了")

    client.register_tool("echo", "echo", {"type": "object"}, boom)
    events = []
    client.run('USE_TOOL:echo:{}', on_event=events.append)
    failed = [e for e in events if e.type == "tool_result"][0]
    assert failed.data["ok"] is False
    assert "工具炸了" in failed.data["content"]


def test_builtin_write_denied_without_approval(base_url, tmp_path):
    client = agent(base_url, tools={"builtin": True}, workspace_root=str(tmp_path))
    events = []
    client.run(
        'USE_TOOL:write_file:%s'
        % json.dumps({"path": "a.txt", "content": "x"}),
        on_event=events.append,
    )
    assert not (tmp_path / "a.txt").exists()
    tool_result = [e for e in events if e.type == "tool_result"][0]
    assert tool_result.data["source"] == "builtin"
    assert "拒绝" in tool_result.data["content"]

    approved = []
    client.set_approval(lambda request: approved.append(request) or True)
    client.reset()
    client.run(
        'USE_TOOL:write_file:%s'
        % json.dumps({"path": "a.txt", "content": "x"}),
    )
    assert (tmp_path / "a.txt").read_text() == "x"
    assert approved[0]["risk"] == "write"


def test_approval_handler_can_be_replaced_and_cleared(base_url, tmp_path):
    client = agent(base_url, tools={"builtin": True}, workspace_root=str(tmp_path))
    prompt = 'USE_TOOL:write_file:%s' % json.dumps({"path": "b.txt", "content": "x"})

    client.set_approval(lambda request: (False, "第一次拒绝"))
    client.run(prompt)
    assert not (tmp_path / "b.txt").exists()

    client.set_approval(lambda request: True)
    client.reset()
    client.run(prompt)
    assert (tmp_path / "b.txt").read_text() == "x"

    client.reset()
    client.set_approval(None)
    (tmp_path / "b.txt").unlink()
    client.run(prompt)
    assert not (tmp_path / "b.txt").exists()


def test_cancel_from_another_thread(base_url):
    client = agent(base_url)

    def cancel_later():
        time.sleep(0.25)
        client.cancel()

    thread = threading.Thread(target=cancel_later)
    thread.start()
    result = client.run("CANCEL")
    thread.join()

    assert result.cancelled
    assert result.text.startswith("echo:")


def test_rate_limit_error_is_structured(base_url):
    client = agent(base_url)
    with pytest.raises(EmbedError) as info:
        client.run("ERROR")
    assert info.value.code == "rate_limited"
    assert info.value.retryable


def test_instances_have_independent_sessions(base_url):
    first = agent(base_url)
    second = agent(base_url)
    first.run("REASON a")
    second.run("b")
    assert len(first.history()) == 2
    assert len(second.history()) == 2
    first.reset()
    assert first.history() == []
    assert len(second.history()) == 2
    assert "echo" not in first.tool_names()


def test_bad_config_is_reported(base_url):
    with pytest.raises(EmbedError):
        Agent({"base_url": "not-a-url", "model": "m"})
    with pytest.raises(ValueError):
        Agent({"model": "m"})


def test_approval_callbacks_do_not_accumulate(base_url):
    client = agent(base_url)
    for _ in range(20):
        client.set_approval(lambda request: True)
    assert len(client._approval_callbacks) <= 1
    client.set_approval(None)
    assert len(client._approval_callbacks) == 0


def test_queries_on_a_closed_agent_raise_embed_error(base_url):
    client = agent(base_url)
    client.close()
    with pytest.raises(EmbedError):
        client.history()
    with pytest.raises(EmbedError):
        client.tool_names()

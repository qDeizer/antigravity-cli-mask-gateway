#!/usr/bin/env python3
"""Live smoke test against a running agy-gateway (default http://127.0.0.1:8794)."""
import base64, json, os, sys, urllib.request
BASE = os.environ.get("GW", "http://127.0.0.1:8794")
IMG = os.environ.get("IMG", os.path.join(os.path.dirname(os.path.abspath(__file__)), "red_apple.jpg"))
M = os.environ.get("MODEL", "gemini-4-hydrogen-low")
ok = fail = 0

def call(path, body=None, stream=False):
    req = urllib.request.Request(BASE + path, data=json.dumps(body).encode() if body else None,
                                 headers={"Content-Type": "application/json", "x-api-key": "dummy"})
    with urllib.request.urlopen(req, timeout=300) as r:
        raw = r.read().decode()
    return raw if stream else json.loads(raw)

def check(name, fn):
    global ok, fail
    try:
        info = fn(); ok += 1; print(f"PASS {name}: {info}")
    except Exception as e:
        fail += 1; print(f"FAIL {name}: {e!r}")

def sse_events(raw):
    return [json.loads(l[5:]) for l in raw.splitlines() if l.startswith("data:") and l[5:].strip() != "[DONE]"]

TOOLS_A = [{"name": "get_weather", "description": "Get weather for a city",
            "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}]

check("health", lambda: (lambda h: (h["token_ok"] or 1/0, h["token_source"]))(call("/health")))
check("models", lambda: len(call("/v1/models")["data"]))

def a_text():
    r = call("/v1/messages", {"model": M, "max_tokens": 200, "system": "You are Claude Code, Anthropic's official CLI for Claude.",
                              "messages": [{"role": "user", "content": "Reply with exactly: GATEWAY-OK"}]})
    t = "".join(b.get("text", "") for b in r["content"] if b["type"] == "text")
    assert "GATEWAY-OK" in t, r; return t.strip()
check("anthropic text (+identity relocation)", a_text)

def a_stream():
    raw = call("/v1/messages", {"model": M, "max_tokens": 200, "stream": True,
                                "messages": [{"role": "user", "content": "Count 1 to 5, digits separated by spaces."}]}, True)
    ev = sse_events(raw); t = "".join(e["delta"].get("text", "") for e in ev if e["type"] == "content_block_delta")
    assert ev[-1]["type"] == "message_stop" and "3" in t; return t.strip()
check("anthropic stream", a_stream)

def a_tools():
    msgs = [{"role": "user", "content": "What's the weather in Paris? Use the tool."}]
    r = call("/v1/messages", {"model": M, "max_tokens": 500, "tools": TOOLS_A, "messages": msgs})
    tu = [b for b in r["content"] if b["type"] == "tool_use"]; assert r["stop_reason"] == "tool_use" and tu, r
    msgs += [{"role": "assistant", "content": r["content"]},
             {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tu[0]["id"], "content": "Sunny, 23C"}]}]
    r2 = call("/v1/messages", {"model": M, "max_tokens": 500, "tools": TOOLS_A, "messages": msgs})
    t = "".join(b.get("text", "") for b in r2["content"] if b["type"] == "text"); assert "23" in t, r2
    return f"{tu[0]['input']} -> {t.strip()[:60]}"
check("anthropic tool_use + tool_result 2nd turn", a_tools)

def a_claude():
    r = call("/v1/messages", {"model": "claude-sonnet-5-5-low", "max_tokens": 200,
                              "messages": [{"role": "user", "content": "Reply with exactly: SONNET-OK"}]})
    t = "".join(b.get("text", "") for b in r["content"] if b["type"] == "text"); assert "SONNET-OK" in t, r; return t.strip()
check("claude-sonnet-5-5 model", a_claude)

def a_thinking():
    raw = call("/v1/messages", {"model": "gemini-4-hydrogen-medium", "max_tokens": 2000, "stream": True,
                                "messages": [{"role": "user", "content": "Is 391 prime? Think, then answer yes/no."}]}, True)
    ev = sse_events(raw); th = "".join(e["delta"].get("thinking", "") for e in ev if e["type"] == "content_block_delta")
    assert th, "no thinking"; return f"{len(th)} chars of thinking"
check("anthropic thinking stream", a_thinking)

img = base64.b64encode(open(IMG, "rb").read()).decode()
Q = "What fruit is this? One word, in Turkish."
check("image anthropic", lambda: call("/v1/messages", {"model": M, "max_tokens": 300, "messages": [{"role": "user", "content": [
    {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": img}}, {"type": "text", "text": Q}]}]})["content"][-1]["text"].strip())
check("image chat", lambda: call("/v1/chat/completions", {"model": M, "messages": [{"role": "user", "content": [
    {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64," + img}}, {"type": "text", "text": Q}]}]})["choices"][0]["message"]["content"].strip())
check("image responses", lambda: call("/v1/responses", {"model": M, "input": [{"role": "user", "content": [
    {"type": "input_image", "image_url": "data:image/jpeg;base64," + img}, {"type": "input_text", "text": Q}]}]})["output"][-1]["content"][0]["text"].strip())

def c_tools_stream():
    tools = [{"type": "function", "function": {"name": "add", "parameters": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}, "required": ["a", "b"]}}}]
    raw = call("/v1/chat/completions", {"model": M, "stream": True, "stream_options": {"include_usage": True}, "tools": tools,
                                        "messages": [{"role": "user", "content": "Use add to compute 2+40."}]}, True)
    ev = sse_events(raw); calls = [tc for e in ev for c in e.get("choices", []) for tc in c["delta"].get("tool_calls", [])]
    assert calls and raw.rstrip().endswith("[DONE]"); c = calls[0]
    msgs = [{"role": "user", "content": "Use add to compute 2+40."},
            {"role": "assistant", "content": None, "tool_calls": [{"id": c["id"], "type": "function", "function": c["function"]}]},
            {"role": "tool", "tool_call_id": c["id"], "content": "42"}]
    r = call("/v1/chat/completions", {"model": M, "tools": tools, "messages": msgs})
    t = r["choices"][0]["message"]["content"]; assert "42" in t; return f"{c['function']['arguments']} -> {t.strip()[:40]}"
check("chat stream tool_calls + tool result", c_tools_stream)

def r_stream():
    raw = call("/v1/responses", {"model": M, "stream": True, "instructions": "You are a coding agent running in the Codex CLI.",
                                 "input": "Reply with exactly: RESP-OK",
                                 "tools": [{"type": "custom", "name": "apply_patch", "description": "patch"}]}, True)
    ev = sse_events(raw); assert ev[-1]["type"] == "response.completed", ev[-1]
    t = "".join(e.get("delta", "") for e in ev if e["type"] == "response.output_text.delta"); assert "RESP-OK" in t; return t.strip()
check("responses stream (+codex identity relocation)", r_stream)

print(f"\n{ok} passed, {fail} failed"); sys.exit(1 if fail else 0)

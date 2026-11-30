#!/usr/bin/env python3
"""Writes scripts/parity/cases/80-ollama.json: the Ollama proxy (slice 10) against the
ollama-mock-rs container the harness starts for both sides: streamed generate, chat and
function-calling chat, the tool definitions, validation and upstream errors."""

import json
import os

cases = []
MODEL = "qwen3.5:2b"
LIST_TOOL = {"type": "function", "function": {"name": "list_products", "description": "Return product list",
             "parameters": {"type": "object", "properties": {"category": {"type": "string",
                                                                          "description": "Category filter"}}}}}
SNAPSHOT_TOOL = {"type": "function", "function": {"name": "get_product_snapshot", "description": "Product",
                 "parameters": {"type": "object", "properties": {"name": {"type": "string"}}}}}


def case(name, method, path, body=None, auth="ou", **extra):
    entry = {"name": f"ollama-{name}", "method": method, "path": path, "profiles": ["local"]}
    if body is not None:
        entry["headers"] = {"Content-Type": "application/json"}
        entry["body"] = body if isinstance(body, str) else json.dumps(body)
    if auth:
        entry["auth"] = auth
    entry.update(extra)
    cases.append(entry)


case("signup", "POST", "/api/v1/users/signup",
     {"username": "ollamauser", "email": "ollamauser@example.com", "password": "Ollama-pass-1",
      "firstName": "Olla", "lastName": "Mauser"}, auth=None)
case("signin", "POST", "/api/v1/users/signin", {"username": "ollamauser", "password": "Ollama-pass-1"},
     auth=None, save={"ou": "token"})

case("definitions", "GET", "/api/v1/ollama/chat/tools/definitions")
case("definitions-anonymous", "GET", "/api/v1/ollama/chat/tools/definitions", auth=None)

case("generate", "POST", "/api/v1/ollama/generate", {"model": MODEL, "prompt": "Provide a motivational quote"})
case("generate-think", "POST", "/api/v1/ollama/generate",
     {"model": MODEL, "prompt": "Provide a motivational quote", "think": True, "options": {"temperature": 0}})
case("generate-blank", "POST", "/api/v1/ollama/generate", {"model": " ", "prompt": ""})
case("generate-missing", "POST", "/api/v1/ollama/generate", {})
case("generate-unknown-model", "POST", "/api/v1/ollama/generate", {"model": "no-such-model:1b", "prompt": "hi"})
case("generate-anonymous", "POST", "/api/v1/ollama/generate", {"model": MODEL, "prompt": "hi"}, auth=None)

case("chat", "POST", "/api/v1/ollama/chat",
     {"model": MODEL, "messages": [{"role": "user", "content": "Give me a quick status update on the Ollama mock"}],
      "think": False})
case("chat-history", "POST", "/api/v1/ollama/chat",
     {"model": MODEL, "messages": [{"role": "system", "content": "custom"},
                                   {"role": "user", "content": "Hello"},
                                   {"role": "assistant", "content": "Hi"},
                                   {"role": "user", "content": "What did I say?"}]})
case("chat-empty", "POST", "/api/v1/ollama/chat", {"model": MODEL, "messages": []})
case("chat-no-model", "POST", "/api/v1/ollama/chat", {"messages": [{"role": "user", "content": "x"}]})
case("chat-bad-role", "POST", "/api/v1/ollama/chat", {"model": MODEL, "messages": [{"role": "robot", "content": "x"}]})
case("chat-no-content", "POST", "/api/v1/ollama/chat", {"model": MODEL, "messages": [{"role": "user"}]})
case("chat-tool-no-name", "POST", "/api/v1/ollama/chat",
     {"model": MODEL, "messages": [{"role": "tool", "content": "{}"}]})
case("chat-unknown-model", "POST", "/api/v1/ollama/chat",
     {"model": "no-such-model:1b", "messages": [{"role": "user", "content": "hi"}]})

case("tools", "POST", "/api/v1/ollama/chat/tools",
     {"model": MODEL, "messages": [{"role": "user", "content": "What Beauty products do we have available?"}],
      "tools": [LIST_TOOL]})
case("tools-snapshot", "POST", "/api/v1/ollama/chat/tools",
     {"model": MODEL, "messages": [{"role": "user", "content": "Tell me about the iPhone 13 Pro"}],
      "tools": [SNAPSHOT_TOOL, LIST_TOOL]})
case("tools-empty", "POST", "/api/v1/ollama/chat/tools",
     {"model": MODEL, "messages": [{"role": "user", "content": "x"}], "tools": []})
case("tools-missing", "POST", "/api/v1/ollama/chat/tools",
     {"model": MODEL, "messages": [{"role": "user", "content": "x"}]})
case("tools-invalid", "POST", "/api/v1/ollama/chat/tools", {"model": "", "messages": [], "tools": [LIST_TOOL]})

target = os.path.join(os.path.dirname(__file__), "..", "cases", "80-ollama.json")
with open(target, "w") as out:
    json.dump(cases, out, indent=1, ensure_ascii=False)
    out.write("\n")
print(f"{len(cases)} cases written to {os.path.normpath(target)}")

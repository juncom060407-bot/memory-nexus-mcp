#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --locked --quiet

tmp=$(mktemp -d)
pid=
cleanup() {
    if [[ -n "$pid" ]]; then
        kill -TERM "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$tmp"
}
trap cleanup EXIT

unset MEMORY_NEXUS_TOKEN MEMORY_NEXUS_ALLOWED_ORIGINS
"${CARGO_TARGET_DIR:-target}/release/memory-nexus-mcp" \
    --bind 127.0.0.1:0 --data-dir "$tmp" 2>"$tmp/server.log" &
pid=$!

for ((i=0; i<100; i++)); do
    if ! kill -0 "$pid" 2>/dev/null; then
        wait "$pid" || true
        pid=
        if [[ -z "${GITHUB_ACTIONS:-}" ]] && grep -q 'cannot bind .*Operation not permitted' "$tmp/server.log"; then
            echo "Loopback bind denied. Running the HTTP router in process." >&2
            cargo test --locked --quiet --test integration demo_round_trip -- --exact --nocapture
            exit 0
        fi
        cat "$tmp/server.log" >&2
        exit 1
    fi
    if grep -q 'listening on' "$tmp/server.log"; then
        break
    fi
    sleep 0.05
done

python3 -I - "$tmp/server.log" <<'PY'
import http.client
import itertools
import json
from pathlib import Path
import re
import sys

log = Path(sys.argv[1]).read_text()
match = re.search(r"listening on http://127\.0\.0\.1:(\d+)", log)
if not match:
    sys.exit("Server did not start.\n" + log)

conn = http.client.HTTPConnection("127.0.0.1", int(match[1]), timeout=5)
headers = {"Content-Type": "application/json"}
ids = itertools.count(1)


def rpc(method, params=None, *, notify=False):
    message = {"jsonrpc": "2.0", "method": method}
    if not notify:
        message["id"] = next(ids)
    if params is not None:
        message["params"] = params
    conn.request("POST", "/mcp", json.dumps(message), headers)
    response = conn.getresponse()
    body = response.read()
    if notify:
        assert response.status == 202 and body == b""
        return
    assert response.status == 200, response.status
    reply = json.loads(body)
    assert reply["id"] == message["id"] and "result" in reply, reply
    return reply["result"]


def tool(name, **arguments):
    result = rpc("tools/call", {"name": name, "arguments": arguments})
    assert result["isError"] is False, result
    return result["structuredContent"]


version = "2025-06-18"
init = rpc("initialize", {"protocolVersion": version, "capabilities": {},
                          "clientInfo": {"name": "demo", "version": "1"}})
assert init["protocolVersion"] == version
print("initialize", version)
headers["MCP-Protocol-Version"] = version
rpc("notifications/initialized", notify=True)
print("notifications/initialized 202 (0 bytes)")
tools = rpc("tools/list")["tools"]
assert {t["name"] for t in tools} == {
    "memory_remember", "memory_recall", "memory_search", "memory_pin", "board_task"
}
print("tools/list", len(tools), "tools")

saved = tool("memory_remember", title="Build notes", content="Run tests before release.")
assert tool("memory_recall")["memories"] == [saved["memory"]]
print("memory_remember + memory_recall OK")

task = tool("board_task", action="create", title="Review build")["task"]
claim = {"action": "claim", "id": task["id"], "agent": "worker-1"}
assert tool("board_task", **claim)["task"]["assignee"] == "worker-1"
claim["agent"] = "worker-2"
duplicate = rpc("tools/call", {"name": "board_task", "arguments": claim})
assert duplicate["isError"] and "already claimed" in duplicate["content"][0]["text"]
print("board_task duplicate claim rejected")
conn.close()
PY

kill -TERM "$pid"
wait "$pid"
pid=
echo "Server stopped"

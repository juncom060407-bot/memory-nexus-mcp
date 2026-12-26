# memory-nexus-mcp

A lightweight, high-performance [Model Context Protocol (MCP)](https://modelcontextprotocol.io) server written in Rust that lets several AI agents share a common memory and coordinate work through an asynchronous task board.

It speaks JSON-RPC 2.0 over HTTP (`POST /mcp`), persists state safely to disk, and offers compact output views that reduce the number of context tokens an LLM has to read.

## Features

- **Shared memory**: store (`memory_remember`), recall (`memory_recall`), search (`memory_search`) and pin (`memory_pin`) memories with titles, tags and authors.
- **Asynchronous task board** (`board_task`): create, claim, complete, cancel, list and get tasks, with validated state transitions and protection against duplicate claims.
- **Token-saving views**: `memory_recall`, `memory_search` and `board_task` accept `format: "full" | "brief" | "index"`.
  - `full`: every field.
  - `brief`: metadata plus a 160-character preview.
  - `index`: metadata only (id, title, tags or status, timestamps).
- **Read-lock separation**: read-only tools take a shared `tokio::sync::RwLock` read guard, so concurrent lookups never block each other; only mutations take the exclusive write guard.
- **Crash-safe atomic persistence**: each change is streamed with a `BufWriter` into a temporary file in the same directory, flushed and `fsync`ed, atomically renamed into place, and followed by a directory `fsync`. Synchronous file I/O runs on `tokio::task::spawn_blocking`, and state files are created with POSIX mode `0o600`.
- **Readable snapshot**: every change also refreshes `MEMORY_SUMMARY.md`, a Markdown view of pinned memories, recent memories and the task board.
- **Optional Bearer authentication**: when `MEMORY_NEXUS_TOKEN` is set, `/mcp` requires `Authorization: Bearer <token>`, compared in constant time.
- **Simple operations**: `--bind`, `--data-dir`, `--version` and `--dry-run`.

## Architecture

```mermaid
flowchart LR
    A1[Agent A] -->|JSON-RPC 2.0 over HTTP| H
    A2[Agent B] -->|JSON-RPC 2.0 over HTTP| H
    A3[Agent C] -->|JSON-RPC 2.0 over HTTP| H

    subgraph Server[memory-nexus-mcp]
        H[axum HTTP<br/>POST /mcp, GET /health]
        AUTH{Bearer check<br/>constant time}
        MCP[MCP dispatcher<br/>initialize, tools/list, tools/call]
        STORE[Store<br/>tokio RwLock]
        IO[spawn_blocking<br/>BufWriter + fsync + rename]
    end

    H --> AUTH --> MCP --> STORE --> IO
    IO --> DB[(nexus-state.json)]
    IO --> MD[(MEMORY_SUMMARY.md)]
```

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | CLI parsing, configuration, startup checks and graceful shutdown |
| `src/server.rs` | HTTP routes, optional Bearer authentication, `/health` |
| `src/mcp.rs` | JSON-RPC 2.0 handling, tool schemas and argument parsing |
| `src/storage.rs` | Shared state, read/write locking, atomic persistence, Markdown summary |
| `src/model.rs` | Domain types, validation and `full` / `brief` / `index` rendering |

## Quick start

Requirements: a recent stable Rust toolchain.

```bash
git clone https://github.com/juncom060407-bot/memory-nexus-mcp.git
cd memory-nexus-mcp
cargo build --release

# Check configuration and data-directory permissions without starting the server
./target/release/memory-nexus-mcp --dry-run

# Start the server (defaults: 127.0.0.1:8787, ./data)
./target/release/memory-nexus-mcp
# or during development
cargo run
```

Health check:

```bash
curl -s http://127.0.0.1:8787/health
# {"status":"ok","service":"memory-nexus-mcp", ...}
```

Call a tool with `curl`:

```bash
curl -s http://127.0.0.1:8787/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory_remember","arguments":{"title":"Build notes","content":"Use cargo nextest for faster test runs.","tags":["rust"],"author":"agent-a"}}}'

curl -s http://127.0.0.1:8787/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_recall","arguments":{"limit":10,"format":"index"}}}'
```

### Configuration

| Option | Environment variable | Default | Description |
| --- | --- | --- | --- |
| `--bind` | `MEMORY_NEXUS_BIND` | `127.0.0.1:8787` | Listen address |
| `--data-dir` | `MEMORY_NEXUS_DATA_DIR` | `./data` | Directory for `nexus-state.json` and `MEMORY_SUMMARY.md` |
| — | `MEMORY_NEXUS_TOKEN` | unset | Enables Bearer authentication on `/mcp` when set |
| `--dry-run` | — | off | Validate configuration and data-directory permissions, then exit |
| `--version` | — | — | Print the version and exit |

Command-line flags take precedence over environment variables.

## MCP client configuration

For clients that connect to remote HTTP MCP servers directly:

```json
{
  "mcpServers": {
    "memory-nexus": {
      "url": "http://127.0.0.1:8787/mcp",
      "headers": {
        "Authorization": "Bearer YOUR_TOKEN_HERE"
      }
    }
  }
}
```

For clients that only support stdio servers, bridge with [`mcp-remote`](https://www.npmjs.com/package/mcp-remote):

```json
{
  "mcpServers": {
    "memory-nexus": {
      "command": "npx",
      "args": [
        "mcp-remote",
        "http://127.0.0.1:8787/mcp",
        "--header",
        "Authorization: Bearer YOUR_TOKEN_HERE"
      ]
    }
  }
}
```

Omit the `Authorization` header when `MEMORY_NEXUS_TOKEN` is not set.

## Tools

| Tool | Arguments | Description |
| --- | --- | --- |
| `memory_remember` | `title`*, `content`*, `tags`, `author`, `pinned` | Store a new memory |
| `memory_recall` | `limit`, `format` | Pinned memories first, then the most recent memories |
| `memory_search` | `query`, `tag`, `limit`, `format` | Case-insensitive keyword search over title, content and tags, optionally filtered by exact tag |
| `memory_pin` | `id`*, `pinned` (default `true`) | Pin or unpin a memory |
| `board_task` | `action`*, `id`, `title`, `description`, `agent`, `result`, `status`, `limit`, `format` | Task board operations |

\* required. `limit` defaults to 20 and is capped at 200. An unknown `format` value is rejected with a JSON-RPC invalid-params error.

### Task board lifecycle

```mermaid
stateDiagram-v2
    [*] --> open: create
    open --> claimed: claim
    open --> cancelled: cancel
    claimed --> completed: complete
    claimed --> cancelled: cancel
    completed --> [*]
    cancelled --> [*]
```

- `claim` succeeds only for `open` tasks and requires `agent`. A second claim is rejected, so exactly one agent wins even under concurrent requests.
- `complete` succeeds only for `claimed` tasks. If `agent` is given, it must match the assignee.
- `cancel` succeeds for `open` or `claimed` tasks.
- `list` accepts an optional `status` filter; `get` returns one task by `id`.

Tool-level failures (missing records, invalid transitions, validation errors) are returned as MCP tool results with `isError: true`.

## Security and design notes

- **Authentication**: set `MEMORY_NEXUS_TOKEN` to require a Bearer token on `/mcp`. Tokens are compared by hashing both values with SHA-256 and comparing the digests with `subtle::ConstantTimeEq`, so the comparison time does not depend on the token contents or length. Without a token the server runs in local development mode and prints a warning; it warns again if it listens on a non-loopback address.
- **Health checks**: `GET /health` does not require authentication so that liveness probes keep working. It only reports status, version and item counts.
- **Network exposure**: the default bind address is loopback only. Put the server behind TLS termination if it is reached over an untrusted network.
- **File permissions**: state and summary files are written with mode `0o600`, and a newly created data directory uses `0o700` on Unix.
- **Durability**: a mutation is applied to a copy of the state, written to disk, and only then swapped into memory. If the write fails, the in-memory state is unchanged and the caller receives an error. A corrupted state file makes startup fail instead of silently discarding data.
- **Single process**: the data directory is designed for one running server instance.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

[MIT](LICENSE)

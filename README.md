# memory-nexus-mcp

A lightweight, high-performance [Model Context Protocol (MCP)](https://modelcontextprotocol.io) server written in safe Rust (`#![forbid(unsafe_code)]`) that lets several AI agents share a common memory and coordinate work through an asynchronous task board.

It speaks JSON-RPC 2.0 over HTTP (`POST /mcp`), persists state safely to disk with exclusive process locking and cancellation-safe commits, and offers compact output views that cut LLM context usage by up to 88.7%.

## Features

- **Shared memory**: store (`memory_remember`), recall (`memory_recall`), search (`memory_search`) and pin (`memory_pin`) memories with titles, tags and authors.
- **Asynchronous task board** (`board_task`): create, claim, complete, cancel, list and get tasks, with validated state transitions, exclusive claim locking, and assignee-verified completion.
- **Token-saving views**: `memory_recall`, `memory_search` and `board_task` accept `format: "full" | "brief" | "index"`.
  - `full`: every field.
  - `brief`: metadata plus a 160-character Unicode-safe preview.
  - `index`: metadata only (id, title, tags or status, timestamps).
- **Read-lock separation & cancellation safety**: read-only tools take a shared `tokio::sync::RwLock` read guard; mutations move an `OwnedRwLockWriteGuard` into `tokio::task::spawn_blocking` over `Arc<Snapshot>` (single clone per commit), so client disconnects cannot release the lock mid-flush.
- **Crash-safe atomic persistence**: each change is streamed with a `BufWriter` into a unique temporary file in the same directory, flushed and `fsync`ed, atomically renamed into place, and followed by a directory `fsync`. An exclusive OS lock (`.nexus.lock` via `std::fs::File::try_lock()`) prevents dual-process corruption, and files use POSIX mode `0o600`.
- **Readable snapshot**: every change refreshes `MEMORY_SUMMARY.md`, a Markdown view of pinned memories, recent memories and the task board, isolated so a summary-write failure never rolls back an already-committed state file.
- **Hardened HTTP boundary**: explicit 1 MiB request body limit (`413 Payload Too Large`), RFC 9110 case-insensitive Bearer authentication compared in constant time via SHA-256 + `subtle::ConstantTimeEq`, and fail-closed startup when binding a non-loopback address without `MEMORY_NEXUS_TOKEN`.

## Architecture

```mermaid
flowchart LR
    A1[Agent A] -->|JSON-RPC 2.0 over HTTP| H
    A2[Agent B] -->|JSON-RPC 2.0 over HTTP| H
    A3[Agent C] -->|JSON-RPC 2.0 over HTTP| H

    subgraph Server[memory-nexus-mcp]
        H[axum HTTP<br/>POST /mcp 1 MiB cap, GET /health]
        AUTH{Bearer check<br/>SHA-256 constant time}
        MCP[MCP dispatcher<br/>initialize, tools/list, tools/call]
        STORE[Store<br/>RwLock Arc Snapshot + .nexus.lock]
        IO[spawn_blocking + OwnedWriteGuard<br/>BufWriter + fsync + rename]
    end

    H --> AUTH --> MCP --> STORE --> IO
    IO --> DB[(nexus-state.json)]
    IO -.derived view.-> MD[(MEMORY_SUMMARY.md)]
```

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | CLI parsing, fail-closed bind check, `--dry-run`, graceful SIGINT/SIGTERM shutdown |
| `src/server.rs` | HTTP routes, 1 MiB body limit, constant-time Bearer auth, `/health` |
| `src/mcp.rs` | JSON-RPC 2.0 handling, tool schemas and argument parsing |
| `src/storage.rs` | Process lock (`.nexus.lock`), `Arc<Snapshot>` RwLock, atomic persistence, Markdown summary |
| `src/model.rs` | Domain types, validation and `full` / `brief` / `index` rendering |

## Quick start

Requirements: Rust 1.89+ (uses `std::fs::File::try_lock()` with zero extra locking crates).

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
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory_remember","arguments":{"title":"Build notes","content":"Use cargo test for verification.","tags":["rust"],"author":"agent-a"}}}'

curl -s http://127.0.0.1:8787/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_recall","arguments":{"limit":10,"format":"index"}}}'
```

### Configuration

| Option | Environment variable | Default | Description |
| --- | --- | --- | --- |
| `--bind` | `MEMORY_NEXUS_BIND` | `127.0.0.1:8787` | Listen address (non-loopback requires `MEMORY_NEXUS_TOKEN`) |
| `--data-dir` | `MEMORY_NEXUS_DATA_DIR` | `./data` | Directory for `nexus-state.json`, `MEMORY_SUMMARY.md`, and `.nexus.lock` |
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
    claimed --> completed: complete (assignee required)
    claimed --> cancelled: cancel
    completed --> [*]
    cancelled --> [*]
```

- `claim` succeeds only for `open` tasks and requires `agent`. A second claim is rejected, so exactly one agent wins even under concurrent requests.
- `complete` succeeds only for `claimed` tasks and requires `agent` to match the current assignee.
- `cancel` succeeds for `open` or `claimed` tasks.
- `list` accepts an optional `status` filter; `get` returns one task by `id`.

Tool-level failures (missing records, invalid transitions, validation errors) are returned as MCP tool results with `isError: true`.

## Measured token-saving formats

Measured locally on 100 stored memories (each with a ~1.2 KB body, 3 tags, and 5 pinned items) returned by `memory_recall(limit=100)`:

| Format | JSON payload size | Reduction vs `full` |
| --- | ---: | ---: |
| `full` | 150,433 bytes | baseline |
| `brief` | 36,833 bytes | **-75.5%** |
| `index` | 16,933 bytes | **-88.7%** |

Reproduce locally:

```bash
cargo test token_saving_formats_shrink_payload_monotonically_for_100_memories -- --nocapture
```

## Design rationale & trade-offs

- **Atomic JSON snapshot over embedded SQL**: for tens to thousands of agent memories and tasks, an in-memory `Arc<Snapshot>` behind a `RwLock` with atomic `BufWriter` + `fsync` + `rename` gives zero-dependency, human-inspectable persistence without schema migrations or WAL compaction. The trade-off is `O(N)` write amplification per mutation, which is intentional for small-to-medium multi-agent coordination workloads.
- **Process lock via stdlib**: `std::fs::File::try_lock()` on `.nexus.lock` prevents accidental dual-process writes to the same directory and is automatically released by the OS on crash, avoiding stale lock files.
- **Derived Markdown isolation**: `nexus-state.json` is the single source of truth; `MEMORY_SUMMARY.md` is updated after the durable state commit so a summary I/O failure cannot desynchronize memory and disk.

## Failure modes & verified invariants

| Failure mode / threat | Guaranteed behavior | Verifying test |
| --- | --- | --- |
| Dual-process startup on same `--data-dir` | Second `Store::open` fails immediately with `WouldBlock`; succeeds once first exits | `second_store_open_on_same_dir_fails_due_to_exclusive_lock` |
| 16 agents race to `claim` the same task | Exactly 1 winner; 15 receive conflict errors | `concurrent_task_claims_allow_exactly_one_winner` |
| Non-assignee or missing `agent` calls `complete` | Rejected with conflict; only matching assignee can complete | `complete_requires_matching_assignee_and_rejects_missing_agent` |
| Oversized HTTP request (> 1 MiB) | Rejected at HTTP layer with `413 Payload Too Large` | `oversized_mcp_body_returns_413_payload_too_large` |
| Case-variant or blank Bearer token | RFC 9110 case-insensitive scheme accepted; blank/wrong scheme rejected `401` | `bearer_auth_is_case_insensitive_and_rejects_blank_tokens` |
| `MEMORY_SUMMARY.md` write fails after state commit | `nexus-state.json` and in-memory state stay consistent; warning logged | `state_commit_survives_summary_file_write_failure` |
| Corrupted `nexus-state.json` on startup | Startup fails fast instead of silently discarding data | `corrupt_state_file_is_not_silently_discarded` |

## Security notes

- **Authentication**: set `MEMORY_NEXUS_TOKEN` to require a Bearer token on `/mcp`. Tokens are hashed with SHA-256 and compared with `subtle::ConstantTimeEq`, so timing does not leak content or length.
- **Fail-closed bind**: binding to a non-loopback address without `MEMORY_NEXUS_TOKEN` exits with code `2`. Put the server behind TLS termination on untrusted networks.
- **Health checks**: `GET /health` is unauthenticated for liveness probes and returns only status, version, auth flag, and item counts.
- **File permissions**: state, lock, and summary files use mode `0o600`; newly created data directories use `0o700` on Unix.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

## License

[MIT](LICENSE)

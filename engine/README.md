# awaito-engine

A Rust port of the Awaito engine, contract v1 (engine/ENGINE.md). It runs agent turns through adapters and keeps the thread store on disk in the same format as core/threads.py, so the Python app and this crate can share a folder.

It is a library plus the `awaito-engined` daemon. Threads use std (`thread`, `Mutex`, `Condvar`, `Arc`), with no async runtime. Dependencies: serde, serde_json, uuid.

## Layout

- `src/store.rs`: `ThreadStore`. JSON records, JSONL event logs with `seq` and `epoch`, size rotation to `<id>.jsonl.<n>`, torn-tail repair, the `.shutdown` marker and receipts capped at 64.
- `src/engine.rs`: `Engine`. Start, send, stop, interrupt, respond, sync, tick, view and reconcile. The clock is injected through `EngineConfig::clock`.
- `src/adapter.rs`: the `Adapter` trait. Optional methods (steer, interrupt, respond, fork, sessions) are separate traits that an adapter hands out through accessors.
- `src/caps.rs`: the versioned `Capabilities` struct. Unknown keys are refused, and `register` refuses an adapter that declares a capability it does not implement.
- `src/fake.rs`: `FakeAdapter`, a port of core/adapter_fake.py for tests.
- `src/adapter_claude.rs`: `ClaudeAdapter`, the Claude Code adapter (one stream-json `claude -p` process per running thread). See engine/ENGINE.md.
- `src/bin/fake_claude.rs`: a fake `claude` binary for tests. It replays a recorded fixture and checks what the adapter writes, or follows small prompt scripts.
- `src/time.rs`: ISO 8601 formatting and parsing that match the Python helpers.
- `src/daemon.rs` and `src/bin/awaito_engined.rs`: the `awaito-engined` daemon. JSON lines on `$AWAITO_HOME/engine.sock`; methods and wire format in engine/ENGINE.md, "Engine daemon".

## Running the daemon

    cargo build --release                       # target/release/awaito-engined
    target/release/awaito-engined               # home: $AWAITO_HOME, else ~/.awaito
    target/release/awaito-engined --home /tmp/aw --fake --no-claude --tick 0.5   # fake agent only, for tests

Flags: `--home DIR`, `--claude PATH` (else `$AWAITO_CLAUDE`, else `"claude"` in `DIR/config.json`, else PATH), `--no-claude`, `--fake`, `--tick SECS`, `--idle-exit SECS` (default 600, 0 = never), `--parent-pid PID`, `--parent-grace SECS` (default 30). A second daemon on the same home exits at once with status 0. Stop it with SIGTERM or the `shutdown` method.

It also exits on its own once idle for `--idle-exit` seconds: no thread running, waiting, holding an open request or waiting on an auto-resume, no open connection, no request in flight. When the `--parent-pid` process is gone it keeps running agents going and only shortens that idle window to `--parent-grace`. Each exit logs `exit: <reason>` on stderr. Full rules: engine/ENGINE.md, "Engine daemon".

The local server (`awaito/serve.py`) starts it on demand through `awaito/engine_client.py`, which looks for `$AWAITO_ENGINED`, then the release build, then the debug build, passes its own pid as `--parent-pid`, and sends stderr to `$AWAITO_HOME/engine.log`. `GET /engine/health` never starts it.

The Mac app ships a release build, universal (arm64 + x86_64) when both Rust targets are installed, at `Awaito.app/Contents/MacOS/awaito-engined`: `app/shell/build.sh` builds it per target and joins the slices with `lipo`, and the shell sets `$AWAITO_ENGINED` to it when it starts the server. Quitting the app stops only the server; the daemon runs in its own session and exits on its idle rules. Check it with `app/shell/smoke.sh` (see app/shell/README.md).

Talk to it by hand:

    python3 -c 'import socket,json;s=socket.socket(socket.AF_UNIX);s.connect("/tmp/aw/engine.sock");s.sendall(b"{\"id\":1,\"method\":\"health\"}\n");print(s.recv(4096).decode())'

## Tests

    cargo test                     # tests/daemon.rs runs the daemon binary over its socket; tests/lifecycle.rs covers idle exit
    cargo clippy --all-targets -- -D warnings
    AWAITO_LIVE_CLAUDE=1 cargo test --test claude -- --ignored   # real claude with Haiku, costs a few cents

The integration tests ported core/tests/test_engine.py (now retired) one test at a time, under the same names. tests/PARITY.md maps each one. tests/store.rs also reads a store written by Python (tests/fixtures/python-store/). To rebuild that fixture, run this once from the repo root:

    python3 -I engine/tests/fixtures/make_python_store.py

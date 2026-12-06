# Codex 0.172.0 wire fixtures

Recorded 1 Dec 2026 from `codex-cli 0.172.0` in a throwaway folder (paths and machine names replaced).
See docs/SPIKE-M2-CODEX.md.

- `app_ok.jsonl`, `app_approval.jsonl`, `app_interrupt.jsonl`: server lines of `codex app-server`
  for one turn each (deltas, MCP startup and hook lines dropped). `{"fake":"wait_interrupt"}` marks
  where the client sent `turn/interrupt`. A line with both `id` and `method` is a server request
  (an approval); the fake server waits for the client's answer there.
- `app_usage_limit.jsonl`: built from the 0.172.0 JSON schema (`CodexErrorInfo.usageLimitExceeded`,
  `RateLimitReachedType`), not captured live: the spike did not exhaust a real plan.
- `exec*.jsonl`: `codex exec --json` stdout (start, failed resume with a bad model, resume, SIGINT).
- `sessions/`: one trimmed rollout file as Codex writes it under `~/.codex/sessions/YYYY/MM/DD/`.

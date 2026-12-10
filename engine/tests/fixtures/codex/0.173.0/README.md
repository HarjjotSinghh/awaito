# Codex 0.173.0 wire fixtures

Recorded 10 Dec 2026 from `codex-cli 0.173.0` (`codex app-server`) in a throwaway folder, with
`turn/start` `summary: "auto"`. Paths and process ids replaced; deltas, MCP startup, hook,
account and rate-limit lines dropped, as in `../0.172.0`.

- `app_reasoning.jsonl`: one turn with two `reasoning` items whose `summary` holds text (the
  first before a command, the second before the final answer), for `thinking` events. Without
  `summary` on `turn/start` the same model sent `reasoning` items with empty `summary` and
  `content`.

# Antigravity (agy) 1.5.28 ACP fixtures

Recorded 10 Dec 2026 from `agy acp` (agentInfo `Antigravity ACP Server` 1.5.28) in a throwaway
folder. Paths are left out.

- `acp_ok.jsonl`, `acp_approval.jsonl`, `acp_interrupt.jsonl`: the server lines for one
  `session/prompt` each. `available_commands_update` and `config_option_update` lines are dropped.
  `{"fake":"result","result":{...}}` stands for the prompt's JSON-RPC reply (the fake server puts the
  request id back). `{"fake":"wait_cancel"}` marks where the client sent `session/cancel`. A line
  with both `id` and `method` is a server request (`session/request_permission`); the fake server
  waits for the client's answer there.
- `session_new.json`: the `session/new` result (session id, models, modes, `configOptions` for
  `model`, `thought_level` and `mode`).
- The usage-limit reply in the fake server is made up from the ACP error shape, not captured live.

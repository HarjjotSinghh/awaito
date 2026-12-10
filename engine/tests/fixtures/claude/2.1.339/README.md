# Claude Code 2.1.339 stream-json fixtures

Recorded 10 Dec 2026 from `claude -p --output-format stream-json --verbose` (Opus, effort high) in
a throwaway folder, with one prompt that asks it to think, run `echo ok` and answer.

- `thinking_stream.jsonl`: the assistant, user and result lines of that turn, for the fake's
  `wire:` mode. Line 1 is the thinking block from a run without `showThinkingSummaries`: claude
  2.1.339 sends `thinking: ""` with only a signature. Line 3 is the same block from a run with
  `--settings={"showThinkingSummaries":true}`: the thinking text is a summary. Line 2, a
  `redacted_thinking` block, is made up from the API's shape, not captured. Signatures, message
  ids, uuids and session ids are replaced or dropped; paths read `/WORK` and `/HOME`.

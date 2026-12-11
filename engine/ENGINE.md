# Awaito engine: adapter contract and thread store

Contract v1, 14 Nov 2026. It applies the change list in `docs/research/orchestrators/SYNTHESIS.md` section 4. Code: the Rust crate in `engine/` (`awaito-engine`), run as the `awaito-engined` daemon (see "Engine daemon" below). The first Python version (`engine.py`, `adapter_fake.py`, `tests/test_engine.py`) was retired on 14 Nov once the Rust tests covered it; `core/threads.py` stays as the reference writer for the Rust store fixture.

Items marked **reserved (M2)** or **reserved (M4)** have their shape fixed here so adapters and clients can plan for them. The engine refuses them until that milestone.

## Pieces

- **Thread store** (`ThreadStore`): one JSON record per thread in `~/.awaito/threads/<id>.json`, plus an append-only event log `<id>.jsonl`. Records are written atomically under a file lock, so the server and the watcher can share the folder. Each event is one `os.write` on an `O_APPEND` file under the same lock, so lines from two processes never mix. The folder is mode 0700 and the files 0600. `transition(id, expect, ...)` checks the status and writes in one locked step.
- **Adapter**: wraps one agent command line. It runs turns and reports what happens as event dicts. It never writes records.
- **Engine**: owns the records. It turns user actions (start, send, stop, interrupt, respond, take over, sync) into adapter calls, and adapter events into record changes.

## Thread record

| Field | Meaning |
|---|---|
| `id` | `thr-` plus 12 hex characters. Awaito's id, the same for every agent. |
| `agent` | Adapter name: `claude`, `t3`, `codex`, `fake`. Rule 6: set once by the adapter that started the thread. The engine never guesses another. |
| `origin` | `awaito` (started from the panel) or `outside` (found in the agent's own session files). |
| `readOnly` | True for outside sessions until the user taps Take over. |
| `project` | `{path, title}`. A project is a folder; `path` is its real path, so a symlink and its target are one project. |
| `session` | The agent's own id for the thread (Claude Code `session_id`, the T3 thread id for `t3`). For `t3` it is also the join key with the watcher's sweep: a T3 thread whose id is the `session` of an engine `t3` record is listed once, as the engine row. |
| `status` | See "Statuses". |
| `title`, `lastUser`, `lastAgent`, `activity` | Short text for the panel. `activity` is the current tool and feeds the live-action label. |
| `model`, `effort`, `costUsd`, `turns`, `error`, `createdAt`, `updatedAt` | As named. |
| `requests` | Open requests (see "Requests"). The panel's pending count is its length. |
| `requestTimeout` | Seconds an open request waits before it is declined. Default 3600, per thread. |
| `access` | Access ceiling: `read-only`, `supervised` (default), `accept-edits`, `auto`, `full`. |
| `parentThreadId`, `answerPolicy` | The thread that started this one, and who may answer its questions: `human` (default) or `parent`. |
| `limit` | Last usage-limit report: `{scope, resetAt, verified, source, state, info, at}`. `state` is `warning`, `blocked` or `cleared`. |
| `resumeAt`, `autoResume`, `resumeTries` | Usage-limit pause: the verified reset time, the per-thread opt-in, and tries spent on this reset. |
| `receipts` | `{command_id: {action, at}}`, the last 64 commands applied to this thread. |
| `capabilities` | What the running agent reported in its `session` event. It can only narrow the adapter's own capabilities. |
| `agentVersion`, `sessionFile` | From the `session` event. |
| `statusSource`, `owner` | Who reports this thread's status: `engine` for Awaito threads; `files` or `hooks` for outside sessions. `owner` is `{pid}` or `{lease_until}` for an outside session that another process drives. |
| `usage`, `backgroundPending` | From the last `finished`: token counts, and whether the agent left background work running (then kept by `background` events). An `idle` thread with it set shows as Working, not Done. Never true without a live agent process: views read it as false, the ticker and shutdown write that back, and `stop` stops that process. |
| `hidden` | `{why, at}` when the engine hides a record from thread lists without deleting it (the one-time rule 6 cleanup, see "The Claude Code adapter"). The daemon's `threads` leaves it out; `thread` still reads it, and its file and event log stay. Absent means shown. |

Records written before contract v1 lack the new fields. Code reads them with defaults (`threads.DEFAULTS`).

Fields derived on read and never stored (`Engine.view(id)`): `lastEventAt`, `lastProgressAt`, `quietFor` (seconds since the last progress event), `stalled` (null, `quiet` after 90 s, `stalled` after 300 s; only while `starting` or `running`, never while `waiting` on a person). The timestamps live in engine memory; after a restart they start from `updatedAt`. `partial` (absent when no block is in progress): `{kind: "text" | "thinking", text}`, the accumulated text of the main agent's block being written, so a client can reveal the reply as it streams. It lives only in engine memory, never in the event log, the transcript or the record file. The engine clears it in the same state change that appends the block's final `text` or `thinking` event (or a `tool`), and drops it on `finished` or `error`. Partial updates send the usual thread change notification, at most one per 100 ms per thread (`PARTIAL_EVERY`, trailing edge flushed); the final event and the clear are never held back.

## Statuses

| Status | Meaning | May become |
|---|---|---|
| starting | First turn sent, no `session` event yet | running, waiting, idle, stopped, paused, interrupted, error |
| running | A turn is in flight | the same as starting |
| waiting | A turn is blocked on an open request | the same as starting |
| paused | The turn ended on a usage limit | running, paused, idle, error |
| idle | The last turn finished | running, idle, error |
| stopped | The user stopped the turn (stop or interrupt) | running, stopped, error |
| interrupted | Awaito restarted while the turn ran | running, interrupted, error |
| error | The turn failed | running, error |

`threads.BUSY` is starting, running and waiting. `reconcile()` (run by `Engine(...)`) turns a busy record whose adapter has no live turn into `interrupted`. It never replays the send, because its effects may already exist. The note is "Awaito restarted" after a clean quit and "Awaito stopped unexpectedly" when no `.shutdown` marker was left. `Engine.shutdown()` writes the marker and the next engine start removes it.

`threads.to_snap(record)` gives the watcher's snapshot shape, so the card code can show these threads next to T3 ones. Busy statuses map to `running`, the rest to `completed`; `engineStatus` carries the real one.

## Adapter contract

```python
class Adapter:
    name = "claude"
    capabilities = {...}                                    # see "Capabilities"
    def available(self) -> dict: ...                        # {"ok", "version", "reason"}; cheap, no model call
    def start(self, spec: RunSpec, emit) -> None: ...       # first turn; returns at once
    def send(self, spec: RunSpec, emit) -> None: ...        # next turn on spec.session (or queued mid-turn)
    def steer(self, spec: RunSpec, emit) -> None: ...       # send mode "steer": fold text into the running turn
    def stop(self, thread_id, session) -> bool: ...         # the hard stop; False when nothing was running
    def interrupt(self, thread_id, level) -> bool: ...      # "soft" ends the turn, keeps the process warm
    def is_running(self, thread_id) -> bool: ...            # a live turn or process for the thread
    def respond(self, thread_id, request_id, decision) -> bool: ...  # answer a live request
    def fork(self, thread_id, session, at=None) -> str: ... # new session branched from session; at: ForkPoint or None (tip)
    def rehome(self, thread_id, session, frm, to) -> dict: ... # project folder changed; {session_file?, lost}; default {}
    def usage(self) -> dict: ...                            # account usage windows; may be {}
    def health(self) -> dict: ...                           # {"ok": bool, ...} about its own processes
    def sessions(self, project_path=None) -> list[dict]: ...  # sessions started anywhere
    def shutdown(self) -> None: ...                          # end every process it started
```

`RunSpec`: `thread_id`, `project_path`, `prompt`, `session`, `model`, `effort`, `options` (only keys the adapter allow-lists), `access`, `parent_thread_id`.

### Capabilities

A dict with `version: 1`. The engine branches on capabilities only, never on the adapter's name. `engine.DEFAULT_CAPS` fills what an adapter leaves out.

| Key | Values | Meaning |
|---|---|---|
| `send_modes` | subset of `queue`, `steer`, `restart` | What a message sent mid-turn may do. Empty: the engine answers `busy`. `queue` is its own turn with its own `finished`. `steer` joins the running turn. `restart` is reserved (M4). |
| `default_send_mode` | one of `send_modes` | Used when a busy thread gets a message with no mode. Defaults to the first declared mode. |
| `interrupt` | subset of `soft`, `hard` | Soft ends the turn and keeps the session warm. Hard ends the process. |
| `fork` | `none`, `tip`, `checkpoint`, `transcript` | A new session branched from an existing one: `tip` from its last turn, `checkpoint` from a chosen point, `transcript` a fresh session that gets the conversation as text on its first turn. Claude Code, Codex and the fake have `checkpoint`; Antigravity and T3 have `transcript`. Only `tip` and `checkpoint` need the adapter's `fork` method. See "Fork" below. |
| `resume` | `none`, `warm`, `cold` | Continue a session in a live process, or in a new process from stored session files. |
| `approvals`, `questions` | `protocol`, `hook`, `none` | How the agent's permission prompts and questions reach Awaito. |
| `usage_events` | `structured`, `text`, `none` | How usage limits are reported. |
| `status_authority` | `protocol`, `hooks`, `screen`, `process` | What the adapter trusts for status. |
| `deterministic_turn_end` | bool | Every turn ends with one `finished` or `error` the agent itself sends. |
| `sessions` | bool | Can list outside sessions. |
| `preset_session` | bool | Accepts a session id chosen up front (Claude Code `--session-id`). The engine stores it before the agent starts, so `sync()` never takes Awaito's own session for an outside one. |
| `thinking` | bool | The adapter sends the agent's thinking as `thinking` events. Claude Code, Codex and Antigravity declare it. |
| `partial` | bool | The adapter streams the block being written as `partial` events (`View.partial`). Claude Code, Codex and Antigravity declare it. |
| `models`, `efforts` | lists | Values the picker may offer. |
| `options` | list | Adapter option keys allowed in `RunSpec.options`. Any other key is refused. |
| `access` | non-empty subset of the access levels | Ceilings the adapter can enforce. |

`register()` checks the dict with `check_caps()`. It refuses an unknown key or value, the old `send_while_running` key, and a declared capability whose method the adapter lacks: `steer` for send mode steer, `interrupt` for any interrupt level, `fork` for `tip` and `checkpoint`, `respond` for approvals or questions, and `sessions`.

The `session` event may carry `capabilities` the running agent reported (Claude `system/init`, Codex `initialize`, ACP `agentCapabilities`). `refine_caps()` lets them only narrow: lists intersect, flags only turn off, and a choice only drops to `none` (`status_authority` may name any valid source). The result is stored on the record and used for that thread (`Engine.caps_for(record)`).

### Rules

1. `start`, `send` and `steer` register their work (process, pipe) before they return, so `is_running`, `stop` and `interrupt` see it at once. The turn runs in the background and calls `emit(event)` from any thread.
2. Every turn ends with one `finished` or `error` event. After `stop` or `interrupt`, the adapter still sends `finished` (`stopped: True`) once the turn has ended. If it has not arrived within the grace window (`Engine(stop_grace=10)`), the engine closes the turn itself: it logs `cancelled`, sets `stopped` and counts the turn. A late `finished` is then logged and changes nothing.
3. If `start` or `send` raises, the engine marks the thread `error` and the call fails with code `adapter`.
4. `costUsd` on `finished` is that turn's cost only. Claude Code's `result.total_cost_usd` is a running total for the process (spike test 6), so its adapter subtracts the last total.
5. `options` passes through the adapter's allow-list. Engine options are taken out first: `access` and `parent_thread_id` (set at start only). `delegation`, `worktree` and `handoff` are reserved (M2) and refused.
6. The engine records the adapter that started a thread and never guesses. A thread whose adapter is not registered fails with `unknown_agent`. An agent session another tool runs belongs to that tool: a Claude Code session that T3 Code runs is driven through T3, never through `claude` directly (no two writers), so the Claude adapter never lists it as an outside session.

## Events

| kind | Fields | Record change |
|---|---|---|
| `session` | `session`, `model`?, `provider`?, `provider_version`?, `session_file`?, `capabilities`? | Sets `session`, `model`, `agentVersion`, `sessionFile`, refined `capabilities`. `starting` becomes `running`. |
| `text` | `text` | `lastAgent` |
| `tool` | `name`, `summary`? | `activity` |
| `thinking` | `text`, `parent`? | None. One completed thinking block, trimmed, in stream order between the tool events around it; `parent` is the subagent it came from, as on `tool`. Empty, redacted and signature-only blocks are never sent. Claude Code: a `thinking` content block (the adapter passes `--settings={"showThinkingSummaries":true}`, since claude 2.1 otherwise sends the block with empty text; `ClaudeConfig.thinking_summaries` turns it off). Codex: a completed `reasoning` item, its `summary` parts joined with blank lines, else its `content` (the adapter sends `summary: "auto"` on `turn/start`, `CodexConfig.reasoning_summary`). Antigravity: consecutive `agent_thought_chunk` text, closed by any update with content or by the turn's end. Counts as progress (the model at work), like `step`. |
| `partial` | `block` (`text` or `thinking`), `text` (accumulated so far), `parent`? | Never logged. Sets the in-memory `View.partial`; one with a `parent` (subagent) is ignored. Claude Code: `stream_event` `content_block_start` / `content_block_delta` (`text_delta`, `thinking_delta`) / `content_block_stop` (the adapter passes `--include-partial-messages`). Codex: `item/agentMessage/delta`, `item/reasoning/summaryTextDelta` (parts joined with blank lines, like the final event) and `item/reasoning/textDelta`, for this thread's `threadId` only. Antigravity: each `agent_message_chunk` and `agent_thought_chunk`. Whitespace-only text is not sent. |
| `activity` | `text` | `activity`: a now line that is not a tool (the T3 adapter's "Waiting on a background task"). An empty `text` clears it. Not progress. |
| `limit` | `scope`, `reset_at`, `verified`, `source` (`structured` or `text`), `state` (`warning` or `blocked`), `info`? (raw) | `limit`. `verified` holds only with a parseable `reset_at`. `info.status == "rejected"` alone also means blocked. A new `reset_at` resets `resumeTries`. |
| `request` | `id`, `type` (`permission`, `question`, `auth`), `response_capability` (`live`, `message`, `not_resumable`; default live), `payload`?, `summary`?, `options`? `[{id, label}]`, `expires_at`? | Adds an open request; `starting`/`running` becomes `waiting`, and so does `idle` for a live request (background work asking after its turn ended). Refused (logged `request_rejected`) when the capability is not declared. |
| `request_closed` | `id`, `state`? | The agent no longer waits (answered elsewhere, timed out). Removes it; back to `running` when none is left. |
| `finished` | `ok`, `stopped`?, `stop_reason`?, `costUsd`?, `text`?, `error`?, `usage`?, `background_pending`?, `open_requests`? `[id]`, `result_line`? | Ends the turn: `idle`, `stopped`, `paused` or `error`. Adds cost, `turns` + 1, clears `activity`, settles live requests except those in `open_requests` (the agent still waits on them for background work; an `idle` end with one open becomes `waiting`, and the thread goes `idle` when the last closes). A `finished` with no turn in flight only updates `backgroundPending`. |
| `error` | `message` | `status` becomes `error`; sets `error`. |
| `background` | `background_pending` | Background work began or ended with no turn in flight (a background subagent, an ask after the turn, the agent's own turn after a task reports back). Sets `backgroundPending`; `false` also clears `activity` on an idle thread. The Claude adapter sends `false` when its process exits. |

`stop_reason`: `end_turn`, `stopped`, `interrupted`, `limit`, `max_turns`, `error`, `cancelled`. `stopped`, `interrupted` and `cancelled` give status `stopped`. `limit`, or a `blocked` limit seen during the turn, gives `paused` with `resumeAt` (the reset time when verified, else null). `result_line` is the agent's raw last line, kept in the log for debugging.

Other kinds go to the event log and change nothing. The engine also logs `user` (each message sent, with `mode` when mid-turn), `request_answered`, `request_expired`, `request_stale`, `cancelled`, `take_over`, `stop_stale`, `reconcile`, `auto_resume`.

Turn counting: the engine counts pending turns per thread. A `finished` or `error` with no pending turn (a duplicate, or one that arrives late) is logged and changes nothing. The status only leaves busy when the last pending turn ends, and `Engine.wait(id)` returns at that point, after the record is written.

## Requests (approvals and questions)

- An open request on the record: `{id, type, response_capability, state, summary, payload, options, createdAt, expiresAt}`.
- `Engine.respond(id, request_id, decision, source="human", command_id=None)`. The decision is one of:
  - `{"decision": "accept" | "accept_for_session" | "decline" | "cancel"}`.
  - `{"decision": "option", "option": id}`.
  - `{"decision": "answer", "text": str}`.
  - A question request can hold several questions (`payload.questions`). Its `options` and `summary` are the first question's (`summary` adds `(+N more)`). `option` answers the first question only. To answer each one, send `answer` with `text` set to a JSON object keyed by question text: `{"<question>": "<label>" | ["<label>", ...]}`. A list is a multi-select pick. Plain text answers every question.
- Valid decisions per type:
  - permission: accept, accept_for_session, decline, cancel.
  - auth: accept, decline, cancel.
  - question: option, answer, decline, cancel.
- Approvals (permission, auth) resolve only from a human device (`source="human"`). A question takes a parent's answer only when the thread's `answerPolicy` is `parent`. Anything else fails with `forbidden`.
- `live`: the engine calls `adapter.respond`. If the agent no longer waits, the request closes as stale and the call fails with `stale`.
- `message`: a question asked in plain text that outlives its turn. The answer goes to the agent as the next user message. Any user message to the thread answers it.
- `not_resumable`: shown only. It is answered where the agent runs.
- Expiry: `expiresAt` is the agent's `expires_at` or now plus `requestTimeout`, whichever is sooner. `Engine.tick()` sends `decline` (permission, auth) or `cancel` (question) when it passes. Expiry never grants. `respond` runs the expiry check first, so a late answer gets `stale`.
- A turn's end settles its live requests (logged `request_stale`), and so do stop and restart. `message` requests stay open.

## Usage limits and auto-resume

- A blocked limit pauses the thread when its turn ends. The phone card offers "resume at reset" or, from M2, "continue with another agent" on the same thread.
- A new message to a `paused` thread clears `resumeAt` and marks the old limit `cleared`.
- Auto-resume is opt-in per thread: `start(auto_resume=True)` or `Engine.set_auto_resume(id, on)`. The per-project switch comes with the panel settings.
- `Engine.tick()` sends "Continue." only when all of these hold. The guards follow T3 `UsageLimitRecoveryWorker`.
  - The thread is `paused` and not read-only.
  - The reset is verified and is at least 30 s in the past.
  - The reset was at most 24 h after the limit was seen.
  - No try was spent on this reset yet.
  - No request is open.
- `Engine.run_ticker(5)` calls `tick()` on a daemon thread. `shutdown()` ends it.

## Repeat-proof commands

`start`, `send`, `stop`, `interrupt`, `respond` and `take_over` take `command_id`. A command id the thread has already seen returns the thread as it is and does nothing. For `send`, the check and the receipt are part of the same locked write as the status change. A repeated `start` finds the thread that holds the receipt. Receipts are capped at 64 per thread, oldest dropped first.

## Event log

- Every event gets `seq` (1, 2, 3 ... per thread, across processes) and `epoch` (one random id per engine process).
- `Engine.events(id, after_seq=None, limit=None)` returns events after a cursor. A client whose cursor came from another epoch should reload the record too. Events written before seq existed have none, so `after_seq` leaves them out.
- The reader is torn-write tolerant: a line cut by a crash is skipped. The next append starts a fresh line, so the cut line never swallows a good event.
- A log past 8 MB is renamed `<id>.jsonl.<n>` and a new live file starts. Old files are never pruned.

## Outside sessions

- `sessions()` items:
  - Required: `session`, `project_path`.
  - Text and times: `title`, `createdAt`, `updatedAt`, `lastUser`, `lastAgent`, `model`.
  - Status: `running` (true, false or null when unknown), `status_source` (`files` or `hooks`), `owner` (`{pid}` or `{lease_until}`).
  - Waiting on a person in the agent's own UI: `waiting` `{id, type (question or permission), summary, payload?}`, absent otherwise. `id` changes with each new wait.
- `Engine.sync()` adds new sessions as outside threads and copies newer words into known ones. A session Awaito started keeps its origin.
- `sessions_live(also)` (optional) lists only the sessions a person has open now, read from the agent's process files, plus the `(session, project_path)` pairs in `also`. It returns nothing when the agent cannot tell which sessions run. The Claude adapter lists a session when its process is alive, its `kind` is `interactive` or missing, and its entrypoint is not `t3-code`. A session file is read again only when its size or change time moved.
- `Engine.sync_live()` runs the same upsert as `sync()` over `sessions_live`. `also` holds the watched records that are busy or carry a request, so a terminal that closed is read once more and its record turns `idle` with no request. It is cheap enough to call every few seconds; `sync()` walks every project folder and is not.
- Only an outside session nobody has taken over takes its status, title, owner and status source from the agent's files. A session that stops writing turns `idle` on the next sync, even with no newer words.
- A watched session with `waiting` set is `waiting` and carries exactly one request built from it: `response_capability: not_resumable`, no expiry. It is answered where the agent runs, so `respond` refuses it. The request goes when `waiting` goes, and the thread is then `running` or `idle` as `running` says. A watched record never carries any other request. (Rust engine only; the Python reference store does not read `waiting`.)
- Once Awaito runs a thread (started here or taken over), the engine owns its status. `take_over` drops the request copied from the other UI.
- `take_over` refuses (`busy`) while `owner` names a live process or an unexpired lease, because two writers would corrupt the session. `force=True` overrides.

## Engine errors

`EngineError.code` is one of:

- `unknown_agent`, `unavailable`, `not_found`, `bad_request`, `adapter`.
- `read_only`: an outside session not taken over.
- `busy`: a turn is running and no declared send mode fits, another send won the race, or an outside session has a live owner.
- `stale`: the request is no longer open.
- `forbidden`: this source may not answer this request.

`stop` on an outside session that was not taken over does nothing.

## Fork

`Engine.fork(thread, at?, command_id?)` makes a new thread that carries the conversation up to and including the turn that holds agent `text` event `at` (no `at`: the whole thread).
- Refused (`bad_request`) when the agent's `fork` is `none`, when `at` is not the seq of a `text` event in the thread, when a native fork's thread has no session yet, and when `at` is in an earlier turn but the agent has only `tip`. A record whose stored capabilities say `none` uses the agent's current `fork` value. A thread with a turn running is `busy`; an outside thread is `read_only`.
- The engine finds the turn cut in its own log (a turn starts at each `user` event that is not a steer) and hands the adapter a `ForkPoint {seq, kept, dropped, next_prompt}`: turns kept, turns dropped, and the prompt of the first dropped turn. An `at` in the last turn is a tip fork (`at: None` to the adapter). Adapters find the cut in their own history by that prompt (`fork_cut`), falling back to the turn count when the counts agree.
- The new thread: same agent, project, model, effort, access, answer policy and request timeout; title `Fork of <title>`; status `idle`; `forkedFrom: {threadId, at, mode}`; `turns` = turns kept; the session the adapter returned. `mode` is `native` (the agent branched its own session) or `transcript`. Its log is a copy of the source events through the end of that turn (`moved` events left out, `seq` and `epoch` new), then one `forked` event `{from, at, agent, mode}`. The source is not changed.
- Transcript fork (`fork: transcript`): no adapter call and no session. The fork's first `send` starts a fresh session (`start`, not `send`) whose prompt is a context preamble and then the message; the log keeps only the message. The preamble (`fork_preamble`) is the fork's copied conversation as plain text: `User:` and `Agent:` lines, one `[tool name: summary]` line per tool call, subagent events left out, newest turns kept within `FORK_CONTEXT_CHARS` (60,000), with a note saying how many older turns were cut. Once the `session` event sets the session, later sends are plain resumes, so the preamble goes out once. `forkedFrom.options` holds start options to reuse on that first turn (a T3 `provider`).
- T3 Code: the adapter reads `thread show <id> --json`. A thread whose `providerInstanceId` starts with `claude` or `codex` forks that agent's own session: the engine asks that adapter's `find_session` for the session whose first prompt is the thread's first prompt, in the project folder or the thread's `worktreePath` (Claude: `<config>/projects/<slug>/*.jsonl`; Codex: rollout titles), then forks it as above. The new thread belongs to that adapter and runs in Awaito; `forkedFrom.threadId` is still the T3 thread. When the agent is missing, cannot fork at that point, or no session matches (for example a T3 Claude under another `CLAUDE_CONFIG_DIR`), it falls back to a transcript fork on T3 with the same provider.
- Claude Code: returns a new session id at once; the fork's first turn runs `--resume <parent> [--resume-session-at <uuid>] --fork-session --session-id <new>`, where the uuid is the last main-chain assistant line before the first dropped prompt in the parent's session file. Until that turn runs the fork lives only in the adapter's memory, so a daemon restart before it loses the branch point.
- Codex: an `at` fork first reads the parent's turns with `thread/read {includeTurns: true}` from a short-lived `codex app-server`. The session is then the placeholder `fork:<parent>` or `fork:<parent>@<last kept turn id>`, kept in the record. The fork's first turn opens its child with `thread/fork {threadId, lastTurnId?}` instead of `thread/resume`, and the `session` event replaces the placeholder with codex's new thread id.
- Daemon method `fork {threadId, at?, commandId?}` answers `{threadId}`.

## Change a thread's project folder

`Engine.set_project(thread, path, title?, command_id?)` points a thread at another project folder. The engine never reads, copies or deletes files in either folder; whatever the caller wants in the new folder it puts there first.
- `path` must be absolute and an existing folder (`bad_request` otherwise); `title` defaults to the folder name. The folder the thread already has is a no-op success that changes nothing (a new `title` alone just renames the project). A repeated `command_id` returns the thread as it is.
- Only between turns: a thread whose status is busy, or whose `backgroundPending` is set, is refused with `busy`, and nothing changes. The check and the write happen under the same lock `send` uses, so two callers, or a move and a send, never interleave. An outside thread is `read_only`.
- An idle agent process for the thread is stopped (`stop`), so the next turn starts a new process in the new folder and resumes the session there. Then the adapter's `rehome(thread, session, from, to)` makes the session findable from the new folder. The default does nothing.
- The record gets the new `project` and `rehomed: {from, to, at, mode}`. `mode` is `native` when the session follows. It is `transcript` when the adapter reports the session lost: `session` is cleared (`rehomed.session` keeps the old id) and the next `send` starts a new session with the conversation as text, exactly like a transcript fork's first turn (`fork_preamble`). A thread whose session was lost by an earlier move stays `transcript` until a turn opens the new session. The log gets one `project_set` event `{from, to, mode}`.
- Claude Code files sessions under `<config>/projects/<slug of cwd>/<session>.jsonl`. `claude --resume` finds the file in any project folder and appends to it there, but the record's `sessionFile` would then name a file in the new folder's slug that does not exist. `rehome` copies the file (never moves it; the old one stays as the history before the move) into the new folder's slug, written to a temp file and renamed, replacing an older copy left by an earlier move, and returns it as the new `sessionFile`. A failed copy keeps the old `sessionFile` (Claude still resumes from it). A session file that is gone everywhere is `lost`. A fork that has not run yet has no file of its own and needs nothing.
- Codex: `thread/resume` already carries `cwd` (the new folder), so `rehome` is the default. Antigravity, T3 Code and the fake use the default too.
- Daemon method `set_project {id, path, title?, commandId?}` answers with the thread's view.

## Reserved for M2 (shapes fixed, not built)

- **Same-thread moves**: `segments: [{provider, session_id, from_seq, to_seq}]` and a per-provider `watermark` (last seq the provider has seen). The handoff is built from Awaito's own log with no model call: first prompt, last turns up to a budget, tool summary, diff stat, open requests. Option `handoff: {from_provider, watermark, excerpt}`.
- **Delegation**: option `delegation: {command_id, wake_parent, answer_policy}`, plus a per-thread wake-parent mailbox.
  - Mailbox delivery states: pending, claimed, acknowledged, delivered, disposed.
  - Mailbox depth cap. A child is never wider than its parent's `access` (already enforced).
- **Worktrees**: option `worktree: {base_sha, branch, setup}`. Review diffs are taken against `base_sha`.
- Full **steer** for Codex `turn/steer` with `expectedTurnId`.
- **Restart** send mode: reserved (M4) for terminal agents with no queue.

## Conformance

Every adapter passes one scenario list. `engine/tests/conformance.rs` runs it on the fake, the Claude adapter (`mod claude`) and the T3 Code adapter (`mod t3`, see that section for the scenarios that do not apply), and `engine/tests/claude.rs` adds the Claude fixtures. Each new adapter subclasses it with its own `make()` and `SCRIPTS`. The scenarios:

- start and text turn, then resume.
- tool turn.
- interrupt.
- permission round trip, and question.
- limit (pause).
- crash exit.
- exactly one end per turn.
- mid-turn send per declared mode (contract tests).

Fixtures: real agent wire traffic is recorded per CLI version into `core/tests/fixtures/<adapter>/<cli version>/<scenario>.jsonl`, one wire line per row, redacted (no paths under the home folder, no tokens, no prompt text from real work). A fake agent executable replays a fixture on stdin and stdout, so adapter tests run with no model call. The Claude Code adapter adds the first fixtures in M1 step 3.

## The Claude Code adapter (M1 step 3, `engine/src/adapter_claude.rs`)

Built from `docs/SPIKE-M1.md` and the fixtures in `engine/tests/fixtures/claude/2.1.323/`.

- `start`: spawn one long-lived `claude -p --input-format stream-json --output-format stream-json --verbose --permission-prompt-tool stdio --permission-mode <mode> --session-id <spec.session>` per running thread (`preset_session: true`), plus `--model` and `--effort` from the run spec. The `CLAUDECODE` variable is removed from the child's environment. The adapter writes the `initialize` control request first and the prompt after its reply. `--strict-mcp-config` is never passed. The account email in the `initialize` reply is never stored.
- Events:
  - `system/init` to `session`, with the version.
  - Assistant text to `text`, and `tool_use` to `tool`.
  - `rate_limit_event` to `limit` with `reset_at` (status `rejected` means blocked; allowed and paid overage are ignored).
  - `result` to `finished` with `stop_reason`, `usage`, `result_line` and `costUsd`. `total_cost_usd` is a running total for the process, so the adapter reports the difference per turn. An `error_during_execution` result after our interrupt is `stopped` with `stop_reason: interrupted`, not an error.
  - `stream_event` lines (from `--include-partial-messages`) of the main agent to `partial`; a subagent's are skipped.
  - `system/hook_*`, thinking tokens and `task_*` lines are skipped.
- `send`: write a user line to the live idle process, or spawn with `--resume <session>` when it has exited (`resume: cold`). An idle process closes its stdin after 15 minutes with no turn (configurable).
- Model and effort switch (30 Nov 2026, in place since the same day): when a send or steer asks for another model or effort than the live child runs, the adapter switches it in place, like `/model` and `/effort` in the interactive CLI: the control requests `{"subtype": "set_model", "model": M}` and `{"subtype": "apply_flag_settings", "settings": {"effortLevel": E}}` (what the SDK's `setModel()` and `applyFlagSettings()` send; checked against claude 2.1.332), each only for the value that changed, written before the user line. Claude answers each with a `control_response` for its request id, `set_model` with the full model id (`{"model": "claude-sonnet-5-5"}`), and the answers can come out of order. The adapter keeps its own request ids (`awaito_model_<n>`, `awaito_effort_<n>`) in a table apart from the open asks, so an answer is never taken for a `can_use_tool` reply, and waits up to `control_timeout` (5 s) for both. The change applies from claude's next model call, so a steer mid-turn carries it at once. Fallback when claude refuses (an error `control_response`), never answers (a CLI that predates the requests) or exits: an idle child with no background work is closed (stdin, then the grace window) and `--resume <session>` spawns with the new `--model` and `--effort`; a child mid-turn or with background work still running (a task, an open ask, a turn of its own) is left alone, its `system/init` stops naming the model, and the next send starts the new child. With no live child the next spawn passes the flags. Each switch writes one engine log line naming the path: `live`, `restart`, `next child` or `new child` (the child exited during the switch). The engine validates efforts against the agent caps before any of this; claude 2.1.332 itself answers success to an unknown `effortLevel`.
- Mid-turn sends: Claude Code folds a user line written during a turn into that turn (one `result` covers both, fixture `two_turns_steer`), so the adapter declares `send_modes: ["steer"]`, not `["queue"]`. A mid-turn send in any other mode gets the engine's `busy` error.
- `interrupt` soft: the `control_request` `{"subtype": "interrupt"}`, sent once per turn; the process stays alive. Hard: `stop`.
- `stop`: send an interrupt if a turn is running (so it ends fast), close stdin, wait the grace window, then kill the process group. On Windows the child runs in a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, and the kill is `TerminateJobObject` (checked with `cargo check --target x86_64-pc-windows-gnu`, not run on Windows).
- `respond`: answer the `can_use_tool` control request over `--permission-prompt-tool stdio` (`approvals: protocol`, `questions: protocol`). Accept is `allow` with the original input. Accept for session also returns the request's permission suggestions as `updatedPermissions`, with every `destination` set to `session` (claude suggests `localSettings` for Bash, which would save the rule in the project). A `setMode` wider than the thread's access becomes an allow rule for that one tool, and a request with no suggestion gets the same rule (for Bash, that one command). Decline, cancel and expiry are `deny` with a message, and the turn goes on. `AskUserQuestion` becomes a `question` request, answered with `updatedInput.answers` keyed by each question text; multi-select picks are joined with ", ".
- `fork` (`fork: checkpoint`): returns a new session id at once. The fork's first turn (`start` or `send` with that id as `spec.session`) runs `--resume <parent> [--resume-session-at <uuid>] --fork-session --session-id <new>` (see "Fork"). Until that turn runs, the fork exists only in the adapter's memory. A fork while the parent's turn runs is refused. A `control_cancel_request` closes the request as `cancelled`, and a late answer to it is refused, never written.
- Access switch (10 Dec 2026): a send that moves the thread to another access ceiling (the app's permission chip on a reply) switches the live child with the control request `{"subtype": "set_permission_mode", "mode": M}` before the user line, with the same answer wait and fallbacks as the model switch above (a refused or unanswered request on an idle child resumes in a new child with the new `--permission-mode`). Codex takes the new ceiling as `sandboxPolicy` (`readOnly`, `workspaceWrite`, `dangerFullAccess`) and `approvalPolicy` on that `turn/start`, which hold for later turns too.
- `access` maps to `--permission-mode`: read-only to `plan`, supervised to `default`, accept-edits and auto to `acceptEdits`, full to `bypassPermissions`. Declared access is read-only, supervised, accept-edits and full (auto is not offered: it needs an allowed-tools list). The `permission_mode` option may only narrow the mode the access ceiling gives.
- Ask tool (M1 step 5, `AskTool`): every thread gets the awaito MCP server under the name `awaito-engine` (so it never clashes with a user-level `awaito` entry; Claude keeps the dash: `mcp__awaito-engine__awaito_ask`) through `--mcp-config=<json>` (not strict), with `AWAITO_HOME` and `AWAITO_THREAD_ID` in its `env` block, `--allowedTools=mcp__awaito-engine` and an appended system prompt: call `awaito_ask`, then end the turn. `core/mcp_server.py` forces such an item's `threadRef` to that thread and marks it `via: "engine"`. The daemon finds the server with `--mcp-server`, `$AWAITO_MCP_SERVER`, or `core/mcp_server.py` above its own binary; `--no-ask` leaves it out.
- Items to requests (`src/items.rs`): `tick()` turns each open `via: "engine"` item in `$AWAITO_HOME/items` whose `threadRef` is a thread in the store into a `question` request (`response_capability: message`, id = item id, `payload.source: awaito_ask`). An ask may carry `kit` rows (`core/kit.py`): up to 8 `{label, value, kind: link|code|amount|text}` the user needs in hand to act, cleaned of secrets, copied to `payload.kit`; with `each: true` (more than one row) every row takes its own answer and the reply is "label: answer" lines, "not given" for an empty row. The T3 reader and the turn report fill the same rows. An ask may also carry `files`: up to 8 absolute paths of images, videos, PDFs, audio or HTML pages that exist, copied to `payload.files`; the panel shows them as a preview strip and serves them through `GET /media` with a per-file key. The answer goes to the agent as its next user message (a steer while the turn runs) and marks the item `answered`, as `mcp_server.answer` does. Decline or cancel marks it `cancelled`, expiry `expired`; if the thread is then `idle` with no other message request, the agent gets one short user message so it does not wait on the question (`No answer to your question "<summary>": the user declined it.` or `...: it expired.`). The engine remembers every item it closed and never asks it again, even when the close could not be written (the thread gets an `item_settle_failed` event). An open engine item whose thread the store does not know is read again only when its file changes and is marked `cancelled` once it is `REQUEST_TIMEOUT` old. `core/watcher.py` skips these items, so the old T3 board never shows them twice, and `mcp_server.answer` (CLI and inbox page) refuses them and any item that is no longer open.
- Item writes: the engine closes an item read-modify-rename (temp file, then rename), with no lock shared with the Python writers. A Python write that lands between the engine's read and rename is lost; the window is small and accepted. While the daemon is down, an open engine item waits: the panel starts the engine on its next call, and the first tick picks the item up.
- `sessions`: read `$CLAUDE_CONFIG_DIR/projects/*/*.jsonl` (`ai-title`, `summary`, `last-prompt`, last messages, sidechains skipped); `status_source: files`. Whether a session runs comes from `$CLAUDE_CONFIG_DIR/sessions/<pid>.json`, which each running Claude Code process keeps (seen in 2.1.326): `status` `busy` or `waiting` is running, `idle` is not, and a session with no file, or a file whose `pid` is gone, is not running. `owner` is `{pid}` while the process lives. `status: waiting` sets `waiting`: `waitingFor: "permission prompt"` is a `permission` request whose summary names the tool call that has no result yet in the session file; anything else (`"input needed"`, the question dialog) is a `question` request. The question's text is not on disk while the dialog is open, so the summary only says where to answer. The request id is `claude-wait-<statusUpdatedAt>`. Only `<pid>.json` is opened; the `.key` files beside it are never read. On Windows every pid counts as alive, so a file left by a crash keeps its session running until the file is removed. A session whose user or assistant lines carry `"entrypoint": "t3-code"` is skipped: T3 Code runs it (rule 6). Outside threads recorded before this rule are not removed by `sync()`.
- Rule 6 cleanup (`Engine::hide_run_elsewhere`, once per home): outside rows synced before the `t3-code` check are hidden, never deleted. For each read-only outside record with a session, the adapter's `run_elsewhere(session, project_path)` finds its jsonl and reports `t3-code` when a non-sidechain user or assistant line carries that entrypoint. The record gets `hidden: {why: "t3-code", at}` with `updatedAt` unchanged. A record already taken over is left alone. The daemon runs it in the background at start and then writes `threads/.rule6-hidden-v1`; with that marker it never runs again. Running it twice hides nothing new. A record skipped on an error (no adapter of its name, a failed write) is counted and logged in engine.log, and then no marker is written, so the next start tries again.
- Unhide by hand (no command for it): quit Awaito so the daemon stops, then set the record's `hidden` to null and start Awaito again:
  `python3 -I -c 'import sys; sys.path.insert(0, "core"); import threads; threads.ThreadStore().update("thr-…", hidden=None)'` from the repo root (the default store is `$AWAITO_HOME/threads`). The marker stays, so the cleanup does not hide it again.
- Conformance: the same 7 scenarios run against this adapter with a fake claude binary. A crash may surface either as a failed `start` or as a later `error`; both end in status `error`.

## The T3 Code adapter (M1 step 4, `engine/src/adapter_t3.rs`)

T3 Code stays a first-class ADE: Awaito drives it, never depends on it and never leaves it out. The adapter is named `t3` and talks to T3 only through the `t3` command line, always with `--json` (never T3's files). Version checked: t3 v0.1.10-nightly.

- Verbs: the CLI has `thread list`, `thread start`, `thread send` and `thread show`. It has no stop, interrupt or answer verb.
- `start`: `t3 thread start <project folder> - --json`, prompt on stdin, plus `--provider P --model M` only when both are given and `--title T` from the `title` option (`options: ["provider", "title"]`; the provider is the T3 provider instance id, the title is cut to 120 characters). The T3 thread id it prints becomes the record's `session`, so every later send goes back to T3 (rule 6). `t3 thread start` takes a project id or a path inside the project.
- `send`: `t3 thread send <session> - --json`. A busy T3 thread queues the message as its next turn, so `send_modes: ["queue"]`. A send that arrives before `start` has printed the T3 id waits in the adapter until it has.
- Status (`status_authority: protocol`, `deterministic_turn_end: false`): one poller per running thread reads `t3 thread show <id> --messages 2 --json` every 3 s. A new assistant message is `text`. `preparing`, `queued`, `starting`, `running` and `waiting` keep the turn open, and so do `pendingBackgroundTasks` (a list or a count) and `blockedOnThreadWait: true` after the reply: T3 reports such a thread as `waiting` while T3 Code shows it working. The adapter then sets `activity` to "Waiting on a background task" or "Waiting on another thread" (an `activity` event), and clears it with an empty one when that ends. A terminal status ends every pending turn with one `finished` each: `completed` (and `idle`) is ok, `failed` is an error, `interrupted`, `cancelled` and `rolled_back` are stopped. A turn ends only after T3 took it, and only once the poller saw T3 busy, saw the run id `send` returned, or 20 s passed. 20 failed polls in a row end the turns with `error`.
- Requests (`approvals: hook`): while `pendingRequestCount` is above 0 the thread shows one `permission` request with `response_capability: not_resumable` ("Waiting in T3 Code"). It is answered in T3 Code; it closes when T3 stops waiting. `respond` on it is refused by the engine.
- `stop` and `interrupt`: refused (`adapter` error, `interrupt: []`); the turn goes on and is stopped in T3 Code. The engine clears its stopping mark when an adapter refuses, so that turn's end still counts as usual.
- `fork: transcript`: Claude Code and Codex threads fork their own session; others fork from the transcript (see "Fork"). No `usage_events`, no `sessions` (T3's own threads stay on the watcher's sweep), `access: ["supervised"]` (T3 applies its project's runtime mode).
- `shutdown` stops the pollers only. The T3 runs belong to T3 Code and go on.
- Conformance (`mod t3` in `engine/tests/conformance.rs`, fake binary `engine/src/bin/fake_t3.rs`): text turn and resume, crash exit and exactly one end per turn as for every adapter. Tool turn, interrupt, permission round trip and limit do not apply; instead: stop is refused and the turn ends idle, waiting in T3 is a not_resumable request that closes, a queued mid-turn send gives two ends, a failed run is an error, and the session is the T3 thread id with provider and model in argv.
- The daemon registers it when it finds an executable `t3`: `--t3 PATH`, else `$AWAITO_T3`, else `"t3"` in `config.json` (the watcher's setting), else `~/.t3/bin/t3`. `--no-t3` leaves it out.

Python side: every Python call to the `t3` CLI goes through `core/t3_adapter.py` (`run_json`, `list_threads`, `show`, `send`, `start`); `tests/test_t3_seam.py` fails on a call anywhere else. Its callers: the watcher's sweep and detail reads, the reader, the hand-over brief, card answers (`send_answers`), and steer, nudge, stop, hand over and "start new work in T3" in `awaito/actions.py`. Argv and results are unchanged.

One row per T3 thread:

- "Start in T3" goes through the engine: `actions.engine_start(agent="t3")` sends `start {agent: "t3", model, options: {provider, title}}`, so the engine owns the record (rule 6) and the panel gets an `e:` id. A T3 project with no folder in the config (for example an `mcp:` id) and a hand-over still start through the seam.
- A `thread start` that fails or times out after T3 made the thread: the adapter reads `t3 thread list` and takes the thread with the same title created since the start (5 s slack), so the record still gets its session. Without a title it stays an error.
- Join key: the engine `t3` record's `session` is the T3 thread id. The sweep keeps finding T3 threads started in T3 Code itself. `card.build_card` drops every snap whose `threadId` is the `session` of a shown engine `t3` record (`watcher.engine_owned()`), so the engine row wins. Before the session is recorded, a `starting` engine `t3` record claims the snap with its title made since its `createdAt` (`watcher.engine_starting()`). Both apply only while the daemon answers on `engine.sock`: the panel shows engine rows only then, so with the daemon down the sweep row stays. The watcher's own board and events skip the same ids (`build_board` and `diff` take `owned`). The snap stays in `state.json`, so the reader keeps caching its report. The panel applies the same guard (`ownedT3()` in `app.js`) for a card read before the engine record existed.
- The sweep maps a T3 row with `pendingBackgroundTasks` or `blockedOnThreadWait` to `status: "running"` (raw value in `t3Status`, plus `background` and `blockedOnThreadWait`), so every running check agrees with T3 Code. The reader skips it like any running thread, and its card row carries `now` ("Waiting on a background task" or "Waiting on another thread").

Next steps:

- The watcher's sweep and the card answers still read and send through the seam, not the engine. Moving them needs a `sessions` lister for T3 (from `t3 thread list`) and an engine `send` for T3 threads the engine did not start. The coordinator's `send` plan action (T3 threads only) also still goes through the seam's `thread send`.

## Engine daemon (`awaito-engined`, `engine/src/daemon.rs`)

The engine runs as its own process, one per Awaito home. It owns an `Engine` with the Claude adapter (the `claude` path comes from `--claude`, else `$AWAITO_CLAUDE`, else `"claude"` in `config.json`, else PATH), the T3 Code adapter when a `t3` binary is found (see that section; `--no-t3` skips it) and, with `--fake`, the fake adapter for tests. It runs the ticker every `--tick` seconds (default 2).

- **Socket**: `$AWAITO_HOME/engine.sock` (default `~/.awaito`), mode 0600; the home folder is made 0700. The transport sits behind a small `Transport` trait so a Windows named pipe can slot in later (not written).
- **Wire**: JSON lines. Request `{"id": any, "method": "...", "params": {...}}`, reply `{"id": same, "result": ...}` or `{"id": same, "error": {"code", "message"}}`. A connection may carry many requests in order. Lines over 4 MB are refused (`too_large`); at most 64 connections at once (`busy`).
- **Single instance**: `engine.lock` is held for the daemon's life. A second daemon on the same home exits with status 0. One that finds the lock held but no socket (an old daemon still shutting down) waits up to 15 s for it.
- **Shutdown**: SIGTERM, SIGINT, SIGHUP, the `shutdown` method, or idle exit (below). The listener closes and the socket file is removed, the ticker stops, adapters shut down (stop grace), and the store gets its `.shutdown` marker, so the next start reconciles busy threads as "restarted", not "crashed".
- **Idle exit**: the daemon exits that same way once it has been idle for `--idle-exit` seconds (default 600; 0 = never). Idle means all of these hold for the whole window: no live thread, no open connection (a `subscribe` or `changes` long-poll is a connection), no request in flight. A live thread is one in a busy status (starting, running, waiting), one with an open request the ticker will expire, or a paused thread with a pending auto-resume (opted in, verified reset, no try used yet). Any connection, any request and any store write restarts the window. The store is read only when the window has run out.
- **Parent watch**: `--parent-pid PID` (the Python client passes its own pid). Once that process is gone (`kill(pid, 0)` fails, or the daemon was its child and has been reparented), the daemon never stops a running agent for it. It only switches the idle window to `--parent-grace` seconds (default 30), even with `--idle-exit 0`, counted from the moment the parent was seen gone. So agent work survives a server restart, and the daemon goes away once nothing needs it.
- **Log**: one UTC-stamped line on stderr at start (socket, idle exit, parent) and one `exit: <reason>` line for every exit: the signal name, `shutdown requested over the socket`, `idle for N s ...`, `parent PID gone and idle for N s`, `already running ...`, or a start-up failure. The client sends stderr to `$AWAITO_HOME/engine.log` (0600), moving it to `engine.log.1` before a spawn once it passes 1 MB.
- **Methods** (params in camelCase; thread results are `view()` objects):
  - `health`: `{ok, protocol, version, pid, epoch, home, socket, cleanStart, uptime, adapters}`.
  - `agents`: `{agents: [{name, available, capabilities}]}`.
  - `usage`: `{agents: {<name>: {windows: [{scope, used, resetAt, status?, at?}]}}}`. Each adapter's account
    usage windows as its agent last reported them; `used` is 0 to 1, and an adapter with nothing yet gives `{}`.
    `status` and `at` appear only when the agent supplies them (Codex sends no `at`); for Claude, `at` is the
    time the engine received that window's report.
    Claude reports windows on every turn (`five_hour`, `seven_day`, ...), and the engine keeps each window's
    latest report, so one event that names only `seven_day` does not erase `five_hour`.
  - `models {agent}`: `{agent, models: [{id, name, description?, efforts, defaultEffort?, fast?, more?, default?}]}`.
    The models the agent CLI says this login can use, for a picker. Claude: the `models` list a bare `initialize`
    returns from a short-lived `claude -p` child (the `default` alias is folded into the entry it resolves to,
    and `more` marks the older ones Claude Code shows under "show more"). Codex: `model/list` from a short-lived
    `codex app-server`, hidden models left out. No model call is made. The list is cached for 10 minutes and
    then refreshed in the background; until a probe succeeds the result is the capability `models` as bare
    `{id, name, efforts}`. Any listed `id` is a valid `model` for `start` and `switch`.
  - `threads {agent?, project?, status?, origin?}`: `{threads: [view]}`, newest first.
  - `thread {id}`: view. `events {id, after?, limit?}`: `{events, last, epoch}` (each event carries `seq` and `epoch`).
  - `start {agent, project, prompt, model?, effort?, title?, options?, access?, autoResume?, requestTimeout?, commandId?}`.
  - `send {id, text, mode?, options?, model?, effort?, access?, commandId?}`, `steer {id, text, ...}` (send with mode steer). `model`, `effort` and `access` move the thread to them from that message on: the record changes and the `user` event carries them. An `access` the agent cannot enforce, or one wider than a child thread's parent, is refused with `bad_request`; on a steer the running turn keeps its access and the next turn runs on the new one. Empty or equal to the record's means no change. An agent whose capabilities list no models (or no efforts) refuses them with `bad_request`, and so does an effort outside the list or a name that starts with `-` or holds a space. `stop {id, commandId?}`, `interrupt {id, level? = soft, commandId?}`, `respond {id, requestId, decision, option?, text?, source? = human, commandId?}`, `take_over {id, force?}`, `fork {threadId, at?, commandId?}` (returns `{threadId}`; see "Fork"), `set_project {id, path, title?, commandId?}` (returns the view; see "Change a thread's project folder"), `auto_resume {id, on}`, `sync {agent?, project?}`, `sync_live {agent?}` (its own method, so a daemon built before it answers `unknown_method` and never falls back to the full walk), `prompts {}` (returns `{claude}`: the text appended to the system prompt of a thread the engine starts, read by `core/blockcheck.py`).
  - `changes {cursor?, wait?}`: `{cursor, epoch, reset, threads: [{id, status, updatedAt, seq, requests, agent, title}]}`. The cursor is `<epoch>:<rev>`, where rev counts every record write and event append in this daemon. No cursor, or one from another daemon, returns every thread with `reset: true`. `wait` (seconds, at most 60) long-polls until something changes. Then read `thread` and `events {after: <your last seq>}`.
  - `subscribe {cursor?}`: streams one reply line per batch of changes, shaped like `changes`, plus an empty one every 15 s; send it as the last request on a connection.
  - `shutdown`: `{ok: true}`, then the daemon stops.
  - Error codes: the engine's (`not_found`, `bad_request`, `unknown_agent`, `busy`, `stale`, `read_only`, `forbidden`, `unavailable`, `adapter`) plus `parse_error`, `unknown_method`, `too_large`, `shutting_down`.
- **Python side**: `awaito/engine_client.py` (standard library only) starts the daemon when nothing answers on the socket, detached (own session) so agent work survives a server restart, from `$AWAITO_ENGINED`, else `engine/target/release/awaito-engined`, else the debug build, with `--parent-pid <its pid>` and stderr in `$AWAITO_HOME/engine.log`. Only calls that act or read threads start it: `health`, `status`, `changes` and `running` never do (`status()` answers `{running: false, ok: false, binary, code}` when it is down). A socket file nobody answers on is removed while the client holds `engine.lock`, so it never races a daemon that is binding. `awaito/serve.py` passes `/engine/*` routes through (`docs/coordinator/API.md`); `GET /engine/health` reports only. The Python client does not call `fork` yet.

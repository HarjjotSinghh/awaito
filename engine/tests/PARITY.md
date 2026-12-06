# Test parity with core/tests/test_engine.py

Every Python test has a Rust test with the same name and the same assertions. All 78 map 1:1.
"Adapted" means the setup differs because Rust has no subclassing or no untyped values. The checks are the same.

## StoreTests (13) -> tests/store.rs

- test_create_get_and_files: 1:1
- test_project_is_a_folder: 1:1
- test_same_folder_same_project: 1:1
- test_bad_ids_and_names: 1:1
- test_status_rules: 1:1
- test_text_is_trimmed: 1:1
- test_list_filters_and_order: 1:1
- test_events_append_and_tail: 1:1
- test_upsert_outside: 1:1
- test_upsert_keeps_awaito_threads_awaito: 1:1
- test_parallel_updates_lose_nothing: 1:1
- test_to_snap: 1:1
- test_cli: 1:1, adapted. Python patches `watcher.HOME` and redirects stdout. Rust passes the home folder and an output buffer to `cli_main`.

## EngineTests (31) -> tests/engine.rs

- test_agents: 1:1
- test_broken_available_is_reported: 1:1, adapted. The Python `Broken` subclass is `common::Patched` with `available_err`.
- test_start_runs_a_turn: 1:1
- test_send_continues_the_same_session: 1:1
- test_stop_mid_turn: 1:1
- test_stop_when_nothing_runs: 1:1
- test_busy_thread_refuses_a_second_message: 1:1
- test_send_while_running_when_the_agent_queues: 1:1
- test_failed_turn_and_retry: 1:1
- test_adapter_crash_marks_the_thread: 1:1
- test_refusals: 1:1
- test_outside_session_is_read_only_until_take_over: 1:1
- test_limit_and_tool_events: 1:1
- test_end_event_with_no_pending_turn_changes_nothing: 1:1
- test_unknown_event_kind_is_logged_only: 1:1
- test_many_threads_at_once: 1:1
- test_sync_mode_adapter: 1:1
- test_two_quick_sends_start_one_turn: 1:1
- test_queued_turns_keep_the_thread_running: 1:1
- test_waiter_is_not_dropped_by_a_queued_send: 1:1
- test_sync_does_not_flip_a_taken_over_thread: 1:1
- test_quiet_outside_session_goes_idle: 1:1
- test_stop_on_outside_session_does_nothing: 1:1
- test_restart_reconciles_stale_running_threads: 1:1
- test_reconcile_leaves_live_turns_alone: 1:1
- test_stop_with_a_pending_turn_waits_for_its_finish: 1:1, adapted. The Python `Deaf` subclass is `common::Patched` with `stop_returns: Some(false)`.
- test_preset_session_blocks_a_duplicate_from_sync: 1:1
- test_find_session_prefers_the_awaito_record: 1:1
- test_event_log_is_private_and_safe: 1:1, adapted. Python sends `object()`, which is not JSON and is logged as text. An event in Rust is a `serde_json::Value`, so it cannot hold a non-JSON value. The test sends a nested value the engine does not know instead.
- test_big_event_lines_stay_whole_across_processes: 1:1. The second "process" is a second `ThreadStore` on the same folder, as in Python.
- test_records_are_plain_json: 1:1

## ContractV1Tests (27) -> tests/contract_v1.rs

- test_caps_are_checked_at_register: 1:1. The Python `Old` subclass adds nothing, so it is a plain `FakeAdapter`.
- test_declared_capability_needs_its_method: 1:1, adapted. `NoSteer`, `NoRespond` and `Plain` are `common::Bare`, which has only the required methods.
- test_session_event_refines_caps_and_records_version: 1:1
- test_permission_round_trip: 1:1
- test_approvals_only_from_a_human: 1:1
- test_question_with_options_and_parent_policy: 1:1
- test_expired_request_is_declined_never_granted: 1:1
- test_request_timeout_is_per_thread_with_one_hour_default: 1:1
- test_turn_end_settles_live_requests: 1:1
- test_message_question_waits_for_the_next_message: 1:1
- test_request_needs_the_capability: 1:1
- test_blocked_limit_pauses_with_resume_at: 1:1
- test_auto_resume_guards: 1:1
- test_soft_interrupt: 1:1, adapted. `interrupt` takes an `InterruptLevel` enum, so the "gentle" refusal is checked where a string becomes a level (`"gentle".parse::<InterruptLevel>()` fails with bad_request).
- test_stop_grace_closes_a_deaf_turn_as_cancelled: 1:1
- test_reconcile_writes_interrupted_and_closes_requests: 1:1
- test_derived_stall_fields: 1:1
- test_send_modes: 1:1, adapted. "sideways" is refused by `"sideways".parse::<SendMode>()`, as for "gentle" above.
- test_command_ids_make_actions_repeat_proof: 1:1
- test_receipts_are_capped: 1:1
- test_seq_epoch_and_cursor: 1:1
- test_torn_tail_does_not_eat_the_next_event: 1:1
- test_log_rotates_by_size_and_keeps_everything: 1:1
- test_options_are_allow_listed: 1:1. `assertRaisesRegex` becomes a substring check on the error message.
- test_access_ceiling: 1:1. Same substring checks.
- test_take_over_refuses_a_live_owner: 1:1
- test_rule_6_never_guesses_the_adapter: 1:1

## ConformanceTests (7) -> tests/conformance.rs

The 7 scenarios run twice: `fake::test_*` against the fake adapter, and `claude::test_*` against `ClaudeAdapter` driving the fake claude binary (`src/bin/fake_claude.rs`). The scenario bodies are shared.

- test_text_turn_and_resume: 1:1
- test_tool_turn: 1:1
- test_interrupt: 1:1
- test_permission_and_question: 1:1
- test_limit: 1:1
- test_crash_exit: 1:1
- test_exactly_one_end_per_turn: 1:1

## Rust only

- tests/claude.rs: the Claude Code adapter against the fake claude binary. Seven tests replay the recorded fixtures in tests/fixtures/claude/2.1.323 (handshake, permission_allow, permission_deny, question, interrupt_pending, interrupt_running, two_turns_steer); the fake fails the run when a line the adapter writes does not match the recorded line's shape. Four more cover resume with `--resume` after the process exits, an expired request answered as a deny, stop ending the process, and a too-wide `permission_mode` being refused. `test_live_claude` is ignored by default and runs the real CLI with Haiku when `AWAITO_LIVE_CLAUDE=1`.
- src/adapter_claude.rs unit tests (5): permission mode narrowing, the projects folder slug, question answers keyed by question text, per-turn cost, and reading a session file.

- tests/store.rs test_reads_a_python_store: reads the store in tests/fixtures/python-store/, which core/threads.py wrote (tests/fixtures/make_python_store.py). It checks that records read back, that a record writes back byte for byte, that the rotated log keeps seq order, and that the torn tail is repaired.
- src/time.rs unit tests (3): the hand-written ISO time code against Python `datetime.fromisoformat`.

## Known format differences

- Nested free-form objects inside an event (for example `payload`) are written with sorted keys. Top-level event keys and record keys keep the Python order.
- Some floats may print differently from Python `repr` (serde_json uses the shortest round-trip form, as Python does for most values).
- An adapter error message in the event log has no Python "TypeName: " prefix.
- `cli_main` prints a usage line, not the module docstring.

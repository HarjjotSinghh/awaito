# Does this check cover the latest pull request?

## Team worksheet

No installation or repository access grant is needed. Choose **one ticket, one
linked pull request (PR) and one completed check**. If two PRs share a ticket,
keep their results separate.

1. Give the ticket, check and run anonymous labels. Keep the mapping within
   the team. Use 1 to 48 letters or digits from the ASCII set, periods,
   underscores or hyphens per label.
2. Record whether that run `passed` or `failed`. Find the source branch commit
   recorded for that run in the CI details or saved event metadata. Put its
   full ID in `tested_head`. Never infer it from the branch today. A temporary
   merge commit or a short ID leaves this field unknown.
3. At capture, copy the latest source branch commit from the same PR into
   `current_head`. The two IDs must use the same format, either 40 or 64
   hexadecimal characters each. If the PR moves, capture it again.
4. Without direct access, use an approved ticket export or ask the run owner
   for the two labeled IDs. Omit any unavailable or unapproved field. If the
   original run cannot be linked to this PR, leave out `tested_head`.
5. Hand the operator only the labeled values below, as plain text or a JSON
   object. The report repeats the labels and IDs. Exclude links, code, logs,
   screenshots, names, tokens and personal information.

### Worked example with generated values

```json
{
  "ticket": "CART-42",
  "check": "discount-total",
  "run": "381",
  "outcome": "passed",
  "tested_head": "ec236b6b4db34cc28d4a211a143437ac3930caaf",
  "current_head": "f7508d643d0c0622722866fa5b0bb76c5e8a46a6"
}
```

## Operator steps

Check the labels and confirm both fields refer to the same PR. Keep unknown
IDs blank or omitted. Transcribe plain text into one JSON object. Save the
object as `stale.json` and run the comparison from the Awaito workspace root.

```sh
cargo run -p awaito-cli --example check_result < stale.json
```

Compare the printed IDs with the supplied record. Return only that check's
Markdown report. Awaito cannot verify the source of a supplied ID or detect
changes after capture.

## How to act on the result

| Report | What to do |
| --- | --- |
| Current result | Use the recorded outcome for this check at this snapshot. Investigate any failure. Check the head again after a push. |
| Stale result | Rerun the check on the latest PR head before relying on it. Record the new run separately. |
| Cannot tell | Withhold reliance on the result. Recover missing evidence from the run owner, or rerun with a verifiable source commit. |

In the example, run `381` passed before the PR changed. At that earlier snapshot
both IDs began with `ec236b6b`. The example above captures the later head
`f7508d64`, so the original pass is stale. A new run `382` on that later
commit failed. Its result is current and the failure needs investigation.

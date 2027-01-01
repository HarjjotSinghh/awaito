# Does a completed check cover the current PR head?

The team can share one JSON record without installing anything or granting
repository access. The operator runs the comparison locally.

## What to include

- Give `ticket`, `check` and `run` anonymous string labels of 1 to 48 characters.
  Use only ASCII letters, digits, hyphens, underscores and periods.
- Set `outcome` to `passed` or `failed` for a completed run.
- Use `tested_head` for the PR head the run tested and `current_head` for the
  same PR's head at capture. Both IDs must be full, nonzero hexadecimal strings
  of the same length (40 or 64 characters).

Never substitute a synthetic merge commit. If you can't establish either PR
head, omit that field. Missing, invalid or incomparable IDs leave freshness
unknown (`Cannot tell`). The example cannot verify where the IDs came from.

The report repeats the labels and commit IDs. Share only approved values.
Exclude source code, diffs, logs, URLs, names, personal data and secrets.

## Generated example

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

The operator saves the record as `stale.json` and runs this from the Awaito workspace root.

```sh
cargo run -p awaito-cli --example check_result < stale.json
```

Run `381` passed, but the two commits differ. The report says `Stale result`.
Rerun `discount-total` on the current PR head before relying on it.
Matching IDs mean the result is current for that snapshot, even if the check failed.

# Awaito

Proof for coding-agent handoffs.

When a Claude Code or Codex session finishes work on a branch, Awaito reads the session, collects what it ran and changed, and drafts a handoff card. You read the card, approve it, and Awaito posts it as one comment on your pull request. If someone pushes new commits later, a GitHub Action in your repo marks the card stale, so reviewers know the evidence is out of date.

Everything runs on your machine and in your own repo. There is no Awaito server and no account.

## Install

```sh
cargo install --git https://github.com/HarjjotSinghh/awaito awaito-cli
```

You need the `gh` CLI, logged in, to post cards on pull requests.

## Use

```sh
awaito init          # add the agent hook and the stale-mark GitHub Action to this repo
awaito inspect       # show what the latest local agent session ran and changed
awaito card          # draft the card, approve it, post it on the PR
awaito stale-check   # mark a posted card stale for a new head commit (the Action runs this)
```

## What's in this repo

| Path | What it is |
|---|---|
| `crates/awaito-sessions` | Reads Claude Code and Codex session files |
| `crates/awaito-card` | Builds the card, redacts secrets, posts through `gh`, generates the Action |
| `crates/awaito-cli` | The `awaito` command |
| `engine` | `awaito-engined`, a daemon that runs agent turns through adapters (Claude Code, Codex, T3). Contract in `engine/ENGINE.md` |

The `awaito` CLI runs on macOS, Linux and Windows. The engine daemon runs on macOS and Linux for now; its Windows transport isn't written yet.

## Tests

```sh
cargo test --workspace
```

## License

MIT, see `LICENSE`. The Awaito name and the card footer are trademarks and are not covered by the MIT license.

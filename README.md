<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-dark.png">
  <source media="(prefers-color-scheme: light)" srcset=".github/assets/banner-light.png">
  <img alt="Awaito: proof for coding-agent handoffs" src=".github/assets/banner-light.png" width="100%">
</picture>

<p align="center">
  <a href="https://github.com/HarjjotSinghh/awaito/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/HarjjotSinghh/awaito/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="LICENSE"><img alt="License: MIT" src=".github/assets/badges/license.svg"></a>
  <img alt="Rust 2024 edition" src=".github/assets/badges/rust.svg">
  <img alt="Platforms: macOS, Linux, Windows" src=".github/assets/badges/platforms.svg">
</p>

# Awaito

Proof for coding-agent handoffs.

When a Claude Code or Codex session finishes work on a branch, Awaito reads the session, collects what it ran and changed, and drafts a handoff card. You read the card, approve it, and Awaito posts it as one comment on your pull request. If someone pushes new commits later, a GitHub Action in your repo marks the card stale, so reviewers can see the evidence is out of date.

Everything runs on your machine and in your own repo. There is no Awaito server and no account.

## How it works

1. **The agent works.** Claude Code or Codex runs on your branch as usual. The Awaito hook notes where the session lives.
2. **Awaito reads the session.** It pulls out the commands the agent ran, the files it changed, and what it did not run.
3. **You approve the card.** Awaito drafts the card in your terminal and redacts secrets. Nothing is posted until you say yes.
4. **The card lands on the PR.** It goes up as one comment through the `gh` CLI, tied to the commit it describes.
5. **New commits mark it stale.** A GitHub Action in your repo runs `awaito stale-check` and flags the card when the head moves.

## Install

From v0.1.0 on, installers for the desktop app (macOS, Windows and Linux) are attached to each release on the [releases page](https://github.com/HarjjotSinghh/awaito/releases). Until then, build it from [`desktop/`](desktop/README.md). The builds are not signed yet, so the release notes say how to open them the first time.

The CLI alone:

```sh
cargo install --git https://github.com/HarjjotSinghh/awaito awaito-cli
```

There is no crates.io release yet. To post cards you also need the [GitHub CLI](https://cli.github.com) (`gh`), logged in.

## Usage

Run these from inside a Git repo:

```sh
awaito init          # add the agent hook and the stale-mark GitHub Action to this repo
awaito inspect       # show what the latest local agent session ran and changed
awaito card          # draft the card, approve it, post it on the PR
awaito stale-check   # mark a posted card stale for a new head commit (the Action runs this)
awaito hook          # hook entry points for Claude Code and Codex, plus `hook install`
```

Some useful flags:

- `awaito card --dry-run` drafts the card and prints it without posting.
- `awaito card --pr 42` posts on a given pull request instead of the one for the current branch.
- `awaito inspect --json` prints the session evidence as JSON.
- `awaito init --global` installs the Claude Code hook in your user settings instead of the repo.

Every command takes `--help`.

## Repo layout

| Path | What it is |
|---|---|
| `crates/awaito-sessions` | Reads Claude Code and Codex session files |
| `crates/awaito-card` | Builds the card, redacts secrets, posts through `gh`, generates the Action |
| `crates/awaito-cli` | The `awaito` command |
| `engine` | `awaito-engined`, a daemon that runs agent turns through adapters (Claude Code, Codex, T3). Contract in [`engine/ENGINE.md`](engine/ENGINE.md) |

## Platform support

| Part | macOS | Linux | Windows |
|---|---|---|---|
| `awaito` CLI | Yes | Yes | Yes |
| Desktop app | Yes | Yes | Yes |
| `awaito-engined` daemon | Yes | Yes | Not yet |

The engine builds on Windows, but its Windows transport isn't written yet.

## Contributing

Bug reports, ideas and pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and send a change, and [SECURITY.md](SECURITY.md) for reporting a vulnerability. Everyone taking part follows the [code of conduct](CODE_OF_CONDUCT.md).

## License

MIT, see [`LICENSE`](LICENSE). The Awaito name and the card footer are trademarks and are not covered by the MIT license.

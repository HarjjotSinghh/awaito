# Changelog

All notable changes to this project are recorded in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `awaito` CLI with the `init`, `inspect`, `card`, `stale-check` and `hook` commands.
- Session reading for Claude Code and Codex (`awaito-sessions`).
- Handoff card drafting, secret redaction and posting through `gh` (`awaito-card`).
- GitHub Action that marks a posted card stale when new commits land.
- `awaito-engined` daemon for macOS and Linux, with its contract in `engine/ENGINE.md`.
- CLI support for macOS, Linux and Windows.
- Desktop app (Tauri 2) in `desktop/`: repo setup, session list, card studio with a live GitHub preview, approve and post, and stale card refresh. It calls the CLI's in-process API directly.
- In-process API helpers for the desktop app: repo status, setup steps, open PRs with their cards, diff stats and stale compare.
- Desktop multi-repo inbox: repos found from recent Claude Code and Codex sessions (worktrees merged, cached by file time), grouped by GitHub owner, with a switcher for all repos, one owner or one repo.
- Pin and mute repos in the desktop app; both are saved between runs.
- Setup state per repo, and "Set up all repos in an owner" that lists every file before it writes them.
- GitHub login per owner, picked from `gh auth status` by which login can see the repo. Posting uses that login's token for one command only.
- Desktop agent folders: sessions are also read from the `CLAUDE_CONFIG_DIR` and `CODEX_HOME` your login shell sets (read once per launch, so an app opened from Finder finds them) and from folders added in Agent folders. The empty inbox lists the folders it searched.
- Session search and discovery take an explicit list of agent folders (`AgentFolders`, `FindOptions::in_folders`, `DiscoverOptions::in_folders`).

[Unreleased]: https://github.com/HarjjotSinghh/awaito/commits/main

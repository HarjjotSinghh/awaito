# Changelog

All notable changes to this project are recorded in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- The desktop home screen is now a session picker: one list of recent sessions, newest first, with search, a repo menu and an agent filter. Picking a session opens the card studio.
- If a session has no specific summary or todo, the picker uses your first prompt as its searchable title. This includes vague summaries like "Fixed it." The title is only for the local list and never goes into a card.
- Long Claude Code and Codex sessions are read faster and with less memory. What Awaito reads from them is the same.
- Before posting, Awaito checks the `gh` installation and login, confirms the pull request is open and looks for an existing card. Failures say what happened and what to do next.
- The desktop app and CLI ask before replacing a card edited on GitHub. Each new edit requires fresh confirmation.
- If a card was deleted or a post went unconfirmed, check the pull request first. Use `awaito card --new-comment` to approve a new comment if the card is still missing.

### Fixed

- After a connection drops, Awaito checks GitHub for the comment before offering to post again. The desktop app and CLI share a local record in `posts.json` in the Awaito data folder. It keeps comment IDs, draft markers and hashes without storing card text.

### Removed

- The desktop multi-repo inbox, with its owner groups, "needs you" sorting, pins and mutes. An existing `state.json` still loads.
- `group_repos`, `Inbox`, `OwnerGroup` and `RepoPrefs` from the `awaito-cli` crate. `recent_repos` replaces them.
- `post_approved_card` and `post_approved_card_as` from the `awaito-cli` crate. `post::post_card_as_login` replaces them.

## [0.1.0] - 2026-12-09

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
- Card v2: a GitHub alert at the top (tip, warning or caution), tables for the people fields and the checks, and the agent's own claims folded into a `<details>` block. Stale cards get a caution alert. Cards from before v2 still parse.
- Desktop: "Waiting on" and "Result by" pickers (search-first reviewer list, Monday-first calendar), an agent filter with counts, GitHub avatars, and Claude Code and Codex logos.
- Desktop: after posting, a toast and the receipt link straight to the comment on GitHub.
- Desktop installers for macOS (universal), Windows and Linux, built by the release workflow and attached to each GitHub release.
- Desktop: the app adds the usual install folders (Homebrew, MacPorts, cargo, `~/.local/bin`) to its `PATH` at startup, so `gh` is found when the app is opened from Finder or the Dock.

[Unreleased]: https://github.com/HarjjotSinghh/awaito/compare/v0.1.0...main
[0.1.0]: https://github.com/HarjjotSinghh/awaito/releases/tag/v0.1.0

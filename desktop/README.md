# Awaito desktop

A small Tauri 2 app that turns an agent session into a handoff card and posts it on the pull request. It links the `awaito-cli` crate and calls its in-process API, so it needs no daemon and no network service of its own.

## Screens

- **Session picker**: the home screen. It lists recent sessions, newest first, so you can choose the one to build a card from. Search by title, repo, branch or PR, or narrow the list to one repo or one agent.
- **Setup**: per repo state (ready, hook missing, workflow missing). One repo at a time, or every repo of an owner at once after a list of the files it will write.
- **Card studio**: edit the card, see the GitHub preview update as you type, then approve and post it.
- **Stale refresh**: when new commits land after a card was posted, compare and post an updated card.
- **Agent folders**: the Claude Code config folders and Codex homes the app reads sessions from. Open it from the repo menu, or from the picker when no sessions are found.

## Repos and logins

- Repos are found from Claude Code and Codex session files changed in the last 30 days. Only the head of each file is read, and results are cached by file time, so the list from the last run paints first and a fresh scan follows.
- Worktrees and subfolders of one repo count as one repo (matched by the git common dir). Folders that no longer exist are skipped. "Add repo" still opens a folder picker for anything the scan missed.
- The picker uses the last specific claim or the first todo as the session title. If both are missing, it uses the first prompt you typed. It skips injected text, removes secrets and keeps the title to one line. When no prompt is available, a vague claim such as "Fixed it." or a count of commands and files fills the gap. You can search prompt titles locally. They stay out of cards, posts and logs.
- With all repos showing, the picker lists the 10 newest sessions of each repo. Choose one repo to list 30.
- Each owner uses a GitHub login from `gh auth status`. By default it is a login that can see the repo; click the login in the repo menu to cycle through the others. The preview and approval use the same login. If your choice cannot see this repo, choose another login to keep editing the same draft. If the login is unknown, choose **Check login** before approving. Awaito reads a fresh token before posting and passes it only to the selected login’s `gh` commands. It never writes the token to disk or switches the active `gh` account.
- A repo with no GitHub remote says "Cards post to GitHub PRs only". A repo no signed-in login can see says so on its row before you draft.
- Owners, logins and people in the card pickers show their GitHub avatars, loaded from github.com. Offline, or for a name GitHub does not know, the first letter shows instead.
- Setup writes only the hook and workflow files. It never commits or pushes in your repos.
- The chosen repo and the chosen logins are saved in `state.json` in the app config folder, next to the discovery cache. Files from older versions still load; the pins and mutes in them are ignored.

## Agent folders

- The app reads sessions from the default folders (`~/.claude` and `~/.codex`), from the folders your login shell sets in `CLAUDE_CONFIG_DIR` and `CODEX_HOME`, and from folders you add in Agent folders.
- An app opened from Finder or the Dock does not get the variables your shell profile sets. On macOS and Linux the app runs your login shell once per launch, in the background, with a 3 second limit, and reads only those two values. The answer is saved and used at once on the next launch. This step is skipped on Windows and when the app already has both variables.
- A Claude Code config folder must hold a `projects` folder and a Codex home must hold a `sessions` folder. Other folders are refused when you add them.
- Each folder shows where it came from: default, shell or added. You can turn off a folder that came from your shell and remove one you added. A folder listed twice (for example through a symlink) shows once.
- When no sessions are found, the picker lists the folders it searched and links to Agent folders.

## Build and run

You need Rust (stable), the GitHub CLI (`gh`) signed in, and on Linux the WebKitGTK packages that Tauri lists in its prerequisites. No global tools are needed.

```sh
cd desktop/src-tauri
cargo run
```

`cargo test` runs the preview renderer tests. The crate has its own `[workspace]`, so the root `cargo test --workspace` does not build it and root CI does not need WebKit or GTK.

## Notes

- The UI is plain HTML, CSS and JS in `desktop/ui`. There is no framework or bundler.
- JetBrains Mono ships in `desktop/ui/fonts` under the SIL Open Font License. Satoshi is used only when it is installed; otherwise the system font is used.
- The app follows the OS light or dark setting.
- If GitHub doesn’t confirm a post, choose **Check again** to look for the comment without sending anything. If the comment is gone, **Post a new comment** creates one. If someone edited it, **Open on GitHub** lets you review their changes before choosing **Replace it**.
- Signed bundles (`.dmg`, `.msi`, `.AppImage`) are not set up yet.

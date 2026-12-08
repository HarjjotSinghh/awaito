# Awaito desktop

A small Tauri 2 app for reviewing agent sessions and posting handoff cards. It links the `awaito-cli` crate and calls its in-process API, so it needs no daemon and no network service of its own.

## Screens

- **Setup**: pick a repo folder, install the git hook and the stale-card workflow.
- **Sessions**: Claude Code and Codex sessions in the repo, matched to open PRs by branch.
- **Card studio**: edit the card, see the GitHub preview update as you type, then approve and post it.
- **Stale refresh**: when new commits land after a card was posted, compare and post an updated card.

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
- Cards are posted with your own `gh` login.
- Signed bundles (`.dmg`, `.msi`, `.AppImage`) are not set up yet.


## Install the desktop app

| System | File |
|---|---|
| macOS (Apple silicon and Intel) | the `.dmg` file |
| Windows | the `-setup.exe` or `.msi` file |
| Linux | the `.AppImage` or `.deb` file |

These builds are not signed yet, so your system will warn you the first time:

- **macOS:** drag Awaito into Applications and open it from there, not from the disk image. The first time, go to System Settings, Privacy & Security, and click Open Anyway.
- **Windows:** in the SmartScreen dialog, click More info, then Run anyway.
- **Linux:** run `chmod +x` on the AppImage before you open it.

To post cards you also need the [GitHub CLI](https://cli.github.com) (`gh`), signed in. The app finds `gh` installed with Homebrew, MacPorts or cargo even when you open it from Finder.

The CLI alone: `cargo install --git https://github.com/HarjjotSinghh/awaito awaito-cli`

# Contributing to Awaito

Thanks for taking the time to help. Bug reports, ideas and pull requests are all welcome.

## Before you start

- For a bug, open an issue with the bug report form. Include the command you ran, what you expected and what happened.
- For a new feature or a bigger change, open an issue first so we can agree on the approach before you write the code.
- For a security problem, don't open a public issue. Follow [SECURITY.md](SECURITY.md).

## Build

You need a recent stable Rust toolchain (the crates use the 2024 edition) and Git.

```sh
git clone https://github.com/HarjjotSinghh/awaito
cd awaito
cargo build --workspace
```

Run the CLI from your checkout with:

```sh
cargo run -p awaito-cli -- --help
```

## Test

```sh
cargo test --workspace
```

CI runs the same command on Ubuntu and macOS. On Windows it tests the CLI crates and only builds the engine, because the engine daemon has no Windows transport yet:

```sh
cargo test -p awaito-sessions -p awaito-card -p awaito-cli
cargo build -p awaito-engine
```

Please run `cargo fmt --all` and `cargo clippy --workspace` before you push.

## Pull requests

- Keep each pull request to one change. Small ones get reviewed faster.
- Add or update tests for any change in behaviour.
- Make sure `cargo test --workspace` passes locally and CI is green.
- Update `CHANGELOG.md` under "Unreleased" when users would notice the change.
- Write commit messages that say what changed and why.
- The open-source code never carries licence checks, seat caps or locked features. CI fails on them.

By sending a pull request you agree that your contribution is licensed under the MIT license in [LICENSE](LICENSE).

## Code of conduct

Everyone taking part in this project follows the [code of conduct](CODE_OF_CONDUCT.md).

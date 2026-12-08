# Security policy

## Reporting a vulnerability

Please report security problems privately through GitHub's private vulnerability reporting:

1. Go to the [Security tab](https://github.com/HarjjotSinghh/awaito/security) of this repo.
2. Click **Report a vulnerability**.
3. Describe the problem, the affected version or commit, and the steps to reproduce it.

Don't open a public issue, discussion or pull request for a vulnerability.

You'll get a reply on the report as soon as the maintainer has read it. Once a fix is ready, it is released and the advisory is published, with credit to you if you want it.

## Scope

Awaito reads local agent session files and posts a comment on your pull request through the `gh` CLI. Problems we especially want to hear about:

- Secrets in a session that the card's redaction misses.
- A way for a crafted session file or pull request to run commands or write files it shouldn't.
- Problems in the GitHub Action that `awaito init` adds to your repo.

## Supported versions

Awaito hasn't had a release yet. Fixes go to the `main` branch.

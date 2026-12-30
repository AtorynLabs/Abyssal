<p align="center">
  <img src="assets/abyssal-logo.png" alt="Abyssal logo" width="160" height="160">
</p>

<h1 align="center">Abyssal</h1>

<p align="center">
  <strong>Local-first AI coding agent for your terminal.</strong><br>
  Bring your own key. Runs on Linux, macOS, and Windows.
</p>

<p align="center">
  <a href="https://github.com/AtorynLabs/Abyssal/actions/workflows/abyssal-ci.yml"><img src="https://github.com/AtorynLabs/Abyssal/actions/workflows/abyssal-ci.yml/badge.svg" alt="Abyssal CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache%202.0-blue.svg" alt="License: Apache-2.0"></a>
  <a href="https://atoryn.com/Studio"><img src="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey.svg" alt="Platforms"></a>
</p>

<p align="center">
  <a href="https://atoryn.com/Studio"><b>Website</b></a> &nbsp;·&nbsp;
  <a href="https://atoryn.com/Studio/docs"><b>Manual</b></a> &nbsp;·&nbsp;
  <a href="https://atoryn.com/Studio/changelog"><b>Changelog</b></a> &nbsp;·&nbsp;
  <a href="https://github.com/AtorynLabs/Abyssal/releases"><b>Releases</b></a>
</p>

Abyssal runs inside your terminal. It reads and edits project files, executes shell commands through sandboxed permission gates, and talks directly from your machine to your chosen model provider. Sessions, history, memory, and API keys stay local.

A live recorded terminal session plays on [atoryn.com/Studio](https://atoryn.com/Studio), showing Abyssal plan, edit, run commands, and ask for approvals.

## Install

Linux and macOS:

```bash
curl -fsSL https://atoryn.com/Studio/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://atoryn.com/Studio/install.ps1 | iex
```

Binaries are self-contained with no runtime dependencies, no account requirement, and no shell profile edits. Releases are signed with ECDSA P-256 over SHA-256, and installers verify checksums before placing `abyss` on `PATH`.

## Quick start

```bash
abyss                          # open the current folder as a workspace
abyss -p "fix the login bug"   # run one prompt without tools and exit
abyss -session                 # browse and resume past sessions
```

Useful slash commands inside the TUI:

- `/help` lists available commands.
- `/settings` configures providers, models, shortcuts, and tool limits.
- `/rewind` steps back to an earlier turn by archiving the old timeline into a branch.
- `/skills` and `/mcp` manage local workflows and external tool servers.

Add a provider with `abyss -provider add <name> -key <key>` or from `/settings`. API keys are stored in the encrypted vault, never in `abyssal.toml`.

## Features

- **Local storage:** sessions, project memory, checkpoints, and credentials live under your home directory.
- **Any compatible provider:** hosted providers or OpenAI/Anthropic-compatible endpoints, including local gateways.
- **Parallel sub-agents:** delegate isolated read-only or read-write tasks and inspect their logs from the side panel.
- **Desktop and browser automation:** `computer_use` uses CDP for background browser tasks and OS accessibility APIs before foreground input.
- **Rewind and branches:** every rewind preserves prior history on a separate branch (`b1`, `b2`, ...).
- **Sandboxed tools:** file writes, shell commands, and network requests pass through single engine security gates.
- **Skills and MCP:** install versioned `.abyssal/skills/` workflows or connect MCP tool servers.

## Configuration

Global settings live in `abyssal.toml` (non-secret values only) and credentials live in the encrypted vault.

```bash
abyss -settings          # effective settings for the current workspace
abyss -config check      # validate abyssal.toml
abyss -config explain    # show every key, default, and effect
```

See the [manual](https://atoryn.com/Studio/docs) for the full reference.

## Development

The toolchain is pinned in `rust-toolchain.toml` (with `rustfmt` and `clippy`).

```bash
git clone https://github.com/AtorynLabs/Abyssal.git
cd abyss
cargo check -p abyssalengine
cargo check -p abyssalcli
cargo test -p abyssalcli <filter>
cargo test -p abyssalengine <filter>
python3 scripts/check_git_policy.py --check-tracked
python3 -B scripts/test_git_policy.py
```

Full workspace tests, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, PTY fixtures, GUI/browser E2E, and cross-platform release builds (Linux gnu/musl x86_64/aarch64, macOS arm64/x64, Windows x64/arm64) run on GitHub Actions in `.github/workflows/abyssal-ci.yml`.

Always run local tests with an isolated `ABYSSAL_HOME` (never against your live `~/.atoryn/abyssal`).

## Contributing

1. Fork the repository and create a branch.
2. Make a minimal change with a regression test.
3. Run targeted local checks and the git policy check.
4. Open a pull request against `main` and wait for Abyssal CI to pass.

Abyssal is pre-1.0. Stored data migrates automatically on upgrade.

## Repository layout

| Path | Contents |
| --- | --- |
| `Engine/` | Core engine: tools, permissions, sandbox, provider clients, store |
| `Cli/` | `abyss` binary: terminal UI, host protocol, bundled assets |
| `docs/` | Architecture, git policy, and provider contracts |
| `scripts/` | Release builds, smoke tests, and repository policy checks |
| `.github/workflows/abyssal-ci.yml` | CI quality gate, E2E matrix, cross-platform builds, and tag releases |
| `.abyssal/skills/` | Project skills shipped with Abyssal |

## License

Source code is licensed under the [Apache License 2.0](LICENSE). Official binaries published at `atoryn.com/Studio` are governed by the license shipped with each release.

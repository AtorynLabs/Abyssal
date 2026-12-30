# AGENTS.md
# Project: Abyssal (Atoryn Studio)
# Purpose: Persistent workspace rules for AI coding agents. Keep synchronized with CLAUDE.md.

> **Source of Truth**: `docs/` (`architecture.md`, `deploy.md`, `website.md`, `git.md`) are references, not absolute truth—they may contain outdated or immature architecture. **Truth is in the source code.**

---

## 1. Quick Commands

### Build & Run
- Fast local check: `cargo check -p abyssalengine` / `cargo check -p abyssalcli`
- Release build (default: GitHub Actions): Abyssal CI builds Linux gnu/musl (x86_64/aarch64), macOS (arm64/x86_64), and Windows (x64/arm64) artifacts. Local Docker `scripts/build_linux_release.sh [gnu|musl]` is a fallback only when CI is unavailable or the owner explicitly asks.
- Runtime config / storage: `abyss -config check|explain` | `abyss -storage [list|prune]`

### Testing — local vs GitHub Actions (decide by necessity)
- **Local testing = what is needed to trust the current edit before pushing:** `cargo check -p abyssalengine` / `cargo check -p abyssalcli`, targeted `cargo test -p abyssalcli <filter>` / `cargo test -p abyssalengine <filter>` for the affected regression tests, `cargo fmt --all -- --check` when needed, and the fast git policy check (`python3 scripts/check_git_policy.py --check-tracked && python3 -B scripts/test_git_policy.py`). Keep it light; do not run the full workspace suite, full clippy, RunPTY, E2E, or release builds locally out of habit.
- **GitHub Actions = comprehensive and cross-platform proof:** full workspace tests, `cargo clippy --workspace --all-targets -- -D warnings`, full `cargo fmt --all -- --check`, RunPTY, GUI/browser E2E matrix, cross-target checks (`scripts/xcheck.sh <triple> clippy ...`), and Linux/Windows/macOS release builds + artifacts. Primary gate: push/PR runs the Rust quality gate + GUI/browser E2E matrix; `gh workflow run abyssal-ci.yml --ref main` (or a `abyss/*` branch / `v*` tag) runs the full cross-platform release matrix. Wait for CI green and report the run id.
- Local tests do not replace CI, and CI does not justify skipping a cheap targeted local check when it answers the question immediately. Never report full validation from local checks alone.
- Current `AGENTS.md` overrides any older session context or memory note that still describes the previous local-first gate; when `<context_update>` says `AGENTS.md` changed, re-read it before relying on old loaded rules.

### Lint & Format
- CI owns `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all -- --check`; locally run `cargo fmt --all -- --check` only on touched files/quickly when needed.

---

## 2. Architecture & Invisible Rules

- **Stack & Crates**: Rust workspace (`Engine/` = `abyssalengine` core/tools/security/store; `Cli/` = `abyssalcli` UI/`-p`/`-host`).
- **Deep Contracts**: Read `docs/architecture.md` before changing engine, protocol, provider, store, sandbox, session, UI, or classifier. Read `docs/website.md` before changing `Website/`. Read `docs/deploy.md` before running `DeployStudio.sh`.
- **Single Security Gates** (no bypasses): `perm::Gate` (tools), `ToolCtx::write_guard` (file writes), `net` (network), `platform/` (OS-specific code via `platform::boundary`).
- **Static vs Dynamic**: Prompt/tool schemas are static (`action` is always first field; use `field_given_str` for optional text). Live values are append-only context rows. Never estimate tokens from bytes/chars.
- **Hot-Reload Config**: All defaults live in `FIELDS` (`settings/Configuration.rs`), never hardcoded fallbacks. `FIXED` keys are constants—never written to `abyssal.toml` or documented publicly.
- **Upgrades**: Stored-shape changes require `upgrade/vN.rs` + `VERSION` bump + `every_older_format_reaches_this_build` test. No runtime legacy fallback.
- **Dependencies**: Keep in-tree implementations (glob, regex, walk, pty, landlock, SSE). Only add crates listed/approved in `Cargo.toml`.
- **No Emojis**: Forbidden in production code, comments, and messages (technical UI glyphs allowed).

---

## 3. Workflow & Release Efficiency

1. **Read Memo First**: Check `@memory/MEMORY.md` (and relevant notes) before starting; update it after audits/changes.
2. **GitHub Actions is the test and release builder**:
   - Local work = edit + fast targeted regression tests + small diagnostics. Do not routinely run `cargo test --workspace`, full `cargo clippy --workspace`, long `RunPTY`/E2E, smoke containers, or local release builds; those belong to Abyssal CI. Keep local `target/` lean and delete throwaway test dirs instead of duplicating builds.
   - Push a commit/branch/PR (or `gh workflow run abyssal-ci.yml --ref main` for the full matrix) and let CI prove every platform. Never report full validation from local checks alone; cite the green Abyssal CI run id and job status.
   - CI efficiency: standard runner has ~14 GB SSD/16 GB RAM and the repo has a 10 GB Actions cache quota. Keep jobs split per OS/libc/arch (quality, Linux release ×4, Windows, macOS, E2E, release); do not merge everything into one mega job, do not cache giant `target/` trees blindly, trim `target/test-tmp` before cache save, and prefer CI artifacts over local rebuilds.
3. **Per-version tags and GitHub Releases (immutable)**:
   - Every released version `0.Y.Z` gets exactly one new annotated tag `v<version>` on its exact commit and one GitHub Release created by the tag workflow. The Release records the version's source archive, all platform binaries, and `SHA256SUMS` on GitHub.
   - The tag must equal the workspace `Cargo.toml` version (CI rejects mismatches). Never reuse, move, delete, or force-push a tag for different code; if `v<version>` already exists, bump to a new version for new code.
   - Flow: edit → fast targeted local checks while iterating → commit/push → wait Abyssal CI green (push gate/full matrix; version + layered changelog 10 languages final and owner-authorized before releasing) → create and push a new annotated `v<version>` tag → wait tag CI green (quality, E2E, Linux gnu/musl x86_64+aarch64, macOS arm64+x64, Windows x64+arm64) and verify the GitHub Release assets → owner tests personally → publish DEV/PROD via `Ops/Release/PublishAbyssal.sh --ci-run <run-id>` using CI artifacts (local build only fallback) → deploy/install as approved. Never publish or deploy to PROD without explicit owner ACC.
   - Never duplicate work: if a Abyssal CI run already builds/releases version `X`, do **not** rebuild `X` locally.
   - **Owner tests first**: a local build installed to `~/.local/bin/abyss` is allowed for owner review, but never publish (DEV/PROD Releases) or deploy the website until the owner has tested it personally and says so.
   - Versioning: `0.Y.Z` (`Z` 0–9, `Y` 0–99). Layered changelog required in all 10 languages.
   - **Same-version re-release keeps history**: republishing an existing version for an internal update never overwrites or deletes earlier files or hashes. Keep old and new archives side by side in that version's release folder and keep both sets of lines in `SHA256SUMS` (same `<hash>  <filename>` format as existing binaries). The latest archives keep the canonical names with `abyss` / `abyss.exe` inside; superseded archives are renamed with their old short commit suffix (e.g. `rune-0.13.1-linux-x86_64-gnu-<commit>.tar.gz`, `...-package.zip`) without repacking, so their original bytes and SHA-256 stay identical. Never rename a binary inside an already-published archive (repacking changes its SHA); if commit-named binaries are wanted, do it at build time for future artifacts. The website/catalog must still list/serve superseded files, and no release file is deleted without the total-usage audit rule.
4. **Never Edit Profiles**: Installers never modify shell profiles; link/place binary in a writable `PATH` dir.

---

## 4. Behavioral Guardrails & Owner Rules

- **Ambiguous → Ask**: Do not guess on uncertain requirements or user-owned decisions.
- **Many Problems, One Plan**: If a task has multiple issues and some are open/undecided, fix none yet—report the full set and wait for approval.
- **Regression Test**: Every fix requires a regression test and running affected tests.
- **Isolated Test Data**: Tests must use `target/test-tmp/` or `ABYSSAL_HOME=$(mktemp -d)`—never mutate live `~/.atoryn/abyssal/` or read/print `master.key` / `secrets.vault`.
- **Speak Owner's Language**: Match the language of the owner's prompt.

---

## 5. Git & Known Pitfalls

- **Git Boundary**: `Studio/` is the standalone repo root (`https://github.com/AtorynLabs/Abyssal.git`); parent `Atoryn/` must stay free of Studio Git/config. Never silently stash, reset, commit, or push. See `docs/git.md`.
- **Known Parallel Flakes**: `store::drafts` and `session_ipc` child-host tests (1s socket wait) — rerun alone before calling a regression. Under high load (≳ 8), `agent.rs` 10s-wait tests may flake.
- **Engine Project Instructions**: Engine reads `AGENTS.md` (`AGENTS_FILE` in `session/prompt.rs`), not `CLAUDE.md`.

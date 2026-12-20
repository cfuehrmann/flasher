# Flasher

A spaced-repetition flashcard app. Rust backend (axum + SQLite),
Leptos/wasm frontend, passkey authentication. Runs as a single binary
behind a reverse proxy; live at https://flasher.carstenfuehrmann.org.

## Getting started

Prerequisites (Linux x86-64): Git, `mise`, and a C compiler/linker (for
native deps like the bundled SQLite). Chromium at `/usr/bin/chromium`
is needed for the browser tests; `python3` and `pnpm` only for the
on-demand `mise run lighthouse` audit. The toolchain itself (Rust +
`wasm32-unknown-unknown` target, Trunk, nextest, machete, deny,
cargo-mutants, sccache) is pinned by `mise.toml` + `mise.lock`;
`[tool_config] locked` keeps project tools on the lockfile while your
personal mise config still applies. `RUSTC_WRAPPER=sccache` lives only
in `mise.toml` (dev-only), not `.cargo/config.toml`, so fallback
`deploy/update.sh` source builds do not require it.

```sh
mise install            # once per machine: install the pinned toolchain
mise run install-hooks  # once: install the git pre-commit hook
mise run server         # builds the frontend, serves everything on http://localhost:3000
```

Development runs in an auth-free single-user bypass (`FLASHER_USER`,
default `dev`); passkey auth activates when that variable is unset.
Useful commands: `mise run gate` (full quality gate), `mise run e2e`
(browser tests), `mise run lighthouse`, `mise run mutants <crate>`;
`mise tasks` lists every task. Deployment: see `deploy/DEPLOY.md` —
builds run on a development machine (`deploy/build-artifact.sh --ship`);
the server itself stays toolchain-free.

## History & approach

This started as a .NET + Vite/React app and was ported to Rust by an AI
agent (Kimi Code), with the owner acting as architect and reviewer. The
port went well beyond a translation: passkey authentication (WebAuthn)
replacing passwords, SQLite with embedded migrations replacing JSON files,
markdown + KaTeX card rendering, URL routing with full state restore
across reloads, and a one-command, AI-free deployment.

QA techniques used throughout: browser end-to-end tests driving real
Chromium (including passkey ceremonies via a CDP virtual authenticator),
snapshot testing, repeated unprimed adversarial reviews, mutation testing
(cargo-mutants; the codebase is currently mutation-clean), and per-page
Lighthouse checks. `AGENTS.md` documents the doctrine and workflow.

## For developers / contributors

> **Migration policy.** SQLite migrations are embedded and run on startup.
> The current schema is the squashed `0005` baseline; future changes are
> roll-forward migrations only. Before upgrading, back up `flasher.db` (the
> store also keeps automatic pre-migration copies in `backups/`); there is no
> downgrade path.

Read **`AGENTS.md`** first — it defines the testing doctrine (browser e2e
as the only public test surface), the gates, and the review protocol.
`docs/plan.html` is the living plan; `docs/spec.md` the original spec.

Layout: `crates/` (backend workspace: types, core, store, auth, server,
e2e, migrate), `frontends/leptos/` (detached Leptos workspace), `deploy/`
(systemd, Caddy, update script), `docs/`.

## License

MIT (see `LICENSE`).

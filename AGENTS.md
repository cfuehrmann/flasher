# AGENTS.md — How to work in this repo

Flasher is a personal Rust/axum + SQLite + Leptos CSR wasm flashcard app,
deployed behind Caddy at https://flasher.carstenfuehrmann.org. This is the binding contract. Read `docs/plan.html` for active work and
`docs/spec.md` for motivation. `docs/plan-archive.html` holds history and is
**not routine reading**.

## Architecture

- `crates/`: edition-2024 Cargo workspace (`resolver = "2"`).
  - `flasher-types`: **contract authority** for every API payload; server and
    frontend share it, so drift is a compile error.
  - `flasher-core`: pure SRS/date logic, no I/O; prime mutation target.
  - `flasher-store`: sqlx/SQLite, runtime queries, migrations, WAL + FK,
    rotating pre-migration backups.
  - `flasher-migrate`: conflict-safe JSON importer.
  - `flasher-auth`: extraction-ready webauthn-rs passkeys/challenges/sessions.
  - `flasher-server`: axum library + thin main; `FLASHER_*` env only.
  - `flasher-e2e`: chromiumoxide harness and every browser e2e test.
- `frontends/leptos/`: deliberately detached workspace and lockfile; Leptos 0.8
  CSR wasm/Trunk, `default = ["csr"]`, `ssr` for host tests.
- `deploy/`: artifact builder/preflight, Caddyfile, systemd unit, updater and
  runbook. `docs/plan.html` tracks current work concisely.
- The deleted .NET/React app remains in git history; cite its pre-cleanup source
  when porting behavior.

## Commands and quality gates

Run `mise install` and `mise run install-hooks` once per machine; `mise tasks`
lists tasks. `mise.toml` + `mise.lock` pin tools; after changing `[tools]`, run
`mise lock -p linux-x64`. Diagnose shadowed pins with `mise which <tool>`,
`<tool> --version`, and `mise run doctor`. `sccache` is dev-only in
`mise.toml [env]`, never `.cargo/config.toml` (keeps `deploy/update.sh` mise-free).

- `mise run server`: Trunk + axum at http://localhost:3000; development-only
  auth bypass uses `FLASHER_USER`.
- `mise run fmt`: format both workspaces.
- **`mise run gate`: required green before PR/merge for app changes.**
  Fail-fast `fmt --check` in `web-gate` (then wasm/ssr clippy + nextest,
  Trunk, wasm budget) and `rust-gate` (`fmt --check`, both workspaces'
  machete/deny, `mutants-check`, script tests, root clippy `-D warnings`/
  nextest), then `e2e`. Latest log: `test-output/gate-latest.log`.
  `scripts/pre-commit` runs only fast `fmt` + `mutants-check` (~1 s;
  docs-only skips), so `git commit` never double-gates — run `mise run
  gate` explicitly.
- `mise run e2e [-- <nextest args>]`: browser tests with prebuilt server;
  `mise run screenshots`: desktop/mobile PNGs; `mise run lighthouse`: page audits.
- `mise run console-check`: `console_hygiene_*` only — fresh Trunk build,
  zero console errors/warnings/exceptions (CDP barrier).
- `mise run mutants <crate> [FILE]`: root run (clean tree or explicit
  `MUTANTS_ALLOW_DIRTY=1`); `mutants-all`: root sweep; `mutants-web [FILE]`:
  frontend ssr; `mutants-check`: exclusion regexes must match.
- `mise run reap-targets` audits stale artifacts (`-- --apply` reclaims).

## Testing doctrine — non-negotiable

1. **The real web app in Chromium, clicked like a user, is the ONLY valid public
   UI test surface.** Tests in `crates/flasher-e2e/tests/` are
   `#[ignore = "browser"]`, use CDP, seed via `flasher_store` (never the API),
   and may white-box assert through the db. Each has a fresh db/browser profile,
   is parallel-safe, and uses state waits — never sleeps/retries. Passkey
   ceremonies use a CDP virtual authenticator.
2. The HTTP API is internal: **no new API behavior tests** beyond narrow
   low-level contract/smoke checks. `crates/flasher-server/tests/` holds only
   `health.rs`, `auth_negative.rs`, `auth.rs`, `cache_headers.rs`,
   `sigterm.rs`, `autosave.rs`, `groom.rs`, and `rating.rs`; Chromium e2e
   remains the sole public UI test surface. The sole API-security exception is
   auth negative paths in `auth_negative.rs`.
3. Use `insta` for importer/migration goldens and host ssr tests for
   markup/routes. Vertical slices only: core + internal API + UI + browser
   e2e together, never backend without its user-facing test surface.
4. **Mutation testing is mandatory after writing tests**, even for small changes.
   Run the targeted root/web task. Every survivor exposes a missing test, dead
   code, or harness gap; never dismiss it unread or disable it. Every mutant ends
   CAUGHT, UNVIABLE, deleted/simplified, or genuinely documented. Read
   `docs/workflows/mutation-triage.md` before runs/registry edits.
5. **After any UI or feature change**, regenerate and READ desktop/mobile PNGs;
   visible breakage is breakage. Run `mise run lighthouse` after every UI/feature
   change; it must keep performance ≥88 and accessibility/best-practices/SEO 100.

## Review and delivery — non-negotiable

After each feature/phase, use the orchestration platform for a fresh, read-only
review with **zero inherited context**. Prefer a reviewer model different from
the implementor; use capable cheaper models for mechanical slices and the
strongest for the full review/hard findings. Supply ONLY `docs/spec.md`, lean
`docs/plan.html`, code pointers, and integrity rules — no narrative, known
deviations, hints, parent history, or expected outcome.

The reviewer must drive the app in a browser (scratch e2e allowed, tree
unchanged), judge UX/latency, and report severities/locations. Fix valid
blocker/major findings in one batch; record deferred minors in
`docs/plan.html`; at most one focused re-check when behavior/invariants
change; cap fix rounds at 2. Never skip review or mutation because "small".

For a feature: read this file + lean `docs/plan.html`, mark work in progress,
implement the vertical slice, then follow `docs/workflows/delivery.md` for
checks, CV/Lighthouse, review, PR, and deploy. Finish with a concise done entry.
Never bypass the pre-commit hook or skip required verification. Merge only with
`gh pr merge <n> --squash --delete-branch`.

## Code, data, and security invariants

- `unsafe_code = "forbid"`; clippy all + pedantic; `unwrap_used`, `expect_used`,
  and `panic` are warnings **even in tests**; `.cargo/config.toml` makes warnings
  errors. Fallible tests return `Result` and use `?`.
- Lean, proven dependencies: `default-features = false` where sensible, never
  `features = ["full"]`; justified exact pins for wasm-ABI-sensitive crates.
  Machete/deny stay green in both workspaces. No router, state manager, CSS
  framework, or npm dependency.
- Timestamps are i64 epoch millis; JSON is snake_case. No defensive
  `#[serde(default)]`: schema drift fails loudly and migrations handle stored data.
- The ONE sanctioned `inner_html` is `pulldown-cmark` → `ammonia` in the markdown
  pipeline. Never add another `inner_html` or post-sanitization HTML injection.
- Single-user production: sessionless registration exists only with ZERO
  passkeys, including the finish-time re-check. **`FLASHER_USER` must never be
  set in production.** Preserve cookie, session-expiry, step-up, ownership, and
  last-passkey guards.
- Baseline `0005_current_schema_baseline.sql` is immutable;
  `0006_target_scoped_drafts.sql` follows it. Squash accepts only complete,
  current-schema `0001`–`0004` history, records 0005, and removes old rows;
  older/unknown histories fail loudly. Append future migrations after 0006;
  verify production/local schemas before a squash/schema release.
- In scripts invoke Trunk as `env -u NO_COLOR trunk build`.
- Never commit `flasher.db`, `backups/`, or `mutants.out*` (all gitignored).
- Operational hygiene: every recurring process/tool needs measured benefit,
  recurring cost, and a retirement criterion; working plans/experiment logs
  belong in issues/threads, not repo history.

## Deployment

Push, then run `deploy/build-artifact.sh --ship` on a development machine:
build → preflight → ship → `update.sh` install → restart → health check.
`--ship` refuses a dirty tree; `--check` preflights without upload. BOTH binaries
must pass soname, ELF arch/ABI, and glibc checks. Production stays
toolchain-free; the updater retains the prior release and rolls back on
failed health check (`sudo /opt/flasher/update.sh --artifact <file>`).
No-argument source builds are fallback-only, never normal deployment.
See `deploy/DEPLOY.md`.

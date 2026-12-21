# Playbook: Verification, Review, PR, and Delivery

Read before finishing code, running the gate, opening a PR, or deploying.
Binding rules live in `AGENTS.md`; this is the procedure.

## Focused checks and pre-gate

1. Run `mise run fmt`. Fallible tests return `Result`/`?`: no unwrap/expect/panic.
2. Run focused browser coverage, e.g. `mise run e2e -- --test 04_groom <filter>`.
   Use state waits; leave no scratch files/state. For UI changes also run
   `mise run console-check` (`console_hygiene_*` only: fresh Trunk build,
   zero console errors/warnings/exceptions via the CDP barrier).
3. Run `mise run mutants <crate> [FILE]` or `mise run mutants-web [FILE]` and
   triage per [mutation-triage.md](mutation-triage.md). After registry edits or
   nearby line shifts, run `mise run mutants-check`.
4. Run `mise run gate` explicitly: web, rust, and browser e2e must pass before
   PR/merge for app changes. Inspect `test-output/gate-latest.log`; use
   `mise run doctor` for tool issues. The `scripts/pre-commit` hook runs only
   fast `fmt` + `mutants-check` (~1 s; docs-only skips), so `git commit` never
   double-gates. For non-app changes (e.g. shell scripts, docs), run checks
   proportional to blast radius plus the independent review below instead of
   the full gate.

## Visual and performance verification

For every UI edit, run `mise run screenshots` and READ affected desktop/mobile
PNGs for layout, overflow, contrast, focus, content, and navigation. Iterate on
visible breakage. After every UI/feature change, run `mise run lighthouse` on
every page: performance ≥88; accessibility, best practices, SEO 100. Substantiate regressions.

## Unprimed adversarial review

1. Start a fresh, read-only, zero-parent-history reviewer through the
   orchestration platform, preferably a different model. Economical models may
   review mechanical slices; the strongest owns the full review/hard findings.
2. Supply only `AGENTS.md`, `docs/spec.md`, lean `docs/plan.html`, candidate
   pointers, and integrity rules — no reasoning, deviations, hints, or expectations.
3. Require behavioral browser testing (scratch e2e allowed; tree unchanged), UX
   and latency judgment, and severity-ranked findings with locations/results.
4. Batch valid blocker/major fixes; record deferred minors in the lean plan.
   Allow one focused re-check when behavior/invariants change; cap fix rounds at
   2 and escalate remaining blockers. Report reviewer link and exact checks.

## Commit, PR, and deploy

Mark the lean plan done in one/two lines; older detail belongs in the archive.
For app changes, commit/PR only with a green explicit `mise run gate`
(pre-commit itself runs only fast `fmt` + `mutants-check`); never bypass the
pre-commit hook or skip required verification, and never commit `flasher.db`,
`backups/`, or `mutants.out*`. Merge with
`gh pr merge <n> --squash --delete-branch`.

Push, then run `deploy/build-artifact.sh --ship` on a development machine:
build → preflight → ship → `update.sh --artifact` → restart → health check.
`--ship` requires a clean tree; `--check` does not upload. Both binaries must
pass soname, ELF arch/ABI, and glibc checks. The updater retains the prior
release and rolls back on health failure; production has no toolchain.
No-argument `update.sh` source builds are fallback-only on a toolchain-equipped
host. Follow `deploy/DEPLOY.md`; never set `FLASHER_USER` in production.

# Playbook: Mutation Testing and Survivor Triage

Read before mutation runs or editing `.cargo/mutants.toml` or
`frontends/leptos/.cargo/mutants.toml`. Mutants expose missing tests, dead code,
and missing test surfaces — not merely line coverage.

## Commands

- `mise run mutants <crate> [FILE]`: one root-workspace crate, optionally one
  source file or glob. Both `src/...` and `crates/<crate>/src/...` work
  (`scripts/resolve-mutants-file` normalizes to workspace-root-relative).
- `mise run mutants-web [FILE]`: detached Leptos workspace, host-target ssr
  build only. Both `src/...` and `frontends/leptos/src/...` work
  (normalized to package-relative). Browser behavior still belongs in
  `crates/flasher-e2e`.
- Unmatched paths fail closed: the resolver validates against
  `cargo mutants --list-files` and exits non-zero on typos, cross-crate
  paths, or zero-match globs instead of a silent zero-mutant pass.
- `mise run mutants-all`: full root-workspace sweep (slow, memory-capped).
- `mise run mutants-check`: verify every `exclude_re` still matches a listed
  mutant in both registries; also runs in `rust-gate`.

Runs require a clean tree; `MUTANTS_ALLOW_DIRTY=1` is explicit scratch opt-in,
not permission to ignore results. Run the relevant targeted task after tests,
even for small changes.

## Strict survivor triage

Read and classify **every** survivor on its merits. Never call one trivial
unread, weaken a test, or disable mutation to make it disappear.

1. **CAUGHT (default):** test the changed behavior at the highest real public
   boundary: click the real app in `crates/flasher-e2e` for UI/frontend/server;
   public functions for pure core; real SQLite for store/migration. Auth security
   negatives may use `auth_negative.rs`; otherwise no API behavior tests.
2. **DELETED / SIMPLIFIED:** check real call chains first. If no caller can
   observe the survivor, delete dead/over-general code rather than inventing a
   white-box test.
3. **HARNESS GAP:** identify the missing real-life scenario. Use browser coverage
   when only a DOM/browser can observe it; never manufacture SSR tests for CSR stubs.
4. **UNVIABLE:** record mutants that cannot compile/build for wasm as unviable.
5. **DOCUMENTED:** exclude only a genuine equivalent, e2e-pinned browser-only
   mutant, or structural no-op. Rarely, a code comment may justify deliberately
   uncovered behavior. Every mutant ends CAUGHT, UNVIABLE, deleted/simplified,
   or substantively documented.

## Exclusion-registry policy

- Use `.cargo/mutants.toml` for root and the frontend's corresponding file.
- Never mask an observable survivor for a clean run. Browser-only exclusions
  require e2e coverage; equivalent exclusions require proof, not "hard to test".
- Put a present-tense justification above each `exclude_re`. Prefer function-scoped
  regexes; use exact line anchors only to keep covered siblings eligible.
- Keep run logs/issue archaeology in git/issues, not the registry. Test helpers
  are not production coverage.
- Re-run `mise run mutants-check` after registry edits or nearby line shifts.
  Report the targeted result and every survivor's fate at delivery.

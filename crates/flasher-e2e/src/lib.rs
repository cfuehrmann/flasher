//! Browser end-to-end test harness for Flasher.
//!
//! Each test owns a [`TestHarness`]:
//! - the real `flasher` server binary (`target/debug/flasher`, built on
//!   demand) listening on an ephemeral port, serving the
//!   production `frontends/leptos/dist` bundle, with its **own fresh
//!   `SQLite` database** in a per-test tempdir (`FLASHER_DB`,
//!   `FLASHER_USER` = [`E2E_USER`]),
//! - a headless Chromium instance driven over CDP via
//!   [`chromiumoxide::Browser`], with a per-test `--user-data-dir`
//!   (a unique [`TempDir`]) so concurrent tests never fight over
//!   Chromium's `SingletonLock`,
//! - a [`Page`] already navigated to `/`.
//!
//! [`TestHarness::start`] runs the server in dev-bypass mode
//! (`FLASHER_USER` set, no auth UI, origin `http://127.0.0.1:<port>`).
//! [`TestHarness::start_with_auth`] runs it in passkey auth mode
//! (`FLASHER_USER` unset) on `http://localhost:<port>` — `WebAuthn`
//! requires a registrable-domain origin matching the relying-party
//! config. Pair it with [`TestHarness::add_virtual_authenticator`],
//! which drives the raw `WebAuthn.*` CDP commands (ctap2 internal
//! authenticator, user verification always succeeding, automatic
//! presence simulation) so ceremonies complete without hardware.
//!
//! `Drop` kills the server subprocess; the browser child is killed via
//! chromiumoxide's `kill_on_drop`, and the tempdirs clean up after it.
//!
//! # Seeding and white-box assertions
//!
//! Driving the app happens exclusively through the browser, but tests may
//! prepare and verify database state directly:
//!
//! - [`TestHarness::seed_store`] opens a second [`flasher_store::Store`]
//!   connection to the test's database (`SQLite` WAL mode allows this
//!   while the server holds its own connection). Use it to insert users
//!   and cards with exact `next_time` values. The server reads through
//!   SQL per request and caches nothing, so seeding is safe at any point,
//!   though seeding *before* the first request is recommended.
//! - [`TestHarness::db_path`] exposes the database file for raw SQL
//!   assertions after browser-driven actions.
//!
//! The user [`E2E_USER`] already exists (the server upserts it at
//! startup); look up its id via `Store::get_user_by_name`.
//!
//! # Running
//!
//! Tests in `tests/*.rs` are individually marked `#[ignore = "browser"]`
//! so the workspace `cargo test` / `cargo nextest run` (run by
//! `mise run rust-gate`) compiles them but never launches a browser. The
//! full `mise run gate` runs them via `mise run e2e` at the end. Run the
//! suite manually with:
//!
//! ```sh
//! mise run e2e          # all browser tests via nextest --run-ignored ignored-only
//! mise run screenshots  # only the 02_screenshots capture test
//! ```
//!
//! # Parallel safety
//!
//! Every test binds its own ephemeral port and its own Chromium profile
//! dir, and nextest runs each test in its own process, so the suite is
//! safe under any `--test-threads` count.
//!
//! # Doctrine
//!
//! The web app — real browser, real clicks — is the only valid public
//! test surface. E2e tests must exercise the app the way a user does
//! ([`TestHarness::click`], [`TestHarness::type_into`], navigation, DOM
//! assertions). Do not call the HTTP API to drive or assert behavior;
//! the API is internal.

// Internal test harness: the pedantic doc and cast lints add no value
// here (same reasoning as the proven harness this is modeled on).
#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
use chromiumoxide::cdp::browser_protocol::log::EventEntryAdded;
use chromiumoxide::cdp::browser_protocol::page::EventLifecycleEvent;
use chromiumoxide::cdp::js_protocol::runtime::{
    EventConsoleApiCalled, EventExceptionThrown, RemoteObject,
};
use chromiumoxide::page::{Page, ScreenshotParams};
use futures::{FutureExt, StreamExt};
use tempfile::TempDir;
use thiserror::Error;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Default timeout for the `wait_*` helpers. Generous on purpose: the
/// wasm bundle has to download and boot before anything renders.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

/// The username the harness passes to the server via `FLASHER_USER`.
/// The server upserts this user at startup; look up its id via
/// `Store::get_user_by_name(E2E_USER)`.
pub const E2E_USER: &str = "e2e";

/// Marker evaluated by [`TestHarness::console_barrier`]; intercepted
/// by the collector (never stored) to fence earlier events. Adapted
/// from the Prepper harness (`crates/prepper-e2e/src/lib.rs`, issue
/// #148 Phase 2).
const CONSOLE_BARRIER: &str = "__flasher_e2e_console_barrier__";

/// Errors surfaced by the harness. Every public method returns
/// [`Result`]; tests use `?` and never unwrap.
#[derive(Debug, Error)]
pub enum Error {
    /// The Leptos bundle has not been built. Tests refuse to invoke
    /// trunk themselves; the message points at `mise run build`.
    #[error(
        "frontend bundle not found at {0}; build it first with `mise run build` \
         (tests never run trunk themselves)"
    )]
    DistMissing(PathBuf),
    /// Sources under `frontends/leptos` are newer than the bundle, so
    /// the tests would exercise a stale frontend. Tests refuse to invoke
    /// trunk themselves; the message points at `mise run build`.
    #[error(
        "frontend bundle at {0} is stale (sources are newer); rebuild it with `mise run build` \
         (tests never run trunk themselves)"
    )]
    DistStale(PathBuf),
    /// `cargo build -p flasher-server` failed while ensuring the binary.
    #[error("`cargo build -p flasher-server` failed with {0}")]
    ServerBuildFailed(std::process::ExitStatus),
    /// The build reported success but the binary is still missing.
    #[error("flasher server binary not found at {0} even after a successful build")]
    ServerBinaryMissing(PathBuf),
    /// The server never answered `GET /api/health` with 200 in time.
    #[error("flasher server at {url} did not become healthy within {timeout:?}")]
    HealthTimeout {
        /// Base URL that was polled.
        url: String,
        /// Deadline that elapsed.
        timeout: Duration,
    },
    /// No directory containing both `mise.toml` and `Cargo.toml` was
    /// found walking up from `CARGO_MANIFEST_DIR`.
    #[error("no repo root (mise.toml + Cargo.toml) found above {0}")]
    RepoRootNotFound(PathBuf),
    /// A `wait_for_text` deadline elapsed.
    #[error(
        "timed out waiting for text {needle:?} in selector {selector:?}; \
         last content: {last:?}"
    )]
    WaitForText {
        /// CSS selector that was polled.
        selector: String,
        /// Substring that never appeared.
        needle: String,
        /// Last observed text content, if the element existed.
        last: Option<String>,
    },
    /// A `wait_for_value` deadline elapsed.
    #[error(
        "timed out waiting for value {expected:?} in selector {selector:?}; \
         last value: {last:?}"
    )]
    WaitForValue {
        /// CSS selector that was polled.
        selector: String,
        /// Value that never appeared.
        expected: String,
        /// Last observed value, if the element existed.
        last: Option<String>,
    },
    /// `querySelector` found no element.
    #[error("element not found: {0}")]
    ElementNotFound(String),
    /// Free-form failure (config build errors, test assertions).
    #[error("{0}")]
    Message(String),
    /// I/O failure (spawn, screenshot write, port probe).
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Health-probe HTTP failure.
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
    /// CDP / chromiumoxide failure.
    #[error(transparent)]
    Cdp(#[from] chromiumoxide::error::CdpError),
}

/// Harness result type.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Build a free-form error (used by tests for plain assertions).
    pub fn message(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }
}

/// A console message or uncaught runtime error observed in the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleMessage {
    /// `error`, `warning`, `info`, `log`, `debug`, `assert`, or
    /// `exception` for an uncaught runtime error.
    pub level: String,
    /// Rendered message text.
    pub text: String,
    /// Source location (`url:line`) when the browser reported one.
    pub location: Option<String>,
    /// CDP log source: `network` for a failed resource load, `console`
    /// for `console.*` calls, `exception` for an uncaught runtime error.
    /// Only `network` lines can be tolerated
    /// (`assert_no_console_problems_allowing`), because Chromium logs
    /// those for every 4xx/5xx response the app handles.
    pub source: String,
}

impl ConsoleMessage {
    /// True for browser-reported errors: `console.error`, failed
    /// `console.assert` and uncaught exceptions.
    pub fn is_error(&self) -> bool {
        matches!(self.level.as_str(), "error" | "assert" | "exception")
    }

    /// True for `console.warn` output (including framework diagnostics).
    pub fn is_warning(&self) -> bool {
        self.level == "warning"
    }

    /// True for anything the app must not put in the console: errors,
    /// uncaught exceptions and warnings. Informational output (`log`,
    /// `info`, `debug`) is not a problem.
    pub fn is_problem(&self) -> bool {
        self.is_error() || self.is_warning()
    }
}

/// Pure classifier behind
/// [`TestHarness::assert_no_console_problems_allowing`]: returns the
/// problems in `messages`, excusing a problem only when its source is
/// `network` and its text contains a non-empty explicitly allowed
/// substring. An empty allow pattern never excuses anything: every
/// string contains `""`, so it would silently silence all network
/// errors.
pub fn console_problems(
    messages: &[ConsoleMessage],
    allowed_network_substrings: &[&str],
) -> Vec<ConsoleMessage> {
    messages
        .iter()
        .filter(|message| message.is_problem())
        .filter(|message| {
            !(message.source == "network"
                && allowed_network_substrings
                    .iter()
                    .any(|allow| !allow.is_empty() && message.text.contains(allow)))
        })
        .cloned()
        .collect()
}

/// One-test fixture: real `flasher` server subprocess + headless
/// Chromium page. Construct with [`TestHarness::start`]; drop tears
/// everything down.
pub struct TestHarness {
    /// Page already at `/`.
    pub page: Page,
    /// `http://127.0.0.1:<port>` of the spawned server.
    pub base_url: String,
    /// Repo root the harness resolved (parent of `test-output/`).
    repo_root: PathBuf,
    /// Flasher server child. Killed in `Drop`.
    server_child: Option<Child>,
    /// chromiumoxide handler driver. Aborted in `Drop`.
    handler_task: Option<JoinHandle<()>>,
    /// Browser handle; chromiumoxide sets `kill_on_drop` on the
    /// Chromium child, so dropping this field kills the browser.
    _browser: Browser,
    /// Per-test Chromium `--user-data-dir`. Declared after `_browser`
    /// so it drops last (Chromium first, then its profile dir). The
    /// unique profile per test is what makes the suite parallel-safe:
    /// without it every instance shares `$TMPDIR/chromiumoxide-runner`
    /// and a second concurrent launch aborts on `SingletonLock`.
    _profile_dir: TempDir,
    /// Per-test database tempdir holding `flasher.db`. Declared last so
    /// it drops after the server child (killed in `Drop`) released the
    /// database files.
    db_dir: TempDir,
    /// Every console message and uncaught exception the page has
    /// emitted, collected from before the first navigation.
    console_messages: Arc<Mutex<Vec<ConsoleMessage>>>,
    /// Set by the single collector task once the barrier sentinel has
    /// been seen *and* every earlier exception/log event has been
    /// drained into `console_messages`; read by `console_barrier`.
    console_barrier_seen: Arc<AtomicBool>,
    /// Notified by the collector task together with setting
    /// `console_barrier_seen`, so `console_barrier` waits without
    /// polling.
    console_barrier_notify: Arc<Notify>,
    /// The single collector task feeding `console_messages` (all three
    /// CDP streams in one `select!`); aborted in `Drop`.
    console_task: Option<JoinHandle<()>>,
}

impl TestHarness {
    /// Spawn the server on an ephemeral port with a fresh per-test
    /// database, wait for health, launch headless Chromium with a fresh
    /// profile, and open `/`.
    pub async fn start() -> Result<Self> {
        Self::start_inner(Mode::DevBypass).await
    }

    /// Like [`Self::start`] but starts the server in passkey auth mode
    /// (`FLASHER_USER` unset): every `/api/*` route except `health` and
    /// `auth/*` requires a session. The browser talks to
    /// `http://localhost:<port>` (not 127.0.0.1) because `WebAuthn`
    /// requires the origin to match the relying-party configuration
    /// (`FLASHER_ORIGIN`/`FLASHER_RP_ID`, both `localhost`).
    pub async fn start_with_auth() -> Result<Self> {
        Self::start_inner(Mode::PasskeyAuth).await
    }

    /// Shared body of [`Self::start`] and [`Self::start_with_auth`].
    async fn start_inner(mode: Mode) -> Result<Self> {
        let repo_root = repo_root()?;
        let dist = dist_dir(&repo_root)?;
        let bin = ensure_server_binary(&repo_root)?;
        let port = pick_free_port()?;
        let host = match mode {
            Mode::DevBypass => "127.0.0.1",
            // WebAuthn: origin and rp id must be a registrable domain —
            // `localhost`, not an IP literal (Chromium rejects IP rpIds).
            Mode::PasskeyAuth => "localhost",
        };
        let base_url = format!("http://{host}:{port}");
        let db_dir = TempDir::new()?;
        let db_path = db_dir.path().join("flasher.db");

        // RAII guard: any `?` below (browser launch, page creation,
        // console capture, first navigation) drops the guard, which
        // kills/reaps the server child and aborts any spawned task
        // instead of leaking a live server on `port`. On success the
        // fields are `take`n into the harness, leaving the guard a
        // no-op.
        let mut startup = StartupGuard {
            server_child: Some(
                spawn_server(&bin, &repo_root, &dist, port, &base_url, &db_path, mode).await?,
            ),
            handler_task: None,
            console_task: None,
        };
        let (browser, handler_task, profile_dir) = launch_browser().await?;
        startup.handler_task = Some(handler_task);
        // Open at about:blank first and navigate afterwards (Prepper
        // pattern): creating the page directly on the app URL makes
        // chromiumoxide wait for the main frame's `load` lifecycle,
        // which the app's History API writes can clear, so the wait
        // never completes. It also lets console capture be enabled
        // before the first navigation.
        let page = browser.new_page("about:blank").await.map_err(Error::Cdp)?;
        // Chromium's headless default CSS viewport is narrower than the
        // window size above. Keep the harness's baseline on the desktop
        // layout; tests that cover responsive layouts set their viewport
        // explicitly.
        page.execute(SetDeviceMetricsOverrideParams::new(1280, 800, 1.0, false))
            .await
            .map_err(Error::Cdp)?;
        let console_messages = Arc::new(Mutex::new(Vec::new()));
        let console_barrier_seen = Arc::new(AtomicBool::new(false));
        let console_barrier_notify = Arc::new(Notify::new());
        startup.console_task = Some(
            capture_console(
                &page,
                &console_messages,
                &console_barrier_seen,
                &console_barrier_notify,
            )
            .await?,
        );
        navigate(&page, &format!("{base_url}/")).await?;
        let harness = Self {
            page,
            base_url,
            repo_root,
            server_child: startup.server_child.take(),
            handler_task: startup.handler_task.take(),
            _browser: browser,
            _profile_dir: profile_dir,
            db_dir,
            console_messages,
            console_barrier_seen,
            console_barrier_notify,
            console_task: startup.console_task.take(),
        };
        // The startup page runs against the empty database and fetches the
        // (empty) labels list. Let that boot settle before returning so a
        // test's seeding cannot overlap it and get persisted as a partial
        // first-usage label selection in `localStorage`.
        if matches!(mode, Mode::DevBypass) {
            harness
                .wait_for_selector("#quiz-done", DEFAULT_TIMEOUT)
                .await?;
        }
        Ok(harness)
    }

    /// Enables the `WebAuthn` CDP domain and adds a virtual authenticator
    /// (ctap2, internal transport, resident keys, user verification
    /// always succeeding) so passkey ceremonies complete without
    /// hardware. Automatic presence simulation is switched on: without
    /// it the ceremony stalls waiting for a human "touch". Returns the
    /// `authenticatorId`.
    ///
    /// chromiumoxide does not wrap the `WebAuthn` domain, so the
    /// commands go out as raw CDP ([`RawCdpCommand`]).
    pub async fn add_virtual_authenticator(&self) -> Result<String> {
        self.raw_cdp("WebAuthn.enable", serde_json::json!({}))
            .await?;
        let result = self
            .raw_cdp(
                "WebAuthn.addVirtualAuthenticator",
                serde_json::json!({
                    "options": {
                        "protocol": "ctap2",
                        "transport": "internal",
                        "hasResidentKey": true,
                        "hasUserVerification": true,
                        "isUserVerified": true,
                    }
                }),
            )
            .await?;
        let id = result
            .get("authenticatorId")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                Error::message(format!(
                    "WebAuthn.addVirtualAuthenticator returned no authenticatorId: {result}"
                ))
            })?
            .to_owned();
        self.raw_cdp(
            "WebAuthn.setAutomaticPresenceSimulation",
            serde_json::json!({ "authenticatorId": id, "enabled": true }),
        )
        .await?;
        Ok(id)
    }

    /// Every console message and uncaught exception seen so far, in
    /// arrival order. Call [`Self::console_barrier`] first if the
    /// check must include everything emitted up to a particular
    /// interaction.
    pub fn console_messages(&self) -> Vec<ConsoleMessage> {
        self.console_messages
            .lock()
            .map_or_default(|messages| messages.clone())
    }

    /// Wait until every console event emitted before this call has
    /// been collected: evaluates a sentinel `console.debug` and waits
    /// (via [`Notify`], no polling) for the single collector task to
    /// see it. Chromiumoxide's handler dispatches CDP events into
    /// each stream's channel in wire order, and the collector drains
    /// every immediately-ready exception/log event before signalling
    /// the sentinel, so once this returns, any earlier exception or
    /// log entry is already in [`Self::console_messages`] — zero
    /// arbitrary sleeps.
    pub async fn console_barrier(&self) -> Result<()> {
        self.console_barrier_seen.store(false, Ordering::SeqCst);
        self.page
            .evaluate(format!("console.debug({})", json_str(CONSOLE_BARRIER)))
            .await
            .map_err(Error::Cdp)?;
        let deadline = Instant::now() + DEFAULT_TIMEOUT;
        loop {
            // Register for the notification *before* checking the
            // flag: `notify_waiters` stores no permit, so a notify
            // racing the check must either wake this registration or
            // be caught by the flag check below.
            let notified = self.console_barrier_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.console_barrier_seen.load(Ordering::SeqCst) {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::message(
                    "console barrier sentinel never arrived".to_owned(),
                ));
            }
            let _ = tokio::time::timeout(remaining, notified.as_mut()).await;
        }
    }

    /// Assert the page logged no errors and no warnings during the
    /// interactions so far (after a [`Self::console_barrier`]).
    pub async fn assert_no_console_problems(&self) -> Result<()> {
        self.assert_no_console_problems_allowing(&[]).await
    }

    /// [`Self::assert_no_console_problems`] with tolerated browser
    /// network logs: a problem is excused only when its source is
    /// `network` and its text contains an allowed substring. Use it
    /// only for an HTTP error status a test deliberately triggers:
    /// Chromium logs "Failed to load resource" for every 4xx/5xx
    /// response, which is not app logging, while any app-emitted
    /// message in the same flow still fails the test.
    pub async fn assert_no_console_problems_allowing(
        &self,
        allowed_network_substrings: &[&str],
    ) -> Result<()> {
        self.console_barrier().await?;
        let problems = console_problems(&self.console_messages(), allowed_network_substrings);
        if problems.is_empty() {
            return Ok(());
        }
        let rendered = problems
            .iter()
            .map(|message| {
                let location = message
                    .location
                    .as_deref()
                    .map_or_default(|location| format!(" ({location})"));
                format!("[{}] {}{location}", message.level, message.text)
            })
            .collect::<Vec<_>>()
            .join("\n");
        Err(Error::message(format!(
            "browser console problems:\n{rendered}"
        )))
    }

    /// Value of the `__Host-session` cookie, read via the CDP
    /// `Storage.getCookies` domain (the cookie is `HttpOnly`, so
    /// `document.cookie` cannot see it). `None` when no session cookie
    /// is set. Tests use it to identify the live session server-side —
    /// e.g. to delete it via `Store::delete_session` and simulate a
    /// mid-session expiry.
    pub async fn session_token(&self) -> Result<Option<String>> {
        let result = self
            .raw_cdp("Storage.getCookies", serde_json::json!({}))
            .await?;
        let token = result
            .get("cookies")
            .and_then(serde_json::Value::as_array)
            .and_then(|cookies| {
                cookies.iter().find_map(|cookie| {
                    if cookie.get("name").and_then(serde_json::Value::as_str)
                        == Some("__Host-session")
                    {
                        cookie
                            .get("value")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    } else {
                        None
                    }
                })
            });
        Ok(token)
    }

    /// Removes a virtual authenticator added by
    /// [`Self::add_virtual_authenticator`]. Needed for the
    /// add-a-second-passkey flow: an authenticator that already holds a
    /// credential listed in `excludeCredentials` refuses `create()`, so
    /// the second passkey must be made on a fresh authenticator.
    pub async fn remove_virtual_authenticator(&self, authenticator_id: &str) -> Result<()> {
        self.raw_cdp(
            "WebAuthn.removeVirtualAuthenticator",
            serde_json::json!({ "authenticatorId": authenticator_id }),
        )
        .await?;
        Ok(())
    }

    /// Sends a raw CDP command on the page's session and returns the
    /// result JSON. For domains chromiumoxide does not model.
    async fn raw_cdp(
        &self,
        method: &'static str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let response = self
            .page
            .execute(RawCdpCommand { method, params })
            .await
            .map_err(Error::Cdp)?;
        Ok(response.result)
    }

    /// Path of this test's `SQLite` database file. Use for white-box
    /// assertions of the final state after browser-driven actions (or
    /// via [`Self::seed_store`]).
    pub fn db_path(&self) -> PathBuf {
        self.db_dir.path().join("flasher.db")
    }

    /// Opens a second [`flasher_store::Store`] connection to this test's
    /// database for seeding (exact `next_time` values, extra cards, ...)
    /// and white-box verification. `SQLite` WAL mode allows the second
    /// connection while the server holds its own; the server reads
    /// through SQL per request and caches nothing, so seeded rows are
    /// visible immediately.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened.
    pub async fn seed_store(
        &self,
    ) -> std::result::Result<flasher_store::Store, flasher_store::Error> {
        flasher_store::Store::connect(self.db_path()).await
    }

    /// Navigate the page to `path` (joined onto [`Self::base_url`]).
    pub async fn goto(&self, path: &str) -> Result<()> {
        let url = format!("{}{}", self.base_url, path);
        if path == "/" {
            // `/` canonicalizes via a startup `history.replaceState`, which
            // breaks chromiumoxide's `Page.navigate` lifecycle watcher.
            navigate(&self.page, &url).await
        } else {
            self.page.goto(url).await.map_err(Error::Cdp)?;
            Ok(())
        }
    }

    /// `document.title` of the current page.
    pub async fn title(&self) -> Result<Option<String>> {
        self.page.get_title().await.map_err(Error::Cdp)
    }

    /// `document.body.innerText` — the rendered text a user sees.
    pub async fn page_text(&self) -> Result<String> {
        self.text_content("body").await
    }

    /// `textContent` of the first element matching `sel`.
    pub async fn text_content(&self, sel: &str) -> Result<String> {
        let v: Option<String> = self
            .page
            .evaluate(format!(
                "(() => {{ const el = document.querySelector({}); \
                  return el ? (el.textContent || '') : null; }})()",
                json_str(sel)
            ))
            .await
            .map_err(Error::Cdp)?
            .into_value()
            .map_err(|e| Error::message(format!("text_content into_value: {e}")))?;
        v.ok_or_else(|| Error::ElementNotFound(sel.to_owned()))
    }

    /// Poll `sel`'s `textContent` until it contains `needle` or the
    /// timeout elapses. Use `"body"` to search the whole rendered page.
    pub async fn wait_for_text(&self, sel: &str, needle: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut last = None;
        loop {
            if let Ok(text) = self.text_content(sel).await {
                if text.contains(needle) {
                    return Ok(());
                }
                last = Some(text);
            }
            if Instant::now() >= deadline {
                return Err(Error::WaitForText {
                    selector: sel.to_owned(),
                    needle: needle.to_owned(),
                    last,
                });
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Poll `sel`'s `value` property until it equals `expected`.
    /// Use this before asserting a prefilled/prefetched field: the DOM
    /// node can exist while the async load that fills it is still in
    /// flight.
    pub async fn wait_for_value(&self, sel: &str, expected: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let value = self
                .eval::<Option<String>>(&format!(
                    "(() => {{ const el = document.querySelector({}); \
                      return el ? el.value : null; }})()",
                    json_str(sel)
                ))
                .await
                .ok()
                .flatten();
            if value.as_deref() == Some(expected) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::WaitForValue {
                    selector: sel.to_owned(),
                    expected: expected.to_owned(),
                    last: value,
                });
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Wait for at least one element matching `sel` to be in the DOM.
    pub async fn wait_for_selector(&self, sel: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let exists: bool = self
                .page
                .evaluate(format!("!!document.querySelector({})", json_str(sel)))
                .await
                .ok()
                .and_then(|r| r.into_value().ok())
                .unwrap_or(false);
            if exists {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::ElementNotFound(sel.to_owned()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Click the first element matching `sel`, like a user would.
    pub async fn click(&self, sel: &str) -> Result<()> {
        self.wait_for_selector(sel, DEFAULT_TIMEOUT).await?;
        let el = self.page.find_element(sel).await.map_err(Error::Cdp)?;
        el.click().await.map_err(Error::Cdp)?;
        Ok(())
    }

    /// Focus the first match, clear it, and type `text` character by
    /// character so per-key event handlers fire — like a user typing.
    pub async fn type_into(&self, sel: &str, text: &str) -> Result<()> {
        self.wait_for_selector(sel, DEFAULT_TIMEOUT).await?;
        let el = self.page.find_element(sel).await.map_err(Error::Cdp)?;
        el.click().await.map_err(Error::Cdp)?;
        if !text.is_empty() {
            el.type_str(text).await.map_err(Error::Cdp)?;
        }
        Ok(())
    }

    /// Override the rendering viewport via
    /// `Emulation.setDeviceMetricsOverride` (mobile flag off).
    pub async fn set_viewport(&self, width: u32, height: u32) -> Result<()> {
        self.page
            .execute(SetDeviceMetricsOverrideParams::new(
                i64::from(width),
                i64::from(height),
                1.0,
                false,
            ))
            .await
            .map_err(Error::Cdp)?;
        Ok(())
    }

    /// Capture the current viewport as PNG into
    /// `test-output/screenshots/<name>.png` at the repo root. `name`
    /// may contain `/` to group captures per test
    /// (e.g. `screenshot("01_smoke/boot")`). Parent dirs are created.
    /// Returns the path written.
    pub async fn screenshot(&self, name: &str) -> Result<PathBuf> {
        let png = self
            .page
            .screenshot(ScreenshotParams::builder().build())
            .await
            .map_err(Error::Cdp)?;
        let path = self
            .repo_root
            .join("test-output/screenshots")
            .join(format!("{name}.png"));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &png)?;
        Ok(path)
    }

    /// Run a JS expression and deserialize the JSON result.
    pub async fn eval<T: serde::de::DeserializeOwned>(&self, expr: &str) -> Result<T> {
        let v = self
            .page
            .evaluate(expr.to_owned())
            .await
            .map_err(Error::Cdp)?
            .into_value()
            .map_err(|e| Error::message(format!("eval into_value: {e}")))?;
        Ok(v)
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        if let Some(task) = self.console_task.take() {
            task.abort();
        }
        if let Some(task) = self.handler_task.take() {
            task.abort();
        }
        if let Some(mut child) = self.server_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Server auth mode for [`TestHarness::start_inner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// `FLASHER_USER` set: every request acts as the e2e user, no
    /// sessions (how the whole pre-auth suite runs).
    DevBypass,
    /// `FLASHER_USER` unset: passkey auth, session cookie required.
    PasskeyAuth,
}

/// A raw CDP command for domains chromiumoxide does not model
/// (`WebAuthn.*`). Serializes to the params object; the response is
/// handed back as untyped JSON.
#[derive(Debug, serde::Serialize)]
struct RawCdpCommand {
    /// CDP method, e.g. `WebAuthn.addVirtualAuthenticator`.
    #[serde(skip)]
    method: &'static str,
    /// Command params, inlined as the request payload.
    #[serde(flatten)]
    params: serde_json::Value,
}

impl chromiumoxide::Method for RawCdpCommand {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        self.method.into()
    }
}

impl chromiumoxide::Command for RawCdpCommand {
    type Response = serde_json::Value;
}

/// Walk up from `CARGO_MANIFEST_DIR` to the directory that holds both
/// `mise.toml` and `Cargo.toml` — the repo root.
fn repo_root() -> Result<PathBuf> {
    let start = Path::new(env!("CARGO_MANIFEST_DIR"));
    for dir in start.ancestors() {
        if dir.join("mise.toml").is_file() && dir.join("Cargo.toml").is_file() {
            return Ok(dir.to_path_buf());
        }
    }
    Err(Error::RepoRootNotFound(start.to_path_buf()))
}

/// The Leptos bundle the server hosts. Tests never build it themselves
/// — a missing or stale bundle is a setup error pointing at
/// `mise run build`.
fn dist_dir(root: &Path) -> Result<PathBuf> {
    let dist = root.join("frontends/leptos/dist");
    let index = dist.join("index.html");
    if !index.is_file() {
        return Err(Error::DistMissing(dist));
    }
    let built = index.metadata()?.modified()?;
    if newest_source_mtime(root)?.is_some_and(|mtime| mtime > built) {
        return Err(Error::DistStale(dist));
    }
    Ok(dist)
}

/// Newest modification time of any frontend source file
/// (`frontends/leptos/src/**`, `index.html`, `Trunk.toml`,
/// `public/**`, `vendor/**`), or `None` if there are none.
fn newest_source_mtime(root: &Path) -> Result<Option<std::time::SystemTime>> {
    let base = root.join("frontends/leptos");
    let mut newest = None;
    let mut consider = |mtime: std::time::SystemTime| {
        if newest.is_none_or(|n| mtime > n) {
            newest = Some(mtime);
        }
    };
    for file in ["index.html", "Trunk.toml"] {
        let path = base.join(file);
        if path.is_file() {
            consider(path.metadata()?.modified()?);
        }
    }
    for dir in ["src", "public", "vendor"] {
        visit_files(&base.join(dir), &mut consider)?;
    }
    Ok(newest)
}

/// Calls `visit` with the modification time of every file below `dir`
/// (recursively). A missing directory is fine.
fn visit_files(dir: &Path, visit: &mut impl FnMut(std::time::SystemTime)) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            visit_files(&path, visit)?;
        } else {
            visit(path.metadata()?.modified()?);
        }
    }
    Ok(())
}

/// Resolve an explicitly configured prebuilt server binary without building.
///
/// A non-empty `configured_bin` wins and fails closed when missing. Otherwise
/// `skip_build` checks the default debug binary and fails closed when missing.
/// `Ok(None)` means neither opt-in is set, so the caller may build manually.
fn resolve_prebuilt_server_bin(
    root: &Path,
    configured_bin: Option<&str>,
    skip_build: bool,
) -> Result<Option<PathBuf>> {
    if let Some(raw) = configured_bin.map(str::trim).filter(|raw| !raw.is_empty()) {
        let configured = Path::new(raw);
        let bin = if configured.is_absolute() {
            configured.to_path_buf()
        } else {
            root.join(configured)
        };
        return if bin.is_file() {
            Ok(Some(bin))
        } else {
            Err(Error::ServerBinaryMissing(bin))
        };
    }
    if skip_build {
        let bin = root.join("target/debug/flasher");
        return if bin.is_file() {
            Ok(Some(bin))
        } else {
            Err(Error::ServerBinaryMissing(bin))
        };
    }
    Ok(None)
}

/// Absolute path of the server binary, (re)building it first. The build
/// is a no-op when fresh; running it unconditionally closes the
/// stale-binary hole where tests exercised an old server. A prebuilt
/// binary configured via `FLASHER_E2E_SERVER_BIN`, or
/// `FLASHER_E2E_SKIP_SERVER_BUILD=1`, skips the per-test build (the
/// `e2e` mise task prebuilds once and exports the absolute path).
fn ensure_server_binary(root: &Path) -> Result<PathBuf> {
    let configured = std::env::var("FLASHER_E2E_SERVER_BIN").ok();
    let skip_build = std::env::var("FLASHER_E2E_SKIP_SERVER_BUILD").is_ok_and(|value| value == "1");
    if let Some(bin) = resolve_prebuilt_server_bin(root, configured.as_deref(), skip_build)? {
        return Ok(bin);
    }
    let bin = root.join("target/debug/flasher");
    let status = Command::new("cargo")
        .args(["build", "-p", "flasher-server"])
        .current_dir(root)
        .status()?;
    if !status.success() {
        return Err(Error::ServerBuildFailed(status));
    }
    if bin.is_file() {
        Ok(bin)
    } else {
        Err(Error::ServerBinaryMissing(bin))
    }
}

fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// Spawn `flasher` with `FLASHER_PORT`/`FLASHER_DIST`/`FLASHER_DB`
/// overrides and poll `GET /api/health` until it answers 200. Kills the
/// child if the server never becomes healthy.
///
/// [`Mode::DevBypass`] also sets `FLASHER_USER` = [`E2E_USER`];
/// [`Mode::PasskeyAuth`] leaves it unset and points the `WebAuthn`
/// relying-party config (`FLASHER_RP_ID`/`FLASHER_ORIGIN`) at the
/// localhost origin the browser actually visits.
async fn spawn_server(
    bin: &Path,
    root: &Path,
    dist: &Path,
    port: u16,
    base_url: &str,
    db_path: &Path,
    mode: Mode,
) -> Result<Child> {
    let mut command = Command::new(bin);
    command
        .current_dir(root)
        .env("FLASHER_PORT", port.to_string())
        .env("FLASHER_DIST", dist)
        .env("FLASHER_DB", db_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match mode {
        Mode::DevBypass => {
            command.env("FLASHER_USER", E2E_USER);
        }
        Mode::PasskeyAuth => {
            command
                .env("FLASHER_RP_ID", "localhost")
                .env("FLASHER_ORIGIN", base_url);
        }
    }
    let mut child = command.spawn()?;

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let deadline = Instant::now() + DEFAULT_TIMEOUT;
    loop {
        if let Ok(resp) = http.get(format!("{base_url}/api/health")).send().await
            && resp.status().is_success()
        {
            return Ok(child);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::HealthTimeout {
                url: base_url.to_owned(),
                timeout: DEFAULT_TIMEOUT,
            });
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// RAII cleanup for [`TestHarness::start_inner`]: owns the server
/// child and every task spawned while the harness is being built, so
/// an early `?` kills/reaps the server and aborts the tasks instead
/// of leaking them. Fields are `take`n into the finished harness on
/// success, which makes this `Drop` a no-op.
struct StartupGuard {
    server_child: Option<Child>,
    handler_task: Option<JoinHandle<()>>,
    console_task: Option<JoinHandle<()>>,
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if let Some(task) = self.console_task.take() {
            task.abort();
        }
        if let Some(task) = self.handler_task.take() {
            task.abort();
        }
        if let Some(mut child) = self.server_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Start collecting every console message, browser log entry and
/// uncaught exception the page emits, from before its first
/// navigation. All three CDP streams are drained by ONE task
/// (`tokio::select!`): when the barrier sentinel arrives on
/// `consoleAPICalled`, chromiumoxide's handler has already pushed
/// every earlier wire event into its stream's channel (it dispatches
/// in wire order), so the collector drains all immediately-ready
/// (`now_or_never`) exception/log items before recording the
/// sentinel (`barrier_seen` + `notify_waiters`). That fences
/// `Runtime.exceptionThrown` and `Log.entryAdded` behind the barrier
/// — with separate tasks, the sentinel could be collected while an
/// earlier exception still sat unread in its own task. The task
/// runs until the harness is dropped. Adapted from the Prepper
/// harness; console calls also keep their first stack frame as
/// location when the browser reports one.
async fn capture_console(
    page: &Page,
    messages: &Arc<Mutex<Vec<ConsoleMessage>>>,
    barrier_seen: &Arc<AtomicBool>,
    barrier_notify: &Arc<Notify>,
) -> Result<JoinHandle<()>> {
    page.enable_runtime().await.map_err(Error::Cdp)?;
    page.enable_log().await.map_err(Error::Cdp)?;
    let mut console_events = page
        .event_listener::<EventConsoleApiCalled>()
        .await
        .map_err(Error::Cdp)?;
    let mut exceptions = page
        .event_listener::<EventExceptionThrown>()
        .await
        .map_err(Error::Cdp)?;
    let mut entries = page
        .event_listener::<EventEntryAdded>()
        .await
        .map_err(Error::Cdp)?;

    let sink = Arc::clone(messages);
    let seen = Arc::clone(barrier_seen);
    let notify = Arc::clone(barrier_notify);
    Ok(tokio::spawn(async move {
        let mut console_open = true;
        let mut exceptions_open = true;
        let mut entries_open = true;
        loop {
            if !console_open && !exceptions_open && !entries_open {
                break;
            }
            tokio::select! {
                biased;
                event = console_events.next(), if console_open => {
                    match event {
                        None => console_open = false,
                        Some(event) => {
                            let message = console_api_message(&event);
                            if message.text == CONSOLE_BARRIER {
                                // Fence: every exception/log event
                                // emitted before the sentinel is
                                // already queued in its channel.
                                // Drain all of them NOW, before
                                // recording the sentinel arrival.
                                while exceptions_open {
                                    match exceptions.next().now_or_never() {
                                        Some(Some(event)) => push_console_message(
                                            &sink,
                                            exception_message(&event),
                                        ),
                                        Some(None) => {
                                            exceptions_open = false;
                                        }
                                        None => break,
                                    }
                                }
                                while entries_open {
                                    match entries.next().now_or_never() {
                                        Some(Some(event)) => push_console_message(
                                            &sink,
                                            entry_message(&event),
                                        ),
                                        Some(None) => {
                                            entries_open = false;
                                        }
                                        None => break,
                                    }
                                }
                                seen.store(true, Ordering::SeqCst);
                                notify.notify_waiters();
                            } else {
                                push_console_message(&sink, message);
                            }
                        }
                    }
                }
                event = exceptions.next(), if exceptions_open => {
                    match event {
                        None => exceptions_open = false,
                        Some(event) => {
                            push_console_message(&sink, exception_message(&event));
                        }
                    }
                }
                event = entries.next(), if entries_open => {
                    match event {
                        None => entries_open = false,
                        Some(event) => push_console_message(&sink, entry_message(&event)),
                    }
                }
            }
        }
    }))
}

fn console_api_message(event: &EventConsoleApiCalled) -> ConsoleMessage {
    let text = event
        .args
        .iter()
        .map(remote_object_text)
        .collect::<Vec<_>>()
        .join(" ");
    let location = event.stack_trace.as_ref().and_then(|trace| {
        trace
            .call_frames
            .first()
            .map(|frame| format!("{}:{}", frame.url, frame.line_number + 1))
    });
    ConsoleMessage {
        level: event.r#type.as_ref().to_owned(),
        text,
        location,
        source: "console".to_owned(),
    }
}

fn exception_message(event: &EventExceptionThrown) -> ConsoleMessage {
    let details = &event.exception_details;
    let text = details
        .exception
        .as_ref()
        .map(remote_object_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| details.text.clone());
    let location = details
        .url
        .clone()
        .map(|url| format!("{url}:{}", details.line_number + 1));
    ConsoleMessage {
        level: "exception".to_owned(),
        text,
        location,
        source: "exception".to_owned(),
    }
}

fn entry_message(event: &EventEntryAdded) -> ConsoleMessage {
    let entry = &event.entry;
    let location = entry
        .url
        .clone()
        .map(|url| format!("{url}:{}", entry.line_number.unwrap_or(0) + 1));
    ConsoleMessage {
        level: entry.level.as_ref().to_owned(),
        text: entry.text.clone(),
        location,
        source: entry.source.as_ref().to_owned(),
    }
}

fn push_console_message(messages: &Arc<Mutex<Vec<ConsoleMessage>>>, message: ConsoleMessage) {
    if let Ok(mut messages) = messages.lock() {
        messages.push(message);
    }
}

/// Render a CDP remote object the way `DevTools` would print it.
fn remote_object_text(object: &RemoteObject) -> String {
    if let Some(value) = &object.value {
        return match value {
            serde_json::Value::String(text) => text.clone(),
            other => other.to_string(),
        };
    }
    object.description.clone().unwrap_or_default()
}

/// Navigate `page` to `url` and wait for the new document's `load`
/// lifecycle event without using `chromiumoxide`'s `Page::goto` watcher.
///
/// Used for `/`, whose startup `history.replaceState` to `/quiz` emits a
/// same-document navigation during boot; chromiumoxide's `Page.navigate`
/// watcher expects a load lifecycle that the same-document event invalidates,
/// leaving `goto` stuck until the CDP command timeout. Driving the navigation
/// from page JS and awaiting `Page.lifecycleEvent` directly waits for the
/// same real load without that watcher.
async fn navigate(page: &Page, url: &str) -> Result<()> {
    let mut lifecycle = page
        .event_listener::<EventLifecycleEvent>()
        .await
        .map_err(Error::Cdp)?;
    page.evaluate(format!(
        "(() => {{ setTimeout(() => {{ window.location.href = {}; }}, 0); return true; }})()",
        json_str(url)
    ))
    .await
    .map_err(Error::Cdp)?;
    let deadline = Instant::now() + DEFAULT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::message(format!(
                "timed out navigating to {url} after {DEFAULT_TIMEOUT:?}"
            )));
        }
        match tokio::time::timeout(remaining, lifecycle.next()).await {
            Ok(Some(event)) if event.name == "load" => return Ok(()),
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(Error::message(format!(
                    "lifecycle listener closed while navigating to {url}"
                )));
            }
            Err(_) => {
                return Err(Error::message(format!(
                    "timed out navigating to {url} after {DEFAULT_TIMEOUT:?}"
                )));
            }
        }
    }
}

/// Launch headless Chromium with a unique per-test profile dir (see
/// [`TestHarness::profile_dir`] for why this matters).
async fn launch_browser() -> Result<(Browser, JoinHandle<()>, TempDir)> {
    let profile_dir = TempDir::new()?;
    let config = BrowserConfig::builder()
        .arg("--no-sandbox")
        .arg("--disable-dev-shm-usage")
        .window_size(1280, 800)
        .user_data_dir(profile_dir.path())
        .build()
        .map_err(Error::Message)?;
    let (browser, mut handler) = Browser::launch(config).await.map_err(Error::Cdp)?;
    let task = tokio::spawn(async move {
        while let Some(ev) = handler.next().await {
            if ev.is_err() {
                break;
            }
        }
    });
    Ok((browser, task, profile_dir))
}

/// Quote a Rust `&str` as a JS-safe string literal.
fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

#[cfg(test)]
mod tests {
    use super::{ConsoleMessage, Error, console_problems, repo_root, resolve_prebuilt_server_bin};

    fn message(level: &str, text: &str, source: &str) -> ConsoleMessage {
        ConsoleMessage {
            level: level.to_owned(),
            text: text.to_owned(),
            location: None,
            source: source.to_owned(),
        }
    }

    #[test]
    fn classifier_flags_errors_asserts_exceptions_and_warnings() -> super::Result<()> {
        for level in ["error", "assert", "exception", "warning"] {
            let m = message(level, "boom", "console");
            if !m.is_problem() {
                return Err(Error::message(format!("{level} must be a problem")));
            }
        }
        for level in ["log", "info", "debug"] {
            let m = message(level, "note", "console");
            if m.is_problem() {
                return Err(Error::message(format!("{level} must not be a problem")));
            }
        }
        let all = vec![
            message("error", "e", "console"),
            message("warning", "w", "console"),
            message("log", "l", "console"),
            message("exception", "x", "exception"),
        ];
        let problems = console_problems(&all, &[]);
        if problems.len() != 3 {
            return Err(Error::message(format!(
                "expected 3 problems, got {problems:?}"
            )));
        }
        Ok(())
    }

    #[test]
    fn classifier_excuses_only_allowed_network_problems() -> super::Result<()> {
        let network = message(
            "error",
            "Failed to load resource: the server responded with a status of 409 (Conflict)",
            "network",
        );
        if !console_problems(std::slice::from_ref(&network), &["409 (Conflict)"]).is_empty() {
            return Err(Error::message("allowed network problem was not excused"));
        }
        if console_problems(std::slice::from_ref(&network), &[]).len() != 1 {
            return Err(Error::message("network problem without allow must fail"));
        }
        if console_problems(std::slice::from_ref(&network), &["500"]).len() != 1 {
            return Err(Error::message(
                "non-matching allow substring must not excuse",
            ));
        }
        let app_error = message("error", "409 (Conflict) from app", "console");
        if console_problems(&[app_error], &["409 (Conflict)"]).len() != 1 {
            return Err(Error::message("non-network problem must never be excused"));
        }
        let network_warning = message("warning", "409 (Conflict)", "network");
        if !console_problems(&[network_warning], &["409 (Conflict)"]).is_empty() {
            return Err(Error::message("allowed network warning was not excused"));
        }
        // An empty allow pattern must never excuse: every string
        // contains `""`, so it would silence all network errors.
        if console_problems(std::slice::from_ref(&network), &[""]).len() != 1 {
            return Err(Error::message(
                "empty allow substring must not excuse network problems",
            ));
        }
        if console_problems(std::slice::from_ref(&network), &["", "500"]).len() != 1 {
            return Err(Error::message(
                "empty allow substring beside a non-match must not excuse",
            ));
        }
        Ok(())
    }

    #[test]
    fn repo_root_finds_mise_toml_and_cargo_toml() -> super::Result<()> {
        let root = repo_root()?;
        if !root.join("mise.toml").is_file() || !root.join("Cargo.toml").is_file() {
            return Err(super::Error::message(format!(
                "repo_root() resolved {}, which lacks mise.toml + Cargo.toml",
                root.display()
            )));
        }
        Ok(())
    }

    #[test]
    fn prebuilt_server_bin_accepts_an_existing_configured_path() -> super::Result<()> {
        let root = tempfile::tempdir()?;
        let relative = root.path().join("prebuilt/flasher");
        if let Some(parent) = relative.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&relative, b"binary")?;
        let got_relative =
            resolve_prebuilt_server_bin(root.path(), Some(" prebuilt/flasher "), false)?;
        if got_relative != Some(relative.clone()) {
            return Err(super::Error::message(format!(
                "expected {relative:?}, got {got_relative:?}"
            )));
        }
        let abs = relative
            .to_str()
            .ok_or_else(|| super::Error::message("non-utf8 path".to_owned()))?;
        let got_abs = resolve_prebuilt_server_bin(root.path(), Some(abs), false)?;
        if got_abs != Some(relative.clone()) {
            return Err(super::Error::message(format!(
                "expected absolute {abs:?}, got {got_abs:?}"
            )));
        }
        Ok(())
    }

    #[test]
    fn prebuilt_server_bin_fails_closed_when_the_configured_path_is_missing() -> super::Result<()> {
        let root = tempfile::tempdir()?;
        let missing = root.path().join("missing/flasher");
        match resolve_prebuilt_server_bin(root.path(), Some("missing/flasher"), true) {
            Err(Error::ServerBinaryMissing(path)) if path == missing => Ok(()),
            other => Err(super::Error::message(format!(
                "expected missing binary error for {missing:?}, got {other:?}"
            ))),
        }
    }

    #[test]
    fn prebuilt_server_bin_skip_build_uses_the_default_debug_binary() -> super::Result<()> {
        let root = tempfile::tempdir()?;
        let bin = root.path().join("target/debug/flasher");
        match resolve_prebuilt_server_bin(root.path(), None, true) {
            Err(Error::ServerBinaryMissing(path)) if path == bin => {}
            other => {
                return Err(super::Error::message(format!(
                    "expected missing binary error for {bin:?}, got {other:?}"
                )));
            }
        }
        if let Some(parent) = bin.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&bin, b"binary")?;
        let got = resolve_prebuilt_server_bin(root.path(), None, true)?;
        if got != Some(bin.clone()) {
            return Err(super::Error::message(format!(
                "expected {bin:?}, got {got:?}"
            )));
        }
        let got_blank = resolve_prebuilt_server_bin(root.path(), Some("   "), true)?;
        if got_blank != Some(bin) {
            return Err(super::Error::message(format!(
                "expected blank-configured default, got {got_blank:?}"
            )));
        }
        Ok(())
    }

    #[test]
    fn prebuilt_server_bin_returns_none_when_neither_opt_in_is_set() -> super::Result<()> {
        let root = tempfile::tempdir()?;
        let got = resolve_prebuilt_server_bin(root.path(), None, false)?;
        if got.is_some() {
            return Err(super::Error::message(format!("expected None, got {got:?}")));
        }
        let got_blank = resolve_prebuilt_server_bin(root.path(), Some("  "), false)?;
        if got_blank.is_some() {
            return Err(super::Error::message(format!(
                "expected None for blank, got {got_blank:?}"
            )));
        }
        Ok(())
    }
}

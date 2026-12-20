//! Console hygiene (#148 Phase 2): every primary screen/flow must
//! finish with zero browser console errors, warnings or uncaught
//! exceptions, asserted through the harness's deterministic CDP
//! barrier. Desktop and mobile viewports are both covered.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flasher_e2e::{E2E_USER, Error, Result, TestHarness};
use flasher_store::{CardState, NewCard, Store};

const TIMEOUT: Duration = Duration::from_secs(15);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0))
}

#[allow(clippy::needless_pass_by_value)]
fn store_err(err: flasher_store::Error) -> Error {
    Error::message(format!("store error: {err}"))
}

async fn seed_user(h: &TestHarness) -> Result<(Store, i64)> {
    let store = h.seed_store().await.map_err(store_err)?;
    let user = store
        .get_user_by_name(E2E_USER)
        .await
        .map_err(store_err)?
        .ok_or_else(|| Error::message("e2e user missing"))?;
    Ok((store, user.id))
}

/// Switch to a 390px mobile viewport and wait until the layout has
/// actually settled there: `#nav-toggle` exists in the desktop DOM
/// too (hidden via CSS), so DOM presence proves nothing — require
/// it to be displayed (`getComputedStyle(display) !== 'none'`) under
/// the `max-width: 64rem` media query that reveals it.
async fn settle_mobile_viewport(h: &TestHarness) -> Result<()> {
    h.set_viewport(390, 844).await?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let settled = h
            .eval::<bool>(
                "(() => { const el = document.querySelector('#nav-toggle'); \
                 return !!el \
                   && getComputedStyle(el).display !== 'none' \
                   && window.matchMedia('(max-width: 64rem)').matches; })()",
            )
            .await
            .unwrap_or(false);
        if settled {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::message(
                "mobile viewport never settled: #nav-toggle not displayed \
                 under (max-width: 64rem)"
                    .to_owned(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn seed_label_and_card(h: &TestHarness) -> Result<()> {
    let (store, user_id) = seed_user(h).await?;
    store.create_label(user_id, "A").await.map_err(store_err)?;
    store
        .insert_card(&NewCard {
            user_id,
            id: "card-hygiene".to_owned(),
            prompt: "Hygiene prompt".to_owned(),
            solution: "Hygiene solution".to_owned(),
            state: CardState::New,
            change_time: now_ms(),
            next_time: now_ms() + 60_000,
            labels: vec!["A".to_owned()],
        })
        .await
        .map_err(store_err)
}

#[tokio::test]
#[ignore = "browser"]
async fn console_hygiene_quiz_desktop_and_mobile() -> Result<()> {
    let h = TestHarness::start().await?;
    h.goto("/quiz").await?;
    h.wait_for_selector("#tab-quiz", TIMEOUT).await?;
    h.wait_for_selector("#quiz-loading, #quiz-done, #quiz-prompt", TIMEOUT)
        .await?;
    h.assert_no_console_problems().await?;

    settle_mobile_viewport(&h).await?;
    h.assert_no_console_problems().await
}

#[tokio::test]
#[ignore = "browser"]
async fn console_hygiene_groom_desktop_and_mobile() -> Result<()> {
    let h = TestHarness::start().await?;
    seed_label_and_card(&h).await?;
    h.goto("/groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    h.wait_for_selector("#groom-row-card-hygiene", TIMEOUT)
        .await?;
    h.assert_no_console_problems().await?;

    // Debounced search for a non-matching term: `#groom-empty` is
    // absent while the seeded card shows, so reaching it proves the
    // debounced refetch ran and returned zero cards. Clearing then
    // refetches immediately, and waiting for the restored card row
    // proves that cycle too — both asserted console-clean.
    h.type_into("#groom-search", "probe").await?;
    h.wait_for_selector("#groom-empty", TIMEOUT).await?;
    h.assert_no_console_problems().await?;
    h.click("#groom-clear").await?;
    h.wait_for_selector("#groom-row-card-hygiene", TIMEOUT)
        .await?;
    h.assert_no_console_problems().await?;

    settle_mobile_viewport(&h).await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    h.assert_no_console_problems().await
}

#[tokio::test]
#[ignore = "browser"]
async fn console_hygiene_add_and_editor_desktop_and_mobile() -> Result<()> {
    let h = TestHarness::start().await?;
    seed_label_and_card(&h).await?;

    // Add (new-card editor), desktop.
    h.goto("/add").await?;
    h.wait_for_selector("#new-prompt", TIMEOUT).await?;
    h.type_into("#new-prompt", "A hygiene prompt").await?;
    h.click("#editor-label-A").await?;
    h.assert_no_console_problems().await?;
    h.click("#editor-discard").await?;
    h.wait_for_selector("#quiz-done", TIMEOUT).await?;
    h.assert_no_console_problems().await?;

    // Edit (existing-card editor) via Groom.
    h.goto("/groom").await?;
    h.wait_for_selector("#edit-card-hygiene", TIMEOUT).await?;
    h.click("#edit-card-hygiene").await?;
    h.wait_for_selector("#editor-prompt", TIMEOUT).await?;
    h.wait_for_selector("#editor-label-A", TIMEOUT).await?;
    h.assert_no_console_problems().await?;
    h.click("#editor-discard").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    h.assert_no_console_problems().await?;

    // Mobile viewport on the editor screen.
    settle_mobile_viewport(&h).await?;
    h.click("#edit-card-hygiene").await?;
    h.wait_for_selector("#editor-prompt", TIMEOUT).await?;
    h.assert_no_console_problems().await
}

#[tokio::test]
#[ignore = "browser"]
async fn console_hygiene_labels_desktop_and_mobile() -> Result<()> {
    let h = TestHarness::start().await?;
    seed_label_and_card(&h).await?;

    h.goto("/labels").await?;
    h.wait_for_selector("#labels-page", TIMEOUT).await?;
    h.assert_no_console_problems().await?;

    h.type_into("#new-label-name", "Hygiene").await?;
    h.click("#create-label").await?;
    h.wait_for_text("#labels-list", "Hygiene", TIMEOUT).await?;
    h.assert_no_console_problems().await?;

    settle_mobile_viewport(&h).await?;
    h.wait_for_selector("#labels-page", TIMEOUT).await?;
    h.assert_no_console_problems().await
}

#[tokio::test]
#[ignore = "browser"]
async fn console_hygiene_account_passkey_settings_desktop_and_mobile() -> Result<()> {
    let h = TestHarness::start_with_auth().await?;
    h.add_virtual_authenticator().await?;

    // Register, then log in (the register variant does not sign in).
    h.wait_for_selector("#register-username", TIMEOUT).await?;
    h.type_into("#register-username", "hygieneuser").await?;
    h.click("#create-passkey").await?;
    h.wait_for_text("body", "Passkey created", TIMEOUT).await?;
    h.assert_no_console_problems().await?;
    h.click("#sign-in").await?;
    h.wait_for_selector("#tab-quiz", TIMEOUT).await?;
    h.assert_no_console_problems().await?;

    // Account / passkey settings, desktop then mobile.
    h.click("#tab-account").await?;
    h.wait_for_selector("#logout", TIMEOUT).await?;
    h.wait_for_text("#account-username", "hygieneuser", TIMEOUT)
        .await?;
    h.wait_for_text("#passkeys-list", "Passkey 1", TIMEOUT)
        .await?;
    h.assert_no_console_problems().await?;

    settle_mobile_viewport(&h).await?;
    h.wait_for_selector("#logout", TIMEOUT).await?;
    h.assert_no_console_problems().await
}

/// The barrier must fence `Runtime.exceptionThrown`: an uncaught
/// async exception emitted right before `assert_no_console_problems`
/// is deterministically reported as a failure (it must not slip
/// past the sentinel on a separate collector task).
#[tokio::test]
#[ignore = "browser"]
async fn console_hygiene_uncaught_exception_fences_barrier() -> Result<()> {
    let h = TestHarness::start().await?;
    h.goto("/quiz").await?;
    h.wait_for_selector("#tab-quiz", TIMEOUT).await?;

    // Throw from a 0 ms timer, then append a probe from a later
    // timer. Timers fire in expiry order on the same queue, so once
    // the probe exists the throwing task has completed and its
    // `exceptionThrown` event precedes any later barrier sentinel.
    h.eval::<bool>(
        "(() => { \
           setTimeout(() => { throw new Error('e2e deliberate async exception'); }, 0); \
           setTimeout(() => { \
             const d = document.createElement('div'); \
             d.id = 'e2e-exc-probe-done'; \
             document.body.appendChild(d); \
           }, 50); \
           return true; \
         })()",
    )
    .await?;
    h.wait_for_selector("#e2e-exc-probe-done", TIMEOUT).await?;

    match h.assert_no_console_problems().await {
        Err(err) if err.to_string().contains("e2e deliberate async exception") => Ok(()),
        Err(err) => Err(Error::message(format!(
            "barrier failed, but not with the deliberate exception: {err}"
        ))),
        Ok(()) => Err(Error::message(
            "uncaught async exception escaped the console barrier".to_owned(),
        )),
    }
}

/// The barrier must fence `Log.entryAdded`: a deliberate 404 fetch
/// fails the plain assertion, an empty allow substring must not
/// excuse it, and the explicit `"404"` network allowlist does.
#[tokio::test]
#[ignore = "browser"]
async fn console_hygiene_network_404_log_fence_and_allowlist() -> Result<()> {
    let h = TestHarness::start().await?;
    h.goto("/quiz").await?;
    h.wait_for_selector("#tab-quiz", TIMEOUT).await?;

    // Unknown `/api/*` paths are a plain 404. The marker is appended
    // from the fetch continuation, so once it exists the response
    // (and Chromium's network log entry for it) precedes any later
    // barrier sentinel.
    h.eval::<bool>(
        "(() => { \
           const done = () => { \
             const d = document.createElement('div'); \
             d.id = 'e2e-fetch-done'; \
             document.body.appendChild(d); \
           }; \
           fetch('/api/__e2e_missing_404__').then(done, done); \
           return true; \
         })()",
    )
    .await?;
    h.wait_for_selector("#e2e-fetch-done", TIMEOUT).await?;

    match h.assert_no_console_problems().await {
        Err(err) if err.to_string().contains("404") => {}
        Err(err) => {
            return Err(Error::message(format!(
                "barrier failed, but not with the deliberate 404: {err}"
            )));
        }
        Ok(()) => {
            return Err(Error::message(
                "deliberate 404 Log entry escaped the console barrier".to_owned(),
            ));
        }
    }
    // An empty allow pattern contains-matches every string; it must
    // never excuse the network error.
    match h.assert_no_console_problems_allowing(&[""]).await {
        Err(_) => {}
        Ok(()) => {
            return Err(Error::message(
                "empty allow substring silenced the 404 network error".to_owned(),
            ));
        }
    }
    h.assert_no_console_problems_allowing(&["404"]).await
}

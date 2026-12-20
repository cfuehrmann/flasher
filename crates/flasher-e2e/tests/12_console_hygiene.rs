//! Console hygiene (#148 Phase 2): every primary screen/flow must
//! finish with zero browser console errors, warnings or uncaught
//! exceptions, asserted through the harness's deterministic CDP
//! barrier. Desktop and mobile viewports are both covered.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

    h.set_viewport(390, 844).await?;
    h.wait_for_selector("#nav-toggle", TIMEOUT).await?;
    h.assert_no_console_problems().await
}

#[tokio::test]
#[ignore = "browser"]
async fn console_hygiene_groom_desktop_and_mobile() -> Result<()> {
    let h = TestHarness::start().await?;
    h.goto("/groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    h.wait_for_selector("#groom-empty", TIMEOUT).await?;
    h.assert_no_console_problems().await?;

    // Type and clear: the immediate refetch settles back on the empty
    // state, which is the state-based point at which to assert.
    h.type_into("#groom-search", "probe").await?;
    h.click("#groom-clear").await?;
    h.wait_for_selector("#groom-empty", TIMEOUT).await?;
    h.assert_no_console_problems().await?;

    h.set_viewport(390, 844).await?;
    h.wait_for_selector("#nav-toggle", TIMEOUT).await?;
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
    h.set_viewport(390, 844).await?;
    h.wait_for_selector("#nav-toggle", TIMEOUT).await?;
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

    h.set_viewport(390, 844).await?;
    h.wait_for_selector("#nav-toggle", TIMEOUT).await?;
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

    h.set_viewport(390, 844).await?;
    h.wait_for_selector("#nav-toggle", TIMEOUT).await?;
    h.wait_for_selector("#logout", TIMEOUT).await?;
    h.assert_no_console_problems().await
}

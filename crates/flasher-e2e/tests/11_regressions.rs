//! Browser regressions found through Chromium `DevTools` inspection.
//!
//! Console assertions use the harness's deterministic CDP capture +
//! barrier (`assert_no_console_problems`): no polling loops, no fixed
//! sleeps. Where a regression needs a debounced timer to have fired,
//! the test arms an in-page timer marker (a DOM element appended
//! after a delay longer than the app's debounce) and waits for that
//! element by selector — a state-based wait on the same JS timer
//! queue that would have fired the debounced callback.

use std::time::Duration;

use flasher_e2e::{Error, Result, TestHarness};

const TIMEOUT: Duration = Duration::from_secs(15);

/// Arm an in-page marker timer: after `delay_ms` (longer than the
/// app debounce under test) it appends `#e2e-probe-done` to the body.
/// Same-page timers fire in expiry order, so once the marker exists
/// any shorter debounced callback scheduled earlier has already run
/// (or been cancelled by disposal).
async fn arm_timer_probe(h: &TestHarness, delay_ms: u32) -> Result<()> {
    h.eval::<bool>(&format!(
        "(() => {{ setTimeout(() => {{ const d = document.createElement('div'); \
         d.id = 'e2e-probe-done'; document.body.appendChild(d); }}, {delay_ms}); \
         return true; }})()"
    ))
    .await?;
    Ok(())
}

async fn wait_timer_probe(h: &TestHarness) -> Result<()> {
    h.wait_for_selector("#e2e-probe-done", TIMEOUT).await
}

/// Assert no collected console message mentions `needle`.
fn assert_no_message_mentions(h: &TestHarness, needle: &str, what: &str) -> Result<()> {
    let messages = h.console_messages();
    if messages.iter().any(|m| m.text.contains(needle)) {
        return Err(Error::message(format!("{what}: {messages:?}")));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "browser"]
async fn leaving_groom_during_search_debounce_is_console_clean() -> Result<()> {
    let h = TestHarness::start().await?;

    h.goto("/").await?;
    h.click("#tab-groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    h.wait_for_selector("#groom-empty", TIMEOUT).await?;

    // Leave Groom before its 300 ms search debounce can fire. Before the
    // fix, the callback accessed a disposed RwSignal and Chromium reported
    // both a panic and a matching uncaught exception. The 450 ms probe
    // (armed after the last keystroke) fires only after that debounce
    // window has elapsed, so the barrier below covers the callback.
    h.type_into("#groom-search", "probe").await?;
    h.click("#groom-clear").await?;
    arm_timer_probe(&h, 450).await?;
    h.click("#tab-labels").await?;
    h.wait_for_selector("#labels-empty", TIMEOUT).await?;
    wait_timer_probe(&h).await?;

    h.assert_no_console_problems().await?;
    assert_no_message_mentions(
        &h,
        "already been disposed",
        "Groom navigation emitted a disposed-reactive-value console error",
    )
}

#[tokio::test]
#[ignore = "browser"]
async fn leaving_groom_during_resize_debounce_is_console_clean() -> Result<()> {
    let h = TestHarness::start().await?;

    h.goto("/").await?;
    h.click("#tab-groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;

    // A window drag dispatches a burst of resize events. Leave Groom while
    // those callbacks are still debounced (150 ms). Before the fix, their
    // generation signal was disposed with the component and the timer then
    // panicked. The 450 ms probe outlasts the resize debounce window.
    h.eval::<bool>(
        "(() => { for (let i = 0; i < 12; i++) window.dispatchEvent(new Event('resize')); return true; })()",
    )
    .await?;
    arm_timer_probe(&h, 450).await?;
    h.click("#tab-labels").await?;
    h.wait_for_selector("#labels-empty", TIMEOUT).await?;
    wait_timer_probe(&h).await?;

    h.assert_no_console_problems().await?;
    assert_no_message_mentions(
        &h,
        "already been disposed",
        "Groom navigation emitted a disposed-reactive-value console error after resize",
    )
}

#[tokio::test]
#[ignore = "browser"]
async fn editor_labels_are_associated_with_controls() -> Result<()> {
    let h = TestHarness::start().await?;
    h.goto("/add").await?;
    h.wait_for_selector("#new-prompt", TIMEOUT).await?;

    let unassociated: Vec<String> = h
        .eval(
            r"Array.from(document.querySelectorAll('label'))
                .filter(label => !label.control)
                .map(label => (label.textContent || '').trim())",
        )
        .await?;
    if !unassociated.is_empty() {
        return Err(Error::message(format!(
            "editor contains labels without associated controls: {unassociated:?}"
        )));
    }
    h.assert_no_console_problems().await
}

#[tokio::test]
#[ignore = "browser"]
async fn wasm_preload_does_not_emit_unsupported_sri_warning() -> Result<()> {
    let h = TestHarness::start().await?;

    h.goto("/quiz").await?;
    h.wait_for_selector("#tab-quiz", TIMEOUT).await?;

    let unsupported_preloads: usize = h
        .eval("document.querySelectorAll('link[rel=preload][as=fetch][integrity]').length")
        .await?;
    if unsupported_preloads != 0 {
        return Err(Error::message(
            "the WASM fetch preload must not carry an unsupported integrity attribute",
        ));
    }

    h.console_barrier().await?;
    let messages = h.console_messages();
    if messages
        .iter()
        .any(|m| m.text.contains("integrity") && m.text.contains("preload"))
    {
        return Err(Error::message(format!(
            "the WASM preload emitted an unsupported-SRI console warning: {messages:?}"
        )));
    }
    h.assert_no_console_problems().await
}

#[tokio::test]
#[ignore = "browser"]
async fn narrowing_viewport_moves_focus_before_hiding_navigation() -> Result<()> {
    let h = TestHarness::start().await?;

    h.goto("/quiz").await?;
    h.wait_for_selector("#tab-quiz", TIMEOUT).await?;
    h.eval::<bool>("document.querySelector('#tab-quiz').focus(); true")
        .await?;

    // Shrinking from the desktop layout hides the persistent sidebar. The
    // focus must move to the mobile nav toggle before aria-hidden/inert is
    // applied; otherwise Chromium warns about hiding the focused button.
    // An in-page interval marker records the moment focus lands on
    // #nav-toggle; waiting for that element is the state-based wait that
    // replaces the old fixed sleep.
    h.eval::<bool>(
        "(() => { const iv = setInterval(() => { \
         if (document.activeElement && document.activeElement.id === 'nav-toggle') { \
         clearInterval(iv); const d = document.createElement('div'); \
         d.id = 'e2e-focus-moved'; document.body.appendChild(d); } }, 10); return true; })()",
    )
    .await?;
    h.set_viewport(390, 844).await?;
    h.wait_for_selector("#e2e-focus-moved", TIMEOUT).await?;

    h.console_barrier().await?;
    let messages = h.console_messages();
    if messages
        .iter()
        .any(|m| m.text.contains("aria-hidden") && m.text.contains("retained focus"))
    {
        return Err(Error::message(format!(
            "narrowing the viewport emitted an aria-hidden focus warning: {messages:?}"
        )));
    }

    let focused: String = h.eval("document.activeElement?.id ?? ''").await?;
    if focused != "nav-toggle" {
        return Err(Error::message(format!(
            "narrowing the viewport should move focus to nav-toggle, got {focused:?}"
        )));
    }

    h.assert_no_console_problems().await
}

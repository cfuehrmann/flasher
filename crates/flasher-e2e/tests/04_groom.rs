//! Groom tab e2e tests: search-as-you-type (with full unicode case
//! folding), the clear button, the union label filter, paging, the shared
//! editor's label toggle, the row "⋯" overflow menu (incl. its
//! aria-expanded state and the one-line meta row at mobile width), delete
//! with a confirm modal (including the last-item-on-page fallback),
//! progress reset, and the cross-feature round "a created card is quizzable
//! until filtered out" — all click-driven through the browser, with the
//! database only used for seeding and white-box verification.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
use flasher_e2e::{E2E_USER, Error, Result, TestHarness};
use flasher_store::{CardState, NewCard, Store};

/// Timeout for every DOM wait; generous because the wasm bundle has to
/// download and boot first (same reasoning as the harness default).
const TIMEOUT: Duration = Duration::from_secs(15);

/// Layout probe for the groom meta row: reports whether the state badge
/// and the ⋯ trigger share one line (a wrapped line would put the
/// button below the badge) plus the row's client/scroll width and the
/// per-child widths, so a failure says by how much it misses.
const META_PROBE: &str = "(() => {
    const meta = document.querySelector('#groom-row-card-menu .groom-meta');
    const a = document.querySelector('#state-card-menu').getBoundingClientRect();
    const b = document.querySelector('#menu-card-menu').getBoundingClientRect();
    return JSON.stringify({
        same_line: a.top < b.bottom && b.top < a.bottom,
        client: meta.clientWidth, scroll: meta.scrollWidth, vw: window.innerWidth,
        kids: [...meta.children].map(c =>
            c.className + ':' + Math.round(c.getBoundingClientRect().width)),
    });
})()";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0))
}

// The error is only formatted, but `map_err` needs an owned receiver.
#[allow(clippy::needless_pass_by_value)]
fn store_err(err: flasher_store::Error) -> Error {
    Error::message(format!("store error: {err}"))
}

/// Opens the second WAL connection for seeding/verification and resolves
/// the e2e user's id.
async fn seed_store(h: &TestHarness) -> Result<(Store, i64)> {
    let store = h.seed_store().await.map_err(store_err)?;
    let user = store
        .get_user_by_name(E2E_USER)
        .await
        .map_err(store_err)?
        .ok_or_else(|| Error::message(format!("user {E2E_USER} not found")))?;
    Ok((store, user.id))
}

/// Inserts one card with exact scheduling fields.
#[allow(clippy::too_many_arguments)]
async fn seed_card(
    store: &Store,
    user_id: i64,
    id: &str,
    prompt: &str,
    solution: &str,
    state: CardState,
    change_time: i64,
    next_time: i64,
    disabled: bool,
) -> Result<()> {
    store
        .insert_card(&NewCard {
            user_id,
            id: id.to_owned(),
            prompt: prompt.to_owned(),
            solution: solution.to_owned(),
            state,
            change_time,
            next_time,
            labels: vec![if disabled {
                "Disabled".to_owned()
            } else {
                "Enabled".to_owned()
            }],
        })
        .await
        .map_err(store_err)
}

/// Seeds `n` Enabled-labelled state=new cards `P01..Pn` (`card-p01..`)
/// with ascending `next_time` values, so the list order is deterministic.
async fn seed_page_cards(store: &Store, user_id: i64, n: usize, id_prefix: &str) -> Result<()> {
    let now = now_ms();
    for i in 1..=n {
        let offset = i64::try_from(i).unwrap_or(i64::MAX) * 60_000;
        seed_card(
            store,
            user_id,
            &format!("{id_prefix}{i:02}"),
            &format!("P{i:02}"),
            &format!("S{i:02}"),
            CardState::New,
            now,
            now + offset,
            false,
        )
        .await?;
    }
    Ok(())
}

/// Opens the app and switches to the Groom tab, waiting until the search
/// input is there.
async fn goto_groom(h: &TestHarness) -> Result<()> {
    h.goto("/").await?;
    h.click("#tab-groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await
}

/// Number of card rows currently rendered.
async fn row_count(h: &TestHarness) -> Result<usize> {
    h.eval::<usize>("document.querySelectorAll('.groom-row').length")
        .await
}

/// Waits for the value property of an input or textarea; text-content waits
/// do not observe values bound through the DOM property.
async fn wait_for_field_value(h: &TestHarness, selector: &str, expected: &str) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let value = h
            .eval::<String>(&format!(
                "document.querySelector({selector:?})?.value ?? ''"
            ))
            .await?;
        if value == expected {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::message(format!(
                "field {selector} is {value:?}, expected {expected:?}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the viewport-fit calibration has run and persisted the
/// fitted page size, and returns it (owner wish 2026-07-31: the groom
/// page size is the number of rows that fit the viewport, so paging
/// expectations are computed from the measured fit, never hard-coded).
async fn wait_for_calibration(h: &TestHarness) -> Result<usize> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        // `?? ''`: a JS null (missing key) does not deserialize over CDP.
        let persisted = h
            .eval::<String>("localStorage.getItem('flasher-groom-take') ?? ''")
            .await?;
        if let Ok(fit) = persisted.parse::<usize>() {
            return Ok(fit);
        }
        if Instant::now() >= deadline {
            return Err(Error::message(
                "the viewport-fit calibration did not persist a page size",
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until a resize re-fit persists a page size different from
/// `previous`, and returns the new one.
async fn wait_for_refit(h: &TestHarness, previous: usize) -> Result<usize> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let persisted = h
            .eval::<String>("localStorage.getItem('flasher-groom-take') ?? ''")
            .await?;
        if let Ok(fit) = persisted.parse::<usize>()
            && fit != previous
        {
            return Ok(fit);
        }
        if Instant::now() >= deadline {
            return Err(Error::message(format!(
                "no re-fit away from page size {previous} happened"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the row has entered the narrow layout. A one-card page can
/// legitimately keep the same fitted page size after a resize, so the
/// page-size localStorage value is not a valid resize-completion signal.
async fn wait_for_mobile_row_layout(h: &TestHarness) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let narrow: bool = h
            .eval(
                "(() => { const row = document.querySelector('.groom-row'); \
                 return window.innerWidth <= 390 && row && \
                 row.getBoundingClientRect().width < 400; })()",
            )
            .await?;
        if narrow {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::message(
                "the groom row did not enter its narrow responsive layout",
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The "showing first–last of count" line for page `page` (0-based) of
/// `count` cards at page size `fit`.
fn showing(page: usize, fit: usize, count: usize) -> String {
    showing_at(page * fit, fit, count)
}

/// The "showing first–last of count" line for a window of `fit` cards
/// starting at offset `skip`.
fn showing_at(skip: usize, fit: usize, count: usize) -> String {
    let first = skip + 1;
    let last = (skip + fit).min(count);
    format!("showing {first}–{last} of {count}")
}

/// Waits until the page is actually scrolled (a `scrollTo` has landed).
async fn wait_scrolled(h: &TestHarness) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if h.eval::<f64>("window.scrollY").await? > 0.0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::message("the page did not scroll"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Sets exactly the given labels checked in a label filter (union
/// semantics), clicking like a user: open the panel, toggle each
/// checkbox into the wanted state, close via the backdrop. `id_prefix`
/// distinguishes the groom and quiz filters.
async fn set_label_filter(h: &TestHarness, id_prefix: &str, only: &[&str]) -> Result<()> {
    wait_for_groom_settled(h).await?;
    h.click(&format!("#{id_prefix}-label-filter-button"))
        .await?;
    h.wait_for_selector(&format!("#{id_prefix}-label-filter-panel"), TIMEOUT)
        .await?;
    // The labels list fetches after mount; wait for the checkboxes to
    // exist before probing their state.
    h.wait_for_selector(
        &format!("#{id_prefix}-label-filter-panel .label-filter-item input"),
        TIMEOUT,
    )
    .await?;
    // The fixture labels (arbitrary names; a label's checkbox exists
    // only once the name is used in the database, so absent ones are
    // simply skipped).
    for name in ["Enabled", "Disabled"] {
        let box_sel = format!("#{id_prefix}-label-{name}");
        let exists = h
            .eval::<bool>(&format!("!!document.querySelector('{box_sel}')"))
            .await?;
        if !exists {
            continue;
        }
        let want = only.contains(&name);
        wait_for_js(
            h,
            &format!(
                "document.querySelector('{box_sel}')?.checked === !!document.querySelector('#{id_prefix}-selected-{name}')"
            ),
            TIMEOUT,
        )
        .await?;
        let is = h
            .eval::<bool>(&format!("document.querySelector('{box_sel}').checked"))
            .await?;
        if is != want {
            h.click(&box_sel).await?;
            let badge_sel = format!("#{id_prefix}-selected-{name}");
            if want {
                h.wait_for_selector(&badge_sel, TIMEOUT).await?;
            } else {
                wait_until_gone(h, &badge_sel, TIMEOUT).await?;
            }
        }
    }
    h.click(".label-filter-backdrop").await?;
    wait_until_gone(h, ".label-filter-panel", TIMEOUT).await
}

/// Waits for the card fetch to reach any terminal UI state. A filtered list
/// may be either a page with a count or the empty state, so waiting only for
/// `#groom-page-info` would reject a valid zero-result starting point.
async fn wait_for_groom_settled(h: &TestHarness) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let settled = h
            .eval::<bool>(
                "!!document.querySelector('#groom-page-info, #groom-empty, #groom-error')",
            )
            .await?;
        if settled {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let body = h.eval::<String>("document.body.innerText").await?;
            return Err(Error::message(format!(
                "Groom did not reach a loaded state: {body:?}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The persisted label selection of a filter (`localStorage`).
async fn persisted_labels(h: &TestHarness, key: &str) -> Result<String> {
    h.eval::<String>(&format!("localStorage.getItem('{key}') ?? ''"))
        .await
}

/// Polls a JS boolean expression until it holds or the deadline elapses.
async fn wait_for_js(h: &TestHarness, expr: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(true) = h.eval::<bool>(expr).await {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::message(format!(
                "timed out waiting for JS condition: {expr}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Polls until no element matches `sel` (row/badge/modal removal).
async fn wait_until_gone(h: &TestHarness, sel: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let exists: bool = h
            .eval(&format!("!!document.querySelector('{sel}')"))
            .await?;
        if !exists {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::message(format!(
                "{sel} still present after {timeout:?}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Checks the shared destructive-dialog keyboard contract and dismisses it
/// with Escape so the caller can reopen it for the action assertion.
async fn exercise_confirmation_keyboard(
    h: &TestHarness,
    modal: &str,
    confirm: &str,
    cancel: &str,
    title_id: &str,
) -> Result<()> {
    let dialog = format!("{modal} [role=dialog]");
    let labelled_by: String = h
        .eval(&format!(
            "document.querySelector({dialog:?}).getAttribute('aria-labelledby')"
        ))
        .await?;
    if labelled_by != title_id {
        return Err(Error::message(format!(
            "Groom confirmation should have an accessible name, got {labelled_by:?}"
        )));
    }
    let focused: String = h.eval("document.activeElement?.id ?? ''").await?;
    if focused != cancel.trim_start_matches('#') {
        return Err(Error::message(format!(
            "Groom confirmation should initially focus Cancel, got {focused:?}"
        )));
    }
    h.page
        .find_element(cancel)
        .await
        .map_err(Error::Cdp)?
        .press_key("Tab")
        .await
        .map_err(Error::Cdp)?;
    let focused: String = h.eval("document.activeElement?.id ?? ''").await?;
    if focused != confirm.trim_start_matches('#') {
        return Err(Error::message(format!(
            "Groom confirmation Tab should reach Delete, got {focused:?}"
        )));
    }
    h.page
        .find_element(confirm)
        .await
        .map_err(Error::Cdp)?
        .press_key("Escape")
        .await
        .map_err(Error::Cdp)?;
    wait_until_gone(h, modal, TIMEOUT).await
}

/// Opens the row's "⋯" overflow menu and clicks the given item
/// (`#reset-<card>` / `#delete-<card>`), waiting for the menu to render.
async fn click_row_menu_item(h: &TestHarness, card_id: &str, item_sel: &str) -> Result<()> {
    h.click(&format!("#menu-{card_id}")).await?;
    h.wait_for_selector(item_sel, TIMEOUT).await?;
    h.click(item_sel).await
}

/// Search-as-you-type: typing `äpfel` (lowercase) matches `Äpfel und
/// Birnen` via full unicode case folding and hides `Zebra`; clearing the
/// input brings both cards back.
#[tokio::test]
#[ignore = "browser"]
async fn search_filters_with_unicode_folding() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    seed_card(
        &store,
        user_id,
        "card-aepfel",
        "Äpfel und Birnen",
        "Obst",
        CardState::New,
        now,
        now + 60_000,
        false,
    )
    .await?;
    seed_card(
        &store,
        user_id,
        "card-zebra",
        "Zebra",
        "Tier",
        CardState::New,
        now,
        now + 120_000,
        false,
    )
    .await?;

    goto_groom(&h).await?;
    h.wait_for_text("#groom-page-info", "of 2", TIMEOUT).await?;

    // chromiumoxide's `type_str` maps every char to a physical key and
    // has no key for `ä`; `Input.insertText` is the IME-style path real
    // unicode input takes, and it fires the same input events.
    h.click("#groom-search").await?;
    h.page
        .execute(InsertTextParams::new("äpfel"))
        .await
        .map_err(Error::Cdp)?;
    h.wait_for_text("#groom-page-info", "of 1", TIMEOUT).await?;
    let results = h.text_content("#groom-results").await?;
    if !results.contains("Äpfel und Birnen") {
        return Err(Error::message(format!(
            "filtered list should contain Äpfel und Birnen, shows: {results:?}"
        )));
    }
    if results.contains("Zebra") {
        return Err(Error::message(format!(
            "filtered list must not contain Zebra, shows: {results:?}"
        )));
    }
    h.screenshot("04_groom/search-filtered").await?;

    // Clear the input like a user: one Backspace per typed character.
    let input = h
        .page
        .find_element("#groom-search")
        .await
        .map_err(Error::Cdp)?;
    for _ in 0.."äpfel".chars().count() {
        input.press_key("Backspace").await.map_err(Error::Cdp)?;
    }
    h.wait_for_text("#groom-page-info", "of 2", TIMEOUT).await?;
    let results = h.text_content("#groom-results").await?;
    for prompt in ["Äpfel und Birnen", "Zebra"] {
        if !results.contains(prompt) {
            return Err(Error::message(format!(
                "cleared search should list {prompt:?}, shows: {results:?}"
            )));
        }
    }
    h.screenshot("04_groom/search-cleared").await?;
    Ok(())
}

/// Clear button: disabled while the box is empty; one click empties the
/// box and restores the full list immediately (no debounce — a click is
/// a deliberate act, unlike a keystroke).
#[tokio::test]
#[ignore = "browser"]
async fn clear_button_resets_search() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    seed_page_cards(&store, user_id, 3, "card-clear-").await?;

    h.goto("/groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    h.wait_for_text("#groom-page-info", "of 3", TIMEOUT).await?;
    let disabled = h
        .eval::<bool>("document.querySelector('#groom-clear').disabled")
        .await?;
    if !disabled {
        return Err(Error::message(
            "clear button must be disabled while the search box is empty",
        ));
    }

    h.type_into("#groom-search", "P01").await?;
    h.wait_for_text("#groom-page-info", "of 1", TIMEOUT).await?;
    h.click("#groom-clear").await?;
    h.wait_for_text("#groom-page-info", "of 3", TIMEOUT).await?;
    let value = h
        .eval::<String>("document.querySelector('#groom-search').value")
        .await?;
    if !value.is_empty() {
        return Err(Error::message(format!(
            "clear button should empty the search box, shows {value:?}"
        )));
    }
    let disabled = h
        .eval::<bool>("document.querySelector('#groom-clear').disabled")
        .await?;
    if !disabled {
        return Err(Error::message(
            "clear button must be disabled again once the box is empty",
        ));
    }
    Ok(())
}

/// Union label filter (owner decision 2026-08-01): the first-usage
/// default selects every label and lists every card; selecting only
/// `Enabled` hides the `Disabled`-labelled card, selecting only `Disabled`
/// lists only that card — and switching the selection resets to page 0
/// (checked from page 2 of the Enabled-only list).
#[tokio::test]
#[ignore = "browser"]
async fn filter_enabled_disabled_all() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    // 11 Enabled-labelled cards plus 1 Disabled-labelled card.
    seed_page_cards(&store, user_id, 11, "card-f").await?;
    let now = now_ms();
    seed_card(
        &store,
        user_id,
        "card-disabled",
        "Disabled prompt",
        "Disabled solution",
        CardState::New,
        now,
        now + 30_000,
        true,
    )
    .await?;

    goto_groom(&h).await?;
    let fit = wait_for_calibration(&h).await?;
    if fit >= 11 {
        return Err(Error::message(format!(
            "test premise: the calibrated page size {fit} must leave the 11 enabled cards paged"
        )));
    }
    // First usage (fresh browser profile, nothing persisted): the label
    // filter defaults to everything selected (owner decision 2026-07-31)
    // — all 12 cards, and both selection badges show next to the button.
    h.wait_for_text("#groom-page-info", &showing(0, fit, 12), TIMEOUT)
        .await?;
    for name in ["Enabled", "Disabled"] {
        h.wait_for_selector(&format!("#groom-selected-{name}"), TIMEOUT)
            .await?;
    }
    let results = h.text_content("#groom-results").await?;
    if !results.contains("P01") || !results.contains("Disabled prompt") {
        return Err(Error::message(format!(
            "all filter should list enabled and disabled cards, shows: {results:?}"
        )));
    }
    h.screenshot("04_groom/filter-all").await?;

    // Only the `Enabled` label: the `Disabled`-labelled card hides, the
    // 11 others paginate.
    set_label_filter(&h, "groom", &["Enabled"]).await?;
    h.wait_for_text("#groom-page-info", &showing(0, fit, 11), TIMEOUT)
        .await?;
    let results = h.text_content("#groom-results").await?;
    if results.contains("Disabled prompt") {
        return Err(Error::message(format!(
            "the Enabled-only filter must hide the disabled card, shows: {results:?}"
        )));
    }
    h.screenshot("04_groom/filter-enabled").await?;

    // Go to page 2, then switch to Disabled-label-only: it must reset to
    // page 0.
    h.click("#groom-next").await?;
    h.wait_for_text("#groom-page-info", &showing(1, fit, 11), TIMEOUT)
        .await?;
    set_label_filter(&h, "groom", &["Disabled"]).await?;
    h.wait_for_text("#groom-page-info", "showing 1–1 of 1", TIMEOUT)
        .await?;
    let results = h.text_content("#groom-results").await?;
    if !results.contains("Disabled prompt") || results.contains("P01") {
        return Err(Error::message(format!(
            "the Disabled-only filter should list only the disabled card, shows: {results:?}"
        )));
    }
    h.screenshot("04_groom/filter-disabled").await?;

    // An empty selection matches nothing (union of no labels).
    set_label_filter(&h, "groom", &[]).await?;
    h.wait_for_selector("#groom-empty", TIMEOUT).await?;
    h.screenshot("04_groom/filter-none").await?;
    Ok(())
}

/// Asserts the restored groom state after a remount: the list is back
/// to the one persisted hit, and both controls show the persisted
/// values (`Disabled`-only label selection, `alpha` search).
async fn expect_restored(h: &TestHarness) -> Result<()> {
    h.wait_for_text("#groom-page-info", "of 1", TIMEOUT).await?;
    let labels = persisted_labels(h, "flasher-groom-labels").await?;
    if labels != "id:1" {
        return Err(Error::message(format!(
            "the label selection should be restored as Disabled, is {labels:?}"
        )));
    }
    let search = h
        .eval::<String>("document.querySelector('#groom-search').value")
        .await?;
    if search != "alpha" {
        return Err(Error::message(format!(
            "search text should be restored as alpha, is {search:?}"
        )));
    }
    let results = h.text_content("#groom-results").await?;
    if !results.contains("Alpha one") {
        return Err(Error::message(format!(
            "restored list should show Alpha one, shows: {results:?}"
        )));
    }
    Ok(())
}

/// Filter and search text persist (owner wish 2026-07-31): both survive
/// a tab switch (which remounts the groom tab) and a full browser
/// refresh, and the restored state drives the very first fetch after
/// remount.
#[tokio::test]
#[ignore = "browser"]
async fn filter_and_search_survive_tab_switch_and_reload() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    for (id, prompt, disabled) in [
        ("card-persist-a", "Alpha one", true),
        ("card-persist-b", "Beta two", true),
        ("card-persist-c", "Gamma three", false),
    ] {
        seed_card(
            &store,
            user_id,
            id,
            prompt,
            "S",
            CardState::New,
            now,
            now + 60_000,
            disabled,
        )
        .await?;
    }

    goto_groom(&h).await?;
    h.wait_for_text("#groom-page-info", "of 3", TIMEOUT).await?;

    // Filter `Disabled` only, then search `alpha`: exactly the one
    // matching Disabled-labelled card remains.
    set_label_filter(&h, "groom", &["Disabled"]).await?;
    h.wait_for_text("#groom-page-info", "of 2", TIMEOUT).await?;
    h.type_into("#groom-search", "alpha").await?;
    h.wait_for_text("#groom-page-info", "of 1", TIMEOUT).await?;
    let results = h.text_content("#groom-results").await?;
    if !results.contains("Alpha one") || results.contains("Beta two") {
        return Err(Error::message(format!(
            "filter + search should leave only Alpha one, shows: {results:?}"
        )));
    }

    // A tab switch remounts the groom tab: filter + search come back.
    h.click("#tab-quiz").await?;
    h.wait_for_selector("#tab-quiz.active", TIMEOUT).await?;
    h.click("#tab-groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    expect_restored(&h).await?;

    // A full browser refresh (real navigation): same restore.
    h.goto("/groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    wait_for_calibration(&h).await?;
    expect_restored(&h).await?;
    h.screenshot("04_groom/filter-search-restored").await?;
    Ok(())
}

/// Toggling the last row of a page beyond the first out of the active
/// filter steps back one page (same fallback as delete) instead of
/// stranding the user on a false "No cards match." without a paging bar
/// (adversarial review, issue #127). The single-row second page is
/// constructed relative to the calibrated viewport fit: seed plenty,
/// measure the fit, trim to fit+1, reload.
#[tokio::test]
#[ignore = "browser"]
async fn toggle_last_item_out_of_filter_goes_back() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    seed_page_cards(&store, user_id, 30, "card-t").await?;

    goto_groom(&h).await?;
    let fit = wait_for_calibration(&h).await?;
    // Labels exist only once used: mint "Disabled" so the shared editor
    // can offer it.
    store
        .ensure_label(user_id, "Disabled")
        .await
        .map_err(store_err)?;
    // Trim to exactly fit+1 cards, so the second page holds one row.
    for i in (fit + 2)..=30 {
        store
            .delete_card(user_id, &format!("card-t{i:02}"))
            .await
            .map_err(store_err)?;
    }
    h.goto("/groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    wait_for_calibration(&h).await?;
    h.wait_for_text("#groom-page-info", &showing(0, fit, fit + 1), TIMEOUT)
        .await?;

    // The first-usage default selects everything; the fallback this
    // test pins needs the Enabled-label-only filter so the label change
    // drops the row out.
    set_label_filter(&h, "groom", &["Enabled"]).await?;
    h.wait_for_text("#groom-page-info", &showing(0, fit, fit + 1), TIMEOUT)
        .await?;
    h.click("#groom-next").await?;
    h.wait_for_text("#groom-page-info", &showing(1, fit, fit + 1), TIMEOUT)
        .await?;
    if row_count(&h).await? != 1 {
        return Err(Error::message("page 2 should show exactly 1 row"));
    }

    // Switching the single row of page 2 (via Edit) from the Enabled
    // label to the Disabled label drops it out of the Enabled-only
    // filter: the UI must land back on page 1 with the refreshed count.
    let last_id = format!("card-t{:02}", fit + 1);
    h.click(&format!("#edit-{last_id}")).await?;
    h.wait_for_selector("#editor-prompt", TIMEOUT).await?;
    h.click("#editor-label-Enabled").await?;
    h.click("#editor-label-Disabled").await?;
    h.click("#editor-save").await?;
    h.wait_for_text("#groom-page-info", &showing(0, fit, fit), TIMEOUT)
        .await?;
    if row_count(&h).await? != fit {
        return Err(Error::message("should be back on page 1 with a full page"));
    }
    let card = store
        .get_card(user_id, &last_id)
        .await
        .map_err(store_err)?
        .ok_or_else(|| Error::message(format!("{last_id} vanished")))?;
    if !card.labels.iter().any(|label| label == "Disabled") {
        return Err(Error::message("store row should carry the Disabled label"));
    }
    h.screenshot("04_groom/toggle-last-item-back").await?;
    Ok(())
}

/// Paging: 12 Enabled-labelled cards spread over several viewport-fitted
/// pages; the prev/next buttons and the "showing X–Y of Z" line stay in
/// sync.
/// Page-size expectations are computed from the calibrated fit (owner
/// wish 2026-07-31: the page size is the number of rows that fit the
/// viewport), never hard-coded.
#[tokio::test]
#[ignore = "browser"]
async fn paging_walks_two_pages() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    seed_page_cards(&store, user_id, 12, "card-p").await?;

    goto_groom(&h).await?;
    let fit = wait_for_calibration(&h).await?;
    if fit >= 12 {
        return Err(Error::message(format!(
            "test premise: the calibrated page size {fit} must leave the 12 cards paged"
        )));
    }
    h.wait_for_text("#groom-page-info", &showing(0, fit, 12), TIMEOUT)
        .await?;
    if row_count(&h).await? != fit {
        return Err(Error::message("page 1 should show a full fitted page"));
    }
    if !h
        .eval::<bool>("document.querySelector('#groom-prev').disabled")
        .await?
    {
        return Err(Error::message("prev should be disabled on page 1"));
    }
    let results = h.text_content("#groom-results").await?;
    let last = format!("P{fit:02}");
    let beyond = format!("P{:02}", fit + 1);
    if !results.contains("P01") || !results.contains(&last) || results.contains(&beyond) {
        return Err(Error::message(format!(
            "page 1 should show P01..{last} and not {beyond}, shows: {results:?}"
        )));
    }
    h.screenshot("04_groom/paging-page1").await?;

    // Walk forward to the last page: the line and the buttons stay in
    // sync on every step.
    let last_page = 12_usize.div_ceil(fit) - 1;
    for p in 1..=last_page {
        h.click("#groom-next").await?;
        h.wait_for_text("#groom-page-info", &showing(p, fit, 12), TIMEOUT)
            .await?;
    }
    if !h
        .eval::<bool>("document.querySelector('#groom-next').disabled")
        .await?
    {
        return Err(Error::message("next should be disabled on the last page"));
    }
    let rows = row_count(&h).await?;
    if rows != 12 - last_page * fit {
        return Err(Error::message(format!(
            "the last page should show {} rows, shows {rows}",
            12 - last_page * fit
        )));
    }
    h.screenshot("04_groom/paging-page2").await?;

    h.click("#groom-prev").await?;
    h.wait_for_text(
        "#groom-page-info",
        &showing(last_page - 1, fit, 12),
        TIMEOUT,
    )
    .await?;
    Ok(())
}

/// Label toggle via the shared editor: the store row follows each save
/// immediately. Under the `Enabled`-label filter switching the card to
/// `Disabled` removes its row (it no longer matches the union); the
/// `Disabled`-label filter then shows it with the Disabled badge, and
/// switching back removes it from that filter and restores it under
/// `Enabled`.
#[tokio::test]
#[ignore = "browser"]
async fn disable_enable_toggle() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    seed_card(
        &store,
        user_id,
        "card-toggle",
        "Toggle prompt",
        "Toggle solution",
        CardState::New,
        now,
        now + 60_000,
        false,
    )
    .await?;
    // Labels exist only once used: mint "Disabled" so the shared editor
    // can offer it.
    store
        .ensure_label(user_id, "Disabled")
        .await
        .map_err(store_err)?;

    goto_groom(&h).await?;
    wait_for_calibration(&h).await?;
    h.wait_for_selector("#groom-row-card-toggle", TIMEOUT)
        .await?;
    h.wait_for_text("#groom-page-info", "showing 1–1 of 1", TIMEOUT)
        .await?;
    h.wait_for_selector("#groom-selected-Enabled", TIMEOUT)
        .await?;
    // The first-usage default selects everything; this test is about
    // the filter interplay, so it starts from Enabled-label-only.
    set_label_filter(&h, "groom", &["Enabled"]).await?;
    h.wait_for_selector("#edit-card-toggle", TIMEOUT).await?;

    // Switch to the Disabled label via Edit: the row leaves the
    // Enabled-only filter, and the store row gains the Disabled label.
    h.click("#edit-card-toggle").await?;
    h.wait_for_selector("#editor-prompt", TIMEOUT).await?;
    h.click("#editor-label-Enabled").await?;
    h.click("#editor-label-Disabled").await?;
    h.click("#editor-save").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    wait_until_gone(&h, "#groom-row-card-toggle", TIMEOUT).await?;
    let card = store
        .get_card(user_id, "card-toggle")
        .await
        .map_err(store_err)?
        .ok_or_else(|| Error::message("card-toggle vanished"))?;
    if !card.labels.iter().any(|label| label == "Disabled") {
        return Err(Error::message("store row should carry the Disabled label"));
    }

    // The Disabled-label-only filter shows the card, label-badged.
    set_label_filter(&h, "groom", &["Disabled"]).await?;
    h.wait_for_selector("#label-Disabled-card-toggle", TIMEOUT)
        .await?;
    h.screenshot("04_groom/disabled-badge").await?;

    // Switch back to the Enabled label via Edit: the row leaves the
    // Disabled-label-only filter, the store row follows, and the
    // Enabled-label-only filter shows the card with the Enabled badge
    // instead.
    h.click("#edit-card-toggle").await?;
    h.wait_for_selector("#editor-prompt", TIMEOUT).await?;
    h.click("#editor-label-Disabled").await?;
    h.click("#editor-label-Enabled").await?;
    h.click("#editor-save").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    wait_until_gone(&h, "#groom-row-card-toggle", TIMEOUT).await?;
    let card = store
        .get_card(user_id, "card-toggle")
        .await
        .map_err(store_err)?
        .ok_or_else(|| Error::message("card-toggle vanished"))?;
    if card.labels.iter().any(|label| label == "Disabled") {
        return Err(Error::message(
            "store row should not carry the Disabled label",
        ));
    }
    set_label_filter(&h, "groom", &["Enabled"]).await?;
    // Every label is badged uniformly (owner feedback 2026-08-01): the
    // Enabled badge shows, the Disabled badge is gone.
    h.wait_for_selector("#label-Enabled-card-toggle", TIMEOUT)
        .await?;
    if h.eval::<bool>("!!document.querySelector('#label-Disabled-card-toggle')")
        .await?
    {
        return Err(Error::message(
            "enabled card must not show a Disabled badge",
        ));
    }
    Ok(())
}

/// Delete: the confirm modal shows the prompt, Cancel keeps the card,
/// Delete removes it from the list and the store.
#[tokio::test]
#[ignore = "browser"]
async fn delete_with_confirm_modal() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    seed_card(
        &store,
        user_id,
        "card-delete",
        "Doomed prompt",
        "Doomed solution",
        CardState::New,
        now,
        now + 60_000,
        false,
    )
    .await?;

    goto_groom(&h).await?;
    h.wait_for_selector("#groom-row-card-delete", TIMEOUT)
        .await?;

    click_row_menu_item(&h, "card-delete", "#delete-card-delete").await?;
    h.wait_for_selector("#groom-modal", TIMEOUT).await?;
    let modal = h.text_content("#groom-modal").await?;
    if !modal.contains("Really delete this card?") || !modal.contains("Doomed prompt") {
        return Err(Error::message(format!(
            "modal should ask about the card, shows: {modal:?}"
        )));
    }
    h.screenshot("04_groom/delete-modal").await?;
    exercise_confirmation_keyboard(
        &h,
        "#groom-modal",
        "#modal-confirm",
        "#modal-cancel",
        "groom-modal-title",
    )
    .await?;

    click_row_menu_item(&h, "card-delete", "#delete-card-delete").await?;
    h.wait_for_selector("#groom-modal", TIMEOUT).await?;
    h.click("#modal-confirm").await?;
    h.wait_for_text("#groom-empty", "No cards match", TIMEOUT)
        .await?;
    h.screenshot("04_groom/delete-done").await?;
    if store
        .get_card(user_id, "card-delete")
        .await
        .map_err(store_err)?
        .is_some()
    {
        return Err(Error::message("store row should be gone after delete"));
    }
    Ok(())
}

/// Deleting the last row of page 2 lands back on page 1 with the
/// refreshed count. The single-row second page is constructed relative
/// to the calibrated viewport fit (seed plenty, measure, trim to fit+1,
/// reload).
#[tokio::test]
#[ignore = "browser"]
async fn delete_last_item_on_page_goes_back() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    seed_page_cards(&store, user_id, 30, "card-q").await?;

    goto_groom(&h).await?;
    let fit = wait_for_calibration(&h).await?;
    for i in (fit + 2)..=30 {
        store
            .delete_card(user_id, &format!("card-q{i:02}"))
            .await
            .map_err(store_err)?;
    }
    h.goto("/groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;

    h.wait_for_text("#groom-page-info", &showing(0, fit, fit + 1), TIMEOUT)
        .await?;
    h.wait_for_selector("#groom-selected-Enabled", TIMEOUT)
        .await?;
    h.click("#groom-next").await?;
    h.wait_for_text("#groom-page-info", &showing(1, fit, fit + 1), TIMEOUT)
        .await?;
    if row_count(&h).await? != 1 {
        return Err(Error::message("page 2 should show exactly 1 row"));
    }

    let last_id = format!("card-q{:02}", fit + 1);
    click_row_menu_item(&h, &last_id, &format!("#delete-{last_id}")).await?;
    h.wait_for_selector("#groom-modal", TIMEOUT).await?;
    h.click("#modal-confirm").await?;
    h.wait_for_text("#groom-page-info", &showing(0, fit, fit), TIMEOUT)
        .await?;
    if row_count(&h).await? != fit {
        return Err(Error::message("should be back on page 1 with a full page"));
    }
    let (_cards, count) = store
        .search_cards(user_id, None, None, 0, 100)
        .await
        .map_err(store_err)?;
    if count != i64::try_from(fit).unwrap_or(i64::MAX) {
        return Err(Error::message(format!(
            "store should hold {fit} cards after the delete, holds {count}"
        )));
    }
    h.screenshot("04_groom/delete-last-item-back").await?;
    Ok(())
}

/// Reset progress: confirm modal, badge flips to `new`, and the store row
/// is rescheduled to `now + 30 min`.
#[tokio::test]
#[ignore = "browser"]
async fn reset_progress_with_confirm_modal() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    seed_card(
        &store,
        user_id,
        "card-reset",
        "Reset prompt",
        "Reset solution",
        CardState::Ok,
        now - 3_600_000,
        now + 3_600_000,
        false,
    )
    .await?;

    goto_groom(&h).await?;
    h.wait_for_text("#state-card-reset", "ok", TIMEOUT).await?;

    click_row_menu_item(&h, "card-reset", "#reset-card-reset").await?;
    h.wait_for_selector("#groom-modal", TIMEOUT).await?;
    let modal = h.text_content("#groom-modal").await?;
    if !modal.contains("Reset learning progress for this card?") || !modal.contains("Reset prompt")
    {
        return Err(Error::message(format!(
            "modal should ask about the reset, shows: {modal:?}"
        )));
    }
    h.screenshot("04_groom/reset-modal").await?;

    h.click("#modal-confirm").await?;
    h.wait_for_text("#state-card-reset", "new", TIMEOUT).await?;
    h.screenshot("04_groom/reset-done").await?;

    let card = store
        .get_card(user_id, "card-reset")
        .await
        .map_err(store_err)?
        .ok_or_else(|| Error::message("card-reset vanished"))?;
    if card.state != CardState::New {
        return Err(Error::message(format!(
            "state should be new after reset, is {:?}",
            card.state
        )));
    }
    // The server sets change_time = now and next_time = now + 30 min with
    // the same clock reading, so the difference is exact up to rounding.
    let waiting = card.next_time - card.change_time;
    if (waiting - 1_800_000).abs() > 3_000 {
        return Err(Error::message(format!(
            "next_time should be ≈ change_time + 1800000 ms, difference is {waiting} ms"
        )));
    }
    if card.next_time <= now_ms() {
        return Err(Error::message("next_time should be in the future"));
    }
    Ok(())
}

/// Cross-feature: a label created on the Labels page flows into the quiz
/// filter, and the card is quizzable (quiz default = everything
/// selected) until that label is deselected.
#[tokio::test]
#[ignore = "browser"]
async fn created_card_is_quizzable_until_filtered_out() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    store
        .ensure_label(user_id, "grammar")
        .await
        .map_err(store_err)?;

    // Create via the Add tab with the existing label.
    h.goto("/").await?;
    h.click("#tab-add-card").await?;
    h.wait_for_selector("#new-prompt", TIMEOUT).await?;
    h.type_into("#new-prompt", "Cross feature prompt").await?;
    h.type_into("#new-solution", "Cross feature solution")
        .await?;
    h.click("#editor-label-grammar").await?;
    h.click("#create-card").await?;
    h.wait_for_text("#add-card-confirmation", "Card created", TIMEOUT)
        .await?;

    // Make it due (new cards start with a 30-minute wait).
    let now = now_ms();
    let (cards, _) = store
        .search_cards(user_id, None, None, 0, 10)
        .await
        .map_err(store_err)?;
    let card = cards
        .into_iter()
        .next()
        .ok_or_else(|| Error::message("no card was created"))?;
    store
        .set_card_state(user_id, &card.id, CardState::New, now - 60_000, now - 1_000)
        .await
        .map_err(store_err)?;

    // The quiz's default selection is everything, so the card is due —
    // and its label is a filter checkbox.
    h.click("#tab-quiz").await?;
    h.wait_for_text("#quiz-prompt", "Cross feature prompt", TIMEOUT)
        .await?;
    h.click("#quiz-label-filter-button").await?;
    h.wait_for_selector("#quiz-label-grammar", TIMEOUT).await?;
    h.screenshot("04_groom/cross-quizzable").await?;

    // Deselecting it ends the quiz.
    wait_for_js(
        &h,
        "document.querySelector('#quiz-label-grammar')?.checked === !!document.querySelector('#quiz-selected-grammar')",
        TIMEOUT,
    )
    .await?;
    h.click("#quiz-label-grammar").await?;
    h.wait_for_text("#quiz-done", "no due cards match", TIMEOUT)
        .await?;
    h.click(".label-filter-backdrop").await?;
    wait_until_gone(&h, ".label-filter-panel", TIMEOUT).await?;
    Ok(())
}

/// Owner decision (2026-07-27): full delete stays available for learned
/// cards, but the confirmation must surface the existing progress. A new
/// (unlearned) card's modal shows no such warning.
#[tokio::test]
#[ignore = "browser"]
async fn delete_modal_warns_about_existing_progress() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    seed_card(
        &store,
        user_id,
        "card-learned",
        "Learned prompt",
        "Learned solution",
        CardState::Ok,
        now - 3_600_000,
        now + 86_400_000,
        false,
    )
    .await?;
    seed_card(
        &store,
        user_id,
        "card-fresh",
        "Fresh prompt",
        "Fresh solution",
        CardState::New,
        now,
        now + 60_000,
        false,
    )
    .await?;

    goto_groom(&h).await?;
    h.wait_for_selector("#groom-row-card-fresh", TIMEOUT)
        .await?;

    // Learned card: warning names the state and the permanence.
    click_row_menu_item(&h, "card-learned", "#delete-card-learned").await?;
    h.wait_for_selector("#modal-progress-warning", TIMEOUT)
        .await?;
    let warning = h.text_content("#modal-progress-warning").await?;
    if !warning.contains("learning progress") || !warning.contains("ok") {
        return Err(Error::message(format!(
            "warning should mention progress and state, shows: {warning:?}"
        )));
    }
    h.screenshot("04_groom/delete-modal-progress-warning")
        .await?;
    h.click("#modal-cancel").await?;
    wait_until_gone(&h, "#groom-modal", TIMEOUT).await?;

    // Fresh card: same modal, no warning.
    click_row_menu_item(&h, "card-fresh", "#delete-card-fresh").await?;
    h.wait_for_selector("#groom-modal", TIMEOUT).await?;
    let modal = h.text_content("#groom-modal").await?;
    if modal.contains("learning progress") {
        return Err(Error::message(format!(
            "new card's modal must not warn about progress, shows: {modal:?}"
        )));
    }
    h.click("#modal-cancel").await?;
    Ok(())
}

/// Row "⋯" overflow menu: closed initially, opens on the trigger with
/// both destructive actions (and tracks aria-expanded), dismisses on a
/// backdrop click without arming the modal, and closes again when an
/// item is chosen (which arms the confirm modal). Also pins the owner
/// requirement behind the redesign: the meta line — badges + due +
/// actions — stays on ONE line even at mobile width for the common
/// worst case (state `new` plus the long `Disabled` fixture label).
#[tokio::test]
#[ignore = "browser"]
async fn row_menu_opens_and_dismisses() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    seed_card(
        &store,
        user_id,
        "card-menu",
        "Menu prompt",
        "Menu solution",
        CardState::New,
        now,
        now + 60_000,
        true,
    )
    .await?;

    goto_groom(&h).await?;
    // Wait out the viewport-fit calibration: its corrective refetch
    // briefly replaces the rows with the Loading state, which would
    // race the one-shot evals below.
    wait_for_calibration(&h).await?;
    // The card is seeded with the long Disabled label (state `new` plus
    // that label is the widest badge combination); the first-usage
    // default selection (everything selected) lists it.
    h.wait_for_selector("#menu-card-menu", TIMEOUT).await?;
    if h.eval::<bool>("!!document.querySelector('.groom-menu')")
        .await?
    {
        return Err(Error::message("menu should start closed"));
    }
    if h.eval::<String>(
        "document.querySelector('#menu-card-menu').getAttribute('aria-expanded') ?? '<missing>'",
    )
    .await?
        != "false"
    {
        return Err(Error::message("aria-expanded should be false while closed"));
    }

    // One-line meta row, checked at desktop width and at 390px mobile
    // (state `new` plus the long Disabled fixture label is the common
    // widest combination).
    let probe = h.eval::<String>(META_PROBE).await?;
    if !probe.contains("\"same_line\":true") {
        return Err(Error::message(format!(
            "meta line wrapped at desktop width: {probe}"
        )));
    }
    h.set_viewport(390, 844).await?;
    // The viewport change makes the groom tab re-fit its page size (a
    // refetch briefly replaces the rows with the Loading state): wait
    // for the re-fit to settle before probing the row layout.
    wait_for_mobile_row_layout(&h).await?;
    h.wait_for_selector("#groom-row-card-menu", TIMEOUT).await?;
    let probe = h.eval::<String>(META_PROBE).await?;
    if !probe.contains("\"same_line\":true") {
        return Err(Error::message(format!(
            "meta line wrapped at 390px for a new + disabled card: {probe}"
        )));
    }

    // Open: both destructive actions show, aria-expanded follows.
    h.click("#menu-card-menu").await?;
    h.wait_for_selector("#reset-card-menu", TIMEOUT).await?;
    h.wait_for_selector("#delete-card-menu", TIMEOUT).await?;
    let has_trash_icon: bool = h
        .eval("!!document.querySelector('#delete-card-menu .icon-trash')")
        .await?;
    if !has_trash_icon {
        return Err(Error::message(
            "card delete menu item should use the shared trash icon",
        ));
    }
    if h.eval::<String>(
        "document.querySelector('#menu-card-menu').getAttribute('aria-expanded') ?? '<missing>'",
    )
    .await?
        != "true"
    {
        return Err(Error::message("aria-expanded should be true while open"));
    }
    h.screenshot("04_groom/row-menu-open").await?;

    // A backdrop click dismisses the menu without arming any modal.
    // (Dispatch on the backdrop itself: the element CENTER of the
    // full-viewport backdrop can sit under the now taller menu.)
    h.eval::<bool>("document.querySelector('.groom-menu-backdrop').click(); true")
        .await?;
    wait_until_gone(&h, ".groom-menu", TIMEOUT).await?;
    if h.eval::<bool>("!!document.querySelector('#groom-modal')")
        .await?
    {
        return Err(Error::message("backdrop dismiss must not arm the modal"));
    }

    // Choosing an item closes the menu and arms the confirm modal.
    h.click("#menu-card-menu").await?;
    h.wait_for_selector("#delete-card-menu", TIMEOUT).await?;
    h.click("#delete-card-menu").await?;
    wait_until_gone(&h, ".groom-menu", TIMEOUT).await?;
    h.wait_for_selector("#groom-modal", TIMEOUT).await?;
    h.click("#modal-cancel").await?;
    Ok(())
}

/// Viewport fit (owner wish 2026-07-31): the groom page size is the
/// number of rows that fill the viewport — the page needs no vertical
/// scrolling AND does not underfill (the leftover below the last row is
/// less than one row pitch).
#[tokio::test]
#[ignore = "browser"]
async fn viewport_fit_fills_page_without_scroll_or_underfill() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    seed_page_cards(&store, user_id, 30, "card-fit-").await?;

    goto_groom(&h).await?;
    let fit = wait_for_calibration(&h).await?;
    if !(2..30).contains(&fit) {
        return Err(Error::message(format!(
            "test premise: the calibrated page size should be 2..30, is {fit}"
        )));
    }
    h.wait_for_text("#groom-page-info", &showing(0, fit, 30), TIMEOUT)
        .await?;
    if row_count(&h).await? != fit {
        return Err(Error::message(
            "the first page should show exactly the fitted rows",
        ));
    }
    // No vertical scrolling needed (1 px of sub-pixel slack allowed).
    if !h
        .eval::<bool>("document.scrollingElement.scrollHeight - window.innerHeight <= 1")
        .await?
    {
        return Err(Error::message(
            "the fitted page should not need vertical scrolling",
        ));
    }
    // No underfill: the slack below the last row (beyond the normal app
    // gap) cannot hold another row.
    let pitch = h
        .eval::<f64>(
            "(() => { \
             const rows = document.querySelectorAll('.groom-row'); \
             return rows[1].getBoundingClientRect().top - rows[0].getBoundingClientRect().top; \
             })()",
        )
        .await?;
    let slack = h
        .eval::<f64>(
            "(() => { \
             const rows = document.querySelectorAll('.groom-row'); \
             const last = rows[rows.length - 1].getBoundingClientRect(); \
             const footer = document.querySelector('.bottom').getBoundingClientRect(); \
             const gap = parseFloat(getComputedStyle(document.querySelector('.app')).rowGap); \
             return footer.top - last.bottom - gap; \
             })()",
        )
        .await?;
    if slack >= pitch {
        return Err(Error::message(format!(
            "underfill: another row (pitch {pitch}px) would fit into the slack {slack}px"
        )));
    }
    h.screenshot("04_groom/viewport-fit").await?;
    Ok(())
}

/// The fit sums per-row heights (prompts clamp at two lines, so rows
/// come in two heights): a page mixing one- and two-line prompts still
/// fills the viewport exactly — no scroll, and the leftover holds no
/// further row of any height (adversarial review 2026-07-31:
/// uniform-only seeding could not see the off-by-one).
#[tokio::test]
#[ignore = "browser"]
async fn viewport_fit_handles_mixed_row_heights() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    // Every third prompt carries a newline, so its row is one text line
    // taller than its neighbors'. The pattern STARTS with a tall row
    // (i % 3 == 1): the underfill assertion below compares the slack
    // against the tallest RENDERED pitch, which only bounds the next
    // row's height when a tall row is guaranteed on the page.
    let now = now_ms();
    for i in 1..=30_usize {
        let offset = i64::try_from(i).unwrap_or(i64::MAX) * 60_000;
        let prompt = if i % 3 == 1 {
            format!("Tall {i:02}\nsecond line")
        } else {
            format!("Short {i:02}")
        };
        seed_card(
            &store,
            user_id,
            &format!("card-m{i:02}"),
            &prompt,
            "S",
            CardState::New,
            now,
            now + offset,
            false,
        )
        .await?;
    }

    goto_groom(&h).await?;
    let fit = wait_for_calibration(&h).await?;
    if !(2..30).contains(&fit) {
        return Err(Error::message(format!(
            "test premise: the calibrated page size should be 2..30, is {fit}"
        )));
    }
    h.wait_for_text("#groom-page-info", &showing(0, fit, 30), TIMEOUT)
        .await?;
    if row_count(&h).await? != fit {
        return Err(Error::message(
            "the first page should show exactly the fitted rows",
        ));
    }
    if !h
        .eval::<bool>("document.scrollingElement.scrollHeight - window.innerHeight <= 1")
        .await?
    {
        return Err(Error::message(
            "the fitted mixed-height page should not need vertical scrolling",
        ));
    }
    // The leftover holds no further row of any height. (Every third row
    // is tall, so the tallest rendered pitch is an upper bound on the
    // next row's height.)
    let max_pitch = h
        .eval::<f64>(
            "(() => { \
             const rows = [...document.querySelectorAll('.groom-row')] \
             .map(r => r.getBoundingClientRect().height); \
             const gap = parseFloat(getComputedStyle(document.getElementById('groom-results')).rowGap); \
             return Math.max(...rows) + gap; \
             })()",
        )
        .await?;
    let slack = h
        .eval::<f64>(
            "(() => { \
             const rows = document.querySelectorAll('.groom-row'); \
             const last = rows[rows.length - 1].getBoundingClientRect(); \
             const footer = document.querySelector('.bottom').getBoundingClientRect(); \
             const gap = parseFloat(getComputedStyle(document.querySelector('.app')).rowGap); \
             return footer.top - last.bottom - gap; \
             })()",
        )
        .await?;
    if slack >= max_pitch {
        return Err(Error::message(format!(
            "underfill: another row (tallest pitch {max_pitch}px) would fit into the slack {slack}px"
        )));
    }
    h.screenshot("04_groom/viewport-fit-mixed").await?;
    Ok(())
}

/// Resizing the window re-fits the page size (debounced) — and keeps the
/// EXACT top card: the list is offset-based, so a re-fit only changes
/// how many cards show below the top one, never which card is on top
/// (owner feedback 2026-07-31).
#[tokio::test]
#[ignore = "browser"]
async fn resize_refits_and_keeps_anchor() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    seed_page_cards(&store, user_id, 30, "card-r").await?;

    goto_groom(&h).await?;
    let fit1 = wait_for_calibration(&h).await?;
    if fit1 < 3 {
        return Err(Error::message(format!(
            "test premise: the initial fit should be at least 3 rows, is {fit1}"
        )));
    }
    // Step one window forward, then shrink the window: the fit shrinks,
    // the offset stays, so the top card is exactly the same.
    h.click("#groom-next").await?;
    h.wait_for_text("#groom-page-info", &showing(1, fit1, 30), TIMEOUT)
        .await?;
    let anchor = format!("P{:02}", fit1 + 1);

    h.set_viewport(1280, 500).await?;
    let fit2 = wait_for_refit(&h, fit1).await?;
    if fit2 >= fit1 {
        return Err(Error::message(format!(
            "shrinking the window should shrink the fit ({fit1} -> {fit2})"
        )));
    }
    h.wait_for_text("#groom-page-info", &showing_at(fit1, fit2, 30), TIMEOUT)
        .await?;
    if row_count(&h).await? != fit2 {
        return Err(Error::message(
            "the re-fitted page should show exactly fit2 rows",
        ));
    }
    let top = h
        .eval::<String>("document.querySelector('.groom-row .groom-prompt').textContent ?? ''")
        .await?;
    if top != anchor {
        return Err(Error::message(format!(
            "the top card must stay {anchor} after the re-fit, is {top:?}"
        )));
    }
    if !h
        .eval::<bool>("document.scrollingElement.scrollHeight - window.innerHeight <= 1")
        .await?
    {
        return Err(Error::message(
            "the re-fitted page should not need vertical scrolling",
        ));
    }
    Ok(())
}

/// Sticky chrome (owner wish 2026-07-31): the header (logo + tabs) is
/// pinned on every page, and the groom search/filter + paging bar stay
/// directly below it — so the rare page that still scrolls (here forced
/// with a tiny viewport) keeps every control reachable.
#[tokio::test]
#[ignore = "browser"]
async fn sticky_chrome_keeps_header_and_controls_pinned() -> Result<()> {
    let h = TestHarness::start().await?;
    // Keep the responsive header visible for this probe. At desktop width
    // the persistent sidebar owns the chrome and `.top` is intentionally
    // display:none; the drawer breakpoint is the state whose sticky header
    // and groom controls this test needs to measure.
    // The groom chrome itself is taller than the old 280px probe after the
    // permanent labels row; keep enough viewport for it to remain pinned.
    h.set_viewport(900, 550).await?;
    let (store, user_id) = seed_store(&h).await?;
    // The fit pass deliberately removes overflow from the first page. Load
    // short rows first, then add taller rows after calibration: the next
    // window must overflow, which gives the sticky chrome a real scroll
    // surface to protect.
    seed_page_cards(&store, user_id, 3, "card-s").await?;

    h.goto("/groom").await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    let fit = wait_for_calibration(&h).await?;
    if fit >= 10 {
        return Err(Error::message(format!(
            "test premise: the short fixture should produce multiple pages, is {fit}"
        )));
    }
    let long_prompt = "A deliberately long prompt that wraps to a second line so a later groom window is taller than the calibrated first window. ".repeat(30);
    let later = now_ms();
    for i in 4..=20 {
        let mut labels = vec!["Enabled".to_owned()];
        labels.extend((0..60).map(|j| format!("Tall-{i}-{j}")));
        store
            .insert_card(&NewCard {
                user_id,
                id: format!("card-s{i:02}"),
                prompt: long_prompt.clone(),
                solution: "Long solution".to_owned(),
                state: CardState::New,
                change_time: later,
                next_time: later + i64::from(i) * 60_000,
                labels,
            })
            .await
            .map_err(store_err)?;
    }
    // The first page was already calibrated against the short cards, so the
    // newly inserted long cards become the intentionally overflowing page.
    h.click("#groom-next").await?;
    h.wait_for_text("#groom-page-info", &showing_at(fit, fit, 20), TIMEOUT)
        .await?;
    h.click("#groom-next").await?;
    h.wait_for_text("#groom-page-info", &showing_at(fit * 2, fit, 20), TIMEOUT)
        .await?;
    if !h
        .eval::<bool>("document.scrollingElement.scrollHeight > window.innerHeight + 1")
        .await?
    {
        let metrics = h
            .eval::<String>(
                "JSON.stringify({scroll: document.scrollingElement.scrollHeight, inner: window.innerHeight, fit: document.querySelectorAll('.groom-row').length, rows: [...document.querySelectorAll('.groom-row')].map(r => Math.round(r.getBoundingClientRect().height)), app: Math.round(document.querySelector('.app').getBoundingClientRect().height), results: Math.round(document.querySelector('#groom-results').getBoundingClientRect().height)})",
            )
            .await?;
        return Err(Error::message(format!(
            "test premise: the later window should overflow even after the fit ({metrics})"
        )));
    }
    h.eval::<bool>("window.scrollTo(0, document.scrollingElement.scrollHeight); true")
        .await?;
    wait_scrolled(&h).await?;
    let probe = h
        .eval::<Vec<f64>>(
            "(() => { \
             const top = document.querySelector('.top').getBoundingClientRect(); \
             const head = document.querySelector('.groom-head').getBoundingClientRect(); \
             return [top.top, top.bottom, head.top]; \
             })()",
        )
        .await?;
    if probe[0].abs() > 1.0 {
        return Err(Error::message(format!(
            "the header should stay pinned at the viewport top, is at {}px",
            probe[0]
        )));
    }
    if (probe[2] - probe[1]).abs() > 1.0 {
        return Err(Error::message(format!(
            "the groom chrome should sit directly below the header (header bottom {}px, chrome top {}px)",
            probe[1], probe[2]
        )));
    }
    // The pinned paging buttons still work while scrolled to the bottom.
    h.click("#groom-prev").await?;
    h.wait_for_text("#groom-page-info", &showing(1, fit, 20), TIMEOUT)
        .await?;
    h.screenshot("04_groom/sticky-scrolled").await?;

    // The header is sticky on the other tabs too: the Add card editor
    // overflows this viewport as well.
    h.goto("/add").await?;
    h.wait_for_selector("#new-prompt", TIMEOUT).await?;
    if !h
        .eval::<bool>("document.scrollingElement.scrollHeight > window.innerHeight + 1")
        .await?
    {
        return Err(Error::message(
            "test premise: the editor should overflow the tiny viewport",
        ));
    }
    h.eval::<bool>("window.scrollTo(0, document.scrollingElement.scrollHeight); true")
        .await?;
    wait_scrolled(&h).await?;
    let top_top = h
        .eval::<f64>("document.querySelector('.top').getBoundingClientRect().top")
        .await?;
    if top_top.abs() > 1.0 {
        return Err(Error::message(format!(
            "the header should stay pinned on the Add tab too, is at {top_top}px"
        )));
    }
    Ok(())
}

/// The pre-labels `flasher-groom-filter` key is simply dropped when
/// seen (owner decision 2026-08-01): label names carry no semantics, so
/// there is nothing meaningful to translate its value into — the
/// first-usage default (everything selected) applies instead.
#[tokio::test]
#[ignore = "browser"]
async fn old_groom_filter_key_is_dropped_not_translated() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    for (id, prompt, disabled) in [("card-old-a", "Alpha", true), ("card-old-b", "Beta", false)] {
        seed_card(
            &store,
            user_id,
            id,
            prompt,
            "S",
            CardState::New,
            now,
            now + 60_000,
            disabled,
        )
        .await?;
    }

    // Boot once (fresh profile), plant the legacy key, reload.
    goto_groom(&h).await?;
    h.wait_for_selector("#groom-search", TIMEOUT).await?;
    h.eval::<bool>("localStorage.setItem('flasher-groom-filter', 'disabled'); true")
        .await?;
    h.goto("/groom").await?;

    // The legacy value is ignored: the default (everything selected)
    // shows both cards, and the old key is gone. (Text waits, not one-
    // shot reads: the viewport-fit calibration's corrective refetch
    // briefly replaces the rows with the Loading state.)
    h.wait_for_text("#groom-page-info", "showing 1–2 of 2", TIMEOUT)
        .await?;
    h.wait_for_text("#groom-results", "Alpha", TIMEOUT).await?;
    h.wait_for_text("#groom-results", "Beta", TIMEOUT).await?;
    let old_key = h
        .eval::<String>("localStorage.getItem('flasher-groom-filter') ?? '<gone>'")
        .await?;
    if old_key != "<gone>" {
        return Err(Error::message(format!(
            "the legacy key should be removed when seen, is {old_key:?}"
        )));
    }
    Ok(())
}

/// The row's Edit button opens the shared card editor: checkboxes are
/// pre-checked from the card's labels, arbitrary sets are saved (both
/// labels → both badges, back to one), and Save stays disabled while
/// nothing is checked.
#[tokio::test]
#[ignore = "browser"]
async fn row_labels_button_edits_the_cards_labels() -> Result<()> {
    let h = TestHarness::start().await?;
    let (store, user_id) = seed_store(&h).await?;
    let now = now_ms();
    seed_card(
        &store,
        user_id,
        "card-edit",
        "Edit labels prompt",
        "S",
        CardState::New,
        now,
        now + 60_000,
        true,
    )
    .await?;

    // Labels exist only once used: mint "Enabled" BEFORE the page loads
    // (its labels fetch happens at mount) so the shared editor can offer
    // it (the card itself starts with only the Disabled label).
    store
        .ensure_label(user_id, "Enabled")
        .await
        .map_err(store_err)?;

    goto_groom(&h).await?;
    h.wait_for_selector("#groom-row-card-edit", TIMEOUT).await?;

    // The editor opens with the card's labels pre-checked (Disabled
    // only) and the prompt in the title.
    h.click("#edit-card-edit").await?;
    h.wait_for_selector("#editor-prompt", TIMEOUT).await?;
    wait_for_field_value(&h, "#editor-prompt", "Edit labels prompt").await?;
    // The labels list fetches after mount; wait for the checkboxes.
    h.wait_for_selector("#editor-labels .label-filter-item input", TIMEOUT)
        .await?;
    if !h
        .eval::<bool>("document.querySelector('#editor-label-Disabled').checked")
        .await?
    {
        return Err(Error::message("the Disabled checkbox should start checked"));
    }
    if h.eval::<bool>("document.querySelector('#editor-label-Enabled').checked")
        .await?
    {
        return Err(Error::message(
            "the Enabled checkbox should start unchecked",
        ));
    }

    // Uncheck everything: Save disables (a label-less card would be
    // invisible to every union filter; the server rejects it too).
    h.click("#editor-label-Disabled").await?;
    if !h
        .eval::<bool>("document.querySelector('#editor-save').disabled")
        .await?
    {
        return Err(Error::message(
            "Save should be disabled with nothing checked",
        ));
    }
    h.screenshot("04_groom/labels-modal").await?;

    // Give the card BOTH labels and save: both badges appear, the store
    // follows.
    h.click("#editor-label-Disabled").await?;
    h.click("#editor-label-Enabled").await?;
    h.click("#editor-save").await?;
    h.wait_for_selector("#label-Enabled-card-edit", TIMEOUT)
        .await?;
    h.wait_for_selector("#label-Disabled-card-edit", TIMEOUT)
        .await?;
    let card = store
        .get_card(user_id, "card-edit")
        .await
        .map_err(store_err)?
        .ok_or_else(|| Error::message("card-edit vanished"))?;
    if card.labels != ["Disabled".to_owned(), "Enabled".to_owned()] {
        return Err(Error::message(format!(
            "store should hold both labels, holds {:?}",
            card.labels
        )));
    }

    // Back to Disabled only via the editor.
    h.click("#edit-card-edit").await?;
    h.wait_for_selector("#editor-prompt", TIMEOUT).await?;
    wait_for_field_value(&h, "#editor-prompt", "Edit labels prompt").await?;
    h.wait_for_selector("#editor-labels .label-filter-item input", TIMEOUT)
        .await?;
    h.click("#editor-label-Enabled").await?;
    h.click("#editor-save").await?;
    wait_until_gone(&h, "#label-Enabled-card-edit", TIMEOUT).await?;
    h.wait_for_selector("#label-Disabled-card-edit", TIMEOUT)
        .await?;
    Ok(())
}

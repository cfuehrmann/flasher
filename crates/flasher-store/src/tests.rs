//! Observable-behavior tests for `Store`, run against real `SQLite`
//! (in-memory, plus one tempfile-backed test for `connect`).

use super::{
    AppliedMigration, Card, CardState, DeleteLabel, Error, LEGACY_MIGRATION_METADATA, Label,
    NewCard, SetCardState, Store,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Independent wall clock for tests (deliberately not `now_millis`, so a
/// `now_millis` mutant can't move both the reference and the value under test).
fn wall_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Owned label-name list for filter/attach arguments.
fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| (*name).to_owned()).collect()
}

/// Sorted file names in `<db_dir>/backups` (empty when it does not exist).
fn backup_names(db_dir: &std::path::Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let backups = db_dir.join("backups");
    if !backups.exists() {
        return Ok(Vec::new());
    }
    let mut found: Vec<String> = std::fs::read_dir(&backups)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    found.sort();
    Ok(found)
}

/// The `-wal` sidecar path for a database file.
fn wal_path(path: &std::path::Path) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("{}-wal", path.display()))
}

/// Opens the database file at `path` alone (no `-wal` sibling needed)
/// and asserts `PRAGMA integrity_check` returns `ok`.
async fn assert_integrity_ok(path: &std::path::Path) -> TestResult {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(options)
        .await?;
    let verdict: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await?;
    pool.close().await;
    assert_eq!(verdict, "ok", "integrity_check for {}", path.display());
    Ok(())
}

/// Rewinds a current-schema store to the exact `0005`-only state:
/// the `0006` schema effects are undone and its migration row removed,
/// so the next connect has exactly one migration pending.
async fn downgrade_to_0005_only(store: &Store) -> TestResult {
    restore_pre_issue_137_schema(store).await?;
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 6")
        .execute(store.pool())
        .await?;
    Ok(())
}

fn card(id: &str, prompt: &str, solution: &str, state: CardState, change: i64, next: i64) -> Card {
    Card {
        id: id.to_owned(),
        prompt: prompt.to_owned(),
        solution: solution.to_owned(),
        state,
        change_time: change,
        next_time: next,
        revision: 0,
        labels: names(&["A"]),
    }
}

fn with_revision(mut card: Card, revision: i64) -> Card {
    card.revision = revision;
    card
}

fn new_card(user_id: i64, id: &str) -> NewCard {
    let c = card(
        id,
        &format!("prompt {id}"),
        &format!("solution {id}"),
        CardState::New,
        1_000,
        2_000,
    );
    NewCard {
        user_id,
        id: c.id,
        prompt: c.prompt,
        solution: c.solution,
        state: c.state,
        change_time: c.change_time,
        next_time: c.next_time,
        labels: c.labels,
    }
}

async fn restore_pre_issue_137_schema(store: &Store) -> TestResult {
    sqlx::query("DROP TABLE card_edit_drafts")
        .execute(store.pool())
        .await?;
    sqlx::query("DROP TABLE new_card_drafts")
        .execute(store.pool())
        .await?;
    sqlx::query("ALTER TABLE cards DROP COLUMN revision")
        .execute(store.pool())
        .await?;
    sqlx::query(
        "CREATE TABLE autosaves (
             user_id INTEGER PRIMARY KEY REFERENCES users (id),
             prompt TEXT NOT NULL,
             solution TEXT NOT NULL,
             updated_at INTEGER NOT NULL,
             card_id TEXT
         )",
    )
    .execute(store.pool())
    .await?;
    Ok(())
}

#[tokio::test]
async fn create_and_get_user() -> TestResult {
    let store = Store::connect_in_memory().await?;

    let user = store.create_user("Alice").await?;
    assert_eq!(user.username, "Alice");
    assert!(user.id > 0);
    assert!(user.created_at > 0);

    // Lookup is case-insensitive (COLLATE NOCASE).
    let fetched = store.get_user_by_name("alice").await?;
    assert_eq!(fetched, Some(user));

    assert_eq!(store.get_user_by_name("bob").await?, None);
    assert_eq!(store.count_users().await?, 1);

    // Duplicate name (even with different case) is rejected.
    assert!(store.create_user("ALICE").await.is_err());
    Ok(())
}

#[tokio::test]
async fn get_user_by_id_finds_existing_and_misses_unknown() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    let id = user.id;
    assert_eq!(store.get_user_by_id(id).await?, Some(user));
    assert_eq!(store.get_user_by_id(id + 1).await?, None);
    Ok(())
}

#[tokio::test]
async fn upsert_user_is_idempotent() -> TestResult {
    let store = Store::connect_in_memory().await?;

    let first = store.upsert_user_at("bob", 42).await?;
    assert_eq!(first.created_at, 42);

    // Re-upserting keeps the original row, including created_at.
    let second = store.upsert_user_at("bob", 99).await?;
    assert_eq!(second, first);
    assert_eq!(store.count_users().await?, 1);

    // The clock-based variant works too.
    let third = store.upsert_user("carol").await?;
    assert!(third.created_at > 0);
    assert_eq!(store.count_users().await?, 2);
    Ok(())
}

#[tokio::test]
async fn insert_and_get_card() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    for (id, state) in [
        ("c-new", CardState::New),
        ("c-ok", CardState::Ok),
        ("c-failed", CardState::Failed),
    ] {
        let mut c = new_card(user.id, id);
        c.state = state;
        if id == "c-failed" {
            c.labels = names(&["B"]);
        }
        store.insert_card(&c).await?;

        let fetched = store.get_card(user.id, id).await?;
        let mut expected = card(
            id,
            &format!("prompt {id}"),
            &format!("solution {id}"),
            state,
            1_000,
            2_000,
        );
        expected.labels = c.labels.clone();
        assert_eq!(fetched, Some(expected));
    }

    // Another user does not see the card.
    let other = store.create_user("bob").await?;
    assert_eq!(store.get_card(other.id, "c-new").await?, None);
    assert_eq!(store.get_card(user.id, "nope").await?, None);
    Ok(())
}

#[tokio::test]
async fn upsert_card_replaces_all_fields() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    store
        .upsert_card(user.id, &card("c1", "old p", "old s", CardState::New, 1, 2))
        .await?;
    let mut updated = card("c1", "new p", "new s", CardState::Ok, 3, 4);
    updated.labels = names(&["B"]);
    store.upsert_card(user.id, &updated).await?;

    assert_eq!(store.get_card(user.id, "c1").await?, Some(updated));
    Ok(())
}

#[tokio::test]
async fn update_card_fields_is_partial() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    store.insert_card(&new_card(user.id, "c1")).await?;

    let updated = store
        .update_card_fields(user.id, "c1", Some("changed"), None)
        .await?;
    assert_eq!(updated.as_ref().map(|c| c.prompt.as_str()), Some("changed"));
    assert_eq!(
        updated.as_ref().map(|c| c.solution.as_str()),
        Some("solution c1")
    );

    // Updating nothing still returns the card, unchanged (labels intact).
    let updated = store.update_card_fields(user.id, "c1", None, None).await?;
    assert_eq!(updated.as_ref().map(|c| c.prompt.as_str()), Some("changed"));
    assert_eq!(
        updated.as_ref().map(|c| c.labels.as_slice()),
        Some(names(&["A"]).as_slice())
    );

    // Unknown card / wrong user.
    assert_eq!(
        store
            .update_card_fields(user.id, "nope", Some("x"), None)
            .await?,
        None
    );
    let other = store.create_user("bob").await?;
    assert_eq!(
        store
            .update_card_fields(other.id, "c1", Some("x"), None)
            .await?,
        None
    );
    Ok(())
}

/// A fresh user has NO labels (owner decision 2026-08-01: label names
/// carry no semantics and nothing is seeded — labels come into
/// existence when cards are created with them).
#[tokio::test]
async fn fresh_user_has_no_labels() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    let other = store.upsert_user("bob").await?;
    for id in [user.id, other.id] {
        assert_eq!(store.labels(id).await?, Vec::<Label>::new());
    }
    Ok(())
}

#[tokio::test]
async fn label_crud_is_scoped_and_delete_requires_confirmation_when_used() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    let other = store.create_user("bob").await?;

    let created = store.create_label(user.id, "Topics").await?;
    assert_eq!(created.name, "Topics");
    assert_eq!(created.card_count, 0);
    assert_eq!(store.labels(other.id).await?, Vec::new());

    let mut card = new_card(user.id, "c-label");
    card.labels = names(&["Topics"]);
    store.insert_card(&card).await?;

    let unused = store.create_label(user.id, "Unused").await?;
    assert_eq!(
        store.delete_label(user.id, unused.id, false).await?,
        DeleteLabel::Deleted(0)
    );

    let renamed = store
        .rename_label(user.id, created.id, "Subjects")
        .await?
        .ok_or("label vanished during rename")?;
    assert_eq!(renamed.name, "Subjects");
    assert_eq!(
        store.rename_label(other.id, created.id, "Nope").await?,
        None
    );

    let labels = store.labels(user.id).await?;
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].card_count, 1);

    assert_eq!(
        store.delete_label(user.id, created.id, false).await?,
        DeleteLabel::InUse(1)
    );
    assert_eq!(store.labels(user.id).await?.len(), 1);
    assert_eq!(
        store.delete_label(other.id, created.id, true).await?,
        DeleteLabel::NotFound
    );
    assert_eq!(
        store.delete_label(user.id, created.id, true).await?,
        DeleteLabel::Deleted(1)
    );
    assert_eq!(store.labels(user.id).await?, Vec::<Label>::new());
    assert_eq!(
        store.get_card(user.id, "c-label").await?.map(|c| c.labels),
        Some(Vec::new())
    );
    assert_eq!(
        store.delete_label(user.id, created.id, true).await?,
        DeleteLabel::NotFound
    );
    Ok(())
}

#[tokio::test]
async fn label_rename_and_delete_rewrite_drafts() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    let label = store.create_label(user.id, "Topics").await?;
    let mut card = new_card(user.id, "c-label-draft");
    card.labels = names(&["Topics", "Other"]);
    store.insert_card(&card).await?;
    store
        .put_card_edit_draft(
            user.id,
            &card.id,
            0,
            "edit prompt",
            "edit solution",
            &names(&["Topics", "Other"]),
            2_000,
        )
        .await?;

    store
        .rename_label(user.id, label.id, "Subjects")
        .await?
        .ok_or("label vanished during rename")?;
    assert_eq!(
        store
            .get_card_edit_draft(user.id, &card.id)
            .await?
            .ok_or("edit draft vanished")?
            .labels,
        names(&["Subjects", "Other"])
    );

    assert_eq!(
        store.delete_label(user.id, label.id, true).await?,
        DeleteLabel::Deleted(1)
    );
    assert_eq!(
        store
            .get_card_edit_draft(user.id, &card.id)
            .await?
            .ok_or("edit draft vanished")?
            .labels,
        names(&["Other"])
    );
    Ok(())
}

/// Label-set replacement: flips the set, rejects unknown labels and an
/// empty set (a label-less card would be invisible to every union
/// filter), and is scoped to the owning user.
#[tokio::test]
async fn set_card_labels_replaces_set_and_validates() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    store.insert_card(&new_card(user.id, "c1")).await?;
    // The card insert created "A" on demand; "B" is minted explicitly
    // (nothing is seeded — labels exist only once used).
    store.ensure_label(user.id, "B").await?;

    let updated = store
        .set_card_labels(user.id, "c1", &names(&["B"]))
        .await?
        .ok_or("card vanished")?;
    assert_eq!(updated.labels, names(&["B"]));

    // Both labels at once (union-filtered either way).
    let updated = store
        .set_card_labels(user.id, "c1", &names(&["A", "B"]))
        .await?
        .ok_or("card vanished")?;
    assert_eq!(updated.labels, names(&["A", "B"]));

    // A user with exactly ONE label can set that very label (a
    // `!=`-mutated existence check would reject it whenever no second,
    // differing label exists).
    let single = store.create_user("single").await?;
    store.insert_card(&new_card(single.id, "solo")).await?;
    let updated = store
        .set_card_labels(single.id, "solo", &names(&["A"]))
        .await?
        .ok_or("card vanished")?;
    assert_eq!(updated.labels, names(&["A"]));

    // Unknown label → error, and the set is left untouched.
    let Err(err) = store
        .set_card_labels(user.id, "c1", &names(&["Nope"]))
        .await
    else {
        return Err("unknown label must fail".into());
    };
    assert!(matches!(err, Error::UnknownLabel(_)));
    assert_eq!(
        store
            .get_card(user.id, "c1")
            .await?
            .ok_or("card vanished")?
            .labels,
        names(&["A", "B"])
    );

    // Empty set → error (a label-less card would be invisible).
    let Err(err) = store.set_card_labels(user.id, "c1", &[]).await else {
        return Err("empty label set must fail".into());
    };
    assert!(matches!(err, Error::EmptyLabelSet));

    // Wrong user / unknown card → None.
    let other = store.create_user("bob").await?;
    assert_eq!(
        store
            .set_card_labels(other.id, "c1", &names(&["A"]))
            .await?,
        None
    );
    assert_eq!(
        store
            .set_card_labels(user.id, "nope", &names(&["A"]))
            .await?,
        None
    );
    Ok(())
}

#[tokio::test]
async fn set_card_state_updates_state_and_times() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    store.insert_card(&new_card(user.id, "c1")).await?;

    let updated = store
        .set_card_state(user.id, "c1", CardState::Failed, 5_000, 9_000)
        .await?;
    assert_eq!(
        updated,
        Some(with_revision(
            card(
                "c1",
                "prompt c1",
                "solution c1",
                CardState::Failed,
                5_000,
                9_000
            ),
            1
        ))
    );

    // Unknown card and wrong user both yield None and change nothing.
    assert_eq!(
        store
            .set_card_state(user.id, "nope", CardState::Ok, 0, 0)
            .await?,
        None
    );
    let other = store.create_user("bob").await?;
    assert_eq!(
        store
            .set_card_state(other.id, "c1", CardState::Ok, 0, 0)
            .await?,
        None
    );
    Ok(())
}

#[tokio::test]
async fn set_card_state_if_unchanged_is_a_compare_and_set() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    store.insert_card(&new_card(user.id, "c1")).await?;

    // Matching change_time: the update is applied.
    let applied = store
        .set_card_state_if_unchanged(user.id, "c1", CardState::Ok, 5_000, 9_000, 1_000)
        .await?;
    assert_eq!(
        applied,
        SetCardState::Applied(with_revision(
            card(
                "c1",
                "prompt c1",
                "solution c1",
                CardState::Ok,
                5_000,
                9_000
            ),
            1
        ))
    );

    // Stale expected value: nothing changes and the current row comes back.
    let stale = store
        .set_card_state_if_unchanged(user.id, "c1", CardState::Failed, 6_000, 6_000, 1_000)
        .await?;
    assert_eq!(
        stale,
        SetCardState::Stale(with_revision(
            card(
                "c1",
                "prompt c1",
                "solution c1",
                CardState::Ok,
                5_000,
                9_000
            ),
            1
        ))
    );
    assert_eq!(
        store.get_card(user.id, "c1").await?,
        Some(with_revision(
            card(
                "c1",
                "prompt c1",
                "solution c1",
                CardState::Ok,
                5_000,
                9_000
            ),
            1
        ))
    );

    // Unknown card and wrong user both yield NotFound and change nothing.
    assert_eq!(
        store
            .set_card_state_if_unchanged(user.id, "nope", CardState::Ok, 0, 0, 1_000)
            .await?,
        SetCardState::NotFound
    );
    let other = store.create_user("bob").await?;
    assert_eq!(
        store
            .set_card_state_if_unchanged(other.id, "c1", CardState::Ok, 0, 0, 5_000)
            .await?,
        SetCardState::NotFound
    );
    Ok(())
}

#[tokio::test]
async fn delete_card_only_for_owner() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    let other = store.create_user("bob").await?;
    store.insert_card(&new_card(user.id, "c1")).await?;

    assert!(!store.delete_card(other.id, "c1").await?);
    assert!(store.delete_card(user.id, "c1").await?);
    assert!(!store.delete_card(user.id, "c1").await?);
    assert_eq!(store.get_card(user.id, "c1").await?, None);
    Ok(())
}

#[tokio::test]
async fn search_cards_filters_orders_and_pages() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    // Ordering: `next_time` ascending (most due first), `id` breaks
    // ties; `disabled` is deliberately not a sort key (owner decision
    // 2026-07-31: the groom list must not re-sort on toggle).
    let mut c1 = new_card(user.id, "c1");
    c1.prompt = "Rust borrow checker".to_owned();
    c1.solution = "lifetimes".to_owned();
    c1.next_time = 200;
    store.insert_card(&c1).await?;

    let mut c2 = new_card(user.id, "c2");
    c2.prompt = "SQL joins".to_owned();
    c2.solution = "combine tables".to_owned();
    c2.next_time = 100;
    store.insert_card(&c2).await?;

    let mut c3 = new_card(user.id, "c3");
    c3.prompt = "ownership".to_owned();
    c3.solution = "RUST moves values".to_owned();
    c3.next_time = 50;
    c3.labels = names(&["B"]);
    store.insert_card(&c3).await?;

    let mut c4 = new_card(user.id, "c4");
    c4.prompt = "unrelated".to_owned();
    c4.solution = "nothing".to_owned();
    c4.next_time = 10;
    store.insert_card(&c4).await?;

    // Case-insensitive substring on prompt or solution; c3 (next_time
    // 50) sorts before c1 (next_time 200) even though c3 is disabled.
    let (hits, count) = store
        .search_cards(user.id, Some("rust"), None, 0, 10)
        .await?;
    assert_eq!(count, 2);
    assert_eq!(
        hits.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["c3", "c1"]
    );

    // Paging: page 1 (skip 0, limit 1) and page 2 (skip 1, limit 1).
    let (page1, count) = store
        .search_cards(user.id, Some("rust"), None, 0, 1)
        .await?;
    assert_eq!(count, 2);
    assert_eq!(page1.len(), 1);
    assert_eq!(page1[0].id, "c3");
    let (page2, _) = store
        .search_cards(user.id, Some("rust"), None, 1, 1)
        .await?;
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].id, "c1");

    // No search matches everything: next_time asc, disabled or not
    // (c4, c3, c2, c1).
    let (all, count) = store.search_cards(user.id, None, None, 0, 10).await?;
    assert_eq!(count, 4);
    assert_eq!(
        all.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["c4", "c3", "c2", "c1"]
    );

    // Empty search behaves like None.
    let (all, count) = store.search_cards(user.id, Some(""), None, 0, 10).await?;
    assert_eq!(count, 4);
    assert_eq!(all.len(), 4);

    // Old-SQL LIKE metacharacters have no special meaning anymore.
    let (hits, count) = store
        .search_cards(user.id, Some("100%"), None, 0, 10)
        .await?;
    assert_eq!(count, 0);
    assert_eq!(hits, Vec::<Card>::new());

    // Other users see nothing.
    let other = store.create_user("bob").await?;
    let (_, count) = store.search_cards(other.id, None, None, 0, 10).await?;
    assert_eq!(count, 0);
    Ok(())
}

/// The label filter (union semantics; labels replaced the `disabled`
/// flag, owner decision 2026-08-01): a card matches when it carries ANY
/// selected label — also the count and in combination with the search
/// text —, `None` filters nothing, `Some([])` matches nothing.
#[tokio::test]
async fn search_cards_filters_by_labels() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    let mut enabled_match = new_card(user.id, "c1");
    enabled_match.prompt = "rust enabled".to_owned();
    store.insert_card(&enabled_match).await?;

    let mut disabled_match = new_card(user.id, "c2");
    disabled_match.prompt = "rust disabled".to_owned();
    disabled_match.labels = names(&["B"]);
    store.insert_card(&disabled_match).await?;

    let mut disabled_other = new_card(user.id, "c3");
    disabled_other.prompt = "unrelated".to_owned();
    disabled_other.labels = names(&["B"]);
    store.insert_card(&disabled_other).await?;

    let (hits, count) = store
        .search_cards(user.id, None, Some(&names(&["A"])), 0, 10)
        .await?;
    assert_eq!(count, 1);
    assert_eq!(
        hits.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["c1"]
    );

    let (hits, count) = store
        .search_cards(user.id, None, Some(&names(&["B"])), 0, 10)
        .await?;
    assert_eq!(count, 2);
    assert_eq!(
        hits.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["c2", "c3"]
    );

    // Union of both = everything; no filter = everything; empty = nothing.
    let (_, count) = store
        .search_cards(user.id, None, Some(&names(&["A", "B"])), 0, 10)
        .await?;
    assert_eq!(count, 3);
    let (_, count) = store.search_cards(user.id, None, None, 0, 10).await?;
    assert_eq!(count, 3);
    let (_, count) = store.search_cards(user.id, None, Some(&[]), 0, 10).await?;
    assert_eq!(count, 0);

    // The filter composes with the search text.
    let (hits, count) = store
        .search_cards(user.id, Some("rust"), Some(&names(&["B"])), 0, 10)
        .await?;
    assert_eq!(count, 1);
    assert_eq!(hits[0].id, "c2");
    Ok(())
}

#[tokio::test]
async fn search_cards_breaks_next_time_ties_by_id() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    // Same next_time for all three: the id alone must make the order
    // fully deterministic (insertion order deliberately scrambled).
    for id in ["c-b", "c-c", "c-a"] {
        let mut card = new_card(user.id, id);
        card.next_time = 42;
        store.insert_card(&card).await?;
    }

    let (all, count) = store.search_cards(user.id, None, None, 0, 10).await?;
    assert_eq!(count, 3);
    assert_eq!(
        all.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["c-a", "c-b", "c-c"]
    );
    Ok(())
}

#[tokio::test]
async fn search_cards_folds_full_unicode_case() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    let mut c1 = new_card(user.id, "c1");
    c1.prompt = "Äpfel und Birnen".to_owned();
    store.insert_card(&c1).await?;

    // SQLite LIKE folds ASCII only and would miss this; the reference
    // semantics (OrdinalIgnoreCase) fold full Unicode.
    let (hits, count) = store
        .search_cards(user.id, Some("äpfel"), None, 0, 10)
        .await?;
    assert_eq!(count, 1);
    assert_eq!(hits[0].id, "c1");
    let (_, count) = store
        .search_cards(user.id, Some("ÄPFEL"), None, 0, 10)
        .await?;
    assert_eq!(count, 1);
    Ok(())
}

#[tokio::test]
async fn next_card_picks_earliest_due_card_with_any_label() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    let enabled = names(&["A"]);

    // due, second-earliest
    let mut due_later = new_card(user.id, "due-later");
    due_later.next_time = 500;
    store.insert_card(&due_later).await?;

    // due, earliest -> winner
    let mut due_first = new_card(user.id, "due-first");
    due_first.next_time = 100;
    store.insert_card(&due_first).await?;

    // due, but only carries the Disabled label
    let mut disabled = new_card(user.id, "disabled");
    disabled.next_time = 50;
    disabled.labels = names(&["B"]);
    store.insert_card(&disabled).await?;

    // enabled but not yet due
    let mut future = new_card(user.id, "future");
    future.next_time = 10_000;
    store.insert_card(&future).await?;

    let next = store.next_card(user.id, 1_000, Some(&enabled)).await?;
    assert_eq!(next.map(|c| c.id), Some("due-first".to_owned()));

    // Before the earliest next_time there is nothing to review.
    assert_eq!(store.next_card(user.id, 99, Some(&enabled)).await?, None);

    // Label "B" finds only the card carrying it (union semantics).
    let next = store
        .next_card(user.id, 1_000, Some(&names(&["B"])))
        .await?;
    assert_eq!(next.map(|c| c.id), Some("disabled".to_owned()));
    // Both labels = the union; an empty selection yields no card; no
    // filter at all (`None`) also just takes the earliest due card.
    let next = store
        .next_card(user.id, 1_000, Some(&names(&["A", "B"])))
        .await?;
    assert_eq!(next.map(|c| c.id), Some("disabled".to_owned()));
    assert_eq!(store.next_card(user.id, 1_000, Some(&[])).await?, None);
    let next = store.next_card(user.id, 1_000, None).await?;
    assert_eq!(next.map(|c| c.id), Some("disabled".to_owned()));

    // state does not matter, only labels/next_time.
    store
        .set_card_state(user.id, "due-first", CardState::Ok, 600, 5_000)
        .await?;
    let next = store.next_card(user.id, 1_000, Some(&enabled)).await?;
    assert_eq!(next.map(|c| c.id), Some("due-later".to_owned()));

    // A 'new' card is treated like any other.
    store
        .set_card_state(user.id, "due-later", CardState::New, 600, 700)
        .await?;
    let next = store.next_card(user.id, 1_000, Some(&enabled)).await?;
    assert_eq!(next.map(|c| c.id), Some("due-later".to_owned()));
    Ok(())
}

#[tokio::test]
async fn new_card_draft_roundtrip() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    assert_eq!(store.get_new_card_draft(user.id).await?, None);
    assert!(!store.delete_new_card_draft(user.id).await?);

    store.put_new_card_draft(user.id, "p", "s", 1_000).await?;
    let draft = store.get_new_card_draft(user.id).await?;
    assert_eq!(
        draft
            .as_ref()
            .map(|a| { (a.prompt.as_str(), a.solution.as_str(), a.updated_at) }),
        Some(("p", "s", 1_000))
    );

    // Same content again: updated_at is kept (idempotent re-apply).
    store.put_new_card_draft(user.id, "p", "s", 2_000).await?;
    let draft = store.get_new_card_draft(user.id).await?;
    assert_eq!(draft.as_ref().map(|a| a.updated_at), Some(1_000));

    // Changed content: updated_at is bumped.
    store.put_new_card_draft(user.id, "p2", "s", 3_000).await?;
    let draft = store.get_new_card_draft(user.id).await?;
    assert_eq!(
        draft.as_ref().map(|a| (a.prompt.as_str(), a.updated_at)),
        Some(("p2", 3_000))
    );

    assert!(store.delete_new_card_draft(user.id).await?);
    assert_eq!(store.get_new_card_draft(user.id).await?, None);
    Ok(())
}

#[tokio::test]
async fn creating_a_card_consumes_its_new_card_draft_atomically() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    store
        .put_new_card_draft(user.id, "draft prompt", "draft solution", 1_000)
        .await?;
    let card = new_card(user.id, "created");

    store.insert_card_and_delete_new_card_draft(&card).await?;
    assert!(store.get_new_card_draft(user.id).await?.is_none());
    assert_eq!(
        store
            .get_card(user.id, "created")
            .await?
            .map(|card| card.labels),
        Some(names(&["A"]))
    );
    Ok(())
}

#[tokio::test]
async fn edit_drafts_are_per_card_and_commit_atomically() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;
    store.insert_card(&new_card(user.id, "card-1")).await?;
    store.insert_card(&new_card(user.id, "card-2")).await?;

    store
        .put_card_edit_draft(user.id, "card-1", 0, "p1", "s1", &names(&["A"]), 1_000)
        .await?;
    store
        .put_card_edit_draft(user.id, "card-2", 0, "p2", "s2", &names(&["A"]), 2_000)
        .await?;
    let draft = store.get_card_edit_draft(user.id, "card-1").await?;
    assert_eq!(
        draft
            .as_ref()
            .map(|a| (a.card_id.as_str(), a.prompt.as_str())),
        Some(("card-1", "p1"))
    );
    assert_eq!(store.list_card_edit_drafts(user.id).await?.len(), 2);
    assert!(store.get_new_card_draft(user.id).await?.is_none());

    let saved = store
        .save_card_edit(
            user.id,
            "card-1",
            0,
            "committed",
            "answer",
            &names(&["A", "A"]),
        )
        .await?;
    let super::SaveCardEdit::Applied(saved_card) = saved else {
        return Err("edit should be applied".into());
    };
    assert_eq!(saved_card.labels, names(&["A"]));
    assert!(
        store
            .get_card_edit_draft(user.id, "card-1")
            .await?
            .is_none()
    );
    assert_eq!(
        store.get_card(user.id, "card-1").await?.map(|c| c.prompt),
        Some("committed".to_owned())
    );
    assert!(store.delete_card_edit_draft(user.id, "card-2").await?);
    assert!(!store.delete_card_edit_draft(user.id, "card-2").await?);
    Ok(())
}

#[tokio::test]
async fn connect_creates_dirs_and_persists() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("nested/deeper/flasher.sqlite");

    let user_id;
    {
        let store = Store::connect(&path).await?;
        let user = store.create_user("alice").await?;
        user_id = user.id;
        store.insert_card(&new_card(user.id, "c1")).await?;
    }

    assert!(path.exists());

    // Reopening the file keeps the data (WAL checkpointed on close).
    let store = Store::connect(&path).await?;
    let fetched = store.get_card(user_id, "c1").await?;
    assert_eq!(fetched.map(|c| c.prompt), Some("prompt c1".to_owned()));
    Ok(())
}

#[tokio::test]
async fn reconnects_of_current_schema_create_no_backups_and_evict_none() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    // First connect creates the database; nothing to back up yet.
    let store = Store::connect(&path).await?;
    store.create_user("alice").await?;
    assert!(!dir.path().join("backups").exists());
    drop(store);

    // A genuine pre-migration backup from an earlier upgrade exists.
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups)?;
    let genuine = backups.join("flasher.sqlite-20200101-000000.db");
    std::fs::write(&genuine, b"genuine pre-migration snapshot")?;

    // 12 routine reconnects of the current-schema database must create
    // no new backup and must not evict the genuine one.
    for _ in 0..12 {
        let store = Store::connect(&path).await?;
        assert!(store.get_user_by_name("alice").await?.is_some());
        drop(store);
    }
    assert_eq!(
        backup_names(dir.path())?,
        ["flasher.sqlite-20200101-000000.db"],
        "routine reconnects created or evicted a backup"
    );
    assert_eq!(std::fs::read(&genuine)?, b"genuine pre-migration snapshot");
    Ok(())
}

#[tokio::test]
async fn pending_migration_creates_one_integrity_checked_backup() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        store.create_user("alice").await?;
        downgrade_to_0005_only(&store).await?;
    }

    // Reconnecting with 0006 pending creates exactly one backup.
    let store = Store::connect(&path).await?;
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(store.pool())
            .await?;
    assert_eq!(versions, [5, 6]);
    drop(store);

    let found = backup_names(dir.path())?;
    assert_eq!(found.len(), 1, "backups: {found:?}");
    let name = &found[0];
    assert!(
        name.starts_with("flasher.sqlite-")
            && std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("db")),
        "unexpected backup name: {name}"
    );
    // The first-choice name carries no collision suffix: exactly
    // "flasher.sqlite-" + "yyyymmdd-hhmmss" + ".db".
    assert_eq!(name.len(), 33, "unexpected backup name form: {name}");
    assert_eq!(&name[23..24], "-", "unexpected backup name form: {name}");
    let backup = dir.path().join("backups").join(name);
    assert!(std::fs::metadata(&backup)?.len() > 0);
    assert_integrity_ok(&backup).await?;

    // The backup holds the pre-migration (0005-only) state.
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&backup)
        .create_if_missing(false);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(options)
        .await?;
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await?;
    assert_eq!(versions, [5]);
    let username: String =
        sqlx::query_scalar("SELECT username FROM users WHERE username = 'alice'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(username, "alice");
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn empty_database_file_gets_no_backup() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");
    std::fs::write(&path, b"")?;

    // A pre-existing but empty file is a brand-new database: migrations
    // run, but there is nothing worth backing up.
    let store = Store::connect(&path).await?;
    store.create_user("alice").await?;
    drop(store);
    assert!(!dir.path().join("backups").exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn failed_backup_surfaces_error_and_leaves_no_partial_snapshot() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");
    {
        let store = Store::connect(&path).await?;
        downgrade_to_0005_only(&store).await?;
    }

    // A read-only backups directory makes VACUUM INTO fail.
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups)?;
    std::fs::set_permissions(&backups, std::fs::Permissions::from_mode(0o500))?;
    let result = Store::connect(&path).await;
    std::fs::set_permissions(&backups, std::fs::Permissions::from_mode(0o700))?;

    assert!(
        matches!(result, Err(Error::Sqlx(_))),
        "connect must fail when the pre-migration backup cannot be written"
    );
    assert_eq!(
        backup_names(dir.path())?,
        Vec::<String>::new(),
        "no partial snapshot may be left behind"
    );
    Ok(())
}

#[tokio::test]
async fn pre_migration_backup_includes_committed_uncheckpointed_wal_frames() -> TestResult {
    use sqlx::ConnectOptions as _;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        store.create_user("alice").await?;
        downgrade_to_0005_only(&store).await?;
    }

    // A second, raw connection commits a row that lives only in the WAL
    // (no checkpoint: the connection stays open and the WAL is tiny).
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(false)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .foreign_keys(true);
    let mut wal_connection = options.connect().await?;
    sqlx::query("INSERT INTO users (username, created_at) VALUES ('walonly', 7000)")
        .execute(&mut wal_connection)
        .await?;
    let wal_len = std::fs::metadata(wal_path(&path))?.len();
    assert!(wal_len > 0, "committed row must sit in a non-empty -wal");

    // Trigger the pending-migration connect while the WAL connection is
    // still open, so the row cannot have been checkpointed into the
    // main file by a clean close.
    let store = Store::connect(&path).await?;
    assert!(
        store.get_user_by_name("walonly").await?.is_some(),
        "migration connect must see the WAL-committed row"
    );
    drop(store);
    drop(wal_connection);

    // Open the created backup file ALONE: copy its bytes to a fresh
    // directory with no -wal/-shm siblings, then open that copy.
    let found = backup_names(dir.path())?;
    assert_eq!(found.len(), 1, "backups: {found:?}");
    let isolated_dir = tempfile::tempdir()?;
    let isolated = isolated_dir.path().join("backup-alone.db");
    std::fs::copy(dir.path().join("backups").join(&found[0]), &isolated)?;
    assert!(!wal_path(&isolated).exists());
    assert_integrity_ok(&isolated).await?;

    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&isolated)
        .create_if_missing(false);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(options)
        .await?;
    let walonly: Option<String> =
        sqlx::query_scalar("SELECT username FROM users WHERE username = 'walonly'")
            .fetch_optional(&pool)
            .await?;
    assert_eq!(
        walonly.as_deref(),
        Some("walonly"),
        "WAL-only committed row must be present in the standalone backup"
    );
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn fresh_database_has_only_target_scoped_draft_tables() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(store.pool())
            .await?;
    assert_eq!(versions, [5, 6]);

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master
         WHERE type = 'table' AND name IN ('autosaves', 'new_card_drafts', 'card_edit_drafts')
         ORDER BY name",
    )
    .fetch_all(store.pool())
    .await?;
    assert_eq!(tables, ["card_edit_drafts", "new_card_drafts"]);

    let card_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('cards')")
            .fetch_all(store.pool())
            .await?;
    assert!(card_columns.iter().any(|column| column == "revision"));
    Ok(())
}

#[tokio::test]
async fn squashes_the_current_legacy_migration_history() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");
    let user_id;

    {
        let store = Store::connect(&path).await?;
        let user = store.create_user("alice").await?;
        user_id = user.id;
        store.insert_card(&new_card(user.id, "c1")).await?;

        // Simulate the production/development database just before the
        // baseline release: current schema, old SQLx history.
        // The real connection has also applied issue #137's migration, so
        // restore the exact 0005 schema shape before changing its history.
        restore_pre_issue_137_schema(&store).await?;
        sqlx::query(
            "INSERT INTO autosaves (user_id, prompt, solution, updated_at, card_id)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(user_id)
        .bind("recovered prompt")
        .bind("recovered solution")
        .bind(3_000_i64)
        .bind("c1")
        .execute(store.pool())
        .await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for (version, description, checksum) in LEGACY_MIGRATION_METADATA {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, 1, ?, 0)",
            )
            .bind(version)
            .bind(description)
            .bind(checksum)
            .execute(store.pool())
            .await?;
        }
    }

    let store = Store::connect(&path).await?;
    // The legacy squash counts as pending migration work: exactly one
    // pre-migration backup must have been taken before it ran.
    let squash_backups = backup_names(dir.path())?;
    assert_eq!(squash_backups.len(), 1, "backups: {squash_backups:?}");
    assert_integrity_ok(&dir.path().join("backups").join(&squash_backups[0])).await?;
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(store.pool())
            .await?;
    assert_eq!(versions, [5, 6]);
    assert_eq!(
        store.get_card(user_id, "c1").await?.map(|card| card.id),
        Some("c1".to_owned())
    );
    assert_eq!(
        store
            .get_card_edit_draft(user_id, "c1")
            .await?
            .ok_or("legacy edit draft was not migrated")?
            .labels,
        names(&["A"])
    );
    assert!(store.get_new_card_draft(user_id).await?.is_none());
    let autosaves: i64 = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'autosaves'
         )",
    )
    .fetch_one(store.pool())
    .await?;
    assert_eq!(autosaves, 0);
    let revision: i64 = sqlx::query_scalar("SELECT revision FROM cards WHERE id = 'c1'")
        .fetch_one(store.pool())
        .await?;
    assert_eq!(revision, 0);

    // A second open must see an already-current 0005+0006 history as-is,
    // and must not take another backup.
    drop(store);
    let reopened = Store::connect(&path).await?;
    assert_eq!(backup_names(dir.path())?.len(), 1);
    assert_eq!(
        reopened
            .get_card_edit_draft(user_id, "c1")
            .await?
            .ok_or("edit draft disappeared after reopening")?
            .prompt,
        "recovered prompt"
    );
    Ok(())
}

#[tokio::test]
async fn migrates_a_legacy_new_card_autosave_and_reopens_it() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");
    let user_id;

    {
        let store = Store::connect(&path).await?;
        let user = store.create_user("alice").await?;
        user_id = user.id;
        restore_pre_issue_137_schema(&store).await?;
        sqlx::query(
            "INSERT INTO autosaves (user_id, prompt, solution, updated_at, card_id)
             VALUES (?, ?, ?, ?, NULL)",
        )
        .bind(user_id)
        .bind("new recovered prompt")
        .bind("new recovered solution")
        .bind(4_000_i64)
        .execute(store.pool())
        .await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for (version, description, checksum) in LEGACY_MIGRATION_METADATA {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, 1, ?, 0)",
            )
            .bind(version)
            .bind(description)
            .bind(checksum)
            .execute(store.pool())
            .await?;
        }
    }

    let store = Store::connect(&path).await?;
    let draft = store
        .get_new_card_draft(user_id)
        .await?
        .ok_or("legacy new-card draft was not migrated")?;
    assert_eq!(draft.prompt, "new recovered prompt");
    assert_eq!(draft.solution, "new recovered solution");
    assert!(
        store
            .get_card_edit_draft(user_id, "missing")
            .await?
            .is_none()
    );
    drop(store);

    let reopened = Store::connect(&path).await?;
    assert_eq!(
        reopened
            .get_new_card_draft(user_id)
            .await?
            .ok_or("new-card draft disappeared after reopening")?
            .prompt,
        "new recovered prompt"
    );
    Ok(())
}

#[tokio::test]
async fn drops_a_legacy_edit_autosave_for_another_users_card() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        let owner = store.create_user("alice").await?;
        let other = store.create_user("bob").await?;
        store.insert_card(&new_card(other.id, "other-card")).await?;
        restore_pre_issue_137_schema(&store).await?;
        sqlx::query(
            "INSERT INTO autosaves (user_id, prompt, solution, updated_at, card_id)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(owner.id)
        .bind("should not leak")
        .bind("should not leak")
        .bind(5_000_i64)
        .bind("other-card")
        .execute(store.pool())
        .await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for (version, description, checksum) in LEGACY_MIGRATION_METADATA {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, 1, ?, 0)",
            )
            .bind(version)
            .bind(description)
            .bind(checksum)
            .execute(store.pool())
            .await?;
        }
    }

    let store = Store::connect(&path).await?;
    let owner = store
        .get_user_by_name("alice")
        .await?
        .ok_or("owner disappeared")?;
    assert!(
        store
            .get_card_edit_draft(owner.id, "other-card")
            .await?
            .is_none()
    );
    assert!(store.get_new_card_draft(owner.id).await?.is_none());
    Ok(())
}

#[test]
fn legacy_migration_metadata_requires_every_authentic_field() {
    let valid = LEGACY_MIGRATION_METADATA
        .into_iter()
        .map(|(version, description, checksum)| AppliedMigration {
            version,
            description: description.to_owned(),
            success: true,
            checksum: checksum.to_vec(),
        })
        .collect::<Vec<_>>();
    assert!(super::legacy_metadata_is_authentic(&valid));
    assert!(!super::legacy_metadata_is_authentic(&[]));

    let mutations: [fn(&mut AppliedMigration); 4] = [
        |row: &mut AppliedMigration| row.version += 1,
        |row: &mut AppliedMigration| row.description.push('x'),
        |row: &mut AppliedMigration| row.success = false,
        |row: &mut AppliedMigration| row.checksum[0] ^= 1,
    ];
    for mutate in mutations {
        let mut invalid = valid.clone();
        mutate(&mut invalid[0]);
        assert!(!super::legacy_metadata_is_authentic(&invalid));
    }
}

#[tokio::test]
async fn legacy_schema_validation_checks_columns_indexes_and_foreign_keys() -> TestResult {
    let store = Store::connect_in_memory().await?;
    restore_pre_issue_137_schema(&store).await?;
    assert!(super::current_schema_is_present(store.pool()).await?);
    assert!(
        super::has_index_with_columns(store.pool(), "labels", &["user_id", "name"], true,).await?
    );
    assert!(!super::has_index_with_columns(store.pool(), "cards", &["user_id"], false,).await?);
    assert!(
        !super::has_index_with_columns(store.pool(), "cards", &["next_time", "user_id"], false,)
            .await?
    );
    assert!(
        super::has_foreign_key(store.pool(), "card_labels", "card_id", "cards", "CASCADE",).await?
    );
    assert!(
        !super::has_foreign_key(store.pool(), "card_labels", "card_id", "cards", "NO ACTION",)
            .await?
    );

    sqlx::query("DROP INDEX idx_cards_user_next_time")
        .execute(store.pool())
        .await?;
    assert!(!super::current_schema_is_present(store.pool()).await?);

    let store = Store::connect_in_memory().await?;
    restore_pre_issue_137_schema(&store).await?;
    sqlx::query("ALTER TABLE passkeys RENAME COLUMN last_used_at TO obsolete_column")
        .execute(store.pool())
        .await?;
    assert!(!super::current_schema_is_present(store.pool()).await?);
    Ok(())
}

#[tokio::test]
async fn refuses_to_stamp_an_existing_database_without_migration_history() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        sqlx::query("DROP TABLE _sqlx_migrations")
            .execute(store.pool())
            .await?;
    }

    assert!(matches!(
        Store::connect(&path).await,
        Err(Error::MigrationHistoryNotCurrent)
    ));
    Ok(())
}

#[tokio::test]
async fn refuses_to_squash_legacy_metadata_with_a_bad_checksum() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        restore_pre_issue_137_schema(&store).await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for (version, description, _) in LEGACY_MIGRATION_METADATA {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, 1, ?, 0)",
            )
            .bind(version)
            .bind(description)
            .bind(vec![0_u8; 48])
            .execute(store.pool())
            .await?;
        }
    }

    assert!(matches!(
        Store::connect(&path).await,
        Err(Error::MigrationHistoryNotCurrent)
    ));
    Ok(())
}

#[tokio::test]
async fn refuses_to_squash_an_unsuccessful_legacy_migration() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        restore_pre_issue_137_schema(&store).await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for (version, description, checksum) in LEGACY_MIGRATION_METADATA {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, ?, ?, 0)",
            )
            .bind(version)
            .bind(description)
            .bind(i64::from(version != 4))
            .bind(checksum)
            .execute(store.pool())
            .await?;
        }
    }

    assert!(matches!(
        Store::connect(&path).await,
        Err(Error::MigrationHistoryNotCurrent)
    ));
    Ok(())
}

#[tokio::test]
async fn refuses_to_squash_a_schema_without_the_label_uniqueness_constraint() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        sqlx::query("DROP TABLE card_labels")
            .execute(store.pool())
            .await?;
        sqlx::query("DROP TABLE labels")
            .execute(store.pool())
            .await?;
        sqlx::query(
            "CREATE TABLE labels (
                 id INTEGER PRIMARY KEY,
                 user_id INTEGER NOT NULL REFERENCES users (id),
                 name TEXT NOT NULL
             )",
        )
        .execute(store.pool())
        .await?;
        sqlx::query("CREATE UNIQUE INDEX fake_label_uniqueness ON labels (user_id, name, id)")
            .execute(store.pool())
            .await?;
        sqlx::query(
            "CREATE TABLE card_labels (
                 card_id TEXT NOT NULL REFERENCES cards (id) ON DELETE CASCADE,
                 label_id INTEGER NOT NULL REFERENCES labels (id) ON DELETE CASCADE,
                 PRIMARY KEY (card_id, label_id)
             )",
        )
        .execute(store.pool())
        .await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for (version, description, checksum) in LEGACY_MIGRATION_METADATA {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, 1, ?, 0)",
            )
            .bind(version)
            .bind(description)
            .bind(checksum)
            .execute(store.pool())
            .await?;
        }
    }

    assert!(matches!(
        Store::connect(&path).await,
        Err(Error::MigrationHistoryNotCurrent)
    ));
    Ok(())
}

#[tokio::test]
async fn refuses_to_squash_a_schema_without_the_label_foreign_key() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        sqlx::query("DROP TABLE card_labels")
            .execute(store.pool())
            .await?;
        sqlx::query("DROP TABLE labels")
            .execute(store.pool())
            .await?;
        sqlx::query(
            "CREATE TABLE labels (
                 id INTEGER PRIMARY KEY,
                 user_id INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 UNIQUE (user_id, name)
             )",
        )
        .execute(store.pool())
        .await?;
        sqlx::query(
            "CREATE TABLE card_labels (
                 card_id TEXT NOT NULL REFERENCES cards (id) ON DELETE CASCADE,
                 label_id INTEGER NOT NULL REFERENCES labels (id) ON DELETE CASCADE,
                 PRIMARY KEY (card_id, label_id)
             )",
        )
        .execute(store.pool())
        .await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for (version, description, checksum) in LEGACY_MIGRATION_METADATA {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, 1, ?, 0)",
            )
            .bind(version)
            .bind(description)
            .bind(checksum)
            .execute(store.pool())
            .await?;
        }
    }

    assert!(matches!(
        Store::connect(&path).await,
        Err(Error::MigrationHistoryNotCurrent)
    ));
    Ok(())
}

#[tokio::test]
async fn refuses_to_squash_an_older_migration_history() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for version in 1..=3 {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, 1, ?, 0)",
            )
            .bind(version)
            .bind(format!("legacy {version}"))
            .bind(vec![0_u8; 48])
            .execute(store.pool())
            .await?;
        }
    }

    assert!(matches!(
        Store::connect(&path).await,
        Err(Error::MigrationHistoryNotCurrent)
    ));
    Ok(())
}

#[tokio::test]
async fn refuses_to_squash_legacy_history_with_an_outdated_schema() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        restore_pre_issue_137_schema(&store).await?;
        // Keep the table present but remove one required current-schema
        // column that is not covered by an index. This distinguishes a real
        // shape check from a table-only check and catches an inverted column
        // comparison.
        sqlx::query("ALTER TABLE passkeys RENAME COLUMN last_used_at TO obsolete_column")
            .execute(store.pool())
            .await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(store.pool())
            .await?;
        for (version, description, checksum) in LEGACY_MIGRATION_METADATA {
            sqlx::query(
                "INSERT INTO _sqlx_migrations
                 (version, description, installed_on, success, checksum, execution_time)
                 VALUES (?, ?, CURRENT_TIMESTAMP, 1, ?, 0)",
            )
            .bind(version)
            .bind(description)
            .bind(checksum)
            .execute(store.pool())
            .await?;
        }
    }

    assert!(matches!(
        Store::connect(&path).await,
        Err(Error::MigrationHistoryNotCurrent)
    ));
    Ok(())
}

#[tokio::test]
async fn backup_rotation_keeps_only_the_newest_ten() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");
    let store = Store::connect(&path).await?;
    drop(store);

    // 12 stale backups with chronological names, plus one backup of an
    // unrelated database that rotation must not touch.
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups)?;
    for i in 0..12 {
        std::fs::write(
            backups.join(format!("flasher.sqlite-20200101-0000{i:02}.db")),
            b"old",
        )?;
    }
    std::fs::write(backups.join("other.db-20200101-000000.db"), b"other")?;

    // A routine reconnect of the current-schema database writes no
    // backup and prunes nothing.
    let store = Store::connect(&path).await?;
    drop(store);
    let names = backup_names(dir.path())?;
    assert_eq!(names.len(), 13, "12 stale + the unrelated one: {names:?}");

    // A reconnect with a migration pending writes one fresh backup and
    // prunes the oldest of ours, keeping the newest ten.
    {
        let store = Store::connect(&path).await?;
        downgrade_to_0005_only(&store).await?;
    }
    let _store = Store::connect(&path).await?;
    let names = backup_names(dir.path())?;
    assert_eq!(names.len(), 11, "10 of ours + the unrelated one: {names:?}");
    assert_eq!(names[0], "flasher.sqlite-20200101-000003.db");
    assert!(names.iter().any(|n| n == "other.db-20200101-000000.db"));
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("flasher.sqlite-2") && !n.starts_with("flasher.sqlite-2020")),
        "the fresh backup survived: {names:?}"
    );
    Ok(())
}

#[tokio::test]
async fn unknown_future_migration_fails_before_any_backup_and_preserves_existing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    {
        let store = Store::connect(&path).await?;
        store.create_user("alice").await?;
        // A migration this build does not know (e.g. written by a newer
        // binary): history validation must reject it.
        sqlx::query(
            "INSERT INTO _sqlx_migrations
             (version, description, installed_on, success, checksum, execution_time)
             VALUES (7, 'future migration', CURRENT_TIMESTAMP, 1, ?, 0)",
        )
        .bind(vec![7_u8; 48])
        .execute(store.pool())
        .await?;
    }

    // A genuine pre-migration backup from an earlier upgrade exists.
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups)?;
    let genuine = backups.join("flasher.sqlite-20200101-000000.db");
    std::fs::write(&genuine, b"genuine pre-migration snapshot")?;

    // Repeated refused startups (systemd `Restart=on-failure`) must
    // fail loudly each time without creating or evicting any backup.
    for _ in 0..3 {
        assert!(matches!(
            Store::connect(&path).await,
            Err(Error::MigrationHistoryNotCurrent)
        ));
    }
    assert_eq!(
        backup_names(dir.path())?,
        ["flasher.sqlite-20200101-000000.db"],
        "refused startup created or evicted a backup"
    );
    assert_eq!(std::fs::read(&genuine)?, b"genuine pre-migration snapshot");
    Ok(())
}

#[tokio::test]
async fn close_awaits_pool_shutdown_and_checkpoints_the_wal() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("flasher.sqlite");

    let store = Store::connect(&path).await?;
    store.create_user("alice").await?;
    store.close().await;

    // The awaited close checkpointed the WAL and shut the pool down:
    // no non-empty `-wal` remains and further queries fail.
    let wal_len = std::fs::metadata(wal_path(&path)).map_or(0, |metadata| metadata.len());
    assert_eq!(wal_len, 0, "WAL must be checkpointed by close().await");
    assert!(store.count_users().await.is_err());
    Ok(())
}

#[test]
fn backup_rotation_prunes_the_oldest_same_second_backup_first() -> TestResult {
    let dir = tempfile::tempdir()?;
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups)?;
    let stamp = "20200101-000000";
    std::fs::write(backups.join(format!("flasher.sqlite-{stamp}.db")), b"b")?;
    for suffix in 1..=10 {
        std::fs::write(
            backups.join(format!("flasher.sqlite-{stamp}-{suffix}.db")),
            b"b",
        )?;
    }

    super::prune_backups(&backups, "flasher.sqlite")?;

    let names = backup_names(dir.path())?;
    assert_eq!(names.len(), 10, "backups: {names:?}");
    assert!(
        !names
            .iter()
            .any(|n| n == &format!("flasher.sqlite-{stamp}.db")),
        "the oldest (unsuffixed) backup must be pruned: {names:?}"
    );
    assert!(
        names
            .iter()
            .any(|n| n == &format!("flasher.sqlite-{stamp}-10.db")),
        "the newest (-10) backup must survive: {names:?}"
    );
    Ok(())
}

#[test]
fn backup_sort_key_orders_the_suffix_numerically() {
    let key = super::backup_sort_key;
    let stamp = "20200101-000000";
    assert_eq!(
        key("flasher.sqlite", &format!("flasher.sqlite-{stamp}.db")),
        (stamp.to_owned(), 0)
    );
    assert_eq!(
        key("flasher.sqlite", &format!("flasher.sqlite-{stamp}-1.db")),
        (stamp.to_owned(), 1)
    );
    assert_eq!(
        key("flasher.sqlite", &format!("flasher.sqlite-{stamp}-2.db")),
        (stamp.to_owned(), 2)
    );
    assert_eq!(
        key("flasher.sqlite", &format!("flasher.sqlite-{stamp}-10.db")),
        (stamp.to_owned(), 10)
    );
    assert_eq!(
        key("flasher.sqlite", &format!("flasher.sqlite-{stamp}-2.DB")),
        (stamp.to_owned(), 2)
    );
    // A non-numeric suffix, an over-long timestamp, and a trailing
    // dash are not creation suffixes: the whole stem sorts with 0.
    assert_eq!(
        key("flasher.sqlite", &format!("flasher.sqlite-{stamp}-x.db")),
        (format!("{stamp}-x"), 0)
    );
    assert_eq!(
        key("flasher.sqlite", "flasher.sqlite-20200101-0000000-5.db"),
        ("20200101-0000000-5".to_owned(), 0)
    );
    assert_eq!(
        key("flasher.sqlite", &format!("flasher.sqlite-{stamp}-.db")),
        (format!("{stamp}-"), 0)
    );
    // A different database name is not stripped at all.
    assert_eq!(
        key("flasher.sqlite", &format!("other-{stamp}.db")),
        (format!("other-{stamp}.db"), 0)
    );
    // Only a `.db` extension is stripped: another extension keeps the
    // whole body (its `-3.txt` tail is not a numeric suffix).
    assert_eq!(
        key("flasher.sqlite", &format!("flasher.sqlite-{stamp}-3.txt")),
        (format!("{stamp}-3.txt"), 0)
    );
    // Bodies shorter than the extension, and a body that is exactly
    // the extension, keep/shed exactly as coded.
    assert_eq!(
        key("flasher.sqlite", "flasher.sqlite-x"),
        ("x".to_owned(), 0)
    );
    assert_eq!(key("flasher.sqlite", "flasher.sqlite-"), (String::new(), 0));
    assert_eq!(
        key("flasher.sqlite", "flasher.sqlite-.db"),
        (String::new(), 0)
    );
}

#[test]
fn parent_dir_and_backup_names_pin_the_disk_layout() {
    assert_eq!(
        super::parent_dir(std::path::Path::new("flasher.db")),
        std::path::Path::new(".")
    );
    assert_eq!(
        super::parent_dir(std::path::Path::new("nested/flasher.db")),
        std::path::Path::new("nested")
    );
    assert_eq!(
        super::parent_dir(std::path::Path::new("/var/lib/flasher.db")),
        std::path::Path::new("/var/lib")
    );
    assert_eq!(
        super::parent_dir(std::path::Path::new("")),
        std::path::Path::new(".")
    );
    assert_eq!(
        super::parent_dir(std::path::Path::new("/")),
        std::path::Path::new(".")
    );
    let stamp = "20200101-000000";
    assert_eq!(
        super::backup_target_name("flasher.sqlite", stamp, 0),
        format!("flasher.sqlite-{stamp}.db")
    );
    assert_eq!(
        super::backup_target_name("flasher.sqlite", stamp, 1),
        format!("flasher.sqlite-{stamp}-1.db")
    );
    assert_eq!(
        super::backup_target_name("flasher.sqlite", stamp, 10),
        format!("flasher.sqlite-{stamp}-10.db")
    );
    assert_eq!(
        super::backup_temp_name("flasher.sqlite", 4242, 7),
        ".tmp-flasher.sqlite-4242-7.db"
    );
}

#[test]
fn move_temp_backup_never_clobbers_an_existing_backup() -> TestResult {
    let dir = tempfile::tempdir()?;
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups)?;
    let stamp = "20200101-000000";
    let existing = backups.join(super::backup_target_name("flasher.sqlite", stamp, 0));
    std::fs::write(&existing, b"existing")?;
    let temp = backups.join(".tmp-flasher.sqlite-4242-7.db");
    std::fs::write(&temp, b"snapshot")?;

    super::move_temp_backup_to_target(&temp, &backups, "flasher.sqlite", stamp)?;

    assert_eq!(std::fs::read(&existing)?, b"existing");
    let linked = backups.join(super::backup_target_name("flasher.sqlite", stamp, 1));
    assert_eq!(std::fs::read(&linked)?, b"snapshot");
    assert!(!temp.exists(), "the temp file must be consumed");

    // With every candidate name taken, linking fails and only the
    // caller's own temp file is removed.
    for attempt in 2..super::BACKUP_NAME_ATTEMPTS {
        std::fs::write(
            backups.join(super::backup_target_name("flasher.sqlite", stamp, attempt)),
            b"taken",
        )?;
    }
    let temp2 = backups.join(".tmp-flasher.sqlite-4242-8.db");
    std::fs::write(&temp2, b"snapshot2")?;
    let result = super::move_temp_backup_to_target(&temp2, &backups, "flasher.sqlite", stamp);
    assert!(matches!(result, Err(Error::Io(_))), "got: {result:?}");
    assert!(!temp2.exists(), "only the temp file may be removed");
    assert_eq!(std::fs::read(&existing)?, b"existing");

    // A non-collision failure (the temp snapshot is missing) surfaces
    // immediately with its own kind, instead of being retried as a
    // collision until the candidate names are exhausted.
    let missing = backups.join(".tmp-flasher.sqlite-4242-missing.db");
    let result = super::move_temp_backup_to_target(&missing, &backups, "flasher.sqlite", stamp);
    match result {
        Err(Error::Io(err)) => {
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "got: {err:?}");
        }
        other => {
            return Err(format!("missing temp must fail with NotFound, got: {other:?}").into());
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn backup_rejects_non_utf8_database_file_name() -> TestResult {
    use std::os::unix::ffi::OsStrExt as _;

    let dir = tempfile::tempdir()?;
    let bad_name = std::ffi::OsStr::from_bytes(b"bad\xff.db");
    let path = dir.path().join(bad_name);
    let store = Store::connect_in_memory().await?;

    let result = super::backup_before_migration(store.pool(), &path).await;
    assert!(matches!(result, Err(Error::Io(_))), "got: {result:?}");
    assert!(
        !dir.path().join("backups").exists(),
        "the name must be rejected before any backup directory is made"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn backup_rejects_non_utf8_parent_path() -> TestResult {
    use std::os::unix::ffi::OsStrExt as _;

    let dir = tempfile::tempdir()?;
    let bad_dir = std::ffi::OsStr::from_bytes(b"bad\xffdir");
    let path = dir.path().join(bad_dir).join("flasher.db");
    let store = Store::connect_in_memory().await?;

    let result = super::backup_before_migration(store.pool(), &path).await;
    assert!(matches!(result, Err(Error::Io(_))), "got: {result:?}");
    Ok(())
}

#[tokio::test]
async fn list_users_returns_all_users_in_id_order() -> TestResult {
    let store = Store::connect_in_memory().await?;

    let before = wall_millis();
    let alice = store.create_user("alice").await?;
    let bob = store.upsert_user("bob").await?;
    let after = wall_millis();

    // Clock-based timestamps must land within the call window (pins now_millis).
    for user in [&alice, &bob] {
        assert!(
            (before..=after).contains(&user.created_at),
            "created_at {} outside [{before}, {after}]",
            user.created_at
        );
    }

    // Content AND order are pinned (id order), not just the count.
    assert_eq!(store.list_users().await?, vec![alice, bob]);
    Ok(())
}

// ------------------------------------------------------------- passkeys

/// Inserts a passkey row with minimal ceremony; returns its row id.
async fn insert_test_passkey(
    store: &Store,
    user_id: i64,
    credential_id: &str,
    name: &str,
) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(store
        .insert_passkey(user_id, credential_id, name, "{}", 1_000)
        .await?)
}

#[tokio::test]
async fn passkey_insert_and_lookup_by_credential_id() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    let id = insert_test_passkey(&store, user.id, "cred-1", "Passkey 1").await?;
    let row = store
        .get_passkey_by_credential_id("cred-1")
        .await?
        .ok_or("passkey not found")?;
    assert_eq!(row.id, id);
    assert_eq!(row.user_id, user.id);
    assert_eq!(row.credential_id, "cred-1");
    assert_eq!(row.name, "Passkey 1");
    assert_eq!(row.data, "{}");
    assert_eq!(row.created_at, 1_000);
    assert_eq!(row.last_used_at, None);

    assert_eq!(store.get_passkey_by_credential_id("unknown").await?, None);
    Ok(())
}

#[tokio::test]
async fn passkey_credential_id_is_globally_unique() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let alice = store.create_user("alice").await?;
    let bob = store.create_user("bob").await?;

    insert_test_passkey(&store, alice.id, "cred-1", "Passkey 1").await?;
    // Same credential id for another user must violate the UNIQUE constraint.
    assert!(
        insert_test_passkey(&store, bob.id, "cred-1", "Passkey 1")
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn passkeys_for_user_are_ordered_and_scoped() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let alice = store.create_user("alice").await?;
    let bob = store.create_user("bob").await?;

    let a1 = insert_test_passkey(&store, alice.id, "cred-a1", "Passkey 1").await?;
    insert_test_passkey(&store, bob.id, "cred-b1", "Passkey 1").await?;
    let a2 = insert_test_passkey(&store, alice.id, "cred-a2", "Passkey 2").await?;

    let rows = store.get_passkeys_for_user(alice.id).await?;
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![a1, a2]);
    assert_eq!(store.count_passkeys().await?, 3);
    assert_eq!(store.count_passkeys_for_user(alice.id).await?, 2);
    assert_eq!(store.count_passkeys_for_user(bob.id).await?, 1);
    Ok(())
}

#[tokio::test]
async fn rename_and_delete_passkey_are_user_scoped() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let alice = store.create_user("alice").await?;
    let bob = store.create_user("bob").await?;
    let id = insert_test_passkey(&store, alice.id, "cred-1", "Passkey 1").await?;
    // A second passkey: the delete below must not hit the last-passkey
    // guard (covered by its own test).
    insert_test_passkey(&store, alice.id, "cred-2", "Passkey 2").await?;

    // Another user cannot rename or delete it.
    assert!(!store.rename_passkey(bob.id, id, "hijack").await?);
    assert!(!store.delete_passkey(bob.id, id).await?);
    assert_eq!(
        store
            .get_passkey_by_credential_id("cred-1")
            .await?
            .map(|r| r.name)
            .as_deref(),
        Some("Passkey 1")
    );

    // The owner can.
    assert!(store.rename_passkey(alice.id, id, "Yubikey").await?);
    assert_eq!(
        store
            .get_passkey_by_credential_id("cred-1")
            .await?
            .map(|r| r.name)
            .as_deref(),
        Some("Yubikey")
    );
    assert!(store.delete_passkey(alice.id, id).await?);
    assert!(!store.delete_passkey(alice.id, id).await?);
    assert_eq!(store.count_passkeys().await?, 1);
    Ok(())
}

#[tokio::test]
async fn delete_passkey_refuses_the_users_last_passkey() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let alice = store.create_user("alice").await?;
    let first = insert_test_passkey(&store, alice.id, "cred-1", "Passkey 1").await?;
    let second = insert_test_passkey(&store, alice.id, "cred-2", "Passkey 2").await?;

    // Two passkeys: deleting one is fine.
    assert!(store.delete_passkey(alice.id, first).await?);
    // The remaining one is the last: refused, and the row survives.
    assert!(!store.delete_passkey(alice.id, second).await?);
    assert_eq!(store.count_passkeys_for_user(alice.id).await?, 1);
    Ok(())
}

#[tokio::test]
async fn duplicate_credential_id_is_a_unique_violation() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let alice = store.create_user("alice").await?;
    insert_test_passkey(&store, alice.id, "cred-1", "Passkey 1").await?;

    let result = store
        .insert_passkey(alice.id, "cred-1", "Passkey 2", "{}", 2_000)
        .await;
    let Err(err) = result else {
        return Err("duplicate credential id must fail".into());
    };
    assert!(err.is_unique_violation(), "got: {err}");
    Ok(())
}

#[test]
fn non_database_error_is_not_a_unique_violation() {
    // The false arm matters: flasher-server maps is_unique_violation() to
    // 409 vs 500, so a non-UNIQUE failure must not look like a duplicate.
    let err = Error::from(std::io::Error::other("boom"));
    assert!(!err.is_unique_violation(), "got: {err}");
}

#[tokio::test]
async fn update_passkey_after_auth_replaces_blob_and_stamps_use() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let alice = store.create_user("alice").await?;
    let id = insert_test_passkey(&store, alice.id, "cred-1", "Passkey 1").await?;

    assert!(
        store
            .update_passkey_after_auth(alice.id, id, "{\"counter\":2}", 2_000)
            .await?
    );
    let row = store
        .get_passkey_by_credential_id("cred-1")
        .await?
        .ok_or("passkey not found")?;
    assert_eq!(row.data, "{\"counter\":2}");
    assert_eq!(row.last_used_at, Some(2_000));

    // Scoped: wrong user does not touch the row.
    assert!(
        !store
            .update_passkey_after_auth(999, id, "evil", 3_000)
            .await?
    );
    let row = store
        .get_passkey_by_credential_id("cred-1")
        .await?
        .ok_or("passkey not found")?;
    assert_eq!(row.data, "{\"counter\":2}");
    Ok(())
}

// ------------------------------------------------------------- sessions

#[tokio::test]
async fn session_round_trip_and_logout() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    store
        .create_session("tok-1", user.id, 10_000, 1_000)
        .await?;
    let session_user = store
        .get_session_user("tok-1", 5_000)
        .await?
        .ok_or("session not found")?;
    assert_eq!(session_user, user);

    // The verified_at stamp: set at creation, re-stamped by touch.
    assert_eq!(store.get_session_verified_at("tok-1").await?, Some(1_000));
    assert!(store.touch_session_verified("tok-1", 6_000).await?);
    assert_eq!(store.get_session_verified_at("tok-1").await?, Some(6_000));
    assert!(!store.touch_session_verified("unknown", 6_000).await?);
    assert_eq!(store.get_session_verified_at("unknown").await?, None);

    assert_eq!(store.get_session_user("unknown", 5_000).await?, None);

    assert!(store.delete_session("tok-1").await?);
    assert!(!store.delete_session("tok-1").await?);
    assert_eq!(store.get_session_user("tok-1", 5_000).await?, None);
    Ok(())
}

#[tokio::test]
async fn expired_session_is_not_returned_and_is_deleted() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    store
        .create_session("tok-1", user.id, 10_000, 1_000)
        .await?;
    // At exactly expires_at the session is over.
    assert_eq!(store.get_session_user("tok-1", 10_000).await?, None);
    // The expired row was deleted eagerly: a later lookup at an earlier
    // clock (time travel) must not resurrect it.
    assert_eq!(store.get_session_user("tok-1", 1_000).await?, None);
    Ok(())
}

#[tokio::test]
async fn delete_expired_sessions_keeps_live_ones() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let user = store.create_user("alice").await?;

    store.create_session("old", user.id, 10_000, 1_000).await?;
    store.create_session("live", user.id, 20_000, 1_000).await?;

    assert_eq!(store.delete_expired_sessions(15_000).await?, 1);
    assert_eq!(store.get_session_user("old", 5_000).await?, None);
    assert!(store.get_session_user("live", 5_000).await?.is_some());
    assert_eq!(store.delete_expired_sessions(15_000).await?, 0);
    Ok(())
}

#[tokio::test]
async fn delete_other_sessions_keeps_only_the_current_one() -> TestResult {
    let store = Store::connect_in_memory().await?;
    let alice = store.create_user("alice").await?;
    let bob = store.create_user("bob").await?;

    store
        .create_session("tok-current", alice.id, 10_000, 1_000)
        .await?;
    store
        .create_session("tok-phone", alice.id, 10_000, 1_000)
        .await?;
    store
        .create_session("tok-laptop", alice.id, 10_000, 1_000)
        .await?;
    store
        .create_session("tok-bob", bob.id, 10_000, 1_000)
        .await?;

    // Only alice's other sessions go; hers survives, bob's is untouched.
    assert_eq!(
        store.delete_other_sessions(alice.id, "tok-current").await?,
        2
    );
    assert!(
        store
            .get_session_user("tok-current", 5_000)
            .await?
            .is_some()
    );
    assert_eq!(store.get_session_user("tok-phone", 5_000).await?, None);
    assert_eq!(store.get_session_user("tok-laptop", 5_000).await?, None);
    assert!(store.get_session_user("tok-bob", 5_000).await?.is_some());

    // Idempotent: nothing left to delete.
    assert_eq!(
        store.delete_other_sessions(alice.id, "tok-current").await?,
        0
    );
    Ok(())
}

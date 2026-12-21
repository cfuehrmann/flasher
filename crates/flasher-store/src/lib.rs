//! `SQLite` persistence for Flasher.
//!
//! Uses sqlx with an embedded current-schema baseline and runtime-checked
//! queries (no `query!` macros, no `DATABASE_URL` needed at compile time).
//! All timestamps are unix epoch millis (`i64`).

mod types;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use time::OffsetDateTime;

pub use types::{Card, CardEditDraft, CardState, Label, NewCard, NewCardDraft, PasskeyRow, User};

/// Columns selected for every `Card` read, in `FromRow` order (labels are
/// loaded separately, from `card_labels` joined with `labels`).
const CARD_COLUMNS: &str = "id, prompt, solution, state, change_time, next_time, revision";

/// Columns selected for every `PasskeyRow` read, in `FromRow` order.
const PASSKEY_COLUMNS: &str = "id, user_id, credential_id, name, data, created_at, last_used_at";

/// Errors of the store.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A database operation failed.
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    /// Running the embedded migrations failed.
    #[error("migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// Creating the database file's parent directories failed.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// A database has a migration history older than the supported baseline.
    #[error(
        "database migration history is not current; refusing to squash anything older than migrations 0001-0004"
    )]
    MigrationHistoryNotCurrent,
    /// A label set referenced a label the user does not have (the API
    /// maps this to 422).
    #[error("unknown label: {0}")]
    UnknownLabel(String),
    /// A label set replacement was empty (the API maps this to 422); a
    /// card with no labels would be invisible to every union filter.
    #[error("label set must not be empty")]
    EmptyLabelSet,
    /// A stored draft's labels were not valid JSON.
    #[error("invalid draft labels: {0}")]
    DraftLabels(#[from] serde_json::Error),
}

impl Error {
    /// Whether this is a UNIQUE constraint violation (e.g. a duplicate
    /// passkey `credential_id`), as opposed to a generic database failure.
    /// Lets callers map constraint races to client errors instead of 500.
    #[must_use]
    pub fn is_unique_violation(&self) -> bool {
        match self {
            Self::Sqlx(sqlx::Error::Database(err)) => err.is_unique_violation(),
            _ => false,
        }
    }
}

/// Outcome of [`Store::set_card_state_if_unchanged`].
#[derive(Debug, Clone, PartialEq)]
pub enum SetCardState {
    /// The conditional update matched and was applied.
    Applied(Card),
    /// The card exists, but its stored `change_time` no longer equals
    /// the expected one — a concurrent rating already moved it.
    Stale(Card),
    /// No card with this id exists for the user.
    NotFound,
}

/// Outcome of committing an edit draft.
#[derive(Debug, Clone, PartialEq)]
pub enum SaveCardEdit {
    /// The card and its draft were updated atomically.
    Applied(Card),
    /// The card exists but has changed since the draft was started.
    Stale(Card),
    /// No card with this id belongs to the user.
    NotFound,
}

/// Outcome of [`Store::delete_label`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteLabel {
    /// No label with this id belongs to the requested user.
    NotFound,
    /// The label is still attached to this many cards and confirmation was
    /// not supplied.
    InUse(i64),
    /// The label was deleted, and this many card associations were removed.
    Deleted(i64),
}

/// A connection pool to the Flasher `SQLite` database.
#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct AppliedMigration {
    version: i64,
    description: String,
    success: bool,
    checksum: Vec<u8>,
}

#[derive(Debug, sqlx::FromRow)]
struct NewCardDraftRow {
    prompt: String,
    solution: String,
    updated_at: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct CardEditDraftRow {
    card_id: String,
    prompt: String,
    solution: String,
    labels: String,
    base_revision: i64,
    updated_at: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct DraftSummaryRow {
    card_id: String,
    updated_at: i64,
}

/// The checksums/descriptions of the only legacy history that may be
/// squashed. They are the `SQLx` checksums of the deleted 0001–0004 files.
const LEGACY_MIGRATION_METADATA: [(i64, &str, &[u8]); 4] = [
    (
        1,
        "initial",
        &[
            0xE3, 0xEC, 0x56, 0x65, 0x2B, 0xCB, 0x90, 0x2F, 0x75, 0xF3, 0xC0, 0xB7, 0xCB, 0x82,
            0x8A, 0x20, 0x7C, 0xAA, 0x37, 0x7D, 0xCE, 0x44, 0x0D, 0x11, 0x94, 0xD4, 0x6A, 0x93,
            0xF4, 0x60, 0x65, 0x06, 0x34, 0x0E, 0x79, 0x9F, 0x38, 0xF2, 0x3F, 0x9D, 0xEE, 0xEA,
            0xBB, 0x82, 0xA3, 0x96, 0xB5, 0x52,
        ],
    ),
    (
        2,
        "autosave card id",
        &[
            0xCB, 0xC1, 0x3B, 0xB5, 0x96, 0x73, 0xDB, 0x17, 0xE9, 0x7E, 0xE6, 0x57, 0xCD, 0xB8,
            0x62, 0x25, 0xC2, 0xFE, 0x1B, 0x48, 0x41, 0x1F, 0x39, 0x91, 0x19, 0x6A, 0x0B, 0x1D,
            0xD6, 0xFC, 0x3A, 0xC6, 0xFA, 0x02, 0xCE, 0xB0, 0xB9, 0xCE, 0x6B, 0x04, 0xE8, 0x07,
            0x7B, 0x4F, 0x59, 0x90, 0x79, 0xD8,
        ],
    ),
    (
        3,
        "sessions verified at",
        &[
            0x01, 0x5B, 0xB9, 0x75, 0x54, 0x81, 0xEC, 0x7A, 0x4D, 0x22, 0x44, 0x85, 0xDC, 0xB2,
            0xF7, 0xEB, 0x77, 0x80, 0x61, 0xC3, 0x8C, 0x5F, 0x3A, 0xEC, 0x4B, 0xEC, 0xFD, 0xEC,
            0x3C, 0xBE, 0x9C, 0xB9, 0x88, 0x39, 0x78, 0x82, 0xF1, 0xA3, 0xD1, 0xD6, 0xA8, 0x56,
            0xD4, 0xCF, 0x6B, 0x70, 0x50, 0x8A,
        ],
    ),
    (
        4,
        "labels",
        &[
            0x66, 0x96, 0x39, 0xE7, 0x1C, 0x74, 0xF3, 0x33, 0x18, 0xFE, 0x8C, 0x1B, 0x12, 0xDF,
            0x68, 0x99, 0x4D, 0x72, 0x90, 0x7B, 0x4A, 0x23, 0x46, 0xD8, 0x06, 0x13, 0xA9, 0x93,
            0x7F, 0x7F, 0x47, 0x2E, 0xED, 0xBE, 0x61, 0xA3, 0x3F, 0x69, 0x3B, 0x55, 0x56, 0x05,
            0xC0, 0xC8, 0xCC, 0xDF, 0x8C, 0xA4,
        ],
    ),
];

/// Keeps target-scoped drafts valid when a label is renamed or deleted.
/// Drafts store names (the same representation used by the editor API), so
/// changing the label table alone would strand a draft with an unknown name.
async fn rewrite_draft_label(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    user_id: i64,
    old_name: &str,
    replacement: Option<&str>,
) -> Result<(), Error> {
    let edit_drafts = sqlx::query_as::<_, (String, String)>(
        "SELECT card_id, labels FROM card_edit_drafts WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_all(&mut **transaction)
    .await?;
    for (card_id, labels_json) in edit_drafts {
        let labels = rewrite_label_names(&labels_json, old_name, replacement)?;
        let labels = serde_json::to_string(&labels)?;
        sqlx::query("UPDATE card_edit_drafts SET labels = ? WHERE user_id = ? AND card_id = ?")
            .bind(labels)
            .bind(user_id)
            .bind(card_id)
            .execute(&mut **transaction)
            .await?;
    }
    Ok(())
}

fn rewrite_label_names(
    labels_json: &str,
    old_name: &str,
    replacement: Option<&str>,
) -> Result<Vec<String>, Error> {
    let labels: Vec<String> = serde_json::from_str(labels_json)?;
    Ok(labels
        .into_iter()
        .filter_map(|label| match replacement {
            Some(replacement) if label == old_name => Some(replacement.to_owned()),
            None if label == old_name => None,
            Some(_) | None => Some(label),
        })
        .collect())
}

impl Store {
    /// Opens (creating if necessary) the database at `path`, creating
    /// missing parent directories, and runs the embedded migrations.
    ///
    /// The connection is opened first (so `SQLite` recovers any existing
    /// WAL cleanly). Only when a migration — or the legacy `0001`–`0004`
    /// squash — is actually pending, and the database file already
    /// existed and was non-empty, a WAL-consistent online snapshot is
    /// written via `VACUUM INTO` to
    /// `<db-parent>/backups/<db-name>-<yyyymmdd-hhmmss>.db` (UTC) as a
    /// safety net in case a migration goes wrong. The snapshot includes
    /// every committed WAL frame and is a complete, self-contained
    /// database file that opens on its own. Routine reconnects of an
    /// already-current database create no backup and evict none. Only
    /// the 10 newest backups of the database are kept; older ones are
    /// deleted.
    ///
    /// # Errors
    /// Returns an error if the directories cannot be created, the backup
    /// fails, the database cannot be opened, or a migration fails.
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let existed_nonempty = std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0);
        std::fs::create_dir_all(parent_dir(path))?;
        let options = Self::connect_options().filename(path);
        let pool = SqlitePoolOptions::new().connect_with(options).await?;
        if existed_nonempty && migration_work_pending(&pool).await? {
            backup_before_migration(&pool, path).await?;
        }
        run_migrations(&pool).await?;
        Ok(Self { pool })
    }

    /// Opens an in-memory database and runs the embedded migrations.
    ///
    /// The pool is limited to a single connection so all operations share
    /// the same in-memory database.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or a migration
    /// fails.
    pub async fn connect_in_memory() -> Result<Self, Error> {
        let options = Self::connect_options().filename(":memory:");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        run_migrations(&pool).await?;
        Ok(Self { pool })
    }

    fn connect_options() -> SqliteConnectOptions {
        SqliteConnectOptions::new()
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
    }

    /// The underlying connection pool, e.g. for verification dumps.
    #[must_use]
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Gracefully closes the pool, awaiting every `SQLite` connection
    /// worker thread so each connection runs `sqlite3_close` (which
    /// checkpoints the WAL) before this returns. Dropping the store
    /// alone only drops the channel sender and does not wait for that
    /// checkpoint to finish.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    // ---------------------------------------------------------------- users

    /// Creates a user with `created_at` set to the current time.
    ///
    /// # Errors
    /// Returns an error on database failure, including a uniqueness
    /// violation if the username already exists (case-insensitively).
    pub async fn create_user(&self, username: &str) -> Result<User, Error> {
        self.create_user_at(username, now_millis()).await
    }

    /// Creates a user with an explicit `created_at` timestamp.
    ///
    /// # Errors
    /// Returns an error on database failure, including a uniqueness
    /// violation if the username already exists (case-insensitively).
    pub async fn create_user_at(&self, username: &str, created_at: i64) -> Result<User, Error> {
        let user = sqlx::query_as::<_, User>(
            "INSERT INTO users (username, created_at) VALUES (?, ?) \
             RETURNING id, username, created_at",
        )
        .bind(username)
        .bind(created_at)
        .fetch_one(&self.pool)
        .await?;
        Ok(user)
    }

    /// Returns the user with this (case-insensitive) name, if any.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn get_user_by_name(&self, username: &str) -> Result<Option<User>, Error> {
        let user = sqlx::query_as::<_, User>(
            "SELECT id, username, created_at FROM users WHERE username = ?",
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;
        Ok(user)
    }

    /// Returns the user with this id, if any.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn get_user_by_id(&self, id: i64) -> Result<Option<User>, Error> {
        let user =
            sqlx::query_as::<_, User>("SELECT id, username, created_at FROM users WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(user)
    }

    /// Returns the user with this name, creating it if necessary.
    ///
    /// Used by the importer: re-running an import neither duplicates the
    /// user nor overwrites the original `created_at`.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn upsert_user(&self, username: &str) -> Result<User, Error> {
        self.upsert_user_at(username, now_millis()).await
    }

    /// Like [`Store::upsert_user`], but with an explicit `created_at`
    /// used only when the user is newly inserted. Exists so the importer
    /// can produce deterministic output in tests.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn upsert_user_at(&self, username: &str, created_at: i64) -> Result<User, Error> {
        let inserted = sqlx::query_as::<_, User>(
            "INSERT INTO users (username, created_at) VALUES (?, ?) \
             ON CONFLICT (username) DO NOTHING \
             RETURNING id, username, created_at",
        )
        .bind(username)
        .bind(created_at)
        .fetch_optional(&self.pool)
        .await?;
        let user = match inserted {
            Some(user) => user,
            // The insert hit the uniqueness conflict: the user already
            // exists. RowNotFound can only occur if the row is deleted
            // concurrently.
            None => self
                .get_user_by_name(username)
                .await?
                .ok_or(Error::Sqlx(sqlx::Error::RowNotFound))?,
        };
        Ok(user)
    }

    /// The number of users.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn count_users(&self) -> Result<i64, Error> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// All users, ordered by id.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn list_users(&self) -> Result<Vec<User>, Error> {
        let users =
            sqlx::query_as::<_, User>("SELECT id, username, created_at FROM users ORDER BY id")
                .fetch_all(&self.pool)
                .await?;
        Ok(users)
    }

    // ---------------------------------------------------------------- labels

    /// All labels of the user, ordered by name.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn labels(&self, user_id: i64) -> Result<Vec<Label>, Error> {
        let labels = sqlx::query_as::<_, Label>(
            "SELECT l.id, l.name, COUNT(c.id) AS card_count \
             FROM labels l \
             LEFT JOIN card_labels cl ON cl.label_id = l.id \
             LEFT JOIN cards c ON c.id = cl.card_id AND c.user_id = l.user_id \
             WHERE l.user_id = ? \
             GROUP BY l.id, l.name \
             ORDER BY l.name",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(labels)
    }

    /// Returns one of the user's labels with its current card count.
    async fn label_with_count(&self, user_id: i64, id: i64) -> Result<Option<Label>, Error> {
        let label = sqlx::query_as::<_, Label>(
            "SELECT l.id, l.name, COUNT(c.id) AS card_count \
             FROM labels l \
             LEFT JOIN card_labels cl ON cl.label_id = l.id \
             LEFT JOIN cards c ON c.id = cl.card_id AND c.user_id = l.user_id \
             WHERE l.user_id = ? AND l.id = ? \
             GROUP BY l.id, l.name",
        )
        .bind(user_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(label)
    }

    /// Returns the id of the user's label `name`, creating it if needed.
    ///
    /// Used by insert/upsert paths and the importer; the API's label-set
    /// replacement deliberately does NOT go through here (unknown labels
    /// are a client error there, not an auto-create).
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn ensure_label(&self, user_id: i64, name: &str) -> Result<i64, Error> {
        let inserted = sqlx::query_scalar::<_, i64>(
            "INSERT INTO labels (user_id, name) VALUES (?, ?) \
             ON CONFLICT (user_id, name) DO NOTHING \
             RETURNING id",
        )
        .bind(user_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(id) = inserted {
            return Ok(id);
        }
        let id =
            sqlx::query_scalar::<_, i64>("SELECT id FROM labels WHERE user_id = ? AND name = ?")
                .bind(user_id)
                .bind(name)
                .fetch_one(&self.pool)
                .await?;
        Ok(id)
    }

    /// Creates a label owned by `user_id`.
    ///
    /// # Errors
    /// Returns an error on database failure, including a uniqueness
    /// violation when the user already has the exact name.
    pub async fn create_label(&self, user_id: i64, name: &str) -> Result<Label, Error> {
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO labels (user_id, name) VALUES (?, ?) RETURNING id",
        )
        .bind(user_id)
        .bind(name)
        .fetch_one(&self.pool)
        .await?;
        self.label_with_count(user_id, id)
            .await?
            .ok_or(Error::Sqlx(sqlx::Error::RowNotFound))
    }

    /// Renames a label owned by this user. Returns `None` for an unknown
    /// or other-user id.
    ///
    /// # Errors
    /// Returns an error on database failure, including a uniqueness
    /// violation when the new name already exists for this user.
    pub async fn rename_label(
        &self,
        user_id: i64,
        id: i64,
        name: &str,
    ) -> Result<Option<Label>, Error> {
        let mut transaction = self.pool.begin().await?;
        let old_name =
            sqlx::query_scalar::<_, String>("SELECT name FROM labels WHERE user_id = ? AND id = ?")
                .bind(user_id)
                .bind(id)
                .fetch_optional(&mut *transaction)
                .await?;
        let Some(old_name) = old_name else {
            return Ok(None);
        };
        sqlx::query("UPDATE labels SET name = ? WHERE user_id = ? AND id = ?")
            .bind(name)
            .bind(user_id)
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        rewrite_draft_label(&mut transaction, user_id, &old_name, Some(name)).await?;
        transaction.commit().await?;
        self.label_with_count(user_id, id).await
    }

    /// Checks a label's card usage and deletes it only when `confirm` is
    /// true. The check and delete share one transaction, so the final
    /// confirmation cannot silently remove a changed set of associations.
    /// The label's `ON DELETE CASCADE` foreign key removes its card links.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn delete_label(
        &self,
        user_id: i64,
        id: i64,
        confirm: bool,
    ) -> Result<DeleteLabel, Error> {
        let mut transaction = self.pool.begin().await?;
        let usage = sqlx::query_as::<_, (String, i64)>(
            "SELECT l.name, COUNT(cl.card_id) FROM labels l \
             LEFT JOIN card_labels cl ON cl.label_id = l.id \
             WHERE l.user_id = ? AND l.id = ? GROUP BY l.id",
        )
        .bind(user_id)
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some((name, affected_cards)) = usage else {
            return Ok(DeleteLabel::NotFound);
        };
        if affected_cards > 0 && !confirm {
            return Ok(DeleteLabel::InUse(affected_cards));
        }
        sqlx::query("DELETE FROM labels WHERE user_id = ? AND id = ?")
            .bind(user_id)
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        rewrite_draft_label(&mut transaction, user_id, &name, None).await?;
        transaction.commit().await?;
        Ok(DeleteLabel::Deleted(affected_cards))
    }

    /// The label names attached to one card, ordered by name.
    async fn labels_of(&self, card_id: &str) -> Result<Vec<String>, Error> {
        let names = sqlx::query_scalar::<_, String>(
            "SELECT l.name FROM card_labels cl JOIN labels l ON l.id = cl.label_id \
             WHERE cl.card_id = ? ORDER BY l.name",
        )
        .bind(card_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(names)
    }

    /// `card_id -> label names` for every labeled card of the user (one
    /// query for the all-in-memory `search_cards`).
    async fn card_labels_map(&self, user_id: i64) -> Result<HashMap<String, Vec<String>>, Error> {
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT cl.card_id, l.name FROM card_labels cl \
             JOIN labels l ON l.id = cl.label_id \
             JOIN cards c ON c.id = cl.card_id \
             WHERE c.user_id = ? ORDER BY l.name",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for (card_id, name) in rows {
            map.entry(card_id).or_default().push(name);
        }
        Ok(map)
    }

    /// Attaches `card`'s labels (via [`Store::ensure_label`], replacing
    /// any current set). Shared by insert and upsert.
    async fn attach_labels(&self, user_id: i64, card: &NewCard) -> Result<(), Error> {
        sqlx::query("DELETE FROM card_labels WHERE card_id = ?")
            .bind(&card.id)
            .execute(&self.pool)
            .await?;
        for name in &card.labels {
            let label_id = self.ensure_label(user_id, name).await?;
            sqlx::query("INSERT OR IGNORE INTO card_labels (card_id, label_id) VALUES (?, ?)")
                .bind(&card.id)
                .bind(label_id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------- cards

    /// Inserts a new card, attaching its labels.
    ///
    /// # Errors
    /// Returns an error on database failure, including a uniqueness
    /// violation if the card id already exists.
    pub async fn insert_card(&self, card: &NewCard) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO cards (id, user_id, prompt, solution, state, change_time, next_time) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&card.id)
        .bind(card.user_id)
        .bind(&card.prompt)
        .bind(&card.solution)
        .bind(card.state)
        .bind(card.change_time)
        .bind(card.next_time)
        .execute(&self.pool)
        .await?;
        self.attach_labels(card.user_id, card).await
    }

    /// Inserts a new card, attaches its labels, and consumes the user's
    /// new-card draft in one transaction.
    ///
    /// # Errors
    /// Returns a database error, including a uniqueness violation if the
    /// card id already exists.
    pub async fn insert_card_and_delete_new_card_draft(&self, card: &NewCard) -> Result<(), Error> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO cards (id, user_id, prompt, solution, state, change_time, next_time) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&card.id)
        .bind(card.user_id)
        .bind(&card.prompt)
        .bind(&card.solution)
        .bind(card.state)
        .bind(card.change_time)
        .bind(card.next_time)
        .execute(&mut *transaction)
        .await?;
        for name in &card.labels {
            let inserted = sqlx::query_scalar::<_, i64>(
                "INSERT INTO labels (user_id, name) VALUES (?, ?) \
                 ON CONFLICT (user_id, name) DO NOTHING \
                 RETURNING id",
            )
            .bind(card.user_id)
            .bind(name)
            .fetch_optional(&mut *transaction)
            .await?;
            let label_id = match inserted {
                Some(id) => id,
                None => {
                    sqlx::query_scalar::<_, i64>(
                        "SELECT id FROM labels WHERE user_id = ? AND name = ?",
                    )
                    .bind(card.user_id)
                    .bind(name)
                    .fetch_one(&mut *transaction)
                    .await?
                }
            };
            sqlx::query("INSERT OR IGNORE INTO card_labels (card_id, label_id) VALUES (?, ?)")
                .bind(&card.id)
                .bind(label_id)
                .execute(&mut *transaction)
                .await?;
        }
        sqlx::query("DELETE FROM new_card_drafts WHERE user_id = ?")
            .bind(card.user_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Inserts the card, or replaces all of its fields and labels if the
    /// id already exists. Used by the importer for idempotence.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn upsert_card(&self, user_id: i64, card: &Card) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO cards (id, user_id, prompt, solution, state, change_time, next_time, revision) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET \
             user_id = excluded.user_id, \
             prompt = excluded.prompt, \
             solution = excluded.solution, \
             state = excluded.state, \
             change_time = excluded.change_time, \
             next_time = excluded.next_time, \
             revision = excluded.revision",
        )
        .bind(&card.id)
        .bind(user_id)
        .bind(&card.prompt)
        .bind(&card.solution)
        .bind(card.state)
        .bind(card.change_time)
        .bind(card.next_time)
        .bind(card.revision)
        .execute(&self.pool)
        .await?;
        let as_new = NewCard {
            user_id,
            id: card.id.clone(),
            prompt: card.prompt.clone(),
            solution: card.solution.clone(),
            state: card.state,
            change_time: card.change_time,
            next_time: card.next_time,
            labels: card.labels.clone(),
        };
        self.attach_labels(user_id, &as_new).await
    }

    /// Returns the card with this id owned by this user, if any.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn get_card(&self, user_id: i64, id: &str) -> Result<Option<Card>, Error> {
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let card = sqlx::query_as::<_, Card>(sqlx::AssertSqlSafe(format!(
            "SELECT {CARD_COLUMNS} FROM cards WHERE user_id = ? AND id = ?"
        )))
        .bind(user_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        match card {
            Some(mut card) => {
                card.labels = self.labels_of(&card.id).await?;
                Ok(Some(card))
            }
            None => Ok(None),
        }
    }

    /// Applies a partial update of the content fields; `None` leaves the
    /// field unchanged. Returns the updated card, or `None` if no card
    /// with this id exists for the user. (Labels are replaced separately,
    /// via [`Store::set_card_labels`].)
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn update_card_fields(
        &self,
        user_id: i64,
        id: &str,
        prompt: Option<&str>,
        solution: Option<&str>,
    ) -> Result<Option<Card>, Error> {
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let card = sqlx::query_as::<_, Card>(sqlx::AssertSqlSafe(format!(
            "UPDATE cards SET \
             prompt = COALESCE(?, prompt), \
             solution = COALESCE(?, solution), \
             revision = revision + 1 \
             WHERE user_id = ? AND id = ? \
             RETURNING {CARD_COLUMNS}"
        )))
        .bind(prompt)
        .bind(solution)
        .bind(user_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        match card {
            Some(mut card) => {
                card.labels = self.labels_of(&card.id).await?;
                Ok(Some(card))
            }
            None => Ok(None),
        }
    }

    /// Validates a label set for [`Store::set_card_labels`] and card
    /// creation: the set must not be empty (a label-less card would be
    /// invisible to every union filter) and every name must be an
    /// existing label of the user (no backdoor creation).
    ///
    /// # Errors
    /// [`Error::UnknownLabel`] for a label the user does not have,
    /// [`Error::EmptyLabelSet`] for an empty set, or a database error.
    pub async fn validate_labels(&self, user_id: i64, labels: &[String]) -> Result<(), Error> {
        if labels.is_empty() {
            return Err(Error::EmptyLabelSet);
        }
        let known = self.labels(user_id).await?;
        for name in labels {
            if !known.iter().any(|label| &label.name == name) {
                return Err(Error::UnknownLabel(name.clone()));
            }
        }
        Ok(())
    }

    /// Replaces the card's whole label set. Every name must be an
    /// existing label of the user (no backdoor creation) and the set
    /// must not be empty (a label-less card would be invisible to every
    /// union filter). Returns `None` if no card with this id exists for
    /// the user — checked FIRST, so an unknown card is a clean `None`
    /// regardless of label validity (404 beats 422 at the API).
    ///
    /// # Errors
    /// [`Error::UnknownLabel`] for a label the user does not have,
    /// [`Error::EmptyLabelSet`] for an empty set, or a database error.
    pub async fn set_card_labels(
        &self,
        user_id: i64,
        id: &str,
        labels: &[String],
    ) -> Result<Option<Card>, Error> {
        // The card must exist and belong to the user.
        let Some(_card) = self.get_card(user_id, id).await? else {
            return Ok(None);
        };
        self.validate_labels(user_id, labels).await?;
        let mut label_ids = Vec::with_capacity(labels.len());
        let known = self.labels(user_id).await?;
        for name in labels {
            let label = known
                .iter()
                .find(|label| &label.name == name)
                .ok_or_else(|| Error::UnknownLabel(name.clone()))?;
            label_ids.push(label.id);
        }
        sqlx::query("DELETE FROM card_labels WHERE card_id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        for label_id in label_ids {
            sqlx::query("INSERT OR IGNORE INTO card_labels (card_id, label_id) VALUES (?, ?)")
                .bind(id)
                .bind(label_id)
                .execute(&self.pool)
                .await?;
        }
        sqlx::query("UPDATE cards SET revision = revision + 1 WHERE user_id = ? AND id = ?")
            .bind(user_id)
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.get_card(user_id, id).await
    }

    /// Sets the SRS state and scheduling times of a card owned by this
    /// user. Returns the updated card, or `None` if no card with this id
    /// exists for the user.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn set_card_state(
        &self,
        user_id: i64,
        id: &str,
        state: CardState,
        change_time: i64,
        next_time: i64,
    ) -> Result<Option<Card>, Error> {
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let card = sqlx::query_as::<_, Card>(sqlx::AssertSqlSafe(format!(
            "UPDATE cards SET state = ?, change_time = ?, next_time = ?, revision = revision + 1 \
             WHERE user_id = ? AND id = ? \
             RETURNING {CARD_COLUMNS}"
        )))
        .bind(state)
        .bind(change_time)
        .bind(next_time)
        .bind(user_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        match card {
            Some(mut card) => {
                card.labels = self.labels_of(&card.id).await?;
                Ok(Some(card))
            }
            None => Ok(None),
        }
    }

    /// Conditional variant of [`Store::set_card_state`]: the update is
    /// applied in a single statement only while the stored `change_time`
    /// still equals `expected_change_time` (compare-and-set on the value
    /// the client based its rating on). This closes the double-rating
    /// race (issue #124): a second, concurrent rating observes the first
    /// one's just-written `change_time`, would compute a ~0 interval off
    /// it, and is rejected instead of collapsing the schedule.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn set_card_state_if_unchanged(
        &self,
        user_id: i64,
        id: &str,
        state: CardState,
        change_time: i64,
        next_time: i64,
        expected_change_time: i64,
    ) -> Result<SetCardState, Error> {
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let updated = sqlx::query_as::<_, Card>(sqlx::AssertSqlSafe(format!(
            "UPDATE cards SET state = ?, change_time = ?, next_time = ?, revision = revision + 1 \
             WHERE user_id = ? AND id = ? AND change_time = ? \
             RETURNING {CARD_COLUMNS}"
        )))
        .bind(state)
        .bind(change_time)
        .bind(next_time)
        .bind(user_id)
        .bind(id)
        .bind(expected_change_time)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(mut card) = updated {
            card.labels = self.labels_of(&card.id).await?;
            return Ok(SetCardState::Applied(card));
        }
        // The conditional update missed: either the card does not exist
        // for this user at all, or its `change_time` moved under us.
        Ok(match self.get_card(user_id, id).await? {
            Some(current) => SetCardState::Stale(current),
            None => SetCardState::NotFound,
        })
    }

    /// Deletes the card with this id owned by this user. Returns whether
    /// a card was deleted.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn delete_card(&self, user_id: i64, id: &str) -> Result<bool, Error> {
        let result = sqlx::query("DELETE FROM cards WHERE user_id = ? AND id = ?")
            .bind(user_id)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Port of the old `CardStore.Find`: full-Unicode case-insensitive
    /// substring match over prompt and solution
    /// (`Contains(searchText, OrdinalIgnoreCase)`), ordered by
    /// `next_time` ascending (most due first), ties broken by `id`,
    /// then skip/take paging. `None` or an empty search matches all
    /// cards of the user. `labels` restricts the hits by label
    /// (labels replace the `disabled` flag, owner decision 2026-08-01):
    /// `None` disables filtering, `Some(set)` keeps cards carrying ANY
    /// label of the set (union semantics — `Some([])` matches nothing).
    /// Returns the page and the total number of matching cards.
    ///
    /// Deliberate deviation from the old Find (owner decision
    /// 2026-07-31): labels are NOT a sort key — the old "enabled first,
    /// disabled last" order made the groom list re-sort on every
    /// enable/disable toggle.
    ///
    /// Filtering and sorting happen in Rust, not SQL: `SQLite`'s `LIKE`
    /// folds ASCII only, so it would miss e.g. `Äpfel` ~ `äpfel`. The old
    /// app also cached all cards in memory, so this personal-app scale is
    /// fine.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn search_cards(
        &self,
        user_id: i64,
        search: Option<&str>,
        labels: Option<&[String]>,
        skip: u32,
        limit: u32,
    ) -> Result<(Vec<Card>, i64), Error> {
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let cards = sqlx::query_as::<_, Card>(sqlx::AssertSqlSafe(format!(
            "SELECT {CARD_COLUMNS} FROM cards WHERE user_id = ?"
        )))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        let mut label_map = self.card_labels_map(user_id).await?;
        let needle = search.unwrap_or("").to_lowercase();
        let mut hits: Vec<Card> = cards
            .into_iter()
            .map(|mut card| {
                card.labels = label_map.remove(&card.id).unwrap_or_default();
                card
            })
            .filter(|card| {
                let labels_match = match labels {
                    None => true,
                    Some(set) => card.labels.iter().any(|name| set.contains(name)),
                };
                labels_match
                    && (needle.is_empty()
                        || card.prompt.to_lowercase().contains(&needle)
                        || card.solution.to_lowercase().contains(&needle))
            })
            .collect();
        // `next_time` (most due first), then `id` to break ties
        // deterministically (the old dictionary order was arbitrary).
        hits.sort_by(|a, b| a.next_time.cmp(&b.next_time).then_with(|| a.id.cmp(&b.id)));
        let count = i64::try_from(hits.len()).unwrap_or(i64::MAX);
        let page = hits
            .into_iter()
            .skip(usize::try_from(skip).unwrap_or(usize::MAX))
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .collect();
        Ok((page, count))
    }

    /// The next card to review: `next_time <= now`, earliest `next_time`
    /// first. `labels` is the quiz's label filter: `None` disables
    /// filtering, `Some(set)` keeps cards carrying ANY of the set (union
    /// semantics — `Some([])` yields no card). Matches the rest of the
    /// semantics of the old `CardStore.FindNext`; there is deliberately
    /// no special handling of `state = 'new'` at the store level.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn next_card(
        &self,
        user_id: i64,
        now: i64,
        labels: Option<&[String]>,
    ) -> Result<Option<Card>, Error> {
        let label_clause = match labels {
            None => String::new(),
            Some(&[]) => return Ok(None),
            // One bound parameter per label name (union via IN).
            Some(set) => format!(
                "AND EXISTS ( \
                     SELECT 1 FROM card_labels cl JOIN labels l ON l.id = cl.label_id \
                     WHERE cl.card_id = cards.id AND l.name IN ({}) \
                 )",
                set.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
            ),
        };
        let statement = format!(
            "SELECT {CARD_COLUMNS} FROM cards \
             WHERE user_id = ? AND next_time <= ? {label_clause} \
             ORDER BY next_time ASC, id \
             LIMIT 1"
        );
        // `AssertSqlSafe`: the interpolations are the const column list
        // and a fixed-shape `IN (?, …)` clause built above; label names
        // are bound parameters, never part of the statement text.
        let mut query = sqlx::query_as::<_, Card>(sqlx::AssertSqlSafe(statement))
            .bind(user_id)
            .bind(now);
        if let Some(set) = labels {
            for name in set {
                query = query.bind(name);
            }
        }
        let card = query.fetch_optional(&self.pool).await?;
        match card {
            Some(mut card) => {
                card.labels = self.labels_of(&card.id).await?;
                Ok(Some(card))
            }
            None => Ok(None),
        }
    }

    // -------------------------------------------------------------- drafts

    /// Stores the user's one new-card draft. Identical content does not
    /// advance its timestamp, which keeps the UI's saved status stable.
    ///
    /// # Errors
    /// Returns a database or draft-serialization error.
    pub async fn put_new_card_draft(
        &self,
        user_id: i64,
        prompt: &str,
        solution: &str,
        now: i64,
    ) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO new_card_drafts (user_id, prompt, solution, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT (user_id) DO UPDATE SET \
             prompt = excluded.prompt, solution = excluded.solution, \
             updated_at = CASE WHEN new_card_drafts.prompt = excluded.prompt \
             AND new_card_drafts.solution = excluded.solution \
             THEN new_card_drafts.updated_at ELSE excluded.updated_at END",
        )
        .bind(user_id)
        .bind(prompt)
        .bind(solution)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Loads the user's new-card draft, if any.
    ///
    /// # Errors
    /// Returns a database or draft-deserialization error.
    pub async fn get_new_card_draft(&self, user_id: i64) -> Result<Option<NewCardDraft>, Error> {
        let row = sqlx::query_as::<_, NewCardDraftRow>(
            "SELECT prompt, solution, updated_at FROM new_card_drafts WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            Ok(NewCardDraft {
                prompt: row.prompt,
                solution: row.solution,
                updated_at: row.updated_at,
            })
        })
        .transpose()
    }

    /// Deletes the user's new-card draft. Returns whether one existed.
    ///
    /// # Errors
    /// Returns a database error.
    pub async fn delete_new_card_draft(&self, user_id: i64) -> Result<bool, Error> {
        let result = sqlx::query("DELETE FROM new_card_drafts WHERE user_id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Stores one card's edit draft. The original card revision is kept
    /// once the draft exists, so later autosaves cannot move its conflict
    /// boundary.
    ///
    /// # Errors
    /// Returns a database or draft-serialization error.
    #[allow(clippy::too_many_arguments)]
    pub async fn put_card_edit_draft(
        &self,
        user_id: i64,
        card_id: &str,
        base_revision: i64,
        prompt: &str,
        solution: &str,
        labels: &[String],
        now: i64,
    ) -> Result<bool, Error> {
        if self.get_card(user_id, card_id).await?.is_none() {
            return Ok(false);
        }
        let labels = serde_json::to_string(labels)?;
        sqlx::query(
            "INSERT INTO card_edit_drafts \
             (user_id, card_id, prompt, solution, labels, base_revision, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (user_id, card_id) DO UPDATE SET \
             prompt = excluded.prompt, solution = excluded.solution, labels = excluded.labels, \
             updated_at = CASE WHEN card_edit_drafts.prompt = excluded.prompt \
             AND card_edit_drafts.solution = excluded.solution \
             AND card_edit_drafts.labels = excluded.labels \
             THEN card_edit_drafts.updated_at ELSE excluded.updated_at END",
        )
        .bind(user_id)
        .bind(card_id)
        .bind(prompt)
        .bind(solution)
        .bind(labels)
        .bind(base_revision)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    /// Loads one card's edit draft, if it belongs to the user.
    ///
    /// # Errors
    /// Returns a database or draft-deserialization error.
    pub async fn get_card_edit_draft(
        &self,
        user_id: i64,
        card_id: &str,
    ) -> Result<Option<CardEditDraft>, Error> {
        let row = sqlx::query_as::<_, CardEditDraftRow>(
            "SELECT card_id, prompt, solution, labels, base_revision, updated_at \
             FROM card_edit_drafts WHERE user_id = ? AND card_id = ?",
        )
        .bind(user_id)
        .bind(card_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            Ok(CardEditDraft {
                card_id: row.card_id,
                prompt: row.prompt,
                solution: row.solution,
                labels: serde_json::from_str(&row.labels)?,
                base_revision: row.base_revision,
                updated_at: row.updated_at,
            })
        })
        .transpose()
    }

    /// Lists the card ids with pending edit drafts for the Groom badge.
    ///
    /// # Errors
    /// Returns a database error.
    pub async fn list_card_edit_drafts(&self, user_id: i64) -> Result<Vec<(String, i64)>, Error> {
        let rows = sqlx::query_as::<_, DraftSummaryRow>(
            "SELECT card_id, updated_at FROM card_edit_drafts \
             WHERE user_id = ? ORDER BY card_id",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.card_id, row.updated_at))
            .collect())
    }

    /// Deletes one card's edit draft. Returns whether one existed.
    ///
    /// # Errors
    /// Returns a database error.
    pub async fn delete_card_edit_draft(&self, user_id: i64, card_id: &str) -> Result<bool, Error> {
        let result = sqlx::query("DELETE FROM card_edit_drafts WHERE user_id = ? AND card_id = ?")
            .bind(user_id)
            .bind(card_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Commits an edit draft atomically, checking the card revision and
    /// deleting the corresponding draft in the same transaction.
    ///
    /// # Errors
    /// Returns a database error, or an error when the labels are empty,
    /// unknown, or cannot be serialized.
    pub async fn save_card_edit(
        &self,
        user_id: i64,
        card_id: &str,
        expected_revision: i64,
        prompt: &str,
        solution: &str,
        labels: &[String],
    ) -> Result<SaveCardEdit, Error> {
        let mut tx = self.pool.begin().await?;
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let current = sqlx::query_as::<_, Card>(sqlx::AssertSqlSafe(format!(
            "SELECT {CARD_COLUMNS} FROM cards WHERE user_id = ? AND id = ?"
        )))
        .bind(user_id)
        .bind(card_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            tx.rollback().await?;
            return Ok(SaveCardEdit::NotFound);
        };
        if current.revision != expected_revision {
            tx.rollback().await?;
            let Some(mut current) = self.get_card(user_id, card_id).await? else {
                return Ok(SaveCardEdit::NotFound);
            };
            current.labels = self.labels_of(card_id).await?;
            return Ok(SaveCardEdit::Stale(current));
        }
        if labels.is_empty() {
            return Err(Error::EmptyLabelSet);
        }
        let known = sqlx::query_as::<_, Label>(
            "SELECT id, name, 0 AS card_count FROM labels WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;
        let mut label_ids = Vec::with_capacity(labels.len());
        for name in labels {
            let Some(label) = known.iter().find(|label| label.name == *name) else {
                return Err(Error::UnknownLabel(name.clone()));
            };
            if !label_ids.contains(&label.id) {
                label_ids.push(label.id);
            }
        }
        sqlx::query(
            "UPDATE cards SET prompt = ?, solution = ?, revision = revision + 1 \
             WHERE user_id = ? AND id = ? AND revision = ?",
        )
        .bind(prompt)
        .bind(solution)
        .bind(user_id)
        .bind(card_id)
        .bind(expected_revision)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM card_labels WHERE card_id = ?")
            .bind(card_id)
            .execute(&mut *tx)
            .await?;
        for label_id in label_ids {
            sqlx::query("INSERT INTO card_labels (card_id, label_id) VALUES (?, ?)")
                .bind(card_id)
                .bind(label_id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("DELETE FROM card_edit_drafts WHERE user_id = ? AND card_id = ?")
            .bind(user_id)
            .bind(card_id)
            .execute(&mut *tx)
            .await?;
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let mut saved = sqlx::query_as::<_, Card>(sqlx::AssertSqlSafe(format!(
            "SELECT {CARD_COLUMNS} FROM cards WHERE user_id = ? AND id = ?"
        )))
        .bind(user_id)
        .bind(card_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        saved.labels = self.labels_of(card_id).await?;
        Ok(SaveCardEdit::Applied(saved))
    }

    // ------------------------------------------------------------ passkeys

    /// Inserts a passkey for a user. Returns the row id.
    ///
    /// # Errors
    /// Returns an error on database failure, including a uniqueness
    /// violation if the credential id is already registered (to any user).
    pub async fn insert_passkey(
        &self,
        user_id: i64,
        credential_id: &str,
        name: &str,
        data: &str,
        created_at: i64,
    ) -> Result<i64, Error> {
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO passkeys (user_id, credential_id, name, data, created_at) \
             VALUES (?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(user_id)
        .bind(credential_id)
        .bind(name)
        .bind(data)
        .bind(created_at)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// All passkeys of a user, ordered by id.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn get_passkeys_for_user(&self, user_id: i64) -> Result<Vec<PasskeyRow>, Error> {
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let rows = sqlx::query_as::<_, PasskeyRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {PASSKEY_COLUMNS} FROM passkeys WHERE user_id = ? ORDER BY id"
        )))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// The passkey with this (base64url) credential id, if any — the login
    /// lookup: the credential id identifies the user during username-less
    /// authentication.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn get_passkey_by_credential_id(
        &self,
        credential_id: &str,
    ) -> Result<Option<PasskeyRow>, Error> {
        // `AssertSqlSafe`: the only interpolation is the const column list.
        let row = sqlx::query_as::<_, PasskeyRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {PASSKEY_COLUMNS} FROM passkeys WHERE credential_id = ?"
        )))
        .bind(credential_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// Renames a passkey owned by this user. Returns whether a row was
    /// updated (`false` for unknown/other-user ids).
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn rename_passkey(&self, user_id: i64, id: i64, name: &str) -> Result<bool, Error> {
        let result = sqlx::query("UPDATE passkeys SET name = ? WHERE user_id = ? AND id = ?")
            .bind(name)
            .bind(user_id)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes a passkey owned by this user, refusing the user's LAST
    /// passkey (deleting it would lock the user out). The guard is part
    /// of the statement itself, so a concurrent delete cannot race it
    /// (check-then-act would). Returns whether a row was deleted (`false`
    /// for unknown/other-user ids AND for the last-passkey refusal; the
    /// caller distinguishes the two by checking whether the row exists).
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn delete_passkey(&self, user_id: i64, id: i64) -> Result<bool, Error> {
        let result = sqlx::query(
            "DELETE FROM passkeys WHERE user_id = ? AND id = ? \
             AND (SELECT COUNT(*) FROM passkeys WHERE user_id = ?) > 1",
        )
        .bind(user_id)
        .bind(id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The number of passkeys in the whole system. Zero means the
    /// bootstrap registration is open (no session required).
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn count_passkeys(&self) -> Result<i64, Error> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM passkeys")
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// The number of passkeys of one user (used to refuse deleting the
    /// user's last passkey).
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn count_passkeys_for_user(&self, user_id: i64) -> Result<i64, Error> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM passkeys WHERE user_id = ?")
            .bind(user_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// Replaces the serialized passkey blob and stamps `last_used_at`
    /// after a successful authentication (webauthn-rs updates the
    /// credential counter and backup-state flags inside the blob).
    /// `id` is the passkey row id; scoped to `user_id` for consistency
    /// with the other passkey mutations. Returns whether a row was
    /// updated.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn update_passkey_after_auth(
        &self,
        user_id: i64,
        id: i64,
        data: &str,
        last_used_at: i64,
    ) -> Result<bool, Error> {
        let result = sqlx::query(
            "UPDATE passkeys SET data = ?, last_used_at = ? WHERE user_id = ? AND id = ?",
        )
        .bind(data)
        .bind(last_used_at)
        .bind(user_id)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    // ------------------------------------------------------------ sessions

    /// Creates a session row: opaque `token` for `user_id`, valid until
    /// `expires_at` (unix epoch millis). `verified_at` stamps the last
    /// passkey proof (a fresh login counts); sensitive operations require
    /// a recent one (step-up, "sudo mode").
    ///
    /// # Errors
    /// Returns an error on database failure, including a uniqueness
    /// violation if the token already exists (a 244-bit random token
    /// collision — the caller may retry).
    pub async fn create_session(
        &self,
        token: &str,
        user_id: i64,
        expires_at: i64,
        verified_at: i64,
    ) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO sessions (token, user_id, expires_at, verified_at) VALUES (?, ?, ?, ?)",
        )
        .bind(token)
        .bind(user_id)
        .bind(expires_at)
        .bind(verified_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The `verified_at` stamp of a session token (see
    /// [`Store::create_session`]), or `None` for an unknown token.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn get_session_verified_at(&self, token: &str) -> Result<Option<i64>, Error> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT verified_at FROM sessions WHERE token = ?")
                .bind(token)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(verified_at,)| verified_at))
    }

    /// Re-stamps a session's `verified_at` after a successful step-up
    /// ceremony. Returns whether the session existed.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn touch_session_verified(&self, token: &str, now: i64) -> Result<bool, Error> {
        let result = sqlx::query("UPDATE sessions SET verified_at = ? WHERE token = ?")
            .bind(now)
            .bind(token)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The user behind a session token, or `None` if the token is unknown
    /// or expired (checked against `now`, unix epoch millis). Expired rows
    /// found this way are deleted eagerly.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn get_session_user(&self, token: &str, now: i64) -> Result<Option<User>, Error> {
        let row: Option<(i64, i64)> =
            sqlx::query_as("SELECT user_id, expires_at FROM sessions WHERE token = ?")
                .bind(token)
                .fetch_optional(&self.pool)
                .await?;
        let Some((user_id, expires_at)) = row else {
            return Ok(None);
        };
        if expires_at <= now {
            sqlx::query("DELETE FROM sessions WHERE token = ?")
                .bind(token)
                .execute(&self.pool)
                .await?;
            return Ok(None);
        }
        let user =
            sqlx::query_as::<_, User>("SELECT id, username, created_at FROM users WHERE id = ?")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(user)
    }

    /// Deletes a session (logout). Returns whether one existed.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn delete_session(&self, token: &str) -> Result<bool, Error> {
        let result = sqlx::query("DELETE FROM sessions WHERE token = ?")
            .bind(token)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes every session of a user EXCEPT `keep_token` (the session
    /// performing the action, so the user is not logged out mid-action).
    /// Called when a passkey is deleted: a lost device's passkey being
    /// removed must also kill that device's session. Returns the number
    /// of sessions deleted.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn delete_other_sessions(
        &self,
        user_id: i64,
        keep_token: &str,
    ) -> Result<u64, Error> {
        let result = sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token != ?")
            .bind(user_id)
            .bind(keep_token)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// Deletes all sessions expired at `now` (unix epoch millis); called
    /// on server startup. Returns the number of rows deleted.
    ///
    /// # Errors
    /// Returns an error on database failure.
    pub async fn delete_expired_sessions(&self, now: i64) -> Result<u64, Error> {
        let result = sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }
}

/// Runs the embedded migration baseline, handling the one-time history
/// squash from the original 0001–0004 chain.
///
/// `SQLx` normally rejects a database when an applied migration is no longer
/// present in the embedded directory. That is exactly what we want after
/// the cut-over, but it would prevent the first baseline release from
/// opening a current database. The compatibility branch is deliberately
/// narrow: only the complete old history is accepted, and the schema shape
/// is checked before missing-history validation is bypassed. The baseline
/// migration then removes the old history rows and records version 0005.
async fn run_migrations(pool: &SqlitePool) -> Result<(), Error> {
    let mut migrator = sqlx::migrate!("./migrations");
    let applied_migrations = applied_migrations(pool).await?;
    let applied_versions: Vec<i64> = applied_migrations
        .iter()
        .map(|migration| migration.version)
        .collect();
    let missing_version = applied_versions
        .iter()
        .find(|version| !migrator.version_exists(**version))
        .copied();

    if missing_version.is_some() {
        if !legacy_history_is_valid(pool, &applied_versions, &applied_migrations).await? {
            return Err(Error::MigrationHistoryNotCurrent);
        }
        migrator.set_ignore_missing(true);
    }

    migrator.run(pool).await?;
    Ok(())
}

/// Whether the applied history is exactly the one legacy history that
/// may be squashed: the complete `0001`–`0004` versions, authentic
/// metadata, and the schema those migrations produced. Shared by
/// [`run_migrations`] and the pre-backup validation in
/// [`migration_work_pending`] so both judge a history identically.
async fn legacy_history_is_valid(
    pool: &SqlitePool,
    applied_versions: &[i64],
    applied: &[AppliedMigration],
) -> Result<bool, Error> {
    Ok(applied_versions == [1, 2, 3, 4]
        && legacy_metadata_is_authentic(applied)
        && current_schema_is_present(pool).await?)
}

/// Returns applied migrations, or an empty list for a new database.
async fn applied_migrations(pool: &SqlitePool) -> Result<Vec<AppliedMigration>, Error> {
    let has_history: i64 = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = '_sqlx_migrations'
         )",
    )
    .fetch_one(pool)
    .await?;
    if has_history == 0 {
        let has_application_tables: i64 = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master
                 WHERE type = 'table'
                   AND name NOT LIKE 'sqlite_%'
                   AND name != '_sqlx_migrations'
             )",
        )
        .fetch_one(pool)
        .await?;
        if has_application_tables != 0 {
            return Err(Error::MigrationHistoryNotCurrent);
        }
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as::<_, AppliedMigration>(
        "SELECT version, description, success, checksum
         FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(pool)
    .await?)
}

/// Confirms that the legacy rows came from the deleted migration files, not
/// merely that their version numbers happen to be 1 through 4.
fn legacy_metadata_is_authentic(applied: &[AppliedMigration]) -> bool {
    applied.len() == LEGACY_MIGRATION_METADATA.len()
        && applied.iter().zip(LEGACY_MIGRATION_METADATA).all(
            |(actual, (version, description, checksum))| {
                actual.version == version
                    && actual.description == description
                    && actual.success
                    && actual.checksum.as_slice() == checksum
            },
        )
}

/// Checks the schema that migration 0004 produced before its history is
/// discarded. An older database must fail loudly instead of being mistaken
/// for the current baseline.
async fn current_schema_is_present(pool: &SqlitePool) -> Result<bool, Error> {
    const TABLES_AND_COLUMNS: [(&str, &[&str]); 8] = [
        ("users", &["id", "username", "created_at"]),
        (
            "passkeys",
            &[
                "id",
                "user_id",
                "credential_id",
                "name",
                "data",
                "created_at",
                "last_used_at",
            ],
        ),
        (
            "sessions",
            &["token", "user_id", "expires_at", "verified_at"],
        ),
        (
            "cards",
            &[
                "id",
                "user_id",
                "prompt",
                "solution",
                "state",
                "change_time",
                "next_time",
            ],
        ),
        (
            "autosaves",
            &["user_id", "prompt", "solution", "updated_at", "card_id"],
        ),
        ("labels", &["id", "user_id", "name"]),
        ("card_labels", &["card_id", "label_id"]),
        (
            "_sqlx_migrations",
            &["version", "description", "installed_on"],
        ),
    ];
    const FOREIGN_KEYS: [(&str, &str, &str, &str); 7] = [
        ("passkeys", "user_id", "users", "NO ACTION"),
        ("sessions", "user_id", "users", "NO ACTION"),
        ("cards", "user_id", "users", "NO ACTION"),
        ("autosaves", "user_id", "users", "NO ACTION"),
        ("labels", "user_id", "users", "NO ACTION"),
        ("card_labels", "card_id", "cards", "CASCADE"),
        ("card_labels", "label_id", "labels", "CASCADE"),
    ];

    for (table, expected_columns) in TABLES_AND_COLUMNS {
        let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind(table)
            .fetch_all(pool)
            .await?;
        if !expected_columns
            .iter()
            .all(|expected| columns.iter().any(|column| column == expected))
        {
            return Ok(false);
        }
    }

    if !has_index_with_columns(pool, "labels", &["user_id", "name"], true).await?
        || !has_index_with_columns(pool, "cards", &["user_id", "next_time"], false).await?
    {
        return Ok(false);
    }

    for (table, from, referenced_table, on_delete) in FOREIGN_KEYS {
        if !has_foreign_key(pool, table, from, referenced_table, on_delete).await? {
            return Ok(false);
        }
    }

    let cards_columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
        .bind("cards")
        .fetch_all(pool)
        .await?;
    if cards_columns.iter().any(|column| column == "disabled") {
        return Ok(false);
    }
    let unlabeled_cards: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cards c
         WHERE NOT EXISTS (
             SELECT 1 FROM card_labels cl WHERE cl.card_id = c.id
         )",
    )
    .fetch_one(pool)
    .await?;
    Ok(unlabeled_cards == 0)
}

/// Checks an index's ordered columns, optionally requiring uniqueness.
async fn has_index_with_columns(
    pool: &SqlitePool,
    table: &str,
    expected_columns: &[&str],
    unique: bool,
) -> Result<bool, Error> {
    let indexes: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, \"unique\" FROM pragma_index_list(?)")
            .bind(table)
            .fetch_all(pool)
            .await?;
    for (name, is_unique) in indexes {
        if unique && is_unique == 0 {
            continue;
        }
        let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_index_info(?)")
            .bind(name)
            .fetch_all(pool)
            .await?;
        if columns.len() == expected_columns.len()
            && columns
                .iter()
                .zip(expected_columns)
                .all(|(actual, expected)| actual == expected)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Checks one foreign-key relationship and its delete action.
async fn has_foreign_key(
    pool: &SqlitePool,
    table: &str,
    from: &str,
    referenced_table: &str,
    on_delete: &str,
) -> Result<bool, Error> {
    let present: i64 = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM pragma_foreign_key_list(?)
             WHERE \"table\" = ? AND \"from\" = ? AND \"on_delete\" = ?
         )",
    )
    .bind(table)
    .bind(referenced_table)
    .bind(from)
    .bind(on_delete)
    .fetch_one(pool)
    .await?;
    Ok(present != 0)
}

/// Current time as unix epoch millis, falling back to 0 if the system
/// clock is before the epoch.
fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The directory containing `path`. A bare relative path such as
/// `flasher.db` has an empty parent in `Path` terms; that means the
/// current directory (`.`), so `<cwd>/backups` is used consistently.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Whether running the embedded migrations would do any work, after
/// validating the applied history exactly as [`run_migrations`] will:
///
/// - a brand-new database (no applied migrations) counts as pending;
/// - applied versions missing from the embedded set are pending only
///   for the one valid legacy `0001`–`0004` squash case (authentic
///   metadata and the current schema present); any other unknown
///   version (e.g. a future `0007`) or failed legacy validation is
///   [`Error::MigrationHistoryNotCurrent`], returned here so the caller
///   fails *before* taking (and rotating) any backup;
/// - otherwise an embedded migration that is not yet applied is
///   pending.
///
/// The caller additionally gates on the file having pre-existed
/// non-empty, so fresh databases never trigger a backup. A database
/// with application tables but no migration history is rejected by
/// [`applied_migrations`] before any backup is considered.
async fn migration_work_pending(pool: &SqlitePool) -> Result<bool, Error> {
    let migrator = sqlx::migrate!("./migrations");
    let applied = applied_migrations(pool).await?;
    if applied.is_empty() {
        return Ok(true);
    }
    let applied_versions: Vec<i64> = applied.iter().map(|migration| migration.version).collect();
    let has_missing_version = applied_versions
        .iter()
        .any(|version| !migrator.version_exists(*version));
    if has_missing_version {
        if legacy_history_is_valid(pool, &applied_versions, &applied).await? {
            return Ok(true);
        }
        return Err(Error::MigrationHistoryNotCurrent);
    }
    Ok(migrator
        .iter()
        .any(|migration| !applied_versions.contains(&migration.version)))
}

/// The final backup file name for `attempt` (0 = unsuffixed, then
/// `-1`, `-2`, ... within the same second).
fn backup_target_name(name: &str, stamp: &str, attempt: u32) -> String {
    if attempt == 0 {
        format!("{name}-{stamp}.db")
    } else {
        format!("{name}-{stamp}-{attempt}.db")
    }
}

/// The unique temporary file name a `VACUUM INTO` snapshot is written
/// to before it is linked into its final name.
fn backup_temp_name(name: &str, pid: u32, seq: u64) -> String {
    format!(".tmp-{name}-{pid}-{seq}.db")
}

/// Sequence for [`backup_temp_name`]: unique per call in this process;
/// the pid distinguishes concurrent processes.
static BACKUP_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Moves the completed temporary snapshot `temp` into its final
/// timestamped name in `backups` without ever clobbering an existing
/// backup: `hard_link` fails with `AlreadyExists` instead of
/// overwriting, and the next `-<n>` suffix is tried. The temporary
/// file is removed on every outcome (success, exhaustion, or error),
/// and only that unique temp file is ever removed here.
fn move_temp_backup_to_target(
    temp: &Path,
    backups: &Path,
    name: &str,
    stamp: &str,
) -> Result<(), Error> {
    for attempt in 0..BACKUP_NAME_ATTEMPTS {
        let target = backups.join(backup_target_name(name, stamp, attempt));
        match std::fs::hard_link(temp, &target) {
            Ok(()) => {
                std::fs::remove_file(temp)?;
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                let _removed = std::fs::remove_file(temp);
                return Err(Error::Io(err));
            }
        }
    }
    let _removed = std::fs::remove_file(temp);
    Err(Error::Io(std::io::Error::other(
        "exhausted backup file name attempts",
    )))
}

/// Snapshots the open database to
/// `<db-parent>/backups/<db-name>-<yyyymmdd-hhmmss>.db` (UTC) via
/// `VACUUM INTO`, before migrations run. `VACUUM INTO` produces a
/// complete, self-contained, WAL-consistent database file including
/// all committed WAL frames, and requires a non-existing target.
///
/// The snapshot is first written to a unique temporary file in the
/// backups directory (cleaned up on error, and only that file), then
/// atomically hard-linked into the final timestamped name (see
/// [`move_temp_backup_to_target`]), so two concurrent writers in the
/// same second never clobber or delete each other's backup. After
/// writing a backup, only the newest [`BACKUPS_TO_KEEP`] backups of
/// this database are kept; older ones are deleted (see
/// [`prune_backups`] for the chronological ordering).
async fn backup_before_migration(pool: &SqlitePool, path: &Path) -> Result<(), Error> {
    let parent = parent_dir(path);
    let Some(file_name) = path.file_name() else {
        return Ok(());
    };
    let Some(name) = file_name.to_str() else {
        return Err(Error::Io(std::io::Error::other(
            "database file name is not valid UTF-8",
        )));
    };
    let backups = parent.join("backups");
    std::fs::create_dir_all(&backups)?;
    let stamp = OffsetDateTime::now_utc()
        .format(BACKUP_TIMESTAMP_FORMAT)
        .map_err(|err| Error::Io(std::io::Error::other(err)))?;
    // Pick a temporary name this process has not used and no other
    // process owns (pid + sequence).
    let mut temp: Option<std::path::PathBuf> = None;
    for _ in 0..BACKUP_NAME_ATTEMPTS {
        let seq = BACKUP_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = backups.join(backup_temp_name(name, std::process::id(), seq));
        if !candidate.exists() {
            temp = Some(candidate);
            break;
        }
    }
    let Some(temp) = temp else {
        return Err(Error::Io(std::io::Error::other(
            "exhausted backup temp file name attempts",
        )));
    };
    let Some(temp_name) = temp.to_str() else {
        return Err(Error::Io(std::io::Error::other(
            "backup path is not valid UTF-8",
        )));
    };
    if let Err(err) = sqlx::query("VACUUM INTO ?")
        .bind(temp_name)
        .execute(pool)
        .await
    {
        // Remove only our unique temp file (and any partial snapshot in
        // it) so a failed backup never leaves a truncated database
        // behind, then surface the error.
        let _removed = std::fs::remove_file(&temp);
        return Err(Error::Sqlx(err));
    }
    move_temp_backup_to_target(&temp, &backups, name, &stamp)?;
    prune_backups(&backups, name)
}

/// How many candidate file names `VACUUM INTO` may try when the plain
/// timestamped name is already taken within the same second.
const BACKUP_NAME_ATTEMPTS: u32 = 100;

/// How many pre-migration backups of a database are kept.
const BACKUPS_TO_KEEP: usize = 10;

/// Length of a backup timestamp (`yyyymmdd-hhmmss`).
const BACKUP_STAMP_LEN: usize = 15;

/// Chronological sort key `(timestamp, suffix)` for a backup file name
/// of `name`: the unsuffixed `<name>-<stamp>.db` is suffix 0, then
/// `-1`, `-2`, ..., `-10` in creation order within the same second.
/// (A plain lexical sort would order `-10` before `-2` and every
/// suffixed name before the unsuffixed one.) Names that do not carry a
/// `<stamp>-<digits>` suffix sort by their whole stem with suffix 0.
fn backup_sort_key(name: &str, file_name: &str) -> (String, u32) {
    let Some(body) = file_name
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return (file_name.to_owned(), 0);
    };
    let stem = if body.len() >= 3
        && body
            .get(body.len() - 3..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".db"))
    {
        &body[..body.len() - 3]
    } else {
        body
    };
    if let Some((timestamp, suffix)) = stem.rsplit_once('-')
        && timestamp.len() == BACKUP_STAMP_LEN
        && let Ok(suffix) = suffix.parse::<u32>()
    {
        return (timestamp.to_owned(), suffix);
    }
    (stem.to_owned(), 0)
}

/// Deletes all but the newest [`BACKUPS_TO_KEEP`] backups of `name` in
/// `backups`. Only files named `<name>-<stamp>.db` (as written by
/// [`backup_before_migration`]) are touched; they are ordered by
/// [`backup_sort_key`] (timestamp, then numeric suffix), so the oldest
/// by creation in the same second is pruned first.
fn prune_backups(backups: &Path, name: &str) -> Result<(), Error> {
    let prefix = format!("{name}-");
    let mut files: Vec<(String, u32, std::path::PathBuf)> = std::fs::read_dir(backups)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(&prefix)
                    && Path::new(n)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("db"))
            })
        })
        .filter_map(|path| {
            let file_name = path.file_name().and_then(|n| n.to_str())?;
            let (timestamp, suffix) = backup_sort_key(name, file_name);
            Some((timestamp, suffix, path))
        })
        .collect();
    files.sort();
    for old in files
        .iter()
        .take(files.len().saturating_sub(BACKUPS_TO_KEEP))
    {
        std::fs::remove_file(&old.2)?;
    }
    Ok(())
}

/// `yyyymmdd-hhmmss` for backup file names (UTC).
const BACKUP_TIMESTAMP_FORMAT: &[time::format_description::FormatItem<'_>] =
    time::macros::format_description!("[year][month][day]-[hour][minute][second]");

#[cfg(test)]
mod tests;

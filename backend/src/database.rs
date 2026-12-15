//! SQLite database layer for user authentication and password storage.

use bcrypt::{hash, verify, DEFAULT_COST};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePool},
    Row,
};
use std::sync::LazyLock;

/// bcrypt hash of a fixed dummy password. Verifying against it for unknown
/// emails keeps login timing constant so responses cannot be used to
/// enumerate which emails are registered.
static DUMMY_PASSWORD_HASH: LazyLock<String> = LazyLock::new(|| {
    hash("tsv-tennis-timing-guard", DEFAULT_COST)
        .expect("dummy bcrypt hash generation should not fail")
});

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthUser {
    pub id: i32,
    pub email: String,
    pub password_hash: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateUserRequest {
    pub email: String,
    pub password: String,
}

#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    pub async fn new(database_url: &str) -> Result<Self, sqlx::Error> {
        let options = database_url
            .parse::<SqliteConnectOptions>()?
            .foreign_keys(true);
        let pool = SqlitePool::connect_with(options).await?;

        // Create tables if they don't exist (SQLite syntax)
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS details (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                email TEXT UNIQUE NOT NULL,
                password TEXT NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )
            "#,
        )
        .execute(&pool)
        .await?;

        let legacy_user_id_type: Option<String> = sqlx::query_scalar(
            "SELECT type FROM pragma_table_info('reset_tokens') WHERE name = 'user_id'",
        )
        .fetch_optional(&pool)
        .await?;
        if legacy_user_id_type
            .as_deref()
            .is_some_and(|column_type| column_type.eq_ignore_ascii_case("INTEGER"))
        {
            sqlx::query("DROP TABLE reset_tokens")
                .execute(&pool)
                .await?;
        }

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS reset_tokens (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                token TEXT UNIQUE NOT NULL,
                user_id TEXT NOT NULL,
                created_at TEXT NOT NULL,
                expires_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&pool)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_reset_tokens_user_id ON reset_tokens(user_id)")
            .execute(&pool)
            .await?;

        Self::initialize_event_tables(&pool).await?;

        Ok(Database { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn initialize_event_tables(pool: &SqlitePool) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                type TEXT NOT NULL,
                title TEXT NOT NULL,
                description TEXT,
                event_date TEXT NOT NULL,
                start_time TEXT,
                end_time TEXT,
                location TEXT,
                signup_deadline TEXT,
                capacity INTEGER,
                allow_salad INTEGER NOT NULL,
                allow_cake INTEGER NOT NULL,
                allow_signups INTEGER NOT NULL DEFAULT 1,
                status TEXT NOT NULL,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            )
            "#,
        )
        .execute(pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS event_signups (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE,
                member_id TEXT NOT NULL,
                people_count INTEGER NOT NULL,
                salad_count INTEGER NOT NULL DEFAULT 0,
                cake_count INTEGER NOT NULL DEFAULT 0,
                comment TEXT,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(event_id, member_id)
            )
            "#,
        )
        .execute(pool)
        .await?;

        // Add allow_signups to events created before this column existed.
        let has_allow_signups: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('events') WHERE name = 'allow_signups'",
        )
        .fetch_one(pool)
        .await?;
        if has_allow_signups == 0 {
            sqlx::query("ALTER TABLE events ADD COLUMN allow_signups INTEGER NOT NULL DEFAULT 1")
                .execute(pool)
                .await?;
        }

        // Drop the legacy created_by column if it still exists.
        let has_created_by: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('events') WHERE name = 'created_by'",
        )
        .fetch_one(pool)
        .await?;
        if has_created_by > 0 {
            sqlx::query("ALTER TABLE events DROP COLUMN created_by")
                .execute(pool)
                .await?;
        }

        // Normalize legacy unpadded event dates ("2026-12-2") to canonical
        // %Y-%m-%d. Signup guards compare event_date as text, so an unpadded
        // value would sort wrongly and bypass the past-event rules. Rows that
        // do not parse are left untouched for the lenient Rust-side checks.
        let rows = sqlx::query("SELECT id, event_date FROM events")
            .fetch_all(pool)
            .await?;
        for row in rows {
            let stored: String = row.get("event_date");
            if let Ok(parsed) = chrono::NaiveDate::parse_from_str(stored.trim(), "%Y-%m-%d") {
                let canonical = parsed.to_string();
                if canonical != stored {
                    sqlx::query("UPDATE events SET event_date = ? WHERE id = ?")
                        .bind(&canonical)
                        .bind(row.get::<i64, _>("id"))
                        .execute(pool)
                        .await?;
                }
            }
        }

        // Every pooled connection is created from the same SqliteConnectOptions
        // with foreign_keys(true), so a single probe confirms the setting.
        let enabled: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(pool)
            .await?;
        if enabled != 1 {
            return Err(sqlx::Error::Protocol(
                "event tables require SQLite foreign keys enabled".into(),
            ));
        }
        Ok(())
    }

    /// Pings the database to verify connectivity.
    pub async fn health_check(&self) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn get_user_by_email(&self, email: &str) -> Result<Option<AuthUser>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, email, password, created_at FROM details WHERE LOWER(email) = LOWER(?)",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            Ok(Some(AuthUser {
                id: row.get("id"),
                email: row.get("email"),
                password_hash: row.get("password"),
                created_at: row.get("created_at"),
            }))
        } else {
            Ok(None)
        }
    }

    pub async fn create_user(&self, request: CreateUserRequest) -> Result<i32, sqlx::Error> {
        let password_hash = hash(&request.password, DEFAULT_COST)
            .map_err(|e| sqlx::Error::Configuration(Box::new(e)))?;

        let result = sqlx::query("INSERT INTO details (email, password) VALUES (?, ?)")
            .bind(request.email.to_lowercase())
            .bind(&password_hash)
            .execute(&self.pool)
            .await?;

        // For SQLite, use last_insert_rowid
        Ok(result.last_insert_rowid() as i32)
    }

    pub async fn verify_password(
        &self,
        email: &str,
        password: &str,
    ) -> Result<Option<AuthUser>, sqlx::Error> {
        let user = self.get_user_by_email(email).await?;
        // An unknown email still pays the bcrypt cost (see DUMMY_PASSWORD_HASH)
        // so a missing account is not distinguishable by response time.
        let password_hash = user
            .as_ref()
            .map(|u| u.password_hash.clone())
            .unwrap_or_else(|| DUMMY_PASSWORD_HASH.clone());
        let password_matches = verify(password, &password_hash)
            .map_err(|e| sqlx::Error::Configuration(Box::new(e)))?;
        Ok(user.filter(|_| password_matches))
    }

    pub async fn update_password(
        &self,
        user_id: i32,
        new_password: &str,
    ) -> Result<(), sqlx::Error> {
        let password_hash = hash(new_password, DEFAULT_COST)
            .map_err(|e| sqlx::Error::Configuration(Box::new(e)))?;

        sqlx::query("UPDATE details SET password = ? WHERE id = ?")
            .bind(&password_hash)
            .bind(user_id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Database;
    use sqlx::sqlite::SqlitePool;

    #[tokio::test]
    async fn drops_legacy_reset_tokens_table() {
        let path = std::env::temp_dir().join(format!(
            "tsv-tennis-reset-tokens-{}.db",
            uuid::Uuid::new_v4()
        ));
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let pool = SqlitePool::connect(&url).await.unwrap();
        sqlx::query(
            "CREATE TABLE details (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                email TEXT UNIQUE NOT NULL,
                password TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE reset_tokens (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                token TEXT NOT NULL,
                user_id INTEGER NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                expires_at DATETIME NOT NULL,
                FOREIGN KEY (user_id) REFERENCES details(id)
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let database = Database::new(&url).await.unwrap();
        sqlx::query(
            "INSERT INTO reset_tokens (token, user_id, created_at, expires_at) VALUES (?, ?, ?, ?)",
        )
        .bind("token")
        .bind("teable-user-id")
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-02T00:00:00Z")
        .execute(database.pool())
        .await
        .unwrap();

        database.pool().close().await;
        let _ = std::fs::remove_file(path);
    }
}

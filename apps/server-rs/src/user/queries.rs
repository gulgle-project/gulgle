use sqlx::PgPool;
use uuid::Uuid;

pub struct User {
    pub display_name: Option<String>,
    pub email: Option<String>,
}

/// Creates the user on their first login and refreshes their profile on later ones.
pub async fn upsert(
    db: &PgPool,
    provider: &str,
    external_id: &str,
    display_name: Option<&str>,
    email: Option<&str>,
) -> sqlx::Result<Uuid> {
    sqlx::query_scalar!(
        "INSERT INTO users (provider, external_id, display_name, email) VALUES ($1, $2, $3, $4)
         ON CONFLICT (provider, external_id)
             DO UPDATE SET display_name = excluded.display_name, email = excluded.email
         RETURNING id",
        provider,
        external_id,
        display_name,
        email,
    )
    .fetch_one(db)
    .await
}

pub async fn find(db: &PgPool, id: Uuid) -> sqlx::Result<Option<User>> {
    sqlx::query_as!(User, "SELECT display_name, email FROM users WHERE id = $1", id)
        .fetch_optional(db)
        .await
}

/// Settings and refresh sessions go with the user (`ON DELETE CASCADE`).
pub async fn delete(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query!("DELETE FROM users WHERE id = $1", id).execute(db).await?;
    Ok(())
}

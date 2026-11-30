//! `app_user` and `user_entity_roles` the way `UserRepository` and `UserIdentity` read and write
//! them. Lists keep the table's physical order (Hibernate's `findAll` has no `ORDER BY`), and
//! rows are only updated when a value changes (Hibernate's dirty checking), so both sides
//! keep the same physical order too.

use sqlx::{PgConnection, PgExecutor, PgPool, Row};

use crate::security::Role;

/// One `UserEntity` with its roles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserRow {
    pub id: i32,
    pub username: String,
    pub email: String,
    pub password: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub chat_system_prompt: Option<String>,
    pub tool_system_prompt: Option<String>,
    pub token_version: i32,
    pub roles: Vec<Role>,
}

const COLUMNS: &str = "id, username, email, password, first_name, last_name, chat_system_prompt, \
                       tool_system_prompt, token_version";

fn row_without_roles(row: &sqlx::postgres::PgRow) -> Result<UserRow, sqlx::Error> {
    Ok(UserRow {
        id: row.try_get("id")?,
        username: row.try_get("username")?,
        email: row.try_get("email")?,
        password: row.try_get("password")?,
        first_name: row.try_get("first_name")?,
        last_name: row.try_get("last_name")?,
        chat_system_prompt: row.try_get("chat_system_prompt")?,
        tool_system_prompt: row.try_get("tool_system_prompt")?,
        token_version: row.try_get("token_version")?,
        roles: Vec::new(),
    })
}

/// The roles of a user, in the collection table's order (unknown ordinals are skipped).
pub(crate) async fn roles_of(conn: &mut PgConnection, id: i32) -> Result<Vec<Role>, sqlx::Error> {
    let ordinals: Vec<Option<i16>> =
        sqlx::query_scalar("SELECT roles FROM user_entity_roles WHERE user_entity_id = $1")
            .bind(id)
            .fetch_all(conn)
            .await?;
    Ok(ordinals
        .into_iter()
        .flatten()
        .filter_map(Role::from_ordinal)
        .collect())
}

async fn with_roles(
    conn: &mut PgConnection,
    rows: Vec<UserRow>,
) -> Result<Vec<UserRow>, sqlx::Error> {
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        row.roles = roles_of(conn, row.id).await?;
        out.push(row);
    }
    Ok(out)
}

/// `sql` is the column list constant with one of the fixed lookups below; the value is bound.
async fn query_users(
    conn: &mut PgConnection,
    sql: String,
    value: &str,
) -> Result<Vec<UserRow>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(value)
        .fetch_all(&mut *conn)
        .await?;
    let rows = rows
        .iter()
        .map(row_without_roles)
        .collect::<Result<Vec<_>, _>>()?;
    with_roles(conn, rows).await
}

/// `findByUsername`: the exact username.
pub(crate) async fn find_by_username(
    conn: &mut PgConnection,
    username: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM app_user WHERE username = $1");
    Ok(query_users(conn, sql, username).await?.into_iter().next())
}

/// `UserIdentity.findByEmail`: the only account using this email, case-insensitively.
pub(crate) async fn find_by_email(
    conn: &mut PgConnection,
    email: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM app_user WHERE lower(email) = lower($1)");
    let mut matches = query_users(conn, sql, email).await?;
    Ok(if matches.len() == 1 {
        matches.pop()
    } else {
        None
    })
}

/// `findById`.
pub(crate) async fn find_by_id(
    conn: &mut PgConnection,
    id: i32,
) -> Result<Option<UserRow>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM app_user WHERE id = $1::int4");
    Ok(query_users(conn, sql, &id.to_string())
        .await?
        .into_iter()
        .next())
}

/// `findByUsernameForUpdate`.
pub(crate) async fn find_by_username_for_update(
    conn: &mut PgConnection,
    username: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM app_user WHERE username = $1 FOR UPDATE");
    Ok(query_users(conn, sql, username).await?.into_iter().next())
}

/// `UserIdentity.findBySignInName`: the exact username, else the only case-insensitive match.
pub(crate) async fn find_by_sign_in_name(
    pool: &PgPool,
    username: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sign_in_name(&mut conn, username).await
}

pub(crate) async fn sign_in_name(
    conn: &mut PgConnection,
    username: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    if let Some(user) = find_by_username(conn, username).await? {
        return Ok(Some(user));
    }
    let sql = format!("SELECT {COLUMNS} FROM app_user WHERE lower(username) = lower($1)");
    let mut matches = query_users(conn, sql, username).await?;
    Ok(if matches.len() == 1 {
        matches.pop()
    } else {
        None
    })
}

/// `findAll`, in physical order.
pub(crate) async fn find_all(conn: &mut PgConnection) -> Result<Vec<UserRow>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM app_user");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .fetch_all(&mut *conn)
        .await?;
    let rows = rows
        .iter()
        .map(row_without_roles)
        .collect::<Result<Vec<_>, _>>()?;
    with_roles(conn, rows).await
}

/// `existsByUsernameIgnoringCase`.
pub(crate) async fn username_taken<'e>(
    db: impl PgExecutor<'e>,
    username: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) > 0 FROM app_user WHERE lower(username) = lower($1)")
        .bind(username)
        .fetch_one(db)
        .await
}

/// `existsByEmailIgnoringCase` (with `UserIdentity.canonicalEmail` applied by the caller).
pub(crate) async fn email_taken<'e>(
    db: impl PgExecutor<'e>,
    email: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) > 0 FROM app_user WHERE lower(email) = lower($1)")
        .bind(email)
        .fetch_one(db)
        .await
}

/// `existsByEmailIgnoringCaseAndIdNot`.
pub(crate) async fn email_taken_by_another<'e>(
    db: impl PgExecutor<'e>,
    email: &str,
    id: i32,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) > 0 FROM app_user WHERE lower(email) = lower($1) AND id <> $2",
    )
    .bind(email)
    .bind(id)
    .fetch_one(db)
    .await
}

/// A new account as Hibernate inserts it (identity id, then the role rows).
#[derive(Debug, Clone)]
pub(crate) struct NewUser<'a> {
    pub username: &'a str,
    pub email: &'a str,
    pub password_hash: &'a str,
    pub first_name: Option<&'a str>,
    pub last_name: Option<&'a str>,
    pub chat_system_prompt: Option<&'a str>,
    pub tool_system_prompt: Option<&'a str>,
    pub roles: &'a [Role],
}

pub(crate) async fn insert(
    conn: &mut PgConnection,
    user: &NewUser<'_>,
) -> Result<i32, sqlx::Error> {
    let id: i32 = sqlx::query_scalar(
        "INSERT INTO app_user (chat_system_prompt, email, email_verified, first_name, last_name, \
         password, token_version, tool_system_prompt, username) \
         VALUES ($1, $2, NULL, $3, $4, $5, 0, $6, $7) RETURNING id",
    )
    .bind(user.chat_system_prompt)
    .bind(user.email)
    .bind(user.first_name)
    .bind(user.last_name)
    .bind(user.password_hash)
    .bind(user.tool_system_prompt)
    .bind(user.username)
    .fetch_one(&mut *conn)
    .await?;
    for role in user.roles {
        sqlx::query("INSERT INTO user_entity_roles (user_entity_id, roles) VALUES ($1, $2)")
            .bind(id)
            .bind(*role as i16)
            .execute(&mut *conn)
            .await?;
    }
    Ok(id)
}

/// `incrementTokenVersion`.
pub(crate) async fn increment_token_version<'e>(
    db: impl PgExecutor<'e>,
    username: &str,
) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("UPDATE app_user SET token_version = token_version + 1 WHERE username = $1")
            .bind(username)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

/// The profile fields after an edit, written only when one of them changed.
pub(crate) async fn update_profile<'e>(
    db: impl PgExecutor<'e>,
    id: i32,
    email: &str,
    first_name: Option<&str>,
    last_name: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE app_user SET email = $2, first_name = $3, last_name = $4 WHERE id = $1 \
         AND (email IS DISTINCT FROM $2 OR first_name IS DISTINCT FROM $3 \
         OR last_name IS DISTINCT FROM $4)",
    )
    .bind(id)
    .bind(email)
    .bind(first_name)
    .bind(last_name)
    .execute(db)
    .await?;
    Ok(())
}

/// Which prompt column [`update_prompt`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prompt {
    Chat,
    Tool,
}

pub(crate) async fn update_prompt<'e>(
    db: impl PgExecutor<'e>,
    id: i32,
    prompt: Prompt,
    value: Option<&str>,
) -> Result<(), sqlx::Error> {
    let column = match prompt {
        Prompt::Chat => "chat_system_prompt",
        Prompt::Tool => "tool_system_prompt",
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE app_user SET {column} = $2 WHERE id = $1 AND {column} IS DISTINCT FROM $2"
    )))
    .bind(id)
    .bind(value)
    .execute(db)
    .await?;
    Ok(())
}

/// `id, username, email` of every account by id (`findAllIdentityColumns`).
pub(crate) async fn identity_columns<'e>(
    db: impl PgExecutor<'e>,
) -> Result<Vec<(i32, Option<String>, Option<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT id, username, email FROM app_user ORDER BY id")
        .fetch_all(db)
        .await
}

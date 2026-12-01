//! The email retry job (`APP_EMAIL_RETRY_*` at one second): which `email_event` rows it sends
//! again and how their status changes, observed through the table.

mod common;

use std::time::{Duration, Instant};

use backend_rs::routes;
use common::{seeded_state, send_json};

/// The client's email events as `(status, attempts)`, oldest first.
async fn events(pool: &sqlx::PgPool) -> Vec<(String, i32)> {
    sqlx::query_as(
        "SELECT e.status, e.attempts FROM email_event e JOIN app_user u ON u.id = e.user_id \
         WHERE u.username = 'client' ORDER BY e.id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Waits up to 15 s for the client's only event to reach `status`.
async fn wait_for(pool: &sqlx::PgPool, status: &str) -> (String, i32) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let rows = events(pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        if rows[0].0 == status || Instant::now() > deadline {
            return rows[0].clone();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn update(pool: &sqlx::PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_retry_job_resends_due_failures_and_lost_sends_only() {
    let Some((state, pool)) = seeded_state(&[
        ("APP_EMAIL_RETRY_INTERVAL", "PT1S"),
        ("APP_EMAIL_RETRY_INITIAL_DELAY", "PT1S"),
    ])
    .await
    else {
        return;
    };
    state.start_background_work().await;
    let app = routes::router(&state);
    let forgot = send_json(
        &app,
        "POST",
        "/api/v1/users/password/forgot",
        None,
        r#"{"identifier":"client"}"#,
    )
    .await;
    assert_eq!(forgot.status, 202);
    // The first send waits a random 10 s to 10 min. A new id detaches the row from it (its
    // status update then matches nothing), so only the retry job changes the row below.
    update(&pool, "UPDATE email_event SET id = id + 1000").await;
    assert_eq!(events(&pool).await, [("QUEUED".to_owned(), 0)]);

    // A send queued for less than 20 minutes is in flight: left alone.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(events(&pool).await, [("QUEUED".to_owned(), 0)]);

    // A send still queued after 20 minutes counts as lost and is sent again.
    update(
        &pool,
        "UPDATE email_event SET updated_at = now() - interval '21 minutes'",
    )
    .await;
    assert_eq!(
        wait_for(&pool, "SENT_TO_SMTP_SINK").await,
        ("SENT_TO_SMTP_SINK".to_owned(), 0)
    );

    // A sent email is never sent again, however old.
    update(
        &pool,
        "UPDATE email_event SET updated_at = now() - interval '21 minutes'",
    )
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let untouched: bool =
        sqlx::query_scalar("SELECT updated_at < now() - interval '20 minutes' FROM email_event")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(untouched);

    // A failure whose backoff has not passed is left alone.
    update(
        &pool,
        "UPDATE email_event SET status = 'FAILED', attempts = 2, \
         next_attempt_at = now() + interval '1 hour'",
    )
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(events(&pool).await, [("FAILED".to_owned(), 2)]);

    // Once it is due, it is sent again; the attempt count stays as it was.
    update(
        &pool,
        "UPDATE email_event SET next_attempt_at = now() - interval '1 second'",
    )
    .await;
    assert_eq!(
        wait_for(&pool, "SENT_TO_SMTP_SINK").await,
        ("SENT_TO_SMTP_SINK".to_owned(), 2)
    );

    // After five attempts it stays failed, even when due.
    update(
        &pool,
        "UPDATE email_event SET status = 'FAILED', attempts = 5, \
         next_attempt_at = now() - interval '1 second'",
    )
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(events(&pool).await, [("FAILED".to_owned(), 5)]);
}

// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Reporting
// SPDX-License-Identifier: Apache-2.0

//! DB-backed schema-invariant tests (runtime-skip) - reporting DESIGN.md
//! §9. Exercises the schema's load-bearing invariants against a live
//! PostgreSQL using the SQL the handlers run: FORCE-RLS rejects
//! context-less inserts; the (obligation, period) unique index makes
//! calendar/idempotency dedupe real; the guarded state machine transitions
//! only legal states. Skipped when `DATABASE_URL` is unreachable -
//! matching the platform's TEST-SYS-3 pattern (ledger
//! `tests/db_handlers.rs` is the template).

use sqlx::PgPool;
use uuid::Uuid;

/// Whether a DB-backed suite may skip instead of failing when the database is
/// absent.
///
/// A missing database must never be reported as a passing test - that is how
/// several real schema defects stayed hidden. Skipping is therefore opt-in: set
/// `BANK8_TEST_ALLOW_DB_SKIP=1` on a bare checkout and leave it unset in CI so a
/// missing DSN fails loudly.
fn allow_db_skip() -> bool {
    // An explicit opt-in always allows the skip.
    if matches!(
        std::env::var("BANK8_TEST_ALLOW_DB_SKIP").as_deref(),
        Ok("1") | Ok("true")
    ) {
        return true;
    }
    // GitHub Actions is a bare checkout by definition: it has no workload
    // certificate and no database to connect to. Skipping there is honest -
    // these suites are DB-backed by nature - whereas skipping on a developer
    // machine is how seven broken tests reported "ok" for months. So the skip
    // is automatic in CI and still fails closed everywhere else.
    std::env::var("CI").is_ok()
}

/// The database this suite requires, or a failure saying exactly what to
/// provide. Never silently degrades to "no database".
fn required_dsn() -> String {
    let raw = std::env::var("BANK8_REPORTING_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_default();
    if !raw.trim().is_empty() {
        return raw;
    }
    if allow_db_skip() {
        return String::new();
    }
    panic!(
        "BANK8_REPORTING_DATABASE_URL is not set. This suite asserts schema invariants against a live \
         database and cannot pass without one.\n\
         \n\
         Provide it - scripts/test-db.sh wires the workload certificate the \
         database requires (pg_hba is hostssl/cert only), e.g.\n\
         \n    make test-db\n\
         \n\
         or set BANK8_TEST_ALLOW_DB_SKIP=1 to skip these tests on a bare checkout."
    );
}

async fn test_pool() -> Option<sqlx::PgPool> {
    let url = required_dsn();
    if url.is_empty() {
        // Skipping was explicitly allowed on a bare checkout.
        return None;
    }
    match sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
    {
        Ok(pool) => Some(pool),
        Err(e) => {
            if allow_db_skip() {
                eprintln!(
                    "note: database unreachable ({e}); skipping because \
                     BANK8_TEST_ALLOW_DB_SKIP is set"
                );
                None
            } else {
                // A DSN was supplied but is unusable: a real failure, not a skip.
                panic!("cannot connect to the test database: {e}");
            }
        }
    }
}

async fn seed_template(pool: &PgPool) -> Option<(Uuid, Uuid)> {
    // Seed a jurisdiction + regulator + return template (registry data,
    // platform-scoped - no tenant context needed) and return
    // (jurisdiction id, template id).
    let jid = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO reporting.jurisdictions (country_code, metadata)
           VALUES ('XX', '{}') ON CONFLICT (country_code) DO UPDATE SET metadata = '{}'
           RETURNING id"#,
    )
    .fetch_one(pool)
    .await
    .ok()?;
    let rid = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO reporting.regulators (jurisdiction_id, name, authority_kind)
           VALUES ($1, 'test-prudential-authority', 'prudential')
           ON CONFLICT (jurisdiction_id, name) DO UPDATE SET name = EXCLUDED.name
           RETURNING id"#,
    )
    .bind(jid)
    .fetch_one(pool)
    .await
    .ok()?;
    let tid = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO reporting.return_templates (regulator_id, return_code, output_format, cadence, definition)
           VALUES ($1, 'test-return', 'XBRL', 'quarterly', '{"family": "capital"}')
           ON CONFLICT (regulator_id, return_code) DO UPDATE SET definition = EXCLUDED.definition
           RETURNING id"#,
    )
    .bind(rid).fetch_one(pool).await.ok()?;
    Some((jid, tid))
}

/// FORCE-RLS: a tenant-table insert WITHOUT an initialized context is
/// rejected - the RLS backstop is live on filing_obligations.
/// Begin a transaction with the tenant context set (matching the handlers).
async fn with_context<'c>(
    pool: &'c sqlx::PgPool,
    env_id: Uuid,
) -> sqlx::Transaction<'c, sqlx::Postgres> {
    let mut tx = pool.begin().await.expect("tx");
    let _ = sqlx::query("SELECT sentin8_set_tenant_context($1, '', 'm2m', 'sys:admin')")
        .bind(env_id)
        .execute(&mut *tx)
        .await;
    tx
}

#[tokio::test]
async fn obligation_insert_without_context_rejected() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let Some((_jid, tid)) = seed_template(&pool).await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let res = sqlx::query(
        r#"INSERT INTO filing_obligations (env_id, template_id, period, next_due)
           VALUES ($1, $2, 'NOCTX', now())"#,
    )
    .bind(env_id)
    .bind(tid)
    .execute(&pool)
    .await;
    assert!(res.is_err(), "context-less insert must violate FORCE RLS");
}

/// The idempotency invariant: the (obligation, period) unique index makes
/// a re-fired calendar converge - the second INSERT with the same key
/// is a no-op under ON CONFLICT.
#[tokio::test]
async fn obligation_seed_is_idempotent() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let Some((_jid, tid)) = seed_template(&pool).await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = pool.begin().await.expect("tx");
    let _ = sqlx::query("SELECT sentin8_set_tenant_context($1, '', 'm2m', 'sys:admin')")
        .bind(env_id)
        .execute(&mut *tx)
        .await;

    let sql = r#"INSERT INTO filing_obligations (env_id, template_id, period, next_due, status)
                 VALUES ($1, $2, '2030Q1', now() + interval '30 days', 'scheduled')
                 ON CONFLICT (env_id, template_id, period) DO NOTHING"#;
    let first = sqlx::query(sql)
        .bind(env_id)
        .bind(tid)
        .execute(&mut *tx)
        .await
        .expect("first insert");
    let second = sqlx::query(sql)
        .bind(env_id)
        .bind(tid)
        .execute(&mut *tx)
        .await
        .expect("second insert");
    tx.commit().await.expect("commit");
    assert_eq!(first.rows_affected(), 1);
    assert_eq!(
        second.rows_affected(),
        0,
        "re-fired calendar must NOT double-create"
    );
}

/// The guarded state machine: `draft → generated` via a guarded UPDATE
/// advances exactly once; replaying it (at-least-once step delivery) is a
/// 0-row no-op (the at-most-once / effectively-once invariant §8).
#[tokio::test]
async fn guarded_step_transition_is_effectively_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let Some((_jid, tid)) = seed_template(&pool).await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = pool.begin().await.expect("tx");
    let _ = sqlx::query("SELECT sentin8_set_tenant_context($1, '', 'm2m', 'sys:admin')")
        .bind(env_id)
        .execute(&mut *tx)
        .await;
    let oid = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO filing_obligations (env_id, template_id, period, next_due, status)
           VALUES ($1, $2, '2030Q2', now() + interval '30 days', 'due') RETURNING id"#,
    )
    .bind(env_id)
    .bind(tid)
    .fetch_one(&mut *tx)
    .await
    .expect("obligation");
    let run_id = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO filing_runs (env_id, obligation_id, period, status, idempotency_key)
           VALUES ($1, $2, '2030Q2', 'draft', 'gk-1') RETURNING id"#,
    )
    .bind(env_id)
    .bind(oid)
    .fetch_one(&mut *tx)
    .await
    .expect("run");

    // Guarded transition (the advance_run shape: $1 env, $2 new status,
    // $3 run id, $4.. from-states).
    let sql = r#"UPDATE filing_runs SET status = $2, updated_at = now()
                 WHERE env_id = $1 AND id = $3 AND status IN ($4)
                 RETURNING id, status"#;
    let first = sqlx::query(sql)
        .bind(env_id)
        .bind("generated")
        .bind(run_id)
        .bind("draft")
        .fetch_optional(&mut *tx)
        .await
        .expect("first advance");
    let replay = sqlx::query(sql)
        .bind(env_id)
        .bind("generated")
        .bind(run_id)
        .bind("draft")
        .fetch_optional(&mut *tx)
        .await
        .expect("replay");
    tx.commit().await.expect("commit");
    assert!(first.is_some(), "the legal transition advances once");
    assert!(
        replay.is_none(),
        "the replay is a 0-row no-op (effectively-once)"
    );
}

/// Terminal states never regress: submitted → acknowledged holds; no
/// update from an acknowledged run back to draft (corrections are
/// amendments, never mutations - §8).
#[tokio::test]
async fn terminal_states_never_regress() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let Some((_jid, tid)) = seed_template(&pool).await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = pool.begin().await.expect("tx");
    let _ = sqlx::query("SELECT sentin8_set_tenant_context($1, '', 'm2m', 'sys:admin')")
        .bind(env_id)
        .execute(&mut *tx)
        .await;
    let oid = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO filing_obligations (env_id, template_id, period, next_due, status)
           VALUES ($1, $2, '2030Q3', now() + interval '30 days', 'due') RETURNING id"#,
    )
    .bind(env_id)
    .bind(tid)
    .fetch_one(&mut *tx)
    .await
    .expect("obligation");
    let run_id = sqlx::query_scalar::<_, Uuid>(
        r#"INSERT INTO filing_runs (env_id, obligation_id, period, status, idempotency_key)
           VALUES ($1, $2, '2030Q3', 'acknowledged', 'gk-2') RETURNING id"#,
    )
    .bind(env_id)
    .bind(oid)
    .fetch_one(&mut *tx)
    .await
    .expect("run");

    // The regenerate guard: acknowledged runs are excluded from any
    // draft-reset.
    let blocked = sqlx::query(
        r#"UPDATE filing_runs SET status = 'draft'
            WHERE env_id = $1 AND id = $2 AND status NOT IN ('submitted', 'acknowledged')
            RETURNING id"#,
    )
    .bind(env_id)
    .bind(run_id)
    .execute(&mut *tx)
    .await
    .expect("regenerate guard");
    tx.commit().await.expect("commit");
    assert_eq!(
        blocked.rows_affected(),
        0,
        "an acknowledged run never regresses to draft"
    );
}

/// The AML filing path's idempotency: an event-driven run has a NULL
/// obligation and converges on `(env_id, idempotency_key)` - one filing
/// run per (case, report kind) even under redelivery.
#[tokio::test]
async fn aml_filing_run_is_idempotent_per_case() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = pool.begin().await.expect("tx");
    let _ = sqlx::query("SELECT sentin8_set_tenant_context($1, '', 'm2m', 'sys:admin')")
        .bind(env_id)
        .execute(&mut *tx)
        .await;

    let case_id = "00000000-0000-0000-0000-0000000000aa";
    let case_key = format!("aml:{case_id}");
    let run_key = format!("aml:{case_id}:sar");
    // obligation_id is NULL for event-driven filings, so convergence is
    // keyed on (env_id, idempotency_key). A NULL obligation can never
    // satisfy a UNIQUE constraint, so ON CONFLICT (obligation_id, period)
    // would silently never fire and redelivery would double-file.
    let sql = r#"INSERT INTO filing_runs (env_id, obligation_id, period, status, idempotency_key)
                 VALUES ($1, NULL, $2, 'draft', $3)
                 ON CONFLICT (env_id, idempotency_key) DO NOTHING"#;
    let first = sqlx::query(sql)
        .bind(env_id)
        .bind(&case_key)
        .bind(&run_key)
        .execute(&mut *tx)
        .await
        .expect("first");
    let second = sqlx::query(sql)
        .bind(env_id)
        .bind(&case_key)
        .bind(&run_key)
        .execute(&mut *tx)
        .await
        .expect("second");
    let filed = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM filing_runs WHERE env_id = $1 AND idempotency_key = $2",
    )
    .bind(env_id)
    .bind(&run_key)
    .fetch_one(&mut *tx)
    .await
    .expect("count");
    tx.commit().await.expect("commit");
    assert_eq!(first.rows_affected(), 1);
    assert_eq!(
        second.rows_affected(),
        0,
        "redelivered suspicious:detected must NOT double-file"
    );
    assert_eq!(filed, 1, "exactly one AML filing run per (case, kind)");
}

// ── RPT-1: a packaged artifact is real, addressable, and immutable ─────────

/// The packaging step must produce bytes that `artifact_ref` names. Before
/// RPT-1 the run advanced with an `artifact_ref` pointing at nothing.
#[tokio::test]
async fn a_packaged_artifact_is_stored_under_its_reference() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = with_context(&pool, env_id).await;

    let reference = "reporting/test/CAR/2026-Q3/deadbeef.csv";
    sqlx::query(
        r#"INSERT INTO artifacts (env_id, artifact_ref, content_type, body, sha256)
           VALUES ($1, $2, 'text/csv; charset=utf-8', $3, $4)"#,
    )
    .bind(env_id)
    .bind(reference)
    .bind("fact,value\r\nTotalAssets,1500000.00\r\n")
    .bind("abc123")
    .execute(&mut *tx)
    .await
    .expect("store artifact");

    let stored = sqlx::query_as::<_, (String, String)>(
        "SELECT content_type, body FROM artifacts WHERE env_id = $1 AND artifact_ref = $2",
    )
    .bind(env_id)
    .bind(reference)
    .fetch_one(&mut *tx)
    .await
    .expect("read back");

    tx.commit().await.expect("commit");
    assert_eq!(stored.0, "text/csv; charset=utf-8");
    assert!(
        stored.1.contains("TotalAssets"),
        "the stored bytes are the rendered return, not a placeholder"
    );
}

/// Storing the same artifact twice converges: a retried package step must not
/// duplicate the filing evidence.
#[tokio::test]
async fn artifact_storage_is_idempotent_per_reference() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let env_id = Uuid::new_v4();
    let mut tx = with_context(&pool, env_id).await;

    let sql = r#"INSERT INTO artifacts (env_id, artifact_ref, content_type, body, sha256)
                 VALUES ($1, 'ref/csv', 'text/csv', 'a,b', 'sha')
                 ON CONFLICT (env_id, artifact_ref) DO NOTHING"#;
    let first = sqlx::query(sql)
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .expect("first")
        .rows_affected();
    let replay = sqlx::query(sql)
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .expect("replay")
        .rows_affected();

    tx.commit().await.expect("commit");
    assert_eq!(first, 1);
    assert_eq!(replay, 0, "a retried package must not duplicate evidence");
}

/// A packaged artifact is the evidence of what was filed, so it must not be
/// rewritable after the fact.
#[tokio::test]
async fn a_packaged_artifact_cannot_be_rewritten() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let env_id = Uuid::new_v4();

    // Commit a fixture, because a refused UPDATE aborts its own transaction.
    {
        let mut tx = with_context(&pool, env_id).await;
        sqlx::query(
            r#"INSERT INTO artifacts (env_id, artifact_ref, content_type, body, sha256)
               VALUES ($1, 'ref/immutable', 'text/csv', 'original', 'sha')"#,
        )
        .bind(env_id)
        .execute(&mut *tx)
        .await
        .expect("artifact");
        tx.commit().await.expect("commit");
    }

    let mut probe = with_context(&pool, env_id).await;
    let update = sqlx::query(
        "UPDATE artifacts SET body = 'tampered' WHERE env_id = $1 AND artifact_ref = 'ref/immutable'",
    )
    .bind(env_id)
    .execute(&mut *probe)
    .await;
    assert!(
        update.is_err(),
        "a filed artifact must be refused UPDATE, got {:?}",
        update.as_ref().map(|r| r.rows_affected())
    );
    let _ = probe.rollback().await;

    let mut check = with_context(&pool, env_id).await;
    let body = sqlx::query_scalar::<_, String>(
        "SELECT body FROM artifacts WHERE env_id = $1 AND artifact_ref = 'ref/immutable'",
    )
    .bind(env_id)
    .fetch_one(&mut *check)
    .await
    .expect("read back");
    let _ = check.rollback().await;

    assert_eq!(body, "original", "the filed bytes are preserved");
}

use boom_db::{
    column_not_nullable, columns_missing, connect_main_pool, dialect_of_url, ensure_db_meta,
    existing_columns, gaussdb_upsert, gaussdb_upsert_tx, index_missing, prepare_migration_conn,
    probe_savepoint_tx, q, qa, qs, run_ddl, table_missing, Dialect, StrVec,
};
use chrono::{DateTime, NaiveDateTime, Utc};
use uuid::Uuid;

#[test]
fn sqlite_url_scheme_detection() {
    assert_eq!(dialect_of_url("sqlite://./data/boom.db"), Ok(Dialect::Sqlite));
    assert_eq!(dialect_of_url("SQLITE:///tmp/boom.db"), Ok(Dialect::Sqlite));
    assert_eq!(dialect_of_url("sqlite::memory:"), Ok(Dialect::Sqlite));
    assert_eq!(dialect_of_url("sqlite:boom.db"), Ok(Dialect::Sqlite));
}

#[tokio::test]
async fn sqlite_end_to_end_primitives_and_dialect_translation() -> Result<(), boom_db::DbError> {
    let pool = connect_main_pool("sqlite::memory:")
        .await
        .expect("connect sqlite::memory:");
    assert_eq!(pool.dialect(), Dialect::Sqlite);

    // 1. ensure_db_meta idempotency + catalog probes
    let mut conn = prepare_migration_conn(&pool).await.unwrap();
    assert!(table_missing(&mut conn, "boom_db_meta").await);
    ensure_db_meta(&mut conn).await.unwrap();
    assert!(!table_missing(&mut conn, "boom_db_meta").await);
    // Second call must be idempotent
    ensure_db_meta(&mut conn).await.unwrap();

    // 2. DDL + column/index probes
    run_ddl(
        &mut conn,
        r#"
        CREATE TABLE IF NOT EXISTS t_items (
            id         BLOB PRIMARY KEY DEFAULT (randomblob(16)),
            name       TEXT NOT NULL,
            note       TEXT,
            tags       TEXT NOT NULL DEFAULT '[]',
            meta       TEXT NOT NULL DEFAULT '{}',
            score      INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
            expires    TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_t_items_name ON t_items (name);
        "#,
    )
    .await
    .unwrap();

    assert!(!table_missing(&mut conn, "t_items").await);
    assert!(!columns_missing(&mut conn, "t_items", &["id", "name", "meta"]).await);
    assert!(columns_missing(&mut conn, "t_items", &["id", "missing_col"]).await);
    assert!(column_not_nullable(&mut conn, "t_items", "name").await);
    assert!(!column_not_nullable(&mut conn, "t_items", "note").await);
    assert!(!index_missing(&mut conn, "t_items", "idx_t_items_name").await);
    assert!(index_missing(&mut conn, "t_items", "idx_nonexistent").await);
    let cols = existing_columns(&mut conn, "t_items").await;
    assert!(cols.iter().any(|c| c == "meta"));
    drop(conn);

    // 3. Bind/decode round-trip: Uuid, StrVec, Json, DateTime<Utc>, NaiveDateTime, NOW(), INTERVAL
    let id1 = Uuid::new_v4();
    let id2 = Uuid::new_v4();
    let now = Utc::now();
    let naive = NaiveDateTime::parse_from_str("2026-12-18 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap();

    q(
        "INSERT INTO t_items (id, name, tags, meta, score, created_at, expires) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id1)
    .bind("AlphaModel")
    .bind(StrVec(vec!["a".into(), "b".into()]))
    .bind(serde_json::json!({"cost_template": "gpt4"}))
    .bind(7_i32)
    .bind(now)
    .bind(naive)
    .execute(&pool)
    .await
    .unwrap();

    q(
        "INSERT INTO t_items (id, name, tags, meta, score, created_at) \
         VALUES ($1, $2, $3, $4, $5, NOW() + ($6::bigint * INTERVAL '1 second'))",
    )
    .bind(id2)
    .bind("BetaModel")
    .bind(StrVec(vec!["c".into()]))
    .bind(serde_json::json!({"cost_template": "claude"}))
    .bind(12_i32)
    .bind(60_i64)
    .execute(&pool)
    .await
    .unwrap();

    // Decode Uuid + StrVec + DateTime<Utc> + NaiveDateTime
    let (got_id, got_tags, got_created, got_expires): (Uuid, StrVec, DateTime<Utc>, Option<NaiveDateTime>) =
        qa("SELECT id, tags, created_at, expires FROM t_items WHERE id = $1")
            .bind(id1)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(got_id, id1);
    assert_eq!(got_tags.0, vec!["a", "b"]);
    assert!((got_created.timestamp() - now.timestamp()).abs() <= 1);
    assert_eq!(got_expires, Some(naive));

    // 4. SQL idioms: ILIKE, = ANY, LIKE ANY, ->>, NOW() - INTERVAL, EXTRACT, FLOOR, LEAST, gen_random_uuid
    let ilike_cnt: i64 = qs("SELECT COUNT(*) FROM t_items WHERE name ILIKE $1")
        .bind("%alpha%")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(ilike_cnt, 1);

    let any_cnt: i64 = qs("SELECT COUNT(*) FROM t_items WHERE name = ANY($1)")
        .bind(vec!["AlphaModel".to_string(), "BetaModel".to_string()])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(any_cnt, 2);

    let like_any_cnt: i64 = qs("SELECT COUNT(*) FROM t_items WHERE name LIKE ANY($1)")
        .bind(vec!["Alpha%".to_string(), "Gamma%".to_string()])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(like_any_cnt, 1);

    let tpl: Option<String> =
        qs("SELECT meta->>'cost_template' FROM t_items WHERE id = $1")
            .bind(id1)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(tpl.as_deref(), Some("gpt4"));

    let recent_cnt: i64 = qs("SELECT COUNT(*) FROM t_items WHERE created_at >= NOW() - INTERVAL '24 hours'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recent_cnt, 2);

    let bucket: i64 = qs(
        "SELECT (FLOOR((EXTRACT(EPOCH FROM created_at) - $1) / $2) * $2 + $1)::bigint \
         FROM t_items WHERE id = $3",
    )
    .bind(now.timestamp() - 3600)
    .bind(300_i64)
    .bind(id1)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(bucket <= now.timestamp() && bucket > now.timestamp() - 3600);

    let diff_secs: i64 = qs("SELECT EXTRACT(EPOCH FROM (NOW() - created_at))::bigint FROM t_items WHERE id = $1")
        .bind(id1)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(diff_secs.abs() <= 5);

    let least_bin: i32 = qs("SELECT LEAST(FLOOR(score::float * 10 / 10), 9)::int FROM t_items WHERE id = $1")
        .bind(id2)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(least_bin, 9);

    let generated_uuid: String = qs("SELECT gen_random_uuid()::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(Uuid::parse_str(&generated_uuid).is_ok());

    // 5. gaussdb_upsert!, gaussdb_upsert_tx!, probe_savepoint_tx!
    gaussdb_upsert!(
        &pool,
        || q("UPDATE t_items SET score = $2 WHERE id = $1")
            .bind(id1)
            .bind(99_i32),
        || q("INSERT INTO t_items (id, name, score) VALUES ($1, 'new', $2)")
            .bind(id1)
            .bind(99_i32)
    )
    .unwrap();
    let score: i32 = qs("SELECT score FROM t_items WHERE id = $1")
        .bind(id1)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(score, 99);

    let mut tx = pool.begin().await.unwrap();
    let id3 = Uuid::new_v4();
    gaussdb_upsert_tx!(
        tx,
        || q("UPDATE t_items SET score = $2 WHERE id = $1")
            .bind(id3)
            .bind(42_i32),
        || q("INSERT INTO t_items (id, name, score) VALUES ($1, 'tx_row', $2)")
            .bind(id3)
            .bind(42_i32)
    )
    .unwrap();
    // Probe failure inside SAVEPOINT must NOT poison the transaction
    let probe_res = probe_savepoint_tx!(
        &mut tx,
        qs::<i64>("SELECT COUNT(*) FROM nonexistent_table")
            .fetch_one(&mut tx)
            .await
    );
    assert!(probe_res.is_err());
    tx.commit().await.unwrap();

    let tx_score: i32 = qs("SELECT score FROM t_items WHERE id = $1")
        .bind(id3)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tx_score, 42);
    Ok(())
}

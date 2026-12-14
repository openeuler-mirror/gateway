//! Uses connection-local temporary tables only.
use boom_db::{ensure_db_meta, gaussdb_upsert, q, qs, DbConnection, DbError};

#[tokio::test]
#[ignore = "requires BOOM_TEST_PG_URL"]
async fn postgres_rejects_missing_writes_and_mismatched_markers() -> Result<(), DbError> {
    let pool = sqlx::PgPool::connect(&std::env::var("BOOM_TEST_PG_URL").unwrap()).await?;
    let mut conn = DbConnection::Pg(pool.acquire().await?);
    q("SET search_path TO pg_temp").execute(&mut conn).await?;
    q("CREATE TEMP TABLE upsert_test (id INT PRIMARY KEY, n INT UNIQUE CHECK(n > 0))")
        .execute(&mut conn)
        .await?;
    for (id, n, code) in [(1, -1, "23514"), (2, 2, "23505")] {
        if id == 2 {
            q("INSERT INTO upsert_test VALUES (1, 2)")
                .execute(&mut conn)
                .await?;
        }
        let err = gaussdb_upsert!(
            &mut conn,
            || q("UPDATE upsert_test SET n = $1 WHERE id = $2")
                .bind(n)
                .bind(id),
            || q("INSERT INTO upsert_test VALUES ($1, $2)")
                .bind(id)
                .bind(n)
        )
        .unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some(code)
        );
    }
    q("CREATE TEMP TABLE boom_db_meta (id INT PRIMARY KEY CHECK (id <> 1), dialect TEXT, schema_version BIGINT)")
        .execute(&mut conn).await?;
    let err = ensure_db_meta(&mut conn).await.unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    q("ALTER TABLE boom_db_meta DROP CONSTRAINT boom_db_meta_id_check")
        .execute(&mut conn)
        .await?;
    ensure_db_meta(&mut conn).await?;
    ensure_db_meta(&mut conn).await?;
    q("UPDATE boom_db_meta SET schema_version=99")
        .execute(&mut conn)
        .await?;
    assert!(ensure_db_meta(&mut conn).await.is_err());
    assert_eq!(
        qs::<i64>("SELECT schema_version FROM boom_db_meta")
            .fetch_one(&mut conn)
            .await?,
        99
    );
    Ok(())
}

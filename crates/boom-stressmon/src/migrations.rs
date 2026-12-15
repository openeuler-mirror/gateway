use boom_db::{
    columns_missing, existing_columns, index_missing, q, table_missing, DbConnection, DbError,
    DbPool, Dialect,
};

/// One row per (instance, 10s bucket). PK gives idempotent placement for
/// re-finalized buckets; the secondary index serves the incremental
/// `ts_secs > since` dashboard reads.
///
/// Dialect notes (MySql arm): 复合 PK 列 `instance_id` → `VARCHAR(255)`
/// （MySQL TEXT 不能进 PK）；`ts_secs` 上的二级索引由 [`run`] 以
/// `index_missing` 探针先行（MySQL 无 `CREATE INDEX IF NOT EXISTS`）。
pub fn stress_sample_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_stress_sample (
    instance_id           TEXT   NOT NULL,
    ts_secs               BIGINT NOT NULL,
    cpu_pct               REAL   NOT NULL DEFAULT 0,
    rss_bytes             BIGINT NOT NULL DEFAULT 0,
    worker_queue_depth    INT    NOT NULL DEFAULT 0,
    blocking_tasks_queued INT    NOT NULL DEFAULT 0,
    inflight              INT    NOT NULL DEFAULT 0,
    fc_queue              INT    NOT NULL DEFAULT 0,
    PRIMARY KEY (instance_id, ts_secs)
)"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_stress_sample (
    instance_id           VARCHAR(255) NOT NULL,
    ts_secs               BIGINT NOT NULL,
    cpu_pct               REAL   NOT NULL DEFAULT 0,
    rss_bytes             BIGINT NOT NULL DEFAULT 0,
    worker_queue_depth    INT    NOT NULL DEFAULT 0,
    blocking_tasks_queued INT    NOT NULL DEFAULT 0,
    inflight              INT    NOT NULL DEFAULT 0,
    fc_queue              INT    NOT NULL DEFAULT 0,
    PRIMARY KEY (instance_id, ts_secs)
)"#,
    }
}

pub fn stress_sample_ts_index_ddl() -> &'static str {
    r#"
CREATE INDEX IF NOT EXISTS idx_boom_stress_sample_ts ON boom_stress_sample (ts_secs)"#
}

pub async fn run(pool: &DbPool) -> Result<(), DbError> {
    let dialect = pool.dialect();
    let mut conn: DbConnection = pool.acquire().await?;
    // 探针先行：暖重启跳过已存在的表/索引/列，避免对热写表 boom_stress_sample 获取 DDL 锁。
    if table_missing(&mut conn, "boom_stress_sample").await {
        q(stress_sample_ddl(dialect)).execute(&mut conn).await?;
    }
    match dialect {
        Dialect::Pg => {
            if index_missing(&mut conn, "boom_stress_sample", "idx_boom_stress_sample_ts").await {
                q(stress_sample_ts_index_ddl()).execute(&mut conn).await?;
            }
            if columns_missing(&mut conn, "boom_stress_sample", &["fc_queue"]).await {
                q("ALTER TABLE boom_stress_sample ADD COLUMN IF NOT EXISTS fc_queue INT NOT NULL DEFAULT 0")
                    .execute(&mut conn)
                    .await?;
            }
        }
        Dialect::MySql => {
            // MySQL 8 无 ADD COLUMN IF NOT EXISTS（MariaDB 才有）——
            // information_schema 探针先行，同 index_missing 模式。
            let existing = existing_columns(&mut conn, "boom_stress_sample").await;
            if !existing.iter().any(|c| c == "fc_queue") {
                q("ALTER TABLE boom_stress_sample ADD COLUMN fc_queue INT NOT NULL DEFAULT 0")
                    .execute(&mut conn)
                    .await?;
            }
            if index_missing(&mut conn, "boom_stress_sample", "idx_boom_stress_sample_ts").await {
                q("CREATE INDEX idx_boom_stress_sample_ts ON boom_stress_sample (ts_secs)")
                    .execute(&mut conn)
                    .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddl_is_gaussdb_safe() {
        // GaussDB: no ON CONFLICT in DDL, TEXT ids, separate statements.
        for ddl in [
            stress_sample_ddl(Dialect::Pg),
            stress_sample_ts_index_ddl(),
        ] {
            let lower = ddl.to_lowercase();
            assert!(lower.contains("if not exists"));
            assert!(!lower.contains("on conflict"));
            assert!(!lower.contains("uuid"), "TEXT/BIGINT keys only");
            assert!(!lower.contains(";"), "one statement per query() call");
        }
        assert!(stress_sample_ddl(Dialect::Pg).contains("fc_queue"));
    }

    #[test]
    fn mysql_ddl_avoids_pg_only_syntax() {
        let lower = stress_sample_ddl(Dialect::MySql).to_lowercase();
        assert!(!lower.contains("create index if not exists"));
        assert!(lower.contains("instance_id           varchar(255) not null"));
        assert!(lower.contains("fc_queue"));
    }
}

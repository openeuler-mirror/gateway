use boom_db::{columns_missing, index_missing, q, qa, qs, run_ddl, DbConnection, DbError, Dialect};

/// DDL for boom_model_deployment table.
///
/// Dialect notes (MySql arm): 本串只含 `CREATE TABLE`（MySQL 原生幂等）；
/// PG 串内嵌的二级索引由 [`ensure_deployment_table`] 以 `index_missing`
/// 探针先行。`id` 是 `BINARY(16)`（sqlx Uuid 双向原生编解码），默认值
/// `UUID_TO_BIN(UUID())` 等价 PG `gen_random_uuid()`（均 v4 随机）；
/// `model_name` 进索引 → `VARCHAR(255)`；`source` 短枚举 → `VARCHAR(64)`
/// （MySQL TEXT 不接受字面量 DEFAULT）。
pub fn deployment_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_model_deployment (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    model_name        TEXT    NOT NULL,
    litellm_model     TEXT    NOT NULL,
    api_key           TEXT,
    api_key_env       BOOLEAN NOT NULL DEFAULT false,
    api_base          TEXT,
    api_version       TEXT,
    aws_region_name   TEXT,
    aws_access_key_id TEXT,
    aws_secret_access_key TEXT,
    rpm               BIGINT,
    tpm               BIGINT,
    timeout           BIGINT  NOT NULL DEFAULT 1200,
    headers           JSONB   NOT NULL DEFAULT '{}',
    request_defaults  JSONB   NOT NULL DEFAULT '{}',
    temperature       DOUBLE PRECISION,
    max_tokens        INTEGER,
    max_context_tokens BIGINT,
    inflight_scope    TEXT    NOT NULL DEFAULT 'per_node',
    enabled           BOOLEAN NOT NULL DEFAULT true,
    auto_disabled     BOOLEAN NOT NULL DEFAULT false,
    source            TEXT    NOT NULL DEFAULT 'yaml',
    deployment_id     TEXT,
    client_type_header BOOLEAN NOT NULL DEFAULT false,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_boom_deployment_model ON boom_model_deployment(model_name);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_model_deployment (
    id                BINARY(16) PRIMARY KEY DEFAULT (UUID_TO_BIN(UUID())),
    model_name        VARCHAR(255) NOT NULL,
    litellm_model     TEXT    NOT NULL,
    api_key           TEXT,
    api_key_env       BOOLEAN NOT NULL DEFAULT false,
    api_base          TEXT,
    api_version       TEXT,
    aws_region_name   TEXT,
    aws_access_key_id TEXT,
    aws_secret_access_key TEXT,
    rpm               BIGINT,
    tpm               BIGINT,
    timeout           BIGINT  NOT NULL DEFAULT 1200,
    headers           JSON    NOT NULL DEFAULT ('{}'),
    request_defaults  JSON    NOT NULL DEFAULT ('{}'),
    temperature       DOUBLE PRECISION,
    max_tokens        INTEGER,
    max_context_tokens BIGINT,
    inflight_scope    VARCHAR(64) NOT NULL DEFAULT 'per_node',
    enabled           BOOLEAN NOT NULL DEFAULT true,
    auto_disabled     BOOLEAN NOT NULL DEFAULT false,
    source            VARCHAR(64) NOT NULL DEFAULT 'yaml',
    deployment_id     TEXT,
    client_type_header BOOLEAN NOT NULL DEFAULT false,
    created_at        DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    updated_at        DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_model_deployment (
    id                BLOB PRIMARY KEY DEFAULT (randomblob(16)),
    model_name        TEXT    NOT NULL,
    litellm_model     TEXT    NOT NULL,
    api_key           TEXT,
    api_key_env       BOOLEAN NOT NULL DEFAULT false,
    api_base          TEXT,
    api_version       TEXT,
    aws_region_name   TEXT,
    aws_access_key_id TEXT,
    aws_secret_access_key TEXT,
    rpm               BIGINT,
    tpm               BIGINT,
    timeout           BIGINT  NOT NULL DEFAULT 1200,
    headers           TEXT    NOT NULL DEFAULT '{}',
    request_defaults  TEXT    NOT NULL DEFAULT '{}',
    temperature       REAL,
    max_tokens        INTEGER,
    max_context_tokens BIGINT,
    inflight_scope    TEXT    NOT NULL DEFAULT 'per_node',
    enabled           BOOLEAN NOT NULL DEFAULT true,
    auto_disabled     BOOLEAN NOT NULL DEFAULT false,
    source            TEXT    NOT NULL DEFAULT 'yaml',
    deployment_id     TEXT,
    client_type_header BOOLEAN NOT NULL DEFAULT false,
    created_at        TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    updated_at        TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);

CREATE INDEX IF NOT EXISTS idx_boom_deployment_model ON boom_model_deployment(model_name);
"#,
    }
}

/// deployment 表建表入口（CREATE 自含幂等 + 索引按方言分派）。
///
/// PG arm 与旧编排 `run_ddl(deployment_ddl())` 逐字节等价（CREATE + 索引
/// 同一 raw 批次）；MySql arm CREATE 后以 `index_missing` 探针决定是否
/// 建 `idx_boom_deployment_model`（MySQL 无 `CREATE INDEX IF NOT EXISTS`，
/// InnoDB online DDL 建索引不锁写）。
pub async fn ensure_deployment_table(conn: &mut DbConnection) -> Result<(), DbError> {
    run_ddl(conn, deployment_ddl(conn.dialect())).await?;
    if conn.dialect() == Dialect::MySql
        && index_missing(conn, "boom_model_deployment", "idx_boom_deployment_model").await
    {
        q("CREATE INDEX idx_boom_deployment_model ON boom_model_deployment(model_name)")
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Deployment request defaults; empty objects preserve existing behavior.
///
/// Dialect notes (MySql arm): 纯 `ADD COLUMN`（调用方 boom-main 已有
/// `columns_missing` 探针门控）。
pub fn migration_add_request_defaults(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => "ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS request_defaults JSONB NOT NULL DEFAULT '{}';",
        Dialect::MySql => "ALTER TABLE boom_model_deployment ADD COLUMN request_defaults JSON NOT NULL DEFAULT ('{}');",
        Dialect::Sqlite => "ALTER TABLE boom_model_deployment ADD COLUMN request_defaults TEXT NOT NULL DEFAULT '{}';",
    }
}

/// Migration: add auto_disabled column to existing tables.
pub fn migration_add_auto_disabled(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS auto_disabled BOOLEAN NOT NULL DEFAULT false;
"#,
        Dialect::MySql | Dialect::Sqlite => r#"
ALTER TABLE boom_model_deployment ADD COLUMN auto_disabled BOOLEAN NOT NULL DEFAULT false;
"#,
    }
}

/// Migration: add allowed_teams column (team ACL for private models).
/// NULL = public pool (normal permission rules); JSONB array = private model
/// accessible only to keys of the listed team_ids; empty array = locked for
/// all teams. Default NULL keeps every existing deployment public.
pub fn migration_add_allowed_teams(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS allowed_teams JSONB;
"#,
        Dialect::MySql => r#"
ALTER TABLE boom_model_deployment ADD COLUMN allowed_teams JSON;
"#,
        Dialect::Sqlite => r#"
ALTER TABLE boom_model_deployment ADD COLUMN allowed_teams TEXT;
"#,
    }
}

/// boom_model_deployment 的非致命列升级组（原 boom-main 内联编排归位——
/// §3 表所有权：这些列全部属于本 crate 的表）。
///
/// 语义与原编排逐条对齐：每条独立执行、错误吞掉（`let _ =`——非致命列，
/// 失败只降级对应特性）。PG arm 保持逐条 `q()`（prepared 协议、串字节
/// 不变）；MySql arm 无 `ADD COLUMN IF NOT EXISTS`，逐列 `columns_missing`
/// 探针先行、缺失才发纯 `ADD COLUMN`。
pub async fn ensure_deployment_columns(conn: &mut DbConnection) {
    let dialect = conn.dialect();
    // (列名, PG 串, MySQL 串) —— PG 串从 boom-main 原内联逐字节搬入。
    let columns: &[(&str, &str, &str)] = &[
        (
            "deployment_id",
            r#"ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS deployment_id TEXT"#,
            "ALTER TABLE boom_model_deployment ADD COLUMN deployment_id TEXT",
        ),
        (
            "quota_count_ratio",
            r#"ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS quota_count_ratio BIGINT DEFAULT 1"#,
            "ALTER TABLE boom_model_deployment ADD COLUMN quota_count_ratio BIGINT DEFAULT 1",
        ),
        (
            "max_inflight_queue_len",
            r#"ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS max_inflight_queue_len INTEGER"#,
            "ALTER TABLE boom_model_deployment ADD COLUMN max_inflight_queue_len INTEGER",
        ),
        (
            "max_context_len",
            r#"ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS max_context_len BIGINT"#,
            "ALTER TABLE boom_model_deployment ADD COLUMN max_context_len BIGINT",
        ),
        (
            "client_type_header",
            r#"ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS client_type_header BOOLEAN NOT NULL DEFAULT false"#,
            "ALTER TABLE boom_model_deployment ADD COLUMN client_type_header BOOLEAN NOT NULL DEFAULT false",
        ),
        (
            "serve_not_match",
            r#"ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS serve_not_match BOOLEAN NOT NULL DEFAULT false"#,
            "ALTER TABLE boom_model_deployment ADD COLUMN serve_not_match BOOLEAN NOT NULL DEFAULT false",
        ),
        (
            "model_info",
            r#"ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS model_info JSONB"#,
            "ALTER TABLE boom_model_deployment ADD COLUMN model_info JSON",
        ),
        (
            "auto_disabled",
            migration_add_auto_disabled(Dialect::Pg),
            migration_add_auto_disabled(Dialect::MySql),
        ),
        (
            "allowed_teams",
            migration_add_allowed_teams(Dialect::Pg),
            migration_add_allowed_teams(Dialect::MySql),
        ),
    ];
    match dialect {
        Dialect::Pg => {
            for (_, pg_sql, _) in columns {
                let _ = q(*pg_sql).execute(&mut *conn).await;
            }
        }
        Dialect::MySql | Dialect::Sqlite => {
            for (col, _, mysql_sql) in columns {
                if columns_missing(conn, "boom_model_deployment", &[col]).await {
                    let sql = if dialect == Dialect::Sqlite && *col == "model_info" {
                        "ALTER TABLE boom_model_deployment ADD COLUMN model_info TEXT"
                    } else if dialect == Dialect::Sqlite && *col == "allowed_teams" {
                        migration_add_allowed_teams(Dialect::Sqlite)
                    } else {
                        *mysql_sql
                    };
                    let _ = q(sql).execute(&mut *conn).await;
                }
            }
        }
    }
}

/// Migration: add the unified `visibility` column ('normal' | 'public' |
/// 'private', default 'normal').
///
/// Deliberately NO data-migration UPDATE here. The original
/// `UPDATE ... SET visibility='private' WHERE allowed_teams IS NOT NULL AND
/// visibility='normal'` re-ran on every boot and could never match a real
/// row: `allowed_teams` was introduced by the same commit as this column
/// (so pre-existing rows are NULL), and every write path since (CRUD,
/// seed, legacy sync) persists a non-NULL ACL only together with
/// visibility='private'. It only ever fired on accidental normal+ACL
/// states, silently re-privatizing models on each restart. Read paths
/// (visibility_from_db) already fail safe to Normal on stale combos.
///
/// Dialect notes (MySql arm): `VARCHAR(64)`——MySQL TEXT 列不接受字面量
/// DEFAULT；值域是三值枚举。传播语义（run_ddl + `?`）与原编排一致。
pub fn migration_add_visibility(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS visibility TEXT NOT NULL DEFAULT 'normal';
"#,
        Dialect::MySql => r#"
ALTER TABLE boom_model_deployment ADD COLUMN visibility VARCHAR(64) NOT NULL DEFAULT 'normal';
"#,
        Dialect::Sqlite => r#"
ALTER TABLE boom_model_deployment ADD COLUMN visibility TEXT NOT NULL DEFAULT 'normal';
"#,
    }
}

/// [`migration_add_visibility`] 的执行入口：MySql/SQLite arm 探针先行。
pub async fn ensure_visibility(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => run_ddl(conn, migration_add_visibility(Dialect::Pg)).await,
        d @ (Dialect::MySql | Dialect::Sqlite) => {
            if columns_missing(conn, "boom_model_deployment", &["visibility"]).await {
                run_ddl(conn, migration_add_visibility(d)).await?;
            }
            Ok(())
        }
    }
}

/// Migration: add `max_context_tokens` — context capability declaration for
/// rollback tiering (tokens, per-request ceiling; NULL = not participating).
/// Distinct from `max_context_len` (flow-control: chars, aggregate in-flight
/// budget for queue admission).
///
/// 传播语义（run_ddl + `?`）与原编排一致：DeploymentRow SELECTs 引用该列，
/// 加列失败必须让启动大声失败。
pub fn migration_add_max_context_tokens(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS max_context_tokens BIGINT;
"#,
        Dialect::MySql | Dialect::Sqlite => r#"
ALTER TABLE boom_model_deployment ADD COLUMN max_context_tokens BIGINT;
"#,
    }
}

/// [`migration_add_max_context_tokens`] 的执行入口：MySql/SQLite arm 探针先行。
pub async fn ensure_max_context_tokens(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => run_ddl(conn, migration_add_max_context_tokens(Dialect::Pg)).await,
        d @ (Dialect::MySql | Dialect::Sqlite) => {
            if columns_missing(conn, "boom_model_deployment", &["max_context_tokens"]).await {
                run_ddl(conn, migration_add_max_context_tokens(d)).await?;
            }
            Ok(())
        }
    }
}

/// Migration: add `inflight_scope` ('per_node' | 'cluster', default 'per_node')
/// controlling whether `max_inflight_queue_len` is enforced per gateway node
/// or split across live cluster instances.
pub fn migration_add_inflight_scope(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS inflight_scope TEXT NOT NULL DEFAULT 'per_node';
"#,
        Dialect::MySql => r#"
ALTER TABLE boom_model_deployment ADD COLUMN inflight_scope VARCHAR(64) NOT NULL DEFAULT 'per_node';
"#,
        Dialect::Sqlite => r#"
ALTER TABLE boom_model_deployment ADD COLUMN inflight_scope TEXT NOT NULL DEFAULT 'per_node';
"#,
    }
}

/// [`migration_add_inflight_scope`] 的执行入口：探针先行，避免暖库重放 DDL 锁表。
pub async fn ensure_inflight_scope(conn: &mut DbConnection) -> Result<(), DbError> {
    if columns_missing(conn, "boom_model_deployment", &["inflight_scope"]).await {
        run_ddl(conn, migration_add_inflight_scope(conn.dialect())).await?;
    }
    Ok(())
}

/// Model-level rollback target table (docs/rollback-design.md §3.2):
/// multiple targets per model — PK (model_name, target_model) prevents
/// duplicate pairs. The `priority` column orders same-tier targets
/// (lower = tried first; defaults to 0 = insertion order).
pub fn migration_create_rollback_target(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_model_rollback_target (
    model_name   TEXT NOT NULL,
    target_model TEXT NOT NULL,
    priority     INT NOT NULL DEFAULT 0,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (model_name, target_model)
)
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_model_rollback_target (
    model_name   VARCHAR(255) NOT NULL,
    target_model VARCHAR(255) NOT NULL,
    priority     INT NOT NULL DEFAULT 0,
    updated_at   DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (model_name, target_model)
)
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_model_rollback_target (
    model_name   TEXT NOT NULL,
    target_model TEXT NOT NULL,
    priority     INTEGER NOT NULL DEFAULT 0,
    updated_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    PRIMARY KEY (model_name, target_model)
)
"#,
    }
}

/// Migration: upgrade the old single-target table (PK=model_name) to the
/// multi-target schema (composite PK + priority column). Existing rows are
/// preserved with priority=0. Runs as ALTER statements guarded by column
/// existence checks (idempotent).
///
/// Dialect notes (MySql arm): PK 形态探测走 `information_schema.
/// key_column_usage`（MySQL 主键名恒为 `PRIMARY`，数列数即知形态）；
/// 旧单列 PK 用 `DROP PRIMARY KEY`（MySQL 无具名约束 DROP）。
pub async fn migration_upgrade_rollback_target_multi(
    conn: &mut DbConnection,
) -> Result<(), DbError> {
    if conn.dialect() == Dialect::Sqlite {
        // SQLite base DDL already creates `priority` + composite PK.
        if columns_missing(conn, "boom_model_rollback_target", &["priority"]).await {
            q("ALTER TABLE boom_model_rollback_target ADD COLUMN priority INTEGER NOT NULL DEFAULT 0")
                .execute(&mut *conn)
                .await?;
        }
        return Ok(());
    }
    // Add priority column if missing (probe SQL is portable: no schema
    // qualifier, single-database deployment).
    let has_priority: Option<(i32,)> = qa::<(i32,)>(
        "SELECT 1 FROM information_schema.columns \
         WHERE table_name = 'boom_model_rollback_target' AND column_name = 'priority' LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if has_priority.is_none() {
        q("ALTER TABLE boom_model_rollback_target ADD COLUMN priority INT NOT NULL DEFAULT 0")
            .execute(&mut *conn)
            .await?;
    }

    // Drop old PK (model_name) and add composite PK if needed.
    let need_composite_pk = match conn.dialect() {
        Dialect::Pg => {
            let has_composite_pk: Option<(i32,)> = qa::<(i32,)>(
                "SELECT 1 FROM pg_constraint \
                 WHERE conrelid = 'boom_model_rollback_target'::regclass \
                   AND contype = 'p' AND pg_get_constraintdef(oid) LIKE '%model_name, target_model%' LIMIT 1",
            )
            .fetch_optional(&mut *conn)
            .await?;
            has_composite_pk.is_none()
        }
        Dialect::MySql => {
            // 主键列数 < 2 = 旧单列形态（CREATE 的新表建出来就是复合）。
            let pk_cols: i64 = qs(
                "SELECT COUNT(*) FROM information_schema.key_column_usage \
                 WHERE table_schema = DATABASE() AND table_name = 'boom_model_rollback_target' \
                   AND constraint_name = 'PRIMARY'",
            )
            .fetch_one(&mut *conn)
            .await?;
            pk_cols < 2
        }
        Dialect::Sqlite => unreachable!(),
    };
    if need_composite_pk {
        // Drop the old single-column PK (ignore error — may not exist)
        match conn.dialect() {
            Dialect::Pg => {
                let _ = q(
                    "ALTER TABLE boom_model_rollback_target DROP CONSTRAINT boom_model_rollback_target_pkey",
                )
                .execute(&mut *conn)
                .await;
            }
            Dialect::MySql => {
                let _ = q("ALTER TABLE boom_model_rollback_target DROP PRIMARY KEY")
                    .execute(&mut *conn)
                    .await;
            }
            Dialect::Sqlite => unreachable!(),
        }
        // Add composite PK
        q(
            "ALTER TABLE boom_model_rollback_target \
             ADD PRIMARY KEY (model_name, target_model)",
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Intent-carrying removal of `rollback_enabled` (the Models-page pool
/// toggle). Participation is now the `max_context_tokens` DECLARATION alone,
/// so the old toggle's expressed intent must not be lost: any pool that had
/// a disabled instance was inert as a whole under the all-or-nothing gate —
/// clear every declaration in such pools so their behavior is UNCHANGED
/// (still no rollback) after the column is dropped. Cleared values are
/// logged as a recovery trail; operators opt back in by re-declaring in the
/// dashboard. No-op on fresh DBs (the column no longer exists there).
///
/// Dialect notes (MySql arm): 探针（information_schema 无 schema 限定）与
/// UPDATE（翻译器透传，`NOW()` 双方言通用）可移植；仅 DROP COLUMN 的
/// `IF EXISTS` 分派（MySQL 无——探针已确认列存在，纯 DROP）。
pub async fn migration_drop_rollback_enabled(
    conn: &mut DbConnection,
) -> Result<(), DbError> {
    let has_col = if conn.dialect() == Dialect::Sqlite {
        !columns_missing(conn, "boom_model_deployment", &["rollback_enabled"]).await
    } else {
        let exists: Option<(i32,)> = qa::<(i32,)>(
            "SELECT 1 FROM information_schema.columns \
             WHERE table_name = 'boom_model_deployment' AND column_name = 'rollback_enabled' LIMIT 1",
        )
        .fetch_optional(&mut *conn)
        .await?;
        exists.is_some()
    };
    if !has_col {
        return Ok(());
    }

    // Recovery trail BEFORE clearing (this is the only record of the values).
    let affected: Vec<(String, Option<String>, Option<i64>)> = qa::<(
        String,
        Option<String>,
        Option<i64>,
    )>(
        "SELECT model_name, deployment_id, max_context_tokens \
         FROM boom_model_deployment d \
         WHERE d.max_context_tokens IS NOT NULL \
           AND EXISTS (SELECT 1 FROM boom_model_deployment x \
                      WHERE x.model_name = d.model_name AND x.rollback_enabled = false) \
         ORDER BY model_name, created_at",
    )
    .fetch_all(&mut *conn)
    .await?;
    if !affected.is_empty() {
        tracing::warn!(
            count = affected.len(),
            "rollback migration: clearing max_context_tokens on {} declaration(s) in pools that had rollback disabled (toggle OFF was the operator's expressed intent). Recovery trail follows; re-declare in the dashboard to opt back in.",
            affected.len()
        );
        for (model, deploy, tokens) in &affected {
            tracing::warn!(
                model = %model,
                deployment_id = %deploy.as_deref().unwrap_or("-"),
                max_context_tokens = tokens.unwrap_or(0),
                "cleared declaration (rollback was disabled for this pool)"
            );
        }
        q(
            "UPDATE boom_model_deployment d \
             SET max_context_tokens = NULL, updated_at = NOW() \
             WHERE d.max_context_tokens IS NOT NULL \
               AND EXISTS (SELECT 1 FROM boom_model_deployment x \
                           WHERE x.model_name = d.model_name AND x.rollback_enabled = false)",
        )
        .execute(&mut *conn)
        .await?;
    }

    match conn.dialect() {
        Dialect::Pg => {
            q("ALTER TABLE boom_model_deployment DROP COLUMN IF EXISTS rollback_enabled")
                .execute(&mut *conn)
                .await?;
        }
        // 探针已确认列存在（has_col 才走到这里）。
        Dialect::MySql | Dialect::Sqlite => {
            q("ALTER TABLE boom_model_deployment DROP COLUMN rollback_enabled")
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// Migration: backfill deployment_id for legacy rows (NULL or '').
///
/// All insert paths (seed_rows_db / create_db / insert_yaml_source_db)
/// auto-generate a UUID when deployment_id is missing — FlowController
/// requires a non-empty id to register a slot. Rows written before that
/// behavior existed (or via direct SQL) can still carry NULL/'': those rows
/// lose their flow-control slot and fall back to host-derived kv identity.
///
/// Unlike the removed visibility backfill (whose WHERE could never match a
/// real row and silently re-privatized on each restart), this UPDATE only
/// matches identity-less rows, and the fill makes them non-matching —
/// genuinely idempotent, fires at most once per row.
///
/// Dialect notes (MySql arm): DML 走 q() 翻译器——`gen_random_uuid()::text`
/// 规则链（cast 删除 + 函数替换）自动产出 `UUID()`，无需双轨。
pub fn migration_backfill_deployment_id() -> &'static str {
    r#"
UPDATE boom_model_deployment
SET deployment_id = gen_random_uuid()::text, updated_at = NOW()
WHERE deployment_id IS NULL OR deployment_id = '';
"#
}

/// DDL for boom_model_alias table.
pub fn alias_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_model_alias (
    alias_name    TEXT PRIMARY KEY,
    target_model  TEXT    NOT NULL,
    hidden        BOOLEAN NOT NULL DEFAULT false,
    source        TEXT    NOT NULL DEFAULT 'yaml',
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_model_alias (
    alias_name    VARCHAR(255) PRIMARY KEY,
    target_model  TEXT    NOT NULL,
    hidden        BOOLEAN NOT NULL DEFAULT false,
    source        VARCHAR(64) NOT NULL DEFAULT 'yaml',
    updated_at    DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_model_alias (
    alias_name    TEXT PRIMARY KEY,
    target_model  TEXT    NOT NULL,
    hidden        BOOLEAN NOT NULL DEFAULT false,
    source        TEXT    NOT NULL DEFAULT 'yaml',
    updated_at    TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

/// DDL for boom_cost_template — billing rate templates referenced by
/// `boom_model_deployment.model_info->>'cost_template'`.
pub fn cost_template_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_cost_template (
    name                                 TEXT PRIMARY KEY,
    input_cost_per_million_tokens        DOUBLE PRECISION,
    cached_input_cost_per_million_tokens DOUBLE PRECISION,
    output_cost_per_million_tokens       DOUBLE PRECISION,
    created_at                           TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at                           TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_cost_template (
    name                                 VARCHAR(255) PRIMARY KEY,
    input_cost_per_million_tokens        DOUBLE PRECISION,
    cached_input_cost_per_million_tokens DOUBLE PRECISION,
    output_cost_per_million_tokens       DOUBLE PRECISION,
    created_at                           DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    updated_at                           DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_cost_template (
    name                                 TEXT PRIMARY KEY,
    input_cost_per_million_tokens        REAL,
    cached_input_cost_per_million_tokens REAL,
    output_cost_per_million_tokens       REAL,
    created_at                           TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    updated_at                           TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

/// DDL for boom_router_policy — the cluster scheduling policy group
/// (CLAUDE.md §7 global domain, single row). Seeded from the YAML
/// `router_settings` group on first boot; DB-authoritative afterwards.
/// `kvc_max_blocks` (← `kvc_aware.max_blocks`) is nullable on purpose:
/// deployments that created the table before the column existed get NULL,
/// and `read_or_seed` backfills it from the YAML value once (one-time
/// migration, DB authoritative thereafter).
///
/// Dialect notes (MySql arm): `CHECK (id = 1)` MySQL 8.0.16+ 强制执行
/// （更早版本解析忽略——不阻塞）；`schedule_policy` 短枚举 → `VARCHAR(64)`
/// （MySQL TEXT 无字面量 DEFAULT）。
pub fn router_policy_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_router_policy (
    id                              INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    schedule_policy                 TEXT NOT NULL DEFAULT 'round_robin',
    key_affinity_context_threshold  BIGINT NOT NULL DEFAULT 0,
    key_affinity_ttl_secs           BIGINT,
    rebalance_threshold             SMALLINT NOT NULL DEFAULT 20,
    kvc_router_ttl_secs             DOUBLE PRECISION NOT NULL DEFAULT 1200,
    kvc_max_blocks                  BIGINT,
    kvc_idle_cache_penalty_pct      BIGINT,
    kvc_dual_full_base_penalty_pct  BIGINT,
    updated_at                      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_router_policy (
    id                              INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    schedule_policy                 VARCHAR(64) NOT NULL DEFAULT 'round_robin',
    key_affinity_context_threshold  BIGINT NOT NULL DEFAULT 0,
    key_affinity_ttl_secs           BIGINT,
    rebalance_threshold             SMALLINT NOT NULL DEFAULT 20,
    kvc_router_ttl_secs             DOUBLE PRECISION NOT NULL DEFAULT 1200,
    kvc_max_blocks                  BIGINT,
    kvc_idle_cache_penalty_pct      BIGINT,
    kvc_dual_full_base_penalty_pct  BIGINT,
    updated_at                      DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_router_policy (
    id                              INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    schedule_policy                 TEXT NOT NULL DEFAULT 'round_robin',
    key_affinity_context_threshold  BIGINT NOT NULL DEFAULT 0,
    key_affinity_ttl_secs           BIGINT,
    rebalance_threshold             SMALLINT NOT NULL DEFAULT 20,
    kvc_router_ttl_secs             REAL NOT NULL DEFAULT 1200,
    kvc_max_blocks                  BIGINT,
    kvc_idle_cache_penalty_pct      BIGINT,
    kvc_dual_full_base_penalty_pct  BIGINT,
    updated_at                      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

/// Add `kvc_max_blocks` to pre-existing boom_router_policy tables (the
/// CREATE above only helps fresh installs; IF NOT EXISTS never alters an
/// existing table).
///
/// Dialect notes (MySql arm): 探针先行（MySQL 无 `ADD COLUMN IF NOT
/// EXISTS`）。PG arm 保持原"无条件 run_ddl"（串内 IF NOT EXISTS 自含幂等）。
pub async fn ensure_router_policy_max_blocks(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => {
            run_ddl(
                conn,
                r#"
ALTER TABLE boom_router_policy ADD COLUMN IF NOT EXISTS kvc_max_blocks BIGINT;
"#,
            )
            .await
        }
        Dialect::MySql | Dialect::Sqlite => {
            if columns_missing(conn, "boom_router_policy", &["kvc_max_blocks"]).await {
                q("ALTER TABLE boom_router_policy ADD COLUMN kvc_max_blocks BIGINT")
                    .execute(&mut *conn)
                    .await?;
            }
            Ok(())
        }
    }
}

/// Add `kvc_idle_cache_penalty_pct` and `kvc_dual_full_base_penalty_pct` to
/// pre-existing `boom_router_policy` tables.
pub async fn ensure_router_policy_kvc_penalties(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => {
            run_ddl(
                conn,
                r#"
ALTER TABLE boom_router_policy ADD COLUMN IF NOT EXISTS kvc_idle_cache_penalty_pct BIGINT;
ALTER TABLE boom_router_policy ADD COLUMN IF NOT EXISTS kvc_dual_full_base_penalty_pct BIGINT;
"#,
            )
            .await
        }
        Dialect::MySql | Dialect::Sqlite => {
            for col in [
                "kvc_idle_cache_penalty_pct",
                "kvc_dual_full_base_penalty_pct",
            ] {
                if columns_missing(conn, "boom_router_policy", &[col]).await {
                    let sql = format!("ALTER TABLE boom_router_policy ADD COLUMN {col} BIGINT");
                    q(&sql).execute(&mut *conn).await?;
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mysql_create_ddls() -> Vec<&'static str> {
        vec![
            deployment_ddl(Dialect::MySql),
            migration_create_rollback_target(Dialect::MySql),
            alias_ddl(Dialect::MySql),
            cost_template_ddl(Dialect::MySql),
            router_policy_ddl(Dialect::MySql),
        ]
    }

    #[test]
    fn mysql_ddl_avoids_pg_only_syntax() {
        for ddl in mysql_create_ddls() {
            let lower = ddl.to_lowercase();
            for banned in [
                "timestamptz",
                "jsonb",
                "gen_random_uuid",
                "now()",
                "add column if not exists",
                "create index if not exists",
                "concurrently",
            ] {
                assert!(
                    !lower.contains(banned),
                    "MySql DDL contains PG-only syntax {banned:?}:\n{ddl}"
                );
            }
        }
        // 拼接全部 MySQL ALTER 串一起查。
        let alters = [
            migration_add_request_defaults(Dialect::MySql),
            migration_add_auto_disabled(Dialect::MySql),
            migration_add_allowed_teams(Dialect::MySql),
        ]
        .concat();
        let lower = alters.to_lowercase();
        assert!(!lower.contains("if not exists"));
        assert!(!lower.contains("jsonb"));
    }

    #[test]
    fn mysql_ddl_uuid_pk_is_binary16() {
        let ddl = deployment_ddl(Dialect::MySql);
        assert!(ddl.contains("BINARY(16) PRIMARY KEY DEFAULT (UUID_TO_BIN(UUID()))"));
        // 索引列必须是 VARCHAR。
        assert!(ddl.contains("model_name        VARCHAR(255) NOT NULL"));
        // TEXT 带字面量 DEFAULT 的列已转 VARCHAR（MySQL TEXT 限制）。
        assert!(ddl.contains("source            VARCHAR(64) NOT NULL DEFAULT 'yaml'"));
    }

    #[test]
    fn pg_ddl_strings_preserved() {
        assert!(deployment_ddl(Dialect::Pg).contains("id                UUID PRIMARY KEY DEFAULT gen_random_uuid()"));
        assert!(deployment_ddl(Dialect::Pg).contains("CREATE INDEX IF NOT EXISTS idx_boom_deployment_model"));
        assert!(migration_add_visibility(Dialect::Pg).contains("ADD COLUMN IF NOT EXISTS visibility TEXT NOT NULL DEFAULT 'normal'"));
        assert!(migration_add_max_context_tokens(Dialect::Pg).contains("ADD COLUMN IF NOT EXISTS max_context_tokens BIGINT"));
        assert!(migration_backfill_deployment_id().contains("gen_random_uuid()::text"));
    }
}

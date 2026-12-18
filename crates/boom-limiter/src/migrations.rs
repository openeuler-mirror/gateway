use boom_db::{columns_missing, index_missing, q, run_ddl, DbConnection, DbError, Dialect};

/// DDL for boom_rate_limit_state table.
///
/// `tokens` and `costs_micros` are NEW columns added by the limiter
/// normalization refactor (boom-quota deletion). They are nullable + default 0
/// so pre-migration rows (counts-only) round-trip cleanly. `state_alter_ddl`
/// adds them idempotently on existing databases; fresh databases get them
/// from this base DDL.
///
/// PK is `(cache_key, window_start)`: rows hold per-window-generation global
/// counters and the multi-instance delta protocol applies add-deltas keyed by
/// generation, so an old generation's row survives alongside the new one
/// until the expiry purge removes it.
///
/// Dialect notes (MySql arm): PK 列 `cache_key` 是 `kc:{key_hash}:{kind}`
/// 形状的短标识（sha256 hex 64 + 前缀 + kind），`VARCHAR(255)` 覆盖有余
/// （MySQL 的 TEXT 不能做 PK）；`TIMESTAMPTZ` → `DATETIME(6)`，UTC 语义由
/// 连接守卫 `time_zone='+00:00'` 对齐（会话级，见 pool.rs）。
pub fn rate_limit_state_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_state (
    cache_key     TEXT NOT NULL,
    count         BIGINT NOT NULL DEFAULT 0,
    tokens        BIGINT,
    costs_micros  BIGINT,
    window_start  BIGINT NOT NULL,
    window_secs   BIGINT NOT NULL,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (cache_key, window_start)
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_state (
    cache_key     VARCHAR(255) NOT NULL,
    count         BIGINT NOT NULL DEFAULT 0,
    tokens        BIGINT,
    costs_micros  BIGINT,
    window_start  BIGINT NOT NULL,
    window_secs   BIGINT NOT NULL,
    updated_at    DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (cache_key, window_start)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_state (
    cache_key     TEXT NOT NULL,
    count         BIGINT NOT NULL DEFAULT 0,
    tokens        BIGINT,
    costs_micros  BIGINT,
    window_start  BIGINT NOT NULL,
    window_secs   BIGINT NOT NULL,
    updated_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    PRIMARY KEY (cache_key, window_start)
);
"#,
    }
}

/// Idempotent ALTER: widen the legacy single-column PK (cache_key) to the
/// composite (cache_key, window_start). Guarded by an information_schema
/// check so it is a true no-op on databases already migrated or freshly
/// created by the composite base DDL. Errors propagate (not swallowed): a
/// silently-skipped PK change would surface later as duplicate-key failures
/// on every window rollover push.
///
/// The candidate SELECT is wrapped in MAX() so it returns exactly one row
/// in ALL cases: vanilla PostgreSQL tolerates a 0-row SELECT INTO (the
/// variable stays NULL), but GaussDB's PL/pgSQL raises "query does not
/// return rows when INTO processed" — which aborted startup on databases
/// whose PK was already composite.
///
/// Dialect notes (MySql arm): 无 `DO $$` 块 — [`ensure_state_pk`] 以
/// `information_schema.key_column_usage` 探测 PK 列数（MySQL 主键名恒为
/// `PRIMARY`），单列才发 `DROP PRIMARY KEY, ADD PRIMARY KEY` 复合语句。
pub async fn ensure_state_pk(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => run_ddl(conn, STATE_PK_ALTER_PG).await,
        Dialect::MySql => {
            // MySQL 主键 constraint_name 固定为 'PRIMARY'：数 PK 列即可判断形态。
            // 复合主键 = 2 列（已迁移）；1 列 = 旧库单列 PK（必然是 cache_key——
            // 复合基线 DDL 建出来的就是两列）。
            let pk_cols: i64 = boom_db::qs(
                "SELECT COUNT(*) FROM information_schema.key_column_usage \
                 WHERE table_schema = DATABASE() AND table_name = 'boom_rate_limit_state' \
                   AND constraint_name = 'PRIMARY'",
            )
            .fetch_one(&mut *conn)
            .await?;
            if pk_cols == 1 {
                q("ALTER TABLE boom_rate_limit_state DROP PRIMARY KEY, \
                   ADD PRIMARY KEY (cache_key, window_start)")
                    .execute(&mut *conn)
                    .await?;
            }
            Ok(())
        }
        // SQLite base DDL already creates the composite PK (cache_key, window_start).
        Dialect::Sqlite => Ok(()),
    }
}

const STATE_PK_ALTER_PG: &str = r#"
DO $$
DECLARE pk_name TEXT;
BEGIN
    SELECT MAX(constraint_name) INTO pk_name
    FROM (SELECT tc.constraint_name
          FROM information_schema.table_constraints tc
          JOIN information_schema.key_column_usage k
            ON k.constraint_name = tc.constraint_name
           AND k.table_name = tc.table_name
          WHERE tc.table_name = 'boom_rate_limit_state'
            AND tc.constraint_type = 'PRIMARY KEY'
            AND tc.table_schema = current_schema()
          GROUP BY tc.constraint_name
          HAVING COUNT(*) = 1 AND BOOL_AND(k.column_name = 'cache_key')) c;

    IF pk_name IS NOT NULL THEN
        EXECUTE format('ALTER TABLE boom_rate_limit_state DROP CONSTRAINT %I', pk_name);
        ALTER TABLE boom_rate_limit_state
            ADD PRIMARY KEY (cache_key, window_start);
    END IF;
END $$;
"#;

/// DDL for the delta-push watermark table (multi-instance incremental sync).
///
/// One row per committed push batch. PK (instance_id, seq) makes pushes
/// idempotent: a retry after an ambiguous commit finds the row, skips the
/// DB re-apply, and replays only the in-memory mirror fix from the stored
/// batch. instance_id is a per-boot UUID, so seq restarts at 0 each boot and
/// rows are pruned after 2h (any retry horizon is far shorter).
///
/// Dialect notes (MySql arm): `JSONB` → `JSON`，默认值带括号（MySQL 8.0.13+
/// 表达式默认）；`'[]'` 保持数组 JSON 形态（StrVec 的 MySql 编码即 JSON 数组
/// 文本）。
pub fn quota_delta_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_quota_delta (
    instance_id       TEXT NOT NULL,
    seq               BIGINT NOT NULL,
    window_deltas     JSONB NOT NULL DEFAULT '[]',
    cumulative_deltas JSONB NOT NULL DEFAULT '[]',
    applied_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (instance_id, seq)
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_quota_delta (
    instance_id       VARCHAR(255) NOT NULL,
    seq               BIGINT NOT NULL,
    window_deltas     JSON NOT NULL DEFAULT ('[]'),
    cumulative_deltas JSON NOT NULL DEFAULT ('[]'),
    applied_at        DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (instance_id, seq)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_quota_delta (
    instance_id       TEXT NOT NULL,
    seq               BIGINT NOT NULL,
    window_deltas     TEXT NOT NULL DEFAULT '[]',
    cumulative_deltas TEXT NOT NULL DEFAULT '[]',
    applied_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    PRIMARY KEY (instance_id, seq)
);
"#,
    }
}

/// Idempotent ALTER: ensure pre-refactor databases have the new tokens and
/// costs_micros columns on boom_rate_limit_state. No-op on fresh DBs whose
/// base DDL already includes them.
///
/// Dialect notes (MySql arm): 无 `IF NOT EXISTS`（MySQL 8 的 ADD COLUMN 不
/// 支持）——调用方（boom-main Migration 6c）的 `columns_missing` 探针仍然
/// 先行；部分缺失（只有一列在）的异常形态会以 Duplicate column 失败启动，
/// fail-fast 优于静默漏列。
pub fn state_alter_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
DO $$
BEGIN
    BEGIN
        ALTER TABLE boom_rate_limit_state
            ADD COLUMN IF NOT EXISTS tokens       BIGINT,
            ADD COLUMN IF NOT EXISTS costs_micros BIGINT;
    EXCEPTION WHEN OTHERS THEN NULL; END;
END $$;
"#,
        Dialect::MySql => r#"
ALTER TABLE boom_rate_limit_state
    ADD COLUMN tokens       BIGINT,
    ADD COLUMN costs_micros BIGINT;
"#,
        Dialect::Sqlite => r#"
ALTER TABLE boom_rate_limit_state ADD COLUMN tokens BIGINT;
ALTER TABLE boom_rate_limit_state ADD COLUMN costs_micros BIGINT;
"#,
    }
}

/// DDL for the cumulative counters table.
///
/// `boom_rate_limit_cumulative` stores permanent counters (input/output token
/// totals, cost totals) keyed by `kc:{key_hash}:{kind}` / `tc:{team_id}:{kind}`.
/// These rows never expire; they are only cleared by explicit reset operations.
///
/// Ownership transferred from boom-quota (deleted) to boom-limiter during the
/// limiter normalization refactor. Table name and schema are unchanged.
pub fn cumulative_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_cumulative (
    cache_key   TEXT PRIMARY KEY,
    value       BIGINT NOT NULL DEFAULT 0,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_cumulative (
    cache_key   VARCHAR(255) PRIMARY KEY,
    value       BIGINT NOT NULL DEFAULT 0,
    updated_at  DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_cumulative (
    cache_key   TEXT PRIMARY KEY,
    value       BIGINT NOT NULL DEFAULT 0,
    updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

/// DDL for boom_key_plan_assignment table.
///
/// Dialect notes (MySql arm): `plan_name` 建为可空——PG arm 建为 NOT NULL 后
/// 由 [`assignment_alter_ddl`] 放宽（两步终态一致）；PK 列 `key_hash` 是
/// sha256 hex（64 字符），`VARCHAR(255)` 覆盖有余。
pub fn assignment_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_key_plan_assignment (
    key_hash     TEXT PRIMARY KEY,
    plan_name    TEXT NOT NULL,
    assigned_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_key_plan_assignment (
    key_hash     VARCHAR(255) PRIMARY KEY,
    plan_name    TEXT,
    assigned_at  DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_key_plan_assignment (
    key_hash     TEXT PRIMARY KEY,
    plan_name    TEXT,
    assigned_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

/// Idempotent ALTER for boom_key_plan_assignment: relax `plan_name` to NULL
/// so the table can represent three distinct states:
/// - **row absent**                → key was never explicitly assigned (follows default_plan at runtime)
/// - **plan_name IS NULL**         → user explicitly chose "no plan" (does NOT follow default_plan)
/// - **plan_name = 'some_name'`**  → user explicitly assigned a plan
///
/// Without NULL support, "unassign" deletes the row, which is indistinguishable
/// from "never configured" — both then fall back to default_plan, masking the
/// user's intent. See CLAUDE.md §9 (single source of truth for assignment state).
///
/// Dialect notes (MySql arm): `MODIFY` 重述列定义（MySQL 无
/// `ALTER COLUMN ... DROP NOT NULL`）。调用方（boom-main Migration 5）的
/// `column_not_nullable` 探针先行。
pub fn assignment_alter_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
DO $$
BEGIN
    ALTER TABLE boom_key_plan_assignment ALTER COLUMN plan_name DROP NOT NULL;
EXCEPTION WHEN OTHERS THEN NULL;
END $$;
"#,
        Dialect::MySql => r#"
ALTER TABLE boom_key_plan_assignment MODIFY plan_name TEXT NULL;
"#,
        // SQLite base DDL already declares plan_name nullable.
        Dialect::Sqlite => "",
    }
}

/// DDL for boom_team_plan_assignment table.
pub fn team_assignment_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_team_plan_assignment (
    team_id     TEXT PRIMARY KEY,
    plan_name   TEXT NOT NULL,
    assigned_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_team_plan_assignment (
    team_id     VARCHAR(255) PRIMARY KEY,
    plan_name   TEXT NOT NULL,
    assigned_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_team_plan_assignment (
    team_id     TEXT PRIMARY KEY,
    plan_name   TEXT NOT NULL,
    assigned_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

/// DDL for boom_rate_limit_plan table + indexes.
///
/// `is_default_team` is the team-plan counterpart of `is_default` — the
/// default-plan pointers must live in DB (not YAML) now that DB is the
/// runtime authority for plans. Both use partial unique indexes so at most
/// one row carries each flag.
///
/// The guard ALTER must run BEFORE `idx_boom_plan_default_team`: on an
/// upgrade-path DB the CREATE TABLE is a no-op (table exists without the
/// column), so without the ALTER the index creation fails with "column
/// is_default_team does not exist" and aborts every later migration.
///
/// Dialect notes (MySql arm): 本串只含 `CREATE TABLE`（MySQL 原生幂等）。
/// PG 串内嵌的 guard ALTER 与两个 partial unique index 无法直译——
/// MySQL 8 无部分索引，[`ensure_plan`] 用**可空生成列 + UNIQUE** 等价实现
/// （`IF(is_default, 1, NULL)`：false→NULL 可重复、true→1 被唯一约束，
/// 业务读写零感知——生成列自动维护，INSERT 列清单不含它）。
pub fn plan_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_plan (
    name              TEXT PRIMARY KEY,
    concurrency_limit INTEGER,
    rpm_limit         BIGINT,
    window_limits     JSONB  NOT NULL DEFAULT '[]',
    schedule          JSONB  NOT NULL DEFAULT '[]',
    is_default        BOOLEAN NOT NULL DEFAULT false,
    is_default_team   BOOLEAN NOT NULL DEFAULT false,
    source            TEXT    NOT NULL DEFAULT 'yaml',
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
ALTER TABLE boom_rate_limit_plan
    ADD COLUMN IF NOT EXISTS is_default_team BOOLEAN NOT NULL DEFAULT false;

CREATE UNIQUE INDEX IF NOT EXISTS idx_boom_plan_default
   ON boom_rate_limit_plan (is_default) WHERE is_default = true;
CREATE UNIQUE INDEX IF NOT EXISTS idx_boom_plan_default_team
   ON boom_rate_limit_plan (is_default_team) WHERE is_default_team = true;
"#,
        // source: MySQL 的 TEXT 列不允许字面量 DEFAULT（8.0.13+ 也只接受
        // 表达式形式）；值域 'yaml'/'db' 是短枚举，VARCHAR(64) 直放。
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_plan (
    name              VARCHAR(255) PRIMARY KEY,
    concurrency_limit INTEGER,
    rpm_limit         BIGINT,
    window_limits     JSON  NOT NULL DEFAULT ('[]'),
    schedule          JSON  NOT NULL DEFAULT ('[]'),
    is_default        BOOLEAN NOT NULL DEFAULT false,
    is_default_team   BOOLEAN NOT NULL DEFAULT false,
    source            VARCHAR(64) NOT NULL DEFAULT 'yaml',
    updated_at        DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_rate_limit_plan (
    name                    TEXT PRIMARY KEY,
    type                    TEXT NOT NULL DEFAULT 'key',
    member_plan             TEXT,
    concurrency_limit       INTEGER,
    rpm_limit               BIGINT,
    tpm_limit               BIGINT,
    total_token_limit       BIGINT,
    total_cost_limit_micros BIGINT,
    window_limits           TEXT NOT NULL DEFAULT '[]',
    schedule                TEXT NOT NULL DEFAULT '[]',
    is_default              BOOLEAN NOT NULL DEFAULT false,
    is_default_team         BOOLEAN NOT NULL DEFAULT false,
    source                  TEXT NOT NULL DEFAULT 'yaml',
    updated_at              TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_boom_plan_default
    ON boom_rate_limit_plan (is_default) WHERE is_default = true;
CREATE UNIQUE INDEX IF NOT EXISTS idx_boom_plan_default_team
    ON boom_rate_limit_plan (is_default_team) WHERE is_default_team = true;
"#,
    }
}

/// ALTER boom_rate_limit_plan: rename `key_*` columns to unprefixed names and
/// DROP the `team_*` columns. A plan is a generic template — the `type` field
/// (key/team) only gates which entity it may be assigned to, so all limit
/// columns are universal.
///
/// Idempotent — safe to run on every startup. On a fresh DB the RENAME will
/// be a no-op (columns don't exist) and the DROP will be a no-op (already
/// gone); on a pre-migration DB the rename + drop runs once and subsequent
/// starts skip through.
///
/// Cost columns are stored as BIGINT micros (1e-6 USD) to avoid
/// rust_decimal ↔ sqlx integration overhead. Conversion happens in
/// `row_to_plan` / `upsert_plan_db` via decimal_to_micros.
///
/// Dialect notes (MySql arm): PG 专属 `DO $$` 块——MySql 等价物在
/// [`ensure_plan`] 的探针分支（rename 按"新列缺失且旧列在"判、drop 按
/// "列在"判、add 按"列缺失"判）。
pub fn plan_alter_ddl() -> &'static str {
    r#"
-- DO block lets us catch per-statement errors and continue, which is the
-- only way to express "rename if exists, otherwise no-op" in pure SQL.
DO $$
BEGIN
    -- type / member_plan: kept for fresh DBs.
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            ADD COLUMN IF NOT EXISTS type         TEXT        NOT NULL DEFAULT 'key',
            ADD COLUMN IF NOT EXISTS member_plan  TEXT;
    EXCEPTION WHEN OTHERS THEN NULL; END;

    -- Rename key_* → unprefixed. No-op if the column is already renamed
    -- (or never existed on a fresh DB whose base DDL uses unprefixed names).
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            RENAME COLUMN key_tpm_limit TO tpm_limit;
    EXCEPTION WHEN OTHERS THEN NULL; END;
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            RENAME COLUMN key_total_tpm_limit TO total_tpm_limit;
    EXCEPTION WHEN OTHERS THEN NULL; END;
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            RENAME COLUMN key_total_cost_limit_micros TO total_cost_limit_micros;
    EXCEPTION WHEN OTHERS THEN NULL; END;

    -- Rename total_tpm_limit → total_token_limit. The old name was misleading:
    -- "TPM" is a per-minute concept, but this column is a cumulative cap.
    -- No-op on a fresh DB whose base DDL uses the new name.
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            RENAME COLUMN total_tpm_limit TO total_token_limit;
    EXCEPTION WHEN OTHERS THEN NULL; END;

    -- For fresh DBs whose base plan_ddl doesn't include these columns yet,
    -- ensure they exist (no-op on already-migrated DBs).
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            ADD COLUMN IF NOT EXISTS tpm_limit           BIGINT,
            ADD COLUMN IF NOT EXISTS total_token_limit   BIGINT,
            ADD COLUMN IF NOT EXISTS total_cost_limit_micros BIGINT;
    EXCEPTION WHEN OTHERS THEN NULL; END;

    -- DROP cost_limit_micros (per-minute cost cap was never needed in
    -- practice — only total_cost_limit is enforced). Idempotent.
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            DROP COLUMN IF EXISTS cost_limit_micros;
    EXCEPTION WHEN OTHERS THEN NULL; END;
    -- Also drop any legacy key_cost_limit_micros that pre-migration DBs may
    -- still carry (the RENAME above was removed, so the unprefixed form never
    -- came back; this clears the original column directly).
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            DROP COLUMN IF EXISTS key_cost_limit_micros;
    EXCEPTION WHEN OTHERS THEN NULL; END;

    -- DROP team_* columns. They are no longer read by any code path. The
    -- data is not migrated because no deployment has ever written production
    -- data to them (this is a pre-release refactor).
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            DROP COLUMN IF EXISTS team_concurrency_limit,
            DROP COLUMN IF EXISTS team_rpm_limit,
            DROP COLUMN IF EXISTS team_tpm_limit,
            DROP COLUMN IF EXISTS team_cost_limit_micros,
            DROP COLUMN IF EXISTS team_window_limits,
            DROP COLUMN IF EXISTS team_total_tpm_limit,
            DROP COLUMN IF EXISTS team_total_cost_limit_micros;
    EXCEPTION WHEN OTHERS THEN NULL; END;

    -- is_default_team: team-plan default pointer moved from YAML-only state
    -- to a DB column (DB-authoritative config refactor). No-op on fresh DBs
    -- whose base DDL already includes it.
    BEGIN
        ALTER TABLE boom_rate_limit_plan
            ADD COLUMN IF NOT EXISTS is_default_team BOOLEAN NOT NULL DEFAULT false;
    EXCEPTION WHEN OTHERS THEN NULL; END;
END $$;
"#
}

/// plan 表全量迁移入口（boom-main Migration 6 的两步 run_ddl 在此收敛为
/// 单调用）。PG arm 保持原批次结构：plan_ddl 整串 + plan_alter_ddl 整串，
/// 两次 run_ddl —— 与旧编排逐字节等价。
///
/// MySql arm：CREATE TABLE（原生幂等）→ 探针先行的列升级（is_default_team、
/// 生成列、唯一索引、rename/add/drop）——MySQL 8 没有 `ADD COLUMN IF NOT
/// EXISTS` / `CREATE INDEX IF NOT EXISTS` / `DO $$` / partial index，幂等
/// 全部由 catalog 探测承担。
pub async fn ensure_plan(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => {
            run_ddl(conn, plan_ddl(Dialect::Pg)).await?;
            run_ddl(conn, plan_alter_ddl()).await
        }
        Dialect::MySql => {
            run_ddl(conn, plan_ddl(Dialect::MySql)).await?;

            // ---- plan_ddl PG 串内嵌段的等价物 ----
            // guard ALTER：is_default_team 缺失才补（升级路径旧库）。
            if columns_missing(conn, "boom_rate_limit_plan", &["is_default_team"]).await {
                q("ALTER TABLE boom_rate_limit_plan \
                   ADD COLUMN is_default_team BOOLEAN NOT NULL DEFAULT false")
                    .execute(&mut *conn)
                    .await?;
            }
            // partial unique index ×2 → 可空生成列 + UNIQUE。
            // VIRTUAL 生成列免存储；MySQL 支持在其上建唯一索引。
            if columns_missing(conn, "boom_rate_limit_plan", &["is_default_flag"]).await {
                q("ALTER TABLE boom_rate_limit_plan ADD COLUMN is_default_flag TINYINT \
                   GENERATED ALWAYS AS (IF(is_default, 1, NULL)) VIRTUAL")
                    .execute(&mut *conn)
                    .await?;
            }
            if index_missing(conn, "boom_rate_limit_plan", "idx_boom_plan_default").await {
                q("CREATE UNIQUE INDEX idx_boom_plan_default \
                   ON boom_rate_limit_plan (is_default_flag)")
                    .execute(&mut *conn)
                    .await?;
            }
            if columns_missing(conn, "boom_rate_limit_plan", &["is_default_team_flag"]).await {
                q("ALTER TABLE boom_rate_limit_plan ADD COLUMN is_default_team_flag TINYINT \
                   GENERATED ALWAYS AS (IF(is_default_team, 1, NULL)) VIRTUAL")
                    .execute(&mut *conn)
                    .await?;
            }
            if index_missing(conn, "boom_rate_limit_plan", "idx_boom_plan_default_team").await {
                q("CREATE UNIQUE INDEX idx_boom_plan_default_team \
                   ON boom_rate_limit_plan (is_default_team_flag)")
                    .execute(&mut *conn)
                    .await?;
            }

            // ---- plan_alter_ddl DO 块的逐段等价 ----
            // add：列缺失才补。
            for (col, decl) in [
                ("type", "VARCHAR(16) NOT NULL DEFAULT 'key'"),
                ("member_plan", "VARCHAR(255)"),
                ("tpm_limit", "BIGINT"),
                ("total_token_limit", "BIGINT"),
                ("total_cost_limit_micros", "BIGINT"),
            ] {
                if columns_missing(conn, "boom_rate_limit_plan", &[col]).await {
                    q(format!(
                        "ALTER TABLE boom_rate_limit_plan ADD COLUMN {col} {decl}"
                    ))
                    .execute(&mut *conn)
                    .await?;
                }
            }
            // rename：新列缺失且旧列存在才改。按 PG DO 块的原顺序执行
            // （key_total_tpm_limit → total_tpm_limit → total_token_limit 是
            // 两跳链，顺序保证旧库终态与 PG 一致）。
            for (old, new) in [
                ("key_tpm_limit", "tpm_limit"),
                ("key_total_tpm_limit", "total_tpm_limit"),
                ("key_total_cost_limit_micros", "total_cost_limit_micros"),
                ("total_tpm_limit", "total_token_limit"),
            ] {
                if columns_missing(conn, "boom_rate_limit_plan", &[new]).await
                    && !columns_missing(conn, "boom_rate_limit_plan", &[old]).await
                {
                    q(format!(
                        "ALTER TABLE boom_rate_limit_plan RENAME COLUMN {old} TO {new}"
                    ))
                    .execute(&mut *conn)
                    .await?;
                }
            }
            // drop：列存在才删（team_* 从未被生产写过，pre-release 形态）。
            for col in [
                "cost_limit_micros",
                "key_cost_limit_micros",
                "team_concurrency_limit",
                "team_rpm_limit",
                "team_tpm_limit",
                "team_cost_limit_micros",
                "team_window_limits",
                "team_total_tpm_limit",
                "team_total_cost_limit_micros",
            ] {
                if !columns_missing(conn, "boom_rate_limit_plan", &[col]).await {
                    q(format!("ALTER TABLE boom_rate_limit_plan DROP COLUMN {col}"))
                        .execute(&mut *conn)
                        .await?;
                }
            }
            Ok(())
        }
        Dialect::Sqlite => {
            run_ddl(conn, plan_ddl(Dialect::Sqlite)).await?;
            for (col, decl) in [
                ("type", "TEXT NOT NULL DEFAULT 'key'"),
                ("member_plan", "TEXT"),
                ("tpm_limit", "BIGINT"),
                ("total_token_limit", "BIGINT"),
                ("total_cost_limit_micros", "BIGINT"),
                ("is_default_team", "BOOLEAN NOT NULL DEFAULT false"),
            ] {
                if columns_missing(conn, "boom_rate_limit_plan", &[col]).await {
                    q(format!(
                        "ALTER TABLE boom_rate_limit_plan ADD COLUMN {col} {decl}"
                    ))
                    .execute(&mut *conn)
                    .await?;
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mysql_ddls() -> Vec<&'static str> {
        vec![
            rate_limit_state_ddl(Dialect::MySql),
            quota_delta_ddl(Dialect::MySql),
            state_alter_ddl(Dialect::MySql),
            cumulative_ddl(Dialect::MySql),
            assignment_ddl(Dialect::MySql),
            assignment_alter_ddl(Dialect::MySql),
            team_assignment_ddl(Dialect::MySql),
            plan_ddl(Dialect::MySql),
        ]
    }

    #[test]
    fn mysql_ddl_avoids_pg_only_syntax() {
        for ddl in mysql_ddls() {
            let lower = ddl.to_lowercase();
            for banned in [
                "timestamptz",
                "jsonb",
                "do $$",
                "gen_random_uuid",
                "text[]",
                "now()",
                // CREATE TABLE IF NOT EXISTS 是 MySQL 原生幂等，仅禁 ALTER/INDEX 形态。
                "add column if not exists",
                "drop column if exists",
                "create index if not exists",
                "concurrently",
                " where is_default",
            ] {
                assert!(
                    !lower.contains(banned),
                    "MySql DDL contains PG-only syntax {banned:?}:\n{ddl}"
                );
            }
        }
    }

    #[test]
    fn mysql_ddl_uses_portable_types() {
        for ddl in mysql_ddls() {
            let lower = ddl.to_lowercase();
            if lower.contains("create table") {
                assert!(lower.contains("datetime(6)"), "missing DATETIME(6):\n{ddl}");
            }
        }
        // PK/索引列必须是 VARCHAR（MySQL TEXT 不能做 PK/索引）。
        assert!(rate_limit_state_ddl(Dialect::MySql).contains("cache_key     VARCHAR(255)"));
        assert!(cumulative_ddl(Dialect::MySql).contains("cache_key   VARCHAR(255)"));
        assert!(assignment_ddl(Dialect::MySql).contains("key_hash     VARCHAR(255)"));
        assert!(team_assignment_ddl(Dialect::MySql).contains("team_id     VARCHAR(255)"));
        assert!(plan_ddl(Dialect::MySql).contains("name              VARCHAR(255)"));
        // JSON 默认值必须带括号（MySQL 8.0.13+ 表达式默认值）。
        assert!(plan_ddl(Dialect::MySql).contains("DEFAULT ('[]')"));
        assert!(quota_delta_ddl(Dialect::MySql).contains("DEFAULT ('[]')"));
    }

    #[test]
    fn pg_ddl_strings_preserved() {
        // PG 串字节锚定（防手滑改写 PG 路径）。
        assert!(rate_limit_state_ddl(Dialect::Pg).contains("updated_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()"));
        assert!(plan_ddl(Dialect::Pg).contains("WHERE is_default = true"));
        assert!(plan_alter_ddl().contains("RENAME COLUMN key_tpm_limit TO tpm_limit"));
        assert!(state_alter_ddl(Dialect::Pg).contains("ADD COLUMN IF NOT EXISTS tokens"));
        assert!(assignment_alter_ddl(Dialect::Pg).contains("DROP NOT NULL"));
    }
}

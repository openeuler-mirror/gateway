//! 启动期 DDL 编排（组装层职责：boom-main 依赖所有模块，是唯一能
//! 按序引用各 crate DDL provider 的位置）。
//!
//! DDL 字符串所有权归各业务 crate（§3）：
//! - boom_audit:      boom_request_log, boom_user_tag_config
//! - boom_routing:    boom_model_deployment, boom_model_alias, rollback targets, cost templates, router policy
//! - boom_limiter:    boom_rate_limit_state, boom_key_plan_assignment, boom_rate_limit_plan, boom_quota_delta
//! - boom_gatekeeper: boom_client_block_rule, boom_client_blocklist_state
//! - boom_state:      boom_instance_state, boom_config_revision
//! - boom_stressmon:  boom_stress_sample
//! - boom_responses:  boom_response, boom_response_item
//! - boom_dashboard:  boom_config, boom_team_table, boom_verification_token
//! - boom_main:       boom_config_meta（seed 幂等标记）
//! - boom_db:         boom_db_meta（方言/版本一致性标记）+ 执行原语
//!
//! 每步幂等：CREATE IF NOT EXISTS + catalog 探测（probe-first，暖库上
//! 不发 DDL——DDL 即便是 no-op 也拿 AccessExclusiveLock）。执行原语与
//! 探测助手归 boom-db。Requires PostgreSQL 13+（内置 gen_random_uuid()）。
//!
//! 失败即致命：DB 是运行时权威，后续 seed/reconcile 硬依赖所有表存在；
//! 在这里吞错只会让它稍后以无关的 "relation does not exist" 复现。
//! 可选 DDL（lock_timeout、GaussDB DISTRIBUTE BY）在序列内部已降级
//! 为 warn。

use boom_db::{q, DbError, DbPool, Dialect};

/// Run all persistence-table migrations, in dependency order.
///
/// All DDL runs on a single acquired connection with `lock_timeout` set
/// (boom-db `prepare_migration_conn`), so stale locks from previous crashed
/// sessions can't cause indefinite hangs.
pub async fn run_all_migrations(pool: &DbPool) -> Result<(), DbError> {
    let mut conn = boom_db::prepare_migration_conn(pool).await?;
    let dialect = conn.dialect();

    // 0. Dialect/version consistency marker (boom-db mechanism table).
    // Multi-instance fail-fast: a mismatched row refuses to boot instead of
    // silently splitting the cluster.
    boom_db::ensure_db_meta(&mut conn).await?;

    // 1. Request logs (boom-audit owns all boom_request_log DDL).
    tracing::info!("Migration 1/7: request_log...");
    boom_audit::migrations::run_request_log_migration(&mut conn).await?;
    tracing::info!("Migration 1/7: done");

    // 2. Model deployments + aliases (boom-routing).
    tracing::info!("Migration 2/7: deployment...");
    boom_routing::migrations::ensure_deployment_table(&mut conn).await?;
    if boom_db::columns_missing(&mut conn, "boom_model_deployment", &["request_defaults"]).await {
        boom_db::run_ddl(
            &mut conn,
            boom_routing::migrations::migration_add_request_defaults(dialect),
        )
        .await?;
    }
    // Non-fatal column upgrades (deployment_id / quota_count_ratio / flow
    // control / client_type_header / serve_not_match / model_info /
    // auto_disabled / allowed_teams): per-statement error swallowing, no-op
    // on warm DBs. Dialect dispatch + probe-first inside the provider
    // (PG: IF NOT EXISTS per statement, MySql: columns_missing probe).
    boom_routing::migrations::ensure_deployment_columns(&mut conn).await;
    // Add the unified visibility column (no legacy-row UPDATE — see the
    // migration fn doc for why a boot-time flip was removed).
    // MUST go through run_ddl (raw_sql simple-query protocol).
    // q() uses the prepared protocol, which rejects multi-command
    // strings; combined with the previous `let _ =` error-swallowing that
    // left the column uncreated while every DeploymentRow SELECT referenced
    // it ("visibility" does not exist). Propagates with `?` — startup
    // should fail loudly when a hard-required column can't be added.
    boom_routing::migrations::ensure_visibility(&mut conn).await?;
    // Add max_context_tokens (rollback tiering capability, tokens). Same
    // run_ddl + `?` discipline as visibility: DeploymentRow SELECTs
    // reference the column, so a failed add must fail startup loudly.
    boom_routing::migrations::ensure_max_context_tokens(&mut conn).await?;
    // Add inflight_scope ('per_node' | 'cluster', default 'per_node').
    boom_routing::migrations::ensure_inflight_scope(&mut conn).await?;
    // Intent-carrying drop of rollback_enabled (pool toggle removal):
    // clears declarations in pools that had rollback disabled, then drops
    // the column. No-op on fresh DBs.
    boom_routing::migrations::migration_drop_rollback_enabled(&mut conn).await?;
    // Model-level rollback target table (rollback-design.md §3.2): PK on
    // model_name structurally guarantees one target per model.
    boom_db::run_ddl(
        &mut conn,
        boom_routing::migrations::migration_create_rollback_target(dialect),
    )
    .await?;
    // Upgrade existing single-target table to multi-target (add priority,
    // swap PK). No-op on fresh DBs (CREATE TABLE already has the new shape).
    if let Err(e) =
        boom_routing::migrations::migration_upgrade_rollback_target_multi(&mut conn).await
    {
        tracing::warn!("rollback target multi upgrade failed (continuing): {}", e);
    }
    // Model-level config table (visibility ACL / quota ratio / cost template
    // binding — semantics of the LOGICAL model, not of one deployment row).
    // Legacy deployment columns keep their values but stop being consumed;
    // boom-main materializes them into this table once after migrations.
    boom_db::run_ddl(&mut conn, boom_routing::model_config_ddl(dialect)).await?;
    // Backfill deployment_id for legacy rows written before insert-path
    // auto-generation (NULL/''): gives them a stable persisted identity for
    // flow-control slots and kv affinity. Idempotent — fires at most once
    // per row. Warn-and-continue: a failed backfill only degrades those rows
    // to host-derived kv identity, it must not block startup.
    match q(boom_routing::migrations::migration_backfill_deployment_id())
        .execute(&mut conn)
        .await
    {
        Ok(res) => {
            let n = res.rows_affected();
            if n > 0 {
                tracing::info!(
                    "Migration 2: backfilled deployment_id for {} legacy row(s)",
                    n
                );
            }
        }
        Err(e) => tracing::warn!(
            "Migration 2: deployment_id backfill failed (continuing): {}",
            e
        ),
    }
    tracing::info!("Migration 2/7: done");
    tracing::info!("Migration 3/7: alias...");
    boom_db::run_ddl(&mut conn, boom_routing::migrations::alias_ddl(dialect)).await?;
    tracing::info!("Migration 3/7: done");

    // 3. Rate limit state + assignments + plans (boom-limiter).
    tracing::info!("Migration 4/13: rate_limit_state...");
    boom_db::run_ddl(
        &mut conn,
        boom_limiter::migrations::rate_limit_state_ddl(dialect),
    )
    .await?;
    tracing::info!("Migration 4/13: done");
    tracing::info!("Migration 5/13: assignment...");
    boom_db::run_ddl(&mut conn, boom_limiter::migrations::assignment_ddl(dialect)).await?;
    // Idempotent: relax plan_name to NULL so "explicit no-plan" is distinct
    // from "never configured". See assignment_alter_ddl doc. Probe-first: the
    // ALTER takes an AccessExclusiveLock even as a no-op, and other
    // instances reconcile this table on their 5s revision poll.
    if boom_db::column_not_nullable(&mut conn, "boom_key_plan_assignment", "plan_name").await {
        boom_db::run_ddl(
            &mut conn,
            boom_limiter::migrations::assignment_alter_ddl(dialect),
        )
        .await?;
    }
    tracing::info!("Migration 5/13: done");
    tracing::info!("Migration 6/13: plan...");
    boom_limiter::migrations::ensure_plan(&mut conn).await?;
    tracing::info!("Migration 6/13: done");
    tracing::info!("Migration 6b/13: team_assignment...");
    boom_db::run_ddl(
        &mut conn,
        boom_limiter::migrations::team_assignment_ddl(dialect),
    )
    .await?;
    tracing::info!("Migration 6b/13: done");
    tracing::info!("Migration 6c/13: quota cumulative...");
    // Probe-first: every statement below is a no-op on a warm DB, but DDLs
    // take an AccessExclusiveLock even to discover that — and these tables
    // are push-hot (each instance's delta-push transaction touches them
    // once per quota_sync interval), so an unprobed restart landing inside
    // another instance's push window silently queues for the transaction's
    // whole remaining lifetime. Catalog probes are plain SELECTs and never
    // queue; DDLs run only when the shape check says they are actually
    // needed (fresh DB / upgrade / drift repair).
    if boom_db::table_missing(&mut conn, "boom_rate_limit_cumulative").await {
        boom_db::run_ddl(&mut conn, boom_limiter::migrations::cumulative_ddl(dialect)).await?;
    }
    // Add tokens + costs_micros columns to pre-refactor databases (fresh
    // tables from Migration 4's base DDL already include them).
    if boom_db::columns_missing(
        &mut conn,
        "boom_rate_limit_state",
        &["tokens", "costs_micros"],
    )
    .await
    {
        boom_db::run_ddl(
            &mut conn,
            boom_limiter::migrations::state_alter_ddl(dialect),
        )
        .await?;
    }
    // Widen the legacy cache_key PK to (cache_key, window_start) — required
    // by the multi-instance delta protocol (per-generation rows). Self-
    // probing (catalog read, no table lock when already composite);
    // errors propagate.
    boom_limiter::migrations::ensure_state_pk(&mut conn).await?;
    // Delta-push watermark table (idempotent incremental sync).
    if boom_db::table_missing(&mut conn, "boom_quota_delta").await {
        boom_db::run_ddl(
            &mut conn,
            boom_limiter::migrations::quota_delta_ddl(dialect),
        )
        .await?;
    }
    // GaussDB distributed: mark as REPLICATION so the table is copied to
    // every datanode. Without this, single-table queries still get routed
    // to a datanode where the table doesn't exist ("relation does not exist
    // on datanode"). Probe-first: a pgxc_class row for the table means a
    // previous boot already set the distribution (REPLICATION is the only
    // value this code sets), so the ALTER's exclusive lock on the
    // push-hot cumulative table is only paid on the first distributed boot.
    // No pgxc_class at all = not a distributed deployment (vanilla
    // Postgres / single-node openGauss): the ALTER would be a guaranteed
    // syntax error, so skip quietly instead of warning on every boot.
    match boom_db::pgxc_class_state(&mut conn).await {
        boom_db::PgxcClass::AlreadyDistributed => {
            tracing::debug!("Migration 6c: pgxc_class row present, skipping DISTRIBUTE BY")
        }
        boom_db::PgxcClass::NotDistributed => tracing::debug!(
            "Migration 6c: no pgxc_class (single-node deployment), skipping DISTRIBUTE BY"
        ),
        boom_db::PgxcClass::NeedsDistribute | boom_db::PgxcClass::ProbeFailed => {
            match q("ALTER TABLE boom_rate_limit_cumulative DISTRIBUTE BY REPLICATION")
                .execute(&mut conn)
                .await
            {
                Ok(_) => tracing::info!("Migration 6c: ALTER DISTRIBUTE BY REPLICATION ok"),
                Err(e) => tracing::warn!(
                    "Migration 6c: ALTER DISTRIBUTE BY REPLICATION failed (continuing): {}",
                    e
                ),
            }
        }
    }
    tracing::info!("Migration 6c/13: done");

    // 4. KV config store (dashboard-owned).
    tracing::info!("Migration 7/8: boom_config...");
    boom_dashboard::migrations::ensure_config_kv_table(&mut conn).await?;
    tracing::info!("Migration 7/8: done");

    // 5. Team table (dashboard-owned).
    tracing::info!("Migration 8/8: boom_team_table...");
    boom_dashboard::migrations::ensure_team_table(&mut conn).await?;
    tracing::info!("Migration 8/8: done");

    // 6. Verification token table (boom-auth domain, DDL homed in dashboard).
    tracing::info!("Migration 9/9: boom_verification_token...");
    boom_dashboard::migrations::ensure_verification_token_table(&mut conn).await?;
    tracing::info!("Migration 9/9: done");

    // 7. Client block rules (boom-gatekeeper).
    tracing::info!("Migration 10: client_block_rule...");
    boom_db::run_ddl(
        &mut conn,
        boom_gatekeeper::migrations::block_rule_ddl(dialect),
    )
    .await?;
    tracing::info!("Migration 10: done");

    // 8. Client blocklist global switch (boom-gatekeeper, single row).
    tracing::info!("Migration 11: client_blocklist_state...");
    boom_db::run_ddl(
        &mut conn,
        boom_gatekeeper::migrations::blocklist_state_ddl(dialect),
    )
    .await?;
    tracing::info!("Migration 11: done");

    // 10. Cost templates (boom-routing).
    tracing::info!("Migration 14: cost_template...");
    boom_db::run_ddl(
        &mut conn,
        boom_routing::migrations::cost_template_ddl(dialect),
    )
    .await?;
    tracing::info!("Migration 14: done");

    // 11. User tag header config (boom-audit, single row).
    tracing::info!("Migration 15: user_tag_config...");
    boom_db::run_ddl(
        &mut conn,
        boom_audit::migrations::user_tag_config_ddl(dialect),
    )
    .await?;
    tracing::info!("Migration 15: done");

    // 12. Cluster scheduling policy group (boom-routing, single row).
    tracing::info!("Migration 16: router_policy...");
    boom_db::run_ddl(
        &mut conn,
        boom_routing::migrations::router_policy_ddl(dialect),
    )
    .await?;
    tracing::info!("Migration 16: done");

    // 13. kvc_max_blocks column for pre-existing router_policy tables.
    tracing::info!("Migration 17: router_policy kvc_max_blocks...");
    boom_routing::migrations::ensure_router_policy_max_blocks(&mut conn).await?;
    tracing::info!("Migration 17: done");

    // 14. kvc cache-loss penalty columns for pre-existing router_policy tables.
    tracing::info!("Migration 18: router_policy kvc cache penalties...");
    boom_routing::migrations::ensure_router_policy_kvc_penalties(&mut conn).await?;
    tracing::info!("Migration 18: done");

    // Connection returns to pool on drop.
    drop(conn);

    // Post-connection steps: providers that own their own single-purpose
    // runner (acquire their own connection — each is idempotent).

    // Response store DDL (boom-responses owns boom_response* tables).
    // Tolerant: a failure logs an error and continues (the response store
    // degrades at runtime, it does not block boot).
    if let Err(e) = boom_responses::migrations::run(pool).await {
        tracing::error!("Failed to run responses-store migration: {}", e);
    }
    // Cross-instance mechanism tables (boom-state owns
    // boom_instance_state / boom_config_revision). Fatal like the main
    // sequence: the revision watcher and heartbeat depend on them existing.
    boom_state::migrations::run(pool).await?;
    // System-pressure point store (boom-stressmon owns boom_stress_sample).
    // Fatal too: the sampler would otherwise warn on every 10s persist for
    // the process's whole lifetime.
    boom_stressmon::migrations::run(pool).await?;

    // Seed idempotency marker (boom-main's own table).
    ensure_config_meta_table(pool).await?;

    tracing::info!("BooMGateway persistence tables ensured (17 migrations)");
    Ok(())
}

/// DDL for `boom_config_meta` — the config-seed idempotency marker table,
/// owned by boom-main.
///
/// The DB is the runtime authority for business config (models, aliases,
/// plans, block rules). YAML runtime sections act as a one-time seed: on the
/// first boot against a fresh DB they are imported; a marker row in this
/// table records that the seed (or the adopt pass on a pre-existing DB) has
/// run, so later boots never re-import — deleting all models and restarting
/// must not resurrect them from YAML.
///
/// Idempotent — safe on every boot.
///
/// MySql arm：`key` 反引号（KEY 是保留字）；`JSONB` → `JSON`；
/// `TIMESTAMPTZ` → `DATETIME(6)`（DML 侧 `key` 标识符由 boom-db 翻译器
/// 统一反引号）。
pub async fn ensure_config_meta_table(pool: &DbPool) -> Result<(), DbError> {
    let sql = match pool.dialect() {
        Dialect::Pg => {
            r#"CREATE TABLE IF NOT EXISTS boom_config_meta (
        key        TEXT PRIMARY KEY,
        value      JSONB NOT NULL,
        updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
    )"#
        }
        Dialect::MySql => {
            r#"CREATE TABLE IF NOT EXISTS boom_config_meta (
        `key`      VARCHAR(255) PRIMARY KEY,
        value      JSON NOT NULL,
        updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
    )"#
        }
        Dialect::Sqlite => {
            r#"CREATE TABLE IF NOT EXISTS boom_config_meta (
        key        TEXT PRIMARY KEY,
        value      TEXT NOT NULL,
        updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
    )"#
        }
    };
    q(sql).execute(pool).await?;
    Ok(())
}

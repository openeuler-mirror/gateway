/// GaussDB-compatible upsert pattern.
///
/// GaussDB does not support `ON CONFLICT DO UPDATE`, so we emulate it with:
/// UPDATE → if no rows affected → INSERT → on unique-key conflict → UPDATE again.
///
/// **Autocommit only.** The INSERT-failure fallback relies on the failed
/// statement not poisoning anything else, which holds when executing on a
/// `Pool` (each statement is its own transaction). Inside an explicit
/// transaction a failed INSERT aborts the whole transaction in the
/// PG family (GaussDB included) and the blind UPDATE retry would itself
/// fail with "current transaction is aborted" — use
/// [`gaussdb_upsert_tx!`](crate::gaussdb_upsert_tx) there.
///
/// Usage:
/// ```ignore
/// gaussdb_upsert(pool,
///     || boom_db::q("UPDATE t SET v=$2 WHERE id=$1").bind(id).bind(&val),
///     || boom_db::q("INSERT INTO t (id,v) VALUES ($1,$2)").bind(id).bind(&val),
/// ).await?;
/// ```
#[macro_export]
macro_rules! gaussdb_upsert {
    ($pool:expr, $update_fn:expr, $insert_fn:expr) => {{
        let updated = ($update_fn)().execute($pool).await?;
        if updated.rows_affected() != 0 {
            Ok::<(), $crate::DbError>(())
        } else {
            $crate::gaussdb_upsert_insert_first!($pool, $insert_fn, $update_fn)
        }
    }};
}

/// Insert-first variant of [`gaussdb_upsert!`](crate::gaussdb_upsert).
///
/// For append-heavy tables where almost every write inserts a new key
/// (e.g. 10s time-bucket samples), trying INSERT first saves one SQL
/// round-trip on the common path while sharing the exact same error
/// semantics: only a unique-key violation falls back to UPDATE, and the
/// fallback UPDATE must affect at least one row or the original INSERT
/// error propagates.
///
/// **Autocommit only** (same constraint as [`gaussdb_upsert!`](crate::gaussdb_upsert)).
#[macro_export]
macro_rules! gaussdb_upsert_insert_first {
    ($pool:expr, $insert_fn:expr, $update_fn:expr) => {{
        match ($insert_fn)().execute($pool).await {
            Ok(_) => Ok::<(), $crate::DbError>(()),
            Err(err) if err.as_database_error().is_some_and(|e| e.is_unique_violation()) => {
                // A different unique constraint may have failed. The retry must
                // actually find the intended key before we report success.
                if ($update_fn)().execute($pool).await?.rows_affected() == 0 {
                    Err(err)
                } else {
                    Ok(())
                }
            }
            Err(err) => Err(err),
        }
    }};
}

/// Transaction-scoped variant of [`gaussdb_upsert!`](crate::gaussdb_upsert).
///
/// A failed INSERT aborts the surrounding transaction (PG-family
/// semantics), so the pool-level macro's blind UPDATE retry cannot recover
/// there. This variant wraps the INSERT in a SAVEPOINT: on a concurrent
/// first-insert race it rolls back to the savepoint — restoring the
/// transaction — and re-runs the UPDATE, which now sees the winner's
/// committed row. If the row is still absent after the retry the INSERT
/// failed for a reason other than the race and the original error
/// propagates.
///
/// Usage:
/// ```ignore
/// gaussdb_upsert_tx!(tx,
///     || boom_db::q("UPDATE t SET v=v+$2 WHERE id=$1").bind(id).bind(&delta),
///     || boom_db::q("INSERT INTO t (id,v) VALUES ($1,$2)").bind(id).bind(&delta),
/// )?;
/// ```
#[macro_export]
macro_rules! gaussdb_upsert_tx {
    ($tx:expr, $update_fn:expr, $insert_fn:expr) => {{
        let updated = ($update_fn)().execute(&mut $tx).await?;
        if updated.rows_affected() == 0 {
            $crate::q("SAVEPOINT boom_upsert")
                .execute(&mut $tx)
                .await?;
            let outcome: Result<(), $crate::DbError> = match ($insert_fn)().execute(&mut $tx).await {
                Ok(_) => $crate::q("RELEASE SAVEPOINT boom_upsert")
                    .execute(&mut $tx)
                    .await
                    .map(|_| ()),
                Err(insert_err) => {
                    // Concurrent insert race (unique violation) or a real
                    // failure — either way restore the transaction, then let
                    // the UPDATE decide: row present ⇒ race, delta semantics
                    // land correctly; row absent ⇒ surface the INSERT error.
                    $crate::q("ROLLBACK TO SAVEPOINT boom_upsert")
                        .execute(&mut $tx)
                        .await?;
                    let res = ($update_fn)().execute(&mut $tx).await?;
                    if res.rows_affected() == 0 {
                        Err(insert_err)
                    } else {
                        Ok(())
                    }
                }
            };
            outcome?;
        }
        Ok::<(), $crate::DbError>(())
    }};
}

/// Transaction-scoped probe execution primitive.
///
/// Runs `$body` (a `Result`-returning `.await` expression) inside a
/// SAVEPOINT. On `Ok` the savepoint is released and the value returned; on
/// `Err` the transaction is rolled back to the savepoint — restoring it
/// after a failed statement (the PG family, GaussDB included, aborts the
/// surrounding transaction on any statement error, so a swallowed failure
/// would poison every following statement with "current transaction is
/// aborted") — and the original error is returned for the caller to
/// swallow or escalate.
///
/// `SAVEPOINT` / `RELEASE SAVEPOINT` / `ROLLBACK TO SAVEPOINT` are plain
/// transaction-control statements: no dialect-translator tokens, valid on
/// PG / GaussDB (PG mode) / MySQL mode alike.
///
/// Constraints:
/// - `$tx` must be a `&mut` reference to the transaction — pass the `&mut
///   DbTransaction` parameter itself, or `&mut tx` for an owned binding.
/// - `$body` must be a **direct expression** containing its own `.await`
///   and borrowing the transaction itself — a closure capturing the
///   transaction will not compile (opposite of [`gaussdb_upsert_tx!`],
///   whose closures must NOT borrow it).
/// - Fixed savepoint name `boom_probe` coexists with `boom_upsert`, but a
///   live `boom_probe` scope must not be re-entered in the same transaction.
///
/// Usage:
/// ```ignore
/// if let Err(e) = boom_db::probe_savepoint_tx!(
///     tx, // `&mut DbTransaction` parameter; owned binding: `&mut tx`
///     boom_db::qs::<String>(PROBE_SQL).bind(limit).fetch_all(&mut *tx).await
/// ) {
///     // transaction restored and usable; swallow or escalate `e`
/// }
/// ```
#[macro_export]
macro_rules! probe_savepoint_tx {
    ($tx:expr, $body:expr) => {{
        match $crate::q("SAVEPOINT boom_probe")
            .execute(&mut *$tx)
            .await
        {
            Err(sp_err) => Err(sp_err),
            Ok(_) => {
                let outcome: Result<_, $crate::DbError> = $body;
                match outcome {
                    Ok(v) => match $crate::q("RELEASE SAVEPOINT boom_probe")
                        .execute(&mut *$tx)
                        .await
                    {
                        Err(release_err) => Err(release_err),
                        Ok(_) => Ok(v),
                    },
                    Err(e) => {
                        match $crate::q("ROLLBACK TO SAVEPOINT boom_probe")
                            .execute(&mut *$tx)
                            .await
                        {
                            // 连接级故障：savepoint 恢复本身失败，该事务已不可
                            // 用——报 rollback 错误（比原错误更致命），调用方
                            // 按自己的事务终结纪律收尾。
                            Err(rb_err) => Err(rb_err),
                            Ok(_) => {
                                let _ = $crate::q("RELEASE SAVEPOINT boom_probe")
                                    .execute(&mut *$tx)
                                    .await;
                                Err(e)
                            }
                        }
                    }
                }
            }
        }
    }};
}

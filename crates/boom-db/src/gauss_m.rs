//! GaussDB M via its MySQL-compatible listener. This listener accepts
//! COM_QUERY but rejects binary prepared statements on kernel 507.0.T1.
use crate::args::LazyArg;
use crate::dialect::{translate, Place};
use crate::Db;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions, MySqlSslMode};
use sqlx::{ConnectOptions, Error, Executor, MySql, MySqlPool, Row};
use std::fmt::Write;

pub(super) async fn connect(opts: MySqlPoolOptions, url: &str, timeout: u32) -> Result<Db, Error> {
    let options = url
        .parse::<MySqlConnectOptions>()?
        .ssl_mode(MySqlSslMode::VerifyIdentity)
        .disable_statement_logging()
        .pipes_as_concat(false)
        .no_engine_substitution(false)
        .timezone(None)
        .set_names(false);
    let pool = opts
        .after_connect(move |conn, _| {
            Box::pin(async move {
                let row = conn.fetch_one("SHOW sql_compatibility").await?;
                if row.try_get::<String, _>(0)? != "M" {
                    return Err(Error::Configuration(
                        "gaussdb-m requires an M database".into(),
                    ));
                }
                conn.execute("SET TIME ZONE 'UTC'").await?;
                conn.execute("SET lockwait_timeout = 5000").await?;
                conn.execute(format!("SET statement_timeout = {timeout}").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await?;
    Ok(Db::GaussM(pool))
}

pub(super) fn ddl(sql: &str) -> String {
    // Both deployments and audit records receive a client-generated UUID.
    sql.replace(" DEFAULT (UUID_TO_BIN(UUID()))", "")
        .replace(")) VIRTUAL", ")) STORED")
}

// M returns one OK per statement without SERVER_MORE_RESULTS_EXISTS.
// Never send a batch: otherwise an unread OK becomes the next query's result.
// Only static MySQL migrations use this subset (no stored routines).
pub(super) fn statements(sql: &str) -> Result<Vec<&str>, Error> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut chars = sql.char_indices().peekable();
    while let Some((pos, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                if chars.next_if(|(_, next)| *next == q).is_none() {
                    quote = None;
                }
            } else if c == '\\' {
                return Err(Error::Encode(
                    "ambiguous escape in GaussDB migration".into(),
                ));
            }
        } else {
            match c {
                '\'' | '"' | '`' => quote = Some(c),
                '-' if chars.next_if(|(_, next)| *next == '-').is_some() => {
                    chars
                        .by_ref()
                        .take_while(|(_, c)| *c != '\n')
                        .for_each(drop);
                }
                '/' if chars.next_if(|(_, next)| *next == '*').is_some() => loop {
                    match chars.next() {
                        Some((_, '*')) if chars.next_if(|(_, c)| *c == '/').is_some() => break,
                        None => return Err(Error::Encode("unterminated migration comment".into())),
                        _ => {}
                    }
                },
                ';' => {
                    let stmt = sql[start..pos].trim();
                    if !stmt.is_empty() {
                        result.push(stmt);
                    }
                    start = pos + 1;
                }
                _ => {}
            }
        }
    }
    if quote.is_some() {
        return Err(Error::Encode("unterminated migration literal".into()));
    }
    let tail = sql[start..].trim();
    if !tail.is_empty() {
        result.push(tail);
    }
    Ok(result)
}

fn bytes(out: &mut String, data: &[u8]) {
    out.push_str("X'");
    for b in data {
        write!(out, "{b:02x}").unwrap();
    }
    out.push('\'');
}

fn text(out: &mut String, value: &str) {
    out.push_str("CONVERT(");
    bytes(out, value.as_bytes());
    out.push_str(" USING utf8mb4)");
}

fn literal(out: &mut String, arg: &LazyArg) -> Result<(), Error> {
    match arg {
        LazyArg::Null => out.push_str("NULL"),
        LazyArg::Str(v) => text(out, v),
        LazyArg::StrVec(v) => text(
            out,
            &serde_json::to_string(&v.0).map_err(|e| Error::Encode(e.into()))?,
        ),
        LazyArg::Json(v) => text(out, &v.to_string()),
        LazyArg::Uuid(v) => bytes(out, v.as_bytes()),
        LazyArg::Bool(v) => out.push_str(if *v { "TRUE" } else { "FALSE" }),
        LazyArg::I16(v) => write!(out, "{v}").unwrap(),
        LazyArg::I32(v) => write!(out, "{v}").unwrap(),
        LazyArg::I64(v) => write!(out, "{v}").unwrap(),
        LazyArg::F32(v) if v.is_finite() => write!(out, "{v}").unwrap(),
        LazyArg::F64(v) if v.is_finite() => write!(out, "{v}").unwrap(),
        LazyArg::F32(_) | LazyArg::F64(_) => return Err(Error::Encode("non-finite float".into())),
        LazyArg::Naive(v) => write!(out, "'{}'", v.format("%F %T%.6f")).unwrap(),
        LazyArg::DateTimeUtc(v) => write!(out, "'{}'", v.format("%F %T%.6f")).unwrap(),
    }
    Ok(())
}

pub(super) fn render(sql: &str, args: &[LazyArg]) -> Result<String, Error> {
    if let ("SELECT pg_advisory_xact_lock($1)", [LazyArg::I64(key)]) = (sql.trim(), args) {
        return Ok(format!("SELECT pg_advisory_xact_lock({key})"));
    }
    // Preserve question marks in quoted strings and comments. Only the
    // translator's own '?' markers can consume a value.
    const ESC: char = '\u{1f}';
    if sql.contains(ESC) {
        return Err(Error::Encode("reserved SQL control character".into()));
    }
    let escaped;
    let template = if sql.contains('?') {
        escaped = sql.replace('?', "\u{1f}");
        escaped.as_str()
    } else {
        sql
    };
    let (sql, places) = translate(template, args)?;
    if sql.contains(';') && statements(&sql)?.len() != 1 {
        return Err(Error::Encode("use run_ddl for GaussDB batches".into()));
    }
    if places.is_empty() {
        let sql = if sql.contains(ESC) {
            sql.replace(ESC, "?")
        } else {
            sql
        };
        return Ok(if sql.trim_start().starts_with("ALTER TABLE") {
            ddl(&sql)
        } else {
            sql
        });
    }
    let mut chunks = sql.split('?');
    let mut out = String::from(chunks.next().unwrap());
    // translate() validates every index and expands lists against these same args.
    for place in places {
        match place {
            Place::One(i) => literal(&mut out, &args[i])?,
            Place::Flat(i, k) => match &args[i] {
                LazyArg::StrVec(list) => text(&mut out, &list.0[k]),
                _ => return Err(Error::Encode("expected array".into())),
            },
        }
        out.push_str(
            chunks
                .next()
                .ok_or_else(|| Error::Encode("missing placeholder".into()))?,
        );
    }
    if chunks.next().is_some() {
        return Err(Error::Encode("ambiguous placeholder".into()));
    }
    Ok(if out.contains(ESC) {
        out.replace(ESC, "?")
    } else {
        out
    })
}

// The M listener executes BEGIN but does not advertise SERVER_STATUS_IN_TRANS.
// Never put a connection with an open or uncertain transaction back in the pool.
#[derive(Debug)]
pub struct Transaction {
    pub(crate) conn: sqlx::pool::PoolConnection<MySql>,
    finished: bool,
}

impl Transaction {
    pub(super) async fn begin(pool: &MySqlPool) -> Result<Self, Error> {
        let mut tx = Self {
            conn: pool.acquire().await?,
            finished: false,
        };
        tx.conn.execute("BEGIN").await?;
        Ok(tx)
    }

    pub(super) async fn finish(mut self, command: &'static str) -> Result<(), Error> {
        self.conn.execute(command).await?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.finished {
            self.conn.close_on_drop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{q, qa, qs, run_ddl, StrVec};

    #[test]
    fn bind_positions_are_independent_of_literals_and_comments() {
        let value = "x';?\\中文";
        let args = [LazyArg::Str(value.into()), LazyArg::I64(42)];
        let sql = render("SELECT '?', $2, $1, $2 /* ? */", &args).unwrap();
        assert_eq!(
            sql,
            "SELECT '?', 42, CONVERT(X'78273b3f5ce4b8ade69687' USING utf8mb4), 42 /* ? */"
        );
        assert!(render("SELECT $3", &args).is_err());
        assert!(render("SELECT $1", &[LazyArg::F64(f64::NAN)]).is_err());
        assert!(render("SELECT 1; SELECT 2", &[]).is_err());
        assert_eq!(
            render("SELECT $1, $2", &[LazyArg::Null, LazyArg::Bool(false)]).unwrap(),
            "SELECT NULL, FALSE"
        );
    }

    #[test]
    fn list_expansion_and_ddl() {
        let args = [LazyArg::StrVec(StrVec(vec!["?".into(), "a".into()]))];
        let sql = render("WHERE token = ANY($1)", &args).unwrap();
        assert!(sql.contains("CONVERT(X'3f' USING utf8mb4)"));
        assert!(sql.contains("CONVERT(X'61' USING utf8mb4)"));
        assert_eq!(
            statements("SELECT 'x;''y'; /* ; */ SELECT 2;").unwrap(),
            ["SELECT 'x;''y'", "/* ; */ SELECT 2"]
        );
        assert!(statements("SELECT 'x;").is_err());
        assert_eq!(
            ddl("id BINARY(16) PRIMARY KEY DEFAULT (UUID_TO_BIN(UUID()))"),
            "id BINARY(16) PRIMARY KEY"
        );
        assert!(render(
            "ALTER TABLE t ADD flag INT GENERATED ALWAYS AS (IF(x, 1, NULL)) VIRTUAL",
            &[]
        )
        .unwrap()
        .ends_with(" STORED"));
    }

    #[tokio::test]
    #[ignore = "requires BOOM_TEST_GAUSS_M_URL pointing to an isolated M schema"]
    async fn real_m_listener() -> Result<(), Error> {
        let url = std::env::var("BOOM_TEST_GAUSS_M_URL").expect("test DSN");
        assert!(url.starts_with("gaussdb-m://"));
        let pool = connect(MySqlPoolOptions::new().max_connections(1), &url, 15000).await?;
        let name = format!("probe_{}", uuid::Uuid::new_v4().simple());
        let mut conn = pool.acquire().await?;
        run_ddl(&mut conn, &format!("CREATE TABLE {name} (id BINARY(16) PRIMARY KEY, v TEXT, j JSON, n INT); CREATE INDEX idx_{name} ON {name}(n);")).await?;
        assert_eq!(qs::<i32>("SELECT 17").fetch_one(&mut conn).await?, 17);
        drop(conn);
        let id = uuid::Uuid::new_v4();
        let value = "中文'\\;?$1";
        let json = serde_json::json!({"v":value});
        let insert = format!("INSERT INTO {name} VALUES ($1,$2,$3,$4)");
        let get = format!("SELECT id,v,j,n FROM {name} WHERE id=$1");
        let count = format!("SELECT COUNT(*) FROM {name}");
        for step in 0..3 {
            let mut tx = crate::begin_with_timeout(&pool).await?;
            q(&insert)
                .bind(id)
                .bind(value)
                .bind(&json)
                .bind(None::<i32>)
                .execute(&mut tx)
                .await?;
            assert_eq!(qs::<i64>(&count).fetch_one(&mut tx).await?, 1);
            match step {
                0 => tx.rollback().await?,
                1 => drop(tx),
                _ => tx.commit().await?,
            }
            assert_eq!(
                qs::<i64>(&count).fetch_one(&pool).await?,
                i64::from(step == 2)
            );
        }
        let row = qa::<(uuid::Uuid, String, serde_json::Value, Option<i32>)>(&get)
            .bind(id)
            .fetch_one(&pool)
            .await?;

        // Verify MySQL-protocol unique-violation classification (1062) and
        // !215 gaussdb_upsert! semantics against the real GaussDB M listener.
        let dup_err = q(&insert)
            .bind(id)
            .bind(value)
            .bind(&json)
            .bind(None::<i32>)
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(row, (id, value.to_owned(), json, None));
        let dup_db_err = dup_err
            .as_database_error()
            .expect("duplicate PK must return a database error");
        assert!(
            dup_db_err.is_unique_violation(),
            "GaussDB M duplicate PK must classify as unique violation (got code={:?}, msg={})",
            dup_db_err.code(),
            dup_db_err.message()
        );
        q(&format!("DROP TABLE {name}")).execute(&pool).await?;

        let upsert_table = format!("probe_upsert_{}", uuid::Uuid::new_v4().simple());
        let mut uconn = pool.acquire().await?;
        run_ddl(
            &mut uconn,
            &format!(
                "CREATE TABLE {upsert_table} (id INT PRIMARY KEY, k INT NOT NULL UNIQUE, v INT NOT NULL)"
            ),
        )
        .await?;
        drop(uconn);

        let upsert_update = format!("UPDATE {upsert_table} SET k=$2, v=$3 WHERE id=$1");
        let upsert_miss = format!("UPDATE {upsert_table} SET k=$2, v=$3 WHERE id=$1 AND 1=0");
        let upsert_insert = format!("INSERT INTO {upsert_table} (id, k, v) VALUES ($1,$2,$3)");

        // 1) Initial insert via gaussdb_upsert! (UPDATE 0 rows -> INSERT succeeds).
        crate::gaussdb_upsert!(
            &pool,
            || q(&upsert_update).bind(1_i32).bind(10_i32).bind(1_i32),
            || q(&upsert_insert).bind(1_i32).bind(10_i32).bind(1_i32)
        )?;

        // 2) Non-unique error (NULL into NOT NULL column) must propagate.
        let null_err = crate::gaussdb_upsert!(
            &pool,
            || q(&upsert_update).bind(2_i32).bind(20_i32).bind(None::<i32>),
            || q(&upsert_insert).bind(2_i32).bind(20_i32).bind(None::<i32>)
        )
        .unwrap_err();
        assert!(
            !null_err
                .as_database_error()
                .is_some_and(|e| e.is_unique_violation()),
            "NOT NULL violation must not be misclassified as unique violation"
        );

        // 3) Secondary UNIQUE conflict (k=10 belongs to id=1) must propagate
        //    because the fallback UPDATE for id=2 matches 0 rows.
        let sec_err = crate::gaussdb_upsert!(
            &pool,
            || q(&upsert_update).bind(2_i32).bind(10_i32).bind(2_i32),
            || q(&upsert_insert).bind(2_i32).bind(10_i32).bind(2_i32)
        )
        .unwrap_err();
        assert!(
            sec_err
                .as_database_error()
                .is_some_and(|e| e.is_unique_violation()),
            "secondary unique violation must classify as unique violation and propagate"
        );

        // 4) Simulated concurrent PK race: first UPDATE matches 0 rows, INSERT
        //    hits PK unique violation on id=1, fallback UPDATE updates id=1.
        let first_update = std::sync::atomic::AtomicBool::new(true);
        crate::gaussdb_upsert!(
            &pool,
            || {
                let sql = if first_update.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    upsert_miss.as_str()
                } else {
                    upsert_update.as_str()
                };
                q(sql).bind(1_i32).bind(10_i32).bind(99_i32)
            },
            || q(&upsert_insert).bind(1_i32).bind(10_i32).bind(99_i32)
        )?;
        assert_eq!(
            qs::<i32>(&format!("SELECT v FROM {upsert_table} WHERE id = 1"))
                .fetch_one(&pool)
                .await?,
            99
        );
        q(&format!("DROP TABLE {upsert_table}")).execute(&pool).await?;
        pool.close().await;
        Ok(())
    }
}

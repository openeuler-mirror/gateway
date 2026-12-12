//! MySql 方言层：URL scheme 识别 + SQL 翻译器（MySql arm 独享）。
//!
//! 硬不变量（Phase 2 计划）：
//! - PG arm 永不进入本模块——SQL 文本与绑定字节直通。
//! - 翻译失败 = 硬错误（fail-fast），绝不静默输出语义漂移的 SQL；
//!   规则表外形状（未知 `::` 类型、非 EPOCH 的 EXTRACT 字段、
//!   `->` 非文本形式、RETURNING、`::regclass`……）在此直接报错，
//!   后续规则批次落地时把对应守卫转成翻译。
//!
//! 翻译器按字节扫描（段复制，非 ASCII 内容经 slice 直通），识别：
//! 字符串字面量（'' 转义兼容；含反斜杠 → 硬失败，两方言转义语义
//! 分叉）、行/块注释、双引号标识符（→ 反引号）、`$N` 占位符
//! （→ `?`，按文本出现序重排/复制）、`= ANY($n)` → `IN (?,…)`、
//! `LIKE ANY($n)` → `(op LIKE ? OR …)`、`::` 类型收敛形状（删）、
//! `ILIKE` → `LOWER(x) LIKE LOWER(?)`、
//! `EXTRACT(EPOCH FROM x)` → `UNIX_TIMESTAMP(x)`（含
//! `(a - b)` 差值形状 → `TIMESTAMPDIFF(SECOND, b, a)`）、
//! `INTERVAL 'n unit'` → `INTERVAL n UNIT`（含
//! `($N::bigint * INTERVAL '1 unit')` → `INTERVAL ? UNIT`）、
//! `gen_random_uuid()` → `UUID()`、`col->>'k'` →
//! `JSON_UNQUOTE(JSON_EXTRACT(col,'$.k'))`。
//!
//! 占位符语义：PG `$N` 允许乱序/重复引用，MySQL `?` 按文本序位置
//! 绑定——[`Place`] 序列即重排指令，渲染时对擦除值做对应置换/复制。

use crate::args::LazyArg;
use sqlx::mysql::MySqlArguments;

/// 目标方言。bootstrap 期由 URL scheme 决定，不热切。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Pg,
    MySql,
}

impl Dialect {
    /// `boom_db_meta.dialect` 标记值。
    pub fn as_str(self) -> &'static str {
        match self {
            Dialect::Pg => "pg",
            Dialect::MySql => "mysql",
        }
    }
}

/// 从 database_url 识别方言（bootstrap 配置的唯一载体，零新配置字段）。
///
/// `mysql://` / `mariadb://` → MySql；`postgres://` / `postgresql://` /
/// 不带 scheme → Pg（现状行为）；其余 scheme → Err（不静默当 PG——
/// 连不上时错误信息指向配置，而不是协议报错）。
pub fn dialect_of_url(url: &str) -> Result<Dialect, String> {
    let trimmed = url.trim();
    let Some((scheme, _)) = trimmed.split_once("://") else {
        return Ok(Dialect::Pg);
    };
    let scheme = scheme.to_ascii_lowercase();
    match scheme.as_str() {
        "mysql" | "mariadb" | "gaussdb-m" => Ok(Dialect::MySql),
        "postgres" | "postgresql" => Ok(Dialect::Pg),
        other => Err(format!(
            "unsupported database_url scheme '{other}://' — expected postgres://, mysql:// or gaussdb-m://"
        )),
    }
}

/// 单个 `?` 的重排指令：绑定 `erased[idx]` 整值或其列表第 k 个元素。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// 整值绑定（StrVec → 单占位符 JSON 文本，对应 TEXT[] 列写）。
    One(usize),
    /// ANY 展开第 k 个元素。
    Flat(usize, usize),
}

fn fail(msg: impl std::fmt::Display) -> sqlx::Error {
    sqlx::Error::Encode(format!("mysql dialect translation: {msg}").into())
}

fn is_word_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_word_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while matches!(bytes.get(i), Some(c) if c.is_ascii_whitespace()) {
        i += 1;
    }
    i
}

/// 把 PG SQL 翻译成 MySQL SQL + 占位符重排指令。
///
/// `erased` 必须与原绑定位序一致（[`crate::args::BiArgCapture`] 的
/// 捕获序）——ANY 展开需要读列表长度。
pub(crate) fn translate(
    sql: &str,
    erased: &[LazyArg],
) -> Result<(String, Vec<Place>), sqlx::Error> {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 16);
    let mut places = Vec::new();
    let mut i = 0usize;
    let mut seg = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' => {
                out.push_str(&sql[seg..i]);
                let mut j = i + 1;
                loop {
                    match bytes.get(j) {
                        None => return Err(fail("unterminated string literal")),
                        Some(b'\\') => {
                            return Err(fail(
                                "string literal contains a backslash — PG/MySQL escape \
                                 semantics diverge, refusing to translate",
                            ))
                        }
                        Some(b'\'') if bytes.get(j + 1) == Some(&b'\'') => j += 2,
                        Some(b'\'') => break,
                        Some(_) => j += 1,
                    }
                }
                out.push_str(&sql[i..=j]);
                i = j + 1;
                seg = i;
            }
            b'"' => {
                out.push_str(&sql[seg..i]);
                let mut j = i + 1;
                let mut content: Vec<u8> = Vec::new();
                loop {
                    match bytes.get(j) {
                        None => return Err(fail("unterminated quoted identifier")),
                        Some(b'"') if bytes.get(j + 1) == Some(&b'"') => {
                            content.push(b'"');
                            j += 2;
                        }
                        Some(b'"') => break,
                        Some(&c) => {
                            content.push(c);
                            j += 1;
                        }
                    }
                }
                let content = String::from_utf8(content)
                    .map_err(|_| fail("quoted identifier is not valid UTF-8"))?;
                // 一律反引号：免于 MySQL 保留字碰撞（bare 名无法穷举判定）。
                out.push('`');
                for c in content.chars() {
                    if c == '`' {
                        out.push('`');
                    }
                    out.push(c);
                }
                out.push('`');
                i = j + 1;
                seg = i;
            }
            b'`' => {
                // MySql arm 专属变体串可能自带反引号标识符（如 `` `key` ``
                // 列名，KEY 是 MySQL 保留字）：原子直通，内容不参与任何
                // 规则——否则 word 规则会把已反引号的 key 再包一层。
                let mut j = i + 1;
                loop {
                    match bytes.get(j) {
                        None => return Err(fail("unterminated backtick-quoted identifier")),
                        Some(b'`') if bytes.get(j + 1) == Some(&b'`') => j += 2,
                        Some(b'`') => break,
                        Some(_) => j += 1,
                    }
                }
                i = j + 1;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                out.push_str(&sql[seg..i]);
                let mut j = i + 2;
                while j < bytes.len() && bytes[j] != b'\n' {
                    j += 1;
                }
                out.push_str(&sql[i..j]);
                i = j;
                seg = i;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out.push_str(&sql[seg..i]);
                let mut j = i + 2;
                let mut depth = 1usize;
                while j < bytes.len() {
                    if bytes[j] == b'*' && bytes.get(j + 1) == Some(&b'/') {
                        depth -= 1;
                        j += 2;
                        if depth == 0 {
                            break;
                        }
                    } else if bytes[j] == b'/' && bytes.get(j + 1) == Some(&b'*') {
                        depth += 1;
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                if depth > 0 {
                    return Err(fail("unterminated block comment"));
                }
                out.push_str(&sql[i..j]);
                i = j;
                seg = i;
            }
            b'$' if matches!(bytes.get(i + 1), Some(c) if c.is_ascii_digit()) => {
                out.push_str(&sql[seg..i]);
                let mut j = i + 1;
                while matches!(bytes.get(j), Some(c) if c.is_ascii_digit()) {
                    j += 1;
                }
                let n: usize = sql[i + 1..j]
                    .parse()
                    .map_err(|_| fail("malformed placeholder"))?;
                if n == 0 || n > erased.len() {
                    return Err(fail(format!(
                        "placeholder ${n} out of range ({} bound values)",
                        erased.len()
                    )));
                }
                out.push('?');
                places.push(Place::One(n - 1));
                i = j;
                seg = i;
            }
            b'$' if matches!(bytes.get(i + 1), Some(c) if c.is_ascii_alphabetic() || *c == b'$') => {
                return Err(fail(
                    "dollar-quoted string ($$ / $tag$) is not supported on the MySQL path",
                ))
            }
            b':' if bytes.get(i + 1) == Some(&b':') => {
                // 白名单类型 cast 直接删除：这些位置的 MySQL 隐式强转与
                // PG 语义一致（数值/字符串上下文由列类型与绑定类型决定）。
                out.push_str(&sql[seg..i]);
                i = parse_cast_type(bytes, i + 2)?;
                seg = i;
            }
            b'-' if bytes.get(i + 1) == Some(&b'>') => {
                out.push_str(&sql[seg..i]);
                i = json_arrow_handler(&mut out, bytes, sql, i)?;
                seg = i;
            }
            b'#' if bytes.get(i + 1) == Some(&b'>') => {
                return Err(fail("JSON path operator '#>' is not supported"))
            }
            b'~' => return Err(fail("regex operator '~' is not supported")),
            b'!' if bytes.get(i + 1) == Some(&b'~') => {
                return Err(fail("regex operator '!~' is not supported"))
            }
            b'@' if bytes.get(i + 1) == Some(&b'>') => {
                return Err(fail("array operator '@>' is not supported"))
            }
            b'<' if bytes.get(i + 1) == Some(&b'@') => {
                return Err(fail("array operator '<@' is not supported"))
            }
            b'&' if bytes.get(i + 1) == Some(&b'&') => {
                return Err(fail("array overlap operator '&&' is not supported"))
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                return Err(fail("concat operator '||' is not supported"))
            }
            b'?' => return Err(fail("bare '?' is not valid in translated SQL")),
            c if is_word_start(c) => {
                out.push_str(&sql[seg..i]);
                let mut j = i + 1;
                while matches!(bytes.get(j), Some(c) if is_word_cont(*c)) {
                    j += 1;
                }
                let word = &sql[i..j];
                let upper = word.to_ascii_uppercase();
                match upper.as_str() {
                    "ANY" => {
                        let after = any_handler(&mut out, &mut places, bytes, j, erased)?;
                        i = after;
                        seg = i;
                    }
                    "E" if bytes.get(j) == Some(&b'\'') => {
                        return Err(fail(
                            "escape string E'...' has divergent backslash semantics",
                        ))
                    }
                    "ILIKE" => {
                        let after = ilike_handler(&mut out, &mut places, bytes, j, erased)?;
                        i = after;
                        seg = i;
                    }
                    "EXTRACT" => {
                        let after = extract_handler(&mut out, &mut places, sql, j, erased)?;
                        i = after;
                        seg = i;
                    }
                    "INTERVAL" => {
                        let after = interval_handler(&mut out, bytes, sql, j)?;
                        i = after;
                        seg = i;
                    }
                    "RETURNING" => {
                        return Err(fail(
                            "RETURNING requires a dialect-specific code path (site dual-track)",
                        ))
                    }
                    "NULLS" => return Err(fail("NULLS FIRST/LAST is not supported by MySQL")),
                    "SIMILAR" => return Err(fail("SIMILAR TO is not supported")),
                    "CURRENT_SCHEMA" => {
                        return Err(fail(
                            "current_schema() has no MySQL equivalent — use the per-dialect \
                             variant",
                        ))
                    }
                    "GEN_RANDOM_UUID" => {
                        let mut p = skip_ws(bytes, j);
                        if bytes.get(p) != Some(&b'(') || bytes.get(p + 1) != Some(&b')') {
                            return Err(fail("gen_random_uuid must be called as gen_random_uuid()"));
                        }
                        p += 2;
                        out.push_str("UUID()");
                        i = p;
                        seg = i;
                    }
                    "KEY" => {
                        // `key` 列（boom_config / boom_config_meta）撞 MySQL
                        // 保留字 KEY (R)——裸标识符一律反引号。例外：
                        // `PRIMARY/FOREIGN/UNIQUE KEY` 中的 KEY 是关键字
                        // （MySql arm 的 DDL 串经 q() 门面同样过翻译器），
                        // 按前导词豁免。字符串字面量/反引号段已当原子
                        // 单元跳过；`key_hash` 等是独立 word 不受影响。
                        let last_word = out
                            .trim_end()
                            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .next()
                            .unwrap_or("");
                        if matches!(
                            last_word.to_ascii_uppercase().as_str(),
                            "PRIMARY" | "FOREIGN" | "UNIQUE"
                        ) {
                            out.push_str(word);
                        } else {
                            out.push_str("`key`");
                        }
                        i = j;
                        seg = i;
                    }
                    w if w.starts_with("PG_") => {
                        return Err(fail("PG catalog/function reference is not supported"))
                    }
                    _ => {
                        out.push_str(word);
                        i = j;
                        seg = i;
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    out.push_str(&sql[seg..]);
    Ok((out, places))
}

/// `ANY($n)` 处理：期望 `ANY ( $N )` 形状，按前导操作符分派
/// `= ANY` → `IN (…)` / `LIKE ANY` → `(op LIKE ? OR …)`。
/// 返回消费后的源位置（`)` 之后）。
fn any_handler(
    out: &mut String,
    places: &mut Vec<Place>,
    bytes: &[u8],
    j: usize,
    erased: &[LazyArg],
) -> Result<usize, sqlx::Error> {
    let mut p = skip_ws(bytes, j);
    if bytes.get(p) != Some(&b'(') {
        return Err(fail("ANY must be followed by ($n)"));
    }
    p += 1;
    p = skip_ws(bytes, p);
    if bytes.get(p) != Some(&b'$') {
        return Err(fail("ANY(...) with a non-placeholder argument is not translated"));
    }
    p += 1;
    let digits_start = p;
    while matches!(bytes.get(p), Some(c) if c.is_ascii_digit()) {
        p += 1;
    }
    let n: usize = std::str::from_utf8(&bytes[digits_start..p])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| fail("malformed placeholder in ANY"))?;
    if n == 0 || n > erased.len() {
        return Err(fail(format!(
            "placeholder ${n} in ANY out of range ({} bound values)",
            erased.len()
        )));
    }
    p = skip_ws(bytes, p);
    if bytes.get(p) != Some(&b')') {
        return Err(fail("ANY(...) with extra content is not translated"));
    }
    p += 1;

    let list_len: Option<usize> = match &erased[n - 1] {
        LazyArg::StrVec(v) => Some(v.len()),
        LazyArg::Null => None,
        other => {
            return Err(fail(format!(
                "ANY(${}) requires a string-list bind, got {other:?}",
                n
            )))
        }
    };

    let trimmed = out.trim_end();
    if trimmed.ends_with('=') && !trimmed[..trimmed.len() - 1].trim_end().ends_with(['>', '<', '!', '='])
    {
        // `x = ANY($n)` → `x IN (?, …)`；空/NULL 列表 → `IN (NULL)`
        // （两侧语义都是"无行匹配"）。
        let keep = trimmed.len() - 1;
        let keep = trimmed[..keep].trim_end().len();
        out.truncate(keep);
        match list_len {
            None | Some(0) => out.push_str(" IN (NULL)"),
            Some(len) => {
                out.push_str(" IN (");
                for k in 0..len {
                    if k > 0 {
                        out.push_str(", ");
                    }
                    out.push('?');
                    places.push(Place::Flat(n - 1, k));
                }
                out.push(')');
            }
        }
        return Ok(p);
    }

    // `x LIKE ANY($n)` → `(x LIKE ? OR x LIKE ?)`
    let up = trimmed.to_ascii_uppercase();
    let like_start = match up.rfind(" LIKE") {
        Some(pos) => pos + 1, // 指向 LIKE 词首（跳过空格）
        None => {
            return Err(fail(
                "unsupported ANY context — only '= ANY($n)' and 'LIKE ANY($n)' are translated",
            ))
        }
    };
    let before = &trimmed[..like_start];
    let before_trim = before.trim_end();
    let before_up = before_trim.to_ascii_uppercase();
    if before_up.ends_with(" NOT") || before_up == "NOT" {
        return Err(fail("NOT LIKE ANY is not translated"));
    }
    // 操作数 = LIKE 前的标识符尾巴（列引用形状）。owned 拷贝：随后
    // truncate 需要 &mut out。
    let operand_start = before_trim
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$' | '`'))
        .map(|(idx, _)| idx)
        .last()
        .unwrap_or(before_trim.len());
    if operand_start == before_trim.len() {
        return Err(fail("cannot determine the LIKE ANY operand"));
    }
    let operand = before_trim[operand_start..].to_string();
    out.truncate(operand_start);
    out.push('(');
    match list_len {
        None | Some(0) => out.push_str("FALSE"),
        Some(len) => {
            for k in 0..len {
                if k > 0 {
                    out.push_str(" OR ");
                }
                out.push_str(&operand);
                out.push_str(" LIKE ?");
                places.push(Place::Flat(n - 1, k));
            }
        }
    }
    out.push(')');
    Ok(p)
}

/// `::` cast 白名单：删除后 MySQL 隐式强转与 PG 语义一致的类型集。
/// 未列出的类型 → 硬失败（宁停不错）。
const CAST_TYPES: &[&str] = &[
    "bigint", "int", "int2", "int4", "int8", "integer", "smallint", "float",
    "float4", "float8", "real", "double", "text", "varchar", "char", "bool",
    "boolean", "json", "jsonb", "numeric", "decimal", "uuid", "date", "time",
    "timestamp", "timestamptz", "bytea",
];

/// 解析 `::` 之后的类型名（含可选 `(…)` 参数与 `double precision` 二词形），
/// 返回消费后的位置。白名单外的类型硬失败。
fn parse_cast_type(bytes: &[u8], mut p: usize) -> Result<usize, sqlx::Error> {
    if !matches!(bytes.get(p), Some(c) if is_word_start(*c)) {
        return Err(fail("malformed cast: expected a type name after '::'"));
    }
    let start = p;
    while matches!(bytes.get(p), Some(c) if is_word_cont(*c)) {
        p += 1;
    }
    let ty = sql_word_lower(bytes, start, p);
    if !CAST_TYPES.contains(&ty.as_str()) {
        return Err(fail(format!(
            "cast ::{ty} is not translatable (MySQL path)"
        )));
    }
    if ty == "double" {
        let q = skip_ws(bytes, p);
        if !bytes[q..].starts_with(b"precision") {
            return Err(fail("cast ::double must be followed by 'precision'"));
        }
        p = q + "precision".len();
    }
    let q = skip_ws(bytes, p);
    if bytes.get(q) == Some(&b'(') {
        let mut depth = 0usize;
        let mut k = q;
        loop {
            match bytes.get(k) {
                None => return Err(fail("unterminated cast argument list")),
                Some(b'(') => {
                    depth += 1;
                    k += 1;
                }
                Some(b')') => {
                    depth -= 1;
                    k += 1;
                    if depth == 0 {
                        break;
                    }
                }
                Some(c) if c.is_ascii_digit() || c.is_ascii_whitespace() || *c == b',' => k += 1,
                Some(_) => return Err(fail("unexpected character in cast argument list")),
            }
        }
        p = k;
    }
    Ok(p)
}

fn sql_word_lower(bytes: &[u8], start: usize, end: usize) -> String {
    String::from_utf8_lossy(&bytes[start..end]).to_ascii_lowercase()
}

/// 从 out 尾部摘取操作数（列引用：标识符/点分/反引号段），返回 owned
/// 副本并把 out 截到操作数之前。摘不到（尾部非标识符）返回 None。
fn take_operand_tail(out: &mut String) -> Option<String> {
    let trimmed = out.trim_end();
    let operand_start = trimmed
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$' | '`'))
        .map(|(idx, _)| idx)
        .last()
        .unwrap_or(trimmed.len());
    if operand_start == trimmed.len() {
        return None;
    }
    let operand = trimmed[operand_start..].to_string();
    out.truncate(operand_start);
    Some(operand)
}

/// `x ILIKE $n` → `LOWER(x) LIKE LOWER(?)`。右侧必须是单占位符
/// （生产形状全一致）；不依赖 collation 的双侧显式小写归一。
fn ilike_handler(
    out: &mut String,
    places: &mut Vec<Place>,
    bytes: &[u8],
    j: usize,
    erased: &[LazyArg],
) -> Result<usize, sqlx::Error> {
    let mut lhs = take_operand_tail(out)
        .ok_or_else(|| fail("cannot determine the ILIKE left operand"))?;
    // `x NOT ILIKE $n`：NOT 不是操作数——剥离后作为比较的前缀保留
    // （MySQL 的 NOT 优先级低于比较，两侧语义一致）。
    let mut not_prefix = None;
    if lhs.eq_ignore_ascii_case("NOT") {
        not_prefix = Some(lhs);
        lhs = take_operand_tail(out)
            .ok_or_else(|| fail("cannot determine the ILIKE left operand"))?;
    }
    let mut p = skip_ws(bytes, j);
    if bytes.get(p) != Some(&b'$') {
        return Err(fail("ILIKE right operand must be a $n placeholder"));
    }
    p += 1;
    let digits_start = p;
    while matches!(bytes.get(p), Some(c) if c.is_ascii_digit()) {
        p += 1;
    }
    let n: usize = std::str::from_utf8(&bytes[digits_start..p])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| fail("malformed placeholder after ILIKE"))?;
    if n == 0 || n > erased.len() {
        return Err(fail(format!(
            "placeholder ${n} after ILIKE out of range ({} bound values)",
            erased.len()
        )));
    }
    if let Some(not) = not_prefix.as_deref() {
        out.push_str(not);
        out.push(' ');
    }
    out.push_str("LOWER(");
    out.push_str(&lhs);
    out.push_str(") LIKE LOWER(?)");
    places.push(Place::One(n - 1));
    Ok(p)
}

/// `EXTRACT(EPOCH FROM x)` → `UNIX_TIMESTAMP(x)`；
/// `EXTRACT(EPOCH FROM (a - b))` → `TIMESTAMPDIFF(SECOND, b, a)`
/// （时间差形状：PG epoch(a-b) 与 TIMESTAMPDIFF 同号语义）。
/// 其余 EXTRACT 字段 → 硬失败。参数体经递归翻译（内含 cast/$N 均处理）。
fn extract_handler(
    out: &mut String,
    places: &mut Vec<Place>,
    sql: &str,
    j: usize,
    erased: &[LazyArg],
) -> Result<usize, sqlx::Error> {
    let bytes = sql.as_bytes();
    let mut p = skip_ws(bytes, j);
    if bytes.get(p) != Some(&b'(') {
        return Err(fail("EXTRACT must be followed by (…)"));
    }
    p = skip_ws(bytes, p + 1);
    let field_start = p;
    while matches!(bytes.get(p), Some(c) if is_word_cont(*c)) {
        p += 1;
    }
    let field = sql_word_lower(bytes, field_start, p);
    if field != "epoch" {
        return Err(fail(format!(
            "EXTRACT({field} …) is not translated — only EPOCH"
        )));
    }
    p = skip_ws(bytes, p);
    let from_start = p;
    while matches!(bytes.get(p), Some(c) if is_word_cont(*c)) {
        p += 1;
    }
    if !sql[from_start..p].eq_ignore_ascii_case("FROM") {
        return Err(fail("EXTRACT(EPOCH must be followed by FROM"));
    }
    p = skip_ws(bytes, p);
    let arg_start = p;
    // balanced 扫描（跳过字符串字面量）到与开头 `(` 配对的 `)`。
    let mut depth = 1usize;
    let mut k = arg_start;
    loop {
        match bytes.get(k) {
            None => return Err(fail("unterminated EXTRACT(…)")),
            Some(b'\'') => {
                k += 1;
                loop {
                    match bytes.get(k) {
                        None => return Err(fail("unterminated string literal in EXTRACT")),
                        Some(b'\'') if bytes.get(k + 1) == Some(&b'\'') => k += 2,
                        Some(b'\'') => {
                            k += 1;
                            break;
                        }
                        Some(_) => k += 1,
                    }
                }
            }
            Some(b'(') => {
                depth += 1;
                k += 1;
            }
            Some(b')') => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                k += 1;
            }
            Some(_) => k += 1,
        }
    }
    let arg_src = &sql[arg_start..k];
    if let Some((l, r)) = split_top_level_minus(arg_src) {
        let (lsql, lplaces) = translate(l, erased)?;
        let (rsql, rplaces) = translate(r, erased)?;
        out.push_str("TIMESTAMPDIFF(SECOND, ");
        out.push_str(&rsql);
        out.push_str(", ");
        out.push_str(&lsql);
        out.push(')');
        places.extend(rplaces);
        places.extend(lplaces);
    } else {
        let (asql, aplaces) = translate(arg_src, erased)?;
        out.push_str("UNIX_TIMESTAMP(");
        out.push_str(&asql);
        out.push(')');
        places.extend(aplaces);
    }
    Ok(k + 1)
}

/// `(a - b)` 顶层减法拆分（剥外层括号、字面量安全）。仅识别空格围绕的
/// ` - `，避免误吞标识符内连字符/负数符号。非该形状返回 None。
fn split_top_level_minus(s: &str) -> Option<(&str, &str)> {
    let t = s.trim();
    if !t.starts_with('(') || !t.ends_with(')') {
        return None;
    }
    let inner = t[1..t.len() - 1].trim();
    let b = inner.as_bytes();
    let mut depth = 0i32;
    let mut k = 0usize;
    while k < b.len() {
        match b[k] {
            b'\'' => {
                k += 1;
                while k < b.len() {
                    if b[k] == b'\'' {
                        if b.get(k + 1) == Some(&b'\'') {
                            k += 2;
                            continue;
                        }
                        break;
                    }
                    k += 1;
                }
                k += 1;
            }
            b'(' => {
                depth += 1;
                k += 1;
            }
            b')' => {
                depth -= 1;
                k += 1;
            }
            b'-' if depth == 0
                && b.get(k.wrapping_sub(1)) == Some(&b' ')
                && b.get(k + 1) == Some(&b' ') =>
            {
                let l = inner[..k - 1].trim();
                let r = inner[k + 2..].trim();
                if l.is_empty() || r.is_empty() {
                    return None;
                }
                return Some((l, r));
            }
            _ => k += 1,
        }
    }
    None
}

fn interval_unit_singular(unit: &str) -> Option<&'static str> {
    let u = unit.to_ascii_lowercase();
    match u.as_str() {
        "sec" | "secs" | "second" | "seconds" => Some("SECOND"),
        "min" | "mins" | "minute" | "minutes" => Some("MINUTE"),
        "hour" | "hours" => Some("HOUR"),
        "day" | "days" => Some("DAY"),
        "week" | "weeks" => Some("WEEK"),
        "month" | "months" => Some("MONTH"),
        "year" | "years" => Some("YEAR"),
        _ => None,
    }
}

/// `INTERVAL 'n unit'` 两种翻译：
/// - 标准形：→ `INTERVAL n UNIT`（去引号、单数化）。
/// - 乘法复合形 `($N [::bigint] * INTERVAL '1 unit')`：→ `INTERVAL ? UNIT`
///   （数量即绑定值；要求字面量为 '1 unit'，否则数量不可表示 → 硬失败）。
fn interval_handler(
    out: &mut String,
    bytes: &[u8],
    sql: &str,
    j: usize,
) -> Result<usize, sqlx::Error> {
    let mut p = skip_ws(bytes, j);
    if bytes.get(p) != Some(&b'\'') {
        return Err(fail("INTERVAL must be followed by an 'n unit' literal"));
    }
    p += 1;
    let num_start = p;
    while matches!(bytes.get(p), Some(c) if c.is_ascii_digit()) {
        p += 1;
    }
    if num_start == p {
        return Err(fail("INTERVAL literal must start with an integer"));
    }
    let count = &sql[num_start..p];
    p = skip_ws(bytes, p);
    let unit_start = p;
    while matches!(bytes.get(p), Some(c) if c.is_ascii_alphabetic()) {
        p += 1;
    }
    if unit_start == p {
        return Err(fail("INTERVAL literal missing the unit"));
    }
    let unit = &sql[unit_start..p];
    p = skip_ws(bytes, p);
    if bytes.get(p) != Some(&b'\'') {
        return Err(fail("unterminated INTERVAL literal"));
    }
    p += 1;
    let unit_up =
        interval_unit_singular(unit).ok_or_else(|| fail(format!(
            "INTERVAL unit '{unit}' is not translatable"
        )))?;

    let trimmed = out.trim_end();
    if let Some(before_star) = trimmed.strip_suffix('*').map(str::trim_end) {
        let before_q = before_star
            .strip_suffix('?')
            .map(str::trim_end)
            .ok_or_else(|| fail("INTERVAL after '*' in an unhandled expression shape"))?;
        let keep = before_q
            .strip_suffix('(')
            .map(|s| s.len())
            .ok_or_else(|| {
                fail("multiplied INTERVAL must be inside a ($n * INTERVAL '…') group")
            })?;
        if count != "1" {
            return Err(fail(
                "multiplied INTERVAL requires the '1 <unit>' literal — the bind value \
                 already carries the count",
            ));
        }
        out.truncate(keep);
        let q = skip_ws(bytes, p);
        if bytes.get(q) != Some(&b')') {
            return Err(fail("expected ')' closing the ($n * INTERVAL '…') form"));
        }
        out.push_str("INTERVAL ? ");
        out.push_str(unit_up);
        return Ok(q + 1);
    }

    out.push_str("INTERVAL ");
    out.push_str(count);
    out.push(' ');
    out.push_str(unit_up);
    Ok(p)
}

/// `col->>'key'` → `JSON_UNQUOTE(JSON_EXTRACT(col, '$.key'))`。
/// 非文本形式 `->` / `#>` 不翻译（硬失败）。
fn json_arrow_handler(
    out: &mut String,
    bytes: &[u8],
    sql: &str,
    i: usize,
) -> Result<usize, sqlx::Error> {
    if bytes.get(i + 2) != Some(&b'>') {
        return Err(fail("JSON operator '->' (non-text) is not translated"));
    }
    let mut p = skip_ws(bytes, i + 3);
    if bytes.get(p) != Some(&b'\'') {
        return Err(fail("->> must be followed by a quoted key"));
    }
    p += 1;
    let key_start = p;
    while matches!(bytes.get(p), Some(c) if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        p += 1;
    }
    if p == key_start {
        return Err(fail("empty JSON key after ->>"));
    }
    let key = &sql[key_start..p];
    p = skip_ws(bytes, p);
    if bytes.get(p) != Some(&b'\'') {
        return Err(fail("unterminated JSON key after ->>"));
    }
    p += 1;
    let lhs = take_operand_tail(out)
        .ok_or_else(|| fail("cannot determine the ->> left operand"))?;
    out.push_str("JSON_UNQUOTE(JSON_EXTRACT(");
    out.push_str(&lhs);
    out.push_str(", '$.");
    out.push_str(key);
    out.push_str("'))");
    Ok(p)
}

/// 按 [`Place`] 序列渲染 MySql 参数（乱序/重复 `$N` 的置换/复制在此发生）。
pub(crate) fn render_mysql(
    erased: &[LazyArg],
    places: &[Place],
) -> Result<MySqlArguments, sqlx::Error> {
    use sqlx::Arguments;
    let mut args = MySqlArguments::default();
    for place in places {
        match place {
            Place::One(i) => {
                let v = erased
                    .get(*i)
                    .ok_or_else(|| fail("placeholder index out of range"))?;
                v.my_add(&mut args);
            }
            Place::Flat(i, k) => {
                let v = erased
                    .get(*i)
                    .ok_or_else(|| fail("ANY placeholder index out of range"))?;
                match v {
                    LazyArg::StrVec(list) => {
                        let s = list
                            .0
                            .get(*k)
                            .ok_or_else(|| fail("ANY expansion index out of range"))?;
                        let _ = args.add(s.as_str());
                    }
                    other => {
                        return Err(fail(format!(
                            "ANY expansion requires a string-list bind, got {other:?}"
                        )))
                    }
                }
            }
        }
    }
    Ok(args)
}

/// 翻译 + 渲染一步到位（门面 MySql arm 用）。
pub(crate) fn mysql_render(
    sql: &str,
    erased: &[LazyArg],
) -> Result<(String, MySqlArguments), sqlx::Error> {
    let (sql, places) = translate(sql, erased)?;
    let args = render_mysql(erased, &places)?;
    Ok((sql, args))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::StrVec;

    fn sv(items: &[&str]) -> LazyArg {
        LazyArg::StrVec(StrVec(items.iter().map(|s| s.to_string()).collect()))
    }

    #[test]
    fn url_scheme_detection() {
        assert_eq!(dialect_of_url("mysql://u:p@h/db"), Ok(Dialect::MySql));
        assert_eq!(dialect_of_url("MYSQL://u:p@h/db"), Ok(Dialect::MySql));
        assert_eq!(dialect_of_url("mariadb://h/db"), Ok(Dialect::MySql));
        assert_eq!(dialect_of_url("postgres://h/db"), Ok(Dialect::Pg));
        assert_eq!(dialect_of_url("postgresql://h/db"), Ok(Dialect::Pg));
        assert_eq!(dialect_of_url("host:5432/db"), Ok(Dialect::Pg));
        assert!(dialect_of_url("oracle://h/db").is_err());
    }

    #[test]
    fn placeholders_in_text_order() {
        let erased = vec![LazyArg::I64(1), LazyArg::I64(2)];
        let (sql, places) = translate("SELECT $1, $2", &erased).unwrap();
        assert_eq!(sql, "SELECT ?, ?");
        assert_eq!(places, vec![Place::One(0), Place::One(1)]);
    }

    #[test]
    fn reorder_and_duplicate_placeholders() {
        let erased = vec![LazyArg::Str("a".into()), LazyArg::Str("b".into())];
        let (sql, places) = translate(
            "WHERE b = $2 AND a = $1 OR c = $1",
            &erased,
        )
        .unwrap();
        assert_eq!(sql, "WHERE b = ? AND a = ? OR c = ?");
        assert_eq!(
            places,
            vec![Place::One(1), Place::One(0), Place::One(0)]
        );
        let args = render_mysql(&erased, &places).unwrap();
        use sqlx::Arguments;
        assert_eq!(args.len(), 3);
    }

    #[test]
    fn eq_any_expansion() {
        let erased = vec![sv(&["x", "y", "z"])];
        let (sql, places) = translate("WHERE token = ANY($1)", &erased).unwrap();
        assert_eq!(sql, "WHERE token IN (?, ?, ?)");
        assert_eq!(
            places,
            vec![Place::Flat(0, 0), Place::Flat(0, 1), Place::Flat(0, 2)]
        );
    }

    #[test]
    fn eq_any_empty_or_null_list_matches_nothing() {
        let empty = vec![sv(&[])];
        let (sql, places) = translate("WHERE token = ANY($1)", &empty).unwrap();
        assert_eq!(sql, "WHERE token IN (NULL)");
        assert!(places.is_empty());

        let null = vec![LazyArg::Null];
        let (sql, _) = translate("WHERE token = ANY($1)", &null).unwrap();
        assert_eq!(sql, "WHERE token IN (NULL)");
    }

    #[test]
    fn like_any_expansion() {
        let erased = vec![sv(&["a%", "b%"])];
        let (sql, places) = translate("WHERE model_name LIKE ANY($1)", &erased).unwrap();
        assert_eq!(sql, "WHERE (model_name LIKE ? OR model_name LIKE ?)");
        assert_eq!(places, vec![Place::Flat(0, 0), Place::Flat(0, 1)]);
    }

    #[test]
    fn like_any_empty_list_is_false() {
        let erased = vec![sv(&[])];
        let (sql, places) = translate("WHERE m LIKE ANY($1)", &erased).unwrap();
        assert_eq!(sql, "WHERE (FALSE)");
        assert!(places.is_empty());
    }

    #[test]
    fn any_requires_strvec() {
        let erased = vec![LazyArg::I64(7)];
        assert!(translate("WHERE x = ANY($1)", &erased).is_err());
    }

    #[test]
    fn any_with_subquery_fails() {
        let erased = vec![sv(&["x"])];
        assert!(translate("WHERE x = ANY(SELECT id FROM t)", &erased).is_err());
    }

    #[test]
    fn string_literal_untouched() {
        let erased = vec![];
        let (sql, places) =
            translate("SELECT 'a$1 ? = ANY($2) || b''c' FROM t", &erased).unwrap();
        assert_eq!(sql, "SELECT 'a$1 ? = ANY($2) || b''c' FROM t");
        assert!(places.is_empty());
    }

    #[test]
    fn literal_with_backslash_fails() {
        let erased = vec![];
        assert!(translate("SELECT 'a\\b'", &erased).is_err());
    }

    #[test]
    fn double_quoted_identifier_to_backtick() {
        let erased = vec![LazyArg::Str("k".into())];
        let (sql, _) = translate(
            "SELECT x FROM \"LiteLLM_VerificationToken\" WHERE k = $1",
            &erased,
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT x FROM `LiteLLM_VerificationToken` WHERE k = ?"
        );
    }

    #[test]
    fn reserved_word_key_backticked() {
        // boom_config / boom_config_meta 的 `key` 列撞 MySQL 保留字 KEY (R)。
        let erased = vec![
            LazyArg::Str("rate_limit_fallback".into()),
            LazyArg::Str("{}j".into()),
        ];
        let (sql, places) = translate(
            "SELECT value FROM boom_config WHERE key = $1",
            &[erased[0].clone()],
        )
        .unwrap();
        assert_eq!(sql, "SELECT value FROM boom_config WHERE `key` = ?");
        assert_eq!(places, vec![Place::One(0)]);

        let (sql, _) = translate(
            "INSERT INTO boom_config (key, value) VALUES ($1, $2)",
            &erased,
        )
        .unwrap();
        assert_eq!(sql, "INSERT INTO boom_config (`key`, value) VALUES (?, ?)");
    }

    #[test]
    fn reserved_word_key_scopes() {
        // 相邻 word（key_hash 等）不回引号；字符串字面量/JSON path 内的
        // key 原样保留。
        let erased = vec![LazyArg::Str("k".into())];
        let (sql, _) = translate(
            "SELECT key_hash FROM t WHERE data->>'key' = 'key' AND key_hash = $1",
            &erased,
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT key_hash FROM t WHERE JSON_UNQUOTE(JSON_EXTRACT(data, '$.key')) = 'key' \
             AND key_hash = ?"
        );
    }

    #[test]
    fn backticked_identifier_passthrough() {
        // MySql arm 变体串自带的反引号标识符必须原子直通——否则 word 规则
        // 会把 `key` 再包一层变成非法的 `` ` `key` ` ``。用两张真实表的
        // MySQL DDL 形状作黄金对。
        let ddl = "CREATE TABLE IF NOT EXISTS boom_config (\
                   `key` VARCHAR(255) PRIMARY KEY, value JSON NOT NULL)";
        let (sql, _) = translate(ddl, &[]).unwrap();
        assert_eq!(sql, ddl);

        let with_bare_key = "SELECT `key`, key_id FROM boom_config WHERE key_id = 1";
        let (sql, _) = translate(with_bare_key, &[]).unwrap();
        assert_eq!(sql, "SELECT `key`, key_id FROM boom_config WHERE key_id = 1");
    }

    #[test]
    fn key_keyword_after_primary_foreign_unique_exempt() {
        // DDL 串经 q() 门面同样过翻译器：PRIMARY/FOREIGN/UNIQUE KEY 是
        // 关键字，不得反引号。
        let ddl = "CREATE TABLE t (id VARCHAR(255), PRIMARY KEY (response_id, id), \
                   CONSTRAINT fk_x FOREIGN KEY (response_id) REFERENCES boom_response (id))";
        let (sql, _) = translate(ddl, &[]).unwrap();
        assert!(sql.contains("PRIMARY KEY (response_id, id)"));
        assert!(sql.contains("FOREIGN KEY (response_id)"));
        assert!(!sql.contains("`key`"));
    }

    #[test]
    fn comments_passthrough() {
        let erased = vec![];
        let (sql, _) = translate("SELECT 1 -- $1 || x\nFROM t /* $2 ::int */ WHERE 1=1", &erased).unwrap();
        assert_eq!(sql, "SELECT 1 -- $1 || x\nFROM t /* $2 ::int */ WHERE 1=1");
    }

    #[test]
    fn non_ascii_passthrough() {
        let erased = vec![LazyArg::Str("v".into())];
        let (sql, _) = translate("SELECT '中文模型' WHERE n = $1", &erased).unwrap();
        assert_eq!(sql, "SELECT '中文模型' WHERE n = ?");
    }

    #[test]
    fn known_pgisms_fail_fast() {
        let erased = vec![LazyArg::I64(1)];
        for sql in [
            "SELECT a ILIKE b",
            "INSERT INTO t (a) VALUES ($1) RETURNING id",
            "SELECT x ORDER BY y NULLS LAST",
            "SELECT pg_advisory_xact_lock(1)",
            "SELECT a || b",
            "SELECT a @> b",
            "SELECT a ~ b",
            "SELECT current_schema()",
            "SELECT E'x\\''",
            "SELECT $$x$$",
            "SELECT ?",
            "SELECT $3",
            // 规则表外形状：未知 cast 类型 / 非 EPOCH 字段 / 非文本 JSON 箭头
            "SELECT 't'::regclass",
            "SELECT EXTRACT(YEAR FROM x)",
            "SELECT j->'k'",
        ] {
            assert!(translate(sql, &erased).is_err(), "expected failure: {sql}");
        }
    }

    #[test]
    fn cast_deletion_whitelist() {
        let erased = vec![LazyArg::I64(1)];
        let (sql, _) = translate("SELECT (a + b)::bigint FROM t", &erased).unwrap();
        assert_eq!(sql, "SELECT (a + b) FROM t");

        let (sql, _) = translate("SELECT AVG(latency)::float8 FROM t", &erased).unwrap();
        assert_eq!(sql, "SELECT AVG(latency) FROM t");

        let erased5: Vec<LazyArg> = (0..5).map(|_| LazyArg::I64(0)).collect();
        let (sql, places) = translate("SELECT $5::text", &erased5).unwrap();
        assert_eq!(sql, "SELECT ?");
        assert_eq!(places, vec![Place::One(4)]);

        let (sql, _) = translate("SELECT v::double precision FROM t", &erased).unwrap();
        assert_eq!(sql, "SELECT v FROM t");

        let (sql, _) = translate("SELECT v::numeric(10, 2) FROM t", &erased).unwrap();
        assert_eq!(sql, "SELECT v FROM t");

        // 大小写不敏感
        let (sql, _) = translate("SELECT v::BIGINT FROM t", &erased).unwrap();
        assert_eq!(sql, "SELECT v FROM t");
    }

    #[test]
    fn gen_random_uuid_translation() {
        let erased = vec![];
        let (sql, places) = translate("SELECT gen_random_uuid()", &erased).unwrap();
        assert_eq!(sql, "SELECT UUID()");
        assert!(places.is_empty());

        // routing/migrations.rs 回填形状：gen_random_uuid()::text
        let (sql, _) = translate(
            "UPDATE t SET k = gen_random_uuid()::text WHERE k IS NULL",
            &erased,
        )
        .unwrap();
        assert_eq!(sql, "UPDATE t SET k = UUID() WHERE k IS NULL");

        // 带参误用 → 硬失败
        assert!(translate("SELECT gen_random_uuid(1)", &erased).is_err());
    }

    #[test]
    fn ilike_translation() {
        let erased = vec![LazyArg::Str("%gpt%".into())];
        let (sql, places) = translate("WHERE m.name ILIKE $1", &erased).unwrap();
        assert_eq!(sql, "WHERE LOWER(m.name) LIKE LOWER(?)");
        assert_eq!(places, vec![Place::One(0)]);

        // 前缀 NOT 保持比较级之下，两侧语义一致
        let (sql, _) = translate("WHERE n NOT ILIKE $1", &erased).unwrap();
        assert_eq!(sql, "WHERE NOT LOWER(n) LIKE LOWER(?)");
    }

    #[test]
    fn extract_epoch_translation() {
        let erased = vec![];
        let (sql, places) = translate(
            "SELECT EXTRACT(EPOCH FROM created_at) FROM t",
            &erased,
        )
        .unwrap();
        assert_eq!(sql, "SELECT UNIX_TIMESTAMP(created_at) FROM t");
        assert!(places.is_empty());

        let (sql, _) = translate("SELECT EXTRACT(EPOCH FROM NOW())", &erased).unwrap();
        assert_eq!(sql, "SELECT UNIX_TIMESTAMP(NOW())");

        // 小写 + 嵌套函数参数
        let (sql, _) = translate(
            "SELECT extract(epoch from MIN(created_at)) FROM t",
            &erased,
        )
        .unwrap();
        assert_eq!(sql, "SELECT UNIX_TIMESTAMP(MIN(created_at)) FROM t");
    }

    #[test]
    fn extract_epoch_difference() {
        let erased = vec![];
        let (sql, places) = translate(
            "SELECT EXTRACT(EPOCH FROM (NOW() - started_at)) FROM t",
            &erased,
        )
        .unwrap();
        // PG epoch(a - b) = a - b（同号）；TIMESTAMPDIFF(SECOND, b, a) 同号
        assert_eq!(sql, "SELECT TIMESTAMPDIFF(SECOND, started_at, NOW()) FROM t");
        assert!(places.is_empty());

        // 差值两侧带绑定值：places 序必须匹配输出文本序（右先左后）
        let erased = vec![LazyArg::I64(10), LazyArg::I64(20)];
        let (sql, places) =
            translate("SELECT EXTRACT(EPOCH FROM ($2 - $1))", &erased).unwrap();
        assert_eq!(sql, "SELECT TIMESTAMPDIFF(SECOND, ?, ?)");
        assert_eq!(places, vec![Place::One(0), Place::One(1)]);

        // 字面量安全：字符串内的 ' - ' 不拆
        let (sql, _) = translate(
            "SELECT EXTRACT(EPOCH FROM (a - 'x - y'))",
            &[],
        )
        .unwrap();
        assert_eq!(sql, "SELECT TIMESTAMPDIFF(SECOND, 'x - y', a)");

        // 顶层无空格减号不识别为差值形状 → 整体 UNIX_TIMESTAMP
        let (sql, _) = translate("SELECT EXTRACT(EPOCH FROM a-b)", &[]).unwrap();
        assert_eq!(sql, "SELECT UNIX_TIMESTAMP(a-b)");
    }

    #[test]
    fn interval_standalone_translation() {
        let erased = vec![];
        let (sql, _) = translate("SELECT NOW() + INTERVAL '5 minutes'", &erased).unwrap();
        assert_eq!(sql, "SELECT NOW() + INTERVAL 5 MINUTE");

        let (sql, _) = translate("SELECT NOW() - INTERVAL '1 second'", &erased).unwrap();
        assert_eq!(sql, "SELECT NOW() - INTERVAL 1 SECOND");

        let (sql, _) = translate("SELECT NOW() + INTERVAL '2 hours'", &erased).unwrap();
        assert_eq!(sql, "SELECT NOW() + INTERVAL 2 HOUR");

        let (sql, _) = translate("SELECT NOW() + INTERVAL '30 days'", &erased).unwrap();
        assert_eq!(sql, "SELECT NOW() + INTERVAL 30 DAY");

        let (sql, _) = translate("SELECT NOW() + INTERVAL '1 week'", &erased).unwrap();
        assert_eq!(sql, "SELECT NOW() + INTERVAL 1 WEEK");

        let (sql, _) = translate("SELECT NOW() + INTERVAL '3 months'", &erased).unwrap();
        assert_eq!(sql, "SELECT NOW() + INTERVAL 3 MONTH");

        let (sql, _) = translate("SELECT NOW() + INTERVAL '1 year'", &erased).unwrap();
        assert_eq!(sql, "SELECT NOW() + INTERVAL 1 YEAR");

        // 未知单位 → 硬失败
        assert!(translate("SELECT NOW() + INTERVAL '1 decade'", &erased).is_err());
    }

    #[test]
    fn interval_multiplied_composite() {
        // responses/lib.rs 生产形状：NOW() + ($10::bigint * INTERVAL '1 second')
        let erased: Vec<LazyArg> = (0..10).map(|_| LazyArg::I64(0)).collect();
        let (sql, places) = translate(
            "SELECT NOW() + ($10::bigint * INTERVAL '1 second')",
            &erased,
        )
        .unwrap();
        assert_eq!(sql, "SELECT NOW() + INTERVAL ? SECOND");
        assert_eq!(places, vec![Place::One(9)]);

        // registry.rs 生产形状（小写、减法、无 cast）
        let erased = vec![LazyArg::I64(60)];
        let (sql, places) = translate(
            "SELECT NOW() - ($1 * interval '1 second')",
            &erased,
        )
        .unwrap();
        assert_eq!(sql, "SELECT NOW() - INTERVAL ? SECOND");
        assert_eq!(places, vec![Place::One(0)]);

        // 非 '1 unit' 字面量 → 数量不可表示 → 硬失败
        assert!(translate(
            "SELECT NOW() + ($1::bigint * INTERVAL '5 second')",
            &erased
        )
        .is_err());
    }

    #[test]
    fn json_arrow_translation() {
        let erased = vec![LazyArg::Str("tpl".into())];
        // deployment_store 生产形状
        let (sql, places) = translate(
            "SELECT id FROM t WHERE model_info->>'cost_template' = $1",
            &erased,
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT id FROM t WHERE JSON_UNQUOTE(JSON_EXTRACT(model_info, '$.cost_template')) = ?"
        );
        assert_eq!(places, vec![Place::One(0)]);

        // key 允许下划线/连字符
        let (sql, _) = translate("SELECT j->>'model-tag'", &[]).unwrap();
        assert_eq!(sql, "SELECT JSON_UNQUOTE(JSON_EXTRACT(j, '$.model-tag'))");

        // 空 key → 硬失败
        assert!(translate("SELECT j->>''", &[]).is_err());
    }

    #[test]
    fn production_bucket_snapshot() {
        // admin_stats.rs 时间桶聚合的完整生产形状
        let erased = vec![LazyArg::I64(0), LazyArg::I64(60)];
        let (sql, places) = translate(
            "SELECT (FLOOR((EXTRACT(EPOCH FROM created_at) - $1) / $2) * $2 + $1)::bigint \
             AS bucket_epoch, COUNT(*) FROM t GROUP BY 1",
            &erased,
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT (FLOOR((UNIX_TIMESTAMP(created_at) - ?) / ?) * ? + ?) \
             AS bucket_epoch, COUNT(*) FROM t GROUP BY 1"
        );
        assert_eq!(
            places,
            vec![Place::One(0), Place::One(1), Place::One(1), Place::One(0)]
        );
    }

    #[test]
    fn production_anomaly_percentile_mysql_shape() {
        // admin_stats.rs anomaly 扫描 MySQL 变体的代表性快照（ROW_NUMBER
        // 锚点插值 + 重复 $1/$2 引用摊平）。整串必须零触发 fail-fast
        // 守卫——这是该变体可执行的证明。
        let anchor = |q: &str| {
            format!(
                "MAX(CASE WHEN rn - 1 <= {q} * (n - 1) THEN val END) \
                 + (MIN(CASE WHEN rn - 1 >= {q} * (n - 1) THEN val END) \
                    - MAX(CASE WHEN rn - 1 <= {q} * (n - 1) THEN val END)) \
                 * ({q} * (MAX(n) - 1) - FLOOR({q} * (MAX(n) - 1)))"
            )
        };
        let sql = format!(
            "WITH d AS (\
               SELECT duration_ms AS val, \
                      ROW_NUMBER() OVER (ORDER BY duration_ms) AS rn, \
                      COUNT(*) OVER () AS n \
               FROM boom_request_log \
               WHERE created_at >= $1 AND created_at < $2 AND duration_ms IS NOT NULL\
             ), e AS (\
               SELECT AVG(CASE WHEN status_code != 200 THEN 1.0 ELSE 0.0 END) AS err_rate_avg \
               FROM boom_request_log \
               WHERE created_at >= $1 AND created_at < $2\
             ) \
             SELECT pd.duration_p25, pd.duration_p75, e.err_rate_avg \
             FROM (SELECT {} AS duration_p25, {} AS duration_p75 FROM d) pd \
             CROSS JOIN e",
            anchor("0.25"),
            anchor("0.75"),
        );
        let erased = vec![LazyArg::Null, LazyArg::Null];
        let (out, places) = translate(&sql, &erased).unwrap();
        assert_eq!(out.matches('?').count(), 4);
        assert_eq!(
            places,
            vec![Place::One(0), Place::One(1), Place::One(0), Place::One(1)]
        );
        // 锚点算式逐字保留（无触发任何重写）
        assert!(out.contains(&anchor("0.25")));
        assert!(out.contains(&anchor("0.75")));
    }
}

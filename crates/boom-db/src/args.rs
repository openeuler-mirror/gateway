//! 双后端绑定值载体（Stage 3）。
//!
//! PG 路径不变：`BiArgs::bind` 依旧把原值（保留原类型的 NULL 语义）
//! 急切编码进 `PgArguments`，线上字节与 Stage 1 完全一致。本模块提供
//! MySql 侧所需的两个东西：
//!
//! - [`StrVec`]：`Vec<String>` 的双后端新类型。PG 侧走 TEXT[]（内层
//!   `Vec<String>` 直通），MySql 侧走 JSON 文本（MySQL 无数组类型）。
//!   一型两用：TEXT[] 列读写与 `= ANY($n)` 列表绑定共用——前者是
//!   Encode/Decode 桥，后者经 [`LazyArg`] 摊平（见 dialect.rs）。
//! - [`LazyArg`] + [`BiArgCapture`]：bind 时的擦除副本。MySql 参数只能在
//!   SQL 翻译完成后（占位符文本序、ANY 列表长度已知）惰性渲染，因此
//!   每个绑定值在急切编码 PG 的同时留一份 owned 擦除值。

use serde::{Deserialize, Serialize};
use sqlx::encode::IsNull;
use sqlx::mysql::{MySql, MySqlTypeInfo};
use sqlx::postgres::{PgArgumentBuffer, PgTypeInfo, Postgres};
use sqlx::sqlite::{Sqlite, SqliteArgumentValue, SqliteTypeInfo};
use sqlx::types::Json;
use sqlx::{Decode, Encode, Type};

type BoxDynError = Box<dyn std::error::Error + Send + Sync + 'static>;

mod sealed {
    pub trait Sealed {}
}

/// `Vec<String>` 的双后端载体。
///
/// - PostgreSQL：TEXT[] 直通（内层 `Vec<String>` 的既有 impl），字节等价。
/// - MySQL：JSON 文本（写入 JSON 列；解码解析 JSON 列/字符串）。
///
/// 业务侧作为 FromRow 字段类型出现；`Deref/DerefMut → Vec<String>` 让
/// 既有读取代码（`is_empty`/`contains`/`iter`）零改动。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StrVec(pub Vec<String>);

impl StrVec {
    pub fn into_vec(self) -> Vec<String> {
        self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::ops::Deref for StrVec {
    type Target = Vec<String>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for StrVec {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<Vec<String>> for StrVec {
    fn from(v: Vec<String>) -> Self {
        StrVec(v)
    }
}

impl From<StrVec> for Vec<String> {
    fn from(v: StrVec) -> Self {
        v.0
    }
}

impl Serialize for StrVec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StrVec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(StrVec(Vec::<String>::deserialize(deserializer)?))
    }
}

// ── PostgreSQL：TEXT[] 直通（字节等价于直接绑定 Vec<String>） ──

impl Type<Postgres> for StrVec {
    fn type_info() -> PgTypeInfo {
        <Vec<String> as Type<Postgres>>::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        <Vec<String> as Type<Postgres>>::compatible(ty)
    }
}

impl Encode<'_, Postgres> for StrVec {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        self.0.encode_by_ref(buf)
    }
}

impl Decode<'_, Postgres> for StrVec {
    fn decode(value: sqlx::postgres::PgValueRef<'_>) -> Result<Self, BoxDynError> {
        Ok(StrVec(<Vec<String> as Decode<Postgres>>::decode(value)?))
    }
}

// ── MySQL：JSON 文本 ──

impl Type<MySql> for StrVec {
    fn type_info() -> MySqlTypeInfo {
        <Json<Vec<String>> as Type<MySql>>::type_info()
    }

    fn compatible(ty: &MySqlTypeInfo) -> bool {
        <Json<Vec<String>> as Type<MySql>>::compatible(ty)
    }
}

// MySql 的 Encode 缓冲是 `Vec<u8>`（不是 Arguments 类型），转交
// Json<T> 既有 impl 逐字节复用。
impl Encode<'_, MySql> for StrVec {
    fn encode_by_ref(&self, buf: &mut Vec<u8>) -> Result<IsNull, BoxDynError> {
        <Json<&Vec<String>> as Encode<MySql>>::encode_by_ref(&Json(&self.0), buf)
    }
}

impl Decode<'_, MySql> for StrVec {
    fn decode(value: sqlx::mysql::MySqlValueRef<'_>) -> Result<Self, BoxDynError> {
        Ok(StrVec(
            <Json<Vec<String>> as Decode<MySql>>::decode(value)?.0,
        ))
    }
}

// ── SQLite：JSON 文本 ──

impl Type<Sqlite> for StrVec {
    fn type_info() -> SqliteTypeInfo {
        <Json<Vec<String>> as Type<Sqlite>>::type_info()
    }

    fn compatible(ty: &SqliteTypeInfo) -> bool {
        <Json<Vec<String>> as Type<Sqlite>>::compatible(ty)
    }
}

impl<'q> Encode<'q, Sqlite> for StrVec {
    fn encode_by_ref(
        &self,
        buf: &mut Vec<SqliteArgumentValue<'q>>,
    ) -> Result<IsNull, BoxDynError> {
        let s = serde_json::to_string(&self.0).unwrap_or_else(|_| "[]".to_string());
        buf.push(SqliteArgumentValue::Text(std::borrow::Cow::Owned(s)));
        Ok(IsNull::No)
    }
}

impl Decode<'_, Sqlite> for StrVec {
    fn decode(value: sqlx::sqlite::SqliteValueRef<'_>) -> Result<Self, BoxDynError> {
        Ok(StrVec(
            <Json<Vec<String>> as Decode<Sqlite>>::decode(value)?.0,
        ))
    }
}

/// 擦除的绑定值：MySql 侧惰性渲染的数据源（boom-db 内部机制，
/// 由 [`BiArgCapture::capture`] 产出；业务代码不构造）。
#[derive(Debug, Clone)]
pub enum LazyArg {
    Null,
    Str(String),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    Bool(bool),
    Uuid(uuid::Uuid),
    Naive(chrono::NaiveDateTime),
    DateTimeUtc(chrono::DateTime<chrono::Utc>),
    StrVec(StrVec),
    Json(serde_json::Value),
}

impl LazyArg {
    /// MySql 单占位符语义渲染（StrVec → JSON 文本，对应 TEXT[] 列写）。
    pub(crate) fn my_add(&self, args: &mut sqlx::mysql::MySqlArguments) {
        use sqlx::Arguments;
        match self {
            LazyArg::Null => {
                let _ = args.add(Option::<String>::None);
            }
            LazyArg::Str(v) => {
                let _ = args.add(v.as_str());
            }
            LazyArg::I16(v) => {
                let _ = args.add(*v);
            }
            LazyArg::I32(v) => {
                let _ = args.add(*v);
            }
            LazyArg::I64(v) => {
                let _ = args.add(*v);
            }
            LazyArg::F32(v) => {
                let _ = args.add(*v);
            }
            LazyArg::F64(v) => {
                let _ = args.add(*v);
            }
            LazyArg::Bool(v) => {
                let _ = args.add(*v);
            }
            LazyArg::Uuid(v) => {
                let _ = args.add(*v);
            }
            LazyArg::Naive(v) => {
                let _ = args.add(*v);
            }
            LazyArg::DateTimeUtc(v) => {
                let _ = args.add(*v);
            }
            LazyArg::StrVec(v) => {
                // Vec<String> 序列化不会失败；失败时退化为空数组。
                let s = serde_json::to_string(&v.0).unwrap_or_else(|_| "[]".to_string());
                let _ = args.add(s);
            }
            LazyArg::Json(v) => {
                let s = serde_json::to_string(v).unwrap_or_else(|_| "null".to_string());
                let _ = args.add(s);
            }
        }
    }

    /// SQLite 单占位符语义渲染（StrVec/Json → JSON 文本）。
    pub(crate) fn sqlite_add(&self, args: &mut sqlx::sqlite::SqliteArguments<'_>) {
        use sqlx::Arguments;
        match self {
            LazyArg::Null => {
                let _ = args.add(Option::<String>::None);
            }
            LazyArg::Str(v) => {
                let _ = args.add(v.clone());
            }
            LazyArg::I16(v) => {
                let _ = args.add(*v);
            }
            LazyArg::I32(v) => {
                let _ = args.add(*v);
            }
            LazyArg::I64(v) => {
                let _ = args.add(*v);
            }
            LazyArg::F32(v) => {
                let _ = args.add(*v);
            }
            LazyArg::F64(v) => {
                let _ = args.add(*v);
            }
            LazyArg::Bool(v) => {
                let _ = args.add(*v);
            }
            LazyArg::Uuid(v) => {
                let _ = args.add(*v);
            }
            LazyArg::Naive(v) => {
                let _ = args.add(*v);
            }
            LazyArg::DateTimeUtc(v) => {
                let _ = args.add(*v);
            }
            LazyArg::StrVec(v) => {
                let s = serde_json::to_string(&v.0).unwrap_or_else(|_| "[]".to_string());
                let _ = args.add(s);
            }
            LazyArg::Json(v) => {
                let s = serde_json::to_string(v).unwrap_or_else(|_| "null".to_string());
                let _ = args.add(s);
            }
        }
    }
}

/// bind 捕获 trait：值在急切编码 PG 的同时留一份 MySql 侧擦除副本。
///
/// 实现集即门面支持的绑定类型全集——不支持的双后端类型在 bind 处
/// 编译失败（而不是运行时碰运气）。sealed：新增绑定类型必须改
/// boom-db（与方言层同步演进）。
pub trait BiArgCapture: sealed::Sealed {
    fn capture(&self) -> LazyArg;
}

macro_rules! capture_simple {
    ($($t:ty => $variant:ident),* $(,)?) => {
        $(
            impl sealed::Sealed for $t {}
            impl BiArgCapture for $t {
                fn capture(&self) -> LazyArg {
                    LazyArg::$variant(self.clone())
                }
            }
        )*
    };
}

capture_simple! {
    String => Str,
    i16 => I16,
    i32 => I32,
    i64 => I64,
    f32 => F32,
    f64 => F64,
    bool => Bool,
    uuid::Uuid => Uuid,
    chrono::NaiveDateTime => Naive,
    chrono::DateTime<chrono::Utc> => DateTimeUtc,
    serde_json::Value => Json,
    StrVec => StrVec,
}

impl sealed::Sealed for str {}
impl BiArgCapture for str {
    fn capture(&self) -> LazyArg {
        LazyArg::Str(self.to_string())
    }
}

impl sealed::Sealed for [&str] {}
impl BiArgCapture for [&str] {
    fn capture(&self) -> LazyArg {
        LazyArg::StrVec(StrVec(self.iter().map(|s| s.to_string()).collect()))
    }
}

impl sealed::Sealed for [String] {}
impl BiArgCapture for [String] {
    fn capture(&self) -> LazyArg {
        LazyArg::StrVec(StrVec(self.to_vec()))
    }
}

/// PG TEXT[] / ANY 列表的既有绑定形状零改动：`Vec<String>` 直接捕获。
impl sealed::Sealed for Vec<String> {}
impl BiArgCapture for Vec<String> {
    fn capture(&self) -> LazyArg {
        LazyArg::StrVec(StrVec(self.clone()))
    }
}

impl sealed::Sealed for sqlx::types::Json<serde_json::Value> {}
impl BiArgCapture for sqlx::types::Json<serde_json::Value> {
    fn capture(&self) -> LazyArg {
        LazyArg::Json(self.0.clone())
    }
}

impl<T> sealed::Sealed for Option<T> where T: sealed::Sealed {}
impl<T: BiArgCapture> BiArgCapture for Option<T> {
    fn capture(&self) -> LazyArg {
        match self {
            Some(v) => v.capture(),
            None => LazyArg::Null,
        }
    }
}

impl<T> sealed::Sealed for &T where T: sealed::Sealed + ?Sized {}
impl<T: BiArgCapture + ?Sized> BiArgCapture for &T {
    fn capture(&self) -> LazyArg {
        T::capture(*self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strvec_from_and_into_vec() {
        let v = StrVec::from(vec!["a".to_string(), "b".to_string()]);
        assert_eq!(v.len(), 2);
        assert!(v.contains(&"a".to_string()));
        let back: Vec<String> = v.into();
        assert_eq!(back, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn capture_option_and_ref() {
        assert!(matches!(Some(7_i64).capture(), LazyArg::I64(7)));
        assert!(matches!(None::<i64>.capture(), LazyArg::Null));
        let s = String::from("x");
        assert!(matches!(s.capture(), LazyArg::Str(_)));
        let v = vec!["k".to_string()];
        assert!(matches!(v.capture(), LazyArg::StrVec(_)));
        assert!(matches!(None::<Vec<String>>.capture(), LazyArg::Null));
    }

    #[test]
    fn capture_slice_shapes() {
        let strs = ["a", "b"];
        assert!(matches!(strs[..].capture(), LazyArg::StrVec(_)));
        let owned = vec![String::from("a")];
        assert!(matches!(owned.capture(), LazyArg::StrVec(_)));
    }

    #[test]
    fn mysql_render_counts() {
        use sqlx::Arguments;
        let mut args = sqlx::mysql::MySqlArguments::default();
        LazyArg::Str("a".into()).my_add(&mut args);
        LazyArg::Null.my_add(&mut args);
        LazyArg::StrVec(StrVec(vec!["x".into(), "y".into()])).my_add(&mut args);
        assert_eq!(args.len(), 3);
    }
}

//! Stage 1 门面守卫：业务 crate 源码不得出现 `sqlx::` 直接路径。
//!
//! `boom_db::{q, qa, qs, DbError, FromRow, ...}` 是唯一合法入口——业务
//! crate 绕过门面直写 `sqlx::query*` 即此测试失败。防回潮到双方言世界
//! 的维护负担（Phase 2 Stage 1 契约，见 §boom-db 职责）。
//!
//! 规则：
//! - 扫描 `crates/*/src/**.rs`，boom-db 自身豁免（门面 owner，唯一合法
//!   sqlx 引用处）。
//! - 整行注释（`//`、`///`、`//!` 开头）跳过——历史叙述里的 sqlx 提法
//!   不受限。
//! - `#[sqlx(...)]` derive helper 属性不受限——它匹配不到 `sqlx::` 模式，
//!   且属性路径绑定在 re-export 的 derive 上，属合法用法。

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_crates_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("crates")
        .canonicalize()
        .expect("locate workspace crates/ dir")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn business_crates_free_of_direct_sqlx_paths() {
    let crates_dir = workspace_crates_dir();
    let mut failures: Vec<String> = Vec::new();
    let mut scanned = 0usize;

    for entry in fs::read_dir(&crates_dir).expect("read crates dir") {
        let entry = entry.expect("crates dir entry");
        let crate_dir = entry.path();
        if !crate_dir.is_dir() {
            continue;
        }
        let name = crate_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // boom-db is the facade owner — the one crate allowed to talk to
        // sqlx directly.
        if name == "boom-db" {
            continue;
        }
        let src = crate_dir.join("src");
        if !src.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        collect_rs_files(&src, &mut files);
        for file in files {
            scanned += 1;
            let content = fs::read_to_string(&file).expect("read source file");
            for (idx, line) in content.lines().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("//") {
                    continue;
                }
                if line.contains("sqlx::") {
                    failures.push(format!(
                        "{}:{}: {}",
                        file.strip_prefix(crates_dir.parent().unwrap())
                            .unwrap_or(&file)
                            .display(),
                        idx + 1,
                        trimmed.trim()
                    ));
                }
            }
        }
    }

    assert!(
        scanned > 10,
        "guard scanned only {scanned} files — crates dir layout changed?"
    );
    assert!(
        failures.is_empty(),
        "business crates must use boom_db facade (q/qa/qs/DbError/FromRow), \
         not sqlx:: paths. Violations:\n{}",
        failures.join("\n")
    );
}

//! e2e-runner：L4 套件入口。doctor / run / bind-check / clean / report。
//! 命令契约以 test/e2e/CLAUDE.md 为准。

use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::Parser;
use e2e_impl::{all_cases, CaseEntry, EnvGroup};

#[derive(Parser)]
#[command(name = "e2e-runner")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// 环境自检：postgres 工具链、rust、网关/mock 编译
    Doctor,
    /// 跑套件或单用例
    Run {
        #[arg(long)]
        suite: Option<String>,
        #[arg(long = "case")]
        case: Vec<String>,
        /// 跑完保留环境进程现场（PG/网关/mock 不回收），供失败后 psql 取证；之后用 clean 清
        #[arg(long, default_value_t = false)]
        keep_env: bool,
    },
    /// 台账 ↔ 实现绑定双向校验
    BindCheck,
    /// 清残留进程与 runs/ 目录
    Clean,
    /// 查看某次运行的报告
    Report { run_id: String },
    /// kvc 内存对比压测台架：双网关（A/B 二进制，同 DB 同 mock 同负载），
    /// System Pressure 看板同屏双实例曲线。Ctrl+C 或跑满 duration 后回收。
    Stress {
        /// A 网关二进制（对照，改动前）
        #[arg(long)]
        old: PathBuf,
        /// B 网关二进制（实验，改动后）
        #[arg(long)]
        new: PathBuf,
        /// bench-client 二进制路径
        #[arg(long)]
        bench: PathBuf,
        /// 每网关恒定在途请求数
        #[arg(long, default_value_t = 64)]
        concurrency: usize,
        /// 单请求 prompt 长度（字节）
        #[arg(long, default_value_t = 700_000)]
        prompt_bytes: usize,
        /// 负载持续时间（如 10m）；结束后保留环境看板直到 Ctrl+C
        #[arg(long, default_value = "10m")]
        duration: String,
        /// 回退链场景矩阵模式：自动 seed rb-a/rb-a2→rb-b 跨模型目标后，依次跑
        /// 八相位（错误型 S1–S5 + 下线/挂死/鉴权型 S6–S8），
        /// 每相位注入→压测→清注→快照回退计数器，出 markdown 报告。
        #[arg(long, default_value_t = false)]
        rollback_matrix: bool,
        /// 矩阵模式单相位时长（默认 75s：8 相位合计约 10 分钟）
        #[arg(long, default_value = "75s")]
        phase_duration: String,
        /// 镜像负载（开销对比模式 2026-12-15）：矩阵相位期间对 gw-old 同时
        /// 打同形态 bench——但注入只落在主 mock 的共享实例上，old 侧模型
        /// 流量不打注入（全正常流）→ 两个网关同屏双真实承压曲线
        /// （new=回退流、old=正常流）。看板系统压力页即对比页。
        /// 注意：S4/S5/S7（全灭/挂死）相位 old 侧仍打——其模型池未注入，
        /// 走正常 200；S6 kill mock-c 只影响 new 侧 rb-a 池。
        #[arg(long, default_value_t = false)]
        mirror_load: bool,
        /// 相位 bench 采用共享前缀（bench-client --shared-prefix：全相位
        /// 同一 800KB prompt）——kvc 亲和形态的回退压测（多轮对话/共享
        /// system prompt 的业务签名）。默认 false = 每请求随机前缀
        /// （Trie-Hit 恒 0 是该形态的正确读数，见 playbook 坑 9）。
        #[arg(long, default_value_t = false)]
        shared_prefix: bool,
    },
    /// 资源基线看护（CPU / 内存）：固定场景压测 → 采集 boom_stress_sample →
    /// 与 perf-baseline.json 比对。单命令：`cargo run -p e2e-runner -- perf`。
    Perf {
        /// 把本次实测写回 perf-baseline.json（首次录基线 / 合法变更后刷新）
        #[arg(long, default_value_t = false)]
        save_baseline: bool,
    },
}

/// 仓库根：runner crate 目录上四级（crates/e2e-runner → e2e → test → gateway）
fn repo_root() -> PathBuf {
    if let Ok(p) = std::env::var("E2E_REPO_ROOT") {
        return PathBuf::from(p);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../..")
        .canonicalize()
        .expect("定位仓库根失败")
}

/// test/e2e 根
fn e2e_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("定位 test/e2e 失败")
}

fn gateway_bin() -> PathBuf {
    repo_root().join("target/debug/boom-gateway")
}

fn mock_bin() -> PathBuf {
    repo_root().join("test/mock-backend/target/debug/mock-backend")
}

fn build_gateway() -> anyhow::Result<()> {
    let manifest = repo_root().join("Cargo.toml");
    let st = std::process::Command::new("cargo")
        .arg("build")
        .arg("--manifest-path")
        .arg(&manifest)
        // 2026-12-22：debug-tools feature 已移除门控——KVC DFX 表
        // 无条件渲染，裸 build 即可。
        .arg("--bin")
        .arg("boom-gateway")
        .status()?;
    if !st.success() {
        anyhow::bail!("cargo build boom-gateway 失败");
    }
    Ok(())
}

fn build_mock() -> anyhow::Result<()> {
    let manifest = repo_root().join("test/mock-backend/Cargo.toml");
    if !manifest.exists() {
        anyhow::bail!("找不到 {}", manifest.display());
    }
    let st = std::process::Command::new("cargo")
        .arg("build")
        .arg("--manifest-path")
        .arg(&manifest)
        .status()?;
    if !st.success() {
        anyhow::bail!("cargo build mock-backend 失败");
    }
    Ok(())
}

fn doctor() -> anyhow::Result<()> {
    println!("== e2e doctor ==");
    println!("repo root: {}", repo_root().display());

    match e2e_envs::postgres::find_pg_bin_dir() {
        Ok(dir) => println!("[ok] postgres 工具链: {}", dir.display()),
        Err(e) => {
            println!("[fail] postgres 工具链: {e}");
            anyhow::bail!("先安装 postgresql（见提示）再重试");
        }
    }

    if std::env::var("PATH").unwrap_or_default().contains("cargo") || which_cargo() {
        println!("[ok] cargo");
    } else {
        anyhow::bail!("cargo 不可用，先装 rustup");
    }

    println!("[..] 编译网关（首次较慢）…");
    build_gateway()?;
    println!("[ok] 网关二进制: {}", gateway_bin().display());

    println!("[..] 编译 mock-backend…");
    build_mock()?;
    println!("[ok] mock-backend: {}", mock_bin().display());

    println!("\n全部通过。跑冒烟：cargo run -p e2e-runner -- run --suite smoke");
    Ok(())
}

fn which_cargo() -> bool {
    std::process::Command::new("cargo")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ---------- 台账 ----------

#[derive(Debug, Clone)]
struct CaseMeta {
    id: String,
    status: String,
    decision_base_shared: bool,
}

fn scan_ledger(cases_dir: &Path) -> anyhow::Result<Vec<CaseMeta>> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<CaseMeta>) -> anyhow::Result<()> {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let p = e.path();
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.extension().map(|x| x == "md").unwrap_or(false) {
                let text = std::fs::read_to_string(&p)?;
                if let Some(fm) = frontmatter(&text) {
                    if let (Some(id), Some(status)) = (yaml_str(&fm, "id"), yaml_str(&fm, "status"))
                    {
                        out.push(CaseMeta {
                            id,
                            status,
                            decision_base_shared: fm.contains("decision_base_shared: true"),
                        });
                    } else {
                        anyhow::bail!("{} frontmatter 缺 id/status", p.display());
                    }
                }
            }
        }
        Ok(())
    }
    walk(cases_dir, &mut out)?;
    Ok(out)
}

fn frontmatter(text: &str) -> Option<String> {
    // 兼容 Windows CRLF 与 Unix LF 检出，避免 `autocrlf=true` 下扫描出 0 条台账。
    let normalized = text.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    Some(rest[..end].to_string())
}

fn yaml_str(fm: &str, key: &str) -> Option<String> {
    for line in fm.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix(&format!("{key}:")) {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}

fn bind_check() -> anyhow::Result<()> {
    let ledger = scan_ledger(&e2e_root().join("cases"))?;
    let impls: Vec<&CaseEntry> = all_cases().into_iter().collect();
    let mut problems = Vec::new();
    let mut warns = Vec::new();

    for m in &ledger {
        let implemented = impls.iter().any(|c| c.id == m.id);
        match (m.status.as_str(), implemented) {
            // automated 契约：状态声明已实现——缺实现是硬错（套件会漏跑）。
            ("automated", false) => {
                problems.push(format!("{}: status=automated 但无实现", m.id))
            }
            // specified 无实现 = 合法暂态（spec 先行 / 已知 bug 证据待产品定夺，
            // 如 RB-013/014、MI-005/006/012）：warn 提示挂账，不计入失败——
            // 否则真问题（automated 缺实现、孤儿 ID）被淹没在常红里。
            ("specified", false) => warns.push(format!(
                "{}: status=specified 无实现（挂账：spec 先行或 bug 证据待定夺）",
                m.id
            )),
            // specified 已有实现：该转 automated（套件才会跑到它）——同为 warn
            // 而非硬错：转状态是文档动作，不阻塞当次校验。
            ("specified", true) => warns.push(format!(
                "{}: status=specified 已有实现（应转 automated）",
                m.id
            )),
            // draft/未知状态 + 已实现：未声明却实现，硬错（防绕过台账）。
            // 注意 ("automated", true)（正常态）必须先于此通配显式放行，
            // 否则会被 (st, true) 吞掉误报。
            ("automated", true) => {}
            (st, true) => problems.push(format!(
                "{}: status={} 未要求实现却已实现（应转 automated）",
                m.id, st
            )),
            // draft/未知+未实现（纯 spec）：通过。
            _ => {}
        }
        if let Some(c) = impls.iter().find(|c| c.id == m.id) {
            if c.decision_base_shared != m.decision_base_shared {
                problems.push(format!(
                    "{}: decision_base_shared 台账={} 实现={}",
                    m.id, m.decision_base_shared, c.decision_base_shared
                ));
            }
        }
    }
    for c in &impls {
        if !ledger.iter().any(|m| m.id == c.id) {
            problems.push(format!("{}: 实现引用的 ID 不在台账（孤儿实现）", c.id));
        }
    }

    if problems.is_empty() {
        println!(
            "bind-check 通过：台账 {} 条，实现 {} 条（warn {} 条）",
            ledger.len(),
            impls.len(),
            warns.len()
        );
        for w in &warns {
            println!("[warn] {w}");
        }
        Ok(())
    } else {
        for p in &problems {
            println!("[fail] {p}");
        }
        anyhow::bail!("绑定校验失败 {} 项", problems.len());
    }
}

// ---------- run ----------

struct CaseOutcome {
    id: String,
    title: String,
    severity: String,
    group: EnvGroup,
    status: &'static str,
    secs: f64,
    evidence: Vec<String>,
    error: Option<String>,
}

// 2026-12-15 修剪：MI-004(draft)/MI-005(specified) 从未实现——列表按台账
// 计划写、实现未跟上，导致 --suite smoke 自诞生起整体报错（首次执行暴露）。
// 修剪为已实现子集；MI-004/005 实现转 automated 后再加回。
const SMOKE: &[&str] = &["MI-001", "MI-002"];

async fn run(cmd: RunArgs) -> anyhow::Result<()> {
    // 有 cargo 则总是增量构建（秒级跳过无变化，杜绝旧二进制与源码行为漂移）；
    // 无 cargo 但二进制齐全时跳过构建继续（现场二进制直接跑的部署形态）
    if which_cargo() {
        println!("[..] 构建网关与 mock（增量）…");
        build_gateway()?;
        build_mock()?;
    } else if gateway_bin().exists() && mock_bin().exists() {
        println!("[warn] cargo 不可用，跳过构建，使用现有二进制：");
        println!("  网关: {}", gateway_bin().display());
        println!("  mock: {}", mock_bin().display());
    } else {
        anyhow::bail!(
            "cargo 不可用且二进制缺失: {} / {}",
            gateway_bin().display(),
            mock_bin().display()
        );
    }

    // 选择用例：--case 显式；否则 --suite（smoke 过滤注册表交集；nightly 全部已实现）
    let wanted: Vec<String> = if !cmd.case.is_empty() {
        cmd.case.clone()
    } else if cmd.suite.as_deref() == Some("smoke") {
        SMOKE.iter().map(|s| s.to_string()).collect()
    } else {
        // nightly / 缺省：全部已实现
        all_cases().iter().map(|c| c.id.to_string()).collect()
    };

    let selected: Vec<&CaseEntry> = all_cases()
        .into_iter()
        .filter(|c| wanted.iter().any(|w| w == c.id))
        .collect();
    let missing: Vec<String> = wanted
        .iter()
        .filter(|w| !all_cases().iter().any(|c| c.id == **w))
        .cloned()
        .collect();
    if !missing.is_empty() {
        anyhow::bail!("注册表中没有这些用例（台账 draft 或未实现）: {missing:?}");
    }
    if selected.is_empty() {
        println!("没有可执行的用例（当前注册表为空）");
        return Ok(());
    }

    // 按 (环境组, 判定口径) 分组：同组同口径共享一个环境串行执行
    let mut outcomes = Vec::new();
    for group in [
        EnvGroup::GBase,
        EnvGroup::GFresh,
        EnvGroup::GFault,
        EnvGroup::GRollback,
        EnvGroup::GKvc,
        EnvGroup::GKvcSolo,
    ] {
        for shared in [false, true] {
            let group_cases: Vec<&&CaseEntry> = selected
                .iter()
                .filter(|c| c.env_group == group && c.decision_base_shared == shared)
                .collect();
            if group_cases.is_empty() {
                continue;
            }
            println!(
                "== 起环境（{group:?} shared={shared}，{} 用例）==",
                group_cases.len()
            );
            let env = start_group_env(group, shared).await?;
            for entry in group_cases {
                println!("[..] {}", entry.id);
                let t0 = Instant::now();
                let res = (entry.run)(&env).await;
                let secs = t0.elapsed().as_secs_f64();
                let outcome = match res {
                    Ok(ev) => CaseOutcome {
                        id: entry.id.to_string(),
                        title: entry.title.to_string(),
                        severity: entry.severity.to_string(),
                        group,
                        status: "PASS",
                        secs,
                        evidence: ev,
                        error: None,
                    },
                    Err(e) => CaseOutcome {
                        id: entry.id.to_string(),
                        title: entry.title.to_string(),
                        severity: entry.severity.to_string(),
                        group,
                        status: "FAIL",
                        secs,
                        evidence: Vec::new(),
                        error: Some(format!("{e:#}")),
                    },
                };
                println!("    => {} ({:.1}s)", outcome.status, outcome.secs);
                if let Some(err) = &outcome.error {
                    for line in err.split('\n') {
                        println!("    | {line}");
                    }
                }
                outcomes.push(outcome);
            }
            if cmd.keep_env {
                println!(
                    "--keep-env：环境保留（取证后 clean 回收）\n  DSN: {}\n  日志: {}\n  配置: {}",
                    env.dsn,
                    env.root.join("logs").display(),
                    env.root.join("configs").display()
                );
                // drop 会杀子进程（kill_on_drop）+ 停 PG（PostgresInstance::Drop）——现场必须泄漏
                std::mem::forget(env);
            } else {
                env.teardown().await;
            }
        }
    }

    write_report(&cmd, &outcomes)?;
    Ok(())
}

struct RunArgs {
    suite: Option<String>,
    case: Vec<String>,
    keep_env: bool,
}

async fn start_group_env(
    group: EnvGroup,
    decision_base_shared: bool,
) -> anyhow::Result<e2e_envs::TestEnv> {
    let root = e2e_root();
    // E2E_PROMPT_LOG=1 = 渲染 prompt_log（回退证据链段文件；dir 固定在
    // /tmp/e2e-prompt-logs——环境回收不删，取证后手动清）。
    let prompt_log_dir = std::env::var("E2E_PROMPT_LOG")
        .ok()
        .filter(|v| v == "1")
        .map(|_| "/tmp/e2e-prompt-logs".to_string());
    let params = e2e_envs::EnvParams {
        gateway_bin: gateway_bin(),
        mock_bin: mock_bin(),
        master_key: "sk-e2e-master".to_string(),
        model_name: "e2e-model".to_string(),
        prompt_log_dir,
        instances: match group {
            // 回退链/kvc 亲和都是单实例行为（不测多实例广播），一个网关足够。
            EnvGroup::GRollback | EnvGroup::GKvc | EnvGroup::GKvcSolo => {
                vec![e2e_envs::InstanceSpec {
                    name: "gw-a",
                    instance_id: "gw-a",
                }]
            }
            _ => vec![
                e2e_envs::InstanceSpec {
                    name: "gw-a",
                    instance_id: "gw-a",
                },
                e2e_envs::InstanceSpec {
                    name: "gw-b",
                    instance_id: "gw-b",
                },
            ],
        },
        decision_base_shared,
        // G-fresh 特意并发首启（空库迁移竞态是用例靶子）；其余组顺序起，首实例先完成迁移
        boot_mode: match group {
            EnvGroup::GFresh => e2e_envs::BootMode::Concurrent,
            _ => e2e_envs::BootMode::Sequential,
        },
        // 定长响应：completion tokens 逐请求固定（240/4=60），精确剧本（MI-002 等）可做确定算术
        mock_min_chars: 240,
        mock_max_chars: 240,
        // 回退链组（G-rollback）：多模型多部署 + 实例 headers（mock 失败
        // 注入按 x-e2e-instance 区分"实例"）+ 回退目标 seed
        // （rollback-design.md §3.2 的 YAML 节；{mock_url} 由 render 期替换）。
        model_list_yaml: match group {
            EnvGroup::GKvc => Some(
                r#"- model_name: kvc-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: a
- model_name: kvc-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: b"#
                    .to_string(),
            ),
            EnvGroup::GKvcSolo => Some(
                r#"- model_name: kv-solo-rb
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: s0
- model_name: kv-tgt
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: t1
- model_name: kv-tgt
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: t2"#
                    .to_string(),
            ),
            EnvGroup::GRollback => Some(
                r#"- model_name: rb-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: a
- model_name: rb-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: b
- model_name: rb-a
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: a
- model_name: rb-b
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: b
- model_name: rb-ctx
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: c
- model_name: rb-mix
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    max_context_tokens: 200000
    headers:
      x-e2e-instance: d
- model_name: rb-mix
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: e
- model_name: rb-multi
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: f
- model_name: rb-t1
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: g
- model_name: rb-t2
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: h"#
                    .to_string(),
            ),
            _ => None,
        },
        rollback_targets_yaml: match group {
            EnvGroup::GRollback => Some("rb-a: rb-b\nrb-multi:\n  - rb-t1\n  - rb-t2".to_string()),
            EnvGroup::GKvcSolo => Some("kv-solo-rb: kv-tgt".to_string()),
            _ => None,
        },
        // G-kvc：kvc_aware 策略（空库首启 seed 进 boom_router_policy 单行表）。
        schedule_policy: match group {
            EnvGroup::GKvc | EnvGroup::GKvcSolo => Some("kvc_aware".to_string()),
            _ => None,
        },
        rate_limit_disabled: false,
        health_check_yaml: None,
    };
    e2e_envs::start_env(&root, &params).await
}

fn write_report(_cmd: &RunArgs, outcomes: &[CaseOutcome]) -> anyhow::Result<()> {
    let root = e2e_root();
    let report_dir = root.join("reports");
    std::fs::create_dir_all(&report_dir)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let path = report_dir.join(format!("report-{now}.md"));

    let mut md = String::new();
    md.push_str("# E2E 多实例运行报告\n\n");
    md.push_str(&format!(
        "- 时间戳: {now}\n- 用例数: {}\n\n",
        outcomes.len()
    ));

    md.push_str(
        "## 结果\n\n| ID | 标题 | 级别 | 状态 | 时长 | 环境 |\n|---|---|---|---|---|---|\n",
    );
    for o in outcomes {
        md.push_str(&format!(
            "| {} | {} | {} | {} | {:.1}s | {:?} |\n",
            o.id, o.title, o.severity, o.status, o.secs, o.group
        ));
    }
    let pass = outcomes.iter().filter(|o| o.status == "PASS").count();
    let fail = outcomes.len() - pass;
    md.push_str(&format!("\n**PASS {pass} / FAIL {fail}**\n\n"));

    md.push_str("## 证据\n\n");
    for o in outcomes {
        md.push_str(&format!("### {} {} ({:.1}s)\n\n", o.status, o.id, o.secs));
        for line in &o.evidence {
            md.push_str(&format!("- {line}\n"));
        }
        if let Some(err) = &o.error {
            md.push_str(&format!("\n```\n{err}\n```\n\n"));
        }
    }

    std::fs::write(&path, md)?;
    println!("报告: {}", path.display());
    if fail > 0 {
        anyhow::bail!("有 {fail} 个用例失败");
    }
    Ok(())
}

fn clean() -> anyhow::Result<()> {
    let root = e2e_root();
    // 1. 杀命令行含 runs/ 路径的残留进程（网关/mock 均以该路径作为参数启动）
    let runs = root.join("runs");
    let mut killed = 0;
    if let Ok(out) = std::process::Command::new("ps")
        .arg("-eo")
        .arg("pid=,command=")
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let line = line.trim_start();
            let Some((pid, cmdline)) = line.split_once(' ') else {
                continue;
            };
            let cmdline = cmdline.trim();
            if cmdline.contains(runs.to_str().unwrap_or("\u{0}nope")) {
                let pid: i32 = pid.trim().parse().unwrap_or(0);
                if pid > 1 {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    killed += 1;
                }
            }
        }
    }
    println!("清理进程: {killed} 个");
    // 2. pg_ctl stop 各 run 的 pg 实例 + 删目录
    if runs.exists() {
        for entry in std::fs::read_dir(&runs)? {
            let entry = entry?;
            let pg_data = entry.path().join("pg/data");
            if pg_data.exists() {
                if let Ok(dir) = e2e_envs::postgres::find_pg_bin_dir() {
                    let _ = std::process::Command::new(dir.join("pg_ctl"))
                        .arg("stop")
                        .arg("-D")
                        .arg(&pg_data)
                        .arg("-m")
                        .arg("immediate")
                        .arg("-t")
                        .arg("3")
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }
        std::fs::remove_dir_all(&runs)?;
        println!("已删除 {}", runs.display());
    }
    Ok(())
}

fn report(run_id: String) -> anyhow::Result<()> {
    let path = e2e_root().join("reports").join(&run_id);
    let text = if path.exists() {
        std::fs::read_to_string(&path)?
    } else {
        let p2 = e2e_root()
            .join("reports")
            .join(format!("report-{run_id}.md"));
        std::fs::read_to_string(&p2)?
    };
    println!("{text}");
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Doctor => doctor(),
        Cmd::BindCheck => bind_check(),
        Cmd::Clean => clean(),
        Cmd::Report { run_id } => report(run_id),
        Cmd::Stress {
            old,
            new,
            bench,
            concurrency,
            prompt_bytes,
            duration,
            rollback_matrix,
            phase_duration,
            mirror_load,
            shared_prefix,
        } => {
            stress(StressArgs {
                old,
                new,
                bench,
                concurrency,
                prompt_bytes,
                duration,
                rollback_matrix,
                phase_duration,
                mirror_load,
                shared_prefix,
            })
            .await
        }
        Cmd::Run {
            suite,
            case,
            keep_env,
        } => {
            run(RunArgs {
                suite,
                case,
                keep_env,
            })
            .await
        }
        Cmd::Perf { save_baseline } => perf(save_baseline).await,
    }
}

// ---------- stress（kvc 内存对比台架） ----------

struct StressArgs {
    old: PathBuf,
    new: PathBuf,
    bench: PathBuf,
    concurrency: usize,
    prompt_bytes: usize,
    duration: String,
    rollback_matrix: bool,
    phase_duration: String,
    mirror_load: bool,
    shared_prefix: bool,
}

/// 双网关 A/B 压测：同一 PG + 同一 mock，两网关各挂一份等量 bench 负载。
/// 两实例的 10s 峰值样本（cpu/rss/inflight）都写共享 `boom_stress_sample`
/// （instance_id = gw-old / gw-new），任一网关的 System Pressure 看板
/// （/dashboard → 系统压力）同屏双曲线。负载结束后环境保留供看板观察，
/// Ctrl+C 回收。
async fn stress(cmd: StressArgs) -> anyhow::Result<()> {
    for (label, p) in [("old", &cmd.old), ("new", &cmd.new), ("bench", &cmd.bench)] {
        anyhow::ensure!(p.exists(), "{label} binary missing: {}", p.display());
    }
    let mock_bin_path = mock_bin();
    anyhow::ensure!(mock_bin_path.exists(), "mock-backend missing: {}", mock_bin_path.display());

    let root = e2e_root();
    let run_id = e2e_envs::ports::alloc_run_id();
    let run_root = root.join("runs").join(&run_id);
    std::fs::create_dir_all(run_root.join("logs"))?;
    std::fs::create_dir_all(run_root.join("configs"))?;
    println!("压测运行目录: {}", run_root.display());

    // 1. PG
    let pg = e2e_envs::postgres::PostgresInstance::init(&run_root)?;
    pg.start()?;

    // 2. mock：小响应（64 chars）——压测目标是请求侧 prefix 内存，
    // 响应缓冲两侧同量、保持可忽略。
    let mock_port = e2e_envs::ports::alloc_tcp();
    let mock_log = run_root.join("logs").join("mock.log");
    let mut mock_child = e2e_tools::ManagedChild::spawn(
        "mock",
        mock_bin_path.to_str().unwrap(),
        &[
            "--bind",
            &format!("127.0.0.1:{mock_port}"),
            "--min-chars",
            "64",
            "--max-chars",
            "64",
        ],
        &mock_log,
        &[],
    )?;
    let mock_api_base = format!("http://127.0.0.1:{mock_port}/v1");

    // 3. 双网关：同 model_list（kvc-model 双部署 → 多候选，kvc 路径活跃）
    // 2026-12-15 三部署化：S2/S8 注入 a 后 stage1 候选 = [b, k]（>1）——
    // 回退跳 trie 查询真实发生，kvc+rollback 行 kv_hit/kv_input 有数
    // （双部署时代选=1 单候选短路 0/0 未查询）。标签 k 避开 mock_base_for
    // 的 c(mock-c)/e(mock-hung) 专用映射，落主 mock。
    let model_list = r#"- model_name: kvc-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: a
- model_name: kvc-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: b
- model_name: kvc-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: k"#
        .to_string();

    let master_key = "sk-e2e-master".to_string();
    let mut gateways: Vec<(String, u16, PathBuf, e2e_tools::ManagedChild)> = Vec::new();
    for (name, bin) in [("gw-old", &cmd.old), ("gw-new", &cmd.new)] {
        let port = e2e_envs::ports::alloc_tcp();
        let cfg_path = run_root.join("configs").join(format!("{name}.yaml"));
        e2e_envs::config::render_to_file(
            &cfg_path,
            &e2e_envs::config::RenderConfig {
                instance_id: name,
                port,
                dsn: pg.dsn.clone(),
                master_key: master_key.clone(),
                model_name: "kvc-model".to_string(),
                mock_url: mock_api_base.clone(),
                quota_sync_interval_secs: 30,
                model_list_yaml: Some(model_list.clone()),
                rollback_targets_yaml: None,
                schedule_policy: Some("kvc_aware".to_string()),
                rate_limit_disabled: true,
                health_check_yaml: if cmd.rollback_matrix {
                    Some(HEALTH_CHECK_YAML.to_string())
                } else {
                    None
                },
                prompt_log_dir: None,
            },
        )?;
        let log = run_root.join("logs").join(format!("{name}.log"));
        let child = e2e_tools::ManagedChild::spawn(
            name,
            bin.to_str().unwrap(),
            &["--config", cfg_path.to_str().unwrap()],
            &log,
            &[],
        )?;
        let base = format!("http://127.0.0.1:{port}");
        e2e_envs::probe_health(&base, name, name).await?;
        gateways.push((name.to_string(), port, bin.clone(), child));
        println!("[stress] {name} ready @ {base} ({})", bin.display());
    }

    // 4. fixture（KEY_MAIN 无 plan；兜底限流已由 YAML 关闭）
    let params = e2e_envs::EnvParams {
        gateway_bin: cmd.old.clone(),
        mock_bin: mock_bin_path.clone(),
        master_key: master_key.clone(),
        model_name: "kvc-model".to_string(),
        instances: vec![],
        decision_base_shared: false,
        boot_mode: e2e_envs::BootMode::Sequential,
        mock_min_chars: 64,
        mock_max_chars: 64,
        model_list_yaml: Some(model_list.clone()),
        rollback_targets_yaml: None,
        schedule_policy: Some("kvc_aware".to_string()),
        rate_limit_disabled: true,
        health_check_yaml: None,
        prompt_log_dir: None,
    };
    e2e_envs::fixture::seed(&pg, &run_root, &params)?;

    // 4.5 回退链场景矩阵（--rollback-matrix）：seed rb 模型组 + 八相位循环
    if cmd.rollback_matrix {
        run_rollback_matrix(
            &cmd,
            &run_root,
            &pg,
            mock_port,
            gateways[1].1,
            gateways[0].1, // old side port for --mirror-load
            &master_key,
            &mock_bin_path,
        )
        .await?;
    }

    // 4.6 矩阵模式自带完整报告：短路第 6 步的 A/B 内存对比负载（否则时长
    // 翻倍、且 rb seed 已清理后 gw-old 陪跑无意义）。环境保留供看板观察，
    // Ctrl+C 回收（与 A/B 模式一致的退出语义）。
    if cmd.rollback_matrix {
        let (old_port, new_port) = (gateways[0].1, gateways[1].1);
        println!();
        println!("════════════════════════════════════════════════════════");
        println!("  矩阵完成。看板：http://127.0.0.1:{new_port}/dashboard → 系统压力页");
        println!("  （旧版侧 http://127.0.0.1:{old_port}/dashboard 同样可见）");
        println!("  登录 master key: {master_key}");
        println!("  Ctrl+C 回收现场");
        println!("════════════════════════════════════════════════════════");
        let _ = tokio::signal::ctrl_c().await;
        println!("[stress] Ctrl+C 收到，回收环境…");
        for (_, _, _, gw) in &mut gateways {
            let _ = gw.kill9();
        }
        let _ = mock_child.kill9();
        pg.stop_immediate();
        for (_, _, _, gw) in &mut gateways {
            let _ = gw.try_wait().await;
        }
        let _ = mock_child.try_wait().await;
        println!("[stress] 现场已回收（runs 目录保留日志：{}）", run_root.display());
        return Ok(());
    }

    // 5. 看板指引（两网关看板等价——共享 DB，全集群实例曲线）
    let (old_port, new_port) = (gateways[0].1, gateways[1].1);
    println!();
    println!("════════════════════════════════════════════════════════");
    println!("  看板：http://127.0.0.1:{new_port}/dashboard → 系统压力页");
    println!("  （旧版网关看板 http://127.0.0.1:{old_port}/dashboard 同样可见双曲线）");
    println!("  登录 master key: {master_key}");
    println!("  曲线图例: gw-old（改动前） vs gw-new（PreparedPrefix 改动后）");
    println!("════════════════════════════════════════════════════════");
    println!();

    // 6. 双 bench 负载（每网关一份等量负载）
    let key = e2e_envs::fixture::KEY_MAIN;
    let mut benches: Vec<e2e_tools::ManagedChild> = Vec::new();
    for (name, port, _, _) in &gateways {
        let report = run_root.join(format!("bench-{name}.json"));
        let owned_args: Vec<String> = vec![
            "--target".into(),
            format!("http://127.0.0.1:{port}"),
            "--format".into(),
            "openai".into(),
            "--keys".into(),
            key.to_string(),
            "--model".into(),
            "kvc-model".into(),
            "--mode".into(),
            format!("concurrent={}", cmd.concurrency),
            "--prompt-min".into(),
            cmd.prompt_bytes.to_string(),
            "--prompt-max".into(),
            cmd.prompt_bytes.to_string(),
            "--stream".into(),
            "false".into(),
            "--shared-prefix".into(),
            "--duration".into(),
            cmd.duration.clone(),
            "--report".into(),
            report.to_string_lossy().into(),
        ];
        let arg_refs: Vec<&str> = owned_args.iter().map(|a| a.as_str()).collect();
        let log = run_root.join("logs").join(format!("bench-{name}.log"));
        let child = e2e_tools::ManagedChild::spawn(
            &format!("bench-{name}"),
            cmd.bench.to_str().unwrap(),
            &arg_refs,
            &log,
            &[],
        )?;
        println!(
            "[stress] bench-{name} 已启动：concurrent={} × {}B prompt × {}",
            cmd.concurrency, cmd.prompt_bytes, cmd.duration
        );
        benches.push(child);
    }

    // 7. 等待 Ctrl+C（负载 duration 由 bench-client 自行结束；环境保留供看板观察）
    println!();
    println!("[stress] 负载运行中 … 跑完后环境保留，Ctrl+C 回收现场");
    let _ = tokio::signal::ctrl_c().await;
    println!("[stress] Ctrl+C 收到，回收环境…");
    for (_, _, _, gw) in &mut gateways {
        let _ = gw.kill9();
    }
    for b in &mut benches {
        let _ = b.kill9();
    }
    let _ = mock_child.kill9();
    pg.stop_immediate();
    for (_, _, _, gw) in &mut gateways {
        let _ = gw.try_wait().await;
    }
    for b in &mut benches {
        let _ = b.try_wait().await;
    }
    let _ = mock_child.try_wait().await;
    println!(
        "[stress] 现场已回收（runs 目录保留日志：{}）",
        run_root.display()
    );
    Ok(())
}

// ---------- perf（资源基线看护：CPU / 内存） ----------

// 固定场景参数：改动任一常量 = 新场景，需重录基线（场景名同步改）。
const PERF_SCENARIO_NAME: &str = "kvc-shared-64x100k-120s";
const PERF_CONCURRENCY: usize = 64;
/// prompt 长度（bench-client --prompt-* 是字符数；ASCII 字符 == 字节）。
/// 100K 上下文是 LLM 网关的典型长上下文形态。
const PERF_PROMPT_CHARS: usize = 100_000;
const PERF_DURATION_SECS: u64 = 120;
const PERF_MOCK_CHARS: u32 = 64;
/// 预热丢弃窗口：负载起始后头 10s 的桶不计入统计（连接池/认证缓存预热）。
const PERF_WARMUP_DISCARD_SECS: i64 = 10;
/// 测量窗口最少需要的 10s 桶数（不够则判 INVALID，统计无意义）。
const PERF_MIN_BUCKETS: usize = 5;
const PERF_MODEL: &str = "kvc-model";
const PERF_INSTANCE: &str = "gw-perf";
const PERF_MASTER_KEY: &str = "sk-e2e-master";

fn perf_baseline_path() -> PathBuf {
    e2e_root().join("perf-baseline.json")
}

fn release_gateway_bin() -> PathBuf {
    repo_root().join("target/release/boom-gateway")
}

fn release_mock_bin() -> PathBuf {
    repo_root().join("test/mock-backend/target/release/mock-backend")
}

fn release_bench_bin() -> PathBuf {
    repo_root().join("test/bench-client/target/release/bench-client")
}

fn build_release_pkg(manifest: &Path, extra: &[&str], label: &str) -> anyhow::Result<()> {
    let mut c = std::process::Command::new("cargo");
    c.arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(manifest);
    for a in extra {
        c.arg(a);
    }
    let st = c.status()?;
    if !st.success() {
        anyhow::bail!("cargo build --release ({label}) 失败");
    }
    Ok(())
}

/// 资源基线必须用 release 二进制：debug 的 CPU / RSS 不具基线意义。
fn ensure_perf_bins() -> anyhow::Result<()> {
    let gw = release_gateway_bin();
    let mock = release_mock_bin();
    let bench = release_bench_bin();
    if which_cargo() {
        println!("[..] 构建 release 产物（网关 / mock / bench-client）…");
        build_release_pkg(
            &repo_root().join("Cargo.toml"),
            &["--bin", "boom-gateway"],
            "boom-gateway",
        )?;
        build_release_pkg(
            &repo_root().join("test/mock-backend/Cargo.toml"),
            &[],
            "mock-backend",
        )?;
        build_release_pkg(
            &repo_root().join("test/bench-client/Cargo.toml"),
            &[],
            "bench-client",
        )?;
    }
    for (label, p) in [("网关", &gw), ("mock", &mock), ("bench-client", &bench)] {
        anyhow::ensure!(
            p.exists(),
            "release 产物缺失（{label}）: {}（请先编译 release）",
            p.display()
        );
    }
    Ok(())
}

fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn perf_git_info() -> (String, bool) {
    let root = repo_root();
    let sha = std::process::Command::new("git")
        .current_dir(&root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let dirty = std::process::Command::new("git")
        .current_dir(&root)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .ok()
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);
    (sha, dirty)
}

fn perf_machine_info() -> serde_json::Value {
    let os = std::process::Command::new("uname")
        .arg("-srm")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    let cpu_model = if cfg!(target_os = "macos") {
        std::process::Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    } else {
        std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("model name"))
                    .and_then(|l| l.split(':').nth(1))
                    .map(|s| s.trim().to_string())
            })
            .unwrap_or_default()
    };
    let label = if cfg!(target_os = "macos") {
        format!("mac {}", cpu_model.trim_start_matches("Apple ").trim())
    } else {
        format!("linux {cpu_model}").trim().to_string()
    };
    serde_json::json!({ "label": label, "os": os, "cpu_model": cpu_model, "cpu_count": cpu_count })
}

/// 3 部署（kvc 候选集 > 1，亲和路径真活跃）+ kvc_aware 策略。
fn perf_model_list_yaml() -> String {
    r#"- model_name: kvc-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: a
- model_name: kvc-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: b
- model_name: kvc-model
  litellm_params:
    model: openai/gpt-4o-mini
    api_base: {mock_url}
    api_key: sk-e2e-mock
    headers:
      x-e2e-instance: k"#
        .to_string()
}

#[derive(Clone, Copy, Debug)]
struct PerfTolerance {
    rss_pct: f64,
    cpu_mean_pct: f64,
    cpu_peak_pct: f64,
    growth_pp: f64,
    qps_pct: f64,
}

impl Default for PerfTolerance {
    fn default() -> Self {
        Self {
            // RSS 在 2 分钟窗口内受分配器/审计写入影响，同机复测噪声 ~12%；
            // 25% 留出噪声余量，仍能拦住明显劣化（如 +30% 以上）。
            rss_pct: 0.25,
            cpu_mean_pct: 0.30,
            cpu_peak_pct: 0.50,
            growth_pp: 15.0,
            qps_pct: 0.15,
        }
    }
}

fn perf_tolerance_from(b: &serde_json::Value) -> PerfTolerance {
    let d = PerfTolerance::default();
    let f = |k: &str, def: f64| {
        b.get("tolerance")
            .and_then(|t| t.get(k))
            .and_then(|v| v.as_f64())
            .unwrap_or(def)
    };
    PerfTolerance {
        rss_pct: f("rss_pct", d.rss_pct),
        cpu_mean_pct: f("cpu_mean_pct", d.cpu_mean_pct),
        cpu_peak_pct: f("cpu_peak_pct", d.cpu_peak_pct),
        growth_pp: f("growth_pp", d.growth_pp),
        qps_pct: f("qps_pct", d.qps_pct),
    }
}

#[derive(Debug)]
struct PerfMetrics {
    buckets: usize,
    rss_peak_mb: f64,
    rss_mean_mb: f64,
    rss_growth_pct: f64,
    cpu_mean_pct: f64,
    cpu_peak_pct: f64,
    inflight_mean: f64,
    sent: u64,
    ok: u64,
    err_429: u64,
    err_5xx: u64,
    err_4xx: u64,
    err_timeout: u64,
    err_connect: u64,
    err_parse: u64,
    err_stream: u64,
    dropped: u64,
    success_qps: f64,
    actual_qps: f64,
    e2e_p50_ms: f64,
    e2e_p99_ms: f64,
    ttft_p99_ms: f64,
}

fn perf_metrics_from(bench: &serde_json::Value, buckets: usize) -> PerfMetrics {
    let u = |k: &str| bench.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    let pct = |name: &str, k: &str| -> f64 {
        bench
            .get(name)
            .and_then(|p| p.get(k))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as f64
            / 1000.0
    };
    PerfMetrics {
        buckets,
        rss_peak_mb: 0.0,
        rss_mean_mb: 0.0,
        rss_growth_pct: 0.0,
        cpu_mean_pct: 0.0,
        cpu_peak_pct: 0.0,
        inflight_mean: 0.0,
        sent: u("sent"),
        ok: u("ok"),
        err_429: u("err_429"),
        err_5xx: u("err_5xx"),
        err_4xx: u("err_4xx"),
        err_timeout: u("err_timeout"),
        err_connect: u("err_connect"),
        err_parse: u("err_parse"),
        err_stream: u("err_stream"),
        dropped: u("dropped"),
        success_qps: bench
            .get("success_qps")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        actual_qps: bench
            .get("actual_qps")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        e2e_p50_ms: pct("e2e", "p50_us"),
        e2e_p99_ms: pct("e2e", "p99_us"),
        ttft_p99_ms: pct("ttft", "p99_us"),
    }
}

fn perf_apply_bucket_stats(m: &mut PerfMetrics, rows: &[serde_json::Value]) {
    let f = |r: &serde_json::Value, k: &str| r.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
    let rss: Vec<f64> = rows.iter().map(|r| f(r, "rss_bytes") / 1_048_576.0).collect();
    let cpu: Vec<f64> = rows.iter().map(|r| f(r, "cpu_pct")).collect();
    let infl: Vec<f64> = rows.iter().map(|r| f(r, "inflight")).collect();
    let mean = |v: &[f64]| {
        if v.is_empty() {
            0.0
        } else {
            v.iter().sum::<f64>() / v.len() as f64
        }
    };
    let n = rss.len();
    m.buckets = n;
    if n == 0 {
        return;
    }
    m.rss_peak_mb = rss.iter().copied().fold(0.0_f64, f64::max);
    m.rss_mean_mb = mean(&rss);
    let third = (n / 3).max(1);
    let first = mean(&rss[..third.min(n)]);
    let last = mean(&rss[n.saturating_sub(third)..]);
    m.rss_growth_pct = if first > 0.0 {
        (last - first) / first * 100.0
    } else {
        0.0
    };
    m.cpu_mean_pct = mean(&cpu);
    m.cpu_peak_pct = cpu.iter().copied().fold(0.0_f64, f64::max);
    m.inflight_mean = mean(&infl);
}

fn perf_round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn load_baseline_scenario(path: &Path, name: &str) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("scenarios")?.get(name).cloned()
}

fn write_baseline_entry(
    path: &Path,
    name: &str,
    entry: serde_json::Value,
) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut root: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|_| serde_json::json!({ "version": 1, "scenarios": {} }));
    if !root.is_object() {
        root = serde_json::json!({ "version": 1, "scenarios": {} });
    }
    let obj = root.as_object_mut().unwrap();
    obj.entry("version").or_insert(serde_json::json!(1));
    let scenarios = obj
        .entry("scenarios")
        .or_insert_with(|| serde_json::json!({}));
    if !scenarios.is_object() {
        *scenarios = serde_json::json!({});
    }
    scenarios
        .as_object_mut()
        .unwrap()
        .insert(name.to_string(), entry);
    std::fs::write(path, serde_json::to_string_pretty(&root)? + "\n")?;
    Ok(())
}

struct PerfVerdict {
    label: &'static str,
    measured: f64,
    baseline: f64,
    limit: f64,
    unit: &'static str,
    /// true = 越大越好（QPS 下限判定）
    ok: bool,
    direction: &'static str,
}

fn perf_verdicts(m: &PerfMetrics, base: &serde_json::Value, tol: PerfTolerance) -> Vec<PerfVerdict> {
    let b = |k: &str| {
        base.get("metrics")
            .and_then(|x| x.get(k))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
    };
    let mut out = Vec::new();
    // 越高越差（上限判定）
    let upper = |label, measured, baseline, frac, unit| {
        let limit = baseline * (1.0 + frac);
        PerfVerdict {
            label,
            measured,
            baseline,
            limit,
            unit,
            ok: measured <= limit,
            direction: "≤",
        }
    };
    // RSS 均值不计判定：峰值时刻与爬坡速度每次不同，均值噪声远超阈值意义。
    // 看护用峰值（绝对水位）+ 增长（泄漏信号）两条。
    out.push(upper(
        "RSS 峰值",
        m.rss_peak_mb,
        b("rss_peak_mb"),
        tol.rss_pct,
        "MB",
    ));
    // RSS 增长（泄漏信号）：基线 + 绝对百分点
    let g_base = b("rss_growth_pct");
    out.push(PerfVerdict {
        label: "RSS 增长(后1/3 vs 前1/3)",
        measured: m.rss_growth_pct,
        baseline: g_base,
        limit: g_base + tol.growth_pp,
        unit: "%",
        ok: m.rss_growth_pct <= g_base + tol.growth_pp,
        direction: "≤",
    });
    out.push(upper(
        "CPU 均值",
        m.cpu_mean_pct,
        b("cpu_mean_pct"),
        tol.cpu_mean_pct,
        "%",
    ));
    out.push(upper(
        "CPU 峰值",
        m.cpu_peak_pct,
        b("cpu_peak_pct"),
        tol.cpu_peak_pct,
        "%",
    ));
    // QPS 下限：工作量掉下来（说明负载没打满）不算通过
    let q_base = b("success_qps");
    let q_limit = q_base * (1.0 - tol.qps_pct);
    out.push(PerfVerdict {
        label: "成功 QPS",
        measured: m.success_qps,
        baseline: q_base,
        limit: q_limit,
        unit: "req/s",
        ok: m.success_qps >= q_limit,
        direction: "≥",
    });
    out
}

fn perf_invalid_reasons(m: &PerfMetrics, bench_exit: i32, bench_ok: bool, poll_ok: bool) -> Vec<String> {
    let mut r = Vec::new();
    if bench_exit != 0 {
        r.push(format!("bench-client 退出码 {bench_exit}"));
    }
    if !bench_ok {
        r.push("bench-client 报告缺失/不可解析".to_string());
    }
    if !poll_ok {
        r.push("等待 boom_stress_sample 桶落库超时".to_string());
    }
    if m.buckets < PERF_MIN_BUCKETS {
        r.push(format!(
            "测量窗口桶数不足（{} < {}）",
            m.buckets, PERF_MIN_BUCKETS
        ));
    }
    if m.ok == 0 {
        r.push("无成功请求（ok=0）".to_string());
    }
    let errs = m.err_429
        + m.err_5xx
        + m.err_4xx
        + m.err_timeout
        + m.err_connect
        + m.err_parse
        + m.err_stream;
    if errs > 0 {
        r.push(format!(
            "存在错误请求：429={} 5xx={} 4xx={} timeout={} connect={} parse={} stream={}",
            m.err_429, m.err_5xx, m.err_4xx, m.err_timeout, m.err_connect, m.err_parse, m.err_stream
        ));
    }
    if m.dropped > 0 {
        r.push(format!("bench dropped={}（聚合器提前退出）", m.dropped));
    }
    if m.inflight_mean < 1.0 {
        r.push(format!(
            "网关 inflight 均值 {:.2}（负载未落入网关）",
            m.inflight_mean
        ));
    }
    if !(m.success_qps > 0.0) {
        r.push("success_qps <= 0".to_string());
    }
    r
}

fn perf_write_report(
    path: &Path,
    header: &str,
    m: &PerfMetrics,
    verdicts: &[PerfVerdict],
    invalid: &[String],
    rows: &[serde_json::Value],
) {
    let mut md = String::new();
    md.push_str(&format!("# 性能基线报告\n\n{header}\n\n"));
    md.push_str("## 指标\n\n");
    md.push_str("| 指标 | 实测 | 基线 | 阈值 | 判定 |\n|---|---|---|---|---|\n");
    for v in verdicts {
        md.push_str(&format!(
            "| {} ({}) | {:.2} | {:.2} | {} {:.2} | {} |\n",
            v.label,
            v.unit,
            v.measured,
            v.baseline,
            v.direction,
            v.limit,
            if v.ok { "PASS" } else { "FAIL" }
        ));
    }
    md.push_str("\n## 负载与资源明细\n\n");
    md.push_str(&format!(
        "- 桶数: {}\n- RSS 峰值: {:.2} MB / 均值: {:.2} MB / 增长: {:.2}%\n- CPU 峰值: {:.2}% / 均值: {:.2}%\n- inflight 均值: {:.2}\n- sent={} ok={} actual_qps={:.1} success_qps={:.2}\n- e2e p50={:.1}ms p99={:.1}ms, ttft p99={:.1}ms\n",
        m.buckets,
        m.rss_peak_mb,
        m.rss_mean_mb,
        m.rss_growth_pct,
        m.cpu_peak_pct,
        m.cpu_mean_pct,
        m.inflight_mean,
        m.sent,
        m.ok,
        m.actual_qps,
        m.success_qps,
        m.e2e_p50_ms,
        m.e2e_p99_ms,
        m.ttft_p99_ms
    ));
    if !rows.is_empty() {
        md.push_str("\n## 逐桶（10s MAX）\n\n| ts_secs | CPU % | RSS MB | inflight |\n|---|---|---|---|\n");
        for r in rows {
            let g = |k: &str| r.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
            md.push_str(&format!(
                "| {} | {:.1} | {:.1} | {} |\n",
                r.get("ts_secs").and_then(|v| v.as_i64()).unwrap_or(0),
                g("cpu_pct"),
                g("rss_bytes") / 1_048_576.0,
                r.get("inflight").and_then(|v| v.as_i64()).unwrap_or(0)
            ));
        }
    }
    if !invalid.is_empty() {
        md.push_str("\n## INVALID 原因\n\n");
        for x in invalid {
            md.push_str(&format!("- {x}\n"));
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, md);
}

async fn perf(save_baseline: bool) -> anyhow::Result<()> {
    ensure_perf_bins()?;

    let params = e2e_envs::EnvParams {
        gateway_bin: release_gateway_bin(),
        mock_bin: release_mock_bin(),
        master_key: PERF_MASTER_KEY.to_string(),
        model_name: PERF_MODEL.to_string(),
        instances: vec![e2e_envs::InstanceSpec {
            name: PERF_INSTANCE,
            instance_id: PERF_INSTANCE,
        }],
        decision_base_shared: false,
        boot_mode: e2e_envs::BootMode::Sequential,
        mock_min_chars: PERF_MOCK_CHARS,
        mock_max_chars: PERF_MOCK_CHARS,
        model_list_yaml: Some(perf_model_list_yaml()),
        rollback_targets_yaml: None,
        schedule_policy: Some("kvc_aware".to_string()),
        rate_limit_disabled: true,
        health_check_yaml: None,
        prompt_log_dir: None,
    };
    println!("[perf] 起环境（PG + mock + release 网关）…");
    let env = e2e_envs::start_env(&e2e_root(), &params).await?;
    let base_url = env.gateways[0].base_url.clone();
    let run_root = env.root.clone();
    let bench_report = run_root.join("bench-perf.json");
    let bench_log = run_root.join("logs").join("bench-perf.log");
    println!("[perf] 运行目录: {}", run_root.display());

    let load_start = now_epoch_secs();
    let bench_args: Vec<String> = vec![
        "--target".into(),
        base_url,
        "--format".into(),
        "openai".into(),
        "--keys".into(),
        PERF_MASTER_KEY.into(),
        "--model".into(),
        PERF_MODEL.into(),
        "--mode".into(),
        format!("concurrent={PERF_CONCURRENCY}"),
        "--prompt-min".into(),
        PERF_PROMPT_CHARS.to_string(),
        "--prompt-max".into(),
        PERF_PROMPT_CHARS.to_string(),
        "--stream".into(),
        "false".into(),
        "--shared-prefix".into(),
        "--duration".into(),
        format!("{PERF_DURATION_SECS}s"),
        "--report".into(),
        bench_report.to_string_lossy().into_owned(),
    ];
    let arg_refs: Vec<&str> = bench_args.iter().map(|s| s.as_str()).collect();
    println!(
        "[perf] 固定负载：concurrent={PERF_CONCURRENCY} × {PERF_PROMPT_CHARS} 字符 × {PERF_DURATION_SECS}s（shared-prefix, 非流式）"
    );
    let mut bench = e2e_tools::ManagedChild::spawn(
        "bench-perf",
        release_bench_bin().to_str().unwrap(),
        &arg_refs,
        &bench_log,
        &[],
    )?;
    let bench_exit = match tokio::time::timeout(
        std::time::Duration::from_secs(PERF_DURATION_SECS + 90),
        bench.wait(),
    )
    .await
    {
        Ok(res) => res.unwrap_or(-1),
        Err(_) => {
            let _ = bench.kill9();
            println!("[perf] bench-client 超时，已终止");
            -1
        }
    };
    let load_end = now_epoch_secs();
    println!("[perf] 负载结束（exit={bench_exit}），等待测量窗口桶落库…");

    // 等测量窗口末尾的 10s 桶落库（桶墙钟对齐，ts_secs 为桶起点）
    let db = env.db.clone();
    let poll_res = e2e_tools::poll::poll_until(
        std::time::Duration::from_secs(45),
        std::time::Duration::from_secs(1),
        move || {
            let db = db.clone();
            Box::pin(async move {
                let v = db
                    .scalar_opt(
                        "SELECT COUNT(*) FROM boom_stress_sample WHERE instance_id=$1 AND ts_secs >= $2",
                        &[
                            e2e_tools::Bind::S(PERF_INSTANCE.to_string()),
                            e2e_tools::Bind::I(load_end),
                        ],
                    )
                    .await?;
                let n = v.and_then(|x| x.as_i64()).unwrap_or(0);
                Ok(if n > 0 { Some(()) } else { None })
            })
        },
    )
    .await;
    let poll_ok = poll_res.is_ok();

    let rows = if poll_ok {
        env.db
            .rows(
                "SELECT ts_secs, cpu_pct, rss_bytes, inflight FROM boom_stress_sample \
                 WHERE instance_id=$1 AND ts_secs >= $2 AND ts_secs <= $3 ORDER BY ts_secs ASC",
                &[
                    e2e_tools::Bind::S(PERF_INSTANCE.to_string()),
                    e2e_tools::Bind::I(load_start + PERF_WARMUP_DISCARD_SECS),
                    e2e_tools::Bind::I(load_end),
                ],
            )
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let bench_json: Option<serde_json::Value> = std::fs::read_to_string(&bench_report)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());

    env.teardown().await;

    let bench_ok = bench_json.is_some();
    let mut metrics = perf_metrics_from(
        bench_json
            .as_ref()
            .unwrap_or(&serde_json::Value::Null),
        0,
    );
    perf_apply_bucket_stats(&mut metrics, &rows);
    let invalid = perf_invalid_reasons(&metrics, bench_exit, bench_ok, poll_ok);

    let (git_sha, git_dirty) = perf_git_info();
    let machine = perf_machine_info();
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let baseline_path = perf_baseline_path();
    let ts = now_epoch_secs();
    let report_path = e2e_root()
        .join("reports")
        .join(format!("perf-{ts}.md"));
    let header = format!(
        "- 时间: {now_iso}\n- 场景: {PERF_SCENARIO_NAME}\n- git: {git_sha}{}\n- 机器: {}\n",
        if git_dirty { " (dirty)" } else { "" },
        machine
    );

    // 录基线（--save-baseline）：先要求本次测量有效
    if save_baseline {
        if !invalid.is_empty() {
            perf_write_report(&report_path, &header, &metrics, &[], &invalid, &rows);
            anyhow::bail!("本次测量无效，不写基线: {}", invalid.join("; "));
        }
        let tol = load_baseline_scenario(&baseline_path, PERF_SCENARIO_NAME)
            .map(|b| perf_tolerance_from(&b))
            .unwrap_or_default();
        if git_dirty {
            println!("[perf] 警告：工作区有未提交改动，基线基于脏树录制（git_dirty=true）");
        }
        let entry = serde_json::json!({
            "recorded_at": now_iso,
            "git_sha": git_sha,
            "git_dirty": git_dirty,
            "machine": machine,
            "scenario": {
                "concurrency": PERF_CONCURRENCY,
                "prompt_chars": PERF_PROMPT_CHARS,
                "duration_secs": PERF_DURATION_SECS,
                "shared_prefix": true,
                "stream": false,
                "mock_chars": PERF_MOCK_CHARS,
                "schedule_policy": "kvc_aware",
                "deployments": 3,
            },
            "metrics": {
                "rss_peak_mb": perf_round2(metrics.rss_peak_mb),
                "rss_mean_mb": perf_round2(metrics.rss_mean_mb),
                "rss_growth_pct": perf_round2(metrics.rss_growth_pct),
                "cpu_mean_pct": perf_round2(metrics.cpu_mean_pct),
                "cpu_peak_pct": perf_round2(metrics.cpu_peak_pct),
                "success_qps": perf_round2(metrics.success_qps),
                "e2e_p99_ms": perf_round2(metrics.e2e_p99_ms),
            },
            "tolerance": {
                "rss_pct": tol.rss_pct,
                "cpu_mean_pct": tol.cpu_mean_pct,
                "cpu_peak_pct": tol.cpu_peak_pct,
                "growth_pp": tol.growth_pp,
                "qps_pct": tol.qps_pct,
            },
        });
        write_baseline_entry(&baseline_path, PERF_SCENARIO_NAME, entry)?;
        perf_write_report(&report_path, &header, &metrics, &[], &[], &rows);
        println!("[perf] 基线已写入 {}", baseline_path.display());
        println!("[perf] 报告: {}", report_path.display());
        return Ok(());
    }

    // 校验模式：读基线比对
    let Some(baseline) = load_baseline_scenario(&baseline_path, PERF_SCENARIO_NAME) else {
        perf_write_report(&report_path, &header, &metrics, &[], &invalid, &rows);
        anyhow::bail!(
            "缺少基线（{} 无场景 {PERF_SCENARIO_NAME}）；首次请先跑 `e2e-runner perf --save-baseline`",
            baseline_path.display()
        );
    };
    if baseline.get("machine") != Some(&machine) {
        println!(
            "[perf] 警告：当前机器与基线记录不一致（基线 {} / 当前 {}）——跨机 CPU 不可直接比，结论以同机复测为准",
            baseline.get("machine").unwrap_or(&serde_json::Value::Null),
            machine
        );
    }
    let tol = perf_tolerance_from(&baseline);
    let verdicts = perf_verdicts(&metrics, &baseline, tol);
    perf_write_report(&report_path, &header, &metrics, &verdicts, &invalid, &rows);

    println!();
    println!("场景: {PERF_SCENARIO_NAME}");
    println!("机器: {}", machine);
    println!(
        "git : {git_sha}{}",
        if git_dirty { " (dirty)" } else { "" }
    );
    println!("报告: {}", report_path.display());
    println!();
    println!("{:<24} {:>10} {:>10} {:>12}  {}", "指标", "实测", "基线", "阈值", "判定");
    for v in &verdicts {
        println!(
            "{:<24} {:>10.2} {:>10.2} {:>10} {:.2}  {}",
            format!("{} ({})", v.label, v.unit),
            v.measured,
            v.baseline,
            v.direction,
            v.limit,
            if v.ok { "PASS" } else { "FAIL" }
        );
    }
    println!(
        "负载明细: buckets={} sent={} ok={} success_qps={:.2} inflight_mean={:.2} e2e_p99={:.1}ms",
        metrics.buckets,
        metrics.sent,
        metrics.ok,
        metrics.success_qps,
        metrics.inflight_mean,
        metrics.e2e_p99_ms
    );

    if !invalid.is_empty() {
        anyhow::bail!("perf 无效（{}）: {}", invalid.len(), invalid.join("; "));
    }
    let failed: Vec<&PerfVerdict> = verdicts.iter().filter(|v| !v.ok).collect();
    if !failed.is_empty() {
        let names: Vec<String> = failed.iter().map(|v| format!("{}", v.label)).collect();
        anyhow::bail!("性能基线回归：{} 项超阈值（{}）", failed.len(), names.join("、"));
    }
    println!("perf PASS：全部指标在基线容差内");
    Ok(())
}

// ---------- rollback matrix（回退链场景矩阵压测） ----------

fn parse_stress_duration(s: &str) -> anyhow::Result<u64> {
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let n: u64 = num.parse().map_err(|_| anyhow::anyhow!("bad duration: {s}"))?;
    Ok(match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => anyhow::bail!("duration unit must be s/m/h: {s}"),
    })
}

/// 矩阵模式注入网关的健康检查节：探测打 /v1/models（mock 的 /health 在
/// 根路径、api_base 带 /v1 前缀打不到——坑），阈值与间隔调小加速剧情。
const HEALTH_CHECK_YAML: &str = "auto_offline_enabled: true\nauto_recovery_enabled: true\npath: /models\nfailure_threshold: 3\nrecovery_threshold: 2\noffline_check_interval_secs: 5\nrecovery_check_interval_secs: 5\nrequest_failure_auto_offline_enabled: true\nrequest_failure_threshold: 3";

/// 相位内时间线动作：`(偏移秒, 动作, 参数)`。动作：inject=<实例>（500 注入
/// 该实例所在 mock）、clear=<实例>、kill_mock=<c|hung>、start_mock=<c|hung>。
struct RbPhase {
    name: &'static str,
    model: &'static str,
    /// 相位全程生效的 500 注入实例
    inject: &'static [&'static str],
    /// 相位内时间线动作（偏移秒, 动作, 参数）
    timeline: &'static [(u64, &'static str, &'static str)],
    expect: &'static str,
}

/// 默认单相位基准时长（秒），用于短 `--phase-duration` 下按比例缩放时间线偏移。
const DEFAULT_PHASE_SECS: u64 = 75;

/// 按当前单相位时长缩放时间线偏移：>= 默认 75s 时原样保留；更短时按比例缩放并
/// 钳制在 `[1, phase_secs - 1]`，避免压测结束后仍在等待超时或动作倒挂。
fn scale_timeline_offset(off_secs: u64, phase_secs: u64) -> u64 {
    if phase_secs == 0 {
        return 0;
    }
    if phase_secs >= DEFAULT_PHASE_SECS {
        return off_secs.min(phase_secs.saturating_sub(1));
    }
    let scaled = (off_secs.saturating_mul(phase_secs) + DEFAULT_PHASE_SECS / 2) / DEFAULT_PHASE_SECS;
    scaled.clamp(1, phase_secs.saturating_sub(1).max(1))
}

/// 8 相位 × 75s ≈ 10 分钟：错误型（S1-S5，实例活着报错）+ 下线型（S6-S8）。
const RB_PHASES: &[RbPhase] = &[
    RbPhase { name: "S1-baseline", model: "kvc-model", inject: &[], timeline: &[], expect: "零触发全 200" },
    RbPhase { name: "S2-stage1-rescue", model: "kvc-model", inject: &["a"], timeline: &[], expect: "~50% 触发 s1 救回全 200（tie 交替）" },
    RbPhase { name: "S3-stage2-rescue", model: "rb-a", inject: &["c"], timeline: &[], expect: "~100% 触发 s2 跨模型救回全 200" },
    RbPhase { name: "S4-pool-dead", model: "kvc-model", inject: &["a", "b", "k"], timeline: &[], expect: "stage1 重试亦失败，无 s2 目标 → 全 5xx" },
    RbPhase { name: "S5-all-dead", model: "rb-a", inject: &["c", "d1", "d2"], timeline: &[], expect: "两级全灭 → 全 5xx（s2_error）" },
    // ── 下线型故障 ──
    RbPhase { name: "S6-offline-rescue-recover", model: "rb-a", inject: &[], timeline: &[(15, "kill_mock", "c"), (50, "start_mock", "c")], expect: "15s kill 专用 mock：连接拒绝 s2 救回+探测摘除；50s 重启：探测恢复流量回归" },
    RbPhase { name: "S7-hung-timeout-offline", model: "rb-a2", inject: &[], timeline: &[], expect: "常挂 mock：每次等满 3s 超时后由 s2 跨模型救回（p50 ~3s 台阶；/models 探测仍 200 且救回不计请求失败，见 RB-013/014）" },
    RbPhase { name: "S8-auth-offline-sawtooth", model: "kvc-model", inject: &[], timeline: &[(15, "inject401", "a"), (50, "clear", "a")], expect: "401 注入（鉴权故障）：15s 注入→stage1 救回全 200，50s 清注（救回路径当前不计请求失败摘除，见 RB-013）" },
];

#[derive(Default, Clone, Copy)]
struct RbStats {
    triggers: i64,
    s1_success: i64,
    s1_error: i64,
    s1_no_candidate: i64,
    s2_selected: i64,
    s2_success: i64,
    s2_error: i64,
}

async fn rb_stats(admin: &e2e_tools::AdminClient) -> anyhow::Result<RbStats> {
    let (_, v) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
    let g = |k: &str| v.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
    Ok(RbStats {
        triggers: g("triggers"),
        s1_success: g("s1_success"),
        s1_error: g("s1_error"),
        s1_no_candidate: g("s1_no_candidate"),
        s2_selected: g("s2_selected"),
        s2_success: g("s2_success"),
        s2_error: g("s2_error"),
    })
}

/// 等待 bench 进程自然退出（限时 phase + 90s，超时 kill9）
async fn wait_bench(child: &mut e2e_tools::ManagedChild, secs: u64) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs + 90);
    while tokio::time::Instant::now() < deadline {
        if child.try_wait().await?.is_some() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let _ = child.kill9();
    anyhow::bail!("bench exceeded phase window")
}

/// 实例标签 → 所在 mock 的 base URL（a/b/d=主 mock，c=mock-c，e=mock-hung）
fn mock_base_for(inst: &str, main: &str, mock_c: &str, hung: &str) -> String {
    match inst {
        "c" => mock_c.to_string(),
        "e" => hung.to_string(),
        _ => main.to_string(),
    }
}

/// 等待专用 mock 真正监听端口且进程存活（捕获 `EADDRINUSE` 导致 spawn 后秒退的假启动）。
async fn wait_mock_ready(
    child: &mut e2e_tools::ManagedChild,
    bind: &str,
    timeout: std::time::Duration,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if let Some(code) = child.try_wait().await? {
            anyhow::bail!("mock exited early with code {code} on {bind}");
        }
        if tokio::net::TcpStream::connect(bind).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("mock did not become ready on {bind} within {timeout:?}")
}

/// 重启专用 mock（同端口重绑，带真实就绪校验重试：kill 后 socket 释放有竞态，
/// 仅判 `spawn()` 错误无法捕获子进程启动后 `EADDRINUSE` 退出）。
async fn restart_mock(
    child: &std::sync::Arc<tokio::sync::Mutex<e2e_tools::ManagedChild>>,
    log: &Path,
    bind: &str,
    mock_bin: &str,
    extra_args: &[&str],
) -> anyhow::Result<()> {
    let mut guard = child.lock().await;
    let _ = guard.kill9();
    let _ = guard.try_wait().await;
    let mut args = vec!["--bind", bind, "--min-chars", "64", "--max-chars", "64"];
    args.extend_from_slice(extra_args);
    for attempt in 0..5 {
        match e2e_tools::ManagedChild::spawn("mock-restart", mock_bin, &args, log, &[]) {
            Ok(mut c) => {
                match wait_mock_ready(&mut c, bind, std::time::Duration::from_secs(3)).await {
                    Ok(()) => {
                        *guard = c;
                        return Ok(());
                    }
                    Err(e) => {
                        let _ = c.kill9();
                        let _ = c.try_wait().await;
                        eprintln!(
                            "[rb-matrix] mock rebind not ready (attempt {attempt}): {e}, retry in 1s"
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
            Err(e) => {
                eprintln!("[rb-matrix] mock spawn failed (attempt {attempt}): {e}, retry in 1s");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
    anyhow::bail!("mock rebind failed after retries: {bind}")
}

/// 清理矩阵 seed 写入的部署与回退目标并 bump routing（成功/失败退出均调用）。
fn cleanup_rb_seed(pg: &e2e_envs::postgres::PostgresInstance, run_root: &Path) {
    let cleanup_sql = r#"DELETE FROM boom_model_rollback_target WHERE model_name IN ('rb-a','rb-a2');
DELETE FROM boom_model_deployment WHERE model_name IN ('rb-a','rb-b','rb-a2');
INSERT INTO boom_config_revision (category, revision) VALUES ('routing', 1) ON CONFLICT (category) DO UPDATE SET revision = boom_config_revision.revision + 1;"#;
    let cleanup_path = run_root.join("configs").join("rb-cleanup.sql");
    if let Err(e) = std::fs::write(&cleanup_path, cleanup_sql)
        .map_err(anyhow::Error::from)
        .and_then(|()| pg.psql_file(&cleanup_path))
    {
        eprintln!("[rb-matrix] cleanup_rb_seed 失败: {e}");
    } else {
        println!("[rb-matrix] rb seed 已清理（部署/目标行删除 + routing bump）");
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_rollback_matrix(
    cmd: &StressArgs,
    run_root: &Path,
    pg: &e2e_envs::postgres::PostgresInstance,
    mock_port: u16,
    gw_port: u16,
    gw_old_port: u16,
    master_key: &str,
    mock_bin: &Path,
) -> anyhow::Result<()> {
    let mock_bin_str = mock_bin.to_str().unwrap_or("mock-backend");
    let main_mock = format!("http://127.0.0.1:{mock_port}");

    // 0. 两个专用 mock：mock-c（rb-a 的后端，可 kill/重启=真下线）、
    //    mock-hung（常挂 60s TTFT，rb-a2 的后端）。
    let mc_port = e2e_envs::ports::alloc_tcp();
    let mh_port = e2e_envs::ports::alloc_tcp();
    let mc_bind = format!("127.0.0.1:{mc_port}");
    let mh_bind = format!("127.0.0.1:{mh_port}");
    let mc_log = run_root.join("logs").join("mock-c.log");
    let mh_log = run_root.join("logs").join("mock-hung.log");
    let mut mc_child = e2e_tools::ManagedChild::spawn(
        "mock-c",
        mock_bin_str,
        &["--bind", &mc_bind, "--min-chars", "64", "--max-chars", "64"],
        &mc_log,
        &[],
    )?;
    wait_mock_ready(&mut mc_child, &mc_bind, std::time::Duration::from_secs(5)).await?;
    let mock_c: std::sync::Arc<tokio::sync::Mutex<e2e_tools::ManagedChild>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(mc_child));

    let mut mh_child = e2e_tools::ManagedChild::spawn(
        "mock-hung",
        mock_bin_str,
        &[
            "--bind",
            &mh_bind,
            "--min-chars",
            "64",
            "--max-chars",
            "64",
            "--ttft-ms",
            "60000",
            "--response-delay-ms",
            "60000",
        ],
        &mh_log,
        &[],
    )?;
    wait_mock_ready(&mut mh_child, &mh_bind, std::time::Duration::from_secs(5)).await?;
    let mock_hung: std::sync::Arc<tokio::sync::Mutex<e2e_tools::ManagedChild>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(mh_child));

    let mock_c_base = format!("http://{mc_bind}");
    let hung_base = format!("http://{mh_bind}");
    println!("[rb-matrix] 专用 mock：mock-c={mock_c_base}（rb-a 后端，可 kill）、mock-hung={hung_base}（常挂 60s）");

    // 1. seed（2026-12-15 rb-b 多实例化：cross 跳 trie 查询发生——单部署目标池
//    单候选短路 kv_input_blocks=0/0，kvc+rollback-cross 行 Trie-Hit 恒空）：
//    rb-a→mock-c(实例c 单，保 S3 落穿剧本)、rb-b→主mock(实例d1/d2 双)、
//    rb-a2→mock-hung(实例e, timeout=3s)
    //    + 回退目标 rb-a→rb-b、rb-a2→rb-b + bump routing
    let sql = format!(
        r#"INSERT INTO boom_model_deployment (id, enabled, auto_disabled, model_name, litellm_model, api_key, api_base, headers, deployment_id, source, visibility)
SELECT gen_random_uuid(), true, false, 'rb-a', litellm_model, api_key, '{mock_c_base}/v1', '{{"x-e2e-instance":"c"}}'::jsonb, gen_random_uuid(), 'db', visibility
FROM boom_model_deployment WHERE model_name='kvc-model' LIMIT 1;
INSERT INTO boom_model_deployment (id, enabled, auto_disabled, model_name, litellm_model, api_key, api_base, headers, deployment_id, source, visibility)
SELECT gen_random_uuid(), true, false, 'rb-b', litellm_model, api_key, '{main_mock}/v1', '{{"x-e2e-instance":"d1"}}'::jsonb, gen_random_uuid(), 'db', visibility
FROM boom_model_deployment WHERE model_name='kvc-model' LIMIT 1;
INSERT INTO boom_model_deployment (id, enabled, auto_disabled, model_name, litellm_model, api_key, api_base, headers, deployment_id, source, visibility)
SELECT gen_random_uuid(), true, false, 'rb-b', litellm_model, api_key, '{main_mock}/v1', '{{"x-e2e-instance":"d2"}}'::jsonb, gen_random_uuid(), 'db', visibility
FROM boom_model_deployment WHERE model_name='kvc-model' LIMIT 1;
INSERT INTO boom_model_deployment (id, enabled, auto_disabled, model_name, litellm_model, api_key, api_base, headers, timeout, deployment_id, source, visibility)
SELECT gen_random_uuid(), true, false, 'rb-a2', litellm_model, api_key, '{hung_base}/v1', '{{"x-e2e-instance":"e"}}'::jsonb, 3, gen_random_uuid(), 'db', visibility
FROM boom_model_deployment WHERE model_name='kvc-model' LIMIT 1;
INSERT INTO boom_model_rollback_target (model_name, target_model, priority) VALUES ('rb-a','rb-b',1), ('rb-a2','rb-b',1) ON CONFLICT DO NOTHING;
INSERT INTO boom_config_revision (category, revision) VALUES ('routing', 1) ON CONFLICT (category) DO UPDATE SET revision = boom_config_revision.revision + 1;
"#
    );
    let seed_path = run_root.join("configs").join("rb-seed.sql");
    std::fs::write(&seed_path, &sql)?;
    pg.psql_file(&seed_path)?;
    println!("[rb-matrix] rb-a/rb-b/rb-a2 + 回退目标已 seed，routing 已 bump");

    let run_res = run_rollback_matrix_phases(
        cmd,
        run_root,
        gw_port,
        gw_old_port,
        master_key,
        mock_bin_str,
        &main_mock,
        &mock_c_base,
        &hung_base,
        &mc_log,
        &mh_log,
        &mock_c,
        &mock_hung,
    )
    .await;

    // 无论矩阵成功或中途出错均清理专用 mock 与 rb seed 行，防止保留环境中健康探测对死端口持续告警。
    {
        let mut g = mock_hung.lock().await;
        let _ = g.kill9();
        let _ = g.try_wait().await;
    }
    {
        let mut g = mock_c.lock().await;
        let _ = g.kill9();
        let _ = g.try_wait().await;
    }
    cleanup_rb_seed(pg, run_root);

    run_res
}

#[allow(clippy::too_many_arguments)]
async fn run_rollback_matrix_phases(
    cmd: &StressArgs,
    run_root: &Path,
    gw_port: u16,
    gw_old_port: u16,
    master_key: &str,
    mock_bin_str: &str,
    main_mock: &str,
    mock_c_base: &str,
    hung_base: &str,
    mc_log: &Path,
    mh_log: &Path,
    mock_c: &std::sync::Arc<tokio::sync::Mutex<e2e_tools::ManagedChild>>,
    mock_hung: &std::sync::Arc<tokio::sync::Mutex<e2e_tools::ManagedChild>>,
) -> anyhow::Result<()> {
    let admin = e2e_tools::AdminClient::login(&format!("http://127.0.0.1:{gw_port}"), master_key).await?;
    // 红线 3：poll 对账直到三个模型在网关的模型列表可见（watcher 5s 轮询
    // + 对账耗时；超时 = 3×interval + 余量 = 20s），不做固定 sleep 赌 SLA。
    let want: Vec<String> = ["rb-a", "rb-b", "rb-a2"].iter().map(|s| s.to_string()).collect();
    let admin_probe = admin.clone();
    e2e_tools::poll::poll_until(
        std::time::Duration::from_secs(20),
        std::time::Duration::from_millis(500),
        move || {
            let admin = admin_probe.clone();
            let want = want.clone();
            Box::pin(async move {
                // 响应是 {"models": [...]} 包裹对象（非顶层数组）。
                let (_, v) = admin.get_json("/dashboard/api/admin/models").await?;
                let names: Vec<String> = v
                    .get("models")
                    .and_then(|m| m.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|m| m.get("model_name").and_then(|x| x.as_str()))
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let ok = want.iter().all(|w| names.contains(w));
                Ok(ok.then_some(names))
            })
        },
    )
    .await?;
    println!("[rb-matrix] 模型对账完成（rb-a/rb-b/rb-a2 已在路由视图）");
    let phase_secs = parse_stress_duration(&cmd.phase_duration)?;
    let bench_bin = cmd.bench.to_str().unwrap_or("bench-client");

    let mut report = String::from("| 相位 | 模型 | sent | ok | 5xx | QPS | p50ms | p99ms | Δtrig | Δs1ok | Δs2ok | Δs1err | Δs2err | 预期 |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n");
    println!("[rb-matrix] 开始：{} 相位 × {}（合计 ~{} 分钟）{}", RB_PHASES.len(), cmd.phase_duration, (RB_PHASES.len() as u64) * phase_secs / 60,
        if cmd.mirror_load { "【镜像负载开启：old 侧同步打 kvc-model 正常流】" } else { "" });

    for phase in RB_PHASES {
        let pre = rb_stats(&admin).await?;
        // 相位全程注入
        for inst in phase.inject {
            let base = mock_base_for(inst, main_mock, mock_c_base, hung_base);
            e2e_tools::AdminClient::inject_fail(&base, inst, 1_000_000, 500, "rb-matrix-500").await?;
        }
        // 时间线动作执行器（短 phase_duration 自动按比例缩放；按 arg 精确路由 mock_c / mock_hung）
        let timeline_handles: Vec<_> = phase.timeline.iter().map(|(off, action, arg)| {
            let off = scale_timeline_offset(*off, phase_secs);
            let action = *action;
            let arg = *arg;
            let main_mock = main_mock.to_string();
            let mock_c_base = mock_c_base.to_string();
            let hung_base = hung_base.to_string();
            let mc_log = mc_log.to_path_buf();
            let mh_log = mh_log.to_path_buf();
            let mock_c_ref = mock_c.clone();
            let mock_hung_ref = mock_hung.clone();
            let mock_bin_str = mock_bin_str.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(off)).await;
                match action {
                    "inject" => {
                        let base = mock_base_for(arg, &main_mock, &mock_c_base, &hung_base);
                        let _ = e2e_tools::AdminClient::inject_fail(&base, arg, 1_000_000, 500, "rb-timeline-500").await;
                    }
                    "inject401" => {
                        let base = mock_base_for(arg, &main_mock, &mock_c_base, &hung_base);
                        let _ = e2e_tools::AdminClient::inject_fail(&base, arg, 1_000_000, 401, "{\"error\":{\"code\":\"authentication_error\",\"message\":\"rb-matrix injected 401\"}}").await;
                    }
                    "clear" => {
                        let base = mock_base_for(arg, &main_mock, &mock_c_base, &hung_base);
                        let _ = e2e_tools::AdminClient::inject_fail(&base, arg, 0, 500, "").await;
                    }
                    "kill_mock" => {
                        let target = if arg == "hung" { &mock_hung_ref } else { &mock_c_ref };
                        let mut g = target.lock().await;
                        let _ = g.kill9();
                        let _ = g.try_wait().await;
                    }
                    "start_mock" => {
                        if arg == "hung" {
                            let bind = format!("127.0.0.1:{}", hung_base.rsplit(':').next().unwrap_or("0"));
                            let _ = restart_mock(&mock_hung_ref, &mh_log, &bind, &mock_bin_str, &["--ttft-ms", "60000", "--response-delay-ms", "60000"]).await;
                        } else {
                            let bind = format!("127.0.0.1:{}", mock_c_base.rsplit(':').next().unwrap_or("0"));
                            let _ = restart_mock(&mock_c_ref, &mc_log, &bind, &mock_bin_str, &[]).await;
                        }
                    }
                    _ => {}
                }
            })
        }).collect();

        let report_path = run_root.join(format!("bench-{}.json", phase.name));
        let mut args = vec![
            "--target".to_string(), format!("http://127.0.0.1:{gw_port}"),
            "--format".to_string(), "openai".to_string(),
            "--keys".to_string(), e2e_envs::fixture::KEY_MAIN.to_string(),
            "--model".to_string(), phase.model.to_string(),
            "--mode".to_string(), format!("concurrent={}", cmd.concurrency),
            "--prompt-min".to_string(), cmd.prompt_bytes.to_string(),
            "--prompt-max".to_string(), cmd.prompt_bytes.to_string(),
            "--stream".to_string(), "false".to_string(),
            "--request-timeout-secs".to_string(), "30".to_string(),
            "--duration".to_string(), cmd.phase_duration.clone(),
            "--report".to_string(), report_path.to_string_lossy().to_string(),
        ];
        if cmd.shared_prefix {
            args.push("--shared-prefix".to_string());
        }
        let arg_refs: Vec<&str> = args.iter().map(|a| a.as_str()).collect();
        let log = run_root.join("logs").join(format!("bench-{}.log", phase.name));
        let mut child = e2e_tools::ManagedChild::spawn(phase.name, bench_bin, &arg_refs, &log, &[])?;

        // ── 镜像负载（--mirror-load）：old 侧同形态 bench，指向 kvc-model
        // （正常池——注入只在 new 侧相位模型上生效）。同起同收，双网关
        // 每相位同时承压；报告侧标记 mirror 行。
        let mirror_child = if cmd.mirror_load {
            let mirror_report = run_root.join(format!("bench-{}-mirror-old.json", phase.name));
            let mut margs = vec![
                "--target".to_string(), format!("http://127.0.0.1:{gw_old_port}"),
                "--format".to_string(), "openai".to_string(),
                "--keys".to_string(), e2e_envs::fixture::KEY_MAIN.to_string(),
                "--model".to_string(), "kvc-model".to_string(),
                "--mode".to_string(), format!("concurrent={}", cmd.concurrency),
                "--prompt-min".to_string(), cmd.prompt_bytes.to_string(),
                "--prompt-max".to_string(), cmd.prompt_bytes.to_string(),
                "--stream".to_string(), "false".to_string(),
                "--request-timeout-secs".to_string(), "30".to_string(),
                "--duration".to_string(), cmd.phase_duration.clone(),
                "--report".to_string(), mirror_report.to_string_lossy().to_string(),
            ];
            if cmd.shared_prefix {
                margs.push("--shared-prefix".to_string());
            }
            let mrefs: Vec<&str> = margs.iter().map(|a| a.as_str()).collect();
            let mlog = run_root.join("logs").join(format!("bench-{}-mirror-old.log", phase.name));
            Some(e2e_tools::ManagedChild::spawn(
                &format!("{}-mirror-old", phase.name),
                bench_bin,
                &mrefs,
                &mlog,
                &[],
            )?)
        } else {
            None
        };

        let bench_res = wait_bench(&mut child, phase_secs).await;
        if let Some(mut mc) = mirror_child {
            // 同窗口收尾（bench 自身 duration 对齐；额外等待容忍收尾差异）
            let _ = wait_bench(&mut mc, 10).await;
        }
        for h in timeline_handles {
            let _ = h.await;
        }
        // 相位收尾清注：覆盖静态 inject 与 timeline 内注入过的全部实例。
        for inst in phase.inject {
            let base = mock_base_for(inst, main_mock, mock_c_base, hung_base);
            let _ = e2e_tools::AdminClient::inject_fail(&base, inst, 0, 500, "").await;
        }
        for &(_, action, arg) in phase.timeline {
            if matches!(action, "inject" | "inject401") {
                let base = mock_base_for(arg, main_mock, mock_c_base, hung_base);
                let _ = e2e_tools::AdminClient::inject_fail(&base, arg, 0, 500, "").await;
            }
        }
        bench_res?;
        let post = rb_stats(&admin).await?;
        let d = |a: i64, b: i64| b - a;

        let (sent, ok, err5, qps, p50, p99) = match std::fs::read_to_string(&report_path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        {
            Some(v) => (
                v["sent"].as_u64().unwrap_or(0),
                v["ok"].as_u64().unwrap_or(0),
                v["err_5xx"].as_u64().unwrap_or(0),
                v["actual_qps"].as_f64().unwrap_or(0.0),
                v["e2e"]["p50_us"].as_u64().unwrap_or(0) / 1000,
                v["e2e"]["p99_us"].as_u64().unwrap_or(0) / 1000,
            ),
            None => (0, 0, 0, 0.0, 0, 0),
        };
        report.push_str(&format!(
            "| {} | {} | {} | {} | {} | {:.1} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            phase.name, phase.model, sent, ok, err5, qps, p50, p99,
            d(pre.triggers, post.triggers), d(pre.s1_success, post.s1_success), d(pre.s2_success, post.s2_success),
            d(pre.s1_error, post.s1_error), d(pre.s2_error, post.s2_error), phase.expect,
        ));
        println!(
            "[rb-matrix] {}: sent={} ok={} 5xx={} qps={:.1} p50={}ms p99={}ms Δtrig={} Δs1ok={} Δs2ok={} Δs1err={} Δs2err={} Δs1nocand={} Δs2sel={}",
            phase.name, sent, ok, err5, qps, p50, p99,
            d(pre.triggers, post.triggers), d(pre.s1_success, post.s1_success), d(pre.s2_success, post.s2_success),
            d(pre.s1_error, post.s1_error), d(pre.s2_error, post.s2_error),
            d(pre.s1_no_candidate, post.s1_no_candidate), d(pre.s2_selected, post.s2_selected)
        );
    }

    let report_path = run_root.join("report-rb-matrix.md");
    std::fs::write(&report_path, format!("# 回退链场景矩阵压测\n\n负载：concurrent={} × {}B × {} × {} 相位\n\n{report}\n", cmd.concurrency, cmd.prompt_bytes, cmd.phase_duration, RB_PHASES.len()))?;
    println!("[rb-matrix] 报告: {}", report_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_accepts_lf_and_crlf() {
        let lf = "---\nid: RB-001\nstatus: automated\n---\nbody\n";
        let crlf = "---\r\nid: RB-001\r\nstatus: automated\r\n---\r\nbody\r\n";
        let fm_lf = frontmatter(lf).expect("LF frontmatter");
        let fm_crlf = frontmatter(crlf).expect("CRLF frontmatter");
        assert_eq!(fm_lf, fm_crlf);
        assert_eq!(yaml_str(&fm_crlf, "id").as_deref(), Some("RB-001"));
        assert_eq!(yaml_str(&fm_crlf, "status").as_deref(), Some("automated"));
    }

    #[test]
    fn scale_timeline_offset_preserves_default_and_scales_short_phase() {
        assert_eq!(scale_timeline_offset(15, 75), 15);
        assert_eq!(scale_timeline_offset(50, 75), 50);
        // 30s 短相位：15s -> 6s, 50s -> 20s，均落在相位窗口内
        assert_eq!(scale_timeline_offset(15, 30), 6);
        assert_eq!(scale_timeline_offset(50, 30), 20);
        assert!(scale_timeline_offset(50, 10) < 10);
    }

    #[test]
    fn parse_stress_duration_units() {
        assert_eq!(parse_stress_duration("75s").unwrap(), 75);
        assert_eq!(parse_stress_duration("2m").unwrap(), 120);
        assert_eq!(parse_stress_duration("1h").unwrap(), 3600);
        assert!(parse_stress_duration("10d").is_err());
    }
}

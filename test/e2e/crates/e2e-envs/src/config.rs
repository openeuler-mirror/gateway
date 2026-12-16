//! 网关 config.yaml 生成。字段形态以代码调查结论为准（boom-config/src/lib.rs）。

use std::path::Path;

use anyhow::Context;

pub struct RenderConfig {
    pub instance_id: &'static str,
    pub port: u16,
    pub dsn: String,
    pub master_key: String,
    pub model_name: String,
    pub mock_url: String,
    pub quota_sync_interval_secs: u32,
    /// 回退链用例：覆盖默认单模型 model_list（多模型多部署 + 自定义
    /// headers 供 mock 失败注入区分"实例"）。None = 默认单模型形态。
    pub model_list_yaml: Option<String>,
    /// 回退链用例：rollback_targets 节（模型 → 跨模型回退目标，seed 源）。
    pub rollback_targets_yaml: Option<String>,
    /// 调度策略（router_settings.schedule_policy 的 seed 值；空库首启 seed
    /// 进 boom_router_policy）。kvc 用例组传 kvc_aware；缺省 round_robin。
    pub schedule_policy: Option<String>,
    /// 压测台架：渲染 `rate_limit.enabled=false`（关兜底限流，否则默认
    /// 60rpm 会拦掉压测流量——回退链压测备忘录的坑）。
    pub rate_limit_disabled: bool,
    /// 压测台架：`deployment_health_check` 节原文（回退矩阵 S6-S8 需要
    /// 探测摘除/恢复/请求失败摘除；None = 不渲染该节）。
    pub health_check_yaml: Option<String>,
    /// Prompt log 输出目录（Some = 渲染 prompt_log 节并 enabled=true——
    /// 回退证据链（ad4bd3c：first_error + 逐跳错误全文）的段文件落此，
    /// 段由 runner 生命周期外的目录承载，环境回收不删）。None = 不渲染
    /// （默认关——压测通道不付段写 I/O）。
    pub prompt_log_dir: Option<String>,
}

pub fn render(cfg: &RenderConfig) -> String {
    // 与主仓 config.yaml 同构；model_list 在 DB 权威模式下空库首次 boot 自动 seed
    let head = format!(
        r#"server:
  host: 127.0.0.1
  port: {port}
  instance_id: {instance_id}

general_settings:
  master_key: "{master_key}"
  database_url: "{dsn}"

router_settings:
  schedule_policy: {policy}

quota_sync:
  interval_secs: {interval}

"#,
        port = cfg.port,
        instance_id = cfg.instance_id,
        master_key = cfg.master_key,
        dsn = cfg.dsn,
        interval = cfg.quota_sync_interval_secs,
        policy = cfg.schedule_policy.as_deref().unwrap_or("round_robin"),
    );

    // prompt_log：Some = 渲染并 enabled（回退证据链段文件）。
    let head = head
        + &match &cfg.prompt_log_dir {
            Some(dir) => format!(
                "\nprompt_log:\n  enabled: true\n  dir: \"{}\"\n", dir
            ),
            None => String::new(),
        };

    // model_list：覆盖形态（回退链）优先；否则默认单模型。
    let model_list = match &cfg.model_list_yaml {
        Some(override_yaml) => format!(
            "model_list:\n{}",
            indent_yaml(&override_yaml.replace("{mock_url}", &cfg.mock_url))
        ),
        None => format!(
            "model_list:\n  - model_name: {model}\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {mock_url}\n      api_key: sk-e2e-mock\n",
            model = cfg.model_name,
            mock_url = cfg.mock_url,
        ),
    };
    let targets = match &cfg.rollback_targets_yaml {
        Some(t) => format!("\nrollback_targets:\n{}", indent_yaml(t)),
        None => String::new(),
    };
    let rate_limit_off = if cfg.rate_limit_disabled {
        "\nrate_limit:\n  enabled: false\n".to_string()
    } else {
        String::new()
    };
    let health = match &cfg.health_check_yaml {
        Some(y) => format!("deployment_health_check:\n{}", indent_yaml(y)),
        None => String::new(),
    };
    format!("{head}{model_list}{targets}{rate_limit_off}{health}")
}

/// 把覆盖 YAML 文本整体缩进两格（嵌入 model_list:/rollback_targets: 节下）。
fn indent_yaml(s: &str) -> String {
    s.lines()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else {
                format!("  {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

pub fn render_to_file(path: &Path, cfg: &RenderConfig) -> anyhow::Result<()> {
    std::fs::write(path, render(cfg)).with_context(|| format!("写 {}", path.display()))?;
    Ok(())
}

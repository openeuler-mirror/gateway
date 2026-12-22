# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

**注意：`"*"` 在本网关中是一个真实的 model_name（兜底路由），不是 litellm 的"全权限"通配符。** 当用户请求的模型名匹配不到任何已配置的 model_name 时，路由到 `"*"` 对应的 deployment。判断"全权限"的唯一依据是 `models` 数组为空或包含 `"all-team-models"`，不要把 `"*"` 作为全权限标记。

**Intelligence Boom Gateway** — 高性能 LLM API 网关。Rust workspace 实现，Docker 容器化部署。兼容 litellm 密钥体系，自建速率限制、Dashboard、审计、计费等全部上层功能。

## Commit 规范

提交代码时必须使用 `git commit -s`，这会自动添加作者的 `Signed-off-by` 签名行。Claude Code 在 commit message 末尾添加 `Co-Authored-By: <模型名>`——模型名必须是当次开发实际驱动的模型（以会话环境信息标注为准，如 `GLM-5.3`、`DeepSeek-V4.1-Flash-1214`），不带邮箱地址；不要套用内置模板的 `Co-Authored-By: Claude Opus 4.7 <noreply@anthropic.com>`。典型 commit message 格式：

```
fix: capture streaming response content in prompt log

描述改动的目的和原因...

Co-Authored-By: GLM-5.3
Signed-off-by: liqiang <liqiang64@huawei.com>
```

heredoc 中只手写正文与 `Co-Authored-By` 行，`Signed-off-by` 由 `-s` 追加在末尾——git 的 `-s` 去重只识别位于最后一行的签名行，手写签名且其后还有 `Co-Authored-By` 时会产生重复 trailer。

## PR Review

使用 `/atomgit_pr_review` skill 进行 PR 审查（含拉取代码、审查、发表评论的完整流程）。

### 审查重点

1. **架构合规**：是否符合上述模块依赖原则（单向、无环、职责边界清晰）？是否引入了禁止的跨模块依赖？DB 表操作是否越界？
2. **架构破坏**：是否破坏了现有约定（AppState 生命周期、AdminCommand 模式、热加载规则等）？
3. **代码质量**：编译是否通过、测试是否覆盖、是否有明显的逻辑错误或安全漏洞（OWASP）？

## Architecture Principles（架构原则）

以下原则是本项目迭代开发的硬约束，新增功能或修改代码时必须严格遵守。

### 1. 模块依赖方向：单向、无环

```
boom-core ← boom-auth, boom-provider, boom-config, boom-limiter, boom-audit, boom-trace
boom-db ← boom-auth, boom-limiter, boom-audit, boom-routing, boom-state, boom-stressmon, boom-gatekeeper, boom-responses, boom-dashboard, boom-main（DB 对接层）
boom-state ← boom-gatekeeper, boom-dashboard, boom-limiter, boom-routing, boom-audit, boom-main（第二机制叶子）
boom-otlp ← boom-promptlog, boom-trace, boom-main（第三机制叶子）
boom-routing → boom-core, boom-config（ctxaware/flowcontrol 的接线归 boom-main/boom-dashboard；boom-rollback 2026-12-14 起为纯决策库，无 flowcontrol 接线）
boom-main → 依赖所有 boom-* 模块（组装层）
boom-dashboard → boom-core, boom-limiter, boom-routing, boom-audit（禁止依赖 boom-provider, boom-config）
```

- **boom-db 是 DB 对接层**（只依赖 sqlx/tokio/tracing，不依赖任何 boom-* crate）：连接池构建（main/dashboard/log 三档 profile + 会话级超时守卫）、事务原语（begin_with_timeout）、DDL 执行原语（raw_sql 多语句、probe-first 幂等探测、lock_timeout 会话）、`boom_db_meta` 方言/版本标记、`gaussdb_upsert!` 宏。**事务内探测语句一律包 `probe_savepoint_tx!`**（SAVEPOINT 恢复原语：语句失败回滚到 savepoint 恢复事务后返回原错误，调用方决定吞/升——吞错续用同一事务在 PG 系必触发 25P02 aborted 污染；PG/GaussDB-PG/MySQL 三方言可用）。业务 crate 通过 `boom_db::DbPool` 引用池句柄（`Db` enum 的别名——PG/MySql 双 arm，bootstrap 期由 database_url 的 URL scheme 决定、不热切），不再直写 `sqlx::PgPool`；表 SQL/DDL 字符串所有权仍归各业务 crate（§3）。**方言层已落地在本 crate**（Phase 2）：业务代码只写 PG 形状 SQL 经 q()/qs() 门面——PG arm 字节直通，MySql arm 由翻译器转换（`$N` → `?` 文本序重排、`::` cast 收敛、ANY 列表摊平、ILIKE/EXTRACT/INTERVAL 等价改写、裸 `key` 保留字反引号化、未知 PG 语法 fail-fast 硬错误）+ DDL 双轨（各 crate migrations 按 `Dialect` 出两份串；MySQL 侧 TIMESTAMPTZ→DATETIME(6)、JSONB→JSON、TEXT[]→JSON、UUID→BINARY(16)、TEXT PK→VARCHAR(255)，`IF NOT EXISTS` 缺口由探针先行补齐）。Oracle 兼容另行 PoC。
- **boom-core 是唯一的业务/机制叶子之外的存在**——所有功能模块只依赖 boom-core，不互相依赖。
- **boom-state 是第二机制叶子**（只依赖 boom-db）：跨实例机制原语——实例心跳注册表 + 配置 revision 广播。机制 only、无业务语义；功能 crate 可依赖它收发信号，业务反应归各模块（见 §12）。
- **boom-otlp 是第三机制叶子**（只依赖 boom-core）：OTLP/HTTP 共享传输——reqwest 客户端 + 重试（3 次指数退避驱动 Offline）+ Online/Offline 状态机 + 配置热更（ArcSwap，无客户端重建）+ 统一 Resource（service.instance.id）+ ping。两渠道各持一个 transport（状态机独立老化）；**丢数据语义归调用方**——traces 渠道失败 requeue、logs 渠道从段存储重读，transport 本身不缓存。信号语义（Span/LogRecord 转换、攒批、游标）归各信号 crate。
- **boom-main 是唯一的根**。它负责组装所有模块、管理生命周期、处理路由。其他模块之间不直接通信。boom-main 为 lib+bin 双 target（lib 暴露 dispatch/state/routes 等模块——dt-test 经 lib 驱动统一入口做覆盖率；bin 仍是 boom-gateway）。
- **boom-dashboard 不依赖 boom-provider 和 boom-config**。Dashboard 需要操作模型/配置时，通过 AdminCommand channel 异步通知 boom-main 处理。
- **boom-trace 是 leaf crate**（与 boom-stressmon 同款），只依赖 boom-core + boom-otlp（otlp feature，机制叶子不算横向依赖）。`TraceApi` trait 定义在 boom-core（§5 trait-over-concrete-type 模式），让 boom-dashboard 用 `Arc<dyn TraceApi>` 消费而不依赖本 crate。

### 2. 每个模块有清晰的职责边界

| Crate | 职责 | 禁止 |
|-------|------|------|
| boom-core | 定义核心 trait（Provider, Authenticator, RateLimiter）和公共类型 | 不包含具体实现 |
| boom-db | DB 对接层：连接池 profile、事务/DDL 执行原语、`boom_db_meta` 方言标记、gaussdb_upsert 宏 | 不拥有业务表 SQL/DDL（归各业务 crate）；不依赖任何 boom-* crate |
| boom-auth | 密钥认证（SHA-256 + DB 查询 + 主密钥） | 不做路由、不做速率限制 |
| boom-config | YAML 配置解析、环境变量展开 | 不持有运行时状态 |
| boom-provider | 构建 Provider 实例（OpenAI/Anthropic/Bedrock 等） | 不做密钥校验、不做计费 |
| boom-limiter | 滑动窗口限流、并发控制、PlanStore、配额增量同步协议（§12） | 不感知 Provider |
| boom-routing | DeploymentStore、AliasStore、调度策略 | 不实现上游 HTTP 协议；只调用 `Provider` trait |
| boom-rollback | 回退 PLANNER（纯决策：池能力门/错误分类/候选分桶/stage1 无候选落穿 stage2/stage2 能力门/权限门），事件经回调外发；执行编排（流控/调用/健康入账/递归）在 boom-main dispatch.rs 的 attempt 统一入口 | 无 async、无 provider 调用、无流控（不依赖 boom-flowcontrol）、无健康调用；不持有 AppState；handler 侧只剩 rb_terminal! 纯上报宏（零健康调用）|
| boom-gatekeeper | 客户端拦截（client blocklist 规则匹配 + enabled 开关，DB 权威） | 不做密钥校验、不做路由 |
| boom-audit | 请求日志读写 + 分区/老化对账器（boom_request_log 表，`retention.rs`：探测→迁移→补齐→回收，北京时间日历日基准；双形状 DDL——PostgreSQL 原生（ATTACH）与 openGauss/GaussDB 内核（内联首分区+EXCHANGE+pg_partition），能力探测实测择路） | 不做路由决策 |
| boom-trace | 请求级 trace 链路 + 延迟分布（in-memory 直方图、慢请求 ring buffer、OTLP traces 导出） | 不写 DB 表（持久化归 boom-audit）、不记 prompt 内容（归 boom-promptlog）、不做路由决策 |
| boom-stressmon | 系统压力打点：1Hz 采样聚合为 10s 峰值点，24h ring + `boom_stress_sample` 持久化（多实例各写各行，看板读全集群） | 采样编排归 boom-main（保持叶子 crate，不依赖 boom-routing） |
| boom-dashboard | Web UI + REST API + JWT 认证 | 不直接操作 Provider/Config |
| boom-state | 跨实例机制原语：心跳注册表（实例活性）、revision changelog（配置变更广播） | 无业务语义；不持有热路径请求状态 |
| boom-otlp | OTLP/HTTP 共享传输机制：wire + 重试 + Online/Offline 状态机 + 配置热更 + ping（机制叶子，两渠道各持一份） | 不做信号转换、不缓存/不丢数据（丢数据语义归调用方）、不写 DB |
| boom-main | 路由处理、状态组装、热加载、后台任务 | 不在 handler 里写业务逻辑 |

### 3. DB 表所有权（DDL Ownership）

每个模块拥有且只操作自己的表。**跨模块直接操作他人的表是禁止的**。

- boom-audit: `boom_request_log`, `boom_user_tag_config`
- boom-routing: `boom_model_deployment`, `boom_model_alias`, `boom_model_rollback_target`（模型级跨模型回退目标，复合 PK `model_name+target_model` 多目标）, `boom_cost_template`
- boom-limiter: `boom_rate_limit_state`（复合主键 cache_key+window_start，窗口代次共存）, `boom_rate_limit_cumulative`, `boom_quota_delta`（增量水位）, `boom_key_plan_assignment`, `boom_rate_limit_plan`, `boom_team_plan_assignment`
- boom-gatekeeper: `boom_client_block_rule`, `boom_client_blocklist_state`
- boom-state: `boom_instance_state`（心跳）, `boom_config_revision`（category 计数器）
- boom-stressmon: `boom_stress_sample`（每实例 10s 峰值点 × 24h；主键 instance_id+ts_secs 墙钟对齐，写入 gaussdb_upsert 幂等）
- boom-dashboard: `boom_config`
- boom-main: `boom_config_meta`（seed 幂等标记 — 唯一例外：表本身属于启动编排层，由 from_config/reload 的 seed_if_empty 读写）
- boom-auth: 读取 `LiteLLM_VerificationToken`, `LiteLLM_TeamTable`（litellm 兼容，只读）；`boom_verification_token` 的 DDL 挂靠在 dashboard（auth 只读、dashboard 是唯一写方且架构禁止 dashboard 依赖 auth）
- boom-db: `boom_db_meta`（方言/schema 版本一致性标记，多实例 fail-fast）——机制表 + 执行原语；**不拥有任何业务表**，业务表 DDL 字符串归各业务 crate，编排顺序归 boom-main migrations.rs

需要跨模块写表时，通过 AdminCommand channel 或公共 API 间接操作。

### 4. 状态生命周期

```
AppState (Clone, 整个生命周期存活)
  ├─ inner: Arc<ArcSwap<AppStateInner>>  — 热替换（config + auth + health）
  ├─ db_pool: Option<DbPool>             — 跨 reload 存活（boom_db::DbPool）
  ├─ deployment_store                    — 跨 reload 存活（DashMap）
  ├─ alias_store                         — 跨 reload 存活（DashMap）
  ├─ plan_store                          — 跨 reload 存活（DashMap）
  └─ limiter                             — 跨 reload 存活（滑动窗口计数器）
```

**规则：**
- 可变配置（会被热加载替换的）放入 `AppStateInner`，通过 `ArcSwap` 原子交换。
- 持久化状态（DeploymentStore、PlanStore 等）放入 AppState 顶层，跨 reload 存活。
- 新增需要跨 reload 存活的状态时，放入 AppState 顶层 Arc，不要放入 AppStateInner。

### 5. AdminCommand Channel 模式

Dashboard 需要执行写操作（创建模型、修改配置等）时：
1. Dashboard 发送 `AdminCommand` 到 `mpsc::channel`。
2. boom-main 的 `admin_command_handler` 接收并执行（拥有所有模块的完整访问权限）。
3. 这确保了 boom-dashboard 不需要依赖 boom-provider 和 boom-config。

**新增 Dashboard 写操作时，必须：**
- 在 boom-dashboard 的 `AdminCommand` enum 中添加变体。
- 在 boom-main 的 `admin_command_handler` 中添加处理分支。
- 不要在 boom-dashboard 中引入对 boom-provider 或 boom-config 的依赖。

### 6. 路由处理原则

- boom-main 的 routes.rs 只做：提取参数 → 调用模块 API → 组装响应。不在 handler 里写业务逻辑。
- 流式响应必须使用 `LoggedStream`（或类似 Drop-trait 包装器）记录真实 duration，不要在流开始时记录日志。
- 中间件放在路由之后，注意过滤条件（如只对 `/v1/` 和 `/admin/` 路径计数）。

### 7. 热加载（Hot Reload）与配置权威模型

**配置三域模型**——每个配置项必居其一，持久化与广播语义由域决定：

| 域 | 权威源 | 生效方式 | 多实例语义 | 例子 |
|----|--------|----------|------------|------|
| **私域配置**（实例级） | 本地 YAML | reload / 重启 | **永不广播**——各实例可异构（server ip/port、线程数、路径本就该不同） | server、master_key/database_url（**URL scheme 即方言选择**：`postgres://` 或缺省 = PG 模式；`mysql://` / `mariadb://` = MySQL 模式——bootstrap 期决定不热切，`boom_db_meta.dialect` 跨方言 fail-fast，其余 scheme 拒绝启动）、router_settings 非全局字段（flow_control_queue_timeout_secs、rollback patterns）、prompt_log（存储旋钮：dir/segment/otlp——retention 除外；fsync/zstd/背压预算/扫描间隔/OTLP 回灌窗口 1h 为内置常量非配置）、trace（OTLP endpoint/采样）、hooks、deployment_health_check、quota_sync.interval_secs |
| **全局配置**（集群级） | 共享 DB | 写 DB + bump category → 全实例 ≤5s 增量对账 | **必须广播**（§12；广播集 == DB 权威集） | model/alias/cost、plan/assignment、key/team、blocklist、user_tag headers、decision base、trace metrics 开关、rate_limit 兜底（CATEGORY_PLAN，boom_config KV）、调度策略组（CATEGORY_ROUTER_POLICY，boom_router_policy 单行：schedule_policy / key_affinity_* / rebalance_threshold / kvc router_ttl_secs / kvc max_blocks）、行为开关三元组（CATEGORY_ROUTER_BEHAVIOR，boom_config KV `router_behavior`：enable_priority_header / strip_claude_code_attribution / forward_client_headers）、prompt_log retention 老化策略（CATEGORY_PROMPTLOG，boom_config KV `prompt_log_retention`：enabled / max_age_days / max_total_gb / disk_pct_watermark；enabled 默认 false=零老化，勾选才按策略删除；各实例按共享策略老化各自本地段目录，端点 `PUT /admin/prompt-log/retention`）、request-log 分区老化策略（CATEGORY_REQUESTLOG_RETENTION，boom_config KV `request_log_retention`：enabled / max_age_days；默认 false=零动作完全兼容旧库；开启后单事务原子迁移为按天分区表——分区日/老化 cutoff 固定北京日历日基准，PostgreSQL 与 GaussDB(openGauss 内核) PG 模式双形状支持、能力探测实测择路，端点 `GET/PUT /admin/request-log/retention`，机制见 boom-audit `retention.rs` 对账器） |
| **运行时覆写**（单实例临时） | 进程内存 | 即时 | 不持久、不广播，重启回归权威源值 | Logs 页 Prompt Log / Debug 快捷开关（覆写 YAML-home 字段的内存值；持久修改走 Config 页 section editor） |

判定规则：**共享 DB 的单行/KV = 集群全局**（没有按 instance_id 区分的配置行）；覆写目标 home=Yaml → 只能运行时覆写；home=Db → 禁止走覆写路径，必须写 DB + bump。将来需要按实例区分的开关不能放共享 KV——要么回 YAML，要么按 instance_id 存。字段级的域登记见 §9 manifest 的 `ConfigHome`（编译期强制）。

**配置归属三判据**——新增配置项时先过这三个测试，决定它进私域（YAML）还是全局（DB）：

1. **自举测试**：读取它是否必须先于"能连上 DB"？是 → 本地（db_url、master_key、监听地址必须本地，否则鸡生蛋）。
2. **本地性测试**：语义是否绑定本机环境（文件路径、线程数、连接池大小、OTLP endpoint）？是 → 本地。多实例共用一个值恰恰是坏味道（两台机器不该共享同一个路径）。
3. **生效方式测试**：改动它是否需要重启进程才生效？是 → 本地。热生效（reload/直改内存）的配置适合 DB。

三个测试都不过 → 进 DB，且**必须在看板上可见可编辑**（否则就是死配置）。配套角色分界：**YAML = 部署者的环境参数，DB = 运营者的业务参数**。

- SIGHUP / `POST /admin/config/reload` 触发热加载。
- **DB 是唯一运行时权威（业务配置）**：model_list、alias、rollback_targets（跨模型回退目标；无 DB 模式下 YAML 是运行时源）、plan、client_blocklist（含 enabled 开关与规则）、cost 模板、`general_settings.user_tag_headers`（业务观测配置，唯一从 general_settings 迁出的例外）全部以 DB 为准。YAML 中的这些 runtime section / 字段 **完全 inert**（reload 忽略、启动只作 seed；rollback_targets 写走 `PUT /admin/models/rollback-target`，组删空/改名移走最后一行时级联清理双向引用）。
- **YAML 只保留进程/主机级配置**：server、general_settings（master_key/database_url）、router_settings 非全局字段、prompt_log、trace、hooks、deployment_health_check。自举链（db_url/master_key/监听地址）永远来自 YAML 或环境变量。**调度策略组六字段**（schedule_policy / key_affinity_context_threshold / key_affinity_ttl_secs / rebalance_threshold / kvc_aware.router_ttl_secs / kvc_aware.max_blocks）DB 化：`boom_router_policy` 单行表首启 seed（存量行 kvc_max_blocks 列为 NULL 时从 YAML 值一次性回填）、写走 `PUT /admin/router-policy`（boom-main 校验+写行+bump+重建策略对象，schedule_policy 翻转才重建 KV trie；max_blocks 单独变化走 set_block_capacity 热调容不清 trie）；adopt 在策略构建之前 overlay 到 router_settings（policy 构造期冻结参数值）；reload 的 adopt 在 kvc 重建门控之前（门控比较 effective 值，防 YAML 残留分歧值误清 trie）。**行为开关三元组**（enable_priority_header / strip_claude_code_attribution / forward_client_headers）亦 DB 化：`boom_config` KV `router_behavior` 首启 seed、写走 `PUT /admin/router-behavior`（boom-main 写 KV + bump + swap inner config；三字段逐请求读 inner.config，无需重建任何机制）。
- **seed 幂等**：启动时若业务表全空且 `boom_config_meta` 无 seed 标记，才从 YAML runtime section 导入（`seed_if_empty`，单事务 + advisory lock，GaussDB 不支持时 warn 降级）。标记存在则跳过——"删光模型后重启被 YAML 复活"不会发生。灾备恢复 = 空库 + 回写生成的 YAML 快照重启。
- **无 DB 回退模式**（`general_settings.database_url` 缺失，master-key-only/e2e fixture）：保留 YAML 构建路径（clear+rebuild），这是部署形态选择（Kong dbless 模式），不是双权威合并。
- **无 YAML 启动（env bootstrap）**：`--config` 缺省且 cwd 无 config.yaml（或指定文件不存在）时，从 `BOOM_MASTER_KEY` + `BOOM_DATABASE_URL`（两者必需）构建最小进程配置，业务配置全部来自 DB。回写按钮在 cwd 生成完整 `config.yaml`（0600，`${BOOM_*}` 引用），重启即切换为文件模式。
- **SIGHUP 语义**：重读 YAML 进程配置（env bootstrap 模式则保持当前进程配置）+ 对 DB 业务配置做**增量对账**（per-key diff，永不清空 store——内存有 DB 无 → remove，DB 有内存无/有变化 → apply）。对账失败中止 reload（旧 inner 继续路由）。YAML 仍含非空 runtime section 时打 warn 提示 inert。
- **reload 不得清除运行时计数器**（limiter、concurrency guard、assignment 等不受影响）。
- **kv_index 是第三种生命周期**：它放在 AppState 顶层（`Arc<ArcSwap<Option<…>>>`），但与 deployment_store / plan_store 等"跨 reload 内容存活"不同——`schedule_policy` 切换会**重建空 trie**（旧 trie 随 ArcSwap 替换被 drop，新 trie 从空开始）；`max_blocks` / `router_ttl_secs` 变化不 wipe trie（重启 prune task / `set_block_capacity` 热调容——LruCache resize + 手动逐出走既有清理路径）。**trie 是自学习的**：不订阅 vLLM ZMQ 事件，由 `KvcOrchestrator` 在每次路由后把请求前缀（system+tools+messages 字节序列化 → 按 512B 代码常量切块 → xxhash，`KV_BLOCK_SIZE`，非配置项）记录到选中 worker 下；下一个相同前缀的请求即命中。驱逐只有 gateway 侧 LRU（`max_blocks`）+ TTL（`router_ttl_secs`，后台扫描）。这是 over-approximation（vLLM 实际 evict 后 trie 仍乐观保留，靠 LRU/TTL 老化）。打分是**纯前缀亲和**（score = hit_ratio，无负载项、无过载门）；冷请求并列 0 分由 round-robin 摊开，负载干预仅剩 router 级 `rebalance_threshold`。瞬态查询命中空 trie → 0 hit → round-robin（无 key_affinity 回退）。
- **已废弃字段**：`general_settings.store_model_in_db`（v2 双模式开关）在 v3 中已废弃。YAML 中残留该字段会被静默忽略（`#[serde(alias)]`），导出/回写时不再写出。不要在新 YAML 中使用。

### 8. 新增模块检查清单

新增一个 boom-* crate 时，确认：
- [ ] `Cargo.toml` 中依赖只包含 boom-core（或明确确认的单向依赖）
- [ ] 不引入对其他 boom-* 模块的循环依赖
- [ ] DB 表（如有）以 `boom_` 前缀命名，DDL 只在本 crate 内
- [ ] 公共 API 通过 `pub use` 在 `lib.rs` 明确导出
- [ ] boom-main 的 `Cargo.toml` 和 `state.rs` 已更新以引入新模块

### 9. 配置字段单一真相源（manifest 原则）

YAML / DB / Dashboard 前端涉及"同一个字段"的多个定义点。新增或修改 deployment 字段时，必须同步以下 5 处，否则会出现"DB 写得进、前端看不见"或"前端能编辑但 SQL 漏字段"等腐化场景：

1. **`boom-config/src/lib.rs`** — `ProviderParams` / `ModelEntry` / `ModelInfo` / `FlowControlEntry` 结构体（YAML 解析）
2. **`boom-config/src/manifest.rs`** — `model_deployment_fields()` 中注册 `FieldMeta`（label_key、tip_key、section、input_type、**home**）
3. **`boom-routing/src/deployment_store.rs`** — `DEPLOYMENT_CORE_COLUMNS` const + `DeploymentInput` + 5 个 SQL 语句（INSERT ×2 / UPDATE / SELECT ×2）
4. **`boom-dashboard/src/frontend/app.js`** — 表单字段 HTML + 提交 body 字段；`i18n.js` 加 label/tip 翻译
5. **DB migration** — `boom-main/migrations/` 加 ALTER TABLE

**强制约束（forcing functions）：**
- `boom-config::manifest::tests::manifest_covers_all_struct_fields` —— `ProviderParams`/`ModelEntry` 等结构体的字段必须在 manifest 中注册，否则编译失败
- `boom-config::manifest::tests::manifest_homes_match_authority_split` —— 业务字段（模型/cost 模板）必须 `home: Db`，进程字段（general/router）必须 `home: Yaml`；`ConfigHome` 是 §7 权威拆分在字段级的登记
- `boom-routing::deployment_store::tests::{update_sql_mentions_all_core_columns, insert_sql_mentions_all_core_columns, select_sql_mentions_all_core_columns}` —— `DEPLOYMENT_CORE_COLUMNS` 中每个列名必须出现在 SQL 字符串里，否则编译失败
- `GET /admin/config/schema`（由 `AdminCommand::GetConfigSchema` 透传 `boom_config::manifest::*`，响应含 home 字段）—— 前端可拉取 manifest 自动渲染（当前前端是手工同步，未自动渲染）

**不要做的反模式：**
- 不要在 `state.rs::build_config_snapshot_value` 中临时拼字段 —— 它应当只是 manifest + 结构体的派生输出（业务转换除外，如 `Decimal/per_token → per_million`）
- 不要新增"只在前端 / 只在 DB / 只在 YAML"出现的字段 —— manifest 是登记处，未登记即不存在
- 不要绕过 manifest 直接 grep SQL 加字段 —— 走 const → 测试 → SQL 的链路，让编译失败当 guard

### 10. 配置写路径（DB 权威两步化）模式

CRUD handler（model/alias/plan/quota/blocklist/cost template 等）的写路径只有两步，**没有任何自动 YAML 回写**：

1. **DB 写**（store.*_db / AdminCommand handler 内部完成 INSERT/UPDATE/DELETE）。
2. **直改内存**：DB 写成功后立即调 `reload_model_deployments`（model/cost 路径）或对应的 `*_store.*` 内存方法（alias/plan/blocklist 路径）——新配置立即可路由，不依赖 reload。

**CRUD handler 不调 `reload()` 也不写 YAML**：reload 是对账 + 策略重建（清空式重建只在 no-DB 模式）；CRUD 已直改内存，再 reload 反而违反"最大服务能力"原则。YAML 快照的刷新是**手动操作**（导出/回写按钮，见下），不是写路径的一环。

**YAML 快照工具（手动）**：
- **导出按钮**（`GET /dashboard/api/admin/config/export`）：DB 快照 + 原始 YAML 未触碰 section（保留 `${VAR}` 引用）→ 下载，不落盘。
- **回写按钮**（`POST /dashboard/api/admin/config/writeback`）：同上管道 → 写回启动文件（先 `.bak` 单槽备份）。env bootstrap 模式下则在 cwd 生成新 `config.yaml`（0600）。用途 = 回滚种子/灾备工件，**不是**恢复同步语义。
- 文件含明文 secrets（api_key 等）——0600、视同备份工件。

**进程级配置写路径不变**：Config 页 section editor 走 `update_config_section`（读 YAML → 改单 section → 写回 → reload），但带**黑名单**（`DB_OWNED_PATHS`，与 state.rs 保持同步）：`model_list` / `plan_settings` / `client_blocklist` / `router_settings.model_group_alias` / `cost_templates` / `rollback_targets` / `general_settings.user_tag_headers` / `rate_limit` 一律拒绝并指向 Dashboard CRUD（倒数第三项走 `PUT /admin/models/rollback-target`，倒数第二项走 `PUT /admin/user-tag-headers`）。env bootstrap 模式（无文件）下 section editor 报错指向回写按钮。

**plan_settings.default_plan / default_team_plan / client_blocklist.enabled 三个原 YAML 项**已 DB 化（`boom_rate_limit_plan.is_default_team` 部分唯一索引 + `boom_client_blocklist_state` 单行表），各有专属 Dashboard 端点。**rate_limit 兜底节（enabled/default_rpm/default_tpm/window_limits）**亦已 DB 化：`boom_config` KV `rate_limit_fallback` + CATEGORY_PLAN 广播，`PlanStore` 持运行时值，端点 `PUT /admin/rate-limit-fallback`（rate-limit 计数器集群共享，阈值必须同源，否则同一 key 经不同实例执法不一致）。**调度策略组**亦已 DB 化（`boom_router_policy` 单行表 + CATEGORY_ROUTER_POLICY，端点 `PUT /admin/router-policy`，重建逻辑归 boom-main `apply_router_policy`）。**行为开关三元组**亦已 DB 化（`boom_config` KV `router_behavior` + CATEGORY_ROUTER_BEHAVIOR，端点 `PUT /admin/router-behavior`，apply = `swap_inner_config`，General 卡片保存为三通道混合：user_tag PUT + behavior PUT + 点状 YAML seed 写）。`router_settings` 整节**不进** section editor 黑名单——混合节（trace 先例），YAML 值作 seed 写入合法。

### 12. 多实例状态协议（boom-state + 增量同步）

多实例共享一个 DB 时的状态同步分两类，**不得混淆**：

**配置类 = 全局配置（ConfigHome::Db，§7 三域模型），低频，revision 广播**：广播集严格等于 DB 权威集——私域配置（YAML home，如 server/prompt_log/OTLP endpoint）与运行时覆写（Logs 页快捷开关）永不广播。Dashboard/CRUD 写 DB 后 `bump` 对应 category 计数器（`boom_config_revision`）；每实例 revision watcher 5s 轮询，变更 category 做**增量对账**（DB→内存，永不清空 store）。现有 category：auth / plan / assignment / quota / blocklist / routing / router_policy / router_behavior / user_tag / trace / promptlog / requestlog_retention / window_reset（管理端窗口重置：删除的 `boom_rate_limit_state` 行即 payload，各实例对账丢弃失去 DB 背书的在内存窗口计数）。**所有全局配置写路径必须 bump**（拍板：配置类即刻广播全实例）；bump 落在 store 的 `*_db` 写方法内（boom-limiter/boom-routing/boom-audit/boom-gatekeeper 模式）或 dashboard handler 内（boom_config KV 开关模式）。**运行时健康事件不广播**：`auto_disable_db`/`auto_enable_db` 是本实例连通性视角，不是配置编辑。新增配置类广播 = boom-state 加 CATEGORY_* 常量 + watcher 加对账分支（bump 了但没有对账分支 → watcher 打 warn，传播静默失败必须可发现）。

**计量类（每请求操作，增量上推）**：计费/限流计数器**不存在覆盖式同步**——旧 snapshot→UPSERT 全量路径已删除，增量是唯一路径：
- 双值表示：内存每维度两套值——`counts/tokens/costs` = 未上推本地增量（推送后清零），`g_*` = 全局基数镜像（boot 恢复 + 自身上推 + 拉取同伴）。**判定口径 = 全局基数 + 本地增量**。
- 窗口代次墙钟对齐（tumbling）：`window_start = now - now % window_secs`，所有实例把同一墙钟区间映射到同一代次，复合主键行（cache_key, window_start）成为该区间的集群级计数器。过期代次在收集时跳过（速率类数据不上推），每周期 purge。
- 单事务推送：`UPDATE value=value+δ`（0 行 → INSERT）→ 写水位行（`boom_quota_delta`，instance_id+seq）→ shared 模式同事务读回全局值 → commit → 内存镜像更新（事务中落地的请求增量不丢）。模糊失败（超时）后重试凭水位行识别已提交批次，只重放镜像效果不重复入库。
- cumulative 符号数学：管理员负数调整自纠。预算锚点（bpstart/bpbase）走快照类全值覆写（天然幂等）。
- **`decision_base_shared`**（`boom_config` KV，默认 true=共享，首启 seed）：只门控**拉取**步骤；上推两种模式都执行。单实例两模式行为一致。切换走 CATEGORY_QUOTA 广播，Quota 页有开关。
- `quota_sync.interval_secs`（YAML 进程级）：默认 60s，钳制 30–600s，reload 生效。
- 并发限制为实例本地（后续调度层课题）。assignment 写路径全 DB-first（`*_db` 方法 + 广播），无内存→DB 回写。

## Key Patterns

- **配置共享**：`Arc<ArcSwap<T>>` 原子交换，零停机热加载
- **Provider 选择**：`DeploymentStore` 按 model_name 分组，round-robin 选择
- **别名解析**：`AliasStore` 提供 alias → target_model 映射
- **速率限制**：PlanStore（key → plan → limits）+ SlidingWindowLimiter + ConcurrencyGuard（RAII）
- **请求审计**：`LoggedStream<S>` 包装 SSE 流，在 Drop 时写入真实 duration
- **Dashboard 解耦**：AdminCommand channel 实现跨模块写操作

## Repository Layout

```
crates/                 — 全部 workspace 成员 crate
  boom-core/            — 核心 trait 和公共类型
  boom-db/              — DB 对接层（连接池/事务/DDL 原语/方言标记，MySQL/Oracle 兼容层落位处）
  boom-state/           — 跨实例机制原语（心跳注册表 + revision 广播，第二机制叶子）
  boom-auth/            — 密钥认证（litellm 兼容）
  boom-config/          — YAML 配置解析
  boom-provider/        — LLM Provider 实现（OpenAI/Anthropic/Bedrock 等）
  boom-limiter/         — 速率限制 + 并发控制 + PlanStore + 配额增量同步协议
  boom-routing/         — DeploymentStore + AliasStore
  boom-rollback/        — 两级回退链（docs/rollback-design.md）
  boom-audit/           — 请求日志读写
  boom-trace/           — 请求级 trace 链路 + 延迟分布
  boom-otlp/            — OTLP/HTTP 共享传输层（机制叶子，logs/traces 两渠道共用）
  boom-dashboard/       — Web 管理 UI + REST API
  boom-main/            — 主程序入口、路由、状态组装
test/                   — 压测与测试工具（独立于主 workspace 的子项目）
hook/                   — pre_auth hook demo（独立 workspace）
misc/LB/                — Pingora 负载均衡代理（独立项目）
```

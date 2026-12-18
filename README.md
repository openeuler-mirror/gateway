<div align="center">
  <img src="misc/logo.svg" alt="BooMGateway" width="360">
  <br><br>
  <strong>高性能 LLM API 网关</strong>
</div>

**中文** | [English](README.en.md)

<div align="center">
  <img src="misc/images/hero.svg" alt="BooMGateway 五大能力" width="900">
</div>

使用 Rust 构建的生产级 LLM API 网关。统一接入 OpenAI、Anthropic、Gemini、Bedrock、vLLM、Ollama 等 20+ 上游服务商；兼容 litellm 密钥体系，自建限流、套餐、计费、流量治理、Web 管理面板、审计与完整 prompt 落盘。核心差异化能力：**面向 vLLM 前缀缓存优化的智能调度**——会话前缀亲和、密钥亲和、语义路由与反馈式负载均衡。

[![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange)](https://www.rust-lang.org/)
[![License: MulanPSL v2](https://img.shields.io/badge/License-MulanPSL%20v2-green.svg)](LICENSE)

---

## 智能调度

调度策略可插拔、可热切换（`router_settings.schedule_policy`），全部在网关侧实现，对上游零侵入。目标：让每个请求都以最低延迟、最低成本到达最合适的节点。

- **会话前缀亲和（`kvc_aware`）**
  - 相同会话前缀的请求自动命中上游已有的 KV cache，显著降低 TTFT
  - 缓存收益与节点负载联合寻优：优先缓存命中最多的节点，但不把请求压向过载节点
  - 无需 vLLM 事件订阅、无需上游改造，即可获得前缀缓存复用收益
- **密钥亲和（`key_affinity`）**
  - 同一密钥 + 模型的请求稳定落在同一节点，最大化上游会话级缓存复用
  - 节点负载失衡时自动迁移再平衡
- **反馈式负载均衡**
  - 由实时负载与健康状况驱动选点，请求不堆积到热点节点
  - 容量优势节点自动分流，过载节点自动旁路
  - 迁移与再平衡过程可在面板观测
- **异常节点治理**
  - 连续失败自动熔断，主动探活自动上下线，恢复后自动回流，全程无需人工干预
  - 兜底路由 `"*"` 同样受保护

## 流量治理与可观测

- **流控**
  - 超限请求排队而非直接拒绝，VIP 密钥优先得到服务
  - 超大请求快速失败，不拖垮队列
  - 槽位随响应结束或客户端断连自动释放，不泄漏
- **三维限流与计费**
  - 密钥 / 团队双层套餐，counts / tokens / costs 三个维度独立限额
  - 支持终身累计配额与时段计划，跨午夜自动切档
- **全链路可观测**
  - 每个请求的 TTFT、耗时、排队时长、调度决策、KV 命中率全部落库可查
  - 异常请求自动识别，OTel trace 全链路导出
  - 完整 prompt 落盘，可按团队 / 密钥动态开关
- **Agent 类型分析**
  - 自动区分 Anthropic 原生客户端（Claude Code / opencode 等）与 OpenAI 兼容调用方，无需调用方做任何声明
  - 请求量与输入 / 输出 token 消耗按类型分账，看清不同 Agent 各自的资源占用
  - 面板按分钟粒度呈现近一小时趋势
- **离群样本分析**
  - 自动扫描延迟、排队、KV 命中率、错误率等指标中的离群样本，异常自己浮出水面，不靠人工翻日志
  - 支持按密钥 / 模型 / 节点 / 团队四个维度下钻，直接定位异常源头
  - 结果按严重程度排序，最突出的问题排在最前

## 网关基础能力

- **多协议接入**：统一接入 20+ 上游服务商；litellm 密钥体系兼容
- **原生协议端点**：Anthropic `/v1/messages`（Claude Code / opencode 直连）；OpenAI Responses API `/v1/responses`（Codex CLI 直连）
- **模型路由**：公开模型、模型别名与 `"*"` 兜底路由
- **配置 DB 权威**：模型 / 套餐 / 别名 / 拦截规则 / 计费模板全部面板 CRUD、写完即生效；YAML 仅作首次 seed 与回滚工件
- **Web 管理面板**：密钥 / 模型 / 套餐 / 配额 / 日志 / 实时在途与统计
- **零停机热加载**：SIGHUP / API / 面板按钮触发
- **多实例**：共享 DB 零配置自适应（详见下方专节）

---

## 性能优势

- **单实例支撑超高 QPS** — 常规规模无需集群、无需横向扩展，一个进程即可承载大规模流量，部署与运维成本最小化
- **可观测全开不降级** — 全量请求日志写库、完整 prompt 落盘（自动压缩轮转）、OTLP 上报全部开启的情况下，网关自身开销依然可控：非流式 p50 约 10ms、p999 ≤ 36.5ms
- **高负载下延迟平稳** — 2000 RPS 压测下非流式延迟无明显劣化，瓶颈始终在上游推理而非网关
- **数据详见下方实测**，可一键复现

## 性能实测

测试环境：**kunpeng920**（ARM64）。使用 `test/` 下的 `mock-backend`（无推理延迟，仅返回 100~400 字符随机内容）与 `bench-client` 对网关压测。负载形态：**约 50K 输入上下文 + 输出 100~500 token**，**打开 prompt log 写盘 + OTLP 上报**（PostgreSQL 审计落库默认随 `database_url` 开启）。**所有数据单位均为 ms**。

### 非流式

| 目标 RPS | p50 | p90 | p99 | p999 | mean |
|---------|-----|-----|-----|------|------|
| 50    | 10.3 | 14.6 | 17.4 | 20.0 | 11.1 |
| 100   | 9.1  | 10.5 | 21.7 | 23.0 | 9.8 |
| 500   | 9.4  | 10.8 | 13.3 | 33.2 | 9.5 |
| 1000  | 9.6  | 11.0 | 22.8 | 34.6 | 9.8 |
| 2000  | 9.7  | 11.0 | 26.7 | 36.5 | 10.0 |

### 流式 TTFT（首 token 延迟）

| 目标 RPS | p50 | p90 | p99 | p999 | mean |
|---------|-----|-----|-----|------|------|
| 50    | 54.1 | 58.0 | 62.4 | 80.9 | 43.4 |
| 100   | 54.0 | 56.7 | 57.9 | 58.7 | 46.2 |
| 500   | 54.4 | 57.5 | 60.5 | 697.0 | 52.2 |
| 1000  | 65.3 | 99.0 | 169.0 | 5607.0 | 80.2 |
| 2000  | 87.3 | 281.0 | 1047.0 | 6295.0 | 155.0 |

### 流式 E2E（含 mock-backend 模拟 500 tps 吐 token，每请求约 200~1000ms）

| 目标 RPS | p50 | p90 | p99 | p999 | mean |
|---------|-----|-----|-----|------|------|
| 50    | 539 | 811 | 875 | 909 | 537 |
| 100   | 536 | 794 | 878 | 920 | 532 |
| 500   | 567 | 872 | 966 | 1235 | 571 |
| 1000  | 2373 | 6512 | 7794 | 8130 | 2996 |
| 2000  | 1564 | 7254 | 8839 | 9232 | 2822 |

**解读**：非流式 p50 全程稳定在 9~10ms，p999 ≤ 36.5ms——网关自身在压测下未成为瓶颈。流式 TTFT 在 500 RPS 内维持 ~54ms；1000 RPS 起出现排队，饱和拐点由首 token 阶段决定，后续吐 token 阶段未额外放大延迟。

> 复现方式见 [test/README.md](test/README.md)。

---

## 快速开始

两种部署方式：**SQLite 单机极简部署**（零外部依赖，本地开发 / 个人使用 / 单机小流量）与 **PostgreSQL 生产部署**（高性能生产环境、多实例）。

前置条件：Rust 1.75+（含 cargo）。

```bash
git clone https://atomgit.com/openeuler/gateway.git
cd gateway

cargo build --release
# 二进制位于 target/release/boom-gateway
```

**1. 编写最小配置** `config.yaml`（完整字段参考见 [config.example.yaml](config.example.yaml)，每个字段带注释；`database_url` 仅 PostgreSQL 方式需要，SQLite 方式由 `--sqlite` 覆盖）：

```yaml
model_list:
  - model_name: gpt-4o
    litellm_params:
      model: openai/gpt-4o
      api_key: os.environ/OPENAI_API_KEY

  # 兜底路由：匹配不到任何 model_name 的请求路由到这里
  - model_name: "*"
    litellm_params:
      model: openai/gpt-4o
      api_key: os.environ/OPENAI_API_KEY

general_settings:
  master_key: os.environ/MASTER_KEY
  database_url: os.environ/DATABASE_URL

server:
  host: 0.0.0.0
  port: 4000
```

**2. 启动**（二选一）

**方式 A：极简本地部署（SQLite）** — 零外部依赖，无需安装数据库：

```bash
export MASTER_KEY="sk-your-master-key"
export OPENAI_API_KEY="sk-..."

./target/release/boom-gateway --config config.yaml --sqlite
# 默认数据文件 ./data/boom.db（自动创建目录）；指定路径：--sqlite /path/to/boom.db
```

- 无需设置 `DATABASE_URL`：`--sqlite` 优先于 YAML 中的 `database_url` / 环境变量；首次启动自动建表并 seed YAML 配置
- 能力限制：单实例本地文件模式，不支持多实例；请求日志按天分区老化（request-log retention）不支持（仅 PostgreSQL 支持）
- 适用场景：本地开发、个人使用、单机小流量；高并发生产环境请使用下方 PostgreSQL 方式

**方式 B：生产部署（PostgreSQL）** — 前置条件：PostgreSQL 13+：

```bash
# 准备数据库：只需一个空库，启动时自动创建全部表
createdb boom_gateway
# 或：psql -U postgres -c "CREATE DATABASE boom_gateway;"

export MASTER_KEY="sk-your-master-key"
export DATABASE_URL="postgres://user:pass@localhost:5432/boom_gateway"
export OPENAI_API_KEY="sk-..."

./target/release/boom-gateway --config config.yaml
```

**3. 创建密钥并调用**：

```bash
# 通过面板 API 创建一个 API 密钥（响应中的明文密钥只显示一次，请立即保存）
curl -X POST http://localhost:4000/dashboard/api/admin/keys \
  -H "Authorization: Bearer $MASTER_KEY" \
  -H "Content-Type: application/json" \
  -d '{"key_alias": "alice"}'

# 像使用 OpenAI 一样使用网关
curl http://localhost:4000/v1/chat/completions \
  -H "Authorization: Bearer sk-your-new-key" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "gpt-4o",
    "messages": [{"role": "user", "content": "Hello!"}]
  }'
```

浏览器打开 `http://localhost:4000/dashboard` 进入管理面板（master key 以 admin 登录，API key 以普通用户登录）。

**容器部署** — 容器化部署方案正在完善中，当前请使用上述源码方式部署。

---

## 多实例部署

多个网关实例指向同一个 `database_url` 即自动组成多实例：实例注册、配置广播、限流计费同步零配置开启，单实例部署行为不变。多实例要求 PostgreSQL；SQLite 为单机文件模式，不支持多实例共享。

> **当前一致性边界（如实说明）**：限流 / 计费当前为**基础定时增量同步**（默认 60s，`quota_sync.interval_secs` 可调 30–600s），**不支持实时一致性**——同步周期内各实例的本地增量互不可见，跨实例超限判定存在至多一个周期的宽限窗口。判定口径默认取本地增量 + 自身上推的全局基数，需要纳入同伴增量时在面板 Quota 页打开 `decision_base_shared`（同样滞后至多一个周期）。业务配置广播 ≤5s，同为最终一致。

### 实例 id 与启动判重

- id 默认派生 `server.host:server.port`，跨重启保持稳定，承载配额水位与审计归因；`host: 0.0.0.0` 时派生值无机器区分度，多实例建议显式命名
- 启动时经共享 DB 单事务判重（心跳 15s、60s 判定过期）：与存活实例同 id → 启动失败并报出持有者信息；持有者已死 → 自动接管，无需人工清理

```yaml
server:
  host: 0.0.0.0
  port: 4000
  instance_id: gw-node-1   # 可选；缺省派生为 "host:port"
```

### 共享与本地

- **自动共享**：业务配置（≤5s 广播）、审计日志与数据看板（按实例归因与分解）、限流计费增量上推
- **实例本地**：并发上限、KVC 调度 trie、调度 / 流控统计、Logs 页运行时开关

### 接入新实例

复制部署 → 改 `server.host/port` 或显式配 `instance_id`（保证唯一）→ 指向同一 DB 启动，数据看板随即出现新实例条目。

---

## 项目结构

```
gateway/
├── Cargo.toml             Rust workspace 根（成员见 crates/）
├── crates/                全部 crate
│   ├── boom-core/         核心 trait 与公共类型（叶子依赖）
│   ├── boom-auth/         密钥认证（SHA-256 + DB + master key，litellm 兼容）
│   ├── boom-config/       YAML 配置解析 + 环境变量展开 + 字段 manifest
│   ├── boom-provider/     LLM Provider 实现（OpenAI / Anthropic / Bedrock 等）
│   ├── boom-routing/      DeploymentStore + AliasStore + 调度策略族
│   ├── boom-kvindex/      KV 前缀索引（自学习 Trie）
│   ├── boom-flowcontrol/  按 deployment 的流量控制（VIP 优先队列）
│   ├── boom-limiter/      滑动窗口限流 + 并发控制 + PlanStore
│   ├── boom-ctxaware/     客户端类型识别与统计
│   ├── boom-promptlog/    完整请求/响应落盘（JSONL）
│   ├── boom-audit/        请求日志读写
│   ├── boom-trace/        OTel trace 链路 + 延迟分布
│   ├── boom-stressmon/    压力监控
│   ├── boom-hooks-sdk/    Hook SDK
│   ├── boom-dashboard/    Web UI + REST API + JWT 认证
│   └── boom-main/         入口、路由、状态组装（二进制名：boom-gateway）
├── test/                  压测与测试工具（bench-client / mock-backend 等）
├── hook/                  pre_auth hook demo（独立 workspace）
├── misc/LB/               Pingora 负载均衡（可选前端，已容器化）
├── config.example.yaml    完整配置参考
└── docs/                  设计文档与 API 手册
```

## 技术栈

| 组件 | 技术 |
|-----------|-----------|
| 语言 | Rust（edition 2021） |
| HTTP 框架 | Axum |
| 异步运行时 | Tokio（多线程） |
| 数据库 | PostgreSQL（生产，sqlx 自动迁移）/ SQLite（单机极简，`--sqlite`） |
| 并发原语 | DashMap、ArcSwap |
| 计费 | rust_decimal |
| CLI | clap |
| 认证 | SHA-256 token 哈希、JWT 会话 |

## 文档

| 文档 | 说明 |
|----------|-------------|
| [USER_GUIDE.md](USER_GUIDE.md) | 用户操作手册：功能模块、参数配置、建议配置、运维操作 |
| [config.example.yaml](config.example.yaml) | 完整配置参考（每个字段带注释） |
| [docs/api-reference.md](docs/api-reference.md) | API 速查手册：全部端点 + curl 示例 |
| [docs/software-design.md](docs/software-design.md) | 软件设计：模块职责、特性清单、DB schema |
| [docs/architecture-overview.md](docs/architecture-overview.md) | 架构总览 |
| [docs/internal-request-flow.md](docs/internal-request-flow.md) | 内部请求流转详解 |
| [docs/kvc-aware-design.md](docs/kvc-aware-design.md) | KV 亲和路由早期设计（基于 ZMQ 订阅架构；现行为网关侧自学习 Trie，以 software-design.md 为准） |
| [misc/LB/README.md](misc/LB/README.md) | Pingora 负载均衡前端 |
| [CLAUDE.md](CLAUDE.md) | 开发指南与架构原则 |

## 许可证

木兰宽松许可证 v2（Mulan Permissive Software License v2，MulanPSL-2.0）。详见 [LICENSE](LICENSE) 与 <http://license.coscl.org.cn/MulanPSL2>。

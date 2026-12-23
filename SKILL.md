---
name: boom-gateway
description: 首次了解或部署 BooMGateway（Rust 构建的生产级 LLM API 网关）时使用。涵盖部署选型（SQLite / PostgreSQL / GaussDB）、快速上手、智能调度与可观测、常见问题。
---

# BooMGateway

## 项目定位
Rust 构建的生产级 LLM API 网关。单二进制部署：SQLite 零外部依赖即可运行，PostgreSQL 启动自动建表；全量审计 / 落盘 / OTLP 开启下仍保持高吞吐与低延迟，网关自身开销可控。围绕**面向 LLM 推理的智能调度与全链路治理**构建：相同会话前缀稳定命中上游 KV cache 以降低 TTFT，负载感知与健康自愈保障服务质量。

## 主要能力

**KVC 前缀亲和调度（`kvc_aware`）**
- 请求前缀（system + tools + messages）按 512B 分块、xxhash 建键，网关侧自学习前缀 trie：路由到某 worker 后记录该前缀，后续相同前缀请求即命中。
- 无需上游改造：不订阅 vLLM 事件、不调用 tokenize、不需要 tokenizer，即可复用上游前缀缓存。
- 打分 = 前缀命中率；冷请求并列 0 分由 round_robin 摊开；trie 由 LRU（`max_blocks`）+ TTL（`router_ttl_secs`）老化；`router_settings.schedule_policy` 可热切换。

**密钥亲和调度（`key_affinity`）**
- 同一 API key + 模型稳定落到同一 deployment，复用会话级缓存；短上下文（低于 `key_affinity_context_threshold`）走最低负载预热；绑定空闲 TTL 可配。

**负载感知与均衡**
- 实时负载：InFlightTracker（in-flight + 流控排队）+ 上下文占用，归一化 `load_pct`。
- `rebalance_threshold`（默认 20）：亲和节点利用率高出最低负载节点阈值时迁移 / 移交；kvc_aware 计入前缀丢失惩罚，避免命中抖动；迁移次数 60 分钟统计、面板查看。
- 反馈式自愈：连续失败熔断、探活自动离线 / 恢复、恢复后自动回流；`"*"` 兜底同样受保护。

**SLO 与延迟治理**
- 每个请求记录 TTFT、总耗时、排队时长、调度决策、KV 命中率，落库可查。
- 离群样本分析（IQR）按密钥 / 模型 / 节点 / 团队四维下钻，定位异常源头。
- 告警：节点自动离线、OTLP exporter 离线等事件（active / history 面板展示）。
- 流控与优先级：超限排队（队列超时 1200s）、VIP 密钥优先调度、上下文超限快速失败。

**基础接入与治理**：OpenAI `/v1/chat/completions` 等、Anthropic `/v1/messages`（Claude Code 直连）、Responses API `/v1/responses`（Codex CLI 直连）、20+ 上游、别名与 `"*"` 兜底；密钥 / 团队双层套餐限流（counts/tokens/costs + 并发 + 累计配额）与计费模板；Web 面板、热加载、多实例自动组网。

## 部署选型
| 场景 | 数据库 | 说明 |
|------|--------|------|
| 个人 / 小规模团队 | **SQLite** | 零外部依赖，`--sqlite`（默认 `./data/boom.db`），首次启动自动建表并 seed；仅单机，不支持多实例与请求日志分区老化 |
| 中大规模 / 多实例 | **PostgreSQL 13+** | 配 `database_url`（账号需建表权限），启动自动建全部表；多实例指向同一 DB 自动组网 |
| 更大生产集群 | **商用 GaussDB** | PG 兼容用 `postgres://`；M 兼容用 `gaussdb-m://`（需 TLS CA，见 `docs/operations/gaussdb-m.md`） |

## 快速部署（Rust 1.75+）
```bash
cargo build --release   # 产物 target/release/boom-gateway
```
最小 `config.yaml`（字段注释见 `config.example.yaml`；支持 `${VAR}` / `os.environ/VAR` 环境变量展开）：
```yaml
model_list:
  - model_name: gpt-4o
    litellm_params:
      model: openai/gpt-4o
      api_key: os.environ/OPENAI_API_KEY
  - model_name: "*"          # 兜底路由
    litellm_params:
      model: openai/gpt-4o-mini
      api_key: os.environ/OPENAI_API_KEY
general_settings:
  master_key: os.environ/MASTER_KEY
  database_url: os.environ/DATABASE_URL   # PostgreSQL 需要；--sqlite 时被覆盖
server:
  host: 0.0.0.0
  port: 4000
```
启动：
```bash
export MASTER_KEY=sk-xxx OPENAI_API_KEY=sk-...
./target/release/boom-gateway --config config.yaml --sqlite        # SQLite
createdb boom_gateway                                              # PG：先建空库（无 createdb 用 psql -c "CREATE DATABASE boom_gateway;"），启动自动建表/迁移
export DATABASE_URL=postgres://user:pass@host:5432/boom_gateway
./target/release/boom-gateway --config config.yaml                 # PostgreSQL
```
- 无 YAML 启动：设 `BOOM_MASTER_KEY` + `BOOM_DATABASE_URL`，业务配置全部来自 DB；SQLite 时只需 `BOOM_MASTER_KEY` + `--sqlite`。
- CLI：`-c/--config`、`--host`、`--port`、`--sqlite [PATH]`、`--reboot`（平滑重启）。
- 容器部署见 `deploy/docker/README.md`。

## 验证与首次使用
- 健康检查：`/health`（完整）、`/health/live`（存活）、`/health/ready`（DB 就绪）。
- 面板：`http://localhost:4000/dashboard`（master_key 以 admin 登录）。
- 创建密钥：`POST /dashboard/api/admin/keys`（Bearer master_key，body `{"key_alias":"alice"}`，可选 `plan_name`），明文只显示一次；`/keys/batch` 批量。
- 调用：像 OpenAI 一样请求：
```bash
curl http://localhost:4000/v1/chat/completions \
  -H "Authorization: Bearer $NEW_KEY" -H "Content-Type: application/json" \
  -d '{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}'
```

## 可观测与审计
- **请求审计**：每次请求落 `boom_request_log`，Dashboard Logs 页查询；异常按 `request_id` 定位。
- **Prompt log**：默认关闭，可热加载开关；按 `{dir}/{team_alias}/{key_hash}/log_NNNNNN.jsonl` 落盘（滚动 + gzip）；面板按 request_id / 团队 / 密钥查询（多实例自动跨实例拉取）；支持 excluded_keys/teams、capture_raw_upstream；老化 `PUT /admin/prompt-log/retention`。
- **Trace / 监控**：OTLP trace 导出；Stress 页压力时序；Agent 类型统计；进程日志 stdout JSON tracing。
- **Debug 错误录制**：Dashboard Debug 页抓上游错误响应体，`GET /dashboard/api/admin/debug/errors/{request_id}` 查看。
- 退出流程：`SIGTERM` / Ctrl+C 触发平滑退出，勿 `SIGKILL`（最多丢 10 分钟限流计数）。

## 多实例
- 要求 PostgreSQL；指向同一 `database_url` 自动组网。
- 实例 id 默认 `host:port`，多实例建议显式 `server.instance_id`；启动时 DB 事务判重（心跳 15s，60s 过期），同 id 存活则拒绝启动。
- 共享：业务配置（≤5s 广播）、审计日志、限流计费增量（默认 60s，`quota_sync.interval_secs` 30~600s，最终一致非实时）；本地：并发上限、KVC trie、调度统计。

## 常见问题
1. **DB 是业务配置唯一运行时权威**：`model_list`、别名、套餐、拦截规则、计费模板仅在全新空库首次 seed；之后手改 YAML + reload 无效，必须走 Dashboard CRUD（写完即生效）。
2. **进程级配置在 YAML**：server、router 调度参数、prompt_log、trace、hooks，改后需 SIGHUP / reload。
3. **`"*"` 是真实 model_name 兜底路由**；全权限判定看 key 的 `models` 为空或含 `all-team-models`。
4. **SQLite** 单机不支持多实例与 request-log 分区老化。
5. 未配 `database_url` 可启动，但 key 鉴权、套餐、审计、Dashboard 写依赖 DB，生产务必配置；`--config` 模式下 `DATABASE_URL` 环境变量不会自动读取，必须经 YAML 的 `database_url` 字段引用。
6. 配置快照导出 / 回写（Dashboard Config）为手动灾备操作；升级 / 回退二进制前建议先回写一次。

## 深入文档
字段/运维见 `USER_GUIDE.md`、`config.example.yaml`；API 见 `docs/api-reference.md`；架构见 `docs/`。

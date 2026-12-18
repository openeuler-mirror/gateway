<div align="center">
  <img src="misc/logo.svg" alt="BooMGateway" width="360">
  <br><br>
  <strong>High-Performance LLM API Gateway</strong>
</div>

[中文](README.md) | **English**

A production-grade LLM API gateway built in Rust. It unifies 20+ upstream providers (OpenAI, Anthropic, Gemini, Bedrock, vLLM, Ollama, ...), stays compatible with the litellm key system, and ships its own rate limiting, plans, billing, traffic governance, web dashboard, auditing, and full prompt logging. Its core differentiator: **intelligent scheduling optimized for vLLM prefix caching** — session-prefix affinity, key affinity, semantic routing, and feedback-driven load balancing.

[![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange)](https://www.rust-lang.org/)
[![License: MulanPSL v2](https://img.shields.io/badge/License-MulanPSL%20v2-green.svg)](LICENSE)

---

## Intelligent Scheduling

Scheduling policies are pluggable and hot-swappable (`router_settings.schedule_policy`), implemented entirely on the gateway side with zero intrusion into upstreams. The goal: route every request to the right node at the lowest latency and cost.

- **Session-prefix affinity (`kvc_aware`)**
  - Requests sharing a conversation prefix land where the upstream KV cache already holds it — significantly lower TTFT
  - Balances cache benefit against node load: prefer the node with the most cache hits, but never pile onto an overloaded one
  - No vLLM event subscription, no upstream changes required
- **Key affinity (`key_affinity`)**
  - Requests from the same key + model stick to the same node, maximizing upstream session-level cache reuse
  - Automatic migration and rebalancing when node load becomes uneven
- **Feedback-driven load balancing**
  - Node selection driven by real-time load and health — requests never pile onto hotspots
  - Dominant nodes hand off traffic automatically; overloaded nodes are bypassed automatically
  - Migration and rebalancing are observable in the dashboard
- **Unhealthy node governance**
  - Automatic circuit breaking on consecutive failures, active probing with automatic off-line/recovery, and automatic re-entry after recovery — no manual intervention
  - The `"*"` fallback deployment is equally protected

## Traffic Governance & Observability

- **Flow control**
  - Over-limit requests queue instead of being rejected, with VIP keys served first
  - Oversized requests fail fast without dragging down the queue
  - Slots release automatically on completion or client disconnect — no leaks
- **3-dimensional rate limiting & billing**
  - Key / team two-layer plans with independent counts / tokens / costs limits
  - Lifetime cumulative quotas and time-of-day schedules that switch automatically, even across midnight
- **End-to-end observability**
  - Per-request TTFT, duration, queue wait, scheduling decision, and KV hit ratio are all persisted and queryable
  - Anomalous requests are flagged automatically; OTel traces export the full chain
  - Full prompt logging, dynamically toggleable per team / key
- **Agent type analysis**
  - Automatically distinguishes Anthropic-native clients (Claude Code / opencode, etc.) from OpenAI-compatible callers — no client-side declaration needed
  - Request volume and input / output token consumption split by agent type, showing who actually burns the capacity
  - Minute-by-minute trends over the last hour, visualized in the dashboard
- **Outlier sample analysis**
  - Automatically scans latency, queueing, KV hit ratio, error rate, and more for outliers — anomalies surface themselves instead of requiring log dredging
  - Drill down along four dimensions: key / model / node / team, pinpointing the source directly
  - Results ranked by severity so the worst offenders come first

## Gateway Fundamentals

Unified access to 20+ upstream providers; litellm key-system compatibility; native Anthropic `/v1/messages` (works with Claude Code / opencode); OpenAI Responses API (`/v1/responses` + `/responses` alias — Codex CLI works out of the box: `namespace` tools auto-flattened, hosted built-ins dropped leniently with an `x-boom-dropped-tools` response header, stateful `previous_response_id` continuation); public models, model aliases, and `"*"` fallback routing; DB-authoritative business config (models / plans / aliases / block rules / cost templates are all managed via dashboard CRUD, effective immediately — YAML serves only as first-boot seed and rollback artifact); web dashboard (keys / models / plans / quotas / logs / real-time in-flight & stats); zero-downtime hot reload via SIGHUP / API / dashboard button.

---

## Performance Advantages

- **Single instance handles extreme QPS** — ordinary scale needs no cluster and no horizontal scaling; one process carries the traffic, minimizing deployment and ops cost
- **Observability fully on, no degradation** — with full request-log DB writes, complete prompt logging (automatic compression & rotation), and OTLP reporting all enabled, gateway overhead stays modest: non-streaming p50 ~10ms, p999 ≤ 36.5ms
- **Stable latency under high load** — at 2000 RPS the non-streaming latency shows no meaningful degradation; the bottleneck stays upstream at inference, never the gateway
- **Figures below are measured**, and reproducible with one command

## Benchmarks

Environment: **kunpeng920** (ARM64). Load generated by `mock-backend` (no inference latency, returns 100–400 chars of random content) and `bench-client` from `test/`. Workload: **~50K input context + 100–500 output tokens**, **with prompt-log disk writes + OTLP reporting enabled** (PostgreSQL audit logging is on by default once `database_url` is set). **All figures in ms**.

### Non-streaming

| Target RPS | p50 | p90 | p99 | p999 | mean |
|---------|-----|-----|-----|------|------|
| 50    | 10.3 | 14.6 | 17.4 | 20.0 | 11.1 |
| 100   | 9.1  | 10.5 | 21.7 | 23.0 | 9.8 |
| 500   | 9.4  | 10.8 | 13.3 | 33.2 | 9.5 |
| 1000  | 9.6  | 11.0 | 22.8 | 34.6 | 9.8 |
| 2000  | 9.7  | 11.0 | 26.7 | 36.5 | 10.0 |

### Streaming TTFT (time to first token)

| Target RPS | p50 | p90 | p99 | p999 | mean |
|---------|-----|-----|-----|------|------|
| 50    | 54.1 | 58.0 | 62.4 | 80.9 | 43.4 |
| 100   | 54.0 | 56.7 | 57.9 | 58.7 | 46.2 |
| 500   | 54.4 | 57.5 | 60.5 | 697.0 | 52.2 |
| 1000  | 65.3 | 99.0 | 169.0 | 5607.0 | 80.2 |
| 2000  | 87.3 | 281.0 | 1047.0 | 6295.0 | 155.0 |

### Streaming E2E (mock-backend simulating 500 tps token emission, ~200–1000ms per request)

| Target RPS | p50 | p90 | p99 | p999 | mean |
|---------|-----|-----|-----|------|------|
| 50    | 539 | 811 | 875 | 909 | 537 |
| 100   | 536 | 794 | 878 | 920 | 532 |
| 500   | 567 | 872 | 966 | 1235 | 571 |
| 1000  | 2373 | 6512 | 7794 | 8130 | 2996 |
| 2000  | 1564 | 7254 | 8839 | 9232 | 2822 |

**Reading**: non-streaming p50 stays at 9–10ms with p999 ≤ 36.5ms — the gateway itself is not the bottleneck under load. Streaming TTFT holds ~54ms up to 500 RPS; queuing appears from 1000 RPS, with saturation determined at the first-token stage — token emission adds no further amplification.

> Reproduce with the toolchain in [test/README.md](test/README.md).

---

## Getting Started

Two deployment modes: **minimal local deployment with SQLite** (zero external dependencies; local development / personal use / single-node low traffic) and **production deployment with PostgreSQL** (high-performance production, multi-instance).

Prerequisites: Rust 1.75+ (with cargo).

```bash
git clone https://atomgit.com/openeuler/gateway.git
cd gateway

cargo build --release
# binary at target/release/boom-gateway
```

**1. Write a minimal `config.yaml`** (see [config.example.yaml](config.example.yaml) — the full reference with every field commented; `database_url` is only needed for PostgreSQL mode — SQLite mode overrides it via `--sqlite`):

```yaml
model_list:
  - model_name: gpt-4o
    litellm_params:
      model: openai/gpt-4o
      api_key: os.environ/OPENAI_API_KEY

  # Fallback route: requests matching no model_name land here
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

**2. Start** (choose one)

**Option A: minimal local deployment (SQLite)** — zero external dependencies, no database server required:

```bash
export MASTER_KEY="sk-your-master-key"
export OPENAI_API_KEY="sk-..."

./target/release/boom-gateway --config config.yaml --sqlite
# defaults to ./data/boom.db (parent dirs auto-created); custom path: --sqlite /path/to/boom.db
```

- No `DATABASE_URL` needed: `--sqlite` takes precedence over `database_url` in YAML / env; first start auto-creates tables and seeds the YAML config
- Limitations: single-instance local file mode — multi-instance sharing is not supported; per-day partitioned request-log retention is not supported (PostgreSQL only)
- Intended for local development, personal use, single-node low traffic; use PostgreSQL below for high-concurrency production

**Option B: production deployment (PostgreSQL)** — prerequisite: PostgreSQL 13+:

```bash
# Prepare the database: an empty database is enough; all tables are created at startup
createdb boom_gateway
# or: psql -U postgres -c "CREATE DATABASE boom_gateway;"

export MASTER_KEY="sk-your-master-key"
export DATABASE_URL="postgres://user:pass@localhost:5432/boom_gateway"
export OPENAI_API_KEY="sk-..."

./target/release/boom-gateway --config config.yaml
```

**3. Create a key and make a call**:

```bash
# Create an API key via the dashboard API (the plaintext key is shown once — save it immediately)
curl -X POST http://localhost:4000/dashboard/api/admin/keys \
  -H "Authorization: Bearer $MASTER_KEY" \
  -H "Content-Type: application/json" \
  -d '{"key_alias": "alice"}'

# Use the gateway just like OpenAI
curl http://localhost:4000/v1/chat/completions \
  -H "Authorization: Bearer sk-your-new-key" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "gpt-4o",
    "messages": [{"role": "user", "content": "Hello!"}]
  }'
```

Open `http://localhost:4000/dashboard` in a browser for the management dashboard (log in as admin with the master key, or as a regular user with an API key).

**Container deployment** — the containerized deployment is being finalized; use the source-based options above for now.

---

## Project Layout

```
gateway/
├── Cargo.toml             Rust workspace root (members under crates/)
├── crates/                All crates
│   ├── boom-core/         Core traits & shared types (leaf dependency)
│   ├── boom-auth/         Key authentication (SHA-256 + DB + master key, litellm-compatible)
│   ├── boom-config/       YAML parsing + env expansion + field manifest
│   ├── boom-provider/     LLM provider implementations (OpenAI / Anthropic / Bedrock, ...)
│   ├── boom-routing/      DeploymentStore + AliasStore + scheduling policies
│   ├── boom-kvindex/      KV prefix index (self-learning trie)
│   ├── boom-flowcontrol/  Per-deployment flow control (VIP priority queue)
│   ├── boom-limiter/      Sliding-window rate limiting + concurrency + PlanStore
│   ├── boom-ctxaware/     Client-type detection & stats
│   ├── boom-promptlog/    Full request/response logging (JSONL)
│   ├── boom-audit/        Request audit log
│   ├── boom-trace/        OTel traces + latency distribution
│   ├── boom-stressmon/    Stress monitoring
│   ├── boom-hooks-sdk/    Hook SDK
│   ├── boom-dashboard/    Web UI + REST API + JWT auth
│   └── boom-main/         Entry point, routing, state assembly (binary: boom-gateway)
├── test/                  Benchmark & test tooling (bench-client / mock-backend, ...)
├── hook/                  pre_auth hook demo (standalone workspace)
├── misc/LB/               Pingora load balancer (optional frontend, containerized)
├── config.example.yaml    Full configuration reference
└── docs/                  Design docs & API manual
```

## Tech Stack

| Component | Technology |
|-----------|-----------|
| Language | Rust (edition 2021) |
| HTTP framework | Axum |
| Async runtime | Tokio (multi-threaded) |
| Database | PostgreSQL (production, sqlx auto migrations) / SQLite (minimal single-node, `--sqlite`) |
| Concurrency | DashMap, ArcSwap |
| Billing | rust_decimal |
| CLI | clap |
| Auth | SHA-256 token hashing, JWT sessions |

## Documentation

| Doc | Description |
|----------|-------------|
| [USER_GUIDE.md](USER_GUIDE.md) | User guide: feature modules, configuration, recommendations, ops |
| [config.example.yaml](config.example.yaml) | Full configuration reference (every field commented) |
| [docs/api-reference.md](docs/api-reference.md) | API quick reference: all endpoints + curl examples |
| [docs/software-design.md](docs/software-design.md) | Software design: module responsibilities, feature inventory, DB schema |
| [docs/architecture-overview.md](docs/architecture-overview.md) | Architecture overview |
| [docs/internal-request-flow.md](docs/internal-request-flow.md) | Internal request flow in detail |
| [docs/kvc-aware-design.md](docs/kvc-aware-design.md) | Early KV-affinity routing design (ZMQ-subscription based; current behavior is the gateway-side self-learning trie — see software-design.md) |
| [misc/LB/README.md](misc/LB/README.md) | Pingora load-balancer frontend |
| [CLAUDE.md](CLAUDE.md) | Development guide & architecture principles |

## License

Mulan Permissive Software License v2 (MulanPSL-2.0). See [LICENSE](LICENSE) and <http://license.coscl.org.cn/MulanPSL2>.

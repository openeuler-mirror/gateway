# 通用回退（Rollback）调度设计

> 状态：草案 v6（2026-11-26 精简定稿候选）
> **唯一 rollback 设计文档**（取代已删除的 context-rollback-design.md——2026-11-11 定稿、PR1-5 已上线——与 availability 草案）。
> 命名：机制统一 **rollback（回退）**，与 `boom-rollback` crate / `router_settings.rollback` / `RollbackStats` / Debug「Rollback」子页配套；无 fallback / chain 命名；stage1 / stage2 仅为执行步骤描述。
> 原则：**每请求 ≤3 次上游尝试**（原呼 + 同模型 1 + 跨模型 1），平铺无递归，最坏路径可静态枚举。

---

## 1. 统一模型

**问题**（两代合流）：① 上下文放错实例——>200K 请求落到 200K 实例，上游 400 → 网关映射 502 → agent 误重试，实测失败往返 4.1s；② 实例故障不救援——连接失败 / 5xx / 超时 / 200-坏body 一次失败直返 502。

```
rollback = 两次尝试：stage1（同模型最优候选）→ stage2（跨模型回退目标最优候选）
触发     = provider 调用 Err（admission 阶段，任何 SSE 字节发出之前）——不分类，全部进入
选择     = 声明档位降序（1M > 200K，未声明最低档）→ 桶内现有策略管道
```

- **触发不分类**：任何 `Provider` 调用 Err（ProviderError / UpstreamTimeout / UpstreamParseError / UpstreamError 任意非 2xx）都进链；网关侧拒绝（认证/限流/流控/ingress）天然不在 provider Err 分支；
- **防递归**：stage2 结果不进任何回退决策；目标模型的回退目标不被跟随；
- **流式安全**：仅 admission 阶段 Err（`chat_stream` 返回 Err 即未发出字节）；流中错误帧不重试；
- **入口**：3 个 chat 入口（`chat_completions_inner` / `messages` / `responses`）；非 chat 端点不做；
- **错误分类仅三个用途**：分派候选集（§2）、最终错误 400 透传识别（§4.1 收口）、stage2 上下文能力门（§4.2）。

### 1.1 流程

```
Err(e) 首呼（rollback_capable（§3.3），借用重试路径）:
  stage1 同模型: cands = 本池 − 失败实例 → 档位降序分桶（§2）→ 最高非空桶 → 策略管道选择
    ├─ Ok → 结束（身份重绑）
    ├─ Err(e2) → stage2
    └─ 无候选（单实例池）→ 直达 stage2
  stage2 跨模型: 前提 = 回退目标已配（§3.2）且目标池有候选（按 §2 错误类别）且未门拦（§4.2）
    目标池 → 同排序 → 同选择（空 prefix_bytes）
    ├─ Ok → 结束
    └─ Err(e3) → 返回最后错误
    （未配 / 无候选 / 门拦 → 返回 e2）
  最终错误 → finalize（§4.1 错误收口行）
```

### 1.2 "≤3 次"的可达与收敛

```
池 A = {A1(200K), A2(1M)}，A 的回退目标 = 模型 b；池 B = {B1(1M)}：
  第 1 次 原呼 A1 → 连接拒绝    第 2 次 stage1 A2 → 5xx    第 3 次 stage2 B1 → 成功，客户端无感
```

收敛条件：单实例池（直达 stage2，≤2 次）；目标未配或目标池空（≤2 次）；stage2 门拦；任一跳成功即止。

## 2. 候选与排序（按错误类别）

```
rank(candidate) = max_context_tokens 声明值（1M > 200K）
选择流程         = 候选 − 失败实例 → 档位降序分桶（未声明最低档）→ 最高非空桶
                 → 桶内跑现有策略管道（rr / key_affinity / kvc + rebalance 原样）
```

| 错误类别 | 候选集 | 无声明池 |
|---|---|---|
| **可用性错误**（非上下文） | 池内全部其他实例（声明分桶降序，未声明最低档） | **生效**——"实例坏了换实例"不需要能力声明，配置只影响优先级 |
| **上下文错误** | 池内**已声明实例**——声明 = 上下文能力证明，未声明实例不作上下文回退目标（失败在未声明实例上 → 全部声明实例可救，现状"救"方案延续）。**stage1 门（2026-11-28 三次拍板）**：解析出 requested 时，声明候选按 tier ≥ requested 过滤——同档可证必败不重试；**B 延伸兜底**：门后候选为空时仅取未声明实例（被门拦的声明实例不回来），普通排序试一次；**stage2 同构门**（§4.2） | 多实例池上下文错误：声明门内优先 → 池内兜底 → stage2 → 400 透传 |

- 纯静态零运行时状态（无计数器/TTL/AppState 新增/health_monitor 改动）；桶内复用既有策略管道；新声明维度 = rank 元组加项；
- **已知取舍**：回退流量压向最优秀（最稀缺）实例；210K 请求落 1M 而非 500K。备选：context 恢复"≥requested 最小层"或全局"同档优先"。

## 3. 配置面与可用性推导

### 3.1 两个配置，无任何开关（U15）

可用性完全由两个配置**推导**，Debug Pool States 展示推导结果；YAML patterns 仅服务 400 透传识别（原 `rollback.context.patterns` 改名 + serde alias 兼容；内置默认覆盖 GLM/vLLM/Anthropic）：

```yaml
router_settings:
  rollback:
    patterns: [ ... ]
```

### 3.2 回退目标——模型级多目标表（新增；U12 修订 2026-11-28 多目标）

**一个模型可配多个回退目标**（复合 PK `(model_name, target_model)` 防重复对；不做 per-row 列——组内分歧值 / 聚合猜生效值 / 删行丢配置三处坏味道）：

- 表：`boom_model_rollback_target(model_name TEXT, target_model TEXT, priority INT DEFAULT 0, updated_at, PRIMARY KEY(model_name, target_model))`（boom-routing 所有）；存量单值表由 `migration_upgrade_rollback_target_multi` 升级（旧行保留为 priority=0）；
- 写路径：`AdminCommand::SetModelRollbackTarget { model_name, targets: Option<Vec<String>> }`（单字符串向后兼容）→ 校验（每个目标**存在、≠ 本模型、≠ "\*"**；保序去重 = 首现保留）→ DELETE 本模型全部行 + INSERT 顺序优先级 → bump `CATEGORY_ROUTING` → 内存 `rollback_targets: DashMap<String, Vec<String>>` 更新，**不重建 Provider**；
  - "存在"口径 = `deployment_count > 0`（不能用 `contains()`——删空组的空 key 因通配抑制仍存留）；
  - stage2 目标选择：优先序（priority 升序）逐目标过 `ctx.perm_gate`（U18 权限链内化），取首个放行者；
- **级联清理**（组从非空变空 = 触发事件）：`DELETE ... WHERE model_name = <空组> OR target_model = <空组>` → 内存同步 → bump；删除响应/日志列出被清理引用名单（非静默）——防同名模型重建时旧引用"复活"接通；直改 DB 残余悬空由 Pool States ⚠ 防御渲染兜底；
- 读路径：`deployment_store.rollback_targets_of(model)`（目标是模型级属性，不做 Provider trait 盖章）；
- UI：编辑弹窗「Rollback 配置」卡可搜索多选（排除本模型与 "\*"）；Pool States 能力标签按 **any-target** 判定（任意目标有在线实例即 stage2 ✓）；
- 多实例：CATEGORY_ROUTING bump → watcher 对账分支 per-key 增量替换该表（U19，无 clear 空窗）；
- **YAML 节 `rollback_targets`（模型 → 目标映射，单字符串或数组）**：①seed 源——首启空表导入（marker 门控，同 model_list 语义）；②无 DB 模式的运行时源（mem map 注入，stage2 可用）；③有 DB 时 inert（reload 忽略）；④**导出/回写快照携带本节**（灾备恢复工件，空表移除键防复活）。

### 3.3 参与信号与克隆成本门

```
可用性回退参与 = 本池 ≥2 在线实例      —— 无需任何配置，全未声明池也生效（U16）
上下文回退参与 = 本池存在声明实例      —— 声明 = 上下文能力证明
stage2 参与    = 回退目标已配
chain_capable  = 本池 ≥2 在线实例 || 回退目标已配   ← 链武装门（声明单独不武装链）
```

（历史注记：`rollback_enabled` 池开关在早期设计存在，实现期已由 `migration_drop_rollback_enabled` 删除——参与改为声明制；本设计无任何开关。）

**请求传递契约（U17，2026-11-30）**：`Provider::chat*` 改为**借用** `&ChatCompletionRequest`——调用方（handler）保持所有权，首呼与 stage1 重试零深拷贝；每个已触发 hop 的错误路径仅付一次 body 拷贝（重绑上游自定义头，RB-002 语义），跨模型重试的模型名改写由 provider 序列化时完成。旧实现每请求预克隆一份（能力池全量付费）已删除——回退链的稳态成本只剩 `rollback_targets_of`（一次 DashMap 读）+ 门算术。

## 4. 执行链

### 4.1 衔接点（2026-12-14 重构：attempt 统一入口）

三个 chat 入口（chat_completions / messages / responses）改为**各调一次 `boom_main::dispatch::attempt()`** —— 统一入口拥有每跳的完整调用生命周期：流控槽获取/换持 → provider 调用（首跳 verbatim、重试跳 header 重绑克隆）→ **调用结果时刻的健康入账**（Err 报该跳部署、Ok 复位服务部署）→ stats 终态 → 咨询 planner。stage1/stage2 是 planner 产出的**数据**（hop 票据 + 候选集），不再是 boom-rollback 里的代码路径；boom-rollback 瘦身为纯决策库（无 async、无 provider 调用、无流控、无健康调用，甩掉 flowcontrol 依赖）。`rb_fail!/rb_rebind!` 宏消亡，Err 终态退化为纯上报宏 `rb_terminal!`（零健康调用——每跳失败已在入口入账）。首跳流控获取随迁入 attempt（queue_wait DFX 经 Outcome 带出）；inert 池不再分支——planner 能力门静默 Stop（trigger 零计数）。boom-main 增设 lib target（dt-test 可驱动统一入口做覆盖率）：

| 衔接点 | 处理 |
|---|---|
| 流控 | 复用 `swap_fc_guard`；stage1→stage2 换持（释放上一槽位，acquire 新实例） |
| 计费 | plan_charge 在 provider admission 成功后 commit → 回退先于 commit，**天然不双计费**；跨模型 cost template 按实际服务 deployment 计 |
| 错误收口 | `finalize_error` 作用于**最终错误**：命中上下文模式 → 502→400 透传（保 message）；否则原样（U10） |
| 审计 | deployment_id = 最终实例；schedule_policy 后缀带 stage：stage1 = `+rollback`（不变）、stage2 = `+rollback-cross`（含 `+rollback` 子串 → 现有 ILIKE 筛选兼容）；失败路径不加标记（与现状一致，stage 由 stats/trace 覆盖） |
| trace | `rollback { stage: same/cross, from, to, error_class, ms }` **逐跳记录**（链 A1→A2→B1 记两条，中间跳不丢；attribute `boom-gateway.rollback.stage`） |
| kvc 记忆 | stage1 带 prefix_bytes 正常走（Err 零记录不变）；stage2 **传实际 prefix_bytes**（U7 修订：跨模型 trie 亲和有意义——同前缀的 stage2 重试偏向已缓存实例）；**记录在目标模型的 trie**（serving_model 区分，源模型不记死条目） |
| 权限 | 跨模型回退**必须经 key 模型白名单**（`check_model_access`——覆盖 public/private/team-ACL/wildcard/alias/master；无权限 → stage2 拦截，`s2_permission_denied` 计数，客户端收到 stage1 原始错误——权限是内部路由决策）。**U9 修订 2026-11-28；再修订 2026-11-30（U18）**：过滤从 handler 成功路径**移入链内**（attempt stage2 触发时经 `ctx.perm_gate` 执行）——成功路径零权限检查、计数器只随链触发增长（不变式②恒成立），无限制 key 也不再绕过私有目标 ACL（RB-010 红绿验证） |
| 延迟预算 | 最坏 3 次尝试；context 类失败往返秒级（实测 4.1s），最坏 ~12s+——有界，avg_ms 监控 |
| **健康检测** | **每跳失败时刻入账**（Err → `record_request_failure(该跳部署, 原始错误)`，先于任何恢复决策；Ok → `reset_request_failure(服务部署)`）。被救回的失败照常计数、中途断连不再丢信号、中间跳独立累积互不清零（2026-12-14 拍板，playbook 坑 3b 的落地）；`is_deployment_failure` 过滤保持（实例类错误才计数，瞬态 5xx/超时/超限不摘实例）。回退链（planner）与健康模块零调用边——解耦由统一入口串联 |

### 4.2 stage2 上下文能力门（唯一的 context 专项残留）

origin 为上下文错误且解析出 `requested_tokens` 时启用（其余错误不设门，候选集照 §2）：

| 目标池状态 | 判定 | 依据 |
|---|---|---|
| 目标最大声明档 ≥ requested | 放行 | 有合格档 |
| 目标池全部未声明 | **放行**（候选回退到全实例，普通排序尝试一次） | B 案（2026-11-28 拍板，恢复最初方案）：跨模型的未声明 = 真实能力未知（不同模型的实际上限可能远大于源池）；预算有界（单次）。stage1 侧同日二次拍板延伸同构规则（§3）——异质池里“同池≈同配置”不成立 |
| 目标最大声明档 < requested | 跳过（gate_skipped 计数 → 返回 e2 → finalize） | 唯一能证明必然失败的情形 |
| requested 解析失败 | 放行（候选 = 目标池声明实例，全未声明时回退全实例；档位最优优先） | 无数值可比较，不拦截 |

成本：复用既有识别器（已上线），3 行判断。

## 5. 记忆跟随（机制不变，自旧文档 §7 吸收）

| 策略 | 第二次 select 的记忆行为 |
|---|---|
| rr | 无记忆（纯 `counter % len`）——残余缺口：无状态轮询可能再撞失败实例，v1 接受 |
| key_affinity | fall-through **重绑** key→最终实例（幂等 rebind；`on_outcome` 结果回调修 len==1 短路不重绑的 100% 回撞陷阱——已上线） |
| kvc_aware | **Ok 记录（PR2，已上线）**：trie 记录 = provider Ok 后，失败不学习 → 回退胜出不经过 tie；stage2 空 prefix_bytes 不记 trie |

- rebalance 语义 = 分发时转向，非队列迁移；第二跳是目标池封闭候选，结构上压不回旧池；
- **残余交互（v1 接受）**：下一轮全池正常路由时 rebalance 可能改判回失败实例 → 该轮多付一次失败往返；正确性无损（回退兜得住）、亲和信号正确（失败恒 0 分）。实测频繁再议候选收缩或调阈值。

## 6. 可观测

### 6.1 运行时记录与 stage 维度

| 通道 | 内容 |
|---|---|
| **RollbackStats**（Debug 页 `GET /admin/stats/rollback`） | 全局计数 + per-model 树（error_codes / deploys 边 / avg_ms）。**stage 维度**：`record_*` 加 `stage: FallbackStage` 参数；`deploys` key 在 edge 段插入 stage——现有格式 `{event}:{code}|{edge}` → **`{event}:{code}|{stage}:{edge}`**（如 `retry_success:HTTP_500|cross:A1→B1`；仅重试边事件带 stage，入口事件保持原格式）；per-model 增 `cross_selected / cross_success` 子计数；snapshot 新增字段向后兼容 |

运行时卡片（stage1/stage2 两跳各一行 + 链结局汇总行 + 页脚自检；数字满足两条不变式）：

```
┌─ Rollback Stats（全局 · 进程生命周期累计）─────────────────────────┐
│ 触发 1,204                                                        │
│   stage1（同模型）: 选中 1,180 = 成功 1,102 · 失败 71 · guard 7   │
│                     无候选 24（单实例池 → 直达 stage2）            │
│   stage2（跨模型）: 进入 95 = 选中 71 = 成功 33 · 失败 36 · guard 2│
│                     未进 24（目标未配 12 · 目标池空 8 · 门拦 4）   │
│                     （未进含权限拦截：s2_permission_denied，链内计数）│
│ 链结局: 成功 1,135（stage1 1,102 + stage2 33） · 失败 69          │
│         失败中 44 以 400 透传（命中上下文模式），25 以 502 直返   │
│ 链外直拒 400 透传 7（链未武装池直拒，不经链、不计入未救回分类）   │
│ 自检: ① 触发 = stage1选中 + stage1无候选                         │
│       ② stage1失败 + stage1无候选 = stage2选中 + stage2未进       │
│       ③ 选中 = 成功+失败+guard+取消（取消=客户端断开，Drop 兜底） │
└──────────────────────────────────────────────────────────────────┘
```

（stage 维度的读法：stage1 行 / stage2 行就是"回退发生在哪一跳"的全局分布——1,102 次回退在 stage1 成功、33 次在 stage2 成功；per-model 的 `same/cross` 边是逐实例对的归因。）

- trace：`rollback { stage, from, to, error_class, ms }` **逐跳记录**（attribute `boom-gateway.rollback.stage`）；
- 审计：schedule_policy 后缀带 stage（§4.1）；prompt log / 请求日志不新增字段（deployment_id = 最终实例，message 含最终上游原始 body）；
- Debug 子页保持现名「Rollback」；池头徽标语义更新（`○ 无回落目标` = <2 实例且未配目标；`⚠ 混配` 徽标废除）；保留识别器"校准提示"。

### 6.2 Debug 页 Pool States（rb-tree 三标签）

沿用现有 rb-tree 形态（树头 = 模型名 + 状态徽标；展开 = 实例字段行）。树头一行三个**能力标签**——展示模型在 rollback 下的实际能力，不是"配置了啥就显示啥"；声明明细在实例级（现状已有），运行数字由现有运行时统计区承载，配置面板不混排：

| 标签 | ✓ | ✗ | 判定 |
|---|---|---|---|
| stage1 | `stage1 ✓` | `stage1 ✗ 单实例` | ≥2 在线实例（可用性回退，无配置前提） |
| context | `上下文回退 ✓` | `上下文回退 ◐ 未声明兜底` / `上下文回退 ⚠ 仅跨模型→{目标}` / `上下文回退 ✗ 单实例` | **4 态**（stage1 B 延伸后）：full（声明 ≥2）/ fallback（多实例但声明 ≤1——未声明兜底一次）/ none（单实例池）；none 且 stage2 ✓ → ⚠ 仅跨模型（内联目标名）；“无声明”不再是 ✗（兜底覆盖） |
| stage2 | `stage2 ✓`（目标池全未声明时 `(普通排序)`） | `✗ 未配` / `✗ 0实例` / `⚠ 目标已不存在` | 目标已配 && 目标池候选非空 |

```
▸ glm-5.3      stage1 ✓ · 上下文回退 ✓ · stage2 ✓→glm-air
    air-1   max_context_tokens 200K · rollback_targets → glm-air
    air-2   max_context_tokens 1M · rollback_targets → glm-air
    air-3   max_context_tokens — · rollback_targets → glm-air   ← 未声明：可用性最低档候选；B 延伸后兼作上下文兜底
▸ glm-mixed    stage1 ✓ · 上下文回退 ◐ 未声明兜底 · stage2 ✓→glm-air     ← 声明=1 + 未声明混池
▸ nas-mini     stage1 ✗ 单实例 · 上下文回退 ⚠ 仅跨模型→big · stage2 ✓→big  ← 单实例池，靠 big 救（B 案含普通排序）
▸ deepseek-v4  stage1 ✗ 单实例 · 上下文回退 ⚠ 仅跨模型→rb-b · stage2 ✓→rb-b
▸ v4-edge      stage1 ✓ · 上下文回退 ◐ 未声明兜底 · stage2 ✗ 未配
▸ legacy-7b    stage1 ✗ 单实例 · 上下文回退 ✗ 单实例 · stage2 ✗ 未配
▸ rb-mix      stage1 ✓ · 上下文回退 ◐ 未声明兜底 · stage2 ✗ 未配       ← 唯一声明者失败，未声明兄弟兜（RB-004）
▸ "*"          stage1 ✓ · 上下文回退 ✓ · stage2 ✗ 未配
```

**context 标签态判定**（`pool_json` 输出 `pool_rescue` + `cross_ok`）：

```
pool_rescue = full（声明实例 ≥2） → 上下文回退 ✓
            = fallback（多实例但声明 ≤1） → ◐ 未声明兜底（B 延伸：兜一次）
            = none（单实例池）：
                cross_ok（= stage2 ✓）→ ⚠ 仅跨模型→{目标}
                否则 → ✗ 单实例
```

不可用原因：tooltip（推导依据 = §7 清单条目）+ 展开实例明细；展开行 `rollback_targets` 为模型级多目标列表（U12 修订），同池各行同值，未配显示 `—`；数据源 `rollback-stats` 扩展返回 `pools: [...]`（boom-main 组装，前端不新增端点）。

## 7. 全场景清单（推导依据，tooltip 引用）

| # | 显示态 | 生效语义 |
|---|---|---|
| **回退路径维度** | | |
| 1 | ≥2 实例 + 无目标 | 可用性: `stage1 ✓ · stage2 ✗ 未配`；上下文: 声明 tier ≥ requested → stage1 门内重试；否则池内兜底；全被门拦且无未声明 → 400 透传 |
| 2 | ≥2 实例 + 目标有声明档 | 可用性: `✓ + ✓（目标全实例档位排序）`；上下文: 有声明 → `✓ + ✓（§6 门动态）`，无声明 → `stage1 不生效 + stage2 ✓（目标声明档）` |
| 3 | ≥2 实例 + 目标全未声明 | 可用性: `✓ + ✓（普通排序）`；上下文: 有声明 → `✓ + ✓（B 案：普通排序试一次）`，无声明 → `仅跨模型 ✓（普通排序）` |
| 4 | ≥2 实例 + 目标 0 在线实例 | 可用性: `✓ + ✗（0 实例 no_target）`；上下文: `stage1 ✓（有声明时）+ stage2 ✗` |
| 5 | 单实例 + 无目标 | 两路径均不生效（原错误直返）——唯一真正无路可退的形态 |
| 6 | 单实例 + 目标已配 | 可用性/上下文均 `仅 stage2（直达跨模型）` |
| 7 | ≥2 实例 + 本池无声明 + 目标已配 | 可用性: `✓ + ✓（全实例）`；上下文: `stage1 不生效 + stage2 ✓（目标声明档）` |
| **档位形态维度** | | |
| 8 | 多档 `2×200K · 1×1M` / 单档 `3×200K` / 混合 `2×200K · 1×未声明` | 最优 = 最高声明档桶；未声明 = 最低档候选（混合池生效） |
| 9 | 全未声明 | 本池：可用性 stage1 普通排序 ✓、上下文 stage1 不生效；目标侧：可用性 stage2 普通排序 ✓、上下文 stage2 不生效 |
| **特殊模型 / 模式** | | |
| 10 | `"*"` 通配组 | 照常入列（服务未匹配名请求）；**不可作为目标**（保存校验拒绝） |
| 12 | 空组（删空残留 key） | 隐藏不显示；直改 DB 残留则 `⚠ 残留空组` 防御展示 |
| 13 | 无 DB 模式 | stage1 / context / stage2 三标签照常判定（声明与目标均来自 YAML——targets 经 mem map 注入） |
| 14 | 目标校验排除项 | 保存即拒：自指 / `"*"` / 无在线实例模型 |
| 15 | 链全败 | 返回最后一次错误；最终错误命中上下文模式 → 400 透传，否则原样 |
| 16 | alias 归并 | 按真实 model_name 展示；alias 请求计入目标模型行 |
| 17 | `gate_skipped` 计数 | §4.2 门拦截，仅 context 错误 + 目标档不足时发生 |
| 18 | `⚠ 目标已不存在` | 仅直改 DB 残余（级联清理后正常流不出现） |

## 8. 落地与测试

### 8.1 行为变更（对已上线 context-rollback 的 delta）

| # | 旧行为 | 新行为 | 来源 |
|---|---|---|---|
| 1 | 非上下文错误透传不重试 | 全部 Err 进链 | U1 |
| 2 | context 选"≥requested 最小可容层" | 统一选"声明档位最优" | U2 |
| 3 | context 失败/无层即止 | 可进 stage2 跨模型 | U3 拍板③ |
| 4 | 混配组 inert + 告警 | 混配合法（未声明最低档） | 排序统一推论 |
| 5 | 401/403 原路径不回落 | 进链（auto-offline 计数不变） | U1 推论 |
| 6 | 识别仅服务 context 分派 | 识别服务候选分派 + finalize + §4.2 门 | 统一推论 |
| 7 | 回退成功吸收首试失败（健康盲；终态才上报） | 每跳失败时刻入账（NoRetry 不双报、中间跳独立计数、断连不丢） | 2026-12-14 统一入口重构 |
| 8 | `rb_fail!/rb_rebind!` 宏 ×3 handler 拷贝 | 宏消亡；attempt 统一入口 + `rb_terminal!` 纯上报宏 | 同上 |
| 9 | stage2 行 Model 列/`model_name`/inflight/request_rate 显示源模型 | 跟随 serving_model（终态模型） | Fix A 同批 |
| 10 | cross 行 DFX Trie-Hit 恒 0（链内选择证据被丢弃） | AttemptOk 带出服务跳的 kv_hit_blocks | Fix B 同批 |

### 8.2 ΔPRs（已全部落地：52fc003 / 962f0da / ΔPR4 提交）

| ΔPR | 内容 | 状态 |
|---|---|---|
| ΔPR1 配置面 | `boom_model_rollback_target` 表 + store + AdminCommand + CATEGORY_ROUTING 对账分支 + 编辑弹窗 select + patterns 节改名（alias 兼容） | ✅ 52fc003 |
| ΔPR2+3 执行改造 | attempt_rollback 两跳平铺 + 通用分桶排序 + trigger 放宽全 Err + stage2 能力门 + stats 链词表（stage 维度）+ 审计/trace 带 stage | ✅ 962f0da |
| ΔPR4 观测 | Debug 页链卡片 + per-model 树（事件行 + 码/边嵌套）+ Pool States 三能力标签（实例行含 rollback_target）+ i18n + 冒烟测试 | ✅ |
| 后续① | dt-test 集成用例（rollback.rs 9 例：两跳/门拦/全未声明池双路径/混合池/不变式） | ✅ |
| 后续② | rollback_targets YAML 节：seed / 无 DB 运行时 / 导出回写携带（空表移除键） | ✅ |
| 后续③ | 本地 e2e（G-rollback 环境组 + RB-001/002/003 黑盒用例，test/e2e） | ✅ 发现并修复重放 header 重绑 bug（重试须换新实例的自定义 header），附 dt-test 回归用例 |

### 8.3 测试要点

A1(200K) 400 → stage1 落最优档 A2(1M)；A2 也 400 → stage2 落目标池最优档；非上下文 500 → 同流程；单实例 + 目标已配 → 直达 stage2；目标全未声明 → 可用性 stage2 放行（普通排序）/ 上下文 B 案：普通排序试一次（成功即救，s2_no_target 不计数）；目标档不足 → gate 跳过；全败返回最后错误 + 400 透传判定；同档全 1M + 请求 1.5M → stage1 门拦不试；门拦 + 未声明兄弟 → 兜底救；全未声明池：可用性错误 stage1 生效、上下文错误 stage1 池内兜底；唯一声明实例失败 → 未声明兄弟兜底；混合池：未声明实例为可用性最低档候选 + 未声明实例上的上下文失败被声明同伴救；stage2 空 prefix_bytes（断言源模型 trie 无写入）；同 key 第二次请求沿迁移路径直达最终实例；目标表复合 PK 多目标（重复对拒绝 + set 整表覆盖 + 清除）；悬空目标 → no_target + Pool States ⚠；SetModelRollbackTarget 后 ≤5s 他实例对账生效；目标 ≠ 本模型 / ≠ `"*"` 校验拒绝；401/403 进链且 auto-offline 计数不变；被救回的首试失败入账（counter[a1]==1）且 5xx 不计数；每跳独立累积（中间跳 counter 独立）；断连于重试中：cancelled 终态落账 + 健康信号已在（dt rollback.rs 2026-12-14 版 17 例）。

## 9. 决策记录

**历史沿用**（原 context-rollback §12）：#1 放弃估算过滤用上游权威信号；#2 共享池公平调度；#5 能力声明归部署级 DB、识别模式归 YAML；#6 不新建降级记忆复用策略既有路径；#7 trie 记录 = provider Ok（失败不学习）；#8 回退失败透传 400；#9 通用命名 rollback；#10 亲和"失败不学习" + on_outcome 回调（anti-magnet 保留）；#11 K 单位 UI（1K=1024）；#12 池开关~~收敛到模型页~~ → **实现期已删除**（`migration_drop_rollback_enabled`，参与改声明制）；#3 组激活 all-or-nothing、#4 严格单次 → 已被本设计修订（混配合法 / ≤3 次）。

**本轮拍板**（2026-11-26）：

| # | 决策 |
|---|---|
| U1 | 全部 provider Err 进链（含其他 4xx、401/403）——✅ 拍板 |
| U2 | 选择规则统一为声明档位最优（"最小可容层"废弃）——✅ 拍板 |
| U3 | 重试预算 ≤3 次（原呼 + 两跳，修订历史 #4）——✅ 拍板 |
| U4 | stage2 上下文能力门保留；**目标池全未声明 → 放行普通排序试一次**（B 案，2026-11-28 拍板恢复最初方案——跨模型未声明 = 真实能力未知）；**stage1 同日二次延伸**：上下文声明候选为空 → 回退全实例兜一次（异质池拍板）；**三次拍板（同日）**：stage1 增加上下文能力门（声明 tier < requested 可证必败不重试，兜底仅取未声明）——最终统一规则：声明门内优先 → 池内兜底 → stage2 门 → 400 透传 |
| U5 | 排序信号 = 声明配置，非探测——✅ 拍板 |
| U6 | 候选集按错误类别（U16）：可用性 = 全部实例（未声明最低档）、上下文 = 声明实例 |
| U7 | ~~stage2 空 prefix_bytes~~ → **修订 2026-11-28**：stage2 传实际 prefix_bytes + 跨模型成功记录在**目标模型**的 trie（前缀→目标实例的亲和只对目标模型有意义；源模型 trie 不记死条目——目标实例不会出现在源池候选中） |
| U9 | 跨模型回退**必须经 key 模型白名单**（~~不经~~ → 修订 2026-11-28：`check_model_access` 校验，无权限拦截 stage2，`s2_permission_denied` 独立计数） |
| U10 | finalize 作用于最终错误（命中模式才 400 透传） |
| U11 | 命名统一 rollback（无 fallback/chain）；文档唯一化 |
| U12 | ~~一个模型一个回退目标~~ → **修订 2026-11-28：多目标**——复合 PK `(model_name, target_model)` + priority 列（废弃单值 PK 与 per-row 列）；stage2 按优先序逐目标过权限门取首个放行者——✅ 拍板 |
| U13 | 目标读取 = store 查询，不做 Provider trait 盖章 |
| U14 | 组删空级联清理目标引用（名单回报，防同名重建复活）——✅ 拍板 |
| U15 | 无任何开关：可用性由两个配置纯推导——✅ 拍板 |
| U16 | 声明作用域 = 上下文回退；全未声明池可用性错误照常回退；Debug 双路径展示——✅ 拍板 |
| U17 | **Provider 请求借用制**（2026-11-30，PR #184 检视①）：`chat*` 收 `&ChatCompletionRequest`，首呼/stage1 重试零拷贝，hop 错误路径一次拷贝换头重绑；废除每请求预克隆（能力池全量稳态付费）——✅ 拍板 |
| U18 | **权限过滤链内化**（2026-11-30，PR #184 检视②②-3b）：逐目标 `check_model_access` + warn 去重 + `s2_permission_denied` 计数全部移入 attempt stage2（`ctx.perm_gate` 闭包，boom-main 提供）；成功路径零权限开销、不变式② 恒成立；无限制 key 不绕过私有 ACL——✅ 拍板 |
| U19 | **回退目标 reload 增量替换**（2026-11-30，PR #184 检视④）：`reload_rollback_targets_db` 由 clear+rebuild 改 per-key insert/remove（DashMap 单键原子）——对账空窗消除，读侧只见旧或新——✅ 拍板 |
| U20 | **取消终态兜底**（2026-12-01，压测发现）：客户端断开 drop 整条请求 future 时，链在重试 await 点中止 → 终态桶永久丢失、不变式③永不闭合（生产"触发4/失败3"；过载+客户端超时下批量产生）。attempt 内 TerminalGuard（Drop 兜底）记 `s1_cancelled/s2_cancelled`，③ 扩为 `selected == success+error+guard+cancelled`——✅ 拍板 |

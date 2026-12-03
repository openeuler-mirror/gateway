# [Feature] 通用回退链（Rollback）：两级跳 + 按错误类别候选集 + 声明驱动选择

## 背景

当前网关在实例故障（连接失败/5xx/超时/200-坏body）时**一次失败直接返回 502**，不重试不切换。上下文放错实例（>200K 请求落到 200K 实例）时错误被映射成 502，agent 误当瞬时错误反复重试，每次白付秒级失败往返（实测 4.1s）。

## 方案概述

每请求最多 **3 次上游尝试**（原呼 + 同模型 1 次 + 跨模型 1 次），平铺无递归：

```
请求在实例上出错 → 按 3 次尝试机会依次找退路，任何一步成功即停：

  第 1 次  原始调用（触发错误的这次）
  第 2 次  stage1 = 同模型换实例
  第 3 次  stage2 = 跨模型到目标模型换实例
  全败     返回最后一次错误（上下文类 → 400 透传，其他 → 原样）
```

## 核心设计

### 1. 候选选择：声明驱动，非探测

排序依据 = 网关 rollback 配置中的**声明选项**（`max_context_tokens`），不用对后端的探测/失败计数：

```
rank(candidate) = max_context_tokens 声明值（大者优：1M > 200K）
选择流程         = 候选 − 失败实例 → 按声明档位降序分桶（未声明最低档）
                 → 最高非空桶 → 桶内跑现有策略管道（rr / key_affinity / kvc + rebalance）
```

### 2. 按错误类别分派候选集

| 错误类别 | stage1 候选 | 附加门 |
|---|---|---|
| 可用性错误（500/连接失败/超时） | 同模型池内全部实例 | 无门 |
| 上下文错误（请求超限） | 已声明实例（声明=能力证明） | stage1 门：声明档位 < 请求大小 → 可证必败不试 |

### 3. 上下文能力门（stage1 + stage2 同构）

- 声明档位 < 解析出的请求大小 → **可证必败，跳过该实例**（省秒级白跑）
- 全部声明被门拦 → 兜底到未声明实例（未知 ≠ 可证不足）
- 跨模型门：目标最大声明档 < requested → 跳过 stage2

### 4. 跨模型回退目标

- 模型级单值表 `boom_model_rollback_target`（PK=model_name，一模型一目标）
- stage2 前经 `check_model_access` 权限校验（无权限拦截）
- 组删空/改名移走最后一行时**级联清理**双向引用（防同名重建时旧引用"复活"）

### 5. kvc 记忆跟随

- stage1：前缀记在源模型 trie（现有机制不变）
- stage2：前缀记在**目标模型 trie**（跨模型 trie 亲和——同前缀的后续 stage2 偏向已缓存实例）
- 源模型 trie 不记死条目（目标实例不会出现在源池候选中）

### 6. 权限校验

stage2 必须通过 `check_model_access`（覆盖 public/private/team-ACL/wildcard/alias/master）。无权限 → 拦截，客户端收到 stage1 原始错误。

### 7. 计费与流量

- `PlanCharge` 在 provider admission 成功后 commit → 回退先于 commit，**不双计费**
- token 按实际服务的 provider 结算（跨模型目标用自己的 cost template）
- 流控槽位每跳正确换持

## 配置面

```yaml
router_settings:
  rollback:
    patterns:                # 400 透传识别模式表（内置默认）
      - code: "InputTokenExceeded"
      - "maximum input length"

rollback_targets:            # 跨模型回退目标（seed 源 / 无 DB 运行时源）
  "glm-5.3": "glm-air"      # model-a 的 stage2 回退到 model-b
```

部署级声明（编辑弹窗「Rollback 配置」卡）：`max_context_tokens`（K 单位）

## Debug 页可观测

- **回退链分解**：触发/救回/未救回 大数字 + 同模型/跨模型/未救回 三行明细
- **决策分解**（per-model 树）：事件行 + 错误码 + 部署边嵌套
- **池状态**：三能力标签（stage1 / 上下文回退 / stage2→目标名）
- 运行数字与配置能力分离展示

## 测试覆盖

| 层 | 数量 | 覆盖点 |
|---|---|---|
| dt-test | 13 用例 | 两跳/门拦/池内兜底/跨模型/权限/不变式 |
| e2e | 8 用例 | stage1/stage2/400 透传/池内兜底/权限拦截+放行/调度不干扰/计费收敛 |

## 详细设计文档

完整设计（含决策记录、边界矩阵、记忆跟随分析、方案演进过程）见：

`docs/rollback-design.md`

## 关键决策摘要

| # | 决策 |
|---|---|
| U1 | 全部 provider Err 进链（含 4xx、401/403） |
| U2 | 选择规则统一为声明档位最优 |
| U3 | 重试预算 ≤3 次 |
| U5 | 排序信号 = 声明配置，非探测 |
| U7 | stage2 传实际 prefix_bytes + 目标模型 trie 记录 |
| U9 | 跨模型必须经 key 白名单 |
| U12 | 一模型一目标 = PK 结构保证 |
| U14 | 组删空级联清理引用 |

## 与 litellm 对比

| 维度 | litellm | 本方案 |
|---|---|---|
| 触发机制 | 按错误类型分派到预配置 fallback 列表 | 统一规则，声明驱动 |
| 跨模型目标 | 静态映射（人工判断哪个模型更大） | 声明 + 动态档位排序 + 门 |
| 重试次数 | num_retries(2) + max_fallbacks(5) = 最多 8 次 | 严格 ≤3 次 |
| 上下文能力感知 | context_window_fallbacks 静态映射 | max_context_tokens 声明 → 动态排序 + 门 |
| 目标池实例选择 | 重新调用路由（含 cooldown） | 分桶后走同一策略管道（rr/亲和/kvc+rebalance） |

## 实现提交

基于 up/master，8 个提交（含设计文档、配置面、执行链、观测、dt-test、e2e、权限校验、kvc 记忆跟随）。

分支：`up_master`（个人 fork `GongLei-/gateway`）

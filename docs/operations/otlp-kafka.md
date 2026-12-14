# OTLP 到 Kafka 的丢数排查与灰度验证

## 先定位失败发生在哪一段

网关 Trace 和 PromptLog 分别统计 dropped_count。HTTP 400 的无效请求按本次拒收条数计数并跳过，413 按顺序拆批，单条仍被拒绝才丢弃。HTTP 200 中的 protobuf partial_success 会计入服务端明确拒收的条数。网关不重放部分成功批次。认证错误和服务不可用仍走离线探测与恢复流程。

max_batch_bytes 约束多条记录编码后、gzip 前的请求字节数，0 表示不限。单条记录不能再拆，仍会尝试发送。该设置无法控制 Collector 解压、合批和重新编码后的 Kafka 消息大小。Collector 已接收的记录可能随后写 Kafka 失败，此时网关仍在线。

## 用独立 topic 做对照

[示例配置](../../deploy/otelcol-kafka-canary.yaml) 适用于 Collector Contrib 0.131.0 的隔离测试。它使用明文连接，默认只在回环接口接收。请用合成数据，不要直接替换生产配置或把真实请求导向测试集群。

1. 创建两个空 topic，设置环境变量 KAFKA_BOOTSTRAP、KAFKA_TRACE_TOPIC、KAFKA_LOG_TOPIC。跨容器测试时仅在隔离网络设置 OTLP_BIND。启动 Collector 时传入该配置文件。
2. 在测试网关同时启用 trace.otlp 和 prompt_log.otlp，将 endpoint 指向该 Collector 的 HTTP 入口。重放有唯一 Trace ID 的长请求，包含普通和 SSE 响应。
3. 用相同样本对比现网合批设置和示例中的逐条输出。send_batch_size 是触发阈值，send_batch_max_size 才约束单个输出批次的条数。保留现有鉴权、TLS、过滤、脱敏、其他 exporter 和持久化队列策略，确认后续没有再次合批。
4. 等队列排空后按相同时间窗核对 receiver 的 accepted / refused、exporter 的 sent / send_failed、Kafka 消费端实际 Trace ID 与日志 request_id 和 phase。不要将 topic offset 直接当成 Span 数。重试和多路输出时还要单独核对重复记录。
5. 如果报 Message was too large，检查单条编码大小及 producer、topic、broker 和消费端上限。示例 producer 限制为 1,000,000 字节。单条超限时仍需减少采集体积或协调扩大上下游容量。永久尺寸错误无法靠重试修复。

逐条输出会增加消息数和 CPU 消耗。放量前观察吞吐、延迟和队列水位。积压持续增长时恢复原配置，并保留原始事件以便核对和补送。网关无法重建已经在下游丢失的历史数据。

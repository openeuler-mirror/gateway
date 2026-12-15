# 网关接入 GaussDB M 兼容库

本路径在 GaussDB Kernel 507.0.T1 的单节点 M 兼容库验证。现有 PostgreSQL 和 MySQL 部署继续使用各自原有的连接串。只有显式使用 `gaussdb-m://` 才会启用本路径。

## 接入前检查

1. 使用独立的 M 兼容库及业务 schema，给网关账号授予迁移所需的建表、改表、索引及读写权限。将账号默认 `search_path` 指向该 schema。确认 `SHOW sql_compatibility` 返回 `M`，并且 `SELECT DATABASE(), current_schema()` 都返回预期 schema。
2. 使用数据库的 [MySQL 协议监听端口](https://support.huaweicloud.com/centralized-ref-v10-gaussdb/gaussdb-38-0998.html)。示例中的 3306 需换成实际配置的端口。需要支持 TLS，并为网关配置可验证证书链和主机名的 CA。连接会强制验证服务端身份。
3. 建议先启动一个实例完成初始化，检查 `boom_db_meta` 唯一标记行的 `dialect` 为 `gaussdb-m`，再启动其他实例。所有实例使用相同的网关版本和连接配置。不要直接修改其他方言的元数据标记。

```yaml
general_settings:
  database_url: "gaussdb-m://gateway:REPLACE_ME@db.example.com:3306/gateway?ssl-ca=/etc/gateway/db-ca.pem"
```

密码中的特殊字符需按 URL 编码。请使用部署环境的密钥管理方式提供真实连接串。

## 运行行为

- M 监听端口使用文本查询协议。字符串、数组和 JSON 使用十六进制及显式字符集转换，UUID 按 16 字节编码。驱动关闭语句日志。数据库端的语句日志仍可能包含可还原的参数，需按业务数据保护。大批次写入的报文长度会增长，切换前需用生产批量和实际字段大小压测。
- 连接使用 UTC、5 秒锁等待超时和各连接池的语句超时。事务通过同一连接显式开始、提交或回滚。事务中途退出或终结失败时丢弃连接。日志查询使用事务局部超时。
- 该版本的 M 端口缺少驱动所需的多结果和事务状态标志。静态迁移 DDL 逐条发送，普通查询只允许单条 SQL。表主键 UUID 由应用生成，默认套餐唯一约束使用存储生成列。

## 回归与切换

使用隔离测试库运行下列命令。测试会创建带随机后缀的探针表及索引，校验参数编码、事务提交/回滚/异常丢弃、主键唯一冲突识别（`is_unique_violation()`）以及 `gaussdb_upsert!` 冲突回退与非唯一错误传播路径，验证完成后自动删除测试表。

```sh
export BOOM_TEST_GAUSS_M_URL='gaussdb-m://gateway:REPLACE_ME@db.example.com:3306/gateway?ssl-ca=/etc/gateway/db-ca.pem'
cargo test --locked -p boom-db --lib gauss_m::tests::real_m_listener -- --ignored
```

从空 schema 启动并重启，检查迁移、模型、审计、压力历史及流式和普通请求。可用下列查询核对测试期间独立请求的数量。

```sql
SELECT is_stream, COUNT(*), COUNT(DISTINCT request_id), COUNT(DISTINCT id)
FROM boom_request_log GROUP BY is_stream;
```

此改动不自动搬迁 PostgreSQL 历史数据。生产切换前还要在目标版本和拓扑上演练数据迁移、多实例并发、主备切换、长时间负载和回退时的增量数据处理。

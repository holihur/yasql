# 安全模型与部署加固

本文档补充 [`SECURITY.md`](../SECURITY.md)，说明 yasql 的信任边界、默认行为与
生产部署建议。

## 1. 信任模型与资产

保护资产：数据目录中的表数据/WAL、用户与授权元数据、TLS 私钥、进程可用性。

假设：

- 网络对端不可信，客户端可能发送畸形 MySQL 报文、超长 SQL/预处理参数或恶意查询；
- 本地数据目录由运维控制，默认不提供静态加密与细粒度文件权限隔离；
- 当前是单机服务，不提供复制/集群/分布式一致性保护。

## 2. 协议与认证面

- 支持 Handshake v10、`mysql_native_password`、明文/二进制结果集、预处理语句；
- 支持 rustls TLS 1.2/1.3；TLS 证书/私钥需同时配置，配置缺失时启动报错而非静默降级；
- 默认仅绑定 `127.0.0.1`，容器镜像中显式绑定 `0.0.0.0` 以便端口发布，部署时请用
  `-p 127.0.0.1:3306:3306` 或受控网络策略限制来源；
- 默认 `root` 空密码仅用于本地开发/测试；生产必须通过 `--user/--password` 或配置文件
  设置强口令，并使用 `CREATE USER`/`GRANT` 实施最小权限。

## 3. 数据与持久化

- `wal` 引擎在 ACK 前 `fdatasync`，帧头带 CRC32；崩溃后截断撕裂尾部并幂等重放。
- 数据文件与 WAL **不加密**；请依赖磁盘/卷加密（如 LUKS、云盘加密）并限制数据目录
  权限，备份文件同样需要保护。
- 升级/迁移前停止服务或执行 `SHUTDOWN` 完成 checkpoint，并保留数据目录快照；
  导出导入可用 `mysqldump` round-trip 门禁覆盖的路径。
- 备份恢复脚本与 Docker 卷持久化验证见 [`docs/operations.md`](operations.md) 与
  [`docs/release.md`](release.md)。

## 4. 可用性与资源限制

- 连接上限：`--max-connections`（默认 256），超限返回 `1040`；
- 慢查询日志：`--slow-query-ms`（stderr JSON）；
- 锁等待超时 `innodb_lock_wait_timeout`（默认 50s，可设为更小值）；
- 多表 JOIN 有中间结果行数保护上限；但仍应在网关/代理层设置查询超时和资源配额。
- `query_error`/`slow_query` JSON 日志包含执行失败的 SQL/慢查询 SQL 原文（`sql` 字段），
  因此不要在 SQL 中写入明文密码等敏感字面量；请限制日志文件访问权限，敏感环境应
  在网关/应用侧脱敏（当前实现不会自动脱敏 SQL 文本）。可用 `--log-file` 启用内置
  按时间/大小滚动与历史保留，但滚动文件仍含原始 SQL 文本，需限制目录/文件权限并
  按需清理历史文件。编译期启用 `error-analysis`
  feature 后，最近 200 条错误样本还会在进程内存中保存截断后的 `message`/`sql` 并
  暴露 `SHOW STATUS` 计数（不落盘、重启清空）；默认构建不采集，详见
  [`docs/error-analysis.md`](error-analysis.md)。

## 5. 已知限制

- 没有内置复制、binlog、集群或跨节点一致性，不能作为跨机房高可用方案；
- 不提供静态数据加密、审计日志落盘、双因素或外部身份源集成；
- SQL 方言为精选 MySQL 子集，复杂查询/边界类型可能与 MySQL 行为不同；
  未支持项见 [`COMPATIBILITY.md`](../COMPATIBILITY.md) 与
  `tests/go_mysql_server/manifest.tsv`；
- 不承诺完整 charset/collation 矩阵、GIS/全文/向量/事件/Load Data/生成列支持。

## 6. 供应链与代码约束

- `Cargo.toml` 直接依赖白名单：`rustls`、`rustls-pemfile`、`serde_json`、`mlua`（Redis Lua 5.1）
  （含 `serde` 等传递依赖由 `Cargo.lock` 锁定）；仓库自有代码禁止 `unsafe`；
- `tests/repo_policy_check.sh` 在 CI 中检查：无 Rust `unsafe`、依赖白名单、
  provenance hash 一致、无跟踪 `.pyc`、自动生成兼容性矩阵未漂移；
- 发布工作流生成 Linux 二进制、校验和 `SHA256SUMS` 与 CycloneDX SBOM；
- 确定性 fuzz 门禁（`tests/fuzz_it.rs`，17 个目标）覆盖解析、绑定、协议与 WAL 解码；
  报告疑似安全问题时请附带最小复现与影响评估。

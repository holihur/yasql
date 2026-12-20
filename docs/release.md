# 发布、版本与升级策略

## 平台范围

当前仅提供 **Linux** 版本：

- GitHub Release 二进制资产：Linux x86_64（CI 在 `ubuntu-latest` 构建，文件名
  `yasql-<version>-linux-x86_64.tar.gz`、`SHA256SUMS`、一键安装脚本
  `install.sh` 与 systemd 服务脚本 `yasql-service.sh`）。
- 容器镜像：Linux `amd64`，发布到 GHCR（`ghcr.io/<owner>/yasql`）。
- macOS / Windows 预编译包暂不提供；其他平台可从源码构建，但不在当前发布承诺内。

## 版本策略

- 采用 SemVer：`MAJOR.MINOR.PATCH`。
  - `MAJOR`：不兼容的协议/SQL 行为或 WAL/数据格式变更；
  - `MINOR`：向后兼容的 SQL/协议/功能扩展；
  - `PATCH`：向后兼容的缺陷与安全修复。
- 当前 `1.0.x` 系列为单机稳定线；状态与限制见 [`COMPATIBILITY.md`](../COMPATIBILITY.md)
  与 [`docs/security.md`](security.md)。
- 每个版本在 [`CHANGELOG.md`](../CHANGELOG.md) 记录变更、兼容性影响与升级注意。

## 发布流程（维护者）

1. 确认 `main` 上 CI `test` + `docker` 全绿，工作树干净。
2. 更新 `Cargo.toml` 版本、`CHANGELOG.md`，运行：
   ```bash
   cargo test
   cargo clippy --all-targets -- -D warnings
   bash tests/repo_policy_check.sh
   python3 scripts/generate_compat.py
   ```
   如本轮有新增/修复的 go-mysql-server 用例，按下方“历史门禁”更新
   `tests/go_mysql_server/manifest.tsv` 与 `history_pass.tsv` 并跑完整门禁。
3. 打 tag 并推送：
   ```bash
   git tag -a v1.0.1 -m "yasql 1.0.1"
   git push origin main --tags
   ```
4. `.github/workflows/release.yml` 自动执行测试/策略检查/构建，生成：
   - Linux 二进制 tarball 与 `SHA256SUMS`；
   - CycloneDX SBOM（`sbom.cdx.json`）；
   - GitHub Release（`LICENSE`、`NOTICE`、`THIRD_PARTY_LICENSES.md`、`install.sh`、`yasql-service.sh`、文档等随包）；
   - GHCR Linux amd64 镜像（`version`、`major.minor`、`latest` 标签）。
5. 在 Release 页面核对资产、校验和与 SBOM，并验证一键安装与镜像：
   ```bash
   curl -fsSL https://raw.githubusercontent.com/<owner>/yasql/main/scripts/install.sh | sh
   YASQL_VERSION=vX.Y.Z YASQL_INSTALL_DIR=/tmp/yasql-install-test \
     ./scripts/install.sh && /tmp/yasql-install-test/yasql --version
   docker pull ghcr.io/<owner>/yasql:<version>
   docker run --rm -p 127.0.0.1:3306:3306 -v yasql-data:/data ghcr.io/<owner>/yasql:<version>
   ```

Docker 镜像以非 root 用户（uid 10001）运行，数据卷路径 `/data`，默认使用
`--storage wal`；请将端口绑定到回环地址或置于受信任网络与 TLS 之后。

## 升级与兼容性

- **数据目录/WAL**：升级前先备份数据目录（停止进程后复制，或先执行 `SHUTDOWN`
  确保 checkpoint 完成）。同一 `MAJOR` 内保持 WAL 重放兼容；跨 `MAJOR` 升级前
  请参考 CHANGELOG 并保留备份，必要时用 `mysqldump` 导出再导入。
- **SQL/协议兼容性**：当前为精选 MySQL 子集，不承诺完整 MySQL 方言；新增能力会
  记录在 `COMPATIBILITY.md` 与 `CHANGELOG.md`，修复不改变已有协议错误码语义。
- **回滚**：保留上一版本二进制与数据目录快照；若出现兼容问题，停止服务、恢复
  备份数据目录并切换回上一版本二进制。

## 历史门禁与覆盖清单维护

- `tests/go_mysql_server/manifest.tsv` 只允许新增**确实超出边界**或**明确测试边界**
  的 skip/xfail，每条必须给出分类与具体原因，不得把已启用用例回退进 manifest。
- `tests/go_mysql_server/history_pass.tsv` 是累计历史通过集合；修复 skip 用例后
  的 enabled 集合应为其超集，且完整门禁 `tests/go_mysql_server_test.sh 3391`
  必须通过（0 failures / 0 errors）。
- `COMPATIBILITY.md` 由 `scripts/generate_compat.py` 自动生成，CI 的
  `tests/repo_policy_check.sh` 会校验其未过期。

# 参与贡献

感谢你改进 yasql！提交 Issue/PR 前请先阅读：

- [`SECURITY.md`](SECURITY.md)：安全漏洞请走私密报告，不要公开 Issue；
- [`README.md`](README.md) / [`README.en.md`](README.en.md)：快速开始与项目定位；
- [`COMPATIBILITY.md`](COMPATIBILITY.md)：当前兼容矩阵与边界；
- [`docs/testing.md`](docs/testing.md)：全部测试与门禁说明。

## 本地开发

需要 Rust stable 工具链、`bash`、`python3`（运行真实协议 runner 时需要现有
`mysql-connector-python`/`sqlalchemy` 环境）以及真实 `mysql`/`mariadb` 客户端；
本地不要求 Docker（Docker 卷持久化由 GitHub Actions 验证）。

```bash
cargo build --release
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
bash tests/repo_policy_check.sh
```

AI agent / 快速迭代请优先使用 `AGENTS.md` 与 [`docs/iteration-model.md`](docs/iteration-model.md) 中的四层闭环：

```bash
python3 scripts/iterate.py triage --top 20          # 机器可读分诊
python3 scripts/iterate.py cases --file function_queries.go --build  # 定向评测（默认 debug 构建）
python3 scripts/iterate.py cases --id queries.go:QueryTests:638 --reuse-server
python3 scripts/iterate.py verify --changed origin/main  # 只验证受影响 crate + policy
python3 scripts/iterate.py verify                  # cargo test + clippy + policy
```

按修改范围运行相关门禁，例如：

```bash
tests/interop.sh 3306
tests/tls_test.sh 3332
tests/go_mysql_server_test.sh 3391
```

运行前建议 `pkill -x yasql`，每个脚本会自行启停实例；详细列表见
[`docs/testing.md`](docs/testing.md)。

## 代码与依赖约束

- **零 Rust `unsafe`**；`build.rs` 仅通过系统 `cc` 编译极小 C 信号桩。
- **Rust 直接依赖白名单**：`rustls`、`rustls-pemfile`、`serde`、`serde_json`；
  新增白名单外依赖需要先在 Issue 中讨论并获得维护者同意。
- 不引入额外构建/运行工具链（例如 Go runtime、新 Python 第三方包）。
- 所有 ACK 前必须完成 WAL `fdatasync`；不得为了吞吐弱化崩溃安全、默认监听地址、
  TLS 校验或既有门禁断言。
- SQL/协议行为以真实 MySQL 语义为准；不要通过放宽比较器或扩大归一化来掩盖差异。
- 文档以中文为主，英文入口为 `README.en.md`；修改统计数字时请同步
  `COMPATIBILITY.md`（运行 `python3 scripts/generate_compat.py`）与相关中文文档。

## 修改 go-mysql-server 覆盖

- 上游源文件在 `tests/go_mysql_server/upstream/` 下**必须保持原样**（Apache-2.0，
  固定 commit 见 `tests/go_mysql_server/README.md`）。
- 新增/修复产品缺陷时，请在 `src/sql/engine/tests.rs` 与 `tests/wire_it.rs`（或真实
  客户端脚本）补充回归覆盖。
- 修复某条 manifest 中的失败用例后删除对应 manifest 项并重新运行基线；每条保留的
  skip/xfail 必须带明确分类与具体原因。
- **不得**把已启用用例重新加入 manifest；完整门禁 `--mode gate` 会校验累计历史
  通过集合 `history_pass.tsv`，历史回退会报 `history-regression`。

## 提交 PR

请使用仓库的 PR 模板，至少说明：

1. 问题与复现/设计动机；
2. 修改摘要与影响范围（SQL/协议/存储/权限/文档）；
3. 已运行的本地测试/门禁结果（粘贴关键统计）；
4. 是否更新了 manifest/history、文档与 `COMPATIBILITY.md`。

保持提交聚焦、可审查；行为未变化的重构与功能改动尽量分开。提交即表示你同意以
项目 MIT License 授权你的贡献。

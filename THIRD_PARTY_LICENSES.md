# 第三方许可与归属说明

本项目自身代码采用 **MIT License**（见 `LICENSE`）。

## 1. Vendored 上游测试文件（Apache-2.0）

`tests/go_mysql_server/upstream/` 按原样保留以下文件，未修改：

- 来源：<https://github.com/dolthub/go-mysql-server>
- 固定 commit：`d483d117d2d7e7624c86f3d21afd2b1657d21221`
- 内容：`enginetest/queries/*.go`（93 个文件）与 `enginetest/setup/data/*`（48 个文件）
- 许可：Apache License 2.0；许可原文见 `tests/go_mysql_server/upstream/LICENSE`。
- 修改说明：无（上游源文件逐字节保持原样）；yasql 仅新增 Python 提取器、fixture
  映射与真实 MySQL 协议 runner。

## 2. Rust 第三方 crate

依赖版本由 `Cargo.lock` 锁定；直接依赖为：

| crate | 用途 | 上游 |
| --- | --- | --- |
| `rustls` | TLS 1.2/1.3 | <https://crates.io/crates/rustls> |
| `rustls-pemfile` | 读取 PEM 证书/私钥 | <https://crates.io/crates/rustls-pemfile> |
| `serde_json` | JSON 函数与 JSON 文档处理（含 `serde` 传递依赖） | <https://crates.io/crates/serde_json> |
| `mlua` | Redis Lua 5.1 脚本运行时（vendored Lua，MIT） | <https://crates.io/crates/mlua> |

传递依赖（如 `ring`、`rustls-pki-types`、`rustls-webpki`、`serde_core`、`itoa`、
`memchr`、`mlua-sys`、`lua-src`、`cc` 等）完整列表与精确版本见 `Cargo.lock` 与发布包内自动生成的
`sbom.cdx.json`。各 crate 的许可证以 crate 源包内 `LICENSE*` 文件与 crates.io 元数据
为准；分发二进制时请保留发布包内本说明、`NOTICE` 与 SBOM。

## 3. 构建系统

`build.rs` 调用系统 `cc` 编译极小的 `src/signal_helper.c`（POSIX 信号注册）；
不引入额外 crate 或 Rust `unsafe`。

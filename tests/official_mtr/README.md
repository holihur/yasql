# MySQL 官方 mysql-test 子集（vendored）

本目录收录 **MySQL 官方 8.0.46** `mysql-test` 套件中的 31 个用例（`.test` 与
对应的官方 `.result` 均按原样复制，未作修改）：

- 来源：Ubuntu 包 `mysql-testsuite-8.0`（版本 `8.0.46-0ubuntu0.24.04.6`，
  对应上游 MySQL 8.0.46 `mysql-test/` 树）。
- 路径保持上游相对结构：`t/`（主套件）与 `suite/innodb/t/`、
  `suite/engines/funcs/t/` 等；结果文件在相邻的 `r/` 目录。
- 选取标准：纯 SQL、单连接、不依赖 binlog/复制/系统表；由
  `tests/mtr_official.py` 用真实 MySQL 协议连接执行，输出逐行 diff 官方
  `.result`。`tests/mtr_subset.sh` 把该子集作为发布门禁。
- `SKIP.txt` 逐条列出未支持特性对应的用例与理由（6 / 31 = 19%，≤20% 门槛）。
  跳过原因：CREATE [UNIQUE] INDEX、CREATE VIEW、REPLACE INTO/CHECK TABLE、
  UNIX_TIMESTAMP/SET time_zone、DATETIME 减法数值格式等。

注意：`innodb_bug39438.test` 依赖 `SHOW TABLE STATUS`，本引擎尚未实现，故未纳入
本子集（未列入 skip 计数）。

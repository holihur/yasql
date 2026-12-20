# Changelog
- 新增全量覆盖率标识与工作流：README 中英文入口展示覆盖率 badge（shields.io 动态读取 `badge` 分支 `coverage.json`，点击跳转 GitHub Actions coverage 工作流，避免 Codecov 未接入时的 404 死链）；`.github/workflows/coverage.yml` 生成 instrumented `yasql`，通过 `scripts/coverage_full.sh` 合并 Rust workspace tests、gms 3527 条、PG/Redis/真实 MySQL 客户端、driver/SQLAlchemy、charset/TLS/daemon/mtr、全部 WAL/fast-WAL 恢复门禁与 Redis 行为/数据/事务 + asynq 客户端的 LLVM profiles；`main` 推送还包括 7 套 ORM 套件（best-effort），计算行覆盖率发布 `badge` 分支数据与 `coverage-lcov` artifact；配置 `secrets.CODECOV_TOKEN` 时额外上传 Codecov。
- 新增守护进程与系统服务支持：`yasql --daemon [--pid-file PATH]` 后台运行（安全 `Command` 重新执行 + C 构造桩 `setsid()`，零 Rust `unsafe`；监听/存储/TLS 就绪后写 PID 文件、重复启动检测、日志重定向、SIGTERM 优雅退出清理 PID，默认 PID 路径 `data-dir/yasql.pid` 或 `/tmp/yasql-<port>.pid`）；新增 `scripts/yasql-service.sh` 支持 systemd `system`/`user` scope 的 `install`/`uninstall`/`start`/`stop`/`restart`/`status`，自动生成单元（WorkingDirectory、ExecStart、Restart、LimitNOFILE）、可选创建运行用户、`--config`/端口/数据目录参数、`--unit-dir`/`--no-start`/`--purge`/`--dry-run`，默认卸载保留数据目录；release tarball/资产加入 `yasql-service.sh`，新增 `tests/daemon_service_test.sh` 并接入 CI。
- 处理全部 82 条 gms `unsupported-function:*` 用例：修复聚合函数出现在 ORDER BY/HAVING 别名、嵌套聚合 1111、UPDATE 聚合错误校验与 FIRST/LAST；实现 NAME_CONST、RAND(seed)/RAND()、CRC32/BIN/MD5/SHA1/SHA2、WEEK/WEEKOFYEAR/TIMEDIFF/TO_DAYS/FROM_DAYS/CONVERT_TZ、SOUNDEX、ELT/FIELD、UUID_SHORT/IS_UUID/UUID_TO_BIN/BIN_TO_UUID、LAST_INSERT_ID/FOUND_ROWS（含 SQL_CALC_FOUND_ROWS）、LOAD_FILE/VALUES/ICU_VERSION、GET_LOCK/RELEASE_*/IS_*_LOCK、COMPRESS/UNCOMPRESS/UNCOMPRESSED_LENGTH、REGEXP_LIKE/REGEXP_INSTR/REGEXP_SUBSTR/REGEXP_REPLACE、JSON_PRETTY/JSON_SEARCH/JSON_VALUE/JSON_ARRAYAGG 及 JSON/几何参数错误语义，并补齐函数返回列类型推断与 Go RAND 兼容随机数；82 条用例从 manifest 移入 history_pass，当前 gms enabled **3527** 条全部通过、manifest **2674** 条逐条分类 skip/xfail、测试总数 **242** 项；新增引擎与真实 mysql 客户端回归。
- 新增一键安装脚本 `scripts/install.sh` 与 README 一键安装命令：支持 `curl -fsSL .../install.sh | sh` 自动解析最新 GitHub Release 或指定 `--version`/`YASQL_VERSION`，下载 Linux x86_64 tarball、校验 `SHA256SUMS`、原子安装到 `/usr/local/bin`（root/可写）或 `~/.local/bin`（可用 `--install-dir`/`YASQL_INSTALL_DIR` 覆盖），并执行 `yasql --version` 验证；release 工作流将 `install.sh` 同时打入 tarball 并作为 Release 资产上传。
- 优化 AI 迭代闭环与 CI 反馈速度：`scripts/iterate.py cases` 默认使用 debug 二进制（新增 `--profile release`），新增 `--reuse-server`/`--stop-server` 复用内存实例、分阶段耗时输出与 `--timing-json`，并新增 `verify --changed [REF]` 按改动文件选择受影响 workspace crate；CI 将串行 `test` 拆为 `rust`/`protocol_interop`/`wal_durability`/`wal_sql`/`fast_wal`/`gates` 并行作业，共享 `rust` 构建的 release 二进制与 `loadgen` artifact，脚本通过 `YASQL_SKIP_BUILD=1` 避免重复 release 构建，聚合 `test` 仍要求全部门禁通过；不改产品行为、测试覆盖或既有硬约束。
- 按真实 Redis 8.0.0 独立审计第十四轮返工：`PFMERGE` 将已存在的目标键纳入输入合并（`PFADD pf a b c d; PFADD pf2 c d e; PFMERGE pf pf2` 结果基数 5）；Lua 表回复转换实现 `{set={...}}` 按键集合输出（RESP2 数组/RESP3 Set，`redis.setresp(2/3)` 均生效），`redis.setresp(4)` 错误文本补回官方句点；Stream `entries_read`/`lag` 按 Redis `streamEstimateDistanceFromFirstEverEntry`/`streamRangeHasTombstones` 语义计算并覆盖 XDEL/XTRIM/XSETID/多轮 XREADGROUP 历史，`XINFO GROUPS` 与 `XINFO STREAM FULL` 同步修正；`MEMORY DOCTOR`/`LATENCY DOCTOR` 在 RESP3 返回 verbatim string（RESP2 仍为 bulk）；补齐 `CLIENT INFO/LIST` 的 `watch=`/`io-thread=` 字段与 `INFO server/stats/replication/cpu/errorstats` 缺失元数据字段；扩展行为回归与真实 Redis 8 差分；`cargo test --workspace` 保持 241 项。
- 按真实 Redis 8.0.0 独立审计第十三轮返工：补齐 List/Set/Hash 参数与错误校验——`LPOP/RPOP` 多余参数返回官方 wrong-number-of-arguments、`SPOP/SRANDMEMBER` 多余参数返回 syntax error、非法 count 错误文本对齐；`ZRANGESTORE` 与 `ZRANGE/ZREVRANGE` 在 rank 模式使用 `LIMIT` 返回官方 `LIMIT is only supported in combination with either BYSCORE or BYLEX` 错误；`XPENDING key group start end count` 在 `count<=0` 时先校验 group/参数后返回空数组；修复 Lua 5.1 `struct` 库 native/little-endian signed `i1/i2/i3/i4/i8` 解包符号扩展/字节序（`struct.unpack('i4', struct.pack('i4', -5)) == -5`）；`LASTSAVE` 改为服务启动/上次成功 `SAVE` 时间戳并保持稳定，`INFO persistence rdb_last_save_time` 共用该值；扩展三引擎行为回归与真实 Redis 8 差分覆盖上述路径；`cargo test --workspace` 保持 241 项。
- 按真实 Redis 8.0.0 独立审计第十二轮返工：修复 `BGSAVE` 参数/状态语义（`BGSAVE BOGUS`/`BGSAVE SCHEDULE x` syntax error、RDB 进行中再次 `BGSAVE`/`BGSAVE SCHEDULE`/`SAVE` 返回 `Background save already in progress`、AOF 进行中 `BGSAVE` 错误与 `BGSAVE SCHEDULE` 成功、`MULTI/EXEC` 内 `BGSAVE` 返回 scheduled）；实现 `COMMAND INFO` 无参数返回全部 265 条顶层命令元数据；`CONFIG RESETSTAT` 同步清空 `INFO commandstats`/`latencystats` 命令统计；扩展三引擎行为回归与真实 Redis 8 差分覆盖上述路径；`cargo test --workspace` 保持 241 项。
- 按真实 Redis 8.0.0 独立审计第十一轮返工：修复 Stream 裁剪路径（`XTRIM`/`XADD MAXLEN|MINID`）错误更新 `max-deleted-entry-id`，仅 `XDEL`/`XSETID MAXDELETEDID` 更新并恢复 `XSETID` 目标错误；HLL 改为真实 Redis `HYLL` 字符串编码（16 字节 header + dense 6-bit/稀疏 opcode、`MurmurHash64A`/Ertl 估计器与缓存基数），String 命令 `GET/STRLEN/GETRANGE/APPEND` 及 `SET` 复制合法 `HYLL` 字符串可与 `PFADD/PFCOUNT/PFMERGE/PFDEBUG` 互通，`DUMP`/`RESTORE` 作为标准 RDB String 与真实 Redis 双向互通；`CLIENT LIST` 拒绝 `TYPE`+`ID` 组合、重复 `TYPE` 与非法 `ID`；`COMMAND GETKEYS(ANDFLAGS)` 实现 `BITFIELD` 动态 `RO/access` 与 `RW/access/update` 标志、`SSUBSCRIBE/SPUBLISH/PUBLISH` 等 `not_key` 命令返回无 key 参数错误；`OBJECT ENCODING` 对含字段 TTL 历史 hash 返回 `listpackex`、`OBJECT REFCOUNT` 对共享整数返回 `2147483647`；实现 `BGSAVE`/`BGREWRITEAOF` 子进程活动与 `MULTI/EXEC` 下的 `scheduled`/`in progress` 回复；补齐 `INFO commandstats`/`latencystats` 真实命令耗时统计以及 `INFO stats/clients/memory/persistence` 常用字段；`CONFIG GET *` 补齐真实 Redis 8 全部 203 个配置参数（含 `list-compress-depth`/`lfu-decay-time`/`hll-sparse-max-bytes`/`client-output-buffer-limit` 等）；Lua 数值转 RESP 整数采用 C cast 溢出/NaN 语义；扩展三引擎行为回归与真实 Redis 8 差分序列覆盖上述全部用例；`cargo test --workspace` 保持 241 项。
- 按真实 Redis 8.0.0 独立审计第十轮返工：修复 RESP2 `CLIENT TRACKING` 不再向 RESP2 连接注入 `invalidate` 帧（仅 RESP3 推送；含 `BCAST PREFIX`/`FLUSHALL`）；`INCRBYFLOAT`/`HINCRBYFLOAT` 改为真实 80-bit 长双精度解析/舍入/`%.17Lf` 风格格式化，支持缺失键、十六进制浮点输入（`0x10`）、存储值 `0x10`、正指数到 `1e999` 的精确十进制输出并保持空白/`inf`/`nan` 错误区分；容器扫描 `HSCAN/SSCAN/ZSCAN COUNT<=0` 返回官方 `ERR syntax error`（保持错误类型优先顺序）；旧式 `ZRANGEBYLEX`/`ZREVRANGEBYLEX` 负 `LIMIT offset` 返回空数组；`CLIENT LIST TYPE`/`ID` 实现校验与过滤（未知类型/缺失参数/非法 ID 官方错误，`master/replica` 空结果）；RESP double 改用 Redis 8 `fpconv_dtoa` `emit_digits` 布局规则，修正 Geo 坐标科学计数/最短十进制格式；实现 `WAITAOF` 参数范围、`appendonly` 禁用错误与结果；Lua `redis.acl_check_cmd` 返回 boolean、校验非法命令与无参数错误；`ZPOPMAX/ZPOPMIN` 非法 count 错误文本、`CLIENT TRACKING ON BCAST` 无前缀时 `TRACKINGINFO prefixes` 返回 `[""]`、`LOLWUT VERSION 5/6` 渲染对应版本画布与官方 trailer；扩展三引擎行为回归与真实 Redis 8 差分序列覆盖以上全部用例；`cargo test --workspace` 保持 241 项。
- 按真实 Redis 8.0.0 独立审计第九轮返工：修复只读命令/脚本防护——`GEORADIUS_RO`/`GEORADIUSBYMEMBER_RO` 拒绝 `STORE`/`STOREDIST`（含 `EVAL_RO` 调用）；`LMPOP`/`ZMPOP`（及阻塞变体）`COUNT<=0`/非法值统一返回 `count should be greater than 0` 且不弹出数据；修复缺失键 `BITPOS key 1` 返回 `-1`；补齐 Redis Lua 5.1 标准库/API：`bit.bswap/rol/ror`、`struct.size`（移除 `sizeof`）、`redis.REDIS_VERSION/REDIS_VERSION_NUM`、`redis.breakpoint/debug`、`cjson` 官方函数（`decode/encode_invalid_numbers`、`*_max_depth`、`encode_number_precision`、`encode_sparse_array`、`encode_keep_buffer`、`new`、`_NAME/_VERSION`）及参数范围错误、`redis.sha1hex(nil)` 空串哈希、真实 `os.clock()`；完善 `CLIENT TRACKING`：`OPTIN`/`OPTOUT` 经 `CLIENT CACHING` 生效，`BCAST` 下 `FLUSHDB/FLUSHALL` 推送 `invalidate null`，校验 `OPTIN+OPTOUT` 及跟踪中切换模式/`BCAST` 官方错误；`COMMAND GETKEYS` 支持 `SORT STORE` 与 `GETKEYSANDFLAGS` `OW/update`、`PING` 无 key 错误及 `EVAL` 0/非法 numkeys 空结果；强化 `ACL SETUSER` 用户名/64 位小写哈希/命令分类校验与 `resetpass`，`ACL DELUSER default` 错误、`ACL GENPASS` 1..4096 位校验、`ACL LOG` 整数校验；`XTRIM MAXLEN 0` 保留空 stream 键；区分 `INCRBYFLOAT`/`HINCRBYFLOAT` 空白、`inf` 输入与结果溢出错误文本；补齐 `CONFIG GET/SET` `list-max-listpack-size`/`hash-max-listpack-*`/`set-max-intset-entries`/`zset-max-listpack-*` 默认值与 `databases` 不可变、`slowlog-max-len` 范围错误及 `MEMORY USAGE SAMPLES` 校验；`INFO server` 返回真实监听端口、非零 run_id、真实 uptime，`INFO keyspace` 增加 `subexpiry=0`；`LATENCY HISTOGRAM` 基于真实命令耗时记录并对 `LATENCY RESET` 保持历史直方图；`XGROUP DESTROY` 缺失键官方错误；扩展三引擎行为回归与真实 Redis 8 差分序列覆盖上述全部语义；`cargo test --workspace` 保持 241 项。
- 按真实 Redis 8.0.0 独立审计第八轮返工：修复 Stream `XINFO STREAM FULL` 的 `max-deleted-entry-id`、`XAUTOCLAIM` 第三返回数组/删除 PEL、`XTRIM`/`XADD` `MAXLEN ~` 近似裁剪、`XCLAIM TIME/LASTID/JUSTID` 与 `XGROUP SETID` 选项校验；修复 ZSet store 变体拒绝 `WITHSCORES`，将 `HRANDFIELD/SRANDMEMBER/ZRANDMEMBER/SPOP/RANDOMKEY` 改为随机采样；实现 `CLIENT TRACKING` 普通/`BCAST PREFIX` 失效推送与 `TRACKINGINFO bcast`、`CLIENT PAUSE` 实际暂停、`CLIENT KILL` 过滤分支、`CLIENT UNBLOCK`；实现 `CONFIG GET port`/`CONFIG SET appendfsync`/`latency-monitor-threshold`、`LATENCY` 事件记录、`OBJECT IDLETIME` 访问时间跟踪、ACL selectors 解析与鉴权；完善 LRU/LFU 驱逐选择与文档/行为回归覆盖；`cargo test --workspace` 保持 241 项。
- 按真实 Redis 8.0.0 独立审计最新返工（第七轮）：校准核心差异——`SWAPDB` 双向迁移重名键与剩余键；`GEOSEARCHSTORE` 结果按 score 排序并实现 `STOREDIST`，Geo 使用 Redis 同源球面距离公式并校验经纬度范围；`GETRANGE` 双负索引交叉返回空串；`ZRANGE BYLEX WITHSCORES`/负 `LIMIT` 与 `ZUNIONSTORE WEIGHTS` 校验；Stream 新增 `max_deleted_entry_id`、`XSETID`/`MAXDELETEDID` 语义、`XADD LIMIT`/`XAUTOCLAIM COUNT`/`XINFO STREAM` 官方错误与 `MAXLEN ~` 近似裁剪；Lua 返回表按 Redis RESP3 语义编码 `map`/`set`/`double`/`big_number`/`verbatim_string`，`error({err=...})` 保留错误文本，`cjson.decode` token/1e400 与 `redis.setresp(3)` SMEMBERS Set 对齐；`DUMP`/`RESTORE` 补齐 LZF 压缩字符串解码、Stream type 21（含消费组）与 `IDLETIME`/`FREQ` 校验，`FUNCTION DUMP/RESTORE` 采用真实 RDB `FUNCTION2` 格式并支持双向跨实例；inline 协议处理未闭合引号协议错误与空引号参数；补齐 `CLIENT TRACKING/PAUSE/CACHING`、`DEBUG` 默认拒绝、`SLOWLOG GET`、`ACL SAVE/LOAD`、`MEMORY/MODULE/LATENCY` 输出、`PFDEBUG GETREG` dense 转换、List `OBJECT ENCODING` 以及 `MSET`/`MSETNX`/`EXEC`/`HELLO`/`COMMAND GETKEYS`/`CONFIG SET`/`HSETEX FIELDS`/`GEOADD NX XX` 错误文本；同步真实 Redis 8 差分探针、行为回归与文档；测试统计保持 `cargo test --workspace` 241 项。
- 按真实 Redis 8.0.0 独立审计六次返工：修复 Lua/`FCALL` ZSet 分数返回（RESP2 为字符串、`setresp(3)` 为 `{double=number}` 表，覆盖 `ZSCORE`/`ZINCRBY`/`ZMSCORE`/`cjson.encode`）；`cjson.null` 改为 userdata 并按数值格式输出 `-0`/`1e+20`/`1e-07` 等；Lua 沙箱提供受限 `os`（仅 `clock`）并移除 `module`/`print`；ZSet/RESP3 double 采用 Redis 8 短十进制/科学计数法格式（`1e-7`、`1e+20`、`-0`→`0`）；Pub/Sub 计数将普通频道+模式与 shard 分开；补齐 `GEOSEARCH` NaN/Inf 半径、`ANY`/`COUNT` 及坐标 ULP 校验，`HSETEX`/`HGETEX` 字段数错误文本，`OBJECT ENCODING` 在 `SETRANGE`/`APPEND` 后返回 `raw`，订阅态 `EXEC` 的 `EXECABORT Transaction discarded because of:` 前缀；`DUMP`/`RESTORE` 改为 Redis RDB 兼容序列化（CRC64、legacy/listpack/intset 编解码，String/Hash/List/Set/ZSet 可跨真实 Redis 往返）；同步差分/行为回归与文档；测试统计保持 `cargo test --workspace` 241 项。
- 按真实 Redis 8.0.0 独立审计五次返工：完善 `INCRBYFLOAT/HINCRBYFLOAT` 对小数输入的 64-bit 尾数 80-bit 风格解析/舍入/格式化（`0.1`、`3.0 + 1.000000000000000005` 等），修复 `XREADGROUP` 历史读取递增 pending delivery count 与 `XPENDING key group` 空 pending 第 4 项 null array；补齐 `GEOSEARCH` 负半径/负宽高/`ANY` 缺少 `COUNT` 的官方错误与 `HSETEX FIELDS` 参数数量不匹配错误文本；扩展真实 Redis 8 差分与三引擎行为回归覆盖上述用例；文档同步；测试统计保持 `cargo test --workspace` 241 项。
- 按真实 Redis 8.0.0 独立审计四次返工：修复 `EXPIRE/PEXPIRE/EXPIREAT/PEXPIREAT` 在同时给出 `XX` 与 `GT`/`LT` 时被 `XX` 短路的问题；修复 Stream `COUNT 0/负数` 语义（`XREAD/XREADGROUP` 视为不限制、`XRANGE/XREVRANGE COUNT<=0` 返回 null array）；实现 `HSCAN NOVALUES` 字段名输出与 `SSCAN/ZSCAN NOVALUES` 官方错误；`INCRBYFLOAT/HINCRBYFLOAT` 增加 80-bit 风格十进制解析/舍入（匹配 `1e100` 输出）并区分 NaN/Infinity 错误；修复 Lua `cjson.decode` 字符位置错误文本与 `cjson.encode` 前缀；将 `FUNCTION` 注册表通过通用 KV 隐藏命名空间持久化（`FUNCTION LOAD/DELETE/FLUSH/RESTORE` 同步写入，`wal`/`wal-fast` SIGKILL 恢复 `FCALL`/`FUNCTION LIST`）；实现真实 `CLIENT LIST` 多连接、`CLIENT KILL ID` 关闭目标连接、`SLOWLOG GET/LEN/RESET` 命令记录与 `slowlog-log-slower-than`/`slowlog-max-len`/`hz` 配置、以及真实 `MIGRATE`（目标连接受 `SELECT/AUTH/AUTH2/RESTORE`，支持 `COPY/REPLACE/KEYS`、TTL 与源键清理）；`redis_command_probe.py` 显式列出 12 个 Vector Set 模块 `V*` 为 Boundaries 排除项并在文档/README 说明真实 8.0 元数据与行为范围边界；扩展三引擎 `kill -9` 恢复回归验证 `FUNCTION` 持久化与行为测试覆盖管理命令/边界语义；测试统计保持 `cargo test --workspace` 241 项。
- 按真实 Redis 8.0.0 独立审计三次返工：修复空集合键残留根因（`save_nonempty` 对空 Hash/List/Set/ZSet 真正删除键，覆盖全部删除/弹出/裁剪命令）；补齐 Stream 语义：`XREADGROUP` 历史/pending 只返回该消费者 pending 条目、`XINFO STREAM FULL [COUNT n]` 的 `entries`/`groups`/`pending`/`consumers` 结构、`XTRIM`/`XADD` 的 `LIMIT` 需要 `~` 与尾随参数校验；修复 RESP2/RESP3 形状：`ZRANK/ZREVRANK WITHSCORE` 缺失返回 null array、`GEOSEARCH/GEORADIUS WITHCOORD` 返回 RESP3 double 与 Redis 精确格式、`PFDEBUG ENCODING` simple-string 与 sparse/dense 判定、`OBJECT ENCODING` 小整数集合 `intset` 与小列表 `listpack`；字符串/键边界：`SET` 多过期选项 syntax error、`GETRANGE` 负 end 夹取、空字符串 `BITPOS` 区分、LCS 按 Redis 算法 tie-break/IDX 区间、`ZDIFF/ZDIFFSTORE` 拒绝 `WEIGHTS/AGGREGATE`、LPOS RANK 0 官方错误；`CONFIG GET maxmemory*` 增加 `maxmemory-samples`/`maxmemory-eviction-tenacity`/`maxmemory-clients`，`CONFIG SET maxmemory`/policy 错误参数与枚举顺序对齐；Lua `cjson` 序列化错误加 `user_script:N:` 前缀；扩展真实 Redis 8 差分与三引擎行为回归覆盖上述全部用例；测试统计保持 `cargo test --workspace` 241 项。
- 按真实 Redis 8.0.0 独立审计二次返工：对齐 `HELP` 官方 RESP 简单字符串输出（新增 `tests/redis/help_8.0.json` 采集快照，覆盖 `CLIENT/COMMAND/ACL/PUBSUB/CONFIG/FUNCTION/SCRIPT/XINFO/XGROUP/OBJECT` 等 13 个容器家族）；`INFO`/`CLIENT INFO`/`CLIENT LIST`/`LOLWUT` 在 RESP3 编码为 verbatim string（`=len\r\ntxt:...`）；修复 `PING` 上限 arity、`HELLO` 选项错误大小写、默认用户 `AUTH default <pw>`/`HELLO AUTH` 在 `nopass` 下成功、`SCAN` 负游标/非法游标错误与合法 `+` 游标；补齐 Redis 8 Hash 字段 TTL：`HSETEX`/`HGETEX`/`HEXPIRE*` 支持 `EX 0`/立即删除、互斥选项、`FIELDS numfields` 校验与官方错误优先级/文本；`PFADD key` 空元素创建语义、`ZADD GT LT` 冲突文本、`COMMAND LIST FILTERBY` 语法错误、`GEOPOS` 坐标精度与 RESP3 double、`ACL GETUSER/LIST` 命令归一化与去重、`ACL DRYRUN` 实际命令/key/channel 鉴权（bulk 详细拒绝、未知命令与 arity 校验）、Lua 严格全局读取（缺失变量官方错误）、`REPL_NONE/REPL_AOF/REPL_REPLICA/REPL_ALL` 常量、脚本内 `PUBSUB` 查询、`register_function` 参数/错误与 `FUNCTION LOAD` 元数据错误文本、`FCALL/FCALL_RO` numkeys 校验顺序与错误文本；`MULTI/EXEC` 内 `SUBSCRIBE/PING` 回复形状与订阅状态；`XINFO GROUPS entries-read` 在 `$` 组/增删裁剪/`XGROUP SETID [ENTRIESREAD]` 下与 Redis 8 一致；扩展 `tests/redis_differential.py` 最新审计用例（仅真实 Redis 8 运行）及三引擎 `redis_behavior_interop.py` 回归；测试统计保持 `cargo test --workspace` 241 项。
- 按真实 Redis 8.0.0 独立审计返工：元数据切换为从实时 Redis 8.0.0 采集的完整快照 `tests/redis/commands_8.0_full.json`（`COMMAND COUNT=265`、`COMMAND LIST=394`、嵌套子命令、真实 key_specs/flags/文档、`ACL CAT` 21 类别，`COMMAND GETKEYSANDFLAGS` 与 Redis 8 逐项一致；TSV 更新为快照紧凑投影 394 行）；实现 `ACL SETUSER` 密码 SHA-256 存储、`AUTH` 自定义用户及命令/key/channel `NOPERM` 实际鉴权与 `ACL LIST/GETUSER sanitize-payload`；补齐 `no-writes` 在普通 `FCALL` 下强制、`FUNCTION LOAD` flag/元数据校验与重名错误、`SCRIPT LOAD` 编译期校验、`error_reply` 前缀、`redis.setresp(3)` 的 `map` 字段语义及 Lua 错误行号/格式；修复 OOM 仅阻断 `denyoom` 命令（`DEL`/`UNLINK`/`EXPIRE`/`PERSIST`/`RENAME`/`FLUSHDB` 仍可用）、`LCS IDX/WITHMATCHLEN/MINMATCHLEN`、全局严格整数解析（拒绝 `+`/前导零及对应命令错误文本）、`EXPIRETIME` 向上取整、`XINFO GROUPS entries-read=nil`、`SWAPDB`/`XADD 0-0`/`ZADD NX XX`/NaN/`HINCRBYFLOAT` 错误格式；实现 `CLIENT KILL ID/BAD`、`NO-EVICT/NO-TOUCH` 校验、`TRACKING REDIRECT` 校验与 `TRACKINGINFO`、`CLIENT REPLY OFF/SKIP` 真实回复抑制；扩展真实 Redis 8.0 协议差分、行为回归与可执行探针覆盖上述语义，修复后台过期清理线程与命令执行未共用 KV 锁导致偶发事务冲突（`GET` 过期键偶发失败）；文档同步真实元数据/边界；测试统计保持 `cargo test --workspace` 241 项。
## 2026-02-22

- 按第三轮独立审计补齐边界语义：`BITFIELD_RO` 仅允许 GET、`SORT_RO` 拒绝 STORE，且 `EVAL_RO`/`FCALL_RO`（`no-writes`）不会通过只读变体写入；`MULTI` 内 `SELECT` 按队列顺序切换 DB 并正确提交，`WATCH` 在 `MULTI` 内仅报错不触发 `EXECABORT`；`EXPIRE*` 在访问键前完成整数与选项冲突/未知选项校验（官方错误文本），`GETEX` 先校验选项互斥/语法且缺键返回 nil；`BITPOS` 空键、`LPOS` 负 COUNT/MAXLEN、`ZRANGESTORE` 结果排序、`XPENDING` idle 毫秒/范围/IDLE/consumer 过滤、`OBJECT ENCODING` int/embstr/raw、`SCAN`/`HSCAN`/`SSCAN`/`ZSCAN` 游标解析（`ERR invalid cursor`、±游标接受）、`CLIENT REPLY/TRACKING/CACHING` 状态与错误、`PSETEX` 错误命令名、`GETBIT`/`SETBIT` offset 错误、`GEOADD` 坐标/浮点错误、`ZUNIONSTORE` 负 numkeys、`BUSYGROUP`/`NOGROUP` 官方消息、`XINFO GROUPS` lag/entries-read 与 `XINFO CONSUMERS` idle/inactive（含 `active_time_ms` 序列化）全部对齐；`COMMAND INFO` 填充子命令与 key_specs、flags/ACL 类别按 RESP 简单字符串/集合、`COMMAND GETKEYSANDFLAGS` 按命令返回 `RO/access`/`OW/update`/`RM/delete`、`COMMAND DOCS` 增加 arguments/history、`ACL CAT` 完整 21 类别/小写命令/未知类别错误、`ACL GETUSER` 增加 selectors；扩展 `tests/redis_behavior_interop.py`、`tests/redis_differential.py` 与兼容门禁；`cargo test --workspace` 共 241 项，`Cargo.lock` 73 包。
- 按第二轮独立审计继续修复：实现 `SHUTDOWN`（独立进程退出码 0）与 `MONITOR` 跨连接实时命令流；Lua 脚本只读限制改由官方命令元数据 `noscript`/`write` flags 驱动并支持 `TIME`/`PUBLISH`/`SELECT`/`INFO`/`COMMAND`/`SLOWLOG`、`redis.acl_check_cmd`、只读全局表沙箱与字符串 `pcall` 错误对象；`FUNCTION` 记录/返回描述与 flags（`no-writes`）、拒绝跨库重名函数、校验 `FUNCTION FLUSH` 选项并按 `FCALL_RO` 强制 `no-writes`；修复 `BITCOUNT ... BIT`、`BITFIELD` OVERFLOW SAT/FAIL 与 `u64` 拒绝、`ZINTERCARD LIMIT`、`ZMPOP`/`BZMPOP` 嵌套 pair 形状、`SORT` 非数字错误、Stream `BUSYGROUP`/`NOGROUP`/`XACK`/`XSETID` 边界、`GETEX` 互斥选项、`OBJECT` 缺失值/LFU `FREQ`、`LPOP`/`RPOP`/`SPOP`/阻塞超时 RESP 形状与 `HINCRBY` 错误文本、`PUBLISH`/`SUBSCRIBE` RESP2 订阅态限制及 `PING` 形状；扩展 `tests/redis_behavior_interop.py`、`tests/redis_differential.py` 与 `tests/redis_compat_gate.py` 回归；文档统计同步。
- 按独立审计补强 Redis 8.0 兼容并加固外部验证：补齐 `FUNCTION`/`FCALL`/`FCALL_RO` 与 Lua `cjson`/`bit`/`cmsgpack`/`struct`/`redis.setresp`/`set_repl`/`replicate_commands`/`log`，修复 Lua 内 `MEMORY USAGE` 调用（真实 asynq 脚本路径）；`MULTI/EXEC` 改用 overlay 批次经 `kv_apply` 原子提交、`WATCH` 增加版本号+快照双判定（修改后还原也中止），补齐 `MOVE`/`COPY DB`/`SWAPDB`/`CONFIG` 可变参数+`maxmemory` 驱逐+OOM、`INFO` 实时统计、`CONFIG RESETSTAT`、RESP3 Map/Set/Double/PairMap 与 `HGETALL`/`ZRANGE WITHSCORES`/`ZPOPMIN`/`XREADGROUP`/ACL/Stream 响应形状、`MEMORY`/`ACL`/`SLOWLOG`/`LATENCY`/`PFDEBUG`/`MIGRATE`/保存与复制禁用错误、`COMMAND GETKEYSANDFLAGS` 等；HLL 改为 16384 寄存器 dense 实现，SCAN 使用 `Storage::scan_from` 行游标，泛型 KV 扫描/保存点保持三引擎 conformance；新增 `tests/redis_behavior_interop.py`、`tests/redis_command_probe.py`（391/405 安全行可执行探针）、`tests/redis_official_subset.py`（Redis 8.0 官方测试适配子集）、`tests/redis_differential.py`（真实 `redis-server` RESP2/RESP3 协议差分）、`tests/redis_asynq_test.sh`/`redis_asynq_gate.py`（asynq v0.25.1 根包 123/123（含子测试）通过、`x/rate` 17/17 通过），并将原子多键事务加入三引擎 `kill -9` 恢复断言；同步 `docs/redis_compat.md`、`docs/testing.md`、`docs/architecture.md`、`docs/operations.md`、`README.md`、`README.en.md` 与 `tests/redis/README.md`；`cargo test --workspace` 共 241 项，`Cargo.lock` 73 包。

- 新增 Redis Lua 5.1 脚本支持：引入经用户批准的白名单依赖 `mlua`（vendored Lua 5.1），实现 `EVAL`/`EVAL_RO`/`EVALSHA`/`EVALSHA_RO`、`SCRIPT LOAD/EXISTS/FLUSH/KILL/DEBUG`、`redis.call`/`redis.pcall`/`error_reply`/`status_reply`/`sha1hex`/`log` 与 `KEYS`/`ARGV` 环境；嵌套命令经 `yasql-ir` KV VM 执行并带脚本禁用/只读写命令校验；脚本缓存随 `IrRuntime` 生命周期管理，`EVAL` 自动缓存（SHA-1）。新增 `yasql-ir` SHA-1 测试与 2 项 Redis 脚本单测，`cargo test --workspace` 共 241 项；`Cargo.lock` 73 包。
- 新增通用 KV 存储接口：`yasql-storage-api` 扩展 `KvStorage`/`KvEntry`/`KvRecord`/`KvScanPage`/`KvBatchOp`/`KvCondition` 与 `Storage::allocate_row_ids`，底层隐藏表 `yasql.__yasql_kv_v2` 使用二进制键与复合主键 `(ns,k)`；`kv_get/kv_set/kv_delete/kv_apply/kv_scan/kv_all/kv_flush/kv_clear/kv_purge_expired` 全部经通用 `Storage` 行与 `commit_txn` 接口实现，提供原子多键批次、命名空间隔离、游标扫描与过期清理；`memory`/`wal`/`wal-fast` 通过同一 conformance 及重开恢复测试，Redis 适配器移除具体存储引擎依赖，`tests/pg_redis_test.sh` 三引擎及 kill-9 持久化继续通过；`cargo test --workspace` 共 241 项。
- 实现 Redis 8.0 协议/命令框架：从 `redis/redis` tag `8.0.0`（commit e91a340e…）的 `src/commands/*.json` 提取 405 条命令事实清单 `tests/redis/commands_8.0.tsv`（附 `scripts/extract_redis_commands.py`），实现 `COMMAND`/`COUNT`/`INFO`/`DOCS`/`LIST`/`GETKEYS`、全命令 arity/未知命令/未知子命令错误；新增 RESP3 编解码与 `HELLO 2/3`、`CLIENT ID/GETNAME/SETNAME/SETINFO/INFO/LIST/GETREDIR/HELP`、`INFO` 分节、`CONFIG GET/SET`、`MODULE LIST`、`TIME`、`RESET`、`SELECT` 多 DB 与 `FLUSHDB/ALL` 选项校验；`tests/pg_redis_test.sh` 真实 RESP 回归扩展覆盖 RESP3 map、元数据/错误与 DB 隔离，`cargo test --workspace` 共 241 项。
- 补齐 Redis 核心数据类型与键空间命令：新增字节级 `KvStore` 原始读写/游标扫描契约与二进制安全编码（Str/Hash 字段级 TTL/Set/List/ZSet/Geo/Stream/HLL），重写 IR 数据命令执行器实现 key/TTL/过期条件、String/Bitmap、Hash（含 Redis 8 `HGETEX`/`HSETEX`/字段 `HEXPIRE`/`HTTL`/`HPERSIST`/`HGETDEL`）、List、Set、ZSet 全范围/字典序/集合运算、Geo（与 Redis 一致的 52-bit geohash/坐标/GEOHASH/GEOSEARCH/GEOSEARCHSTORE）、HLL、Stream（XADD/XRANGE/XDEL/XTRIM/XGROUP/XREADGROUP/XACK/XPENDING/XCLAIM/XAUTOCLAIM/XINFO 等）与 SORT/DUMP/RESTORE；`tests/pg_redis_interop.py` 接入 `tests/redis_data_interop.py` 在 memory/wal/wal-fast 三引擎验证并覆盖 `kill -9` 后跨类型持久化恢复，`cargo test --workspace` 共 241 项。
- 补齐 Redis 事务/PubSub/阻塞/过期与 Lua 能力：`MULTI`/`EXEC`/`DISCARD`/`WATCH`/`UNWATCH`（WATCH 快照脏检测、队列校验与 EXECABORT、EXEC 持 KV 锁原子执行）；共享 Pub/Sub hub 支持 `SUBSCRIBE`/`PSUBSCRIBE`/`SSUBSCRIBE`、取消订阅、`PUBLISH`/`SPUBLISH`、`PUBSUB CHANNELS/NUMSUB/NUMPAT/SHARD*` 与断连清理；`BLPOP`/`BRPOP`/`BLMOVE`/`BRPOPLPUSH`/`BLMPOP`/`BZPOPMIN`/`BZPOPMAX`/`BZMPOP`/`XREAD`/`XREADGROUP` `BLOCK` 轮询等待/超时回复；后台 100ms 主动过期回收；Lua 增加 `cjson.encode/decode`（含 `cjson.null`）与 `bit` 32 位位运算库，并在真实 RESP 回归 `tests/redis_tx_pubsub_interop.py` 中覆盖三引擎与 `kill -9` 持久化。
- 接入 Redis 8.0 兼容门禁：新增 `tests/redis_compat_test.sh`、`tests/redis_compat_gate.py` 与 `tests/redis/README.md`；实时验证 405 条官方命令元数据 `COMMAND COUNT/LIST/INFO/DOCS` 100% 匹配、`yasql-protocol-redis` 不依赖具体存储引擎，并运行真实 `redis-cli`（RESP2/RESP3/`--pipe`）和 `redis-benchmark` 客户端，随后复用三引擎 `tests/pg_redis_interop.py` 数据/事务/PubSub/阻塞/过期/Lua/`kill -9` 回归。

## 实现 next-key/gap 锁与完整 MVCC 读视图池

- 新增 `ReadViewPool`（稳定 view id + snapshot 时间戳映射）：`State`/`FastState` 按活跃视图集合精确回收行/唯一键/二级索引历史版本，只保留最新版本与每个活跃视图可见版本；`Storage`/memory/wal/fast-wal/`Txn`/executor/server 全链路支持 open/close 视图，提交、回滚、README/RC 重绑与连接断开/重置均正确注销，`active_read_view_count()` 可观测。
- 新增 next-key/gap 锁与插入意向锁：`LockManager` 支持列 KeyPart 区间锁、区间冲突等待/1205 超时/1213 死锁、`SAVEPOINT` lock checkpoint 与 ROLLBACK TO SAVEPOINT 锁回滚（升级 S→X 回滚恢复原模式），SELECT FOR UPDATE/SHARE 范围/缺失键/非唯一二级索引等值与范围谓词、事务性 UPDATE/DELETE 范围谓词、INSERT/UPDATE 新键均纳入；RR 锁定读使用临时 current-read 视图并在语句后恢复快照，保证普通 SELECT 稳定可见；SAVEPOINT 固定独立 read view，回滚/释放/提交/死锁自动回滚/断连均注销，避免版本被 GC 丢失。`isolation_locks_interop.py` 扩展真实 mysql-connector 协议回归（49+2 checks，含 WAL kill-9 重启）。
- 按审计补强：事务性 UPDATE/DELETE 保留独立 consistent read view（普通 SELECT 在 RR 下不被 DML 推进快照）；范围 UPDATE/DELETE 在扫描前刷新当前读以覆盖快照后提交的行并可通过 `TableCommit` 更新/删除；无任何索引列的表使用隐式 clustered-index 全表 gap 锁；`Txn::rebase_read_committed` 保持 `base`（最新已提交基线）与 `state`（含本地未提交差异）分离，修复 rebase 后已有本地 UPDATE/INSERT/DELETE/跨表修改在 COMMIT 时丢失的问题；`isolation_locks_interop.py` 扩展真实 mysql-connector 回归（66+2 checks，含 RR/RC 多次 DML rebase 后本地写保留与提交、RR DML 快照、范围当前读与无索引 gap）。
- 修复 reactor 延迟移交连接断连清理：`ReactorConn::drop` 关闭 savepoints/事务读视图、回滚事务并清理未提交覆盖与锁；新增 `tests/reactor_cleanup_interop.py` 真实 mysql-connector 回归并接入 `tests/fast_wal_parallel_ack_test.sh`。
- 新增引擎/存储/协议回归：`next_key_gap_locks_block_range_inserts`、`next_key_secondary_savepoint_rr_and_mvcc_views`、`rr_dml_consistent_snapshot_range_current_read_and_no_index_gap`、`rebase_preserves_local_dml_changes_across_commits`、`deadlock_rollback_releases_read_view`、`read_view_pool_prunes_unneeded_intermediate_versions`、`fast_read_view_pool_prunes_unneeded_intermediate_versions`、LockManager unit gap/savepoint 测试、WAL/FastWAL gap+read-view reopen 测试、`next_key_gap_savepoint_and_rr_views_over_the_wire`（wire_it）；`cargo test --workspace` 共 229 项，文档与 COMPATIBILITY 同步。

## 新增 go-sql-driver/mysql 真实协议兼容门禁

- 新增 `tests/orm/run_gomysql_driver.sh`：在临时目录按固定 commit 拉取上游 `go-sql-driver/mysql`，自签临时 TLS 证书启动 `--storage memory` 实例，运行全部真实服务器测试（927/933 通过，0 失败，6 条上游环境条件跳过逐条列明），写入 `reports/orm_runs/gomysql.json` 并接入 ORM/驱动兼容报告与每周 CI（Go 工具链升级至 1.27.x）。
- 补齐驱动所需协议/执行能力：完整列类型元数据（TINYINT/SMALLINT/MEDIUMINT/INT/BIGINT 及 UNSIGNED、BOOLEAN/TINYINT(1)、YEAR、FLOAT/DOUBLE precision、DECIMAL 精度、CHAR/VARCHAR/BINARY/VARBINARY/TEXT/BLOB/ENUM/SET/BIT）、DATETIME/TIME 微秒精度与二进制编码、TLS 握手不吞并 ClientHello、连接 collation、只读会话/事务、SIGNAL 与存储过程多结果集、LOAD DATA LOCAL INFILE、prepared unsigned uint64、UPDATE changed-rows 与 CLIENT_FOUND_ROWS、集合运算类型元数据同步、BIT 文本协议字节编码。
- 扩展 `orm_client_compatibility_regressions`、协议单测与 `gorm_orm_compat_over_the_wire` 真实协议回归；同步 README/README.en/docs/testing/docs/architecture/COMPATIBILITY 与生成报告。

## 新增 XORM 真实 MySQL 测试门禁

- 新增 `tests/orm/run_xorm.sh`：在临时目录拉取上游 `go-xorm/xorm`，通过 `go test -db=mysql -conn_str=...` 运行全部 XORM 真实 MySQL 协议测试（243/243 通过，0 失败，0 跳过），并写入 `reports/orm_runs/xorm.json` 与 ORM 兼容报告/每周 CI。
- 补产品兼容：`UPDATE ... ORDER BY ... LIMIT` 解析与执行（按排序截断目标行）；`DEFAULT CURRENT_TIMESTAMP[(n)]` 元数据/执行支持（`information_schema.COLUMNS.COLUMN_DEFAULT`、`SHOW CREATE TABLE`、默认值填充）以及 `ON UPDATE CURRENT_TIMESTAMP(n)` 消费。
- 扩展现有 `orm_client_compatibility_regressions` 回归；`python3 scripts/generate_orm_report.py --check` 现在覆盖六个 ORM 门禁；`.github/workflows/orm-weekly.yml` 增加 XORM 步骤；文档同步 README/README.en/docs/testing/docs/architecture/COMPATIBILITY。

## 主流语言 ORM 兼容质量报告与每周门禁

- 新增机器可读与人类可读 ORM 兼容质量报告：`reports/orm_runs/*.json` → `reports/orm_compatibility.json` / `.tsv` / `docs/orm_compatibility.md`，由 `scripts/generate_orm_report.py` 确定性生成并支持 `--check`。
- 新增五套真实 MySQL 协议 ORM 门禁：GORM（上游全量 `go test ./...`）、SQLAlchemy(Python)、Prisma(Node.js/TypeScript)、Hibernate ORM(Java)、Laravel Eloquent(PHP)；全部通过 `--storage memory` 临时实例，0 失败。
- 修复 ORM/客户端暴露的 yasql 兼容问题：三部分限定信息模式列与 DML 列解析、预处理元数据限定名、协议 OK/EOF 状态字 `SERVER_STATUS_IN_TRANS`（PHP PDO/Laravel 事务识别）、`CURRENT_TIMESTAMP(n)` 默认值与引号包裹的 `COLLATE '...'` 表选项解析；新增引擎/协议回归（`cargo test --workspace` 共 218 项）。
- 新增 `.github/workflows/orm-weekly.yml`：每周日 03:00 UTC 与手动触发，在 `RUNNER_TEMP` 中安装/运行五套门禁，生成/校验报告、上传制品并提交刷新后的报告文件，结束时清理临时目录与 Go/Node/Maven/Composer/Python 缓存，不在仓库保留 ORM 源码或本地数据库。
- 文档同步：`README.md`、`README.en.md`、`docs/testing.md`、`docs/architecture.md`、`COMPATIBILITY.md`、`tests/go_mysql_server/README.md`。

## GORM 上游兼容与每周 CI 门禁

- 补齐 GORM MySQL dialect 依赖语义：`DROP TABLE ... CASCADE`、表达式 ORDER BY 绑定/预处理元数据、多行 INSERT（含 `ON DUPLICATE KEY UPDATE`）LAST_INSERT_ID 取首个自增 ID、`DEFAULT` 与空元组 INSERT、`SET @var := ?`/行构造参数绑定、`SAVEPOINT`/`ROLLBACK TO SAVEPOINT`、`FOREIGN_KEY_CHECKS=0` 下表删除放行、无 GROUP BY 的 `HAVING` 别名过滤、限定星号投影与派生表 JOIN、`ALTER TABLE RENAME TABLE/COLUMN/INDEX`、`DROP CONSTRAINT`（FK/索引/唯一约束）、索引 `COMMENT`、`DATETIME_PRECISION` 元数据。
- 新增 `gorm_compatibility_regressions` 引擎回归、`gorm_orm_compat_over_the_wire` 真实协议回归，并将 wire 测试的 LAST_INSERT_ID 断言修正为 MySQL 语义（`cargo test --workspace` 共 217 项）。
- 新增每周 ORM CI 门禁（后续扩展为 `.github/workflows/orm-weekly.yml`）：在 runner 临时目录运行真实客户端套件，连接 `--storage memory` 临时实例，退出即清理临时目录与缓存，不占本地存储；同步 `docs/testing.md`、`COMPATIBILITY.md` 与统计文档。

## SQLancer 本地持续差分测试与 CI 兼容修复

- `Dockerfile` 补全 workspace `crates/` 拷贝；产品默认 collation（server/connection/database/table）对齐既有 mtr/go-mysql-server 门禁的 `utf8mb4_0900_ai_ci` → `utf8mb4_0900_bin`（目录默认标记仍保留 `utf8mb4_0900_ai_ci`）；`information_schema.collations`/`collation_character_set_applicability` 暴露完整 286 项目录元数据以匹配 MySQL/GMS 查询；remote CI（test+docker）恢复全绿。
- 新增 `.mise.toml`（Java 21.0.2）与 `tests/sqlancer_test.sh`（SQLancer v2.0.0 MySQL provider 本地持续 fuzz，固定依赖 SHA-256、多轮/多种子、不接入 GitHub CI）；新增 `docs/sqlancer.md` 工作流与边界说明。
- SQLancer 兼容修复：Connector/J 初始化变量（`license`/`performance_schema`/`query_cache_type`）及类型推导、SQLancer 全部 `SET` 系统变量、`INSERT/UPDATE/DELETE` 多修饰符、列 `STORAGE`/`COLUMN_FORMAT`、`IS UNKNOWN`、`BIT_COUNT()`、自动命名内联 UNIQUE 约束的 `DROP INDEX`；修复快速谓词三值逻辑（`NULL`/`NOT NULL`/`IS UNKNOWN` TLP 分区不重不漏），新增 `sqlancer_compatibility_regressions` 回归测试（总计 213 项）。



## 审计返工：字符集/协议/排序/前缀索引/系统变量/SHOW CREATE 修复

- 系统变量 `character_set_*`/`collation_*` 在 `SET` 时校验（未知/未支持字符集报 1115、未知/未支持 collation 报 1273 且不污染会话），字符集与配对 collation 联动（`SET character_set_connection=gbk` 同步 `gbk_chinese_ci`，反之同步字符集并支持 DEFAULT 重置）；服务端/连接/库默认统一为目录默认 `utf8mb4`/`utf8mb4_0900_ai_ci`，`SHOW VARIABLES`/`@@` 与会话值一致。
- 列级 `CHARACTER SET`/`COLLATE` 在 CREATE/ALTER 中任意顺序均校验配对一致性（不匹配 1253、未知字符集 1115、未知/未支持 collation 1273），不落库矛盾元数据；协议列定义中的表名/列名标签按 `character_set_results` 编码（含数值列标签），非 UTF-8 客户端不再乱码/报错。
- 排序规则 coercibility/derivation 贯通字面量与字符串函数：字面量按 `collation_connection`（coercibility 4）、列/`CONVERT`/`UPPER`/`LOWER`/`CONCAT`/`TRIM`/`SUBSTRING` 等派生字符串表达式继承字符串参数最低 coercibility（2）、显式 `COLLATE` 为 0；同 coercibility 冲突报 1267；字符串函数参与比较/LIKE/IN/BETWEEN/CASE/GROUP BY/DISTINCT/窗口分区均按结果 collation 归一化。
- `ORDER BY` 表达式/显式 `COLLATE` 与窗口 `ORDER BY`/peer 判定按 collation 语义排序（`ORDER BY v COLLATE ...`、`ORDER BY UPPER(v)`、`ORDER BY CONCAT(v,'')`、`ROW_NUMBER() OVER (ORDER BY v)`）；BLOB 列的 `CHARSET()/COLLATION()` 返回 `binary`/`binary`。
- `SHOW CREATE TABLE` 回显列级 `CHARACTER SET`/`COLLATE`（与表默认不同时输出，可重建无损保留列字符集语义）；`SHOW FULL COLUMNS` 与 `SHOW TABLE STATUS` 的 collation 取自真实列/schema 元数据（移除硬编码）。
- `SET CHARACTER SET` 按 MySQL 语义设置 client/results 为目标字符集、connection/collation 为当前库默认值；`SET NAMES DEFAULT`/`SET CHARACTER SET DEFAULT` 使用当前库默认值；`USE`/`COM_INIT_DB` 刷新 `@@character_set_database`/`@@collation_database`；WAL/FastWal `create_database` 默认统一为 `utf8mb4_0900_ai_ci`；docs/sql、operations、concurrency 与 CLI 帮助同步字符集行为。
- MySQL 协议列 charset id 按结果字符集/二进制列动态设置（gbk=28、utf8mb4=255、binary/BLOB=63），不再硬编码 33；原始协议回归脚本覆盖字段 id 与字节。
- legacy `_bin`/general collation 按 PAD SPACE，`_0900_*`/binary 按 NO PAD（TSV 显式 PAD_ATTRIBUTE 列）；移除 VARCHAR 无条件尾空格裁剪（保留 CHAR 语义），NO PAD 唯一键区分 `'a'`/`'a '`；`CHAR_LENGTH`/`LENGTH`/`HEX` 按表达式/列字符集处理。
- `CONVERT`/`CAST CHARACTER SET`/`_charset` 保留目标字符集/ collation 元数据（`CHARSET()`/`COLLATION()` 真实返回），列写入校验字符集可表示性（gbk 拒绝 emoji 1366），`binary` 字符集列对 `X'00FF'`/`0xFF` 无损往返。
- 实现 `CREATE UNIQUE INDEX ... (v(n))` 与表内前缀索引的截断键生成/唯一前缀校验（Memory/FastWal），查询规划器对前缀索引保守扫描；补全 38 字符集矩阵 roundtrip/非法输入、WAL/FastWal 非 UTF-8 重启、真实客户端 kill -9 持久化回归；`cargo test --workspace` 共 212 项。


## 字符集与主流 collation（主要实现 A）

- 新增 38 个字符集编解码（静态表由仓库脚本离线生成，未支持 `dec8`/`keybcs2`/`swe7` 明确报错）、41 项字符集目录与 286 项目录 collation（79 个标记支持）；`SHOW CHARACTER SET`/`SHOW COLLATION`/`information_schema`/系统变量/`SET NAMES`/DDL `CHARSET`/`COLLATE`/`SHOW CREATE`/错误码 1115/1253/1273/1267。
- 列/表字符集与 collation 持久化到 WAL/snapshot（兼容旧 schema 记录），Memory State 与 FastWal/fast_state 唯一键、二级索引、范围查找、排序、LIKE、GROUP BY/DISTINCT 与表达式 `COLLATE` 使用列 collation；MySQL 协议握手 collation、客户端 SQL 解码与结果集按连接字符集编码接通。
- 库级 `CREATE DATABASE ... CHARACTER SET/COLLATE` 元数据持久化并在 `SHOW CREATE DATABASE`/`information_schema.schemata`/建表继承中生效；新增 `tests/charset_test.sh`（mysql-connector 真实客户端 8 字符集 + 重启持久化），3 次 load 最终中位见 `docs/perf/README.md` 与 `docs/perf/charset_*`。
- `cargo test --workspace` 共 212 项（原 203 项完整保留并新增 9 项）；支持矩阵与边界见 `docs/charset.md`。



### 架构收口：执行层与协议 crate 拆分、实例级 IR Runtime
- 新增 `crates/yasql-sql`（lexer/parser/AST）、`crates/yasql-exec`（Session/事务/执行器）、`crates/yasql-error-analysis`、`crates/yasql-protocol-mysql`、`crates/yasql-protocol-pg`、`crates/yasql-protocol-redis`；RESP2 编解码从 `yasql-ir` 移入 Redis 协议 crate，IR 保持协议无关。
- 根 `src/sql/` 仅保留 facade re-export；MySQL/PG/Redis 协议适配不再依赖根 server 内部模块，`engine` 通过 `yasql-exec` crate 统一提供给三协议。
- `IrRuntime` 增加有界 FIFO 计划缓存与 evictions 统计、实例级 `kv_lock`；`RunningServer` 持有独立 `IrRuntime` 并注入连接 Session/PG/Redis 配置，`SHOW STATUS` 暴露实例级 `Ir_*` 指标；没有全局静态 KV 锁串行点。
- 文档/统计同步：工作区 12 个成员 crate、Cargo.lock 51 个包、209 项测试；架构图与并发说明更新。


### IR、安全 JIT 编译层与 PostgreSQL/Redis 协议
- 新增 workspace crate `crates/yasql-ir`：协议无关 SQL/KV IR、常量折叠与验证、按 SQL/命令形状缓存的安全 JIT 式计划编译、SQL/KV VM；SQL AST 移入该 crate 并由根 crate re-export，无新外部依赖、零 `unsafe`。
- MySQL `execute_sql` 路径接入 IR 编译/缓存/VM（`server` 查询路径与快速路径保持兼容）；新增 `--pg-port`（PostgreSQL wire v3：Startup/认证/Simple Query/基础 Extended Query/错误与类型映射）与 `--redis-port`（Redis RESP2：AUTH 与首批字符串/哈希/集合/列表/TTL 命令，经 IR KV VM 持久化到存储层隐藏表，覆盖 memory/wal/wal-fast 并在 kill -9 后恢复）。
- IR 热路径优化：`sql_shape` 哈希改为无分配流式计算、计划缓存改用 `RwLock`、快路径线程本地 last-shape 微缓存、无常量可折叠 SQL 跳过 AST 克隆、MySQL prepared 语句复用原始 SQL 作为 IR 缓存键（不再 `format!("{:?}", bound)`）。
- 新增 `tests/pg_redis_test.sh`/`tests/pg_redis_interop.py` 真实协议回归与 IR/MySQL 经 IR 回归；`cargo test --workspace` 共 209 项；`Cargo.lock` 共 51 个包（内部 path crate 新增 `yasql-ir`）；policy/CI/文档/`COMPATIBILITY.md` 同步。


### 存储层重构为 workspace 子 crate
- 引入 Cargo workspace：`crates/yasql-core`（Value/Column/错误/MySQL type 常量）、
  `crates/yasql-storage-api`（`Storage` trait、TableSchema/IndexDef/KeyPart、共享校验/锁、
  通用 MVCC `State`、WAL record 编解码、conformance）、`crates/yasql-storage-memory`、
  `crates/yasql-storage-wal`、`crates/yasql-storage-fast`（`fast_wal` + `fast_state` 同 crate）；
  三个引擎 crate 仅依赖 `yasql-core` + `yasql-storage-api`，彼此无依赖。
- 根 `yasql` crate 通过默认 features `storage-memory`/`storage-wal`/`storage-fast-wal`
  组装并用 `StorageKind` 分发；`--storage memory|wal|wal-fast`、WAL 先 `fdatasync` 再
  apply/ACK、单连接 FIFO、跨批 ACK 屏障、同批跨连接并行与 CPU 亲和/RT 回退语义保持不变。
- `tests/repo_policy_check.sh` 扩展为扫描 `crates/` 零 `unsafe`、检查 workspace 各 manifest
  的依赖白名单及引擎间无互相依赖；`scripts/generate_compat.py` 与测试统计改为汇总
  workspace 全部 crate（209 项测试完整保留）；CI/release 工作流改用 `--workspace`。
  `Cargo.lock` 包数变为 44（新增 5 个内部 workspace crate）；文档同步 workspace 依赖图、
  crate 职责、feature 默认值、policy/CI 与测试分布。
- 拆分后验证：`cargo test --workspace` 209 项全过、`cargo clippy --workspace --all-targets -- -D warnings`、
  `tests/repo_policy_check.sh`、`wal`/`wal-fast` 恢复/ kill9/隔离锁/外键/多库/关闭/跨库/并行 ACK 门禁全过；
  连续 3 次 `tests/load.sh 3360` 为 14799.0 / 14425.3 / 14493.5 QPS（中位 **14493.5**，p99 1.70–1.75ms），
  原始日志归档 `docs/perf/workspace_refactor_run{1..3}.log`。

## 开源产品化补充（Linux 发布 / 安全 / 协作 / 英文入口）

- 发布与分发：新增 `.github/workflows/release.yml`（tag `v*` 触发测试/策略检查/
  Linux 二进制打包/SHA256SUMS/CycloneDX SBOM/GitHub Release/GHCR Linux amd64 镜像），
  新增 `docs/release.md`、`NOTICE`、`THIRD_PARTY_LICENSES.md`，`Cargo.toml` 补充
  repository/license/readme/keywords/categories 元数据，Dockerfile 增加 OCI labels 与
  `STOPSIGNAL SIGTERM`；当前发布物**仅提供 Linux 版本**（macOS/Windows 暂无）。
- 安全基线：新增 `SECURITY.md`、`docs/security.md`（漏洞私密报告、默认仅回环/
  空密码仅开发、TLS、WAL 不静态加密、资源限制、威胁模型与已知限制）；
  新增 `tests/repo_policy_check.sh` 并接入 CI，检查零 Rust `unsafe`、依赖白名单、
  上游 provenance hash 一致性、无跟踪 Python bytecode 与兼容性矩阵文档未漂移。
- 协作入口：新增 `CONTRIBUTING.md`、`CODE_OF_CONDUCT.md`、Issue 模板与 PR 模板，
  明确本地门禁、依赖/unsafe 约束、历史通过门禁与文档同步要求；README 修正笔误与
  依赖描述。
- 文档逐条校准：日志级别补 `debug` 并区分 stderr JSON 事件/stdout 启动输出；修正
  空密码语义、`query_error`/`slow_query` 含原始 SQL 的安全说明、运行中物理拷贝风险、
  `Cargo.lock` 包数（39）、SQL 矩阵（ALTER/CTAS/LIKE/前缀索引/SHOW/SET/PREPARE/
  窗口 DISTINCT/ENUM/SET/BIT/YEAR/JSON 函数/UUID_SHORT 未支持等），并让策略检查校验
  文档统计与依赖包数一致性。
- 英文入口与兼容矩阵：新增 `README.en.md`（Quickstart/安装/TLS/Docker/限制/边界）
  与自动生成的根目录 `COMPATIBILITY.md`（`scripts/generate_compat.py` 从 manifest/
  history/库存/源码测试计数生成，CI `--check` 防漂移），并补充 `scripts/generate_sbom.py`。
- AI 原生迭代模型：新增 `AGENTS.md`、`docs/iteration-model.md` 与 `scripts/iterate.py`
  （`triage` 分诊、`cases` 隔离定向评测、`verify`/`gate` 自动验证），把“分诊→定向修复→
  引擎/wire 回归→快速策略检查→全量 CI 终审”固化为默认开发闭环，并用生成的兼容矩阵与
  历史通过门禁防止回归漂移。

## Unreleased

### 专用存储引擎 `wal-fast` 与 10k QPS 性能门禁
- 新增独立专用存储引擎 `--storage wal-fast`（通用 `memory`/`wal` 保持不变）：同 WAL
  格式与 `Storage` 接口，稀疏预分配 WAL 避免追加触发 ext4 元数据日志，组提交按目标
  批大小与窗口聚合；二级索引按 `(key, PK)` 排序支持 O(k) 反向 Top-K；非索引整数列
  `SET c = c + n` 走增量 WAL 记录；紧凑 MVCC 版本链、KeyKey 内联键、`Arc<str>` 列
  元数据、线程本地 schema/自增缓存；专用引擎提交 applier 线程 + 服务端单行
  INSERT/UPDATE 的 deferred OK/ERR ack（提交完成后由提交线程直接写回响应，连接线程
  不阻塞等待）。
- 服务端与引擎快速路径：单行字面量 INSERT、简单单表 SELECT（索引等值 + PK 排序
  Top-K / 唯一键单行查询）、简单增量 UPDATE、常量 SQL 解析缓存、`PacketIo` 读写缓冲
  与直接打包写出、单条语句免分拆快速路径；`Cargo.toml` release 采用 opt-level=3 +
  fat LTO + panic=abort。
- `tests/load.sh` 改用 `wal-fast`，门禁提升为 QPS ≥ 10000、p99 ≤ 60ms、0 错误、
  无丢失更新；本机 2 vCPU 实测 ~10.3–10.6k QPS、p99 ~7–9ms。
- 修复 `wal-fast` 重放后 `has_views` 标志取反导致真实客户端 `autocommit=True`
  查询重放视图报 1146 的缺陷；`checkpoint` 后保持 `wal.log` 为 0 字节（下次追加
  再惰性预分配），对齐优雅关闭门禁。
- 强化 `wal-fast` 回归：新增 `fast_wal.rs`/`fast_state.rs` 模块单测（WAL 记录往返、
  视图/触发器/存储程序/用户/全局隔离重放、checkpoint、Top-K/MVCC/GC、批量唯一键
  校验），`concurrency_it` 增加 `wal-fast` 并发自增/UPDATE 无丢失/多写者组提交
  重放一致性，`wire_it` 增加视图/触发器/程序/唯一约束/外键级联/显式事务回归；
  恢复类脚本支持 `STORAGE=wal|wal-fast`，CI 增加 `wal-fast` 崩溃恢复/隔离/约束/
  权限/关闭门禁；修复快速 INSERT/SELECT 线程本地计划缓存未纳入当前数据库的问题
  （`USE a/b` 或 `COM_INIT_DB` 切换同名表后可能跨库错读/错写），并补充 `wire_it`
  与真实 mysql-connector 跨库缓存隔离回归（`tests/fast_wal_cross_db_test.sh`）。
  `cargo test` 209 项。
- 新增每周定时 GitHub Actions 性能工作流 `.github/workflows/perf-weekly.yml`
  （cron 每周一，非每次提交触发）。
- 第二轮 20% 增量优化（基线 `0b73ada`，基线中位 11131.7 QPS）：保留 WAL 物理零预分配 +
  `pwrite` + 编码缓冲复用、结果头模板与字面量 SELECT 文本快路径、有序 FIFO 异步 ACK
  线程与自建 `AckQueue`、自适应组提交窗口、零拷贝行 visitor、增量 apply+ACK 流水、
  CRC 表与校验/apply 快路径等改动。经用户授权放宽同批 ACK 并行写（保留单连接 FIFO、
  跨批屏障、WAL 先 `fdatasync` 再 apply/ACK）并启用 CPU 亲和/实时调度（Linux ≥2 CPU
  默认 applier CPU0、ACK worker CPU1；`tests/load.sh` 在 `chrt -r 1` 可用时对
  server/loadgen 使用 `SCHED_RR`，无权限自动回退）；最终连续 3 次官方门禁
  **13645.8 / 13791.4 / 12783.1 QPS**，中位 **13645.8（+22.6% vs 基线）**，
  p99 2068 / 1890 / 2233us、0 错误、`verify updates=800 counter=800 ok`，通过 20% 门禁；
  `cargo test` 209、clippy、policy 及 wal/wal-fast 恢复、kill9、隔离锁、外键、多库、关闭、
  跨库门禁全过。补齐并行 ACK 批次屏障/单连接 FIFO 与零拷贝 visitor 引擎单测、并发 wire
  回归、真实 mysql-connector 并行 ACK/亲和/回退回归脚本，并将基线与最终 3 次原始门禁
  输出归档到 `docs/perf/`（`baseline_rt_ref_run*.log` 记录同调度基线参考）；`tests/load.sh`
  经 `scripts/sched_exec.sh` 在权限允许时使用 `chrt -r 1`，无权限自动回退。修复延迟 ACK
  导致同一连接流水线请求响应可能乱序的问题：新增每连接 `AckGate`，在连接线程处理下一
  命令前等待该连接未完成 ACK，保证单连接 FIFO；新增 `AckGate` 单测与同一连接 60 次
  INSERT+SELECT 流水线 wire 回归。

### 内置 JSON 日志滚动（时间 + 大小）
- 新增 `--log-file PATH`（config 键 `log_file`）及选项 `--log-max-size`（支持
  `B/K/KB/M/MB/G/GB` 后缀，默认 10MB，0 关闭）、`--log-rotate-secs`（默认 86400s，
  0 关闭）、`--log-keep-files`（默认 7）；在写每条 JSON 事件前同时检查大小与时间，
  同目录重命名历史文件 `<stem>-UTC时间-NNN.<ext>` 并清理最旧历史，写后 flush、写入
  失败回退 stderr；`start`/`serve` 启动前初始化校验日志路径，父目录自动创建。
- 新增 `src/logging.rs`、`tests/log_rotation_test.sh 3393`（按大小与按时间 12/12
  检查）并接入 CI；`src/main.rs` 配置解析单测补充新键/大小后缀/非法值；文档
  `docs/operations.md`、`docs/error-analysis.md`、`docs/security.md`、`docs/testing.md`、
  `README.md`、`README.en.md` 与 `COMPATIBILITY.md` 同步。

### 编译期错误收集与分析（Cargo feature `error-analysis`）
- 新增编译期配置：`[features] default = []`、`error-analysis = []`；默认构建所有
  采集入口编译为 no-op，不分配全局状态。启用（`--features error-analysis`）后
  线程安全收集 SQL/预处理/认证/切库错误（错误码、SQLSTATE、分类、严重级别、提示、
  最近 200 条截断样本），输出 `SHOW STATUS` 的 `Error_*` 行、`query_error` 增强
  日志与关闭摘要 `error_analysis_summary`，并提供 `yasql::error_analysis` 库 API
  （`ENABLED/analyze/record/status_rows/summary_fields/snapshot_json/reset`）。
  文档见 `docs/error-analysis.md`；CI 增加 feature 开启构建的 test + clippy 检查；
  引擎与 wire 测试在 feature 开启/关闭两种模式下均验证行为。

### 预处理语句 LIMIT/OFFSET 参数支持
- `SELECT ... LIMIT ?`、`LIMIT ?, ?`、`LIMIT ? OFFSET ?` 等预处理参数（含 `:name`
  占位）现已支持：解析器记录 `limit_param`/`offset_param`，在 AST 绑定阶段按
  无符号整数校验并求值；未绑定占位符执行返回 `1210`，非法/负值返回 `1210`。
  同步补充引擎单测、wire 二进制协议回归与文档说明。

### go-mysql-server `enginetest/queries` 移植（Phase 1→2→3）
- 固定上游 `dolthub/go-mysql-server` commit `d483d117d2d7e7624c86f3d21afd2b1657d21221`
  （Apache-2.0），vendor 原始 93 个 `enginetest/queries/*.go` 与 48 个
  `enginetest/setup/data/*` fixture；生成 `profiles.json` 声明级 fixture 映射与
  `inventory.json` 库存统计（177 个可转换声明，6201 条候选：script 2006、query 3676、
  write 265、query_error 209、generic_error 46）。
- 新增真实 MySQL 协议 runner（`tests/go_mysql_server/extract.py`/`fixtures.py`/
  `runner.py`）与仓库门禁 `tests/go_mysql_server_test.sh 3391`：逐用例重置数据库并
  加载上游 fixture，严格比较列序/列名、行值类型与内容、NULL/BLOB/日期时间、影响
  行数/InsertID/错误码，显式维护 Go error kind→MySQL errno 映射；仅对无顶层 ORDER BY
  结果做 multiset 比较及 bool↔0/1、Go time/Timespan/OkResult 等明确归一化。
- 产品修复（由移植套件暴露并固化引擎/wire 测试 `go_mysql_server_compat_fixes`、
  `go_mysql_server_compat_fixes_over_the_wire`）：RFC3339/时区日期时间与紧凑数字日期
  字面量、BOOLEAN/BOOL 别名、外键引用非唯一父索引、CREATE INDEX/表约束索引前缀语法、
  DUAL 虚拟表、IF/DATE/TIME/STR_TO_DATE/UNIX_TIMESTAMP/FROM_UNIXTIME/UTC_TIMESTAMP/
  GREATEST/LEAST/LOCATE/INSTR/INSERT/TRUNCATE/HEX/OCT/SIGN/MAKE_SET/EXPORT_SET/
  FROM_BASE64/TO_BASE64/ANY_VALUE 等函数及数值/窗口列类型推断。
- 结构化 manifest `tests/go_mysql_server/manifest.tsv` 记录 2756 条 skip/xfail，每条
  含 category 与具体原因（主要边界类别：out-of-scope-feature 610、unsupported-syntax
  115、result-mismatch 620、unexpected-error 161、expected-error-not-raised 128、
  setup-error 191、unsupported-warning-assertions 300、upstream plan/go-expr/write-info
  专用断言等）；enabled 用例 3445 条门禁全部通过（0 失败、0 unexpected error）。
- 多轮审计修复累计扩展：修复跨库多段限定列（`mydb.othertable.s2`/`foo.othertable.s2`）
  与同名跨库表 JOIN 解析、派生表内重复表别名延迟到外层歧义检查、CAST AS BINARY/
  DATETIME、DATE/DATETIME CAST UNSIGNED、GREATEST/LEAST 混合数值与文本比较、TIME
  DATE_ADD/SUB、EXTRACT(WEEK FROM 0)、JSON_TYPE 标量字符串、多行 SET 点号系统变量、
  自增/BIT/BLOB 列说明符错误优先级，以及前序轮次的系统变量多赋值、窗口函数校验、
  ENUM/SET/YEAR 转换、BINARY 固定长度填充、ANY_VALUE 非聚合语义等范围内缺陷。
- 历史通过用例回归门禁：`tests/go_mysql_server/history_pass.tsv` 由全部已提交
  manifest 快照与当前 baseline 的并集生成（3445 条，覆盖 6627ee6 的 2096 条与
  67eedf9 的 3388 条）；`runner.py --mode gate` 强制历史 ID 不得进入 manifest、
  不得被静态 skip 且必须执行通过，否则报 `history-regression` 非 0 退出。
- 最终门禁结果：6201 条候选中启用 **3445 条全部通过（0 失败/0 unexpected error）**，
  manifest **2756 条**逐条分类 skip/xfail；`cargo test` 179 项全绿，上游来源
  commit `d483d117d2d7e7624c86f3d21afd2b1657d21221` 记录于 README/docs/testing/
  docs/architecture/CHANGELOG 并保持一致；既有全部门禁与 Docker 卷持久化验证在 CI
  `test`+`docker` 两个 job 全绿。
- 同步中文文档（README/docs/testing.md/docs/architecture.md/本 CHANGELOG 与
  `tests/go_mysql_server/README.md`）；测试总数 172→179（lib 128、main 6、
  concurrency 5、fuzz 17、wire 23）；CI `test` job 接入 go-mysql-server gate，
  保持既有全部门禁与 Docker 卷持久化验证。

### 架构整理：拆分 SQL 执行器上帝文件
- 将原 14.6k 行单体 `src/sql/engine.rs` 拆分为 `src/sql/engine/` 子模块：
  `mod.rs`（Session/Outcome/入口）、`executor.rs`（语句分派/语句解析/事务辅助）、
  `plan.rs`（代价优化器/EXPLAIN）、`query.rs`（集合运算/CTE/窗口/投影校验）、
  `select.rs`（SELECT 执行与分组校验）、`join.rs`（JOIN 加载/内表索引路径）、
  `expr.rs`（表达式/类型/函数/日期）、`aggregates.rs`、`ddl.rs`、`dml.rs`、
  `routines.rs`（触发器/存储程序/用户函数）、`auth.rs`（权限与用户/GRANT）、
  `info.rs`（information_schema/SHOW 元数据）、`tests.rs`（引擎单测）。
- 行为与公开 API 完全不变；`cargo test` 172 项与 clippy `-D warnings` 全绿。

### 审计复核修正：SQL 语义、优化器/EXPLAIN、多写者提交与文档
- `SHOW TABLES [FULL] [FROM|IN db]`：解析保留库名，执行按目标库返回表/视图
  （列名 `Tables_in_<db>`，`FULL` 带类型），校验未知库 1049/库权限 1044，授权与
  元数据均按目标库；新增引擎/wire/多库真实客户端用例。
- 集合运算公共类型与括号分支边界：跨分支按数值/小数（DECIMAL）/字符串/二进制/
  日期公共类型归并后再强制转换与去重（修复 `SELECT 1 UNION SELECT 1.0`、
  `1 UNION '1'` 各返回 2 行的问题）；新增 `left_branch` 表示括号嵌套左分支，
  `(SELECT ... ORDER BY ... LIMIT ...) UNION (...)` 保留各分支自身 `ORDER BY`/
  `LIMIT`/`OFFSET`，最外层子句作用于合并结果；新增引擎/wire 用例。
- 索引/优化器/EXPLAIN 补全：
  * 覆盖索引：仅当投影/过滤/分组/排序列全部在声明索引列内时直接从
    `Storage::index_entries_at` 解码索引条目行、免回表，真实报告 `Using index`；
  * 索引序扫描：`ORDER BY` 列匹配索引前缀且方向一致时按 B+ 树键序（可逆序）
    读取并跳过后置排序，`type=index` + `Using index for order by`；
  * 真实索引条件下推：拆分 AND 残余谓词，仅引用索引列的残余谓词在回表前于索引
    条目上求值（`Using index condition`），被索引查找消费的谓词不再虚报 ICP，
    其余回表/连接后条件报告 `Using where`；
  * 基础代价/选择率：`Storage::table_row_count` + 等值每列 1/10、范围 1/4、
    完整唯一键 1 行、索引开销常数计算代价选择 `const/ref/range/index/ALL`；
  * JOIN 路径：拆分单表 WHERE 谓词下推到基表/右表访问路径，`INNER`/`LEFT` 右表
    等值连接键有索引时用 `ref`/`eq_ref` 内表索引嵌套循环，`EXPLAIN` 对 JOIN
    逐表输出实际访问类型/可能键/命中键/行估计/Extra；修复旧 EXPLAIN 用其他表
    限定列误匹配基表索引且忽略连接表的问题。
  * 相关旧断言按真实语义迁移（非覆盖 `SELECT *` 不再错误显示 `Using index`、
    无残余谓词不再虚报 `Using index condition`），`tests/indexes_interop.py`
    扩充至 73 checks，引擎单测覆盖覆盖/ICP/索引序/JOIN EXPLAIN。
- 并发写模型升级：删除专用单一 `yasql-wal-applier` 线程，改为多写者 leader 选举
  组提交（`CommitQueue` + Condvar）：连接线程并行执行 SQL、加表/行锁、以全局
  row-id 原子分配器与按表自增预占生成记录；任一写线程成为 leader 后在约 250µs
  窗口聚合同批 job，批内校验（含 UpdateChecked 同批冲突）、一次追加+fsync、按
  日志顺序应用并批量 ack；`Txn`/`Checkpoint` 在队列顺序位置串行计划提交；仅 WAL
  append+fsync 与有序 MVCC 应用为全局提交点。保留 ack 前 fsync、单条 Txn 原子
  记录、kill -9 持久性、幂等重放与唯一键/自增/无丢失更新不变量；新增 `wal_batches`
  状态指标与 4 线程多表并发提交测试。
- 外连接 WHERE 下推修正：仅当查询全部为 INNER JOIN 时把单表 WHERE 谓词下推到基表/右表访问路径；LEFT/RIGHT JOIN 保留空值扩展行，最终 WHERE 在连接结果上执行（修复 `LEFT JOIN ... WHERE right.id IS NULL` / `RIGHT JOIN ... WHERE left.id IS NULL` 反连接多出行）；新增引擎回归与 `tests/joins_interop.py` 真实客户端检查；`tests/indexes_interop.py` 增加 ICP/索引序 `rows_scanned` 断言。
- 文档矛盾清理：同步 `docs/concurrency.md` 基准索引现状、`docs/architecture.md` 读路径（覆盖/ICP/索引序/JOIN 索引）与 `docs/operations.md` 后续路线，删除已实现项仍列为未来的描述。
- 文档同步：README/docs（含 `docs/testing.md` 的 172 项测试与迁移说明、官方 mtr
  33 例 30 通过/3 skip、`SHOW TABLES FROM`、集合类型/括号分支、覆盖/ICP/索引序/
  JOIN 路径、多写者提交模型、当前压测基线 ~2100–2250 QPS/p99 ~28–34ms）与
  CHANGELOG 全面对齐，删除已解决的"不支持/限制"描述；测试总数由 168 增至 172
  （lib 124、wire 20、concurrency_it 5）。

### 全量门禁、官方 mysql-test 扩展、文档与 CI 收尾
- 官方 mysql-test 子集扩展：新增并解除 `t/de_limit.test`（顺带实现
  `DELETE ... [WHERE ...] [ORDER BY ...] [LIMIT n]`，解析/绑定/执行/触发器替换
  全链路支持）与 `t/ix_drop_error.test`（DROP INDEX 缺失 1091 错误文案对齐官方
  `Can't DROP '...'; check that column/key exists`）；`tests/mtr_official.py` 支持
  同一行多条语句拆分与官方 `ERROR <sqlstate>: <message>` 错误输出渲染，保留官方
  `.result` 逐行 diff。子集共 33 例：30 通过 / 0 失败 / 3 skip（9.1%），自撰 mtr
  套件 34/34，skip 理由在 `tests/official_mtr/SKIP.txt` 逐条列明。
- 文档同步：README、`docs/sql.md`、`docs/protocol.md`、`docs/architecture.md`、
  `docs/concurrency.md`、`docs/operations.md`、`docs/testing.md` 与 CHANGELOG
  统一描述当前测试（审计修正后 172 项）、33 例官方子集、四种隔离级别/行表锁/死锁、权限、外键、
  索引/优化器、显式数据库目录等能力；`docs/testing.md` 新增原 143 项测试与断言
  迁移说明，明确无删除/改名且未弱化持久性/并发/协议断言。
- 全量门禁最终验证通过：`cargo test`（审计修正后 172 项）、`cargo clippy --all-targets -- -D warnings`、
  `recovery_drill.sh` 3 轮 12/12、`kill9_load.sh` 7/7、`interop.sh` 23/23、
  `tls_test.sh` 5/5、`shutdown_test.sh` 13/13、`dump_roundtrip.sh` 5/5、
  `load.sh` PASS（verify updates=800 counter=800 ok）、driver/sqlalchemy 全绿，
  以及各特性 WAL kill -9 重启门禁（schema_objects/joins/foreign_keys/indexes/
  multidb/isolation_locks）全绿；直接依赖仅白名单 `rustls`/`rustls-pemfile`，
  Rust 代码零 `unsafe`；GitHub Actions test+docker 全绿。

### 隔离级别、行/表锁、死锁检测与并发写模型
- 隔离级别：`Session.isolation` + `State.global_isolation`，支持
  `SET [SESSION|GLOBAL] TRANSACTION ISOLATION LEVEL READ UNCOMMITTED/READ COMMITTED/
  REPEATABLE READ/SERIALIZABLE`、`SET [SESSION|GLOBAL] tx_isolation/transaction_isolation`、
  `SELECT @@transaction_isolation/@@tx_isolation`；事务中修改会话隔离级别返回 1568，
  非法值 1231；`SetGlobalIsolation` WAL 记录与快照持久化，新连接继承全局设置。
- 可观察语义：RU 通过 `State.uncommitted` 每连接未提交差分 overlay 实现脏读（提交/
  回滚/断连清除，`Txn::load`/rebase 内部读取规避 overlay 污染）；RC/RU 每语句调用
  `Txn::rebase_read_committed` 刷新读视图并保留本地写；RR 固定快照；SERIALIZABLE
  普通 SELECT 获取表 S 锁阻塞并发写。
- 锁管理器 `storage/locks.rs`：表意向锁 IS/IX、表共享/排他 S/X、行 S/X；条件变量
  等待 `innodb_lock_wait_timeout`（默认 50s，支持 `SET SESSION/GLOBAL` 与
  `SELECT @@innodb_lock_wait_timeout`）超时 1205、等待图 DFS 死锁检测返回
  1213/40001 并回滚牺牲者整笔事务；`SELECT ... FOR UPDATE`/`FOR SHARE`/`LOCK IN
  SHARE MODE` 真实加锁，DML 加表 IX + 命中行 X、`INSERT` 加表 IX 阻止 SERIALIZABLE
  读幻读；锁定读与 DML 为当前读（持锁后刷新读视图并重读最新行），锁持有到
  COMMIT/ROLLBACK/断连/`COM_RESET_CONNECTION`。
- 并发写模型：显式事务行锁串行化冲突行并允许不同行/表并行；自动提交 DML 的行锁
  采用 `probe_row`（仅等待显式事务持有的锁后立即释放），保留 `update_checked`
  乐观重试与当时的单 applier 组提交 fsync 聚合（load gate 当时 ~2250 QPS / p99 ~28ms；
  后续审计修正中已改为多写者 leader 选举组提交）。
  事务提交仍为单条 `Txn` WAL 记录原子落盘、崩溃恢复不变量不变。
- 原 `mvcc_snapshot_isolation_and_conflict` 中显式事务 stale UPDATE 的断言按行锁
  当前读语义更新（UPDATE 持锁读取最新已提交行并成功提交；唯一键提交时 1062
  冲突、快照读与恢复不变量保持）；原 143 项历史测试用例全部保留（无删除/改名），
  其余因已实现特性而变化的断言迁移清单见 `docs/testing.md` 的 t8 说明。
- 新增引擎并发/锁/隔离单测、WAL 全局隔离恢复单测、wire 多连接测试与
  `tests/isolation_locks_interop.py` + `tests/isolation_locks_test.sh`（34+2 项
  真实 mysql-connector 多线程 + WAL kill -9 重启），接入 CI；测试总数 168。

### 多库目录与用户权限体系
- 数据库目录：`CREATE DATABASE [IF NOT EXISTS]` / `DROP DATABASE [IF EXISTS]`
  显式持久化目录（`1007`/`1008`）；`USE`/`COM_INIT_DB`/初始数据库校验存在与权限
  （`1049`/`1044`）；DROP 非空库清理该库前缀的表/索引/触发器/视图/存储程序；
  `SHOW DATABASES` 按权限过滤并含 `information_schema`；`information_schema.schemata/
  tables/columns/views` 覆盖所有可见数据库；修复 `CREATE/DROP/INSERT/UPDATE/DELETE/
  DESCRIBE/SHOW ...` 对 `db.table` 限定名的解析（此前 `ident()` 会吞掉库前缀）。
- 用户与权限：`CREATE USER [IF NOT EXISTS] ... IDENTIFIED BY`、`DROP USER [IF EXISTS]`
  （`1396`）；`GRANT/REVOKE` 支持 `*.*`/`db.*`/`db.table` 作用域、`ALL` 与
  SELECT/INSERT/UPDATE/DELETE/CREATE/DROP/ALTER/INDEX/REFERENCES/CREATE VIEW/
  SHOW VIEW/TRIGGER/CREATE ROUTINE/ALTER ROUTINE/EXECUTE、`WITH GRANT OPTION`；
  `SHOW GRANTS [FOR ...]`；认证接入握手阶段（身份/口令校验失败 `1045`），执行入口
  按语句做授权校验（表级 `1142`、库级 `1044`、用户/GRANT 管理 `1227`、授权缺失
  `1141`、`GRANT` 缺用户 `1410`）；root 为内建超级用户，默认库 `yasql`。
- 持久化：新增 WAL 记录 `CreateDatabase`/`DropDatabase`/`CreateUser`/`DropUser`/
  `ReplaceUser`，快照写入数据库集合与用户/授权目录；快照加载从空目录重放确保
  DROP 后的默认库/用户不会复活；`kill -9` 重启后用户、授权、数据库及其中对象一致。
- 新增引擎/WAL/wire 单测、`tests/multidb_permissions_interop.py` +
  `tests/multidb_permissions_test.sh`（真实 mysql-connector + SQLAlchemy + WAL
  kill -9 重启，47+20 项），接入 CI；测试总数 168。

### 索引、优化器/EXPLAIN 与 ONLY_FULL_GROUP_BY
- 索引 DDL：`CREATE [UNIQUE] INDEX name ON table (cols...)` / `DROP INDEX name ON table`；
  支持普通、唯一、复合索引（列名解析 1072、重名 1061、唯一索引建索引查重 1062、
  DROP 缺失 1091、被外键引用的唯一索引禁止删除 1553）；`SHOW INDEX` 与
  `information_schema.statistics/columns` 输出显式索引（BTREE）与约束索引（HASH）；
  `TableSchema.indexes` 随 WAL `CreateTable`/`AlterTable` 与快照 `YSNAP005` 持久化。
- 存储与优化器：TableIndex 增加通用二级有序索引（复合约束 + 显式索引，
  `Vec<KeyPart> -> RowId -> MVCC present 历史`），插入/更新/删除/GC 全路径维护；
  代价选择 `const`（唯一/主键完整等值）→ `ref`（最长等值前缀）→ `range`（范围或
  等值前缀+范围，支持 BETWEEN/AND 合并）→ `ALL`，读取后应用残余谓词（索引条件
  下推）；`EXPLAIN` 输出 ref/range/const/ALL、命中 key、估算 rows 与 Extra
  `Using index condition`/`Using where`；修复旧 `lookup_range`/复合主键单列误用
  索引问题。
- `rows_scanned` 口径统一：唯一等值 1、索引等值/范围按匹配行数、全表过滤按检查
  行数（get_row 不再重复计数）。
- `ONLY_FULL_GROUP_BY`：Session `sql_mode` 默认 `ONLY_FULL_GROUP_BY`；
  `SELECT @@sql_mode`/`SET [SESSION|@@session] sql_mode`/`SET sql_mode=DEFAULT`
  支持；分组查询 SELECT/HAVING/ORDER BY 非分组列返回 `ERROR 1055`，主键函数依赖
  与分组列表达式放行；清空 sql_mode 可关闭恢复组内第一行。
- 新增引擎/WAL/wire 单测与真实 mysql-connector `tests/indexes_interop.py` +
  `tests/indexes_test.sh`（56 项），接入 CI；`examples/loadgen.rs` 为热点读列
  `w` 创建二级索引，混合压测 ~2200 QPS / p99 ~29ms（load gate 通过）；官方
  mysql-test 子集解除两个 CREATE INDEX 用例 skip（28 通过 / 3 skip = 9.7%）；
  测试总数 168。

### 外键约束与级联
- DDL：`CREATE TABLE` 表级/列级 `[CONSTRAINT] FOREIGN KEY ... REFERENCES ...`
  （复合键、省略引用列默认父表主键、未命名自动 `<table>_ibfk_N`）、
  `ALTER TABLE ADD CONSTRAINT ... FOREIGN KEY` / `DROP FOREIGN KEY|CONSTRAINT`；
  schema 校验（父表 1824、引用索引 1822、列数 1215、未知列 1072、重名 1826、
  SET NULL 非空列 1830、DROP 缺失 1091）；被引用父表禁止单独 DROP（3730）与
  TRUNCATE（1701）。
- DML：`ON DELETE`/`ON UPDATE` 支持 `CASCADE`/`RESTRICT`/`NO ACTION`/`SET NULL`，
  子表孤儿写入 1452、父行受限删除/更新 1451；支持复合外键、非主键唯一列、自引用与
  多级递归级联（深度保护 32），触发器 AFTER/BEFORE 与 FK 顺序衔接；外键涉及表的
  自动提交 DML 走隐式事务、显式事务失败语句回滚暂存变更。
- 元数据与持久化：`SHOW CREATE TABLE` 输出外键；`information_schema`
  `referential_constraints`/`table_constraints`/`key_column_usage`/`columns`
  （`COLUMN_KEY=MUL`）填充；`TableSchema.foreign_keys` 随 WAL `CreateTable`/
  新增 `AlterTable` 记录与快照 `YSNAP004` 持久化/恢复。
- 修复复合主键表按单列等值/范围查询错误走单列唯一索引导致漏行（`indexed_equality`/
  `indexed_range` 只匹配单列唯一键）。
- 新增 2 个引擎单测、1 个 WAL 重放/快照恢复单测、1 个 wire 测试、
  `tests/foreign_keys_interop.py` + `tests/foreign_keys_test.sh`（32+12 项真实
  mysql-connector + WAL kill -9 重启），接入 CI；测试总数 168。

### JOIN 与相关子查询
- JOIN：支持 `RIGHT [OUTER] JOIN`、`NATURAL [LEFT|RIGHT] [OUTER] JOIN`、
  `JOIN ... USING (col, ...)`；USING/NATURAL 合并公共列（`SELECT *` 公共列只输出一次、
  裸列名唯一、限定 `t.col` 仍指向原表列、外连接合并列取 COALESCE 语义，多级
  USING 保持所有限定引用可用）；歧义 `1052`、USING 未知列 `1054`、NATURAL 带
  ON/USING `1064`、FULL/STRAIGHT_JOIN/LATERAL 仍 `1235`。新增 `Column.merged_away`
  运行时隐藏列实现列合并。
- 相关子查询：移除 `ERROR 1235`；通过线程局部外层作用域栈支持标量/`EXISTS`/`NOT EXISTS`/
  `IN`/`NOT IN` 引用外层列（限定/非限定/别名，多层嵌套，内层同名优先），可用于
  SELECT/WHERE/GROUP/HAVING/聚合/JOIN ON 及 UPDATE/DELETE 的 WHERE/SET；空集/无匹配
  NULL、IN/NOT IN 三值逻辑、标量多行 `1242`、多列 `1241`、未知列 `1054`、外层歧义
  `1052`；DML 列补上表限定符以支持相关引用；动态结果列类型按值修正。
- 新增引擎单测 `right_natural_and_using_joins`、`correlated_subqueries`、wire 协议测试
  与 `tests/joins_interop.py` + `tests/joins_subquery_test.sh`（36 项真实 mysql-connector
  检查），接入 CI；测试总数 168。

### 视图、触发器、存储过程/函数与用户变量
- 视图：`CREATE [OR REPLACE] VIEW [(cols)] AS SELECT ...`、`DROP VIEW [IF EXISTS]`、
  `SHOW CREATE VIEW`；查询时展开（支持嵌套视图、列别名、JOIN/聚合/CTE/集合运算），
  依赖对象错误透传；`SHOW TABLES` / `SHOW FULL TABLES`（`VIEW` 类型）与
  `information_schema.tables/views` 可见；定义随 WAL/快照持久化。
- 触发器：`CREATE/DROP TRIGGER`，`BEFORE/AFTER` × `INSERT/UPDATE/DELETE FOR EACH ROW`，
  单个语句或 `BEGIN...END` 复合体；`OLD/NEW` 引用、`SET NEW.col`、多触发器按创建
  顺序执行、嵌套深度保护 `1442`；创建校验（`1054`/`1359`/`1362`/`1363`）、
  `DROP TABLE` 清理所属触发器、`information_schema.triggers` 元数据与 WAL/快照持久化。
- 存储程序：`CREATE/DROP PROCEDURE/FUNCTION`、`CALL`、`IN/OUT/INOUT` 参数、
  `BEGIN...END`/`DECLARE`（含默认值）/`SET`/`IF`/`WHILE`/`LEAVE`/`ITERATE`/`RETURN`、
  `SELECT ... INTO` 与外层局部变量写回；用户函数支持递归调用并按 `RETURNS` 类型
  转换返回值；错误码 `1304`/`1305`/`1318`/`1320`/`1414`；元数据与 WAL/快照持久化。
- 用户变量：`SET @v = expr` / `SET @v := expr` / `SELECT @v`（会话级，未赋值为 NULL）；
  `SELECT ... INTO @v`。
- 触发器 DML 原子性：自动提交下带触发器表的 DML 走隐式事务（失败回滚整条语句），
  显式事务中失败语句回滚自身暂存变更；事务副本加载时继承存储层自增计数，修复删除
  最大自增 id 后复用旧 id 的问题（含重启恢复）。
- 新增 5 个引擎/WAL 单测、1 个 wire 测试、`tests/objects_interop.py` 与
  `tests/schema_objects_test.sh`（真实 mysql-connector + WAL `kill -9` 重启演练），
  接入 CI；官方 mysql-test 子集 `t/long_tmpdir` 解除 skip（26 通过 / 5 skip = 16%）。

### SQL 集合运算、CTE 与窗口函数
- 集合运算：`UNION [ALL]`、`INTERSECT [ALL]`、`EXCEPT [ALL]`（含括号/嵌套、
  `INTERSECT` 优先级、列数校验 `ERROR 1222`、结果级 `ORDER BY`/`LIMIT`/`OFFSET`）；
  `SELECT t.col` 输出列名按 MySQL 规则使用不带限定符的列名。
- CTE：`WITH` 多 CTE、列别名、递归 `WITH RECURSIVE`（`UNION ALL` 递归深度保护
  `ERROR 3636`、`UNION` 去重终止、列数校验 `ERROR 1353`）；CTE 可用于
  FROM/JOIN/标量与 IN 子查询（resolve 阶段物化 CTE 供子查询展开）。
- 窗口函数：`OVER (PARTITION BY ... ORDER BY ... ROWS/RANGE frame)`，覆盖
  `ROW_NUMBER`/`RANK`/`DENSE_RANK`/`LEAD`/`LAG`/`FIRST_VALUE`/`LAST_VALUE`/
  `NTH_VALUE` 与窗口聚合 `SUM/AVG/COUNT/MIN/MAX`（当前 `MIN/MAX(DISTINCT ...)` 支持，
  `COUNT/SUM/AVG(DISTINCT ...)` 按 MySQL 8 返回 `1235`），支持与
  `GROUP BY` 组合及 HAVING 后窗口计算；WHERE/HAVING/GROUP BY 中使用返回
  `ERROR 3593`。新增引擎、wire 协议与自撰 mtr 真实客户端回归（152 项测试、
  mtr 自撰 34 例）。

### BLOB 真类型、指标与工程化修正
- `Value::Bytes` + `DataType::Blob`：`BLOB/TINYBLOB/MEDIUMBLOB/LONGBLOB/BINARY/
  VARBINARY` 按真实字节类型存储与编解码（协议列元数据 `MYSQL_TYPE_BLOB` +
  二进制 charset 63；二进制参数/结果行、`0x...`/`X'...'`/`_binary'...'` 字面量、
  WAL/快照持久化、唯一键 KeyPart、LENGTH 均字节保真；非 UTF-8 COM_QUERY 字节
  经私有区映射无损进入词法器）；`SHOW COLUMNS`/`DESCRIBE`/`information_schema`
  报告 `blob`；新增协议/引擎/driver_interop 回归用例。
- `rows_scanned` 修正：`scan_filtered_at` 按实际检查行数累加（此前按过滤后返回
  行数），新增 1000 行全表过滤=1000 的单测。
- 移除 `unsafe` 与 `libc`：信号处理改由 `build.rs` 用系统 `cc` 编译链接的
  `src/signal_helper.c`（仅创建 `/tmp/yasql-shutdown-<pid>` 标志文件），
  `src/signals.rs` 用安全 `std::fs` 轮询；Rust 代码零 `unsafe`。
- 新增 `tests/tls_test.sh`（TLS 握手 + 明文并存）并接入 CI；CI Docker job 改为
  实际验证卷数据跨容器 kill/重启存活（含 BLOB 长度校验）。
- 文档修正：清除 libc/sigaction/`wire_it` 覆盖 TLS 等过期描述；同步 143 项测试、
  BLOB 类型表与 Docker 门禁说明。

### 官方 mysql-test 子集与 SQL 兼容
- vendored MySQL 8.0.46 官方 `mysql-test` 子集到 `tests/official_mtr/`（31 例，
  保留上游 `t/`、`r/`、`suite/...` 路径，文件未修改）+ 自研 runner
  `tests/mtr_official.py` 逐行 diff 官方 `.result`；26 通过 / 0 失败 / 5 skip
  （16%），skip 清单与理由在 `tests/official_mtr/SKIP.txt`；接入
  `tests/mtr_subset.sh` 与 CI。
- 支持多表 `DROP TABLE a, b`、`ANALYZE/CHECK/OPTIMIZE/REPAIR TABLE` 结果行、
  `SELECT ... FOR UPDATE [NOWAIT|SKIP LOCKED]` / `LOCK IN SHARE MODE`（按 MVCC
  快照读解析忽略）、`SLEEP()`；函数名在结果列名中保留原始大小写。
- 词法：`/*!NNNNN ...*/` 仅当版本 ≤ 80000 时展开执行；顶层 `/*M!...*/` 内部可解析时
  执行，否则作为注释忽略，
  执行；纯注释/空语句返回 OK（修复 mysqldump 头部探测语句与 CI 往返导入）。
- `SET AUTOCOMMIT=@var` 接受为 no-op（mysqldump 恢复会话变量）。

### 并发正确性与 CI
- 自动提交 `UPDATE` 改为乐观快照 + 版本校验（`update_checked` / `pin_snapshot`），
  WAL applier 批内检测同批冲突，执行器在 1213 时重试，保证并发自增不丢失更新；
  `tests/concurrency_it.rs` 增加内存 + WAL 并发更新测试。
- `examples/loadgen.rs` 写者每 10 条夹 1 条 `UPDATE ctr SET n = n + 1` 并校验计数器
  等于更新总数；`tests/load.sh` 强制校验该 `verify ... ok` 行。
- 新增 NOW()/CURDATE() 回归用例（引擎测试 + mtr date_functions 真实客户端）。
- 移除直接依赖 `libc`；信号处理改为 C 辅助桩（见上一节），Rust 代码无 `unsafe`。
- CI：修复 Ubuntu runner 上 MariaDB 客户端 SSL 警告导致 mtr 子集失败的输出差异
  （`--skip-ssl` + 过滤警告行）；clippy 改为阻断门禁（`-D warnings`）并通过。

### MVCC
- 行与唯一/范围索引按提交时间戳版本化；事务在快照上读取（可重复读近似）。
- 提交时首次提交者胜冲突检测（`ERROR 1213` / SQLSTATE 40001）、最新状态唯一键
  复检（1062）、整笔事务单条 `WalRecord::Txn` 原子落盘；快照格式升为 `YSNAP003`
  并携带 `commit_ts`。
- 活跃快照注册/释放（含连接断开与 `COM_RESET_CONNECTION`）与按最老快照的版本 GC。

### 并发与性能
- 自增分配与插入融合为 `Storage::insert_auto`：单条 `Insert` 记录、单次往返。
- 单 applier 约 250µs 聚合窗口 + 批内一次 fdatasync 组提交。
- 读路径：存储层过滤下推 `scan_filtered_at`、编译式谓词 `FastPred`、
  `ORDER BY ... LIMIT` top-K、无子查询跳过 AST 拷贝、缓存唯一列组。
- 8 写 16 读 × 1000 实测从 1355 QPS / p99 54ms 提升到 ~2819 QPS / p99 ~28ms；
  `tests/load.sh` 门禁提高到 QPS ≥ 2000、p99 ≤ 60ms。

### 文档
- 文档拆分：`docs/architecture.md`、`docs/sql.md`、`docs/protocol.md`、
  `docs/operations.md`、`docs/concurrency.md`、`docs/testing.md`；README 精简为
  概览与索引。
- 如实声明：`tests/mtr` 为自撰 mtr 形态用例（33/33），非官方 `.test/.result` 原文；
  Docker 验证由 CI 产出（本机不启容器）。

## 1.0.0

单机 MySQL 协议兼容数据库的第一个可交付版本。

### 存储与持久化
- 可插拔 `Storage` 抽象 + `memory` / `wal` 两套引擎（同一套 conformance 测试）。
- WAL：帧格式（magic + 长度 + CRC32）、每次提交 fsync、快照 checkpoint、启动重放、
  撕裂尾部截断、幂等重放。`kill -9` 不丢已提交数据。

### 事务与约束
- `BEGIN` / `COMMIT` / `ROLLBACK`：副本 + 差异提交、未提交隔离、提交时复检唯一键。
- `PRIMARY KEY` / `UNIQUE`（含复合、NULL 不冲突）返回 `ERROR 1062`；`NOT NULL` 1048。
- 主键/唯一键哈希等值与有序范围索引；`EXPLAIN` 显示 `const`/`range`/`ALL`；
  `SHOW INDEX`、`SHOW STATUS(rows_scanned)`。

### SQL
- DISTINCT、CASE、CAST、字符串/数值/日期函数。
- 聚合 `COUNT/SUM/AVG/MIN/MAX` + `GROUP BY` / `HAVING` / `COUNT(DISTINCT x)`。
- `INNER` / `LEFT JOIN`（别名、`ON`、限定列、歧义 1052）。
- `IN (SELECT ...)`、`EXISTS (...)`、标量子查询（相关子查询明确 1235）。

### 类型与协议
- `DECIMAL(p,s)`（i128 定点）、`DATE` / `DATETIME` / `TIME`（二进制打包），
  `BLOB`/`TEXT`，配合 mysql-connector 验证可还原。
- 预处理语句：`COM_STMT_PREPARE` 解析一次，`EXECUTE` 直接绑定 AST（无字面量拼接）。
- SSLRequest → rustls TLS 1.2/1.3（`--tls-cert/--tls-key`）。
- 多库隔离（`USE`、`db.table`、`SHOW DATABASES`）与 `information_schema`
  （tables / columns / schemata / statistics / table_constraints / key_column_usage 等）。

### 运维
- `--config` 配置文件；stderr JSON 日志（`query_error`、`slow_query`）。
- `SHUTDOWN` / `COM_SHUTDOWN` 优雅关闭：checkpoint 后以退出码 0 结束。
- `SIGTERM` / `SIGINT` / `SIGHUP`（C 辅助桩创建标志文件，Rust 安全轮询）：
  与 `SHUTDOWN` 同一关闭路径，退出码 0。
- mysqldump 兼容导出与导入（版本化注释、`ALTER ... DISABLE KEYS` 等）。

### 测试与门禁
- `cargo test` 143 项（1.0.0 时为 128 项；后续增加 MVCC 快照/冲突/GC、并发 UPDATE、BLOB 真类型、rows_scanned 等测试）；17 个确定性 fuzz 目标；协议级 wire 测试。
- `tests/recovery_drill.sh`、`tests/interop.sh`、`tests/mtr_subset.sh`（33 例）、
  `tests/shutdown_test.sh`、`tests/dump_roundtrip.sh`。
- GitHub Actions CI（测试 + 全部脚本 + Docker 构建）与多阶段 Dockerfile。

### 已知限制
见 `docs/sql.md`「不支持项」与 `docs/concurrency.md`：复制/集群、binlog、
外键/视图/触发器/存储过程、CTE/窗口函数、`JOIN ... USING`、相关子查询、
`CREATE INDEX`、压缩协议、与 MySQL 持平的性能、非 Linux 平台。

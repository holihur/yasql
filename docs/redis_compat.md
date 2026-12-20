# Redis 8.0 客户端兼容目标与现状

## 验收基线

- 上游版本：`redis/redis` tag **8.0.0**（commit `e91a340e241cf0abe3c6a0c254214fbe4aa1d95f`），
  运行期元数据基准为从真实 Redis 8.0.0 实例采集的完整快照 `tests/redis/commands_8.0_full.json`（`COMMAND`/`COMMAND DOCS`/`COMMAND LIST`/`ACL CAT`）：`COMMAND COUNT=265` 个顶层命令、`COMMAND LIST=394` 个命令名（含子命令）、21 个 ACL 类别；`tests/redis/commands_8.0.tsv` 是该快照的紧凑投影（供 IR VM 校验 arity/容器）。
- 纳入：Redis 8.0 standalone 核心 server 命令、RESP2/RESP3、Lua 5.1
  `EVAL`/`EVALSHA`/`SCRIPT`/`FUNCTION`、事务 `MULTI/EXEC/WATCH`、Pub/Sub、阻塞命令、
  核心数据类型（String/Bitmap/HLL、Key/Expire、Hash、List、Set、ZSet、Geo、Stream）、
  过期/`maxmemory` 淘汰、`wal`/`wal-fast` 持久化与 `kill -9` 恢复。
  运行期另使用真实 Redis 8.0.0 采集的 `tests/redis/help_8.0.json` 对齐各命令容器
  `HELP` 的官方 RESP 简单字符串输出；`INFO`/`CLIENT INFO`/`CLIENT LIST`/`LOLWUT` 在
  RESP3 使用 verbatim string（`=len\r\ntxt:...`）。
- 不纳入：Redis 8.0 内置模块命令（JSON/Query/TimeSeries/概率结构/Vector Set `V*` 等）、动态
  `MODULE LOAD`、Cluster/Sentinel/主从复制数据同步协议；客户端连接 standalone 时，
  相关命令返回未启用/不支持错误。
- 依赖：经用户批准引入纯 Rust 侧白名单依赖 `mlua`（vendored Lua 5.1）；仓库自有代码
  继续保持零 `unsafe`，协议入口继续经 `yasql-ir`。

## 当前实现

### 1. 通用存储接口（不绑定 WAL/具体引擎）

- Redis 适配器只依赖 `yasql-storage-api` 的 `KvStorage` 通用接口，隐藏表
  `yasql.__yasql_kv_v2` 以复合主键 `(ns, k)` 保存二进制键、值与可空绝对过期毫秒时间。
- `kv_apply` 将条件/批量写合并为一次 `Storage::commit_txn`，提供跨键原子提交；
  `kv_scan` 按存储行游标增量分页；`kv_savepoint`/`kv_restore_savepoint` 提供命名空间
  检查点与原子恢复；`kv_flush`/`kv_clear`/`kv_purge_expired` 提供清理与主动过期。
- 多键命令（`MSET`/`DEL`/`RENAME`/`COPY`/`MOVE`/`SWAPDB`/`SMOVE`/`LMOVE` 等）以及
  `MULTI/EXEC` overlay 提交使用批量操作；`memory`/`wal`/`wal-fast` 运行同一
  conformance 与三引擎协议/重启恢复回归。
- `cargo tree -p yasql-protocol-redis` 确认 Redis 协议 crate 不依赖任何具体存储引擎实现。

### 2. 协议与命令框架

- RESP2 与 RESP3 编解码：Simple/Error/Integer/Bulk/Array、Map、Set、Bool、Double、
  Null、Push、BigNumber，以及 `HGETALL`（RESP3 map）、`SMEMBERS`（RESP3 set）、
  `ZRANGE ... WITHSCORES`（RESP3 嵌套 `[member, double]`）、`ZPOPMIN` 有/无 COUNT
  形状、`XREAD`/`XREADGROUP`（RESP2 数组对 / RESP3 map）等客户端可观察类型。
- `HELLO 2|3`、inline/管道命令、多 DB `SELECT 0..15`、`RESET`、`SHUTDOWN`（进程退出 0）、
  `MONITOR`（跨连接实时命令流）。
- 真实 8.0 元数据快照：`COMMAND`/`COUNT`/`INFO`/`DOCS`/`LIST`/`GETKEYS`/
  `GETKEYSANDFLAGS` 与嵌套子命令、key_specs、flags、文档、ACL 类别、完整 arity/未知命令/未知子命令错误。
- 客户端/运维命令：`CLIENT`（ID/GETNAME/SETNAME/SETINFO/INFO/LIST/GETREDIR/
  TRACKINGINFO/KILL/REPLY/TRACKING/CACHING 等，含 OPTIN/OPTOUT 与非法参数校验、
  `REPLY OFF/SKIP` 回复抑制）、`AUTH default <pw>` 在默认用户 `nopass` 时成功、
  `CONFIG GET/SET/RESETSTAT`（真实可变 `maxmemory`/`maxmemory-policy` 等）、`INFO` 实时
  统计/内存/keyspace、`MEMORY USAGE/STATS/DOCTOR/PURGE/MALLOC-STATS/HELP`、`ACL` 用户/
  密码/元数据与 `AUTH`（`CAT` 21 类别、大小写与未知类别错误、`GETUSER` 含 `selectors`）、
  `SLOWLOG`、`LATENCY`、`DEBUG`、`MODULE LIST`、`TIME`、`LASTSAVE`、`LOLWUT`、
  `PFDEBUG`、`ROLE`、`SAVE`/`BGSAVE`/`BGREWRITEAOF`、`SCRIPT`/`FUNCTION` 帮助与状态等。
- 元数据：`COMMAND INFO` 返回子命令与 key_specs、`COMMAND GETKEYSANDFLAGS` 按命令类型
  返回 `RO/access`、`OW/update`、`RM/delete` 等（RESP3 flags 为 set）；`COMMAND DOCS`
  带 `arguments`/`history` 字段；`COMMAND` flags/ACL 类别按 RESP 简单字符串/集合形状输出。
- 多库键空间：`MOVE key db`、`COPY src dst [DB n] [REPLACE]`、`SWAPDB`、`FLUSHDB`/
  `FLUSHALL` 的异步/同步选项校验；`MULTI` 内 `SELECT` 按队列顺序切换后续命令的 DB 并在
  `EXEC` 中正确提交，`WATCH` 位于 `MULTI` 内仅返回错误而不污染 `EXECABORT` 标记。
- 只读命令/变体：`BITFIELD_RO` 仅允许 `GET`（拒绝 `SET`/`INCRBY` 并报
  `ERR BITFIELD_RO only supports the GET subcommand`），`SORT_RO` 拒绝 `STORE`；
  `EVAL_RO`/`EVALSHA_RO`/`FCALL_RO`（含 `no-writes` 函数）仍强制这些只读变体语义。
- 过期选项与边界校验：`EXPIRE`/`PEXPIRE`/`EXPIREAT`/`PEXPIREAT` 在查键前解析整数与
  NX/XX/GT/LT 冲突（`Unsupported option`、官方冲突与整数错误）；`GETEX` 先校验选项语法/
  互斥、缺键返回 nil 再解析过期数值；`BITPOS` 空键、`LPOS` 负数 COUNT/MAXLEN、
  `ZRANGESTORE` 排序、`XPENDING` idle 毫秒与范围/消费者过滤、`OBJECT ENCODING` int/
  embstr/raw、`SCAN` 游标（非法 cursor、正负游标接受）、`PSETEX` 错误命令名、`GETBIT`/
  `SETBIT` bit offset 错误、`GEOADD` 坐标/浮点错误、`ZUNIONSTORE` 负 numkeys、
  `BUSYGROUP`/`NOGROUP` 官方错误前缀、`XINFO GROUPS` lag/entries-read 与
  `XINFO CONSUMERS` idle/inactive（活跃时间为 -1 表示尚无成功交付）按官方语义计算。

### 3. 核心数据类型与语义

- 空集合键清理：Hash/List/Set/ZSet 的所有删除/弹出/裁剪命令在集合变空时删除键
  （`EXISTS=0`、`TYPE=none`），与 Redis 8 一致；实测覆盖 `HDEL`/`HGETDEL`/`SREM`/`SPOP`/
  `SMOVE`/`LPOP`/`LREM`/`LMOVE`/`LMPOP`/`BLPOP`/`ZREM`/`ZPOPMIN`/`ZREMRANGEBYRANK`/
  `ZMPOP`/`BZPOPMIN` 等。
- 数据类型：String/Bitmap/Bitfield/LCS（与 Redis 8 相同的 DP tie-break/IDX 合并区间）、
  Key/Expire/TTL 条件（NX/XX/GT/LT）、SCAN
  MATCH/COUNT/TYPE、Hash（含字段级 TTL 与 Redis 8 `HGETEX`/`HSETEX`、
  `HEXPIRE`/`HTTL`/`HPERSIST`/`HGETDEL`；`HSETEX`/`HGETEX`/`HEXPIRE*` 支持
  `EX 0` 立即删除字段、`FIELDS numfields` 校验与互斥选项报错）、List（含 `LMOVE`/`LMPOP`/`LPOS`）、
  Set、ZSet（范围/字典序/集合运算/`ZRANGE ... WITHSCORES`/`ZMPOP`）、Geo
  （52-bit geohash、`GEOPOS`/`GEOSEARCH`）、Stream（`XADD`/`XRANGE`/`XGROUP`/
  `XREADGROUP`/`XACK`/`XPENDING`/`XCLAIM`/`XAUTOCLAIM`/`XINFO`）、`SORT BY/GET/STORE`、
  `DUMP`/`RESTORE`。
- ZSet 分数与 RESP3 double 使用 Redis 8 风格的短十进制/科学计数法格式（`1e-7`、
  `1e+20`、`-0` 归一为 `0`）；Geo `GEOSEARCH` 校验负数/NaN/`ANY` 缺 `COUNT` 的官方
  错误并按 Redis 8 顺序解码坐标；`OBJECT ENCODING` 对 `SETRANGE`/`APPEND` 结果返回
  `raw`；`PUBSUB`/订阅计数将普通频道+模式订阅与 shard 订阅分开计数；`EXEC` 在已订阅
  RESP2 连接被拒绝时加 `EXECABORT Transaction discarded because of:` 前缀。
- HLL 使用真实 Redis `HYLL` 字符串编码：16 字节 header + dense 6-bit/稀疏 opcode 寄存器
  与 Redis `MurmurHash64A`（seed `0xadc83b19`）/Ertl 估计器/缓存基数；`PFADD`/`PFCOUNT`/
  `PFMERGE`/`PFDEBUG` 与 String 命令 `GET`/`STRLEN`/`GETRANGE`/`APPEND`、`SET` 复制合法
  `HYLL` 字符串可互通，`DUMP`/`RESTORE` 作为标准 RDB String 与真实 Redis 双向互通；
  `PFDEBUG GETREG` 返回完整寄存器数组并将稀疏编码转 dense，`PFDEBUG ENCODING` 返回官方
  simple-string（`sparse`/`dense`），未知子命令使用官方错误文本。
- Stream：`XREADGROUP` 历史 ID（如 `0`）只返回该消费者 pending 条目而不是全部 stream；
  `XINFO STREAM FULL [COUNT n]` 输出 `entries`/`groups`/`pending`/`consumers` 官方结构；
  `XTRIM`/`XADD` 校验 `LIMIT` 仅能与 `~` 同用并拒绝尾随垃圾参数。
- RESP 类型细节：RESP3 `GEOSEARCH/GEORADIUS WITHCOORD` 坐标为 double（RESP2 为短精度
  bulk）；`ZRANK/ZREVRANK ... WITHSCORE` 缺失成员返回 null array；`OBJECT ENCODING` 对小
  整数集合返回 `intset`、小 list 返回 `listpack`。
- 字符串/配置：`SET` 多个过期选项返回 syntax error；`GETRANGE` 负数 end 夹取到 0；
  空字符串键 `BITPOS` 与不存在键区分；`ZDIFF/ZDIFFSTORE` 拒绝 `WEIGHTS/AGGREGATE`；
  `CONFIG GET maxmemory*` 包含 `maxmemory-samples`/`maxmemory-eviction-tenacity`/
  `maxmemory-clients`，`CONFIG SET` 错误参数名/策略枚举顺序与 Redis 8 一致；Lua `cjson`
  序列化错误带 `user_script:N:` 前缀。
- Key/Expire 条件组合：`EXPIRE/PEXPIRE/EXPIREAT/PEXPIREAT` 同时满足 `XX` 与
  `GT`/`LT`（不再被 `XX` 短路），保留 `NX/XX/GT/LT` 冲突校验与无 TTL 视为无限语义。
- 扫描/字符串/流边界：`HSCAN ... NOVALUES` 只返回字段名，`SSCAN/ZSCAN NOVALUES`
  报 `ERR NOVALUES option can only be used in HSCAN`；`XREAD/XREADGROUP COUNT 0`
  （及负数）视为不限制，`XRANGE/XREVRANGE COUNT <= 0` 返回 null array；
  `INCRBYFLOAT/HINCRBYFLOAT` 对任意小数点输入（含 18 位小数）使用 64-bit 尾数
  80-bit 风格舍入与 `%.17f` 裁剪（如 `0.1`、`3.0 + 1.000000000000000005`），并区分
  NaN 与 Infinity 错误；`XPENDING key group` 空 pending 的第 4 项返回 null array；
  `GEOSEARCH` 负半径/尺寸与 `ANY` 缺少 `COUNT` 返回官方错误；`HSETEX FIELDS` 参数个数
  不匹配返回 `wrong number of arguments for 'hsetex' command`；
  Lua `cjson.decode` 报官方字符位置错误。
- 真实 Redis 8 差分校准（最新返工）：`SWAPDB` 双向交换保留重名键；`GEOSEARCHSTORE`
  结果按 ZSet score 排序且支持 `STOREDIST`、`GEOSEARCH/GEORADIUS` 校验经纬度范围与
  Redis 相同的距离精度；`GETRANGE` 双负索引交叉返回空串；`ZRANGE ... BYLEX WITHSCORES`
  报语法错误、`LIMIT` 负 offset 返回空；Stream 记录 `max-deleted-entry-id` 并对
  `XSETID`/`MAXDELETEDID`、`XADD LIMIT`、`XAUTOCLAIM COUNT`、`XINFO STREAM` 错误与
  `MAXLEN ~` 近似裁剪对齐；inline 协议拒绝未闭合引号并保留空引号参数；`FUNCTION`
  DUMP/RESTORE 采用真实 Redis RDB `FUNCTION2` 负载；`CLIENT TRACKING/PAUSE/CACHING`、
  `DEBUG`（默认拒绝）、`SLOWLOG GET`、`ACL SAVE/LOAD`（无 ACL 文件错误）、`MEMORY`/
  `MODULE`/`LATENCY` 输出与 `MSET`/`EXEC`/`HELLO`/`COMMAND GETKEYS`/`CONFIG SET`/
  `HSETEX`/`GEOADD`/`ZUNIONSTORE WEIGHTS` 错误格式对齐。
- 第二轮真实 Redis 8 差分校准：Stream `XINFO STREAM FULL` 输出真实 `max-deleted-entry-id`、
  `XAUTOCLAIM` 返回已删除 PEL ID 并清理 pending、`XTRIM MAXLEN ~`（200→100 的节点边界）与
  `XADD MAXLEN ~` 近似裁剪、`XCLAIM TIME/LASTID/JUSTID` 时间戳与 last-delivered-id 更新、
  `XGROUP SETID` 选项校验；`ZUNIONSTORE/ZINTERSTORE/ZDIFFSTORE` 拒绝 `WITHSCORES`；
  `HRANDFIELD`/`SRANDMEMBER`/`ZRANDMEMBER`/`SPOP`/`RANDOMKEY` 使用伪随机选择；
  `CLIENT TRACKING` 实现普通读追踪与 `BCAST PREFIX` 失效推送、`TRACKINGINFO` 返回
  `bcast/noloop`，`CLIENT PAUSE` 实际阻塞、`CLIENT KILL` 过滤分支与 `CLIENT UNBLOCK`；
  `CONFIG GET port` 返回监听端口并支持 `appendfsync`/`latency-monitor-threshold`；
  `LATENCY LATEST/HISTORY/GRAPH/RESET` 记录 `command` 延迟事件；`OBJECT IDLETIME`
  记录访问时间；ACL selectors 解析并在鉴权/`GETUSER`/`ACL LIST`/`ACL DRYRUN` 中执行。
- 第三轮真实 Redis 8 差分校准：只读 `GEORADIUS_RO`/`GEORADIUSBYMEMBER_RO` 拒绝
  `STORE`/`STOREDIST`（`EVAL_RO` 同样不写入）；`LMPOP`/`ZMPOP` `COUNT` 校验且不修改键；
  `BITPOS` 缺失键语义；Lua `bit.bswap/rol/ror`、`struct.size`、`redis.REDIS_VERSION(_NUM)`、
  `redis.breakpoint/debug`、`os.clock`、`sha1hex(nil)`、`cjson` 官方配置函数；`CLIENT TRACKING`
  的 `OPTIN/OPTOUT`+`CLIENT CACHING`、`BCAST` `FLUSHDB/ALL` `invalidate null` 推送与模式切换错误；
  `COMMAND GETKEYS SORT STORE`/`EVAL`/`PING`；ACL 用户名/哈希/命令分类校验、`resetpass`、
  `DELUSER default`、`GENPASS`/`LOG` 校验；`CONFIG` 新增 listpack/intset 配置与 `databases`
  不可变/`slowlog-max-len` 范围；`INFO server` 真实端口/run_id/uptime 与 `INFO keyspace`
  `subexpiry=0`；`LATENCY HISTOGRAM` 真实直方图；`MEMORY USAGE` 选项、`XTRIM MAXLEN 0`
  保留空 stream、空白/`inf` 浮点与 `XGROUP DESTROY` 错误文本对齐。
- 第八轮真实 Redis 8 差分校准：`PFMERGE` 合并已存在目标键寄存器；Lua `{set=...}` 表回复
  按 key 集合转换（RESP2 数组/RESP3 Set）及 `redis.setresp(4)` 官方错误句点；Stream
  `entries_read`/`lag` 按 `streamEstimateDistanceFromFirstEverEntry`/`streamRangeHasTombstones`
  计算（`XINFO GROUPS` 与 `XINFO STREAM FULL`）；`MEMORY DOCTOR`/`LATENCY DOCTOR` RESP3
  verbatim 回复；`CLIENT INFO/LIST` `watch`/`io-thread` 字段与 `INFO` 缺失的
  server/stats/replication/cpu/errorstats 字段。
- 第七轮真实 Redis 8 差分校准：`LPOP/RPOP` 多余参数 wrong-number-of-arguments、`SPOP/SRANDMEMBER`
  多余参数 syntax error、非法 count 错误对齐；`ZRANGESTORE`/`ZRANGE`/`ZREVRANGE` rank 模式
  `LIMIT` 官方错误；`XPENDING ... count<=0` 空结果且保持 NOGROUP/参数校验顺序；Lua `struct`
  native/little-endian signed `i1/i2/i3/i4/i8` 编解码修正；`LASTSAVE` 仅随成功 `SAVE`
  更新并保持稳定，`INFO persistence rdb_last_save_time` 使用同一时间戳。
- 第六轮真实 Redis 8 差分校准：`BGSAVE`/`BGSAVE SCHEDULE`/`SAVE`/`BGREWRITEAOF` 按 RDB/AOF
  子进程状态、`MULTI/EXEC` 上下文与参数校验返回官方 `started`/`scheduled`/`already in progress`
  回复；`COMMAND INFO` 无参数返回全部 265 条顶层命令元数据；`CONFIG RESETSTAT` 同步清空
  `INFO commandstats`/`latencystats` 统计。
- 第五轮真实 Redis 8 差分校准：Stream 裁剪不更新 `max-deleted-entry-id`（仅 `XDEL`/
  `XSETID`）；HLL 以真实 `HYLL` 字符串存储并与 String/RDB 互通；`CLIENT LIST TYPE+ID`
  拒绝组合/重复；`COMMAND GETKEYSANDFLAGS BITFIELD` 动态 `RO/RW` 标志与 `not_key` 命令
  无 key 错误；`OBJECT ENCODING` 含字段 TTL 历史返回 `listpackex`、共享整数
  `OBJECT REFCOUNT=2147483647`；`BGSAVE`/`BGREWRITEAOF` 子进程活动与 `MULTI/EXEC`
  `scheduled` 语义；`INFO commandstats/latencystats` 与常用 stats/clients/memory/
  persistence 字段；`CONFIG GET *` 203 参数；Lua 数值 C cast 溢出/NaN 语义。
- 第四轮真实 Redis 8 差分校准：RESP2 连接不接收 `invalidate` 推送（仅 RESP3 支持）；
  `INCRBYFLOAT`/`HINCRBYFLOAT` 使用 80-bit 风格长双精度尾数与 `%.17Lf` 输出，支持
  缺失键、十六进制浮点输入与 `1e999` 等大正指数；`HSCAN/SSCAN/ZSCAN COUNT<=0` 语法错误、
  `ZRANGEBYLEX/ZREVRANGEBYLEX` 负 `LIMIT offset` 空结果；`CLIENT LIST TYPE/ID` 校验与过滤、
  `TRACKINGINFO` `bcast` 默认空前缀；RESP double 按 `fpconv_dtoa` `emit_digits` 规则输出
  Geo 坐标；`WAITAOF` 参数/`appendonly` 校验；Lua `redis.acl_check_cmd` 返回 boolean 与
  非法命令错误；`ZPOPMAX/ZPOPMIN` 错误文本、`LOLWUT VERSION 5/6` 画布与 trailer 对齐。
- 管理命令：`MIGRATE` 实际建连目标实例，按 `SELECT/AUTH/AUTH2/RESTORE` 迁移键（支持
  `COPY/REPLACE/KEYS` 与 TTL），成功后删除源键；`SLOWLOG` 与多连接 `CLIENT LIST/KILL`
  真实生效。
- 过期：访问时惰性过期 + 100ms 后台主动 `kv_purge_expired`（后台清理与命令执行共用
  KV 串行锁，避免清理与读/写事务竞态返回事务冲突）；`maxmemory`：
  `noeviction` 超限时仅 `denyoom` 命令返回官方 OOM 错误（`DEL`/`UNLINK`/`EXPIRE`/
  `PERSIST`/`RENAME`/`FLUSHDB` 等清理与管理命令仍可用），`allkeys-*`/`volatile-*`
  策略执行近似内存统计下的回收，`CONFIG GET/SET` 可观察真实配置值。

### 4. 事务、Pub/Sub、阻塞、过期淘汰与 Lua

- `MULTI`/`EXEC`/`DISCARD`/`WATCH`/`UNWATCH`：`EXEC` 在进程内 KV 锁内以
  overlay 执行并通过一次 `kv_apply` 原子提交；`WATCH` 同时校验每键版本号与键快照，
  对修改后恢复原值的场景也会中止（返回 nil 数组）；队列语法错误触发 `EXECABORT`。
- Pub/Sub：`SUBSCRIBE`/`PSUBSCRIBE`/`SSUBSCRIBE`、`UNSUBSCRIBE`/`PUNSUBSCRIBE`/
  `SUNSUBSCRIBE`、`PUBLISH`/`SPUBLISH`、`PUBSUB CHANNELS/NUMSUB/NUMPAT/SHARD*`，
  RESP3 Push 帧与断连清理。
- 阻塞命令：`BLPOP`/`BRPOP`/`BLMOVE`/`BRPOPLPUSH`/`BLMPOP`/`BZPOPMIN`/`BZPOPMAX`/
  `BZMPOP`/`XREAD`/`XREADGROUP` 的 `BLOCK` 轮询等待与超时回复。
- Lua 5.1：`EVAL`/`EVAL_RO`/`EVALSHA`/`EVALSHA_RO`、`SCRIPT LOAD/EXISTS/FLUSH/KILL/
  DEBUG/HELP`、`FUNCTION LOAD/LIST/DELETE/FLUSH/STATS/DUMP/RESTORE/KILL/HELP` 与
  `FCALL`/`FCALL_RO`；Lua 环境内置 `cjson`、`bit`、`cmsgpack`、`struct`、`redis.call`/
  `pcall`/`error_reply`/`status_reply`/`sha1hex`/`log`/`setresp`/`set_repl`/
  `replicate_commands`/`acl_check_cmd`；`FUNCTION DUMP/RESTORE` 使用与 Redis 8 相同的
  RDB `FUNCTION2` 负载（含版本/CRC64，可与真实 Redis 双向导入导出），`FUNCTION LIST`
  在 RESP3 下 flags 为 Set；沙箱提供受限 `os`（仅 `clock`）、移除 `module`/`print` 等
  并禁止脚本修改全局表；脚本命令限制由官方命令元数据 `noscript`/`write` flags 驱动
  （允许脚本内 `TIME`/`PUBLISH`/`SELECT`/`INFO`/`COMMAND`/`SLOWLOG` 等服务命令，
  `EVAL_RO`/`FCALL_RO` 拒绝全部写命令；`FUNCTION` 记录并强制 `no-writes` flag，
  `redis.register_function` 支持描述/flag 表形式；`FUNCTION` 重名与 `FLUSH` 选项按官方校验）；
  缺失全局变量读取报 `Script attempted to access nonexistent global variable 'x'`；
  提供 `redis.REPL_NONE/REPL_AOF/REPL_REPLICA/REPL_ALL`；脚本内可调用 `PUBSUB CHANNELS/
  NUMSUB/NUMPAT/SHARD*`；`register_function` 严格校验位置参数/表参数错误并返回官方文本；
  `redis.call` 返回的 ZSet 分数在 RESP2 为字符串（如 `"0.1"`）、`redis.setresp(3)` 下为
  `{double=number}` 表，`ZINCRBY`/`ZMSCORE`/`cjson.encode` 与 Redis 8 一致；`cjson.null`
  为 userdata 且序列化为 JSON `null`；`os` 提供受限表（仅 `clock` 函数），`module`/`print`
  不在沙箱；`redis.setresp(3)` 按 Redis 语义暴露 `map` 字段（`x.map.foo`；`x["foo"]` 为 nil），
  直接返回时按协议编码为 map/嵌套 pair；`redis.error_reply` 对无空格消息补 `ERR ` 前缀；
  脚本编译/运行错误采用 `ERR ... script: <sha|name>, on @user_script:N.` 官方形状；
  Lua `pcall` 捕获的错误为字符串错误对象。
- 脚本缓存与 SHA-1 由 `IrRuntime` 管理；脚本/函数嵌套命令仍经 `yasql-ir` KV VM。

### 5. 持久化与恢复

- `memory`/`wal`/`wal-fast` 使用同一套通用 KV 接口与行为回归；WAL 保持
  `fdatasync` before ACK。
- `tests/pg_redis_test.sh` 在三引擎执行数据/事务/PubSub/阻塞/Lua/行为回归；
  `wal`/`wal-fast` 在 `kill -9` 后验证基础键、全数据类型、`MULTI/EXEC` 多键事务与
  PG 表数据恢复。

### 6. 兼容门禁与真实客户端

- `tests/redis_compat_test.sh` 总门禁：
  1. `tests/redis_compat_gate.py`：逐项对照 `commands_8.0_full.json` 验证 `COMMAND COUNT=265`、
     `COMMAND` 嵌套子命令/arity/flags、`COMMAND LIST=394`、`COMMAND INFO/DOCS`、`ACL CAT` 21 类别；
     `tests/redis_command_probe.py` 对 368 条安全核心命令名逐条真实调用（排除显式声明的
     12 个 Redis 8 内置 Vector Set 模块 `V*` 命令及危险/阻塞/流式/状态命令），
     断言没有任何 `not implemented`/`unknown command` 回退；`V*` 元数据保留用于与真实
     Redis 8 `COMMAND` 快照逐项一致，但行为属于 Boundaries 排除的内置模块。
  2. `tests/redis_official_subset.py`：适配自 Redis 8.0.0 官方
     `tests/unit/type/*.tcl`、`expire.tcl`、`script.tcl`、`multi.tcl`、`protocol.tcl` 的
     客户端可观察子集。
  3. `tests/redis_differential.py`：启动真实本地 `redis-server`（优先 Redis 8.0；系统仅装 7.x 时退回 7.x 并跳过版本差异元数据项），
     在 RESP2 与 RESP3 下逐命令比较值、错误与聚合类型（Map/Set/Double/PairMap/Lua setresp、
     ACL 命令/key 鉴权、FUNCTION flags/no-writes、`CLIENT` 校验、严格整数解析、`LCS IDX`、
     `XINFO`/过期舍入、脚本编译与官方错误格式等）。
  4. 边界回归：`tests/redis_behavior_interop.py` 覆盖 `BITCOUNT BIT`/`BITFIELD`
     OVERFLOW、只读 `BITFIELD_RO`/`SORT_RO`（含 `EVAL_RO`/`FCALL_RO no-writes` 不写入）、
     `MULTI SELECT`/`WATCH` 语义、过期选项/`GETEX` 校验、`BITPOS`/`LPOS`/`ZRANGESTORE`/
     `XPENDING`/`OBJECT ENCODING`/`SCAN` 游标/`CLIENT REPLY/TRACKING/CACHING`/`PSETEX`/
     `GETBIT`/`GEOADD`/`ZUNIONSTORE`、Stream `BUSYGROUP`/`NOGROUP`/`XSETID`/`XINFO`
     lag 与 idle/inactive、`COMMAND INFO` 子命令/key_specs、`GETKEYSANDFLAGS`、
     `COMMAND DOCS arguments/history`、`ACL CAT 21 类别`/未知类别/`GETUSER selectors`、
     `ACL SETUSER`+`AUTH` 后的 key/command/channel `NOPERM` 鉴权、OOM 仅阻断 `denyoom`
     命令（`DEL`/`UNLINK`/`EXPIRE`/`PERSIST`/`RENAME`/`FLUSHDB` 仍可用）、`LCS IDX`
     /`WITHMATCHLEN`/`MINMATCHLEN`、严格整数解析（拒绝 `+`/前导零）与官方错误文本、
     `CLIENT KILL/NO-EVICT/TRACKING REDIRECT` 校验与 `CLIENT REPLY OFF/SKIP` 回复抑制、
     `EXPIRETIME` 向上取整与 `XINFO GROUPS entries-read=nil`、`FUNCTION` 未知 flag/
     `no-writes`（含普通 `FCALL`）/元数据错误/`SCRIPT LOAD` 编译校验/`error_reply`
     /`setresp(3)` map 访问；Pub/Sub
     RESP2 限制与 PING、`MONITOR`/`QUIT`/`RESET`、Lua 只读/沙箱/`pcall` 与 `FUNCTION`
     flag/重名/FLUSH 语义；专用门禁另以独立进程验证 `SHUTDOWN NOSAVE` 以退出码 0 终止。
  5. 真实客户端：`redis-cli`（RESP2/RESP3/`--pipe`）、`redis-benchmark`。
  6. `tests/pg_redis_interop.py`：三引擎协议/行为/持久化回归。
  7. `tests/redis_asynq_test.sh`：外部 asynq v0.25.1（commit
     `489e21920b92ae6acfc19c54de91166e56817620`）Go 测试套件，真实 go-redis/v9 客户端
     执行队列 Lua 脚本、事务、阻塞弹出与调度回归。
- Python 回归模块：`tests/redis_behavior_interop.py`（键空间/RESP3/WATCH/MULTI/驱逐/
  Lua/FUNCTION/HLL/SORT/SCAN/CLIENT/COMMAND/ACL/管理命令）、`tests/redis_data_interop.py`、
  `tests/redis_tx_pubsub_interop.py`、`tests/redis_compat_gate.py`。
- Rust 回归：`tests/redis_storage_interface_it.rs` 与 `yasql-protocol-redis` 单测覆盖
  通用存储接口、框架命令、RESP3 类型转换与 Lua；`cargo test --workspace` 共 241 项。

## 已知边界

- 不包含 Redis 内置模块命令（JSON/Query/TimeSeries/概率结构等）和动态 `MODULE LOAD`；
  Cluster/Sentinel/主从复制同步协议不实现，相关命令返回明确未启用/不支持错误。
- `ACL` 提供用户/密码（SHA-256）/元数据/`AUTH` 认证，并对命令规则（`+/-` 与 `@category`）、
  key 模式（`~pattern`）与 channel 模式（`&pattern`）执行 `NOPERM` 过滤；括号 selector
  以独立规则集解析、在 `GETUSER`/`ACL LIST` 中暴露，并参与命令/key/channel 鉴权与 `ACL DRYRUN`。
- `FUNCTION` 库/函数注册表以通用 KV 接口隐藏命名空间 `u32::MAX` 持久化到引擎存储，
  随 `memory`/`wal`/`wal-fast` 及 `kill -9` 恢复（`FUNCTION LOAD/DELETE/FLUSH/RESTORE`
  同步写删）；`SCRIPT` 缓存仍在进程内 `IrRuntime`。`FUNCTION LOAD` 校验 shebang/元数据与 `no-writes`/`allow-oom`/
  `allow-stale`/`no-cluster` flags，重名函数/库按官方错误拒绝，`no-writes` 在普通
  `FCALL` 与 `FCALL_RO` 下均阻止写命令。
- `SLOWLOG` 真实记录命令（`slowlog-log-slower-than`/`slowlog-max-len` 可配置），
  `SLOWLOG GET/LEN/RESET` 返回客户端地址/名称与参数；`LATENCY` 在配置
  `latency-monitor-threshold` 后记录 `command` 事件并支持 `LATEST/HISTORY/GRAPH/DOCTOR/RESET`；
  `INFO` 部分进程内存字段为 KV 行估算口径；`CLIENT LIST` 列出所有活动连接，
  `CLIENT KILL` 支持 ID/TYPE/USER/ADDR/LADDR/SKIPME/MAXAGE 过滤并关闭目标连接，
  `CLIENT REPLY OFF/SKIP` 在连接层抑制回复，`CLIENT UNBLOCK` 可解除阻塞命令。
- 集合/哈希/流等复合值当前以整值编码写入通用 KV 接口（非 Redis 内部 listpack/quicklist/
  skiplist 增量结构）；大集合单键反复改写会重写整值，`asynq` 内部 `internal/rdb`
  的超大 `TestArchiveTrim` 种子测试因此耗时较长，默认门禁运行 asynq 根包全量 123/123（含子测试）与
  `x/rate` 17/17（均通过）。
- `DUMP`/`RESTORE` 对 String/Hash/List/Set/ZSet/Stream 输出/解析 Redis RDB 兼容负载
  （RDB v10 + CRC64，支持 legacy type、listpack/intset、LZF 压缩字符串与 Stream type 21
  含 listpack 条目/消费组，可与真实 Redis 跨实例 RESTORE，并支持 `IDLETIME`/`FREQ`
  选项校验）；HLL 以标准 RDB String 负载（`HYLL` 数据）跨实例互通；`OBJECT ENCODING`
  对 List/Stream/Hash（字段 TTL 的 `listpackex`）与真实 Redis 8 返回一致，`PFDEBUG GETREG`
  后 HLL 编码转换为 dense。
- 阻塞命令采用短间隔轮询（约 10ms）而非事件驱动唤醒；`maxmemory` 使用通用 KV 行体积
  统计（不依赖 Redis 私有 allocator），并按访问时间/频次维护 LRU/LFU/TTL/random 策略选择。
- 性能、持久化与主门禁仍以 `cargo test --workspace`、`tests/pg_redis_test.sh`、
  `tests/redis_compat_test.sh`、Go/MySQL 与 ORM 门禁为准。

## 验证命令

```bash
bash tests/redis_compat_test.sh
bash tests/pg_redis_test.sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
bash tests/repo_policy_check.sh
python3 scripts/generate_compat.py --check
python3 scripts/generate_orm_report.py --check
```

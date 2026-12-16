## 摘要

<!-- 这个 PR 解决什么问题？为何这样实现？ -->

## 修改类型

- [ ] 缺陷修复（引擎/协议/存储/权限/兼容性）
- [ ] 新功能或兼容性扩围
- [ ] 仅文档/发布/协作流程
- [ ] 重构（行为不变）

## 本地验证

<!-- 粘贴实际命令与关键结果；不要只写“测试通过” -->

```text
cargo test:
cargo clippy --all-targets -- -D warnings:
bash tests/repo_policy_check.sh:
相关门禁：
```

## 检查清单

- [ ] 未引入 Rust `unsafe` 或白名单外依赖/额外工具链
- [ ] 不牺牲 WAL fsync 崩溃安全、默认绑定地址、TLS 校验或既有门禁断言
- [ ] 产品行为修复已补充引擎单测 + wire/真实客户端回归
- [ ] 未改写上游 vendor 文件；go-mysql-server 修复用例已从 manifest 移除且未回退历史通过 ID
- [ ] 已同步中文文档；如计数变化已运行 `python3 scripts/generate_compat.py`
- [ ] 未删除/弱化既有测试或 gate，未使用宽泛归一化掩盖差异

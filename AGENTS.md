# AGENTS.md

## 项目范围

本仓库实现第一阶段“AI 公司组织内核”，设计依据是 [第一阶段设计文档](docs/ai_company_framework_v0.2.md)。

第一阶段只做身份、公司、部门、岗位、任职、权限与审计的组织内核，不接入 LLM、私有记忆、消息、会议、任务调度、工具执行或 Agent 运行时。不要用可调用大模型的 Demo 替代第一阶段验收。

## 已确认决策

- 一个实例由一位人类所有者管理一家公司。员工身份与任职分离，记忆归 `AgentId`，调岗、离职或重新入职不清除记忆。
- 同一 Agent 同一时刻最多一条未结束任职（`Active` 或 `Suspended`）。`Ended` 不可恢复，重新入职复用 `AgentId` 并新建 `EmploymentId`。
- 权限按当前有效任职的部门与岗位解析；调岗、停用、离职对下一次动作立即生效。
- 公司有且仅有一个根部门；存在有效任职时恰有一个 `Active` 根负责人。
- 公司所有者是人类主体，第一阶段人事操作仅由人类所有者执行；Agent 不授予人事写权限。

## 开发规则

- `crates/domain` 不依赖 `axum`、`sqlx`、`tokio` 或任何 HTTP/数据库类型。
- API 层只做传输映射与调用，不承载业务规则；用例逻辑进入应用层，数据库约束是最后防线而不是唯一防线。
- 所有组织变更必须可审计；失败操作不能留下部分成功的领域变更。
- 数据库集成测试必须连接真实 PostgreSQL，并实际执行；数据库不可用时必须失败，不能静默跳过。
- 修改已确认决策前先更新设计文档的决策记录，而不是只改代码。

## 常用命令

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

当前任务完成标准仍以设计文档 T01–T09 和 [验收清单](docs/stage1_invariant_tests.md) 为准。

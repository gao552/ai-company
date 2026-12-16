# 第一阶段不变量与并发测试清单

对应方案：[`ai_company_framework_v0.2.md`](./ai_company_framework_v0.2.md)<br>
对应 DDL：[`stage1_schema.sql`](./stage1_schema.sql)

## 执行约定

- 所有数据库用例在真实 PostgreSQL 16+ 上执行（全新迁移的测试库）；不得用 mock 数据库或静默跳过替代。
- 标记含义：**[DB]** 数据库约束直接拒绝；**[SVC]** 服务在公司行锁事务内校验并拒绝；**[API]** 认证/接口层拒绝；**[RACE]** 多连接并发测试；**[OPS]** 运维/重启类验证。
- 并发用例必须使用两个或更多独立数据库连接与同步屏障，不能以顺序调用模拟。
- 失败路径检查两件事：返回稳定错误码；**不留下部分业务数据或组织变更审计**。
- 每个用例独立准备数据、独立清理，不复用上一个用例的遗留组织状态。
- 权限相关用例至少使用真实的应用数据库角色和非所有者身份，验证不是“测试跑在超级用户上所以通过”。

## 0. 迁移与启动

| ID | 场景 | 预期 |
|---|---|---|
| MIG-01 | 空数据库执行全部迁移 | 成功；`stage1_schema.sql` 中的表、复合外键、部分唯一索引、检查约束均存在 |
| MIG-02 | 对已迁移数据库再次启动/执行迁移 | 无重复对象错误，迁移记录保持不变 |
| MIG-03 | 服务与数据库重启 | 员工 ID、组织和任职关系、版本、审计记录完整保留 |
| MIG-04 | 迁移后以应用角色写 `audit_records` 的 UPDATE/DELETE | 被拒绝；INSERT/SELECT 正常 |

## 1. 公司、根部门与初始化

| ID | 场景 | 预期 |
|---|---|---|
| ORG-01 | 人类所有者 `POST /v1/company` | 同一事务创建公司、唯一根部门（`parent_id IS NULL`）和一条审计记录 |
| ORG-02 | `POST /departments` 创建第二个根部门；或直接 INSERT 第二个 `parent_id IS NULL` 的部门 | **[DB/API]** `departments_one_root_uq` 拒绝 |
| ORG-03 | 公司无任何有效任职 | 允许存在零个根负责人 |
| ORG-04 | 公司有有效任职但没有 `Active` 且无上级的根负责人 | **[SVC]** 拒绝该变更，错误码 `ROOT_LEADER_REQUIRED` |
| ORG-05 | 归档根部门 | **[SVC]** 拒绝，`ARCHIVE_BLOCKED` |
| ORG-06 | 公司删除/归档 | 本阶段没有删除公开 API；如实现归档，根部门与审计仍保留 |
| ORG-07 | 重放相同的公司初始化请求 | 返回首次结果，不重复创建根部门和审计 |
| ORG-08 | 不同幂等键重复初始化，或并发初始化 | **[DB/API]** `companies_singleton_uq` 保证最多一条公司记录，重复初始化返回 409 |

## 2. 部门不变量

| ID | 场景 | 预期 |
|---|---|---|
| DEP-01 | 父部门不存在 | **[DB]** 外键拒绝 |
| DEP-02 | 部门把自己设为父部门 | **[DB]** `parent_id <> id` 检查拒绝 |
| DEP-03 | A→B→C 后把 A 的父部门设为 C（间接环） | **[SVC]** 拒绝，`DEPARTMENT_CYCLE` |
| DEP-05 | 把其他部门的任职设为该部门负责人 | **[DB]** `departments_leader_is_department_member_fk` 拒绝 |
| DEP-06 | 把同部门但 `Suspended`/`Ended` 的任职设为负责人 | **[SVC]** 拒绝 |
| DEP-07 | 清除部门负责人 | 允许；部门可暂时无负责人 |
| DEP-08 | 把有未结束任职的部门归档 | **[SVC]** 拒绝，`ARCHIVE_BLOCKED` |
| DEP-09 | 把仍有未归档子部门的部门归档 | **[SVC]** 拒绝 |
| DEP-10 | 归档部门后保留历史任职与历史负责人记录 | 允许在无未结束引用时归档；历史数据不删除 |
| DEP-11 | 在事务内更换部门负责人并提交 | 负责人必须是该部门 `Active` 成员；审计记录 before/after |

## 3. 岗位不变量

| ID | 场景 | 预期 |
|---|---|---|
| POS-01 | 任职引用不存在的岗位 | **[DB]** 外键拒绝 |
| POS-02 | `responsibilities` 不是 JSON 数组 | **[DB]** 检查约束拒绝；API 同时返回校验错误 |
| POS-03 | 岗位仍被 `Active`/`Suspended` 任职引用时归档 | **[SVC]** 拒绝，`ARCHIVE_BLOCKED` |
| POS-04 | 岗位只被已结束任职历史引用时归档 | 允许；历史保留 |
| POS-05 | 同名岗位被不同部门使用 | 允许；岗位按 ID、不是按标题识别 |

## 4. Agent、任职与身份连续性

| ID | 场景 | 预期 |
|---|---|---|
| EMP-01 | 原子创建 Agent 和第一条任职 | 两者同一事务提交；首位员工可无上级并成为根负责人；审计一条完整记录 |
| EMP-02 | 同一 Agent 再创建一条 `Active` 任职 | **[DB]** `employments_one_unended_per_agent_uq` 拒绝 |
| EMP-03 | 同一 Agent 已有一条 `Suspended` 任职，再建立新任职 | **[DB/SVC]** 拒绝；停用仍占用未结束任职名额 |
| EMP-04 | 先把旧任职改为 `Ended`，再建立新任职 | 允许；旧 `EmploymentId` 保留，新 `EmploymentId` 产生 |
| EMP-05 | `Active` 任职无 `ended_at`、`Suspended` 无 `ended_at`、`Ended` 有 `ended_at` | 符合状态检查；相反组合被 DB 拒绝 |
| EMP-06 | `ended_at < joined_at` | **[DB]** 检查拒绝 |
| EMP-07 | `Ended` 任职调用 `resume` 或再次改为 `Active` | **[SVC]** 拒绝；重新任职必须创建新 `EmploymentId` |
| EMP-08 | `Active → Suspended → Active`，以及 `Active/Suspended → Ended` | 状态转换成功；身份与 `EmploymentId` 不变 |
| EMP-11 | 两个请求并发为同一离职员工重新办理入职 | **[RACE]** 仅一个成功，最终只有一条未结束任职 |
| EMP-12 | 调岗、晋升、改直属上级、改姓名/背景/性格 | `AgentId` 不变；审计记录字段前后值；不改记忆（阶段 2 后验证） |
| EMP-13 | 无当前任职的员工 | 保留身份和历史，允许复用 `AgentId` 重新入职 |
| EMP-15 | 调岗/晋升后原任职与新任职关系 | 调岗/晋升更新当前 `Employment`（记录 before/after），不新建 Agent；重新入职才新建 `EmploymentId` |
| EMP-16 | 删除 Agent 或删除任职记录 | 本阶段无公开删除 API；历史身份与任职不得级联删除 |

## 5. 汇报关系、根负责人和组织连通性

通用校验查询（应在每个组织变更事务提交前执行）：

```sql
-- 公司的 Active 根负责人数量
SELECT count(*) AS root_count
FROM employments
WHERE status = 'active'
  AND manager_employment_id IS NULL;

-- 从根负责人可达的 Active 员工数量（带路径防环）
WITH RECURSIVE reachable AS (
    SELECT e.id, ARRAY[e.id] AS path
    FROM employments e
    WHERE e.status = 'active'
      AND e.manager_employment_id IS NULL
    UNION ALL
    SELECT e.id, r.path || e.id
    FROM employments e
    JOIN reachable r ON e.manager_employment_id = r.id
    WHERE e.status = 'active'
      AND NOT (e.id = ANY(r.path))
)
SELECT count(*) AS reachable_count FROM reachable;
```

| ID | 场景 | 预期 |
|---|---|---|
| ORG-10 | 公司有 `Active` 任职 | `root_count = 1`，`reachable_count = Active` 任职总数 |
| ORG-11 | 两个并发请求同时创建第二个 `Active` 无上级任职 | **[RACE/DB]** 部分唯一索引使恰一个成功 |
| ORG-12 | 两个并发修改让汇报关系形成环（A 的上级=B 与 B 的上级=A 类场景） | **[RACE/SVC]** 至多一个成功；最终无环；失败方数据/审计不残留 |
| ORG-13 | 两个并发请求同时让两个部门互相成为父部门 | **[RACE/SVC]** 最终部门树无环 |
| ORG-14 | 直属上级为 `Suspended`/`Ended` 的任职被新设置为上级 | **[SVC]** 拒绝；上级必须是 `Active` 任职 |
| ORG-15 | 把直属上级设为自身任职 | **[DB]** `manager_employment_id <> id` 检查拒绝 |
| ORG-16 | 直属上级不存在 | **[DB]** 外键拒绝 |
| ORG-17 | 停用/结束一个有下属或有部门负责人身份的任职 | 同一事务中完成继任/清除负责人/重新分配，否则整体拒绝；不得留下悬空引用 |
| ORG-18 | 结束根负责人任职 | 有有效员工时必须指定新的有效根负责人或同时结束全部有效任职，否则拒绝 |
| ORG-19 | 组织变更公司行锁竞争（两个事务同时修改组织） | 事务被串行化；失败事务不留下部分审计或业务数据；锁等待超时有稳定错误 |

## 6. 组织查询与身份校验

| ID | 场景 | 预期 |
|---|---|---|
| ISO-03 | 查询 org-chart | 分别返回部门树与任职汇报边 |
| ISO-04 | 查询 audit-records | 返回组织变更审计记录 |
| ISO-07 | 未认证或使用错误主体凭证 | 401/403；不进入业务服务 |
| ISO-08 | 在请求体中伪造 owner_id/agent_id/actor | 被忽略或拒绝；身份只来自认证上下文 |

## 7. 幂等、版本与审计

| ID | 场景 | 预期 |
|---|---|---|
| IDEM-01 | 创建员工/部门/任职后，以同一 `Idempotency-Key` 和完全相同的请求重试 | 返回首次响应，业务记录和审计不增加 |
| IDEM-02 | 同一 key、不同请求方法/路径/请求体 | **[SVC]** 返回 `IDEMPOTENCY_KEY_CONFLICT`，不执行新操作 |
| IDEM-03 | 两个并发请求使用同一 key | 一个执行并生成幂等记录；另一个重放结果或得到冲突；不产生双份业务记录 |
| IDEM-04 | 两个不同主体使用相同 key | 互不冲突（作用域是主体） |
| IDEM-06 | 带过期 `If-Match`/`version` 的 PATCH/PUT | **[SVC]** 409/412 `STALE_RESOURCE_VERSION`；不写业务数据、不写审计 |
| IDEM-07 | 成功修改后 `version` 递增 | 新版本可继续修改；旧版本持续被拒绝 |
| AUD-01 | 每个成功组织变更 | 恰好一条对应审计（或文档定义的一对多），含 actor、target、before、after、occurred_at、request_id |
| AUD-02 | 业务事务失败或被拒绝 | 无新审计记录；无部分业务变更 |
| AUD-03 | Agent 调用人事写接口 | **[API]** 拒绝；不能伪造人类 actor |
| AUD-04 | 审计 actor 形状 | DB 检查保证 human/agent/system 三类只带对应 actor 字段 |
| AUD-05 | 审计记录经 API 试图修改/删除 | 无此接口；应用角色无 UPDATE/DELETE 权限 |
| AUD-06 | 审计内容 | 不保存私有记忆内容（阶段 2 加入记忆后同样必须保持） |

## 8. 认证与本地管理凭证

| ID | 场景 | 预期 |
|---|---|---|
| AUTH-01 | 无凭证访问任一 v1 接口 | 401 |
| AUTH-02 | 无效、吊销、过期凭证 | 拒绝 |
| AUTH-03 | 人类所有者访问公司 | 成功 |
| AUTH-04 | 非所有者尝试修改组织 | 拒绝 |
| AUTH-05 | Agent 凭证写公司/部门/岗位/任职 | 拒绝（第一阶段 Agent 默认禁止写人事数据） |
| AUTH-06 | API 响应与日志检查 | 不出现明文凭证、`secret_hash` 或私有记忆 |
| AUTH-07 | 本地开发凭证 | 仅绑定本地接口；未实现正式认证时不得作为公开生产服务部署 |
| AUTH-08 | 请求体提交任意 actor/owner 字段 | 不改变认证主体 |

## 9. 持久化与重启

| ID | 场景 | 预期 |
|---|---|---|
| PER-01 | 完成一组组织变更后重启服务与数据库 | 公司、员工、部门、岗位、任职、历史、审计、版本一致保留 |
| PER-02 | 重启后继续使用同一 `Idempotency-Key` 重试 | 仍返回首次结果（记录未丢失） |
| PER-03 | 并发事务中强制断开其中一个连接 | 其未提交变更全部回滚；公司行锁释放 |
| PER-04 | 迁移脚本在空库和已有库上分别执行 | 空库成功；已有库使用迁移版本管理，不重复建表 |

## 10. 交付前检查

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`
- 数据库集成测试在真实测试 PostgreSQL 上执行，不得静默跳过。
- 本清单中标记 **[RACE]** 的用例必须实际使用多连接并发执行。

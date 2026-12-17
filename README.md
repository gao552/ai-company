# AI Company — Stage 1

第一阶段“公司内核”的 Rust 实现。一个实例只管理一家公司，由一位人类所有者管理多名 AI 员工。已完成 T01 工程骨架、T02 领域层、T03 数据库迁移与仓储、T04 组织管理、T05 员工任职服务、T06 汇报关系与继任、T07 本地管理 API、T07.1 人工审批和 T08 组织查询与端到端验收。

设计依据见 [第一阶段设计文档](docs/ai_company_framework_v0.2.md)。

首次使用请看 [T09 验收指南](docs/stage1_acceptance.md)，包含从空库创建公司、招聘首位员工、验证幂等与审计的 PowerShell 示例，以及已知限制。

## 当前已实现

- Cargo workspace：`domain` / `application` / `persistence` / `api` / `apps/server`
- T01：
  - 环境变量配置（支持 `.env`）
  - Tracing 日志
  - PostgreSQL 连接池（SQLx）
  - 启动时可选执行迁移，详见[迁移说明](migrations/README.md)
  - `GET /health`，返回数据库连通状态
  - Ctrl+C 优雅退出
- T02：
  - ID newtype：`HumanId`、`CompanyId`、`AgentId`、`DepartmentId`、`PositionId`、`EmploymentId`
  - 实体：`Agent`、`Company`、`Department`、`Position`、`Employment`
  - 状态：`EntityStatus`、`EmploymentStatus`
  - 领域错误与任职状态转换：`Active ↔ Suspended`，`Active/Suspended → Ended`，`Ended` 不可恢复
  - 纯领域单元测试
- T03
  - SQLx 迁移创建 13 张业务表及对应约束、索引和审计保护触发器
  - 公司、部门、岗位、员工、任职的新增、按 ID 查询和版本化更新，公司按单例读取
  - 组织事务、公司行锁和审计追加，支持提交和回滚
- T04
  - 人类所有者初始化公司和唯一根部门，查询公司资料
  - 创建、修改、移动、查询及归档部门，查询当前部门树
  - 创建、修改、查询及归档公司级岗位，维护职责列表
  - 每次成功变更与审计在同一事务中提交
- T05
  - 招聘、档案查询与修改、调岗晋升、停用恢复、离职和重新入职
  - 员工与任职历史分页筛选，保留离职档案及历史记录
- T06
  - 查询上级、直属下属、汇报链与根负责人，任免部门负责人
  - 批量调整汇报关系，校验连通性与循环引用
  - 管理者离职、停用或调岗时在同一事务内完成继任，支持根负责人更换
- T07
  - 人类所有者本地令牌、权限校验、请求幂等与版本冲突处理
  - 公司、部门、岗位、员工、任职、汇报和审计 REST API

- T07.1
  - [人工审批](docs/approvals.md)，支持制度配置、逐步确认、驳回、撤回和执行
- T08
  - 公司概览、部门和汇报关系聚合、示例公司与[端到端测试](tests/e2e.py)

- T09
  - [复现步骤、测试索引与已知限制](docs/stage1_acceptance.md)

## 环境要求

- Rust stable
- PostgreSQL 16+
- Windows 使用 GNU 工具链时，请安装 MinGW-w64 并将 gcc 加入 PATH。若链接器无法处理中文路径，可将 `CARGO_TARGET_DIR` 指向纯 ASCII 路径。

## 快速开始

1. 启动 PostgreSQL，用管理员连接 psql，在新环境中创建开发账号和数据库。按提示输入开发密码。已有对应账号和数据库时可跳过。

   ```sql
   CREATE ROLE ai_company LOGIN;
   \password ai_company
   CREATE DATABASE ai_company OWNER ai_company;
   ```

2. 在工作区根目录准备本地配置。已有 `.env` 时保留原文件。

   ```powershell
   if (!(Test-Path .env)) { Copy-Item .env.example .env }
   ```

   将 `.env` 中的 `REPLACE_WITH_PASSWORD` 替换为开发账号密码，特殊字符需按 URL 百分号编码。使用已有数据库时同步调整用户名、地址、端口和库名。不要提交真实凭据。

3. 在工作区根目录启动服务。

   ```powershell
   cargo run -p ai-company-server
   ```

4. 在另一个终端检查数据库连通性。

   ```powershell
   Invoke-RestMethod http://127.0.0.1:8080/health
   ```

   正常返回 `{"status":"ok","database":"up"}`。启动时数据库连接或迁移失败会导致进程退出，HTTP 端口不会监听。启动后若探测失败，接口返回 HTTP 503 和 `{"status":"degraded","database":"down"}`。

## 本地管理台

启动服务后打开 [本地管理台](http://127.0.0.1:8080/)，输入下文 `seed-demo` 或 `init-owner` 签发的所有者令牌。页面随 Rust 服务一起编译，无需单独安装前端依赖。令牌仅保存在当前页面内存中，退出或刷新页面后需要重新登录。

- 新公司先初始化公司和根部门，再进入「岗位管理」新建岗位，招聘首位员工担任根负责人。
- 在「公司概览」切换部门和汇报视图，点击员工查看档案。「员工名册」支持按姓名、岗位或部门搜索。
- 创建部门、创建岗位和招聘沿用现有审批制度。强制审批时填写申请理由，在「审批中心」完成各步审批后点击「执行」生效。可在「操作记录」查看审计详情。
- 调岗、离职、审批制度配置等操作仍使用管理 API。

## 示例公司与组织查询

示例和正式公司使用不同数据库。先按照快速开始配置开发角色。使用 psql 创建空的专用库 `CREATE DATABASE ai_company_demo OWNER ai_company;`。启动示例前将当前终端的 `DATABASE_URL` 设为该库的连接串。不要提前运行 `init-owner`。

```powershell
# 在专用演示终端中运行，替换示例密码
$env:DATABASE_URL = 'postgres://ai_company:REPLACE_WITH_PASSWORD@127.0.0.1:5432/ai_company_demo'
$demoToken = cargo run -q -p ai-company-server -- seed-demo
```

首次成功时，命令将 90 天管理令牌写入标准输出。妥善保管 `$demoToken`。数据库名必须以 `_demo` 结尾。已有公司时命令直接跳过，无新令牌输出，不要用空结果覆盖已保存的令牌。已有人员等业务数据但没有公司的库会拒绝初始化。数据和凭证在同一事务中创建，失败可修复后重试。演示库丢失令牌时可在该库运行 `rotate-token`。

在第二个终端中将 `DATABASE_URL` 设为同一个演示库，运行 `cargo run -p ai-company-server`。回到第一个终端查询：

```powershell
$auth = @{ Authorization = "Bearer $demoToken" }
Invoke-RestMethod http://127.0.0.1:8080/v1/company/overview -Headers $auth
Invoke-RestMethod http://127.0.0.1:8080/v1/org-chart -Headers $auth | ConvertTo-Json -Depth 20
```

星辰科技包含管理层、研发部、产品部、美术部和质量部，共 11 个岗位、11 名员工。林远为根负责人。招聘需要审批，调岗可选审批。行业与员工资料均在 [CLI 示例](apps/server/src/demo.rs) 内定义。

- `GET /v1/company/overview` 统计未归档部门和岗位。employee_count 为在职加停用人数，ended_employments 为已结束的任职记录数，pending_approvals 为待审批申请数。
- `GET /v1/org-chart` 保留原有 department_tree、root_leader_id 和 employments 字段。部门节点的 member_employment_ids 包含本部门未结束任职，active_count 只计本部门在职员工。agents 返回当前员工档案，positions 返回未归档岗位。direct_reports 按直属上级的任职 ID 映射到下属任职 ID，独立于部门层级。

## 本地管理 API

首次在工作区根目录执行以下命令，使用与服务相同的数据库。首次签发只允许执行一次。命令将令牌写到标准输出，下面的 PowerShell 示例将它接收到变量，避免展示明文。请安全保管，勿放入项目、请求 URL 或日志。已有关联所有者的公司升级后直接使用 `rotate-token`。

```powershell
$token = cargo run -q -p ai-company-server -- init-owner "所有者"
$base = 'http://127.0.0.1:8080/v1'
$auth = @{ Authorization = "Bearer $token" }
$headers = $auth.Clone()
$headers['Idempotency-Key'] = [guid]::NewGuid().ToString()
$body = @{ name = '示例公司'; root_name = '管理层' } | ConvertTo-Json
Invoke-RestMethod "$base/company" -Method Post -Headers $headers -ContentType 'application/json; charset=utf-8' -Body $body
Invoke-RestMethod "$base/company" -Headers $auth
```

本机管理令牌有效期 90 天。`cargo run -q -p ai-company-server -- revoke-token` 吊销当前令牌。`$token = cargo run -q -p ai-company-server -- rotate-token` 轮换或补发，成功后重新构造请求头。只有拥有管理数据库访问权限的本地操作者应执行这些命令。

- 仅监听回环地址。`/health` 无需认证，所有 `/v1` 路由仅允许启用的人类所有者，暂不签发 AI 员工凭证。
- 每次新增操作使用新的 `Idempotency-Key`（1 至 200 个字符）。重试保持方法、路径、查询串、请求体字节和版本不变，重放首次成功响应。复用相同键提交不同请求返回 409。
- PATCH、PUT 及归档、停用、恢复、结束和交接操作传入 `If-Match: "1"`，数字使用当前资源版本。缺少版本返回 428，过期返回 412。批量改上级在每项传版本。
- 错误响应包含 `error.code` 和 `error.request_id`。响应头 `X-Request-Id` 标识本次请求。成功写入可通过审计中的请求 ID 追踪，重试不会新增审计。
- [基础路由清单](docs/ai_company_framework_v0.2.md#11-第一阶段-api) 与[接口测试示例](crates/persistence/tests/postgres/api.rs)。员工、任职、审计查询支持 `limit`（默认 50，最多 200）和 `offset`（默认 0）。

招聘请求使用 `POST /v1/agents`，首位员工的上级为空。重新入职使用 `POST /v1/employments`，提交 `agent_id` 和相同结构的 `assignment`。

```json
{
  "name": "林远",
  "biography": "产品研发与管理",
  "personality": "冷静",
  "assignment": {
    "department_id": "根部门 UUID",
    "position_id": "岗位 UUID",
    "manager_employment_id": null
  }
}
```

| 方法及路径 | 输入 |
|---|---|
| GET `/v1/employments/{id}/reporting-chain` | 从直属上级到根负责人 |
| GET `/v1/employments/{id}/direct-reports` | 未结束的直属下属 |
| POST `/v1/employments/reassign-reports` | 数组，每项含 `employment_id`、`version`、`manager_employment_id` |
| POST `/v1/employments/{id}/handover` | 原任职版本放入 If-Match，正文含 `successor_id`、`successor_version`、`departure`。可选 `successor_position_id`，兼任部门负责人时须给出 `department_version`。离任方式为 `"end"`、`"suspend"` 或 `{"transfer":{...}}`，transfer 的值采用 assignment 结构 |

## 组织管理服务

[OrganizationService](crates/application/src/organization/mod.rs) 是 Rust 应用层入口。调用方从可信身份上下文传入已存在且启用的人类 ID。初始化时指定公司名称、描述和根部门名称，之后仅所有者可管理组织。HTTP 管理请求在通过身份校验后进入同一应用服务。

`create_department` 必须指定父部门。`update_department` 接收更新后的名称、描述和父部门 ID，只有根部门的父部门可以为空。部门树只显示未归档部门，部门和岗位列表包含归档记录。修改与归档均需传入当前版本。未归档子部门或未结束任职会阻止部门归档，未结束任职也会阻止岗位归档。

[组织服务集成测试](crates/persistence/tests/postgres/organization.rs) 包含初始化、调整部门层级和维护岗位的调用示例。

## 员工与任职

[员工服务](crates/application/src/organization/employees.rs) 复用 `OrganizationService` 的所有者校验与事务。首次招聘在根部门创建无上级的有效任职。其他员工需要指定有效上级的任职 ID。岗位名称不决定权限。调岗或晋升通过 `reassign` 提交完整的部门、岗位和上级信息。单人变更若会留下失效的负责人或汇报关系，必须先调整关系或使用交接服务。

`employee` 返回档案和当前未结束任职。离职后保留只读档案，重新入职复用身份。`employees` 默认包含离职员工，按当前任职或离职前最后一次任职筛选，每人只出现一次。`employment_history` 则对历次任职逐条筛选。两者都支持按员工、部门、岗位和状态过滤，使用 `Page { offset, limit }` 分页。[集成测试](crates/persistence/tests/postgres/employees.rs) 包含完整调用示例。

## 汇报关系与继任

[汇报服务](crates/application/src/organization/reporting.rs) 使用任职 ID。`reporting_chain` 从直属上级返回到根负责人，不含本人。`direct_reports` 包含停用的下属，不含离职记录。部门负责人由 `set_department_leader` 单独任命或清除，不改变汇报链。`reassign_reports` 接收每个下属的任职 ID、版本和新上级，按整批最终状态检查汇报环与连通性。

[交接服务](crates/application/src/organization/succession.rs) 的 `handover` 需要原管理者和继任者的任职 ID 与版本。继任者必须在职，接替原管理者的部门和上级，默认保留自己的岗位，也可以指定新岗位。跨部门接任前必须先交接继任者原有的部门负责人职责。原管理者若兼任部门负责人，还需传入部门版本。原管理者可以离职、停用或调往明确指定的新任职位置。

交接以获得公司锁时的未结束直属下属为准，包含停用人员，排除继任者本人。根负责人交接会先释放旧根再任命新根。批量调整和继任各写一条汇总审计，包含变更前后的记录，任一步失败则整体回滚。数据库配置了锁超时时，锁等待失败返回 `StoreError::LockUnavailable`。见[真实数据库测试](crates/persistence/tests/postgres/reporting.rs)。

## 任职与持久化

入职和重新入职使用 `Employment::new` 生成新任职 ID。通过 `snapshot()` 只读访问当前记录，仓储读取已有记录时使用 `Employment::restore` 校验快照。离职后不能恢复任职或修改上级。部门写入前调用 `Department::validate` 检查自身引用。

版本使用与 PostgreSQL `integer` 对应的 `i32`，从 1 开始。T03 仓储负责在同一次更新中匹配旧版本、递增版本并刷新 `updated_at`，返回写入后的记录。领域操作不提前递增版本。

## 环境变量

| 变量 | 必填 | 默认值 | 说明 |
|---|---|---|---|
| `HOST` | 否 | `127.0.0.1` | 仅支持回环地址 |
| `PORT` | 否 | `8080` | 监听端口 |
| `DATABASE_URL` | 是 | — | PostgreSQL 连接串，不要提交真实凭据 |
| `DATABASE_MAX_CONNECTIONS` | 否 | `10` | 连接池上限，必须 ≥ 1 |
| `RUN_MIGRATIONS` | 否 | `true` | 启动时是否执行 `MIGRATIONS_DIR` 下的迁移 |
| `MIGRATIONS_DIR` | 否 | `./migrations` | 迁移目录 |
| `RUST_LOG` | 否 | `info` | tracing 过滤规则 |

## 端到端验收

在仓库根目录执行 `python -X utf8 tests/e2e.py`。需要 Python 3.9+、Rust 和 PATH 中的 PostgreSQL 16+ 工具（initdb、pg_ctl、psql、createdb）。使用可运行 initdb 的普通本地账号。测试会构建服务，在临时目录创建独立 PostgreSQL 实例，通过本机 HTTP 运行验收，结束后关闭实例并清理目录。无需配置 TEST_DATABASE_URL。示例库使用星辰科技，空库建司用例按设计文档创建星屿游戏工作室。

## 验证命令

使用单独的 PostgreSQL 16+ 测试库。用 psql 执行 `CREATE DATABASE ai_company_test OWNER ai_company;` 后，在运行测试的终端设置下方连接串并替换密码。测试角色需要建 schema 的权限。每个数据库测试在独立的随机 schema 中迁移和验证，结束后清理。未配置 `TEST_DATABASE_URL` 或数据库连接失败时测试会报错。

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
$env:TEST_DATABASE_URL = 'postgres://ai_company:REPLACE_WITH_PASSWORD@127.0.0.1:5432/ai_company_test'
cargo test --workspace
```

服务启动与数据库连通的冒烟验证需要真实 PostgreSQL：

```powershell
cargo run -p ai-company-server
# 另一个终端
Invoke-RestMethod http://127.0.0.1:8080/health
```

## 结构

```text
apps/server                 # 组合根：配置、启动、优雅退出
crates/domain               # 纯领域模型，不依赖 axum/sqlx
crates/application          # 组织管理服务、健康检查、仓储和事务接口
crates/persistence          # SQLx/PostgreSQL 实现
crates/api                  # HTTP 路由与传输层
migrations                  # 第一阶段 SQLx 迁移
```

依赖方向：`api → application → domain`；`persistence` 实现 `application` 端口；`apps/server` 负责装配。

## 第一阶段边界

本阶段只做组织内核与身份/任职模型，不接入 LLM、记忆、通信、会议、任务调度或运行时。当前代码也不会自行创建公司或员工。

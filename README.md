# AI Company — Stage 1

第一阶段“公司内核”的 Rust 实现。一个实例只管理一家公司，由一位人类所有者管理多名 AI 员工。已完成 T01 工程骨架、T02 领域层、T03 数据库迁移与仓储、T04 组织管理、T05 员工任职服务和 T06 汇报关系与继任。

设计依据见 [第一阶段设计文档](docs/ai_company_framework_v0.2.md)。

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
  - SQLx 迁移创建 9 张业务表及对应约束、索引和审计保护触发器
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
- 应用端口：`HealthProbe`
- API 路由及 `HealthProbe` 成功/失败关系测试

`HumanPrincipal` 和 `AuditRecord` 的领域类型将在 T07（认证、审计与 REST API）实现，不提前造空壳。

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

## 组织管理服务

[OrganizationService](crates/application/src/organization/mod.rs) 是 Rust 应用层入口。调用方从可信身份上下文传入已存在且启用的人类 ID。初始化时指定公司名称、描述和根部门名称，之后仅所有者可管理组织。当前 HTTP 服务仅提供 `/health`，认证及管理接口在 T07 接入。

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
| `HOST` | 否 | `127.0.0.1` | 监听地址 |
| `PORT` | 否 | `8080` | 监听端口 |
| `DATABASE_URL` | 是 | — | PostgreSQL 连接串，不要提交真实凭据 |
| `DATABASE_MAX_CONNECTIONS` | 否 | `10` | 连接池上限，必须 ≥ 1 |
| `RUN_MIGRATIONS` | 否 | `true` | 启动时是否执行 `MIGRATIONS_DIR` 下的迁移 |
| `MIGRATIONS_DIR` | 否 | `./migrations` | 迁移目录 |
| `RUST_LOG` | 否 | `info` | tracing 过滤规则 |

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

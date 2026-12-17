# 第一阶段验收指南

目标是从空库建立一家有员工、部门和审批制度的公司，验证变更可追溯、重启后保留。无需模型、GPU 或外部服务。请在仓库根目录运行命令。

## 自动验收

准备 Rust stable、PostgreSQL 16+ 和 Python 3.9+，确认 `initdb`、`pg_ctl`、`psql`、`createdb` 在 PATH 中。Windows GNU 工具链还需要 gcc。路径含中文且链接失败时可将 `CARGO_TARGET_DIR` 指向纯英文目录。首次构建需要 Cargo 依赖源或本地缓存。

1. 运行 `python -X utf8 tests/e2e.py`。测试自己构建服务、创建临时 PostgreSQL 实例和随机本机端口。期望 7 个场景全部通过并显示 OK。普通用户需要有权限运行 initdb。测试结束后临时数据会清理。
2. 按 [README 的验证命令](../README.md#验证命令) 准备独立测试库，运行格式检查、Clippy 和工作区测试。只有此步骤需要 TEST_DATABASE_URL。数据库不可用或权限不足会失败。
3. 需要手工检查时选择下方空库流程或 [星辰科技演示库](../README.md#示例公司与组织查询)。两条路径分别使用独立的数据库。

| 验收内容 | 对应测试 |
|---|---|
| 只允许一家公司、根部门唯一、管理权限、审计失败回滚 | [组织测试](../crates/persistence/tests/postgres/organization.rs) |
| 重新入职、身份连续性、版本冲突和历史 | [员工测试](../crates/persistence/tests/postgres/employees.rs) |
| 上下级循环、继任、并发调整、锁等待 | [汇报关系测试](../crates/persistence/tests/postgres/reporting.rs) |
| 令牌、重放、越权、审批与执行 | [接口测试](../crates/persistence/tests/postgres/api.rs) 和 [审批测试](../crates/persistence/tests/postgres/approval.rs) |
| 演示库保护、服务及数据库重启、审批与组织联动 | [端到端测试](../tests/e2e.py) |

## 手工验收：从空库到首位员工

先按 [快速开始](../README.md#快速开始) 配置新开发库，在一个终端启动服务并确认 /health 显示数据库在线。在另一个终端执行下面的 PowerShell 7 示例。它会创建所有者、公司、岗位和首位员工，只在全新开发库执行一次。令牌只签发一次，请妥善保存。

```powershell
$ErrorActionPreference = 'Stop'
$token = cargo run --locked -q -p ai-company-server -- init-owner '所有者'
if ($LASTEXITCODE -ne 0 -or !$token) { throw '所有者初始化失败，请检查是否已初始化' }
$base = 'http://127.0.0.1:8080/v1'
$auth = @{ Authorization = "Bearer $token" }
$run = [guid]::NewGuid().ToString()
function New-StageOneRecord($Route, $Data, $Key) {
    $headers = $auth.Clone()
    $headers['Idempotency-Key'] = $Key
    $body = ConvertTo-Json -InputObject $Data -Depth 6 -Compress
    Invoke-RestMethod "$base/$Route" -Method Post -Headers $headers -ContentType 'application/json; charset=utf-8' -Body $body
}
$company = New-StageOneRecord 'company' @{ name = '示例公司'; root_name = '管理层' } "$run-company"
$role = New-StageOneRecord 'positions' @{ title = '总经理'; responsibilities = @('协调部门') } "$run-role"
$hire = @{ name = '林远'; assignment = @{
    department_id = $company.root_department.id
    position_id = $role.id
    manager_employment_id = $null
} }
$first = New-StageOneRecord 'agents' $hire "$run-hire"
$again = New-StageOneRecord 'agents' $hire "$run-hire"
$chart = Invoke-RestMethod "$base/org-chart" -Headers $auth
$records = Invoke-RestMethod "$base/audit-records" -Headers $auth
if ($first.current.id -ne $again.current.id -or $chart.root_leader_id -ne $first.current.id -or $chart.agents.Count -ne 1 -or $records.Count -ne 3) { throw '身份、汇报关系或审计数量异常' }
Invoke-RestMethod "$base/company/overview" -Headers $auth
```

期望 1 个部门、1 个岗位、1 名在职员工，根负责人为林远。重复招聘请求使用同一幂等键和同一正文，只产生一次招聘审计。下一步可使用[审批示例](approvals.md)验证制度配置和独立执行。

## 已知限制与故障定位

- 单人、单公司、本机回环访问。令牌有效期 90 天，遗失时使用 rotate-token，旧令牌立即失效。不要把服务直接映射到公网。只有人类所有者能管理，审批的多个节点由同一人确认。
- 员工当前是持久化身份和任职记录。尚无模型推理、私有记忆内容、通信、会议或自主工作。组织图不展示离职员工，历史通过员工和任职接口查询。
- 审批通过与实际执行分开。执行返回 HTTP 200 时还要查看 status，failed 表示业务没有成功。重试前读取最新版本。幂等记录未自动清理，长期使用需注意数据库容量。
- 401 检查令牌，403 检查所有者和启用状态，409 查看 error.code，412 重新读取实体并核对变更，428 补齐 If-Match。不要用新幂等键盲目重试结果不明的写请求。
- 启动时连接或迁移失败会退出。核对库名、密码 URL 编码、权限及 migrations 目录。正式结构以 [SQLx 迁移](../migrations/README.md) 为准，勿再手工执行参考 DDL。已有数据升级前请备份。
- 端到端验证覆盖本机开发环境，不代表生产可用性、跨平台安装或压力测试结论。

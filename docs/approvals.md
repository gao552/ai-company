# T07.1 人工审批

在[初始化所有者和公司](../README.md#本地管理-api)后使用。第一阶段只有启用的人类公司所有者能使用管理接口。申请人和各步骤的审批人都是该所有者。多步表示同一个人的分步确认，不提供多人会签、员工登录或自动审批。

## 制度

每个操作最多一份制度。没有制度时所有者可以直接管理，不能提交该类型申请。配置 `required: false` 后可以自行选择是否走审批。配置 `true` 后对应的直接操作会返回 409 `APPROVAL_REQUIRED` 并回滚。制度只能由所有者修改，修改后新申请使用新版本，已有申请保留原始内容和节点。审批通过不会自动执行业务。

批量调整会检查调岗限制。直接交接还会检查调岗、批量调整以及实际涉及的负责人变更和停用或离职限制。若这些限制阻止直接操作，请先为整项批量调整或交接配置制度并提交完整申请。审批对象为整个复合操作。

## 示例

沿用 README 中的 PowerShell 变量 `$base` 和 `$auth`。示例配置一份强制审批制度并新增岗位。每次独立写入使用新幂等键，网络重试时复用原键、版本和正文。

```powershell
function Invoke-ApprovalPost($Path, $Data, $Version, $Key) {
    $headers = $auth.Clone()
    $headers['Idempotency-Key'] = $Key
    if ($Version) { $headers['If-Match'] = [string]$Version }
    $body = ConvertTo-Json -InputObject $Data -Depth 10 -Compress
    Invoke-RestMethod "$base/$Path" -Method Post -Headers $headers -ContentType 'application/json; charset=utf-8' -Body $body
}

$run = [guid]::NewGuid().ToString()
$policy = Invoke-ApprovalPost 'approval-policies' @{
    action = 'position.created'
    name = '新增岗位'
    required = $true
    steps = @('所有者确认')
} $null "$run-policy"

$app = Invoke-ApprovalPost 'approvals' @{
    title = '新增研发岗位'
    reason = '需要开发人员'
    action = $policy.action
    payload = @{ title = '工程师'; responsibilities = @('开发','测试') }
} $null "$run-submit"

$approved = Invoke-ApprovalPost "approvals/$($app.id)/approve" @{ comment = '同意' } $app.version "$run-approve"
$done = Invoke-ApprovalPost "approvals/$($app.id)/execute" @{} $approved.version "$run-execute"
$done | Select-Object status, version, result
```

## 接口

路径前缀为 `/v1`。写入需要 `Idempotency-Key`，修改制度和处理申请需要 `If-Match`。版本取最新响应中的 `version`。

| 方法与路径 | 说明 |
|---|---|
| GET、POST /approval-policies | 列出或创建制度。steps 是按顺序处理的非空节点名称数组 |
| PUT /approval-policies/{action} | 更新 name、required 和 steps |
| POST /approvals | 提交 action、title、reason 和 payload。身份从认证上下文获取 |
| GET /approvals | 按 status、offset、limit 查询，如 `?status=pending` |
| GET /approvals/{id} | 查看申请、制度快照、各节点、事件和结果 |
| POST /approvals/{id}/approve | 通过当前节点，最后一步通过后变为 approved |
| POST /approvals/{id}/reject | 驳回待审申请 |
| POST /approvals/{id}/withdraw | 申请人撤回待审申请 |
| POST /approvals/{id}/cancel | 所有者取消待审申请 |
| POST /approvals/{id}/execute | 对 approved 或 failed 执行一次，正文为空或 `{}` |

审批、驳回、撤回和取消提交 `{"comment":"意见"}` 或 `{}`。申请不可改写。目标实体的版本放在 payload 中，和 HTTP 头里的申请版本分开。

执行会再次检查组织状态、任职和版本。执行开始和结束各追加一条事件，版本增加两次。业务失败时回滚保存点内的业务与审计，HTTP 200 的申请状态为 `failed`，原因在 result 和事件中。使用最新版本和新幂等键可重试。若目标版本已过期或需修改内容，应重新提交申请。基础设施错误会回滚整次请求。成功后状态为 `executed`，重复提交原请求仅重放，其他重复执行被拒绝。

## 操作与 payload 字段

以下修改操作的 id 和 version 指目标记录。更新类申请使用完整字段。assignment 包含 department_id、position_id 和 manager_employment_id，无上级时后者为 null。

| action | 字段 |
|---|---|
| agent.hired | name、biography、personality、assignment |
| agent.updated | id、version、name、biography、personality |
| employment.rehired | agent_id、assignment |
| employment.reassigned | id、version、assignment |
| employment.suspended、employment.resumed、employment.ended | id、version |
| employment.handover | id、version、successor_id、successor_version、可选 successor_position_id、兼任负责人时的 department_version、departure（格式见 README） |
| company.reports_reassigned | changes 数组，每项含 employment_id、version、manager_employment_id |
| department.created | parent_id、name、description |
| department.updated | id、version、parent_id、name、description |
| department.archived、position.archived | id、version |
| department.leader_changed | id、version、leader_employment_id（null 表示清除） |
| position.created | title、responsibilities 字符串数组 |
| position.updated | id、version、title、responsibilities 字符串数组 |

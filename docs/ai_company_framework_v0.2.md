# AI Company Framework：总体架构与第一阶段开发方案

> 版本：v0.2 · 状态：架构设计草案（评审修订）<br>
> 开发语言：Rust<br>
> 本文目的：明确整个公司框架的边界，并作为第一阶段的开发与验收依据。
>
> 当前范围为单人、单公司。一个实例由一位人类所有者管理多名 AI 员工。员工身份独立于任职，调岗和重新入职保留 `AgentId`。
>
> 配套文件（同目录）：[`stage1_schema.sql`](./stage1_schema.sql)、[`stage1_invariant_tests.md`](./stage1_invariant_tests.md)。

## 1. 项目定位

构建一个与具体业务无关、以员工身份为中心的 AI 公司运行框架。框架提供组织关系、私有记忆、信息传递、会议、任务、权限和运行时等基础机制，由具有独立身份的 Agent 在这些机制下自主组织工作，而非由框架预先规定业务流程。

未来可以在同一框架上建立游戏公司、软件公司、小说工作室或科研机构。游戏引擎、资产生产工具等均属于业务层，不属于公司内核。

### 1.1 已确定的设计原则

- **身份持久化**：员工拥有稳定的 `AgentId`，独立于模型调用和任务生命周期。
- **身份与岗位分离**：调岗、晋升、更换上级或更换模型，不改变员工 ID，不清除其个人记忆。任职记录保存部门、岗位和上级。
- **记忆完全私有**：员工之间不存在共享记忆、直接记忆读取、记忆复制或自动同步机制，包括 CEO 在内的其他员工也无权直接读取个人记忆。记忆归员工本人，以 `AgentId` 标识；调岗、离职或重新入职不清除个人记忆。
- **信息通过业务渠道传播**：公司制度、目标、技术规范、项目资料、会议纪要等是独立的业务信息和文档；员工按权限获取，并自行形成个人记忆。
- **有限信息视野**：员工只知道其身份、授权范围内可获取的信息，以及实际收到或主动查阅的信息；不能自动获得全公司的上下文。
- **主动沟通和会议**：员工可以主动发消息、请求协助、发起会议、提出意见、同步进展、协调任务和组织验收。
- **职责和决策权分离**：员工能够提出行为，但实际执行由框架验证其权限。系统权限按员工当前有效任职的部门与岗位解析，不挂在 Agent 个人身上；会议主持人不必然拥有业务决策权。
- **模型与员工解耦**：LLM 是员工的推理引擎，不是员工身份本身。
- **可审计的组织行为**：任务、会议、消息、决策、交付和组织变更均具有责任主体与持久化记录。

## 2. 整体架构流程图

以下 Mermaid 图描述目标架构，并非要求第一阶段一次性实现所有模块。

```mermaid
flowchart TD
    H[人类所有者 / 管理端] --> API[API / CLI / Web UI]
    API --> K[Company Kernel 公司内核]

    subgraph ORG[组织基础层]
        I[Identity 员工身份]
        O[Organization 公司 / 部门 / 岗位 / 汇报关系]
        P[Permission 权限与决策规则]
    end
    K --> I
    K --> O
    K --> P

    subgraph BIZ[公司业务机制]
        D[Document 制度 / 目标 / 项目文档]
        C[Communication 消息 / 通知 / 汇报]
        M[Meeting 主动会议 / 讨论 / 决议]
        T[Task 任务 / 交付 / 状态]
        A[Approval 审批 / 质量验收]
        CAL[Calendar 工作安排 / 会议日程]
    end
    K --> BIZ
    P -. 权限校验 .-> BIZ
    M --> T
    M --> D
    M --> CAL
    A --> T

    BIZ --> E[持久化业务事件队列]
    E --> S[Scheduler 唤醒 / 并发 / 恢复]
    S --> R[Agent Runtime 员工运行时]
    I --> R
    O --> R
    P --> R

    subgraph PRIVATE[独立员工认知域]
        CTX[Context Builder 受限上下文]
        MEM[Memory 仅当前员工私有记忆]
        LLM[LLM Provider 推理]
        ACT[Action 决策与行动提案]
        CTX --> LLM --> ACT
        MEM --> CTX
        CTX -. 经授权写入 .-> MEM
    end
    R --> CTX
    BIZ -. 仅已送达或按权限主动获取的信息 .-> CTX
    ACT --> G[Action Gateway 身份绑定 / 权限 / 参数校验]
    P --> G
    G --> BIZ
    G --> TOOL[Tool Runtime 沙箱 / Git / 文件 / 行业工具]
    G --> K
    G -. 仅本人记忆操作 .-> MEM
    TOOL --> E
    G --> AUDIT[Audit 操作记录]

    DB[(PostgreSQL)]
    FS[(文件及交付物存储)]
    K --> DB
    BIZ --> DB
    MEM --> DB
    E --> DB
    AUDIT --> DB
    D --> FS
    TOOL --> FS
```

模块之间的核心关系：

| 层级 | 职责 |
|---|---|
| 公司内核 | 员工身份、组织结构、岗位职责、权限等权威状态 |
| 业务机制 | 公司成员之间可观察的业务活动，包括沟通、会议、文档、任务和验收 |
| 员工认知域 | 每个员工独立的记忆、上下文和推理；不设共享记忆池 |
| 调度与运行时 | 按事件或计划唤醒员工、调用模型、执行行动、恢复工作 |
| 行动网关 | 从可信运行时获得行动主体，检查权限后调用服务，不信任模型自报的身份 |
| 基础设施 | 持久化、审计、模型接口和执行沙箱 |

信息投递边界：业务事件队列只负责持久化和调度，向员工投递的内容必须是收件人可见或已授权读取的信息。事件队列、日志和工具都不能成为绕过“有限信息视野”的共享上下文通道。

## 3. 公司如何运行

### 3.1 员工自主工作的闭环

```mermaid
flowchart TD
    E[收到事件或到达计划时间] --> W[唤醒指定员工]
    W --> C[加载身份 / 岗位 / 本人私有记忆]
    C --> O[获得已送达信息与当前工作状态]
    O --> L[独立推理并选择行动]
    L --> V{框架校验行动权限}
    V -->|拒绝| F[返回拒绝原因]
    V -->|允许| A[执行行动]
    A --> R[观察真实执行结果]
    F --> R
    R --> M[按需形成或修正本人记忆]
    M --> N{是否仍有必要继续工作}
    N -->|是且未超出执行限制| L
    N -->|否或达到限制| I[保存状态并休眠]
    I --> E
```

一个员工可以发起任务、发消息、主动组织会议、申请审批、读取授权文档或调用业务工具。具体行为必须受其岗位权限约束。框架不要求员工持续推理，也不假定所有员工能够无限制地执行任务。

### 3.2 主动会议与跨部门协作

```mermaid
flowchart TD
    A[员工发现需要多人协调的问题] --> B{普通消息是否足够}
    B -->|足够| C[发送消息 / 等待回应]
    B -->|不足| D[提出会议请求：议题 / 参会人 / 预期结果]
    D --> E[会议引擎校验权限并发送邀请]
    E --> F[参会人员分别准备资料]
    F --> G[主持人开启议题]
    G --> H[员工独立判断是否发言]
    H --> I[汇报 / 提问 / 反驳 / 提议]
    I --> J{能否形成决议}
    J -->|继续且在限制内| H
    J -->|形成决议| K[有权限的负责人确认决议]
    J -->|超限或不能解决| L[记录分歧 / 延期 / 升级]
    K --> M[生成正式纪要及后续行动项]
    L --> M
    M --> N[按权限分配任务或安排后续会议]
    M --> P[参会员工分别更新自己的记忆]
```

会议记录是业务信息，而非共享记忆。未参会的员工不会自动获得会议内容；只能通过授权的纪要、通知或其他员工的传达获取信息。会议可以用于部门工作同步、任务分配、技术评审、跨部门协调、质量验收和复盘。具体发言调度算法与会议结束条件留待会议阶段设计。

## 4. 开发路线与依赖关系

```mermaid
flowchart TD
    S1[阶段 1：员工身份与组织内核]
    S2[阶段 2：私有记忆与公共文档]
    S3[阶段 3：消息通信与持久化事件]
    S4[阶段 4：员工运行时 / 模型接口 / 行动网关]
    S5[阶段 5：任务 / 会议 / 日程 / 决议]
    S6[阶段 6：交付 / 审批 / 质量验收 / 工具沙箱]
    S7[阶段 7：长期运行 / 员工成长 / 组织调整]
    S8[阶段 8：接入游戏公司等实际业务]
    S1 --> S2
    S1 --> S3
    S2 --> S4
    S3 --> S4
    S4 --> S5 --> S6 --> S7 --> S8
```

| 阶段 | 主要产出 | 验收目标 |
|---|---|---|
| 1 | Company、Agent、Department、Position、Employment、基础授权和审计 | 不使用 LLM 也能创建与管理一家持久化的公司 |
| 2 | 独立 Memory 与 Document 服务 | 员工只能访问本人记忆，公共文档按权限读取 |
| 3 | 消息、收件箱、持久化事件 | 员工之间可定向通信，事件在服务重启后不丢失 |
| 4 | Runtime、模型适配器、上下文构建、行动执行 | 员工基于收到的信息自主发起合法行动 |
| 5 | Task、Meeting、Calendar、决议 | 员工能主动开会、协调工作并形成可追溯任务 |
| 6 | 交付物、验收、审批、工具沙箱 | 工作成果可独立验证，拒收后能进入整改流程 |
| 7 | 可靠调度、恢复、预算、绩效和经验积累机制 | 公司能够在约束下长期运行 |
| 8 | 游戏研发等业务工具与岗位模板 | 业务由公司员工组织完成，不侵入通用公司内核 |

阶段 2、3 在阶段 1 完成后可以并行开发。路线图不是硬编码的公司业务流程，而是框架自身的建设顺序。

---

# 第一阶段：Identity & Organization Kernel

## 5. 第一阶段到底要做什么

**首先实现员工持久化身份与组织关系模块。** 在这一阶段，Agent 是数据库中的员工实体，而不是已经接入 LLM 的智能体。

先建立一家公司的组织骨架，使其在不调用任何大模型的情况下，可以创建公司、建立部门、定义岗位、注册员工、任命上级、调岗、晋升、离职、查询组织结构，并在服务重启后保留所有关系和变更记录。

这样做是因为后续记忆、消息、任务、会议、权限与审计都必须依赖稳定的 `AgentId`，而不是员工姓名、岗位或模型会话 ID。

### 5.1 范围约束

本阶段实现：

- Rust 工程骨架、配置、数据库迁移、错误处理、日志和测试。
- 公司与人类所有者、员工身份、员工任职关系。
- 部门树、岗位、部门负责人、员工直属上级。
- 招聘/任职、调岗、晋升、调整上级、停用及离职。
- 员工重新入职复用原 `AgentId`，新建 `EmploymentId`。同一员工同一时刻最多一条未结束任职。
- 基础管理权限、关系完整性校验、组织变更审计。
- 公司行锁串行化组织变更；请求幂等、实体版本与乐观并发控制。
- REST API 和最小 CLI 或 HTTP 示例。

本阶段不实现：LLM 推理、个人记忆存储与向量检索、消息传递、会议、任务调度、员工自主决策、游戏开发、前端可视化管理界面。可以预留稳定接口边界，但不要创建大量只有空实现的模块。

## 6. 核心领域模型

### 6.1 实体关系图

```mermaid
erDiagram
    HUMAN_PRINCIPAL ||--o| COMPANY : owns
    COMPANY ||--o{ DEPARTMENT : contains
    COMPANY ||--o{ POSITION : defines
    COMPANY ||--o{ EMPLOYMENT : has
    AGENT ||--o{ EMPLOYMENT : holds
    DEPARTMENT ||--o{ EMPLOYMENT : includes
    POSITION ||--o{ EMPLOYMENT : assigned_to
    DEPARTMENT o|--o{ DEPARTMENT : parent_of
    EMPLOYMENT o|--o{ EMPLOYMENT : manages
    EMPLOYMENT o|--o{ DEPARTMENT : leads
    COMPANY ||--o{ AUDIT_RECORD : records
```

`Agent` 表示员工本人，`Employment` 表示一次任职。每位员工同时最多有一条未结束任职（`Active` 或 `Suspended`）。离职后重新入职复用 `AgentId`，创建新的任职并保留全部历史。

### 6.2 实体职责

| 实体 | 必要字段 | 职责 |
|---|---|---|
| HumanPrincipal | id, display_name, status | 真实人类管理主体，不作为普通 Agent 运行 |
| Company | id, owner_id, name, description, status, version, timestamps | 公司边界，拥有部门、岗位与任职记录 |
| Agent | id, name, biography, personality, version, timestamps | 员工身份，不包含公司、上级、部门或岗位等任职字段 |
| Department | id, parent_id, name, description, leader_employment_id, status, version | 部门树及负责人 |
| Position | id, title, responsibilities, status, version | 公司级岗位定义，可由不同部门复用 |
| Employment | id, agent_id, department_id, position_id, manager_employment_id, status, joined_at, ended_at, version | 当前或历史任职及汇报关系 |
| AuditRecord | id, actor, action, target, before, after, occurred_at, request_id | 组织变更可追溯记录 |

`version` 用于 API 的乐观并发控制。Agent 的档案属于身份；无任职的 Agent 仍保留在系统中，不删除。

岗位描述定义工作职责，但不等价于系统权限；系统权限按员工当前有效任职的部门与岗位解析（见第 8 节）。员工性格、专业背景也不授予任何操作权限。

### 6.3 Rust 领域结构示意

以下为接口与数据形态建议，而非完整可编译的工程代码。使用独立 ID newtype 避免将不同实体的 UUID 混用。

```rust
use chrono::{DateTime, Utc};
use uuid::Uuid;

// 实际工程中为各 ID 定义 Serialize、Deserialize 等必要 trait。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AgentId(pub Uuid);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CompanyId(pub Uuid);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DepartmentId(pub Uuid);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PositionId(pub Uuid);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EmploymentId(pub Uuid);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HumanId(pub Uuid);

pub struct Agent {
    pub id: AgentId,
    pub name: String,
    pub biography: String,
    pub personality: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct Company {
    pub id: CompanyId,
    pub owner_id: HumanId,
    pub name: String,
    pub description: String,
    pub status: EntityStatus,
}

pub struct Department {
    pub id: DepartmentId,
    pub parent_id: Option<DepartmentId>,
    pub name: String,
    pub description: String,
    pub leader_employment_id: Option<EmploymentId>,
    pub status: EntityStatus,
}

pub struct Position {
    pub id: PositionId,
    pub title: String,
    pub responsibilities: Vec<String>,
    pub status: EntityStatus,
}

pub struct Employment {
    pub id: EmploymentId,
    pub agent_id: AgentId,
    pub department_id: DepartmentId,
    pub position_id: PositionId,
    pub manager_employment_id: Option<EmploymentId>,
    pub status: EmploymentStatus,
    pub joined_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

pub enum EntityStatus {
    Active,
    Archived,
}

pub enum EmploymentStatus {
    Active,
    Suspended,
    Ended,
}
```

员工的部门负责人和直属上级是不同的概念。直属上级可以不等于部门负责人，也可以在另一个部门。跨部门直接汇报默认由所有者明确配置，不由系统自动推断。

### 6.4 任职变更与身份连续性

- 员工改名、更新背景或性格：保持 `AgentId` 不变，档案修改记录审计。
- 调岗或晋升：更新当前任职关系，记录变更前后值；不新建员工，也不新建任职，除非业务明确要求结束旧任职后重新任职。
- 停用：任职改为 `Suspended`，不允许未来运行时继续工作；身份与记录保留。停用仍占用“未结束任职”名额。
- 离职：任职改为 `Ended`，设置结束时间，身份及历史记录仍保留。
- 重新入职：复用原 `AgentId`，创建新的 `EmploymentId`；要求该 Agent 当前没有未结束任职。
- 更换模型：后续 Runtime 配置发生变化，员工身份与任职不变。
- 无任职的 Agent：身份继续保留，不提供删除；可由后续任职重新进入公司视图。

第一阶段不保存记忆内容。未来记忆归 `AgentId` 所有，调岗、离职、重新入职均不清除个人记忆。

## 7. 组织关系与一致性规则

先约定状态语义：**“有效”指任职状态为 `Active`；“未结束”指 `Active` 或 `Suspended`。** 只有 `Active` 任职可作为部门负责人、直属上级或“必须存在根负责人”的依据；`Suspended` 仍计入未结束任职，不能作为负责人或上级。

### 7.1 必须由 Rust 服务和数据库共同保证的约束

1. 每个数据库只管理一家公司，由一位人类所有者管理。公司、员工、部门、岗位、任职使用稳定 UUID，名称可以修改。组织操作须在公司初始化后执行。
2. 父部门必须存在，不能指向自身或形成部门层级环。
3. 任职引用的部门和岗位必须存在，直属上级必须是 `Active` 任职。
4. 汇报关系不能指向自己或形成环。例如 A 的上级是 B，B 的上级不能是 A 或 A 的下属。
5. 每个 Agent 同一时间最多拥有一条未结束的任职记录（`Active` 或 `Suspended`）。该约束由数据库部分唯一索引和服务校验共同保证。
6. 公司初始化时创建且只创建一个根部门（`parent_id IS NULL`，例如管理层），CEO 属于该部门；公司允许在尚未任命 CEO 的初始化状态下暂时无人任职。第一个有效员工可以没有上级；公司存在有效任职时，必须恰有一个 `Active` 且无上级的根负责人，其他有效员工必须最终汇报至该负责人。数据库限制最多一个 `Active` 无上级任职，根负责人的存在性与连通性由服务在公司行锁事务中校验。
7. 部门负责人必须是该部门的 `Active` 成员。部门负责人为空是允许的，不能引用已离职或停用的任职；数据库复合外键保证负责人任职属于该部门，服务校验其状态为 `Active`。
8. 调岗、上级变更、归档部门、停用和离职不能留下非法的负责人或汇报关系。必要时要求在同一事务中完成继任、清除负责人或重新分配下属，否则拒绝操作。
9. 不允许删除仍被未结束任职引用的部门、岗位或任职记录；优先归档或结束任职，保留历史记录。根部门不可归档；仍有未归档子部门或未结束任职的部门、仍被未结束任职引用的岗位不可归档。
10. 权限按当前有效任职的部门与岗位解析，不信任提示词、请求体中的身份或职务名称。
11. 员工身份创建后不删除，离职后仍保留档案和任职历史。

第 6 条沿用第一阶段的单负责人模型（建议性）；未来若需要联合负责人、董事会或矩阵式汇报，可以独立扩展，不要在本阶段写死 CEO 的姓名或岗位字符串。

### 7.2 并发一致性

组织变更在事务开始时使用 `SELECT id FROM companies FOR UPDATE` 锁定唯一公司行，在锁内校验组织结构，再在同一事务中提交修改和审计记录。初始化时以唯一索引防止重复创建公司。

默认使用 `READ COMMITTED`；也可使用 `SERIALIZABLE`，但必须实现死锁/序列化失败的重试。所有组织写入必须走同一应用数据库角色，不开放直连写权限；部分唯一索引（未结束任职、唯一根负责人、唯一根部门）作为纵深约束。

应有并发测试，防止两个同时发生的上级调整分别通过校验、最终共同形成环，也防止两个并发招聘同时为同一 Agent 创建任职或产生两个根负责人。数据库约束应配合事务和领域服务，不允许 API 绕开服务直接修改组织关系。

### 7.3 幂等与乐观并发

- 所有会创建或修改资源的 API 接受 `Idempotency-Key`。幂等键以认证主体为作用域，也覆盖公司初始化请求。同 key 且请求方法、路径、请求体摘要相同，返回首次结果；同 key 但请求不同，返回冲突。幂等记录与业务变更及审计记录在同一事务提交。
- 可修改实体带 `version` 字段。PATCH、PUT 和状态变更请求要求提供 `If-Match`（版本号）；不匹配返回 409/412，不写入业务数据，也不产生组织变更审计。
- 被幂等重放的请求不重复创建员工、任职、部门或审计记录。

## 8. 权限与安全边界（第一阶段最小实现）

第一阶段先由人类所有者或可信管理端执行人事变更，不允许 Agent 自行执行管理操作。后续细粒度权限按“部门 + 岗位”授予，不授予 Agent 个人。

```rust
pub enum Principal {
    Human(HumanId),
    Agent(AgentId),
}

// 由认证中间件或可信进程构建，不接受模型自报身份。
pub struct ActorContext {
    principal: Principal,
}
```

- 管理 API 校验人类所有者身份。身份由可信认证层解析，不接受客户端直接指定任意所有者 ID 来冒充身份。
- Agent 将来通过运行时凭证调用 API；当前阶段默认禁止其写入人事数据。Action Gateway 执行动作前按当前任职状态再次校验，不信任模型自报身份。
- **权限锚点**：Agent 本身不携带系统权限。员工每一次动作的有效权限由其当前有效任职的部门与岗位解析；权限不随 `AgentId` 永久保存。调岗、换部门、晋升、停用或离职在下一次动作校验时立即生效；个人记忆不因此改变。
- 后续同一岗位在不同部门有不同权限时，权限绑定单位为 `(department_id, position_id)`；部门层级用于组织与数据范围。具体权限项留待后续阶段定义，不在第一阶段创建空权限表。
- 不因 CEO 或上级身份授予其他员工私有记忆访问权。后续 Memory API 单独实施所有权检查，并且工具、日志和上下文构建不得成为绕过记忆隔离的渠道。
- 开发环境可采用最小本地管理凭证；若暂未实现正式认证，仅允许绑定本地接口，不得作为公开生产服务部署。凭证只保存安全摘要，不得通过 API 或日志回显。

## 9. 第一阶段工程结构

采用模块化单体，先保证领域边界清晰，不立即拆成微服务或十几个空 crate。

```text
ai-company/
├── Cargo.toml                  # Workspace
├── Cargo.lock
├── README.md
├── AGENTS.md                   # 开发约束和验收规则
├── .env.example
├── crates/
│   ├── domain/                 # 领域实体、ID、领域错误和规则
│   │   └── src/
│   │       ├── identity.rs
│   │       ├── organization.rs
│   │       ├── permission.rs
│   │       └── audit.rs
│   ├── application/            # 用例、服务、仓储接口、事务边界
│   │   └── src/
│   │       ├── identity_service.rs
│   │       ├── organization_service.rs
│   │       └── ports.rs
│   ├── persistence/            # SQLx/PostgreSQL 仓储实现
│   │   └── src/
│   └── api/                    # Axum 路由、认证、请求/响应 DTO
│       └── src/
├── apps/
│   └── server/                 # 配置、依赖注入、服务启动
├── migrations/                 # PostgreSQL schema 与约束
├── tests/                      # 可作为独立集成测试 crate 或脚本
├── docs/
└── compose.yaml                # 本地数据库开发环境（建议）
```

依赖方向：`api -> application -> domain`，`persistence` 实现 `application` 定义的接口，`server` 负责组装。Domain 不直接依赖 HTTP、数据库或模型 SDK。

建议技术栈：Rust stable、Tokio、Axum、Serde、SQLx、PostgreSQL、UUID、Chrono、Tracing、thiserror。具体版本由实现时选择可兼容的稳定版本并锁定。第一阶段无需 pgvector、Redis、NATS 或独立消息服务。

## 10. 数据库设计

完整参考 DDL 见同目录 [`stage1_schema.sql`](./stage1_schema.sql)。最小表集合：

| 表 | 主要设计要求 |
|---|---|
| `human_principals` | 人类管理主体与状态 |
| `human_credentials` | 本地管理凭证的安全摘要与吊销时间（使用本地认证时） |
| `companies` | 所有者外键、状态、版本、时间戳 |
| `agents` | **员工身份**；姓名、背景、性格、稳定 ID、版本 |
| `departments` | 父部门、负责人、状态、版本；唯一根部门 |
| `positions` | 岗位标题、职责（JSON 数组）、状态、版本 |
| `employments` | 员工、部门、岗位、直属上级、任职状态、起止时间、版本 |
| `audit_records` | 操作者、目标、动作、变更前后值、请求 ID、时间 |
| `api_idempotency_keys` | 主体、幂等键、请求摘要、首次响应、状态、过期时间 |

数据库迁移必须包含：

- 外键保证父部门、岗位、部门和直属上级存在。复合外键保证部门负责人属于本部门。
- `companies` 上的常量唯一索引限制公司记录最多一行。部分唯一索引限制每位员工最多一条未结束任职、最多一个根部门和最多一个有效根负责人。
- 状态一致性检查：`Ended` 必须有 `ended_at`，`Active`/`Suspended` 必须没有；`ended_at >= joined_at`；上级不能是自身任职。
- 常用查询索引：`department_id`、`manager_employment_id`、`agent_id`、`status`。
- 幂等表以 `(principal_type, principal_id, idempotency_key)` 为主键。

部门负责人和任职之间存在相互引用：先创建部门表与任职表，再添加负责人到任职的复合外键（以 `(leader_employment_id, id)` 引用 `employments (id, department_id)`）。根负责人存在性和组织连通性不能由普通唯一约束保证，必须在公司行锁事务中校验；部分唯一索引负责阻止第二个根。

审计与组织变更在同一事务提交；被拒绝的操作不能留下部分成功的领域变更。审计记录保存组织变更，不保存未来员工的私人记忆或隐藏认知内容。应用数据库角色对 `audit_records` 只授予写入和读取，不提供改删；所有组织变更都必须使用相同的公司行锁事务协议。

## 11. 第一阶段 API

所有请求均需认证与授权，初始化时从可信人类主体获取所有者。创建和修改请求支持 `Idempotency-Key`，修改已有资源时要求 `If-Match`。初始化成功后，新的初始化请求返回 409，幂等重放返回原结果。

| 方法 | 路径 | 功能 |
|---|---|---|
| POST | `/v1/company` | 创建公司并初始化唯一根部门 |
| GET | `/v1/company` | 查询公司基本信息 |
| POST | `/v1/departments` | 创建部门（根部门只由公司初始化创建） |
| GET | `/v1/departments` | 查询部门列表 |
| GET | `/v1/departments/{id}` | 查询单个部门 |
| PATCH | `/v1/departments/{id}` | 更新部门或父部门 |
| PUT | `/v1/departments/{id}/leader` | 任命/清除部门负责人 |
| POST | `/v1/positions` | 创建岗位 |
| GET | `/v1/positions` | 查询岗位列表 |
| GET | `/v1/positions/{id}` | 查询单个岗位 |
| PATCH | `/v1/positions/{id}` | 更新岗位职责/标题 |
| POST | `/v1/agents` | 原子创建员工身份及任职（首位员工可作为根负责人） |
| GET | `/v1/agents/{id}` | 查询本公司可见的员工身份及当前任职 |
| GET | `/v1/agents` | 分页查询公司员工，支持部门、岗位、任职状态过滤 |
| PATCH | `/v1/agents/{id}` | 修改员工资料（记录审计） |
| POST | `/v1/employments` | 为系统中已有且当前无未结束任职的 Agent 建立任职 |
| GET | `/v1/employments` | 分页查询任职历史，可按员工/状态/部门过滤 |
| PATCH | `/v1/employments/{id}` | 调岗、晋升或调整直属上级 |
| POST | `/v1/employments/{id}/suspend` | 停用员工，必要时同时调整下属/负责人 |
| POST | `/v1/employments/{id}/resume` | 恢复任职并校验组织关系 |
| POST | `/v1/employments/{id}/end` | 结束任职，必要时同时调整下属/负责人 |
| POST | `/v1/departments/{id}/archive` | 归档无未结束引用、无未归档子部门的部门 |
| POST | `/v1/positions/{id}/archive` | 归档无未结束任职引用的岗位 |
| GET | `/v1/org-chart` | 查询完整部门树和员工汇报关系 |
| GET | `/v1/audit-records` | 分页查询组织变更记录 |

所有者可查询员工档案及任职历史。只有存在未结束任职的员工可以修改档案。重新入职要求原任职已结束。

组织图响应分别返回部门树与汇报边，不能假设部门层级等于员工上下级层级。校验错误返回稳定的机器可读错误码，例如 `REPORTING_CYCLE`、`DEPARTMENT_CYCLE`、`ACTIVE_SUBORDINATES`、`ACTIVE_EMPLOYMENT_REQUIRED`、`ROOT_LEADER_REQUIRED`、`ROOT_LEADER_CONFLICT`、`ARCHIVE_BLOCKED`、`STALE_RESOURCE_VERSION`、`IDEMPOTENCY_KEY_CONFLICT`。

## 12. 第一阶段开发任务（按执行顺序）

| 任务 | 实现内容 | 完成标准 |
|---|---|---|
| T01 | 初始化 Cargo Workspace、配置、服务启动、日志 | 本地可启动 Rust 服务与 PostgreSQL |
| T02 | 定义 ID、领域实体、状态、错误类型 | 领域层可独立编译并有单元测试 |
| T03 | 编写数据库迁移与仓储接口 | 全新数据库可完成迁移，约束和索引有效 |
| T04 | 实现公司、部门树、岗位服务 | 创建、查询、归档、唯一根部门及组织完整性验证通过 |
| T05 | 实现员工身份与任职服务 | 招聘、调岗、晋升、停用、恢复、离职、重新入职可用 |
| T06 | 实现上级、负责人调整和并发一致性 | 环检测、单根负责人、继任及并发测试通过 |
| T07 | 实现最小认证、授权、审计、幂等与 REST API | 非授权操作被拒绝，合法变更可追溯，幂等重试与过期版本被正确拒绝 |
| T07.1 | 建立通用审批基础框架 | 按规则提交申请、审批或驳回，执行前重新检查权限和组织状态，保留审批及执行结果 |
| T08 | 编写组织查询、示例公司种子及集成测试 | 可返回组织架构，重启后数据保持一致 |
| T09 | 完善 README、API 示例、已知限制 | 新开发者可独立复现完整验收流程 |

T01、T02 是立即开始的工作；随后先通过数据库与领域服务建立完整身份链，再进入 API。认证与授权从服务设计之初纳入，不等到 T07 才考虑安全边界。

## 13. 第一阶段验收案例

使用虚构游戏工作室作为测试数据；框架本身不依赖游戏行业。

```text
星屿游戏工作室（人类所有者）
└── 管理层：CEO
    ├── 研发部：沈川（研发负责人）
    │   ├── 地图开发工程师
    │   └── 战斗开发工程师
    ├── 策划部：许衡（策划负责人）
    │   └── 数值策划
    ├── 美术部：美术负责人
    │   └── 动画设计师
    └── 质量部：顾遥（质量负责人）
        └── 测试工程师
```

上述图是员工汇报关系示意。四个业务部门在部门树中均为根部门的子部门；负责人属于各自部门，其他成员向其直属上级汇报。

### 13.1 功能与安全验收清单

- [ ] 只能初始化一家公司，并自动创建唯一根部门。重复初始化不得产生额外记录。
- [ ] 可以创建部门树及岗位，并任命首位根负责人；公司有有效任职时恰有一个 `Active` 根负责人。
- [ ] 可以为员工生成稳定的 AgentId 并建立任职关系。
- [ ] 可查询员工身份、部门、岗位、直属上级、下属及完整组织结构。
- [ ] 调岗、改名、晋升后 AgentId 不变，任职与档案变更可审计。
- [ ] 停用、恢复、离职、重新入职行为符合状态约束，离职不删除员工身份。
- [ ] 员工结束任职后可重新入职，复用原 AgentId；同一时刻最多一条未结束任职。
- [ ] 拒绝部门自引用和间接环、员工自我管理和汇报环。
- [ ] 拒绝不合法的离职、停用、归档、越权档案修改，支持合法的同事务继任与重新分配。
- [ ] 并发组织变更不能破坏唯一根负责人、唯一未结束任职、无环约束和部门负责人有效性。
- [ ] 合法组织变更与审计原子提交；失败变更不产生残留数据。
- [ ] 幂等重试不重复创建员工、任职、部门或审计；过期版本的修改被拒绝。
- [ ] 第一阶段 Agent 凭证不能写人事数据；仅人类所有者可执行人事操作。
- [ ] 服务及数据库正常重启后，员工 ID、组织关系和审计记录完整保留。
- [ ] 第一阶段所有核心用例不依赖任何 LLM API，也不需要 GPU。
- [ ] `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过；数据库集成测试在文档规定的测试数据库上实际执行，不得以静默跳过替代；不变量与并发测试按同目录 [`stage1_invariant_tests.md`](./stage1_invariant_tests.md) 执行。

### 13.2 第一阶段完成的定义

当上述验收通过时，系统中应存在一家可持久化、可查询、可重组、具备基本权限和审计机制的虚拟公司。虽然这些员工暂时不会思考、不会记忆、不会开会，但每个员工已经有明确的身份和组织位置。

只有在这一基础稳定后，才开始实现个人记忆和 Agent 自主运行。不要用一个能够调用大模型的 Demo 替代第一阶段的组织内核验收。

## 14. 已确认决策与待讨论事项

| 事项 | 当前处理 |
|---|---|
| 私有记忆 | 已确认：完全私有，不提供共享记忆池；记忆归 AgentId，不因调岗、离职或重新入职清除 |
| 主动会议 | 已确认：员工可主动召开会议；具体调度与决策机制后续设计 |
| 开发语言 | 已确认：Rust |
| 部署架构 | 建议：模块化单体 + PostgreSQL，暂不拆微服务 |
| 任职模型 | 每位员工同一时刻最多一条未结束任职，单一直属上级。存在有效任职时只有一位有效根负责人 |
| 人事权限 | 权限锚点已确认：按当前有效任职的部门与岗位解析；第一阶段范围：仅由人类所有者执行人事操作，Agent 经营和授权委派后续加入 |
| 使用范围 | 一位人类所有者管理一家公司，支持多名 AI 员工 |
| 记忆检索和整理 | 待阶段 2 设计，包括来源、遗忘、纠错及隔离测试 |
| 会议调度 | 待阶段 5 设计，包括自主申请发言、终止条件、冲突与升级规则 |
| 模型和工具适配 | 待运行时阶段设计，不提前绑定模型供应商或游戏引擎 |
| 部门岗位权限细节 | 后续阶段：权限项清单及 `(department_id, position_id)` 绑定表；第一阶段不建空权限表 |

**最终原则：框架定义真实公司的组织与运行规则，员工在规则下自主决定如何开展业务；员工拥有私有记忆，协作依靠信息交换和正式业务记录；权限随当前部门岗位，记忆随员工本人。**

## 15. 配套实现产物

- [`stage1_schema.sql`](./stage1_schema.sql)：第一阶段 PostgreSQL 参考 DDL，包含表、复合外键、部分唯一索引与检查约束。
- [`stage1_invariant_tests.md`](./stage1_invariant_tests.md)：第一阶段不变量、并发、幂等、审计与权限的测试清单，标注数据库级与服务级约束。

DDL 是参考实现，最终 Rust 迁移须与其约束等价；任何删减约束的改动都应在评审中说明理由并补充替代校验。

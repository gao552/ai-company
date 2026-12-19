# AI Company

AI Company 是用 Rust 和 PostgreSQL 实现的多智能体协作框架。每个实例管理一家公司，由一位人类所有者组建团队，AI 员工按任职和汇报关系分工、执行和验收任务。

项目关注的不只是单次模型调用，而是如何让多个智能体围绕共同目标持续协作。它把组织、信息与任务连接起来，使工作能够在分工、沟通、执行、交付和验收中推进，探索人类与 AI 团队共同完成复杂工作的方式。

**当前进度：第六阶段。** 运行时已支持多名员工共享模型、轮流执行工作并保存进度。模型推理默认关闭。启用后，仍需调用方安排各阶段的工作。一次模型运行返回 `done` 只代表本次运行结束，业务任务还要经过提交和验收。

## 功能进度

| 阶段 | 已实现 | 当前边界 |
| --- | --- | --- |
| 一 · 组织管理 | 公司、部门、岗位、任职、汇报关系、审批、审计和本地管理台 | 人事操作由人类所有者执行 |
| 二 · 记忆与文档 | 员工私有记忆、版本追溯、按任职授权的公共文档 | 记忆由调用方写入，尚未自动注入模型上下文 |
| 三 · 通信 | 定向消息、收件箱和持久化接收事件 | 收到消息不会自动唤醒员工 |
| 四 · 任务协作 | 接单、拆分、协商、转交、提交、退回和验收 | 子任务全部通过后，父任务仍需单独整合和提交 |
| 五 · 制度与日历 | 启动会纪要检查、工作日历和日报提醒 | 未核验实际参会情况，未自动生成或汇总日报 |
| 六 · 模型调度 | 时间片轮转、分阶段上下文隔离、进度恢复和结构化分工 | 满足条件时可创建子任务提议，缺人时暂停并提出用人需求 |

## 协作实验与下一步

[Rust 员工 Harness](#rust-员工-harness) 已支持多轮工具调用、独立文本工作区、按权限读取共享文件、图片预览（H05）、长任务恢复（H06）和可选的自主交付（H07）。员工按任务需要自行选择工具，Harness 不要求公司设置特定岗位，也不规定工作步骤。H800 网关已通过简单图形识别测试，真实模型在双部门 SVG 实验中的交付质量仍待评估。

**下一步是 H10 多任务调度。**

| 顺序 | 待完成工作 | 验收标准 |
| --- | --- | --- |
| H10 · 多任务调度 | 协调任务优先级和模型资源 | 员工在多个任务之间切换时保留进度 |

### 大型游戏开发测试前的基础设施改造

**状态：P0 已全部完成（P0-1 ~ P0-6），准备进入 P1。** 首轮建议用 Godot 4.8、GDScript 和 Windows 桌面端验证。工具发现、权限、工程存储、协作和验收应由通用基础设施提供，Godot 只负责引擎相关的导入、运行和导出。权限和任务状态由代码检查，模型不能通过提示词自行授权或宣布验收通过。

#### 当前限制

- **员工执行环境**。已实现通用工具探测/版本锁定（[toolchain.rs](crates/harness/src/toolchain.rs)）与 Godot 控制台运行/无头校验（[godot.rs](crates/harness/src/godot.rs)，支持 `probe-tools`、`preflight-godot`、`verify-godot`），无需全局 PATH。[DSH 执行器](crates/harness/src/dsh.rs) 已修复 Windows 沙箱临时目录分离、非系统盘 NTFS ACL 准备、Windows Job Object 进程树回收、工具环境注入与启动预检（`preflight-sandbox`）。当前默认导出模板目录为空，尚未验证员工自主下载安装依赖。
- **工程交付与持久化**。已实现分层持久化项目工作区与容量配额管理（[project_store.rs](crates/harness/src/project_store.rs)，`project init/list/status/clean-cache`），[测试台](apps/lab/room.py) 已持久化 `repo/`、`worktrees/`、`artifacts/`、`releases/`、`state/pgdata/` 与 `logs/`，关闭时仅清理可重建 `cache/` 并支持重启后打开恢复同一项目。已实现内容寻址二进制制品存储与完整目录快照（[artifact_store.rs](crates/harness/src/artifact_store.rs)，`artifact capture/verify/materialize/inspect`），DSH 执行结束自动捕获完整目录清单（支持超 128 文件、单文件超 4 MiB、总计超 16 MiB 及 PNG/GLB/字体等二进制，禁止静默丢弃）。[0022_reference_contracts.sql](migrations/0022_reference_contracts.sql) 与 [delivery.rs](crates/application/src/delivery.rs) 已将 `task_bindings` 扩展至 `artifact`/`git_ref`/`manifest`，[context.rs](crates/application/src/context.rs) 将工程 `brief` 分层为摘要层（2048 字）、结构化交付/检查层（16384 字）与外部引用层（`spec_refs`），退回重做改传受控引用摘要而非内联大工程全文。
- **协作、验收与调度**。已实现基于 Git 主仓库的多人分支/worktree 协作与版本管理（[git_repo.rs](crates/harness/src/git_repo.rs)，支持 `repo init-godot/status/worktree-create/commit/merge-check/merge/rollback/publish/reconstruct/integrate`），包含 `project.godot` 骨架先行与路径所有权校验、`.godot/` 忽略与禁跟踪校验、大资源 Git LFS / 制品指针双模式、非破坏性冲突检测/人工消解/双模式回滚（`revert` 与 `reset`）以及按发布授权的干净提交重建（未授权草稿严格不可见）；[godot.rs](crates/harness/src/godot.rs) 新增无头导入同步（`sync_godot_imports`）与 `.import`/`uid://`/`res://` 完整性审计（`audit_godot_project_references`，已接入 `verify-godot`），DSH 与运行时已打通 `git_ref` 工作副本、上游输入物化与真实提交校验。已实现受控集成工作区（[integration.rs](crates/harness/src/integration.rs)）与通用有界证据包（[evidence.rs](apps/server/src/runtime/evidence.rs)）：工程类 `integrate` 自动升级为 `WorkspaceExec` 并在独立集成 worktree 中真实合并子分支、运行 Godot 无头构建/烟雾校验并产出经校验的 `git_ref`/`manifest`（轻量文本/SVG 仍保持 `NoTools` 兼容）；`review` 与[岗前自评](apps/server/src/runtime/assessment.rs)已统一改为消费有界提交 diff、目录清单、自动化校验/测试日志及多格式预览/游戏截图，不再把整包文件塞进无工具提示词或误判非 SVG 工程失败。当前剩余限制集中在 P1：父任务一旦拆分即禁止追加新子任务，不支持整合后派发修复单或多里程碑迭代；测试台默认并发为 2、DSH 总超时 30 分钟，且调度缺少 Token/返工熔断；岗前培训当前强依赖在线英文维基百科。

#### P0 · 大型协作测试前完成

| 改造项 | 实施内容 | 验收标准 |
| --- | --- | --- |
| Windows 沙箱与命令执行 | 分离临时根目录和工程目录，校验 ACL、实际工作目录、子进程权限与退出码；Windows 下用 Job Object（`KILL_ON_JOB_CLOSE`）托管进程树，启动时以一线员工身份做环境预检 | 默认权限下，员工能在授权目录读写并执行脚本，不能写入其他员工私有目录。异常中止后无僵尸子进程锁死文件；失败时显示具体原因，无需管理员或全盘写权限 |
| 引擎发现、运行与无头校验 | 提供可配置工具路径、版本探测和项目版本锁定。支持员工调用 Godot 控制台程序并收集输出与日志，将无头导入、GDScript 语法/加载检查和最小逻辑测试退出码纳入基础校验 | 不依赖全局 PATH。员工可导入最小工程、运行 GDScript 逻辑测试、启动主场景并正常退出；故意引入语法或加载错误时能客观判失败 |
| 持久化项目与状态库 | 将项目主仓库、员工工作副本、制品存储、实验 PostgreSQL 数据目录与临时缓存分层持久化。根目录和容量可配置，结束实验只清理可重建缓存 | 关闭测试台并重启重连后，能恢复同一项目版本、任务树、分支绑定和审批进度。清理临时目录后源码、资产和已验收版本仍完整可读 |
| 完整目录、二进制交付与引用契约 | 增加目录快照与制品存储（保留相对路径、大小和校验值，禁止静默丢弃）。`task_bindings` 扩展 `artifact`/`git_ref`/`manifest` 等引用类型；放宽或分层设计工程 `brief` 2048 字上限；退回时传递分支/制品引用而非内联全文 | 超过 128 文件、单文件超 4 MiB、合计超 16 MiB 的工程可往返交付，PNG/GLB/字体等二进制逐文件校验一致且可重新导入；退回上下文不因大工程溢出 |
| 多人协作、版本管理与 Godot 规范 | 项目使用 Git 主仓库，每项工作独立分支与 worktree，按权限共享已发布成果（大资源走 Git LFS 或制品存储）。明确 `.godot/` 忽略、`.import`/`uid://` 无头导入同步及 `project.godot` 骨架先行的所有权规范 | 先由基线骨架合入主干后，两名员工可并行开发不同模块；冲突可检测、处理和回滚，不出现 `uid://` 断链，测试人员可从指定提交重建工程，未授权草稿不可见 |
| 整合、验收与自评能力层升级 | 为 `integrate` 提供受控集成工作区（支持分支合并与无头构建/烟雾测试，产出提交/制品引用）；改造 `review` 与岗前自评，改为消费提交 diff、目录清单、自动化测试日志与截图 | 整合阶段能真实合并多人分支并产出可运行提交；验收与自评不再把整包文件塞进无工具提示词，对非 SVG 工程不误判失败 |

#### P1 · 完整开发与发布流程

| 改造项 | 实施内容 | 验收标准 |
| --- | --- | --- |
| 软件、依赖与基础资产管线 | 先复用已安装工具，按项目策略允许隔离安装 Python/npm 依赖及便携工具、插件与导出模板，记录来源、版本与校验值。预置开源中文字体（避免 Godot 中文 UI 方块）及基础 2D/音频生成与静态体检脚本 | 可从锁定清单重建环境；系统级变更走人工审批。中文 UI 正常显示，静态校验能拦截空图、损坏音频和失效 `res://` 引用 |
| 图形模式运行与独立验收 | 验证受限权限/无焦点环境下的渲染后端策略（如优先 OpenGL3/兼容回退）。提供引擎内测试驱动约定（自动输入、状态断言、Viewport 定时截帧与超时退出），验收绑定到具体提交和构建产物 | 不依赖抢焦点的桌面键鼠模拟即可跑通启动、操作、核心玩法与退出，保存日志与截图；使用匹配导出模板生成 Windows 发布包并在无编辑器环境中启动验证 |
| 长任务、预算熔断与迭代流 | 与 H10 衔接，保存提交、构建阶段与检查点；增加单任务/项目级 Token 与耗时预算、连续同类报错/退回熔断和磁盘配额；支持父任务在整合或里程碑后追加修复/迭代子任务 | 中断后从最近成功阶段恢复且不重复提交；陷入报错循环时自动熔断挂起而非无限烧额度；整合发现缺陷时可追加修复子任务而不必整体重开 |
| 并发调度与测试台可观测性 | 按阶段配置超时、并发与 CPU/内存/GPU/磁盘预算，等待审批/上岗时释放执行槽。测试台新增分支/提交状态、构建日志、截图画廊、环境故障与功能缺陷分类统计、单任务暂停恢复与一键试玩；岗前培训支持本地资料源或开关 | 多任务并发下资源可控、负责人不代做；人工可实时定位失败属于沙箱环境还是游戏缺陷，离线/新引擎岗位不会被英文维基百科卡住 |

#### P2 · 按项目扩展工具链

- 3D 资产制作按需接入 Blender，视频处理按需接入 FFmpeg。使用 C# 时单独配置支持 .NET 的 Godot 编辑器和匹配的 SDK。移动端按目标平台配置对应的构建、签名和设备测试环境。
- 每种工具都要通过员工身份下的版本探测、最小样例运行和产物校验。环境准备参考 [Godot 命令行](https://docs.godotengine.org/en/stable/tutorials/editor/command_line_tutorial.html)、[项目导出](https://docs.godotengine.org/en/stable/tutorials/export/exporting_projects.html) 和 [C# 环境要求](https://docs.godotengine.org/en/stable/tutorials/scripting/c_sharp/c_sharp_basics.html)。

**首轮验收顺序**：先在默认沙箱跑通单人最小工程，再验证多人合并、二进制交付和重启恢复，最后执行独立构建与游戏验收。记录引擎版本、提交号、资源预算及失败阶段，分别统计环境故障和游戏功能缺陷。

### 待定演进方向（员工感知式 MCP 与多本地 Harness）

- **Per-Job Scoped HTTP MCP（员工感知式领域工具，待定）**：
  - 由服务端暴露按任务作用域绑定一次性 `job_token`（锁死 `job_id`、`employment_id`、`task_id`、`task_version`、`purpose`）的本地 HTTP MCP 接口（`/mcp/<job_token>`），按阶段动态注入到支持 MCP 的本地 Harness（DSH ACP 原生支持 `mcpCapabilities.http`，Antigravity 与 Codex 均支持 MCP）：
    - `execute`：`submit_delivery(progress, outputs)`、`report_blocker(reason)`、`read_shared_file(id)`；
    - `plan`：`submit_plan(packages)`（实时运行 `Delegation::validate`、`resolve_briefs` 与 `validate_scope`）；
    - `review`：`approve_delivery(reason)`、`return_delivery(reason)`。
  - 目标：以领域层校验作为唯一真相源，让员工在当前会话内实时感知契约类型错误（如整数/文本不匹配、SVG 无效、缺失交付项或分工范围违规）并原地修正，保持 KV Cache 连续，逐步替代事后外层 JSON 解析与重试补丁。
- **多本地 Harness 异构接入（待定）**：
  - 基于现有的 `AgentRuntime`、`RuntimeRouter` 与通用 `AcpPool`，后续扩展接入本机 **Antigravity（`agy acp --stdio`）** 与 **Codex（`codex exec` / `codex app-server`）**，并支持按员工或部门独立配置执行后端。

### 双部门 SVG 验收

自主交付测试使用 Rust 调度器和 `autonomous: true`。旧 DSH 运行器已移除，`dsh-poc/test_item_runs` 中的旧结果只用于历史对照。

沿用[原始题目](dsh-poc/problem.txt)。公司会议可共享完整需求，分工后算法员工只收到数学题面与数量表，美术员工只收到视觉需求和数值接口。两部门可并行工作，整合阶段只传递已验收的整数，双方无需读取对方的草稿或指挥对方修改。

现有 [SVG 实验脚本](apps/server/examples/svg_trial.rs) 的 `TRIAL_DELIVERY=1` 分支预设了分工、答案检查和审批动作，只用于验证交付流程。自主验收应另设观察模式，测试程序只负责启动、记录和事后评分，不提示答案、指定解法、指导构图或代替负责人审批。遇到错误时保留原始结果，记录团队是否自行发现并纠正。

对照实验使用相同模型、推理强度和资源预算，分别评估直接调用、单员工 Harness 和双部门协作。按原始需求盲评画面质量，独立核验数学答案和证明，同时记录耗时、Token、工具调用、唤醒次数和返工次数。

## 第一阶段 · 公司组织内核

设计依据见 [第一阶段设计文档](docs/ai_company_framework_v0.2.md)。

首次使用请看 [T09 验收指南](docs/stage1_acceptance.md)，包含从空库创建公司、招聘首位员工、验证幂等与审计的 PowerShell 示例，以及已知限制。

### 组织内核功能

- Cargo workspace：`domain` / `application` / `persistence` / `api` / `harness` / `apps/server`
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

## 本地自主测试台

Windows 双击 [启动测试台.cmd](启动测试台.cmd)，或在仓库根目录运行 `python -X utf8 apps/lab/room.py`，打开 [测试台](http://127.0.0.1:8765/)。需要 Python 3.10+、Cargo、PostgreSQL 16+ 命令行工具以及可用的内网模型网关。使用 `HHH_API_KEY` 或本机已有的网关凭据。只打开页面不会调用模型。

1. 编辑参会部门和开场发言，点击“发起启动会”。系统准备独立临时数据库，启动本地 Rust 服务，邀请项目负责人和各部门负责人。首次构建可能需要一些时间。模型为 `deepseek-v4.1-flash`，显式启用 `thinking=true`，推理强度为 `high`。
2. 可以向全体发言或点名追问。点击“结束会议并下达任务”后，在确认框填写最终需求、交付项和验收条件。需求按非空行保留为原文片段。项目负责人和在职直属负责人都发言后，系统复用本次会议记录，不重复召开项目启动会。已发言的讨论会作为会议纪要提供给项目负责人。
   全体发言时，部门负责人按填写顺序依次发表意见，项目负责人听完后总结共识、分歧和待确认事项。每位发言人都能看到主持人原话、此前轮次和本轮已完成的全部发言。全体完成一轮后可点名追问部门，由该部门先回答，项目负责人再总结。也可直接追问项目负责人。本轮总结完成后，由主持人确认下达任务，项目负责人才开始分工。组内启动会同样由成员按入职顺序先发表看法，负责人最后总结，会后再安排任务。
3. 执行中每两秒刷新。任务和模型步骤由 Rust 调度器推进，测试台不代替员工做决定。需要招人时由你批准或驳回，顶层交付由你验收或退回。“本次用量”可展开逐次请求，查看请求耗时、工具批次耗时和推理 Token。输出总量已含推理，非推理输出包含工具参数。首次写入前累计推理统计到工作区首次生成文件的请求（含该次）。缺少推理计数时显示未上报，部分合计用星号标记。数值随活动记录保存，不记录推理正文或工具参数。
4. 可预览 SVG、下载提交文件。关闭浏览器不会停止调度。点击“结束实验”后清理本轮临时数据库，在 `target/lab/<时间>/` 保留活动记录、已提交成果和日志。结束实验后再关闭启动窗口。测试台限本机单人使用，与正式管理库隔离。

### 测试台的岗前培训

点击“批准并开始培训”后，测试台先预留岗位。该招聘申请在办完上岗前保持待处理，关联任务等待，不占用负责人反复调用模型。其他任务照常调度。每轮实验最多同时培训两人，无固定等待时间。初始参会负责人和管理台手动创建的员工不经过这个入口。

1. 独立的无工具会话从岗位名称提取英文专业词条。测试台向英文维基百科发送候选词条，读取至少两篇在线摘要。网页查询不带会议记录或任务正文。请避免在岗位名中包含私密信息。
2. 新员工形成岗位手册，包含概念、质量标准、正反例、检查方法和来源编号。另一会话按标准出题。程序打乱选项，答题会话看不到答案。每题都要给出判断、依据和改法，选项全部答对才放行。参考答案由同一模型在独立会话中生成，程序只核对选择和字段完整性。
3. 数据库禁止未通过培训的预留岗位任职。考核通过后自动办理上岗，恢复组内启动会与分工。资料或模型不可用、考核未通过时，查看培训卡片并点击“重试”。结束实验会停止本轮培训。
4. 在该岗位的自主执行任务中，系统加载本人手册，独立评估已生成的成果。可渲染的 SVG 最多附两张预览。每项自评都要有等级、依据和改进建议。缺项、全不适用或未达标会触发返工，连续两次未通过会暂停。通过后的自评可在培训卡片查看，不会混入交付文件，负责人仍按任务条件验收。

培训记录保存在本轮 `activity.json`。本机制更新岗位知识和工作流程，不修改模型权重。培训与自评会额外调用模型。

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
crates/harness              # 工具调用循环、独立工作区与 Docker 沙箱
migrations                  # 组织、记忆、文档、消息、任务、日历与执行队列迁移
```

依赖方向：`api → application → domain`；`persistence` 实现 `application` 端口；`apps/server` 负责装配。

## 第二阶段 · 员工私有记忆 v1

[MemoryService](crates/application/src/memory.rs) 仅供内部调用。可信调用方用当前任职创建服务，不能接受模型或外部请求指定的任职。每次操作在事务中核验任职有效性，按员工身份隔离。没有管理端读取接口。

| 层 | 键 | 必需来源 |
|---|---|---|
| Experience | 经历标识，仅新增 | 无 |
| Atom | 事实或经验标识 | 本人的经历 |
| Scene | 场景标识 | 本人的原子记忆 |
| Profile | 固定为 `profile` | 本人的场景 |
| Work | 工作标识 | 无 |

`save` 新建时传 `expected=0`，修正时传当前版本和完整来源列表。来源绑定到具体版本，写入时须有效。修正不会自动重写已有的上层记忆。`current` 和 `search` 只返回有效记录，搜索按键或正文做字面子串匹配，按新到旧返回 1–100 条。

`retire` 作用于当前版本。归档或被替代的版本仍可用 `revision` 按 ID 追溯。遗忘仅隐藏指定版本，不物理删除或级联清除其他版本、衍生内容。归档和遗忘后该键保留。第一版由调用方提供各层内容，未接入自动采集、模型蒸馏和上下文注入。

## 第二阶段 · 公共文档 v1

[DocumentService](crates/application/src/document.rs) 供可信内部调用方使用。用 `Reader::Owner` 绑定人类所有者，用 `Reader::Employee` 绑定员工的当前任职。身份由调用方提供，不能从模型参数取值。

所有者通过 `change` 发布、修订或撤回文档。修订和撤回须提供当前版本，变更与审计同事务提交。只保留最新正文。撤回后目录和正文都不可见。

员工用 `catalog` 浏览标题，再用 `read` 按 ID 查阅。可见范围显式选择全员、指定部门、指定岗位或同时匹配部门与岗位。部门仅匹配直属部门。停用或结束任职即失去访问权。无权访问和文档不存在都返回 `None`。阅读不自动形成个人记忆。

## 第三阶段 · 定向消息与持久化事件

可信调用方使用 `MessageService::new(&db, employment_id)` 绑定当前任职。[消息服务](crates/application/src/message.rs) 仅供内部调用，未开放 HTTP 代发或代读接口。

- `send(recipient, request_id, body)` 要求双方任职有效。相同发件任职重试同一请求时复用 UUID，收件人和正文相同则返回原消息 ID，内容不同则冲突。
- `inbox(page)` 按时间从新到旧查询本人收到的消息。不会自动抄送上级或写入个人记忆。
- `pending(limit)` 从最早的待处理消息开始读取，每页 1 至 100 条。消息行本身就是接收事件。读取不占用事件，多个消费者可能读到同一条，处理方需按消息 ID 去重。
- 处理结果持久化后调用 `acknowledge(id)`。重复确认保留首次确认时间。确认后仍可查阅历史。确认只表示该消息已处理，不表示同意分工。

暂停任职时不能操作收件箱，恢复后可继续处理。重新入职使用新收件箱。会议邀请和取消通知也会进入收件箱。普通消息不会直接唤醒员工。

## 员工 Harness 接入

所有者使用管理令牌向 `POST /v1/employments/{id}/tokens` 提交 `{}` 或 `{"ttl_seconds":3600}`，并提供 `Idempotency-Key`。员工使用返回的 Bearer 令牌调用 `/employee/v1`。签发和撤销都会记录审计。明文只返回一次，同一键重试会得到 `already_issued: true`。若首次响应丢失，所有者可向 `POST /v1/employments/{id}/tokens/revoke` 提交新的幂等键，撤销该任职的全部令牌，再用新键签发。迁移 0012 清理旧响应中的明文，升级前签发的令牌建议轮换。

创建总任务（`POST /owner/v1/tasks`）、子任务（`POST /employee/v1/tasks/{id}/subtasks`）和用人需求（`POST /employee/v1/hiring-requests`）时，建议每个逻辑请求使用唯一的 `Idempotency-Key`。同一人类或任职用相同键和参数重试时返回已有资源的当前状态，仍检查可见性。参数冲突返回 409。为兼容旧客户端，省略键时每次均新建。

总任务验收人使用 `/owner/v1/tasks/{id}`，子任务验收人使用 `/employee/v1/tasks/{id}`，在路径后追加以下操作并发送 POST。所有操作均须提供当前任务版本 `expected`。

| 操作 | 额外字段 | 用途 |
|---|---|---|
| `/revise` | `candidate`、`objective`、`criteria` | 拒绝后在原任务上重新提议，或与现任负责人协商修改范围 |
| `/offer-transfer` | `candidate` | 邀请他人接手，接受前原负责人继续负责 |
| `/cancel-transfer` | 无 | 撤销尚未接受的转交 |

员工只能向当前在职直属下属派单，接受提议或转交时再次检查关系。自动规划发现空缺时，在保存等待状态的同一事务中创建用人需求。同一负责人、同一任务、相同岗位描述只保留一条自动生成的待处理需求。所有者可通过 `GET /v1/hiring-requests?status=pending` 查阅，招聘和标记处理结果仍由所有者决定。

## 第四阶段 · 任务与交付责任

可信调用方将人类所有者或员工当前任职绑定到 [TaskService](crates/application/src/task.rs)。参与者通过 `tasks()` 查询自己受邀、负责或验收的任务。通过 `history(id)` 查看该任务的协商记录、版本快照、提交成果和退回原因。没有向上级自动开放整棵任务树。

1. 所有者用 `propose` 提出总目标，指定候选人、交付内容和验收标准。候选人可以讨论、拒绝或接受。拒绝的提议由验收人用 `Revise` 调整或另找人选。
2. 负责人可递归提出子任务，自己负责整合并验收直接子任务。创建时可以指定已有的同级任务作为前置依赖。允许并行开展，提交时要求依赖和直接子任务全部验收完成。
3. 参与者通过 `Discuss` 协商，负责人可用 `Block` 说明困难，解决后用 `Resume` 恢复。验收人对现任负责人发起 `Revise` 调整范围，或通过 `OfferTransfer` 邀请接手。新约定经对方 `Accept` 才生效。拒绝或撤销转交时原负责人继续负责。转交后直接子任务由新负责人验收，不能让其验收自己未完成的工作。
4. 负责人用 `Submit` 提交成果，也会结束未确认的调整提议。验收人用 `Return` 附理由退回，或用 `Approve` 确认完成。父任务仍要单独提交整合成果。

每次 `change` 都传当前版本，冲突时重新读取后再决定。任务操作和历史记录同事务写入。首版使用内部服务查询任务，未自动投递收件箱通知或调用模型。

## 第五阶段 · 公司制度与工作日历

员工首次接手或接受转交时，系统根据当时的组织关系设置 `Task.pending_kickoff`。部门负责人必须召开部门启动会，其他有在职直属员工的负责人必须召开小组启动会。两者兼任按部门会处理。个人任务不要求启动会，迁移前已接手的任务不追溯。

负责人通过 `TaskService::change` 提交 `Action::RecordKickoff(纪要)`，纪要保存在任务历史中。登记前无法拆分或提交该任务。当前只检查登记人、任务状态和非空纪要，尚未核验实际到会与讨论情况。

[CalendarService](crates/application/src/calendar.rs) 供可信内部调用方使用。有效员工与启用的公司所有者可用 `policy()` 查询制度。仅所有者可用 `update` 按版本更新并记录审计。默认周一至周五工作，北京时间 18:00 提醒日报。`weekdays` 按周一至周日编号 1–7，`holidays` 和 `extra_days` 分别覆盖休假和补班，两者不可重叠。`report_at=None` 关闭后续提醒。

服务启动时及此后每分钟检查当天日程。到点后按有效任职和日期生成持久化提醒，同日重启会补发且不重复，不跨日补发。变更制度不撤销已经生成的提醒。员工用 `reminder(日期)` 查本人提醒时间。尚未自动唤醒模型、提交日报或逐级汇总。

## 需求分配与独立执行

迁移 `0013_task_context.sql` 增加结构化任务。会议可传入完整原题。派单者选择原文片段，执行阶段由 [ContextBuilder](crates/application/src/context.rs) 生成独立输入。参见 [SVG 示例](apps/server/examples/svg_trial.rs) 和 [独立执行测试](crates/persistence/tests/postgres/runtime.rs)。

### 1. 保存原始需求

所有者调用 `PUT /owner/v1/requirements/{uuid}/versions/1`。UUID 由调用方生成，同一版本重放相同内容会成功，改写或跳号返回 412。片段须按原文顺序出现、非空且不重叠，键由 1 至 64 个英文字母、数字、下划线或连字符组成。会议专属背景可以留在原文中，不选为工作输入。

```json
{
  "content": "绘制鹈鹕骑车的精细插画。求解糖果问题。会上确定交接方式。",
  "fragments": [
    {"key":"scene","text":"绘制鹈鹕骑车的精细插画。"},
    {"key":"math","text":"求解糖果问题。"}
  ]
}
```

### 2. 选择任务输入

`POST /owner/v1/tasks` 保留 `candidate`、`objective`、`criteria`，可附加以下 `brief` 字段。将示例 UUID 替换为第一步的需求 ID。

```json
{
  "source":{"id":"2dca391e-92ee-48ed-92a6-b22a6668808b","version":1},
  "refs":["scene","math"],
  "outputs":["result.svg","答案说明"],
  "checks":[{"origin":"technical","level":"required","text":"交付文件可打开"}]
}
```

`POST /employee/v1/tasks/{id}/subtasks` 和自动规划的每个工作包沿用父任务的版本，只能引用父任务已授权的键，必须省略 `source`。例如美术子任务使用 `{"refs":["scene"],"outputs":["result.svg"]}`。`checks` 可选。`origin` 支持 `manager`、`meeting`、`technical`。`required` 进入执行提示，`preferred` 保留在说明中，默认不注入执行。目标和基础验收条件仍由派单者填写，建议简短描述结果，把实现方法留给执行人。

按原文顺序解析后固定快照。新版本不改变旧任务。`revise` 只修改目标、基础验收条件或候选人，换原始需求版本须另建任务。参与者可以通过 `GET /employee/v1/tasks/{id}/brief` 或 `GET /owner/v1/tasks/{id}/brief` 查看本任务的说明。老任务返回 `null`，仍走原来的派单流程。

自动规划会在落库前检查全部工作包覆盖当前授权输入，并拒绝重复包。手动逐项派单在有子任务的父任务提交时检查覆盖。系统按片段键核对范围，无法判断自然语言是否错误转述，也无法发现最初没有被选入的需求。第一版对额外说明采用 2048 个 Unicode 字符的合计上限，统计目标、基础验收条件、交付项和补充条件。超限或逐字夹带未选片段会拒绝派单。原文不占这个额度，也不会被截断。

### 3. 独立执行

手动模式下，结构化 `Work::Execute` 使用简短系统提示和纯文本工作要求，只恢复同一运行的进度。首次不附加会议发言、收件箱、历史记忆、人员名单或管理协议。模型返回非空纯文本且正常停止时，框架保存为运行结果。业务提交和验收仍由外部调用方分别触发。此模式不会把模型返回的 JSON 当作管理命令。

## Rust 员工 Harness

[工具循环](crates/harness/src/lib.rs) 由 Rust 调度器驱动。应用迁移至 `0018_delivery_events.sql` 后，带 `brief` 的叶子任务进入 Execute 时可以在同一工作会话中调用工具、读取工具结果、继续工作。会议、规划、验收、整合、总结和旧任务不加载这一组工具。模型网关仍由 `RUNTIME_MODEL_URL` 启用，未配置时只入队，不发送模型请求。请使用支持 OpenAI Chat Completions 非流式函数调用的可信网关。

| 配置 | 行为 |
|---|---|
| `RUNTIME_HARNESS=files` | 默认。列目录、读取、写入、精确编辑、文本搜索、按授权读取共享文件、查看图片 |
| `RUNTIME_HARNESS=docker` | 增加 Python 和 Shell。服务进程需要可用的 Docker CLI 及引擎 |
| `RUNTIME_HARNESS=dsh` | 全阶段接入本机 DeepSeek Harness（DSH Desktop）：会议/规划走常驻无工具 ACP 池，验收走只读快照 ACP 池，一线执行走隔离工作区 headless 模式（含 `_tmp/` 重定向与会话续跑） |
| `RUNTIME_HARNESS=off` | 关闭工具，使用原有纯文本执行 |
| `RUNTIME_DSH_EXE` | 可选，dsh 模式下显式指定 `DSH Desktop.exe` 路径；留空时自动从 `%APPDATA%\dsh-desktop` 探测 |
| `RUNTIME_DSH_PERMISSION_MODE` | 可选，dsh 沙箱权限预设，默认 `workspace-write`，支持 `read-only` / `workspace-write` / `danger-full-access` |
| `RUNTIME_DSH_WORKSPACE_ROOT` | 可选，dsh 任务隔离工作区根目录，默认位于系统临时目录（仓库目录外） |
| `RUNTIME_SANDBOX_IMAGE` | docker 模式必填，预先准备可信的 Linux 镜像，包含 python3 和 /bin/sh，例如 python:3.12-slim。不会自动拉取镜像 |
| `RUNTIME_TOOL_ROUNDS` | 默认 0，不限制工具轮次。设为正整数时每达到指定批数暂停，显式恢复后重新计数。单批最多 16 次调用 |
| `RUNTIME_THINKING` | 可选，true 或 false，设置网关的 `chat_template_kwargs.thinking`。留空时省略该参数 |
| `RUNTIME_REASONING_EFFORT` | 可选，网关支持时设置 high。服务不会默认启用推理 |

### 查看图片（H05）

在 `files` 和 `docker` 模式下，任意岗位的员工都可以调用 `view_image`。例如 `{"path":"chart.svg","crop":"20,40,300,200","max_side":"600"}` 会截取原图中从 (20, 40) 开始的 300 × 200 像素区域，等比缩放到 600 × 400。省略 `crop` 时查看整图，省略 `max_side` 时最长边限制为 1024 像素且不放大，指定时取值为 1–1536。

- `path` 指向当前工作区内的 SVG 源文件或内容为 PNG/JPEG Base64 data URL 的文本文件。位图宽高各不超过 4096 像素。SVG 使用服务端字体，不加载外部或内嵌图片，不执行脚本。
- 每批最多生成一张 2 MiB 以内的 PNG 预览。工具返回原图和预览尺寸，下一轮模型请求用 `image_url` 携带预览。预览随私有会话暂停和恢复，不另写入工作区。源文件修改后可再次调用查看新版本。
- 含图请求收到 HTTP 400、415 或 422 时，任务进入等待状态并提示检查网关图片输入能力。恢复时重新发送待查看的预览。

### 工作流程

员工使用任职凭证，在接受任务后由外部控制流程调用以下接口。模型无需处理身份、提交或审批。

| 请求 | 作用 |
|---|---|
| `POST /employee/v1/tasks/{id}/execute` | 按任职、任务和当前版本入队。同一版本重试复用会话 |
| `GET /employee/v1/tasks/{id}/work-files` | 获取本人当前有效工作的运行 ID、状态、累计用量、结果和文本文件。不返回工具会话历史 |
| `POST /employee/v1/jobs/{id}/pause` | 暂停本人的执行会话。旧步骤的迟到结果会被拒绝 |
| `POST /employee/v1/jobs/{id}/resume` | 恢复本人等待或失败的执行会话 |

一次模型响应及其工具批次构成一个调度步骤。按返回顺序逐项执行，工具报错作为结果回传，供模型自行决定如何处理。每批完成后在同一事务中保存会话、文件和进度。暂停、超时或中途失权时放弃未提交批次。手动模式下，模型最终回答只结束本次运行。外部流程应在改变任务状态前读取并保存所需文件，再通过原有提交与验收流程交付。任务版本改变、离职或权限失效后，不再通过上述入口返回旧工作区。

### 长任务恢复（H06）

- 每轮从任务快照重新构建原文和约束。工具历史按完整批次从新到旧保留，目标为 256 KiB。最新一批始终完整保留，单批超过 8 MiB 时拒绝提交。更早的记录只向模型提供最近 8 个被压缩批次的摘要，包括每批最后 512 个字符的进度、工具名、路径和执行状态，以及当前工作区文件名。需要时员工可以重新读取文件。
- 同一运行内按工具调用 ID 去重。已处理的 ID 和相同工具、参数再次出现时跳过，混合批次中的新调用继续执行。同一 ID 改用其他工具或参数、同一批次内重复 ID 都会拒绝整批。新 ID 视为新操作。压缩后私有会话仍保留旧 ID 和调用指纹。
- 调度器重启后从 PostgreSQL 的最后一个已提交批次继续。就绪任务自动调度，等待或失败的任务仍需恢复。中断时未提交的工作区改动不保留，后续可以重新执行该批次。

### 自主交付（H07）

应用迁移至 [0018](migrations/0018_delivery_events.sql) 并配置模型网关后，所有者在 `POST /owner/v1/tasks` 中将 `"autonomous":true` 与 `brief`、`candidate`、`objective`、`criteria` 一起提交。省略该字段时沿用手动流程。子任务继承根任务的选择。

1. 调度器按任务状态自动接单。需要启动会时，负责人和在职直属员工各发言一次，系统汇总为纪要。负责人根据当前团队和任务说明分派工作包，缺人时仍需处理增员申请。启动会按 H08 自动预约。
2. 规划可以用 `"depends_on":[0]` 表示等待第一个工作包验收通过，索引从 0 开始，只能引用前面的包。依赖限制该包的执行和整合，允许负责人提前规划、招聘。跨包传值时，在下游包声明 `"bindings":[{"source":0,"output":"answer","input":"number","kind":"integer","required_at":"integrate"}]`。两包都要有 brief，source 指向前面的包，output 必须是该包声明的交付项。类型支持 integer 和 text。execute 阶段的输入在上游验收后提供给执行人，整包转派时一并传递。需要并行制作、最后填数时用 integrate，无需再加 depends_on。
3. 叶子任务按 `brief.outputs` 的名称提取同名工作文件，其他交付项由员工在最终回答中给出，例如 `{"progress":"已完成","outputs":{"数量":12}}`。文件交付项应保留完整文件名。同名文件优先。若明确提交的文件引用与字段对应（如 `"result_svg":"result.svg"`），系统从本次工作区读取 SVG 正文并验证 XML 根元素。文件缺失或内容无效时允许补正一次，未声明的其他文件不会自动提交。
4. 直接负责人对提交快照作出通过或退回决定。退回只重新调度原负责人的任务，附带退回意见和上次交付。子任务全部验收后，父任务负责人整合已验收版本，逐级向上提交。自动流程不会代替人类所有者批准根任务。
5. 所有者可用 `GET /owner/v1/tasks/{id}/submission` 读取根任务交付，用 `?version=提交版本号` 查看历史快照，再通过 `POST /owner/v1/tasks/{id}/review` 验收或退回。退回整合结果不会重开已验收的子任务。

### 会议预约与邀请（H08）

公司全天 24 小时运行。工作日、节假日和日报提醒不会限制预约或任务执行。以下接口使用当前员工的任职凭证，发起人自动参会。

| 员工接口 | 用途 |
|---|---|
| `POST /employee/v1/meetings` | 创建会议，向每位受邀人的收件箱发送邀请 |
| `GET /employee/v1/meetings` | 查看本人的待回复、已确认和进行中会议。`participants` 包含待回复者，`accepted` 为已确认者 |
| `POST /employee/v1/meetings/{id}/accept` | 受邀人确认参加 |
| `POST /employee/v1/meetings/{id}/decline` | 受邀人拒绝或退出，释放本人时段 |
| `POST /employee/v1/meetings/{id}/cancel` | 发起人取消会议，释放所有时段并通知其他参会人 |

预约示例中的 `invitees` 填受邀人的任职 UUID，时间使用带时区的 RFC 3339 格式。

```json
{
  "kind": "coordination",
  "topic": "确认交付接口",
  "starts_at": "2030-06-02T01:00:00+08:00",
  "ends_at": "2030-06-02T01:20:00+08:00",
  "invitees": ["c4942772-6232-49fa-bc02-e46053ac83f7"]
}
```

- 支持启动会 `kickoff`、协调会 `coordination`、交付会 `delivery` 和临时会议 `ad_hoc`。预约必须在未来，回复和取消仅限会前。待回复邀请也会占用时段。任一参会人发生时间重叠或前后间隔不足 5 分钟时，整笔预约返回 HTTP 409。
- 普通预约在时段内由调度器为发起人和已确认且在职的来宾各安排一轮发言。无人确认时不启动。会议在下一次取工作时优先，不中断已经发出的模型请求。重复轮询不会重复派发，过期后不再启动发言。需要配置模型网关。
- H07 强制启动会由调度器为负责人和在职直属员工寻找最早的共同空档，预留 15 分钟，自动确认。发言完成后登记纪要再派单。提前结束时按纪要登记时间释放剩余时段，5 分钟间隔从实际结束时算起。普通预约不会替代强制启动会。通用会议的多轮讨论和决议跟踪留待后续实现。

### 自主任务的事件唤醒（H09）

调度器轮询数据库中的任务状态。普通消息只进入收件箱，不会触发模型回复。系统按任务版本、任职和工作阶段复用已有运行。

- **招聘与开会**　空团队的负责人先规划用人需求。存在待处理的招聘申请时不召开启动会。员工到岗且申请处理完成后，系统自动安排有直属员工参与的启动会，随后按最新花名册规划。审批仍归所有者。
- **整项委派**　只有一个工作包时，负责人只需选择执行人。系统原样传递上级授权的需求、目标、验收条件和交付项。执行人自主选择实现方法。管理者没有一线执行工具，无法直接提交未分派的自主制作任务。验收时可查看提交快照中首个 SVG 的只读渲染图。
- **交付接口**　绑定为 `required_at=integrate` 的值不阻塞前期规划和制作。比如整合阶段的整数输入 `speech_number` 在文本成果中用 `{{speech_number}}` 标出位置。整项交付通过后，系统复制已验收的快照并填入授权整数，保留原快照，不再要求模型重写同一份文件。数学等上游任务将整数放入约定字段，说明写入 `progress`。
- **正式阻塞**　自主子任务的执行人可用 `{"action":"block","progress":"具体缺口"}` 报告阻塞。直接负责人收到待处理工作，选择 `resolve` 给出答复或 `wait` 等待。答复只恢复对应执行人的工作并保留其工作区。连续报告相同阻塞，或对未变化的交付物重复提出相同退回意见时，运行进入等待。根任务仍由所有者处理。

真实自主测试开始后只观察、记录和事后评估，不指挥员工、不补充答案或创作建议、不手动唤醒、不代审批。需要所有者决策时如实记录等待状态。隔离数据库和模拟网关的回归用例只验证程序行为。

### 隔离与限制

- 每个运行有独立的相对路径文本工作区，最多 128 个 UTF-8 文件，内容合计 2 MiB。目录根据文件名生成。工作文件保存在 PostgreSQL，不直接映射到宿主机。
- 用 `company-file:文件UUID` 在任务中明确引用部门或公司共享文件。员工按需读取，服务每轮重新检查访问权限，只在本轮网关请求中展开文件内容，合计最多 256 KiB。私人文件不会被该工具公开。先前已合法读取并复制到其他文本中的内容无法追溯撤回。
- Docker 每次命令使用新的非特权用户容器，无网络、无宿主目录挂载，根文件系统只读。当前工作区通过标准输入输出传递，保留文本修改，不保留进程或环境变量。命令限时 25 秒，输出截到 32 KiB，容器限制 1 CPU、256 MiB 内存、48 个进程。镜像和 Docker 引擎须由可信部署方管理。沙箱不可用时不在宿主机执行命令。
- 网关的工具调用上下文只在本次工作续作期间保留，完成后清除历史并保留工作文件。未结束的会话可能包含敏感数据，数据库与备份应限制访问。运行超时仍受 `RUNTIME_TIMEOUT_SECONDS` 控制。
- [离线集成测试](apps/server/src/runtime.rs) 以回环模拟网关和独立 PostgreSQL schema 验证跨进程续作、工具去重和暂停恢复。测试需要 `TEST_DATABASE_URL`，无需模型密钥。此版本不包含通用 MCP 客户端。

## 第六阶段 · 共享模型时间片调度

默认不开启推理。参照 [.env.example](.env.example) 设置服务进程环境变量，重启生效。每个数据库只启用一个调度实例，并发限制在单进程内生效。

| 配置 | 默认值 | 用途 |
|---|---|---|
| RUNTIME_MODEL_URL | 空 | 完整 HTTP Chat Completions 接口地址，只用于受信任的本地或内网网关，HTTP 本身不加密 |
| RUNTIME_MODEL | 空 | 开启推理时指定模型名 |
| RUNTIME_MODEL_KEY | 空 | 可选 Bearer 凭据，避免写入仓库 |
| RUNTIME_CONCURRENCY | 2 | 共享槽位数 |
| RUNTIME_SLICE_SECONDS | 300 | 员工连续决策时间，已发出的请求可跨片完成 |
| RUNTIME_TIMEOUT_SECONDS | 180 | 单次请求超时，独立于时间片 |

可信调用方通过 [RuntimeStore](crates/application/src/runtime.rs) 的 `enqueue(任职, Work)` 提交工作，按任职和返回的 ID 调用 `status` 读取结果。旧版执行任务仍使用 JSON 进度协议，例如 `{"action":"continue","progress":"接口已确认，下一步编写测试"}`。

| 工作阶段 | 模型获得的业务输入 |
|---|---|
| Meeting | 可共享完整原题，讨论职责、人员、接口和交接 |
| Plan | 本任务目标、验收条件、启动会状态、在职直属员工的任职 ID 与岗位，用于委派和提出增员需求 |
| Execute | 本人已接手的叶子任务、授权原文和必要交付要求。部门负责人和带在职下属的管理者不能进入此模式 |
| Review | 直接验收人获得指定任务的交付物和验收约定 |
| Integrate | 父任务负责人获得已全部验收完成的直接子任务交付物 |
| Reflect | 仅已完成任务的执行人可发起，读取本任务和正式成果，不自动写入记忆 |

任务阶段只接收任务 ID。创建子任务时应把必要的输入和接口写在本项约定中，不能整段复制原始需求或会议聊天。系统不会自动附加会议记录、兄弟任务或其他员工的推理。运行时分别保存进度，任务版本、责任或任职失效后不再调度旧工作。迁移前没有阶段标记的旧工作保留，须按新入口重新发起。

规划阶段单独返回结构化分工方案。例如团队缺人时，负责人可提出以下需求。

```json
{"packages":[{"owner":{"vacancy":"组合数学工程师"},"objective":"独立求解并自检","criteria":"给出可验证的上下界证明"}]}
```

人员齐备时，每包的 `owner` 改为 `{"report":"在职直属员工的任职 UUID"}`。负责人本人不能成为执行人。首次方案不合法时只回传校验原因，允许模型修正一次。终检重新核对在职关系。存在空缺、尚未登记必要的启动会纪要或已有子任务时，整份方案保留为 `waiting`，不重复或部分派单。空缺只表达用人需求，不自动招聘。

人员到位后，原任务版本未变可用 `resume` 刷新人员名单。登记启动会纪要等操作会改变版本，此时用新版本重新发起规划。首次分工满足条件后，系统在同一事务内保存进度、创建子任务提议并记录历史。手动模式下员工自行接受或协商，父任务负责人负责验收。

每步结果写入 PostgreSQL。同一员工有多项工作仍只占一个槽位。`continue` 可在剩余时间内继续，时间片到期或一次会议发言后重新排队。`done` 完成该次运行，业务任务仍需单独验收。`wait`、超时或响应格式错误会让出槽位，等待或失败后用 `resume(任职, ID)` 在原上下文恢复。补充工作范围时先协商修订任务，再按新版本入队。重启后从最近一次成功保存的进度继续，未保存的推理可能重复。

Token 用量取自响应的 usage，缺失时不累加。调度不限制 Token、模型调用次数或费用。模型持续返回 continue 时会一直轮转。测试台不限制工具轮次，工作区容量限制仍有效。

执行 `python -X utf8 tests/runtime.py` 可用临时 PostgreSQL 和回环模拟网关验证轮转、超时和重启恢复。

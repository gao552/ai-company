# 数据库迁移

从工作区根目录启动服务，默认执行 `migrations/` 下的 SQLx 迁移。SQLx 管理事务和 `_sqlx_migrations` 记录。已执行的迁移保持不变，后续变更请新增按版本递增的 SQL 文件。

`0001_initial_schema.sql` 沿用[参考 DDL](../docs/stage1_schema.sql) 的九张业务表、索引和约束，并增加触发器拒绝改写、删除或清空审计记录。迁移不创建账号、公司或示例数据。

`0002_owner_credentials.sql` 增加唯一人类所有者标识和令牌到期时间。已有公司的所有者在升级时自动标记。初始化或轮换令牌使用独立的本地管理命令。受限运行角色需要读取凭证和人类主体，PostgreSQL 的 FOR SHARE 行锁还需要相关表至少一列的 UPDATE 权限。管理命令应使用单独的管理角色。

本地开发可用数据库所有者执行迁移。分离迁移角色和应用角色时，先以迁移角色运行迁移，再以应用角色设置 `RUN_MIGRATIONS=false` 启动。应用角色需要 schema 的 USAGE 权限，审计表仅授予 SELECT、INSERT，其他表按业务需要授权。应用角色不应拥有表。

组织写入由 `OrganizationStore::begin` 打开事务，锁定已有公司。首次初始化使用唯一索引处理并发创建。调用方在同一事务内完成业务校验、写入和 `append_audit`，全部成功后调用 `commit`。发生错误时调用 `rollback` 或直接返回错误并丢弃事务。

`0003_approvals.sql` 增加审批制度、申请、节点和事件四张表。运行角色需要这四张表的 SELECT 和 INSERT 权限，以及前三张表的 UPDATE 权限。申请的原始内容和制度快照由触发器保护，事件只允许追加。升级不会自动启用任何强制审批。

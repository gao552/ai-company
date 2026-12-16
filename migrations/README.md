# 数据库迁移

从工作区根目录启动服务，默认执行 `migrations/` 下的 SQLx 迁移。SQLx 管理事务和 `_sqlx_migrations` 记录。已执行的迁移保持不变，后续变更请新增按版本递增的 SQL 文件。

`0001_initial_schema.sql` 沿用[参考 DDL](../docs/stage1_schema.sql) 的九张业务表、索引和约束，并增加触发器拒绝改写、删除或清空审计记录。迁移不创建账号、公司或示例数据。

本地开发可用数据库所有者执行迁移。分离迁移角色和应用角色时，先以迁移角色运行迁移，再以应用角色设置 `RUN_MIGRATIONS=false` 启动。应用角色需要 schema 的 USAGE 权限，审计表仅授予 SELECT、INSERT，其他表按业务需要授权。应用角色不应拥有表。

组织写入由 `OrganizationStore::begin` 打开事务，锁定已有公司。首次初始化使用唯一索引处理并发创建。调用方在同一事务内完成业务校验、写入和 `append_audit`，全部成功后调用 `commit`。发生错误时调用 `rollback` 或直接返回错误并丢弃事务。

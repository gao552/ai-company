# 数据库迁移

T03 将在这里加入第一阶段 SQLx migration 文件。

服务启动时会根据 `RUN_MIGRATIONS` 调用 SQLx Migrator。没有 `.sql` 文件时仍会检查或创建 `_sqlx_migrations` 表，需要相应权限。T03 加入 `.sql` 后，必须使用真实 PostgreSQL 运行迁移并验证约束，不能只做编译检查。

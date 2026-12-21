mod company;
mod config;
mod console;
mod demo;
mod embedding;
mod runtime;
mod study;

use std::net::SocketAddr;
use std::sync::Arc;

use ai_company_api::{router, AppState};
use ai_company_application::calendar::CalendarStore;
use ai_company_application::HealthProbe;
use ai_company_persistence::Database;
use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();

    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["training-practice"] {
        let mut input: serde_json::Value = serde_json::from_reader(std::io::stdin().lock())?;
        let mut files = serde_json::from_value(input["files"].take())?;
        let harness = ai_company_harness::Harness::new(
            std::env::var("RUNTIME_SANDBOX_IMAGE")
                .ok()
                .filter(|s| !s.is_empty()),
            1,
        )?;
        let response = match harness
            .practice(
                &mut files,
                input["tool"].as_str().context("missing tool")?,
                &input["args"],
            )
            .await
        {
            Ok(result) => serde_json::json!({"files":files,"result":result}),
            Err(error) => serde_json::json!({"error":error.to_string()}),
        };
        println!("{response}");
        return Ok(());
    }
    if args == ["training-window"] {
        let model = runtime::Settings::load()?.context("training model unavailable")?;
        return model.study_window().await;
    }
    if args == ["training-turn"] {
        let input: serde_json::Value = serde_json::from_reader(std::io::stdin().lock())?;
        let model = runtime::Settings::load()?.context("training model unavailable")?;
        let images: Vec<_> = ["jpeg", "png"]
            .into_iter()
            .filter_map(|kind| {
                input[kind]
                    .as_str()
                    .map(|data| ai_company_harness::runtime::RuntimeImage {
                        mime_type: format!("image/{kind}"),
                        base64_data: data.to_string(),
                    })
            })
            .collect();
        let answer = model
            .assess(
                None,
                None,
                input["instruction"]
                    .as_str()
                    .context("missing instruction")?,
                &runtime::prompt_json(&input["material"]),
                &images,
            )
            .await?;
        println!("{answer}");
        return Ok(());
    }
    if args == ["preflight-sandbox"] {
        let settings = runtime::Settings::load()?.context("runtime model settings unavailable")?;
        let report = settings
            .preflight(true)
            .await
            .context("employee sandbox preflight failed")?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("project") {
        let store = ai_company_harness::project_store::ProjectStore::from_env()?;
        match args.get(1).map(String::as_str) {
            Some("init") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let mut name: Option<String> = None;
                let mut i = 3;
                while i < args.len() {
                    match args[i].as_str() {
                        "--name" => {
                            name =
                                Some(args.get(i + 1).context("--name requires a value")?.clone());
                            i += 2;
                        }
                        other => anyhow::bail!("unknown project init option: {other}"),
                    }
                }
                let (layout, meta, created) = store.init_or_open(&id, name.as_deref())?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "created": created,
                        "layout": layout,
                        "metadata": meta,
                    }))?
                );
            }
            Some("list") => {
                let projects = store.list_projects()?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "projects_root": store.projects_root(),
                        "projects": projects,
                    }))?
                );
            }
            Some("status") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let (layout, meta) = store.load_metadata(&id)?;
                let usage = store.disk_usage(&id)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "layout": layout,
                        "metadata": meta,
                        "usage": usage,
                    }))?
                );
            }
            Some("clean-cache") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let report = store.clean_rebuildable_cache(&id)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            _ => anyhow::bail!(
                "usage: project <init <id> [--name ...] | list | status <id> | clean-cache <id>>"
            ),
        }
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("artifact") {
        let resolve_store =
            |project: Option<&str>| -> Result<ai_company_harness::artifact_store::ArtifactStore> {
                if let Some(pid) = project {
                    let pstore = ai_company_harness::project_store::ProjectStore::from_env()?;
                    let (layout, _) = pstore.load_metadata(pid)?;
                    ai_company_harness::artifact_store::ArtifactStore::new(layout.artifacts_dir)
                } else {
                    let fallback = std::env::current_dir()
                        .unwrap_or_else(|_| std::path::PathBuf::from("."))
                        .join("target")
                        .join("artifacts");
                    ai_company_harness::artifact_store::ArtifactStore::from_env_or(fallback)
                }
            };
        let mut project_id: Option<String> = None;
        let mut positional = Vec::new();
        let mut i = 2;
        while i < args.len() {
            if args[i] == "--project" {
                project_id = Some(
                    args.get(i + 1)
                        .context("--project requires a project id")?
                        .clone(),
                );
                i += 2;
            } else {
                positional.push(args[i].clone());
                i += 1;
            }
        }
        let store = resolve_store(project_id.as_deref())?;
        match args.get(1).map(String::as_str) {
            Some("capture") => {
                let dir = positional
                    .first()
                    .map(std::path::PathBuf::from)
                    .context("usage: artifact capture <dir> [--project <id>]")?;
                let manifest = store.capture_directory(
                    &dir,
                    &ai_company_harness::artifact_store::CaptureOptions::default(),
                )?;
                println!("{}", serde_json::to_string_pretty(&manifest)?);
            }
            Some("verify") => {
                let mid = positional
                    .first()
                    .context("usage: artifact verify <manifest_id> [--project <id>]")?;
                let report = store.verify_manifest(mid)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            Some("materialize") => {
                let mid = positional
                    .first()
                    .context("usage: artifact materialize <manifest_id> <dest_dir> [--project <id>]")?;
                let dest = positional
                    .get(1)
                    .map(std::path::PathBuf::from)
                    .context("usage: artifact materialize <manifest_id> <dest_dir> [--project <id>]")?;
                let report = store.materialize_manifest(mid, &dest)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            Some("inspect") => {
                let mid = positional
                    .first()
                    .context("usage: artifact inspect <manifest_id> [--project <id>]")?;
                let manifest = store.load_manifest(mid)?;
                println!("{}", serde_json::to_string_pretty(&manifest)?);
            }
            _ => anyhow::bail!(
                "usage: artifact <capture <dir> | verify <manifest_id> | materialize <manifest_id> <dest_dir> | inspect <manifest_id>> [--project <id>]"
            ),
        }
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("repo") {
        let pstore = ai_company_harness::project_store::ProjectStore::from_env()?;
        let load_repo = |project_id: &str| -> Result<ai_company_harness::git_repo::ProjectGitRepo> {
            let (layout, _) = pstore.load_metadata(project_id)?;
            ai_company_harness::git_repo::ProjectGitRepo::from_layout(&layout)
        };
        match args.get(1).map(String::as_str) {
            Some("init") => {
                anyhow::ensure!(args.len() == 3, "usage: repo init <project_id>");
                let id = ai_company_harness::project_store::require_project_id(args.get(2).map(String::as_str))?;
                let (layout, _, _) = pstore.init_or_open(&id, None)?;
                let repo = ai_company_harness::git_repo::ProjectGitRepo::from_layout(&layout)?;
                let baseline = repo.commit_custom_baseline(&Default::default(), "Initialize project workspace")?;
                println!("{}", serde_json::to_string_pretty(&baseline)?);
            }
            Some("status") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let status = load_repo(&id)?.status()?;
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
            Some("worktree-create") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let slot_id = args
                    .get(3)
                    .context("usage: repo worktree-create <project_id> <slot_id> <branch> --owner <id>")?
                    .clone();
                let branch = args
                    .get(4)
                    .context("usage: repo worktree-create <project_id> <slot_id> <branch> --owner <id>")?
                    .clone();
                let mut owner_id = slot_id.clone();
                let mut base_ref: Option<String> = None;
                let mut allowed_prefixes: Vec<String> = Vec::new();
                let mut allow_protected_paths = false;
                let mut i = 5;
                while i < args.len() {
                    match args[i].as_str() {
                        "--owner" => {
                            owner_id = args
                                .get(i + 1)
                                .context("--owner requires a value")?
                                .clone();
                            i += 2;
                        }
                        "--base" => {
                            base_ref = Some(
                                args.get(i + 1)
                                    .context("--base requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--allow-path" => {
                            allowed_prefixes.push(
                                args.get(i + 1)
                                    .context("--allow-path requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--allow-protected" => {
                            allow_protected_paths = true;
                            i += 1;
                        }
                        other => anyhow::bail!("unknown repo worktree-create option: {other}"),
                    }
                }
                let rec = load_repo(&id)?.create_worktree(
                    &ai_company_harness::git_repo::WorktreeCreateOptions {
                        slot_id,
                        branch,
                        owner_id,
                        base_ref,
                        allowed_prefixes,
                        allow_protected_paths,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&rec)?);
            }
            Some("commit") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let slot_id = args
                    .get(3)
                    .context("usage: repo commit <project_id> <slot_id> --message <msg>")?
                    .clone();
                let mut opts = ai_company_harness::git_repo::CommitWorktreeOptions::default();
                let mut i = 4;
                while i < args.len() {
                    match args[i].as_str() {
                        "--message" | "-m" => {
                            opts.message = args
                                .get(i + 1)
                                .context("--message requires a value")?
                                .clone();
                            i += 2;
                        }
                        "--allow-empty" => {
                            opts.allow_empty = true;
                            i += 1;
                        }
                        other => anyhow::bail!("unknown repo commit option: {other}"),
                    }
                }
                let repo = load_repo(&id)?;
                let committed = repo.commit_worktree(&slot_id, &opts)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "commit": committed,
                    }))?
                );
            }
            Some("merge-check") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let branch = args
                    .get(3)
                    .context("usage: repo merge-check <project_id> <branch> [--target main]")?;
                let mut target: Option<String> = None;
                let mut i = 4;
                while i < args.len() {
                    match args[i].as_str() {
                        "--target" => {
                            target = Some(
                                args.get(i + 1)
                                    .context("--target requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        other => anyhow::bail!("unknown repo merge-check option: {other}"),
                    }
                }
                let report = load_repo(&id)?.check_merge_conflicts(branch, target.as_deref())?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            Some("merge") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let branch = args
                    .get(3)
                    .context("usage: repo merge <project_id> <branch> [--target main] [--strategy abort|keep|ours|theirs]")?;
                let mut opts = ai_company_harness::git_repo::MergeOptions::into_main(branch);
                let mut i = 4;
                while i < args.len() {
                    match args[i].as_str() {
                        "--target" => {
                            opts.target_branch = Some(
                                args.get(i + 1)
                                    .context("--target requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--strategy" => {
                            let s = args
                                .get(i + 1)
                                .context("--strategy requires abort|keep|ours|theirs")?;
                            opts.strategy = match s.as_str() {
                                "abort" => {
                                    ai_company_harness::git_repo::ConflictStrategy::AbortAndReport
                                }
                                "keep" => {
                                    ai_company_harness::git_repo::ConflictStrategy::KeepForResolution
                                }
                                "ours" => ai_company_harness::git_repo::ConflictStrategy::Ours,
                                "theirs" => ai_company_harness::git_repo::ConflictStrategy::Theirs,
                                _ => anyhow::bail!("invalid strategy: {s}"),
                            };
                            i += 2;
                        }
                        "--publish-as" => {
                            opts.publish_as = Some(
                                args.get(i + 1)
                                    .context("--publish-as requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--published-by" => {
                            opts.published_by = Some(
                                args.get(i + 1)
                                    .context("--published-by requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        other => anyhow::bail!("unknown repo merge option: {other}"),
                    }
                }
                let report = load_repo(&id)?.merge_branch(&opts)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            Some("rollback") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let commit = args
                    .get(3)
                    .context("usage: repo rollback <project_id> <commit> [--branch main] [--mode revert|reset]")?;
                let mut branch: Option<String> = None;
                let mut mode = ai_company_harness::git_repo::RollbackMode::RevertCommit;
                let mut i = 4;
                while i < args.len() {
                    match args[i].as_str() {
                        "--branch" => {
                            branch = Some(
                                args.get(i + 1)
                                    .context("--branch requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--mode" => {
                            let m = args.get(i + 1).context("--mode requires revert|reset")?;
                            mode = match m.as_str() {
                                "revert" => ai_company_harness::git_repo::RollbackMode::RevertCommit,
                                "reset" => ai_company_harness::git_repo::RollbackMode::ResetToCommit,
                                _ => anyhow::bail!("invalid rollback mode: {m}"),
                            };
                            i += 2;
                        }
                        other => anyhow::bail!("unknown repo rollback option: {other}"),
                    }
                }
                let report = load_repo(&id)?.rollback_branch(branch.as_deref(), commit, mode)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            Some("publish") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let commit = args
                    .get(3)
                    .context("usage: repo publish <project_id> <commit> --name <ref_name>")?;
                let mut name: Option<String> = None;
                let mut branch: Option<String> = None;
                let mut by = "owner".to_owned();
                let mut note: Option<String> = None;
                let mut i = 4;
                while i < args.len() {
                    match args[i].as_str() {
                        "--name" => {
                            name = Some(
                                args.get(i + 1)
                                    .context("--name requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--branch" => {
                            branch = Some(
                                args.get(i + 1)
                                    .context("--branch requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--by" => {
                            by = args.get(i + 1).context("--by requires a value")?.clone();
                            i += 2;
                        }
                        "--note" => {
                            note = Some(
                                args.get(i + 1)
                                    .context("--note requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        other => anyhow::bail!("unknown repo publish option: {other}"),
                    }
                }
                let ref_name = name.context("--name is required")?;
                let rec = load_repo(&id)?.publish_commit(&ref_name, commit, branch, &by, note)?;
                println!("{}", serde_json::to_string_pretty(&rec)?);
            }
            Some("reconstruct") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let commit = args
                    .get(3)
                    .context("usage: repo reconstruct <project_id> <commit_or_ref> <dest_dir> [--caller <id>]")?;
                let dest = args
                    .get(4)
                    .map(std::path::PathBuf::from)
                    .context("usage: repo reconstruct <project_id> <commit_or_ref> <dest_dir>")?;
                let mut caller: Option<String> = None;
                let mut i = 5;
                while i < args.len() {
                    match args[i].as_str() {
                        "--caller" => {
                            caller = Some(
                                args.get(i + 1)
                                    .context("--caller requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        other => anyhow::bail!("unknown repo reconstruct option: {other}"),
                    }
                }
                let auth = match caller {
                    Some(caller_id) => {
                        ai_company_harness::git_repo::ReconstructionAuth::OwnerOrPublished {
                            caller_id,
                        }
                    }
                    None => ai_company_harness::git_repo::ReconstructionAuth::PublishedOnly,
                };
                let rec = load_repo(&id)?.reconstruct_commit(commit, &dest, &auth)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "reconstruct": rec,
                    }))?
                );
            }
            Some("integrate") => {
                let id = ai_company_harness::project_store::require_project_id(
                    args.get(2).map(String::as_str),
                )?;
                let mut slot_id = format!(
                    "int_{}",
                    &ai_company_domain::EmploymentId::generate()
                        .into_uuid()
                        .simple()
                        .to_string()[..8]
                );
                let mut branches: Vec<String> = Vec::new();
                let mut target: Option<String> = None;
                let mut publish_as: Option<String> = None;
                let mut i = 3;
                while i < args.len() {
                    match args[i].as_str() {
                        "--branch" => {
                            branches.push(
                                args.get(i + 1)
                                    .context("--branch requires a branch name or commit")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--slot" => {
                            slot_id = args
                                .get(i + 1)
                                .context("--slot requires a value")?
                                .clone();
                            i += 2;
                        }
                        "--target" => {
                            target = Some(
                                args.get(i + 1)
                                    .context("--target requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        "--publish-as" => {
                            publish_as = Some(
                                args.get(i + 1)
                                    .context("--publish-as requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        other => anyhow::bail!("unknown repo integrate option: {other}"),
                    }
                }
                anyhow::ensure!(
                    !branches.is_empty(),
                    "usage: repo integrate <project_id> --branch <b1> [--branch <b2>...] [--slot <id>] [--target main] [--publish-as <name>]"
                );
                let (layout, _) = pstore.load_metadata(&id)?;
                let repo = ai_company_harness::git_repo::ProjectGitRepo::from_layout(&layout)?;
                let art_store =
                    ai_company_harness::artifact_store::ArtifactStore::new(layout.artifacts_dir)?;
                let mut inputs = Vec::new();
                for br in branches {
                    let sha = repo.resolve_rev(&br)?;
                    inputs.push(ai_company_harness::integration::IntegrationBranchInput {
                        label: br.clone(),
                        commit: sha,
                        branch: Some(br),
                    });
                }
                let mut cfg = ai_company_harness::integration::IntegrationWorkspaceConfig::new(
                    slot_id,
                    "integrator",
                    inputs,
                );
                cfg.publish_to_target = target;
                cfg.publish_as = publish_as;
                let report = ai_company_harness::integration::run_controlled_integration(
                    &repo,
                    Some(&art_store),
                    &cfg,
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                anyhow::ensure!(report.passed, "{}", report.summary);
            }
            _ => anyhow::bail!(
                "usage: repo <init | status | worktree-create | commit | merge-check | merge | rollback | publish | reconstruct | integrate> ..."
            ),
        }
        return Ok(());
    }
    let config = config::Config::from_env()?;
    anyhow::ensure!(
        config.host.is_loopback(),
        "local management requires a loopback HOST"
    );
    tracing::info!(
        host = %config.host,
        port = config.port,
        "starting ai-company-server"
    );

    let database = Database::connect(&config.database_url, config.database_max_connections)
        .await
        .context("failed to connect to PostgreSQL")?
        .with_training_root(std::env::var_os("AI_COMPANY_TRAINING_ROOT").map(Into::into))
        .with_output_store(Arc::new(runtime::Workspace));

    let database = study::EmployeeTools::configure(database)?;

    if args == ["seed-demo"] {
        anyhow::ensure!(
            database.is_demo_database().await?,
            "seed-demo requires a dedicated database with a name ending in _demo"
        );
    }

    if config.run_migrations {
        database
            .migrate(&config.migrations_dir)
            .await
            .with_context(|| {
                format!(
                    "failed to run migrations from {}",
                    config.migrations_dir.display()
                )
            })?;
        tracing::info!(
            migrations_dir = %config.migrations_dir.display(),
            "migrations are up to date"
        );
    }

    match args.as_slice() {
        [] => database.import_training(None).await,
        [cmd] if cmd == "seed-demo" => return demo::seed(&database).await,
        [cmd, name] if cmd == "init-owner" && !name.trim().is_empty() => {
            println!(
                "{}",
                database
                    .init_owner(name)
                    .await
                    .context("owner initialization failed")?
            );
            return Ok(());
        }
        [cmd] if cmd == "rotate-token" => {
            println!("{}", database.rotate_owner_token().await?);
            return Ok(());
        }
        [cmd] if cmd == "revoke-token" => {
            database.revoke_owner_tokens().await?;
            return Ok(());
        }
        _ => anyhow::bail!("expected init-owner <name>, rotate-token, revoke-token or seed-demo"),
    }
    let addr = SocketAddr::new(config.host, config.port);
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind {addr}"))?;
    database.interrupt_unfinished_work().await?;
    let database = Arc::new(database.with_embeddings(embedding::load()));
    let health: Arc<dyn HealthProbe> = database.clone();
    let app = router(AppState::new(health))
        .merge(ai_company_api::management(database.clone()))
        .merge(ai_company_api::employee_tools(database.clone()))
        .merge(ai_company_api::owner_tasks(database.clone()))
        .merge(console::routes());

    tracing::info!(%addr, "ai-company-server is listening");

    // A company remains operational even without a configured inference worker.
    let company = tokio::spawn(company::run(database.clone()));
    let workers = tokio::spawn(start_workers(database.clone()));
    let calendar = tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(60));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            if let Err(error) = database.schedule_reports(chrono::Utc::now()).await {
                tracing::error!(%error, "failed to schedule daily report reminders");
            }
        }
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server stopped unexpectedly")?;
    calendar.abort();
    company.abort();
    workers.abort();

    Ok(())
}

pub async fn start_workers(db: Arc<Database>) {
    let config = match runtime::Settings::load() {
        Ok(Some(settings)) => settings,
        Ok(None) => {
            tracing::info!("model workers disabled, company scheduler active");
            return;
        }
        Err(error) => {
            tracing::error!(%error,"model configuration invalid, workers disabled");
            return;
        }
    };
    match config.preflight(false).await {
        Ok(report) => tracing::info!(%report,"employee sandbox preflight passed"),
        Err(error) => {
            tracing::error!(%error,"employee sandbox preflight failed, workers disabled");
            return;
        }
    }
    runtime::run(db, config).await;
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "failed to install SIGTERM handler");
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("shutdown signal received");
}

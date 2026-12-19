mod config;
mod console;
mod demo;
mod runtime;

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
    if args == ["training-turn"] {
        let input: serde_json::Value = serde_json::from_reader(std::io::stdin().lock())?;
        let model = runtime::Settings::load()?.context("training model unavailable")?;
        let answer = model
            .assess(
                input["instruction"]
                    .as_str()
                    .context("missing instruction")?,
                &input["material"].to_string(),
                &[],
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
                let mut engine_lock: Option<String> = None;
                let mut i = 3;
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
                        "--engine-lock" => {
                            engine_lock = Some(
                                args.get(i + 1)
                                    .context("--engine-lock requires a value")?
                                    .clone(),
                            );
                            i += 2;
                        }
                        other => anyhow::bail!("unknown project init option: {other}"),
                    }
                }
                let (layout, meta, created) =
                    store.init_or_open(&id, name.as_deref(), engine_lock.as_deref())?;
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
                let include_engine = args[3..].iter().any(|a| a == "--include-engine-caches");
                let report = store.clean_rebuildable_cache(&id, include_engine)?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            _ => anyhow::bail!(
                "usage: project <init <id> [--name ...] [--engine-lock ...] | list | status <id> | clean-cache <id> [--include-engine-caches]>"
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
    if args == ["probe-tools"] {
        let all_godot = ai_company_harness::godot::discover_all_godot(None, &[]).await;
        let selected = ai_company_harness::godot::discover_godot(None, &[], None).await;
        let payload = serde_json::json!({
            "godot_installations": all_godot,
            "selected_godot": selected.as_ref().ok(),
            "selection_error": selected.as_ref().err().map(|e| format!("{e:#}")),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        if selected.is_err() {
            anyhow::bail!("no matching Godot installation found");
        }
        return Ok(());
    }
    if args == ["preflight-godot"] {
        let godot = ai_company_harness::godot::discover_godot(None, &[], None).await?;
        let ws_root = std::env::var("RUNTIME_DSH_WORKSPACE_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("ai-company-godot-preflight"));
        let dsh_pair = ai_company_harness::dsh::discover_dsh_executable().and_then(|exe| {
            let url = ai_company_harness::dsh::resolve_bin_js_url_for(&exe).ok()?;
            let runner = ai_company_harness::dsh::resolve_windows_acl_runner_for(&url).ok()?;
            Some((exe, runner))
        });
        let report = ai_company_harness::godot::run_minimal_godot_preflight(
            &godot,
            &ws_root,
            dsh_pair.as_ref().map(|(e, r)| (e.as_path(), r.as_path())),
        )
        .await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("verify-godot") {
        let project_dir = args
            .get(1)
            .map(std::path::PathBuf::from)
            .context("usage: verify-godot <project_dir> [--script res://...] [--version-lock 4.8] [--confined] [--no-main-scene]")?;
        let mut options = ai_company_harness::godot::GodotVerifyOptions::default();
        let mut confined = false;
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "--script" => {
                    let s = args
                        .get(i + 1)
                        .context("--script requires a res://... argument")?;
                    options.logic_scripts.push(s.clone());
                    i += 2;
                }
                "--version-lock" => {
                    let v = args
                        .get(i + 1)
                        .context("--version-lock requires a version constraint")?;
                    options.version_lock = Some(v.clone());
                    i += 2;
                }
                "--confined" => {
                    confined = true;
                    i += 1;
                }
                "--no-main-scene" => {
                    options.run_main_scene = false;
                    i += 1;
                }
                "--no-check-scripts" => {
                    options.check_all_gd_scripts = false;
                    i += 1;
                }
                other => anyhow::bail!("unknown verify-godot option: {other}"),
            }
        }
        let meta_lock = ai_company_harness::godot::parse_project_godot_meta(&project_dir)
            .ok()
            .and_then(|m| m.version_lock);
        let lock_for_discovery = options.version_lock.as_deref().or(meta_lock.as_deref());
        let godot =
            ai_company_harness::godot::discover_godot(None, &[], lock_for_discovery).await?;
        #[cfg(windows)]
        struct TempRootCleanup(Option<std::path::PathBuf>);
        #[cfg(windows)]
        impl Drop for TempRootCleanup {
            fn drop(&mut self) {
                if let Some(dir) = self.0.take() {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        #[cfg(windows)]
        let (_verify_tmp_guard, mode) = if confined {
            let exe = ai_company_harness::dsh::discover_dsh_executable()
                .context("--confined requires local DSH Desktop / DeepSeek Harness")?;
            let url = ai_company_harness::dsh::resolve_bin_js_url_for(&exe)?;
            let runner = ai_company_harness::dsh::resolve_windows_acl_runner_for(&url)?;
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let temp_root = std::env::temp_dir().join(format!(
                "ai-company-godot-verify-tmp-{}-{stamp}",
                std::process::id()
            ));
            (
                TempRootCleanup(Some(temp_root.clone())),
                ai_company_harness::godot::GodotExecutionMode::WindowsAclSandbox {
                    dsh_exe: exe,
                    runner_js: runner,
                    temp_root,
                },
            )
        } else {
            (
                TempRootCleanup(None),
                ai_company_harness::godot::GodotExecutionMode::Direct,
            )
        };
        #[cfg(not(windows))]
        let mode = {
            let _ = confined;
            ai_company_harness::godot::GodotExecutionMode::Direct
        };
        let report =
            ai_company_harness::godot::verify_godot_project(&godot, &project_dir, &mode, &options)
                .await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        anyhow::ensure!(report.passed, "{}", report.summary);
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

    let database = Arc::new(
        Database::connect(&config.database_url, config.database_max_connections)
            .await
            .context("failed to connect to PostgreSQL")?,
    );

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
        [] => {}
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
    let health: Arc<dyn HealthProbe> = database.clone();
    let app = router(AppState::new(health))
        .merge(ai_company_api::management(database.clone()))
        .merge(ai_company_api::employee_tools(database.clone()))
        .merge(ai_company_api::owner_tasks(database.clone()))
        .merge(console::routes());

    let runtime_settings = runtime::Settings::load()?;
    if let Some(settings) = &runtime_settings {
        let report = settings
            .preflight(false)
            .await
            .context("employee sandbox preflight failed")?;
        tracing::info!(%report, "employee sandbox preflight passed");
    }

    let addr = SocketAddr::new(config.host, config.port);
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind {addr}"))?;
    tracing::info!(%addr, "ai-company-server is listening");

    let scheduler =
        runtime_settings.map(|settings| tokio::spawn(runtime::run(database.clone(), settings)));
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
    if let Some(scheduler) = scheduler {
        scheduler.abort();
    }

    Ok(())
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

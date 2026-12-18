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
                input["instruction"].as_str().context("missing instruction")?,
                &input["material"].to_string(),
                &[],
            )
            .await?;
        println!("{answer}");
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

    let addr = SocketAddr::new(config.host, config.port);
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind {addr}"))?;
    tracing::info!(%addr, "ai-company-server is listening");

    let scheduler = runtime::Settings::load()?
        .map(|settings| tokio::spawn(runtime::run(database.clone(), settings)));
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

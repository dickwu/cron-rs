use cron_rs::{api, cli, config, db, event_bus, event_poller, pruner, runner, sweeper, systemd};

use std::sync::Arc;

use clap::Parser;
use cli::{Cli, Commands};
use tracing::{info, warn};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialize tracing subscriber
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Daemon { host, port } => {
            // Load config
            let mut config = config::Config::load()?;
            if let Some(host) = host {
                config.host = host;
            }
            if let Some(port) = port {
                config.port = port;
            }

            config.validate_for_daemon()?;

            // Create database and run migrations
            let database = db::Database::new(&config.db_path).await?;
            database.run_migrations().await?;

            if let Err(err) = systemd::unit_gen::ensure_lock_dir(&config.db_path.to_string_lossy())
            {
                warn!("Failed to prepare cron-rs lock directory: {}", err);
            }

            // Create systemd manager
            let systemd: Arc<dyn systemd::SystemdManager> =
                Arc::new(systemd::Systemctl::new(&config)?);

            // Real-time event bus for SSE; fed by both the in-process API
            // handlers and a poller that watches the runs/tasks tables so
            // we also pick up runs created by the separate `cron-rs run`
            // process.
            let event_bus = event_bus::new(256);
            let db_arc = Arc::new(database);
            event_poller::spawn(db_arc.clone(), event_bus.clone());
            pruner::spawn(db_arc.clone());
            pruner::spawn_legacy_output_conversion(db_arc.clone());

            // Orphan sweep: marks runs whose runner died as crashed, once at
            // startup and then periodically. Live runs survive daemon restarts.
            sweeper::spawn(db_arc.clone(), systemd.clone());

            // Create app state
            let state = api::AppState {
                db: db_arc,
                systemd,
                config: Arc::new(config.clone()),
                event_bus,
                dashboard_cache: Arc::new(tokio::sync::RwLock::new(
                    api::dashboard::DashboardCache::default(),
                )),
            };

            // Build router
            let app = api::router(state);

            // Start server
            let addr = format!("{}:{}", config.host, config.port);
            info!("Starting cron-rs daemon on {}", addr);
            let listener = tokio::net::TcpListener::bind(&addr).await?;
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await?;
        }
        Commands::Init {
            username,
            password,
            password_stdin,
            force,
            host,
            port,
            config_dir,
            db_path,
        } => {
            cli::init::run_init(cli::init::InitOptions {
                username,
                password,
                password_stdin,
                force,
                host,
                port,
                config_dir,
                db_path,
            })
            .await?;
        }
        Commands::Login {
            username,
            password_stdin,
        } => {
            cli::client::run_login(username, password_stdin).await?;
        }
        Commands::Logout => {
            cli::client::run_logout()?;
        }
        Commands::Passwd {
            password_stdin,
            rotate_secret,
        } => {
            cli::init::run_passwd(password_stdin, rotate_secret)?;
        }
        Commands::Import {
            source,
            include_system,
            dry_run,
            enable,
        } => {
            cli::import::run_import(cli::import::ImportOptions {
                source,
                include_system,
                dry_run,
                enable,
            })
            .await?;
        }
        Commands::Service { command } => {
            cli::service::handle_service_command(command).await?;
        }
        Commands::Task { command } => {
            cli::task::handle_task_command(command).await?;
        }
        Commands::Hook { command } => {
            cli::hook::handle_hook_command(command).await?;
        }
        Commands::Runs { command } => {
            cli::runs::handle_runs_command(command).await?;
        }
        Commands::Status => {
            let config = config::Config::load()?;
            cli::task::show_status(&config).await?;
        }
        Commands::Doctor => {
            cli::doctor::run_doctor().await?;
        }
        Commands::Regenerate { rewrite_all } => {
            if rewrite_all {
                eprintln!(
                    "note: --rewrite-all is deprecated; regenerate always rewrites every unit"
                );
            }
            cli::doctor::run_regenerate().await?;
        }
        Commands::Run {
            task_id,
            task_name,
            db_path,
        } => {
            let exit_code = runner::run_task(&task_id, &task_name, &db_path).await?;
            std::process::exit(exit_code);
        }
    }

    Ok(())
}

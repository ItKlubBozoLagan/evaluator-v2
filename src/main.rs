use crate::environment::Environment;
use crate::state::AppState;
use crate::tracing::setup_tracing;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::{Mutex, Notify};
use ::tracing::{error, info, warn};

mod messages;
mod state;
mod tracing;

mod environment;
mod evaluate;
mod isolate;
mod redis_client;
mod util;

fn main() -> anyhow::Result<()> {
    if let Err(err) = Environment::init() {
        error!("Error initializing environment: {err}");
        return Err(anyhow::anyhow!("Error initializing environment"));
    }

    setup_tracing();

    if let Some(cache) = &Environment::get().compile_cache {
        cache.create_dir()?;
    }

    // only needed for testcases sent as links, inline ones work without it
    if let Err(err) = Environment::get().testcase_cache.create_dir() {
        warn!("failed to create the testcase cache directory: {err}");
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;

    rt.block_on(start())?;

    rt.shutdown_background();

    Ok(())
}

async fn start() -> anyhow::Result<()> {
    // TODO: doesn't wait for current evaluation to finish

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    tokio::select! {
        _ = entrypoint() => {},
        _ = tokio::signal::ctrl_c() => {
            info!("Shutting down");
        },
        _ = sigterm.recv() => {
            info!("Shutting down");
        }
    }

    Ok(())
}

async fn entrypoint() -> anyhow::Result<()> {
    info!("Starting...");

    let state = Arc::new(AppState {
        used_box_ids: Mutex::from(HashSet::new()),
        available_boxes_notify: Notify::new(),
    });

    let client = redis_client::build_client()?;

    info!("Started");

    info!(
        "Using max evaluations: {}",
        Environment::get().max_evaluations
    );

    messages::handler::handle_messages(state, client).await;

    Ok(())
}

//! The local API. Handlers translate between HTTP and [`router_engine`];
//! decisions about runs are made there, not here.
//!
//! The server listens on the loopback interface only. Every API request needs
//! the session token, and requests addressed to other host names or coming
//! from other origins are refused, so that web pages cannot reach it.

mod api;
mod assets;
mod events;
mod guard;

use axum::{
    Router, middleware,
    routing::{delete, get, post},
};
use router_engine::App;
use std::{net::Ipv4Addr, path::PathBuf, sync::Arc};
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Clone)]
pub(crate) struct AppState {
    app: App,
    /// Directory assumed when a request does not name a repository.
    directory: PathBuf,
    token: Arc<str>,
    port: u16,
    shutdown: CancellationToken,
    /// Runs driven by this server.
    runs: TaskTracker,
}

pub struct Server {
    listener: TcpListener,
    state: AppState,
}

impl Server {
    /// Binds to `port`, or to any free port if it is 0.
    pub async fn bind(app: App, directory: PathBuf, port: u16) -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let port = listener.local_addr()?.port();
        let token =
            uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string();
        let state = AppState {
            app,
            directory,
            token: token.into(),
            port,
            shutdown: CancellationToken::new(),
            runs: TaskTracker::new(),
        };
        Ok(Self { listener, state })
    }

    pub fn token(&self) -> &str {
        &self.state.token
    }

    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.state.port)
    }

    /// Address of the dashboard. The token is in the fragment, which browsers
    /// neither send nor log.
    pub fn url(&self) -> String {
        format!("{}/#token={}", self.origin(), self.token())
    }

    /// Serves until `stop` completes, then stops its runs so that they can be
    /// resumed later.
    pub async fn serve(
        self,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let shutdown = self.state.shutdown.clone();
        let runs = self.state.runs.clone();
        let signal = shutdown.clone();
        axum::serve(self.listener, router(self.state))
            .with_graceful_shutdown(async move {
                stop.await;
                signal.cancel();
            })
            .await?;
        shutdown.cancel();
        runs.close();
        runs.wait().await;
        Ok(())
    }
}

fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/health", get(api::health))
        .route("/runs", get(api::list_runs).post(api::create_run))
        .route("/runs/{id}", get(api::get_run))
        .route("/runs/{id}/diff", get(api::get_diff))
        .route("/runs/{id}/events", get(api::get_events))
        .route("/runs/{id}/decision", post(api::decide))
        .route("/runs/{id}/resume", post(api::resume))
        .route("/runs/{id}/cancel", post(api::cancel))
        .route("/runs/{id}/workspace", delete(api::clean))
        .route("/stats", get(api::stats))
        .route("/quota", get(api::quota))
        .route("/agents", get(api::agents))
        .route("/config", get(api::get_config).put(api::put_config))
        .route("/doctor", get(api::doctor))
        .route("/events", get(events::stream))
        .fallback(api::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard::authenticate,
        ));
    Router::new()
        .nest("/api", api)
        .fallback(get(assets::serve))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard::local_only,
        ))
        .with_state(state)
}

//! JSON endpoints.

use crate::AppState;
use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use router_core::{
    Capabilities, Config, Level, Role, RunRecord, config::ProviderConfig, run::RunRequest,
};
use router_engine::{Choice, Engine, EngineError, Execution};
use router_store::{RunView, StoreError};
use router_workspace::git::ChangedFile;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum ApiError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error("{0}")]
    BadRequest(String),
    #[error("a valid session token is required; open the address printed by `router serve`")]
    Unauthorized,
    #[error("{0}")]
    Forbidden(String),
    #[error("not found")]
    NotFound,
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        Self::Engine(error.into())
    }
}
impl From<JsonRejection> for ApiError {
    fn from(error: JsonRejection) -> Self {
        Self::BadRequest(error.body_text())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        use StatusCode as S;
        let status = match &self {
            Self::BadRequest(_) => S::BAD_REQUEST,
            Self::Unauthorized => S::UNAUTHORIZED,
            Self::Forbidden(_) => S::FORBIDDEN,
            Self::NotFound | Self::Engine(EngineError::Store(StoreError::NotFound(_))) => {
                S::NOT_FOUND
            }
            Self::Engine(EngineError::Store(
                StoreError::LeaseLost
                | StoreError::InvalidTransition { .. }
                | StoreError::Ambiguous(_),
            )) => S::CONFLICT,
            Self::Engine(EngineError::Store(_)) => S::INTERNAL_SERVER_ERROR,
            Self::Engine(_) => S::UNPROCESSABLE_ENTITY,
        };
        (status, Json(json!({"error": self.to_string()}))).into_response()
    }
}

type Result<T, E = ApiError> = std::result::Result<T, E>;

impl AppState {
    async fn find(&self, id: &str) -> Result<RunView> {
        Ok(self.app.store.find_run(id).await?)
    }

    /// Drives a run in the background; clients follow it through its events.
    fn drive(&self, engine: Engine, execution: Execution) -> RunRecord {
        let run = execution.run.clone();
        let (id, cancel) = (run.id, self.shutdown.child_token());
        self.runs.spawn(async move {
            if let Err(error) = engine.drive(execution, cancel).await {
                tracing::error!(run = %id, %error, "the run stopped unexpectedly");
            }
        });
        run
    }
}

pub(crate) async fn health() -> Json<Value> {
    Json(json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")}))
}

pub(crate) async fn not_found() -> ApiError {
    ApiError::NotFound
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<u32>,
}

pub(crate) async fn list_runs(
    State(s): State<AppState>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<RunView>>> {
    Ok(Json(
        s.app
            .store
            .list_runs(q.limit.unwrap_or(100).min(1000))
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewRun {
    task: String,
    repo: Option<PathBuf>,
    profile: Option<String>,
    role: Option<Role>,
    agent: Option<String>,
    #[serde(default)]
    role_agents: BTreeMap<Role, String>,
    model: Option<String>,
    max_cost_usd: Option<f64>,
    complexity: Option<Level>,
    risk: Option<Level>,
    /// Number of a GitHub issue to resolve; `task` may add to it.
    issue: Option<u64>,
    #[serde(default)]
    plan: bool,
    #[serde(default)]
    review: bool,
}

pub(crate) async fn create_run(
    State(s): State<AppState>,
    body: Result<Json<NewRun>, JsonRejection>,
) -> Result<(StatusCode, Json<RunRecord>)> {
    let Json(new) = body?;
    let repo = new.repo.unwrap_or_else(|| s.directory.clone());
    if !repo.is_absolute() {
        return Err(ApiError::BadRequest("repo must be an absolute path".into()));
    }
    let engine = s.app.engine(&repo).await?;
    let issue = match new.issue {
        Some(number) => Some(s.app.issue(&repo, number).await?),
        None => None,
    };
    let request = RunRequest {
        task: match &issue {
            Some(issue) => format!("Resolve issue #{}. {}", issue.number, new.task),
            None => new.task,
        },
        repo,
        profile: new
            .profile
            .unwrap_or_else(|| engine.config().default_profile.clone()),
        role: new.role,
        agent: new.agent,
        role_agents: new.role_agents,
        model: new.model,
        max_cost_usd: new.max_cost_usd,
        complexity: new.complexity,
        risk: new.risk,
        issue,
        plan: new.plan,
        review: new.review,
    };
    let execution = engine.submit(request).await?;
    Ok((StatusCode::CREATED, Json(s.drive(engine, execution))))
}

pub(crate) async fn get_run(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let view = s.find(&id).await?;
    let (id, store) = (view.run.id, &s.app.store);
    Ok(Json(json!({
        "run": view,
        "steps": store.steps(id).await?,
        "tests": store.tests(id).await?,
        "decisions": store.decisions(id).await?,
        // What a person has to accept explicitly to approve the change.
        "concerns": view.run.open_concerns(),
    })))
}

#[derive(Serialize)]
pub(crate) struct Diff {
    files: Vec<ChangedFile>,
    diff: String,
}

pub(crate) async fn get_diff(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Diff>> {
    let run = s.find(&id).await?.run;
    let (files, diff) = s.app.engine_for(&run).await?.diff(&run).await?;
    Ok(Json(Diff {
        files,
        diff: s.app.store.redactor().redact(&diff),
    }))
}

#[derive(Deserialize)]
pub(crate) struct EventsQuery {
    #[serde(default)]
    after: i64,
}

pub(crate) async fn get_events(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> Result<Json<Vec<router_core::Event>>> {
    let run = s.find(&id).await?.run;
    Ok(Json(
        s.app
            .store
            .events_after(q.after, Some(run.id), 1000)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(tag = "choice", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum DecisionBody {
    Approve {
        /// Required if the checks leave open whether the change is right.
        #[serde(default)]
        accept_concerns: bool,
        /// Open a pull request instead of merging locally.
        #[serde(default)]
        pull_request: bool,
    },
    Reject {
        comment: Option<String>,
    },
    RequestChanges {
        comment: String,
    },
}

pub(crate) async fn decide(
    State(s): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<DecisionBody>, JsonRejection>,
) -> Result<Json<RunRecord>> {
    let choice = match body?.0 {
        DecisionBody::Approve {
            accept_concerns,
            pull_request: true,
        } => Choice::PullRequest { accept_concerns },
        DecisionBody::Approve {
            accept_concerns: true,
            ..
        } => Choice::ApproveDespiteConcerns,
        DecisionBody::Approve { .. } => Choice::Approve,
        DecisionBody::Reject { comment } => Choice::Reject { comment },
        DecisionBody::RequestChanges { comment } if comment.trim().is_empty() => {
            return Err(ApiError::BadRequest("say which changes you want".into()));
        }
        DecisionBody::RequestChanges { comment } => Choice::RequestChanges { comment },
    };
    let run = s.find(&id).await?.run;
    let engine = s.app.engine_for(&run).await?;
    let execution = engine.decide(run.id, choice).await?;
    Ok(Json(s.drive(engine, execution)))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ResumeBody {
    /// New limit for the cost of the whole run.
    max_cost_usd: Option<f64>,
}

pub(crate) async fn resume(
    State(s): State<AppState>,
    Path(id): Path<String>,
    body: Result<Option<Json<ResumeBody>>, JsonRejection>,
) -> Result<Json<RunRecord>> {
    let limit = body?.unwrap_or_default().0.max_cost_usd;
    let run = s.find(&id).await?.run;
    let engine = s.app.engine_for(&run).await?;
    let execution = engine.resume_with(run.id, limit).await?;
    Ok(Json(s.drive(engine, execution)))
}

pub(crate) async fn cancel(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let run = s.find(&id).await?.run;
    let cancelled = s.app.engine_for(&run).await?.cancel(run.id).await?;
    Ok(Json(json!({"cancelled": cancelled})))
}

pub(crate) async fn clean(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let run = s.find(&id).await?.run;
    let removed = s.app.engine_for(&run).await?.clean(run.id, false).await?;
    Ok(Json(json!({"removed": removed})))
}

pub(crate) async fn stats(State(s): State<AppState>) -> Result<Json<router_store::Stats>> {
    Ok(Json(s.app.store.stats().await?))
}

/// What is known already; asking the agents takes a moment and is left to runs
/// and to `router quota`.
pub(crate) async fn quota(
    State(s): State<AppState>,
) -> Result<Json<Vec<router_core::quota::Observation>>> {
    Ok(Json(s.app.store.quota().await?))
}

#[derive(Serialize)]
struct AgentInfo<'a> {
    #[serde(flatten)]
    config: &'a router_core::config::AgentConfig,
    capabilities: Capabilities,
    probe: Option<router_agents::Probe>,
}

/// Configured agents with their capabilities and current availability.
pub(crate) async fn agents(State(s): State<AppState>) -> Result<Json<Value>> {
    let config = s.app.config(Some(&s.directory)).await?.config;
    let registry = s.app.registry(&config);
    let mut probes = registry.probe(config.agents.keys().cloned()).await;
    let agents: BTreeMap<_, _> = config
        .agents
        .iter()
        .map(|(id, agent)| {
            let capabilities = registry
                .get(id)
                .map(|a| a.capabilities())
                .unwrap_or_default();
            (
                id,
                AgentInfo {
                    config: agent,
                    capabilities,
                    probe: probes.remove(id),
                },
            )
        })
        .collect();
    Ok(Json(json!(agents)))
}

/// A provider without header values, which may contain credentials.
fn public_provider(provider: &ProviderConfig) -> Value {
    let key_set = provider
        .api_key_env
        .as_ref()
        .map(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()));
    json!({
        "base_url": provider.base_url,
        "api_key_env": provider.api_key_env,
        "api_key_set": key_set,
        "streaming": provider.streaming,
        "tools": provider.tools,
        "timeout_secs": provider.timeout_secs,
        "headers": provider.headers.keys().collect::<Vec<_>>(),
    })
}

pub(crate) async fn get_config(State(s): State<AppState>) -> Result<Json<Value>> {
    let loaded = s.app.config(Some(&s.directory)).await?;
    let c = &loaded.config;
    let providers: BTreeMap<_, _> = c
        .providers
        .iter()
        .map(|(id, p)| (id, public_provider(p)))
        .collect();
    let file = &s.app.paths.config_file;
    Ok(Json(json!({
        "directory": s.directory,
        "default_profile": c.default_profile,
        "profiles": c.profiles,
        "providers": providers,
        "limits": c.limits,
        "permissions": c.permissions,
        "verify": c.verify,
        "sources": loaded.sources,
        "untrusted": loaded.untrusted,
        "file": file,
        "text": tokio::fs::read_to_string(file).await.unwrap_or_default(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewConfig {
    text: String,
}

/// Replaces the global configuration file, if the new content is valid.
pub(crate) async fn put_config(
    State(s): State<AppState>,
    body: Result<Json<NewConfig>, JsonRejection>,
) -> Result<Json<Value>> {
    let text = body?.0.text;
    Config::load(&[("configuration".into(), text.clone())]).map_err(EngineError::from)?;
    let file = &s.app.paths.config_file;
    let failed = |e: std::io::Error| ApiError::BadRequest(format!("{}: {e}", file.display()));
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(failed)?;
    }
    // Written beside the target and renamed, so a crash cannot truncate it.
    let temporary = file.with_extension("toml.new");
    tokio::fs::write(&temporary, text).await.map_err(failed)?;
    tokio::fs::rename(&temporary, file).await.map_err(failed)?;
    get_config(State(s)).await
}

pub(crate) async fn doctor(State(s): State<AppState>) -> Json<Vec<router_engine::doctor::Check>> {
    Json(s.app.doctor(&s.directory).await)
}

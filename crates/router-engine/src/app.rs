//! Locations, configuration layers and trust in project configuration.

use crate::engine::{Engine, EngineError};
use router_agents::{Registry, Setup, find_node_worker};
use router_core::{Config, redact::Redactor, run::Issue};
use router_store::Store;
use router_workspace::{Repo, github::GitHub};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone)]
pub struct Paths {
    pub config_file: PathBuf,
    pub data: PathBuf,
}

impl Paths {
    /// Platform conventions, overridable with `ROUTER_CONFIG_DIR` and
    /// `ROUTER_DATA_DIR`.
    pub fn from_env() -> Result<Self, EngineError> {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let home = || var("HOME").or_else(|| var("USERPROFILE"));
        let place = |own: &str, platform: Option<PathBuf>| {
            var(own)
                .or_else(|| platform.map(|p| p.join("agent-router")))
                .ok_or_else(|| {
                    EngineError::Setup(format!("no home directory was found; set {own}"))
                })
        };
        let (config, data) = if cfg!(windows) {
            (var("APPDATA"), var("LOCALAPPDATA"))
        } else if cfg!(target_os = "macos") {
            let support = home().map(|h| h.join("Library/Application Support"));
            (support.clone(), support)
        } else {
            (
                var("XDG_CONFIG_HOME").or_else(|| home().map(|h| h.join(".config"))),
                var("XDG_DATA_HOME").or_else(|| home().map(|h| h.join(".local/share"))),
            )
        };
        Ok(Self {
            config_file: place("ROUTER_CONFIG_DIR", config)?.join("config.toml"),
            data: place("ROUTER_DATA_DIR", data)?,
        })
    }

    pub fn database(&self) -> PathBuf {
        self.data.join("router.db")
    }
    pub fn worktrees(&self) -> PathBuf {
        self.data.join("worktrees")
    }
    /// Briefs exported for people.
    pub fn handoffs(&self) -> PathBuf {
        self.data.join("handoffs")
    }
    pub fn project_config(repo: &Path) -> PathBuf {
        repo.join(".router").join("config.toml")
    }
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub sources: Vec<PathBuf>,
    /// A project file that exists but was ignored, because the user has not
    /// agreed to its current content.
    pub untrusted: Option<PathBuf>,
}

#[derive(Clone)]
pub struct App {
    pub paths: Paths,
    pub store: Store,
}

impl App {
    pub async fn open(paths: Paths) -> Result<Self, EngineError> {
        let config = load(&[&paths.config_file])?.0;
        Self::with(paths, &config).await
    }

    /// Also works if the configuration does not, to find out why.
    pub async fn open_to_examine(paths: Paths) -> Result<Self, EngineError> {
        match load(&[&paths.config_file]) {
            Ok((config, _)) => Self::with(paths, &config).await,
            Err(_) => Self::with(paths, &Config::default()).await,
        }
    }

    async fn with(paths: Paths, config: &Config) -> Result<Self, EngineError> {
        create_private_dir(&paths.data)
            .map_err(|e| EngineError::Setup(format!("{}: {e}", paths.data.display())))?;
        let redactor = Redactor::from_env(&config.secret_env_names());
        let store = Store::open(&paths.database(), redactor).await?;
        Ok(Self { paths, store })
    }

    /// Effective configuration, for a repository or outside of one.
    pub async fn config(&self, repo: Option<&Path>) -> Result<LoadedConfig, EngineError> {
        let global = self.paths.config_file.as_path();
        let project = repo.map(Paths::project_config).filter(|p| p.is_file());
        let mut untrusted = None;
        let mut files = vec![global];
        if let Some(project) = &project {
            // A cloned repository must not be able to choose which programs
            // run here just by containing a configuration file.
            if self
                .store
                .is_config_trusted(&key(project), &digest(project)?)
                .await?
            {
                files.push(project);
            } else {
                untrusted = Some(project.clone());
            }
        }
        let (config, sources) = load(&files)?;
        Ok(LoadedConfig {
            config,
            sources,
            untrusted,
        })
    }

    /// Agrees to the current content of the repository's configuration.
    pub async fn trust_project_config(&self, repo: &Path) -> Result<PathBuf, EngineError> {
        let path = Paths::project_config(repo);
        if !path.is_file() {
            return Err(EngineError::Setup(format!(
                "{} does not exist",
                path.display()
            )));
        }
        load(&[&path])?;
        self.store
            .trust_config(&key(&path), &digest(&path)?)
            .await?;
        Ok(path)
    }

    /// Reads an issue with the user's own GitHub program.
    pub async fn issue(&self, directory: &Path, number: u64) -> Result<Issue, EngineError> {
        let repo = Repo::discover(directory).await?;
        let program = self.config(Some(repo.root())).await?.config.runtime.gh;
        Ok(GitHub { program }.issue(repo.root(), number).await?)
    }

    pub fn registry(&self, config: &Config) -> Registry {
        let setup = Setup {
            handoffs: self.paths.handoffs(),
            node_worker: find_node_worker(config),
        };
        Registry::from_config(config, &setup)
    }

    /// An engine configured for one repository.
    pub async fn engine(&self, repo: &Path) -> Result<Engine, EngineError> {
        // Work from the top of the repository even when started below it.
        let root = Repo::discover(repo).await.map(|r| r.root().to_path_buf());
        let loaded = self.config(Some(root.as_deref().unwrap_or(repo))).await?;
        if let Some(path) = &loaded.untrusted {
            tracing::warn!(
                "ignoring {}; review it and run `router config trust`",
                path.display()
            );
        }
        let registry = self.registry(&loaded.config);
        // The project may name further variables that hold secrets.
        let redactor = Redactor::from_env(&loaded.config.secret_env_names());
        Ok(Engine::new(
            self.store.redacting_with(redactor),
            Arc::new(loaded.config),
            registry,
            self.paths.worktrees(),
        ))
    }

    /// The engine for an existing run.
    pub async fn engine_for(&self, run: &router_core::RunRecord) -> Result<Engine, EngineError> {
        self.engine(&run.request.repo).await
    }
}

fn load(files: &[&Path]) -> Result<(Config, Vec<PathBuf>), EngineError> {
    let mut layers = Vec::new();
    let mut sources = Vec::new();
    for file in files {
        match std::fs::read_to_string(file) {
            Ok(text) => {
                layers.push((file.display().to_string(), text));
                sources.push(file.to_path_buf());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(EngineError::Setup(format!("{}: {e}", file.display()))),
        }
    }
    Ok((Config::load(&layers)?, sources))
}

fn key(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn digest(path: &Path) -> Result<String, EngineError> {
    let bytes =
        std::fs::read(path).map_err(|e| EngineError::Setup(format!("{}: {e}", path.display())))?;
    Ok(sha256(&bytes))
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

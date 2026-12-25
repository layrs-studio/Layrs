//! One disposable installation on the test PostgreSQL endpoint: a database of
//! its own, a restricted runtime role, a CAS root and the routes the server
//! binary serves. Each test binary uses only a part of it.
#![allow(dead_code)]
#[path = "api.rs"]
pub mod api;
use api::Api;
use axum::{Router, http::StatusCode};
use layrs_server::{
    collaboration::{self, CollaborationHttpState},
    config::ServerConfig,
    identity::{BootstrapRequest, Credentials, PgIdentity, Session, random_secret},
    installation,
    v3::{ProductionV3Facade, V3HttpLimits, V3HttpState},
};
use layrs_store_server::v3::*;
use layrs_sync::v3::PrincipalId;
use serde_json::json;
use sqlx::{
    Executor, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{
    collections::BTreeMap,
    ops::Deref,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

pub const PASSWORD: &str = "correct horse battery staple";

/// A database of its own, and the login roles made for it.
pub struct Database {
    admin: PgPool,
    options: PgConnectOptions,
    pub name: String,
    roles: Vec<String>,
}

impl Database {
    pub async fn create(label: &str) -> Self {
        let url = std::env::var("LAYRS_TEST_DATABASE_URL").expect("set disposable admin URL");
        let options = PgConnectOptions::from_str(&url).unwrap();
        let admin = connect(options.clone(), 2).await;
        let name = format!("layrs_{label}_{}", uuid::Uuid::new_v4().simple());
        execute(&admin, format!("CREATE DATABASE {name}")).await;
        // Whether a table this small is read whole depends on when autovacuum
        // passed: `rows_read` counts what a query has no index for.
        let indexed = format!("ALTER DATABASE {name} SET enable_seqscan=off");
        execute(&admin, indexed).await;
        Self {
            options: options.database(&name),
            admin,
            name,
            roles: vec![],
        }
    }

    /// Connections of the owner.
    pub async fn connect(&self, connections: u32) -> PgPool {
        connect(self.options.clone(), connections).await
    }

    /// A login role without any right yet, dropped with the database.
    pub async fn login(&mut self, label: &str) -> PgConnectOptions {
        let role = format!("{label}_{}", uuid::Uuid::new_v4().simple());
        let password = random_secret();
        execute(
            &self.admin,
            format!("CREATE ROLE {role} LOGIN PASSWORD '{password}'"),
        )
        .await;
        let options = self.options.clone().username(&role).password(&password);
        self.roles.push(role);
        options
    }

    /// The writer role of an initialized installation, dropped with the database.
    pub async fn writer(&mut self, owner: &PgPool) -> String {
        let writer: String =
            sqlx::query_scalar("SELECT writer_role_name FROM schema_metadata WHERE singleton_id=1")
                .fetch_one(owner)
                .await
                .unwrap();
        self.roles.push(writer.clone());
        writer
    }

    pub async fn drop(self) {
        execute(
            &self.admin,
            format!("DROP DATABASE {} WITH (FORCE)", self.name),
        )
        .await;
        for role in self.roles {
            execute(&self.admin, format!("DROP ROLE {role}")).await;
        }
        self.admin.close().await;
    }
}

async fn connect(options: PgConnectOptions, connections: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(connections)
        .connect_with(options)
        .await
        .unwrap()
}

async fn execute(pool: &PgPool, statement: String) {
    pool.execute(statement.as_str()).await.unwrap();
}

/// Rows of `tables` read so far, once every connection of `pool` has reported
/// its own.
pub async fn rows_read(pool: &PgPool, tables: &[&str]) -> i64 {
    let connections = (0..pool.options().get_max_connections()).map(|_| pool.acquire());
    for mut connection in futures_util::future::try_join_all(connections)
        .await
        .unwrap()
    {
        let report = "SELECT pg_stat_force_next_flush()";
        connection.execute(report).await.unwrap();
    }
    let read = "SELECT sum(seq_tup_read+coalesce(idx_tup_fetch,0))::BIGINT \
        FROM pg_stat_user_tables WHERE relname=ANY($1)";
    let read = sqlx::query_scalar(read).bind(tables);
    read.fetch_one(pool).await.unwrap()
}

/// Every variable a server needs; `extra` replaces or completes them.
pub fn variables(name: &str, root: &Path, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut variables = BTreeMap::from([
        ("LAYRS_PUBLIC_URL".into(), format!("https://{name}.example")),
        ("LAYRS_DATABASE_URL".into(), "postgres://unused".into()),
        ("LAYRS_CAS_ROOT".into(), root.display().to_string()),
        ("LAYRS_DEPLOYMENT_ID".into(), format!("deployment:{name}")),
        ("LAYRS_STORE_ID".into(), format!("store:{name}")),
        ("LAYRS_SIGNING_KEY".into(), random_secret()),
        ("LAYRS_BOOTSTRAP_SECRET".into(), random_secret()),
    ]);
    for (name, value) in extra {
        variables.insert((*name).into(), (*value).into());
    }
    variables
}

/// A Space without its first Layer. A missing Workspace is created with it.
pub fn new_space(workspace: &str, slug: &str, name: &str) -> ProvisionSpaceRequest {
    ProvisionSpaceRequest {
        context_id: None,
        workspace_slug: workspace.into(),
        space_slug: slug.into(),
        name: name.into(),
        initial_layer: None,
    }
}

/// The repository the server binary opens for `config`.
pub async fn repository(pool: &PgPool, config: &ServerConfig) -> PgV3Repository {
    let cas = Arc::new(CatalogedFsCas::new(
        config.store_id.clone(),
        FsServerCas::open(&config.cas_root, CasLimits::default())
            .await
            .unwrap(),
    ));
    PgV3Repository::new(
        pool.clone(),
        cas.clone(),
        CapabilityCodec::new(&config.signing_key).unwrap(),
        Arc::new(PgPolicyAuthorizer::new(pool.clone(), cas)),
    )
}

pub async fn identity(pool: &PgPool, config: &ServerConfig) -> Arc<PgIdentity> {
    let identity = PgIdentity::new(
        pool.clone(),
        config.deployment_id.clone(),
        config.public_url.as_str().into(),
    );
    Arc::new(identity.await.unwrap())
}

pub fn facade(
    repository: &PgV3Repository,
    identity: &Arc<PgIdentity>,
    config: &ServerConfig,
) -> ProductionV3Facade {
    ProductionV3Facade::new(
        repository.clone(),
        identity.clone(),
        EventCursorCodec::new(&config.signing_key).unwrap(),
        config.public_url.clone(),
    )
}

/// The synchronisation, identity and collaboration routes.
pub fn router(
    repository: &PgV3Repository,
    identity: &Arc<PgIdentity>,
    config: &ServerConfig,
) -> Router {
    let facade = Arc::new(facade(repository, identity, config));
    layrs_server::v3::router(V3HttpState::new(facade, V3HttpLimits::default()))
        .merge(identity.as_ref().clone().router())
        .merge(collaboration(repository, identity))
}

pub fn collaboration(repository: &PgV3Repository, identity: &Arc<PgIdentity>) -> Router {
    collaboration::router(CollaborationHttpState::new(
        repository.clone(),
        identity.clone(),
    ))
}

pub struct Installation {
    database: Database,
    pub root: PathBuf,
    pub variables: BTreeMap<String, String>,
    pub config: ServerConfig,
    /// Connections of the owner, to prepare or check rows directly.
    pub maintenance: PgPool,
    /// Connections of the restricted role the server runs as.
    pub pool: PgPool,
    pub identity: Arc<PgIdentity>,
}

impl Installation {
    pub async fn new(name: &str, extra: &[(&str, &str)]) -> Self {
        let mut database = Database::create(name).await;
        let maintenance = database.connect(12).await;
        let root = std::env::temp_dir().join(&database.name);
        std::fs::create_dir(&root).unwrap();
        let variables = variables(name, &root, extra);
        let config = ServerConfig::parse(&variables).unwrap();
        installation::initialize(&maintenance, &config)
            .await
            .unwrap();
        let runtime = database.login("layrs_runtime").await;
        let writer = database.writer(&maintenance).await;
        let grant = format!("GRANT {writer} TO {}", runtime.get_username());
        execute(&database.admin, grant).await;
        let pool = connect(runtime, 12).await;
        let identity = identity(&pool, &config).await;
        Self {
            database,
            root,
            variables,
            config,
            maintenance,
            pool,
            identity,
        }
    }

    /// Creates the administrator, Alice.
    pub async fn bootstrap(&self) -> Session {
        let request = BootstrapRequest {
            secret: self.config.bootstrap_secret.clone().unwrap(),
            login: "alice@example.com".into(),
            password: PASSWORD.into(),
            display_name: "Alice".into(),
        };
        self.identity.bootstrap(request).await.unwrap()
    }

    /// Creates an account through the API as `owner`, then signs it in.
    pub async fn account(&self, owner: &Api, name: &str) -> Account {
        let login = format!("{}@example.com", name.to_lowercase());
        let request = json!({"login":login,"password":PASSWORD,"displayName":name});
        let created = owner
            .post("/v3/auth/accounts", request)
            .await
            .expect(StatusCode::CREATED);
        let credentials = Credentials {
            login,
            password: PASSWORD.into(),
        };
        let session = self.identity.login(credentials).await.unwrap();
        assert_eq!(created["principalId"], session.principal_id.as_str());
        Account {
            principal_id: session.principal_id,
            api: owner.with_token(&session.access_token),
        }
    }

    pub async fn principal(&self, id: &PrincipalId) -> PrincipalContext {
        load_principal_context(&self.pool, id).await.unwrap()
    }

    pub async fn repository(&self) -> PgV3Repository {
        repository(&self.pool, &self.config).await
    }

    pub fn facade(&self, repository: &PgV3Repository) -> ProductionV3Facade {
        facade(repository, &self.identity, &self.config)
    }

    pub fn router(&self, repository: &PgV3Repository) -> Router {
        router(repository, &self.identity, &self.config)
    }

    pub fn collaboration(&self, repository: &PgV3Repository) -> Router {
        collaboration(repository, &self.identity)
    }

    pub async fn close(self) {
        self.pool.close().await;
        self.maintenance.close().await;
        self.database.drop().await;
        std::fs::remove_dir_all(self.root).unwrap();
    }
}

/// A signed-in account calling a router.
pub struct Account {
    pub principal_id: PrincipalId,
    api: Api,
}

impl Account {
    pub fn new(router: &Router, session: Session) -> Self {
        Self {
            principal_id: session.principal_id,
            api: Api::new(router, &session.access_token),
        }
    }
}

impl Deref for Account {
    type Target = Api;
    fn deref(&self) -> &Api {
        &self.api
    }
}

use axum::{Json, Router, extract::State, http::StatusCode, middleware, routing::get};
use layrs_core::scm::SpaceId;
use layrs_server::{
    backup::{self, LocalPgBackupTools},
    collaboration::{self, CollaborationHttpState},
    config::ServerConfig,
    identity::{PgIdentity, random_secret},
    installation, retention,
    storage_budget::{self, StorageMonitor, StorageReport, StorageThresholds},
    telemetry::{self, Telemetry},
    v3::{self, ProductionV3Facade, V3HttpLimits, V3HttpState},
    webhooks::{WebhookPolicy, WebhookService},
};
use layrs_store_server::v3::{
    CapabilityCodec, CasLimits, CatalogedFsCas, EventCursorCodec, FsCasMaintenance, FsServerCas,
    PgPolicyAuthorizer, PgV3Repository, TrustedLensKeys, schema,
};
use serde_json::json;
use sqlx::{Connection, PgPool, postgres::PgPoolOptions};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let words: Vec<_> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["--help" | "-h", ..] => print_help(),
        ["new-secret"] => println!("{}", random_secret()),
        ["healthcheck"] => healthcheck()?,
        [] | ["serve"] => serve().await?,
        ["initialize"] => initialize().await?,
        ["recover-password", login, file] => recover_password(login, file).await?,
        ["backup", directory] => create_backup(directory).await?,
        ["verify-backup", directory] => {
            let manifest = backup::verify_backup(Path::new(directory)).await?;
            print(&json!({"event":"backup_verified","objects":manifest.objects.len()}))?;
        }
        ["restore", directory] => restore_backup(directory).await?,
        ["storage-budget", space @ ..] if space.len() <= 1 => {
            let (_, report) = storage_report(space.first().copied()).await?;
            print(&report)?;
        }
        ["storage-check", space @ ..] if space.len() <= 1 => {
            let Ok((pool, report)) = storage_report(space.first().copied()).await else {
                monitor_unavailable()
            };
            print(&report)?;
            pool.close().await;
            std::process::exit(report.severity.exit_code());
        }
        ["retention-audit"] => {
            let (config, pool) = connect().await?;
            print(&retention::audit(&pool, &config, Default::default()).await?)?;
        }
        ["retention-preflight"] => retention_preflight().await?,
        ["gc-plan", _] | ["gc-apply" | "gc-resume" | "gc-restore" | "gc-purge", _, _] => {
            let (config, pool) = connect().await?;
            print(&retention::gc::command(&pool, &config, &args).await?)?;
        }
        _ => return Err("unknown or incomplete server command; use --help".into()),
    }
    Ok(())
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn print_help() {
    println!(
        "Layrs native server\nUsage: layrs-server [serve|initialize|new-secret|healthcheck]\n       layrs-server recover-password LOGIN PASSWORD_FILE\n       layrs-server [backup|verify-backup|restore] DIRECTORY\n\nRequired: LAYRS_PUBLIC_URL (HTTPS), LAYRS_DATABASE_URL[_FILE], LAYRS_CAS_ROOT,\nLAYRS_DEPLOYMENT_ID, LAYRS_STORE_ID, LAYRS_SIGNING_KEY[_FILE].\nFirst initialize: LAYRS_BOOTSTRAP_SECRET[_FILE]. See deploy/selfhost/README.md."
    );
    println!("       layrs-server [storage-budget|storage-check] [SPACE_ID]");
    println!("       layrs-server retention-audit (read-only filesystem/CAS inventory)");
    println!("       layrs-server gc-plan BACKUP_DIRECTORY");
    println!("       layrs-server gc-{{apply,resume,restore,purge}} PLAN_ID BACKUP_DIRECTORY");
    println!(
        "       layrs-server retention-preflight (exclusive cooperative CAS fence, no deletion)"
    );
}

async fn connect() -> Result<(ServerConfig, PgPool)> {
    let config = ServerConfig::from_env()?;
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .acquire_timeout(Duration::from_secs(10))
        // Only a connection that stayed idle has to prove it is still alive.
        .test_before_acquire(false)
        .before_acquire(|connection, meta| {
            Box::pin(async move {
                if meta.idle_for >= Duration::from_secs(1) {
                    connection.ping().await?;
                }
                Ok(true)
            })
        })
        // Compiling a plan takes longer than any of these short queries runs.
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SET jit=off").execute(connection).await?;
                Ok(())
            })
        })
        .connect(&config.database_url)
        .await
        .map_err(|_| "cannot connect to configured PostgreSQL database")?;
    Ok((config, pool))
}

/// Connects to an installation whose files are not those of a restore cut short.
async fn connect_complete() -> Result<(ServerConfig, PgPool)> {
    let (config, pool) = connect().await?;
    if config.cas_root.join(backup::RESTORE_MARKER).exists() {
        return Err(
            "unfinished restore: server stays non-serving; retain evidence and diagnose".into(),
        );
    }
    Ok((config, pool))
}

async fn initialize() -> Result<()> {
    let (config, pool) = connect_complete().await?;
    installation::initialize(&pool, &config).await?;
    grant_runtime_role(&pool).await?;
    println!("{{\"event\":\"installation_ready\",\"protocol\":\"layrs.sync.v3\"}}");
    Ok(())
}

async fn create_backup(directory: &str) -> Result<()> {
    let (config, pool) = connect().await?;
    let tools = Arc::new(LocalPgBackupTools);
    let manifest = backup::create_backup(&pool, &config, Path::new(directory), tools).await?;
    print(&json!({"event":"backup_completed","objects":manifest.objects.len()}))
}

async fn restore_backup(directory: &str) -> Result<()> {
    let (config, pool) = connect().await?;
    let tools = Arc::new(LocalPgBackupTools);
    backup::restore_backup(&pool, &config, Path::new(directory), tools).await?;
    grant_runtime_role(&pool).await?;
    println!("{{\"event\":\"restore_verified\"}}");
    Ok(())
}

async fn open_identity(config: &ServerConfig, pool: &PgPool) -> Result<PgIdentity> {
    installation::verify_identity_schema(pool).await?;
    let public_url = config.public_url.as_str().into();
    Ok(PgIdentity::new(pool.clone(), config.deployment_id.clone(), public_url).await?)
}

async fn recover_password(login: &str, file: &str) -> Result<()> {
    let (config, pool) = connect_complete().await?;
    let identity = open_identity(&config, &pool).await?;
    let password =
        std::fs::read_to_string(file).map_err(|_| "cannot read recovery password file")?;
    identity
        .recover_password(login, password.trim_end_matches(['\r', '\n']).to_owned())
        .await?;
    println!("{{\"event\":\"password_recovered\",\"previous_tokens\":\"revoked\"}}");
    Ok(())
}

async fn retention_preflight() -> Result<()> {
    let (config, pool) = connect().await?;
    let _exclusive = FsCasMaintenance::try_acquire(&config.cas_root)?;
    if [backup::RESTORE_MARKER, retention::gc::ACTIVE]
        .iter()
        .any(|marker| config.cas_root.join(marker).exists())
    {
        return Err("unfinished restore/GC: resume the recorded operation first".into());
    }
    let report = retention::audit(&pool, &config, Default::default()).await?;
    print(&json!({
        "schemaVersion":"layrs.retention-preflight.v1",
        "cooperativeCasExclusion":true,
        "deletionAuthorized":false,
        "limitations":["Older binaries and external filesystem writers do not participate; all must be stopped.", "No GC plan, unlink, reservation release or catalog deletion is implemented."],
        "audit":report
    }))
}

fn storage_monitor(config: &ServerConfig, pool: &PgPool) -> Result<StorageMonitor> {
    Ok(StorageMonitor::new(
        pool.clone(),
        config.cas_root.clone(),
        config.cas_quotas,
        StorageThresholds::from_env(&std::env::vars().collect())?,
        config.deployment_id.clone(),
    )?)
}

async fn storage_report(space: Option<&str>) -> Result<(PgPool, StorageReport)> {
    let (config, pool) = connect().await?;
    let monitor = storage_monitor(&config, &pool)?;
    let space = space.map(SpaceId::parse).transpose()?;
    let report = monitor.read(space.as_ref()).await?;
    Ok((pool, report))
}

async fn serve() -> Result<()> {
    let (config, pool) = connect_complete().await?;
    let storage_monitor = storage_monitor(&config, &pool)?;
    let identity = open_identity(&config, &pool).await?;
    let repository = open_repository(&config, &pool).await?;
    let collaboration = CollaborationHttpState::new(repository.clone(), Arc::new(identity.clone()))
        .with_trusted_lens_keys(trusted_lens_keys()?);
    let webhooks = WebhookService::new(
        repository.clone(),
        Arc::new(identity.clone()),
        WebhookPolicy::from_env()?,
        config.signing_key.clone(),
    )?;
    tokio::spawn(webhooks.clone().run());
    let facade = Arc::new(ProductionV3Facade::new(
        repository,
        Arc::new(identity.clone()),
        EventCursorCodec::new(&config.signing_key)?,
        config.public_url.clone(),
    ));
    let telemetry = Telemetry::default();
    let metrics = telemetry::router(identity.clone(), pool.clone(), telemetry.clone());
    let health = HealthState {
        pool,
        cas_root: config.cas_root,
        deployment_id: config.deployment_id,
        telemetry: telemetry.clone(),
    };
    let app = v3::router(V3HttpState::new(facade, V3HttpLimits::default()))
        .merge(storage_budget::router(identity.clone(), storage_monitor))
        .merge(identity.router())
        .merge(metrics)
        .merge(collaboration::router(collaboration))
        .merge(webhooks.router())
        .merge(
            Router::new()
                .route("/healthz", get(|| async { StatusCode::OK }))
                .route("/readyz", get(readiness))
                .with_state(health),
        )
        .layer(middleware::from_fn_with_state(
            telemetry,
            telemetry::observe,
        ));
    let listener = tokio::net::TcpListener::bind(config.addr).await?;
    eprintln!("{{\"event\":\"server_started\",\"protocol\":\"layrs.sync.v3\"}}");
    axum::serve(listener, app).tcp_nodelay(true).await?;
    Ok(())
}

async fn open_repository(config: &ServerConfig, pool: &PgPool) -> Result<PgV3Repository> {
    let privileged: bool = sqlx::query_scalar(
        "SELECT rolsuper OR rolcreaterole OR rolcreatedb FROM pg_roles WHERE rolname=current_user",
    )
    .fetch_one(pool)
    .await?;
    if privileged {
        return Err("serve requires a non-privileged runtime database login; use initialize with maintenance credentials first".into());
    }
    let backend = FsServerCas::open(&config.cas_root, CasLimits::default()).await?;
    let cas = Arc::new(CatalogedFsCas::new(config.store_id.clone(), backend));
    let authorizer = Arc::new(PgPolicyAuthorizer::new(pool.clone(), cas.clone()));
    let codec = CapabilityCodec::new(&config.signing_key)?;
    let repository =
        PgV3Repository::new(pool.clone(), cas, codec, authorizer).with_quotas(config.cas_quotas)?;
    repository.verify_writer_membership().await?;
    verify_deployment(pool, config).await?;
    Ok(repository)
}

fn trusted_lens_keys() -> Result<TrustedLensKeys> {
    let keys = match std::env::var("LAYRS_LENS_TRUSTED_KEYS") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("invalid LAYRS_LENS_TRUSTED_KEYS encoding".into());
        }
    };
    Ok(TrustedLensKeys::parse(keys.as_deref())?)
}

fn monitor_unavailable() -> ! {
    println!(
        "{{\"schemaVersion\":\"layrs.storage-budget.v1\",\"severity\":\"unknown\",\"error\":{{\"code\":\"storage_observation_unavailable\"}}}}"
    );
    std::process::exit(3);
}

async fn grant_runtime_role(pool: &PgPool) -> Result<()> {
    let Ok(role) = std::env::var("LAYRS_RUNTIME_ROLE") else {
        return Ok(());
    };
    if role.is_empty()
        || role.len() > 63
        || !role.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err("invalid runtime database role".into());
    }
    let writer: String =
        sqlx::query_scalar("SELECT writer_role_name FROM schema_metadata WHERE singleton_id=1")
            .fetch_one(pool)
            .await?;
    if !writer.starts_with("layrs_v3_w_")
        || !writer
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err("invalid installed writer role".into());
    }
    sqlx::query(&format!("GRANT \"{writer}\" TO \"{role}\""))
        .execute(pool)
        .await?;
    Ok(())
}

async fn verify_deployment(pool: &PgPool, config: &ServerConfig) -> Result<()> {
    let expected =
        serde_jcs::to_string(&serde_json::json!({"path":config.cas_root.to_string_lossy()}))?;
    let valid:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM deployments d JOIN stores s USING(store_id) JOIN layrs_collaboration.deployment_project_contexts c USING(deployment_id) WHERE d.deployment_id=$1 AND d.store_id=$2 AND d.status='ready' AND s.backend_kind='filesystem' AND s.backend_config_jcs=$3 AND (c.multi_organisation_managed OR c.multi_organisation_enabled=$4) AND c.personal_projects_enabled=$5)")
        .bind(&config.deployment_id).bind(config.store_id.as_str()).bind(expected)
        .bind(config.multi_organisation_enabled).bind(config.personal_projects_enabled)
        .fetch_one(pool).await?;
    if !valid {
        return Err("configured deployment, CAS or project context options differ from installation; run initialize first".into());
    }
    Ok(())
}

#[derive(Clone)]
struct HealthState {
    pool: PgPool,
    cas_root: PathBuf,
    deployment_id: String,
    telemetry: Telemetry,
}
async fn readiness(State(state): State<HealthState>) -> (StatusCode, Json<serde_json::Value>) {
    let database = sqlx::query("SELECT 1").execute(&state.pool).await.is_ok();
    let root = state.cas_root;
    let cas = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        let path = root
            .join("staging")
            .join(format!(".health-{}", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let result = file
            .write_all(b"layrs-health")
            .and_then(|_| file.sync_all());
        drop(file);
        let cleanup = std::fs::remove_file(path);
        result.and(cleanup)
    })
    .await
    .is_ok_and(|r| r.is_ok());
    state.telemetry.record_readiness(database, cas);
    let healthy = database && cas;
    (
        if healthy {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(
            serde_json::json!({"ready":healthy,"database":database,"cas":cas,"protocol":schema::PROTOCOL_VERSION,"baseline":schema::SCHEMA_VERSION,"deploymentId":state.deployment_id,"authentication":["local-bearer"],"version":env!("CARGO_PKG_VERSION")}),
        ),
    )
}
fn healthcheck() -> Result<()> {
    use std::io::{Read, Write};
    let mut socket =
        std::net::TcpStream::connect_timeout(&"127.0.0.1:8787".parse()?, Duration::from_secs(5))?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut buffer = [0u8; 64];
    let count = socket.read(&mut buffer)?;
    if !buffer[..count].starts_with(b"HTTP/1.1 200 ") {
        return Err("server is not ready".into());
    }
    Ok(())
}

//! A disposable database with every migration, on the test PostgreSQL endpoint.
use layrs_store_server::v3::schema;
use sqlx::{Executor, PgPool, postgres::PgPoolOptions};

pub struct Database {
    admin: PgPool,
    pub name: String,
    pub pool: PgPool,
}

impl Database {
    pub async fn create(label: &str) -> Self {
        let endpoint = std::env::var("LAYRS_TEST_DATABASE_URL").expect("set disposable admin URL");
        let admin = PgPool::connect(&endpoint).await.unwrap();
        let since_epoch = std::time::UNIX_EPOCH.elapsed().unwrap();
        let name = format!(
            "layrs_{label}_{}_{}",
            std::process::id(),
            since_epoch.as_nanos()
        );
        execute(&admin, format!("CREATE DATABASE {name}")).await;
        let mut url = url::Url::parse(&endpoint).unwrap();
        url.set_path(&name);
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect(url.as_str())
            .await
            .unwrap();
        execute(&pool, schema::BASELINE_SQL.into()).await;
        let migrations = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
        let mut later: Vec<_> = std::fs::read_dir(migrations)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        later.sort();
        for path in &later[1..] {
            execute(&pool, std::fs::read_to_string(path).unwrap()).await;
        }
        Self { admin, name, pool }
    }

    pub async fn drop(self) {
        let writer: String =
            sqlx::query_scalar("SELECT writer_role_name FROM schema_metadata WHERE singleton_id=1")
                .fetch_one(&self.pool)
                .await
                .unwrap();
        self.pool.close().await;
        execute(
            &self.admin,
            format!("DROP DATABASE {} WITH (FORCE)", self.name),
        )
        .await;
        execute(&self.admin, format!("DROP ROLE {writer}")).await;
        self.admin.close().await;
    }
}

async fn execute(pool: &PgPool, statements: String) {
    pool.execute(sqlx::raw_sql(&statements)).await.unwrap();
}

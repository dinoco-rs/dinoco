use std::future::Future;

use anyhow::Context;

use crate::connect::connect_backend;
use crate::{DatabaseClient, DatabaseOptions, DinocoClient};

/// Runs the project's seed for `dinoco seed`, from the binary the Dinoco
/// runner builds for it in `dinoco/.runner/`.
///
/// The CLI passes the databases of the workspace it resolved (see
/// [`connect`]). The seed runs on the multi-threaded runtime
/// `#[tokio::main]` builds, so code it calls that uses `block_in_place`, or
/// waits on tasks it spawned, behaves as it does in the application.
#[doc(hidden)]
pub fn __run_seed<F, Fut>(seed: F) -> anyhow::Result<()>
where
    F: FnOnce(DinocoClient) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async {
        let client = connect().await?;
        seed(client).await
    })
}

/// The client of the seed: `DINOCO_SEED_DATABASES` says how many databases
/// the workspace runs, and each one, numbered from 0, comes in
/// `DINOCO_SEED_<n>_NAME`, `DINOCO_SEED_<n>_DATABASE` (`postgresql`, `mysql`
/// or `sqlite`), `DINOCO_SEED_<n>_CONNECTION` and `DINOCO_SEED_<n>_URL`.
async fn connect() -> anyhow::Result<DinocoClient> {
    let var = |name: String| {
        std::env::var(&name).map_err(|_| anyhow::anyhow!("{name} is not set: run the seed with `dinoco seed`"))
    };
    let count = var("DINOCO_SEED_DATABASES".to_owned())?
        .parse::<usize>()
        .context("DINOCO_SEED_DATABASES must be a number: run the seed with `dinoco seed`")?;
    if count == 0 {
        anyhow::bail!("DINOCO_SEED_DATABASES is 0: run the seed with `dinoco seed`");
    }

    let mut databases = Vec::with_capacity(count);
    for index in 0..count {
        let name = var(format!("DINOCO_SEED_{index}_NAME"))?;
        let kind = var(format!("DINOCO_SEED_{index}_DATABASE"))?;
        let connection = var(format!("DINOCO_SEED_{index}_CONNECTION"))?;
        let url = var(format!("DINOCO_SEED_{index}_URL"))?;
        let backend = connect_backend(&name, &kind, &connection, url, DatabaseOptions::default(), false).await?;
        databases.push(DatabaseClient::new(name, backend));
    }

    Ok(DinocoClient::from_databases(databases))
}

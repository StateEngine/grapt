use super::*;
use grapt_store::{
    read_pool::{ReadPool, ReadPoolError, READ_CAPACITY},
    EventStore,
};
use std::future::Future;

const SERVER: &str = "docs";
const LOGIN: &str = "mcl_active";
const RESOURCE: &str = "https://mcp.invalid/mcp";

fn file_backed(
    profile: &Profile,
    resource: &str,
) -> Result<(Arc<AuthManager>, ReadPool), Box<dyn std::error::Error>> {
    let mut store = EventStore::open(
        &profile.0.join("credentials.sqlite"),
        env!("CARGO_PKG_VERSION"),
    )?;
    store.replace_mcp_credential(
        &AuthManager::key(SERVER, resource)?,
        McpCredentialRevision::Missing,
        Some(credential(resource, LOGIN)?.encode()?),
    )?;
    let pool = store.read_pool()?.ok_or("file store has no read pool")?;
    let inbox = Arc::new(Mutex::new(Inbox::new(store)?));
    let manager = AuthManager::new(&profile.0, InboxGateway::shared(inbox), Arc::new(Clock))?;
    Ok((manager, pool))
}

async fn with_full_pool<T>(
    pool: ReadPool,
    work: impl Future<Output = T>,
) -> Result<T, Box<dyn std::error::Error>> {
    let (ready, acquired) = tokio::sync::oneshot::channel();
    let (release, done) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || -> Result<(), ReadPoolError> {
        let leases = (0..READ_CAPACITY)
            .map(|_| pool.checkout())
            .collect::<Result<Vec<_>, _>>()?;
        let _ = ready.send(());
        let _ = done.blocking_recv();
        for lease in leases {
            lease.finish()?;
        }
        Ok(())
    });
    let result = match acquired.await {
        Ok(()) => Some(work.await),
        Err(_) => None,
    };
    drop(release);
    holder.await??;
    result.ok_or_else(|| "WAL reader fixture never acquired its leases".into())
}

#[tokio::test]
async fn logout_commits_a_tombstone_with_every_wal_reader_lent_out() -> TestResult {
    let profile = Profile::new()?;
    let (manager, pool) = file_backed(&profile, RESOURCE)?;
    let snapshot = with_full_pool(pool, async {
        manager.logout(SERVER, RESOURCE).await?;
        let reopened = EventStore::open(
            &profile.0.join("credentials.sqlite"),
            env!("CARGO_PKG_VERSION"),
        )?;
        Ok::<_, Box<dyn std::error::Error>>(
            reopened.mcp_credential(&AuthManager::key(SERVER, RESOURCE)?)?,
        )
    })
    .await??;
    assert_eq!(snapshot.revision, McpCredentialRevision::Stored(2));
    assert!(snapshot.value.is_none());
    Ok(())
}

#[tokio::test]
async fn credential_lookup_with_every_wal_reader_lent_out_refuses_before_dispatch() -> TestResult {
    let profile = Profile::new()?;
    let (manager, pool) = file_backed(&profile, RESOURCE)?;
    let bearer = manager.bearer(SERVER, RESOURCE);
    let result = with_full_pool(pool, bearer.acquire(None)).await?;
    let error = result.err().ok_or("storage contention was ignored")?;
    assert_eq!(
        error.to_string(),
        "MCP credential storage is unavailable; retry the request"
    );
    let active = bearer
        .acquire(None)
        .await?
        .ok_or("contention cleared the active credential")?;
    assert_eq!(active.generation.as_str(), LOGIN);
    assert_eq!(active.revision, 1);
    Ok(())
}

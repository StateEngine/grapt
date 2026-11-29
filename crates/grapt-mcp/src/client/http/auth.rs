//! Credential acquisition is a product-owned port. This transport never opens
//! the credential database, discovers OAuth metadata, or launches a browser.
use super::HttpError;
use crate::client::ReconnectPolicy;
use grapt_types::{McpLoginId, Secret};
use std::{future::Future, pin::Pin, time::Duration};

pub struct BearerLease {
    pub token: Secret<String>,
    pub generation: McpLoginId,
    pub revision: u64,
}
impl std::fmt::Debug for BearerLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BearerLease([REDACTED])")
    }
}
pub type BearerFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<BearerLease>, HttpError>> + Send + 'a>>;
pub trait BearerProvider: Send + Sync {
    /// A revision is supplied only after an explicit HTTP 401. Ambiguous
    /// network outcomes never authorize refreshing and replaying a POST.
    fn acquire(&self, rejected_revision: Option<u64>) -> BearerFuture<'_>;
}

/// Only credential reads are retried. A rejected revision stays attached to
/// every attempt to refresh it under the caller's existing exchange deadline.
pub(super) async fn acquire(
    provider: &dyn BearerProvider,
    rejected_revision: Option<u64>,
    retries: Option<&mut ReconnectPolicy>,
) -> Result<Option<BearerLease>, HttpError> {
    let mut result = provider.acquire(rejected_revision).await;
    if let Some(retries) = retries {
        while matches!(result, Err(HttpError::CredentialStorageUnavailable)) {
            let Ok(delay) = retries.next_delay(Duration::ZERO, None) else {
                break;
            };
            tokio::time::sleep(delay).await;
            result = provider.acquire(rejected_revision).await;
        }
    }
    result
}

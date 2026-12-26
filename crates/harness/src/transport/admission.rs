//! One immutable, nonsecret run contract; clones share inference admission.
use super::{ResponsesProtocol, ResponsesRoute, TransportError};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{Semaphore, SemaphorePermit, TryAcquireError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceLimits {
    pub max_output_tokens: Option<u32>,
    pub connect_timeout_secs: u64,
    pub total_timeout_secs: u64,
    pub max_inflight: usize,
}
impl InferenceLimits {
    pub const fn deepseek_default() -> Self {
        Self {
            max_output_tokens: Some(65_536),
            connect_timeout_secs: 15,
            total_timeout_secs: 300,
            max_inflight: 4,
        }
    }
    pub const fn gemini_default() -> Self {
        Self {
            max_output_tokens: Some(65_536),
            connect_timeout_secs: 15,
            total_timeout_secs: 300,
            max_inflight: 4,
        }
    }
    pub const fn chatgpt_default() -> Self {
        Self {
            max_output_tokens: None,
            connect_timeout_secs: 15,
            total_timeout_secs: 300,
            max_inflight: 4,
        }
    }
    fn validate(self, route: ResponsesRoute) -> Result<(), TransportError> {
        if std::time::Instant::now()
            .checked_add(std::time::Duration::from_secs(self.total_timeout_secs))
            .is_none()
            || self.connect_timeout_secs == 0
            || self.total_timeout_secs < self.connect_timeout_secs
            || self.max_inflight == 0
            || self.max_inflight > Semaphore::MAX_PERMITS
            || self.max_output_tokens == Some(0)
            || (route == ResponsesRoute::DeepSeek && self.max_output_tokens.is_none())
        {
            return Err(TransportError::InvalidAdmission);
        }
        Ok(())
    }
}

/// A selected source location, never the credential bytes at that location.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CredentialReference {
    File { path: PathBuf },
    Env { name: String },
    RunAccount { launch_path: PathBuf, run: String },
}
impl std::fmt::Debug for CredentialReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CredentialReference([redacted])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeTransportContract {
    pub route: ResponsesRoute,
    pub protocol: ResponsesProtocol,
    pub endpoint: String,
    pub credential: CredentialReference,
    pub limits: InferenceLimits,
}
impl NativeTransportContract {
    pub fn validate(&self) -> Result<(), TransportError> {
        self.limits.validate(self.route)?;
        if (self.route == ResponsesRoute::GeminiInteractions)
            != (self.protocol == ResponsesProtocol::Interactions)
        {
            return Err(TransportError::InvalidAdmission);
        }
        let expected = match self.route {
            ResponsesRoute::ChatGptPlan => super::client::CHATGPT_PLAN_ENDPOINT,
            ResponsesRoute::DeepSeek => super::client::DEEPSEEK_ENDPOINT,
            ResponsesRoute::GeminiInteractions => super::client::GEMINI_INTERACTIONS_ENDPOINT,
        };
        if self.endpoint != expected
            && !(matches!(
                self.route,
                ResponsesRoute::DeepSeek | ResponsesRoute::GeminiInteractions
            ) && numeric_loopback_endpoint(
                &self.endpoint,
                if self.route == ResponsesRoute::GeminiInteractions {
                    "/v1beta/interactions"
                } else {
                    "/responses"
                },
            ))
        {
            return Err(TransportError::InvalidAdmission);
        }
        let path = match &self.credential {
            CredentialReference::Env { name } => {
                if !matches!(
                    self.route,
                    ResponsesRoute::DeepSeek | ResponsesRoute::GeminiInteractions
                ) || name.is_empty()
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(TransportError::InvalidAdmission);
                }
                return Ok(());
            }
            CredentialReference::File { path } => path,
            CredentialReference::RunAccount { launch_path, run } => {
                if self.route != ResponsesRoute::ChatGptPlan || run.is_empty() {
                    return Err(TransportError::InvalidAdmission);
                }
                launch_path
            }
        };
        if !path.is_absolute() {
            return Err(TransportError::InvalidAdmission);
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct NativeTransportAdmission(Arc<Admitted>);
struct Admitted {
    contract: NativeTransportContract,
    permits: Semaphore,
}
impl NativeTransportAdmission {
    /// Revalidates a retained nonsecret contract. Reuse this handle for all run
    /// clients so children and one-shot calls share its concurrency budget.
    pub fn rehydrate(contract: NativeTransportContract) -> Result<Self, TransportError> {
        contract.validate()?;
        Ok(Self(Arc::new(Admitted {
            permits: Semaphore::new(contract.limits.max_inflight),
            contract,
        })))
    }
    pub fn chatgpt_plan(path: PathBuf) -> Result<Self, TransportError> {
        Self::rehydrate(NativeTransportContract {
            route: ResponsesRoute::ChatGptPlan,
            protocol: ResponsesProtocol::Standard,
            endpoint: super::client::CHATGPT_PLAN_ENDPOINT.into(),
            credential: CredentialReference::File { path },
            limits: InferenceLimits::chatgpt_default(),
        })
    }
    pub fn contract(&self) -> &NativeTransportContract {
        &self.0.contract
    }
    pub(super) async fn acquire(
        &self,
        on_wait: impl FnOnce(),
    ) -> Result<SemaphorePermit<'_>, TransportError> {
        // An actual failed acquisition establishes contention. A sampled
        // permit count can race a release or another caller.
        match self.0.permits.try_acquire() {
            Ok(permit) => return Ok(permit),
            Err(TryAcquireError::Closed) => return Err(TransportError::InvalidAdmission),
            Err(TryAcquireError::NoPermits) => on_wait(),
        }
        self.0
            .permits
            .acquire()
            .await
            .map_err(|_| TransportError::InvalidAdmission)
    }
}

// An explicitly selected local provider can exercise the same HTTP contract.
// No hostname resolution, credential-bearing URL, redirect or endpoint rebinding
// is admitted; the exact canonical URL remains part of durable equality.
fn numeric_loopback_endpoint(endpoint: &str, path: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    let host = url.host_str().unwrap_or("");
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    url.scheme() == "http"
        && url.as_str() == endpoint
        && url.port().is_some_and(|port| port != 0)
        && host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|host| host.is_loopback())
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == path
        && url.query().is_none()
        && url.fragment().is_none()
}

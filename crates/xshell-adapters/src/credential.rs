//! Where an adapter gets the credential it sends.
//!
//! A credential is either fixed for the adapter's life (a key read once from
//! the environment) or comes from a [`CredentialSource`], which may replace
//! it: when it expires, or when the endpoint answers 401 to the one in use.

use async_trait::async_trait;
use std::fmt;
use std::sync::Arc;
use xshell_core::AdapterError;

/// Why a source obtained a new credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshReason {
    /// The source had none yet.
    Initial,
    /// The one it held was older than its lifetime.
    Expired,
    /// The endpoint rejected the one it held.
    Rejected,
}

impl RefreshReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Expired => "expired",
            Self::Rejected => "rejected",
        }
    }
}

/// A source obtained a new credential. Names the profile, never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRefreshed {
    pub profile: String,
    pub reason: RefreshReason,
}

/// A credential, and whether the source obtained it for this call.
pub struct IssuedCredential {
    pub value: String,
    pub refreshed: Option<CredentialRefreshed>,
}

/// A credential that can change while an adapter lives.
#[async_trait]
pub trait CredentialSource: Send + Sync {
    /// The credential to send now.
    async fn current(&self) -> Result<IssuedCredential, AdapterError>;

    /// The endpoint answered 401 to `rejected`. Returns the credential to
    /// try instead, or `None` when the source has no other.
    async fn after_rejection(
        &self,
        rejected: &str,
    ) -> Result<Option<IssuedCredential>, AdapterError>;
}

/// The credential an adapter sends, and the refreshes it has seen.
#[derive(Default)]
pub(crate) struct Credentials {
    kind: Kind,
    refreshed: Vec<CredentialRefreshed>,
}

#[derive(Default)]
enum Kind {
    #[default]
    None,
    Fixed(String),
    Source(Arc<dyn CredentialSource>),
}

// Never prints a credential.
impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self.kind {
            Kind::None => "Credentials(none)",
            Kind::Fixed(_) => "Credentials(fixed)",
            Kind::Source(_) => "Credentials(source)",
        })
    }
}

impl Credentials {
    pub(crate) fn fixed(value: Option<String>) -> Self {
        Self {
            kind: value.map_or(Kind::None, Kind::Fixed),
            refreshed: Vec::new(),
        }
    }

    pub(crate) fn source(source: Arc<dyn CredentialSource>) -> Self {
        Self {
            kind: Kind::Source(source),
            refreshed: Vec::new(),
        }
    }

    pub(crate) fn is_some(&self) -> bool {
        !matches!(self.kind, Kind::None)
    }

    /// The credential to send with the next request, if any.
    pub(crate) async fn current(&mut self) -> Result<Option<String>, AdapterError> {
        match &self.kind {
            Kind::None => Ok(None),
            Kind::Fixed(value) => Ok(Some(value.clone())),
            Kind::Source(source) => {
                let issued = source.current().await?;
                self.refreshed.extend(issued.refreshed);
                Ok(Some(issued.value))
            }
        }
    }

    /// The credential to retry with after the endpoint answered 401 to
    /// `rejected`, or `None` when there is no other to try.
    pub(crate) async fn after_rejection(
        &mut self,
        rejected: &str,
    ) -> Result<Option<String>, AdapterError> {
        let Kind::Source(source) = &self.kind else {
            return Ok(None);
        };
        let Some(issued) = source.after_rejection(rejected).await? else {
            return Ok(None);
        };
        self.refreshed.extend(issued.refreshed);
        Ok(Some(issued.value))
    }

    pub(crate) fn take_refreshed(&mut self) -> Vec<CredentialRefreshed> {
        std::mem::take(&mut self.refreshed)
    }
}

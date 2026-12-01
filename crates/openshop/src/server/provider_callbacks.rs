//! Runs the loader and the checker of a provider. What they fail with can
//! quote a credential, such as the URL of a vault: an error is told by its
//! category, and nothing else of it reaches a log, a report or a caller,
//! unless it was written for the client.

use anyhow::{Result, anyhow};
use serde_json::json;

use crate::admin::AdminPublicError;
use crate::runtime::private_panics::{self, PrivatePanic};
use crate::runtime::{logger, report};
use crate::server::api::providers::ProviderOwner;
use crate::server::http::{ClientError, PublicError, error_id, public_error};
use crate::shopify::{ShopUnavailable, safe_shop_unavailable};
use crate::types::InvalidProviderConfig;

/// Why a loader or a checker failed, without anything of its error but what
/// was written for a client.
#[derive(Debug, Clone)]
pub(crate) enum CallbackFailure {
    /// Shopify no longer serves the shop of the provider.
    Unavailable(ShopUnavailable),
    /// The text of a [`PublicError`].
    Public(String),
    /// `loader` or `checker` panicked.
    Panicked {
        callback: &'static str,
        panic: PrivatePanic,
    },
    /// Any other error, by its category.
    Failed(&'static str),
}

impl CallbackFailure {
    fn of(error: &anyhow::Error, owner: ProviderOwner<'_>) -> Self {
        if let Some(unavailable) = safe_shop_unavailable(error, owner.shop, owner.shopify_app) {
            return Self::Unavailable(unavailable);
        }
        let public = error.chain().find_map(|cause| {
            cause
                .downcast_ref::<PublicError>()
                .map(ToString::to_string)
                .or_else(|| cause.downcast_ref::<AdminPublicError>().map(ToString::to_string))
        });
        match public {
            Some(message) => Self::Public(message),
            None => Self::Failed(category(error)),
        }
    }

    /// What the client may read of it. Unless it was written for the client,
    /// it is logged and reported under an id.
    pub(crate) fn client_error(&self, what: &str) -> ClientError {
        let mut place = None;
        let (message, category) = match self {
            Self::Public(message) => {
                return ClientError {
                    message: message.clone(),
                    error_id: None,
                };
            }
            Self::Panicked { callback, panic } => {
                place = panic.place.as_deref();
                (Some(format!("{callback} panicked")), "panic")
            }
            Self::Unavailable(_) => (None, "shop unavailable"),
            Self::Failed(category) => (None, *category),
        };
        let id = error_id();
        let mut details = json!({ "errorId": id, "category": category });
        if let Some(place) = place {
            details["at"] = json!(place);
        }
        logger::error_with(format!("[openshop] {what}"), details);
        let place = place.map(|place| format!(" at {place}")).unwrap_or_default();
        report::error(&anyhow!("{what}: {category}{place} (error id {id})"));
        // Says nothing the panic did.
        let message = message.unwrap_or_else(|| "Internal error".to_string());
        ClientError {
            message: format!("{message} (error id {id})"),
            error_id: Some(id),
        }
    }
}

/// What kind of failure an error is, from its type alone.
fn category(error: &anyhow::Error) -> &'static str {
    // Of another shop or app than those of the provider.
    if error.is::<ShopUnavailable>() {
        return "shopify";
    }
    error
        .chain()
        .find_map(|cause| {
            if cause.is::<sqlx::Error>() {
                Some("database")
            } else if cause.is::<shopify_api::Error>() {
                Some("shopify")
            } else if cause.is::<reqwest::Error>() {
                Some("http")
            } else if cause.is::<tokio::time::error::Elapsed>() {
                Some("timeout")
            } else if cause.is::<InvalidProviderConfig>() {
                Some("configuration")
            } else if cause.is::<serde_json::Error>() {
                Some("json")
            } else if cause.is::<std::io::Error>() {
                Some("io")
            } else {
                None
            }
        })
        .unwrap_or("error")
}

/// Runs `work`, the `loader` or the `checker` of a provider.
pub(crate) async fn run_callback<T, F: Future<Output = Result<T>>>(
    callback: &'static str,
    owner: ProviderOwner<'_>,
    work: impl FnOnce() -> F,
) -> Result<T, CallbackFailure> {
    // Its error is the application's too, until it is dropped.
    let work = || async move { work().await.map_err(|error| CallbackFailure::of(&error, owner)) };
    match private_panics::run(work).await {
        Ok(result) => result,
        Err(panic) => Err(CallbackFailure::Panicked { callback, panic }),
    }
}

/// Why the connector of a provider could not be loaded: the callers that
/// waited for the same load each receive it.
#[derive(Debug, Clone)]
pub(crate) enum LoadFailure {
    Unavailable(ShopUnavailable),
    Public(String),
    Internal(String),
}

impl LoadFailure {
    /// The failure of the loader of the provider `name`.
    pub(crate) fn of_loader(name: &str, failure: &CallbackFailure) -> Self {
        // What the engine recognizes: the run is not a failure.
        if let CallbackFailure::Unavailable(unavailable) = failure {
            return Self::Unavailable(unavailable.clone());
        }
        let what = format!("Loading the configuration of provider \"{name}\" failed");
        let client = failure.client_error(&what);
        let message = format!("{what}: {}", client.message);
        match failure {
            // Nothing in it is the application's, or was not written for the
            // client: another id would replace the one it has.
            CallbackFailure::Public(_) | CallbackFailure::Panicked { .. } => Self::Public(message),
            CallbackFailure::Unavailable(_) | CallbackFailure::Failed(_) => Self::Internal(message),
        }
    }

    pub(crate) fn into_error(self) -> anyhow::Error {
        match self {
            Self::Unavailable(unavailable) => unavailable.into(),
            Self::Public(message) => public_error(message),
            Self::Internal(message) => anyhow!(message),
        }
    }
}

//! Provider connectors: provider methods bound to a shop's stored configuration.

use std::borrow::Borrow;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use futures::future::BoxFuture;
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::app::OpenShop;
use crate::engine::step::error_message;
use crate::locked;
use crate::runtime::context_logger::ContextLogger;
use crate::runtime::logger;
use crate::server::api::providers::{ProviderOwner, stored_config};
use crate::server::provider_callbacks::{CallbackFailure, LoadFailure, run_callback};
use crate::server::shop_domain::normalize_shop_domain;
use crate::server::shopify_apps::ResolvedShopifyApp;
use crate::shopify::client::ShopifyClient;
use crate::shopify::client_credentials::Grant;
use crate::types::{JsonMap, Provider, ProviderCall, ProviderLoaderContext, RouteShopContext, RouteShopInput};

pub type ConnectorMethod = Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

/// The callable methods of one provider for one shop.
#[derive(Clone)]
pub struct Connector {
    methods: Arc<IndexMap<String, ConnectorMethod>>,
}

impl Connector {
    pub fn new(methods: IndexMap<String, ConnectorMethod>) -> Self {
        Self {
            methods: Arc::new(methods),
        }
    }

    /// Calls a method with JSON-serializable arguments.
    pub async fn call(&self, method: &str, args: impl Serialize) -> Result<Value> {
        let Some(function) = self.methods.get(method) else {
            bail!("Unknown provider method \"{method}\"");
        };
        function(serde_json::to_value(args)?).await
    }
}

/// A load of a connector, which the calls made meanwhile wait for and share,
/// its failure included.
type Load = OnceCell<Result<Connector, LoadFailure>>;

/// The connectors loaded, or being loaded. A load that fails is removed before
/// it ends: the calls made from then on start another one.
type LoadedConnectors = IndexMap<String, Arc<Load>>;

/// Where the connectors of a [`Connectors`] come from.
enum Source {
    /// Given as they are, such as the fakes of a test.
    Ready(IndexMap<String, Connector>),
    /// Each built from the configuration a shop saved, or its loader gives,
    /// at the first call of the provider, and again after
    /// [`Connectors::forget_loaded`].
    Shop {
        app: OpenShop,
        shop: String,
        shopify_app: String,
        loaded: Mutex<LoadedConnectors>,
    },
}

/// The providers of an application for one shop, keyed by provider name.
///
/// The connectors of a context read nothing until a method is called: the
/// configuration of that provider, the one the shop saved or the one its
/// loader gives, is then loaded once and kept, until the context saves or
/// removes one with [`config_of`](crate::providers::ProviderStore). The other
/// providers are not loaded.
#[derive(Clone)]
pub struct Connectors {
    source: Arc<Source>,
}

impl Connectors {
    pub fn new(connectors: IndexMap<String, Connector>) -> Self {
        Self {
            source: Arc::new(Source::Ready(connectors)),
        }
    }

    /// The providers of the application, with the configuration `shop` saved
    /// for the Shopify app `shopify_app`.
    pub fn for_shop(app: &OpenShop, shop: impl Into<String>, shopify_app: impl Into<String>) -> Self {
        Self {
            source: Arc::new(Source::Shop {
                app: app.clone(),
                shop: shop.into(),
                shopify_app: shopify_app.into(),
                loaded: Mutex::default(),
            }),
        }
    }

    async fn connector(&self, provider: &str) -> Result<Option<Connector>> {
        match &*self.source {
            Source::Ready(connectors) => Ok(connectors.get(provider).cloned()),
            Source::Shop {
                app,
                shop,
                shopify_app,
                loaded,
            } => {
                let Some(definition) = app.config().providers.get(provider) else {
                    return Ok(None);
                };
                let cell = locked(loaded).entry(provider.to_string()).or_default().clone();
                let owner = ProviderOwner { shop, shopify_app };
                let load = async || {
                    let result = load_connector(app, owner, provider, definition).await;
                    if result.is_err() {
                        let mut loaded = locked(loaded);
                        // Not the load another call started since this one was forgotten.
                        if loaded.get(provider).is_some_and(|current| Arc::ptr_eq(current, &cell)) {
                            loaded.shift_remove(provider);
                        }
                    }
                    result
                };
                match cell.get_or_init(load).await {
                    Ok(connector) => Ok(Some(connector.clone())),
                    Err(failure) => Err(failure.clone().into_error()),
                }
            }
        }
    }

    /// Forgets the configuration loaded for `provider`, and for it alone: its
    /// next call reads the one saved since. Connectors given as they are keep
    /// them.
    pub(crate) fn forget_loaded(&self, provider: &str) {
        if let Source::Shop { loaded, .. } = &*self.source {
            locked(loaded).shift_remove(provider);
        }
    }

    /// The connector of a provider.
    pub async fn get(&self, provider: &str) -> Result<Connector> {
        self.connector(provider)
            .await?
            .ok_or_else(|| anyhow!("Unknown provider \"{provider}\""))
    }

    /// The names of the providers.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        let names: Vec<&str> = match &*self.source {
            Source::Ready(connectors) => connectors.keys().map(String::as_str).collect(),
            Source::Shop { app, .. } => app.config().providers.keys().map(String::as_str).collect(),
        };
        names.into_iter()
    }

    /// Calls a method by the names of its provider and of the method, with
    /// JSON-serializable arguments. Prefer the typed form a `#[provider]`
    /// block generates, `Warehouse::on(&connectors).push(&orders)`, wherever
    /// the provider is known when the code is written.
    pub async fn call(&self, provider: &str, method: &str, args: impl Serialize) -> Result<Value> {
        self.get(provider).await?.call(method, args).await
    }

    /// Calls a method and deserializes its result.
    pub async fn call_as<T: DeserializeOwned>(&self, provider: &str, method: &str, args: impl Serialize) -> Result<T> {
        let result = self.call(provider, method, args).await?;
        serde_json::from_value(result).map_err(|error| anyhow!("Invalid result from \"{provider}.{method}\": {error}"))
    }

    /// Calls the method behind a typed [`ProviderCall`]. What the connector
    /// struct of a `#[provider]` block does for each method.
    #[doc(hidden)]
    pub async fn invoke<A, R, B>(&self, call: ProviderCall<A, R>, args: &B) -> Result<R>
    where
        A: Borrow<B>,
        B: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        self.call_as(call.provider(), call.method(), args).await
    }
}

/// The configuration the checker and the methods of a provider receive: what
/// its loader returns, or `stored`, the one the shop saved, decrypted.
pub(crate) async fn effective_config(
    app: &OpenShop,
    owner: ProviderOwner<'_>,
    name: &str,
    provider: &Provider,
    stored: JsonMap,
) -> Result<JsonMap, CallbackFailure> {
    let Some(loader) = &provider.loader else {
        return Ok(stored);
    };
    let context = ProviderLoaderContext {
        provider: name.to_string(),
        shop: owner.shop.to_string(),
        shopify_app: owner.shopify_app.to_string(),
        db: app.db().clone(),
        stored,
        app: app.clone(),
    };
    run_callback("loader", owner, || loader(context)).await
}

/// The connector of one provider, its methods bound to its configuration.
async fn load_connector(
    app: &OpenShop,
    owner: ProviderOwner<'_>,
    name: &str,
    provider: &Provider,
) -> Result<Connector, LoadFailure> {
    // Failures of the framework: the database, or the encryption key.
    let internal = |error: anyhow::Error| LoadFailure::Internal(error_message(&error));
    let row = stored_config(app, owner, name)
        .await
        .map_err(|error| internal(error.into()))?;
    let stored = app
        .crypto()
        .decrypt_config(row.as_ref().and_then(|row| row.config.as_ref()))
        .map_err(internal)?;
    let config = effective_config(app, owner, name, provider, stored)
        .await
        .map_err(|failure| LoadFailure::of_loader(name, &failure))?;

    let methods = provider
        .methods
        .iter()
        .map(|(method_name, method)| {
            let (method, config) = (method.clone(), config.clone());
            let bound: ConnectorMethod = Arc::new(move |args| method(config.clone(), args));
            (method_name.clone(), bound)
        })
        .collect();
    Ok(Connector::new(methods))
}

/// Whether `shop` has the Shopify app `shopify_app` installed, with an access
/// token. A shop without one that `grant` lets the caller ask a token for is
/// given one with the client credentials grant first; when Shopify refuses,
/// or the token cannot be stored, the shop is not installed, and the caller
/// does what it did without the grant.
pub(crate) async fn is_installed_shop(
    app: &OpenShop,
    shopify_app: &str,
    shop: &str,
    grant: Option<&Grant>,
) -> Result<bool> {
    let installation: Option<(uuid::Uuid,)> = sqlx::query_as(
        "SELECT id FROM installations \
         WHERE app_handle = $1 AND shop = $2 AND access_token IS NOT NULL AND uninstalled_at IS NULL \
         LIMIT 1",
    )
    .bind(shopify_app)
    .bind(shop)
    .fetch_optional(app.db())
    .await?;
    if installation.is_some() {
        return Ok(true);
    }
    let Some(grant) = grant else {
        return Ok(false);
    };

    match app.client_credentials().grant(app, shopify_app, shop, grant).await {
        Ok(granted) => Ok(granted.is_some()),
        Err(error) => {
            logger::warn(format!("{error:#}"));
            Ok(false)
        }
    }
}

/// The shop a route names, as a shop domain, and the Shopify app that serves
/// it: the one `input` names, or the only one. Whether the shop has the app
/// installed is not asked.
pub(crate) fn resolve_route_shop(app: &OpenShop, input: RouteShopInput) -> Result<(String, &ResolvedShopifyApp)> {
    let Some(shop) = normalize_shop_domain(&input.shop) else {
        bail!("[openshop] Invalid shop domain");
    };
    Ok((shop, app.apps().by_handle(input.shopify_app.as_deref())?))
}

/// Resolves an actively installed shop and its connectors. Nothing vouches
/// for the shop of the input: only the shop of the `client_credentials_shop` setting
/// may get a token with the client credentials grant here.
pub async fn resolve_shop_context(app: &OpenShop, input: RouteShopInput) -> Result<RouteShopContext> {
    let (shop, shopify_app) = resolve_route_shop(app, input)?;
    let shopify_app = shopify_app.handle.clone();

    if !is_installed_shop(app, &shopify_app, &shop, Some(&Grant::Background)).await? {
        bail!("[openshop] Shop is not actively installed");
    }

    Ok(RouteShopContext {
        db: app.db().clone(),
        shopify: ShopifyClient::new(app, &shop, &shopify_app),
        connectors: Connectors::for_shop(app, &shop, &shopify_app),
        logger: ContextLogger::with_category(json!({ "shop": shop, "shopifyApp": shopify_app }), "route"),
        app: app.clone(),
        shop,
        shopify_app,
    })
}

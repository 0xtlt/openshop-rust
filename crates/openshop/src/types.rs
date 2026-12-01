//! Definitions that make up an OpenShop application: providers, flows, crons,
//! webhooks, Shopify Functions, app proxies, server routes and MCP capabilities.

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use futures::future::BoxFuture;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::app::OpenShop;
use crate::engine::step::StepExecutor;
use crate::runtime::context_logger::ContextLogger;
use crate::runtime::flow_logger::FlowLogger;
use crate::runtime::private_panics;
use crate::server::connectors::Connectors;
use crate::server::http::public_error;
use crate::shopify::client::ShopifyClient;

pub use crate::admin_paths::{
    AdminMenuItem, AdminPageId, AdminPageMode, AdminPagesConfig, CustomAdminPageAccess, CustomAdminPagesResponse,
    ResolvedAdminPages,
};

/// A JSON object, the Rust counterpart of `Record<string, unknown>`.
pub type JsonMap = serde_json::Map<String, Value>;

pub(crate) fn is_missing(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(_) => false,
    }
}

// ─── Provider ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    Text,
    Password,
    Number,
    Select,
    Checkbox,
}

impl FieldType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Password => "password",
            Self::Number => "number",
            Self::Select => "select",
            Self::Checkbox => "checkbox",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldOption {
    pub label: String,
    pub value: String,
}

impl FieldOption {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }
}

/// Validates (and may normalize) a field value. The error is a short summary
/// such as `must be a URL`.
pub type FieldValidator = Arc<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

/// A configuration field rendered by the admin UI for providers and Shopify Functions.
#[derive(Clone)]
pub struct Field {
    pub field_type: FieldType,
    pub label: String,
    pub placeholder: Option<String>,
    /// Help text shown below the field, to give context or instructions.
    pub description: Option<String>,
    /// Choices for `select` fields.
    pub options: Option<Vec<FieldOption>>,
    /// Fields are required unless this is `Some(false)`.
    pub required: Option<bool>,
    pub validate: Option<FieldValidator>,
}

impl Field {
    pub fn new(field_type: FieldType, label: impl Into<String>) -> Self {
        Self {
            field_type,
            label: label.into(),
            placeholder: None,
            description: None,
            options: None,
            required: None,
            validate: None,
        }
    }

    pub fn text(label: impl Into<String>) -> Self {
        Self::new(FieldType::Text, label)
    }

    pub fn password(label: impl Into<String>) -> Self {
        Self::new(FieldType::Password, label)
    }

    pub fn number(label: impl Into<String>) -> Self {
        Self::new(FieldType::Number, label)
    }

    pub fn checkbox(label: impl Into<String>) -> Self {
        Self::new(FieldType::Checkbox, label)
    }

    pub fn select(label: impl Into<String>, options: impl IntoIterator<Item = FieldOption>) -> Self {
        let mut field = Self::new(FieldType::Select, label);
        field.options = Some(options.into_iter().collect());
        field
    }

    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn required(mut self, required: bool) -> Self {
        self.required = Some(required);
        self
    }

    pub fn optional(self) -> Self {
        self.required(false)
    }

    /// Adds a validator. It runs after the ones already added, on the value
    /// they return.
    pub fn validate(mut self, validate: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'static) -> Self {
        self.validate = Some(match self.validate.take() {
            Some(first) => Arc::new(move |value| validate(&first(value)?)),
            None => Arc::new(validate),
        });
        self
    }

    pub fn is_required(&self) -> bool {
        self.required != Some(false)
    }

    /// Public metadata: everything except the validator.
    pub fn metadata(&self) -> JsonMap {
        let mut metadata = JsonMap::new();
        metadata.insert("type".into(), Value::from(self.field_type.as_str()));
        metadata.insert("label".into(), Value::from(self.label.clone()));
        if let Some(placeholder) = &self.placeholder {
            metadata.insert("placeholder".into(), Value::from(placeholder.clone()));
        }
        if let Some(description) = &self.description {
            metadata.insert("description".into(), Value::from(description.clone()));
        }
        if let Some(options) = &self.options {
            metadata.insert("options".into(), serde_json::to_value(options).unwrap_or(Value::Null));
        }
        if let Some(required) = self.required {
            metadata.insert("required".into(), Value::from(required));
        }
        metadata
    }
}

impl std::fmt::Debug for Field {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Field")
            .field("field_type", &self.field_type)
            .field("label", &self.label)
            .field("placeholder", &self.placeholder)
            .field("description", &self.description)
            .field("options", &self.options)
            .field("required", &self.required)
            .field("validate", &self.validate.as_ref().map(|_| "…"))
            .finish()
    }
}

pub type Fields = IndexMap<String, Field>;

/// A provider method receives the shop's stored configuration and the call arguments.
pub type ProviderMethod = Arc<dyn Fn(JsonMap, Value) -> BoxFuture<'static, Result<Value>> + Send + Sync>;
pub type ProviderChecker = Arc<dyn Fn(JsonMap) -> BoxFuture<'static, Result<bool>> + Send + Sync>;
/// Reshapes submitted provider data before validation. Must return a JSON object.
pub type ProviderTransformer = Arc<dyn Fn(JsonMap) -> Value + Send + Sync>;
/// Produces the configuration the checker and the methods of a provider
/// receive, instead of the one the shop saved.
pub type ProviderLoader = Arc<dyn Fn(ProviderLoaderContext) -> BoxFuture<'static, Result<JsonMap>> + Send + Sync>;

/// What the loader of a provider receives: the shop the provider is called
/// for, and what that shop saved for it.
#[derive(Clone)]
pub struct ProviderLoaderContext {
    /// The key the provider is registered under.
    pub provider: String,
    pub shop: String,
    pub shopify_app: String,
    pub db: PgPool,
    /// What the shop saved for the provider, decrypted, passwords included:
    /// empty when it saved nothing. What the loader returns is not merged
    /// with it.
    pub stored: JsonMap,
    pub app: OpenShop,
}

impl ProviderLoaderContext {
    /// The value the shop saved under `key` (`accountId`): an `Option` for a
    /// field it may leave blank. The error names the field and never quotes
    /// what is saved.
    pub fn stored_field<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        let value = self.stored.get(key).cloned().unwrap_or(Value::Null);
        let missing = value.is_null();
        serde_json::from_value(value).map_err(|_| {
            let problem = if missing {
                missing_field(key)
            } else {
                unexpected_field(key)
            };
            public_error(format!(
                "Invalid configuration for provider \"{}\": {problem}",
                self.provider
            ))
        })
    }
}

/// Without the stored values, which can be credentials.
impl fmt::Debug for ProviderLoaderContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderLoaderContext")
            .field("provider", &self.provider)
            .field("shop", &self.shop)
            .field("shopify_app", &self.shopify_app)
            .finish_non_exhaustive()
    }
}

/// A typed reference to a provider method: the provider it belongs to, its
/// name, and the types of its arguments (`A`) and of its result (`R`).
///
/// A `#[provider]` block declares one per method, `Warehouse::PUSH`: it is
/// what [`Provider::handle`] implements, and what names the fake of the
/// method in a test, `ctx.fakes.for_call(Warehouse::PUSH)`. The names are
/// then written in a single place, and the compiler checks the arguments and
/// the result of every call.
///
/// ```
/// use openshop::builder::ProviderCall;
///
/// const PUSH: ProviderCall<Vec<String>, usize> = ProviderCall::new("warehouse", "push");
/// assert_eq!(PUSH.provider(), "warehouse");
/// assert_eq!(PUSH.method(), "push");
/// ```
///
/// `provider` is the key the provider is registered under: its own name with
/// `.provider(..)`, or the key given to `.provider_as(..)`. Building the
/// configuration fails when they differ.
pub struct ProviderCall<A, R> {
    provider: &'static str,
    method: &'static str,
    types: PhantomData<fn(A) -> R>,
}

impl<A, R> ProviderCall<A, R> {
    pub const fn new(provider: &'static str, method: &'static str) -> Self {
        Self {
            provider,
            method,
            types: PhantomData,
        }
    }

    pub const fn provider(&self) -> &'static str {
        self.provider
    }

    pub const fn method(&self) -> &'static str {
        self.method
    }
}

impl<A, R> Clone for ProviderCall<A, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<A, R> Copy for ProviderCall<A, R> {}

impl<A, R> fmt::Debug for ProviderCall<A, R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderCall")
            .field("provider", &self.provider)
            .field("method", &self.method)
            .finish()
    }
}

/// The saved configuration of a provider as a struct: its fields are the
/// fields of the configuration form. Implemented by `#[derive(ProviderConfig)]`.
pub trait ProviderConfig: Sized {
    /// The name of each field of the form and the key it is saved under, in
    /// the order of the struct: `("api_url", "apiUrl")`.
    const FIELD_KEYS: &'static [(&'static str, &'static str)];

    /// The keys of the `#[field(dynamic)]`s: only the `#[loader]` of the
    /// provider gives them a value, and they are neither in the form nor saved.
    const DYNAMIC_KEYS: &'static [&'static str] = &[];

    /// The fields of the form, in the order of the struct.
    fn fields() -> Fields;

    /// Reads a saved configuration. The error names the field that does not
    /// fit, and does not quote its value.
    fn from_config(config: JsonMap) -> std::result::Result<Self, String>;

    /// The configuration as it is saved: each field under its key. The error
    /// names the field that could not be serialized.
    fn to_config(&self) -> Result<JsonMap>;
}

/// A Rust type a field of a provider configuration can have.
///
/// | Rust | Field |
/// | --- | --- |
/// | `String` | `text`; `password` or `select` when the field says so |
/// | `bool` | `checkbox` |
/// | Integers and floats | `number` |
/// | `Option<T>` | The field of `T`, optional |
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a type a provider field can have",
    note = "use `String`, `bool`, a number type, or an `Option` of them"
)]
pub trait ProviderField: DeserializeOwned + Serialize {
    /// Whether the form accepts the field left blank.
    const OPTIONAL: bool = false;

    /// The field of the form for a value of this type.
    fn field(label: &str) -> Field;
}

impl ProviderField for String {
    fn field(label: &str) -> Field {
        Field::text(label)
    }
}

impl ProviderField for bool {
    fn field(label: &str) -> Field {
        Field::checkbox(label)
    }
}

macro_rules! number_field {
    ($($number:ty),+ => $field:expr) => {$(
        impl ProviderField for $number {
            fn field(label: &str) -> Field {
                let field: fn(&str) -> Field = $field;
                field(label)
            }
        }
    )+};
}

// The form refuses what the type cannot hold when the value is saved: a
// fraction for an integer, a negative number for an unsigned one.
number_field!(i8, i16, i32, i64, isize => |label| Field::number(label).validate(crate::validators::integer()));
number_field!(u8, u16, u32, u64, usize => |label| Field::number(label).validate(crate::validators::integer_min(0)));
number_field!(f32, f64 => |label| Field::number(label));

impl<T: ProviderField> ProviderField for Option<T> {
    const OPTIONAL: bool = true;

    fn field(label: &str) -> Field {
        T::field(label).optional()
    }
}

/// Takes the value of a field out of a saved configuration. Used by the code
/// `#[derive(ProviderConfig)]` generates.
#[doc(hidden)]
pub fn provider_field_value<T: DeserializeOwned>(config: &mut JsonMap, key: &str) -> std::result::Result<T, String> {
    let value = config.remove(key).unwrap_or(Value::Null);
    let missing = value.is_null();
    serde_json::from_value(value).map_err(|_| {
        if missing {
            missing_field(key)
        } else {
            unexpected_field(key)
        }
    })
}

/// The value of a field as it is kept in a configuration. The error names the
/// field and never quotes what its `Serialize` says. Used by the code
/// `#[derive(ProviderConfig)]` generates.
#[doc(hidden)]
pub fn provider_field_to_value<T: Serialize>(value: &T, key: &str) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| public_error(format!("field `{key}` could not be serialized")))
}

/// What a provider method returns: a `Result` whose error converts to
/// [`anyhow::Error`]. Lets generated code name the success type.
#[diagnostic::on_unimplemented(
    message = "a provider method returns a `Result`, not `{Self}`",
    note = "return `openshop::Result<T>`, with `T` the value the caller receives"
)]
pub trait MethodResult {
    type Ok;

    fn into_result(self) -> Result<Self::Ok>;
}

impl<T, E: Into<anyhow::Error>> MethodResult for std::result::Result<T, E> {
    type Ok = T;

    fn into_result(self) -> Result<T> {
        self.map_err(Into::into)
    }
}

/// What is wrong with a field, told by its key and never by its value.
fn missing_field(key: &str) -> String {
    format!("missing field `{key}`")
}

fn unexpected_field(key: &str) -> String {
    format!("field `{key}` does not have the expected type")
}

/// The configuration of the provider does not fit the type its methods
/// expect, for a reason that cannot be told without quoting it.
#[derive(Debug)]
pub(crate) struct InvalidProviderConfig(String);

impl fmt::Display for InvalidProviderConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Invalid configuration for provider \"{}\": it does not have the expected type",
            self.0
        )
    }
}

impl std::error::Error for InvalidProviderConfig {}

/// The configuration of a provider as the type its methods expect. `fields`
/// are the keys of its form.
///
/// The error of a `Deserialize` can quote the configuration in any way, and
/// is never shown: it only selects which of the problems the form can have is
/// told.
fn typed_provider_config<C: DeserializeOwned>(provider: &str, fields: &[String], config: JsonMap) -> Result<C> {
    let read = || serde_json::from_value(Value::Object(config)).map_err(|error: serde_json::Error| error.to_string());
    let problem = match private_panics::run_sync(read) {
        Ok(Ok(config)) => return Ok(config),
        Ok(Err(error)) => fields
            .iter()
            .flat_map(|key| [missing_field(key), unexpected_field(key)])
            .find(|problem| *problem == error),
        Err(_) => None,
    };
    Err(match problem {
        Some(problem) => public_error(format!("Invalid configuration for provider \"{provider}\": {problem}")),
        None => InvalidProviderConfig(provider.to_string()).into(),
    })
}

/// The arguments of a call as the type its method expects.
fn typed_arguments<A: DeserializeOwned>(label: &str, args: Value) -> Result<A> {
    serde_json::from_value(args).map_err(|error| anyhow!("Invalid arguments for \"{label}\": {error}"))
}

/// An external service with per-shop credentials and callable methods.
#[derive(Clone)]
pub struct Provider {
    pub name: String,
    pub fields: Fields,
    pub transformer: Option<ProviderTransformer>,
    pub checker: Option<ProviderChecker>,
    pub loader: Option<ProviderLoader>,
    pub methods: IndexMap<String, ProviderMethod>,
    /// Provider and method named by each call registered with [`Provider::handle`].
    pub(crate) typed_calls: Vec<(&'static str, &'static str)>,
}

impl Provider {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            fields: IndexMap::new(),
            transformer: None,
            checker: None,
            loader: None,
            methods: IndexMap::new(),
            typed_calls: Vec::new(),
        }
    }

    pub fn field(mut self, name: impl Into<String>, field: Field) -> Self {
        self.fields.insert(name.into(), field);
        self
    }

    /// The keys the form has so far: what an error about a configuration may name.
    fn field_keys(&self) -> Vec<String> {
        self.fields.keys().cloned().collect()
    }

    /// Adds several fields, such as those of a [`ProviderConfig`] struct.
    pub fn fields(mut self, fields: Fields) -> Self {
        self.fields.extend(fields);
        self
    }

    pub fn transformer(mut self, transformer: impl Fn(JsonMap) -> Value + Send + Sync + 'static) -> Self {
        self.transformer = Some(Arc::new(transformer));
        self
    }

    pub fn checker<F, Fut>(mut self, checker: F) -> Self
    where
        F: Fn(JsonMap) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool>> + Send + 'static,
    {
        self.checker = Some(Arc::new(move |config| Box::pin(checker(config))));
        self
    }

    /// Like [`Provider::checker`], with the configuration deserialized into `C`.
    pub fn typed_checker<C, F, Fut>(self, checker: F) -> Self
    where
        C: DeserializeOwned + Send + 'static,
        F: Fn(C) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool>> + Send + 'static,
    {
        let provider = self.name.clone();
        let fields = self.field_keys();
        self.checker(move |config| {
            let check = typed_provider_config(&provider, &fields, config).map(&checker);
            async move { check?.await }
        })
    }

    /// Loads the configuration the checker and the methods receive from
    /// elsewhere, such as a vault or an API, instead of using the one the shop
    /// saved, which the loader reads in [`stored`](ProviderLoaderContext::stored).
    ///
    /// Run at the first call of a method of the provider in a context, whose
    /// connectors keep the result, and at each connection check. The result
    /// stays in memory: it is never saved, nor shown.
    ///
    /// ```
    /// use openshop::builder::{Field, Provider};
    /// use openshop::json;
    ///
    /// # async fn token_of(_account: &str) -> openshop::Result<String> { Ok(String::new()) }
    /// Provider::new("erp")
    ///     .field("account", Field::text("Account"))
    ///     .loader(|ctx| async move {
    ///         let account: String = ctx.stored_field("account")?;
    ///         let mut config = ctx.stored;
    ///         config.insert("token".to_string(), json!(token_of(&account).await?));
    ///         Ok(config)
    ///     })
    ///     .method("ping", |config, _| async move { Ok(json!(config.contains_key("token"))) });
    /// ```
    pub fn loader<F, Fut>(mut self, loader: F) -> Self
    where
        F: Fn(ProviderLoaderContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<JsonMap>> + Send + 'static,
    {
        self.loader = Some(Arc::new(move |ctx| Box::pin(loader(ctx))));
        self
    }

    /// Registers a method taking the shop configuration and raw JSON arguments.
    pub fn method<F, Fut>(mut self, name: impl Into<String>, method: F) -> Self
    where
        F: Fn(JsonMap, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value>> + Send + 'static,
    {
        self.methods.insert(
            name.into(),
            Arc::new(move |config, args| Box::pin(method(config, args))),
        );
        self
    }

    /// Registers a method with serde-typed arguments and return value.
    pub fn typed_method<A, R, F, Fut>(self, name: impl Into<String>, method: F) -> Self
    where
        A: DeserializeOwned + Send + 'static,
        R: Serialize + 'static,
        F: Fn(JsonMap, A) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        let name = name.into();
        let label = name.clone();
        self.method(name, move |config, args| {
            let call = typed_arguments(&label, args).map(|args| method(config, args));
            async move { Ok(serde_json::to_value(call?.await?)?) }
        })
    }

    /// Implements a typed [`ProviderCall`]: the method receives the shop
    /// configuration deserialized into `C` and the arguments of the call.
    ///
    /// `C` is any `serde` type matching the fields of the provider. Name its
    /// fields after them, usually with `#[serde(rename_all = "camelCase")]`, and
    /// use `Option` for optional fields. Add the fields first: an error about a
    /// configuration that does not fit names those the provider has here.
    pub fn handle<C, A, R, F, Fut>(mut self, call: ProviderCall<A, R>, method: F) -> Self
    where
        C: DeserializeOwned + Send + 'static,
        A: DeserializeOwned + Send + 'static,
        R: Serialize + 'static,
        F: Fn(C, A) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
    {
        let (provider, name) = (call.provider(), call.method());
        self.typed_calls.push((provider, name));
        let label = format!("{provider}.{name}");
        let fields = self.field_keys();
        self.method(name, move |config, args| {
            let call = typed_provider_config(provider, &fields, config)
                .and_then(|config| Ok(method(config, typed_arguments(&label, args)?)));
            async move { Ok(serde_json::to_value(call?.await?)?) }
        })
    }
}

// ─── Shop scope ──────────────────────────────────────────────────────

/// What a handler runs for: a shop, the Shopify app that serves it, and the
/// application. Implemented by the contexts that belong to a shop, so that
/// what needs one takes the context itself: `sync_orders::dispatch(&ctx, …)`,
/// `Review::of(&ctx)`.
pub trait ShopScope {
    /// The domain of the shop.
    fn shop(&self) -> &str;

    /// The name OpenShop gives the Shopify app the shop is served by: the key
    /// of `shopify.apps`, or `default` for the app of the environment.
    fn shopify_app(&self) -> &str;

    fn app(&self) -> &OpenShop;

    /// The run of the context, when it is the one of a flow: the parent of
    /// the runs it dispatches ([`DispatchOptions::for_scope`](crate::DispatchOptions::for_scope),
    /// the `dispatch` of a `#[flow]`).
    fn run_id(&self) -> Option<Uuid> {
        None
    }

    /// The connectors of the context, which forget the configuration they
    /// loaded when the context saves or removes one with `config_of`.
    #[doc(hidden)]
    fn scope_connectors(&self) -> Option<&Connectors> {
        None
    }

    /// The handle of the app on Shopify, which the URLs of the Shopify admin
    /// name it by (`charges/{app_handle}/pricing_plans`): the `handle` of its
    /// `shopify.app*.toml` (the one whose `client_id` is its API key). Not
    /// [`shopify_app`](Self::shopify_app), the name OpenShop gives it.
    ///
    /// Fails when the file has no `handle`, with an error that says to add
    /// it: Shopify does not take the client ID in those URLs.
    fn app_handle(&self) -> Result<&str> {
        self.app().apps().by_handle(Some(self.shopify_app()))?.app_handle()
    }

    /// A page of the Shopify admin of the shop, `path` being what follows the
    /// admin of the store (`settings/payments`): Shopify's, or at the
    /// `admin_origin` of the [Shopify endpoints](crate::ShopifyEndpoints::admin_url).
    fn admin_url(&self, path: &str) -> String {
        self.app().shopify_endpoints().admin_url(self.shop(), path)
    }
}

impl ShopScope for ProviderLoaderContext {
    fn shop(&self) -> &str {
        &self.shop
    }

    fn shopify_app(&self) -> &str {
        &self.shopify_app
    }

    fn app(&self) -> &OpenShop {
        &self.app
    }
}

macro_rules! shop_scope {
    ($($context:ty),+ $(,)?) => {$(
        impl ShopScope for $context {
            fn shop(&self) -> &str {
                &self.shop
            }

            fn shopify_app(&self) -> &str {
                &self.shopify_app
            }

            fn app(&self) -> &OpenShop {
                &self.app
            }

            fn scope_connectors(&self) -> Option<&Connectors> {
                Some(&self.connectors)
            }
        }
    )+};
}

impl ShopScope for FlowContext {
    fn shop(&self) -> &str {
        &self.shop
    }

    fn shopify_app(&self) -> &str {
        &self.shopify_app
    }

    fn app(&self) -> &OpenShop {
        &self.app
    }

    fn run_id(&self) -> Option<Uuid> {
        Some(self.run_id)
    }

    fn scope_connectors(&self) -> Option<&Connectors> {
        Some(&self.connectors)
    }
}

shop_scope!(
    WebhookContext,
    ProxyContext,
    RouteShopContext,
    McpContext,
    crate::admin::AdminContext
);

// ─── Flow ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StepOptions {
    pub timeout: Option<Duration>,
}

impl StepOptions {
    pub fn timeout(timeout: Duration) -> Self {
        Self { timeout: Some(timeout) }
    }
}

/// Everything a flow run can use.
#[derive(Clone)]
pub struct FlowContext {
    /// The run being executed: the `id` of its [`FlowRun`](crate::db::schema::FlowRun).
    /// The runs the flow dispatches record it as their `parent_run_id`.
    pub run_id: Uuid,
    /// Validated run input.
    pub input: Value,
    pub connectors: Connectors,
    pub shopify: ShopifyClient,
    pub shop: String,
    pub shopify_app: String,
    pub step: StepExecutor,
    pub logger: FlowLogger,
    /// Cancelled when the run is canceled. Pass it to cancellable work in long steps.
    pub signal: CancellationToken,
    pub db: PgPool,
    pub app: OpenShop,
}

impl FlowContext {
    /// Deserializes the validated input into a typed value.
    pub fn input<T: DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_value(self.input.clone())?)
    }
}

/// Validates run input and exposes its JSON Schema to the admin UI and MCP.
#[derive(Clone)]
pub struct InputSchema {
    pub json_schema: Value,
    parse: Arc<dyn Fn(Value) -> Result<Value, String> + Send + Sync>,
}

impl InputSchema {
    pub fn custom(json_schema: Value, parse: impl Fn(Value) -> Result<Value, String> + Send + Sync + 'static) -> Self {
        Self {
            json_schema,
            parse: Arc::new(parse),
        }
    }

    /// Accepts any JSON value.
    pub fn any() -> Self {
        Self::custom(Value::Object(JsonMap::new()), Ok)
    }

    /// Derives the schema from a Rust type: the value must satisfy the generated
    /// JSON Schema and deserialize into `T`.
    pub fn of<T: DeserializeOwned + schemars::JsonSchema>() -> Self {
        let json_schema = serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null);
        let schema = json_schema.clone();
        Self::custom(json_schema, move |value| {
            crate::server::mcp::schema::validate_json_schema(&value, &schema, "input")?;
            serde_json::from_value::<T>(value.clone()).map_err(|error| error.to_string())?;
            Ok(value)
        })
    }

    /// Returns the validated value or a short error summary.
    pub fn parse(&self, value: Value) -> Result<Value, String> {
        (self.parse)(value)
    }
}

impl std::fmt::Debug for InputSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputSchema")
            .field("json_schema", &self.json_schema)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Concurrency {
    /// Refuse to queue a run while another one is active for the same shop.
    #[default]
    Reject,
    Allow,
}

pub type FlowRunFn = Arc<dyn Fn(FlowContext) -> BoxFuture<'static, Result<()>> + Send + Sync>;

/// The concurrency key of a run, from its input: see [`Flow::concurrency_key`].
pub type ConcurrencyKeyFn = Arc<dyn Fn(&Value) -> Option<String> + Send + Sync>;

/// Background work made of named, checkpointed steps.
#[derive(Clone)]
pub struct Flow {
    pub name: String,
    pub input: Option<InputSchema>,
    pub timeout: Option<Duration>,
    pub step_timeout: Option<Duration>,
    pub concurrency: Option<Concurrency>,
    /// The key of a run, from its input: see [`Flow::concurrency_key`].
    pub concurrency_key: Option<ConcurrencyKeyFn>,
    pub retry_policy: RetryPolicy,
    pub run: FlowRunFn,
}

impl Flow {
    pub fn new<F, Fut>(name: impl Into<String>, run: F) -> Self
    where
        F: Fn(FlowContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        Self {
            name: name.into(),
            input: None,
            timeout: None,
            step_timeout: None,
            concurrency: None,
            concurrency_key: None,
            retry_policy: RetryPolicy::default(),
            run: Arc::new(move |ctx| Box::pin(run(ctx))),
        }
    }

    pub fn input<T: DeserializeOwned + schemars::JsonSchema>(self) -> Self {
        self.input_schema(InputSchema::of::<T>())
    }

    pub fn input_schema(mut self, schema: InputSchema) -> Self {
        self.input = Some(schema);
        self
    }

    /// Maximum wall-clock duration of a run, including retries and sleeps.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Default timeout applied to every step.
    pub fn step_timeout(mut self, timeout: Duration) -> Self {
        self.step_timeout = Some(timeout);
        self
    }

    pub fn concurrency(mut self, concurrency: Concurrency) -> Self {
        self.concurrency = Some(concurrency);
        self
    }

    /// One active run per resource, rather than per flow: a run is refused,
    /// with a [`FlowConcurrencyError`](crate::FlowConcurrencyError), while
    /// another run of the flow for the same shop with the same key is
    /// `pending`, `running` or `sleeping`. `key` reads the input of the run:
    /// `|input: &ExportOrder| input.order_id`. A run whose input `key` cannot
    /// read has no key. A key given to the dispatch
    /// ([`DispatchOptions::concurrency_key`](crate::DispatchOptions::concurrency_key))
    /// wins over this one.
    ///
    /// Use it with `Concurrency::Allow`: a flow that rejects concurrent runs
    /// already allows one active run per shop, whatever its key.
    pub fn concurrency_key<T, K>(mut self, key: impl Fn(&T) -> K + Send + Sync + 'static) -> Self
    where
        T: DeserializeOwned,
        K: std::fmt::Display,
    {
        self.concurrency_key = Some(Arc::new(move |input: &Value| {
            let input = T::deserialize(input).ok()?;
            Some(key(&input).to_string())
        }));
        self
    }

    pub fn retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }
}

// ─── Config pieces ───────────────────────────────────────────────────

/// Which shops a cron runs for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CronShops {
    /// Runs once without shop context.
    #[default]
    Global,
    /// Runs once per installed shop.
    All,
    /// Runs only for this shop.
    Shop(String),
    Shops(Vec<String>),
}

impl CronShops {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Global => Value::from("global"),
            Self::All => Value::from("all"),
            Self::Shop(shop) => Value::from(shop.clone()),
            Self::Shops(shops) => Value::from(shops.clone()),
        }
    }
}

impl CronShops {
    /// Whether a shop may see a cron: one that runs for no shop or for every
    /// shop says nothing about others, one that names shops is seen by those.
    pub fn is_visible_to(&self, shop: &str) -> bool {
        match self {
            Self::Global | Self::All => true,
            Self::Shop(named) => named == shop,
            Self::Shops(named) => named.iter().any(|named| named == shop),
        }
    }

    /// [`CronShops::to_json`] for a shop that sees the cron: the shops it
    /// names are reduced to that shop, never the others.
    pub fn to_json_for(&self, shop: &str) -> Value {
        match self {
            Self::Shop(_) => Value::from(shop),
            Self::Shops(_) => Value::from(vec![shop]),
            Self::Global | Self::All => self.to_json(),
        }
    }
}

/// A schedule on which a flow runs. Without [`Cron::all_shops`],
/// [`Cron::shop`] or [`Cron::shops`], the flow runs once, for no shop.
#[derive(Debug, Clone, PartialEq)]
pub struct Cron {
    pub name: Option<String>,
    pub schedule: String,
    pub flow: String,
    pub input: Option<Value>,
    pub shops: CronShops,
    /// The IANA time zone the schedule is read in. UTC when unset.
    pub timezone: Option<String>,
}

impl Cron {
    pub fn new(schedule: impl Into<String>, flow: impl Into<String>) -> Self {
        Self {
            name: None,
            schedule: schedule.into(),
            flow: flow.into(),
            input: None,
            shops: CronShops::Global,
            timezone: None,
        }
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn input(mut self, input: Value) -> Self {
        self.input = Some(input);
        self
    }

    /// Reads the schedule in an IANA time zone such as `Europe/Paris`, daylight
    /// saving time included. Without it, the schedule is read in UTC.
    pub fn timezone(mut self, timezone: impl Into<String>) -> Self {
        self.timezone = Some(timezone.into());
        self
    }

    /// Runs once for each shop the application is installed on.
    pub fn all_shops(mut self) -> Self {
        self.shops = CronShops::All;
        self
    }

    /// Runs for this shop only.
    pub fn shop(mut self, shop: impl Into<String>) -> Self {
        self.shops = CronShops::Shop(shop.into());
        self
    }

    /// Runs for each of these shops.
    pub fn shops<I, S>(mut self, shops: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.shops = CronShops::Shops(shops.into_iter().map(Into::into).collect());
        self
    }

    /// Stable identifier used for per-shop overrides: `flow:schedule`.
    pub fn key(&self) -> String {
        format!("{}:{}", self.flow, self.schedule)
    }

    pub fn shops_json(&self) -> Value {
        self.shops.to_json()
    }

    /// Whether a shop may see this cron, its input and its shops.
    pub fn is_visible_to(&self, shop: &str) -> bool {
        self.shops.is_visible_to(shop)
    }

    /// The shops of the cron as a shop sees them: only itself among those named.
    pub fn shops_json_for(&self, shop: &str) -> Value {
        self.shops.to_json_for(shop)
    }
}

/// Everything the handler of a webhook can use.
#[derive(Clone)]
pub struct WebhookContext {
    pub topic: String,
    pub shop: String,
    pub shopify_app: String,
    pub payload: Value,
    pub api_version: String,
    pub db: PgPool,
    /// The Admin API of the shop. Nothing is read before the first request.
    pub shopify: ShopifyClient,
    /// The providers of the shop. Nothing is read before the first call.
    pub connectors: Connectors,
    /// Logs for the shop and the topic, as `ctx.logger` of a flow does for
    /// its run: to the process logger, not to the database.
    pub logger: ContextLogger,
    pub app: OpenShop,
}

pub type WebhookFn = Arc<dyn Fn(WebhookContext) -> BoxFuture<'static, Result<()>> + Send + Sync>;

#[derive(Clone)]
pub struct Webhook {
    pub run: WebhookFn,
}

impl Webhook {
    pub fn new<F, Fut>(run: F) -> Self
    where
        F: Fn(WebhookContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        Self {
            run: Arc::new(move |ctx| Box::pin(run(ctx))),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShopifyConfig {
    /// Global OAuth scopes. If omitted, OpenShop reads scopes from Shopify TOML files when available.
    pub scopes: Option<String>,
    /// Multiple Shopify apps served by the same OpenShop instance. Omit for env-based single-app mode.
    pub apps: Option<IndexMap<String, ShopifyAppConfig>>,
}

/// `Debug` does not show `api_secret`.
#[derive(Clone, PartialEq, Eq)]
pub enum ShopifyAppConfig {
    Toml {
        /// Shopify app TOML path, relative to the project root. OpenShop reads client_id and app URL from it.
        toml: String,
        /// Shopify API secret. Keep it in env-backed config, not in TOML.
        api_secret: String,
        /// Optional app URL override. Defaults to TOML application_url, HOST, or SHOPIFY_APP_URL.
        app_url: Option<String>,
    },
    Keys {
        /// Shopify API key/client ID for non-TOML setups.
        api_key: String,
        api_secret: String,
        /// Public app URL used for OAuth redirects.
        app_url: Option<String>,
    },
}

impl std::fmt::Debug for ShopifyAppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::runtime::redact::redacted;
        match self {
            Self::Toml {
                toml,
                api_secret,
                app_url,
            } => f
                .debug_struct("Toml")
                .field("toml", toml)
                .field("api_secret", &redacted(api_secret))
                .field("app_url", app_url)
                .finish(),
            Self::Keys {
                api_key,
                api_secret,
                app_url,
            } => f
                .debug_struct("Keys")
                .field("api_key", api_key)
                .field("api_secret", &redacted(api_secret))
                .field("app_url", app_url)
                .finish(),
        }
    }
}

impl ShopifyAppConfig {
    pub fn api_secret(&self) -> &str {
        match self {
            Self::Toml { api_secret, .. } | Self::Keys { api_secret, .. } => api_secret,
        }
    }

    pub fn app_url(&self) -> Option<&str> {
        match self {
            Self::Toml { app_url, .. } | Self::Keys { app_url, .. } => app_url.as_deref(),
        }
    }
}

/// Called when a flow run fails, with the flow name.
pub type OnErrorFn = Arc<dyn Fn(Arc<anyhow::Error>, ErrorContext) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorContext {
    pub flow: Option<String>,
    pub step: Option<String>,
}

// ─── Shopify Function ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FunctionType {
    Discount,
    CartTransform,
    DeliveryCustomization,
    PaymentCustomization,
    CheckoutValidation,
    FulfillmentConstraints,
}

impl FunctionType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discount => "discount",
            Self::CartTransform => "cart-transform",
            Self::DeliveryCustomization => "delivery-customization",
            Self::PaymentCustomization => "payment-customization",
            Self::CheckoutValidation => "checkout-validation",
            Self::FulfillmentConstraints => "fulfillment-constraints",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiscountMode {
    Automatic,
    Code,
}

impl DiscountMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::Code => "code",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "automatic" => Some(Self::Automatic),
            "code" => Some(Self::Code),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CombinesWith {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_discounts: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_discounts: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shipping_discounts: Option<bool>,
}

#[derive(Clone)]
pub enum FunctionTitle {
    Static(String),
    /// Computed from the validated instance configuration.
    Dynamic(Arc<dyn Fn(&JsonMap) -> String + Send + Sync>),
}

impl From<&str> for FunctionTitle {
    fn from(value: &str) -> Self {
        Self::Static(value.to_string())
    }
}

impl From<String> for FunctionTitle {
    fn from(value: String) -> Self {
        Self::Static(value)
    }
}

#[derive(Clone)]
pub struct FunctionOwner {
    pub title: FunctionTitle,
    // Discount-specific
    pub starts_at: Option<bool>,
    pub ends_at: Option<bool>,
    pub usage_limit: Option<bool>,
    pub combines_with: Option<CombinesWith>,
    pub applies_on_each_item: Option<bool>,
    // Non-discount
    pub enabled: Option<bool>,
}

impl FunctionOwner {
    pub fn new(title: impl Into<FunctionTitle>) -> Self {
        Self {
            title: title.into(),
            starts_at: None,
            ends_at: None,
            usage_limit: None,
            combines_with: None,
            applies_on_each_item: None,
            enabled: None,
        }
    }

    pub fn dynamic_title(title: impl Fn(&JsonMap) -> String + Send + Sync + 'static) -> Self {
        Self::new(FunctionTitle::Dynamic(Arc::new(title)))
    }

    pub fn starts_at(mut self, value: bool) -> Self {
        self.starts_at = Some(value);
        self
    }

    pub fn ends_at(mut self, value: bool) -> Self {
        self.ends_at = Some(value);
        self
    }

    pub fn usage_limit(mut self, value: bool) -> Self {
        self.usage_limit = Some(value);
        self
    }

    pub fn combines_with(mut self, value: CombinesWith) -> Self {
        self.combines_with = Some(value);
        self
    }

    pub fn applies_on_each_item(mut self, value: bool) -> Self {
        self.applies_on_each_item = Some(value);
        self
    }

    pub fn enabled(mut self, value: bool) -> Self {
        self.enabled = Some(value);
        self
    }
}

/// A Shopify Function whose instances are managed from the admin UI.
#[derive(Clone)]
pub struct Function {
    pub function_type: FunctionType,
    pub handle: String,
    /// Merchant-facing label used by OpenShop. Shopify owners may not have a title.
    pub label: Option<String>,
    pub modes: Option<Vec<DiscountMode>>,
    pub owner: Option<FunctionOwner>,
    pub config: Fields,
}

impl Function {
    pub fn new(function_type: FunctionType, handle: impl Into<String>) -> Self {
        Self {
            function_type,
            handle: handle.into(),
            label: None,
            modes: None,
            owner: None,
            config: IndexMap::new(),
        }
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn modes(mut self, modes: impl IntoIterator<Item = DiscountMode>) -> Self {
        self.modes = Some(modes.into_iter().collect());
        self
    }

    pub fn owner(mut self, owner: FunctionOwner) -> Self {
        self.owner = Some(owner);
        self
    }

    pub fn field(mut self, name: impl Into<String>, field: Field) -> Self {
        self.config.insert(name.into(), field);
        self
    }

    pub(crate) fn first_mode(&self) -> DiscountMode {
        self.modes
            .as_ref()
            .and_then(|modes| modes.first().copied())
            .unwrap_or(DiscountMode::Automatic)
    }
}

/// A struct that is the configuration of a Shopify Function: its fields are
/// the form of an instance. Implemented by `#[derive(FunctionConfig)]`.
pub trait FunctionConfig: Sized {
    /// The name the function is registered under.
    const NAME: &'static str;

    /// The function, with the fields of the struct as its form.
    fn definition() -> Function;

    /// Reads the configuration of an instance.
    fn from_config(config: JsonMap) -> Result<Self, String>;
}

// ─── App Proxy ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProxyResponseType {
    Liquid,
    #[default]
    Json,
    Html,
}

impl ProxyResponseType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Liquid => "liquid",
            Self::Json => "json",
            Self::Html => "html",
        }
    }
}

/// How the shop and customer identity of a proxy request were established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ProxyAuthKind {
    #[serde(rename = "appProxyHmac")]
    AppProxyHmac,
    #[serde(rename = "customerAccountJwt")]
    CustomerAccountJwt,
}

#[derive(Clone)]
pub struct ProxyContext {
    /// Shop domain (from the signed query or the JWT `dest` claim).
    pub shop: String,
    /// Internal OpenShop Shopify app handle that authenticated this request.
    pub shopify_app: String,
    /// Customer ID as a numeric string (signed `logged_in_customer_id` or JWT `sub`). Always trusted.
    pub customer_id: Option<String>,
    pub auth: ProxyAuthKind,
    pub query: IndexMap<String, String>,
    pub params: IndexMap<String, String>,
    /// Header names are lowercase.
    pub headers: IndexMap<String, String>,
    pub path: String,
    pub method: String,
    pub body: Option<Value>,
    pub db: PgPool,
    /// The Admin API of the shop. Nothing is read before the first request.
    pub shopify: ShopifyClient,
    /// The providers of the shop. Nothing is read before the first call.
    pub connectors: Connectors,
    pub app: OpenShop,
}

pub type ProxyHandler = Arc<dyn Fn(ProxyContext) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

/// Handlers for a storefront app proxy path. A string result is sent as Liquid
/// or HTML for those response types; everything else is sent as JSON.
#[derive(Clone, Default)]
pub struct Proxy {
    pub response_type: ProxyResponseType,
    /// The handler of each method, by its name: `GET`, `POST`…
    pub handlers: IndexMap<&'static str, ProxyHandler>,
}

macro_rules! proxy_methods {
    ($($name:ident => $method:literal),*) => {
        $(
            pub fn $name<F, Fut>(mut self, handler: F) -> Self
            where
                F: Fn(ProxyContext) -> Fut + Send + Sync + 'static,
                Fut: Future<Output = Result<Value>> + Send + 'static,
            {
                self.handlers.insert($method, Arc::new(move |ctx| Box::pin(handler(ctx))));
                self
            }
        )*
    };
}

impl Proxy {
    pub fn new(response_type: ProxyResponseType) -> Self {
        Self {
            response_type,
            handlers: IndexMap::new(),
        }
    }

    proxy_methods!(get => "GET", post => "POST", put => "PUT", delete => "DELETE", patch => "PATCH");

    /// Adds the handlers of another definition of the same path. Fails, and
    /// adds nothing, when both handle a method or answer with different
    /// response types.
    pub(crate) fn merge(&mut self, other: Self) -> Result<(), String> {
        if self.response_type != other.response_type {
            return Err(format!(
                "answers with both {} and {}; a path has one response type",
                self.response_type.as_str(),
                other.response_type.as_str()
            ));
        }
        if let Some(method) = other.handlers.keys().find(|method| self.handlers.contains_key(*method)) {
            return Err(format!("handles {method} twice"));
        }
        self.handlers.extend(other.handlers);
        Ok(())
    }
}

// ─── Public server routes ──────────────────────────────────────────

/// An actively installed shop, as a public route resolves it: its identity
/// and what the other contexts give for a shop.
#[derive(Clone)]
pub struct RouteShopContext {
    pub shop: String,
    pub shopify_app: String,
    pub db: PgPool,
    pub shopify: ShopifyClient,
    pub connectors: Connectors,
    /// Logs to the runtime logger with `shop` and `shopifyApp`, and the
    /// `route` that resolved the shop: see [`ContextLogger`].
    pub logger: ContextLogger,
    pub app: OpenShop,
}

/// The shop a public route asks for: its domain and, when the application
/// serves several Shopify apps, the handle of the app. A domain alone names
/// the shop for the single-app setup: `ctx.for_shop("demo.myshopify.com")`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteShopInput {
    pub shop: String,
    pub shopify_app: Option<String>,
}

impl RouteShopInput {
    pub fn new(shop: impl Into<String>) -> Self {
        Self {
            shop: shop.into(),
            shopify_app: None,
        }
    }

    pub fn shopify_app(mut self, handle: impl Into<String>) -> Self {
        self.shopify_app = Some(handle.into());
        self
    }
}

impl From<&str> for RouteShopInput {
    fn from(shop: &str) -> Self {
        Self::new(shop)
    }
}

impl From<String> for RouteShopInput {
    fn from(shop: String) -> Self {
        Self::new(shop)
    }
}

impl From<&String> for RouteShopInput {
    fn from(shop: &String) -> Self {
        Self::new(shop.as_str())
    }
}

/// The incoming request with its body fully read.
#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub method: axum::http::Method,
    pub uri: axum::http::Uri,
    pub headers: axum::http::HeaderMap,
    pub body: axum::body::Bytes,
}

impl RouteRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// Query parameters; the first value wins for repeated keys.
    pub fn query(&self) -> IndexMap<String, String> {
        crate::server::http::parse_query(self.uri.query())
    }

    /// The `shop` of the query, as [`RouteContext::for_shop`] reads a shop:
    /// trimmed, lowercased, `demo.myshopify.com` from a URL too. `None` when
    /// there is none, or when it is not a `*.myshopify.com` domain: answer
    /// `400` then, before building a link with it. Not verified: anyone can
    /// write it. [`RouteContext::shopify_launch`] gives the shop Shopify
    /// signed.
    pub fn query_shop(&self) -> Option<String> {
        self.query()
            .get("shop")
            .and_then(|shop| crate::server::shop_domain::normalize_shop_domain(shop))
    }

    pub fn json<T: DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// A launch of the app that Shopify signed, as a server route receives it:
/// what [`RouteContext::shopify_launch`] gives. The admin opens a path of the
/// app in its frame with a signed query (`hmac`, `timestamp`, `shop`, `host`…):
/// the welcome link of a plan does, with `plan_handle` (or `charge_id`).
///
/// It is checked as the launch of the admin UI is: the `hmac` of the query
/// is the one the secret of a Shopify app of the application signs, its
/// `timestamp` is of the last 90 seconds, and its `shop` is a
/// `*.myshopify.com` domain. Whether the shop installed the app is not asked:
/// [`RouteContext::for_shop`] does, and takes a `&ShopifyLaunch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShopifyLaunch {
    /// The shop of the launch, normalized: `demo.myshopify.com`.
    pub shop: String,
    /// The Shopify app whose secret signed it, as the configuration names
    /// it: `default` for the app of the environment.
    pub shopify_app: String,
    /// The parameters of the query, the first value of each, `hmac`
    /// included: what the app's own link added, such as `plan_handle`, and
    /// what the admin added.
    pub params: IndexMap<String, String>,
    /// The query string as Shopify signed it, without `?`. A redirect to
    /// another page of the app in the same frame passes it on
    /// (`/?{query}`), so that the page verifies the launch too, within the
    /// 90 seconds of its `timestamp`.
    pub query: String,
}

impl ShopifyLaunch {
    /// A parameter of the query.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.get(name).map(String::as_str)
    }

    /// `plan_handle`: the plan the merchant just chose, on the welcome link
    /// of a plan of managed pricing.
    pub fn plan_handle(&self) -> Option<&str> {
        self.param("plan_handle")
    }

    /// `charge_id`: the charge the merchant just approved, on the welcome
    /// link of the Billing API and of the apps enrolled in Shopify App
    /// Pricing before April 2026.
    pub fn charge_id(&self) -> Option<&str> {
        self.param("charge_id")
    }

    /// Whether it is the welcome link of a plan: `plan_handle` or
    /// `charge_id` is in the query. The admin UI forgets the plan it kept
    /// for the shop on such a launch, unless that answer has the plan of
    /// `plan_handle` and is younger than ten seconds.
    pub fn is_plan_welcome(&self) -> bool {
        self.plan_handle().is_some() || self.charge_id().is_some()
    }
}

impl From<&ShopifyLaunch> for RouteShopInput {
    /// The shop of the launch, for the Shopify app that signed it.
    fn from(launch: &ShopifyLaunch) -> Self {
        Self::new(launch.shop.as_str()).shopify_app(launch.shopify_app.as_str())
    }
}

/// The launch of the app the query of `request` is, when Shopify signed it.
fn route_shopify_launch(app: &OpenShop, request: &RouteRequest) -> Option<ShopifyLaunch> {
    let query = request.uri.query()?;
    let (shopify_app, signed) = app.apps().by_signed_query(query).ok()?;
    let shop = signed
        .get("shop")
        .and_then(crate::server::shop_domain::normalize_shop_domain)?;
    let mut params = IndexMap::new();
    for (name, value) in signed.params() {
        params.entry(name.clone()).or_insert_with(|| value.clone());
    }
    Some(ShopifyLaunch {
        shop,
        shopify_app: shopify_app.handle.clone(),
        params,
        query: query.to_string(),
    })
}

/// What the authentication function of a route receives.
#[derive(Clone)]
pub struct RouteAuthContext {
    pub request: RouteRequest,
    pub params: IndexMap<String, String>,
    pub db: PgPool,
    /// Logs to the runtime logger with the `route`, as the handler's does.
    pub logger: ContextLogger,
    pub app: OpenShop,
}

impl RouteAuthContext {
    /// Resolves an installed shop, and gives what a context gives for it:
    /// its database, its Shopify client, its providers and a logger.
    pub async fn for_shop(&self, shop: impl Into<RouteShopInput>) -> Result<RouteShopContext> {
        route_shop_context(&self.app, &self.logger, shop.into()).await
    }

    /// As [`RouteContext::shopify_launch`]: an authentication function can
    /// accept a request that Shopify signed.
    pub fn shopify_launch(&self) -> Option<ShopifyLaunch> {
        route_shopify_launch(&self.app, &self.request)
    }

    /// As [`RouteContext::app_handle`].
    pub fn app_handle(&self, shop: impl Into<RouteShopInput>) -> Result<&str> {
        route_app_handle(&self.app, shop.into())
    }

    /// As [`RouteContext::admin_url`].
    pub fn admin_url(&self, shop: impl Into<RouteShopInput>, path: &str) -> Result<String> {
        route_admin_url(&self.app, shop.into(), path)
    }

    /// As [`RouteContext::pricing_url`].
    pub fn pricing_url(&self, shop: impl Into<RouteShopInput>) -> Result<String> {
        route_pricing_url(&self.app, shop.into())
    }
}

/// The shop a route resolves, whose logger carries the route too.
async fn route_shop_context(app: &OpenShop, logger: &ContextLogger, shop: RouteShopInput) -> Result<RouteShopContext> {
    let mut context = crate::server::connectors::resolve_shop_context(app, shop).await?;
    context.logger = logger.extended(json!({ "shop": context.shop, "shopifyApp": context.shopify_app }));
    Ok(context)
}

fn route_app_handle(app: &OpenShop, shop: RouteShopInput) -> Result<&str> {
    let (_, shopify_app) = crate::server::connectors::resolve_route_shop(app, shop)?;
    shopify_app.app_handle()
}

fn route_admin_url(app: &OpenShop, shop: RouteShopInput, path: &str) -> Result<String> {
    let (shop, _) = crate::server::connectors::resolve_route_shop(app, shop)?;
    Ok(app.shopify_endpoints().admin_url(&shop, path))
}

fn route_pricing_url(app: &OpenShop, shop: RouteShopInput) -> Result<String> {
    let (shop, shopify_app) = crate::server::connectors::resolve_route_shop(app, shop)?;
    Ok(app
        .shopify_endpoints()
        .pricing_plans_url(&shop, shopify_app.app_handle()?))
}

/// What the handler of a route receives. `A` is what the authentication
/// function of the route returns for an authenticated request: a `Value` by
/// default, `Null` on a public route.
#[derive(Clone)]
pub struct RouteContext<A = Value> {
    pub request: RouteRequest,
    pub params: IndexMap<String, String>,
    /// What the authentication function of the route returned.
    pub auth: A,
    pub db: PgPool,
    /// Logs to the runtime logger with the `route`, its method and declared
    /// path (`GET /welcome`): see [`ContextLogger`]. The context of a shop
    /// from [`for_shop`](Self::for_shop) has one that adds the shop.
    ///
    /// ```
    /// use openshop::prelude::*;
    ///
    /// #[route(POST, "/orders/:id", json)]
    /// async fn order(ctx: RouteContext) -> Result<Value> {
    ///     ctx.logger.info_with("Order received", json!({ "id": ctx.params["id"] }));
    ///     Ok(json!({ "ok": true }))
    /// }
    /// ```
    pub logger: ContextLogger,
    pub app: OpenShop,
}

impl<A> RouteContext<A> {
    /// Resolves an installed shop, and gives what a context gives for it:
    /// its database, its Shopify client, its providers, and a logger whose
    /// lines carry the shop next to the route.
    pub async fn for_shop(&self, shop: impl Into<RouteShopInput>) -> Result<RouteShopContext> {
        route_shop_context(&self.app, &self.logger, shop.into()).await
    }

    /// The launch of the app this request is, when Shopify signed its query:
    /// the admin opened a path of the app in its frame, such as the welcome
    /// link of a plan. `None` for a query without `hmac`, with one that does
    /// not verify, or older than 90 seconds: anyone can call a route, and
    /// only a signed query says which shop the admin opened it for.
    ///
    /// ```
    /// use openshop::prelude::*;
    ///
    /// #[route(GET, "/launched", json)]
    /// async fn launched(ctx: RouteContext) -> Result<Value> {
    ///     Ok(match ctx.shopify_launch() {
    ///         Some(launch) => json!({ "shop": launch.shop, "plan": launch.plan_handle() }),
    ///         None => json!({ "shop": null }),
    ///     })
    /// }
    /// ```
    pub fn shopify_launch(&self) -> Option<ShopifyLaunch> {
        route_shopify_launch(&self.app, &self.request)
    }

    /// The handle on Shopify of the app that serves `shop`, which the URLs
    /// of the Shopify admin name it by: what [`ShopScope::app_handle`] gives
    /// a context of the shop.
    ///
    /// `shop` is what [`for_shop`](Self::for_shop) takes, a domain or a
    /// [`RouteShopInput`] that names the app, and is checked the same way,
    /// except that the shop does not have to have the app installed: this
    /// reads the configuration only. Fails when the shop is not a
    /// `*.myshopify.com` domain, when the app is unknown, or not named while
    /// several are configured, and when its `shopify.app*.toml` has no
    /// `handle`.
    pub fn app_handle(&self, shop: impl Into<RouteShopInput>) -> Result<&str> {
        route_app_handle(&self.app, shop.into())
    }

    /// A page of the Shopify admin of `shop`, `path` being what follows the
    /// admin of the store (`settings/payments`, `apps/{app_handle}`): what
    /// [`ShopScope::admin_url`] gives a context of the shop, at the
    /// `admin_origin` of the [Shopify endpoints](crate::ShopifyEndpoints::admin_url)
    /// when there is one. `shop` is taken and checked as by
    /// [`app_handle`](Self::app_handle), with no installation needed.
    ///
    /// ```
    /// use openshop::prelude::*;
    /// use openshop::response::{self, IntoResponse, Response, StatusCode, header};
    ///
    /// /// A link to the app in the admin of `?shop=`, for an email.
    /// #[route(GET, "/open")]
    /// async fn open(ctx: RouteContext) -> Result<Response> {
    ///     // A missing or bad shop is the caller's error, not one of the server.
    ///     let Some(shop) = ctx.request.query_shop() else {
    ///         let error = json!({ "error": "Missing or invalid shop" });
    ///         return Ok(response::json_with_status(StatusCode::BAD_REQUEST, error));
    ///     };
    ///     let app = format!("apps/{}", ctx.app_handle(&shop)?);
    ///     let location = ctx.admin_url(&shop, &app)?;
    ///     Ok((StatusCode::FOUND, [(header::LOCATION, location)]).into_response())
    /// }
    /// ```
    ///
    /// Not for a launch of the admin, such as the welcome link of a plan:
    /// the route runs in the app's frame, and Shopify's admin cannot be
    /// framed. See [`shopify_launch`](Self::shopify_launch).
    pub fn admin_url(&self, shop: impl Into<RouteShopInput>, path: &str) -> Result<String> {
        route_admin_url(&self.app, shop.into(), path)
    }

    /// The plan selection page Shopify hosts for the app that serves `shop`,
    /// with managed pricing: what [`billing::pricing_url`](crate::billing::pricing_url)
    /// gives a context of the shop. `shop` is taken and checked as by
    /// [`app_handle`](Self::app_handle), with no installation needed.
    pub fn pricing_url(&self, shop: impl Into<RouteShopInput>) -> Result<String> {
        route_pricing_url(&self.app, shop.into())
    }
}

/// Outcome of a route authentication function. `A` is what an authenticated
/// request is known by, which the handler finds in `ctx.auth`: any type, a
/// `Value` unless stated.
///
/// ```
/// use openshop::prelude::*;
///
/// pub struct Partner {
///     pub key: String,
/// }
///
/// async fn partner(ctx: RouteAuthContext) -> Result<RouteAuthOutcome<Partner>> {
///     Ok(match ctx.request.header("x-partner-key") {
///         Some(key) => RouteAuthOutcome::Authenticated(Partner { key: key.to_string() }),
///         None => RouteAuthOutcome::Unauthorized,
///     })
/// }
///
/// #[route(GET, "/whoami", json, auth = partner)]
/// async fn whoami(ctx: RouteContext<Partner>) -> Result<Value> {
///     Ok(json!({ "key": ctx.auth.key }))
/// }
/// ```
pub enum RouteAuthOutcome<A = Value> {
    /// Request is authenticated; the value is exposed as `ctx.auth`.
    Authenticated(A),
    /// Rejects with `401 Unauthorized`.
    Unauthorized,
    /// Short-circuits with a custom response.
    Response(axum::response::Response),
}

/// The value of an authenticated request as the server carries it from the
/// authentication function of a route to its handler, whatever its type.
pub type RouteAuthValue = Box<dyn std::any::Any + Send>;

pub type RouteAuthFn =
    Arc<dyn Fn(RouteAuthContext) -> BoxFuture<'static, Result<RouteAuthOutcome<RouteAuthValue>>> + Send + Sync>;
pub type RouteHandler =
    Arc<dyn Fn(RouteContext<RouteAuthValue>) -> BoxFuture<'static, Result<axum::response::Response>> + Send + Sync>;

#[derive(Clone)]
pub enum RouteAuth {
    /// Public route: no authentication.
    None,
    Custom(RouteAuthFn),
}

pub const ROUTE_METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// The handler of one HTTP method, with the authentication it was declared under.
#[derive(Clone)]
pub struct RouteMethod {
    pub auth: RouteAuth,
    pub handler: RouteHandler,
}

/// A public HTTP route mounted under `/routes` with an explicit authentication
/// contract. `A` is what its authentication function returns for an
/// authenticated request, and what its handlers find in `ctx.auth`.
pub struct Route<A = Value> {
    /// Authentication of the handlers added to this definition.
    pub auth: RouteAuth,
    pub handlers: IndexMap<&'static str, RouteMethod>,
    value: PhantomData<fn() -> A>,
}

impl<A> Clone for Route<A> {
    fn clone(&self) -> Self {
        Self {
            auth: self.auth.clone(),
            handlers: self.handlers.clone(),
            value: PhantomData,
        }
    }
}

macro_rules! route_methods {
    ($($name:ident => $method:literal),*) => {
        $(
            pub fn $name<F, Fut>(self, handler: F) -> Self
            where
                F: Fn(RouteContext<A>) -> Fut + Send + Sync + 'static,
                Fut: Future<Output = Result<axum::response::Response>> + Send + 'static,
            {
                self.handler($method, handler)
            }
        )*
    };
}

impl Route {
    /// A route without authentication (`auth: 'none'`). Its handlers find
    /// `Null` in `ctx.auth`.
    pub fn public() -> Self {
        Self {
            auth: RouteAuth::None,
            handlers: IndexMap::new(),
            value: PhantomData,
        }
    }
}

impl<A: Send + 'static> Route<A> {
    /// A route whose requests `auth` decides on before a handler runs. What
    /// it returns for an authenticated request is the `ctx.auth` of the
    /// handlers, with its type.
    pub fn authenticated<F, Fut>(auth: F) -> Self
    where
        F: Fn(RouteAuthContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<RouteAuthOutcome<A>>> + Send + 'static,
    {
        Self {
            auth: RouteAuth::Custom(Arc::new(move |ctx| {
                let outcome = auth(ctx);
                Box::pin(async move {
                    Ok(match outcome.await? {
                        RouteAuthOutcome::Authenticated(value) => {
                            RouteAuthOutcome::Authenticated(Box::new(value) as RouteAuthValue)
                        }
                        RouteAuthOutcome::Unauthorized => RouteAuthOutcome::Unauthorized,
                        RouteAuthOutcome::Response(response) => RouteAuthOutcome::Response(response),
                    })
                })
            })),
            handlers: IndexMap::new(),
            value: PhantomData,
        }
    }

    fn handler<F, Fut>(mut self, method: &'static str, handler: F) -> Self
    where
        F: Fn(RouteContext<A>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<axum::response::Response>> + Send + 'static,
    {
        self.handlers.insert(
            method,
            RouteMethod {
                auth: self.auth.clone(),
                // The value comes from the authentication of this definition: it is an `A`.
                handler: Arc::new(move |ctx| -> BoxFuture<'static, Result<axum::response::Response>> {
                    let RouteContext {
                        request,
                        params,
                        auth,
                        db,
                        logger,
                        app,
                    } = ctx;
                    match auth.downcast::<A>() {
                        Ok(auth) => Box::pin(handler(RouteContext {
                            request,
                            params,
                            auth: *auth,
                            db,
                            logger,
                            app,
                        })),
                        Err(_) => Box::pin(async {
                            Err(anyhow!(
                                "[openshop] A route handler received the authentication value of another route"
                            ))
                        }),
                    }
                }),
            },
        );
        self
    }

    route_methods!(get => "GET", head => "HEAD", post => "POST", put => "PUT", patch => "PATCH", delete => "DELETE", options => "OPTIONS");

    /// The definition without the type of its authentication value, as an
    /// application stores it: its handlers already know that type.
    pub(crate) fn erased(self) -> Route {
        Route {
            auth: self.auth,
            handlers: self.handlers,
            value: PhantomData,
        }
    }
}

impl<A> Route<A> {
    /// Adds the handlers of another definition of the same path, each keeping
    /// its own authentication. Fails when both handle a method.
    pub(crate) fn merge(&mut self, other: Route) -> Result<(), String> {
        for (method, handler) in other.handlers {
            if self.handlers.contains_key(method) {
                return Err(format!("handles {method} twice"));
            }
            self.handlers.insert(method, handler);
        }
        Ok(())
    }

    /// Declared methods in canonical order.
    pub(crate) fn allowed_methods(&self) -> Vec<&'static str> {
        ROUTE_METHODS
            .into_iter()
            .filter(|method| self.handlers.contains_key(method))
            .collect()
    }
}

// ─── MCP ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpRiskLevel {
    Low,
    Medium,
    High,
}

/// A permission an MCP token can be granted, and that tools and resources
/// require.
///
/// Declare it once, as a constant, next to what requires it. A tool that
/// lists it registers it with the application:
///
/// ```
/// use openshop::{McpPermission, McpRiskLevel};
///
/// pub const READ_REVIEWS: McpPermission = McpPermission::new("reviews:read", "Read reviews")
///     .group("Reviews")
///     .risk(McpRiskLevel::Low);
/// assert_eq!(READ_REVIEWS.key, "reviews:read");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPermission {
    /// What tokens are granted and capabilities require: `namespace:action`.
    #[serde(skip)]
    pub key: &'static str,
    pub label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk_level: Option<McpRiskLevel>,
}

impl McpPermission {
    pub const fn new(key: &'static str, label: &'static str) -> Self {
        Self {
            key,
            label,
            description: None,
            group: None,
            risk_level: None,
        }
    }

    pub const fn description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }

    /// The heading the admin lists the permission under. Defaults to the
    /// namespace of the key.
    pub const fn group(mut self, group: &'static str) -> Self {
        self.group = Some(group);
        self
    }

    pub const fn risk(mut self, level: McpRiskLevel) -> Self {
        self.risk_level = Some(level);
        self
    }
}

/// A permission a tool or a resource requires: its key, or the
/// [`McpPermission`] itself, which is then registered with the capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequiredPermission {
    Key(String),
    Declared(McpPermission),
}

impl RequiredPermission {
    pub fn key(&self) -> &str {
        match self {
            Self::Key(key) => key,
            Self::Declared(permission) => permission.key,
        }
    }
}

impl From<&str> for RequiredPermission {
    fn from(key: &str) -> Self {
        Self::Key(key.to_string())
    }
}

impl From<String> for RequiredPermission {
    fn from(key: String) -> Self {
        Self::Key(key)
    }
}

impl From<McpPermission> for RequiredPermission {
    fn from(permission: McpPermission) -> Self {
        Self::Declared(permission)
    }
}

impl From<&McpPermission> for RequiredPermission {
    fn from(permission: &McpPermission) -> Self {
        Self::Declared(*permission)
    }
}

/// The keys of the permissions, and those that come with their definition.
fn required_permissions<I, P>(permissions: I) -> (Vec<String>, Vec<McpPermission>)
where
    I: IntoIterator<Item = P>,
    P: Into<RequiredPermission>,
{
    let mut keys = Vec::new();
    let mut declared = Vec::new();
    for permission in permissions {
        let permission = permission.into();
        keys.push(permission.key().to_string());
        if let RequiredPermission::Declared(permission) = permission {
            declared.push(permission);
        }
    }
    (keys, declared)
}

/// Everything an MCP tool or resource can use.
#[derive(Clone)]
pub struct McpContext {
    pub shop: String,
    /// The handle of the Shopify app the token belongs to.
    pub shopify_app: String,
    pub token_id: String,
    pub permissions: Vec<String>,
    /// Cancelled when the request is aborted or exceeds the execution limit.
    pub signal: CancellationToken,
    pub db: PgPool,
    /// The Admin API of the shop. Nothing is read before the first request.
    pub shopify: ShopifyClient,
    /// The providers of the shop. Nothing is read before the first call.
    pub connectors: Connectors,
    pub app: OpenShop,
}

/// A tool result may be a string, an object with `content` / `structuredContent`,
/// or any other JSON value (rendered as text and structured content).
pub type McpToolFn = Arc<dyn Fn(McpContext, JsonMap) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

#[derive(Clone)]
pub struct McpTool {
    pub description: String,
    pub input_schema: Option<Value>,
    pub required_permissions: Vec<String>,
    /// The required permissions that came with their definition.
    pub declared_permissions: Vec<McpPermission>,
    pub risk_level: Option<McpRiskLevel>,
    pub confirmation_hint: Option<String>,
    pub run: McpToolFn,
}

impl McpTool {
    pub fn new<F, Fut>(description: impl Into<String>, run: F) -> Self
    where
        F: Fn(McpContext, JsonMap) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value>> + Send + 'static,
    {
        Self {
            description: description.into(),
            input_schema: None,
            required_permissions: Vec::new(),
            declared_permissions: Vec::new(),
            risk_level: None,
            confirmation_hint: None,
            run: Arc::new(move |ctx, input| Box::pin(run(ctx, input))),
        }
    }

    pub fn input_schema(mut self, schema: Value) -> Self {
        self.input_schema = Some(schema);
        self
    }

    /// The permissions a token needs: keys, or [`McpPermission`]s, which
    /// are registered with the application.
    pub fn permissions<I, P>(mut self, permissions: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<RequiredPermission>,
    {
        (self.required_permissions, self.declared_permissions) = required_permissions(permissions);
        self
    }

    pub fn risk(mut self, level: McpRiskLevel) -> Self {
        self.risk_level = Some(level);
        self
    }

    pub fn confirmation_hint(mut self, hint: impl Into<String>) -> Self {
        self.confirmation_hint = Some(hint.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpResourceContent {
    pub text: String,
    pub mime_type: Option<String>,
}

impl From<String> for McpResourceContent {
    fn from(text: String) -> Self {
        Self { text, mime_type: None }
    }
}

impl From<&str> for McpResourceContent {
    fn from(text: &str) -> Self {
        Self::from(text.to_string())
    }
}

pub type McpResourceFn = Arc<dyn Fn(McpContext) -> BoxFuture<'static, Result<McpResourceContent>> + Send + Sync>;

#[derive(Clone)]
pub struct McpResource {
    pub name: String,
    pub description: Option<String>,
    pub mime_type: Option<String>,
    pub required_permissions: Vec<String>,
    /// The required permissions that came with their definition.
    pub declared_permissions: Vec<McpPermission>,
    pub risk_level: Option<McpRiskLevel>,
    pub read: McpResourceFn,
}

impl McpResource {
    pub fn new<F, Fut>(name: impl Into<String>, read: F) -> Self
    where
        F: Fn(McpContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<McpResourceContent>> + Send + 'static,
    {
        Self {
            name: name.into(),
            description: None,
            mime_type: None,
            required_permissions: Vec::new(),
            declared_permissions: Vec::new(),
            risk_level: None,
            read: Arc::new(move |ctx| Box::pin(read(ctx))),
        }
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn mime_type(mut self, mime_type: impl Into<String>) -> Self {
        self.mime_type = Some(mime_type.into());
        self
    }

    /// The permissions a token needs: keys, or [`McpPermission`]s, which
    /// are registered with the application.
    pub fn permissions<I, P>(mut self, permissions: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<RequiredPermission>,
    {
        (self.required_permissions, self.declared_permissions) = required_permissions(permissions);
        self
    }

    pub fn risk(mut self, level: McpRiskLevel) -> Self {
        self.risk_level = Some(level);
        self
    }
}

#[derive(Clone, Default)]
pub struct McpConfig {
    /// MCP is enabled unless this is `Some(false)`.
    pub enabled: Option<bool>,
    pub custom_permissions: IndexMap<String, McpPermission>,
    pub tools: IndexMap<String, McpTool>,
    pub resources: IndexMap<String, McpResource>,
}

impl McpConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// The permissions of the application: the ones registered here, and the
    /// ones its tools and resources came with. The first definition of a key
    /// is kept; building the application refuses two different ones.
    pub fn permissions(&self) -> IndexMap<String, McpPermission> {
        let mut permissions = self.custom_permissions.clone();
        let declared = self.tools.values().flat_map(|tool| &tool.declared_permissions).chain(
            self.resources
                .values()
                .flat_map(|resource| &resource.declared_permissions),
        );
        for permission in declared {
            permissions.entry(permission.key.to_string()).or_insert(*permission);
        }
        permissions
    }

    /// MCP turned off: `POST /mcp` is refused, and the admin has no MCP page.
    pub fn disabled() -> Self {
        Self::new().enabled(false)
    }

    /// Registers a permission no tool or resource of the application lists.
    /// The ones they list are registered with them.
    pub fn permission(mut self, permission: McpPermission) -> Self {
        self.custom_permissions.insert(permission.key.to_string(), permission);
        self
    }

    pub fn tool(mut self, name: impl Into<String>, tool: McpTool) -> Self {
        self.tools.insert(name.into(), tool);
        self
    }

    pub fn resource(mut self, uri: impl Into<String>, resource: McpResource) -> Self {
        self.resources.insert(uri.into(), resource);
        self
    }
}

// ─── Retry & Worker ─────────────────────────────────────────────────

fn lenient_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let number = f64::deserialize(deserializer)?;
    Ok(if number.is_finite() && number > 0.0 {
        number.round() as u64
    } else {
        0
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedRetryPolicy {
    #[serde(deserialize_with = "lenient_u64")]
    pub max_attempts: u64,
    #[serde(deserialize_with = "lenient_u64")]
    pub initial_interval_ms: u64,
    pub backoff_coefficient: f64,
    #[serde(deserialize_with = "lenient_u64")]
    pub max_interval_ms: u64,
}

/// The retry policy of a flow, of an application or of one dispatch. A value
/// left unset falls back to the next level, then to the defaults: 3 attempts,
/// 1 second doubling up to 30 seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RetryPolicy {
    pub max_attempts: Option<u64>,
    pub initial_interval: Option<Duration>,
    pub backoff_coefficient: Option<f64>,
    pub max_interval: Option<Duration>,
}

impl RetryPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many times a run is attempted.
    pub fn max_attempts(mut self, value: u64) -> Self {
        self.max_attempts = Some(value);
        self
    }

    /// The delay before the second attempt.
    pub fn initial_interval(mut self, value: Duration) -> Self {
        self.initial_interval = Some(value);
        self
    }

    /// What the delay is multiplied by after each attempt.
    pub fn backoff_coefficient(mut self, value: f64) -> Self {
        self.backoff_coefficient = Some(value);
        self
    }

    /// The longest delay between two attempts.
    pub fn max_interval(mut self, value: Duration) -> Self {
        self.max_interval = Some(value);
        self
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The settings of a worker, with the defaults applied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedWorkerConfig {
    pub concurrency: usize,
    pub poll_interval_ms: u64,
    pub poll_max_interval_ms: u64,
    pub poll_backoff_coefficient: f64,
    pub lease_duration_ms: u64,
}

/// The settings of the workers of an application. A value left unset keeps
/// its default.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WorkerConfig {
    pub concurrency: Option<usize>,
    pub poll_interval: Option<Duration>,
    pub poll_max_interval: Option<Duration>,
    pub poll_backoff_coefficient: Option<f64>,
    pub lease_duration: Option<Duration>,
}

impl WorkerConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many runs a worker executes at once.
    pub fn concurrency(mut self, value: usize) -> Self {
        self.concurrency = Some(value);
        self
    }

    /// How long an idle worker waits before looking for work again.
    pub fn poll_interval(mut self, value: Duration) -> Self {
        self.poll_interval = Some(value);
        self
    }

    /// The longest an idle worker waits between two looks.
    pub fn poll_max_interval(mut self, value: Duration) -> Self {
        self.poll_max_interval = Some(value);
        self
    }

    /// What the wait is multiplied by each time a worker finds nothing.
    pub fn poll_backoff_coefficient(mut self, value: f64) -> Self {
        self.poll_backoff_coefficient = Some(value);
        self
    }

    /// How long a worker owns a run without extending its lease.
    pub fn lease_duration(mut self, value: Duration) -> Self {
        self.lease_duration = Some(value);
        self
    }
}

// ─── Row status types ────────────────────────────────────────────────

pub const ACTIVE_RUN_STATUSES: [&str; 3] = ["pending", "running", "sleeping"];
pub const ALL_RUN_STATUSES: [&str; 6] = ["pending", "running", "sleeping", "completed", "failed", "canceled"];

#[cfg(test)]
mod tests;

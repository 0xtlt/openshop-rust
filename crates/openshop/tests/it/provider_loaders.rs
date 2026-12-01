//! Providers whose configuration a loader gives: `Provider::loader`, and
//! `#[loader]` in a `#[provider]` block.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use crate::common::{LogCapture, check_provider, save_provider_config, shop_connectors as connectors};
use futures::FutureExt;
use openshop::builder::{Field, Flow, Provider, ProviderCall};
use openshop::prelude::*;
use openshop::providers::{Check, ProviderStatus, Saved};
use openshop::server::ServerOptions;
use openshop::testing::{TestContext, TestOptions};
use openshop::{Connectors, OpenShop};
use openshop::{JsonMap, OpenShopConfig, UiSource};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

/// What the vault gives, which must never be saved nor shown.
const SECRET: &str = "vault-secret-4242";

/// How many times the loader of a provider ran for a shop: the tests share
/// the process, and each has its own shop.
static LOADS: LazyLock<Mutex<HashMap<(String, String), usize>>> = LazyLock::new(Mutex::default);

fn loaded(ctx: &ProviderLoaderContext) {
    let key = (ctx.provider.clone(), ctx.shop.clone());
    *LOADS.lock().unwrap().entry(key).or_default() += 1;
}

fn loads(provider: &str, shop: &str) -> usize {
    let key = (provider.to_string(), shop.to_string());
    LOADS.lock().unwrap().get(&key).copied().unwrap_or(0)
}

fn object(value: Value) -> JsonMap {
    value.as_object().cloned().expect("an object")
}

/// Everything comes from the vault, as a type no form has.
#[derive(Debug, Serialize, Deserialize)]
struct Token {
    value: String,
    scopes: Vec<String>,
}

#[derive(ProviderConfig)]
struct Vault {
    #[field(dynamic)]
    token: Token,
    #[field(dynamic, name = "endpoint")]
    api_url: Option<String>,
}

#[provider]
impl Vault {
    #[loader]
    async fn load(ctx: ProviderLoaderContext) -> Result<Self> {
        loaded(&ctx);
        // Let another first call in.
        tokio::task::yield_now().await;
        Ok(Self {
            token: Token {
                value: SECRET.to_string(),
                scopes: vec![ctx.shop().to_string(), ctx.shopify_app().to_string()],
            },
            api_url: None,
        })
    }

    #[checker]
    async fn check(&self) -> Result<bool> {
        Ok(self.token.value == SECRET && self.api_url.is_none())
    }

    pub async fn describe(&self) -> Result<(usize, Vec<String>)> {
        Ok((self.token.value.len(), self.token.scopes.clone()))
    }
}

/// The merchant saves the account, the loader asks for its token.
#[derive(ProviderConfig)]
struct Erp {
    #[field(label = "Account", non_empty)]
    account_id: String,
    region: Option<String>,
    #[field(dynamic)]
    token: String,
}

#[provider]
impl Erp {
    #[loader]
    async fn load(ctx: ProviderLoaderContext) -> anyhow::Result<Self> {
        loaded(&ctx);
        let account_id: String = ctx.stored_field("accountId")?;
        // The database of the application is at hand.
        let (token,): (String,) = sqlx::query_as("SELECT $1 || ':' || $2")
            .bind(SECRET)
            .bind(&account_id)
            .fetch_one(&ctx.db)
            .await?;
        Ok(Self {
            region: ctx.stored_field("region")?,
            account_id,
            token,
        })
    }

    #[checker]
    async fn check(&self) -> Result<bool> {
        Ok(self.token == format!("{SECRET}:{}", self.account_id))
    }

    pub async fn whoami(&self) -> Result<String> {
        let authorized = self.token == format!("{SECRET}:{}", self.account_id);
        Ok(format!("{} in {:?}: {authorized}", self.account_id, self.region))
    }
}

/// A vault that fails, as the `mode` saved says.
#[derive(ProviderConfig)]
struct Broken {
    mode: Option<String>,
    #[field(dynamic)]
    token: String,
}

#[provider]
impl Broken {
    #[loader]
    async fn load(ctx: ProviderLoaderContext) -> Result<Self> {
        loaded(&ctx);
        match ctx.stored_field::<Option<String>>("mode")?.as_deref() {
            Some("public") => Err(anyhow::Error::from(PublicError::new("The vault is sealed"))
                .context(format!("GET https://vault.test?token={SECRET}"))),
            Some("panic") => panic!("token={SECRET}"),
            Some("ok") => Ok(Self {
                mode: None,
                token: SECRET.to_string(),
            }),
            _ => bail!("GET https://vault.test?token={SECRET}: 403"),
        }
    }

    #[checker]
    async fn check(&self) -> Result<bool> {
        Ok(!self.token.is_empty())
    }

    pub async fn ping(&self) -> Result<bool> {
        Ok(self.token == SECRET)
    }
}

#[derive(Deserialize)]
struct BadConfig {
    #[allow(dead_code)]
    token: u32,
}

const BAD_PING: ProviderCall<(), ()> = ProviderCall::new("bad", "ping");

/// Its loader returns what its method cannot read.
fn bad() -> Provider {
    Provider::new("bad")
        .loader(|_| async { Ok(object(json!({ "token": SECRET }))) })
        .handle(BAD_PING, |_: BadConfig, ()| async { Ok(()) })
}

/// Written with the builder, with a key of its own.
fn built() -> Provider {
    Provider::new("built")
        .field("account", Field::text("Account").optional())
        .loader(|ctx| async move {
            loaded(&ctx);
            let mut config = ctx.stored;
            config.insert("token".to_string(), json!(SECRET));
            Ok(config)
        })
        .checker(|config| async move { Ok(config.get("token") == Some(&json!(SECRET))) })
        .method("read", |config, args| async move {
            Ok(json!({
                "authorized": config.get("token") == Some(&json!(SECRET)),
                "account": config.get("account"),
                "args": args,
            }))
        })
}

/// What its loader returns is not merged with what is saved.
fn replaced() -> Provider {
    Provider::new("replaced")
        .field("account", Field::text("Account").optional())
        .loader(|_| async { Ok(object(json!({ "token": "t" }))) })
        .method("config", |config, _| async move { Ok(Value::Object(config)) })
}

/// Without a loader.
#[derive(ProviderConfig)]
struct Plain {
    #[field(password)]
    api_key: String,
}

#[provider]
impl Plain {
    pub async fn key(&self) -> Result<String> {
        Ok(self.api_key.clone())
    }
}

async fn context() -> TestContext {
    let config = OpenShopConfig::builder()
        .provider(Vault::provider())
        .provider(Erp::provider())
        .provider(Broken::provider())
        .provider(bad())
        .provider_as("custom", built())
        .provider(replaced())
        .provider(Plain::provider())
        .flow(Flow::new("describe", |ctx| async move {
            Vault::on(&ctx.connectors).describe().await?;
            Ok(())
        }))
        .build()
        .expect("valid config");
    let options = TestOptions {
        shop: format!("loader-{}.myshopify.com", Uuid::new_v4().simple()),
        encryption_key: Some("0123456789abcdef".repeat(4)),
        access_token: Some("offline-token".to_string()),
        server: ServerOptions {
            ui: UiSource::Server,
            dev: false,
        },
        ..Default::default()
    };
    TestContext::with_options(config, options).await.expect("test context")
}

async fn get(ctx: &TestContext, path: &str) -> String {
    let response = ctx.get(path).send().await.unwrap();
    assert_eq!(response.status(), 200, "{path}");
    response.text().await.unwrap()
}

/// What `GET /api/providers` answers for a provider.
async fn listed(ctx: &TestContext, name: &str) -> Value {
    let list: Vec<Value> = serde_json::from_str(&get(ctx, "/api/providers").await).unwrap();
    list.into_iter().find(|item| item["name"] == name).expect("listed")
}

/// What the rows of the providers hold, decrypted.
async fn saved_rows(ctx: &TestContext) -> Vec<(String, Option<JsonMap>)> {
    let rows: Vec<(String, Option<Value>)> =
        sqlx::query_as("SELECT provider_name, config FROM provider_configs ORDER BY provider_name")
            .fetch_all(&ctx.db)
            .await
            .unwrap();
    rows.into_iter()
        .map(|(name, config)| {
            let config = config.map(|config| ctx.app.crypto().decrypt_config(Some(&config)).unwrap());
            (name, config)
        })
        .collect()
}

#[openshop::test(context())]
async fn a_loader_of_the_builder_gives_the_configuration_of_the_methods(ctx: &TestContext) {
    let call = async || connectors(ctx).await.call("custom", "read", json!([1])).await.unwrap();
    assert_eq!(
        call().await,
        json!({ "authorized": true, "account": null, "args": [1] })
    );
    // Under the key the provider is registered with.
    assert_eq!((loads("custom", &ctx.shop), loads("built", &ctx.shop)), (1, 0));

    // What the shop saved is the loader's to use, decrypted.
    save_provider_config(ctx, "custom", json!({ "account": "42" })).await;
    assert_eq!(
        call().await,
        json!({ "authorized": true, "account": "42", "args": [1] })
    );
}

#[openshop::test(context())]
async fn what_a_loader_returns_replaces_what_is_saved(ctx: &TestContext) {
    save_provider_config(ctx, "replaced", json!({ "account": "42" })).await;
    let config = connectors(ctx).await.call("replaced", "config", ()).await.unwrap();
    assert_eq!(config, json!({ "token": "t" }));
}

#[openshop::test(context())]
async fn a_loader_of_a_struct_gives_it_to_typed_calls(ctx: &TestContext) {
    let expected = (SECRET.len(), vec![ctx.shop.clone(), "default".to_string()]);
    let connectors = connectors(ctx).await;
    assert_eq!(Vault::on(&connectors).describe().await.unwrap(), expected);
    // By name too.
    assert_eq!(connectors.call("vault", "describe", ()).await.unwrap(), json!(expected));
    assert!(Vault::provider().fields.is_empty());
    assert!(Vault::provider().loader.is_some());
    // The loader is not a method.
    assert_eq!(Vault::provider().methods.keys().collect::<Vec<_>>(), ["describe"]);
}

#[openshop::test(context())]
async fn a_provider_loads_at_its_first_call_once_and_alone(ctx: &TestContext) {
    let connectors = connectors(ctx).await;
    save_provider_config(ctx, "plain", json!({ "apiKey": "k" })).await;
    assert_eq!(Plain::on(&connectors).key().await.unwrap(), "k");
    assert!(connectors.call("missing", "ping", ()).await.is_err());
    assert_eq!(connectors.names().count(), 7);
    for provider in ["vault", "erp", "broken", "custom"] {
        assert_eq!(loads(provider, &ctx.shop), 0, "{provider}");
    }

    // Concurrent first calls load it once, a clone shares what it loaded.
    let clone = connectors.clone();
    let (vault, cloned) = (Vault::on(&connectors), Vault::on(&clone));
    let (first, second) = tokio::join!(vault.describe(), cloned.describe());
    assert_eq!(first.unwrap(), second.unwrap());
    Vault::on(&connectors).describe().await.unwrap();
    assert_eq!(loads("vault", &ctx.shop), 1);
    for provider in ["erp", "broken", "custom"] {
        assert_eq!(loads(provider, &ctx.shop), 0, "{provider}");
    }

    // Another context loads it again.
    Vault::on(&crate::common::shop_connectors(ctx).await)
        .describe()
        .await
        .unwrap();
    assert_eq!(loads("vault", &ctx.shop), 2);
}

#[openshop::test(context())]
async fn a_fake_stands_in_for_the_loader_too(ctx: &TestContext) {
    ctx.fakes.for_call(Vault::DESCRIBE).returns((3, Vec::new()));
    ctx.run_flow("describe", json!({})).await.unwrap();
    assert_eq!(loads("vault", &ctx.shop), 0);
}

#[openshop::test(context())]
async fn a_loader_reads_the_fields_the_merchant_saved(ctx: &TestContext) {
    // Nothing is saved: the loader says which field it needs.
    let error = Erp::on(&connectors(ctx).await).whoami().await.unwrap_err();
    assert!(
        format!("{error:#}").ends_with("Invalid configuration for provider \"erp\": missing field `accountId`"),
        "{error:#}"
    );
    let store = Erp::config_of(ctx);
    let status = store.status().await.unwrap();
    assert!(status.dynamic && !status.configured && !status.saved);
    assert_eq!(listed(ctx, "erp").await["configured"], false);

    // Only the fields of the form are in the form, and saved.
    let fields = Erp::provider().fields;
    assert_eq!(fields.keys().collect::<Vec<_>>(), ["accountId", "region"]);
    let error = store
        .save_form(&json!({ "accountId": "a", "token": "x" }))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no field `token`"), "{error}");
    let whole = Erp {
        account_id: "acme".to_string(),
        region: Some("eu".to_string()),
        token: SECRET.to_string(),
    };
    assert_eq!(store.save(whole).await.unwrap(), Saved::Saved);
    assert_eq!(
        saved_rows(ctx).await,
        [(
            "erp".to_string(),
            Some(object(json!({ "accountId": "acme", "region": "eu" })))
        )]
    );
    assert_eq!(
        Erp::on(&connectors(ctx).await).whoami().await.unwrap(),
        "acme in Some(\"eu\"): true"
    );

    // The connection is checked with the loaded configuration.
    assert_eq!(store.check().await.unwrap(), Check::Ok);
    let status = store.status().await.unwrap();
    assert!(status.dynamic && status.configured && status.saved);
    assert_eq!(status.last_check_ok, Some(true));
    assert_eq!(status.values, object(json!({ "account_id": "acme", "region": "eu" })));
    assert!(status.saved_secrets.is_empty());
}

#[openshop::test(context())]
async fn a_dynamic_provider_needs_nothing_from_the_merchant(ctx: &TestContext) {
    let store = Vault::config_of(ctx);
    let dynamic = ProviderStatus {
        configured: true,
        dynamic: true,
        ..Default::default()
    };
    assert_eq!(store.status().await.unwrap(), dynamic);
    // A provider without a loader is not said to be dynamic.
    assert_eq!(Plain::config_of(ctx).status().await.unwrap(), Default::default());
    assert!(listed(ctx, "plain").await.get("dynamic").is_none());
    assert_eq!(
        listed(ctx, "vault").await,
        json!({
            "name": "vault",
            "fields": {},
            "config": {},
            "configured": true,
            "dynamic": true,
            "lastCheckedAt": null,
            "lastCheckOk": null,
        })
    );
    let page = get(ctx, "/providers?provider=vault").await;
    assert!(page.contains(r#"<s-badge tone="info">Configured</s-badge>"#), "{page}");
    assert!(page.contains("are loaded by the app"), "{page}");
    assert!(!page.contains(">Save</s-button>"), "{page}");
    // Nothing was loaded to show it.
    assert_eq!(loads("vault", &ctx.shop), 0);

    // The check loads the configuration and keeps its answer, nothing else.
    assert_eq!(check_provider(ctx, "vault").await, json!({ "ok": true }));
    assert_eq!(store.check().await.unwrap(), Check::Ok);
    assert_eq!(loads("vault", &ctx.shop), 2);
    assert_eq!(saved_rows(ctx).await, [("vault".to_string(), None)]);
    let status = store.status().await.unwrap();
    assert!(status.configured && !status.saved && status.values.is_empty());
    assert_eq!(status.last_check_ok, Some(true));
    let page = get(ctx, "/providers?provider=vault").await;
    assert!(
        page.contains(r#"<s-badge tone="success">Connected</s-badge>"#),
        "{page}"
    );
    for path in ["/providers?provider=vault", "/api/providers", "/"] {
        assert!(!get(ctx, path).await.contains(SECRET), "{path}");
    }

    // There was no configuration to remove; the check is forgotten.
    assert!(!store.remove().await.unwrap());
    assert_eq!(store.status().await.unwrap(), dynamic);
}

#[openshop::test(context())]
async fn the_form_of_a_dynamic_provider_has_its_manual_fields(ctx: &TestContext) {
    let page = get(ctx, "/providers?provider=erp").await;
    assert!(page.contains(r#"name="config.accountId" label="Account""#), "{page}");
    assert!(page.contains("Not configured"), "{page}");
    assert!(!page.contains("config.token"), "{page}");
    assert!(page.contains("are loaded by the app"), "{page}");
}

#[openshop::test(context())]
async fn an_error_of_a_loader_reaches_the_caller_without_its_secrets(ctx: &TestContext) {
    let logs = LogCapture::start().await;
    let shown = |error: anyhow::Error| format!("{error:#} {error:?}");
    let ping = async || Broken::on(&connectors(ctx).await).ping().await;

    let error = shown(ping().await.unwrap_err());
    assert!(
        error.contains("Loading the configuration of provider \"broken\" failed: Internal error (error id "),
        "{error}"
    );
    assert!(!error.contains(SECRET), "{error}");
    // Its category is in the logs of the server, under the id.
    let id = error.split("error id ").nth(1).unwrap().split(')').next().unwrap();
    let logged = logs.text();
    let line = logged.lines().find(|line| line.contains(id)).expect("logged");
    assert!(line.contains(r#""category":"error""#), "{line}");
    assert!(!logged.contains("vault.test"), "{logged}");

    // An error written for a client is the only part of the failure shown.
    save_provider_config(ctx, "broken", json!({ "mode": "public" })).await;
    let error = shown(ping().await.unwrap_err());
    assert!(
        error.contains("Loading the configuration of provider \"broken\" failed: The vault is sealed"),
        "{error}"
    );
    assert!(!error.contains(SECRET), "{error}");

    // A panic is a failure of the loader, and says where it happened.
    save_provider_config(ctx, "broken", json!({ "mode": "panic" })).await;
    let error = shown(ping().await.unwrap_err());
    assert!(
        error.contains("Loading the configuration of provider \"broken\" failed: loader panicked (error id "),
        "{error}"
    );
    assert!(!error.contains(SECRET), "{error}");
    let id = error.split("error id ").nth(1).unwrap().split(')').next().unwrap();
    let logged = logs.text();
    let line = logged.lines().find(|line| line.contains(id)).expect("logged");
    assert!(line.contains("provider_loaders.rs"), "{line}");

    // A failure is not kept: the next call of the same context loads again.
    let connectors = connectors(ctx).await;
    assert!(Broken::on(&connectors).ping().await.is_err());
    save_provider_config(ctx, "broken", json!({ "mode": "ok" })).await;
    assert!(Broken::on(&connectors).ping().await.unwrap());

    // Nor is a value quoted when the method cannot read it.
    let error = shown(connectors.call("bad", "ping", ()).await.unwrap_err());
    assert!(
        error.contains("Invalid configuration for provider \"bad\": it does not have the expected type"),
        "{error}"
    );
    assert!(!error.contains(SECRET), "{error}");
    assert!(!logs.text().contains(SECRET), "{}", logs.text());
}

#[openshop::test(context())]
async fn a_check_whose_loader_fails_answers_without_its_secrets(ctx: &TestContext) {
    let logs = LogCapture::start().await;
    let store = Broken::config_of(ctx);
    let failed = check_provider(ctx, "broken").await;
    assert_eq!(failed["ok"], false);
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .starts_with("Error: Internal error (error id "),
        "{failed}"
    );
    assert!(!failed.to_string().contains(SECRET), "{failed}");
    // No answer: nothing is kept.
    assert!(saved_rows(ctx).await.is_empty());
    assert_eq!(store.status().await.unwrap().last_check_ok, None);

    save_provider_config(ctx, "broken", json!({ "mode": "public" })).await;
    assert_eq!(
        store.check().await.unwrap(),
        Check::Failed("The vault is sealed".to_string())
    );
    save_provider_config(ctx, "broken", json!({ "mode": "panic" })).await;
    let Check::Failed(message) = store.check().await.unwrap() else {
        panic!("answered");
    };
    assert!(message.starts_with("loader panicked (error id "), "{message}");
    let failed = check_provider(ctx, "broken").await;
    let id = failed["errorId"].as_str().expect("an error id");
    assert_eq!(failed["error"], format!("Error: loader panicked (error id {id})"));
    let logged = logs.text();
    assert!(logged.contains(id), "{logged}");
    assert!(logged.contains("Check of provider \"broken\" failed"), "{logged}");
    assert!(!logged.contains(SECRET), "{logged}");
}

#[openshop::test(context())]
async fn a_loader_context_does_not_print_nor_quote_what_is_saved(ctx: &TestContext) {
    let context = ProviderLoaderContext {
        provider: "erp".to_string(),
        shop: ctx.shop.clone(),
        shopify_app: "default".to_string(),
        db: ctx.db.clone(),
        stored: object(json!({ "apiKey": SECRET, "note": null })),
        app: ctx.app.clone(),
    };
    assert!(!format!("{context:?}").contains(SECRET));
    assert_eq!(context.stored_field::<String>("apiKey").unwrap(), SECRET);
    assert_eq!(context.stored_field::<Option<String>>("note").unwrap(), None);
    assert_eq!(context.stored_field::<Option<String>>("other").unwrap(), None);
    let error = context.stored_field::<u32>("apiKey").unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "Invalid configuration for provider \"erp\": field `apiKey` does not have the expected type"
    );
}

/// Runs a flow with the providers of the application, not fakes.
async fn run_flow(ctx: &TestContext, flow: &str) -> openshop::RunOutcome {
    use openshop::engine::RunFlowOptions;
    let run = ctx.dispatch_flow(flow, json!({})).await.unwrap();
    openshop::engine::run_flow(&ctx.app, RunFlowOptions::new(run, flow, &ctx.shop))
        .await
        .unwrap()
}

/// A loader that says when it starts, then waits to be let go.
#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
    fails: AtomicBool,
    loads: AtomicUsize,
}

impl Gate {
    fn loads(&self) -> usize {
        self.loads.load(Ordering::SeqCst)
    }
}

#[derive(ProviderConfig)]
struct Gated {
    account: Option<String>,
}

#[provider]
impl Gated {}

/// The provider `gated`, which waits at `gate`, and one that does not.
async fn gated_context(gate: &Arc<Gate>) -> TestContext {
    let at = gate.clone();
    let gated = Gated::provider()
        .loader(move |ctx| {
            let gate = at.clone();
            async move {
                gate.loads.fetch_add(1, Ordering::SeqCst);
                gate.entered.notify_one();
                gate.release.notified().await;
                if gate.fails.load(Ordering::SeqCst) {
                    bail!("token={SECRET}");
                }
                Ok(ctx.stored)
            }
        })
        .checker(|_| async { Ok(true) })
        .method("account", |config, _| async move { Ok(json!(config.get("account"))) });
    let config = OpenShopConfig::builder()
        .provider(gated)
        .provider(Vault::provider())
        .build()
        .expect("valid config");
    let options = TestOptions {
        shop: format!("gated-{}.myshopify.com", Uuid::new_v4().simple()),
        access_token: Some("offline-token".to_string()),
        ..Default::default()
    };
    TestContext::with_options(config, options).await.expect("test context")
}

#[tokio::test]
async fn calls_made_during_a_load_share_its_failure_and_the_next_one_loads_again() {
    let gate = Arc::new(Gate::default());
    let ctx = gated_context(&gate).await;
    let connectors = connectors(&ctx).await;
    let clone = connectors.clone();
    gate.fails.store(true, Ordering::SeqCst);

    let (first, second, third, ()) = tokio::join!(
        connectors.call("gated", "account", ()),
        clone.call("gated", "account", ()),
        connectors.call("gated", "account", ()),
        async {
            gate.entered.notified().await;
            gate.release.notify_one();
        },
    );
    let errors = [first, second, third].map(|result| format!("{:#}", result.unwrap_err()));
    assert_eq!(gate.loads(), 1);
    assert!(errors[0].contains("failed: Internal error (error id "), "{errors:?}");
    // The same failure, under the same id.
    assert!(errors.iter().all(|error| *error == errors[0]), "{errors:?}");
    assert!(!errors[0].contains(SECRET), "{errors:?}");

    gate.fails.store(false, Ordering::SeqCst);
    gate.release.notify_one();
    assert_eq!(clone.call("gated", "account", ()).await.unwrap(), Value::Null);
    assert_eq!(connectors.call("gated", "account", ()).await.unwrap(), Value::Null);
    assert_eq!(gate.loads(), 2);
    ctx.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_load_given_up_is_taken_over_by_a_call_that_waits_for_it() {
    let gate = Arc::new(Gate::default());
    let ctx = gated_context(&gate).await;
    let connectors = connectors(&ctx).await;
    let mut given_up = Box::pin(connectors.call("gated", "account", ()));
    tokio::select! {
        biased;
        _ = &mut given_up => unreachable!("the gate is closed"),
        () = gate.entered.notified() => {}
    }
    // The first call is the one that loads, the second one waits for it.
    let mut waiting = Box::pin(connectors.call("gated", "account", ()));
    assert!((&mut waiting).now_or_never().is_none());
    assert_eq!(gate.loads(), 1);

    drop(given_up);
    let (waited, ()) = tokio::join!(waiting, async {
        gate.entered.notified().await;
        assert_eq!(gate.loads(), 2);
        gate.release.notify_one();
    });
    assert_eq!(waited.unwrap(), Value::Null);
    assert_eq!(gate.loads(), 2);
    ctx.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_check_does_not_mark_a_configuration_saved_meanwhile() {
    let gate = Arc::new(Gate::default());
    let ctx = gated_context(&gate).await;
    let store = Gated::config_of(&ctx);
    let account = |account: &str| Gated {
        account: Some(account.to_string()),
    };
    let check_while_saving = async |saved: &str| {
        let (checked, ()) = tokio::join!(store.check(), async {
            gate.entered.notified().await;
            assert_eq!(store.save(account(saved)).await.unwrap(), Saved::Saved);
            gate.release.notify_one();
        });
        assert_eq!(checked.unwrap(), Check::Ok);
        let status = store.status().await.unwrap();
        assert_eq!(status.value("account").as_deref(), Some(saved));
        status
    };

    // Nothing was saved when the check started, then something was.
    for saved in ["first", "second"] {
        let status = check_while_saving(saved).await;
        assert_eq!((status.last_check_ok, status.last_checked_at), (None, None), "{saved}");
    }

    // Nor does it bring back one removed meanwhile.
    let (checked, ()) = tokio::join!(store.check(), async {
        gate.entered.notified().await;
        assert!(store.remove().await.unwrap());
        gate.release.notify_one();
    });
    assert_eq!(checked.unwrap(), Check::Ok);
    assert!(saved_rows(&ctx).await.is_empty());

    // The check of what is still saved is kept.
    assert_eq!(store.save(account("third")).await.unwrap(), Saved::Saved);
    gate.release.notify_one();
    assert_eq!(store.check().await.unwrap(), Check::Ok);
    assert_eq!(store.status().await.unwrap().last_check_ok, Some(true));
    ctx.shutdown().await.unwrap();
}

/// Fails as if Shopify no longer served a shop, as `stored` says.
fn refused() -> Provider {
    let text = |stored: &JsonMap, key: &str| stored[key].as_str().unwrap().to_string();
    Provider::new("refused")
        .field("shop", Field::text("Shop"))
        .field("shopifyApp", Field::text("App"))
        .loader(move |ctx| async move {
            Err(anyhow::Error::from(openshop::ShopUnavailable {
                shop: text(&ctx.stored, "shop"),
                shopify_app: text(&ctx.stored, "shopifyApp"),
                status: 402,
            })
            .context(format!("token={SECRET}")))
        })
        .method("ping", |_, _| async { Ok(Value::Null) })
}

#[tokio::test]
async fn only_the_shop_of_the_provider_is_told_unavailable() {
    let config = OpenShopConfig::builder()
        .provider(refused())
        .flow(
            Flow::new("ping", |ctx| async move {
                ctx.connectors.call("refused", "ping", ()).await.map(|_| ())
            })
            .concurrency(openshop::Concurrency::Allow),
        )
        .build()
        .unwrap();
    let ctx = TestContext::with_options(config, TestOptions::installed())
        .await
        .unwrap();
    let logs = LogCapture::start().await;
    let save = async |shop: &str, app: &str| {
        save_provider_config(&ctx, "refused", json!({ "shop": shop, "shopifyApp": app })).await;
    };

    save(&ctx.shop, "default").await;
    let error = connectors(&ctx).await.call("refused", "ping", ()).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<openshop::ShopUnavailable>(),
        Some(&openshop::ShopUnavailable {
            shop: ctx.shop.clone(),
            shopify_app: "default".to_string(),
            status: 402,
        })
    );
    assert!(!format!("{error:?}").contains(SECRET), "{error:?}");
    assert_eq!(
        run_flow(&ctx, "ping").await,
        openshop::RunOutcome::ShopUnavailable { status: 402 }
    );

    // Of another shop or app, whose names are the application's: a failure
    // like any other.
    let other_shop = format!("{SECRET}.myshopify.com");
    for (shop, app) in [(other_shop.as_str(), "default"), (ctx.shop.as_str(), SECRET)] {
        save(shop, app).await;
        let error = connectors(&ctx).await.call("refused", "ping", ()).await.unwrap_err();
        assert_eq!(openshop::shop_unavailable(&error), None, "{error:?}");
        let error = format!("{error:?}");
        assert!(error.contains("Internal error (error id "), "{error}");
        assert!(!error.contains(SECRET), "{error}");
        let id = error.split("error id ").nth(1).unwrap().split(')').next().unwrap();
        let logged = logs.text();
        let line = logged.lines().find(|line| line.contains(id)).expect("logged");
        assert!(line.contains(r#""category":"shopify""#), "{line}");
        let openshop::RunOutcome::Failed { error, .. } = run_flow(&ctx, "ping").await else {
            panic!("the flow failed");
        };
        assert!(!error.contains(SECRET), "{error}");
    }
    assert!(!logs.text().contains(SECRET), "{}", logs.text());
    ctx.shutdown().await.unwrap();
}

/// Lets more than the time of a check pass for the timers of this runtime.
async fn skip_the_check_timeout() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn a_check_that_times_out_keeps_no_answer() {
    let gate = Arc::new(Gate::default());
    let ctx = gated_context(&gate).await;
    let store = Gated::config_of(&ctx);
    let timed_out = Check::Failed("The check timed out after 10 seconds".to_string());

    // In the loader, whether something is saved or not.
    for saved in [None, Some("acme")] {
        if let Some(account) = saved {
            let account = Some(account.to_string());
            assert_eq!(store.save(Gated { account }).await.unwrap(), Saved::Saved);
        }
        let (checked, ()) = tokio::join!(store.check(), async {
            gate.entered.notified().await;
            skip_the_check_timeout().await;
        });
        assert_eq!(checked.unwrap(), timed_out);
        assert_eq!(store.status().await.unwrap().last_check_ok, None);
        assert_eq!(saved_rows(&ctx).await.len(), usize::from(saved.is_some()));
    }

    // Or before it, when the database does not answer.
    let loads = gate.loads();
    let mut lock = ctx.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE provider_configs IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let (checked, ()) = tokio::join!(store.check(), skip_the_check_timeout());
    assert_eq!(checked.unwrap(), timed_out);
    assert_eq!(gate.loads(), loads);
    lock.rollback().await.unwrap();
    ctx.shutdown().await.unwrap();
}

/// A context of a shop, with its connectors.
struct Scope {
    app: OpenShop,
    shop: String,
    connectors: Connectors,
}

impl ShopScope for Scope {
    fn shop(&self) -> &str {
        &self.shop
    }

    fn shopify_app(&self) -> &str {
        "default"
    }

    fn app(&self) -> &OpenShop {
        &self.app
    }

    fn scope_connectors(&self) -> Option<&Connectors> {
        Some(&self.connectors)
    }
}

#[openshop::test(context())]
async fn saving_a_provider_forgets_what_was_loaded_for_it_alone(ctx: &TestContext) {
    let scope = Scope {
        app: ctx.app.clone(),
        shop: ctx.shop.clone(),
        connectors: connectors(ctx).await,
    };
    let clone = scope.connectors.clone();
    let store = Erp::config_of(&scope);
    let erp = |account: &str| Erp {
        account_id: account.to_string(),
        region: None,
        token: String::new(),
    };
    assert_eq!(store.save(erp("a")).await.unwrap(), Saved::Saved);
    Vault::on(&scope.connectors).describe().await.unwrap();
    assert!(Erp::on(&clone).whoami().await.unwrap().starts_with("a in"));

    assert_eq!(store.save(erp("b")).await.unwrap(), Saved::Saved);
    for connectors in [&scope.connectors, &clone] {
        assert!(Erp::on(connectors).whoami().await.unwrap().starts_with("b in"));
        Vault::on(connectors).describe().await.unwrap();
    }
    assert_eq!((loads("erp", &ctx.shop), loads("vault", &ctx.shop)), (2, 1));

    store.remove().await.unwrap();
    for connectors in [&clone, &scope.connectors] {
        assert!(Erp::on(connectors).whoami().await.is_err());
        Vault::on(connectors).describe().await.unwrap();
    }
    assert_eq!(loads("vault", &ctx.shop), 1);
}

/// Its errors quote what it holds, under an innocent prefix.
#[derive(Debug)]
struct Talkative(String);

impl Serialize for Talkative {
    fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom(format!("missing field `{}`", self.0)))
    }
}

impl<'de> Deserialize<'de> for Talkative {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?.to_string();
        if value.contains("panic") {
            panic!("{value}");
        }
        let reversed: String = value.chars().rev().collect();
        Err(serde::de::Error::custom(format!("missing field `{value}` {reversed}")))
    }
}

/// Its loader gives what cannot be serialized.
#[derive(ProviderConfig)]
struct Unwritable {
    #[field(dynamic)]
    token: Talkative,
}

static UNWRITABLE_LOADS: AtomicUsize = AtomicUsize::new(0);

#[provider]
impl Unwritable {
    #[loader]
    async fn load() -> Result<Self> {
        UNWRITABLE_LOADS.fetch_add(1, Ordering::SeqCst);
        Ok(Self {
            token: Talkative(SECRET.to_string()),
        })
    }

    #[checker]
    async fn check(&self) -> Result<bool> {
        Ok(true)
    }

    pub async fn ping(&self) -> Result<String> {
        Ok(self.token.0.clone())
    }
}

#[tokio::test]
async fn no_error_of_serde_quotes_a_configuration() {
    const READ: ProviderCall<(), ()> = ProviderCall::new("talkative", "read");
    let talkative = Provider::new("talkative")
        .field("token", Field::text("Token"))
        .loader(|ctx| async move {
            let panics = ctx.stored.contains_key("token");
            Ok(object(
                json!({ "token": if panics { format!("panic {SECRET}") } else { SECRET.to_string() } }),
            ))
        })
        .typed_checker(|_: Talkative| async { Ok(true) })
        .handle(READ, |_: Talkative, ()| async { Ok(()) });
    let config = OpenShopConfig::builder()
        .provider(talkative)
        .provider(Unwritable::provider())
        .flow(
            Flow::new("read", |ctx| async move { ctx.connectors.invoke(READ, &()).await })
                .concurrency(openshop::Concurrency::Allow),
        )
        .build()
        .unwrap();
    let options = TestOptions {
        access_token: Some("offline-token".to_string()),
        ..Default::default()
    };
    let ctx = TestContext::with_options(config, options).await.unwrap();
    let logs = LogCapture::start().await;
    let reversed: String = SECRET.chars().rev().collect();
    let safe = |text: &str| assert!(!text.contains(SECRET) && !text.contains(&reversed), "{text}");

    let expected = "Invalid configuration for provider \"talkative\": it does not have the expected type";
    for saved in [None, Some(json!({ "token": "panic" }))] {
        if let Some(saved) = saved {
            save_provider_config(&ctx, "talkative", saved).await;
        }
        let openshop::RunOutcome::Failed { error, .. } = run_flow(&ctx, "read").await else {
            panic!("the flow failed");
        };
        assert!(error.contains(expected), "{error}");
        safe(&error);
        let checked = check_provider(&ctx, "talkative").await;
        let id = checked["errorId"].as_str().expect("an error id").to_string();
        assert_eq!(checked["error"], format!("Error: Internal error (error id {id})"));
        let logged = logs.text();
        let line = logged.lines().find(|line| line.contains(&id)).expect("logged");
        assert!(line.contains(r#""category":"configuration""#), "{line}");
    }
    let (errors,): (Option<String>,) = sqlx::query_as("SELECT string_agg(error, ' ') FROM flow_runs")
        .fetch_one(&ctx.db)
        .await
        .unwrap();
    safe(&errors.unwrap());

    // A value that cannot be serialized is a failure of the load: not kept.
    let connectors = connectors(&ctx).await;
    for _ in 0..2 {
        let error = format!("{:#}", Unwritable::on(&connectors).ping().await.unwrap_err());
        assert!(error.ends_with("field `token` could not be serialized"), "{error}");
        safe(&error);
    }
    assert_eq!(UNWRITABLE_LOADS.load(Ordering::SeqCst), 2);
    let checked = check_provider(&ctx, "unwritable").await;
    assert_eq!(checked["error"], "Error: field `token` could not be serialized");
    let logged = logs.text();
    safe(&logged);
    ctx.shutdown().await.unwrap();
}

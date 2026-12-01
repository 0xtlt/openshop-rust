//! Providers whose configuration a loader gives: `Provider::loader`, and
//! `#[loader]` in a `#[provider]` block.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use crate::common::{LogCapture, check_provider, save_provider_config, shop_connectors as connectors};
use openshop::builder::{Field, Flow, Provider, ProviderCall};
use openshop::prelude::*;
use openshop::providers::{Check, ProviderStatus, Saved};
use openshop::server::ServerOptions;
use openshop::testing::{TestContext, TestOptions};
use openshop::{JsonMap, OpenShopConfig, UiSource};
use serde::{Deserialize, Serialize};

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
    // The cause is in the logs of the server, under the id.
    let id = error.split("error id ").nth(1).unwrap().split(')').next().unwrap();
    let logged = logs.text();
    let line = logged.lines().find(|line| line.contains(id)).expect("logged");
    assert!(line.contains("https://vault.test"), "{line}");

    // An error written for a client is the only part of the failure shown.
    save_provider_config(ctx, "broken", json!({ "mode": "public" })).await;
    let error = shown(ping().await.unwrap_err());
    assert!(
        error.contains("Loading the configuration of provider \"broken\" failed: The vault is sealed"),
        "{error}"
    );
    assert!(!error.contains(SECRET), "{error}");

    // A failure is not kept: the next call of the same context loads again.
    let connectors = connectors(ctx).await;
    assert!(Broken::on(&connectors).ping().await.is_err());
    save_provider_config(ctx, "broken", json!({ "mode": "ok" })).await;
    assert!(Broken::on(&connectors).ping().await.unwrap());

    // Nor is a value quoted when the method cannot read it.
    let error = shown(connectors.call("bad", "ping", ()).await.unwrap_err());
    assert!(
        error.contains("Invalid configuration for provider \"bad\": invalid type: string [redacted], expected u32"),
        "{error}"
    );
    assert!(!error.contains(SECRET), "{error}");
}

#[openshop::test(context())]
async fn a_check_whose_loader_fails_answers_without_its_secrets(ctx: &TestContext) {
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

    for (mode, message) in [("public", "The vault is sealed"), ("panic", "loader panicked")] {
        save_provider_config(ctx, "broken", json!({ "mode": mode })).await;
        assert_eq!(store.check().await.unwrap(), Check::Failed(message.to_string()));
    }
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

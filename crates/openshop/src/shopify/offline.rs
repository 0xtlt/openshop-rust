//! Expiring offline credentials, stored in the installation row.

use std::sync::Arc;

use anyhow::{Result, bail};
use jiff::SignedDuration;
use serde::{Deserialize, Serialize};
use shopify_api::transport::{BoxFuture, StreamingResponse};
use shopify_api::{Auth, ShopDomain, Shopify, TokenData, TokenStore};
use sqlx::{PgExecutor, PgPool, Postgres, Transaction};
use tokio::sync::Mutex;

use super::token_exchange::TIMEOUT;
use crate::Timestamp;
use crate::app::OpenShop;
use crate::runtime::transport::{HttpRequest, HttpResponse, Method, Transport, TransportError, USER_AGENT};
use crate::server::crypto::Crypto;
use crate::server::shopify_apps::ResolvedShopifyApp;

const TOKEN_PATH: &str = "/admin/oauth/access_token";
const OFFLINE_TYPE: &str = "urn:shopify:params:oauth:token-type:offline-access-token";

#[derive(sqlx::FromRow)]
struct StoredRow {
    access_token: Option<String>,
    refresh_token: Option<String>,
    access_token_expires_at: Option<Timestamp>,
    refresh_token_expires_at: Option<Timestamp>,
    scopes: Option<String>,
    uninstalled: bool,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Stored {
    pub token: Option<TokenData>,
    /// The access token as stored, used to identify the row version.
    pub ciphertext: Option<String>,
    pub refresh_ciphertext: Option<String>,
    pub uninstalled: bool,
}

#[derive(Clone)]
struct StoredPair {
    access: String,
    refresh: Option<String>,
}

pub(crate) async fn stored(app: &OpenShop, shopify_app: &str, shop: &str) -> Result<Option<Stored>> {
    load(app.db(), app.crypto(), shopify_app, shop).await
}

pub(crate) async fn load(
    db: impl PgExecutor<'_>,
    crypto: &Crypto,
    shopify_app: &str,
    shop: &str,
) -> Result<Option<Stored>> {
    let row: Option<StoredRow> = sqlx::query_as(
        "SELECT access_token, refresh_token, access_token_expires_at, refresh_token_expires_at, scopes, \
         uninstalled_at IS NOT NULL AS uninstalled FROM installations WHERE app_handle = $1 AND shop = $2",
    )
    .bind(shopify_app)
    .bind(shop)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let token = if let Some(access) = crypto.decrypt_string(row.access_token.as_deref())? {
        let mut token = TokenData::new(access);
        token.scope = row.scopes;
        token.expires_at = row.access_token_expires_at.map(Timestamp::to_jiff);
        token.refresh_token = crypto.decrypt_string(row.refresh_token.as_deref())?;
        token.refresh_token_expires_at = row.refresh_token_expires_at.map(Timestamp::to_jiff);
        Some(token)
    } else {
        None
    };
    Ok(Some(Stored {
        token,
        ciphertext: row.access_token,
        refresh_ciphertext: row.refresh_token,
        uninstalled: row.uninstalled,
    }))
}

/// Acquiring a pair retires the previous refresh token at Shopify. Keep the
/// same database lock from reading the installation through saving a new pair,
/// across both refreshes and acquisitions, including an installation's first write.
pub(crate) async fn installation_turn(db: &PgPool, app: &str, shop: &str) -> Result<Transaction<'static, Postgres>> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(current_schema() || ':' || $1 || ':' || $2, 0))")
        .bind(app)
        .bind(shop)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

struct EncryptedPair {
    access: String,
    refresh: String,
    access_expiry: Timestamp,
    refresh_expiry: Timestamp,
}

impl EncryptedPair {
    fn new(crypto: &Crypto, token: &TokenData) -> Result<Self> {
        let Some((refresh, access_expiry, refresh_expiry)) = token
            .refresh_token
            .as_deref()
            .filter(|refresh| !refresh.is_empty())
            .zip(token.expires_at)
            .zip(token.refresh_token_expires_at)
            .map(|((refresh, access_expiry), refresh_expiry)| (refresh, access_expiry, refresh_expiry))
        else {
            bail!("[openshop] Shopify did not return a complete expiring offline token");
        };
        if token.access_token.is_empty() {
            bail!("[openshop] Shopify did not return a complete expiring offline token");
        }
        Ok(Self {
            access: crypto.encrypt_string(&token.access_token)?,
            refresh: crypto.encrypt_string(refresh)?,
            access_expiry: access_expiry.into(),
            refresh_expiry: refresh_expiry.into(),
        })
    }
}

/// Stores a pair obtained from a staff session or an OAuth callback.
pub(crate) async fn install(
    tx: &mut Transaction<'_, Postgres>,
    crypto: &Crypto,
    app: &str,
    shop: &str,
    token: &TokenData,
    reinstall: bool,
) -> Result<()> {
    let pair = EncryptedPair::new(crypto, token)?;
    sqlx::query(
        "INSERT INTO installations (app_handle, shop, access_token, refresh_token, access_token_expires_at, \
                                    refresh_token_expires_at, scopes) VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (app_handle, shop) DO UPDATE SET access_token = EXCLUDED.access_token, \
           refresh_token = EXCLUDED.refresh_token, access_token_expires_at = EXCLUDED.access_token_expires_at, \
           refresh_token_expires_at = EXCLUDED.refresh_token_expires_at, scopes = EXCLUDED.scopes, \
           uninstalled_at = NULL, nonce = CASE WHEN $8 THEN NULL ELSE installations.nonce END, \
           installed_at = CASE WHEN $8 THEN now() ELSE installations.installed_at END",
    )
    .bind(app)
    .bind(shop)
    .bind(pair.access)
    .bind(pair.refresh)
    .bind(pair.access_expiry)
    .bind(pair.refresh_expiry)
    .bind(token.scope.as_deref())
    .bind(reinstall)
    .execute(&mut **tx)
    .await
    .map_err(|_| anyhow::anyhow!("[openshop] Could not store the offline token for {shop} (app \"{app}\")"))?;
    Ok(())
}

#[derive(Clone)]
struct Installation {
    db: PgPool,
    crypto: Crypto,
    app: String,
    shop: ShopDomain,
}

impl Installation {
    fn new(app: &OpenShop, handle: &str, shop: ShopDomain) -> Self {
        Self {
            db: app.db().clone(),
            crypto: app.crypto().clone(),
            app: handle.to_string(),
            shop,
        }
    }

    async fn turn(&self) -> Result<Transaction<'static, Postgres>> {
        installation_turn(&self.db, &self.app, self.shop.as_str()).await
    }

    async fn current(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Option<Stored>> {
        load(&mut **tx, &self.crypto, &self.app, self.shop.as_str()).await
    }

    /// Updates an active installation only while it still holds the token
    /// that was exchanged. A retry after an uncertain commit can see its own pair.
    async fn replace(
        &self,
        mut tx: Transaction<'_, Postgres>,
        previous: &StoredPair,
        token: &TokenData,
    ) -> Result<StoredPair> {
        let pair = EncryptedPair::new(&self.crypto, token)?;
        let changed = sqlx::query(
            "UPDATE installations SET access_token = $4, refresh_token = $5, access_token_expires_at = $6, \
               refresh_token_expires_at = $7, scopes = COALESCE($8, scopes) \
             WHERE app_handle = $1 AND shop = $2 AND uninstalled_at IS NULL AND access_token = $3 \
               AND refresh_token IS NOT DISTINCT FROM $9",
        )
        .bind(&self.app)
        .bind(self.shop.as_str())
        .bind(&previous.access)
        .bind(&pair.access)
        .bind(&pair.refresh)
        .bind(pair.access_expiry)
        .bind(pair.refresh_expiry)
        .bind(token.scope.as_deref().filter(|scope| !scope.is_empty()))
        .bind(previous.refresh.as_deref())
        .execute(&mut *tx)
        .await
        .map_err(|_| anyhow::anyhow!("[openshop] Could not update the installation's offline credentials"))?
        .rows_affected();
        if changed != 0 {
            tx.commit().await?;
            return Ok(StoredPair {
                access: pair.access,
                refresh: Some(pair.refresh),
            });
        }
        if let Some(current) = self.current(&mut tx).await?
            && !current.uninstalled
            && let Some(ciphertext) = current.ciphertext
            && current.token.is_some_and(|current| {
                current.access_token == token.access_token && current.refresh_token == token.refresh_token
            })
        {
            return Ok(StoredPair {
                access: ciphertext,
                refresh: current.refresh_ciphertext,
            });
        }
        bail!("[openshop] The installation changed while Shopify was asked for an offline token");
    }
}

/// The SDK has no legacy exchange method. The wire shape is also used to
/// hand the SDK the winner's pair when it waited for a concurrent refresh.
#[derive(Deserialize, Serialize)]
struct OfflineResponse {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
    refresh_token_expires_in: i64,
    scope: Option<String>,
}

impl OfflineResponse {
    fn read(response: &HttpResponse) -> Option<Self> {
        let pair: Self = serde_json::from_slice(&response.body).ok()?;
        (!pair.access_token.is_empty()
            && !pair.refresh_token.is_empty()
            && pair.expires_in >= 0
            && pair.refresh_token_expires_in >= 0)
            .then_some(pair)
    }

    fn into_token(self) -> TokenData {
        let now = jiff::Timestamp::now();
        let expiry = |seconds| {
            now.checked_add(SignedDuration::from_secs(seconds))
                .unwrap_or(jiff::Timestamp::MAX)
        };
        let mut token = TokenData::new(self.access_token);
        token.refresh_token = Some(self.refresh_token);
        token.expires_at = Some(expiry(self.expires_in));
        token.refresh_token_expires_at = Some(expiry(self.refresh_token_expires_in));
        token.scope = self.scope;
        token
    }

    fn from_token(token: TokenData) -> Option<Self> {
        let now = jiff::Timestamp::now();
        let remaining = |expiry: jiff::Timestamp| expiry.duration_since(now).as_secs().max(0);
        Some(Self {
            access_token: token.access_token,
            refresh_token: token.refresh_token?,
            scope: token.scope,
            expires_in: remaining(token.expires_at?),
            refresh_token_expires_in: remaining(token.refresh_token_expires_at?),
        })
    }

    fn response(&self) -> HttpResponse {
        HttpResponse::new(
            200,
            serde_json::to_vec(self).expect("offline response has only strings and integers"),
        )
    }
}

/// Attempts Shopify's offline-to-expiring exchange on its first Admin API use.
/// Older shops or stand-ins that refuse the exchange keep their existing token.
pub(crate) async fn migrate(
    app: &OpenShop,
    resolved: &ResolvedShopifyApp,
    shop: &ShopDomain,
) -> Result<Option<Stored>> {
    let installation = Installation::new(app, &resolved.handle, shop.clone());
    let exchanges = &app.client_credentials().legacy_exchanges;
    let _turn = exchanges.turn(&resolved.handle, shop.as_str()).await;
    let mut tx = installation.turn().await?;
    let Some(mut current) = installation.current(&mut tx).await? else {
        return Ok(None);
    };
    let Some(legacy) = current.token.as_ref().filter(|token| {
        !current.uninstalled
            && token.expires_at.is_none()
            && token.refresh_token.is_none()
            && !app
                .client_credentials()
                .obtained(&resolved.handle, shop.as_str(), &token.access_token)
    }) else {
        return Ok(Some(current));
    };

    if exchanges.held_back(&resolved.handle, shop.as_str()) || app.crypto().can_encrypt().is_err() {
        return Ok(Some(current));
    }

    let origin = resolved.oauth.admin_origin();
    let host = origin.map_or_else(|| format!("https://{shop}"), |origin| origin.as_str().to_string());
    let body = serde_urlencoded::to_string([
        ("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange"),
        ("client_id", resolved.api_key.as_str()),
        ("client_secret", resolved.api_secret.as_str()),
        ("subject_token", legacy.access_token.as_str()),
        ("subject_token_type", OFFLINE_TYPE),
        ("requested_token_type", OFFLINE_TYPE),
        ("expiring", "1"),
    ])?;
    let mut request = HttpRequest::new(Method::Post, format!("{host}{TOKEN_PATH}"))
        .with_header("Accept", "application/json")
        .with_header("Content-Type", "application/x-www-form-urlencoded")
        .with_header("User-Agent", USER_AGENT)
        .with_body(body.into_bytes());
    if origin.is_some() {
        request = request.with_header("X-Forwarded-Host", shop.as_str());
    }
    request.timeout = Some(TIMEOUT);
    let response = tokio::time::timeout(TIMEOUT, app.transport().send(request)).await;
    let Some(pair) = response
        .ok()
        .and_then(std::result::Result::ok)
        .filter(HttpResponse::is_success)
        .as_ref()
        .and_then(OfflineResponse::read)
    else {
        exchanges.hold_back(&resolved.handle, shop.as_str());
        return Ok(Some(current));
    };
    let token = pair.into_token();
    let previous = StoredPair {
        access: current.ciphertext.expect("a decrypted token has a stored value"),
        refresh: current.refresh_ciphertext,
    };
    let written = installation.replace(tx, &previous, &token).await?;
    current.ciphertext = Some(written.access);
    current.refresh_ciphertext = written.refresh;
    current.token = Some(token);
    Ok(Some(current))
}

/// The SDK holds its own token lock across refresh and save. These two
/// callbacks share the database transaction for that same interval.
#[derive(Clone)]
struct Refresh {
    installation: Installation,
    transport: Arc<dyn Transport>,
    state: Arc<Mutex<RefreshState>>,
}

struct RefreshState {
    ciphertext: String,
    pending: Option<Pending>,
}

enum Pending {
    Write(Transaction<'static, Postgres>, StoredPair),
    /// The pair returned to the SDK was already persisted by another client.
    Stored(String),
    /// The SDK will retry a failed save before using the pair.
    Retry(StoredPair),
}

pub(crate) fn client(
    app: &OpenShop,
    resolved: &ResolvedShopifyApp,
    shop: &ShopDomain,
    token: TokenData,
    ciphertext: String,
) -> Result<Shopify> {
    let refresh = Refresh {
        installation: Installation::new(app, &resolved.handle, shop.clone()),
        transport: app.transport().clone(),
        state: Arc::new(Mutex::new(RefreshState {
            ciphertext,
            pending: None,
        })),
    };
    Ok(resolved
        .oauth
        .builder(shop)
        .auth(Auth::expiring_token(&resolved.api_key, &resolved.api_secret, token))
        .transport(refresh.clone())
        .token_store(refresh)
        .build()?)
}

impl Refresh {
    async fn request(&self, mut request: HttpRequest) -> Result<HttpResponse> {
        self.installation.crypto.can_encrypt()?;
        let mut tx = self.installation.turn().await?;
        let Some(Stored {
            token: Some(current),
            ciphertext: Some(ciphertext),
            refresh_ciphertext,
            uninstalled: false,
        }) = self.installation.current(&mut tx).await?
        else {
            bail!("[openshop] The installation no longer has an offline token");
        };
        let mut state = self.state.lock().await;
        let mut fields = request
            .json()
            .ok_or_else(|| anyhow::anyhow!("Invalid Shopify refresh request"))?;
        if state.ciphertext != ciphertext || fields["refresh_token"].as_str() != current.refresh_token.as_deref() {
            if !current.expires_within(std::time::Duration::from_secs(5))
                && let Some(pair) = OfflineResponse::from_token(current.clone())
            {
                state.pending = Some(Pending::Stored(ciphertext));
                return Ok(pair.response());
            }
            // The newer pair itself needs refreshing. Use the row's refresh token.
            fields["refresh_token"] = serde_json::to_value(current.refresh_token.as_deref())?;
            request.body = serde_json::to_vec(&fields)?;
        }
        if !current.can_refresh() {
            bail!("[openshop] The installation needs a new offline token from a merchant session or OAuth");
        }
        let response = self.transport.send(request).await?;
        if !response.is_success() {
            // The endpoint may echo credentials in its response, including in an error code.
            return Ok(HttpResponse::new(response.status, Vec::new()));
        }
        let Some(pair) = OfflineResponse::read(&response) else {
            bail!("[openshop] Shopify did not return a complete expiring offline token");
        };
        // This shape guarantees that the SDK can decode it and call save.
        state.pending = Some(Pending::Write(
            tx,
            StoredPair {
                access: ciphertext,
                refresh: refresh_ciphertext,
            },
        ));
        Ok(pair.response())
    }
}

impl Transport for Refresh {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, std::result::Result<HttpResponse, TransportError>> {
        Box::pin(async move {
            if request.method == Method::Post && request.url.ends_with(TOKEN_PATH) {
                self.request(request)
                    .await
                    .map_err(|_| TransportError::new("[openshop] Could not renew the installation's offline token"))
            } else {
                self.transport.send(request).await
            }
        })
    }

    fn send_streaming(
        &self,
        request: HttpRequest,
    ) -> BoxFuture<'_, std::result::Result<StreamingResponse, TransportError>> {
        self.transport.send_streaming(request)
    }
}

impl TokenStore for Refresh {
    fn save<'a>(
        &'a self,
        _: &'a ShopDomain,
        token: &'a TokenData,
    ) -> BoxFuture<'a, std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            let (tx, previous) = match state.pending.take() {
                Some(Pending::Stored(ciphertext)) => {
                    state.ciphertext = ciphertext;
                    return Ok(());
                }
                Some(Pending::Write(tx, previous)) => (tx, previous),
                Some(Pending::Retry(previous)) => {
                    state.pending = Some(Pending::Retry(previous.clone()));
                    (self.installation.turn().await?, previous)
                }
                None => return Err("[openshop] No offline token refresh to store".into()),
            };
            state.pending = Some(Pending::Retry(previous.clone()));
            state.ciphertext = self.installation.replace(tx, &previous, token).await?.access;
            state.pending = None;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn legacy_exchange_and_refresh_require_a_complete_pair() {
        let response = |body: serde_json::Value| HttpResponse::new(200, body.to_string().into_bytes());
        let complete = json!({
            "access_token": "access",
            "refresh_token": "refresh",
            "expires_in": 3600,
            "refresh_token_expires_in": 7200,
        });
        let token = OfflineResponse::read(&response(complete.clone())).unwrap().into_token();
        assert_eq!(token.refresh_token.as_deref(), Some("refresh"));
        assert_eq!(
            token
                .refresh_token_expires_at
                .unwrap()
                .duration_since(token.expires_at.unwrap())
                .as_secs(),
            3600
        );

        for (field, invalid) in [
            ("access_token", json!("")),
            ("refresh_token", json!("")),
            ("expires_in", json!(null)),
            ("refresh_token_expires_in", json!(-1)),
        ] {
            let mut incomplete = complete.clone();
            incomplete[field] = invalid;
            assert!(OfflineResponse::read(&response(incomplete)).is_none());
        }
    }
}

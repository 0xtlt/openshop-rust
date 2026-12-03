//! Admin API authentication: every `/api` request carries a Shopify session token.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::middleware::Next;
use axum::response::Response;
use serde_json::json;
use shopify_api::oauth::{RequestedToken, SessionToken};
use sqlx::{Postgres, Transaction};

use super::http::{header, json_error};
use super::jwt::{is_staff_subject, read_jwt_audience};
use super::shopify_apps::ResolvedShopifyApp;
use crate::admin::AdminActor;
use crate::app::OpenShop;
use crate::runtime::{logger, report};
use crate::shopify::client::ShopifyClient;
use crate::shopify::client_credentials::Grant;
use crate::shopify::offline::{self, Stored};
use crate::shopify::token_exchange::TIMEOUT;

/// The authenticated shop of an Admin API request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShopSession {
    pub shop: String,
    /// Handle of the Shopify app the session token was issued for.
    pub shopify_app: String,
    pub actor: AdminActor,
    /// The locale of the staff member's admin for this request, as Shopify
    /// gives it (`de-CH`): `None` when the request does not say it and the
    /// server knows none. Set for the admin pages.
    pub locale: Option<String>,
}

impl ShopSession {
    /// The Admin API of the shop of the session. Shopify vouched for that shop
    /// and app with the session token: a shop without a token, or a token the
    /// Admin API refuses, gets one with the client credentials grant. For any
    /// other shop or app, the client may do what background work may.
    pub(crate) fn shopify_client(&self, app: &OpenShop) -> ShopifyClient {
        let grant = Grant::vouched(&self.shopify_app, &self.shop).unwrap_or(Grant::Background);
        app.shopify_client(&self.shop, &self.shopify_app).granting(Some(grant))
    }
}

pub(crate) async fn shop_middleware(State(app): State<OpenShop>, mut request: Request, next: Next) -> Response {
    let Some(session_token) = header(request.headers(), AUTHORIZATION.as_str())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_string)
    else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized: missing session token");
    };
    match session_of(&app, &session_token, request.uri().path()).await {
        Ok(session) => {
            request.extensions_mut().insert(session);
            next.run(request).await
        }
        Err(reason) => json_error(StatusCode::UNAUTHORIZED, reason),
    }
}

/// The session of a staff member a session token vouches for, the shop
/// installed first when it had no token (best effort). The reason it is
/// refused otherwise, for the `401` that says so; why a token fails (which
/// claim, which app) is logged, not given to whoever sent it.
pub(crate) async fn session_of(app: &OpenShop, session_token: &str, path: &str) -> Result<ShopSession, &'static str> {
    let Some(audience) = read_jwt_audience(session_token) else {
        return Err("Unauthorized: missing token audience");
    };
    let verified = app.apps().by_api_key(&audience).and_then(|shopify_app| {
        let verified = shopify_app.oauth.verify_session_token(session_token)?;
        Ok((shopify_app.clone(), verified))
    });
    let (shopify_app, verified) = match verified {
        Ok(verified) => verified,
        Err(error) => {
            logger::warn_with(
                "[openshop] Session token refused",
                json!({ "reason": error.to_string(), "path": path }),
            );
            return Err("Unauthorized: invalid session token");
        }
    };

    // Checkout and customer account extensions get tokens signed with the same secret,
    // for a customer or an anonymous buyer. The Admin API is for staff sessions only.
    let staff = verified.user_id().unwrap_or_default().to_string();
    if !is_staff_subject(&staff) {
        return Err("Unauthorized: session token was not issued to a staff user");
    }

    let shop = verified.shop().to_string();
    report::describe(|request| {
        request.shop(&shop, &shopify_app.handle);
    });
    // Installation is best-effort: a failed token exchange must not block the request.
    let _ = ensure_installation(app, &shopify_app, &shop, &verified).await;

    Ok(ShopSession {
        shop,
        shopify_app: shopify_app.handle,
        actor: AdminActor {
            id: staff,
            session_id: verified.session_id().unwrap_or_default().to_string(),
        },
        locale: None,
    })
}

/// Gives the shop an offline access token when it has none yet, by the
/// token exchange. When Shopify refuses it, or it cannot run, Shopify still
/// vouched for the shop with the session token: a development store of the
/// organization that owns the app gets a token with the client credentials
/// grant. A token this process obtained with the grant, at a launch for
/// example, is replaced by the exchange at the first session after it, and
/// before it expires.
///
/// One request at a time runs the exchange of a shop, for five seconds at
/// most; the others wait for it and use its token. A failed exchange is not
/// tried again for thirty seconds.
pub(crate) async fn ensure_installation(
    app: &OpenShop,
    shopify_app: &ResolvedShopifyApp,
    shop: &str,
    session: &SessionToken,
) -> anyhow::Result<()> {
    if shopify_app.api_key.is_empty() || shopify_app.api_secret.trim().is_empty() {
        return Ok(());
    }
    let existing = offline::stored(app, &shopify_app.handle, shop).await?;
    if let Some(token) = existing
        .as_ref()
        .filter(|row| !row.uninstalled)
        .and_then(|row| row.token.as_ref())
    {
        let credentials = app.client_credentials();
        let exchange = if token.refresh_token.is_some() {
            !token.can_refresh()
        } else {
            token.expires_within(std::time::Duration::from_secs(5 * 60))
                || credentials.exchange_due(&shopify_app.handle, shop, &token.access_token)
        };
        if !exchange {
            return Ok(());
        }
    }

    match exchange_once(app, shopify_app, shop, session, existing.as_ref()).await {
        Ok(Exchange::Done) => return Ok(()),
        // Shopify does not answer: the grant would wait for it as well.
        Ok(Exchange::TimedOut) => return Ok(()),
        Ok(Exchange::Failed) | Err(_) => {}
    }
    let Some(grant) = Grant::vouched(&shopify_app.handle, shop) else {
        return Ok(());
    };
    let credentials = app.client_credentials();
    match credentials.grant(app, &shopify_app.handle, shop, &grant).await {
        // The exchange was just refused: the next session does not try it again for this token.
        Ok(Some(token)) => {
            credentials.exchange_due(&shopify_app.handle, shop, &token);
        }
        Ok(None) => {}
        Err(error) => logger::warn(format!("{error:#}")),
    }
    Ok(())
}

/// How the exchange of a request ended.
enum Exchange {
    /// Shopify gave a token that is stored, or another request stored one
    /// while this one waited for its turn.
    Done,
    /// No token: refused, failed, or held back by an earlier failure.
    Failed,
    /// Shopify did not answer in time.
    TimedOut,
}

/// The exchange of the shop, once for the requests that arrive together.
/// `seen` is the token the row held when the request looked.
async fn exchange_once(
    app: &OpenShop,
    shopify_app: &ResolvedShopifyApp,
    shop: &str,
    session: &SessionToken,
    seen: Option<&Stored>,
) -> anyhow::Result<Exchange> {
    let exchanges = &app.client_credentials().exchanges;
    if exchanges.held_back(&shopify_app.handle, shop) {
        return Ok(Exchange::Failed);
    }
    let _turn = exchanges.turn(&shopify_app.handle, shop).await;
    // What the request that had the turn did is what this one needs.
    if exchanges.held_back(&shopify_app.handle, shop) {
        return Ok(Exchange::Failed);
    }
    let mut tx = offline::installation_turn(app.db(), &shopify_app.handle, shop).await?;
    let current = offline::load(&mut *tx, app.crypto(), &shopify_app.handle, shop).await?;
    if current.as_ref() != seen {
        return Ok(Exchange::Done);
    }
    app.crypto().can_encrypt()?;
    // Shopify can retire the previous pair as soon as the exchange succeeds.
    let outcome = tokio::spawn(exchange_and_store(
        app.clone(),
        shopify_app.clone(),
        shop.to_string(),
        session.clone(),
        tx,
    ))
    .await??;
    if !matches!(outcome, Exchange::Done) {
        exchanges.hold_back(&shopify_app.handle, shop);
    }
    Ok(outcome)
}

async fn exchange_and_store(
    app: OpenShop,
    shopify_app: ResolvedShopifyApp,
    shop: String,
    session: SessionToken,
    mut tx: Transaction<'static, Postgres>,
) -> anyhow::Result<Exchange> {
    let exchanged = tokio::time::timeout(
        TIMEOUT,
        shopify_app
            .oauth
            .exchange_session_token(&session, RequestedToken::ExpiringOffline),
    )
    .await;
    match exchanged {
        Ok(Ok(token)) => {
            match offline::install(&mut tx, app.crypto(), &shopify_app.handle, &shop, &token, false).await {
                Ok(()) => {
                    tx.commit().await?;
                    app.client_credentials().forget(&shopify_app.handle, &shop);
                    logger::info(format!("[openshop] Token exchange successful for {shop}"));
                    Ok(Exchange::Done)
                }
                Err(error) => {
                    logger::warn(format!("{error:#}"));
                    Ok(Exchange::Failed)
                }
            }
        }
        Ok(Err(shopify_api::Error::Auth { .. })) => Ok(Exchange::Failed),
        Ok(Err(error)) => {
            logger::warn(format!("{error:#}"));
            Ok(Exchange::Failed)
        }
        Err(_) => {
            logger::warn(format!(
                "[openshop] The token exchange of app \"{}\" for {shop} timed out after {} s",
                shopify_app.handle,
                TIMEOUT.as_secs()
            ));
            Ok(Exchange::TimedOut)
        }
    }
}

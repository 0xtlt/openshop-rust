//! What the process remembers of the token exchange of the session token.
//!
//! A shop without an access token asks Shopify for one in the middleware of
//! `/api`, before the request is served. So that a shop that cannot get one
//! does not make every request wait for Shopify:
//!
//! - one request at a time asks for an app and shop: the others wait for its
//!   turn, then use the token it stored, or fall back at once when it failed.
//!   The turn of a shop never waits for the turn of another.
//! - a failure (a refusal, an error, a timeout) holds back the next requests
//!   of the app and shop for [`HOLD_BACK`].
//! - Shopify is asked for [`TIMEOUT`] at most.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;

use super::{AppShop, app_shop};
use crate::locked;

/// How long a request of a token, by the token exchange or by the client
/// credentials grant, is waited for, whatever the transport allows: the
/// request of an admin page may wait for it, and the requests of the shop for
/// their turn.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(5);

/// How long a failure that may pass holds back another request of a token
/// for the same app and shop.
pub(crate) const HOLD_BACK: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(crate) struct TokenExchanges {
    /// Until when each app and shop that failed is held back.
    held: StdMutex<HashMap<AppShop, Instant>>,
}

/// The lock of a shop is dropped once nobody holds or waits for it.
#[derive(Clone, Default)]
pub(crate) struct ShopTurns(Arc<StdMutex<ShopLocks>>);

type ShopLocks = HashMap<AppShop, Arc<Mutex<()>>>;

/// The turn of an app and shop; given up when dropped. It
/// exists from the moment the turn is asked for, so that a request cancelled
/// while it waits still cleans up after itself.
pub(crate) struct Turn {
    turns: ShopTurns,
    key: AppShop,
    lock: Option<Arc<Mutex<()>>>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl TokenExchanges {
    /// Whether a failure still holds back the exchange of this app and shop.
    pub fn held_back(&self, shopify_app: &str, shop: &str) -> bool {
        locked(&self.held)
            .get(&app_shop(shopify_app, shop))
            .is_some_and(|held_until| Instant::now() < *held_until)
    }

    /// Remembers that the exchange of this app and shop failed. What no
    /// longer holds anything back is forgotten.
    pub fn hold_back(&self, shopify_app: &str, shop: &str) {
        let now = Instant::now();
        let mut held = locked(&self.held);
        held.retain(|_, held_until| now < *held_until);
        held.insert(app_shop(shopify_app, shop), now + HOLD_BACK);
    }
}

impl ShopTurns {
    /// Waits for the turn of this app and shop.
    pub async fn turn(&self, shopify_app: &str, shop: &str) -> Turn {
        let key = app_shop(shopify_app, shop);
        let lock = locked(&self.0).entry(key.clone()).or_default().clone();
        let mut turn = Turn {
            turns: self.clone(),
            key,
            lock: Some(lock.clone()),
            guard: None,
        };
        turn.guard = Some(lock.lock_owned().await);
        turn
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut turns = locked(&self.turns.0);
        drop(self.lock.take());
        if turns.get(&self.key).is_some_and(|lock| Arc::strong_count(lock) == 1) {
            turns.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_turn_is_forgotten_once_nobody_waits_for_it() {
        let turns = ShopTurns::default();
        let first = turns.turn("default", "a.myshopify.com").await;
        let other = turns.turn("default", "b.myshopify.com").await;
        assert_eq!(locked(&turns.0).len(), 2);
        drop(other);
        assert_eq!(locked(&turns.0).len(), 1);
        drop(first);
        assert!(locked(&turns.0).is_empty());
    }

    #[tokio::test]
    async fn a_turn_waits_for_the_turn_of_the_same_shop_only() {
        let turns = ShopTurns::default();
        let first = turns.turn("default", "a.myshopify.com").await;
        // Another shop is served at once.
        drop(turns.turn("default", "b.myshopify.com").await);

        let waiting = tokio::spawn({
            let turns = turns.clone();
            async move { drop(turns.turn("default", "a.myshopify.com").await) }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        drop(first);
        waiting.await.unwrap();
        assert!(locked(&turns.0).is_empty());
    }

    #[tokio::test]
    async fn a_request_cancelled_while_it_waits_leaves_nothing_behind() {
        let turns = ShopTurns::default();
        let first = turns.turn("default", "a.myshopify.com").await;
        let waiting = tokio::spawn({
            let turns = turns.clone();
            async move { drop(turns.turn("default", "a.myshopify.com").await) }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The holder lets go, and the last waiter is cancelled before it runs.
        drop(first);
        waiting.abort();
        let _ = waiting.await;
        assert!(locked(&turns.0).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_holds_back_for_thirty_seconds_then_is_forgotten() {
        let exchanges = TokenExchanges::default();
        assert!(!exchanges.held_back("default", "a.myshopify.com"));
        exchanges.hold_back("default", "a.myshopify.com");
        assert!(exchanges.held_back("default", "a.myshopify.com"));
        assert!(!exchanges.held_back("default", "b.myshopify.com"));
        assert!(!exchanges.held_back("other", "a.myshopify.com"));

        tokio::time::advance(HOLD_BACK + Duration::from_secs(1)).await;
        assert!(!exchanges.held_back("default", "a.myshopify.com"));
        exchanges.hold_back("default", "b.myshopify.com");
        assert_eq!(locked(&exchanges.held).len(), 1);
    }
}

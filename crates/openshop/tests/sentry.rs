//! What the framework reports to Sentry: runs that fail, handlers that fail
//! and panics, each with the scope of the unit of work it happened in.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use openshop::Cron;
use openshop::admin::PageRequest;
use openshop::builder::{AdminPage, Flow, InputSchema, Proxy, Route, Webhook};
use openshop::engine::{RunFlowOptions, Scheduler, Worker, run_flow};
use openshop::response;
use openshop::sentry::protocol::Event;
use openshop::sentry::{ClientOptions, Level};
use openshop::testing::{MockTransport, TestContext, TestOptions, sign_webhook_body};
use openshop::{
    AdminPublicError, DispatchOptions, FlowContext, InvalidInput, OpenShopConfig, RunOutcome, SentryConfig, Uuid,
    WorkerConfig, bail, graphql, json,
};

const FLOW: &str = "syncOrders";
const DSN: &str = "https://public@sentry.invalid/42";

/// Runs a test with the Sentry client an application starts, which here
/// keeps what is reported instead of sending it. The client is bound to the
/// thread of the test, where its server and its runs execute too: what they
/// report is what comes back.
fn captured<F: Future<Output = ()>>(test: F) -> Vec<Event<'static>> {
    captured_with(SentryConfig::new(DSN.to_string()).client_options(false), test)
}

fn captured_with<F: Future<Output = ()>>(options: ClientOptions, test: F) -> Vec<Event<'static>> {
    openshop::sentry::test::with_captured_events_options(
        || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(test)
        },
        options,
    )
}

async fn context(config: OpenShopConfig) -> TestContext {
    TestContext::with_options(config, TestOptions::installed())
        .await
        .expect("test context")
}

fn flow_app(flow: Flow) -> OpenShopConfig {
    OpenShopConfig::builder().flow(flow).build().unwrap()
}

/// The message of the error an event reports: the outermost one comes last.
fn message<'a>(event: &'a Event<'static>) -> &'a str {
    event
        .exception
        .last()
        .and_then(|exception| exception.value.as_deref())
        .unwrap_or_default()
}

fn tag<'a>(event: &'a Event<'static>, key: &str) -> Option<&'a str> {
    event.tags.get(key).map(String::as_str)
}

fn trail<'a>(event: &'a Event<'static>) -> Vec<&'a str> {
    event
        .breadcrumbs
        .iter()
        .filter_map(|breadcrumb| breadcrumb.message.as_deref())
        .collect()
}

fn the_only(mut events: Vec<Event<'static>>) -> Event<'static> {
    assert_eq!(events.len(), 1, "{events:#?}");
    events.remove(0)
}

#[test]
fn the_setting_takes_a_dsn_and_is_off_without_one() {
    let sentry = |config: OpenShopConfig| config.sentry.is_some();
    let builder = OpenShopConfig::builder;

    assert!(!sentry(builder().build().unwrap()));
    assert!(!sentry(builder().sentry(None).build().unwrap()));
    assert!(!sentry(builder().sentry(Some("  ".to_string())).build().unwrap()));
    assert!(sentry(builder().sentry(DSN).build().unwrap()));
    assert!(sentry(builder().sentry(Some(DSN.to_string())).build().unwrap()));
    let named = SentryConfig::new(DSN.to_string())
        .environment("staging")
        .release("1.2.3")
        .configure(|options| options.sample_rate(0.5));
    assert!(sentry(builder().sentry(named).build().unwrap()));

    // A DSN that is not one stops the application where its configuration is built.
    let error = builder().sentry("not a dsn").build().err().unwrap().to_string();
    assert!(
        error.starts_with("[openshop] Invalid config: sentry.dsn is not a valid DSN"),
        "{error}"
    );
    // The setting given last is the one that counts, and the one that is checked.
    assert!(sentry(builder().sentry("not a dsn").sentry(DSN).build().unwrap()));
    assert!(!sentry(builder().sentry("not a dsn").sentry(None).build().unwrap()));
    assert!(!sentry(builder().sentry(DSN).sentry(None).build().unwrap()));
    assert!(builder().sentry(DSN).sentry("not a dsn").build().is_err());
}

#[test]
fn a_failed_run_is_reported_with_its_flow_its_shop_and_its_log_lines() {
    let mut run_id = None;
    let events = captured(async {
        let flow = Flow::new(FLOW, |ctx: FlowContext| async move {
            ctx.logger
                .info_with("Fetching orders", json!({ "email": "buyer@example.com" }));
            ctx.step.run("push", || async { Ok(()) }).await?;
            bail!("the warehouse refused the orders")
        });
        let ctx = context(flow_app(flow)).await;
        let queued = ctx
            .app
            .dispatch_flow(DispatchOptions::new(FLOW, &ctx.shop))
            .await
            .unwrap();
        run_id = Some(queued.run_id);

        // Attempts are numbered from 1; the retry policy allows three.
        for (attempt, will_retry) in [(1, true), (2, true), (3, false)] {
            sqlx::query("UPDATE flow_runs SET status = 'running', attempts = $2 WHERE id = $1")
                .bind(queued.run_id)
                .bind(attempt)
                .execute(&ctx.db)
                .await
                .unwrap();
            let outcome = run_flow(&ctx.app, RunFlowOptions::new(queued.run_id, FLOW, &ctx.shop))
                .await
                .unwrap();
            assert!(
                matches!(outcome, RunOutcome::Failed { will_retry: retried, .. } if retried == will_retry),
                "{outcome:?}"
            );
        }
        ctx.shutdown().await.unwrap();
    });

    assert_eq!(events.len(), 3, "{events:#?}");
    for (index, event) in events.iter().enumerate() {
        let last = index == 2;
        assert_eq!(message(event), "the warehouse refused the orders");
        // An attempt that will be made again is a warning, the last one an error.
        assert_eq!(event.level, if last { Level::Error } else { Level::Warning });
        assert_eq!(tag(event, "will_retry"), Some(if last { "false" } else { "true" }));
        assert_eq!(tag(event, "attempt"), Some((index + 1).to_string().as_str()));
        assert_eq!(event.transaction.as_deref(), Some("flow syncOrders"));
        assert_eq!(tag(event, "flow"), Some(FLOW));
        assert_eq!(tag(event, "shop"), Some("test.myshopify.com"));
        assert_eq!(tag(event, "shopify_app"), Some("default"));
        assert_eq!(tag(event, "run_id"), run_id.map(|id| id.to_string()).as_deref());
        // The shop is the user of the event: an issue counts the shops it reaches.
        let user = event.user.as_ref().and_then(|user| user.id.as_deref());
        assert_eq!(user, Some("test.myshopify.com"));

        // The lines of this attempt, and not the ones of the attempts before.
        let trail = trail(event);
        assert_eq!(trail[0], "Flow \"syncOrders\" started");
        assert!(trail.contains(&"Fetching orders"), "{trail:?}");
        assert!(trail.iter().any(|line| line.starts_with("Step \"push\"")), "{trail:?}");
        assert_eq!(trail.iter().filter(|line| **line == "Fetching orders").count(), 1);
        // A line is left without its payload.
        assert!(!format!("{event:?}").contains("buyer@example.com"));
    }
}

#[test]
fn a_run_that_does_not_fail_reports_nothing() {
    let events = captured(async {
        let config = OpenShopConfig::builder()
            .flow(Flow::new("completes", |_ctx: FlowContext| async { Ok(()) }))
            .flow(Flow::new("sleeps", |ctx: FlowContext| async move {
                ctx.step.sleep("wait", std::time::Duration::from_secs(3600)).await
            }))
            .flow(Flow::new("cancels", |ctx: FlowContext| async move {
                ctx.signal.cancel();
                ctx.step.run("after", || async { Ok(()) }).await
            }))
            .flow(Flow::new("reads-the-shop", |ctx: FlowContext| async move {
                ctx.shopify.execute(graphql!("query Shop { shop { id } }")).await?;
                Ok(())
            }))
            .build()
            .unwrap();
        let ctx = context(config).await;

        assert_eq!(
            ctx.run_flow("completes", json!({})).await.unwrap(),
            RunOutcome::Completed
        );
        let slept = ctx.run_flow("sleeps", json!({})).await.unwrap();
        assert!(matches!(slept, RunOutcome::Sleeping { .. }), "{slept:?}");
        assert_eq!(ctx.run_flow("cancels", json!({})).await.unwrap(), RunOutcome::Canceled);
        // A shop Shopify no longer serves: a warning in the logs, not an event.
        for status in [404, 402, 401] {
            ctx.shopify
                .respond("Shop", MockTransport::json(status, json!({ "errors": "Not Found" })));
            assert_eq!(
                ctx.run_flow("reads-the-shop", json!({})).await.unwrap(),
                RunOutcome::ShopUnavailable { status }
            );
        }
        ctx.shutdown().await.unwrap();
    });

    assert!(events.is_empty(), "{events:#?}");
}

#[test]
fn a_panic_is_reported_once_where_it_happened() {
    let events = captured(async {
        let flow = Flow::new(FLOW, |_ctx: FlowContext| async move {
            if true {
                panic!("the flow gave up");
            }
            Ok(())
        });
        let ctx = context(flow_app(flow)).await;

        let outcome = ctx.run_flow(FLOW, json!({})).await.unwrap();
        assert_eq!(
            outcome,
            RunOutcome::Failed {
                error: "Flow panicked: the flow gave up".to_string(),
                will_retry: false,
            }
        );
        ctx.shutdown().await.unwrap();
    });

    // The panic hook reports the panic, in the scope of the run: the failure
    // the run is recorded with is not a second event.
    let event = the_only(events);
    assert_eq!(message(&event), "the flow gave up");
    let mechanism = event
        .exception
        .last()
        .and_then(|exception| exception.mechanism.as_ref());
    assert_eq!(mechanism.map(|mechanism| mechanism.ty.as_str()), Some("panic"));
    assert_eq!(event.level, Level::Fatal);
    assert_eq!(tag(&event, "flow"), Some(FLOW));
    assert_eq!(tag(&event, "attempt"), Some("1"));
    assert_eq!(tag(&event, "will_retry"), Some("false"));
    assert_eq!(event.transaction.as_deref(), Some("flow syncOrders"));
}

#[test]
fn the_panic_of_an_attempt_that_will_be_made_again_is_a_warning() {
    let events = captured(async {
        let flow = Flow::new(FLOW, |ctx: FlowContext| async move {
            ctx.logger.info("About to give up");
            if !ctx.shop.is_empty() {
                panic!("the flow gave up");
            }
            Ok(())
        });
        let ctx = context(flow_app(flow)).await;
        let queued = ctx
            .app
            .dispatch_flow(DispatchOptions::new(FLOW, &ctx.shop))
            .await
            .unwrap();
        for attempt in 1..=3 {
            sqlx::query("UPDATE flow_runs SET status = 'running', attempts = $2 WHERE id = $1")
                .bind(queued.run_id)
                .bind(attempt)
                .execute(&ctx.db)
                .await
                .unwrap();
            run_flow(&ctx.app, RunFlowOptions::new(queued.run_id, FLOW, &ctx.shop))
                .await
                .unwrap();
        }
        ctx.shutdown().await.unwrap();
    });

    // One event per attempt: the panic itself, with what the attempt knew
    // once it had failed.
    assert_eq!(events.len(), 3, "{events:#?}");
    for (index, event) in events.iter().enumerate() {
        let last = index == 2;
        assert_eq!(message(event), "the flow gave up");
        let exception = event.exception.last().unwrap();
        assert_eq!(
            exception.mechanism.as_ref().map(|mechanism| mechanism.ty.as_str()),
            Some("panic")
        );
        assert!(exception.stacktrace.is_some());
        assert_eq!(event.level, if last { Level::Fatal } else { Level::Warning });
        assert_eq!(tag(event, "will_retry"), Some(if last { "false" } else { "true" }));
        assert_eq!(tag(event, "attempt"), Some((index + 1).to_string().as_str()));
        assert!(trail(event).contains(&"About to give up"));
    }
}

#[test]
fn a_panic_a_flow_catches_itself_is_still_reported() {
    let events = captured(async {
        let flow = Flow::new(FLOW, |_ctx: FlowContext| async move {
            let caught = std::panic::catch_unwind(|| panic!("a parser gave up"));
            assert!(caught.is_err());
            Ok(())
        });
        let ctx = context(flow_app(flow)).await;
        assert_eq!(ctx.run_flow(FLOW, json!({})).await.unwrap(), RunOutcome::Completed);
        ctx.shutdown().await.unwrap();
    });

    // Nothing failed for it to be the failure of: it is reported on its own.
    let event = the_only(events);
    assert_eq!(message(&event), "a parser gave up");
    assert_eq!(event.level, Level::Fatal);
    assert_eq!(tag(&event, "flow"), Some(FLOW));
}

#[test]
fn a_run_that_cannot_be_made_is_reported() {
    let events = captured(async {
        let ctx = context(OpenShopConfig::builder().build().unwrap()).await;
        let error = run_flow(&ctx.app, RunFlowOptions::new(Uuid::new_v4(), "missing", &ctx.shop))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("missing"), "{error}");
        ctx.shutdown().await.unwrap();
    });

    let event = the_only(events);
    assert_eq!(tag(&event, "flow"), Some("missing"));
    assert_eq!(event.level, Level::Error);
}

#[test]
fn a_run_the_worker_fails_without_an_attempt_is_reported() {
    let mut runs = Vec::new();
    let events = captured(async {
        let ctx = context(flow_app(Flow::new(FLOW, |_ctx: FlowContext| async { Ok(()) }))).await;
        // A run past its deadline, and one whose worker died with its last attempt.
        let expired = ctx.dispatch_flow(FLOW, json!({})).await.unwrap();
        sqlx::query("UPDATE flow_runs SET deadline_at = now() - interval '1 hour' WHERE id = $1")
            .bind(expired)
            .execute(&ctx.db)
            .await
            .unwrap();
        let (abandoned,): (Uuid,) = sqlx::query_as(
            "INSERT INTO flow_runs (shop, flow_name, status, attempts, worker_id, available_at) \
             VALUES ($1, $2, 'running', 1, 'gone', now() - interval '1 minute') RETURNING id",
        )
        .bind(&ctx.shop)
        .bind(FLOW)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        runs = vec![expired, abandoned];

        let worker = Worker::new(
            ctx.app.clone(),
            WorkerConfig::new().poll_interval(Duration::from_millis(20)),
        );
        worker.start().await;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (failed,): (i64,) = sqlx::query_as("SELECT count(*) FROM flow_runs WHERE status = 'failed'")
                .fetch_one(&ctx.db)
                .await
                .unwrap();
            if failed == 2 {
                break;
            }
            assert!(Instant::now() < deadline, "the worker failed {failed} run(s) of 2");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        worker.stop().await;
        ctx.shutdown().await.unwrap();
    });

    assert_eq!(events.len(), 2, "{events:#?}");
    let reported = |run_id: Uuid| {
        let run_id = run_id.to_string();
        events
            .iter()
            .find(|event| tag(event, "run_id") == Some(run_id.as_str()))
            .expect("an event for the run")
    };
    let expired = reported(runs[0]);
    assert_eq!(message(expired), "Flow timed out — exceeded maximum allowed duration");
    assert_eq!(tag(expired, "flow"), Some(FLOW));
    assert_eq!(tag(expired, "shop"), Some("test.myshopify.com"));
    let abandoned = reported(runs[1]);
    assert_eq!(
        message(abandoned),
        "Run abandoned: its worker stopped after 1 attempts without recording an outcome"
    );
    assert_eq!(abandoned.transaction.as_deref(), Some(format!("flow {FLOW}").as_str()));
}

#[test]
fn a_route_that_fails_is_reported_by_its_pattern() {
    let events = captured(async {
        let config = OpenShopConfig::builder()
            .route(
                "/callbacks/:token",
                Route::public().get(|ctx| async move {
                    match ctx.params["token"].as_str() {
                        "refused" => bail!(InvalidInput("the token is not known".to_string())),
                        "fine" => Ok(response::json(json!({ "ok": true }))),
                        _ => bail!("the carrier is down"),
                    }
                }),
            )
            .build()
            .unwrap();
        let ctx = context(config).await;
        let status = async |token: &str| {
            let url = ctx.url_for(&format!("/routes/callbacks/{token}"));
            ctx.http.get(url).send().await.unwrap().status().as_u16()
        };

        assert_eq!(status("fine").await, 200);
        // An input the handler refuses is an answer, not a failure.
        assert_eq!(status("refused").await, 422);
        assert_eq!(status("s3cr3t-token").await, 500);
        ctx.shutdown().await.unwrap();
    });

    let event = the_only(events);
    assert_eq!(message(&event), "the carrier is down");
    assert_eq!(event.level, Level::Error);
    assert_eq!(tag(&event, "route"), Some("GET /callbacks/:token"));
    assert_eq!(event.transaction.as_deref(), Some("route GET /callbacks/:token"));
    // The path of the request, which can carry a secret, is not sent.
    assert!(!format!("{event:?}").contains("s3cr3t-token"));
}

#[test]
fn each_request_has_a_scope_of_its_own() {
    let events = captured(async {
        let config = OpenShopConfig::builder()
            .webhook(
                "orders/create",
                Webhook::new(|_ctx| async { bail!("the order could not be read") }),
            )
            .proxy(
                "/reviews",
                Proxy::default().get(|_ctx| async { bail!("the reviews are gone") }),
            )
            .route("/ping", Route::public().get(|_ctx| async { bail!("no answer") }))
            .build()
            .unwrap();
        let ctx = context(config).await;

        let body = r#"{"id":1}"#;
        let delivered = ctx
            .http
            .post(ctx.url_for("/webhooks"))
            .header("content-type", "application/json")
            .header("x-shopify-hmac-sha256", sign_webhook_body(body, &ctx.secret))
            .header("x-shopify-topic", "orders/create")
            .header("x-shopify-shop-domain", "sender.myshopify.com")
            .body(body)
            .send()
            .await
            .unwrap();
        // Shopify is answered `200` whatever the handler did.
        assert_eq!(delivered.status(), 200);
        assert_eq!(ctx.proxy().get("/reviews").send().await.unwrap().status, 500);
        let pinged = ctx.http.get(ctx.url_for("/routes/ping")).send().await.unwrap();
        assert_eq!(pinged.status(), 500);
        ctx.shutdown().await.unwrap();
    });

    assert_eq!(events.len(), 3, "{events:#?}");
    let [webhook, proxy, route] = &events[..] else {
        unreachable!()
    };

    assert_eq!(message(webhook), "the order could not be read");
    assert_eq!(webhook.transaction.as_deref(), Some("webhook orders/create"));
    assert_eq!(tag(webhook, "webhook"), Some("orders/create"));
    assert_eq!(tag(webhook, "shop"), Some("sender.myshopify.com"));

    assert_eq!(message(proxy), "the reviews are gone");
    assert_eq!(proxy.transaction.as_deref(), Some("proxy GET /reviews"));
    assert_eq!(tag(proxy, "proxy"), Some("GET /reviews"));
    assert_eq!(tag(proxy, "shop"), Some("test.myshopify.com"));
    assert_eq!(tag(proxy, "webhook"), None);

    // The requests before left nothing on the one after.
    assert_eq!(message(route), "no answer");
    assert_eq!(tag(route, "route"), Some("GET /ping"));
    assert_eq!(tag(route, "shop"), None);
    assert_eq!(tag(route, "webhook"), None);
    assert_eq!(tag(route, "proxy"), None);
    assert!(route.user.is_none());
}

#[test]
fn an_admin_page_or_form_that_fails_is_reported_with_its_shop() {
    let events = captured(async {
        let refused = || AdminPublicError::new("NOT_READY", "Come back later").status(409);
        // A view whose loader fails (`?refused`: with an error written for the
        // merchant), and an action that fails, and one that refuses.
        let page = AdminPage::new("/reviews")
            .action("save", InputSchema::any(), |_ctx, _input| async {
                bail!("the reviews could not be saved")
            })
            .action("hold", InputSchema::any(), move |_ctx, _input| async move {
                bail!(refused())
            })
            .view(move |request: PageRequest| async move {
                let refuses = request.query == "refused";
                let reviews: Vec<String> = request
                    .load(|_ctx| async move {
                        if refuses {
                            bail!(refused());
                        }
                        bail!("the reviews table is locked")
                    })
                    .await?;
                Ok(maud::html! { s-page { (reviews.join(", ")) } })
            });
        let ctx = context(OpenShopConfig::builder().admin_page(page).build().unwrap()).await;
        let status = async |request: reqwest::RequestBuilder| request.send().await.unwrap().status().as_u16();

        // An error written for the merchant is an answer, not a failure.
        assert_eq!(status(ctx.page("/reviews?refused")).await, 409);
        assert_eq!(status(ctx.submit("/reviews", &[("_action", "hold")])).await, 409);
        assert_eq!(status(ctx.page("/reviews")).await, 500);
        assert_eq!(status(ctx.submit("/reviews", &[("_action", "save")])).await, 500);
        ctx.shutdown().await.unwrap();
    });

    assert_eq!(events.len(), 2, "{events:#?}");
    let [page, form] = &events[..] else { unreachable!() };
    assert_eq!(message(page), "the reviews table is locked");
    assert_eq!(message(form), "the reviews could not be saved");
    // Named after the page, and the action of the form; found by the id of the request.
    assert_eq!(page.transaction.as_deref(), Some("admin /reviews view"));
    assert_eq!(form.transaction.as_deref(), Some("admin /reviews save"));
    assert_eq!(tag(form, "admin"), Some("/reviews save"));
    for event in [page, form] {
        assert_eq!(tag(event, "shop"), Some("test.myshopify.com"));
        assert_eq!(tag(event, "shopify_app"), Some("default"));
        let user = event.user.as_ref().and_then(|user| user.id.as_deref());
        assert_eq!(user, Some("test.myshopify.com"));
        let request_id = tag(event, "request_id").expect("the request id");
        assert!(Uuid::parse_str(request_id).is_ok(), "{request_id}");
    }
}

#[test]
fn a_request_the_admin_api_cannot_answer_is_reported_by_its_route() {
    let run_id = Uuid::new_v4();
    let events = captured(async {
        let ctx = context(OpenShopConfig::builder().build().unwrap()).await;
        sqlx::query("DROP TABLE flow_runs CASCADE")
            .execute(&ctx.db)
            .await
            .unwrap();

        for path in ["/api/runs".to_string(), format!("/api/runs/{run_id}")] {
            let response = ctx.get(&path).send().await.unwrap();
            assert_eq!(response.status(), 500, "{path}");
        }
        // A path no route matches has no name, and fails nothing here.
        assert_eq!(ctx.get("/api/nothing/here").send().await.unwrap().status(), 404);
        ctx.shutdown().await.unwrap();
    });

    assert_eq!(events.len(), 2, "{events:#?}");
    assert!(message(&events[0]).contains("flow_runs"), "{}", message(&events[0]));
    assert_eq!(events[0].transaction.as_deref(), Some("GET /api/runs"));
    assert_eq!(tag(&events[0], "shop"), Some("test.myshopify.com"));
    // The route as it is declared: the identifier in the path is not sent.
    assert_eq!(events[1].transaction.as_deref(), Some("GET /api/runs/{id}"));
    assert!(!format!("{:?}", events[1]).contains(&run_id.to_string()));
}

#[test]
fn a_handler_that_panics_is_reported_once_where_it_happened() {
    let events = captured(async {
        let config = OpenShopConfig::builder()
            .route(
                "/ping",
                Route::public().get(|ctx| async move {
                    if ctx.params.is_empty() {
                        panic!("the route gave up");
                    }
                    Ok(response::json(json!({})))
                }),
            )
            .build()
            .unwrap();
        let ctx = context(config).await;
        let pinged = ctx.http.get(ctx.url_for("/routes/ping")).send().await.unwrap();
        assert_eq!(pinged.status(), 500);
        ctx.shutdown().await.unwrap();
    });

    let event = the_only(events);
    assert_eq!(message(&event), "the route gave up");
    assert_eq!(event.level, Level::Fatal);
    assert_eq!(tag(&event, "route"), Some("GET /ping"));
}

#[test]
fn without_a_panic_hook_a_caught_panic_is_reported_as_the_failure_it_became() {
    // A client the application built itself, with no integration at all.
    let events = captured_with(ClientOptions::new(), async {
        let config = OpenShopConfig::builder()
            .flow(Flow::new(FLOW, |ctx: FlowContext| async move {
                if ctx.shop.is_empty() {
                    return Ok(());
                }
                panic!("the flow gave up")
            }))
            .webhook(
                "orders/create",
                Webhook::new(|ctx| async move {
                    if ctx.shop.is_empty() {
                        return Ok(());
                    }
                    panic!("the webhook gave up")
                }),
            )
            .build()
            .unwrap();
        let ctx = context(config).await;

        let outcome = ctx.run_flow(FLOW, json!({})).await.unwrap();
        assert!(matches!(outcome, RunOutcome::Failed { .. }), "{outcome:?}");
        let body = "{}";
        let delivered = ctx
            .http
            .post(ctx.url_for("/webhooks"))
            .header("x-shopify-hmac-sha256", sign_webhook_body(body, &ctx.secret))
            .header("x-shopify-topic", "orders/create")
            .header("x-shopify-shop-domain", "sender.myshopify.com")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(delivered.status(), 200);
        ctx.shutdown().await.unwrap();
    });

    assert_eq!(events.len(), 2, "{events:#?}");
    assert_eq!(message(&events[0]), "Flow panicked: the flow gave up");
    assert_eq!(events[0].level, Level::Error);
    assert_eq!(tag(&events[0], "flow"), Some(FLOW));
    assert_eq!(message(&events[1]), "handler panicked");
    assert_eq!(tag(&events[1], "webhook"), Some("orders/create"));
}

#[test]
fn a_cron_that_cannot_queue_its_runs_is_reported_once_per_firing() {
    // Counts the events as they are reported, for the test to wait on them.
    let reported = Arc::new(AtomicUsize::new(0));
    let counter = reported.clone();
    let options = SentryConfig::new(DSN.to_string())
        .configure(move |options| {
            options.before_send(move |event| {
                counter.fetch_add(1, Ordering::SeqCst);
                Some(event)
            })
        })
        .client_options(false);

    let events = captured_with(options, async {
        let config = OpenShopConfig::builder()
            .flow(Flow::new(FLOW, |_ctx: FlowContext| async { Ok(()) }))
            .flow(Flow::new("restock", |_ctx: FlowContext| async { Ok(()) }))
            .cron(Cron::new("* * * * * *", FLOW))
            .cron(Cron::new("* * * * * *", "restock").all_shops())
            .build()
            .unwrap();
        let ctx = context(config).await;
        // Three shops have the application, and no run can be queued.
        sqlx::raw_sql(
            "INSERT INTO installations (shop, access_token, scopes) VALUES \
               ('two.myshopify.com', 'token', 'read_orders'), ('three.myshopify.com', 'token', 'read_orders'); \
             DROP TABLE flow_runs CASCADE",
        )
        .execute(&ctx.db)
        .await
        .unwrap();

        let mut scheduler = Scheduler::start(&ctx.app).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while reported.load(Ordering::SeqCst) < 2 {
            assert!(Instant::now() < deadline, "the crons reported nothing");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        scheduler.stop();
        ctx.shutdown().await.unwrap();
    });

    let of = |cron: &str| {
        let events: Vec<_> = events.iter().filter(|event| tag(event, "cron") == Some(cron)).collect();
        assert!(!events.is_empty(), "nothing reported for {cron}");
        events
    };
    for event in of(FLOW) {
        assert!(message(event).contains("flow_runs"), "{}", message(event));
        assert_eq!(event.transaction.as_deref(), Some("cron syncOrders"));
        assert_eq!(tag(event, "shops_missed"), Some("1"));
        assert_eq!(tag(event, "shop"), Some("__global__"));
    }
    // One event for the three shops of a firing, which is nobody's in particular.
    for event in of("restock") {
        assert_eq!(tag(event, "shops_missed"), Some("3"));
        assert_eq!(tag(event, "shop"), None);
        assert!(event.user.is_none());
    }
}

#[test]
fn what_a_url_carries_of_secrets_is_not_sent() {
    let events = captured(async {
        let flow = Flow::new(FLOW, |ctx: FlowContext| async move {
            ctx.logger
                .info("Calling https://warehouse:hunter2@api.example.com/orders");
            bail!("error sending request for url (https://api.example.com/orders?api_key=SECRET)")
        });
        let ctx = context(flow_app(flow)).await;
        ctx.run_flow(FLOW, json!({})).await.unwrap();
        ctx.shutdown().await.unwrap();
    });

    let event = the_only(events);
    // What follows the `?` goes, up to the end of the word.
    assert_eq!(
        message(&event),
        "error sending request for url (https://api.example.com/orders?[redacted]"
    );
    let trail = trail(&event);
    assert!(
        trail.contains(&"Calling https://[redacted]@api.example.com/orders"),
        "{trail:?}"
    );
    let sent = format!("{event:?}");
    assert!(!sent.contains("SECRET") && !sent.contains("hunter2"), "{sent}");
}

#[test]
fn what_a_url_carries_of_secrets_is_not_sent_in_tags_extra_contexts_or_the_request() {
    use openshop::sentry::protocol::{Breadcrumb, Context, Map, Request};
    use std::collections::BTreeMap;

    let events = captured(async {
        openshop::sentry::configure_scope(|scope| {
            scope.set_tag("callback", "https://hook:hunter2@example.com/cb?token=SECRET");
            scope.set_extra(
                "calls",
                json!({ "last": "GET https://api.example.com/a?key=SECRET", "all": ["https://u:p@x.test/y"] }),
            );
            let mut context = Map::new();
            context.insert("url".into(), json!("https://api.example.com/orders?api_key=SECRET"));
            scope.set_context("upstream", Context::Other(context));
        });
        openshop::sentry::add_breadcrumb(Breadcrumb {
            message: Some("calling".into()),
            data: BTreeMap::from([("url".to_string(), json!("https://api.example.com/b?key=SECRET"))]),
            ..Default::default()
        });
        let request = Request {
            url: Some(
                "https://user:hunter2@shop.test/app/orders?session=SECRET"
                    .parse()
                    .unwrap(),
            ),
            method: Some("POST".into()),
            query_string: Some("session=SECRET".into()),
            cookies: Some("sid=SECRET".into()),
            data: Some("password=SECRET".into()),
            headers: BTreeMap::from([
                ("Authorization".to_string(), "Bearer SECRET".to_string()),
                ("X-Shopify-Access-Token".to_string(), "SECRET".to_string()),
                ("Referer".to_string(), "https://app.test/back?code=SECRET".to_string()),
                ("Accept".to_string(), "text/html".to_string()),
            ]),
            ..Default::default()
        };
        openshop::sentry::capture_event(Event {
            message: Some("failed".into()),
            request: Some(request),
            ..Default::default()
        });
    });

    let event = the_only(events);
    let sent = format!("{event:?}");
    assert!(
        !sent.contains("SECRET") && !sent.contains("hunter2") && !sent.contains("u:p@"),
        "{sent}"
    );

    // What is not a secret stays.
    assert_eq!(
        tag(&event, "callback"),
        Some("https://[redacted]@example.com/cb?[redacted]")
    );
    assert_eq!(event.extra["calls"]["all"], json!(["https://[redacted]@x.test/y"]));
    let request = event.request.expect("the request");
    assert_eq!(request.method.as_deref(), Some("POST"));
    assert_eq!(request.headers["Accept"], "text/html");
    assert_eq!(request.headers["Referer"], "https://app.test/back?[redacted]");
    assert_eq!(request.headers["Authorization"], "[redacted]");
    assert_eq!(request.cookies.as_deref(), Some("[redacted]"));
    assert_eq!(request.query_string.as_deref(), Some("[redacted]"));
    assert!(request.url.is_some_and(|url| url.path() == "/app/orders"));
}

#[test]
fn what_a_url_carries_of_secrets_is_not_sent_in_an_opentelemetry_context() {
    use openshop::sentry::protocol::{Context, Map, OtelContext};

    let events = captured(async {
        let mut attributes = Map::new();
        attributes.insert("url.full".into(), json!("https://api.example.com/a?token=SECRET"));
        attributes.insert("nested".into(), json!({ "list": ["https://u:hunter2@h.test/x"] }));
        let mut resource = Map::new();
        resource.insert("service.url".into(), json!("https://svc.test/y?key=SECRET"));
        let mut other = Map::new();
        other.insert("extra".into(), json!("https://z.test/?k=SECRET"));
        openshop::sentry::configure_scope(|scope| {
            scope.set_context(
                "otel",
                Context::Otel(Box::new(OtelContext {
                    attributes,
                    resource,
                    other,
                })),
            );
        });
        openshop::sentry::capture_message("failed", Level::Error);
    });

    let event = the_only(events);
    let sent = format!("{event:?}");
    assert!(!sent.contains("SECRET") && !sent.contains("hunter2"), "{sent}");
    let Some(Context::Otel(otel)) = event.contexts.get("otel") else {
        panic!("{sent}")
    };
    assert_eq!(otel.attributes["url.full"], "https://api.example.com/a?[redacted]");
}

#[test]
fn what_a_url_carries_of_secrets_is_not_sent_in_a_trace_context() {
    use openshop::sentry::protocol::{Context, TraceContext};

    let events = captured(async {
        openshop::sentry::configure_scope(|scope| {
            scope.set_context(
                "trace",
                Context::Trace(Box::new(TraceContext {
                    op: Some("GET https://a.test/x?token=SECRET".into()),
                    origin: Some("https://u:hunter2@o.test/y".into()),
                    description: Some("https://d.test/z?k=SECRET".into()),
                    ..Default::default()
                })),
            );
        });
        openshop::sentry::capture_message("failed", Level::Error);
    });

    let sent = format!("{:?}", the_only(events));
    assert!(!sent.contains("SECRET") && !sent.contains("hunter2"), "{sent}");
}

#[test]
fn what_a_loader_or_a_checker_fails_with_is_reported_without_its_secrets() {
    use openshop::builder::Provider;
    const SECRET: &str = "vault-secret-4242";
    static DROPS: AtomicUsize = AtomicUsize::new(0);

    fn fail(panics: bool) -> openshop::Result<()> {
        if panics {
            panic!("token={SECRET}");
        }
        Err(openshop::anyhow!("GET https://vault.test failed with {SECRET}").context(format!("token={SECRET}")))
    }

    let events = captured(async {
        let mut config = OpenShopConfig::builder();
        for (name, panics) in [("failing", false), ("panicking", true)] {
            let loading = Provider::new(format!("{name}Loader"))
                .loader(move |_| async move {
                    // Wherever in the future, and on whichever poll.
                    tokio::task::yield_now().await;
                    fail(panics).map(|()| Default::default())
                })
                .checker(|_| async { Ok(true) })
                .method("ping", |_, _| async { Ok(json!(null)) });
            // Not even a future yet.
            let checking = Provider::new(format!("{name}Checker")).checker(move |_| {
                let failed = fail(panics);
                async move { failed.map(|()| true) }
            });
            config = config.provider(loading).provider(checking);
        }
        // Given up, and panics while it is dropped.
        struct Bomb;
        impl Drop for Bomb {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::SeqCst);
                panic!("token={SECRET}");
            }
        }
        config = config.provider(
            Provider::new("bomb")
                .loader(|_| async {
                    let _bomb = Bomb;
                    std::future::pending().await
                })
                .checker(|_| async { Ok(true) })
                .method("ping", |_, _| async { Ok(json!(null)) }),
        );
        let flow = Flow::new(FLOW, |ctx: FlowContext| async move {
            let provider = ctx.input["provider"].as_str().unwrap().to_string();
            ctx.connectors.call(&provider, "ping", ()).await.map(|_| ())
        })
        .concurrency(openshop::Concurrency::Allow);
        let ctx = context(config.flow(flow).build().unwrap()).await;
        for provider in ["failingLoader", "panickingLoader"] {
            // With the providers of the application, not fakes.
            let run = ctx.dispatch_flow(FLOW, json!({ "provider": provider })).await.unwrap();
            let outcome = run_flow(
                &ctx.app,
                RunFlowOptions::new(run, FLOW, &ctx.shop).input(json!({ "provider": provider })),
            )
            .await
            .unwrap();
            let RunOutcome::Failed { error, .. } = outcome else {
                panic!("the loader failed");
            };
            assert!(!error.contains(SECRET), "{error}");
        }
        for provider in ["failingLoader", "panickingLoader", "failingChecker", "panickingChecker"] {
            let path = format!("/api/providers/{provider}/check");
            let body = ctx.post(&path).send().await.unwrap().text().await.unwrap();
            assert!(body.contains("\"ok\":false") && !body.contains(SECRET), "{body}");
        }
        let connectors = openshop::Connectors::for_shop(&ctx.app, &ctx.shop, "default");
        let call = connectors.call("bomb", "ping", ());
        assert!(tokio::time::timeout(Duration::from_millis(500), call).await.is_err());
        assert_eq!(DROPS.load(Ordering::SeqCst), 1);
        ctx.shutdown().await.unwrap();
    });

    for event in &events {
        let sent = format!("{event:?}");
        assert!(!sent.contains(SECRET) && !sent.contains("vault.test"), "{sent}");
    }
    for expected in [
        "Loading the configuration of provider \"failingLoader\" failed: error (error id ",
        "Loading the configuration of provider \"panickingLoader\" failed: panic at ",
        "Check of provider \"failingLoader\" failed: error (error id ",
        "Check of provider \"panickingLoader\" failed: panic at ",
        "Check of provider \"failingChecker\" failed: error (error id ",
        "Check of provider \"panickingChecker\" failed: panic at ",
    ] {
        let reported = events.iter().any(|event| message(event).starts_with(expected));
        assert!(reported, "{expected}: {events:#?}");
    }
}

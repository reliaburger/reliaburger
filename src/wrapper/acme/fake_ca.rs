//! A fake ACME CA for unit tests: just enough of RFC 8555 to create an
//! account and refuse an order, over TLS, with a root the test trusts.
//!
//! Pebble covers the happy path end to end (`make test-acme`); this covers
//! what Pebble can't be made to do on demand: answer 429 with a
//! `Retry-After`, or refuse every order, and count how often it was asked.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// What the fake answers a request for a new account or a new order with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Do what was asked (an account only; orders are never granted).
    Grant,
    /// 429 with `Retry-After` in seconds, as a rate-limited CA does.
    RateLimited { retry_after_secs: u64 },
    /// 500 with a server-internal problem.
    Fail,
}

/// The fake's behaviour and what it has seen.
pub(crate) struct FakeCaState {
    pub(crate) accounts: Answer,
    pub(crate) orders: Answer,
    pub(crate) account_requests: AtomicUsize,
    pub(crate) order_requests: AtomicUsize,
}

/// A running fake CA. Dropping the token stops it.
pub(crate) struct FakeCa {
    /// The directory URL.
    pub(crate) directory: String,
    /// The root its TLS certificate chains to, as PEM.
    pub(crate) root_pem: String,
    pub(crate) state: Arc<FakeCaState>,
    shutdown: tokio_util::sync::CancellationToken,
}

impl Drop for FakeCa {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn problem(status: StatusCode, kind: &str, retry_after: Option<u64>) -> Response {
    let body = serde_json::json!({
        "type": format!("urn:ietf:params:acme:error:{kind}"),
        "detail": format!("the fake CA says {kind}"),
        "status": status.as_u16(),
    });
    let mut response = (status, body.to_string()).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    response
        .headers_mut()
        .insert("replay-nonce", HeaderValue::from_static("fake-nonce"));
    if let Some(seconds) = retry_after {
        response.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&seconds.to_string()).unwrap_or(HeaderValue::from_static("1")),
        );
    }
    response
}

fn answer(answer: Answer, granted: impl FnOnce() -> Response) -> Response {
    match answer {
        Answer::Grant => granted(),
        Answer::RateLimited { retry_after_secs } => problem(
            StatusCode::TOO_MANY_REQUESTS,
            "rateLimited",
            Some(retry_after_secs),
        ),
        Answer::Fail => problem(StatusCode::INTERNAL_SERVER_ERROR, "serverInternal", None),
    }
}

impl FakeCa {
    /// Start one on a loopback port.
    pub(crate) async fn start(accounts: Answer, orders: Answer) -> FakeCa {
        let _ = crate::tls_provider::ring().install_default();
        let root_key = rcgen::KeyPair::generate().unwrap();
        let mut root_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let root = root_params.self_signed(&root_key).unwrap();
        let issuer = rcgen::Issuer::from_params(&root_params, &root_key);
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let mut leaf_params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        leaf_params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap()));
        let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
        let config = crate::tls_provider::server_config_builder()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!(
            "https://127.0.0.1:{}",
            listener.local_addr().unwrap().port()
        );
        let state = Arc::new(FakeCaState {
            accounts,
            orders,
            account_requests: AtomicUsize::new(0),
            order_requests: AtomicUsize::new(0),
        });
        let router = {
            let account_base = base.clone();
            let base = base.clone();
            let accounts_state = Arc::clone(&state);
            let orders_state = Arc::clone(&state);
            axum::Router::new()
                .route(
                    "/dir",
                    axum::routing::get(move || {
                        let base = base.clone();
                        async move {
                            axum::Json(serde_json::json!({
                                "newNonce": format!("{base}/nonce"),
                                "newAccount": format!("{base}/account"),
                                "newOrder": format!("{base}/order"),
                            }))
                        }
                    }),
                )
                .route(
                    "/nonce",
                    axum::routing::head(|| async { ([("replay-nonce", "fake-nonce")], "") })
                        .get(|| async { ([("replay-nonce", "fake-nonce")], "") }),
                )
                .route(
                    "/account",
                    axum::routing::post(move || {
                        let state = Arc::clone(&accounts_state);
                        let base = account_base.clone();
                        async move {
                            state.account_requests.fetch_add(1, Ordering::SeqCst);
                            answer(state.accounts, || {
                                let mut response =
                                    (StatusCode::CREATED, r#"{"status":"valid"}"#).into_response();
                                let location = format!("{base}/account/1");
                                response.headers_mut().insert(
                                    header::LOCATION,
                                    HeaderValue::from_str(&location).unwrap(),
                                );
                                response
                                    .headers_mut()
                                    .insert("replay-nonce", HeaderValue::from_static("fake-nonce"));
                                response
                            })
                        }
                    }),
                )
                .route(
                    "/order",
                    axum::routing::post(move || {
                        let state = Arc::clone(&orders_state);
                        async move {
                            state.order_requests.fetch_add(1, Ordering::SeqCst);
                            // An order is never granted: the tests here are
                            // about what happens when it isn't.
                            let refusal = match state.orders {
                                Answer::Grant => Answer::Fail,
                                other => other,
                            };
                            answer(refusal, unreachable_grant)
                        }
                    }),
                )
        };
        let shutdown = tokio_util::sync::CancellationToken::new();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = stop.cancelled() => return,
                    accepted = listener.accept() => accepted,
                };
                let Ok((stream, _)) = accepted else { continue };
                let acceptor = acceptor.clone();
                let router = router.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let service = hyper_util::service::TowerToHyperService::new(router);
                    let _ = hyper_util::server::conn::auto::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                    .await;
                });
            }
        });
        FakeCa {
            directory: format!("{base}/dir"),
            root_pem: root.pem(),
            state,
            shutdown,
        }
    }

    /// Settings that point at this fake and trust its root.
    pub(crate) fn settings(&self) -> super::AcmeSettings {
        super::AcmeSettings {
            directory: self.directory.clone(),
            contact: "ops@example.com".to_string(),
            directory_roots_pem: Some(self.root_pem.clone()),
        }
    }

    pub(crate) fn account_requests(&self) -> usize {
        self.state.account_requests.load(Ordering::SeqCst)
    }

    pub(crate) fn order_requests(&self) -> usize {
        self.state.order_requests.load(Ordering::SeqCst)
    }
}

fn unreachable_grant() -> Response {
    problem(StatusCode::INTERNAL_SERVER_ERROR, "serverInternal", None)
}

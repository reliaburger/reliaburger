//! The leader's side of the ACME conversation: the HTTP client instant-acme
//! talks through, and the cluster's account (#1667).
//!
//! instant-acme speaks RFC 8555 (nonces, JWS signing, order polling) and
//! leaves the HTTP transport to a trait, [`instant_acme::HttpClient`]. We
//! implement it over the same reqwest client every other outbound call
//! uses ([`crate::http_client::builder`]), so the ACME CA is trusted against
//! the bundled Mozilla roots plus, when the cluster names them, the
//! directory's own roots (Pebble's, in a test).

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use http_body_util::BodyExt;
use instant_acme::{BodyWrapper, BytesResponse};

use super::state::{ACCOUNT_WRAP_INFO, AcmeAccount, AcmeSettings, parse_pem_certificates};

/// How long one request to the CA may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest response body the client reads from the CA. A certificate chain
/// is a few kilobytes; an order or directory less.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// What went wrong talking to the CA or handling what it sent.
#[derive(Debug, thiserror::Error)]
pub enum AcmeClientError {
    #[error("ACME settings: {0}")]
    Settings(String),
    #[error("ACME HTTP client: {0}")]
    Http(String),
    #[error("ACME CA: {0}")]
    Protocol(instant_acme::Error),
    #[error("sealing ACME key material: {0}")]
    Seal(String),
}

crate::error_chain::cause_from!(AcmeClientError::Protocol(instant_acme::Error));

/// The latest `Retry-After` an ACME CA sent with a 429 or 503, in Unix
/// seconds (#1667). instant-acme doesn't hand it back with the error, so
/// the transport records it here and the leader reads it after a failure.
///
/// Cloning shares the slot.
#[derive(Debug, Clone, Default)]
pub struct RetryAfterHint {
    // The transport writes it from inside a future instant-acme polls, and
    // the leader reads it after; a std lock held only to copy an `i64`.
    latest: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
}

impl RetryAfterHint {
    /// The latest hint, clearing it.
    pub fn take(&self) -> Option<i64> {
        self.latest
            .lock()
            .map(|mut latest| latest.take())
            .unwrap_or(None)
    }

    fn record(&self, until_unix: i64) {
        if let Ok(mut latest) = self.latest.lock() {
            *latest = Some(latest.map_or(until_unix, |current| current.max(until_unix)));
        }
    }
}

/// When a `Retry-After` value ends, in Unix seconds: delay-seconds or an
/// HTTP-date (RFC 9110 §10.2.3).
pub fn parse_retry_after(value: &str, now_unix: i64) -> Option<i64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(now_unix.saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX)));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    let seconds = at.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(seconds).ok()
}

/// instant-acme's transport, over reqwest.
struct ReqwestTransport {
    client: reqwest::Client,
    retry_after: RetryAfterHint,
    /// The directory's scheme, host and port. The directory names every
    /// other URL the client fetches; a request anywhere else is refused, so
    /// a CA's answer can't point the leader at an internal address.
    origin: url::Origin,
}

/// The origin every request must share with the directory.
fn directory_origin(settings: &AcmeSettings) -> Result<url::Origin, AcmeClientError> {
    let url = url::Url::parse(&settings.directory)
        .map_err(|error| AcmeClientError::Settings(error.to_string()))?;
    if url.scheme() != "https" {
        return Err(AcmeClientError::Settings(
            "the ACME directory must be https".to_string(),
        ));
    }
    Ok(url.origin())
}

impl ReqwestTransport {
    fn new(settings: &AcmeSettings, retry_after: RetryAfterHint) -> Result<Self, AcmeClientError> {
        let mut builder = crate::http_client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(pem) = &settings.directory_roots_pem {
            let roots = parse_pem_certificates(pem).map_err(AcmeClientError::Settings)?;
            if roots.is_empty() {
                return Err(AcmeClientError::Settings(
                    "the directory roots hold no PEM certificate".to_string(),
                ));
            }
            for der in roots {
                let root = reqwest::Certificate::from_der(&der)
                    .map_err(|error| AcmeClientError::Settings(error.to_string()))?;
                builder = builder.add_root_certificate(root);
            }
        }
        let client = builder
            .build()
            .map_err(|error| AcmeClientError::Http(error.to_string()))?;
        Ok(Self {
            client,
            retry_after,
            origin: directory_origin(settings)?,
        })
    }

    async fn send(
        client: reqwest::Client,
        retry_after: RetryAfterHint,
        origin: url::Origin,
        request: axum::http::Request<BodyWrapper<axum::body::Bytes>>,
    ) -> Result<BytesResponse, instant_acme::Error> {
        let other = |error: String| instant_acme::Error::Other(error.into());
        let (parts, body) = request.into_parts();
        let target = url::Url::parse(&parts.uri.to_string())
            .map_err(|error| other(format!("the CA named a bad URL: {error}")))?;
        if target.origin() != origin {
            return Err(other(format!(
                "the CA named {}, which isn't on the directory's https origin; not fetching it",
                target.origin().ascii_serialization()
            )));
        }
        // The body is in memory already; its error type is `Infallible`.
        let body = match body.collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(never) => match never {},
        };
        let response = client
            .request(parts.method, parts.uri.to_string())
            .headers(parts.headers)
            .body(body)
            .send()
            .await
            .map_err(|error| other(error.to_string()))?;
        let status = response.status();
        let headers = response.headers().clone();
        if matches!(status.as_u16(), 429 | 503)
            && let Some(until) = headers
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| {
                    parse_retry_after(value, time::OffsetDateTime::now_utc().unix_timestamp())
                })
        {
            retry_after.record(until);
        }
        let body = read_capped(response).await.map_err(other)?;
        let mut answer = axum::http::Response::new(BodyWrapper::from(body));
        *answer.status_mut() = status;
        *answer.headers_mut() = headers;
        Ok(BytesResponse::from(answer))
    }
}

/// Read a response body, refusing one past [`MAX_RESPONSE_BYTES`].
async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(format!(
                "the ACME CA sent more than {MAX_RESPONSE_BYTES} bytes"
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl instant_acme::HttpClient for ReqwestTransport {
    fn request(
        &self,
        request: axum::http::Request<BodyWrapper<axum::body::Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>> {
        Box::pin(Self::send(
            self.client.clone(),
            self.retry_after.clone(),
            self.origin.clone(),
            request,
        ))
    }
}

/// An account builder whose transport trusts what `settings` say to.
fn builder(
    settings: &AcmeSettings,
    retry_after: &RetryAfterHint,
) -> Result<instant_acme::AccountBuilder, AcmeClientError> {
    Ok(instant_acme::Account::builder_with_http(Box::new(
        ReqwestTransport::new(settings, retry_after.clone())?,
    )))
}

/// Register a new account with the CA in `settings`, and seal its
/// credentials with `wrapping_key` for council state.
///
/// The account key is generated here, P-256, and leaves this function only
/// sealed. Agreeing to the CA's terms of service is implied by configuring
/// a contact; the manual says so.
pub async fn create_account(
    settings: &AcmeSettings,
    wrapping_key: &[u8],
    now_unix: i64,
    retry_after: &RetryAfterHint,
) -> Result<(instant_acme::Account, AcmeAccount), AcmeClientError> {
    let contact = format!("mailto:{}", settings.contact);
    let (account, credentials) = builder(settings, retry_after)?
        .create(
            &instant_acme::NewAccount {
                contact: &[contact.as_str()],
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            settings.directory.clone(),
            None,
        )
        .await?;
    let plaintext = zeroize::Zeroizing::new(
        serde_json::to_vec(&credentials)
            .map_err(|error| AcmeClientError::Seal(error.to_string()))?,
    );
    drop(credentials);
    let sealed = crate::sesame::crypto::wrap_key(wrapping_key, &plaintext, ACCOUNT_WRAP_INFO)
        .map_err(|error| AcmeClientError::Seal(error.to_string()))?;
    let record = AcmeAccount {
        directory: settings.directory.clone(),
        account_url: account.id().to_string(),
        sealed_credentials: sealed,
        created_at_unix: now_unix,
        contact: settings.contact.clone(),
    };
    Ok((account, record))
}

/// Open the cluster's stored account, unsealing its credentials with
/// `wrapping_key`. Fetches the directory once; nothing else is sent.
pub async fn open_account(
    settings: &AcmeSettings,
    stored: &AcmeAccount,
    wrapping_key: &[u8],
    retry_after: &RetryAfterHint,
) -> Result<instant_acme::Account, AcmeClientError> {
    if stored.sealed_credentials.hkdf_info != ACCOUNT_WRAP_INFO {
        return Err(AcmeClientError::Seal(
            "the stored account was not sealed as ACME account credentials".to_string(),
        ));
    }
    let plaintext = zeroize::Zeroizing::new(
        crate::sesame::crypto::unwrap_key(
            wrapping_key,
            &stored.sealed_credentials,
            ACCOUNT_WRAP_INFO,
        )
        .map_err(|error| AcmeClientError::Seal(error.to_string()))?,
    );
    let credentials: instant_acme::AccountCredentials = serde_json::from_slice(&plaintext)
        .map_err(|error| AcmeClientError::Seal(error.to_string()))?;
    Ok(builder(settings, retry_after)?
        .from_credentials(credentials)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(roots: Option<String>) -> AcmeSettings {
        AcmeSettings {
            directory: "https://127.0.0.1:1/dir".to_string(),
            contact: "ops@example.com".to_string(),
            directory_roots_pem: roots,
        }
    }

    #[test]
    fn retry_after_takes_seconds_or_an_http_date() {
        assert_eq!(parse_retry_after("120", 1_000), Some(1_120));
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 0),
            Some(784_111_777)
        );
        assert_eq!(parse_retry_after("soon", 0), None);
        let hint = RetryAfterHint::default();
        hint.record(10);
        hint.record(5);
        assert_eq!(hint.take(), Some(10), "the later hint wins");
        assert_eq!(hint.take(), None, "taking clears it");
    }

    /// A CA that answers 429 with Retry-After leaves the hint behind, and
    /// one creating an account through it fails without a key leaving.
    #[tokio::test]
    async fn the_transport_records_a_rate_limit_retry_after() {
        use super::super::fake_ca::{Answer, FakeCa};
        let ca = FakeCa::start(
            Answer::RateLimited {
                retry_after_secs: 3600,
            },
            Answer::Fail,
        )
        .await;
        let hint = RetryAfterHint::default();
        let before = time::OffsetDateTime::now_utc().unix_timestamp();
        let error = create_account(&ca.settings(), &[1; 32], before, &hint)
            .await
            .err()
            .expect("the fake refuses accounts");
        assert!(error.to_string().contains("rateLimited"), "{error}");
        let until = hint.take().expect("a hint");
        assert!(until >= before + 3600 && until <= before + 3610, "{until}");
        assert_eq!(ca.account_requests(), 1);
    }

    /// Review L7: the directory names every other URL, and the transport
    /// won't follow one off the directory's https origin.
    #[tokio::test]
    async fn the_transport_refuses_urls_off_the_directorys_origin() {
        let transport = ReqwestTransport::new(&settings(None), RetryAfterHint::default()).unwrap();
        for target in [
            "http://127.0.0.1:1/dir",
            "https://169.254.169.254/latest",
            "https://127.0.0.1:2/dir",
        ] {
            let request = axum::http::Request::get(target)
                .body(BodyWrapper::default())
                .unwrap();
            let error = instant_acme::HttpClient::request(&transport, request)
                .await
                .err()
                .expect(target);
            assert!(error.to_string().contains("origin"), "{target}: {error}");
        }
    }

    #[test]
    fn a_transport_takes_the_directory_roots() {
        let root = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        assert!(
            ReqwestTransport::new(&settings(Some(root.cert.pem())), RetryAfterHint::default())
                .is_ok()
        );
        assert!(ReqwestTransport::new(&settings(None), RetryAfterHint::default()).is_ok());
        assert!(matches!(
            ReqwestTransport::new(
                &settings(Some("garbage".to_string())),
                RetryAfterHint::default()
            ),
            Err(AcmeClientError::Settings(_))
        ));
    }

    #[tokio::test]
    async fn an_account_sealed_for_another_purpose_is_refused() {
        let stored = AcmeAccount {
            directory: settings(None).directory,
            account_url: "https://127.0.0.1:1/acct/1".to_string(),
            sealed_credentials: crate::sesame::crypto::wrap_key(&[1; 32], b"{}", "something-else")
                .unwrap(),
            created_at_unix: 0,
            contact: "ops@example.com".to_string(),
        };
        let error = open_account(
            &settings(None),
            &stored,
            &[1; 32],
            &RetryAfterHint::default(),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(error, AcmeClientError::Seal(_)), "{error}");
    }

    #[tokio::test]
    async fn an_account_unsealed_with_the_wrong_key_is_refused() {
        let stored = AcmeAccount {
            directory: settings(None).directory,
            account_url: "https://127.0.0.1:1/acct/1".to_string(),
            sealed_credentials: crate::sesame::crypto::wrap_key(&[1; 32], b"{}", ACCOUNT_WRAP_INFO)
                .unwrap(),
            created_at_unix: 0,
            contact: "ops@example.com".to_string(),
        };
        let error = open_account(
            &settings(None),
            &stored,
            &[2; 32],
            &RetryAfterHint::default(),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(error, AcmeClientError::Seal(_)), "{error}");
    }
}

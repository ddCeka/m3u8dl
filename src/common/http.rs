use crate::common::entity::ByteRange;
use crate::error::{M3u8dlError, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RANGE, USER_AGENT};
use reqwest::{Client, Proxy};
use rustls::RootCertStore;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Once;
use std::time::Duration;
use tokio::time::sleep;

const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

static INSTALL_CRYPTO_PROVIDER: Once = Once::new();

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub headers: HashMap<String, String>,
    pub proxy: Option<String>,
    pub use_system_proxy: bool,
    pub timeout_secs: u64,
    pub retry_count: u32,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            headers: HashMap::new(),
            proxy: None,
            use_system_proxy: true,
            timeout_secs: 30,
            retry_count: 3,
        }
    }
}

#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    retry_count: u32,
}

impl HttpClient {
    pub fn new(cfg: &HttpConfig) -> Result<Self> {
        let mut default_headers = HeaderMap::new();
        default_headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_UA));

        for (k, v) in &cfg.headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_str(k.trim()),
                HeaderValue::from_str(v.trim()),
            ) {
                default_headers.insert(name, val);
            }
        }

        let tls_config = build_webpki_tls_config();

        let mut builder = Client::builder()
            .use_preconfigured_tls(tls_config)
            .default_headers(default_headers)
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .cookie_store(true)
            .pool_max_idle_per_host(32);

        if let Some(proxy_url) = &cfg.proxy {
            builder = builder.proxy(Proxy::all(proxy_url)?);
        } else if !cfg.use_system_proxy {
            builder = builder.no_proxy();
        }

        Ok(Self {
            client: builder.build()?,
            retry_count: cfg.retry_count,
        })
    }

    /// Fetches a manifest or text resource, returning `(response_text, final_redirected_url)`.
    pub async fn get_text(&self, url: &str) -> Result<(String, String)> {
        self.execute_with_retry(|| async {
            let resp = self.client.get(url).send().await?.error_for_status()?;
            let final_url = resp.url().to_string();
            let text = resp.text().await?;
            Ok((text, final_url))
        })
        .await
    }

    pub async fn get_bytes(&self, url: &str, range: Option<ByteRange>) -> Result<Vec<u8>> {
        self.execute_with_retry(|| async {
            let mut req = self.client.get(url);
            if let Some(r) = range {
                let end = r.start + r.length.saturating_sub(1);
                req = req.header(RANGE, format!("bytes={}-{}", r.start, end));
            }
            let resp = req.send().await?.error_for_status()?;
            let bytes = resp.bytes().await?;
            Ok(bytes.to_vec())
        })
        .await
    }

    async fn execute_with_retry<T, F, Fut>(&self, mut op: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut attempt = 0;
        loop {
            match op().await {
                Ok(val) => return Ok(val),
                Err(err) => {
                    attempt += 1;
                    if attempt > self.retry_count || !is_retryable(&err) {
                        return Err(err);
                    }
                    // Exponential backoff capped at 8s to avoid stalling live playlist refreshes.
                    let backoff = Duration::from_millis(500 * (1 << (attempt - 1).min(4)));
                    sleep(backoff).await;
                }
            }
        }
    }
}

/// Builds a pure-Rust TLS config backed by `webpki-roots` to avoid `rustls-platform-verifier` JNI crashes on Termux.
fn build_webpki_tls_config() -> rustls::ClientConfig {
    INSTALL_CRYPTO_PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });

    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth()
}

fn is_retryable(err: &M3u8dlError) -> bool {
    match err {
        M3u8dlError::Http(e) => {
            if e.is_timeout() || e.is_connect() {
                return true;
            }
            match e.status() {
                Some(status) => status.is_server_error() || status.as_u16() == 429,
                None => true,
            }
        }
        _ => false,
    }
}

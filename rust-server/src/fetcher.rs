use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub follow_redirects: bool,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl HttpResponse {
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers.get(&lower).map(String::as_str)
    }
}

#[derive(Debug, Clone)]
pub struct FetchError {
    pub is_timeout: bool,
    pub message: String,
}

pub trait Fetcher: Send + Sync {
    fn fetch<'a>(
        &'a self,
        req: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, FetchError>> + Send + 'a>>;
}

pub struct ReqwestFetcher {
    no_redirect: reqwest::Client,
    follow_redirect: reqwest::Client,
}

impl ReqwestFetcher {
    pub fn new() -> Self {
        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(15))
            .build()
            .expect("failed to build reqwest client");
        let follow_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(15))
            .build()
            .expect("failed to build reqwest client");
        Self {
            no_redirect,
            follow_redirect,
        }
    }
}

impl Default for ReqwestFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Fetcher for ReqwestFetcher {
    fn fetch<'a>(
        &'a self,
        req: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let client = if req.follow_redirects {
                &self.follow_redirect
            } else {
                &self.no_redirect
            };
            let method = reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|e| {
                FetchError {
                    is_timeout: false,
                    message: e.to_string(),
                }
            })?;
            let mut builder = client
                .request(method, &req.url)
                .timeout(Duration::from_millis(req.timeout_ms));
            for (k, v) in &req.headers {
                builder = builder.header(k.as_str(), v.as_str());
            }
            if let Some(body) = req.body {
                builder = builder.body(body);
            }
            let resp = builder.send().await.map_err(|e| FetchError {
                is_timeout: e.is_timeout(),
                message: e.to_string(),
            })?;
            let status = resp.status().as_u16();
            let final_url = resp.url().to_string();
            let mut headers = HashMap::new();
            for (k, v) in resp.headers() {
                if let Ok(val_str) = v.to_str() {
                    headers.insert(k.as_str().to_ascii_lowercase(), val_str.to_string());
                }
            }
            let body = resp.text().await.unwrap_or_default();
            Ok(HttpResponse {
                status,
                url: final_url,
                headers,
                body,
            })
        })
    }
}

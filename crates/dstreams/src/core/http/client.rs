use super::types::HttpResponse;
use futures::future::join_all;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use reqwest::{Body, Client as ReqwestClient, Method};
use serde_json::Value;
use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Client {
    http: ReqwestClient,
    session_token: Option<String>,
    refresh_token: Option<String>,
    refresh_token_url: Option<String>,
    token: Option<String>,
    default_headers: HashMap<String, String>,
    timeout: Duration,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Self {
        let http = ReqwestClient::builder()
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .expect("failed to construct default HTTP client");

        Self {
            http,
            session_token: None,
            refresh_token: None,
            refresh_token_url: None,
            token: None,
            default_headers: HashMap::new(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        if let Ok(http) = ReqwestClient::builder().timeout(timeout).build() {
            self.http = http;
        }
        self
    }

    pub fn with_default_headers(mut self, headers: HashMap<String, String>) -> Self {
        self.default_headers = headers;
        self
    }

    pub fn set_bearer_token(&mut self, token: String) {
        self.token = Some(token);
    }

    pub fn set_session_token(&mut self, token: String) {
        self.session_token = Some(token);
    }

    pub fn set_refresh_token(&mut self, refresh_token: String, refresh_url: String) {
        self.refresh_token = Some(refresh_token);
        self.refresh_token_url = Some(refresh_url);
    }

    pub fn refresh_token(&self) -> Option<&str> {
        self.refresh_token.as_deref()
    }

    pub fn refresh_token_url(&self) -> Option<&str> {
        self.refresh_token_url.as_deref()
    }

    pub async fn get(&self, url: &str, headers: HeaderMap) -> anyhow::Result<HttpResponse> {
        self.request(url, Method::GET, None, headers, Some(self.timeout))
            .await
    }

    pub async fn async_get(&self, urls: Vec<&str>) -> anyhow::Result<Vec<HttpResponse>> {
        let futures = urls
            .into_iter()
            .map(|url| self.request(url, Method::GET, None, HeaderMap::new(), Some(self.timeout)));

        let results = join_all(futures).await;
        results.into_iter().collect()
    }

    fn build_headers(&self, mut headers: HeaderMap) -> HeaderMap {
        for (k, v) in &self.default_headers {
            if let (Ok(name), Ok(val)) = (HeaderName::from_str(k), HeaderValue::from_str(v)) {
                headers.entry(name).or_insert(val);
            }
        }

        if let Some(ref bearer) = self.token.as_ref().or(self.session_token.as_ref()) {
            if let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", bearer)) {
                headers.entry(AUTHORIZATION).or_insert(val);
            }
        }

        headers
    }

    pub async fn request(
        &self,
        url: &str,
        method: Method,
        body: Option<Body>,
        headers: HeaderMap,
        timeout: Option<Duration>,
    ) -> anyhow::Result<HttpResponse> {
        let effective_timeout = timeout.unwrap_or(self.timeout);
        let merged_headers = self.build_headers(headers);

        let mut request_builder = self
            .http
            .request(method, url)
            .headers(merged_headers)
            .timeout(effective_timeout);

        if let Some(body) = body {
            request_builder = request_builder.body(body);
        }

        let response = request_builder.send().await?;
        let status = response.status().as_u16();

        let resp_headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(name, value)| {
                let name_str = name.as_str().to_owned();
                let value_str = value.to_str().unwrap_or("").to_owned();
                (name_str, value_str)
            })
            .collect();

        let body_bytes = response.bytes().await?;
        let body_value = match serde_json::from_slice::<Value>(&body_bytes) {
            Ok(json) => json,
            Err(_) => Value::String(String::from_utf8_lossy(&body_bytes).to_string()),
        };

        Ok(HttpResponse {
            status,
            headers: resp_headers,
            body: body_value,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_timeout_is_nonzero() {
        let client = Client::new();
        assert_eq!(client.timeout, Duration::from_secs(30));
    }

    #[test]
    fn build_headers_applies_defaults_and_bearer_token() {
        let mut defaults = HashMap::new();
        defaults.insert("x-custom".to_string(), "abc".to_string());

        let mut client = Client::new().with_default_headers(defaults);
        client.set_bearer_token("secret-tok".to_string());

        let merged = client.build_headers(HeaderMap::new());
        assert_eq!(merged.get("x-custom").unwrap(), "abc");
        assert_eq!(merged.get(AUTHORIZATION).unwrap(), "Bearer secret-tok");
    }
}

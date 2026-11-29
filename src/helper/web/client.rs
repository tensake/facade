use std::{fmt, time::Duration};

use reqwest::{Client, Method, Response, header};

use super::{RetryRequest, TriggerRequest, bearer};
use crate::daemon::LiveStatus;

#[derive(Debug)]
pub enum RemoteError {
    Offline(String),
    Request(String),
}

impl fmt::Display for RemoteError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offline(message) | Self::Request(message) => out.write_str(message),
        }
    }
}

pub async fn trigger(port: u16, rule: &str) -> Result<(), RemoteError> {
    request(
        port,
        "/trigger",
        Method::POST,
        Some(&TriggerRequest { rule }),
    )
    .await
    .map(|_| ())
}

pub async fn retry(port: u16, id: i64) -> Result<(), RemoteError> {
    request(port, "/retry", Method::POST, Some(&RetryRequest { id }))
        .await
        .map(|_| ())
}

pub async fn reload(port: u16) -> Result<(), RemoteError> {
    request::<()>(port, "/reload", Method::POST, None)
        .await
        .map(|_| ())
}

pub async fn live_status(port: u16) -> Result<LiveStatus, RemoteError> {
    request::<()>(port, "/status", Method::GET, None)
        .await?
        .json()
        .await
        .map_err(|err| RemoteError::Request(format!("invalid status response: {err}")))
}

async fn request<T: serde::Serialize>(
    port: u16,
    path: &str,
    method: Method,
    body: Option<&T>,
) -> Result<Response, RemoteError> {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| RemoteError::Request(err.to_string()))?;
    let mut request = client.request(method, format!("http://127.0.0.1:{port}{path}"));
    if path != "/reload" {
        request = request.timeout(Duration::from_secs(5));
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    if let Some(value) = bearer().map_err(RemoteError::Request)? {
        request = request.header(header::AUTHORIZATION, value);
    }
    let response = request.send().await.map_err(|err| {
        let message = format!("could not reach the daemon on 127.0.0.1:{port}: {err}");
        if err.is_connect() || err.is_timeout() {
            RemoteError::Offline(message)
        } else {
            RemoteError::Request(message)
        }
    })?;
    let status = response.status();
    if status.is_success() {
        Ok(response)
    } else {
        let reason = response.text().await.unwrap_or_default();
        Err(RemoteError::Request(format!(
            "daemon request failed ({status}): {reason}"
        )))
    }
}

mod client;

use std::{env, net::Ipv4Addr, sync::Arc};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

use crate::daemon::{Daemon, LiveStatus, Reject};

pub use client::{RemoteError, live_status, reload, retry, trigger};
pub const DEFAULT_PORT: u16 = 41014;

struct Api {
    daemon: Arc<Daemon>,
    port: u16,
}

pub(crate) enum Auth {
    Disabled,
    Bearer(HeaderValue),
    MissingSecret,
}

impl Auth {
    pub(crate) fn load(noauth: bool) -> Result<Self, String> {
        if noauth {
            return Ok(Self::Disabled);
        }
        Ok(match bearer()? {
            Some(value) => Self::Bearer(value),
            None => {
                tracing::warn!("daemon API requires FACADE_SECRET or noauth = true");
                Self::MissingSecret
            }
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TriggerRequest<T> {
    rule: T,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RetryRequest {
    id: i64,
}

pub(crate) async fn bind(port: u16) -> Result<TcpListener, String> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|err| format!("could not listen on 127.0.0.1:{port}: {err}"))
}

pub(crate) async fn serve(listener: TcpListener, daemon: Arc<Daemon>) -> Result<(), String> {
    let address = listener.local_addr().map_err(|err| err.to_string())?;
    let api = Arc::new(Api {
        daemon,
        port: address.port(),
    });
    let router = Router::new()
        .route("/status", get(status))
        .route("/trigger", post(enqueue))
        .route("/retry", post(retry_task))
        .route("/reload", post(reload_config))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&api),
            authenticate,
        ))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(api);
    tracing::info!(%address, "daemon listening");
    if env::var_os(crate::daemon::BACKGROUND_READY).is_some() {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "ready")
            .and_then(|()| stdout.flush())
            .map_err(|err| format!("could not confirm background startup: {err}"))?;
    }
    axum::serve(listener, router)
        .await
        .map_err(|err| format!("daemon API failed: {err}"))
}

async fn authenticate(State(api): State<Arc<Api>>, request: Request, next: Next) -> Response {
    if let Err((status, message)) = authorize(&api, request.headers()) {
        return (status, message).into_response();
    }
    next.run(request).await
}

fn authorize(api: &Api, headers: &HeaderMap) -> Result<(), (StatusCode, &'static str)> {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    if !host.is_some_and(|host| {
        host == format!("127.0.0.1:{}", api.port)
            || host.eq_ignore_ascii_case(&format!("localhost:{}", api.port))
    }) {
        return Err((StatusCode::BAD_REQUEST, "expected a localhost Host header"));
    }
    if headers.contains_key(header::ORIGIN) {
        return Err((
            StatusCode::FORBIDDEN,
            "daemon API accepts local CLI requests",
        ));
    }
    let auth = api
        .daemon
        .auth
        .read()
        .unwrap_or_else(|err| err.into_inner());
    match &*auth {
        Auth::Disabled => Ok(()),
        Auth::Bearer(expected) => {
            if headers
                .get(header::AUTHORIZATION)
                .is_some_and(|value| bool::from(value.as_bytes().ct_eq(expected.as_bytes())))
            {
                Ok(())
            } else {
                Err((StatusCode::UNAUTHORIZED, "invalid or missing FACADE_SECRET"))
            }
        }
        Auth::MissingSecret => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "daemon has no FACADE_SECRET",
        )),
    }
}

async fn status(State(api): State<Arc<Api>>) -> Json<LiveStatus> {
    Json(api.daemon.status())
}

async fn enqueue(
    State(api): State<Arc<Api>>,
    Json(request): Json<TriggerRequest<String>>,
) -> Result<StatusCode, ApiError> {
    api.daemon.trigger(&request.rule)?;
    Ok(StatusCode::ACCEPTED)
}

async fn retry_task(
    State(api): State<Arc<Api>>,
    Json(request): Json<RetryRequest>,
) -> Result<StatusCode, ApiError> {
    api.daemon.retry(request.id).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn reload_config(State(api): State<Arc<Api>>) -> Result<StatusCode, ApiError> {
    // Draining workers must finish even if the CLI closes the HTTP request.
    tokio::spawn(async move { api.daemon.reload().await })
        .await
        .map_err(|err| ApiError(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))??;
    Ok(StatusCode::NO_CONTENT)
}

struct ApiError(StatusCode, String);

impl From<Reject> for ApiError {
    fn from(reject: Reject) -> Self {
        let (status, reason) = match reject {
            Reject::Busy => (StatusCode::CONFLICT, "daemon is reloading"),
            Reject::UnknownRule => (
                StatusCode::NOT_FOUND,
                "rule is not configured on the daemon",
            ),
            Reject::QueueFull => (StatusCode::TOO_MANY_REQUESTS, "rule queue is full"),
            Reject::QueueClosed => (StatusCode::SERVICE_UNAVAILABLE, "rule queue is closed"),
            Reject::Invalid(reason) => return Self(StatusCode::UNPROCESSABLE_ENTITY, reason),
        };
        Self(status, reason.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

fn bearer() -> Result<Option<HeaderValue>, String> {
    let secret = match env::var("FACADE_SECRET") {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => dotenvy::dotenv_iter().ok().and_then(|items| {
            items
                .filter_map(Result::ok)
                .find_map(|(key, value)| (key == "FACADE_SECRET").then_some(value))
        }),
        Err(env::VarError::NotUnicode(_)) => return Err("FACADE_SECRET must be UTF-8".into()),
    };
    secret
        .filter(|secret| !secret.trim().is_empty())
        .map(|secret| {
            let mut value = HeaderValue::from_str(&format!("Bearer {secret}"))
                .map_err(|_| "FACADE_SECRET contains invalid header characters".to_owned())?;
            value.set_sensitive(true);
            Ok(value)
        })
        .transpose()
}

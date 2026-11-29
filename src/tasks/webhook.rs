use std::time::Duration;

use reqwest::{
    Client, Method,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::Serialize;
use serde_json::Value;

use super::{Failure, Output, TaskContext, required, string};
use crate::config::Task;

pub(crate) fn headers(value: &toml::Value) -> Result<HeaderMap, String> {
    let table = value
        .as_table()
        .ok_or("header must be a table of strings")?;
    let mut headers = HeaderMap::new();
    for (key, value) in table {
        let name = HeaderName::from_bytes(key.as_bytes())
            .map_err(|_| format!("invalid webhook header name {key:?}"))?;
        let mut value = value
            .as_str()
            .and_then(|value| HeaderValue::from_str(value).ok())
            .ok_or_else(|| format!("invalid value for webhook header {key:?}"))?;
        value.set_sensitive(true);
        if headers.insert(name, value).is_some() {
            return Err(format!("duplicate webhook header {key:?}"));
        }
    }
    Ok(headers)
}

#[derive(Serialize)]
struct Payload<'a> {
    trigger: &'a str,
    path: &'a str,
    rule: &'a str,
}

pub(super) async fn run(task: &Task, ctx: &TaskContext<'_>) -> Result<Output, Failure> {
    let method = string(task, "method")
        .unwrap_or("POST")
        .parse::<Method>()
        .map_err(|err| Failure::final_error(format!("invalid webhook method: {err}")))?;
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| {
            Failure::final_error(format!("could not initialize webhook client: {err}"))
        })?;
    let has_body = method != Method::GET && method != Method::HEAD;
    let mut request = client.request(method, required(task, "url")?);
    if let Some(value) = task.options.get("header") {
        request = request.headers(headers(value).map_err(Failure::final_error)?);
    }
    if has_body {
        let path = ctx.current.path.to_string_lossy();
        request = if let Some(template) = string(task, "json") {
            let mut payload = serde_json::from_str(template)
                .map_err(|err| Failure::final_error(format!("invalid webhook JSON: {err}")))?;
            substitute_path(&mut payload, &path);
            request.json(&payload)
        } else {
            request.json(&Payload {
                trigger: ctx.trigger,
                path: &path,
                rule: ctx.rule,
            })
        };
    }
    let response = request.send().await.map_err(|err| {
        let retry = err.is_timeout() || err.is_connect();
        let message = format!("webhook request failed: {}", err.without_url());
        if retry {
            Failure::retryable(message)
        } else {
            Failure::final_error(message)
        }
    })?;
    let status = response.status();
    if status.is_success() {
        Ok(Output::default())
    } else {
        let message = format!("webhook returned {status}");
        if status.is_server_error() || matches!(status.as_u16(), 408 | 425 | 429) {
            Err(Failure::retryable(message))
        } else {
            Err(Failure::final_error(message))
        }
    }
}

fn substitute_path(value: &mut Value, path: &str) {
    match value {
        Value::String(text) if text.contains("{file_path}") => {
            *text = text.replace("{file_path}", path);
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| substitute_path(item, path)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|value| substitute_path(value, path)),
        _ => {}
    }
}

mod archive;

use std::{env, time::Duration};

use reqwest::{Client, StatusCode};
use semver::Version;
use serde::Deserialize;

const LATEST: &str = "https://api.github.com/repos/tensake/facade/releases/latest";
const REPOSITORY: &str = "https://github.com/tensake/facade";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
}

pub(crate) async fn check() {
    match latest_release(LATEST).await {
        Ok(Some(release)) if newer(&release.tag_name, &current_version()) => tracing::warn!(
            version = release.tag_name,
            url = release.html_url,
            "Facade update available"
        ),
        Ok(_) => {}
        Err(err) => tracing::debug!("update check failed: {err}"),
    }
}

/// Apply an available archive update, or describe how to upgrade the installed package.
pub async fn update() -> Result<String, String> {
    let current = current_version();
    let Some(release) = latest_release(LATEST).await? else {
        return Ok(format!(
            "Facade {current}. GitHub returned no public release."
        ));
    };
    let latest = tag_version(&release.tag_name)?;
    if !latest.cmp_precedence(&current).is_gt() {
        return Ok(format!("Facade {current} is up to date."));
    }

    if option_env!("FACADE_INSTALL_KIND") == Some("arch") {
        let tag = &release.tag_name;
        return Ok(format!(
            "Facade {latest} is available. Upgrade using the tagged PKGBUILD:\n\n  \
             git clone --depth 1 --branch '{tag}' {REPOSITORY}.git 'facade-{tag}' &&\n  \
             (cd 'facade-{tag}/packaging/arch' && makepkg -si)"
        ));
    }

    let executable = env::current_exe().map_err(|err| err.to_string())?;
    if let Some(install) = archive::Install::find(executable)? {
        install
            .apply(&release.tag_name, &latest)
            .await
            .map_err(|err| {
                format!(
                    "could not update to Facade {latest}: {err}\nRelease: {}",
                    release.html_url
                )
            })?;
        Ok(format!(
            "Updated Facade from {current} to {latest}. Restart any running Facade daemon to use the new version."
        ))
    } else {
        Ok(format!(
            "Facade {latest} is available. Update using your original installation method.\n{}",
            release.html_url
        ))
    }
}

async fn latest_release(endpoint: &str) -> Result<Option<Release>, String> {
    let client = Client::builder()
        .user_agent(concat!("facade/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| err.to_string())?;
    let response = client
        .get(endpoint)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| err.to_string())?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let release: Release = response
        .error_for_status()
        .map_err(|err| err.to_string())?
        .json()
        .await
        .map_err(|err| err.to_string())?;
    Ok(Some(release))
}

fn newer(tag: &str, current: &Version) -> bool {
    tag_version(tag).is_ok_and(|version| version.cmp_precedence(current).is_gt())
}

fn tag_version(tag: &str) -> Result<Version, String> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .map_err(|err| format!("invalid Facade release tag {tag:?}: {err}"))
}

fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo package version is valid SemVer")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_tags_as_semver() {
        let current = Version::parse("0.9.0").unwrap();
        assert!(newer("v0.10.0", &current));
        assert!(!newer("0.9.0+build.1", &current));
        assert!(!newer("0.9.0-rc.1", &current));
        assert!(!newer("v0.8.0", &current));
        assert!(!newer("not-a-version", &current));
    }

    #[tokio::test]
    #[ignore = "requires loopback sockets"]
    async fn checks_published_release_response() {
        use axum::{Json, Router, http::HeaderMap, routing::get};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/latest",
            get(|headers: HeaderMap| async move {
                assert!(!headers.contains_key("authorization"));
                Json(serde_json::json!({
                    "tag_name": "v99.1.0",
                    "html_url": "https://github.com/tensake/facade/releases/tag/v99.1.0"
                }))
            }),
        );
        let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });

        let release = latest_release(&format!("{endpoint}/latest"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(release.tag_name, "v99.1.0");
        assert!(
            latest_release(&format!("{endpoint}/missing"))
                .await
                .unwrap()
                .is_none()
        );
        server.abort();
    }
}

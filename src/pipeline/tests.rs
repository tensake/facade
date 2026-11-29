use std::{fs, os::unix::fs::PermissionsExt};

use super::*;

#[tokio::test]
async fn retry_keeps_the_original_relative_match() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let file = root.join("clip.txt");
    let script = root.join("retry.sh");
    fs::write(&file, "keep this file").unwrap();
    fs::write(
        &script,
        "#!/bin/sh\nif [ ! -f \"$FACADE_PATH.attempted\" ]; then\n  touch \"$FACADE_PATH.attempted\"\n  exit 75\nfi\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

    let mut primary: Task =
        toml::from_str("type = 'exec'\ngroup = 'choice'\nmatch = '^incoming/'").unwrap();
    primary.options.insert(
        "path".into(),
        toml::Value::String(script.to_str().unwrap().into()),
    );
    let fallback = toml::from_str("type = 'remove'\ngroup = 'choice'\ntrash = false").unwrap();
    let tasks = [primary, fallback];
    let pipeline = Pipeline::new(&tasks, &[]).unwrap();
    let database_path = root.join("history.sqlite3");
    let database = Writer::open(&database_path, false).await.unwrap();
    let run = database
        .db
        .start_rule("clips", "revision", Source::Trigger, None)
        .await
        .unwrap();
    let version = Version::read(file.clone()).await.unwrap();
    assert!(matches!(
        pipeline
            .run(
                &database.db,
                &run,
                version,
                Path::new("incoming/clip.txt"),
                None
            )
            .await
            .unwrap(),
        Outcome::Failed(_)
    ));
    drop(database);

    let database = Writer::open(&database_path, false).await.unwrap();
    let run = database
        .db
        .start_rule("clips", "revision", Source::Trigger, None)
        .await
        .unwrap();
    let retry = database.db.retry_target(1).await.unwrap();
    database.db.allow_retry(&run, 1).await.unwrap();
    assert!(matches!(
        pipeline
            .resume(&database.db, &run, retry.progress)
            .await
            .unwrap(),
        Outcome::Completed
    ));
    assert_eq!(fs::read_to_string(file).unwrap(), "keep this file");
}

#[tokio::test]
#[ignore = "requires loopback sockets"]
async fn webhooks_report_success_or_final_failure() {
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, extract::Path as Endpoint, http::StatusCode, routing::post};
    use serde_json::Value;

    let received = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let router = Router::new().route(
        "/{kind}",
        post({
            let received = Arc::clone(&received);
            move |Endpoint(kind): Endpoint<String>, Json(body): Json<Value>| {
                let received = Arc::clone(&received);
                async move {
                    let mut received = received.lock().unwrap();
                    let retry = kind == "success"
                        && body["paths"][0].as_str().unwrap().contains("notify-retry")
                        && !received.iter().any(|(_, prior)| *prior == body);
                    received.push((kind, body));
                    if retry {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let script = root.join("process.sh");
    fs::write(&script, "#!/bin/sh\ncase \"$FACADE_PATH\" in\n  *final*) exit 1;;\n  *source-retry*) if [ ! -e \"$FACADE_PATH.first\" ]; then touch \"$FACADE_PATH.first\"; exit 75; fi;;\nesac\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let regular =
        toml::from_str::<Task>(&format!("type = 'exec'\npath = '{}'", script.display())).unwrap();
    let remove = toml::from_str("type = 'remove'\ntrash = false").unwrap();
    let success = toml::from_str(&format!(
        r#"type = "webhook"
when_failed = false
url = "http://{address}/success"
json = '{{"content":"{{file_path}} processed successfully","paths":["{{file_path}}"]}}'"#
    ))
    .unwrap();
    let failure = toml::from_str(&format!(
        r#"type = "webhook"
when_failed = true
url = "http://{address}/failure"
json = '{{"content":"{{file_path}} failed"}}'"#
    ))
    .unwrap();
    let tasks = [regular, remove, success, failure];
    let pipeline = Pipeline::new(&tasks, &[]).unwrap();
    let database = Writer::open(&root.join("history.sqlite3"), false)
        .await
        .unwrap();
    let run = database
        .db
        .start_rule("clips", "revision", Source::Trigger, None)
        .await
        .unwrap();

    for (id, name, first_outcome, kind) in [
        (1, "quote\"and\\slash.mp4", "terminated", "success"),
        (2, "final.mp4", "failed", "failure"),
        (3, "source-retry.mp4", "failed", "success"),
        (4, "notify-retry.mp4", "failed", "success"),
    ] {
        let file = root.join(name);
        fs::write(&file, "test").unwrap();
        let version = Version::read(file.clone()).await.unwrap();
        let path = version.path.clone();
        let before = received.lock().unwrap().len();
        let outcome = pipeline
            .run(&database.db, &run, version, &file, None)
            .await
            .unwrap();
        match first_outcome {
            "terminated" => assert!(matches!(outcome, Outcome::Terminated)),
            _ => assert!(matches!(outcome, Outcome::Failed(_))),
        }
        if id == 2 {
            assert!(file.is_file());
            assert!(database.db.retry_target(id).await.is_err());
        } else if id >= 3 {
            let first_attempts = received.lock().unwrap().len() - before;
            assert_eq!(first_attempts, usize::from(id == 4));
            assert_eq!(file.exists(), id == 3);
            database
                .db
                .audit(&[("clips".into(), "revision".into())].into_iter().collect())
                .await
                .unwrap();
            let retry = database.db.retry_target(id).await.unwrap();
            database.db.allow_retry(&run, id).await.unwrap();
            assert!(matches!(
                pipeline
                    .resume(&database.db, &run, retry.progress)
                    .await
                    .unwrap(),
                Outcome::Terminated
            ));
        }
        let received = received.lock().unwrap();
        let called = &received[before..];
        assert_eq!(called.len(), if id == 4 { 2 } else { 1 });
        let expected_suffix = if kind == "failure" {
            "failed"
        } else {
            "processed successfully"
        };
        for (endpoint, payload) in called {
            assert_eq!(endpoint, kind);
            assert_eq!(
                payload["content"],
                format!("{} {expected_suffix}", path.display())
            );
        }
        if kind == "success" {
            assert!(!file.exists());
        }
    }
    server.abort();
}

use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};

use super::*;

fn sign(manifest: &[u8]) -> ([u8; 32], Vec<u8>) {
    let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let key = Ed25519KeyPair::from_pkcs8(document.as_ref()).unwrap();
    (
        key.public_key().as_ref().try_into().unwrap(),
        key.sign(manifest).as_ref().to_vec(),
    )
}

#[test]
fn authenticates_the_manifest_and_binds_the_checksum_to_the_asset() {
    let asset = "facade-v99.1.0-linux-x86_64.zip";
    let manifest = format!("{:x}  {asset}\n", Sha256::digest(b"archive"));
    let (key, signature) = sign(manifest.as_bytes());
    let expected: [u8; 32] = Sha256::digest(b"archive").into();
    assert_eq!(
        verified_checksum(&key, manifest.as_bytes(), &signature, asset),
        Ok(expected)
    );
    assert!(
        verified_checksum(
            &key,
            manifest.as_bytes(),
            &signature,
            "facade-v99.2.0-linux-x86_64.zip"
        )
        .is_err()
    );
    assert!(verified_checksum(&key, b"modified", &signature, asset).is_err());
}

#[cfg(windows)]
#[test]
fn windows_replaces_a_running_executable() {
    use std::{io::Write, thread, time::Instant};

    const READY: &str = "FACADE_UPDATE_TEST_CHILD_READY";
    if let Some(ready) = env::var_os(READY) {
        fs::write(ready, b"ready").unwrap();
        thread::sleep(Duration::from_secs(15));
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("facade.exe");
    let ready = directory.path().join("ready");
    fs::copy(env::current_exe().unwrap(), &executable).unwrap();
    let mut replacement = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
    replacement.write_all(b"new executable bytes").unwrap();
    let mut process = std::process::Command::new(&executable)
        .args([
            "--exact",
            "helper::update::archive::tests::windows_replaces_a_running_executable",
        ])
        .env(READY, &ready)
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !ready.is_file() && started.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(20));
    }
    let result = ready
        .is_file()
        .then(|| replace_executable(replacement.into_temp_path(), &executable));
    let _ = process.kill();
    process.wait().unwrap();
    result
        .expect("the copied executable did not start")
        .unwrap();
    assert_eq!(fs::read(&executable).unwrap(), b"new executable bytes");
    assert!(directory.path().join(".facade-previous.exe").is_file());
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires loopback sockets"]
async fn signed_update_preserves_config_and_history() {
    use axum::{Router, extract::Path as RequestPath, http::StatusCode, routing::get};
    use std::{io::Write, sync::Arc};
    use zip::{ZipWriter, write::SimpleFileOptions};

    let target = tempfile::tempdir().unwrap();
    let prefix = target.path();
    let binary_path = prefix.join("bin/facade");
    let config = prefix.join("config.toml");
    let state = prefix.join("config.sqlite3");
    fs::create_dir_all(prefix.join("bin")).unwrap();
    fs::create_dir_all(prefix.join("share/facade")).unwrap();
    fs::write(&binary_path, b"old binary").unwrap();
    fs::write(&config, b"user configuration").unwrap();
    fs::write(&state, b"user history").unwrap();
    assert!(Install::find(binary_path.clone()).unwrap().is_none());
    fs::write(prefix.join("share/facade/install-kind"), "archive-v1\n").unwrap();
    let install = Install::find(binary_path.clone()).unwrap().unwrap();

    let version = Version::parse("99.1.0").unwrap();
    let entry = b"#!/bin/sh\nprintf 'facade 99.1.0\\n'\n";
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in [
        ("facade", entry.as_slice()),
        ("config.example.toml", b"example"),
    ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    let zip = zip.finish().unwrap().into_inner();
    let name = asset_name("v99.1.0").unwrap();
    let manifest = format!("{:x}  {name}\n", Sha256::digest(&zip)).into_bytes();
    let (key, signature) = sign(&manifest);
    let assets = Arc::new((manifest, signature, zip, name.clone()));
    let app = Router::new().route(
        "/{case}/{name}",
        get({
            let assets = Arc::clone(&assets);
            move |RequestPath((case, name)): RequestPath<(String, String)>| {
                let assets = Arc::clone(&assets);
                async move {
                    match name.as_str() {
                        "SHA256SUMS" => Ok(assets.0.clone()),
                        "SHA256SUMS.sig" => Ok(assets.1.clone()),
                        name if name == assets.3 && case == "tampered" => Ok(b"tampered".to_vec()),
                        name if name == assets.3 => Ok(assets.2.clone()),
                        _ => Err(StatusCode::NOT_FOUND),
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    let client = Client::builder().no_proxy().build().unwrap();

    let failure = install
        .apply_from(&client, &format!("{base}/tampered"), &name, &key, &version)
        .await
        .unwrap_err();
    assert!(failure.contains("checksum"));
    assert_eq!(fs::read(&binary_path).unwrap(), b"old binary");
    install
        .apply_from(&client, &format!("{base}/valid"), &name, &key, &version)
        .await
        .unwrap();
    assert_eq!(fs::read(&binary_path).unwrap(), entry);
    assert_eq!(fs::read(&config).unwrap(), b"user configuration");
    assert_eq!(fs::read(&state).unwrap(), b"user history");
    server.abort();
}

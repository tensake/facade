use std::{fs::OpenOptions, path::Path, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};

pub(crate) async fn start(config: &Path, port: u16, verbose: bool) -> Result<(), String> {
    let config = std::path::absolute(config).map_err(|err| err.to_string())?;
    let log_path = facade::db::path_for_config(&config).with_extension("log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|err| format!("could not open {}: {err}", log_path.display()))?;
    let executable = std::env::current_exe().map_err(|err| err.to_string())?;
    let mut command = Command::new(executable);
    command
        .arg("start")
        .arg("--config")
        .arg(&config)
        .arg("--port")
        .arg(port.to_string())
        .env(facade::BACKGROUND_READY, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log));
    if verbose {
        command.arg("-v");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    let mut child = command
        .spawn()
        .map_err(|err| format!("could not start background daemon: {err}"))?;
    let stdout = child
        .stdout
        .take()
        .expect("background daemon stdout is piped");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let confirmed = timeout(Duration::from_secs(20), reader.read_line(&mut line)).await;
    if !matches!(confirmed, Ok(Ok(_))) || line.trim() != "ready" {
        let _ = child.kill().await;
        return Err(format!(
            "background daemon did not start; see {}",
            log_path.display()
        ));
    }
    println!(
        "Daemon started on 127.0.0.1:{port} (PID {}). Log {}",
        child.id().unwrap_or_default(),
        log_path.display()
    );
    Ok(())
}

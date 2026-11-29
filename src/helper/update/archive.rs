use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use reqwest::Client;
use ring::signature::{ED25519, UnparsedPublicKey};
use semver::Version;
use sha2::{Digest, Sha256};
use tempfile::{Builder, TempPath};
use zip::ZipArchive;

const ARCHIVE_LIMIT: usize = 64 * 1024 * 1024;
const BINARY_LIMIT: u64 = 96 * 1024 * 1024;

pub(super) struct Install {
    executable: PathBuf,
    prefix: PathBuf,
}

impl Install {
    pub(super) fn find(executable: PathBuf) -> Result<Option<Self>, String> {
        if executable
            .file_name()
            .is_none_or(|name| name != binary_name().as_str())
        {
            return Ok(None);
        }
        let Some((bin, prefix)) = executable
            .parent()
            .and_then(|bin| bin.parent().map(|prefix| (bin, prefix)))
        else {
            return Ok(None);
        };
        if bin.file_name().is_none_or(|name| name != "bin") {
            return Ok(None);
        }
        let marker = prefix.join("share/facade/install-kind");
        match fs::read_to_string(&marker) {
            Ok(kind) if kind.trim() == "archive-v1" => Ok(Some(Self {
                prefix: prefix.to_owned(),
                executable,
            })),
            Ok(_) => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("could not read {}: {err}", marker.display())),
        }
    }

    pub(super) async fn apply(&self, tag: &str, version: &Version) -> Result<(), String> {
        let key = option_env!("FACADE_RELEASE_PUBLIC_KEY")
            .ok_or("this binary has no release verification key")?;
        let mut public_key = [0; 32];
        hex::decode_to_slice(key, &mut public_key).map_err(|_| "invalid embedded release key")?;
        let name = asset_name(tag)?;
        let base = format!("{}/releases/download/{tag}", super::REPOSITORY);
        let client = Client::builder()
            .https_only(true)
            .timeout(Duration::from_secs(90))
            .user_agent(concat!("facade/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| err.to_string())?;
        self.apply_from(&client, &base, &name, &public_key, version)
            .await
    }

    async fn apply_from(
        &self,
        client: &Client,
        base: &str,
        name: &str,
        public_key: &[u8; 32],
        version: &Version,
    ) -> Result<(), String> {
        let _lock = self.lock()?;
        let checksums = download(client, base, "SHA256SUMS", 16 * 1024).await?;
        let signature = download(client, base, "SHA256SUMS.sig", 64).await?;
        let expected = verified_checksum(public_key, &checksums, &signature, name)?;
        let archive = download(client, base, name, ARCHIVE_LIMIT).await?;
        let actual: [u8; 32] = Sha256::digest(&archive).into();
        if actual != expected {
            return Err("release archive checksum does not match the signed manifest".into());
        }
        let staged = self.stage(&archive)?;
        check_version(&staged, version).await?;
        replace_executable(staged, &self.executable)
            .map_err(|err| format!("could not replace {}: {err}", self.executable.display()))
    }

    fn lock(&self) -> Result<File, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.prefix.join("share/facade/update.lock"))
            .map_err(|err| format!("could not open update lock: {err}"))?;
        file.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => "another Facade update is in progress".into(),
            TryLockError::Error(err) => format!("could not lock installation: {err}"),
        })?;
        Ok(file)
    }

    fn stage(&self, archive: &[u8]) -> Result<TempPath, String> {
        let mut archive = ZipArchive::new(Cursor::new(archive)).map_err(|err| err.to_string())?;
        if archive.len() > 64 {
            return Err("release archive has too many entries".into());
        }
        let name = binary_name();
        let entry = archive.by_name(&name).map_err(|err| err.to_string())?;
        let size = entry.size();
        if !entry.is_file() || size == 0 || size > BINARY_LIMIT {
            return Err(format!("invalid executable {name:?} in release archive"));
        }
        let bin = self
            .executable
            .parent()
            .ok_or("executable has no bin directory")?;
        let mut binary = Builder::new()
            .suffix(env::consts::EXE_SUFFIX)
            .tempfile_in(bin)
            .map_err(|err| err.to_string())?;
        let written = io::copy(&mut entry.take(BINARY_LIMIT + 1), &mut binary)
            .map_err(|err| err.to_string())?;
        if written != size {
            return Err("release executable size does not match its metadata".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            binary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o755))
                .map_err(|err| err.to_string())?;
        }

        binary.as_file().sync_all().map_err(|err| err.to_string())?;
        Ok(binary.into_temp_path())
    }
}

#[cfg(test)]
mod tests;

async fn check_version(binary: &Path, version: &Version) -> Result<(), String> {
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| "the downloaded executable did not report its version")?
        .map_err(|err| format!("cannot run the downloaded executable on this system: {err}"))?;
    if !output.status.success()
        || String::from_utf8_lossy(&output.stdout).trim() != format!("facade {version}")
    {
        return Err("the downloaded executable did not report the expected version".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_executable(binary: TempPath, path: &Path) -> io::Result<()> {
    binary.persist(path).map_err(|err| err.error)
}

#[cfg(windows)]
fn replace_executable(binary: TempPath, path: &Path) -> io::Result<()> {
    let backup = path.with_file_name(".facade-previous.exe");
    match fs::remove_file(&backup) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(io::Error::other(format!(
                "could not remove {}: {err}. Stop any older Facade daemon and retry",
                backup.display()
            )));
        }
    }
    // Windows allows moving an in-use executable aside but keeps it locked until exit.
    fs::rename(path, &backup)?;
    if let Err(err) = binary.persist(path) {
        fs::rename(&backup, path).map_err(|restore| {
            io::Error::other(format!(
                "{}; could not restore the previous executable from {}: {restore}",
                err.error,
                backup.display()
            ))
        })?;
        return Err(err.error);
    }
    Ok(())
}

fn binary_name() -> String {
    format!("facade{}", env::consts::EXE_SUFFIX)
}

fn asset_name(tag: &str) -> Result<String, String> {
    match (env::consts::OS, env::consts::ARCH) {
        (os @ ("linux" | "windows"), arch @ ("x86_64" | "aarch64")) => {
            Ok(format!("facade-{tag}-{os}-{arch}.zip"))
        }
        _ => Err("archive updates are available for Linux and Windows on x86-64 and ARM64".into()),
    }
}

fn verified_checksum(
    public_key: &[u8; 32],
    checksums: &[u8],
    signature: &[u8],
    asset: &str,
) -> Result<[u8; 32], String> {
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(checksums, signature)
        .map_err(|_| "invalid release manifest signature")?;
    let text = std::str::from_utf8(checksums).map_err(|err| err.to_string())?;
    let mut matches = text
        .lines()
        .filter_map(|line| line.split_once("  "))
        .filter(|(_, name)| *name == asset);
    let (hash, _) = matches
        .next()
        .ok_or("the signed manifest has no archive for this version and platform")?;
    if matches.next().is_some() {
        return Err("the signed manifest lists the same archive more than once".into());
    }
    let mut expected = [0; 32];
    hex::decode_to_slice(hash, &mut expected).map_err(|_| "invalid release checksum")?;
    Ok(expected)
}

async fn download(
    client: &Client,
    base: &str,
    name: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut response = client
        .get(format!("{base}/{name}"))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|err| format!("could not download {name}: {err}"))?;
    let oversized = || format!("release asset {name} exceeds its size limit");
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        return Err(oversized());
    }
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("could not read {name}: {err}"))?
    {
        if chunk.len() > limit - data.len() {
            return Err(oversized());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

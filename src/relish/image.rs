//! `relish image download` and `relish image write`: published appliance
//! OS builds on the operator's machine (docs/plans/2026-10-01-plan-
//! appliance-product.md, W3).
//!
//! `download` trusts nothing it hasn't checked: the channel's signature
//! against the release keys this relish carries (or, with `--key`, only
//! the operator's lab key: [`ChannelTrust`]), each architecture's
//! `SHA256SUMS` against the channel, and every file against `SHA256SUMS`
//! as it streams to disk (`crate::os`). The layout it writes is what a
//! netboot server serves: `<dir>/<arch>/` with iPXE in `netboot/`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::os::{OsChannel, OsError, SumsEntry};
use crate::relish::RelishError;
use crate::relish::netboot::Arch;
use crate::relish::output::{OutputFormat, print_output, progress};
use crate::upgrade::signing::PublicKey;

/// Where the newest OS release is named.
pub const CHANNEL_URL: &str =
    "https://github.com/reliaburger/reliaburger/releases/download/os-channel/os-channel.json";

/// How long a download waits to connect to the release server.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a download waits for the server's next bytes before it gives
/// up on a stalled server.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Which files of a release `download` fetches.
pub fn wanted(entries: &[SumsEntry], version: &str, everything: bool) -> Vec<String> {
    entries
        .iter()
        .map(|entry| entry.name.clone())
        .filter(|name| {
            everything
                || *name == format!("reliaburger-os_{version}.raw.zst")
                || *name == format!("reliaburger-os-installer_{version}.efi")
                || name.starts_with("ipxe-")
                || name == "boot.ipxe"
        })
        .collect()
}

/// Where a release file goes under `<dir>/<arch>/`: iPXE and its script in
/// `netboot/`, the rest beside `SHA256SUMS`.
pub fn local_path(arch_dir: &Path, name: &str) -> PathBuf {
    if name.starts_with("ipxe-") || name == "boot.ipxe" {
        arch_dir.join("netboot").join(name)
    } else {
        arch_dir.join(name)
    }
}

/// The release URL beside the channel: `…/releases/download/<tag>/<file>`.
pub fn asset_url(channel_url: &str, tag: &str, file: &str) -> Result<String, RelishError> {
    let base = channel_url
        .rsplit_once("/os-channel/")
        .map(|(base, _)| base)
        .ok_or_else(|| {
            failed("the channel URL isn't …/releases/download/os-channel/os-channel.json")
        })?;
    Ok(format!("{base}/{tag}/{file}"))
}

/// A `--channel` URL. An empty one, from an unset shell variable, is
/// refused here rather than by the HTTP client, which said only "builder
/// error" (#2604).
pub fn parse_channel_url(url: &str) -> Result<String, String> {
    if url.trim().is_empty() {
        return Err(
            "the channel URL is empty (an unset shell variable?); leave --channel out for the published channel"
                .to_string(),
        );
    }
    Ok(url.to_string())
}

/// An architecture `--arch` names, by its directory name (`x86_64` or
/// `aarch64`).
pub fn parse_arch(name: &str) -> Result<Arch, String> {
    Arch::ALL
        .into_iter()
        .find(|arch| arch.directory() == name)
        .ok_or_else(|| format!("unknown architecture {name} ({})", known_names()))
}

/// Which architectures to fetch from a release that offers `offered`:
/// every one relish knows unless `requested` narrows it. The operator's
/// machine is rarely the architecture of the machines it serves (an arm64
/// laptop netbooting x86_64 boxes), so the default doesn't guess.
pub fn select_architectures(
    offered: &[String],
    requested: &[Arch],
    version: &str,
) -> Result<Vec<Arch>, RelishError> {
    let is_offered = |arch: Arch| offered.iter().any(|name| name == arch.directory());
    if let Some(missing) = requested.iter().find(|arch| !is_offered(**arch)) {
        return Err(failed(&format!(
            "OS {version} has no {} build",
            missing.directory()
        )));
    }
    let chosen: Vec<Arch> = Arch::ALL
        .into_iter()
        .filter(|arch| is_offered(*arch) && (requested.is_empty() || requested.contains(arch)))
        .collect();
    if chosen.is_empty() {
        return Err(failed(&format!(
            "OS {version} has no {} build",
            known_names()
        )));
    }
    Ok(chosen)
}

/// What `relish image download` answers: the release, and every file it
/// checked into place.
#[derive(Debug, Clone, Serialize)]
pub struct Downloaded {
    pub directory: PathBuf,
    pub version: String,
    pub architectures: Vec<DownloadedArch>,
}

/// One architecture's build, saved in `<directory>/<arch>/`.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadedArch {
    pub arch: String,
    /// The GitHub release the files came from.
    pub tag: String,
    pub files: Vec<DownloadedFile>,
}

/// One file of a build, checked against the signed `SHA256SUMS`.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadedFile {
    pub name: String,
    pub path: PathBuf,
    /// How much was fetched; `None` when a checked copy was already there.
    pub fetched_bytes: Option<u64>,
}

impl std::fmt::Display for Downloaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.architectures.iter().map(|a| a.arch.as_str()).collect();
        let paths: Vec<String> = self
            .architectures
            .iter()
            .map(|a| format!("{}/", self.directory.join(&a.arch).display()))
            .collect();
        writeln!(
            f,
            "Saved {} under {} ({})",
            names.join(" and "),
            self.directory.display(),
            paths.join(", ")
        )
    }
}

/// What `relish image write` answers.
#[derive(Debug, Clone, Serialize)]
pub struct Written {
    pub image: PathBuf,
    pub device: PathBuf,
    pub bytes: u64,
}

impl std::fmt::Display for Written {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "wrote {} MB to {}",
            self.bytes / 1_000_000,
            self.device.display()
        )
    }
}

/// "x86_64 or aarch64".
fn known_names() -> String {
    let names: Vec<&str> = Arch::ALL.iter().map(|arch| arch.directory()).collect();
    names.join(" or ")
}

/// The keys an OS channel's signature is checked against.
///
/// By default, the release keys this relish carries. `--key <PEM>` swaps
/// them for one Ed25519 public key, such as the throwaway key a CI lab
/// build signs its lab channel with. It replaces rather than adds, so a
/// lab run reads only its own build's channel, and every command that
/// uses it says so on stderr ([`ChannelTrust::warning`]).
#[derive(Debug, Clone)]
pub struct ChannelTrust {
    keys: Vec<PublicKey>,
    /// The `--key` file, when there is one.
    operator_key: Option<PathBuf>,
}

impl ChannelTrust {
    /// The release keys, or only the key in `key_file` when it's given.
    pub fn from_key_file(key_file: Option<&Path>) -> Result<Self, RelishError> {
        let Some(path) = key_file else {
            let keys = crate::upgrade::keys::release_keys(&Default::default())
                .map_err(|e| failed(&e.to_string()))?;
            return Ok(Self {
                keys,
                operator_key: None,
            });
        };
        let pem = std::fs::read_to_string(path)
            .map_err(|e| failed(&format!("--key {}: {e}", path.display())))?;
        let key = crate::upgrade::signing::parse_pem_public_key(&pem).map_err(|e| {
            failed(&format!(
                "--key {} isn't an Ed25519 public key in PEM ({e})",
                path.display()
            ))
        })?;
        Ok(Self {
            keys: vec![key],
            operator_key: Some(path.to_path_buf()),
        })
    }

    /// What to print on stderr before trusting anything: `None` for the
    /// release keys.
    pub fn warning(&self) -> Option<String> {
        self.operator_key.as_ref().map(|path| {
            format!(
                "warning: checking the OS channel against {} instead of the release keys; \
                 use it only for builds you made yourself",
                path.display()
            )
        })
    }

    /// Which key vouched for a channel, for the line that reports it.
    pub fn checked_against(&self) -> String {
        match &self.operator_key {
            None => "the release key".to_string(),
            Some(path) => format!("the key in {}, not a release key", path.display()),
        }
    }

    /// Only `keys`, as if `--key` had named one.
    #[cfg(test)]
    pub(crate) fn from_keys(keys: Vec<PublicKey>) -> Self {
        Self {
            keys,
            operator_key: Some(PathBuf::from("test-key.pem")),
        }
    }

    /// Parse a release's `SHA256SUMS` (`name`) only if `signature` is one
    /// of these keys' over exactly `bytes`.
    pub fn verify_sums(
        &self,
        name: &str,
        bytes: &[u8],
        signature: &[u8],
    ) -> Result<Vec<SumsEntry>, RelishError> {
        crate::os::signed_sums(name, bytes, signature, &self.keys).map_err(|error| {
            match (&error, &self.operator_key) {
                (OsError::SumsSignature { .. }, Some(path)) => failed(&format!(
                    "{name}'s signature doesn't match the key in {}",
                    path.display()
                )),
                (OsError::SumsSignature { .. }, None) => failed(&format!(
                    "{error} (a CI lab build? pass --key with that build's signing key)"
                )),
                _ => failed(&error.to_string()),
            }
        })
    }

    /// Parse `bytes` only if `signature` is one of these keys' over them.
    pub fn verify(&self, bytes: &[u8], signature: &[u8]) -> Result<OsChannel, RelishError> {
        OsChannel::verified(bytes, signature, &self.keys).map_err(|error| {
            match (&error, &self.operator_key) {
                (OsError::ChannelSignature, Some(path)) => failed(&format!(
                    "the OS channel's signature doesn't match the key in {}",
                    path.display()
                )),
                (OsError::ChannelSignature, None) => failed(&format!(
                    "{error} (a CI lab build's channel? pass --key with that build's signing key)"
                )),
                _ => failed(&error.to_string()),
            }
        })
    }
}

/// `relish image download`: fetch and verify the newest build for each
/// architecture in `requested`, or for every one the release offers when
/// `requested` is empty.
pub async fn download(
    channel_url: &str,
    requested: &[Arch],
    directory: &Path,
    everything: bool,
    trust: &ChannelTrust,
    output: OutputFormat,
) -> Result<(), RelishError> {
    if let Some(warning) = trust.warning() {
        eprintln!("relish image download: {warning}");
    }
    let client = download_client(CONNECT_TIMEOUT, IDLE_TIMEOUT)?;
    let channel_bytes = fetch(&client, channel_url).await?;
    let signature = fetch(&client, &format!("{channel_url}.sig")).await?;
    let channel = trust.verify(&channel_bytes, &signature)?;
    let offered: Vec<String> = channel.architectures.keys().cloned().collect();
    let chosen = select_architectures(&offered, requested, &channel.version)?;
    let mut architectures = Vec::new();
    for arch in &chosen {
        architectures.push(
            download_arch(
                &client,
                channel_url,
                &channel,
                *arch,
                directory,
                everything,
                trust,
                output,
            )
            .await?,
        );
    }
    print_output(
        &Downloaded {
            directory: directory.to_path_buf(),
            version: channel.version,
            architectures,
        },
        output,
    )
}

/// Fetch and verify one architecture's build into `<directory>/<arch>/`.
#[allow(clippy::too_many_arguments)]
async fn download_arch(
    client: &reqwest::Client,
    channel_url: &str,
    channel: &OsChannel,
    arch: Arch,
    directory: &Path,
    everything: bool,
    trust: &ChannelTrust,
    output: OutputFormat,
) -> Result<DownloadedArch, RelishError> {
    let arch = arch.directory();
    let entry = channel
        .architectures
        .get(arch)
        .ok_or_else(|| failed(&format!("OS {} has no {arch} build", channel.version)))?;
    let sums = fetch(client, &asset_url(channel_url, &entry.tag, &entry.sums)?).await?;
    let sums_signature = fetch(
        client,
        &asset_url(channel_url, &entry.tag, &format!("{}.sig", entry.sums))?,
    )
    .await?;
    let entries = channel
        .verified_sums(arch, &sums)
        .map_err(|e| failed(&e.to_string()))?;

    let arch_dir = directory.join(arch);
    tokio::fs::create_dir_all(arch_dir.join("netboot")).await?;
    tokio::fs::write(arch_dir.join(&entry.sums), &sums).await?;
    tokio::fs::write(
        arch_dir.join(format!("{}.sig", entry.sums)),
        &sums_signature,
    )
    .await?;
    progress(
        output,
        format!(
            "OS {} for {arch} ({}), checked against {}",
            channel.version,
            entry.tag,
            trust.checked_against()
        ),
    );
    let mut files = Vec::new();
    for name in wanted(&entries, &channel.version, everything) {
        let expected = entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.sha256.clone())
            .unwrap_or_default();
        let path = local_path(&arch_dir, &name);
        if path.is_file() && sha256_file_off_runtime(&path).await? == expected {
            progress(output, format!("  {name}: already here"));
            files.push(DownloadedFile {
                name,
                path,
                fetched_bytes: None,
            });
            continue;
        }
        let url = asset_url(channel_url, &entry.tag, &name)?;
        let bytes = stream_to(client, &url, &path).await?;
        let actual = sha256_file_off_runtime(&path).await?;
        if let Err(e) = crate::os::check_asset(&entries, &entry.sums, &name, &actual) {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(failed(&e.to_string()));
        }
        progress(
            output,
            format!("  {name}: {} MB, checked", bytes / 1_000_000),
        );
        files.push(DownloadedFile {
            name,
            path,
            fetched_bytes: Some(bytes),
        });
    }
    Ok(DownloadedArch {
        arch: arch.to_string(),
        tag: entry.tag.clone(),
        files,
    })
}

/// The client for release downloads: it gives up on a connection after
/// `connect`, and on a server that sends nothing for `idle`. There's no
/// limit on the whole download: an image is hundreds of MB, and a slow
/// link may take an hour over it.
pub(crate) fn download_client(
    connect: Duration,
    idle: Duration,
) -> Result<reqwest::Client, RelishError> {
    crate::http_client::builder()
        .user_agent("relish")
        .connect_timeout(connect)
        // Per read, not per request: it restarts with every chunk.
        .read_timeout(idle)
        .build()
        .map_err(|e| failed(&e.to_string()))
}

/// A failed request or body read, saying what timed out if something did.
fn request_failed(url: &str, error: &reqwest::Error) -> RelishError {
    if error.is_timeout() && error.is_connect() {
        failed(&format!("{url}: timed out connecting to the server"))
    } else if error.is_timeout() {
        failed(&format!(
            "{url}: timed out waiting for the server to send more"
        ))
    } else {
        failed(&format!("{url}: {error}"))
    }
}

pub(crate) async fn fetch(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, RelishError> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| request_failed(url, &e))?;
    if !response.status().is_success() {
        return Err(failed(&format!("{url}: {}", response.status())));
    }
    Ok(response
        .bytes()
        .await
        .map_err(|e| request_failed(url, &e))?
        .to_vec())
}

/// Fetch `url` whole, refusing a body larger than `limit` bytes: for the
/// small signed files a check reads, where a host that sends far more is
/// wrong, and holding it all in memory would be too.
pub(crate) async fn fetch_capped(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
) -> Result<Vec<u8>, RelishError> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| request_failed(url, &e))?;
    if !response.status().is_success() {
        return Err(failed(&format!("{url}: {}", response.status())));
    }
    let too_large = || failed(&format!("{url}: larger than {limit} bytes"));
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| request_failed(url, &e))?;
        if body.len() + chunk.len() > limit {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Stream `url` to a temporary file beside `path`, then rename it.
async fn stream_to(client: &reqwest::Client, url: &str, path: &Path) -> Result<u64, RelishError> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| request_failed(url, &e))?;
    if !response.status().is_success() {
        return Err(failed(&format!("{url}: {}", response.status())));
    }
    let temporary = path.with_extension("part");
    use tokio::io::AsyncWriteExt as _;
    let mut file = tokio::fs::File::create(&temporary).await?;
    let mut stream = response.bytes_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| request_failed(url, &e))?;
        file.write_all(&chunk).await?;
        total += chunk.len() as u64;
    }
    file.sync_all().await?;
    tokio::fs::rename(&temporary, path).await?;
    Ok(total)
}

/// [`sha256_file`] on the blocking pool: an OS image is over a gigabyte,
/// and hashing it inline would hold up the runtime's other work.
async fn sha256_file_off_runtime(path: &Path) -> std::io::Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || sha256_file(&path))
        .await
        .map_err(std::io::Error::other)?
}

/// The hex SHA-256 of a file, read in 1 MiB pieces (disk images are
/// bigger than some machines' memory).
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// `relish image write`: copy a disk image (decompressing `.zst`) onto a
/// device, such as a disk you install the appliance on directly or a stick
/// to run it from. Everything on the device is lost.
pub fn write(image: &Path, device: &Path, confirmed: bool) -> Result<Written, RelishError> {
    if !confirmed {
        return Err(failed(&format!(
            "this erases everything on {}; run again with --yes if that's what you want",
            device.display()
        )));
    }
    let source = std::fs::File::open(image)?;
    let mut reader: Box<dyn Read> = if image.extension().is_some_and(|e| e == "zst") {
        Box::new(
            ruzstd::decoding::StreamingDecoder::new(std::io::BufReader::new(source))
                .map_err(|e| failed(&format!("{}: {e}", image.display())))?,
        )
    } else {
        Box::new(std::io::BufReader::new(source))
    };
    let mut target = std::fs::OpenOptions::new().write(true).open(device)?;
    let mut buffer = vec![0u8; 4 << 20];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        target.write_all(&buffer[..read])?;
        total += read as u64;
    }
    target.sync_all()?;
    Ok(Written {
        image: image.to_path_buf(),
        device: device.to_path_buf(),
        bytes: total,
    })
}

fn failed(message: &str) -> RelishError {
    RelishError::Image(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> SumsEntry {
        SumsEntry {
            sha256: "a".repeat(64),
            name: name.into(),
        }
    }

    #[test]
    fn an_install_needs_the_disk_the_installer_and_ipxe_but_not_the_update_parts() {
        let entries = [
            entry("reliaburger-os_2026.41.0.raw.zst"),
            entry("reliaburger-os_2026.41.0.efi"),
            entry("reliaburger-os_2026.41.0.usr.ab12.raw.zst"),
            entry("reliaburger-os_2026.41.0.usr-verity.cd34.raw.zst"),
            entry("reliaburger-os-installer_2026.41.0.efi"),
            entry("ipxe-snp-x86_64.efi"),
            entry("ipxe-x86_64.efi"),
            entry("boot.ipxe"),
        ];
        assert_eq!(
            wanted(&entries, "2026.41.0", false),
            [
                "reliaburger-os_2026.41.0.raw.zst",
                "reliaburger-os-installer_2026.41.0.efi",
                "ipxe-snp-x86_64.efi",
                "ipxe-x86_64.efi",
                "boot.ipxe"
            ]
        );
        assert_eq!(wanted(&entries, "2026.41.0", true).len(), entries.len());
    }

    #[test]
    fn files_land_where_a_netboot_server_looks_for_them() {
        let dir = Path::new("/d/x86_64");
        assert_eq!(
            local_path(dir, "boot.ipxe"),
            Path::new("/d/x86_64/netboot/boot.ipxe")
        );
        assert_eq!(
            local_path(dir, "ipxe-snp-x86_64.efi"),
            Path::new("/d/x86_64/netboot/ipxe-snp-x86_64.efi")
        );
        assert_eq!(
            local_path(dir, "reliaburger-os_1.raw.zst"),
            Path::new("/d/x86_64/reliaburger-os_1.raw.zst")
        );
    }

    #[test]
    fn assets_are_fetched_from_the_tag_beside_the_channel() {
        assert_eq!(
            asset_url(CHANNEL_URL, "os-2026.41.0-x86_64", "boot.ipxe").unwrap(),
            "https://github.com/reliaburger/reliaburger/releases/download/os-2026.41.0-x86_64/boot.ipxe"
        );
        assert!(asset_url("https://example.com/channel.json", "t", "f").is_err());
    }

    fn offered(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn by_default_every_architecture_the_release_offers_is_fetched() {
        // An arm64 Mac serving x86_64 machines must not get only its own.
        assert_eq!(
            select_architectures(&offered(&["aarch64", "x86_64"]), &[], "2026.41.0").unwrap(),
            [Arch::X86_64, Arch::Arm64]
        );
        assert_eq!(
            select_architectures(&offered(&["x86_64"]), &[], "2026.41.0").unwrap(),
            [Arch::X86_64]
        );
    }

    #[test]
    fn arch_narrows_the_download_to_the_named_architectures() {
        let both = offered(&["aarch64", "x86_64"]);
        assert_eq!(
            select_architectures(&both, &[Arch::Arm64], "2026.41.0").unwrap(),
            [Arch::Arm64]
        );
        assert_eq!(
            select_architectures(
                &both,
                &[Arch::Arm64, Arch::X86_64, Arch::Arm64],
                "2026.41.0"
            )
            .unwrap(),
            [Arch::X86_64, Arch::Arm64]
        );
    }

    #[test]
    fn an_architecture_the_release_lacks_is_refused() {
        let error = select_architectures(&offered(&["x86_64"]), &[Arch::Arm64], "2026.41.0")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("OS 2026.41.0 has no aarch64 build"),
            "{error}"
        );
        let error = select_architectures(&offered(&["riscv64"]), &[], "2026.41.0")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("OS 2026.41.0 has no x86_64 or aarch64 build"),
            "{error}"
        );
    }

    #[test]
    fn an_unknown_architecture_is_refused_by_name() {
        assert_eq!(parse_arch("x86_64").unwrap(), Arch::X86_64);
        assert_eq!(parse_arch("aarch64").unwrap(), Arch::Arm64);
        assert_eq!(
            parse_arch("riscv64").unwrap_err(),
            "unknown architecture riscv64 (x86_64 or aarch64)"
        );
        assert!(parse_arch("arm64").is_err());
    }

    fn downloaded(arches: &[&str]) -> Downloaded {
        Downloaded {
            directory: PathBuf::from("os"),
            version: "2026.41.0".into(),
            architectures: arches
                .iter()
                .map(|arch| DownloadedArch {
                    arch: arch.to_string(),
                    tag: "os-v2026.41.0".into(),
                    files: vec![DownloadedFile {
                        name: "boot.ipxe".into(),
                        path: Path::new("os").join(arch).join("netboot/boot.ipxe"),
                        fetched_bytes: None,
                    }],
                })
                .collect(),
        }
    }

    #[test]
    fn the_summary_names_each_architecture_saved() {
        assert_eq!(
            downloaded(&["x86_64", "aarch64"]).to_string(),
            "Saved x86_64 and aarch64 under os (os/x86_64/, os/aarch64/)\n"
        );
        assert_eq!(
            downloaded(&["x86_64"]).to_string(),
            "Saved x86_64 under os (os/x86_64/)\n"
        );
    }

    #[test]
    fn a_download_as_data_lists_every_file_and_whether_it_was_fetched() {
        let json = serde_json::to_value(downloaded(&["x86_64"])).unwrap();
        assert_eq!(json["version"], "2026.41.0");
        assert_eq!(json["architectures"][0]["arch"], "x86_64");
        assert_eq!(json["architectures"][0]["tag"], "os-v2026.41.0");
        assert_eq!(
            json["architectures"][0]["files"][0],
            serde_json::json!({
                "name": "boot.ipxe",
                "path": "os/x86_64/netboot/boot.ipxe",
                "fetched_bytes": null
            })
        );
    }

    const LAB_CHANNEL: &[u8] = include_bytes!("../os/testdata/lab/os-channel.json");
    const LAB_SIGNATURE: &[u8] = include_bytes!("../os/testdata/lab/os-channel.json.sig");
    const LAB_KEY_PEM: &str = include_str!("../os/testdata/lab/lab-signing-key.pub.pem");

    #[test]
    fn by_default_a_channel_is_checked_against_the_release_keys_only() {
        let trust = ChannelTrust::from_key_file(None).unwrap();
        assert_eq!(
            trust.keys,
            crate::upgrade::keys::release_keys(&Default::default()).unwrap()
        );
        assert_eq!(trust.warning(), None);
        assert_eq!(trust.checked_against(), "the release key");
    }

    #[test]
    fn without_key_a_lab_channel_is_refused_with_a_pointer_to_key() {
        let trust = ChannelTrust::from_key_file(None).unwrap();
        let error = trust
            .verify(LAB_CHANNEL, LAB_SIGNATURE)
            .unwrap_err()
            .to_string();
        assert!(error.contains("doesn't match a release key"), "{error}");
        assert!(error.contains("--key"), "{error}");
    }

    #[test]
    fn with_the_lab_builds_key_its_channel_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab-signing-key.pub.pem");
        std::fs::write(&path, LAB_KEY_PEM).unwrap();
        let trust = ChannelTrust::from_key_file(Some(&path)).unwrap();
        let channel = trust.verify(LAB_CHANNEL, LAB_SIGNATURE).unwrap();
        assert_eq!(channel.version, "2026.41.8");
        assert_eq!(
            trust.checked_against(),
            format!("the key in {}, not a release key", path.display())
        );
    }

    #[test]
    fn key_replaces_the_release_keys_rather_than_adding_to_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.pem");
        std::fs::write(&path, LAB_KEY_PEM).unwrap();
        let trust = ChannelTrust::from_key_file(Some(&path)).unwrap();
        let lab_key = crate::upgrade::signing::parse_pem_public_key(LAB_KEY_PEM).unwrap();
        assert_eq!(trust.keys, [lab_key]);
    }

    #[test]
    fn with_key_a_channel_signed_by_any_other_key_is_refused_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.pem");
        // Not the key that signed the lab channel.
        std::fs::write(
            &path,
            "-----BEGIN PUBLIC KEY-----\n\
             MCowBQYDK2VwAyEAi3zTXySVFXL+z98nJjP9w9GZqgBsxFYI0PChdhNgzRc=\n\
             -----END PUBLIC KEY-----\n",
        )
        .unwrap();
        let trust = ChannelTrust::from_key_file(Some(&path)).unwrap();
        let error = trust
            .verify(LAB_CHANNEL, LAB_SIGNATURE)
            .unwrap_err()
            .to_string();
        assert!(
            error.ends_with(&format!(
                "the OS channel's signature doesn't match the key in {}",
                path.display()
            )),
            "{error}"
        );
    }

    #[test]
    fn using_key_is_announced_with_a_warning_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.pem");
        std::fs::write(&path, LAB_KEY_PEM).unwrap();
        let trust = ChannelTrust::from_key_file(Some(&path)).unwrap();
        assert_eq!(
            trust.warning().unwrap(),
            format!(
                "warning: checking the OS channel against {} instead of the release keys; \
                 use it only for builds you made yourself",
                path.display()
            )
        );
    }

    #[test]
    fn a_key_file_that_is_missing_or_not_an_ed25519_public_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.pem");
        let error = ChannelTrust::from_key_file(Some(&missing))
            .unwrap_err()
            .to_string();
        assert!(error.contains(&missing.display().to_string()), "{error}");
        let private = dir.path().join("private.pem");
        std::fs::write(&private, LAB_KEY_PEM.replace("PUBLIC KEY", "PRIVATE KEY")).unwrap();
        let error = ChannelTrust::from_key_file(Some(&private))
            .unwrap_err()
            .to_string();
        assert!(error.contains(&private.display().to_string()), "{error}");
        assert!(error.contains("Ed25519 public key"), "{error}");
    }

    #[test]
    fn write_decompresses_zst_and_refuses_without_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let raw: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let compressed = ruzstd::encoding::compress_to_vec(
            &raw[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let image = dir.path().join("disk.raw.zst");
        std::fs::write(&image, compressed).unwrap();
        let device = dir.path().join("device");
        std::fs::write(&device, b"").unwrap();
        assert!(write(&image, &device, false).is_err());
        assert_eq!(std::fs::read(&device).unwrap(), b"");
        let written = write(&image, &device, true).unwrap();
        assert_eq!(written.bytes, raw.len() as u64);
        assert_eq!(written.device, device);
        assert_eq!(std::fs::read(&device).unwrap(), raw);
        assert_eq!(
            Written {
                image: image.clone(),
                device: PathBuf::from("/dev/sdb"),
                bytes: 2_400_000_000,
            }
            .to_string(),
            "wrote 2400 MB to /dev/sdb\n"
        );
    }

    const VERSION: &str = "2026.46.3";
    const TAG: &str = "os-2026.46.3-x86_64";

    /// A release laid out as GitHub serves one
    /// (`…/releases/download/<tag>/<file>`, the channel under `os-channel/`),
    /// signed with a key made for the test and served over local HTTP.
    struct Release {
        root: tempfile::TempDir,
        channel_url: String,
        key_file: PathBuf,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for Release {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl Release {
        /// Where the server reads `name` of the x86_64 build from.
        fn served(&self, name: &str) -> PathBuf {
            self.root
                .path()
                .join("releases/download")
                .join(TAG)
                .join(name)
        }

        fn trust(&self) -> ChannelTrust {
            ChannelTrust::from_key_file(Some(&self.key_file)).unwrap()
        }
    }

    fn install_files() -> Vec<(String, Vec<u8>)> {
        vec![
            (
                format!("reliaburger-os_{VERSION}.raw.zst"),
                b"disk".repeat(4096),
            ),
            (
                format!("reliaburger-os-installer_{VERSION}.efi"),
                b"installer".to_vec(),
            ),
            ("ipxe-snp-x86_64.efi".into(), b"ipxe".to_vec()),
            ("boot.ipxe".into(), b"#!ipxe\n".to_vec()),
            // An update part: in the sums, but an install doesn't need it.
            (
                format!("reliaburger-os_{VERSION}.usr.ab12.raw.zst"),
                b"usr".to_vec(),
            ),
        ]
    }

    /// The PEM `openssl pkey -pubout` writes for an Ed25519 key.
    fn public_key_pem(key: &PublicKey) -> String {
        const SPKI_PREFIX: [u8; 12] = [
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        pem::encode(&pem::Pem::new(
            "PUBLIC KEY",
            [&SPKI_PREFIX[..], key].concat(),
        ))
    }

    fn raw_signature(pkcs8: &[u8], bytes: &[u8]) -> Vec<u8> {
        use base64::Engine as _;
        let signature = crate::upgrade::signing::sign(pkcs8, bytes).unwrap();
        base64::engine::general_purpose::STANDARD
            .decode(signature)
            .unwrap()
    }

    async fn serve_release(files: &[(String, Vec<u8>)]) -> Release {
        let root = tempfile::tempdir().unwrap();
        let (pkcs8, public) = crate::upgrade::signing::generate_keypair().unwrap();
        let tag_dir = root.path().join("releases/download").join(TAG);
        std::fs::create_dir_all(&tag_dir).unwrap();
        let mut sums = String::new();
        for (name, bytes) in files {
            std::fs::write(tag_dir.join(name), bytes).unwrap();
            sums.push_str(&format!(
                "{}  {name}\n",
                crate::upgrade::signing::sha256_hex(bytes)
            ));
        }
        let sums_name = format!("reliaburger-os_{VERSION}.SHA256SUMS");
        std::fs::write(tag_dir.join(&sums_name), &sums).unwrap();
        std::fs::write(
            tag_dir.join(format!("{sums_name}.sig")),
            raw_signature(&pkcs8, sums.as_bytes()),
        )
        .unwrap();
        let channel = serde_json::json!({
            "architectures": {"x86_64": {
                "sums": sums_name,
                "sums_sha256": crate::upgrade::signing::sha256_hex(sums.as_bytes()),
                "tag": TAG,
            }},
            "schema": 1,
            "version": VERSION,
        })
        .to_string();
        let channel_dir = root.path().join("releases/download/os-channel");
        std::fs::create_dir_all(&channel_dir).unwrap();
        std::fs::write(channel_dir.join("os-channel.json"), &channel).unwrap();
        std::fs::write(
            channel_dir.join("os-channel.json.sig"),
            raw_signature(&pkcs8, channel.as_bytes()),
        )
        .unwrap();
        let key_file = root.path().join("signing-key.pub.pem");
        std::fs::write(&key_file, public_key_pem(&public)).unwrap();

        let served = root.path().to_path_buf();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let path = served.join(uri.path().trim_start_matches('/'));
            async move {
                match tokio::fs::read(&path).await {
                    Ok(bytes) => axum::response::IntoResponse::into_response(bytes),
                    Err(_) => axum::response::IntoResponse::into_response(
                        axum::http::StatusCode::NOT_FOUND,
                    ),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Release {
            root,
            channel_url: format!("http://{address}/releases/download/os-channel/os-channel.json"),
            key_file,
            server,
        }
    }

    /// Fetch and check the channel, then run the per-architecture loop.
    async fn download_x86_64(
        release: &Release,
        directory: &Path,
    ) -> Result<DownloadedArch, RelishError> {
        let client = crate::http_client::builder().build().unwrap();
        let trust = release.trust();
        let channel = trust.verify(
            &fetch(&client, &release.channel_url).await?,
            &fetch(&client, &format!("{}.sig", release.channel_url)).await?,
        )?;
        download_arch(
            &client,
            &release.channel_url,
            &channel,
            Arch::X86_64,
            directory,
            false,
            &trust,
            OutputFormat::Json,
        )
        .await
    }

    /// Every file left under `directory`, relative to it.
    fn tree(directory: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut pending = vec![directory.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let relative = path.strip_prefix(directory).unwrap();
                    found.push(relative.display().to_string());
                }
            }
        }
        found.sort();
        found
    }

    #[tokio::test]
    async fn a_download_fetches_and_checks_each_file_an_install_needs_then_reuses_them() {
        let files = install_files();
        let release = serve_release(&files).await;
        let target = tempfile::tempdir().unwrap();

        let first = download_x86_64(&release, target.path()).await.unwrap();
        assert_eq!(first.tag, TAG);
        let fetched: Vec<(&str, Option<u64>)> = first
            .files
            .iter()
            .map(|file| (file.name.as_str(), file.fetched_bytes))
            .collect();
        assert_eq!(
            fetched,
            [
                ("reliaburger-os_2026.46.3.raw.zst", Some(4 * 4096)),
                ("reliaburger-os-installer_2026.46.3.efi", Some(9)),
                ("ipxe-snp-x86_64.efi", Some(4)),
                ("boot.ipxe", Some(7)),
            ]
        );
        for file in &first.files {
            let (_, bytes) = files.iter().find(|(name, _)| *name == file.name).unwrap();
            assert_eq!(&std::fs::read(&file.path).unwrap(), bytes, "{}", file.name);
        }
        // The layout `relish netboot` serves, the signed sums beside it, no
        // update part and no half-written `.part` file.
        assert_eq!(
            tree(target.path()),
            [
                "x86_64/netboot/boot.ipxe",
                "x86_64/netboot/ipxe-snp-x86_64.efi",
                "x86_64/reliaburger-os-installer_2026.46.3.efi",
                "x86_64/reliaburger-os_2026.46.3.SHA256SUMS",
                "x86_64/reliaburger-os_2026.46.3.SHA256SUMS.sig",
                "x86_64/reliaburger-os_2026.46.3.raw.zst",
            ]
        );

        // A second run finds every checked copy in place and fetches none,
        // even if the server would now send something else.
        std::fs::write(release.served("boot.ipxe"), b"changed").unwrap();
        let second = download_x86_64(&release, target.path()).await.unwrap();
        assert!(
            second.files.iter().all(|file| file.fetched_bytes.is_none()),
            "{:?}",
            second.files
        );
    }

    #[tokio::test]
    async fn a_local_copy_that_no_longer_matches_is_fetched_again() {
        let release = serve_release(&install_files()).await;
        let target = tempfile::tempdir().unwrap();
        download_x86_64(&release, target.path()).await.unwrap();
        let script = target.path().join("x86_64/netboot/boot.ipxe");
        std::fs::write(&script, b"truncated").unwrap();

        let again = download_x86_64(&release, target.path()).await.unwrap();
        let refetched: Vec<&str> = again
            .files
            .iter()
            .filter(|file| file.fetched_bytes.is_some())
            .map(|file| file.name.as_str())
            .collect();
        assert_eq!(refetched, ["boot.ipxe"]);
        assert_eq!(std::fs::read(&script).unwrap(), b"#!ipxe\n");
    }

    #[tokio::test]
    async fn a_file_that_does_not_match_the_signed_sums_is_refused_and_removed() {
        let release = serve_release(&install_files()).await;
        // Someone swaps the installer after the sums were signed.
        let installer = format!("reliaburger-os-installer_{VERSION}.efi");
        std::fs::write(release.served(&installer), b"tampered").unwrap();
        let target = tempfile::tempdir().unwrap();

        let error = download_x86_64(&release, target.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(&installer), "{error}");
        let left = tree(target.path());
        assert!(
            !left.iter().any(|path| path.ends_with(&installer)),
            "{left:?}"
        );
        assert!(!left.iter().any(|path| path.ends_with(".part")), "{left:?}");
    }

    #[tokio::test]
    async fn sums_the_channel_does_not_vouch_for_are_refused_before_any_file() {
        let release = serve_release(&install_files()).await;
        let sums = release.served(&format!("reliaburger-os_{VERSION}.SHA256SUMS"));
        let mut text = std::fs::read_to_string(&sums).unwrap();
        text.push_str(&format!("{}  extra.efi\n", "0".repeat(64)));
        std::fs::write(&sums, text).unwrap();
        let target = tempfile::tempdir().unwrap();

        assert!(download_x86_64(&release, target.path()).await.is_err());
        assert!(tree(target.path()).is_empty());
    }

    #[tokio::test]
    async fn a_channel_another_key_signed_downloads_nothing() {
        let release = serve_release(&install_files()).await;
        let (_, other) = crate::upgrade::signing::generate_keypair().unwrap();
        std::fs::write(&release.key_file, public_key_pem(&other)).unwrap();
        let target = tempfile::tempdir().unwrap();

        let error = download(
            &release.channel_url,
            &[],
            target.path(),
            false,
            &release.trust(),
            OutputFormat::Json,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("signature doesn't match the key in"),
            "{error}"
        );
        assert!(tree(target.path()).is_empty());
    }

    #[tokio::test]
    async fn a_file_missing_from_the_release_fails_naming_its_url() {
        let release = serve_release(&install_files()).await;
        std::fs::remove_file(release.served("boot.ipxe")).unwrap();
        let target = tempfile::tempdir().unwrap();

        let error = download_x86_64(&release, target.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(&format!("{TAG}/boot.ipxe")), "{error}");
        assert!(error.contains("404"), "{error}");
    }

    /// A server that accepts every connection, reads the request, sends
    /// `prefix`, then holds the connection open and sends nothing more.
    /// Returns its URL.
    async fn stalling_server(prefix: &'static [u8]) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                // Answer only once the request is in: hyper drops a
                // connection that talks before it has asked anything.
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let _ = stream.write_all(prefix).await;
                held.push(stream);
            }
        });
        (format!("http://{address}/os-channel.json"), server)
    }

    /// Short enough that a stalled test fails fast.
    const SHORT_IDLE: std::time::Duration = std::time::Duration::from_millis(200);

    #[tokio::test]
    async fn a_server_that_accepts_and_never_answers_fails_the_fetch_after_the_idle_timeout() {
        let (url, server) = stalling_server(b"").await;
        let client = download_client(std::time::Duration::from_secs(1), SHORT_IDLE).unwrap();
        let started = std::time::Instant::now();
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), fetch(&client, &url))
            .await
            .expect("the fetch hung on a stalled server")
            .unwrap_err()
            .to_string();
        server.abort();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(error.contains(&url), "{error}");
        assert!(
            error.contains("timed out waiting for the server to send more"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_server_that_stalls_mid_file_fails_the_download_and_leaves_no_file() {
        let (url, server) = stalling_server(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\nthe first few bytes",
        )
        .await;
        let client = download_client(std::time::Duration::from_secs(1), SHORT_IDLE).unwrap();
        let target = tempfile::tempdir().unwrap();
        let path = target.path().join("reliaburger-os.raw.zst");
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            stream_to(&client, &url, &path),
        )
        .await
        .expect("the download hung on a stalled server")
        .unwrap_err()
        .to_string();
        server.abort();
        assert!(
            error.contains("timed out waiting for the server to send more"),
            "{error}"
        );
        assert!(!path.exists(), "a stalled download left {}", path.display());
    }
}

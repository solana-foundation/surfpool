use std::{fs::remove_file, io::Read};

use dialoguer::{Confirm, console::Style, theme::ColorfulTheme};
use flate2::read::GzDecoder;
use futures::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use self_replace::self_replace;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;

use crate::cli::UpdateCommand;

const RELEASES_API_URL: &str = "https://api.github.com/repos/solana-foundation/surfpool/releases";

#[derive(Deserialize, Debug)]
struct Release {
    tag_name: String,
    /// Release title. The rolling `edge` release is titled `Edge <version>`.
    #[serde(default)]
    name: Option<String>,
    assets: Vec<Asset>,
}

impl Release {
    /// Returns the surfpool version this release ships, read from the tag
    /// (`v1.2.3`) or, for tags that are not versions such as `edge`, from an
    /// `Edge <version>` title. Returns `None` when neither holds a version.
    fn version(&self) -> Option<Version> {
        if let Ok(version) = Version::parse(self.tag_name.trim_start_matches('v')) {
            return Some(version);
        }
        self.name
            .as_deref()
            .and_then(|name| name.strip_prefix("Edge "))
            .and_then(|version| Version::parse(version.trim()).ok())
    }
}

#[derive(Deserialize, Debug)]
struct Asset {
    name: String,
    browser_download_url: String,
    /// SHA256 digest computed by GitHub server-side at upload time. Format is
    /// `sha256:<hex>`. Older releases or third-party API responses may omit it.
    #[serde(default)]
    digest: Option<String>,
}

pub async fn handle_update_command(cmd: UpdateCommand) -> Result<(), String> {
    let client = reqwest::Client::new();
    let requested_tag = match (&cmd.version, cmd.edge) {
        (_, true) => Some("edge".to_string()),
        (Some(version), false) => Some(format!("v{}", version.trim_start_matches('v'))),
        (None, false) => None,
    };
    let release_url = match &requested_tag {
        Some(tag) => format!("{RELEASES_API_URL}/tags/{tag}"),
        None => format!("{RELEASES_API_URL}/latest"),
    };
    let response = client
        .get(release_url)
        .header(reqwest::header::USER_AGENT, "surfpool-cli")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(match &requested_tag {
            Some(tag) => format!(
                "No release found for tag '{tag}'; see https://github.com/solana-foundation/surfpool/releases for available releases"
            ),
            None => "No latest release found".to_string(),
        });
    }
    let release: Release = response
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json::<Release>()
        .await
        .map_err(|e| e.to_string())?;

    let current_version: &str = env!("CARGO_PKG_VERSION");
    let current_semver = Version::parse(current_version)
        .map_err(|e| format!("Failed to parse current version: {e}"))?;
    let target_semver = release.version();
    if requested_tag.is_none() && target_semver.is_none() {
        return Err(format!(
            "Failed to parse target version from release tag '{}'",
            release.tag_name
        ));
    }
    let target_label = target_semver
        .as_ref()
        .map(|v| v.to_string())
        .unwrap_or_else(|| release.tag_name.clone());

    if let Some(target) = &target_semver {
        // An explicitly requested release may be older than the current one;
        // only the default "latest" update refuses to downgrade.
        let already_current = if requested_tag.is_some() {
            current_semver == *target
        } else {
            current_semver >= *target
        };
        if already_current {
            let qualifier = if requested_tag.is_some() {
                ""
            } else {
                "the latest "
            };
            println!("Already on {qualifier}version {current_semver}");
            return Ok(());
        }
    }

    let users_asset = get_asset_name()?;
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == users_asset)
        .ok_or_else(|| {
            format!(
                "Release {} has no asset for this platform: {}",
                release.tag_name, users_asset
            )
        })?;
    let browser_download_url = asset.browser_download_url.as_str();

    let expected_digest: Option<[u8; 32]> = match &asset.digest {
        None => {
            eprintln!(
                "Warning: release asset {users_asset} has no checksum, so the integrity of the release cannot be verified"
            );
            None
        }
        Some(d) => match parse_sha256_digest(d) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                eprintln!("Warning: {e}; the integrity of the release cannot be verified");
                None
            }
        },
    };

    if !cmd.skip_confirm {
        let theme = ColorfulTheme {
            defaults_style: Style::new().for_stderr(),
            ..ColorfulTheme::default()
        };

        let confirm = Confirm::with_theme(&theme)
            .with_prompt(format!(
                "Update surfpool from {} to {}",
                current_version, target_label
            ))
            .default(true)
            .interact()
            .map_err(|e| format!("Failed to read confirmation: {e}"))?;

        if !confirm {
            println!("Update cancelled");
            return Ok(());
        }
    }

    println!("Download URL: {}", browser_download_url);
    let response = client
        .get(browser_download_url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let total_size = response.content_length().unwrap_or(0);
    let progress_bar = ProgressBar::new(total_size);
    progress_bar.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})")
            .unwrap()
            .progress_chars("#>-"),
    );

    let mut download: Vec<u8> = Vec::with_capacity(total_size as usize);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        download.extend_from_slice(&chunk);
        progress_bar.set_position(download.len() as u64);
    }
    progress_bar.finish_with_message("Download complete");

    // Roots trust in api.github.com's TLS: the digest comes from the same
    // API response as browser_download_url. Stronger guarantees (signed
    // SHASUMS, GitHub Attestations) tracked in #673.
    if let Some(expected) = expected_digest {
        let actual = Sha256::digest(&download);
        if actual.as_slice() != expected {
            return Err(format!(
                "Checksum verification failed for {}.\n  expected: sha256:{}\n  actual:   sha256:{}",
                users_asset,
                hex::encode(expected),
                hex::encode(actual),
            ));
        }
    }

    let gz = GzDecoder::new(download.as_slice());
    let mut archive = Archive::new(gz);
    let mut binary_data: Option<Vec<u8>> = None;
    for entry in archive.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path().map_err(|e| e.to_string())?;
        if path.file_name().and_then(|n| n.to_str()) == Some(get_binary_name()) {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            binary_data = Some(buf);
            break;
        }
    }

    let binary_data = binary_data
        .ok_or_else(|| format!("Could not find '{}' binary in archive", get_binary_name()))?;

    let temp = std::env::temp_dir().join("surfpool-update");
    std::fs::write(&temp, &binary_data).map_err(|e| e.to_string())?;
    self_replace(&temp).map_err(|e| e.to_string())?;
    remove_file(&temp).ok();
    println!(
        "Surfpool updated from {} to {}",
        current_version, target_label
    );
    Ok(())
}

fn get_asset_name() -> Result<String, String> {
    let users_os = std::env::consts::OS;
    let users_arch = std::env::consts::ARCH;

    match (users_os, users_arch) {
        ("macos", "aarch64") => Ok("surfpool-darwin-arm64.tar.gz".into()),
        ("macos", "x86_64") => Ok("surfpool-darwin-x64.tar.gz".into()),
        ("linux", "x86_64") => Ok("surfpool-linux-x64.tar.gz".into()),
        ("windows", "x86_64") => Ok("surfpool-windows-x64.tar.gz".into()),
        _ => Err(format!("Unsupported platform: {users_os}-{users_arch}")),
    }
}

fn get_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "surfpool.exe"
    } else {
        "surfpool"
    }
}

/// Parses a GitHub release asset digest string of the form `sha256:<hex>` into
/// the raw 32-byte hash. Returns an error for unknown algorithms, non-hex
/// content, or hex that does not decode to 32 bytes.
fn parse_sha256_digest(digest: &str) -> Result<[u8; 32], String> {
    let hex_part = digest
        .strip_prefix("sha256:")
        .ok_or_else(|| format!("unsupported digest algorithm (expected sha256:...): {digest}"))?;
    let bytes =
        hex::decode(hex_part).map_err(|e| format!("invalid hex in digest {digest}: {e}"))?;
    bytes
        .try_into()
        .map_err(|v: Vec<u8>| format!("digest {digest} decodes to {} bytes, expected 32", v.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sha256_digest_accepts_valid_input() {
        let expected = [0xabu8; 32];
        let digest = format!("sha256:{}", hex::encode(expected));
        assert_eq!(parse_sha256_digest(&digest).unwrap(), expected);
    }

    #[test]
    fn parse_sha256_digest_rejects_unknown_algorithm() {
        let err = parse_sha256_digest("sha512:00").unwrap_err();
        assert!(err.contains("unsupported digest algorithm"), "{err}");
    }

    #[test]
    fn parse_sha256_digest_rejects_wrong_length() {
        let err = parse_sha256_digest("sha256:abcd").unwrap_err();
        assert!(err.contains("expected 32"), "{err}");
    }

    #[test]
    fn parse_sha256_digest_rejects_non_hex() {
        let err = parse_sha256_digest("sha256:zzzz").unwrap_err();
        assert!(err.contains("invalid hex"), "{err}");
    }

    fn release(tag_name: &str, name: Option<&str>) -> Release {
        Release {
            tag_name: tag_name.to_string(),
            name: name.map(str::to_string),
            assets: vec![],
        }
    }

    #[test]
    fn release_version_reads_edge_version_from_title() {
        let edge = release("edge", Some("Edge 1.9.1-edge.771"));
        assert_eq!(
            edge.version(),
            Some(Version::parse("1.9.1-edge.771").unwrap())
        );
    }

    #[test]
    fn release_version_is_none_for_unversioned_tag() {
        assert_eq!(release("nightly", Some("Nightly build")).version(), None);
    }

    #[test]
    fn round_trip_hash_matches_parsed_digest() {
        let payload = b"surfpool-test-payload";
        let hash = Sha256::digest(payload);
        let digest = format!("sha256:{}", hex::encode(hash));
        let parsed = parse_sha256_digest(&digest).unwrap();
        assert_eq!(parsed, hash.as_slice());
    }
}

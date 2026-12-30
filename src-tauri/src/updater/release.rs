//! Signed release envelope. Neither a feed URL nor a WebView path is executable.
use super::*;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::signature::{UnparsedPublicKey, ED25519};
use std::fs;

#[derive(Debug, thiserror::Error)]
pub(super) enum Rejection {
    #[error("Invalid update validity period")]
    Time,
    #[error("Not a newer version")]
    Current,
}

#[derive(Deserialize)]
struct Envelope {
    payload: String,
    signature: String,
}

#[derive(Deserialize)]
struct Manifest {
    protocol: u32,
    channel: String,
    issued: u64,
    expires: u64,
    version: String,
    assets: Vec<Asset>,
    pub notes: String,
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    size: u64,
    sha256: String,
}

#[derive(Clone)]
pub(super) struct Target {
    pub version: String,
    pub asset: ReleaseAsset,
    pub raw: String,
    pub issued: u64,
    pub hash: String,
    pub notes: String,
}

pub(super) fn test_key() -> Option<&'static str> {
    option_env!("OMNIREC_TEST_UPDATE_KEY").filter(|v| !v.is_empty())
}

pub(super) fn key() -> Option<&'static str> {
    test_key().or_else(|| option_env!("OMNIREC_UPDATE_PUBLIC_KEY").filter(|v| !v.is_empty()))
}

fn suffix() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("macOS-arm64.dmg"),
        ("windows", "x86_64") => Some("Windows-x64-setup.exe"),
        _ => None,
    }
}

fn authenticate(
    raw: &str,
    public: &str,
    current: &str,
    now: u64,
    suffix: &str,
    test: bool,
) -> Result<Target> {
    let envelope: Envelope = serde_json::from_str(raw)?;
    UnparsedPublicKey::new(&ED25519, STANDARD.decode(public)?)
        .verify(
            envelope.payload.as_bytes(),
            &STANDARD.decode(&envelope.signature)?,
        )
        .map_err(|_| anyhow::anyhow!("Invalid update signature"))?;
    let m: Manifest = serde_json::from_str(&envelope.payload)?;
    ensure!(
        m.protocol == 1
            && m.issued <= now + 300
            && now < m.expires
            && m.expires > m.issued
            && m.expires - m.issued <= 90 * 86400,
        Rejection::Time
    );
    let v = Version::parse(&m.version)?;
    let cur = Version::parse(current)?;
    ensure!(
        v.build.is_empty() && v.cmp_precedence(&cur).is_gt(),
        Rejection::Current
    );
    let preview = !v.pre.is_empty();
    ensure!(
        (!preview || !cur.pre.is_empty())
            && (!test || preview)
            && m.channel == if preview { "preview" } else { "stable" },
        "Wrong release channel"
    );
    let name = format!("OmniRec-v{v}-{suffix}");
    let mut assets = m.assets.iter().filter(|a| a.name == name);
    let a = assets.next().context("Unsupported architecture")?;
    ensure!(
        assets.next().is_none()
            && a.size > 0
            && a.size <= MAX_INSTALLER_BYTES
            && STANDARD.decode(&a.sha256)?.len() == 32,
        "Invalid package metadata"
    );
    Ok(Target {
        version: m.version,
        issued: m.issued,
        hash: a.sha256.clone(),
        raw: raw.into(),
        notes: m.notes,
        asset: ReleaseAsset {
            size: a.size,
            download_url: format!("{RELEASES_URL}/download/v{v}/{name}"),
            name,
        },
    })
}

pub(super) fn verify(raw: &str, current: &str) -> Result<Target> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    authenticate(
        raw,
        key().context("No release key")?,
        current,
        now,
        suffix().context("Unsupported OS")?,
        test_key().is_some(),
    )
}

impl Target {
    pub fn file(&self, dir: &Path) -> PathBuf {
        dir.join(&self.asset.name)
    }
    pub fn validate_file(&self, path: &Path) -> Result<()> {
        ensure!(
            path.symlink_metadata()?.is_file()
                && path.metadata()?.len() == self.asset.size
                && crate::fsutil::file_sha256(path)? == self.hash,
            Notice(text(
                "安装包校验失败，请重新下载或切换线路。",
                "Package verification failed. Download again or switch sources."
            ))
        );
        Ok(())
    }
    pub fn result(
        &self,
        current: &str,
        source: &str,
        history: Vec<ReleaseEntry>,
    ) -> UpdateCheckResult {
        let version = &self.version;
        let mut releases = vec![ReleaseEntry {
            version: version.clone(),
            published_at: String::new(),
            prerelease: version.contains('-'),
            url: format!("{RELEASES_URL}/tag/v{version}"),
            notes: parse_release_notes(&self.notes),
            assets: vec![self.asset.clone()],
        }];
        releases.extend(history.into_iter().filter(|r| {
            parse_version(&r.version)
                .zip(parse_version(version))
                .is_some_and(|(v, t)| v < t)
        }));
        let mut result = build_result(current, source, releases);
        result.installer_asset = Some(self.asset.clone());
        result
    }
    // A reissue may extend expiry, but may never silently replace the same binary.
    pub fn remember(&self, data: &Path) -> Result<()> {
        self.check_trust(data, true)
    }

    pub(super) fn check_trust(&self, data: &Path, persist: bool) -> Result<()> {
        let path = data.join(if test_key().is_some() {
            "preview-update.json"
        } else {
            "trusted-update.json"
        });
        if path.try_exists()? {
            let (issued, version, hash): (u64, String, String) =
                serde_json::from_slice(&fs::read(&path)?)?;
            let old = Version::parse(&version)?;
            let new = Version::parse(&self.version)?;
            ensure!(
                self.issued >= issued && (new > old || (new == old && hash == self.hash)),
                "Stale update metadata"
            );
            if self.issued == issued && new == old {
                return Ok(());
            }
        }
        if !persist {
            return Ok(());
        }
        let tmp = tempfile::NamedTempFile::new_in(data)?;
        serde_json::to_writer(&tmp, &(self.issued, &self.version, &self.hash))?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    #[test]
    fn rejects_unsigned_wrong_channel_wrong_arch_expired_and_downgrade() {
        let key = Ed25519KeyPair::from_seed_unchecked(&[3; 32]).unwrap();
        let public = STANDARD.encode(key.public_key().as_ref());
        let payload=serde_json::json!({"protocol":1,"version":"1.0.0-rc.2","channel":"preview","issued":500,"expires":800,"notes":"fix",
            "assets":[{"name":"OmniRec-v1.0.0-rc.2-Windows-x64-setup.exe","size":12,"sha256":STANDARD.encode([1;32])}]}).to_string();
        let raw=serde_json::json!({"signature":STANDARD.encode(key.sign(payload.as_bytes()).as_ref()),"payload":payload}).to_string();
        let suffix = "Windows-x64-setup.exe";
        let current = "1.0.0-rc.1";
        let good = authenticate(&raw, &public, current, 600, suffix, true).unwrap();
        assert_eq!(good.asset.size, 12);
        assert!(authenticate(
            &raw.replace("fix", "bad"),
            &public,
            current,
            600,
            suffix,
            true
        )
        .is_err());
        assert!(authenticate(&raw, &public, current, 800, suffix, true).is_err());
        assert!(authenticate(&raw, &public, current, 600, "macOS-arm64.dmg", true).is_err());
        for v in ["0.9.9", "1.0.0-rc.2", "1.0.0-rc.3"] {
            assert!(authenticate(&raw, &public, v, 600, suffix, true).is_err());
        }
        let temp = tempfile::tempdir().unwrap();
        good.remember(temp.path()).unwrap();
        let mut next = good.clone();
        next.version = "1.0.0-rc.3".into();
        next.issued += 1;
        next.check_trust(temp.path(), false).unwrap();
        good.remember(temp.path()).unwrap();
        let mut replay = good.clone();
        replay.issued -= 1;
        assert!(replay.remember(temp.path()).is_err());
        replay.issued += 2;
        replay.hash = "replaced".into();
        assert!(replay.remember(temp.path()).is_err());
        next.remember(temp.path()).unwrap();
        assert!(good.check_trust(temp.path(), false).is_err());
    }
}

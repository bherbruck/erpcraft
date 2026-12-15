//! An SFTP mailbox, as a client: connect to a pinned host, list, read
//! under a limit, delete or rename, and write under a temporary name.
//!
//! - The host key is pinned by its SHA-256 fingerprint; there is no agent
//!   and no known_hosts file. A host that shows another key is refused
//!   before anything is sent, with the key it showed, so a person can
//!   decide whether it changed for a good reason.
//! - The host's addresses must be public (the allow-list of
//!   `erpcraft_core::net`) unless `ERPCRAFT_EDI_ALLOW_PRIVATE=1`. The
//!   address checked is the one connected to, so a name cannot resolve to
//!   a public address for the check and a private one for the connection.
//! - Names the server lists are text to record, never paths: a name with a
//!   slash, a backslash or `..` is skipped.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use erpcraft_kernel::{Error, Result};
use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Preferred, kex};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Set to `1` to let SFTP hosts be private and local addresses, for
/// development and tests.
pub const ALLOW_PRIVATE: &str = "ERPCRAFT_EDI_ALLOW_PRIVATE";

/// How long a connection, a login or one file may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The key exchanges offered, most preferred first, pinned here rather
/// than left to the library's default so that an upgrade cannot quietly
/// change them: the hybrid post-quantum exchange (ML-KEM-768 with X25519)
/// first, so that what is recorded today cannot be decrypted by a quantum
/// computer later, then X25519, then the classic Diffie-Hellman groups for
/// hosts that offer nothing newer. The last two are not exchanges: they
/// ask for extension negotiation and for OpenSSH's strict key exchange,
/// which closes the prefix-truncation attack (Terrapin).
const KEX_ORDER: &[kex::Name] = &[
    kex::MLKEM768X25519_SHA256,
    kex::CURVE25519,
    kex::CURVE25519_PRE_RFC_8731,
    kex::DH_GEX_SHA256,
    kex::DH_G18_SHA512,
    kex::DH_G17_SHA512,
    kex::DH_G16_SHA512,
    kex::DH_G15_SHA512,
    kex::DH_G14_SHA256,
    kex::EXTENSION_SUPPORT_AS_CLIENT,
    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
];

/// Where to connect, and as whom.
#[derive(Clone)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub username: String,
    /// `SHA256:<base64>`, as OpenSSH prints it.
    pub host_key_sha256: String,
    pub secret: Secret,
    pub allow_private: bool,
}

#[derive(Clone)]
pub enum Secret {
    Password(String),
    /// An unencrypted private key in OpenSSH format.
    PrivateKey(String),
}

/// A file of a directory, as the server lists it.
#[derive(Debug, Clone)]
pub struct Listed {
    pub name: String,
    pub size: u64,
}

struct Pinned {
    expected: String,
    /// The fingerprint the host showed, for the error when it differs.
    seen: Arc<Mutex<Option<String>>>,
}

impl client::Handler for Pinned {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            // A certificate is a chain of trust; this pins keys only.
            *self.seen.lock().unwrap_or_else(|p| p.into_inner()) = Some("a certificate".into());
            return Ok(false);
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let matches = same_fingerprint(&fingerprint, &self.expected);
        *self.seen.lock().unwrap_or_else(|p| p.into_inner()) = Some(fingerprint);
        Ok(matches)
    }
}

/// Fingerprints compare without the base64 padding some tools print.
fn same_fingerprint(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('=') == b.trim().trim_end_matches('=')
}

/// A refusal to connect, in words a person acts on; never the secret.
fn failed(what: &str, endpoint: &Endpoint, why: impl std::fmt::Display) -> Error {
    Error::validation(format!(
        "SFTP {}@{}:{}: {what}: {why}",
        endpoint.username, endpoint.host, endpoint.port
    ))
}

/// An open SFTP session on a pinned host.
pub struct Mailbox {
    sftp: SftpSession,
    // Kept so the connection lives as long as the session.
    _ssh: Handle<Pinned>,
}

impl Mailbox {
    pub async fn connect(endpoint: &Endpoint) -> Result<Mailbox> {
        let address = resolve(endpoint).await?;
        let stream = tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect(address))
            .await
            .map_err(|_| failed("connecting", endpoint, "no answer within 30 seconds"))?
            .map_err(|e| failed("connecting", endpoint, e))?;
        let config = Arc::new(client::Config {
            inactivity_timeout: Some(TIMEOUT),
            preferred: Preferred {
                kex: Cow::Borrowed(KEX_ORDER),
                ..Preferred::default()
            },
            ..Default::default()
        });
        let seen = Arc::new(Mutex::new(None));
        let handler = Pinned {
            expected: endpoint.host_key_sha256.clone(),
            seen: seen.clone(),
        };
        let connected =
            tokio::time::timeout(TIMEOUT, client::connect_stream(config, stream, handler)).await;
        let mut ssh = match connected {
            Err(_) => {
                return Err(failed(
                    "connecting",
                    endpoint,
                    "no answer within 30 seconds",
                ));
            }
            Ok(Ok(ssh)) => ssh,
            Ok(Err(error)) => {
                let shown = seen.lock().unwrap_or_else(|p| p.into_inner()).clone();
                return Err(match shown {
                    Some(shown) if !same_fingerprint(&shown, &endpoint.host_key_sha256) => failed(
                        "the host key is not the one pinned",
                        endpoint,
                        format!(
                            "it showed {shown}, the transport expects {}; if the partner \
                             changed its key, set the new one with edi_transport.update",
                            endpoint.host_key_sha256
                        ),
                    ),
                    _ => failed("connecting", endpoint, error),
                });
            }
        };
        let auth = match &endpoint.secret {
            Secret::Password(password) => {
                tokio::time::timeout(
                    TIMEOUT,
                    ssh.authenticate_password(&endpoint.username, password),
                )
                .await
            }
            Secret::PrivateKey(pem) => {
                let key = PrivateKey::from_openssh(pem.trim()).map_err(|_| {
                    failed(
                        "signing in",
                        endpoint,
                        "the private key cannot be read: give an unencrypted key in OpenSSH format",
                    )
                })?;
                let hash = ssh.best_supported_rsa_hash().await.ok().flatten().flatten();
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                tokio::time::timeout(TIMEOUT, ssh.authenticate_publickey(&endpoint.username, key))
                    .await
            }
        };
        match auth {
            Err(_) => {
                return Err(failed(
                    "signing in",
                    endpoint,
                    "no answer within 30 seconds",
                ));
            }
            Ok(Err(error)) => return Err(failed("signing in", endpoint, error)),
            Ok(Ok(result)) if !result.success() => {
                return Err(failed(
                    "signing in",
                    endpoint,
                    "the server refused the credentials",
                ));
            }
            Ok(Ok(_)) => {}
        }
        let channel = ssh
            .channel_open_session()
            .await
            .map_err(|e| failed("opening a channel", endpoint, e))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| failed("starting SFTP", endpoint, e))?;
        let sftp = tokio::time::timeout(TIMEOUT, SftpSession::new(channel.into_stream()))
            .await
            .map_err(|_| failed("starting SFTP", endpoint, "no answer within 30 seconds"))?
            .map_err(|e| failed("starting SFTP", endpoint, e))?;
        Ok(Mailbox { sftp, _ssh: ssh })
    }

    /// The plain files of `dir` whose names are safe to record.
    pub async fn list(&self, dir: &str) -> Result<Vec<Listed>> {
        let entries = self
            .sftp
            .read_dir(dir)
            .await
            .map_err(|e| Error::validation(format!("SFTP: listing {dir}: {e}")))?;
        let mut files: Vec<Listed> = entries
            .filter(|entry| entry.file_type().is_file())
            .filter_map(|entry| {
                let name = entry.file_name().to_string();
                safe_name(&name).then(|| Listed {
                    name,
                    size: entry.metadata().len(),
                })
            })
            .collect();
        files.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(files)
    }

    /// The bytes of a file, refused once more than `limit` arrive, however
    /// large the server said it was.
    pub async fn read(&self, dir: &str, name: &str, limit: usize) -> Result<Vec<u8>> {
        let path = join(dir, name);
        let read = async {
            let mut file = self.sftp.open(path.as_str()).await?;
            let mut bytes = Vec::new();
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let n = file.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                if bytes.len() + n > limit {
                    return Ok::<_, std::io::Error>(None);
                }
                bytes.extend_from_slice(&chunk[..n]);
            }
            Ok(Some(bytes))
        };
        match tokio::time::timeout(TIMEOUT, read).await {
            Err(_) => Err(Error::validation(format!(
                "SFTP: reading {path}: no answer within 30 seconds"
            ))),
            Ok(Err(e)) => Err(Error::validation(format!("SFTP: reading {path}: {e}"))),
            Ok(Ok(None)) => Err(Error::validation(format!(
                "SFTP: {path} is larger than {} MiB",
                limit / 1024 / 1024
            ))),
            Ok(Ok(Some(bytes))) => Ok(bytes),
        }
    }

    pub async fn remove(&self, dir: &str, name: &str) -> Result<()> {
        let path = join(dir, name);
        self.sftp
            .remove_file(path.as_str())
            .await
            .map_err(|e| Error::validation(format!("SFTP: deleting {path}: {e}")))
    }

    pub async fn rename(&self, dir: &str, from: &str, to: &str) -> Result<()> {
        let (from, to) = (join(dir, from), join(dir, to));
        self.sftp
            .rename(from.as_str(), to.as_str())
            .await
            .map_err(|e| Error::validation(format!("SFTP: renaming {from} to {to}: {e}")))
    }

    /// Write a file under a temporary name, then rename it to `name`: the
    /// partner never reads half a file. Success is the rename.
    pub async fn write(&self, dir: &str, name: &str, bytes: &[u8]) -> Result<()> {
        let temporary = format!(".{name}.part");
        let path = join(dir, &temporary);
        let write = async {
            let mut file = self
                .sftp
                .open_with_flags(
                    path.as_str(),
                    OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                )
                .await?;
            file.write_all(bytes).await?;
            file.shutdown().await?;
            Ok::<_, std::io::Error>(())
        };
        match tokio::time::timeout(TIMEOUT, write).await {
            Err(_) => {
                return Err(Error::validation(format!(
                    "SFTP: writing {path}: no answer within 30 seconds"
                )));
            }
            Ok(Err(e)) => return Err(Error::validation(format!("SFTP: writing {path}: {e}"))),
            Ok(Ok(())) => {}
        }
        self.rename(dir, &temporary, name).await
    }
}

/// The address to connect to: the first the name resolves to that may be
/// reached.
async fn resolve(endpoint: &Endpoint) -> Result<SocketAddr> {
    let addresses: Vec<SocketAddr> = tokio::time::timeout(
        TIMEOUT,
        tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port)),
    )
    .await
    .map_err(|_| {
        failed(
            "resolving the host",
            endpoint,
            "no answer within 30 seconds",
        )
    })?
    .map_err(|e| failed("resolving the host", endpoint, e))?
    .collect();
    addresses
        .into_iter()
        .find(|a| endpoint.allow_private || erpcraft_core::net::is_public(a.ip()))
        .ok_or_else(|| {
            failed(
                "the host may not be reached",
                endpoint,
                "an SFTP host must be a public address",
            )
        })
}

/// A name that stays inside its directory.
pub fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && !name.starts_with(".") // temporary files, ours and others'
}

fn join(dir: &str, name: &str) -> String {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() || dir == "." {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// Whether a name matches a glob of `*` and `?`, case as given.
pub fn matches(pattern: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some('*'), _) => go(&p[1..], n) || (!n.is_empty() && go(p, &n[1..])),
            (Some('?'), Some(_)) => go(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &n[1..]),
            _ => false,
        }
    }
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    // Bounded: a pattern is at most a few dozen characters.
    p.len() <= 200 && n.len() <= 1000 && go(&p, &n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_and_names() {
        assert!(matches("*", "PO_1.edi"));
        assert!(matches("TO_OWI_*.x12", "TO_OWI_000417.x12"));
        assert!(!matches("TO_OWI_*.x12", "TO_ACME_000417.x12"));
        assert!(matches("PO?.edi", "PO1.edi"));
        assert!(!matches("PO?.edi", "PO12.edi"));
        for bad in ["", ".", "..", "a/b", "..\\x", ".hidden.part"] {
            assert!(!safe_name(bad), "{bad}");
        }
        assert!(safe_name("ORDERS 0001.edi"));
        assert!(same_fingerprint("SHA256:abc=", "SHA256:abc"));
    }

    /// The post-quantum exchange is offered first, X25519 next, and every
    /// exchange offered is one the library still implements: an upgrade
    /// that drops one fails here, not quietly at a partner's host.
    #[test]
    fn key_exchanges_are_pinned_post_quantum_first() {
        let names: Vec<&str> = KEX_ORDER.iter().map(|name| name.as_ref()).collect();
        assert_eq!(names[0], "mlkem768x25519-sha256");
        assert_eq!(names[1], "curve25519-sha256");
        for name in KEX_ORDER {
            let extension =
                name.as_ref().starts_with("ext-info") || name.as_ref().starts_with("kex-strict");
            assert!(
                extension || kex::ALL_KEX_ALGORITHMS.contains(&name),
                "{} is no longer implemented",
                name.as_ref()
            );
        }
        assert!(names.contains(&"kex-strict-c-v00@openssh.com"));
        // Nothing broken is offered.
        for weak in [
            "diffie-hellman-group1-sha1",
            "diffie-hellman-group14-sha1",
            "none",
        ] {
            assert!(!names.contains(&weak), "{weak}");
        }
    }
}

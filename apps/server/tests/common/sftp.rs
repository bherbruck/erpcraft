//! An SFTP server in this process, for the EDI transport tests: a mailbox
//! in memory, a fixed host key, one account with a password or a key.
//! It can be told to refuse writes (a partner's server that is down) and
//! to state a smaller size than a file has (a file still being written).

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use russh::keys::{HashAlg, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode, Version,
};

/// The server's host key: made for these tests, used nowhere else.
pub const HOST_KEY: &str = r"-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACBPVpDy0DQLr6lRKnNekpK8SMWSDB7HwPiYAW5PQcuDtgAAAJjB7i+rwe4v
qwAAAAtzc2gtZWQyNTUxOQAAACBPVpDy0DQLr6lRKnNekpK8SMWSDB7HwPiYAW5PQcuDtg
AAAECGqVVcesbOAgFCP+Rm3j1h2Ma/BOQOkMauDZ1cev6P5U9WkPLQNAuvqVEqc16SkrxI
xZIMHsfA+JgBbk9By4O2AAAAEmVycGNyYWZ0IHRlc3QgaG9zdAECAw==
-----END OPENSSH PRIVATE KEY-----";
/// A client key for the account, made for these tests.
pub const CLIENT_KEY: &str = r"-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACCGZVwhjNnSTWBcUH1OvFPtytDX0vMSGhCXLMGbGeDEtgAAAJiGLUbwhi1G
8AAAAAtzc2gtZWQyNTUxOQAAACCGZVwhjNnSTWBcUH1OvFPtytDX0vMSGhCXLMGbGeDEtg
AAAEAn4WSH8oBqbuoTxVxKpk1U0Bd2FAvsyYERRiMxgSMjM4ZlXCGM2dJNYFxQfU68U+3K
0NfS8xIaEJcswZsZ4MS2AAAAFGVycGNyYWZ0IHRlc3QgY2xpZW50AQ==
-----END OPENSSH PRIVATE KEY-----";
pub const CLIENT_PUBLIC: &str =
    "AAAAC3NzaC1lZDI1NTE5AAAAIIZlXCGM2dJNYFxQfU68U+3K0NfS8xIaEJcswZsZ4MS2";

#[derive(Default)]
pub struct Disk {
    pub files: BTreeMap<String, Vec<u8>>,
    /// A size to list for a file instead of its own.
    pub stated: BTreeMap<String, u64>,
    pub refuse_writes: bool,
    /// Every path renamed or removed, in order.
    pub changes: Vec<String>,
}

#[derive(Clone)]
pub struct SftpServer {
    pub port: u16,
    pub fingerprint: String,
    pub disk: Arc<Mutex<Disk>>,
}

fn norm(path: &str) -> String {
    let path = path.trim_start_matches("./").trim_start_matches('/');
    if path == "." {
        String::new()
    } else {
        path.trim_end_matches('/').to_owned()
    }
}

impl SftpServer {
    /// Listen on 127.0.0.1 with `user` and `password` (or the client key).
    pub async fn start(user: &str, password: &str) -> SftpServer {
        let key = PrivateKey::from_openssh(HOST_KEY).unwrap();
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let disk = Arc::new(Mutex::new(Disk::default()));
        let config = Arc::new(russh::server::Config {
            keys: vec![key],
            auth_rejection_time: std::time::Duration::from_millis(10),
            auth_rejection_time_initial: Some(std::time::Duration::from_millis(0)),
            ..Default::default()
        });
        let (user, password) = (user.to_owned(), password.to_owned());
        let shared = disk.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let handler = Ssh {
                    user: user.clone(),
                    password: password.clone(),
                    disk: shared.clone(),
                    channels: Default::default(),
                };
                let config = config.clone();
                tokio::spawn(async move {
                    if let Ok(session) = russh::server::run_stream(config, stream, handler).await {
                        let _ = session.await;
                    }
                });
            }
        });
        SftpServer {
            port,
            fingerprint,
            disk,
        }
    }

    pub fn put(&self, path: &str, bytes: &[u8]) {
        self.disk
            .lock()
            .unwrap()
            .files
            .insert(norm(path), bytes.to_vec());
    }

    pub fn get(&self, path: &str) -> Option<Vec<u8>> {
        self.disk.lock().unwrap().files.get(&norm(path)).cloned()
    }

    /// The names in a directory.
    pub fn names(&self, dir: &str) -> Vec<String> {
        let dir = norm(dir);
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        self.disk
            .lock()
            .unwrap()
            .files
            .keys()
            .filter_map(|k| k.strip_prefix(&prefix).filter(|rest| !rest.contains('/')))
            .map(str::to_owned)
            .collect()
    }

    pub fn state_size(&self, path: &str, size: u64) {
        self.disk.lock().unwrap().stated.insert(norm(path), size);
    }

    pub fn refuse_writes(&self, refuse: bool) {
        self.disk.lock().unwrap().refuse_writes = refuse;
    }
}

struct Ssh {
    user: String,
    password: String,
    disk: Arc<Mutex<Disk>>,
    channels: Arc<tokio::sync::Mutex<HashMap<ChannelId, Channel<Msg>>>>,
}

impl russh::server::Handler for Ssh {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if user == self.user && password == self.password {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let ours = russh::keys::parse_public_key_base64(CLIENT_PUBLIC).unwrap();
        Ok(if user == self.user && *key.public_key == ours {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.lock().await.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let channel = self.channels.lock().await.remove(&channel_id);
        match (name, channel) {
            ("sftp", Some(channel)) => {
                session.channel_success(channel_id)?;
                let sftp = Sftp {
                    disk: self.disk.clone(),
                    handles: HashMap::new(),
                    next: 0,
                };
                russh_sftp::server::run(channel.into_stream(), sftp).await;
            }
            _ => session.channel_failure(channel_id)?,
        }
        Ok(())
    }
}

enum Open {
    File(String),
    Dir { dir: String, done: bool },
}

struct Sftp {
    disk: Arc<Mutex<Disk>>,
    handles: HashMap<String, Open>,
    next: u64,
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".into(),
        language_tag: "en-US".into(),
    }
}

fn file_attrs(size: u64) -> FileAttributes {
    let mut attrs = FileAttributes::empty();
    attrs.size = Some(size);
    attrs.permissions = Some(0o100644);
    attrs
}

impl Sftp {
    fn handle(&mut self, open: Open) -> SftpHandle {
        self.next += 1;
        let name = format!("h{}", self.next);
        self.handles.insert(name.clone(), open);
        SftpHandle::from(name)
    }

    fn opened(&self, handle: &SftpHandle) -> Option<&Open> {
        self.handles
            .get(&String::from_utf8_lossy(handle.as_bytes()).into_owned())
    }
}

impl russh_sftp::server::Handler for Sftp {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let path = format!("/{}", norm(&path.to_string()));
        Ok(Name {
            id,
            files: vec![File::dummy(path)],
        })
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let dir = norm(&path.to_string());
        Ok(Handle {
            id,
            handle: self.handle(Open::Dir { dir, done: false }),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let Some(Open::Dir { dir, done }) = self.handles.get_mut(&key) else {
            return Err(StatusCode::Failure);
        };
        if *done {
            return Err(StatusCode::Eof);
        }
        *done = true;
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let disk = self.disk.lock().unwrap();
        let files = disk
            .files
            .iter()
            .filter_map(|(path, bytes)| {
                let name = path.strip_prefix(&prefix)?;
                (!name.contains('/')).then(|| {
                    let size = disk.stated.get(path).copied().unwrap_or(bytes.len() as u64);
                    File::new(name, file_attrs(size))
                })
            })
            .collect();
        Ok(Name { id, files })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = norm(&filename.to_string());
        {
            let mut disk = self.disk.lock().unwrap();
            if pflags.contains(OpenFlags::WRITE) {
                if disk.refuse_writes {
                    return Err(StatusCode::PermissionDenied);
                }
                let entry = disk.files.entry(path.clone()).or_default();
                if pflags.contains(OpenFlags::TRUNCATE) {
                    entry.clear();
                }
            } else if !disk.files.contains_key(&path) {
                return Err(StatusCode::NoSuchFile);
            }
        }
        Ok(Handle {
            id,
            handle: self.handle(Open::File(path)),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let Some(Open::File(path)) = self.opened(&handle) else {
            return Err(StatusCode::Failure);
        };
        let disk = self.disk.lock().unwrap();
        let bytes = disk.files.get(path).ok_or(StatusCode::NoSuchFile)?;
        let start = offset as usize;
        if start >= bytes.len() {
            return Err(StatusCode::Eof);
        }
        let end = (start + len as usize).min(bytes.len());
        Ok(Data {
            id,
            data: bytes[start..end].to_vec(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let Some(Open::File(path)) = self.opened(&handle) else {
            return Err(StatusCode::Failure);
        };
        let path = path.clone();
        let mut disk = self.disk.lock().unwrap();
        let bytes = disk.files.entry(path).or_default();
        let start = offset as usize;
        if bytes.len() < start + data.len() {
            bytes.resize(start + data.len(), 0);
        }
        bytes[start..start + data.len()].copy_from_slice(&data);
        Ok(ok(id))
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        self.handles
            .remove(&String::from_utf8_lossy(handle.as_bytes()).into_owned());
        Ok(ok(id))
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let Some(Open::File(path)) = self.opened(&handle) else {
            return Err(StatusCode::Failure);
        };
        let size = self
            .disk
            .lock()
            .unwrap()
            .files
            .get(path)
            .map_or(0, |b| b.len() as u64);
        Ok(Attrs {
            id,
            attrs: file_attrs(size),
        })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let path = norm(&path.to_string());
        let disk = self.disk.lock().unwrap();
        let bytes = disk.files.get(&path).ok_or(StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: file_attrs(bytes.len() as u64),
        })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        self.stat(id, path).await
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let path = norm(&filename.to_string());
        let mut disk = self.disk.lock().unwrap();
        disk.files.remove(&path).ok_or(StatusCode::NoSuchFile)?;
        disk.changes.push(format!("remove {path}"));
        Ok(ok(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        let (from, to) = (norm(&oldpath.to_string()), norm(&newpath.to_string()));
        let mut disk = self.disk.lock().unwrap();
        if disk.files.contains_key(&to) {
            return Err(StatusCode::Failure);
        }
        let bytes = disk.files.remove(&from).ok_or(StatusCode::NoSuchFile)?;
        disk.files.insert(to.clone(), bytes);
        disk.changes.push(format!("rename {from} {to}"));
        Ok(ok(id))
    }
}

pub fn _addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

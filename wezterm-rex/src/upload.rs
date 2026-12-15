// Adapted from shuv1337/rex-rune (MIT); see THIRD-PARTY.txt.
//! Files uploaded to a terminal's machine through Rex (`upload_begin`, API revision 11). The
//! server stores each file, then types the paths of a whole batch into the terminal as a paste.
use crate::{transport, wire};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use ring::rand::{SecureRandom, SystemRandom};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::io::AsyncReadExt;
use tokio_tungstenite::tungstenite::Message;

pub const DOWNLOAD_DIR: &str = "/tmp";
pub const PROTOCOL: &str = "rex.data.bytes.v1";
pub const MIN_API_REVISION: u32 = 11;
const CHUNK: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub enum Source {
    Path(PathBuf),
    Bytes(Arc<[u8]>),
}

/// One file to upload: the name the server stores it under and where its bytes come from.
#[derive(Clone, Debug)]
pub struct File {
    pub name: String,
    pub source: Source,
}

impl File {
    pub fn path(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        Self {
            name,
            source: Source::Path(path),
        }
    }
    pub fn bytes(name: impl Into<String>, bytes: impl Into<Arc<[u8]>>) -> Self {
        Self {
            name: name.into(),
            source: Source::Bytes(bytes.into()),
        }
    }
    /// The exact size to declare. Only regular files can be uploaded.
    pub fn size(&self) -> Result<u64> {
        match &self.source {
            Source::Bytes(bytes) => Ok(bytes.len() as u64),
            Source::Path(path) => {
                let meta = std::fs::metadata(path)
                    .with_context(|| format!("{} can't be read", self.name))?;
                ensure!(
                    meta.is_file(),
                    "{} is a folder or special file; only files can be uploaded",
                    self.name
                );
                Ok(meta.len())
            }
        }
    }
}

/// `upload:` and a random version 4 UUID, lower-case, as `upload_begin` requires; also used
/// for batch IDs.
pub fn new_uuid() -> Result<String> {
    let mut b = [0u8; 16];
    SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow::anyhow!("No randomness for an upload ID"))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

/// Streams one reserved file on its ticket: exactly `size` bytes, then an empty message, which
/// ends the upload. Rex closes with 1000 once the batch's paths are typed; any other close
/// means nothing was typed and nothing is left on the server.
pub async fn send(endpoint: &str, ticket: &str, file: &File, size: u64) -> Result<()> {
    send_with_progress(endpoint, ticket, file, size, |_| {}).await
}

/// Report each chunk only after it has been sent. A successful return also
/// requires the server to confirm the batch and paste the resulting paths.
pub async fn send_with_progress(
    endpoint: &str,
    ticket: &str,
    file: &File,
    size: u64,
    mut sent_chunk: impl FnMut(usize),
) -> Result<()> {
    let mut socket = transport::socket(endpoint, "/api/data", PROTOCOL).await?;
    wire::handshake(&mut socket, ticket).await?;
    match &file.source {
        Source::Bytes(bytes) => {
            for chunk in bytes.chunks(CHUNK) {
                socket.send(Message::Binary(chunk.to_vec().into())).await?;
                sent_chunk(chunk.len());
            }
        }
        Source::Path(path) => {
            let mut reader = tokio::fs::File::open(path)
                .await
                .with_context(|| format!("{} can't be read", file.name))?
                .take(size);
            let mut sent = 0;
            let mut buffer = vec![0; CHUNK];
            loop {
                let n = reader.read(&mut buffer).await?;
                if n == 0 {
                    break;
                }
                sent += n as u64;
                socket
                    .send(Message::Binary(buffer[..n].to_vec().into()))
                    .await?;
                sent_chunk(n);
            }
            ensure!(sent == size, "{} changed while it was uploading", file.name);
        }
    }
    socket.send(Message::Binary(Vec::new().into())).await?;
    let closed = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(frame))) => {
                    return Ok(frame.map(|f| (u16::from(f.code), f.reason.to_string())));
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(anyhow::Error::from(error)),
                None => return Ok(None),
            }
        }
    })
    .await
    .context("Rex did not finish the upload")??;
    match closed {
        Some((1000, _)) => Ok(()),
        Some((code, reason)) if !reason.is_empty() => bail!("{reason} ({code})"),
        Some((code, _)) => bail!("Rex refused the upload ({code})"),
        None => bail!("The upload connection ended early"),
    }
}

/// A one-use Rex data channel. The attached GUI requests it, but a local
/// imgcat popup can consume it without attaching a second client.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Download {
    endpoint: String,
    ticket: String,
    #[serde(default)]
    size: u64,
    pub name: String,
}

impl Download {
    pub async fn begin(
        client: &transport::Client,
        endpoint: &str,
        session: &str,
        block: &str,
        path: &str,
    ) -> Result<Self> {
        let reply = client
            .call(
                "com.superlogical.terminal.download_begin",
                serde_json::json!({
                    "session_id": session, "block_id": block,
                    "args": {"ref": format!("download:{}", new_uuid()?), "path": path},
                }),
            )
            .await?;
        Ok(Self {
            endpoint: endpoint.to_owned(),
            ticket: reply["ticket"]
                .as_str()
                .context("download ticket")?
                .to_owned(),
            size: reply["size"].as_u64().unwrap_or_default(),
            name: reply["name"].as_str().unwrap_or("download").to_owned(),
        })
    }

    pub async fn receive(
        &self,
        mut out: impl tokio::io::AsyncWrite + Unpin,
        mut remaining: usize,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut received = 0;
        progress(received, self.size);
        let mut socket = transport::socket(&self.endpoint, "/api/data", PROTOCOL).await?;
        wire::handshake(&mut socket, &self.ticket).await?;
        loop {
            match socket.next().await {
                Some(Ok(Message::Binary(bytes))) if bytes.is_empty() => break,
                Some(Ok(Message::Binary(bytes))) => {
                    remaining = remaining
                        .checked_sub(bytes.len())
                        .context("image exceeds preview size limit")?;
                    out.write_all(&bytes).await?;
                    received += bytes.len() as u64;
                    progress(received, self.size);
                }
                Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == 1000 => break,
                Some(Ok(Message::Close(Some(frame)))) => bail!(
                    "Rex stopped the download: {} ({})",
                    frame.reason,
                    u16::from(frame.code)
                ),
                Some(Ok(Message::Close(None))) | None => {
                    bail!("The download connection ended early")
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error.into()),
            }
        }
        out.flush().await?;
        Ok(())
    }
}

/// Reserve the same collision-free destination for rex-download and Ctrl+S.
/// Create exclusively so even a dangling symlink in /tmp cannot be followed.
pub fn create_download(dir: &std::path::Path, name: &str) -> Result<(PathBuf, std::fs::File)> {
    let name = match name {
        "" | "." | ".." => "download",
        n if n.contains('/') => "download",
        n => n,
    };
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut target = dir.join(name);
    let mut n = 1;
    loop {
        match options.open(&target) {
            Ok(file) => return Ok((target, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                target = dir.join(format!("{stem}-{n}{extension}"));
                n += 1;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("{} can't be written", target.display()));
            }
        }
    }
}

pub async fn download(
    client: &transport::Client,
    endpoint: &str,
    session: &str,
    block: &str,
    path: &str,
    dir: &std::path::Path,
    progress: impl FnMut(u64, u64),
) -> Result<PathBuf> {
    let download = Download::begin(client, endpoint, session, block, path).await?;
    let (target, file) = create_download(dir, &download.name)?;
    if let Err(error) = download
        .receive(tokio::fs::File::from_std(file), usize::MAX, progress)
        .await
    {
        tokio::fs::remove_file(&target).await.ok();
        return Err(error);
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_ids_are_lower_case_version_4_uuids() {
        let id = new_uuid().unwrap();
        assert_eq!(id.len(), 36);
        assert!(id.split('-').map(str::len).eq([8, 4, 4, 4, 12]));
        assert_eq!(&id[14..15], "4");
        assert!("89ab".contains(&id[19..20]));
        assert!(
            id.chars()
                .all(|c| c == '-' || c.is_ascii_digit() || ('a'..='f').contains(&c))
        );
        assert_ne!(id, new_uuid().unwrap());
    }

    #[test]
    fn download_destinations_are_new_files_inside_the_chosen_directory() {
        let dir = std::env::temp_dir().join(new_uuid().unwrap());
        std::fs::create_dir(&dir).unwrap();
        let original = dir.join("a b.jpg");
        std::fs::write(&original, b"first").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("missing"), dir.join("a b-1.jpg")).unwrap();
        let (path, file) = create_download(&dir, "a b.jpg").unwrap();
        drop(file);
        assert_eq!(
            path,
            dir.join(if cfg!(unix) { "a b-2.jpg" } else { "a b-1.jpg" })
        );
        assert_eq!(std::fs::read(original).unwrap(), b"first");
        assert!(!dir.join("missing").exists());
        assert_eq!(
            create_download(&dir, "../escape").unwrap().0,
            dir.join("download")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_regular_files_have_a_size() {
        let dir = std::env::temp_dir();
        assert!(File::path(dir).size().is_err());
        assert_eq!(
            File::bytes("clipboard.png", vec![1, 2, 3]).size().unwrap(),
            3
        );
        assert_eq!(File::path("/tmp/a b.txt".into()).name, "a b.txt");
    }
}

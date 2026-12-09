//! permessage-deflate (RFC 7692) for the messages that the Rex server sends.
//!
//! The Rex server accepts this standard WebSocket extension, and the rex CLI
//! asks for it on every connection. tungstenite has no extensions, so this
//! layer sits under it, on the byte stream: it reads the HTTP response of the
//! handshake, and when the server agreed to permessage-deflate, it inflates
//! each compressed message and gives tungstenite the same message
//! uncompressed, with RSV1 cleared. The client sends its own messages
//! uncompressed, which the extension allows.
use flate2::{Decompress, FlushDecompress, Status};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The header value that asks for the extension, as the rex CLI asks.
pub const OFFER: &str = "permessage-deflate; client_no_context_takeover; server_no_context_takeover";

/// The largest message after inflation. Rex limits its own messages to a
/// few MiB; this only stops a corrupt stream from taking all the memory.
const MAX_MESSAGE: usize = 256 * 1024 * 1024;

pub struct Inflating<S> {
    inner: S,
    /// Bytes read from the server and not yet handled.
    input: Vec<u8>,
    /// Bytes for tungstenite.
    output: Vec<u8>,
    sent: usize,
    state: State,
    /// The compressed message being received: its opcode and its payload.
    message: Option<(u8, Vec<u8>)>,
    /// A message without RSV1 continues in more frames: they pass unchanged.
    plain: bool,
    inflater: Decompress,
    eof: bool,
}

#[derive(PartialEq)]
enum State {
    Handshake,
    Inflate,
    Pass,
}

impl<S> Inflating<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            input: Vec::new(),
            output: Vec::new(),
            sent: 0,
            state: State::Handshake,
            message: None,
            plain: false,
            inflater: Decompress::new(false),
            eof: false,
        }
    }

    fn take_output(&mut self, buf: &mut ReadBuf<'_>) -> bool {
        if self.sent == self.output.len() {
            return false;
        }
        let n = buf.remaining().min(self.output.len() - self.sent);
        buf.put_slice(&self.output[self.sent..self.sent + n]);
        self.sent += n;
        if self.sent == self.output.len() {
            self.output.clear();
            self.sent = 0;
        }
        true
    }

    /// Moves what is complete in `input` to `output`.
    fn process(&mut self) -> io::Result<()> {
        if self.state == State::Handshake {
            let Some(end) = self.input.windows(4).position(|w| w == b"\r\n\r\n") else {
                if self.input.len() > 64 * 1024 {
                    self.state = State::Pass;
                }
                return Ok(());
            };
            let head = String::from_utf8_lossy(&self.input[..end]).to_ascii_lowercase();
            let agreed = head.lines().any(|line| {
                line.strip_prefix("sec-websocket-extensions:")
                    .is_some_and(|value| value.split(',').any(|e| e.trim().split(';').next() == Some("permessage-deflate")))
            });
            self.output.extend(self.input.drain(..end + 4));
            self.state = if agreed { State::Inflate } else { State::Pass };
        }
        if self.state == State::Pass {
            self.output.append(&mut self.input);
            return Ok(());
        }
        while let Some((start, payload, end)) = frame(&self.input) {
            let (first, opcode) = (self.input[0], self.input[0] & 0x0f);
            let (fin, rsv1) = (first & 0x80 != 0, first & 0x40 != 0);
            if opcode >= 8 || (opcode == 0 && self.message.is_none()) || (opcode != 0 && !rsv1) {
                // Control frames, and messages the server did not compress.
                if opcode != 0 && opcode < 8 {
                    self.plain = !fin;
                }
                self.output.extend_from_slice(&self.input[..end]);
            } else {
                if opcode != 0 {
                    if self.message.is_some() || self.plain {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "WebSocket message inside a message"));
                    }
                    self.message = Some((opcode, Vec::new()));
                }
                let (_, data) = self.message.as_mut().unwrap();
                let mut bytes = self.input[start..end].to_vec();
                if let Some(key) = payload {
                    for (i, b) in bytes.iter_mut().enumerate() {
                        *b ^= key[i % 4];
                    }
                }
                data.extend_from_slice(&bytes);
                if data.len() > MAX_MESSAGE {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "compressed WebSocket message too large"));
                }
                if fin {
                    let (opcode, mut data) = self.message.take().unwrap();
                    data.extend_from_slice(&[0, 0, 0xff, 0xff]);
                    let message = inflate(&mut self.inflater, &data)?;
                    self.output.push(0x80 | opcode);
                    match message.len() {
                        n if n < 126 => self.output.push(n as u8),
                        n if n <= 0xffff => {
                            self.output.push(126);
                            self.output.extend_from_slice(&(n as u16).to_be_bytes());
                        }
                        n => {
                            self.output.push(127);
                            self.output.extend_from_slice(&(n as u64).to_be_bytes());
                        }
                    }
                    self.output.extend_from_slice(&message);
                }
            }
            if opcode == 0 && fin {
                self.plain = false;
            }
            self.input.drain(..end);
        }
        Ok(())
    }
}

/// A complete frame at the start of `input`: where its payload starts, its
/// mask key if any, and where it ends.
fn frame(input: &[u8]) -> Option<(usize, Option<[u8; 4]>, usize)> {
    if input.len() < 2 {
        return None;
    }
    let masked = input[1] & 0x80 != 0;
    let (length, mut start) = match input[1] & 0x7f {
        126 => (u16::from_be_bytes(input.get(2..4)?.try_into().ok()?) as usize, 4),
        127 => (u64::from_be_bytes(input.get(2..10)?.try_into().ok()?) as usize, 10),
        n => (n as usize, 2),
    };
    let key = if masked {
        let key: [u8; 4] = input.get(start..start + 4)?.try_into().ok()?;
        start += 4;
        Some(key)
    } else {
        None
    };
    let end = start.checked_add(length)?;
    (input.len() >= end).then_some((start, key, end))
}

fn inflate(inflater: &mut Decompress, data: &[u8]) -> io::Result<Vec<u8>> {
    // One inflater for the whole connection: it also reads a server that
    // keeps its context between messages.
    let mut out = Vec::with_capacity(data.len() * 4);
    let mut consumed = 0;
    loop {
        if out.capacity() - out.len() < 32 * 1024 {
            out.reserve(out.capacity().max(64 * 1024));
        }
        let before = inflater.total_in();
        let status = inflater
            .decompress_vec(&data[consumed..], &mut out, FlushDecompress::Sync)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        consumed += (inflater.total_in() - before) as usize;
        if out.len() > MAX_MESSAGE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "inflated WebSocket message too large"));
        }
        if status == Status::StreamEnd || (consumed == data.len() && out.len() < out.capacity()) {
            return Ok(out);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Inflating<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            if this.take_output(buf) {
                return Poll::Ready(Ok(()));
            }
            if this.eof {
                // An incomplete frame at the end goes as it is: tungstenite
                // reports the broken connection.
                this.output.append(&mut this.input);
                if this.take_output(buf) {
                    return Poll::Ready(Ok(()));
                }
                return Poll::Ready(Ok(()));
            }
            let mut chunk = [0u8; 64 * 1024];
            let mut read = ReadBuf::new(&mut chunk);
            ready!(Pin::new(&mut this.inner).poll_read(cx, &mut read))?;
            if read.filled().is_empty() {
                this.eof = true;
            } else {
                this.input.extend_from_slice(read.filled());
                this.process()?;
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Inflating<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};
    use tokio::io::AsyncReadExt;

    fn compressed(compress: &mut Compress, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + 64);
        compress.compress_vec(data, &mut out, FlushCompress::Sync).unwrap();
        assert!(out.ends_with(&[0, 0, 0xff, 0xff]));
        out.truncate(out.len() - 4);
        out
    }

    fn header(first: u8, n: usize) -> Vec<u8> {
        let mut h = vec![first];
        if n < 126 {
            h.push(n as u8)
        } else if n <= 0xffff {
            h.push(126);
            h.extend_from_slice(&(n as u16).to_be_bytes())
        } else {
            h.push(127);
            h.extend_from_slice(&(n as u64).to_be_bytes())
        }
        h
    }

    async fn read_all(input: Vec<u8>, step: usize) -> Vec<u8> {
        // The server's bytes come in pieces of `step` bytes.
        let (mut writer, reader) = tokio::io::duplex(step);
        let feed = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for piece in input.chunks(step) {
                writer.write_all(piece).await.unwrap();
            }
        });
        let mut out = Vec::new();
        Inflating::new(reader).read_to_end(&mut out).await.unwrap();
        feed.await.unwrap();
        out
    }

    const AGREED: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Extensions: permessage-deflate; client_no_context_takeover; server_no_context_takeover\r\n\r\n";

    #[tokio::test(flavor = "current_thread")]
    async fn inflates_messages_in_one_or_several_frames() {
        let text = b"busy output: a line of text that a build or a log tail would print\n".repeat(3000);
        let mut compress = Compress::new(Compression::default(), false);
        let mut input = AGREED.to_vec();
        let mut expected = AGREED.to_vec();
        // A compressed binary message in one frame.
        let one = compressed(&mut compress, &text);
        input.extend(header(0x80 | 0x40 | 2, one.len()));
        input.extend(&one);
        expected.extend(header(0x82, text.len()));
        expected.extend(&text);
        // A ping, as it is.
        input.extend([0x89, 2, b'h', b'i']);
        expected.extend([0x89, 2, b'h', b'i']);
        // A compressed text message in three frames, with a pong in between.
        let two = compressed(&mut compress, b"{\"type\":\"event\",\"payload\":{}}");
        let (a, rest) = two.split_at(3);
        let (b, c) = rest.split_at(4);
        input.extend(header(0x40 | 1, a.len()));
        input.extend(a);
        input.extend(header(0, b.len()));
        input.extend(b);
        input.extend([0x8a, 0]);
        input.extend(header(0x80, c.len()));
        input.extend(c);
        expected.extend([0x8a, 0]);
        expected.extend(header(0x81, 29));
        expected.extend(b"{\"type\":\"event\",\"payload\":{}}");
        // An uncompressed message in two frames goes unchanged.
        input.extend([0x02, 1, b'x', 0x80, 1, b'y']);
        expected.extend([0x02, 1, b'x', 0x80, 1, b'y']);
        for step in [1, 7, 4096, 1 << 20] {
            assert_eq!(read_all(input.clone(), step).await, expected, "step {step}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn passes_everything_when_the_server_declines() {
        let mut input = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n".to_vec();
        input.extend([0xc2, 1, 0xff]);
        assert_eq!(read_all(input.clone(), 3).await, input);
    }
}

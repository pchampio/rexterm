use anyhow::{Context, Result, ensure};
use ghostty_vt::{Terminal, snapshot};
/// A record that tm (the SSH bridge) puts right after READY when it sends
/// the history later, apart from the stream: the bytes after it are live
/// output. Its payload is JSON: {"id": the bridge channel}.
pub const DEFERRED: u16 = 0xFFF0;

/// A complete snapshot, and the stream bytes that came after it.
pub enum Loaded {
    Whole(Terminal, Vec<u8>),
    /// The screen came, and the history comes apart, on the bridge channel
    /// `channel`: `screen` (the bytes up to READY) and the history together
    /// are the whole snapshot. `marker` bytes of the stream (the DEFERRED
    /// record) are not from the server.
    Deferred { screen: Vec<u8>, channel: u64, marker: usize, tail: Vec<u8> },
}

/// Decode a complete snapshot.
pub fn decode(bytes: &[u8]) -> Result<Terminal> {
    let mut decoder = snapshot::Decoder::from_slice(bytes);
    decoder.set_retain_continuation(true)?;
    decoder.decode().context("Rex snapshot decoding")
}

/// Framing is independent of WebSocket boundaries. No partial restore reaches a pane.
#[derive(Default)]
pub struct SnapshotBuffer {
    bytes: Vec<u8>,
    scan: usize,
    /// The screen part of the snapshot, decoded when its READY record arrives.
    ready: Option<Terminal>,
    /// Where the READY record ends.
    ready_end: Option<usize>,
}
impl SnapshotBuffer {
    /// The snapshot's screen, once, as soon as it arrived (before the
    /// history and before `push` returns the complete snapshot).
    pub fn take_ready(&mut self) -> Option<Terminal> {
        self.ready.take()
    }
    pub fn push(&mut self, bytes: &[u8]) -> Result<Option<Loaded>> {
        const LIMIT: usize = 256 * 1024 * 1024;
        ensure!(
            self.bytes.len().saturating_add(bytes.len()) <= LIMIT,
            "Rex snapshot exceeds 256 MiB"
        );
        self.bytes.extend_from_slice(bytes);
        if self.scan == 0 {
            if self.bytes.len() < 10 {
                return Ok(None);
            }
            ensure!(
                &self.bytes[..10] == b"GHOSTSNP\x01\x00",
                "unsupported Rex snapshot envelope"
            );
            self.scan = 10;
        }
        while self.bytes.len() >= self.scan + 10 {
            let header = &self.bytes[self.scan..self.scan + 10];
            let tag = u16::from_le_bytes(header[..2].try_into()?);
            let len = u32::from_le_bytes(header[2..6].try_into()?) as usize;
            ensure!(
                len <= LIMIT - self.scan - 10,
                "snapshot record exceeds limit"
            );
            let end = self.scan + 10 + len;
            if end > self.bytes.len() {
                return Ok(None);
            }
            self.scan = end;
            if tag == 5 {
                // READY: everything before it is the screen, history comes next.
                let mut decoder = snapshot::Decoder::from_slice(&self.bytes[..end]);
                decoder.set_retain_continuation(true)?;
                decoder.ready().context("Rex snapshot screen decoding")?;
                self.ready = decoder.into_terminal();
                self.ready_end = Some(end);
            }
            if tag == DEFERRED {
                let ready = self.ready_end.take().context("deferred history before the screen")?;
                ensure!(ready == end - 10 - len, "deferred history marker not right after READY");
                let info: serde_json::Value = serde_json::from_slice(&self.bytes[end - len..end])?;
                let channel = info["id"].as_u64().context("deferred history channel")?;
                let tail = self.bytes[end..].to_vec();
                self.bytes.truncate(ready);
                let screen = std::mem::take(&mut self.bytes);
                self.scan = 0;
                return Ok(Some(Loaded::Deferred { screen, channel, marker: end - ready, tail }));
            }
            if tag == 6 {
                let term = decode(&self.bytes[..end])?;
                let tail = self.bytes[end..].to_vec();
                self.bytes.clear();
                self.scan = 0;
                self.ready_end = None;
                return Ok(Some(Loaded::Whole(term, tail)));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostty_vt::{
        TerminalOptions,
        fmt::{Format, Formatter, FormatterOptions},
    };

    fn text(t: &Terminal) -> String {
        String::from_utf8(
            Formatter::new(t, FormatterOptions::new().with_format(Format::Plain))
                .unwrap()
                .format_alloc()
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }
    #[test]
    fn snapshot_retains_screens_saved_cursor_and_parser_continuation() {
        let mut source = Terminal::new(TerminalOptions {
            cols: 40,
            rows: 5,
            ..Default::default()
        })
        .unwrap();
        source.set_continuation_max_bytes(4096).unwrap();
        source.vt_write(b"PRIMARY\x1b[3;4H\x1b7\x1b[?1049hALT\x1b]2;par");
        let bytes = snapshot::encode(&source).unwrap();
        let mut buffer = SnapshotBuffer::default();
        let mut restored = None;
        for chunk in bytes.chunks(13) {
            if let Some(Loaded::Whole(t, tail)) = buffer.push(chunk).unwrap() {
                assert!(tail.is_empty());
                restored = Some(t);
            }
        }
        let mut restored = restored.unwrap();
        let tail = b"tial title\x1b\\\x1b[?1049l\x1b8Z";
        source.vt_write(tail);
        restored.vt_write(tail);
        assert_eq!(text(&restored), text(&source));
        assert_eq!(restored.cursor_x().unwrap(), source.cursor_x().unwrap());
        assert_eq!(restored.cursor_y().unwrap(), source.cursor_y().unwrap());
        assert_eq!(restored.title().unwrap(), "partial title");
        assert!(text(&restored).contains("PRIMARY"));
    }
    #[test]
    fn invalid_envelope_and_record_lengths_rejected() {
        assert!(SnapshotBuffer::default().push(b"not-a-snapshot").is_err());
        let mut bytes = b"GHOSTSNP\x01\x00".to_vec();
        bytes.extend_from_slice(&[1, 0, 255, 255, 255, 255, 0, 0, 0, 0]);
        assert!(SnapshotBuffer::default().push(&bytes).is_err());
    }
    #[test]
    fn corrupt_snapshot_is_never_published_and_live_tail_is_separate() {
        let t = Terminal::new(TerminalOptions {
            cols: 40,
            rows: 5,
            ..Default::default()
        })
        .unwrap();
        let mut bytes = snapshot::encode(&t).unwrap().to_vec();
        let mut with_tail = bytes.clone();
        with_tail.extend_from_slice(b"LIVE");
        let Some(Loaded::Whole(_, tail)) = SnapshotBuffer::default().push(&with_tail).unwrap() else {
            panic!("whole snapshot")
        };
        assert_eq!(tail, b"LIVE");
        bytes[20] ^= 1;
        assert!(SnapshotBuffer::default().push(&bytes).is_err());
    }
    /// The split that tm makes: screen, READY, the DEFERRED marker, live
    /// output; the history apart. Together they decode as the original.
    #[test]
    fn deferred_history_comes_apart_and_completes_the_snapshot() {
        let mut source = Terminal::new(TerminalOptions { cols: 20, rows: 3, ..Default::default() }).unwrap();
        for i in 0..50 {
            source.vt_write(format!("line {i}\r\n").as_bytes());
        }
        let bytes = snapshot::encode(&source).unwrap().to_vec();
        // Find the end of READY (tag 5).
        let mut at = 10;
        let ready = loop {
            let tag = u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
            let len = u32::from_le_bytes(bytes[at + 2..at + 6].try_into().unwrap()) as usize;
            at += 10 + len;
            if tag == 5 {
                break at;
            }
        };
        let payload = br#"{"id":7}"#;
        let mut stream = bytes[..ready].to_vec();
        stream.extend_from_slice(&DEFERRED.to_le_bytes());
        stream.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        stream.extend_from_slice(&[0; 4]);
        stream.extend_from_slice(payload);
        stream.extend_from_slice(b"LIVE");
        let mut buffer = SnapshotBuffer::default();
        assert!(buffer.push(&stream[..ready - 3]).unwrap().is_none());
        assert!(buffer.push(&stream[ready - 3..ready]).unwrap().is_none());
        assert!(buffer.take_ready().is_some());
        let loaded = buffer.push(&stream[ready..]).unwrap();
        let Some(Loaded::Deferred { mut screen, channel, marker, tail }) = loaded else {
            panic!("deferred")
        };
        assert_eq!((channel, marker, tail.as_slice()), (7, 10 + payload.len(), &b"LIVE"[..]));
        screen.extend_from_slice(&bytes[ready..]);
        assert_eq!(text(&decode(&screen).unwrap()), text(&source));
    }
}

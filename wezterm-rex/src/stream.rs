//! Network reads run on shared I/O workers, independently of the thread
//! parsing each pane. Never hold a terminal lock while waiting for bytes.
use crate::{transport::Socket, wire};
use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;
use std::sync::OnceLock;
use tokio::{runtime::Runtime, sync::mpsc};
use tokio_tungstenite::tungstenite::Bytes;

const SLOTS: usize = 4;
const MAX_BATCH: usize = 64 * 1024;
const MAX_FRAMES: usize = 32;

/// Runtime::block_on runs the non-Send terminal decoder on its calling
/// thread. Only the socket tasks migrate between the I/O threads.
pub(crate) fn runtime() -> Result<&'static Runtime> {
    static IO: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    IO.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("rex-reader")
            .enable_all()
            .build()
    })
    .as_ref()
    .map_err(|e| anyhow::anyhow!("starting Rex readers: {e}"))
}

pub(crate) struct Batch {
    first: Bytes,
    rest: Vec<Bytes>,
    pub len: usize,
}

impl Batch {
    fn new(frame: Bytes) -> Self {
        Self {
            len: frame.len(),
            first: frame,
            rest: Vec::new(),
        }
    }

    pub fn slices(&self) -> impl Iterator<Item = &[u8]> {
        std::iter::once(self.first.as_ref()).chain(self.rest.iter().map(|f| f.as_ref()))
    }
}

pub(crate) struct Reader {
    queue: mpsc::Receiver<Batch>,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        // Also cancels a quiet socket, which might otherwise never wake up.
        self.task.abort();
    }
}

impl Reader {
    pub fn start(mut socket: Socket) -> Self {
        let (tx, queue) = mpsc::channel(SLOTS);
        let task = tokio::spawn(async move {
            let mut next = None;
            while let Ok(slot) = tx.reserve().await {
                let first = match next.take() {
                    Some(frame) => frame,
                    None => wire::next_binary(&mut socket).await?,
                };
                ensure!(
                    (1..=MAX_BATCH).contains(&first.len()),
                    "invalid terminal message size"
                );
                let mut batch = Batch::new(first);
                // Only consume immediately available frames. No timer for
                // individual keystrokes or a complete synchronized redraw.
                while batch.len < MAX_BATCH && batch.rest.len() + 1 < MAX_FRAMES {
                    match wire::next_binary(&mut socket).now_or_never() {
                        None => break,
                        Some(Ok(frame))
                            if !frame.is_empty() && frame.len() <= MAX_BATCH - batch.len =>
                        {
                            batch.len += frame.len();
                            batch.rest.push(frame);
                        }
                        Some(Ok(frame)) => {
                            next = Some(frame);
                            break;
                        }
                        Some(Err(error)) => {
                            slot.send(batch);
                            return Err(error);
                        }
                    }
                }
                slot.send(batch);
            }
            Ok(())
        });
        Self { queue, task }
    }

    pub fn buffered(&self) -> bool {
        !self.queue.is_empty()
    }

    pub async fn recv(&mut self) -> Result<Batch> {
        if let Some(batch) = self.queue.recv().await {
            return Ok(batch);
        }
        // The channel closes after every queued byte has been consumed.
        // Only at that point can the parser's offset be used for RESUME.
        (&mut self.task)
            .await
            .context("Rex socket reader stopped")??;
        anyhow::bail!("Rex output ended")
    }
}

/// Optional counters for contiguous output bursts. Include handoff time,
/// terminal lock contention and parser work. Never count an idle prompt.
#[derive(Default)]
pub(crate) struct Stats {
    since: Option<std::time::Instant>,
    last: Option<std::time::Instant>,
    busy: std::time::Duration,
    bytes: usize,
    batches: usize,
    buffered: usize,
}

impl Stats {
    pub fn record(&mut self, block: &str, start: std::time::Instant, len: usize, queued: bool) {
        if self
            .last
            .is_some_and(|last| start.duration_since(last) > std::time::Duration::from_millis(100))
        {
            *self = Self::default();
        }
        let since = *self.since.get_or_insert(start);
        let end = std::time::Instant::now();
        self.busy += end.duration_since(start);
        self.bytes += len;
        self.batches += 1;
        self.buffered += usize::from(queued);
        self.last = Some(end);
        if self.bytes >= 1024 * 1024 {
            let percent = 100.0 * self.busy.as_secs_f64() / end.duration_since(since).as_secs_f64();
            eprintln!(
                "rex-timing {block}: bytes={} batches={} queued={} parser_stage={percent:.1}% elapsed={:?}",
                self.bytes,
                self.batches,
                self.buffered,
                end.duration_since(since)
            );
            *self = Self::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::SinkExt;
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream,
        tungstenite::{Message, protocol::Role},
    };

    #[tokio::test]
    async fn backpressure_preserves_every_byte_before_disconnect() {
        let (a, b) = tokio::io::duplex(MAX_BATCH * 2);
        let socket =
            Socket::from_raw_socket(MaybeTlsStream::Plain(Box::new(a)), Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let mut reader = Reader::start(socket);
        let frames: Vec<_> = (0..160)
            .map(|i| {
                Bytes::from(vec![
                    i;
                    match i % 4 {
                        0 => 1,
                        1 => 65536,
                        2 => 37100,
                        _ => 42000,
                    }
                ])
            })
            .collect();
        let expected = frames.concat();
        let writer = tokio::spawn(async move {
            for frame in frames {
                peer.send(Message::Binary(frame)).await.unwrap();
            }
            peer.close(None).await.unwrap();
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while reader.queue.len() < SLOTS {
                tokio::task::yield_now().await;
            }
            assert!(!writer.is_finished());
            let mut output = Vec::new();
            while let Ok(batch) = reader.recv().await {
                assert!(batch.len <= MAX_BATCH && batch.slices().count() <= MAX_FRAMES);
                for part in batch.slices() {
                    output.extend_from_slice(part);
                }
            }
            writer.await.unwrap();
            assert_eq!(output.len(), expected.len());
            assert!(output == expected);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn tiny_output_does_not_wait_for_another_frame_and_drop_closes_reader() {
        use tokio::io::AsyncReadExt;
        let (a, mut b) = tokio::io::duplex(128);
        let socket =
            Socket::from_raw_socket(MaybeTlsStream::Plain(Box::new(a)), Role::Client, None).await;
        let mut reader = Reader::start(socket);
        use tokio::io::AsyncWriteExt;
        b.write_all(&[0x82, 1, b'x']).await.unwrap();
        let timeout = std::time::Duration::from_secs(1);
        let batch = tokio::time::timeout(timeout, reader.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch.first.as_ref(), b"x");
        drop(reader);
        assert_eq!(
            tokio::time::timeout(timeout, b.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
}

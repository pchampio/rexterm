use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

/// Maximum tested control schema. Each successful hello selects the
/// actual revision, including when a reconnect reaches an older daemon.
pub const API_REVISION: u64 = 46;
const MIN_REVISION: u64 = 10;

#[derive(Debug)]
pub struct RpcError(pub Value);
impl std::fmt::Display for RpcError {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {write!(f,"Rex: {}",self.0)}
}
impl std::error::Error for RpcError {}

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub type Socket = WebSocketStream<MaybeTlsStream<Box<dyn Io>>>;

pub async fn socket(endpoint: &str, path: &str, protocol: &str) -> Result<Socket> {
    // Work both as a standalone crate and inside a GUI that may have already
    // selected its TLS provider through another dependency.
    let _ = rustls::crypto::ring::default_provider().install_default();
    tokio::time::timeout(Duration::from_secs(10), async {
        let (mut url, stream): (_, Box<dyn Io>) =
            if let Some(path) = endpoint.strip_prefix("unix://") {
                (
                    url::Url::parse("ws://localhost")?,
                    Box::new(tokio::net::UnixStream::connect(path).await?),
                )
            } else {
                let mut url = url::Url::parse(endpoint)?;
                let scheme = match url.scheme() {
                    "https" | "wss" => "wss",
                    "http" | "ws" => "ws",
                    _ => bail!("Rex endpoint must be unix://, https:// or http://"),
                };
                url.set_scheme(scheme)
                    .map_err(|_| anyhow::anyhow!("invalid endpoint"))?;
                let stream = tokio::net::TcpStream::connect((
                    url.host_str().context("missing host")?,
                    url.port_or_known_default().context("missing port")?,
                ))
                .await?;
                stream.set_nodelay(true)?;
                (url, Box::new(stream))
            };
        url.set_path(path);
        url.set_query(None);
        let mut request = url.as_str().into_client_request()?;
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", protocol.parse()?);
        // Compression, as the rex CLI asks for it (permessage-deflate). Over
        // TLS the layer would sit under the encryption, so wss goes without.
        let stream: Box<dyn Io> = if url.scheme() == "ws" {
            request
                .headers_mut()
                .insert("Sec-WebSocket-Extensions", crate::deflate::OFFER.parse()?);
            Box::new(crate::deflate::Inflating::new(stream))
        } else {
            stream
        };
        let (socket, response) = tokio_tungstenite::client_async_tls(request, stream).await?;
        ensure!(
            response
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|v| v.to_str().ok())
                == Some(protocol),
            "Rex subprotocol not negotiated"
        );
        Ok(socket)
    })
    .await
    .context("Rex connection timed out")?
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub payload: Value,
    pub seq: u64,
}
struct Request {
    method: String,
    payload: Value,
    reply: flume::Sender<Result<Reply>>,
}
struct Pending {
    replies: Vec<flume::Sender<Result<Reply>>>,
    deadline: Instant,
}
impl Pending {
    fn fail(&self, message: &str) {
        for tx in &self.replies {
            let _ = tx.send(Err(anyhow::anyhow!("{message}")));
        }
    }
}

// Only replace adjacent absolute state for the same target. Clicks, drags
// with different buttons, focus changes, relative movement and keys are barriers.
fn replaces(old: &Request, new: &Request) -> bool {
    let (a, b) = (&old.payload, &new.payload);
    if old.method != new.method
        || a["session_id"] != b["session_id"]
        || !a["block_id"].is_string()
        || a["block_id"] != b["block_id"]
    {
        return false;
    }
    match old.method.as_str() {
        "com.superlogical.terminal.resize" => true,
        "block.event" => {
            let (x, y) = (&a["event"], &b["event"]);
            x["type"] == "mouse"
                && y["type"] == "mouse"
                && x["payload"]["action"] == "motion"
                && y["payload"]["action"] == "motion"
                && x["payload"]["button"] == y["payload"]["button"]
                && x["payload"]["mods"] == y["payload"]["mods"]
        }
        _ => false,
    }
}

fn prepare_creation(api: u64, method: &str, payload: &mut Value) -> Result<()> {
    use ring::rand::{SecureRandom, SystemRandom};
    if api >= 26
        && matches!(
            method,
            "session.create"
                | "session.new_window"
                | "session.new_split"
                | "session.new_layer"
                | "session.new_block"
        )
        && payload.is_object()
        && payload.get("idempotency_key").is_none()
    {
        let mut bytes = [0; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("Rex request id"))?;
        payload["idempotency_key"] = json!(format!("{:032x}", u128::from_le_bytes(bytes)));
    }
    Ok(())
}

async fn send_batch(
    ws: &mut Socket,
    first: Request,
    rx: &flume::Receiver<Request>,
    pending: &mut HashMap<String, Pending>,
    next_id: &mut u64,
    api: u64,
    max_message: usize,
) -> Result<()> {
    // Don't wait to fill a batch. Preserve one FIFO of JSON messages and
    // individual response IDs, with one flush for an already queued burst.
    let mut batch: Vec<(Request, Pending)> = Vec::new();
    for request in std::iter::once(first)
        .chain(rx.try_iter())
        .take((256 - pending.len()).min(32))
    {
        if let Some((prev, waiters)) = batch.last_mut() {
            if replaces(prev, &request) {
                prev.payload = request.payload;
                waiters.replies.push(request.reply);
                continue;
            }
        }
        let waiters = Pending {
            replies: vec![request.reply.clone()],
            deadline: Instant::now() + Duration::from_secs(10),
        };
        batch.push((request, waiters));
    }
    for (mut request, waiters) in batch {
        *next_id += 1;
        let id = next_id.to_string();
        prepare_creation(api, &request.method, &mut request.payload)?;
        let text =
            json!({"type":"request","id":id,"method":request.method,"payload":request.payload})
                .to_string();
        if text.len() > max_message {
            waiters.fail("Rex request exceeds negotiated message limit");
            continue;
        }
        pending.insert(id, waiters);
        ws.feed(Message::text(text)).await?;
    }
    ws.flush().await?;
    Ok(())
}

/// The events of a control connection, as Client::connect returns them.
pub type Events = flume::Receiver<Value>;
#[derive(Clone)]
pub struct Client {
    requests: flume::Sender<Request>,
    revision: std::sync::Arc<std::sync::atomic::AtomicU64>,
    identity: std::sync::Arc<std::sync::Mutex<String>>,
    connected: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Client {
    /// Starts one I/O thread. All GUI requests await channels, never blocking its event loop.
    pub async fn connect(endpoint: String) -> Result<(Self, flume::Receiver<Value>)> {
        let (tx, rx) = flume::bounded::<Request>(256);
        let (events_tx, events_rx) = flume::bounded(4096);
        let (ready_tx, ready_rx) = flume::bounded(1);
        let connected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let online = connected.clone();
        let revision = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let negotiated = revision.clone();
        let identity = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let id = identity.clone();
        std::thread::Builder::new().name("rex-control".into()).spawn(move || {
            let result=(|| -> Result<()> {
                tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
                    let mut token:Option<String>=None;let mut first=true;let mut next_id=0u64;
                    loop {
                        let connection=hello(&endpoint,token.as_deref()).await;
                        let (mut ws,welcome)=match connection {
                            Ok(c)=>c,
                            Err(e) if first=>return Err(e),
                            Err(e)=>{
                                // Expired client tokens require a fresh client. The domain will
                                // attach its session and reconcile its view before accepting input.
                                if e.to_string()=="Rex rejected hello" {token=None;}
                                if rx.is_disconnected() || events_tx.is_disconnected(){return Ok(())}
                                tokio::time::sleep(Duration::from_millis(500)).await;continue
                            }
                        };
                        let api = welcome["api_revision"].as_u64().context("missing API revision")?;
                        negotiated.store(api, std::sync::atomic::Ordering::Release);
                        *id.lock().unwrap()=welcome["client"]["id"].as_str().unwrap_or("").to_owned();
                        token=welcome["client"]["reconnect_token"].as_str().map(str::to_owned);
                        let max_message=welcome["limits"]["max_message_bytes"].as_u64().context("missing Rex message limit")? as usize;
                        online.store(true,std::sync::atomic::Ordering::Release);
                        if first {ready_tx.send(Ok(())).ok();first=false;}
                        else {events_tx.try_send(json!({"type":"reconnected","resumed":welcome["client"]["resumed"]})).context("Rex event consumer unavailable")?;}
                        let mut pending:HashMap<String,Pending>=HashMap::new();
                        let mut expiry=tokio::time::interval(Duration::from_millis(100));
                        let served:Result<()> = async {
                            loop {tokio::select! {
                                _=expiry.tick()=>{
                                    pending.retain(|_,p|{
                                        if Instant::now()>=p.deadline {p.fail("Rex request timed out; outcome unknown, not retried");false}
                                        else {p.replies.iter().any(|r|!r.is_disconnected())}
                                    });
                                },
                                request=rx.recv_async(), if pending.len()<256=>{
                                    let Ok(request)=request else{return Ok(())};
                                    tokio::time::timeout(Duration::from_secs(10),
                                        send_batch(&mut ws,request,&rx,&mut pending,&mut next_id,api,max_message)).await??;
                                },
                                message=ws.next()=>match message.context("Rex disconnected")?? {
                                    Message::Text(text)=>{
                                        let value:Value=serde_json::from_str(&text)?;
                                        if value["type"]=="response" {
                                            if let Some(p)=value["id"].as_str().and_then(|id|pending.remove(id)) {
                                                let result=if value.get("error").is_some_and(|e|!e.is_null()){Err(anyhow::Error::new(RpcError(value["error"].clone())))}
                                                else {Ok(Reply{payload:value["payload"].clone(),seq:value["seq"].as_u64().context("Rex reply missing sequence")?})};
                                                for tx in p.replies.iter().skip(1) {
                                                    let _ = tx.send(result.as_ref().cloned().map_err(|e|anyhow::anyhow!("{e}")));
                                                }
                                                p.replies[0].send(result).ok();
                                            }
                                        } else if value["type"]=="event" {
                                            // A prompt (rex.ui) or a call on another server: this
                                            // client shows no prompts and makes no such calls. Say
                                            // so at once, so the action does not wait for its
                                            // timeout, and the other apps keep the prompt.
                                            let kind=value["payload"]["type"].as_str().unwrap_or("");
                                            if let ("client_prompt_requested"|"client_call_requested",Some(call))=(kind,value["payload"]["payload"]["call_id"].as_str()) {
                                                next_id+=1;
                                                let reply=json!({"type":"request","id":next_id.to_string(),"method":"client.reply","payload":{"call_id":call,
                                                    "error":{"code":"not_supported","message":"WezTerm Rex does not show Rex prompts or call other servers"}}});
                                                tokio::time::timeout(Duration::from_secs(10),ws.send(Message::text(reply.to_string()))).await??;
                                                continue;
                                            }
                                            events_tx.try_send(value).context("Rex event consumer stalled or closed")?;
                                        }
                                    },
                                    Message::Close(_)=>bail!("Rex disconnected"),
                                    _=>ws.flush().await?,
                                }
                            }}
                        }.await;
                        online.store(false,std::sync::atomic::Ordering::Release);
                        for (_,p) in pending {p.fail("Rex disconnected; request outcome unknown, not retried");}
                        // Nothing queued before a disconnect is replayed after it.
                        for r in rx.try_iter(){r.reply.send(Err(anyhow::anyhow!("Rex disconnected before request was sent"))).ok();}
                        if served.is_ok() || rx.is_disconnected() || events_tx.is_disconnected(){return Ok(())}
                        events_tx.try_send(json!({"type":"disconnected","message":served.unwrap_err().to_string()})).context("Rex event consumer unavailable")?;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
            })();
            online.store(false,std::sync::atomic::Ordering::Release);
            if let Err(error)=result {ready_tx.send(Err(anyhow::anyhow!("{error:#}"))).ok();events_tx.try_send(json!({"type":"disconnected","message":format!("{error:#}")})).ok();}
        })?;
        ready_rx.recv_async().await??;
        Ok((
            Self {
                requests: tx,
                revision,
                identity,
                connected,
            },
            events_rx,
        ))
    }
    pub fn api_revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn id(&self) -> String { self.identity.lock().unwrap().clone() }
    pub fn is_connected(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::Acquire)
    }
    /// Enqueue synchronously to preserve key/mouse order; await acknowledgement elsewhere.
    pub fn enqueue(
        &self,
        method: &str,
        payload: Value,
    ) -> Result<impl std::future::Future<Output = Result<Value>> + Send + 'static> {
        ensure!(
            self.is_connected(),
            "Rex control is disconnected; request not sent"
        );
        let (reply, rx) = flume::bounded(1);
        self.requests
            .try_send(Request {
                method: method.into(),
                payload,
                reply,
            })
            .map_err(|e| anyhow::anyhow!("Rex input queue unavailable: {e}"))?;
        Ok(async move {
            Ok(rx
                .recv_async()
                .await
                .context("Rex connection closed before acknowledgement")??
                .payload)
        })
    }
    pub async fn call(&self, method: &str, payload: Value) -> Result<Value> {
        Ok(self.call_reply(method, payload).await?.payload)
    }
    /// Bootstrap consumers must retain seq and discard older queued events.
    pub async fn call_reply(&self, method: &str, payload: Value) -> Result<Reply> {
        ensure!(
            self.is_connected(),
            "Rex control is disconnected; request not sent"
        );
        let (reply, rx) = flume::bounded(1);
        self.requests
            .send_async(Request {
                method: method.into(),
                payload,
                reply,
            })
            .await
            .context("Rex connection closed")?;
        rx.recv_async()
            .await
            .context("Rex connection closed before reply")?
    }
}

async fn hello(endpoint: &str, token: Option<&str>) -> Result<(Socket, Value)> {
    let mut ws = socket(endpoint, "/api/control", "rex.control.v1").await?;
    let mut hello = json!({"type":"hello","api_revision":API_REVISION,"api_min_revision":MIN_REVISION,"client":{"kind":"app","platform":"linux","name":"WezTerm Rex"}});
    if let Some(token) = token {
        hello["reconnect_token"] = json!(token);
    }
    ws.send(Message::text(hello.to_string())).await?;
    let welcome = tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await?
        .context("no welcome")??;
    let welcome: Value = serde_json::from_str(welcome.to_text()?)?;
    ensure!(welcome["type"] == "welcome", "Rex rejected hello");
    ensure!(
        welcome["protocol"] == "rex.control.v1",
        "unexpected Rex control protocol"
    );
    let revision = welcome["api_revision"]
        .as_u64()
        .context("missing negotiated API revision")?;
    ensure!(
        (MIN_REVISION..=API_REVISION).contains(&revision),
        "unsupported Rex API revision {revision}"
    );
    Ok((ws, welcome))
}

/// The JSON-encoded size that one piece of input text may have. Every Rex
/// server accepts messages of at least 64 KiB (`limits.max_message_bytes`
/// is never lower), and the request around the text needs a few hundred
/// bytes, so pieces of this size always fit, whatever the server's limit.
pub const INPUT_CHUNK_JSON_BYTES: usize = 56 * 1024;

/// The bytes that `c` takes inside a JSON string, as serde_json writes it.
fn json_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// `text` cut into pieces that each take at most `budget` bytes once
/// JSON-encoded. A paste of newlines doubles in size when encoded, and a
/// request over the server's limit is refused, so the size is counted
/// after encoding. Pieces end on character boundaries.
pub fn json_text_chunks(text: &str, budget: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let (mut start, mut size) = (0, 0);
    for (index, c) in text.char_indices() {
        let len = json_char_len(c);
        if size + len > budget && index > start {
            pieces.push(&text[start..index]);
            (start, size) = (index, 0);
        }
        size += len;
    }
    if start < text.len() || pieces.is_empty() {
        pieces.push(&text[start..]);
    }
    pieces
}

#[cfg(test)]
mod chunk_tests {
    use super::*;

    #[test]
    fn short_text_is_one_piece() {
        assert_eq!(json_text_chunks("ls -la\n", 100), vec!["ls -la\n"]);
        assert_eq!(json_text_chunks("", 100), vec![""]);
    }

    #[test]
    fn pieces_fit_once_encoded_and_join_back() {
        let text = "a\"b\\c\n".repeat(40_000) + &"é€😀\u{1}\t".repeat(20_000);
        let pieces = json_text_chunks(&text, INPUT_CHUNK_JSON_BYTES);
        assert!(pieces.len() > 1);
        assert_eq!(pieces.concat(), text);
        for piece in pieces {
            let encoded = serde_json::to_string(piece).unwrap();
            // The two quotes are the request's, not the budget's.
            assert!(encoded.len() - 2 <= INPUT_CHUNK_JSON_BYTES, "{}", encoded.len());
        }
    }

    #[test]
    fn newlines_count_twice() {
        let text = "\n".repeat(10);
        let pieces = json_text_chunks(&text, 8);
        assert_eq!(pieces, vec!["\n\n\n\n", "\n\n\n\n", "\n\n"]);
    }
}

#[cfg(test)]
mod burst_tests {
    use super::*;

    #[test]
    fn creation_keys_use_negotiated_schema_and_respect_callers() {
        let mut payload = json!({});
        prepare_creation(19, "session.create", &mut payload).unwrap();
        prepare_creation(46, "block.event", &mut payload).unwrap();
        assert_eq!(payload, json!({}));
        prepare_creation(26, "session.new_split", &mut payload).unwrap();
        let key = payload["idempotency_key"].as_str().unwrap().to_string();
        prepare_creation(46, "session.new_split", &mut payload).unwrap();
        assert_eq!(payload["idempotency_key"], key);
        let mut other = json!({});
        prepare_creation(46, "session.new_split", &mut other).unwrap();
        assert_ne!(other["idempotency_key"], key);
    }

    #[test]
    fn only_adjacent_absolute_state_is_replaceable() {
        let req = |block, kind, action, button| Request {
            method: "block.event".into(), reply: flume::bounded(1).0,
            payload: json!({"session_id":"s","block_id":block,"event":{"type":kind,"payload":{"action":action,"button":button}}}),
        };
        let motion = req("a","mouse","motion","none");
        assert!(replaces(&motion, &motion));
        for other in [req("b","mouse","motion","none"),req("a","mouse","press","none"),
            req("a","mouse","motion","left"),req("a","key","press","none"),req("a","wheel","motion","none")] {
            assert!(!replaces(&motion,&other));
        }
    }
}

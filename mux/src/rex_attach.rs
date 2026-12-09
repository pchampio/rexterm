//! Shell-initiated attachment: tm, in a local pane or after `ssh HOST`, asks
//! the GUI (one escape sequence) to show a session of its Rex server.
//!
//! The GUI connects to that server itself. A local helper gives the server's
//! Unix socket. After SSH, the GUI opens its own `ssh -L` forward of that
//! socket with the options of the pane's ssh command (see rex_tunnel), as
//! `rex -S ssh://HOST` does. The terminal carries nothing but the request
//! and the answer: tm ends as soon as the GUI answers.
use crate::{Mux, Domain, pane::PaneId, rex::RexDomain, rex_tunnel::Tunnel};
use anyhow::{Result,Context};
use serde_json::{Value,json};
use std::{collections::HashMap,sync::{Arc,Mutex,LazyLock}};
use wezterm_rex::transport::{Client,Events};
static TUNNELS: LazyLock<Mutex<HashMap<PaneId,Arc<Tunnel>>>> = LazyLock::new(||Mutex::new(HashMap::new()));
/// The pane's attachment: tm's token and, once it exists, the domain.
static SOURCES: LazyLock<Mutex<HashMap<PaneId,(String,Option<usize>)>>> = LazyLock::new(||Mutex::new(HashMap::new()));
/// The version of the request, in tm's hello.
const VERSION: u64 = 2;

pub fn handle(pane_id:PaneId, bytes:Vec<u8>) {
    let result=(||->Result<()> {
        anyhow::ensure!(bytes.len()<128*1024,"Rex attachment request exceeds limit");
        let message:Value=serde_json::from_slice(&bytes)?;
        let token=message["token"].as_str().context("Rex attachment token")?.to_owned();
        if message["type"]=="cancel" {
            // tm stopped waiting (Ctrl-C): no answer may reach the shell.
            let mut sources=SOURCES.lock().unwrap();
            if sources.get(&pane_id).is_some_and(|(t,d)|t==&token && d.is_none()) {sources.remove(&pane_id);}
            return Ok(());
        }
        anyhow::ensure!(message["type"]=="hello","unknown Rex attachment message");
        // WEZTERM_REX_TIMING=1: when the attach request came (for benchmarks).
        if std::env::var_os("WEZTERM_REX_TIMING").is_some() {
            let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0,|d|d.as_millis());
            eprintln!("rex-timing hello at {now} ms");
        }
        anyhow::ensure!(token.len()==32 && token.bytes().all(|b|b.is_ascii_hexdigit()),"invalid Rex attachment token");
        let pane=Mux::get().get_pane(pane_id).context("attachment shell exited")?;
        if message["version"]!=VERSION {
            answer(&pane,json!({"type":"failed","token":token,
                "error":"this WezTerm and this tm differ in version: install the same one on both machines"}));
            anyhow::bail!("unsupported Rex attachment version {}",message["version"]);
        }
        let session=message["session"].as_str().unwrap_or("main").to_owned();
        anyhow::ensure!(!session.is_empty() && session.len()<=256,"invalid Rex session name");
        {
            let mut sources=SOURCES.lock().unwrap();
            anyhow::ensure!(!sources.contains_key(&pane_id),"shell already attaching to Rex");
            sources.insert(pane_id,(token.clone(),None));
        }
        promise::spawn::spawn_into_main_thread(async move {
            promise::spawn::spawn(async move {
                if let Err(error)=attach(pane_id,token,session,message).await {
                    release(pane_id);
                    log::error!("Rex shell attachment: {error:#}");
                }
            }).detach();
        }).detach();
        Ok(())
    })();
    if let Err(e)=result {log::warn!("Rex attachment: {e:#}");}
}

/// Writes a JSON line to tm (the pane's input).
fn answer(pane:&Arc<dyn crate::pane::Pane>,message:Value) {
    let mut bytes=message.to_string().into_bytes();bytes.push(b'\n');
    if let Err(e)=pane.writer().write_all(&bytes) {log::warn!("Rex attachment answer: {e:#}");}
}

fn waiting(pane_id:PaneId,token:&str)->bool {
    SOURCES.lock().unwrap().get(&pane_id).is_some_and(|(t,d)|t==token && d.is_none())
}

async fn attach(pane_id:PaneId,token:String,session:String,request:Value)->Result<()> {
    let mux=Mux::get();
    let pane=mux.get_pane(pane_id).context("attachment shell exited")?;
    let (_,window,tab)=mux.resolve_pane_id(pane_id).context("attachment shell has no window")?;
    let (endpoint,connected)=match reach(&pane,&request,pane_id).await {
        Ok(reached)=>reached,
        Err(error)=>{
            if waiting(pane_id,&token) {answer(&pane,json!({"type":"failed","token":token,"error":format!("{error:#}")}));}
            return Err(error);
        }
    };
    if !waiting(pane_id,&token) {
        if let Some(tunnel)=TUNNELS.lock().unwrap().remove(&pane_id) {std::thread::spawn(move||tunnel.close());}
        anyhow::bail!("Rex attachment cancelled");
    }
    let domain=Arc::new(RexDomain::new(config::RexDomain {
        name:format!("rex-shell-{pane_id}"),endpoint,session,
        initial_cwd:request["cwd"].as_str().map(str::to_owned),
        remote_shell:request["remote"].as_bool().unwrap_or(false),
        independent:request["independent"].as_bool().unwrap_or(false),
    }));
    if let Some((client,events))=connected {domain.use_connection(client,events);}
    let id=domain.domain_id();
    SOURCES.lock().unwrap().insert(pane_id,(token.clone(),Some(id)));
    domain.bind_attachment(pane_id,window,tab);
    let dynamic:Arc<dyn Domain>=domain.clone();mux.add_domain(&dynamic);
    // tm ends here: from now on, the shell reads its input again.
    answer(&pane,json!({"type":"attached","token":token}));
    if let Err(error)=domain.attach(Some(window)).await {
        domain.detach().ok();
        crate::localpane::emit_output_for_pane(pane_id,&format!("\r\nRex attachment failed: {error:#}\r\n"));
        return Err(error);
    }
    if domain.state()!=crate::domain::DomainState::Attached {return Ok(());}
    // Keep the connection shell alive in the mux, but replace its single-pane
    // tab with the server's native tabs until the user detaches.
    if mux.get_tab(tab).is_some_and(|t|t.iter_panes().len()==1) {
        if let Some(mut win)=mux.get_window_mut(window) {win.remove_tab_id(tab);}
    }
    Ok(())
}

pub fn release(pane_id:PaneId) {
    SOURCES.lock().unwrap().remove(&pane_id);
    if let Some(tunnel)=TUNNELS.lock().unwrap().remove(&pane_id) {std::thread::spawn(move||tunnel.close());}
}

/// The endpoint of the helper's server, and for SSH the connection that
/// checked it (the domain keeps it as its control connection).
async fn reach(pane:&Arc<dyn crate::pane::Pane>,request:&Value,pane_id:PaneId)->Result<(String,Option<(Client,Events)>)> {
    let process=pane.get_foreground_process_info(crate::pane::CachePolicy::FetchImmediate).context("no foreground process in this pane")?;
    // A local helper may use its Unix socket directly. Trust it only when
    // the foreground process is that exact helper: a remote SSH peer must
    // not reach arbitrary local sockets.
    let helper=Some(u64::from(process.pid))==request["pid"].as_u64()
        && process.executable.file_name().is_some_and(|n|n.to_string_lossy().starts_with("python"))
        && process.argv.get(1).is_some_and(|arg|std::path::Path::new(arg).file_name().is_some_and(|n|n=="tm" || n=="rex-attach"));
    if helper {
        let endpoint=request["endpoint"].as_str().filter(|e|e.starts_with("unix:///")).context("the helper gave no Unix socket")?;
        return Ok((endpoint.to_owned(),None));
    }
    let (tunnel,connection)=direct(process,request,pane_id).await?;
    let endpoint=tunnel.endpoint();
    TUNNELS.lock().unwrap().insert(pane_id,tunnel);
    Ok((endpoint,Some(connection)))
}

/// The SSH forward to the helper's server, with the options of the pane's
/// ssh command, once the server there proves to be the helper's
/// (server.status gives the instance_id that the helper saw).
async fn direct(process:procinfo::LocalProcessInfo,request:&Value,pane_id:PaneId)->Result<(Arc<Tunnel>,(Client,Events))> {
    let instance=request["instance_id"].as_str().context("the helper gave no server instance_id")?.to_owned();
    let remote=request["endpoint"].as_str().and_then(|e|e.strip_prefix("unix://"))
        .filter(|p|crate::rex_tunnel::valid_remote_socket(p)).context("the helper gave no usable socket path")?.to_owned();
    anyhow::ensure!(process.executable.file_name().is_some_and(|n|n=="ssh"),
        "this pane runs {}, not ssh: run tm on this machine, or right after ssh HOST",process.executable.display());
    let argv=process.argv;
    let start=std::time::Instant::now();
    let tunnel=smol::unblock(move||Tunnel::open(&argv,&remote,&pane_id.to_string())).await?;
    let forwarded=start.elapsed();
    let (client,events)=Client::connect(tunnel.endpoint()).await?;
    let status=client.call("server.status",json!({})).await?;
    anyhow::ensure!(status["instance_id"].as_str()==Some(instance.as_str()),"ssh reaches another Rex server than the one tm started");
    if std::env::var_os("WEZTERM_REX_TIMING").is_some() {
        eprintln!("rex-timing direct: forward after {forwarded:?}, server checked after {:?}",start.elapsed());
    }
    Ok((tunnel,(client,events)))
}

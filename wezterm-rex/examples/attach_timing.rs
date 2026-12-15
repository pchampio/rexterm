//! How long a block takes to load on attach: the snapshot's size, the time
//! to its screen (READY) and to its end, and the time until a pane (the
//! actor) has merged the history.
//!
//! attach_timing ENDPOINT SESSION_ID BLOCK_ID
use serde_json::json;
use std::time::Instant;
use wezterm_rex::{snapshot::SnapshotBuffer, transport, wire};

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let (endpoint, session, block) = (args[1].clone(), args[2].clone(), args[3].clone());
    let (client, _events) = transport::Client::connect(endpoint.clone()).await?;
    client.call("session.attach", json!({"session_id":session})).await?;
    // The raw stream.
    let start = Instant::now();
    let ticket = client
        .call("data.connect", json!({"session_id":session,"block_id":block,"data_ref_id":"terminal","subprotocol":wire::PROTOCOL}))
        .await?;
    let mut ws = transport::socket(&endpoint, "/api/data", wire::PROTOCOL).await?;
    wire::handshake(&mut ws, ticket["ticket"].as_str().unwrap()).await?;
    let mut decoder = SnapshotBuffer::default();
    let (mut total, mut ready) = (0usize, None);
    let mut raw = vec![];
    loop {
        let bytes = wire::next_binary(&mut ws).await?;
        total += bytes.len();
        raw.extend_from_slice(&bytes);
        let complete = decoder.push(&bytes)?;
        if ready.is_none() && decoder.take_ready().is_some() {
            ready = Some((start.elapsed(), total));
        }
        if complete.is_some() {
            break;
        }
    }
    println!(
        "stream: {} bytes; screen (READY) after {:?} and {} bytes; whole snapshot after {:?}",
        total,
        ready.map(|r| r.0),
        ready.map_or(0, |r| r.1),
        start.elapsed()
    );
    if let Ok(path) = std::env::var("SNAPSHOT_DUMP") {
        std::fs::write(path, &raw)?;
    }
    drop(ws);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // What a pane does: the screen, then the history.
    let start = Instant::now();
    let updates = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let seen = updates.clone();
    let actor = wezterm_rex::actor::Actor::start(endpoint, client, session, block, move |event| {
        use wezterm_rex::actor::Event;
        if matches!(event, Event::Updated | Event::Output(_)) {
            seen.lock().unwrap().push(start.elapsed());
        }
    })
    .await?;
    println!("actor: shown after {:?}", start.elapsed());
    for _ in 0..600 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        if updates.lock().unwrap().len() >= 2 {
            break;
        }
    }
    let total = actor.frame.lock().unwrap().total;
    println!("actor: updates at {:?}; {} lines", updates.lock().unwrap(), total);
    Ok(())
}

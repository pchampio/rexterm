//! Speculative reads only. Never take ownership, resize a PTY or clean up
//! sessions here. Only the normal attach path can make a preview interactive.
use super::*;
use std::time::{Duration, Instant};

const QUIET: Duration = Duration::from_millis(600);
const REFRESH: Duration = Duration::from_secs(5);
const MAX_PREVIEW_PANES: usize = 16;

impl RexDomain {
    pub(super) fn cache_sessions(&self, generation: usize, list: Vec<Value>) {
        let mut state = self.state.lock();
        if state.generation != generation {
            return;
        }
        // The previous session is also the rollback target during a switch.
        if self.switching.try_lock().is_some() {
            state
                .parked
                .retain(|p| list.iter().any(|s| s["session_id"] == p.id));
        }
        state.session_list = Some((Instant::now(), list));
    }

    fn quiet(&self, generation: usize, session: &str) -> bool {
        if self.switching.try_lock().is_none() || self.applying.try_lock().is_none() {
            return false;
        }
        let state = self.state.lock();
        state.generation == generation
            && state.session == session
            && state.client.as_ref().is_some_and(Client::is_connected)
            && state.panes.values().all(|pane| {
                let visible = Some(pane.id) == state.focused_pane
                    || state.active_tab_window.as_ref() == Some(&*pane.window.lock());
                !visible || pane.input.lock().activity.lock().elapsed() >= QUIET
            })
    }

    pub(super) fn start_idle_cache(&self, generation: usize) {
        let id = self.id;
        promise::spawn::spawn_into_main_thread(async move {
            let mut attempted = HashSet::new();
            let mut reset = Instant::now();
            loop {
                smol::Timer::after(Duration::from_millis(200)).await;
                let Some(domain) = Mux::get().get_domain(id) else {
                    break;
                };
                let Some(rex) = domain.downcast_ref::<RexDomain>() else {
                    break;
                };
                let session = {
                    let state = rex.state.lock();
                    if state.generation != generation {
                        break;
                    }
                    state.session.clone()
                };
                if !rex.quiet(generation, &session) {
                    continue;
                }
                if reset.elapsed() > Duration::from_secs(30) {
                    attempted.clear();
                    reset = Instant::now();
                }
                if let Err(error) = rex.warm_next(generation, &session, &mut attempted).await {
                    log::debug!("Rex idle preview: {error:#}");
                }
            }
        })
        .detach();
    }

    async fn warm_next(
        &self,
        generation: usize,
        current: &str,
        attempted: &mut HashSet<String>,
    ) -> Result<()> {
        let (client, _) = self.connection()?;
        let refresh = self
            .state
            .lock()
            .session_list
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= REFRESH);
        if refresh && attempted.insert("list".into()) {
            let list = client.call("session.list", json!({})).await?;
            self.cache_sessions(
                generation,
                list["sessions"].as_array().cloned().unwrap_or_default(),
            );
            attempted.remove("list");
            return Ok(());
        }
        let candidate = {
            let state = self.state.lock();
            state.session_list.as_ref().and_then(|(_, list)| {
                if state.parked.len() >= PARKED_SESSIONS {
                    return None;
                }
                list.iter()
                    .rev()
                    .filter_map(|s| s["session_id"].as_str())
                    .find(|&id| {
                        id != current
                            && !state.parked.iter().any(|p| p.id == id)
                            && !attempted.contains(id)
                    })
                    .map(str::to_owned)
            })
        };
        let pane = {
            let state = self.state.lock();
            // Warm the next session first, then the tabs in this session.
            if candidate.is_some() && state.parked.is_empty() {
                None
            } else {
                state
                    .panes
                    .values()
                    .find(|p| p.actor.needs_screen() && !attempted.contains(&p.block))
                    .cloned()
            }
        };
        if let Some(pane) = pane {
            attempted.insert(pane.block.clone());
            self.read_screen(&client, current, &pane).await?;
            log::debug!("Rex idle pane ready {}", pane.block);
            return Ok(());
        }
        if let Some(target) = candidate {
            attempted.insert(target.clone());
            // A short-lived observer keeps other sessions' events, ownership
            // and detach semantics independent of the live GUI connection.
            let (observer, _events) = Client::connect(self.config.endpoint.clone()).await?;
            if !self.quiet(generation, current) {
                attempted.remove(&target);
                return Ok(());
            }
            let reply = observer
                .call("session.attach", json!({"session_id":target}))
                .await?;
            let result = self
                .prepare_session(
                    generation,
                    current,
                    &target,
                    &reply["view"],
                    &client,
                    &observer,
                )
                .await;
            observer
                .call("session.detach", json!({"session_id":target}))
                .await
                .ok();
            if matches!(result, Ok(false)) {
                attempted.remove(&target);
            }
            return result.map(|_| ());
        }
        Ok(())
    }

    async fn prepare_session(
        &self,
        generation: usize,
        current: &str,
        target: &str,
        view: &Value,
        client: &Client,
        observer: &Client,
    ) -> Result<bool> {
        anyhow::ensure!(
            view["revision"].is_u64() && !view_is_empty(view),
            "empty preview"
        );
        let mut panes = HashMap::new();
        for window in view["windows"].as_array().context("preview windows")? {
            let wid = window["window_id"].as_str().context("preview window")?;
            for layer in window["layers"].as_array().context("preview layers")? {
                if layer["state"] == "minimized" {
                    continue;
                }
                for block in layer["blocks"].as_array().into_iter().flatten() {
                    let block = block["block_id"].as_str().context("preview block")?;
                    anyhow::ensure!(panes.len() < MAX_PREVIEW_PANES, "large session");
                    if !self.quiet(generation, current) {
                        return Ok(false);
                    }
                    let pane = RexPane::new(
                        self.id,
                        client.clone(),
                        self.config.endpoint.clone(),
                        target.to_owned(),
                        block.to_owned(),
                        wid.to_owned(),
                        false,
                        true,
                    )
                    .await?;
                    pane.dead.store(true, Ordering::Relaxed);
                    if window["window_id"] == view["active_window_id"] {
                        self.read_screen(observer, target, &pane).await?;
                    }
                    panes.insert(block.to_owned(), pane);
                }
            }
        }
        if panes.is_empty() || !self.quiet(generation, current) {
            return Ok(false);
        }
        let mut state = self.state.lock();
        if state.parked.len() < PARKED_SESSIONS && !state.parked.iter().any(|p| p.id == target) {
            state.parked.push(ParkedSession {
                id: target.to_owned(),
                view: view.clone(),
                panes,
            });
            log::debug!("Rex idle session ready {target}");
        }
        Ok(true)
    }

    async fn read_screen(&self, client: &Client, session: &str, pane: &RexPane) -> Result<()> {
        let endpoint = self.config.endpoint.clone();
        let (client, session, block, actor) = (
            client.clone(),
            session.to_owned(),
            pane.block.clone(),
            pane.actor.clone(),
        );
        smol::unblock(move || -> Result<()> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        actor.prime_screen(&endpoint, &client, &session, &block),
                    )
                    .await?
                })
        })
        .await
    }
}

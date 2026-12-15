//! Speculative reads only. Never take ownership, resize a PTY or clean up
//! sessions here. Only the normal attach path can make a preview interactive.
use super::*;
use std::time::{Duration, Instant};

const QUIET: Duration = Duration::from_millis(600);
const REFRESH: Duration = Duration::from_secs(5);
const MAX_PREVIEW_PANES: usize = 16;

/// A clock or an occasional progress line should not starve hidden tabs.
/// Track only the last three updates, even when output is continuous.
pub(super) struct Activity {
    paused_at: Instant,
    recent: std::collections::VecDeque<(Instant, usize)>,
}

impl Activity {
    pub(super) fn new() -> Self {
        Self {
            paused_at: Instant::now(),
            recent: Default::default(),
        }
    }

    pub(super) fn pause(&mut self, now: Instant) {
        self.paused_at = now;
    }

    pub(super) fn output(&mut self, now: Instant, bytes: usize) {
        while self
            .recent
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= QUIET)
        {
            self.recent.pop_front();
        }
        if self.recent.len() == 3 {
            self.recent.pop_front();
        }
        self.recent.push_back((now, bytes));
        if self.recent.len() == 3 || self.recent.iter().map(|(_, n)| n).sum::<usize>() > 1024 {
            self.pause(now);
        }
    }

    fn quiet(&self, now: Instant) -> bool {
        now.duration_since(self.paused_at) >= QUIET
    }
}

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
                !visible || pane.input.lock().activity.lock().quiet(Instant::now())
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

    async fn read_screen(&self, client: &Client, session: &str, pane: &Arc<RexPane>) -> Result<()> {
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
        .await?;
        // Never keep a discarded preview alive for the sake of rendering.
        let window = {
            let mut state = self.state.lock();
            if state.render_queue.len() >= MAX_PREVIEW_PANES {
                state.render_queue.pop_front();
            }
            state.render_queue.push_back((Arc::downgrade(pane), 0));
            state.window
        };
        if let Some(window) = window {
            Mux::get().notify(MuxNotification::WindowInvalidated(window));
        }
        Ok(())
    }

    /// Take one small slice of a hidden viewport during an idle GUI frame.
    pub fn idle_render_rows(&self, window: WindowId) -> Option<(Arc<RexPane>, Range<usize>)> {
        let (generation, session) = {
            let state = self.state.lock();
            if state.window != Some(window) || state.render_queue.is_empty() {
                return None;
            }
            (state.generation, state.session.clone())
        };
        if !self.quiet(generation, &session) {
            return None;
        }
        let mut state = self.state.lock();
        while let Some((weak, start)) = state.render_queue.pop_front() {
            let Some(pane) = weak.upgrade() else { continue };
            if Some(pane.id) == state.focused_pane ||
                (state.panes.contains_key(&pane.block) &&
                 state.active_tab_window.as_ref() == Some(&*pane.window.lock())) {
                continue;
            }
            let height = pane.get_dimensions().viewport_rows;
            if start >= height { continue; }
            let end = (start + 8).min(height);
            if end < height {
                state.render_queue.push_front((weak, end));
            }
            return Some((pane, start..end));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_periodic_updates_do_not_starve_previews() {
        let mut activity = Activity::new();
        let start = activity.paused_at;
        for i in 1..=12 {
            let at = start + Duration::from_millis(i * 400);
            activity.output(at, 64);
            assert_eq!(activity.quiet(at), i >= 2);
        }
    }

    #[test]
    fn input_large_or_frequent_updates_pause_previews() {
        let mut activity = Activity::new();
        let mut now = activity.paused_at + QUIET;
        activity.pause(now);
        assert!(!activity.quiet(now));
        now += QUIET;
        assert!(activity.quiet(now));
        activity.output(now, 1025);
        assert!(!activity.quiet(now));
        now += QUIET;
        activity.output(now, 600);
        activity.output(now, 600);
        assert!(!activity.quiet(now));
        now += QUIET;
        for _ in 0..10 {
            activity.output(now, 1);
            now += Duration::from_millis(100);
        }
        assert!(!activity.quiet(now));
        assert!(activity.quiet(now + QUIET));
    }
}

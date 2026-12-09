//! The GUI's own SSH forward to a Rex server on another machine.
//!
//! When tm runs after `ssh HOST` in a local pane, the GUI reaches that host's
//! Rex server the way `rex -S ssh://HOST` does: an `ssh -N -L LOCAL:REMOTE`
//! forward of the server's Unix socket, and plain Rex connections to LOCAL.
//! The forward uses the options of the pane's own ssh command, so the same
//! config, keys and ControlMaster apply: with a running master, it joins the
//! pane's SSH connection and needs no new login, and the master holds the
//! forward. Nothing goes through the terminal.
use anyhow::{Context, Result, bail};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// ssh options that take a value (ssh(1)).
const WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";
/// The options of the pane's command that the forward keeps: the ones that
/// say how to reach and log in to the host. Forwards, the remote command,
/// terminal and background options stay out, and so does -C: the Rex server
/// compresses its messages itself (permessage-deflate, about five times
/// better than SSH compression on terminal output), and SSH compression of
/// that data only costs time.
const KEPT_WITH_VALUE: &str = "BbcFIiJlmoPpS";
const KEPT_FLAGS: &str = "46gKkq";

/// The options and the destination of an ssh command line, or None when it
/// is not one (no destination).
pub fn ssh_command(argv: &[String]) -> Option<(Vec<String>, String)> {
    let mut options = Vec::new();
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args.next().map(|d| (options, d.clone()));
        }
        let Some(flags) = arg.strip_prefix('-').filter(|f| !f.is_empty()) else {
            return Some((options, arg.clone()));
        };
        for (i, flag) in flags.char_indices() {
            if WITH_VALUE.contains(flag) {
                let rest = &flags[i + flag.len_utf8()..];
                let value = if rest.is_empty() { args.next()?.clone() } else { rest.to_owned() };
                if KEPT_WITH_VALUE.contains(flag) {
                    options.push(format!("-{flag}"));
                    options.push(value);
                }
                break;
            }
            if KEPT_FLAGS.contains(flag) {
                options.push(format!("-{flag}"));
            }
        }
    }
    None
}

pub struct Tunnel {
    program: String,
    options: Vec<String>,
    destination: String,
    remote: String,
    pub local: PathBuf,
    child: Mutex<Option<Child>>,
    /// The forward lives in a ControlMaster (the ssh command ended at once).
    shared: AtomicBool,
    closed: AtomicBool,
}

impl Tunnel {
    /// Opens the forward of `remote` (a socket path on the host) with the
    /// pane's ssh command line, and waits until it works.
    pub fn open(argv: &[String], remote: &str, name: &str) -> Result<Arc<Self>> {
        let (options, destination) = ssh_command(argv).context("not an ssh command")?;
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir());
        let dir = runtime.join("wezterm-rex/tunnels");
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let local = dir.join(format!("{}-{name}.sock", std::process::id()));
        let tunnel = Arc::new(Self {
            program: argv[0].clone(),
            options,
            destination,
            remote: remote.to_owned(),
            local,
            child: Mutex::new(None),
            shared: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });
        tunnel.start()?;
        let watched = Arc::downgrade(&tunnel);
        std::thread::Builder::new().name("rex-tunnel".into()).spawn(move || {
            // Opens the forward again when it ends (the network dropped, the
            // master closed): Rex reconnects to the same socket path.
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let Some(tunnel) = watched.upgrade() else { return };
                if tunnel.closed.load(Ordering::Acquire) {
                    return;
                }
                if tunnel.alive() {
                    continue;
                }
                if let Err(e) = tunnel.start() {
                    log::warn!("Rex SSH forward to {}: {e:#}", tunnel.destination);
                    drop(tunnel);
                    std::thread::sleep(Duration::from_secs(8));
                }
            }
        })?;
        Ok(tunnel)
    }

    pub fn endpoint(&self) -> String {
        format!("unix://{}", self.local.display())
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.options).stdin(Stdio::null()).stdout(Stdio::null());
        command
    }

    /// Whether a ControlMaster runs for the host: the forward then joins it
    /// (ssh hands the forward to the master and ends at once).
    fn master(&self) -> bool {
        self.command()
            .args(["-o", "BatchMode=yes", "-O", "check", "--", &self.destination])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn start(&self) -> Result<()> {
        if let Some(mut old) = self.child.lock().unwrap().take() {
            old.kill().ok();
            old.wait().ok();
        }
        let forward = format!("{}:{}", self.local.display(), self.remote);
        let shared = self.master();
        if shared && self.shared.load(Ordering::Acquire) {
            // A restart: the forward of the same path may be left in the master.
            self.command()
                .args(["-O", "cancel", "-L", &forward, "--", &self.destination])
                .stderr(Stdio::null())
                .status()
                .ok();
        }
        std::fs::remove_file(&self.local).ok();
        let mut child = Command::new(&self.program);
        // ssh uses the first value of an option: these come before the
        // pane's own options. ControlMaster=no: join a running master, but
        // never become one (closing the forward must not end other sessions).
        child
            .args(["-o", "Compression=no", "-o", "ControlMaster=no"])
            .args(&self.options)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let mut child = child
            .args(["-N", "-T", "-o", "ExitOnForwardFailure=yes", "-o", "StreamLocalBindUnlink=yes",
                "-o", "StreamLocalBindMask=0177", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=15",
                "-o", "ServerAliveCountMax=3", "-L", &forward, "--", &self.destination])
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.program))?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if let Some(status) = child.try_wait()? {
                if shared && status.success() && self.local.exists() {
                    self.shared.store(true, Ordering::Release);
                    return Ok(());
                }
                let mut error = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    use std::io::Read;
                    stderr.read_to_string(&mut error).ok();
                }
                bail!("ssh -L ended ({status}): {}", error.trim());
            }
            // With a master, the socket is the master's (ssh ends a moment
            // later, and alive() asks the master).
            if self.local.exists() {
                self.shared.store(shared, Ordering::Release);
                *self.child.lock().unwrap() = Some(child);
                return Ok(());
            }
            if Instant::now() > deadline {
                child.kill().ok();
                child.wait().ok();
                bail!("ssh -L to {} timed out", self.destination);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn alive(&self) -> bool {
        if self.shared.load(Ordering::Acquire) {
            // The master holds the forward: ask it whether it still runs.
            // The ssh that handed it over ends by itself: reap it.
            let mut child = self.child.lock().unwrap();
            if child.as_mut().is_some_and(|c| c.try_wait().is_ok_and(|s| s.is_some())) {
                *child = None;
            }
            drop(child);
            return self.local.exists() && self.master();
        }
        self.child
            .lock()
            .unwrap()
            .as_mut()
            .is_some_and(|c| c.try_wait().is_ok_and(|s| s.is_none()))
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(mut child) = self.child.lock().unwrap().take() {
            child.kill().ok();
            child.wait().ok();
        }
        if self.shared.load(Ordering::Acquire) {
            let forward = format!("{}:{}", self.local.display(), self.remote);
            self.command()
                .args(["-O", "cancel", "-L", &forward, "--", &self.destination])
                .stderr(Stdio::null())
                .status()
                .ok();
        }
        std::fs::remove_file(&self.local).ok();
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.close();
    }
}

/// Whether `path` is a socket path that a remote helper may ask for: an
/// absolute path, no odd characters (it goes into an ssh -L argument).
pub fn valid_remote_socket(path: &str) -> bool {
    Path::new(path).is_absolute()
        && path.len() < 108
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+@".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Option<(Vec<String>, String)> {
        let argv: Vec<String> = line.split(' ').map(str::to_owned).collect();
        ssh_command(&argv)
    }

    #[test]
    fn keeps_how_to_reach_the_host() {
        assert_eq!(
            parse("ssh -F /etc/cfg -o ProxyCommand=x -tt -p2222 -A -L 1:a:2 lab@box uptime -x"),
            Some((vec!["-F".into(), "/etc/cfg".into(), "-o".into(), "ProxyCommand=x".into(), "-p".into(), "2222".into()],
                "lab@box".into()))
        );
        assert_eq!(parse("ssh -Ci key -- host"), Some((vec!["-i".into(), "key".into()], "host".into())));
        assert_eq!(parse("ssh -J jump -l me host"), Some((vec!["-J".into(), "jump".into(), "-l".into(), "me".into()], "host".into())));
        assert_eq!(parse("ssh -V"), None);
        assert_eq!(parse("ssh -o"), None);
    }

    #[test]
    fn remote_socket_paths() {
        assert!(valid_remote_socket("/run/user/1000/wezterm-rex/tm/server.sock"));
        assert!(!valid_remote_socket("relative.sock"));
        assert!(!valid_remote_socket("/tmp/a b.sock"));
        assert!(!valid_remote_socket("/tmp/x:y"));
    }
}

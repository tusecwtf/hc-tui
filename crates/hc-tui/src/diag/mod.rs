//! Opt-in diagnostics snapshot. With `HC_TUI_DIAG=<path>` set, SIGUSR1
//! writes one JSON snapshot of the loop, the panes and the connections to
//! `<path>`, and a clean exit writes a final one. A snapshot holds counters
//! and protocol ids only: no terminal text, titles, paths, host names or
//! targets. Unset, nothing here runs and no file is touched.

mod snapshot;
#[cfg(test)]
mod tests;

pub use snapshot::Sources;

use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
#[cfg(any(not(unix), test))]
use std::sync::{Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use hc_proto::endpoint::Env;
use serde_json::Value;
#[cfg(unix)]
use signal_hook::consts::SIGUSR1;
#[cfg(unix)]
use signal_hook::iterator::{Handle, Signals};

/// The variable that turns diagnostics on; its value is the snapshot path.
pub const ENV: &str = "HC_TUI_DIAG";

/// The snapshot format version, bumped when a key changes meaning.
pub const SCHEMA: u64 = 1;

fn path_from(env: &Env) -> Option<PathBuf> {
    path_from_for(env, cfg!(windows))
}

fn path_from_for(env: &Env, case_insensitive: bool) -> Option<PathBuf> {
    let value = env
        .get(OsStr::new(ENV))
        .map(OsString::as_os_str)
        .or_else(|| {
            if !case_insensitive {
                return None;
            }
            env.iter().find_map(|(k, v)| {
                k.to_str()
                    .is_some_and(|key| key.eq_ignore_ascii_case(ENV))
                    .then_some(v.as_os_str())
            })
        });
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// Whether `env` asks for diagnostics.
pub fn requested(env: &Env) -> bool {
    path_from(env).is_some()
}

struct Shared {
    path: PathBuf,
    sources: Sources,
    started: Instant,
    seq: AtomicU64,
}

impl Shared {
    fn snapshot(&self) -> Value {
        let uptime = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.sources.snapshot(uptime)
    }

    /// Writes a fresh snapshot to a private temporary file beside the path,
    /// then renames it over the path so a reader never sees a partial file.
    fn write(&self) -> io::Result<()> {
        let seq = self.seq.fetch_add(1, Relaxed);
        let dir = match self.path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let name = self.path.file_name().unwrap_or(OsStr::new("snapshot"));
        let mut temp_name = OsString::from(".");
        temp_name.push(name);
        temp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
        let temp = dir.join(temp_name);
        let result = (|| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(&temp)?;
            serde_json::to_writer(&mut file, &self.snapshot())?;
            file.write_all(b"\n")?;
            drop(file);
            std::fs::rename(&temp, &self.path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

#[cfg(any(not(unix), test))]
struct TriggerStop {
    stopped: Mutex<bool>,
    cvar: Condvar,
}

#[cfg(any(not(unix), test))]
impl TriggerStop {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stopped: Mutex::new(false),
            cvar: Condvar::new(),
        })
    }

    fn stop(&self) {
        let mut stopped = self.stopped.lock().unwrap_or_else(|p| p.into_inner());
        *stopped = true;
        self.cvar.notify_all();
    }
}

#[cfg(any(not(unix), test))]
fn spawn_trigger_watcher(shared: Arc<Shared>) -> io::Result<(Arc<TriggerStop>, JoinHandle<()>)> {
    let stop = TriggerStop::new();
    let stop_signal = Arc::clone(&stop);
    let mut trigger_name = shared.path.as_os_str().to_os_string();
    trigger_name.push(".trigger");
    let trigger_path = PathBuf::from(trigger_name);
    let thread = std::thread::Builder::new()
        .name("hc-diag-trigger".into())
        .spawn(move || {
            let mut stopped = stop_signal
                .stopped
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            while !*stopped {
                drop(stopped);
                if trigger_path.exists() {
                    let _ = shared.write();
                    let _ = std::fs::remove_file(&trigger_path);
                }
                stopped = stop_signal
                    .stopped
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if *stopped {
                    break;
                }
                let (guard, _) = stop_signal
                    .cvar
                    .wait_timeout_while(stopped, std::time::Duration::from_secs(1), |s| !*s)
                    .unwrap_or_else(|p| p.into_inner());
                stopped = guard;
            }
        })?;
    Ok((stop, thread))
}

/// One diagnostics session: the snapshot path, what it reads and, when
/// started from the environment, the SIGUSR1 writer (or `.trigger` file
/// watcher on non-Unix) that serves it.
pub struct Diag {
    shared: Arc<Shared>,
    #[cfg(unix)]
    signals: Option<(Handle, JoinHandle<()>)>,
    #[cfg(not(unix))]
    trigger: Option<(Arc<TriggerStop>, JoinHandle<()>)>,
}

impl Diag {
    /// A session that writes to `path` on request, installing nothing.
    pub fn new(path: PathBuf, sources: Sources) -> Diag {
        Diag {
            shared: Arc::new(Shared {
                path,
                sources,
                started: Instant::now(),
                seq: AtomicU64::new(0),
            }),
            #[cfg(unix)]
            signals: None,
            #[cfg(not(unix))]
            trigger: None,
        }
    }

    /// The session `env` asks for, with SIGUSR1 (Unix) or `<path>.trigger`
    /// polling (Windows) writing snapshots. `None` when unset, so nothing is
    /// installed. A failed install also leaves diagnostics off rather than
    /// failing the client.
    pub fn start(env: &Env, sources: Sources) -> Option<Diag> {
        #[cfg(unix)]
        {
            let mut diag = Diag::new(path_from(env)?, sources);
            let mut signals = Signals::new([SIGUSR1]).ok()?;
            let handle = signals.handle();
            let shared = Arc::clone(&diag.shared);
            let thread = std::thread::Builder::new()
                .name("hc-diag-signal".into())
                .spawn(move || {
                    for _ in signals.forever() {
                        let _ = shared.write();
                    }
                })
                .ok()?;
            diag.signals = Some((handle, thread));
            Some(diag)
        }
        #[cfg(not(unix))]
        {
            let mut diag = Diag::new(path_from(env)?, sources);
            let (stop, thread) = spawn_trigger_watcher(Arc::clone(&diag.shared)).ok()?;
            diag.trigger = Some((stop, thread));
            Some(diag)
        }
    }

    /// The snapshot as JSON now.
    pub fn snapshot(&self) -> Value {
        self.shared.snapshot()
    }

    /// Writes a snapshot now.
    pub fn write(&self) -> io::Result<()> {
        self.shared.write()
    }

    /// A clean exit: writes the final snapshot and stops the SIGUSR1 writer.
    pub fn finish(self) {
        let _ = self.write();
    }
}

impl Drop for Diag {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some((handle, thread)) = self.signals.take() {
            handle.close();
            let _ = thread.join();
        }
        #[cfg(not(unix))]
        if let Some((stop, thread)) = self.trigger.take() {
            stop.stop();
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod win_tests {
    use super::*;
    use crate::app::Probe;
    use crate::test_support::TestDir;
    use hc_proto::client::AttachConn;
    use hc_proto::endpoint::{Endpoint, Local};

    #[test]
    fn path_from_supports_case_insensitive_lookup_on_windows() {
        let mut env = Env::new();
        env.insert(
            OsString::from("hc_tui_diag"),
            OsString::from("/scratch/snap.json"),
        );
        assert_eq!(
            path_from_for(&env, true),
            Some(PathBuf::from("/scratch/snap.json"))
        );
        assert_eq!(path_from_for(&env, false), None);
    }

    #[test]
    fn trigger_watcher_stops_promptly_via_condvar() {
        let dir = TestDir::new("hc-tui-diag-trigger");
        let path = dir.join("snap.json");
        let endpoint = Endpoint::Local(Local {
            session: "scratch".into(),
            socket: dir.join("core.sock"),
            holder_socket: dir.join("core.holder.sock"),
            state: dir.to_path_buf(),
            config: dir.join("config.toml"),
        });
        let sources = Sources::new(
            Arc::new(Probe::default()),
            &endpoint,
            Arc::default(),
            Arc::default(),
            AttachConn::new(endpoint.clone(), None),
        );
        let diag = Diag::new(path, sources);
        let (stop, thread) = spawn_trigger_watcher(Arc::clone(&diag.shared)).unwrap();
        let started = Instant::now();
        stop.stop();
        thread.join().unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "trigger watcher took {:?}",
            started.elapsed()
        );
    }
}

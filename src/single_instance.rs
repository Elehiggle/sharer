//! One desktop instance per profile, and what a second start asks of it.
//!
//! The way to the running instance leads through the profile, which only its owner can open.
//! No other user of this computer can ask for anything, or keep others from asking.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use self::unix as platform;
#[cfg(windows)]
use self::windows as platform;

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use async_channel::Receiver;
use sharer::storage::create_profile_directory;

use self::platform::Listener;
use crate::{cli::Task, ui::words::TRAY};

const LOCK_FILE: &str = "instance.lock";
/// Older versions listened on the network of the computer, and left this behind.
const OLD_ENDPOINT_FILE: &str = "instance.port";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(25);

pub(crate) enum Acquire {
    Primary {
        guard: InstanceGuard,
        requests: Receiver<Request>,
    },
    AlreadyRunning,
}

/// What a second start asks of the running instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Request {
    /// Bring the window to the front.
    Show,
    /// Do what a shortcut does.
    Start(Task),
}

impl Request {
    /// The place in this list stands for the request on its way.
    const ALL: [Self; 5] = [
        Self::Show,
        Self::Start(Task::Region),
        Self::Start(Task::Screen),
        Self::Start(Task::Recording),
        Self::Start(Task::Clipboard),
    ];

    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code)).copied()
    }

    fn code(self) -> u8 {
        Self::ALL
            .into_iter()
            .zip(0..)
            .find(|(known, _)| *known == self)
            .map_or(u8::MAX, |(_, code)| code)
    }
}

/// What this start wants if the profile is in use already.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RepeatLaunch {
    Ask(Request),
    KeepHidden,
    RequireProxy,
}

pub(crate) fn acquire(config_dir: &Path, repeat: RepeatLaunch) -> Result<Acquire> {
    create_profile_directory(config_dir)
        .with_context(|| format!("failed to create {}", config_dir.display()))?;
    let mut options = OpenOptions::new();

    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        options.mode(0o600);
    }

    // Never unlink this file: all contenders must lock the same filesystem object.
    // The kernel releases the lock after crashes, without a stale-file heuristic.
    let lock = options
        .open(config_dir.join(LOCK_FILE))
        .context("failed to open the single-instance lock")?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;

    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(start_primary(lock, config_dir)),

            Err(TryLockError::Error(error)) => {
                return Err(error).context("failed to lock the desktop profile");
            }

            Err(TryLockError::WouldBlock) => {}
        }

        anyhow::ensure!(
            !is_older_version(config_dir),
            "an older version of ShareR is still running; quit it with its icon in the {TRAY}, \
             then start ShareR again"
        );

        let request = match repeat {
            RepeatLaunch::Ask(request) => request,

            RepeatLaunch::KeepHidden => return Ok(Acquire::AlreadyRunning),

            RepeatLaunch::RequireProxy => anyhow::bail!(
                "ShareR is already running; quit it before launching with --require-proxy \
                 so the proxy requirement applies to the entire desktop session"
            ),
        };

        if platform::ask(config_dir, request).is_ok() {
            return Ok(Acquire::AlreadyRunning);
        }

        anyhow::ensure!(
            Instant::now() < deadline,
            "ShareR is already running, but it does not answer; try again shortly"
        );
        thread::sleep(RETRY_INTERVAL);
    }
}

/// Whether a version runs that listens where this one does not ask.
fn is_older_version(config_dir: &Path) -> bool {
    let endpoint = config_dir.join(OLD_ENDPOINT_FILE);

    // After a crash of the older version, one that is just starting is about to remove it.
    endpoint.exists() && {
        thread::sleep(RETRY_INTERVAL);
        endpoint.exists()
    }
}

fn start_primary(lock: File, config_dir: &Path) -> Acquire {
    // Nobody reads more than a few of them at once, and a key can be held down.
    let (sender, requests) = async_channel::bounded(Request::ALL.len());
    let _ = fs::remove_file(config_dir.join(OLD_ENDPOINT_FILE));

    Acquire::Primary {
        guard: InstanceGuard {
            // Without it a second start says that it gets no answer. This one works as ever.
            _listener: Listener::start(config_dir, sender).ok(),
            _lock: lock,
        },
        requests,
    }
}

/// Keeps the profile. The listener ends first, so that a successor finds nothing of it.
#[derive(Debug)]
pub(crate) struct InstanceGuard {
    _listener: Option<Listener>,
    _lock: File,
}

#[cfg(test)]
mod tests;

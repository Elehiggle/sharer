//! Requests through named events, one for each kind.
//!
//! Only the user who runs `ShareR` may open them, which is what Windows does by default.
//! Their name is not known in advance, so that nobody can take it before.

use std::{
    fs,
    io::Write as _,
    os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
};

use anyhow::{Context as _, Result};
use async_channel::Sender;
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::Threading::{
            CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
            WaitForMultipleObjects,
        },
    },
    core::{HSTRING, PCWSTR},
};

use super::Request;

/// Holds the name of the running instance.
const NAME_FILE: &str = "instance.name";

/// Hears requests until it is dropped.
#[derive(Debug)]
pub(super) struct Listener {
    path: PathBuf,
    stop: OwnedHandle,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Only the owner of the lock may call this.
    pub(super) fn start(profile: &Path, requests: Sender<Request>) -> Result<Self> {
        let name = random_name()?;
        let stop = event(None)?;
        let mut events = Request::ALL
            .into_iter()
            .map(|request| event(Some(&event_name(&name, request))))
            .collect::<Result<Vec<_>>>()?;

        events.push(stop.try_clone()?);

        let thread = thread::Builder::new()
            .name("sharer-instance".to_owned())
            .spawn(move || listen(&events, &requests))
            .context("failed to start the single-instance listener")?;
        let listener = Self {
            path: profile.join(NAME_FILE),
            stop,
            thread: Some(thread),
        };
        // It gets the permissions of the profile. A half-written name is never seen.
        let mut file = tempfile::NamedTempFile::new_in(profile)?;

        file.write_all(name.as_bytes())?;
        file.persist(&listener.path)?;

        Ok(listener)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);

        if let Some(thread) = self.thread.take()
            && signal(&self.stop).is_ok()
        {
            let _ = thread.join();
        }
    }
}

/// Ask the instance that owns the profile. Without an error it will do it.
#[expect(
    unsafe_code,
    reason = "Windows opens named events only through a function of its own"
)]
pub(super) fn ask(profile: &Path, request: Request) -> Result<()> {
    let name = fs::read_to_string(profile.join(NAME_FILE))?;
    let name = event_name(&name, request);
    // SAFETY: The name lives during the call. The handle is new, and nobody else closes it.
    let event = unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, false, &name)?;

        OwnedHandle::from_raw_handle(event.0)
    };

    signal(&event)
}

#[expect(
    unsafe_code,
    reason = "Windows waits for events only through a function of its own"
)]
fn listen(events: &[OwnedHandle], requests: &Sender<Request>) {
    let handles = events.iter().map(borrowed).collect::<Vec<_>>();

    loop {
        // SAFETY: The events stay open for as long as this function runs.
        let signaled = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        let request = signaled
            .0
            .checked_sub(WAIT_OBJECT_0.0)
            .and_then(|index| Request::from_code(u8::try_from(index).ok()?));
        // The last one asks for the end.
        let Some(request) = request else {
            break;
        };

        // With a full queue, the same was asked for often enough.
        let _ = requests.try_send(request);
    }
}

/// A new event that is reset by whoever hears it.
#[expect(
    unsafe_code,
    reason = "Windows creates events only through a function of its own"
)]
fn event(name: Option<&HSTRING>) -> Result<OwnedHandle> {
    let name = name.map_or(PCWSTR::null(), |name| PCWSTR(name.as_ptr()));

    // SAFETY: The name lives during the call. The handle is new, and nobody else closes it.
    unsafe {
        let event = CreateEventW(None, false, false, name)?;

        Ok(OwnedHandle::from_raw_handle(event.0))
    }
}

#[expect(
    unsafe_code,
    reason = "Windows signals events only through a function of its own"
)]
fn signal(event: &OwnedHandle) -> Result<()> {
    // SAFETY: The borrowed event is open during the call.
    unsafe { SetEvent(borrowed(event)) }.map_err(Into::into)
}

fn borrowed(event: &OwnedHandle) -> HANDLE {
    HANDLE(event.as_raw_handle())
}

fn random_name() -> Result<String> {
    let mut bytes = [0_u8; 16];

    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("no random name for the running instance: {error}"))?;

    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

fn event_name(instance: &str, request: Request) -> HSTRING {
    // Every session of a user has events of its own, as it has a desktop of its own.
    format!(r"Local\ShareR-{instance}-{}", request.code()).into()
}

//! Requests through named events, one for each kind.
//!
//! Only the user who runs `ShareR` may open them, which is what Windows does by default.
//! Their name is not known in advance, so that nobody can take it before.

use std::{
    fs,
    io::Write as _,
    os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    path::{Path, PathBuf},
    pin::pin,
    sync::Arc,
    task::{self, Wake, Waker},
    thread::{self, JoinHandle},
};

use anyhow::{Context as _, Result};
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

use super::{Request, Requests};

/// Holds the name of the running instance.
const NAME_FILE: &str = "instance.name";

/// Hears requests until it is dropped, or until nobody reads them any more.
#[derive(Debug)]
pub(super) struct Listener {
    path: PathBuf,
    stop: OwnedHandle,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Only the owner of the lock may call this.
    pub(super) fn start(profile: &Path, mut requests: Requests) -> Result<Self> {
        let name = random_name()?;
        let stop = event(None)?;
        let mut events = Request::ALL
            .into_iter()
            .map(|request| event(Some(&event_name(&name, request))))
            .collect::<Result<Vec<_>>>()?;

        events.push(stop.try_clone()?);

        let when_closed = Waker::from(Arc::new(Stop(stop.try_clone()?)));
        let thread = thread::Builder::new()
            .name("sharer-instance".to_owned())
            .spawn(move || listen(&events, &when_closed, &mut requests))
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

/// Ends the listener as soon as the queue is closed.
///
/// Whoever signals an event gets no answer and takes that for a promise.
/// So the events have to go before a request comes that nobody carries out.
struct Stop(OwnedHandle);

impl Wake for Stop {
    fn wake(self: Arc<Self>) {
        let _ = signal(&self.0);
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
fn listen(events: &[OwnedHandle], when_closed: &Waker, requests: &mut Requests) {
    let handles = events.iter().map(borrowed).collect::<Vec<_>>();
    let queue = requests.queue.clone();
    let mut closed = pin!(queue.closed());

    // One look is enough. From now on, closing the queue signals the last event.
    if closed
        .as_mut()
        .poll(&mut task::Context::from_waker(when_closed))
        .is_ready()
    {
        return;
    }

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

        // Without the events, the next start gets an error instead of a promise.
        if !requests.pass_on(request) {
            break;
        }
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn nothing_is_confirmed_once_the_app_has_stopped_reading() {
        let profile = tempfile::tempdir().unwrap();
        let (queue, requests) = async_channel::unbounded();
        let listener = Listener::start(profile.path(), Requests::new(queue)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);

        ask(profile.path(), Request::Show).unwrap();
        requests.close();

        // It ends on its own. No other request has to find out first.
        while !listener.thread.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < deadline, "the listener still waits");
            thread::sleep(Duration::from_millis(5));
        }

        for request in Request::ALL {
            assert!(ask(profile.path(), request).is_err(), "{request:?}");
        }
    }
}

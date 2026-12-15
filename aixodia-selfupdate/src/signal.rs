//! The SIGUSR1 update signal: a self-pipe, a handler list, and the guard
//! that arms/disarms them. Split out of the release/install code so the
//! signal machinery (the only async-signal-adjacent code in the crate) has
//! one obvious home.

use std::io;
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(unix)]
use crate::halves;
#[cfg(unix)]
use crate::target_path;

#[cfg(unix)]
pub const UPDATE_SIGNAL: i32 = libc::SIGUSR1;

#[cfg(not(unix))]
pub const UPDATE_SIGNAL: i32 = 0;

/// Makes `kill -USR1 <pid>` mean "install the published build and continue as
/// it".
///
/// The install starts when the signal arrives: there is nothing to wait for.
/// A terminal or screen stream is not a reason to hold an update back — the
/// shell holder is its own process and survives the swap — so a request is
/// never remembered for later. The operator sends the signal once.
///
/// The returned guard stops the handler when dropped.
#[cfg(unix)]
pub fn notify_update() -> UpdateSignalGuard {
    let handler = Arc::new(move || {
        tracing::info!("selfupdate: update requested on signal");
        let (need, apply) = halves();
        let release = match block_on(need()) {
            Ok((true, release)) => release,
            Ok((false, _)) => {
                tracing::info!("selfupdate: already the published build");
                return;
            }
            Err(err) => {
                tracing::warn!(%err, "selfupdate:");
                return;
            }
        };
        tracing::info!(published = %release.updated_at, "selfupdate: installing the build");
        // On success this does not return: the new binary takes over with
        // this pid, so the session the caller holds survives.
        let target = target_path();
        if let Err(err) = block_on(apply(release, target)) {
            tracing::warn!(%err, "selfupdate:");
        } else {
            // `apply` only returns when the published bytes already match the
            // running image; a real swap execs and never comes back. Say so,
            // because the launcher reads this line to end `aixodia update`
            // without waiting for its timeout.
            tracing::info!("selfupdate: already the published build");
        }
    });
    UpdateSignalGuard::arm(handler)
}

#[cfg(not(unix))]
pub fn notify_update() -> UpdateSignalGuard {
    UpdateSignalGuard::arm()
}

/// Stops the [`notify_update`] handler when dropped.
pub struct UpdateSignalGuard {
    #[cfg(unix)]
    handler: Arc<dyn Fn() + Send + Sync>,
}

impl UpdateSignalGuard {
    #[cfg(unix)]
    fn arm(handler: Arc<dyn Fn() + Send + Sync>) -> Self {
        SIGNAL_HANDLER.get_or_init(|| Mutex::new(Vec::new()));
        // The pipe is created once, before the signal can arrive, so the
        // handler never allocates. A second arm reuses it.
        if SIGNAL_WRITE_FD.load(std::sync::atomic::Ordering::SeqCst) < 0 {
            let mut fds = [0 as libc::c_int; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0 {
                SIGNAL_WRITE_FD.store(fds[1], std::sync::atomic::Ordering::SeqCst);
                spawn_signal_reader(fds[0]);
            }
        }
        // A launcher can leave the update signal blocked in the mask this
        // process inherited, and a blocked signal is never delivered however
        // well it is caught: `aixodia update` would wait for an install that
        // could not start. Unblocking it here is what makes the command work.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, UPDATE_SIGNAL);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::signal(
                UPDATE_SIGNAL,
                handle_signal as *const () as libc::sighandler_t,
            );
        }
        SIGNAL_HANDLER
            .get()
            .unwrap()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handler.clone());
        Self { handler }
    }

    #[cfg(not(unix))]
    fn arm() -> Self {
        Self {}
    }

    /// Delivers the update signal to this process, the way
    /// `kill -USR1 <pid>` does.
    #[cfg(unix)]
    pub fn raise() -> io::Result<()> {
        let result = unsafe { libc::kill(libc::getpid(), UPDATE_SIGNAL) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(not(unix))]
    pub fn raise() -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no signal on this platform",
        ))
    }
}

/// The handlers armed for `SIGUSR1`. A process may arm more than one in tests,
/// so they are a list rather than a single slot.
#[cfg(unix)]
type SignalHandlers = Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>;

#[cfg(unix)]
static SIGNAL_HANDLER: OnceLock<SignalHandlers> = OnceLock::new();

/// The write end of the self-pipe the signal handler wakes.
///
/// `handle_signal` runs in signal context, where the only safe things are a
/// write to a file descriptor and a return. Reaching for the handler list
/// there — locking a mutex the main thread may already hold, spawning a thread
/// and joining it — could deadlock, and a mutex taken at the wrong moment left
/// `aixodia update` doing nothing at all with no log line to say so. The fd is
/// set up once, before any signal can arrive, and the handler's only job is to
/// push one byte through it.
#[cfg(unix)]
static SIGNAL_WRITE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
impl Drop for UpdateSignalGuard {
    fn drop(&mut self) {
        // Keep the Arc alive across the reset so a signal delivered right at
        // this moment cannot drop the closure mid-call.
        let _ = &self.handler;
        unsafe {
            libc::signal(UPDATE_SIGNAL, libc::SIG_DFL);
        }
        if let Some(list) = SIGNAL_HANDLER.get() {
            list.lock().unwrap_or_else(|e| e.into_inner()).pop();
        }
    }
}

/// Woken by the signal handler. Reads the byte it pushed and runs the handlers
/// on a normal thread, where locking and I/O are allowed.
#[cfg(unix)]
fn spawn_signal_reader(fd: i32) {
    std::thread::spawn(move || loop {
        let mut byte = [0u8; 1];
        let read = unsafe { libc::read(fd, byte.as_mut_ptr() as *mut libc::c_void, 1) };
        if read < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if read == 0 {
            return;
        }
        let Some(list) = SIGNAL_HANDLER.get() else {
            tracing::error!("selfupdate: update signal arrived with no handler armed; lost");
            continue;
        };
        // Recover a poisoned handler list instead of silently eating the byte.
        let list = list.lock().unwrap_or_else(|e| e.into_inner());
        let Some(handler) = list.last().cloned() else {
            tracing::error!("selfupdate: update signal arrived with no handler armed; lost");
            continue;
        };
        drop(list);
        handler();
    });
}

#[cfg(unix)]
extern "C" fn handle_signal(_signal: libc::c_int) {
    let fd = SIGNAL_WRITE_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd < 0 {
        return;
    }
    // One byte, and nothing else: this is the only work a signal handler may do.
    let byte = [1u8; 1];
    unsafe {
        libc::write(fd, byte.as_ptr() as *const libc::c_void, 1);
    }
}

/// Runs a future to completion on a private single-threaded runtime. Used only
/// from the signal handler, which cannot await.
#[cfg(unix)]
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("signal handler runtime")
        .block_on(future)
}

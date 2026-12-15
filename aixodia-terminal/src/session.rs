//! One terminal session: its holder-backed shell, ring and subscribers.

use super::*;

#[derive(Clone)]
pub(crate) enum Frame {
    Binary(Arc<Vec<u8>>),
    Text(String),
    Ping,
}

/// Where a shell lives: always in a holder process, which owns the pty.
/// (The direct-pty variant this replaced was unreachable — every session is
/// started through a holder so it survives an engine restart — and its
/// reader/write machinery is deleted with it. `pty.rs` itself stays: the
/// holder daemon uses it inside its own process.)
pub(crate) struct Shell(pub(crate) Arc<holder::Holder>);

impl Shell {
    pub(crate) fn write(&self, data: &[u8]) -> std::io::Result<()> {
        self.0.write_all(data)
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.0.resize(cols, rows)
    }

    pub(crate) fn kick(&self) -> std::io::Result<()> {
        // The holder owns the pty, so the signal is asked for over the
        // socket: this is the only way a reattaching phone can make a
        // full-screen program paint the screen it left.
        self.0.kick()
    }

    pub(crate) fn dead(&self) -> bool {
        self.0.finished()
    }

    pub(crate) fn exit_code(&self) -> i32 {
        self.0.exit_code()
    }

    pub(crate) fn close(&self) {
        // Closing the connection only detaches; the holder ends when its
        // shell does, which is what makes a restart survivable.
        self.0.close()
    }
}

pub(crate) struct Session {
    pub(crate) id: String,
    pub(crate) pty: Arc<Shell>,
    pub(crate) start: u64,
    pub(crate) shell: String,
    pub(crate) dir: String,
    /// The shell process this session *is*. The holder runs it, so the number a
    /// tab was opened with survives a detach and an engine restart.
    pub(crate) shell_pid: AtomicI32,
    pub(crate) cols: AtomicU16,
    pub(crate) rows: AtomicU16,
    pub(crate) created_at: i64,
    pub(crate) last_act: AtomicI64,
    pub(crate) dead: AtomicBool,
    pub(crate) exit_code: AtomicI32,
    pub(crate) ring: Mutex<Vec<u8>>,
    pub(crate) modes: Mutex<ModeTracker>,
    pub(crate) subs: Mutex<Vec<(u64, broadcast::Sender<Frame>)>>,
    pub(crate) next_sub: AtomicI64,
    pub(crate) cancel: CancellationToken,
}

impl Session {
    pub(crate) fn pid(&self) -> i32 {
        self.shell_pid.load(Ordering::SeqCst)
    }

    pub(crate) fn send(&self, frame: Frame) {
        let subs = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        for (_, tx) in subs.iter() {
            let _ = tx.send(frame.clone());
        }
    }

    pub(crate) fn detach(&self, id: u64) {
        let mut subs = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|(sub, _)| *sub != id);
        self.last_act.store(now_unix(), Ordering::SeqCst);
    }

    pub(crate) fn alive(&self) -> bool {
        !self.dead.load(Ordering::SeqCst) && process_alive(self.pid(), self.start)
    }

    pub(crate) fn mark_dead(&self) -> i32 {
        let already = self.dead.swap(true, Ordering::SeqCst);
        let code = self.pty.exit_code();
        self.exit_code.store(code, Ordering::SeqCst);
        if !already {
            self.cancel.cancel();
        }
        code
    }
}

/// One shell as the engine reports it.
#[derive(Clone)]
pub struct Info {
    pub id: String,
    pub pid: i32,
    pub shell: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub alive: bool,
    pub created_at: i64,
    /// What the program in the shell calls itself (OSC 0/2), when it said so.
    pub title: String,
}

impl Info {
    pub(crate) fn json(&self) -> Value {
        json!({
            "id": self.id,
            "pid": self.pid,
            "shell": self.shell,
            "cwd": self.cwd,
            "cols": self.cols,
            "rows": self.rows,
            "alive": self.alive,
            "created_at": self.created_at,
            "title": self.title,
        })
    }
}

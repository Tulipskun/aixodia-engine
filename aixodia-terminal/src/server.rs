//! The terminal server: session store, tickets, attach/acquire, readers.

use super::http::{close, list, refuse, ticket, websocket};
use super::*;

/// The terminal server: tickets, live sessions and their subscriptions.
pub struct Server {
    pub(crate) token: String,
    pub(crate) sessions: Mutex<HashMap<String, Arc<Session>>>,
    pub(crate) tickets: aixodia_wsock::Tickets,
    pub(crate) limit: usize,
    pub(crate) ping_every: Duration,
    pub(crate) idle_after: Duration,
    pub(crate) shell: String,
    pub(crate) logf: Mutex<Option<Logf>>,
    /// Serializes session creation: two attaches with the same new id
    /// used to both miss the map, both start holders, and leak one reader.
    pub(crate) creating: Mutex<()>,
}

impl Server {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            sessions: Mutex::new(HashMap::new()),
            tickets: aixodia_wsock::Tickets::new(),
            limit: DEFAULT_LIMIT,
            ping_every: DEFAULT_PING_EVERY,
            idle_after: IDLE_REAP_AFTER,
            shell: default_shell(),
            logf: Mutex::new(None),
            creating: Mutex::new(()),
        }
    }

    pub fn set_logf(&self, f: Logf) {
        *self.logf.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// Takes back the shells a previous engine left running.
    ///
    /// A holder owns its pty, so an engine restart does not reach the shell — but
    /// this engine's own map is empty after one, and a shell nobody lists is a
    /// shell the phone cannot reattach to: it prunes the tab, starts a new shell,
    /// and the old one runs on with nobody able to reach it. Adopting the
    /// survivors at startup is what makes a restart invisible to a tab.
    ///
    /// Each is adopted at the default size, because the holder is not asked: the
    /// phone's first attach carries its own grid and a resize makes a full-screen
    /// program repaint by itself, exactly as it does on a cold start.
    pub fn resume(self: &Arc<Self>) {
        let dir = Self::dir();
        let shell = self.shell().to_string();
        for id in holder::survivors() {
            if self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&id)
            {
                continue;
            }
            let held =
                match holder::connect_or_start(&id, &shell, DEFAULT_COLS, DEFAULT_ROWS, Some(&dir))
                {
                    Ok(held) => held,
                    Err(err) => {
                        self.logf(format!("terminal {id}: leftover holder not adopted: {err}"));
                        continue;
                    }
                };
            let p = Arc::new(Shell(Arc::new(held)));
            match self.adopt(
                &id,
                shell.clone(),
                dir.clone(),
                DEFAULT_COLS,
                DEFAULT_ROWS,
                p,
            ) {
                Ok(_) => self.logf(format!("terminal {id}: adopted from a previous engine")),
                Err(err) => self.logf(format!("terminal {id}: adopt failed: {err}")),
            }
        }
    }

    fn logf(&self, message: String) {
        let f = self.logf.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(f) = f {
            f(message);
        } else {
            tracing::info!("{message}");
        }
    }

    fn limit(&self) -> usize {
        self.limit
    }

    pub fn issue_ticket(&self) -> (String, i64) {
        // One ticket store for terminal and screen (aixodia-wsock), instead
        // of a second implementation with its own TTL and decoder.
        self.tickets.issue()
    }

    pub(crate) fn ticket_ok(&self, request: &Request) -> bool {
        if aixodia_wsock::bearer_ok(request.headers(), &self.token) {
            return true;
        }
        self.tickets.consume(&aixodia_wsock::ticket_of(request))
    }

    /// Every live session, oldest first.
    pub fn list(&self) -> Vec<Info> {
        self.reap(false);
        let sessions: Vec<Arc<Session>> = {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };
        let mut out: Vec<Info> = sessions
            .iter()
            .map(|session| Info {
                id: session.id.clone(),
                pid: session.pid(),
                shell: session.shell.clone(),
                cwd: session.dir.clone(),
                cols: session.cols.load(Ordering::SeqCst),
                rows: session.rows.load(Ordering::SeqCst),
                alive: session.alive(),
                created_at: session.created_at,
                title: String::new(),
            })
            .collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        out
    }

    /// Drops finished shells, and — when making room — shells no client has
    /// touched for the idle window.
    pub(crate) fn reap(&self, make_room: bool) {
        let now = now_unix();
        let mut drop = Vec::new();
        {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            for (id, session) in map.iter() {
                let idle = make_room
                    && session
                        .subs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_empty()
                    && now - session.last_act.load(Ordering::SeqCst)
                        > self.idle_after.as_secs() as i64;
                if !session.alive() || idle {
                    drop.push((id.clone(), session.clone()));
                }
            }
        }
        for (id, session) in drop {
            self.drop_session(&id, &session);
        }
    }

    pub(crate) fn drop_session(&self, id: &str, session: &Arc<Session>) {
        {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(current) = map.get(id) {
                if Arc::ptr_eq(current, session) {
                    map.remove(id);
                }
            }
        }
        session.mark_dead();
        // Ending a tab has to reach the shell, not only this map. A holder
        // outlives the engine on purpose, so shutting the socket down is a
        // detach: the shell would keep running with no engine listing it, which
        // is how closed tabs left their shells behind for good.
        holder::close(id);
    }

    fn shell(&self) -> &str {
        &self.shell
    }

    fn dir() -> String {
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return home.to_string_lossy().into_owned();
            }
        }
        std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Reuses a live session or starts one.
    pub(crate) fn acquire(
        self: &Arc<Self>,
        id: &str,
        cols: u16,
        rows: u16,
    ) -> std::io::Result<(Arc<Session>, bool)> {
        {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(session) = map.get(id) {
                if session.alive() {
                    session.last_act.store(now_unix(), Ordering::SeqCst);
                    let old_cols = session.cols.load(Ordering::SeqCst);
                    let old_rows = session.rows.load(Ordering::SeqCst);
                    let resized = cols > 0 && rows > 0 && (cols != old_cols || rows != old_rows);
                    if resized {
                        session.cols.store(cols, Ordering::SeqCst);
                        session.rows.store(rows, Ordering::SeqCst);
                        let _ = session.pty.resize(cols, rows);
                    }
                    let kick = reattach_kick(
                        session
                            .modes
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .alt_screen(),
                    );
                    return Ok((session.clone(), kick));
                }
            }
        }
        let _creating = self.creating.lock().unwrap_or_else(|e| e.into_inner());
        // Re-check under the creation lock: a concurrent attach for this id
        // may have adopted it while we waited.
        {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(session) = map.get(id) {
                if session.alive() {
                    return Ok((session.clone(), false));
                }
            }
        }
        self.reap(false);
        if self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
            >= self.limit()
        {
            self.reap(true);
        }
        {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if map.len() >= self.limit() {
                return Err(std::io::Error::other("too many terminals"));
            }
        }

        let cols = if cols == 0 { DEFAULT_COLS } else { cols };
        let rows = if rows == 0 { DEFAULT_ROWS } else { rows };
        let dir = Self::dir();
        let shell = self.shell().to_string();
        // A shell is started in a holder, which keeps it across an engine
        // restart: the pty belongs to that process, not to this one, so the
        // phone's tab still has something to reattach to when a new engine
        // comes up.
        let held = holder::connect_or_start(id, &shell, cols, rows, Some(&dir))
            .map_err(|err| std::io::Error::new(err.kind(), format!("holder: {err}")))?;
        let p = Arc::new(Shell(Arc::new(held)));
        self.adopt(id, shell, dir, cols, rows, p)
            .map(|s| (s, false))
    }

    /// Registers a started shell as a session and starts its readers.
    pub(crate) fn adopt(
        self: &Arc<Self>,
        id: &str,
        shell: String,
        dir: String,
        cols: u16,
        rows: u16,
        p: Arc<Shell>,
    ) -> std::io::Result<Arc<Session>> {
        // The pid the app is told about is the shell the holder runs, which is
        // the same number before and after an engine restart.
        let pid = holder::shell_pid(id).unwrap_or_default();
        let start = process_start(pid).unwrap_or(0);
        let session = Arc::new(Session {
            id: id.to_string(),
            pty: p,
            start,
            shell,
            dir,
            shell_pid: AtomicI32::new(pid),
            cols: AtomicU16::new(cols),
            rows: AtomicU16::new(rows),
            created_at: now_unix(),
            last_act: AtomicI64::new(now_unix()),
            dead: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            ring: Mutex::new(Vec::new()),
            modes: Mutex::new(ModeTracker::new()),
            subs: Mutex::new(Vec::new()),
            next_sub: AtomicI64::new(1),
            cancel: CancellationToken::new(),
        });
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), session.clone());
        self.spawn_reader(session.clone());
        self.spawn_pings(session.clone());
        Ok(session)
    }

    pub(crate) fn spawn_reader(self: &Arc<Self>, session: Arc<Session>) {
        self.spawn_holder_reader(session.clone(), session.pty.0.clone());
    }

    /// Reads the frames a holder sends: the shell's output, the modes its
    /// programs left on, and its exit.
    ///
    /// A holder replays what its ring kept before it serves the first frame, so
    /// the output produced while no engine was connected arrives here as if it
    /// had just been written. The modes frame follows it, and covers what the
    /// ring no longer holds.
    pub(crate) fn spawn_holder_reader(
        self: &Arc<Self>,
        session: Arc<Session>,
        held: Arc<holder::Holder>,
    ) {
        std::thread::spawn(move || {
            loop {
                if session.cancel.is_cancelled() {
                    break;
                }
                // Sleep on the socket rather than on the clock: a keystroke's
                // echo must not wait for the next poll tick.
                match held.wait_readable(250).and_then(|_| held.read_frame()) {
                    Ok(Some((holder::KIND_OUTPUT, chunk))) => {
                        if !chunk.is_empty() {
                            let mut ring = session.ring.lock().unwrap_or_else(|e| e.into_inner());
                            let mut tracker =
                                session.modes.lock().unwrap_or_else(|e| e.into_inner());
                            tracker.scan(&chunk);
                            ring.extend_from_slice(&chunk);
                            trim_ring(&mut ring, RING_CAP);
                            drop(ring);
                            drop(tracker);
                            session.last_act.store(now_unix(), Ordering::SeqCst);
                            session.send(Frame::Binary(Arc::new(chunk)));
                        }
                    }
                    Ok(Some((holder::KIND_EXIT, payload))) => {
                        let code = payload
                            .get(..4)
                            .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                            .unwrap_or(-1);
                        held.set_exit_code(code);
                        break;
                    }
                    Ok(Some((holder::KIND_MODES, payload))) => {
                        // The holder's own tracker, which has seen the shell
                        // since its first byte, handing over the modes a
                        // program left on. Scanning the announcement into the
                        // session's tracker arms every future attach replay
                        // with them.
                        if !payload.is_empty() {
                            session
                                .modes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .scan(&payload);
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
            let code = session.mark_dead();
            session.send(Frame::Text(
                json!({"type": "exit", "code": code}).to_string(),
            ));
        });
    }

    pub(crate) fn spawn_pings(self: &Arc<Self>, session: Arc<Session>) {
        let every = self.ping_every;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = session.cancel.cancelled() => return,
                    _ = ticker.tick() => session.send(Frame::Ping),
                }
            }
        });
    }

    /// Serves one already-upgraded connection as session `id`, creating the
    /// shell when the id is new.
    pub async fn attach<S>(
        self: &Arc<Self>,
        stream: S,
        id: String,
        cols: i64,
        rows: i64,
    ) -> Result<(), aixodia_wsock::Error>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        self.attach_inner(stream, id, cols, rows, true).await
    }

    async fn attach_inner<S>(
        self: &Arc<Self>,
        stream: S,
        id: String,
        cols: i64,
        rows: i64,
        require_mask: bool,
    ) -> Result<(), aixodia_wsock::Error>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (id, c, r) = wire_size(id, cols, rows);
        let (session, kick) = match self.acquire(&id, c, r) {
            Ok(pair) => pair,
            Err(err) => return refuse(stream, err).await,
        };
        let eff_cols = session.cols.load(Ordering::SeqCst);
        let eff_rows = session.rows.load(Ordering::SeqCst);
        self.logf(format!("terminal {id}: attach {eff_cols}x{eff_rows}"));

        let (rx, sub_id, replay) = subscribe(&session, eff_rows);
        let mut conn = aixodia_wsock::ServerConn::new(stream);
        conn.set_require_mask(require_mask);
        let (mut reader, writer) = conn.split();
        if !greet(&writer, &session, &id, eff_cols, eff_rows, &replay).await {
            session.detach(sub_id);
            return Ok(());
        }
        // After the reset is on the wire, so the repaint it triggers lands on a
        // screen that has already been cleared, and after the subscriber is
        // registered, so the bytes are not broadcast into nothing.
        if kick {
            let _ = session.pty.kick();
        }

        let writer_task = tokio::spawn(pump_writer(session.clone(), writer.clone(), rx, eff_rows));
        let close_after = self.pump_input(&session, &id, &mut reader, &writer).await;
        session.detach(sub_id);
        writer_task.abort();
        if close_after {
            self.drop_session(&id, &session);
        }
        Ok(())
    }

    /// The reader half: keystrokes, resizes and close, in to the shell.
    ///
    /// Returns whether the client asked for the session to end, which is the
    /// only case where it is dropped rather than left for a reattach.
    async fn pump_input<S>(
        self: &Arc<Self>,
        session: &Arc<Session>,
        id: &str,
        reader: &mut MessageReader<ReadHalf<S>, WriteHalf<S>>,
        writer: &MessageWriter<WriteHalf<S>>,
    ) -> bool
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let mut close_after = false;
        loop {
            match reader.read_message().await {
                Ok((OP_BINARY, payload)) => {
                    if !session.dead.load(Ordering::SeqCst) {
                        // Off the executor: a holder/direct write can block
                        // (a shell that stops draining parks this worker).
                        let shell = session.pty.clone();
                        let data = payload.clone();
                        match tokio::task::spawn_blocking(move || shell.write(&data)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                self.logf(format!("terminal {id}: {err} bytes dropped"))
                            }
                            Err(err) => {
                                self.logf(format!("terminal {id}: input writer failed: {err}"))
                            }
                        }
                    }
                }
                Ok((OP_TEXT, payload)) => {
                    let Ok(input) = serde_json::from_slice::<Value>(&payload) else {
                        continue;
                    };
                    match input.get("type").and_then(Value::as_str).unwrap_or("") {
                        "resize" => {
                            let cols = input.get("cols").and_then(Value::as_i64);
                            let rows = input.get("rows").and_then(Value::as_i64);
                            let (Some(cols), Some(rows)) = (cols, rows) else {
                                continue;
                            };
                            if cols < MIN_WIRE_COLS || rows < MIN_WIRE_ROWS {
                                self.logf(format!("terminal {id}: resize {cols}x{rows} ignored"));
                                continue;
                            }
                            let c = clamp(cols);
                            let r = clamp(rows);
                            session.cols.store(c, Ordering::SeqCst);
                            session.rows.store(r, Ordering::SeqCst);
                            if !session.dead.load(Ordering::SeqCst) {
                                let _ = session.pty.resize(c, r);
                            }
                        }
                        "close" => {
                            close_after = true;
                            break;
                        }
                        _ => {}
                    }
                }
                Ok((OP_PING, payload)) => {
                    let _ = writer.write_message(OP_PONG, &payload).await;
                }
                Ok((OP_CLOSE, _)) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        close_after
    }

    /// The HTTP surface: `/terminal` plus the ticket, list and close calls.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/terminal", get(websocket))
            .route("/api/terminals/ticket", post(ticket))
            .route("/api/terminals", get(list))
            .route("/api/terminals/:id", delete(close))
            .with_state(self.clone())
    }

    /// Serves an already-upgraded connection from the relay's transport.
    ///
    /// The relay peer is the room adapter's own server-style writer, which
    /// correctly writes frames unmasked — masking is a rule for a network
    /// client facing a server, not for a frame fabricated inside this
    /// process. Requiring it here rejected every relayed keystroke and left
    /// the terminal stuck on "Connecting…".
    pub async fn attach_stream<S>(
        self: &Arc<Self>,
        stream: S,
        id: String,
        cols: i64,
        rows: i64,
    ) -> Result<(), aixodia_wsock::Error>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        self.attach_inner(stream, id, cols, rows, false).await
    }
}

mod arbitration;
mod decode;
mod x11;

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::time::{sleep_until, Instant};

use super::super::DesktopOptions;
use super::{bounded_write, write_bytes, Size, WRITE_LIMIT};
use arbitration::Turn;
use decode::{Decoder, Event, Mouse};
use x11::{InputConnection, KeyResult};

const ENABLE: &[u8] = b"\x1b[?1003h\x1b[?1006h\x1b[?2004h";
const DISABLE: &[u8] = b"\x1b\\\x1b[?1003l\x1b[?1006l\x1b[?2004l";
const WAIT: Duration = Duration::from_secs(3);
const HELD: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(10);
const MOTION: Duration = Duration::from_nanos(33_333_334);
const BUSY: &str = "[agent busy: input dropped]";
const TERMINAL_ERROR: &str = "desktop_view_input_terminal_error";

struct TerminalMode {
    fd: RawFd,
    saved: libc::termios,
}

impl TerminalMode {
    fn activate(fd: RawFd) -> Result<Self, &'static str> {
        let mut saved = std::mem::MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(fd, saved.as_mut_ptr()) } != 0 {
            return Err(TERMINAL_ERROR);
        }
        let saved = unsafe { saved.assume_init() };
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(TERMINAL_ERROR);
        }
        Ok(Self { fd, saved })
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.saved) };
    }
}

// Sixel begins at row 1, column 1 in the desktop viewer. Both coordinates
// supplied by SGR mouse reports are one-based cell indices.
#[derive(Clone, Copy)]
pub(super) struct Picture {
    pub(super) cells: Size,
    pub(super) viewport: Size,
    pub(super) drawn: (u32, u32),
    pub(super) desktop: (u32, u32),
}

impl Picture {
    fn locate(self, x: u16, y: u16) -> Option<(i16, i16)> {
        if x > self.cells.0 || y > self.cells.1 {
            return None;
        }
        let center = |index: u16, pixels: u16, cells: u16| {
            ((2 * u64::from(index) - 1) * u64::from(pixels) / (2 * u64::from(cells))) as u32
        };
        let (x, y) = (
            center(x, self.viewport.0, self.cells.0),
            center(y, self.viewport.1, self.cells.1),
        );
        (x < self.drawn.0 && y < self.drawn.1).then(|| {
            (
                (x * self.desktop.0 / self.drawn.0) as i16,
                (y * self.desktop.1 / self.drawn.1) as i16,
            )
        })
    }
}

pub(super) struct Input {
    terminal_mode: Option<TerminalMode>,
    x: InputConnection,
    turn: Option<Turn>,
    decoder: Decoder,
    fragment_fresh: bool,
    picture: Option<Picture>,
    queue: VecDeque<Event>,
    initialized: bool,
    lock_started: Option<Instant>,
    lock_wait: Duration,
    heartbeat: Instant,
    button_since: Option<Instant>,
    last_pointer: Option<(i16, i16)>,
    key_wait: Option<Instant>,
    next_motion: Instant,
    notice: Option<&'static str>,
    show_notice: bool,
}

impl Input {
    pub(super) async fn start(
        options: DesktopOptions,
        terminal: &AsyncFd<File>,
    ) -> Result<Self, &'static str> {
        let (x, turn) = tokio::time::timeout(
            super::CONNECTION_LIMIT,
            tokio::task::spawn_blocking(move || {
                let turn = Turn::open(options.display).ok();
                InputConnection::connect(options).map(|x| (x, turn))
            }),
        )
        .await
        .map_err(|_| "desktop_view_input_unavailable")?
        .map_err(|_| "desktop_view_input_unavailable")??;
        Self::activate(terminal, x, turn).await
    }

    async fn activate(
        terminal: &AsyncFd<File>,
        x: InputConnection,
        turn: Option<Turn>,
    ) -> Result<Self, &'static str> {
        let mut input = Self {
            terminal_mode: None,
            x,
            decoder: Decoder::default(),
            fragment_fresh: true,
            picture: None,
            queue: VecDeque::new(),
            initialized: false,
            lock_started: None,
            lock_wait: WAIT,
            heartbeat: Instant::now(),
            button_since: None,
            last_pointer: None,
            key_wait: None,
            next_motion: Instant::now(),
            notice: turn.is_none().then_some(arbitration::UNSAFE),
            show_notice: turn.is_none(),
            turn,
        };
        input.terminal_mode = Some(TerminalMode::activate(terminal.get_ref().as_raw_fd())?);
        if let Err(error) = bounded_write(WRITE_LIMIT, write_bytes(terminal, ENABLE)).await {
            let _ = input.close(terminal).await;
            return Err(error);
        }
        Ok(input)
    }

    fn drain_stale(&mut self, terminal: &AsyncFd<File>) -> Result<bool, &'static str> {
        if self.picture.is_some() {
            return Ok(false);
        }
        let mut bytes = [0; 4096];
        for _ in 0..16 {
            match terminal.get_ref().read(&mut bytes) {
                Ok(0) => return Err(TERMINAL_ERROR),
                Ok(count) => {
                    if self.receive(&bytes[..count])? {
                        return Ok(true);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(TERMINAL_ERROR),
            }
        }
        if unsafe { libc::tcflush(terminal.get_ref().as_raw_fd(), libc::TCIFLUSH) } != 0 {
            return Err(TERMINAL_ERROR);
        }
        self.decoder = Decoder::default();
        Ok(false)
    }

    // The terminal can act as soon as it receives the DCS terminator.
    // Discard pending stale input immediately before committing that byte
    // sequence, then return without yielding so the drawn geometry is current.
    pub(super) async fn write_picture(
        &mut self,
        terminal: &AsyncFd<File>,
        image: &[u8],
    ) -> io::Result<bool> {
        let body = image
            .strip_suffix(super::END)
            .expect("Sixel frame must end in ST");
        write_bytes(terminal, body).await?;
        let mut end = super::END;
        while !end.is_empty() {
            let mut ready = terminal.writable().await?;
            if self.drain_stale(terminal).map_err(io::Error::other)? {
                return Ok(true);
            }
            match ready.try_io(|fd| fd.get_ref().write(end)) {
                Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Ok(count)) => end = &end[count..],
                Ok(Err(error)) if error.kind() != io::ErrorKind::Interrupted => return Err(error),
                _ => {}
            }
        }
        Ok(false)
    }

    pub(super) fn drawn(&mut self, picture: Picture) {
        self.picture = Some(picture);
        self.notice = self.turn.is_none().then_some(arbitration::UNSAFE);
        self.show_notice = self.notice.is_some();
    }

    pub(super) fn redraw_for_notice(&self) -> bool {
        self.notice.is_some() && self.turn.is_some()
    }

    pub(super) async fn show_notice(
        &mut self,
        terminal: &AsyncFd<File>,
    ) -> Result<(), &'static str> {
        if self.show_notice && self.picture.is_some() {
            self.show_notice = false;
            let text = format!("\x1b[H{}", self.notice.unwrap_or_default());
            bounded_write(WRITE_LIMIT, write_bytes(terminal, text.as_bytes())).await?;
        }
        Ok(())
    }

    fn notice(&mut self, text: &'static str) {
        self.notice = Some(text);
        self.show_notice = true;
    }

    pub(super) fn invalidate(&mut self) -> Result<(), &'static str> {
        self.picture = None;
        self.fragment_fresh = false;
        self.discard()
    }

    fn discard(&mut self) -> Result<(), &'static str> {
        self.queue.clear();
        self.key_wait = None;
        self.lock_started = None;
        self.button_since = None;
        let result = self.x.release();
        if let Some(turn) = &mut self.turn {
            turn.unlock();
        }
        result
    }

    fn unavailable(&mut self) -> Result<(), &'static str> {
        self.discard()?;
        self.turn = None;
        self.notice(arbitration::UNSAFE);
        Ok(())
    }

    fn activity(&mut self, now: Instant) -> Result<(), &'static str> {
        if let Some(turn) = &mut self.turn {
            if turn.touch().is_err() {
                return self.unavailable();
            }
            self.heartbeat = now + Duration::from_secs(1);
        }
        Ok(())
    }

    fn accept(&mut self, event: Event, fresh: bool, now: Instant) -> Result<bool, &'static str> {
        if matches!(event, Event::Quit) {
            return Ok(true);
        }
        if !fresh || self.turn.is_none() {
            return Ok(false);
        }
        match event {
            Event::LongPaste => self.notice("[paste too long]"),
            Event::Mouse { x, y, kind } => {
                let picture = self.picture.unwrap();
                if picture.locate(x, y).is_none()
                    && !matches!(kind, Mouse::Up(code) if self.x.button_down(code) ||
                        self.queue.iter().any(|event| matches!(event, Event::Mouse { kind: Mouse::Down(button), .. } if *button == code)))
                {
                    return Ok(false);
                }
                if matches!(kind, Mouse::Move) {
                    if !self.x.dragging()
                        && !self.queue.iter().any(|event| {
                            matches!(
                                event,
                                Event::Mouse {
                                    kind: Mouse::Down(_),
                                    ..
                                }
                            )
                        })
                        && matches!(
                            self.queue.back(),
                            Some(Event::Mouse {
                                kind: Mouse::Move,
                                ..
                            })
                        )
                    {
                        self.queue.pop_back();
                    }
                } else {
                    self.activity(now)?;
                }
                self.queue.push_back(event);
            }
            _ => {
                self.activity(now)?;
                self.queue.push_back(event);
            }
        }
        Ok(false)
    }

    pub(super) fn receive(&mut self, bytes: &[u8]) -> Result<bool, &'static str> {
        let now = Instant::now();
        self.escape(now)?;
        for byte in bytes {
            if self.decoder.at_boundary() {
                self.fragment_fresh = self.picture.is_some();
            }
            if let Some(event) = self.decoder.feed(*byte, now) {
                if self.accept(event, self.fragment_fresh, now)? {
                    return Ok(true);
                }
            }
            // Keep terminal input bounded when the desktop is busy.
            if self.queue.len() >= 65_536 {
                self.discard()?;
                self.notice(BUSY);
            }
        }
        self.step(now)?;
        Ok(false)
    }

    fn escape(&mut self, now: Instant) -> Result<(), &'static str> {
        if let Some(event) = self.decoder.expire(now) {
            self.accept(event, self.fragment_fresh, now)?;
        }
        Ok(())
    }

    pub(super) fn step(&mut self, now: Instant) -> Result<(), &'static str> {
        self.escape(now)?;
        if self.turn.is_none() {
            return Ok(());
        }
        if self.button_since.is_some_and(|start| now >= start + HELD) {
            self.discard()?;
        }
        let waiting_activity = self.queue.iter().any(|event| {
            !matches!(
                event,
                Event::Mouse {
                    kind: Mouse::Move,
                    ..
                }
            )
        });
        if now >= self.heartbeat && (waiting_activity || self.x.dragging()) {
            self.activity(now)?;
        }
        if self.turn.is_none()
            || self.key_wait.is_some_and(|at| now < at)
            || (self.initialized && self.queue.is_empty())
        {
            return Ok(());
        }
        self.key_wait = None;
        let plain_motion = self.initialized
            && !self.x.dragging()
            && matches!(
                self.queue.front(),
                Some(Event::Mouse {
                    kind: Mouse::Move,
                    ..
                })
            );
        if plain_motion && now < self.next_motion {
            return Ok(());
        }

        let turn = self.turn.as_mut().unwrap();
        match turn.acquire() {
            Ok(true) => self.lock_started = None,
            Ok(false) if plain_motion => {
                self.queue.pop_front();
                return Ok(());
            }
            Ok(false) => {
                let start = *self.lock_started.get_or_insert(now);
                if now >= start + self.lock_wait {
                    self.discard()?;
                    self.notice(BUSY);
                }
                return Ok(());
            }
            Err(_) => {
                self.unavailable()?;
                return Ok(());
            }
        }
        if !self.initialized {
            self.x.clear_stuck()?;
            self.initialized = true;
        }
        // Limit work per wake so signals, input and picture expiry stay live.
        for _ in 0..16 {
            let Some(event) = self.queue.pop_front() else {
                break;
            };
            match event {
                Event::Key(symbol, modifiers) => {
                    if let KeyResult::Wait(at) = self.send_key(symbol, modifiers)? {
                        self.key_wait = Some(at);
                        self.queue.push_front(Event::Key(symbol, modifiers));
                        break;
                    }
                }
                Event::Paste(mut chars) => {
                    if let Some(ch) = chars.pop_front() {
                        if !ch.is_control() || matches!(ch, '\r' | '\n' | '\t') {
                            if let KeyResult::Wait(at) = self.send_key(decode::keysym(ch), 0)? {
                                self.key_wait = Some(at);
                                chars.push_front(ch);
                            }
                        }
                    }
                    if !chars.is_empty() {
                        self.queue.push_front(Event::Paste(chars));
                    }
                    if self.key_wait.is_some() {
                        break;
                    }
                }
                Event::Mouse { x, y, kind } => {
                    if matches!(kind, Mouse::Move)
                        && !self.x.dragging()
                        && Instant::now() < self.next_motion
                    {
                        self.queue.push_front(Event::Mouse { x, y, kind });
                        break;
                    }
                    self.mouse(x, y, kind, now)?;
                }
                _ => unreachable!(),
            }
            if self.turn.is_none() {
                return Ok(());
            }
        }
        let pasting = matches!(self.queue.front(), Some(Event::Paste(_)));
        if !self.x.dragging() && !pasting && self.key_wait.is_none() {
            self.turn.as_mut().unwrap().unlock();
        }
        Ok(())
    }

    fn send_key(&mut self, symbol: u32, modifiers: u8) -> Result<KeyResult, &'static str> {
        let result = self.x.key(symbol, modifiers)?;
        match result {
            KeyResult::Sent => self.activity(Instant::now())?,
            KeyResult::NoSpare => self.notice("[character not sent]"),
            KeyResult::Wait(_) => {}
        }
        Ok(result)
    }

    fn mouse(&mut self, x: u16, y: u16, kind: Mouse, now: Instant) -> Result<(), &'static str> {
        let point = self.picture.and_then(|picture| picture.locate(x, y));
        if let Mouse::Up(code) = kind {
            if !self.x.button_down(code) {
                return Ok(());
            }
            if let Some(point) = point.or(self.last_pointer) {
                self.x.motion(point)?;
                self.last_pointer = Some(point);
            }
            self.x.button(code, false)?;
            if !self.x.dragging() {
                self.button_since = None;
            }
            return self.activity(Instant::now());
        }
        let Some(point) = point else { return Ok(()) };
        self.x.motion(point)?;
        self.last_pointer = Some(point);
        match kind {
            Mouse::Down(code) => {
                self.x.button(code, true)?;
                self.button_since.get_or_insert(now);
            }
            Mouse::Wheel(code) => {
                self.x.button(code, true)?;
                self.x.button(code, false)?;
            }
            Mouse::Move => {
                self.next_motion = Instant::now() + MOTION;
                if self.x.dragging() {
                    self.activity(Instant::now())?;
                }
                return Ok(());
            }
            Mouse::Up(_) => unreachable!(),
        }
        self.activity(Instant::now())
    }

    pub(super) async fn close(&mut self, terminal: &AsyncFd<File>) -> Result<(), &'static str> {
        let modes = bounded_write(WRITE_LIMIT, write_bytes(terminal, DISABLE)).await;
        self.terminal_mode.take();
        let release = self.discard();
        if let (Some(at), Some(turn)) = (self.x.restore_at(), &mut self.turn) {
            sleep_until(at).await;
            let limit = Instant::now() + self.lock_wait;
            loop {
                if turn.acquire().unwrap_or(false) {
                    let result = self.x.restore();
                    turn.unlock();
                    result?;
                    break;
                }
                if Instant::now() >= limit {
                    return Err("desktop_view_input_keymap_restore_busy");
                }
                tokio::time::sleep(POLL).await;
            }
        }
        release.and(modes)
    }
}

pub(super) async fn read(
    terminal: &AsyncFd<File>,
    bytes: &mut [u8],
) -> Result<usize, &'static str> {
    loop {
        let mut ready = terminal.readable().await.map_err(|_| TERMINAL_ERROR)?;
        if let Ok(result) = ready.try_io(|fd| fd.get_ref().read(bytes)) {
            return match result {
                Ok(n) if n > 0 => Ok(n),
                _ => Err(TERMINAL_ERROR),
            };
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::stream_view::view_x11::Desktop;
    use crate::stream_view::Options;
    use std::os::fd::FromRawFd;
    use tokio::signal::unix::{signal, SignalKind};
    use tokio::sync::watch;
    use x11rb::protocol::xproto::ConnectionExt;
    use x11rb::protocol::Event as XEvent;

    fn pty() -> (AsyncFd<File>, AsyncFd<File>) {
        let (mut master, mut slave) = (-1, -1);
        let size = libc::winsize {
            ws_row: 6,
            ws_col: 16,
            ws_xpixel: 160,
            ws_ypixel: 120,
        };
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &size,
                )
            },
            0,
            "{}",
            io::Error::last_os_error()
        );
        let open = |fd| {
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
                0
            );
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
            AsyncFd::new(unsafe { File::from_raw_fd(fd) }).unwrap()
        };
        (open(master), open(slave))
    }

    async fn until(terminal: &AsyncFd<File>, marker: &[u8]) {
        let mut output = Vec::new();
        loop {
            let mut bytes = [0; 4096];
            let count = read(terminal, &mut bytes).await.unwrap();
            output.extend_from_slice(&bytes[..count]);
            if output.windows(marker.len()).any(|window| window == marker) {
                return;
            }
        }
    }

    fn writer(desktop: &Desktop) -> (Turn, InputConnection, u16) {
        let number = desktop.display[1..].parse().unwrap();
        let turn = Turn::open_under(&desktop.root.0, number).unwrap();
        let x = InputConnection::connect(DesktopOptions {
            display: number,
            authority: desktop.authority.clone(),
            input: true,
        })
        .unwrap();
        (turn, x, number)
    }

    #[tokio::test]
    async fn stream_view_desktop_input_drops_stale_input_and_releases_on_pause() {
        use super::super::{display, Frame, FramePixels, END, PAUSED};
        use std::sync::Arc;

        // This fixture invokes the renderer in-process. A subprocess with a
        // clean environment keeps tmux pixel measurements out of its PTY.
        if std::env::var_os("TMUX").is_some() || std::env::var_os("TMUX_PANE").is_some() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "stream_view::unix::input::tests::stream_view_desktop_input_drops_stale_input_and_releases_on_pause"])
                .env_remove("TMUX").env_remove("TMUX_PANE").output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        let Some(desktop) = Desktop::start() else {
            return;
        };
        let (master, terminal) = pty();
        let (turn, connection, _) = writer(&desktop);
        let mut input = Input::activate(&terminal, connection, Some(turn))
            .await
            .unwrap();
        let (tx, frames) = watch::channel(None);
        let fixture = async {
            let paint = || {
                tx.send_replace(Some(Arc::new(Frame {
                    received: Instant::now(),
                    pixels: FramePixels::Rgb(image::RgbImage::new(160, 120)),
                })));
            };
            master.get_ref().write_all(b"b").unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            desktop.assert_no_keys();
            paint();
            until(&master, END).await;
            master.get_ref().write_all(b"\x1b[<0;3;2M").unwrap();
            desktop
                .collect(1, |event| {
                    matches!(event, XEvent::ButtonPress(_)).then_some(())
                })
                .await;
            until(&master, PAUSED).await;
            desktop
                .collect(1, |event| {
                    matches!(event, XEvent::ButtonRelease(_)).then_some(())
                })
                .await;
            master.get_ref().write_all(b"c").unwrap();
            paint();
            until(&master, END).await;
            desktop.assert_no_keys();
            master.get_ref().write_all(b"d").unwrap();
            let key = desktop
                .collect(1, |event| match event {
                    XEvent::KeyPress(event) => Some(event.detail),
                    _ => None,
                })
                .await;
            assert_eq!(desktop.symbol(key[0], 0), u32::from(b'd'));
            master.get_ref().write_all(b"\x1d").unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(
                display(
                    &terminal,
                    signal(SignalKind::window_change()).unwrap(),
                    frames,
                    Options {
                        fps: 15,
                        stale: Duration::from_millis(400),
                        cell: (10, 20)
                    },
                    false,
                    Some(&mut input)
                ),
                fixture,
            );
            result.unwrap();
        })
        .await
        .expect("pause fixture must finish");
        input.close(&terminal).await.unwrap();
    }

    #[tokio::test]
    async fn stream_view_desktop_input_releases_after_its_x_connection_drops() {
        let Some(desktop) = Desktop::start() else {
            return;
        };
        let (_master, terminal) = pty();
        let (turn, connection, _) = writer(&desktop);
        let mut input = Input::activate(&terminal, connection, Some(turn))
            .await
            .unwrap();
        input.drawn(Picture {
            cells: (16, 6),
            viewport: (160, 120),
            drawn: (160, 120),
            desktop: (160, 120),
        });
        input.receive(b"\x1b[<0;3;2M").unwrap();
        desktop
            .collect(1, |event| {
                matches!(event, XEvent::ButtonPress(_)).then_some(())
            })
            .await;
        input.x.test_disconnect();
        input.invalidate().unwrap();
        desktop
            .collect(1, |event| {
                matches!(event, XEvent::ButtonRelease(_)).then_some(())
            })
            .await;
        input.close(&terminal).await.unwrap();
    }

    #[tokio::test]
    async fn stream_view_desktop_input_reuses_one_spare_after_paste_client_reads_it() {
        let Some(desktop) = Desktop::start() else {
            return;
        };
        let (_master, terminal) = pty();
        let (turn, mut connection, number) = writer(&desktop);
        let reuse = Duration::from_millis(5200);
        connection.test_one_spare(reuse);
        let mut input = Input::activate(&terminal, connection, Some(turn))
            .await
            .unwrap();
        input.drawn(Picture {
            cells: (16, 6),
            viewport: (160, 120),
            drawn: (160, 120),
            desktop: (160, 120),
        });
        let started = Instant::now();
        input.receive("\x1b[200~🟣🔷\x1b[201~".as_bytes()).unwrap();
        let driver = async {
            while !input.queue.is_empty() {
                sleep_until(Instant::now() + POLL).await;
                input.step(Instant::now()).unwrap();
            }
        };
        let client = async {
            let mut mappings = 0;
            let records = desktop
                .collect(2, |event| match event {
                    XEvent::MappingNotify(_) => {
                        mappings += 1;
                        desktop
                            .conn
                            .get_keyboard_mapping(8, 1)
                            .unwrap()
                            .reply()
                            .unwrap();
                        None
                    }
                    XEvent::KeyPress(event) => {
                        let before = Instant::now();
                        let symbol = desktop.symbol(event.detail, 0);
                        assert!(before.elapsed() < reuse);
                        Some((event.detail, symbol, before))
                    }
                    _ => None,
                })
                .await;
            assert!(mappings >= 2);
            records
        };
        let heartbeat = async {
            sleep_until(started + Duration::from_secs(5)).await;
            let base = desktop.root.0.join("agent-browser-desktop-input");
            let human = base.join(format!("display-{number}.human"));
            let lock = File::options()
                .read(true)
                .write(true)
                .open(base.join(format!("display-{number}.lock")))
                .unwrap();
            assert!(
                std::fs::metadata(human)
                    .unwrap()
                    .modified()
                    .unwrap()
                    .elapsed()
                    .unwrap()
                    < Duration::from_secs(2)
            );
            assert_ne!(
                unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
        };
        let (_, records, ()) = tokio::join!(driver, client, heartbeat);
        assert_eq!(records[0].0, records[1].0);
        assert_eq!([records[0].1, records[1].1], [0x0101_f7e3, 0x0101_f537]);
        assert!(records[1].2.duration_since(started) >= reuse);
        input.close(&terminal).await.unwrap();
        let restored = desktop
            .conn
            .get_keyboard_mapping(records[0].0, 1)
            .unwrap()
            .reply()
            .unwrap();
        assert!(restored.keysyms.iter().all(|symbol| *symbol == 0));
    }
}

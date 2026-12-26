use std::cell::Cell;
use std::io::{self, IoSlice};
use std::os::fd::AsRawFd;
use std::time::Duration;
use tokio::time::Instant;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt as _, Window, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;
use x11rb::wrapper::ConnectionExt as _;

use super::super::desktop;
use super::DesktopOptions;

const UNAVAILABLE: &str = "desktop_view_input_unavailable";
pub(super) const DISCONNECTED: &str = "desktop_view_input_disconnected";
const REUSE: Duration = Duration::from_secs(1);

// The X connection is local, but the server can stop replying. Bound each
// transaction so a stalled server cannot strand the terminal in raw mode.
const X_TRANSACTION: Duration = Duration::from_millis(250);

struct BoundedStream {
    socket: DefaultStream,
    deadline: Cell<Instant>,
}

impl BoundedStream {
    fn new(socket: DefaultStream) -> Self {
        Self {
            socket,
            deadline: Cell::new(Instant::now() + X_TRANSACTION),
        }
    }

    fn begin(&self) {
        self.deadline.set(Instant::now() + X_TRANSACTION);
    }
}

impl Stream for BoundedStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let mut descriptor = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events: if mode.readable() { libc::POLLIN } else { 0 }
                | if mode.writable() { libc::POLLOUT } else { 0 },
            revents: 0,
        };
        loop {
            let remaining = self
                .deadline
                .get()
                .saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match unsafe { libc::poll(&mut descriptor, 1, remaining.as_millis().max(1) as i32) } {
                0 => return Err(io::ErrorKind::TimedOut.into()),
                count if count > 0 => return Ok(()),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }

    fn read(&self, bytes: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.socket.read(bytes, fds)
    }

    fn write(&self, bytes: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.socket.write(bytes, fds)
    }

    fn write_vectored(
        &self,
        bytes: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.socket.write_vectored(bytes, fds)
    }
}

pub(super) enum KeyResult {
    Sent,
    Wait(Instant),
    NoSpare,
}

struct Spare {
    code: u8,
    symbol: Option<u32>,
    ready: Instant,
}

pub(super) struct InputConnection {
    options: DesktopOptions,
    connection: RustConnection<BoundedStream>,
    root: Window,
    minimum: u8,
    mappings: Vec<Vec<u32>>,
    modifiers: Vec<u8>,
    pressed: Vec<(u8, bool)>,
    spares: Vec<Spare>,
    reuse_delay: Duration,
}

impl InputConnection {
    pub(super) fn connect(options: DesktopOptions) -> Result<Self, &'static str> {
        let (connection, root) = Self::open(&options)?;
        connection.stream().begin();
        let minimum = connection.setup().min_keycode;
        let maximum = connection.setup().max_keycode;
        let mapping = connection
            .get_keyboard_mapping(minimum, maximum - minimum + 1)
            .map_err(|_| DISCONNECTED)?
            .reply()
            .map_err(|_| DISCONNECTED)?;
        let width = usize::from(mapping.keysyms_per_keycode);
        if width == 0 {
            return Err(UNAVAILABLE);
        }
        let mappings: Vec<_> = mapping
            .keysyms
            .chunks_exact(width)
            .map(<[u32]>::to_vec)
            .collect();
        let modifiers = connection
            .get_modifier_mapping()
            .map_err(|_| DISCONNECTED)?
            .reply()
            .map_err(|_| DISCONNECTED)?
            .keycodes;
        let spares = mappings
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let code = minimum + index as u8;
                (row.iter().all(|symbol| *symbol == 0) && !modifiers.contains(&code)).then_some(
                    Spare {
                        code,
                        symbol: None,
                        ready: Instant::now(),
                    },
                )
            })
            .collect();
        Ok(Self {
            options,
            connection,
            root,
            minimum,
            mappings,
            modifiers,
            pressed: Vec::new(),
            spares,
            reuse_delay: REUSE,
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_one_spare(&mut self, delay: Duration) {
        self.spares.truncate(1);
        assert_eq!(self.spares.len(), 1, "fixture needs a spare keycode");
        self.reuse_delay = delay;
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_disconnect(&self) {
        assert_eq!(
            unsafe { libc::shutdown(self.connection.stream().socket.as_raw_fd(), libc::SHUT_RDWR) },
            0,
        );
    }

    fn open(
        options: &DesktopOptions,
    ) -> Result<(RustConnection<BoundedStream>, Window), &'static str> {
        let connection = desktop::connect(options, BoundedStream::new)?;
        connection.stream().begin();
        connection
            .xtest_get_version(2, 2)
            .map_err(|_| UNAVAILABLE)?
            .reply()
            .map_err(|_| UNAVAILABLE)?;
        let root = connection.setup().roots[0].root;
        Ok((connection, root))
    }

    pub(super) fn clear_stuck(&mut self) -> Result<(), &'static str> {
        self.connection.stream().begin();
        for button in 1..=3 {
            self.edge(button, true, false)?;
        }
        for key in self.modifiers.clone().into_iter().filter(|key| *key != 0) {
            self.edge(key, false, false)?;
        }
        Ok(())
    }

    pub(super) fn motion(&self, (x, y): (i16, i16)) -> Result<(), &'static str> {
        self.connection.stream().begin();
        self.connection
            .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, self.root, x, y, 0)
            .map_err(|_| DISCONNECTED)?
            .check()
            .map_err(|_| DISCONNECTED)
    }

    pub(super) fn button(&mut self, code: u8, down: bool) -> Result<(), &'static str> {
        self.connection.stream().begin();
        self.edge(code, true, down)
    }

    pub(super) fn button_down(&self, code: u8) -> bool {
        self.pressed.contains(&(code, true))
    }

    pub(super) fn dragging(&self) -> bool {
        self.pressed.iter().any(|(_, button)| *button)
    }

    pub(super) fn key(&mut self, symbol: u32, modifiers: u8) -> Result<KeyResult, &'static str> {
        self.connection.stream().begin();
        self.refresh_keymap()?;
        let (code, level) = if let Some(existing) = self.lookup(symbol) {
            existing
        } else if let Some(spare) = self
            .spares
            .iter()
            .find(|spare| spare.symbol == Some(symbol))
        {
            (spare.code, 0)
        } else {
            let Some(spare) = self.spares.iter().min_by_key(|spare| spare.ready) else {
                return Ok(KeyResult::NoSpare);
            };
            if spare.ready > Instant::now() {
                return Ok(KeyResult::Wait(spare.ready));
            }
            let code = spare.code;
            self.spares
                .iter_mut()
                .find(|spare| spare.code == code)
                .unwrap()
                .symbol = Some(symbol);
            self.map(code, symbol)?;
            (code, 0)
        };

        let mut keys = Vec::with_capacity(4);
        for (active, left, right) in [
            (modifiers & 4 != 0, 0xffe3, 0xffe4),
            (modifiers & 2 != 0, 0xffe9, 0xffea),
            (modifiers & 1 != 0 || level & 1 != 0, 0xffe1, 0xffe2),
            (level & 2 != 0, 0xfe03, 0xff7e),
        ] {
            if active {
                let modifier = [left, right]
                    .into_iter()
                    .filter_map(|symbol| self.lookup(symbol))
                    .find(|(code, _)| self.modifiers.contains(code))
                    .map(|(code, _)| code)
                    .ok_or(UNAVAILABLE)?;
                keys.push(modifier);
            }
        }
        for key in &keys {
            self.edge(*key, false, true)?;
        }
        let press = self.edge(code, false, true);
        let release = press.and_then(|_| self.edge(code, false, false));
        if let Some(spare) = self.spares.iter_mut().find(|spare| spare.code == code) {
            spare.ready = Instant::now() + self.reuse_delay;
        }
        release?;
        while let Some(key) = keys.pop() {
            self.edge(key, false, false)?;
        }
        Ok(KeyResult::Sent)
    }

    fn refresh_keymap(&mut self) -> Result<(), &'static str> {
        let mut changed = false;
        while let Some(event) = self.connection.poll_for_event().map_err(|_| DISCONNECTED)? {
            changed |= matches!(event, Event::MappingNotify(_));
        }
        if !changed {
            return Ok(());
        }
        let count = self.connection.setup().max_keycode - self.minimum + 1;
        let mapping = self
            .connection
            .get_keyboard_mapping(self.minimum, count)
            .map_err(|_| DISCONNECTED)?
            .reply()
            .map_err(|_| DISCONNECTED)?;
        let width = usize::from(mapping.keysyms_per_keycode);
        if width == 0 || usize::from(count) * width != mapping.keysyms.len() {
            return Err(UNAVAILABLE);
        }
        self.mappings = mapping
            .keysyms
            .chunks_exact(width)
            .map(<[u32]>::to_vec)
            .collect();
        self.modifiers = self
            .connection
            .get_modifier_mapping()
            .map_err(|_| DISCONNECTED)?
            .reply()
            .map_err(|_| DISCONNECTED)?
            .keycodes;
        // An intervening client or layout change can claim a spare. Use its
        // current mapping and leave the new owner's mapping intact on exit.
        self.spares.retain_mut(|spare| {
            let row = &self.mappings[usize::from(spare.code - self.minimum)];
            if self.modifiers.contains(&spare.code) {
                false
            } else if row.iter().all(|symbol| *symbol == 0) {
                spare.symbol = None;
                true
            } else {
                spare.symbol.is_some_and(|symbol| {
                    row[0] == symbol && row.iter().all(|other| *other == 0 || *other == symbol)
                })
            }
        });
        Ok(())
    }

    fn lookup(&self, symbol: u32) -> Option<(u8, usize)> {
        self.mappings.iter().enumerate().find_map(|(index, row)| {
            row.iter()
                .take(4)
                .position(|value| *value == symbol)
                .map(|level| (self.minimum + index as u8, level))
        })
    }

    fn map(&self, code: u8, symbol: u32) -> Result<(), &'static str> {
        let width = self.mappings[0].len() as u8;
        let mut symbols = vec![0; usize::from(width)];
        symbols[0] = symbol;
        self.connection
            .change_keyboard_mapping(1, code, width, &symbols)
            .map_err(|_| DISCONNECTED)?
            .check()
            .map_err(|_| DISCONNECTED)?;
        self.connection.sync().map_err(|_| DISCONNECTED)
    }

    fn edge(&mut self, code: u8, button: bool, down: bool) -> Result<(), &'static str> {
        let kind = match (button, down) {
            (false, true) => KEY_PRESS_EVENT,
            (false, false) => KEY_RELEASE_EVENT,
            (true, true) => BUTTON_PRESS_EVENT,
            (true, false) => BUTTON_RELEASE_EVENT,
        };
        // Track before checking the reply. The server may have acted even if
        // the connection dropped before we received its reply.
        if down && !self.pressed.contains(&(code, button)) {
            self.pressed.push((code, button));
        }
        self.connection
            .xtest_fake_input(kind, code, 0, self.root, 0, 0, 0)
            .map_err(|_| DISCONNECTED)?
            .check()
            .map_err(|_| DISCONNECTED)?;
        if !down {
            self.pressed.retain(|item| *item != (code, button));
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), &'static str> {
        self.connection.stream().begin();
        while let Some(&(code, button)) = self.pressed.last() {
            self.edge(code, button, false)?;
        }
        Ok(())
    }

    pub(super) fn release(&mut self) -> Result<(), &'static str> {
        if self.release_all().is_ok() {
            return Ok(());
        }
        let (connection, root) = Self::open(&self.options).map_err(|_| DISCONNECTED)?;
        self.connection = connection;
        self.root = root;
        self.release_all()
    }

    pub(super) fn restore_at(&self) -> Option<Instant> {
        self.spares
            .iter()
            .filter(|spare| spare.symbol.is_some())
            .map(|spare| spare.ready)
            .max()
    }

    pub(super) fn restore(&mut self) -> Result<(), &'static str> {
        self.connection.stream().begin();
        self.refresh_keymap()?;
        for spare in &self.spares {
            if spare.symbol.is_some() {
                self.connection.stream().begin();
                self.map(spare.code, 0)?;
            }
        }
        Ok(())
    }
}

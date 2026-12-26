use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, EventMask, InputFocus, WindowClass};
use x11rb::protocol::Event;

struct DisplayServer(Child);
impl Drop for DisplayServer {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        // Give this private server time to remove its display lock.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct TestDirectory(pub std::path::PathBuf);
impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Desktop {
    pub conn: x11rb::rust_connection::RustConnection,
    pub display: String,
    pub authority: std::path::PathBuf,
    _server: DisplayServer,
    pub root: TestDirectory,
}

impl Desktop {
    pub fn start() -> Option<Self> {
        Self::start_with_extensions(&[])
    }

    pub fn start_with_extensions(extensions: &[&str]) -> Option<Self> {
        let root =
            TestDirectory(std::env::temp_dir().join(format!("ab-x11-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir(&root.0).unwrap();
        let authority = root.0.join("authority");
        let mut auth = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&authority)
            .unwrap();
        let cookie = uuid::Uuid::new_v4();
        let write_record = |auth: &mut File, display: &[u8]| {
            auth.write_all(&u16::MAX.to_be_bytes()).unwrap();
            for field in [&[][..], display, b"MIT-MAGIC-COOKIE-1", cookie.as_bytes()] {
                auth.write_all(&(field.len() as u16).to_be_bytes()).unwrap();
                auth.write_all(field).unwrap();
            }
        };
        let number = (1000 + uuid::Uuid::new_v4().as_u128() % 9000).to_string();
        let display = format!(":{number}");
        write_record(&mut auth, number.as_bytes());
        let child = Command::new("Xvfb")
            .args([
                &display,
                "-displayfd",
                "1",
                "-screen",
                "0",
                "160x120x24",
                "-nolisten",
                "tcp",
                "-nolisten",
                "unix",
                "-listen",
                "local",
                "-auth",
            ])
            .arg(&authority)
            .args(extensions)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut server = match child {
            Ok(child) => DisplayServer(child),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && std::env::var_os("CI").is_none() =>
            {
                eprintln!("skipping desktop input test: Xvfb is absent");
                return None;
            }
            Err(error) => panic!("private Xvfb required: {error}"),
        };
        let stdout = server.0.stdout.take().unwrap();
        let mut ready = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut ready, 1, 5_000) },
            1,
            "private Xvfb startup"
        );
        let mut announced = String::new();
        BufReader::new(stdout).read_line(&mut announced).unwrap();
        assert_eq!(announced.trim(), number);
        use x11rb::reexports::x11rb_protocol::parse_display::ConnectAddress;
        use x11rb::rust_connection::{DefaultStream, RustConnection};
        let address = ConnectAddress::Socket(format!("/tmp/.X11-unix/X{number}"));
        let (socket, _) = DefaultStream::connect(&address).unwrap();
        let conn = RustConnection::connect_to_stream_with_auth_info(
            socket,
            0,
            b"MIT-MAGIC-COOKIE-1".to_vec(),
            cookie.as_bytes().to_vec(),
        )
        .unwrap();
        let window = conn.generate_id().unwrap();
        let screen = &conn.setup().roots[0];
        conn.create_window(
            0,
            window,
            screen.root,
            0,
            0,
            160,
            120,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(
                EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION,
            ),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(window).unwrap().check().unwrap();
        conn.set_input_focus(InputFocus::PARENT, window, 0_u32)
            .unwrap()
            .check()
            .unwrap();

        Some(Self {
            conn,
            display,
            authority,
            _server: server,
            root,
        })
    }

    pub async fn collect<T>(
        &self,
        count: usize,
        mut record: impl FnMut(Event) -> Option<T>,
    ) -> Vec<T> {
        tokio::time::timeout(Duration::from_secs(8), async {
            let mut events = Vec::new();
            while events.len() < count {
                match self.conn.poll_for_event().unwrap() {
                    Some(event) => events.extend(record(event)),
                    None => tokio::time::sleep(Duration::from_millis(2)).await,
                }
            }
            events
        })
        .await
        .expect("expected events from the focused X client")
    }

    pub fn symbol(&self, code: u8, state: u16) -> u32 {
        let mapping = self
            .conn
            .get_keyboard_mapping(code, 1)
            .unwrap()
            .reply()
            .unwrap();
        let shift = usize::from(state & 1 != 0);
        mapping
            .keysyms
            .get(shift)
            .copied()
            .filter(|symbol| *symbol != 0)
            .unwrap_or(mapping.keysyms[0])
    }

    pub fn assert_no_keys(&self) {
        // A round trip makes all earlier events observable before polling.
        self.conn.get_input_focus().unwrap().reply().unwrap();
        while let Some(event) = self.conn.poll_for_event().unwrap() {
            assert!(
                !matches!(event, Event::KeyPress(_)),
                "unexpected key reached the test client"
            );
        }
    }
}

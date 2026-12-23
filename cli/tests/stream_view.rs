#![cfg(unix)]

use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::process::Command;

#[test]
fn stream_view_non_tty_refuses_before_connect() {
    let root = std::env::temp_dir().join(format!("ab-view-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let daemon = UnixListener::bind(root.join("test-s0.sock")).unwrap();
    let stream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    daemon.set_nonblocking(true).unwrap();
    stream.set_nonblocking(true).unwrap();

    let result = cli(&root).arg("view").output().unwrap();
    let daemon_error = daemon.accept().unwrap_err();
    let stream_error = stream.accept().unwrap_err();
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(daemon_error.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(stream_error.kind(), std::io::ErrorKind::WouldBlock);
    assert!(result.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("stream view needs an interactive terminal"),
        "{result:?}"
    );
    assert_eq!(result.status.code(), Some(2));
}

#[path = "../examples/support/stream_fixture.rs"]
mod fixture;

use fixture::{colors, frame, Fixture, SESSION};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

const VIEWER: &str = env!("CARGO_BIN_EXE_agent-browser");
const CLEAR: &[u8] = b"\x1b[2J\x1b[H";
const END: &[u8] = b"\x1b\\";
const START: &[u8] = b"\x1bP";
const CLEANUP: &[u8] = b"\x1b\\\x1b[2J\x1b[H\x1b[?25h";
const PAUSE: &[u8] = b"[paused: no frames]";

fn cli(root: &Path) -> Command {
    let mut command = Command::new(VIEWER);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("HOME", root)
        .env("AGENT_BROWSER_SOCKET_DIR", root)
        .env("AGENT_BROWSER_RUNTIME_HOST", "0")
        .args(["--session", SESSION, "stream"]);
    command
}

struct Pty {
    master: File,
    slave: File,
    child: Child,
    output: Vec<u8>,
}

fn window(width: u16, height: u16) -> libc::winsize {
    libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: width,
        ws_ypixel: height,
    }
}

impl Pty {
    fn spawn(fixture: &Fixture, flags: &[&str]) -> Self {
        Self::spawn_command(cli(&fixture.root).arg("view").args(flags))
    }

    fn spawn_command(command: &mut Command) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let size = window(160, 120);
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        let master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        assert_eq!(
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        let child = command
            .stdin(Stdio::null())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap())
            .spawn()
            .unwrap();
        Self {
            master,
            slave,
            child,
            output: Vec::new(),
        }
    }

    async fn connect(
        &mut self,
        fixture: &Fixture,
    ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        fixture.accept().await.unwrap_or_else(|error| {
            let status = self.child.try_wait();
            self.read();
            let captured = &self.output[self.output.len().saturating_sub(2048)..];
            panic!(
                "{error}; viewer status: {status:?}; PTY output including stderr: {:?}",
                String::from_utf8_lossy(captured)
            );
        })
    }

    fn read(&mut self) {
        let mut bytes = [0; 8192];
        loop {
            match self.master.read(&mut bytes) {
                Ok(0) => break,
                Ok(count) => self.output.extend_from_slice(&bytes[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("PTY read: {error}"),
            }
        }
    }

    async fn until(&mut self, predicate: impl Fn(&[u8]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.read();
            if predicate(&self.output) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "PTY output: {:?}",
                String::from_utf8_lossy(&self.output)
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn signal(&self, signal: libc::c_int) {
        assert_eq!(
            unsafe { libc::kill(self.child.id() as libc::pid_t, signal) },
            0
        );
    }

    fn resize(&self, width: u16, height: u16) {
        let size = window(width, height);
        assert_eq!(
            unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) },
            0
        );
        self.signal(libc::SIGWINCH);
    }

    async fn finish(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.read();
            if let Some(status) = self.child.try_wait().unwrap() {
                self.read();
                return status;
            }
            assert!(Instant::now() < deadline, "viewer did not exit");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[tokio::test]
async fn stream_view_agent_markers_refuse_before_lookup_on_a_tty() {
    let mut fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    for marker in [
        "CODEX_TEST",
        "CLAUDE_CODE",
        "CLAUDE_CODE_TEST",
        "CODEX_OPS_CALLER",
    ] {
        let mut pty = Pty::spawn_command(cli(&fixture.root).arg("view").env(marker, ""));
        let status = tokio::select! {
            _ = fixture.requests.recv() => panic!("{marker}: unexpected daemon lookup"),
            status = pty.finish() => status,
        };
        assert_eq!(status.code(), Some(2), "{marker}");
        assert!(
            contains(&pty.output, b"stream view is human-only"),
            "{marker}: {:?}",
            String::from_utf8_lossy(&pty.output)
        );
    }
}

#[tokio::test]
async fn x11_desktop_view_refuses_agent_markers_on_a_tty() {
    for marker in ["CODEX_TEST", "CLAUDE_CODE", "CLAUDE_CODE_TEST"] {
        let mut command = Command::new(VIEWER);
        command
            .env_clear()
            .env("HOME", std::env::var_os("HOME").unwrap())
            .env(marker, "")
            .args([
                "desktop",
                "view",
                "--display",
                ":0",
                "--xauthority",
                "unused",
            ]);
        let mut tty = Pty::spawn_command(&mut command);
        assert_eq!(tty.finish().await.code(), Some(2), "{marker}");
        assert!(
            contains(&tty.output, b"desktop view is human-only"),
            "{marker}: {:?}",
            String::from_utf8_lossy(&tty.output)
        );
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn contains(bytes: &[u8], pattern: &[u8]) -> bool {
    bytes.windows(pattern.len()).any(|window| window == pattern)
}

fn images(mut bytes: &[u8]) -> Vec<&[u8]> {
    let mut result = Vec::new();
    while let Some(start) = bytes
        .windows(START.len())
        .position(|window| window == START)
    {
        bytes = &bytes[start..];
        let Some(end) = bytes.windows(END.len()).position(|window| window == END) else {
            break;
        };
        let image = &bytes[..end + END.len()];
        if image.contains(&b'q') {
            result.push(image);
        }
        bytes = &bytes[end + END.len()..];
    }
    result
}

fn assert_pixels(bytes: &[u8], expected_size: (usize, usize), index: u8) {
    let decoded = icy_sixel::SixelImage::decode(bytes).unwrap();
    let (width, height) = expected_size;
    let raster = format!("q\"1;1;{width};{height}#");
    assert!(contains(bytes, raster.as_bytes()));
    assert_eq!(decoded.width, width);
    // This decoder exposes complete six-row bands. Padding must be
    // transparent, so the visible height is exactly the fitted raster.
    assert_eq!(decoded.height, height.div_ceil(6) * 6);
    assert!(decoded.pixels[width * height * 4..]
        .chunks_exact(4)
        .all(|pixel| pixel[3] == 0));
    assert!(decoded.pixels[(height - 1) * width * 4..height * width * 4]
        .chunks_exact(4)
        .all(|pixel| pixel[3] == 255));
    for (quadrant, expected) in colors(index).into_iter().enumerate() {
        let center_x = decoded.width * (1 + 2 * (quadrant % 2)) / 4;
        let center_y = height * (1 + 2 * (quadrant / 2)) / 4;
        let mut total = [0_i32; 3];
        for y in center_y - 2..center_y + 2 {
            for x in center_x - 2..center_x + 2 {
                let offset = 4 * (y * decoded.width + x);
                for (total, channel) in total.iter_mut().zip(&decoded.pixels[offset..offset + 3]) {
                    *total += i32::from(*channel);
                }
            }
        }
        for (total, expected) in total.into_iter().zip(expected) {
            assert!(
                (total / 16 - i32::from(expected)).abs() <= 12,
                "quadrant {quadrant}"
            );
        }
    }
}

fn persisted(fixture: &Fixture) -> Vec<Vec<u8>> {
    [
        format!("{SESSION}.stream"),
        format!("{SESSION}.token"),
        format!("{SESSION}.sha256"),
        format!("{SESSION}.version"),
        "daemon-config.json".into(),
    ]
    .into_iter()
    .map(|path| Sha256::digest(std::fs::read(fixture.root.join(path)).unwrap()).to_vec())
    .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_view_endpoint_and_view_only_distinct_pixels() {
    let mut fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    let mut status_command = cli(&fixture.root);
    let status =
        tokio::task::spawn_blocking(move || status_command.arg("status").output().unwrap())
            .await
            .unwrap();
    assert!(status.status.success(), "{status:?}");
    let endpoint = format!("ws://127.0.0.1:{}", fixture.port);
    assert!(String::from_utf8_lossy(&status.stdout).contains(&endpoint));
    let status_request = fixture.requests.recv().await.unwrap();
    assert_eq!(status_request["action"], "stream_status");
    let before = persisted(&fixture);
    let mut pty = Pty::spawn(&fixture, &[]);
    let mut socket = pty.connect(&fixture).await;
    socket.send(Message::Ping(vec![42])).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::Pong(vec![42])
    );
    for index in 0..3 {
        socket.send(frame(index)).await.unwrap();
        pty.until(|bytes| images(bytes).len() > usize::from(index))
            .await;
        tokio::time::sleep(Duration::from_millis(225)).await;
    }
    socket.send(Message::Close(None)).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::Close(None)
    );
    assert!(!pty.finish().await.success());
    let rendered = images(&pty.output);
    assert_eq!(rendered.len(), 3);
    for (index, image) in rendered.into_iter().enumerate() {
        assert_pixels(image, (160, 90), index as u8);
    }
    assert!(contains(&pty.output, CLEANUP));
    assert!(contains(&pty.output, b"stream view: stream disconnected"));
    let request = fixture.requests.try_recv().unwrap();
    assert_eq!(request["action"], "stream_status");
    assert_eq!(request["existing_only"], true);
    assert_eq!(request["noLaunch"], true);
    assert!(request.get("_agentBrowserRuntimeLaneConfig").is_none());
    assert!(fixture.requests.try_recv().is_err());
    assert_eq!(persisted(&fixture), before);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), fixture.stream.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn stream_view_resize_and_sigterm_cleanup() {
    let fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    let mut pty = Pty::spawn(&fixture, &[]);
    let mut socket = pty.connect(&fixture).await;
    socket.send(frame(0)).await.unwrap();
    pty.until(|bytes| images(bytes).len() == 1).await;
    let before = pty.output.len();
    pty.resize(100, 100);
    socket.send(frame(1)).await.unwrap();
    pty.until(|bytes| images(bytes).len() == 2).await;
    assert!(pty.output[before..].starts_with(CLEAR));
    assert_pixels(images(&pty.output)[1], (100, 56), 1);
    pty.signal(libc::SIGTERM);
    assert_eq!(socket.next().await.unwrap().unwrap(), Message::Close(None));
    assert!(pty.finish().await.success());
    assert!(pty.output.ends_with(CLEANUP));
}

async fn start_partial_draw(
    pty: &mut Pty,
    socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
) {
    // Stop draining the PTY after seeing the DCS start. A high-entropy
    // fixture larger than the PTY buffer keeps the draw in progress.
    use base64::Engine;
    pty.resize(1280, 720);
    let pixels: Vec<u8> = (0..(512_u32 * 288 * 3))
        .scan(1_u32, |state, _| {
            *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            Some((*state >> 24) as u8)
        })
        .collect();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode(&pixels, 512, 288, image::ExtendedColorType::Rgb8)
        .unwrap();
    socket
        .send(Message::Text(
            serde_json::json!({
                "type": "frame",
                "data": base64::engine::general_purpose::STANDARD.encode(jpeg),
                "metadata": {"deviceWidth": 512, "deviceHeight": 288}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let expires = Instant::now() + Duration::from_secs(5);
    while !contains(&pty.output, START) {
        let mut bytes = [0; 512];
        if let Ok(count) = pty.master.read(&mut bytes) {
            pty.output.extend_from_slice(&bytes[..count]);
        }
        assert!(Instant::now() < expires, "DCS did not start");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(!contains(&pty.output, END), "expected a partial DCS");
}

#[tokio::test]
async fn stream_view_blocked_terminal_exits_even_if_cleanup_cannot_write() {
    let fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    let mut pty = Pty::spawn(&fixture, &["--stale-ms", "5000"]);
    let mut socket = pty.connect(&fixture).await;
    start_partial_draw(&mut pty, &mut socket).await;

    // Leave the PTY full. Neither the cleanup attempt nor reporting the
    // failure to a stderr connected to that same PTY may hold up exit.
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        if let Some(status) = pty.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "viewer hung on blocked output");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(status.code(), Some(1));
}

#[tokio::test]
async fn stream_view_blocked_terminal_recovers_for_cleanup() {
    let fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    let mut pty = Pty::spawn(&fixture, &["--stale-ms", "5000"]);
    let mut socket = pty.connect(&fixture).await;
    start_partial_draw(&mut pty, &mut socket).await;
    // The first write has timed out, but cleanup still has time to run.
    tokio::time::sleep(Duration::from_millis(575)).await;
    assert_eq!(pty.finish().await.code(), Some(1));
    assert!(contains(&pty.output, CLEANUP));
    assert!(contains(&pty.output, b"terminal output blocked"));
}

#[tokio::test]
async fn stream_view_interrupt_leaves_a_usable_terminal() {
    let fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    let mut pty = Pty::spawn(&fixture, &["--stale-ms", "5000"]);
    let mut socket = pty.connect(&fixture).await;
    start_partial_draw(&mut pty, &mut socket).await;
    pty.signal(libc::SIGINT);
    assert!(pty.finish().await.success());
    assert_eq!(socket.next().await.unwrap().unwrap(), Message::Close(None));
    assert!(pty.output.ends_with(CLEANUP));
    assert!(Command::new("/bin/sh")
        .args(["-c", "echo ok"])
        .stdout(pty.slave.try_clone().unwrap())
        .status()
        .unwrap()
        .success());
    pty.until(|bytes| contains(bytes, b"ok\r\n")).await;
}

#[tokio::test]
async fn stream_view_stale_deadline_resets_and_fresh_frames_resume() {
    let fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    let mut pty = Pty::spawn(&fixture, &["--stale-ms", "450"]);
    let mut socket = pty.connect(&fixture).await;
    let first = Instant::now();
    socket.send(frame(0)).await.unwrap();
    pty.until(|bytes| images(bytes).len() == 1).await;
    tokio::time::sleep_until(tokio::time::Instant::from_std(
        first + Duration::from_millis(350),
    ))
    .await;
    let second = Instant::now();
    socket.send(frame(1)).await.unwrap();
    pty.until(|bytes| images(bytes).len() == 2).await;
    pty.until(|bytes| contains(bytes, PAUSE)).await;
    assert!(second.elapsed() >= Duration::from_millis(430));
    assert!(second.elapsed() <= Duration::from_millis(700));
    assert!(contains(&pty.output, CLEAR));
    tokio::time::sleep(Duration::from_millis(100)).await;
    pty.read();
    assert_eq!(images(&pty.output).len(), 2);
    let fresh = Instant::now();
    socket.send(frame(2)).await.unwrap();
    pty.until(|bytes| images(bytes).len() == 3).await;
    assert_pixels(images(&pty.output)[2], (160, 90), 2);
    let after_render = pty.output.len();
    pty.until(|bytes| contains(&bytes[after_render..], PAUSE))
        .await;
    assert!(fresh.elapsed() >= Duration::from_millis(430));
    assert!(fresh.elapsed() <= Duration::from_millis(700));
    assert_eq!(images(&pty.output).len(), 3);
    drop(socket);
    assert!(!pty.finish().await.success());
}

#[tokio::test]
async fn stream_view_discards_expired_pending_frame_and_limits_burst() {
    let fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    let mut pty = Pty::spawn(&fixture, &["--fps", "1", "--stale-ms", "250"]);
    let mut socket = pty.connect(&fixture).await;
    socket.send(frame(0)).await.unwrap();
    pty.until(|bytes| images(bytes).len() == 1).await;
    socket.send(frame(1)).await.unwrap();
    pty.until(|bytes| contains(bytes, PAUSE)).await;
    tokio::time::sleep(Duration::from_millis(850)).await;
    pty.read();
    assert_eq!(images(&pty.output).len(), 1);
    socket.send(frame(2)).await.unwrap();
    pty.until(|bytes| images(bytes).len() == 2).await;
    assert_pixels(images(&pty.output)[1], (160, 90), 2);
    drop(socket);
    assert!(!pty.finish().await.success());

    let fixture = Fixture::new(Path::new(VIEWER)).await.unwrap();
    let mut pty = Pty::spawn(&fixture, &[]);
    let mut socket = pty.connect(&fixture).await;
    let first = tokio::time::Instant::now();
    for index in 0..20_u8 {
        tokio::time::sleep_until(first + Duration::from_millis(u64::from(index) * 50)).await;
        socket.send(frame(index)).await.unwrap();
        pty.read();
    }
    tokio::time::sleep_until(first + Duration::from_secs(1)).await;
    drop(socket);
    assert!(!pty.finish().await.success());
    assert!((2..=6).contains(&images(&pty.output).len()));
}

#[test]
fn stream_view_help_and_invalid_flag_exit_codes() {
    let invoke = |flags: &[&str]| {
        Command::new(VIEWER)
            .env_clear()
            .args(["stream", "view"])
            .args(flags)
            .output()
            .unwrap()
    };
    let help = invoke(&["--help"]);
    assert!(help.status.success());
    assert!(contains(&help.stdout, b"plus 250 ms"));
    let invalid = invoke(&["--fps", "0"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(contains(&invalid.stderr, b"--fps must be"));
}

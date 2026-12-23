use super::{DesktopOptions, LookupFailure, Options, BLOCKED};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use image::imageops::FilterType;
use image::{ImageReader, RgbImage};
use std::ffi::{CStr, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, Cursor, Write};
use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
use std::sync::Arc;
use tokio::io::unix::AsyncFd;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep_until, timeout, timeout_at, Instant};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};

use std::time::Duration;

const WRITE_LIMIT: Duration = Duration::from_millis(500);
const CLEAR_LIMIT: Duration = Duration::from_millis(250);
const CONNECTION_LIMIT: Duration = Duration::from_secs(5);
const MESSAGE_LIMIT: usize = 16 * 1024 * 1024;
const HOME: &[u8] = b"\x1b[H";
const CLEAR: &[u8] = b"\x1b[2J\x1b[H";
const HIDE: &[u8] = b"\x1b[?25l";
const END: &[u8] = b"\x1b\\";
const CLEANUP: &[u8] = b"\x1b\\\x1b[2J\x1b[H\x1b[?25h";
const PAUSED: &[u8] = b"\x1b\\\x1b[2J\x1b[H[paused: no frames]";
const DISCONNECTED: &str = "stream view: stream disconnected";
mod desktop;

type Size = (u16, u16);

struct Frame {
    received: Instant,
    pixels: FramePixels,
}

enum FramePixels {
    Jpeg(String),
    Rgb(RgbImage),
}

/// Open the same TTY on a separate file description so nonblocking writes
/// never change the shell's stdout flags.
fn open_terminal() -> io::Result<AsyncFd<File>> {
    let mut path = [0; 4096];
    let error = unsafe { libc::ttyname_r(libc::STDOUT_FILENO, path.as_mut_ptr(), path.len()) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    let path = unsafe { CStr::from_ptr(path.as_ptr()) };
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(OsStr::from_bytes(path.to_bytes()))?;
    AsyncFd::new(file)
}

fn positive((width, height): Size) -> Option<Size> {
    (width != 0 && height != 0).then_some((width, height))
}

fn pixel_size(tmux: Option<Size>, pixels: Size, cells: Size, cell: Size) -> Option<Size> {
    tmux.and_then(positive)
        .or_else(|| positive(pixels))
        .or_else(|| {
            positive((
                cells.0.saturating_mul(cell.0),
                cells.1.saturating_mul(cell.1),
            ))
        })
}

async fn pane_pixels() -> Option<Size> {
    std::env::var_os("TMUX").filter(|socket| !socket.is_empty())?;
    let pane = std::env::var("TMUX_PANE").ok()?;
    let mut command = tokio::process::Command::new("tmux");
    command
        .args([
            "display",
            "-p",
            "-t",
            &pane,
            "#{pane_width} #{pane_height} #{client_cell_width} #{client_cell_height}",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = timeout(Duration::from_millis(100), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sizes: Vec<u16> = std::str::from_utf8(&output.stdout)
        .ok()?
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    match sizes.as_slice() {
        [cols, rows, width, height] => {
            positive((cols.checked_mul(*width)?, rows.checked_mul(*height)?))
        }
        _ => None,
    }
}

async fn terminal_size(cell: Size) -> Option<Size> {
    let pane = pane_pixels().await;
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // If the ioctl fails, zero dimensions naturally fall through.
    unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
    pixel_size(
        pane,
        (size.ws_xpixel, size.ws_ypixel),
        (size.ws_col, size.ws_row),
        cell,
    )
}

fn fit((width, height): (u32, u32), (cols, rows): Size) -> (u32, u32) {
    let (cols, rows) = (u64::from(cols), u64::from(rows));
    let (width, height) = (u64::from(width), u64::from(height));
    if width * rows >= cols * height {
        (cols as u32, (height * cols / width).max(1) as u32)
    } else {
        ((width * rows / height).max(1) as u32, rows as u32)
    }
}

type Raster = ((u32, u32), Vec<u8>);

fn render(frame: &Frame, size: Size) -> Option<Raster> {
    let decoded;
    let rgb = match &frame.pixels {
        FramePixels::Jpeg(jpeg) => {
            decoded = decode_jpeg(jpeg)?;
            &decoded
        }
        FramePixels::Rgb(rgb) => rgb,
    };
    let (width, height) = fit(rgb.dimensions(), (size.0.min(4096), size.1.min(4096)));
    let scaled = image::imageops::resize(rgb, width, height, FilterType::Triangle);
    Some(((width, height), sixel(&scaled)))
}

fn decode_jpeg(jpeg: &str) -> Option<RgbImage> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(jpeg)
        .ok()?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    Some(reader.decode().ok()?.into_rgb8())
}

/// Encode bands of six rows with a fixed 216-color RGB palette.
fn sixel(image: &RgbImage) -> Vec<u8> {
    const COLORS: usize = 216;
    let (width, height) = image.dimensions();
    let mut image_colors = [false; COLORS];
    let indices: Vec<_> = image
        .pixels()
        .map(|pixel| {
            let [r, g, b] = pixel.0.map(|channel| (usize::from(channel) + 25) / 51);
            let index = 36 * r + 6 * g + b;
            image_colors[index] = true;
            index
        })
        .collect();
    let mut out = format!("\x1bP0;1;0q\"1;1;{width};{height}").into_bytes();
    for (color, used) in image_colors.into_iter().enumerate() {
        if used {
            write!(
                &mut out,
                "#{color};2;{};{};{}",
                (color / 36) * 20,
                ((color / 6) % 6) * 20,
                (color % 6) * 20
            )
            .unwrap();
        }
    }
    let width = width as usize;
    let mut masks = vec![vec![0_u8; width]; COLORS];
    for (band, rows) in indices.chunks(6 * width).enumerate() {
        if band != 0 {
            out.push(b'-');
        }
        let mut extents = [0; COLORS];
        for (row, pixels) in rows.chunks(width).enumerate() {
            for (column, color) in pixels.iter().copied().enumerate() {
                masks[color][column] |= 1 << row;
                extents[color] = extents[color].max(column + 1);
            }
        }
        for (color, extent) in extents.into_iter().enumerate() {
            if extent != 0 {
                write!(&mut out, "#{color}").unwrap();
                let pixels = &mut masks[color][..extent];
                let mut first = 0;
                while first < pixels.len() {
                    let value = pixels[first];
                    let mut end = first + 1;
                    while end < pixels.len() && pixels[end] == value {
                        end += 1;
                    }
                    if end - first >= 4 {
                        write!(&mut out, "!{}", end - first).unwrap();
                        out.push(value + 63);
                    } else {
                        out.extend(std::iter::repeat_n(value + 63, end - first));
                    }
                    first = end;
                }
                pixels.fill(0);
                out.push(b'$');
            }
        }
    }
    out.extend_from_slice(END);
    out
}

/// Bound an entire output operation, including all partial writes.
async fn bounded_write<F>(duration: Duration, operation: F) -> Result<(), &'static str>
where
    F: std::future::Future<Output = io::Result<()>>,
{
    timeout(duration, operation)
        .await
        .map_err(|_| BLOCKED)?
        .map_err(|_| BLOCKED)
}

async fn write_bytes(terminal: &AsyncFd<File>, bytes: &[u8]) -> io::Result<()> {
    let mut bytes = bytes;
    while !bytes.is_empty() {
        let mut ready = terminal.writable().await?;
        match ready.try_io(|terminal| terminal.get_ref().write(&bytes[..bytes.len().min(4096)])) {
            Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(Ok(count)) => {
                bytes = &bytes[count..];
                tokio::task::yield_now().await;
            }
            Ok(Err(error)) if error.kind() != io::ErrorKind::Interrupted => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn viewer_request(
    status: &serde_json::Value,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, LookupFailure> {
    use crate::native::stream::{TERMINAL_PATH, TERMINAL_TICKET_HEADER};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    if status["enabled"] != true
        || !status["port"]
            .as_u64()
            .is_some_and(|port| (1..=u16::MAX.into()).contains(&port))
    {
        return Err(LookupFailure::ResponseInvalid);
    }
    let mut endpoint =
        crate::output::stream_status_endpoint(status).ok_or(LookupFailure::ResponseInvalid)?;
    let ticket = status
        .get("terminalTicket")
        .map(|ticket| {
            ticket
                .as_str()
                .filter(|ticket| {
                    ticket.len() == 32 && ticket.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .and_then(|ticket| ticket.parse().ok())
                .ok_or(LookupFailure::TicketInvalid)
        })
        .transpose()?;
    if ticket.is_some() {
        endpoint.push_str(TERMINAL_PATH);
    }
    let mut request = endpoint
        .into_client_request()
        .map_err(|_| LookupFailure::ResponseInvalid)?;
    if let Some(ticket) = ticket {
        request.headers_mut().insert(TERMINAL_TICKET_HEADER, ticket);
    }
    Ok(request)
}

fn response_request(
    response: crate::connection::Response,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, LookupFailure> {
    if !response.success {
        return Err(response
            .error
            .as_deref()
            .map(LookupFailure::from_peer)
            .unwrap_or(LookupFailure::ResponseInvalid));
    }
    viewer_request(&response.data.ok_or(LookupFailure::ResponseInvalid)?)
}

async fn connect_and_read(
    endpoint: tokio_tungstenite::tungstenite::handshake::client::Request,
    frames: watch::Sender<Option<Arc<Frame>>>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<(), &'static str> {
    let config = WebSocketConfig {
        max_message_size: Some(MESSAGE_LIMIT),
        max_frame_size: Some(MESSAGE_LIMIT),
        ..Default::default()
    };
    let (mut socket, _) = timeout(
        CONNECTION_LIMIT,
        tokio_tungstenite::connect_async_with_config(endpoint, Some(config), false),
    )
    .await
    .map_err(|_| DISCONNECTED)?
    .map_err(|_| DISCONNECTED)?;

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                let _ = timeout(WRITE_LIMIT, socket.send(Message::Close(None))).await;
                return Ok(());
            }
            message = socket.next() => {
                let received = Instant::now();
                match message {
                    Some(Ok(Message::Text(text))) => {
                        #[derive(serde::Deserialize)]
                        struct Envelope {
                            #[serde(rename = "type")]
                            kind: String,
                            data: Option<String>,
                        }
                        if let Ok(Envelope { kind, data: Some(jpeg) }) = serde_json::from_str(&text) {
                            if kind == "frame" {
                                frames.send_replace(Some(Arc::new(Frame { received, pixels: FramePixels::Jpeg(jpeg) })));
                            }
                        }
                    }
                    Some(Ok(Message::Ping(_))) => {
                        // Tungstenite queues the required Pong.
                        timeout(WRITE_LIMIT, socket.flush()).await.map_err(|_| DISCONNECTED)?
                            .map_err(|_| DISCONNECTED)?;
                    }
                    Some(Ok(Message::Close(_))) => {
                        let _ = timeout(WRITE_LIMIT, socket.flush()).await;
                        return Err(DISCONNECTED);
                    }
                    Some(Ok(_)) => {}
                    _ => return Err(DISCONNECTED),
                }
            }
        }
    }
}

pub(super) async fn view(session: String, options: Options) -> Result<(), String> {
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    let endpoint = tokio::select! {
        biased;
        _ = interrupt.recv() => return Ok(()),
        _ = terminate.recv() => return Ok(()),
        result = timeout(CONNECTION_LIMIT, tokio::task::spawn_blocking(move || {
            crate::connection::stream_view_status(&session)
        })) => {
            result.map_err(|_| LookupFailure::Transport.to_string())?
                .map_err(|_| LookupFailure::LookupUnavailable.to_string())?
                .and_then(response_request)
                .map_err(|reason| reason.to_string())?
        }
    };
    show(Source::Stream(endpoint), options, interrupt, terminate).await
}

pub(super) async fn desktop_view(desktop: DesktopOptions, options: Options) -> Result<(), String> {
    let interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    show(Source::Desktop(desktop), options, interrupt, terminate).await
}

enum Source {
    Stream(tokio_tungstenite::tungstenite::handshake::client::Request),
    Desktop(DesktopOptions),
}

async fn show(
    source: Source,
    options: Options,
    mut interrupt: tokio::signal::unix::Signal,
    mut terminate: tokio::signal::unix::Signal,
) -> Result<(), String> {
    let terminal_error = match source {
        Source::Stream(_) => "stream view: could not open stdout terminal",
        Source::Desktop(_) => "desktop_view_terminal_unavailable",
    };
    let terminal = open_terminal().map_err(|_| terminal_error)?;
    let resize = signal(SignalKind::window_change()).map_err(|error| error.to_string())?;
    let (tx, rx) = watch::channel(None);
    let (stop, shutdown) = oneshot::channel();
    // Keep the sender alive until the producer's result has been observed.
    let (mut worker, disconnected) = match source {
        Source::Stream(endpoint) => (
            tokio::spawn(connect_and_read(endpoint, tx.clone(), shutdown)),
            DISCONNECTED,
        ),
        Source::Desktop(desktop) => (
            tokio::spawn(desktop::capture(desktop, options.fps, tx.clone(), shutdown)),
            desktop::DISCONNECTED,
        ),
    };

    let result = tokio::select! {
        biased;
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        result = &mut worker => result.unwrap_or(Err(disconnected)),
        result = display(&terminal, resize, rx, options) => result,
    };
    let _ = stop.send(());
    let cleanup = bounded_write(WRITE_LIMIT, async {
        write_bytes(&terminal, CLEANUP).await?;
        if result == Err(BLOCKED) {
            write_bytes(&terminal, b"terminal output blocked\r\n").await?;
        }
        Ok(())
    })
    .await;
    if !worker.is_finished() {
        let _ = timeout(WRITE_LIMIT, &mut worker).await;
    }
    cleanup.and(result).map_err(str::to_string)
}

async fn display(
    terminal: &AsyncFd<File>,
    mut resize: tokio::signal::unix::Signal,
    mut frames: watch::Receiver<Option<Arc<Frame>>>,
    options: Options,
) -> Result<(), &'static str> {
    bounded_write(WRITE_LIMIT, write_bytes(terminal, HIDE)).await?;
    let interval = Duration::from_secs_f64(1.0 / options.fps as f64);
    let mut next_render = Instant::now();
    let mut pending: Option<Arc<Frame>> = None;
    let mut deadline = None;
    let mut clear = true;
    let mut last_size = None;
    let mut resize_generation = 0_u64;
    type Rendered = (Instant, u64, Raster);
    let mut jobs = tokio::task::JoinSet::<Option<Rendered>>::new();
    loop {
        let tick = (pending.is_some() && jobs.is_empty()).then_some(next_render);
        tokio::select! {
            biased;
            _ = timer(deadline) => {
                // A receipt just before the timer fired may already be in the
                // watch slot, even if this task has not processed it yet.
                if frames.has_changed().unwrap_or(false) {
                    pending = frames.borrow_and_update().clone();
                    if let Some(frame) = &pending {
                        let latest = frame.received + options.stale;
                        if Instant::now() < latest {
                            deadline = Some(latest);
                            continue;
                        }
                    }
                }
                bounded_write(CLEAR_LIMIT, write_bytes(terminal, PAUSED)).await?;
                deadline = None;
                clear = true;
            }
            _ = resize.recv() => {
                resize_generation += 1;
                clear = true;
            }
            changed = frames.changed() => {
                changed.map_err(|_| DISCONNECTED)?;
                pending = frames.borrow_and_update().clone();
                if let Some(frame) = &pending {
                    deadline = Some(frame.received + options.stale);
                }
            }
            Some(result) = jobs.join_next() => {
                let Ok(Some((expires, generation, (size, image)))) = result else {
                    continue;
                };
                if Instant::now() >= expires || generation != resize_generation {
                    continue;
                }
                let prefix = if clear || last_size != Some(size) { CLEAR } else { HOME };
                let operation = async {
                    write_bytes(terminal, prefix).await?;
                    write_bytes(terminal, &image).await
                };
                // Recheck age before drawing and cancel even a partial DCS
                // at the frame's own deadline.
                next_render = Instant::now() + interval;
                match timeout_at(expires, bounded_write(WRITE_LIMIT, operation)).await {
                    Ok(result) => result?,
                    Err(_) => {
                        bounded_write(CLEAR_LIMIT, write_bytes(terminal, PAUSED)).await?;
                        if deadline.is_some_and(|deadline| deadline <= expires) {
                            deadline = None;
                        }
                        clear = true;
                        continue;
                    }
                }
                clear = false;
                last_size = Some(size);
            }
            _ = timer(tick) => {
                let frame = pending.take().expect("render timer requires a pending frame");
                let expires = frame.received + options.stale;
                if Instant::now() >= expires {
                    continue;
                }
                let generation = resize_generation;
                jobs.spawn(async move {
                    let size = terminal_size(options.cell).await?;
                    let raster = tokio::task::spawn_blocking(move || render(&frame, size)).await.ok()??;
                    Some((expires, generation, raster))
                });
            }
        }
    }
}

async fn timer(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_view_reports_closed_lookup_failures() {
        for code in [
            "lane_absent",
            "stream_absent",
            "stream_shutting_down",
            "lookup_unavailable",
            "retained_owner_unavailable",
            "retained_lane_mismatch",
            "retained_target_unavailable",
            "retained_target_changed",
            "retained_store_unavailable",
            "guard_unavailable",
            "transport",
            "auth",
            "ticket_invalid",
            "response_invalid",
        ] {
            let response = crate::connection::Response {
                error: Some(code.into()),
                ..Default::default()
            };
            let reason = response_request(response).unwrap_err();
            assert_eq!(reason.to_string(), format!("stream view: {code}"));
        }

        for error in [None, Some("arbitrary peer payload".into())] {
            let response = crate::connection::Response {
                error,
                ..Default::default()
            };
            assert_eq!(
                response_request(response).unwrap_err(),
                LookupFailure::ResponseInvalid
            );
        }
    }

    #[test]
    fn stream_view_validates_endpoint_and_ticket_separately() {
        use serde_json::json;

        for data in [
            None,
            Some(json!({"port": 9223})),
            Some(json!({"enabled": true})),
            Some(json!({"enabled": true, "port": 0})),
            Some(json!({"enabled": true, "port": 65536})),
        ] {
            let response = crate::connection::Response {
                success: true,
                data,
                ..Default::default()
            };
            assert_eq!(
                response_request(response).unwrap_err(),
                LookupFailure::ResponseInvalid
            );
        }
        for ticket in [json!(null), json!(7), json!("bad"), json!("z".repeat(32))] {
            let status = json!({"enabled": true, "port": 9223, "terminalTicket": ticket});
            assert_eq!(
                viewer_request(&status).unwrap_err(),
                LookupFailure::TicketInvalid
            );
        }

        let status = json!({"enabled": true, "port": 9223, "host": "ignored.example.test"});
        let request = viewer_request(&status).unwrap();
        assert_eq!(request.uri().host(), Some("127.0.0.1"));
        assert_eq!(request.uri().port_u16(), Some(9223));
    }

    #[test]
    fn stream_view_sizing_precedence() {
        let cells = (80, 24);
        let cell = (10, 20);
        assert_eq!(
            pixel_size(Some((720, 320)), (900, 600), cells, cell),
            Some((720, 320))
        );
        assert_eq!(
            pixel_size(Some((0, 320)), (900, 600), cells, cell),
            Some((900, 600))
        );
        assert_eq!(pixel_size(None, (0, 0), cells, cell), Some((800, 480)));
        assert_eq!(fit((1280, 720), (800, 600)), (800, 450));
        assert_eq!(fit((720, 1280), (800, 600)), (337, 600));
    }

    #[test]
    fn stream_view_sixel_golden() {
        let image = RgbImage::from_fn(4, 4, |x, _| {
            image::Rgb(if x < 2 { [255, 0, 0] } else { [0, 255, 0] })
        });
        let encoded = sixel(&image);
        assert_eq!(
            encoded,
            include_bytes!("../../tests/fixtures/stream_view_4x4.six")
        );
        let decoded = icy_sixel::SixelImage::decode(&encoded).unwrap();
        assert_eq!((decoded.width, decoded.height), (4, 6));
        assert!(decoded.pixels[4 * 4 * 4..]
            .chunks_exact(4)
            .all(|pixel| pixel[3] == 0));
    }

    #[tokio::test]
    async fn stream_view_write_and_cleanup_are_bounded() {
        for recovers in [true, false] {
            assert_eq!(
                bounded_write(WRITE_LIMIT, std::future::pending()).await,
                Err(BLOCKED)
            );
            let mut captured = Vec::new();
            let cleanup = bounded_write(WRITE_LIMIT, async {
                if !recovers {
                    std::future::pending::<()>().await;
                }
                captured.extend_from_slice(CLEANUP);
                Ok(())
            })
            .await;
            if recovers {
                assert_eq!(cleanup, Ok(()));
                assert_eq!(captured, b"\x1b\\\x1b[2J\x1b[H\x1b[?25h");
            } else {
                assert_eq!(cleanup, Err(BLOCKED));
                assert!(captured.is_empty());
            }
        }
    }
}

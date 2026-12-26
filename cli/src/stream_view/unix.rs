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
use tokio_tungstenite::tungstenite::{
    handshake::client::Request, protocol::WebSocketConfig, Message,
};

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
const RECONNECTING: &[u8] = b"\x1b\\\x1b[2J\x1b[H[reconnecting]";
const PING_INTERVAL: Duration = Duration::from_secs(10);
const STREAM_IDLE: Duration = Duration::from_secs(30);
const RETRY_INITIAL: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
const DISCONNECTED: &str = "stream view: stream disconnected";
mod desktop;

type Size = (u16, u16);

struct Frame {
    received: Instant,
    pixels: FramePixels,
}

enum FramePixels {
    Jpeg {
        data: String,
        time: chrono::DateTime<chrono::Local>,
    },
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

async fn pane_pixels(status_rows: u16) -> Option<Size> {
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
        [cols, rows, width, height] => positive((
            cols.checked_mul(*width)?,
            rows.checked_sub(status_rows)?.checked_mul(*height)?,
        )),
        _ => None,
    }
}

async fn terminal_size(fd: std::os::fd::RawFd, cell: Size, status_rows: u16) -> Option<Size> {
    let pane = pane_pixels(status_rows).await;
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // If the ioctl fails, zero dimensions naturally fall through.
    unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) };
    let rows = size.ws_row.saturating_sub(status_rows);
    if status_rows != 0 {
        if rows == 0 {
            return pane;
        }
        size.ws_ypixel =
            (u32::from(size.ws_ypixel) * u32::from(rows) / u32::from(size.ws_row)) as u16;
    }
    pixel_size(
        pane,
        (size.ws_xpixel, size.ws_ypixel),
        (size.ws_col, rows),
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
        FramePixels::Jpeg { data, .. } => {
            decoded = decode_jpeg(data)?;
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
    let mut registers = [0; COLORS];
    let mut palette_len = 0;
    for (color, used) in image_colors.into_iter().enumerate() {
        if used {
            let register = palette_len;
            registers[color] = register;
            palette_len += 1;
            write!(
                &mut out,
                "#{register};2;{};{};{}",
                (color / 36) * 20,
                ((color / 6) % 6) * 20,
                (color % 6) * 20
            )
            .unwrap();
        }
    }
    let width = width as usize;
    let mut masks = vec![vec![0_u8; width]; palette_len];
    for (band, rows) in indices.chunks(6 * width).enumerate() {
        if band != 0 {
            out.push(b'-');
        }
        let mut extents = [0; COLORS];
        for (row, pixels) in rows.chunks(width).enumerate() {
            for (column, color) in pixels.iter().copied().enumerate() {
                let register = registers[color];
                masks[register][column] |= 1 << row;
                extents[register] = extents[register].max(column + 1);
            }
        }
        for (color, extent) in extents.into_iter().take(palette_len).enumerate() {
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

pub(crate) fn viewer_request(status: &serde_json::Value) -> Result<Request, LookupFailure> {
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

fn response_request(response: crate::connection::Response) -> Result<Request, LookupFailure> {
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
    endpoint: Request,
    frames: &watch::Sender<Option<Arc<Frame>>>,
    ping_interval: Duration,
    idle_limit: Duration,
    shutdown: &mut oneshot::Receiver<()>,
) -> Result<(), &'static str> {
    let config = WebSocketConfig {
        max_message_size: Some(MESSAGE_LIMIT),
        max_frame_size: Some(MESSAGE_LIMIT),
        ..Default::default()
    };
    let (mut socket, _) = tokio::select! {
        biased;
        _ = &mut *shutdown => return Ok(()),
        result = timeout(
            CONNECTION_LIMIT,
            tokio_tungstenite::connect_async_with_config(endpoint, Some(config), false),
        ) => result.map_err(|_| DISCONNECTED)?.map_err(|_| DISCONNECTED)?,
    };

    let mut ping_at = Instant::now() + ping_interval;
    let mut idle_at = Instant::now() + idle_limit;
    loop {
        tokio::select! {
            biased;
            _ = &mut *shutdown => {
                let _ = timeout(CLEAR_LIMIT, socket.send(Message::Close(None))).await;
                return Ok(());
            }
            _ = sleep_until(idle_at) => return Err(DISCONNECTED),
            _ = sleep_until(ping_at) => {
                timeout(WRITE_LIMIT, socket.send(Message::Ping(Vec::new())))
                    .await.map_err(|_| DISCONNECTED)?.map_err(|_| DISCONNECTED)?;
                ping_at = Instant::now() + ping_interval;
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
                                idle_at = received + idle_limit;
                                frames.send_replace(Some(Arc::new(Frame {
                                    received,
                                    pixels: FramePixels::Jpeg { data: jpeg, time: chrono::Local::now() },
                                })));
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) => idle_at = received + idle_limit,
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

async fn lookup(session: Arc<str>) -> Result<Request, LookupFailure> {
    let task = tokio::task::spawn_blocking(move || crate::connection::stream_view_status(&session));
    timeout(CONNECTION_LIMIT, task)
        .await
        .map_err(|_| LookupFailure::Transport)?
        .map_err(|_| LookupFailure::LookupUnavailable)?
        .and_then(response_request)
}

fn retryable(reason: LookupFailure) -> bool {
    matches!(
        reason,
        LookupFailure::RetainedTargetChanged
            | LookupFailure::RetainedTargetUnavailable
            | LookupFailure::LaneAbsent
            | LookupFailure::StreamAbsent
            | LookupFailure::StreamShuttingDown
            | LookupFailure::LookupUnavailable
            | LookupFailure::Transport
    )
}

async fn follow_stream<F>(
    mut endpoint: Request,
    frames: watch::Sender<Option<Arc<Frame>>>,
    mut lookup: impl FnMut() -> F,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<Request, LookupFailure>>,
{
    let mut delay = RETRY_INITIAL;
    loop {
        let started = Instant::now();
        if connect_and_read(endpoint, &frames, PING_INTERVAL, STREAM_IDLE, &mut shutdown)
            .await
            .is_ok()
        {
            return Ok(());
        }
        if frames.send_replace(None).is_some() || started.elapsed() >= STREAM_IDLE {
            delay = RETRY_INITIAL;
        }
        loop {
            let retry = async {
                tokio::time::sleep(delay).await;
                lookup().await
            };
            let result = tokio::select! {
                biased;
                _ = &mut shutdown => return Ok(()),
                result = retry => result,
            };
            delay = (delay * 2).min(RETRY_MAX);
            match result {
                Ok(request) => {
                    endpoint = request;
                    break;
                }
                Err(reason) if retryable(reason) => continue,
                Err(reason) => return Err(reason.to_string()),
            }
        }
    }
}

pub(super) async fn view(session: String, options: Options) -> Result<(), String> {
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    let session: Arc<str> = session.into();
    let endpoint = tokio::select! {
        biased;
        _ = interrupt.recv() => return Ok(()),
        _ = terminate.recv() => return Ok(()),
        result = lookup(session.clone()) => result.map_err(|reason| reason.to_string())?,
    };
    show(
        Source::Stream {
            endpoint: Box::new(endpoint),
            session,
        },
        options,
        interrupt,
        terminate,
    )
    .await
}

pub(super) async fn desktop_view(desktop: DesktopOptions, options: Options) -> Result<(), String> {
    let interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let terminate = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    show(Source::Desktop(desktop), options, interrupt, terminate).await
}

enum Source {
    Stream {
        endpoint: Box<Request>,
        session: Arc<str>,
    },
    Desktop(DesktopOptions),
}

async fn show(
    source: Source,
    options: Options,
    mut interrupt: tokio::signal::unix::Signal,
    mut terminate: tokio::signal::unix::Signal,
) -> Result<(), String> {
    let stream = matches!(source, Source::Stream { .. });
    let terminal_error = if stream {
        "stream view: could not open stdout terminal"
    } else {
        "desktop_view_terminal_unavailable"
    };
    let terminal = open_terminal().map_err(|_| terminal_error)?;
    let resize = signal(SignalKind::window_change()).map_err(|error| error.to_string())?;
    let (tx, rx) = watch::channel(None);
    let (stop, shutdown) = oneshot::channel();

    // Retain the sender until the worker result is observed.
    let (mut worker, disconnected) = match source {
        Source::Stream { endpoint, session } => {
            let frames = tx.clone();
            (
                tokio::spawn(follow_stream(
                    *endpoint,
                    frames,
                    move || lookup(session.clone()),
                    shutdown,
                )),
                DISCONNECTED,
            )
        }
        Source::Desktop(desktop) => {
            let frames = tx.clone();
            let fps = options.fps;
            (
                tokio::spawn(async move {
                    desktop::capture(desktop, fps, frames, shutdown)
                        .await
                        .map_err(str::to_string)
                }),
                desktop::DISCONNECTED,
            )
        }
    };
    let result = tokio::select! {
        biased;
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        result = &mut worker => result.unwrap_or_else(|_| Err(disconnected.into())),
        result = display(&terminal, resize, rx, options, stream) => result.map_err(str::to_string),
    };
    let _ = stop.send(());
    let cleanup = bounded_write(WRITE_LIMIT, async {
        write_bytes(&terminal, CLEANUP).await?;
        if result.as_ref().is_err_and(|error| error == BLOCKED) {
            write_bytes(&terminal, b"terminal output blocked\r\n").await?;
        }
        Ok(())
    })
    .await;
    if !worker.is_finished() {
        let _ = timeout(WRITE_LIMIT, &mut worker).await;
    }
    cleanup.map_err(str::to_string).and(result)
}

async fn display(
    terminal: &AsyncFd<File>,
    mut resize: tokio::signal::unix::Signal,
    mut frames: watch::Receiver<Option<Arc<Frame>>>,
    options: Options,
    stream: bool,
) -> Result<(), &'static str> {
    use std::os::fd::AsRawFd;

    let fd = terminal.get_ref().as_raw_fd();
    bounded_write(WRITE_LIMIT, write_bytes(terminal, HIDE)).await?;
    let interval = Duration::from_secs_f64(1.0 / options.fps as f64);
    let mut next_render = Instant::now();
    let mut pending: Option<Arc<Frame>> = None;
    let mut last_frame = None;
    let mut deadline = None;
    let mut clear = true;
    let mut last_size = None;
    let mut resize_generation = 0_u64;
    type Rendered = (Option<Instant>, u64, Raster, Arc<Frame>);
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
                if stream {
                    pending = last_frame.clone();
                }
            }
            changed = frames.changed() => {
                changed.map_err(|_| DISCONNECTED)?;
                pending = frames.borrow_and_update().clone();
                if stream {
                    last_frame = pending.clone();
                    if pending.is_none() {
                        resize_generation += 1;
                        jobs.abort_all();
                        clear = true;
                        bounded_write(CLEAR_LIMIT, write_bytes(terminal, RECONNECTING)).await?;
                    }
                } else if let Some(frame) = &pending {
                    deadline = Some(frame.received + options.stale);
                }
            }
            Some(result) = jobs.join_next() => {
                let Ok(Some((expires, generation, (size, image), frame))) = result else {
                    continue;
                };
                if expires.is_some_and(|at| Instant::now() >= at) || generation != resize_generation {
                    continue;
                }
                let prefix = if clear || last_size != Some(size) { CLEAR } else { HOME };
                let operation = async {
                    write_bytes(terminal, prefix).await?;
                    if let FramePixels::Jpeg { time, .. } = &frame.pixels {
                        let status = format!("[{}] Last frame", time.format("%H:%M:%S"));
                        write_bytes(terminal, status.as_bytes()).await?;
                        write_bytes(terminal, b"\x1b[2;1H").await?;
                    }
                    write_bytes(terminal, &image).await
                };
                // Recheck age before drawing and cancel even a partial DCS
                // at the frame's own deadline.
                next_render = Instant::now() + interval;
                let output_deadline = expires.unwrap_or_else(|| Instant::now() + WRITE_LIMIT * 2);
                match timeout_at(output_deadline, bounded_write(WRITE_LIMIT, operation)).await {
                    Ok(result) => result?,
                    Err(_) => {
                        bounded_write(CLEAR_LIMIT, write_bytes(terminal, PAUSED)).await?;
                        if deadline.is_some_and(|deadline| deadline <= output_deadline) {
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
                let expires = (!stream).then_some(frame.received + options.stale);
                if expires.is_some_and(|at| Instant::now() >= at) {
                    continue;
                }
                let generation = resize_generation;
                jobs.spawn(async move {
                    let size = terminal_size(fd, options.cell, u16::from(stream)).await?;
                    tokio::task::spawn_blocking(move || {
                        let raster = render(&frame, size)?;
                        Some((expires, generation, raster, frame))
                    }).await.ok()?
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
    fn stream_view_sparse_sixel_has_no_undefined_registers() {
        let image = RgbImage::from_fn(2, 1, |x, _| image::Rgb([x as u8 * 255; 3]));
        let encoded = sixel(&image);
        let text = std::str::from_utf8(&encoded).unwrap();
        let registers: Vec<_> = text
            .split('#')
            .skip(1)
            .filter_map(|command| command.split_once(";2;"))
            .map(|(index, _)| index.parse::<usize>().unwrap())
            .collect();
        assert_eq!(registers, [0, 1]);
        let decoded = icy_sixel::SixelImage::decode(&encoded).unwrap();
        assert_eq!(&decoded.pixels[..8], &[0, 0, 0, 255, 255, 255, 255, 255]);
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
    async fn stream_view_switch_uses_fresh_tickets_and_stops_on_auth_failure() {
        use crate::native::stream::TERMINAL_TICKET_HEADER;
        use serde_json::json;
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let request = |ticket: &str| {
            response_request(crate::connection::Response {
                success: true,
                data: Some(json!({"enabled": true, "port": port, "terminalTicket": ticket})),
                ..Default::default()
            })
        };
        let first = "1".repeat(32);
        let second = "2".repeat(32);
        let endpoint = request(&first).unwrap();
        let mut responses = [
            Err(LookupFailure::RetainedTargetUnavailable),
            Err(LookupFailure::RetainedTargetChanged),
            request(&second),
            Err(LookupFailure::Auth),
        ]
        .into_iter();
        let (tx, mut rx) = watch::channel::<Option<Arc<Frame>>>(None);
        let (_stop, shutdown) = oneshot::channel();
        let server = async {
            for (ticket, frame) in [(first, "first"), (second, "second")] {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket =
                    tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, res: Response| {
                        assert_eq!(req.headers()[TERMINAL_TICKET_HEADER], ticket);
                        Ok(res)
                    })
                    .await
                    .unwrap();
                socket
                    .send(Message::Text(
                        json!({"type":"frame", "data":frame}).to_string(),
                    ))
                    .await
                    .unwrap();
                let displayed = rx.wait_for(Option::is_some).await.unwrap().clone().unwrap();
                assert!(
                    matches!(&displayed.pixels, FramePixels::Jpeg { data, .. } if data == frame)
                );
                socket.send(Message::Close(None)).await.unwrap();
                drop(rx.wait_for(Option::is_none).await.unwrap());
            }
        };
        timeout(Duration::from_secs(8), async {
            let (result, ()) = tokio::join!(
                follow_stream(
                    endpoint,
                    tx,
                    || std::future::ready(responses.next().unwrap()),
                    shutdown
                ),
                server,
            );
            assert_eq!(result.unwrap_err(), "stream view: auth");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stream_view_pongs_keep_a_quiet_socket_open_until_idle() {
        use serde_json::json;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let endpoint = viewer_request(&json!({
            "enabled": true,
            "port": listener.local_addr().unwrap().port(),
        }))
        .unwrap();
        let (frames, _rx) = watch::channel(None);
        let (_stop, mut shutdown) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
            // Stay connected for longer than one idle window with only pongs.
            for _ in 0..5 {
                assert!(matches!(websocket.next().await, Some(Ok(Message::Ping(_)))));
                websocket.flush().await.unwrap();
            }
            // Hold the underlying connection open without reading further pings.
            // Dropping the TCP socket would test EOF instead of idle detection.
            let _ = wait.await;
        };
        let client = async {
            let result = connect_and_read(
                endpoint,
                &frames,
                Duration::from_millis(75),
                Duration::from_millis(300),
                &mut shutdown,
            )
            .await;
            release.send(()).unwrap();
            assert_eq!(result, Err(DISCONNECTED));
        };
        timeout(Duration::from_secs(4), async {
            tokio::join!(server, client);
        })
        .await
        .unwrap();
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

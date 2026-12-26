//! Read root pixels from a local X11 socket using an explicit authority file.

use super::{DesktopOptions, Frame, FramePixels, CONNECTION_LIMIT};
use image::{Rgb, RgbImage};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::image::{Image, PixelLayout};
use x11rb::protocol::xproto::{ConnectionExt, VisualClass, Window};
use x11rb::reexports::x11rb_protocol::{parse_display::ConnectAddress, xauth::Family};
use x11rb::rust_connection::{DefaultStream, RustConnection, Stream};

pub(super) const DISCONNECTED: &str = "desktop_view_display_disconnected";
const UNSUPPORTED_VISUAL: &str = "desktop_view_unsupported_visual";
const AUTHORITY_UNREADABLE: &str = "desktop_view_xauthority_unreadable";
const AUTHORITY_SYMLINK: &str = "desktop_view_xauthority_symlink";
const COOKIE_NAME: &[u8] = b"MIT-MAGIC-COOKIE-1";

fn check_authority(metadata: &Metadata, uid: u32) -> Result<(), &'static str> {
    if metadata.is_symlink() {
        return Err(AUTHORITY_SYMLINK);
    }
    if !metadata.is_file() {
        return Err("desktop_view_xauthority_not_regular");
    }
    if metadata.uid() != uid {
        return Err("desktop_view_xauthority_wrong_owner");
    }
    Ok(())
}

fn open_authority(path: &Path) -> Result<File, &'static str> {
    let uid = unsafe { libc::getuid() };
    check_authority(
        &fs::symlink_metadata(path).map_err(|_| AUTHORITY_UNREADABLE)?,
        uid,
    )?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                AUTHORITY_SYMLINK
            } else {
                AUTHORITY_UNREADABLE
            }
        })?;
    // Validate the opened inode too, in case the path changed after the first check.
    check_authority(&file.metadata().map_err(|_| AUTHORITY_UNREADABLE)?, uid)?;
    Ok(file)
}

fn read_u16(reader: &mut impl Read) -> io::Result<u16> {
    let mut bytes = [0; 2];
    reader.read_exact(&mut bytes)?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_field(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut field = vec![0; usize::from(read_u16(reader)?)];
    reader.read_exact(&mut field)?;
    Ok(field)
}

fn authority_cookie(
    mut reader: impl BufRead,
    local_address: &[u8],
    display: u16,
) -> io::Result<Option<Vec<u8>>> {
    let display = display.to_string();
    let mut wildcard = None;
    while !reader.fill_buf()?.is_empty() {
        let family = Family::from(read_u16(&mut reader)?);
        let address = read_field(&mut reader)?;
        let number = read_field(&mut reader)?;
        let name = read_field(&mut reader)?;
        let cookie = read_field(&mut reader)?;
        if number != display.as_bytes() || name != COOKIE_NAME || cookie.len() != 16 {
            continue;
        }
        if family == Family::LOCAL && address == local_address {
            return Ok(Some(cookie));
        }
        if family == Family::WILD && wildcard.is_none() {
            wildcard = Some(cookie);
        }
    }
    Ok(wildcard)
}

/// Use only the local display and cookie from the validated authority file.
pub(super) fn connect<S: Stream>(
    options: &DesktopOptions,
    wrap: impl FnOnce(DefaultStream) -> S,
) -> Result<RustConnection<S>, &'static str> {
    let authority = open_authority(&options.authority)?;
    // Construct the Unix socket address from the validated display number.
    // The normal x11rb connect helper would also consult ambient authority.
    let address = ConnectAddress::Socket(format!("/tmp/.X11-unix/X{}", options.display));
    let (stream, (_, local_address)) =
        DefaultStream::connect(&address).map_err(|_| "desktop_view_display_unavailable")?;
    let cookie = authority_cookie(BufReader::new(authority), &local_address, options.display)
        .map_err(|_| "desktop_view_xauthority_invalid")?
        .ok_or("desktop_view_xauthority_no_matching_cookie")?;
    RustConnection::connect_to_stream_with_auth_info(wrap(stream), 0, COOKIE_NAME.to_vec(), cookie)
        .map_err(|_| "desktop_view_display_setup_failed")
}

struct Capture {
    connection: RustConnection,
    root: Window,
    pixels: PixelLayout,
}

impl Capture {
    fn connect(options: DesktopOptions) -> Result<Self, &'static str> {
        let connection = connect(&options, |stream| stream)?;
        let screen = &connection.setup().roots[0];
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| {
                visual.visual_id == screen.root_visual && visual.class == VisualClass::TRUE_COLOR
            })
            .ok_or(UNSUPPORTED_VISUAL)?;
        let pixels = PixelLayout::from_visual_type(*visual).map_err(|_| UNSUPPORTED_VISUAL)?;
        let root = screen.root;
        Ok(Self {
            connection,
            root,
            pixels,
        })
    }

    fn frame(&self) -> Result<RgbImage, &'static str> {
        let geometry = self
            .connection
            .get_geometry(self.root)
            .map_err(|_| DISCONNECTED)?
            .reply()
            .map_err(capture_error)?;
        let (width, height) = (geometry.width, geometry.height);
        // Match the renderer's JPEG dimension limit before requesting a frame.
        if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
            return Err("desktop_view_unsupported_frame_size");
        }
        let (image, _) =
            Image::get(&self.connection, self.root, 0, 0, width, height).map_err(capture_error)?;
        Ok(to_rgb(&image, self.pixels))
    }
}

fn capture_error(error: ReplyError) -> &'static str {
    match error {
        ReplyError::ConnectionError(_) => DISCONNECTED,
        ReplyError::X11Error(_) => "desktop_view_capture_failed",
    }
}

fn to_rgb(image: &Image<'_>, layout: PixelLayout) -> RgbImage {
    RgbImage::from_fn(image.width().into(), image.height().into(), |x, y| {
        let (r, g, b) = layout.decode(image.get_pixel(x as u16, y as u16));
        Rgb([(r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8])
    })
}

pub(super) async fn capture(
    options: DesktopOptions,
    fps: u64,
    frames: watch::Sender<Option<Arc<Frame>>>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<(), &'static str> {
    let connecting = tokio::task::spawn_blocking(move || Capture::connect(options));
    let mut source = tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(()),
        result = timeout(CONNECTION_LIMIT, connecting) => {
            result.map_err(|_| "desktop_view_display_setup_timeout")?.map_err(|_| DISCONNECTED)??
        }
    };
    let mut ticks = interval(Duration::from_secs_f64(1.0 / fps as f64));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            _ = ticks.tick() => {}
        }
        let read = tokio::task::spawn_blocking(move || {
            let pixels = source.frame()?;
            Ok::<_, &'static str>((source, pixels))
        });
        let (next_source, pixels) = tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            result = read => result.map_err(|_| DISCONNECTED)??,
        };
        source = next_source;
        frames.send_replace(Some(Arc::new(Frame {
            received: Instant::now(),
            pixels: FramePixels::Rgb(pixels),
        })));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;
    use std::io::Cursor;
    use std::os::unix::fs::symlink;
    use x11rb::image::{BitsPerPixel, ColorComponent, ImageOrder, ScanlinePad};

    #[test]
    fn x11_desktop_view_authority_file_refusals() {
        let dir = std::env::temp_dir().join(format!("desktop-view-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let authority = dir.join("authority");
        File::create(&authority).unwrap();
        let link = dir.join("symlink");
        symlink(&authority, &link).unwrap();

        let opened = open_authority(&authority).unwrap();
        let metadata = opened.metadata().unwrap();
        assert_eq!(open_authority(&link).unwrap_err(), AUTHORITY_SYMLINK);
        assert_eq!(
            open_authority(&dir).unwrap_err(),
            "desktop_view_xauthority_not_regular"
        );
        assert_eq!(
            open_authority(&dir.join("missing")).unwrap_err(),
            AUTHORITY_UNREADABLE
        );
        assert_eq!(
            check_authority(&metadata, metadata.uid() ^ 1),
            Err("desktop_view_xauthority_wrong_owner")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn x11_desktop_view_uses_only_a_matching_local_authority_record() {
        let mut entries = Vec::new();
        for (family, address, number, cookie) in [
            (65535_u16, &b""[..], &b"7"[..], &[1_u8; 16]),
            (256, &b"elsewhere"[..], &b"7"[..], &[2; 16]),
            (256, &b"local"[..], &b"8"[..], &[3; 16]),
            (256, &b"local"[..], &b"7"[..], &[4; 16]),
        ] {
            entries.extend(family.to_be_bytes());
            for field in [address, number, COOKIE_NAME, cookie] {
                entries.extend((field.len() as u16).to_be_bytes());
                entries.extend(field);
            }
        }
        assert_eq!(
            authority_cookie(Cursor::new(&entries), b"local", 7).unwrap(),
            Some(vec![4; 16])
        );
        assert_eq!(
            authority_cookie(Cursor::new(&entries), b"other", 7).unwrap(),
            Some(vec![1; 16])
        );
        assert_eq!(
            authority_cookie(Cursor::new(&entries), b"local", 9).unwrap(),
            None
        );
        assert!(authority_cookie(Cursor::new(&entries[..entries.len() - 1]), b"local", 7).is_err());
    }

    #[test]
    fn x11_desktop_view_rgb_renders_and_decodes() {
        let row = [0, 0, 255, 0, 0, 0, 255, 0, 0, 255, 0, 0, 0, 255, 0, 0];
        let image = Image::new(
            4,
            4,
            ScanlinePad::Pad32,
            24,
            BitsPerPixel::B32,
            ImageOrder::LsbFirst,
            Cow::Owned(row.repeat(4)),
        )
        .unwrap();
        let layout = PixelLayout::new(
            ColorComponent::new(8, 16).unwrap(),
            ColorComponent::new(8, 8).unwrap(),
            ColorComponent::new(8, 0).unwrap(),
        );
        let pixels = to_rgb(&image, layout);
        assert_eq!(pixels.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(pixels.get_pixel(3, 3).0, [0, 255, 0]);
        let frame = Frame {
            received: Instant::now(),
            pixels: FramePixels::Rgb(pixels),
        };
        let (size, sixel) = super::super::render(&frame, (4, 6)).unwrap();
        assert_eq!(size, (4, 4));
        assert_eq!(
            sixel,
            include_bytes!("../../../tests/fixtures/stream_view_4x4.six")
        );
        let decoded = icy_sixel::SixelImage::decode(&sixel).unwrap();
        assert_eq!((decoded.width, decoded.height), (4, 6));
    }
}

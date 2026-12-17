//! Local synthetic stream fixture, shared by the example and the binary tests.
use base64::Engine;
use serde_json::{json, Value};
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::mpsc;
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

pub const SESSION: &str = "test-s0";

pub struct Fixture {
    pub root: PathBuf,
    pub port: u16,
    pub requests: mpsc::UnboundedReceiver<Value>,
    pub stream: TcpListener,
}

impl Fixture {
    pub async fn new(viewer: &Path) -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("ab-s0-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root)?;
        let daemon = UnixListener::bind(root.join(format!("{SESSION}.sock")))?;
        let stream = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = stream.local_addr()?.port();
        std::fs::write(root.join(format!("{SESSION}.token")), "synthetic-token")?;
        std::fs::write(
            root.join(format!("{SESSION}.version")),
            env!("CARGO_PKG_VERSION"),
        )?;
        let mut reader = io::BufReader::with_capacity(64 * 1024, std::fs::File::open(viewer)?);
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        loop {
            let bytes = reader.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            digest.update(bytes);
            let count = bytes.len();
            reader.consume(count);
        }
        std::fs::write(
            root.join(format!("{SESSION}.sha256")),
            hex::encode(digest.finish().as_ref()),
        )?;
        std::fs::write(root.join(format!("{SESSION}.stream")), port.to_string())?;
        std::fs::write(root.join("daemon-config.json"), b"{}\n")?;
        let (tx, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((connection, _)) = daemon.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut connection = BufReader::new(connection);
                    let mut line = String::new();
                    if connection.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(command) = serde_json::from_str::<Value>(&line) else {
                        return;
                    };
                    let response = json!({
                        "id": command["id"],
                        "success": command["action"] == "stream_status",
                        "data": {"enabled": true, "port": port, "connected": true, "screencasting": false}
                    });
                    let _ = tx.send(command);
                    let _ = connection
                        .write_all(format!("{response}\n").as_bytes())
                        .await;
                });
            }
        });
        Ok(Self {
            root,
            port,
            requests,
            stream,
        })
    }

    pub async fn accept(&self) -> Result<WebSocketStream<tokio::net::TcpStream>, String> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (stream, _) = self
                .stream
                .accept()
                .await
                .map_err(|error| format!("fixture TCP accept failed: {error}"))?;
            tokio_tungstenite::accept_async(stream)
                .await
                .map_err(|error| format!("fixture WebSocket handshake failed: {error}"))
        })
        .await
        .map_err(|_| {
            "viewer did not connect and complete its WebSocket handshake within 5 s".to_string()
        })?
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn colors(index: u8) -> [[u8; 3]; 4] {
    let colors = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]];
    std::array::from_fn(|quadrant| colors[(quadrant + usize::from(index)) % colors.len()])
}

pub fn frame(index: u8) -> Message {
    let colors = colors(index);
    let mut pixels = Vec::new();
    for y in 0..72 {
        for x in 0..128 {
            pixels.extend(colors[usize::from(x >= 64) + 2 * usize::from(y >= 36)]);
        }
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode(&pixels, 128, 72, image::ExtendedColorType::Rgb8)
        .unwrap();
    Message::Text(
        json!({
            "type": "frame",
            "data": base64::engine::general_purpose::STANDARD.encode(jpeg),
            "metadata": {"deviceWidth": 128, "deviceHeight": 72}
        })
        .to_string(),
    )
}

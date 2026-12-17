//! Run a synthetic fixture for manual Sixel viewing in a separate terminal.

#[cfg(unix)]
#[path = "support/stream_fixture.rs"]
mod fixture;

#[cfg(unix)]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !args.is_empty() && args != ["--session", fixture::SESSION] {
        panic!("usage: stream_fixture [--session test-s0]");
    }
    let viewer = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("agent-browser");
    let fixture = fixture::Fixture::new(&viewer)
        .await
        .expect("build the viewer first with cargo build -p agent-browser --bin agent-browser");
    eprintln!("In another pane, with Sixel enabled:");
    eprintln!(
        "env -i HOME={} PATH=\"$PATH\" TERM=\"$TERM\" TMUX=\"$TMUX\" TMUX_PANE=\"$TMUX_PANE\" AGENT_BROWSER_RUNTIME_HOST=0 AGENT_BROWSER_SOCKET_DIR={} {} --session test-s0 stream view",
        shell_path(&fixture.root), shell_path(&fixture.root), shell_path(&viewer)
    );
    let _ = (&fixture.port, &fixture.requests);
    play(fixture).await;
}

#[cfg(unix)]
fn shell_path(path: &std::path::Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
use futures_util::{SinkExt, StreamExt};
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use tokio_tungstenite::tungstenite::Message;

#[cfg(unix)]
async fn play(fixture: fixture::Fixture) {
    let mut socket = fixture.accept().await.expect("synthetic viewer connection");
    let mut index = 0;
    let mut ticks = tokio::time::interval(Duration::from_millis(350));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            message = socket.next() => match message {
                Some(Ok(Message::Close(_))) => {
                    let _ = socket.flush().await;
                    return;
                }
                None | Some(Err(_)) => return,
                _ => {}
            },
            _ = ticks.tick() => {
                if socket.send(fixture::frame(index)).await.is_err() {
                    return;
                }
                index = (index + 1) % 3;
            }
        }
    }
}

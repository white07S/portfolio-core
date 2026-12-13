//! A loopback TCP link to a service that a test can cut, or silence in one direction.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Open,
    /// Requests arrive, replies are lost.
    Deaf,
    Cut,
}

pub(crate) struct Link {
    pub(crate) port: u16,
    mode: watch::Sender<Mode>,
    _accept: JoinSet<()>,
}

impl Link {
    pub(crate) async fn to(upstream: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (mode, watched) = watch::channel(Mode::Open);
        let mut accept = JoinSet::new();
        accept.spawn(async move {
            let mut pipes = JoinSet::new();
            loop {
                let (client, _) = listener.accept().await.unwrap();
                if *watched.borrow() != Mode::Cut {
                    let server = TcpStream::connect(upstream.as_str()).await.unwrap();
                    pipes.spawn(pipe(client, server, watched.clone()));
                }
            }
        });
        Self {
            port,
            mode,
            _accept: accept,
        }
    }

    /// Drop every connection and refuse new ones until `restore`.
    pub(crate) fn cut(&self) {
        self.mode.send_replace(Mode::Cut);
    }

    pub(crate) fn lose_replies(&self) {
        self.mode.send_replace(Mode::Deaf);
    }

    pub(crate) fn restore(&self) {
        self.mode.send_replace(Mode::Open);
    }
}

async fn pipe(client: TcpStream, server: TcpStream, mut mode: watch::Receiver<Mode>) {
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let replies = mode.clone();
    let requests = tokio::io::copy(&mut from_client, &mut to_server);
    let answers = async {
        let mut bytes = [0; 4096];
        loop {
            let Ok(count @ 1..) = from_server.read(&mut bytes).await else {
                return;
            };
            if *replies.borrow() == Mode::Open && to_client.write_all(&bytes[..count]).await.is_err() {
                return;
            }
        }
    };
    // A connection that lost bytes cannot carry its protocol again: close it on the next change.
    let changed = async {
        let mut was_deaf = false;
        loop {
            let now = *mode.borrow_and_update();
            if now == Mode::Cut || (was_deaf && now == Mode::Open) {
                return;
            }
            was_deaf |= now == Mode::Deaf;
            if mode.changed().await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        _ = requests => {}
        () = answers => {}
        () = changed => {}
    }
}

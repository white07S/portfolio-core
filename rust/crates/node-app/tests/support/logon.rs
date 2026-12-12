use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

pub(crate) async fn accept(listener: &UnixListener) -> UnixStream {
    let (mut peer, _) = listener.accept().await.unwrap();
    let mut line = String::new();
    BufReader::new(&mut peer).read_line(&mut line).await.unwrap();
    let mut logon: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(logon["35"], "A");
    logon["49"] = json!("connector");
    logon["56"] = json!("node");
    peer.write_all(format!("{logon}\n").as_bytes()).await.unwrap();
    peer
}

//! The Wi-Fi link AirDrop runs over. `fileshare-awdl` (a crate next to this
//! one) runs it, because sending raw Wi-Fi frames takes privileges that
//! FileShare doesn't have and shouldn't: a service that systemd starts for each
//! connection to its socket, and that stops when the connection closes.

use crate::ble::{self, Advertising};
use async_trait::async_trait;
use serde::Deserialize;
use std::{
    io,
    net::{Ipv6Addr, SocketAddrV6},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::UnixStream,
    sync::watch,
    task::JoinHandle,
    time::timeout,
};

const SOCKET: &str = "/run/fileshare-awdl.sock";
/// Where Apple's devices take files.
const APPLE_PORT: u16 = 8770;
/// Where we do; firewalls have to let it in on `awdl0`.
pub const PORT: u16 = 8771;
const APPLE: u16 = 0x004c;

/// What stands between this computer and AirDrop, if anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Probe {
    /// The Wi-Fi interface it uses.
    pub station: Option<String>,
    /// The channel of its network, where devices have to come to be reached.
    pub channel: Option<u8>,
    /// It can visit other channels, for a sixteenth of a second at a time.
    pub visits: bool,
    /// Why it can't be used now.
    pub problem: Option<String>,
    /// The service's version, if it's there.
    pub version: Option<String>,
}

#[async_trait]
pub trait Radio: Send + Sync + 'static {
    async fn probe(&self) -> Probe;
    /// Bring the link up. It goes down when dropped.
    async fn up(&self) -> io::Result<Arc<dyn Link>>;
    /// Make Apple devices nearby turn AirDrop on, until dropped: they listen
    /// for it over Bluetooth LE only.
    async fn wake(&self) -> io::Result<Advertising>;
}

pub trait Link: Send + Sync + 'static {
    /// Where to listen: our address on the link, and its interface.
    fn address(&self) -> SocketAddrV6;
    /// Where the devices on the link would take files.
    fn peers(&self) -> Vec<SocketAddrV6>;
    fn alive(&self) -> bool;
}

/// What the service says, a line each.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Said {
    Probe(Probe),
    Up { index: u32, address: Ipv6Addr },
    Peers(Vec<Ipv6Addr>),
    Failed(String),
}

type Talk = Lines<BufReader<UnixStream>>;

async fn ask(what: &str) -> io::Result<(Talk, Said)> {
    let mut stream = UnixStream::connect(SOCKET)
        .await
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                io::Error::other("AirDrop isn't set up on this computer yet.")
            }
            io::ErrorKind::PermissionDenied => {
                io::Error::other("This account may not use FileShare's radio service.")
            }
            _ => e,
        })?;
    stream.write_all(format!("{what}\n").as_bytes()).await?;
    let mut lines = BufReader::new(stream).lines();
    let said = timeout(Duration::from_secs(10), next(&mut lines)).await;
    let said =
        said.map_err(|_| io::Error::other("FileShare's radio service doesn't answer."))??;
    Ok((lines, said))
}

async fn next(lines: &mut Talk) -> io::Result<Said> {
    let line = lines.next_line().await?;
    let line = line.ok_or_else(|| io::Error::other("FileShare's radio service stopped."))?;
    match serde_json::from_str(&line).map_err(io::Error::other)? {
        Said::Failed(why) => Err(io::Error::other(why)),
        said => Ok(said),
    }
}

pub struct Service;

#[async_trait]
impl Radio for Service {
    async fn probe(&self) -> Probe {
        let problem = match ask("probe").await {
            Ok((_, Said::Probe(p))) => return p,
            Ok(_) => "FileShare's radio service is of another version.".into(),
            Err(e) => e.to_string(),
        };
        Probe {
            problem: Some(problem),
            ..Probe::default()
        }
    }

    async fn up(&self) -> io::Result<Arc<dyn Link>> {
        let (mut lines, Said::Up { index, address }) = ask("up").await? else {
            return Err(io::Error::other(
                "FileShare's radio service is of another version.",
            ));
        };
        let (tx, peers) = watch::channel(Vec::new());
        let reader = tokio::spawn(async move {
            loop {
                match next(&mut lines).await {
                    Ok(Said::Peers(now)) => {
                        tx.send_replace(now);
                    }
                    Ok(_) => {}
                    Err(e) => return tracing::info!(error = %e, "AirDrop's link is gone"),
                }
            }
        });
        let address = SocketAddrV6::new(address, PORT, 0, index);
        Ok(Arc::new(Awdl {
            address,
            peers,
            reader,
        }))
    }

    async fn wake(&self) -> io::Result<Advertising> {
        // AirDrop, 18 bytes, version 3, and none of the hashes by which
        // someone's contacts would know them.
        let tag: [u8; 3] = crate::random()?;
        let mut data = vec![0x05, 0x12, 0x40, tag[0], tag[1], tag[2], 0, 0, 0, 0, 3];
        data.resize(20, 0);
        ble::advertise(APPLE, data, 100).await
    }
}

/// The connection lives in the reader: dropping this closes it.
struct Awdl {
    address: SocketAddrV6,
    peers: watch::Receiver<Vec<Ipv6Addr>>,
    reader: JoinHandle<()>,
}

impl Drop for Awdl {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Link for Awdl {
    fn address(&self) -> SocketAddrV6 {
        self.address
    }

    fn peers(&self) -> Vec<SocketAddrV6> {
        let at = |ip: &Ipv6Addr| SocketAddrV6::new(*ip, APPLE_PORT, 0, self.address.scope_id());
        self.peers.borrow().iter().map(at).collect()
    }

    fn alive(&self) -> bool {
        !self.reader.is_finished()
    }
}

//! Telling Apple devices on the link that this computer takes files: the
//! mDNS records of one `_airdrop._tcp` service. The system's mDNS responder
//! doesn't do, as they need repeating: a phone is on our channel only part
//! of the time.

use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io,
    net::{Ipv6Addr, SocketAddrV6},
    time::Duration,
};
use tokio::{net::UdpSocket, task::JoinHandle, time::sleep};

const PORT: u16 = 5353;
const GROUP: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
/// Links, DVZip, files of several kinds in one go, `/Discover`.
const FLAGS: u32 = 0x001 | 0x002 | 0x008 | 0x080;
const COPIES: usize = 4;
const APART: Duration = Duration::from_millis(20);
const EVERY: Duration = Duration::from_secs(3);

/// The records, as one DNS message. They last `ttl` seconds; 0 takes them
/// back.
fn records(id: &str, at: SocketAddrV6, ttl: u32) -> Vec<u8> {
    fn name(labels: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for l in labels {
            out.push(l.len() as u8);
            out.extend(l.as_bytes());
        }
        out.push(0);
        out
    }
    let service = name(&["_airdrop", "_tcp", "local"]);
    let instance = name(&[id, "_airdrop", "_tcp", "local"]);
    let host = name(&[&format!("fileshare-{id}"), "local"]);
    let txt = format!("flags={FLAGS}");
    let mut srv = vec![0; 4];
    srv.extend(at.port().to_be_bytes());
    srv.extend(&host);
    let mut text = vec![txt.len() as u8];
    text.extend(txt.as_bytes());

    // An authoritative answer: four records.
    let mut out = vec![0, 0, 0x84, 0, 0, 0, 0, 4, 0, 0, 0, 0];
    // Everything but the shared pointer replaces what was known before.
    const ONLY: u16 = 0x8001;
    let mut put = |owner: &[u8], kind: u16, class: u16, data: &[u8]| {
        out.extend(owner);
        out.extend(kind.to_be_bytes());
        out.extend(class.to_be_bytes());
        out.extend(ttl.to_be_bytes());
        out.extend((data.len() as u16).to_be_bytes());
        out.extend(data);
    };
    put(&service, 12, 1, &instance);
    put(&instance, 33, ONLY, &srv);
    put(&instance, 16, ONLY, &text);
    put(&host, 28, ONLY, &at.ip().octets());
    out
}

/// Published until stopped.
pub struct Announcement {
    task: JoinHandle<()>,
    socket: std::sync::Arc<UdpSocket>,
    goodbye: Vec<u8>,
    group: SocketAddrV6,
}

impl Announcement {
    pub fn new(id: &str, at: SocketAddrV6) -> io::Result<Self> {
        let scope = at.scope_id();
        let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_only_v6(true)?;
        socket.set_reuse_address(true)?;
        socket.set_reuse_port(true)?;
        socket.bind(&SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, PORT, 0, 0).into())?;
        socket.join_multicast_v6(&GROUP, scope)?;
        socket.set_multicast_if_v6(scope)?;
        socket.set_multicast_hops_v6(255)?;
        socket.set_multicast_loop_v6(false)?;
        socket.set_nonblocking(true)?;
        let socket = std::sync::Arc::new(UdpSocket::from_std(socket.into())?);
        let group = SocketAddrV6::new(GROUP, PORT, 0, scope);
        let (here, message) = (socket.clone(), records(id, at, 120));
        let task = tokio::spawn(async move {
            let mut buf = [0; 9000];
            loop {
                burst(&here, &message, group).await;
                let asked = async {
                    loop {
                        match here.recv_from(&mut buf).await {
                            Ok((n, from)) if asks(&buf[..n]) && on(from, scope) => return,
                            Ok(_) => {}
                            Err(_) => sleep(EVERY).await,
                        }
                    }
                };
                tokio::select! {
                    () = asked => {}
                    () = sleep(EVERY) => {}
                }
            }
        });
        Ok(Self {
            task,
            socket,
            goodbye: records(id, at, 0),
            group,
        })
    }

    /// Say goodbye, or phones go on showing us.
    pub async fn stop(self) {
        self.task.abort();
        burst(&self.socket, &self.goodbye, self.group).await;
    }
}

impl Drop for Announcement {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn burst(socket: &UdpSocket, message: &[u8], to: SocketAddrV6) {
    for _ in 0..COPIES {
        let _ = socket.send_to(message, to).await;
        sleep(APART).await;
    }
}

fn on(from: std::net::SocketAddr, scope: u32) -> bool {
    matches!(from, std::net::SocketAddr::V6(a) if a.scope_id() == scope)
}

/// A question about AirDrop. The answer is all there is to say.
fn asks(message: &[u8]) -> bool {
    let query = message.get(2).is_some_and(|flags| flags & 0x80 == 0);
    query
        && message
            .windows(9)
            .any(|w| w.eq_ignore_ascii_case(b"\x08_airdrop"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_name_the_service_and_questions_are_told_from_answers() {
        let at = SocketAddrV6::new("fe80::1".parse().unwrap(), 8771, 0, 3);
        let r = records("0a1b2c3d4e5f", at, 120);
        let has = |b: &[u8]| r.windows(b.len()).any(|w| w == b);
        assert!(has(b"\x0c0a1b2c3d4e5f\x08_airdrop\x04_tcp\x05local\0"));
        assert!(has(b"\x09flags=139"));
        assert!(has(&8771u16.to_be_bytes()) && has(&at.ip().octets()));
        assert!(!asks(&r));
        let mut question = r;
        question[2] = 0;
        assert!(asks(&question));
        assert!(!asks(b"\0"));
    }
}

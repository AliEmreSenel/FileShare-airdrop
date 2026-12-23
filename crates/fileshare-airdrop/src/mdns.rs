//! Telling Apple devices on the link that this computer takes files: the
//! mDNS records of one `_airdrop._tcp` service. The system's mDNS responder
//! doesn't do, as they need repeating: a phone is on our channel only part
//! of the time.

use fileshare_module::{open, Open, Stream};
use std::{
    io,
    net::{Ipv6Addr, SocketAddrV6},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, WriteHalf},
    sync::Mutex,
    task::JoinHandle,
    time::sleep,
};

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
    group: Group,
    goodbye: Vec<u8>,
}

/// Datagrams to everyone on the link, each after its length.
type Group = Arc<Mutex<WriteHalf<Stream>>>;

impl Announcement {
    pub async fn new(id: &str, at: SocketAddrV6) -> io::Result<Self> {
        let group = Open::Multicast {
            group: GROUP.into(),
            port: PORT,
            interface: at.scope_id(),
        };
        let (mut heard, group) = tokio::io::split(open(&group).await?);
        let group = Arc::new(Mutex::new(group));
        let (here, message) = (group.clone(), records(id, at, 120));
        let task = tokio::spawn(async move {
            let asked = tokio::sync::Notify::new();
            let listen = async {
                let mut buf = vec![0; usize::from(u16::MAX)];
                while let Ok(len) = heard.read_u16().await {
                    let said = &mut buf[..usize::from(len)];
                    if heard.read_exact(said).await.is_err() {
                        break;
                    }
                    if asks(said) {
                        asked.notify_one();
                    }
                }
            };
            let answer = async {
                loop {
                    burst(&here, &message).await;
                    tokio::select! {
                        () = asked.notified() => {}
                        () = sleep(EVERY) => {}
                    }
                }
            };
            tokio::join!(listen, answer);
        });
        Ok(Self {
            task,
            group,
            goodbye: records(id, at, 0),
        })
    }

    /// Say goodbye, or phones go on showing us.
    pub async fn stop(self) {
        self.task.abort();
        burst(&self.group, &self.goodbye).await;
    }
}

impl Drop for Announcement {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn burst(group: &Group, message: &[u8]) {
    // In one go, so that nothing cuts it in two.
    let datagram = [&(message.len() as u16).to_be_bytes(), message].concat();
    for _ in 0..COPIES {
        let _ = group.lock().await.write_all(&datagram).await;
        sleep(APART).await;
    }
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

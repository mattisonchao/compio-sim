//! A tiny replicated register: the example of the workloads skill.
//!
//! Each server keeps one value, tagged with a version, durably on its disk.
//! Clients read and write through majorities of the servers, in two rounds
//! each (the ABD algorithm), which keeps the register linearizable while a
//! minority of servers is down or cut off:
//!
//! - a write asks a majority for their versions, then stores its value with
//!   a higher version on a majority;
//! - a read asks a majority for their values, then stores the newest one
//!   back on a majority before it returns it, so that no later read can see
//!   an older value.
//!
//! The protocol is one text request per TCP connection: `get`, answered with
//! `val <version> <writer> <value>`, and `set <version> <writer> <value>`,
//! answered with `ok` once the value, or a newer one, is durable.

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use compio::BufResult;
use compio::fs::{File, OpenOptions};
use compio::io::{AsyncReadAtExt, AsyncReadExt, AsyncWrite, AsyncWriteAtExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio::time::timeout;

/// The port servers listen on.
pub const PORT: u16 = 7000;

/// How long a client waits for one server's answer.
const RPC_TIMEOUT: Duration = Duration::from_secs(1);

/// A value with the version that orders it: a counter, then the writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Tagged {
    /// The version counter; 0 for the initial, empty register.
    pub version: u64,
    /// The client that wrote the value, to break ties.
    pub writer: u64,
    /// The value.
    pub value: u64,
}

impl Tagged {
    const SIZE: usize = 32;

    fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        for n in [self.version, self.writer, self.value, self.checksum()] {
            out.extend_from_slice(&n.to_le_bytes());
        }
        out
    }

    /// The record in `bytes`; the empty register when it is short or does
    /// not check out, as after a crash before the first sync.
    fn decode(bytes: &[u8]) -> Self {
        let word = |i: usize| {
            bytes
                .get(i * 8..i * 8 + 8)
                .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
        };
        match (word(0), word(1), word(2), word(3)) {
            (Some(version), Some(writer), Some(value), Some(sum)) => {
                let t = Self {
                    version,
                    writer,
                    value,
                };
                if t.checksum() == sum {
                    t
                } else {
                    Self::default()
                }
            }
            _ => Self::default(),
        }
    }

    fn checksum(self) -> u64 {
        (self.version ^ 0x9e37_79b9_7f4a_7c15)
            .wrapping_mul(31)
            .wrapping_add(self.writer)
            .wrapping_mul(31)
            .wrapping_add(self.value)
            ^ 0x5bd1_e995
    }

    fn parse(words: &[&str]) -> Option<Self> {
        match words {
            [version, writer, value] => Some(Self {
                version: version.parse().ok()?,
                writer: writer.parse().ok()?,
                value: value.parse().ok()?,
            }),
            _ => None,
        }
    }
}

/// The durable copy of a server's register.
struct Store {
    file: File,
}

impl Store {
    /// Opens the register file at `path` in `dir`, creating it durably.
    async fn open(dir: &str, path: &str) -> io::Result<(Self, Tagged)> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)
            .await?;
        let BufResult(res, bytes) = file.read_to_end_at(Vec::new(), 0).await;
        res?;
        let current = Tagged::decode(&bytes);
        if bytes.len() != Tagged::SIZE {
            // A record of fixed size, written in place from now on: one
            // sector, so a crash keeps it or loses it whole.
            file.write_all_at(current.encode(), 0).await.0?;
        }
        // What was read may still be only in the page cache: a crash after a
        // write and before its sync leaves it there. Make it durable before
        // serving it, or a value acknowledged on top of it could be lost.
        file.sync_all().await?;
        File::open(dir).await?.sync_all().await?;
        Ok((Self { file }, current))
    }

    async fn store(&mut self, value: Tagged) -> io::Result<()> {
        self.file.write_all_at(value.encode(), 0).await.0?;
        self.file.sync_data().await
    }
}

/// Runs a server whose register lives in the file `path` of directory
/// `dir`, until a disk operation fails.
///
/// It serves one request at a time, so a value is durable before the
/// server answers anything after it.
///
/// # Errors
///
/// Returns the error of a failed disk operation. The caller should restart
/// the server, which then serves what is durable: after a failed fsync the
/// unsynced value may be gone, and it was never acknowledged.
pub async fn serve(dir: &str, path: &str) -> io::Result<()> {
    let (mut store, mut current) = Store::open(dir, path).await?;
    let listener = TcpListener::bind(("0.0.0.0", PORT)).await?;
    loop {
        let Ok((mut conn, _)) = listener.accept().await else {
            continue;
        };
        let request = match timeout(RPC_TIMEOUT, conn.read_to_end(Vec::new())).await {
            Ok(BufResult(Ok(_), buf)) => String::from_utf8_lossy(&buf).into_owned(),
            _ => continue,
        };
        let words: Vec<&str> = request.split_whitespace().collect();
        let reply = match words.as_slice() {
            ["get"] => format!(
                "val {} {} {}",
                current.version, current.writer, current.value
            ),
            ["set", rest @ ..] => {
                let Some(value) = Tagged::parse(rest) else {
                    continue;
                };
                if value > current {
                    store.store(value).await?;
                    current = value;
                }
                "ok".to_owned()
            }
            _ => continue,
        };
        let _ = timeout(RPC_TIMEOUT, conn.write_all(reply.into_bytes())).await;
    }
}

/// Sends `request` to `server` and returns the answer.
async fn call(server: &str, request: String) -> io::Result<String> {
    let rpc = async {
        let mut conn = TcpStream::connect((server, PORT)).await?;
        conn.write_all(request.into_bytes()).await.0?;
        conn.shutdown().await?;
        let BufResult(res, buf) = conn.read_to_end(Vec::new()).await;
        res?;
        String::from_utf8(buf).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
    };
    timeout(RPC_TIMEOUT, rpc)
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

type Call<'a> = Pin<Box<dyn Future<Output = io::Result<String>> + 'a>>;

/// Sends `request` to every server and returns the first valid answers of a
/// majority. Only an answer `valid` accepts counts: a server that crashed
/// mid-request closes the connection, and its empty answer acknowledges
/// nothing.
async fn quorum(
    servers: &[String],
    request: &str,
    valid: impl Fn(&str) -> bool,
) -> io::Result<Vec<String>> {
    let need = servers.len() / 2 + 1;
    let mut calls: Vec<Option<Call<'_>>> = servers
        .iter()
        .map(|s| Some(Box::pin(call(s, request.to_owned())) as Call<'_>))
        .collect();
    let answers = Rc::new(RefCell::new(Vec::new()));
    poll_fn(|task| {
        for slot in &mut calls {
            if let Some(call) = slot
                && let Poll::Ready(res) = call.as_mut().poll(task)
            {
                *slot = None;
                if let Ok(answer) = res
                    && valid(&answer)
                {
                    answers.borrow_mut().push(answer);
                }
            }
        }
        if answers.borrow().len() >= need {
            Poll::Ready(Ok(()))
        } else if calls.iter().all(Option::is_none) {
            Poll::Ready(Err(io::Error::other("no majority answered")))
        } else {
            Poll::Pending
        }
    })
    .await?;
    Ok(answers.take())
}

/// The newest value a majority holds.
async fn newest(servers: &[String]) -> io::Result<Tagged> {
    let answers = quorum(servers, "get", |a| parse_val(a).is_some()).await?;
    answers
        .iter()
        .filter_map(|a| parse_val(a))
        .max()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
}

fn parse_val(answer: &str) -> Option<Tagged> {
    match answer.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["val", rest @ ..] => Tagged::parse(rest),
        _ => None,
    }
}

async fn store(servers: &[String], value: Tagged) -> io::Result<()> {
    let request = format!("set {} {} {}", value.version, value.writer, value.value);
    quorum(servers, &request, |a| a == "ok").await.map(drop)
}

/// Reads the register through `servers`: `None` while nothing was written.
///
/// # Errors
///
/// Fails when no majority answers in time; the read may then have stored
/// the value it saw on some servers, which is harmless.
pub async fn read(servers: &[String]) -> io::Result<Option<u64>> {
    let value = newest(servers).await?;
    store(servers, value).await?;
    Ok((value.version > 0).then_some(value.value))
}

/// Writes `value` to the register through `servers`, as client `writer`.
///
/// # Errors
///
/// Fails when no majority answers in time. The write may still have reached
/// some servers, and may show up in later reads.
pub async fn write(servers: &[String], writer: u64, value: u64) -> io::Result<()> {
    let version = newest(servers).await?.version + 1;
    store(
        servers,
        Tagged {
            version,
            writer,
            value,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::Tagged;

    #[test]
    fn records_round_trip_and_reject_damage() {
        let t = Tagged {
            version: 3,
            writer: 2,
            value: 99,
        };
        let mut bytes = t.encode();
        assert_eq!(Tagged::decode(&bytes), t);
        bytes[17] ^= 1;
        assert_eq!(Tagged::decode(&bytes), Tagged::default());
        assert_eq!(Tagged::decode(&[0; 32]), Tagged::default());
        assert_eq!(Tagged::decode(&[]), Tagged::default());
    }
}

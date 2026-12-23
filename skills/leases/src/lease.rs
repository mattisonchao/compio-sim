//! The lease lock: a server, and a client's lease.

use std::io;
use std::time::{Duration, SystemTime};

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio::time::Instant;

/// How long a lease lasts.
pub const LEASE: Duration = Duration::from_millis(300);

/// What a client keeps back, for the time its last step takes.
pub const MARGIN: Duration = Duration::from_millis(20);

/// Serves the lock on `addr`.
pub async fn serve(addr: &str) -> io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let until = std::rc::Rc::new(std::cell::Cell::new(None::<Instant>));
    loop {
        let (mut conn, _) = listener.accept().await?;
        let until = until.clone();
        compio::runtime::spawn(async move {
            let BufResult(read, _) = conn.read_exact(Vec::with_capacity(1)).await;
            if read.is_err() {
                return;
            }
            let now = Instant::now();
            let free = until.get().is_none_or(|end| now >= end);
            if free {
                until.set(Some(now + LEASE));
            }
            let _ = conn.write_all(vec![u8::from(free)]).await;
        })
        .detach();
    }
}

/// The clock a client times its lease with.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub enum Clock {
    /// The monotonic clock (`Instant`): steady, whatever the wall clock does.
    Monotonic,
    /// `SystemTime`: the mistake the skill shows. A machine's wall clock
    /// can be stepped while a lease runs, and then the lease seems longer.
    Wall,
}

enum Start {
    Monotonic(Instant),
    Wall(SystemTime),
}

/// A lease a client holds.
pub struct Lease(Start);

impl Lease {
    /// The time left to work, by the client's clock.
    #[must_use]
    pub fn remaining(&self) -> Duration {
        let elapsed = match &self.0 {
            Start::Monotonic(start) => start.elapsed(),
            Start::Wall(start) => start.elapsed().unwrap_or_default(),
        };
        LEASE.saturating_sub(elapsed + MARGIN)
    }
}

/// Asks `server` for the lock: the lease if it was free.
pub async fn acquire(server: &str, clock: Clock) -> io::Result<Option<Lease>> {
    // The lease runs from before the request leaves.
    let start = match clock {
        Clock::Monotonic => Start::Monotonic(Instant::now()),
        #[allow(clippy::disallowed_methods, reason = "the mistake the skill shows")]
        Clock::Wall => Start::Wall(SystemTime::now()),
    };
    let mut conn = TcpStream::connect(server).await?;
    conn.write_all(vec![1u8]).await.0?;
    let BufResult(read, reply) = conn.read_exact(Vec::with_capacity(1)).await;
    read?;
    let lease = Lease(start);
    Ok((reply[0] == 1 && !lease.remaining().is_zero()).then_some(lease))
}

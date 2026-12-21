//! What `getsockopt(IPPROTO_TCP, TCP_INFO)` reports for a simulated TCP
//! socket: a Linux `struct tcp_info` filled from the connection's counters.
//!
//! The simulated network neither loses nor retransmits stream packets and
//! has no congestion control, so the retransmit counts stay zero and the
//! congestion window stays at Linux's initial ten segments. Fields the
//! simulation has no model for are zero.

use std::time::Duration;

/// The size of the kernel's `struct tcp_info` (Linux 6.7 and later).
/// `getsockopt` copies as much of it as the caller's buffer holds.
const LEN: usize = 248;

/// Linux's initial congestion window, in segments.
const INITIAL_CWND: u32 = 10;

// Byte offsets of the fields the simulation fills in.
const STATE: usize = 0;
const RTT: usize = 68;
const RTTVAR: usize = 72;
const SND_CWND: usize = 80;
const TOTAL_RETRANS: usize = 100;
const BYTES_ACKED: usize = 120;
const BYTES_RECEIVED: usize = 128;
const SEGS_OUT: usize = 136;
const SEGS_IN: usize = 140;
const MIN_RTT: usize = 148;
const DATA_SEGS_IN: usize = 152;
const DATA_SEGS_OUT: usize = 156;
const DELIVERY_RATE: usize = 160;
const BYTES_SENT: usize = 200;

/// A connection's state, as `tcpi_state` numbers it (the kernel's
/// `enum tcp_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TcpState {
    Established = 1,
    SynSent = 2,
    FinWait2 = 5,
    TimeWait = 6,
    Close = 7,
    CloseWait = 8,
    Listen = 10,
}

/// What one end of a simulated TCP connection has counted.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    // When the connection was established.
    since: Duration,
    bytes_sent: u64,
    // Bytes of this end that reached the peer.
    bytes_acked: u64,
    bytes_received: u64,
    // Every packet, ACKs included, and the data packets alone.
    segs_out: u32,
    segs_in: u32,
    data_segs_out: u32,
    data_segs_in: u32,
    // The smoothed round-trip time and its variation (RFC 6298), and the
    // lowest sample, once a packet has been timed.
    srtt: Option<Duration>,
    rttvar: Duration,
    min_rtt: Duration,
}

impl Counters {
    /// The counters of a connection established at `now`.
    pub(crate) fn new(now: Duration) -> Self {
        Self {
            since: now,
            ..Self::default()
        }
    }

    /// This end sent a data packet of `len` bytes, which takes `rtt` to reach
    /// the peer and be acknowledged, if it is on its way.
    pub(crate) fn sent(&mut self, len: usize, rtt: Option<Duration>) {
        self.bytes_sent += len as u64;
        self.segs_out = self.segs_out.wrapping_add(1);
        self.data_segs_out = self.data_segs_out.wrapping_add(1);
        if let Some(rtt) = rtt {
            self.sample(rtt);
        }
    }

    /// A data packet of `len` bytes from the peer arrived, and this end
    /// acknowledged it.
    pub(crate) fn received(&mut self, len: usize) {
        self.bytes_received += len as u64;
        self.segs_in = self.segs_in.wrapping_add(1);
        self.data_segs_in = self.data_segs_in.wrapping_add(1);
        self.segs_out = self.segs_out.wrapping_add(1);
    }

    /// `len` bytes of this end reached the peer, and its ACK came back.
    pub(crate) fn acked(&mut self, len: usize) {
        self.bytes_acked += len as u64;
        self.segs_in = self.segs_in.wrapping_add(1);
    }

    /// Folds a round-trip sample into the smoothed estimate, as RFC 6298
    /// does.
    fn sample(&mut self, rtt: Duration) {
        match self.srtt {
            None => {
                self.srtt = Some(rtt);
                self.rttvar = rtt / 2;
                self.min_rtt = rtt;
            }
            Some(srtt) => {
                self.rttvar = (self.rttvar * 3 + srtt.abs_diff(rtt)) / 4;
                self.srtt = Some((srtt * 7 + rtt) / 8);
                self.min_rtt = self.min_rtt.min(rtt);
            }
        }
    }

    /// The bytes acknowledged per second over the connection's life.
    fn delivery_rate(&self, now: Duration) -> u64 {
        let elapsed = now.saturating_sub(self.since).as_nanos();
        if elapsed == 0 {
            return 0;
        }
        u64::try_from(u128::from(self.bytes_acked) * 1_000_000_000 / elapsed).unwrap_or(u64::MAX)
    }
}

/// The `struct tcp_info` of a socket in `state`, with `counters` if it is
/// connected, at time `now`.
pub(crate) fn encode(state: TcpState, counters: Option<&Counters>, now: Duration) -> Vec<u8> {
    let mut info = vec![0u8; LEN];
    info[STATE] = state as u8;
    let Some(c) = counters else {
        return info;
    };
    let micros = |d: Duration| u32::try_from(d.as_micros()).unwrap_or(u32::MAX);
    let mut put32 = |at: usize, v: u32| info[at..at + 4].copy_from_slice(&v.to_ne_bytes());
    if let Some(srtt) = c.srtt {
        put32(RTT, micros(srtt));
        put32(RTTVAR, micros(c.rttvar));
        put32(MIN_RTT, micros(c.min_rtt));
    }
    put32(SND_CWND, INITIAL_CWND);
    put32(TOTAL_RETRANS, 0);
    put32(SEGS_OUT, c.segs_out);
    put32(SEGS_IN, c.segs_in);
    put32(DATA_SEGS_IN, c.data_segs_in);
    put32(DATA_SEGS_OUT, c.data_segs_out);
    let mut put64 = |at: usize, v: u64| info[at..at + 8].copy_from_slice(&v.to_ne_bytes());
    put64(BYTES_ACKED, c.bytes_acked);
    put64(BYTES_RECEIVED, c.bytes_received);
    put64(DELIVERY_RATE, c.delivery_rate(now));
    put64(BYTES_SENT, c.bytes_sent);
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(info: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(info[at..at + 4].try_into().unwrap())
    }

    fn u64_at(info: &[u8], at: usize) -> u64 {
        u64::from_ne_bytes(info[at..at + 8].try_into().unwrap())
    }

    #[test]
    fn rtt_is_smoothed_as_rfc_6298_says() {
        let mut c = Counters::new(Duration::ZERO);
        c.sent(10, Some(Duration::from_micros(800)));
        assert_eq!(c.srtt, Some(Duration::from_micros(800)));
        assert_eq!(c.rttvar, Duration::from_micros(400));
        c.sent(10, Some(Duration::from_micros(1600)));
        // rttvar = 3/4 * 400 + 1/4 * |800 - 1600|; srtt = 7/8 * 800 + 1/8 * 1600.
        assert_eq!(c.rttvar, Duration::from_micros(500));
        assert_eq!(c.srtt, Some(Duration::from_micros(900)));
        assert_eq!(c.min_rtt, Duration::from_micros(800));
        // A packet held back by a partition gives no sample.
        c.sent(10, None);
        assert_eq!(c.srtt, Some(Duration::from_micros(900)));
    }

    #[test]
    fn the_struct_carries_the_counters() {
        let mut c = Counters::new(Duration::from_secs(1));
        c.sent(1000, Some(Duration::from_millis(2)));
        c.acked(1000);
        c.received(300);
        let info = encode(TcpState::Established, Some(&c), Duration::from_secs(3));
        assert_eq!(info.len(), LEN);
        assert_eq!(info[STATE], 1);
        assert_eq!(u32_at(&info, RTT), 2000);
        assert_eq!(u32_at(&info, RTTVAR), 1000);
        assert_eq!(u32_at(&info, SND_CWND), 10);
        assert_eq!(u64_at(&info, BYTES_SENT), 1000);
        assert_eq!(u64_at(&info, BYTES_ACKED), 1000);
        assert_eq!(u64_at(&info, BYTES_RECEIVED), 300);
        assert_eq!((u32_at(&info, SEGS_OUT), u32_at(&info, SEGS_IN)), (2, 2));
        assert_eq!(
            (u32_at(&info, DATA_SEGS_OUT), u32_at(&info, DATA_SEGS_IN)),
            (1, 1)
        );
        // 1000 bytes over the 2 seconds since it was established.
        assert_eq!(u64_at(&info, DELIVERY_RATE), 500);

        let listening = encode(TcpState::Listen, None, Duration::ZERO);
        assert_eq!(listening[STATE], 10);
        assert!(listening[1..].iter().all(|b| *b == 0));
    }
}

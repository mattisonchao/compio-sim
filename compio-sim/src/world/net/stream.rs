//! What a TCP or Unix stream knows of its connection: its state as
//! `TCP_INFO` reports it, and the errors a reset leaves.

use super::Stream;
use crate::world::tcp_info::TcpState;

impl Stream {
    /// The connection's state as `TCP_INFO` reports it. The simulated
    /// network acknowledges a FIN at once, so the states that wait for that
    /// ACK are skipped. Closed both ways, the socket is closed, as on Linux:
    /// a TIME_WAIT the side that closed first leaves is not the socket's.
    pub(super) fn tcp_state(&self) -> TcpState {
        if self.reset || self.timed_out || self.closed_both_ways() {
            return TcpState::Close;
        }
        match (self.write_shut, self.eof) {
            (false, false) => TcpState::Established,
            (false, true) => TcpState::CloseWait,
            _ => TcpState::FinWait2,
        }
    }

    /// Both sides sent their FIN: as on Linux, the connection is over, and
    /// the socket is no longer connected.
    pub(super) fn closed_both_ways(&self) -> bool {
        self.write_shut && self.eof
    }

    /// Whether a read reports the reset: one no call has reported yet, unless
    /// it came after the peer's FIN on a TCP stream, which a read sees
    /// instead, as on Linux (`tcp_recvmsg` checks `SOCK_DONE` first): the
    /// error is left for `SO_ERROR` or the next write.
    pub(super) fn read_reports_reset(&self, unix: bool) -> bool {
        self.reset && !self.reset_reported && (unix || !self.eof)
    }

    /// The error a reset leaves, as Linux's `sk_err`: `ETIMEDOUT` when
    /// keep-alive gave up (`tcp_write_err`, in any state), `EPIPE` for an RST
    /// after the peer's FIN on a TCP stream (`tcp_reset` in CLOSE_WAIT), and
    /// `ECONNRESET` otherwise.
    pub(super) fn reset_error(&self, unix: bool) -> i32 {
        match (self.timed_out, self.eof && !unix) {
            (true, _) => libc::ETIMEDOUT,
            (false, true) => libc::EPIPE,
            (false, false) => libc::ECONNRESET,
        }
    }
}

//! The flags of a send or receive that ask for what the simulated network
//! never has: urgent data, and errors queued on the socket. Linux answers
//! them at once, without waiting.

use std::io;

use compio::driver::op::{RecvFlags, SendFlags};
use compio::driver::sim::SimHandle;

use crate::world::{State, errno};

/// Fails a send of urgent data on a datagram socket with `EOPNOTSUPP`, as
/// Linux does.
pub(super) fn check_send(st: &State, h: SimHandle, flags: SendFlags) -> io::Result<()> {
    if flags.bits() & libc::MSG_OOB.cast_unsigned() != 0 && st.socket(h)?.is_datagram() {
        return Err(errno(libc::EOPNOTSUPP));
    }
    Ok(())
}

/// Fails a read of urgent data as Linux does when there is none, by socket
/// kind (see `Socket::oob_read_error`), and a read of a TCP or UDP socket's
/// error queue with `EAGAIN`: the network queues no error there. A Unix
/// socket ignores `MSG_ERRQUEUE`.
pub(super) fn check_recv(st: &State, h: SimHandle, flags: RecvFlags) -> io::Result<()> {
    // Most reads carry neither flag: look the socket up only for one that does.
    if flags.bits() & libc::MSG_OOB.cast_unsigned() != 0
        && let Some(e) = st.socket(h)?.oob_read_error()
    {
        return Err(errno(e));
    }
    if flags.bits() & libc::MSG_ERRQUEUE.cast_unsigned() != 0 && !st.socket(h)?.is_unix() {
        return Err(errno(libc::EAGAIN));
    }
    Ok(())
}

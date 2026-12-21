//! The settings of the simulated network (`--cfg compio_sim` only).

use std::ops::RangeInclusive;
use std::time::Duration;

use super::Builder;

impl Builder {
    /// Loses each UDP datagram on the simulated network with probability `p`
    /// (`--cfg compio_sim` only). Which datagrams are lost follows from the
    /// seed. Off by default.
    pub fn udp_loss(&mut self, p: f64) -> &mut Self {
        self.world.udp_loss = p;
        self
    }

    /// Makes a cancelled accept still take a connection with probability `p`
    /// (`--cfg compio_sim` only). On io_uring an accept can complete in the
    /// kernel just as it is cancelled; the driver then closes the
    /// connection it got, so its client sees the connection reset or closed
    /// although no accept returned it. With this fault, when an accept that
    /// waits on a listener is cancelled (its future dropped, or its process
    /// killed) while a connection is queued, the head of the queue is taken
    /// and closed with probability `p`. Off by default, so seeds without it
    /// draw nothing more.
    ///
    /// [`net::set_cancelled_accept_lands`](crate::net::set_cancelled_accept_lands)
    /// changes it while the simulation runs.
    pub fn cancelled_accept_lands(&mut self, p: f64) -> &mut Self {
        self.world.cancelled_accept_lands = p;
        self
    }

    /// Caps how many bytes one read of a simulated TCP or Unix stream returns
    /// (`--cfg compio_sim` only). Below the cap, a read returns between one
    /// byte and what has arrived, as much as the buffer holds; the amount
    /// follows from the seed. Unlimited by default; zero counts as one.
    ///
    /// Small caps exercise code that must cope with short reads.
    pub fn max_read_chunk(&mut self, bytes: usize) -> &mut Self {
        self.world.max_read_chunk = bytes;
        self
    }

    /// Sets the range the one-way delay of each packet on the simulated
    /// network is drawn from (`--cfg compio_sim` only). Defaults to 50 µs to
    /// 2 ms. Equal bounds give every packet the same delay, and zero
    /// delivers packets at once. Unix sockets never have a delay, and
    /// [`net::add_latency`](crate::net::add_latency) adds to this. How the
    /// delay is drawn between the bounds is set by
    /// [`net_latency_distribution`](Self::net_latency_distribution);
    /// [`net::set_latency`](crate::net::set_latency) and
    /// [`net::set_latency_between`](crate::net::set_latency_between) change
    /// it while the simulation runs.
    ///
    /// # Panics
    ///
    /// Panics if `min` is greater than `max`.
    pub fn net_latency(&mut self, min: Duration, max: Duration) -> &mut Self {
        assert!(
            min <= max,
            "compio-sim: net_latency min {min:?} is greater than max {max:?}"
        );
        self.world.net_latency = (min, max);
        self
    }

    /// Sets how the one-way delay of each packet on the simulated network
    /// is drawn between the bounds of [`net_latency`](Self::net_latency)
    /// (`--cfg compio_sim` only): uniformly, the default, or with an
    /// exponential long tail. See
    /// [`LatencyDistribution`](crate::net::LatencyDistribution).
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// use compio_sim::net::LatencyDistribution;
    ///
    /// let mut builder = compio_sim::Builder::new();
    /// builder
    ///     .net_latency(Duration::from_micros(100), Duration::from_millis(500))
    ///     .net_latency_distribution(LatencyDistribution::Exponential {
    ///         mean: Duration::from_millis(1),
    ///     });
    /// ```
    pub fn net_latency_distribution(
        &mut self,
        distribution: crate::net::LatencyDistribution,
    ) -> &mut Self {
        self.world.net_latency_distribution = distribution;
        self
    }

    /// Sets how long a TCP connect on the simulated network waits for its
    /// handshake before it fails with
    /// [`TimedOut`](std::io::ErrorKind::TimedOut) (`--cfg compio_sim`
    /// only), as the kernel gives up after its SYN retries.
    ///
    /// `None`, the default, waits as long as it takes: a connect across a
    /// [partition](crate::net::partition) completes once it heals. A refused
    /// connect fails at once either way.
    pub fn connect_timeout(&mut self, timeout: impl Into<Option<Duration>>) -> &mut Self {
        self.world.connect_timeout = timeout.into();
        self
    }

    /// Sets how long a TCP connection on the simulated network stays in
    /// TIME_WAIT after the side that closes first closes it (`--cfg
    /// compio_sim` only). Meanwhile its address stays held: a `bind` to it
    /// fails with [`AddrInUse`](std::io::ErrorKind::AddrInUse) unless both
    /// sockets set `SO_REUSEADDR` (or both `SO_REUSEPORT`), as on Linux.
    ///
    /// Defaults to 60 seconds of virtual time, Linux's `TCP_TIMEWAIT_LEN`.
    /// `None` turns TIME_WAIT off; open connections still hold their
    /// address.
    pub fn time_wait(&mut self, duration: impl Into<Option<Duration>>) -> &mut Self {
        self.world.time_wait = duration.into();
        self
    }

    /// Breaks TCP connections between machines at random, as `failure`
    /// says (`--cfg compio_sim` only): each segment breaks its connection
    /// with its rate, and the broken link then refuses connections for its
    /// repair time. See [`TcpFailure`](crate::net::TcpFailure). Off by
    /// default, so seeds without it draw nothing more.
    ///
    /// [`net::set_tcp_failure`](crate::net::set_tcp_failure) and
    /// [`net::set_tcp_failure_between`](crate::net::set_tcp_failure_between)
    /// change it while the simulation runs.
    ///
    /// ```
    /// use compio_sim::net::TcpFailure;
    ///
    /// let mut builder = compio_sim::Builder::new();
    /// builder.tcp_failure(TcpFailure::new().rate(0.01));
    /// ```
    pub fn tcp_failure(&mut self, failure: crate::net::TcpFailure) -> &mut Self {
        self.world.tcp_failure = failure;
        self
    }

    /// Sets the range every machine of the simulated network picks
    /// ephemeral ports from (`--cfg compio_sim` only), as Linux's
    /// `net.ipv4.ip_local_port_range` does. Defaults to Linux's
    /// `32768..=60999`. [`net::set_ephemeral_ports`](crate::net::set_ephemeral_ports)
    /// gives machines a range of their own while the simulation runs.
    ///
    /// # Panics
    ///
    /// Panics if `ports` is empty or starts at port 0.
    pub fn ephemeral_ports(&mut self, ports: RangeInclusive<u16>) -> &mut Self {
        crate::net::check_ports(&ports);
        self.world.ephemeral_ports = ports;
        self
    }

    /// Sets the send and receive buffer sizes of a new TCP socket on the
    /// simulated network (`--cfg compio_sim` only), as `getsockopt`
    /// reports them for `SO_SNDBUF` and `SO_RCVBUF` until the socket sets
    /// its own. Defaults to Linux's 16384 and 131072 bytes (the middle
    /// values of `net.ipv4.tcp_wmem` and `tcp_rmem`).
    ///
    /// A write waits while the bytes the peer has not read fill this
    /// socket's send buffer and the peer's receive buffer, so small buffers
    /// make writers wait for slow readers sooner.
    ///
    /// ```
    /// let mut builder = compio_sim::Builder::new();
    /// builder.tcp_buffers(4096, 8192);
    /// ```
    pub fn tcp_buffers(&mut self, send: usize, receive: usize) -> &mut Self {
        self.world.tcp_buffers = (send, receive);
        self
    }

    /// Sets the send and receive buffer sizes of a new UDP socket on the
    /// simulated network (`--cfg compio_sim` only), as `getsockopt`
    /// reports them for `SO_SNDBUF` and `SO_RCVBUF` until the socket sets
    /// its own. Defaults to Linux's 212992 bytes each way
    /// (`net.core.wmem_default` and `rmem_default`), what UDP and Unix
    /// sockets start with. Unix sockets always keep those. The simulated
    /// network does not limit queued datagrams by them.
    pub fn udp_buffers(&mut self, send: usize, receive: usize) -> &mut Self {
        self.world.udp_buffers = (send, receive);
        self
    }
}

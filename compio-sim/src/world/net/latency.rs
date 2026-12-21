//! Drawing the latency of a message: from the setting of its link, or the
//! global one.

use std::collections::BTreeSet;
use std::time::Duration;

use super::faults::links;
use crate::Stream as RandomStream;
use crate::net::{Latency, LatencyDistribution};
use crate::world::{Host, State};

/// Draw every message's latency as `latency` says, except on links with a
/// setting of their own.
pub(crate) fn set_latency(st: &mut State, latency: Latency) {
    st.net.latency = Some(latency);
}

/// Draw the latency of messages between `a` and `b`, both ways, as
/// `latency` says; `None` gives them the global setting back.
pub(crate) fn set_latency_between(
    st: &mut State,
    a: &BTreeSet<Host>,
    b: &BTreeSet<Host>,
    latency: Option<Latency>,
) {
    let set: Vec<_> = links(a, b).chain(links(b, a)).collect();
    for link in set {
        match latency {
            Some(l) => st.net.link_latency.insert(link, l),
            None => st.net.link_latency.remove(&link),
        };
    }
}

/// The latency of a message sent now over `link`, drawn from the seed.
///
/// The default, uniform from the configured bounds, draws exactly as
/// before latencies could be configured, so seeds replay unchanged.
pub(super) fn delay(st: &mut State, link: (Host, Host)) -> Duration {
    let latency = st
        .net
        .link_latency
        .get(&link)
        .or(st.net.latency.as_ref())
        .copied()
        .unwrap_or_else(|| {
            let (min, max) = st.config.net_latency;
            Latency::new(min, max).distribution(st.config.net_latency_distribution)
        });
    match latency.distribution {
        LatencyDistribution::Uniform => st.draw(RandomStream::Net, (latency.min, latency.max)),
        LatencyDistribution::Exponential { mean } => {
            // A uniform draw in (0, 1], from 53 bits of one draw.
            let bits = (st.shared.draw(RandomStream::Net) >> 11) + 1;
            let u = bits as f64 / (1u64 << 53) as f64;
            let extra = mean.mul_f64(-u.ln());
            (latency.min + extra).min(latency.max)
        }
    }
}

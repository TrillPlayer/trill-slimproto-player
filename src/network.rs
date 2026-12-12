// SPDX-License-Identifier: LGPL-2.1-only
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// The application can replace the route without recreating the audio engine.
/// A network handoff increments the generation even when the address is unchanged.
#[derive(Clone)]
pub struct Route(Arc<Mutex<(Option<SocketAddr>, u64)>>);

impl Route {
    pub fn new(address: SocketAddr) -> Self {
        Self(Arc::new(Mutex::new((Some(address), 0))))
    }

    pub fn update(&self, address: Option<SocketAddr>) {
        let mut route = self.0.lock().expect("player route");
        *route = (address, route.1.wrapping_add(1));
    }

    pub(crate) fn current(&self) -> (Option<SocketAddr>, u64) {
        *self.0.lock().expect("player route")
    }
}

#[derive(Default)]
pub(crate) struct Transfer {
    pub(crate) resumable: AtomicBool,
    pub(crate) retrying: AtomicBool,
    pub(crate) failures: AtomicU32,
    pub(crate) kbps: AtomicU32,
    pub(crate) limit_kbps: AtomicU32,
}

impl Transfer {
    pub(crate) fn rate(&self, bytes: u64, time: Duration) {
        let kbps = (bytes.saturating_mul(8_000) / (time.as_micros() as u64).max(1)).min(u64::from(u32::MAX)) as u32;
        let old = self.kbps.load(Relaxed);
        self.kbps.store(if old == 0 { kbps } else { ((u64::from(old) + u64::from(kbps)) / 2) as u32 }, Relaxed);
    }
}

pub(crate) struct Adaptive {
    pub(crate) max: u16,
    target: u16,
    last_risk: Instant,
    rtt: Option<u16>,
    bad_samples: u8,
    last_handoff: Option<Instant>,
}

impl Adaptive {
    pub(crate) fn new(now: Instant) -> Self {
        Self { max: 0, target: 3, last_risk: now, rtt: None, bad_samples: 0, last_handoff: None }
    }

    pub(crate) fn configure(&mut self, max: u16, rtt: u16) {
        self.max = max.min(300);
        self.rtt = (rtt != u16::MAX).then_some(rtt);
        if self.max == 0 {
            self.target = 3;
            self.bad_samples = 0;
        }
    }

    pub(crate) fn update(&mut self, now: Instant, handoff: bool, throughput: Option<(u32, u32)>, paused: bool) {
        if self.max == 0 || paused {
            return;
        }
        if handoff {
            if self.last_handoff.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5)) {
                self.target = self.target.saturating_mul(2).max(45).min(self.max);
                self.last_handoff = Some(now);
            }
            self.last_risk = now;
            return;
        }
        let slow = throughput.is_some_and(|(kbps, audio)| kbps.saturating_mul(10) < audio * 16);
        if self.rtt.is_some_and(|ms| ms >= 120) || slow {
            self.bad_samples = self.bad_samples.saturating_add(1);
            if self.bad_samples >= 3 {
                self.target = self.target.max(20).min(self.max);
                self.last_risk = now;
            }
        } else {
            self.bad_samples = 0;
            if now.duration_since(self.last_risk) > Duration::from_secs(90) {
                self.target = (self.target / 2).max(3);
                self.last_risk = now;
            }
        }
    }

    pub(crate) fn target(&self) -> u16 {
        self.target.min(self.max).max(3)
    }

    pub(crate) fn limit(&self, audio_kbps: u32, buffered_ms: u32) -> u32 {
        if self.max == 0 || buffered_ms < 2_000 {
            0
        } else if self.bad_samples >= 3 && buffered_ms >= 8_000 {
            audio_kbps * 2
        } else {
            audio_kbps * 12
        }
    }
}

pub(crate) fn temporary(error: &io::Error) -> bool {
    !matches!(error.kind(), io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_after_repeated_handoffs_and_recovers_on_a_stable_link() {
        let now = Instant::now();
        let mut adaptive = Adaptive::new(now);
        adaptive.configure(300, 20);
        assert_eq!(adaptive.target(), 3);
        for (i, expected) in [45, 90, 180, 300, 300].into_iter().enumerate() {
            adaptive.update(now + Duration::from_secs(i as u64 * 6), true, None, false);
            assert_eq!(adaptive.target(), expected);
        }
        adaptive.update(now + Duration::from_secs(120), false, Some((10_000, 1500)), false);
        assert_eq!(adaptive.target(), 150);
        adaptive.configure(30, 20);
        assert_eq!(adaptive.target(), 30);
        adaptive.configure(0, 20);
        assert_eq!(adaptive.target(), 3);
        assert_eq!(adaptive.limit(1500, 7_000), 0);
    }
}

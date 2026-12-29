//! Limits how often each client (IP address) may do something, such as
//! sending a chat message.
//!
//! An IPv6 client usually has a whole /64 block of addresses to pick from,
//! so a block counts as one client (see `client_key`).
//!
//! A token bucket per client: it holds up to `messages` tokens, refills at
//! `messages` per `seconds`, and each message takes one. So a client can
//! send a burst of `messages` at once, and then one every
//! `seconds / messages` on average.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Clients whose bucket is full again are forgotten once there are this
/// many, so the table doesn't grow forever.
const PRUNE_AT: usize = 4096;

/// Who a client is, for limits: its IPv4 address, or the /64 block of its
/// IPv6 address (one home or phone usually gets a whole block).
pub fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !(u64::MAX as u128))),
        },
    }
}

pub struct RateLimiter {
    /// None: no limit.
    limit: Option<Limit>,
    clients: Mutex<HashMap<IpAddr, Bucket>>,
}

#[derive(Clone, Copy)]
struct Limit {
    capacity: f64,
    /// Tokens per second.
    rate: f64,
}

struct Bucket {
    tokens: f64,
    updated: Instant,
}

impl RateLimiter {
    /// `messages` per `seconds`; 0 messages means no limit.
    pub fn new(messages: u32, seconds: u32) -> RateLimiter {
        let limit = (messages > 0).then(|| Limit {
            capacity: messages as f64,
            rate: messages as f64 / seconds.max(1) as f64,
        });
        RateLimiter {
            limit,
            clients: Mutex::default(),
        }
    }

    /// Counts a message from `ip`, or says how long until it may send one.
    pub fn check(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let Some(limit) = self.limit else {
            return Ok(());
        };
        let mut clients = self.clients.lock().unwrap();
        if clients.len() >= PRUNE_AT {
            clients.retain(|_, b| b.tokens(limit, now) < limit.capacity);
        }
        let bucket = clients.entry(client_key(ip)).or_insert(Bucket {
            tokens: limit.capacity,
            updated: now,
        });
        bucket.tokens = bucket.tokens(limit, now);
        bucket.updated = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - bucket.tokens) / limit.rate))
        }
    }
}

impl Bucket {
    /// Tokens at `now`, after refilling.
    fn tokens(&self, limit: Limit, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        (self.tokens + elapsed * limit.rate).min(limit.capacity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_a_burst_then_the_average_rate() {
        let limiter = RateLimiter::new(3, 6); // one every 2 s after the burst
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let other: IpAddr = "10.0.0.2".parse().unwrap();
        let t = Instant::now();
        for _ in 0..3 {
            assert!(limiter.check(ip, t).is_ok());
        }
        let wait = limiter.check(ip, t).unwrap_err();
        assert_eq!(wait, Duration::from_secs(2));
        // Refused messages don't count.
        assert_eq!(limiter.check(ip, t).unwrap_err(), Duration::from_secs(2));
        // Others are not affected.
        assert!(limiter.check(other, t).is_ok());

        assert!(limiter.check(ip, t + Duration::from_secs(1)).is_err());
        assert!(limiter.check(ip, t + Duration::from_secs(2)).is_ok());
        assert!(limiter.check(ip, t + Duration::from_secs(2)).is_err());
        // A long pause refills only up to the burst size.
        let later = t + Duration::from_secs(600);
        for _ in 0..3 {
            assert!(limiter.check(ip, later).is_ok());
        }
        assert!(limiter.check(ip, later).is_err());
    }

    #[test]
    fn an_ipv6_block_is_one_client() {
        let limiter = RateLimiter::new(1, 60);
        let t = Instant::now();
        assert!(limiter.check("2001:db8::1".parse().unwrap(), t).is_ok());
        assert!(
            limiter
                .check("2001:db8::ffff:2".parse().unwrap(), t)
                .is_err()
        );
        assert!(limiter.check("2001:db8:0:1::1".parse().unwrap(), t).is_ok());
        assert!(limiter.check("::ffff:10.0.0.1".parse().unwrap(), t).is_ok());
        assert!(limiter.check("10.0.0.1".parse().unwrap(), t).is_err());
    }

    #[test]
    fn zero_means_no_limit() {
        let limiter = RateLimiter::new(0, 10);
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        for _ in 0..1000 {
            assert!(limiter.check(ip, Instant::now()).is_ok());
        }
    }
}

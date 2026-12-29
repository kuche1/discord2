//! Proof of work, paid in advance: browsers solve puzzles in the background
//! and deposit them as points in their pool; joining a room, each message,
//! upload and download then spends points at once. Automating any of them
//! takes real computing power, while people rarely wait.
//!
//! The puzzle (see the `pow` crate): find a nonce whose Argon2id hash,
//! salted with a challenge from us, is below a target set by the average
//! number of attempts it should take. Each attempt needs `memory_kib` of
//! memory, which takes away most of a graphics card's advantage. We check a
//! single attempt (about 1 ms at 4 MiB). A solved puzzle is worth its
//! number of attempts in points.
//!
//! A pool belongs to whoever knows its id, which browsers make up and keep
//! (so it survives reloads and is shared by a browser's tabs). So that
//! points can't be saved up for a flood, a pool holds at most `max_points`
//! and slowly loses its points over time. Pools are kept in memory only.
//!
//! Challenges are signed rather than stored: one carries its difficulty
//! and its expiry time, and the signature proves we made it. Answered ones
//! are remembered until they expire, so each counts once.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use hmac::{Hmac, Mac};
use serde::Serialize;
use sha1::Sha1;
use tokio::sync::Semaphore;

use crate::{
    spam::RateLimiter,
    turn::{hex, random_bytes, unix_secs},
};

/// Attempts (and so points) per puzzle: about half a second to a second on
/// a 4 core laptop. Bigger means fewer checks for us, but coarser progress.
pub const PUZZLE_ATTEMPTS: u64 = 1000;
/// How long a challenge may take to be solved and deposited.
const LIFETIME_SECS: u64 = 600;
/// Most answers checked at the same time (each takes a processor core and
/// `memory_kib` of memory for about a millisecond).
const CONCURRENT_CHECKS: usize = 2;
/// Most answers one client (IP address) may send per minute, right or
/// wrong. A fast 8 core computer solves about 100-200 a minute.
const ANSWERS_PER_MINUTE: u32 = 300;
/// How long an unlocked download link works.
const TICKET_SECS: u64 = 3600;
/// Pools are swept of empty ones when there are this many.
const SWEEP_AT: usize = 4096;
const MIB: u64 = 1024 * 1024;

pub struct Settings {
    pub memory_kib: u32,
    pub costs: Costs,
    pub max_points: u64,
    pub decay_percent_per_hour: f64,
}

/// What each action costs, in points.
#[derive(Clone, Debug, Serialize)]
pub struct Costs {
    pub join: u64,
    pub message: u64,
    pub upload: u64,
    pub upload_per_mb: u64,
    pub download: u64,
    pub download_per_mb: u64,
}

impl Costs {
    pub fn upload(&self, bytes: u64) -> u64 {
        self.upload + self.upload_per_mb * bytes.div_ceil(MIB)
    }

    pub fn download(&self, bytes: u64) -> u64 {
        self.download + self.download_per_mb * bytes.div_ceil(MIB)
    }
}

pub struct Challenges {
    settings: Settings,
    secret: [u8; 32],
    /// Answered challenges (by their random part) and when they expire.
    used: Mutex<HashMap<String, u64>>,
    pools: Mutex<HashMap<String, Pool>>,
    checking: Semaphore,
    answers: RateLimiter,
}

struct Pool {
    points: f64,
    updated: Instant,
}

/// A challenge as sent to browsers.
#[derive(Debug, Serialize)]
pub struct Challenge {
    pub challenge: String,
    /// How many attempts it takes on average (sets the target).
    pub attempts: u64,
    pub memory_kib: u32,
}

/// Not enough points for something.
#[derive(Debug, PartialEq)]
pub struct Short {
    pub points: u64,
    pub cost: u64,
}

impl Challenges {
    pub fn new(settings: Settings) -> Challenges {
        Challenges {
            settings,
            secret: random_bytes(),
            used: Mutex::default(),
            pools: Mutex::default(),
            checking: Semaphore::new(CONCURRENT_CHECKS),
            answers: RateLimiter::new(ANSWERS_PER_MINUTE, 60),
        }
    }

    pub fn costs(&self) -> &Costs {
        &self.settings.costs
    }

    pub fn max_points(&self) -> u64 {
        self.settings.max_points
    }

    /// A puzzle to solve for points.
    pub fn issue(&self) -> Challenge {
        let memory_kib = self.settings.memory_kib;
        let expires = unix_secs() + LIFETIME_SECS;
        let random = hex(&random_bytes::<16>());
        let body = format!("{PUZZLE_ATTEMPTS}.{memory_kib}.{expires}.{random}");
        Challenge {
            challenge: format!("{body}.{}", hex(&self.sign(body.as_bytes()))),
            attempts: PUZZLE_ATTEMPTS,
            memory_kib,
        }
    }

    /// Checks a solved puzzle from `ip` and adds its points to `pool`
    /// (up to the maximum). Returns the pool's points, or why the answer is
    /// refused.
    pub async fn deposit(
        self: &Arc<Self>,
        pool: &str,
        challenge: &str,
        nonce: u64,
        ip: IpAddr,
    ) -> Result<u64, &'static str> {
        if !is_valid_pool_id(pool) {
            return Err("invalid pool");
        }
        if self.answers.check(ip, Instant::now()).is_err() {
            return Err("too many answers, try again in a minute");
        }
        let parsed = self.parse(challenge).ok_or("invalid challenge")?;
        if parsed.expires < unix_secs() {
            return Err("the challenge expired");
        }
        if self.used.lock().unwrap().contains_key(parsed.random) {
            return Err("the challenge was already used");
        }

        let solved = {
            let _permit = self.checking.acquire().await.map_err(|_| "shutting down")?;
            let (challenge, memory_kib) = (challenge.to_owned(), parsed.memory_kib);
            let target = pow::target(parsed.attempts);
            tokio::task::spawn_blocking(move || {
                pow::Solver::new(memory_kib)
                    .is_some_and(|mut solver| solver.attempt(challenge.as_bytes(), nonce, target))
            })
            .await
            .unwrap_or(false)
        };
        if !solved {
            return Err("wrong answer");
        }

        {
            let now = unix_secs();
            let mut used = self.used.lock().unwrap();
            if used.len() >= 1024 {
                used.retain(|_, &mut expires| expires >= now);
            }
            if used
                .insert(parsed.random.to_owned(), parsed.expires)
                .is_some()
            {
                return Err("the challenge was already used");
            }
        }

        let mut pools = self.pools.lock().unwrap();
        let now = Instant::now();
        if pools.len() >= SWEEP_AT {
            pools.retain(|_, p| self.points_at(p, now) >= 1.0);
        }
        let entry = pools.entry(pool.to_owned()).or_insert(Pool {
            points: 0.0,
            updated: now,
        });
        let points = self.points_at(entry, now) + parsed.attempts as f64;
        entry.points = points.min(self.settings.max_points as f64);
        entry.updated = now;
        Ok(entry.points as u64)
    }

    /// The points in `pool` now.
    pub fn points(&self, pool: &str) -> u64 {
        let pools = self.pools.lock().unwrap();
        pools
            .get(pool)
            .map_or(0, |p| self.points_at(p, Instant::now()) as u64)
    }

    /// Takes `cost` points from `pool`; returns what is left.
    pub fn spend(&self, pool: &str, cost: u64) -> Result<u64, Short> {
        let mut pools = self.pools.lock().unwrap();
        let now = Instant::now();
        let Some(entry) = pools.get_mut(pool) else {
            return Err(Short { points: 0, cost });
        };
        let points = self.points_at(entry, now);
        if points < cost as f64 {
            return Err(Short {
                points: points as u64,
                cost,
            });
        }
        entry.points = points - cost as f64;
        entry.updated = now;
        Ok(entry.points as u64)
    }

    /// Gives points back, e.g. for an upload refused before it started.
    pub fn refund(&self, pool: &str, points: u64) {
        let mut pools = self.pools.lock().unwrap();
        let now = Instant::now();
        if let Some(entry) = pools.get_mut(pool) {
            let total = self.points_at(entry, now) + points as f64;
            entry.points = total.min(self.settings.max_points as f64);
            entry.updated = now;
        }
    }

    /// A pool's points at `now`, after fading since it last changed.
    fn points_at(&self, pool: &Pool, now: Instant) -> f64 {
        let hours = now.saturating_duration_since(pool.updated).as_secs_f64() / 3600.0;
        let keep = 1.0 - self.settings.decay_percent_per_hour / 100.0;
        pool.points * keep.max(0.0).powf(hours)
    }

    /// A download link's proof that `ip` paid for `file`: works for an
    /// hour, from that address only.
    pub fn ticket(&self, file: &str, ip: IpAddr) -> String {
        let until = unix_secs() + TICKET_SECS;
        format!(
            "{until}.{}",
            hex(&self.sign(&ticket_message(file, until, ip)))
        )
    }

    pub fn check_ticket(&self, ticket: &str, file: &str, ip: IpAddr) -> Result<(), &'static str> {
        let (until, signature) = ticket.split_once('.').ok_or("invalid link")?;
        let until: u64 = until.parse().map_err(|_| "invalid link")?;
        let signature = unhex(signature)
            .filter(|s| s.len() == 16)
            .ok_or("invalid link")?;
        let mut mac = self.mac();
        mac.update(&ticket_message(file, until, ip));
        if mac.verify_truncated_left(&signature).is_err() {
            return Err("this link only works for whoever opened it: open the file from the chat");
        }
        if until < unix_secs() {
            return Err("the link expired: open the file from the chat again");
        }
        Ok(())
    }

    fn parse<'a>(&self, challenge: &'a str) -> Option<Parsed<'a>> {
        let (body, signature) = challenge.rsplit_once('.')?;
        // The whole signature: a shortened one would be easy to guess.
        let signature = unhex(signature).filter(|s| s.len() == 16)?;
        let mut mac = self.mac();
        mac.update(body.as_bytes());
        mac.verify_truncated_left(&signature).ok()?;
        let parts: Vec<&str> = body.split('.').collect();
        let [attempts, memory_kib, expires, random] = parts[..] else {
            return None;
        };
        Some(Parsed {
            attempts: attempts.parse().ok()?,
            memory_kib: memory_kib.parse().ok()?,
            expires: expires.parse().ok()?,
            random,
        })
    }

    fn mac(&self) -> Hmac<Sha1> {
        Hmac::<Sha1>::new_from_slice(&self.secret).expect("HMAC takes any key")
    }

    fn sign(&self, message: &[u8]) -> [u8; 16] {
        let mut mac = self.mac();
        mac.update(message);
        mac.finalize().into_bytes()[..16].try_into().unwrap()
    }
}

fn ticket_message(file: &str, until: u64, ip: IpAddr) -> Vec<u8> {
    format!("ticket.{file}.{until}.{ip}").into_bytes()
}

/// Pool ids are made up by browsers: 32 hex digits.
pub fn is_valid_pool_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

struct Parsed<'a> {
    attempts: u64,
    memory_kib: u32,
    expires: u64,
    random: &'a str,
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// How long a browser has to pay for joining.
pub const JOIN_PAY_TIMEOUT: Duration = Duration::from_secs(180);

#[cfg(test)]
mod tests {
    use super::*;

    fn challenges(max_points: u64) -> Arc<Challenges> {
        with_decay(max_points, 0.0)
    }

    fn with_decay(max_points: u64, decay_percent_per_hour: f64) -> Arc<Challenges> {
        Arc::new(Challenges::new(Settings {
            memory_kib: 64,
            costs: Costs {
                join: 1500,
                message: 500,
                upload: 1000,
                upload_per_mb: 100,
                download: 200,
                download_per_mb: 50,
            },
            max_points,
            decay_percent_per_hour,
        }))
    }

    fn solve(c: &Challenge) -> u64 {
        let mut solver = pow::Solver::new(c.memory_kib).unwrap();
        let target = pow::target(c.attempts);
        (0..)
            .find(|&n| solver.attempt(c.challenge.as_bytes(), n, target))
            .unwrap()
    }

    const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    const POOL: &str = "0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn solved_puzzles_become_points_to_spend() {
        let challenges = challenges(2500);
        assert_eq!(challenges.points(POOL), 0);
        for expected in [1000, 2000, 2500] {
            let c = challenges.issue();
            let nonce = solve(&c);
            // Up to the maximum.
            assert_eq!(
                challenges.deposit(POOL, &c.challenge, nonce, IP).await,
                Ok(expected)
            );
        }
        assert_eq!(challenges.spend(POOL, 1500), Ok(1000));
        assert_eq!(
            challenges.spend(POOL, 1500),
            Err(Short {
                points: 1000,
                cost: 1500
            })
        );
        challenges.refund(POOL, 100);
        assert_eq!(challenges.points(POOL), 1100);
        // Another pool has nothing.
        assert!(
            challenges
                .spend("ffffffffffffffffffffffffffffffff", 1)
                .is_err()
        );
    }

    #[tokio::test]
    async fn each_puzzle_counts_once_and_must_be_ours() {
        let challenges = challenges(100_000);
        let c = challenges.issue();
        let nonce = solve(&c);
        assert!(
            challenges
                .deposit(POOL, &c.challenge, nonce, IP)
                .await
                .is_ok()
        );
        assert_eq!(
            challenges.deposit(POOL, &c.challenge, nonce, IP).await,
            Err("the challenge was already used")
        );

        let c = challenges.issue();
        let nonce = solve(&c);
        let wrong = (nonce + 1..)
            .find(|&n| {
                !pow::Solver::new(64).unwrap().attempt(
                    c.challenge.as_bytes(),
                    n,
                    pow::target(PUZZLE_ATTEMPTS),
                )
            })
            .unwrap();
        assert_eq!(
            challenges.deposit(POOL, &c.challenge, wrong, IP).await,
            Err("wrong answer")
        );
        // A shortened signature.
        let (body, signature) = c.challenge.rsplit_once('.').unwrap();
        let short = format!("{body}.{}", &signature[..2]);
        assert_eq!(
            challenges.deposit(POOL, &short, nonce, IP).await,
            Err("invalid challenge")
        );
        // Making it easier breaks the signature.
        let easier = c.challenge.replacen("1000.", "1.", 1);
        assert_eq!(
            challenges.deposit(POOL, &easier, 0, IP).await,
            Err("invalid challenge")
        );
        // A challenge from another server (another secret).
        let other = self::challenges(1000).issue();
        let nonce = solve(&other);
        assert_eq!(
            challenges.deposit(POOL, &other.challenge, nonce, IP).await,
            Err("invalid challenge")
        );
    }

    #[test]
    fn points_slowly_fade() {
        let challenges = with_decay(100_000, 10.0);
        let pool = Pool {
            points: 1000.0,
            updated: Instant::now(),
        };
        let later = |hours: u64| pool.updated + Duration::from_secs(hours * 3600);
        assert_eq!(challenges.points_at(&pool, later(0)).round(), 1000.0);
        assert_eq!(challenges.points_at(&pool, later(1)).round(), 900.0);
        assert_eq!(challenges.points_at(&pool, later(2)).round(), 810.0);
    }

    #[test]
    fn bigger_files_cost_more() {
        let challenges = challenges(100_000);
        let costs = challenges.costs();
        assert_eq!(costs.upload(1), 1100);
        assert_eq!(costs.upload(3 * MIB + 1), 1400);
        assert_eq!(costs.download(10 * MIB), 700);
    }

    #[test]
    fn download_tickets_work_for_their_file_and_address_only() {
        let challenges = challenges(100_000);
        let file = "ab".repeat(16);
        let ticket = challenges.ticket(&file, IP);
        assert_eq!(challenges.check_ticket(&ticket, &file, IP), Ok(()));
        let other_ip: IpAddr = "10.1.2.3".parse().unwrap();
        assert!(challenges.check_ticket(&ticket, &file, other_ip).is_err());
        assert!(
            challenges
                .check_ticket(&ticket, &"cd".repeat(16), IP)
                .is_err()
        );
        // A later expiry breaks the signature.
        let (_, signature) = ticket.split_once('.').unwrap();
        let forged = format!("{}.{signature}", unix_secs() + 99_999);
        assert!(challenges.check_ticket(&forged, &file, IP).is_err());
    }

    #[tokio::test]
    async fn answers_per_client_are_limited() {
        let challenges = challenges(u64::MAX);
        // Wrong answers count too (and are quick to make).
        let mut refused = false;
        for _ in 0..ANSWERS_PER_MINUTE + 50 {
            let c = challenges.issue();
            if challenges.deposit(POOL, &c.challenge, 0, IP).await
                == Err("too many answers, try again in a minute")
            {
                refused = true;
                break;
            }
        }
        assert!(refused);
    }
}

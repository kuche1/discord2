//! Proof of work, paid in advance: browsers solve puzzles in the background
//! and deposit them as quota in their pool; joining a room, each message,
//! upload and download then spends quota at once. Automating any of them
//! takes real computing power, while people rarely wait.
//!
//! The puzzle (see the `pow` crate): find a nonce whose Argon2id hash,
//! salted with a challenge from us, is below a target set by the average
//! number of attempts it should take. Each attempt needs `memory_kib` of
//! memory, which takes away most of a graphics card's advantage. We check a
//! single attempt (about 1 ms at 4 MiB). A solved puzzle is worth its
//! number of attempts in quota.
//!
//! A pool belongs to whoever knows its id, which browsers make up and keep
//! (so it survives reloads and is shared by a browser's tabs). So that
//! quota can't be saved up for a flood, a pool holds at most `max_quota`
//! and slowly loses its quota over time. Pools are kept in memory only.
//!
//! An action can cost more than `max_quota` (a big upload or download).
//! For one, a browser keeps solving past the maximum, saying what it saves
//! for: the overflow goes to the pool's `extra` part, up to what that
//! costs (at most the most expensive action there is) and a puzzle more,
//! as fading keeps it a little short of the exact amount. Only actions
//! costing more than `max_quota` can spend `extra`, so it can't pay for a
//! flood of messages either. It fades like the rest.
//!
//! Challenges are signed rather than stored: one carries its difficulty
//! and its expiry time, and the signature proves we made it, for the
//! client (see `spam::client_key`) it was given to. Answered ones are
//! remembered until they expire, so each counts once.
//!
//! Against floods of answers, which cost us a check each: answers and
//! challenges are limited per client, a client sending wrong answers
//! (which browsers never do) is shut out for a while, at most
//! `CONCURRENT_CHECKS` run at once, and at most `MAX_WAITING` wait for
//! their turn: past that, answers are turned away as busy, to be sent
//! again shortly.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use hmac::{Hmac, Mac};
use serde::Serialize;
use sha1::Sha1;
use tokio::sync::Semaphore;

use crate::{
    spam::{RateLimiter, client_key},
    turn::{hex, random_bytes, unix_secs},
};

/// Attempts (and so quota) per puzzle: about half a second to a second on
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
/// Most challenges one client may get per minute.
const CHALLENGES_PER_MINUTE: u32 = 300;
/// Wrong answers after which a client may not answer for `SHUT_OUT`.
const WRONG_ANSWERS: u32 = 3;
const SHUT_OUT: Duration = Duration::from_secs(600);
/// Most answers waiting for a check (beyond those being checked).
const MAX_WAITING: usize = 32;
/// Why an answer was turned away when too many wait (sent again later).
pub const BUSY: &str = "busy, try again shortly";
/// How long an unlocked download link works.
const TICKET_SECS: u64 = 3600;
/// Pools are swept of empty ones when there are this many.
const SWEEP_AT: usize = 4096;
const MIB: u64 = 1024 * 1024;

pub struct Settings {
    pub memory_kib: u32,
    pub costs: Costs,
    pub max_quota: u64,
    pub decay_percent_per_hour: f64,
    /// The biggest file there can be, which sets the most expensive action.
    pub max_file_bytes: u64,
}

/// What each action costs, in quota.
#[derive(Clone, Debug, Serialize)]
pub struct Costs {
    pub join: u64,
    pub message: u64,
    pub upload: u64,
    pub upload_per_mb: u64,
    pub download: u64,
    pub download_per_mb: u64,
    pub relay: u64,
    pub relay_per_mb: u64,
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
    /// What the most expensive action costs.
    max_cost: u64,
    secret: [u8; 32],
    /// Answered challenges (by their random part) and when they expire.
    used: Mutex<HashMap<String, u64>>,
    pools: Mutex<HashMap<String, Pool>>,
    checking: Semaphore,
    /// Answers being checked or waiting for it.
    in_line: AtomicUsize,
    answers: RateLimiter,
    issued: RateLimiter,
    /// Clients' wrong answers: how many, since when.
    wrong: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

struct Pool {
    /// At most `max_quota`.
    quota: f64,
    /// Above `max_quota`, for actions that cost more (see the top).
    extra: f64,
    updated: Instant,
}

/// What a pool holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Balance {
    pub quota: u64,
    pub extra: u64,
}

/// A challenge as sent to browsers.
#[derive(Debug, Serialize)]
pub struct Challenge {
    pub challenge: String,
    /// How many attempts it takes on average (sets the target).
    pub attempts: u64,
    pub memory_kib: u32,
}

/// Not enough quota for something.
#[derive(Debug, PartialEq)]
pub struct Short {
    pub quota: u64,
    pub cost: u64,
}

impl Challenges {
    pub fn new(settings: Settings) -> Challenges {
        let costs = &settings.costs;
        let max_cost = [
            costs.join,
            costs.message,
            costs.upload(settings.max_file_bytes),
            costs.download(settings.max_file_bytes),
        ]
        .into_iter()
        .max()
        .unwrap();
        Challenges {
            max_cost,
            settings,
            secret: random_bytes(),
            used: Mutex::default(),
            pools: Mutex::default(),
            checking: Semaphore::new(CONCURRENT_CHECKS),
            in_line: AtomicUsize::new(0),
            answers: RateLimiter::new(ANSWERS_PER_MINUTE, 60),
            issued: RateLimiter::new(CHALLENGES_PER_MINUTE, 60),
            wrong: Mutex::default(),
        }
    }

    pub fn costs(&self) -> &Costs {
        &self.settings.costs
    }

    pub fn max_quota(&self) -> u64 {
        self.settings.max_quota
    }

    pub fn max_cost(&self) -> u64 {
        self.max_cost
    }

    /// A puzzle for `ip` to solve for quota.
    pub fn issue(&self, ip: IpAddr) -> Result<Challenge, &'static str> {
        if self.issued.check(ip, Instant::now()).is_err() {
            return Err("too many challenges, try again in a minute");
        }
        let memory_kib = self.settings.memory_kib;
        let expires = unix_secs() + LIFETIME_SECS;
        let random = hex(&random_bytes::<16>());
        let body = format!("{PUZZLE_ATTEMPTS}.{memory_kib}.{expires}.{random}");
        Ok(Challenge {
            challenge: format!("{body}.{}", hex(&self.sign(&challenge_message(&body, ip)))),
            attempts: PUZZLE_ATTEMPTS,
            memory_kib,
        })
    }

    /// Checks a solved puzzle from `ip` and adds its quota to `pool`, up
    /// to the maximum or, past it, to `saving_for` (the cost of the action
    /// the browser saves up for; see the top). Returns what the pool holds,
    /// or why the answer is refused.
    pub async fn deposit(
        self: &Arc<Self>,
        pool: &str,
        challenge: &str,
        nonce: u64,
        saving_for: u64,
        ip: IpAddr,
    ) -> Result<Balance, &'static str> {
        if !is_valid_pool_id(pool) {
            return Err("invalid pool");
        }
        if self.answers.check(ip, Instant::now()).is_err() {
            return Err("too many answers, try again in a minute");
        }
        if self.shut_out(ip) {
            return Err("too many wrong answers, try again in 10 minutes");
        }
        let parsed = self.parse(challenge, ip).ok_or("invalid challenge")?;
        if parsed.expires < unix_secs() {
            return Err("the challenge expired");
        }
        if self.used.lock().unwrap().contains_key(parsed.random) {
            return Err("the challenge was already used");
        }

        let solved = {
            let _in_line = InLine::join(&self.in_line).ok_or(BUSY)?;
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
            self.count_wrong(ip);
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
            pools.retain(|_, p| {
                self.fade(p, now);
                p.quota + p.extra >= 1.0
            });
        }
        let entry = pools.entry(pool.to_owned()).or_insert(Pool {
            quota: 0.0,
            extra: 0.0,
            updated: now,
        });
        self.fade(entry, now);
        let extra_room = match saving_for.min(self.max_cost) {
            cost if cost > self.settings.max_quota => {
                cost - self.settings.max_quota + PUZZLE_ATTEMPTS
            }
            _ => 0,
        };
        self.add(entry, parsed.attempts as f64, extra_room as f64);
        Ok(balance(entry))
    }

    /// What `pool` holds now.
    pub fn balance(&self, pool: &str) -> Balance {
        let mut pools = self.pools.lock().unwrap();
        pools.get_mut(pool).map_or_else(Balance::default, |p| {
            self.fade(p, Instant::now());
            balance(p)
        })
    }

    /// Takes `cost` quota from `pool`; returns what is left. Only an
    /// action costing more than `max_quota` can use `extra` (first).
    pub fn spend(&self, pool: &str, cost: u64) -> Result<Balance, Short> {
        let mut pools = self.pools.lock().unwrap();
        let Some(entry) = pools.get_mut(pool) else {
            return Err(Short { quota: 0, cost });
        };
        self.fade(entry, Instant::now());
        let usable_extra = if cost > self.settings.max_quota {
            entry.extra
        } else {
            0.0
        };
        let cost_f = cost as f64;
        if entry.quota + usable_extra < cost_f {
            return Err(Short {
                quota: (entry.quota + usable_extra) as u64,
                cost,
            });
        }
        let from_extra = usable_extra.min(cost_f);
        entry.extra -= from_extra;
        entry.quota -= cost_f - from_extra;
        Ok(balance(entry))
    }

    /// Gives quota back, e.g. for a message that couldn't be stored.
    pub fn refund(&self, pool: &str, quota: u64) {
        let mut pools = self.pools.lock().unwrap();
        if let Some(entry) = pools.get_mut(pool) {
            self.fade(entry, Instant::now());
            let extra_room =
                self.max_cost.saturating_sub(self.settings.max_quota) + PUZZLE_ATTEMPTS;
            self.add(entry, quota as f64, extra_room as f64);
        }
    }

    /// Whether `ip` sent too many wrong answers lately.
    fn shut_out(&self, ip: IpAddr) -> bool {
        let wrong = self.wrong.lock().unwrap();
        wrong
            .get(&client_key(ip))
            .is_some_and(|&(count, since)| count >= WRONG_ANSWERS && since.elapsed() < SHUT_OUT)
    }

    fn count_wrong(&self, ip: IpAddr) {
        let mut wrong = self.wrong.lock().unwrap();
        let now = Instant::now();
        if wrong.len() >= SWEEP_AT {
            wrong.retain(|_, &mut (_, since)| now.duration_since(since) < SHUT_OUT);
        }
        let entry = wrong.entry(client_key(ip)).or_insert((0, now));
        if now.duration_since(entry.1) >= SHUT_OUT {
            *entry = (0, now); // a new count, from the next wrong answer
        }
        entry.0 += 1;
    }

    /// Adds `quota` to a pool: up to `max_quota`, then into `extra` up to
    /// `extra_room` (without taking away any it already has).
    fn add(&self, pool: &mut Pool, quota: f64, extra_room: f64) {
        let max = self.settings.max_quota as f64;
        let total = pool.quota + quota;
        pool.quota = total.min(max);
        let overflow = (total - max).max(0.0);
        pool.extra = pool.extra.max((pool.extra + overflow).min(extra_room));
    }

    /// Brings a pool up to `now`, fading its quota since it last changed.
    fn fade(&self, pool: &mut Pool, now: Instant) {
        let hours = now.saturating_duration_since(pool.updated).as_secs_f64() / 3600.0;
        let keep = (1.0 - self.settings.decay_percent_per_hour / 100.0).max(0.0);
        let factor = keep.powf(hours);
        pool.quota *= factor;
        pool.extra *= factor;
        pool.updated = now;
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

    /// A challenge's parts, if we gave it to `ip`.
    fn parse<'a>(&self, challenge: &'a str, ip: IpAddr) -> Option<Parsed<'a>> {
        let (body, signature) = challenge.rsplit_once('.')?;
        // The whole signature: a shortened one would be easy to guess.
        let signature = unhex(signature).filter(|s| s.len() == 16)?;
        let mut mac = self.mac();
        mac.update(&challenge_message(body, ip));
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
    format!("ticket.{file}.{until}.{}", client_key(ip)).into_bytes()
}

fn challenge_message(body: &str, ip: IpAddr) -> Vec<u8> {
    format!("challenge.{body}.{}", client_key(ip)).into_bytes()
}

/// A place among the answers being checked or waiting for it, given up
/// when dropped (also when the request is abandoned).
struct InLine<'a>(&'a AtomicUsize);

impl<'a> InLine<'a> {
    fn join(count: &'a AtomicUsize) -> Option<InLine<'a>> {
        let before = count.fetch_add(1, Ordering::SeqCst);
        let line = InLine(count);
        (before < CONCURRENT_CHECKS + MAX_WAITING).then_some(line)
    }
}

impl Drop for InLine<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Pool ids are made up by browsers: 32 hex digits.
fn balance(pool: &Pool) -> Balance {
    Balance {
        quota: pool.quota as u64,
        extra: pool.extra as u64,
    }
}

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

    fn challenges(max_quota: u64) -> Arc<Challenges> {
        with_decay(max_quota, 0.0)
    }

    fn with_decay(max_quota: u64, decay_percent_per_hour: f64) -> Arc<Challenges> {
        Arc::new(Challenges::new(Settings {
            memory_kib: 64,
            costs: Costs {
                join: 1500,
                message: 500,
                upload: 1000,
                upload_per_mb: 100,
                download: 200,
                download_per_mb: 50,
                relay: 200,
                relay_per_mb: 20,
            },
            max_quota,
            decay_percent_per_hour,
            max_file_bytes: 100 * MIB, // so the most expensive action costs 11,000
        }))
    }

    async fn deposit(challenges: &Arc<Challenges>, saving_for: u64) -> Balance {
        let c = challenges.issue(IP).unwrap();
        let nonce = solve(&c);
        challenges
            .deposit(POOL, &c.challenge, nonce, saving_for, IP)
            .await
            .unwrap()
    }

    fn b(quota: u64, extra: u64) -> Balance {
        Balance { quota, extra }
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
    async fn solved_puzzles_become_quota_to_spend() {
        let challenges = challenges(2500);
        assert_eq!(challenges.balance(POOL), b(0, 0));
        // Up to the maximum.
        for expected in [1000, 2000, 2500] {
            assert_eq!(deposit(&challenges, 0).await, b(expected, 0));
        }
        assert_eq!(challenges.spend(POOL, 1500), Ok(b(1000, 0)));
        assert_eq!(
            challenges.spend(POOL, 1500),
            Err(Short {
                quota: 1000,
                cost: 1500
            })
        );
        challenges.refund(POOL, 100);
        assert_eq!(challenges.balance(POOL), b(1100, 0));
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
        let c = challenges.issue(IP).unwrap();
        let nonce = solve(&c);
        assert!(
            challenges
                .deposit(POOL, &c.challenge, nonce, 0, IP)
                .await
                .is_ok()
        );
        assert_eq!(
            challenges.deposit(POOL, &c.challenge, nonce, 0, IP).await,
            Err("the challenge was already used")
        );

        let c = challenges.issue(IP).unwrap();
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
            challenges.deposit(POOL, &c.challenge, wrong, 0, IP).await,
            Err("wrong answer")
        );
        // A shortened signature.
        let (body, signature) = c.challenge.rsplit_once('.').unwrap();
        let short = format!("{body}.{}", &signature[..2]);
        assert_eq!(
            challenges.deposit(POOL, &short, nonce, 0, IP).await,
            Err("invalid challenge")
        );
        // Making it easier breaks the signature.
        let easier = c.challenge.replacen("1000.", "1.", 1);
        assert_eq!(
            challenges.deposit(POOL, &easier, 0, 0, IP).await,
            Err("invalid challenge")
        );
        // A challenge from another server (another secret).
        let other = self::challenges(1000).issue(IP).unwrap();
        let nonce = solve(&other);
        assert_eq!(
            challenges
                .deposit(POOL, &other.challenge, nonce, 0, IP)
                .await,
            Err("invalid challenge")
        );
    }

    #[tokio::test]
    async fn quota_past_the_maximum_is_only_for_actions_that_cost_more() {
        let challenges = challenges(2500);
        // Without saving for anything, the overflow is lost.
        for _ in 0..3 {
            deposit(&challenges, 0).await;
        }
        assert_eq!(deposit(&challenges, 0).await, b(2500, 0));
        // Saving for an upload of 4,000: extra up to what it costs, and a
        // puzzle more.
        assert_eq!(deposit(&challenges, 4000).await, b(2500, 1000));
        assert_eq!(deposit(&challenges, 4000).await, b(2500, 2000));
        assert_eq!(deposit(&challenges, 4000).await, b(2500, 2500));
        assert_eq!(deposit(&challenges, 4000).await, b(2500, 2500));
        // Things costing up to the maximum can't use the extra.
        assert_eq!(challenges.spend(POOL, 500), Ok(b(2000, 2500)));
        assert!(challenges.spend(POOL, 2100).is_err());
        // The upload uses the extra first.
        assert_eq!(challenges.spend(POOL, 4000), Ok(b(500, 0)));
        assert!(challenges.spend(POOL, 4000).is_err());
        // At most the most expensive action (11,000) can be saved for.
        for _ in 0..14 {
            deposit(&challenges, 1_000_000).await;
        }
        assert_eq!(challenges.balance(POOL), b(2500, 9500));
    }

    #[test]
    fn quota_slowly_fades() {
        let challenges = with_decay(100_000, 10.0);
        let start = Instant::now();
        let mut pool = Pool {
            quota: 1000.0,
            extra: 2000.0,
            updated: start,
        };
        let later = |hours: u64| start + Duration::from_secs(hours * 3600);
        challenges.fade(&mut pool, later(1));
        assert_eq!((pool.quota.round(), pool.extra.round()), (900.0, 1800.0));
        challenges.fade(&mut pool, later(2));
        assert_eq!((pool.quota.round(), pool.extra.round()), (810.0, 1620.0));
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
        // Anything counts, even what is quick to turn away.
        let mut refused = false;
        for _ in 0..ANSWERS_PER_MINUTE + 50 {
            if challenges.deposit(POOL, "x", 0, 0, IP).await
                == Err("too many answers, try again in a minute")
            {
                refused = true;
                break;
            }
        }
        assert!(refused);
        // And getting challenges.
        let mut refused = false;
        for _ in 0..CHALLENGES_PER_MINUTE + 50 {
            if challenges.issue(IP).is_err() {
                refused = true;
                break;
            }
        }
        assert!(refused);
    }

    #[tokio::test]
    async fn wrong_answers_shut_a_client_out() {
        let challenges = challenges(100_000);
        let wrong = |c: &Challenge| {
            let target = pow::target(c.attempts);
            let mut solver = pow::Solver::new(c.memory_kib).unwrap();
            (0..)
                .find(|&n| !solver.attempt(c.challenge.as_bytes(), n, target))
                .unwrap()
        };
        for _ in 0..WRONG_ANSWERS {
            let c = challenges.issue(IP).unwrap();
            let nonce = wrong(&c);
            assert_eq!(
                challenges.deposit(POOL, &c.challenge, nonce, 0, IP).await,
                Err("wrong answer")
            );
        }
        // Even a right answer is turned away now, before it is checked.
        let c = challenges.issue(IP).unwrap();
        let nonce = solve(&c);
        assert_eq!(
            challenges.deposit(POOL, &c.challenge, nonce, 0, IP).await,
            Err("too many wrong answers, try again in 10 minutes")
        );
        // The rest of its IPv6 block is shut out with it.
        let v6 = |s: &str| s.parse::<IpAddr>().unwrap();
        for _ in 0..WRONG_ANSWERS {
            let c = challenges.issue(v6("2001:db8::1")).unwrap();
            let nonce = wrong(&c);
            let _ = challenges
                .deposit(POOL, &c.challenge, nonce, 0, v6("2001:db8::1"))
                .await;
        }
        let c = challenges.issue(v6("2001:db8::2")).unwrap();
        let nonce = solve(&c);
        assert!(
            challenges
                .deposit(POOL, &c.challenge, nonce, 0, v6("2001:db8::2"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn challenges_work_only_for_whoever_got_them() {
        let challenges = challenges(100_000);
        let c = challenges.issue(IP).unwrap();
        let nonce = solve(&c);
        let other: IpAddr = "10.0.0.2".parse().unwrap();
        assert_eq!(
            challenges
                .deposit(POOL, &c.challenge, nonce, 0, other)
                .await,
            Err("invalid challenge")
        );
        assert!(
            challenges
                .deposit(POOL, &c.challenge, nonce, 0, IP)
                .await
                .is_ok()
        );
    }

    #[test]
    fn answers_past_the_waiting_line_are_turned_away() {
        let count = AtomicUsize::new(0);
        let places: Vec<_> = (0..CONCURRENT_CHECKS + MAX_WAITING)
            .map(|_| InLine::join(&count).unwrap())
            .collect();
        assert!(InLine::join(&count).is_none());
        drop(places);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert!(InLine::join(&count).is_some());
    }
}

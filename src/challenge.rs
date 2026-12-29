//! Proof of work: browsers solve a puzzle before joining a room and before
//! each upload, so automating either takes real computing power.
//!
//! The puzzle (see the `pow` crate): find a nonce whose Argon2id hash,
//! salted with a challenge from us, is below a target set by the average
//! number of attempts it should take. Each attempt needs `memory_kib` of
//! memory, which takes away most of a graphics card's advantage. We check a
//! single attempt (about 1 ms at 4 MiB).
//!
//! Challenges are signed rather than stored: one carries its purpose, its
//! difficulty and its expiry time, and the signature proves we made it.
//! Answered ones are remembered until they expire, so each counts once.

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

/// How long a challenge may take to be solved and used.
const LIFETIME_SECS: u64 = 600;
/// Most answers checked at the same time (each takes a processor core and
/// `memory_kib` of memory for about a millisecond).
const CONCURRENT_CHECKS: usize = 2;
/// Most answers one client (IP address) may send per minute, right or
/// wrong; a room with many attached files needs a few at once.
const ANSWERS_PER_MINUTE: u32 = 30;

pub struct Settings {
    pub memory_kib: u32,
    pub join_attempts: u64,
    pub upload_attempts: u64,
    pub upload_attempts_per_mb: u64,
}

pub struct Challenges {
    settings: Settings,
    secret: [u8; 32],
    /// Answered challenges (by their random part) and when they expire.
    used: Mutex<HashMap<String, u64>>,
    checking: Semaphore,
    answers: RateLimiter,
}

/// What a challenge allows once solved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Purpose {
    Join,
    /// Uploading one file of up to this many bytes.
    Upload(u64),
}

/// A challenge as sent to browsers.
#[derive(Debug, Serialize)]
pub struct Challenge {
    pub challenge: String,
    /// How many attempts it takes on average (sets the target).
    pub attempts: u64,
    pub memory_kib: u32,
}

impl Challenges {
    pub fn new(settings: Settings) -> Challenges {
        Challenges {
            settings,
            secret: random_bytes(),
            used: Mutex::default(),
            checking: Semaphore::new(CONCURRENT_CHECKS),
            answers: RateLimiter::new(ANSWERS_PER_MINUTE, 60),
        }
    }

    pub fn issue(&self, purpose: Purpose) -> Challenge {
        let s = &self.settings;
        let (kind, bytes, attempts) = match purpose {
            Purpose::Join => ("join", 0, s.join_attempts),
            Purpose::Upload(bytes) => {
                let mb = bytes.div_ceil(1024 * 1024);
                (
                    "upload",
                    bytes,
                    s.upload_attempts + s.upload_attempts_per_mb * mb,
                )
            }
        };
        let expires = unix_secs() + LIFETIME_SECS;
        let random = hex(&random_bytes::<16>());
        let body = format!(
            "{kind}.{bytes}.{attempts}.{}.{expires}.{random}",
            s.memory_kib
        );
        Challenge {
            challenge: format!("{body}.{}", hex(&self.sign(&body))),
            attempts,
            memory_kib: s.memory_kib,
        }
    }

    /// Checks an answer from `ip`; once accepted, the challenge can't be
    /// used again. Says what it allows, or why it is refused.
    pub async fn check(
        self: &Arc<Self>,
        challenge: &str,
        nonce: u64,
        ip: IpAddr,
    ) -> Result<Purpose, &'static str> {
        if self.answers.check(ip, Instant::now()).is_err() {
            return Err("too many attempts, try again in a minute");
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
        Ok(parsed.purpose)
    }

    fn parse<'a>(&self, challenge: &'a str) -> Option<Parsed<'a>> {
        let (body, signature) = challenge.rsplit_once('.')?;
        // The whole signature: a shortened one would be easy to guess.
        let signature = unhex(signature).filter(|s| s.len() == 16)?;
        self.mac(body).verify_truncated_left(&signature).ok()?;
        let parts: Vec<&str> = body.split('.').collect();
        let [kind, bytes, attempts, memory_kib, expires, random] = parts[..] else {
            return None;
        };
        let purpose = match kind {
            "join" => Purpose::Join,
            "upload" => Purpose::Upload(bytes.parse().ok()?),
            _ => return None,
        };
        Some(Parsed {
            purpose,
            attempts: attempts.parse().ok()?,
            memory_kib: memory_kib.parse().ok()?,
            expires: expires.parse().ok()?,
            random,
        })
    }

    fn mac(&self, body: &str) -> Hmac<Sha1> {
        let mut mac = Hmac::<Sha1>::new_from_slice(&self.secret).expect("HMAC takes any key");
        mac.update(body.as_bytes());
        mac
    }

    fn sign(&self, body: &str) -> [u8; 16] {
        self.mac(body).finalize().into_bytes()[..16]
            .try_into()
            .unwrap()
    }
}

struct Parsed<'a> {
    purpose: Purpose,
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

/// How long a browser has to answer the join challenge.
pub const JOIN_ANSWER_TIMEOUT: Duration = Duration::from_secs(180);

#[cfg(test)]
mod tests {
    use super::*;

    fn challenges(attempts: u64) -> Arc<Challenges> {
        Arc::new(Challenges::new(Settings {
            memory_kib: 64,
            join_attempts: attempts,
            upload_attempts: attempts,
            upload_attempts_per_mb: 10,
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

    #[tokio::test]
    async fn a_solved_challenge_counts_once() {
        let challenges = challenges(20);
        let c = challenges.issue(Purpose::Join);
        let nonce = solve(&c);
        assert_eq!(
            challenges.check(&c.challenge, nonce, IP).await,
            Ok(Purpose::Join)
        );
        assert_eq!(
            challenges.check(&c.challenge, nonce, IP).await,
            Err("the challenge was already used")
        );
    }

    #[tokio::test]
    async fn wrong_answers_and_forged_challenges_are_refused() {
        let challenges = challenges(1000);
        let c = challenges.issue(Purpose::Join);
        let nonce = solve(&c);
        // Almost every other nonce is wrong at 1000 attempts.
        let wrong = (nonce + 1..)
            .find(|&n| {
                !pow::Solver::new(64)
                    .unwrap()
                    .attempt(c.challenge.as_bytes(), n, pow::target(1000))
            })
            .unwrap();
        assert_eq!(
            challenges.check(&c.challenge, wrong, IP).await,
            Err("wrong answer")
        );

        // A shortened signature.
        let (body, signature) = c.challenge.rsplit_once('.').unwrap();
        let short = format!("{body}.{}", &signature[..2]);
        assert_eq!(
            challenges.check(&short, nonce, IP).await,
            Err("invalid challenge")
        );

        // Lowering the difficulty breaks the signature.
        let easier = c.challenge.replacen(".1000.", ".1.", 1);
        assert_eq!(
            challenges.check(&easier, 0, IP).await,
            Err("invalid challenge")
        );
        // A challenge from another server (another secret).
        let other = self::challenges(1).issue(Purpose::Join);
        assert_eq!(
            challenges.check(&other.challenge, 0, IP).await,
            Err("invalid challenge")
        );
    }

    #[tokio::test]
    async fn uploads_cost_more_for_bigger_files() {
        let challenges = challenges(5);
        let c = challenges.issue(Purpose::Upload(3 * 1024 * 1024 + 1));
        assert_eq!(c.attempts, 5 + 4 * 10);
        let nonce = solve(&c);
        assert_eq!(
            challenges.check(&c.challenge, nonce, IP).await,
            Ok(Purpose::Upload(3 * 1024 * 1024 + 1))
        );
    }

    #[tokio::test]
    async fn answers_per_client_are_limited() {
        let challenges = challenges(1);
        for _ in 0..ANSWERS_PER_MINUTE {
            let c = challenges.issue(Purpose::Join);
            assert!(challenges.check(&c.challenge, 0, IP).await.is_ok());
        }
        let c = challenges.issue(Purpose::Join);
        assert_eq!(
            challenges.check(&c.challenge, 0, IP).await,
            Err("too many attempts, try again in a minute")
        );
    }
}

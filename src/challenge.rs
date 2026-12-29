//! Proof of work: browsers solve a puzzle before joining a room, before
//! each message, each upload and each download, so automating any of them
//! takes real computing power.
//!
//! The puzzle (see the `pow` crate): find a nonce whose Argon2id hash,
//! salted with a challenge from us, is below a target set by the average
//! number of attempts it should take. Each attempt needs `memory_kib` of
//! memory, which takes away most of a graphics card's advantage. We check a
//! single attempt (about 1 ms at 4 MiB).
//!
//! Challenges are signed rather than stored: one carries its purpose, its
//! difficulty and its expiry time, and the signature proves we made it.
//! Answered ones are remembered until they expire, so each counts once;
//! except that a solved download challenge works for its file for an hour,
//! from the same IP address only (a video player asks for its file many
//! times, in parts).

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
/// wrong: every message, upload and download takes one, and a room full of
/// images takes many at once.
const ANSWERS_PER_MINUTE: u32 = 300;
/// How long a solved download challenge unlocks its file.
const TICKET_SECS: u64 = 3600;

pub struct Settings {
    pub memory_kib: u32,
    pub join_attempts: u64,
    pub upload_attempts: u64,
    pub upload_attempts_per_mb: u64,
    pub message_attempts: u64,
    pub download_attempts: u64,
    pub download_attempts_per_mb: u64,
}

pub struct Challenges {
    settings: Settings,
    secret: [u8; 32],
    /// Answered challenges (by their random part) and when they expire.
    used: Mutex<HashMap<String, u64>>,
    /// Solved download challenges (the whole challenge and nonce): their
    /// file, until when they unlock it, and for which client.
    tickets: Mutex<HashMap<(String, u64), Ticket>>,
    checking: Semaphore,
    answers: RateLimiter,
}

/// What a challenge allows once solved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Purpose {
    Join,
    /// Sending one chat message.
    Message,
    /// Uploading one file of up to this many bytes.
    Upload(u64),
    /// Downloading the file with this id (see `files::is_valid_file_id`).
    Download(u128),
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
            tickets: Mutex::default(),
            checking: Semaphore::new(CONCURRENT_CHECKS),
            answers: RateLimiter::new(ANSWERS_PER_MINUTE, 60),
        }
    }

    /// A challenge for `purpose`; `bytes` is the size of the file to
    /// upload or download (bigger files take more attempts).
    pub fn issue(&self, purpose: Purpose, bytes: u64) -> Challenge {
        let s = &self.settings;
        let mb = bytes.div_ceil(1024 * 1024);
        let (kind, arg, attempts) = match purpose {
            Purpose::Join => ("join", "0".into(), s.join_attempts),
            Purpose::Message => ("message", "0".into(), s.message_attempts),
            Purpose::Upload(max) => (
                "upload",
                max.to_string(),
                s.upload_attempts + s.upload_attempts_per_mb * mb,
            ),
            Purpose::Download(file) => (
                "download",
                format!("{file:032x}"),
                s.download_attempts + s.download_attempts_per_mb * mb,
            ),
        };
        let expires = unix_secs() + LIFETIME_SECS;
        let random = hex(&random_bytes::<16>());
        let body = format!(
            "{kind}.{arg}.{attempts}.{}.{expires}.{random}",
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

    /// Checks a download of `file`: a newly solved challenge for it, or
    /// one solved within the last hour from the same IP address.
    pub async fn check_download(
        self: &Arc<Self>,
        challenge: &str,
        nonce: u64,
        file: u128,
        ip: IpAddr,
    ) -> Result<(), &'static str> {
        let key = (challenge.to_owned(), nonce);
        let now = unix_secs();
        if let Some(ticket) = self.tickets.lock().unwrap().get(&key) {
            return if ticket.file != file {
                Err("wrong challenge")
            } else if ticket.until < now {
                Err("the link expired: open the file from the chat again")
            } else if ticket.ip != ip {
                Err("this link only works for whoever opened it: open the file from the chat")
            } else {
                Ok(())
            };
        }
        if self.check(challenge, nonce, ip).await? != Purpose::Download(file) {
            return Err("wrong challenge");
        }
        let mut tickets = self.tickets.lock().unwrap();
        if tickets.len() >= 1024 {
            tickets.retain(|_, t| t.until >= now);
        }
        let until = now + TICKET_SECS;
        tickets.insert(key, Ticket { file, until, ip });
        Ok(())
    }

    fn parse<'a>(&self, challenge: &'a str) -> Option<Parsed<'a>> {
        let (body, signature) = challenge.rsplit_once('.')?;
        // The whole signature: a shortened one would be easy to guess.
        let signature = unhex(signature).filter(|s| s.len() == 16)?;
        self.mac(body).verify_truncated_left(&signature).ok()?;
        let parts: Vec<&str> = body.split('.').collect();
        let [kind, arg, attempts, memory_kib, expires, random] = parts[..] else {
            return None;
        };
        let purpose = match kind {
            "join" => Purpose::Join,
            "message" => Purpose::Message,
            "upload" => Purpose::Upload(arg.parse().ok()?),
            "download" => Purpose::Download(u128::from_str_radix(arg, 16).ok()?),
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

struct Ticket {
    file: u128,
    until: u64,
    ip: IpAddr,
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
            message_attempts: attempts,
            download_attempts: attempts,
            download_attempts_per_mb: 10,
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
        let c = challenges.issue(Purpose::Join, 0);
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
        let c = challenges.issue(Purpose::Join, 0);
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
        let other = self::challenges(1).issue(Purpose::Join, 0);
        assert_eq!(
            challenges.check(&other.challenge, 0, IP).await,
            Err("invalid challenge")
        );
    }

    #[tokio::test]
    async fn uploads_cost_more_for_bigger_files() {
        let challenges = challenges(5);
        let c = challenges.issue(Purpose::Upload(3 * 1024 * 1024 + 1), 3 * 1024 * 1024 + 1);
        assert_eq!(c.attempts, 5 + 4 * 10);
        let nonce = solve(&c);
        assert_eq!(
            challenges.check(&c.challenge, nonce, IP).await,
            Ok(Purpose::Upload(3 * 1024 * 1024 + 1))
        );
    }

    #[tokio::test]
    async fn a_download_challenge_unlocks_its_file_for_a_while() {
        let challenges = challenges(5);
        let file = 0xabcd_u128;
        let c = challenges.issue(Purpose::Download(file), 10);
        let nonce = solve(&c);
        // Not for another file.
        assert_eq!(
            challenges
                .check_download(&c.challenge, nonce, file + 1, IP)
                .await,
            Err("wrong challenge")
        );
        let c = challenges.issue(Purpose::Download(file), 10);
        let nonce = solve(&c);
        for _ in 0..3 {
            assert_eq!(
                challenges
                    .check_download(&c.challenge, nonce, file, IP)
                    .await,
                Ok(())
            );
        }
        // Only for whoever solved it.
        let other: IpAddr = "10.1.2.3".parse().unwrap();
        assert!(
            challenges
                .check_download(&c.challenge, nonce, file, other)
                .await
                .is_err()
        );
        // A message challenge is no download ticket.
        let m = challenges.issue(Purpose::Message, 0);
        let nonce = solve(&m);
        assert_eq!(
            challenges
                .check_download(&m.challenge, nonce, file, IP)
                .await,
            Err("wrong challenge")
        );
    }

    #[tokio::test]
    async fn answers_per_client_are_limited() {
        let challenges = challenges(1);
        for _ in 0..ANSWERS_PER_MINUTE {
            let c = challenges.issue(Purpose::Join, 0);
            assert!(challenges.check(&c.challenge, 0, IP).await.is_ok());
        }
        // The limit refills a little while the test runs.
        let mut refused = false;
        for _ in 0..50 {
            let c = challenges.issue(Purpose::Join, 0);
            if challenges.check(&c.challenge, 0, IP).await
                == Err("too many attempts, try again in a minute")
            {
                refused = true;
                break;
            }
        }
        assert!(refused);
    }
}

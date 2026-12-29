//! A TURN server (RFC 8656), over UDP, for screen sharing and voice chat.
//!
//! When two browsers can't reach each other directly (strict firewalls,
//! some mobile networks), each can ask the TURN server for a "relay": a UDP
//! port on the server. Whatever a browser sends through the server goes out
//! of its relay port to the other browser, and whatever arrives at the
//! relay port comes back to it.
//!
//! - Only members of a room can relay: each gets temporary credentials in
//!   the welcome message, so this is not an open relay for the internet.
//! - A relay only passes on packets to and from addresses its browser has
//!   given permission for, and never into the server's own machine or
//!   private network (unless the server itself is on a private network).
//! - Relayed traffic counts against the client's and the server-wide speed
//!   limits; over them, packets are dropped.
//! - With quota on (see `challenge.rs`), a relay is paid for from the
//!   member's pool when it is set up, and then per MiB relayed (both
//!   ways). When the pool can't pay, the relay drops packets until it can.
//!
//! TURN messages arrive on the STUN port and are passed here by `stun.rs`.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde::Serialize;
use sha1::Sha1;
use tokio::{net::UdpSocket, task::JoinHandle};

use crate::{
    challenge::Challenges,
    stun::{Builder, FAMILY_IPV4, Message, attr},
    throttle::{ClientLimits, Throttle},
};

const REALM: &str = "discord2";

// Message methods.
const ALLOCATE: u16 = 0x003;
const REFRESH: u16 = 0x004;
const SEND: u16 = 0x006;
const DATA: u16 = 0x007;
const CREATE_PERMISSION: u16 = 0x008;
const CHANNEL_BIND: u16 = 0x009;

// Message classes.
const REQUEST: u16 = 0;
const INDICATION: u16 = 1;
const SUCCESS: u16 = 2;
const ERROR: u16 = 3;

/// The only transport we relay (REQUESTED-TRANSPORT): UDP.
const UDP: u8 = 17;
const DEFAULT_LIFETIME: u32 = 600;
const MAX_LIFETIME: u32 = 3600;
const PERMISSION_LIFETIME: Duration = Duration::from_secs(300);
const CHANNEL_LIFETIME: Duration = Duration::from_secs(600);
const CREDENTIAL_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const NONCE_LIFETIME_SECS: u64 = 60 * 60;
/// Relayed traffic is paid for per this many bytes.
const MIB: u64 = 1024 * 1024;
/// How long a relay whose pool couldn't pay waits before trying again.
const UNPAID_PAUSE: Duration = Duration::from_secs(1);
/// Credentials are given to everyone who joins a room; this many at once
/// at most.
const MAX_CREDENTIALS: usize = 10_000;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(10);

/// A message type is a method and a class, with their bits interleaved.
fn message_type(method: u16, class: u16) -> u16 {
    (method & 0x000F)
        | ((method & 0x0070) << 1)
        | ((method & 0x0F80) << 2)
        | ((class & 1) << 4)
        | ((class & 2) << 7)
}

fn method_of(kind: u16) -> u16 {
    (kind & 0x000F) | ((kind & 0x00E0) >> 1) | ((kind & 0x3E00) >> 2)
}

fn class_of(kind: u16) -> u16 {
    ((kind >> 4) & 1) | ((kind >> 7) & 2)
}

pub struct Settings {
    /// The address relays are reachable at; `None`: the address the
    /// browser reached the website at.
    pub public_ip: Option<Ipv4Addr>,
    pub port_min: u16,
    pub port_max: u16,
    pub max_allocations_per_client: usize,
}

/// What a browser needs to use the TURN server; sent in the welcome.
#[derive(Clone, Debug, Serialize)]
pub struct Credentials {
    pub port: u16,
    pub username: String,
    pub credential: String,
}

pub struct Turn {
    /// The STUN/TURN socket that browsers talk to.
    socket: Arc<UdpSocket>,
    throttle: Arc<Throttle>,
    /// Charges relays to members' quota, if quota is on.
    challenges: Option<Arc<Challenges>>,
    settings: Settings,
    /// Signs nonces, so they need not be stored.
    secret: [u8; 32],
    credentials: Mutex<HashMap<String, Credential>>,
    /// By the browser's address.
    allocations: Mutex<HashMap<SocketAddr, Allocation>>,
}

struct Credential {
    /// MD5 of "username:realm:password", as TURN uses it.
    key: [u8; 16],
    /// Where this member reaches the server, so where its relays are.
    relay_ip: Ipv4Addr,
    /// The quota pool this member's relays are paid from.
    pool: Option<String>,
    expires: Instant,
}

/// One browser's relay.
struct Allocation {
    username: String,
    key: [u8; 16],
    relay: Arc<UdpSocket>,
    /// The relay as the rest of the internet sees it.
    relay_addr: SocketAddr,
    expires: Instant,
    /// Peers (by IP address) the relay may exchange packets with.
    permissions: HashMap<IpAddr, Instant>,
    /// Channel number -> peer, for the compact ChannelData format.
    channels: HashMap<u16, (SocketAddr, Instant)>,
    limits: ClientLimits,
    /// The quota pool it is paid from.
    pool: Option<String>,
    /// Bytes relayed since the last MiB paid for.
    unpaid: u64,
    /// The pool couldn't pay: packets are dropped until then.
    paused_until: Option<Instant>,
    /// The Allocate request that created it, to answer a resent one.
    allocate_id: [u8; 12],
    allocate_response: Vec<u8>,
    /// Reads packets arriving at the relay.
    task: JoinHandle<()>,
}

impl Drop for Allocation {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Allocation {
    fn permitted(&self, peer: IpAddr, now: Instant) -> bool {
        self.permissions.get(&peer).is_some_and(|&t| t > now)
    }
}

/// Who sent an authenticated request.
struct Auth {
    username: String,
    key: [u8; 16],
    relay_ip: Ipv4Addr,
    pool: Option<String>,
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    for chunk in out.chunks_mut(16) {
        chunk.copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..chunk.len()]);
    }
    out
}

fn random_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Turn {
    pub fn new(
        socket: Arc<UdpSocket>,
        throttle: Arc<Throttle>,
        challenges: Option<Arc<Challenges>>,
        settings: Settings,
    ) -> Turn {
        Turn {
            socket,
            throttle,
            challenges,
            settings,
            secret: random_bytes(),
            credentials: Mutex::default(),
            allocations: Mutex::default(),
        }
    }

    // -------------------------------------------------------- credentials

    /// Credentials for a member who reached the website at `host` (the
    /// Host header) and pays from `pool`, or `None` if relays can't be
    /// offered to them.
    pub async fn credentials_for(
        &self,
        host: Option<&str>,
        pool: Option<&str>,
    ) -> Option<Credentials> {
        let relay_ip = match self.settings.public_ip {
            Some(ip) => ip,
            None => resolve_host(host?).await?,
        };
        let mut credentials = self.credentials.lock().unwrap();
        if credentials.len() >= MAX_CREDENTIALS {
            let now = Instant::now();
            credentials.retain(|_, c| c.expires > now);
            if credentials.len() >= MAX_CREDENTIALS {
                tracing::warn!("turn: too many credentials handed out, not giving more");
                return None;
            }
        }
        let username = random_token();
        let password = random_token();
        let key = Md5::digest(format!("{username}:{REALM}:{password}")).into();
        credentials.insert(
            username.clone(),
            Credential {
                key,
                relay_ip,
                pool: pool.map(str::to_owned),
                expires: Instant::now() + CREDENTIAL_LIFETIME,
            },
        );
        Some(Credentials {
            port: self.socket.local_addr().map_or(0, |a| a.port()),
            username,
            credential: password,
        })
    }

    /// A nonce: the time, signed. Valid for an hour.
    fn new_nonce(&self) -> String {
        let now = unix_secs();
        format!("{now:x}-{}", hex(&self.sign(now)))
    }

    fn nonce_is_valid(&self, nonce: &str) -> bool {
        let Some((time, signature)) = nonce.split_once('-') else {
            return false;
        };
        let Ok(time) = u64::from_str_radix(time, 16) else {
            return false;
        };
        signature == hex(&self.sign(time)) && unix_secs().saturating_sub(time) < NONCE_LIFETIME_SECS
    }

    fn sign(&self, time: u64) -> [u8; 8] {
        let mut mac = Hmac::<Sha1>::new_from_slice(&self.secret).expect("HMAC takes any key");
        mac.update(&time.to_be_bytes());
        mac.finalize().into_bytes()[..8].try_into().unwrap()
    }

    fn authenticate(&self, msg: &Message, from: SocketAddr) -> Result<Auth, Vec<u8>> {
        if !msg.has(attr::MESSAGE_INTEGRITY) {
            return Err(self.error(msg, 401, "Unauthorized", None));
        }
        let (Some(username), Some(realm), Some(nonce)) = (
            msg.get_str(attr::USERNAME),
            msg.get_str(attr::REALM),
            msg.get_str(attr::NONCE),
        ) else {
            return Err(self.error(msg, 400, "Bad Request", None));
        };
        if realm != REALM {
            return Err(self.error(msg, 401, "Unauthorized", None));
        }
        if !self.nonce_is_valid(nonce) {
            return Err(self.error(msg, 438, "Stale Nonce", None));
        }
        // Expired credentials still work for the relay they set up, so a
        // call doesn't break after a day.
        let found = {
            let credentials = self.credentials.lock().unwrap();
            credentials
                .get(username)
                .filter(|c| c.expires > Instant::now())
                .map(|c| (c.key, c.relay_ip, c.pool.clone()))
        }
        .or_else(|| {
            let allocations = self.allocations.lock().unwrap();
            let a = allocations.get(&from).filter(|a| a.username == username)?;
            match a.relay_addr.ip() {
                IpAddr::V4(ip) => Some((a.key, ip, a.pool.clone())),
                IpAddr::V6(_) => None,
            }
        });
        let Some((key, relay_ip, pool)) = found else {
            return Err(self.error(msg, 401, "Unauthorized", None));
        };
        if !msg.check_integrity(&key) {
            return Err(self.error(msg, 401, "Unauthorized", None));
        }
        Ok(Auth {
            username: username.to_owned(),
            key,
            relay_ip,
            pool,
        })
    }

    // ----------------------------------------------------------- messages

    /// The limits of a browser that has a relay (for its replies).
    pub fn client_limits(&self, from: SocketAddr) -> Option<ClientLimits> {
        let allocations = self.allocations.lock().unwrap();
        allocations.get(&from).map(|a| a.limits.clone())
    }

    /// Handles a TURN request or indication; returns the reply, if any.
    pub fn handle_message(self: &Arc<Self>, msg: &Message, from: SocketAddr) -> Option<Vec<u8>> {
        let limits = self
            .client_limits(from)
            .unwrap_or_else(|| self.throttle.client_limits(from.ip()));
        if !self.throttle.receive_packet(Some(&limits), msg.len()) {
            return None;
        }
        match (method_of(msg.kind), class_of(msg.kind)) {
            (ALLOCATE, REQUEST) => Some(self.allocate(msg, from)),
            (REFRESH, REQUEST) => Some(self.refresh(msg, from)),
            (CREATE_PERMISSION, REQUEST) => Some(self.create_permission(msg, from)),
            (CHANNEL_BIND, REQUEST) => Some(self.channel_bind(msg, from)),
            (SEND, INDICATION) => {
                self.send_indication(msg, from);
                None
            }
            _ => None,
        }
    }

    fn success(&self, msg: &Message) -> Builder {
        Builder::new(
            message_type(method_of(msg.kind), SUCCESS),
            msg.transaction_id,
        )
    }

    /// An error reply. 401 and 438 carry a fresh nonce and no integrity
    /// (the client has no valid key yet); others are signed if possible.
    fn error(&self, msg: &Message, code: u16, reason: &str, key: Option<&[u8]>) -> Vec<u8> {
        let mut reply = Builder::new(message_type(method_of(msg.kind), ERROR), msg.transaction_id);
        reply.error(code, reason);
        if code == 401 || code == 438 {
            reply.attr(attr::REALM, REALM.as_bytes());
            reply.attr(attr::NONCE, self.new_nonce().as_bytes());
            return reply.finish(None);
        }
        reply.finish(key)
    }

    fn lifetime(msg: &Message) -> Option<u32> {
        let value = msg.get(attr::LIFETIME)?;
        Some(u32::from_be_bytes(value.get(..4)?.try_into().ok()?))
    }

    fn allocate(self: &Arc<Self>, msg: &Message, from: SocketAddr) -> Vec<u8> {
        let auth = match self.authenticate(msg, from) {
            Ok(auth) => auth,
            Err(reply) => return reply,
        };
        let key = Some(&auth.key[..]);
        let mut allocations = self.allocations.lock().unwrap();
        if let Some(existing) = allocations.get(&from) {
            // A resent request (our reply got lost) gets the same reply.
            if existing.allocate_id == msg.transaction_id {
                return existing.allocate_response.clone();
            }
            return self.error(msg, 437, "Allocation Mismatch", key);
        }
        match msg.get(attr::REQUESTED_TRANSPORT) {
            Some(value) if value.first() == Some(&UDP) => {}
            Some(_) => return self.error(msg, 442, "Unsupported Transport Protocol", key),
            None => return self.error(msg, 400, "Bad Request", key),
        }
        if msg
            .get(attr::REQUESTED_ADDRESS_FAMILY)
            .is_some_and(|f| f.first() != Some(&FAMILY_IPV4))
        {
            return self.error(msg, 440, "Address Family not Supported", key);
        }
        let from_ip = from.ip().to_canonical();
        let mine = allocations
            .keys()
            .filter(|a| a.ip().to_canonical() == from_ip)
            .count();
        if mine >= self.settings.max_allocations_per_client {
            return self.error(msg, 486, "Allocation Quota Reached", key);
        }
        // Paid for when set up (and refunded if it can't be).
        let paid = match (&self.challenges, &auth.pool) {
            (None, _) => None,
            (Some(_), None) => return self.error(msg, 401, "Unauthorized", key),
            (Some(challenges), Some(pool)) => {
                let cost = challenges.costs().relay;
                if challenges.spend(pool, cost).is_err() {
                    return self.error(msg, 486, "Not Enough Quota", key);
                }
                Some((challenges, pool, cost))
            }
        };
        let used: HashSet<u16> = allocations.values().map(|a| a.relay_addr.port()).collect();
        let Some(relay) = self.bind_relay(&used) else {
            tracing::warn!("turn: no free relay port");
            if let Some((challenges, pool, cost)) = paid {
                challenges.refund(pool, cost);
            }
            return self.error(msg, 508, "Insufficient Capacity", key);
        };
        let port = relay.local_addr().map_or(0, |a| a.port());
        let relay_addr = SocketAddr::new(IpAddr::V4(auth.relay_ip), port);
        let lifetime = Self::lifetime(msg).map_or(DEFAULT_LIFETIME, |l| {
            l.clamp(DEFAULT_LIFETIME, MAX_LIFETIME)
        });

        let mut reply = self.success(msg);
        reply.xor_address(attr::XOR_RELAYED_ADDRESS, relay_addr);
        reply.u32(attr::LIFETIME, lifetime);
        reply.xor_address(attr::XOR_MAPPED_ADDRESS, from);
        let reply = reply.finish(key);

        let task = tokio::spawn(relay_loop(Arc::downgrade(self), from, relay.clone()));
        allocations.insert(
            from,
            Allocation {
                username: auth.username,
                key: auth.key,
                relay,
                relay_addr,
                expires: Instant::now() + Duration::from_secs(lifetime.into()),
                permissions: HashMap::new(),
                channels: HashMap::new(),
                limits: self.throttle.client_limits(from.ip()),
                pool: auth.pool,
                unpaid: 0,
                paused_until: None,
                allocate_id: msg.transaction_id,
                allocate_response: reply.clone(),
                task,
            },
        );
        tracing::debug!(client = %from, relay = %relay_addr, "turn: relay opened");
        reply
    }

    /// Binds a free port of the relay range, starting at a random one.
    fn bind_relay(&self, used: &HashSet<u16>) -> Option<Arc<UdpSocket>> {
        let (min, max) = (self.settings.port_min, self.settings.port_max);
        let count = (max - min) as u32 + 1;
        let start = u32::from_be_bytes(random_bytes()) % count;
        for i in 0..count {
            let port = min + ((start + i) % count) as u16;
            if used.contains(&port) {
                continue;
            }
            let Ok(socket) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)) else {
                continue; // taken by another program
            };
            socket.set_nonblocking(true).ok()?;
            return UdpSocket::from_std(socket).ok().map(Arc::new);
        }
        None
    }

    /// Runs `f` on the browser's relay after checking its credentials;
    /// returns the reply.
    fn with_allocation(
        &self,
        msg: &Message,
        from: SocketAddr,
        f: impl FnOnce(&mut Allocation, &[u8]) -> Result<Builder, (u16, &'static str)>,
    ) -> Vec<u8> {
        let auth = match self.authenticate(msg, from) {
            Ok(auth) => auth,
            Err(reply) => return reply,
        };
        let key = Some(&auth.key[..]);
        let mut allocations = self.allocations.lock().unwrap();
        let Some(allocation) = allocations.get_mut(&from) else {
            return self.error(msg, 437, "Allocation Mismatch", key);
        };
        if allocation.username != auth.username {
            return self.error(msg, 441, "Wrong Credentials", key);
        }
        match f(allocation, &auth.key) {
            Ok(reply) => reply.finish(key),
            Err((code, reason)) => self.error(msg, code, reason, key),
        }
    }

    fn refresh(&self, msg: &Message, from: SocketAddr) -> Vec<u8> {
        let mut delete = false;
        let reply = self.with_allocation(msg, from, |allocation, _| {
            let lifetime = match Self::lifetime(msg) {
                Some(0) => {
                    delete = true;
                    0
                }
                requested => requested.map_or(DEFAULT_LIFETIME, |l| {
                    l.clamp(DEFAULT_LIFETIME, MAX_LIFETIME)
                }),
            };
            allocation.expires = Instant::now() + Duration::from_secs(lifetime.into());
            let mut reply = self.success(msg);
            reply.u32(attr::LIFETIME, lifetime);
            Ok(reply)
        });
        if delete {
            self.allocations.lock().unwrap().remove(&from);
            tracing::debug!(client = %from, "turn: relay closed");
        }
        reply
    }

    /// The peer addresses of a request, checked: IPv4 and allowed.
    fn peers(msg: &Message, relay_ip: IpAddr) -> Result<Vec<SocketAddr>, (u16, &'static str)> {
        let mut peers = Vec::new();
        for value in msg.get_all(attr::XOR_PEER_ADDRESS) {
            let peer = crate::stun::decode_xor_address(value, &msg.transaction_id)
                .ok_or((400, "Bad Request"))?;
            if !peer.is_ipv4() {
                return Err((443, "Peer Address Family Mismatch"));
            }
            if !peer_allowed(peer.ip(), relay_ip) {
                return Err((403, "Forbidden"));
            }
            peers.push(peer);
        }
        if peers.is_empty() {
            return Err((400, "Bad Request"));
        }
        Ok(peers)
    }

    fn create_permission(&self, msg: &Message, from: SocketAddr) -> Vec<u8> {
        self.with_allocation(msg, from, |allocation, _| {
            let peers = Self::peers(msg, allocation.relay_addr.ip())?;
            let expires = Instant::now() + PERMISSION_LIFETIME;
            for peer in peers {
                allocation.permissions.insert(peer.ip(), expires);
            }
            Ok(self.success(msg))
        })
    }

    fn channel_bind(&self, msg: &Message, from: SocketAddr) -> Vec<u8> {
        self.with_allocation(msg, from, |allocation, _| {
            let channel = msg
                .get(attr::CHANNEL_NUMBER)
                .and_then(|v| Some(u16::from_be_bytes(v.get(..2)?.try_into().ok()?)))
                .filter(|c| (0x4000..=0x4FFF).contains(c))
                .ok_or((400, "Bad Request"))?;
            let peers = Self::peers(msg, allocation.relay_addr.ip())?;
            let peer = peers[0];
            // A channel stays with one peer, and a peer with one channel.
            let taken = allocation
                .channels
                .iter()
                .any(|(&c, &(p, _))| (c == channel) != (p == peer));
            if taken {
                return Err((400, "Bad Request"));
            }
            let now = Instant::now();
            allocation
                .channels
                .insert(channel, (peer, now + CHANNEL_LIFETIME));
            allocation
                .permissions
                .insert(peer.ip(), now + PERMISSION_LIFETIME);
            Ok(self.success(msg))
        })
    }

    // ------------------------------------------------------------ relaying

    /// Browser -> peer, wrapped in a Send indication.
    fn send_indication(&self, msg: &Message, from: SocketAddr) {
        let (Some(peer), Some(data)) = (
            msg.get_xor_address(attr::XOR_PEER_ADDRESS),
            msg.get(attr::DATA),
        ) else {
            return;
        };
        let mut allocations = self.allocations.lock().unwrap();
        let Some(allocation) = allocations.get_mut(&from) else {
            return;
        };
        let now = Instant::now();
        if allocation.permitted(peer.ip(), now)
            && self.pay_for(allocation, data.len(), now)
            && self.throttle.send_packet(None, data.len())
        {
            let _ = allocation.relay.try_send_to(data, peer);
        }
    }

    /// Browser -> peer, in the compact ChannelData format: a channel
    /// number, a length and the data.
    pub fn handle_channel_data(&self, packet: &[u8], from: SocketAddr) {
        if packet.len() < 4 {
            return;
        }
        let channel = u16::from_be_bytes([packet[0], packet[1]]);
        let len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
        let Some(data) = packet.get(4..4 + len) else {
            return;
        };
        let mut allocations = self.allocations.lock().unwrap();
        let Some(allocation) = allocations.get_mut(&from) else {
            return;
        };
        if !self
            .throttle
            .receive_packet(Some(&allocation.limits), packet.len())
        {
            return;
        }
        let now = Instant::now();
        let Some(&(peer, expires)) = allocation.channels.get(&channel) else {
            return;
        };
        if expires > now
            && allocation.permitted(peer.ip(), now)
            && self.pay_for(allocation, data.len(), now)
            && self.throttle.send_packet(None, data.len())
        {
            let _ = allocation.relay.try_send_to(data, peer);
        }
    }

    /// Peer -> browser: a packet that arrived at the browser's relay.
    fn from_peer(&self, client: SocketAddr, data: &[u8], peer: SocketAddr) {
        if !self.throttle.receive_packet(None, data.len()) {
            return;
        }
        let mut allocations = self.allocations.lock().unwrap();
        let Some(allocation) = allocations.get_mut(&client) else {
            return;
        };
        let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
        let now = Instant::now();
        if !allocation.permitted(peer.ip(), now) || !self.pay_for(allocation, data.len(), now) {
            return;
        }
        let channel = allocation
            .channels
            .iter()
            .find(|&(_, &(p, expires))| p == peer && expires > now)
            .map(|(&c, _)| c);
        let out = match channel {
            Some(channel) => {
                let mut out = Vec::with_capacity(4 + data.len());
                out.extend_from_slice(&channel.to_be_bytes());
                out.extend_from_slice(&(data.len() as u16).to_be_bytes());
                out.extend_from_slice(data);
                out
            }
            None => {
                let mut out = Builder::new(message_type(DATA, INDICATION), random_bytes());
                out.xor_address(attr::XOR_PEER_ADDRESS, peer);
                out.attr(attr::DATA, data);
                out.finish(None)
            }
        };
        if self
            .throttle
            .send_packet(Some(&allocation.limits), out.len())
        {
            let _ = self.socket.try_send_to(&out, client);
        }
    }

    /// Counts `bytes` relayed by `allocation`, paying for each MiB from its
    /// pool. False: the pool couldn't pay, so the packet is dropped (and
    /// the relay paused for a moment, then tried again).
    fn pay_for(&self, allocation: &mut Allocation, bytes: usize, now: Instant) -> bool {
        let (Some(challenges), Some(pool)) = (&self.challenges, &allocation.pool) else {
            return true;
        };
        if allocation.paused_until.is_some_and(|until| now < until) {
            return false;
        }
        allocation.paused_until = None;
        allocation.unpaid += bytes as u64;
        while allocation.unpaid >= MIB {
            if challenges
                .spend(pool, challenges.costs().relay_per_mb)
                .is_err()
            {
                allocation.unpaid -= bytes as u64;
                allocation.paused_until = Some(now + UNPAID_PAUSE);
                return false;
            }
            allocation.unpaid -= MIB;
        }
        true
    }

    /// Removes what has expired: relays, permissions, channels and
    /// credentials.
    fn cleanup(&self) {
        let now = Instant::now();
        let mut allocations = self.allocations.lock().unwrap();
        allocations.retain(|client, a| {
            let keep = a.expires > now;
            if !keep {
                tracing::debug!(%client, relay = %a.relay_addr, "turn: relay expired");
            }
            keep
        });
        for a in allocations.values_mut() {
            a.permissions.retain(|_, &mut t| t > now);
            a.channels.retain(|_, &mut (_, t)| t > now);
        }
        drop(allocations);
        self.credentials
            .lock()
            .unwrap()
            .retain(|_, c| c.expires > now);
    }
}

/// Reads packets arriving at a relay and passes them to the browser.
async fn relay_loop(turn: Weak<Turn>, client: SocketAddr, relay: Arc<UdpSocket>) {
    let mut buf = vec![0u8; 65536];
    loop {
        let Ok((len, peer)) = relay.recv_from(&mut buf).await else {
            continue; // e.g. an earlier packet could not be delivered
        };
        let Some(turn) = turn.upgrade() else {
            return;
        };
        turn.from_peer(client, &buf[..len], peer);
    }
}

pub async fn run_cleanup(turn: Arc<Turn>) {
    loop {
        tokio::time::sleep(CLEANUP_INTERVAL).await;
        turn.cleanup();
    }
}

/// The IPv4 address a host name (from a Host header, maybe with a port)
/// stands for.
async fn resolve_host(host: &str) -> Option<Ipv4Addr> {
    if host.starts_with('[') {
        return None; // an IPv6 address; relays are IPv4
    }
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    if let Ok(ip) = name.parse::<Ipv4Addr>() {
        return Some(ip);
    }
    tokio::net::lookup_host((name, 0))
        .await
        .ok()?
        .find_map(|addr| match addr.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
}

/// How local an address is: 0 this machine, 1 a private network, 2 the
/// internet.
fn scope(ip: IpAddr) -> u8 {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            if ip.is_loopback() {
                0
            } else if ip.is_private() || ip.is_link_local() || (a == 100 && b & 0xC0 == 64) {
                1 // 100.64.0.0/10 is carrier-grade NAT
            } else {
                2
            }
        }
        IpAddr::V6(ip) => {
            if ip.is_loopback() {
                0
            } else if ip.is_unique_local() || ip.is_unicast_link_local() {
                1
            } else {
                2
            }
        }
    }
}

/// Whether a relay may exchange packets with `peer`: never with special
/// addresses, and not with anything more local than the relay itself (so
/// a server on the internet can't be used to reach its own machine or
/// private network).
fn peer_allowed(peer: IpAddr, relay: IpAddr) -> bool {
    let special = match peer.to_canonical() {
        IpAddr::V4(ip) => ip.octets()[0] == 0 || ip.is_broadcast() || ip.is_multicast(),
        IpAddr::V6(ip) => ip.is_unspecified() || ip.is_multicast(),
    };
    !special && scope(peer) >= scope(relay)
}

pub fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_types() {
        assert_eq!(message_type(ALLOCATE, REQUEST), 0x0003);
        assert_eq!(message_type(ALLOCATE, SUCCESS), 0x0103);
        assert_eq!(message_type(ALLOCATE, ERROR), 0x0113);
        assert_eq!(message_type(SEND, INDICATION), 0x0016);
        assert_eq!(message_type(DATA, INDICATION), 0x0017);
        assert_eq!(message_type(CHANNEL_BIND, SUCCESS), 0x0109);
        for kind in [0x0003, 0x0113, 0x0016, 0x0109, 0x0008] {
            assert_eq!(message_type(method_of(kind), class_of(kind)), kind);
        }
    }

    #[test]
    fn peers_are_never_more_local_than_the_relay() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let public = ip("203.0.113.5");
        assert!(peer_allowed(ip("198.51.100.7"), public));
        assert!(!peer_allowed(ip("192.168.1.10"), public));
        assert!(!peer_allowed(ip("10.0.0.1"), public));
        assert!(!peer_allowed(ip("127.0.0.1"), public));
        assert!(!peer_allowed(ip("100.64.0.1"), public));
        assert!(!peer_allowed(ip("0.1.2.3"), public));
        assert!(!peer_allowed(ip("255.255.255.255"), public));
        assert!(!peer_allowed(ip("224.0.0.1"), public));
        // A server on a local network may relay within it, not to itself.
        let lan = ip("192.168.1.2");
        assert!(peer_allowed(ip("192.168.1.10"), lan));
        assert!(peer_allowed(ip("198.51.100.7"), lan));
        assert!(!peer_allowed(ip("127.0.0.1"), lan));
    }

    #[tokio::test]
    async fn host_names_resolve_to_ipv4() {
        assert_eq!(
            resolve_host("192.0.2.1:8080").await,
            Some(Ipv4Addr::new(192, 0, 2, 1))
        );
        assert_eq!(
            resolve_host("192.0.2.1").await,
            Some(Ipv4Addr::new(192, 0, 2, 1))
        );
        assert_eq!(
            resolve_host("localhost:8080").await,
            Some(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(resolve_host("[::1]:8080").await, None);
    }
}

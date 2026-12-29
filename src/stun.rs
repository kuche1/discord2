//! A minimal STUN server (RFC 8489), and the STUN message format that the
//! TURN server (`turn.rs`) shares.
//!
//! Browsers behind a router don't know the address the rest of the
//! internet sees them at. To connect to each other directly they ask a STUN
//! server, which answers with the address the question came from: a
//! "Binding" request over UDP. No media passes through it, and it keeps no
//! state. TURN requests arrive on the same port and are passed on.
//!
//! Its traffic counts against the server-wide speed limits; over them,
//! requests go unanswered (STUN clients retry).

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use hmac::{Hmac, Mac};
use sha1::Sha1;
use tokio::net::UdpSocket;

use crate::{throttle::Throttle, turn::Turn};

/// Every STUN message carries this value, to tell it apart from other
/// traffic.
pub const MAGIC_COOKIE: u32 = 0x2112_A442;
pub const HEADER_LEN: usize = 20;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
pub const FAMILY_IPV4: u8 = 0x01;
pub const FAMILY_IPV6: u8 = 0x02;

/// Attribute types used by STUN and TURN.
pub mod attr {
    pub const USERNAME: u16 = 0x0006;
    pub const MESSAGE_INTEGRITY: u16 = 0x0008;
    pub const ERROR_CODE: u16 = 0x0009;
    pub const CHANNEL_NUMBER: u16 = 0x000C;
    pub const LIFETIME: u16 = 0x000D;
    pub const XOR_PEER_ADDRESS: u16 = 0x0012;
    pub const DATA: u16 = 0x0013;
    pub const REALM: u16 = 0x0014;
    pub const NONCE: u16 = 0x0015;
    pub const XOR_RELAYED_ADDRESS: u16 = 0x0016;
    pub const REQUESTED_ADDRESS_FAMILY: u16 = 0x0017;
    pub const REQUESTED_TRANSPORT: u16 = 0x0019;
    pub const XOR_MAPPED_ADDRESS: u16 = 0x0020;
    pub const FINGERPRINT: u16 = 0x8028;
}

/// Answers STUN requests on `socket` forever, and passes TURN messages
/// to `turn` (if it runs).
pub async fn run(socket: Arc<UdpSocket>, throttle: Arc<Throttle>, turn: Option<Arc<Turn>>) {
    let mut buf = vec![0u8; 65536];
    loop {
        let (len, from) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            // E.g. an earlier answer could not be delivered; nothing to do.
            Err(e) => {
                tracing::debug!("stun: receive failed: {e}");
                continue;
            }
        };
        let packet = &buf[..len];
        let reply = match Message::parse(packet) {
            Some(msg) if msg.kind == BINDING_REQUEST => {
                if !throttle.receive_packet(None, len) {
                    continue;
                }
                Some(binding_response(&msg, from))
            }
            Some(msg) => turn
                .as_ref()
                .and_then(|turn| turn.handle_message(&msg, from)),
            // TURN's compact format for relayed data ("ChannelData").
            None if packet.first().is_some_and(|b| b & 0xC0 == 0x40) => {
                if let Some(turn) = &turn {
                    turn.handle_channel_data(packet, from);
                }
                None
            }
            None => None,
        };
        let Some(reply) = reply else {
            continue;
        };
        let client = turn.as_ref().and_then(|turn| turn.client_limits(from));
        if !throttle.send_packet(client.as_ref(), reply.len()) {
            continue;
        }
        if let Err(e) = socket.send_to(&reply, from).await {
            tracing::debug!(%from, "stun: send failed: {e}");
        }
    }
}

/// The answer to a Binding request: the address it came from.
fn binding_response(request: &Message, from: SocketAddr) -> Vec<u8> {
    let mut response = Builder::new(BINDING_SUCCESS, request.transaction_id);
    response.xor_address(attr::XOR_MAPPED_ADDRESS, from);
    response.finish_without_fingerprint()
}

/// A parsed STUN message, borrowing from the packet.
pub struct Message<'a> {
    pub kind: u16,
    pub transaction_id: [u8; 12],
    /// (type, value, where the attribute starts in `raw`).
    attributes: Vec<(u16, &'a [u8], usize)>,
    raw: &'a [u8],
}

impl<'a> Message<'a> {
    /// Parses a STUN message; `None` if it isn't one (or is malformed).
    pub fn parse(raw: &'a [u8]) -> Option<Message<'a>> {
        if raw.len() < HEADER_LEN || raw[0] & 0xC0 != 0 {
            return None;
        }
        let kind = u16::from_be_bytes([raw[0], raw[1]]);
        let len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
        let cookie = u32::from_be_bytes(raw[4..8].try_into().unwrap());
        if cookie != MAGIC_COOKIE || len != raw.len() - HEADER_LEN || len % 4 != 0 {
            return None;
        }
        let mut attributes = Vec::new();
        let mut pos = HEADER_LEN;
        while pos < raw.len() {
            if pos + 4 > raw.len() {
                return None;
            }
            let kind = u16::from_be_bytes([raw[pos], raw[pos + 1]]);
            let value_len = u16::from_be_bytes([raw[pos + 2], raw[pos + 3]]) as usize;
            let end = pos + 4 + value_len;
            if end > raw.len() {
                return None;
            }
            attributes.push((kind, &raw[pos + 4..end], pos));
            pos = end.next_multiple_of(4);
        }
        Some(Message {
            kind,
            transaction_id: raw[8..20].try_into().unwrap(),
            attributes,
            raw,
        })
    }

    /// The first attribute of a type.
    pub fn get(&self, kind: u16) -> Option<&'a [u8]> {
        self.attributes
            .iter()
            .find(|(k, _, _)| *k == kind)
            .map(|(_, value, _)| *value)
    }

    /// Every attribute of a type, in order.
    pub fn get_all(&self, kind: u16) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.attributes
            .iter()
            .filter(move |(k, _, _)| *k == kind)
            .map(|(_, value, _)| *value)
    }

    pub fn get_str(&self, kind: u16) -> Option<&'a str> {
        std::str::from_utf8(self.get(kind)?).ok()
    }

    /// Decodes an XOR-…-ADDRESS attribute.
    pub fn get_xor_address(&self, kind: u16) -> Option<SocketAddr> {
        decode_xor_address(self.get(kind)?, &self.transaction_id)
    }

    /// Whether the MESSAGE-INTEGRITY attribute matches `key`. The HMAC
    /// covers the message up to that attribute, with the header's length
    /// set as if it ended right after it.
    pub fn check_integrity(&self, key: &[u8]) -> bool {
        let Some(&(_, value, start)) = self
            .attributes
            .iter()
            .find(|(k, _, _)| *k == attr::MESSAGE_INTEGRITY)
        else {
            return false;
        };
        if value.len() != 20 {
            return false;
        }
        let mut covered = self.raw[..start].to_vec();
        covered[2..4].copy_from_slice(&((start + 24 - HEADER_LEN) as u16).to_be_bytes());
        let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC takes any key");
        mac.update(&covered);
        mac.verify_slice(value).is_ok()
    }

    /// Size of the whole message in bytes.
    pub fn len(&self) -> usize {
        self.raw.len()
    }

    pub fn has(&self, kind: u16) -> bool {
        self.get(kind).is_some()
    }
}

pub fn decode_xor_address(value: &[u8], transaction_id: &[u8; 12]) -> Option<SocketAddr> {
    if value.len() < 4 {
        return None;
    }
    let port = u16::from_be_bytes([value[2], value[3]]) ^ (MAGIC_COOKIE >> 16) as u16;
    let ip = match (value[1], value.len()) {
        (FAMILY_IPV4, 8) => {
            let xored = u32::from_be_bytes(value[4..8].try_into().unwrap());
            IpAddr::from((xored ^ MAGIC_COOKIE).to_be_bytes())
        }
        (FAMILY_IPV6, 20) => {
            let key = xor_key(transaction_id);
            let mut octets = [0u8; 16];
            for (i, octet) in octets.iter_mut().enumerate() {
                *octet = value[4 + i] ^ key[i];
            }
            IpAddr::from(octets)
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// IPv6 addresses are XORed with the cookie followed by the transaction id.
fn xor_key(transaction_id: &[u8; 12]) -> [u8; 16] {
    let mut key = [0u8; 16];
    key[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    key[4..].copy_from_slice(transaction_id);
    key
}

/// Builds a STUN message attribute by attribute.
pub struct Builder {
    buf: Vec<u8>,
    transaction_id: [u8; 12],
}

impl Builder {
    pub fn new(kind: u16, transaction_id: [u8; 12]) -> Builder {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&kind.to_be_bytes());
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        buf.extend_from_slice(&transaction_id);
        Builder {
            buf,
            transaction_id,
        }
    }

    fn set_length(&mut self, len: usize) {
        self.buf[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    }

    pub fn attr(&mut self, kind: u16, value: &[u8]) {
        self.buf.extend_from_slice(&kind.to_be_bytes());
        self.buf
            .extend_from_slice(&(value.len() as u16).to_be_bytes());
        self.buf.extend_from_slice(value);
        self.buf.resize(self.buf.len().next_multiple_of(4), 0);
        let len = self.buf.len() - HEADER_LEN;
        self.set_length(len);
    }

    pub fn u32(&mut self, kind: u16, value: u32) {
        self.attr(kind, &value.to_be_bytes());
    }

    /// An XOR-…-ADDRESS attribute: the address XORed with the cookie (and
    /// for IPv6 the transaction id), so routers that rewrite addresses
    /// they find in packets leave it alone.
    pub fn xor_address(&mut self, kind: u16, addr: SocketAddr) {
        let mut value = Vec::with_capacity(20);
        value.push(0);
        let port = addr.port() ^ (MAGIC_COOKIE >> 16) as u16;
        match addr.ip().to_canonical() {
            IpAddr::V4(ip) => {
                value.push(FAMILY_IPV4);
                value.extend_from_slice(&port.to_be_bytes());
                value.extend_from_slice(&(u32::from(ip) ^ MAGIC_COOKIE).to_be_bytes());
            }
            IpAddr::V6(ip) => {
                value.push(FAMILY_IPV6);
                value.extend_from_slice(&port.to_be_bytes());
                for (byte, k) in ip.octets().iter().zip(xor_key(&self.transaction_id)) {
                    value.push(byte ^ k);
                }
            }
        }
        self.attr(kind, &value);
    }

    /// An ERROR-CODE attribute, e.g. 401 "Unauthorized".
    pub fn error(&mut self, code: u16, reason: &str) {
        let mut value = vec![0, 0, (code / 100) as u8, (code % 100) as u8];
        value.extend_from_slice(reason.as_bytes());
        self.attr(attr::ERROR_CODE, &value);
    }

    /// Adds MESSAGE-INTEGRITY (when a key is given) and FINGERPRINT.
    pub fn finish(mut self, key: Option<&[u8]>) -> Vec<u8> {
        if let Some(key) = key {
            let len = self.buf.len() - HEADER_LEN + 24;
            self.set_length(len);
            let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC takes any key");
            mac.update(&self.buf);
            let digest = mac.finalize().into_bytes();
            self.attr(attr::MESSAGE_INTEGRITY, &digest);
        }
        let len = self.buf.len() - HEADER_LEN + 8;
        self.set_length(len);
        let fingerprint = crc32(&self.buf) ^ 0x5354_554E;
        self.u32(attr::FINGERPRINT, fingerprint);
        self.buf
    }

    pub fn finish_without_fingerprint(self) -> Vec<u8> {
        self.buf
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: [u8; 12] = [
        0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae,
    ];

    /// A Binding request with the transaction id used by the test vectors
    /// of RFC 5769.
    fn request() -> Vec<u8> {
        let mut r = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        r.extend_from_slice(&ID);
        r
    }

    fn respond(request: &[u8], from: &str) -> Option<Vec<u8>> {
        let msg = Message::parse(request)?;
        (msg.kind == BINDING_REQUEST).then(|| binding_response(&msg, from.parse().unwrap()))
    }

    /// The XOR-MAPPED-ADDRESS attribute of a response.
    fn mapped_address(response: &[u8]) -> &[u8] {
        assert_eq!(&response[..2], &[0x01, 0x01], "binding success");
        assert_eq!(&response[4..20], &request()[4..20], "same cookie and id");
        assert_eq!(
            response.len(),
            HEADER_LEN + u16::from_be_bytes([response[2], response[3]]) as usize
        );
        &response[HEADER_LEN..]
    }

    #[test]
    fn ipv4_matches_rfc_5769() {
        // RFC 5769, 2.2: 192.0.2.1 port 32853.
        let response = respond(&request(), "192.0.2.1:32853").unwrap();
        assert_eq!(
            mapped_address(&response),
            [
                0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43
            ]
        );
    }

    #[test]
    fn ipv6_matches_rfc_5769() {
        // RFC 5769, 2.3: 2001:db8:1234:5678:11:2233:4455:6677 port 32853.
        let response = respond(&request(), "[2001:db8:1234:5678:11:2233:4455:6677]:32853").unwrap();
        assert_eq!(
            mapped_address(&response),
            [
                0x00, 0x20, 0x00, 0x14, 0x00, 0x02, 0xa1, 0x47, 0x01, 0x13, 0xa9, 0xfa, 0xa5, 0xd3,
                0xf1, 0x79, 0xbc, 0x25, 0xf4, 0xb5, 0xbe, 0xd2, 0xb9, 0xd9
            ]
        );
        let msg = Message::parse(&response).unwrap();
        assert_eq!(
            msg.get_xor_address(attr::XOR_MAPPED_ADDRESS).unwrap(),
            "[2001:db8:1234:5678:11:2233:4455:6677]:32853"
                .parse()
                .unwrap()
        );
    }

    #[test]
    fn ipv4_mapped_ipv6_is_answered_as_ipv4() {
        let response = respond(&request(), "[::ffff:192.0.2.1]:32853").unwrap();
        assert_eq!(mapped_address(&response)[5], FAMILY_IPV4);
    }

    #[test]
    fn malformed_packets_are_not_stun() {
        assert!(
            respond(&request()[..19], "192.0.2.1:1").is_none(),
            "too short"
        );
        let mut wrong_cookie = request();
        wrong_cookie[4] = 0;
        assert!(respond(&wrong_cookie, "192.0.2.1:1").is_none());
        let mut bad_length = request();
        bad_length[3] = 4;
        assert!(respond(&bad_length, "192.0.2.1:1").is_none());
        let mut with_attribute = request();
        with_attribute[3] = 8;
        with_attribute.extend_from_slice(&[0x80, 0x22, 0x00, 0x04, b't', b'e', b's', b't']);
        assert!(respond(&with_attribute, "192.0.2.1:1").is_some());
    }

    /// RFC 5769, 2.1: a request signed with the password
    /// "VOkJxbRl1RmTxUk/WvJxBt", with MESSAGE-INTEGRITY and FINGERPRINT.
    const RFC5769_REQUEST: [u8; 108] = [
        0x00, 0x01, 0x00, 0x58, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6,
        0x86, 0xfa, 0x87, 0xdf, 0xae, 0x80, 0x22, 0x00, 0x10, 0x53, 0x54, 0x55, 0x4e, 0x20, 0x74,
        0x65, 0x73, 0x74, 0x20, 0x63, 0x6c, 0x69, 0x65, 0x6e, 0x74, 0x00, 0x24, 0x00, 0x04, 0x6e,
        0x00, 0x01, 0xff, 0x80, 0x29, 0x00, 0x08, 0x93, 0x2f, 0xf9, 0xb1, 0x51, 0x26, 0x3b, 0x36,
        0x00, 0x06, 0x00, 0x09, 0x65, 0x76, 0x74, 0x6a, 0x3a, 0x68, 0x36, 0x76, 0x59, 0x20, 0x20,
        0x20, 0x00, 0x08, 0x00, 0x14, 0x9a, 0xea, 0xa7, 0x0c, 0xbf, 0xd8, 0xcb, 0x56, 0x78, 0x1e,
        0xf2, 0xb5, 0xb2, 0xd3, 0xf2, 0x49, 0xc1, 0xb5, 0x71, 0xa2, 0x80, 0x28, 0x00, 0x04, 0xe5,
        0x7a, 0x3b, 0xcf,
    ];

    #[test]
    fn integrity_and_fingerprint_match_rfc_5769() {
        let msg = Message::parse(&RFC5769_REQUEST).unwrap();
        assert_eq!(msg.get_str(attr::USERNAME), Some("evtj:h6vY"));
        assert!(msg.check_integrity(b"VOkJxbRl1RmTxUk/WvJxBt"));
        assert!(!msg.check_integrity(b"wrong password"));
        // The fingerprint is a CRC-32 of everything before it.
        let fingerprint = msg.get(attr::FINGERPRINT).unwrap();
        let expected = crc32(&RFC5769_REQUEST[..RFC5769_REQUEST.len() - 8]) ^ 0x5354_554E;
        assert_eq!(fingerprint, expected.to_be_bytes());
    }

    #[test]
    fn built_messages_check_out() {
        let mut builder = Builder::new(0x0103, ID);
        builder.u32(attr::LIFETIME, 600);
        let message = builder.finish(Some(b"key"));
        let msg = Message::parse(&message).unwrap();
        assert!(msg.check_integrity(b"key"));
        assert_eq!(msg.get(attr::LIFETIME).unwrap(), 600u32.to_be_bytes());
        let fingerprint = crc32(&message[..message.len() - 8]) ^ 0x5354_554E;
        assert_eq!(
            msg.get(attr::FINGERPRINT).unwrap(),
            fingerprint.to_be_bytes()
        );
    }
}

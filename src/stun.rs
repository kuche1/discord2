//! A minimal STUN server (RFC 8489), for screen sharing and voice chat.
//!
//! Browsers behind a router don't know the address the rest of the
//! internet sees them at. To connect to each other directly they ask a STUN
//! server, which answers with the address the question came from. That is
//! all this server does: it answers "Binding" requests over UDP. No media
//! passes through it, and it keeps no state.
//!
//! Its traffic counts against the server-wide speed limits; over them,
//! requests go unanswered (STUN clients retry).

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use tokio::net::UdpSocket;

use crate::throttle::Throttle;

/// Every STUN message carries this value, to tell it apart from other
/// traffic.
const MAGIC_COOKIE: u32 = 0x2112_A442;
const HEADER_LEN: usize = 20;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;
const FAMILY_IPV4: u8 = 0x01;
const FAMILY_IPV6: u8 = 0x02;

/// Answers STUN requests on `socket` forever.
pub async fn run(socket: UdpSocket, throttle: Arc<Throttle>) {
    let mut buf = [0u8; 1500];
    loop {
        let (len, from) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            // E.g. an earlier answer could not be delivered; nothing to do.
            Err(e) => {
                tracing::debug!("stun: receive failed: {e}");
                continue;
            }
        };
        let response = binding_response(&buf[..len], from);
        let reply_len = response.as_ref().map_or(0, Vec::len);
        if !throttle.allow_packet(len, reply_len) {
            continue;
        }
        if let Some(response) = response {
            if let Err(e) = socket.send_to(&response, from).await {
                tracing::debug!(%from, "stun: send failed: {e}");
            }
        }
    }
}

/// The answer to a Binding request: the address it came from. Anything
/// else (not STUN, malformed, another kind of message) gets no answer.
fn binding_response(request: &[u8], from: SocketAddr) -> Option<Vec<u8>> {
    if request.len() < HEADER_LEN {
        return None;
    }
    let kind = u16::from_be_bytes([request[0], request[1]]);
    let len = u16::from_be_bytes([request[2], request[3]]) as usize;
    let cookie = u32::from_be_bytes(request[4..8].try_into().unwrap());
    // The two top bits of a STUN message are zero, and attributes are
    // padded to multiples of 4 bytes.
    if kind != BINDING_REQUEST
        || cookie != MAGIC_COOKIE
        || len != request.len() - HEADER_LEN
        || len % 4 != 0
    {
        return None;
    }
    let transaction_id: [u8; 12] = request[8..20].try_into().unwrap();

    // XOR-MAPPED-ADDRESS: the address, XORed with the cookie (and for
    // IPv6 the transaction id), so routers that rewrite addresses they
    // find in packets leave it alone.
    let mut attribute = Vec::with_capacity(20);
    attribute.push(0);
    let port = from.port() ^ (MAGIC_COOKIE >> 16) as u16;
    match from.ip().to_canonical() {
        IpAddr::V4(ip) => {
            attribute.push(FAMILY_IPV4);
            attribute.extend_from_slice(&port.to_be_bytes());
            let xored = u32::from(ip) ^ MAGIC_COOKIE;
            attribute.extend_from_slice(&xored.to_be_bytes());
        }
        IpAddr::V6(ip) => {
            attribute.push(FAMILY_IPV6);
            attribute.extend_from_slice(&port.to_be_bytes());
            let mut key = [0u8; 16];
            key[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            key[4..].copy_from_slice(&transaction_id);
            for (byte, k) in ip.octets().iter().zip(key) {
                attribute.push(byte ^ k);
            }
        }
    }

    let mut response = Vec::with_capacity(HEADER_LEN + 4 + attribute.len());
    response.extend_from_slice(&BINDING_SUCCESS.to_be_bytes());
    response.extend_from_slice(&((4 + attribute.len()) as u16).to_be_bytes());
    response.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
    response.extend_from_slice(&transaction_id);
    response.extend_from_slice(&XOR_MAPPED_ADDRESS.to_be_bytes());
    response.extend_from_slice(&(attribute.len() as u16).to_be_bytes());
    response.extend_from_slice(&attribute);
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Binding request with transaction id `b7e7a701 bc34d686 fa87dfae`,
    /// the id used by the test vectors of RFC 5769.
    fn request() -> Vec<u8> {
        let mut r = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        r.extend_from_slice(&[
            0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae,
        ]);
        r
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
        let response = binding_response(&request(), "192.0.2.1:32853".parse().unwrap()).unwrap();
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
        let from = "[2001:db8:1234:5678:11:2233:4455:6677]:32853"
            .parse()
            .unwrap();
        let response = binding_response(&request(), from).unwrap();
        assert_eq!(
            mapped_address(&response),
            [
                0x00, 0x20, 0x00, 0x14, 0x00, 0x02, 0xa1, 0x47, 0x01, 0x13, 0xa9, 0xfa, 0xa5, 0xd3,
                0xf1, 0x79, 0xbc, 0x25, 0xf4, 0xb5, 0xbe, 0xd2, 0xb9, 0xd9
            ]
        );
    }

    #[test]
    fn ipv4_mapped_ipv6_is_answered_as_ipv4() {
        let from = "[::ffff:192.0.2.1]:32853".parse().unwrap();
        let response = binding_response(&request(), from).unwrap();
        assert_eq!(mapped_address(&response)[5], FAMILY_IPV4);
    }

    #[test]
    fn other_packets_get_no_answer() {
        let from: SocketAddr = "192.0.2.1:1".parse().unwrap();
        assert!(
            binding_response(&request()[..19], from).is_none(),
            "too short"
        );
        let mut wrong_cookie = request();
        wrong_cookie[4] = 0;
        assert!(binding_response(&wrong_cookie, from).is_none());
        let mut indication = request();
        indication[1] = 0x11;
        assert!(
            binding_response(&indication, from).is_none(),
            "not a request"
        );
        let mut bad_length = request();
        bad_length[3] = 4;
        assert!(binding_response(&bad_length, from).is_none());
        // With an attribute (e.g. SOFTWARE) it is still answered.
        let mut with_attribute = request();
        with_attribute[3] = 8;
        with_attribute.extend_from_slice(&[0x80, 0x22, 0x00, 0x04, b't', b'e', b's', b't']);
        assert!(binding_response(&with_attribute, from).is_some());
    }
}

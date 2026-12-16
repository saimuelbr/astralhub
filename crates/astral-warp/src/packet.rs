//! minimal ipv4/udp build/parse for tunnel datagrams, no os stack.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpPacket {
    pub src_ip: [u8; 4],
    pub dst_ip: [u8; 4],
    pub src_port: u16,
    pub dst_port: u16,
    pub payload: Vec<u8>,
}

/// internet checksum (rfc 1071) over the supplied bytes.
pub fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let [last] = chunks.remainder() {
        sum += (*last as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// build an ipv4 + udp packet. the udp checksum is left zero (optional for ipv4).
pub fn build_udp(packet: &UdpPacket) -> Vec<u8> {
    let udp_len = 8 + packet.payload.len();
    let total_len = 20 + udp_len;
    let mut out = Vec::with_capacity(total_len);

    out.push(0x45); // version 4, ihl 5
    out.push(0x00); // dscp/ecn
    out.extend_from_slice(&(total_len as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // identification
    out.extend_from_slice(&0x4000u16.to_be_bytes()); // don't fragment
    out.push(64); // ttl
    out.push(17); // udp
    let ip_checksum_pos = out.len();
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&packet.src_ip);
    out.extend_from_slice(&packet.dst_ip);
    let ip_checksum = checksum(&out[..20]);
    out[ip_checksum_pos..ip_checksum_pos + 2].copy_from_slice(&ip_checksum.to_be_bytes());

    out.extend_from_slice(&packet.src_port.to_be_bytes());
    out.extend_from_slice(&packet.dst_port.to_be_bytes());
    out.extend_from_slice(&(udp_len as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // checksum (optional over ipv4)
    out.extend_from_slice(&packet.payload);
    out
}

/// parse an ipv4 + udp packet. returns `None` for any other shape.
pub fn parse_udp(packet: &[u8]) -> Option<UdpPacket> {
    if packet.len() < 28 {
        return None;
    }
    if packet[0] >> 4 != 4 || (packet[0] & 0x0f) != 5 {
        return None;
    }
    if packet[9] != 17 {
        return None;
    }
    let total_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    if total_len < 28 || total_len > packet.len() {
        return None;
    }
    let mut src_ip = [0u8; 4];
    src_ip.copy_from_slice(&packet[12..16]);
    let mut dst_ip = [0u8; 4];
    dst_ip.copy_from_slice(&packet[16..20]);
    let src_port = u16::from_be_bytes([packet[20], packet[21]]);
    let dst_port = u16::from_be_bytes([packet[22], packet[23]]);
    let udp_len = u16::from_be_bytes([packet[24], packet[25]]) as usize;
    if udp_len < 8 || 20 + udp_len > total_len {
        return None;
    }
    let payload = packet[28..20 + udp_len].to_vec();
    Some(UdpPacket {
        src_ip,
        dst_ip,
        src_port,
        dst_port,
        payload,
    })
}

pub fn dns_query(id: u16, name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes()); // standard query, recursion desired
    out.extend_from_slice(&1u16.to_be_bytes()); // qdcount
    out.extend_from_slice(&0u16.to_be_bytes()); // ancount
    out.extend_from_slice(&0u16.to_be_bytes()); // nscount
    out.extend_from_slice(&0u16.to_be_bytes()); // arcount
    for label in name.split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&1u16.to_be_bytes()); // type a
    out.extend_from_slice(&1u16.to_be_bytes()); // class in
    out
}

pub fn dns_answer_count(response: &[u8]) -> Option<u16> {
    if response.len() < 12 {
        return None;
    }
    Some(u16::from_be_bytes([response[6], response[7]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_round_trips() {
        let packet = build_udp(&UdpPacket {
            src_ip: [172, 16, 0, 2],
            dst_ip: [1, 1, 1, 1],
            src_port: 40000,
            dst_port: 53,
            payload: b"hello".to_vec(),
        });
        let parsed = parse_udp(&packet).unwrap();
        assert_eq!(parsed.dst_ip, [1, 1, 1, 1]);
        assert_eq!(parsed.dst_port, 53);
        assert_eq!(parsed.payload, b"hello");
    }

    #[test]
    fn ipv4_header_checksum_is_valid() {
        let packet = build_udp(&UdpPacket {
            src_ip: [172, 16, 0, 2],
            dst_ip: [1, 1, 1, 1],
            src_port: 1234,
            dst_port: 53,
            payload: b"x".to_vec(),
        });
        // a correct header checksum makes the checksum over the header zero.
        assert_eq!(checksum(&packet[..20]), 0);
    }

    #[test]
    fn dns_query_encodes_name() {
        let query = dns_query(7, "cloudflare.com");
        assert_eq!(&query[..2], &7u16.to_be_bytes());
        let answers = dns_answer_count(&[0, 7, 0x81, 0x80, 0, 1, 0, 2, 0, 0, 0, 0]);
        assert_eq!(answers, Some(2));
    }

    #[test]
    fn parse_rejects_non_udp() {
        let mut packet = build_udp(&UdpPacket {
            src_ip: [172, 16, 0, 2],
            dst_ip: [1, 1, 1, 1],
            src_port: 1,
            dst_port: 2,
            payload: Vec::new(),
        });
        packet[9] = 6; // tcp
        assert!(parse_udp(&packet).is_none());
    }
}

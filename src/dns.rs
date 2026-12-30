#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use simple_dns::rdata::RData;
use simple_dns::{
    CLASS, Name, OPCODE, Packet, PacketFlag, QCLASS, Question, RCODE, TYPE, header_buffer,
};

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PACKET: usize = 4096;

#[derive(Clone, Debug)]
pub struct SystemDns {
    servers: Vec<SocketAddr>,
    hosts: HashMap<String, Vec<IpAddr>>,
}

fn config_file(path: &str) -> String {
    let mut value = String::new();
    if let Ok(file) = File::open(path) {
        let _ = file.take(1024 * 1024).read_to_string(&mut value);
    }
    value
}

fn fields(line: &str) -> impl Iterator<Item = &str> {
    line.split(['#', ';'])
        .next()
        .unwrap_or("")
        .split_whitespace()
}

impl SystemDns {
    /// Read the local DNS configuration before the worker gives up filesystem access.
    pub fn load() -> Self {
        let servers = config_file("/etc/resolv.conf")
            .lines()
            .filter_map(|line| {
                let mut parts = fields(line);
                if parts.next()? != "nameserver" {
                    return None;
                }
                let ip: Ipv4Addr = parts.next()?.parse().ok()?;
                Some(SocketAddr::new(ip.into(), 53))
            })
            .take(3)
            .collect();
        let mut hosts: HashMap<String, Vec<IpAddr>> = HashMap::new();
        for line in config_file("/etc/hosts").lines() {
            let mut parts = fields(line);
            if let Some(ip) = parts.next().and_then(|part| part.parse::<Ipv4Addr>().ok()) {
                for name in parts {
                    hosts
                        .entry(name.to_ascii_lowercase())
                        .or_default()
                        .push(ip.into());
                }
            }
        }
        Self { servers, hosts }
    }

    pub fn resolve(&self, host: &str, deadline: Instant) -> Vec<IpAddr> {
        let host = host.trim_matches(['[', ']']).trim_end_matches('.');
        if let Ok(ip) = host.parse::<IpAddr>() {
            return if ip.is_ipv4() { vec![ip] } else { Vec::new() };
        }
        if host.eq_ignore_ascii_case("localhost") {
            return vec![Ipv4Addr::LOCALHOST.into()];
        }
        if let Some(addresses) = self.hosts.get(&host.to_ascii_lowercase()) {
            return addresses.clone();
        }
        let Ok(name) = Name::new(host) else {
            return Vec::new();
        };
        for server in &self.servers {
            if Instant::now() >= deadline {
                break;
            }
            if let Ok(addresses) = lookup(*server, &name, deadline)
                && !addresses.is_empty()
            {
                return addresses;
            }
        }
        Vec::new()
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let time = deadline.saturating_duration_since(Instant::now());
    if time.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "DNS timed out"));
    }
    Ok(time.min(TIMEOUT))
}

fn lookup(
    server: SocketAddr,
    name: &Name<'_>,
    overall_deadline: Instant,
) -> io::Result<Vec<IpAddr>> {
    let deadline = overall_deadline.min(Instant::now() + TIMEOUT);
    let mut random = [0; 2];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    let id = u16::from_ne_bytes(random);
    let mut query = Packet::new_query(id);
    query.set_flags(PacketFlag::RECURSION_DESIRED);
    query.questions.push(Question::new(
        name.clone(),
        TYPE::A.into(),
        QCLASS::CLASS(CLASS::IN),
        false,
    ));
    let bytes = query.build_bytes_vec().map_err(io::Error::other)?;

    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_write_timeout(Some(remaining(deadline)?))?;
    socket.connect(server)?;
    socket.send(&bytes)?;
    socket.set_read_timeout(Some(remaining(deadline)?))?;
    let mut buffer = [0; MAX_PACKET];
    let length = socket.recv(&mut buffer)?;
    let mut response = &buffer[..length];
    if header_buffer::id(response).ok() != Some(id)
        || !header_buffer::has_flags(response, PacketFlag::RESPONSE).unwrap_or(false)
    {
        return Err(invalid_response());
    }
    let tcp;
    if header_buffer::has_flags(response, PacketFlag::TRUNCATION).unwrap_or(false) {
        tcp = tcp_query(server, &bytes, deadline)?;
        response = &tcp;
    }
    parse_response(response, &query)
}

fn tcp_query(server: SocketAddr, message: &[u8], deadline: Instant) -> io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(&server, remaining(deadline)?)?;
    stream.set_write_timeout(Some(remaining(deadline)?))?;
    let mut frame = Vec::with_capacity(message.len() + 2);
    frame.extend((message.len() as u16).to_be_bytes());
    frame.extend(message);
    stream.write_all(&frame)?;
    let mut length = [0; 2];
    read_exact(&mut stream, &mut length, deadline)?;
    let length = u16::from_be_bytes(length) as usize;
    if length > MAX_PACKET {
        return Err(invalid_response());
    }
    let mut buffer = vec![0; length];
    read_exact(&mut stream, &mut buffer, deadline)?;
    Ok(buffer)
}

fn read_exact(stream: &mut TcpStream, mut buffer: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !buffer.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        match stream.read(buffer) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(bytes) => buffer = &mut buffer[bytes..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn invalid_response() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid DNS reply")
}

fn parse_response(bytes: &[u8], query: &Packet<'_>) -> io::Result<Vec<IpAddr>> {
    let counts = bytes.get(4..12).ok_or_else(invalid_response)?;
    if counts
        .as_chunks::<2>()
        .0
        .iter()
        .map(|count| u16::from_be_bytes(*count) as usize)
        .sum::<usize>()
        > 96
    {
        return Err(invalid_response());
    }
    let reply = Packet::parse(bytes).map_err(io::Error::other)?;
    let expected = &query.questions[0];
    let [question] = reply.questions.as_slice() else {
        return Err(invalid_response());
    };
    if reply.id() != query.id()
        || !reply.has_flags(PacketFlag::RESPONSE)
        || reply.has_flags(PacketFlag::TRUNCATION)
        || reply.opcode() != OPCODE::StandardQuery
        || question.qname != expected.qname
        || question.qtype != expected.qtype
        || question.qclass != expected.qclass
    {
        return Err(invalid_response());
    }
    if reply.rcode() != RCODE::NoError {
        return Ok(Vec::new());
    }

    let mut name = &expected.qname;
    for _ in 0..8 {
        let mut next = None;
        let mut addresses = Vec::new();
        for record in &reply.answers {
            if record.class != CLASS::IN || &record.name != name {
                continue;
            }
            match &record.rdata {
                RData::A(record) => addresses.push(Ipv4Addr::from(record.address).into()),
                RData::CNAME(record) => next = Some(&record.0),
                _ => {}
            }
        }
        if !addresses.is_empty() {
            return Ok(addresses);
        }
        let Some(alias) = next else { break };
        name = alias;
    }
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use simple_dns::ResourceRecord;

    #[test]
    fn dns_reply_must_match_the_original_question() -> anyhow::Result<()> {
        let name = Name::new("feed.example")?;
        let mut query = Packet::new_query(17);
        query.questions.push(Question::new(
            name.clone(),
            TYPE::A.into(),
            CLASS::IN.into(),
            false,
        ));
        let mut reply = query.clone().into_reply();
        reply.questions[0].qname = Name::new("Feed.Example")?;
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        reply.answers.push(ResourceRecord::new(
            name,
            CLASS::IN,
            60,
            RData::CNAME(Name::new("Alias.Example")?.into()),
        ));
        reply.answers.push(ResourceRecord::new(
            Name::new("alias.example")?,
            CLASS::IN,
            60,
            RData::A(ip.into()),
        ));
        let bytes = reply.build_bytes_vec()?;
        assert_eq!(parse_response(&bytes, &query)?, [IpAddr::V4(ip)]);
        query.set_id(18);
        assert!(parse_response(&bytes, &query).is_err());
        query.set_id(17);
        query.questions[0].qname = Name::new("other.example")?;
        assert!(parse_response(&bytes, &query).is_err());
        Ok(())
    }
}

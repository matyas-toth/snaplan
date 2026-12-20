use std::{
    fmt,
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    str::FromStr,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{
    EndpointAddr, EndpointId,
    endpoint::{RecvStream, SendStream},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const CONTROL: &[u8] = b"snaplan/control/1";
pub const MESH: &[u8] = b"snaplan/mesh/1";
pub const HOST: u8 = 1;
pub const MTU: usize = 1150;
const INVITE_PREFIX: &str = "snaplan1_";
pub const MAX_INVITE: usize = 1024;
const MAX_FRAME: usize = 128 * 1024;
pub const MAX_CANDIDATES: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subnet([u8; 3]);

impl Subnet {
    pub fn ip(self, slot: u8) -> Ipv4Addr {
        let [a, b, c] = self.0;
        Ipv4Addr::new(a, b, c, slot)
    }

    pub fn private(self) -> bool {
        self.ip(0).is_private()
    }

    pub fn slot(self, ip: Ipv4Addr) -> Option<u8> {
        let octets = ip.octets();
        (octets[..3] == self.0).then_some(octets[3])
    }

    pub fn group(self, ip: Ipv4Addr) -> bool {
        ip.is_multicast() || ip == Ipv4Addr::BROADCAST || ip == self.ip(255)
    }
}

impl fmt::Display for Subnet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/24", self.ip(0))
    }
}

impl FromStr for Subnet {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let ip: Ipv4Addr = value
            .strip_suffix("/24")
            .context("subnet must use a /24 prefix")?
            .parse()?;
        let [a, b, c, host] = ip.octets();
        ensure!(
            host == 0 && ip.is_private(),
            "use an RFC 1918 /24 network address"
        );
        Ok(Self([a, b, c]))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Invite {
    pub owner: EndpointId,
    pub subnet: Subnet,
    pub secret: [u8; 32],
    pub addresses: Vec<SocketAddr>,
}

impl Invite {
    pub fn encode(&self) -> Result<String> {
        let payload = postcard::to_allocvec(self)?;
        Ok(format!(
            "{INVITE_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(payload)
        ))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let code = code.trim();
        ensure!(code.len() <= MAX_INVITE, "invite is too long");
        let payload = code
            .strip_prefix(INVITE_PREFIX)
            .context("unsupported SnapLAN invite")?;
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .context("invalid SnapLAN invite encoding")?;
        let invite: Self = decode(&bytes).context("invalid SnapLAN invite data")?;
        ensure!(invite.subnet.private(), "invalid room subnet");
        ensure!(
            !invite.addresses.is_empty(),
            "invite has no direct UDP addresses"
        );
        validate_candidates(invite.subnet, &invite.addresses)?;
        Ok(invite)
    }

    pub fn endpoint(&self) -> EndpointAddr {
        EndpointAddr::from_parts(
            self.owner,
            self.addresses.iter().copied().map(iroh::TransportAddr::Ip),
        )
    }
}

#[derive(Serialize, Deserialize)]
pub struct JoinRequest {
    pub secret: [u8; 32],
    pub addresses: Vec<SocketAddr>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub slot: u8,
    pub id: EndpointId,
    pub addresses: Vec<SocketAddr>,
}

impl Member {
    pub fn endpoint(&self) -> EndpointAddr {
        EndpointAddr::from_parts(
            self.id,
            self.addresses.iter().copied().map(iroh::TransportAddr::Ip),
        )
    }
}

#[derive(Serialize, Deserialize)]
pub enum Admission {
    Accepted(u8),
    InvalidInvite,
    RoomFull,
    AlreadyJoined,
}

pub fn usable_address(subnet: Subnet, addr: SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(ip) => {
            !ip.is_unspecified()
                && !ip.is_multicast()
                && ip != Ipv4Addr::BROADCAST
                && subnet.slot(ip).is_none()
        }
        IpAddr::V6(ip) => {
            !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_unicast_link_local()
                && ip.to_ipv4_mapped().is_none()
        }
    }
}

pub fn validate_candidates(subnet: Subnet, addresses: &[SocketAddr]) -> Result<()> {
    ensure!(
        addresses.len() <= MAX_CANDIDATES,
        "too many direct addresses"
    );
    ensure!(
        addresses.iter().all(|&addr| usable_address(subnet, addr)),
        "invalid direct address"
    );
    Ok(())
}

pub fn validate_roster(roster: &[Member], owner: EndpointId, subnet: Subnet) -> Result<()> {
    let mut slots = [false; 256];
    let mut identities = std::collections::HashSet::with_capacity(roster.len().min(253));
    for member in roster {
        ensure!((2..255).contains(&member.slot), "invalid member address");
        ensure!(
            !std::mem::replace(&mut slots[usize::from(member.slot)], true),
            "duplicate member address"
        );
        ensure!(
            member.id != owner && identities.insert(member.id),
            "duplicate member identity"
        );
        validate_candidates(subnet, &member.addresses)?;
    }
    Ok(())
}

pub async fn send_frame(stream: &mut SendStream, value: &impl Serialize) -> Result<()> {
    let bytes = postcard::to_allocvec(value)?;
    ensure!(bytes.len() <= MAX_FRAME, "control frame too large");
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

pub async fn receive_frame<T: DeserializeOwned>(stream: &mut RecvStream) -> Result<T> {
    let mut length = [0; 4];
    stream.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(std::io::Error::new(ErrorKind::InvalidData, "control frame too large").into());
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    decode(&bytes)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let (value, remaining) = postcard::take_from_bytes(bytes)?;
    ensure!(remaining.is_empty(), "trailing protocol data");
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_round_trip_and_bad_inputs() {
        let invite = Invite {
            owner: iroh::SecretKey::from_bytes(&[7; 32]).public(),
            subnet: "10.77.0.0/24".parse().unwrap(),
            secret: [42; 32],
            addresses: vec![
                "192.0.2.5:4098".parse().unwrap(),
                "[2001:db8::1]:4098".parse().unwrap(),
            ],
        };
        let code = invite.encode().unwrap();
        let decoded = Invite::decode(&format!(" {code}\n")).unwrap();
        assert_eq!(decoded.owner, invite.owner);
        assert!(decoded.subnet == invite.subnet);
        assert_eq!(decoded.secret, invite.secret);
        assert_eq!(decoded.addresses, invite.addresses);
        for bad in [
            "",
            "snaplan2_bad",
            "snaplan1_!",
            &"a".repeat(MAX_INVITE + 1),
        ] {
            assert!(Invite::decode(bad).is_err());
        }
        let mut bytes = postcard::to_allocvec(&invite).unwrap();
        bytes.push(0);
        let trailing = format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
        assert!(Invite::decode(&trailing).is_err());
    }

    #[test]
    fn subnet_and_candidate_validation() {
        let subnet: Subnet = "10.77.0.0/24".parse().unwrap();
        assert_eq!(subnet.ip(HOST), Ipv4Addr::new(10, 77, 0, 1));
        assert!("10.77.0.1/24".parse::<Subnet>().is_err());
        assert!("10.77.0.0/16".parse::<Subnet>().is_err());
        assert!("8.8.8.0/24".parse::<Subnet>().is_err());
        for addr in [
            "10.77.0.2:3000",
            "224.0.0.1:3000",
            "0.0.0.0:3000",
            "1.1.1.1:0",
            "[fe80::1]:3000",
        ] {
            assert!(!usable_address(subnet, addr.parse().unwrap()), "{addr}");
        }
    }
}

use std::{
    collections::HashMap,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointId, RelayMode, Watcher,
    endpoint::{
        BindOpts, Connection, IncomingAddr, NetReportConfig, PortmapperConfig, QuicTransportConfig,
        RecvStream, SendStream, presets,
    },
};
use subtle::ConstantTimeEq;
use tokio::{
    sync::{Semaphore, watch},
    task::{AbortHandle, JoinSet},
    time::{sleep, timeout},
};

use crate::{
    packets::Routes,
    protocol::{
        Admission, CONTROL, HOST, Invite, JoinRequest, MAX_CANDIDATES, MESH, Member, Subnet,
        receive_frame, send_frame, usable_address, validate_candidates, validate_roster,
    },
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PENDING: usize = 64;
const DATAGRAM_QUEUE_BYTES: usize = 256 * 1024;
type Roster = Arc<Vec<Member>>;

#[derive(Clone, clap::Args)]
pub struct NetworkOptions {
    /// Local UDP port; zero chooses an available port
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Additional reachable UDP address (repeatable)
    #[arg(long, value_name = "IP:PORT")]
    advertise: Vec<SocketAddr>,
    /// Disable automatic UDP port mapping on the local gateway
    #[arg(long)]
    no_port_map: bool,
}

impl NetworkOptions {
    pub async fn bind(&self, subnet: Subnet, alpn: &[u8]) -> Result<Endpoint> {
        validate_candidates(subnet, &self.advertise)?;
        let config = QuicTransportConfig::builder()
            .max_concurrent_bidi_streams(u32::from(alpn == CONTROL).into())
            .max_concurrent_uni_streams(0u32.into())
            .datagram_send_buffer_size(DATAGRAM_QUEUE_BYTES)
            .datagram_receive_buffer_size(Some(DATAGRAM_QUEUE_BYTES))
            .build();
        let mut builder = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .net_report_config(NetReportConfig::minimal())
            .alpns(vec![alpn.to_vec()])
            .transport_config(config);
        if self.no_port_map {
            builder = builder.portmapper_config(PortmapperConfig::Disabled);
        }
        if self.port != 0 {
            builder = builder
                .bind_addr((Ipv4Addr::UNSPECIFIED, self.port))?
                .bind_addr_with_opts(
                    (Ipv6Addr::UNSPECIFIED, self.port),
                    BindOpts::default().set_is_required(false),
                )?;
        }
        let endpoint = builder.bind().await.context("bind direct UDP endpoint")?;
        tracing::debug!(sockets = ?endpoint.bound_sockets(), "UDP sockets bound");
        Ok(endpoint)
    }

    fn candidates(&self, endpoint: &Endpoint, subnet: Subnet) -> Vec<SocketAddr> {
        let endpoint_addr = endpoint.addr();
        let mut addresses = self.advertise.clone();
        for address in endpoint_addr
            .ip_addrs()
            .filter(|&&address| looks_public(address))
            .chain(endpoint_addr.ip_addrs())
            .copied()
        {
            if addresses.len() == MAX_CANDIDATES {
                break;
            }
            if usable_address(subnet, address) && !addresses.contains(&address) {
                addresses.push(address);
            }
        }
        addresses
    }

    pub async fn invite(&self, endpoint: &Endpoint, subnet: Subnet) -> Result<Invite> {
        let mut watcher = endpoint.watch_addr();
        // Let local discovery and optional gateway mapping populate the self-contained invite.
        let _ = timeout(DISCOVERY_TIMEOUT, async {
            loop {
                let addresses = self.candidates(endpoint, subnet);
                if addresses.iter().copied().any(looks_public)
                    || (!addresses.is_empty() && (self.no_port_map || !self.advertise.is_empty()))
                {
                    break;
                }
                if watcher.updated().await.is_err() {
                    break;
                }
            }
        })
        .await;
        let addresses = self.candidates(endpoint, subnet);
        ensure!(
            !addresses.is_empty(),
            "no usable UDP addresses found; supply --advertise IP:PORT"
        );
        let mut secret = [0; 32];
        getrandom::fill(&mut secret)
            .map_err(|error| anyhow::anyhow!("could not generate invitation: {error}"))?;
        Ok(Invite {
            owner: endpoint.id(),
            subnet,
            secret,
            addresses,
        })
    }
}

fn looks_public(address: SocketAddr) -> bool {
    match address.ip() {
        std::net::IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && (a != 100 || !(64..=127).contains(&b))
        }
        std::net::IpAddr::V6(ip) => ip.segments()[0] & 0xe000 == 0x2000,
    }
}

struct Room {
    members: watch::Sender<Roster>,
    next_slot: Mutex<u8>,
}

impl Room {
    fn new() -> Self {
        Self {
            members: watch::Sender::new(Arc::new(Vec::new())),
            next_slot: Mutex::new(2),
        }
    }

    fn admit(&self, id: EndpointId, addresses: Vec<SocketAddr>) -> Result<Lease<'_>, Admission> {
        let mut slot = self.next_slot.lock().expect("membership lock");
        if self.members.borrow().iter().any(|member| member.id == id) {
            return Err(Admission::AlreadyJoined);
        }
        if *slot == 255 {
            return Err(Admission::RoomFull);
        }
        let assigned = *slot;
        *slot += 1;
        self.members.send_modify(|members| {
            Arc::make_mut(members).push(Member {
                slot: assigned,
                id,
                addresses,
            })
        });
        Ok(Lease {
            room: self,
            slot: assigned,
        })
    }
}

struct Lease<'a> {
    room: &'a Room,
    slot: u8,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.room.members.send_modify(|members| {
            Arc::make_mut(members).retain(|member| member.slot != self.slot)
        });
    }
}

fn with_observed(
    subnet: Subnet,
    mut addresses: Vec<SocketAddr>,
    observed: SocketAddr,
) -> Result<Vec<SocketAddr>> {
    validate_candidates(subnet, &addresses)?;
    if usable_address(subnet, observed) && !addresses.contains(&observed) {
        addresses.truncate(MAX_CANDIDATES - 1);
        addresses.insert(0, observed);
    }
    Ok(addresses)
}

pub async fn host(endpoint: &Endpoint, invite: &Invite, routes: Arc<Routes>) -> Result<()> {
    let room = Arc::new(Room::new());
    let pending = Arc::new(Semaphore::new(MAX_PENDING));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let incoming = incoming.context("host endpoint closed")?;
                let Ok(permit) = pending.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let IncomingAddr::Ip(observed) = incoming.remote_addr() else {
                    incoming.refuse();
                    continue;
                };
                let room = room.clone();
                let routes = routes.clone();
                let invite = invite.clone();
                tasks.spawn(async move {
                    let result = async {
                        let connection = timeout(HANDSHAKE_TIMEOUT, incoming).await??;
                        serve_member(&connection, &room, &invite, &routes, observed, permit).await
                    }.await;
                    if let Err(error) = result {
                        tracing::debug!(%error, "membership connection ended");
                    }
                });
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => result?,
        }
    }
}

async fn serve_member(
    connection: &Connection,
    room: &Room,
    invite: &Invite,
    routes: &Routes,
    observed: SocketAddr,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let (mut send, mut recv, request) = timeout(HANDSHAKE_TIMEOUT, async {
        let (send, mut recv) = connection.accept_bi().await?;
        let request: JoinRequest = receive_frame(&mut recv).await?;
        Ok::<_, anyhow::Error>((send, recv, request))
    })
    .await??;
    let admission = if bool::from(request.secret.ct_eq(&invite.secret)) {
        let addresses = with_observed(invite.subnet, request.addresses, observed)?;
        room.admit(connection.remote_id(), addresses)
    } else {
        Err(Admission::InvalidInvite)
    };
    let lease = match admission {
        Ok(lease) => lease,
        Err(reason) => {
            send_frame(&mut send, &reason).await?;
            send.finish()?;
            let _ = timeout(HANDSHAKE_TIMEOUT, send.stopped()).await;
            return Ok(());
        }
    };
    drop(permit);
    let slot = lease.slot;
    let link = routes
        .attach(slot, connection.clone(), true)
        .context("could not attach host link")?;
    let mut watch = room.members.subscribe();
    let control = async {
        send_frame(&mut send, &Admission::Accepted(slot)).await?;
        loop {
            let roster = watch.borrow_and_update().clone();
            send_frame(&mut send, roster.as_ref()).await?;
            if watch.changed().await.is_err() {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let candidates = async {
        loop {
            let addresses = receive_frame(&mut recv).await?;
            let addresses = with_observed(invite.subnet, addresses, observed)?;
            room.members.send_if_modified(|roster| {
                let Some(index) = roster.iter().position(|member| member.slot == slot) else {
                    return false;
                };
                if roster[index].addresses == addresses {
                    return false;
                }
                Arc::make_mut(roster)[index].addresses = addresses;
                true
            });
        }
    };
    tracing::info!(address = %invite.subnet.ip(slot), "member joined");
    let result = tokio::select! {
        result = control => result,
        result = candidates => result,
        () = link.receive() => Ok(()),
        _ = connection.closed() => Ok(()),
    };
    tracing::info!(address = %invite.subnet.ip(slot), "member left");
    result
}

pub struct Guest {
    connection: Connection,
    recv: RecvStream,
    send: SendStream,
    roster: Roster,
    pub slot: u8,
}

pub async fn admit(
    endpoint: &Endpoint,
    invite: &Invite,
    options: &NetworkOptions,
) -> Result<Guest> {
    let connection = timeout(
        HANDSHAKE_TIMEOUT,
        endpoint.connect(invite.endpoint(), CONTROL),
    )
    .await
    .context("no direct UDP path to the host before the connection deadline")?
    .context("could not reach the host over direct UDP")?;
    let guest = timeout(HANDSHAKE_TIMEOUT, async {
        let (mut send, mut recv) = connection.open_bi().await?;
        let request = JoinRequest {
            addresses: options.candidates(endpoint, invite.subnet),
            secret: invite.secret,
        };
        send_frame(&mut send, &request).await?;
        let slot = match receive_frame(&mut recv).await? {
            Admission::Accepted(slot) => slot,
            Admission::InvalidInvite => bail!("host rejected the invitation"),
            Admission::RoomFull => bail!("the room has used all available addresses"),
            Admission::AlreadyJoined => bail!("this endpoint is already in the room"),
        };
        let roster = receive_roster(&mut recv, invite, endpoint.id(), slot).await?;
        Ok::<_, anyhow::Error>(Guest {
            connection,
            recv,
            send,
            roster,
            slot,
        })
    })
    .await
    .context("host did not complete admission")??;
    Ok(guest)
}

async fn receive_roster(
    recv: &mut RecvStream,
    invite: &Invite,
    id: EndpointId,
    slot: u8,
) -> Result<Roster> {
    let roster: Vec<Member> = receive_frame(recv).await?;
    validate_roster(&roster, invite.owner, invite.subnet)?;
    ensure!(
        slot > HOST
            && roster
                .iter()
                .any(|member| member.slot == slot && member.id == id),
        "host revoked membership"
    );
    Ok(Arc::new(roster))
}

impl Guest {
    pub async fn run(
        self,
        endpoint: &Endpoint,
        invite: &Invite,
        network: &NetworkOptions,
        routes: Arc<Routes>,
    ) -> Result<()> {
        let Self {
            connection,
            mut recv,
            mut send,
            roster,
            slot,
        } = self;
        let Some(link) = routes.attach(HOST, connection.clone(), true) else {
            bail!("could not attach link to room host");
        };
        let (updates, members) = watch::channel(roster);
        let control = async {
            loop {
                match receive_roster(&mut recv, invite, endpoint.id(), slot).await {
                    Ok(roster) => {
                        updates.send_replace(roster);
                    }
                    Err(error) => return Err(error).context("room membership ended"),
                }
            }
        };
        let candidates = async {
            let mut watch = endpoint.watch_addr();
            let mut last = None;
            loop {
                let addresses = network.candidates(endpoint, invite.subnet);
                if last.as_ref() != Some(&addresses) {
                    send_frame(&mut send, &addresses).await?;
                    last = Some(addresses);
                }
                if watch.updated().await.is_err() {
                    break;
                }
            }
            Ok(())
        };
        tokio::select! {
            result = control => result,
            result = candidates => result,
            result = mesh(endpoint, routes.clone(), members, slot, invite.subnet) => result,
            () = link.receive() => Ok(()),
            _ = connection.closed() => Ok(()),
        }
    }
}

async fn mesh(
    endpoint: &Endpoint,
    routes: Arc<Routes>,
    mut members: watch::Receiver<Roster>,
    local: u8,
    subnet: Subnet,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    let mut dialers: HashMap<u8, (Member, AbortHandle)> = HashMap::new();
    let pending = Arc::new(Semaphore::new(MAX_PENDING));
    loop {
        {
            let roster = members.borrow_and_update().clone();
            dialers.retain(|_, (member, task)| {
                let keep = roster
                    .iter()
                    .any(|entry| entry.slot == member.slot && entry.id == member.id);
                if !keep {
                    task.abort();
                }
                keep
            });
            for member in roster.iter().filter(|member| member.slot != local) {
                dialers.entry(member.slot).or_insert_with(|| {
                    let task = tasks.spawn(dial_peer(
                        endpoint.clone(),
                        routes.clone(),
                        members.clone(),
                        member.clone(),
                        local,
                        subnet,
                    ));
                    (member.clone(), task)
                });
            }
        }

        tokio::select! {
            result = members.changed() => result?,
            incoming = endpoint.accept() => {
                let incoming = incoming.context("peer endpoint closed")?;
                let Ok(permit) = pending.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let routes = routes.clone();
                let mut members = members.clone();
                tasks.spawn(async move {
                    let Ok(Ok(connection)) = timeout(HANDSHAKE_TIMEOUT, incoming).await else { return };
                    drop(permit);
                    let member = members.borrow_and_update().iter()
                        .find(|member| member.id == connection.remote_id() && member.slot != local).cloned();
                    if let Some(member) = member {
                        let slot = member.slot;
                        if let Some(link) = routes.attach(slot, connection.clone(), slot < local) {
                            tokio::select! {
                                () = link.receive() => {},
                                _ = connection.closed() => {},
                                _ = members.wait_for(|roster| !roster.iter().any(|entry| entry.slot == slot && entry.id == member.id)) => {},
                            }
                        }
                    } else {
                        connection.close(1u32.into(), b"peer is not in room");
                    }
                });
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = result && !error.is_cancelled() {
                    return Err(error.into());
                }
            }
        }
    }
}

async fn dial_peer(
    endpoint: Endpoint,
    routes: Arc<Routes>,
    members: watch::Receiver<Roster>,
    member: Member,
    local: u8,
    subnet: Subnet,
) {
    let preferred = local < member.slot;
    if !preferred {
        // Both directions are eligible, but give one a head start to avoid duplicate links.
        sleep(Duration::from_millis(350)).await;
    }
    let mut delay = Duration::from_millis(250);
    loop {
        if routes.connected(member.slot) {
            delay = Duration::from_millis(250);
            sleep(Duration::from_secs(1)).await;
            continue;
        }
        let current = members
            .borrow()
            .iter()
            .find(|entry| entry.slot == member.slot && entry.id == member.id)
            .map(Member::endpoint);
        let Some(address) = current else { return };
        match timeout(HANDSHAKE_TIMEOUT, endpoint.connect(address, MESH)).await {
            Ok(Ok(connection)) => {
                if let Some(link) = routes.attach(member.slot, connection.clone(), preferred) {
                    tokio::select! {
                        () = link.receive() => {},
                        _ = connection.closed() => {},
                    }
                }
            }
            _ => {
                tracing::debug!(peer = %subnet.ip(member.slot), "direct peer unavailable; retrying")
            }
        }
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(8));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_memberships_release_identity_but_never_reuse_an_address() {
        let room = Room::new();
        let id = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let lease = room.admit(id, Vec::new()).ok().unwrap();
        assert_eq!(lease.slot, 2);
        assert!(matches!(
            room.admit(id, Vec::new()),
            Err(Admission::AlreadyJoined)
        ));
        drop(lease);
        assert!(room.members.borrow().is_empty());
        assert_eq!(room.admit(id, Vec::new()).ok().unwrap().slot, 3);
    }

    #[tokio::test]
    async fn only_the_correct_invite_is_admitted_over_direct_udp() {
        let subnet = "10.77.0.0/24".parse().unwrap();
        let options = NetworkOptions {
            port: 0,
            advertise: Vec::new(),
            no_port_map: true,
        };
        let owner = options.bind(subnet, CONTROL).await.unwrap();
        let client = options.bind(subnet, MESH).await.unwrap();
        let port = owner
            .bound_sockets()
            .into_iter()
            .find(SocketAddr::is_ipv4)
            .unwrap()
            .port();
        let invite = Invite {
            owner: owner.id(),
            subnet,
            secret: [9; 32],
            addresses: vec![(Ipv4Addr::LOCALHOST, port).into()],
        };
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let routes = Arc::new(Routes::new(subnet, HOST, sender));
        let task = tokio::spawn({
            let owner = owner.clone();
            let invite = invite.clone();
            async move { host(&owner, &invite, routes).await }
        });
        let mut bad = invite.clone();
        bad.secret[0] ^= 1;
        let error = admit(&client, &bad, &options).await.err().unwrap();
        assert!(
            error.to_string().contains("rejected the invitation"),
            "{error:#}"
        );
        let guest = admit(&client, &invite, &options).await.unwrap();
        assert_eq!(guest.slot, 2);
        client.close().await;
        owner.close().await;
        task.abort();
    }
}

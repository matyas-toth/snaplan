use std::{
    array,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwap;
use bytes::{Bytes, BytesMut};
use iroh::endpoint::Connection;
use tokio::sync::mpsc;
use tun_rs::{AsyncDevice, DeviceBuilder};

use crate::protocol::{MTU, Subnet};

const PACKET_BATCH: usize = 32;
const INBOUND_BATCHES: usize = 32;
const READ_SLAB: usize = 64 * 1024;

pub struct Routes {
    table: ArcSwap<[Option<Route>; 256]>,
    update: Mutex<()>,
    to_tun: mpsc::Sender<Vec<Bytes>>,
    subnet: Subnet,
    local: u8,
}

#[derive(Clone)]
struct Route {
    connection: Connection,
    preferred: bool,
}

impl Routes {
    pub(super) fn new(subnet: Subnet, local: u8, to_tun: mpsc::Sender<Vec<Bytes>>) -> Self {
        Self {
            table: ArcSwap::from_pointee(array::from_fn(|_| None)),
            update: Mutex::new(()),
            to_tun,
            subnet,
            local,
        }
    }

    pub fn connected(&self, slot: u8) -> bool {
        self.table.load()[usize::from(slot)].is_some()
    }

    pub fn attach(&self, slot: u8, connection: Connection, preferred: bool) -> Option<Link<'_>> {
        if connection.max_datagram_size().is_none_or(|size| size < MTU) {
            connection.close(1u32.into(), b"SnapLAN MTU unavailable");
            return None;
        }
        let _lock = self.update.lock().expect("route update lock");
        let current = self.table.load();
        if let Some(existing) = &current[usize::from(slot)] {
            if existing.connection.close_reason().is_none() && (existing.preferred || !preferred) {
                connection.close(0u32.into(), b"duplicate link");
                return None;
            }
            existing.connection.close(0u32.into(), b"replaced link");
        }
        let mut next = (**current).clone();
        next[usize::from(slot)] = Some(Route {
            connection: connection.clone(),
            preferred,
        });
        self.table.store(Arc::new(next));
        tracing::debug!(peer = %self.subnet.ip(slot), "direct link ready");
        Some(Link {
            routes: self,
            connection,
            slot,
        })
    }

    fn forward(&self, batch: &mut OutboundBatch) {
        let routes = self.table.load();
        for slot in batch.touched.drain(..) {
            let packets = &mut batch.packets[slot];
            if slot == 255 {
                for route in routes.iter().flatten() {
                    transmit(&route.connection, packets);
                }
            } else if let Some(route) = &routes[slot] {
                transmit(&route.connection, packets);
            }
            packets.clear();
        }
    }
}

fn transmit(connection: &Connection, packets: &[Bytes]) {
    if let [packet] = packets {
        let _ = connection.send_datagram(packet.clone());
    } else {
        // QUIC bounds each peer's datagram queue and discards old traffic under load.
        let _ = connection.send_many_datagrams(packets);
    }
}

struct OutboundBatch {
    packets: [Vec<Bytes>; 256],
    touched: Vec<usize>,
}

impl OutboundBatch {
    fn new() -> Self {
        Self {
            packets: array::from_fn(|_| Vec::new()),
            touched: Vec::with_capacity(PACKET_BATCH),
        }
    }

    fn push(&mut self, slot: u8, packet: Bytes) {
        let slot = usize::from(slot);
        if self.packets[slot].is_empty() {
            self.touched.push(slot);
        }
        self.packets[slot].push(packet);
    }
}

pub struct Link<'a> {
    routes: &'a Routes,
    slot: u8,
    connection: Connection,
}

impl Link<'_> {
    pub async fn receive(&self) {
        let subnet = self.routes.subnet;
        let source = subnet.ip(self.slot);
        let mut packets = [const { Bytes::new() }; PACKET_BATCH];
        while let Ok(count) = self.connection.read_many_datagrams(&mut packets).await {
            let accepted: Vec<_> = packets[..count]
                .iter_mut()
                .map(std::mem::take)
                .filter(|packet| accepts(packet, subnet, source, self.routes.local))
                .collect();
            if !accepted.is_empty() && self.routes.to_tun.send(accepted).await.is_err() {
                return;
            }
        }
    }
}

impl Drop for Link<'_> {
    fn drop(&mut self) {
        let _lock = self.routes.update.lock().expect("route update lock");
        let current = self.routes.table.load();
        if current[usize::from(self.slot)]
            .as_ref()
            .is_some_and(|route| route.connection.stable_id() == self.connection.stable_id())
        {
            let mut next = (**current).clone();
            next[usize::from(self.slot)] = None;
            self.routes.table.store(Arc::new(next));
        }
        self.connection.close(0u32.into(), b"link ended");
    }
}

pub struct Tunnel {
    device: AsyncDevice,
    routes: Arc<Routes>,
    inbound: mpsc::Receiver<Vec<Bytes>>,
}

impl Tunnel {
    pub fn open(subnet: Subnet, local: u8) -> Result<Self> {
        let device = DeviceBuilder::new()
            .ipv4(subnet.ip(local), 24, None)
            .mtu(MTU as u16)
            .build_async()
            .context(
                "could not create the virtual network interface (requires root or Administrator)",
            )?;
        let (sender, inbound) = mpsc::channel(INBOUND_BATCHES);
        Ok(Self {
            device,
            routes: Arc::new(Routes::new(subnet, local, sender)),
            inbound,
        })
    }

    pub fn name(&self) -> Result<String> {
        Ok(self.device.name()?)
    }

    pub fn routes(&self) -> Arc<Routes> {
        self.routes.clone()
    }

    pub async fn run(&mut self) -> Result<()> {
        tokio::try_join!(
            read_tun(&self.device, &self.routes),
            write_tun(&self.device, &mut self.inbound),
        )?;
        Ok(())
    }
}

async fn read_tun(device: &AsyncDevice, routes: &Routes) -> Result<()> {
    let source = routes.subnet.ip(routes.local);
    let mut slab = BytesMut::zeroed(READ_SLAB);
    let mut batch = OutboundBatch::new();
    loop {
        for index in 0..PACKET_BATCH {
            if slab.len() < MTU {
                slab = BytesMut::zeroed(READ_SLAB);
            }
            let result = if index == 0 {
                device.recv(&mut slab[..MTU]).await
            } else {
                device.try_recv(&mut slab[..MTU])
            };
            let size = match result {
                Ok(size) => size,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error).context("read virtual interface"),
            };
            if let Some((src, dst)) = ipv4_header(&slab[..size])
                && src == source
                && let Some(slot) = destination_slot(routes.subnet, dst)
            {
                batch.push(slot, slab.split_to(size).freeze());
            }
        }
        routes.forward(&mut batch);
    }
}

fn destination_slot(subnet: Subnet, dst: Ipv4Addr) -> Option<u8> {
    if subnet.group(dst) {
        Some(255)
    } else {
        subnet.slot(dst)
    }
}

async fn write_tun(device: &AsyncDevice, inbound: &mut mpsc::Receiver<Vec<Bytes>>) -> Result<()> {
    while let Some(packets) = inbound.recv().await {
        for packet in packets {
            let size = device
                .send(&packet)
                .await
                .context("write virtual interface")?;
            if size != packet.len() {
                bail!("short packet write to virtual interface");
            }
        }
    }
    Ok(())
}

fn ipv4_header(packet: &[u8]) -> Option<(Ipv4Addr, Ipv4Addr)> {
    if !(20..=MTU).contains(&packet.len()) || (packet[0] >> 4) != 4 {
        return None;
    }
    let header_len = usize::from(packet[0] & 15) * 4;
    let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    if header_len < 20 || header_len > total_len || total_len != packet.len() {
        return None;
    }
    Some((
        Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]),
        Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]),
    ))
}

fn accepts(packet: &[u8], subnet: Subnet, from: Ipv4Addr, local: u8) -> bool {
    ipv4_header(packet)
        .is_some_and(|(src, dst)| src == from && (dst == subnet.ip(local) || subnet.group(dst)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(src: Ipv4Addr, dst: Ipv4Addr) -> [u8; 20] {
        let mut packet = [0; 20];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&20u16.to_be_bytes());
        packet[12..16].copy_from_slice(&src.octets());
        packet[16..20].copy_from_slice(&dst.octets());
        packet
    }

    #[test]
    fn only_authenticated_sources_and_local_destinations_enter_tun() {
        let subnet: Subnet = "10.77.0.0/24".parse().unwrap();
        let peer = subnet.ip(2);
        for dst in [
            subnet.ip(1),
            subnet.ip(255),
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(239, 42, 0, 1),
        ] {
            assert!(accepts(&packet(peer, dst), subnet, peer, 1));
        }
        assert!(!accepts(
            &packet(subnet.ip(3), subnet.ip(1)),
            subnet,
            peer,
            1
        ));
        assert!(!accepts(&packet(peer, subnet.ip(3)), subnet, peer, 1));
        assert!(!accepts(
            &packet(peer, Ipv4Addr::new(1, 1, 1, 1)),
            subnet,
            peer,
            1
        ));
    }

    #[test]
    fn malformed_ip_headers_are_dropped() {
        let mut packet = packet(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST);
        assert!(ipv4_header(&packet).is_some());
        assert!(ipv4_header(&packet[..19]).is_none());
        for byte in [0x44, 0x46, 0x65] {
            packet[0] = byte;
            assert!(ipv4_header(&packet).is_none());
        }
        packet[0] = 0x45;
        packet[3] = 19;
        assert!(ipv4_header(&packet).is_none());
    }
}

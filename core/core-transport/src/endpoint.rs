use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use core_protocol::{
    read_frame, write_frame, ConnectionType, ControlMessage, HandshakeStateMachine, NodeId,
    SessionRole, SessionTicket, TransferProfile, MAX_CONTROL_FRAME_SIZE,
    PROTOCOL_VERSION,
};
use core_storage::ChunkSource;
use quinn::{Endpoint, EndpointConfig, TransportConfig};
use rand::RngCore;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::discovery::{
    local_lan_addrs_with_overrides, local_ticket_addrs_with_overrides, DiscoveryEvent,
    LanDiscovery, LocalPeer,
};
use crate::error::{Result, TransportError};
use crate::identity::{build_bbr_transport_config_for_profile, peer_node_id, PeerIdentity};
use crate::lan_lane::LanTcpLane;
use crate::magic_socket::{MagicUdpSocket, PathChangeEvent};
use crate::nat::NatCoordinator;
use crate::port_map::{try_map_udp_port, PortMappingLease};
use crate::streaming::{self, StreamFile, StreamInput, StreamOffer};
use crate::transfer::{
    graceful_close, run_controlled_sender, run_receiver_session_with_lan_lane,
    run_sender_session_with_lan_lane, send_and_receive_hello, TransferDirection, TransferProgress,
    TransferSummary, DEFAULT_PARALLEL_STREAMS,
};

/// Decision returned by the application / UI for an incoming LAN push transfer offer.
#[derive(Debug)]
pub enum IncomingOfferDecision {
    Accept { output_dir: PathBuf },
    Reject { reason: String },
}

/// Incoming LAN transfer offer awaiting user approval.
#[derive(Debug)]
pub struct IncomingOffer {
    pub transfer_id: String,
    pub sender_node_id: NodeId,
    pub sender_name: String,
    pub files: Vec<StreamFile>,
    pub total_size: u64,
    pub connection_type: ConnectionType,
    pub responder: oneshot::Sender<IncomingOfferDecision>,
}

/// Registered hosted session waiting for remote ticket holders to connect and pull chunks.
#[derive(Clone)]
pub struct HostedSession {
    pub transfer_id: String,
    pub session_token: [u8; 16],
    pub ticket: SessionTicket,
    pub ticket_code: String,
    pub source: Arc<ChunkSource>,
    pub paused: Arc<AtomicBool>,
    pub cancel: CancellationToken,
}

/// Event emitted when an incoming or hosted transfer session finishes or fails on the endpoint.
#[derive(Debug, Clone)]
pub enum EndpointSessionOutcome {
    Completed {
        transfer_id: String,
        direction: crate::transfer::TransferDirection,
        summary: TransferSummary,
    },
    Failed {
        transfer_id: String,
        direction: crate::transfer::TransferDirection,
        error: String,
    },
}

/// Event emitted when a transfer's underlying transport path transitions (e.g., Relayed -> Direct-P2P).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferConnectionChanged {
    pub transfer_id: String,
    pub peer_node_id: NodeId,
    pub connection_type: ConnectionType,
}

/// High-level QUIC P2P endpoint handling BBR multi-stream transfers, mDNS LAN discovery,
/// STUN/UDP hole-punching, and end-to-end encrypted relay fallback with live path upgrades.
pub struct VeloceEndpoint {
    identity: PeerIdentity,
    device_name: String,
    profile: TransferProfile,
    override_lan_addrs: Vec<IpAddr>,
    relay_hosts: Vec<String>,
    endpoint: Endpoint,
    magic_socket: Arc<MagicUdpSocket>,
    lan_lane: Option<Arc<LanTcpLane>>,
    nat: Arc<NatCoordinator>,
    transport_config: Arc<TransportConfig>,
    listen_addr: SocketAddr,
    discovery: Option<LanDiscovery>,
    hosted_sessions: Arc<RwLock<HashMap<[u8; 16], HostedSession>>>,
    active_cancellations: Arc<Mutex<HashMap<String, CancellationToken>>>,
    stream_controls: Mutex<HashMap<String, (TransferDirection, watch::Sender<bool>)>>,
    port_mapping: Mutex<Option<PortMappingLease>>,
    progress_tx: mpsc::UnboundedSender<TransferProgress>,
    outcomes_tx: mpsc::UnboundedSender<EndpointSessionOutcome>,
    conn_changed_tx: broadcast::Sender<TransferConnectionChanged>,
    default_parallel_streams: usize,
    cancel: CancellationToken,
}

/// Configuration for spinning up a `VeloceEndpoint`.
#[derive(Debug, Clone)]
pub struct EndpointOptions {
    pub bind_addr: SocketAddr,
    pub device_name: String,
    pub enable_mdns: bool,
    pub parallel_streams: usize,
    /// Pre-resolved relay socket addresses.
    pub relay_addrs: Vec<SocketAddr>,
    /// Relay endpoints specified as DNS `host:port` or `ip:port` strings (resolved dynamically).
    pub relay_hosts: Vec<String>,
    /// Runtime memory & concurrency profile (`Desktop` vs `Mobile`).
    pub profile: TransferProfile,
    /// Optional platform-provided local LAN IPs (e.g., Android API 30+ `ConnectivityManager`).
    pub override_lan_addrs: Vec<IpAddr>,
    /// Forces virtual peer traffic through the relay (useful for symmetric NAT testing).
    pub force_relay: bool,
    /// Optional path where the node's Ed25519 PKCS#8 private key is persisted across restarts
    /// so trusted-device pinning keeps working permanently.
    pub identity_key_path: Option<PathBuf>,
}

impl Default for EndpointOptions {
    fn default() -> Self {
        Self {
            // Dual-stack [::]:0 handles native IPv6 (bypassing mobile 4G/5G IPv4 CGNAT)
            // and IPv4 on one UDP port, automatically falling back to 0.0.0.0:0 if IPv6 is disabled.
            bind_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
            device_name: "Veloce Node".into(),
            enable_mdns: true,
            parallel_streams: DEFAULT_PARALLEL_STREAMS,
            relay_addrs: Vec::new(),
            relay_hosts: Vec::new(),
            profile: TransferProfile::Desktop,
            override_lan_addrs: Vec::new(),
            force_relay: false,
            identity_key_path: None,
        }
    }
}

/// Receiver channels returned alongside a running `VeloceEndpoint`.
pub struct EndpointChannels {
    pub incoming_offers: mpsc::UnboundedReceiver<IncomingOffer>,
    pub progress_rx: mpsc::UnboundedReceiver<TransferProgress>,
    pub outcomes_rx: mpsc::UnboundedReceiver<EndpointSessionOutcome>,
    pub conn_changed_rx: broadcast::Receiver<TransferConnectionChanged>,
}

impl VeloceEndpoint {
    /// Binds a multiplexed `MagicUdpSocket` under QUIC with BBR congestion control,
    /// Ed25519 mutual TLS 1.3, optional mDNS discovery, and NAT/relay coordination.
    pub async fn bind(opts: EndpointOptions) -> Result<(Arc<Self>, EndpointChannels)> {
        let identity = match opts.identity_key_path.as_deref() {
            Some(path) => PeerIdentity::load_or_generate(path)?,
            None => PeerIdentity::generate()?,
        };
        let transport_config = build_bbr_transport_config_for_profile(opts.profile)?;
        let server_config = identity.build_server_config(Arc::clone(&transport_config))?;

        let (magic_socket, signaling_rx) =
            MagicUdpSocket::bind_with_profile(opts.bind_addr, identity.node_id(), opts.profile)
                .await?;
        magic_socket.set_force_relay(opts.force_relay);
        let listen_addr = magic_socket.local_addr()?;

        let runtime = quinn::default_runtime().ok_or_else(|| {
            TransportError::Connection("no async runtime available for QUIC endpoint".into())
        })?;
        let endpoint = Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            Some(server_config),
            Arc::clone(&magic_socket) as Arc<dyn quinn::AsyncUdpSocket>,
            runtime,
        )?;

        // Resolve any DNS `host:port` relay entries alongside pre-resolved `relay_addrs`.
        let mut resolved_relays = opts.relay_addrs.clone();
        for host in &opts.relay_hosts {
            let trimmed = host.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(iter) = tokio::net::lookup_host(trimmed).await {
                for addr in iter {
                    if !resolved_relays.contains(&addr) {
                        resolved_relays.push(addr);
                    }
                }
            }
        }

        let cancel = CancellationToken::new();
        let lan_lane = LanTcpLane::try_bind(
            opts.bind_addr,
            listen_addr.port(),
            opts.profile,
            &identity,
            &cancel,
        );
        let nat = NatCoordinator::start(
            Arc::clone(&magic_socket),
            signaling_rx,
            resolved_relays.clone(),
            cancel.clone(),
        );

        // Eagerly register with configured relays so incoming global sessions can reach us immediately.
        for relay in &resolved_relays {
            let _ = nat.register_with_relay(*relay).await;
        }

        let discovery = if opts.enable_mdns {
            match LanDiscovery::start_with_overrides(
                identity.node_id(),
                opts.device_name.clone(),
                listen_addr.port(),
                &opts.override_lan_addrs,
            ) {
                Ok(disc) => Some(disc),
                Err(err) => {
                    tracing::warn!("mDNS LAN discovery unavailable: {}", err);
                    None
                }
            }
        } else {
            None
        };

        let (offers_tx, incoming_offers) = mpsc::unbounded_channel();
        let (progress_tx, progress_rx) = mpsc::unbounded_channel();
        let (outcomes_tx, outcomes_rx) = mpsc::unbounded_channel();
        let (conn_changed_tx, conn_changed_rx) = broadcast::channel(64);
        let hosted_sessions: Arc<RwLock<HashMap<[u8; 16], HostedSession>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let active_cancellations: Arc<Mutex<HashMap<String, CancellationToken>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let node = Arc::new(Self {
            identity,
            device_name: opts.device_name,
            profile: opts.profile,
            override_lan_addrs: opts.override_lan_addrs,
            relay_hosts: opts.relay_hosts,
            endpoint,
            magic_socket,
            lan_lane,
            nat,
            transport_config,
            listen_addr,
            discovery,
            hosted_sessions,
            active_cancellations,
            stream_controls: Mutex::new(HashMap::new()),
            port_mapping: Mutex::new(None),
            progress_tx,
            outcomes_tx,
            conn_changed_tx,
            default_parallel_streams: opts.parallel_streams.max(1),
            cancel,
        });

        node.spawn_accept_loop(offers_tx, node.default_parallel_streams);
        node.spawn_lan_liveness_loop();

        Ok((
            node,
            EndpointChannels {
                incoming_offers,
                progress_rx,
                outcomes_rx,
                conn_changed_rx,
            },
        ))
    }

    pub fn node_id(&self) -> NodeId {
        self.identity.node_id()
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn override_lan_addrs(&self) -> &[IpAddr] {
        &self.override_lan_addrs
    }

    pub fn profile(&self) -> TransferProfile {
        self.profile
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn magic_socket(&self) -> &Arc<MagicUdpSocket> {
        &self.magic_socket
    }

    pub fn nat(&self) -> &Arc<NatCoordinator> {
        &self.nat
    }

    pub fn set_force_relay(&self, force: bool) {
        self.magic_socket.set_force_relay(force);
    }

    pub fn local_peers(&self) -> Vec<LocalPeer> {
        self.discovery
            .as_ref()
            .map(LanDiscovery::list_peers)
            .unwrap_or_default()
    }

    /// Updates explicit platform LAN IP overrides (e.g., on mobile Wi-Fi <-> cellular switch).
    pub fn refresh_network(&self, override_lan_addrs: Vec<IpAddr>) {
        if let Some(ref disc) = self.discovery {
            disc.update_overrides(override_lan_addrs);
        }
    }

    pub fn subscribe_discovery(&self) -> Option<broadcast::Receiver<DiscoveryEvent>> {
        self.discovery.as_ref().map(LanDiscovery::subscribe)
    }

    pub fn subscribe_path_changes(&self) -> broadcast::Receiver<PathChangeEvent> {
        self.magic_socket.subscribe_path_changes()
    }

    pub fn subscribe_connection_changes(&self) -> broadcast::Receiver<TransferConnectionChanged> {
        self.conn_changed_tx.subscribe()
    }

    /// Registers files for sharing and generates a shareable `SessionTicket` (plus `veloce1...` code)
    /// containing LAN hints, STUN reflexive public address (if discovered), and relay hints.
    pub fn host_session(
        &self,
        source: Arc<ChunkSource>,
        extra_addrs: Vec<SocketAddr>,
        mut relay_hints: Vec<String>,
    ) -> Result<HostedSession> {
        let mut session_token = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut session_token);

        let mut direct_addrs =
            local_ticket_addrs_with_overrides(self.listen_addr.port(), &self.override_lan_addrs);
        if let Some(lease) = self
            .port_mapping
            .lock()
            .expect("port_mapping lock poisoned")
            .clone()
        {
            if !direct_addrs.contains(&lease.external_addr) {
                direct_addrs.push(lease.external_addr);
            }
        }
        for public in self.nat.public_addrs() {
            if !direct_addrs.contains(&public) {
                direct_addrs.push(public);
            }
        }
        for addr in extra_addrs {
            if !addr.ip().is_unspecified() && !direct_addrs.contains(&addr) {
                direct_addrs.push(addr);
            }
        }
        if direct_addrs.is_empty() {
            direct_addrs.push(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                self.listen_addr.port(),
            ));
        }

        // Preserve DNS `host:port` relay strings first so tickets remain dual-stack portable.
        for host in &self.relay_hosts {
            let trimmed = host.trim().to_string();
            if !trimmed.is_empty() && !relay_hints.contains(&trimmed) {
                relay_hints.push(trimmed);
            }
        }
        for configured_relay in self.nat.relay_addrs() {
            let s = configured_relay.to_string();
            if !relay_hints.contains(&s) {
                relay_hints.push(s);
            }
        }

        let manifest = source.manifest();
        let ticket = SessionTicket::new(
            self.node_id(),
            direct_addrs,
            relay_hints,
            manifest.merkle_root,
            session_token,
            manifest.total_size,
            manifest.files.len() as u32,
        );
        let ticket_code = ticket.encode()?;
        let transfer_id = hex::encode(&manifest.session_id[..8]);
        let cancel = self.cancel.child_token();

        let hosted = HostedSession {
            transfer_id: transfer_id.clone(),
            session_token,
            ticket,
            ticket_code,
            source,
            paused: Arc::new(AtomicBool::new(false)),
            cancel: cancel.clone(),
        };

        self.hosted_sessions
            .write()
            .expect("hosted_sessions lock poisoned")
            .insert(session_token, hosted.clone());
        self.active_cancellations
            .lock()
            .expect("cancellations lock poisoned")
            .insert(transfer_id, cancel);

        Ok(hosted)
    }

    /// Async session hoster that refreshes relay registrations (surviving mobile Wi-Fi <-> cellular
    /// transitions) and performs RFC 5389 public STUN discovery when needed before encoding the ticket.
    pub async fn host_session_async(
        &self,
        source: Arc<ChunkSource>,
        extra_addrs: Vec<SocketAddr>,
        relay_hints: Vec<String>,
        allow_public_stun: bool,
    ) -> Result<HostedSession> {
        let mut active_relays: Vec<SocketAddr> = self.nat.relay_addrs();
        for hint in relay_hints.iter().chain(self.relay_hosts.iter()) {
            let trimmed = hint.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(Ok(resolved)) =
                tokio::time::timeout(Duration::from_millis(800), tokio::net::lookup_host(trimmed))
                    .await
            {
                for addr in resolved {
                    self.nat.add_relay(addr);
                    if !active_relays.contains(&addr) {
                        active_relays.push(addr);
                    }
                }
            }
        }

        for relay in &active_relays {
            let _ = self.nat.register_with_relay(*relay).await;
            if self.nat.public_addr().is_none() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(600),
                    self.nat.discover_public_addr(*relay),
                )
                .await;
            }
        }

        // Run zero-cost dual-stack RFC 5389 STUN + automatic UPnP IGD / NAT-PMP router port
        // forwarding in parallel so Cone NAT, home Wi-Fi -> 4G/5G CGNAT, and native IPv6
        // transfers connect directly without needing a paid relay server.
        if allow_public_stun && !self.magic_socket.is_force_relay() {
            let need_port_map = self
                .port_mapping
                .lock()
                .expect("port_mapping lock poisoned")
                .is_none();
            let lan_v4s: Vec<Ipv4Addr> =
                local_lan_addrs_with_overrides(self.listen_addr.port(), &self.override_lan_addrs)
                    .into_iter()
                    .filter_map(|a| match a.ip() {
                        IpAddr::V4(v4) => Some(v4),
                        IpAddr::V6(_) => None,
                    })
                    .collect();

            let stun_fut = self.nat.discover_public_addrs_rfc5389();
            let port_map_fut = async {
                if need_port_map && self.magic_socket.supports_ipv4() {
                    try_map_udp_port(self.listen_addr.port(), &lan_v4s).await
                } else {
                    None
                }
            };

            let (_stun_addrs, maybe_lease) = tokio::join!(stun_fut, port_map_fut);
            if let Some(lease) = maybe_lease {
                tracing::info!(
                    protocol = ?lease.protocol,
                    external_addr = %lease.external_addr,
                    "Mapped public UDP port on local router for direct P2P"
                );
                *self
                    .port_mapping
                    .lock()
                    .expect("port_mapping lock poisoned") = Some(lease);
            }
        }

        self.host_session(source, extra_addrs, relay_hints)
    }

    /// Pre-registers a cancellation token for `transfer_id` synchronously before spawning
    /// background join tasks so immediate `pause_transfer` / `cancel_transfer` calls never race.
    pub fn prepare_transfer_cancellation(&self, transfer_id: &str) -> CancellationToken {
        let cancel = self.cancel.child_token();
        self.active_cancellations
            .lock()
            .expect("cancellations lock poisoned")
            .insert(transfer_id.to_string(), cancel.clone());
        cancel
    }

    /// Smart global session joiner:
    /// 1. Tries direct LAN / mDNS addresses first (unless `force_relay` is enabled).
    /// 2. Coordinates STUN + simultaneous UDP hole-punching via relay hints.
    /// 3. Falls back seamlessly to end-to-end encrypted relay while continuously probing
    ///    in the background to live-upgrade the active QUIC connection back to `Direct-P2P`.
    pub async fn join_session(
        &self,
        ticket: &SessionTicket,
        output_dir: PathBuf,
        parallel_streams: Option<usize>,
    ) -> Result<TransferSummary> {
        let transfer_id = hex::encode(&ticket.merkle_root[..8]);
        let cancel = self.prepare_transfer_cancellation(&transfer_id);
        self.join_session_with_cancel(ticket, output_dir, parallel_streams, cancel)
            .await
    }

    /// Joins a global session using a pre-registered `CancellationToken`, automatically
    /// reconnecting with capped exponential backoff (and instant mDNS wake-up on LAN
    /// rediscovery) to resume missing chunks if a transient network drop interrupts an
    /// in-progress transfer.
    pub async fn join_session_with_cancel(
        &self,
        ticket: &SessionTicket,
        output_dir: PathBuf,
        parallel_streams: Option<usize>,
        cancel: CancellationToken,
    ) -> Result<TransferSummary> {
        let root_prefix = hex::encode(&ticket.merkle_root[..8]);
        let state_path = output_dir.join(format!(".veloce-resume-{root_prefix}.state"));
        let retry_delays_ms = [300u64, 700, 1500, 3000, 5000, 8000, 10_000, 10_000, 10_000];
        let mut attempt = 0usize;
        let mut disc_rx = self.subscribe_discovery();

        struct CancelRegistrationGuard<'a> {
            cancellations: &'a Mutex<HashMap<String, CancellationToken>>,
            transfer_id: String,
        }
        impl Drop for CancelRegistrationGuard<'_> {
            fn drop(&mut self) {
                self.cancellations
                    .lock()
                    .expect("cancellations lock poisoned")
                    .remove(&self.transfer_id);
            }
        }
        let _cancel_guard = CancelRegistrationGuard {
            cancellations: &self.active_cancellations,
            transfer_id: root_prefix.clone(),
        };

        loop {
            // Re-register the outer cancellation token before every attempt so Pause/Cancel
            // remains effective even after an inner `pull_over_connection` cleanup.
            self.active_cancellations
                .lock()
                .expect("cancellations lock poisoned")
                .insert(root_prefix.clone(), cancel.clone());

            match self
                .join_session_once(ticket, output_dir.clone(), parallel_streams, cancel.clone())
                .await
            {
                Ok(summary) => return Ok(summary),
                Err(err) => {
                    let is_transient = matches!(
                        err,
                        TransportError::Connection(_)
                            | TransportError::Timeout(_)
                            | TransportError::Connect(_)
                            | TransportError::Write(_)
                            | TransportError::Read(_)
                            | TransportError::Io(_)
                            | TransportError::NatTraversal(_)
                    );
                    if cancel.is_cancelled()
                        || !is_transient
                        || attempt >= retry_delays_ms.len()
                        || !state_path.exists()
                    {
                        return Err(err);
                    }
                    let backoff = Duration::from_millis(retry_delays_ms[attempt]);
                    attempt += 1;
                    tracing::warn!(
                        transfer_id = %root_prefix,
                        attempt,
                        backoff_ms = backoff.as_millis() as u64,
                        error = %err,
                        "Transient transfer interruption detected; waiting to auto-resume missing chunks"
                    );
                    // Ensure pause/cancel can interrupt the backoff sleep immediately.
                    self.active_cancellations
                        .lock()
                        .expect("cancellations lock poisoned")
                        .insert(root_prefix.clone(), cancel.clone());
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            return Err(TransportError::Cancelled("transfer cancelled".into()));
                        }
                        _ = wait_for_peer_rediscovery(&mut disc_rx, ticket.node_id) => {
                            tracing::info!(
                                transfer_id = %root_prefix,
                                peer = %ticket.node_id.short_id(),
                                "Peer rediscovered on LAN; auto-resuming immediately"
                            );
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                }
            }
        }
    }

    async fn join_session_once(
        &self,
        ticket: &SessionTicket,
        output_dir: PathBuf,
        parallel_streams: Option<usize>,
        cancel: CancellationToken,
    ) -> Result<TransferSummary> {
        let streams = parallel_streams.unwrap_or(self.default_parallel_streams);
        let transfer_id = hex::encode(&ticket.merkle_root[..8]);
        if cancel.is_cancelled() {
            return Err(TransportError::Cancelled("transfer cancelled".into()));
        }

        // Resolve relay hints from ticket + configured DNS relay_hosts + pre-resolved relays.
        let mut relays: Vec<SocketAddr> = Vec::new();
        for hint in ticket.relay_hints.iter().chain(self.relay_hosts.iter()) {
            let trimmed = hint.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(resolved) = tokio::net::lookup_host(trimmed).await {
                for addr in resolved {
                    if !relays.contains(&addr) {
                        relays.push(addr);
                    }
                }
            }
        }
        for r in self.nat.relay_addrs() {
            if !relays.contains(&r) {
                relays.push(r);
            }
        }

        // Gather direct candidate addresses (mDNS peers first, then ticket hints).
        let mut direct_candidates: Vec<SocketAddr> = Vec::new();
        if let Some(ref disc) = self.discovery {
            if let Some(peer) = disc.get_peer(&ticket.node_id) {
                for addr in peer.addresses {
                    if !direct_candidates.contains(&addr) {
                        direct_candidates.push(addr);
                    }
                }
            }
        }
        for &addr in &ticket.direct_addrs {
            if !direct_candidates.contains(&addr) {
                direct_candidates.push(addr);
            }
        }

        // Step 1: Race all direct LAN / IPv6 / UPnP / STUN / mesh-VPN candidates in parallel
        // (Happy Eyeballs) so unreachable private LAN IPs never stall public IPv6/WAN dials.
        if !self.magic_socket.is_force_relay() && !direct_candidates.is_empty() {
            let direct_timeout = if relays.is_empty() {
                Duration::from_secs(6)
            } else {
                Duration::from_millis(1500)
            };
            let supports_v4 = self.magic_socket.supports_ipv4();
            let supports_v6 = self.magic_socket.supports_ipv6();
            let server_name = format!("{}.veloce.local", ticket.node_id.to_base32());

            if let Ok(client_cfg) = self
                .identity
                .build_client_config(Some(ticket.node_id), Arc::clone(&self.transport_config))
            {
                let mut racers: JoinSet<std::result::Result<(SocketAddr, quinn::Connection), ()>> =
                    JoinSet::new();
                for &addr in direct_candidates
                    .iter()
                    .filter(|a| (a.is_ipv4() && supports_v4) || (a.is_ipv6() && supports_v6))
                    .take(16)
                {
                    let ep = self.endpoint.clone();
                    let cfg = client_cfg.clone();
                    let sni = server_name.clone();
                    racers.spawn(async move {
                        let connecting = ep.connect_with(cfg, addr, &sni).map_err(|_| ())?;
                        let conn = tokio::time::timeout(direct_timeout, connecting)
                            .await
                            .map_err(|_| ())?
                            .map_err(|_| ())?;
                        Ok((addr, conn))
                    });
                }

                loop {
                    let joined = tokio::select! {
                        _ = cancel.cancelled() => {
                            racers.abort_all();
                            return Err(TransportError::Cancelled("transfer cancelled".into()));
                        }
                        next = racers.join_next() => {
                            let Some(res) = next else { break };
                            res
                        }
                    };
                    if let Ok(Ok((addr, conn))) = joined {
                        racers.abort_all();
                        while let Some(extra) = racers.try_join_next() {
                            if let Ok(Ok((_, losing_conn))) = extra {
                                losing_conn.close(0u32.into(), b"superseded");
                            }
                        }
                        let conn_type = classify_socket_addr(addr);
                        let _ = self.conn_changed_tx.send(TransferConnectionChanged {
                            transfer_id: transfer_id.clone(),
                            peer_node_id: ticket.node_id,
                            connection_type: conn_type,
                        });
                        return self
                            .pull_over_connection(
                                transfer_id,
                                ticket,
                                conn,
                                output_dir,
                                streams,
                                conn_type,
                                Vec::new(),
                                cancel,
                            )
                            .await;
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(TransportError::Cancelled("transfer cancelled".into()));
        }

        // Step 2 & 3: NAT traversal via relay (UDP hole-punching -> encrypted relay fallback).
        let mut last_err: Option<TransportError> = None;
        for relay_addr in relays {
            if cancel.is_cancelled() {
                return Err(TransportError::Cancelled("transfer cancelled".into()));
            }
            let plan_res = tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(TransportError::Cancelled("transfer cancelled".into()));
                }
                res = self.nat.resolve_peer_via_relay(
                    ticket.node_id,
                    relay_addr,
                    &direct_candidates,
                    Duration::from_millis(800),
                ) => res,
            };
            match plan_res {
                Ok(plan) => {
                    let conn_res = tokio::select! {
                        _ = cancel.cancelled() => {
                            return Err(TransportError::Cancelled("transfer cancelled".into()));
                        }
                        res = self.connect_verified_with_timeout(
                            plan.dial_addr,
                            Some(ticket.node_id),
                            Duration::from_secs(10),
                        ) => res,
                    };
                    match conn_res {
                        Ok(conn) => {
                            let _ = self.conn_changed_tx.send(TransferConnectionChanged {
                                transfer_id: transfer_id.clone(),
                                peer_node_id: ticket.node_id,
                                connection_type: plan.connection_type,
                            });
                            return self
                                .pull_over_connection(
                                    transfer_id,
                                    ticket,
                                    conn,
                                    output_dir,
                                    streams,
                                    plan.connection_type,
                                    plan.upgrade_candidates,
                                    cancel,
                                )
                                .await;
                        }
                        Err(err) => {
                            last_err = Some(err);
                        }
                    }
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            TransportError::NatTraversal(
                "could not reach peer directly or via any configured relay".into(),
            )
        }))
    }

    /// Directly connects to a known socket address and pulls a session described by a `SessionTicket`.
    pub async fn pull_session_direct(
        &self,
        ticket: &SessionTicket,
        target_addr: SocketAddr,
        output_dir: PathBuf,
        parallel_streams: usize,
        connection_type: ConnectionType,
    ) -> Result<TransferSummary> {
        let transfer_id = hex::encode(&ticket.merkle_root[..8]);
        let cancel = self.cancel.child_token();
        self.active_cancellations
            .lock()
            .expect("cancellations lock poisoned")
            .insert(transfer_id.clone(), cancel.clone());
        let conn = self
            .connect_verified_with_timeout(target_addr, Some(ticket.node_id), Duration::from_secs(15))
            .await?;
        let _ = self.conn_changed_tx.send(TransferConnectionChanged {
            transfer_id: transfer_id.clone(),
            peer_node_id: ticket.node_id,
            connection_type,
        });
        self.pull_over_connection(
            transfer_id,
            ticket,
            conn,
            output_dir,
            parallel_streams,
            connection_type,
            Vec::new(),
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn pull_over_connection(
        &self,
        transfer_id: String,
        ticket: &SessionTicket,
        conn: quinn::Connection,
        output_dir: PathBuf,
        parallel_streams: usize,
        initial_connection_type: ConnectionType,
        upgrade_candidates: Vec<SocketAddr>,
        cancel: CancellationToken,
    ) -> Result<TransferSummary> {
        if cancel.is_cancelled() {
            graceful_close(&conn).await;
            return Err(TransportError::Cancelled("transfer cancelled".into()));
        }

        let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await?;
        let mut sm = HandshakeStateMachine::new(SessionRole::Receiver, Some(ticket.session_token));

        send_and_receive_hello(
            &mut ctrl_send,
            &mut ctrl_recv,
            &mut sm,
            self.node_id(),
            &self.device_name,
            Some(ticket.session_token),
            Some(ticket.node_id),
        )
        .await?;

        let offer_msg: ControlMessage = read_frame(&mut ctrl_recv, MAX_CONTROL_FRAME_SIZE)
            .await?
            .ok_or_else(|| TransportError::Connection("sender closed before Offer".into()))?;

        let manifest = match offer_msg {
            ControlMessage::Offer {
                manifest,
                sender_name,
            } => {
                if manifest.merkle_root != ticket.merkle_root {
                    let _ = write_frame(
                        &mut ctrl_send,
                        &ControlMessage::Reject {
                            reason: "Merkle root mismatch".into(),
                        },
                        MAX_CONTROL_FRAME_SIZE,
                    )
                    .await;
                    return Err(TransportError::MerkleRootMismatch);
                }
                sm.on_receive(ControlMessage::Offer {
                    manifest: manifest.clone(),
                    sender_name,
                })?;
                manifest
            }
            ControlMessage::Cancel { reason } => return Err(TransportError::Cancelled(reason)),
            other => {
                return Err(TransportError::Protocol(
                    core_protocol::ProtocolError::InvalidTransition {
                        state: sm.state().to_string(),
                        event: format!("{other:?}"),
                    },
                ));
            }
        };

        let ct = Arc::new(Mutex::new(initial_connection_type));

        // Watch for live Relayed -> Direct-P2P path upgrades and propagate to telemetry & UI.
        let upgrade_cancel = cancel.child_token();
        let watcher_handle = self.spawn_path_upgrade_watcher(
            transfer_id.clone(),
            ticket.node_id,
            Arc::clone(&ct),
            upgrade_cancel.clone(),
        );
        if initial_connection_type == ConnectionType::Relayed && !upgrade_candidates.is_empty() {
            self.nat.spawn_background_upgrade(
                ticket.node_id,
                upgrade_candidates,
                upgrade_cancel.clone(),
            );
        }

        let was_cancelled_ref = cancel.clone();
        let summary = run_receiver_session_with_lan_lane(
            transfer_id.clone(),
            conn.clone(),
            ctrl_send,
            ctrl_recv,
            sm,
            manifest,
            output_dir,
            parallel_streams,
            self.profile,
            Some(&self.identity),
            ct,
            Some(self.progress_tx.clone()),
            cancel,
        )
        .await;

        upgrade_cancel.cancel();
        watcher_handle.abort();
        if !was_cancelled_ref.is_cancelled() {
            self.active_cancellations
                .lock()
                .expect("cancellations lock poisoned")
                .remove(&transfer_id);
        }
        graceful_close(&conn).await;
        summary
    }

    /// Pushes files directly to a LAN peer (triggers an incoming approval prompt on the peer).
    pub async fn push_to_peer(
        &self,
        target_node_id: Option<NodeId>,
        target_addr: SocketAddr,
        source: Arc<ChunkSource>,
        connection_type: ConnectionType,
    ) -> Result<TransferSummary> {
        self.push_to_peer_addrs(
            target_node_id,
            &[target_addr],
            source,
            connection_type,
        )
        .await
    }

    /// Races all candidate LAN addresses of a discovered peer in parallel (Happy Eyeballs)
    /// and streams the outgoing push session over the fastest responding interface.
    pub async fn push_to_peer_addrs(
        &self,
        target_node_id: Option<NodeId>,
        target_addrs: &[SocketAddr],
        source: Arc<ChunkSource>,
        connection_type: ConnectionType,
    ) -> Result<TransferSummary> {
        let transfer_id = hex::encode(&source.manifest().session_id[..8]);
        let cancel = self.prepare_transfer_cancellation(&transfer_id);
        let result = self
            .push_indexed(
                target_node_id,
                target_addrs,
                source,
                connection_type,
                cancel,
                None,
            )
            .await;
        self.active_cancellations
            .lock()
            .expect("cancellations lock poisoned")
            .remove(&transfer_id);
        result
    }

    /// Register controls before returning to the UI, including while dialing
    /// and awaiting approval. The push uses the hosted session's own token.
    pub fn start_lan_push(
        self: &Arc<Self>,
        hosted: HostedSession,
        target: NodeId,
        addresses: Vec<SocketAddr>,
    ) -> Result<()> {
        // LAN pushes are never pulled via ticket; detach from `hosted_sessions` immediately
        // so `Arc<ChunkSource>` (open FDs / mmaps) is dropped as soon as the push completes
        // and unused pull tokens never remain registered.
        self.hosted_sessions
            .write()
            .expect("hosted_sessions lock poisoned")
            .remove(&hosted.session_token);
        let id = hosted.transfer_id;
        let direction = TransferDirection::Send;
        let pause = match self.register_stream(&id, direction) {
            Ok(pause) => pause,
            Err(err) => {
                self.active_cancellations
                    .lock()
                    .expect("cancellations lock poisoned")
                    .remove(&id);
                return Err(err);
            }
        };
        let endpoint = Arc::clone(self);
        tokio::spawn(async move {
            let _ = endpoint.conn_changed_tx.send(TransferConnectionChanged {
                transfer_id: id.clone(),
                peer_node_id: target,
                connection_type: ConnectionType::Lan,
            });
            let result = endpoint
                .push_indexed(
                    Some(target),
                    &addresses,
                    hosted.source,
                    ConnectionType::Lan,
                    hosted.cancel,
                    Some(pause),
                )
                .await;
            endpoint.finish_stream(id, direction, result);
        });
        Ok(())
    }

    async fn push_indexed(
        &self,
        target_node_id: Option<NodeId>,
        target_addrs: &[SocketAddr],
        source: Arc<ChunkSource>,
        connection_type: ConnectionType,
        cancel: CancellationToken,
        pause: Option<watch::Receiver<bool>>,
    ) -> Result<TransferSummary> {
        let transfer_id = hex::encode(&source.manifest().session_id[..8]);
        let conn = tokio::select! {
            _ = cancel.cancelled() => return Err(TransportError::Cancelled("cancelled by sender".into())),
            result = self.connect_lan_peer(target_node_id, target_addrs, false) => result?,
        };
        let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await?;
        let mut sm = HandshakeStateMachine::new(SessionRole::Sender, None);

        send_and_receive_hello(
            &mut ctrl_send,
            &mut ctrl_recv,
            &mut sm,
            self.node_id(),
            &self.device_name,
            None,
            target_node_id,
        )
        .await?;

        let ct = Arc::new(Mutex::new(connection_type));
        let summary = run_controlled_sender(
            transfer_id,
            conn.clone(),
            ctrl_send,
            ctrl_recv,
            sm,
            source,
            self.device_name.clone(),
            self.lan_lane.as_deref(),
            ct,
            Some(self.progress_tx.clone()),
            cancel,
            pause,
        )
        .await;

        graceful_close(&conn).await;
        summary
    }

    async fn connect_lan_peer(
        &self,
        target_node_id: Option<NodeId>,
        target_addrs: &[SocketAddr],
        streaming: bool,
    ) -> Result<quinn::Connection> {
        if target_addrs.is_empty() {
            return Err(TransportError::Connection(
                "LAN peer has no candidate addresses".into(),
            ));
        }
        if !streaming && target_addrs.len() == 1 {
            return self
                .connect_verified_with_timeout(
                    target_addrs[0],
                    target_node_id,
                    Duration::from_secs(15),
                )
                .await;
        }
        let client_cfg = self.identity.build_client_config_for_transfer(
            target_node_id,
            Arc::clone(&self.transport_config),
            streaming,
        )?;
        let sni = target_node_id
            .map(|id| format!("{}.veloce.local", id.to_base32()))
            .unwrap_or_else(|| "veloce.local".into());

        let won = Arc::new(AtomicBool::new(false));
        let mut racers = JoinSet::new();
        for &addr in target_addrs
            .iter()
            .filter(|addr| {
                (addr.is_ipv4() && self.magic_socket.supports_ipv4())
                    || (addr.is_ipv6() && self.magic_socket.supports_ipv6())
            })
            .take(8)
        {
            let connecting = self.endpoint.connect_with(client_cfg.clone(), addr, &sni);
            let won_flag = Arc::clone(&won);
            racers.spawn(async move {
                let conn = tokio::time::timeout(Duration::from_secs(15), connecting?)
                    .await
                    .map_err(|_| TransportError::Timeout(format!("QUIC connect to {addr}")))??;
                if won_flag.swap(true, Ordering::AcqRel) {
                    conn.close(0u32.into(), b"superseded");
                    return Err(TransportError::Cancelled(
                        "superseded by faster LAN address".into(),
                    ));
                }
                Ok::<_, TransportError>(conn)
            });
        }
        let mut last_err = None;
        while let Some(joined) = racers.join_next().await {
            match joined {
                Ok(Ok(connection)) => {
                    racers.abort_all();
                    while let Some(extra) = racers.try_join_next() {
                        if let Ok(Ok(conn)) = extra {
                            conn.close(0u32.into(), b"superseded");
                        }
                    }
                    return Ok(connection);
                }
                Ok(Err(error)) => last_err = Some(error),
                Err(error) => last_err = Some(TransportError::Connection(error.to_string())),
            }
        }
        Err(last_err
            .unwrap_or_else(|| TransportError::Connection("no reachable LAN addresses".into())))
    }

    /// Negotiates streaming over TLS. Older peers continue to negotiate the existing protocol.
    pub async fn connect_streaming_peer(
        &self,
        target_node_id: NodeId,
        target_addrs: &[SocketAddr],
    ) -> Result<Option<quinn::Connection>> {
        let connection = self
            .connect_lan_peer(Some(target_node_id), target_addrs, true)
            .await?;
        if streaming::is_streaming(&connection) {
            Ok(Some(connection))
        } else {
            connection.close(0u32.into(), b"legacy peer");
            Ok(None)
        }
    }

    pub fn start_stream(
        self: &Arc<Self>,
        connection: quinn::Connection,
        offer: StreamOffer,
        inputs: Vec<StreamInput>,
    ) -> Result<()> {
        if offer.files.len() != inputs.len() {
            return Err(TransportError::Connection(
                "stream inputs do not match the offer".into(),
            ));
        }
        let id = offer.transfer_id();
        let direction = TransferDirection::Send;
        let pause = self.register_stream(&id, direction)?;
        let cancel = self.prepare_transfer_cancellation(&id);
        let endpoint = Arc::clone(self);
        tokio::spawn(async move {
            let result = tokio::select! {
                result = streaming::send(&connection, offer, inputs, &endpoint.progress_tx, pause) => result,
                _ = connection.closed() => Err(TransportError::Connection("receiver disconnected".into())),
                _ = cancel.cancelled() => Err(TransportError::Cancelled("cancelled by user".into())),
            };
            endpoint.finish_stream(id, direction, result);
            graceful_close(&connection).await;
        });
        Ok(())
    }

    fn register_stream(
        &self,
        id: &str,
        direction: TransferDirection,
    ) -> Result<watch::Receiver<bool>> {
        let mut controls = self
            .stream_controls
            .lock()
            .expect("stream controls lock poisoned");
        if controls.contains_key(id) {
            return Err(TransportError::Connection(
                "duplicate streaming transfer".into(),
            ));
        }
        let (tx, rx) = watch::channel(false);
        controls.insert(id.to_owned(), (direction, tx));
        Ok(rx)
    }

    pub fn set_stream_paused(&self, id: &str, paused: bool) -> Option<TransferDirection> {
        let controls = self
            .stream_controls
            .lock()
            .expect("stream controls lock poisoned");
        let (direction, tx) = controls.get(id)?;
        tx.send_if_modified(|old| {
            let changed = *old != paused;
            *old = paused;
            changed
        })
        .then_some(*direction)
    }

    fn finish_stream(
        &self,
        id: String,
        direction: TransferDirection,
        result: Result<TransferSummary>,
    ) {
        self.stream_controls
            .lock()
            .expect("stream controls lock poisoned")
            .remove(&id);
        self.active_cancellations
            .lock()
            .expect("cancellations lock poisoned")
            .remove(&id);
        let outcome = match result {
            Ok(summary) => EndpointSessionOutcome::Completed {
                transfer_id: id,
                direction,
                summary,
            },
            Err(TransportError::Rejected(_)) if direction == TransferDirection::Receive => return,
            Err(error) => EndpointSessionOutcome::Failed {
                transfer_id: id,
                direction,
                error: error.to_string(),
            },
        };
        let _ = self.outcomes_tx.send(outcome);
    }

    async fn handle_streaming_connection(
        &self,
        conn: quinn::Connection,
        offers_tx: mpsc::UnboundedSender<IncomingOffer>,
    ) -> Result<()> {
        let authed_peer = peer_node_id(&conn)?;
        let (tx, mut rx) = tokio::time::timeout(Duration::from_secs(15), conn.accept_bi())
            .await
            .map_err(|_| TransportError::Timeout("waiting for a streaming offer".into()))??;
        let offer: StreamOffer = tokio::time::timeout(
            Duration::from_secs(15),
            read_frame(&mut rx, MAX_CONTROL_FRAME_SIZE),
        )
        .await
        .map_err(|_| TransportError::Timeout("reading a streaming offer".into()))??
        .ok_or_else(|| TransportError::Connection("missing streaming offer".into()))?;
        let (total_size, _) = offer.totals()?;
        let id = offer.transfer_id();
        let direction = TransferDirection::Receive;
        let pause = self.register_stream(&id, direction)?;
        let cancel = self.prepare_transfer_cancellation(&id);
        let (responder, decision) = oneshot::channel();
        let result = async {
            offers_tx.send(IncomingOffer {
                transfer_id: id.clone(),
                sender_node_id: authed_peer,
                sender_name: offer.sender_name.clone(),
                files: offer.files.clone(),
                total_size,
                connection_type: ConnectionType::Lan,
                responder,
            }).map_err(|_| TransportError::Rejected("no offer handler".into()))?;

            let decision = tokio::select! {
                decision = decision => decision.unwrap_or_else(|_| IncomingOfferDecision::Reject {
                    reason: "offer dismissed".into(),
                }),
                _ = conn.closed() => return Err(TransportError::Connection("sender disconnected".into())),
                _ = cancel.cancelled() => return Err(TransportError::Cancelled("cancelled by user".into())),
            };
            match decision {
                IncomingOfferDecision::Accept { output_dir } => {
                    streaming::receive(
                        &conn,
                        streaming::ReceiveParams {
                            sender_node_id: authed_peer,
                            offer,
                            output_dir,
                            stream: (tx, rx),
                            progress: &self.progress_tx,
                            pause,
                            cancel,
                        },
                    )
                    .await
                }
                IncomingOfferDecision::Reject { reason } => {
                    streaming::reject(&conn, tx, reason.clone()).await?;
                    Err(TransportError::Rejected(reason))
                }
            }
        }.await;
        self.finish_stream(id, direction, result);
        graceful_close(&conn).await;
        Ok(())
    }

    /// Pauses a hosted outgoing session (rejecting new pulls and stopping active data streams).
    pub fn pause_hosted_session(&self, transfer_id: &str) -> bool {
        let mut sessions = self
            .hosted_sessions
            .write()
            .expect("hosted_sessions lock poisoned");
        for hosted in sessions.values_mut() {
            if hosted.transfer_id == transfer_id {
                hosted.paused.store(true, Ordering::Release);
                hosted.cancel.cancel();
                // Install a fresh cancellation token so future resume can accept pulls cleanly.
                hosted.cancel = self.cancel.child_token();
                self.active_cancellations
                    .lock()
                    .expect("cancellations lock poisoned")
                    .insert(transfer_id.to_string(), hosted.cancel.clone());
                return true;
            }
        }
        false
    }

    /// Resumes a previously paused hosted outgoing session.
    pub fn resume_hosted_session(&self, transfer_id: &str) -> bool {
        let sessions = self
            .hosted_sessions
            .read()
            .expect("hosted_sessions lock poisoned");
        for hosted in sessions.values() {
            if hosted.transfer_id == transfer_id {
                hosted.paused.store(false, Ordering::Release);
                return true;
            }
        }
        false
    }

    /// Cancels an active outgoing, incoming, or hosted transfer by ID and revokes any matching ticket.
    pub fn cancel_transfer(&self, transfer_id: &str) -> bool {
        let mut cancelled_any = false;
        {
            let mut sessions = self
                .hosted_sessions
                .write()
                .expect("hosted_sessions lock poisoned");
            sessions.retain(|_, hosted| {
                if hosted.transfer_id == transfer_id {
                    hosted.cancel.cancel();
                    cancelled_any = true;
                    false
                } else {
                    true
                }
            });
        }
        if let Some(token) = self
            .active_cancellations
            .lock()
            .expect("cancellations lock poisoned")
            .remove(transfer_id)
        {
            token.cancel();
            cancelled_any = true;
        }
        cancelled_any
    }

    /// Stops accepting new connections and shuts down discovery, port mappings, & NAT tasks.
    pub fn shutdown(&self) {
        self.cancel.cancel();
        if let Some(lease) = self
            .port_mapping
            .lock()
            .expect("port_mapping lock poisoned")
            .take()
        {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    lease.release().await;
                });
            }
        }
        if let Some(ref lane) = self.lan_lane {
            lane.shutdown();
        }
        if let Some(ref disc) = self.discovery {
            disc.shutdown();
        }
        self.endpoint.close(0u32.into(), b"shutdown");
    }

    fn spawn_path_upgrade_watcher(
        &self,
        transfer_id: String,
        peer_node_id: NodeId,
        ct: Arc<Mutex<ConnectionType>>,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let mut rx = self.magic_socket.subscribe_path_changes();
        let tx = self.conn_changed_tx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    evt = rx.recv() => {
                        match evt {
                            Ok(change) if change.peer_node_id == peer_node_id => {
                                *ct.lock().expect("conn_type lock poisoned") = change.connection_type;
                                let _ = tx.send(TransferConnectionChanged {
                                    transfer_id: transfer_id.clone(),
                                    peer_node_id,
                                    connection_type: change.connection_type,
                                });
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                            _ => {}
                        }
                    }
                }
            }
        })
    }

    async fn connect_verified_with_timeout(
        &self,
        addr: SocketAddr,
        expected_peer: Option<NodeId>,
        timeout: Duration,
    ) -> Result<quinn::Connection> {
        let client_cfg = self
            .identity
            .build_client_config(expected_peer, Arc::clone(&self.transport_config))?;
        let server_name = expected_peer
            .map(|id| format!("{}.veloce.local", id.to_base32()))
            .unwrap_or_else(|| "veloce.local".into());
        let connecting = self
            .endpoint
            .connect_with(client_cfg, addr, &server_name)?;
        let conn = tokio::time::timeout(timeout, connecting)
            .await
            .map_err(|_| TransportError::Timeout(format!("QUIC connect to {addr}")))??;
        Ok(conn)
    }

    fn spawn_lan_liveness_loop(self: &Arc<Self>) {
        if self.discovery.is_none() {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut missed_counts: HashMap<NodeId, u8> = HashMap::new();
            let mut interval = tokio::time::interval(Duration::from_millis(750));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    _ = this.cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let Some(ref disc) = this.discovery else { break };
                        let peers = disc.list_peers();
                        missed_counts.retain(|id, _| peers.iter().any(|p| &p.node_id == id));

                        if peers.is_empty() || this.magic_socket.is_force_relay() {
                            continue;
                        }

                        let mut probes = JoinSet::new();
                        for peer in peers {
                            let nat = Arc::clone(&this.nat);
                            probes.spawn(async move {
                                let ack = nat
                                    .probe_peer_once(
                                        peer.node_id,
                                        &peer.addresses,
                                        Duration::from_millis(450),
                                    )
                                    .await;
                                (peer.node_id, ack.is_some())
                            });
                        }

                        while let Some(Ok((peer_id, alive))) = probes.join_next().await {
                            if alive {
                                missed_counts.remove(&peer_id);
                                disc.touch_peer(&peer_id);
                            } else {
                                let misses = missed_counts.entry(peer_id).or_insert(0);
                                *misses = misses.saturating_add(1);
                                let stale = disc
                                    .last_seen_elapsed(&peer_id)
                                    .map(|d| d >= Duration::from_millis(1300))
                                    .unwrap_or(true);
                                if *misses >= 2 && stale {
                                    missed_counts.remove(&peer_id);
                                    disc.evict_peer(&peer_id);
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    fn spawn_accept_loop(
        self: &Arc<Self>,
        offers_tx: mpsc::UnboundedSender<IncomingOffer>,
        parallel_streams: usize,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = this.cancel.cancelled() => break,
                    incoming = this.endpoint.accept() => {
                        let Some(connecting) = incoming else { break };
                        let node = Arc::clone(&this);
                        let offers = offers_tx.clone();
                        tokio::spawn(async move {
                            let conn = match connecting.await {
                                Ok(c) => c,
                                Err(err) => {
                                    tracing::debug!("Incoming QUIC handshake failed: {}", err);
                                    return;
                                }
                            };
                            if let Err(err) = node.handle_incoming_connection(conn, offers, parallel_streams).await {
                                tracing::debug!("Incoming session ended: {}", err);
                            }
                        });
                    }
                }
            }
        });
    }

    async fn handle_incoming_connection(
        &self,
        conn: quinn::Connection,
        offers_tx: mpsc::UnboundedSender<IncomingOffer>,
        parallel_streams: usize,
    ) -> Result<()> {
        if streaming::is_streaming(&conn) {
            return self.handle_streaming_connection(conn, offers_tx).await;
        }
        let authed_peer = peer_node_id(&conn)?;
        let (mut ctrl_send, mut ctrl_recv) = conn.accept_bi().await?;

        let first_msg: ControlMessage = read_frame(&mut ctrl_recv, MAX_CONTROL_FRAME_SIZE)
            .await?
            .ok_or_else(|| TransportError::Connection("empty control stream".into()))?;

        let (claimed_node_id, peer_name, session_token) = match &first_msg {
            ControlMessage::Hello {
                node_id,
                device_name,
                session_token,
                ..
            } => (*node_id, device_name.clone(), *session_token),
            _ => {
                return Err(TransportError::Protocol(
                    core_protocol::ProtocolError::InvalidTransition {
                        state: "Init".into(),
                        event: format!("{first_msg:?}"),
                    },
                ));
            }
        };

        if claimed_node_id != authed_peer {
            return Err(TransportError::PeerMismatch {
                expected: authed_peer.to_base32(),
                actual: claimed_node_id.to_base32(),
            });
        }

        let remote_addr = conn.remote_address();
        let conn_type = self
            .magic_socket
            .connection_type_for_addr(remote_addr)
            .unwrap_or_else(|| classify_socket_addr(remote_addr));

        if let Some(token) = session_token {
            let hosted = self
                .hosted_sessions
                .read()
                .expect("hosted_sessions lock poisoned")
                .get(&token)
                .cloned()
                .ok_or(TransportError::SessionNotFound)?;

            if hosted.paused.load(Ordering::Acquire) {
                let _ = write_frame(
                    &mut ctrl_send,
                    &ControlMessage::Cancel {
                        reason: "session paused by sender".into(),
                    },
                    MAX_CONTROL_FRAME_SIZE,
                )
                .await;
                let _ = ctrl_send.finish();
                let _ = tokio::time::timeout(Duration::from_millis(100), conn.closed()).await;
                return Err(TransportError::Cancelled("session paused by sender".into()));
            }

            let mut sm = HandshakeStateMachine::new(SessionRole::Sender, Some(token));
            sm.on_receive(first_msg)?;
            let reply_hello = ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                node_id: self.node_id(),
                device_name: self.device_name.clone(),
                session_token: Some(token),
            };
            sm.on_send(&reply_hello)?;
            write_frame(&mut ctrl_send, &reply_hello, MAX_CONTROL_FRAME_SIZE).await?;

            let _ = self.conn_changed_tx.send(TransferConnectionChanged {
                transfer_id: hosted.transfer_id.clone(),
                peer_node_id: authed_peer,
                connection_type: conn_type,
            });

            let ct = Arc::new(Mutex::new(conn_type));
            let watch_cancel = hosted.cancel.child_token();
            let watcher = self.spawn_path_upgrade_watcher(
                hosted.transfer_id.clone(),
                authed_peer,
                Arc::clone(&ct),
                watch_cancel.clone(),
            );
            let tid = hosted.transfer_id.clone();
            let is_paused_ref = Arc::clone(&hosted.paused);
            let res = run_sender_session_with_lan_lane(
                tid.clone(),
                conn.clone(),
                ctrl_send,
                ctrl_recv,
                sm,
                hosted.source,
                self.device_name.clone(),
                self.lan_lane.as_deref(),
                ct,
                Some(self.progress_tx.clone()),
                hosted.cancel,
            )
            .await;
            watch_cancel.cancel();
            watcher.abort();
            match &res {
                Ok(summary) => {
                    let _ = self.outcomes_tx.send(EndpointSessionOutcome::Completed {
                        transfer_id: tid,
                        direction: crate::transfer::TransferDirection::Send,
                        summary: summary.clone(),
                    });
                }
                Err(err) if !is_paused_ref.load(Ordering::Acquire) => {
                    let _ = self.outcomes_tx.send(EndpointSessionOutcome::Failed {
                        transfer_id: tid,
                        direction: crate::transfer::TransferDirection::Send,
                        error: err.to_string(),
                    });
                }
                Err(_) => {}
            }
            graceful_close(&conn).await;
            res?;
        } else {
            let mut sm = HandshakeStateMachine::new(SessionRole::Receiver, None);
            sm.on_receive(first_msg)?;
            let reply_hello = ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                node_id: self.node_id(),
                device_name: self.device_name.clone(),
                session_token: None,
            };
            sm.on_send(&reply_hello)?;
            write_frame(&mut ctrl_send, &reply_hello, MAX_CONTROL_FRAME_SIZE).await?;

            let offer_msg: ControlMessage = read_frame(&mut ctrl_recv, MAX_CONTROL_FRAME_SIZE)
                .await?
                .ok_or_else(|| TransportError::Connection("closed before Offer".into()))?;

            let (manifest, sender_name) = match offer_msg {
                ControlMessage::Offer {
                    manifest,
                    sender_name,
                } => {
                    sm.on_receive(ControlMessage::Offer {
                        manifest: manifest.clone(),
                        sender_name: sender_name.clone(),
                    })?;
                    (manifest, sender_name)
                }
                ControlMessage::Cancel { reason } => return Err(TransportError::Cancelled(reason)),
                other => {
                    return Err(TransportError::Protocol(
                        core_protocol::ProtocolError::InvalidTransition {
                            state: sm.state().to_string(),
                            event: format!("{other:?}"),
                        },
                    ));
                }
            };

            let transfer_id = hex::encode(&manifest.session_id[..8]);
            let (resp_tx, resp_rx) = oneshot::channel();
            let offer = IncomingOffer {
                transfer_id: transfer_id.clone(),
                sender_node_id: authed_peer,
                sender_name: if sender_name.is_empty() {
                    peer_name
                } else {
                    sender_name
                },
                files: manifest
                    .files
                    .iter()
                    .map(|entry| StreamFile {
                        relative_path: entry.relative_path.clone(),
                        size: entry.size,
                    })
                    .collect(),
                total_size: manifest.total_size,
                connection_type: conn_type,
                responder: resp_tx,
            };

            if offers_tx.send(offer).is_err() {
                let _ = write_frame(
                    &mut ctrl_send,
                    &ControlMessage::Reject {
                        reason: "receiver not accepting transfers".into(),
                    },
                    MAX_CONTROL_FRAME_SIZE,
                )
                .await;
                let _ = ctrl_send.finish();
                let _ = tokio::time::timeout(Duration::from_millis(200), conn.closed()).await;
                return Err(TransportError::Rejected("no offer handler".into()));
            }

            let decision = match resp_rx.await {
                Ok(d) => d,
                Err(_) => IncomingOfferDecision::Reject {
                    reason: "offer dismissed".into(),
                },
            };

            match decision {
                IncomingOfferDecision::Accept { output_dir } => {
                    let cancel = self.cancel.child_token();
                    self.active_cancellations
                        .lock()
                        .expect("cancellations lock poisoned")
                        .insert(transfer_id.clone(), cancel.clone());
                    let _ = self.conn_changed_tx.send(TransferConnectionChanged {
                        transfer_id: transfer_id.clone(),
                        peer_node_id: authed_peer,
                        connection_type: conn_type,
                    });
                    let ct = Arc::new(Mutex::new(conn_type));
                    let res = run_receiver_session_with_lan_lane(
                        transfer_id.clone(),
                        conn.clone(),
                        ctrl_send,
                        ctrl_recv,
                        sm,
                        manifest,
                        output_dir,
                        parallel_streams,
                        self.profile,
                        Some(&self.identity),
                        ct,
                        Some(self.progress_tx.clone()),
                        cancel,
                    )
                    .await;
                    self.active_cancellations
                        .lock()
                        .expect("cancellations lock poisoned")
                        .remove(&transfer_id);
                    match &res {
                        Ok(summary) => {
                            let _ = self.outcomes_tx.send(EndpointSessionOutcome::Completed {
                                transfer_id,
                                direction: crate::transfer::TransferDirection::Receive,
                                summary: summary.clone(),
                            });
                        }
                        Err(err) => {
                            let _ = self.outcomes_tx.send(EndpointSessionOutcome::Failed {
                                transfer_id,
                                direction: crate::transfer::TransferDirection::Receive,
                                error: err.to_string(),
                            });
                        }
                    }
                    graceful_close(&conn).await;
                    res?;
                }
                IncomingOfferDecision::Reject { reason } => {
                    let reject = ControlMessage::Reject {
                        reason: reason.clone(),
                    };
                    let _ = sm.on_send(&reject);
                    let _ = write_frame(&mut ctrl_send, &reject, MAX_CONTROL_FRAME_SIZE).await;
                    let _ = ctrl_send.finish();
                    let _ = tokio::time::timeout(Duration::from_millis(200), conn.closed()).await;
                    return Err(TransportError::Rejected(reason));
                }
            }
        }

        Ok(())
    }
}

/// Waits until mDNS discovery reports `target_peer` back on the local network.
/// Resolves never if discovery is disabled or closed, allowing `tokio::select!` to fall back to backoff.
async fn wait_for_peer_rediscovery(
    disc_rx: &mut Option<broadcast::Receiver<DiscoveryEvent>>,
    target_peer: NodeId,
) {
    let Some(rx) = disc_rx.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        match rx.recv().await {
            Ok(DiscoveryEvent::PeerDiscovered(peer)) if peer.node_id == target_peer => return,
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => {
                std::future::pending::<()>().await;
                return;
            }
        }
    }
}

/// Classifies a direct socket address as `Lan` (private/loopback/link-local) or `DirectP2p` (public WAN / mesh VPN).
pub fn classify_socket_addr(addr: SocketAddr) -> ConnectionType {
    match addr.ip() {
        IpAddr::V4(v4) => {
            if v4.is_private() || v4.is_loopback() || v4.is_link_local() {
                ConnectionType::Lan
            } else {
                ConnectionType::DirectP2p
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                if v4.is_private() || v4.is_loopback() || v4.is_link_local() {
                    return ConnectionType::Lan;
                }
                return ConnectionType::DirectP2p;
            }
            if v6.is_loopback() || ((v6.segments()[0] & 0xfe00) == 0xfc00) {
                ConnectionType::Lan
            } else {
                ConnectionType::DirectP2p
            }
        }
    }
}

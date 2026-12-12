use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use core_protocol::{ConnectionType, NodeId, SessionTicket, TransferProfile};
use core_storage::ChunkSource;
use core_transport::{
    DiscoveryEvent, EndpointOptions, EndpointSessionOutcome, IncomingOfferDecision, LocalPeer,
    StreamFile, StreamInput, StreamOffer, TransferDirection, TransportError, VeloceEndpoint,
    WebDropEvent, WebDropInfo, WebDropSendItem, WebDropServer, WebDropSource, STREAM_CHUNK_SIZE,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum FfiError {
    #[error("engine not initialized")]
    NotInitialized,

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("protocol error: {0}")]
    Protocol(#[from] core_protocol::ProtocolError),

    #[error("storage error: {0}")]
    Storage(#[from] core_storage::StorageError),

    #[error("transport error: {0}")]
    Transport(#[from] core_transport::TransportError),

    #[error("transfer offer '{0}' not found or already resolved")]
    OfferNotFound(String),
}

pub type Result<T> = std::result::Result<T, FfiError>;

/// Engine initialization configuration passed across the FFI boundary.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineConfigDto {
    pub device_name: String,
    pub bind_addr: Option<String>,
    pub enable_mdns: Option<bool>,
    pub parallel_streams: Option<u32>,
    /// Relay endpoints specified as `host:port` DNS names or `ip:port` socket addresses.
    pub relay_addrs: Option<Vec<String>>,
    /// Runtime memory & concurrency profile (`Desktop` vs `Mobile`).
    #[serde(default)]
    pub profile: Option<TransferProfile>,
    /// Optional platform-discovered LAN IP addresses (e.g., Android API 30+ Wi-Fi IP).
    #[serde(default)]
    pub override_lan_addrs: Option<Vec<String>>,
    pub force_relay: Option<bool>,
    /// Optional path to persist this device's Ed25519 identity key across restarts.
    #[serde(default)]
    pub identity_key_path: Option<String>,
}

/// Static information about the local Veloce node.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeInfoDto {
    pub node_id: String,
    pub short_id: String,
    pub device_name: String,
    pub listen_addr: String,
    pub listen_port: u16,
}

/// Serializable descriptor of a nearby LAN peer discovered via mDNS.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerDto {
    pub node_id: String,
    pub short_id: String,
    pub device_name: String,
    pub addresses: Vec<String>,
    pub port: u16,
}

impl From<LocalPeer> for PeerDto {
    fn from(peer: LocalPeer) -> Self {
        Self {
            node_id: peer.node_id.to_base32(),
            short_id: peer.node_id.short_id(),
            device_name: peer.device_name,
            addresses: peer.addresses.into_iter().map(|a| a.to_string()).collect(),
            port: peer.port,
        }
    }
}

/// File entry summary exposed to the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSummaryDto {
    pub relative_path: String,
    pub size: u64,
}

/// Response returned immediately when starting a send session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSessionResultDto {
    pub transfer_id: String,
    pub ticket_code: String,
    pub qr_uri: String,
    pub total_size: u64,
    pub total_chunks: u32,
    pub chunk_size: u32,
    pub file_count: u32,
    pub files: Vec<FileSummaryDto>,
}

/// Decoded preview of a Global Session Ticket before initiating download.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TicketPreviewDto {
    pub transfer_id: String,
    pub sender_node_id: String,
    pub sender_short_id: String,
    pub total_size: u64,
    pub file_count: u32,
    pub direct_addrs: Vec<String>,
    pub relay_hints: Vec<String>,
    pub merkle_root_hex: String,
}

/// Response returned when initiating a receive/join session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinSessionResultDto {
    pub transfer_id: String,
    pub total_size: u64,
    pub file_count: u32,
}

/// Metadata describing an active Browser Web Drop HTTP session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDropInfoDto {
    pub session_id: String,
    pub mode: String,
    pub url: String,
    pub alternate_urls: Vec<String>,
    pub port: u16,
    pub pin: Option<String>,
    pub file_count: u32,
    pub total_size: u64,
    pub files: Vec<FileSummaryDto>,
}

impl From<WebDropInfo> for WebDropInfoDto {
    fn from(info: WebDropInfo) -> Self {
        Self {
            session_id: info.session_id,
            mode: info.mode.as_str().to_string(),
            url: info.url,
            alternate_urls: info.alternate_urls,
            port: info.port,
            pin: info.pin,
            file_count: info.file_count,
            total_size: info.total_size,
            files: info
                .files
                .into_iter()
                .map(|f| FileSummaryDto {
                    relative_path: f.relative_path,
                    size: f.size,
                })
                .collect(),
        }
    }
}

/// Tagged union of all asynchronous events streamed from Rust to the decoupled frontend UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum EngineEvent {
    #[serde(rename_all = "camelCase")]
    TransferProgress {
        transfer_id: String,
        direction: String,
        bytes_transferred: u64,
        total_bytes: u64,
        chunks_verified: u32,
        total_chunks: u32,
        speed_bytes_per_sec: f64,
        eta_seconds: f64,
        elapsed_ms: u64,
        connection_type: String,
    },
    #[serde(rename_all = "camelCase")]
    PeerDiscovered {
        peer: PeerDto,
    },
    #[serde(rename_all = "camelCase")]
    PeerLost {
        node_id: String,
    },
    #[serde(rename_all = "camelCase")]
    IncomingOffer {
        transfer_id: String,
        sender_node_id: String,
        sender_short_id: String,
        sender_name: String,
        file_count: u32,
        total_size: u64,
        files: Vec<FileSummaryDto>,
        connection_type: String,
    },
    #[serde(rename_all = "camelCase")]
    ConnectionTypeChanged {
        transfer_id: String,
        peer_node_id: String,
        connection_type: String,
    },
    #[serde(rename_all = "camelCase")]
    TransferPaused {
        transfer_id: String,
        direction: String,
    },
    #[serde(rename_all = "camelCase")]
    TransferResumed {
        transfer_id: String,
        direction: String,
    },
    #[serde(rename_all = "camelCase")]
    TransferCompleted {
        transfer_id: String,
        direction: String,
        total_bytes: u64,
        total_chunks: u32,
        elapsed_ms: u64,
        average_speed_bytes_per_sec: f64,
        output_paths: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    TransferFailed {
        transfer_id: String,
        direction: String,
        error: String,
    },
}

#[derive(Debug, Clone)]
struct ManagedTransfer {
    direction: String,
    ticket_code: Option<String>,
    output_dir: Option<PathBuf>,
    parallel_streams: usize,
    hosted: bool,
    paused: bool,
    /// Set only after a transient network interruption so mDNS rediscovery of the sender
    /// automatically resumes missing chunks without overriding explicit user Pause/Cancel.
    auto_resume_peer: Option<NodeId>,
}

/// Core FFI engine orchestrating `VeloceEndpoint`, pending incoming LAN offers,
/// resumable pause/resume state, non-blocking background transfer tasks, and a unified event stream.
pub struct VeloceEngine {
    endpoint: Arc<VeloceEndpoint>,
    profile: TransferProfile,
    pending_offers: Arc<Mutex<HashMap<String, oneshot::Sender<IncomingOfferDecision>>>>,
    managed_transfers: Arc<Mutex<HashMap<String, ManagedTransfer>>>,
    web_drop: Mutex<Option<WebDropServer>>,
    events_tx: broadcast::Sender<EngineEvent>,
    parallel_streams: usize,
    cancel: CancellationToken,
}

impl VeloceEngine {
    /// Try the negotiated LAN streaming mode without reading source file contents.
    pub async fn try_start_streaming(
        &self,
        target_peer_node_id: &str,
        files: Vec<StreamFile>,
        inputs: Vec<StreamInput>,
    ) -> Result<Option<StartSessionResultDto>> {
        let target = NodeId::parse(target_peer_node_id)?;
        let peer = self
            .endpoint
            .local_peers()
            .into_iter()
            .find(|peer| peer.node_id == target)
            .ok_or_else(|| {
                FfiError::InvalidArgument("Nearby device is no longer available".into())
            })?;
        let offer = StreamOffer::new(self.endpoint.device_name().to_owned(), files)?;
        let (total_size, total_chunks) = offer.totals()?;
        let Some(connection) = self
            .endpoint
            .connect_streaming_peer(target, &peer.addresses)
            .await?
        else {
            return Ok(None);
        };
        let result = StartSessionResultDto {
            transfer_id: offer.transfer_id(),
            ticket_code: String::new(),
            qr_uri: String::new(),
            total_size,
            total_chunks,
            chunk_size: STREAM_CHUNK_SIZE,
            file_count: offer.files.len() as u32,
            files: offer
                .files
                .iter()
                .map(|file| FileSummaryDto {
                    relative_path: file.relative_path.clone(),
                    size: file.size,
                })
                .collect(),
        };
        self.endpoint.start_stream(connection, offer, inputs)?;
        Ok(Some(result))
    }

    /// Initializes the underlying QUIC BBR endpoint, mDNS discovery, NAT/relay coordinator,
    /// and background event aggregation tasks.
    pub async fn init(config: EngineConfigDto) -> Result<Arc<Self>> {
        let profile = config.profile.unwrap_or(TransferProfile::Desktop);
        let bind_addr = match config.bind_addr {
            Some(ref s) if !s.trim().is_empty() => s
                .parse::<SocketAddr>()
                .map_err(|e| FfiError::InvalidArgument(format!("invalid bind_addr '{s}': {e}")))?,
            // Prefer dual-stack [::]:0 (IPv6 + IPv4 on one port; MagicUdpSocket falls back to 0.0.0.0:0).
            _ => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };

        let mut relay_hosts = Vec::new();
        if let Some(relays) = config.relay_addrs {
            for r in relays {
                let trimmed = r.trim();
                if !trimmed.is_empty() && !relay_hosts.iter().any(|h| h == trimmed) {
                    relay_hosts.push(trimmed.to_string());
                }
            }
        }
        // Optional build-time default relay (set via `VELOCE_DEFAULT_RELAY` env var at compile time)
        // when no user relay is configured; empty by default for zero-cost standalone builds.
        if relay_hosts.is_empty() {
            if let Some(default_relays) = option_env!("VELOCE_DEFAULT_RELAY") {
                for r in default_relays.split(',') {
                    let trimmed = r.trim();
                    if !trimmed.is_empty() && !relay_hosts.iter().any(|h| h == trimmed) {
                        relay_hosts.push(trimmed.to_string());
                    }
                }
            }
        }

        let mut override_lan_addrs = Vec::new();
        if let Some(overrides) = config.override_lan_addrs {
            for raw in overrides {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(ip) = trimmed.parse::<IpAddr>() {
                    if !override_lan_addrs.contains(&ip) {
                        override_lan_addrs.push(ip);
                    }
                }
            }
        }

        let parallel_streams = config
            .parallel_streams
            .map(|n| (n as usize).clamp(1, 32))
            .unwrap_or_else(|| profile.default_parallel_streams());

        let identity_key_path = config
            .identity_key_path
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);

        let opts = EndpointOptions {
            bind_addr,
            device_name: if config.device_name.trim().is_empty() {
                "Veloce Device".into()
            } else {
                config.device_name
            },
            enable_mdns: config.enable_mdns.unwrap_or(true),
            parallel_streams,
            relay_addrs: Vec::new(),
            relay_hosts,
            profile,
            override_lan_addrs,
            force_relay: config.force_relay.unwrap_or(false),
            identity_key_path,
        };

        let (endpoint, mut channels) = VeloceEndpoint::bind(opts).await?;
        let (events_tx, _) = broadcast::channel(512);
        let pending_offers: Arc<Mutex<HashMap<String, oneshot::Sender<IncomingOfferDecision>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let cancel = CancellationToken::new();

        // Forward real-time transfer progress snapshots.
        let tx_prog = events_tx.clone();
        let cancel_prog = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_prog.cancelled() => break,
                    item = channels.progress_rx.recv() => {
                        let Some(p) = item else { break };
                        let _ = tx_prog.send(EngineEvent::TransferProgress {
                            transfer_id: p.transfer_id,
                            direction: direction_str(p.direction).into(),
                            bytes_transferred: p.bytes_transferred,
                            total_bytes: p.total_bytes,
                            chunks_verified: p.chunks_verified,
                            total_chunks: p.total_chunks,
                            speed_bytes_per_sec: p.speed_bytes_per_sec,
                            eta_seconds: p.eta_seconds,
                            elapsed_ms: p.elapsed_ms,
                            connection_type: p.connection_type.as_str().into(),
                        });
                    }
                }
            }
        });

        // Forward incoming LAN transfer offers and store their approval channels.
        let tx_offers = events_tx.clone();
        let pending_bg = Arc::clone(&pending_offers);
        let cancel_offers = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_offers.cancelled() => break,
                    item = channels.incoming_offers.recv() => {
                        let Some(offer) = item else { break };
                        let files = offer
                            .files
                            .iter()
                            .map(|f| FileSummaryDto {
                                relative_path: f.relative_path.clone(),
                                size: f.size,
                            })
                            .collect();
                        let tid = offer.transfer_id.clone();
                        pending_bg
                            .lock()
                            .expect("pending_offers lock poisoned")
                            .insert(tid.clone(), offer.responder);
                        let _ = tx_offers.send(EngineEvent::IncomingOffer {
                            transfer_id: tid,
                            sender_node_id: offer.sender_node_id.to_base32(),
                            sender_short_id: offer.sender_node_id.short_id(),
                            sender_name: offer.sender_name,
                            file_count: offer.files.len() as u32,
                            total_size: offer.total_size,
                            files,
                            connection_type: offer.connection_type.as_str().into(),
                        });
                    }
                }
            }
        });

        // Forward session completion/failure outcomes for hosted global sends & incoming LAN receives.
        let tx_outcomes = events_tx.clone();
        let pending_outcomes = Arc::clone(&pending_offers);
        let cancel_outcomes = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_outcomes.cancelled() => break,
                    item = channels.outcomes_rx.recv() => {
                        let Some(outcome) = item else { break };
                        match outcome {
                            EndpointSessionOutcome::Completed { transfer_id, direction, summary } => {
                                let _ = tx_outcomes.send(EngineEvent::TransferCompleted {
                                    transfer_id,
                                    direction: direction_str(direction).into(),
                                    total_bytes: summary.total_bytes,
                                    total_chunks: summary.total_chunks,
                                    elapsed_ms: summary.data_elapsed_ms,
                                    average_speed_bytes_per_sec: summary.steady_state_speed_bytes_per_sec,
                                    output_paths: summary
                                        .finalized_paths
                                        .into_iter()
                                        .map(|p| p.display().to_string())
                                        .collect(),
                                });
                            }
                            EndpointSessionOutcome::Failed { transfer_id, direction, error } => {
                                pending_outcomes.lock().expect("pending_offers lock poisoned").remove(&transfer_id);
                                let _ = tx_outcomes.send(EngineEvent::TransferFailed {
                                    transfer_id,
                                    direction: direction_str(direction).into(),
                                    error,
                                });
                            }
                        }
                    }
                }
            }
        });

        // Forward ConnectionTypeChanged events (LAN / Direct-P2P / Relayed).
        let tx_conn = events_tx.clone();
        let cancel_conn = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_conn.cancelled() => break,
                    evt = channels.conn_changed_rx.recv() => {
                        match evt {
                            Ok(c) => {
                                let _ = tx_conn.send(EngineEvent::ConnectionTypeChanged {
                                    transfer_id: c.transfer_id,
                                    peer_node_id: c.peer_node_id.to_base32(),
                                    connection_type: c.connection_type.as_str().into(),
                                });
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                        }
                    }
                }
            }
        });

        let managed_transfers: Arc<Mutex<HashMap<String, ManagedTransfer>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Forward mDNS peer discovery events and automatically resume network-interrupted receives
        // the moment their sender reappears on the LAN.
        if let Some(mut disc_rx) = endpoint.subscribe_discovery() {
            let tx_disc = events_tx.clone();
            let cancel_disc = cancel.clone();
            let ep_disc = Arc::clone(&endpoint);
            let managed_disc = Arc::clone(&managed_transfers);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel_disc.cancelled() => break,
                        evt = disc_rx.recv() => {
                            match evt {
                                Ok(DiscoveryEvent::PeerDiscovered(peer)) => {
                                    let peer_id = peer.node_id;
                                    let _ = tx_disc.send(EngineEvent::PeerDiscovered {
                                        peer: PeerDto::from(peer),
                                    });
                                    let to_resume: Vec<(String, ManagedTransfer)> = {
                                        let mut map = managed_disc
                                            .lock()
                                            .expect("managed_transfers lock poisoned");
                                        let mut ready = Vec::new();
                                        for (tid, entry) in map.iter_mut() {
                                            if entry.paused
                                                && !entry.hosted
                                                && entry.auto_resume_peer == Some(peer_id)
                                            {
                                                entry.paused = false;
                                                entry.auto_resume_peer = None;
                                                ready.push((tid.clone(), entry.clone()));
                                            }
                                        }
                                        ready
                                    };
                                    for (tid, plan) in to_resume {
                                        if let (Some(ticket_code), Some(out_dir)) =
                                            (plan.ticket_code, plan.output_dir)
                                        {
                                            if let Ok(ticket) = SessionTicket::decode(&ticket_code) {
                                                let _ = tx_disc.send(EngineEvent::TransferResumed {
                                                    transfer_id: tid.clone(),
                                                    direction: plan.direction.clone(),
                                                });
                                                let cancel_tok =
                                                    ep_disc.prepare_transfer_cancellation(&tid);
                                                spawn_join_task_parts(
                                                    Arc::clone(&ep_disc),
                                                    tx_disc.clone(),
                                                    Arc::clone(&managed_disc),
                                                    tid,
                                                    ticket,
                                                    out_dir,
                                                    plan.parallel_streams,
                                                    cancel_tok,
                                                );
                                            }
                                        }
                                    }
                                }
                                Ok(DiscoveryEvent::PeerLost(node_id)) => {
                                    let _ = tx_disc.send(EngineEvent::PeerLost {
                                        node_id: node_id.to_base32(),
                                    });
                                }
                                Err(broadcast::error::RecvError::Closed) => break,
                                Err(broadcast::error::RecvError::Lagged(_)) => {}
                            }
                        }
                    }
                }
            });
        }

        Ok(Arc::new(Self {
            endpoint,
            profile,
            pending_offers,
            managed_transfers,
            web_drop: Mutex::new(None),
            events_tx,
            parallel_streams,
            cancel,
        }))
    }

    pub fn node_info(&self) -> NodeInfoDto {
        let addr = self.endpoint.listen_addr();
        let id = self.endpoint.node_id();
        NodeInfoDto {
            node_id: id.to_base32(),
            short_id: id.short_id(),
            device_name: self.endpoint.device_name().to_string(),
            listen_addr: addr.to_string(),
            listen_port: addr.port(),
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<EngineEvent> {
        self.events_tx.subscribe()
    }

    pub fn list_local_peers(&self) -> Vec<PeerDto> {
        self.endpoint
            .local_peers()
            .into_iter()
            .map(PeerDto::from)
            .collect()
    }

    /// Parses and validates a `veloce1...` ticket string for UI preview without connecting.
    pub fn parse_ticket(ticket_code: &str) -> Result<TicketPreviewDto> {
        let ticket = SessionTicket::decode(ticket_code)?;
        Ok(TicketPreviewDto {
            transfer_id: hex::encode(&ticket.merkle_root[..8]),
            sender_node_id: ticket.node_id.to_base32(),
            sender_short_id: ticket.node_id.short_id(),
            total_size: ticket.total_size,
            file_count: ticket.file_count,
            direct_addrs: ticket
                .direct_addrs
                .into_iter()
                .map(|a| a.to_string())
                .collect(),
            relay_hints: ticket.relay_hints,
            merkle_root_hex: hex::encode(ticket.merkle_root),
        })
    }

    /// Indexes files/folders with BLAKE3 Merkle chunking, hosts a global ticket session,
    /// and optionally initiates an immediate LAN push if `target_peer_node_id` is supplied.
    pub async fn start_session(
        &self,
        paths: Vec<String>,
        target_peer_node_id: Option<String>,
        relay_hints: Vec<String>,
    ) -> Result<StartSessionResultDto> {
        if paths.is_empty() {
            return Err(FfiError::InvalidArgument(
                "at least one file or directory path is required".into(),
            ));
        }

        let path_bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        let source =
            ChunkSource::from_paths_for_profile_async(path_bufs, self.profile, None).await?;
        let manifest = source.manifest();

        let listen = self.endpoint.listen_addr();
        let extra_addrs = if listen.ip().is_unspecified() {
            Vec::new()
        } else {
            vec![listen]
        };
        // Direct LAN peer pushes skip external relay DNS / STUN discovery round-trips completely
        // so the incoming offer appears on the target LAN device with zero network setup delay.
        let is_lan_push = target_peer_node_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let allow_public_stun = listen.ip().is_unspecified() && !is_lan_push;

        let hosted = if is_lan_push {
            self.endpoint
                .host_session(Arc::clone(&source), extra_addrs, relay_hints)?
        } else {
            self.endpoint
                .host_session_async(
                    Arc::clone(&source),
                    extra_addrs,
                    relay_hints,
                    allow_public_stun,
                )
                .await?
        };

        let result = StartSessionResultDto {
            transfer_id: hosted.transfer_id.clone(),
            ticket_code: hosted.ticket_code.clone(),
            qr_uri: format!("veloce://{}", hosted.ticket_code),
            total_size: manifest.total_size,
            total_chunks: manifest.total_chunks,
            chunk_size: manifest.chunk_size,
            file_count: manifest.files.len() as u32,
            files: manifest
                .files
                .iter()
                .map(|f| FileSummaryDto {
                    relative_path: f.relative_path.clone(),
                    size: f.size,
                })
                .collect(),
        };

        self.managed_transfers
            .lock()
            .expect("managed_transfers lock poisoned")
            .insert(
                result.transfer_id.clone(),
                ManagedTransfer {
                    direction: "send".into(),
                    ticket_code: Some(result.ticket_code.clone()),
                    output_dir: None,
                    parallel_streams: self.parallel_streams,
                    hosted: true,
                    paused: false,
                    auto_resume_peer: None,
                },
            );

        // If caller picked a specific LAN peer, push directly in a non-blocking background task.
        if let Some(peer_id_str) = target_peer_node_id {
            let trimmed = peer_id_str.trim();
            if !trimmed.is_empty() {
                let target_id = NodeId::parse(trimmed)?;
                let target_peer = self
                    .endpoint
                    .local_peers()
                    .into_iter()
                    .find(|p| p.node_id == target_id)
                    .ok_or_else(|| {
                        FfiError::InvalidArgument(format!("LAN peer '{trimmed}' not discovered"))
                    })?;
                if target_peer.addresses.is_empty() {
                    return Err(FfiError::InvalidArgument(
                        "LAN peer has no reachable address".into(),
                    ));
                }
                let target_addrs = target_peer.addresses;

                let ep = Arc::clone(&self.endpoint);
                let tx = self.events_tx.clone();
                let tid = result.transfer_id.clone();
                let src = Arc::clone(&source);

                tokio::spawn(async move {
                    let _ = tx.send(EngineEvent::ConnectionTypeChanged {
                        transfer_id: tid.clone(),
                        peer_node_id: target_id.to_base32(),
                        connection_type: ConnectionType::Lan.as_str().into(),
                    });
                    match ep
                        .push_to_peer_addrs(Some(target_id), &target_addrs, src, ConnectionType::Lan)
                        .await
                    {
                        Ok(summary) => {
                            let _ = tx.send(EngineEvent::TransferCompleted {
                                transfer_id: tid,
                                direction: "send".into(),
                                total_bytes: summary.total_bytes,
                                total_chunks: summary.total_chunks,
                                elapsed_ms: summary.data_elapsed_ms,
                                average_speed_bytes_per_sec: summary.steady_state_speed_bytes_per_sec,
                                output_paths: Vec::new(),
                            });
                        }
                        Err(err) => {
                            let _ = tx.send(EngineEvent::TransferFailed {
                                transfer_id: tid,
                                direction: "send".into(),
                                error: err.to_string(),
                            });
                        }
                    }
                });
            }
        }

        Ok(result)
    }

    /// Joins a global session using a `veloce1...` ticket string and downloads all chunks
    /// in the background while streaming live progress & connection-type events.
    pub async fn join_session(
        &self,
        ticket_code: String,
        output_dir: String,
        parallel_streams: Option<u32>,
    ) -> Result<JoinSessionResultDto> {
        let ticket = SessionTicket::decode(&ticket_code)?;
        let out_dir = PathBuf::from(output_dir.trim());
        if out_dir.as_os_str().is_empty() {
            return Err(FfiError::InvalidArgument(
                "output_dir must not be empty".into(),
            ));
        }

        let transfer_id = hex::encode(&ticket.merkle_root[..8]);
        let total_size = ticket.total_size;
        let file_count = ticket.file_count;
        let streams = parallel_streams
            .map(|n| (n as usize).clamp(1, 32))
            .unwrap_or(self.parallel_streams);

        self.managed_transfers
            .lock()
            .expect("managed_transfers lock poisoned")
            .insert(
                transfer_id.clone(),
                ManagedTransfer {
                    direction: "receive".into(),
                    ticket_code: Some(ticket_code),
                    output_dir: Some(out_dir.clone()),
                    parallel_streams: streams,
                    hosted: false,
                    paused: false,
                    auto_resume_peer: None,
                },
            );

        let cancel = self.endpoint.prepare_transfer_cancellation(&transfer_id);
        self.spawn_join_task(transfer_id.clone(), ticket, out_dir, streams, cancel);

        Ok(JoinSessionResultDto {
            transfer_id,
            total_size,
            file_count,
        })
    }

    fn spawn_join_task(
        &self,
        transfer_id: String,
        ticket: SessionTicket,
        out_dir: PathBuf,
        streams: usize,
        cancel: CancellationToken,
    ) {
        spawn_join_task_parts(
            Arc::clone(&self.endpoint),
            self.events_tx.clone(),
            Arc::clone(&self.managed_transfers),
            transfer_id,
            ticket,
            out_dir,
            streams,
            cancel,
        );
    }

    /// Pauses an active transfer while preserving verified chunks in `.veloce-resume-*.state`
    /// so `resume_transfer` continues from the exact missing chunks without re-transferring data.
    pub fn pause_transfer(&self, transfer_id: &str) -> bool {
        if let Some(direction) = self.endpoint.set_stream_paused(transfer_id, true) {
            let _ = self.events_tx.send(EngineEvent::TransferPaused {
                transfer_id: transfer_id.to_owned(),
                direction: direction_str(direction).into(),
            });
            return true;
        }
        let (direction, hosted) = {
            let mut map = self
                .managed_transfers
                .lock()
                .expect("managed_transfers lock poisoned");
            let Some(entry) = map.get_mut(transfer_id) else {
                return false;
            };
            if entry.paused {
                return false;
            }
            entry.paused = true;
            entry.auto_resume_peer = None;
            (entry.direction.clone(), entry.hosted)
        };

        if hosted {
            self.endpoint.pause_hosted_session(transfer_id);
        } else {
            self.endpoint.cancel_transfer(transfer_id);
        }

        let _ = self.events_tx.send(EngineEvent::TransferPaused {
            transfer_id: transfer_id.to_string(),
            direction,
        });
        true
    }

    /// Resumes a previously paused transfer using its saved `.veloce-resume-*.state` bitfield.
    pub async fn resume_transfer(&self, transfer_id: &str) -> Result<bool> {
        if let Some(direction) = self.endpoint.set_stream_paused(transfer_id, false) {
            let _ = self.events_tx.send(EngineEvent::TransferResumed {
                transfer_id: transfer_id.to_owned(),
                direction: direction_str(direction).into(),
            });
            return Ok(true);
        }
        let resume_plan = {
            let mut map = self
                .managed_transfers
                .lock()
                .expect("managed_transfers lock poisoned");
            let Some(entry) = map.get_mut(transfer_id) else {
                return Ok(false);
            };
            if !entry.paused {
                return Ok(false);
            }
            entry.paused = false;
            entry.auto_resume_peer = None;
            entry.clone()
        };

        let _ = self.events_tx.send(EngineEvent::TransferResumed {
            transfer_id: transfer_id.to_string(),
            direction: resume_plan.direction.clone(),
        });

        if resume_plan.hosted {
            self.endpoint.resume_hosted_session(transfer_id);
            return Ok(true);
        }

        if let (Some(ticket_code), Some(out_dir)) = (resume_plan.ticket_code, resume_plan.output_dir)
        {
            let ticket = SessionTicket::decode(&ticket_code)?;
            let cancel = self.endpoint.prepare_transfer_cancellation(transfer_id);
            self.spawn_join_task(
                transfer_id.to_string(),
                ticket,
                out_dir,
                resume_plan.parallel_streams,
                cancel,
            );
            return Ok(true);
        }

        Ok(false)
    }

    /// Approves a pending incoming LAN transfer offer and starts writing verified chunks to `output_dir`.
    pub fn accept_incoming_transfer(&self, transfer_id: &str, output_dir: String) -> Result<()> {
        let responder = self
            .pending_offers
            .lock()
            .expect("pending_offers lock poisoned")
            .remove(transfer_id)
            .ok_or_else(|| FfiError::OfferNotFound(transfer_id.to_string()))?;
        responder.send(IncomingOfferDecision::Accept {
            output_dir: PathBuf::from(output_dir),
        }).map_err(|_| FfiError::OfferNotFound(transfer_id.to_owned()))
    }

    /// Rejects a pending incoming LAN transfer offer.
    pub fn reject_incoming_transfer(&self, transfer_id: &str, reason: Option<String>) -> Result<()> {
        let responder = self
            .pending_offers
            .lock()
            .expect("pending_offers lock poisoned")
            .remove(transfer_id)
            .ok_or_else(|| FfiError::OfferNotFound(transfer_id.to_string()))?;
        let _ = responder.send(IncomingOfferDecision::Reject {
            reason: reason.unwrap_or_else(|| "declined by user".into()),
        });
        Ok(())
    }

    /// Cancels an active or paused transfer by ID.
    pub fn cancel_transfer(&self, transfer_id: &str) -> bool {
        let was_managed = self
            .managed_transfers
            .lock()
            .expect("managed_transfers lock poisoned")
            .remove(transfer_id)
            .is_some();
        if let Some(responder) = self
            .pending_offers
            .lock()
            .expect("pending_offers lock poisoned")
            .remove(transfer_id)
        {
            let _ = responder.send(IncomingOfferDecision::Reject {
                reason: "cancelled by user".into(),
            });
            return true;
        }
        self.endpoint.cancel_transfer(transfer_id) || was_managed
    }

    /// Starts an ephemeral local Browser Web Drop **Send** server serving the given file/folder
    /// paths and/or text note over LAN HTTP with optional PIN protection.
    pub async fn start_web_send(
        &self,
        paths: Vec<String>,
        text: Option<String>,
        pin: Option<String>,
    ) -> Result<WebDropInfoDto> {
        let items: Vec<WebDropSendItem> = paths
            .into_iter()
            .filter(|p| !p.trim().is_empty())
            .map(|p| {
                let pb = PathBuf::from(&p);
                let name = pb
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string();
                WebDropSendItem {
                    name,
                    source: WebDropSource::Path(pb),
                }
            })
            .collect();
        self.start_web_send_items(items, text, pin).await
    }

    /// Starts a Browser Web Drop **Send** server from pre-resolved items (supporting both
    /// filesystem paths and zero-copy open file descriptors on Android).
    pub async fn start_web_send_items(
        &self,
        items: Vec<WebDropSendItem>,
        text: Option<String>,
        pin: Option<String>,
    ) -> Result<WebDropInfoDto> {
        let (wd_tx, wd_rx) = mpsc::unbounded_channel();
        let server = WebDropServer::start_send(
            self.endpoint.device_name().to_string(),
            items,
            text,
            pin,
            self.endpoint.override_lan_addrs(),
            wd_tx,
        )
        .await?;
        let dto = WebDropInfoDto::from(server.info().clone());
        spawn_web_drop_event_forwarder(wd_rx, self.events_tx.clone(), self.cancel.clone());
        let previous = self
            .web_drop
            .lock()
            .expect("web_drop lock poisoned")
            .replace(server);
        if let Some(prev) = previous {
            prev.stop();
        }
        Ok(dto)
    }

    /// Starts an ephemeral local Browser Web Drop **Receive** server saving uploaded files and
    /// text clips into `output_dir`.
    pub async fn start_web_receive(
        &self,
        output_dir: String,
        pin: Option<String>,
    ) -> Result<WebDropInfoDto> {
        let trimmed = output_dir.trim();
        if trimmed.is_empty() {
            return Err(FfiError::InvalidArgument(
                "output_dir must not be empty".into(),
            ));
        }
        let (wd_tx, wd_rx) = mpsc::unbounded_channel();
        let server = WebDropServer::start_receive(
            self.endpoint.device_name().to_string(),
            PathBuf::from(trimmed),
            pin,
            self.endpoint.override_lan_addrs(),
            wd_tx,
        )
        .await?;
        let dto = WebDropInfoDto::from(server.info().clone());
        spawn_web_drop_event_forwarder(wd_rx, self.events_tx.clone(), self.cancel.clone());
        let previous = self
            .web_drop
            .lock()
            .expect("web_drop lock poisoned")
            .replace(server);
        if let Some(prev) = previous {
            prev.stop();
        }
        Ok(dto)
    }

    /// Stops any active Browser Web Drop HTTP server.
    pub fn stop_web_drop(&self) -> bool {
        let existing = self
            .web_drop
            .lock()
            .expect("web_drop lock poisoned")
            .take();
        if let Some(server) = existing {
            server.stop();
            true
        } else {
            false
        }
    }

    /// Cleanly shuts down the endpoint and all background tasks.
    pub fn shutdown(&self) {
        self.stop_web_drop();
        self.cancel.cancel();
        self.endpoint.shutdown();
    }
}

fn spawn_web_drop_event_forwarder(
    mut rx: mpsc::UnboundedReceiver<WebDropEvent>,
    tx: broadcast::Sender<EngineEvent>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                item = rx.recv() => {
                    let Some(evt) = item else { break };
                    match evt {
                        WebDropEvent::Progress(p) => {
                            let _ = tx.send(EngineEvent::TransferProgress {
                                transfer_id: p.transfer_id,
                                direction: direction_str(p.direction).into(),
                                bytes_transferred: p.bytes_transferred,
                                total_bytes: p.total_bytes,
                                chunks_verified: p.chunks_verified,
                                total_chunks: p.total_chunks,
                                speed_bytes_per_sec: p.speed_bytes_per_sec,
                                eta_seconds: p.eta_seconds,
                                elapsed_ms: p.elapsed_ms,
                                connection_type: p.connection_type.as_str().into(),
                            });
                        }
                        WebDropEvent::Completed {
                            transfer_id,
                            direction,
                            summary,
                        } => {
                            let _ = tx.send(EngineEvent::TransferCompleted {
                                transfer_id,
                                direction: direction_str(direction).into(),
                                total_bytes: summary.total_bytes,
                                total_chunks: summary.total_chunks,
                                elapsed_ms: summary.data_elapsed_ms,
                                average_speed_bytes_per_sec: summary.steady_state_speed_bytes_per_sec,
                                output_paths: summary
                                    .finalized_paths
                                    .into_iter()
                                    .map(|p| p.display().to_string())
                                    .collect(),
                            });
                        }
                        WebDropEvent::Failed {
                            transfer_id,
                            direction,
                            error,
                        } => {
                            let _ = tx.send(EngineEvent::TransferFailed {
                                transfer_id,
                                direction: direction_str(direction).into(),
                                error,
                            });
                        }
                    }
                }
            }
        }
    });
}

fn is_transient_network_error(err: &TransportError) -> bool {
    matches!(
        err,
        TransportError::Connection(_)
            | TransportError::Timeout(_)
            | TransportError::Connect(_)
            | TransportError::Write(_)
            | TransportError::Read(_)
            | TransportError::Io(_)
            | TransportError::NatTraversal(_)
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_join_task_parts(
    ep: Arc<VeloceEndpoint>,
    tx: broadcast::Sender<EngineEvent>,
    managed: Arc<Mutex<HashMap<String, ManagedTransfer>>>,
    tid: String,
    ticket: SessionTicket,
    out_dir: PathBuf,
    streams: usize,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        match ep
            .join_session_with_cancel(&ticket, out_dir, Some(streams), cancel)
            .await
        {
            Ok(summary) => {
                managed
                    .lock()
                    .expect("managed_transfers lock poisoned")
                    .remove(&tid);
                let _ = tx.send(EngineEvent::TransferCompleted {
                    transfer_id: tid,
                    direction: "receive".into(),
                    total_bytes: summary.total_bytes,
                    total_chunks: summary.total_chunks,
                    elapsed_ms: summary.data_elapsed_ms,
                    average_speed_bytes_per_sec: summary.steady_state_speed_bytes_per_sec,
                    output_paths: summary
                        .finalized_paths
                        .into_iter()
                        .map(|p| p.display().to_string())
                        .collect(),
                });
            }
            Err(err) => {
                // If the transfer was explicitly paused, suppress TransferFailed so the UI
                // keeps the paused state & .veloce-resume-*.state intact for later resume.
                let is_paused = managed
                    .lock()
                    .expect("managed_transfers lock poisoned")
                    .get(&tid)
                    .is_some_and(|m| m.paused);
                if !is_paused {
                    let retryable = is_transient_network_error(&err);
                    // Mark paused/retryable so both automatic network-reconnect recovery and
                    // manual one-tap Retry resume from `.veloce-resume-*.state` cleanly.
                    if let Some(entry) = managed
                        .lock()
                        .expect("managed_transfers lock poisoned")
                        .get_mut(&tid)
                    {
                        entry.paused = true;
                        entry.auto_resume_peer = retryable.then_some(ticket.node_id);
                    }
                    let _ = tx.send(EngineEvent::TransferFailed {
                        transfer_id: tid,
                        direction: "receive".into(),
                        error: err.to_string(),
                    });
                }
            }
        }
    });
}

fn direction_str(d: TransferDirection) -> &'static str {
    match d {
        TransferDirection::Send => "send",
        TransferDirection::Receive => "receive",
    }
}

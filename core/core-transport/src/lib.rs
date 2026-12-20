pub mod discovery;
pub mod endpoint;
pub mod error;
pub mod identity;
pub mod lan_lane;
pub mod magic_socket;
pub mod nat;
pub mod port_map;
mod streaming;
pub mod transfer;
pub mod web_drop;

pub use discovery::{
    classify_interface_priority, local_addrs_with_options, local_lan_addrs,
    local_lan_addrs_with_overrides, local_ticket_addrs_with_overrides, DiscoveryEvent,
    LanDiscovery, LocalPeer, MDNS_SERVICE_TYPE,
};
pub use endpoint::{
    classify_socket_addr, EndpointChannels, EndpointOptions, EndpointSessionOutcome, HostedSession,
    IncomingOffer, IncomingOfferDecision, TransferConnectionChanged, VeloceEndpoint,
};
pub use error::{Result, TransportError};
pub use identity::{
    build_bbr_transport_config, build_bbr_transport_config_for_profile, extract_node_id_from_cert,
    peer_node_id, PeerIdentity,
};
pub use magic_socket::{MagicUdpSocket, PathChangeEvent};
pub use nat::{NatConnectPlan, NatCoordinator};
pub use port_map::{try_map_udp_port, PortMapProtocol, PortMappingLease};
pub use streaming::{StreamFile, StreamInput, StreamOffer, STREAM_CHUNK_SIZE};
pub use transfer::{
    run_receiver_session, run_receiver_session_with_profile, run_sender_session, TransferConfig,
    TransferDirection, TransferProgress, TransferSummary, DEFAULT_PARALLEL_STREAMS,
};
pub use web_drop::{
    WebDropEvent, WebDropFileEntry, WebDropInfo, WebDropMode, WebDropSendItem, WebDropServer,
    WebDropSource,
};

#[cfg(test)]
mod tests {
    use super::*;
    use core_protocol::{ConnectionType, SessionTicket};
    use core_storage::{ChunkAssembler, ChunkSource};
    use std::fs;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::Ordering;
    use tempfile::tempdir;
    use veloce_relay::RelayServer;

    fn loopback_opts(name: &str) -> EndpointOptions {
        EndpointOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            device_name: name.into(),
            enable_mdns: false,
            parallel_streams: 8,
            ..Default::default()
        }
    }

    #[test]
    fn ed25519_identity_and_cert_extraction() {
        let id = PeerIdentity::generate().unwrap();
        let extracted = extract_node_id_from_cert(&id.cert_der()).unwrap();
        assert_eq!(extracted, id.node_id());
    }

    #[tokio::test]
    async fn quic_bbr_multi_stream_ticket_pull_and_resume() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();

        let bundle = src_dir.path().join("media");
        fs::create_dir_all(&bundle).unwrap();
        let payload_a: Vec<u8> = (0..1_200_000u32).map(|i| ((i * 31) % 251) as u8).collect();
        let payload_b: Vec<u8> = (0..350_000u32).map(|i| ((i * 17) % 241) as u8).collect();
        fs::write(bundle.join("clip.bin"), &payload_a).unwrap();
        fs::write(bundle.join("notes.bin"), &payload_b).unwrap();

        let source = ChunkSource::from_paths_async(vec![bundle], Some(64 * 1024))
            .await
            .unwrap();

        let (sender, _sender_ch) = VeloceEndpoint::bind(loopback_opts("Sender")).await.unwrap();
        let (receiver, mut receiver_ch) = VeloceEndpoint::bind(loopback_opts("Receiver"))
            .await
            .unwrap();

        // Pre-seed half of the chunks to exercise instant resume over QUIC.
        {
            let pre_assembler =
                ChunkAssembler::open(dst_dir.path(), source.manifest().clone()).unwrap();
            for idx in (0..source.manifest().total_chunks).step_by(2) {
                let chunk = source.read_chunk(idx).unwrap();
                pre_assembler
                    .write_verified_chunk(chunk.chunk_index, &chunk.data, &chunk.proof)
                    .unwrap();
            }
            pre_assembler.persist_state().unwrap();
        }

        let hosted = sender
            .host_session(source.clone(), vec![sender.listen_addr()], vec![])
            .unwrap();
        let decoded_ticket = SessionTicket::decode(&hosted.ticket_code).unwrap();

        let summary = receiver
            .pull_session_direct(
                &decoded_ticket,
                sender.listen_addr(),
                dst_dir.path().to_path_buf(),
                8,
                ConnectionType::Lan,
            )
            .await
            .unwrap();

        assert_eq!(summary.total_chunks, source.manifest().total_chunks);
        assert_eq!(summary.finalized_paths.len(), 2);

        let mut saw_progress = false;
        while let Ok(p) = receiver_ch.progress_rx.try_recv() {
            if p.chunks_verified == p.total_chunks {
                saw_progress = true;
            }
        }
        assert!(saw_progress);

        assert_eq!(
            fs::read(dst_dir.path().join("media/clip.bin")).unwrap(),
            payload_a
        );
        assert_eq!(
            fs::read(dst_dir.path().join("media/notes.bin")).unwrap(),
            payload_b
        );

        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn indexed_lan_push_pauses_before_approval_and_resumes_without_reoffering() {
        use std::time::Duration;
        use tokio::time::timeout;

        let src = tempdir().unwrap();
        let dst = tempdir().unwrap();
        let path = src.path().join("paused.bin");
        let payload = vec![0x57; 4 * 1024 * 1024];
        fs::write(&path, &payload).unwrap();
        let source = ChunkSource::from_paths_async(vec![path], Some(64 * 1024))
            .await
            .unwrap();
        let source_weak = std::sync::Arc::downgrade(&source);
        let (sender, mut tx) = VeloceEndpoint::bind(loopback_opts("Sender")).await.unwrap();
        let (receiver, mut rx) = VeloceEndpoint::bind(loopback_opts("Receiver"))
            .await
            .unwrap();
        let hosted = sender.host_session(source, vec![], vec![]).unwrap();
        let id = hosted.transfer_id.clone();
        sender
            .start_lan_push(hosted, receiver.node_id(), vec![receiver.listen_addr()])
            .unwrap();
        assert_eq!(
            sender.set_stream_paused(&id, true),
            Some(TransferDirection::Send)
        );
        let offer = timeout(Duration::from_secs(5), rx.incoming_offers.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(offer.transfer_id, id);
        offer
            .responder
            .send(IncomingOfferDecision::Accept {
                output_dir: dst.path().to_owned(),
            })
            .unwrap();
        assert!(timeout(Duration::from_millis(250), tx.progress_rx.recv())
            .await
            .is_err());
        assert!(!dst.path().join("paused.bin").exists());
        assert_eq!(
            sender.set_stream_paused(&id, false),
            Some(TransferDirection::Send)
        );
        // Pause again after data starts, allowing already queued chunks to drain.
        let first = timeout(Duration::from_secs(5), tx.progress_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.bytes_transferred < first.total_bytes);
        assert_eq!(
            sender.set_stream_paused(&id, true),
            Some(TransferDirection::Send)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        while tx.progress_rx.try_recv().is_ok() {}
        assert!(timeout(Duration::from_millis(100), tx.progress_rx.recv())
            .await
            .is_err());
        assert!(tx.outcomes_rx.try_recv().is_err());
        assert_eq!(
            sender.set_stream_paused(&id, false),
            Some(TransferDirection::Send)
        );
        let outcome = timeout(Duration::from_secs(10), tx.outcomes_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, EndpointSessionOutcome::Completed { transfer_id, .. } if transfer_id == id)
        );
        assert_eq!(fs::read(dst.path().join("paused.bin")).unwrap(), payload);
        assert_eq!(sender.set_stream_paused(&id, true), None);
        // Ensure `start_lan_push` did not leak `ChunkSource` or leave a pullable session behind.
        for _ in 0..25 {
            if source_weak.upgrade().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            source_weak.upgrade().is_none(),
            "ChunkSource remained retained after LAN push completed"
        );
        assert!(!sender.cancel_transfer(&id));
        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn quic_lan_push_approval_and_rejection_flows() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();

        let file_path = src_dir.path().join("hello.dat");
        let data: Vec<u8> = (0..400_000u32).map(|i| (i % 256) as u8).collect();
        fs::write(&file_path, &data).unwrap();
        let source = ChunkSource::from_paths_async(vec![file_path], Some(64 * 1024))
            .await
            .unwrap();

        let (sender, _s_ch) = VeloceEndpoint::bind(loopback_opts("Laptop")).await.unwrap();
        let (receiver, mut r_ch) = VeloceEndpoint::bind(loopback_opts("Desktop")).await.unwrap();

        let reject_task = tokio::spawn(async move {
            let offer = r_ch.incoming_offers.recv().await.unwrap();
            assert_eq!(offer.sender_name, "Laptop");
            let _ = offer.responder.send(IncomingOfferDecision::Reject {
                reason: "busy".into(),
            });
            r_ch
        });

        let err = sender
            .push_to_peer(
                Some(receiver.node_id()),
                receiver.listen_addr(),
                source.clone(),
                ConnectionType::Lan,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Rejected(_)));

        let mut r_ch = reject_task.await.unwrap();

        let out_path = dst_dir.path().to_path_buf();
        let accept_task = tokio::spawn(async move {
            let offer = r_ch.incoming_offers.recv().await.unwrap();
            let _ = offer.responder.send(IncomingOfferDecision::Accept {
                output_dir: out_path,
            });
        });

        let summary = sender
            .push_to_peer(
                Some(receiver.node_id()),
                receiver.listen_addr(),
                source.clone(),
                ConnectionType::Lan,
            )
            .await
            .unwrap();
        accept_task.await.unwrap();

        assert_eq!(summary.total_bytes, data.len() as u64);
        assert_eq!(fs::read(dst_dir.path().join("hello.dat")).unwrap(), data);

        sender.shutdown();
        receiver.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lan_stream_delivers_first_chunk_before_the_source_reaches_eof() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        use tokio::time::timeout;

        let output = tempdir().unwrap();
        let (sender, mut send_events) = VeloceEndpoint::bind(loopback_opts("Phone")).await.unwrap();
        let (receiver, mut receive_events) =
            VeloceEndpoint::bind(loopback_opts("Laptop")).await.unwrap();
        let connection = sender
            .connect_streaming_peer(receiver.node_id(), &[receiver.listen_addr()])
            .await
            .unwrap()
            .expect("both peers support streaming");
        let (reader, writer) = UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        let mut writer = tokio::net::UnixStream::from_std(writer).unwrap();
        let first = vec![0xa5; STREAM_CHUNK_SIZE as usize];
        let last = b"final bytes";
        let total = (first.len() + last.len()) as u64;
        let offer = StreamOffer::new(
            "Phone".into(),
            vec![StreamFile {
                relative_path: "large.bin".into(),
                size: total,
            }],
        )
        .unwrap();
        let id = offer.transfer_id();
        sender
            .start_stream(
                connection,
                offer,
                vec![StreamInput {
                    file: fs::File::from(OwnedFd::from(reader)),
                    offset: 0,
                    verify_eof: true,
                }],
            )
            .unwrap();

        let incoming = timeout(
            Duration::from_secs(5),
            receive_events.incoming_offers.recv(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(incoming.total_size, total);
        assert_eq!(incoming.files[0].relative_path, "large.bin");
        incoming
            .responder
            .send(IncomingOfferDecision::Accept {
                output_dir: output.path().to_path_buf(),
            })
            .unwrap();

        writer.write_all(&first).await.unwrap();
        let progress = timeout(Duration::from_secs(5), receive_events.progress_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(progress.bytes_transferred, first.len() as u64);
        assert!(!output.path().join("large.bin").exists());

        writer.write_all(last).await.unwrap();
        drop(writer);
        let outcome = timeout(Duration::from_secs(5), send_events.outcomes_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, EndpointSessionOutcome::Completed {
            transfer_id, summary, ..
        } if transfer_id == id && summary.total_bytes == total));
        let received = fs::read(output.path().join("large.bin")).unwrap();
        assert_eq!(received, [first.as_slice(), last].concat());
        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn lan_stream_v2_resumes_from_partial_checkpoint_and_detects_modifications() {
        use std::time::Duration;
        use tokio::time::timeout;

        let src_dir = tempdir().unwrap();
        let output = tempdir().unwrap();
        let src_path = src_dir.path().join("movie.bin");
        let chunk_len = STREAM_CHUNK_SIZE as usize;
        let mut payload = vec![0u8; chunk_len * 2 + 123_456];
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte = ((i.wrapping_mul(37)) % 251) as u8;
        }
        fs::write(&src_path, &payload).unwrap();

        let (sender, mut send_events) = VeloceEndpoint::bind(loopback_opts("Phone")).await.unwrap();
        let (receiver, mut receive_events) =
            VeloceEndpoint::bind(loopback_opts("Laptop")).await.unwrap();

        // 1. Seed a valid partial checkpoint (1 verified chunk) on the receiver, simulating
        //    an interrupted previous streaming session from this sender.
        {
            let mut key_hasher = blake3::Hasher::new();
            key_hasher.update(b"veloce-stream-resume-v2");
            key_hasher.update(sender.node_id().as_bytes());
            key_hasher.update(&("movie.bin".len() as u64).to_le_bytes());
            key_hasher.update(b"movie.bin");
            key_hasher.update(&(payload.len() as u64).to_le_bytes());
            let key = hex::encode(&key_hasher.finalize().as_bytes()[..8]);

            fs::write(
                output.path().join(format!(".veloce-stream-{key}.part")),
                &payload[..chunk_len],
            )
            .unwrap();
            let chunk0_hash = blake3::hash(&payload[..chunk_len]);
            let mut chain_hasher = blake3::Hasher::new();
            chain_hasher.update(b"veloce-stream-chain-v2");
            chain_hasher.update(&[0u8; 32]);
            chain_hasher.update(chunk0_hash.as_bytes());
            let chain = *chain_hasher.finalize().as_bytes();

            let mut state_buf = [0u8; 40];
            state_buf[..4].copy_from_slice(b"VLS2");
            state_buf[4..8].copy_from_slice(&1u32.to_le_bytes());
            state_buf[8..40].copy_from_slice(&chain);
            fs::write(
                output.path().join(format!(".veloce-stream-{key}.state")),
                state_buf,
            )
            .unwrap();
        }

        // 2. Stream the same file: must verify prefix chain and skip chunk 0 automatically.
        let conn = sender
            .connect_streaming_peer(receiver.node_id(), &[receiver.listen_addr()])
            .await
            .unwrap()
            .expect("streaming v2 supported");
        let offer = StreamOffer::new(
            "Phone".into(),
            vec![StreamFile {
                relative_path: "movie.bin".into(),
                size: payload.len() as u64,
            }],
        )
        .unwrap();
        let id = offer.transfer_id();
        sender
            .start_stream(
                conn,
                offer,
                vec![StreamInput {
                    file: fs::File::open(&src_path).unwrap(),
                    offset: 0,
                    verify_eof: true,
                }],
            )
            .unwrap();

        let incoming = timeout(Duration::from_secs(5), receive_events.incoming_offers.recv())
            .await
            .unwrap()
            .unwrap();
        incoming
            .responder
            .send(IncomingOfferDecision::Accept {
                output_dir: output.path().to_path_buf(),
            })
            .unwrap();

        let first_progress = timeout(Duration::from_secs(5), send_events.progress_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_progress.chunks_verified, 1);
        assert_eq!(first_progress.speed_bytes_per_sec, 0.0);

        let outcome = timeout(Duration::from_secs(5), send_events.outcomes_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, EndpointSessionOutcome::Completed {
            transfer_id, summary, ..
        } if transfer_id == id && summary.total_bytes == payload.len() as u64));
        assert_eq!(fs::read(output.path().join("movie.bin")).unwrap(), payload);

        // 3. Re-sending when `movie.bin` already exists publishes as `movie (1).bin` without clobbering,
        //    and if chunk 0 differs from a stale checkpoint, the hash mismatch restarts cleanly from 0.
        payload[0] ^= 0xFF;
        fs::write(&src_path, &payload).unwrap();
        let conn2 = sender
            .connect_streaming_peer(receiver.node_id(), &[receiver.listen_addr()])
            .await
            .unwrap()
            .expect("streaming v2 supported");
        let offer2 = StreamOffer::new(
            "Phone".into(),
            vec![StreamFile {
                relative_path: "movie.bin".into(),
                size: payload.len() as u64,
            }],
        )
        .unwrap();
        sender
            .start_stream(
                conn2,
                offer2,
                vec![StreamInput {
                    file: fs::File::open(&src_path).unwrap(),
                    offset: 0,
                    verify_eof: true,
                }],
            )
            .unwrap();
        let incoming2 = timeout(Duration::from_secs(5), receive_events.incoming_offers.recv())
            .await
            .unwrap()
            .unwrap();
        incoming2
            .responder
            .send(IncomingOfferDecision::Accept {
                output_dir: output.path().to_path_buf(),
            })
            .unwrap();
        let outcome2 = timeout(Duration::from_secs(5), send_events.outcomes_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome2, EndpointSessionOutcome::Completed { .. }));
        assert_eq!(
            fs::read(output.path().join("movie (1).bin")).unwrap(),
            payload
        );

        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn lan_stream_aborts_when_source_exceeds_reported_size() {
        use std::time::Duration;
        use tokio::time::timeout;

        let src_dir = tempdir().unwrap();
        let output = tempdir().unwrap();
        let src_path = src_dir.path().join("underreported.bin");
        fs::write(&src_path, vec![0x42u8; 4096]).unwrap();

        let (sender, mut send_events) = VeloceEndpoint::bind(loopback_opts("Phone")).await.unwrap();
        let (receiver, mut receive_events) =
            VeloceEndpoint::bind(loopback_opts("Laptop")).await.unwrap();
        let conn = sender
            .connect_streaming_peer(receiver.node_id(), &[receiver.listen_addr()])
            .await
            .unwrap()
            .expect("streaming supported");
        let offer = StreamOffer::new(
            "Phone".into(),
            vec![StreamFile {
                relative_path: "underreported.bin".into(),
                size: 1024, // Under-reported by 3072 bytes!
            }],
        )
        .unwrap();
        sender
            .start_stream(
                conn,
                offer,
                vec![StreamInput {
                    file: fs::File::open(&src_path).unwrap(),
                    offset: 0,
                    verify_eof: true,
                }],
            )
            .unwrap();

        let incoming = timeout(Duration::from_secs(5), receive_events.incoming_offers.recv())
            .await
            .unwrap()
            .unwrap();
        incoming
            .responder
            .send(IncomingOfferDecision::Accept {
                output_dir: output.path().to_path_buf(),
            })
            .unwrap();

        let outcome = timeout(Duration::from_secs(5), send_events.outcomes_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, EndpointSessionOutcome::Failed { .. }));
        assert!(!output.path().join("underreported.bin").exists());

        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn mtls_rejects_wrong_expected_node_id() {
        let (server, _s_ch) = VeloceEndpoint::bind(loopback_opts("Server")).await.unwrap();
        let (client, _c_ch) = VeloceEndpoint::bind(loopback_opts("Client")).await.unwrap();
        let bogus_id = core_protocol::NodeId::from_bytes([0xFF; 32]);

        let src_dir = tempdir().unwrap();
        let f = src_dir.path().join("x.bin");
        fs::write(&f, b"secret").unwrap();
        let source = ChunkSource::from_paths_async(vec![f], None).await.unwrap();

        let err = client
            .push_to_peer(
                Some(bogus_id),
                server.listen_addr(),
                source,
                ConnectionType::Lan,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Connection(_)));

        server.shutdown();
        client.shutdown();
    }

    #[tokio::test]
    async fn global_session_udp_hole_punching_to_direct_p2p() {
        let relay = RelayServer::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let relay_addr = relay.local_addr();

        let mut s_opts = loopback_opts("GlobalSender");
        s_opts.relay_addrs = vec![relay_addr];
        let mut r_opts = loopback_opts("GlobalReceiver");
        r_opts.relay_addrs = vec![relay_addr];

        let (sender, _s_ch) = VeloceEndpoint::bind(s_opts).await.unwrap();
        let (receiver, mut r_ch) = VeloceEndpoint::bind(r_opts).await.unwrap();

        // STUN discovery succeeds against relay.
        let discovered = sender.nat().discover_public_addr(relay_addr).await.unwrap();
        assert_eq!(discovered, sender.listen_addr());

        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let data: Vec<u8> = (0..500_000u32).map(|i| ((i * 19) % 253) as u8).collect();
        let file_path = src_dir.path().join("global_punch.bin");
        fs::write(&file_path, &data).unwrap();
        let source = ChunkSource::from_paths_async(vec![file_path], Some(64 * 1024))
            .await
            .unwrap();

        // Build a ticket with NO direct_addrs so join_session MUST discover & UDP hole-punch via relay!
        let hosted = sender
            .host_session(source.clone(), vec![], vec![relay_addr.to_string()])
            .unwrap();
        let mut ticket = SessionTicket::decode(&hosted.ticket_code).unwrap();
        ticket.direct_addrs.clear();

        let summary = receiver
            .join_session(&ticket, dst_dir.path().to_path_buf(), Some(6))
            .await
            .unwrap();

        assert_eq!(summary.total_bytes, data.len() as u64);
        assert_eq!(
            fs::read(dst_dir.path().join("global_punch.bin")).unwrap(),
            data
        );

        // Verify Direct-P2P path was established via hole-punching (0 relayed data packets!).
        let conn_evt = r_ch.conn_changed_rx.try_recv().unwrap();
        assert_eq!(conn_evt.connection_type, ConnectionType::DirectP2p);
        assert_eq!(relay.stats().forwarded_packets.load(Ordering::Relaxed), 0);

        sender.shutdown();
        receiver.shutdown();
        relay.shutdown();
    }

    #[tokio::test]
    async fn global_session_encrypted_relay_fallback_and_live_upgrade() {
        let relay = RelayServer::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let relay_addr = relay.local_addr();

        // Force both endpoints through the blind encrypted relay initially (simulating symmetric NATs).
        let mut s_opts = loopback_opts("SymmetricSender");
        s_opts.relay_addrs = vec![relay_addr];
        s_opts.force_relay = true;

        let mut r_opts = loopback_opts("SymmetricReceiver");
        r_opts.relay_addrs = vec![relay_addr];
        r_opts.force_relay = true;

        let (sender, _s_ch) = VeloceEndpoint::bind(s_opts).await.unwrap();
        let (receiver, mut r_ch) = VeloceEndpoint::bind(r_opts).await.unwrap();

        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let data: Vec<u8> = (0..600_000u32).map(|i| ((i * 7) % 251) as u8).collect();
        let file_path = src_dir.path().join("relayed_e2ee.bin");
        fs::write(&file_path, &data).unwrap();
        let source = ChunkSource::from_paths_async(vec![file_path], Some(64 * 1024))
            .await
            .unwrap();

        let hosted = sender
            .host_session(source.clone(), vec![], vec![relay_addr.to_string()])
            .unwrap();
        let mut ticket = SessionTicket::decode(&hosted.ticket_code).unwrap();
        ticket.direct_addrs.clear();

        let summary = receiver
            .join_session(&ticket, dst_dir.path().to_path_buf(), Some(4))
            .await
            .unwrap();

        assert_eq!(summary.total_bytes, data.len() as u64);
        assert_eq!(
            fs::read(dst_dir.path().join("relayed_e2ee.bin")).unwrap(),
            data
        );

        // Verify relay forwarded encrypted QUIC packets and reported ConnectionType::Relayed!
        let conn_evt = r_ch.conn_changed_rx.try_recv().unwrap();
        assert_eq!(conn_evt.connection_type, ConnectionType::Relayed);
        assert!(relay.stats().forwarded_packets.load(Ordering::Relaxed) > 0);

        // Now verify live upgrade from Relayed -> DirectP2p when direct UDP opens up!
        sender.set_force_relay(false);
        receiver.set_force_relay(false);
        let mut path_rx = receiver.subscribe_path_changes();
        let punched = receiver
            .nat()
            .attempt_hole_punch(
                sender.node_id(),
                &[sender.listen_addr()],
                std::time::Duration::from_secs(2),
            )
            .await;
        assert_eq!(punched, Some(sender.listen_addr()));
        let change = path_rx.try_recv().unwrap();
        assert_eq!(change.connection_type, ConnectionType::DirectP2p);

        sender.shutdown();
        receiver.shutdown();
        relay.shutdown();
    }

    #[test]
    fn lan_interface_classifier_filters_virtual_bridges_and_ranks_physical_nics() {
        let lan_v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 25));
        let docker_v4 = IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1));
        let link_local_v4 = IpAddr::V4(Ipv4Addr::new(169, 254, 12, 3));
        let vpn_v4 = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 5));
        let lo_v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let ll_v6: IpAddr = "fe80::1".parse().unwrap();
        let ula_v6: IpAddr = "fd00::42".parse().unwrap();

        assert_eq!(classify_interface_priority("enp3s0", lan_v4), Some(0));
        assert_eq!(classify_interface_priority("wlan0", lan_v4), Some(0));
        assert_eq!(classify_interface_priority("en0", ula_v6), Some(2));
        assert_eq!(classify_interface_priority("tailscale0", vpn_v4), Some(3));
        assert_eq!(classify_interface_priority("wg0", vpn_v4), Some(3));
        assert_eq!(classify_interface_priority("tun0", vpn_v4), Some(3));

        // Excluded interfaces & non-routable addresses.
        assert_eq!(classify_interface_priority("docker0", docker_v4), None);
        assert_eq!(classify_interface_priority("br-a1b2c3d4", docker_v4), None);
        assert_eq!(classify_interface_priority("veth12345", docker_v4), None);
        assert_eq!(classify_interface_priority("virbr0", lan_v4), None);
        assert_eq!(classify_interface_priority("vmnet8", lan_v4), None);
        assert_eq!(classify_interface_priority("vboxnet0", lan_v4), None);
        assert_eq!(classify_interface_priority("lo", lo_v4), None);
        assert_eq!(classify_interface_priority("eth0", link_local_v4), None);
        assert_eq!(classify_interface_priority("eth0", ll_v6), None);
    }

    #[tokio::test]
    async fn magic_socket_survives_malformed_udp_bombardment_without_panic() {
        use core_protocol::{NodeId, SignalingMessage, SIGNALING_MAGIC};
        use quinn::udp::RecvMeta;
        use quinn::AsyncUdpSocket;
        use std::io::IoSliceMut;
        use std::task::{Context, Poll};

        let local_id = NodeId([0x55; 32]);
        let (magic, mut sig_rx) = MagicUdpSocket::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            local_id,
        )
        .await
        .unwrap();
        let target_addr = magic.local_addr().unwrap();

        // Verify socket2 buffer tuning succeeded without failing bind.
        let (rcv, snd) = magic.configured_buffer_sizes();
        assert!(rcv > 0 && snd > 0);

        let attacker = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

        // 1. Send adversarial/malformed packets covering every demux branch.
        let oversized_relay = SignalingMessage::RelayForward {
            src_node_id: NodeId([0x99; 32]),
            dst_node_id: local_id,
            payload: vec![0xC0; 3000], // exceeds MAX_RELAY_FORWARD_PAYLOAD (2048)
        }
        .encode_datagram()
        .unwrap();
        let bad_packets: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x1B],
            SIGNALING_MAGIC.to_vec(),
            [SIGNALING_MAGIC.as_slice(), &[0xFF; 64]].concat(),
            [SIGNALING_MAGIC.as_slice(), &[9, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F]].concat(),
            oversized_relay,
        ];
        for pkt in bad_packets {
            let _ = attacker.send_to(&pkt, target_addr).await;
        }

        // 2. Follow up with a valid signaling STUN packet and a valid raw QUIC-like packet.
        let valid_stun = SignalingMessage::StunRequest { tx_id: 777 }
            .encode_datagram()
            .unwrap();
        attacker.send_to(&valid_stun, target_addr).await.unwrap();

        let valid_quic_like = vec![0xC0, 0x00, 0x00, 0x01, 0xAA, 0xBB, 0xCC, 0xDD];
        attacker
            .send_to(&valid_quic_like, target_addr)
            .await
            .unwrap();

        // Give loopback UDP a brief moment to queue all packets.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // Drain poll_recv until the valid QUIC-like packet surfaces (accounting for recvmmsg batching),
        // confirming empty, malformed `0x1BVLC`, and oversized RelayForward packets are dropped safely.
        let mut received_packets: Vec<Vec<u8>> = Vec::new();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(2));
        tokio::pin!(deadline);

        while !received_packets.iter().any(|p| p == &valid_quic_like) {
            let mut b0 = vec![0u8; 2048];
            let mut b1 = vec![0u8; 2048];
            let mut slices = [IoSliceMut::new(&mut b0), IoSliceMut::new(&mut b1)];
            let mut meta = [RecvMeta::default(); 2];

            let count = tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for valid QUIC packet after malformed bombardment"),
                res = std::future::poll_fn(|cx: &mut Context<'_>| {
                    match magic.poll_recv(cx, &mut slices, &mut meta) {
                        Poll::Ready(res) => Poll::Ready(res),
                        Poll::Pending => Poll::Pending,
                    }
                }) => res.unwrap(),
            };
            for (i, item) in meta.iter().enumerate().take(count) {
                let len = item.len;
                let data = if i == 0 {
                    b0[..len].to_vec()
                } else {
                    b1[..len].to_vec()
                };
                received_packets.push(data);
            }
        }

        // Neither empty nor any `0x1BVLC` malformed/oversized packet may leak to QUIC.
        assert!(received_packets.iter().all(|p| !p.is_empty() && !SignalingMessage::is_signaling_datagram(p)));
        assert!(received_packets.contains(&valid_quic_like));

        // The valid STUN signaling packet must also have been cleanly demultiplexed.
        let (_from, msg) = tokio::time::timeout(std::time::Duration::from_secs(1), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg, SignalingMessage::StunRequest { tx_id: 777 });
    }

    #[tokio::test]
    async fn mobile_profile_gso_fallback_dns_relay_and_lan_overrides() {
        use core_protocol::TransferProfile;

        let relay = RelayServer::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let dns_relay = format!("localhost:{}", relay.local_addr().port());

        let override_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 55, 77));
        let lan_addrs = local_lan_addrs_with_overrides(5555, &[override_ip]);
        assert_eq!(lan_addrs.first().copied(), Some(SocketAddr::new(override_ip, 5555)));

        let mut s_opts = EndpointOptions {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            device_name: "AndroidSender".into(),
            enable_mdns: false,
            parallel_streams: TransferProfile::Mobile.default_parallel_streams(),
            relay_hosts: vec![dns_relay.clone()],
            profile: TransferProfile::Mobile,
            override_lan_addrs: vec![override_ip],
            force_relay: true,
            ..Default::default()
        };
        let mut r_opts = s_opts.clone();
        r_opts.device_name = "IosReceiver".into();
        s_opts.override_lan_addrs.clear();

        let (sender, _s_ch) = VeloceEndpoint::bind(s_opts).await.unwrap();
        let (receiver, _r_ch) = VeloceEndpoint::bind(r_opts).await.unwrap();

        // Simulate Android/iOS kernel rejecting GSO at runtime.
        sender.magic_socket().force_disable_gso();
        receiver.magic_socket().force_disable_gso();
        assert!(!sender.magic_socket().is_gso_enabled());

        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let payload: Vec<u8> = (0..250_000u32).map(|i| ((i * 13) % 251) as u8).collect();
        let file = src_dir.path().join("photo.bin");
        fs::write(&file, &payload).unwrap();

        let source = ChunkSource::from_paths_for_profile_async(
            vec![file],
            TransferProfile::Mobile,
            Some(64 * 1024),
        )
        .await
        .unwrap();
        assert!(!source.has_active_mmaps());

        let hosted = sender.host_session(source, vec![], vec![]).unwrap();
        // Ticket must preserve DNS `localhost:<port>` relay hint.
        assert!(hosted.ticket.relay_hints.contains(&dns_relay));

        let mut ticket = hosted.ticket.clone();
        ticket.direct_addrs.clear();
        let summary = receiver
            .join_session(&ticket, dst_dir.path().to_path_buf(), None)
            .await
            .unwrap();
        assert_eq!(summary.total_bytes, payload.len() as u64);
        assert_eq!(fs::read(dst_dir.path().join("photo.bin")).unwrap(), payload);

        sender.shutdown();
        receiver.shutdown();
        relay.shutdown();
    }

    #[tokio::test]
    async fn dual_stack_ipv4_and_ipv6_transfers_on_single_socket() {
        let mut s_opts = EndpointOptions {
            device_name: "DualStackSender".into(),
            enable_mdns: false,
            parallel_streams: 4,
            ..Default::default()
        };
        let mut r_opts = s_opts.clone();
        r_opts.device_name = "DualStackReceiver".into();
        // Default bind_addr is [::]:0 (dual-stack IPv6 + IPv4 with 0.0.0.0:0 fallback).
        s_opts.override_lan_addrs.clear();

        let (sender, _s_ch) = VeloceEndpoint::bind(s_opts).await.unwrap();
        let (receiver, _r_ch) = VeloceEndpoint::bind(r_opts).await.unwrap();
        let port = sender.listen_addr().port();

        let src_dir = tempdir().unwrap();
        let payload: Vec<u8> = (0..180_000u32).map(|i| ((i * 29) % 251) as u8).collect();
        let file = src_dir.path().join("dual.bin");
        fs::write(&file, &payload).unwrap();
        let source = ChunkSource::from_paths_async(vec![file], Some(64 * 1024))
            .await
            .unwrap();
        let hosted = sender.host_session(source, vec![], vec![]).unwrap();

        // 1. Transfer over IPv4 loopback on the dual-stack socket.
        if sender.magic_socket().supports_ipv4() && receiver.magic_socket().supports_ipv4() {
            let dst_v4 = tempdir().unwrap();
            let mut ticket_v4 = hosted.ticket.clone();
            ticket_v4.direct_addrs = vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)];
            let sum_v4 = receiver
                .join_session(&ticket_v4, dst_v4.path().to_path_buf(), Some(4))
                .await
                .unwrap();
            assert_eq!(sum_v4.total_bytes, payload.len() as u64);
            assert_eq!(fs::read(dst_v4.path().join("dual.bin")).unwrap(), payload);
        }

        // 2. Transfer over IPv6 loopback on the exact same dual-stack socket.
        if sender.magic_socket().supports_ipv6() && receiver.magic_socket().supports_ipv6() {
            let dst_v6 = tempdir().unwrap();
            let mut ticket_v6 = hosted.ticket.clone();
            ticket_v6.direct_addrs =
                vec![SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), port)];
            let sum_v6 = receiver
                .join_session(&ticket_v6, dst_v6.path().to_path_buf(), Some(4))
                .await
                .unwrap();
            assert_eq!(sum_v6.total_bytes, payload.len() as u64);
            assert_eq!(fs::read(dst_v6.path().join("dual.bin")).unwrap(), payload);
        }

        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn join_session_parallel_races_past_unreachable_candidates() {
        let (sender, _s_ch) = VeloceEndpoint::bind(loopback_opts("RaceSender"))
            .await
            .unwrap();
        let (receiver, _r_ch) = VeloceEndpoint::bind(loopback_opts("RaceReceiver"))
            .await
            .unwrap();

        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let payload = vec![0xABu8; 96 * 1024];
        let file = src_dir.path().join("race.bin");
        fs::write(&file, &payload).unwrap();
        let source = ChunkSource::from_paths_async(vec![file], Some(64 * 1024))
            .await
            .unwrap();

        let hosted = sender
            .host_session(source, vec![sender.listen_addr()], vec![])
            .unwrap();

        // Prepend RFC 5737 blackhole addresses before the real reachable address.
        // Sequential dialing would stall 6s+ per dead address; parallel racing succeeds immediately.
        let mut ticket = hosted.ticket.clone();
        ticket.direct_addrs = vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 9),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), 9),
            sender.listen_addr(),
        ];

        let started = std::time::Instant::now();
        let summary = receiver
            .join_session(&ticket, dst_dir.path().to_path_buf(), Some(4))
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(summary.total_bytes, payload.len() as u64);
        assert_eq!(fs::read(dst_dir.path().join("race.bin")).unwrap(), payload);
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "parallel direct racing stalled for {:?}",
            elapsed
        );

        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn cross_session_deduplicates_partial_and_finalized_files() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();

        let alpha_path = src_dir.path().join("alpha.bin");
        let beta_path = src_dir.path().join("beta.bin");
        let alpha_data: Vec<u8> = (0..180_000u32).map(|i| ((i * 19) % 251) as u8).collect();
        let beta_data: Vec<u8> = (0..220_000u32).map(|i| ((i * 23) % 241) as u8).collect();
        fs::write(&alpha_path, &alpha_data).unwrap();
        fs::write(&beta_path, &beta_data).unwrap();

        // 1. Pre-finalize `alpha.bin` in destination and leave `beta.bin` half-written in `.part`
        //    from an earlier closed session.
        let initial_source = ChunkSource::from_paths_async(
            vec![alpha_path.clone(), beta_path.clone()],
            Some(32 * 1024),
        )
        .await
        .unwrap();
        fs::write(dst_dir.path().join("alpha.bin"), &alpha_data).unwrap();

        {
            let partial_asm =
                ChunkAssembler::open(dst_dir.path(), initial_source.manifest().clone()).unwrap();
            // `alpha.bin` chunks must already be recognized as verified without creating a `.part`!
            let alpha_chunks = initial_source.manifest().files[0].chunk_count;
            assert!(partial_asm.verified_count() >= alpha_chunks);

            // Write half of `beta.bin`'s chunks, then drop session without finalizing.
            let beta_entry = &initial_source.manifest().files[1];
            for local in 0..(beta_entry.chunk_count / 2) {
                let idx = beta_entry.first_chunk + local;
                let chunk = initial_source.read_chunk(idx).unwrap();
                partial_asm
                    .write_verified_chunk(chunk.chunk_index, &chunk.data, &chunk.proof)
                    .unwrap();
            }
            partial_asm.persist_state().unwrap();
        }

        // 2. Start a BRAND-NEW sender session (new `session_id` + new `SessionTicket`) for the
        //    same files and verify only the remaining missing chunks of `beta.bin` are transferred!
        let new_source = ChunkSource::from_paths_async(vec![alpha_path, beta_path], Some(32 * 1024))
            .await
            .unwrap();
        assert_ne!(
            initial_source.manifest().session_id,
            new_source.manifest().session_id
        );
        assert_eq!(
            initial_source.manifest().merkle_root,
            new_source.manifest().merkle_root
        );

        let (sender, mut sender_ch) = VeloceEndpoint::bind(loopback_opts("DedupSender"))
            .await
            .unwrap();
        let (receiver, _receiver_ch) = VeloceEndpoint::bind(loopback_opts("DedupReceiver"))
            .await
            .unwrap();

        let hosted = sender
            .host_session(new_source.clone(), vec![sender.listen_addr()], vec![])
            .unwrap();
        let summary = receiver
            .join_session(&hosted.ticket, dst_dir.path().to_path_buf(), Some(4))
            .await
            .unwrap();

        assert_eq!(summary.total_chunks, new_source.manifest().total_chunks);
        assert_eq!(fs::read(dst_dir.path().join("alpha.bin")).unwrap(), alpha_data);
        assert_eq!(fs::read(dst_dir.path().join("beta.bin")).unwrap(), beta_data);

        // Sender's very first progress update must already reflect the pre-verified chunks!
        let first_prog = sender_ch.progress_rx.try_recv().unwrap();
        assert!(
            first_prog.chunks_verified > new_source.manifest().files[0].chunk_count,
            "expected sender progress to start with resumed chunks, got {}",
            first_prog.chunks_verified
        );

        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn join_session_auto_reconnect_remains_cancellable_during_backoff() {
        use std::time::{Duration, Instant};

        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let file_path = src_dir.path().join("resume_me.bin");
        let payload: Vec<u8> = (0..180_000u32).map(|i| ((i * 13) % 251) as u8).collect();
        fs::write(&file_path, &payload).unwrap();

        let source = ChunkSource::from_paths_async(vec![file_path], Some(32 * 1024))
            .await
            .unwrap();
        let (sender, _s_ch) = VeloceEndpoint::bind(loopback_opts("ReconnectSender"))
            .await
            .unwrap();
        let (receiver, _r_ch) = VeloceEndpoint::bind(loopback_opts("ReconnectReceiver"))
            .await
            .unwrap();

        // Pre-seed one verified chunk so `.veloce-resume-*.state` exists and triggers auto-reconnect.
        {
            let asm = ChunkAssembler::open(dst_dir.path(), source.manifest().clone()).unwrap();
            let c0 = source.read_chunk(0).unwrap();
            asm.write_verified_chunk(c0.chunk_index, &c0.data, &c0.proof)
                .unwrap();
            asm.persist_state().unwrap();
        }

        let hosted = sender
            .host_session(source.clone(), vec![sender.listen_addr()], vec![])
            .unwrap();
        let mut unreachable_ticket = hosted.ticket.clone();
        // Bind a throwaway UDP socket and drop it so its loopback port refuses/blackholes traffic.
        let closed_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = closed_sock.local_addr().unwrap();
        drop(closed_sock);
        unreachable_ticket.direct_addrs = vec![dead_addr];
        let transfer_id = hosted.transfer_id.clone();

        let receiver_cancel = receiver.clone();
        let tid_cancel = transfer_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(receiver_cancel.cancel_transfer(&tid_cancel));
        });

        let started = Instant::now();
        let cancel = receiver.prepare_transfer_cancellation(&transfer_id);
        let err = receiver
            .join_session_with_cancel(
                &unreachable_ticket,
                dst_dir.path().to_path_buf(),
                Some(2),
                cancel,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Cancelled(_)));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancel during reconnect stalled for {:?}",
            started.elapsed()
        );

        sender.shutdown();
        receiver.shutdown();
    }
}

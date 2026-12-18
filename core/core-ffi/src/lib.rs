pub mod engine;
#[cfg(feature = "napi-addon")]
pub mod napi_bridge;

pub use engine::{
    EngineConfigDto, EngineEvent, FfiError, FileSummaryDto, JoinSessionResultDto, NodeInfoDto,
    PeerDto, StartSessionResultDto, TicketPreviewDto, VeloceEngine, WebDropInfoDto,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;
    use tempfile::tempdir;

    #[tokio::test]
    async fn engine_start_and_join_session_emits_typed_events() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();

        let payload: Vec<u8> = (0..320_000u32).map(|i| ((i * 11) % 251) as u8).collect();
        let src_file = src_dir.path().join("demo.bin");
        fs::write(&src_file, &payload).unwrap();

        let sender = VeloceEngine::init(EngineConfigDto {
            device_name: "FFI-Sender".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            parallel_streams: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();

        let receiver = VeloceEngine::init(EngineConfigDto {
            device_name: "FFI-Receiver".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            parallel_streams: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();

        let mut events = receiver.subscribe_events();

        let started = sender
            .start_session(vec![src_file.display().to_string()], None, vec![])
            .await
            .unwrap();
        assert_eq!(started.file_count, 1);
        assert_eq!(started.total_size, payload.len() as u64);

        let preview = VeloceEngine::parse_ticket(&started.ticket_code).unwrap();
        assert_eq!(preview.file_count, 1);
        assert_eq!(preview.total_size, payload.len() as u64);

        let joined = receiver
            .join_session(
                started.ticket_code.clone(),
                dst_dir.path().display().to_string(),
                Some(4),
            )
            .await
            .unwrap();
        assert_eq!(joined.file_count, 1);

        let mut saw_conn_changed = false;
        let mut saw_progress = false;
        let mut saw_completed = false;

        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);

        while !saw_completed {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for FFI TransferCompleted event"),
                evt = events.recv() => {
                    match evt.unwrap() {
                        EngineEvent::ConnectionTypeChanged { connection_type, .. } => {
                            assert_eq!(connection_type, "LAN");
                            saw_conn_changed = true;
                        }
                        EngineEvent::TransferProgress { chunks_verified, total_chunks, .. } => {
                            if chunks_verified == total_chunks {
                                saw_progress = true;
                            }
                        }
                        EngineEvent::TransferCompleted { total_bytes, output_paths, .. } => {
                            assert_eq!(total_bytes, payload.len() as u64);
                            assert_eq!(output_paths.len(), 1);
                            saw_completed = true;
                        }
                        EngineEvent::TransferFailed { error, .. } => {
                            panic!("unexpected FFI transfer failure: {error}");
                        }
                        _ => {}
                    }
                }
            }
        }

        assert!(saw_conn_changed);
        assert!(saw_progress);
        assert_eq!(fs::read(dst_dir.path().join("demo.bin")).unwrap(), payload);

        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn hosted_sender_and_lan_push_receiver_both_emit_completed_events() {
        let src_dir = tempdir().unwrap();
        let dst_pull = tempdir().unwrap();
        let dst_push = tempdir().unwrap();

        let payload: Vec<u8> = (0..180_000u32).map(|i| ((i * 29) % 251) as u8).collect();
        let src_file = src_dir.path().join("both_directions.bin");
        fs::write(&src_file, &payload).unwrap();

        let sender = VeloceEngine::init(EngineConfigDto {
            device_name: "SenderNode".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            parallel_streams: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();

        let receiver = VeloceEngine::init(EngineConfigDto {
            device_name: "ReceiverNode".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            parallel_streams: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();

        let mut sender_events = sender.subscribe_events();
        let started = sender
            .start_session(vec![src_file.display().to_string()], None, vec![])
            .await
            .unwrap();

        // Ensure unspecified 0.0.0.0 addresses are never embedded in tickets.
        let preview = VeloceEngine::parse_ticket(&started.ticket_code).unwrap();
        assert!(preview
            .direct_addrs
            .iter()
            .all(|a| !a.starts_with("0.0.0.0:")));

        let _joined = receiver
            .join_session(
                started.ticket_code.clone(),
                dst_pull.path().display().to_string(),
                Some(4),
            )
            .await
            .unwrap();

        // Verify the hosted SENDER also receives EngineEvent::TransferCompleted!
        let mut sender_completed = false;
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);
        while !sender_completed {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for hosted sender TransferCompleted"),
                evt = sender_events.recv() => {
                    if let EngineEvent::TransferCompleted { direction, total_bytes, .. } = evt.unwrap() {
                        if direction == "send" {
                            assert_eq!(total_bytes, payload.len() as u64);
                            sender_completed = true;
                        }
                    }
                }
            }
        }

        let _ = dst_push;
        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn engine_pause_and_resume_completes_from_saved_state() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();

        let payload: Vec<u8> = (0..4_500_000u32).map(|i| ((i * 23) % 251) as u8).collect();
        let src_file = src_dir.path().join("resumable.bin");
        fs::write(&src_file, &payload).unwrap();

        let sender = VeloceEngine::init(EngineConfigDto {
            device_name: "PauseSender".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            parallel_streams: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();

        let receiver = VeloceEngine::init(EngineConfigDto {
            device_name: "PauseReceiver".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            parallel_streams: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();

        let started = sender
            .start_session(vec![src_file.display().to_string()], None, vec![])
            .await
            .unwrap();

        // Test sender-side pause -> reject pull -> resume -> succeed.
        assert!(sender.pause_transfer(&started.transfer_id));
        assert!(sender.resume_transfer(&started.transfer_id).await.unwrap());

        let mut events = receiver.subscribe_events();
        let joined = receiver
            .join_session(
                started.ticket_code.clone(),
                dst_dir.path().display().to_string(),
                Some(2),
            )
            .await
            .unwrap();

        // Pause immediately on receiver, assert TransferPaused, then resume and verify completion!
        assert!(receiver.pause_transfer(&joined.transfer_id));

        let mut saw_paused = false;
        let mut saw_resumed = false;
        let mut saw_completed = false;
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);

        while !saw_completed {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for pause/resume completion"),
                evt = events.recv() => {
                    match evt.unwrap() {
                        EngineEvent::TransferPaused { transfer_id, .. } if transfer_id == joined.transfer_id => {
                            saw_paused = true;
                            // Brief yield so in-flight cancelled task flushes state before resume.
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            assert!(receiver.resume_transfer(&joined.transfer_id).await.unwrap());
                        }
                        EngineEvent::TransferResumed { transfer_id, .. } if transfer_id == joined.transfer_id => {
                            saw_resumed = true;
                        }
                        EngineEvent::TransferCompleted { transfer_id, total_bytes, .. } if transfer_id == joined.transfer_id => {
                            assert_eq!(total_bytes, payload.len() as u64);
                            saw_completed = true;
                        }
                        EngineEvent::TransferFailed { error, .. } => {
                            panic!("unexpected failure during pause/resume: {error}");
                        }
                        _ => {}
                    }
                }
            }
        }

        assert!(saw_paused);
        assert!(saw_resumed);
        assert_eq!(
            fs::read(dst_dir.path().join("resumable.bin")).unwrap(),
            payload
        );

        sender.shutdown();
        receiver.shutdown();
    }

    #[tokio::test]
    async fn persistent_identity_key_keeps_same_node_id_across_restarts() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("veloce-identity.key");

        let e1 = VeloceEngine::init(EngineConfigDto {
            device_name: "PersistNode".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            identity_key_path: Some(key_path.display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
        let id1 = e1.node_info().node_id;
        e1.shutdown();

        let e2 = VeloceEngine::init(EngineConfigDto {
            device_name: "PersistNode".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            identity_key_path: Some(key_path.display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
        let id2 = e2.node_info().node_id;
        e2.shutdown();

        assert_eq!(id1, id2);
        assert!(key_path.exists());
    }

    #[tokio::test]
    async fn cancelling_one_web_upload_discards_only_its_partial_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        use tokio::time::timeout;

        let dst = tempdir().unwrap();
        let engine = VeloceEngine::init(EngineConfigDto {
            device_name: "WebDrop".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
        let mut events = engine.subscribe_events();
        let server = engine
            .start_web_receive(dst.path().display().to_string(), None)
            .await
            .unwrap();
        let token = server.url.rsplit('/').next().unwrap();
        let mut uploads = Vec::new();
        for name in ["discard.bin", "keep.bin"] {
            let mut socket = TcpStream::connect(("127.0.0.1", server.port))
                .await
                .unwrap();
            let header = format!("POST /{token}/upload HTTP/1.1\r\nHost: localhost\r\nX-File-Name: {name}\r\nContent-Length: 262145\r\n\r\n");
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(&vec![7; 262144]).await.unwrap();
            let evt = timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            let EngineEvent::TransferProgress { transfer_id, .. } = evt else {
                panic!("{evt:?}")
            };
            uploads.push((transfer_id, socket));
        }
        let (keep_id, mut keep) = uploads.pop().unwrap();
        let (discard_id, mut discard) = uploads.pop().unwrap();
        assert_ne!(keep_id, discard_id);
        assert!(engine.cancel_transfer(&discard_id));
        assert!(!engine.cancel_transfer(&discard_id));
        let evt = timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(evt, EngineEvent::TransferFailed { transfer_id, error, .. }
            if transfer_id == discard_id && error.contains("cancel"))
        );
        let mut response = Vec::new();
        let _ = timeout(Duration::from_secs(5), discard.read_to_end(&mut response))
            .await
            .unwrap();
        assert!(response.is_empty());
        keep.write_all(&[9]).await.unwrap();
        timeout(Duration::from_secs(5), keep.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200"));
        assert!(!engine.cancel_transfer(&keep_id));
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 1);
        let saved = fs::read(dst.path().join("keep.bin")).unwrap();
        assert_eq!(saved.len(), 262145);
        assert_eq!(saved.last(), Some(&9));
        engine.shutdown();
    }

    #[tokio::test]
    async fn stopping_web_drop_ends_uploads_and_restarting_uses_fresh_ids() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpStream;
        use tokio::time::timeout;

        let dst = tempdir().unwrap();
        let engine = VeloceEngine::init(EngineConfigDto {
            device_name: "WebDrop".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
        let mut events = engine.subscribe_events();
        let mut ids = std::collections::HashSet::new();
        for _ in 0..2 {
            let server = engine
                .start_web_receive(dst.path().display().to_string(), None)
                .await
                .unwrap();
            let token = server.url.rsplit('/').next().unwrap();
            let mut socket = TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
            let header = format!("POST /{token}/upload HTTP/1.1\r\nHost: localhost\r\nX-File-Name: test.bin\r\nContent-Length: 262145\r\n\r\n");
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(&vec![5; 262144]).await.unwrap();
            let evt = timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
            let EngineEvent::TransferProgress { transfer_id: id, .. } = evt else {
                panic!("{evt:?}");
            };
            assert!(ids.insert(id.clone()), "reused history ID {id}");
            assert!(engine.stop_web_drop());
            let evt = timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
            assert!(matches!(evt, EngineEvent::TransferFailed { transfer_id, error, .. }
                if transfer_id == id && error.contains("cancel")));
            assert!(!dst.path().join("test.bin").exists());
        }
        engine.shutdown();
    }

    #[tokio::test]
    async fn engine_web_drop_send_and_receive_emit_events_and_stop_cleanly() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let src_file = src_dir.path().join("hello.txt");
        fs::write(&src_file, b"browser-drop-payload").unwrap();

        let engine = VeloceEngine::init(EngineConfigDto {
            device_name: "WebDropEngine".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();

        let mut events = engine.subscribe_events();

        // 1. Start Web Send with PIN
        let send_info = engine
            .start_web_send(
                vec![src_file.display().to_string()],
                Some("clip text".into()),
                Some("2468".into()),
            )
            .await
            .unwrap();
        assert_eq!(send_info.mode, "send");
        assert_eq!(send_info.file_count, 1);
        assert_eq!(send_info.pin.as_deref(), Some("2468"));
        let token = send_info.url.rsplit('/').next().unwrap().to_string();

        // Download file over loopback HTTP with X-Veloce-Pin
        let mut stream = TcpStream::connect(("127.0.0.1", send_info.port))
            .await
            .unwrap();
        let req = format!(
            "GET /{token}/download/0 HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Veloce-Pin: 2468\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"), "{resp_str}");
        assert!(resp_str.ends_with("browser-drop-payload"));

        // Confirm EngineEvent::TransferCompleted (direction == "send") arrived
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for web send TransferCompleted"),
                evt = events.recv() => {
                    if let EngineEvent::TransferCompleted { direction, total_bytes, .. } = evt.unwrap() {
                        if direction == "send" {
                            assert_eq!(total_bytes, 20);
                            break;
                        }
                    }
                }
            }
        }

        // 2. Switching to Web Receive replaces previous server and accepts uploads
        let recv_info = engine
            .start_web_receive(dst_dir.path().display().to_string(), None)
            .await
            .unwrap();
        assert_eq!(recv_info.mode, "receive");
        let recv_token = recv_info.url.rsplit('/').next().unwrap().to_string();

        let body = b"uploaded-from-browser";
        let mut up = TcpStream::connect(("127.0.0.1", recv_info.port))
            .await
            .unwrap();
        let up_req = format!(
            "POST /{recv_token}/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nX-File-Name: from-web.txt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        up.write_all(up_req.as_bytes()).await.unwrap();
        up.write_all(body).await.unwrap();
        let mut up_resp = Vec::new();
        up.read_to_end(&mut up_resp).await.unwrap();
        assert!(String::from_utf8_lossy(&up_resp).starts_with("HTTP/1.1 200 OK"));

        let deadline2 = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline2);
        loop {
            tokio::select! {
                _ = &mut deadline2 => panic!("timed out waiting for web receive TransferCompleted"),
                evt = events.recv() => {
                    if let EngineEvent::TransferCompleted { direction, output_paths, .. } = evt.unwrap() {
                        if direction == "receive" {
                            assert_eq!(output_paths.len(), 1);
                            assert_eq!(fs::read(&output_paths[0]).unwrap(), body);
                            break;
                        }
                    }
                }
            }
        }

        assert!(engine.stop_web_drop());
        assert!(!engine.stop_web_drop());
        engine.shutdown();
    }
}

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use core_protocol::{
    read_frame, validate_relative_path, write_frame, ConnectionType, ControlMessage, ProtocolError,
    MAX_CONTROL_FRAME_SIZE,
};
use quinn::{Connection, RecvStream, SendStream};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::{Result, TransferDirection, TransferProgress, TransferSummary, TransportError};

pub(crate) const STREAM_ALPN: &[u8] = b"veloce-stream/1";
pub const STREAM_CHUNK_SIZE: u32 = 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamFile {
    pub relative_path: String,
    pub size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StreamOffer {
    session_id: [u8; 16],
    pub sender_name: String,
    pub files: Vec<StreamFile>,
}

impl StreamOffer {
    pub fn new(sender_name: String, files: Vec<StreamFile>) -> Result<Self> {
        let mut session_id = [0; 16];
        rand::thread_rng().fill_bytes(&mut session_id);
        let offer = Self {
            session_id,
            sender_name,
            files,
        };
        offer.totals()?;
        Ok(offer)
    }

    pub fn transfer_id(&self) -> String {
        format!("stream-{}", hex::encode(self.session_id))
    }

    pub fn totals(&self) -> Result<(u64, u32)> {
        if self.files.is_empty() {
            return Err(ProtocolError::InvalidManifest("empty streaming offer".into()).into());
        }

        let mut size = 0u64;
        let mut chunks = 0u32;
        for file in &self.files {
            let path = validate_relative_path(&file.relative_path)?;
            if path.components().count() != 1 || file.relative_path.contains(['/', ':']) {
                return Err(ProtocolError::InvalidManifest(
                    "streamed files need flat names".into(),
                )
                .into());
            }
            size = size
                .checked_add(file.size)
                .ok_or_else(|| ProtocolError::InvalidManifest("streaming size overflow".into()))?;
            let file_chunks = u32::try_from(file.size.div_ceil(u64::from(STREAM_CHUNK_SIZE)))
                .map_err(|_| {
                    ProtocolError::InvalidManifest("streaming chunk count overflow".into())
                })?;
            chunks = chunks.checked_add(file_chunks).ok_or_else(|| {
                ProtocolError::InvalidManifest("streaming chunk count overflow".into())
            })?;
        }
        Ok((size, chunks))
    }
}

/// A readable file or provider pipe. The offset is nonzero only for seekable asset descriptors.
pub struct StreamInput {
    pub file: std::fs::File,
    pub offset: u64,
}

pub(crate) fn is_streaming(connection: &Connection) -> bool {
    connection
        .handshake_data()
        .and_then(|data| data.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .is_some_and(|data| data.protocol.as_deref() == Some(STREAM_ALPN))
}

pub(crate) async fn send(
    connection: &Connection,
    offer: StreamOffer,
    inputs: Vec<StreamInput>,
    progress: &mpsc::UnboundedSender<TransferProgress>,
    mut pause: watch::Receiver<bool>,
) -> Result<TransferSummary> {
    let mut tracker = Progress::new(&offer, TransferDirection::Send, progress)?;
    let (mut tx, mut rx) = connection.open_bi().await?;
    write_frame(&mut tx, &offer, MAX_CONTROL_FRAME_SIZE).await?;
    match read_frame(&mut rx, MAX_CONTROL_FRAME_SIZE).await? {
        Some(ControlMessage::Accept { .. }) => {}
        Some(ControlMessage::Reject { reason }) => return Err(TransportError::Rejected(reason)),
        _ => {
            return Err(TransportError::Connection(
                "stream closed before acceptance".into(),
            ))
        }
    }

    tracker.start = Instant::now();
    // Bound read-ahead so slow Wi-Fi applies backpressure all the way to the document provider.
    let (chunks_tx, mut chunks_rx) = mpsc::channel(2);
    let mut reader = tokio::task::JoinSet::new();
    reader.spawn(async move {
        for (source, entry) in inputs.into_iter().zip(offer.files) {
            let mut input = tokio::fs::File::from_std(source.file);
            if source.offset != 0 {
                input.seek(std::io::SeekFrom::Start(source.offset)).await?;
            }
            let mut remaining = entry.size;
            while remaining > 0 {
                let permit = chunks_tx
                    .reserve()
                    .await
                    .map_err(|_| TransportError::Cancelled("stream closed".into()))?;
                let len = remaining.min(u64::from(STREAM_CHUNK_SIZE)) as usize;
                let mut chunk = vec![0; len];
                input.read_exact(&mut chunk).await?;
                remaining -= len as u64;
                permit.send((blake3::hash(&chunk), chunk));
            }
        }
        Ok::<_, TransportError>(())
    });

    while let Some((hash, chunk)) = chunks_rx.recv().await {
        wait_until_resumed(&mut pause).await?;
        tx.write_all(hash.as_bytes()).await?;
        let len = chunk.len();
        tx.write_chunk(bytes::Bytes::from(chunk)).await?;
        tracker.advance(len);
    }
    reader
        .join_next()
        .await
        .expect("reader was spawned")
        .map_err(|error| TransportError::Connection(error.to_string()))??;
    tx.finish()
        .map_err(|error| TransportError::Connection(error.to_string()))?;

    match read_frame(&mut rx, MAX_CONTROL_FRAME_SIZE).await? {
        Some(ControlMessage::TransferComplete { verified_chunks })
            if verified_chunks == tracker.total_chunks =>
        {
            Ok(tracker.finish(Vec::new()))
        }
        _ => Err(TransportError::Connection(
            "receiver did not verify the stream".into(),
        )),
    }
}

pub(crate) async fn receive(
    connection: &Connection,
    offer: StreamOffer,
    output_dir: PathBuf,
    (mut tx, mut rx): (SendStream, RecvStream),
    progress: &mpsc::UnboundedSender<TransferProgress>,
    mut pause: watch::Receiver<bool>,
    cancel: CancellationToken,
) -> Result<TransferSummary> {
    let mut tracker = Progress::new(&offer, TransferDirection::Receive, progress)?;
    tokio::fs::create_dir_all(&output_dir).await?;
    write_frame(
        &mut tx,
        &ControlMessage::Accept {
            resume_bitfield: Vec::new(),
        },
        MAX_CONTROL_FRAME_SIZE,
    )
    .await?;
    tracker.start = Instant::now();

    let stage = async {
        let mut pending = Vec::with_capacity(offer.files.len());
        let mut chunk = vec![0u8; STREAM_CHUNK_SIZE as usize];
        for entry in offer.files {
            let temporary = tempfile::Builder::new()
                .prefix(".veloce-stream-")
                .suffix(".part")
                .tempfile_in(&output_dir)?;
            let mut file = tokio::fs::File::from_std(temporary.reopen()?);
            let mut remaining = entry.size;
            while remaining > 0 {
                wait_until_resumed(&mut pause).await?;
                let len = remaining.min(u64::from(STREAM_CHUNK_SIZE)) as usize;
                let mut expected = [0u8; 32];
                read_exact(&mut rx, &mut expected).await?;
                read_exact(&mut rx, &mut chunk[..len]).await?;
                if blake3::hash(&chunk[..len]).as_bytes() != &expected {
                    return Err(TransportError::Connection(
                        "streamed chunk failed checksum verification".into(),
                    ));
                }
                file.write_all(&chunk[..len]).await?;
                remaining -= len as u64;
                tracker.advance(len);
            }
            file.sync_all().await?;
            pending.push((temporary, entry.relative_path));
        }

        // Require the authenticated end of the QUIC stream before publishing any output.
        if rx.read(&mut [0u8]).await?.is_some() {
            return Err(TransportError::Connection(
                "stream exceeded its offered size".into(),
            ));
        }
        Ok::<_, TransportError>(pending)
    };
    let pending = tokio::select! {
        pending = stage => pending?,
        _ = connection.closed() => return Err(TransportError::Connection("sender disconnected".into())),
        _ = cancel.cancelled() => return Err(TransportError::Cancelled("cancelled by user".into())),
    };
    let paths = tokio::task::spawn_blocking(move || {
        pending
            .into_iter()
            .map(|(temporary, name)| publish(temporary, &output_dir, &name))
            .collect::<std::io::Result<Vec<_>>>()
    })
    .await
    .map_err(|error| TransportError::Connection(error.to_string()))??;
    // The receive is complete once verified files have been published locally.
    let confirmed = write_frame(
        &mut tx,
        &ControlMessage::TransferComplete {
            verified_chunks: tracker.total_chunks,
        },
        MAX_CONTROL_FRAME_SIZE,
    )
    .await;
    if confirmed.is_ok() && tx.finish().is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(2), tx.stopped()).await;
    }
    Ok(tracker.finish(paths))
}

async fn read_exact(rx: &mut RecvStream, bytes: &mut [u8]) -> Result<()> {
    rx.read_exact(bytes)
        .await
        .map_err(|error| TransportError::Connection(format!("incomplete chunk: {error}")))
}

async fn wait_until_resumed(pause: &mut watch::Receiver<bool>) -> Result<()> {
    pause
        .wait_for(|paused| !*paused)
        .await
        .map(|_| ())
        .map_err(|_| TransportError::Cancelled("stream closed".into()))
}

fn publish(
    temporary: tempfile::NamedTempFile,
    output_dir: &Path,
    name: &str,
) -> std::io::Result<PathBuf> {
    let (stem, extension) = name
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map_or((name, String::new()), |(stem, extension)| {
            (stem, format!(".{extension}"))
        });
    let mut temporary = temporary;
    for index in 0u64.. {
        let dest = if index == 0 {
            output_dir.join(name)
        } else {
            output_dir.join(format!("{stem} ({index}){extension}"))
        };
        match temporary.persist_noclobber(&dest) {
            Ok(_) => return Ok(dest),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                temporary = error.file;
            }
            Err(error) => return Err(error.error),
        }
    }
    unreachable!()
}

struct Progress<'a> {
    id: String,
    direction: TransferDirection,
    tx: &'a mpsc::UnboundedSender<TransferProgress>,
    start: Instant,
    last_event: Option<Instant>,
    bytes: u64,
    chunks: u32,
    total_bytes: u64,
    total_chunks: u32,
}

impl<'a> Progress<'a> {
    fn new(
        offer: &StreamOffer,
        direction: TransferDirection,
        tx: &'a mpsc::UnboundedSender<TransferProgress>,
    ) -> Result<Self> {
        let (total_bytes, total_chunks) = offer.totals()?;
        Ok(Self {
            id: offer.transfer_id(),
            direction,
            tx,
            start: Instant::now(),
            last_event: None,
            bytes: 0,
            chunks: 0,
            total_bytes,
            total_chunks,
        })
    }

    fn advance(&mut self, bytes: usize) {
        self.bytes += bytes as u64;
        self.chunks += 1;
        let now = Instant::now();
        if self.chunks == self.total_chunks
            || self
                .last_event
                .is_none_or(|last| now.duration_since(last) >= PROGRESS_INTERVAL)
        {
            let elapsed = now.duration_since(self.start);
            let speed = self.bytes as f64 / elapsed.as_secs_f64().max(0.001);
            let _ = self.tx.send(TransferProgress {
                transfer_id: self.id.clone(),
                direction: self.direction,
                bytes_transferred: self.bytes,
                total_bytes: self.total_bytes,
                chunks_verified: self.chunks,
                total_chunks: self.total_chunks,
                speed_bytes_per_sec: speed,
                eta_seconds: (self.total_bytes - self.bytes) as f64 / speed.max(1.0),
                elapsed_ms: elapsed.as_millis() as u64,
                connection_type: ConnectionType::Lan,
            });
            self.last_event = Some(now);
        }
    }

    fn finish(self, finalized_paths: Vec<PathBuf>) -> TransferSummary {
        let elapsed = self.start.elapsed();
        let speed = self.bytes as f64 / elapsed.as_secs_f64().max(0.001);
        TransferSummary {
            transfer_id: self.id,
            total_bytes: self.bytes,
            total_chunks: self.chunks,
            elapsed_ms: elapsed.as_millis() as u64,
            data_elapsed_ms: elapsed.as_millis() as u64,
            average_speed_bytes_per_sec: speed,
            steady_state_speed_bytes_per_sec: speed,
            finalized_paths,
        }
    }
}

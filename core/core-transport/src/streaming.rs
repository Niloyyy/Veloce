use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use core_protocol::{
    read_frame, validate_relative_path, write_frame, ConnectionType, ControlMessage, NodeId,
    ProtocolError, MAX_CONTROL_FRAME_SIZE,
};
use quinn::{Connection, RecvStream, SendStream};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::{Result, TransferDirection, TransferProgress, TransferSummary, TransportError};

pub(crate) const STREAM_ALPN: &[u8] = b"veloce-stream/1";
pub(crate) const STREAM_V2_ALPN: &[u8] = b"veloce-stream/2";
pub const STREAM_CHUNK_SIZE: u32 = 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const PIPELINE_DEPTH: usize = 8;
const RESUME_CHECKPOINT_INTERVAL: u32 = 16;
const STREAM_STATE_MAGIC: &[u8; 4] = b"VLS2";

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

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct StreamFileResume {
    verified_chunks: u32,
    chain_hash: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
enum StreamReplyV2 {
    Accept { resumes: Vec<StreamFileResume> },
    Reject { reason: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct StreamResumeAckV2 {
    skipped_chunks: Vec<u32>,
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
            let file_chunks = file_chunk_count(file.size)?;
            chunks = chunks.checked_add(file_chunks).ok_or_else(|| {
                ProtocolError::InvalidManifest("streaming chunk count overflow".into())
            })?;
        }
        Ok((size, chunks))
    }
}

/// A readable file or provider pipe. The offset is nonzero only for seekable asset descriptors.
/// When `verify_eof` is true, sending verifies no unexpected trailing bytes remain past the
/// declared size so inaccurate provider metadata cannot silently truncate a transfer.
pub struct StreamInput {
    pub file: std::fs::File,
    pub offset: u64,
    pub verify_eof: bool,
}

pub(crate) fn is_streaming(connection: &Connection) -> bool {
    negotiated_protocol(connection)
        .is_some_and(|proto| proto == STREAM_V2_ALPN || proto == STREAM_ALPN)
}

pub(crate) fn is_streaming_v2(connection: &Connection) -> bool {
    negotiated_protocol(connection).is_some_and(|proto| proto == STREAM_V2_ALPN)
}

fn negotiated_protocol(connection: &Connection) -> Option<Vec<u8>> {
    connection
        .handshake_data()
        .and_then(|data| data.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|data| data.protocol)
}

pub(crate) async fn send(
    connection: &Connection,
    offer: StreamOffer,
    inputs: Vec<StreamInput>,
    progress: &mpsc::UnboundedSender<TransferProgress>,
    mut pause: watch::Receiver<bool>,
) -> Result<TransferSummary> {
    let v2 = is_streaming_v2(connection);
    let mut tracker = Progress::new(&offer, TransferDirection::Send, progress)?;
    let (mut tx, mut rx) = connection.open_bi().await?;
    write_frame(&mut tx, &offer, MAX_CONTROL_FRAME_SIZE).await?;

    let (inputs, skipped_chunks) = if v2 {
        match read_frame(&mut rx, MAX_CONTROL_FRAME_SIZE).await? {
            Some(StreamReplyV2::Accept { resumes }) if resumes.len() == offer.files.len() => {
                let files_meta = offer.files.clone();
                let (inputs, skipped) = tokio::task::spawn_blocking(move || {
                    verify_resumes_blocking(inputs, &files_meta, &resumes)
                })
                .await
                .map_err(|error| TransportError::Connection(error.to_string()))??;
                write_frame(
                    &mut tx,
                    &StreamResumeAckV2 {
                        skipped_chunks: skipped.clone(),
                    },
                    MAX_CONTROL_FRAME_SIZE,
                )
                .await?;
                (inputs, skipped)
            }
            Some(StreamReplyV2::Reject { reason }) => return Err(TransportError::Rejected(reason)),
            _ => {
                return Err(TransportError::Connection(
                    "stream closed before acceptance".into(),
                ))
            }
        }
    } else {
        match read_frame(&mut rx, MAX_CONTROL_FRAME_SIZE).await? {
            Some(ControlMessage::Accept { .. }) => (inputs, vec![0u32; offer.files.len()]),
            Some(ControlMessage::Reject { reason }) => return Err(TransportError::Rejected(reason)),
            _ => {
                return Err(TransportError::Connection(
                    "stream closed before acceptance".into(),
                ))
            }
        }
    };

    tracker.start = Instant::now();
    let (resumed_bytes, resumed_chunks) = compute_resumed_totals(&offer.files, &skipped_chunks);
    if resumed_chunks > 0 {
        tracker.advance_resumed(resumed_bytes, resumed_chunks);
    }

    // Pipeline read-ahead + BLAKE3 hashing while keeping bounded memory (~8 MiB) so slow links
    // still apply backpressure all the way to the document provider.
    let (chunks_tx, mut chunks_rx) = mpsc::channel(PIPELINE_DEPTH);
    let mut reader = tokio::task::JoinSet::new();
    reader.spawn(async move {
        for ((source, entry), skip) in inputs.into_iter().zip(offer.files).zip(skipped_chunks) {
            let skip_bytes = resumed_bytes_for_file(entry.size, skip);
            let mut input = tokio::fs::File::from_std(source.file);
            let start_offset = source
                .offset
                .checked_add(skip_bytes)
                .ok_or_else(|| TransportError::Connection("stream seek offset overflow".into()))?;
            if start_offset != 0 {
                input.seek(SeekFrom::Start(start_offset)).await?;
            }
            let mut remaining = entry.size.saturating_sub(skip_bytes);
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
            if source.verify_eof {
                let mut extra = [0u8; 1];
                if input.read(&mut extra).await? != 0 {
                    return Err(TransportError::Connection(format!(
                        "'{}' exceeded its reported size while streaming",
                        entry.relative_path
                    )));
                }
            }
        }
        Ok::<_, TransportError>(())
    });

    while let Some((hash, chunk)) = chunks_rx.recv().await {
        let paused = wait_until_resumed(&mut pause).await?;
        tracker.record_pause(paused);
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

pub(crate) struct ReceiveParams<'a> {
    pub sender_node_id: NodeId,
    pub offer: StreamOffer,
    pub output_dir: PathBuf,
    pub stream: (SendStream, RecvStream),
    pub progress: &'a mpsc::UnboundedSender<TransferProgress>,
    pub pause: watch::Receiver<bool>,
    pub cancel: CancellationToken,
}

pub(crate) async fn receive(
    connection: &Connection,
    params: ReceiveParams<'_>,
) -> Result<TransferSummary> {
    let ReceiveParams {
        sender_node_id,
        offer,
        output_dir,
        stream: (mut tx, mut rx),
        progress,
        mut pause,
        cancel,
    } = params;
    let v2 = is_streaming_v2(connection);
    let mut tracker = Progress::new(&offer, TransferDirection::Receive, progress)?;
    tokio::fs::create_dir_all(&output_dir).await?;

    let mut stage_targets = Vec::with_capacity(offer.files.len());
    let mut proposals = Vec::with_capacity(offer.files.len());
    let mut claimed_keys = HashSet::new();

    for entry in &offer.files {
        if v2 {
            let (part_path, state_path) =
                stream_resume_paths(&output_dir, sender_node_id, &entry.relative_path, entry.size);
            if claimed_keys.insert(part_path.clone()) {
                let proposal = load_stream_resume_state(&part_path, &state_path, entry.size);
                proposals.push(proposal);
                stage_targets.push(StageTarget::Resumable {
                    part_path,
                    state_path,
                    proposal,
                });
            } else {
                proposals.push(StreamFileResume::default());
                stage_targets.push(StageTarget::Ephemeral(create_temp_part(&output_dir)?));
            }
        } else {
            proposals.push(StreamFileResume::default());
            stage_targets.push(StageTarget::Ephemeral(create_temp_part(&output_dir)?));
        }
    }

    if v2 {
        write_frame(
            &mut tx,
            &StreamReplyV2::Accept {
                resumes: proposals.clone(),
            },
            MAX_CONTROL_FRAME_SIZE,
        )
        .await?;
    } else {
        write_frame(
            &mut tx,
            &ControlMessage::Accept {
                resume_bitfield: Vec::new(),
            },
            MAX_CONTROL_FRAME_SIZE,
        )
        .await?;
    }

    let skipped_chunks = if v2 {
        let ack = tokio::select! {
            frame = read_frame::<_, StreamResumeAckV2>(&mut rx, MAX_CONTROL_FRAME_SIZE) => {
                frame?.ok_or_else(|| TransportError::Connection("stream closed before resume ack".into()))?
            }
            _ = connection.closed() => return Err(TransportError::Connection("sender disconnected".into())),
            _ = cancel.cancelled() => {
                cleanup_stage_targets(&stage_targets);
                return Err(TransportError::Cancelled("cancelled by user".into()));
            }
        };
        if ack.skipped_chunks.len() != offer.files.len() {
            return Err(TransportError::Connection("invalid stream resume ack".into()));
        }
        for (&skip, proposal) in ack.skipped_chunks.iter().zip(&proposals) {
            if skip > proposal.verified_chunks {
                return Err(TransportError::Connection(
                    "sender skipped past receiver resume checkpoint".into(),
                ));
            }
        }
        ack.skipped_chunks
    } else {
        vec![0u32; offer.files.len()]
    };

    tracker.start = Instant::now();
    let (resumed_bytes, resumed_chunks) = compute_resumed_totals(&offer.files, &skipped_chunks);
    if resumed_chunks > 0 {
        tracker.advance_resumed(resumed_bytes, resumed_chunks);
    }

    // Decouple QUIC receive + BLAKE3 verification from blocking disk writes so disk latency
    // does not stall the QUIC receive window.
    let (writer_tx, mut writer_rx) = mpsc::channel::<WriterCmd>(PIPELINE_DEPTH);
    let writer_handle = tokio::task::spawn_blocking(move || run_disk_writer(&mut writer_rx));

    let stage = async {
        for ((entry, target), &skip) in offer.files.iter().zip(&stage_targets).zip(&skipped_chunks) {
            let skip_bytes = resumed_bytes_for_file(entry.size, skip);
            let initial_chain = if skip > 0 {
                match target {
                    StageTarget::Resumable { proposal, .. } => proposal.chain_hash,
                    StageTarget::Ephemeral(_) => [0u8; 32],
                }
            } else {
                [0u8; 32]
            };
            writer_tx
                .send(WriterCmd::Open {
                    part_path: target.part_path().to_path_buf(),
                    state_path: target.state_path().map(Path::to_path_buf),
                    resume_offset: skip_bytes,
                    initial_chunks: skip,
                    initial_chain,
                })
                .await
                .map_err(|_| TransportError::Connection("disk writer stopped unexpectedly".into()))?;

            let mut remaining = entry.size.saturating_sub(skip_bytes);
            while remaining > 0 {
                let paused = wait_until_resumed(&mut pause).await?;
                tracker.record_pause(paused);
                let len = remaining.min(u64::from(STREAM_CHUNK_SIZE)) as usize;
                let mut expected = [0u8; 32];
                read_exact(&mut rx, &mut expected).await?;
                let mut chunk = vec![0u8; len];
                read_exact(&mut rx, &mut chunk).await?;
                if blake3::hash(&chunk).as_bytes() != &expected {
                    return Err(TransportError::Connection(
                        "streamed chunk failed checksum verification".into(),
                    ));
                }
                writer_tx
                    .send(WriterCmd::Write {
                        data: chunk,
                        chunk_hash: expected,
                    })
                    .await
                    .map_err(|_| {
                        TransportError::Connection("disk writer stopped unexpectedly".into())
                    })?;
                remaining -= len as u64;
                tracker.advance(len);
            }
            writer_tx
                .send(WriterCmd::FinishFile)
                .await
                .map_err(|_| TransportError::Connection("disk writer stopped unexpectedly".into()))?;
        }

        // Require the authenticated end of the QUIC stream before publishing any output.
        if rx.read(&mut [0u8]).await?.is_some() {
            return Err(TransportError::Connection(
                "stream exceeded its offered size".into(),
            ));
        }
        Ok::<_, TransportError>(())
    };

    let selected = tokio::select! {
        res = stage => res,
        _ = connection.closed() => Err(TransportError::Connection("sender disconnected".into())),
        _ = cancel.cancelled() => Err(TransportError::Cancelled("cancelled by user".into())),
    };

    // Always drop the writer channel and wait for the blocking writer to flush/checkpoint
    // and close file handles before either preserving partial state or publishing/cleaning up.
    drop(writer_tx);
    let writer_outcome = writer_handle
        .await
        .map_err(|error| TransportError::Connection(error.to_string()))?;

    if let Err(err) = selected {
        if matches!(err, TransportError::Cancelled(_)) {
            cleanup_stage_targets(&stage_targets);
        }
        return Err(err);
    }
    writer_outcome?;

    let publish_items: Vec<(StageTarget, String)> = stage_targets
        .into_iter()
        .zip(offer.files.into_iter().map(|f| f.relative_path))
        .collect();
    let paths = tokio::task::spawn_blocking(move || {
        publish_items
            .into_iter()
            .map(|(target, name)| publish_target(target, &output_dir, &name))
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

pub(crate) async fn reject(
    connection: &Connection,
    mut tx: SendStream,
    reason: String,
) -> Result<()> {
    if is_streaming_v2(connection) {
        write_frame(&mut tx, &StreamReplyV2::Reject { reason }, MAX_CONTROL_FRAME_SIZE).await?;
    } else {
        write_frame(&mut tx, &ControlMessage::Reject { reason }, MAX_CONTROL_FRAME_SIZE).await?;
    }
    if tx.finish().is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(2), tx.stopped()).await;
    }
    Ok(())
}

enum StageTarget {
    Resumable {
        part_path: PathBuf,
        state_path: PathBuf,
        proposal: StreamFileResume,
    },
    Ephemeral(tempfile::NamedTempFile),
}

impl StageTarget {
    fn part_path(&self) -> &Path {
        match self {
            Self::Resumable { part_path, .. } => part_path,
            Self::Ephemeral(temp) => temp.path(),
        }
    }

    fn state_path(&self) -> Option<&Path> {
        match self {
            Self::Resumable { state_path, .. } => Some(state_path),
            Self::Ephemeral(_) => None,
        }
    }
}

enum WriterCmd {
    Open {
        part_path: PathBuf,
        state_path: Option<PathBuf>,
        resume_offset: u64,
        initial_chunks: u32,
        initial_chain: [u8; 32],
    },
    Write {
        data: Vec<u8>,
        chunk_hash: [u8; 32],
    },
    FinishFile,
}

struct ActiveWriteFile {
    file: File,
    state_path: Option<PathBuf>,
    verified_chunks: u32,
    chain_hash: [u8; 32],
    dirty_since_checkpoint: u32,
}

impl ActiveWriteFile {
    fn checkpoint(&mut self) {
        if let Some(ref state_path) = self.state_path {
            if self.dirty_since_checkpoint > 0 {
                let _ = self.file.sync_data();
                let _ = save_stream_resume_state(state_path, self.verified_chunks, &self.chain_hash);
                self.dirty_since_checkpoint = 0;
            }
        }
    }
}

fn run_disk_writer(rx: &mut mpsc::Receiver<WriterCmd>) -> Result<()> {
    let mut active: Option<ActiveWriteFile> = None;
    let outcome: Result<()> = (|| {
        while let Some(cmd) = rx.blocking_recv() {
            match cmd {
                WriterCmd::Open {
                    part_path,
                    state_path,
                    resume_offset,
                    initial_chunks,
                    initial_chain,
                } => {
                    let mut file = if resume_offset > 0 {
                        let mut existing = OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&part_path)?;
                        existing.set_len(resume_offset)?;
                        existing.seek(SeekFrom::Start(resume_offset))?;
                        existing
                    } else {
                        OpenOptions::new()
                            .create(true)
                            .truncate(true)
                            .write(true)
                            .open(&part_path)?
                    };
                    let _ = file.flush();
                    active = Some(ActiveWriteFile {
                        file,
                        state_path,
                        verified_chunks: initial_chunks,
                        chain_hash: initial_chain,
                        dirty_since_checkpoint: 0,
                    });
                }
                WriterCmd::Write { data, chunk_hash } => {
                    let current = active.as_mut().ok_or_else(|| {
                        TransportError::Connection("disk writer received chunk before open".into())
                    })?;
                    current.file.write_all(&data)?;
                    current.verified_chunks = current.verified_chunks.saturating_add(1);
                    current.chain_hash = advance_chain_hash(&current.chain_hash, &chunk_hash);
                    current.dirty_since_checkpoint += 1;
                    if current.dirty_since_checkpoint >= RESUME_CHECKPOINT_INTERVAL {
                        current.checkpoint();
                    }
                }
                WriterCmd::FinishFile => {
                    if let Some(mut current) = active.take() {
                        current.file.sync_all()?;
                        current.checkpoint();
                    }
                }
            }
        }
        Ok(())
    })();

    // Persist whatever verified chunks were flushed before a disconnect/error so the next
    // attempt resumes right from this chunk.
    if let Some(mut current) = active {
        current.checkpoint();
    }
    outcome
}

fn verify_resumes_blocking(
    mut inputs: Vec<StreamInput>,
    files: &[StreamFile],
    proposals: &[StreamFileResume],
) -> Result<(Vec<StreamInput>, Vec<u32>)> {
    let mut skipped = vec![0u32; files.len()];
    let mut buf = vec![0u8; STREAM_CHUNK_SIZE as usize];
    for (idx, ((input, entry), proposal)) in inputs.iter_mut().zip(files).zip(proposals).enumerate() {
        let total_chunks = file_chunk_count(entry.size)?;
        if proposal.verified_chunks == 0 || proposal.verified_chunks > total_chunks {
            continue;
        }
        // Only seekable inputs can safely rewind if the prefix digest does not match.
        if input.file.seek(SeekFrom::Start(input.offset)).is_err() {
            continue;
        }
        let mut remaining = entry.size;
        let mut chain = [0u8; 32];
        let mut matched = true;
        for _ in 0..proposal.verified_chunks {
            let len = remaining.min(u64::from(STREAM_CHUNK_SIZE)) as usize;
            if input.file.read_exact(&mut buf[..len]).is_err() {
                matched = false;
                break;
            }
            let hash = blake3::hash(&buf[..len]);
            chain = advance_chain_hash(&chain, hash.as_bytes());
            remaining -= len as u64;
        }
        if matched && chain == proposal.chain_hash {
            skipped[idx] = proposal.verified_chunks;
        } else {
            let _ = input.file.seek(SeekFrom::Start(input.offset));
        }
    }
    Ok((inputs, skipped))
}

fn file_chunk_count(size: u64) -> Result<u32> {
    u32::try_from(size.div_ceil(u64::from(STREAM_CHUNK_SIZE)))
        .map_err(|_| ProtocolError::InvalidManifest("streaming chunk count overflow".into()).into())
}

fn resumed_bytes_for_file(file_size: u64, skipped_chunks: u32) -> u64 {
    (u64::from(skipped_chunks) * u64::from(STREAM_CHUNK_SIZE)).min(file_size)
}

fn compute_resumed_totals(files: &[StreamFile], skipped_chunks: &[u32]) -> (u64, u32) {
    let mut bytes = 0u64;
    let mut chunks = 0u32;
    for (entry, &skip) in files.iter().zip(skipped_chunks) {
        bytes = bytes.saturating_add(resumed_bytes_for_file(entry.size, skip));
        chunks = chunks.saturating_add(skip);
    }
    (bytes, chunks)
}

fn advance_chain_hash(prev: &[u8; 32], chunk_hash: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"veloce-stream-chain-v2");
    hasher.update(prev);
    hasher.update(chunk_hash);
    *hasher.finalize().as_bytes()
}

fn stream_resume_paths(
    output_dir: &Path,
    sender_node_id: NodeId,
    relative_path: &str,
    size: u64,
) -> (PathBuf, PathBuf) {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"veloce-stream-resume-v2");
    hasher.update(sender_node_id.as_bytes());
    hasher.update(&(relative_path.len() as u64).to_le_bytes());
    hasher.update(relative_path.as_bytes());
    hasher.update(&size.to_le_bytes());
    let key = hex::encode(&hasher.finalize().as_bytes()[..8]);
    (
        output_dir.join(format!(".veloce-stream-{key}.part")),
        output_dir.join(format!(".veloce-stream-{key}.state")),
    )
}

fn load_stream_resume_state(
    part_path: &Path,
    state_path: &Path,
    file_size: u64,
) -> StreamFileResume {
    let Ok(bytes) = std::fs::read(state_path) else {
        return StreamFileResume::default();
    };
    if bytes.len() != 40 || &bytes[..4] != STREAM_STATE_MAGIC {
        return StreamFileResume::default();
    }
    let verified_chunks = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let mut chain_hash = [0u8; 32];
    chain_hash.copy_from_slice(&bytes[8..40]);
    let Ok(max_chunks) = file_chunk_count(file_size) else {
        return StreamFileResume::default();
    };
    if verified_chunks == 0 || verified_chunks > max_chunks {
        return StreamFileResume::default();
    }
    let expected_bytes = resumed_bytes_for_file(file_size, verified_chunks);
    let Ok(meta) = std::fs::metadata(part_path) else {
        return StreamFileResume::default();
    };
    if !meta.is_file() || meta.len() < expected_bytes {
        return StreamFileResume::default();
    }
    StreamFileResume {
        verified_chunks,
        chain_hash,
    }
}

fn save_stream_resume_state(
    state_path: &Path,
    verified_chunks: u32,
    chain_hash: &[u8; 32],
) -> std::io::Result<()> {
    let mut buf = [0u8; 40];
    buf[..4].copy_from_slice(STREAM_STATE_MAGIC);
    buf[4..8].copy_from_slice(&verified_chunks.to_le_bytes());
    buf[8..40].copy_from_slice(chain_hash);
    let tmp = state_path.with_extension("state.tmp");
    std::fs::write(&tmp, buf)?;
    std::fs::rename(&tmp, state_path)
}

fn create_temp_part(output_dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new()
        .prefix(".veloce-stream-")
        .suffix(".part")
        .tempfile_in(output_dir)
}

fn cleanup_stage_targets(targets: &[StageTarget]) {
    for target in targets {
        if let StageTarget::Resumable {
            part_path,
            state_path,
            ..
        } = target
        {
            let _ = std::fs::remove_file(part_path);
            let _ = std::fs::remove_file(state_path);
            let _ = std::fs::remove_file(state_path.with_extension("state.tmp"));
        }
    }
}

async fn read_exact(rx: &mut RecvStream, bytes: &mut [u8]) -> Result<()> {
    rx.read_exact(bytes)
        .await
        .map_err(|error| TransportError::Connection(format!("incomplete chunk: {error}")))
}

async fn wait_until_resumed(pause: &mut watch::Receiver<bool>) -> Result<Duration> {
    if !*pause.borrow() {
        return Ok(Duration::ZERO);
    }
    let started = Instant::now();
    pause
        .wait_for(|paused| !*paused)
        .await
        .map(|_| started.elapsed())
        .map_err(|_| TransportError::Cancelled("stream closed".into()))
}

fn publish_target(target: StageTarget, output_dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    match target {
        StageTarget::Resumable {
            part_path,
            state_path,
            ..
        } => {
            let published = publish_path_noclobber(&part_path, output_dir, name)?;
            let _ = std::fs::remove_file(&state_path);
            let _ = std::fs::remove_file(state_path.with_extension("state.tmp"));
            Ok(published)
        }
        StageTarget::Ephemeral(temporary) => {
            normalize_file_permissions(temporary.path());
            let (stem, extension) = split_name(name);
            let mut temporary = temporary;
            for index in 0u64.. {
                let dest = candidate_dest(output_dir, name, stem, &extension, index);
                match temporary.persist_noclobber(&dest) {
                    Ok(_) => return Ok(dest),
                    Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                        temporary = error.file;
                    }
                    Err(error) if is_noclobber_unsupported(&error.error) => {
                        let (_, temp_path) = error.file.keep().map_err(|e| e.error)?;
                        return match publish_path_noclobber(&temp_path, output_dir, name) {
                            Ok(dest) => Ok(dest),
                            Err(err) => {
                                let _ = std::fs::remove_file(&temp_path);
                                Err(err)
                            }
                        };
                    }
                    Err(error) => return Err(error.error),
                }
            }
            unreachable!()
        }
    }
}

/// Atomically claims an unused destination name with `O_CREAT | O_EXCL` (`create_new`) and moves
/// `staged_path` into place. Works reliably across Android FUSE, Android 7-10 `sdcardfs`,
/// FAT32/exFAT, CIFS/NFS, macOS, Linux, and Windows without requiring `hard_link(2)` or `renameat2`.
fn publish_path_noclobber(
    staged_path: &Path,
    output_dir: &Path,
    name: &str,
) -> std::io::Result<PathBuf> {
    normalize_file_permissions(staged_path);
    let (stem, extension) = split_name(name);
    for index in 0u64.. {
        let dest = candidate_dest(output_dir, name, stem, &extension, index);
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(placeholder) => {
                // Close placeholder before renaming so Windows permits replacing it.
                drop(placeholder);
                match std::fs::rename(staged_path, &dest) {
                    Ok(()) => return Ok(dest),
                    Err(err) => {
                        let _ = std::fs::remove_file(&dest);
                        return Err(err);
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

fn split_name(name: &str) -> (&str, String) {
    name.rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map_or((name, String::new()), |(stem, extension)| {
            (stem, format!(".{extension}"))
        })
}

fn candidate_dest(
    output_dir: &Path,
    name: &str,
    stem: &str,
    extension: &str,
    index: u64,
) -> PathBuf {
    if index == 0 {
        output_dir.join(name)
    } else {
        output_dir.join(format!("{stem} ({index}){extension}"))
    }
}

fn is_noclobber_unsupported(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::InvalidInput
    )
}

#[cfg(unix)]
fn normalize_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
}

#[cfg(not(unix))]
fn normalize_file_permissions(_path: &Path) {}

struct Progress<'a> {
    id: String,
    direction: TransferDirection,
    tx: &'a mpsc::UnboundedSender<TransferProgress>,
    start: Instant,
    paused_duration: Duration,
    last_event: Option<Instant>,
    bytes: u64,
    resumed_bytes: u64,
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
            paused_duration: Duration::ZERO,
            last_event: None,
            bytes: 0,
            resumed_bytes: 0,
            chunks: 0,
            total_bytes,
            total_chunks,
        })
    }

    fn record_pause(&mut self, duration: Duration) {
        self.paused_duration = self.paused_duration.saturating_add(duration);
    }

    fn active_elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.start)
            .saturating_sub(self.paused_duration)
    }

    fn advance_resumed(&mut self, bytes: u64, chunks: u32) {
        self.bytes = self.bytes.saturating_add(bytes);
        self.resumed_bytes = self.resumed_bytes.saturating_add(bytes);
        self.chunks = self.chunks.saturating_add(chunks);
        let _ = self.tx.send(TransferProgress {
            transfer_id: self.id.clone(),
            direction: self.direction,
            bytes_transferred: self.bytes,
            total_bytes: self.total_bytes,
            chunks_verified: self.chunks,
            total_chunks: self.total_chunks,
            speed_bytes_per_sec: 0.0,
            eta_seconds: 0.0,
            elapsed_ms: 0,
            connection_type: ConnectionType::Lan,
        });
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
            let elapsed = self.active_elapsed(now);
            let session_bytes = self.bytes.saturating_sub(self.resumed_bytes);
            let speed = session_bytes as f64 / elapsed.as_secs_f64().max(0.001);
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
        let elapsed = self.active_elapsed(Instant::now());
        let session_bytes = self.bytes.saturating_sub(self.resumed_bytes);
        let speed = session_bytes as f64 / elapsed.as_secs_f64().max(0.001);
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

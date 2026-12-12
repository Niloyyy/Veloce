use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use core_ffi::{StartSessionResultDto, VeloceEngine, WebDropInfoDto};
use core_transport::{StreamFile, StreamInput, WebDropSendItem, WebDropSource};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const PREFIX: &str = "veloce-document:";
const STAGING_PREFIX: &str = "veloce-send-";
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);
static DOCUMENTS: LazyLock<Mutex<HashMap<i64, Document>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static STAGED_SESSIONS: LazyLock<Mutex<HashMap<String, StagedSession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static ACTIVE_WEB_DROP_STAGING: LazyLock<Mutex<Option<TempDir>>> =
    LazyLock::new(|| Mutex::new(None));

struct Document {
    file: File,
    offset: u64,
    size: Option<u64>,
}

struct StagedSession {
    _dir: TempDir,
    hosted: bool,
}

#[no_mangle]
extern "system" fn Java_dev_veloce_p2p_SendDocuments_registerDocument(
    _env: *mut c_void,
    _object: *mut c_void,
    fd: i32,
    offset: i64,
    length: i64,
) -> i64 {
    if fd < 0 {
        return -1;
    }
    // SAFETY: `fd >= 0` was validated above and SendDocuments transfers ownership of a freshly
    // detached ParcelFileDescriptor via detachFd().
    let file = unsafe { File::from_raw_fd(fd) };
    let Ok(offset) = u64::try_from(offset) else {
        // Dropping `file` closes the detached descriptor cleanly before returning an error.
        return -1;
    };
    let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    DOCUMENTS
        .lock()
        .expect("document registry poisoned")
        .insert(
            id,
            Document {
                file,
                offset,
                size: u64::try_from(length).ok(),
            },
        );
    id
}

#[no_mangle]
extern "system" fn Java_dev_veloce_p2p_SendDocuments_releaseDocument(
    _env: *mut c_void,
    _object: *mut c_void,
    id: i64,
) {
    DOCUMENTS
        .lock()
        .expect("document registry poisoned")
        .remove(&id);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn cleanup_stale_staging_dirs(dirs: &[&Path]) {
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_staged = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(STAGING_PREFIX));
            if is_staged && path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn release_staged_session(transfer_id: &str, force: bool) {
    let mut staged = STAGED_SESSIONS
        .lock()
        .expect("staged sessions lock poisoned");
    let should_remove = staged
        .get(transfer_id)
        .is_some_and(|session| force || !session.hosted);
    if should_remove {
        staged.remove(transfer_id);
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn release_staged_web_drop() {
    *ACTIVE_WEB_DROP_STAGING
        .lock()
        .expect("web drop staging lock poisoned") = None;
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn clear_all_staged_sessions() {
    STAGED_SESSIONS
        .lock()
        .expect("staged sessions lock poisoned")
        .clear();
    release_staged_web_drop();
}

struct Source {
    document: Document,
    name: String,
}

enum Selection {
    Path(PathBuf),
    Document(Source),
}

pub(crate) async fn start_session(
    engine: &VeloceEngine,
    paths: Vec<String>,
    target_peer: Option<String>,
    relay_hints: Vec<String>,
    cache_dir: &Path,
) -> Result<StartSessionResultDto, String> {
    if !paths.iter().any(|path| path.starts_with(PREFIX)) {
        return engine
            .start_session(paths, target_peer, relay_hints)
            .await
            .map_err(|e| e.to_string());
    }

    let selection: Vec<Selection> = paths
        .into_iter()
        .map(|value| {
            let Some(reference) = value.strip_prefix(PREFIX) else {
                return Ok(Selection::Path(value.into()));
            };
            let (id, name) = reference
                .split_once('/')
                .ok_or("Invalid selected document.")?;
            let id: i64 = id.parse().map_err(|_| "Invalid document handle.")?;
            let document = DOCUMENTS
                .lock()
                .expect("document registry poisoned")
                .remove(&id)
                .ok_or("Selected document is no longer accessible.")?;
            let name = safe_name(name);
            Ok(Selection::Document(Source { document, name }))
        })
        .collect::<Result<_, &str>>()?;

    let is_lan_push = target_peer
        .as_deref()
        .is_some_and(|peer| !peer.trim().is_empty());

    if let Some(target) = target_peer
        .as_deref()
        .filter(|peer| !peer.trim().is_empty())
    {
        if let Some((files, inputs)) = streaming_inputs(&selection).map_err(|e| e.to_string())? {
            if let Some(result) = engine
                .try_start_streaming(target, files, inputs)
                .await
                .map_err(|e| e.to_string())?
            {
                return Ok(result);
            }
        }
    }

    // The legacy/global wire protocol requires a seekable path and all checksums before the offer.
    tokio::fs::create_dir_all(cache_dir)
        .await
        .map_err(|e| e.to_string())?;
    let cache = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(cache_dir)
        .map_err(|e| e.to_string())?;
    let mut staged = Vec::with_capacity(selection.len());
    for (index, entry) in selection.into_iter().enumerate() {
        match entry {
            Selection::Path(path) => staged.push(path.to_string_lossy().into_owned()),
            Selection::Document(Source { document, name }) => {
                let folder = cache.path().join(index.to_string());
                tokio::fs::create_dir(&folder)
                    .await
                    .map_err(|e| e.to_string())?;
                let path = folder.join(name);
                copy_document(document, &path)
                    .await
                    .map_err(|e| e.to_string())?;
                staged.push(path.to_string_lossy().into_owned());
            }
        }
    }

    let result = engine
        .start_session(staged, target_peer, relay_hints)
        .await
        .map_err(|e| e.to_string())?;

    // Retain the staging TempDir until the session ends (avoiding `.fuse_hidden*` orphaned dirs
    // if the fallback staging dir sits on FUSE and preventing premature unlinking).
    STAGED_SESSIONS
        .lock()
        .expect("staged sessions lock poisoned")
        .insert(
            result.transfer_id.clone(),
            StagedSession {
                _dir: cache,
                hosted: !is_lan_push,
            },
        );
    Ok(result)
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) async fn start_web_send(
    engine: &VeloceEngine,
    paths: Vec<String>,
    text: Option<String>,
    pin: Option<String>,
    cache_dir: &Path,
) -> Result<WebDropInfoDto, String> {
    if !paths.iter().any(|path| path.starts_with(PREFIX)) {
        let info = engine
            .start_web_send(paths, text, pin)
            .await
            .map_err(|e| e.to_string())?;
        release_staged_web_drop();
        return Ok(info);
    }

    let selection: Vec<Selection> = paths
        .into_iter()
        .map(|value| {
            let Some(reference) = value.strip_prefix(PREFIX) else {
                return Ok(Selection::Path(value.into()));
            };
            let (id, name) = reference
                .split_once('/')
                .ok_or("Invalid selected document.")?;
            let id: i64 = id.parse().map_err(|_| "Invalid document handle.")?;
            let document = DOCUMENTS
                .lock()
                .expect("document registry poisoned")
                .remove(&id)
                .ok_or("Selected document is no longer accessible.")?;
            let name = safe_name(name);
            Ok(Selection::Document(Source { document, name }))
        })
        .collect::<Result<_, &str>>()?;

    let mut cache: Option<TempDir> = None;
    let mut items = Vec::with_capacity(selection.len());

    for (index, entry) in selection.into_iter().enumerate() {
        match entry {
            Selection::Path(path) => {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(safe_name)
                    .unwrap_or_else(|| "file".into());
                items.push(WebDropSendItem {
                    name,
                    source: WebDropSource::Path(path),
                });
            }
            Selection::Document(Source { document, name }) => {
                let is_seekable_file = document.file.metadata().is_ok_and(|meta| meta.is_file());
                if let (true, Some(size)) = (is_seekable_file, document.size) {
                    // Zero-copy positional serving directly from the detached Android FD.
                    items.push(WebDropSendItem {
                        name,
                        source: WebDropSource::Descriptor {
                            file: Arc::new(document.file),
                            offset: document.offset,
                            size,
                        },
                    });
                } else {
                    // Virtual or unknown-size provider pipe: stage once so HTTP Content-Length
                    // and Range/resume downloads work reliably.
                    if cache.is_none() {
                        tokio::fs::create_dir_all(cache_dir)
                            .await
                            .map_err(|e| e.to_string())?;
                        cache = Some(
                            tempfile::Builder::new()
                                .prefix(STAGING_PREFIX)
                                .tempdir_in(cache_dir)
                                .map_err(|e| e.to_string())?,
                        );
                    }
                    let folder = cache
                        .as_ref()
                        .expect("cache initialized")
                        .path()
                        .join(index.to_string());
                    tokio::fs::create_dir(&folder)
                        .await
                        .map_err(|e| e.to_string())?;
                    let staged_path = folder.join(&name);
                    copy_document(document, &staged_path)
                        .await
                        .map_err(|e| e.to_string())?;
                    items.push(WebDropSendItem {
                        name,
                        source: WebDropSource::Path(staged_path),
                    });
                }
            }
        }
    }

    let info = engine
        .start_web_send_items(items, text, pin)
        .await
        .map_err(|e| e.to_string())?;

    *ACTIVE_WEB_DROP_STAGING
        .lock()
        .expect("web drop staging lock poisoned") = cache;

    Ok(info)
}

type StreamingInputs = (Vec<StreamFile>, Vec<StreamInput>);

fn streaming_inputs(selection: &[Selection]) -> std::io::Result<Option<StreamingInputs>> {
    let mut files = Vec::with_capacity(selection.len());
    let mut inputs = Vec::with_capacity(selection.len());
    for item in selection {
        let (file, size, offset, verify_eof, name) = match item {
            Selection::Document(source) => {
                let Some(size) = source.document.size else {
                    return Ok(None);
                };
                let verify_eof =
                    should_verify_eof(&source.document.file, source.document.offset, size);
                (
                    source.document.file.try_clone()?,
                    size,
                    source.document.offset,
                    verify_eof,
                    source.name.clone(),
                )
            }
            Selection::Path(path) => {
                let file = File::open(path)?;
                let metadata = file.metadata()?;
                if !metadata.is_file() {
                    return Ok(None);
                }
                let name = safe_name(&path.file_name().unwrap_or_default().to_string_lossy());
                (file, metadata.len(), 0, true, name)
            }
        };
        files.push(StreamFile {
            relative_path: name,
            size,
        });
        inputs.push(StreamInput {
            file,
            offset,
            verify_eof,
        });
    }
    Ok(Some((files, inputs)))
}

fn should_verify_eof(file: &File, offset: u64, size: u64) -> bool {
    if offset > 0 {
        return false;
    }
    match file.metadata() {
        Ok(meta) if meta.is_file() => meta.len() == size,
        _ => true,
    }
}

async fn copy_document(document: Document, path: &Path) -> std::io::Result<()> {
    let verify_eof = document
        .size
        .is_some_and(|size| should_verify_eof(&document.file, document.offset, size));
    let mut input = tokio::fs::File::from_std(document.file);
    if document.offset != 0 {
        input
            .seek(std::io::SeekFrom::Start(document.offset))
            .await?;
    }
    let mut output = tokio::fs::File::create(path).await?;
    if let Some(size) = document.size {
        if tokio::io::copy(&mut (&mut input).take(size), &mut output).await? != size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Incomplete selected document",
            ));
        }
        if verify_eof {
            let mut extra = [0u8; 1];
            if input.read(&mut extra).await? != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Selected document exceeded its reported size",
                ));
            }
        }
    } else {
        tokio::io::copy(&mut input, &mut output).await?;
    }
    output.sync_all().await
}

fn safe_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|ch| {
            if ch.is_control() || "/\\:<>?\"|*".contains(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let name = name.trim().trim_end_matches([' ', '.']);
    if name.is_empty() {
        "file".into()
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::IntoRawFd;

    #[test]
    fn register_document_rejects_negative_fd_and_offset() {
        assert_eq!(
            Java_dev_veloce_p2p_SendDocuments_registerDocument(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                -1,
                0,
                10,
            ),
            -1
        );

        let file = tempfile::tempfile().unwrap();
        assert_eq!(
            Java_dev_veloce_p2p_SendDocuments_registerDocument(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                file.into_raw_fd(),
                -5,
                10,
            ),
            -1
        );
    }

    #[tokio::test]
    async fn legacy_document_send_uses_the_asset_range_and_releases_the_descriptor() {
        let cache = tempfile::tempdir().unwrap();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"header-payload-trailer").unwrap();
        let id = Java_dev_veloce_p2p_SendDocuments_registerDocument(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            file.into_raw_fd(),
            7,
            7,
        );
        assert!(id > 0);
        let engine = VeloceEngine::init(core_ffi::EngineConfigDto {
            device_name: "Android".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();

        let result = start_session(
            &engine,
            vec![format!("{PREFIX}{id}/document.bin")],
            None,
            Vec::new(),
            cache.path(),
        )
        .await
        .unwrap();
        assert_eq!(result.total_size, 7);
        assert_eq!(result.files[0].relative_path, "document.bin");
        assert!(!DOCUMENTS.lock().unwrap().contains_key(&id));
        assert!(cache.path().read_dir().unwrap().next().is_some());

        release_staged_session(&result.transfer_id, true);
        assert!(cache.path().read_dir().unwrap().next().is_none());
        engine.shutdown();
    }

    #[test]
    fn cleanup_stale_staging_dirs_only_removes_veloce_send_dirs() {
        let root = tempfile::tempdir().unwrap();
        let stale = root.path().join("veloce-send-stale123");
        let keep_dir = root.path().join("keep-me");
        let keep_file = root.path().join("veloce-send-not-a-dir.txt");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join("orphan.bin"), b"data").unwrap();
        std::fs::create_dir(&keep_dir).unwrap();
        std::fs::write(&keep_file, b"keep").unwrap();

        cleanup_stale_staging_dirs(&[root.path()]);
        assert!(!stale.exists());
        assert!(keep_dir.exists());
        assert!(keep_file.exists());
    }

    #[tokio::test]
    async fn web_drop_document_send_serves_descriptor_zero_copy() {
        let cache = tempfile::tempdir().unwrap();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"prefix-hello-web-drop-suffix").unwrap();
        let id = Java_dev_veloce_p2p_SendDocuments_registerDocument(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            file.into_raw_fd(),
            7,
            14,
        );
        assert!(id > 0);
        let engine = VeloceEngine::init(core_ffi::EngineConfigDto {
            device_name: "Android".into(),
            bind_addr: Some("127.0.0.1:0".into()),
            enable_mdns: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();

        let info = start_web_send(
            &engine,
            vec![format!("{PREFIX}{id}/clip.bin")],
            Some("hi browser".into()),
            Some("4242".into()),
            cache.path(),
        )
        .await
        .unwrap();

        assert_eq!(info.mode, "send");
        assert_eq!(info.file_count, 1);
        assert_eq!(info.total_size, 14);
        assert_eq!(info.files[0].relative_path, "clip.bin");
        assert_eq!(info.pin.as_deref(), Some("4242"));
        // Zero-copy: cache directory remains completely untouched!
        assert!(cache.path().read_dir().unwrap().next().is_none());

        assert!(engine.stop_web_drop());
        release_staged_web_drop();
        engine.shutdown();
    }
}

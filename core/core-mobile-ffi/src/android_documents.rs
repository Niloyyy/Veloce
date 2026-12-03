use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{LazyLock, Mutex};

use core_ffi::{StartSessionResultDto, VeloceEngine};
use core_transport::{StreamFile, StreamInput};
use tokio::io::AsyncSeekExt;

const PREFIX: &str = "veloce-document:";
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);
static DOCUMENTS: LazyLock<Mutex<HashMap<i64, Document>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Document {
    file: File,
    offset: u64,
    size: Option<u64>,
}

#[no_mangle]
extern "system" fn Java_dev_veloce_p2p_SendDocuments_registerDocument(
    _env: *mut c_void,
    _object: *mut c_void,
    fd: i32,
    offset: i64,
    length: i64,
) -> i64 {
    // SendDocuments transfers ownership of a live ParcelFileDescriptor with detachFd.
    let file = unsafe { File::from_raw_fd(fd) };
    let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    DOCUMENTS
        .lock()
        .expect("document registry poisoned")
        .insert(
            id,
            Document {
                file,
                offset: offset as u64,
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
    cache_dir: &std::path::Path,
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

    // The legacy wire protocol requires a seekable path and all checksums before the offer.
    let cache = tempfile::Builder::new()
        .prefix("veloce-send-")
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
    // ChunkSource retains each open file after indexing, so unlinking temporary paths is safe on Android.
    engine
        .start_session(staged, target_peer, relay_hints)
        .await
        .map_err(|e| e.to_string())
}

type StreamingInputs = (Vec<StreamFile>, Vec<StreamInput>);

fn streaming_inputs(selection: &[Selection]) -> std::io::Result<Option<StreamingInputs>> {
    let mut files = Vec::with_capacity(selection.len());
    let mut inputs = Vec::with_capacity(selection.len());
    for item in selection {
        let (file, size, offset, name) = match item {
            Selection::Document(source) => {
                let Some(size) = source.document.size else {
                    return Ok(None);
                };
                (
                    source.document.file.try_clone()?,
                    size,
                    source.document.offset,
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
                (file, metadata.len(), 0, name)
            }
        };
        files.push(StreamFile {
            relative_path: name,
            size,
        });
        inputs.push(StreamInput { file, offset });
    }
    Ok(Some((files, inputs)))
}

async fn copy_document(document: Document, path: &std::path::Path) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut input = tokio::fs::File::from_std(document.file);
    if document.offset != 0 {
        input
            .seek(std::io::SeekFrom::Start(document.offset))
            .await?;
    }
    let mut output = tokio::fs::File::create(path).await?;
    if let Some(size) = document.size {
        if tokio::io::copy(&mut input.take(size), &mut output).await? != size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Incomplete selected document",
            ));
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
        assert!(cache.path().read_dir().unwrap().next().is_none());
        engine.shutdown();
    }
}

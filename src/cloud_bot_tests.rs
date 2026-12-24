use std::fs;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Barrier, Mutex as StdMutex};
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cloud::TEST_CLOUD_SECRET;
use crate::file_provider::{MockQueueFileProvider, QueueFileProvider};
use anyhow::{Context, Result, ensure};
use futures_util::SinkExt;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::library::{
    Confidence, HintOrigin, IntegrityStatus, LegacyCandidate, LibraryItem, LibrarySnapshot,
    MetadataStatus, Presence, SourceHint,
};

use super::*;

#[path = "library_migration_receipt_tests.rs"]
mod library_migration_receipt_tests;

// Synthetic catalog joey-private-v3: api-key-a (active API key).
const TEST_TELEGRAM_TOKEN: &str = "codex_synth_v1_api_key_a";

// Chunked migration fixtures hash and sync 8–16 MiB while the full suite shares the output slot.
// Keep completion waits bounded without treating parallel-suite contention as a deadlock.
const MIGRATION_TEST_COMPLETION_TIMEOUT: Duration = Duration::from_secs(60);

#[tokio::test]
async fn bilibili_join_file_manager_and_telegram_reuse_one_mkv_with_ranges() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = temp.path().join("videos");
    config.downloads.pdf_dir = temp.path().join("pdfs");
    config.bilibili.auth.state_path = temp.path().join("auth.json");
    config.bilibili.auth.credential_file = temp.path().join("credentials.json");
    config.ensure_runtime_dirs()?;
    let first = config.downloads.video_dir.join("P001.mp4");
    let output = tokio::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=96x64:r=25:d=1",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-bf",
            "0",
        ])
        .arg(&first)
        .output()
        .await;
    let output = match output {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        output => output?,
    };
    ensure!(
        output.status.success(),
        "could not generate video fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let second = config.downloads.video_dir.join("P002.mp4");
    fs::copy(&first, &second)?;
    let original_hash = format!("{:x}", Sha256::digest(fs::read(&first)?));
    for (path, cid) in [(&first, 313), (&second, 5)] {
        fs::write(
            path.with_extension("nfo"),
            format!(
                "<movie><title>Part {cid}</title><uniqueid type=\"bilibili\">BV1Ha411j7Fm</uniqueid><uniqueid type=\"bilibili-cid\">cid{cid}</uniqueid></movie>",
            ),
        )?;
    }
    let subtitle = second.with_extension("zh.srt");
    let danmaku = first.with_extension("danmaku.xml");
    let subtitle_bytes = b"1\n00:00:00,100 --> 00:00:00,700\nSecond page subtitle\n";
    let danmaku_bytes = br#"<i><d p="0.1,5,25,16777215,0,0,abcdef,1">First page comment</d></i>"#;
    fs::write(&subtitle, subtitle_bytes)?;
    fs::write(&danmaku, danmaku_bytes)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    config.bilibili.global_args = vec!["--api-base".into(), format!("http://{address}")];
    let upstream = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let count = stream.read(&mut buffer).await?;
                if count == 0 || request.len() > 8192 {
                    bail!("invalid Bilibili fixture request");
                }
                request.extend_from_slice(&buffer[..count]);
            }
            let parts = r#"{"code":0,"data":{"aid":12345,"bvid":"BV1Ha411j7Fm","title":"Both parts","pages":[{"page":1,"cid":313,"part":"First"},{"page":2,"cid":5,"part":"Second"}]}}"#;
            let text = String::from_utf8_lossy(&request);
            let body = if text.starts_with("GET /x/tag/archive/tags") {
                r#"{"code":0,"data":[]}"#
            } else if text.starts_with("GET /x/web-interface/view?") {
                parts
            } else {
                bail!("unexpected Bilibili fixture endpoint");
            };
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            ).as_bytes()).await?;
        }
        #[allow(unreachable_code)]
        Ok::<_, anyhow::Error>(())
    });
    let (telegram, mut outbound, stop, telegram_server) = spawn_fake_telegram_api().await;
    let queue = Arc::new(QueueManager::open(&config)?);
    let registration = queue
        .registry_snapshot()?
        .libraries
        .into_iter()
        .next()
        .context("test library is unregistered")?;
    let binding = registration
        .root_binding_token()
        .context("test library is unbound")?;
    let inbox = Arc::new(open_runtime_test_inbox(&config.downloads.video_dir)?);
    let initial = LibraryManager::open(&config.downloads.video_dir)?.scan(&[])?;
    let first_id = initial
        .items
        .iter()
        .find(|item| item.relative_path == "P001.mp4")
        .context("first part was not scanned")?
        .id
        .clone();
    let video_dir = config.downloads.video_dir.clone();
    let runtime = make_runtime(telegram, config, queue, inbox);
    let request = CloudRequest {
        seq: 5040,
        kind: "bilibili_join".into(),
        payload: serde_json::json!({
            "library_id": registration.id, "root_binding": binding, "item_ids": [first_id],
        }),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    for expected in ["Joined 2 parts", "already exists"] {
        let result = dispatch_cloud_management(&runtime, &request).await?;
        assert_eq!(result.status, InboxStatus::Completed, "{:?}", result.error);
        let info = result.result.context("join receipt is missing")?;
        assert!(info["message"].as_str().unwrap().contains(expected));
        assert_eq!(info["part_count"], 2);
        assert!(video_dir.join(info["filename"].as_str().unwrap()).is_file());
    }
    let scanned = LibraryManager::open(&video_dir)?.scan(&[])?;
    let joined: Vec<_> = scanned
        .items
        .iter()
        .filter(|item| !item.joined_parts.is_empty())
        .collect();
    assert_eq!(joined.len(), 1);
    assert_eq!(
        joined[0]
            .joined_parts
            .iter()
            .map(|part| part.cid)
            .collect::<Vec<_>>(),
        [313, 5]
    );
    assert_eq!(
        joined[0].joined_parts[0].end_us,
        joined[0].joined_parts[1].start_us
    );
    let combined = video_dir
        .join(&joined[0].relative_path)
        .with_extension("subtitles-danmaku.zh.ass");
    let combined_text = fs::read_to_string(&combined)?;
    assert!(combined_text.contains("First page comment"));
    assert!(
        combined_text
            .lines()
            .any(|line| { line.contains("0:00:01.10") && line.contains("Second page subtitle") })
    );
    assert_eq!(fs::read(&subtitle)?, subtitle_bytes);
    assert_eq!(fs::read(&danmaku)?, danmaku_bytes);
    for part in [&first, &second] {
        assert_eq!(
            format!("{:x}", Sha256::digest(fs::read(part)?)),
            original_hash
        );
    }
    assert!(
        outbound.try_recv().is_err(),
        "file manager should not send Telegram messages"
    );

    let owner = runtime.bot.config.telegram.allowed_chat_ids[0];
    let mut task = TaskRecord::new(
        "u5040-0".into(),
        5040,
        9,
        owner,
        Some(owner),
        0,
        JobRequest::Bilibili {
            url: "https://www.bilibili.com/video/BV1Ha411j7Fm".into(),
            selection: Some(BilibiliSelection::All),
        },
    );
    task.status = TaskStatus::Completed;
    task.status_message_id = Some(123);
    task.plan = Some(PlanValidationSnapshot {
        stable_media_ids: vec![
            "bvid:BV1Ha411j7Fm:cid:313:epid:none".into(),
            "bvid:BV1Ha411j7Fm:cid:5:epid:none".into(),
        ],
        ..Default::default()
    });
    let callback = episode_group_terminal_keyboard(&task).inline_keyboard[0][0]
        .callback_data
        .clone();
    runtime.bot.queue.create(task)?;
    handle_callback_query(
        runtime.bot.clone(),
        serde_json::from_value(serde_json::json!({
            "id": "join-test-callback",
            "from": {"id": owner},
            "message": {"message_id": 123, "chat": {"id": owner, "type": "private"}},
            "data": callback,
        }))?,
    )
    .await;
    let ack = tokio::time::timeout(Duration::from_secs(5), outbound.recv())
        .await?
        .context("join callback was not answered")?;
    assert_eq!(ack.method, "answerCallbackQuery");
    assert_eq!(ack.body["text"], "Starting the join.");
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let edit = outbound
                .recv()
                .await
                .context("join status was not edited")?;
            assert_eq!(edit.method, "editMessageText");
            assert_eq!(edit.body["message_id"], 123);
            let text = edit.body["text"]
                .as_str()
                .context("join status has no text")?;
            ensure!(!text.contains("Could not join"), "{text}");
            if text.contains("already exists") {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;

    let joined_path = video_dir.join(&joined[0].relative_path);
    let mut tampered = fs::read(&joined_path)?;
    *tampered.first_mut().context("joined media is empty")? ^= 0xff;
    fs::write(&joined_path, &tampered)?;
    let after_change = LibraryManager::open(&video_dir)?.scan(&[])?;
    let changed = after_change
        .items
        .iter()
        .find(|item| item.relative_path == joined[0].relative_path)
        .context("same-size replacement was not found")?;
    assert_eq!(changed.bytes, joined[0].bytes);
    assert!(
        changed.joined_parts.is_empty(),
        "a content change invalidates the joined timeline"
    );
    upstream.abort();
    let _ = stop.send(());
    telegram_server.await??;
    Ok(())
}

#[tokio::test]
async fn bilibili_join_dispatch_does_not_hold_the_management_lane() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = temp.path().join("videos");
    config.downloads.pdf_dir = temp.path().join("pdfs");
    config.ensure_runtime_dirs()?;
    fs::write(
        config.downloads.video_dir.join("clip.mp4"),
        b"preview source",
    )?;
    fs::create_dir(config.downloads.video_dir.join("Sorted"))?;
    let item_id = LibraryManager::open(&config.downloads.video_dir)?
        .scan(&[])?
        .items
        .into_iter()
        .find(|item| item.relative_path == "clip.mp4")
        .context("preview source not indexed")?
        .id;
    let queue = Arc::new(QueueManager::open(&config)?);
    let library = queue.default_video_destination()?;
    let archive_path = temp.path().join("archive");
    fs::create_dir(&archive_path)?;
    let archive = queue.register_video_library("Archive", &archive_path, None, false, false)?;
    let binding = queue
        .registry_snapshot()?
        .libraries
        .into_iter()
        .find(|registered| registered.id == library.library_id)
        .and_then(|registered| registered.root_binding_token())
        .context("current test library binding is missing")?;
    let inbox = Arc::new(open_runtime_test_inbox(&config.downloads.video_dir)?);
    let (telegram, _outbound, stop, telegram_server) = spawn_fake_telegram_api().await;
    let runtime = make_runtime(telegram, config, queue, inbox);
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let preview = run_library_management_test_request(
        &runtime,
        1,
        "file_preview",
        serde_json::json!({
            "library_id": library.library_id,
            "root_binding": binding,
            "item_ids": [item_id],
            "target_relative_dir": "Sorted",
            "conflict": "skip",
        }),
    )
    .await;
    assert_eq!(
        preview.status,
        InboxStatus::AwaitingConfirmation,
        "{:?}",
        preview.error
    );
    let preview = preview.result.context("file preview payload is missing")?;
    let join_slot = runtime.bilibili_join_dispatch.clone().try_acquire_owned()?;
    runtime.inbox.persist(CloudRequest {
        seq: 2,
        kind: "bilibili_join".into(),
        payload: serde_json::json!({}),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    })?;
    let started = Arc::new(Notify::new());
    let (finish_join, wait_to_finish) = std::sync::mpsc::channel::<()>();
    let active_join = {
        let runtime = runtime.clone();
        let started = Arc::clone(&started);
        let binding = (library.library_id.clone(), binding);
        tokio::spawn(async move {
            run_cloud_library_operation_with_snapshot_update_and_policy(
                &runtime,
                "simulated join failed",
                CloudLibraryFailurePolicy::PreserveAvailability,
                CloudLibraryAdmission::BilibiliJoin,
                Some(binding),
                move |_, _, _| {
                    started.notify_one();
                    wait_to_finish.recv_timeout(Duration::from_secs(25))?;
                    Ok(((), CloudLibrarySnapshotUpdate::Keep))
                },
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), started.notified()).await?;
    runtime.inbox.persist(CloudRequest {
        seq: 3,
        kind: "library_scan".into(),
        payload: serde_json::json!({"library_id": library.library_id}),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    })?;
    runtime.inbox.persist(CloudRequest {
        seq: 4,
        kind: "file_confirm".into(),
        payload: serde_json::json!({
            "preview_id": preview["preview"]["id"],
            "revision": preview["preview"]["revision"],
        }),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    })?;
    let scan = run_library_management_test_request(
        &runtime,
        5,
        "library_scan",
        serde_json::json!({"library_id": archive.id}),
    )
    .await;
    assert_eq!(scan.status, InboxStatus::Completed, "{:?}", scan.error);
    assert_eq!(
        runtime
            .inbox
            .record(2)?
            .context("join request is missing")?
            .status,
        InboxStatus::Pending
    );
    assert_eq!(
        runtime
            .inbox
            .record(3)?
            .context("same-library scan is missing")?
            .status,
        InboxStatus::Retryable
    );
    assert_eq!(
        runtime
            .inbox
            .record(4)?
            .context("file confirmation is missing")?
            .status,
        InboxStatus::Retryable
    );
    assert_eq!(
        runtime
            .inbox
            .record(1)?
            .context("file preview is missing")?
            .status,
        InboxStatus::AwaitingConfirmation
    );
    assert!(!active_join.is_finished());
    finish_join.send(())?;
    active_join.await??;
    dispatcher.abort();
    let _ = dispatcher.await;
    drop(join_slot);
    let _ = stop.send(());
    telegram_server.await??;
    Ok(())
}

#[test]
fn bilibili_auth_cloud_contract_rejects_extra_fields_and_never_echoes_request_ids() {
    let valid = serde_json::json!({ "operation": "login", "mode": "web" });
    assert!(bilibili_auth_payload_has_exact_fields(
        valid.as_object().expect("payload should be an object"),
        &["operation", "mode"]
    ));

    let extra = serde_json::json!({
        "operation": "login",
        "mode": "web",
        "qr_payload": "must-not-be-accepted"
    });
    assert!(!bilibili_auth_payload_has_exact_fields(
        extra.as_object().expect("payload should be an object"),
        &["operation", "mode"]
    ));

    let valid_cancel = serde_json::json!({
        "operation": "cancel",
        "generation": 4,
        "credential_revision": 12
    });
    assert!(bilibili_auth_payload_has_exact_fields(
        valid_cancel
            .as_object()
            .expect("cancel payload should be an object"),
        &["operation", "generation", "credential_revision"]
    ));
    let stale_contract_cancel = serde_json::json!({
        "operation": "cancel",
        "generation": 4
    });
    assert!(!bilibili_auth_payload_has_exact_fields(
        stale_contract_cancel
            .as_object()
            .expect("cancel payload should be an object"),
        &["operation", "generation", "credential_revision"]
    ));

    let outcome = bilibili_auth_action_result(
        "login",
        Some("request-1".to_string()),
        2,
        0,
        "accepted",
        "Authorization flow started.",
    );
    let result = outcome.result.expect("action should return a safe receipt");
    assert_eq!(result["status"], "accepted");
    assert!(result.get("request_id").is_none());
    assert_eq!(result.as_object().unwrap().len(), 5);
}

#[test]
fn bilibili_auth_operation_history_is_reduced_to_safe_fields() {
    let mut extra = serde_json::Map::new();
    extra.insert("request_id".to_string(), serde_json::json!("request-1"));
    let mut record = InboxRecord {
        schema_version: 1,
        request: CloudRequest {
            seq: 8,
            kind: "bilibili_auth".to_string(),
            payload: serde_json::json!({
                "operation": "login",
                "mode": "web",
                "qr_payload": "discard-this-field"
            }),
            created_at: 1,
            extra,
        },
        status: InboxStatus::Completed,
        attempts: 1,
        received_at: None,
        updated_at: 1,
        next_attempt_at: 0,
        error: Some("discarded error".to_string()),
        result: Some(serde_json::json!({"raw": "discarded result"})),
    };
    sanitize_bilibili_auth_operation_record(&mut record);
    assert_eq!(
        record.request.payload,
        serde_json::json!({"operation":"login", "mode":"web"})
    );
    assert!(record.request.extra.is_empty());
    assert_eq!(record.error, None);
    let serialized = serde_json::to_string(&record).expect("sanitized receipt should serialize");
    assert!(!serialized.contains("discard-this-field"));
    assert!(!serialized.contains("discarded error"));
    assert!(!serialized.contains("discarded result"));
    assert!(!serialized.contains("request-1"));

    record.request.payload = serde_json::json!({
        "operation": "cancel",
        "generation": 4,
        "credential_revision": 12,
        "extra_secret": "discard-this-field"
    });
    record.result = Some(serde_json::json!({"raw": "discarded result"}));
    sanitize_bilibili_auth_operation_record(&mut record);
    assert_eq!(
        record.request.payload,
        serde_json::json!({
            "operation": "cancel",
            "generation": 4,
            "credential_revision": 12
        })
    );
    let serialized = serde_json::to_string(&record).expect("cancel receipt should serialize");
    assert!(!serialized.contains("discard-this-field"));
    assert!(!serialized.contains("discarded result"));
}

pub(super) struct FakeTelegramRequest {
    pub(super) method: String,
    pub(super) body: serde_json::Value,
    pub(super) authorization: Option<String>,
    pub(super) database_epoch: Option<String>,
    pub(super) snapshot_notify_viewers: Option<String>,
}

pub(super) fn take_cloud_test_telegram_requests(
    requests: &mut mpsc::UnboundedReceiver<FakeTelegramRequest>,
) -> Vec<FakeTelegramRequest> {
    let mut recorded = Vec::new();
    while let Ok(request) = requests.try_recv() {
        recorded.push(request);
    }
    recorded
}

pub(super) struct FakeCloudApiState {
    pending: StdMutex<Vec<CloudRequest>>,
    database_epoch: StdMutex<String>,
    rotate_epoch_to: StdMutex<Option<String>>,
    epoch_recovery_requests: StdMutex<Vec<serde_json::Value>>,
    fetch_count: AtomicUsize,
    fetch_statuses: StdMutex<Vec<u16>>,
    fetch_times: StdMutex<Vec<std::time::Instant>>,
    ack_count: AtomicUsize,
    ack_request_bodies: StdMutex<Vec<serde_json::Value>>,
    replace_pending_before_ack: StdMutex<Option<CloudRequest>>,
    fail_first_ack: AtomicBool,
    durable_before_ack: AtomicBool,
    inbox_root: PathBuf,
    pub(super) state_posts: StdMutex<Vec<serde_json::Value>>,
    pub(super) state_bodies: StdMutex<Vec<serde_json::Value>>,
    state_post_statuses: StdMutex<Vec<u16>>,
    state_post_response_headers: StdMutex<Vec<Vec<(String, String)>>>,
    state_post_pause: StdMutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    state_chunks: StdMutex<HashMap<(String, String), String>>,
    state_chunk_posts: AtomicUsize,
    state_chunk_statuses: StdMutex<Vec<u16>>,
}

struct PauseOnDirectoryReadProvider {
    inner: MockQueueFileProvider,
    directory: PathBuf,
    armed: AtomicBool,
    read_started: std::sync::mpsc::SyncSender<()>,
    release_read: StdMutex<std::sync::mpsc::Receiver<()>>,
}

#[derive(Default)]
struct FailOnceInboxFileProvider {
    inner: MockQueueFileProvider,
    fail_write_paths: StdMutex<Vec<PathBuf>>,
    write_attempts: StdMutex<Vec<PathBuf>>,
}

impl FailOnceInboxFileProvider {
    fn fail_next_read(&self, detail: impl Into<String>) {
        self.inner.fail_next_read(detail);
    }

    fn fail_next_write_to(&self, path: PathBuf) {
        self.fail_write_paths
            .lock()
            .expect("inbox write failure lock should remain healthy")
            .push(path);
    }

    fn write_attempts(&self) -> Vec<PathBuf> {
        self.write_attempts
            .lock()
            .expect("inbox write attempts lock should remain healthy")
            .clone()
    }
}

impl QueueFileProvider for FailOnceInboxFileProvider {
    fn coordinate_read(
        &self,
        path: &std::path::Path,
        accessor: &mut dyn FnMut(&std::path::Path) -> Result<()>,
    ) -> Result<()> {
        self.inner.coordinate_read(path, accessor)
    }

    fn coordinate_write(
        &self,
        path: &std::path::Path,
        accessor: &mut dyn FnMut(&std::path::Path) -> Result<()>,
    ) -> Result<()> {
        self.write_attempts
            .lock()
            .expect("inbox write attempts lock should remain healthy")
            .push(path.to_path_buf());
        let failure = {
            let mut paths = self
                .fail_write_paths
                .lock()
                .expect("inbox write failure lock should remain healthy");
            paths
                .iter()
                .position(|candidate| candidate == path)
                .map(|index| paths.remove(index))
        };
        if failure.is_some() {
            return Err(crate::file_provider::FileProviderAccessError::new(
                path,
                "write",
                "simulated one-time inbox storage failure",
            )
            .into());
        }
        self.inner.coordinate_write(path, accessor)
    }

    fn coordinate_move(
        &self,
        source: &std::path::Path,
        destination: &std::path::Path,
        accessor: &mut dyn FnMut(&std::path::Path, &std::path::Path) -> Result<()>,
    ) -> Result<()> {
        self.inner.coordinate_move(source, destination, accessor)
    }
}

impl PauseOnDirectoryReadProvider {
    fn new(
        directory: PathBuf,
    ) -> (
        Arc<Self>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        (
            Arc::new(Self {
                inner: MockQueueFileProvider::default(),
                directory,
                armed: AtomicBool::new(false),
                read_started: started_tx,
                release_read: StdMutex::new(release_rx),
            }),
            started_rx,
            release_tx,
        )
    }

    fn arm(&self) {
        self.armed.store(true, AtomicOrdering::SeqCst);
    }
}

impl QueueFileProvider for PauseOnDirectoryReadProvider {
    fn coordinate_read(
        &self,
        path: &std::path::Path,
        accessor: &mut dyn FnMut(&std::path::Path) -> Result<()>,
    ) -> Result<()> {
        if path == self.directory && self.armed.swap(false, AtomicOrdering::SeqCst) {
            let _ = self.read_started.send(());
            self.release_read
                .lock()
                .expect("read release lock should remain healthy")
                .recv_timeout(Duration::from_secs(5))
                .map_err(|error| {
                    anyhow::anyhow!("timed out waiting to resume recovery: {error}")
                })?;
        }
        self.inner.coordinate_read(path, accessor)
    }

    fn coordinate_write(
        &self,
        path: &std::path::Path,
        accessor: &mut dyn FnMut(&std::path::Path) -> Result<()>,
    ) -> Result<()> {
        self.inner.coordinate_write(path, accessor)
    }

    fn coordinate_move(
        &self,
        source: &std::path::Path,
        destination: &std::path::Path,
        accessor: &mut dyn FnMut(&std::path::Path, &std::path::Path) -> Result<()>,
    ) -> Result<()> {
        self.inner.coordinate_move(source, destination, accessor)
    }
}

pub(super) async fn spawn_fake_telegram_api() -> (
    TelegramClient,
    mpsc::UnboundedReceiver<FakeTelegramRequest>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake Telegram API should bind localhost");
    let address = listener
        .local_addr()
        .expect("fake Telegram API should expose its address");
    let (requests_tx, requests_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut next_message_id = 1_000_i64;
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => return Ok(()),
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted.context("fake Telegram API accept failed")?;
                    let request = read_fake_telegram_request(&mut stream).await?;
                    let response = fake_telegram_response(&request, &mut next_message_id);
                    let _ = requests_tx.send(request);
                    stream.write_all(response.as_bytes()).await
                        .context("fake Telegram API response write failed")?;
                }
            }
        }
    });
    (
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            format!("http://{address}"),
        ),
        requests_rx,
        shutdown_tx,
        server,
    )
}

async fn read_fake_http_request(stream: &mut TcpStream) -> Result<Option<FakeTelegramRequest>> {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0_u8; 4_096];
        let read = stream
            .read(&mut chunk)
            .await
            .context("fake HTTP request read failed")?;
        if read == 0 {
            if bytes.is_empty() {
                return Ok(None);
            }
            anyhow::bail!("fake HTTP request ended before headers");
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        if bytes.len() > 64 * 1024 {
            anyhow::bail!("fake HTTP request headers were too large");
        }
    };
    let headers = std::str::from_utf8(&bytes[..header_end])
        .context("fake HTTP request headers were not UTF-8")?;
    let request_line = headers
        .lines()
        .next()
        .context("fake HTTP request line was missing")?;
    let request_path = request_line
        .split_whitespace()
        .nth(1)
        .context("fake HTTP request path was missing")?
        .to_string();
    let mut method = request_path
        .split('?')
        .next()
        .context("fake HTTP request target was missing")?
        .rsplit('/')
        .next()
        .filter(|method| !method.is_empty())
        .context("fake HTTP request method was missing")?
        .to_string();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then_some(value.trim())
        })
        .unwrap_or("0")
        .parse::<usize>()
        .context("fake HTTP content length was invalid")?;
    let content_type = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-type")
            .then_some(value.trim().to_ascii_lowercase())
    });
    let authorization = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then_some(value.trim().to_string())
    });
    let database_epoch = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("x-cloud-database-epoch")
            .then_some(value.trim().to_string())
    });
    let snapshot_notify_viewers = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("x-snapshot-notify-viewers")
            .then_some(value.trim().to_string())
    });
    let body_end = header_end.saturating_add(content_length);
    while bytes.len() < body_end {
        let mut chunk = [0_u8; 4_096];
        let read = stream
            .read(&mut chunk)
            .await
            .context("fake HTTP request body read failed")?;
        if read == 0 {
            anyhow::bail!("fake HTTP request ended before body");
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let body = if content_type
        .as_deref()
        .is_some_and(|value| value.starts_with("multipart/form-data"))
    {
        let body = String::from_utf8_lossy(&bytes[header_end..body_end]);
        let chat_id = body
            .split("name=\"chat_id\"\r\n\r\n")
            .nth(1)
            .and_then(|part| part.split("\r\n").next())
            .unwrap_or_default();
        serde_json::json!({"chat_id": chat_id, "multipart": true})
    } else if let Some(hash) = request_path.strip_prefix("/api/local/state/chunks/") {
        method = "state_chunk".to_string();
        serde_json::json!({
            "sha256": hash,
            "data": std::str::from_utf8(&bytes[header_end..body_end])
                .context("fake snapshot chunk should be UTF-8")?,
        })
    } else if content_length == 0 {
        serde_json::json!({})
    } else {
        serde_json::from_slice(&bytes[header_end..body_end])
            .context("fake HTTP request body was not JSON")?
    };
    Ok(Some(FakeTelegramRequest {
        method,
        body,
        authorization,
        database_epoch,
        snapshot_notify_viewers,
    }))
}

async fn read_fake_telegram_request(stream: &mut TcpStream) -> Result<FakeTelegramRequest> {
    read_fake_http_request(stream)
        .await?
        .ok_or_else(|| anyhow::anyhow!("fake HTTP request ended before headers"))
}

async fn parse_fake_http_fragment(fragment: &[u8]) -> Result<Option<FakeTelegramRequest>> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("fake HTTP fragment listener should bind")?;
    let address = listener
        .local_addr()
        .context("fake HTTP fragment listener should expose its address")?;
    let parser = tokio::spawn(async move {
        let (mut stream, _) = listener
            .accept()
            .await
            .context("fake HTTP fragment should connect")?;
        read_fake_http_request(&mut stream).await
    });
    let mut client = TcpStream::connect(address)
        .await
        .context("fake HTTP fragment client should connect")?;
    client
        .write_all(fragment)
        .await
        .context("fake HTTP fragment should be sent")?;
    drop(client);
    parser.await.context("fake HTTP parser task should join")?
}

fn fake_telegram_response(request: &FakeTelegramRequest, next_message_id: &mut i64) -> String {
    if request.method == "subtitle-test.srt" {
        let payload = "1\n00:00:00,000 --> 00:00:02,000\nHello, world!\n";
        return format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        );
    }
    let result = match request.method.as_str() {
        "getFile" if request.body["file_id"] == "subtitle-test-document" => {
            serde_json::json!({"file_path": "fixtures/subtitle-test.srt"})
        }
        "sendMessage" => {
            let message_id = *next_message_id;
            *next_message_id += 1;
            serde_json::json!({
                "message_id": message_id,
                "chat": {"id": request.body["chat_id"].as_i64().unwrap_or_default(), "type": "private"}
            })
        }
        _ => serde_json::json!(true),
    };
    let payload = serde_json::json!({"ok": true, "result": result}).to_string();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    )
}

pub(super) async fn stop_fake_telegram_api(
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<()>>,
) {
    shutdown
        .send(())
        .expect("fake Telegram API shutdown should be accepted");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("fake Telegram API should stop within timeout")
        .expect("fake Telegram API task should not panic")
        .expect("fake Telegram API should not fail");
}

pub(super) async fn spawn_fake_cloud_api(
    inbox_root: PathBuf,
    pending: Vec<CloudRequest>,
) -> (
    String,
    Arc<FakeCloudApiState>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<()>>,
) {
    spawn_fake_cloud_api_with_epoch(
        inbox_root,
        pending,
        crate::cloud::TEST_DATABASE_EPOCH.to_string(),
    )
    .await
}

fn decode_fake_chunked_snapshot(
    body: &serde_json::Value,
    chunks: &HashMap<(String, String), String>,
    epoch: &str,
) -> Result<serde_json::Value> {
    let decode_partition = |name: &str| -> Result<serde_json::Value> {
        let refs = body[name]["chunks"]
            .as_array()
            .context("chunk refs should be an array")?;
        let mut bytes = Vec::new();
        for reference in refs {
            let hash = reference["sha256"]
                .as_str()
                .context("chunk hash should be a string")?;
            let data = chunks
                .get(&(epoch.to_string(), hash.to_string()))
                .context("snapshot chunk is missing")?;
            anyhow::ensure!(
                Some(data.len() as u64) == reference["bytes"].as_u64(),
                "chunk byte count must match"
            );
            bytes.extend_from_slice(data.as_bytes());
        }
        anyhow::ensure!(
            Some(bytes.len() as u64) == body[name]["bytes"].as_u64(),
            "partition byte count must match"
        );
        serde_json::from_slice(&bytes).context("snapshot partition should be JSON")
    };
    let mut state = decode_partition("state")?;
    state["library"] = decode_partition("library")?;
    state["state_version"] = body["state_version"].clone();
    state["reported_at"] = body["reported_at"].clone();
    Ok(state)
}

pub(super) async fn spawn_fake_cloud_api_with_epoch(
    inbox_root: PathBuf,
    pending: Vec<CloudRequest>,
    database_epoch: String,
) -> (
    String,
    Arc<FakeCloudApiState>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake cloud API should bind localhost");
    let address = listener
        .local_addr()
        .expect("fake cloud API should expose its address");
    let state = Arc::new(FakeCloudApiState {
        pending: StdMutex::new(pending),
        database_epoch: StdMutex::new(database_epoch),
        rotate_epoch_to: StdMutex::new(None),
        epoch_recovery_requests: StdMutex::new(Vec::new()),
        fetch_count: AtomicUsize::new(0),
        fetch_statuses: StdMutex::new(Vec::new()),
        fetch_times: StdMutex::new(Vec::new()),
        ack_count: AtomicUsize::new(0),
        ack_request_bodies: StdMutex::new(Vec::new()),
        replace_pending_before_ack: StdMutex::new(None),
        fail_first_ack: AtomicBool::new(true),
        durable_before_ack: AtomicBool::new(false),
        inbox_root,
        state_posts: StdMutex::new(Vec::new()),
        state_bodies: StdMutex::new(Vec::new()),
        state_post_statuses: StdMutex::new(Vec::new()),
        state_post_response_headers: StdMutex::new(Vec::new()),
        state_post_pause: StdMutex::new(None),
        state_chunks: StdMutex::new(HashMap::new()),
        state_chunk_posts: AtomicUsize::new(0),
        state_chunk_statuses: StdMutex::new(Vec::new()),
    });
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
    let task_state = Arc::clone(&state);
    let server = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => return Ok(()),
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted.context("fake cloud API accept failed")?;
                    let Some(request) = read_fake_http_request(&mut stream).await? else {
                        continue;
                    };
                    let expected_authorization = format!("Bearer {TEST_CLOUD_SECRET}");
                    if request.authorization.as_deref() != Some(expected_authorization.as_str()) {
                        stream.write_all(fake_http_response(401, &serde_json::json!({"error":"unauthorized"})).as_bytes()).await?;
                        continue;
                    }
                    let decoded_chunked = if request.method == "state"
                        && request.body["format"] == "chunked-v1"
                        && request.database_epoch.as_deref() == Some(task_state.database_epoch.lock().unwrap().as_str())
                    {
                        let decoded = {
                            let epoch = task_state.database_epoch.lock().unwrap().clone();
                            let chunks = task_state.state_chunks.lock().unwrap();
                            decode_fake_chunked_snapshot(&request.body, &chunks, &epoch)
                        };
                        match decoded {
                            Ok(body) => Some(body),
                            Err(_) => {
                                task_state.state_posts.lock().unwrap().push(serde_json::json!({
                                    "status": 428, "wire_format": "chunked-v1",
                                    "state_version": request.body["state_version"],
                                }));
                                stream.write_all(fake_http_response(428, &serde_json::json!({"error":"snapshot chunks missing"})).as_bytes()).await?;
                                continue;
                            }
                        }
                    } else { None };
                    let mut response_headers = Vec::new();
                    let (status, payload) = match request.method.as_str() {
                        "state_chunk" => {
                            let epoch = task_state.database_epoch.lock().unwrap().clone();
                            if request.database_epoch.as_deref() != Some(epoch.as_str()) {
                                response_headers.push(("X-Cloud-Database-Epoch".to_string(), epoch));
                                (409, serde_json::json!({"error":"database epoch changed"}))
                            } else {
                                task_state.state_chunk_posts.fetch_add(1, AtomicOrdering::SeqCst);
                                let hash = request.body["sha256"].as_str().unwrap_or_default();
                                let data = request.body["data"].as_str().unwrap_or_default();
                                if data.len() > 32 * 1024 || format!("{:x}", Sha256::digest(data.as_bytes())) != hash {
                                    (400, serde_json::json!({"error":"chunk integrity mismatch"}))
                                } else {
                                    let status = {
                                        let mut statuses = task_state.state_chunk_statuses.lock().unwrap();
                                        if statuses.is_empty() { 200 } else { statuses.remove(0) }
                                    };
                                    if (200..300).contains(&status) {
                                        task_state.state_chunks.lock().unwrap().insert((epoch, hash.to_string()), data.to_string());
                                    }
                                    (status, serde_json::json!({"stored": (200..300).contains(&status)}))
                                }
                            }
                        }
                        "requests" => {
                            task_state.fetch_count.fetch_add(1, AtomicOrdering::SeqCst);
                            task_state
                                .fetch_times
                                .lock()
                                .expect("fake fetch-time lock should not poison")
                                .push(std::time::Instant::now());
                            let status = {
                                let mut statuses = task_state
                                    .fetch_statuses
                                    .lock()
                                    .expect("fake fetch-status lock should not poison");
                                if statuses.is_empty() {
                                    200
                                } else {
                                    statuses.remove(0)
                                }
                            };
                            let pending = task_state.pending.lock().expect("fake cloud state lock should not poison").clone();
                            let database_epoch = task_state.database_epoch
                                .lock()
                                .expect("fake database epoch lock should not poison")
                                .clone();
                            if (200..300).contains(&status) {
                                (status, serde_json::json!({"database_epoch": database_epoch, "requests": pending}))
                            } else {
                                (status, serde_json::json!({"error":"simulated backlog fetch failure"}))
                            }
                        }
                        "ack" => {
                            task_state.ack_count.fetch_add(1, AtomicOrdering::SeqCst);
                            task_state
                                .ack_request_bodies
                                .lock()
                                .expect("fake ACK request lock should not poison")
                                .push(request.body.clone());
                            let receipts = request.body["receipts"]
                                .as_array()
                                .context("ACK body should contain receipt identities")?
                                .clone();
                            let replacement = task_state
                                .replace_pending_before_ack
                                .lock()
                                .expect("fake ACK replacement lock should not poison")
                                .take();
                            if let Some(replacement) = replacement {
                                let mut pending = task_state
                                    .pending
                                    .lock()
                                    .expect("fake cloud state lock should not poison");
                                if let Some(current) = pending
                                    .iter_mut()
                                    .find(|current| current.seq == replacement.seq)
                                {
                                    *current = replacement;
                                }
                            }
                            let current_epoch = task_state.database_epoch
                                .lock()
                                .expect("fake database epoch lock should not poison")
                                .clone();
                            if request.database_epoch.as_deref() != Some(current_epoch.as_str()) {
                                response_headers.push(("X-Cloud-Database-Epoch".to_string(), current_epoch));
                                (409, serde_json::json!({"error":"database epoch changed"}))
                            } else {
                                let pending = task_state
                                    .pending
                                    .lock()
                                    .expect("fake cloud state lock should not poison")
                                    .clone();
                                let conflicting_seq = receipts.iter().find_map(|receipt| {
                                    let seq = receipt["seq"].as_u64()?;
                                    pending
                                        .iter()
                                        .find(|current| current.seq == seq)
                                        .filter(|current| !cloud_ack_receipt_matches_request(receipt, current))
                                        .map(|_| seq)
                                });
                                if let Some(seq) = conflicting_seq {
                                    response_headers.push((
                                        "X-Cloud-Inbox-Sequence-Conflict".to_string(),
                                        seq.to_string(),
                                    ));
                                    (409, serde_json::json!({"error":"ACK receipt identity changed"}))
                                } else {
                                    let durable = receipts.iter().all(|receipt| {
                                        let Some(seq) = receipt["seq"].as_u64() else {
                                            return false;
                                        };
                                        let Some(expected) = pending.iter().find(|item| item.seq == seq) else {
                                            return true;
                                        };
                                        let path = task_state.inbox_root
                                            .join(".telegram-video-downloader-cloud")
                                            .join("epochs")
                                            .join(&current_epoch)
                                            .join(format!("request-{seq:020}.json"));
                                        std::fs::read(path)
                                            .ok()
                                            .and_then(|bytes| serde_json::from_slice::<InboxRecord>(&bytes).ok())
                                            .is_some_and(|record| {
                                                record.request == *expected
                                                    && cloud_ack_receipt_matches_request(receipt, &record.request)
                                            })
                                    });
                                    task_state.durable_before_ack.store(durable, AtomicOrdering::SeqCst);
                                    if !durable {
                                        (409, serde_json::json!({"error":"request was not durable before ACK"}))
                                    } else if task_state.fail_first_ack.swap(false, AtomicOrdering::SeqCst) {
                                        // Simulate a lost/failed ACK response while leaving the backlog
                                        // available for at-least-once redelivery on the next GET.
                                        (503, serde_json::json!({"error":"simulated lost ACK"}))
                                    } else {
                                        let mut pending = task_state.pending.lock().expect("fake cloud state lock should not poison");
                                        pending.retain(|current| !receipts.iter().any(|receipt| {
                                            cloud_ack_receipt_matches_request(receipt, current)
                                        }));
                                        (200, serde_json::json!({"ok":true}))
                                    }
                                }
                            }
                        }
                        "state" => {
                            let current_epoch = task_state.database_epoch
                                .lock()
                                .expect("fake database epoch lock should not poison")
                                .clone();
                            if request.database_epoch.as_deref() != Some(current_epoch.as_str()) {
                                response_headers.push(("X-Cloud-Database-Epoch".to_string(), current_epoch));
                                (409, serde_json::json!({"error":"database epoch changed"}))
                            } else {
                            let wire_format = request.body["format"].as_str().unwrap_or("legacy");
                            let state_body = if let Some(body) = decoded_chunked {
                                body
                            } else if wire_format == "prepared-v1" {
                                let mut body: serde_json::Value = serde_json::from_str(
                                    request.body["state_json"].as_str()
                                        .context("prepared state partition should be a string")?
                                ).context("prepared state partition should parse")?;
                                body["library"] = serde_json::from_str(
                                    request.body["library_json"].as_str()
                                        .context("prepared library partition should be a string")?
                                ).context("prepared library partition should parse")?;
                                body["state_version"] = request.body["state_version"].clone();
                                body["reported_at"] = request.body["reported_at"].clone();
                                body
                            } else {
                                request.body.clone()
                            };
                            let library = &state_body["library"];
                            let mut content = state_body.clone();
                            if let Some(content) = content.as_object_mut() {
                                content.remove("reported_at");
                                content.remove("state_version");
                            }
                            let content_hash = format!(
                                "{:x}",
                                Sha256::digest(
                                    serde_json::to_vec(&content)
                                        .context("fake state content should serialize")?
                                )
                            );
                            let mut stable_content = content.clone();
                            if let Some(descriptors) =
                                stable_content["library"]["libraries"].as_array_mut()
                            {
                                for descriptor in descriptors {
                                    if let Some(fields) = descriptor.as_object_mut() {
                                        fields.remove("free_bytes");
                                    }
                                }
                            }
                            let stable_content_hash = format!(
                                "{:x}",
                                Sha256::digest(
                                    serde_json::to_vec(&stable_content)
                                        .context("normalized fake state should serialize")?
                                )
                            );
                            let state_field_hashes = content
                                .as_object()
                                .map(|fields| {
                                    fields
                                        .iter()
                                        .map(|(key, value)| {
                                            let encoded = serde_json::to_vec(value)
                                                .context("fake state field should serialize")?;
                                            let hash = format!("{:x}", Sha256::digest(encoded));
                                            Ok((
                                                key.clone(),
                                                serde_json::Value::String(hash),
                                            ))
                                        })
                                        .collect::<Result<serde_json::Map<String, serde_json::Value>>>()
                                })
                                .transpose()?
                                .unwrap_or_default();
                            let library_hash = format!("{:x}", Sha256::digest(
                                serde_json::to_vec(library).context("fake state library should serialize")?
                            ));
                            let library_descriptor_status = library["libraries"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|descriptor| {
                                    let snapshot = descriptor.get("snapshot")
                                        .filter(|value| value.is_object())
                                        .or_else(|| (descriptor["id"] == library["default_library_id"]).then_some(library));
                                    serde_json::json!({
                                    "id": descriptor["id"],
                                    "availability": descriptor["availability"],
                                    "media_count": descriptor["media_count"],
                                    "scanned_at": descriptor["scanned_at"],
                                    "free_bytes": descriptor["free_bytes"],
                                    "incomplete_task_count": descriptor["incomplete_task_count"],
                                    "staging_bytes": descriptor["staging_bytes"],
                                    "has_nested_snapshot": descriptor.get("snapshot").is_some(),
                                    "snapshot_ready": snapshot.and_then(|value| value.get("ready")),
                                    "snapshot_incomplete": snapshot.and_then(|value| value.get("incomplete")),
                                })})
                                .collect::<Vec<_>>();
                            let operations = &state_body["operations"];
                            let operations_bytes = serde_json::to_vec(operations)
                                .context("fake state operations should serialize")?;
                            let operation_hash = format!("{:x}", Sha256::digest(&operations_bytes));
                            let operation_count = operations.as_array().map_or(0, Vec::len);
                            let library_items = library["items"].as_array().cloned().unwrap_or_default();
                            let library_categories = library["categories"].as_array().cloned().unwrap_or_default();
                            let library_warnings = library["warnings"]
                                .as_array()
                                .map(|warnings| warnings.as_slice())
                                .unwrap_or(&[]);
                            let library_warning_sample = library_warnings.iter().take(2).cloned().collect::<Vec<_>>();
                            let library_items_hash = format!("{:x}", Sha256::digest(
                                serde_json::to_vec(&library_items).context("fake library items should serialize")?
                            ));
                            let library_category_bytes = serde_json::to_vec(&library["categories"])
                                .context("fake library categories should serialize")?
                                .len();
                            let library_warning_bytes = serde_json::to_vec(&library["warnings"])
                                .context("fake library warnings should serialize")?
                                .len();
                            let tasks = state_body["tasks"].clone();
                            task_state
                                .state_bodies
                                .lock()
                                .expect("fake state body lock should not poison")
                                .push(state_body.clone());
                            let status = {
                                let mut statuses = task_state.state_post_statuses
                                    .lock()
                                    .expect("fake state status lock should not poison");
                                if statuses.is_empty() { 200 } else { statuses.remove(0) }
                            };
                            let summary = serde_json::json!({
                                "status": status,
                                "snapshot_notify_viewers": request.snapshot_notify_viewers,
                                "wire_format": wire_format,
                                "state_version": state_body["state_version"],
                                "reported_at": state_body["reported_at"],
                                "revision": state_body["revision"],
                                "content_hash": content_hash,
                                "stable_content_hash": stable_content_hash,
                                "state_field_hashes": state_field_hashes,
                                "library_hash": library_hash,
                                "library_descriptor_status": library_descriptor_status,
                                "library_ready": library["ready"],
                                "library_incomplete": library["incomplete"],
                                "library_warnings": library_warning_sample,
                                "library_scan_warning": library["scan_warning"],
                                "library_scanned_at": library["scanned_at"],
                                "library_item_count": library_items.len(),
                                "library_items_hash": library_items_hash,
                                "library_category_count": library_categories.len(),
                                "library_category_bytes": library_category_bytes,
                                "library_categories_are_fixture_paths": library_categories.iter().all(|category| {
                                    category.as_str().is_some_and(|path| {
                                        path.starts_with("category-")
                                            && path.len() == 512
                                            && path.as_bytes().get(13..).is_some_and(|suffix| {
                                                suffix.iter().all(|byte| *byte == b'x')
                                            })
                                    })
                                }),
                                "library_warning_count": library_warnings.len(),
                                "library_warning_bytes": library_warning_bytes,
                                "library_category_omission_summary": library_warnings.iter().any(|warning| {
                                    warning.as_str().is_some_and(|text| text.contains("category path(s)"))
                                }),
                                "library_warning_compaction_summary": library_warnings.iter().any(|warning| {
                                    warning.as_str().is_some_and(|text| text.contains("warning(s)"))
                                }),
                                "operation_count": operation_count,
                                "operation_hash": operation_hash,
                                "operation_bytes": operations_bytes.len(),
                                "tasks": tasks,
                            });
                            task_state.state_posts
                                .lock()
                                .expect("fake state post lock should not poison")
                                .push(summary);
                            let pause = task_state
                                .state_post_pause
                                .lock()
                                .expect("fake state pause lock should not poison")
                                .take();
                            if let Some((observed_tx, resume_rx)) = pause {
                                let _ = observed_tx.send(());
                                resume_rx
                                    .await
                                    .context("test should release the paused fake state post")?;
                            }
                            let payload = if (200..300).contains(&status) {
                                serde_json::json!({"ok":true})
                            } else {
                                serde_json::json!({"error":"simulated state post failure"})
                            };
                            (status, payload)
                            }
                        }
                        "rotate-on-conflict" => {
                            task_state
                                .epoch_recovery_requests
                                .lock()
                                .expect("fake epoch recovery lock should not poison")
                                .push(request.body.clone());
                            let current_epoch = task_state
                                .database_epoch
                                .lock()
                                .expect("fake database epoch lock should not poison")
                                .clone();
                            let seq = request.body["seq"].as_u64();
                            let pending_matches = seq.is_some_and(|seq| {
                                task_state
                                    .pending
                                    .lock()
                                    .expect("fake cloud state lock should not poison")
                                    .iter()
                                    .any(|pending| {
                                        pending.seq == seq
                                            && Some(pending.kind.as_str())
                                                == request.body["kind"].as_str()
                                            && Some(pending.created_at)
                                                == request.body["created_at"].as_u64()
                                            && pending
                                                .extra
                                                .get("request_id")
                                                .and_then(serde_json::Value::as_str)
                                                == request.body["request_id"].as_str()
                                            && pending
                                                .extra
                                                .get("payload_hash")
                                                .and_then(serde_json::Value::as_str)
                                                == request.body["payload_hash"].as_str()
                                    })
                            });
                            let next_epoch = task_state
                                .rotate_epoch_to
                                .lock()
                                .expect("fake epoch rotation lock should not poison")
                                .clone();
                            if request.database_epoch.as_deref() != Some(current_epoch.as_str())
                                || !pending_matches
                            {
                                response_headers.push((
                                    "X-Cloud-Database-Epoch".to_string(),
                                    current_epoch,
                                ));
                                (409, serde_json::json!({"error":"epoch rotation CAS did not match"}))
                            } else if let Some(next_epoch) = next_epoch {
                                *task_state
                                    .database_epoch
                                    .lock()
                                    .expect("fake database epoch lock should not poison") =
                                    next_epoch.clone();
                                (200, serde_json::json!({"rotated":true,"database_epoch":next_epoch}))
                            } else {
                                (409, serde_json::json!({"error":"epoch rotation was not configured"}))
                            }
                        }
                        _ => (404, serde_json::json!({"error":"not found"})),
                    };
                    if request.method == "state" && response_headers.is_empty() {
                        let mut headers = task_state.state_post_response_headers
                            .lock()
                            .expect("fake state response header lock should not poison");
                        if !headers.is_empty() { response_headers = headers.remove(0); }
                    }
                    stream.write_all(fake_http_response_with_headers(status, &payload, &response_headers).as_bytes()).await
                        .context("fake cloud API response write failed")?;
                }
            }
        }
    });
    (format!("http://{address}/"), state, shutdown_tx, server)
}

fn fake_http_response(status: u16, payload: &serde_json::Value) -> String {
    fake_http_response_with_headers(status, payload, &[])
}

async fn read_fake_bilibili_request(stream: &mut TcpStream) -> Result<String> {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).await?;
        anyhow::ensure!(read > 0, "fake Bilibili request ended before headers");
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        anyhow::ensure!(bytes.len() <= 64 * 1024, "fake Bilibili headers too large");
    };
    let headers = std::str::from_utf8(&bytes[..header_end])?.to_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then_some(value.trim())
        })
        .unwrap_or("0")
        .parse::<usize>()?;
    let body_end = header_end.saturating_add(content_length);
    while bytes.len() < body_end {
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).await?;
        anyhow::ensure!(read > 0, "fake Bilibili request ended before body");
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_string())
}

fn fake_bilibili_request_path(request_target: &str) -> &str {
    request_target
        .split_once('?')
        .map_or(request_target, |(path, _)| path)
}

fn fake_bilibili_query_has_parameter(
    request_target: &str,
    parameter: &str,
    expected_value: Option<&str>,
) -> bool {
    request_target.split_once('?').is_some_and(|(_, query)| {
        query.split('&').any(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            name == parameter && expected_value.is_none_or(|expected| value == expected)
        })
    })
}

#[test]
fn fake_bilibili_auth_routes_strip_query_and_validate_web_qr_parameters() {
    let generate = "/x/passport-login/web/qrcode/generate?source=main-fe-header";
    assert_eq!(
        fake_bilibili_request_path(generate),
        "/x/passport-login/web/qrcode/generate"
    );
    assert!(fake_bilibili_request_path(generate).ends_with("/qrcode/generate"));
    assert!(fake_bilibili_query_has_parameter(
        generate,
        "source",
        Some("main-fe-header")
    ));

    let poll = "/x/passport-login/web/qrcode/poll?qrcode_key=synthetic&source=main-fe-header";
    assert_eq!(
        fake_bilibili_request_path(poll),
        "/x/passport-login/web/qrcode/poll"
    );
    assert!(fake_bilibili_request_path(poll).ends_with("/qrcode/poll"));
    assert!(fake_bilibili_query_has_parameter(poll, "qrcode_key", None));
    assert!(fake_bilibili_query_has_parameter(
        poll,
        "source",
        Some("main-fe-header")
    ));
    assert!(
        !fake_bilibili_request_path("/other?next=/x/passport-login/web/qrcode/poll")
            .ends_with("/qrcode/poll")
    );
}

pub(super) async fn spawn_fake_bilibili_auth_api(
    web_poll_responses: Vec<serde_json::Value>,
    tv_poll_responses: Vec<serde_json::Value>,
    pause_at_tv_polls: &[usize],
    pause_at_web_polls: &[usize],
) -> (
    String,
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedSender<String>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake Bilibili API should bind localhost");
    let address = listener
        .local_addr()
        .expect("fake Bilibili API should expose its address");
    let (poll_tx, poll_rx) = mpsc::unbounded_channel();
    let (poll_response_written_tx, poll_response_written_rx) = mpsc::unbounded_channel();
    let (release_tx, mut release_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
    let pause_at_tv_polls = pause_at_tv_polls.iter().copied().collect::<HashSet<_>>();
    let pause_at_web_polls = pause_at_web_polls.iter().copied().collect::<HashSet<_>>();
    let server = tokio::spawn(async move {
        let mut web_poll_index = 0_usize;
        let mut tv_poll_index = 0_usize;
        loop {
            let accepted = tokio::select! {
                _ = &mut shutdown_rx => return Ok(()),
                accepted = listener.accept() => accepted.context("fake Bilibili API accept failed")?,
            };
            let (mut stream, _) = accepted;
            let request_target = read_fake_bilibili_request(&mut stream).await?;
            let path = fake_bilibili_request_path(&request_target);
            let mut poll_response_written_event = None;
            let payload = if path.ends_with("/qrcode/auth_code") {
                let _ = poll_tx.send("tv:ticket".to_string());
                serde_json::json!({
                    "code": 0,
                    "data": {
                        "url": TEST_BILIBILI_QR_SENTINEL,
                        "auth_code": TEST_BILIBILI_QR_SENTINEL,
                        "cookie": TEST_BILIBILI_COOKIE_SENTINEL
                    }
                })
            } else if path.ends_with("/qrcode/generate") {
                let event = if fake_bilibili_query_has_parameter(
                    &request_target,
                    "source",
                    Some("main-fe-header"),
                ) {
                    "web:ticket"
                } else {
                    "web:ticket:invalid_query"
                };
                let _ = poll_tx.send(event.to_string());
                serde_json::json!({
                    "code": 0,
                    "data": {
                        "url": TEST_BILIBILI_QR_SENTINEL,
                        "qrcode_key": TEST_BILIBILI_QR_SENTINEL,
                        "cookie": TEST_BILIBILI_COOKIE_SENTINEL
                    }
                })
            } else if path.ends_with("/qrcode/poll") {
                if path.contains("/web/") {
                    web_poll_index = web_poll_index.saturating_add(1);
                    let event =
                        if fake_bilibili_query_has_parameter(&request_target, "qrcode_key", None)
                            && fake_bilibili_query_has_parameter(
                                &request_target,
                                "source",
                                Some("main-fe-header"),
                            )
                        {
                            format!("web:{web_poll_index}")
                        } else {
                            format!("web:{web_poll_index}:invalid_query")
                        };
                    let _ = poll_tx.send(event.clone());
                    poll_response_written_event = Some(event.clone());
                    if pause_at_web_polls.contains(&web_poll_index) {
                        tokio::select! {
                            _ = &mut shutdown_rx => return Ok(()),
                            released = release_rx.recv() => {
                                anyhow::ensure!(released.as_deref() == Some(event.as_str()), "fake Bilibili poll release did not match its paused request");
                            }
                        }
                    }
                    web_poll_responses
                        .get(web_poll_index.saturating_sub(1))
                        .or_else(|| web_poll_responses.last())
                        .cloned()
                        .unwrap_or_else(|| {
                            serde_json::json!({
                                "code": 0,
                                "data": {"code": 86038, "message": "expired"}
                            })
                        })
                } else {
                    tv_poll_index = tv_poll_index.saturating_add(1);
                    let event = format!("tv:{tv_poll_index}");
                    let _ = poll_tx.send(event.clone());
                    poll_response_written_event = Some(event.clone());
                    if pause_at_tv_polls.contains(&tv_poll_index) {
                        tokio::select! {
                            _ = &mut shutdown_rx => return Ok(()),
                            released = release_rx.recv() => {
                                anyhow::ensure!(released.as_deref() == Some(event.as_str()), "fake Bilibili poll release did not match its paused request");
                            }
                        }
                    }
                    tv_poll_responses
                        .get(tv_poll_index.saturating_sub(1))
                        .or_else(|| tv_poll_responses.last())
                        .cloned()
                        .unwrap_or_else(|| {
                            serde_json::json!({
                                "code": 86038,
                                "message": "expired"
                            })
                        })
                }
            } else {
                serde_json::json!({"code": -1, "message": "unsupported fake endpoint"})
            };
            let response = fake_http_response(200, &payload);
            // A cancelled request can close its side before this delayed mock response is released.
            if stream.write_all(response.as_bytes()).await.is_ok()
                && let Some(event) = poll_response_written_event
            {
                let _ = poll_response_written_tx.send(event);
            }
        }
    });
    (
        format!("http://{address}"),
        poll_rx,
        poll_response_written_rx,
        release_tx,
        shutdown_tx,
        server,
    )
}

pub(super) async fn stop_fake_bilibili_api(
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<()>>,
) {
    shutdown
        .send(())
        .expect("fake Bilibili API shutdown should be accepted");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("fake Bilibili API should stop within timeout")
        .expect("fake Bilibili API task should not panic")
        .expect("fake Bilibili API should not fail");
}

// Synthetic catalog joey-private-v3: access-b (QR ticket), bearer-a (cookie marker),
// access-a (TV access key), and access-expired (sanitized error marker).
pub(super) const TEST_BILIBILI_QR_SENTINEL: &str = "codex_synth_v1_access_b";
pub(super) const TEST_BILIBILI_COOKIE_SENTINEL: &str = "codex_synth_v1_bearer_a";
pub(super) const TEST_BILIBILI_TV_ACCESS_KEY: &str = "codex_synth_v1_access_a";
pub(super) const TEST_BILIBILI_ERROR_TOKEN: &str = "codex_synth_v1_access_expired";

fn fake_http_response_with_headers(
    status: u16,
    payload: &serde_json::Value,
    headers: &[(String, String)],
) -> String {
    let payload = payload.to_string();
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let extra_headers = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect::<String>();
    format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{extra_headers}\r\n{payload}",
        payload.len()
    )
}

pub(super) async fn stop_fake_cloud_api(
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<()>>,
) {
    shutdown
        .send(())
        .expect("fake cloud API shutdown should be accepted");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("fake cloud API should stop within timeout")
        .expect("fake cloud API task should not panic")
        .expect("fake cloud API should not fail");
}

#[tokio::test]
async fn fake_cloud_api_continues_after_empty_cancelled_connection() {
    let root = temp_cloud_bot_dir("fake-cloud-empty-cancel");
    let (cloud_base_url, _cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api(root.clone(), Vec::new()).await;
    let address = cloud_base_url
        .strip_prefix("http://")
        .and_then(|url| url.strip_suffix('/'))
        .expect("fake cloud URL should contain a local socket address")
        .parse::<std::net::SocketAddr>()
        .expect("fake cloud URL should contain a valid socket address");
    let cancelled = TcpStream::connect(address)
        .await
        .expect("empty cancellation connection should be accepted");
    drop(cancelled);

    let client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("fake cloud client should use localhost");
    let requests = client
        .fetch_requests()
        .await
        .expect("fake cloud server should keep serving after empty cancellation");
    assert!(requests.is_empty());

    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn fake_http_parser_rejects_nonempty_truncated_headers_and_bodies() {
    let header_error = match parse_fake_http_fragment(b"GET /requests HTTP/1.1\r\nHost:").await {
        Ok(_) => panic!("a nonempty truncated header must remain an error"),
        Err(error) => error,
    };
    assert!(format!("{header_error:#}").contains("ended before headers"));

    let body_error = match parse_fake_http_fragment(
        b"POST /state HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\n{}",
    )
    .await
    {
        Ok(_) => panic!("a truncated request body must remain an error"),
        Err(error) => error,
    };
    assert!(format!("{body_error:#}").contains("ended before body"));
}

#[allow(clippy::result_large_err)]
async fn spawn_fake_cloud_websocket_api(
    inbox_root: PathBuf,
    websocket_request: CloudRequest,
    backlog: Vec<CloudRequest>,
    fetch_status: u16,
    block_first_ack: bool,
) -> (
    String,
    Arc<StdMutex<Vec<String>>>,
    oneshot::Receiver<(bool, Vec<u64>)>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake cloud WebSocket API should bind localhost");
    let address = listener
        .local_addr()
        .expect("fake cloud WebSocket API should expose its address");
    let events = Arc::new(StdMutex::new(Vec::new()));
    let server_events = Arc::clone(&events);
    let (ack_seen_tx, ack_seen_rx) = oneshot::channel();
    let (release_ack_tx, release_ack_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (websocket_stream, _) = listener
            .accept()
            .await
            .context("fake cloud WebSocket accept failed")?;
        let control_header = Arc::new(StdMutex::new(None));
        let observed_header = Arc::clone(&control_header);
        let mut socket =
            tokio_tungstenite::accept_hdr_async(
                websocket_stream,
                move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                      response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                *observed_header
                    .lock()
                    .expect("WebSocket header capture should not poison") = request
                    .headers()
                    .get("X-Cloud-Snapshot-Control")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                Ok(response)
                },
            )
            .await
            .context("fake cloud WebSocket handshake failed")?;
        anyhow::ensure!(
            control_header
                .lock()
                .expect("WebSocket header capture should not poison")
                .as_deref()
                == Some("v1"),
            "Mac WebSocket must opt in to snapshot control frames"
        );
        server_events
            .lock()
            .expect("fake cloud event lock should not poison")
            .push(format!("ws_frame:{}", websocket_request.seq));
        socket
            .send(WsMessage::Text(
                serde_json::to_string(&websocket_request)
                    .context("WebSocket request should serialize")?
                    .into(),
            ))
            .await
            .context("fake cloud WebSocket request send failed")?;

        let (mut request_stream, _) = listener
            .accept()
            .await
            .context("fake cloud REST request accept failed")?;
        let request = read_fake_telegram_request(&mut request_stream).await?;
        anyhow::ensure!(
            request.method == "requests",
            "receiver should fetch REST backlog before ACK"
        );
        let expected_authorization = format!("Bearer {TEST_CLOUD_SECRET}");
        anyhow::ensure!(
            request.authorization.as_deref() == Some(expected_authorization.as_str()),
            "REST backlog fetch should use local bearer authorization"
        );
        server_events
            .lock()
            .expect("fake cloud event lock should not poison")
            .push(format!("fetch:{fetch_status}"));
        let payload = if (200..300).contains(&fetch_status) {
            serde_json::json!({
                "database_epoch": crate::cloud::TEST_DATABASE_EPOCH,
                "requests": &backlog
            })
        } else {
            serde_json::json!({"error":"simulated backlog fetch failure"})
        };
        request_stream
            .write_all(fake_http_response(fetch_status, &payload).as_bytes())
            .await
            .context("fake cloud REST response write failed")?;
        drop(request_stream);
        if !(200..300).contains(&fetch_status) {
            let _ = socket.send(WsMessage::Close(None)).await;
            return Ok(());
        }

        let mut expected_ack_seqs = backlog
            .iter()
            .map(|request| request.seq)
            .collect::<Vec<_>>();
        expected_ack_seqs.sort_unstable();
        let mut ack_seen_tx = Some(ack_seen_tx);
        if !expected_ack_seqs.is_empty() {
            let (mut ack_stream, _) = listener
                .accept()
                .await
                .context("fake cloud ACK accept failed")?;
            let ack = read_fake_telegram_request(&mut ack_stream).await?;
            anyhow::ensure!(
                ack.method == "ack",
                "reconciliation should ACK the durable REST page"
            );
            anyhow::ensure!(
                ack.authorization.as_deref() == Some(expected_authorization.as_str()),
                "ACK should use local bearer authorization"
            );
            anyhow::ensure!(
                ack.database_epoch.as_deref() == Some(crate::cloud::TEST_DATABASE_EPOCH),
                "ACK must be scoped to the bound Cloud database epoch"
            );
            let receipts = ack.body["receipts"]
                .as_array()
                .context("ACK body should contain receipt identities")?;
            let mut acknowledged_requests = backlog.clone();
            acknowledged_requests.sort_by_key(|request| request.seq);
            anyhow::ensure!(
                receipts.len() == acknowledged_requests.len()
                    && receipts
                        .iter()
                        .zip(&acknowledged_requests)
                        .all(|(receipt, request)| cloud_ack_receipt_matches_request(
                            receipt, request
                        ),),
                "ACK must cover the authoritative REST page before accepting the WebSocket frame"
            );
            let durable = acknowledged_requests.iter().all(|request| {
                let path = runtime_test_request_path(
                    &inbox_root,
                    crate::cloud::TEST_DATABASE_EPOCH,
                    request.seq,
                );
                std::fs::read(path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<InboxRecord>(&bytes).ok())
                    .is_some_and(|record| record.request == *request)
            });
            anyhow::ensure!(durable, "every request must be durable before its page ACK");
            let seqs = acknowledged_requests
                .iter()
                .map(|request| request.seq)
                .collect::<Vec<_>>();
            server_events
                .lock()
                .expect("fake cloud event lock should not poison")
                .push(format!(
                    "ack:{}",
                    seqs.iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            if let Some(ack_seen_tx) = ack_seen_tx.take() {
                let _ = ack_seen_tx.send((durable, seqs));
            }
            if block_first_ack {
                release_ack_rx
                    .await
                    .context("test should release the first REST backlog ACK")?;
            }
            ack_stream
                .write_all(fake_http_response(200, &serde_json::json!({"ok":true})).as_bytes())
                .await
                .context("fake cloud ACK response write failed")?;
        }
        socket
            .send(WsMessage::Close(None))
            .await
            .context("fake cloud WebSocket close failed")?;
        Ok(())
    });
    (
        format!("http://{address}/"),
        events,
        ack_seen_rx,
        release_ack_tx,
        server,
    )
}

pub(super) async fn wait_for_state_posts(
    state: &Arc<FakeCloudApiState>,
    count: usize,
) -> Vec<serde_json::Value> {
    let observed = Arc::new(AtomicUsize::new(0));
    let observed_during_wait = Arc::clone(&observed);
    let result = tokio::time::timeout(Duration::from_secs(30), async move {
        loop {
            let posts = state
                .state_posts
                .lock()
                .expect("fake state post lock should not poison")
                .clone();
            observed_during_wait.store(posts.len(), AtomicOrdering::SeqCst);
            if posts.len() >= count {
                return posts;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    result.unwrap_or_else(|_| {
        panic!(
            "fake cloud API should receive {count} state posts; observed {}",
            observed.load(AtomicOrdering::SeqCst)
        )
    })
}

fn empty_cloud_test_library_snapshot(revision: &str) -> LibrarySnapshot {
    LibrarySnapshot {
        revision: revision.to_string(),
        scanned_at: 1_790_000_000,
        root_label: "videos".to_string(),
        items: Vec::new(),
        categories: Vec::new(),
        warnings: Vec::new(),
    }
}

pub(super) fn temp_cloud_bot_dir(label: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be available")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "telegram-video-downloader-cloud-bot-{label}-{unique}"
    ))
}

pub(super) fn open_runtime_test_inbox(root: &Path) -> Result<CloudInbox> {
    CloudInbox::open_for_epoch(root, crate::cloud::TEST_DATABASE_EPOCH)
}

pub(super) fn cloud_test_root_binding(queue: &QueueManager, library_id: &str) -> String {
    queue
        .registry_snapshot()
        .expect("library registry should load")
        .libraries
        .into_iter()
        .find(|library| library.id == library_id)
        .and_then(|library| library.root_binding_token())
        .expect("registered library should have a root binding")
}

fn cloud_test_default_library_binding(queue: &QueueManager) -> (String, String) {
    let library_id = queue
        .default_video_destination()
        .expect("default video library should resolve")
        .library_id;
    let root_binding = cloud_test_root_binding(queue, &library_id);
    (library_id, root_binding)
}

fn bound_migration_preview_payload(
    queue: &QueueManager,
    source_library_id: &str,
    target_library_id: &str,
    mut options: serde_json::Value,
) -> serde_json::Value {
    let payload = options
        .as_object_mut()
        .expect("migration preview options should be a JSON object");
    payload.insert(
        "source_library_id".to_string(),
        serde_json::json!(source_library_id),
    );
    payload.insert(
        "source_root_binding".to_string(),
        serde_json::json!(cloud_test_root_binding(queue, source_library_id)),
    );
    payload.insert(
        "target_library_id".to_string(),
        serde_json::json!(target_library_id),
    );
    payload.insert(
        "target_root_binding".to_string(),
        serde_json::json!(cloud_test_root_binding(queue, target_library_id)),
    );
    options
}

async fn dispatch_download_for_test(
    runtime: &CloudBotRuntime,
    seq: u64,
    payload: serde_json::Value,
) -> CloudDispatchOutcome {
    let request = CloudRequest {
        seq,
        kind: "download_submit".to_string(),
        payload,
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    media_library_bot::dispatch(runtime, &request)
        .await
        .expect("download_submit should be handled")
        .expect("download_submit should return an outcome")
}

fn queue_index_contents(root: &Path) -> Vec<u8> {
    fs::read(root.join(".telegram-video-downloader-queue/index.json"))
        .expect("queue index should be readable")
}

fn queue_history_contains(queue: &QueueManager, chat_id: i64, task_id: &str) -> bool {
    let page_count = queue
        .page_count(chat_id, true)
        .expect("completed task history page count should load");
    (0..page_count).any(|page| {
        queue
            .list(chat_id, true, page)
            .expect("completed task history page should load")
            .iter()
            .any(|record| record.id == task_id)
    })
}

fn publish_task_record_as_legacy_media_sidecar(video_root: &Path, task_id: &str) -> PathBuf {
    let index_path = video_root.join(".telegram-video-downloader-queue/index.json");
    let mut index: serde_json::Value = serde_json::from_slice(&queue_index_contents(video_root))
        .expect("queue index should decode for the legacy sidecar fixture");
    let indexed_path = PathBuf::from(
        index["tasks"][task_id]["record_path"]
            .as_str()
            .expect("task index should store its record path"),
    );
    assert!(
        !indexed_path.is_absolute(),
        "current queue fixture paths should be root-relative"
    );
    let source_path = video_root.join(indexed_path);
    let sidecar_path = video_root
        .join(task_id)
        .join(format!(".telegram-video-downloader-task-{task_id}.json"));
    fs::rename(&source_path, &sidecar_path)
        .expect("completed task record should move beside its published media");
    let relative_sidecar_path = sidecar_path
        .strip_prefix(video_root)
        .expect("legacy sidecar should remain beneath the media root")
        .to_string_lossy()
        .into_owned();
    index["tasks"][task_id]["record_path"] = serde_json::json!(relative_sidecar_path);
    index["tasks"][task_id]["move_target"] = serde_json::Value::Null;
    fs::write(
        index_path,
        serde_json::to_vec(&index).expect("legacy sidecar index should encode"),
    )
    .expect("legacy sidecar path should persist in the queue index");
    sidecar_path
}

fn set_legacy_saved_location_display(video_root: &Path, task_id: &str, display: &str) {
    let index: serde_json::Value = serde_json::from_slice(&queue_index_contents(video_root))
        .expect("queue index should decode for the legacy display-path fixture");
    let record_path = index["tasks"][task_id]["record_path"]
        .as_str()
        .expect("task index should store its record path");
    let record_path = video_root.join(record_path);
    let mut record: serde_json::Value = serde_json::from_slice(
        &fs::read(&record_path).expect("legacy task record should be readable"),
    )
    .expect("legacy task record should decode");
    record["saved_location"] = serde_json::json!(display);
    fs::write(
        record_path,
        serde_json::to_vec(&record).expect("legacy task record should encode"),
    )
    .expect("legacy display path should persist in the task record");
}

fn open_runtime_test_inbox_with_file_provider(
    root: &Path,
    file_provider: Arc<dyn QueueFileProvider>,
) -> Result<CloudInbox> {
    CloudInbox::open_for_epoch_with_file_provider(
        root,
        crate::cloud::TEST_DATABASE_EPOCH,
        file_provider,
    )
}

fn runtime_test_inbox_directory(root: &Path, epoch: &str) -> PathBuf {
    root.join(".telegram-video-downloader-cloud")
        .join("epochs")
        .join(epoch)
}

fn runtime_test_request_path(root: &Path, epoch: &str, seq: u64) -> PathBuf {
    runtime_test_inbox_directory(root, epoch).join(format!("request-{seq:020}.json"))
}

pub(super) fn persisted_cloud_preview_count(video_root: &Path) -> usize {
    fs::read_dir(video_root.join(".telegram-video-downloader-library"))
        .expect("private library directory should list")
        .filter_map(std::result::Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("preview-") && name.ends_with(".json"))
        })
        .count()
}

pub(super) fn make_runtime(
    telegram: TelegramClient,
    config: AppConfig,
    queue: Arc<QueueManager>,
    inbox: Arc<CloudInbox>,
) -> CloudBotRuntime {
    CloudBotRuntime {
        bot: BotContext {
            telegram,
            config: Arc::new(config),
            job_dispatch: JobDispatch {
                download_semaphore: Arc::new(Semaphore::new(1)),
                duplicate_scan_semaphore: Arc::new(Semaphore::new(1)),
            },
            next_job_id: Arc::new(AtomicU64::new(1)),
            queue,
            queue_start_retry_delay: QUEUE_START_FILE_PROVIDER_RETRY_DELAY,
            music: None,
            torrent: None,
        },
        client: CloudClient::with_test_base_url("http://127.0.0.1:1")
            .expect("test cloud client should construct"),
        inbox,
        request_notify: Arc::new(Notify::new()),
        state_notify: Arc::new(Notify::new()),
        snapshot_refreshes: Arc::new(Mutex::new(SnapshotRefreshQueue::default())),
        viewer_interests: Arc::new(Mutex::new(BTreeMap::new())),
        websocket_writer: Arc::new(Mutex::new(None)),
        last_backlog_reconciled_at: Arc::new(Mutex::new(None)),
        last_backlog_reconciled_notify: Arc::new(Notify::new()),
        initial_library_scan_complete: Arc::new(AtomicBool::new(true)),
        initial_library_scan_notify: Arc::new(Notify::new()),
        library_snapshot: Arc::new(Mutex::new(None)),
        library_snapshots: Arc::new(Mutex::new(BTreeMap::new())),
        library_unavailable: Arc::new(Mutex::new(BTreeMap::new())),
        migrations: Arc::new(Mutex::new(BTreeMap::new())),
        migration_discovery_warnings: Arc::new(Mutex::new(
            library_migration::MigrationDiscoveryWarnings::default(),
        )),
        migration_history_reconciliation: Arc::new(Mutex::new(Default::default())),
        migration_runners: Arc::new(Mutex::new(HashSet::new())),
        library_io_gates: library_migration_bot::LibraryIoGateRegistry::default(),
        library_snapshot_operation_gates: Arc::new(Mutex::new(BTreeMap::new())),
        test_management_admission_waiting: Arc::new(Notify::new()),
        test_migration_runner_gate_waiting: Arc::new(Notify::new()),
        test_migration_runner_gate_acquired: Arc::new(Notify::new()),
        library_scan_warning: Arc::new(Mutex::new(None)),
        library_scan_publication_gate: Arc::new(Mutex::new(())),
        telegram_dispatch: Arc::new(Semaphore::new(1)),
        management_dispatch: Arc::new(Semaphore::new(1)),
        metadata_recovery_dispatch: Arc::new(Semaphore::new(1)),
        bilibili_join_dispatch: Arc::new(Semaphore::new(1)),
        active_bilibili_join_library: tokio::sync::watch::channel(None).0,
        backlog_sync_gate: Arc::new(Mutex::new(())),
        reconciliation_complete: Arc::new(AtomicBool::new(true)),
        epoch_fatal: Arc::new(CloudEpochFatal::default()),
        cloud_ready_marker_emitted: Arc::new(AtomicBool::new(false)),
        test_file_provider: None,
        test_metadata_recovery_resolver: None,
        test_danmaku_fetcher: None,
        test_library_refresh_failure: Arc::new(StdMutex::new(None)),
        test_cloud_ready_marker_emissions: Arc::new(AtomicUsize::new(0)),
    }
}

#[test]
fn web_app_button_uses_web_app_field_without_callback_data() {
    let value = serde_json::to_value(InlineKeyboardButton {
        text: "Open File Manager".to_string(),
        callback_data: String::new(),
        web_app: Some(WebAppInfo {
            url: "https://worker.example.test/file/".to_string(),
        }),
    })
    .expect("button should serialize");
    assert!(value.get("callback_data").is_none());
    assert_eq!(
        value["web_app"]["url"].as_str(),
        Some("https://worker.example.test/file/")
    );
}

#[tokio::test]
async fn settings_command_opens_the_separate_private_app_with_mock_telegram() {
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.cloud = Some(CloudConfig {
        worker_url: "https://worker.example.test/bot".to_string(),
        shared_secret: None,
        fallback_poll_seconds: 30,
    });
    handle_settings_command(&telegram, &config, 123_456_789, true)
        .await
        .expect("settings command should send the app button");
    let request = requests
        .recv()
        .await
        .expect("mock Telegram should receive the button");
    assert_eq!(request.method, "sendMessage");
    let button = &request.body["reply_markup"]["inline_keyboard"][0][0];
    assert_eq!(
        button["web_app"]["url"],
        "https://worker.example.test/bot/settings/"
    );
    assert!(button.get("callback_data").is_none());
    assert!(requests.try_recv().is_err());

    handle_settings_command(&telegram, &config, -123_456_789, false)
        .await
        .expect("group command should explain the private-chat entry");
    let group_reply = requests
        .recv()
        .await
        .expect("mock Telegram should receive the group reply");
    assert!(group_reply.body.get("reply_markup").is_none());
    assert!(
        group_reply.body["text"]
            .as_str()
            .unwrap()
            .contains("private chat")
    );
    stop_fake_telegram_api(shutdown, server).await;
}

#[test]
fn settings_command_recognizes_bot_mentions_without_matching_longer_commands() {
    assert!(is_settings_command("/settings"));
    assert!(is_settings_command("/SETTINGS@ExampleBot"));
    assert!(!is_settings_command("/settings_extra"));
    assert!(!is_settings_command("settings"));
}

pub(super) async fn run_library_management_test_request(
    runtime: &CloudBotRuntime,
    seq: u64,
    kind: &str,
    payload: serde_json::Value,
) -> InboxRecord {
    runtime
        .inbox
        .persist(CloudRequest {
            seq,
            kind: kind.to_string(),
            payload,
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("management ingress should persist before dispatch");
    runtime.request_notify.notify_one();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let record = runtime
                .inbox
                .record(seq)
                .expect("management receipt should load")
                .expect("management receipt should remain present");
            if matches!(
                record.status,
                InboxStatus::Completed | InboxStatus::Failed | InboxStatus::AwaitingConfirmation
            ) {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("management operation should reach a durable result")
}

#[tokio::test]
async fn media_library_settings_and_scoped_file_management_mock_e2e() {
    let root = temp_cloud_bot_dir("media-libraries-e2e");
    let archive = root.join("archive");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test roots should create");
    fs::create_dir_all(archive.join("Documentaries")).expect("archive should create");
    fs::write(
        config.downloads.video_dir.join("clip.mp4"),
        b"source library media",
    )
    .expect("source media should write");
    fs::write(
        config.downloads.video_dir.join("clip.nfo"),
        b"<movie><title>Source clip</title></movie>",
    )
    .expect("source metadata should write");
    fs::write(archive.join("clip.mp4"), b"different archive media")
        .expect("archive media should write");
    let queue = Arc::new(QueueManager::open(&config).expect("queue should open"));
    queue
        .create(TaskRecord::new(
            "original-target".to_string(),
            1,
            1,
            123_456_789,
            Some(123_456_789),
            0,
            JobRequest::Youtube {
                url: "https://www.youtube.com/watch?v=abcdefghijk".to_string(),
            },
        ))
        .expect("initial task should persist");
    let original_id = queue
        .default_video_destination()
        .expect("default should resolve")
        .library_id;
    let inbox =
        Arc::new(open_runtime_test_inbox(&config.downloads.video_dir).expect("inbox should open"));
    let runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));

    let registered = run_library_management_test_request(
        &runtime,
        701,
        "library_register",
        serde_json::json!({
            "name": "Archive", "path": archive, "default_category": "Documentaries",
            "set_default": false, "create_directory": false,
        }),
    )
    .await;
    assert_eq!(
        registered.status,
        InboxStatus::Completed,
        "{:?}",
        registered.error
    );
    let archive_id = queue
        .registry_snapshot()
        .unwrap()
        .libraries
        .into_iter()
        .find(|library| library.name == "Archive")
        .expect("registered library should be listed")
        .id;
    let archive_binding = queue
        .registry_snapshot()
        .unwrap()
        .libraries
        .into_iter()
        .find(|library| library.id == archive_id)
        .unwrap()
        .root_binding_token()
        .unwrap();
    let changed = run_library_management_test_request(
        &runtime,
        702,
        "library_set_default",
        serde_json::json!({
            "library_id": archive_id,
            "root_binding": archive_binding,
        }),
    )
    .await;
    assert_eq!(
        changed.status,
        InboxStatus::Completed,
        "{:?}",
        changed.error
    );
    assert_eq!(
        queue
            .task_config(&config, "original-target")
            .unwrap()
            .unwrap()
            .downloads
            .video_dir,
        config.downloads.video_dir
    );
    assert_eq!(
        queue
            .default_video_config(&config)
            .unwrap()
            .downloads
            .video_dir,
        archive.join("Documentaries"),
        "the task config keeps the registered logical root path; canonical identity is checked separately"
    );

    queue
        .create(TaskRecord::new(
            "new-default-target".to_string(),
            2,
            2,
            123_456_789,
            Some(123_456_789),
            0,
            JobRequest::Youtube {
                url: "https://www.youtube.com/watch?v=lmnopqrstuv".to_string(),
            },
        ))
        .expect("new task should persist with new default");
    assert_eq!(
        queue
            .task_config(&config, "new-default-target")
            .unwrap()
            .unwrap()
            .downloads
            .video_dir,
        archive.join("Documentaries")
    );
    let scanned = run_library_management_test_request(
        &runtime,
        703,
        "library_scan",
        serde_json::json!({
            "library_id": original_id,
        }),
    )
    .await;
    assert_eq!(
        scanned.status,
        InboxStatus::Completed,
        "{:?}",
        scanned.error
    );
    let item_id = scanned.result.unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["relative_path"] == "clip.mp4")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let original_binding = cloud_test_root_binding(&queue, &original_id);
    let preview = run_library_management_test_request(
        &runtime,
        704,
        "file_preview",
        serde_json::json!({
            "library_id": original_id, "item_ids": [item_id],
            "root_binding": original_binding,
            "target_relative_dir": "organized", "conflict": "skip",
        }),
    )
    .await;
    assert_eq!(
        preview.status,
        InboxStatus::AwaitingConfirmation,
        "{:?}",
        preview.error
    );
    let preview = preview.result.unwrap();
    assert_eq!(preview["library_id"], original_id);
    assert_eq!(preview["root_binding"], original_binding);
    let preview_receipt = runtime
        .inbox
        .record(704)
        .expect("preview receipt should be readable")
        .expect("preview receipt should exist");
    let compact_preview_result =
        crate::cloud_snapshot_budget::compact_file_preview_receipt_result(&preview_receipt)
            .expect("the saved plan should produce a bounded preview summary");
    assert!(compact_preview_result["preview"].get("items").is_none());
    assert_eq!(compact_preview_result["preview"]["metadata_patch_count"], 1);
    let mut compact_preview_receipt = preview_receipt.clone();
    compact_preview_receipt.result = Some(compact_preview_result.clone());
    assert!(
        crate::cloud_snapshot_budget::is_valid_compact_file_preview_result(
            &compact_preview_receipt
        )
    );
    runtime
        .inbox
        .update(704, |record| record.result = Some(compact_preview_result))
        .expect("compact preview summary should persist");
    let wrong = run_library_management_test_request(&runtime, 705, "file_confirm", serde_json::json!({
        "library_id": archive_id, "preview_id": preview["preview_id"], "revision": preview["revision"],
    })).await;
    assert_eq!(wrong.status, InboxStatus::Failed);
    assert!(config.downloads.video_dir.join("clip.mp4").exists());
    let confirmed = run_library_management_test_request(&runtime, 706, "file_confirm", serde_json::json!({
        "library_id": original_id, "preview_id": preview["preview_id"], "revision": preview["revision"],
    })).await;
    assert_eq!(
        confirmed.status,
        InboxStatus::Completed,
        "{:?}",
        confirmed.error
    );
    assert_eq!(
        fs::read(config.downloads.video_dir.join("organized/clip.mp4")).unwrap(),
        b"source library media"
    );
    assert!(
        config
            .downloads
            .video_dir
            .join("organized/clip.nfo")
            .exists()
    );
    assert_eq!(
        fs::read(archive.join("clip.mp4")).unwrap(),
        b"different archive media"
    );
    let removed = run_library_management_test_request(
        &runtime,
        707,
        "library_remove",
        serde_json::json!({
            "library_id": archive_id,
            "root_binding": archive_binding,
        }),
    )
    .await;
    assert_eq!(
        removed.status,
        InboxStatus::Failed,
        "dependent tasks should keep their library registered"
    );
    assert!(archive.join("clip.mp4").exists());
    let recorded = take_cloud_test_telegram_requests(&mut requests);
    assert_eq!(
        recorded
            .iter()
            .filter(|request| request.method == "sendMessage")
            .count(),
        1
    );
    assert!(
        recorded
            .iter()
            .any(|request| request.method == "editMessageText")
    );

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    let reopened =
        QueueManager::open(&config).expect("registry and both queue roots should reopen");
    assert_eq!(
        reopened
            .task_config(&config, "original-target")
            .unwrap()
            .unwrap()
            .downloads
            .video_dir,
        config.downloads.video_dir
    );
    assert_eq!(
        reopened
            .task_config(&config, "new-default-target")
            .unwrap()
            .unwrap()
            .downloads
            .video_dir,
        archive.join("Documentaries")
    );
    drop(reopened);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn media_library_dispatch_rejects_replaced_roots_and_recovers_scoped_roots() {
    let root = temp_cloud_bot_dir("media-library-root-replacement-dispatch");
    let video_root = root.join("videos");
    let archive_root = root.join("archive");
    let displaced_root = root.join("archive-displaced");
    let replacement_root = root.join("archive-replacement");
    let pdf_root = root.join("pdfs");
    let (telegram, _requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = video_root.clone();
    config.downloads.pdf_dir = pdf_root;
    config
        .ensure_runtime_dirs()
        .expect("test roots should create");
    fs::create_dir(&archive_root).expect("archive root should create");
    fs::write(archive_root.join("original.mp4"), b"original root media")
        .expect("original media should write");
    let queue = Arc::new(QueueManager::open(&config).expect("queue should open"));
    let library_id = queue
        .register_video_library("Archive", &archive_root, None, false, false)
        .expect("secondary library should register")
        .id;
    let original_binding = cloud_test_root_binding(&queue, &library_id);
    let inbox = Arc::new(open_runtime_test_inbox(&video_root).expect("test inbox should open"));
    let runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));

    let baseline = run_library_management_test_request(
        &runtime,
        781,
        "library_scan",
        serde_json::json!({"library_id": library_id}),
    )
    .await;
    assert_eq!(
        baseline.status,
        InboxStatus::Completed,
        "{:?}",
        baseline.error
    );
    let baseline_item_id = baseline.result.as_ref().unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["relative_path"] == "original.mp4")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    fs::write(archive_root.join("added-after-scan.mp4"), b"child churn")
        .expect("ordinary child churn should be allowed");
    let after_child_churn = run_library_management_test_request(
        &runtime,
        782,
        "library_scan",
        serde_json::json!({"library_id": library_id}),
    )
    .await;
    assert_eq!(
        after_child_churn.status,
        InboxStatus::Completed,
        "same-root child changes must not trip the identity guard: {:?}",
        after_child_churn.error
    );

    fs::rename(&archive_root, &displaced_root).expect("original root should be displaced");
    fs::create_dir(&archive_root).expect("replacement should occupy the registered path");
    fs::write(
        archive_root.join("replacement.mp4"),
        b"replacement root media",
    )
    .expect("replacement media should write");

    let rejected_scan = run_library_management_test_request(
        &runtime,
        783,
        "library_scan",
        serde_json::json!({"library_id": library_id}),
    )
    .await;
    assert_eq!(rejected_scan.status, InboxStatus::Failed);
    assert!(rejected_scan.error.as_deref().is_some_and(|error| {
        error.contains("unavailable") || error.contains("different root object")
    }));
    assert!(
        !archive_root
            .join(".telegram-video-downloader-library")
            .exists(),
        "rejected scan must not create library metadata on the replacement inode"
    );
    assert!(
        !archive_root
            .join(".telegram-video-downloader-queue")
            .exists(),
        "rejected scan must not initialize a queue on the replacement inode"
    );

    let rejected_preview = run_library_management_test_request(
        &runtime,
        784,
        "file_preview",
        serde_json::json!({
            "library_id": library_id,
            "root_binding": original_binding,
            "item_ids": [baseline_item_id],
            "target_relative_dir": "organized",
            "conflict": "skip",
        }),
    )
    .await;
    assert_eq!(rejected_preview.status, InboxStatus::Failed);
    assert!(rejected_preview.error.as_deref().is_some_and(|error| {
        error.contains("unavailable") || error.contains("different root object")
    }));
    assert!(
        !archive_root
            .join(".telegram-video-downloader-library")
            .exists(),
        "rejected file preview must not create preview/recovery metadata on the replacement inode"
    );
    assert!(
        !archive_root
            .join(".telegram-video-downloader-queue")
            .exists(),
        "rejected file preview must not initialize a queue on the replacement inode"
    );
    assert_eq!(
        fs::read(archive_root.join("replacement.mp4")).unwrap(),
        b"replacement root media",
        "the rejection path must leave replacement contents unchanged"
    );

    fs::rename(&archive_root, &replacement_root).expect("replacement should be moved aside");
    fs::rename(&displaced_root, &archive_root).expect("original root object should be restored");
    let recovered_scan = run_library_management_test_request(
        &runtime,
        785,
        "library_scan",
        serde_json::json!({"library_id": library_id}),
    )
    .await;
    assert_eq!(
        recovered_scan.status,
        InboxStatus::Completed,
        "restoring the same bound root should recover a scoped scan: {:?}",
        recovered_scan.error
    );
    let recovered_item_id = recovered_scan.result.as_ref().unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["relative_path"] == "original.mp4")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let recovered_preview = run_library_management_test_request(
        &runtime,
        786,
        "file_preview",
        serde_json::json!({
            "library_id": library_id,
            "root_binding": original_binding,
            "item_ids": [recovered_item_id],
            "target_relative_dir": "organized",
            "conflict": "skip",
        }),
    )
    .await;
    assert_eq!(
        recovered_preview.status,
        InboxStatus::AwaitingConfirmation,
        "scoped preview should work after the original root recovers: {:?}",
        recovered_preview.error
    );

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
fn install_mock_media_library_video_tools(root: &Path, config: &mut AppConfig) {
    use std::os::unix::fs::PermissionsExt;
    let scripts = [
        (
            "yt-dlp",
            r#"#!/bin/sh
case " $* " in
  *" --dump-json "*)
    printf '%s\n' '{"id":"abcdefghijk","title":"Library fixture","width":1280,"height":720,"vcodec":"avc1","acodec":"aac","format_id":"mock","filesize":64}'
    ;;
  *)
    printf 'synthetic media fixture\n' > 'Library fixture [abcdefghijk].mkv'
    printf '%s/Library fixture [abcdefghijk].mkv\n' "$(pwd -P)"
    ;;
esac
"#,
        ),
        (
            "ffprobe",
            r#"#!/bin/sh
printf '%s\n' '{"streams":[{"codec_type":"video","codec_name":"h264","width":1280,"height":720},{"codec_type":"audio","codec_name":"aac"}],"format":{"duration":"10","size":"24"}}'
"#,
        ),
        (
            "ffmpeg",
            r#"#!/bin/sh
for arg do
  if [ "$arg" = "-progress" ]; then
    printf '%s\n' 'frame=1' 'out_time_us=1000000' 'progress=end'
    exit 0
  fi
done
exit 0
"#,
        ),
    ];
    for (name, script) in scripts {
        let path = root.join(name);
        fs::write(&path, script).expect("mock tool should write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
            .expect("mock tool should be executable");
    }
    config.tools.yt_dlp = root.join("yt-dlp");
    config.tools.ffmpeg = root.join("ffmpeg");
}

#[tokio::test]
async fn media_library_migration_bundles_and_unfinished_choice_mock_telegram_e2e() {
    for include_tasks in [false, true] {
        let root = temp_cloud_bot_dir(if include_tasks {
            "migration-with-task"
        } else {
            "migration-without-task"
        });
        let archive = root.join("archive");
        let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
        let mut config = AppConfig::for_test();
        config.downloads.video_dir = root.join("videos");
        config.downloads.pdf_dir = root.join("pdfs");
        config.ensure_runtime_dirs().unwrap();
        fs::create_dir_all(&archive).unwrap();
        for (name, content) in [
            ("Season/01 clip.mp4", b"complete media one".as_slice()),
            (
                "Season/01 clip.nfo",
                b"<movie><title>First clip</title></movie>".as_slice(),
            ),
            ("Season/01 clip.ass", b"retained danmaku".as_slice()),
            ("Season/02 clip.mp4", b"complete media two".as_slice()),
            (
                "Season/02 clip.nfo",
                b"<movie><title>Second clip</title></movie>".as_slice(),
            ),
        ] {
            let path = config.downloads.video_dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let queue = Arc::new(QueueManager::open(&config).unwrap());
        let source = queue.default_video_destination().unwrap();
        let target = queue
            .register_video_library("Archive", &archive, None, false, false)
            .unwrap();
        let retained =
            downloader::create_test_retained_video_staging(&config.downloads.video_dir).unwrap();
        fs::write(retained.join("segment.part"), b"retained partial payload").unwrap();
        let mut failed = TaskRecord::new(
            "failed-remains-recoverable".into(),
            1,
            1,
            123_456_789,
            Some(123_456_789),
            0,
            JobRequest::Youtube {
                url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
            },
        );
        failed.status = TaskStatus::Failed;
        failed.error = Some("synthetic interrupted transfer".into());
        failed.staging_attempts.push(retained.clone());
        queue.create(failed).unwrap();
        let inbox = Arc::new(open_runtime_test_inbox(&config.downloads.video_dir).unwrap());
        let runtime = make_runtime(
            telegram,
            config.clone(),
            Arc::clone(&queue),
            Arc::clone(&inbox),
        );
        let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
        let preview = run_library_management_test_request(
            &runtime,
            901,
            "library_migration_preview",
            bound_migration_preview_payload(
                &queue,
                &source.library_id,
                &target.id,
                serde_json::json!({
                    "scope":"library", "conflict":"skip", "include_incomplete_tasks":include_tasks,
                    "set_target_default_on_success":true,
                }),
            ),
        )
        .await;
        assert_eq!(
            preview.status,
            InboxStatus::AwaitingConfirmation,
            "{:?}",
            preview.error
        );
        let preview = preview.result.unwrap();
        assert_eq!(preview["incomplete_task_count"], 1);
        assert_eq!(preview["item_count"], 2);
        if include_tasks {
            assert!(preview["file_count"].as_u64().unwrap() >= 6);
        } else {
            assert_eq!(preview["file_count"], 5);
        }
        let payload =
            serde_json::json!({"preview_id":preview["id"],"revision":preview["revision"]});
        let confirm = run_library_management_test_request(
            &runtime,
            902,
            "library_migration_confirm",
            payload.clone(),
        )
        .await;
        assert_eq!(
            confirm.status,
            InboxStatus::Completed,
            "{:?}",
            confirm.error
        );
        let id = preview["id"].as_str().unwrap().to_string();
        // The runner keeps its durable status Queued while waiting for the process-global
        // output lease. Give that shared test-suite admission its own bounded budget so it
        // cannot consume the completion budget for actual migration work.
        let admission = tokio::time::timeout(MIGRATION_TEST_COMPLETION_TIMEOUT, async {
            loop {
                let status = runtime.migrations.lock().await.get(&id).cloned();
                let runner_active = runtime.migration_runners.lock().await.contains(&id);
                if status.as_ref().is_some_and(|status| {
                    status.status != crate::library_migration::MigrationRunStatus::Queued
                }) || !runner_active
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if admission.is_err() {
            let diagnostic = tokio::time::timeout(Duration::from_secs(1), async {
                let status = runtime
                    .migrations
                    .lock()
                    .await
                    .get(&id)
                    .map(|status| status.status);
                let runner_active = runtime.migration_runners.lock().await.contains(&id);
                (status, runner_active)
            })
            .await;
            panic!(
                "migration did not leave Queued while waiting for shared output-slot admission: id={id}, state={diagnostic:?}"
            );
        }
        let status = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let status = runtime.migrations.lock().await.get(&id).cloned();
                if let Some(status) = status
                    && !runtime.migration_runners.lock().await.contains(&id)
                {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let status = match status {
            Ok(status) => status,
            Err(_) => {
                let diagnostic = tokio::time::timeout(Duration::from_secs(1), async {
                    let status = runtime
                        .migrations
                        .lock()
                        .await
                        .get(&id)
                        .map(|status| status.status);
                    let runner_active = runtime.migration_runners.lock().await.contains(&id);
                    (status, runner_active)
                })
                .await;
                panic!(
                    "migration did not reach a recoverable terminal checkpoint after output-slot admission: id={id}, state={diagnostic:?}"
                );
            }
        };
        assert_eq!(
            status.status,
            crate::library_migration::MigrationRunStatus::Completed,
            "{:?}",
            status
        );
        assert_eq!(status.success_count, 2);
        assert_eq!(status.failed_count, 0);
        assert_eq!(
            fs::read(archive.join("Season/01 clip.mp4")).unwrap(),
            b"complete media one"
        );
        assert_eq!(
            fs::read(archive.join("Season/01 clip.ass")).unwrap(),
            b"retained danmaku"
        );
        assert!(archive.join("Season/01 clip.nfo").exists());
        assert!(archive.join("Season/02 clip.nfo").exists());
        assert!(
            !config
                .downloads
                .video_dir
                .join("Season/01 clip.mp4")
                .exists()
        );
        let task = queue.get("failed-remains-recoverable").unwrap().unwrap();
        assert_eq!(
            task.status,
            TaskStatus::Failed,
            "a failed task must require explicit retry after relocation"
        );
        assert!(task.destination_transfer.is_none());
        let actual_attempt = task
            .staging_attempts
            .first()
            .expect("retained attempt remains associated");
        assert_eq!(
            fs::read(actual_attempt.join("segment.part")).unwrap(),
            b"retained partial payload"
        );
        if include_tasks {
            assert!(actual_attempt.starts_with(&target.root));
            assert!(!retained.join("segment.part").exists());
        } else {
            assert_eq!(actual_attempt, &retained);
        }
        assert_eq!(
            task.destination.unwrap().library_id,
            if include_tasks {
                target.id.clone()
            } else {
                source.library_id.clone()
            }
        );
        assert_eq!(
            queue.default_video_destination().unwrap().library_id,
            target.id
        );
        let sent = take_cloud_test_telegram_requests(&mut requests);
        assert_eq!(
            sent.iter()
                .filter(|request| request.method == "sendMessage")
                .count(),
            1,
            "one migration progress message"
        );
        assert!(
            sent.iter()
                .any(|request| request.method == "editMessageText")
        );
        let replay = runtime.inbox.record(902).unwrap().unwrap();
        dispatch_cloud_record(runtime.clone(), replay).await;
        assert!(
            requests.try_recv().is_err(),
            "a repeated confirmation must not send another message"
        );
        dispatcher.abort();
        let _ = dispatcher.await;
        runtime.signal_epoch_fatal();
        drop(runtime);
        drop(inbox);
        drop(queue);
        let reopened = QueueManager::open(&config).unwrap();
        assert_eq!(
            reopened
                .get("failed-remains-recoverable")
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Failed
        );
        assert_eq!(
            reopened.registry_snapshot().unwrap().libraries.len(),
            2,
            "source registration is retained"
        );
        drop(reopened);
        stop_fake_telegram_api(shutdown, server).await;
        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn download_submit_requires_current_registration_binding_before_queue_writes_mock_e2e() {
    let root = temp_cloud_bot_dir("download-submit-registration-binding");
    let archive = root.join("archive");
    fs::create_dir_all(&archive).expect("archive root should create");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test roots should create");
    install_mock_media_library_video_tools(&root, &mut config);

    let queue = Arc::new(QueueManager::open(&config).expect("queue should open"));
    let library_a = queue
        .register_video_library("Archive", &archive, None, false, false)
        .expect("first archive registration should succeed");
    let default_index_before = queue_index_contents(&config.downloads.video_dir);
    let archive_index_before = queue_index_contents(&archive);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("test inbox should open"),
    );
    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.bot.job_dispatch.download_semaphore = Arc::new(Semaphore::new(0));

    let missing = dispatch_download_for_test(
        &runtime,
        98_101,
        serde_json::json!({
            "url":"https://www.youtube.com/watch?v=abcdefghijk",
            "library_id":library_a.id,
        }),
    )
    .await;
    assert_eq!(missing.status, InboxStatus::Failed);
    assert!(missing.error.as_deref().is_some_and(|error| {
        error.contains("root_binding must be an opaque root identity token")
    }));

    let malformed = dispatch_download_for_test(
        &runtime,
        98_102,
        serde_json::json!({
            "url":"https://www.youtube.com/watch?v=abcdefghijk",
            "library_id":library_a.id,
            "root_binding":"v1:not-a-root-token",
        }),
    )
    .await;
    assert_eq!(malformed.status, InboxStatus::Failed);
    assert!(malformed.error.as_deref().is_some_and(|error| {
        error.contains("root_binding must be an opaque root identity token")
    }));
    assert_eq!(
        queue_index_contents(&config.downloads.video_dir),
        default_index_before,
        "unbound submissions must not mutate the default queue"
    );
    assert_eq!(
        queue_index_contents(&archive),
        archive_index_before,
        "unbound submissions must not mutate the selected queue"
    );

    let binding_a = cloud_test_root_binding(&queue, &library_a.id);
    queue
        .remove_video_library_with_root_binding(&library_a.id, &binding_a)
        .expect("empty first registration should be removable");
    let library_b = queue
        .register_video_library("Archive", &archive, None, false, false)
        .expect("same root object should be re-registered");
    assert_eq!(library_b.id, library_a.id, "library IDs are path-derived");
    let binding_b = cloud_test_root_binding(&queue, &library_b.id);
    assert_ne!(
        binding_b, binding_a,
        "a new registration at the same path must invalidate a displayed old token"
    );

    fs::create_dir(archive.join("ordinary-child")).expect("benign child churn should be allowed");
    fs::write(archive.join("ordinary-child/notes.txt"), b"child churn")
        .expect("benign child file should write");
    assert_eq!(
        cloud_test_root_binding(&queue, &library_b.id),
        binding_b,
        "ordinary child changes must preserve the selected registration token"
    );
    let archive_index_after_registration = queue_index_contents(&archive);

    let stale = dispatch_download_for_test(
        &runtime,
        98_103,
        serde_json::json!({
            "url":"https://www.youtube.com/watch?v=abcdefghijk",
            "library_id":library_b.id,
            "root_binding":binding_a,
            "category":"",
        }),
    )
    .await;
    assert_eq!(stale.status, InboxStatus::Failed);
    assert!(
        stale
            .error
            .as_deref()
            .is_some_and(|error| { error.contains("library root identity changed") })
    );
    assert_eq!(
        queue_index_contents(&archive),
        archive_index_after_registration,
        "a stale displayed registration must not write to the re-registered queue"
    );
    assert_eq!(
        queue_index_contents(&config.downloads.video_dir),
        default_index_before,
        "a stale selected-root token must not fall back to the current default"
    );

    let accepted = dispatch_download_for_test(
        &runtime,
        98_104,
        serde_json::json!({
            "url":"https://www.youtube.com/watch?v=abcdefghijk",
            "library_id":library_b.id,
            "root_binding":binding_b,
            "category":"",
        }),
    )
    .await;
    assert_eq!(
        accepted.status,
        InboxStatus::Completed,
        "{:?}",
        accepted.error
    );
    let task_id = accepted.result.unwrap()["task_ids"][0]
        .as_str()
        .expect("accepted download should return its task ID")
        .to_string();
    let queued = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let task = queue
                .get(&task_id)
                .expect("accepted task should be readable")
                .expect("accepted task should exist");
            if task.status == TaskStatus::Queued && task.status_message_id.is_some() {
                break task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("valid registration should enqueue a task");
    let destination = queue
        .task_destination(&task_id)
        .expect("accepted destination should be readable")
        .expect("accepted task should retain its destination");
    assert_eq!(destination.library_id, library_b.id);
    assert_eq!(destination.root, library_b.root);
    assert_eq!(
        destination.category, None,
        "an explicit blank category targets the root"
    );
    assert_eq!(
        queued.destination.as_ref(),
        Some(&destination),
        "the accepted task must freeze the exact destination selected by the request"
    );

    queue
        .cancel_for_chat_if_generation(&task_id, queued.generation, 123_456_789)
        .expect("test cancellation should succeed")
        .expect("queued task should be cancellable");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let request = requests
                .recv()
                .await
                .expect("mock Telegram should remain available");
            if request.method == "sendMessage"
                && request.body["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Canceled job #"))
            {
                break;
            }
        }
    })
    .await
    .expect("cancellation should stop the semaphore-blocked worker");
    assert_eq!(
        queue.get(&task_id).unwrap().unwrap().status,
        TaskStatus::Cancelled
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn download_submit_rejects_same_path_root_replacement_before_queue_writes_mock_e2e() {
    let root = temp_cloud_bot_dir("download-submit-replaced-root");
    let archive = root.join("archive");
    let displaced = root.join("archive-original");
    fs::create_dir_all(&archive).expect("archive root should create");
    let (telegram, _requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test roots should create");
    install_mock_media_library_video_tools(&root, &mut config);

    let queue = Arc::new(QueueManager::open(&config).expect("queue should open"));
    let library = queue
        .register_video_library("Archive", &archive, None, false, false)
        .expect("archive should register");
    let binding = cloud_test_root_binding(&queue, &library.id);
    let archive_index_before = queue_index_contents(&archive);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("test inbox should open"),
    );
    let runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );

    fs::rename(&archive, &displaced).expect("original root should be displaced");
    fs::create_dir(&archive).expect("replacement should occupy the registered path");
    fs::write(archive.join("keep.txt"), b"replacement sentinel")
        .expect("replacement sentinel should write");

    let outcome = dispatch_download_for_test(
        &runtime,
        98_201,
        serde_json::json!({
            "url":"https://www.youtube.com/watch?v=abcdefghijk",
            "library_id":library.id,
            "root_binding":binding,
        }),
    )
    .await;
    assert_eq!(outcome.status, InboxStatus::Failed);
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| { error.contains("root") || error.contains("available") })
    );
    assert_eq!(
        queue_index_contents(&displaced),
        archive_index_before,
        "a replacement-root rejection must not mutate the previously bound queue"
    );
    assert!(
        !archive.join(".telegram-video-downloader-queue").exists(),
        "the replacement root must not receive queue state"
    );
    let rejected_task_id = format!("c{}-98201", crate::cloud::TEST_DATABASE_EPOCH);
    assert!(
        !displaced
            .join(".telegram-video-downloader-queue")
            .join(format!("task-{rejected_task_id}.json"))
            .exists(),
        "the rejected task must not be written into the displaced root"
    );
    let replacement_entries = fs::read_dir(&archive)
        .expect("replacement should remain readable")
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(
        replacement_entries,
        vec![std::ffi::OsString::from("keep.txt")],
        "the replacement should retain only its sentinel"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_library_download_survives_default_change_mock_telegram_e2e() {
    let root = temp_cloud_bot_dir("explicit-library-download");
    let archive = root.join("archive");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test roots should create");
    fs::create_dir_all(archive.join("Documentaries")).expect("archive should create");
    install_mock_media_library_video_tools(&root, &mut config);
    let queue = Arc::new(QueueManager::open(&config).expect("queue should open"));
    let original_id = queue.default_video_destination().unwrap().library_id;
    let library = queue
        .register_video_library(
            "Archive",
            &archive,
            Some(Path::new("Documentaries")),
            false,
            false,
        )
        .expect("archive should register");
    let inbox =
        Arc::new(open_runtime_test_inbox(&config.downloads.video_dir).expect("inbox should open"));
    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.bot.job_dispatch.download_semaphore = Arc::new(Semaphore::new(0));
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let root_binding = cloud_test_root_binding(&queue, &library.id);
    let payload = serde_json::json!({
        "url": "https://www.youtube.com/watch?v=abcdefghijk",
        "library_id": library.id, "root_binding": root_binding,
        "category": "Documentaries",
    });
    let submitted =
        run_library_management_test_request(&runtime, 801, "download_submit", payload.clone())
            .await;
    assert_eq!(
        submitted.status,
        InboxStatus::Completed,
        "{:?}",
        submitted.error
    );
    let task_id = submitted.result.unwrap()["task_ids"][0]
        .as_str()
        .unwrap()
        .to_string();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if queue.get(&task_id).unwrap().unwrap().status == TaskStatus::Queued {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("task should queue without starting the mocked download");
    let changed = run_library_management_test_request(
        &runtime,
        802,
        "library_set_default",
        serde_json::json!({
            "library_id": original_id,
            "root_binding": queue
                .registry_snapshot()
                .unwrap()
                .libraries
                .into_iter()
                .find(|library| library.id == original_id)
                .unwrap()
                .root_binding_token()
                .unwrap(),
        }),
    )
    .await;
    assert_eq!(changed.status, InboxStatus::Completed);
    runtime.bot.job_dispatch.download_semaphore.add_permits(1);
    let completed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let task = queue.get(&task_id).unwrap().unwrap();
            if matches!(
                task.status,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Interrupted
            ) {
                break task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("mock download should finish");
    assert_eq!(
        completed.status,
        TaskStatus::Completed,
        "{:?}",
        completed.error
    );
    let destination =
        archive.join("Documentaries/Library fixture - [youtube_abcdefghijk] - [720p h264].mkv");
    assert_eq!(
        fs::read(&destination).unwrap(),
        b"synthetic media fixture\n"
    );
    assert!(destination.with_extension("nfo").exists());
    assert!(archive.join(".telegram-video-downloader-staging").exists());
    assert!(
        !archive
            .join("Documentaries/.telegram-video-downloader-staging")
            .exists()
    );
    assert!(
        !config
            .downloads
            .video_dir
            .join("Library fixture - [youtube_abcdefghijk] - [720p h264].mkv")
            .exists()
    );

    let mut first_requests = take_cloud_test_telegram_requests(&mut requests);
    tokio::time::timeout(Duration::from_secs(30), async {
        while !first_requests.iter().any(|request| {
            request.body["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("Finished job #"))
        }) {
            first_requests.push(
                requests
                    .recv()
                    .await
                    .expect("completion reply should arrive"),
            );
        }
    })
    .await
    .expect("completion Telegram edit should finish before checking replay");
    let replay = dispatch_cloud_management(
        &runtime,
        &CloudRequest {
            seq: 801,
            kind: "download_submit".to_string(),
            payload,
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        },
    )
    .await
    .expect("replayed submission should be idempotent");
    assert_eq!(replay.status, InboxStatus::Completed);
    tokio::task::yield_now().await;
    assert!(take_cloud_test_telegram_requests(&mut requests).is_empty());
    assert!(
        first_requests
            .iter()
            .any(|request| request.method == "sendMessage")
    );
    assert!(
        first_requests
            .iter()
            .any(|request| request.method == "editMessageText")
    );

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn queued_download_relocates_and_resumes_without_cancel_reply_mock_e2e() {
    let root = temp_cloud_bot_dir("queued-task-library-migration");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config.ensure_runtime_dirs().unwrap();
    let archive = root.join("archive");
    fs::create_dir_all(&archive).unwrap();
    install_mock_media_library_video_tools(&root, &mut config);
    let queue = Arc::new(QueueManager::open(&config).unwrap());
    let source = queue.default_video_destination().unwrap();
    let target = queue
        .register_video_library("Archive", &archive, None, false, false)
        .unwrap();
    let inbox = Arc::new(open_runtime_test_inbox(&config.downloads.video_dir).unwrap());
    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.bot.job_dispatch.download_semaphore = Arc::new(Semaphore::new(0));
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let root_binding = cloud_test_root_binding(&queue, &source.library_id);
    let submitted=run_library_management_test_request(&runtime,951,"download_submit",serde_json::json!({
        "url":"https://www.youtube.com/watch?v=abcdefghijk","library_id":source.library_id,"root_binding":root_binding,"category":"",
    })).await;
    assert_eq!(
        submitted.status,
        InboxStatus::Completed,
        "{:?}",
        submitted.error
    );
    let task_id = submitted.result.unwrap()["task_ids"][0]
        .as_str()
        .unwrap()
        .to_string();
    let generation = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let task = queue.get(&task_id).unwrap().unwrap();
            if task.status == TaskStatus::Queued && task.status_message_id.is_some() {
                break task.generation;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let preview = run_library_management_test_request(
        &runtime,
        952,
        "library_migration_preview",
        bound_migration_preview_payload(
            &queue,
            &source.library_id,
            &target.id,
            serde_json::json!({
                "scope":"library", "conflict":"skip", "include_incomplete_tasks":true,
            }),
        ),
    )
    .await;
    assert_eq!(
        preview.status,
        InboxStatus::AwaitingConfirmation,
        "{:?}",
        preview.error
    );
    let preview = preview.result.unwrap();
    assert_eq!(preview["item_count"], 0);
    assert_eq!(preview["incomplete_task_count"], 1);
    let confirmed = run_library_management_test_request(
        &runtime,
        953,
        "library_migration_confirm",
        serde_json::json!({
            "preview_id":preview["id"],"revision":preview["revision"],
        }),
    )
    .await;
    assert_eq!(
        confirmed.status,
        InboxStatus::Completed,
        "{:?}",
        confirmed.error
    );
    let migration_id = preview["id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if !runtime
                .migration_runners
                .lock()
                .await
                .contains(migration_id)
            {
                let status = runtime
                    .migrations
                    .lock()
                    .await
                    .get(migration_id)
                    .unwrap()
                    .clone();
                assert_eq!(
                    status.status,
                    crate::library_migration::MigrationRunStatus::Completed,
                    "{:?}",
                    status
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued task ownership should relocate without starting media transfer");
    let task = queue.get(&task_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Queued);
    assert!(task.generation > generation);
    assert_eq!(task.destination.unwrap().library_id, target.id);
    assert!(task.destination_transfer.is_none());
    let mut recorded = take_cloud_test_telegram_requests(&mut requests);
    assert!(
        !recorded.iter().any(|request| request.body["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("Canceled job"))),
        "migration pause must not report user cancellation"
    );
    runtime.bot.job_dispatch.download_semaphore.add_permits(1);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            recorded.extend(take_cloud_test_telegram_requests(&mut requests));
            if queue.get(&task_id).unwrap().unwrap().status == TaskStatus::Completed
                && recorded.iter().any(|request| {
                    request.body["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("Finished job #"))
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("relocated task should download to its new frozen root");
    assert_eq!(
        fs::read(archive.join("Library fixture - [youtube_abcdefghijk] - [720p h264].mkv"))
            .unwrap(),
        b"synthetic media fixture\n"
    );
    assert!(
        !config
            .downloads
            .video_dir
            .join("Library fixture - [youtube_abcdefghijk] - [720p h264].mkv")
            .exists()
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|request| request.method == "sendMessage"
                && request.body["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Library migration")))
            .count(),
        1
    );
    dispatcher.abort();
    let _ = dispatcher.await;
    runtime.signal_epoch_fatal();
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn partial_task_migration_keep_both_rewrites_published_paths_mock_e2e() {
    let root = temp_cloud_bot_dir("partial-task-migration-paths");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config.ensure_runtime_dirs().unwrap();
    let archive = root.join("archive");
    fs::create_dir_all(&archive).unwrap();
    let media = config.downloads.video_dir.join("clip.mp4");
    fs::write(&media, b"published source media").unwrap();
    fs::write(
        config.downloads.video_dir.join("clip.nfo"),
        b"<movie><title>Published clip</title></movie>",
    )
    .unwrap();
    fs::write(archive.join("clip.mp4"), b"unrelated destination media").unwrap();
    fs::write(
        archive.join("clip.nfo"),
        b"<movie><title>Unrelated clip</title></movie>",
    )
    .unwrap();
    let queue = Arc::new(QueueManager::open(&config).unwrap());
    let source = queue.default_video_destination().unwrap();
    let target = queue
        .register_video_library("Archive", &archive, None, false, false)
        .unwrap();
    let mut task = TaskRecord::new(
        "partial-published-task".into(),
        1,
        1,
        123_456_789,
        Some(123_456_789),
        0,
        JobRequest::Youtube {
            url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
        },
    );
    task.status = TaskStatus::PartiallyCompleted;
    task.saved_location = Some(media.to_string_lossy().into_owned());
    task.primary_media_hashes =
        hash_primary_media(&config.downloads.video_dir, std::slice::from_ref(&media)).unwrap();
    task.media_entries_completed = 1;
    task.media_entries_total = 2;
    queue.create(task).unwrap();
    let inbox = Arc::new(open_runtime_test_inbox(&config.downloads.video_dir).unwrap());
    let runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let base = bound_migration_preview_payload(
        &queue,
        &source.library_id,
        &target.id,
        serde_json::json!({
            "scope":"library", "include_incomplete_tasks":true, "conflict":"skip"
        }),
    );
    let rejected = run_library_management_test_request(
        &runtime,
        971,
        "library_migration_preview",
        base.clone(),
    )
    .await;
    assert_eq!(
        rejected.status,
        InboxStatus::Failed,
        "a task's skipped published output cannot be silently left behind"
    );
    let mut payload = base;
    payload["conflict"] = serde_json::json!("keep_both");
    let preview =
        run_library_management_test_request(&runtime, 972, "library_migration_preview", payload)
            .await;
    assert_eq!(
        preview.status,
        InboxStatus::AwaitingConfirmation,
        "{:?}",
        preview.error
    );
    let preview = preview.result.unwrap();
    let expected_path = archive.join(preview["items"][0]["target_path"].as_str().unwrap());
    assert_ne!(expected_path, archive.join("clip.mp4"));
    let confirmed = run_library_management_test_request(
        &runtime,
        973,
        "library_migration_confirm",
        serde_json::json!({
            "preview_id":preview["id"],"revision":preview["revision"],
        }),
    )
    .await;
    assert_eq!(
        confirmed.status,
        InboxStatus::Completed,
        "{:?}",
        confirmed.error
    );
    let id = preview["id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if !runtime.migration_runners.lock().await.contains(id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let status = runtime.migrations.lock().await.get(id).unwrap().clone();
    assert_eq!(
        status.status,
        crate::library_migration::MigrationRunStatus::Completed,
        "{:?}",
        status
    );
    let task = queue.get("partial-published-task").unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::PartiallyCompleted);
    let rewritten = task.primary_media_hashes.keys().next().unwrap();
    assert_eq!(
        fs::canonicalize(rewritten).unwrap(),
        fs::canonicalize(&expected_path).unwrap()
    );
    assert_eq!(
        fs::canonicalize(task.saved_location.unwrap()).unwrap(),
        fs::canonicalize(&expected_path).unwrap()
    );
    assert_eq!(fs::read(&expected_path).unwrap(), b"published source media");
    assert_eq!(
        fs::read(archive.join("clip.mp4")).unwrap(),
        b"unrelated destination media"
    );
    assert!(expected_path.with_extension("nfo").exists());
    assert!(!media.exists());
    assert_eq!(
        take_cloud_test_telegram_requests(&mut requests)
            .iter()
            .filter(|request| request.method == "sendMessage")
            .count(),
        1
    );
    dispatcher.abort();
    let _ = dispatcher.await;
    runtime.signal_epoch_fatal();
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[test]
fn cloud_batch_messages_require_one_explicit_private_chat() {
    let mut config = AppConfig::for_test();
    assert_eq!(
        configured_cloud_management_chat_id(&config),
        Some(123_456_789)
    );
    config.telegram.allowed_chat_ids.push(987_654_321);
    assert_eq!(configured_cloud_management_chat_id(&config), None);
    config.telegram.allowed_chat_ids = vec![123_456_789];
    config.telegram.allow_all_chats = true;
    assert_eq!(configured_cloud_management_chat_id(&config), None);
    config.telegram.allow_all_chats = false;
    config.telegram.allowed_chat_ids = vec![-123_456_789];
    assert_eq!(configured_cloud_management_chat_id(&config), None);
}

#[test]
fn metadata_only_preview_accepts_selected_item_ids_without_move_target() {
    let payload = serde_json::from_value::<FilePreviewPayload>(serde_json::json!({
        "item_ids": ["library-item-1"],
        "metadata_patches": [{
            "item_id": "library-item-1",
            "title": "Imported title",
            "source_ids": ["BV1234567890"],
            "collection": {
                "id": null,
                "title": "Collection",
                "kind": "user",
                "order": null,
                "part_id": null
            },
            "hint_index": 4
        }]
    }))
    .expect("metadata-only payload should parse");
    let prepared = validate_file_preview_payload(payload)
        .expect("metadata-only payload should not require a move target");
    assert_eq!(prepared.item_ids, vec!["library-item-1"]);
    assert!(prepared.target_relative_dir.is_none());
    assert_eq!(prepared.patches.len(), 1);
    assert_eq!(
        prepared.hint_indices,
        vec![("library-item-1".to_string(), Some(4))]
    );
}

#[test]
fn metadata_only_preview_keeps_analysis_revision_and_explicit_standalone_patch() {
    let payload = serde_json::from_value::<FilePreviewPayload>(serde_json::json!({
        "expected_revision": "snapshot-r7",
        "item_ids": ["library-item-1"],
        "metadata_patches": [{
            "item_id": "library-item-1",
            "organization_status": "standalone"
        }]
    }))
    .expect("standalone metadata patch should parse");
    let prepared = validate_file_preview_payload(payload)
        .expect("explicit organization-status patches are metadata-only changes");
    assert_eq!(prepared.expected_revision.as_deref(), Some("snapshot-r7"));
    assert_eq!(
        prepared.patches[0].organization_status,
        Some(crate::library::OrganizationStatus::Standalone)
    );
    assert!(!prepared.patches[0].fill_missing_only);
}

#[test]
fn legacy_checkbox_subset_can_select_only_one_imported_source_id() {
    let payload = serde_json::from_value::<FilePreviewPayload>(serde_json::json!({
        "item_ids": ["library-item-1"],
        "metadata_patches": [{
            "item_id": "library-item-1",
            "source_ids": ["cid123456"],
            "hint_index": 4
        }]
    }))
    .expect("subset patch payload should parse");
    let prepared = validate_file_preview_payload(payload)
        .expect("subset patch should pass request validation");
    let hint = SourceHint {
        source_ids: vec!["BV1234567890".to_string(), "cid123456".to_string()],
        title: Some("Imported title".to_string()),
        relative_path: None,
        collection: None,
        origin: HintOrigin::LegacyText,
        requires_confirmation: true,
    };
    assert!(metadata_patch_matches_legacy_hint(
        &prepared.patches[0],
        &hint
    ));
    let changed = MetadataPatch {
        title: Some("Different title".to_string()),
        ..prepared.patches[0].clone()
    };
    assert!(!metadata_patch_matches_legacy_hint(&changed, &hint));
}

#[test]
fn parses_stable_bilibili_ids_into_per_entry_source_hints() {
    let parsed = parse_bilibili_stable_media_id("bvid:BV1xx411c7mD:cid:123456:epid:789")
        .expect("stable media identity should parse");
    assert_eq!(parsed.bvid.as_deref(), Some("BV1xx411c7mD"));
    assert_eq!(parsed.cid.as_deref(), Some("123456"));
    assert_eq!(parsed.epid.as_deref(), Some("789"));
    assert_eq!(
        parsed.source_ids,
        vec!["BV1xx411c7mD", "cid123456", "ep789"]
    );
}

#[tokio::test]
async fn cloud_queue_hints_use_only_persisted_verified_episode_receipts() {
    let root = temp_cloud_bot_dir("verified-episode-hints");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));

    let stable_ids = vec![
        "bvid:BV1xx411c7mD:cid:101:epid:1001".to_string(),
        "bvid:BV1xx411c7mD:cid:102:epid:1002".to_string(),
        "bvid:BV1xx411c7mD:cid:103:epid:1003".to_string(),
    ];
    let mut partial = TaskRecord::new(
        "partial-episode-hints".to_string(),
        1,
        1,
        123_456_789,
        Some(123_456_789),
        0,
        JobRequest::Bilibili {
            url: "https://www.bilibili.com/bangumi/play/ss123".to_string(),
            selection: None,
        },
    );
    partial.status = TaskStatus::PartiallyCompleted;
    partial.plan = Some(PlanValidationSnapshot {
        stable_media_ids: stable_ids.clone(),
        title: Some("Season title".to_string()),
        ..PlanValidationSnapshot::default()
    });
    let mut attempt = BilibiliAttemptSnapshot::new_independent(
        "Season title".to_string(),
        [
            (1, "Episode 1".to_string(), Some(stable_ids[0].clone())),
            (2, "Episode 2".to_string(), Some(stable_ids[1].clone())),
            (3, "Episode 3".to_string(), Some(stable_ids[2].clone())),
        ],
        0,
    );
    attempt.entry_failed(1);
    partial.bilibili_attempt = Some(attempt);
    queue.create(partial).expect("partial task should persist");

    let legacy_path = config.downloads.video_dir.join("legacy.mp4");
    let mut legacy = TaskRecord::new(
        "legacy-completed-hints".to_string(),
        2,
        2,
        123_456_789,
        Some(123_456_789),
        1,
        JobRequest::Bilibili {
            url: "https://www.bilibili.com/video/BV1legacyabc".to_string(),
            selection: None,
        },
    );
    legacy.status = TaskStatus::Completed;
    legacy.saved_location = Some(legacy_path.display().to_string());
    legacy.plan = Some(PlanValidationSnapshot {
        stable_media_ids: vec!["bvid:BV1legacyabc:cid:401:epid:4001".to_string()],
        title: Some("Legacy title".to_string()),
        ..PlanValidationSnapshot::default()
    });
    legacy.primary_media_hashes =
        BTreeMap::from([(legacy_path.display().to_string(), "b".repeat(64))]);
    queue.create(legacy).expect("legacy task should persist");

    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let publication_notify = queue.publication_notify();
    let progress_notification = publication_notify.notified();
    queue
        .update_bilibili_attempt_if_generation(
            "partial-episode-hints",
            0,
            3,
            &BilibiliAttemptUpdate::Started,
        )
        .expect("ordinary progress should persist");
    assert!(
        tokio::time::timeout(Duration::from_millis(25), progress_notification)
            .await
            .is_err(),
        "ordinary progress must not request a library scan"
    );

    let episode_path = config.downloads.video_dir.join("episode-2.mp4");
    let episode_hash = "a".repeat(64);
    let verified_notification = publication_notify.notified();
    queue
        .update_bilibili_attempt_if_generation(
            "partial-episode-hints",
            0,
            2,
            &BilibiliAttemptUpdate::Verified {
                media_paths: vec![episode_path.clone()],
                hashes: BTreeMap::from([(episode_path.display().to_string(), episode_hash)]),
            },
        )
        .expect("verified output receipt should persist");
    tokio::time::timeout(Duration::from_secs(1), verified_notification)
        .await
        .expect("new receipt should request a debounced library refresh");

    let hints = queue_source_hints(&runtime.bot).expect("queue hints should load");
    assert_eq!(
        hints.len(),
        2,
        "only episode 2 and the legacy task should hint"
    );
    let partial_hint = hints
        .iter()
        .find(|hint| hint.relative_path.as_deref() == Some("episode-2.mp4"))
        .expect("verified episode should bind to its published path");
    assert_eq!(partial_hint.source_ids, vec!["cid102", "ep1002"]);
    assert_eq!(
        partial_hint
            .collection
            .as_ref()
            .and_then(|value| value.order),
        Some(2)
    );
    assert_eq!(
        partial_hint.title, None,
        "group title must not replace episode NFO title"
    );
    assert!(!hints.iter().any(|hint| {
        hint.source_ids.iter().any(|source_id| {
            source_id == "cid101"
                || source_id == "ep1001"
                || source_id == "cid103"
                || source_id == "ep1003"
        })
    }));
    assert!(hints.iter().any(|hint| {
        hint.relative_path.as_deref() == Some("legacy.mp4")
            && hint.source_ids.contains(&"BV1legacyabc".to_string())
    }));

    drop(runtime);
    drop(inbox);
    drop(queue);
    std::fs::remove_dir_all(root).expect("test download roots should clean up");
}

fn pgc_test_stable_media_id(cid: u64, epid: u64) -> String {
    format!("bvid:BV1xx411c7mD:aid:100001:cid:{cid}:epid:{epid}")
}

struct PgcFixtureCollection {
    title: &'static str,
    id: &'static str,
    order: u32,
}

struct PgcFixtureEntry {
    index: u32,
    stable_media_id: String,
    nfo_collection: Option<PgcFixtureCollection>,
}

struct PgcFixtureTaskSpec {
    ordinal: usize,
    task_id: &'static str,
    url: &'static str,
    collection_title: Option<&'static str>,
    canonical_season_id: Option<u64>,
    entries: Vec<PgcFixtureEntry>,
    with_verified_attempt: bool,
}

fn add_completed_bilibili_plan_fixture(
    queue: &QueueManager,
    video_root: &Path,
    spec: PgcFixtureTaskSpec,
) -> Vec<String> {
    let PgcFixtureTaskSpec {
        ordinal,
        task_id,
        url,
        collection_title,
        canonical_season_id,
        entries,
        with_verified_attempt,
    } = spec;
    let mut relative_paths = Vec::new();
    let mut stable_media_ids = Vec::new();
    let mut group_entries = Vec::new();
    let mut media_hashes = BTreeMap::new();

    for entry in &entries {
        let index = entry.index;
        let stable_media_id = &entry.stable_media_id;
        let relative_path = format!("{task_id}/episode-{index:02}.mp4");
        let media_path = video_root.join(&relative_path);
        fs::create_dir_all(media_path.parent().expect("fixture media has a parent"))
            .expect("fixture episode directory should create");
        fs::write(&media_path, b"synthetic, silent media fixture")
            .expect("fixture episode should write");

        let identity = parse_bilibili_stable_media_id(stable_media_id)
            .expect("fixture Bilibili identity should parse");
        let mut nfo = format!("<movie><title>Episode {index:02}</title>");
        for source_id in &identity.source_ids {
            let (kind, value) = if source_id.starts_with("BV") {
                ("bilibili", source_id.as_str())
            } else if let Some(value) = source_id.strip_prefix("av") {
                ("bilibili-aid", value)
            } else if let Some(value) = source_id.strip_prefix("cid") {
                ("bilibili-cid", value)
            } else if let Some(value) = source_id.strip_prefix("ep") {
                ("bilibili-epid", value)
            } else {
                continue;
            };
            nfo.push_str(&format!("<uniqueid type=\"{kind}\">{value}</uniqueid>"));
        }
        nfo.push_str("<trailer>https://www.bilibili.com/bangumi/media/md1376</trailer><studio>番剧</studio><premiered>2010-04-03</premiered><year>2010</year>");
        if let Some(existing_collection) = &entry.nfo_collection {
            nfo.push_str(&format!(
                "<set>{}</set><setid>{}</setid><settype>curated</settype><episode>{}</episode>",
                existing_collection.title, existing_collection.id, existing_collection.order
            ));
        }
        nfo.push_str("</movie>");
        fs::write(media_path.with_extension("nfo"), nfo).expect("fixture episode NFO should write");

        relative_paths.push(relative_path);
        stable_media_ids.push(stable_media_id.clone());
        group_entries.push(crate::queue::BilibiliGroupEntryIdentity {
            index,
            title: format!("Episode {index:02}"),
            stable_media_id: stable_media_id.clone(),
        });
        media_hashes.insert(media_path.display().to_string(), "a".repeat(64));
    }

    let mut record = TaskRecord::new(
        task_id.to_string(),
        ordinal as i64 + 1,
        ordinal as i64 + 1,
        123_456_789,
        Some(123_456_789),
        ordinal,
        JobRequest::Bilibili {
            url: url.to_string(),
            selection: None,
        },
    );
    record.status = TaskStatus::Completed;
    record.saved_location = relative_paths
        .first()
        .map(|path| video_root.join(path).display().to_string());
    record.primary_media_hashes = media_hashes;
    let publication_namespace = record.bilibili_publication_namespace();
    record.plan = Some(PlanValidationSnapshot {
        stable_media_ids,
        title: collection_title.map(str::to_string),
        bilibili_pgc_season_id: canonical_season_id,
        bilibili_pgc_episode_orders: if canonical_season_id.is_some() {
            group_entries.clone()
        } else {
            Vec::new()
        },
        bilibili_publication_namespace: Some(publication_namespace),
        bilibili_group_entries: if entries.len() > 1 {
            group_entries
        } else {
            Vec::new()
        },
        ..PlanValidationSnapshot::default()
    });
    if with_verified_attempt {
        let mut attempt = BilibiliAttemptSnapshot::new_independent(
            collection_title
                .expect("verified PGC attempt fixtures should have a title")
                .to_string(),
            entries.iter().map(|entry| {
                (
                    entry.index,
                    format!("Episode {:02}", entry.index),
                    Some(entry.stable_media_id.clone()),
                )
            }),
            0,
        );
        attempt.bilibili_publication_namespace = Some(record.bilibili_publication_namespace());
        for entry in &entries {
            let media_path = video_root.join(format!("{task_id}/episode-{:02}.mp4", entry.index));
            attempt.entry_verified_with_outputs(
                entry.index,
                vec![media_path.clone()],
                BTreeMap::from([(media_path.display().to_string(), "a".repeat(64))]),
            );
        }
        attempt.finish(BilibiliAttemptOutcome::Verified);
        record.bilibili_attempt = Some(attempt);
    }
    queue
        .create(record)
        .expect("completed Bilibili fixture record should persist");

    relative_paths
}

fn cloud_snapshot_item_for_path<'a>(
    items: &'a [serde_json::Value],
    relative_path: &str,
) -> &'a serde_json::Value {
    items
        .iter()
        .find(|item| item["relative_path"] == relative_path)
        .unwrap_or_else(|| panic!("cloud snapshot should contain {relative_path}"))
}

#[tokio::test]
async fn pgc_collection_hints_reach_scanned_cloud_snapshot_without_guessing() {
    let root = temp_cloud_bot_dir("pgc-collection-cloud-snapshot");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config.telegram.allowed_chat_ids = vec![123_456_789];
    config
        .ensure_runtime_dirs()
        .expect("temporary media roots should create");
    let file_provider: Arc<dyn QueueFileProvider> = Arc::new(MockQueueFileProvider::default());
    let queue = Arc::new(
        QueueManager::open_with_file_provider(&config, Arc::clone(&file_provider))
            .expect("task queue should open"),
    );
    let inbox = Arc::new(
        open_runtime_test_inbox_with_file_provider(
            &config.downloads.video_dir,
            Arc::clone(&file_provider),
        )
        .expect("cloud inbox should open"),
    );

    // Match the persisted `/bangumi/media/md1376` plan shape: one explicit PGC URL,
    // one title, stable episode identities, publication namespace, and ordered group entries.
    let md1376_entries = (1..=203_u32)
        .map(|index| PgcFixtureEntry {
            index,
            stable_media_id: pgc_test_stable_media_id(
                9_000 + u64::from(index),
                10_000 + u64::from(index),
            ),
            nfo_collection: None,
        })
        .collect::<Vec<_>>();
    let md1376_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 0,
            task_id: "pgc-md1376",
            url: "https://www.bilibili.com/bangumi/media/md1376",
            collection_title: Some("家庭教师HITMAN REBORN!"),
            canonical_season_id: None,
            entries: md1376_entries,
            with_verified_attempt: true,
        },
    );
    let md1376_sidecar_path =
        publish_task_record_as_legacy_media_sidecar(&config.downloads.video_dir, "pgc-md1376");
    let md1376_before_backfill = queue
        .get("pgc-md1376")
        .expect("legacy md1376 task should load from its sidecar")
        .expect("legacy md1376 task should remain indexed");
    let md1376_before_plan = md1376_before_backfill
        .plan
        .as_ref()
        .expect("legacy md1376 plan should persist");
    assert_eq!(md1376_before_backfill.status, TaskStatus::Completed);
    assert_eq!(md1376_before_plan.bilibili_pgc_season_id, None);
    assert!(md1376_before_plan.bilibili_pgc_episode_orders.is_empty());
    assert_eq!(md1376_before_plan.bilibili_group_entries.len(), 203);
    let md1376_before_attempt = serde_json::to_value(&md1376_before_backfill.bilibili_attempt)
        .expect("legacy md1376 receipt should serialize");
    let md1376_before_hashes = md1376_before_backfill.primary_media_hashes.clone();
    let md1376_before_saved_location = md1376_before_backfill.saved_location.clone();
    let md1376_first_bytes = fs::read(config.downloads.video_dir.join(&md1376_paths[0]))
        .expect("first published episode should be readable before backfill");
    let md1376_last_bytes = fs::read(
        config.downloads.video_dir.join(
            md1376_paths
                .last()
                .expect("203-entry fixture should have a final episode"),
        ),
    )
    .expect("last published episode should be readable before backfill");
    let legacy_multi_output_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 12,
            task_id: "pgc-legacy-multi-output",
            url: "https://www.bilibili.com/bangumi/media/md20000",
            collection_title: Some("Legacy Multi-output Season"),
            canonical_season_id: None,
            entries: vec![
                PgcFixtureEntry {
                    index: 1,
                    stable_media_id: pgc_test_stable_media_id(120_001, 20_001),
                    nfo_collection: None,
                },
                PgcFixtureEntry {
                    index: 2,
                    stable_media_id: pgc_test_stable_media_id(120_002, 20_002),
                    nfo_collection: None,
                },
            ],
            with_verified_attempt: false,
        },
    );
    let legacy_multi_output_saved_location = legacy_multi_output_paths
        .iter()
        .map(|path| config.downloads.video_dir.join(path).display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    set_legacy_saved_location_display(
        &config.downloads.video_dir,
        "pgc-legacy-multi-output",
        &legacy_multi_output_saved_location,
    );
    for path in &legacy_multi_output_paths {
        let nfo_path = config.downloads.video_dir.join(path).with_extension("nfo");
        let nfo = fs::read_to_string(&nfo_path)
            .expect("legacy multi-output fixture NFO should be readable")
            .replace(
                "https://www.bilibili.com/bangumi/media/md1376",
                "https://www.bilibili.com/bangumi/media/md20000",
            );
        fs::write(nfo_path, nfo).expect("legacy multi-output NFO should use its source URL");
    }
    let legacy_multi_output_sidecar_path = publish_task_record_as_legacy_media_sidecar(
        &config.downloads.video_dir,
        "pgc-legacy-multi-output",
    );
    let legacy_multi_output_before = queue
        .get("pgc-legacy-multi-output")
        .expect("legacy multi-output task should load from its sidecar")
        .expect("legacy multi-output task should remain indexed");
    assert_eq!(legacy_multi_output_before.status, TaskStatus::Completed);
    assert!(legacy_multi_output_before.bilibili_attempt.is_none());
    assert_eq!(
        legacy_multi_output_before.saved_location.as_deref(),
        Some(legacy_multi_output_saved_location.as_str())
    );
    assert_eq!(
        legacy_multi_output_before.primary_media_hashes.len(),
        legacy_multi_output_paths.len(),
        "each legacy output should have independent persisted primary-media evidence"
    );
    let legacy_multi_output_hashes = legacy_multi_output_before.primary_media_hashes.clone();
    let legacy_multi_output_plan = legacy_multi_output_before
        .plan
        .as_ref()
        .expect("legacy multi-output plan should persist")
        .clone();
    let legacy_multi_output_media = legacy_multi_output_paths
        .iter()
        .map(|path| {
            fs::read(config.downloads.video_dir.join(path))
                .expect("legacy multi-output media should be readable before backfill")
        })
        .collect::<Vec<_>>();
    let ss_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 1,
            task_id: "pgc-ss8621",
            url: "https://www.bilibili.com/bangumi/play/ss8621",
            collection_title: Some("Synthetic SS Season"),
            canonical_season_id: None,
            entries: vec![
                PgcFixtureEntry {
                    index: 1,
                    stable_media_id: pgc_test_stable_media_id(50_001, 60_001),
                    nfo_collection: Some(PgcFixtureCollection {
                        title: "Existing NFO Collection",
                        id: "nfo-curated-set",
                        order: 41,
                    }),
                },
                PgcFixtureEntry {
                    index: 2,
                    stable_media_id: pgc_test_stable_media_id(50_002, 60_002),
                    nfo_collection: None,
                },
            ],
            with_verified_attempt: false,
        },
    );
    let ep_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 2,
            task_id: "pgc-ep-single",
            url: "https://www.bilibili.com/bangumi/play/ep11001",
            collection_title: Some("Single Episode Title"),
            canonical_season_id: None,
            entries: vec![PgcFixtureEntry {
                index: 1,
                stable_media_id: pgc_test_stable_media_id(70_001, 70_001),
                nfo_collection: None,
            }],
            with_verified_attempt: false,
        },
    );
    let ep_with_resolved_season_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 10,
            task_id: "pgc-ep-with-resolved-season",
            url: "https://www.bilibili.com/bangumi/play/ep11002",
            collection_title: Some("Resolved Season from Episode URL"),
            canonical_season_id: Some(18_101),
            entries: vec![PgcFixtureEntry {
                index: 10,
                stable_media_id: pgc_test_stable_media_id(95_001, 95_101),
                nfo_collection: None,
            }],
            with_verified_attempt: false,
        },
    );
    let repeated_episode_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 3,
            task_id: "pgc-one-distinct-episode",
            url: "https://www.bilibili.com/bangumi/media/md9000",
            collection_title: Some("Insufficient Episode Evidence"),
            canonical_season_id: None,
            entries: vec![
                PgcFixtureEntry {
                    index: 1,
                    stable_media_id: pgc_test_stable_media_id(30_001, 30_001),
                    nfo_collection: None,
                },
                PgcFixtureEntry {
                    index: 2,
                    stable_media_id: pgc_test_stable_media_id(30_002, 30_001),
                    nfo_collection: None,
                },
            ],
            with_verified_attempt: false,
        },
    );
    let untitled_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 4,
            task_id: "pgc-without-title",
            url: "https://www.bilibili.com/bangumi/media/md9001",
            collection_title: None,
            canonical_season_id: None,
            entries: vec![
                PgcFixtureEntry {
                    index: 1,
                    stable_media_id: pgc_test_stable_media_id(40_001, 40_001),
                    nfo_collection: None,
                },
                PgcFixtureEntry {
                    index: 2,
                    stable_media_id: pgc_test_stable_media_id(40_002, 40_002),
                    nfo_collection: None,
                },
            ],
            with_verified_attempt: false,
        },
    );
    let single_selected_md_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 5,
            task_id: "pgc-single-selected-md",
            url: "https://www.bilibili.com/bangumi/media/md17771",
            collection_title: Some("Aliased PGC Season"),
            canonical_season_id: Some(17772),
            entries: vec![PgcFixtureEntry {
                index: 10,
                stable_media_id: pgc_test_stable_media_id(80_001, 80_101),
                nfo_collection: None,
            }],
            with_verified_attempt: false,
        },
    );
    let single_selected_ss_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 6,
            task_id: "pgc-single-selected-ss",
            url: "https://www.bilibili.com/bangumi/play/ss17772",
            collection_title: Some("Aliased PGC Season"),
            canonical_season_id: Some(17772),
            entries: vec![PgcFixtureEntry {
                index: 3,
                stable_media_id: pgc_test_stable_media_id(80_002, 80_102),
                nfo_collection: None,
            }],
            with_verified_attempt: false,
        },
    );
    let legacy_md_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 7,
            task_id: "pgc-legacy-md-without-canonical-id",
            url: "https://www.bilibili.com/bangumi/media/md17773",
            collection_title: Some("Legacy MD without canonical season identity"),
            canonical_season_id: None,
            entries: vec![
                PgcFixtureEntry {
                    index: 1,
                    stable_media_id: pgc_test_stable_media_id(81_001, 82_001),
                    nfo_collection: None,
                },
                PgcFixtureEntry {
                    index: 2,
                    stable_media_id: pgc_test_stable_media_id(81_002, 82_002),
                    nfo_collection: None,
                },
            ],
            with_verified_attempt: false,
        },
    );
    let aliased_ss_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 8,
            task_id: "pgc-aliased-ss-identity",
            url: "https://www.bilibili.com/bangumi/play/ss17774",
            collection_title: Some("Aliased SS Season"),
            canonical_season_id: Some(17775),
            entries: vec![PgcFixtureEntry {
                index: 1,
                stable_media_id: pgc_test_stable_media_id(83_001, 84_001),
                nfo_collection: None,
            }],
            with_verified_attempt: false,
        },
    );
    let empty_epid_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 9,
            task_id: "pgc-empty-epid",
            url: "https://www.bilibili.com/bangumi/media/md17776",
            collection_title: Some("Empty Episode Identity"),
            canonical_season_id: Some(17776),
            entries: vec![PgcFixtureEntry {
                index: 1,
                stable_media_id: "bvid:BV1xx411c7mD:aid:100001:cid:85001:epid:".to_string(),
                nfo_collection: None,
            }],
            with_verified_attempt: false,
        },
    );
    let legacy_single_md_order10_stable_id = pgc_test_stable_media_id(95_002, 95_102);
    let legacy_single_md_order10_paths = add_completed_bilibili_plan_fixture(
        &queue,
        &config.downloads.video_dir,
        PgcFixtureTaskSpec {
            ordinal: 11,
            task_id: "pgc-legacy-md-single-order10",
            url: "https://www.bilibili.com/bangumi/media/md18102",
            collection_title: Some("Backfilled Legacy Season"),
            canonical_season_id: None,
            entries: vec![PgcFixtureEntry {
                index: 10,
                stable_media_id: legacy_single_md_order10_stable_id.clone(),
                nfo_collection: None,
            }],
            with_verified_attempt: false,
        },
    );

    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let legacy_before_backfill = queue
        .get("pgc-legacy-md-single-order10")
        .expect("legacy task should load before backfill")
        .expect("legacy task should exist before backfill");
    assert_eq!(legacy_before_backfill.status, TaskStatus::Completed);
    assert!(legacy_before_backfill.bilibili_attempt.is_none());
    let legacy_before_hashes = legacy_before_backfill.primary_media_hashes.clone();
    let legacy_before_saved_location = legacy_before_backfill.saved_location.clone();
    let resolver_url = "https://www.bilibili.com/bangumi/media/md18102";
    let resolver_episode_id = 95_102_u64;
    let legacy_multi_output_resolver_url = "https://www.bilibili.com/bangumi/media/md20000";
    let legacy_multi_output_episode_orders =
        BTreeMap::from([(20_001_u64, 1_u32), (20_002_u64, 2_u32)]);
    let md1376_resolver_url = "https://www.bilibili.com/bangumi/media/md1376";
    let md1376_resolver_episode_orders = (1..=203_u32)
        .map(|index| (10_000 + u64::from(index), index))
        .collect::<BTreeMap<_, _>>();
    let backfill_cursor =
        crate::pgc_metadata_backfill::backfill_legacy_pgc_metadata_with_resolver_for_test(
            Arc::clone(&queue),
            Arc::new(config.clone()),
            &library_id,
            &root_binding,
            None,
            move |_config: Arc<AppConfig>, url: String| {
                let identity = if url == md1376_resolver_url {
                    Some(crate::downloader::BilibiliPgcSeasonIdentity {
                        season_id: 1376,
                        episode_orders: md1376_resolver_episode_orders.clone(),
                    })
                } else if url == legacy_multi_output_resolver_url {
                    Some(crate::downloader::BilibiliPgcSeasonIdentity {
                        season_id: 20_001,
                        episode_orders: legacy_multi_output_episode_orders.clone(),
                    })
                } else if url == resolver_url {
                    Some(crate::downloader::BilibiliPgcSeasonIdentity {
                        season_id: 18_102,
                        episode_orders: BTreeMap::from([(resolver_episode_id, 10)]),
                    })
                } else {
                    None
                };
                async move { Ok(identity) }
            },
        )
        .await;
    assert!(
        backfill_cursor.is_some(),
        "legacy metadata backfill pass should run against the temporary queue"
    );
    let md1376_after_backfill = queue
        .get("pgc-md1376")
        .expect("backfilled md1376 task should load")
        .expect("backfilled md1376 sidecar should remain indexed");
    assert_eq!(md1376_after_backfill.status, md1376_before_backfill.status);
    assert!(md1376_after_backfill.revision > md1376_before_backfill.revision);
    assert_eq!(
        md1376_after_backfill.updated_at,
        md1376_before_backfill.updated_at
    );
    assert_eq!(
        md1376_after_backfill.generation,
        md1376_before_backfill.generation
    );
    assert_eq!(
        md1376_after_backfill.activity_revision,
        md1376_before_backfill.activity_revision
    );
    assert_eq!(
        md1376_after_backfill.user_actions,
        md1376_before_backfill.user_actions
    );
    assert_eq!(
        md1376_after_backfill.primary_media_hashes,
        md1376_before_hashes
    );
    assert_eq!(
        md1376_after_backfill.saved_location,
        md1376_before_saved_location
    );
    assert_eq!(
        serde_json::to_value(&md1376_after_backfill.bilibili_attempt)
            .expect("backfilled md1376 receipt should serialize"),
        md1376_before_attempt,
        "metadata-only backfill must preserve published episode receipts"
    );
    let md1376_after_plan = md1376_after_backfill
        .plan
        .as_ref()
        .expect("backfilled md1376 plan should remain present");
    assert_eq!(md1376_after_plan.bilibili_pgc_season_id, Some(1376));
    assert_eq!(md1376_after_plan.bilibili_pgc_episode_orders.len(), 203);
    assert_eq!(
        md1376_after_plan.bilibili_group_entries,
        md1376_before_plan.bilibili_group_entries
    );
    for (episode_id, expected_order) in [(10_001_u64, 1_u32), (10_203, 203)] {
        let stable_media_id = pgc_test_stable_media_id(9_000 + (episode_id - 10_000), episode_id);
        assert_eq!(
            md1376_after_plan
                .bilibili_pgc_episode_orders
                .iter()
                .find(|entry| entry.stable_media_id == stable_media_id)
                .map(|entry| entry.index),
            Some(expected_order),
            "resolver order should be retained for episode {expected_order}"
        );
    }
    let md1376_index: serde_json::Value =
        serde_json::from_slice(&queue_index_contents(&config.downloads.video_dir))
            .expect("queue index should decode after metadata backfill");
    assert_eq!(
        md1376_index["tasks"]["pgc-md1376"]["record_path"],
        "pgc-md1376/.telegram-video-downloader-task-pgc-md1376.json"
    );
    assert!(md1376_sidecar_path.is_file());
    assert!(
        !config
            .downloads
            .video_dir
            .join(".telegram-video-downloader-queue/task-pgc-md1376.json")
            .exists(),
        "metadata backfill must not move the legacy task sidecar into the active queue"
    );
    assert_eq!(
        md1376_index["tasks"]["pgc-md1376"]["revision"],
        md1376_after_backfill.revision
    );
    assert_eq!(
        md1376_index["tasks"]["pgc-md1376"]["updated_at"],
        md1376_before_backfill.updated_at
    );
    assert!(
        queue_history_contains(&queue, 123_456_789, "pgc-md1376"),
        "backfilled md1376 task should remain in completed history across all pages"
    );
    assert_eq!(
        fs::read(config.downloads.video_dir.join(&md1376_paths[0]))
            .expect("first published episode should remain readable"),
        md1376_first_bytes,
        "PGC metadata backfill must not redownload or rewrite episode media"
    );
    assert_eq!(
        fs::read(
            config.downloads.video_dir.join(
                md1376_paths
                    .last()
                    .expect("203-entry fixture should have a final episode")
            )
        )
        .expect("last published episode should remain readable"),
        md1376_last_bytes,
        "PGC metadata backfill must not redownload or rewrite episode media"
    );
    let backfilled_record = queue
        .get("pgc-legacy-md-single-order10")
        .expect("backfilled task should load")
        .expect("backfilled task should remain present");
    assert_eq!(backfilled_record.status, TaskStatus::Completed);
    assert!(backfilled_record.bilibili_attempt.is_none());
    assert_eq!(backfilled_record.primary_media_hashes, legacy_before_hashes);
    assert_eq!(
        backfilled_record.saved_location,
        legacy_before_saved_location
    );
    let backfilled_plan = backfilled_record
        .plan
        .as_ref()
        .expect("backfilled plan should remain present");
    assert_eq!(backfilled_plan.bilibili_pgc_season_id, Some(18_102));
    assert_eq!(backfilled_plan.bilibili_pgc_episode_orders.len(), 1);
    assert_eq!(backfilled_plan.bilibili_pgc_episode_orders[0].index, 10);
    assert!(
        backfilled_plan.bilibili_group_entries.is_empty(),
        "metadata backfill must not turn one selected episode into independent group execution"
    );

    let legacy_multi_output_after = queue
        .get("pgc-legacy-multi-output")
        .expect("backfilled legacy multi-output task should load")
        .expect("backfilled legacy multi-output sidecar should remain indexed");
    assert_eq!(
        legacy_multi_output_after.status,
        legacy_multi_output_before.status
    );
    assert!(
        legacy_multi_output_after.revision > legacy_multi_output_before.revision,
        "metadata-only backfill should advance the record revision"
    );
    assert_eq!(
        legacy_multi_output_after.updated_at,
        legacy_multi_output_before.updated_at
    );
    assert_eq!(
        legacy_multi_output_after.generation,
        legacy_multi_output_before.generation
    );
    assert_eq!(
        legacy_multi_output_after.activity_revision,
        legacy_multi_output_before.activity_revision
    );
    assert_eq!(
        legacy_multi_output_after.user_actions,
        legacy_multi_output_before.user_actions
    );
    assert!(legacy_multi_output_after.bilibili_attempt.is_none());
    assert_eq!(
        legacy_multi_output_after.primary_media_hashes, legacy_multi_output_hashes,
        "metadata-only backfill must preserve both primary-media path/hash entries"
    );
    assert_eq!(
        legacy_multi_output_after.saved_location.as_deref(),
        Some(legacy_multi_output_saved_location.as_str()),
        "legacy comma-separated display path must remain byte-for-byte unchanged"
    );
    let legacy_multi_output_after_plan = legacy_multi_output_after
        .plan
        .as_ref()
        .expect("backfilled legacy multi-output plan should remain present");
    assert_eq!(
        legacy_multi_output_after_plan.bilibili_pgc_season_id,
        Some(20_001)
    );
    assert_eq!(
        legacy_multi_output_after_plan
            .bilibili_pgc_episode_orders
            .len(),
        2
    );
    for (episode_id, expected_order) in [(20_001_u64, 1_u32), (20_002, 2)] {
        let stable_media_id = pgc_test_stable_media_id(100_000 + episode_id, episode_id);
        assert_eq!(
            legacy_multi_output_after_plan
                .bilibili_pgc_episode_orders
                .iter()
                .find(|entry| entry.stable_media_id == stable_media_id)
                .map(|entry| entry.index),
            Some(expected_order)
        );
    }
    assert_eq!(
        legacy_multi_output_after_plan.bilibili_group_entries,
        legacy_multi_output_plan.bilibili_group_entries,
        "metadata backfill must preserve the original plan entries"
    );
    let legacy_multi_output_index: serde_json::Value =
        serde_json::from_slice(&queue_index_contents(&config.downloads.video_dir))
            .expect("queue index should decode after multi-output backfill");
    assert_eq!(
        legacy_multi_output_index["tasks"]["pgc-legacy-multi-output"]["record_path"],
        "pgc-legacy-multi-output/.telegram-video-downloader-task-pgc-legacy-multi-output.json"
    );
    assert!(legacy_multi_output_sidecar_path.is_file());
    assert!(
        queue_history_contains(&queue, 123_456_789, "pgc-legacy-multi-output"),
        "metadata backfill must preserve the completed task across history pages"
    );
    for (path, before_bytes) in legacy_multi_output_paths
        .iter()
        .zip(&legacy_multi_output_media)
    {
        assert_eq!(
            fs::read(config.downloads.video_dir.join(path))
                .expect("legacy multi-output media should remain readable"),
            *before_bytes,
            "PGC metadata backfill must not redownload or rewrite published media"
        );
    }

    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let single_md_record = queue
        .get("pgc-single-selected-md")
        .expect("single PGC task should load")
        .expect("single PGC task should exist");
    let single_md_plan = single_md_record
        .plan
        .as_ref()
        .expect("single PGC plan should persist");
    assert!(
        single_md_plan.bilibili_group_entries.is_empty(),
        "PGC order metadata must not turn a one-episode task into independent group execution"
    );
    assert_eq!(single_md_plan.bilibili_pgc_episode_orders[0].index, 10);
    let runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let manager = open_cloud_library_manager_with_test_hook(
        &runtime.bot,
        Arc::clone(&inbox),
        Some(Arc::clone(&file_provider)),
        || Ok(()),
    )
    .expect("temporary library manager should open with the mock provider");
    let snapshot = manager
        .scan(&queue_source_hints(&runtime.bot).expect("persisted queue hints should load"))
        .expect("temporary media library scan should finish");
    let default_library_id = queue
        .default_video_destination()
        .expect("temporary default library should resolve")
        .library_id;
    *runtime.library_snapshot.lock().await = Some(snapshot.clone());
    runtime
        .library_snapshots
        .lock()
        .await
        .insert(default_library_id, snapshot);
    let cloud_snapshot = build_cloud_state_snapshot(&runtime)
        .await
        .expect("cloud snapshot should serialize")
        .expect("runtime should publish a cloud snapshot");
    let items = cloud_snapshot.library["items"]
        .as_array()
        .expect("cloud library should contain scanned items");
    assert_eq!(md1376_paths.len(), 203);
    assert_eq!(
        items.len(),
        220,
        "cloud snapshot should retain every fixture item"
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| {
                item["collection"]["id"] == "ss1376" || item["collection"]["id"] == "ss20001"
            })
            .count(),
        205,
        "cloud snapshot should retain each resolved PGC collection annotation"
    );

    let md_first = cloud_snapshot_item_for_path(items, &md1376_paths[0]);
    assert_eq!(md_first["collection"]["id"], "ss1376");
    assert_eq!(md_first["collection"]["title"], "家庭教师HITMAN REBORN!");
    assert_eq!(md_first["collection"]["order"], 1);
    assert_eq!(md_first["metadata_status"], "complete");
    let md_last_path = md1376_paths
        .last()
        .expect("203-entry PGC fixture should have a last episode");
    let md_last = cloud_snapshot_item_for_path(items, md_last_path);
    assert_eq!(md_last["collection"]["id"], "ss1376");
    assert_eq!(md_last["collection"]["order"], 203);
    assert_eq!(md_last["collection"]["part_id"], "10203");
    assert_eq!(md_last["metadata_status"], "complete");

    for (path, order, part_id) in [
        (&legacy_multi_output_paths[0], 1, "20001"),
        (&legacy_multi_output_paths[1], 2, "20002"),
    ] {
        let item = cloud_snapshot_item_for_path(items, path);
        assert_eq!(item["collection"]["id"], "ss20001");
        assert_eq!(item["collection"]["title"], "Legacy Multi-output Season");
        assert_eq!(item["collection"]["kind"], "bilibili_season");
        assert_eq!(item["collection"]["order"], order);
        assert_eq!(item["collection"]["part_id"], part_id);
    }

    let ss_first = cloud_snapshot_item_for_path(items, &ss_paths[0]);
    assert_eq!(ss_first["collection"]["id"], "nfo-curated-set");
    assert_eq!(ss_first["collection"]["title"], "Existing NFO Collection");
    assert_eq!(ss_first["collection"]["order"], 41);
    let ss_second = cloud_snapshot_item_for_path(items, &ss_paths[1]);
    assert_eq!(ss_second["collection"]["id"], "ss8621");
    assert_eq!(ss_second["collection"]["title"], "Synthetic SS Season");
    assert_eq!(ss_second["collection"]["kind"], "bilibili_season");
    assert_eq!(ss_second["collection"]["order"], 2);
    assert_eq!(ss_second["collection"]["part_id"], "60002");

    let ep_with_season = cloud_snapshot_item_for_path(items, &ep_with_resolved_season_paths[0]);
    assert_eq!(ep_with_season["collection"]["id"], "ss18101");
    assert_eq!(
        ep_with_season["collection"]["title"],
        "Resolved Season from Episode URL"
    );
    assert_eq!(ep_with_season["collection"]["order"], 10);

    let single_md = cloud_snapshot_item_for_path(items, &single_selected_md_paths[0]);
    assert_eq!(single_md["collection"]["id"], "ss17772");
    assert_eq!(single_md["collection"]["title"], "Aliased PGC Season");
    assert_eq!(single_md["collection"]["order"], 10);
    let single_ss = cloud_snapshot_item_for_path(items, &single_selected_ss_paths[0]);
    assert_eq!(single_ss["collection"]["id"], "ss17772");
    assert_eq!(single_ss["collection"]["title"], "Aliased PGC Season");
    assert_eq!(single_ss["collection"]["order"], 3);
    assert_eq!(single_md["collection"]["id"], single_ss["collection"]["id"]);
    let aliased_ss = cloud_snapshot_item_for_path(items, &aliased_ss_paths[0]);
    assert_eq!(aliased_ss["collection"]["id"], "ss17775");
    assert_eq!(aliased_ss["collection"]["title"], "Aliased SS Season");
    let backfilled_legacy_single =
        cloud_snapshot_item_for_path(items, &legacy_single_md_order10_paths[0]);
    assert_eq!(backfilled_legacy_single["collection"]["id"], "ss18102");
    assert_eq!(
        backfilled_legacy_single["collection"]["title"],
        "Backfilled Legacy Season"
    );
    assert_eq!(backfilled_legacy_single["collection"]["order"], 10);

    for path in [
        &ep_paths[0],
        &repeated_episode_paths[0],
        &repeated_episode_paths[1],
        &untitled_paths[0],
        &untitled_paths[1],
        &legacy_md_paths[0],
        &legacy_md_paths[1],
        &empty_epid_paths[0],
    ] {
        assert!(
            cloud_snapshot_item_for_path(items, path)["collection"].is_null(),
            "single/duplicate-episode evidence and missing titles must not infer a collection"
        );
    }

    assert!(take_cloud_test_telegram_requests(&mut telegram_requests).is_empty());
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    fs::remove_dir_all(root).expect("temporary fixture roots should clean up");
}

#[test]
fn local_transient_retries_back_off_to_one_minute() {
    assert_eq!(cloud_retry_delay_seconds(1), 5);
    assert_eq!(cloud_retry_delay_seconds(2), 10);
    assert_eq!(cloud_retry_delay_seconds(3), 20);
    assert_eq!(cloud_retry_delay_seconds(4), 40);
    assert_eq!(cloud_retry_delay_seconds(5), 60);
    assert_eq!(cloud_retry_delay_seconds(u32::MAX), 60);
}

#[tokio::test]
async fn cloud_request_dispatcher_leaves_management_request_pending_while_busy() {
    let root = temp_cloud_bot_dir("dispatcher-semaphore");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config,
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let request = CloudRequest {
        seq: 81,
        kind: "unsupported-management-operation".to_string(),
        payload: serde_json::json!({}),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    inbox
        .persist(request)
        .expect("management request should persist");
    let occupied = runtime
        .management_dispatch
        .clone()
        .acquire_owned()
        .await
        .expect("management semaphore should remain available");
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    runtime.request_notify.notify_one();

    tokio::time::sleep(Duration::from_millis(100)).await;
    let waiting = inbox
        .record(81)
        .expect("request record should load")
        .expect("request should remain present");
    assert_eq!(waiting.status, InboxStatus::Pending);
    assert_eq!(waiting.attempts, 0);

    drop(occupied);
    runtime.request_notify.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let record = inbox
                .record(81)
                .expect("request record should load")
                .expect("request should remain present");
            if record.status == InboxStatus::Failed {
                assert_eq!(record.attempts, 1);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("released semaphore should allow the pending request to dispatch");

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn oversized_dispatch_result_stays_terminal_and_is_not_redispatched() {
    let root = temp_cloud_bot_dir("oversized-dispatch-result");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let request = cloud_telegram_update(82, 820);
    inbox
        .persist(request.clone())
        .expect("Telegram request should persist");
    let terminal = inbox
        .persist_dispatch_result(
            82,
            InboxStatus::Completed,
            Some(serde_json::json!({
                "large": "x".repeat(1024 * 1024 + 128 * 1024)
            })),
            None,
        )
        .expect("oversized generated result should become a compact receipt");
    assert_eq!(terminal.status, InboxStatus::Failed);
    assert!(
        terminal
            .error
            .as_deref()
            .is_some_and(|error| error.contains("too large"))
    );
    assert!(
        inbox
            .pending()
            .expect("pending requests should load")
            .is_empty()
    );

    drop(inbox);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("terminal inbox should reopen"),
    );
    assert_eq!(
        inbox
            .record(82)
            .expect("terminal receipt should load")
            .expect("terminal request should remain durable")
            .status,
        InboxStatus::Failed
    );
    assert!(
        !inbox
            .persist(request)
            .expect("duplicate sequence should deduplicate after restart")
    );
    assert!(
        inbox
            .pending()
            .expect("terminal request is not pending")
            .is_empty()
    );

    let runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    runtime.request_notify.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        requests.try_recv().is_err(),
        "a compact terminal receipt must not trigger another Telegram request"
    );

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn retryable_file_confirmation_receipt_keeps_preview_available() {
    let root = temp_cloud_bot_dir("retryable-file-confirmation");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    for offset in 0..128_u64 {
        let seq = 1_000 + offset;
        inbox
            .persist(CloudRequest {
                seq,
                kind: "legacy_import".to_string(),
                payload: serde_json::json!({"text":"historical"}),
                created_at: 100 + seq,
                extra: serde_json::Map::new(),
            })
            .expect("historical management request should persist");
        inbox
            .update(seq, |record| {
                record.status = InboxStatus::Completed;
                record.result = Some(serde_json::json!({
                    "receipt": "x".repeat(8 * 1024),
                }));
            })
            .expect("historical terminal receipt should persist");
    }
    let preview = MovePreview {
        id: "retryable-preview".to_string(),
        revision: "revision-retryable".to_string(),
        target_relative_dir: Some("organized".to_string()),
        rename: false,
        conflict: ConflictPolicy::Skip,
        items: Vec::new(),
        metadata_patches: Vec::new(),
    };
    inbox
        .persist(CloudRequest {
            seq: 83,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "item_ids": ["item-a"]
            }),
            created_at: 100,
            extra: serde_json::Map::new(),
        })
        .expect("preview request should persist");
    inbox
        .update(83, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "preview_id": "retryable-preview",
                "revision": "revision-retryable",
                "preview": preview,
            }));
        })
        .expect("preview should await confirmation");
    let confirmation_created_at = now_millis();
    inbox
        .persist(CloudRequest {
            seq: 84,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({
                "preview_id": "retryable-preview",
                "revision": "revision-retryable"
            }),
            created_at: confirmation_created_at,
            extra: serde_json::Map::new(),
        })
        .expect("confirmation request should persist");
    inbox
        .update(84, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("confirmation should enter processing");
    let runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config,
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let indexed_preview =
        cloud_awaiting_confirmation_record(&runtime, "retryable-preview".to_string(), 84)
            .await
            .expect("indexed preview lookup should succeed after terminal history")
            .expect("the active preview should remain indexed");
    assert_eq!(indexed_preview.request.seq, 83);

    persist_cloud_retry_receipt(
        &runtime,
        84,
        "retryable-preview",
        "revision-retryable",
        None,
    )
    .await
    .expect("transient confirmation should persist a retry receipt");
    let retry_at = now_seconds().saturating_add(cloud_retry_delay_seconds(1));
    inbox
        .update(84, |record| {
            record.status = InboxStatus::Retryable;
            record.error = Some("temporary file-provider access failure".to_string());
            record.next_attempt_at = retry_at;
        })
        .expect("transient confirmation should remain retryable");

    let confirmation = inbox
        .record(84)
        .expect("confirmation receipt should load")
        .expect("confirmation receipt should remain present");
    assert_eq!(confirmation.status, InboxStatus::Retryable);
    assert_eq!(confirmation.next_attempt_at, retry_at);
    assert_eq!(
        confirmation
            .result
            .as_ref()
            .and_then(|value| value["status"].as_str()),
        Some("retrying")
    );
    let preview_record = inbox
        .record(83)
        .expect("preview receipt should load")
        .expect("preview receipt should remain present");
    assert_eq!(preview_record.status, InboxStatus::AwaitingConfirmation);
    assert!(
        inbox
            .pending()
            .expect("pending inbox should load")
            .iter()
            .all(|record| record.request.seq != 84),
        "retry backoff should defer the transient confirmation"
    );
    inbox
        .update(84, |record| record.next_attempt_at = 0)
        .expect("due retry should persist");
    assert!(
        inbox
            .pending()
            .expect("due retries should load")
            .iter()
            .any(|record| record.request.seq == 84),
        "a due transient confirmation should be dispatched again"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn preexpiry_confirmation_survives_scan_and_restart_after_preview_expiry() {
    const PREVIEW_RETENTION_SECONDS: u64 = 7 * 24 * 60 * 60;

    let root = temp_cloud_bot_dir("preexpiry-confirmation-retention");
    let (telegram, _telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let source_path = config.downloads.video_dir.join("clip.mp4");
    fs::write(&source_path, b"fixture-video").expect("media fixture should write");

    let file_provider = Arc::new(MockQueueFileProvider::default());
    let provider: Arc<dyn QueueFileProvider> = file_provider.clone();
    let library =
        LibraryManager::open_with_provider(&config.downloads.video_dir, Arc::clone(&provider))
            .expect("library manager should open with mock File Provider access");
    let snapshot = library
        .scan(&[])
        .expect("library scan should find the fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("media fixture should appear in the snapshot")
        .id
        .clone();
    let preview = library
        .preview(
            std::slice::from_ref(&item_id),
            "organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("file move should produce a persistent preview");
    let preview_id = preview.id.clone();
    let preview_revision = preview.revision.clone();
    let (library_id, root_binding) = {
        let queue =
            QueueManager::open(&config).expect("task queue should open for preview binding");
        cloud_test_default_library_binding(&queue)
    };
    let preview_manifest = config
        .downloads
        .video_dir
        .join(".telegram-video-downloader-library")
        .join(format!("preview-{preview_id}.json"));
    let manifest_file = fs::OpenOptions::new()
        .write(true)
        .open(&preview_manifest)
        .expect("preview manifest should open for expiry fixture");
    manifest_file
        .set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60))
        .expect("preview manifest should be old enough to expire");

    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    inbox
        .persist(CloudRequest {
            seq: 83,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "item_ids": [item_id],
                "target_relative_dir": "organized"
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("preview request should persist");
    inbox
        .update(83, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "preview_id": preview_id,
                "revision": preview_revision,
                "library_id": library_id,
                "root_binding": root_binding,
                "preview": preview,
            }));
        })
        .expect("preview should await confirmation");

    let preview_updated_at = now_seconds().saturating_sub(PREVIEW_RETENTION_SECONDS + 1);
    let preview_expires_at_seconds = preview_updated_at.saturating_add(PREVIEW_RETENTION_SECONDS);
    let preview_expires_at_millis = preview_expires_at_seconds.saturating_mul(1_000);
    let preview_receipt_path = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        83,
    );
    let mut preview_receipt: InboxRecord = serde_json::from_slice(
        &fs::read(&preview_receipt_path).expect("preview receipt should read"),
    )
    .expect("preview receipt should parse");
    preview_receipt.updated_at = preview_updated_at;
    fs::write(
        &preview_receipt_path,
        serde_json::to_vec(&preview_receipt).expect("expired preview receipt should encode"),
    )
    .expect("expired preview receipt should persist");
    drop(inbox);

    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should reopen"),
    );
    inbox
        .persist(CloudRequest {
            seq: 84,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({
                "preview_id": preview_id,
                "revision": preview_revision,
            }),
            created_at: preview_expires_at_millis.saturating_sub(1),
            extra: serde_json::Map::new(),
        })
        .expect("pre-expiry confirmation should persist");
    inbox
        .update(84, |record| record.status = InboxStatus::Processing)
        .expect("confirmation should enter processing before restart");
    drop(inbox);

    // Persist a local receive time just before expiry, then reopen so the recovered index is
    // built from the same durable fixture. Production sets this timestamp once when persisting.
    let confirmation_receipt_path = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        84,
    );
    let mut confirmation_receipt: InboxRecord = serde_json::from_slice(
        &fs::read(&confirmation_receipt_path).expect("confirmation receipt should read"),
    )
    .expect("confirmation receipt should parse");
    confirmation_receipt.received_at = Some(preview_expires_at_seconds.saturating_sub(1));
    fs::write(
        &confirmation_receipt_path,
        serde_json::to_vec(&confirmation_receipt).expect("pre-expiry receipt should encode"),
    )
    .expect("pre-expiry local receive time should persist");

    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should recover"),
    );
    let mut pending_confirmation = None;
    for _ in 0..4 {
        if let Some(record) = inbox
            .pending()
            .expect("bounded startup recovery should progress")
            .into_iter()
            .find(|record| record.request.seq == 84)
        {
            pending_confirmation = Some(record);
            break;
        }
    }
    let pending_confirmation =
        pending_confirmation.expect("restarted confirmation should return to Pending");
    assert_eq!(pending_confirmation.status, InboxStatus::Pending);
    assert!(pending_confirmation.request.created_at < preview_expires_at_millis);
    assert_eq!(
        pending_confirmation.received_at,
        Some(preview_expires_at_seconds.saturating_sub(1)),
        "recovery should preserve the pre-expiry local receive timestamp"
    );

    let scan_manager = LibraryManager::open_with_provider_and_preview_cleanup_gate(
        &config.downloads.video_dir,
        Arc::clone(&provider),
        inbox.clone(),
    )
    .expect("cloud library manager should open with confirmation retention");
    scan_manager
        .scan(&[])
        .expect("an unrelated library scan should complete after restart");
    assert!(
        preview_manifest.exists(),
        "a pre-expiry confirmation must protect its expired preview through another scan"
    );

    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let runtime = make_runtime(telegram, config.clone(), queue, Arc::clone(&inbox));
    let mut runtime = runtime;
    runtime.test_file_provider = Some(Arc::clone(&provider));
    let processing_confirmation = inbox
        .update(84, |record| record.status = InboxStatus::Processing)
        .expect("dispatcher should mark the recovered confirmation processing");
    dispatch_cloud_record(runtime.clone(), processing_confirmation).await;

    assert!(
        !source_path.exists(),
        "the restored confirmation should move the source after the preview retention boundary"
    );
    assert!(
        config
            .downloads
            .video_dir
            .join("organized/clip.mp4")
            .exists(),
        "the restored confirmation should complete its planned move"
    );
    assert_eq!(
        inbox
            .record(84)
            .expect("confirmation receipt should read")
            .expect("confirmation receipt should remain")
            .status,
        InboxStatus::Completed
    );

    drop(runtime);
    drop(inbox);
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn expired_preview_manifests_follow_terminal_and_unknown_confirmation_state() {
    let root = temp_cloud_bot_dir("expired-preview-confirmation-index");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    fs::write(
        config.downloads.video_dir.join("clip.mp4"),
        b"fixture-video",
    )
    .expect("media fixture should write");

    let provider = Arc::new(MockQueueFileProvider::default());
    let provider_trait: Arc<dyn QueueFileProvider> = provider.clone();
    let library = LibraryManager::open_with_provider(
        &config.downloads.video_dir,
        Arc::clone(&provider_trait),
    )
    .expect("library manager should open with mock File Provider access");
    let snapshot = library.scan(&[]).expect("library scan should find fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("media fixture should appear in the snapshot")
        .id
        .clone();
    let abandoned_preview = library
        .preview(
            std::slice::from_ref(&item_id),
            "abandoned",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("abandoned preview should persist");
    let unresolved_preview = library
        .preview(
            std::slice::from_ref(&item_id),
            "unresolved",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("second preview should persist");
    let library_dir = config
        .downloads
        .video_dir
        .join(".telegram-video-downloader-library");
    let abandoned_manifest = library_dir.join(format!("preview-{}.json", abandoned_preview.id));
    let unresolved_manifest = library_dir.join(format!("preview-{}.json", unresolved_preview.id));
    let expired_at = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    for path in [&abandoned_manifest, &unresolved_manifest] {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("preview manifest should open for expiry fixture")
            .set_modified(expired_at)
            .expect("preview manifest should be old enough to expire");
    }

    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    for (seq, preview) in [(1, &abandoned_preview), (2, &unresolved_preview)] {
        inbox
            .persist(CloudRequest {
                seq,
                kind: "file_preview".to_string(),
                payload: serde_json::json!({
                    "item_ids": [item_id.clone()],
                    "target_relative_dir": "organized"
                }),
                created_at: now_millis(),
                extra: serde_json::Map::new(),
            })
            .expect("preview request should persist");
        inbox
            .update(seq, |record| {
                record.status = InboxStatus::AwaitingConfirmation;
                record.result = Some(serde_json::json!({
                    "preview_id": preview.id.clone(),
                    "revision": preview.revision.clone(),
                    "preview": preview,
                }));
            })
            .expect("preview request should become confirmable");
    }
    inbox
        .update(1, |record| record.status = InboxStatus::Stale)
        .expect("abandoned preview receipt should become terminal");
    inbox
        .persist(CloudRequest {
            seq: 3,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({
                "preview_id": unresolved_preview.id.clone(),
                "revision": unresolved_preview.revision.clone(),
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("active confirmation should persist");
    inbox
        .update(2, |record| record.status = InboxStatus::Stale)
        .expect("missing preview receipt should leave no expiry association");
    drop(inbox);

    let missing_preview_receipt = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        2,
    );
    fs::remove_file(&missing_preview_receipt)
        .expect("expired preview receipt should be absent for restart recovery");
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should recover"),
    );

    let manager = LibraryManager::open_with_provider_and_preview_cleanup_gate(
        &config.downloads.video_dir,
        provider_trait,
        inbox.clone(),
    )
    .expect("cloud library manager should open with inbox cleanup gate");
    manager
        .scan(&[])
        .expect("scan should perform bounded expired preview cleanup");
    assert!(
        !abandoned_manifest.exists(),
        "terminal receipt with no active confirmation must allow expired manifest cleanup"
    );
    assert!(
        unresolved_manifest.exists(),
        "active confirmation with no recoverable preview expiry must retain its manifest"
    );

    drop(manager);
    drop(inbox);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn retryable_file_provider_confirmation_can_resume_the_same_preview() {
    let root = temp_cloud_bot_dir("retryable-provider-confirmation");
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let source_path = config.downloads.video_dir.join("clip.mp4");
    fs::write(&source_path, b"fixture-video").expect("media fixture should write");

    let file_provider = Arc::new(MockQueueFileProvider::default());
    let provider: Arc<dyn QueueFileProvider> = file_provider.clone();
    let library =
        LibraryManager::open_with_provider(&config.downloads.video_dir, Arc::clone(&provider))
            .expect("library manager should open with mock File Provider access");
    let snapshot = library
        .scan(&[])
        .expect("library scan should find the fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("media fixture should appear in the snapshot")
        .id
        .clone();
    let preview = library
        .preview(
            std::slice::from_ref(&item_id),
            "organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("file move should produce a persistent preview");
    let preview_id = preview.id.clone();
    let preview_revision = preview.revision.clone();

    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    inbox
        .persist(CloudRequest {
            seq: 83,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "item_ids": [item_id],
                "target_relative_dir": "organized"
            }),
            created_at: 100,
            extra: serde_json::Map::new(),
        })
        .expect("preview request should persist");
    inbox
        .update(83, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "preview_id": preview_id.clone(),
                "revision": preview_revision.clone(),
                "preview": preview,
            }));
        })
        .expect("preview should await confirmation");

    let runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let mut runtime = runtime;
    runtime.test_file_provider = Some(Arc::clone(&provider));
    file_provider.fail_next_move("simulated temporary File Provider access failure");

    for seq in [84, 85] {
        let confirmation_created_at = now_millis();
        inbox
            .persist(CloudRequest {
                seq,
                kind: "file_confirm".to_string(),
                payload: serde_json::json!({
                    "preview_id": preview_id.clone(),
                    "revision": preview_revision.clone(),
                }),
                created_at: confirmation_created_at,
                extra: serde_json::Map::new(),
            })
            .expect("confirmation request should persist");
        let record = inbox
            .update(seq, |record| {
                record.status = InboxStatus::Processing;
                record.attempts = 1;
            })
            .expect("confirmation should enter processing");
        assert_eq!(record.request.created_at, confirmation_created_at);
        assert!(
            record.request.created_at >= 1_700_000_000_000,
            "confirmation created_at must use epoch milliseconds"
        );
        dispatch_cloud_record(runtime.clone(), record).await;

        let recorded = take_cloud_test_telegram_requests(&mut telegram_requests);
        let final_message = recorded
            .iter()
            .rev()
            .find(|request| request.method == "editMessageText")
            .and_then(|request| request.body["text"].as_str())
            .expect("the batch summary should update its Telegram progress message");

        let preview_record = inbox
            .record(83)
            .expect("preview receipt should load")
            .expect("preview receipt should remain present");
        let confirmation = inbox
            .record(seq)
            .expect("confirmation receipt should load")
            .expect("confirmation receipt should remain present");
        if seq == 84 {
            assert_eq!(confirmation.status, InboxStatus::Failed);
            assert_eq!(preview_record.status, InboxStatus::AwaitingConfirmation);
            assert!(
                final_message
                    .contains("Retry the same confirmation after local file access recovers.")
            );
            assert!(!final_message.contains("fresh preview"));
            assert!(confirmation.error.as_deref().is_some_and(|error| {
                error.contains("preview remains available")
                    && error.contains("after local file access recovers")
            }));
            assert_eq!(
                confirmation
                    .result
                    .as_ref()
                    .and_then(|value| value["operation"]["retryable_access_error"].as_bool()),
                Some(true)
            );
            assert!(
                source_path.exists(),
                "the failed access attempt must leave the source file in place"
            );
            assert!(
                !config
                    .downloads
                    .video_dir
                    .join("organized/clip.mp4")
                    .exists()
            );
            assert_eq!(file_provider.move_paths().len(), 1);
        } else {
            assert_eq!(confirmation.status, InboxStatus::Completed);
            assert_eq!(preview_record.status, InboxStatus::Completed);
            assert!(!final_message.contains("confirmation"));
            assert!(!final_message.contains("fresh preview"));
            assert_eq!(
                confirmation
                    .result
                    .as_ref()
                    .and_then(|value| value["operation"]["retryable_access_error"].as_bool()),
                Some(false)
            );
            assert!(!source_path.exists());
            assert!(
                config
                    .downloads
                    .video_dir
                    .join("organized/clip.mp4")
                    .exists()
            );
            assert_eq!(file_provider.move_paths().len(), 2);
        }
    }

    drop(runtime);
    drop(library);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn nonretryable_skipped_confirmation_requires_fresh_preview() {
    let root = temp_cloud_bot_dir("nonretryable-skipped-confirmation");
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    fs::write(
        config.downloads.video_dir.join("clip.mp4"),
        b"fixture-video",
    )
    .expect("source media should write");
    fs::create_dir(config.downloads.video_dir.join("Existing"))
        .expect("existing target directory should create");
    fs::write(
        config.downloads.video_dir.join("Existing/clip.mp4"),
        b"existing-target",
    )
    .expect("conflicting target should write");

    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let file_provider = Arc::new(MockQueueFileProvider::default());
    let provider: Arc<dyn QueueFileProvider> = file_provider.clone();
    let library = LibraryManager::open_with_provider_and_preview_cleanup_gate(
        &config.downloads.video_dir,
        Arc::clone(&provider),
        inbox.clone(),
    )
    .expect("cloud library manager should open with the mock provider");
    let snapshot = library.scan(&[]).expect("library scan should complete");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("source media should appear in the library")
        .id
        .clone();
    let preview = library
        .preview(
            std::slice::from_ref(&item_id),
            "Existing",
            false,
            ConflictPolicy::Skip,
        )
        .expect("skip policy should create a conflict preview");
    assert_eq!(preview.items[0].outcome, crate::library::MoveOutcome::Skip);
    let preview_id = preview.id.clone();
    let preview_revision = preview.revision.clone();
    inbox
        .persist(CloudRequest {
            seq: 83,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "item_ids": [item_id],
                "target_relative_dir": "Existing"
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("preview request should persist");
    inbox
        .update(83, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "preview_id": preview_id.clone(),
                "revision": preview_revision.clone(),
                "preview": preview,
            }));
        })
        .expect("preview should await confirmation");

    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.test_file_provider = Some(Arc::clone(&provider));
    let confirmation_created_at = now_millis();
    inbox
        .persist(CloudRequest {
            seq: 84,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({
                "preview_id": preview_id.clone(),
                "revision": preview_revision.clone(),
            }),
            created_at: confirmation_created_at,
            extra: serde_json::Map::new(),
        })
        .expect("confirmation request should persist");
    let confirmation = inbox
        .update(84, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("confirmation should enter processing");
    dispatch_cloud_record(runtime.clone(), confirmation).await;

    let first_confirmation = inbox
        .record(84)
        .expect("confirmation receipt should load")
        .expect("confirmation receipt should remain present");
    let stale_preview = inbox
        .record(83)
        .expect("preview receipt should load")
        .expect("preview receipt should remain present");
    assert_eq!(first_confirmation.status, InboxStatus::Failed);
    assert_eq!(stale_preview.status, InboxStatus::Stale);
    assert!(first_confirmation.error.as_deref().is_some_and(|error| {
        error.contains("cannot be retried") && error.contains("fresh preview")
    }));
    assert_eq!(
        first_confirmation
            .result
            .as_ref()
            .and_then(|value| value["operation"]["retryable_access_error"].as_bool()),
        Some(false)
    );
    let recorded = take_cloud_test_telegram_requests(&mut telegram_requests);
    let final_message = recorded
        .iter()
        .rev()
        .find(|request| request.method == "editMessageText")
        .and_then(|request| request.body["text"].as_str())
        .expect("the failed batch summary should update its Telegram progress message");
    assert!(final_message.contains("run a fresh preview before confirming again"));
    assert!(!final_message.contains("retry the same confirmation"));
    assert!(file_provider.move_paths().is_empty());

    inbox
        .persist(CloudRequest {
            seq: 85,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({
                "preview_id": preview_id,
                "revision": preview_revision,
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("duplicate confirmation request should persist");
    let stale_retry = inbox
        .update(85, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("duplicate confirmation should enter processing");
    dispatch_cloud_record(runtime.clone(), stale_retry).await;
    let rejected_confirmation = inbox
        .record(85)
        .expect("stale retry receipt should load")
        .expect("stale retry receipt should remain present");
    assert_eq!(rejected_confirmation.status, InboxStatus::Failed);
    assert!(rejected_confirmation.error.as_deref().is_some_and(|error| {
        error.contains("no longer awaiting confirmation") && error.contains("fresh preview")
    }));
    assert!(
        take_cloud_test_telegram_requests(&mut telegram_requests).is_empty(),
        "a stale confirmation must be rejected before sending another batch progress message"
    );
    assert!(file_provider.move_paths().is_empty());

    drop(runtime);
    drop(library);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn completed_file_confirmation_is_preserved_when_library_refresh_fails() {
    let root = temp_cloud_bot_dir("completed-confirmation-refresh-failure");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let source_path = config.downloads.video_dir.join("clip.mp4");
    let source_nfo = config.downloads.video_dir.join("clip.nfo");
    fs::write(&source_path, b"fixture-video").expect("media fixture should write");
    fs::write(
        &source_nfo,
        "<movie><title>Original title</title><future>keep this</future></movie>",
    )
    .expect("NFO fixture should write");

    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let file_provider = Arc::new(MockQueueFileProvider::default());
    let provider: Arc<dyn QueueFileProvider> = file_provider.clone();
    let library = LibraryManager::open_with_provider_and_preview_cleanup_gate(
        &config.downloads.video_dir,
        Arc::clone(&provider),
        inbox.clone(),
    )
    .expect("library manager should open with mock File Provider access");
    let snapshot = library
        .scan(&[])
        .expect("library scan should find the fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("media fixture should appear in the snapshot")
        .id
        .clone();
    let preview = library
        .preview_with_hints_and_patches(
            std::slice::from_ref(&item_id),
            Some("organized"),
            false,
            ConflictPolicy::KeepBoth,
            &[],
            &[MetadataPatch {
                item_id: item_id.clone(),
                title: Some("Updated title".to_string()),
                source_ids: Vec::new(),
                collection: None,
                organization_status: None,
                fill_missing_only: false,
            }],
        )
        .expect("move and NFO patch should produce a preview");
    let revised_contents = b"updated-video";
    assert_eq!(revised_contents.len(), b"fixture-video".len());
    fs::write(&source_path, revised_contents)
        .expect("media should accept a same-size update before confirmation");
    let mut expected_cached_snapshot = snapshot.clone();
    expected_cached_snapshot.revision = "last-successful-snapshot".to_string();
    expected_cached_snapshot.scanned_at = 1_792_407_600;
    let preview_id = preview.id.clone();
    let preview_revision = preview.revision.clone();
    inbox
        .persist(CloudRequest {
            seq: 86,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "item_ids": [item_id],
                "target_relative_dir": "organized"
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("preview request should persist");
    inbox
        .update(86, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "preview_id": preview_id,
                "revision": preview_revision,
                "preview": preview,
            }));
        })
        .expect("preview should await confirmation");
    inbox
        .persist(CloudRequest {
            seq: 87,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({
                "preview_id": preview_id,
                "revision": preview_revision,
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("confirmation request should persist");
    let confirmation = inbox
        .update(87, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("confirmation should enter processing");

    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.test_file_provider = Some(Arc::clone(&provider));
    *runtime.library_snapshot.lock().await = Some(expected_cached_snapshot.clone());
    *runtime
        .test_library_refresh_failure
        .lock()
        .expect("refresh-failure test hook should remain healthy") =
        Some("simulated ordinary library refresh error".to_string());

    dispatch_cloud_record(runtime.clone(), confirmation).await;

    let completed = inbox
        .record(87)
        .expect("confirmation receipt should load")
        .expect("confirmation receipt should remain present");
    assert_eq!(completed.status, InboxStatus::Completed);
    assert!(completed.error.is_none());
    let stored_result = completed
        .result
        .as_ref()
        .expect("completed confirmation should store its result");
    let operation: crate::library::BatchMoveResult =
        serde_json::from_value(stored_result["operation"].clone())
            .expect("completed batch result should be retained");
    assert_eq!(operation.status, crate::library::BatchStatus::Complete);
    assert_eq!(operation.items.len(), 1);
    assert!(operation.items[0].metadata_patched);
    assert_eq!(
        operation.items[0].outcome,
        crate::library::MoveOutcome::Move
    );
    assert!(
        stored_result["library_refresh_warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("simulated ordinary library refresh error"))
    );

    let completed_preview = inbox
        .record(86)
        .expect("preview receipt should load")
        .expect("preview receipt should remain present");
    assert_eq!(completed_preview.status, InboxStatus::Completed);
    assert!(!source_path.exists(), "the source media should have moved");
    assert!(!source_nfo.exists(), "the source NFO should have moved");
    assert_eq!(
        fs::read(config.downloads.video_dir.join("organized/clip.mp4"))
            .expect("confirmed media should be at the move destination"),
        revised_contents
    );
    let target_nfo = fs::read_to_string(config.downloads.video_dir.join("organized/clip.nfo"))
        .expect("patched NFO should be at the move destination");
    assert!(target_nfo.contains("<title>Updated title</title>"));
    assert!(target_nfo.contains("<future>keep this</future>"));

    let retained_snapshot = runtime
        .library_snapshot
        .lock()
        .await
        .as_ref()
        .expect("previous library snapshot should remain cached")
        .clone();
    assert_eq!(retained_snapshot, expected_cached_snapshot);
    assert!(
        runtime
            .library_scan_warning
            .lock()
            .await
            .as_deref()
            .is_some_and(|warning| warning.contains("simulated ordinary library refresh error"))
    );

    let mut recorded = Vec::new();
    while let Ok(request) = requests.try_recv() {
        recorded.push(request);
    }
    assert_eq!(
        recorded
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        vec!["sendMessage", "editMessageText"]
    );
    let final_text = recorded[1].body["text"]
        .as_str()
        .expect("final Telegram status should contain text");
    assert!(final_text.contains("completed"));
    assert!(final_text.contains("Library refresh warning"));
    assert!(!final_text.contains("failed before it could complete"));
    assert!(!final_text.contains("the file batch completed"));

    drop(runtime);
    drop(library);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn manual_metadata_patch_without_legacy_import_can_preview_and_confirm() {
    let root = temp_cloud_bot_dir("manual-metadata-patch-without-import");
    let (telegram, _requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let source_path = config.downloads.video_dir.join("clip.mp4");
    let source_nfo = config.downloads.video_dir.join("clip.nfo");
    fs::write(&source_path, b"fixture-video").expect("media fixture should write");
    let original_nfo = "<movie><title>Original title</title><future>keep this</future></movie>";
    fs::write(&source_nfo, original_nfo).expect("NFO fixture should write");

    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let library =
        LibraryManager::open(&config.downloads.video_dir).expect("library manager should open");
    let snapshot = library
        .scan(&[])
        .expect("library scan should find the fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("media fixture should appear in the snapshot")
        .id
        .clone();
    drop(library);

    let runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));

    inbox
        .persist(CloudRequest {
            seq: 1,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "metadata_patches": [{
                    "item_id": item_id,
                    "title": "Must require a completed import",
                    "hint_index": 0,
                }]
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("explicit-hint preview should persist");
    let explicit_hint = inbox
        .update(1, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("explicit-hint preview should enter processing");
    dispatch_cloud_record(runtime.clone(), explicit_hint).await;
    let rejected_hint = inbox
        .record(1)
        .expect("explicit-hint receipt should load")
        .expect("explicit-hint receipt should remain present");
    assert_eq!(rejected_hint.status, InboxStatus::Failed);
    assert!(rejected_hint.error.as_deref().is_some_and(|error| {
        error.contains("metadata patches must come from a completed legacy import")
    }));
    assert_eq!(
        fs::read_to_string(&source_nfo).expect("original NFO should remain readable"),
        original_nfo,
        "an unvalidated explicit hint must not change the NFO"
    );

    inbox
        .persist(CloudRequest {
            seq: 2,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "metadata_patches": [{
                    "item_id": item_id,
                    "title": "Manual title",
                }]
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("manual preview should persist");
    let manual_preview = inbox
        .update(2, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("manual preview should enter processing");
    dispatch_cloud_record(runtime.clone(), manual_preview).await;
    let preview_receipt = inbox
        .record(2)
        .expect("manual preview receipt should load")
        .expect("manual preview receipt should remain present");
    assert_eq!(preview_receipt.status, InboxStatus::AwaitingConfirmation);
    assert!(preview_receipt.error.is_none());
    let preview_result = preview_receipt
        .result
        .as_ref()
        .expect("manual preview should store its result");
    assert_eq!(preview_result["library_id"], library_id);
    assert_eq!(preview_result["root_binding"], root_binding);
    let preview_id = preview_result["preview_id"]
        .as_str()
        .expect("manual preview should include an id")
        .to_string();
    let revision = preview_result["revision"]
        .as_str()
        .expect("manual preview should include a revision")
        .to_string();

    inbox
        .persist(CloudRequest {
            seq: 3,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({"preview_id": preview_id, "revision": revision}),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("manual confirmation should persist");
    let confirmation = inbox
        .update(3, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("manual confirmation should enter processing");
    dispatch_cloud_record(runtime.clone(), confirmation).await;

    let completed = inbox
        .record(3)
        .expect("manual confirmation receipt should load")
        .expect("manual confirmation receipt should remain present");
    assert_eq!(completed.status, InboxStatus::Completed);
    assert!(completed.error.is_none());
    let operation: crate::library::BatchMoveResult = serde_json::from_value(
        completed
            .result
            .as_ref()
            .expect("completed confirmation should store its result")["operation"]
            .clone(),
    )
    .expect("manual metadata operation should deserialize");
    assert_eq!(operation.status, crate::library::BatchStatus::Complete);
    assert_eq!(operation.items.len(), 1);
    assert!(operation.items[0].metadata_patched);
    assert!(operation.items[0].error.is_none());

    let completed_preview = inbox
        .record(2)
        .expect("manual preview receipt should reload")
        .expect("manual preview receipt should remain present");
    assert_eq!(completed_preview.status, InboxStatus::Completed);
    let updated_nfo = fs::read_to_string(&source_nfo).expect("patched NFO should remain readable");
    assert!(updated_nfo.contains("<title>Manual title</title>"));
    assert!(updated_nfo.contains("<future>keep this</future>"));

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn oversized_cloud_file_preview_keeps_a_bounded_receipt_and_full_plan() {
    const ITEM_COUNT: usize = 100;
    const IDS_PER_PATCH: usize = 48;

    let root = temp_cloud_bot_dir("oversized-cloud-file-preview");
    let (telegram, _requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let video_root = config.downloads.video_dir.clone();

    let mut item_ids = Vec::with_capacity(ITEM_COUNT);
    let mut source_files = Vec::with_capacity(ITEM_COUNT);
    for item_index in 0..ITEM_COUNT {
        let stem = format!("c{item_index:02}");
        let media = video_root.join(format!("{stem}.mp4"));
        fs::write(&media, b"fixture-video").expect("media fixture should write");
        source_files.push(media);
    }

    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(open_runtime_test_inbox(&video_root).expect("cloud inbox should open"));
    let library = LibraryManager::open(&video_root).expect("library manager should open");
    let snapshot = library
        .scan(&[])
        .expect("initial library scan should index the sidecar groups");
    for item_index in 0..ITEM_COUNT {
        let stem = format!("c{item_index:02}.mp4");
        let item = snapshot
            .items
            .iter()
            .find(|item| item.relative_path == stem)
            .expect("media fixture should be indexed");
        item_ids.push(item.id.clone());
    }
    drop(library);

    let runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));
    let patches = item_ids
        .iter()
        .enumerate()
        .map(|(item_index, item_id)| {
            let source_ids = (0..IDS_PER_PATCH)
                .map(|source_id_index| {
                    format!("cid{:0125}", item_index * IDS_PER_PATCH + source_id_index)
                })
                .collect::<Vec<_>>();
            assert!(source_ids.iter().all(|source_id| source_id.len() == 128));
            serde_json::json!({"item_id": item_id, "source_ids": source_ids})
        })
        .collect::<Vec<_>>();
    let large_request = CloudRequest {
        seq: 1,
        kind: "file_preview".to_string(),
        payload: serde_json::json!({
            "library_id": library_id,
            "root_binding": root_binding,
            "metadata_patches": patches,
        }),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    assert!(
        serde_json::to_vec(&large_request)
            .expect("large preview request should serialize")
            .len()
            < 1024 * 1024,
        "fixture request must fit the existing inbox request limit"
    );
    inbox
        .persist(large_request)
        .expect("large preview request should persist");
    let large_request = inbox
        .update(1, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("large preview request should enter processing");
    dispatch_cloud_record(runtime.clone(), large_request).await;

    let large_preview = inbox
        .record(1)
        .expect("large preview receipt should load")
        .expect("large preview receipt should remain present");
    assert_eq!(large_preview.status, InboxStatus::AwaitingConfirmation);
    assert!(large_preview.error.is_none());
    let large_receipt = large_preview
        .result
        .as_ref()
        .expect("large confirmable preview should keep a bounded receipt");
    assert!(crate::cloud_snapshot_budget::is_valid_compact_file_preview_result(&large_preview));
    assert_eq!(large_receipt["details_incomplete"], true);
    assert_eq!(large_receipt["result_truncated"], true);
    assert_eq!(large_receipt["preview"]["file_preview_summary"], true);
    assert_eq!(large_receipt["preview"]["summary_version"], 1);
    assert_eq!(large_receipt["preview"]["selected_count"], ITEM_COUNT);
    assert_eq!(large_receipt["preview"]["metadata_patch_count"], ITEM_COUNT);
    assert_eq!(
        large_receipt["preview"]["sample_metadata_patches"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(persisted_cloud_preview_count(&video_root), 1);
    assert!(
        (0..ITEM_COUNT)
            .all(|item_index| !video_root.join(format!("c{item_index:02}.nfo")).exists()),
        "summarizing an oversized preview must not apply metadata patches"
    );
    for source in &source_files {
        assert!(
            source.is_file(),
            "preview creation must leave {source:?} in place"
        );
    }
    assert_eq!(
        fs::read(source_files[0].as_path()).expect("primary source should remain readable"),
        b"fixture-video"
    );

    inbox
        .persist(CloudRequest {
            seq: 2,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "metadata_patches": [{
                    "item_id": item_ids[0],
                    "title": "Small preview",
                }]
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("small preview request should persist");
    let small_request = inbox
        .update(2, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("small preview request should enter processing");
    dispatch_cloud_record(runtime.clone(), small_request).await;

    let preview_receipt = inbox
        .record(2)
        .expect("small preview receipt should load")
        .expect("small preview receipt should remain present");
    assert_eq!(preview_receipt.status, InboxStatus::AwaitingConfirmation);
    let result = preview_receipt
        .result
        .as_ref()
        .expect("confirmable preview should keep its receipt result");
    assert_eq!(result["library_id"], library_id);
    assert_eq!(result["root_binding"], root_binding);
    let preview_id = result["preview_id"]
        .as_str()
        .expect("preview receipt should include its ID")
        .to_string();
    let revision = result["revision"]
        .as_str()
        .expect("preview receipt should include its revision")
        .to_string();
    assert_eq!(persisted_cloud_preview_count(&video_root), 2);

    inbox
        .persist(CloudRequest {
            seq: 3,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({"preview_id": preview_id, "revision": revision}),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("small preview confirmation should persist");
    let confirmation = inbox
        .update(3, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("small preview confirmation should enter processing");
    dispatch_cloud_record(runtime.clone(), confirmation).await;

    let completed = inbox
        .record(3)
        .expect("confirmation receipt should load")
        .expect("confirmation receipt should remain present");
    assert_eq!(completed.status, InboxStatus::Completed);
    let operation: crate::library::BatchMoveResult = serde_json::from_value(
        completed
            .result
            .as_ref()
            .expect("confirmation should retain its operation result")["operation"]
            .clone(),
    )
    .expect("operation result should deserialize");
    assert_eq!(operation.status, crate::library::BatchStatus::Complete);
    assert_eq!(
        fs::read_to_string(video_root.join("c00.nfo"))
            .expect("confirmed metadata patch should create its NFO"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<movie>\n  <title>Small preview</title>\n  <localfilename>c00.mp4</localfilename>\n</movie>\n"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn missing_related_preview_does_not_retry_a_durable_primary_outcome() {
    const PRIMARY_SEQ: u64 = 861;
    const MISSING_PREVIEW_SEQ: u64 = 862;

    let root = temp_cloud_bot_dir("missing-related-preview-outcome");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    inbox
        .persist(CloudRequest {
            seq: PRIMARY_SEQ,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({
                "preview_id": "completed-preview",
                "revision": "revision-a"
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("primary request should persist before dispatch");
    let processing = inbox
        .update(PRIMARY_SEQ, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("primary request should be durably processing");
    assert_eq!(processing.status, InboxStatus::Processing);

    let runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));
    let expected_result = serde_json::json!({
        "preview_id": "completed-preview",
        "revision": "revision-a",
        "operation": {"status": "complete"}
    });
    let completed = tokio::time::timeout(
        Duration::from_secs(5),
        persist_cloud_dispatch_outcome(
            &runtime,
            PRIMARY_SEQ,
            CloudDispatchOutcome {
                status: InboxStatus::Completed,
                result: Some(expected_result.clone()),
                error: None,
                related_preview: Some((MISSING_PREVIEW_SEQ, InboxStatus::Completed)),
            },
        ),
    )
    .await
    .is_ok();
    let primary = inbox
        .record(PRIMARY_SEQ)
        .expect("primary receipt should remain readable")
        .expect("primary receipt should remain durable");
    let missing_preview = inbox
        .record(MISSING_PREVIEW_SEQ)
        .expect("missing preview lookup should succeed");
    let no_telegram_calls = requests.try_recv().is_err();

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(root);

    assert!(
        completed,
        "a missing related preview should not keep retrying after the primary result is durable"
    );
    assert_eq!(primary.status, InboxStatus::Completed);
    assert_eq!(primary.result, Some(expected_result));
    assert!(primary.error.is_none());
    assert!(missing_preview.is_none());
    assert!(
        no_telegram_calls,
        "outcome persistence must not repeat Telegram side effects"
    );
}

#[test]
fn oversized_legacy_import_receipt_preserves_a_bounded_mapping_prefix() {
    const SEQ: u64 = 1;
    const RECEIPT_LIMIT: usize = 1024 * 1024 + 64 * 1024;
    let hint_count = crate::library::MAX_LEGACY_HINTS;
    assert_eq!(hint_count, 10_000);
    let root = temp_cloud_bot_dir("oversized-legacy-import-receipt");
    fs::create_dir_all(&root).expect("inbox root should create");
    let inbox = CloudInbox::open(&root).expect("cloud inbox should open");

    let text = (0..hint_count)
        .map(|index| format!("BV1{index:010}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(text.len(), 139_999);
    let request = CloudRequest {
        seq: SEQ,
        kind: "legacy_import".to_string(),
        payload: serde_json::json!({"text": text}),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    inbox
        .persist(request)
        .expect("valid maximum-size legacy input should persist");

    let hints = (0..hint_count)
        .map(|index| SourceHint {
            source_ids: vec![format!("BV1{index:010}")],
            title: Some(format!("Imported title {index}")),
            relative_path: None,
            collection: None,
            origin: HintOrigin::LegacyText,
            requires_confirmation: true,
        })
        .collect::<Vec<_>>();
    let candidates = (0..hint_count)
        .map(|index| LegacyCandidate {
            hint_index: index,
            item_id: format!("item-{index:05}"),
            title: format!("Media title {index}"),
            relative_path: format!("media/{index:05}.mp4"),
            match_kind: "source_id".to_string(),
            ambiguous: false,
            requires_confirmation: true,
        })
        .collect::<Vec<_>>();
    let result = serde_json::json!({
        "revision": "library-revision",
        "library_revision": "library-revision",
        "hints": hints,
        "warnings": [],
        "needs_confirmation": true,
        "candidates": candidates,
    });

    let receipt = inbox
        .persist_dispatch_result(SEQ, InboxStatus::Completed, Some(result), None)
        .expect("oversized legacy import should preserve a useful compact receipt");
    assert_eq!(receipt.status, InboxStatus::Completed);
    assert!(receipt.error.is_none());
    let encoded_len = serde_json::to_vec(&receipt)
        .expect("complete receipt should serialize")
        .len();
    assert!(
        encoded_len <= RECEIPT_LIMIT,
        "the full persisted receipt including its request and truncation warning must fit: {encoded_len} bytes"
    );

    let result = receipt
        .result
        .as_ref()
        .expect("completed import should retain its result");
    let retained_hints = result["hints"]
        .as_array()
        .expect("hints should remain an array");
    let retained_candidates = result["candidates"]
        .as_array()
        .expect("candidates should remain an array");
    assert!(!retained_hints.is_empty());
    assert!(retained_hints.len() < hint_count);
    assert_eq!(retained_candidates.len(), retained_hints.len());
    let warning = result["warnings"]
        .as_array()
        .and_then(|warnings| warnings.iter().find_map(serde_json::Value::as_str))
        .expect("truncation warning should remain visible");
    assert!(warning.contains("truncated"));
    assert!(warning.contains("re-import a smaller selection"));

    for (index, (hint, candidate)) in retained_hints.iter().zip(retained_candidates).enumerate() {
        assert_eq!(candidate["hint_index"].as_u64(), Some(index as u64));
        assert_eq!(
            hint["source_ids"][0].as_str(),
            Some(format!("BV1{index:010}").as_str())
        );
        assert_eq!(
            candidate["item_id"].as_str(),
            Some(format!("item-{index:05}").as_str())
        );
    }

    drop(inbox);
    let reopened = CloudInbox::open(&root).expect("cloud inbox should reopen");
    let reopened_receipt = reopened
        .record(SEQ)
        .expect("persisted import receipt should reload")
        .expect("completed import receipt should remain durable");
    assert_eq!(reopened_receipt.status, InboxStatus::Completed);
    assert_eq!(reopened_receipt.result, receipt.result);
    assert!(
        serde_json::to_vec(&reopened_receipt)
            .expect("reopened receipt should serialize")
            .len()
            <= RECEIPT_LIMIT
    );

    drop(reopened);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn dispatched_legacy_mapping_survives_management_history_eviction_and_reopen() {
    const LEGACY_IMPORT_SEQ: u64 = 1;
    const PREVIEW_SEQ: u64 = 101;
    const SELECTED_HINT_INDEX: usize = 1_000;

    let root = temp_cloud_bot_dir("legacy-mapping-management-eviction");
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    fs::write(
        config.downloads.video_dir.join("clip.mp4"),
        b"fixture-video",
    )
    .expect("library media fixture should write");

    let queue = Arc::new(QueueManager::open(&config).expect("queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let library =
        LibraryManager::open(&config.downloads.video_dir).expect("library manager should open");
    let snapshot = library
        .scan(&[])
        .expect("library scan should find the media fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("fixture media should appear in the library")
        .id
        .clone();
    drop(library);

    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let mut hints = (0..=SELECTED_HINT_INDEX)
        .map(|index| SourceHint {
            source_ids: Vec::new(),
            title: Some(format!("unselected hint {index}")),
            relative_path: None,
            collection: None,
            origin: HintOrigin::LegacyText,
            requires_confirmation: false,
        })
        .collect::<Vec<_>>();
    hints[SELECTED_HINT_INDEX] = SourceHint {
        source_ids: vec!["BV1xx411c7mD".to_string()],
        title: Some("Imported title".to_string()),
        relative_path: None,
        collection: None,
        origin: HintOrigin::LegacyText,
        requires_confirmation: true,
    };
    let candidate = LegacyCandidate {
        hint_index: SELECTED_HINT_INDEX,
        item_id: item_id.clone(),
        title: "clip".to_string(),
        relative_path: "clip.mp4".to_string(),
        match_kind: "source_id".to_string(),
        ambiguous: false,
        requires_confirmation: true,
    };
    inbox
        .persist(CloudRequest {
            seq: LEGACY_IMPORT_SEQ,
            kind: "legacy_import".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "text":"Imported title https://www.bilibili.com/video/BV1xx411c7mD"
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("legacy source receipt should persist");
    inbox
        .update(LEGACY_IMPORT_SEQ, |record| {
            record.status = InboxStatus::Completed;
            record.result = Some(serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "hints": hints,
                "candidates": [candidate],
            }));
        })
        .expect("legacy source receipt should complete");

    for seq in 2..=100_u64 {
        inbox
            .persist(CloudRequest {
                seq,
                kind: "library_scan".to_string(),
                payload: serde_json::json!({}),
                created_at: now_millis(),
                extra: serde_json::Map::new(),
            })
            .expect("management receipt should persist");
        inbox
            .update(seq, |record| record.status = InboxStatus::Completed)
            .expect("management receipt should complete");
    }
    let (before_preview, _) = inbox
        .state_records_bounded(0)
        .expect("management state should remain readable");
    assert_eq!(before_preview.len(), 100);
    assert!(
        before_preview
            .iter()
            .any(|record| record.request.seq == LEGACY_IMPORT_SEQ)
    );

    drop(inbox);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should reopen"),
    );
    let mut recovered_state = None;
    for _ in 0..16 {
        if let Ok((records, _)) = inbox.state_records_bounded(0) {
            recovered_state = Some(records);
            break;
        }
    }
    let recovered_state = recovered_state.expect("bounded inbox recovery should finish");
    assert!(
        recovered_state
            .iter()
            .any(|record| record.request.seq == LEGACY_IMPORT_SEQ)
    );
    assert_eq!(
        inbox
            .completed_legacy_import_records_bounded()
            .expect("reopened import index should resolve its source")
            .len(),
        1
    );

    let preview_request = CloudRequest {
        seq: PREVIEW_SEQ,
        kind: "file_preview".to_string(),
        payload: serde_json::json!({
            "library_id": library_id,
            "root_binding": root_binding,
            "metadata_patches": [{
                "item_id": item_id,
                "title": "Imported title",
                "source_ids": ["BV1xx411c7mD"],
                "hint_index": SELECTED_HINT_INDEX,
            }]
        }),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    inbox
        .persist(preview_request)
        .expect("new file preview should persist");
    let (after_preview_persist, _) = inbox
        .state_records_bounded(0)
        .expect("management history should remain readable after eviction");
    assert_eq!(after_preview_persist.len(), 100);
    assert!(
        !after_preview_persist
            .iter()
            .any(|record| record.request.seq == LEGACY_IMPORT_SEQ)
    );
    assert_eq!(
        inbox
            .completed_legacy_import_records_bounded()
            .expect("the evicted UI receipt should remain available to validation")
            .first()
            .map(|record| record.request.seq),
        Some(LEGACY_IMPORT_SEQ)
    );
    let processing_preview = inbox
        .update(PREVIEW_SEQ, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("file preview should enter processing");

    let runtime = make_runtime(telegram, config, queue, Arc::clone(&inbox));
    dispatch_cloud_record(runtime.clone(), processing_preview).await;
    let preview_receipt = inbox
        .record(PREVIEW_SEQ)
        .expect("file preview receipt should load")
        .expect("file preview receipt should remain present");
    assert_eq!(preview_receipt.status, InboxStatus::AwaitingConfirmation);
    assert_eq!(
        preview_receipt
            .result
            .as_ref()
            .and_then(|result| result["library_id"].as_str()),
        Some(library_id.as_str()),
        "the durable preview must retain the library whose identity was captured"
    );
    assert_eq!(
        preview_receipt
            .result
            .as_ref()
            .and_then(|result| result["root_binding"].as_str()),
        Some(root_binding.as_str()),
        "the durable preview must retain its original root binding"
    );
    let stored_preview = preview_receipt
        .result
        .as_ref()
        .and_then(|result| result.get("preview"))
        .expect("valid legacy mapping should produce a preview");
    assert_eq!(
        stored_preview["metadata_patches"][0]["item_id"].as_str(),
        Some(item_id.as_str())
    );
    assert!(
        telegram_requests.try_recv().is_err(),
        "local preview dispatch should not call Telegram APIs"
    );

    drop(runtime);
    drop(inbox);
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

#[test]
fn refresh_warning_does_not_change_a_partial_batch_summary() {
    let result = crate::library::BatchMoveResult {
        id: "partial-batch".to_string(),
        revision: "revision-a".to_string(),
        status: crate::library::BatchStatus::Partial,
        retryable_access_error: false,
        items: Vec::new(),
        warnings: Vec::new(),
    };

    let message = render_cloud_batch_result_with_refresh_warning(
        &result,
        Some("Library refresh failed after file confirmation: simulated error"),
    );

    assert!(message.contains("File batch partial-batch partially completed"));
    assert!(message.contains("Library refresh warning"));
    assert!(message.contains("run a fresh preview before confirming again"));
    assert!(!message.contains("retry the same confirmation"));
    assert!(!message.contains("the file batch completed"));
}

#[test]
fn cloud_batch_result_retry_advice_matches_confirmation_availability() {
    let cases = [
        (
            crate::library::BatchStatus::Complete,
            false,
            None,
            Some("fresh preview"),
        ),
        (
            crate::library::BatchStatus::Complete,
            true,
            None,
            Some("fresh preview"),
        ),
        (
            crate::library::BatchStatus::Partial,
            true,
            Some("Retry the same confirmation after local file access recovers."),
            Some("fresh preview"),
        ),
        (
            crate::library::BatchStatus::Partial,
            false,
            Some("run a fresh preview before confirming again"),
            Some("retry the same confirmation"),
        ),
        (
            crate::library::BatchStatus::Failed,
            true,
            Some("Retry the same confirmation after local file access recovers."),
            Some("fresh preview"),
        ),
        (
            crate::library::BatchStatus::Failed,
            false,
            Some("run a fresh preview before confirming again"),
            Some("retry the same confirmation"),
        ),
    ];

    for (status, retryable_access_error, expected, unexpected) in cases {
        let result = crate::library::BatchMoveResult {
            id: "advice-matrix".to_string(),
            revision: "revision-a".to_string(),
            status,
            retryable_access_error,
            items: Vec::new(),
            warnings: Vec::new(),
        };
        let message = render_cloud_batch_result(&result);
        if let Some(expected) = expected {
            assert!(
                message.contains(expected),
                "{status:?} with retryable_access_error={retryable_access_error} should contain {expected:?}: {message}"
            );
        } else {
            let lowercase_message = message.to_ascii_lowercase();
            assert!(
                !lowercase_message.contains("confirmation")
                    && !lowercase_message.contains("fresh preview"),
                "completed batches should not include retry advice: {message}"
            );
        }
        if let Some(unexpected) = unexpected {
            let lowercase_message = message.to_ascii_lowercase();
            assert!(
                !lowercase_message.contains(unexpected),
                "{status:?} with retryable_access_error={retryable_access_error} should not contain {unexpected:?}: {message}"
            );
        }
    }
}

fn cloud_telegram_update(seq: u64, update_id: i64) -> CloudRequest {
    cloud_telegram_update_with_text(seq, update_id, "/queue")
}

fn cloud_telegram_update_with_text(seq: u64, update_id: i64, text: &str) -> CloudRequest {
    let request = CloudRequest {
        seq,
        kind: "telegram".to_string(),
        payload: serde_json::json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id,
                "chat": {"id": 123_456_789, "type": "private"},
                "from": {"id": 123_456_789},
                "text": text
            }
        }),
        created_at: 1_790_000_000_000,
        extra: serde_json::Map::new(),
    };
    cloud_request_with_envelope_identity(request, &format!("telegram-update-{update_id}"))
}

fn cloud_request_with_envelope_identity(
    mut request: CloudRequest,
    request_id: &str,
) -> CloudRequest {
    let payload = serde_json::to_vec(&request.payload).expect("payload should serialize");
    request.extra.insert(
        "request_id".to_string(),
        serde_json::Value::String(request_id.to_string()),
    );
    request.extra.insert(
        "payload_hash".to_string(),
        serde_json::Value::String(format!("{:x}", Sha256::digest(payload))),
    );
    request
}

fn cloud_ack_receipt_matches_request(receipt: &serde_json::Value, request: &CloudRequest) -> bool {
    receipt["seq"].as_u64() == Some(request.seq)
        && receipt["kind"].as_str() == Some(request.kind.as_str())
        && receipt["created_at"].as_u64() == Some(request.created_at)
        && receipt["request_id"].as_str()
            == request
                .extra
                .get("request_id")
                .and_then(serde_json::Value::as_str)
        && receipt["payload_hash"].as_str()
            == request
                .extra
                .get("payload_hash")
                .and_then(serde_json::Value::as_str)
}

#[cfg(unix)]
#[test]
fn cloud_database_epoch_scopes_reused_sequence_without_replacing_old_receipt() {
    const SEQ: u64 = 77;
    const OLD_EPOCH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEW_EPOCH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let root = temp_cloud_bot_dir("database-epoch-sequence-scope");
    fs::create_dir_all(&root).expect("cloud root should create");
    let old_inbox =
        CloudInbox::open_for_epoch(&root, OLD_EPOCH).expect("old epoch inbox should open");
    let old_request = cloud_telegram_update_with_text(SEQ, 7_701, "/queue");
    old_inbox
        .persist(old_request.clone())
        .expect("old epoch request should persist");
    let old_result = serde_json::json!({"preview_id":"old-preview","completed":true});
    old_inbox
        .persist_dispatch_result(SEQ, InboxStatus::Completed, Some(old_result.clone()), None)
        .expect("old epoch receipt should become completed");
    let old_record_path = old_inbox.record_path_for_test(SEQ);
    let old_record_bytes = fs::read(&old_record_path).expect("old receipt bytes should read");
    let (old_device, old_inode) = {
        let old_identity = fs::metadata(&old_record_path).expect("old receipt should stat");
        (old_identity.dev(), old_identity.ino())
    };
    drop(old_inbox);

    let new_inbox = CloudInbox::open_for_epoch(&root, NEW_EPOCH)
        .expect("new epoch inbox should open independently");
    assert!(
        new_inbox
            .records()
            .expect("new epoch records should list")
            .is_empty(),
        "a reused sequence must not inherit the prior epoch's completed confirmation"
    );
    let new_request = cloud_telegram_update_with_text(SEQ, 7_702, "/help");
    new_inbox
        .persist(new_request.clone())
        .expect("the new epoch may safely use the same sequence");
    let new_record = new_inbox
        .record(SEQ)
        .expect("new epoch record should load")
        .expect("new epoch record should exist");
    assert_eq!(new_record.request, new_request);
    assert_eq!(new_record.status, InboxStatus::Pending);
    assert_ne!(new_inbox.record_path_for_test(SEQ), old_record_path);

    let old_identity_after = fs::metadata(&old_record_path).expect("old receipt should remain");
    assert_eq!(old_identity_after.dev(), old_device);
    assert_eq!(old_identity_after.ino(), old_inode);
    assert_eq!(
        fs::read(&old_record_path).expect("old receipt bytes should remain readable"),
        old_record_bytes,
        "writing the new namespace must not replace or mutate the old receipt"
    );
    drop(new_inbox);

    let reopened_old =
        CloudInbox::open_for_epoch(&root, OLD_EPOCH).expect("old epoch should remain reopenable");
    let reopened_record = reopened_old
        .record(SEQ)
        .expect("old epoch receipt should load after reopen")
        .expect("old completed receipt should remain present");
    assert_eq!(reopened_record.request, old_request);
    assert_eq!(reopened_record.status, InboxStatus::Completed);
    assert_eq!(reopened_record.result, Some(old_result));

    drop(reopened_old);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn cloud_rest_epoch_mismatch_keeps_reconciliation_closed_without_ack_or_dispatch() {
    const ACTUAL_EPOCH: &str = "cccccccccccccccccccccccccccccccc";

    let root = temp_cloud_bot_dir("database-epoch-rest-mismatch");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir)
            .expect("epoch-scoped cloud inbox should open"),
    );
    let existing_local = cloud_telegram_update_with_text(702, 7_020, "/help");
    inbox
        .persist(existing_local.clone())
        .expect("local pending work should be durable before reconciliation");
    let remote = cloud_telegram_update_with_text(703, 7_030, "/queue");
    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api_with_epoch(
            config.downloads.video_dir.clone(),
            vec![remote.clone()],
            ACTUAL_EPOCH.to_string(),
        )
        .await;
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");

    let error = sync_cloud_backlog(&runtime)
        .await
        .expect_err("a different authoritative epoch must stop reconciliation");
    let epoch_error = error
        .downcast_ref::<CloudDatabaseEpochChanged>()
        .expect("REST epoch mismatch should remain a typed fatal condition");
    assert_eq!(epoch_error.expected, crate::cloud::TEST_DATABASE_EPOCH);
    assert_eq!(epoch_error.actual, ACTUAL_EPOCH);
    assert!(runtime.epoch_fatal.is_signaled());
    assert!(
        !runtime
            .reconciliation_complete
            .load(AtomicOrdering::Acquire)
    );
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        0,
        "an epoch mismatch must not publish Cloud readiness"
    );
    assert_eq!(cloud_state.fetch_count.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(cloud_state.ack_count.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(
        inbox
            .record(existing_local.seq)
            .expect("existing local receipt should remain readable")
            .expect("existing local receipt should remain present")
            .status,
        InboxStatus::Pending
    );
    assert!(
        inbox
            .record(remote.seq)
            .expect("mismatched remote sequence should be checked")
            .is_none(),
        "a request from another epoch must not enter the local inbox"
    );

    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    tokio::time::timeout(Duration::from_secs(2), dispatcher)
        .await
        .expect("fatal epoch latch should stop dispatch promptly")
        .expect("dispatcher should not panic");
    assert!(
        telegram_requests.try_recv().is_err(),
        "no Telegram dispatch should start while the database epoch is unknown"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn cloud_sequence_conflict_rotates_only_matching_remote_envelope_and_stops() {
    const NEXT_EPOCH: &str = "dddddddddddddddddddddddddddddddd";
    const SEQ: u64 = 811;

    let root = temp_cloud_bot_dir("database-epoch-sequence-conflict");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir)
            .expect("epoch-scoped cloud inbox should open"),
    );
    let existing_local = cloud_telegram_update_with_text(SEQ, 8_110, "/help");
    inbox
        .persist(existing_local.clone())
        .expect("the prior local envelope should be durable");
    let record_path = inbox.record_path_for_test(SEQ);
    let original_bytes = fs::read(&record_path).expect("old receipt bytes should read");
    let (original_device, original_inode) = {
        let original_identity = fs::metadata(&record_path).expect("old receipt should stat");
        (original_identity.dev(), original_identity.ino())
    };

    let remote = cloud_request_with_envelope_identity(
        cloud_telegram_update_with_text(SEQ, 8_111, "/queue"),
        "telegram-update-811",
    );
    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api_with_epoch(
            config.downloads.video_dir.clone(),
            vec![remote.clone()],
            crate::cloud::TEST_DATABASE_EPOCH.to_string(),
        )
        .await;
    *cloud_state
        .rotate_epoch_to
        .lock()
        .expect("fake rotation lock should remain healthy") = Some(NEXT_EPOCH.to_string());
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");

    let error = sync_cloud_backlog(&runtime)
        .await
        .expect_err("a reused sequence with another envelope must enter fatal CAS recovery");
    let epoch_error = error
        .downcast_ref::<CloudDatabaseEpochChanged>()
        .expect("successful CAS rotation should request a process restart");
    assert_eq!(epoch_error.expected, crate::cloud::TEST_DATABASE_EPOCH);
    assert_eq!(epoch_error.actual, NEXT_EPOCH);
    assert!(runtime.epoch_fatal.is_signaled());
    assert!(
        !runtime
            .reconciliation_complete
            .load(AtomicOrdering::Acquire)
    );
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        0,
        "a sequence collision must not publish Cloud readiness"
    );
    assert_eq!(cloud_state.fetch_count.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(cloud_state.ack_count.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(
        cloud_state
            .epoch_recovery_requests
            .lock()
            .expect("fake recovery list should remain healthy")
            .as_slice(),
        &[serde_json::json!({
            "seq": SEQ,
            "request_id": "telegram-update-811",
            "payload_hash": remote.extra["payload_hash"],
            "kind": remote.kind,
            "created_at": remote.created_at
        })],
        "the recovery CAS must bind the original sequence and exact remote envelope identity"
    );
    assert_eq!(
        *cloud_state
            .database_epoch
            .lock()
            .expect("fake epoch lock should remain healthy"),
        NEXT_EPOCH,
        "the fake server should rotate only after a matching CAS"
    );
    let local_after = inbox
        .record(SEQ)
        .expect("prior local record should remain readable")
        .expect("prior local record should remain present");
    assert_eq!(local_after.request, existing_local);
    assert_eq!(local_after.status, InboxStatus::Pending);
    let identity_after = fs::metadata(&record_path).expect("old receipt should remain on disk");
    assert_eq!(identity_after.dev(), original_device);
    assert_eq!(identity_after.ino(), original_inode);
    assert_eq!(
        fs::read(&record_path).expect("old receipt bytes should remain readable"),
        original_bytes,
        "sequence conflict recovery must not overwrite the old epoch receipt"
    );

    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    tokio::time::timeout(Duration::from_secs(2), dispatcher)
        .await
        .expect("fatal epoch latch should stop dispatch promptly")
        .expect("dispatcher should not panic");
    assert!(
        telegram_requests.try_recv().is_err(),
        "no Telegram dispatch should start after sequence-conflict recovery"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn cloud_ack_does_not_clear_a_replacement_envelope_with_the_same_sequence() {
    const SEQ: u64 = 812;

    let root = temp_cloud_bot_dir("ack-envelope-replacement");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );

    let fetched = cloud_telegram_update_with_text(SEQ, 8_120, "/queue");
    let replacement = cloud_telegram_update_with_text(SEQ, 8_121, "/help");
    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api(config.downloads.video_dir.clone(), vec![fetched.clone()]).await;
    *cloud_state
        .replace_pending_before_ack
        .lock()
        .expect("fake ACK replacement lock should remain healthy") = Some(replacement.clone());
    let (telegram, _telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");

    let error = sync_cloud_backlog(&runtime)
        .await
        .expect_err("an ACK for the fetched envelope must reject a same-sequence replacement");
    let conflict = error
        .downcast_ref::<crate::cloud::CloudInboxSequenceConflict>()
        .expect("an ACK identity collision should remain a typed sequence conflict");
    assert_eq!(conflict.seq, SEQ);
    assert!(
        !runtime
            .reconciliation_complete
            .load(AtomicOrdering::Acquire),
        "the authoritative backlog is not reconciled after an identity conflict"
    );
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        0,
        "a rejected old ACK must not publish readiness"
    );
    assert_eq!(cloud_state.ack_count.load(AtomicOrdering::SeqCst), 1);
    let pending_after_ack = cloud_state
        .pending
        .lock()
        .expect("fake pending list should remain healthy")
        .clone();
    assert_eq!(
        pending_after_ack.as_slice(),
        std::slice::from_ref(&replacement),
        "the replacement envelope must remain pending after the old identity is rejected"
    );

    let receipts = cloud_state
        .ack_request_bodies
        .lock()
        .expect("fake ACK request list should remain healthy")[0]["receipts"]
        .as_array()
        .expect("ACK should carry exact receipt identities")
        .clone();
    assert_eq!(receipts.len(), 1);
    assert!(cloud_ack_receipt_matches_request(&receipts[0], &fetched));
    assert!(
        !cloud_ack_receipt_matches_request(&receipts[0], &replacement),
        "the sent ACK must identify the fetched envelope, not the replacement"
    );

    let local = inbox
        .record(SEQ)
        .expect("durable fetched request should remain readable")
        .expect("durable fetched request should remain on disk");
    assert_eq!(local.request, fetched);
    assert_eq!(local.status, InboxStatus::Pending);

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn cloud_rest_persists_before_ack_and_recovers_duplicate_backlog_after_restart() {
    let root = temp_cloud_bot_dir("rest-ack-restart");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let newer = cloud_telegram_update(9, 90);
    let older = cloud_telegram_update(2, 20);
    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) = spawn_fake_cloud_api(
        config.downloads.video_dir.clone(),
        vec![newer, older.clone(), older],
    )
    .await;
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;

    let mut first_runtime = make_runtime(
        telegram.clone(),
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    first_runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");
    assert!(sync_cloud_backlog(&first_runtime).await.is_err());
    assert_eq!(
        first_runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        0,
        "a failed authoritative ACK must not emit Cloud readiness"
    );
    assert!(
        cloud_state.durable_before_ack.load(AtomicOrdering::SeqCst),
        "mock Worker must observe the complete private inbox record before ACK"
    );
    let first_records = inbox.records().expect("first request should persist");
    assert_eq!(
        first_records
            .iter()
            .map(|record| record.request.seq)
            .collect::<Vec<_>>(),
        vec![2, 9],
        "every unique request in the REST page must be durable before its batch ACK"
    );
    assert_eq!(first_records[0].status, InboxStatus::Pending);
    assert_eq!(first_records[1].status, InboxStatus::Pending);
    drop(first_runtime);
    drop(inbox);

    // Reopening models process restart after durable persistence but before a successful ACK.
    let reopened_inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir)
            .expect("pending cloud inbox should recover after restart"),
    );
    let mut runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&reopened_inbox),
    );
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");
    sync_cloud_backlog(&runtime)
        .await
        .expect("redelivered requests should persist and ACK");
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        1,
        "readiness should be emitted after the full authoritative backlog is durable and ACKed"
    );
    let records = reopened_inbox
        .records()
        .expect("recovered inbox records should list");
    assert_eq!(
        records
            .iter()
            .map(|record| record.request.seq)
            .collect::<Vec<_>>(),
        vec![2, 9],
        "out-of-order and duplicate delivery should retain each exact sequence once"
    );
    assert!(
        records
            .iter()
            .all(|record| record.status == InboxStatus::Pending)
    );

    // The real dispatcher consumes the recovered durable inbox and sends a reply for each
    // distinct cloud sequence. Repeated seq=2 in the REST response must not execute twice.
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    for _ in 0..2 {
        let request = tokio::time::timeout(Duration::from_secs(5), telegram_requests.recv())
            .await
            .expect("dispatcher should respond to recovered /queue updates")
            .expect("mock Telegram should receive a response");
        assert_eq!(request.method, "sendMessage");
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let records = reopened_inbox
                .records()
                .expect("request results should load");
            if records
                .iter()
                .all(|record| record.status == InboxStatus::Completed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("all distinct requests should complete");
    assert!(
        telegram_requests.try_recv().is_err(),
        "duplicate seq must not send a second reply"
    );
    sync_cloud_backlog(&runtime)
        .await
        .expect("empty backlog should remain safe after duplicate delivery");
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        1,
        "later successful reconciliations must not repeat the Cloud readiness marker"
    );
    assert!(
        telegram_requests.try_recv().is_err(),
        "empty backlog must not replay a completed request"
    );

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(reopened_inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn cloud_readiness_requires_durable_persistence_and_ack_then_emits_once() {
    let root = temp_cloud_bot_dir("readiness-durable-ack");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox_provider = Arc::new(FailOnceInboxFileProvider::default());
    let provider: Arc<dyn QueueFileProvider> = inbox_provider.clone();
    let inbox = Arc::new(
        open_runtime_test_inbox_with_file_provider(&config.downloads.video_dir, provider)
            .expect("cloud inbox should open with retryable test storage"),
    );
    let request = cloud_telegram_update_with_text(401, 401, "/help");
    let request_path = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        request.seq,
    );
    inbox_provider.fail_next_write_to(request_path);
    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api(config.downloads.video_dir.clone(), vec![request]).await;
    let telegram = TelegramClient::with_test_api_base_url(
        TEST_TELEGRAM_TOKEN.to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    let mut runtime = make_runtime(telegram, config, queue.clone(), inbox.clone());
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");

    let persistence_error = sync_cloud_backlog(&runtime)
        .await
        .expect_err("an inbox write failure must stop reconciliation before ACK");
    assert!(
        format!("{persistence_error:#}").contains("simulated one-time inbox storage failure"),
        "the reconciliation failure should retain its inbox persistence cause"
    );
    assert_eq!(cloud_state.ack_count.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        0,
        "an inbox persistence failure must not emit Cloud readiness"
    );

    assert!(
        sync_cloud_backlog(&runtime).await.is_err(),
        "the mock's failed ACK response must also keep Cloud unready"
    );
    assert_eq!(cloud_state.ack_count.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        0,
        "durable persistence without a successful ACK is not full reconciliation"
    );

    sync_cloud_backlog(&runtime)
        .await
        .expect("the redelivered durable request should eventually reconcile");
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        1,
        "the first complete durable-and-ACKed reconciliation should emit readiness"
    );
    sync_cloud_backlog(&runtime)
        .await
        .expect("later empty reconciliation should succeed");
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        1,
        "periodic successful reconciliations must not repeat readiness"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn startup_recovery_defers_ack_and_keeps_the_authoritative_page_in_memory() {
    let root = temp_cloud_bot_dir("startup-recovery-no-ack");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = open_runtime_test_inbox(&config.downloads.video_dir)
        .expect("cloud inbox should open for history fixture");
    for seq in 1..=120 {
        inbox
            .persist(cloud_telegram_update(seq, seq as i64))
            .expect("history request should persist");
        inbox
            .persist_dispatch_result(seq, InboxStatus::Completed, None, None)
            .expect("history request should be terminal");
    }
    drop(inbox);

    let pending = cloud_telegram_update(200, 200);
    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api(config.downloads.video_dir.clone(), vec![pending]).await;
    cloud_state
        .fail_first_ack
        .store(false, AtomicOrdering::SeqCst);
    let inbox_directory = runtime_test_inbox_directory(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
    );
    let (provider, read_started, release_read) = PauseOnDirectoryReadProvider::new(inbox_directory);
    let provider_trait: Arc<dyn QueueFileProvider> = provider.clone();
    let inbox = Arc::new(
        open_runtime_test_inbox_with_file_provider(&config.downloads.video_dir, provider_trait)
            .expect("bounded inbox recovery should start"),
    );
    provider.arm();
    let telegram = TelegramClient::with_test_api_base_url(
        TEST_TELEGRAM_TOKEN.to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    let mut runtime = make_runtime(telegram, config.clone(), queue.clone(), inbox.clone());
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");

    let sync_runtime = runtime.clone();
    let sync_task = tokio::spawn(async move { sync_cloud_backlog(&sync_runtime).await });
    tokio::task::spawn_blocking(move || read_started.recv_timeout(Duration::from_secs(5)))
        .await
        .expect("recovery pause waiter should join")
        .expect("initial recovery should reach its controlled read");
    assert_eq!(cloud_state.fetch_count.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(cloud_state.ack_count.load(AtomicOrdering::SeqCst), 0);
    let incoming_path = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        200,
    );
    assert!(
        !incoming_path.exists(),
        "the incoming envelope must remain unwritten while the startup index is incomplete"
    );
    assert!(
        !sync_task.is_finished(),
        "backlog reconciliation must wait rather than ACK an incomplete recovery"
    );
    release_read
        .send(())
        .expect("test should release the bounded recovery read");
    tokio::time::timeout(Duration::from_secs(10), sync_task)
        .await
        .expect("backlog recovery should finish within its bounded history fixture")
        .expect("backlog sync task should not panic")
        .expect("recovered backlog request should persist and ACK");

    assert_eq!(cloud_state.fetch_count.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(cloud_state.ack_count.load(AtomicOrdering::SeqCst), 1);
    assert!(cloud_state.durable_before_ack.load(AtomicOrdering::SeqCst));
    assert!(
        cloud_state
            .pending
            .lock()
            .expect("fake cloud pending lock should remain healthy")
            .is_empty()
    );
    assert_eq!(
        inbox
            .record(200)
            .expect("persisted request should load")
            .expect("request should be durable after ACK")
            .status,
        InboxStatus::Pending
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn completed_queue_publication_refreshes_the_cloud_library_snapshot() {
    let root = temp_cloud_bot_dir("publication-refresh");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let telegram = TelegramClient::with_test_api_base_url(
        TEST_TELEGRAM_TOKEN.to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    let runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let watcher = tokio::spawn(cloud_library_publication_watcher(runtime.clone()));

    let task_id = "cloud-publication-refresh-task";
    queue
        .create(TaskRecord::new(
            task_id.to_string(),
            1,
            1,
            123_456_789,
            Some(123_456_789),
            0,
            JobRequest::Youtube {
                url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
            },
        ))
        .expect("queue task should persist");
    queue
        .set_status(task_id, TaskStatus::Running, None)
        .expect("queue task should start");
    let running = queue
        .get(task_id)
        .expect("running queue task should load")
        .expect("running queue task should exist");
    queue
        .begin_verification_if_generation(task_id, running.generation)
        .expect("verification should begin")
        .expect("queue task should remain current");
    let media_path = config.downloads.video_dir.join("published.mp4");
    std::fs::write(&media_path, b"published fixture")
        .expect("published media fixture should write");
    queue
        .complete_if_generation(
            task_id,
            running.generation,
            media_path.display().to_string(),
            std::slice::from_ref(&media_path),
            std::collections::BTreeMap::new(),
        )
        .expect("published output should complete")
        .expect("queue record should remain current");

    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if runtime.library_snapshot.lock().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("queue publication should trigger a cached library rescan");

    watcher.abort();
    let _ = watcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn cloud_queue_command_progresses_while_management_job_waits_at_barrier() {
    let root = temp_cloud_bot_dir("slow-management");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));

    let management_runtime = runtime.clone();
    let (started_sender, started_receiver) = oneshot::channel();
    let release_management = Arc::new(Notify::new());
    let management_release = Arc::clone(&release_management);
    let management_task = tokio::spawn(async move {
        let _permit = management_runtime
            .management_dispatch
            .acquire_owned()
            .await
            .expect("management semaphore should remain open");
        let _ = started_sender.send(());
        management_release.notified().await;
    });
    started_receiver
        .await
        .expect("slow management job should reach barrier");

    let request = CloudRequest {
        seq: 1,
        kind: "telegram".to_string(),
        payload: serde_json::json!({
            "update_id": 77,
            "message": {
                "message_id": 9,
                "chat": {"id": 123_456_789, "type": "private"},
                "from": {"id": 123_456_789},
                "text": "/queue"
            }
        }),
        created_at: 100,
        extra: serde_json::Map::new(),
    };
    inbox
        .persist(request)
        .expect("Telegram envelope should persist");
    let record = inbox
        .pending()
        .expect("pending update should list")
        .remove(0);
    let telegram_runtime = runtime.clone();
    let telegram_task = tokio::spawn(async move {
        let _permit = telegram_runtime
            .telegram_dispatch
            .clone()
            .acquire_owned()
            .await
            .expect("Telegram semaphore should remain open");
        dispatch_cloud_record(telegram_runtime, record).await;
    });

    let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("queue response should not wait for management barrier")
        .expect("fake Telegram should observe queue response");
    assert_eq!(request.method, "sendMessage");
    telegram_task
        .await
        .expect("Telegram dispatch should finish while management is blocked");
    assert!(!management_task.is_finished());
    assert_eq!(
        inbox.records().expect("request result should persist")[0].status,
        InboxStatus::Completed
    );

    release_management.notify_one();
    management_task
        .await
        .expect("management barrier task should join");
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn file_batch_reuses_one_telegram_message_and_edits_it() {
    let root = temp_cloud_bot_dir("batch-message");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let request = CloudRequest {
        seq: 31,
        kind: "file_preview".to_string(),
        payload: serde_json::json!({"item_ids": ["item-a"], "target_relative_dir": ""}),
        created_at: 100,
        extra: serde_json::Map::new(),
    };
    inbox
        .persist(request)
        .expect("preview request should persist");
    inbox
        .update(31, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "preview_id": "preview-a",
                "revision": "revision-a",
                "preview": {}
            }));
        })
        .expect("preview result should persist");
    let runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));

    assert_eq!(
        begin_cloud_batch_message(&runtime, 31, "preview-a")
            .await
            .expect("first batch message should send"),
        Some(1000)
    );
    assert_eq!(
        begin_cloud_batch_message(&runtime, 31, "preview-a")
            .await
            .expect("retry should reuse the message"),
        Some(1000)
    );
    let mut recorded = Vec::new();
    while let Ok(request) = requests.try_recv() {
        recorded.push(request);
    }
    assert_eq!(
        recorded
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        vec!["sendMessage", "editMessageText"]
    );
    assert_eq!(recorded[1].body["message_id"].as_i64(), Some(1000));
    assert_eq!(recorded[1].body["chat_id"].as_i64(), Some(123_456_789));
    let stored = inbox.records().expect("batch receipt should load");
    assert_eq!(
        stored[0]
            .result
            .as_ref()
            .and_then(|result| result["telegram_status_message_id"].as_i64()),
        Some(1000)
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn failed_file_confirmation_edits_the_started_batch_message() {
    let root = temp_cloud_bot_dir("batch-message-failure");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let source_path = config.downloads.video_dir.join("clip.mp4");
    fs::write(&source_path, b"original media contents").expect("media fixture should write");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let library =
        LibraryManager::open_with_preview_cleanup_gate(&config.downloads.video_dir, inbox.clone())
            .expect("library manager should open with inbox cleanup coordination");
    let snapshot = library
        .scan(&[])
        .expect("library scan should find the media fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("media fixture should appear in the library")
        .id
        .clone();
    let preview = library
        .preview(
            std::slice::from_ref(&item_id),
            "organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("valid media should produce a persistent move preview");
    let preview_id = preview.id.clone();
    let preview_revision = preview.revision.clone();
    inbox
        .persist(CloudRequest {
            seq: 41,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "item_ids": [item_id],
                "target_relative_dir": "organized"
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("preview request should persist");
    inbox
        .update(41, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "preview_id": preview_id,
                "revision": preview_revision,
                "preview": preview,
            }));
        })
        .expect("preview confirmation receipt should persist");
    let changed_contents = b"media contents changed after preview";
    fs::write(&source_path, changed_contents).expect("source should change after preview creation");
    inbox
        .persist(CloudRequest {
            seq: 42,
            kind: "file_confirm".to_string(),
            payload: serde_json::json!({
                "preview_id": preview_id,
                "revision": preview_revision
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("confirmation request should persist");
    let runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    runtime.request_notify.notify_one();
    let finished_confirmation = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let confirmation = inbox
                .record(42)
                .expect("confirmation receipt should load")
                .expect("confirmation receipt should remain present");
            let preview = inbox
                .record(41)
                .expect("preview receipt should load")
                .expect("preview receipt should remain present");
            if confirmation.status == InboxStatus::Failed && preview.status == InboxStatus::Stale {
                break confirmation;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("permanently rejected confirmation should finish and stale its preview");
    assert_eq!(finished_confirmation.status, InboxStatus::Failed);
    assert!(
        finished_confirmation
            .error
            .as_deref()
            .is_some_and(|error| error.contains("preview")),
        "failed operation receipt should explain why confirmation could not execute"
    );
    let preview_record = inbox
        .record(41)
        .expect("preview receipt should load")
        .expect("preview receipt should remain present");
    assert_eq!(preview_record.status, InboxStatus::Stale);

    let mut recorded = Vec::new();
    while let Ok(request) = requests.try_recv() {
        recorded.push(request);
    }
    assert_eq!(
        recorded
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        vec!["sendMessage", "editMessageText"]
    );
    assert_eq!(recorded[1].body["message_id"].as_i64(), Some(1_000));
    let failure_message = recorded[1].body["text"]
        .as_str()
        .expect("failed batch edit should include rendered status text");
    assert!(failure_message.contains(" failed: 0 file(s) moved"));
    assert!(failure_message.contains("1 item(s) need review"));
    assert!(failure_message.contains("run a fresh preview before confirming again"));

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(library);
    assert_eq!(
        fs::read(&source_path).expect("changed source media should remain readable"),
        changed_contents,
        "revalidation must preserve the changed source object without moving it"
    );
    assert!(
        !root.join("videos/organized/clip.mp4").exists(),
        "revalidation must not publish the changed media at the preview target"
    );
    stop_fake_telegram_api(shutdown, server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn coalesced_queue_progress_publishes_final_state_without_library_rescan() {
    let root = temp_cloud_bot_dir("coalesced-progress");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api(config.downloads.video_dir.clone(), Vec::new()).await;
    let runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let mut runtime = runtime;
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");
    let task_id = "coalesced-cloud-progress";
    queue
        .create(TaskRecord::new(
            task_id.to_string(),
            1,
            1,
            123_456_789,
            Some(123_456_789),
            0,
            JobRequest::Youtube {
                url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
            },
        ))
        .expect("progress task should persist");
    let queue_changes = queue.state_change_notify();
    queue_changes.notified().await;
    let stable_library = empty_cloud_test_library_snapshot("stable-library-revision");
    seed_mocked_cloud_library_snapshot(&runtime, &stable_library)
        .await
        .expect("the mocked fixture should have a recent complete-scan receipt");

    let publication_watcher = tokio::spawn(cloud_library_publication_watcher(runtime.clone()));
    let queue_state_watcher = tokio::spawn(cloud_queue_state_watcher_with_debounce(
        runtime.clone(),
        Duration::from_millis(75),
    ));
    let state_reporter = tokio::spawn(cloud_state_reporter(runtime.clone()));
    for completed in 1..=8 {
        queue
            .set_collection_progress(task_id, 10, completed, 2)
            .expect("progress update should persist");
    }

    let posts = wait_for_state_posts(&cloud_state, 1).await;
    let tasks = posts[0]["tasks"]
        .as_array()
        .expect("reported task summaries should be an array");
    let task = tasks
        .iter()
        .find(|task| task["id"].as_str() == Some(task_id))
        .expect("final coalesced state should include the progress task");
    assert_eq!(task["media_entries_total"].as_u64(), Some(10));
    assert_eq!(task["media_entries_completed"].as_u64(), Some(8));
    assert_eq!(task["media_entries_failed"].as_u64(), Some(2));

    tokio::time::sleep(Duration::from_millis(2_200)).await;
    let posts = cloud_state
        .state_posts
        .lock()
        .expect("fake state post lock should not poison")
        .clone();
    assert_eq!(
        posts.len(),
        1,
        "progress burst should publish one coalesced state"
    );
    assert_eq!(
        posts[0]["revision"].as_str(),
        Some("stable-library-revision")
    );
    assert_eq!(
        runtime
            .library_snapshot
            .lock()
            .await
            .as_ref()
            .map(|snapshot| snapshot.revision.as_str()),
        Some("stable-library-revision"),
        "queue progress must not request a media-library rescan"
    );

    state_reporter.abort();
    queue_state_watcher.abort();
    publication_watcher.abort();
    let _ = state_reporter.await;
    let _ = queue_state_watcher.await;
    let _ = publication_watcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn snapshot_refresh_fails_promptly_on_state_version_error_and_recovers_after_repair() {
    let root = temp_cloud_bot_dir("snapshot-refresh-state-version-recovery");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let watch_fingerprint = "a".repeat(64);
    inbox
        .record_successful_publication_at(now_millis(), &watch_fingerprint)
        .expect("baseline publication metadata should persist");
    let version_path = runtime_test_inbox_directory(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
    )
    .join(".state-version.json");
    fs::write(&version_path, b"{invalid state version")
        .expect("state-version record should become unreadable");

    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api(config.downloads.video_dir.clone(), Vec::new()).await;
    let mut runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");
    *runtime.library_snapshot.lock().await =
        Some(empty_cloud_test_library_snapshot("state-version-recovery"));
    let (result_tx, mut result_rx) = mpsc::channel(8);
    *runtime.websocket_writer.lock().await = Some(result_tx);

    let viewer_id = "a1a1a1a1-a1a1-4a1a-8a1a-a1a1a1a1a1a1".to_string();
    let expires_at = now_millis() + 60_000;
    runtime.viewer_interests.lock().await.insert(
        viewer_id.clone(),
        CloudViewerInterest {
            viewer_id: viewer_id.clone(),
            surface: crate::cloud::CloudViewerSurface::File,
            watch: false,
            expires_at,
        },
    );
    let failed_request = SnapshotRefreshRequest {
        viewer_id: viewer_id.clone(),
        request_id: "b2b2b2b2-b2b2-4b2b-8b2b-b2b2b2b2b2b2".to_string(),
        database_epoch: crate::cloud::TEST_DATABASE_EPOCH.to_string(),
        reason: crate::cloud::SnapshotRefreshReason::Manual,
        scope: SnapshotRefreshScope::Operations,
        library_id: None,
        expires_at,
    };
    enqueue_snapshot_refresh(&runtime, failed_request.clone())
        .await
        .expect("first refresh request should queue");

    let state_reporter = tokio::spawn(cloud_state_reporter_with_retry_policy(
        runtime.clone(),
        Duration::from_secs(60),
        Duration::from_millis(25),
        Duration::from_millis(100),
    ));
    let failed_result = tokio::time::timeout(Duration::from_secs(5), result_rx.recv())
        .await
        .expect("allocation failure should return before the Durable Object deadline")
        .expect("reporter result channel should remain open");
    assert_eq!(failed_result["type"], "refresh_result");
    assert_eq!(failed_result["viewer_id"], viewer_id);
    assert_eq!(failed_result["request_id"], failed_request.request_id);
    assert_eq!(
        failed_result["database_epoch"],
        crate::cloud::TEST_DATABASE_EPOCH
    );
    assert_eq!(failed_result["status"], "failed");
    assert_eq!(failed_result["state_version"], serde_json::Value::Null);
    assert_eq!(failed_result["error_code"], "state_version_unavailable");
    assert!(
        cloud_state
            .state_posts
            .lock()
            .expect("fake state post lock should not poison")
            .is_empty(),
        "a state version must be allocated before attempting an HTTP publication"
    );

    fs::remove_file(&version_path).expect("invalid state-version record should be removed");
    assert_eq!(
        inbox
            .next_state_version()
            .expect("state version should repair"),
        1
    );
    let recovered_request = SnapshotRefreshRequest {
        request_id: "c3c3c3c3-c3c3-4c3c-8c3c-c3c3c3c3c3c3".to_string(),
        ..failed_request.clone()
    };
    enqueue_snapshot_refresh(&runtime, recovered_request.clone())
        .await
        .expect("recovery refresh request should queue");
    let recovered_result = tokio::time::timeout(Duration::from_secs(10), result_rx.recv())
        .await
        .expect("repaired state-version record should allow a later refresh")
        .expect("reporter result channel should remain open");
    assert_eq!(recovered_result["type"], "refresh_result");
    assert_eq!(recovered_result["viewer_id"], viewer_id);
    assert_eq!(recovered_result["request_id"], recovered_request.request_id);
    assert_eq!(recovered_result["status"], "published");
    let recovered_version = recovered_result["state_version"]
        .as_u64()
        .expect("published refresh should include its allocated version");
    let state_posts = cloud_state
        .state_posts
        .lock()
        .expect("fake state post lock should not poison")
        .clone();
    let recovered_post = state_posts
        .iter()
        .find(|post| post["state_version"].as_u64() == Some(recovered_version))
        .expect("recovered refresh should reach the mock cloud HTTP API");
    assert_eq!(recovered_post["status"], 200);
    assert_eq!(recovered_post["snapshot_notify_viewers"], "1");

    let last_successful_publication = inbox
        .last_successful_publication_at()
        .expect("last publication time should remain readable")
        .expect("recovered refresh should persist its publication time");
    let last_successful_watch_fingerprint = inbox
        .last_successful_watch_fingerprint()
        .expect("last watch fingerprint should remain readable")
        .expect("recovered refresh should persist its watch fingerprint");
    let mut large_snapshot = empty_cloud_test_library_snapshot("state-version-413-recovery");
    large_snapshot.items = (0..32)
        .map(|index| LibraryItem {
            id: format!("item-{index:02}"),
            title: "x".repeat(1_024),
            relative_path: format!("item-{index:02}.mp4"),
            bytes: 1,
            width: None,
            height: None,
            codec: None,
            source_ids: Vec::new(),
            collection: None,
            organization_status: None,
            attachments: Vec::new(),
            joined_parts: Vec::new(),
            authoritative_nfo_path: None,
            confidence: Confidence::High,
            metadata_status: MetadataStatus::Complete,
            integrity_status: IntegrityStatus::Unverified,
            physical_identity: None,
            presence: Presence::Present,
        })
        .collect();
    *runtime.library_snapshot.lock().await = Some(large_snapshot);

    let (state_post_seen_tx, state_post_seen_rx) = oneshot::channel();
    let (release_state_post_tx, release_state_post_rx) = oneshot::channel();
    cloud_state
        .state_post_statuses
        .lock()
        .expect("fake state status lock should not poison")
        .push(413);
    *cloud_state
        .state_post_pause
        .lock()
        .expect("fake state pause lock should not poison") =
        Some((state_post_seen_tx, release_state_post_rx));
    let rejected_request = SnapshotRefreshRequest {
        request_id: "d4d4d4d4-d4d4-4d4d-8d4d-d4d4d4d4d4d4".to_string(),
        ..failed_request.clone()
    };
    enqueue_snapshot_refresh(&runtime, rejected_request.clone())
        .await
        .expect("413 refresh request should queue");
    tokio::time::timeout(Duration::from_secs(5), state_post_seen_rx)
        .await
        .expect("mock cloud API should observe the 413 state post")
        .expect("mock state post observer should remain open");
    fs::write(&version_path, b"{invalid state version")
        .expect("state-version record should become unreadable during 413 retry");
    release_state_post_tx
        .send(())
        .expect("mock cloud API should release the 413 response");

    let rejected_result = tokio::time::timeout(Duration::from_secs(5), result_rx.recv())
        .await
        .expect("413 reallocation failure should return promptly")
        .expect("reporter result channel should remain open");
    assert_eq!(rejected_result["type"], "refresh_result");
    assert_eq!(rejected_result["viewer_id"], viewer_id);
    assert_eq!(rejected_result["request_id"], rejected_request.request_id);
    assert_eq!(rejected_result["status"], "failed");
    assert_eq!(rejected_result["error_code"], "state_version_unavailable");

    let rejected_version = cloud_state
        .state_posts
        .lock()
        .expect("fake state post lock should not poison")
        .iter()
        .find(|post| post["status"] == 413)
        .and_then(|post| post["state_version"].as_u64())
        .expect("mock API should retain the rejected state version");
    fs::remove_file(&version_path).expect("invalid state-version record should be removed");
    assert_eq!(
        inbox
            .next_state_version_after(rejected_version)
            .expect("counter repair should remain above the rejected attempt"),
        rejected_version + 1
    );
    inbox
        .record_successful_publication_at(
            last_successful_publication,
            &last_successful_watch_fingerprint,
        )
        .expect("counter repair should preserve prior successful-publication metadata");

    let final_request = SnapshotRefreshRequest {
        request_id: "e5e5e5e5-e5e5-4e5e-8e5e-e5e5e5e5e5e5".to_string(),
        ..failed_request
    };
    enqueue_snapshot_refresh(&runtime, final_request.clone())
        .await
        .expect("post-413 recovery refresh should queue");
    let final_result = tokio::time::timeout(Duration::from_secs(10), result_rx.recv())
        .await
        .expect("repaired counter should allow a later refresh")
        .expect("reporter result channel should remain open");
    assert_eq!(final_result["request_id"], final_request.request_id);
    assert_eq!(final_result["status"], "published");
    let final_version = final_result["state_version"]
        .as_u64()
        .expect("recovered refresh should include a state version");
    let state_posts = cloud_state
        .state_posts
        .lock()
        .expect("fake state post lock should not poison")
        .clone();
    let final_post = state_posts
        .iter()
        .find(|post| post["state_version"].as_u64() == Some(final_version))
        .expect("post-413 refresh should reach the mock cloud HTTP API");
    assert_eq!(final_post["status"], 200);

    state_reporter.abort();
    let _ = state_reporter.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn cloud_websocket_stays_connected_through_long_idle_and_acks_durable_request() {
    let root = temp_cloud_bot_dir("websocket-idle");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let (telegram, _telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut runtime = make_runtime(telegram, config.clone(), queue, Arc::clone(&inbox));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake cloud WebSocket should bind localhost");
    let address = listener
        .local_addr()
        .expect("fake cloud WebSocket should expose its address");
    runtime.client = CloudClient::with_test_base_url(&format!("http://{address}/"))
        .expect("test cloud client should use localhost");

    let (connected_tx, connected_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let (ack_tx, ack_rx) = oneshot::channel();
    let server_root = config.downloads.video_dir.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener
            .accept()
            .await
            .context("fake cloud WebSocket accept failed")?;
        let mut socket = accept_async(stream)
            .await
            .context("fake cloud WebSocket handshake failed")?;
        let _ = connected_tx.send(());
        release_rx
            .await
            .context("test should release the idle WebSocket")?;
        let request = cloud_telegram_update(73, 73);
        socket
            .send(WsMessage::Text(
                serde_json::to_string(&request)
                    .context("cloud request should serialize")?
                    .into(),
            ))
            .await
            .context("fake cloud WebSocket request send failed")?;

        let (mut requests_stream, _) = listener
            .accept()
            .await
            .context("fake cloud REST request accept failed")?;
        let backlog_fetch = read_fake_telegram_request(&mut requests_stream).await?;
        let expected_authorization = format!("Bearer {TEST_CLOUD_SECRET}");
        anyhow::ensure!(
            backlog_fetch.method == "requests"
                && backlog_fetch.authorization.as_deref() == Some(expected_authorization.as_str()),
            "receiver should fetch the authoritative REST request before ACK"
        );
        let backlog_payload = serde_json::json!({
            "database_epoch": crate::cloud::TEST_DATABASE_EPOCH,
            "requests": [&request]
        });
        requests_stream
            .write_all(fake_http_response(200, &backlog_payload).as_bytes())
            .await
            .context("fake cloud REST response write failed")?;
        drop(requests_stream);

        let (mut ack_stream, _) = listener
            .accept()
            .await
            .context("fake cloud ACK accept failed")?;
        let ack = read_fake_telegram_request(&mut ack_stream).await?;
        let record_path =
            runtime_test_request_path(&server_root, crate::cloud::TEST_DATABASE_EPOCH, request.seq);
        let durable = std::fs::read(record_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<InboxRecord>(&bytes).ok())
            .is_some_and(|record| record.request == request);
        let receipts = ack.body["receipts"].as_array();
        let valid_ack = ack.method == "ack"
            && ack.authorization.as_deref() == Some(expected_authorization.as_str())
            && ack.database_epoch.as_deref() == Some(crate::cloud::TEST_DATABASE_EPOCH)
            && receipts.is_some_and(|receipts| {
                receipts.len() == 1 && cloud_ack_receipt_matches_request(&receipts[0], &request)
            });
        ack_stream
            .write_all(fake_http_response(200, &serde_json::json!({"ok":true})).as_bytes())
            .await
            .context("fake cloud ACK response write failed")?;
        socket
            .send(WsMessage::Close(None))
            .await
            .context("fake cloud WebSocket close failed")?;
        let _ = ack_tx.send((durable, valid_ack));
        Ok::<(), anyhow::Error>(())
    });

    let mut socket = runtime
        .client
        .connect_websocket()
        .await
        .expect("test client should connect to local WebSocket");
    connected_rx
        .await
        .expect("fake server should finish WebSocket handshake");
    let waiting = Arc::new(Notify::new());
    let session_waiting = Arc::clone(&waiting);
    let session_runtime = runtime.clone();
    let session = tokio::spawn(async move {
        receive_cloud_websocket_session(&session_runtime, &mut socket, Some(session_waiting)).await
    });

    waiting.notified().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(76)).await;
    tokio::task::yield_now().await;
    assert!(
        !session.is_finished(),
        "an idle WebSocket session must stay connected beyond 75 seconds"
    );
    tokio::time::resume();
    release_tx
        .send(())
        .expect("test should release the WebSocket after idle time");

    let (durable_before_ack, ack_valid) = ack_rx
        .await
        .expect("fake server should observe an ACK after the idle period");
    assert!(
        durable_before_ack,
        "full request must be durable before ACK"
    );
    assert!(
        ack_valid,
        "ACK should use local bearer auth and the exact sequence"
    );
    session
        .await
        .expect("WebSocket receiver task should not panic")
        .expect("WebSocket close should end the receiver session cleanly");
    server
        .await
        .expect("fake cloud server should not panic")
        .expect("fake cloud server should complete");
    let records = inbox.records().expect("inbox records should load");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].request.seq, 73);
    assert_eq!(records[0].status, InboxStatus::Pending);

    drop(runtime);
    drop(inbox);
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn websocket_reconciles_and_acks_earlier_rest_requests_before_dispatching_later_frames() {
    let root = temp_cloud_bot_dir("websocket-rest-ordering");
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let earlier = cloud_telegram_update_with_text(1, 1, "/help");
    let later = cloud_telegram_update_with_text(2, 2, "/help");
    let (cloud_base_url, events, first_ack, release_first_ack, cloud_server) =
        spawn_fake_cloud_websocket_api(
            config.downloads.video_dir.clone(),
            later,
            vec![earlier, cloud_telegram_update_with_text(2, 2, "/help")],
            200,
            true,
        )
        .await;
    let mut runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use the local WebSocket API");
    runtime
        .reconciliation_complete
        .store(false, AtomicOrdering::SeqCst);
    inbox
        .persist(cloud_telegram_update_with_text(90, 90, "/queue"))
        .expect("later local request should already be pending");

    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    runtime.request_notify.notify_one();
    let mut socket = runtime
        .client
        .connect_websocket()
        .await
        .expect("test client should connect to local WebSocket");
    let session_runtime = runtime.clone();
    let session = tokio::spawn(async move {
        receive_cloud_websocket_session(&session_runtime, &mut socket, None).await
    });

    let first_ack_observed = tokio::time::timeout(Duration::from_secs(5), first_ack).await;
    if first_ack_observed.is_err() {
        let _ = release_first_ack.send(());
        panic!("receiver should ACK the REST backlog before the WebSocket frame");
    }
    let (earlier_durable, earlier_ack_seqs) = first_ack_observed
        .expect("first REST ACK should arrive")
        .expect("fake server should observe the first REST ACK");
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let later_frame_is_durable_but_pending = inbox
        .record(2)
        .expect("later WebSocket receipt should load")
        .is_some_and(|record| record.status == InboxStatus::Pending);
    let local_dispatch_waited = telegram_requests.try_recv().is_err();
    let still_unreconciled = !runtime.reconciliation_complete.load(AtomicOrdering::SeqCst);
    release_first_ack
        .send(())
        .expect("test should release the REST ACK response");

    session
        .await
        .expect("WebSocket receive task should not panic")
        .expect("successful backlog reconciliation should close cleanly");
    tokio::time::timeout(Duration::from_secs(5), cloud_server)
        .await
        .expect("fake WebSocket API should finish")
        .expect("fake WebSocket API task should not panic")
        .expect("fake WebSocket API should complete");

    let events = events
        .lock()
        .expect("fake event log should not poison")
        .clone();
    assert!(
        earlier_durable,
        "the earlier REST request must be durable before ACK"
    );
    assert_eq!(earlier_ack_seqs, vec![1, 2]);
    assert!(
        later_frame_is_durable_but_pending,
        "the authoritative REST page must be durable before ACK and remain undispatched until ACK succeeds"
    );
    assert!(
        local_dispatch_waited,
        "pre-existing pending work must wait for reconciliation"
    );
    assert!(
        still_unreconciled,
        "the client must remain gated while the REST ACK is blocked"
    );
    assert_eq!(events, vec!["ws_frame:2", "fetch:200", "ack:1,2"]);
    assert!(
        runtime.reconciliation_complete.load(AtomicOrdering::SeqCst),
        "successful REST and WebSocket reconciliation should enable dispatch"
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let complete = [1, 2, 90].into_iter().all(|seq| {
                inbox
                    .record(seq)
                    .expect("cloud receipt should load")
                    .is_some_and(|record| record.status == InboxStatus::Completed)
            });
            if complete {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("reconciled requests should dispatch after the REST backlog is acknowledged");
    let mut sent_messages = Vec::new();
    while let Ok(request) = telegram_requests.try_recv() {
        if request.method == "sendMessage" {
            sent_messages.push(request);
        }
    }
    assert_eq!(sent_messages.len(), 3);

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn websocket_backlog_fetch_failure_does_not_persist_or_dispatch_later_frames() {
    let root = temp_cloud_bot_dir("websocket-backlog-fetch-failure");
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let later = cloud_telegram_update_with_text(2, 2, "/start");
    let (cloud_base_url, events, _first_ack, _release_first_ack, cloud_server) =
        spawn_fake_cloud_websocket_api(
            config.downloads.video_dir.clone(),
            later,
            Vec::new(),
            503,
            false,
        )
        .await;
    let mut runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use the local WebSocket API");
    runtime
        .reconciliation_complete
        .store(false, AtomicOrdering::SeqCst);
    inbox
        .persist(cloud_telegram_update_with_text(90, 90, "/queue"))
        .expect("later local request should already be pending");

    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    runtime.request_notify.notify_one();
    let mut socket = runtime
        .client
        .connect_websocket()
        .await
        .expect("test client should connect to local WebSocket");
    let session_runtime = runtime.clone();
    let session = tokio::spawn(async move {
        receive_cloud_websocket_session(&session_runtime, &mut socket, None).await
    });
    let session_result = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("failed REST reconciliation should end the WebSocket session")
        .expect("WebSocket receive task should not panic");
    let server_result = tokio::time::timeout(Duration::from_secs(5), cloud_server)
        .await
        .expect("fake WebSocket API should finish")
        .expect("fake WebSocket API task should not panic");
    tokio::time::sleep(Duration::from_millis(1_100)).await;

    assert!(
        session_result.is_err(),
        "REST fetch failure should propagate from the receiver"
    );
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        0,
        "a failed authoritative fetch must not emit Cloud readiness"
    );
    server_result.expect("fake WebSocket API should complete");
    assert!(
        inbox
            .record(2)
            .expect("later receipt should load")
            .is_none()
    );
    assert_eq!(
        inbox
            .record(90)
            .expect("pending local receipt should load")
            .expect("pending request should remain")
            .status,
        InboxStatus::Pending
    );
    assert!(!runtime.reconciliation_complete.load(AtomicOrdering::SeqCst));
    assert!(
        telegram_requests.try_recv().is_err(),
        "unreconciled local work must not dispatch"
    );
    assert_eq!(
        events
            .lock()
            .expect("fake event log should not poison")
            .as_slice(),
        ["ws_frame:2", "fetch:503"]
    );

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn local_dispatch_waits_for_initial_authoritative_reconciliation() {
    let root = temp_cloud_bot_dir("initial-reconciliation-gate");
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let (cloud_base_url, _cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api(config.downloads.video_dir.clone(), Vec::new()).await;
    let mut runtime = make_runtime(telegram, config, Arc::clone(&queue), Arc::clone(&inbox));
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");
    runtime
        .reconciliation_complete
        .store(false, AtomicOrdering::SeqCst);
    inbox
        .persist(cloud_telegram_update_with_text(90, 90, "/help"))
        .expect("local pending request should persist before startup reconciliation");

    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    runtime.request_notify.notify_one();
    tokio::time::sleep(Duration::from_millis(1_100)).await;

    assert!(
        telegram_requests.try_recv().is_err(),
        "dispatcher notification and ticker must not bypass initial reconciliation"
    );
    assert!(
        !runtime.reconciliation_complete.load(AtomicOrdering::SeqCst),
        "test runtime should remain gated before authoritative fetch"
    );
    assert_eq!(
        inbox
            .record(90)
            .expect("pending request should load")
            .expect("pending request should remain durable")
            .status,
        InboxStatus::Pending
    );

    sync_cloud_backlog(&runtime)
        .await
        .expect("initial empty backlog reconciliation should succeed");
    assert!(
        runtime.reconciliation_complete.load(AtomicOrdering::SeqCst),
        "successful authoritative fetch should enable dispatcher"
    );
    assert_eq!(
        runtime
            .test_cloud_ready_marker_emissions
            .load(AtomicOrdering::SeqCst),
        1,
        "a successful REST-only reconciliation should establish Cloud readiness without WebSocket"
    );
    let request = tokio::time::timeout(Duration::from_secs(5), telegram_requests.recv())
        .await
        .expect("dispatcher should proceed after initial reconciliation")
        .expect("mock Telegram should receive the local request response");
    assert_eq!(request.method, "sendMessage");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if inbox
                .record(90)
                .expect("cloud receipt should load")
                .is_some_and(|record| record.status == InboxStatus::Completed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("local request should complete after reconciliation");

    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = fs::remove_dir_all(root);
}

fn scan_order_test_snapshot(revision: &str) -> LibrarySnapshot {
    LibrarySnapshot {
        revision: revision.to_string(),
        scanned_at: 0,
        root_label: "scan-order-test".to_string(),
        items: Vec::new(),
        categories: Vec::new(),
        warnings: Vec::new(),
    }
}

#[tokio::test]
async fn per_library_operations_keep_snapshot_and_warning_ordered() {
    let root = temp_cloud_bot_dir("library-publication-order");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, _) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config,
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );

    let older_started = Arc::new(Barrier::new(2));
    let release_older = Arc::new(Barrier::new(2));
    let older_started_worker = Arc::clone(&older_started);
    let release_older_worker = Arc::clone(&release_older);
    let older_runtime = runtime.clone();
    let older = tokio::spawn(async move {
        run_cloud_library_operation(&older_runtime, "older fixture scan failed", move |_, _| {
            let _ = older_started_worker.wait();
            let _ = release_older_worker.wait();
            Ok(((), scan_order_test_snapshot("older")))
        })
        .await
    });
    let older_started_waiter = Arc::clone(&older_started);
    tokio::task::spawn_blocking(move || {
        let _ = older_started_waiter.wait();
    })
    .await
    .expect("older scan start barrier should complete");

    let older_holds_library_operation_gate = runtime
        .library_snapshot_operation_gates
        .lock()
        .await
        .get(&library_id)
        .is_some_and(|gate| gate.try_lock().is_err());
    let publication_gate_stays_available_during_scan =
        runtime.library_scan_publication_gate.try_lock().is_ok();
    let newer_runtime = runtime.clone();
    let mut newer_future = Box::pin(async move {
        run_cloud_library_operation(&newer_runtime, "newer fixture scan failed", move |_, _| {
            Ok(((), scan_order_test_snapshot("newer")))
        })
        .await
    });
    let newer_waits_on_library_operation_gate = std::future::poll_fn(|context| {
        Poll::Ready(Future::poll(newer_future.as_mut(), context).is_pending())
    })
    .await;
    let newer = tokio::spawn(newer_future);
    let release_older_waiter = Arc::clone(&release_older);
    tokio::task::spawn_blocking(move || {
        let _ = release_older_waiter.wait();
    })
    .await
    .expect("older scan release barrier should complete");
    older
        .await
        .expect("older scan task should join")
        .expect("older scan should publish");
    newer
        .await
        .expect("newer scan task should join")
        .expect("newer scan should publish");
    assert!(
        older_holds_library_operation_gate
            && publication_gate_stays_available_during_scan
            && newer_waits_on_library_operation_gate,
        "same-library operations should serialize per library without holding the global commit gate during scanning"
    );
    assert_eq!(
        runtime
            .library_snapshot
            .lock()
            .await
            .as_ref()
            .map(|snapshot| snapshot.revision.as_str()),
        Some("newer"),
        "the later serialized scan should be the published snapshot"
    );

    let failing_started = Arc::new(Barrier::new(2));
    let release_failing = Arc::new(Barrier::new(2));
    let failing_started_worker = Arc::clone(&failing_started);
    let release_failing_worker = Arc::clone(&release_failing);
    let failing_runtime = runtime.clone();
    let failing = tokio::spawn(async move {
        run_cloud_library_operation::<()>(&failing_runtime, "older failure fixture", move |_, _| {
            let _ = failing_started_worker.wait();
            let _ = release_failing_worker.wait();
            Err(anyhow::anyhow!("older scan failed"))
        })
        .await
    });
    let failing_started_waiter = Arc::clone(&failing_started);
    tokio::task::spawn_blocking(move || {
        let _ = failing_started_waiter.wait();
    })
    .await
    .expect("failing scan start barrier should complete");

    let failing_holds_library_operation_gate = runtime
        .library_snapshot_operation_gates
        .lock()
        .await
        .get(&library_id)
        .is_some_and(|gate| gate.try_lock().is_err());
    let publication_gate_stays_available_during_failure =
        runtime.library_scan_publication_gate.try_lock().is_ok();
    let recovery_runtime = runtime.clone();
    let mut recovery_future = Box::pin(async move {
        run_cloud_library_operation(
            &recovery_runtime,
            "recovery fixture scan failed",
            move |_, _| Ok(((), scan_order_test_snapshot("recovered"))),
        )
        .await
    });
    let recovery_waits_on_library_operation_gate = std::future::poll_fn(|context| {
        Poll::Ready(Future::poll(recovery_future.as_mut(), context).is_pending())
    })
    .await;
    let recovery = tokio::spawn(recovery_future);
    let release_failing_waiter = Arc::clone(&release_failing);
    tokio::task::spawn_blocking(move || {
        let _ = release_failing_waiter.wait();
    })
    .await
    .expect("failing scan release barrier should complete");
    assert!(
        failing
            .await
            .expect("failing scan task should join")
            .is_err(),
        "the older scan should report its fixture failure"
    );
    recovery
        .await
        .expect("recovery task should join")
        .expect("recovery scan should publish");
    assert!(
        failing_holds_library_operation_gate
            && publication_gate_stays_available_during_failure
            && recovery_waits_on_library_operation_gate,
        "same-library recovery should wait per library while a failed scan leaves the global commit gate free"
    );
    assert_eq!(
        runtime
            .library_snapshot
            .lock()
            .await
            .as_ref()
            .map(|snapshot| snapshot.revision.as_str()),
        Some("recovered"),
        "a later successful scan should publish after the older failure"
    );
    assert!(
        runtime.library_scan_warning.lock().await.is_none(),
        "a stale failure warning must not overwrite a newer successful scan"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    let _ = fs::remove_dir_all(root);
}

include!("cloud_state_http_tests.rs");

#[tokio::test]
async fn completed_telegram_action_retries_receipt_without_sending_twice() {
    let root = temp_cloud_bot_dir("telegram-result-persist-retry");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox_provider = Arc::new(FailOnceInboxFileProvider::default());
    let provider: Arc<dyn QueueFileProvider> = inbox_provider.clone();
    let inbox = Arc::new(
        open_runtime_test_inbox_with_file_provider(&config.downloads.video_dir, provider)
            .expect("cloud inbox should open with retryable test storage"),
    );
    let request = cloud_telegram_update_with_text(301, 301, "/help");
    inbox
        .persist(request.clone())
        .expect("Telegram request should persist");
    let processing = inbox
        .update(request.seq, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("Telegram request should enter processing");
    let receipt_path = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        request.seq,
    );
    inbox_provider.fail_next_write_to(receipt_path.clone());

    let (telegram, mut telegram_requests, shutdown, server) = spawn_fake_telegram_api().await;
    let runtime = make_runtime(telegram, config.clone(), queue.clone(), inbox.clone());
    dispatch_cloud_record(runtime.clone(), processing).await;

    let completed = inbox
        .record(request.seq)
        .expect("Telegram receipt should load")
        .expect("Telegram receipt should remain durable");
    assert_eq!(completed.status, InboxStatus::Completed);
    let sends = std::iter::from_fn(|| telegram_requests.try_recv().ok())
        .filter(|request| request.method == "sendMessage")
        .count();
    assert_eq!(
        sends, 1,
        "the completed Telegram action must not be replayed"
    );
    assert_eq!(
        inbox_provider
            .write_attempts()
            .iter()
            .filter(|path| *path == &receipt_path)
            .count(),
        4,
        "the terminal receipt should retry the same write after one injected failure"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn retryable_status_write_failure_preserves_error_and_retry_deadline() {
    let root = temp_cloud_bot_dir("retryable-status-persist-retry");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox_provider = Arc::new(FailOnceInboxFileProvider::default());
    let provider: Arc<dyn QueueFileProvider> = inbox_provider.clone();
    let inbox = Arc::new(
        open_runtime_test_inbox_with_file_provider(&config.downloads.video_dir, provider)
            .expect("cloud inbox should open with retryable test storage"),
    );
    let request = CloudRequest {
        seq: 302,
        kind: "file_confirm".to_string(),
        payload: serde_json::json!({"preview_id": "missing-preview", "revision": "revision-1"}),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    inbox
        .persist(request.clone())
        .expect("confirmation request should persist");
    let processing = inbox
        .update(request.seq, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("confirmation should enter processing");
    let receipt_path = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        request.seq,
    );
    inbox_provider.fail_next_read("simulated temporary inbox read failure");
    inbox_provider.fail_next_write_to(receipt_path.clone());

    let telegram = TelegramClient::with_test_api_base_url(
        TEST_TELEGRAM_TOKEN.to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    let mut runtime = make_runtime(telegram, config.clone(), queue.clone(), inbox.clone());
    let library_provider = Arc::new(MockQueueFileProvider::default());
    let library_provider_trait: Arc<dyn QueueFileProvider> = library_provider.clone();
    runtime.test_file_provider = Some(library_provider_trait);
    let before = now_seconds();
    dispatch_cloud_record(runtime.clone(), processing).await;

    let retryable = inbox
        .record(request.seq)
        .expect("retryable confirmation should load")
        .expect("retryable confirmation should remain durable");
    assert_eq!(retryable.status, InboxStatus::Retryable);
    assert!(
        retryable
            .error
            .as_deref()
            .is_some_and(|error| error.contains("simulated temporary inbox read failure"))
    );
    assert!(retryable.next_attempt_at >= before.saturating_add(5));
    assert_eq!(
        inbox_provider
            .write_attempts()
            .iter()
            .filter(|path| *path == &receipt_path)
            .count(),
        4,
        "the Retryable state write should retry after one injected failure"
    );
    assert!(
        library_provider.read_paths().is_empty() && library_provider.move_paths().is_empty(),
        "the rejected inbox lookup must not reach local library execution"
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn completed_file_move_retries_primary_and_preview_receipts_without_repeating_move() {
    let root = temp_cloud_bot_dir("file-result-persist-retry");
    let (telegram, mut telegram_requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let source_path = config.downloads.video_dir.join("clip.mp4");
    fs::write(&source_path, b"fixture-video").expect("media fixture should write");

    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox_provider = Arc::new(FailOnceInboxFileProvider::default());
    let inbox_provider_trait: Arc<dyn QueueFileProvider> = inbox_provider.clone();
    let inbox = Arc::new(
        open_runtime_test_inbox_with_file_provider(
            &config.downloads.video_dir,
            inbox_provider_trait,
        )
        .expect("cloud inbox should open with retryable test storage"),
    );
    let library_provider = Arc::new(MockQueueFileProvider::default());
    let library_provider_trait: Arc<dyn QueueFileProvider> = library_provider.clone();
    let library = LibraryManager::open_with_provider_and_preview_cleanup_gate(
        &config.downloads.video_dir,
        Arc::clone(&library_provider_trait),
        inbox.clone(),
    )
    .expect("cloud library manager should open with mock file access");
    let snapshot = library
        .scan(&[])
        .expect("library scan should find the fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("media fixture should appear in the snapshot")
        .id
        .clone();
    let preview = library
        .preview(
            std::slice::from_ref(&item_id),
            "organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("file move should produce a persistent preview");
    let preview_id = preview.id.clone();
    let preview_revision = preview.revision.clone();
    let preview_seq = 303;
    let confirmation_seq = 304;
    inbox
        .persist(CloudRequest {
            seq: preview_seq,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "item_ids": [item_id],
                "target_relative_dir": "organized"
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("preview receipt should persist");
    inbox
        .update(preview_seq, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "preview_id": preview_id,
                "revision": preview_revision,
                "telegram_status_delivery": "sent",
                "telegram_status_message_id": 9_999,
                "telegram_status_chat_id": configured_cloud_management_chat_id(&config)
                    .expect("test config should have one private owner chat"),
                "preview": preview,
            }));
        })
        .expect("preview should await confirmation");
    let confirm_request = CloudRequest {
        seq: confirmation_seq,
        kind: "file_confirm".to_string(),
        payload: serde_json::json!({
            "preview_id": preview_id,
            "revision": preview_revision,
        }),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    inbox
        .persist(confirm_request.clone())
        .expect("confirmation request should persist");
    let processing = inbox
        .update(confirmation_seq, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("confirmation should enter processing");

    let primary_path = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        confirmation_seq,
    );
    let preview_path = runtime_test_request_path(
        &config.downloads.video_dir,
        crate::cloud::TEST_DATABASE_EPOCH,
        preview_seq,
    );
    inbox_provider.fail_next_write_to(primary_path.clone());
    inbox_provider.fail_next_write_to(preview_path.clone());

    let mut runtime = make_runtime(telegram, config.clone(), queue.clone(), inbox.clone());
    runtime.test_file_provider = Some(library_provider_trait);
    dispatch_cloud_record(runtime.clone(), processing).await;

    let confirmation = inbox
        .record(confirmation_seq)
        .expect("confirmation receipt should load")
        .expect("confirmation receipt should remain durable");
    assert_eq!(
        confirmation.status,
        InboxStatus::Completed,
        "stored error: {:?}; moves: {:?}",
        confirmation.error,
        library_provider.move_paths()
    );
    assert_eq!(
        inbox
            .record(preview_seq)
            .expect("related preview receipt should load")
            .expect("related preview receipt should remain durable")
            .status,
        InboxStatus::Completed
    );
    assert_eq!(library_provider.move_paths().len(), 1);
    let telegram_methods = std::iter::from_fn(|| telegram_requests.try_recv().ok())
        .map(|request| request.method)
        .collect::<Vec<_>>();
    assert_eq!(
        telegram_methods
            .iter()
            .filter(|method| method.as_str() == "sendMessage")
            .count(),
        0,
        "an existing status message should prevent a new progress message"
    );
    assert_eq!(
        telegram_methods
            .iter()
            .filter(|method| method.as_str() == "editMessageText")
            .count(),
        2,
        "the existing status message should be edited before and after execution"
    );
    let writes = inbox_provider.write_attempts();
    for path in [&primary_path, &preview_path] {
        assert_eq!(
            writes.iter().filter(|written| *written == path).count(),
            4,
            "each result receipt should retry the same write once without repeating the file move"
        );
    }
    assert!(!source_path.exists());
    assert!(
        config
            .downloads
            .video_dir
            .join("organized/clip.mp4")
            .exists()
    );

    drop(runtime);
    drop(library);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn cloud_preview_projection_and_confirmation_recheck_live_anchors() {
    let root = temp_cloud_bot_dir("cloud-preview-anchor-projection");
    let (telegram, mut telegram_requests, telegram_shutdown, telegram_server) =
        spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let source_path = config.downloads.video_dir.join("clip.mp4");
    fs::write(&source_path, b"fixture-video").expect("media fixture should write");

    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let (library_id, root_binding) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let provider = Arc::new(MockQueueFileProvider::default());
    let provider_trait: Arc<dyn QueueFileProvider> = provider.clone();
    let library = LibraryManager::open_with_provider_and_preview_cleanup_gate(
        &config.downloads.video_dir,
        Arc::clone(&provider_trait),
        inbox.clone(),
    )
    .expect("cloud library manager should open with mock file access");
    let snapshot = library
        .scan(&[])
        .expect("library scan should find the fixture");
    let item_id = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "clip.mp4")
        .expect("media fixture should appear in the snapshot")
        .id
        .clone();
    library.make_preview_creation_time_unavailable_for_test();
    let preview = library
        .preview(
            std::slice::from_ref(&item_id),
            "organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("file move should produce a persistent preview");
    let preview_id = preview.id.clone();
    let preview_revision = preview.revision.clone();
    let preview_seq = 981;
    let confirmation_seq = 982;
    inbox
        .persist(CloudRequest {
            seq: preview_seq,
            kind: "file_preview".to_string(),
            payload: serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "item_ids": [item_id],
                "target_relative_dir": "organized"
            }),
            created_at: now_millis(),
            extra: serde_json::Map::new(),
        })
        .expect("preview request should persist");
    inbox
        .update(preview_seq, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
            record.result = Some(serde_json::json!({
                "library_id": library_id,
                "root_binding": root_binding,
                "preview_id": preview_id.clone(),
                "revision": preview_revision.clone(),
                "preview": preview,
            }));
        })
        .expect("preview should await confirmation");

    let mut runtime = make_runtime(telegram, config.clone(), queue.clone(), inbox.clone());
    *runtime.library_snapshot.lock().await = Some(snapshot);
    runtime.test_file_provider = Some(Arc::clone(&provider_trait));

    provider.fail_next_read("simulated transient preview receipt read failure");
    let transient_state = build_cloud_state_snapshot(&runtime)
        .await
        .expect("transient preview read failure should not fail state publication")
        .expect("state should be available");
    let transient_operation = transient_state
        .operations
        .iter()
        .find(|operation| operation["seq"] == preview_seq)
        .expect("preview operation should remain visible during a transient check failure");
    assert_eq!(transient_operation["status"], "awaiting_confirmation");
    assert_eq!(transient_state.library["incomplete"], true);
    assert!(
        transient_state.library["warnings"]
            .as_array()
            .is_some_and(|warnings| {
                warnings.iter().any(|warning| {
                    warning.as_str().is_some_and(|message| {
                        message.contains("could not verify whether a pending preview")
                    })
                })
            })
    );

    let confirmable_state = build_cloud_state_snapshot(&runtime)
        .await
        .expect("a later anchor check should recover")
        .expect("state should remain available");
    let confirmable_operation = confirmable_state
        .operations
        .iter()
        .find(|operation| operation["seq"] == preview_seq)
        .expect("preview operation should remain visible while its live anchor exists");
    assert_eq!(confirmable_operation["status"], "awaiting_confirmation");
    assert!(confirmable_state.previews.iter().any(|entry| {
        entry["preview_id"] == preview_id
            && entry["revision"] == preview_revision
            && entry["library_id"] == library_id
            && entry["root_binding"] == root_binding
    }));

    release_preview_anchors(&preview_id);
    let stale_state = build_cloud_state_snapshot(&runtime)
        .await
        .expect("a missing live anchor should be projected as stale")
        .expect("state should remain available");
    let stale_operation = stale_state
        .operations
        .iter()
        .find(|operation| operation["seq"] == preview_seq)
        .expect("stale preview operation should remain in history");
    assert_eq!(stale_operation["status"], "stale");
    assert!(
        stale_state
            .previews
            .iter()
            .all(|entry| entry["preview_id"] != preview_id)
    );

    let confirm_request = CloudRequest {
        seq: confirmation_seq,
        kind: "file_confirm".to_string(),
        payload: serde_json::json!({
            "preview_id": preview_id,
            "revision": preview_revision,
        }),
        created_at: now_millis(),
        extra: serde_json::Map::new(),
    };
    inbox
        .persist(confirm_request.clone())
        .expect("confirmation request should persist");
    let processing = inbox
        .update(confirmation_seq, |record| {
            record.status = InboxStatus::Processing;
            record.attempts = 1;
        })
        .expect("confirmation should enter processing");
    dispatch_cloud_record(runtime.clone(), processing).await;

    assert_eq!(
        inbox
            .record(confirmation_seq)
            .expect("confirmation receipt should load")
            .expect("confirmation receipt should remain durable")
            .status,
        InboxStatus::Failed,
        "stale anchor should reject confirmation before any operation starts"
    );
    assert_eq!(
        inbox
            .record(preview_seq)
            .expect("preview receipt should load")
            .expect("preview receipt should remain durable")
            .status,
        InboxStatus::Stale
    );
    assert!(provider.move_paths().is_empty());
    assert!(telegram_requests.try_recv().is_err());
    assert!(source_path.exists());

    drop(library);
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(telegram_shutdown, telegram_server).await;
    let _ = std::fs::remove_dir_all(root);
}
#[path = "bulk_selection_e2e_tests.rs"]
mod bulk_selection_e2e_tests;
#[path = "danmaku_refresh_e2e_tests.rs"]
mod danmaku_refresh_e2e_tests;
#[path = "media_library_e2e_tests.rs"]
mod media_library_e2e_tests;
#[path = "media_library_snapshot_e2e_tests.rs"]
mod media_library_snapshot_e2e_tests;
#[path = "path_based_library_identity_tests.rs"]
mod path_based_library_identity_tests;
#[path = "staging_cleanup_e2e_tests.rs"]
mod staging_cleanup_e2e_tests;

#[tokio::test]
async fn media_library_migration_uses_per_bundle_conflict_choices_mock_e2e() {
    let root = temp_cloud_bot_dir("migration-mixed-conflicts");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config.ensure_runtime_dirs().unwrap();
    let archive = root.join("archive");
    fs::create_dir(&archive).unwrap();
    for name in ["one", "two"] {
        fs::write(
            config.downloads.video_dir.join(format!("{name}.mp4")),
            name.as_bytes(),
        )
        .unwrap();
        fs::write(
            config.downloads.video_dir.join(format!("{name}.nfo")),
            b"<movie/>",
        )
        .unwrap();
        fs::write(
            archive.join(format!("{name}.mp4")),
            b"existing target media",
        )
        .unwrap();
    }
    let queue = Arc::new(QueueManager::open(&config).unwrap());
    let source = queue.default_video_destination().unwrap();
    let target = queue
        .register_video_library("Archive", &archive, None, false, false)
        .unwrap();
    let inbox = Arc::new(open_runtime_test_inbox(&config.downloads.video_dir).unwrap());
    let runtime = make_runtime(
        telegram,
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let source_manager = LibraryManager::open(&config.downloads.video_dir).unwrap();
    let snapshot = source_manager.scan(&[]).unwrap();
    let one = snapshot
        .items
        .iter()
        .find(|item| item.relative_path == "one.mp4")
        .unwrap();
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let preview = run_library_management_test_request(
        &runtime,
        951,
        "library_migration_preview",
        bound_migration_preview_payload(
            &queue,
            &source.library_id,
            &target.id,
            serde_json::json!({
                "scope": "library", "conflict": "skip", "item_conflicts": { (one.id.clone()): "keep_both" },
            }),
        ),
    )
    .await;
    assert_eq!(
        preview.status,
        InboxStatus::AwaitingConfirmation,
        "{:?}",
        preview.error
    );
    let preview = preview.result.unwrap();
    let id = preview["id"].as_str().unwrap().to_string();
    let one_target = preview["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["source_path"] == "one.mp4")
        .unwrap()["target_path"]
        .as_str()
        .unwrap()
        .to_string();
    let confirmed = run_library_management_test_request(
        &runtime,
        952,
        "library_migration_confirm",
        serde_json::json!({"preview_id":id, "revision":preview["revision"]}),
    )
    .await;
    assert_eq!(
        confirmed.status,
        InboxStatus::Completed,
        "{:?}",
        confirmed.error
    );
    let status_result = tokio::time::timeout(MIGRATION_TEST_COMPLETION_TIMEOUT, async {
        loop {
            let status = runtime.migrations.lock().await.get(&id).cloned();
            let runner_active = runtime.migration_runners.lock().await.contains(&id);
            if let Some(status) = status
                && !runner_active
                && matches!(
                    status.status,
                    crate::library_migration::MigrationRunStatus::Completed
                        | crate::library_migration::MigrationRunStatus::Partial
                        | crate::library_migration::MigrationRunStatus::Failed
                        | crate::library_migration::MigrationRunStatus::Paused
                        | crate::library_migration::MigrationRunStatus::Stopped
                )
            {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let status = match status_result {
        Ok(status) => status,
        Err(_) => {
            let diagnostic = tokio::time::timeout(Duration::from_secs(1), async {
                let in_memory = runtime.migrations.lock().await.get(&id).cloned();
                let runner_active = runtime.migration_runners.lock().await.contains(&id);
                (in_memory, runner_active)
            })
            .await;
            match diagnostic {
                Ok((in_memory, runner_active)) => panic!(
                    "mixed conflict choices did not reach a terminal status: id={id}, runner_active={runner_active}, in_memory={in_memory:?}"
                ),
                Err(_) => panic!(
                    "mixed conflict choices timed out and migration-state locks remained unavailable: id={id}"
                ),
            }
        }
    };
    assert_eq!(
        status.status,
        crate::library_migration::MigrationRunStatus::Completed,
        "mixed conflict migration should complete: {status:?}"
    );
    assert_eq!((status.success_count, status.skipped_count), (1, 1));
    assert!(!config.downloads.video_dir.join("one.mp4").exists());
    assert!(!config.downloads.video_dir.join("one.nfo").exists());
    assert_eq!(fs::read(archive.join(&one_target)).unwrap(), b"one");
    assert!(archive.join(&one_target).with_extension("nfo").exists());
    assert_eq!(
        fs::read(archive.join("one.mp4")).unwrap(),
        b"existing target media"
    );
    assert!(config.downloads.video_dir.join("two.mp4").exists());
    assert!(config.downloads.video_dir.join("two.nfo").exists());
    let mut sends = 0;
    while let Ok(request) = requests.try_recv() {
        sends += usize::from(request.method == "sendMessage");
    }
    assert_eq!(sends, 1);
    runtime.signal_epoch_fatal();
    dispatcher.await.unwrap();
    stop_fake_telegram_api(shutdown, server).await;
    drop(source_manager);
    drop(runtime);
    drop(inbox);
    drop(queue);
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn unavailable_saved_category_fails_without_losing_fragments_mock_e2e() {
    let root = temp_cloud_bot_dir("saved-category-replaced");
    let (telegram, mut requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config.ensure_runtime_dirs().unwrap();
    let category = config.downloads.video_dir.join("Category");
    fs::create_dir(&category).unwrap();
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    let queue = Arc::new(QueueManager::open(&config).unwrap());
    let library_id = queue.default_video_destination().unwrap().library_id;
    queue
        .set_video_library_category(&library_id, Some(Path::new("Category")))
        .unwrap();
    let retained =
        downloader::create_test_retained_video_staging(&config.downloads.video_dir).unwrap();
    fs::write(retained.join("segment.part"), b"retained before failure").unwrap();
    let job = JobRequest::Youtube {
        url: "https://www.youtube.com/watch?v=abcdefghijk".to_string(),
    };
    let mut task = TaskRecord::new(
        "saved-category-replaced".to_string(),
        1,
        1,
        123_456_789,
        Some(123_456_789),
        0,
        job.clone(),
    );
    task.staging_attempts.push(retained.clone());
    queue.create(task).unwrap();
    fs::remove_dir(&category).unwrap();
    std::os::unix::fs::symlink(&outside, &category).unwrap();
    let inbox = Arc::new(open_runtime_test_inbox(&config.downloads.video_dir).unwrap());
    let runtime = make_runtime(telegram, config, Arc::clone(&queue), inbox);
    queue_or_prompt_job(
        runtime.bot.clone(),
        123_456_789,
        1,
        "saved-category-replaced".to_string(),
        0,
        job,
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if queue
                .get("saved-category-replaced")
                .unwrap()
                .unwrap()
                .status
                == TaskStatus::Failed
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("destination failure should leave a retryable failed task");
    let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        request.body["text"]
            .as_str()
            .is_some_and(|text| text.contains("could not open its saved destination"))
    );
    assert_eq!(
        fs::read(retained.join("segment.part")).unwrap(),
        b"retained before failure"
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    stop_fake_telegram_api(shutdown, server).await;
    drop(runtime);
    drop(queue);
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_blank_download_category_targets_library_root_mock_e2e() {
    let root = temp_cloud_bot_dir("explicit-blank-category");
    let archive = root.join("archive");
    fs::create_dir_all(archive.join("Default")).unwrap();
    let (telegram, _requests, shutdown, server) = spawn_fake_telegram_api().await;
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config.ensure_runtime_dirs().unwrap();
    install_mock_media_library_video_tools(&root, &mut config);
    let queue = Arc::new(QueueManager::open(&config).unwrap());
    let library = queue
        .register_video_library(
            "Archive",
            &archive,
            Some(Path::new("Default")),
            false,
            false,
        )
        .unwrap();
    let inbox = Arc::new(open_runtime_test_inbox(&config.downloads.video_dir).unwrap());
    let mut runtime = make_runtime(telegram, config, Arc::clone(&queue), inbox);
    runtime.bot.job_dispatch.download_semaphore = Arc::new(Semaphore::new(0));
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let root_binding = cloud_test_root_binding(&queue, &library.id);

    for (seq, category, expected_category) in
        [(9_311, Some(""), None), (9_312, None, Some("Default"))]
    {
        let mut payload = serde_json::json!({
            "url":"https://www.youtube.com/watch?v=abcdefghijk",
            "library_id":library.id,"root_binding":root_binding,
        });
        if let Some(category) = category {
            payload["category"] = serde_json::json!(category);
        }
        let submitted =
            run_library_management_test_request(&runtime, seq, "download_submit", payload).await;
        assert_eq!(
            submitted.status,
            InboxStatus::Completed,
            "{:?}",
            submitted.error
        );
        let result = submitted.result.unwrap();
        let task_id = result["task_ids"][0].as_str().unwrap();
        let destination = queue.task_destination(task_id).unwrap().unwrap();
        assert_eq!(destination.library_id, library.id);
        assert_eq!(
            destination.category.as_deref(),
            expected_category.map(Path::new)
        );
        let expected_path = expected_category
            .map(|category| library.root.join(category))
            .unwrap_or_else(|| library.root.clone());
        assert_eq!(
            result["save_path"],
            expected_path.to_string_lossy().as_ref()
        );
        assert_eq!(result["category"], expected_category.unwrap_or_default());
        queue.cancel(task_id, 123_456_789).unwrap().unwrap();
    }

    runtime.bot.job_dispatch.download_semaphore.add_permits(2);
    dispatcher.abort();
    let _ = dispatcher.await;
    stop_fake_telegram_api(shutdown, server).await;
    drop(runtime);
    drop(queue);
    let _ = fs::remove_dir_all(root);
}

fn preview_cancel_test_payload(
    preview_kind: &str,
    preview_seq: u64,
    preview_id: &str,
    revision: &str,
) -> serde_json::Value {
    serde_json::json!({
        "preview_kind": preview_kind,
        "preview_seq": preview_seq,
        "preview_id": preview_id,
        "revision": revision,
    })
}

// Frozen copy of the schema-1 reader contract from source 9a70f1f69519c6868dbd355c0eac5891c5fe435c.
// Keep this independent of the current InboxStatus so a persisted value added after that source
// cannot silently make the rollback compatibility assertion tautological.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacySchema1InboxStatus {
    Pending,
    Processing,
    AwaitingConfirmation,
    Completed,
    Retryable,
    Failed,
    Uncertain,
    Stale,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct LegacySchema1CloudRequest {
    seq: u64,
    kind: String,
    payload: serde_json::Value,
    created_at: u64,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl LegacySchema1CloudRequest {
    fn validate(&self) {
        const LEGACY_MAX_JS_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
        const LEGACY_MAX_REQUEST_BYTES: usize = 1024 * 1024;
        const LEGACY_MAX_IMPORT_BYTES: usize = 256 * 1024;

        assert!(self.seq > 0 && self.seq <= LEGACY_MAX_JS_SAFE_INTEGER);
        assert!(self.payload.is_object());
        if self.kind == "legacy_import" {
            let text = self
                .payload
                .get("text")
                .and_then(|value| value.as_str())
                .expect("legacy schema-1 legacy_import payload must contain text");
            assert!(text.len() <= LEGACY_MAX_IMPORT_BYTES);
        }
        let encoded = serde_json::to_vec(self).expect("legacy schema-1 request should encode");
        assert!(encoded.len() <= LEGACY_MAX_REQUEST_BYTES);
        // Schema 1 deliberately had no request-kind allowlist; preview_cancel remains readable.
    }
}

#[derive(Debug, serde::Deserialize)]
struct LegacySchema1InboxRecord {
    schema_version: u32,
    request: LegacySchema1CloudRequest,
    status: LegacySchema1InboxStatus,
    attempts: u32,
    #[serde(default)]
    received_at: Option<u64>,
    updated_at: u64,
    #[serde(default)]
    next_attempt_at: u64,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    result: Option<serde_json::Value>,
}

fn read_legacy_schema1_inbox_record(path: &Path) -> LegacySchema1InboxRecord {
    let bytes =
        fs::read(path).expect("persisted inbox record should be readable from fixture storage");
    let record: LegacySchema1InboxRecord = serde_json::from_slice(&bytes)
        .expect("persisted inbox record should decode with the frozen schema-1 reader");
    assert_eq!(record.schema_version, 1);
    record.request.validate();
    let _legacy_fields = (
        record.attempts,
        record.received_at,
        record.updated_at,
        record.next_attempt_at,
        record.error.as_deref(),
        record.result.as_ref(),
        record.request.created_at,
        &record.request.extra,
    );
    record
}

#[tokio::test]
async fn preview_cancel_rejects_completed_confirmation_after_history_eviction_and_reopen_mock_telegram_e2e()
 {
    const PREVIEW_SEQ: u64 = 19_101;
    const CONFIRM_SEQ: u64 = 19_102;
    const CANCEL_SEQ: u64 = 19_103;
    const HISTORY_START_SEQ: u64 = 30_000;
    const HISTORY_RECORDS: u64 = 120;

    let (telegram, _telegram_requests, shutdown, server) = spawn_fake_telegram_api().await;
    let (fixture, queue, inbox) = media_library_e2e_tests::create_migration_fixture(
        "preview-cancel-confirmation-gap-e2e",
        crate::cloud::TEST_DATABASE_EPOCH,
    );
    let source_bytes = b"confirmed source moves exactly once";
    let source_path = fixture.archive_root.join("crash-confirm.mp4");
    fs::write(&source_path, source_bytes).expect("confirmation fixture should be written");

    let runtime = make_runtime(
        telegram.clone(),
        fixture.config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let root_binding = cloud_test_root_binding(&queue, &fixture.target_library_id);
    let item_id = media_library_e2e_tests::scan_file_item_id(
        &runtime,
        19_100,
        &fixture.target_library_id,
        "crash-confirm.mp4",
    )
    .await;
    let preview = run_library_management_test_request(
        &runtime,
        PREVIEW_SEQ,
        "file_preview",
        serde_json::json!({
            "library_id": fixture.target_library_id,
            "root_binding": root_binding,
            "item_ids": [item_id],
            "target_relative_dir": "confirmed-after-restart",
            "conflict": "skip",
        }),
    )
    .await;
    assert_eq!(
        preview.status,
        InboxStatus::AwaitingConfirmation,
        "file preview should be ready before confirmation: {:?}",
        preview.error
    );
    let preview_result = preview.result.expect("preview result should be retained");
    let preview_id = preview_result["preview_id"]
        .as_str()
        .expect("preview ID should be present")
        .to_string();
    let revision = preview_result["revision"]
        .as_str()
        .expect("preview revision should be present")
        .to_string();

    let confirmation = run_library_management_test_request(
        &runtime,
        CONFIRM_SEQ,
        "file_confirm",
        serde_json::json!({
            "preview_id": preview_id,
            "revision": revision,
        }),
    )
    .await;
    assert_eq!(
        confirmation.status,
        InboxStatus::Completed,
        "the real confirmation should complete before the simulated crash gap: {:?}",
        confirmation.error
    );
    let confirmation_result = confirmation
        .result
        .clone()
        .expect("completed confirmation should preserve its result");
    assert_eq!(confirmation_result["preview_id"], preview_id);
    assert_eq!(confirmation_result["revision"], revision);
    let confirmed_path = fixture
        .archive_root
        .join("confirmed-after-restart/crash-confirm.mp4");
    assert_eq!(fs::read(&confirmed_path).unwrap(), source_bytes);
    assert!(
        !source_path.exists(),
        "confirmation should move the source file"
    );

    // Leave the completed confirmation receipt intact, as if restart happened after its durable
    // write but before the related preview update was persisted.
    let management_permit = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.management_dispatch.clone().acquire_owned(),
    )
    .await
    .expect("confirmation dispatch should finish before simulating the crash gap")
    .expect("management semaphore should remain open");
    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(management_permit);
    let stored_confirmation = inbox
        .record(CONFIRM_SEQ)
        .expect("completed confirmation should reload")
        .expect("completed confirmation receipt should remain present");
    assert_eq!(stored_confirmation.status, InboxStatus::Completed);
    assert_eq!(
        stored_confirmation.result,
        Some(confirmation_result.clone())
    );
    let stored_preview = inbox
        .record(PREVIEW_SEQ)
        .expect("preview should reload before simulating the gap")
        .expect("preview receipt should remain present");
    let original_preview_result = stored_preview
        .result
        .clone()
        .expect("original preview result should remain durable");
    inbox
        .update(PREVIEW_SEQ, |record| {
            record.status = InboxStatus::AwaitingConfirmation;
        })
        .expect("the simulated crash gap should preserve an awaiting preview record");
    assert_eq!(
        inbox.record(PREVIEW_SEQ).unwrap().unwrap().result,
        Some(original_preview_result.clone())
    );

    for offset in 0..HISTORY_RECORDS {
        let seq = HISTORY_START_SEQ + offset;
        inbox
            .persist(CloudRequest {
                seq,
                kind: "library_scan".to_string(),
                payload: serde_json::json!({ "history_fixture": true, "ordinal": offset }),
                created_at: now_millis(),
                extra: serde_json::Map::new(),
            })
            .expect("unrelated management receipt should persist");
        inbox
            .update(seq, |record| {
                record.status = InboxStatus::Completed;
                record.result = Some(serde_json::json!({ "history_fixture": true }));
            })
            .expect("unrelated management receipt should become terminal");
    }

    let (bounded_history, _) = inbox
        .state_records_bounded(20)
        .expect("bounded UI history should remain readable");
    assert!(
        bounded_history
            .iter()
            .all(|record| record.request.seq != CONFIRM_SEQ),
        "completed confirmation should be evicted from bounded recent management history"
    );
    assert_eq!(
        inbox.record(CONFIRM_SEQ).unwrap().unwrap().result,
        Some(confirmation_result.clone()),
        "history eviction must not delete the durable confirmation proof"
    );

    drop(inbox);
    let inbox = Arc::new(
        open_runtime_test_inbox(&fixture.video_root).expect("crash-gap inbox should reopen"),
    );
    // Startup indexing is intentionally paged; continue it before submitting the next request.
    for _ in 0..16 {
        let _ = inbox
            .pending()
            .expect("bounded inbox recovery should make progress");
    }
    let (reopened_history, _) = inbox
        .state_records_bounded(20)
        .expect("reopened inbox should finish its bounded index recovery");
    assert!(
        reopened_history
            .iter()
            .all(|record| record.request.seq != CONFIRM_SEQ),
        "reopened UI history should still omit the evicted confirmation"
    );
    assert_eq!(
        inbox
            .record(CONFIRM_SEQ)
            .expect("confirmation proof should reload after restart")
            .expect("confirmation proof should remain stored after UI eviction")
            .result,
        Some(confirmation_result.clone())
    );

    let runtime = make_runtime(
        telegram.clone(),
        fixture.config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let cancellation = run_library_management_test_request(
        &runtime,
        CANCEL_SEQ,
        "preview_cancel",
        preview_cancel_test_payload("file_preview", PREVIEW_SEQ, &preview_id, &revision),
    )
    .await;
    assert!(
        matches!(
            cancellation.status,
            InboxStatus::Failed | InboxStatus::Uncertain
        ),
        "a durable completed confirmation must block cancellation: {:?} {:?}",
        cancellation.status,
        cancellation.error
    );
    assert_ne!(cancellation.status, InboxStatus::Cancelled);
    assert!(
        !cancellation
            .result
            .as_ref()
            .is_some_and(|result| result["cancelled"].as_bool() == Some(true))
    );
    let preview_after_cancel_attempt = inbox
        .record(PREVIEW_SEQ)
        .expect("preview should reload after the rejected cancellation")
        .expect("preview receipt should remain stored");
    assert_eq!(
        preview_after_cancel_attempt.status,
        InboxStatus::Completed,
        "terminal confirmation proof should retire the stale awaiting preview"
    );
    assert_eq!(
        preview_after_cancel_attempt.result,
        Some(original_preview_result)
    );
    let confirmation_after_cancel_attempt = inbox
        .record(CONFIRM_SEQ)
        .expect("confirmation should reload after the rejected cancellation")
        .expect("confirmation receipt should remain stored");
    assert_eq!(
        confirmation_after_cancel_attempt.status,
        InboxStatus::Completed
    );
    assert_eq!(
        confirmation_after_cancel_attempt.result,
        Some(confirmation_result)
    );
    assert_eq!(fs::read(&confirmed_path).unwrap(), source_bytes);
    assert!(!source_path.exists());

    let permit = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.management_dispatch.clone().acquire_owned(),
    )
    .await
    .expect("management dispatch should finish before cleanup")
    .expect("management semaphore should remain open");
    drop(permit);
    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(fixture.root);
}

#[tokio::test]
async fn cloud_hourly_maintenance_skips_unchanged_state_and_publishes_changed_content() {
    let root = temp_cloud_bot_dir("hourly-semantic-snapshot");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let (default_library_id, _) = cloud_test_default_library_binding(&queue);
    inbox
        .record_successful_library_scan_at(
            &default_library_id,
            now_seconds(),
            std::slice::from_ref(&default_library_id),
        )
        .expect("recent full scan time should prevent a daily scan during this test");

    let snapshot = empty_cloud_test_library_snapshot("hourly-baseline");
    let (cloud_base_url, cloud_state, cloud_shutdown, cloud_server) =
        spawn_fake_cloud_api(config.downloads.video_dir.clone(), Vec::new()).await;
    let mut runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    runtime.client = CloudClient::with_test_base_url(&cloud_base_url)
        .expect("test cloud client should use localhost");
    *runtime.library_snapshot.lock().await = Some(snapshot.clone());
    runtime
        .library_snapshots
        .lock()
        .await
        .insert(default_library_id.clone(), snapshot.clone());

    let expiry = Duration::from_millis(300);
    let reporter = tokio::spawn(cloud_state_reporter_with_retry_policy(
        runtime.clone(),
        expiry,
        Duration::from_millis(5),
        Duration::from_millis(100),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !cloud_state
                .state_posts
                .lock()
                .expect("fake state-post lock should not poison")
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bootstrap snapshot should publish");

    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(
        cloud_state
            .state_posts
            .lock()
            .expect("fake state-post lock should not poison")
            .len(),
        1,
        "an hourly availability check with unchanged semantic state must not write Cloud state"
    );

    let mut changed = snapshot;
    changed.revision = "hourly-content-changed".to_string();
    changed.scanned_at = now_seconds();
    changed.items.push(LibraryItem {
        id: "new-item".to_string(),
        title: "New clip".to_string(),
        relative_path: "New clip.mp4".to_string(),
        bytes: 42,
        width: None,
        height: None,
        codec: None,
        source_ids: Vec::new(),
        collection: None,
        organization_status: None,
        attachments: Vec::new(),
        joined_parts: Vec::new(),
        authoritative_nfo_path: None,
        confidence: Confidence::High,
        metadata_status: MetadataStatus::Complete,
        integrity_status: IntegrityStatus::Unverified,
        physical_identity: None,
        presence: Presence::Present,
    });
    *runtime.library_snapshot.lock().await = Some(changed.clone());
    runtime
        .library_snapshots
        .lock()
        .await
        .insert(default_library_id, changed);
    runtime.state_notify.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        cloud_state
            .state_posts
            .lock()
            .expect("fake state-post lock should not poison")
            .len(),
        1,
        "ordinary queue notifications do not turn idle background changes into unrequested writes"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if cloud_state
                .state_posts
                .lock()
                .expect("fake state-post lock should not poison")
                .len()
                >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the next hourly check should publish changed media content");
    assert_eq!(
        cloud_state
            .state_posts
            .lock()
            .expect("fake state-post lock should not poison")
            .len(),
        2,
        "one changed background snapshot should produce one Cloud write"
    );

    reporter.abort();
    let _ = reporter.await;
    drop(runtime);
    drop(inbox);
    drop(queue);
    stop_fake_cloud_api(cloud_shutdown, cloud_server).await;
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn due_full_scan_preserves_previous_state_on_failure_and_advances_after_success() {
    let root = temp_cloud_bot_dir("failed-due-full-scan");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = root.join("videos");
    config.downloads.pdf_dir = root.join("pdfs");
    config
        .ensure_runtime_dirs()
        .expect("test download roots should create");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    queue
        .refresh_video_libraries()
        .expect("registered test library should be available");
    let inbox = Arc::new(
        open_runtime_test_inbox(&config.downloads.video_dir).expect("cloud inbox should open"),
    );
    let (library_id, _) = cloud_test_default_library_binding(&queue);
    let last_successful_scan =
        now_seconds().saturating_sub(super::CLOUD_LIBRARY_FULL_SCAN_INTERVAL.as_secs());
    inbox
        .record_successful_library_scan_at(
            &library_id,
            last_successful_scan,
            std::slice::from_ref(&library_id),
        )
        .expect("old complete scan time should persist");

    let previous = empty_cloud_test_library_snapshot("last-complete-snapshot");
    let runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config,
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    *runtime.library_snapshot.lock().await = Some(previous.clone());
    runtime
        .library_snapshots
        .lock()
        .await
        .insert(library_id.clone(), previous.clone());
    *runtime
        .test_library_refresh_failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some("injected incomplete scan".to_string());

    super::scan_due_cloud_libraries(&runtime)
        .await
        .expect("a failed library scan should defer and allow the hourly pass to continue");
    assert!(
        runtime
            .test_library_refresh_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none(),
        "the due scan should have attempted the available library"
    );
    assert_eq!(
        runtime
            .library_snapshots
            .lock()
            .await
            .get(&library_id)
            .map(|snapshot| snapshot.revision.as_str()),
        Some("last-complete-snapshot")
    );
    assert_eq!(
        inbox
            .last_successful_library_scans()
            .unwrap()
            .get(&library_id)
            .copied(),
        Some(last_successful_scan)
    );
    assert!(super::cloud_library_full_scan_due(
        Some(last_successful_scan),
        now_seconds(),
        true,
        true,
    ));

    fs::write(
        runtime.bot.config.downloads.video_dir.join("new-clip.mp4"),
        b"new local fixture media",
    )
    .expect("new media should write");
    super::scan_due_cloud_libraries(&runtime)
        .await
        .expect("the still-due library should successfully scan on the next pass");
    let completed = runtime
        .library_snapshots
        .lock()
        .await
        .get(&library_id)
        .cloned()
        .expect("a successful complete scan should publish its local snapshot");
    assert!(completed.scanned_at > last_successful_scan);
    assert!(completed.items.iter().any(|item| {
        item.relative_path == "new-clip.mp4" && item.presence == Presence::Present
    }));
    assert_eq!(
        inbox
            .last_successful_library_scans()
            .unwrap()
            .get(&library_id)
            .copied(),
        Some(completed.scanned_at)
    );

    drop(runtime);
    drop(inbox);
    drop(queue);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn busy_library_retry_does_not_delay_another_library_full_scan_deadline() {
    let root = temp_cloud_bot_dir("per-library-due-scan-retry");
    let video_root = root.join("videos");
    let pdf_root = root.join("pdfs");
    let completed_root = root.join("completed");
    let upcoming_root = root.join("upcoming");
    let mut config = AppConfig::for_test();
    config.downloads.video_dir = video_root.clone();
    config.downloads.pdf_dir = pdf_root;
    config
        .ensure_runtime_dirs()
        .expect("test roots should create");
    fs::create_dir(&completed_root).expect("completed library root should create");
    fs::create_dir(&upcoming_root).expect("upcoming library root should create");
    fs::write(
        completed_root.join("completed.mp4"),
        b"completed scan fixture",
    )
    .expect("completed library media should write");
    let queue = Arc::new(QueueManager::open(&config).expect("task queue should open"));
    let completed_library_id = queue
        .register_video_library("Completed", &completed_root, None, false, false)
        .expect("completed test library should register")
        .id;
    let upcoming_library_id = queue
        .register_video_library("Upcoming", &upcoming_root, None, false, false)
        .expect("upcoming test library should register")
        .id;
    queue
        .refresh_video_libraries()
        .expect("all test libraries should be available");
    let (busy_library_id, _) = cloud_test_default_library_binding(&queue);
    let inbox = Arc::new(open_runtime_test_inbox(&video_root).expect("cloud inbox should open"));
    let active_library_ids = queue
        .registry_snapshot()
        .expect("registered libraries should load")
        .libraries
        .into_iter()
        .map(|library| library.id)
        .collect::<Vec<_>>();
    let now = now_seconds();
    let full_scan_interval = super::CLOUD_LIBRARY_FULL_SCAN_INTERVAL.as_secs();
    let due_scan_at = now.saturating_sub(full_scan_interval);
    let upcoming_scan_at = now.saturating_sub(full_scan_interval.saturating_sub(300));
    for (library_id, scanned_at) in [
        (&busy_library_id, due_scan_at),
        (&completed_library_id, due_scan_at),
        (&upcoming_library_id, upcoming_scan_at),
    ] {
        inbox
            .record_successful_library_scan_at(library_id, scanned_at, &active_library_ids)
            .expect("per-library scan receipt should persist");
    }

    let runtime = make_runtime(
        TelegramClient::with_test_api_base_url(
            TEST_TELEGRAM_TOKEN.to_string(),
            "http://127.0.0.1:1".to_string(),
        ),
        config,
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let mut busy_snapshot = empty_cloud_test_library_snapshot("busy-before-hourly-check");
    busy_snapshot.scanned_at = due_scan_at;
    let mut completed_snapshot = empty_cloud_test_library_snapshot("completed-before-hourly-check");
    completed_snapshot.scanned_at = due_scan_at;
    let mut upcoming_snapshot = empty_cloud_test_library_snapshot("upcoming-before-deadline");
    upcoming_snapshot.scanned_at = upcoming_scan_at;
    {
        let mut snapshots = runtime.library_snapshots.lock().await;
        snapshots.insert(busy_library_id.clone(), busy_snapshot.clone());
        snapshots.insert(completed_library_id.clone(), completed_snapshot);
        snapshots.insert(upcoming_library_id.clone(), upcoming_snapshot);
    }
    *runtime.library_snapshot.lock().await = Some(busy_snapshot);

    let output_lease =
        downloader::hold_video_outputs_for_migration(std::slice::from_ref(&video_root))
            .await
            .expect("default library output should be held busy");
    let (manual_runtime, _) = media_library_bot::scoped_runtime(&runtime, Some(&busy_library_id))
        .expect("default library scan runtime should be scoped");
    let manual_library_id = busy_library_id.clone();
    let manual_scan = tokio::spawn(async move {
        media_library_bot::refresh_library(&manual_runtime, Some(&manual_library_id)).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let operation_gate = runtime
                .library_snapshot_operation_gates
                .lock()
                .await
                .get(&busy_library_id)
                .cloned();
            if operation_gate.is_some_and(|gate| gate.try_lock().is_err()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("manual scan should reach the busy library's output lock");
    assert!(
        runtime.library_scan_publication_gate.try_lock().is_ok(),
        "a manual scan waiting for one root must not hold the global snapshot commit gate"
    );
    let mut library_scan_retry_not_before = HashMap::new();
    super::scan_due_cloud_libraries_with_retries(
        &runtime,
        &mut library_scan_retry_not_before,
        Duration::from_secs(60 * 60),
    )
    .await
    .expect("the hourly scan pass should continue past one busy library");
    let busy_retry = *library_scan_retry_not_before
        .get(&busy_library_id)
        .expect("the busy library should get its own retry deadline");
    assert!(
        !library_scan_retry_not_before.contains_key(&completed_library_id),
        "the completed library should not inherit the unrelated busy retry"
    );
    assert!(
        !library_scan_retry_not_before.contains_key(&upcoming_library_id),
        "the upcoming library should keep its own full-scan deadline"
    );
    let receipts = inbox
        .last_successful_library_scans()
        .expect("per-library scan receipts should remain readable");
    assert_eq!(receipts.get(&busy_library_id), Some(&due_scan_at));
    assert!(receipts[&completed_library_id] > due_scan_at);
    assert_eq!(receipts.get(&upcoming_library_id), Some(&upcoming_scan_at));
    let next_deadline = super::next_cloud_library_full_scan_deadline(
        &runtime,
        &library_scan_retry_not_before,
        None,
    )
    .await
    .expect("the next per-library scan deadline should be calculable");
    assert!(
        next_deadline < busy_retry,
        "the upcoming library should become due before the unrelated busy-library retry"
    );

    drop(output_lease);
    manual_scan
        .await
        .expect("manual scan task should join")
        .expect("manual scan should finish after the output lease is released");
    assert!(
        inbox
            .last_successful_library_scans()
            .expect("scan receipts should remain readable after the manual scan")
            .get(&busy_library_id)
            .is_some_and(|scanned_at| *scanned_at > due_scan_at),
        "the same-library manual scan should publish after the output lease is released"
    );
    drop(runtime);
    drop(inbox);
    drop(queue);
    let _ = fs::remove_dir_all(root);
}

#[path = "cloud_liveness_tests.rs"]
mod liveness;

#[tokio::test]
async fn preview_cancel_is_durable_binding_independent_and_preserves_completed_files_mock_telegram_e2e()
 {
    const CONFIRM_PREVIEW_SEQ: u64 = 9_501;
    const CANCEL_FILE_PREVIEW_SEQ: u64 = 9_508;
    const CANCEL_MIGRATION_PREVIEW_SEQ: u64 = 9_509;
    const LEGACY_STALE_SCAN_SEQ: u64 = 9_515;
    const LEGACY_STALE_PREVIEW_SEQ: u64 = 9_516;
    const LEGACY_PREVIEW_CANCELLED_ERROR: &str = "This preview was cancelled before confirmation.";

    let (telegram, _telegram_requests, shutdown, server) = spawn_fake_telegram_api().await;
    let (fixture, queue, inbox) = media_library_e2e_tests::create_migration_fixture(
        "preview-cancel-management-e2e",
        crate::cloud::TEST_DATABASE_EPOCH,
    );
    let confirm_bytes = b"confirmed file stays complete";
    let cancel_bytes = b"cancelled preview leaves this file in place";
    let migration_bytes = b"cancelled migration leaves its source in place";
    let stale_preview_bytes = b"legacy stale preview remains stale";
    fs::write(fixture.archive_root.join("confirm-me.mp4"), confirm_bytes)
        .expect("confirm fixture should write");
    fs::write(fixture.archive_root.join("cancel-me.mp4"), cancel_bytes)
        .expect("cancel fixture should write");
    fs::write(
        fixture.video_root.join("migration-source.mp4"),
        migration_bytes,
    )
    .expect("migration fixture should write");
    fs::write(
        fixture.archive_root.join("legacy-stale-preview.mp4"),
        stale_preview_bytes,
    )
    .expect("legacy stale preview fixture should write");

    let runtime = make_runtime(
        telegram.clone(),
        fixture.config.clone(),
        Arc::clone(&queue),
        Arc::clone(&inbox),
    );
    let dispatcher = tokio::spawn(cloud_request_dispatcher(runtime.clone()));
    let archive_binding = cloud_test_root_binding(&queue, &fixture.target_library_id);

    let confirm_item_id = media_library_e2e_tests::scan_file_item_id(
        &runtime,
        9_500,
        &fixture.target_library_id,
        "confirm-me.mp4",
    )
    .await;
    let confirm_preview = run_library_management_test_request(
        &runtime,
        CONFIRM_PREVIEW_SEQ,
        "file_preview",
        serde_json::json!({
            "library_id": fixture.target_library_id,
            "root_binding": archive_binding,
            "item_ids": [confirm_item_id],
            "target_relative_dir": "confirmed",
            "conflict": "skip",
        }),
    )
    .await;
    assert_eq!(
        confirm_preview.status,
        InboxStatus::AwaitingConfirmation,
        "{:?}",
        confirm_preview.error
    );
    let confirm_preview_result = confirm_preview
        .result
        .clone()
        .expect("file preview should retain its durable result");
    let confirm_preview_id = confirm_preview_result["preview_id"]
        .as_str()
        .expect("file preview should have an ID")
        .to_string();
    let confirm_revision = confirm_preview_result["revision"]
        .as_str()
        .expect("file preview should have a revision")
        .to_string();

    for (seq, payload) in [
        (
            9_502,
            preview_cancel_test_payload(
                "file_preview",
                CONFIRM_PREVIEW_SEQ,
                &confirm_preview_id,
                "wrong-revision",
            ),
        ),
        (
            9_503,
            preview_cancel_test_payload(
                "file_preview",
                99_999,
                &confirm_preview_id,
                &confirm_revision,
            ),
        ),
        (
            9_504,
            preview_cancel_test_payload(
                "library_migration_preview",
                CONFIRM_PREVIEW_SEQ,
                &confirm_preview_id,
                &confirm_revision,
            ),
        ),
    ] {
        let rejected =
            run_library_management_test_request(&runtime, seq, "preview_cancel", payload).await;
        assert_eq!(
            rejected.status,
            InboxStatus::Failed,
            "a mismatched preview identity must not be cancelled"
        );
    }
    let still_confirmable = inbox
        .record(CONFIRM_PREVIEW_SEQ)
        .expect("file preview receipt should reload after rejected cancellations")
        .expect("file preview receipt should remain present");
    assert_eq!(still_confirmable.status, InboxStatus::AwaitingConfirmation);
    assert_eq!(still_confirmable.result, Some(confirm_preview_result));

    let confirmed = run_library_management_test_request(
        &runtime,
        9_505,
        "file_confirm",
        serde_json::json!({
            "preview_id": confirm_preview_id,
            "revision": confirm_revision,
        }),
    )
    .await;
    assert_eq!(
        confirmed.status,
        InboxStatus::Completed,
        "{:?}",
        confirmed.error
    );
    let confirmed_path = fixture.archive_root.join("confirmed/confirm-me.mp4");
    assert_eq!(fs::read(&confirmed_path).unwrap(), confirm_bytes);

    let cancel_after_confirm = run_library_management_test_request(
        &runtime,
        9_506,
        "preview_cancel",
        preview_cancel_test_payload(
            "file_preview",
            CONFIRM_PREVIEW_SEQ,
            &confirm_preview_id,
            &confirm_revision,
        ),
    )
    .await;
    assert_eq!(
        cancel_after_confirm.status,
        InboxStatus::Failed,
        "a completed confirmation must not be cancelled"
    );
    assert_eq!(fs::read(&confirmed_path).unwrap(), confirm_bytes);

    let cancel_item_id = media_library_e2e_tests::scan_file_item_id(
        &runtime,
        9_507,
        &fixture.target_library_id,
        "cancel-me.mp4",
    )
    .await;
    let cancel_file_preview = run_library_management_test_request(
        &runtime,
        CANCEL_FILE_PREVIEW_SEQ,
        "file_preview",
        serde_json::json!({
            "library_id": fixture.target_library_id,
            "root_binding": archive_binding,
            "item_ids": [cancel_item_id],
            "target_relative_dir": "should-not-be-created",
            "conflict": "skip",
        }),
    )
    .await;
    assert_eq!(
        cancel_file_preview.status,
        InboxStatus::AwaitingConfirmation,
        "{:?}",
        cancel_file_preview.error
    );
    let cancel_file_result = cancel_file_preview
        .result
        .clone()
        .expect("cancellable file preview should retain its result");
    let cancel_file_id = cancel_file_result["preview_id"]
        .as_str()
        .expect("cancellable file preview should have an ID")
        .to_string();
    let cancel_file_revision = cancel_file_result["revision"]
        .as_str()
        .expect("cancellable file preview should have a revision")
        .to_string();

    let stale_item_id = media_library_e2e_tests::scan_file_item_id(
        &runtime,
        LEGACY_STALE_SCAN_SEQ,
        &fixture.target_library_id,
        "legacy-stale-preview.mp4",
    )
    .await;
    let stale_preview = run_library_management_test_request(
        &runtime,
        LEGACY_STALE_PREVIEW_SEQ,
        "file_preview",
        serde_json::json!({
            "library_id": fixture.target_library_id,
            "root_binding": archive_binding,
            "item_ids": [stale_item_id],
            "target_relative_dir": "legacy-stale-preview",
            "conflict": "skip",
        }),
    )
    .await;
    assert_eq!(stale_preview.status, InboxStatus::AwaitingConfirmation);
    let stale_preview_result = stale_preview
        .result
        .clone()
        .expect("ordinary stale preview should retain its result");
    let stale_preview_id = stale_preview_result["preview_id"]
        .as_str()
        .expect("ordinary stale preview should have an ID")
        .to_string();
    inbox
        .update(LEGACY_STALE_PREVIEW_SEQ, |record| {
            record.status = InboxStatus::Stale
        })
        .expect("ordinary preview should persist its legacy stale status");

    let migration_preview = run_library_management_test_request(
        &runtime,
        CANCEL_MIGRATION_PREVIEW_SEQ,
        "library_migration_preview",
        bound_migration_preview_payload(
            &queue,
            &fixture.source_library_id,
            &fixture.target_library_id,
            serde_json::json!({
                "scope": "library",
                "conflict": "skip",
                "include_incomplete_tasks": false,
            }),
        ),
    )
    .await;
    assert_eq!(
        migration_preview.status,
        InboxStatus::AwaitingConfirmation,
        "{:?}",
        migration_preview.error
    );
    let migration_result = migration_preview
        .result
        .clone()
        .expect("migration preview should retain its durable result");
    let migration_id = migration_result["id"]
        .as_str()
        .expect("migration preview should have an ID")
        .to_string();
    let migration_revision = migration_result["revision"]
        .as_str()
        .expect("migration preview should have a revision")
        .to_string();

    let offline_archive = fixture.root.join("archive-offline");
    fs::rename(&fixture.archive_root, &offline_archive)
        .expect("registered archive root should become unavailable for cancellation");
    let cancelled_file = run_library_management_test_request(
        &runtime,
        9_510,
        "preview_cancel",
        preview_cancel_test_payload(
            "file_preview",
            CANCEL_FILE_PREVIEW_SEQ,
            &cancel_file_id,
            &cancel_file_revision,
        ),
    )
    .await;
    assert_eq!(
        cancelled_file.status,
        InboxStatus::Completed,
        "{:?}",
        cancelled_file.error
    );
    assert_eq!(cancelled_file.result.as_ref().unwrap()["cancelled"], true);
    assert_eq!(
        cancelled_file.result.as_ref().unwrap()["preview_kind"],
        "file_preview"
    );
    assert_eq!(
        cancelled_file.result.as_ref().unwrap()["preview_seq"],
        CANCEL_FILE_PREVIEW_SEQ
    );
    assert_eq!(
        cancelled_file.result.as_ref().unwrap()["preview_id"],
        cancel_file_id
    );
    assert_eq!(
        cancelled_file.result.as_ref().unwrap()["revision"],
        cancel_file_revision
    );

    let repeated_cancel = run_library_management_test_request(
        &runtime,
        9_511,
        "preview_cancel",
        preview_cancel_test_payload(
            "file_preview",
            CANCEL_FILE_PREVIEW_SEQ,
            &cancel_file_id,
            &cancel_file_revision,
        ),
    )
    .await;
    assert_eq!(repeated_cancel.status, InboxStatus::Completed);

    let cancelled_migration = run_library_management_test_request(
        &runtime,
        9_512,
        "preview_cancel",
        preview_cancel_test_payload(
            "library_migration_preview",
            CANCEL_MIGRATION_PREVIEW_SEQ,
            &migration_id,
            &migration_revision,
        ),
    )
    .await;
    assert_eq!(
        cancelled_migration.status,
        InboxStatus::Completed,
        "cancellation must remain available when a target library root is missing: {:?}",
        cancelled_migration.error
    );
    assert_eq!(
        cancelled_migration.result.as_ref().unwrap()["cancelled"],
        true
    );

    for (seq, preview_kind, preview_id, revision, original_result) in [
        (
            CANCEL_FILE_PREVIEW_SEQ,
            "file_preview",
            cancel_file_id.as_str(),
            cancel_file_revision.as_str(),
            &cancel_file_result,
        ),
        (
            CANCEL_MIGRATION_PREVIEW_SEQ,
            "library_migration_preview",
            migration_id.as_str(),
            migration_revision.as_str(),
            &migration_result,
        ),
    ] {
        let legacy_target = read_legacy_schema1_inbox_record(&inbox.record_path_for_test(seq));
        assert_eq!(legacy_target.request.kind, preview_kind);
        assert_eq!(legacy_target.status, LegacySchema1InboxStatus::Stale);
        assert_eq!(
            legacy_target.error.as_deref(),
            Some(LEGACY_PREVIEW_CANCELLED_ERROR),
            "legacy readers should retain the human-readable cancellation reason"
        );
        let mut expected_disk_result = original_result.clone();
        expected_disk_result
            .as_object_mut()
            .expect("preview result should be an object")
            .insert(
                "_tvd_preview_cancelled_v1".to_string(),
                serde_json::json!({
                    "preview_seq": seq,
                    "preview_kind": preview_kind,
                    "preview_id": preview_id,
                    "revision": revision,
                }),
            );
        assert_eq!(legacy_target.result, Some(expected_disk_result));
    }

    for (seq, expected_payload) in [
        (
            9_510,
            preview_cancel_test_payload(
                "file_preview",
                CANCEL_FILE_PREVIEW_SEQ,
                &cancel_file_id,
                &cancel_file_revision,
            ),
        ),
        (
            9_512,
            preview_cancel_test_payload(
                "library_migration_preview",
                CANCEL_MIGRATION_PREVIEW_SEQ,
                &migration_id,
                &migration_revision,
            ),
        ),
    ] {
        let legacy_cancel_ack = read_legacy_schema1_inbox_record(&inbox.record_path_for_test(seq));
        assert_eq!(legacy_cancel_ack.request.kind, "preview_cancel");
        assert_eq!(legacy_cancel_ack.request.payload, expected_payload);
        assert_eq!(
            legacy_cancel_ack.status,
            LegacySchema1InboxStatus::Completed
        );
        assert_eq!(
            legacy_cancel_ack.result.as_ref().unwrap()["cancelled"],
            true
        );
    }

    let legacy_stale_without_marker =
        read_legacy_schema1_inbox_record(&inbox.record_path_for_test(LEGACY_STALE_PREVIEW_SEQ));
    assert_eq!(
        legacy_stale_without_marker.status,
        LegacySchema1InboxStatus::Stale
    );
    assert_eq!(legacy_stale_without_marker.request.kind, "file_preview");
    assert_eq!(
        legacy_stale_without_marker.result,
        Some(stale_preview_result.clone())
    );
    assert!(
        legacy_stale_without_marker
            .result
            .as_ref()
            .unwrap()
            .get("_tvd_preview_cancelled_v1")
            .is_none()
    );

    let file_cancelled_record = inbox
        .record(CANCEL_FILE_PREVIEW_SEQ)
        .expect("cancelled file preview receipt should reload")
        .expect("cancelled file preview receipt should remain present");
    assert_eq!(file_cancelled_record.status, InboxStatus::Cancelled);
    assert_eq!(
        file_cancelled_record.result,
        Some(cancel_file_result.clone())
    );
    let migration_cancelled_record = inbox
        .record(CANCEL_MIGRATION_PREVIEW_SEQ)
        .expect("cancelled migration preview receipt should reload")
        .expect("cancelled migration preview receipt should remain present");
    assert_eq!(migration_cancelled_record.status, InboxStatus::Cancelled);
    assert_eq!(
        migration_cancelled_record.result,
        Some(migration_result.clone())
    );
    let stale_without_marker = inbox
        .record(LEGACY_STALE_PREVIEW_SEQ)
        .expect("ordinary stale preview receipt should reload")
        .expect("ordinary stale preview receipt should remain present");
    assert_eq!(stale_without_marker.status, InboxStatus::Stale);
    assert_eq!(
        stale_without_marker.result,
        Some(stale_preview_result.clone())
    );

    let permit = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.management_dispatch.clone().acquire_owned(),
    )
    .await
    .expect("management dispatch should finish before reopening the inbox")
    .expect("management semaphore should remain open");
    drop(permit);
    dispatcher.abort();
    let _ = dispatcher.await;
    drop(runtime);
    drop(inbox);

    let reopened_inbox = Arc::new(
        open_runtime_test_inbox(&fixture.video_root).expect("cancelled inbox should reopen"),
    );
    for (seq, expected_result) in [
        (CANCEL_FILE_PREVIEW_SEQ, &cancel_file_result),
        (CANCEL_MIGRATION_PREVIEW_SEQ, &migration_result),
    ] {
        let record = reopened_inbox
            .record(seq)
            .expect("reopened preview receipt should load")
            .expect("reopened preview receipt should remain present");
        assert_eq!(record.status, InboxStatus::Cancelled);
        assert_eq!(record.result, Some((*expected_result).clone()));
        assert_eq!(
            record.error.as_deref(),
            Some(LEGACY_PREVIEW_CANCELLED_ERROR),
            "the current reader should retain the human-readable cancellation reason"
        );
        let runtime_projection =
            serde_json::to_value(&record).expect("reopened runtime cancellation should serialize");
        assert_eq!(runtime_projection["status"], "cancelled");
        assert_eq!(&runtime_projection["result"], expected_result);
        assert!(
            runtime_projection["result"]
                .get("_tvd_preview_cancelled_v1")
                .is_none()
        );
    }
    for seq in [9_510, 9_512] {
        let cancellation_ack = reopened_inbox
            .record(seq)
            .expect("reopened preview_cancel acknowledgement should load")
            .expect("reopened preview_cancel acknowledgement should remain present");
        assert_eq!(cancellation_ack.request.kind, "preview_cancel");
        assert_eq!(cancellation_ack.status, InboxStatus::Completed);
    }
    let reopened_stale_without_marker = reopened_inbox
        .record(LEGACY_STALE_PREVIEW_SEQ)
        .expect("ordinary stale preview should reopen")
        .expect("ordinary stale preview should remain present");
    assert_eq!(reopened_stale_without_marker.status, InboxStatus::Stale);
    assert_eq!(
        reopened_stale_without_marker.result,
        Some(stale_preview_result.clone())
    );

    fs::rename(&offline_archive, &fixture.archive_root)
        .expect("archive root should restore after the offline cancellation check");
    let reopened_runtime = make_runtime(
        telegram,
        fixture.config.clone(),
        Arc::clone(&queue),
        Arc::clone(&reopened_inbox),
    );
    let reopened_snapshot = build_cloud_state_snapshot(&reopened_runtime)
        .await
        .expect("cloud state should project the reopened cancellation history")
        .expect("runtime should publish a cloud state snapshot");
    for (seq, preview_id) in [
        (CANCEL_FILE_PREVIEW_SEQ, cancel_file_id.as_str()),
        (CANCEL_MIGRATION_PREVIEW_SEQ, migration_id.as_str()),
    ] {
        let operation = reopened_snapshot
            .operations
            .iter()
            .find(|entry| entry["seq"].as_u64() == Some(seq))
            .expect("cancelled preview should remain in operation history");
        assert_eq!(operation["status"], "cancelled");
        assert!(
            reopened_snapshot
                .previews
                .iter()
                .all(|entry| entry["preview_id"] != preview_id)
        );
    }
    let cancellation_operation = reopened_snapshot
        .operations
        .iter()
        .find(|entry| entry["seq"].as_u64() == Some(9_510))
        .expect("reopened preview_cancel acknowledgement should be indexed in history");
    assert_eq!(cancellation_operation["kind"], "preview_cancel");
    assert_eq!(cancellation_operation["status"], "completed");
    assert_eq!(cancellation_operation["result"]["cancelled"], true);
    let stale_operation = reopened_snapshot
        .operations
        .iter()
        .find(|entry| entry["seq"].as_u64() == Some(LEGACY_STALE_PREVIEW_SEQ))
        .expect("ordinary stale preview should remain in history after index rebuild");
    assert_eq!(stale_operation["kind"], "file_preview");
    assert_eq!(stale_operation["status"], "stale");
    assert!(
        reopened_snapshot
            .previews
            .iter()
            .all(|entry| entry["preview_id"] != stale_preview_id)
    );

    let reopened_dispatcher = tokio::spawn(cloud_request_dispatcher(reopened_runtime.clone()));
    let later_file_confirm = run_library_management_test_request(
        &reopened_runtime,
        9_513,
        "file_confirm",
        serde_json::json!({
            "preview_id": cancel_file_id,
            "revision": cancel_file_revision,
        }),
    )
    .await;
    assert_eq!(later_file_confirm.status, InboxStatus::Failed);
    let later_migration_confirm = run_library_management_test_request(
        &reopened_runtime,
        9_514,
        "library_migration_confirm",
        serde_json::json!({
            "preview_id": migration_id,
            "revision": migration_revision,
        }),
    )
    .await;
    assert_eq!(later_migration_confirm.status, InboxStatus::Failed);

    let restored_cancel_path = fixture.archive_root.join("cancel-me.mp4");
    assert_eq!(fs::read(&restored_cancel_path).unwrap(), cancel_bytes);
    assert!(
        !fixture
            .archive_root
            .join("should-not-be-created/cancel-me.mp4")
            .exists()
    );
    assert_eq!(fs::read(&confirmed_path).unwrap(), confirm_bytes);
    assert_eq!(
        fs::read(fixture.video_root.join("migration-source.mp4")).unwrap(),
        migration_bytes
    );
    assert_eq!(
        fs::read(fixture.archive_root.join("legacy-stale-preview.mp4")).unwrap(),
        stale_preview_bytes
    );
    assert!(!fixture.archive_root.join("migration-source.mp4").exists());

    let permit = tokio::time::timeout(
        Duration::from_secs(5),
        reopened_runtime.management_dispatch.clone().acquire_owned(),
    )
    .await
    .expect("reopened management dispatch should finish before cleanup")
    .expect("reopened management semaphore should remain open");
    drop(permit);
    reopened_dispatcher.abort();
    let _ = reopened_dispatcher.await;
    drop(reopened_runtime);
    drop(reopened_inbox);
    drop(queue);
    stop_fake_telegram_api(shutdown, server).await;
    let _ = fs::remove_dir_all(fixture.root);
}

use super::*;

#[tokio::test]
async fn completed_document_reply_preserves_artifact_when_attachment_fails_e2e() {
    use std::os::unix::fs::PermissionsExt;

    const PDF_BYTES: &[u8] = b"%PDF-1.7\nsynthetic PDF fixture\n";
    const HTML_BYTES: &[u8] = b"<!doctype html>\n<p>Synthetic offline archive</p>\n";

    for (case_index, (case, text, sender_succeeds, final_suffix)) in [
        (
            "success",
            "/pdf https://mp.weixin.qq.com/s/article-id",
            true,
            "Replied with the saved PDF.",
        ),
        (
            "attachment-failure",
            "/pdf https://example.test/report.pdf",
            false,
            "Telegram MTProto attachment: rate_limited. Telegram has temporarily limited uploads",
        ),
        (
            "automatic-zhihu",
            "https://zhuanlan.zhihu.com/p/12345",
            true,
            "Replied with the saved PDF.",
        ),
        (
            "automatic-wechat",
            "https://mp.weixin.qq.com/s/article-id",
            true,
            "Replied with the saved HTML archive.",
        ),
        (
            "explicit-html",
            "/html https://example.test/article",
            true,
            "Replied with the saved HTML archive.",
        ),
        (
            "html-attachment-failure",
            "/html https://example.test/report",
            false,
            "Telegram MTProto attachment: rate_limited. Telegram has temporarily limited uploads",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let is_html = matches!(
            case,
            "automatic-wechat" | "explicit-html" | "html-attachment-failure"
        );
        let bytes = if is_html { HTML_BYTES } else { PDF_BYTES };
        let file_name = if is_html { "report.html" } else { "report.pdf" };
        let expected_sha256 = format!("{:x}", sha2::Sha256::digest(bytes));
        let temp = tempfile::tempdir().expect("test directory");
        let root = temp.path();
        let mut config = AppConfig::for_test();
        config.downloads.video_dir = root.join("video");
        config.downloads.pdf_dir = root.join("pdf");
        config.tools.single_file = root.join("fake-single-file");
        let single_file_cli = config.tools.single_file.clone();
        config
            .ensure_runtime_dirs()
            .expect("test roots should create");

        let chat_id = 123_456_789;
        let original_message_id = 51 + case_index as i64;
        let update_id = 4_001 + case_index as i64;
        let bot_id = 987_654;
        config.telegram.token = format!("{bot_id}:test-token");
        config.telegram.allowed_chat_ids = vec![chat_id];
        config.telegram.allow_all_chats = false;

        let fake_uv = root.join("fake-uv");
        fs::write(
            &fake_uv,
            r#"#!/bin/sh
set -eu
output_dir=
profile=anonymous
format=pdf
generic_html=false
single_file=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output-dir) output_dir=$2; shift 2 ;;
    --single-file) single_file=$2; shift 2 ;;
    --use-zhihu-profile) profile=owner; shift ;;
    *"Build a self-contained WeChat article"*) format=html; shift ;;
    *"Build an offline HTML archive using the vendored SingleFile CLI."*) format=html; generic_html=true; shift ;;
    *) shift ;;
  esac
done
test -n "$output_dir"
mkdir -p "$output_dir"
printf '%s\n' "$profile" > "$(dirname "$0")/profile-mode"
printf '%s\n' "$single_file" > "$(dirname "$0")/single-file-arg"
if [ "$generic_html" = true ]; then
  case "$single_file" in /*) ;; *) exit 1 ;; esac
fi
if [ "$format" = html ]; then
  printf '%s\n' '<!doctype html>' '<p>Synthetic offline archive</p>' > "$output_dir/report.html"
else
  printf '%s\n' '%PDF-1.7' 'synthetic PDF fixture' > "$output_dir/report.pdf"
fi
printf '%s\n' "$output_dir/report.$format"
"#,
        )
        .expect("mock PDF worker should write");
        fs::set_permissions(&fake_uv, fs::Permissions::from_mode(0o700))
            .expect("mock PDF worker should be executable");
        config.tools.uv = fake_uv;

        let saved_document = config.downloads.pdf_dir.join(file_name);
        let sender = root.join("fake-mtproto-python");
        fs::write(
            &sender,
            r##"#!/usr/bin/env python3
import hashlib
import json
import os
from pathlib import Path
import stat
import sys

request = json.load(sys.stdin)
expected = json.loads(Path(__file__).with_name("sender-expectations.json").read_text())
file = Path(request["file_path"])
file_info = file.stat()
parent_info = file.parent.stat()
assert request["bot_token"] == expected["bot_token"]
assert request["chat_id"] == expected["chat_id"]
assert request["reply_to_message_id"] == expected["reply_to_message_id"]
assert request["file_name"] == expected["file_name"]
assert request["expected_sha256"] == expected["sha256"]
assert hashlib.sha256(file.read_bytes()).hexdigest() == expected["sha256"]
assert file.resolve() != Path(expected["source_path"]).resolve()
assert file.parent.name.startswith("telegram-video-downloader-pdf-reply-")
assert stat.S_IMODE(file_info.st_mode) == 0o600
assert stat.S_IMODE(parent_info.st_mode) == 0o700
assert file_info.st_uid == os.getuid() and file_info.st_nlink == 1
assert request["random_id"] != 0
Path(expected["request_log"]).write_text(json.dumps(request))
if expected["sender_succeeds"]:
    print(json.dumps({"ok": True}))
else:
    print(json.dumps({"ok": False, "error": "rate_limited"}))
    sys.exit(1)
"##,
        )
        .expect("mock sender should write");
        fs::set_permissions(&sender, fs::Permissions::from_mode(0o700))
            .expect("mock sender should be executable");
        config.music.helper_python = sender;

        let request_log = root.join("sender-request.json");
        fs::write(
            root.join("sender-expectations.json"),
            serde_json::to_vec(&serde_json::json!({
                "bot_token": config.telegram.token,
                "chat_id": chat_id,
                "reply_to_message_id": original_message_id,
                "file_name": file_name,
                "sha256": expected_sha256,
                "source_path": saved_document.display().to_string(),
                "request_log": request_log.display().to_string(),
                "sender_succeeds": sender_succeeds,
            }))
            .expect("sender expectations should encode"),
        )
        .expect("sender expectations should write");

        let queue = Arc::new(QueueManager::open(&config).expect("queue should open"));
        let (telegram, mut requests, updates, shutdown, server) = spawn_fake_telegram_api().await;
        let context = BotContext {
            telegram: telegram.clone(),
            config: Arc::new(config),
            job_dispatch: JobDispatch {
                download_semaphore: Arc::new(Semaphore::new(1)),
                duplicate_scan_semaphore: Arc::new(Semaphore::new(1)),
            },
            next_job_id: Arc::new(AtomicU64::new(1)),
            queue: Arc::clone(&queue),
            queue_start_retry_delay: Duration::ZERO,
            music: None,
            torrent: None,
        };
        updates
            .send(vec![serde_json::json!({
                "update_id": update_id,
                "message": {
                    "message_id": original_message_id,
                    "chat": {"id": chat_id, "type": "private"},
                    "from": {"id": chat_id},
                    "text": text
                }
            })])
            .expect("fake Telegram should accept the document request");
        let updates = telegram
            .get_updates(None, 0)
            .await
            .expect("fake Telegram should return the document request");
        let mut offset = None;
        process_telegram_updates_with_context(&context, updates, &mut offset)
            .await
            .expect("document request should enter the queue");
        assert_eq!(offset, Some(update_id + 1));

        let mut observed_messages = Vec::new();
        let final_text = tokio_timeout(Duration::from_secs(20), async {
            loop {
                let request = requests
                    .recv()
                    .await
                    .expect("fake Telegram request stream should remain open");
                if let Some(text) = request.body["text"].as_str() {
                    if text.starts_with("Finished job #") || text.starts_with("Failed job #") {
                        break text.to_owned();
                    }
                    observed_messages.push(text.to_owned());
                }
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!(
                "{case} document job did not report completion: {error}; messages: {observed_messages:?}"
            )
        });
        assert!(
            final_text.ends_with(final_suffix),
            "{case} document reply status was unexpected: {final_text}"
        );
        assert!(final_text.contains(&format!("Saved: {}", saved_document.display())));

        let task_id = format!("u{update_id}-0");
        let completed = queue
            .get(&task_id)
            .expect("completed task should load")
            .expect("completed task should remain in the queue");
        assert_eq!(completed.status, TaskStatus::Completed);
        let url = text
            .strip_prefix("/pdf ")
            .or_else(|| text.strip_prefix("/html "))
            .unwrap_or(text)
            .to_owned();
        let expected_job = match case {
            "automatic-wechat" => JobRequest::WeChatHtml { url },
            "explicit-html" | "html-attachment-failure" => JobRequest::Html { url },
            _ => JobRequest::Pdf { url },
        };
        assert_eq!(completed.job, expected_job);
        assert_eq!(completed.message_id, original_message_id);
        assert_eq!(completed.pdf_reply_bot_id, Some(bot_id));
        assert_eq!(
            fs::read_to_string(root.join("profile-mode"))
                .unwrap()
                .trim(),
            if case == "automatic-zhihu" {
                "owner"
            } else {
                "anonymous"
            }
        );
        assert_eq!(
            fs::read_to_string(root.join("single-file-arg"))
                .expect("fake helper should record the CLI argument")
                .trim(),
            if matches!(case, "explicit-html" | "html-attachment-failure") {
                single_file_cli.to_str().unwrap()
            } else {
                ""
            }
        );
        if case == "automatic-zhihu" {
            assert!(pdf_reply_job::permits_zhihu_profile(
                &context.config,
                &completed
            ));
            let mut legacy = completed.clone();
            legacy.pdf_reply_bot_id = None;
            assert!(!pdf_reply_job::permits_zhihu_profile(
                &context.config,
                &legacy
            ));
            let mut group = completed.clone();
            group.chat_id = -chat_id;
            assert!(!pdf_reply_job::permits_zhihu_profile(
                &context.config,
                &group
            ));
            let mut public_config = (*context.config).clone();
            public_config.telegram.allow_all_chats = true;
            assert!(!pdf_reply_job::permits_zhihu_profile(
                &public_config,
                &completed
            ));
            let mut other_bot = completed.clone();
            other_bot.pdf_reply_bot_id = Some(bot_id + 1);
            assert!(!pdf_reply_job::permits_zhihu_profile(
                &context.config,
                &other_bot
            ));
        }
        assert_eq!(
            completed.saved_location.as_deref(),
            Some(saved_document.to_str().unwrap())
        );
        assert_eq!(
            fs::read(&saved_document).expect("local document should remain"),
            bytes
        );

        let saved_key = saved_document.display().to_string();
        assert_eq!(
            completed.primary_media_hashes.get(&saved_key),
            Some(&expected_sha256),
            "the completed queue record should retain the exact document digest"
        );
        let request: serde_json::Value = serde_json::from_slice(
            &fs::read(&request_log).expect("fake sender should record its verified request"),
        )
        .expect("sender request should be JSON");
        assert_eq!(request["reply_to_message_id"], original_message_id);
        assert_eq!(request["expected_sha256"], expected_sha256);
        let scratch_file = PathBuf::from(
            request["file_path"]
                .as_str()
                .expect("sender request should include its private copy"),
        );
        assert!(!scratch_file.exists(), "private PDF copy should be removed");
        assert!(
            !scratch_file.parent().unwrap().exists(),
            "private PDF scratch directory should be removed"
        );

        stop_fake_telegram_api(shutdown, server).await;
    }
}

#[tokio::test]
async fn queued_zhihu_pdf_waits_for_profile_without_using_a_general_download_slot() {
    let download = Arc::new(Semaphore::new(2));
    let site = Semaphore::new(1);
    let first = acquire_download_permits(Arc::clone(&download), Some(&site))
        .await
        .unwrap();
    let waiting = acquire_download_permits(Arc::clone(&download), Some(&site));
    tokio::pin!(waiting);
    assert!(
        tokio_timeout(Duration::from_millis(20), &mut waiting)
            .await
            .is_err()
    );
    let unrelated = tokio_timeout(
        Duration::from_secs(1),
        acquire_download_permits(Arc::clone(&download), None),
    )
    .await
    .unwrap()
    .unwrap();
    drop(first);
    let _second = tokio_timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap();
    drop(unrelated);
}

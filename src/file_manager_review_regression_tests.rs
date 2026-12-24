#[test]
fn review78_secondary_nfo_attachment_references_move_with_their_owners() {
    let root = TemporaryRoot::new("review78-secondary-nfo-attachments");
    let film_dir = root.path().join("Film");
    let other_dir = root.path().join("Other");
    let destination = root.path().join("Organized");
    fs::create_dir_all(&film_dir).expect("Film source directory should create");
    fs::create_dir_all(&other_dir).expect("Other source directory should create");
    fs::create_dir_all(&destination).expect("destination directory should create");

    fs::write(film_dir.join("Film.mkv"), b"film media").expect("Film media should write");
    fs::write(film_dir.join("poster.jpg"), b"Film poster bytes").expect("Film poster should write");
    fs::write(film_dir.join("art.jpg"), b"Film secondary art bytes")
        .expect("Film secondary art should write");
    fs::write(
        film_dir.join("Film.nfo"),
        concat!(
            "<movie><title>Old Film title</title>",
            "<uniqueid type=\"bilibili\">BV1Film123</uniqueid>",
            "<tvd_attachment role=\"cover\">poster.jpg</tvd_attachment>",
            "<thumb>poster.jpg</thumb>",
            "<futureField owner=\"authoritative\">preserve auth field</futureField></movie>"
        ),
    )
    .expect("authoritative Film NFO should write");
    fs::write(
        film_dir.join("Film.extra.nfo"),
        concat!(
            "<movie><title>Secondary title stays</title>",
            "<uniqueid type=\"youtube\">abcdefghijk</uniqueid>",
            "<tvd_attachment role=\"cover\">art.jpg</tvd_attachment>",
            "<thumb>art.jpg</thumb>",
            "<futureField owner=\"secondary\">preserve secondary field</futureField></movie>"
        ),
    )
    .expect("secondary Film NFO should write");

    fs::write(other_dir.join("Other.mkv"), b"unrelated media")
        .expect("unrelated media should write");
    fs::write(other_dir.join("other-cover.jpg"), b"unrelated cover bytes")
        .expect("unrelated cover should write");
    let unrelated_nfo = concat!(
        "<movie><title>Other title</title>",
        "<uniqueid type=\"bilibili-cid\">cid9090</uniqueid>",
        "<tvd_attachment role=\"cover\">other-cover.jpg</tvd_attachment>",
        "<futureField>untouched other NFO</futureField></movie>"
    );
    fs::write(other_dir.join("Other.nfo"), unrelated_nfo).expect("unrelated NFO should write");

    fs::write(
        destination.join("poster.jpg"),
        b"pre-existing poster collision",
    )
    .expect("poster collision should write");
    fs::write(destination.join("art.jpg"), b"pre-existing art collision")
        .expect("art collision should write");
    let original_authoritative_nfo =
        fs::read_to_string(film_dir.join("Film.nfo")).expect("authoritative NFO should read");
    let original_secondary_nfo =
        fs::read_to_string(film_dir.join("Film.extra.nfo")).expect("secondary NFO should read");
    let original_other_cover =
        fs::read(other_dir.join("other-cover.jpg")).expect("unrelated cover should read");

    let manager = manager(&root);
    let snapshot = manager.scan(&[]).expect("source library should scan");
    let film = item_at(&snapshot, "Film/Film.mkv");
    assert_eq!(
        film.authoritative_nfo_path.as_deref(),
        Some("Film/Film.nfo")
    );
    for relative_path in ["Film/poster.jpg", "Film/art.jpg"] {
        assert!(film.attachments.iter().any(|attachment| {
            attachment.relative_path == relative_path && attachment.kind == "cover"
        }));
    }
    let other_before = item_at(&snapshot, "Other/Other.mkv");
    assert!(other_before.attachments.iter().any(|attachment| {
        attachment.relative_path == "Other/other-cover.jpg" && attachment.kind == "cover"
    }));
    let title_patch = MetadataPatch {
        item_id: film.id.clone(),
        title: Some("Confirmed Film title".to_string()),
        source_ids: Vec::new(),
        collection: None,
        fill_missing_only: false,
        organization_status: None,
    };
    let preview = manager
        .preview_with_hints_and_patches(
            std::slice::from_ref(&film.id),
            Some("Organized"),
            false,
            ConflictPolicy::KeepBoth,
            &[],
            &[title_patch],
        )
        .expect("all declared attachments should have a KeepBoth preview");
    let file_target = |source: &str| {
        preview.items[0]
            .files
            .iter()
            .find(|file| file.source_path == source)
            .unwrap_or_else(|| panic!("preview should include {source}"))
            .target_path
            .clone()
    };
    let media_target = file_target("Film/Film.mkv");
    let poster_target = file_target("Film/poster.jpg");
    let art_target = file_target("Film/art.jpg");
    let authoritative_target = file_target("Film/Film.nfo");
    let secondary_target = file_target("Film/Film.extra.nfo");
    assert_eq!(preview.items[0].outcome, MoveOutcome::Move);
    assert_ne!(poster_target, "Organized/poster.jpg");
    assert_ne!(art_target, "Organized/art.jpg");
    assert_ne!(media_target, "Organized/Film.mkv");
    assert!(preview.metadata_patches.iter().any(|patch| {
        patch.nfo_path == authoritative_target
            && patch
                .changes
                .iter()
                .any(|change| change.field == "title" && change.after == "Confirmed Film title")
    }));
    assert!(
        preview
            .metadata_patches
            .iter()
            .any(|patch| patch.nfo_path == secondary_target)
    );
    assert_eq!(
        fs::read_to_string(film_dir.join("Film.nfo")).unwrap(),
        original_authoritative_nfo,
        "preview must not write the requested metadata before confirmation"
    );
    assert_eq!(
        fs::read_to_string(film_dir.join("Film.extra.nfo")).unwrap(),
        original_secondary_nfo,
        "preview must not rewrite secondary NFO references before confirmation"
    );

    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("confirmed multi-NFO KeepBoth organization should complete");
    assert_eq!(result.status, BatchStatus::Complete);
    let authoritative = fs::read_to_string(root.path().join(&authoritative_target))
        .expect("moved authoritative NFO should read");
    let secondary = fs::read_to_string(root.path().join(&secondary_target))
        .expect("moved secondary NFO should read");
    let poster_filename = Path::new(&poster_target)
        .file_name()
        .and_then(OsStr::to_str)
        .expect("poster target filename should be UTF-8");
    let art_filename = Path::new(&art_target)
        .file_name()
        .and_then(OsStr::to_str)
        .expect("art target filename should be UTF-8");
    assert!(authoritative.contains(&format!(
        "<tvd_attachment role=\"cover\">{poster_filename}</tvd_attachment>"
    )));
    assert!(authoritative.contains(&format!("<thumb>{poster_filename}</thumb>")));
    assert!(authoritative.contains("<title>Confirmed Film title</title>"));
    assert!(authoritative.contains("<uniqueid type=\"bilibili\">BV1Film123</uniqueid>"));
    assert!(
        authoritative
            .contains("<futureField owner=\"authoritative\">preserve auth field</futureField>")
    );
    assert!(secondary.contains(&format!(
        "<tvd_attachment role=\"cover\">{art_filename}</tvd_attachment>"
    )));
    assert!(secondary.contains(&format!("<thumb>{art_filename}</thumb>")));
    assert!(secondary.contains("<title>Secondary title stays</title>"));
    assert!(secondary.contains("<uniqueid type=\"youtube\">abcdefghijk</uniqueid>"));
    assert!(
        secondary
            .contains("<futureField owner=\"secondary\">preserve secondary field</futureField>")
    );
    assert_eq!(
        fs::read_to_string(other_dir.join("Other.nfo")).unwrap(),
        unrelated_nfo,
        "moving Film must not rewrite a different media item's NFO"
    );
    assert_eq!(
        fs::read(other_dir.join("other-cover.jpg")).unwrap(),
        original_other_cover,
        "moving Film must not change a different media item's artwork"
    );

    let rescanned = manager.scan(&[]).expect("organized library should rescan");
    let moved_film = item_at(&rescanned, &media_target);
    assert_eq!(
        moved_film.authoritative_nfo_path.as_deref(),
        Some(authoritative_target.as_str())
    );
    for target in [&poster_target, &art_target] {
        assert!(
            moved_film.attachments.iter().any(|attachment| {
                attachment.relative_path == *target && attachment.kind == "cover"
            }),
            "rescan should resolve custom art {target} to Film"
        );
    }
    let moved_other = item_at(&rescanned, "Other/Other.mkv");
    assert!(moved_other.attachments.iter().any(|attachment| {
        attachment.relative_path == "Other/other-cover.jpg" && attachment.kind == "cover"
    }));
    assert_eq!(
        fs::read(root.path().join(&poster_target)).unwrap(),
        b"Film poster bytes"
    );
    assert_eq!(
        fs::read(root.path().join(&art_target)).unwrap(),
        b"Film secondary art bytes"
    );
}

#[cfg(target_os = "macos")]
struct Review78DirectoryCallbackRedirect {
    requested_directory: PathBuf,
    callback_directory: PathBuf,
    redirected_reads: std::sync::Mutex<Vec<PathBuf>>,
}

#[cfg(target_os = "macos")]
impl Review78DirectoryCallbackRedirect {
    fn new(requested_directory: PathBuf, callback_directory: PathBuf) -> Self {
        Self {
            requested_directory,
            callback_directory,
            redirected_reads: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn redirected_reads(&self) -> Vec<PathBuf> {
        self.redirected_reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(target_os = "macos")]
impl QueueFileProvider for Review78DirectoryCallbackRedirect {
    fn coordinate_read(
        &self,
        path: &Path,
        accessor: &mut dyn FnMut(&Path) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if path == self.requested_directory {
            self.redirected_reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(self.callback_directory.clone());
            accessor(&self.callback_directory)
        } else {
            accessor(path)
        }
    }

    fn coordinate_write(
        &self,
        path: &Path,
        accessor: &mut dyn FnMut(&Path) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        accessor(path)
    }

    fn coordinate_move(
        &self,
        source: &Path,
        destination: &Path,
        accessor: &mut dyn FnMut(&Path, &Path) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        accessor(source, destination)
    }
}

#[cfg(target_os = "macos")]
#[test]
fn review78_macos_unicode_directory_callback_alias_survives_scan_preview_execute() {
    use std::os::unix::fs::MetadataExt;

    let root = TemporaryRoot::new("review78-unicode-directory-alias");
    let source_dir = root.path().join("ヴ");
    let callback_alias = root.path().join("ウ\u{3099}");
    let destination = root.path().join("Organized");
    fs::create_dir_all(&source_dir).expect("NFC Japanese source directory should create");
    fs::create_dir_all(&destination).expect("destination should create");

    let media_path = source_dir.join("episode.mkv");
    let sidecar_path = source_dir.join("poster.jpg");
    let nfo_path = source_dir.join("episode.nfo");
    fs::write(&media_path, b"synthetic media bytes").expect("synthetic media should write");
    fs::write(&sidecar_path, b"synthetic sidecar bytes").expect("sidecar should write");
    fs::write(
        &nfo_path,
        concat!(
            "<movie><title>Original synthetic title</title>",
            "<uniqueid type=\"bilibili\">BV1Synthetic09</uniqueid>",
            "<tvd_attachment role=\"cover\">poster.jpg</tvd_attachment>",
            "<thumb>poster.jpg</thumb>",
            "<futureField>preserve this metadata</futureField></movie>"
        ),
    )
    .expect("synthetic NFO should write");
    let original_media = fs::read(&media_path).expect("source media should read");
    let original_sidecar = fs::read(&sidecar_path).expect("source sidecar should read");
    let original_inode = fs::metadata(&media_path)
        .expect("source media metadata should read")
        .ino();

    let provider = Arc::new(Review78DirectoryCallbackRedirect::new(
        source_dir.clone(),
        callback_alias.clone(),
    ));
    let manager = LibraryManager::open_with_provider(root.path(), provider.clone())
        .expect("manager should open with directory callback redirect");
    let snapshot = manager
        .scan(&[])
        .expect("NFD callback alias should resolve to the existing NFC directory");
    assert!(
        provider.redirected_reads().contains(&callback_alias),
        "scan must exercise the directory callback with the NFD spelling"
    );
    let item = item_at(&snapshot, "ヴ/episode.mkv");
    assert_eq!(item.authoritative_nfo_path.as_deref(), Some("ヴ/episode.nfo"));
    assert!(item.attachments.iter().any(|attachment| {
        attachment.relative_path == "ヴ/poster.jpg" && attachment.kind == "cover"
    }));

    let preview = manager
        .preview(
            std::slice::from_ref(&item.id),
            "Organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("directory alias item should preview");
    let target = |source: &str| {
        preview.items[0]
            .files
            .iter()
            .find(|file| file.source_path == source)
            .unwrap_or_else(|| panic!("preview should include {source}"))
            .target_path
            .clone()
    };
    let media_target = target("ヴ/episode.mkv");
    let sidecar_target = target("ヴ/poster.jpg");
    let nfo_target = target("ヴ/episode.nfo");
    assert_eq!(preview.items[0].outcome, MoveOutcome::Move);
    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("confirmed Unicode directory alias move should complete");
    assert_eq!(result.status, BatchStatus::Complete);

    let moved_media = root.path().join(&media_target);
    assert_eq!(fs::read(&moved_media).unwrap(), original_media);
    assert_eq!(fs::metadata(&moved_media).unwrap().ino(), original_inode);
    assert_eq!(fs::read(root.path().join(&sidecar_target)).unwrap(), original_sidecar);
    let sidecar_name = Path::new(&sidecar_target)
        .file_name()
        .and_then(OsStr::to_str)
        .expect("moved sidecar name should be UTF-8");
    let moved_nfo = fs::read_to_string(root.path().join(&nfo_target))
        .expect("moved NFO should read");
    assert!(moved_nfo.contains(&format!(
        "<tvd_attachment role=\"cover\">{sidecar_name}</tvd_attachment>"
    )));
    assert!(moved_nfo.contains(&format!("<thumb>{sidecar_name}</thumb>")));
    assert!(moved_nfo.contains("<title>Original synthetic title</title>"));
    assert!(moved_nfo.contains("<uniqueid type=\"bilibili\">BV1Synthetic09</uniqueid>"));
    assert!(moved_nfo.contains("<futureField>preserve this metadata</futureField>"));
    assert!(!source_dir.join("episode.mkv").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn review78_macos_unicode_directory_callback_redirect_to_other_directory_is_rejected() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    let root = TemporaryRoot::new("review78-unicode-directory-wrong-object");
    let source_dir = root.path().join("ヴ");
    let different_dir = root.path().join("別の場所");
    let destination = root.path().join("Organized");
    fs::create_dir_all(&source_dir).expect("source directory should create");
    fs::create_dir_all(&different_dir).expect("different callback directory should create");
    fs::create_dir_all(&destination).expect("destination should create");
    let source_media = source_dir.join("episode.mkv");
    let original_media = b"synthetic source media bytes";
    fs::write(&source_media, original_media).expect("source media should write");
    let original_hash = Sha256::digest(original_media);
    let original_inode = fs::metadata(&source_media)
        .expect("source media metadata should read")
        .ino();
    fs::write(different_dir.join("other.mkv"), b"different directory contents")
        .expect("different directory fixture should write");

    let provider = Arc::new(Review78DirectoryCallbackRedirect::new(
        source_dir.clone(),
        different_dir,
    ));
    let manager = LibraryManager::open_with_provider(root.path(), provider.clone())
        .expect("manager should open with redirected directory callback");
    let snapshot = manager
        .scan(&[])
        .expect("an unreadable directory should produce an incomplete snapshot");
    assert!(
        snapshot.warnings.iter().any(|warning| {
            warning.contains("directory unreadable at ヴ") && warning.contains("object")
        }),
        "the redirected directory object mismatch should be visible in scan warnings: {:?}",
        snapshot.warnings
    );
    assert_eq!(provider.redirected_reads().len(), 1);
    assert!(snapshot.items.iter().all(|item| {
        item.relative_path != "ヴ/episode.mkv" && item.relative_path != "ヴ/other.mkv"
    }));
    assert!(snapshot
        .items
        .iter()
        .any(|item| item.relative_path == "別の場所/other.mkv"));

    let item_ids = snapshot
        .items
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    let preview = manager
        .preview(&item_ids, "Organized", false, ConflictPolicy::KeepBoth)
        .expect("only items from directories scanned under their own paths should preview");
    assert!(preview.items.iter().all(|item| {
        item.source_path != "ヴ/episode.mkv" && item.source_path != "ヴ/other.mkv"
    }));
    assert!(!preview.items.is_empty());

    assert!(source_media.exists(), "original source path must remain present");
    assert_eq!(fs::read(&source_media).unwrap(), original_media);
    assert_eq!(Sha256::digest(fs::read(&source_media).unwrap()), original_hash);
    assert_eq!(fs::metadata(&source_media).unwrap().ino(), original_inode);
    assert!(!destination.join("episode.mkv").exists());
    assert!(!destination.join("other.mkv").exists());
}

#[test]
fn review78_generated_nfo_conflicts_are_planned_before_skip_or_keep_both() {
    let root = TemporaryRoot::new("review78-generated-nfo-destination-conflict");
    let film_dir = root.path().join("Film");
    let destination = root.path().join("Organized");
    fs::create_dir_all(&film_dir).expect("Film source directory should create");
    fs::create_dir_all(&destination).expect("destination directory should create");
    fs::write(film_dir.join("Film.mp4"), b"fixture media").expect("source media should write");
    fs::write(film_dir.join("cover.jpg"), b"fixture cover").expect("source cover should write");
    let foreign_nfo = concat!(
        "<movie><title>Unrelated orphan NFO</title>",
        "<uniqueid type=\"youtube\">orphan12345</uniqueid>",
        "<futureField>must remain untouched</futureField></movie>"
    );
    fs::write(destination.join("Film.nfo"), foreign_nfo)
        .expect("pre-existing orphan NFO should write");

    let manager = manager(&root);
    let snapshot = manager.scan(&[]).expect("source library should scan");
    let film = item_at(&snapshot, "Film/Film.mp4");
    let skip_preview = manager
        .preview(
            std::slice::from_ref(&film.id),
            "Organized",
            false,
            ConflictPolicy::Skip,
        )
        .expect("Skip preview should include synthesized NFO conflict checks");
    assert_eq!(skip_preview.items[0].outcome, MoveOutcome::Skip);
    let skip_result = manager
        .execute_preview(&skip_preview.id, &skip_preview.revision)
        .expect("Skip confirmation should record the conflict without moving files");
    assert_eq!(skip_result.status, BatchStatus::Failed);
    assert!(film_dir.join("Film.mp4").exists());
    assert!(film_dir.join("cover.jpg").exists());
    assert!(!destination.join("Film.mp4").exists());
    assert!(!destination.join("cover.jpg").exists());
    assert_eq!(
        fs::read_to_string(destination.join("Film.nfo")).unwrap(),
        foreign_nfo,
        "Skip must preserve the unrelated NFO byte-for-byte"
    );

    let keep_both = manager
        .preview(
            std::slice::from_ref(&film.id),
            "Organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("KeepBoth should plan a consistent media and synthesized-NFO target");
    assert_eq!(keep_both.items[0].outcome, MoveOutcome::Move);
    let media_target = keep_both.items[0].target_path.clone();
    let expected_nfo_target = Path::new(&media_target)
        .with_extension("nfo")
        .to_string_lossy()
        .into_owned();
    let patch_preview = keep_both
        .metadata_patches
        .iter()
        .find(|patch| patch.item_id == film.id)
        .expect("KeepBoth preview should include its synthesized-NFO patch");
    assert_eq!(patch_preview.nfo_path, expected_nfo_target);
    assert_ne!(patch_preview.nfo_path, "Organized/Film.nfo");
    assert_ne!(media_target, "Organized/Film.mp4");
    let cover_target = keep_both.items[0]
        .files
        .iter()
        .find(|file| file.source_path == "Film/cover.jpg")
        .expect("KeepBoth preview should include the declared legacy cover")
        .target_path
        .clone();
    assert!(!root.path().join(&media_target).exists());
    assert!(!root.path().join(&cover_target).exists());
    assert!(!root.path().join(&expected_nfo_target).exists());

    let result = manager
        .execute_preview(&keep_both.id, &keep_both.revision)
        .expect("confirmed KeepBoth move should publish the media, cover, and NFO together");
    assert_eq!(result.status, BatchStatus::Complete);
    assert!(!film_dir.join("Film.mp4").exists());
    assert!(!film_dir.join("cover.jpg").exists());
    assert_eq!(
        fs::read(root.path().join(&media_target)).unwrap(),
        b"fixture media"
    );
    assert_eq!(
        fs::read(root.path().join(&cover_target)).unwrap(),
        b"fixture cover"
    );
    assert_eq!(
        fs::read_to_string(destination.join("Film.nfo")).unwrap(),
        foreign_nfo,
        "generated metadata must never take over the pre-existing orphan NFO"
    );
    let generated_nfo = fs::read_to_string(root.path().join(&expected_nfo_target))
        .expect("generated NFO should be written at the previewed target");
    let media_filename = Path::new(&media_target)
        .file_name()
        .and_then(OsStr::to_str)
        .expect("media target filename should be UTF-8");
    let cover_filename = Path::new(&cover_target)
        .file_name()
        .and_then(OsStr::to_str)
        .expect("cover target filename should be UTF-8");
    assert!(generated_nfo.contains(&format!("<localfilename>{media_filename}</localfilename>")));
    assert!(generated_nfo.contains(&format!(
        "<tvd_attachment role=\"cover\">{cover_filename}</tvd_attachment>"
    )));

    let rescanned = manager.scan(&[]).expect("KeepBoth result should rescan");
    let moved = item_at(&rescanned, &media_target);
    assert_eq!(
        moved.authoritative_nfo_path.as_deref(),
        Some(expected_nfo_target.as_str())
    );
    assert!(
        !moved
            .source_ids
            .iter()
            .any(|id| id == "youtube:orphan12345")
    );
    assert!(moved.attachments.iter().any(|attachment| {
        attachment.relative_path == cover_target && attachment.kind == "cover"
    }));
    assert!(
        rescanned
            .items
            .iter()
            .all(|item| item.relative_path != "Organized/Film.mp4")
    );
}

#[test]
fn review78_empty_uniqueid_placeholders_receive_requested_source_ids() {
    let root = TemporaryRoot::new("review78-empty-uniqueid-placeholders");
    fs::write(root.path().join("clip.mkv"), b"fixture media").expect("media should write");
    let original_nfo = concat!(
        "<movie><title>Clip</title>",
        "<uniqueid type=\"bilibili\">BV1234567</uniqueid>",
        "<uniqueid type=\"bilibili-cid\"/>",
        "<uniqueid type=\"youtube\"> \t\n </uniqueid>",
        "<futureField>preserve placeholder context</futureField></movie>"
    );
    fs::write(root.path().join("clip.nfo"), original_nfo).expect("NFO should write");
    fs::set_permissions(
        root.path().join("clip.nfo"),
        fs::Permissions::from_mode(0o600),
    )
    .expect("NFO should be private");

    let manager = manager(&root);
    let snapshot = manager.scan(&[]).expect("library should scan");
    let clip = item_at(&snapshot, "clip.mkv");
    let patch = MetadataPatch {
        item_id: clip.id.clone(),
        title: None,
        source_ids: vec![
            "cid12345678".to_string(),
            "youtube:abcdefghijk".to_string(),
            "BV7654321".to_string(),
        ],
        collection: None,
        fill_missing_only: false,
        organization_status: None,
    };
    let preview = manager
        .preview_with_patches(&[], None, false, ConflictPolicy::Skip, &[patch])
        .expect("metadata-only source-ID preview should prepare");
    assert!(
        preview.items.is_empty(),
        "source-ID preview must not move media"
    );
    let patch_preview = preview
        .metadata_patches
        .iter()
        .find(|candidate| candidate.item_id == clip.id)
        .expect("preview should include the selected metadata patch");
    assert!(
        patch_preview
            .added_source_ids
            .contains(&"cid12345678".to_string())
    );
    assert!(
        patch_preview
            .added_source_ids
            .contains(&"youtube:abcdefghijk".to_string())
    );
    assert!(
        !patch_preview
            .added_source_ids
            .contains(&"BV7654321".to_string())
    );
    assert_eq!(
        fs::read_to_string(root.path().join("clip.nfo")).unwrap(),
        original_nfo,
        "preview must not rewrite empty placeholders before confirmation"
    );

    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("confirmed metadata patch should write the requested missing IDs");
    assert_eq!(result.status, BatchStatus::Complete);
    let updated_nfo =
        fs::read_to_string(root.path().join("clip.nfo")).expect("confirmed NFO should read");
    assert!(updated_nfo.contains("<uniqueid type=\"bilibili\">BV1234567</uniqueid>"));
    assert!(updated_nfo.contains("<uniqueid type=\"bilibili-cid\">cid12345678</uniqueid>"));
    assert!(updated_nfo.contains("<uniqueid type=\"youtube\">abcdefghijk</uniqueid>"));
    assert!(!updated_nfo.contains("BV7654321"));
    assert!(updated_nfo.contains("<futureField>preserve placeholder context</futureField>"));

    let rescanned = manager.scan(&[]).expect("patched source IDs should rescan");
    let updated = item_at(&rescanned, "clip.mkv");
    for source_id in ["BV1234567", "cid12345678", "youtube:abcdefghijk"] {
        assert!(updated.source_ids.iter().any(|found| found == source_id));
    }
    assert!(!updated.source_ids.iter().any(|found| found == "BV7654321"));
}

#[test]
fn review78_extra_nfo_thumb_ownership_survives_multi_primary_organization() {
    let root = TemporaryRoot::new("review78-extra-nfo-thumb-organization");
    let destination = root.path().join("Organized");
    fs::create_dir(&destination).expect("destination directory should create");
    fs::write(root.path().join("A.mkv"), b"A media").expect("A media should write");
    fs::write(root.path().join("B.mkv"), b"B media").expect("B media should write");
    fs::write(root.path().join("A-cover.jpg"), b"A cover").expect("A cover should write");
    fs::write(destination.join("A-cover.jpg"), b"existing cover")
        .expect("cover collision should write");
    fs::write(
        root.path().join("A.nfo"),
        concat!(
            "<movie><title>Old A title</title>",
            "<localfilename>A.mkv</localfilename>",
            "<uniqueid type=\"bilibili\">BV1A1234567</uniqueid>",
            "<futureField owner=\"authoritative\">preserve A</futureField></movie>"
        ),
    )
    .expect("A authoritative NFO should write");
    fs::write(
        root.path().join("A.extra.nfo"),
        concat!(
            "<movie><title>Secondary A title</title>",
            "<thumb>A-cover.jpg</thumb>",
            "<futureField owner=\"secondary\">preserve extra</futureField></movie>"
        ),
    )
    .expect("A secondary NFO should write");
    fs::write(
        root.path().join("B.nfo"),
        "<movie><title>B title</title><localfilename>B.mkv</localfilename></movie>",
    )
    .expect("B NFO should write");

    let manager = manager(&root);
    let snapshot = manager.scan(&[]).expect("source library should scan");
    let a = item_at(&snapshot, "A.mkv");
    let b = item_at(&snapshot, "B.mkv");
    assert_eq!(a.authoritative_nfo_path.as_deref(), Some("A.nfo"));
    for path in ["A.nfo", "A.extra.nfo"] {
        assert!(
            a.attachments
                .iter()
                .any(|attachment| { attachment.relative_path == path && attachment.kind == "nfo" })
        );
    }
    assert!(a.attachments.iter().any(|attachment| {
        attachment.relative_path == "A-cover.jpg" && attachment.kind == "cover"
    }));
    assert!(b.attachments.iter().all(|attachment| {
        attachment.relative_path != "A-cover.jpg" && attachment.relative_path != "A.extra.nfo"
    }));

    let patch = MetadataPatch {
        item_id: a.id.clone(),
        title: Some("Confirmed A title".to_string()),
        source_ids: Vec::new(),
        collection: None,
        fill_missing_only: false,
        organization_status: None,
    };
    let preview = manager
        .preview_with_hints_and_patches(
            &[a.id.clone(), b.id.clone()],
            Some("Organized"),
            false,
            ConflictPolicy::KeepBoth,
            &[],
            &[patch],
        )
        .expect("both primaries and A's attached files should be previewable");
    assert_eq!(preview.items.len(), 2);
    assert!(
        preview
            .items
            .iter()
            .all(|item| item.outcome == MoveOutcome::Move)
    );
    let target_for = |source_path: &str| {
        preview
            .items
            .iter()
            .flat_map(|item| item.files.iter())
            .find(|file| file.source_path == source_path)
            .unwrap_or_else(|| panic!("preview should include {source_path}"))
            .target_path
            .clone()
    };
    let a_media_target = target_for("A.mkv");
    let a_cover_target = target_for("A-cover.jpg");
    let a_authoritative_target = target_for("A.nfo");
    let a_extra_target = target_for("A.extra.nfo");
    let b_media_target = target_for("B.mkv");
    assert_ne!(a_media_target, "Organized/A.mkv");
    assert_ne!(a_cover_target, "Organized/A-cover.jpg");
    assert!(preview.metadata_patches.iter().any(|metadata_patch| {
        metadata_patch.nfo_path == a_authoritative_target
            && metadata_patch
                .changes
                .iter()
                .any(|change| change.field == "title" && change.after == "Confirmed A title")
    }));
    assert!(
        preview
            .metadata_patches
            .iter()
            .any(|metadata_patch| metadata_patch.nfo_path == a_extra_target)
    );

    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("confirmed multi-primary organization should complete");
    assert_eq!(result.status, BatchStatus::Complete);
    let authoritative = fs::read_to_string(root.path().join(&a_authoritative_target))
        .expect("moved authoritative NFO should read");
    let extra = fs::read_to_string(root.path().join(&a_extra_target))
        .expect("moved secondary NFO should read");
    let cover_filename = Path::new(&a_cover_target)
        .file_name()
        .and_then(OsStr::to_str)
        .expect("cover target basename should be UTF-8");
    let media_filename = Path::new(&a_media_target)
        .file_name()
        .and_then(OsStr::to_str)
        .expect("media target basename should be UTF-8");
    assert!(authoritative.contains("<title>Confirmed A title</title>"));
    assert!(authoritative.contains("<uniqueid type=\"bilibili\">BV1A1234567</uniqueid>"));
    assert!(authoritative.contains(&format!("<localfilename>{media_filename}</localfilename>")));
    assert!(
        authoritative.contains("<futureField owner=\"authoritative\">preserve A</futureField>")
    );
    assert!(
        !authoritative.contains("tvd_attachment") && !authoritative.contains("<thumb>"),
        "the authoritative NFO had no cover declaration and must not acquire one"
    );
    assert!(extra.contains(&format!("<thumb>{cover_filename}</thumb>")));
    assert!(extra.contains("<futureField owner=\"secondary\">preserve extra</futureField>"));

    let rescanned = manager
        .scan(&[])
        .expect("organized multiple-primary library should rescan");
    let moved_a = item_at(&rescanned, &a_media_target);
    assert_eq!(
        moved_a.authoritative_nfo_path.as_deref(),
        Some(a_authoritative_target.as_str())
    );
    for path in [&a_authoritative_target, &a_extra_target] {
        assert!(
            moved_a.attachments.iter().any(|attachment| {
                attachment.relative_path == *path && attachment.kind == "nfo"
            })
        );
    }
    assert!(moved_a.attachments.iter().any(|attachment| {
        attachment.relative_path == a_cover_target && attachment.kind == "cover"
    }));
    let moved_b = item_at(&rescanned, &b_media_target);
    assert!(moved_b.attachments.iter().all(|attachment| {
        attachment.relative_path != a_cover_target && attachment.relative_path != a_extra_target
    }));
}

#[test]
fn review78_conflicting_nfo_claims_stay_unattached_and_normalized_aliases_deduplicate() {
    let root = TemporaryRoot::new("review78-nfo-conflicting-claims");
    fs::write(root.path().join("A.mkv"), b"A media").expect("A media should write");
    fs::write(root.path().join("B.mkv"), b"B media").expect("B media should write");
    fs::write(root.path().join("same.ass"), b"shared ASS").expect("ASS sidecar should write");
    fs::write(root.path().join("shared.jpg"), b"shared cover").expect("shared cover should write");
    fs::write(
        root.path().join("A.nfo"),
        concat!(
            "<movie><tvd_attachment role=\"subtitle\">same.ass</tvd_attachment>",
            "<tvd_attachment role=\"cover\">shared.jpg</tvd_attachment></movie>"
        ),
    )
    .expect("A authoritative NFO should write");
    fs::write(
        root.path().join("A.extra.nfo"),
        "<movie><tvd_attachment role=\"danmaku\">same.ass</tvd_attachment></movie>",
    )
    .expect("A secondary NFO should write");
    fs::write(
        root.path().join("B.nfo"),
        "<movie><tvd_attachment role=\"cover\">shared.jpg</tvd_attachment></movie>",
    )
    .expect("B NFO should write");

    let manager = manager(&root);
    let snapshot = manager
        .scan(&[])
        .expect("conflicting declarations should scan safely");
    let a = item_at(&snapshot, "A.mkv");
    let b = item_at(&snapshot, "B.mkv");
    for path in ["A.nfo", "A.extra.nfo"] {
        assert!(
            a.attachments
                .iter()
                .any(|attachment| { attachment.relative_path == path && attachment.kind == "nfo" })
        );
    }
    assert!(
        b.attachments
            .iter()
            .any(|attachment| attachment.relative_path == "B.nfo" && attachment.kind == "nfo")
    );
    for item in [a, b] {
        assert!(item.attachments.iter().all(|attachment| {
            attachment.relative_path != "same.ass" && attachment.relative_path != "shared.jpg"
        }));
    }

    let semantics = TargetNameSemantics {
        normalization_insensitive: true,
        case_insensitive: false,
        hfs_ignorable: false,
    };
    let case_fold = |value: &str| Ok(value.to_string());
    let files = vec![
        round4_scanned_file("Media/A.mkv", 1),
        round4_scanned_file("Media/B.mkv", 2),
        round4_scanned_file("Media/A.nfo", 3),
        round4_scanned_file("Media/A.extra.nfo", 4),
        round4_scanned_file("Media/B.nfo", 5),
        round4_scanned_file("Media/same.ass", 6),
        round4_scanned_file("Media/shared.jpg", 7),
        round4_scanned_file("Media/Café.jpg", 8),
    ];
    let directory_semantics = round4_semantics_by_parent(&files, semantics);
    let mut sidecars = SidecarIndex::build_with_case_fold(
        &files,
        &BTreeSet::new(),
        &BTreeSet::new(),
        &directory_semantics,
        case_fold,
    )
    .expect("modeled filesystem semantics should build the sidecar index");
    let declarations = HashMap::from([
        (
            "Media/A.mkv".to_string(),
            vec![
                NfoAttachmentDeclaration {
                    role: "subtitle".to_string(),
                    filename: "same.ass".to_string(),
                },
                NfoAttachmentDeclaration {
                    role: "danmaku".to_string(),
                    filename: "same.ass".to_string(),
                },
                NfoAttachmentDeclaration {
                    role: "cover".to_string(),
                    filename: "shared.jpg".to_string(),
                },
                NfoAttachmentDeclaration {
                    role: "cover".to_string(),
                    filename: "Café.jpg".to_string(),
                },
                NfoAttachmentDeclaration {
                    role: "cover".to_string(),
                    filename: "Cafe\u{301}.jpg".to_string(),
                },
            ],
        ),
        (
            "Media/B.mkv".to_string(),
            vec![NfoAttachmentDeclaration {
                role: "cover".to_string(),
                filename: "shared.jpg".to_string(),
            }],
        ),
    ]);
    sidecars
        .add_declared_attachments_with_case_fold(
            &files,
            &declarations,
            &directory_semantics,
            case_fold,
        )
        .expect("same-owner aliases should deduplicate while ambiguous claims stay rejected");
    assert_eq!(
        sidecars.declared_role("Media/A.mkv", "Media/Café.jpg"),
        Some("cover")
    );
    assert_eq!(
        sidecars
            .attached_files(&files[0])
            .iter()
            .filter(|path| path.as_str() == "Media/Café.jpg")
            .count(),
        1,
        "normalization-equivalent same-role claims should attach the scanned spelling once"
    );
    for media in ["Media/A.mkv", "Media/B.mkv"] {
        assert_eq!(sidecars.declared_role(media, "Media/same.ass"), None);
        assert_eq!(sidecars.declared_role(media, "Media/shared.jpg"), None);
    }
}

#[test]
fn review78_nfo_declaration_deadline_preserves_prior_rows_and_recovers() {
    let root = TemporaryRoot::new("review78-nfo-declaration-deadline");
    fs::write(root.path().join("A.mkv"), b"A media").expect("A media should write");
    fs::write(root.path().join("B.mkv"), b"B media").expect("B media should write");
    let manager = manager(&root);
    let baseline = manager.scan(&[]).expect("baseline library should scan");
    let prior_a = item_at(&baseline, "A.mkv").clone();
    let prior_b = item_at(&baseline, "B.mkv").clone();

    fs::write(root.path().join("bonus.jpg"), b"declared bonus")
        .expect("declared bonus should write");
    fs::write(
        root.path().join("A.extra.nfo"),
        "<movie><thumb>bonus.jpg</thumb></movie>",
    )
    .expect("first NFO declaration source should write");
    fs::write(
        root.path().join("A.nfo"),
        "<movie><tvd_attachment role=\"cover\">../bad.jpg</tvd_attachment></movie>",
    )
    .expect("malformed second NFO declaration source should write");

    manager.expire_next_scan_during_nfo_declarations_after(1);
    let partial = manager
        .scan(&[])
        .expect("declaration deadline should return a safe partial snapshot");
    assert!(partial.warnings.iter().any(|warning| {
        warning.contains("120-second scan budget")
            && warning.contains("unvisited paths were not marked missing")
    }));
    assert!(
        partial
            .warnings
            .iter()
            .all(|warning| !warning.contains("invalid portable attachment declaration in A.nfo")),
        "the malformed second NFO should remain unread after the one-source cutoff"
    );
    let partial_a = item_at(&partial, "A.mkv");
    assert_eq!(partial_a.id, prior_a.id);
    assert_eq!(partial_a.presence, Presence::Unavailable);
    assert_eq!(partial_a.title, prior_a.title);
    assert_eq!(partial_a.attachments, prior_a.attachments);
    assert!(
        partial_a
            .attachments
            .iter()
            .all(|attachment| attachment.relative_path != "bonus.jpg")
    );
    let partial_b = item_at(&partial, "B.mkv");
    assert_eq!(partial_b.id, prior_b.id);
    assert_eq!(partial_b.presence, Presence::Unavailable);
    assert_eq!(partial_b.title, prior_b.title);

    manager.expire_next_scan_during_nfo_declarations_after(0);
    let zero_sources = manager
        .scan(&[])
        .expect("zero-source cutoff should also return a safe partial snapshot");
    assert!(zero_sources.warnings.iter().any(|warning| {
        warning.contains("120-second scan budget")
            && warning.contains("unvisited paths were not marked missing")
    }));
    assert!(
        zero_sources
            .warnings
            .iter()
            .all(|warning| !warning.contains("invalid portable attachment declaration in A.nfo"))
    );
    assert_eq!(
        item_at(&zero_sources, "A.mkv").presence,
        Presence::Unavailable
    );
    assert_eq!(
        item_at(&zero_sources, "B.mkv").presence,
        Presence::Unavailable
    );
    assert_eq!(item_at(&zero_sources, "A.mkv").id, prior_a.id);
    assert_eq!(item_at(&zero_sources, "B.mkv").id, prior_b.id);

    fs::write(
        root.path().join("A.nfo"),
        "<movie><title>Recovered A</title></movie>",
    )
    .expect("malformed NFO should be repaired before recovery scan");
    let recovered = manager
        .scan(&[])
        .expect("a complete rescan should recover the declared cover");
    let recovered_a = item_at(&recovered, "A.mkv");
    assert_eq!(recovered_a.id, prior_a.id);
    assert_eq!(recovered_a.presence, Presence::Present);
    assert_eq!(recovered_a.title, "Recovered A");
    assert!(recovered_a.attachments.iter().any(|attachment| {
        attachment.relative_path == "bonus.jpg" && attachment.kind == "cover"
    }));
    for path in ["A.nfo", "A.extra.nfo"] {
        assert!(
            recovered_a
                .attachments
                .iter()
                .any(|attachment| { attachment.relative_path == path && attachment.kind == "nfo" })
        );
    }
    assert_eq!(item_at(&recovered, "B.mkv").presence, Presence::Present);
    assert!(
        recovered
            .warnings
            .iter()
            .all(|warning| !warning.contains("120-second scan budget"))
    );
}

#[test]
fn review5629_max_component_names_add_missing_localfilename_for_ascii_and_unicode() {
    let root = TemporaryRoot::new("review5629-max-component-localfilename");
    let ascii_stem = "a".repeat(MAX_FILENAME_COMPONENT_BYTES - ".mkv".len());
    let unicode_stem = format!("{}ab", "界".repeat(83));
    assert_eq!(ascii_stem.len(), 251);
    assert_eq!(unicode_stem.len(), 251);

    let stems = [ascii_stem, unicode_stem];
    let mut media_names = Vec::new();
    for (index, stem) in stems.iter().enumerate() {
        let media_name = format!("{stem}.mkv");
        let nfo_name = format!("{stem}.nfo");
        assert_eq!(media_name.len(), MAX_FILENAME_COMPONENT_BYTES);
        assert_eq!(nfo_name.len(), MAX_FILENAME_COMPONENT_BYTES);
        fs::write(root.path().join(&media_name), format!("media-{index}"))
            .expect("maximum-length media fixture should write");
        fs::write(
            root.path().join(&nfo_name),
            format!(
                "<movie><title>Long fixture {index}</title><future>preserve {index}</future></movie>"
            ),
        )
        .expect("maximum-length NFO fixture should write without localfilename");
        media_names.push(media_name);
    }

    let manager = manager(&root);
    let snapshot = manager
        .scan(&[])
        .expect("maximum-length media and NFO names should scan");
    let selected_ids = media_names
        .iter()
        .map(|name| item_at(&snapshot, name).id.clone())
        .collect::<Vec<_>>();
    let preview = manager
        .preview(&selected_ids, "Moved", false, ConflictPolicy::KeepBoth)
        .expect("maximum-length NFO localfilename patch should preview");
    assert_eq!(preview.items.len(), 2);
    assert!(
        preview
            .items
            .iter()
            .all(|item| item.outcome == MoveOutcome::Move)
    );

    let persisted = manager
        .read_persisted_preview(&preview.id)
        .expect("prepared maximum-length NFO patches should persist");
    assert_eq!(persisted.patches.len(), 2);
    for media_name in &media_names {
        let nfo_target = format!(
            "Moved/{}",
            Path::new(media_name)
                .with_extension("nfo")
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
        );
        let expected_localfilename = format!("<localfilename>{media_name}</localfilename>");
        let prepared = persisted
            .patches
            .iter()
            .find(|patch| patch.target_path == nfo_target)
            .unwrap_or_else(|| panic!("preview should patch {nfo_target}"));
        let replacement =
            std::str::from_utf8(&prepared.replacement).expect("prepared NFO patch should be UTF-8");
        assert!(replacement.contains(&expected_localfilename));
        assert!(replacement.contains("<future>preserve "));
    }

    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("maximum-length media moves and NFO patches should complete");
    assert_eq!(result.status, BatchStatus::Complete);
    let rescanned = manager
        .scan(&[])
        .expect("maximum-length moved media should rescan");
    for media_name in &media_names {
        let media_target = format!("Moved/{media_name}");
        let nfo_target = format!(
            "Moved/{}",
            Path::new(media_name)
                .with_extension("nfo")
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
        );
        let item = item_at(&rescanned, &media_target);
        assert_eq!(
            item.authoritative_nfo_path.as_deref(),
            Some(nfo_target.as_str())
        );
        let nfo_contents = fs::read_to_string(root.path().join(&nfo_target))
            .expect("published maximum-length NFO should read");
        assert!(nfo_contents.contains(&format!("<localfilename>{media_name}</localfilename>")));
        assert!(nfo_contents.contains("<future>preserve "));
    }
}

struct FailLongNfoPublicationManifestWriteProvider {
    targets: Vec<(PathBuf, String)>,
    failed_after_publication: std::sync::atomic::AtomicBool,
}

impl QueueFileProvider for FailLongNfoPublicationManifestWriteProvider {
    fn coordinate_read(
        &self,
        path: &Path,
        accessor: &mut dyn FnMut(&Path) -> Result<()>,
    ) -> Result<()> {
        accessor(path)
    }

    fn coordinate_write(
        &self,
        path: &Path,
        accessor: &mut dyn FnMut(&Path) -> Result<()>,
    ) -> Result<()> {
        let is_batch_manifest = path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with(BATCH_PREFIX));
        let published = self.targets.iter().any(|(target_nfo, media_name)| {
            fs::read_to_string(target_nfo).is_ok_and(|contents| {
                contents.contains(&format!("<localfilename>{media_name}</localfilename>"))
            })
        });
        if is_batch_manifest
            && published
            && !self.failed_after_publication.swap(true, Ordering::SeqCst)
        {
            bail!("injected batch manifest failure after long NFO publication");
        }
        accessor(path)
    }

    fn coordinate_move(
        &self,
        source: &Path,
        destination: &Path,
        accessor: &mut dyn FnMut(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        accessor(source, destination)
    }
}

#[test]
fn review5629_max_component_nfo_checkpoint_recovers_with_identity_and_digest_guard() {
    let root = TemporaryRoot::new("review5629-max-component-nfo-recovery");
    let stem = "a".repeat(MAX_FILENAME_COMPONENT_BYTES - ".mkv".len());
    let media_name = format!("{stem}.mkv");
    let nfo_name = format!("{stem}.nfo");
    assert_eq!(media_name.len(), MAX_FILENAME_COMPONENT_BYTES);
    assert_eq!(nfo_name.len(), MAX_FILENAME_COMPONENT_BYTES);
    fs::write(
        root.path().join(&media_name),
        b"maximum-length media fixture",
    )
    .expect("maximum-length media should write");
    fs::write(
        root.path().join(&nfo_name),
        "<movie><title>Before</title><future>preserve</future></movie>",
    )
    .expect("maximum-length NFO without localfilename should write");

    let target_nfo = root.path().join("Moved").join(&nfo_name);
    let provider_impl = Arc::new(FailLongNfoPublicationManifestWriteProvider {
        targets: vec![(target_nfo.clone(), media_name.clone())],
        failed_after_publication: std::sync::atomic::AtomicBool::new(false),
    });
    let provider: Arc<dyn QueueFileProvider> = provider_impl.clone();
    let manager = LibraryManager::open_with_provider(root.path(), Arc::clone(&provider))
        .expect("library manager should open with the scoped fault provider");
    let snapshot = manager
        .scan(&[])
        .expect("maximum-length fixture should scan");
    let preview = manager
        .preview(
            &[item_at(&snapshot, &media_name).id.clone()],
            "Moved",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("maximum-length NFO move should preview");
    assert!(preview.items[0].files.iter().any(|file| {
        file.source_path == nfo_name && file.target_path == format!("Moved/{nfo_name}")
    }));

    assert!(
        manager
            .execute_preview(&preview.id, &preview.revision)
            .is_err(),
        "the scoped provider should interrupt after the long NFO replacement"
    );
    assert!(
        provider_impl
            .failed_after_publication
            .load(Ordering::SeqCst)
    );
    let target_relative = format!("Moved/{nfo_name}");
    let current_bytes = fs::read(&target_nfo).expect("published NFO should remain readable");
    assert!(
        String::from_utf8_lossy(&current_bytes)
            .contains(&format!("<localfilename>{media_name}</localfilename>"))
    );

    let batch_path = manager.batch_path(&preview.id);
    let batch_bytes = manager
        .read_private_file(&batch_path, MANIFEST_LIMIT)
        .expect("interrupted manifest should read")
        .expect("interrupted manifest should exist");
    let interrupted: BatchManifest =
        serde_json::from_slice(&batch_bytes).expect("interrupted manifest should decode");
    let patch = interrupted
        .patches
        .iter()
        .find(|patch| patch.target_path == target_relative)
        .expect("maximum-length NFO patch should remain journaled")
        .clone();
    let checkpoint = patch
        .replacement_checkpoint
        .as_ref()
        .expect("replacement identity checkpoint should be durable");
    assert_eq!(patch.state, ManifestPatchState::Pending);
    let stage_basename = Path::new(&checkpoint.staged_path)
        .file_name()
        .and_then(OsStr::to_str)
        .expect("journaled stage basename should be UTF-8");
    assert!(
        stage_basename.len() <= MAX_FILENAME_COMPONENT_BYTES,
        "journaled stage basename should be within the filesystem component limit"
    );
    let checkpoint_digest = checkpoint
        .after_identity
        .rsplit(':')
        .next()
        .expect("checkpoint identity should contain a digest");
    assert_eq!(checkpoint_digest, patch.after_sha256);
    assert_eq!(
        decode_identity_token(&checkpoint.after_identity)
            .unwrap()
            .size,
        patch.replacement.len() as u64
    );

    let moved_nfo = interrupted
        .files
        .iter()
        .find(|file| file.target_path == target_relative)
        .expect("moved NFO should remain in the batch file manifest")
        .clone();
    assert_eq!(moved_nfo.state, ManifestFileState::Moved);
    assert!(manifest_file_matches_nfo_source(
        &moved_nfo,
        patch
            .expected_identity
            .as_deref()
            .expect("original NFO identity should remain in the patch"),
        patch
            .expected_sha256
            .as_deref()
            .expect("original NFO digest should remain in the patch"),
    )
    .expect("move proof should link to the reviewed NFO"));
    let bound_target = manager
        .root
        .open_bound_file(&target_nfo)
        .expect("checkpointed target should bind")
        .expect("checkpointed NFO should exist");
    let (checkpoint_token, checkpointed_digest) = token_for_bound_file(&bound_target)
        .expect("checkpointed target identity and digest should read");
    assert_eq!(checkpoint_token, checkpoint.after_identity);
    assert_eq!(checkpointed_digest, patch.after_sha256);
    assert!(
        manager
            .nfo_checkpoint_matches_file(
                &patch,
                checkpoint,
                &target_nfo,
                &bound_target,
                &checkpoint_token,
                &checkpointed_digest,
            )
            .expect("checkpoint validation should run")
    );
    drop(bound_target);

    let retained_original = root.path().join("checkpointed-original");
    let approved_mode = fs::metadata(&target_nfo)
        .expect("checkpointed target metadata should read")
        .permissions()
        .mode()
        & 0o777;
    fs::rename(&target_nfo, &retained_original)
        .expect("approved checkpointed object should be retained for the guard check");
    fs::write(&target_nfo, &current_bytes).expect("same-content replacement object should write");
    fs::set_permissions(&target_nfo, fs::Permissions::from_mode(approved_mode))
        .expect("replacement should use the approved access mode");
    let replacement_file = manager
        .root
        .open_bound_file(&target_nfo)
        .expect("same-content replacement should bind")
        .expect("same-content replacement should exist");
    let (replacement_token, replacement_digest) = token_for_bound_file(&replacement_file)
        .expect("same-content replacement identity and digest should read");
    assert_eq!(replacement_digest, patch.after_sha256);
    assert_ne!(replacement_token, checkpoint.after_identity);
    assert!(
        manager
            .checkpointed_moved_nfo_identity(&moved_nfo, &interrupted.patches)
            .expect("replacement checkpoint should reject the new object")
            .is_none()
    );
    assert!(
        manager
            .validate_moved_file(&preview.id, &moved_nfo)
            .is_err()
    );
    drop(replacement_file);
    fs::remove_file(&target_nfo).expect("external replacement should be removed");
    fs::rename(&retained_original, &target_nfo)
        .expect("the exact approved checkpointed object should be restored");
    assert_eq!(
        manager
            .checkpointed_moved_nfo_identity(&moved_nfo, &interrupted.patches)
            .expect("restored checkpoint should verify"),
        Some(checkpoint.after_identity.clone())
    );

    release_nfo_preview_anchors_if_restart_proof_is_persistent(&manager, &preview);
    drop(manager);
    let reopened = LibraryManager::open_with_provider(root.path(), provider)
        .expect("library manager should reopen for checkpoint recovery");
    let result = reopened
        .execute_preview(&preview.id, &preview.revision)
        .expect("the journaled long-name NFO patch should recover and finish");
    assert_eq!(result.status, BatchStatus::Complete);
    let final_nfo = fs::read_to_string(&target_nfo).expect("recovered long-name NFO should read");
    assert!(final_nfo.contains(&format!("<localfilename>{media_name}</localfilename>")));
    assert!(final_nfo.contains("<future>preserve</future>"));
    let final_batch = reopened
        .read_private_file(&reopened.batch_path(&preview.id), MANIFEST_LIMIT)
        .expect("completed long-name manifest should read")
        .expect("completed long-name manifest should exist");
    let completed: BatchManifest =
        serde_json::from_slice(&final_batch).expect("completed manifest should decode");
    let completed_patch = completed
        .patches
        .iter()
        .find(|patch| patch.target_path == target_relative)
        .expect("completed NFO patch should remain recorded");
    let completed_file = completed
        .files
        .iter()
        .find(|file| file.target_path == target_relative)
        .expect("completed NFO move should remain recorded");
    let completed_checkpoint = completed_patch
        .replacement_checkpoint
        .as_ref()
        .expect("recovered checkpoint should remain durable");
    assert_eq!(completed_patch.state, ManifestPatchState::Applied);
    assert_eq!(
        completed_checkpoint.after_identity,
        checkpoint.after_identity
    );
    assert_eq!(completed_file.identity, checkpoint.after_identity);
}

#[test]
fn review5629_conflicting_cover_and_ass_claims_do_not_keep_inferred_owners() {
    let root = TemporaryRoot::new("review5629-conflicting-inferred-owners");
    fs::write(root.path().join("A.mkv"), b"A media").expect("A media should write");
    fs::write(root.path().join("B.mkv"), b"B media").expect("B media should write");
    let cover_bytes = b"contested A cover";
    let ass_bytes = b"contested A ASS";
    fs::write(root.path().join("A.cover.jpg"), cover_bytes)
        .expect("stem-matched cover should write");
    fs::write(root.path().join("A.ass"), ass_bytes).expect("stem-matched ASS should write");
    let a_nfo = concat!(
        "<movie><title>A title</title>",
        "<tvd_attachment role=\"cover\">A.cover.jpg</tvd_attachment>",
        "<tvd_attachment role=\"subtitle\">A.ass</tvd_attachment></movie>"
    );
    let a_secondary_nfo = "<movie><tvd_attachment role=\"danmaku\">A.ass</tvd_attachment></movie>";
    let b_nfo = concat!(
        "<movie><title>B title</title>",
        "<tvd_attachment role=\"cover\">A.cover.jpg</tvd_attachment>",
        "<tvd_attachment role=\"subtitle\">A.ass</tvd_attachment></movie>"
    );
    fs::write(root.path().join("A.nfo"), a_nfo).expect("A authoritative NFO should write");
    fs::write(root.path().join("A.extra.nfo"), a_secondary_nfo)
        .expect("A secondary role-conflict NFO should write");
    fs::write(root.path().join("B.nfo"), b_nfo).expect("B NFO should write");

    let manager = manager(&root);
    let snapshot = manager
        .scan(&[])
        .expect("conflicting NFO claims should scan");
    for media_path in ["A.mkv", "B.mkv"] {
        let item = item_at(&snapshot, media_path);
        assert!(item.attachments.iter().all(|attachment| {
            attachment.relative_path != "A.cover.jpg" && attachment.relative_path != "A.ass"
        }));
    }
    let a = item_at(&snapshot, "A.mkv");
    let preview = manager
        .preview(
            std::slice::from_ref(&a.id),
            "Organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("organizing A without contested sidecars should preview");
    assert_eq!(preview.items[0].outcome, MoveOutcome::Move);
    assert!(
        preview.items[0]
            .files
            .iter()
            .all(|file| { file.source_path != "A.cover.jpg" && file.source_path != "A.ass" })
    );
    assert!(
        preview.items[0]
            .files
            .iter()
            .any(|file| file.source_path == "A.mkv")
    );

    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("confirmed A organization should complete without contested files");
    assert_eq!(result.status, BatchStatus::Complete);
    assert!(!root.path().join("A.mkv").exists());
    assert!(root.path().join("Organized/A.mkv").exists());
    assert_eq!(
        fs::read(root.path().join("A.cover.jpg")).unwrap(),
        cover_bytes
    );
    assert_eq!(fs::read(root.path().join("A.ass")).unwrap(), ass_bytes);
    assert_eq!(
        fs::read_to_string(root.path().join("B.nfo")).unwrap(),
        b_nfo
    );
    assert!(root.path().join("B.mkv").exists());
}

#[test]
fn review5629_foreign_claim_does_not_preserve_a_stem_inferred_cover_owner() {
    let root = TemporaryRoot::new("review5629-foreign-claim-vs-inference");
    fs::write(root.path().join("A.mkv"), b"A media").expect("A media should write");
    fs::write(root.path().join("B.mkv"), b"B media").expect("B media should write");
    let cover_bytes = b"A cover claimed only by B";
    fs::write(root.path().join("A.cover.jpg"), cover_bytes)
        .expect("stem-matched cover should write");
    let b_nfo = "<movie><title>B title</title><tvd_attachment role=\"cover\">A.cover.jpg</tvd_attachment></movie>";
    fs::write(root.path().join("B.nfo"), b_nfo).expect("B NFO should write");

    let manager = manager(&root);
    let snapshot = manager
        .scan(&[])
        .expect("foreign explicit claim should scan");
    for media_path in ["A.mkv", "B.mkv"] {
        assert!(
            item_at(&snapshot, media_path)
                .attachments
                .iter()
                .all(|attachment| attachment.relative_path != "A.cover.jpg")
        );
    }
    let a = item_at(&snapshot, "A.mkv");
    let preview = manager
        .preview(
            std::slice::from_ref(&a.id),
            "Organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("organizing A without B's contested cover should preview");
    assert_eq!(preview.items[0].outcome, MoveOutcome::Move);
    assert!(
        preview.items[0]
            .files
            .iter()
            .all(|file| file.source_path != "A.cover.jpg")
    );
    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("confirmed A organization should leave B's claim target in place");
    assert_eq!(result.status, BatchStatus::Complete);
    assert_eq!(
        fs::read(root.path().join("A.cover.jpg")).unwrap(),
        cover_bytes
    );
    assert_eq!(
        fs::read_to_string(root.path().join("B.nfo")).unwrap(),
        b_nfo
    );
    assert!(root.path().join("B.mkv").exists());
}

#[test]
fn review3f9_keep_both_budgets_custom_cover_names_for_ascii_and_unicode() {
    let root = TemporaryRoot::new("review3f9-custom-cover-component-budget");
    let destination = root.path().join("Organized");
    fs::create_dir_all(&destination).expect("destination directory should create");

    let cases = [
        ("ascii", "a".repeat(251)),
        ("cjk", format!("{}xy", "界".repeat(83))),
        ("emoji", format!("{}abc", "😀".repeat(62))),
    ];
    for (label, cover_stem) in &cases {
        assert_eq!(
            cover_stem.len(),
            251,
            "{label} stem should approach the limit"
        );
        let source_directory = root.path().join("Source").join(label);
        fs::create_dir_all(&source_directory).expect("source directory should create");

        let media_filename = format!("{label}.mkv");
        let nfo_filename = format!("{label}.nfo");
        let cover_filename = format!("{cover_stem}.jpg");
        assert_eq!(cover_filename.len(), MAX_FILENAME_COMPONENT_BYTES);
        let media_bytes = format!("source media for {label}").into_bytes();
        let cover_bytes = format!("custom cover for {label}").into_bytes();
        let original_nfo = format!(
            "<movie><title>{label}</title><tvd_attachment role=\"cover\">{cover_filename}</tvd_attachment><thumb>{cover_filename}</thumb></movie>"
        );

        fs::write(source_directory.join(&media_filename), &media_bytes)
            .expect("source media should write");
        fs::write(source_directory.join(&nfo_filename), &original_nfo)
            .expect("source NFO should write");
        fs::write(source_directory.join(&cover_filename), &cover_bytes)
            .expect("maximum-length custom cover should write");
        fs::write(
            destination.join(&media_filename),
            format!("existing target media for {label}"),
        )
        .expect("media-only target conflict should write");
        assert!(
            !destination.join(&cover_filename).exists(),
            "the destination must not contain a cover-name conflict"
        );
    }

    let manager = manager(&root);
    for (label, cover_stem) in &cases {
        let media_filename = format!("{label}.mkv");
        let nfo_filename = format!("{label}.nfo");
        let cover_filename = format!("{cover_stem}.jpg");
        let media_source = format!("Source/{label}/{media_filename}");
        let nfo_source = format!("Source/{label}/{nfo_filename}");
        let cover_source = format!("Source/{label}/{cover_filename}");
        let old_target_bytes = format!("existing target media for {label}").into_bytes();
        let media_bytes = format!("source media for {label}").into_bytes();
        let cover_bytes = format!("custom cover for {label}").into_bytes();
        let original_nfo = format!(
            "<movie><title>{label}</title><tvd_attachment role=\"cover\">{cover_filename}</tvd_attachment><thumb>{cover_filename}</thumb></movie>"
        );

        let snapshot = manager.scan(&[]).expect("source library should scan");
        let item = item_at(&snapshot, &media_source);
        assert!(item.attachments.iter().any(|attachment| {
            attachment.relative_path == cover_source && attachment.kind == "cover"
        }));

        let preview = manager
            .preview(
                std::slice::from_ref(&item.id),
                "Organized",
                false,
                ConflictPolicy::KeepBoth,
            )
            .expect("KeepBoth should fit a declared near-limit custom cover");
        assert_eq!(preview.items.len(), 1);
        assert_eq!(preview.items[0].outcome, MoveOutcome::Move);
        let target_for = |source: &str| {
            preview.items[0]
                .files
                .iter()
                .find(|file| file.source_path == source)
                .unwrap_or_else(|| panic!("preview should include {source}"))
                .target_path
                .clone()
        };
        let media_target = target_for(&media_source);
        let nfo_target = target_for(&nfo_source);
        let cover_target = target_for(&cover_source);
        assert_eq!(media_target, format!("Organized/{label} (2).mkv"));
        assert!(
            preview
                .metadata_patches
                .iter()
                .any(|patch| { patch.nfo_path == nfo_target })
        );
        let cover_target_filename = Path::new(&cover_target)
            .file_name()
            .and_then(OsStr::to_str)
            .expect("rewritten cover target should remain valid UTF-8");
        assert!(cover_target_filename.ends_with(" (2).jpg"));
        assert!(cover_target_filename.len() <= MAX_FILENAME_COMPONENT_BYTES);
        assert!(
            !destination.join(cover_target_filename).exists(),
            "only the media target should conflict before confirmation"
        );
        assert_eq!(
            fs::read_to_string(root.path().join(&nfo_source)).unwrap(),
            original_nfo,
            "preview must not rewrite the NFO before confirmation"
        );

        let result = manager
            .execute_preview(&preview.id, &preview.revision)
            .expect("confirmed custom-cover KeepBoth organization should complete");
        assert_eq!(result.status, BatchStatus::Complete);
        assert_eq!(
            fs::read(root.path().join(&media_target)).unwrap(),
            media_bytes
        );
        assert_eq!(
            fs::read(root.path().join(&cover_target)).unwrap(),
            cover_bytes
        );
        assert_eq!(
            fs::read(destination.join(&media_filename)).unwrap(),
            old_target_bytes,
            "KeepBoth must leave the pre-existing target media unchanged"
        );

        let rewritten_nfo =
            fs::read_to_string(root.path().join(&nfo_target)).expect("published NFO should read");
        assert!(rewritten_nfo.contains(&format!(
            "<tvd_attachment role=\"cover\">{cover_target_filename}</tvd_attachment>"
        )));
        assert!(rewritten_nfo.contains(&format!("<thumb>{cover_target_filename}</thumb>")));

        let rescanned = manager.scan(&[]).expect("KeepBoth result should rescan");
        let moved = item_at(&rescanned, &media_target);
        assert_eq!(
            moved.authoritative_nfo_path.as_deref(),
            Some(nfo_target.as_str())
        );
        assert!(moved.attachments.iter().any(|attachment| {
            attachment.relative_path == cover_target && attachment.kind == "cover"
        }));
    }
}

#[test]
fn review3f9_keep_both_disambiguates_custom_covers_with_trimmed_tails() {
    let root = TemporaryRoot::new("review3f9-custom-cover-trimmed-tail-disambiguation");
    let destination = root.path().join("Organized");
    fs::create_dir_all(&destination).expect("destination directory should create");
    let source_directory = root.path().join("Source");
    fs::create_dir_all(&source_directory).expect("source directory should create");

    let shared_prefix = "p".repeat(247);
    let cover_a_stem = format!("{shared_prefix}a");
    let cover_b_stem = format!("{shared_prefix}b");
    assert_eq!(cover_a_stem.len(), 248);
    assert_eq!(cover_b_stem.len(), 248);
    let cover_a_filename = format!("{cover_a_stem}.jpg");
    let cover_b_filename = format!("{cover_b_stem}.jpg");
    let media_bytes = b"source media";
    let cover_a_bytes = b"first custom cover";
    let cover_b_bytes = b"second custom cover";
    let original_nfo = format!(
        "<movie><title>Film</title><tvd_attachment role=\"cover\">{cover_a_filename}</tvd_attachment><tvd_attachment role=\"cover\">{cover_b_filename}</tvd_attachment><thumb>{cover_a_filename}</thumb><thumb>{cover_b_filename}</thumb></movie>"
    );

    fs::write(source_directory.join("Film.mkv"), media_bytes).expect("source media should write");
    fs::write(source_directory.join("Film.nfo"), &original_nfo)
        .expect("NFO with both custom cover references should write");
    fs::write(source_directory.join(&cover_a_filename), cover_a_bytes)
        .expect("first custom cover should write");
    fs::write(source_directory.join(&cover_b_filename), cover_b_bytes)
        .expect("second custom cover should write");
    fs::write(destination.join("Film.mkv"), b"existing target media")
        .expect("media-only target conflict should write");

    let manager = manager(&root);
    let snapshot = manager.scan(&[]).expect("source library should scan");
    let film = item_at(&snapshot, "Source/Film.mkv");
    for filename in [&cover_a_filename, &cover_b_filename] {
        let source = format!("Source/{filename}");
        assert!(film.attachments.iter().any(|attachment| {
            attachment.relative_path == source && attachment.kind == "cover"
        }));
    }

    let preview = manager
        .preview(
            std::slice::from_ref(&film.id),
            "Organized",
            false,
            ConflictPolicy::KeepBoth,
        )
        .expect("KeepBoth should preserve both near-limit declared covers");
    assert_eq!(preview.items.len(), 1);
    assert_eq!(preview.items[0].outcome, MoveOutcome::Move);
    let target_for = |source: &str| {
        preview.items[0]
            .files
            .iter()
            .find(|file| file.source_path == source)
            .unwrap_or_else(|| panic!("preview should include {source}"))
            .target_path
            .clone()
    };
    let media_target = target_for("Source/Film.mkv");
    let nfo_target = target_for("Source/Film.nfo");
    let cover_a_target = target_for(&format!("Source/{cover_a_filename}"));
    let cover_b_target = target_for(&format!("Source/{cover_b_filename}"));
    assert_eq!(media_target, "Organized/Film (2).mkv");
    assert_ne!(
        cover_a_target, cover_b_target,
        "names differing only in the truncated tail need stable discriminators"
    );
    for target in [&cover_a_target, &cover_b_target] {
        let filename = Path::new(target)
            .file_name()
            .and_then(OsStr::to_str)
            .expect("custom cover target should remain valid UTF-8");
        assert!(filename.len() <= MAX_FILENAME_COMPONENT_BYTES);
        assert!(filename.ends_with(" (2).jpg"));
    }
    assert!(
        preview
            .metadata_patches
            .iter()
            .any(|patch| patch.nfo_path == nfo_target)
    );
    assert_eq!(
        fs::read_to_string(source_directory.join("Film.nfo")).unwrap(),
        original_nfo,
        "preview must not rewrite either reference before confirmation"
    );
    assert_eq!(
        fs::read(destination.join("Film.mkv")).unwrap(),
        b"existing target media"
    );

    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("confirmed custom-cover KeepBoth organization should complete");
    assert_eq!(result.status, BatchStatus::Complete);
    assert_eq!(
        fs::read(root.path().join(&media_target)).unwrap(),
        media_bytes
    );
    assert_eq!(
        fs::read(root.path().join(&cover_a_target)).unwrap(),
        cover_a_bytes,
        "first cover must retain its own bytes"
    );
    assert_eq!(
        fs::read(root.path().join(&cover_b_target)).unwrap(),
        cover_b_bytes,
        "second cover must retain its own bytes"
    );
    assert_eq!(
        fs::read(destination.join("Film.mkv")).unwrap(),
        b"existing target media",
        "KeepBoth must leave the pre-existing target media unchanged"
    );

    let nfo = fs::read_to_string(root.path().join(&nfo_target)).unwrap();
    for target in [&cover_a_target, &cover_b_target] {
        let filename = Path::new(target)
            .file_name()
            .and_then(OsStr::to_str)
            .expect("published cover filename should remain UTF-8");
        assert!(nfo.contains(&format!(
            "<tvd_attachment role=\"cover\">{filename}</tvd_attachment>"
        )));
        assert!(nfo.contains(&format!("<thumb>{filename}</thumb>")));
    }

    let rescanned = manager.scan(&[]).expect("KeepBoth result should rescan");
    let moved = item_at(&rescanned, &media_target);
    assert_eq!(
        moved.authoritative_nfo_path.as_deref(),
        Some(nfo_target.as_str())
    );
    for target in [&cover_a_target, &cover_b_target] {
        assert!(moved.attachments.iter().any(|attachment| {
            attachment.relative_path == *target && attachment.kind == "cover"
        }));
    }
}

#[test]
fn legacy_digest_bound_media_can_finish_a_pending_nfo_patch() {
    for edit_media in [false, true] {
        let root = TemporaryRoot::new("legacy-nfo-patch-media-digest");
        let media = root.path().join("clip.mp4");
        let nfo = root.path().join("clip.nfo");
        let original_nfo = "<movie><title>Old title</title></movie>";
        fs::write(&media, b"stable-media").expect("media fixture should write");
        fs::write(&nfo, original_nfo).expect("NFO fixture should write");

        let manager = manager(&root);
        let snapshot = manager.scan(&[]).expect("source media should scan");
        let patch = MetadataPatch {
            item_id: item_at(&snapshot, "clip.mp4").id.clone(),
            title: Some("Approved title".to_string()),
            source_ids: Vec::new(),
            collection: None,
            fill_missing_only: false,
            organization_status: None,
        };
        let preview = manager
            .preview_with_hints_and_patches(&[], None, false, ConflictPolicy::Skip, &[], &[patch])
            .expect("metadata-only preview should build");
        let mut persisted = manager
            .read_persisted_preview(&preview.id)
            .expect("persisted preview should load");
        assert_eq!(persisted.patches.len(), 1);

        let legacy_media_token = manager
            .read_file_with_token_and_handle(&media, None)
            .expect("legacy media proof should capture")
            .expect("media should remain present")
            .token;
        persisted.patches[0].media_identity = legacy_media_token;
        manager
            .write_private_file(
                &manager.preview_path(&preview.id),
                &serde_json::to_vec(&persisted).expect("legacy preview should encode"),
            )
            .expect("legacy preview should persist");
        if edit_media {
            fs::write(&media, b"edited-media").expect("same-size media edit should write");
        }

        let result = manager
            .execute_preview(&preview.id, &preview.revision)
            .expect("legacy confirmation should return a batch result");
        let actual_nfo = fs::read_to_string(&nfo).expect("NFO should remain readable");
        if edit_media {
            assert_eq!(result.status, BatchStatus::Failed);
            assert_eq!(actual_nfo, original_nfo);
        } else {
            assert_eq!(result.status, BatchStatus::Complete);
            assert!(actual_nfo.contains("<title>Approved title</title>"));
        }
    }
}

#[test]
fn reviewed_nfo_edit_prevents_its_rename_and_the_primary_move() {
    for secondary in [false, true] {
        let root = TemporaryRoot::new("reviewed-nfo-digest-before-move");
        let media_path = "clip.mp4";
        let authoritative_path = "clip.nfo";
        let edited_path = if secondary {
            "clip.extra.nfo"
        } else {
            authoritative_path
        };
        fs::write(root.path().join(media_path), b"media fixture")
            .expect("media fixture should write");
        let original_nfo = "<movie><title>Original</title></movie>";
        fs::write(root.path().join(authoritative_path), original_nfo)
            .expect("authoritative NFO should write");
        if secondary {
            fs::write(root.path().join(edited_path), original_nfo)
                .expect("secondary NFO should write");
        }

        let manager = manager(&root);
        let snapshot = manager.scan(&[]).expect("source media should scan");
        let item = item_at(&snapshot, media_path);
        assert_eq!(item.authoritative_nfo_path.as_deref(), Some(authoritative_path));
        let preview = manager
            .preview(
                std::slice::from_ref(&item.id),
                "Moved",
                false,
                ConflictPolicy::Skip,
            )
            .expect("the move should be previewable");
        let edited_nfo = preview.items[0]
            .files
            .iter()
            .find(|file| file.source_path == edited_path)
            .expect("the edited NFO should be in the move plan");
        assert_eq!(
            decode_identity_token(&edited_nfo.identity)
                .expect("NFO move proof should decode")
                .digest
                .as_deref(),
            Some(sha256_bytes(original_nfo.as_bytes()).as_str())
        );
        if secondary {
            let persisted = manager
                .read_persisted_preview(&preview.id)
                .expect("persisted preview should load");
            assert!(
                persisted
                    .patches
                    .iter()
                    .all(|patch| patch.target_path != edited_nfo.target_path),
                "the unchanged secondary NFO should have no replacement patch"
            );
        }

        let edited_nfo_bytes = "<movie><title>Replaced</title></movie>";
        assert_eq!(original_nfo.len(), edited_nfo_bytes.len());
        fs::write(root.path().join(edited_path), edited_nfo_bytes)
            .expect("same-size NFO edit should write after preview");
        let result = manager
            .execute_preview(&preview.id, &preview.revision)
            .expect("stale NFO confirmation should return a batch result");
        assert_eq!(result.status, BatchStatus::Failed);
        assert_eq!(
            fs::read_to_string(root.path().join(edited_path)).expect("edited NFO should stay in place"),
            edited_nfo_bytes
        );
        assert_eq!(
            fs::read(root.path().join(media_path)).expect("primary should stay in place"),
            b"media fixture"
        );
        assert!(!root.path().join(&edited_nfo.target_path).exists());
        assert!(!root.path().join(&preview.items[0].target_path).exists());
    }
}

#[test]
fn pending_nfo_patch_stays_pending_when_a_moved_media_digest_no_longer_matches() {
    let root = TemporaryRoot::new("moved-media-change-before-nfo-retry");
    let source_media = root.path().join("clip.mp4");
    let target_media = root.path().join("Moved/clip.mp4");
    let target_nfo = root.path().join("Moved/clip.nfo");
    let original_nfo = "<movie><title>Original</title></movie>";
    fs::write(&source_media, b"stable-media").expect("media fixture should write");
    fs::write(root.path().join("clip.nfo"), original_nfo).expect("NFO fixture should write");

    let provider = Arc::new(FailOneMediaReadProvider::new(target_media.clone()));
    let manager = LibraryManager::open_with_provider(root.path(), provider.clone())
        .expect("fixture library should open");
    let snapshot = manager.scan(&[]).expect("source media should scan");
    let preview = manager
        .preview(
            std::slice::from_ref(&item_at(&snapshot, "clip.mp4").id),
            "Moved",
            false,
            ConflictPolicy::Skip,
        )
        .expect("move with a pending NFO update should preview");

    provider.fail_next_media_read();
    let interrupted = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("interrupted move should retain a retryable result");
    assert_eq!(interrupted.status, BatchStatus::Partial);
    assert!(interrupted.retryable_access_error);
    assert!(!source_media.exists());
    assert_eq!(fs::read(&target_media).unwrap(), b"stable-media");
    assert_eq!(fs::read_to_string(&target_nfo).unwrap(), original_nfo);

    fs::write(&target_media, b"edited-media").expect("same-size target edit should write");
    let retry = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("retry should detect the changed media contents");
    assert_eq!(retry.status, BatchStatus::Partial);
    assert!(!retry.items[0].metadata_patched);
    assert_eq!(fs::read(&target_media).unwrap(), b"edited-media");
    assert_eq!(fs::read_to_string(&target_nfo).unwrap(), original_nfo);
    let manifest_bytes = manager
        .read_private_file(&manager.batch_path(&preview.id), MANIFEST_LIMIT)
        .expect("batch result should remain readable")
        .expect("partial manifest should remain persisted");
    let saved: BatchManifest =
        serde_json::from_slice(&manifest_bytes).expect("batch result should decode");
    assert_eq!(saved.patches[0].state, ManifestPatchState::Pending);
}

#[test]
fn nfo_patch_rechecks_a_moved_media_file_edited_during_a_later_move() {
    struct EditEarlierTargetProvider {
        trigger_source: PathBuf,
        earlier_target: PathBuf,
    }

    impl QueueFileProvider for EditEarlierTargetProvider {
        fn coordinate_read(
            &self,
            path: &Path,
            accessor: &mut dyn FnMut(&Path) -> Result<()>,
        ) -> Result<()> {
            accessor(path)
        }

        fn coordinate_write(
            &self,
            path: &Path,
            accessor: &mut dyn FnMut(&Path) -> Result<()>,
        ) -> Result<()> {
            accessor(path)
        }

        fn coordinate_move(
            &self,
            source: &Path,
            target: &Path,
            accessor: &mut dyn FnMut(&Path, &Path) -> Result<()>,
        ) -> Result<()> {
            if source == self.trigger_source {
                fs::write(&self.earlier_target, b"edited-media")
                    .expect("the earlier target should still be the moved media object");
            }
            accessor(source, target)
        }
    }

    let root = TemporaryRoot::new("moved-media-change-before-nfo-first-attempt");
    let first_target = root.path().join("Moved/first.mp4");
    let first_nfo = root.path().join("Moved/first.nfo");
    let original_nfo = "<movie><title>Original</title></movie>";
    let second_source = root.path().join("second.mp4");
    fs::write(root.path().join("first.mp4"), b"stable-media").expect("first media should write");
    fs::write(root.path().join("first.nfo"), original_nfo).expect("NFO fixture should write");
    fs::write(&second_source, b"second-media").expect("second media should write");

    let manager = LibraryManager::open_with_provider(
        root.path(),
        Arc::new(EditEarlierTargetProvider {
            trigger_source: second_source,
            earlier_target: first_target.clone(),
        }),
    )
    .expect("fixture library should open");
    let snapshot = manager.scan(&[]).expect("source media should scan");
    let preview = manager
        .preview(
            &[
                item_at(&snapshot, "first.mp4").id.clone(),
                item_at(&snapshot, "second.mp4").id.clone(),
            ],
            "Moved",
            false,
            ConflictPolicy::Skip,
        )
        .expect("both moves should preview");
    let result = manager
        .execute_preview(&preview.id, &preview.revision)
        .expect("a later edit should prevent only the stale patch");
    assert_eq!(result.status, BatchStatus::Partial);
    assert!(!result.items[0].metadata_patched);
    assert_eq!(fs::read(&first_target).unwrap(), b"edited-media");
    assert_eq!(fs::read_to_string(&first_nfo).unwrap(), original_nfo);
    assert_eq!(
        fs::read(root.path().join("Moved/second.mp4")).unwrap(),
        b"second-media"
    );
}

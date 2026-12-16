//! Guarded qBittorrent payload relocation planning and confirmation.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rustix::fs::{Access, AtFlags, CWD, accessat, statvfs};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::torrent_types::{RemoteTorrentFile, TorrentBackend, TorrentRemoteSnapshot};

const READBACK_WINDOW: Duration = Duration::from_secs(12);
const READBACK_DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    device: u64,
    inode: u64,
}

impl From<&Metadata> for Identity {
    fn from(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelocationPlan {
    hash: String,
    name: String,
    source: PathBuf,
    source_save: PathBuf,
    destination: PathBuf,
    target_content: PathBuf,
    was_active: bool,
    files: Vec<RemoteTorrentFile>,
    file_identities: Vec<Identity>,
    destination_identity: Identity,
    source_identity: Identity,
}

#[derive(Clone, Debug)]
pub enum RelocationOutcome {
    Applied(TorrentRemoteSnapshot),
    Pending(TorrentRemoteSnapshot),
    OutcomeUnknown(String),
}

#[derive(Clone, Debug)]
pub enum RelocationObservation {
    Applied(Box<TorrentRemoteSnapshot>),
    Missing,
    Unresolved,
}

impl RelocationPlan {
    /// Bind the reviewed source payload and destination directory to their filesystem objects.
    pub fn preview(snapshot: &TorrentRemoteSnapshot, requested_destination: &Path) -> Result<Self> {
        let was_active = seeding_activity(&snapshot.state)
            .context("Torrent state is unavailable for moving.")?;
        ensure!(
            snapshot.is_complete() && snapshot.files.iter().all(|file| file.progress >= 1.0),
            "This torrent must finish downloading before it can move."
        );
        let first = snapshot
            .files
            .first()
            .context("Torrent file inventory is empty.")?;
        validate_relative(&first.relative_path)?;
        let content_name = first
            .relative_path
            .iter()
            .next()
            .context("Torrent content name is unavailable.")?;

        ensure!(
            requested_destination.is_absolute(),
            "Destination must be an absolute path."
        );
        let destination = requested_destination
            .canonicalize()
            .context("Destination must be an existing, accessible directory.")?;
        let destination_meta = fs::metadata(&destination)?;
        ensure!(
            destination_meta.is_dir(),
            "Destination must be a directory."
        );
        let destination_identity = Identity::from(&destination_meta);
        check_directory_access(&destination)?;

        let source_save = snapshot
            .save_path
            .canonicalize()
            .context("Torrent save path is unavailable.")?;
        let source = snapshot
            .content_path
            .as_ref()
            .context("qBittorrent did not report a content path.")?
            .canonicalize()
            .context("Torrent content is unavailable on this Mac.")?;
        ensure!(
            source == source_save.join(content_name),
            "Torrent uses a flat, temporary, or redirected content layout."
        );
        let source_meta = fs::symlink_metadata(&source)?;
        ensure!(
            source_meta.is_dir() || (source_meta.is_file() && snapshot.files.len() == 1),
            "Torrent content does not match its file inventory."
        );
        let target_content = destination.join(content_name);
        ensure!(
            source_save != destination
                && !source.starts_with(&target_content)
                && !target_content.starts_with(&source),
            "Source and destination payload paths overlap."
        );
        ensure!(
            path_is_absent(&target_content)?,
            "Destination already contains {}.",
            target_content.display()
        );

        let mut file_identities = Vec::with_capacity(snapshot.files.len());
        check_directory_access(&source_save)?;
        let mut source_directories = HashSet::from([Path::new("")]);
        let mut copy_bytes = 0_u64;
        for file in &snapshot.files {
            validate_relative(&file.relative_path)?;
            ensure!(
                file.relative_path.starts_with(content_name),
                "Torrent files do not share the reported content root."
            );
            let path = source_save.join(&file.relative_path);
            let identity = payload_identity(&path, file.size)?;
            if identity.device != destination_identity.device {
                copy_bytes = copy_bytes.saturating_add(file.size);
            }
            file_identities.push(identity);
            let parent = file
                .relative_path
                .parent()
                .context("Torrent file has no parent path.")?;
            if source_directories.insert(parent) {
                check_directory_access(&source_save.join(parent))?;
            }
        }
        if copy_bytes != 0 {
            let stats = statvfs(&destination)
                .context("Could not check free space on the destination volume.")?;
            let block_size = if stats.f_frsize == 0 {
                stats.f_bsize
            } else {
                stats.f_frsize
            };
            ensure!(
                stats.f_bavail.saturating_mul(block_size) >= copy_bytes,
                "Destination volume has less than the {copy_bytes} bytes needed to copy the payload."
            );
        }
        Ok(Self {
            hash: snapshot.hash.to_ascii_lowercase(),
            name: snapshot.name.clone(),
            source,
            source_save,
            destination,
            target_content,
            was_active,
            files: snapshot.files.clone(),
            file_identities,
            destination_identity,
            source_identity: Identity::from(&source_meta),
        })
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn source(&self) -> &Path {
        &self.source
    }
    pub fn destination(&self) -> &Path {
        &self.destination
    }
    /// Final qBittorrent content root (the destination plus the current content basename).
    pub fn target_content(&self) -> &Path {
        &self.target_content
    }

    pub(crate) fn validate_pending(&self) -> Result<()> {
        ensure!(
            matches!(self.hash.len(), 40 | 64) && self.hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "Pending relocation has an invalid hash."
        );
        ensure!(
            !self.name.is_empty() && self.name.len() <= 4096,
            "Pending relocation has an invalid name."
        );
        for path in [
            &self.source,
            &self.source_save,
            &self.destination,
            &self.target_content,
        ] {
            ensure!(
                path.is_absolute()
                    && path
                        .components()
                        .all(|c| !matches!(c, Component::ParentDir | Component::CurDir)),
                "Pending relocation has an unsafe path."
            );
        }
        ensure!(
            self.source
                == self.source_save.join(
                    self.source
                        .file_name()
                        .context("Pending source name is missing")?
                ),
            "Pending source path is inconsistent."
        );
        ensure!(
            self.target_content
                == self.destination.join(
                    self.source
                        .file_name()
                        .context("Pending target name is missing")?
                ),
            "Pending target path is inconsistent."
        );
        ensure!(
            !self.files.is_empty() && self.files.len() <= crate::torrent_types::DEFAULT_MAX_FILES,
            "Pending relocation inventory size is invalid."
        );
        ensure!(
            self.files.len() == self.file_identities.len(),
            "Pending relocation identities are incomplete."
        );
        let root = self
            .source
            .file_name()
            .context("Pending source root is missing")?;
        for file in &self.files {
            validate_relative(&file.relative_path)?;
            ensure!(
                file.relative_path.starts_with(root) && file.progress >= 1.0,
                "Pending relocation inventory is unsafe or incomplete."
            );
        }
        ensure!(
            self.source_identity.inode != 0 && self.destination_identity.inode != 0,
            "Pending relocation filesystem identity is invalid."
        );
        Ok(())
    }

    pub(crate) fn conflicts_with(&self, other: &Self) -> bool {
        self.hash.eq_ignore_ascii_case(&other.hash)
            || paths_overlap(&self.source, &other.source)
            || paths_overlap(&self.source, &other.target_content)
            || paths_overlap(&self.target_content, &other.source)
            || paths_overlap(&self.target_content, &other.target_content)
            || self.destination_identity == other.destination_identity
    }

    pub(crate) fn activity_preserved(&self, snapshot: &TorrentRemoteSnapshot) -> bool {
        seeding_activity(&snapshot.state) == Some(self.was_active)
    }
    /// Recheck the confirmed task and destination immediately before issuing the mutation.
    fn revalidate(&self, snapshot: &TorrentRemoteSnapshot) -> Result<()> {
        let current = Self::preview(snapshot, &self.destination)?;
        ensure!(
            current.hash == self.hash && current.files == self.files,
            "Torrent identity or file inventory changed since preview."
        );
        ensure!(
            current.source == self.source
                && current.source_identity == self.source_identity
                && current.file_identities == self.file_identities,
            "Torrent source objects changed since preview."
        );
        ensure!(
            current.destination == self.destination
                && current.destination_identity == self.destination_identity,
            "Destination directory changed since preview."
        );
        ensure!(
            current.was_active == self.was_active,
            "Torrent active state changed since preview."
        );
        Ok(())
    }

    pub(crate) async fn prepare_submission(
        &self,
        backend: &dyn TorrentBackend,
    ) -> Result<TorrentRemoteSnapshot> {
        let current = backend.refresh(self.hash.clone()).await?;
        let plan = self.clone();
        tokio::task::spawn_blocking(move || {
            plan.revalidate(&current)?;
            Ok::<_, anyhow::Error>(current)
        })
        .await
        .context("Torrent move inspection stopped.")?
    }

    pub async fn execute(
        self,
        backend: &dyn TorrentBackend,
        current: TorrentRemoteSnapshot,
    ) -> Result<RelocationOutcome> {
        // Binding the same objects again accounts for changes during the coordinated intent write.
        let plan = self.clone();
        let current = tokio::task::spawn_blocking(move || {
            plan.revalidate(&current)?;
            Ok::<_, anyhow::Error>(current)
        })
        .await
        .context("Torrent move inspection stopped.")??;

        // A transport failure may mean qBittorrent acted. Reconcile by reading, never by replay.
        let submission_error = backend
            .set_location(self.hash.clone(), self.destination.clone())
            .await
            .err();
        if let Some(error) = submission_error.as_ref()
            && error
                .downcast_ref::<crate::qbittorrent::QbittorrentRejected>()
                .is_some()
        {
            return Err(anyhow::Error::msg(error.to_string()));
        }
        let deadline = Instant::now() + READBACK_WINDOW;
        let mut latest = current;
        while Instant::now() < deadline {
            if let Ok(Ok(snapshot)) =
                timeout_at(deadline, backend.task_summary(self.hash.clone())).await
                && snapshot.hash.eq_ignore_ascii_case(&self.hash)
            {
                if self.matches_readback(&snapshot)
                    && seeding_activity(&snapshot.state) == Some(self.was_active)
                {
                    let check = self.clone();
                    let verified = timeout_at(
                        deadline,
                        tokio::task::spawn_blocking(move || check.verify_moved_files()),
                    )
                    .await;
                    if matches!(verified, Ok(Ok(Ok(())))) {
                        return Ok(RelocationOutcome::Applied(snapshot));
                    }
                }
                latest = snapshot;
            }
            sleep_until((Instant::now() + READBACK_DELAY).min(deadline)).await;
        }
        if let Some(error) = submission_error {
            return Ok(RelocationOutcome::OutcomeUnknown(error.to_string()));
        }
        Ok(RelocationOutcome::Pending(latest))
    }

    /// Observe a possibly completed move without issuing any qBittorrent mutation.
    /// Returns a snapshot only when both the remote paths and local payload verify.
    pub async fn observe(&self, backend: &dyn TorrentBackend) -> RelocationObservation {
        let deadline = Instant::now() + READBACK_WINDOW;
        let snapshot = match timeout_at(deadline, backend.task_summary(self.hash.clone())).await {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error))
                if error
                    .downcast_ref::<crate::qbittorrent::QbittorrentTorrentNotFound>()
                    .is_some() =>
            {
                return RelocationObservation::Missing;
            }
            _ => return RelocationObservation::Unresolved,
        };
        if !snapshot.hash.eq_ignore_ascii_case(&self.hash) || !self.matches_readback(&snapshot) {
            return RelocationObservation::Unresolved;
        }
        let plan = self.clone();
        // Keep one blocking filesystem verification per observer, even if a volume is slow.
        let verified = tokio::task::spawn_blocking(move || plan.verify_moved_files()).await;
        if matches!(verified, Ok(Ok(()))) {
            RelocationObservation::Applied(Box::new(snapshot))
        } else {
            RelocationObservation::Unresolved
        }
    }

    fn matches_readback(&self, snapshot: &TorrentRemoteSnapshot) -> bool {
        snapshot.is_complete()
            && snapshot.save_path == self.destination
            && snapshot.content_path.as_deref() == Some(&self.target_content)
            && seeding_activity(&snapshot.state).is_some()
    }

    fn verify_moved_files(&self) -> Result<()> {
        ensure!(Identity::from(&fs::metadata(&self.destination)?) == self.destination_identity);
        for file in &self.files {
            payload_identity(&self.destination.join(&file.relative_path), file.size)?;
            ensure!(path_is_absent(&self.source_save.join(&file.relative_path))?);
        }
        Ok(())
    }
}

fn validate_relative(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "torrent file inventory contains an unsafe relative path"
    );
    Ok(())
}

fn path_is_absent(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error).context("could not inspect destination path"),
        Ok(_) => Ok(false),
    }
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn seeding_activity(state: &str) -> Option<bool> {
    match state {
        "uploading" | "stalledUP" | "forcedUP" | "queuedUP" => Some(true),
        "pausedUP" | "stoppedUP" | "pausedDL" | "stoppedDL" => Some(false),
        _ => None,
    }
}

fn check_directory_access(path: &Path) -> Result<()> {
    accessat(
        CWD,
        path,
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )
    .with_context(|| format!("The bot cannot write to {}.", path.display()))
}

fn payload_identity(path: &Path, size: u64) -> Result<Identity> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("Could not read {}.", path.display()))?;
    ensure!(
        metadata.is_file() && metadata.len() == size,
        "{} does not match the torrent file.",
        path.display()
    );
    ensure!(
        path.canonicalize()? == path,
        "{} is redirected through a symbolic link.",
        path.display()
    );
    Ok(Identity::from(&metadata))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent_types::RemoteTorrentFile;
    use std::fs;

    fn fixture(root: &Path, multi: bool) -> TorrentRemoteSnapshot {
        let source = root.join("source");
        if multi {
            fs::create_dir_all(source.join("album")).unwrap();
            fs::write(source.join("album/a.flac"), b"a").unwrap();
            fs::write(source.join("album/b.flac"), b"b").unwrap();
        } else {
            fs::create_dir_all(root).unwrap();
            fs::write(&source, b"a").unwrap();
        }
        let files = if multi {
            vec!["source/album/a.flac", "source/album/b.flac"]
        } else {
            vec!["source"]
        };
        TorrentRemoteSnapshot {
            hash: "a".repeat(40),
            info_hash_v1: None,
            info_hash_v2: None,
            name: "source".into(),
            state: "pausedDL".into(),
            progress: 1.0,
            save_path: root.to_path_buf(),
            content_path: Some(source),
            total_size: 2,
            amount_left: 0,
            files: files
                .into_iter()
                .enumerate()
                .map(|(index, path)| RemoteTorrentFile {
                    index: index as u32,
                    relative_path: PathBuf::from(path),
                    size: 1,
                    progress: 1.0,
                    priority: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn previews_single_and_multi_file_layouts() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("destination");
        fs::create_dir(&destination).unwrap();
        for multi in [false, true] {
            let snapshot = fixture(
                &root.path().join(if multi { "multi" } else { "single" }),
                multi,
            );
            let plan = RelocationPlan::preview(&snapshot, &destination).unwrap();
            assert_eq!(
                plan.target_content(),
                destination.canonicalize().unwrap().join("source")
            );
            plan.revalidate(&snapshot).unwrap();
        }
    }

    #[test]
    fn rejects_overlapping_roots_collisions_and_missing_destination() {
        let root = tempfile::tempdir().unwrap();
        let snapshot = fixture(root.path(), true);
        assert!(RelocationPlan::preview(&snapshot, root.path()).is_err());
        let destination = root.path().join("destination");
        fs::create_dir(&destination).unwrap();
        let plan = RelocationPlan::preview(&snapshot, &destination).unwrap();
        std::os::unix::fs::symlink("absent", destination.join("source")).unwrap();
        assert!(RelocationPlan::preview(&snapshot, &destination).is_err());
        assert!(plan.revalidate(&snapshot).is_err());
        assert!(RelocationPlan::preview(&snapshot, &root.path().join("absent")).is_err());
    }

    #[test]
    fn same_size_replacement_invalidates_approval_but_directory_churn_does_not() {
        let root = tempfile::tempdir().unwrap();
        let snapshot = fixture(root.path(), true);
        let destination = root.path().join("destination");
        fs::create_dir(&destination).unwrap();
        let plan = RelocationPlan::preview(&snapshot, &destination).unwrap();
        fs::write(destination.join("unrelated"), b"new").unwrap();
        plan.revalidate(&snapshot).unwrap();
        let file = root.path().join(&snapshot.files[0].relative_path);
        fs::rename(&file, file.with_extension("old")).unwrap();
        fs::write(&file, b"z").unwrap();
        assert!(plan.revalidate(&snapshot).is_err());
    }
}

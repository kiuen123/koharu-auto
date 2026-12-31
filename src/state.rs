use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use serde::{Deserialize, Serialize};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Downloaded,
    Imported,
    Translated,
    Saved,
    Approved,
    Uploading,
    Uploaded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub step: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedPage {
    pub page: String,
    pub stage: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChapterEntry {
    pub chapter: Option<String>,
    pub dir: String,
    pub status: Status,
    pub failure: Option<Failure>,
    #[serde(default)]
    pub failed_pages: Vec<FailedPage>,
    pub page_count: usize,
    #[serde(default)]
    pub project_file: Option<String>,
    pub project_id: Option<String>,
    pub pages_before: Option<Vec<String>>,
    pub page_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MangaEntry {
    pub title: String,
    pub dir: String,
    pub chapters: BTreeMap<String, ChapterEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub mangas: BTreeMap<String, MangaEntry>,
}

fn ensure_parent_dir(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("không tạo được thư mục {}", parent.display()))?;
    }
    Ok(())
}

fn temp_path_next_to(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.{}.{seq}.tmp", std::process::id());
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

impl State {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("không đọc được file trạng thái {}", path.display()));
            }
        };

        serde_json::from_str(&content)
            .with_context(|| format!("file trạng thái không hợp lệ: {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        ensure_parent_dir(path)?;
        let bytes =
            serde_json::to_vec_pretty(self).context("không tuần tự hóa được trạng thái JSON")?;

        let tmp_path = temp_path_next_to(path);
        let write_result = (|| -> anyhow::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .with_context(|| format!("không tạo được file tạm {}", tmp_path.display()))?;
            file.write_all(&bytes)
                .with_context(|| format!("không ghi được file tạm {}", tmp_path.display()))?;
            file.sync_all()
                .with_context(|| format!("không đồng bộ được file tạm {}", tmp_path.display()))?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).with_context(|| {
                format!(
                    "không đổi tên được file tạm {} thành {}",
                    tmp_path.display(),
                    path.display()
                )
            });
        }

        Ok(())
    }
}

pub struct StateLock {
    _file: File,
}

impl StateLock {
    pub fn acquire(path: &Path) -> anyhow::Result<Self> {
        ensure_parent_dir(path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("không mở được file khóa {}", path.display()))?;

        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => {
                anyhow::bail!(
                    "Không lấy được khóa {}: một cửa sổ koharu-auto khác đang chạy.",
                    path.display()
                );
            }
            Err(TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("không khóa được file {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "koharu-auto-state-test-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_state() -> State {
        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-1".to_owned(),
            ChapterEntry {
                chapter: Some("1".to_owned()),
                dir: "001".to_owned(),
                status: Status::Imported,
                failure: Some(Failure {
                    step: "translate".to_owned(),
                    message: "timeout".to_owned(),
                }),
                failed_pages: vec![FailedPage {
                    page: "p1".to_owned(),
                    stage: "translate".to_owned(),
                }],
                page_count: 12,
                project_file: None,
                project_id: Some("proj-1".to_owned()),
                pages_before: Some(vec!["p0".to_owned()]),
                page_ids: vec!["p1".to_owned(), "p2".to_owned()],
            },
        );
        chapters.insert(
            "ch-oneshot".to_owned(),
            ChapterEntry {
                chapter: None,
                dir: "oneshot-abcdef12".to_owned(),
                status: Status::Pending,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 0,
                project_file: None,
                project_id: None,
                pages_before: None,
                page_ids: Vec::new(),
            },
        );

        let mut mangas = BTreeMap::new();
        mangas.insert(
            "manga-1".to_owned(),
            MangaEntry {
                title: "Re:Zero?".to_owned(),
                dir: "Re Zero".to_owned(),
                chapters,
            },
        );
        State { mangas }
    }

    #[test]
    fn status_ordering_and_snake_case_serde() {
        let ordered = [
            (Status::Pending, "\"pending\""),
            (Status::Downloaded, "\"downloaded\""),
            (Status::Imported, "\"imported\""),
            (Status::Translated, "\"translated\""),
            (Status::Saved, "\"saved\""),
            (Status::Approved, "\"approved\""),
            (Status::Uploading, "\"uploading\""),
            (Status::Uploaded, "\"uploaded\""),
        ];

        for pair in ordered.windows(2) {
            assert!(pair[0].0 < pair[1].0);
        }

        for (status, expected_json) in ordered {
            let json = serde_json::to_string(&status).expect("serialize status");
            assert_eq!(json, expected_json);
            let parsed: Status = serde_json::from_str(&json).expect("deserialize status");
            assert_eq!(parsed, status);
        }
    }

    #[test]
    fn load_missing_file_returns_empty_state() {
        let dir = TempDir::new();
        let path = dir.path.join("state.json");

        let state = State::load(&path).expect("load missing state");
        assert_eq!(state, State::default());
        assert!(state.mangas.is_empty());
    }

    #[test]
    fn save_and_load_roundtrip_and_leaves_no_temp_file() {
        let dir = TempDir::new();
        let path = dir.path.join("state.json");
        let original = sample_state();

        original.save(&path).expect("save state");
        let loaded = State::load(&path).expect("reload state");
        assert_eq!(loaded, original);

        let entries: Vec<_> = fs::read_dir(&dir.path)
            .expect("read dir")
            .map(|e| e.expect("dir entry").file_name())
            .collect();
        assert_eq!(entries, vec!["state.json"]);
    }

    #[test]
    fn save_replaces_existing_file() {
        let dir = TempDir::new();
        let path = dir.path.join("state.json");

        sample_state().save(&path).expect("initial save");
        let empty = State::default();
        empty.save(&path).expect("overwrite save");

        assert_eq!(State::load(&path).expect("reload"), empty);
    }

    #[test]
    fn load_corrupt_json_errors_and_preserves_file() {
        let dir = TempDir::new();
        let path = dir.path.join("state.json");
        let broken = "{ not valid json";
        fs::write(&path, broken).expect("write corrupt state");

        assert!(State::load(&path).is_err());
        let after = fs::read_to_string(&path).expect("read corrupt state after load");
        assert_eq!(after, broken);
    }

    #[test]
    fn state_lock_rejects_second_acquire_and_releases_on_drop() {
        let dir = TempDir::new();
        let lock_path = dir.path.join("state.lock");

        let first = StateLock::acquire(&lock_path).expect("first lock should succeed");
        let err = match StateLock::acquire(&lock_path) {
            Ok(_) => panic!("second lock should fail"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("đang"),
            "expected clear Vietnamese lock error, got: {err}"
        );

        drop(first);
        let _reacquired =
            StateLock::acquire(&lock_path).expect("lock should succeed after previous drop");
    }

    #[test]
    fn load_old_state_without_failed_pages_defaults_to_empty() {
        let dir = TempDir::new();
        let path = dir.path.join("state.json");
        let old_json = r#"{
  "mangas": {
    "manga-1": {
      "title": "Old Manga",
      "dir": "Old Manga",
      "chapters": {
        "ch-1": {
          "chapter": "1",
          "dir": "001",
          "status": "imported",
          "failure": {
            "step": "translate",
            "message": "old error"
          },
          "page_count": 2,
          "project_id": "proj-1",
          "pages_before": [],
          "page_ids": ["p1", "p2"]
        }
      }
    }
  }
}"#;
        fs::write(&path, old_json).expect("write old state");
        let loaded = State::load(&path).expect("old state should load");
        assert!(
            loaded.mangas["manga-1"].chapters["ch-1"]
                .failed_pages
                .is_empty()
        );
    }

    #[test]
    fn load_old_state_without_project_file_defaults_to_none() {
        let dir = TempDir::new();
        let path = dir.path.join("state.json");
        let old_json = r#"{
  "mangas": {
    "manga-1": {
      "title": "Old Manga",
      "dir": "Old Manga",
      "chapters": {
        "ch-1": {
          "chapter": "1",
          "dir": "001",
          "status": "saved",
          "failure": null,
          "failed_pages": [],
          "page_count": 2,
          "project_id": "proj-1",
          "pages_before": null,
          "page_ids": ["p1", "p2"]
        }
      }
    }
  }
}"#;
        fs::write(&path, old_json).expect("write old state");
        let loaded = State::load(&path).expect("old state should load");
        assert_eq!(loaded.mangas["manga-1"].chapters["ch-1"].project_file, None);
    }
}

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use toml_edit::{DocumentMut, Item, Table, value};
use zeroize::Zeroize;

use crate::auth::{KEY_CLIENT_ID, KEY_CLIENT_SECRET, KEY_REFRESH_TOKEN, SecretStore};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_config_path(config_path: &Path) -> PathBuf {
    let file_name = config_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.{}.{seq}.tmp", std::process::id());
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

pub fn set_upload_enabled(config_path: &Path, enabled: bool) -> anyhow::Result<()> {
    let original = match fs::read_to_string(config_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(err).with_context(|| format!("không đọc được {}", config_path.display()));
        }
    };
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut doc: DocumentMut = original
        .parse()
        .with_context(|| format!("file cấu hình không hợp lệ: {}", config_path.display()))?;

    let output = if doc.contains_key("upload") {
        if !doc["upload"].is_table() {
            anyhow::bail!(
                "mục [upload] trong {} không phải bảng TOML.",
                config_path.display()
            );
        }
        doc["upload"]["enabled"] = value(enabled);
        let rendered = doc.to_string();
        if newline == "\r\n" {
            rendered.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            rendered
        }
    } else {
        // Preserve original text verbatim and append [upload] cleanly at the end.
        let mut table = Table::new();
        table["enabled"] = value(enabled);
        let mut stub = DocumentMut::new();
        stub.insert("upload", Item::Table(table));
        let appended = stub.to_string().replace('\n', newline);
        let mut out = original;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        if !out.is_empty() {
            out.push_str(newline);
        }
        out.push_str(&appended);
        out
    };

    if let Some(parent) = config_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("không tạo được thư mục {}", parent.display()))?;
    }

    let tmp_path = temp_config_path(config_path);
    let write_res = (|| -> anyhow::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("không tạo được file tạm {}", tmp_path.display()))?;
        file.write_all(output.as_bytes())
            .with_context(|| format!("không ghi được file tạm {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("không đồng bộ được file tạm {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, config_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "không đổi tên được file tạm {} thành {}",
                tmp_path.display(),
                config_path.display()
            )
        });
    }

    Ok(())
}

pub struct UploadToggleResult {
    pub enabled: bool,
    pub saved: bool,
    pub log_line: String,
}

pub fn apply_upload_toggle(
    config_path: &Path,
    current_enabled: bool,
    target_enabled: bool,
) -> UploadToggleResult {
    match set_upload_enabled(config_path, target_enabled) {
        Ok(()) => {
            let state_txt = if target_enabled { "bật" } else { "tắt" };
            UploadToggleResult {
                enabled: target_enabled,
                saved: true,
                log_line: format!("[Thông tin] Đã {state_txt} công tắc đăng truyện."),
            }
        }
        Err(err) => UploadToggleResult {
            enabled: current_enabled,
            saved: false,
            log_line: format!("[Lỗi] Không lưu được trạng thái công tắc đăng: {err:#}"),
        },
    }
}

pub fn has_saved_login(store: &dyn SecretStore) -> bool {
    [KEY_CLIENT_ID, KEY_CLIENT_SECRET, KEY_REFRESH_TOKEN]
        .iter()
        .all(|key| matches!(store.get(key), Ok(Some(bytes)) if !bytes.is_empty()))
}

pub fn clear_login_fields(
    username: &mut String,
    password: &mut String,
    client_id: &mut String,
    client_secret: &mut String,
) {
    username.zeroize();
    password.zeroize();
    client_id.zeroize();
    client_secret.zeroize();
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::auth::{KEY_CLIENT_ID, KEY_CLIENT_SECRET, KEY_REFRESH_TOKEN};

    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let id = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "koharu-auto-settings-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct FakeStore(Mutex<BTreeMap<String, Vec<u8>>>);
    impl SecretStore for FakeStore {
        fn get(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self.0.lock().expect("lock").get(key).cloned())
        }
        fn set(&self, key: &str, value: &[u8]) -> anyhow::Result<()> {
            self.0
                .lock()
                .expect("lock")
                .insert(key.to_owned(), value.to_vec());
            Ok(())
        }
        fn delete(&self, key: &str) -> anyhow::Result<()> {
            self.0.lock().expect("lock").remove(key);
            Ok(())
        }
    }

    #[test]
    fn set_upload_enabled_preserves_comments_order_and_crlf() {
        let dir = TempDir::new("preserve");
        let cfg_path = dir.0.join("config.toml");
        let original = "# Cấu hình chính\r\nlibrary_dir = \"truyen\"\r\nkoharu_url = \"http://127.0.0.1:7878/mcp\"\r\n\r\n[image_format]\r\ntype = \"jpeg\"\r\nquality = 90\r\n\r\n# Cấu hình đăng\r\n[upload]\r\n# mặc định tắt\r\nenabled = false\r\ngroup_ids = [\"08ff391a-7991-4c43-8741-531d7d0b2165\"]\r\n";
        fs::write(&cfg_path, original).expect("write cfg");

        set_upload_enabled(&cfg_path, true).expect("enable upload");
        let updated = fs::read_to_string(&cfg_path).expect("read updated");

        assert!(updated.contains("# Cấu hình chính\r\n"), "lost top comment");
        assert!(
            updated.contains("# Cấu hình đăng\r\n"),
            "lost section comment"
        );
        assert!(
            updated.contains("# mặc định tắt\r\n"),
            "lost inline comment"
        );
        assert!(
            updated.contains("enabled = true\r\n"),
            "did not update enabled:\n{updated}"
        );
        assert!(
            updated.contains("group_ids = [\"08ff391a-7991-4c43-8741-531d7d0b2165\"]"),
            "lost group_ids"
        );
        let idx_lib = updated.find("library_dir").expect("lib");
        let idx_fmt = updated.find("[image_format]").expect("fmt");
        let idx_up = updated.find("[upload]").expect("up");
        assert!(idx_lib < idx_fmt && idx_fmt < idx_up, "order changed");

        // No stray temp files left behind.
        let names: Vec<_> = fs::read_dir(&dir.0)
            .expect("readdir")
            .map(|e| e.expect("e").file_name())
            .collect();
        assert_eq!(names, vec!["config.toml"]);
    }

    #[test]
    fn set_upload_enabled_appends_upload_section_when_missing() {
        let dir = TempDir::new("append");
        let cfg_path = dir.0.join("config.toml");
        let original = "library_dir = \"truyen\"\nkoharu_url = \"http://127.0.0.1:7878/mcp\"\n";
        fs::write(&cfg_path, original).expect("write cfg");

        set_upload_enabled(&cfg_path, true).expect("enable upload");
        let updated = fs::read_to_string(&cfg_path).expect("read updated");
        assert!(
            updated.starts_with(original),
            "original altered:\n{updated}"
        );
        assert!(updated.contains("[upload]"), "missing [upload]:\n{updated}");
        assert!(
            updated.contains("enabled = true"),
            "missing enabled:\n{updated}"
        );

        let parsed = crate::config::Config::load(&cfg_path).expect("reload config");
        assert!(parsed.upload.enabled);
    }

    #[test]
    fn has_saved_login_checks_all_three_keys_without_network() {
        let store = FakeStore::default();
        assert!(!has_saved_login(&store));
        store.set(KEY_CLIENT_ID, b"cid").expect("s1");
        assert!(!has_saved_login(&store));
        store.set(KEY_CLIENT_SECRET, b"csec").expect("s2");
        assert!(!has_saved_login(&store));
        store.set(KEY_REFRESH_TOKEN, b"rt").expect("s3");
        assert!(has_saved_login(&store));
    }

    #[test]
    fn clear_login_fields_zeroizes_all_four_strings() {
        let mut u = "alice".to_owned();
        let mut p = "super-secret-pass".to_owned();
        let mut id = "client-id".to_owned();
        let mut sec = "client-secret".to_owned();

        clear_login_fields(&mut u, &mut p, &mut id, &mut sec);
        assert!(u.is_empty());
        assert!(p.is_empty());
        assert!(id.is_empty());
        assert!(sec.is_empty());
    }

    #[test]
    fn apply_upload_toggle_keeps_previous_value_and_reports_error_on_write_failure() {
        let dir = TempDir::new("toggle-error");
        let cfg_path = dir.0.join("config.toml");
        fs::write(&cfg_path, "[upload\nbroken toml").expect("write broken");

        // Trying to turn on when current is false keeps false and emits [Lỗi].
        let r1 = apply_upload_toggle(&cfg_path, false, true);
        assert!(!r1.enabled);
        assert!(!r1.saved);
        assert!(r1.log_line.starts_with("[Lỗi]"), "got: {}", r1.log_line);

        // Trying to turn off when current is true keeps true and emits [Lỗi].
        let dir_as_file = dir.0.join("not-a-file");
        fs::create_dir_all(&dir_as_file).expect("create dir");
        let r2 = apply_upload_toggle(&dir_as_file, true, false);
        assert!(r2.enabled);
        assert!(!r2.saved);
        assert!(r2.log_line.starts_with("[Lỗi]"), "got: {}", r2.log_line);

        // Valid write updates value and emits [Thông tin].
        fs::write(&cfg_path, "[upload]\nenabled = false\n").expect("write valid");
        let r3 = apply_upload_toggle(&cfg_path, false, true);
        assert!(r3.enabled);
        assert!(r3.saved);
        assert!(
            r3.log_line.starts_with("[Thông tin]"),
            "got: {}",
            r3.log_line
        );
    }
}

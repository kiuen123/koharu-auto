use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;

const DEFAULT_LIBRARY_DIR: &str = "truyen";
const DEFAULT_KOHARU_URL: &str = "http://127.0.0.1:7878/mcp";
const DEFAULT_JPEG_QUALITY: u8 = 90;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum ImageFormat {
    Jpeg { quality: u8 },
    Png,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UploadConfig {
    pub enabled: bool,
    pub group_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub library_dir: PathBuf,
    pub koharu_url: String,
    pub image_format: ImageFormat,
    pub upload: UploadConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            library_dir: PathBuf::from(DEFAULT_LIBRARY_DIR),
            koharu_url: DEFAULT_KOHARU_URL.to_owned(),
            image_format: ImageFormat::Jpeg {
                quality: DEFAULT_JPEG_QUALITY,
            },
            upload: UploadConfig::default(),
        }
    }
}

const MAX_UPLOAD_GROUPS: usize = 10;

fn is_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, &b)| match i {
        8 | 13 | 18 | 23 => b == b'-',
        _ => b.is_ascii_hexdigit(),
    })
}

fn validate_upload(upload: &UploadConfig) -> anyhow::Result<()> {
    if upload.group_ids.len() > MAX_UPLOAD_GROUPS {
        anyhow::bail!(
            "upload.group_ids có {} nhóm, tối đa {MAX_UPLOAD_GROUPS} nhóm.",
            upload.group_ids.len()
        );
    }
    for id in &upload.group_ids {
        if !is_uuid(id) {
            anyhow::bail!("upload.group_ids chứa UUID không hợp lệ: `{id}`");
        }
    }
    Ok(())
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let mut config = match std::fs::read_to_string(path) {
            Ok(content) => toml::from_str::<Self>(&content)
                .with_context(|| format!("file cấu hình không hợp lệ: {}", path.display()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("không đọc được file cấu hình {}", path.display()));
            }
        };

        if let ImageFormat::Jpeg { quality } = config.image_format
            && !(1..=100).contains(&quality)
        {
            anyhow::bail!("quality của JPEG phải trong khoảng 1..=100, nhận được {quality}");
        }

        validate_upload(&config.upload)?;

        if config.library_dir.is_relative()
            && let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            config.library_dir = parent.join(&config.library_dir);
        }

        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "koharu-auto-config-test-{}-{id}",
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

    #[test]
    fn missing_file_returns_defaults() {
        let dir = TempDir::new();
        let config_path = dir.path.join("config.toml");

        let cfg = Config::load(&config_path).expect("load missing config");

        assert_eq!(cfg.library_dir, dir.path.join("truyen"));
        assert_eq!(cfg.koharu_url, "http://127.0.0.1:7878/mcp");
        assert_eq!(cfg.image_format, ImageFormat::Jpeg { quality: 90 });
    }

    #[test]
    fn missing_bare_filename_keeps_relative_default_library_dir() {
        let cfg = Config::load(Path::new("nonexistent-koharu-config.toml"))
            .expect("load missing bare config");

        assert_eq!(cfg.library_dir, PathBuf::from("truyen"));
        assert_eq!(cfg.koharu_url, "http://127.0.0.1:7878/mcp");
        assert_eq!(cfg.image_format, ImageFormat::Jpeg { quality: 90 });
    }

    #[test]
    fn loads_jpeg_and_resolves_relative_library_dir_from_config_parent() {
        let dir = TempDir::new();
        let sub = dir.path.join("nested");
        fs::create_dir_all(&sub).expect("create nested dir");
        let config_path = sub.join("config.toml");
        fs::write(
            &config_path,
            r#"
library_dir = "manga-lib"
koharu_url = "http://127.0.0.1:9000/mcp"

[image_format]
type = "jpeg"
quality = 85
"#,
        )
        .expect("write config");

        let cfg = Config::load(&config_path).expect("load config");

        assert_eq!(cfg.library_dir, sub.join("manga-lib"));
        assert_eq!(cfg.koharu_url, "http://127.0.0.1:9000/mcp");
        assert_eq!(cfg.image_format, ImageFormat::Jpeg { quality: 85 });
    }

    #[test]
    fn loads_png_and_preserves_absolute_library_dir() {
        let dir = TempDir::new();
        let abs_lib = dir.path.join("abs-truyen");
        let config_path = dir.path.join("config.toml");
        let abs_str = abs_lib.to_string_lossy().replace('\\', "\\\\");
        fs::write(
            &config_path,
            format!(
                r#"
library_dir = "{abs_str}"

[image_format]
type = "png"
"#
            ),
        )
        .expect("write config");

        let cfg = Config::load(&config_path).expect("load png config");

        assert_eq!(cfg.library_dir, abs_lib);
        assert_eq!(cfg.koharu_url, "http://127.0.0.1:7878/mcp");
        assert_eq!(cfg.image_format, ImageFormat::Png);
    }

    #[test]
    fn accepts_quality_boundaries_1_and_100() {
        let dir = TempDir::new();
        let config_path = dir.path.join("config.toml");

        for quality in [1u8, 100u8] {
            fs::write(
                &config_path,
                format!("[image_format]\ntype = \"jpeg\"\nquality = {quality}\n"),
            )
            .expect("write config");

            let cfg = Config::load(&config_path).expect("load valid quality");
            assert_eq!(cfg.image_format, ImageFormat::Jpeg { quality });
        }
    }

    #[test]
    fn rejects_quality_outside_1_to_100() {
        let dir = TempDir::new();
        let config_path = dir.path.join("config.toml");

        for quality in [0u8, 101u8, 255u8] {
            fs::write(
                &config_path,
                format!("[image_format]\ntype = \"jpeg\"\nquality = {quality}\n"),
            )
            .expect("write config");

            let err = Config::load(&config_path).expect_err("invalid quality should fail");
            assert!(
                err.to_string().contains("1..=100"),
                "unexpected error for quality {quality}: {err}"
            );
        }
    }

    #[test]
    fn rejects_invalid_toml() {
        let dir = TempDir::new();
        let config_path = dir.path.join("config.toml");
        fs::write(&config_path, "library_dir = [broken").expect("write invalid toml");

        assert!(Config::load(&config_path).is_err());
    }

    #[test]
    fn rejects_unknown_keys() {
        let dir = TempDir::new();
        let config_path = dir.path.join("config.toml");
        fs::write(&config_path, "librari_dir = \"truyen\"\n").expect("write typo config");

        assert!(Config::load(&config_path).is_err());

        fs::write(
            &config_path,
            "[image_format]\ntype = \"jpeg\"\nqualty = 90\n",
        )
        .expect("write typo image_format config");

        assert!(Config::load(&config_path).is_err());

        fs::write(&config_path, "[upload]\nenabld = true\n").expect("write typo upload config");
        assert!(Config::load(&config_path).is_err());
    }

    #[test]
    fn upload_config_defaults_off_and_validates_group_ids() {
        let dir = TempDir::new();
        let config_path = dir.path.join("config.toml");

        let default_cfg = Config::load(&config_path).expect("load default");
        assert!(!default_cfg.upload.enabled);
        assert!(default_cfg.upload.group_ids.is_empty());

        let uuid = "08ff391a-7991-4c43-8741-531d7d0b2165";
        fs::write(
            &config_path,
            format!("[upload]\nenabled = true\ngroup_ids = [\"{uuid}\"]\n"),
        )
        .expect("write valid upload");
        let cfg = Config::load(&config_path).expect("load valid upload");
        assert!(cfg.upload.enabled);
        assert_eq!(cfg.upload.group_ids, vec![uuid]);

        // Invalid UUID must fail.
        fs::write(
            &config_path,
            "[upload]\nenabled = false\ngroup_ids = [\"not-a-uuid\"]\n",
        )
        .expect("write invalid uuid");
        assert!(Config::load(&config_path).is_err());

        // 11 group IDs (> 10) must fail.
        let eleven = std::iter::repeat_n(format!("\"{uuid}\""), 11)
            .collect::<Vec<_>>()
            .join(", ");
        fs::write(
            &config_path,
            format!("[upload]\nenabled = false\ngroup_ids = [{eleven}]\n"),
        )
        .expect("write 11 groups");
        assert!(Config::load(&config_path).is_err());
    }
}

use std::collections::{BTreeMap, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;

use image::imageops::FilterType;

pub const MAX_CACHED_PAIRS: usize = 3;
pub const MAX_GPU_TEXTURE_DIM: u32 = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePair {
    pub stem: String,
    pub en_path: Option<PathBuf>,
    pub vi_path: Option<PathBuf>,
}

fn is_supported_image(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "jpg" | "jpeg" | "png" | "webp" | "avif" | "jxl" | "gif"
                )
            })
}

pub fn has_vi_images(vi_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(vi_dir) else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .any(|entry| is_supported_image(&entry.path()))
}

fn collect_images_by_stem(dir: &Path) -> anyhow::Result<BTreeMap<String, (String, PathBuf)>> {
    let mut map = BTreeMap::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(map),
        Err(err) => {
            return Err(anyhow::anyhow!(
                "Không đọc được thư mục ảnh {}: {err}",
                dir.display()
            ));
        }
    };
    for entry in entries {
        let path = entry?.path();
        if !is_supported_image(&path) {
            continue;
        }
        if let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) {
            let key = stem.to_ascii_lowercase();
            map.entry(key).or_insert((stem, path));
        }
    }
    Ok(map)
}

pub fn build_image_pairs(en_dir: &Path, vi_dir: &Path) -> anyhow::Result<Vec<ImagePair>> {
    let mut en_map = collect_images_by_stem(en_dir)?;
    let mut vi_map = collect_images_by_stem(vi_dir)?;

    let mut keys: Vec<String> = en_map.keys().chain(vi_map.keys()).cloned().collect();
    keys.sort();
    keys.dedup();

    let mut pairs = Vec::with_capacity(keys.len());
    for key in keys {
        let en = en_map.remove(&key);
        let vi = vi_map.remove(&key);
        let stem = en
            .as_ref()
            .map(|(s, _)| s.clone())
            .or_else(|| vi.as_ref().map(|(s, _)| s.clone()))
            .unwrap_or(key);
        pairs.push(ImagePair {
            stem,
            en_path: en.map(|(_, p)| p),
            vi_path: vi.map(|(_, p)| p),
        });
    }
    Ok(pairs)
}

pub fn downscale_to_max_dim(img: image::RgbaImage, max_dim: u32) -> image::RgbaImage {
    let (w, h) = img.dimensions();
    let max_side = w.max(h);
    if max_side <= max_dim || max_dim == 0 {
        return img;
    }
    let scale = max_dim as f64 / max_side as f64;
    let new_w = ((w as f64 * scale).round() as u32).max(1);
    let new_h = ((h as f64 * scale).round() as u32).max(1);
    image::imageops::resize(&img, new_w, new_h, FilterType::Triangle)
}

pub struct PairCache<T> {
    capacity: usize,
    entries: BTreeMap<usize, T>,
    order: VecDeque<usize>,
}

impl<T> PairCache<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: BTreeMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn get(&mut self, index: usize) -> Option<&T> {
        if self.entries.contains_key(&index) {
            self.order.retain(|&k| k != index);
            self.order.push_back(index);
            self.entries.get(&index)
        } else {
            None
        }
    }

    pub fn insert(&mut self, index: usize, value: T) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.contains_key(&index) {
            self.order.retain(|&k| k != index);
        } else if self.entries.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.order.push_back(index);
        self.entries.insert(index, value);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

pub struct DecodedImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

pub struct DecodedPair {
    pub generation: u64,
    pub index: usize,
    pub en: Option<Result<DecodedImage, String>>,
    pub vi: Option<Result<DecodedImage, String>>,
}

struct LoadRequest {
    generation: u64,
    index: usize,
    en_path: Option<PathBuf>,
    vi_path: Option<PathBuf>,
}

fn read_and_decode(path: &Path) -> Result<DecodedImage, String> {
    // Read whole file into memory and close handle immediately so approve can overwrite vi.
    let bytes =
        std::fs::read(path).map_err(|err| format!("Không đọc được {}: {err}", path.display()))?;
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| format!("Không nhận dạng được ảnh {}: {err}", path.display()))?;
    let decoded = reader
        .decode()
        .map_err(|err| format!("Không giải mã được ảnh {}: {err}", path.display()))?;
    let rgba_img = downscale_to_max_dim(decoded.to_rgba8(), MAX_GPU_TEXTURE_DIM);
    let (w, h) = rgba_img.dimensions();
    Ok(DecodedImage {
        width: w as usize,
        height: h as usize,
        rgba: rgba_img.into_raw(),
    })
}

pub struct ViewerLoader {
    tx: mpsc::Sender<LoadRequest>,
    rx: mpsc::Receiver<DecodedPair>,
    handle: Option<JoinHandle<()>>,
}

impl ViewerLoader {
    pub fn start<R: Fn() + Send + 'static>(repaint: R) -> Self {
        let (tx, req_rx) = mpsc::channel::<LoadRequest>();
        let (res_tx, rx) = mpsc::channel::<DecodedPair>();
        let handle = std::thread::Builder::new()
            .name("koharu-viewer".to_owned())
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    // Drain stale queued requests and only decode the latest one.
                    let mut latest = req;
                    while let Ok(next) = req_rx.try_recv() {
                        latest = next;
                    }
                    let en = latest.en_path.as_deref().map(read_and_decode);
                    let vi = latest.vi_path.as_deref().map(read_and_decode);
                    let _ = res_tx.send(DecodedPair {
                        generation: latest.generation,
                        index: latest.index,
                        en,
                        vi,
                    });
                    repaint();
                }
            })
            .ok();
        Self { tx, rx, handle }
    }

    pub fn request(&self, generation: u64, index: usize, pair: &ImagePair) {
        let _ = self.tx.send(LoadRequest {
            generation,
            index,
            en_path: pair.en_path.clone(),
            vi_path: pair.vi_path.clone(),
        });
    }

    pub fn poll(&self) -> Vec<DecodedPair> {
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            out.push(item);
        }
        out
    }
}

impl Drop for ViewerLoader {
    fn drop(&mut self) {
        let (dummy_tx, _) = mpsc::channel();
        let _ = std::mem::replace(&mut self.tx, dummy_tx);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let id = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "koharu-auto-viewer-{label}-{}-{id}",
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

    #[test]
    fn build_image_pairs_matches_by_stem_handles_missing_sides_and_sorts() {
        let dir = TempDir::new("pairs");
        let en = dir.0.join("en");
        let vi = dir.0.join("vi");
        fs::create_dir_all(&en).expect("en");
        fs::create_dir_all(&vi).expect("vi");

        fs::write(en.join("002.jpg"), b"e2").expect("e2");
        fs::write(en.join("001.webp"), b"e1").expect("e1");
        fs::write(en.join("notes.txt"), b"ignore").expect("txt");
        fs::write(vi.join("001.png"), b"v1").expect("v1");
        fs::write(vi.join("003.jpg"), b"v3").expect("v3");

        assert!(has_vi_images(&vi));
        assert!(!has_vi_images(&dir.0.join("missing")));

        let pairs = build_image_pairs(&en, &vi).expect("build pairs");
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs[0].stem, "001");
        assert!(pairs[0].en_path.is_some());
        assert!(pairs[0].vi_path.is_some());
        assert_eq!(pairs[1].stem, "002");
        assert!(pairs[1].en_path.is_some());
        assert!(pairs[1].vi_path.is_none());
        assert_eq!(pairs[2].stem, "003");
        assert!(pairs[2].en_path.is_none());
        assert!(pairs[2].vi_path.is_some());
    }

    #[test]
    fn downscale_to_max_dim_preserves_small_and_shrinks_tall_images() {
        let small = image::RgbaImage::new(200, 400);
        let unchanged = downscale_to_max_dim(small, 8192);
        assert_eq!(unchanged.dimensions(), (200, 400));

        let tall = image::RgbaImage::new(100, 16384);
        let scaled = downscale_to_max_dim(tall, 8192);
        assert_eq!(scaled.dimensions(), (50, 8192));
    }

    #[test]
    fn pair_cache_keeps_at_most_three_most_recent_entries() {
        let mut cache = PairCache::new(MAX_CACHED_PAIRS);
        cache.insert(0, "p0");
        cache.insert(1, "p1");
        cache.insert(2, "p2");
        assert_eq!(cache.len(), 3);
        // Touch 0 so 1 becomes least recently used.
        assert_eq!(cache.get(0), Some(&"p0"));
        cache.insert(3, "p3");
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(1), None);
        assert_eq!(cache.get(0), Some(&"p0"));
        assert_eq!(cache.get(2), Some(&"p2"));
        assert_eq!(cache.get(3), Some(&"p3"));

        cache.clear();
        assert!(cache.is_empty());
    }
}

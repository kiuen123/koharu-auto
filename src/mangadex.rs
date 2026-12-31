use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

pub const DEFAULT_BASE_URL: &str = "https://api.mangadex.org";
const DEFAULT_REPORT_URL: &str = "https://api.mangadex.network/report";
const REPORT_TIMEOUT: Duration = Duration::from_secs(5);
const REPORT_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MIN_INTERVAL: Duration = Duration::from_millis(200);
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RETRIES: usize = 5;
const MAX_SERVER_REFRESHES: usize = 3;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);
const FEED_LIMIT: usize = 500;
const USER_AGENT: &str = concat!("koharu-auto/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapter {
    pub id: String,
    pub volume: Option<String>,
    pub chapter: Option<String>,
    pub title: Option<String>,
    pub language: String,
    pub pages: usize,
    pub external_url: Option<String>,
    pub is_unavailable: bool,
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MangaHit {
    pub id: String,
    pub title: String,
    pub author: Option<String>,
    pub year: Option<u32>,
    pub status: String,
    pub has_vi: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    NoEnglish,
    ExternalOnly,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScanReport {
    pub missing: Vec<Chapter>,
    pub skipped: Vec<(Chapter, SkipReason)>,
}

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

pub fn parse_manga_id(input: &str) -> anyhow::Result<String> {
    let trimmed = input.trim();
    if is_uuid(trimmed) {
        return Ok(trimmed.to_ascii_lowercase());
    }

    let without_suffix = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let mut parts = without_suffix.split('/');
    while let Some(segment) = parts.next() {
        if segment.eq_ignore_ascii_case("title")
            && let Some(candidate) = parts.next()
            && is_uuid(candidate)
        {
            return Ok(candidate.to_ascii_lowercase());
        }
    }

    anyhow::bail!("Không tìm thấy UUID truyện MangaDex hợp lệ trong: {input}");
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChapterKey {
    Number { int_norm: String, frac: Vec<String> },
    Other(String),
    Oneshot,
}

impl Ord for ChapterKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (
                Self::Number {
                    int_norm: a_int,
                    frac: a_frac,
                },
                Self::Number {
                    int_norm: b_int,
                    frac: b_frac,
                },
            ) => a_int
                .len()
                .cmp(&b_int.len())
                .then_with(|| a_int.cmp(b_int))
                .then_with(|| a_frac.cmp(b_frac)),
            (Self::Number { .. }, _) => Ordering::Less,
            (_, Self::Number { .. }) => Ordering::Greater,
            (Self::Other(a), Self::Other(b)) => a.cmp(b),
            (Self::Other(_), Self::Oneshot) => Ordering::Less,
            (Self::Oneshot, Self::Other(_)) => Ordering::Greater,
            (Self::Oneshot, Self::Oneshot) => Ordering::Equal,
        }
    }
}

impl PartialOrd for ChapterKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn chapter_key(chapter: Option<&str>) -> ChapterKey {
    let Some(raw) = chapter.map(str::trim).filter(|s| !s.is_empty()) else {
        return ChapterKey::Oneshot;
    };
    if raw.eq_ignore_ascii_case("oneshot") {
        return ChapterKey::Oneshot;
    }

    let mut parts = raw.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_parts: Vec<&str> = parts.collect();
    if !int_part.is_empty()
        && int_part.bytes().all(|b| b.is_ascii_digit())
        && frac_parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        let stripped = int_part.trim_start_matches('0');
        let int_norm = if stripped.is_empty() { "0" } else { stripped }.to_owned();
        return ChapterKey::Number {
            int_norm,
            frac: frac_parts.into_iter().map(str::to_owned).collect(),
        };
    }

    ChapterKey::Other(raw.to_owned())
}

pub fn same_chapter_number(a: Option<&str>, b: Option<&str>) -> bool {
    chapter_key(a) == chapter_key(b)
}

pub fn compare_chapter_numbers(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    chapter_key(a).cmp(&chapter_key(b))
}

pub fn find_missing(chapters: &[Chapter]) -> ScanReport {
    let mut grouped: BTreeMap<ChapterKey, Vec<&Chapter>> = BTreeMap::new();
    for ch in chapters {
        grouped
            .entry(chapter_key(ch.chapter.as_deref()))
            .or_default()
            .push(ch);
    }

    let mut report = ScanReport::default();
    for group in grouped.into_values() {
        if group
            .iter()
            .any(|ch| ch.language.eq_ignore_ascii_case("vi"))
        {
            continue;
        }

        let en_chapters: Vec<&Chapter> = group
            .iter()
            .copied()
            .filter(|ch| ch.language.eq_ignore_ascii_case("en"))
            .collect();

        if en_chapters.is_empty() {
            report
                .skipped
                .push((group[0].clone(), SkipReason::NoEnglish));
            continue;
        }

        let mut best: Option<&Chapter> = None;
        for ch in en_chapters
            .iter()
            .copied()
            .filter(|ch| !ch.is_unavailable && ch.external_url.is_none() && ch.pages > 0)
        {
            if best.is_none_or(|current| ch.pages > current.pages) {
                best = Some(ch);
            }
        }

        if let Some(chosen) = best {
            report.missing.push(chosen.clone());
            continue;
        }

        if let Some(ext) = en_chapters
            .iter()
            .copied()
            .find(|ch| !ch.is_unavailable && ch.external_url.is_some())
        {
            report.skipped.push((ext.clone(), SkipReason::ExternalOnly));
        } else {
            report
                .skipped
                .push((en_chapters[0].clone(), SkipReason::Unavailable));
        }
    }

    report
}

fn parse_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(value) = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_secs(value).min(MAX_RETRY_WAIT));
    }

    if let Some(target_unix) = headers
        .get("x-ratelimit-retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        let now_unix = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let wait_secs = target_unix.saturating_sub(now_unix);
        return Some(Duration::from_secs(wait_secs).min(MAX_RETRY_WAIT));
    }

    None
}

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    data: Vec<MangaData>,
}

#[derive(Deserialize)]
struct MangaResponse {
    data: MangaData,
}

#[derive(Deserialize)]
struct MangaData {
    #[serde(default)]
    id: String,
    attributes: MangaAttributes,
    #[serde(default)]
    relationships: Vec<Relationship>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MangaAttributes {
    #[serde(default)]
    title: BTreeMap<String, String>,
    #[serde(default)]
    alt_titles: Vec<BTreeMap<String, String>>,
    #[serde(default)]
    year: Option<u32>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    available_translated_languages: Vec<String>,
}

#[derive(Deserialize)]
struct FeedResponse {
    #[serde(default)]
    data: Vec<FeedItem>,
    #[serde(default)]
    total: usize,
}

#[derive(Deserialize)]
struct FeedItem {
    id: String,
    attributes: ChapterAttributes,
    #[serde(default)]
    relationships: Vec<Relationship>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChapterAttributes {
    volume: Option<String>,
    chapter: Option<String>,
    title: Option<String>,
    translated_language: String,
    #[serde(default)]
    pages: usize,
    external_url: Option<String>,
    #[serde(default)]
    is_unavailable: bool,
}

#[derive(Deserialize)]
struct Relationship {
    #[serde(rename = "type")]
    kind: String,
    attributes: Option<GroupAttributes>,
}

#[derive(Deserialize)]
struct GroupAttributes {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AtHomeResponse {
    base_url: String,
    chapter: AtHomeChapter,
}

#[derive(Deserialize)]
struct AtHomeChapter {
    hash: String,
    #[serde(default)]
    data: Vec<String>,
}

struct AtHomeServer {
    base_url: String,
    hash: String,
    data: Vec<String>,
}

fn part_dir_for(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| OsString::from("chapter"));
    name.push(".part");
    match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn is_mangadex_org_url(url: &str) -> bool {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .to_ascii_lowercase();
    host == "mangadex.org" || host.ends_with(".mangadex.org")
}

fn detect_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else {
        None
    }
}

fn gif_to_png(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Gif)
        .context("không giải mã được ảnh GIF để chuyển sang PNG")?;
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .context("không mã hóa được ảnh PNG từ GIF")?;
    Ok(out)
}

struct Reporter {
    client: reqwest::Client,
    url: String,
    disabled: Arc<AtomicBool>,
    tasks: tokio::task::JoinSet<()>,
}

impl Reporter {
    fn new(client: reqwest::Client, url: String) -> Self {
        Self {
            client,
            url,
            disabled: Arc::new(AtomicBool::new(false)),
            tasks: tokio::task::JoinSet::new(),
        }
    }

    fn report(&mut self, url: &str, success: bool, bytes: usize, duration: Duration, cached: bool) {
        if self.disabled.load(Ordering::Acquire) {
            return;
        }
        let client = self.client.clone();
        let report_url = self.url.clone();
        let disabled = Arc::clone(&self.disabled);
        let payload = serde_json::json!({
            "url": url,
            "success": success,
            "bytes": bytes,
            "duration": duration.as_millis() as u64,
            "cached": cached,
        });
        self.tasks.spawn(async move {
            if disabled.load(Ordering::Acquire) {
                return;
            }
            match client
                .post(&report_url)
                .timeout(REPORT_TIMEOUT)
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_server_error() => {
                    disabled.store(true, Ordering::Release);
                }
                Err(_) => {
                    disabled.store(true, Ordering::Release);
                }
                Ok(_) => {}
            }
        });
    }

    async fn finish(mut self) {
        let _ = tokio::time::timeout(REPORT_FLUSH_TIMEOUT, async {
            while self.tasks.join_next().await.is_some() {}
        })
        .await;
        self.tasks.abort_all();
    }
}

pub struct MangaDex {
    client: reqwest::Client,
    base_url: String,
    report_url: String,
    min_interval: Duration,
    retry_base_delay: Duration,
    max_retries: usize,
    last_request: Mutex<Option<Instant>>,
}

impl MangaDex {
    pub fn new(base_url: impl Into<String>) -> anyhow::Result<Self> {
        Self::with_timing(
            base_url,
            DEFAULT_MIN_INTERVAL,
            DEFAULT_RETRY_BASE_DELAY,
            DEFAULT_TIMEOUT,
        )
    }

    pub fn with_timing(
        base_url: impl Into<String>,
        min_interval: Duration,
        retry_base_delay: Duration,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(timeout)
            .build()
            .context("không khởi tạo được HTTP client cho MangaDex")?;

        Ok(Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            report_url: DEFAULT_REPORT_URL.to_owned(),
            min_interval,
            retry_base_delay,
            max_retries: DEFAULT_MAX_RETRIES,
            last_request: Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub fn with_report_url(mut self, report_url: impl Into<String>) -> Self {
        self.report_url = report_url.into();
        self
    }

    async fn acquire_rate_slot(&self) {
        let mut last = self.last_request.lock().await;
        if let Some(prev) = *last {
            let next = prev + self.min_interval;
            let now = Instant::now();
            if next > now {
                tokio::time::sleep(next - now).await;
            }
        }
        *last = Some(Instant::now());
    }

    fn backoff(&self, attempt: usize) -> Duration {
        let factor = 1u32.checked_shl(attempt as u32).unwrap_or(u32::MAX);
        self.retry_base_delay
            .saturating_mul(factor)
            .min(MAX_RETRY_WAIT)
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, String)],
    ) -> anyhow::Result<T> {
        for attempt in 0..=self.max_retries {
            self.acquire_rate_slot().await;

            let response = match self.client.get(url).query(query).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    if attempt < self.max_retries {
                        tokio::time::sleep(self.backoff(attempt)).await;
                        continue;
                    }
                    return Err(err).with_context(|| format!("lỗi mạng khi gọi MangaDex: {url}"));
                }
            };

            let status = response.status();
            if status.is_success() {
                let bytes = match response.bytes().await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        if attempt < self.max_retries {
                            tokio::time::sleep(self.backoff(attempt)).await;
                            continue;
                        }
                        return Err(err)
                            .with_context(|| format!("lỗi mạng khi đọc phản hồi MangaDex: {url}"));
                    }
                };
                return serde_json::from_slice::<T>(&bytes)
                    .with_context(|| format!("không đọc được JSON từ MangaDex: {url}"));
            }

            if status == StatusCode::TOO_MANY_REQUESTS {
                if attempt < self.max_retries {
                    let wait = parse_retry_after(response.headers(), SystemTime::now())
                        .unwrap_or_else(|| self.backoff(attempt));
                    tokio::time::sleep(wait).await;
                    continue;
                }
                anyhow::bail!("MangaDex giới hạn tốc độ (429) quá số lần thử lại: {url}");
            }

            if status.is_server_error() {
                if attempt < self.max_retries {
                    tokio::time::sleep(self.backoff(attempt)).await;
                    continue;
                }
                anyhow::bail!("MangaDex lỗi máy chủ ({status}) quá số lần thử lại: {url}");
            }

            anyhow::bail!("MangaDex trả về lỗi {status}: {url}");
        }

        unreachable!("retry loop always returns on final attempt")
    }

    fn extract_manga_title(attrs: &MangaAttributes, fallback_id: &str) -> String {
        if let Some(en) = attrs.title.get("en").filter(|s| !s.trim().is_empty()) {
            return en.clone();
        }
        if let Some(any) = attrs.title.values().find(|s| !s.trim().is_empty()) {
            return any.clone();
        }
        if let Some(alt_en) = attrs
            .alt_titles
            .iter()
            .filter_map(|m| m.get("en"))
            .find(|s| !s.trim().is_empty())
        {
            return alt_en.clone();
        }
        fallback_id.to_owned()
    }

    pub async fn manga_title(&self, manga_id: &str) -> anyhow::Result<String> {
        let url = format!("{}/manga/{manga_id}", self.base_url);
        let resp: MangaResponse = self.get_json(&url, &[]).await?;
        Ok(Self::extract_manga_title(&resp.data.attributes, manga_id))
    }

    pub async fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<MangaHit>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            anyhow::bail!("Tên truyện tìm kiếm không được để trống.");
        }
        let url = format!("{}/manga", self.base_url);
        let params = [
            ("title", trimmed.to_owned()),
            ("limit", limit.to_string()),
            ("availableTranslatedLanguage[]", "en".to_owned()),
            ("order[relevance]", "desc".to_owned()),
            ("includes[]", "author".to_owned()),
            ("contentRating[]", "safe".to_owned()),
            ("contentRating[]", "suggestive".to_owned()),
            ("contentRating[]", "erotica".to_owned()),
        ];

        let resp: SearchResponse = self.get_json(&url, &params).await?;
        let hits = resp
            .data
            .into_iter()
            .map(|item| {
                let title = Self::extract_manga_title(&item.attributes, &item.id);
                let authors: Vec<String> = item
                    .relationships
                    .into_iter()
                    .filter(|rel| rel.kind == "author")
                    .filter_map(|rel| rel.attributes.and_then(|a| a.name))
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .collect();
                let author = if authors.is_empty() {
                    None
                } else {
                    Some(authors.join(", "))
                };
                let has_vi = item
                    .attributes
                    .available_translated_languages
                    .iter()
                    .any(|lang| lang.eq_ignore_ascii_case("vi"));
                MangaHit {
                    id: item.id,
                    title,
                    author,
                    year: item.attributes.year,
                    status: item.attributes.status.unwrap_or_default(),
                    has_vi,
                }
            })
            .collect();
        Ok(hits)
    }

    pub async fn feed(&self, manga_id: &str) -> anyhow::Result<Vec<Chapter>> {
        let url = format!("{}/manga/{manga_id}/feed", self.base_url);
        let mut chapters = Vec::new();
        let mut offset = 0usize;

        loop {
            let query = [
                ("limit", FEED_LIMIT.to_string()),
                ("offset", offset.to_string()),
                ("includes[]", "scanlation_group".to_owned()),
                ("order[chapter]", "asc".to_owned()),
                ("contentRating[]", "safe".to_owned()),
                ("contentRating[]", "suggestive".to_owned()),
                ("contentRating[]", "erotica".to_owned()),
                ("contentRating[]", "pornographic".to_owned()),
            ];

            let page: FeedResponse = self.get_json(&url, &query).await?;
            let count = page.data.len();

            for item in page.data {
                let groups = item
                    .relationships
                    .into_iter()
                    .filter(|rel| rel.kind == "scanlation_group")
                    .filter_map(|rel| rel.attributes.and_then(|a| a.name))
                    .collect();

                chapters.push(Chapter {
                    id: item.id,
                    volume: item.attributes.volume,
                    chapter: item.attributes.chapter,
                    title: item.attributes.title,
                    language: item.attributes.translated_language,
                    pages: item.attributes.pages,
                    external_url: item.attributes.external_url,
                    is_unavailable: item.attributes.is_unavailable,
                    groups,
                });
            }

            offset += count;
            if count == 0 || offset >= page.total {
                break;
            }
        }

        Ok(chapters)
    }

    async fn at_home_server(&self, chapter_id: &str) -> anyhow::Result<AtHomeServer> {
        let url = format!("{}/at-home/server/{chapter_id}", self.base_url);
        let resp: AtHomeResponse = self.get_json(&url, &[]).await?;
        Ok(AtHomeServer {
            base_url: resp.base_url,
            hash: resp.chapter.hash,
            data: resp.chapter.data,
        })
    }

    async fn download_image(
        &self,
        chapter_id: &str,
        server: &mut AtHomeServer,
        page_idx: usize,
        fallback_name: &str,
        refreshes: &mut usize,
        reporter: &mut Reporter,
    ) -> anyhow::Result<(&'static str, Vec<u8>)> {
        for attempt in 0..=self.max_retries {
            let remote_name = server
                .data
                .get(page_idx)
                .map(String::as_str)
                .unwrap_or(fallback_name);
            let url = format!(
                "{}/data/{}/{remote_name}",
                server.base_url.trim_end_matches('/'),
                server.hash
            );
            let should_report = !is_mangadex_org_url(&server.base_url);

            self.acquire_rate_slot().await;
            let start = Instant::now();
            let response = match self.client.get(&url).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    if should_report {
                        reporter.report(&url, false, 0, start.elapsed(), false);
                    }
                    if attempt < self.max_retries {
                        tokio::time::sleep(self.backoff(attempt)).await;
                        continue;
                    }
                    return Err(err).with_context(|| format!("lỗi mạng khi tải ảnh: {url}"));
                }
            };

            let status = response.status();
            let cached = response
                .headers()
                .get("x-cache")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| s.starts_with("HIT"));
            let expected_len = response.content_length();

            if status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND {
                if should_report {
                    reporter.report(&url, false, 0, start.elapsed(), cached);
                }
                if *refreshes < MAX_SERVER_REFRESHES && attempt < self.max_retries {
                    *refreshes += 1;
                    *server = self.at_home_server(chapter_id).await?;
                    continue;
                }
                anyhow::bail!("máy chủ ảnh trả về {status} cho {url}");
            }

            if status == StatusCode::TOO_MANY_REQUESTS {
                if should_report {
                    reporter.report(&url, false, 0, start.elapsed(), cached);
                }
                if attempt < self.max_retries {
                    let wait = parse_retry_after(response.headers(), SystemTime::now())
                        .unwrap_or_else(|| self.backoff(attempt));
                    tokio::time::sleep(wait).await;
                    continue;
                }
                anyhow::bail!("máy chủ ảnh giới hạn tốc độ (429) cho {url}");
            }

            if status.is_server_error() {
                if should_report {
                    reporter.report(&url, false, 0, start.elapsed(), cached);
                }
                if attempt < self.max_retries {
                    tokio::time::sleep(self.backoff(attempt)).await;
                    continue;
                }
                anyhow::bail!("máy chủ ảnh lỗi {status} cho {url}");
            }

            if !status.is_success() {
                if should_report {
                    reporter.report(&url, false, 0, start.elapsed(), cached);
                }
                anyhow::bail!("máy chủ ảnh trả về lỗi {status} cho {url}");
            }

            let bytes = match response.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => {
                    if should_report {
                        reporter.report(&url, false, 0, start.elapsed(), cached);
                    }
                    if attempt < self.max_retries {
                        tokio::time::sleep(self.backoff(attempt)).await;
                        continue;
                    }
                    return Err(err).with_context(|| format!("lỗi mạng khi đọc ảnh: {url}"));
                }
            };

            let elapsed = start.elapsed();
            if let Some(len) = expected_len
                && bytes.len() as u64 != len
            {
                if should_report {
                    reporter.report(&url, false, bytes.len(), elapsed, cached);
                }
                if attempt < self.max_retries {
                    tokio::time::sleep(self.backoff(attempt)).await;
                    continue;
                }
                anyhow::bail!("ảnh bị cụt ({} / {len} byte) cho {url}", bytes.len());
            }

            let Some(ext) = detect_image_ext(&bytes) else {
                if should_report {
                    reporter.report(&url, false, bytes.len(), elapsed, cached);
                }
                if attempt < self.max_retries {
                    tokio::time::sleep(self.backoff(attempt)).await;
                    continue;
                }
                anyhow::bail!("dữ liệu tải về không phải ảnh hợp lệ cho {url}");
            };

            if should_report {
                reporter.report(&url, true, bytes.len(), elapsed, cached);
            }
            return Ok((ext, bytes.to_vec()));
        }

        unreachable!("retry loop always returns on final attempt")
    }

    pub async fn download_chapter(&self, chapter_id: &str, dest: &Path) -> anyhow::Result<usize> {
        if dest.exists() {
            anyhow::bail!("Thư mục đích đã tồn tại, không ghi đè: {}", dest.display());
        }

        let mut server = self.at_home_server(chapter_id).await?;
        if server.data.is_empty() {
            anyhow::bail!("Tập {chapter_id} có danh sách trang rỗng.");
        }

        let part_dir = part_dir_for(dest);
        if part_dir.exists() {
            std::fs::remove_dir_all(&part_dir)
                .with_context(|| format!("không xóa được thư mục tạm {}", part_dir.display()))?;
        }
        std::fs::create_dir_all(&part_dir)
            .with_context(|| format!("không tạo được thư mục tạm {}", part_dir.display()))?;

        let pages = server.data.clone();
        let mut refreshes = 0usize;
        let mut reporter = Reporter::new(self.client.clone(), self.report_url.clone());
        let result = async {
            for (idx, remote_name) in pages.iter().enumerate() {
                let (ext, bytes) = self
                    .download_image(
                        chapter_id,
                        &mut server,
                        idx,
                        remote_name,
                        &mut refreshes,
                        &mut reporter,
                    )
                    .await?;
                let (final_ext, final_bytes) = if ext == "gif" {
                    ("png", gif_to_png(&bytes)?)
                } else {
                    (ext, bytes)
                };
                let file_name = crate::library::page_file_name(idx + 1, final_ext);
                let out_path = part_dir.join(file_name);
                std::fs::write(&out_path, final_bytes)
                    .with_context(|| format!("không ghi được ảnh {}", out_path.display()))?;
            }
            Ok::<usize, anyhow::Error>(pages.len())
        }
        .await;

        match result {
            Ok(count) => {
                if let Err(err) = std::fs::rename(&part_dir, dest) {
                    let _ = std::fs::remove_dir_all(&part_dir);
                    return Err(err).with_context(|| {
                        format!(
                            "không đổi tên được {} thành {}",
                            part_dir.display(),
                            dest.display()
                        )
                    });
                }
                reporter.finish().await;
                Ok(count)
            }
            Err(err) => {
                let _ = std::fs::remove_dir_all(&part_dir);
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;

    fn chapter(
        id: &str,
        num: Option<&str>,
        lang: &str,
        pages: usize,
        external_url: Option<&str>,
        is_unavailable: bool,
        groups: &[&str],
    ) -> Chapter {
        Chapter {
            id: id.to_owned(),
            volume: None,
            chapter: num.map(str::to_owned),
            title: None,
            language: lang.to_owned(),
            pages,
            external_url: external_url.map(str::to_owned),
            is_unavailable,
            groups: groups.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn feed_item(
        id: &str,
        num: Option<&str>,
        lang: &str,
        pages: usize,
        external_url: Option<&str>,
        is_unavailable: bool,
        group_name: Option<&str>,
    ) -> serde_json::Value {
        let rels = match group_name {
            Some(name) => json!([
                {
                    "id": "grp-1",
                    "type": "scanlation_group",
                    "attributes": { "name": name }
                }
            ]),
            None => json!([]),
        };
        json!({
            "id": id,
            "type": "chapter",
            "attributes": {
                "volume": "1",
                "chapter": num,
                "title": "Sample",
                "translatedLanguage": lang,
                "pages": pages,
                "externalUrl": external_url,
                "isUnavailable": is_unavailable
            },
            "relationships": rels
        })
    }

    #[test]
    fn parse_manga_id_accepts_urls_and_uuid() {
        let id = "08ff391a-7991-4c43-8741-531d7d0b2165";
        assert_eq!(parse_manga_id(id).expect("bare uuid"), id);
        assert_eq!(
            parse_manga_id(&id.to_ascii_uppercase()).expect("uppercase uuid"),
            id
        );
        assert_eq!(
            parse_manga_id(&format!("https://mangadex.org/title/{id}")).expect("url without slug"),
            id
        );
        assert_eq!(
            parse_manga_id(&format!(
                "https://mangadex.org/title/{id}/my-manga?tab=chapters#top"
            ))
            .expect("url with slug"),
            id
        );
        assert!(parse_manga_id("not-a-uuid").is_err());
        assert!(parse_manga_id("https://mangadex.org/title/invalid").is_err());
    }

    #[test]
    fn find_missing_handles_vi_matching_groups_external_unavailable_and_oneshots() {
        let chapters = vec![
            // "1" and "01" match; external vi still counts as translated to vi.
            chapter("en-1", Some("1"), "en", 20, None, false, &["Group A"]),
            chapter(
                "vi-01",
                Some("01"),
                "vi",
                0,
                Some("https://example.com/vi-1"),
                false,
                &["VN"],
            ),
            // Duplicate English groups: pick the one with more pages.
            chapter("en-2-small", Some("2"), "en", 15, None, false, &["Small"]),
            chapter("en-2-big", Some("2"), "en", 28, None, false, &["Big"]),
            // External-only English chapter.
            chapter(
                "en-3-ext",
                Some("3"),
                "en",
                0,
                Some("https://example.com/en-3"),
                false,
                &["Official"],
            ),
            // Unavailable English chapter.
            chapter("en-4-unavail", Some("4"), "en", 0, None, true, &["Gone"]),
            // Non-English only -> NoEnglish.
            chapter("ja-5", Some("5"), "ja", 22, None, false, &["Raw"]),
            // Unnumbered chapters grouped together: vi present so skipped entirely.
            chapter("en-os", None, "en", 40, None, false, &["OS-EN"]),
            chapter("vi-os", Some("   "), "vi", 40, None, false, &["OS-VI"]),
        ];

        let report = find_missing(&chapters);

        assert_eq!(
            report
                .missing
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec!["en-2-big"]
        );
        assert_eq!(
            report
                .skipped
                .iter()
                .map(|(c, r)| (c.id.as_str(), *r))
                .collect::<Vec<_>>(),
            vec![
                ("en-3-ext", SkipReason::ExternalOnly),
                ("en-4-unavail", SkipReason::Unavailable),
                ("ja-5", SkipReason::NoEnglish),
            ]
        );
    }

    #[test]
    fn find_missing_groups_unnumbered_oneshots_without_vi() {
        let chapters = vec![
            chapter("en-os-1", None, "en", 30, None, false, &["A"]),
            chapter("en-os-2", Some(""), "en", 45, None, false, &["B"]),
        ];

        let report = find_missing(&chapters);
        assert_eq!(report.missing.len(), 1);
        assert_eq!(report.missing[0].id, "en-os-2");
        assert!(report.skipped.is_empty());
    }

    #[tokio::test]
    async fn feed_paginates_two_pages_without_language_filter_and_sends_user_agent() {
        let server = MockServer::start().await;
        let expected_ua = format!("koharu-auto/{}", env!("CARGO_PKG_VERSION"));
        let manga_id = "08ff391a-7991-4c43-8741-531d7d0b2165";

        Mock::given(method("GET"))
            .and(path(format!("/manga/{manga_id}/feed")))
            .and(header("user-agent", expected_ua.as_str()))
            .and(query_param("limit", "500"))
            .and(query_param("offset", "0"))
            .and(query_param("includes[]", "scanlation_group"))
            .and(query_param("order[chapter]", "asc"))
            .and(query_param("contentRating[]", "safe"))
            .and(query_param("contentRating[]", "suggestive"))
            .and(query_param("contentRating[]", "erotica"))
            .and(query_param("contentRating[]", "pornographic"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "result": "ok",
                "total": 2,
                "limit": 500,
                "offset": 0,
                "data": [feed_item("c1", Some("1"), "en", 20, None, false, Some("Alpha"))]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/manga/{manga_id}/feed")))
            .and(header("user-agent", expected_ua.as_str()))
            .and(query_param("limit", "500"))
            .and(query_param("offset", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "result": "ok",
                "total": 2,
                "limit": 500,
                "offset": 1,
                "data": [feed_item("c2", Some("2"), "vi", 18, None, false, Some("Beta"))]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = MangaDex::with_timing(
            server.uri(),
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client");
        let chapters = client.feed(manga_id).await.expect("fetch feed");

        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].id, "c1");
        assert_eq!(chapters[0].groups, vec!["Alpha"]);
        assert_eq!(chapters[1].id, "c2");
        assert_eq!(chapters[1].language, "vi");
        assert_eq!(chapters[1].groups, vec!["Beta"]);
    }

    struct SequenceResponder {
        calls: Arc<AtomicUsize>,
        responses: Vec<ResponseTemplate>,
    }

    impl Respond for SequenceResponder {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            self.responses.get(idx).cloned().unwrap_or_else(|| {
                self.responses
                    .last()
                    .cloned()
                    .expect("at least one response")
            })
        }
    }

    #[tokio::test]
    async fn retries_429_with_retry_after_and_x_ratelimit_headers_then_succeeds() {
        let server = MockServer::start().await;
        let manga_id = "08ff391a-7991-4c43-8741-531d7d0b2165";
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("unix time")
            .as_secs();

        let calls = Arc::new(AtomicUsize::new(0));
        let responder = SequenceResponder {
            calls: Arc::clone(&calls),
            responses: vec![
                ResponseTemplate::new(429).insert_header("Retry-After", "0"),
                ResponseTemplate::new(429)
                    .insert_header("x-ratelimit-retry-after", now_unix.to_string()),
                ResponseTemplate::new(503),
                ResponseTemplate::new(200).set_body_json(json!({
                    "data": {
                        "attributes": {
                            "title": { "en": "Test Manga" }
                        }
                    }
                })),
            ],
        };

        Mock::given(method("GET"))
            .and(path(format!("/manga/{manga_id}")))
            .respond_with(responder)
            .expect(4)
            .mount(&server)
            .await;

        let client = MangaDex::with_timing(
            server.uri(),
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client");

        let title = client.manga_title(manga_id).await.expect("manga title");
        assert_eq!(title, "Test Manga");
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn does_not_retry_404() {
        let server = MockServer::start().await;
        let manga_id = "08ff391a-7991-4c43-8741-531d7d0b2165";

        Mock::given(method("GET"))
            .and(path(format!("/manga/{manga_id}")))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let client = MangaDex::with_timing(
            server.uri(),
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client");

        assert!(client.manga_title(manga_id).await.is_err());
    }

    #[tokio::test]
    async fn enforces_shared_rate_limit_interval_between_requests() {
        let server = MockServer::start().await;
        let manga_id = "08ff391a-7991-4c43-8741-531d7d0b2165";

        Mock::given(method("GET"))
            .and(path(format!("/manga/{manga_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "attributes": { "title": { "en": "Rate Test" } } }
            })))
            .expect(2)
            .mount(&server)
            .await;

        let client = MangaDex::with_timing(
            server.uri(),
            Duration::from_millis(60),
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client");

        let start = Instant::now();
        let _ = client.manga_title(manga_id).await.expect("first call");
        let _ = client.manga_title(manga_id).await.expect("second call");
        assert!(
            start.elapsed() >= Duration::from_millis(55),
            "expected shared spacing between requests, elapsed={:?}",
            start.elapsed()
        );
    }

    fn make_temp_dir(label: &str) -> std::path::PathBuf {
        static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "koharu-auto-md-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            Self(make_temp_dir(label))
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const JPEG_BYTES: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
    const PNG_BYTES: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00];
    const WEBP_BYTES: &[u8] = &[
        b'R', b'I', b'F', b'F', 0x04, 0x00, 0x00, 0x00, b'W', b'E', b'B', b'P',
    ];

    fn sample_gif_bytes() -> Vec<u8> {
        let mut out = Vec::new();
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut out);
            encoder
                .encode(img.as_raw(), 2, 2, image::ExtendedColorType::Rgba8)
                .expect("encode sample gif");
        }
        out
    }

    fn fast_client(base_url: String, report_url: String) -> MangaDex {
        MangaDex::with_timing(
            base_url,
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client")
        .with_report_url(report_url)
    }

    #[tokio::test]
    async fn get_json_retries_body_read_error_then_succeeds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);

        let task = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                hits_task.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                if attempt == 0 {
                    let partial = "HTTP/1.1 200 OK\r\nContent-Length: 200\r\nConnection: close\r\n\r\n{\"partial";
                    let _ = sock.write_all(partial.as_bytes()).await;
                    let _ = sock.shutdown().await;
                } else {
                    let body = r#"{"data":{"attributes":{"title":{"en":"Recovered"}}}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            }
        });

        let client = MangaDex::with_timing(
            format!("http://{addr}"),
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client");

        let title = client
            .manga_title("08ff391a-7991-4c43-8741-531d7d0b2165")
            .await
            .expect("should recover after body read error");
        assert_eq!(title, "Recovered");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        task.await.expect("server task");
    }

    #[tokio::test]
    async fn get_json_does_not_retry_malformed_json() {
        let server = MockServer::start().await;
        let manga_id = "08ff391a-7991-4c43-8741-531d7d0b2165";

        Mock::given(method("GET"))
            .and(path(format!("/manga/{manga_id}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("{not valid json")
                    .insert_header("content-type", "application/json"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = MangaDex::with_timing(
            server.uri(),
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client");

        assert!(client.manga_title(manga_id).await.is_err());
    }

    #[tokio::test]
    async fn download_chapter_downloads_12_pages_in_order_detects_format_converts_gif_and_reports()
    {
        let api = MockServer::start().await;
        let img_srv = MockServer::start().await;
        let report_srv = MockServer::start().await;
        let chapter_id = "ch-12";
        let hash = "abc123";
        let gif = sample_gif_bytes();

        let data_names: Vec<String> = (1..=12).map(|i| format!("remote-{i}.unknown")).collect();

        Mock::given(method("GET"))
            .and(path(format!("/at-home/server/{chapter_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "baseUrl": img_srv.uri(),
                "chapter": {
                    "hash": hash,
                    "data": data_names,
                    "dataSaver": ["must-not-be-used.jpg"]
                }
            })))
            .expect(1)
            .mount(&api)
            .await;

        for i in 1..=12 {
            let (body, x_cache): (Vec<u8>, &str) = match i {
                1 => (PNG_BYTES.to_vec(), "HIT"),
                2 => (WEBP_BYTES.to_vec(), "MISS"),
                3 => (gif.clone(), "HIT-01"),
                _ => (JPEG_BYTES.to_vec(), "MISS"),
            };
            Mock::given(method("GET"))
                .and(path(format!("/data/{hash}/remote-{i}.unknown")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("X-Cache", x_cache)
                        .set_body_bytes(body),
                )
                .expect(1)
                .mount(&img_srv)
                .await;
        }

        Mock::given(method("POST"))
            .and(path("/report"))
            .respond_with(ResponseTemplate::new(200))
            .expect(12)
            .mount(&report_srv)
            .await;

        let dir = TempDir::new("12pages");
        let dest = dir.0.join("001");
        let client = fast_client(api.uri(), format!("{}/report", report_srv.uri()));

        let count = client
            .download_chapter(chapter_id, &dest)
            .await
            .expect("download 12 pages");
        assert_eq!(count, 12);

        let mut names: Vec<String> = std::fs::read_dir(&dest)
            .expect("read dest")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "001.png", "002.webp", "003.png", "004.jpg", "005.jpg", "006.jpg", "007.jpg",
                "008.jpg", "009.jpg", "010.jpg", "011.jpg", "012.jpg"
            ]
        );

        let converted_png = std::fs::read(dest.join("003.png")).expect("read converted gif");
        assert!(converted_png.starts_with(&PNG_BYTES[..8]));

        // Verify no Authorization header reached the image host.
        let img_reqs = img_srv.received_requests().await.expect("image requests");
        for req in img_reqs {
            assert!(!req.headers.contains_key("authorization"));
        }

        // Verify report payloads.
        let reports = report_srv.received_requests().await.expect("reports");
        let first_report: serde_json::Value =
            serde_json::from_slice(&reports[0].body).expect("report json");
        assert_eq!(
            first_report["url"],
            json!(format!("{}/data/{hash}/remote-1.unknown", img_srv.uri()))
        );
        assert_eq!(first_report["success"], json!(true));
        assert_eq!(first_report["bytes"], json!(PNG_BYTES.len()));
        assert!(first_report["duration"].as_u64().is_some());
        assert_eq!(first_report["cached"], json!(true));

        let second_report: serde_json::Value =
            serde_json::from_slice(&reports[1].body).expect("second report json");
        assert_eq!(second_report["cached"], json!(false));

        let third_report: serde_json::Value =
            serde_json::from_slice(&reports[2].body).expect("third report json");
        assert_eq!(third_report["cached"], json!(true));
    }

    #[tokio::test]
    async fn download_chapter_refreshes_base_url_on_403_and_404() {
        let api = MockServer::start().await;
        let stale_srv = MockServer::start().await;
        let fresh_srv = MockServer::start().await;
        let report_srv = MockServer::start().await;
        let chapter_id = "ch-refresh";
        let hash = "h1";

        let calls = Arc::new(AtomicUsize::new(0));
        let responder = SequenceResponder {
            calls: Arc::clone(&calls),
            responses: vec![
                ResponseTemplate::new(200).set_body_json(json!({
                    "baseUrl": stale_srv.uri(),
                    "chapter": { "hash": hash, "data": ["p1.jpg"], "dataSaver": [] }
                })),
                ResponseTemplate::new(200).set_body_json(json!({
                    "baseUrl": fresh_srv.uri(),
                    "chapter": { "hash": hash, "data": ["p1.jpg"], "dataSaver": [] }
                })),
            ],
        };

        Mock::given(method("GET"))
            .and(path(format!("/at-home/server/{chapter_id}")))
            .respond_with(responder)
            .expect(2)
            .mount(&api)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/data/{hash}/p1.jpg")))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&stale_srv)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/data/{hash}/p1.jpg")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(JPEG_BYTES.to_vec()))
            .expect(1)
            .mount(&fresh_srv)
            .await;

        Mock::given(method("POST"))
            .and(path("/report"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&report_srv)
            .await;

        let dir = TempDir::new("refresh");
        let dest = dir.0.join("001");
        let client = fast_client(api.uri(), format!("{}/report", report_srv.uri()));

        assert_eq!(
            client
                .download_chapter(chapter_id, &dest)
                .await
                .expect("should succeed after refresh"),
            1
        );
        assert!(dest.join("001.jpg").is_file());
    }

    #[tokio::test]
    async fn download_chapter_retries_truncated_image_and_cleans_stale_part() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let img_task = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                if attempt == 0 {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        JPEG_BYTES.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&JPEG_BYTES[..4]).await;
                    let _ = sock.shutdown().await;
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        JPEG_BYTES.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(JPEG_BYTES).await;
                    let _ = sock.shutdown().await;
                }
            }
        });

        let api = MockServer::start().await;
        let report_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/at-home/server/ch-trunc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "baseUrl": format!("http://{addr}"),
                "chapter": { "hash": "hh", "data": ["1.jpg"], "dataSaver": [] }
            })))
            .expect(1)
            .mount(&api)
            .await;
        Mock::given(method("POST"))
            .and(path("/report"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&report_srv)
            .await;

        let dir = TempDir::new("trunc");
        let dest = dir.0.join("010.5");
        let part = dir.0.join("010.5.part");
        std::fs::create_dir_all(&part).expect("create stale part");
        std::fs::write(part.join("stale.txt"), "old").expect("write stale");

        let client = fast_client(api.uri(), format!("{}/report", report_srv.uri()));
        assert_eq!(
            client
                .download_chapter("ch-trunc", &dest)
                .await
                .expect("download after truncated retry"),
            1
        );
        assert!(dest.join("001.jpg").is_file());
        assert!(!dest.join("stale.txt").exists());
        assert!(!part.exists());
        img_task.await.expect("image task");
    }

    #[tokio::test]
    async fn download_chapter_rejects_empty_list_and_existing_dest_and_leaves_no_dest_on_error() {
        let api = MockServer::start().await;
        let img_srv = MockServer::start().await;
        let report_srv = MockServer::start().await;

        // 1. Existing dest must fail without overwriting.
        let dir = TempDir::new("errors");
        let existing = dir.0.join("001");
        std::fs::create_dir_all(&existing).expect("create existing");
        std::fs::write(existing.join("keep.txt"), "original").expect("write keep");

        let client = fast_client(api.uri(), format!("{}/report", report_srv.uri()));
        assert!(client.download_chapter("ch-any", &existing).await.is_err());
        assert_eq!(
            std::fs::read_to_string(existing.join("keep.txt")).expect("read keep"),
            "original"
        );

        // 2. Empty data list must fail and leave no dest.
        Mock::given(method("GET"))
            .and(path("/at-home/server/ch-empty"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "baseUrl": img_srv.uri(),
                "chapter": { "hash": "hh", "data": [], "dataSaver": ["ignored.jpg"] }
            })))
            .expect(1)
            .mount(&api)
            .await;

        let empty_dest = dir.0.join("002");
        assert!(
            client
                .download_chapter("ch-empty", &empty_dest)
                .await
                .is_err()
        );
        assert!(!empty_dest.exists());

        // 3. Repeated 404 from image server must stop refreshing and leave no dest.
        Mock::given(method("GET"))
            .and(path("/at-home/server/ch-404"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "baseUrl": img_srv.uri(),
                "chapter": { "hash": "hh", "data": ["missing.jpg"], "dataSaver": [] }
            })))
            .mount(&api)
            .await;
        Mock::given(method("GET"))
            .and(path("/data/hh/missing.jpg"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&img_srv)
            .await;

        let missing_dest = dir.0.join("003");
        assert!(
            client
                .download_chapter("ch-404", &missing_dest)
                .await
                .is_err()
        );
        assert!(!missing_dest.exists());
    }

    #[tokio::test]
    async fn download_chapter_does_not_block_sequentially_on_slow_report_server() {
        let api = MockServer::start().await;
        let img_srv = MockServer::start().await;
        let report_srv = MockServer::start().await;
        let chapter_id = "ch-slow-report";
        let hash = "h-slow";
        let data_names: Vec<String> = (1..=5).map(|i| format!("{i}.jpg")).collect();

        Mock::given(method("GET"))
            .and(path(format!("/at-home/server/{chapter_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "baseUrl": img_srv.uri(),
                "chapter": { "hash": hash, "data": data_names, "dataSaver": [] }
            })))
            .expect(1)
            .mount(&api)
            .await;

        for i in 1..=5 {
            Mock::given(method("GET"))
                .and(path(format!("/data/{hash}/{i}.jpg")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(JPEG_BYTES.to_vec()))
                .expect(1)
                .mount(&img_srv)
                .await;
        }

        Mock::given(method("POST"))
            .and(path("/report"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
            .expect(5)
            .mount(&report_srv)
            .await;

        let dir = TempDir::new("slow-report");
        let dest = dir.0.join("001");
        let client = fast_client(api.uri(), format!("{}/report", report_srv.uri()));

        let start = Instant::now();
        let count = client
            .download_chapter(chapter_id, &dest)
            .await
            .expect("download with slow report server");
        let elapsed = start.elapsed();

        assert_eq!(count, 5);
        assert!(
            elapsed < Duration::from_secs(6),
            "reports should run in background (< 6s), got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn download_chapter_stops_reporting_after_522_and_still_succeeds() {
        let api = MockServer::start().await;
        let img_srv = MockServer::start().await;
        let report_srv = MockServer::start().await;
        let chapter_id = "ch-report-522";
        let hash = "h-522";
        let data_names: Vec<String> = (1..=6).map(|i| format!("{i}.jpg")).collect();

        Mock::given(method("GET"))
            .and(path(format!("/at-home/server/{chapter_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "baseUrl": img_srv.uri(),
                "chapter": { "hash": hash, "data": data_names, "dataSaver": [] }
            })))
            .expect(1)
            .mount(&api)
            .await;

        for i in 1..=6 {
            Mock::given(method("GET"))
                .and(path(format!("/data/{hash}/{i}.jpg")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(JPEG_BYTES.to_vec()))
                .expect(1)
                .mount(&img_srv)
                .await;
        }

        Mock::given(method("POST"))
            .and(path("/report"))
            .respond_with(ResponseTemplate::new(522))
            .mount(&report_srv)
            .await;

        let dir = TempDir::new("report-522");
        let dest = dir.0.join("001");
        let client = MangaDex::with_timing(
            api.uri(),
            Duration::from_millis(30),
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client")
        .with_report_url(format!("{}/report", report_srv.uri()));

        let count = client
            .download_chapter(chapter_id, &dest)
            .await
            .expect("download must succeed despite 522 report");
        assert_eq!(count, 6);

        let reports = report_srv.received_requests().await.expect("reports");
        assert!(
            reports.len() < 6,
            "expected reporting to stop after 522, got {} requests",
            reports.len()
        );
    }

    #[tokio::test]
    async fn search_sends_expected_query_params_and_parses_hits() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/manga"))
            .and(query_param("title", "nichiyoubi no ichigo"))
            .and(query_param("limit", "10"))
            .and(query_param("availableTranslatedLanguage[]", "en"))
            .and(query_param("order[relevance]", "desc"))
            .and(query_param("includes[]", "author"))
            .and(query_param("contentRating[]", "safe"))
            .and(query_param("contentRating[]", "suggestive"))
            .and(query_param("contentRating[]", "erotica"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "result": "ok",
                "data": [
                    {
                        "id": "08ff391a-7991-4c43-8741-531d7d0b2165",
                        "type": "manga",
                        "attributes": {
                            "title": { "en": "Ichigo-chan on Sundays" },
                            "year": 2022,
                            "status": "ongoing",
                            "availableTranslatedLanguages": ["en", "vi"]
                        },
                        "relationships": [
                            {
                                "id": "a1",
                                "type": "author",
                                "attributes": { "name": "Chichikaka Ike" }
                            }
                        ]
                    },
                    {
                        "id": "11111111-1111-1111-1111-111111111111",
                        "type": "manga",
                        "attributes": {
                            "title": { "ja-ro": "No En Title" },
                            "year": null,
                            "status": "completed",
                            "availableTranslatedLanguages": ["en"]
                        },
                        "relationships": []
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = MangaDex::with_timing(
            server.uri(),
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client");
        let hits = client
            .search("nichiyoubi no ichigo", 10)
            .await
            .expect("search hits");
        assert_eq!(
            hits,
            vec![
                MangaHit {
                    id: "08ff391a-7991-4c43-8741-531d7d0b2165".to_owned(),
                    title: "Ichigo-chan on Sundays".to_owned(),
                    author: Some("Chichikaka Ike".to_owned()),
                    year: Some(2022),
                    status: "ongoing".to_owned(),
                    has_vi: true,
                },
                MangaHit {
                    id: "11111111-1111-1111-1111-111111111111".to_owned(),
                    title: "No En Title".to_owned(),
                    author: None,
                    year: None,
                    status: "completed".to_owned(),
                    has_vi: false,
                }
            ]
        );
    }

    #[tokio::test]
    async fn search_handles_empty_results_unicode_special_chars_and_blank_query() {
        let server = MockServer::start().await;
        let query = "Re:Zero & Truyện Tiếng Việt?";

        Mock::given(method("GET"))
            .and(path("/manga"))
            .and(query_param("title", query))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "result": "ok",
                "data": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = MangaDex::with_timing(
            server.uri(),
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_secs(5),
        )
        .expect("build client");
        let empty = client.search(query, 10).await.expect("empty search");
        assert!(empty.is_empty());

        assert!(client.search("   ", 10).await.is_err());
    }

    #[test]
    fn same_chapter_number_matches_oneshot_keyword() {
        assert!(same_chapter_number(None, Some("oneshot")));
        assert!(same_chapter_number(Some(""), Some("ONESHOT")));
        assert!(!same_chapter_number(Some("1"), Some("oneshot")));
    }

    #[tokio::test]
    #[ignore]
    async fn live_download() {
        let chapter_id = std::env::var("MANGADEX_TEST_CHAPTER")
            .expect("MANGADEX_TEST_CHAPTER env var must be set");
        let out_dir = std::path::PathBuf::from(
            std::env::var("MANGADEX_TEST_OUT").expect("MANGADEX_TEST_OUT env var must be set"),
        );

        let client = MangaDex::new(DEFAULT_BASE_URL).expect("build MangaDex client");
        let count = client
            .download_chapter(&chapter_id, &out_dir)
            .await
            .expect("download live chapter");
        println!("Downloaded {count} pages to {}", out_dir.display());
    }
}

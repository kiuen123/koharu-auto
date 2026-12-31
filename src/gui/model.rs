use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::mangadex::{Chapter, SkipReason};
use crate::picker::SelectableChapter;
use crate::progress::{Progress, ProgressLevel};
use crate::state::{State, Status};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowKey {
    pub manga_id: String,
    pub chapter_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterRow {
    pub manga_id: String,
    pub manga_title: String,
    pub chapter_id: String,
    pub chapter_label: String,
    pub chapter_sort_key: Option<String>,
    pub page_count: usize,
    pub status: Option<Status>,
    pub status_label: &'static str,
    pub failure_step: Option<String>,
    pub failure_short: Option<String>,
    pub failure_full: Option<String>,
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KoharuHealth {
    Checking,
    Connected {
        project_id: String,
        page_count: usize,
    },
    Busy,
    NoProject,
    Disconnected {
        detail: String,
    },
}

impl KoharuHealth {
    pub fn status_text(&self) -> String {
        match self {
            Self::Checking => "Koharu: đang kiểm tra...".to_owned(),
            Self::Connected { page_count, .. } => {
                format!("Koharu: đã nối, project có {page_count} trang")
            }
            Self::Busy => "Koharu: đang bận".to_owned(),
            Self::NoProject => "Koharu: đã nối, chưa mở project".to_owned(),
            Self::Disconnected { .. } => "Koharu: chưa nối".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateFileStamp {
    pub exists: bool,
    pub len: u64,
    pub modified: Option<SystemTime>,
}

pub fn find_config_path(start_dir: &Path) -> Option<PathBuf> {
    let mut current = Some(start_dir);
    while let Some(dir) = current {
        let candidate = dir.join("config.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
        current = dir.parent();
    }
    None
}

pub fn status_label_vi(status: Status) -> &'static str {
    match status {
        Status::Pending => "Chưa tải",
        Status::Downloaded => "Đã tải",
        Status::Imported => "Đã nhập vào Koharu",
        Status::Translated => "Đã dịch chưa lưu",
        Status::Saved => "Đã dịch chờ duyệt",
        Status::Approved => "Đã duyệt",
        Status::Uploading => "Đang đăng",
        Status::Uploaded => "Đã đăng",
    }
}

pub fn shorten_error(message: &str, max_chars: usize) -> String {
    let normalized = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

pub fn build_rows(state: &State) -> Vec<ChapterRow> {
    let mut rows = Vec::new();
    for (manga_id, manga) in &state.mangas {
        for (chapter_id, entry) in &manga.chapters {
            let chapter_label = entry
                .chapter
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("oneshot")
                .to_owned();
            let (failure_step, failure_short, failure_full) = match &entry.failure {
                Some(f) => (
                    Some(f.step.clone()),
                    Some(shorten_error(&f.message, 56)),
                    Some(f.message.clone()),
                ),
                None => (None, None, None),
            };
            rows.push(ChapterRow {
                manga_id: manga_id.clone(),
                manga_title: manga.title.clone(),
                chapter_id: chapter_id.clone(),
                chapter_label,
                chapter_sort_key: entry.chapter.clone(),
                page_count: entry.page_count,
                status: Some(entry.status),
                status_label: status_label_vi(entry.status),
                failure_step,
                failure_short,
                failure_full,
                groups: Vec::new(),
            });
        }
    }

    rows.sort_by(|a, b| {
        a.manga_title
            .to_lowercase()
            .cmp(&b.manga_title.to_lowercase())
            .then_with(|| a.manga_id.cmp(&b.manga_id))
            .then_with(|| {
                crate::mangadex::compare_chapter_numbers(
                    a.chapter_sort_key.as_deref(),
                    b.chapter_sort_key.as_deref(),
                )
            })
            .then_with(|| a.chapter_id.cmp(&b.chapter_id))
    });
    rows
}

pub fn read_state_stamp(path: &Path) -> StateFileStamp {
    match std::fs::metadata(path) {
        Ok(meta) => StateFileStamp {
            exists: true,
            len: meta.len(),
            modified: meta.modified().ok(),
        },
        Err(_) => StateFileStamp {
            exists: false,
            len: 0,
            modified: None,
        },
    }
}

pub fn should_reload(last: Option<StateFileStamp>, current: StateFileStamp) -> bool {
    match last {
        None => true,
        Some(prev) => prev != current,
    }
}

pub fn classify_koharu_error(message: &str) -> KoharuHealth {
    if message.to_ascii_lowercase().contains("no project is open") {
        KoharuHealth::NoProject
    } else {
        KoharuHealth::Disconnected {
            detail: message.to_owned(),
        }
    }
}

pub fn classify_koharu_timeout(busy: bool, detail: &str) -> KoharuHealth {
    if busy {
        KoharuHealth::Busy
    } else {
        KoharuHealth::Disconnected {
            detail: detail.to_owned(),
        }
    }
}

pub fn can_select_row(status: Option<Status>) -> bool {
    match status {
        None => true,
        Some(st) => st < Status::Saved,
    }
}

pub fn koharu_ready(health: &KoharuHealth) -> bool {
    matches!(
        health,
        KoharuHealth::Connected { .. } | KoharuHealth::NoProject
    )
}

pub fn can_translate(selected_count: usize, worker_busy: bool, health: &KoharuHealth) -> bool {
    selected_count > 0 && !worker_busy && koharu_ready(health)
}

pub fn can_approve(status: Option<Status>, worker_busy: bool, health: &KoharuHealth) -> bool {
    matches!(status, Some(Status::Saved | Status::Approved)) && !worker_busy && koharu_ready(health)
}

pub fn chapter_dirs(
    library_dir: &Path,
    state: &State,
    manga_id: &str,
    chapter_id: &str,
) -> Option<(PathBuf, PathBuf)> {
    let manga = state.mangas.get(manga_id)?;
    let entry = manga.chapters.get(chapter_id)?;
    let en = crate::library::chapter_path(library_dir, &manga.dir, "en", &entry.dir);
    let vi = crate::library::chapter_path(library_dir, &manga.dir, "vi", &entry.dir);
    Some((en, vi))
}

pub fn should_apply_request(latest_req_id: u64, event_req_id: u64) -> bool {
    latest_req_id == event_req_id
}

pub fn format_log_line(event: &Progress) -> String {
    let level_tag = match event.level {
        ProgressLevel::Info => "[Thông tin]",
        ProgressLevel::Warning => "[Cảnh báo]",
        ProgressLevel::Error => "[Lỗi]",
    };
    format!("{level_tag} {}", event.message)
}

pub fn skip_reason_vi(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::NoEnglish => "Không có bản tiếng Anh",
        SkipReason::ExternalOnly => "Chỉ có link ngoài",
        SkipReason::Unavailable => "Không khả dụng",
    }
}

pub fn build_scanned_rows(
    manga_id: &str,
    manga_title: &str,
    selectable: &[SelectableChapter],
    state: &State,
) -> Vec<ChapterRow> {
    let mut rows = Vec::new();
    let manga_state = state.mangas.get(manga_id);

    // 1. State entries always take priority (deduped against scanned items below).
    if let Some(manga) = manga_state {
        for (ch_id, entry) in &manga.chapters {
            let chapter_label = entry
                .chapter
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("oneshot")
                .to_owned();
            let (failure_step, failure_short, failure_full) = match &entry.failure {
                Some(f) => (
                    Some(f.step.clone()),
                    Some(shorten_error(&f.message, 56)),
                    Some(f.message.clone()),
                ),
                None => (None, None, None),
            };
            let scan_match = selectable
                .iter()
                .find(|item| item.chapter.id == *ch_id)
                .or_else(|| {
                    selectable.iter().find(|item| {
                        crate::mangadex::same_chapter_number(
                            item.chapter.chapter.as_deref(),
                            entry.chapter.as_deref(),
                        )
                    })
                });
            let groups = scan_match
                .map(|item| item.chapter.groups.clone())
                .unwrap_or_default();
            let page_count = if entry.page_count > 0 {
                entry.page_count
            } else {
                scan_match.map_or(0, |item| item.chapter.pages)
            };
            rows.push(ChapterRow {
                manga_id: manga_id.to_owned(),
                manga_title: manga.title.clone(),
                chapter_id: ch_id.clone(),
                chapter_label,
                chapter_sort_key: entry.chapter.clone(),
                page_count,
                status: Some(entry.status),
                status_label: status_label_vi(entry.status),
                failure_step,
                failure_short,
                failure_full,
                groups,
            });
        }
    }

    // 2. Add scanned items that have no matching state entry by ID or chapter number.
    for item in selectable {
        let ch = &item.chapter;
        let already_present = rows.iter().any(|r| {
            r.chapter_id == ch.id
                || crate::mangadex::same_chapter_number(
                    r.chapter_sort_key.as_deref(),
                    ch.chapter.as_deref(),
                )
        });
        if already_present {
            continue;
        }
        let chapter_label = ch
            .chapter
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("oneshot")
            .to_owned();
        let status_label = match item.state_status {
            Some(st) => status_label_vi(st),
            None => "Chưa dịch",
        };
        rows.push(ChapterRow {
            manga_id: manga_id.to_owned(),
            manga_title: manga_title.to_owned(),
            chapter_id: ch.id.clone(),
            chapter_label,
            chapter_sort_key: ch.chapter.clone(),
            page_count: ch.pages,
            status: item.state_status,
            status_label,
            failure_step: item.failure_step.clone(),
            failure_short: None,
            failure_full: None,
            groups: ch.groups.clone(),
        });
    }

    rows.sort_by(|a, b| {
        crate::mangadex::compare_chapter_numbers(
            a.chapter_sort_key.as_deref(),
            b.chapter_sort_key.as_deref(),
        )
        .then_with(|| a.chapter_id.cmp(&b.chapter_id))
    });
    rows
}

pub fn apply_quick_selection(input: &str, rows: &[ChapterRow]) -> anyhow::Result<Vec<RowKey>> {
    let selectable_chapters: Vec<Chapter> = rows
        .iter()
        .filter(|r| can_select_row(r.status))
        .map(|r| Chapter {
            id: r.chapter_id.clone(),
            volume: None,
            chapter: r.chapter_sort_key.clone(),
            title: None,
            language: "en".to_owned(),
            pages: r.page_count,
            external_url: None,
            is_unavailable: false,
            groups: r.groups.clone(),
        })
        .collect();

    let chosen = crate::picker::parse_chapter_selection(input, &selectable_chapters)?;
    let chosen_ids: std::collections::BTreeSet<&str> =
        chosen.iter().map(|c| c.id.as_str()).collect();
    let keys = rows
        .iter()
        .filter(|r| can_select_row(r.status) && chosen_ids.contains(r.chapter_id.as_str()))
        .map(|r| RowKey {
            manga_id: r.manga_id.clone(),
            chapter_id: r.chapter_id.clone(),
        })
        .collect();
    Ok(keys)
}

pub const TABLE_SPACING_X: f32 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableColumnWidths {
    pub check: f32,
    pub title: f32,
    pub chapter: f32,
    pub pages: f32,
    pub status: f32,
    pub error: f32,
    pub actions: f32,
}

impl TableColumnWidths {
    pub fn total(&self, spacing_x: f32) -> f32 {
        self.check
            + self.title
            + self.chapter
            + self.pages
            + self.status
            + self.error
            + self.actions
            + spacing_x * 6.0
    }
}

pub fn compute_table_column_widths(table_width: f32, spacing_x: f32) -> TableColumnWidths {
    let gap_total = spacing_x * 6.0;
    let (check, chapter, pages, status, actions) = if table_width >= 760.0 {
        (38.0, 48.0, 46.0, 136.0, 256.0)
    } else {
        (34.0, 38.0, 40.0, 100.0, 176.0)
    };
    let fixed = check + chapter + pages + status + actions + gap_total;
    let flex = (table_width - fixed).max(100.0);
    let title = (flex * 0.45).max(50.0);
    let error = (flex - title).max(50.0);
    TableColumnWidths {
        check,
        title,
        chapter,
        pages,
        status,
        error,
        actions,
    }
}

pub fn checkbox_access_label(chapter_label: &str) -> String {
    format!("Chọn tập {chapter_label}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SummaryCounts {
    pub total: usize,
    pub need_translate: usize,
    pub waiting_review: usize,
    pub errors: usize,
}

pub fn compute_summary_counts(rows: &[ChapterRow]) -> SummaryCounts {
    let mut counts = SummaryCounts {
        total: rows.len(),
        ..SummaryCounts::default()
    };
    for row in rows {
        if can_select_row(row.status) {
            counts.need_translate += 1;
        }
        if row.status == Some(Status::Saved) {
            counts.waiting_review += 1;
        }
        if row.failure_full.is_some() {
            counts.errors += 1;
        }
    }
    counts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Muted,
    Primary,
    Accent,
}

pub fn status_tone(status: Option<Status>, has_failure: bool) -> StatusTone {
    if has_failure {
        return StatusTone::Accent;
    }
    match status {
        None | Some(Status::Pending) => StatusTone::Muted,
        Some(Status::Saved) => StatusTone::Accent,
        Some(Status::Downloaded)
        | Some(Status::Imported)
        | Some(Status::Translated)
        | Some(Status::Approved)
        | Some(Status::Uploading)
        | Some(Status::Uploaded) => StatusTone::Primary,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseRequestAction {
    CloseNow,
    AskConfirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDialogChoice {
    StopAndClose,
    Stay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CloseState {
    pub show_confirm: bool,
    pub stop_requested: bool,
    pub close_when_idle: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseChoiceResult {
    pub state: CloseState,
    pub send_cancel: bool,
}

pub fn decide_close_request(is_running: bool, close_when_idle: bool) -> CloseRequestAction {
    if is_running && !close_when_idle {
        CloseRequestAction::AskConfirm
    } else {
        CloseRequestAction::CloseNow
    }
}

pub fn apply_close_choice(current: CloseState, choice: CloseDialogChoice) -> CloseChoiceResult {
    match choice {
        CloseDialogChoice::StopAndClose => CloseChoiceResult {
            state: CloseState {
                show_confirm: false,
                stop_requested: true,
                close_when_idle: true,
            },
            send_cancel: true,
        },
        CloseDialogChoice::Stay => CloseChoiceResult {
            state: CloseState {
                show_confirm: false,
                stop_requested: current.stop_requested,
                close_when_idle: current.close_when_idle,
            },
            send_cancel: false,
        },
    }
}

pub fn on_worker_finished(current: CloseState) -> (CloseState, bool) {
    if current.close_when_idle {
        (
            CloseState {
                show_confirm: false,
                stop_requested: false,
                close_when_idle: false,
            },
            true,
        )
    } else {
        (
            CloseState {
                stop_requested: false,
                ..current
            },
            false,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::state::{ChapterEntry, Failure, MangaEntry};

    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let id = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "koharu-auto-gui-model-{label}-{}-{id}",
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

    fn entry(
        chapter: Option<&str>,
        status: Status,
        pages: usize,
        failure: Option<(&str, &str)>,
    ) -> ChapterEntry {
        ChapterEntry {
            chapter: chapter.map(str::to_owned),
            dir: "dir".to_owned(),
            status,
            failure: failure.map(|(step, msg)| Failure {
                step: step.to_owned(),
                message: msg.to_owned(),
            }),
            failed_pages: Vec::new(),
            page_count: pages,
            project_file: None,
            project_id: None,
            pages_before: None,
            page_ids: Vec::new(),
        }
    }

    #[test]
    fn find_config_path_walks_up_parent_dirs() {
        let root = TempDir::new("find-cfg");
        let nested = root.0.join("target").join("debug");
        fs::create_dir_all(&nested).expect("create nested");
        let cfg = root.0.join("config.toml");
        fs::write(&cfg, "").expect("write cfg");

        assert_eq!(find_config_path(&nested), Some(cfg));

        let empty = TempDir::new("find-cfg-none");
        let deep = empty.0.join("a").join("b");
        fs::create_dir_all(&deep).expect("create deep");
        // Walk stops at temp dir ancestor; assuming no config.toml in temp ancestors.
        if find_config_path(&deep).is_some_and(|p| p.starts_with(&empty.0)) {
            panic!("should not find config inside empty temp dir");
        }
    }

    #[test]
    fn status_label_vi_matches_exact_vietnamese_labels() {
        let cases = [
            (Status::Pending, "Chưa tải"),
            (Status::Downloaded, "Đã tải"),
            (Status::Imported, "Đã nhập vào Koharu"),
            (Status::Translated, "Đã dịch chưa lưu"),
            (Status::Saved, "Đã dịch chờ duyệt"),
            (Status::Approved, "Đã duyệt"),
            (Status::Uploading, "Đang đăng"),
            (Status::Uploaded, "Đã đăng"),
        ];
        for (status, expected) in cases {
            assert_eq!(status_label_vi(status), expected, "status {status:?}");
        }
    }

    #[test]
    fn shorten_error_collapses_whitespace_and_truncates_unicode_safely() {
        assert_eq!(shorten_error("lỗi   nhẹ\nngắn", 40), "lỗi nhẹ ngắn");
        let long = "Đây là một thông báo lỗi tiếng Việt rất dài về trang số 1 trong Koharu.";
        let short = shorten_error(long, 20);
        assert!(short.ends_with("..."), "got: {short}");
        assert!(short.chars().count() <= 23, "got: {short}");
    }

    #[test]
    fn build_rows_sorts_chapters_numerically_and_maps_failures() {
        let mut chapters = BTreeMap::new();
        chapters.insert("c10".to_owned(), entry(Some("10"), Status::Saved, 20, None));
        chapters.insert(
            "c2".to_owned(),
            entry(
                Some("2"),
                Status::Imported,
                14,
                Some(("translate", "Lỗi   rất dài\nchi tiết đầy đủ ở đây")),
            ),
        );
        chapters.insert(
            "c25-5".to_owned(),
            entry(Some("25.5"), Status::Downloaded, 8, None),
        );
        chapters.insert(
            "c25".to_owned(),
            entry(Some("25"), Status::Pending, 0, None),
        );
        chapters.insert("c-os".to_owned(), entry(None, Status::Approved, 30, None));

        let mut mangas = BTreeMap::new();
        mangas.insert(
            "m1".to_owned(),
            MangaEntry {
                title: "Ichigo".to_owned(),
                dir: "Ichigo".to_owned(),
                chapters,
            },
        );
        let state = State { mangas };

        let rows = build_rows(&state);
        assert_eq!(
            rows.iter()
                .map(|r| r.chapter_label.as_str())
                .collect::<Vec<_>>(),
            vec!["2", "10", "25", "25.5", "oneshot"]
        );
        assert_eq!(rows[0].status_label, "Đã nhập vào Koharu");
        assert_eq!(rows[0].failure_step.as_deref(), Some("translate"));
        assert!(rows[0].failure_short.is_some());
        assert_eq!(
            rows[0].failure_full.as_deref(),
            Some("Lỗi   rất dài\nchi tiết đầy đủ ở đây")
        );
        assert_eq!(rows[4].status_label, "Đã duyệt");
    }

    #[test]
    fn state_stamp_and_should_reload_detect_changes() {
        let dir = TempDir::new("stamp");
        let path = dir.0.join("state.json");

        let s0 = read_state_stamp(&path);
        assert!(!s0.exists);
        assert!(should_reload(None, s0));
        assert!(!should_reload(Some(s0), s0));

        fs::write(&path, "{}").expect("write");
        let s1 = read_state_stamp(&path);
        assert!(s1.exists);
        assert!(should_reload(Some(s0), s1));
        assert!(!should_reload(Some(s1), s1));

        fs::write(&path, "{\"mangas\":{}}").expect("update");
        let s2 = read_state_stamp(&path);
        assert!(should_reload(Some(s1), s2));
    }

    #[test]
    fn koharu_health_status_text_and_error_classification() {
        assert!(
            KoharuHealth::Checking
                .status_text()
                .contains("đang kiểm tra")
        );
        let connected = KoharuHealth::Connected {
            project_id: "secret-proj-uuid".to_owned(),
            page_count: 36,
        }
        .status_text();
        assert_eq!(connected, "Koharu: đã nối, project có 36 trang");
        assert!(!connected.contains("secret-proj-uuid"));
        assert_eq!(KoharuHealth::Busy.status_text(), "Koharu: đang bận");
        assert!(
            KoharuHealth::NoProject
                .status_text()
                .contains("chưa mở project")
        );
        assert!(
            KoharuHealth::Disconnected {
                detail: "refused".to_owned(),
            }
            .status_text()
            .contains("chưa nối")
        );

        assert_eq!(
            classify_koharu_error("Koharu chưa mở project nào (no project is open)"),
            KoharuHealth::NoProject
        );
        assert!(matches!(
            classify_koharu_error("connection refused"),
            KoharuHealth::Disconnected { .. }
        ));
        assert_eq!(classify_koharu_timeout(true, "timeout"), KoharuHealth::Busy);
        assert!(matches!(
            classify_koharu_timeout(false, "timeout"),
            KoharuHealth::Disconnected { .. }
        ));
    }

    #[test]
    fn selection_and_translate_guards_work() {
        assert!(can_select_row(None));
        assert!(can_select_row(Some(Status::Pending)));
        assert!(can_select_row(Some(Status::Imported)));
        assert!(!can_select_row(Some(Status::Saved)));
        assert!(!can_select_row(Some(Status::Approved)));
        assert!(!can_select_row(Some(Status::Uploading)));
        assert!(!can_select_row(Some(Status::Uploaded)));

        let connected = KoharuHealth::Connected {
            project_id: "p".to_owned(),
            page_count: 10,
        };
        let disconnected = KoharuHealth::Disconnected {
            detail: "off".to_owned(),
        };

        assert!(koharu_ready(&connected));
        assert!(koharu_ready(&KoharuHealth::NoProject));
        assert!(!koharu_ready(&KoharuHealth::Checking));
        assert!(!koharu_ready(&KoharuHealth::Busy));
        assert!(!koharu_ready(&disconnected));

        assert!(can_translate(2, false, &connected));
        assert!(can_translate(2, false, &KoharuHealth::NoProject));
        assert!(!can_translate(0, false, &connected));
        assert!(!can_translate(2, true, &connected));
        assert!(!can_translate(2, false, &KoharuHealth::Checking));
        assert!(!can_translate(2, false, &KoharuHealth::Busy));
        assert!(!can_translate(2, false, &disconnected));

        assert!(can_approve(Some(Status::Saved), false, &connected));
        assert!(can_approve(
            Some(Status::Approved),
            false,
            &KoharuHealth::NoProject
        ));
        assert!(!can_approve(Some(Status::Imported), false, &connected));
        assert!(!can_approve(
            Some(Status::Saved),
            true,
            &KoharuHealth::NoProject
        ));
        assert!(!can_approve(
            Some(Status::Saved),
            false,
            &KoharuHealth::Checking
        ));
        assert!(!can_approve(Some(Status::Saved), false, &KoharuHealth::Busy));
        assert!(!can_approve(Some(Status::Saved), false, &disconnected));

        assert!(should_apply_request(5, 5));
        assert!(!should_apply_request(5, 4));
    }

    #[test]
    fn format_log_line_and_skip_reason_are_explicit_text() {
        assert!(
            format_log_line(&Progress::info(Some("1"), None, "đang tải")).contains("[Thông tin]")
        );
        assert!(
            format_log_line(&Progress::warning(Some("1"), None, "không có chữ"))
                .contains("[Cảnh báo]")
        );
        assert!(format_log_line(&Progress::error(Some("1"), None, "hỏng")).contains("[Lỗi]"));

        assert_eq!(
            skip_reason_vi(SkipReason::NoEnglish),
            "Không có bản tiếng Anh"
        );
        assert_eq!(
            skip_reason_vi(SkipReason::ExternalOnly),
            "Chỉ có link ngoài"
        );
        assert_eq!(skip_reason_vi(SkipReason::Unavailable), "Không khả dụng");
    }

    #[test]
    fn build_scanned_rows_and_quick_selection_reuse_picker_logic() {
        let mut chapters = BTreeMap::new();
        chapters.insert("c23".to_owned(), entry(Some("23"), Status::Saved, 14, None));
        chapters.insert(
            "c24".to_owned(),
            entry(
                Some("24"),
                Status::Imported,
                12,
                Some(("translate", "lỗi trang 1")),
            ),
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            "m1".to_owned(),
            MangaEntry {
                title: "Ichigo".to_owned(),
                dir: "Ichigo".to_owned(),
                chapters,
            },
        );
        let state = State { mangas };

        let selectable = vec![
            SelectableChapter {
                chapter: Chapter {
                    id: "c24".to_owned(),
                    volume: None,
                    chapter: Some("24".to_owned()),
                    title: None,
                    language: "en".to_owned(),
                    pages: 12,
                    external_url: None,
                    is_unavailable: false,
                    groups: vec!["Group A".to_owned()],
                },
                state_status: Some(Status::Imported),
                failure_step: Some("translate".to_owned()),
            },
            SelectableChapter {
                chapter: Chapter {
                    id: "c25".to_owned(),
                    volume: None,
                    chapter: Some("25".to_owned()),
                    title: None,
                    language: "en".to_owned(),
                    pages: 16,
                    external_url: None,
                    is_unavailable: false,
                    groups: vec!["Group B".to_owned()],
                },
                state_status: None,
                failure_step: None,
            },
            SelectableChapter {
                chapter: Chapter {
                    id: "c25-5".to_owned(),
                    volume: None,
                    chapter: Some("25.5".to_owned()),
                    title: None,
                    language: "en".to_owned(),
                    pages: 6,
                    external_url: None,
                    is_unavailable: false,
                    groups: Vec::new(),
                },
                state_status: None,
                failure_step: None,
            },
        ];

        let rows = build_scanned_rows("m1", "Ichigo", &selectable, &state);
        assert_eq!(
            rows.iter()
                .map(|r| (r.chapter_label.as_str(), r.status_label))
                .collect::<Vec<_>>(),
            vec![
                ("23", "Đã dịch chờ duyệt"),
                ("24", "Đã nhập vào Koharu"),
                ("25", "Chưa dịch"),
                ("25.5", "Chưa dịch"),
            ]
        );
        assert_eq!(rows[1].failure_step.as_deref(), Some("translate"));
        assert_eq!(rows[1].groups, vec!["Group A"]);

        let picked = apply_quick_selection("25-26", &rows).expect("quick select");
        assert_eq!(
            picked,
            vec![
                RowKey {
                    manga_id: "m1".to_owned(),
                    chapter_id: "c25".to_owned(),
                },
                RowKey {
                    manga_id: "m1".to_owned(),
                    chapter_id: "c25-5".to_owned(),
                },
            ]
        );
        assert!(apply_quick_selection("23", &rows).is_err());
    }

    #[test]
    fn build_scanned_rows_deduplicates_by_id_and_chapter_number_preferring_state() {
        let mut chapters = BTreeMap::new();
        // Same ID "c9-5" as scanned entry, now Saved in state -> single row, state wins.
        chapters.insert(
            "c9-5".to_owned(),
            entry(Some("9.5"), Status::Saved, 12, None),
        );
        // Different ID "c10-state" but same chapter number ("010" == "10") -> single row, state wins.
        chapters.insert(
            "c10-state".to_owned(),
            entry(Some("010"), Status::Approved, 18, None),
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            "m1".to_owned(),
            MangaEntry {
                title: "Ichigo".to_owned(),
                dir: "Ichigo".to_owned(),
                chapters,
            },
        );
        let state = State { mangas };

        let selectable = vec![
            SelectableChapter {
                chapter: Chapter {
                    id: "c9-5".to_owned(),
                    volume: None,
                    chapter: Some("9.5".to_owned()),
                    title: None,
                    language: "en".to_owned(),
                    pages: 99,
                    external_url: None,
                    is_unavailable: false,
                    groups: vec!["ScanGroup".to_owned()],
                },
                state_status: None,
                failure_step: None,
            },
            SelectableChapter {
                chapter: Chapter {
                    id: "c10-feed".to_owned(),
                    volume: None,
                    chapter: Some("10".to_owned()),
                    title: None,
                    language: "en".to_owned(),
                    pages: 20,
                    external_url: None,
                    is_unavailable: false,
                    groups: vec!["Other".to_owned()],
                },
                state_status: None,
                failure_step: None,
            },
        ];

        let rows = build_scanned_rows("m1", "Ichigo", &selectable, &state);
        assert_eq!(rows.len(), 2, "must not duplicate chapters: {rows:?}");
        assert_eq!(rows[0].chapter_label, "9.5");
        assert_eq!(rows[0].status, Some(Status::Saved));
        assert_eq!(rows[0].page_count, 12);
        assert_eq!(rows[0].groups, vec!["ScanGroup"]);
        assert_eq!(rows[1].chapter_id, "c10-state");
        assert_eq!(rows[1].status, Some(Status::Approved));
        assert_eq!(rows[1].page_count, 18);
        assert_eq!(rows[1].groups, vec!["Other"]);
    }

    #[test]
    fn table_column_widths_fill_wide_window_and_fit_640_window() {
        let spacing = TABLE_SPACING_X;

        // Wide window (1000px minus margins/scrollbar ~ 956px).
        let wide = compute_table_column_widths(956.0, spacing);
        assert!(
            (wide.total(spacing) - 956.0).abs() < 0.01,
            "wide total={} expected=956.0",
            wide.total(spacing)
        );
        assert!(wide.title > 150.0, "wide title={}", wide.title);
        assert!(wide.error > 180.0, "wide error={}", wide.error);
        assert!(wide.actions >= 236.0, "wide actions={}", wide.actions);

        // Even wider window gives extra room to title and error.
        let wider = compute_table_column_widths(1200.0, spacing);
        assert!((wider.total(spacing) - 1200.0).abs() < 0.01);
        assert!(wider.title > wide.title);
        assert!(wider.error > wide.error);

        // Narrow 640px window (minus 32px margins and ~12px scrollbar ~ 596px).
        let narrow = compute_table_column_widths(596.0, spacing);
        assert!(
            narrow.total(spacing) <= 596.01,
            "narrow total={} overflows 596px",
            narrow.total(spacing)
        );
        assert!(narrow.actions >= 170.0, "narrow actions={}", narrow.actions);
        assert!(narrow.title >= 50.0);
        assert!(narrow.error >= 50.0);
    }

    #[test]
    fn checkbox_access_label_includes_chapter_number() {
        assert_eq!(checkbox_access_label("23"), "Chọn tập 23");
        assert_eq!(checkbox_access_label("9.5"), "Chọn tập 9.5");
        assert_eq!(checkbox_access_label("oneshot"), "Chọn tập oneshot");
    }

    #[test]
    fn close_decision_handles_idle_running_stop_and_stay() {
        // Idle -> close immediately.
        assert_eq!(
            decide_close_request(false, false),
            CloseRequestAction::CloseNow
        );

        // Translating or approving -> ask confirmation.
        assert_eq!(
            decide_close_request(true, false),
            CloseRequestAction::AskConfirm
        );

        // Already waiting for cancel to finish -> allow immediate close if user closes again.
        assert_eq!(
            decide_close_request(true, true),
            CloseRequestAction::CloseNow
        );

        // Choosing Stay leaves stop_requested / close_when_idle untouched.
        let before_stay = CloseState {
            show_confirm: true,
            stop_requested: false,
            close_when_idle: false,
        };
        let stayed = apply_close_choice(before_stay, CloseDialogChoice::Stay);
        assert!(!stayed.send_cancel);
        assert!(!stayed.state.show_confirm);
        assert!(!stayed.state.stop_requested);
        assert!(!stayed.state.close_when_idle);

        // Choosing StopAndClose requests cancel and marks close_when_idle.
        let stopped = apply_close_choice(before_stay, CloseDialogChoice::StopAndClose);
        assert!(stopped.send_cancel);
        assert!(!stopped.state.show_confirm);
        assert!(stopped.state.stop_requested);
        assert!(stopped.state.close_when_idle);

        // Worker finishing while close_when_idle is true triggers close and resets flags.
        let (after_finish, should_close) = on_worker_finished(stopped.state);
        assert!(should_close);
        assert!(!after_finish.close_when_idle);
        assert!(!after_finish.stop_requested);

        // Worker finishing without close_when_idle does not close window.
        let (normal_after, normal_close) = on_worker_finished(CloseState {
            show_confirm: false,
            stop_requested: true,
            close_when_idle: false,
        });
        assert!(!normal_close);
        assert!(!normal_after.stop_requested);
    }

    #[test]
    fn compute_summary_counts_aggregates_total_pending_review_and_errors() {
        let rows = vec![
            ChapterRow {
                manga_id: "m1".to_owned(),
                manga_title: "A".to_owned(),
                chapter_id: "c1".to_owned(),
                chapter_label: "1".to_owned(),
                chapter_sort_key: Some("1".to_owned()),
                page_count: 10,
                status: None,
                status_label: "Chưa dịch",
                failure_step: None,
                failure_short: None,
                failure_full: None,
                groups: Vec::new(),
            },
            ChapterRow {
                manga_id: "m1".to_owned(),
                manga_title: "A".to_owned(),
                chapter_id: "c2".to_owned(),
                chapter_label: "2".to_owned(),
                chapter_sort_key: Some("2".to_owned()),
                page_count: 12,
                status: Some(Status::Imported),
                status_label: "Đã nhập vào Koharu",
                failure_step: Some("translate".to_owned()),
                failure_short: Some("lỗi".to_owned()),
                failure_full: Some("lỗi chi tiết".to_owned()),
                groups: Vec::new(),
            },
            ChapterRow {
                manga_id: "m1".to_owned(),
                manga_title: "A".to_owned(),
                chapter_id: "c3".to_owned(),
                chapter_label: "3".to_owned(),
                chapter_sort_key: Some("3".to_owned()),
                page_count: 14,
                status: Some(Status::Saved),
                status_label: "Đã dịch chờ duyệt",
                failure_step: None,
                failure_short: None,
                failure_full: None,
                groups: Vec::new(),
            },
            ChapterRow {
                manga_id: "m1".to_owned(),
                manga_title: "A".to_owned(),
                chapter_id: "c4".to_owned(),
                chapter_label: "4".to_owned(),
                chapter_sort_key: Some("4".to_owned()),
                page_count: 16,
                status: Some(Status::Approved),
                status_label: "Đã duyệt",
                failure_step: None,
                failure_short: None,
                failure_full: None,
                groups: Vec::new(),
            },
        ];

        let counts = compute_summary_counts(&rows);
        assert_eq!(
            counts,
            SummaryCounts {
                total: 4,
                need_translate: 2,
                waiting_review: 1,
                errors: 1,
            }
        );
    }

    #[test]
    fn status_tone_maps_errors_review_done_and_pending() {
        assert_eq!(status_tone(None, false), StatusTone::Muted);
        assert_eq!(status_tone(Some(Status::Pending), false), StatusTone::Muted);
        assert_eq!(
            status_tone(Some(Status::Imported), true),
            StatusTone::Accent
        );
        assert_eq!(status_tone(Some(Status::Saved), false), StatusTone::Accent);
        assert_eq!(
            status_tone(Some(Status::Approved), false),
            StatusTone::Primary
        );
        assert_eq!(
            status_tone(Some(Status::Uploaded), false),
            StatusTone::Primary
        );
    }
}

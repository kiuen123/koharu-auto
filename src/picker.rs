use std::collections::BTreeSet;
use std::future::Future;
use std::io::{BufRead, Write};

use crate::mangadex::{self, Chapter, MangaDex, MangaHit};
use crate::state::{MangaEntry, State, Status};

pub const DEFAULT_SEARCH_LIMIT: usize = 10;

pub trait SearchApi: Send + Sync {
    fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> impl Future<Output = anyhow::Result<Vec<MangaHit>>> + Send;
    fn manga_title(&self, manga_id: &str) -> impl Future<Output = anyhow::Result<String>> + Send;
    fn feed(&self, manga_id: &str) -> impl Future<Output = anyhow::Result<Vec<Chapter>>> + Send;
}

impl SearchApi for MangaDex {
    async fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<MangaHit>> {
        self.search(query, limit).await
    }

    async fn manga_title(&self, manga_id: &str) -> anyhow::Result<String> {
        self.manga_title(manga_id).await
    }

    async fn feed(&self, manga_id: &str) -> anyhow::Result<Vec<Chapter>> {
        self.feed(manga_id).await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectableChapter {
    pub chapter: Chapter,
    pub state_status: Option<Status>,
    pub failure_step: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickOutcome {
    ListedOnly,
    Cancelled,
    Selected {
        manga_id: String,
        chapters: Vec<String>,
    },
}

pub fn build_selectable_chapters(
    missing: &[Chapter],
    feed: &[Chapter],
    manga_state: Option<&MangaEntry>,
) -> Vec<SelectableChapter> {
    let mut items = Vec::new();

    if let Some(manga) = manga_state {
        for (ch_id, entry) in &manga.chapters {
            if entry.status >= Status::Saved {
                continue;
            }
            let feed_match = feed.iter().find(|c| &c.id == ch_id);
            let pages = if entry.page_count > 0 {
                entry.page_count
            } else {
                feed_match.map_or(0, |c| c.pages)
            };
            let (volume, title, groups) = match feed_match {
                Some(fc) => (fc.volume.clone(), fc.title.clone(), fc.groups.clone()),
                None => (None, None, Vec::new()),
            };
            items.push(SelectableChapter {
                chapter: Chapter {
                    id: ch_id.clone(),
                    volume,
                    chapter: entry.chapter.clone(),
                    title,
                    language: "en".to_owned(),
                    pages,
                    external_url: None,
                    is_unavailable: false,
                    groups,
                },
                state_status: Some(entry.status),
                failure_step: entry.failure.as_ref().map(|f| f.step.clone()),
            });
        }
    }

    for ch in missing {
        let in_state = manga_state.is_some_and(|manga| {
            manga.chapters.contains_key(&ch.id)
                || manga.chapters.values().any(|e| {
                    mangadex::same_chapter_number(e.chapter.as_deref(), ch.chapter.as_deref())
                })
        });
        if in_state {
            continue;
        }
        items.push(SelectableChapter {
            chapter: ch.clone(),
            state_status: None,
            failure_step: None,
        });
    }

    items.sort_by(|a, b| {
        mangadex::compare_chapter_numbers(
            a.chapter.chapter.as_deref(),
            b.chapter.chapter.as_deref(),
        )
    });
    items
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Decimal {
    int_part: String,
    frac_part: String,
}

impl Decimal {
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }
        let (int_raw, frac_raw) = match s.split_once('.') {
            Some((i, f)) => {
                if f.is_empty() || f.contains('.') {
                    return None;
                }
                (i, f)
            }
            None => (s, ""),
        };
        if int_raw.is_empty()
            || !int_raw.bytes().all(|b| b.is_ascii_digit())
            || !frac_raw.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let stripped = int_raw.trim_start_matches('0');
        let int_part = if stripped.is_empty() { "0" } else { stripped }.to_owned();
        let frac_part = frac_raw.trim_end_matches('0').to_owned();
        Some(Self {
            int_part,
            frac_part,
        })
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.int_part
            .len()
            .cmp(&other.int_part.len())
            .then_with(|| self.int_part.cmp(&other.int_part))
            .then_with(|| self.frac_part.cmp(&other.frac_part))
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

pub fn parse_chapter_selection(input: &str, chapters: &[Chapter]) -> anyhow::Result<Vec<Chapter>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Chưa nhập tập nào.");
    }

    let mut chosen_ids: BTreeSet<String> = BTreeSet::new();
    for raw_token in trimmed.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            anyhow::bail!("Danh sách tập không hợp lệ: `{trimmed}`.");
        }

        if token.eq_ignore_ascii_case("all") {
            for ch in chapters {
                chosen_ids.insert(ch.id.clone());
            }
            continue;
        }

        if token.eq_ignore_ascii_case("oneshot") {
            let mut found = false;
            for ch in chapters {
                if mangadex::same_chapter_number(ch.chapter.as_deref(), Some("oneshot")) {
                    chosen_ids.insert(ch.id.clone());
                    found = true;
                }
            }
            if !found {
                anyhow::bail!("Không có tập `oneshot` trong danh sách.");
            }
            continue;
        }

        if let Some((start_raw, end_raw)) = token.split_once('-') {
            let Some(start) = Decimal::parse(start_raw) else {
                anyhow::bail!("Khoảng tập không hợp lệ: `{token}`.");
            };
            let Some(end) = Decimal::parse(end_raw) else {
                anyhow::bail!("Khoảng tập không hợp lệ: `{token}`.");
            };
            if start > end {
                anyhow::bail!("Khoảng tập ngược (số đầu lớn hơn số cuối): `{token}`.");
            }
            let mut found = false;
            for ch in chapters {
                if let Some(num) = ch.chapter.as_deref().and_then(Decimal::parse)
                    && num >= start
                    && num <= end
                {
                    chosen_ids.insert(ch.id.clone());
                    found = true;
                }
            }
            if !found {
                anyhow::bail!("Không có tập nào trong khoảng `{token}`.");
            }
            continue;
        }

        let mut found = false;
        for ch in chapters {
            if mangadex::same_chapter_number(ch.chapter.as_deref(), Some(token)) {
                chosen_ids.insert(ch.id.clone());
                found = true;
            }
        }
        if !found {
            anyhow::bail!("Tập `{token}` không có trong danh sách.");
        }
    }

    let mut result: Vec<Chapter> = chapters
        .iter()
        .filter(|ch| chosen_ids.contains(&ch.id))
        .cloned()
        .collect();
    result.sort_by(|a, b| {
        mangadex::compare_chapter_numbers(a.chapter.as_deref(), b.chapter.as_deref())
    });
    Ok(result)
}

fn read_line_trimmed<R: BufRead>(reader: &mut R) -> anyhow::Result<Option<String>> {
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_owned()))
}

fn status_label(item: &SelectableChapter) -> String {
    match item.state_status {
        None => "chưa dịch".to_owned(),
        Some(status) => {
            let s = serde_json::to_string(&status).unwrap_or_default();
            let s = s.trim_matches('"');
            match &item.failure_step {
                Some(step) => format!("{s} (lỗi: {step})"),
                None => s.to_owned(),
            }
        }
    }
}

pub async fn run_search<M, R, W>(
    query: &str,
    api: &M,
    state: &State,
    is_terminal: bool,
    reader: &mut R,
    writer: &mut W,
) -> anyhow::Result<PickOutcome>
where
    M: SearchApi,
    R: BufRead,
    W: Write,
{
    let trimmed = query.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Tên truyện không được để trống.");
    }

    let (manga_id, title) = if let Ok(id) = mangadex::parse_manga_id(trimmed) {
        let title = api.manga_title(&id).await?;
        (id, title)
    } else {
        let hits = api.search(trimmed, DEFAULT_SEARCH_LIMIT).await?;
        if hits.is_empty() {
            writeln!(writer, "Không tìm thấy truyện nào cho `{trimmed}`.")?;
            return Ok(PickOutcome::Cancelled);
        }

        writeln!(writer, "Kết quả tìm kiếm ({}):", hits.len())?;
        for (idx, hit) in hits.iter().enumerate() {
            let author = hit.author.as_deref().unwrap_or("(chưa rõ tác giả)");
            let year = hit
                .year
                .map(|y| y.to_string())
                .unwrap_or_else(|| "?".to_owned());
            let status = if hit.status.is_empty() {
                "?"
            } else {
                hit.status.as_str()
            };
            let vi = if hit.has_vi {
                "đã có vi"
            } else {
                "chưa có vi"
            };
            writeln!(
                writer,
                "  {}. {} | Tác giả: {author} | Năm: {year} | Tình trạng: {status} | {vi}",
                idx + 1,
                hit.title
            )?;
        }

        if !is_terminal {
            return Ok(PickOutcome::ListedOnly);
        }

        let picked = loop {
            write!(
                writer,
                "Chọn số thứ tự truyện (1-{}, Enter trống để thoát): ",
                hits.len()
            )?;
            writer.flush()?;
            match read_line_trimmed(reader)? {
                None => return Ok(PickOutcome::Cancelled),
                Some(line) if line.is_empty() => return Ok(PickOutcome::Cancelled),
                Some(line) => match line.parse::<usize>() {
                    Ok(n) if (1..=hits.len()).contains(&n) => break &hits[n - 1],
                    _ => {
                        writeln!(
                            writer,
                            "Số không hợp lệ: `{line}`. Vui lòng nhập từ 1 đến {}.",
                            hits.len()
                        )?;
                    }
                },
            }
        };

        (picked.id.clone(), picked.title.clone())
    };

    let feed = api.feed(&manga_id).await?;
    let report = mangadex::find_missing(&feed);
    let selectable = build_selectable_chapters(&report.missing, &feed, state.mangas.get(&manga_id));

    writeln!(writer, "Truyện: {title} ({manga_id})")?;
    if selectable.is_empty() {
        writeln!(
            writer,
            "Không có tập nào cần dịch (đã lưu hết hoặc chưa có bản tiếng Anh)."
        )?;
        return if is_terminal {
            Ok(PickOutcome::Cancelled)
        } else {
            Ok(PickOutcome::ListedOnly)
        };
    }

    writeln!(writer, "Tập có thể chọn ({}):", selectable.len())?;
    for item in &selectable {
        let num = item.chapter.chapter.as_deref().unwrap_or("oneshot");
        let groups = if item.chapter.groups.is_empty() {
            "(không rõ nhóm)".to_owned()
        } else {
            item.chapter.groups.join(", ")
        };
        let st = status_label(item);
        writeln!(
            writer,
            "  - Tập {num} | {} trang | Nhóm: {groups} | Trạng thái: {st}",
            item.chapter.pages
        )?;
    }

    if !is_terminal {
        return Ok(PickOutcome::ListedOnly);
    }

    let available_chapters: Vec<Chapter> = selectable.iter().map(|s| s.chapter.clone()).collect();
    let chosen = loop {
        write!(
            writer,
            "Nhập tập cần dịch (ví dụ 24, 23,25-27, oneshot, all; Enter trống để thoát): "
        )?;
        writer.flush()?;
        match read_line_trimmed(reader)? {
            None => return Ok(PickOutcome::Cancelled),
            Some(line) if line.is_empty() => return Ok(PickOutcome::Cancelled),
            Some(line) => match parse_chapter_selection(&line, &available_chapters) {
                Ok(list) => break list,
                Err(err) => writeln!(writer, "Lỗi chọn tập: {err}")?,
            },
        }
    };

    let labels: Vec<String> = chosen
        .iter()
        .map(|c| c.chapter.clone().unwrap_or_else(|| "oneshot".to_owned()))
        .collect();
    let total_pages: usize = chosen.iter().map(|c| c.pages).sum();
    writeln!(
        writer,
        "Đã chọn {} tập (tổng {total_pages} trang): {}",
        chosen.len(),
        labels.join(", ")
    )?;
    write!(writer, "Bắt đầu tải và dịch? (y/n): ")?;
    writer.flush()?;

    match read_line_trimmed(reader)? {
        Some(ans) if ans.eq_ignore_ascii_case("y") => Ok(PickOutcome::Selected {
            manga_id,
            chapters: labels,
        }),
        _ => {
            writeln!(writer, "Đã hủy, không tải gì.")?;
            Ok(PickOutcome::Cancelled)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Cursor;

    use crate::state::{ChapterEntry, Failure};

    use super::*;

    const MANGA_ID: &str = "08ff391a-7991-4c43-8741-531d7d0b2165";

    fn ch(id: &str, num: Option<&str>, pages: usize, groups: &[&str]) -> Chapter {
        Chapter {
            id: id.to_owned(),
            volume: None,
            chapter: num.map(str::to_owned),
            title: None,
            language: "en".to_owned(),
            pages,
            external_url: None,
            is_unavailable: false,
            groups: groups.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn state_entry(
        chapter: Option<&str>,
        dir: &str,
        status: Status,
        page_count: usize,
        failure_step: Option<&str>,
    ) -> ChapterEntry {
        ChapterEntry {
            chapter: chapter.map(str::to_owned),
            dir: dir.to_owned(),
            status,
            failure: failure_step.map(|step| Failure {
                step: step.to_owned(),
                message: "err".to_owned(),
            }),
            failed_pages: Vec::new(),
            page_count,
            project_file: None,
            project_id: None,
            pages_before: None,
            page_ids: Vec::new(),
        }
    }

    struct FakeSearchDex {
        hits: Vec<MangaHit>,
        title: String,
        feed: Vec<Chapter>,
        search_calls: std::sync::Mutex<Vec<String>>,
    }

    impl FakeSearchDex {
        fn new(hits: Vec<MangaHit>, title: &str, feed: Vec<Chapter>) -> Self {
            Self {
                hits,
                title: title.to_owned(),
                feed,
                search_calls: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl SearchApi for FakeSearchDex {
        async fn search(&self, query: &str, _limit: usize) -> anyhow::Result<Vec<MangaHit>> {
            self.search_calls
                .lock()
                .expect("lock")
                .push(query.to_owned());
            Ok(self.hits.clone())
        }

        async fn manga_title(&self, _manga_id: &str) -> anyhow::Result<String> {
            Ok(self.title.clone())
        }

        async fn feed(&self, _manga_id: &str) -> anyhow::Result<Vec<Chapter>> {
            Ok(self.feed.clone())
        }
    }

    #[test]
    fn parse_chapter_selection_handles_single_multiple_range_oneshot_all_dedup_and_order() {
        let available = vec![
            ch("c23", Some("23"), 14, &["A"]),
            ch("c24", Some("24"), 12, &["A"]),
            ch("c25", Some("25"), 10, &["A"]),
            ch("c25-5", Some("25.5"), 6, &["A"]),
            ch("c27", Some("27"), 16, &["A"]),
            ch("c-os", None, 30, &["B"]),
        ];

        let one = parse_chapter_selection("024", &available).expect("single 024");
        assert_eq!(
            one.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["c24"]
        );

        let multi = parse_chapter_selection("27, 25-27, 23, 25.5, oneshot", &available)
            .expect("multi + range + oneshot + dedup");
        assert_eq!(
            multi.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["c23", "c25", "c25-5", "c27", "c-os"]
        );

        let all = parse_chapter_selection("ALL", &available).expect("all");
        assert_eq!(all.len(), available.len());

        let os = parse_chapter_selection("oneshot", &available).expect("oneshot");
        assert_eq!(
            os.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["c-os"]
        );
    }

    #[test]
    fn parse_chapter_selection_rejects_invalid_and_reversed_ranges_and_missing_chapters() {
        let available = vec![
            ch("c23", Some("23"), 14, &["A"]),
            ch("c25", Some("25"), 10, &["A"]),
            ch("c27", Some("27"), 16, &["A"]),
        ];

        for bad in [
            "27-25", "99", "23,,25", "abc", "23-24-25", "1-2", "oneshot", "",
        ] {
            assert!(
                parse_chapter_selection(bad, &available).is_err(),
                "input `{bad}` should fail"
            );
        }
    }

    #[test]
    fn build_selectable_chapters_includes_missing_and_unsaved_state_and_hides_saved() {
        let feed = vec![
            ch("c22", Some("22"), 10, &["G"]),
            ch("c23", Some("23"), 14, &["G"]),
            ch("c24", Some("24"), 12, &["G"]),
            ch("c25", Some("25"), 16, &["G"]),
            ch("c-extra-old", Some("20"), 8, &["Old"]),
        ];
        let missing = vec![
            ch("c22", Some("22"), 10, &["G"]),
            ch("c23", Some("23"), 14, &["G"]),
            ch("c24", Some("24"), 12, &["G"]),
            ch("c25", Some("25"), 16, &["G"]),
        ];
        let mut chapters = BTreeMap::new();
        // 22 is saved -> must be hidden.
        chapters.insert(
            "c22".to_owned(),
            state_entry(Some("22"), "022", Status::Saved, 10, None),
        );
        // 23 has approved status under another ID -> must still be hidden.
        chapters.insert(
            "c23-old".to_owned(),
            state_entry(Some("023"), "023", Status::Approved, 14, None),
        );
        // 24 is imported with failure -> must appear once with status.
        chapters.insert(
            "c24".to_owned(),
            state_entry(Some("24"), "024", Status::Imported, 12, Some("translate")),
        );
        // 20 is not in missing anymore, still downloaded -> must appear with status.
        chapters.insert(
            "c-extra-old".to_owned(),
            state_entry(Some("20"), "020", Status::Downloaded, 0, None),
        );
        let manga = MangaEntry {
            title: "My Manga".to_owned(),
            dir: "My Manga".to_owned(),
            chapters,
        };

        let list = build_selectable_chapters(&missing, &feed, Some(&manga));
        assert_eq!(
            list.iter()
                .map(|s| (
                    s.chapter.id.as_str(),
                    s.state_status,
                    s.failure_step.as_deref()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("c-extra-old", Some(Status::Downloaded), None),
                ("c24", Some(Status::Imported), Some("translate")),
                ("c25", None, None),
            ]
        );
        assert_eq!(list[0].chapter.pages, 8);
    }

    #[tokio::test]
    async fn run_search_non_tty_only_prints_results_without_prompting() {
        let dex = FakeSearchDex::new(
            vec![MangaHit {
                id: MANGA_ID.to_owned(),
                title: "Ichigo-chan on Sundays".to_owned(),
                author: Some("Chichikaka Ike".to_owned()),
                year: Some(2022),
                status: "ongoing".to_owned(),
                has_vi: true,
            }],
            "Ichigo-chan on Sundays",
            vec![ch("c24", Some("24"), 12, &["Group A"])],
        );
        let mut reader = Cursor::new(b"1\n24\ny\n".as_slice());
        let mut out = Vec::new();
        let outcome = run_search(
            "ichigo on sundays",
            &dex,
            &State::default(),
            false,
            &mut reader,
            &mut out,
        )
        .await
        .expect("non-tty search");

        assert_eq!(outcome, PickOutcome::ListedOnly);
        assert_eq!(
            *dex.search_calls.lock().expect("lock"),
            vec!["ichigo on sundays".to_owned()]
        );
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("Ichigo-chan on Sundays"));
        assert!(text.contains("Chichikaka Ike"));
        assert!(text.contains("2022"));
    }

    #[tokio::test]
    async fn run_search_link_skips_search_and_confirms_y_or_uppercase_y_only() {
        let dex = FakeSearchDex::new(
            Vec::new(),
            "Ichigo-chan on Sundays",
            vec![
                ch("c24", Some("24"), 12, &["A"]),
                ch("c25", Some("25"), 14, &["A"]),
            ],
        );
        let link = format!("https://mangadex.org/title/{MANGA_ID}/ichigo");

        // Confirm with uppercase Y after an invalid input retry.
        let mut reader = Cursor::new(b"bad\n24,25\nY\n".as_slice());
        let mut out = Vec::new();
        let outcome = run_search(&link, &dex, &State::default(), true, &mut reader, &mut out)
            .await
            .expect("link search Y");
        assert!(dex.search_calls.lock().expect("lock").is_empty());
        assert_eq!(
            outcome,
            PickOutcome::Selected {
                manga_id: MANGA_ID.to_owned(),
                chapters: vec!["24".to_owned(), "25".to_owned()],
            }
        );
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("26"), "expected total pages 26, got:\n{text}");

        // Answering "yes" (not y/Y) must cancel.
        let mut reader_no = Cursor::new(b"24\nyes\n".as_slice());
        let mut out_no = Vec::new();
        let outcome_no = run_search(
            &link,
            &dex,
            &State::default(),
            true,
            &mut reader_no,
            &mut out_no,
        )
        .await
        .expect("link search yes cancels");
        assert_eq!(outcome_no, PickOutcome::Cancelled);

        // EOF cancels cleanly (Ok).
        let mut reader_eof = Cursor::new(b"".as_slice());
        let mut out_eof = Vec::new();
        let outcome_eof = run_search(
            &link,
            &dex,
            &State::default(),
            true,
            &mut reader_eof,
            &mut out_eof,
        )
        .await
        .expect("eof cancels");
        assert_eq!(outcome_eof, PickOutcome::Cancelled);
    }

    #[tokio::test]
    async fn run_search_rejects_empty_query() {
        let dex = FakeSearchDex::new(Vec::new(), "", Vec::new());
        let mut reader = Cursor::new(b"".as_slice());
        let mut out = Vec::new();
        assert!(
            run_search("   ", &dex, &State::default(), true, &mut reader, &mut out)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn run_search_interactive_manga_pick_retries_bad_index_and_cancels_on_empty() {
        let dex = FakeSearchDex::new(
            vec![MangaHit {
                id: MANGA_ID.to_owned(),
                title: "Ichigo".to_owned(),
                author: None,
                year: None,
                status: "ongoing".to_owned(),
                has_vi: false,
            }],
            "Ichigo",
            vec![ch("c24", Some("24"), 12, &["A"])],
        );

        let mut reader = Cursor::new(b"0\n9\n1\n24\ny\n".as_slice());
        let mut out = Vec::new();
        let outcome = run_search(
            "ichigo",
            &dex,
            &State::default(),
            true,
            &mut reader,
            &mut out,
        )
        .await
        .expect("interactive pick");
        assert_eq!(
            outcome,
            PickOutcome::Selected {
                manga_id: MANGA_ID.to_owned(),
                chapters: vec!["24".to_owned()],
            }
        );

        let mut reader_empty = Cursor::new(b"\n".as_slice());
        let mut out_empty = Vec::new();
        let cancel = run_search(
            "ichigo",
            &dex,
            &State::default(),
            true,
            &mut reader_empty,
            &mut out_empty,
        )
        .await
        .expect("empty enter cancels");
        assert_eq!(cancel, PickOutcome::Cancelled);
    }
}

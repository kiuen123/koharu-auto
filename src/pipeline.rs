use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::config::{Config, ImageFormat};
use crate::koharu::{
    ALL_STAGES, Koharu, KoharuUnavailableError, LayerNode, PageDetail, PageFailure, ProjectInfo,
    RunOutcome, RunReport, stages_from,
};
use crate::library;
use crate::mangadex::{self, Chapter, MangaDex};
use crate::progress::{CancelFlag, Progress, ProgressSink};
use crate::state::{ChapterEntry, FailedPage, Failure, MangaEntry, State, StateLock, Status};

pub trait MangaDexApi: Send + Sync {
    fn manga_title(&self, manga_id: &str) -> impl Future<Output = anyhow::Result<String>> + Send;
    fn feed(&self, manga_id: &str) -> impl Future<Output = anyhow::Result<Vec<Chapter>>> + Send;
    fn download_chapter(
        &self,
        chapter_id: &str,
        dest: &Path,
    ) -> impl Future<Output = anyhow::Result<usize>> + Send;
}

pub trait KoharuApi: Send + Sync {
    fn create_project(
        &self,
        name: &str,
        folder: &Path,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn open_project(
        &self,
        name: &str,
        folder: &Path,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn get_project(&self) -> impl Future<Output = anyhow::Result<ProjectInfo>> + Send;
    fn get_page(&self, page_id: &str) -> impl Future<Output = anyhow::Result<PageDetail>> + Send;
    fn import(&self, path: &Path) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn run_to_end(
        &self,
        pages: &[String],
        stages: &[&str],
    ) -> impl Future<Output = anyhow::Result<RunReport>> + Send;
    fn export(
        &self,
        dest: &Path,
        pages: &[String],
        format: ImageFormat,
    ) -> impl Future<Output = anyhow::Result<Vec<String>>> + Send;
    fn unload(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
}

impl MangaDexApi for MangaDex {
    async fn manga_title(&self, manga_id: &str) -> anyhow::Result<String> {
        self.manga_title(manga_id).await
    }

    async fn feed(&self, manga_id: &str) -> anyhow::Result<Vec<Chapter>> {
        self.feed(manga_id).await
    }

    async fn download_chapter(&self, chapter_id: &str, dest: &Path) -> anyhow::Result<usize> {
        self.download_chapter(chapter_id, dest).await
    }
}

impl KoharuApi for Koharu {
    async fn create_project(&self, name: &str, folder: &Path) -> anyhow::Result<()> {
        self.create_project(name, folder).await
    }

    async fn open_project(&self, name: &str, folder: &Path) -> anyhow::Result<()> {
        self.open_project(name, folder).await
    }

    async fn get_project(&self) -> anyhow::Result<ProjectInfo> {
        self.get_project().await
    }

    async fn get_page(&self, page_id: &str) -> anyhow::Result<PageDetail> {
        self.get_page(page_id).await
    }

    async fn import(&self, path: &Path) -> anyhow::Result<()> {
        self.import(path).await
    }

    async fn run_to_end(&self, pages: &[String], stages: &[&str]) -> anyhow::Result<RunReport> {
        self.run_to_end(pages, stages).await
    }

    async fn export(
        &self,
        dest: &Path,
        pages: &[String],
        format: ImageFormat,
    ) -> anyhow::Result<Vec<String>> {
        self.export(dest, pages, format).await
    }

    async fn unload(&self) -> anyhow::Result<()> {
        self.unload().await
    }
}

pub fn state_paths(config_path: &Path) -> (PathBuf, PathBuf) {
    let parent = config_path.parent().filter(|p| !p.as_os_str().is_empty());
    match parent {
        Some(dir) => (dir.join("state.json"), dir.join("state.lock")),
        None => (PathBuf::from("state.json"), PathBuf::from("state.lock")),
    }
}

pub struct TranslateOptions {
    pub chapters: Vec<String>,
    pub limit: Option<usize>,
}

fn is_image_file(path: &Path) -> bool {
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

fn sorted_image_stems(dir: &Path) -> anyhow::Result<Vec<String>> {
    let mut stems = Vec::new();
    for entry in
        fs::read_dir(dir).with_context(|| format!("không đọc được thư mục {}", dir.display()))?
    {
        let path = entry?.path();
        if is_image_file(&path)
            && let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().into_owned())
        {
            stems.push(stem);
        }
    }
    stems.sort();
    Ok(stems)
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

fn is_vietnamese_lang(lang: &str) -> bool {
    let normalized = lang.trim().to_ascii_lowercase();
    normalized == "vi" || normalized.starts_with("vi-")
}

fn check_layers(
    layers: &[LayerNode],
    translated_count: &mut usize,
    wrong_lang: &mut Option<String>,
) {
    for layer in layers {
        if wrong_lang.is_some() {
            return;
        }
        if layer.kind == "block"
            && let Some(tr) = &layer.translation
        {
            *translated_count += 1;
            match tr.language.as_deref().map(str::trim) {
                Some(lang) if !lang.is_empty() && is_vietnamese_lang(lang) => {}
                Some(lang) if !lang.is_empty() => {
                    *wrong_lang = Some(lang.to_owned());
                    return;
                }
                _ => {
                    *wrong_lang = Some("(trống)".to_owned());
                    return;
                }
            }
        }
        check_layers(&layer.children, translated_count, wrong_lang);
    }
}

fn is_koharu_unavailable(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<KoharuUnavailableError>().is_some())
}

fn is_no_project_open_error(err: &anyhow::Error) -> bool {
    err.to_string().to_ascii_lowercase().contains("no project is open")
}

fn stage_index(stage: &str) -> usize {
    ALL_STAGES.len() - stages_from(stage).len()
}

fn page_label(page_ids: &[String], page_id: &str) -> String {
    match page_ids.iter().position(|id| id == page_id) {
        Some(idx) => format!("trang {} ({page_id})", idx + 1),
        None => format!("trang {page_id}"),
    }
}

fn format_page_failures(page_ids: &[String], failures: &[PageFailure]) -> String {
    let details = failures
        .iter()
        .map(|f| {
            let label = page_label(page_ids, &f.page);
            format!("{label} ({}): {}", f.stage, f.reason)
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!("{details}. Gợi ý: sửa ô chữ của trang bị lỗi trong Koharu rồi chạy lại translate.")
}

fn dedup_failed_pages(failures: &[PageFailure]) -> Vec<FailedPage> {
    let mut map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for f in failures {
        match map.get(&f.page) {
            Some(existing) if stage_index(existing) <= stage_index(&f.stage) => {}
            _ => {
                map.insert(f.page.clone(), f.stage.clone());
            }
        }
    }
    map.into_iter()
        .map(|(page, stage)| FailedPage { page, stage })
        .collect()
}

fn group_failed_pages(
    page_ids: &[String],
    failed_pages: &[FailedPage],
) -> Vec<(&'static [&'static str], Vec<String>)> {
    let mut per_page: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    for fp in failed_pages {
        match per_page.get(fp.page.as_str()) {
            Some(existing) if stage_index(existing) <= stage_index(&fp.stage) => {}
            _ => {
                per_page.insert(fp.page.as_str(), fp.stage.as_str());
            }
        }
    }

    let mut groups: std::collections::BTreeMap<usize, (&'static [&'static str], Vec<String>)> =
        std::collections::BTreeMap::new();
    for (page, stage) in per_page {
        let stages = stages_from(stage);
        let idx = ALL_STAGES.len() - stages.len();
        groups
            .entry(idx)
            .or_insert_with(|| (stages, Vec::new()))
            .1
            .push(page.to_owned());
    }

    for (_, pages) in groups.values_mut() {
        pages.sort_by_key(|p| {
            (
                page_ids.iter().position(|id| id == p).unwrap_or(usize::MAX),
                p.clone(),
            )
        });
    }

    groups.into_values().collect()
}

fn check_project_id(entry: &ChapterEntry, project: &ProjectInfo) -> anyhow::Result<()> {
    if let Some(expected) = &entry.project_id
        && expected != &project.id
    {
        anyhow::bail!(
            "Đang mở nhầm project Koharu ({}). Hãy mở project `{expected}` rồi chạy lại.",
            project.id
        );
    }
    Ok(())
}

enum ProjectEnsureError {
    Fatal(anyhow::Error),
    Chapter(String),
}

#[allow(clippy::too_many_arguments)]
async fn ensure_chapter_project<K: KoharuApi>(
    koharu: &K,
    state: &mut State,
    state_path: &Path,
    manga_id: &str,
    chapter_id: &str,
    label: &str,
    ch_dir: &str,
    vi_dir: &Path,
    progress: &dyn ProgressSink,
) -> Result<ProjectInfo, ProjectEnsureError> {
    let entry_snapshot = state.mangas[manga_id].chapters[chapter_id].clone();

    // Case (a): Legacy chapter (no project_file, has project_id).
    // Also keeps existing behavior if somehow an >= Imported entry has neither.
    if entry_snapshot.project_file.is_none()
        && (entry_snapshot.project_id.is_some() || entry_snapshot.status >= Status::Imported)
    {
        let project = koharu
            .get_project()
            .await
            .map_err(ProjectEnsureError::Fatal)?;
        check_project_id(&entry_snapshot, &project).map_err(ProjectEnsureError::Fatal)?;
        return Ok(project);
    }

    // Case (b): New chapter (neither project_file nor project_id, Downloaded).
    let (project_file, recreated_after_missing) = match entry_snapshot.project_file.clone() {
        None => {
            let new_name = library::project_name(&state.mangas[manga_id].dir, "vi", ch_dir);
            {
                let entry = state
                    .mangas
                    .get_mut(manga_id)
                    .expect("manga")
                    .chapters
                    .get_mut(chapter_id)
                    .expect("chapter");
                entry.project_file = Some(new_name.clone());
            }
            state
                .save(state_path)
                .map_err(ProjectEnsureError::Fatal)?;
            (new_name, true)
        }
        Some(pf) => (pf, false),
    };

    let khr_path = library::project_file_path(vi_dir, &project_file);

    if recreated_after_missing {
        fs::create_dir_all(vi_dir).map_err(|err| {
            ProjectEnsureError::Chapter(format!(
                "không tạo được thư mục {}: {err}",
                vi_dir.display()
            ))
        })?;
        progress.emit(Progress::info(
            Some(label),
            Some("project"),
            format!("Tập {label}: đang tạo project {}...", khr_path.display()),
        ));
        if let Err(err) = koharu.create_project(&project_file, vi_dir).await {
            if is_koharu_unavailable(&err) {
                return Err(ProjectEnsureError::Fatal(err));
            }
            return Err(ProjectEnsureError::Chapter(format!("{err:#}")));
        }
        let project = koharu
            .get_project()
            .await
            .map_err(ProjectEnsureError::Fatal)?;
        {
            let entry = state
                .mangas
                .get_mut(manga_id)
                .expect("manga")
                .chapters
                .get_mut(chapter_id)
                .expect("chapter");
            entry.project_id = Some(project.id.clone());
        }
        state
            .save(state_path)
            .map_err(ProjectEnsureError::Fatal)?;
        return Ok(project);
    }

    // Chapter already has project_file.
    let current = match koharu.get_project().await {
        Ok(project) => Some(project),
        Err(err) if is_no_project_open_error(&err) => None,
        Err(err) => return Err(ProjectEnsureError::Fatal(err)),
    };

    // Case (c) fast path: exact matching project is already open.
    if let Some(proj) = &current
        && entry_snapshot.project_id.as_deref() == Some(proj.id.as_str())
    {
        return Ok(proj.clone());
    }

    // Case (e): .khr file is missing.
    if !khr_path.exists() {
        if entry_snapshot.status == Status::Downloaded {
            {
                let entry = state
                    .mangas
                    .get_mut(manga_id)
                    .expect("manga")
                    .chapters
                    .get_mut(chapter_id)
                    .expect("chapter");
                entry.project_id = None;
                entry.pages_before = None;
                entry.page_ids.clear();
            }
            state
                .save(state_path)
                .map_err(ProjectEnsureError::Fatal)?;

            fs::create_dir_all(vi_dir).map_err(|err| {
                ProjectEnsureError::Chapter(format!(
                    "không tạo được thư mục {}: {err}",
                    vi_dir.display()
                ))
            })?;
            progress.emit(Progress::info(
                Some(label),
                Some("project"),
                format!(
                    "Tập {label}: không thấy file cũ, đang tạo project {}...",
                    khr_path.display()
                ),
            ));
            if let Err(err) = koharu.create_project(&project_file, vi_dir).await {
                if is_koharu_unavailable(&err) {
                    return Err(ProjectEnsureError::Fatal(err));
                }
                return Err(ProjectEnsureError::Chapter(format!("{err:#}")));
            }
            let project = koharu
                .get_project()
                .await
                .map_err(ProjectEnsureError::Fatal)?;
            {
                let entry = state
                    .mangas
                    .get_mut(manga_id)
                    .expect("manga")
                    .chapters
                    .get_mut(chapter_id)
                    .expect("chapter");
                entry.project_id = Some(project.id.clone());
            }
            state
                .save(state_path)
                .map_err(ProjectEnsureError::Fatal)?;
            return Ok(project);
        }

        return Err(ProjectEnsureError::Chapter(format!(
            "Không tìm thấy file project Koharu: {}.",
            khr_path.display()
        )));
    }

    // .khr exists -> reopen it (covers Case (c) mismatch/no-project and Case (d) missing project_id).
    progress.emit(Progress::info(
        Some(label),
        Some("project"),
        format!("Tập {label}: đang mở lại project {}...", khr_path.display()),
    ));
    if let Err(err) = koharu.open_project(&project_file, vi_dir).await {
        if is_koharu_unavailable(&err) {
            return Err(ProjectEnsureError::Fatal(err));
        }
        return Err(ProjectEnsureError::Chapter(format!("{err:#}")));
    }
    let project = koharu
        .get_project()
        .await
        .map_err(ProjectEnsureError::Fatal)?;

    match entry_snapshot.project_id.as_deref() {
        // Case (d): app stopped between create and saving project_id.
        None => {
            if project.pages.is_empty() {
                {
                    let entry = state
                        .mangas
                        .get_mut(manga_id)
                        .expect("manga")
                        .chapters
                        .get_mut(chapter_id)
                        .expect("chapter");
                    entry.project_id = Some(project.id.clone());
                }
                state
                    .save(state_path)
                    .map_err(ProjectEnsureError::Fatal)?;
                Ok(project)
            } else {
                Err(ProjectEnsureError::Chapter(format!(
                    "Project {} đã có {} trang nhưng chưa lưu project_id trong state.json; không tự nhận và không import đè.",
                    khr_path.display(),
                    project.pages.len()
                )))
            }
        }
        // Case (c): verify opened project matches saved project_id; never overwrite state.
        Some(expected_id) => {
            if project.id != expected_id {
                Err(ProjectEnsureError::Chapter(format!(
                    "Project {} có ID `{}` khác với ID đã lưu `{expected_id}`; không ghi đè state.json.",
                    khr_path.display(),
                    project.id
                )))
            } else {
                Ok(project)
            }
        }
    }
}

fn record_failure(
    state: &mut State,
    state_path: &Path,
    manga_id: &str,
    chapter_id: &str,
    step: &str,
    message: String,
) -> anyhow::Result<()> {
    if let Some(entry) = state
        .mangas
        .get_mut(manga_id)
        .and_then(|m| m.chapters.get_mut(chapter_id))
    {
        entry.failure = Some(Failure {
            step: step.to_owned(),
            message,
        });
    }
    state.save(state_path)
}

fn ensure_manga_entry(
    state: &mut State,
    state_path: &Path,
    manga_id: &str,
    title: &str,
) -> anyhow::Result<String> {
    if let Some(existing) = state.mangas.get(manga_id) {
        return Ok(existing.dir.clone());
    }

    let candidate = library::sanitize_title(title).to_lowercase();
    let taken = state
        .mangas
        .iter()
        .any(|(id, entry)| id != manga_id && entry.dir.to_lowercase() == candidate);
    let dir = library::manga_dir_name(title, manga_id, taken);

    state.mangas.insert(
        manga_id.to_owned(),
        MangaEntry {
            title: title.to_owned(),
            dir: dir.clone(),
            chapters: Default::default(),
        },
    );
    state.save(state_path)?;
    Ok(dir)
}

struct SelectedChapter {
    id: String,
    chapter: Option<String>,
    expected_pages: usize,
}

fn select_chapters(
    missing: &[Chapter],
    existing: &MangaEntry,
    requested: &[String],
    limit: Option<usize>,
) -> anyhow::Result<Vec<SelectedChapter>> {
    let mut selected = Vec::new();
    let mut seen = BTreeSet::new();

    if requested.is_empty() {
        for (id, entry) in &existing.chapters {
            if entry.status < Status::Saved && seen.insert(id.clone()) {
                let expected = if entry.page_count > 0 {
                    entry.page_count
                } else {
                    missing.iter().find(|c| &c.id == id).map_or(0, |c| c.pages)
                };
                selected.push(SelectedChapter {
                    id: id.clone(),
                    chapter: entry.chapter.clone(),
                    expected_pages: expected,
                });
            }
        }
        for ch in missing {
            let already_in_state = existing.chapters.contains_key(&ch.id)
                || existing.chapters.values().any(|e| {
                    mangadex::same_chapter_number(e.chapter.as_deref(), ch.chapter.as_deref())
                });
            if seen.insert(ch.id.clone()) && !already_in_state {
                selected.push(SelectedChapter {
                    id: ch.id.clone(),
                    chapter: ch.chapter.clone(),
                    expected_pages: ch.pages,
                });
            }
        }
    } else {
        for req in requested {
            if let Some((id, entry)) = existing
                .chapters
                .iter()
                .find(|(_, e)| mangadex::same_chapter_number(e.chapter.as_deref(), Some(req)))
            {
                if seen.insert(id.clone()) {
                    let expected = if entry.page_count > 0 {
                        entry.page_count
                    } else {
                        missing.iter().find(|c| &c.id == id).map_or(0, |c| c.pages)
                    };
                    selected.push(SelectedChapter {
                        id: id.clone(),
                        chapter: entry.chapter.clone(),
                        expected_pages: expected,
                    });
                }
            } else if let Some(ch) = missing
                .iter()
                .find(|c| mangadex::same_chapter_number(c.chapter.as_deref(), Some(req)))
            {
                if seen.insert(ch.id.clone()) {
                    selected.push(SelectedChapter {
                        id: ch.id.clone(),
                        chapter: ch.chapter.clone(),
                        expected_pages: ch.pages,
                    });
                }
            } else {
                anyhow::bail!(
                    "Tập `{req}` không có trong danh sách thiếu vi và chưa có trong state.json."
                );
            }
        }
    }

    if let Some(max) = limit {
        selected.truncate(max);
    }

    Ok(selected)
}

async fn ensure_koharu<'a, K, F, Fut>(
    slot: &'a mut Option<K>,
    connect: &mut F,
) -> anyhow::Result<&'a K>
where
    K: KoharuApi,
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<K>>,
{
    if slot.is_none() {
        *slot = Some(connect().await?);
    }
    Ok(slot.as_ref().expect("koharu client initialized"))
}

fn backup_dir_for(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| OsString::from("chapter"));
    name.push(".bak");
    match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn remaining_file_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| {
            let entry = e.ok()?;
            Some(entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    names
}

fn recover_backup_dir(vi_dir: &Path) -> anyhow::Result<()> {
    let backup_dir = backup_dir_for(vi_dir);
    if !backup_dir.exists() {
        return Ok(());
    }

    fs::create_dir_all(vi_dir).with_context(|| {
        format!(
            "không tạo được thư mục {} để khôi phục từ {}",
            vi_dir.display(),
            backup_dir.display()
        )
    })?;

    let mut files = Vec::new();
    for entry in fs::read_dir(&backup_dir)
        .with_context(|| format!("không đọc được thư mục sao lưu {}", backup_dir.display()))?
    {
        let entry = entry?;
        if entry.path().is_file() {
            files.push(entry.file_name());
        }
    }
    files.sort();

    let mut failed = Vec::new();
    for file_name in files {
        let src = backup_dir.join(&file_name);
        let dst = vi_dir.join(&file_name);
        if let Err(err) = fs::rename(&src, &dst) {
            failed.push(format!("{} ({err})", file_name.to_string_lossy()));
        }
    }

    if !failed.is_empty() {
        let remaining = remaining_file_names(&backup_dir);
        anyhow::bail!(
            "Không khôi phục hết file từ {} (đã giữ nguyên thư mục sao lưu). File lỗi: {}. File còn trong .bak: {:?}",
            backup_dir.display(),
            failed.join(", "),
            remaining
        );
    }

    fs::remove_dir_all(&backup_dir)
        .with_context(|| format!("không xóa được thư mục sao lưu {}", backup_dir.display()))?;
    Ok(())
}

fn rollback_replacements_with<R>(
    vi_dir: &Path,
    backup_dir: &Path,
    replaced: Vec<(OsString, bool)>,
    mut restore: R,
) -> Vec<String>
where
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let mut failed = Vec::new();
    for (name, had_old) in replaced.into_iter().rev() {
        let dst = vi_dir.join(&name);
        if had_old {
            let bak_file = backup_dir.join(&name);
            if let Err(err) = restore(&bak_file, &dst) {
                failed.push(format!("{} ({err})", name.to_string_lossy()));
            }
        } else if let Err(err) = fs::remove_file(&dst)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            failed.push(format!("{} ({err})", name.to_string_lossy()));
        }
    }
    failed
}

fn replace_files_into_dir_with_restore<F, R>(
    part_dir: &Path,
    vi_dir: &Path,
    mut replace: F,
    restore: R,
) -> anyhow::Result<()>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    recover_backup_dir(vi_dir)?;

    let mut files: Vec<OsString> = Vec::new();
    for entry in fs::read_dir(part_dir)
        .with_context(|| format!("không đọc được thư mục tạm {}", part_dir.display()))?
    {
        let entry = entry?;
        if entry.path().is_file() {
            files.push(entry.file_name());
        }
    }
    files.sort();

    let backup_dir = backup_dir_for(vi_dir);
    fs::create_dir_all(&backup_dir)
        .with_context(|| format!("không tạo được thư mục sao lưu {}", backup_dir.display()))?;

    let mut replaced: Vec<(OsString, bool)> = Vec::with_capacity(files.len());
    for file_name in files {
        let src = part_dir.join(&file_name);
        let dst = vi_dir.join(&file_name);
        let had_old = dst.exists();
        if had_old && let Err(err) = fs::rename(&dst, backup_dir.join(&file_name)) {
            let failed = rollback_replacements_with(vi_dir, &backup_dir, replaced, restore);
            let _ = fs::remove_dir_all(part_dir);
            if failed.is_empty() {
                let _ = fs::remove_dir_all(&backup_dir);
                return Err(err).with_context(|| {
                    format!(
                        "không sao lưu được file {} trước khi thay thế (đã khôi phục các file cũ)",
                        dst.display()
                    )
                });
            }
            let remaining = remaining_file_names(&backup_dir);
            return Err(err).with_context(|| {
                format!(
                    "không sao lưu được file {} và khôi phục thất bại. Giữ nguyên {} (file lỗi: {}; file còn trong .bak: {:?})",
                    dst.display(),
                    backup_dir.display(),
                    failed.join(", "),
                    remaining
                )
            });
        }

        if let Err(err) = replace(&src, &dst) {
            replaced.push((file_name, had_old));
            let failed = rollback_replacements_with(vi_dir, &backup_dir, replaced, restore);
            let _ = fs::remove_dir_all(part_dir);
            if failed.is_empty() {
                let _ = fs::remove_dir_all(&backup_dir);
                return Err(err).with_context(|| {
                    format!(
                        "không thay thế được file {} thành {} (đã khôi phục các file cũ)",
                        src.display(),
                        dst.display()
                    )
                });
            }
            let remaining = remaining_file_names(&backup_dir);
            return Err(err).with_context(|| {
                format!(
                    "không thay thế được file {} thành {} và khôi phục thất bại. Giữ nguyên {} (file lỗi: {}; file còn trong .bak: {:?})",
                    src.display(),
                    dst.display(),
                    backup_dir.display(),
                    failed.join(", "),
                    remaining
                )
            });
        }
        replaced.push((file_name, had_old));
    }

    fs::remove_dir_all(&backup_dir)
        .with_context(|| format!("không xóa được thư mục sao lưu {}", backup_dir.display()))?;
    fs::remove_dir_all(part_dir)
        .with_context(|| format!("không xóa được thư mục tạm {}", part_dir.display()))?;
    Ok(())
}

fn replace_files_into_dir_with<F>(part_dir: &Path, vi_dir: &Path, replace: F) -> anyhow::Result<()>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    replace_files_into_dir_with_restore(part_dir, vi_dir, replace, |src, dst| fs::rename(src, dst))
}

fn replace_files_into_dir(part_dir: &Path, vi_dir: &Path) -> anyhow::Result<()> {
    replace_files_into_dir_with(part_dir, vi_dir, |src, dst| fs::rename(src, dst))
}

enum ExportError {
    Unavailable(anyhow::Error),
    Export(anyhow::Error),
    Other(anyhow::Error),
}

async fn export_and_replace<K: KoharuApi>(
    koharu: &K,
    en_dir: &Path,
    vi_dir: &Path,
    page_ids: &[String],
    format: ImageFormat,
) -> Result<usize, ExportError> {
    recover_backup_dir(vi_dir).map_err(ExportError::Other)?;
    let en_stems = sorted_image_stems(en_dir).map_err(ExportError::Other)?;

    let part_dir = part_dir_for(vi_dir);
    if part_dir.exists() {
        fs::remove_dir_all(&part_dir)
            .with_context(|| format!("không xóa được thư mục tạm {}", part_dir.display()))
            .map_err(ExportError::Other)?;
    }
    fs::create_dir_all(&part_dir)
        .with_context(|| format!("không tạo được thư mục tạm {}", part_dir.display()))
        .map_err(ExportError::Other)?;

    if let Err(err) = koharu.export(&part_dir, page_ids, format).await {
        let _ = fs::remove_dir_all(&part_dir);
        if is_koharu_unavailable(&err) {
            return Err(ExportError::Unavailable(err));
        }
        return Err(ExportError::Export(err));
    }

    let part_stems = match sorted_image_stems(&part_dir) {
        Ok(stems) => stems,
        Err(err) => {
            let _ = fs::remove_dir_all(&part_dir);
            return Err(ExportError::Other(err));
        }
    };
    if part_stems != en_stems {
        let _ = fs::remove_dir_all(&part_dir);
        return Err(ExportError::Export(anyhow::anyhow!(
            "Ảnh export không khớp thư mục en (en: {} ảnh {:?}, export: {} ảnh {:?}).",
            en_stems.len(),
            en_stems,
            part_stems.len(),
            part_stems
        )));
    }

    if vi_dir.exists() {
        replace_files_into_dir(&part_dir, vi_dir).map_err(ExportError::Other)?;
    } else {
        if let Some(parent) = vi_dir.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| ExportError::Other(e.into()))?;
        }
        fs::rename(&part_dir, vi_dir)
            .with_context(|| {
                format!(
                    "không đổi tên được {} thành {}",
                    part_dir.display(),
                    vi_dir.display()
                )
            })
            .map_err(ExportError::Other)?;
    }

    Ok(part_stems.len())
}

fn find_missing_page_ids<'a>(page_ids: &'a [String], project: &ProjectInfo) -> Vec<&'a str> {
    let project_ids: BTreeSet<&str> = project.pages.iter().map(|p| p.id.as_str()).collect();
    page_ids
        .iter()
        .map(String::as_str)
        .filter(|id| !project_ids.contains(id))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslateOutcome {
    Completed,
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
pub async fn translate<M, K, F, Fut>(
    config: &Config,
    config_path: &Path,
    link: &str,
    options: &TranslateOptions,
    mangadex: &M,
    mut connect_koharu: F,
    progress: &dyn ProgressSink,
    cancel: &CancelFlag,
) -> anyhow::Result<TranslateOutcome>
where
    M: MangaDexApi,
    K: KoharuApi,
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<K>>,
{
    let (state_path, lock_path) = state_paths(config_path);
    let _lock = StateLock::acquire(&lock_path)?;
    let mut state = State::load(&state_path)?;

    let manga_id = mangadex::parse_manga_id(link)?;
    let title = mangadex.manga_title(&manga_id).await?;
    let chapters = mangadex.feed(&manga_id).await?;
    let report = mangadex::find_missing(&chapters);

    let manga_dir = ensure_manga_entry(&mut state, &state_path, &manga_id, &title)?;
    let selected = select_chapters(
        &report.missing,
        &state.mangas[&manga_id],
        &options.chapters,
        options.limit,
    )?;

    if selected.is_empty() {
        progress.emit(Progress::info(
            None,
            None,
            format!("Không có tập nào cần xử lý cho `{title}`."),
        ));
        return Ok(TranslateOutcome::Completed);
    }

    let mut koharu_slot: Option<K> = None;
    let mut failed_chapters = 0usize;

    for item in selected {
        if cancel.is_cancelled() {
            progress.emit(Progress::info(
                None,
                Some("cancel"),
                "Đã dừng theo yêu cầu.",
            ));
            return Ok(TranslateOutcome::Cancelled);
        }

        let label = item.chapter.as_deref().unwrap_or("oneshot").to_owned();
        let ch_dir = library::chapter_dir_name(item.chapter.as_deref(), &item.id);
        let en_dir = library::chapter_path(&config.library_dir, &manga_dir, "en", &ch_dir);
        let vi_dir = library::chapter_path(&config.library_dir, &manga_dir, "vi", &ch_dir);

        state
            .mangas
            .get_mut(&manga_id)
            .expect("manga entry exists")
            .chapters
            .entry(item.id.clone())
            .or_insert_with(|| ChapterEntry {
                chapter: item.chapter.clone(),
                dir: ch_dir.clone(),
                status: Status::Pending,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 0,
                project_file: None,
                project_id: None,
                pages_before: None,
                page_ids: Vec::new(),
            });
        state.save(&state_path)?;

        let status = state.mangas[&manga_id].chapters[&item.id].status;
        if status >= Status::Saved {
            progress.emit(Progress::info(
                Some(&label),
                None,
                format!("Tập {label}: đã lưu trước đó ({status:?}), bỏ qua."),
            ));
            continue;
        }

        // Step 1: Download (or adopt existing en folder).
        if state.mangas[&manga_id].chapters[&item.id].status == Status::Pending {
            if en_dir.exists() {
                let count = sorted_image_stems(&en_dir)?.len();
                if item.expected_pages > 0 && count == item.expected_pages {
                    progress.emit(Progress::info(
                        Some(&label),
                        Some("download"),
                        format!("Tập {label}: nhận lại thư mục en đã có ({count} trang)."),
                    ));
                    let entry = state
                        .mangas
                        .get_mut(&manga_id)
                        .expect("manga")
                        .chapters
                        .get_mut(&item.id)
                        .expect("chapter");
                    entry.page_count = count;
                    entry.status = Status::Downloaded;
                    entry.failure = None;
                    state.save(&state_path)?;
                } else {
                    let msg = format!(
                        "Thư mục en đã tồn tại ({count} ảnh) nhưng không khớp số trang kỳ vọng ({}); không xóa file.",
                        item.expected_pages
                    );
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("download"),
                        format!("Tập {label}: lỗi: {msg}"),
                    ));
                    record_failure(
                        &mut state,
                        &state_path,
                        &manga_id,
                        &item.id,
                        "download",
                        msg,
                    )?;
                    failed_chapters += 1;
                    continue;
                }
            } else {
                progress.emit(Progress::info(
                    Some(&label),
                    Some("download"),
                    format!("Tập {label}: đang tải ảnh..."),
                ));
                match mangadex.download_chapter(&item.id, &en_dir).await {
                    Ok(count) => {
                        progress.emit(Progress::info(
                            Some(&label),
                            Some("download"),
                            format!("Tập {label}: đã tải {count} trang."),
                        ));
                        let entry = state
                            .mangas
                            .get_mut(&manga_id)
                            .expect("manga")
                            .chapters
                            .get_mut(&item.id)
                            .expect("chapter");
                        entry.page_count = count;
                        entry.status = Status::Downloaded;
                        entry.failure = None;
                        state.save(&state_path)?;
                    }
                    Err(err) => {
                        progress.emit(Progress::error(
                            Some(&label),
                            Some("download"),
                            format!("Tập {label}: tải lỗi: {err:#}"),
                        ));
                        record_failure(
                            &mut state,
                            &state_path,
                            &manga_id,
                            &item.id,
                            "download",
                            format!("{err:#}"),
                        )?;
                        failed_chapters += 1;
                        continue;
                    }
                }
            }
        }

        if cancel.is_cancelled() {
            progress.emit(Progress::info(
                Some(&label),
                Some("cancel"),
                "Đã dừng theo yêu cầu.",
            ));
            return Ok(TranslateOutcome::Cancelled);
        }

        // Step 2: Import into Koharu (or adopt pages already imported before crash).
        if state.mangas[&manga_id].chapters[&item.id].status == Status::Downloaded {
            let koharu = ensure_koharu(&mut koharu_slot, &mut connect_koharu).await?;
            let project = match ensure_chapter_project(
                koharu,
                &mut state,
                &state_path,
                &manga_id,
                &item.id,
                &label,
                &ch_dir,
                &vi_dir,
                progress,
            )
            .await
            {
                Ok(project) => project,
                Err(ProjectEnsureError::Fatal(err)) => return Err(err),
                Err(ProjectEnsureError::Chapter(msg)) => {
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("project"),
                        format!("Tập {label}: lỗi project: {msg}"),
                    ));
                    record_failure(
                        &mut state,
                        &state_path,
                        &manga_id,
                        &item.id,
                        "project",
                        msg,
                    )?;
                    failed_chapters += 1;
                    continue;
                }
            };

            let existing_before = state.mangas[&manga_id].chapters[&item.id]
                .pages_before
                .clone();
            if let Some(before) = existing_before {
                let before_set: BTreeSet<&str> = before.iter().map(String::as_str).collect();
                let cur_manga = manga_id.as_str();
                let cur_ch = item.id.as_str();
                let owned_by_others: BTreeSet<&str> = state
                    .mangas
                    .iter()
                    .flat_map(|(m_id, m)| {
                        m.chapters.iter().filter_map(move |(c_id, c)| {
                            if m_id == cur_manga && c_id == cur_ch {
                                None
                            } else {
                                Some(c.page_ids.iter().map(String::as_str))
                            }
                        })
                    })
                    .flatten()
                    .collect();
                let candidates: Vec<String> = project
                    .pages
                    .iter()
                    .filter(|p| {
                        !before_set.contains(p.id.as_str())
                            && !owned_by_others.contains(p.id.as_str())
                    })
                    .map(|p| p.id.clone())
                    .collect();
                if !candidates.is_empty() {
                    let en_stems: BTreeSet<String> =
                        sorted_image_stems(&en_dir)?.into_iter().collect();
                    let mut candidate_names = BTreeSet::new();
                    let mut missing_name = None;
                    for page_id in &candidates {
                        let detail = koharu.get_page(page_id).await?;
                        match detail.name.filter(|n| !n.is_empty()) {
                            Some(name) => {
                                candidate_names.insert(name);
                            }
                            None => {
                                missing_name = Some(page_id.clone());
                                break;
                            }
                        }
                    }

                    if missing_name.is_none() && candidate_names == en_stems {
                        progress.emit(Progress::info(
                            Some(&label),
                            Some("import"),
                            format!(
                                "Tập {label}: nhận lại {} trang đã import trước đó.",
                                candidates.len()
                            ),
                        ));
                        let entry = state
                            .mangas
                            .get_mut(&manga_id)
                            .expect("manga")
                            .chapters
                            .get_mut(&item.id)
                            .expect("chapter");
                        entry.page_ids = candidates;
                        entry.status = Status::Imported;
                        entry.failure = None;
                        state.save(&state_path)?;
                    } else {
                        let msg = if let Some(pid) = missing_name {
                            format!(
                                "Phát hiện trang mới chưa thuộc tập nào nhưng thiếu tên ({pid}); không tự nhận và không import lại."
                            )
                        } else {
                            format!(
                                "Phát hiện trang mới chưa thuộc tập nào nhưng tên không khớp thư mục en (en: {en_stems:?}, Koharu: {candidate_names:?}); không tự nhận và không import lại."
                            )
                        };
                        progress.emit(Progress::error(
                            Some(&label),
                            Some("import"),
                            format!("Tập {label}: {msg}"),
                        ));
                        record_failure(
                            &mut state,
                            &state_path,
                            &manga_id,
                            &item.id,
                            "import",
                            msg,
                        )?;
                        failed_chapters += 1;
                        continue;
                    }
                }
            }

            if state.mangas[&manga_id].chapters[&item.id].status == Status::Downloaded {
                let pages_before: Vec<String> =
                    project.pages.iter().map(|p| p.id.clone()).collect();
                let before_set: BTreeSet<String> = pages_before.iter().cloned().collect();
                {
                    let entry = state
                        .mangas
                        .get_mut(&manga_id)
                        .expect("manga")
                        .chapters
                        .get_mut(&item.id)
                        .expect("chapter");
                    entry.project_id = Some(project.id.clone());
                    entry.pages_before = Some(pages_before);
                }
                state.save(&state_path)?;

                progress.emit(Progress::info(
                    Some(&label),
                    Some("import"),
                    format!("Tập {label}: đang import vào Koharu..."),
                ));
                if let Err(err) = koharu.import(&en_dir).await {
                    if is_koharu_unavailable(&err) {
                        return Err(err);
                    }
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("import"),
                        format!("Tập {label}: import lỗi: {err:#}"),
                    ));
                    {
                        let entry = state
                            .mangas
                            .get_mut(&manga_id)
                            .expect("manga")
                            .chapters
                            .get_mut(&item.id)
                            .expect("chapter");
                        entry.pages_before = None;
                        if entry.project_file.is_none() {
                            entry.project_id = None;
                        }
                    }
                    record_failure(
                        &mut state,
                        &state_path,
                        &manga_id,
                        &item.id,
                        "import",
                        format!("{err:#}"),
                    )?;
                    failed_chapters += 1;
                    continue;
                }

                let after = koharu.get_project().await?;
                if after.id != project.id {
                    anyhow::bail!(
                        "Project Koharu đã đổi sang `{}` trong lúc import; hãy mở lại `{}`.",
                        after.id,
                        project.id
                    );
                }
                let new_ids: Vec<String> = after
                    .pages
                    .into_iter()
                    .filter(|p| !before_set.contains(&p.id))
                    .map(|p| p.id)
                    .collect();
                if new_ids.is_empty() {
                    let msg = "Không thấy trang mới nào sau khi import.".to_owned();
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("import"),
                        format!("Tập {label}: {msg}"),
                    ));
                    record_failure(&mut state, &state_path, &manga_id, &item.id, "import", msg)?;
                    failed_chapters += 1;
                    continue;
                }

                progress.emit(Progress::info(
                    Some(&label),
                    Some("import"),
                    format!("Tập {label}: đã import {} trang.", new_ids.len()),
                ));
                let entry = state
                    .mangas
                    .get_mut(&manga_id)
                    .expect("manga")
                    .chapters
                    .get_mut(&item.id)
                    .expect("chapter");
                entry.page_ids = new_ids;
                entry.status = Status::Imported;
                entry.failure = None;
                state.save(&state_path)?;
            }
        }

        if cancel.is_cancelled() {
            progress.emit(Progress::info(
                Some(&label),
                Some("cancel"),
                "Đã dừng theo yêu cầu.",
            ));
            return Ok(TranslateOutcome::Cancelled);
        }

        // Step 3: Translate and verify target language is Vietnamese.
        if state.mangas[&manga_id].chapters[&item.id].status == Status::Imported {
            let koharu = ensure_koharu(&mut koharu_slot, &mut connect_koharu).await?;
            let project = match ensure_chapter_project(
                koharu,
                &mut state,
                &state_path,
                &manga_id,
                &item.id,
                &label,
                &ch_dir,
                &vi_dir,
                progress,
            )
            .await
            {
                Ok(project) => project,
                Err(ProjectEnsureError::Fatal(err)) => return Err(err),
                Err(ProjectEnsureError::Chapter(msg)) => {
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("project"),
                        format!("Tập {label}: lỗi project: {msg}"),
                    ));
                    record_failure(
                        &mut state,
                        &state_path,
                        &manga_id,
                        &item.id,
                        "project",
                        msg,
                    )?;
                    failed_chapters += 1;
                    continue;
                }
            };

            let page_ids = state.mangas[&manga_id].chapters[&item.id].page_ids.clone();
            let project_ids: BTreeSet<&str> = project.pages.iter().map(|p| p.id.as_str()).collect();
            let missing_ids: Vec<&str> = page_ids
                .iter()
                .map(String::as_str)
                .filter(|id| !project_ids.contains(id))
                .collect();
            if !missing_ids.is_empty() {
                let msg = format!(
                    "Thiếu trang đã lưu trong project Koharu: {}",
                    missing_ids.join(", ")
                );
                progress.emit(Progress::error(
                    Some(&label),
                    Some("translate"),
                    format!("Tập {label}: {msg}"),
                ));
                record_failure(
                    &mut state,
                    &state_path,
                    &manga_id,
                    &item.id,
                    "translate",
                    msg,
                )?;
                failed_chapters += 1;
                continue;
            }

            let saved_failed = state.mangas[&manga_id].chapters[&item.id]
                .failed_pages
                .clone();
            let can_retry_failed = !saved_failed.is_empty()
                && saved_failed
                    .iter()
                    .all(|fp| project_ids.contains(fp.page.as_str()));

            if can_retry_failed {
                let mut chapter_failed = false;
                let groups = group_failed_pages(&page_ids, &saved_failed);
                let mut remaining_failed = saved_failed;
                let mut all_page_failures = Vec::new();

                for (stages, group_pages) in groups {
                    if cancel.is_cancelled() {
                        progress.emit(Progress::info(
                            Some(&label),
                            Some("cancel"),
                            "Đã dừng theo yêu cầu.",
                        ));
                        return Ok(TranslateOutcome::Cancelled);
                    }
                    progress.emit(Progress::info(
                        Some(&label),
                        Some("translate"),
                        format!(
                            "Tập {label}: chạy lại {} trang lỗi từ bước {} ({})...",
                            group_pages.len(),
                            stages[0],
                            stages.join(", ")
                        ),
                    ));
                    let run_report = match koharu.run_to_end(&group_pages, stages).await {
                        Ok(r) => r,
                        Err(err) => {
                            if is_koharu_unavailable(&err) {
                                return Err(err);
                            }
                            progress.emit(Progress::error(
                                Some(&label),
                                Some("translate"),
                                format!("Tập {label}: dịch lỗi: {err:#}"),
                            ));
                            record_failure(
                                &mut state,
                                &state_path,
                                &manga_id,
                                &item.id,
                                "translate",
                                format!("{err:#}"),
                            )?;
                            chapter_failed = true;
                            break;
                        }
                    };

                    match run_report.outcome {
                        RunOutcome::Done => {
                            let group_set: BTreeSet<&str> =
                                group_pages.iter().map(String::as_str).collect();
                            remaining_failed.retain(|fp| !group_set.contains(fp.page.as_str()));
                            for fp in dedup_failed_pages(&run_report.page_failures) {
                                remaining_failed.retain(|existing| existing.page != fp.page);
                                remaining_failed.push(fp);
                            }
                            all_page_failures.extend(run_report.page_failures);
                            // Only persist partial progress while failed pages remain;
                            // clearing failed_pages happens atomically with Status::Translated.
                            if !remaining_failed.is_empty() {
                                state
                                    .mangas
                                    .get_mut(&manga_id)
                                    .expect("manga")
                                    .chapters
                                    .get_mut(&item.id)
                                    .expect("chapter")
                                    .failed_pages = remaining_failed.clone();
                                state.save(&state_path)?;
                            }
                        }
                        RunOutcome::Failed { reason } => {
                            progress.emit(Progress::error(
                                Some(&label),
                                Some("translate"),
                                format!("Tập {label}: run thất bại: {reason}"),
                            ));
                            record_failure(
                                &mut state,
                                &state_path,
                                &manga_id,
                                &item.id,
                                "translate",
                                reason,
                            )?;
                            chapter_failed = true;
                            break;
                        }
                        RunOutcome::Stopped => {
                            let msg = "Lượt dịch bị dừng.".to_owned();
                            progress.emit(Progress::error(
                                Some(&label),
                                Some("translate"),
                                format!("Tập {label}: {msg}"),
                            ));
                            record_failure(
                                &mut state,
                                &state_path,
                                &manga_id,
                                &item.id,
                                "translate",
                                msg,
                            )?;
                            chapter_failed = true;
                            break;
                        }
                    }
                }

                if chapter_failed {
                    failed_chapters += 1;
                    continue;
                }

                if !all_page_failures.is_empty() {
                    let msg = format_page_failures(&page_ids, &all_page_failures);
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("translate"),
                        format!("Tập {label}: có trang lỗi: {msg}"),
                    ));
                    record_failure(
                        &mut state,
                        &state_path,
                        &manga_id,
                        &item.id,
                        "translate",
                        msg,
                    )?;
                    failed_chapters += 1;
                    continue;
                }
            } else {
                progress.emit(Progress::info(
                    Some(&label),
                    Some("translate"),
                    format!("Tập {label}: đang dịch {} trang...", page_ids.len()),
                ));
                let run_report = match koharu.run_to_end(&page_ids, ALL_STAGES).await {
                    Ok(r) => r,
                    Err(err) => {
                        if is_koharu_unavailable(&err) {
                            return Err(err);
                        }
                        progress.emit(Progress::error(
                            Some(&label),
                            Some("translate"),
                            format!("Tập {label}: dịch lỗi: {err:#}"),
                        ));
                        record_failure(
                            &mut state,
                            &state_path,
                            &manga_id,
                            &item.id,
                            "translate",
                            format!("{err:#}"),
                        )?;
                        failed_chapters += 1;
                        continue;
                    }
                };

                match run_report.outcome {
                    RunOutcome::Done => {}
                    RunOutcome::Failed { reason } => {
                        progress.emit(Progress::error(
                            Some(&label),
                            Some("translate"),
                            format!("Tập {label}: run thất bại: {reason}"),
                        ));
                        state
                            .mangas
                            .get_mut(&manga_id)
                            .expect("manga")
                            .chapters
                            .get_mut(&item.id)
                            .expect("chapter")
                            .failed_pages
                            .clear();
                        record_failure(
                            &mut state,
                            &state_path,
                            &manga_id,
                            &item.id,
                            "translate",
                            reason,
                        )?;
                        failed_chapters += 1;
                        continue;
                    }
                    RunOutcome::Stopped => {
                        let msg = "Lượt dịch bị dừng.".to_owned();
                        progress.emit(Progress::error(
                            Some(&label),
                            Some("translate"),
                            format!("Tập {label}: {msg}"),
                        ));
                        state
                            .mangas
                            .get_mut(&manga_id)
                            .expect("manga")
                            .chapters
                            .get_mut(&item.id)
                            .expect("chapter")
                            .failed_pages
                            .clear();
                        record_failure(
                            &mut state,
                            &state_path,
                            &manga_id,
                            &item.id,
                            "translate",
                            msg,
                        )?;
                        failed_chapters += 1;
                        continue;
                    }
                }

                if !run_report.page_failures.is_empty() {
                    let msg = format_page_failures(&page_ids, &run_report.page_failures);
                    state
                        .mangas
                        .get_mut(&manga_id)
                        .expect("manga")
                        .chapters
                        .get_mut(&item.id)
                        .expect("chapter")
                        .failed_pages = dedup_failed_pages(&run_report.page_failures);
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("translate"),
                        format!("Tập {label}: có trang lỗi: {msg}"),
                    ));
                    record_failure(
                        &mut state,
                        &state_path,
                        &manga_id,
                        &item.id,
                        "translate",
                        msg,
                    )?;
                    failed_chapters += 1;
                    continue;
                }
            }

            for page_id in &page_ids {
                let detail = koharu.get_page(page_id).await?;
                let mut translated_count = 0usize;
                let mut wrong_lang = None;
                check_layers(&detail.layers, &mut translated_count, &mut wrong_lang);

                if let Some(lang) = wrong_lang {
                    let page_disp = page_label(&page_ids, page_id);
                    let msg = format!(
                        "Tập {label}: {page_disp} được dịch sang `{lang}` không phải tiếng Việt. Hãy đặt ngôn ngữ đích trong Koharu là tiếng Việt (vi) rồi chạy lại."
                    );
                    let entry = state
                        .mangas
                        .get_mut(&manga_id)
                        .expect("manga")
                        .chapters
                        .get_mut(&item.id)
                        .expect("chapter");
                    entry.status = Status::Imported;
                    entry.failed_pages.clear();
                    entry.failure = Some(Failure {
                        step: "language_check".to_owned(),
                        message: msg.clone(),
                    });
                    state.save(&state_path)?;
                    anyhow::bail!("{msg}");
                }

                if translated_count == 0 {
                    progress.emit(Progress::warning(
                        Some(&label),
                        Some("language_check"),
                        format!(
                            "Cảnh báo: tập {label}, {} không có khối dịch nào.",
                            page_label(&page_ids, page_id)
                        ),
                    ));
                }
            }

            progress.emit(Progress::info(
                Some(&label),
                Some("translate"),
                format!("Tập {label}: đã dịch xong."),
            ));
            let entry = state
                .mangas
                .get_mut(&manga_id)
                .expect("manga")
                .chapters
                .get_mut(&item.id)
                .expect("chapter");
            entry.status = Status::Translated;
            entry.failed_pages.clear();
            entry.failure = None;
            state.save(&state_path)?;
        }

        if cancel.is_cancelled() {
            progress.emit(Progress::info(
                Some(&label),
                Some("cancel"),
                "Đã dừng theo yêu cầu.",
            ));
            return Ok(TranslateOutcome::Cancelled);
        }

        // Step 4: Export to vi/[chapter].part, verify against en, then move into vi/[chapter].
        if state.mangas[&manga_id].chapters[&item.id].status == Status::Translated {
            let koharu = ensure_koharu(&mut koharu_slot, &mut connect_koharu).await?;
            let _project = match ensure_chapter_project(
                koharu,
                &mut state,
                &state_path,
                &manga_id,
                &item.id,
                &label,
                &ch_dir,
                &vi_dir,
                progress,
            )
            .await
            {
                Ok(project) => project,
                Err(ProjectEnsureError::Fatal(err)) => return Err(err),
                Err(ProjectEnsureError::Chapter(msg)) => {
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("project"),
                        format!("Tập {label}: lỗi project: {msg}"),
                    ));
                    record_failure(
                        &mut state,
                        &state_path,
                        &manga_id,
                        &item.id,
                        "project",
                        msg,
                    )?;
                    failed_chapters += 1;
                    continue;
                }
            };

            let page_ids = state.mangas[&manga_id].chapters[&item.id].page_ids.clone();
            progress.emit(Progress::info(
                Some(&label),
                Some("export"),
                format!("Tập {label}: đang export sang thư mục vi..."),
            ));
            let exported_count = match export_and_replace(
                koharu,
                &en_dir,
                &vi_dir,
                &page_ids,
                config.image_format.clone(),
            )
            .await
            {
                Ok(count) => count,
                Err(ExportError::Unavailable(err)) => return Err(err),
                Err(ExportError::Export(err)) => {
                    progress.emit(Progress::error(
                        Some(&label),
                        Some("export"),
                        format!("Tập {label}: export lỗi: {err:#}"),
                    ));
                    record_failure(
                        &mut state,
                        &state_path,
                        &manga_id,
                        &item.id,
                        "export",
                        format!("{err:#}"),
                    )?;
                    failed_chapters += 1;
                    continue;
                }
                Err(ExportError::Other(err)) => return Err(err),
            };

            progress.emit(Progress::info(
                Some(&label),
                Some("export"),
                format!(
                    "Tập {label}: đã lưu {exported_count} ảnh vào {}.",
                    vi_dir.display()
                ),
            ));
            let entry = state
                .mangas
                .get_mut(&manga_id)
                .expect("manga")
                .chapters
                .get_mut(&item.id)
                .expect("chapter");
            entry.status = Status::Saved;
            entry.failure = None;
            state.save(&state_path)?;
        }
    }

    if failed_chapters > 0 {
        anyhow::bail!("Hoàn tất nhưng có {failed_chapters} tập bị lỗi.");
    }

    Ok(TranslateOutcome::Completed)
}

pub async fn approve<K, F, Fut>(
    config: &Config,
    config_path: &Path,
    link: &str,
    chapter: &str,
    mut connect_koharu: F,
    progress: &dyn ProgressSink,
) -> anyhow::Result<usize>
where
    K: KoharuApi,
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<K>>,
{
    let (state_path, lock_path) = state_paths(config_path);
    let _lock = StateLock::acquire(&lock_path)?;
    let mut state = State::load(&state_path)?;
    let manga_id = mangadex::parse_manga_id(link)?;

    // 1. Chapter exists in state.json (no MangaDex call).
    let (manga_dir, chapter_id, entry_snapshot) = {
        let Some(manga) = state.mangas.get(&manga_id) else {
            anyhow::bail!("Không tìm thấy truyện `{manga_id}` trong state.json.");
        };
        let Some((ch_id, entry)) = manga
            .chapters
            .iter()
            .find(|(_, e)| mangadex::same_chapter_number(e.chapter.as_deref(), Some(chapter)))
        else {
            anyhow::bail!("Không tìm thấy tập `{chapter}` trong state.json.");
        };
        (manga.dir.clone(), ch_id.clone(), entry.clone())
    };

    // 2. Status must be Saved or Approved.
    match entry_snapshot.status {
        Status::Saved | Status::Approved => {}
        other => {
            let reason = match other {
                Status::Uploading => "đang uploading, không thể duyệt lại",
                Status::Uploaded => "đã uploaded lên MangaDex, không thể duyệt lại",
                _ => "chưa ở trạng thái saved",
            };
            anyhow::bail!(
                "Không thể duyệt tập `{chapter}` (trạng thái hiện tại: {other:?}): {reason}."
            );
        }
    }

    let en_dir = library::chapter_path(&config.library_dir, &manga_dir, "en", &entry_snapshot.dir);
    let vi_dir = library::chapter_path(&config.library_dir, &manga_dir, "vi", &entry_snapshot.dir);
    let label = entry_snapshot.chapter.as_deref().unwrap_or("oneshot");

    // 3. Ensure Koharu has the chapter's project open (legacy: must match saved project_id).
    let koharu = connect_koharu().await?;
    let project = match ensure_chapter_project(
        &koharu,
        &mut state,
        &state_path,
        &manga_id,
        &chapter_id,
        label,
        &entry_snapshot.dir,
        &vi_dir,
        progress,
    )
    .await
    {
        Ok(project) => project,
        Err(ProjectEnsureError::Fatal(err)) => return Err(err),
        Err(ProjectEnsureError::Chapter(msg)) => anyhow::bail!("{msg}"),
    };

    // 4. All saved page_ids must exist in the open Koharu project.
    let missing_ids = find_missing_page_ids(&entry_snapshot.page_ids, &project);
    if !missing_ids.is_empty() {
        anyhow::bail!(
            "Thiếu trang đã lưu trong project Koharu: {}",
            missing_ids.join(", ")
        );
    }

    progress.emit(Progress::info(
        Some(label),
        Some("approve"),
        format!("Tập {label}: đang export lại để duyệt..."),
    ));
    let exported_count = match export_and_replace(
        &koharu,
        &en_dir,
        &vi_dir,
        &entry_snapshot.page_ids,
        config.image_format.clone(),
    )
    .await
    {
        Ok(count) => count,
        Err(ExportError::Export(err)) => {
            record_failure(
                &mut state,
                &state_path,
                &manga_id,
                &chapter_id,
                "export",
                format!("{err:#}"),
            )?;
            return Err(err);
        }
        Err(ExportError::Unavailable(err) | ExportError::Other(err)) => {
            return Err(err);
        }
    };

    let entry = state
        .mangas
        .get_mut(&manga_id)
        .expect("manga")
        .chapters
        .get_mut(&chapter_id)
        .expect("chapter");
    entry.status = Status::Approved;
    entry.failure = None;
    state.save(&state_path)?;

    progress.emit(Progress::info(
        Some(label),
        Some("approve"),
        format!(
            "Tập {label}: đã duyệt và lưu {exported_count} ảnh vào {}.",
            vi_dir.display()
        ),
    ));
    Ok(exported_count)
}

pub const MAX_UPLOAD_FILES: usize = 500;
pub const MAX_UPLOAD_FILE_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_UPLOAD_TOTAL_BYTES: u64 = 150 * 1024 * 1024;
pub const MAX_UPLOAD_DIMENSION: u32 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub label: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRunReport {
    pub passed: bool,
    pub checks: Vec<CheckResult>,
    pub output: String,
}

fn is_koharu_project_sidecar(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".khr") || lower.ends_with(".khr-wal") || lower.ends_with(".khr-journal")
}

pub fn upload_dry_run(
    config: &Config,
    config_path: &Path,
    link: &str,
    chapter: &str,
) -> anyhow::Result<DryRunReport> {
    let (state_path, _) = state_paths(config_path);
    let state = State::load(&state_path)?;
    let manga_id = mangadex::parse_manga_id(link)?;

    let Some(manga) = state.mangas.get(&manga_id) else {
        anyhow::bail!("Không tìm thấy truyện `{manga_id}` trong state.json.");
    };
    let Some((_, entry)) = manga
        .chapters
        .iter()
        .find(|(_, e)| mangadex::same_chapter_number(e.chapter.as_deref(), Some(chapter)))
    else {
        anyhow::bail!("Không tìm thấy tập `{chapter}` trong state.json.");
    };

    let vi_dir = library::chapter_path(&config.library_dir, &manga.dir, "vi", &entry.dir);
    let chapter_label = entry.chapter.as_deref().unwrap_or("oneshot");

    let mut dir_err: Option<String> = None;
    let mut files: Vec<PathBuf> = Vec::new();
    match fs::read_dir(&vi_dir) {
        Ok(entries) => {
            for item in entries {
                match item {
                    Ok(e) => {
                        let p = e.path();
                        if p.is_file() && !is_koharu_project_sidecar(&p) {
                            files.push(p);
                        }
                    }
                    Err(err) => {
                        dir_err = Some(format!("lỗi đọc mục trong {}: {err}", vi_dir.display()));
                        break;
                    }
                }
            }
            files.sort();
        }
        Err(err) => {
            dir_err = Some(format!(
                "không đọc được thư mục {}: {err}",
                vi_dir.display()
            ));
        }
    }

    let mut total_bytes: u64 = 0;
    let mut bad_format: Vec<String> = Vec::new();
    let mut oversized_files: Vec<String> = Vec::new();
    let mut bad_dims: Vec<String> = Vec::new();

    if dir_err.is_none() {
        for path in &files {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();

            let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            total_bytes = total_bytes.saturating_add(len);
            if len > MAX_UPLOAD_FILE_BYTES {
                oversized_files.push(format!("{name} ({:.2} MB)", len as f64 / (1024.0 * 1024.0)));
            }

            let file = match fs::File::open(path) {
                Ok(f) => f,
                Err(err) => {
                    bad_format.push(format!("{name} (lỗi mở: {err})"));
                    continue;
                }
            };
            let reader = match image::ImageReader::new(std::io::BufReader::new(file))
                .with_guessed_format()
            {
                Ok(r) => r,
                Err(err) => {
                    bad_format.push(format!("{name} (lỗi đọc header: {err})"));
                    continue;
                }
            };
            match reader.format() {
                Some(image::ImageFormat::Jpeg | image::ImageFormat::Png) => {}
                Some(other) => {
                    bad_format.push(format!("{name} ({other:?})"));
                    continue;
                }
                None => {
                    bad_format.push(format!("{name} (không nhận dạng được ảnh)"));
                    continue;
                }
            }
            match reader.into_dimensions() {
                Ok((w, h)) => {
                    if w >= MAX_UPLOAD_DIMENSION || h >= MAX_UPLOAD_DIMENSION {
                        bad_dims.push(format!("{name} ({w}×{h} px)"));
                    }
                }
                Err(err) => {
                    bad_dims.push(format!("{name} (lỗi đọc kích thước: {err})"));
                }
            }
        }
    }

    let dir_ok = dir_err.is_none();
    let status_ok = entry.status == Status::Approved;
    let count_ok = dir_ok && (1..=MAX_UPLOAD_FILES).contains(&files.len());
    let format_ok = dir_ok && bad_format.is_empty();
    let file_size_ok = dir_ok && oversized_files.is_empty();
    let total_size_ok = dir_ok && total_bytes <= MAX_UPLOAD_TOTAL_BYTES;
    let dims_ok = dir_ok && bad_dims.is_empty();

    let checks = vec![
        CheckResult {
            label: "Tập đã approved".to_owned(),
            passed: status_ok,
            detail: format!("trạng thái hiện tại: {:?}", entry.status),
        },
        CheckResult {
            label: "Có 1 đến 500 ảnh".to_owned(),
            passed: count_ok,
            detail: match &dir_err {
                Some(e) => e.clone(),
                None => format!("{} ảnh", files.len()),
            },
        },
        CheckResult {
            label: "Ảnh là JPEG hoặc PNG".to_owned(),
            passed: format_ok,
            detail: if let Some(e) = &dir_err {
                e.clone()
            } else if bad_format.is_empty() {
                "hợp lệ theo nội dung".to_owned()
            } else {
                bad_format.join(", ")
            },
        },
        CheckResult {
            label: "Mỗi file tối đa 20 MB".to_owned(),
            passed: file_size_ok,
            detail: if let Some(e) = &dir_err {
                e.clone()
            } else if oversized_files.is_empty() {
                "tất cả đạt".to_owned()
            } else {
                oversized_files.join(", ")
            },
        },
        CheckResult {
            label: "Tổng dung lượng tối đa 150 MB".to_owned(),
            passed: total_size_ok,
            detail: if let Some(e) = &dir_err {
                e.clone()
            } else {
                format!(
                    "{:.2} MB ({total_bytes} byte)",
                    total_bytes as f64 / (1024.0 * 1024.0)
                )
            },
        },
        CheckResult {
            label: "Mỗi chiều dưới 10.000 px".to_owned(),
            passed: dims_ok,
            detail: if let Some(e) = &dir_err {
                e.clone()
            } else if bad_dims.is_empty() {
                "tất cả đạt".to_owned()
            } else {
                bad_dims.join(", ")
            },
        },
    ];

    let passed = checks.iter().all(|c| c.passed);

    let mut out = String::new();
    out.push_str(&format!("Truyện: {} ({manga_id})\n", manga.title));
    out.push_str(&format!("Tập: {chapter_label}\n"));
    out.push_str("Ngôn ngữ: vi\n");
    if config.upload.group_ids.is_empty() {
        out.push_str("Nhóm dịch: (trống)\n");
        out.push_str("Cảnh báo: upload.group_ids đang rỗng (sẽ đăng cá nhân).\n");
    } else {
        out.push_str(&format!(
            "Nhóm dịch: {}\n",
            config.upload.group_ids.join(", ")
        ));
    }
    out.push_str(&format!("Số ảnh: {}\n", files.len()));
    out.push_str(&format!(
        "Tổng dung lượng: {:.2} MB ({total_bytes} byte)\n",
        total_bytes as f64 / (1024.0 * 1024.0)
    ));
    out.push_str("Kiểm tra điều kiện:\n");
    for check in &checks {
        let mark = if check.passed {
            "ĐẠT"
        } else {
            "KHÔNG ĐẠT"
        };
        out.push_str(&format!("  [{mark}] {} ({})\n", check.label, check.detail));
    }

    Ok(DryRunReport {
        passed,
        checks,
        output: out,
    })
}

pub fn check_upload_enabled(config: &Config) -> anyhow::Result<()> {
    if !config.upload.enabled {
        anyhow::bail!(
            "Đăng truyện đang tắt. Để bật, đặt `enabled = true` trong mục `[upload]` của config.toml (chỉ bật sau khi đã xem xét quy định MangaDex)."
        );
    }
    anyhow::bail!("Phần đăng thật lên MangaDex chưa được mở (thuộc Task 10b).");
}

pub fn format_status(config_path: &Path, upload_enabled: bool) -> anyhow::Result<String> {
    let (state_path, _) = state_paths(config_path);
    let state = State::load(&state_path)?;
    let upload_line = if upload_enabled {
        "Đăng truyện: bật\n"
    } else {
        "Đăng truyện: tắt\n"
    };
    if state.mangas.is_empty() {
        return Ok(format!("Chưa có dữ liệu trạng thái nào.\n{upload_line}"));
    }

    let mut out = String::new();
    for (manga_id, manga) in &state.mangas {
        out.push_str(&format!(
            "Truyện: {} [{}] ({manga_id})\n",
            manga.title, manga.dir
        ));
        for chapter in manga.chapters.values() {
            let num = chapter.chapter.as_deref().unwrap_or("oneshot");
            let status_json = serde_json::to_string(&chapter.status).unwrap_or_default();
            let status = status_json.trim_matches('"');
            out.push_str(&format!(
                "  - {} (tập {num}) | {} | {} trang",
                chapter.dir, status, chapter.page_count
            ));
            if let Some(failure) = &chapter.failure {
                out.push_str(&format!(" | Lỗi [{}]: {}", failure.step, failure.message));
            }
            out.push('\n');
        }
    }
    out.push_str(upload_line);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::koharu::{
        KoharuUnavailableError, LayerNode, PageFailure, PageInfo, RunOutcome, TranslationInfo,
    };
    use crate::progress::{CancelFlag, Progress, ProgressLevel, ProgressSink};
    use crate::state::{ChapterEntry, MangaEntry, State, Status};

    #[derive(Clone, Default)]
    struct RecordingProgress(Arc<Mutex<Vec<Progress>>>);

    impl RecordingProgress {
        fn events(&self) -> Vec<Progress> {
            self.0.lock().expect("lock").clone()
        }
    }

    impl ProgressSink for RecordingProgress {
        fn emit(&self, event: Progress) {
            self.0.lock().expect("lock").push(event);
        }
    }

    use super::*;

    const MANGA_ID: &str = "08ff391a-7991-4c43-8741-531d7d0b2165";

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let id = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "koharu-auto-pipe-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn config(&self) -> (Config, PathBuf) {
            let cfg_path = self.0.join("config.toml");
            let cfg = Config {
                library_dir: self.0.join("truyen"),
                koharu_url: "http://127.0.0.1:7878/mcp".to_owned(),
                image_format: ImageFormat::Jpeg { quality: 90 },
                upload: crate::config::UploadConfig::default(),
            };
            (cfg, cfg_path)
        }

        fn state_path(&self) -> PathBuf {
            self.0.join("state.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_chapter(id: &str, num: &str, pages: usize) -> Chapter {
        Chapter {
            id: id.to_owned(),
            volume: None,
            chapter: Some(num.to_owned()),
            title: None,
            language: "en".to_owned(),
            pages,
            external_url: None,
            is_unavailable: false,
            groups: vec!["Group A".to_owned()],
        }
    }

    #[derive(Clone)]
    struct FakeMangaDex {
        title: String,
        chapters: Vec<Chapter>,
        downloads: Arc<Mutex<Vec<String>>>,
    }

    impl FakeMangaDex {
        fn new(title: &str, chapters: Vec<Chapter>) -> Self {
            Self {
                title: title.to_owned(),
                chapters,
                downloads: Arc::default(),
            }
        }
    }

    impl MangaDexApi for FakeMangaDex {
        async fn manga_title(&self, _manga_id: &str) -> anyhow::Result<String> {
            Ok(self.title.clone())
        }

        async fn feed(&self, _manga_id: &str) -> anyhow::Result<Vec<Chapter>> {
            Ok(self.chapters.clone())
        }

        async fn download_chapter(&self, chapter_id: &str, dest: &Path) -> anyhow::Result<usize> {
            self.downloads
                .lock()
                .expect("lock")
                .push(chapter_id.to_owned());
            let count = self
                .chapters
                .iter()
                .find(|c| c.id == chapter_id)
                .map_or(2, |c| c.pages);
            fs::create_dir_all(dest).expect("create en dest");
            for i in 1..=count {
                fs::write(dest.join(format!("{i:03}.jpg")), b"img").expect("write img");
            }
            Ok(count)
        }
    }

    struct FakeKoharuState {
        project_id: String,
        pages: Vec<String>,
        no_project_open: bool,
        projects: BTreeMap<PathBuf, (String, Vec<String>)>,
        open_path: Option<PathBuf>,
        next_project_seq: usize,
        create_calls: Vec<(String, PathBuf)>,
        open_calls: Vec<(String, PathBuf)>,
        create_err: Option<String>,
        open_err: Option<String>,
        fail_after_create: bool,
        page_names: BTreeMap<String, Option<String>>,
        imports: usize,
        runs: usize,
        run_calls: Vec<(Vec<String>, Vec<String>)>,
        get_page_calls: Vec<String>,
        exports: usize,
        next_page_ids: VecDeque<Vec<String>>,
        page_details: BTreeMap<String, PageDetail>,
        default_lang: Option<String>,
        run_reports: VecDeque<RunReport>,
        export_names: Option<Vec<String>>,
        export_err: Option<String>,
        import_err: Option<String>,
        fail_after_import: bool,
        unavailable_on_get_project: bool,
        unavailable_on_get_page: bool,
        cancel_on_import: Option<CancelFlag>,
    }

    impl Default for FakeKoharuState {
        fn default() -> Self {
            Self {
                project_id: "proj-1".to_owned(),
                pages: Vec::new(),
                no_project_open: false,
                projects: BTreeMap::new(),
                open_path: None,
                next_project_seq: 100,
                create_calls: Vec::new(),
                open_calls: Vec::new(),
                create_err: None,
                open_err: None,
                fail_after_create: false,
                page_names: BTreeMap::new(),
                imports: 0,
                runs: 0,
                run_calls: Vec::new(),
                get_page_calls: Vec::new(),
                exports: 0,
                next_page_ids: VecDeque::new(),
                page_details: BTreeMap::new(),
                default_lang: Some("vi".to_owned()),
                run_reports: VecDeque::new(),
                export_names: None,
                export_err: None,
                import_err: None,
                fail_after_import: false,
                unavailable_on_get_project: false,
                unavailable_on_get_page: false,
                cancel_on_import: None,
            }
        }
    }

    #[derive(Clone)]
    struct FakeKoharu(Arc<Mutex<FakeKoharuState>>);

    impl FakeKoharu {
        fn new(state: FakeKoharuState) -> Self {
            Self(Arc::new(Mutex::new(state)))
        }
    }

    impl KoharuApi for FakeKoharu {
        async fn create_project(&self, name: &str, folder: &Path) -> anyhow::Result<()> {
            let mut st = self.0.lock().expect("lock");
            st.create_calls.push((name.to_owned(), folder.to_path_buf()));
            if let Some(msg) = st.create_err.take() {
                anyhow::bail!("{msg}");
            }
            let path = library::project_file_path(folder, name);
            if path.exists() {
                anyhow::bail!("a project at {} already exists", path.display());
            }
            if let Some(old_path) = st.open_path.take() {
                let id = st.project_id.clone();
                let pages = st.pages.clone();
                st.projects.insert(old_path, (id, pages));
            }
            fs::write(&path, format!("fake-khr:{name}")).expect("write fake khr");
            let new_id = format!("proj-{}", st.next_project_seq);
            st.next_project_seq += 1;
            st.projects
                .insert(path.clone(), (new_id.clone(), Vec::new()));
            st.open_path = Some(path);
            st.project_id = new_id;
            st.pages = Vec::new();
            st.no_project_open = false;
            if st.fail_after_create {
                st.fail_after_create = false;
                return Err(
                    KoharuUnavailableError("ngắt ngay sau create_project".to_owned()).into(),
                );
            }
            Ok(())
        }

        async fn open_project(&self, name: &str, folder: &Path) -> anyhow::Result<()> {
            let mut st = self.0.lock().expect("lock");
            st.open_calls.push((name.to_owned(), folder.to_path_buf()));
            if let Some(msg) = st.open_err.take() {
                anyhow::bail!("{msg}");
            }
            let path = library::project_file_path(folder, name);
            if !path.exists() {
                anyhow::bail!("failed to open {}", path.display());
            }
            if let Some(old_path) = st.open_path.take() {
                let id = st.project_id.clone();
                let pages = st.pages.clone();
                st.projects.insert(old_path, (id, pages));
            }
            let (id, pages) = match st.projects.get(&path).cloned() {
                Some(existing) => existing,
                None => {
                    let new_id = format!("proj-{}", st.next_project_seq);
                    st.next_project_seq += 1;
                    st.projects
                        .insert(path.clone(), (new_id.clone(), Vec::new()));
                    (new_id, Vec::new())
                }
            };
            st.open_path = Some(path);
            st.project_id = id;
            st.pages = pages;
            st.no_project_open = false;
            Ok(())
        }

        async fn get_project(&self) -> anyhow::Result<ProjectInfo> {
            let st = self.0.lock().expect("lock");
            if st.unavailable_on_get_project {
                return Err(KoharuUnavailableError("Koharu đang tắt".to_owned()).into());
            }
            if st.no_project_open {
                return Err(KoharuUnavailableError(
                    "Koharu chưa mở project nào (hãy mở một project .khr trong app Koharu). Chi tiết: no project is open"
                        .to_owned(),
                )
                .into());
            }
            Ok(ProjectInfo {
                id: st.project_id.clone(),
                pages: st
                    .pages
                    .iter()
                    .map(|id| PageInfo {
                        id: id.clone(),
                        texts: 1,
                        translated: 1,
                    })
                    .collect(),
            })
        }

        async fn unload(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn get_page(&self, page_id: &str) -> anyhow::Result<PageDetail> {
            let mut st = self.0.lock().expect("lock");
            st.get_page_calls.push(page_id.to_owned());
            if st.unavailable_on_get_page {
                return Err(
                    KoharuUnavailableError("Koharu mất kết nối ở get_page".to_owned()).into(),
                );
            }
            if let Some(detail) = st.page_details.get(page_id) {
                return Ok(detail.clone());
            }
            let name = st
                .page_names
                .get(page_id)
                .cloned()
                .unwrap_or_else(|| page_id.rsplit('-').next().map(str::to_owned));
            let translation = st.default_lang.as_ref().map(|lang| TranslationInfo {
                language: Some(lang.clone()),
            });
            Ok(PageDetail {
                name,
                layers: vec![LayerNode {
                    kind: "balloon".to_owned(),
                    translation: None,
                    children: vec![LayerNode {
                        kind: "block".to_owned(),
                        translation,
                        children: Vec::new(),
                    }],
                }],
            })
        }

        async fn import(&self, path: &Path) -> anyhow::Result<()> {
            let mut st = self.0.lock().expect("lock");
            st.imports += 1;
            if let Some(msg) = st.import_err.take() {
                anyhow::bail!("{msg}");
            }
            let mut names: Vec<String> = fs::read_dir(path)
                .expect("read import dir")
                .filter_map(|e| {
                    e.ok()?
                        .path()
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                })
                .collect();
            names.sort();
            let added = st.next_page_ids.pop_front().unwrap_or_else(|| {
                let n = st.imports;
                names
                    .iter()
                    .map(|s| {
                        let id = format!("id-{n}-{s}");
                        id
                    })
                    .collect()
            });
            for (idx, id) in added.iter().enumerate() {
                if !st.page_names.contains_key(id) {
                    let mapped = names.get(idx).or_else(|| names.last()).cloned();
                    st.page_names.insert(id.clone(), mapped);
                }
            }
            st.pages.extend(added);
            if let Some(cur) = st.open_path.clone() {
                let id = st.project_id.clone();
                let pages = st.pages.clone();
                st.projects.insert(cur, (id, pages));
            }
            if st.fail_after_import {
                st.fail_after_import = false;
                return Err(KoharuUnavailableError("ngắt ngay sau import".to_owned()).into());
            }
            if let Some(flag) = st.cancel_on_import.take() {
                flag.cancel();
            }
            Ok(())
        }

        async fn run_to_end(&self, pages: &[String], stages: &[&str]) -> anyhow::Result<RunReport> {
            let mut st = self.0.lock().expect("lock");
            st.runs += 1;
            st.run_calls.push((
                pages.to_vec(),
                stages.iter().map(|s| (*s).to_owned()).collect(),
            ));
            Ok(st.run_reports.pop_front().unwrap_or(RunReport {
                outcome: RunOutcome::Done,
                page_failures: Vec::new(),
            }))
        }

        async fn export(
            &self,
            dest: &Path,
            pages: &[String],
            _format: ImageFormat,
        ) -> anyhow::Result<Vec<String>> {
            let mut st = self.0.lock().expect("lock");
            st.exports += 1;
            if let Some(msg) = st.export_err.clone() {
                anyhow::bail!("{msg}");
            }
            fs::create_dir_all(dest).expect("create export dest");
            let names = st
                .export_names
                .clone()
                .unwrap_or_else(|| (1..=pages.len()).map(|i| format!("{i:03}.jpg")).collect());
            for name in &names {
                fs::write(dest.join(name), b"translated").expect("write exported");
            }
            Ok(names)
        }
    }

    fn vi_and_null_block_page(lang: &str) -> PageDetail {
        PageDetail {
            name: Some("001".to_owned()),
            layers: vec![LayerNode {
                kind: "panel".to_owned(),
                translation: None,
                children: vec![
                    LayerNode {
                        kind: "block".to_owned(),
                        translation: None,
                        children: Vec::new(),
                    },
                    LayerNode {
                        kind: "block".to_owned(),
                        translation: Some(TranslationInfo {
                            language: Some(lang.to_owned()),
                        }),
                        children: Vec::new(),
                    },
                ],
            }],
        }
    }

    #[tokio::test]
    async fn resumes_after_import_crash_without_reimporting_and_skips_when_saved() {
        let dir = TempDir::new("resume");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-23", "23", 2)]);
        let koharu = FakeKoharu::new(FakeKoharuState {
            fail_after_import: true,
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["023".to_owned()],
            limit: None,
        };

        // First run crashes right after Koharu imported pages.
        let k1 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k1.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );
        assert_eq!(koharu.0.lock().expect("lock").imports, 1);

        // Second run must adopt the new pages instead of importing again, and finish.
        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("resume should succeed");
        assert_eq!(koharu.0.lock().expect("lock").imports, 1);
        assert_eq!(koharu.0.lock().expect("lock").runs, 1);
        assert_eq!(koharu.0.lock().expect("lock").exports, 1);

        let st = State::load(&dir.state_path()).expect("load state");
        let entry = &st.mangas[MANGA_ID].chapters["ch-23"];
        assert_eq!(entry.status, Status::Saved);
        assert!(entry.failure.is_none());

        // Third run when already saved must do nothing.
        let k3 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k3.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("rerun when saved");
        assert_eq!(koharu.0.lock().expect("lock").imports, 1);
        assert_eq!(koharu.0.lock().expect("lock").runs, 1);
        assert_eq!(koharu.0.lock().expect("lock").exports, 1);
    }

    #[tokio::test]
    async fn adopts_existing_en_dir_when_count_matches_and_errors_without_deleting_on_mismatch() {
        let dir = TempDir::new("adopt-en");
        let (cfg, cfg_path) = dir.config();
        let en_dir = cfg.library_dir.join("My Manga").join("en").join("023");
        fs::create_dir_all(&en_dir).expect("create en");
        fs::write(en_dir.join("001.jpg"), b"a").expect("w1");
        fs::write(en_dir.join("002.jpg"), b"b").expect("w2");

        // Mismatch: chapter expects 3 pages, en folder has 2 -> error, keep files.
        let md_bad = FakeMangaDex::new("My Manga", vec![make_chapter("ch-23", "23", 3)]);
        let koharu = FakeKoharu::new(FakeKoharuState::default());
        let opts = TranslateOptions {
            chapters: vec!["23".to_owned()],
            limit: None,
        };
        let k1 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md_bad,
                || {
                    let k = k1.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );
        assert!(en_dir.join("001.jpg").is_file());
        assert!(en_dir.join("002.jpg").is_file());
        assert!(md_bad.downloads.lock().expect("lock").is_empty());

        // Match: chapter expects 2 pages -> adopt without downloading.
        let md_ok = FakeMangaDex::new("My Manga", vec![make_chapter("ch-23", "23", 2)]);
        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md_ok,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("adopt matching en dir");
        assert!(md_ok.downloads.lock().expect("lock").is_empty());
        assert_eq!(koharu.0.lock().expect("lock").imports, 1);
    }

    #[tokio::test]
    async fn stops_on_wrong_koharu_project_id_and_wrong_language_without_saving_vi() {
        let dir = TempDir::new("guards");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new(
            "My Manga",
            vec![make_chapter("ch-1", "1", 1), make_chapter("ch-2", "2", 1)],
        );

        // 1. Wrong language stops immediately, sets Imported + failure, does NOT export vi,
        //    and does NOT run chapter 2.
        let mut page_details = BTreeMap::new();
        page_details.insert("id-1-001".to_owned(), vi_and_null_block_page("en"));
        let koharu = FakeKoharu::new(FakeKoharuState {
            page_details,
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: Vec::new(),
            limit: None,
        };
        let k1 = koharu.clone();
        let err = translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k1.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect_err("wrong language must fail");
        assert!(err.to_string().contains("tiếng Việt"), "got: {err}");
        assert_eq!(koharu.0.lock().expect("lock").exports, 0);
        assert_eq!(koharu.0.lock().expect("lock").imports, 1);
        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(
            st.mangas[MANGA_ID].chapters["ch-1"].status,
            Status::Imported
        );
        assert!(st.mangas[MANGA_ID].chapters["ch-1"].failure.is_some());

        // 2. Legacy chapter (project_file None, project_id Some) with wrong project ID stops
        //    immediately and names expected project ID without switching projects.
        let (orig_project_file, orig_project_id) = {
            let mut st = st;
            let ch1 = st.mangas.get_mut(MANGA_ID).unwrap().chapters.get_mut("ch-1").unwrap();
            let saved = (ch1.project_file.take(), ch1.project_id.replace("proj-1".to_owned()));
            st.save(&dir.state_path()).expect("save legacy ch-1");
            saved
        };
        let saved_open_path = koharu.0.lock().expect("lock").open_path.take();
        koharu.0.lock().expect("lock").project_id = "other-proj".to_owned();
        let k2 = koharu.clone();
        let err = translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect_err("wrong project must fail");
        assert!(err.to_string().contains("proj-1"), "got: {err}");

        // 3. Restore ch-1's per-chapter project and resume with vi-VN -> succeeds without re-importing ch-1.
        {
            let mut st = State::load(&dir.state_path()).expect("state");
            let ch1 = st.mangas.get_mut(MANGA_ID).unwrap().chapters.get_mut("ch-1").unwrap();
            ch1.project_file = orig_project_file;
            ch1.project_id = orig_project_id.clone();
            st.save(&dir.state_path()).expect("restore ch-1");
            let mut ks = koharu.0.lock().expect("lock");
            ks.open_path = saved_open_path;
            ks.project_id = orig_project_id.expect("orig project id");
            ks.page_details
                .insert("id-1-001".to_owned(), vi_and_null_block_page("vi-VN"));
        }
        let k3 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k3.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("resume with vi-VN should pass");
        assert_eq!(koharu.0.lock().expect("lock").imports, 2); // 1 for ch-1 (reused), 1 for ch-2
    }

    #[tokio::test]
    async fn handles_page_failure_and_continues_to_next_chapter() {
        let dir = TempDir::new("page-fail");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new(
            "My Manga",
            vec![make_chapter("ch-1", "1", 1), make_chapter("ch-2", "2", 1)],
        );
        let koharu = FakeKoharu::new(FakeKoharuState {
            run_reports: VecDeque::from([
                RunReport {
                    outcome: RunOutcome::Done,
                    page_failures: vec![PageFailure {
                        page: "id-1-001".to_owned(),
                        stage: "translate".to_owned(),
                        reason: "boom".to_owned(),
                    }],
                },
                RunReport {
                    outcome: RunOutcome::Done,
                    page_failures: Vec::new(),
                },
            ]),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: Vec::new(),
            limit: None,
        };
        let k = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );

        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(
            st.mangas[MANGA_ID].chapters["ch-1"].status,
            Status::Imported
        );
        assert!(st.mangas[MANGA_ID].chapters["ch-1"].failure.is_some());
        assert_eq!(st.mangas[MANGA_ID].chapters["ch-2"].status, Status::Saved);
    }

    #[tokio::test]
    async fn handles_split_strip_pages_and_replaces_existing_vi_files_keeping_extras() {
        let dir = TempDir::new("strip-and-replace");
        let (cfg, cfg_path) = dir.config();
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("001");
        fs::create_dir_all(&vi_dir).expect("create vi");
        fs::write(vi_dir.join("001.jpg"), b"old").expect("old 001");
        fs::write(vi_dir.join("extra.txt"), b"keep-me").expect("extra");

        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 2)]);
        // 2 en images become 3 Koharu page IDs (split long strip), exported back as 2 images.
        let mut st = FakeKoharuState {
            export_names: Some(vec!["001.jpg".to_owned(), "002.jpg".to_owned()]),
            ..Default::default()
        };
        st.next_page_ids.push_back(vec![
            "strip-a".to_owned(),
            "strip-b".to_owned(),
            "strip-c".to_owned(),
        ]);
        let koharu = FakeKoharu::new(st);
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("split strip export should pass");

        assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r1"), b"translated");
        assert_eq!(fs::read(vi_dir.join("002.jpg")).expect("r2"), b"translated");
        assert_eq!(
            fs::read(vi_dir.join("extra.txt")).expect("extra"),
            b"keep-me"
        );
    }

    #[tokio::test]
    async fn collision_is_case_insensitive_and_unknown_chapter_errors() {
        let dir = TempDir::new("collision");
        let (cfg, cfg_path) = dir.config();

        // Seed another manga with different case directory name.
        let mut seeded = State::default();
        seeded.mangas.insert(
            "other-manga".to_owned(),
            MangaEntry {
                title: "my manga".to_owned(),
                dir: "my manga".to_owned(),
                chapters: BTreeMap::new(),
            },
        );
        seeded.save(&dir.state_path()).expect("seed state");

        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-23", "23", 1)]);
        let koharu = FakeKoharu::new(FakeKoharuState::default());

        // Unknown chapter must error.
        let bad_opts = TranslateOptions {
            chapters: vec!["999".to_owned()],
            limit: None,
        };
        let k1 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &bad_opts,
                &md,
                || {
                    let k = k1.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );

        let ok_opts = TranslateOptions {
            chapters: vec!["23".to_owned()],
            limit: None,
        };
        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &ok_opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("collision manga should succeed");

        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(
            st.mangas[MANGA_ID].dir,
            format!("My Manga-{}", &MANGA_ID[..8])
        );
    }

    #[test]
    fn status_formats_entries_without_network_koharu_or_lock() {
        let dir = TempDir::new("status");
        let (_, cfg_path) = dir.config();
        let mut st = State::default();
        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-1".to_owned(),
            ChapterEntry {
                chapter: Some("1".to_owned()),
                dir: "001".to_owned(),
                status: Status::Imported,
                failure: Some(crate::state::Failure {
                    step: "translate".to_owned(),
                    message: "sample error".to_owned(),
                }),
                failed_pages: Vec::new(),
                page_count: 10,
                project_file: None,
                project_id: Some("p".to_owned()),
                pages_before: None,
                page_ids: vec!["a".to_owned()],
            },
        );
        st.mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        st.save(&dir.state_path()).expect("save state");

        let out = format_status(&cfg_path, false).expect("format_status");
        assert!(out.contains("My Manga"));
        assert!(out.contains("001"));
        assert!(out.contains("imported"));
        assert!(out.contains("translate"));
        assert!(out.contains("sample error"));
        assert!(out.contains("Đăng truyện: tắt"));
        assert!(!dir.0.join("state.lock").exists());

        let out_on = format_status(&cfg_path, true).expect("format_status on");
        assert!(out_on.contains("Đăng truyện: bật"));
    }

    #[tokio::test]
    async fn page_without_translated_blocks_warns_and_export_mismatch_cleans_part() {
        let dir = TempDir::new("no-blocks-mismatch");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 2)]);

        // Page has no translated blocks -> should still proceed past language check.
        // Export writes mismatched stem ("wrong.jpg") -> must clean .part, skip vi, record failure.
        let koharu = FakeKoharu::new(FakeKoharuState {
            default_lang: None,
            export_names: Some(vec!["001.jpg".to_owned(), "wrong.jpg".to_owned()]),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );

        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("001");
        let part_dir = cfg.library_dir.join("My Manga").join("vi").join("001.part");
        assert!(vi_dir.join("My Manga-vi-001.khr").is_file());
        assert!(
            sorted_image_stems(&vi_dir).expect("read vi dir").is_empty(),
            "no exported images should be saved on export mismatch"
        );
        assert!(!part_dir.exists());

        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(
            st.mangas[MANGA_ID].chapters["ch-1"].status,
            Status::Translated
        );
        assert_eq!(
            st.mangas[MANGA_ID].chapters["ch-1"]
                .failure
                .as_ref()
                .map(|f| f.step.as_str()),
            Some("export")
        );
    }

    #[tokio::test]
    async fn import_error_clears_snapshot_and_resume_skips_pages_owned_by_other_chapter() {
        let dir = TempDir::new("import-err-snapshot");
        let (cfg, cfg_path) = dir.config();

        // 1. Clear import error from Koharu (not disconnect) must clear pages_before & project_id.
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-a", "1", 1)]);
        let koharu = FakeKoharu::new(FakeKoharuState {
            import_err: Some("unsupported file".to_owned()),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k1 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k1.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );
        let st = State::load(&dir.state_path()).expect("state");
        let a_entry = &st.mangas[MANGA_ID].chapters["ch-a"];
        assert_eq!(a_entry.status, Status::Downloaded);
        assert!(a_entry.pages_before.is_none());
        assert_eq!(a_entry.project_file.as_deref(), Some("My Manga-vi-001"));
        assert!(a_entry.project_id.is_some());
        assert!(a_entry.failure.is_some());

        // 2. Simulate legacy shared-project crash-left pages_before on ch-a while ch-b already owns Koharu's new page.
        let mut st = st;
        {
            let manga = st.mangas.get_mut(MANGA_ID).expect("manga");
            let a = manga.chapters.get_mut("ch-a").expect("ch-a");
            a.project_file = None;
            a.project_id = Some("proj-1".to_owned());
            a.pages_before = Some(Vec::new());
            a.failure = None;
            manga.chapters.insert(
                "ch-b".to_owned(),
                ChapterEntry {
                    chapter: Some("2".to_owned()),
                    dir: "002".to_owned(),
                    status: Status::Saved,
                    failure: None,
                    failed_pages: Vec::new(),
                    page_count: 1,
                    project_file: None,
                    project_id: Some("proj-1".to_owned()),
                    pages_before: Some(Vec::new()),
                    page_ids: vec!["id-b-001".to_owned()],
                },
            );
        }
        st.save(&dir.state_path()).expect("save state");
        {
            let mut ks = koharu.0.lock().expect("lock");
            ks.open_path = None;
            ks.project_id = "proj-1".to_owned();
            ks.pages = vec!["id-b-001".to_owned()];
            ks.page_names
                .insert("id-b-001".to_owned(), Some("001".to_owned()));
            ks.imports = 0;
        }

        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("resume should import ch-a fresh instead of taking ch-b page");

        assert_eq!(koharu.0.lock().expect("lock").imports, 1);
        let final_st = State::load(&dir.state_path()).expect("final state");
        assert_eq!(
            final_st.mangas[MANGA_ID].chapters["ch-a"].status,
            Status::Saved
        );
        assert!(
            !final_st.mangas[MANGA_ID].chapters["ch-a"]
                .page_ids
                .contains(&"id-b-001".to_owned())
        );
    }

    #[tokio::test]
    async fn resume_rejects_mismatched_unowned_pages_and_adopts_matching_split_strip_pages() {
        let dir = TempDir::new("resume-name-check");
        let (cfg, cfg_path) = dir.config();
        let en_dir = cfg.library_dir.join("My Manga").join("en").join("001");
        fs::create_dir_all(&en_dir).expect("create en");
        fs::write(en_dir.join("001.jpg"), b"1").expect("w1");
        fs::write(en_dir.join("002.jpg"), b"2").expect("w2");

        let mut seeded = State::default();
        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-1".to_owned(),
            ChapterEntry {
                chapter: Some("1".to_owned()),
                dir: "001".to_owned(),
                status: Status::Downloaded,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 2,
                project_file: None,
                project_id: Some("proj-1".to_owned()),
                pages_before: Some(Vec::new()),
                page_ids: Vec::new(),
            },
        );
        seeded.mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        seeded.save(&dir.state_path()).expect("seed state");

        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 2)]);
        let mut page_names = BTreeMap::new();
        page_names.insert("stray-1".to_owned(), Some("999".to_owned()));
        let koharu = FakeKoharu::new(FakeKoharuState {
            pages: vec!["stray-1".to_owned()],
            page_names,
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };

        // 1. Unowned page has mismatched name -> must NOT import and must NOT adopt.
        let k1 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k1.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );
        assert_eq!(koharu.0.lock().expect("lock").imports, 0);
        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(
            st.mangas[MANGA_ID].chapters["ch-1"].status,
            Status::Downloaded
        );
        assert!(st.mangas[MANGA_ID].chapters["ch-1"].page_ids.is_empty());
        assert_eq!(
            st.mangas[MANGA_ID].chapters["ch-1"]
                .failure
                .as_ref()
                .map(|f| f.step.as_str()),
            Some("import")
        );

        // 2. Unowned split-strip pages whose distinct names equal {"001", "002"} -> adopt without importing.
        {
            let mut ks = koharu.0.lock().expect("lock");
            ks.pages = vec!["s1".to_owned(), "s2".to_owned(), "s3".to_owned()];
            ks.page_names.clear();
            ks.page_names
                .insert("s1".to_owned(), Some("001".to_owned()));
            ks.page_names
                .insert("s2".to_owned(), Some("001".to_owned()));
            ks.page_names
                .insert("s3".to_owned(), Some("002".to_owned()));
            ks.export_names = Some(vec!["001.jpg".to_owned(), "002.jpg".to_owned()]);
        }
        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("matching split-strip names should adopt");
        assert_eq!(koharu.0.lock().expect("lock").imports, 0);
        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(st.mangas[MANGA_ID].chapters["ch-1"].status, Status::Saved);
        assert_eq!(
            st.mangas[MANGA_ID].chapters["ch-1"].page_ids,
            vec!["s1", "s2", "s3"]
        );
    }

    #[tokio::test]
    async fn select_chapters_skips_new_id_when_same_chapter_number_already_in_state() {
        let dir = TempDir::new("same-num-diff-id");
        let (cfg, cfg_path) = dir.config();

        let mut seeded = State::default();
        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-23-old".to_owned(),
            ChapterEntry {
                chapter: Some("23".to_owned()),
                dir: "023".to_owned(),
                status: Status::Saved,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 14,
                project_file: None,
                project_id: Some("proj-1".to_owned()),
                pages_before: None,
                page_ids: vec!["p1".to_owned()],
            },
        );
        seeded.mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        seeded.save(&dir.state_path()).expect("seed state");

        // Feed now picks a different chapter ID for the same chapter number ("023").
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-23-new", "023", 20)]);
        let koharu = FakeKoharu::new(FakeKoharuState::default());
        let opts = TranslateOptions {
            chapters: Vec::new(),
            limit: None,
        };
        let k = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("should skip chapter 23 already in state");

        assert!(md.downloads.lock().expect("lock").is_empty());
        assert_eq!(koharu.0.lock().expect("lock").imports, 0);
        let st = State::load(&dir.state_path()).expect("state");
        assert!(!st.mangas[MANGA_ID].chapters.contains_key("ch-23-new"));
    }

    fn seed_single_chapter(
        dir: &TempDir,
        cfg: &Config,
        chapter: &str,
        ch_dir: &str,
        status: Status,
        failure: Option<Failure>,
        page_ids: Vec<&str>,
    ) {
        let en_dir = cfg.library_dir.join("My Manga").join("en").join(ch_dir);
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join(ch_dir);
        fs::create_dir_all(&en_dir).expect("create en");
        fs::write(en_dir.join("001.jpg"), b"en-1").expect("w1");
        fs::write(en_dir.join("002.jpg"), b"en-2").expect("w2");
        fs::create_dir_all(&vi_dir).expect("create vi");
        fs::write(vi_dir.join("001.jpg"), b"old-vi-1").expect("v1");
        fs::write(vi_dir.join("002.jpg"), b"old-vi-2").expect("v2");

        let mut st = State::default();
        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-23".to_owned(),
            ChapterEntry {
                chapter: Some(chapter.to_owned()),
                dir: ch_dir.to_owned(),
                status,
                failure,
                failed_pages: Vec::new(),
                page_count: 2,
                project_file: None,
                project_id: Some("proj-1".to_owned()),
                pages_before: None,
                page_ids: page_ids.into_iter().map(str::to_owned).collect(),
            },
        );
        st.mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        st.save(&dir.state_path()).expect("save seeded state");
    }

    #[tokio::test]
    async fn approve_exports_updates_vi_clears_failure_and_allows_running_twice() {
        let dir = TempDir::new("approve-ok");
        let (cfg, cfg_path) = dir.config();
        seed_single_chapter(
            &dir,
            &cfg,
            "23",
            "023",
            Status::Saved,
            Some(Failure {
                step: "export".to_owned(),
                message: "stale failure".to_owned(),
            }),
            vec!["p1", "p2"],
        );
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("023");
        fs::write(vi_dir.join("keep.txt"), b"keep").expect("keep");

        let koharu = FakeKoharu::new(FakeKoharuState {
            project_id: "proj-1".to_owned(),
            pages: vec!["p1".to_owned(), "p2".to_owned()],
            export_names: Some(vec!["001.jpg".to_owned(), "002.jpg".to_owned()]),
            ..Default::default()
        });

        // First approve accepts "023" for chapter "23".
        let k1 = koharu.clone();
        let count = approve(
            &cfg,
            &cfg_path,
            MANGA_ID,
            "023",
            || {
                let k = k1.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
        )
        .await
        .expect("first approve should pass");
        assert_eq!(count, 2);
        assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r1"), b"translated");
        assert_eq!(fs::read(vi_dir.join("002.jpg")).expect("r2"), b"translated");
        assert_eq!(fs::read(vi_dir.join("keep.txt")).expect("keep"), b"keep");

        let st = State::load(&dir.state_path()).expect("state");
        let entry = &st.mangas[MANGA_ID].chapters["ch-23"];
        assert_eq!(entry.status, Status::Approved);
        assert!(entry.failure.is_none());

        // Second approve on already Approved chapter must still work.
        let k2 = koharu.clone();
        let count2 = approve(
            &cfg,
            &cfg_path,
            MANGA_ID,
            "23",
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
        )
        .await
        .expect("second approve should pass");
        assert_eq!(count2, 2);
        assert_eq!(koharu.0.lock().expect("lock").exports, 2);
    }

    #[tokio::test]
    async fn approve_rejects_invalid_statuses_without_writing_failure_or_touching_vi() {
        for status in [
            Status::Pending,
            Status::Downloaded,
            Status::Imported,
            Status::Translated,
            Status::Uploading,
            Status::Uploaded,
        ] {
            let dir = TempDir::new("approve-status");
            let (cfg, cfg_path) = dir.config();
            seed_single_chapter(&dir, &cfg, "23", "023", status, None, vec!["p1", "p2"]);
            let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("023");
            let koharu = FakeKoharu::new(FakeKoharuState {
                project_id: "proj-1".to_owned(),
                pages: vec!["p1".to_owned(), "p2".to_owned()],
                ..Default::default()
            });

            let k = koharu.clone();
            assert!(
                approve(
                    &cfg,
                    &cfg_path,
                    MANGA_ID,
                    "23",
                    || {
                        let k = k.clone();
                        async move { Ok(k) }
                    },
                    &RecordingProgress::default()
                )
                .await
                .is_err(),
                "status {status:?} should be rejected"
            );
            assert_eq!(koharu.0.lock().expect("lock").exports, 0);
            assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r1"), b"old-vi-1");

            let st = State::load(&dir.state_path()).expect("state");
            assert_eq!(st.mangas[MANGA_ID].chapters["ch-23"].status, status);
            assert!(st.mangas[MANGA_ID].chapters["ch-23"].failure.is_none());
        }
    }

    #[tokio::test]
    async fn approve_rejects_missing_chapter_wrong_project_and_missing_pages_without_failure() {
        let dir = TempDir::new("approve-preconds");
        let (cfg, cfg_path) = dir.config();
        seed_single_chapter(
            &dir,
            &cfg,
            "23",
            "023",
            Status::Saved,
            None,
            vec!["p1", "p2"],
        );
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("023");

        // 1. Missing chapter.
        let koharu = FakeKoharu::new(FakeKoharuState {
            project_id: "proj-1".to_owned(),
            pages: vec!["p1".to_owned(), "p2".to_owned()],
            ..Default::default()
        });
        let k = koharu.clone();
        assert!(
            approve(
                &cfg,
                &cfg_path,
                MANGA_ID,
                "999",
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default()
            )
            .await
            .is_err()
        );

        // 2. Wrong project_id.
        koharu.0.lock().expect("lock").project_id = "other-proj".to_owned();
        let k = koharu.clone();
        let err = approve(
            &cfg,
            &cfg_path,
            MANGA_ID,
            "23",
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
        )
        .await
        .expect_err("wrong project must fail");
        assert!(err.to_string().contains("proj-1"), "got: {err}");

        // 3. Missing saved page_id.
        {
            let mut ks = koharu.0.lock().expect("lock");
            ks.project_id = "proj-1".to_owned();
            ks.pages = vec!["p1".to_owned()];
        }
        let k = koharu.clone();
        assert!(
            approve(
                &cfg,
                &cfg_path,
                MANGA_ID,
                "23",
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default()
            )
            .await
            .is_err()
        );

        assert_eq!(koharu.0.lock().expect("lock").exports, 0);
        assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r1"), b"old-vi-1");
        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(st.mangas[MANGA_ID].chapters["ch-23"].status, Status::Saved);
        assert!(st.mangas[MANGA_ID].chapters["ch-23"].failure.is_none());
    }

    #[tokio::test]
    async fn approve_export_error_keeps_vi_and_status_and_records_export_failure() {
        let dir = TempDir::new("approve-export-err");
        let (cfg, cfg_path) = dir.config();
        seed_single_chapter(
            &dir,
            &cfg,
            "23",
            "023",
            Status::Saved,
            None,
            vec!["p1", "p2"],
        );
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("023");
        let part_dir = cfg.library_dir.join("My Manga").join("vi").join("023.part");

        let koharu = FakeKoharu::new(FakeKoharuState {
            project_id: "proj-1".to_owned(),
            pages: vec!["p1".to_owned(), "p2".to_owned()],
            export_err: Some("disk full".to_owned()),
            ..Default::default()
        });

        let k = koharu.clone();
        assert!(
            approve(
                &cfg,
                &cfg_path,
                MANGA_ID,
                "23",
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default()
            )
            .await
            .is_err()
        );

        assert!(!part_dir.exists());
        assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r1"), b"old-vi-1");
        assert_eq!(fs::read(vi_dir.join("002.jpg")).expect("r2"), b"old-vi-2");

        let st = State::load(&dir.state_path()).expect("state");
        let entry = &st.mangas[MANGA_ID].chapters["ch-23"];
        assert_eq!(entry.status, Status::Saved);
        assert_eq!(
            entry.failure.as_ref().map(|f| f.step.as_str()),
            Some("export")
        );
    }

    #[test]
    fn replace_files_rolls_back_previous_files_on_midway_error() {
        let dir = TempDir::new("replace-rollback");
        let part_dir = dir.0.join("023.part");
        let vi_dir = dir.0.join("023");
        fs::create_dir_all(&part_dir).expect("create part");
        fs::create_dir_all(&vi_dir).expect("create vi");

        fs::write(vi_dir.join("001.jpg"), b"old-1").expect("old1");
        fs::write(vi_dir.join("002.jpg"), b"old-2").expect("old2");
        fs::write(vi_dir.join("extra.txt"), b"keep").expect("extra");

        fs::write(part_dir.join("001.jpg"), b"new-1").expect("new1");
        fs::write(part_dir.join("002.jpg"), b"new-2").expect("new2");
        fs::write(part_dir.join("003.jpg"), b"new-3").expect("new3");

        let mut count = 0usize;
        let err = replace_files_into_dir_with(&part_dir, &vi_dir, |src, dst| {
            count += 1;
            if count == 3 {
                return Err(std::io::Error::other("simulated rename failure"));
            }
            fs::rename(src, dst)
        })
        .expect_err("midway failure must error");
        assert!(err.to_string().contains("simulated") || err.to_string().contains("thay"));

        // Rolled back: old files intact, new file 003.jpg absent, extra.txt preserved.
        assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r1"), b"old-1");
        assert_eq!(fs::read(vi_dir.join("002.jpg")).expect("r2"), b"old-2");
        assert!(!vi_dir.join("003.jpg").exists());
        assert_eq!(fs::read(vi_dir.join("extra.txt")).expect("extra"), b"keep");
        assert!(!backup_dir_for(&vi_dir).exists());
        assert!(!part_dir.exists());
    }

    #[test]
    fn replace_files_keeps_bak_and_reports_path_when_rollback_fails() {
        let dir = TempDir::new("rollback-fail");
        let part_dir = dir.0.join("023.part");
        let vi_dir = dir.0.join("023");
        let bak_dir = backup_dir_for(&vi_dir);
        fs::create_dir_all(&part_dir).expect("create part");
        fs::create_dir_all(&vi_dir).expect("create vi");

        fs::write(vi_dir.join("001.jpg"), b"old-1").expect("old1");
        fs::write(vi_dir.join("002.jpg"), b"old-2").expect("old2");
        fs::write(part_dir.join("001.jpg"), b"new-1").expect("new1");
        fs::write(part_dir.join("002.jpg"), b"new-2").expect("new2");
        fs::write(part_dir.join("003.jpg"), b"new-3").expect("new3");

        let mut replace_count = 0usize;
        let err = replace_files_into_dir_with_restore(
            &part_dir,
            &vi_dir,
            |src, dst| {
                replace_count += 1;
                if replace_count == 3 {
                    return Err(std::io::Error::other("replace boom"));
                }
                fs::rename(src, dst)
            },
            |src, dst| {
                if dst.file_name().is_some_and(|n| n == "001.jpg") {
                    return Err(std::io::Error::other("file locked"));
                }
                fs::rename(src, dst)
            },
        )
        .expect_err("rollback failure must error");

        let msg = err.to_string();
        assert!(
            msg.contains(&bak_dir.display().to_string()),
            "expected .bak path in error, got: {msg}"
        );
        assert!(
            msg.contains("001.jpg"),
            "expected failed file name in error, got: {msg}"
        );
        assert!(bak_dir.exists(), ".bak must be kept when rollback fails");
        assert_eq!(fs::read(bak_dir.join("001.jpg")).expect("bak1"), b"old-1");
        assert_eq!(
            fs::read(vi_dir.join("002.jpg")).expect("restored2"),
            b"old-2"
        );
    }

    #[test]
    fn recovers_stale_bak_before_replacing_and_when_vi_dir_missing() {
        // Case A: vi_dir exists with partial files; stale .bak has old files.
        let dir = TempDir::new("stale-bak");
        let part_dir = dir.0.join("023.part");
        let vi_dir = dir.0.join("023");
        let bak_dir = backup_dir_for(&vi_dir);
        fs::create_dir_all(&part_dir).expect("create part");
        fs::create_dir_all(&vi_dir).expect("create vi");
        fs::create_dir_all(&bak_dir).expect("create bak");

        fs::write(bak_dir.join("001.jpg"), b"bak-1").expect("b1");
        fs::write(bak_dir.join("002.jpg"), b"bak-2").expect("b2");
        fs::write(part_dir.join("001.jpg"), b"new-1").expect("p1");

        replace_files_into_dir_with(&part_dir, &vi_dir, |src, dst| fs::rename(src, dst))
            .expect("should recover stale .bak then replace");
        assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r1"), b"new-1");
        assert_eq!(fs::read(vi_dir.join("002.jpg")).expect("r2"), b"bak-2");
        assert!(!bak_dir.exists());
        assert!(!part_dir.exists());

        // Case B: vi_dir missing entirely while .bak still exists.
        let dir2 = TempDir::new("stale-bak-missing-vi");
        let vi_dir2 = dir2.0.join("023");
        let bak_dir2 = backup_dir_for(&vi_dir2);
        fs::create_dir_all(&bak_dir2).expect("create bak2");
        fs::write(bak_dir2.join("001.jpg"), b"saved-1").expect("sb1");
        fs::write(bak_dir2.join("002.jpg"), b"saved-2").expect("sb2");

        recover_backup_dir(&vi_dir2).expect("recover into missing vi_dir");
        assert_eq!(fs::read(vi_dir2.join("001.jpg")).expect("r1"), b"saved-1");
        assert_eq!(fs::read(vi_dir2.join("002.jpg")).expect("r2"), b"saved-2");
        assert!(!bak_dir2.exists());
    }

    #[test]
    fn replace_files_success_leaves_no_bak_or_part() {
        let dir = TempDir::new("replace-ok");
        let part_dir = dir.0.join("023.part");
        let vi_dir = dir.0.join("023");
        let bak_dir = backup_dir_for(&vi_dir);
        fs::create_dir_all(&part_dir).expect("create part");
        fs::create_dir_all(&vi_dir).expect("create vi");
        fs::write(vi_dir.join("001.jpg"), b"old-1").expect("old1");
        fs::write(vi_dir.join("extra.txt"), b"keep").expect("extra");
        fs::write(part_dir.join("001.jpg"), b"new-1").expect("new1");

        replace_files_into_dir(&part_dir, &vi_dir).expect("replace ok");
        assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r1"), b"new-1");
        assert_eq!(fs::read(vi_dir.join("extra.txt")).expect("extra"), b"keep");
        assert!(!bak_dir.exists());
        assert!(!part_dir.exists());
    }

    fn write_png(path: &Path, width: u32, height: u32) {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba([0, 0, 0, 255]));
        img.save_with_format(path, image::ImageFormat::Png)
            .expect("write png");
    }

    fn write_jpeg(path: &Path, width: u32, height: u32) {
        let img = image::RgbImage::from_pixel(width, height, image::Rgb([10, 20, 30]));
        img.save_with_format(path, image::ImageFormat::Jpeg)
            .expect("write jpeg");
    }

    fn write_gif(path: &Path) {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let file = fs::File::create(path).expect("create gif");
        let mut encoder = image::codecs::gif::GifEncoder::new(file);
        encoder
            .encode(img.as_raw(), 2, 2, image::ExtendedColorType::Rgba8)
            .expect("encode gif");
    }

    #[test]
    fn dry_run_passes_valid_chapter_even_when_upload_disabled_and_warns_empty_groups() {
        let dir = TempDir::new("dry-run-ok");
        let (cfg, cfg_path) = dir.config();
        seed_single_chapter(
            &dir,
            &cfg,
            "23",
            "023",
            Status::Approved,
            None,
            vec!["p1", "p2"],
        );
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("023");
        let _ = fs::remove_dir_all(&vi_dir);
        fs::create_dir_all(&vi_dir).expect("recreate vi dir");
        // JPEG content saved with .png extension must still be accepted by content detection.
        write_jpeg(&vi_dir.join("001.png"), 100, 200);
        write_png(&vi_dir.join("002.png"), 9_999, 100);

        let before_state = fs::read_to_string(dir.state_path()).expect("read state before");
        let report = upload_dry_run(&cfg, &cfg_path, MANGA_ID, "023").expect("dry_run");
        let after_state = fs::read_to_string(dir.state_path()).expect("read state after");

        assert!(report.passed, "output:\n{}", report.output);
        assert!(report.output.contains("My Manga"));
        assert!(report.output.contains("vi"));
        assert!(report.output.contains("Cảnh báo"));
        assert_eq!(before_state, after_state);
    }

    #[test]
    fn dry_run_ignores_khr_wal_and_journal_files_case_insensitively() {
        let dir = TempDir::new("dry-run-khr");
        let (cfg, cfg_path) = dir.config();
        seed_single_chapter(
            &dir,
            &cfg,
            "23",
            "023",
            Status::Approved,
            None,
            vec!["p1", "p2"],
        );
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("023");
        let _ = fs::remove_dir_all(&vi_dir);
        fs::create_dir_all(&vi_dir).expect("recreate vi dir");
        write_jpeg(&vi_dir.join("001.jpg"), 100, 200);
        write_png(&vi_dir.join("002.png"), 100, 200);

        let khr = vi_dir.join("023.khr");
        let khr_file = fs::File::create(&khr).expect("create khr");
        khr_file
            .set_len(MAX_UPLOAD_FILE_BYTES + 1024)
            .expect("grow khr > 20 MiB");
        drop(khr_file);
        fs::write(vi_dir.join("023.khr-wal"), b"wal").expect("write wal");
        fs::write(vi_dir.join("023.KHR-JOURNAL"), b"journal").expect("write journal");

        let report = upload_dry_run(&cfg, &cfg_path, MANGA_ID, "023").expect("dry_run");
        assert!(report.passed, "output:\n{}", report.output);
        assert!(
            report.output.contains("Số ảnh: 2"),
            "output:\n{}",
            report.output
        );
        assert!(!report.output.contains("023.khr"), "output:\n{}", report.output);
        assert!(
            !report.output.contains("023.khr-wal"),
            "output:\n{}",
            report.output
        );
        assert!(
            !report.output.contains("023.KHR-JOURNAL"),
            "output:\n{}",
            report.output
        );

        // Other unknown files (like .txt) must still be reported as failing.
        fs::write(vi_dir.join("note.txt"), b"hello").expect("write note");
        let report_with_txt =
            upload_dry_run(&cfg, &cfg_path, MANGA_ID, "023").expect("dry_run with txt");
        assert!(!report_with_txt.passed);
        assert!(
            report_with_txt.output.contains("note.txt"),
            "output:\n{}",
            report_with_txt.output
        );
    }

    #[test]
    fn dry_run_reports_all_failures_without_stopping_at_first() {
        let dir = TempDir::new("dry-run-all-fail");
        let (cfg, cfg_path) = dir.config();
        seed_single_chapter(&dir, &cfg, "23", "023", Status::Saved, None, vec!["p1"]);
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("023");
        let _ = fs::remove_dir_all(&vi_dir);
        fs::create_dir_all(&vi_dir).expect("create vi");

        // 1. Wrong format by content (GIF named .jpg).
        write_gif(&vi_dir.join("001.jpg"));
        // 2. Oversized single file (> 20 MiB).
        let big_file = vi_dir.join("002.png");
        write_png(&big_file, 10, 10);
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&big_file)
                .expect("open big");
            let pad = vec![0u8; (MAX_UPLOAD_FILE_BYTES as usize) + 1];
            f.write_all(&pad).expect("pad big file");
        }
        // 3. Invalid dimension (>= 10_000 px) via tiny PNG header (fast, no huge decode).
        write_png(&vi_dir.join("003.png"), 10_000, 1);

        let report = upload_dry_run(&cfg, &cfg_path, MANGA_ID, "23").expect("dry_run");
        assert!(!report.passed);
        assert_eq!(report.checks.len(), 6, "all 6 checks must be evaluated");

        let failed_labels: Vec<&str> = report
            .checks
            .iter()
            .filter(|c| !c.passed)
            .map(|c| c.label.as_str())
            .collect();
        assert!(
            failed_labels.len() >= 4,
            "expected status, format, file size, dimension failures; got: {failed_labels:?}\n{}",
            report.output
        );
        assert!(report.output.contains("001.jpg"));
        assert!(report.output.contains("002.png"));
        assert!(report.output.contains("003.png"));
    }

    #[test]
    fn dry_run_checks_file_count_and_total_150_mib_limit() {
        // 0 files -> fails count check.
        let dir0 = TempDir::new("dry-run-0");
        let (cfg0, cfg_path0) = dir0.config();
        seed_single_chapter(&dir0, &cfg0, "1", "001", Status::Approved, None, vec!["p1"]);
        let vi0 = cfg0.library_dir.join("My Manga").join("vi").join("001");
        let _ = fs::remove_dir_all(&vi0);
        fs::create_dir_all(&vi0).expect("empty vi");
        let rep0 = upload_dry_run(&cfg0, &cfg_path0, MANGA_ID, "1").expect("dry_run 0");
        assert!(!rep0.passed);

        // 501 files -> fails count check.
        let dir501 = TempDir::new("dry-run-501");
        let (cfg501, cfg_path501) = dir501.config();
        seed_single_chapter(
            &dir501,
            &cfg501,
            "1",
            "001",
            Status::Approved,
            None,
            vec!["p1"],
        );
        let vi501 = cfg501.library_dir.join("My Manga").join("vi").join("001");
        let _ = fs::remove_dir_all(&vi501);
        fs::create_dir_all(&vi501).expect("vi 501");
        let mut tiny_png = Vec::new();
        {
            let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255]));
            img.write_to(
                &mut std::io::Cursor::new(&mut tiny_png),
                image::ImageFormat::Png,
            )
            .expect("tiny png");
        }
        for i in 1..=501 {
            fs::write(vi501.join(format!("{i:03}.png")), &tiny_png).expect("w501");
        }
        let rep501 = upload_dry_run(&cfg501, &cfg_path501, MANGA_ID, "1").expect("dry_run 501");
        assert!(!rep501.passed);
        assert!(
            rep501
                .checks
                .iter()
                .any(|c| !c.passed && c.label.contains("500")),
            "expected 500-file check to fail: {:?}",
            rep501.checks
        );

        // Total > 150 MiB with each file <= 20 MiB (8 x 19 MiB = 152 MiB).
        let dir_tot = TempDir::new("dry-run-total");
        let (cfg_t, cfg_path_t) = dir_tot.config();
        seed_single_chapter(
            &dir_tot,
            &cfg_t,
            "1",
            "001",
            Status::Approved,
            None,
            vec!["p1"],
        );
        let vi_t = cfg_t.library_dir.join("My Manga").join("vi").join("001");
        let _ = fs::remove_dir_all(&vi_t);
        fs::create_dir_all(&vi_t).expect("vi total");
        let pad_len = (19 * 1024 * 1024) - tiny_png.len();
        let mut chunk = tiny_png.clone();
        chunk.resize(tiny_png.len() + pad_len, 0);
        for i in 1..=8 {
            fs::write(vi_t.join(format!("{i:03}.png")), &chunk).expect("write 19mb");
        }
        let rep_t = upload_dry_run(&cfg_t, &cfg_path_t, MANGA_ID, "1").expect("dry_run total");
        assert!(!rep_t.passed);
        assert!(
            rep_t
                .checks
                .iter()
                .any(|c| !c.passed && c.label.contains("150 MB")),
            "expected 150 MB check to fail: {:?}",
            rep_t.checks
        );
        assert!(
            rep_t
                .checks
                .iter()
                .any(|c| c.passed && c.label.contains("20 MB")),
            "each 19 MiB file should pass 20 MB check: {:?}",
            rep_t.checks
        );
    }

    #[test]
    fn check_upload_enabled_rejects_disabled_and_reports_task_10b_when_enabled() {
        let mut cfg = Config::default();
        let err_off = check_upload_enabled(&cfg).expect_err("disabled must fail");
        assert!(
            err_off.to_string().contains("enabled = true"),
            "got: {err_off}"
        );

        cfg.upload.enabled = true;
        let err_on = check_upload_enabled(&cfg).expect_err("task 10b not open yet");
        assert!(err_on.to_string().contains("10b"), "got: {err_on}");
    }

    fn seed_imported_chapter(
        dir: &TempDir,
        cfg: &Config,
        chapter_id: &str,
        chapter: &str,
        ch_dir: &str,
        page_ids: Vec<&str>,
        failed_pages: Vec<FailedPage>,
    ) {
        let en_dir = cfg.library_dir.join("My Manga").join("en").join(ch_dir);
        fs::create_dir_all(&en_dir).expect("create en");
        for i in 1..=page_ids.len() {
            fs::write(en_dir.join(format!("{i:03}.jpg")), b"en").expect("write en");
        }

        let mut st = State::default();
        let mut chapters = BTreeMap::new();
        chapters.insert(
            chapter_id.to_owned(),
            ChapterEntry {
                chapter: Some(chapter.to_owned()),
                dir: ch_dir.to_owned(),
                status: Status::Imported,
                failure: None,
                failed_pages,
                page_count: page_ids.len(),
                project_file: None,
                project_id: Some("proj-1".to_owned()),
                pages_before: Some(Vec::new()),
                page_ids: page_ids.into_iter().map(str::to_owned).collect(),
            },
        );
        st.mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        st.save(&dir.state_path()).expect("save seeded state");
    }

    #[tokio::test]
    async fn partial_retry_runs_only_failed_pages_from_their_failing_stage() {
        let dir = TempDir::new("partial-retry");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-24", "24", 4)]);
        let koharu = FakeKoharu::new(FakeKoharuState {
            run_reports: VecDeque::from([
                // Run 1: full chapter fails on pages 1 (translate), 2 (recognize), 4 (detect).
                RunReport {
                    outcome: RunOutcome::Done,
                    page_failures: vec![
                        PageFailure {
                            page: "id-1-001".to_owned(),
                            stage: "translate".to_owned(),
                            reason: "bad box".to_owned(),
                        },
                        PageFailure {
                            page: "id-1-002".to_owned(),
                            stage: "recognize".to_owned(),
                            reason: "ocr err".to_owned(),
                        },
                        PageFailure {
                            page: "id-1-004".to_owned(),
                            stage: "detect".to_owned(),
                            reason: "detect err".to_owned(),
                        },
                    ],
                },
                // Run 2a: detect group [p4] succeeds.
                RunReport {
                    outcome: RunOutcome::Done,
                    page_failures: Vec::new(),
                },
                // Run 2b: recognize group [p2] fails later at inpaint.
                RunReport {
                    outcome: RunOutcome::Done,
                    page_failures: vec![PageFailure {
                        page: "id-1-002".to_owned(),
                        stage: "inpaint".to_owned(),
                        reason: "mask err".to_owned(),
                    }],
                },
                // Run 2c: translate group [p1] succeeds.
                RunReport {
                    outcome: RunOutcome::Done,
                    page_failures: Vec::new(),
                },
                // Run 3: only p2 from inpaint onwards succeeds.
                RunReport {
                    outcome: RunOutcome::Done,
                    page_failures: Vec::new(),
                },
            ]),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["24".to_owned()],
            limit: None,
        };

        // Run 1.
        let k1 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k1.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );
        let st1 = State::load(&dir.state_path()).expect("state 1");
        let e1 = &st1.mangas[MANGA_ID].chapters["ch-24"];
        assert_eq!(e1.status, Status::Imported);
        assert_eq!(e1.failed_pages.len(), 3);
        let msg1 = &e1.failure.as_ref().expect("failure").message;
        assert!(msg1.contains("trang 1"), "got: {msg1}");
        assert!(msg1.contains("trang 2"), "got: {msg1}");
        assert!(msg1.contains("trang 4"), "got: {msg1}");
        assert!(msg1.contains("ô chữ"), "got: {msg1}");

        // Run 2.
        koharu.0.lock().expect("lock").run_calls.clear();
        let k2 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k2.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );
        let calls2 = koharu.0.lock().expect("lock").run_calls.clone();
        assert_eq!(
            calls2,
            vec![
                (
                    vec!["id-1-004".to_owned()],
                    vec![
                        "detect".to_owned(),
                        "recognize".to_owned(),
                        "inpaint".to_owned(),
                        "translate".to_owned(),
                    ]
                ),
                (
                    vec!["id-1-002".to_owned()],
                    vec![
                        "recognize".to_owned(),
                        "inpaint".to_owned(),
                        "translate".to_owned(),
                    ]
                ),
                (vec!["id-1-001".to_owned()], vec!["translate".to_owned()]),
            ]
        );
        let st2 = State::load(&dir.state_path()).expect("state 2");
        let e2 = &st2.mangas[MANGA_ID].chapters["ch-24"];
        assert_eq!(
            e2.failed_pages,
            vec![FailedPage {
                page: "id-1-002".to_owned(),
                stage: "inpaint".to_owned(),
            }]
        );
        assert!(
            e2.failure
                .as_ref()
                .expect("failure")
                .message
                .contains("trang 2")
        );

        // Run 3.
        {
            let mut ks = koharu.0.lock().expect("lock");
            ks.run_calls.clear();
            ks.get_page_calls.clear();
        }
        let k3 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k3.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("run 3 should succeed");

        let (calls3, page_calls3) = {
            let ks = koharu.0.lock().expect("lock");
            (ks.run_calls.clone(), ks.get_page_calls.clone())
        };
        assert_eq!(
            calls3,
            vec![(
                vec!["id-1-002".to_owned()],
                vec!["inpaint".to_owned(), "translate".to_owned()]
            )]
        );
        assert_eq!(
            page_calls3,
            vec!["id-1-001", "id-1-002", "id-1-003", "id-1-004"]
        );
        let st3 = State::load(&dir.state_path()).expect("state 3");
        let e3 = &st3.mangas[MANGA_ID].chapters["ch-24"];
        assert_eq!(e3.status, Status::Saved);
        assert!(e3.failed_pages.is_empty());
        assert!(e3.failure.is_none());
    }

    #[tokio::test]
    async fn partial_retry_groups_pages_by_failing_stage() {
        let dir = TempDir::new("partial-group");
        let (cfg, cfg_path) = dir.config();
        seed_imported_chapter(
            &dir,
            &cfg,
            "ch-1",
            "1",
            "001",
            vec!["p1", "p2", "p3", "p4"],
            vec![
                FailedPage {
                    page: "p3".to_owned(),
                    stage: "translate".to_owned(),
                },
                FailedPage {
                    page: "p1".to_owned(),
                    stage: "recognize".to_owned(),
                },
                FailedPage {
                    page: "p4".to_owned(),
                    stage: "recognize".to_owned(),
                },
                FailedPage {
                    page: "p2".to_owned(),
                    stage: "translate".to_owned(),
                },
            ],
        );
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 4)]);
        let koharu = FakeKoharu::new(FakeKoharuState {
            pages: vec!["p1", "p2", "p3", "p4"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("grouped retry should succeed");

        let calls = koharu.0.lock().expect("lock").run_calls.clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            (
                vec!["p1".to_owned(), "p4".to_owned()],
                vec![
                    "recognize".to_owned(),
                    "inpaint".to_owned(),
                    "translate".to_owned(),
                ]
            )
        );
        assert_eq!(
            calls[1],
            (
                vec!["p2".to_owned(), "p3".to_owned()],
                vec!["translate".to_owned()]
            )
        );
        let st = State::load(&dir.state_path()).expect("state");
        assert!(st.mangas[MANGA_ID].chapters["ch-1"].failed_pages.is_empty());
        assert_eq!(st.mangas[MANGA_ID].chapters["ch-1"].status, Status::Saved);
    }

    #[tokio::test]
    async fn partial_retry_keeps_unfinished_pages_when_run_failed_or_stopped() {
        for outcome in [
            RunOutcome::Stopped,
            RunOutcome::Failed {
                reason: "OOM".to_owned(),
            },
        ] {
            let dir = TempDir::new("partial-interrupted");
            let (cfg, cfg_path) = dir.config();
            seed_imported_chapter(
                &dir,
                &cfg,
                "ch-1",
                "1",
                "001",
                vec!["p1", "p2", "p3"],
                vec![
                    FailedPage {
                        page: "p1".to_owned(),
                        stage: "recognize".to_owned(),
                    },
                    FailedPage {
                        page: "p2".to_owned(),
                        stage: "translate".to_owned(),
                    },
                    FailedPage {
                        page: "p3".to_owned(),
                        stage: "translate".to_owned(),
                    },
                ],
            );
            let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 3)]);
            let koharu = FakeKoharu::new(FakeKoharuState {
                pages: vec!["p1", "p2", "p3"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                run_reports: VecDeque::from([
                    // Group 1 (p1) finishes cleanly.
                    RunReport {
                        outcome: RunOutcome::Done,
                        page_failures: Vec::new(),
                    },
                    // Group 2 (p2, p3) fails or stops.
                    RunReport {
                        outcome,
                        page_failures: Vec::new(),
                    },
                ]),
                ..Default::default()
            });
            let opts = TranslateOptions {
                chapters: vec!["1".to_owned()],
                limit: None,
            };
            let k = koharu.clone();
            assert!(
                translate(
                    &cfg,
                    &cfg_path,
                    MANGA_ID,
                    &opts,
                    &md,
                    || {
                        let k = k.clone();
                        async move { Ok(k) }
                    },
                    &RecordingProgress::default(),
                    &CancelFlag::new()
                )
                .await
                .is_err()
            );

            let st = State::load(&dir.state_path()).expect("state");
            assert_eq!(
                st.mangas[MANGA_ID].chapters["ch-1"].failed_pages,
                vec![
                    FailedPage {
                        page: "p2".to_owned(),
                        stage: "translate".to_owned(),
                    },
                    FailedPage {
                        page: "p3".to_owned(),
                        stage: "translate".to_owned(),
                    },
                ]
            );
        }
    }

    #[tokio::test]
    async fn full_run_failed_stopped_or_wrong_lang_retries_whole_chapter() {
        for first_outcome in [
            RunOutcome::Failed {
                reason: "crash".to_owned(),
            },
            RunOutcome::Stopped,
        ] {
            let dir = TempDir::new("full-retry");
            let (cfg, cfg_path) = dir.config();
            seed_imported_chapter(&dir, &cfg, "ch-1", "1", "001", vec!["p1", "p2"], Vec::new());
            let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 2)]);
            let koharu = FakeKoharu::new(FakeKoharuState {
                pages: vec!["p1".to_owned(), "p2".to_owned()],
                run_reports: VecDeque::from([
                    RunReport {
                        outcome: first_outcome,
                        page_failures: vec![PageFailure {
                            page: "p1".to_owned(),
                            stage: "translate".to_owned(),
                            reason: "ignored".to_owned(),
                        }],
                    },
                    RunReport {
                        outcome: RunOutcome::Done,
                        page_failures: Vec::new(),
                    },
                ]),
                ..Default::default()
            });
            let opts = TranslateOptions {
                chapters: vec!["1".to_owned()],
                limit: None,
            };

            let k1 = koharu.clone();
            assert!(
                translate(
                    &cfg,
                    &cfg_path,
                    MANGA_ID,
                    &opts,
                    &md,
                    || {
                        let k = k1.clone();
                        async move { Ok(k) }
                    },
                    &RecordingProgress::default(),
                    &CancelFlag::new()
                )
                .await
                .is_err()
            );
            let st1 = State::load(&dir.state_path()).expect("state 1");
            assert!(
                st1.mangas[MANGA_ID].chapters["ch-1"]
                    .failed_pages
                    .is_empty()
            );

            koharu.0.lock().expect("lock").run_calls.clear();
            let k2 = koharu.clone();
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k2.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new(),
            )
            .await
            .expect("second full run should pass");
            let calls2 = koharu.0.lock().expect("lock").run_calls.clone();
            assert_eq!(
                calls2,
                vec![(
                    vec!["p1".to_owned(), "p2".to_owned()],
                    ALL_STAGES.iter().map(|s| (*s).to_owned()).collect()
                )]
            );
        }

        // Wrong language on full run leaves failed_pages empty and reruns whole chapter.
        let dir = TempDir::new("full-retry-lang");
        let (cfg, cfg_path) = dir.config();
        seed_imported_chapter(&dir, &cfg, "ch-1", "1", "001", vec!["p1", "p2"], Vec::new());
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 2)]);
        let mut page_details = BTreeMap::new();
        page_details.insert("p1".to_owned(), vi_and_null_block_page("en"));
        let koharu = FakeKoharu::new(FakeKoharuState {
            pages: vec!["p1".to_owned(), "p2".to_owned()],
            page_details,
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k1 = koharu.clone();
        let err = translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k1.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect_err("wrong lang must fail");
        assert!(err.to_string().contains("trang 1"), "got: {err}");
        let st1 = State::load(&dir.state_path()).expect("state 1");
        assert!(
            st1.mangas[MANGA_ID].chapters["ch-1"]
                .failed_pages
                .is_empty()
        );

        {
            let mut ks = koharu.0.lock().expect("lock");
            ks.page_details.clear();
            ks.run_calls.clear();
        }
        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("second full run after lang fix should pass");
        let calls2 = koharu.0.lock().expect("lock").run_calls.clone();
        assert_eq!(
            calls2,
            vec![(
                vec!["p1".to_owned(), "p2".to_owned()],
                ALL_STAGES.iter().map(|s| (*s).to_owned()).collect()
            )]
        );
    }

    #[tokio::test]
    async fn partial_retry_falls_back_to_full_run_when_failed_id_missing_from_project() {
        let dir = TempDir::new("partial-stale-id");
        let (cfg, cfg_path) = dir.config();
        seed_imported_chapter(
            &dir,
            &cfg,
            "ch-1",
            "1",
            "001",
            vec!["p1", "p2"],
            vec![FailedPage {
                page: "stale-id".to_owned(),
                stage: "translate".to_owned(),
            }],
        );
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 2)]);
        let koharu = FakeKoharu::new(FakeKoharuState {
            pages: vec!["p1".to_owned(), "p2".to_owned()],
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("stale failed id should fall back to full run");

        let calls = koharu.0.lock().expect("lock").run_calls.clone();
        assert_eq!(
            calls,
            vec![(
                vec!["p1".to_owned(), "p2".to_owned()],
                ALL_STAGES.iter().map(|s| (*s).to_owned()).collect()
            )]
        );
        let st = State::load(&dir.state_path()).expect("state");
        assert!(st.mangas[MANGA_ID].chapters["ch-1"].failed_pages.is_empty());
    }

    #[tokio::test]
    async fn disconnect_during_get_page_after_partial_retry_keeps_failed_pages_until_translated() {
        let dir = TempDir::new("partial-get-page-disconnect");
        let (cfg, cfg_path) = dir.config();
        seed_imported_chapter(
            &dir,
            &cfg,
            "ch-1",
            "1",
            "001",
            vec!["p1", "p2", "p3"],
            vec![FailedPage {
                page: "p1".to_owned(),
                stage: "translate".to_owned(),
            }],
        );
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 3)]);
        let koharu = FakeKoharu::new(FakeKoharuState {
            pages: vec!["p1".to_owned(), "p2".to_owned(), "p3".to_owned()],
            unavailable_on_get_page: true,
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };

        // Run 1: partial retry succeeds on p1, then get_page disconnects.
        let k1 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k1.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new()
            )
            .await
            .is_err()
        );
        let st1 = State::load(&dir.state_path()).expect("state 1");
        let e1 = &st1.mangas[MANGA_ID].chapters["ch-1"];
        assert_eq!(e1.status, Status::Imported);
        assert_eq!(
            e1.failed_pages,
            vec![FailedPage {
                page: "p1".to_owned(),
                stage: "translate".to_owned(),
            }],
            "failed_pages must not be cleared before Status::Translated is saved"
        );

        // Run 2: get_page works again; must NOT run detect or recognize on the whole chapter.
        {
            let mut ks = koharu.0.lock().expect("lock");
            ks.unavailable_on_get_page = false;
            ks.run_calls.clear();
        }
        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("run 2 should succeed");

        let calls2 = koharu.0.lock().expect("lock").run_calls.clone();
        assert_eq!(
            calls2,
            vec![(vec!["p1".to_owned()], vec!["translate".to_owned()])]
        );
        let st2 = State::load(&dir.state_path()).expect("state 2");
        assert_eq!(st2.mangas[MANGA_ID].chapters["ch-1"].status, Status::Saved);
        assert!(
            st2.mangas[MANGA_ID].chapters["ch-1"]
                .failed_pages
                .is_empty()
        );
    }

    #[tokio::test]
    async fn translate_emits_structured_progress_events_for_info_warning_and_error() {
        let dir = TempDir::new("progress-events");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new(
            "My Manga",
            vec![make_chapter("ch-1", "1", 1), make_chapter("ch-2", "2", 1)],
        );
        // ch-1 has no translated blocks (Warning) and succeeds; ch-2 fails export (Error).
        let koharu = FakeKoharu::new(FakeKoharuState {
            default_lang: None,
            ..Default::default()
        });
        // Trigger export error only on second chapter by running ch-1 first, then ch-2.
        let sink = RecordingProgress::default();
        let cancel = CancelFlag::new();
        let opts1 = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k1 = koharu.clone();
        let out1 = translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts1,
            &md,
            || {
                let k = k1.clone();
                async move { Ok(k) }
            },
            &sink,
            &cancel,
        )
        .await
        .expect("ch-1 should succeed");
        assert_eq!(out1, TranslateOutcome::Completed);

        koharu.0.lock().expect("lock").export_err = Some("disk full".to_owned());
        let opts2 = TranslateOptions {
            chapters: vec!["2".to_owned()],
            limit: None,
        };
        let k2 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts2,
                &md,
                || {
                    let k = k2.clone();
                    async move { Ok(k) }
                },
                &sink,
                &cancel,
            )
            .await
            .is_err()
        );

        let events = sink.events();
        assert!(
            events
                .iter()
                .any(|e| e.level == ProgressLevel::Info && e.chapter.as_deref() == Some("1")),
            "expected Info event for chapter 1: {events:?}"
        );
        assert!(
            events.iter().any(|e| {
                e.level == ProgressLevel::Warning
                    && e.chapter.as_deref() == Some("1")
                    && e.step.as_deref() == Some("language_check")
            }),
            "expected Warning event for chapter 1: {events:?}"
        );
        assert!(
            events.iter().any(|e| {
                e.level == ProgressLevel::Error
                    && e.chapter.as_deref() == Some("2")
                    && e.step.as_deref() == Some("export")
            }),
            "expected Error event for chapter 2: {events:?}"
        );
    }

    #[tokio::test]
    async fn translate_stops_cleanly_on_cancel_without_reimporting_on_resume() {
        let dir = TempDir::new("cancel-resume");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 2)]);
        let cancel = CancelFlag::new();
        let koharu = FakeKoharu::new(FakeKoharuState {
            cancel_on_import: Some(cancel.clone()),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let sink = RecordingProgress::default();

        // First run cancels right after import -> returns Ok(Cancelled), NOT Err.
        let k1 = koharu.clone();
        let outcome1 = translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k1.clone();
                async move { Ok(k) }
            },
            &sink,
            &cancel,
        )
        .await
        .expect("cancel must return Ok(Cancelled), not Err");
        assert_eq!(outcome1, TranslateOutcome::Cancelled);
        assert_eq!(koharu.0.lock().expect("lock").imports, 1);
        assert_eq!(koharu.0.lock().expect("lock").runs, 0);

        let st1 = State::load(&dir.state_path()).expect("state after cancel");
        assert_eq!(
            st1.mangas[MANGA_ID].chapters["ch-1"].status,
            Status::Imported
        );

        // Resume with a fresh CancelFlag -> finishes without re-importing.
        let k2 = koharu.clone();
        let fresh_cancel = CancelFlag::new();
        let outcome2 = translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &sink,
            &fresh_cancel,
        )
        .await
        .expect("resume after cancel should succeed");
        assert_eq!(outcome2, TranslateOutcome::Completed);
        assert_eq!(koharu.0.lock().expect("lock").imports, 1);
        assert_eq!(koharu.0.lock().expect("lock").runs, 1);
        assert_eq!(koharu.0.lock().expect("lock").exports, 1);
    }

    #[tokio::test]
    async fn two_chapters_create_distinct_khr_files_and_project_ids() {
        let dir = TempDir::new("two-khr");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new(
            "My Manga",
            vec![make_chapter("ch-1", "1", 1), make_chapter("ch-2", "2", 1)],
        );
        let koharu = FakeKoharu::new(FakeKoharuState::default());
        let opts = TranslateOptions {
            chapters: Vec::new(),
            limit: None,
        };
        let sink = RecordingProgress::default();
        let k = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &sink,
            &CancelFlag::new(),
        )
        .await
        .expect("two chapters should translate");

        let vi_1 = cfg.library_dir.join("My Manga").join("vi").join("001");
        let vi_2 = cfg.library_dir.join("My Manga").join("vi").join("002");
        assert!(vi_1.join("My Manga-vi-001.khr").is_file());
        assert!(vi_2.join("My Manga-vi-002.khr").is_file());

        let st = State::load(&dir.state_path()).expect("state");
        let e1 = &st.mangas[MANGA_ID].chapters["ch-1"];
        let e2 = &st.mangas[MANGA_ID].chapters["ch-2"];
        assert_eq!(e1.project_file.as_deref(), Some("My Manga-vi-001"));
        assert_eq!(e2.project_file.as_deref(), Some("My Manga-vi-002"));
        assert!(e1.project_id.is_some());
        assert!(e2.project_id.is_some());
        assert_ne!(e1.project_id, e2.project_id);
        let ks = koharu.0.lock().expect("lock");
        assert_eq!(ks.create_calls.len(), 2);
        assert_eq!(
            ks.open_path.as_deref(),
            Some(vi_2.join("My Manga-vi-002.khr").as_path())
        );
        drop(ks);
        assert!(
            sink.events().iter().any(
                |e| e.message.contains("My Manga-vi-001.khr") && e.message.contains("tạo project")
            )
        );
    }

    #[tokio::test]
    async fn resumes_chapter_by_reopening_its_project_without_reimporting_when_other_project_open()
    {
        let dir = TempDir::new("reopen-other");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 1)]);
        let cancel = CancelFlag::new();
        let koharu = FakeKoharu::new(FakeKoharuState {
            cancel_on_import: Some(cancel.clone()),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let sink = RecordingProgress::default();

        let k1 = koharu.clone();
        let outcome = translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k1.clone();
                async move { Ok(k) }
            },
            &sink,
            &cancel,
        )
        .await
        .expect("cancel after import");
        assert_eq!(outcome, TranslateOutcome::Cancelled);

        // Open a different project in Koharu.
        let other_dir = dir.0.join("other-proj");
        fs::create_dir_all(&other_dir).expect("create other dir");
        koharu
            .create_project("other", &other_dir)
            .await
            .expect("create other project");

        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &sink,
            &CancelFlag::new(),
        )
        .await
        .expect("resume should reopen ch-1 project");

        let ks = koharu.0.lock().expect("lock");
        assert_eq!(ks.imports, 1);
        assert_eq!(ks.open_calls.len(), 1);
        assert_eq!(ks.open_calls[0].0, "My Manga-vi-001");
        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(st.mangas[MANGA_ID].chapters["ch-1"].status, Status::Saved);
    }

    #[tokio::test]
    async fn matching_project_id_does_not_call_open_project() {
        let dir = TempDir::new("match-no-open");
        let (cfg, cfg_path) = dir.config();
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("001");
        fs::create_dir_all(&vi_dir).expect("vi dir");
        let khr = library::project_file_path(&vi_dir, "001");
        fs::write(&khr, b"fake").expect("khr");

        let mut projects = BTreeMap::new();
        projects.insert(khr.clone(), ("proj-match".to_owned(), vec!["p1".to_owned()]));
        let koharu = FakeKoharu::new(FakeKoharuState {
            project_id: "proj-match".to_owned(),
            pages: vec!["p1".to_owned()],
            open_path: Some(khr),
            projects,
            ..Default::default()
        });

        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-1".to_owned(),
            ChapterEntry {
                chapter: Some("1".to_owned()),
                dir: "001".to_owned(),
                status: Status::Imported,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: Some("001".to_owned()),
                project_id: Some("proj-match".to_owned()),
                pages_before: Some(Vec::new()),
                page_ids: vec!["p1".to_owned()],
            },
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        State { mangas }.save(&dir.state_path()).expect("save state");
        let en_dir = cfg.library_dir.join("My Manga").join("en").join("001");
        fs::create_dir_all(&en_dir).expect("en dir");
        fs::write(en_dir.join("001.jpg"), b"en").expect("en img");

        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 1)]);
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("should succeed without calling open_project");

        assert!(koharu.0.lock().expect("lock").open_calls.is_empty());
        assert!(koharu.0.lock().expect("lock").create_calls.is_empty());
    }

    #[tokio::test]
    async fn resumes_after_crash_between_create_and_saving_project_id() {
        let dir = TempDir::new("crash-create");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new(
            "My Manga",
            vec![make_chapter("ch-1", "1", 1), make_chapter("ch-2", "2", 1)],
        );

        // Case A: crash after create before project_id is saved; .khr is empty -> resume adopts it.
        let koharu = FakeKoharu::new(FakeKoharuState {
            fail_after_create: true,
            ..Default::default()
        });
        let opts1 = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k1 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts1,
                &md,
                || {
                    let k = k1.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new(),
            )
            .await
            .is_err()
        );
        let st_mid = State::load(&dir.state_path()).expect("state mid");
        let e1 = &st_mid.mangas[MANGA_ID].chapters["ch-1"];
        assert_eq!(e1.project_file.as_deref(), Some("My Manga-vi-001"));
        assert!(e1.project_id.is_none());
        let khr1 = cfg
            .library_dir
            .join("My Manga")
            .join("vi")
            .join("001")
            .join("My Manga-vi-001.khr");
        assert!(khr1.is_file());

        let k2 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts1,
            &md,
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("resume empty project after create crash should succeed");
        let st_done = State::load(&dir.state_path()).expect("state done");
        assert_eq!(
            st_done.mangas[MANGA_ID].chapters["ch-1"].status,
            Status::Saved
        );
        assert!(st_done.mangas[MANGA_ID].chapters["ch-1"].project_id.is_some());

        // Case B: project_file set, project_id None, .khr already has pages -> clear error, no import.
        let vi_2 = cfg.library_dir.join("My Manga").join("vi").join("002");
        fs::create_dir_all(&vi_2).expect("vi2");
        let khr2 = library::project_file_path(&vi_2, "002");
        fs::write(&khr2, b"fake2").expect("khr2");
        let en_2 = cfg.library_dir.join("My Manga").join("en").join("002");
        fs::create_dir_all(&en_2).expect("en2");
        fs::write(en_2.join("001.jpg"), b"en2").expect("en2 img");
        {
            let mut ks = koharu.0.lock().expect("lock");
            ks.projects
                .insert(khr2, ("proj-nonempty".to_owned(), vec!["existing".to_owned()]));
            ks.imports = 0;
        }
        let mut st = State::load(&dir.state_path()).expect("state");
        st.mangas.get_mut(MANGA_ID).expect("m").chapters.insert(
            "ch-2".to_owned(),
            ChapterEntry {
                chapter: Some("2".to_owned()),
                dir: "002".to_owned(),
                status: Status::Downloaded,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: Some("002".to_owned()),
                project_id: None,
                pages_before: None,
                page_ids: Vec::new(),
            },
        );
        st.save(&dir.state_path()).expect("save state");

        let opts2 = TranslateOptions {
            chapters: vec!["2".to_owned()],
            limit: None,
        };
        let k3 = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts2,
                &md,
                || {
                    let k = k3.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new(),
            )
            .await
            .is_err()
        );
        assert_eq!(koharu.0.lock().expect("lock").imports, 0);
        let st_after = State::load(&dir.state_path()).expect("state after");
        let e2 = &st_after.mangas[MANGA_ID].chapters["ch-2"];
        assert!(e2.project_id.is_none());
        assert_eq!(
            e2.failure.as_ref().map(|f| f.step.as_str()),
            Some("project")
        );
    }

    #[tokio::test]
    async fn missing_khr_recreates_when_downloaded_and_fails_when_imported() {
        let dir = TempDir::new("missing-khr");
        let (cfg, cfg_path) = dir.config();
        let en_1 = cfg.library_dir.join("My Manga").join("en").join("001");
        fs::create_dir_all(&en_1).expect("en1");
        fs::write(en_1.join("001.jpg"), b"en1").expect("en1 img");
        let en_2 = cfg.library_dir.join("My Manga").join("en").join("002");
        fs::create_dir_all(&en_2).expect("en2");
        fs::write(en_2.join("001.jpg"), b"en2").expect("en2 img");

        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-1".to_owned(),
            ChapterEntry {
                chapter: Some("1".to_owned()),
                dir: "001".to_owned(),
                status: Status::Downloaded,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: Some("001".to_owned()),
                project_id: Some("old-id-1".to_owned()),
                pages_before: Some(vec!["stale".to_owned()]),
                page_ids: vec!["stale".to_owned()],
            },
        );
        chapters.insert(
            "ch-2".to_owned(),
            ChapterEntry {
                chapter: Some("2".to_owned()),
                dir: "002".to_owned(),
                status: Status::Imported,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: Some("002".to_owned()),
                project_id: Some("old-id-2".to_owned()),
                pages_before: Some(Vec::new()),
                page_ids: vec!["p2".to_owned()],
            },
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        State { mangas }.save(&dir.state_path()).expect("save state");

        let md = FakeMangaDex::new(
            "My Manga",
            vec![make_chapter("ch-1", "1", 1), make_chapter("ch-2", "2", 1)],
        );
        let koharu = FakeKoharu::new(FakeKoharuState::default());
        let opts = TranslateOptions {
            chapters: Vec::new(),
            limit: None,
        };
        let k = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new(),
            )
            .await
            .is_err()
        );

        let vi_1_khr = cfg
            .library_dir
            .join("My Manga")
            .join("vi")
            .join("001")
            .join("001.khr");
        let vi_2_khr = cfg
            .library_dir
            .join("My Manga")
            .join("vi")
            .join("002")
            .join("002.khr");
        assert!(vi_1_khr.is_file(), "Downloaded missing .khr should recreate");
        assert!(!vi_2_khr.exists(), "Imported missing .khr must NOT recreate");

        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(st.mangas[MANGA_ID].chapters["ch-1"].status, Status::Saved);
        assert_ne!(
            st.mangas[MANGA_ID].chapters["ch-1"].project_id.as_deref(),
            Some("old-id-1")
        );
        let e2 = &st.mangas[MANGA_ID].chapters["ch-2"];
        assert_eq!(e2.status, Status::Imported);
        let fail = e2.failure.as_ref().expect("ch-2 failure");
        assert_eq!(fail.step, "project");
        assert!(fail.message.contains("002.khr"), "got: {}", fail.message);
    }

    #[tokio::test]
    async fn legacy_chapter_never_calls_create_or_open() {
        let dir = TempDir::new("legacy-ch");
        let (cfg, cfg_path) = dir.config();
        let en_dir = cfg.library_dir.join("My Manga").join("en").join("001");
        fs::create_dir_all(&en_dir).expect("en dir");
        fs::write(en_dir.join("001.jpg"), b"en").expect("en img");

        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-1".to_owned(),
            ChapterEntry {
                chapter: Some("1".to_owned()),
                dir: "001".to_owned(),
                status: Status::Imported,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: None,
                project_id: Some("legacy-proj".to_owned()),
                pages_before: Some(Vec::new()),
                page_ids: vec!["p1".to_owned()],
            },
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        State { mangas }.save(&dir.state_path()).expect("save state");

        let koharu = FakeKoharu::new(FakeKoharuState {
            project_id: "legacy-proj".to_owned(),
            pages: vec!["p1".to_owned()],
            ..Default::default()
        });
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 1)]);
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("legacy chapter succeeds");

        let ks = koharu.0.lock().expect("lock");
        assert!(ks.create_calls.is_empty());
        assert!(ks.open_calls.is_empty());
    }

    #[tokio::test]
    async fn approve_reopens_correct_project_and_reexport_preserves_khr_bytes() {
        let dir = TempDir::new("approve-reopen");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-23", "23", 1)]);
        let koharu = FakeKoharu::new(FakeKoharuState::default());
        let opts = TranslateOptions {
            chapters: vec!["23".to_owned()],
            limit: None,
        };

        let k1 = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k1.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("translate ch-23");

        let khr_path = cfg
            .library_dir
            .join("My Manga")
            .join("vi")
            .join("023")
            .join("My Manga-vi-023.khr");
        let khr_bytes_before = fs::read(&khr_path).expect("read khr before approve");

        // Switch Koharu to another project before approving.
        let other_dir = dir.0.join("other");
        fs::create_dir_all(&other_dir).expect("other dir");
        koharu
            .create_project("other", &other_dir)
            .await
            .expect("open other");

        let k2 = koharu.clone();
        let count = approve(
            &cfg,
            &cfg_path,
            MANGA_ID,
            "23",
            || {
                let k = k2.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
        )
        .await
        .expect("approve should reopen ch-23 project");
        assert_eq!(count, 1);

        let khr_bytes_after = fs::read(&khr_path).expect("read khr after approve");
        assert_eq!(khr_bytes_after, khr_bytes_before);

        let ks = koharu.0.lock().expect("lock");
        assert_eq!(ks.open_calls.len(), 1);
        assert_eq!(ks.open_calls[0].0, "My Manga-vi-023");
    }

    #[tokio::test]
    async fn new_chapter_translates_when_koharu_has_no_project_open() {
        let dir = TempDir::new("no-open-proj");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 1)]);
        let koharu = FakeKoharu::new(FakeKoharuState {
            no_project_open: true,
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        translate(
            &cfg,
            &cfg_path,
            MANGA_ID,
            &opts,
            &md,
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
            &CancelFlag::new(),
        )
        .await
        .expect("new chapter should work even with no project open");

        let st = State::load(&dir.state_path()).expect("state");
        let entry = &st.mangas[MANGA_ID].chapters["ch-1"];
        assert_eq!(entry.status, Status::Saved);
        assert_eq!(entry.project_file.as_deref(), Some("My Manga-vi-001"));
        assert!(entry.project_id.is_some());
        assert!(
            cfg.library_dir
                .join("My Manga")
                .join("vi")
                .join("001")
                .join("My Manga-vi-001.khr")
                .is_file()
        );
    }

    #[tokio::test]
    async fn import_error_keeps_project_file_and_id_and_clears_pages_before() {
        let dir = TempDir::new("import-err-keeps-proj");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-a", "1", 1)]);
        let koharu = FakeKoharu::new(FakeKoharuState {
            import_err: Some("unsupported file".to_owned()),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new(),
            )
            .await
            .is_err()
        );

        let st = State::load(&dir.state_path()).expect("state");
        let entry = &st.mangas[MANGA_ID].chapters["ch-a"];
        assert_eq!(entry.project_file.as_deref(), Some("My Manga-vi-001"));
        assert!(entry.project_id.is_some());
        assert!(entry.pages_before.is_none());
        assert_eq!(
            entry.failure.as_ref().map(|f| f.step.as_str()),
            Some("import")
        );
    }

    #[tokio::test]
    async fn open_project_id_mismatch_errors_without_overwriting_state() {
        let dir = TempDir::new("id-mismatch");
        let (cfg, cfg_path) = dir.config();
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("001");
        fs::create_dir_all(&vi_dir).expect("vi dir");
        let khr = library::project_file_path(&vi_dir, "001");
        fs::write(&khr, b"fake").expect("khr");
        let en_dir = cfg.library_dir.join("My Manga").join("en").join("001");
        fs::create_dir_all(&en_dir).expect("en dir");
        fs::write(en_dir.join("001.jpg"), b"en").expect("en img");

        let mut projects = BTreeMap::new();
        projects.insert(khr, ("different-id".to_owned(), vec!["p1".to_owned()]));
        let koharu = FakeKoharu::new(FakeKoharuState {
            no_project_open: true,
            projects,
            ..Default::default()
        });

        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-1".to_owned(),
            ChapterEntry {
                chapter: Some("1".to_owned()),
                dir: "001".to_owned(),
                status: Status::Imported,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: Some("001".to_owned()),
                project_id: Some("expected-id".to_owned()),
                pages_before: Some(Vec::new()),
                page_ids: vec!["p1".to_owned()],
            },
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        State { mangas }.save(&dir.state_path()).expect("save state");

        let md = FakeMangaDex::new("My Manga", vec![make_chapter("ch-1", "1", 1)]);
        let opts = TranslateOptions {
            chapters: vec!["1".to_owned()],
            limit: None,
        };
        let k = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new(),
            )
            .await
            .is_err()
        );

        let st = State::load(&dir.state_path()).expect("state");
        let e = &st.mangas[MANGA_ID].chapters["ch-1"];
        assert_eq!(e.project_id.as_deref(), Some("expected-id"));
        assert_eq!(
            e.failure.as_ref().map(|f| f.step.as_str()),
            Some("project")
        );
    }

    #[tokio::test]
    async fn create_error_records_project_failure_and_continues_to_next_chapter() {
        let dir = TempDir::new("create-err-cont");
        let (cfg, cfg_path) = dir.config();
        let md = FakeMangaDex::new(
            "My Manga",
            vec![make_chapter("ch-1", "1", 1), make_chapter("ch-2", "2", 1)],
        );
        let koharu = FakeKoharu::new(FakeKoharuState {
            create_err: Some("disk full".to_owned()),
            ..Default::default()
        });
        let opts = TranslateOptions {
            chapters: Vec::new(),
            limit: None,
        };
        let k = koharu.clone();
        assert!(
            translate(
                &cfg,
                &cfg_path,
                MANGA_ID,
                &opts,
                &md,
                || {
                    let k = k.clone();
                    async move { Ok(k) }
                },
                &RecordingProgress::default(),
                &CancelFlag::new(),
            )
            .await
            .is_err()
        );

        let st = State::load(&dir.state_path()).expect("state");
        let e1 = &st.mangas[MANGA_ID].chapters["ch-1"];
        assert_eq!(
            e1.failure.as_ref().map(|f| f.step.as_str()),
            Some("project")
        );
        assert_eq!(st.mangas[MANGA_ID].chapters["ch-2"].status, Status::Saved);
    }

    #[tokio::test]
    async fn old_state_with_short_project_file_still_opens_old_khr_name() {
        let dir = TempDir::new("old-short-project-file");
        let (cfg, cfg_path) = dir.config();
        let en_dir = cfg.library_dir.join("My Manga").join("en").join("023");
        let vi_dir = cfg.library_dir.join("My Manga").join("vi").join("023");
        fs::create_dir_all(&en_dir).expect("en dir");
        fs::create_dir_all(&vi_dir).expect("vi dir");
        fs::write(en_dir.join("001.jpg"), b"en").expect("en img");
        let old_khr = library::project_file_path(&vi_dir, "023");
        fs::write(&old_khr, b"legacy-named-khr").expect("old khr");

        let mut chapters = BTreeMap::new();
        chapters.insert(
            "ch-23".to_owned(),
            ChapterEntry {
                chapter: Some("23".to_owned()),
                dir: "023".to_owned(),
                status: Status::Saved,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: Some("023".to_owned()),
                project_id: Some("old-id-23".to_owned()),
                pages_before: None,
                page_ids: vec!["p1".to_owned()],
            },
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "My Manga".to_owned(),
                dir: "My Manga".to_owned(),
                chapters,
            },
        );
        State { mangas }.save(&dir.state_path()).expect("save state");

        let mut projects = BTreeMap::new();
        projects.insert(
            old_khr.clone(),
            ("old-id-23".to_owned(), vec!["p1".to_owned()]),
        );
        let koharu = FakeKoharu::new(FakeKoharuState {
            no_project_open: true,
            projects,
            ..Default::default()
        });

        let k = koharu.clone();
        approve(
            &cfg,
            &cfg_path,
            MANGA_ID,
            "23",
            || {
                let k = k.clone();
                async move { Ok(k) }
            },
            &RecordingProgress::default(),
        )
        .await
        .expect("old short project_file should still open 023.khr");

        let ks = koharu.0.lock().expect("lock");
        assert_eq!(ks.open_calls.len(), 1);
        assert_eq!(ks.open_calls[0].0, "023");
        assert!(old_khr.is_file());
        assert!(!vi_dir.join("My Manga-vi-023.khr").exists());
        let st = State::load(&dir.state_path()).expect("state");
        assert_eq!(
            st.mangas[MANGA_ID].chapters["ch-23"].project_file.as_deref(),
            Some("023")
        );
    }
}

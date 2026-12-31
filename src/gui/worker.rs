use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;

use crate::auth::{Auth, Credentials, SecretStore};
use crate::config::Config;
use crate::koharu::Koharu;
use crate::mangadex::{self, Chapter, DEFAULT_BASE_URL, MangaDex, MangaHit, SkipReason};
use crate::picker::{
    DEFAULT_SEARCH_LIMIT, SearchApi, SelectableChapter, build_selectable_chapters,
};
use crate::pipeline::{
    self, DryRunReport, KoharuApi, MangaDexApi, TranslateOptions, TranslateOutcome,
};
use crate::progress::{CancelFlag, Progress, ProgressSink};
use crate::state::State;

pub trait AuthApi: Send + Sync {
    fn login(&self, creds: &Credentials) -> impl Future<Output = anyhow::Result<String>> + Send;
    fn check_login(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
}

impl<S: SecretStore + 'static> AuthApi for Auth<S> {
    async fn login(&self, creds: &Credentials) -> anyhow::Result<String> {
        self.login(creds).await
    }

    async fn check_login(&self) -> anyhow::Result<()> {
        let _ = self.access_token().await?;
        Ok(())
    }
}

pub enum WorkerCommand {
    Search {
        req_id: u64,
        query: String,
        config_path: PathBuf,
    },
    Scan {
        req_id: u64,
        manga_id: String,
        title: Option<String>,
        config_path: PathBuf,
    },
    Translate {
        req_id: u64,
        config: Config,
        config_path: PathBuf,
        manga_id: String,
        chapters: Vec<String>,
        cancel: CancelFlag,
    },
    Approve {
        req_id: u64,
        config: Config,
        config_path: PathBuf,
        manga_id: String,
        chapter: String,
    },
    Login {
        req_id: u64,
        creds: Credentials,
    },
    CheckLogin {
        req_id: u64,
    },
    DryRun {
        req_id: u64,
        config: Config,
        config_path: PathBuf,
        manga_id: String,
        chapter: String,
    },
    Unload {
        req_id: u64,
        koharu_url: String,
    },
    Shutdown,
}

impl std::fmt::Debug for WorkerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Search { req_id, query, .. } => f
                .debug_struct("Search")
                .field("req_id", req_id)
                .field("query", query)
                .finish(),
            Self::Scan {
                req_id, manga_id, ..
            } => f
                .debug_struct("Scan")
                .field("req_id", req_id)
                .field("manga_id", manga_id)
                .finish(),
            Self::Translate {
                req_id,
                manga_id,
                chapters,
                ..
            } => f
                .debug_struct("Translate")
                .field("req_id", req_id)
                .field("manga_id", manga_id)
                .field("chapters", chapters)
                .finish(),
            Self::Approve {
                req_id,
                manga_id,
                chapter,
                ..
            } => f
                .debug_struct("Approve")
                .field("req_id", req_id)
                .field("manga_id", manga_id)
                .field("chapter", chapter)
                .finish(),
            Self::Login { req_id, creds } => f
                .debug_struct("Login")
                .field("req_id", req_id)
                .field("creds", creds)
                .finish(),
            Self::CheckLogin { req_id } => f
                .debug_struct("CheckLogin")
                .field("req_id", req_id)
                .finish(),
            Self::DryRun {
                req_id,
                manga_id,
                chapter,
                ..
            } => f
                .debug_struct("DryRun")
                .field("req_id", req_id)
                .field("manga_id", manga_id)
                .field("chapter", chapter)
                .finish(),
            Self::Unload { req_id, .. } => {
                f.debug_struct("Unload").field("req_id", req_id).finish()
            }
            Self::Shutdown => f.write_str("Shutdown"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    SearchDone {
        req_id: u64,
        query: String,
        hits: Vec<MangaHit>,
    },
    SearchError {
        req_id: u64,
        query: String,
        message: String,
    },
    ScanDone {
        req_id: u64,
        manga_id: String,
        title: String,
        selectable: Vec<SelectableChapter>,
        skipped: Vec<(Chapter, SkipReason)>,
    },
    ScanError {
        req_id: u64,
        manga_id: String,
        message: String,
    },
    Progress(Progress),
    TranslateDone {
        req_id: u64,
        outcome: TranslateOutcome,
    },
    TranslateError {
        req_id: u64,
        message: String,
    },
    ApproveDone {
        req_id: u64,
        manga_id: String,
        chapter: String,
        page_count: usize,
    },
    ApproveError {
        req_id: u64,
        manga_id: String,
        chapter: String,
        message: String,
    },
    LoginDone {
        req_id: u64,
        username: String,
    },
    LoginError {
        req_id: u64,
        message: String,
    },
    CheckLoginDone {
        req_id: u64,
    },
    CheckLoginError {
        req_id: u64,
        message: String,
    },
    DryRunDone {
        req_id: u64,
        manga_id: String,
        chapter: String,
        report: DryRunReport,
    },
    DryRunError {
        req_id: u64,
        manga_id: String,
        chapter: String,
        message: String,
    },
    UnloadDone {
        req_id: u64,
    },
    UnloadError {
        req_id: u64,
        message: String,
    },
    Panicked {
        message: String,
    },
}

pub struct WorkerHandle {
    tx: mpsc::Sender<WorkerCommand>,
    rx: mpsc::Receiver<WorkerEvent>,
    busy: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct ChannelProgressSink<R> {
    tx: mpsc::Sender<WorkerEvent>,
    repaint: Arc<R>,
}

impl<R: Fn() + Send + Sync> ProgressSink for ChannelProgressSink<R> {
    fn emit(&self, event: Progress) {
        let _ = self.tx.send(WorkerEvent::Progress(event));
        (self.repaint)();
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "lỗi nội bộ không xác định".to_owned()
    }
}

struct BusyGuard(Arc<AtomicBool>);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct LoginCredsGuard<'a>(&'a mut Credentials);
impl Drop for LoginCredsGuard<'_> {
    fn drop(&mut self) {
        crate::gui::settings::clear_login_fields(
            &mut self.0.username,
            &mut self.0.password,
            &mut self.0.client_id,
            &mut self.0.client_secret,
        );
    }
}

async fn run_scan<M: SearchApi>(
    mangadex: &M,
    req_id: u64,
    manga_id: String,
    title: Option<String>,
    config_path: PathBuf,
) -> WorkerEvent {
    let resolved_title = match title {
        Some(t) if !t.trim().is_empty() => t,
        _ => match mangadex.manga_title(&manga_id).await {
            Ok(t) => t,
            Err(err) => {
                return WorkerEvent::ScanError {
                    req_id,
                    manga_id,
                    message: format!("{err:#}"),
                };
            }
        },
    };

    let feed = match mangadex.feed(&manga_id).await {
        Ok(f) => f,
        Err(err) => {
            return WorkerEvent::ScanError {
                req_id,
                manga_id,
                message: format!("{err:#}"),
            };
        }
    };

    let (state_path, _) = pipeline::state_paths(&config_path);
    let state = match State::load(&state_path) {
        Ok(s) => s,
        Err(err) => {
            return WorkerEvent::ScanError {
                req_id,
                manga_id,
                message: format!("{err:#}"),
            };
        }
    };
    let report = mangadex::find_missing(&feed);
    let selectable = build_selectable_chapters(&report.missing, &feed, state.mangas.get(&manga_id));

    WorkerEvent::ScanDone {
        req_id,
        manga_id,
        title: resolved_title,
        selectable,
        skipped: report.skipped,
    }
}

struct NoopAuth;
impl AuthApi for NoopAuth {
    async fn login(&self, _creds: &Credentials) -> anyhow::Result<String> {
        anyhow::bail!("chưa cấu hình AuthApi")
    }
    async fn check_login(&self) -> anyhow::Result<()> {
        anyhow::bail!("chưa cấu hình AuthApi")
    }
}

impl WorkerHandle {
    pub fn spawn_default<R>(busy: Arc<AtomicBool>, repaint: R) -> anyhow::Result<Self>
    where
        R: Fn() + Send + Sync + 'static,
    {
        let md = MangaDex::new(DEFAULT_BASE_URL)?;
        let auth = Auth::new(crate::auth::WindowsKeyringStore)?;
        Ok(Self::spawn_with_auth(
            md,
            |url| async move { Koharu::connect(&url).await },
            auth,
            busy,
            repaint,
        ))
    }

    pub fn spawn_with<M, K, F, Fut, R>(
        mangadex: M,
        connect_koharu: F,
        busy: Arc<AtomicBool>,
        repaint: R,
    ) -> Self
    where
        M: SearchApi + MangaDexApi + 'static,
        K: KoharuApi + 'static,
        F: Fn(String) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<K>> + Send + 'static,
        R: Fn() + Send + Sync + 'static,
    {
        Self::spawn_with_auth(mangadex, connect_koharu, NoopAuth, busy, repaint)
    }

    pub fn spawn_with_auth<M, K, A, F, Fut, R>(
        mangadex: M,
        connect_koharu: F,
        auth: A,
        busy: Arc<AtomicBool>,
        repaint: R,
    ) -> Self
    where
        M: SearchApi + MangaDexApi + 'static,
        K: KoharuApi + 'static,
        A: AuthApi + 'static,
        F: Fn(String) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<K>> + Send + 'static,
        R: Fn() + Send + Sync + 'static,
    {
        let (tx, cmd_rx) = mpsc::channel();
        let (evt_tx, rx) = mpsc::channel();
        let busy_thread = Arc::clone(&busy);
        let repaint = Arc::new(repaint);

        let handle = std::thread::Builder::new()
            .name("koharu-worker".to_owned())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = evt_tx.send(WorkerEvent::Panicked {
                        message: "Không khởi tạo được luồng xử lý nền.".to_owned(),
                    });
                    (repaint)();
                    return;
                };

                while let Ok(cmd) = cmd_rx.recv() {
                    if matches!(cmd, WorkerCommand::Shutdown) {
                        break;
                    }

                    let is_busy_job = matches!(
                        cmd,
                        WorkerCommand::Translate { .. } | WorkerCommand::Approve { .. }
                    );
                    let _guard = if is_busy_job {
                        busy_thread.store(true, Ordering::Release);
                        Some(BusyGuard(Arc::clone(&busy_thread)))
                    } else {
                        None
                    };

                    let sink = ChannelProgressSink {
                        tx: evt_tx.clone(),
                        repaint: Arc::clone(&repaint),
                    };

                    let run_result = catch_unwind(AssertUnwindSafe(|| {
                        rt.block_on(async {
                            match cmd {
                                WorkerCommand::Search {
                                    req_id,
                                    query,
                                    config_path,
                                } => {
                                    let trimmed = query.trim();
                                    if trimmed.is_empty() {
                                        return WorkerEvent::SearchError {
                                            req_id,
                                            query,
                                            message: "Vui lòng nhập tên truyện hoặc link MangaDex."
                                                .to_owned(),
                                        };
                                    }
                                    if let Ok(manga_id) = mangadex::parse_manga_id(trimmed) {
                                        return run_scan(
                                            &mangadex,
                                            req_id,
                                            manga_id,
                                            None,
                                            config_path,
                                        )
                                        .await;
                                    }
                                    match SearchApi::search(
                                        &mangadex,
                                        trimmed,
                                        DEFAULT_SEARCH_LIMIT,
                                    )
                                    .await
                                    {
                                        Ok(hits) => WorkerEvent::SearchDone {
                                            req_id,
                                            query: trimmed.to_owned(),
                                            hits,
                                        },
                                        Err(err) => WorkerEvent::SearchError {
                                            req_id,
                                            query: trimmed.to_owned(),
                                            message: format!("{err:#}"),
                                        },
                                    }
                                }
                                WorkerCommand::Scan {
                                    req_id,
                                    manga_id,
                                    title,
                                    config_path,
                                } => {
                                    run_scan(&mangadex, req_id, manga_id, title, config_path).await
                                }
                                WorkerCommand::Translate {
                                    req_id,
                                    config,
                                    config_path,
                                    manga_id,
                                    chapters,
                                    cancel,
                                } => {
                                    let koharu_url = config.koharu_url.clone();
                                    let opts = TranslateOptions {
                                        chapters,
                                        limit: None,
                                    };
                                    match pipeline::translate(
                                        &config,
                                        &config_path,
                                        &manga_id,
                                        &opts,
                                        &mangadex,
                                        || connect_koharu(koharu_url.clone()),
                                        &sink,
                                        &cancel,
                                    )
                                    .await
                                    {
                                        Ok(outcome) => {
                                            WorkerEvent::TranslateDone { req_id, outcome }
                                        }
                                        Err(err) => WorkerEvent::TranslateError {
                                            req_id,
                                            message: format!("{err:#}"),
                                        },
                                    }
                                }
                                WorkerCommand::Approve {
                                    req_id,
                                    config,
                                    config_path,
                                    manga_id,
                                    chapter,
                                } => {
                                    let koharu_url = config.koharu_url.clone();
                                    match pipeline::approve(
                                        &config,
                                        &config_path,
                                        &manga_id,
                                        &chapter,
                                        || connect_koharu(koharu_url.clone()),
                                        &sink,
                                    )
                                    .await
                                    {
                                        Ok(page_count) => WorkerEvent::ApproveDone {
                                            req_id,
                                            manga_id,
                                            chapter,
                                            page_count,
                                        },
                                        Err(err) => WorkerEvent::ApproveError {
                                            req_id,
                                            manga_id,
                                            chapter,
                                            message: format!("{err:#}"),
                                        },
                                    }
                                }
                                WorkerCommand::Login { req_id, mut creds } => {
                                    let guard = LoginCredsGuard(&mut creds);
                                    let res = auth.login(guard.0).await;
                                    drop(guard);
                                    match res {
                                        Ok(username) => WorkerEvent::LoginDone { req_id, username },
                                        Err(err) => WorkerEvent::LoginError {
                                            req_id,
                                            message: format!("{err:#}"),
                                        },
                                    }
                                }
                                WorkerCommand::CheckLogin { req_id } => {
                                    match auth.check_login().await {
                                        Ok(()) => WorkerEvent::CheckLoginDone { req_id },
                                        Err(err) => WorkerEvent::CheckLoginError {
                                            req_id,
                                            message: format!("{err:#}"),
                                        },
                                    }
                                }
                                WorkerCommand::DryRun {
                                    req_id,
                                    config,
                                    config_path,
                                    manga_id,
                                    chapter,
                                } => {
                                    match pipeline::upload_dry_run(
                                        &config,
                                        &config_path,
                                        &manga_id,
                                        &chapter,
                                    ) {
                                        Ok(report) => WorkerEvent::DryRunDone {
                                            req_id,
                                            manga_id,
                                            chapter,
                                            report,
                                        },
                                        Err(err) => WorkerEvent::DryRunError {
                                            req_id,
                                            manga_id,
                                            chapter,
                                            message: format!("{err:#}"),
                                        },
                                    }
                                }
                                WorkerCommand::Unload { req_id, koharu_url } => {
                                    match connect_koharu(koharu_url).await {
                                        Ok(koharu) => match koharu.unload().await {
                                            Ok(()) => WorkerEvent::UnloadDone { req_id },
                                            Err(err) => WorkerEvent::UnloadError {
                                                req_id,
                                                message: format!("{err:#}"),
                                            },
                                        },
                                        Err(err) => WorkerEvent::UnloadError {
                                            req_id,
                                            message: format!("{err:#}"),
                                        },
                                    }
                                }
                                WorkerCommand::Shutdown => unreachable!(),
                            }
                        })
                    }));

                    drop(_guard);

                    let event = match run_result {
                        Ok(evt) => evt,
                        Err(payload) => WorkerEvent::Panicked {
                            message: format!(
                                "Tác vụ nền gặp lỗi đột ngột: {}",
                                panic_message(payload)
                            ),
                        },
                    };
                    let _ = evt_tx.send(event);
                    (repaint)();
                }
            })
            .ok();

        Self {
            tx,
            rx,
            busy,
            handle,
        }
    }

    pub fn send(&self, cmd: WorkerCommand) -> Result<(), Box<mpsc::SendError<WorkerCommand>>> {
        self.tx.send(cmd).map_err(Box::new)
    }

    pub fn try_recv(&self) -> Result<WorkerEvent, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    pub fn recv_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<WorkerEvent, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerCommand::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use crate::config::ImageFormat;
    use crate::koharu::{
        LayerNode, PageDetail, PageInfo, ProjectInfo, RunOutcome, RunReport, TranslationInfo,
    };
    use crate::state::{ChapterEntry, MangaEntry, State, StateLock, Status};

    use super::*;

    const MANGA_ID: &str = "08ff391a-7991-4c43-8741-531d7d0b2165";

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let id = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "koharu-auto-worker-{label}-{}-{id}",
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
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    use std::sync::atomic::Ordering;

    #[derive(Clone, Default)]
    struct FakeDex {
        hits: Vec<MangaHit>,
        title: String,
        feed: Vec<Chapter>,
        search_calls: Arc<AtomicUsize>,
        panic_on_search: Arc<AtomicBool>,
    }

    impl SearchApi for FakeDex {
        async fn search(&self, _query: &str, _limit: usize) -> anyhow::Result<Vec<MangaHit>> {
            self.search_calls.fetch_add(1, Ordering::SeqCst);
            if self.panic_on_search.swap(false, Ordering::SeqCst) {
                panic!("simulated worker panic");
            }
            Ok(self.hits.clone())
        }

        async fn manga_title(&self, _manga_id: &str) -> anyhow::Result<String> {
            Ok(self.title.clone())
        }

        async fn feed(&self, _manga_id: &str) -> anyhow::Result<Vec<Chapter>> {
            Ok(self.feed.clone())
        }
    }

    impl MangaDexApi for FakeDex {
        async fn manga_title(&self, _manga_id: &str) -> anyhow::Result<String> {
            Ok(self.title.clone())
        }

        async fn feed(&self, _manga_id: &str) -> anyhow::Result<Vec<Chapter>> {
            Ok(self.feed.clone())
        }

        async fn download_chapter(&self, chapter_id: &str, dest: &Path) -> anyhow::Result<usize> {
            let pages = self
                .feed
                .iter()
                .find(|c| c.id == chapter_id)
                .map_or(1, |c| c.pages);
            fs::create_dir_all(dest).expect("create en");
            for i in 1..=pages {
                fs::write(dest.join(format!("{i:03}.jpg")), b"img").expect("write");
            }
            Ok(pages)
        }
    }

    #[derive(Clone, Default)]
    struct FakeKoharu {
        pages: Arc<Mutex<Vec<String>>>,
        cancel_on_import: Arc<Mutex<Option<CancelFlag>>>,
    }

    impl KoharuApi for FakeKoharu {
        async fn create_project(&self, name: &str, folder: &Path) -> anyhow::Result<()> {
            fs::create_dir_all(folder).expect("create fake project dir");
            fs::write(crate::library::project_file_path(folder, name), b"fake-khr")
                .expect("write fake khr");
            self.pages.lock().expect("lock").clear();
            Ok(())
        }

        async fn open_project(&self, _name: &str, _folder: &Path) -> anyhow::Result<()> {
            Ok(())
        }

        async fn get_project(&self) -> anyhow::Result<ProjectInfo> {
            let pages = self.pages.lock().expect("lock").clone();
            Ok(ProjectInfo {
                id: "proj-1".to_owned(),
                pages: pages
                    .into_iter()
                    .map(|id| PageInfo {
                        id,
                        texts: 1,
                        translated: 1,
                    })
                    .collect(),
            })
        }

        async fn unload(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn get_page(&self, _page_id: &str) -> anyhow::Result<PageDetail> {
            Ok(PageDetail {
                name: Some("001".to_owned()),
                layers: vec![LayerNode {
                    kind: "block".to_owned(),
                    translation: Some(TranslationInfo {
                        language: Some("vi".to_owned()),
                    }),
                    children: Vec::new(),
                }],
            })
        }

        async fn import(&self, _path: &Path) -> anyhow::Result<()> {
            self.pages.lock().expect("lock").push("p1".to_owned());
            if let Some(flag) = self.cancel_on_import.lock().expect("lock").take() {
                flag.cancel();
            }
            Ok(())
        }

        async fn run_to_end(
            &self,
            _pages: &[String],
            _stages: &[&str],
        ) -> anyhow::Result<RunReport> {
            Ok(RunReport {
                outcome: RunOutcome::Done,
                page_failures: Vec::new(),
            })
        }

        async fn export(
            &self,
            dest: &Path,
            pages: &[String],
            _format: ImageFormat,
        ) -> anyhow::Result<Vec<String>> {
            fs::create_dir_all(dest).expect("create dest");
            let names: Vec<String> = (1..=pages.len()).map(|i| format!("{i:03}.jpg")).collect();
            for n in &names {
                fs::write(dest.join(n), b"vi").expect("write vi");
            }
            Ok(names)
        }
    }

    fn sample_chapter(id: &str, num: &str, pages: usize) -> Chapter {
        Chapter {
            id: id.to_owned(),
            volume: None,
            chapter: Some(num.to_owned()),
            title: None,
            language: "en".to_owned(),
            pages,
            external_url: None,
            is_unavailable: false,
            groups: vec!["G".to_owned()],
        }
    }

    #[test]
    fn worker_search_link_shortcut_and_scan_work() {
        let dir = TempDir::new("search-scan");
        let (_, cfg_path) = dir.config();
        let dex = FakeDex {
            hits: vec![MangaHit {
                id: MANGA_ID.to_owned(),
                title: "Ichigo".to_owned(),
                author: Some("Author".to_owned()),
                year: Some(2022),
                status: "ongoing".to_owned(),
                has_vi: true,
            }],
            title: "Ichigo".to_owned(),
            feed: vec![sample_chapter("c24", "24", 1)],
            ..Default::default()
        };
        let busy = Arc::new(AtomicBool::new(false));
        let worker = WorkerHandle::spawn_with(
            dex.clone(),
            |_| async { Ok(FakeKoharu::default()) },
            busy,
            || {},
        );

        // 1. Title search.
        worker
            .send(WorkerCommand::Search {
                req_id: 1,
                query: "ichigo".to_owned(),
                config_path: cfg_path.clone(),
            })
            .expect("send search");
        let evt = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("search event");
        assert!(matches!(evt, WorkerEvent::SearchDone { req_id: 1, .. }));
        assert_eq!(dex.search_calls.load(Ordering::SeqCst), 1);

        // 2. Link passed to Search skips search() and scans directly.
        worker
            .send(WorkerCommand::Search {
                req_id: 2,
                query: format!("https://mangadex.org/title/{MANGA_ID}/ichigo"),
                config_path: cfg_path,
            })
            .expect("send link search");
        let evt2 = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("scan event");
        match evt2 {
            WorkerEvent::ScanDone {
                req_id: 2,
                manga_id,
                selectable,
                ..
            } => {
                assert_eq!(manga_id, MANGA_ID);
                assert_eq!(selectable.len(), 1);
            }
            other => panic!("expected ScanDone, got {other:?}"),
        }
        assert_eq!(dex.search_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn worker_translate_cancel_and_lock_error_and_panic_recovery() {
        let dir = TempDir::new("translate-panic");
        let (cfg, cfg_path) = dir.config();

        // Seed chapter 23 saved so it doesn't interfere.
        let mut chapters = BTreeMap::new();
        chapters.insert(
            "c23".to_owned(),
            ChapterEntry {
                chapter: Some("23".to_owned()),
                dir: "023".to_owned(),
                status: Status::Saved,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: None,
                project_id: None,
                pages_before: None,
                page_ids: Vec::new(),
            },
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "Ichigo".to_owned(),
                dir: "Ichigo".to_owned(),
                chapters,
            },
        );
        State { mangas }
            .save(&dir.0.join("state.json"))
            .expect("seed");

        let dex = FakeDex {
            title: "Ichigo".to_owned(),
            feed: vec![sample_chapter("c24", "24", 1)],
            ..Default::default()
        };
        let koharu = FakeKoharu::default();
        let k_factory = koharu.clone();
        let busy = Arc::new(AtomicBool::new(false));
        let worker = WorkerHandle::spawn_with(
            dex.clone(),
            move |_| {
                let k = k_factory.clone();
                async move { Ok(k) }
            },
            Arc::clone(&busy),
            || {},
        );

        // 1. Lock error returns readable message.
        let lock = StateLock::acquire(&dir.0.join("state.lock")).expect("hold lock");
        worker
            .send(WorkerCommand::Translate {
                req_id: 1,
                config: cfg.clone(),
                config_path: cfg_path.clone(),
                manga_id: MANGA_ID.to_owned(),
                chapters: vec!["24".to_owned()],
                cancel: CancelFlag::new(),
            })
            .expect("send locked translate");
        let evt = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("lock error event");
        match evt {
            WorkerEvent::TranslateError { message, .. } => {
                assert!(
                    message.contains("khóa") || message.contains("đang chạy"),
                    "got: {message}"
                );
            }
            other => panic!("expected TranslateError, got {other:?}"),
        }
        assert!(!busy.load(Ordering::Acquire));
        drop(lock);

        // 2. Cancel returns TranslateDone(Cancelled).
        let cancel = CancelFlag::new();
        *koharu.cancel_on_import.lock().expect("lock") = Some(cancel.clone());
        worker
            .send(WorkerCommand::Translate {
                req_id: 2,
                config: cfg.clone(),
                config_path: cfg_path.clone(),
                manga_id: MANGA_ID.to_owned(),
                chapters: vec!["24".to_owned()],
                cancel,
            })
            .expect("send cancel translate");
        let mut got_done = None;
        for _ in 0..50 {
            let e = worker.recv_timeout(Duration::from_secs(5)).expect("event");
            if let WorkerEvent::TranslateDone { outcome, .. } = e {
                got_done = Some(outcome);
                break;
            }
        }
        assert_eq!(got_done, Some(TranslateOutcome::Cancelled));
        assert!(!busy.load(Ordering::Acquire));

        // 3. Panic inside job emits Panicked and worker stays alive for next command.
        dex.panic_on_search.store(true, Ordering::SeqCst);
        worker
            .send(WorkerCommand::Search {
                req_id: 3,
                query: "boom".to_owned(),
                config_path: cfg_path.clone(),
            })
            .expect("send panicking search");
        let panic_evt = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("panic event");
        assert!(
            matches!(panic_evt, WorkerEvent::Panicked { .. }),
            "got: {panic_evt:?}"
        );
        assert!(!busy.load(Ordering::Acquire));

        worker
            .send(WorkerCommand::Search {
                req_id: 4,
                query: "after panic".to_owned(),
                config_path: cfg_path,
            })
            .expect("send post-panic search");
        let recovered = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("recovered event");
        assert!(
            matches!(recovered, WorkerEvent::SearchDone { req_id: 4, .. }),
            "got: {recovered:?}"
        );
    }

    #[test]
    fn worker_scan_reports_error_on_corrupt_state_json() {
        let dir = TempDir::new("corrupt-state-scan");
        let (_, cfg_path) = dir.config();
        fs::write(dir.0.join("state.json"), "{ invalid json").expect("write corrupt state");

        let dex = FakeDex {
            title: "Ichigo".to_owned(),
            feed: vec![sample_chapter("c24", "24", 1)],
            ..Default::default()
        };
        let worker = WorkerHandle::spawn_with(
            dex,
            |_| async { Ok(FakeKoharu::default()) },
            Arc::new(AtomicBool::new(false)),
            || {},
        );

        worker
            .send(WorkerCommand::Scan {
                req_id: 1,
                manga_id: MANGA_ID.to_owned(),
                title: None,
                config_path: cfg_path,
            })
            .expect("send scan");
        let evt = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("scan event");
        assert!(
            matches!(evt, WorkerEvent::ScanError { req_id: 1, .. }),
            "expected ScanError on corrupt state.json, got: {evt:?}"
        );
    }

    #[test]
    fn worker_approve_runs_pipeline_approve_and_reports_done_or_error() {
        let dir = TempDir::new("worker-approve");
        let (cfg, cfg_path) = dir.config();
        let en_dir = cfg.library_dir.join("Ichigo").join("en").join("023");
        let vi_dir = cfg.library_dir.join("Ichigo").join("vi").join("023");
        fs::create_dir_all(&en_dir).expect("create en");
        fs::create_dir_all(&vi_dir).expect("create vi");
        fs::write(en_dir.join("001.jpg"), b"en").expect("w en");
        fs::write(vi_dir.join("001.jpg"), b"old").expect("w vi");

        let mut chapters = BTreeMap::new();
        chapters.insert(
            "c23".to_owned(),
            ChapterEntry {
                chapter: Some("23".to_owned()),
                dir: "023".to_owned(),
                status: Status::Saved,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: None,
                project_id: Some("proj-1".to_owned()),
                pages_before: None,
                page_ids: vec!["p1".to_owned()],
            },
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "Ichigo".to_owned(),
                dir: "Ichigo".to_owned(),
                chapters,
            },
        );
        State { mangas }
            .save(&dir.0.join("state.json"))
            .expect("seed state");

        let koharu = FakeKoharu {
            pages: Arc::new(Mutex::new(vec!["p1".to_owned()])),
            ..Default::default()
        };
        let kf = koharu.clone();
        let busy = Arc::new(AtomicBool::new(false));
        let worker = WorkerHandle::spawn_with(
            FakeDex::default(),
            move |_| {
                let k = kf.clone();
                async move { Ok(k) }
            },
            Arc::clone(&busy),
            || {},
        );

        worker
            .send(WorkerCommand::Approve {
                req_id: 1,
                config: cfg.clone(),
                config_path: cfg_path.clone(),
                manga_id: MANGA_ID.to_owned(),
                chapter: "023".to_owned(),
            })
            .expect("send approve");

        let mut done_count = None;
        for _ in 0..20 {
            let e = worker.recv_timeout(Duration::from_secs(5)).expect("evt");
            if let WorkerEvent::ApproveDone { page_count, .. } = e {
                done_count = Some(page_count);
                break;
            }
        }
        assert_eq!(done_count, Some(1));
        assert!(!busy.load(Ordering::Acquire));
        assert_eq!(fs::read(vi_dir.join("001.jpg")).expect("r vi"), b"vi");

        // Missing chapter returns ApproveError.
        worker
            .send(WorkerCommand::Approve {
                req_id: 2,
                config: cfg,
                config_path: cfg_path,
                manga_id: MANGA_ID.to_owned(),
                chapter: "999".to_owned(),
            })
            .expect("send bad approve");
        let err_evt = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("err evt");
        assert!(
            matches!(err_evt, WorkerEvent::ApproveError { req_id: 2, .. }),
            "expected ApproveError, got: {err_evt:?}"
        );
    }

    #[test]
    fn worker_command_login_debug_redacts_secrets() {
        let cmd = WorkerCommand::Login {
            req_id: 7,
            creds: Credentials {
                username: "alice".to_owned(),
                password: "very-secret-password".to_owned(),
                client_id: "cid-123".to_owned(),
                client_secret: "very-secret-client-secret".to_owned(),
            },
        };
        let dbg = format!("{cmd:?}");
        assert!(dbg.contains("alice"), "got: {dbg}");
        assert!(dbg.contains("[REDACTED]"), "got: {dbg}");
        assert!(
            !dbg.contains("very-secret-password"),
            "leaked password: {dbg}"
        );
        assert!(
            !dbg.contains("very-secret-client-secret"),
            "leaked client secret: {dbg}"
        );
    }

    #[tokio::test]
    async fn worker_login_check_login_and_dry_run_use_fake_store_and_mock_server() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        #[derive(Clone, Default)]
        struct FakeStore(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);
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

        let auth_srv = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok-1",
                "refresh_token": "ref-1",
                "expires_in": 900
            })))
            .mount(&auth_srv)
            .await;
        Mock::given(method("GET"))
            .and(path("/user/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "attributes": { "username": "alice_md" } }
            })))
            .mount(&auth_srv)
            .await;

        let store = FakeStore::default();
        let auth = Auth::with_endpoints(
            store.clone(),
            format!("{}/token", auth_srv.uri()),
            auth_srv.uri(),
        )
        .expect("build auth");
        let worker = WorkerHandle::spawn_with_auth(
            FakeDex::default(),
            |_| async { Ok(FakeKoharu::default()) },
            auth,
            Arc::new(AtomicBool::new(false)),
            || {},
        );

        // 1. Login succeeds and saves to fake store.
        worker
            .send(WorkerCommand::Login {
                req_id: 1,
                creds: Credentials {
                    username: "alice".to_owned(),
                    password: "pw".to_owned(),
                    client_id: "cid".to_owned(),
                    client_secret: "csec".to_owned(),
                },
            })
            .expect("send login");
        let login_evt = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("login evt");
        match login_evt {
            WorkerEvent::LoginDone {
                req_id: 1,
                username,
            } => {
                assert_eq!(username, "alice_md");
            }
            other => panic!("expected LoginDone, got {other:?}"),
        }
        assert!(crate::gui::settings::has_saved_login(&store));

        // 2. CheckLogin succeeds against mock server.
        worker
            .send(WorkerCommand::CheckLogin { req_id: 2 })
            .expect("send check login");
        let check_evt = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("check evt");
        assert!(
            matches!(check_evt, WorkerEvent::CheckLoginDone { req_id: 2 }),
            "expected CheckLoginDone, got {check_evt:?}"
        );

        // 3. DryRun runs upload_dry_run locally.
        let dir = TempDir::new("worker-dry-run");
        let (cfg, cfg_path) = dir.config();
        let vi_dir = cfg.library_dir.join("Ichigo").join("vi").join("023");
        fs::create_dir_all(&vi_dir).expect("create vi");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 255]))
            .save_with_format(vi_dir.join("001.png"), image::ImageFormat::Png)
            .expect("write png");

        let mut chapters = BTreeMap::new();
        chapters.insert(
            "c23".to_owned(),
            ChapterEntry {
                chapter: Some("23".to_owned()),
                dir: "023".to_owned(),
                status: Status::Approved,
                failure: None,
                failed_pages: Vec::new(),
                page_count: 1,
                project_file: None,
                project_id: None,
                pages_before: None,
                page_ids: Vec::new(),
            },
        );
        let mut mangas = BTreeMap::new();
        mangas.insert(
            MANGA_ID.to_owned(),
            MangaEntry {
                title: "Ichigo".to_owned(),
                dir: "Ichigo".to_owned(),
                chapters,
            },
        );
        State { mangas }
            .save(&dir.0.join("state.json"))
            .expect("seed state");

        worker
            .send(WorkerCommand::DryRun {
                req_id: 3,
                config: cfg,
                config_path: cfg_path,
                manga_id: MANGA_ID.to_owned(),
                chapter: "23".to_owned(),
            })
            .expect("send dry run");
        let dry_evt = worker
            .recv_timeout(Duration::from_secs(5))
            .expect("dry evt");
        match dry_evt {
            WorkerEvent::DryRunDone {
                req_id: 3, report, ..
            } => {
                assert!(report.passed, "expected dry-run pass:\n{}", report.output);
            }
            other => panic!("expected DryRunDone, got {other:?}"),
        }
    }

    #[test]
    fn login_creds_guard_zeroizes_all_fields_on_ok_err_and_panic() {
        let mut creds = Credentials {
            username: "alice".to_owned(),
            password: "pw-secret-value".to_owned(),
            client_id: "cid-value".to_owned(),
            client_secret: "csec-secret-value".to_owned(),
        };
        let u_ptr = creds.username.as_ptr();
        let u_len = creds.username.len();
        let pw_ptr = creds.password.as_ptr();
        let pw_len = creds.password.len();
        let cid_ptr = creds.client_id.as_ptr();
        let cid_len = creds.client_id.len();
        let cs_ptr = creds.client_secret.as_ptr();
        let cs_len = creds.client_secret.len();

        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = LoginCredsGuard(&mut creds);
            panic!("simulated auth panic");
        }));

        assert!(creds.username.is_empty());
        assert!(creds.password.is_empty());
        assert!(creds.client_id.is_empty());
        assert!(creds.client_secret.is_empty());
        // SAFETY: creds is still alive and clear_login_fields wipes bytes in place without freeing.
        unsafe {
            assert!(
                std::slice::from_raw_parts(u_ptr, u_len)
                    .iter()
                    .all(|&b| b == 0)
            );
            assert!(
                std::slice::from_raw_parts(pw_ptr, pw_len)
                    .iter()
                    .all(|&b| b == 0)
            );
            assert!(
                std::slice::from_raw_parts(cid_ptr, cid_len)
                    .iter()
                    .all(|&b| b == 0)
            );
            assert!(
                std::slice::from_raw_parts(cs_ptr, cs_len)
                    .iter()
                    .all(|&b| b == 0)
            );
        }
    }

    #[test]
    fn worker_login_error_and_panic_keep_worker_alive() {
        enum Mode {
            Err,
            Panic,
            Ok,
        }
        struct FlakyAuth(Mutex<std::collections::VecDeque<Mode>>);
        impl AuthApi for FlakyAuth {
            async fn login(&self, _creds: &Credentials) -> anyhow::Result<String> {
                let mode = self.0.lock().expect("lock").pop_front().unwrap_or(Mode::Ok);
                match mode {
                    Mode::Err => anyhow::bail!("bad credentials"),
                    Mode::Panic => panic!("boom during login"),
                    Mode::Ok => Ok("recovered_user".to_owned()),
                }
            }
            async fn check_login(&self) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let modes = std::collections::VecDeque::from([Mode::Err, Mode::Panic, Mode::Ok]);
        let worker = WorkerHandle::spawn_with_auth(
            FakeDex::default(),
            |_| async { Ok(FakeKoharu::default()) },
            FlakyAuth(Mutex::new(modes)),
            Arc::new(AtomicBool::new(false)),
            || {},
        );

        let make_creds = || Credentials {
            username: "alice".to_owned(),
            password: "pw-secret".to_owned(),
            client_id: "cid".to_owned(),
            client_secret: "csec-secret".to_owned(),
        };

        // 1. Auth error -> LoginError.
        worker
            .send(WorkerCommand::Login {
                req_id: 1,
                creds: make_creds(),
            })
            .expect("send err login");
        let e1 = worker.recv_timeout(Duration::from_secs(5)).expect("e1");
        assert!(
            matches!(e1, WorkerEvent::LoginError { req_id: 1, .. }),
            "got: {e1:?}"
        );

        // 2. Auth panic -> Panicked, worker stays alive.
        worker
            .send(WorkerCommand::Login {
                req_id: 2,
                creds: make_creds(),
            })
            .expect("send panic login");
        let e2 = worker.recv_timeout(Duration::from_secs(5)).expect("e2");
        assert!(matches!(e2, WorkerEvent::Panicked { .. }), "got: {e2:?}");

        // 3. Subsequent login succeeds.
        worker
            .send(WorkerCommand::Login {
                req_id: 3,
                creds: make_creds(),
            })
            .expect("send ok login");
        let e3 = worker.recv_timeout(Duration::from_secs(5)).expect("e3");
        assert!(
            matches!(e3, WorkerEvent::LoginDone { req_id: 3, .. }),
            "got: {e3:?}"
        );
    }
}

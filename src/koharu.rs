use std::fmt;
use std::path::Path;

use anyhow::Context;
use rmcp::model::{CallToolRequestParams, ClientConfig, JsonObject, ProtocolVersion};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{RoleClient, ServiceExt};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::ImageFormat;

pub const ALL_STAGES: &[&str] = &["detect", "recognize", "inpaint", "translate"];

pub fn stages_from(stage: &str) -> &'static [&'static str] {
    match stage.trim().to_ascii_lowercase().as_str() {
        "detect" => ALL_STAGES,
        "recognize" => &ALL_STAGES[1..],
        "inpaint" => &ALL_STAGES[2..],
        "translate" => &ALL_STAGES[3..],
        _ => ALL_STAGES,
    }
}

#[derive(Debug)]
pub struct KoharuUnavailableError(pub String);

impl fmt::Display for KoharuUnavailableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KoharuUnavailableError {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PageDetail {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub layers: Vec<LayerNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LayerNode {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub translation: Option<TranslationInfo>,
    #[serde(default)]
    pub children: Vec<LayerNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TranslationInfo {
    #[serde(default)]
    pub language: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProjectInfo {
    pub id: String,
    pub pages: Vec<PageInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PageInfo {
    pub id: String,
    pub texts: usize,
    pub translated: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageFailure {
    pub page: String,
    pub stage: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Done,
    Failed { reason: String },
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    Running {
        page_failures: Vec<PageFailure>,
    },
    Ended {
        outcome: RunOutcome,
        page_failures: Vec<PageFailure>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    pub outcome: RunOutcome,
    pub page_failures: Vec<PageFailure>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireEvent {
    Queued,
    Started,
    Finished,
    Failed {
        page: String,
        stage: String,
        reason: String,
    },
    Ended {
        outcome: WireOutcome,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireOutcome {
    Done,
    Failed { reason: String },
    Stopped,
}

const OUTDATED_KOHARU_PROJECT_FOLDER_MSG: &str =
    "Koharu đang chạy chưa hỗ trợ tạo project theo thư mục, hãy build và mở lại bản Koharu mới";

fn is_unsupported_project_folder_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unknown field")
        || lower.contains("additional properties")
        || lower.contains("additionalproperties")
        || lower.contains("unknown tool")
        || lower.contains("tool not found")
        || lower.contains("no such tool")
        || lower.contains("method not found")
        || lower.contains("invalid_params")
        || lower.contains("invalid params")
        || (lower.contains("folder")
            && (lower.contains("unexpected")
                || lower.contains("unrecognized")
                || lower.contains("unsupported")
                || lower.contains("schema")))
}

fn normalize_abs_path(path: &Path) -> anyhow::Result<String> {
    let abs = std::path::absolute(path).with_context(|| {
        format!(
            "không đổi được đường dẫn sang tuyệt đối: {}",
            path.display()
        )
    })?;
    let raw = abs
        .to_str()
        .with_context(|| format!("đường dẫn không phải UTF-8 hợp lệ: {}", abs.display()))?;

    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };

    Ok(stripped)
}

fn parse_run_id(text: &str) -> anyhow::Result<u64> {
    let trimmed = text.trim();
    if let Ok(id) = trimmed.parse::<u64>() {
        return Ok(id);
    }
    if let Ok(unquoted) = serde_json::from_str::<String>(trimmed)
        && let Ok(id) = unquoted.trim().parse::<u64>()
    {
        return Ok(id);
    }
    anyhow::bail!("không đọc được ID run từ Koharu: {trimmed}")
}

pub struct Koharu {
    client: RunningService<RoleClient, ClientConfig>,
}

impl Koharu {
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let transport = StreamableHttpClientTransport::from_uri(url.to_owned());
        let client = ClientConfig::default()
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .serve(transport)
            .await
            .map_err(|err| {
                KoharuUnavailableError(format!(
                    "Không kết nối được Koharu MCP tại {url} (kiểm tra app Koharu đang mở và bật MCP): {err}"
                ))
            })?;
        Ok(Self { client })
    }

    async fn call_text(&self, name: &str, args: Value) -> anyhow::Result<String> {
        let arguments: JsonObject = match args {
            Value::Object(map) => map,
            _ => JsonObject::new(),
        };
        let result = self
            .client
            .call_tool(CallToolRequestParams::new(name.to_owned()).with_arguments(arguments))
            .await
            .map_err(|err| {
                KoharuUnavailableError(format!(
                    "không gọi được tool MCP `{name}` của Koharu (có thể Koharu đã tắt): {err}"
                ))
            })?;

        let text = result
            .content
            .iter()
            .filter_map(|block| block.as_text().map(|t| t.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n");

        if result.is_error == Some(true) {
            if text.to_ascii_lowercase().contains("no project is open") {
                return Err(KoharuUnavailableError(format!(
                    "Koharu chưa mở project nào (hãy mở một project .khr trong app Koharu). Chi tiết: {text}"
                ))
                .into());
            }
            anyhow::bail!("{text}");
        }

        Ok(text)
    }

    async fn call_project_tool(&self, tool: &str, name: &str, folder: &Path) -> anyhow::Result<()> {
        let abs = normalize_abs_path(folder)?;
        match self
            .call_text(tool, json!({ "name": name, "folder": abs }))
            .await
        {
            Ok(_) => Ok(()),
            Err(err) => {
                let msg = err.to_string();
                if is_unsupported_project_folder_error(&msg) {
                    anyhow::bail!("{OUTDATED_KOHARU_PROJECT_FOLDER_MSG}: {msg}");
                }
                Err(err)
            }
        }
    }

    pub async fn create_project(&self, name: &str, folder: &Path) -> anyhow::Result<()> {
        self.call_project_tool("create_project", name, folder).await
    }

    pub async fn open_project(&self, name: &str, folder: &Path) -> anyhow::Result<()> {
        self.call_project_tool("open_project", name, folder).await
    }

    pub async fn get_project(&self) -> anyhow::Result<ProjectInfo> {
        let text = self.call_text("get_project", json!({})).await?;
        serde_json::from_str(&text).context("không đọc được phản hồi get_project từ Koharu")
    }

    pub async fn get_page(&self, page_id: &str) -> anyhow::Result<PageDetail> {
        let text = self
            .call_text("get_page", json!({ "page": page_id }))
            .await?;
        serde_json::from_str(&text).context("không đọc được phản hồi get_page từ Koharu")
    }

    pub async fn import(&self, path: &Path) -> anyhow::Result<()> {
        let abs = normalize_abs_path(path)?;
        self.call_text("import", json!({ "paths": [abs] })).await?;
        Ok(())
    }

    pub async fn run(&self, pages: &[String], stages: &[&str]) -> anyhow::Result<u64> {
        let text = self
            .call_text(
                "run",
                json!({
                    "target": { "pages": pages },
                    "stages": stages
                }),
            )
            .await?;
        parse_run_id(&text)
    }

    pub async fn wait(&self, run_id: u64) -> anyhow::Result<RunStatus> {
        let text = self.call_text("wait", json!({ "run": run_id })).await?;
        let events: Vec<WireEvent> =
            serde_json::from_str(&text).context("không đọc được phản hồi wait từ Koharu")?;

        let mut page_failures = Vec::new();
        let mut ended_outcome = None;

        for event in events {
            match event {
                WireEvent::Queued | WireEvent::Started | WireEvent::Finished => {}
                WireEvent::Failed {
                    page,
                    stage,
                    reason,
                } => page_failures.push(PageFailure {
                    page,
                    stage,
                    reason,
                }),
                WireEvent::Ended { outcome } => {
                    ended_outcome = Some(match outcome {
                        WireOutcome::Done => RunOutcome::Done,
                        WireOutcome::Failed { reason } => RunOutcome::Failed { reason },
                        WireOutcome::Stopped => RunOutcome::Stopped,
                    });
                }
            }
        }

        match ended_outcome {
            Some(outcome) => Ok(RunStatus::Ended {
                outcome,
                page_failures,
            }),
            None => Ok(RunStatus::Running { page_failures }),
        }
    }

    pub async fn run_to_end(&self, pages: &[String], stages: &[&str]) -> anyhow::Result<RunReport> {
        let run_id = self.run(pages, stages).await?;
        loop {
            match self.wait(run_id).await? {
                RunStatus::Running { .. } => continue,
                RunStatus::Ended {
                    outcome,
                    page_failures,
                } => {
                    return Ok(RunReport {
                        outcome,
                        page_failures,
                    });
                }
            }
        }
    }

    pub async fn unload(&self) -> anyhow::Result<()> {
        self.call_text("unload", json!({})).await?;
        Ok(())
    }

    pub async fn export(
        &self,
        dest: &Path,
        pages: &[String],
        format: ImageFormat,
    ) -> anyhow::Result<Vec<String>> {
        let abs = normalize_abs_path(dest)?;
        let format_json = match format {
            ImageFormat::Jpeg { quality } => {
                json!({ "images": { "jpeg": { "quality": quality } } })
            }
            ImageFormat::Png => json!({ "images": "png" }),
        };
        let text = self
            .call_text(
                "export",
                json!({
                    "destination": abs,
                    "pages": pages,
                    "format": format_json
                }),
            )
            .await?;
        serde_json::from_str(&text).context("không đọc được danh sách file export từ Koharu")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, VecDeque};
    use std::net::Ipv4Addr;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    };
    use rmcp::service::RequestContext;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };
    use rmcp::{ErrorData, RoleServer, ServerHandler};
    use serde_json::{Value, json};
    use tokio::task::JoinHandle;

    use super::*;

    type CallLog = Vec<(String, Value)>;

    #[derive(Clone, Default)]
    struct MockState {
        calls: CallLog,
        project_response: Option<CallToolResult>,
        page_response: Option<CallToolResult>,
        import_response: Option<CallToolResult>,
        run_response: Option<CallToolResult>,
        wait_responses: VecDeque<CallToolResult>,
        export_response: Option<CallToolResult>,
        create_project_response: Option<CallToolResult>,
        open_project_response: Option<CallToolResult>,
    }

    #[derive(Clone)]
    struct MockHandler {
        state: Arc<Mutex<MockState>>,
    }

    impl ServerHandler for MockHandler {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
                .with_server_info(Implementation::new("mock-koharu", "0.1.0"))
        }

        async fn list_tools(
            &self,
            _: Option<PaginatedRequestParams>,
            _: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            Ok(ListToolsResult::default())
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            _: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            let name = request.name.to_string();
            let args = Value::Object(request.arguments.unwrap_or_default());
            let mut state = self.state.lock().expect("lock mock state");
            state.calls.push((name.clone(), args));

            let result = match name.as_str() {
                "get_project" => state.project_response.clone().unwrap_or_else(|| {
                    CallToolResult::success(vec![ContentBlock::text(
                        json!({
                            "id": "proj-1",
                            "version": 1,
                            "pages": [{"id": "p1", "texts": 3, "translated": 2}]
                        })
                        .to_string(),
                    )])
                }),
                "get_page" => state.page_response.clone().unwrap_or_else(|| {
                    CallToolResult::success(vec![ContentBlock::text(
                        json!({
                            "name": "001",
                            "layers": [
                                {
                                    "kind": "balloon",
                                    "children": [
                                        {
                                            "kind": "block",
                                            "translation": { "language": "vi-VN" }
                                        },
                                        {
                                            "kind": "block",
                                            "translation": null
                                        }
                                    ]
                                }
                            ]
                        })
                        .to_string(),
                    )])
                }),
                "import" => state
                    .import_response
                    .clone()
                    .unwrap_or_else(|| CallToolResult::success(vec![ContentBlock::text("{}")])),
                "run" => state
                    .run_response
                    .clone()
                    .unwrap_or_else(|| CallToolResult::success(vec![ContentBlock::text("42")])),
                "wait" => state.wait_responses.pop_front().unwrap_or_else(|| {
                    CallToolResult::success(vec![ContentBlock::text(
                        json!([{"kind": "ended", "run": 42, "outcome": {"kind": "done"}}])
                            .to_string(),
                    )])
                }),
                "export" => state.export_response.clone().unwrap_or_else(|| {
                    CallToolResult::success(vec![ContentBlock::text(
                        json!(["001.jpg"]).to_string(),
                    )])
                }),
                "create_project" => state.create_project_response.clone().unwrap_or_else(|| {
                    CallToolResult::success(vec![ContentBlock::text("\"demo\"")])
                }),
                "open_project" => state.open_project_response.clone().unwrap_or_else(|| {
                    CallToolResult::success(vec![ContentBlock::text("\"demo\"")])
                }),
                other => CallToolResult::error(vec![ContentBlock::text(format!(
                    "unknown tool: {other}"
                ))]),
            };

            Ok(result.into())
        }
    }

    struct MockServer {
        url: String,
        state: Arc<Mutex<MockState>>,
        task: JoinHandle<()>,
    }

    impl MockServer {
        async fn start(state: MockState) -> Self {
            let state = Arc::new(Mutex::new(state));
            let handler = MockHandler {
                state: Arc::clone(&state),
            };
            let service = StreamableHttpService::new(
                move || Ok(handler.clone()),
                Arc::new(LocalSessionManager::default()),
                StreamableHttpServerConfig::default(),
            );
            let router = axum::Router::new().nest_service("/mcp", service);
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind port 0");
            let addr = listener.local_addr().expect("local addr");
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            Self {
                url: format!("http://{addr}/mcp"),
                state,
                task,
            }
        }

        fn calls(&self) -> CallLog {
            self.state.lock().expect("lock mock state").calls.clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[tokio::test]
    async fn waits_across_two_polls_and_collects_page_failures() {
        let state = MockState {
            wait_responses: VecDeque::from([
                CallToolResult::success(vec![ContentBlock::text(
                    json!([
                        {"kind": "queued", "run": 42, "steps": 8},
                        {"kind": "started", "run": 42, "page": "p1", "stage": "detect"},
                        {"kind": "failed", "run": 42, "page": "p2", "stage": "translate", "reason": "bad response"}
                    ])
                    .to_string(),
                )]),
                CallToolResult::success(vec![ContentBlock::text(
                    json!([
                        {"kind": "queued", "run": 42, "steps": 8},
                        {"kind": "started", "run": 42, "page": "p1", "stage": "detect"},
                        {"kind": "failed", "run": 42, "page": "p2", "stage": "translate", "reason": "bad response"},
                        {"kind": "finished", "run": 42, "page": "p1", "stage": "translate"},
                        {"kind": "ended", "run": 42, "outcome": {"kind": "done"}}
                    ])
                    .to_string(),
                )]),
            ]),
            ..Default::default()
        };
        let server = MockServer::start(state).await;
        let client = Koharu::connect(&server.url).await.expect("connect");

        let report = client
            .run_to_end(&["p1".to_owned(), "p2".to_owned()], ALL_STAGES)
            .await
            .expect("run_to_end");

        assert_eq!(report.outcome, RunOutcome::Done);
        assert_eq!(
            report.page_failures,
            vec![PageFailure {
                page: "p2".to_owned(),
                stage: "translate".to_owned(),
                reason: "bad response".to_owned(),
            }]
        );

        let calls = server.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0, "run");
        assert_eq!(
            calls[0].1,
            json!({
                "target": {"pages": ["p1", "p2"]},
                "stages": ["detect", "recognize", "inpaint", "translate"]
            })
        );
        assert_eq!(calls[1].0, "wait");
        assert_eq!(calls[1].1, json!({"run": 42}));
        assert_eq!(calls[2].0, "wait");
        assert_eq!(calls[2].1, json!({"run": 42}));
    }

    #[tokio::test]
    async fn run_failed_and_stopped_outcomes_preserve_reason() {
        let failed_state = MockState {
            wait_responses: VecDeque::from([CallToolResult::success(vec![ContentBlock::text(
                json!([
                    {
                        "kind": "ended",
                        "run": 42,
                        "outcome": {
                            "kind": "failed",
                            "page": "p1",
                            "stage": "inpaint",
                            "reason": "CUDA out of memory"
                        }
                    }
                ])
                .to_string(),
            )])]),
            ..Default::default()
        };
        let failed_server = MockServer::start(failed_state).await;
        let failed_client = Koharu::connect(&failed_server.url).await.expect("connect");
        let report = failed_client
            .run_to_end(&["p1".to_owned()], ALL_STAGES)
            .await
            .expect("failed outcome should still return RunReport");
        assert_eq!(
            report.outcome,
            RunOutcome::Failed {
                reason: "CUDA out of memory".to_owned()
            }
        );

        let stopped_state = MockState {
            wait_responses: VecDeque::from([CallToolResult::success(vec![ContentBlock::text(
                json!([{"kind": "ended", "run": 42, "outcome": {"kind": "stopped"}}]).to_string(),
            )])]),
            ..Default::default()
        };
        let stopped_server = MockServer::start(stopped_state).await;
        let stopped_client = Koharu::connect(&stopped_server.url).await.expect("connect");
        let report = stopped_client
            .run_to_end(&["p1".to_owned()], ALL_STAGES)
            .await
            .expect("stopped outcome should still return RunReport");
        assert_eq!(report.outcome, RunOutcome::Stopped);
    }

    #[tokio::test]
    async fn get_project_import_and_export_send_expected_json_and_strip_verbatim_prefix() {
        let server = MockServer::start(MockState::default()).await;
        let client = Koharu::connect(&server.url).await.expect("connect");

        let project = client.get_project().await.expect("get_project");
        assert_eq!(
            project,
            ProjectInfo {
                id: "proj-1".to_owned(),
                pages: vec![PageInfo {
                    id: "p1".to_owned(),
                    texts: 3,
                    translated: 2,
                }],
            }
        );

        client
            .import(Path::new("relative-in"))
            .await
            .expect("import relative path");
        let written_jpeg = client
            .export(
                Path::new("relative-out"),
                &["p1".to_owned()],
                ImageFormat::Jpeg { quality: 90 },
            )
            .await
            .expect("export jpeg");
        assert_eq!(written_jpeg, vec!["001.jpg".to_owned()]);

        let written_png = client
            .export(
                Path::new(r"\\?\D:\some\out"),
                &["p1".to_owned()],
                ImageFormat::Png,
            )
            .await
            .expect("export png");
        assert_eq!(written_png, vec!["001.jpg".to_owned()]);

        let calls = server.calls();
        assert_eq!(calls[0], ("get_project".to_owned(), json!({})));

        assert_eq!(calls[1].0, "import");
        let import_path = calls[1].1["paths"][0].as_str().expect("import path string");
        assert!(Path::new(import_path).is_absolute());
        assert!(!import_path.starts_with(r"\\?\"));

        assert_eq!(calls[2].0, "export");
        let export_dest = calls[2].1["destination"]
            .as_str()
            .expect("export destination string");
        assert!(Path::new(export_dest).is_absolute());
        assert!(!export_dest.starts_with(r"\\?\"));
        assert_eq!(calls[2].1["pages"], json!(["p1"]));
        assert_eq!(
            calls[2].1["format"],
            json!({"images": {"jpeg": {"quality": 90}}})
        );

        assert_eq!(calls[3].0, "export");
        assert_eq!(calls[3].1["destination"], json!(r"D:\some\out"));
        assert_eq!(calls[3].1["format"], json!({"images": "png"}));
    }

    #[tokio::test]
    async fn no_project_open_error_keeps_original_message_and_adds_vietnamese_hint() {
        let state = MockState {
            project_response: Some(CallToolResult::error(vec![ContentBlock::text(
                "no project is open",
            )])),
            ..Default::default()
        };
        let server = MockServer::start(state).await;
        let client = Koharu::connect(&server.url).await.expect("connect");

        let err = client
            .get_project()
            .await
            .expect_err("should fail when no project is open");
        let msg = err.to_string();
        assert!(msg.contains("no project is open"), "got: {msg}");
        assert!(msg.contains("chưa mở project"), "got: {msg}");
    }

    #[tokio::test]
    async fn connect_to_closed_server_returns_vietnamese_guidance() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        drop(listener);

        let url = format!("http://{addr}/mcp");
        let err = match Koharu::connect(&url).await {
            Ok(_) => panic!("connect to closed server should fail"),
            Err(err) => err,
        };
        let msg = err.to_string();
        assert!(msg.contains("Không kết nối được"), "got: {msg}");
    }

    #[tokio::test]
    async fn get_page_parses_nested_blocks_and_translation_languages() {
        let server = MockServer::start(MockState::default()).await;
        let client = Koharu::connect(&server.url).await.expect("connect");

        let detail = client.get_page("p1").await.expect("get_page");
        assert_eq!(detail.name.as_deref(), Some("001"));
        assert_eq!(detail.layers.len(), 1);
        assert_eq!(detail.layers[0].children.len(), 2);
        assert_eq!(
            detail.layers[0].children[0]
                .translation
                .as_ref()
                .and_then(|t| t.language.as_deref()),
            Some("vi-VN")
        );
        assert!(detail.layers[0].children[1].translation.is_none());

        let calls = server.calls();
        assert_eq!(calls[0], ("get_page".to_owned(), json!({"page": "p1"})));
    }

    #[tokio::test]
    async fn run_sends_custom_stages() {
        let server = MockServer::start(MockState::default()).await;
        let client = Koharu::connect(&server.url).await.expect("connect");

        let report = client
            .run_to_end(&["p1".to_owned()], &["inpaint", "translate"])
            .await
            .expect("run_to_end with custom stages");
        assert_eq!(report.outcome, RunOutcome::Done);

        let calls = server.calls();
        assert_eq!(calls[0].0, "run");
        assert_eq!(
            calls[0].1,
            json!({
                "target": {"pages": ["p1"]},
                "stages": ["inpaint", "translate"]
            })
        );
    }

    #[tokio::test]
    async fn create_and_open_project_send_expected_json_and_strip_verbatim_prefix() {
        let server = MockServer::start(MockState::default()).await;
        let client = Koharu::connect(&server.url).await.expect("connect");

        client
            .create_project("tap-01", Path::new(r"\\?\D:\truyen\tap-01"))
            .await
            .expect("create_project");
        client
            .open_project("tap-02", Path::new("relative-folder"))
            .await
            .expect("open_project");

        let calls = server.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            (
                "create_project".to_owned(),
                json!({ "name": "tap-01", "folder": r"D:\truyen\tap-01" })
            )
        );
        assert_eq!(calls[1].0, "open_project");
        assert_eq!(calls[1].1["name"], json!("tap-02"));
        let open_folder = calls[1].1["folder"]
            .as_str()
            .expect("open_project folder string");
        assert!(Path::new(open_folder).is_absolute());
        assert!(!open_folder.starts_with(r"\\?\"));
    }

    #[tokio::test]
    async fn create_and_open_project_add_vietnamese_hint_on_schema_or_missing_tool_error() {
        let hint = "Koharu đang chạy chưa hỗ trợ tạo project theo thư mục, hãy build và mở lại bản Koharu mới";
        let state = MockState {
            create_project_response: Some(CallToolResult::error(vec![ContentBlock::text(
                "unknown field `folder`, expected `name`",
            )])),
            open_project_response: Some(CallToolResult::error(vec![ContentBlock::text(
                "unknown tool: open_project",
            )])),
            ..Default::default()
        };
        let server = MockServer::start(state).await;
        let client = Koharu::connect(&server.url).await.expect("connect");

        let create_err = client
            .create_project("tap-01", Path::new(r"D:\truyen\tap-01"))
            .await
            .expect_err("schema error should fail");
        let create_msg = create_err.to_string();
        assert!(create_msg.contains(hint), "got: {create_msg}");
        assert!(
            create_msg.contains("unknown field `folder`"),
            "got: {create_msg}"
        );

        let open_err = client
            .open_project("tap-02", Path::new(r"D:\truyen\tap-02"))
            .await
            .expect_err("missing tool should fail");
        let open_msg = open_err.to_string();
        assert!(open_msg.contains(hint), "got: {open_msg}");
        assert!(
            open_msg.contains("unknown tool: open_project"),
            "got: {open_msg}"
        );
    }

    #[tokio::test]
    async fn create_and_open_project_do_not_add_hint_on_other_errors() {
        let hint = "Koharu đang chạy chưa hỗ trợ tạo project theo thư mục";
        let state = MockState {
            create_project_response: Some(CallToolResult::error(vec![ContentBlock::text(
                r"a project at D:\truyen\tap-01.khr already exists",
            )])),
            open_project_response: Some(CallToolResult::error(vec![ContentBlock::text(
                r"failed to open D:\truyen\tap-02.khr",
            )])),
            ..Default::default()
        };
        let server = MockServer::start(state).await;
        let client = Koharu::connect(&server.url).await.expect("connect");

        let create_err = client
            .create_project("tap-01", Path::new(r"D:\truyen\tap-01"))
            .await
            .expect_err("already exists should fail");
        let create_msg = create_err.to_string();
        assert!(create_msg.contains("already exists"), "got: {create_msg}");
        assert!(!create_msg.contains(hint), "unexpected hint: {create_msg}");

        let open_err = client
            .open_project("tap-02", Path::new(r"D:\truyen\tap-02"))
            .await
            .expect_err("failed to open should fail");
        let open_msg = open_err.to_string();
        assert!(open_msg.contains("failed to open"), "got: {open_msg}");
        assert!(!open_msg.contains(hint), "unexpected hint: {open_msg}");
    }

    #[tokio::test]
    #[ignore]
    async fn live_koharu() {
        let in_dir = PathBuf::from(
            std::env::var("KOHARU_TEST_IN").expect("KOHARU_TEST_IN env var must be set"),
        );
        let out_dir = PathBuf::from(
            std::env::var("KOHARU_TEST_OUT").expect("KOHARU_TEST_OUT env var must be set"),
        );
        let url =
            std::env::var("KOHARU_URL").unwrap_or_else(|_| "http://127.0.0.1:7878/mcp".to_owned());

        let expected_stems: BTreeSet<String> = std::fs::read_dir(&in_dir)
            .expect("read KOHARU_TEST_IN")
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let ext = path.extension()?.to_str()?.to_ascii_lowercase();
                if matches!(
                    ext.as_str(),
                    "png" | "jpg" | "jpeg" | "webp" | "avif" | "jxl"
                ) && path.is_file()
                {
                    Some(path.file_stem()?.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .collect();
        assert!(
            !expected_stems.is_empty(),
            "KOHARU_TEST_IN has no supported image files"
        );

        let client = Koharu::connect(&url).await.expect("connect to live Koharu");
        let before = client.get_project().await.expect("get_project before");
        let before_ids: BTreeSet<String> = before.pages.iter().map(|p| p.id.clone()).collect();

        client.import(&in_dir).await.expect("import input folder");

        let after = client.get_project().await.expect("get_project after");
        let new_pages: Vec<String> = after
            .pages
            .into_iter()
            .filter(|p| !before_ids.contains(&p.id))
            .map(|p| p.id)
            .collect();

        println!("project_id: {}", after.id);
        println!("page_ids: {new_pages:?}");

        assert!(!new_pages.is_empty(), "import added no pages");

        let report = client
            .run_to_end(&new_pages, ALL_STAGES)
            .await
            .expect("run_to_end on imported pages");
        assert_eq!(report.outcome, RunOutcome::Done, "report: {report:?}");
        assert!(
            report.page_failures.is_empty(),
            "unexpected page failures: {:?}",
            report.page_failures
        );

        let written = client
            .export(&out_dir, &new_pages, ImageFormat::Jpeg { quality: 90 })
            .await
            .expect("export translated pages");
        assert_eq!(written.len(), expected_stems.len());

        let actual_stems: BTreeSet<String> = written
            .iter()
            .filter_map(|name| {
                Path::new(name)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            })
            .collect();
        assert_eq!(actual_stems, expected_stems);
    }
}

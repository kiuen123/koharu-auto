use std::io::IsTerminal;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use koharu_auto::{auth, config, koharu, mangadex, picker, pipeline, progress, state};

/// Tự động tải, dịch và quản lý truyện MangaDex phối hợp với Koharu qua MCP.
#[derive(Debug, Parser)]
#[command(name = "koharu-auto")]
struct Cli {
    /// Đường dẫn tới file cấu hình config.toml.
    #[arg(long, global = true, default_value = "config.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
enum Command {
    /// Đăng nhập tài khoản MangaDex và lưu thông tin vào Windows Credential Manager.
    Login {
        /// Chỉ gia hạn token đã lưu và báo phiên còn dùng được hay không.
        #[arg(long)]
        check: bool,
    },
    /// Quét MangaDex để liệt kê các tập còn thiếu bản tiếng Việt (không ghi file).
    Scan {
        /// Link hoặc UUID truyện trên MangaDex.
        link: String,
    },
    /// Tìm truyện trên MangaDex (hoặc nhận link/UUID) và chọn tập để dịch.
    Search {
        /// Tên truyện (nhiều từ không cần dấu ngoặc kép), link hoặc UUID MangaDex.
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
    },
    /// Tải, import, dịch qua Koharu và lưu bản tiếng Việt vào thư mục truyện.
    Translate {
        /// Link hoặc UUID truyện trên MangaDex.
        link: String,
        /// Chỉ xử lý các tập cụ thể (có thể truyền lặp lại nhiều lần).
        #[arg(long = "chapter")]
        chapters: Vec<String>,
        /// Giới hạn số tập tối đa sẽ xử lý trong lần chạy này.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Giải phóng VRAM bằng cách unload toàn bộ model mà pipeline Koharu đang nạp.
    Unload,
    /// Xem tiến độ, trạng thái lỗi và cấu hình bật/tắt đăng truyện.
    Status,
    /// Export lại các trang đã chỉnh sửa trong Koharu và đánh dấu tập đã duyệt.
    Approve {
        /// Link hoặc UUID truyện trên MangaDex.
        link: String,
        /// Số tập cần duyệt (nhận cả dạng 23 và 023).
        #[arg(long)]
        chapter: String,
    },
    /// Kiểm tra điều kiện đăng (--dry-run) hoặc đăng tập đã duyệt lên MangaDex.
    Upload {
        /// Link hoặc UUID truyện trên MangaDex.
        link: String,
        /// Số tập cần kiểm tra hoặc đăng (nhận cả dạng 23 và 023).
        #[arg(long)]
        chapter: String,
        /// Chỉ kiểm tra state và ảnh trên máy, không gọi mạng.
        #[arg(long)]
        dry_run: bool,
    },
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Login { check } => {
            let auth = auth::Auth::new(auth::WindowsKeyringStore)?;
            if check {
                let _ = auth.access_token().await?;
                println!("Phiên đăng nhập còn dùng được.");
            } else {
                let creds = auth::prompt_credentials()?;
                let username = auth.login(&creds).await?;
                println!("Đã đăng nhập tài khoản: {username}");
            }
            Ok(())
        }
        Command::Scan { link } => {
            let manga_id = mangadex::parse_manga_id(&link)?;
            let client = mangadex::MangaDex::new(mangadex::DEFAULT_BASE_URL)?;
            let title = client.manga_title(&manga_id).await?;
            let chapters = client.feed(&manga_id).await?;
            let report = mangadex::find_missing(&chapters);

            println!("Truyện: {title} ({manga_id})");
            println!("Tập thiếu bản vi ({}):", report.missing.len());
            for ch in &report.missing {
                let num = ch.chapter.as_deref().unwrap_or("oneshot");
                let groups = if ch.groups.is_empty() {
                    "(không rõ nhóm)".to_owned()
                } else {
                    ch.groups.join(", ")
                };
                println!("  - Tập {num} | {} trang | Nhóm: {groups}", ch.pages);
            }
            println!("Tập bỏ qua ({}):", report.skipped.len());
            for (ch, reason) in &report.skipped {
                let num = ch.chapter.as_deref().unwrap_or("oneshot");
                println!("  - Tập {num} | Lý do: {reason:?}");
            }
            Ok(())
        }
        Command::Search { query } => {
            let query_str = query.join(" ");
            let config = config::Config::load(&cli.config)?;
            let (state_path, _) = pipeline::state_paths(&cli.config);
            let state = state::State::load(&state_path)?;
            let md = mangadex::MangaDex::new(mangadex::DEFAULT_BASE_URL)?;
            let is_tty = std::io::stdin().is_terminal();
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            let mut stdout = std::io::stdout();
            match picker::run_search(&query_str, &md, &state, is_tty, &mut reader, &mut stdout)
                .await?
            {
                picker::PickOutcome::ListedOnly | picker::PickOutcome::Cancelled => Ok(()),
                picker::PickOutcome::Selected { manga_id, chapters } => {
                    let koharu_url = config.koharu_url.clone();
                    let opts = pipeline::TranslateOptions {
                        chapters,
                        limit: None,
                    };
                    let progress = progress::TerminalProgress;
                    let cancel = progress::CancelFlag::new();
                    pipeline::translate(
                        &config,
                        &cli.config,
                        &manga_id,
                        &opts,
                        &md,
                        || {
                            let url = koharu_url.clone();
                            async move { koharu::Koharu::connect(&url).await }
                        },
                        &progress,
                        &cancel,
                    )
                    .await?;
                    Ok(())
                }
            }
        }
        Command::Translate {
            link,
            chapters,
            limit,
        } => {
            let config = config::Config::load(&cli.config)?;
            let md = mangadex::MangaDex::new(mangadex::DEFAULT_BASE_URL)?;
            let koharu_url = config.koharu_url.clone();
            let opts = pipeline::TranslateOptions { chapters, limit };
            let progress = progress::TerminalProgress;
            let cancel = progress::CancelFlag::new();
            pipeline::translate(
                &config,
                &cli.config,
                &link,
                &opts,
                &md,
                || {
                    let url = koharu_url.clone();
                    async move { koharu::Koharu::connect(&url).await }
                },
                &progress,
                &cancel,
            )
            .await?;
            Ok(())
        }
        Command::Unload => {
            let config = config::Config::load(&cli.config)?;
            let client = koharu::Koharu::connect(&config.koharu_url).await?;
            client.unload().await?;
            println!("Đã yêu cầu Koharu unload toàn bộ model khi GPU hoàn tất tác vụ hiện tại.");
            Ok(())
        }
        Command::Status => {
            let config = config::Config::load(&cli.config)?;
            let output = pipeline::format_status(&cli.config, config.upload.enabled)?;
            print!("{output}");
            Ok(())
        }
        Command::Approve { link, chapter } => {
            let config = config::Config::load(&cli.config)?;
            let koharu_url = config.koharu_url.clone();
            let progress = progress::TerminalProgress;
            pipeline::approve(
                &config,
                &cli.config,
                &link,
                &chapter,
                || {
                    let url = koharu_url.clone();
                    async move { koharu::Koharu::connect(&url).await }
                },
                &progress,
            )
            .await?;
            Ok(())
        }
        Command::Upload {
            link,
            chapter,
            dry_run,
        } => {
            let config = config::Config::load(&cli.config)?;
            if dry_run {
                let report = pipeline::upload_dry_run(&config, &cli.config, &link, &chapter)?;
                print!("{}", report.output);
                if !report.passed {
                    anyhow::bail!("Dry-run phát hiện điều kiện chưa đạt.");
                }
                Ok(())
            } else {
                pipeline::check_upload_enabled(&config)
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(cli).await {
        eprintln!("Lỗi: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_config_and_all_subcommands() {
        let scan_cli =
            Cli::try_parse_from(["koharu-auto", "scan", "https://mangadex.org/title/abc"])
                .expect("parse scan");
        assert_eq!(scan_cli.config, PathBuf::from("config.toml"));
        assert_eq!(
            scan_cli.command,
            Command::Scan {
                link: "https://mangadex.org/title/abc".to_owned()
            }
        );

        let login_cli = Cli::try_parse_from(["koharu-auto", "login"]).expect("parse login");
        assert_eq!(login_cli.command, Command::Login { check: false });

        let login_check_cli =
            Cli::try_parse_from(["koharu-auto", "login", "--check"]).expect("parse login --check");
        assert_eq!(login_check_cli.command, Command::Login { check: true });

        // Login must not accept secrets via CLI flags.
        assert!(Cli::try_parse_from(["koharu-auto", "login", "--password", "secret"]).is_err());

        let status_cli = Cli::try_parse_from(["koharu-auto", "status"]).expect("parse status");
        assert_eq!(status_cli.config, PathBuf::from("config.toml"));
        assert_eq!(status_cli.command, Command::Status);

        let approve_cli = Cli::try_parse_from([
            "koharu-auto",
            "approve",
            "https://mangadex.org/title/abc",
            "--chapter",
            "023",
        ])
        .expect("parse approve");
        assert_eq!(
            approve_cli.command,
            Command::Approve {
                link: "https://mangadex.org/title/abc".to_owned(),
                chapter: "023".to_owned(),
            }
        );

        let tr_cli = Cli::try_parse_from([
            "koharu-auto",
            "translate",
            "https://mangadex.org/title/abc",
            "--chapter",
            "23",
            "--chapter",
            "24",
            "--limit",
            "2",
        ])
        .expect("parse translate");
        assert_eq!(
            tr_cli.command,
            Command::Translate {
                link: "https://mangadex.org/title/abc".to_owned(),
                chapters: vec!["23".to_owned(), "24".to_owned()],
                limit: Some(2),
            }
        );

        let upload_cli = Cli::try_parse_from([
            "koharu-auto",
            "upload",
            "https://mangadex.org/title/abc",
            "--chapter",
            "23",
            "--dry-run",
        ])
        .expect("parse upload");
        assert_eq!(
            upload_cli.command,
            Command::Upload {
                link: "https://mangadex.org/title/abc".to_owned(),
                chapter: "23".to_owned(),
                dry_run: true,
            }
        );
    }

    #[test]
    fn help_contains_vietnamese_descriptions_for_all_commands() {
        use clap::CommandFactory;
        let mut cmd = Cli::command();
        let help = cmd.render_help().to_string();
        for keyword in [
            "Đăng nhập",
            "Quét MangaDex",
            "Tìm truyện",
            "Tải, import, dịch",
            "Xem tiến độ",
            "Export lại",
            "Kiểm tra điều kiện đăng",
            "config.toml",
        ] {
            assert!(
                help.contains(keyword),
                "missing `{keyword}` in --help:\n{help}"
            );
        }
    }

    #[test]
    fn parses_custom_config_flag() {
        let cli = Cli::try_parse_from(["koharu-auto", "--config", "custom.toml", "status"])
            .expect("parse custom config");
        assert_eq!(cli.config, PathBuf::from("custom.toml"));
        assert_eq!(cli.command, Command::Status);

        let cli_after = Cli::try_parse_from([
            "koharu-auto",
            "scan",
            "https://mangadex.org/title/abc",
            "--config",
            "other.toml",
        ])
        .expect("parse global config after subcommand");
        assert_eq!(cli_after.config, PathBuf::from("other.toml"));
        assert_eq!(
            cli_after.command,
            Command::Scan {
                link: "https://mangadex.org/title/abc".to_owned()
            }
        );
    }

    #[test]
    fn approve_requires_chapter_flag() {
        assert!(
            Cli::try_parse_from(["koharu-auto", "approve", "https://mangadex.org/title/abc"])
                .is_err()
        );
    }

    #[test]
    fn parses_multi_word_search_query_without_quotes() {
        let cli = Cli::try_parse_from(["koharu-auto", "search", "nichiyoubi", "no", "ichigo"])
            .expect("parse multi-word search");
        assert_eq!(
            cli.command,
            Command::Search {
                query: vec![
                    "nichiyoubi".to_owned(),
                    "no".to_owned(),
                    "ichigo".to_owned(),
                ],
            }
        );
    }
}

<p align="center">
  <img src="Icon.png" alt="Koharu Auto" width="160">
</p>

# Koharu Auto

Ứng dụng Windows viết bằng Rust, phối hợp với [Koharu](https://github.com/koharu-rs/koharu) qua MCP để dịch truyện trên MangaDex từ tiếng Anh sang tiếng Việt.

Koharu Auto tìm các tập có bản tiếng Anh nhưng chưa có bản tiếng Việt, tải ảnh về máy, điều khiển Koharu dịch rồi lưu lại theo từng tập. Phần nhận diện chữ, OCR, xóa chữ và dịch do Koharu thực hiện.

## Tính năng

- Tìm truyện theo tên, link hoặc UUID MangaDex và chọn tập cần dịch.
- Lưu tiến độ sau mỗi bước, chạy tiếp được khi bị ngắt giữa chừng.
- Xem bản gốc và bản dịch cạnh nhau trong giao diện.
- Duyệt tập: export lại các trang bạn đã sửa trong Koharu.
- Unload model của Koharu để giải phóng VRAM.
- Có cả giao diện cửa sổ và dòng lệnh.

> [!NOTE]
> Chưa đăng được truyện lên MangaDex. Lệnh `upload` hiện chỉ dùng được với `--dry-run` để kiểm tra điều kiện đăng.

## Yêu cầu

- Windows, có font Segoe UI (có sẵn trong Windows).
- [Rust](https://rustup.rs) bản ổn định, hỗ trợ edition 2024.
- Koharu đang chạy, MCP ở `http://127.0.0.1:7878/mcp`.

Trước khi dịch, trong Koharu:

1. Tạo và mở một project dùng riêng cho việc dịch tự động.
2. Đặt ngôn ngữ đích là tiếng Việt.
3. Chọn model OCR và model dịch.

Koharu Auto không làm thay được các bước này.

## Cài đặt

```powershell
git clone https://github.com/kiuen123/koharu-auto.git
cd koharu-auto
cargo build --release
```

File chạy nằm trong `target\release\`:

- `koharu-auto-gui.exe`: giao diện cửa sổ
- `koharu-auto.exe`: dòng lệnh

## Sử dụng

### Giao diện

```powershell
cargo run --release --bin koharu-auto-gui
```

Nếu app không tự tìm thấy dự án, hãy chọn thư mục chứa `config.toml`.

### Dòng lệnh

Chạy từ thư mục chứa `config.toml`, hoặc chỉ đường dẫn bằng `--config`. `<link>` là link hoặc UUID truyện trên MangaDex.

| Lệnh | Công dụng |
| --- | --- |
| `koharu-auto search <tên truyện>` | Tìm truyện, chọn tập rồi dịch |
| `koharu-auto scan <link>` | Liệt kê tập còn thiếu bản tiếng Việt, không ghi file |
| `koharu-auto translate <link>` | Tải, dịch và lưu các tập còn thiếu |
| `koharu-auto translate <link> --chapter 23 --chapter 24` | Chỉ dịch các tập đã chọn |
| `koharu-auto translate <link> --limit 2` | Giới hạn số tập trong một lần chạy |
| `koharu-auto status` | Xem tiến độ và lỗi |
| `koharu-auto approve <link> --chapter 23` | Export lại bản đã sửa trong Koharu và đánh dấu đã duyệt |
| `koharu-auto upload <link> --chapter 23 --dry-run` | Kiểm tra điều kiện đăng, không gọi mạng |
| `koharu-auto unload` | Unload các model Koharu đang nạp |
| `koharu-auto login` | Đăng nhập MangaDex |
| `koharu-auto login --check` | Kiểm tra phiên đăng nhập |

Đọc và dịch truyện không cần đăng nhập MangaDex.

## Cấu hình

`config.toml`:

| Khóa | Mặc định | Ý nghĩa |
| --- | --- | --- |
| `library_dir` | `truyen` | Thư mục lưu truyện, tính từ vị trí `config.toml` |
| `koharu_url` | `http://127.0.0.1:7878/mcp` | Địa chỉ MCP của Koharu |
| `image_format` | JPEG, `quality = 90` | `type` là `jpeg` hoặc `png`; `quality` từ 1 đến 100, chỉ dùng cho JPEG |
| `upload.enabled` | `false` | Dành cho phần đăng truyện, chưa hoạt động |
| `upload.group_ids` | `[]` | UUID nhóm dịch, tối đa 10 |

Truyện được lưu theo cấu trúc:

```text
truyen\
  Tên truyện\
    en\001\   bản gốc
    vi\001\   bản dịch
```

## Dữ liệu và bảo mật

- Đăng nhập dùng Personal Client của MangaDex. Client ID, client secret và refresh token nằm trong Windows Credential Manager, không ghi vào file dự án. Mật khẩu không được lưu.
- Truyện đã tải (`truyen/`) và tiến độ (`state.json`) đã có trong `.gitignore`. Nếu đổi `library_dir` sang thư mục khác trong dự án, hãy thêm thư mục đó vào `.gitignore`.

## Phát triển

```powershell
cargo test
```

## Lưu ý bản quyền

Truyện và bản dịch thuộc về tác giả, nhà xuất bản và nhóm dịch tương ứng. Hãy tuân thủ [quy định của MangaDex](https://mangadex.org/rules) và chỉ chia sẻ bản dịch khi bạn có quyền. Đây là dự án độc lập, không thuộc MangaDex hay Koharu.

## Giấy phép

Mã nguồn phát hành theo [giấy phép MIT](LICENSE).

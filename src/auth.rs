use std::fmt;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use anyhow::Context;
use reqwest::StatusCode;
use serde::Deserialize;
use tokio::sync::Mutex;
use zeroize::Zeroize;

pub const DEFAULT_TOKEN_URL: &str =
    "https://auth.mangadex.org/realms/mangadex/protocol/openid-connect/token";
pub const DEFAULT_API_BASE_URL: &str = "https://api.mangadex.org";
pub const KEYRING_SERVICE: &str = "koharu-auto";
pub const MAX_SECRET_BYTES: usize = 2560;

pub const KEY_CLIENT_ID: &str = "client_id";
pub const KEY_CLIENT_SECRET: &str = "client_secret";
pub const KEY_REFRESH_TOKEN: &str = "refresh_token";

const REFRESH_MARGIN: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const USER_AGENT: &str = concat!("koharu-auto/", env!("CARGO_PKG_VERSION"));

pub struct Credentials {
    pub username: String,
    pub password: String,
    pub client_id: String,
    pub client_secret: String,
}

impl Credentials {
    fn zeroize_secrets(&mut self) {
        self.password.zeroize();
        self.client_secret.zeroize();
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        self.zeroize_secrets();
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct StoredSecrets {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
}

impl fmt::Debug for StoredSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSecrets")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .finish()
    }
}

pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>>;
    fn set(&self, key: &str, value: &[u8]) -> anyhow::Result<()>;
    fn delete(&self, key: &str) -> anyhow::Result<()>;
}

pub struct WindowsKeyringStore;

impl SecretStore for WindowsKeyringStore {
    fn get(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, key)
            .map_err(|err| anyhow::anyhow!("không mở được mục `{key}` trong keyring: {err}"))?;
        match entry.get_secret() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "không đọc được mục `{key}` từ keyring: {err}"
            )),
        }
    }

    fn set(&self, key: &str, value: &[u8]) -> anyhow::Result<()> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, key)
            .map_err(|err| anyhow::anyhow!("không mở được mục `{key}` trong keyring: {err}"))?;
        entry
            .set_secret(value)
            .map_err(|err| anyhow::anyhow!("không lưu được mục `{key}` vào keyring: {err}"))
    }

    fn delete(&self, key: &str) -> anyhow::Result<()> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, key)
            .map_err(|err| anyhow::anyhow!("không mở được mục `{key}` trong keyring: {err}"))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(anyhow::anyhow!(
                "không xóa được mục `{key}` khỏi keyring: {err}"
            )),
        }
    }
}

fn validate_secret_len(key: &str, value: &str) -> anyhow::Result<()> {
    let len = value.len();
    if len > MAX_SECRET_BYTES {
        anyhow::bail!(
            "Giá trị `{key}` dài {len} byte, vượt quá giới hạn {MAX_SECRET_BYTES} byte của Windows Credential Manager."
        );
    }
    Ok(())
}

fn save_secrets(store: &dyn SecretStore, secrets: &StoredSecrets) -> anyhow::Result<()> {
    let entries = [
        (KEY_CLIENT_ID, secrets.client_id.as_str()),
        (KEY_CLIENT_SECRET, secrets.client_secret.as_str()),
        (KEY_REFRESH_TOKEN, secrets.refresh_token.as_str()),
    ];

    for (key, value) in entries {
        validate_secret_len(key, value)?;
    }

    let mut previous = Vec::with_capacity(entries.len());
    for (key, _) in entries {
        previous.push((key, store.get(key)?));
    }

    let mut written: Vec<(&str, &Option<Vec<u8>>)> = Vec::with_capacity(entries.len());
    for ((key, value), (_, old_value)) in entries.iter().zip(previous.iter()) {
        if let Err(err) = store.set(key, value.as_bytes()) {
            for (rollback_key, old_bytes) in written.into_iter().rev() {
                match old_bytes {
                    Some(bytes) => {
                        let _ = store.set(rollback_key, bytes);
                    }
                    None => {
                        let _ = store.delete(rollback_key);
                    }
                }
            }
            return Err(err).with_context(|| {
                format!("không lưu được mục `{key}`; đã hoàn tác các mục đã ghi trước đó")
            });
        }
        written.push((key, old_value));
    }

    Ok(())
}

fn load_secret_utf8(store: &dyn SecretStore, key: &str) -> anyhow::Result<String> {
    let Some(bytes) = store.get(key)? else {
        anyhow::bail!("Chưa có mục `{key}` đã lưu. Hãy chạy `koharu-auto login`.");
    };
    String::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("Mục `{key}` trong kho bí mật không phải UTF-8 hợp lệ."))
}

fn load_secrets(store: &dyn SecretStore) -> anyhow::Result<StoredSecrets> {
    Ok(StoredSecrets {
        client_id: load_secret_utf8(store, KEY_CLIENT_ID)?,
        client_secret: load_secret_utf8(store, KEY_CLIENT_SECRET)?,
        refresh_token: load_secret_utf8(store, KEY_REFRESH_TOKEN)?,
    })
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: u64,
}

impl fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

#[derive(Deserialize)]
struct OAuthErrorBody {
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct UserMeResponse {
    data: UserMeData,
}

#[derive(Deserialize)]
struct UserMeData {
    attributes: UserMeAttributes,
}

#[derive(Deserialize)]
struct UserMeAttributes {
    username: String,
}

fn format_oauth_error(body: &[u8]) -> Option<String> {
    let parsed: OAuthErrorBody = serde_json::from_slice(body).ok()?;
    let mut parts = Vec::new();
    if let Some(code) = parsed.error.filter(|s| !s.trim().is_empty()) {
        parts.push(format!("error={code}"));
    }
    if let Some(desc) = parsed.error_description.filter(|s| !s.trim().is_empty()) {
        parts.push(format!("error_description={desc}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

impl fmt::Debug for CachedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedToken")
            .field("access_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

pub struct Auth<S: SecretStore> {
    client: reqwest::Client,
    token_url: String,
    api_base_url: String,
    store: S,
    cache: Mutex<Option<CachedToken>>,
}

impl<S: SecretStore> Auth<S> {
    pub fn new(store: S) -> anyhow::Result<Self> {
        Self::with_endpoints(store, DEFAULT_TOKEN_URL, DEFAULT_API_BASE_URL)
    }

    pub fn with_endpoints(
        store: S,
        token_url: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("không khởi tạo được HTTP client cho đăng nhập MangaDex")?;

        Ok(Self {
            client,
            token_url: token_url.into(),
            api_base_url: api_base_url.into().trim_end_matches('/').to_owned(),
            store,
            cache: Mutex::new(None),
        })
    }

    async fn fetch_username(&self, access_token: &str) -> anyhow::Result<String> {
        let url = format!("{}/user/me", self.api_base_url);
        let response = self
            .client
            .get(&url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "không gọi được /user/me để kiểm tra token: {}",
                    err.without_url()
                )
            })?;

        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("Kiểm tra tài khoản qua /user/me thất bại (mã {status}).");
        }

        let body = response.bytes().await.map_err(|err| {
            anyhow::anyhow!("lỗi khi đọc phản hồi /user/me: {}", err.without_url())
        })?;
        let parsed: UserMeResponse = serde_json::from_slice(&body)
            .map_err(|_| anyhow::anyhow!("Phản hồi /user/me không đúng định dạng mong đợi."))?;
        Ok(parsed.data.attributes.username)
    }

    pub async fn login(&self, creds: &Credentials) -> anyhow::Result<String> {
        let form = [
            ("grant_type", "password"),
            ("username", creds.username.as_str()),
            ("password", creds.password.as_str()),
            ("client_id", creds.client_id.as_str()),
            ("client_secret", creds.client_secret.as_str()),
        ];

        let response = self
            .client
            .post(&self.token_url)
            .form(&form)
            .send()
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "không kết nối được máy chủ đăng nhập MangaDex: {}",
                    err.without_url()
                )
            })?;

        let status = response.status();
        let body = response.bytes().await.map_err(|err| {
            anyhow::anyhow!(
                "lỗi mạng khi đọc phản hồi đăng nhập MangaDex: {}",
                err.without_url()
            )
        })?;

        if !status.is_success() {
            let detail = format_oauth_error(&body)
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            anyhow::bail!(
                "Đăng nhập bị từ chối ({status}){detail}. Gợi ý: Personal Client có thể đang chờ duyệt hoặc thông tin đăng nhập chưa đúng."
            );
        }

        let token: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| anyhow::anyhow!("Phản hồi token từ máy chủ đăng nhập không hợp lệ."))?;
        let refresh_token = token
            .refresh_token
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Máy chủ đăng nhập không trả về refresh_token."))?;

        let username = self.fetch_username(&token.access_token).await?;

        let secrets = StoredSecrets {
            client_id: creds.client_id.clone(),
            client_secret: creds.client_secret.clone(),
            refresh_token,
        };
        save_secrets(&self.store, &secrets)?;

        let mut cache = self.cache.lock().await;
        *cache = Some(CachedToken {
            access_token: token.access_token,
            expires_at: Instant::now() + Duration::from_secs(token.expires_in),
        });

        Ok(username)
    }

    pub async fn access_token(&self) -> anyhow::Result<String> {
        let mut cache = self.cache.lock().await;
        if let Some(cached) = cache.as_ref()
            && cached.expires_at > Instant::now() + REFRESH_MARGIN
        {
            return Ok(cached.access_token.clone());
        }

        let secrets = load_secrets(&self.store)?;
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", secrets.refresh_token.as_str()),
            ("client_id", secrets.client_id.as_str()),
            ("client_secret", secrets.client_secret.as_str()),
        ];

        let response = self
            .client
            .post(&self.token_url)
            .form(&form)
            .send()
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "lỗi mạng khi gia hạn token MangaDex (thông tin đã lưu vẫn được giữ nguyên): {}",
                    err.without_url()
                )
            })?;

        let status = response.status();
        let body = response.bytes().await.map_err(|err| {
            anyhow::anyhow!(
                "lỗi mạng khi đọc phản hồi gia hạn token (thông tin đã lưu vẫn được giữ nguyên): {}",
                err.without_url()
            )
        })?;

        if status.is_server_error() {
            anyhow::bail!(
                "Máy chủ đăng nhập đang lỗi ({status}) khi gia hạn token; thông tin đã lưu vẫn được giữ nguyên."
            );
        }

        if status == StatusCode::BAD_REQUEST
            || status == StatusCode::UNAUTHORIZED
            || status == StatusCode::FORBIDDEN
        {
            let detail = format_oauth_error(&body)
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            anyhow::bail!(
                "Refresh token bị từ chối ({status}){detail}. Hãy chạy lại `koharu-auto login`."
            );
        }

        if !status.is_success() {
            anyhow::bail!("Gia hạn token thất bại (mã {status}).");
        }

        let token: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| anyhow::anyhow!("Phản hồi gia hạn token không hợp lệ."))?;

        if let Some(new_refresh) = token.refresh_token.filter(|t| !t.is_empty())
            && new_refresh != secrets.refresh_token
        {
            let updated = StoredSecrets {
                client_id: secrets.client_id,
                client_secret: secrets.client_secret,
                refresh_token: new_refresh,
            };
            save_secrets(&self.store, &updated)?;
        }

        let access_token = token.access_token;
        *cache = Some(CachedToken {
            access_token: access_token.clone(),
            expires_at: Instant::now() + Duration::from_secs(token.expires_in),
        });

        Ok(access_token)
    }
}

fn prompt_field<F>(label: &str, trim: bool, mut read: F) -> anyhow::Result<String>
where
    F: FnMut(&str) -> anyhow::Result<String>,
{
    loop {
        let raw = read(label)?;
        let value = if trim { raw.trim().to_owned() } else { raw };
        if !value.is_empty() {
            return Ok(value);
        }
        eprintln!("{label} không được để trống, vui lòng nhập lại.");
    }
}

fn read_visible_line(label: &str) -> anyhow::Result<String> {
    print!("{label}: ");
    io::stdout()
        .flush()
        .context("không xuất được dấu nhắc nhập liệu")?;
    let mut buf = String::new();
    let n = io::stdin()
        .read_line(&mut buf)
        .context("không đọc được dữ liệu từ bàn phím")?;
    if n == 0 {
        anyhow::bail!("Đã kết thúc luồng nhập (EOF) khi chờ {label}.");
    }
    while buf.ends_with(['\n', '\r']) {
        buf.pop();
    }
    Ok(buf)
}

fn read_hidden_line_with<W, F>(out: &mut W, label: &str, read: F) -> anyhow::Result<String>
where
    W: Write,
    F: FnOnce() -> io::Result<String>,
{
    write!(out, "{label}: ").context("không xuất được dấu nhắc nhập liệu")?;
    out.flush().context("không xuất được dấu nhắc nhập liệu")?;
    read().with_context(|| format!("không đọc được {label} ở chế độ ẩn"))
}

fn read_hidden_line(label: &str) -> anyhow::Result<String> {
    let mut stdout = io::stdout();
    read_hidden_line_with(&mut stdout, label, rpassword::read_password)
}

pub fn prompt_credentials() -> anyhow::Result<Credentials> {
    let username = prompt_field("Tên đăng nhập", true, read_visible_line)?;
    let password = prompt_field("Mật khẩu", false, read_hidden_line)?;
    let client_id = prompt_field("Client ID", true, read_visible_line)?;
    let client_secret = prompt_field("Client secret", true, read_hidden_line)?;
    Ok(Credentials {
        username,
        password,
        client_id,
        client_secret,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex as StdMutex};

    use serde_json::json;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const TOKEN_PATH: &str = "/realms/mangadex/protocol/openid-connect/token";

    #[derive(Clone, Default)]
    struct MemoryStore {
        data: Arc<StdMutex<BTreeMap<String, Vec<u8>>>>,
        fail_on_set_key: Arc<StdMutex<Option<String>>>,
    }

    impl MemoryStore {
        fn snapshot(&self) -> BTreeMap<String, String> {
            self.data
                .lock()
                .expect("lock store")
                .iter()
                .map(|(k, v)| (k.clone(), String::from_utf8(v.clone()).expect("utf8")))
                .collect()
        }

        fn seed(&self, client_id: &str, client_secret: &str, refresh_token: &str) {
            let mut map = self.data.lock().expect("lock store");
            map.insert(KEY_CLIENT_ID.to_owned(), client_id.as_bytes().to_vec());
            map.insert(
                KEY_CLIENT_SECRET.to_owned(),
                client_secret.as_bytes().to_vec(),
            );
            map.insert(
                KEY_REFRESH_TOKEN.to_owned(),
                refresh_token.as_bytes().to_vec(),
            );
        }

        fn set_fail_on_key(&self, key: Option<&str>) {
            *self.fail_on_set_key.lock().expect("lock fail") = key.map(str::to_owned);
        }
    }

    impl SecretStore for MemoryStore {
        fn get(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self.data.lock().expect("lock store").get(key).cloned())
        }

        fn set(&self, key: &str, value: &[u8]) -> anyhow::Result<()> {
            if self
                .fail_on_set_key
                .lock()
                .expect("lock fail")
                .as_deref()
                .is_some_and(|k| k == key)
            {
                anyhow::bail!("simulated keyring write failure on {key}");
            }
            self.data
                .lock()
                .expect("lock store")
                .insert(key.to_owned(), value.to_vec());
            Ok(())
        }

        fn delete(&self, key: &str) -> anyhow::Result<()> {
            self.data.lock().expect("lock store").remove(key);
            Ok(())
        }
    }

    fn sample_creds() -> Credentials {
        Credentials {
            username: "reader_user".to_owned(),
            password: "super-secret-password".to_owned(),
            client_id: "personal-client-id".to_owned(),
            client_secret: "super-secret-client".to_owned(),
        }
    }

    fn token_url(server: &MockServer) -> String {
        format!("{}{TOKEN_PATH}", server.uri())
    }

    #[test]
    fn debug_redacts_secrets() {
        let creds = sample_creds();
        let debug = format!("{creds:?}");
        assert!(!debug.contains(&creds.password));
        assert!(!debug.contains(&creds.client_secret));
        assert!(debug.contains("[REDACTED]"));

        let stored = StoredSecrets {
            client_id: "cid".to_owned(),
            client_secret: "csec".to_owned(),
            refresh_token: "rtok".to_owned(),
        };
        let sdebug = format!("{stored:?}");
        assert!(!sdebug.contains("csec"));
        assert!(!sdebug.contains("rtok"));
        assert!(sdebug.contains("[REDACTED]"));
    }

    #[test]
    fn credentials_zeroize_secrets_wipes_password_and_client_secret_in_place() {
        let mut creds = sample_creds();
        let pw_ptr = creds.password.as_ptr();
        let pw_len = creds.password.len();
        let cs_ptr = creds.client_secret.as_ptr();
        let cs_len = creds.client_secret.len();

        creds.zeroize_secrets();

        assert!(creds.password.is_empty());
        assert!(creds.client_secret.is_empty());
        assert!(creds.password.capacity() >= pw_len);
        assert!(creds.client_secret.capacity() >= cs_len);
        // SAFETY: String::zeroize clears length and wipes bytes without deallocating.
        unsafe {
            let pw_bytes = std::slice::from_raw_parts(pw_ptr, pw_len);
            let cs_bytes = std::slice::from_raw_parts(cs_ptr, cs_len);
            assert!(
                pw_bytes.iter().all(|&b| b == 0),
                "password buffer not zeroized"
            );
            assert!(
                cs_bytes.iter().all(|&b| b == 0),
                "client_secret buffer not zeroized"
            );
        }
    }

    #[tokio::test]
    async fn login_success_verifies_user_me_stores_three_entries_without_password() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .and(body_string_contains("grant_type=password"))
            .and(body_string_contains("username=reader_user"))
            .and(body_string_contains("password=super-secret-password"))
            .and(body_string_contains("client_id=personal-client-id"))
            .and(body_string_contains("client_secret=super-secret-client"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "acc-1",
                "refresh_token": "ref-1",
                "expires_in": 900
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/user/me"))
            .and(header("authorization", "Bearer acc-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "result": "ok",
                "data": { "attributes": { "username": "ReaderVN" } }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let store = MemoryStore::default();
        let auth =
            Auth::with_endpoints(store.clone(), token_url(&server), server.uri()).expect("auth");

        let username = auth.login(&sample_creds()).await.expect("login");
        assert_eq!(username, "ReaderVN");

        let saved = store.snapshot();
        assert_eq!(saved.len(), 3);
        assert_eq!(
            saved.get(KEY_CLIENT_ID).map(String::as_str),
            Some("personal-client-id")
        );
        assert_eq!(
            saved.get(KEY_CLIENT_SECRET).map(String::as_str),
            Some("super-secret-client")
        );
        assert_eq!(
            saved.get(KEY_REFRESH_TOKEN).map(String::as_str),
            Some("ref-1")
        );
        assert!(!saved.values().any(|v| v.contains("super-secret-password")));

        // Cached token returned without network call.
        assert_eq!(auth.access_token().await.expect("cached token"), "acc-1");
    }

    #[tokio::test]
    async fn login_rejected_reports_error_description_pending_hint_redacts_secrets_and_stores_nothing()
     {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Invalid user credentials"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let store = MemoryStore::default();
        let creds = sample_creds();
        let auth =
            Auth::with_endpoints(store.clone(), token_url(&server), server.uri()).expect("auth");

        let err = auth.login(&creds).await.expect_err("should fail");
        let msg = err.to_string();
        assert!(msg.contains("invalid_grant"), "got: {msg}");
        assert!(msg.contains("Invalid user credentials"), "got: {msg}");
        assert!(msg.contains("chờ duyệt"), "got: {msg}");
        assert!(!msg.contains(&creds.password), "leaked password: {msg}");
        assert!(
            !msg.contains(&creds.client_secret),
            "leaked client_secret: {msg}"
        );
        assert!(store.snapshot().is_empty());
    }

    #[tokio::test]
    async fn login_user_me_failure_stores_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "acc-secret-tok",
                "refresh_token": "ref-secret-tok",
                "expires_in": 900
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/user/me"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let store = MemoryStore::default();
        let auth =
            Auth::with_endpoints(store.clone(), token_url(&server), server.uri()).expect("auth");

        let err = auth.login(&sample_creds()).await.expect_err("must fail");
        let msg = err.to_string();
        assert!(!msg.contains("acc-secret-tok"));
        assert!(!msg.contains("ref-secret-tok"));
        assert!(store.snapshot().is_empty());
    }

    #[tokio::test]
    async fn refresh_with_and_without_new_refresh_token() {
        let server = MockServer::start().await;
        let store = MemoryStore::default();
        store.seed("cid", "csec", "ref-old");

        // 1. Refresh returns a new refresh_token -> store updated.
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=ref-old"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "acc-new-1",
                "refresh_token": "ref-new",
                "expires_in": 30
            })))
            .expect(1)
            .mount(&server)
            .await;

        let auth =
            Auth::with_endpoints(store.clone(), token_url(&server), server.uri()).expect("auth");
        assert_eq!(auth.access_token().await.expect("refresh 1"), "acc-new-1");
        assert_eq!(
            store.snapshot().get(KEY_REFRESH_TOKEN).map(String::as_str),
            Some("ref-new")
        );

        // 2. Previous token had expires_in=30 (< 60s margin), so next call refreshes again;
        //    response omits refresh_token -> ref-new stays stored.
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .and(body_string_contains("refresh_token=ref-new"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "acc-new-2",
                "expires_in": 900
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert_eq!(auth.access_token().await.expect("refresh 2"), "acc-new-2");
        assert_eq!(
            store.snapshot().get(KEY_REFRESH_TOKEN).map(String::as_str),
            Some("ref-new")
        );
    }

    #[tokio::test]
    async fn refresh_rejected_asks_to_relogin_and_redacts_secrets() {
        let server = MockServer::start().await;
        let store = MemoryStore::default();
        store.seed("cid", "very-secret-client", "very-secret-refresh");

        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Token is not active"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let auth =
            Auth::with_endpoints(store.clone(), token_url(&server), server.uri()).expect("auth");
        let err = auth.access_token().await.expect_err("must fail");
        let msg = err.to_string();
        assert!(msg.contains("login"), "got: {msg}");
        assert!(!msg.contains("very-secret-client"));
        assert!(!msg.contains("very-secret-refresh"));
    }

    #[tokio::test]
    async fn refresh_network_error_preserves_stored_secrets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        let store = MemoryStore::default();
        store.seed("cid", "csec", "ref-keep");
        let auth = Auth::with_endpoints(
            store.clone(),
            format!("http://{addr}{TOKEN_PATH}"),
            format!("http://{addr}"),
        )
        .expect("auth");

        assert!(auth.access_token().await.is_err());
        assert_eq!(
            store.snapshot().get(KEY_REFRESH_TOKEN).map(String::as_str),
            Some("ref-keep")
        );
    }

    #[tokio::test]
    async fn save_rejects_oversized_secret_and_rolls_back_on_partial_failure() {
        let server = MockServer::start().await;
        let huge = "x".repeat(MAX_SECRET_BYTES + 1);
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "acc-1",
                "refresh_token": huge,
                "expires_in": 900
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/user/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "attributes": { "username": "u" } }
            })))
            .mount(&server)
            .await;

        let store = MemoryStore::default();
        store.seed("old-cid", "old-csec", "old-ref");
        let auth =
            Auth::with_endpoints(store.clone(), token_url(&server), server.uri()).expect("auth");
        let err = auth
            .login(&sample_creds())
            .await
            .expect_err("oversized must fail");
        assert!(err.to_string().contains("2560"), "got: {err}");
        assert_eq!(
            store.snapshot().get(KEY_CLIENT_ID).map(String::as_str),
            Some("old-cid")
        );

        // Simulate failure when writing refresh_token after client_id and client_secret were written.
        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "acc-2",
                "refresh_token": "new-ref",
                "expires_in": 900
            })))
            .mount(&server2)
            .await;
        Mock::given(method("GET"))
            .and(path("/user/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "attributes": { "username": "u" } }
            })))
            .mount(&server2)
            .await;

        let store2 = MemoryStore::default();
        store2.seed("old-cid", "old-csec", "old-ref");
        store2.set_fail_on_key(Some(KEY_REFRESH_TOKEN));
        let auth2 =
            Auth::with_endpoints(store2.clone(), token_url(&server2), server2.uri()).expect("auth");
        assert!(auth2.login(&sample_creds()).await.is_err());

        let after = store2.snapshot();
        assert_eq!(
            after.get(KEY_CLIENT_ID).map(String::as_str),
            Some("old-cid")
        );
        assert_eq!(
            after.get(KEY_CLIENT_SECRET).map(String::as_str),
            Some("old-csec")
        );
        assert_eq!(
            after.get(KEY_REFRESH_TOKEN).map(String::as_str),
            Some("old-ref")
        );
    }

    #[test]
    fn prompt_field_reprompts_on_empty_trims_when_requested_and_preserves_password() {
        let mut inputs = vec!["", "   ", "  user  "].into_iter();
        let user = prompt_field("Tên đăng nhập", true, |_| {
            Ok(inputs.next().unwrap_or("").to_owned())
        })
        .expect("prompt user");
        assert_eq!(user, "user");

        let mut pw_inputs = vec!["", "  pw with spaces  "].into_iter();
        let pw = prompt_field("Mật khẩu", false, |_| {
            Ok(pw_inputs.next().unwrap_or("").to_owned())
        })
        .expect("prompt pw");
        assert_eq!(pw, "  pw with spaces  ");
    }

    #[test]
    fn read_hidden_line_with_writes_utf8_label_and_flushes_before_reading() {
        use std::cell::RefCell;
        use std::rc::Rc;

        #[derive(Clone, Default)]
        struct TrackingWriter {
            buf: Rc<RefCell<Vec<u8>>>,
            flushed: Rc<RefCell<bool>>,
        }

        impl Write for TrackingWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.buf.borrow_mut().extend_from_slice(data);
                *self.flushed.borrow_mut() = false;
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                *self.flushed.borrow_mut() = true;
                Ok(())
            }
        }

        let mut writer = TrackingWriter::default();
        let buf_seen = Rc::clone(&writer.buf);
        let flushed_seen = Rc::clone(&writer.flushed);

        let value = read_hidden_line_with(&mut writer, "Mật khẩu", || {
            let printed =
                String::from_utf8(buf_seen.borrow().clone()).expect("stdout prompt must be utf8");
            assert_eq!(printed, "Mật khẩu: ");
            assert!(
                *flushed_seen.borrow(),
                "stdout must be flushed before reading"
            );
            Ok("s3cr3t".to_owned())
        })
        .expect("read hidden line");

        assert_eq!(value, "s3cr3t");
    }
}

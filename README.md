# fox-agent-accounts-tool

Công cụ đồng bộ phiên Claude giữa nhiều account, sao lưu / khôi phục phiên Antigravity, và lưu profile account Antigravity để theo dõi quota.

- `session-sync/`: app Rust (eframe) bản đầy đủ, binary/app bundle `fox-accounts-tool`. Build: `cd session-sync && cargo build --release`.
- `claude_session_sync.py`: script Python gọn, giao diện trình duyệt và dòng lệnh. Cách chạy ghi ở đầu file.

## Theo dõi quota account Antigravity

Phạm vi hiện tại chỉ là **lưu snapshot profile để đọc quota**. App không chuyển account, không ghi credential vào Antigravity/agy, và không đụng phiên đăng nhập đang chạy.

### GUI

Mở app rồi chọn tab **Accounts**:

1. Đăng nhập Antigravity/agy bằng account cần theo dõi.
2. Đặt tên profile rồi bấm **Lưu account hiện tại**.
3. Đổi account trong Antigravity/agy và lưu thêm profile khác nếu cần.
4. Bấm **Làm mới quota** để cập nhật quota cho tất cả profile, hoặc **Làm mới** trên từng profile.

Mỗi profile hiển thị email, tier, project, thời điểm cập nhật, quota Gemini 5h/weekly và Claude/GPT 5h/weekly. Profile trùng credential với account đang đăng nhập được đánh dấu “đang dùng”.

### CLI

```bash
cd session-sync
cargo build --release

# Lưu credential Antigravity/agy hiện tại thành profile
./target/release/fox-accounts-tool --accounts-save work

# Lưu từ một file credential cụ thể (hữu ích cho test/migration)
./target/release/fox-accounts-tool --accounts-save work --credential /path/to/antigravity-oauth-token

# Xem các profile
./target/release/fox-accounts-tool --accounts-list

# Làm mới quota rồi hiển thị kết quả
./target/release/fox-accounts-tool --accounts-refresh          # tất cả profile
./target/release/fox-accounts-tool --accounts-refresh work     # một profile
./target/release/fox-accounts-tool --accounts-list --refresh   # refresh tất cả rồi list

# Xem lịch sử quota đã ghi
./target/release/fox-accounts-tool --accounts-history work

# Đường dẫn store
./target/release/fox-accounts-tool --accounts-path
```

Các lệnh đọc đều có `--json`; các lệnh có thể nhận `--store <dir>` để dùng store riêng. `--accounts-save` không ghi đè một tên đang thuộc account khác trừ khi cố ý thêm `--force`.

### Store và bảo mật

Store mặc định: `~/.config/fox-agent-accounts-tool/antigravity` (hoặc `$FOX_ACCOUNTS_STORE`, `$XDG_CONFIG_HOME/fox-agent-accounts-tool/antigravity`).

- `meta.json`: metadata profile và quota cache mới nhất; không chứa token.
- `history/<profile>.jsonl`: lịch sử quota theo từng lần refresh; không chứa token.
- `profiles/<profile>.cred`: snapshot credential đầy đủ, mã hoá AES-256-GCM và giữ các trường chưa biết để dùng cho account management sau này.
- `encryption.key`: khoá local cho các snapshot credential.

Thư mục store là `0700`, file là `0600`. Khoá mã hoá nằm trong cùng store, nên cơ chế này tránh lưu token plaintext và hạn chế user khác trên máy; nó **không** phải khoá portable hay chống được attacker đã đọc được cả thư mục store.

Credential nguồn được đọc theo thứ tự:

1. OS keychain item service `gemini`, account `antigravity` (`security` trên macOS, `secret-tool` trên Linux); hỗ trợ envelope `go-keyring-base64:`.
2. `~/.gemini/antigravity-cli/antigravity-oauth-token`.
3. `~/.gemini/jetski-standalone-oauth-token`.
4. `~/.gemini/antigravity/antigravity-oauth-token`.
5. `~/.gemini/oauth_creds.json`.

### Refresh OAuth và endpoint quota

Khi access token còn hạn, app dùng trực tiếp token đó. Khi token hết hạn, app refresh bằng OAuth refresh grant rồi ghi lại credential snapshot đã mã hoá. OAuth client secret **không** được commit vào repo: app quét binary `agy` đã cài và chỉ khớp SHA-256 fingerprint của client Antigravity đã biết. Có thể override bằng môi trường:

- `FOX_AGY_CLIENT_ID`, `FOX_AGY_CLIENT_SECRET` cho `auth_method=consumer`.
- `FOX_AGY_GCP_CLIENT_ID`, `FOX_AGY_GCP_CLIENT_SECRET` cho `auth_method=gcp`.
- `FOX_AGY_BINARY` để chỉ đường dẫn binary `agy`.

Quota đọc qua Cloud Code internal API: `loadCodeAssist` để lấy project/tier, `retrieveUserQuotaSummary` để lấy nhóm quota. Endpoint mặc định là Daily; quota summary fallback Sandbox, còn loadCodeAssist có thêm fallback Prod khi lỗi tạm thời. Các biến môi trường chủ yếu cho test hoặc môi trường đặc biệt:

- `FOX_AGY_TOKEN_URL`
- `FOX_AGY_CLOUDCODE_BASE`
- `FOX_ANTIGRAVITY_PROJECT_ID`, `ANTIGRAVITY_PROJECT_ID`, hoặc `GEMINI_DEFAULT_PROJECT`

Token không được in ra stdout/stderr, không đưa vào metadata/history, và không truyền trên command line.

## Kiểm thử

```bash
cd session-sync
cargo test
cargo clippy --all-targets -- -D warnings
```

Test hiện có gồm roundtrip mã hoá profile, parse credential keychain/file, refresh OAuth + quota với mock HTTP server, và CLI end-to-end bằng credential fixture.

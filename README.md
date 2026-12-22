# File Tag Management System · 檔案標籤管理系統

[![CI](https://github.com/chococar-site/filetagsystem/actions/workflows/ci.yml/badge.svg)](https://github.com/chococar-site/filetagsystem/actions/workflows/ci.yml)
[![Security](https://github.com/chococar-site/filetagsystem/actions/workflows/security.yml/badge.svg)](https://github.com/chococar-site/filetagsystem/actions/workflows/security.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Status: beta](https://img.shields.io/badge/status-beta-blue.svg)](docs/design-v0.6.md)

A local-first file manager with a **structured, user-defined tagging system** — Alist-like browsing, plus multi-dimensional tags for fast search.
本地優先的檔案管理平台,核心是**使用者自訂的結構化標籤系統** —— 類 Alist 的瀏覽體驗,搭配多維度標籤快速搜尋。

**[繁體中文](#繁體中文) · [English](#english)**

> **Status / 狀態:** Milestones **M1–M8 implemented and tested** (scanner, database/migrations, storage + permissions, tag system + inheritance, search, auth/2FA, REST API, preview, web UI). **v0.6: the whole stack is Rust** (axum server + Leptos/WebAssembly UI). M9 (SMB/FTP/S3 providers) is reserved. / M1–M8 已實作並通過測試;**v0.6 起全面改為 Rust**(axum 後端 + Leptos/WebAssembly 前端);M9 多 Provider 為預留。

---

## 繁體中文

### 簡介

不同於一般檔案瀏覽器,本系統讓使用者**自訂欄位種類與欄位值**,對資料夾與檔案套用多維度標籤,並以標籤快速搜尋。採**混合儲存**:標籤與 metadata 持久化建索引,檔案列表進入資料夾才即時抓取 —— 既有搜尋速度,又不必為了顯示列表預掃整顆硬碟。

### 主要特色

- **完全自訂標籤**:欄位種類 + 無限層樹狀欄位值,系統不預設任何 schema。
- **路徑式繼承**:標籤只存直接套用的節點,子內容查詢時動態繼承(不寫死、不膨脹)。
- **強大搜尋**:模糊 / 嚴格模式(可逐欄位設定)、多條件 AND、別名、跨欄位找值、分面 drill-down、可選「含繼承」。
- **分類管理**:整棵標籤樹含使用次數、欄位說明、別名、移動、合併、刪除前影響預覽;列目錄直接顯示有效標籤。
- **多儲存來源抽象**:`local` 首發;`SMB` / `FTP` / `S3` 預留擴充。
- **多人 + 細粒度權限**:user / group 主體,6 種 action,「最具體優先 + deny 優先」逐 action 判定。
- **驗證**:帳號密碼、GitHub / Google OAuth、2FA(TOTP,含 QR code 設定)、備用碼;自助變更密碼。
- **管理介面**:使用者(建立、停用、重設密碼)、群組成員、權限規則(允許 / 拒絕,可指定到資料夾)、有效權限檢查、稽核紀錄。
- **線上預覽**:圖片、文字、影音(HTTP Range 串流)、PDF、zip 列目錄;其他格式(含 Office)提供下載。
- **GPU 影片轉檔**(選用):瀏覽器無法播放的影片(HEVC、AVI、WMV…)由伺服器的 GPU 即時轉檔播放,只開放給有「影片轉檔」權限的人;瀏覽器能播的影片不受影響。
- **跨平台**:Windows / Linux,單一 SQLite,易於自部署。

### 架構

```
Leptos 前端 (WASM) ──HTTP/REST──> Rust API Server ──唯一寫者──> SQLite
                                         │
                                 Storage Provider 抽象層 (Local / SMB / FTP / S3)
                                         ▲
                           掃描結果 (函式庫 / NDJSON) │ 由 Server 攝入
                                         └──  Rust Scanner(不碰 DB)
```

| 模組 | 技術 | 理由 |
|---|---|---|
| 掃描器 | Rust | 大量 I/O、效能敏感、邊界案例多 |
| API Server | Rust(axum + rusqlite) | 網路服務、並發;與掃描器同語言、單一執行檔 |
| Web UI | Rust(Leptos → WebAssembly) | 互動式瀏覽與標籤管理;與後端共用 API 型別 |
| 資料庫 | SQLite | 輕量、單檔、免伺服器(WAL) |

> 掃描器**不直接寫資料庫**,只產生記錄(函式庫呼叫或 CLI 輸出 NDJSON);**API Server 是 SQLite 的唯一寫者**,寫入路徑單一,避免鎖競爭。

### 專案結構

```
Cargo.toml Cargo workspace
scanner/   Rust 掃描器(函式庫 + filetag-scanner CLI,輸出 NDJSON)
shared/    前後端共用的 API 型別與純函式
server/    Rust API Server(SQLite 唯一寫者、權限、標籤、搜尋、預覽)
web/       Leptos 前端(Trunk 建置)
docs/      完整設計規格(design-v0.6.md)
.github/   CI/CD 與安全掃描工作流程
```

### 開發狀態 / 路線圖

| 里程碑 | 目標 |
|---|---|
| M1 | Rust 掃描器:config、本地掃描、NDJSON、增量掃描 |
| M2 | DB:Schema、WAL/PRAGMA、外鍵/串聯、加密 helper、`user_version` 遷移 |
| M3 | API Server + 路徑穿越防護 + 權限中介層骨架 |
| M4 | 標籤 CRUD:欄位種類/值、by-path 套用、路徑式繼承、別名 |
| M5 | 搜尋:模糊/嚴格、Materialized Path、記憶體快取、FTS5、多條件交集、分面 |
| M6 | 驗證與權限:JWT、OAuth、2FA、refresh 輪替、群組、稽核紀錄 |
| M7 | 前端:瀏覽、標籤管理、批次、治理、搜尋(v0.6 起為 Leptos) |
| M8 | 線上預覽:類型判定、Range 串流、各格式 viewer、縮圖、預覽安全 |
| M9 | 多 Provider:SMB / FTP / S3(憑證加密儲存)|

### 開始使用

```bash
# 需要:Rust stable、wasm32 target、Trunk
rustup target add wasm32-unknown-unknown
cargo install --locked trunk            # 或下載 trunk 的預編譯執行檔

# 1. 前端(Leptos)— 產生 web/dist
(cd web && trunk build --release)

# 2. API Server — 同時提供 web/dist
export APP_MASTER_KEY="$(head -c 32 /dev/urandom | base64)"   # 或固定值,妥善保管
export ADMIN_PASSWORD="change-me"                              # 首次啟動建立 admin
cargo run --release -p filetag-server                          # 監聽 0.0.0.0:8080

# 開發模式:另開終端執行 `cd web && trunk serve`(:5173,/api 轉發到 :8080)
```

首次啟動會建立 `admin` 帳號(密碼取自 `ADMIN_PASSWORD`,未設則隨機產生並只印在終端機)——**請立即更改**。
登入後在「瀏覽」頁新增儲存空間(伺服器上的資料夾)並掃描,再到「分類管理」建立欄位;頁面上有分類設計建議。
設定請複製 `.env.example` 為 `.env`(已被 git 忽略)並填入;**切勿提交真實密鑰**。生產環境請於 TLS 後方執行並設 `COOKIE_SECURE=true`。資料庫每天自動備份到 `<DATA_DIR>/backups`(保留 `BACKUP_KEEP` 份,預設 7);若要強制管理員使用兩步驟驗證,設 `REQUIRE_ADMIN_2FA=true`。
忘記管理員密碼、遺失兩步驟驗證或失去管理權限時,在伺服器上執行 `filetag-server recover-admin <帳號>`(Docker:`docker compose exec filetag /usr/local/bin/filetag-server recover-admin admin`)會重設密碼並恢復權限;一般使用者遺失兩步驟驗證則由管理員在「管理 → 使用者」重設。
獨立掃描器 CLI:`cargo run --release -p filetag-scanner -- scan --root <資料夾>` 會輸出 NDJSON。

### 用 Docker 部署

```bash
cp .env.example .env            # 設定 APP_MASTER_KEY,首次啟動再設 ADMIN_PASSWORD
# 編輯 docker-compose.yml:把 /path/to/your/library 換成你的檔案資料夾(以唯讀掛載)
docker compose up -d            # http://localhost:8080
```

登入後在「管理 → 儲存空間」新增根目錄 `/library`。映像以 `scratch` 為基底(全靜態 musl 執行檔,約 16 MB、壓縮後約 7.5 MB)、非 root 執行、不含 shell 與 libc;資料庫與縮圖在 `/data`,金鑰檔在 `/keys`(兩個獨立 volume)。推送 `v*` 標籤會自動發佈 Linux / Windows / macOS 執行檔與 `ghcr.io` 映像。

### 用 GPU 轉檔播放影片(選用)

瀏覽器播不了的影片可以由伺服器轉檔,需要 **ffmpeg(含 ffprobe)** 與 **GPU**(NVIDIA NVENC、Intel Quick Sync、AMD / Intel VA-API、AMD AMF、Apple VideoToolbox)。啟動時會自動偵測,紀錄裡會寫出選用的編碼器或不可用的原因:

```
video conversion: h264_nvenc
```

然後在「管理 → 權限」把**影片轉檔**授予使用者或群組(可以只限某個儲存空間或資料夾);系統管理員預設就有。沒有這項權限的人仍可播放瀏覽器支援的影片,其他的只能下載。

- 直接執行:安裝 ffmpeg 並放在 `PATH`(或設 `FFMPEG=/path/to/ffmpeg`)。
- Docker:預設映像不含 ffmpeg;以 `docker build --build-arg BASE=ffmpeg -t filetag:gpu .` 建置,並把 GPU 交給容器,寫法見 [docker-compose.yml](docker-compose.yml) 的註解。
- `TRANSCODE` 可指定編碼器、設 `off` 關閉,或設 `cpu` 改用處理器(很吃資源,不建議多人使用);`TRANSCODE_MAX` 是同時轉檔的影片數(預設 2)。

### 放在反向代理後面

設 `TRUST_PROXY=true` 與 `COOKIE_SECURE=true`,並讓代理附加用戶端 IP 與原始主機名稱。nginx 範例:

```nginx
location / {
    proxy_pass http://127.0.0.1:8080;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_buffering off;            # 影片串流
}
```

Caddy(`reverse_proxy 127.0.0.1:8080`)與 Traefik 的預設值即可使用。前面串了多層代理時,把 `TRUST_PROXY` 改成層數。

**抗量子加密(PQC)**:瀏覽器到伺服器的 HTTPS 由代理負責。只要代理支援 TLS 1.3 的 `X25519MLKEM768`,目前的主流瀏覽器就會自動使用:

- Caddy 2.10 以上:預設啟用。
- nginx:搭配 OpenSSL 3.5 以上時預設啟用(`nginx -V` 可看版本;Debian 13 起內建)。設定檔若有舊的 `ssl_ecdh_curve`,請刪掉或把 `X25519MLKEM768` 放在最前面,否則會蓋掉預設值。
- 確認方法:`openssl s_client -connect <網域>:443 -groups X25519MLKEM768 </dev/null | grep group`(需 OpenSSL 3.5 以上)。

### 安全

詳見 [SECURITY.md](SECURITY.md)。要點:

- 主金鑰 `APP_MASTER_KEY` **一律由環境變數注入**,不入庫、不入 repo;敏感欄位以 AES-256-GCM 加密。
- **抗量子**:儲存的資料與登入憑證只用 256 位元對稱金鑰;伺服器對外的 TLS 以 ML-KEM 混合金鑰交換(X25519MLKEM768)。
- 遺失主金鑰 = 2FA 與各儲存來源憑證需重新設定(這是正確的安全姿態)。
- 路徑穿越 / SSRF 防護、JWT 演算法鎖定、預覽內容沙箱化、登入限流與稽核紀錄,皆已納入設計。

### 文件

完整系統設計:**[docs/design-v0.6.md](docs/design-v0.6.md)**。

### 授權

[MIT](LICENSE)。

### 貢獻

歡迎 issue 與 PR。提交前請確認:通過 `.github/workflows` 的 CI 與安全掃描,且**未含任何密鑰、憑證或個資**。

---

## English

### Overview

Unlike a plain file browser, this system lets users **define their own field types and values**, apply multi-dimensional tags to folders and files, and search by tag. It uses a **hybrid storage** model: tags and metadata are persisted and indexed, while file listings are fetched live when you enter a folder — so search stays fast without pre-scanning the whole disk just to display listings.

### Key Features

- **Fully custom tags** — field types + unlimited-depth value trees; no built-in schema.
- **Path-based inheritance** — tags live only on the node they're applied to; descendants inherit dynamically at query time (no write amplification).
- **Powerful search** — fuzzy / strict modes (per field), multi-condition AND, aliases, cross-field value lookup, facet drill-down, optional "include inherited".
- **Classification management** — full value tree with usage counts, field descriptions, aliases, move, merge, delete previews; listings show effective tags inline.
- **Storage provider abstraction** — `local` first; `SMB` / `FTP` / `S3` reserved.
- **Multi-user, fine-grained permissions** — user/group principals, 6 actions, most-specific-wins + deny-wins per action.
- **Auth** — password, GitHub / Google OAuth, 2FA (TOTP with QR enrollment), backup codes; self-service password change.
- **Admin UI** — users (create, deactivate, reset password), group membership, allow/deny permission rules down to a folder, an effective-permission checker, and the audit log.
- **Online preview** — images, text, audio/video (HTTP Range streaming), PDF, zip listing; other formats (Office included) are offered for download.
- **GPU video conversion** (optional) — videos the browser cannot play (HEVC, AVI, WMV, …) are converted on the server's GPU while they are watched, only for people with the "影片轉檔" (video conversion) right; what the browser can play needs no such right.
- **Cross-platform** — Windows / Linux, single SQLite file, easy self-hosting.

### Architecture

```
Leptos UI (WASM) ──HTTP/REST──> Rust API Server ──sole writer──> SQLite
                                        │
                               Storage Provider layer (Local / SMB / FTP / S3)
                                        ▲
                       scan records (library / NDJSON) │ ingested by the server
                                        └──  Rust Scanner (never touches the DB)
```

| Module | Tech | Why |
|---|---|---|
| Scanner | Rust | Heavy I/O, perf-sensitive, many edge cases |
| API Server | Rust (axum + rusqlite) | Networking, concurrency; same language as the scanner, single binary |
| Web UI | Rust (Leptos → WebAssembly) | Interactive browsing & tag management; shares API types with the server |
| Database | SQLite | Lightweight, single-file, serverless (WAL) |

> The scanner **never writes to the database** — it only produces records (as a library call or NDJSON from its CLI); **the API server is the single SQLite writer**, keeping one write path and avoiding lock contention.

### Repository Layout

```
Cargo.toml Cargo workspace
scanner/   Rust scanner (library + filetag-scanner CLI emitting NDJSON)
shared/    API types and pure helpers shared by server and UI
server/    Rust API server (sole SQLite writer, permissions, tags, search, preview)
web/       Leptos frontend (built with Trunk)
docs/      Full design spec (design-v0.6.md)
.github/   CI/CD and security workflows
```

### Status / Roadmap

**M1–M8 are implemented and tested**: M1 scanner → M2 database/migrations → M3 API + storage + permission engine → M4 tags + inheritance → M5 search → M6 auth/2FA/permissions → M7 web frontend → M8 preview; v0.6 moved the server and UI to Rust. M9 (SMB/FTP/S3 providers) is reserved. Security and concurrency foundations (WAL, FK cascades, secrets, path-traversal, permission middleware) were front-loaded into M2–M3.

### Getting Started

```bash
# Needs: Rust stable, the wasm32 target, Trunk
rustup target add wasm32-unknown-unknown
cargo install --locked trunk            # or download a prebuilt trunk binary

# 1. Frontend (Leptos) → web/dist
(cd web && trunk build --release)

# 2. API server — also serves web/dist
export APP_MASTER_KEY="$(head -c 32 /dev/urandom | base64)"   # keep this safe
export ADMIN_PASSWORD="change-me"                              # creates admin on first run
cargo run --release -p filetag-server                          # listens on 0.0.0.0:8080

# Dev: in another terminal run `cd web && trunk serve` (:5173, proxies /api → :8080)
```

First run creates an `admin` user (password from `ADMIN_PASSWORD`, or random and printed to the terminal only) — **change it immediately**. After logging in, add a storage (a folder on the server) on the Browse page and scan it, then create fields under "分類管理" (classification) — the page includes modeling advice. Copy `.env.example` to `.env` (git-ignored) and fill it in; **never commit real secrets**, and run behind TLS in production with `COOKIE_SECURE=true`. The database is snapshotted daily to `<DATA_DIR>/backups` (keeping `BACKUP_KEEP`, default 7); set `REQUIRE_ADMIN_2FA=true` to make admin rights require two-step verification. Locked out (forgotten admin password, lost second factor, admin rights gone)? Run `filetag-server recover-admin <user>` on the server (Docker: `docker compose exec filetag /usr/local/bin/filetag-server recover-admin admin`); admins can reset another user's lost second factor under 管理 → 使用者 (Admin → Users). Standalone scanner CLI: `cargo run --release -p filetag-scanner -- scan --root <dir>` prints NDJSON.

### Deploy with Docker

```bash
cp .env.example .env            # set APP_MASTER_KEY (and ADMIN_PASSWORD for the first start)
# edit docker-compose.yml: replace /path/to/your/library with your files (mounted read-only)
docker compose up -d            # http://localhost:8080
```

After logging in, add a storage with root `/library` under 管理 → 儲存空間 (Admin → Storages). The image is built `FROM scratch` (fully static musl binaries, ~16 MB, ~7.5 MB compressed), runs as non-root and has no shell or libc; the database and thumbnails live in `/data`, keyfiles in `/keys` (separate volumes). Pushing a `v*` tag publishes Linux / Windows / macOS binaries and a `ghcr.io` image.

### Converting videos on the GPU (optional)

Videos that browsers cannot play can be converted by the server. That takes **ffmpeg (with ffprobe)** and a **GPU** (NVIDIA NVENC, Intel Quick Sync, AMD / Intel VA-API, AMD AMF or Apple VideoToolbox). The server tries them when it starts and logs the encoder it chose, or why there is none. Then grant **影片轉檔** (video conversion) to users or groups under 管理 → 權限 (Admin → Permissions), for one folder or for everything; system administrators have it anyway. Everybody else can still play what their browser supports, and download the rest.

- Running it directly: install ffmpeg and have it in `PATH` (or set `FFMPEG=/path/to/ffmpeg`).
- Docker: the default image has no ffmpeg. Build one with `docker build --build-arg BASE=ffmpeg -t filetag:gpu .` and hand the GPU to the container, as shown in the comments of [docker-compose.yml](docker-compose.yml).
- `TRANSCODE` picks an encoder, turns the feature off (`off`) or uses the processor (`cpu`; heavy, not for many viewers). `TRANSCODE_MAX` is the number of videos converted at the same time (default 2).

### Behind a reverse proxy

Set `TRUST_PROXY=true` and `COOKIE_SECURE=true`, and have the proxy append the client address and pass the original host (see the nginx example above; the defaults of Caddy and Traefik work as they are). With several proxies in a row, set `TRUST_PROXY` to their number.

**Post-quantum encryption**: HTTPS between browsers and the server is the proxy's part. Current browsers use `X25519MLKEM768` whenever the proxy offers it: Caddy does since 2.10, nginx when built with OpenSSL 3.5 or later (as in Debian 13), unless an old `ssl_ecdh_curve` line in its configuration says otherwise.

### Security

See [SECURITY.md](SECURITY.md). The master key `APP_MASTER_KEY` is **always injected via environment variable** — never stored in the DB or the repo; sensitive fields are encrypted with AES-256-GCM. Stored data and session tokens use 256-bit symmetric keys only, and outgoing TLS a hybrid ML-KEM key exchange (X25519MLKEM768), so neither can be broken later by a quantum computer. Losing the master key means 2FA and storage credentials must be re-set (the correct security posture). Path-traversal/SSRF guards, JWT algorithm pinning, sandboxed preview, login rate-limiting and audit logging are all part of the design.

### Documentation

Full system design: **[docs/design-v0.6.md](docs/design-v0.6.md)**.

### License

[MIT](LICENSE).

### Contributing

Issues and PRs welcome. Before submitting, make sure CI and security scans in `.github/workflows` pass, and that **no secrets, credentials, or personal data** are included.

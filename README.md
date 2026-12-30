# File Tag Management System · 檔案標籤管理系統

[![CI](https://github.com/chococar-site/filetagsystem/actions/workflows/ci.yml/badge.svg)](https://github.com/chococar-site/filetagsystem/actions/workflows/ci.yml)
[![Security](https://github.com/chococar-site/filetagsystem/actions/workflows/security.yml/badge.svg)](https://github.com/chococar-site/filetagsystem/actions/workflows/security.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Status: beta](https://img.shields.io/badge/status-beta-blue.svg)](docs/design-v0.6.md)

A local-first file manager with a **structured, user-defined tagging system** — Alist-like browsing, plus multi-dimensional tags for fast search.
本地優先的檔案管理平台,核心是**使用者自訂的結構化標籤系統** —— 類 Alist 的瀏覽體驗,搭配多維度標籤快速搜尋。

**[繁體中文](#繁體中文) · [English](#english)**

> **Status / 狀態:** Milestones **M1–M8 implemented and tested** (scanner, database/migrations, storage + permissions, tag system + inheritance, search, auth/2FA, REST API, preview, web UI). **v0.6: the whole stack is Rust** (axum server + Leptos/WebAssembly UI). M9: SMB (NAS) storages work, FTP/S3 are reserved. / M1–M8 已實作並通過測試;**v0.6 起全面改為 Rust**(axum 後端 + Leptos/WebAssembly 前端);M9:NAS(SMB)已可使用,FTP/S3 為預留。

---

## 繁體中文

### 簡介

不同於一般檔案瀏覽器,本系統讓使用者**自訂欄位種類與欄位值**,對資料夾與檔案套用多維度標籤,並以標籤快速搜尋。採**混合儲存**:標籤與 metadata 持久化建索引,檔案列表進入資料夾才即時抓取 —— 既有搜尋速度,又不必為了顯示列表預掃整顆硬碟。

### 主要特色

- **完全自訂標籤**:欄位種類 + 樹狀欄位值(最多 32 層),系統不預設任何 schema。
- **路徑式繼承**:標籤只存直接套用的節點,子內容查詢時動態繼承(不寫死、不膨脹)。
- **強大搜尋**:依檔名(掃描過的檔案,不必貼標籤)或標籤:模糊 / 嚴格模式(可逐欄位設定)、多條件 AND、別名、跨欄位找值、分面 drill-down、可選「含繼承」。
- **分類管理**:整棵標籤樹、使用次數(給管理分類的人)、欄位說明、別名、移動、合併、刪除前影響預覽;列目錄直接顯示有效標籤。
- **自動貼標籤規則**:依名稱或副檔名,為掃描到的新項目貼上標籤;手動貼的標籤永遠優先。
- **多儲存來源**:伺服器的資料夾,或 NAS 的網路分享(SMB 2 / 3,只讀取);`FTP` / `S3` 預留擴充。
- **多人 + 細粒度權限**:user / group 主體,6 種 action,「最具體優先 + deny 優先」逐 action 判定。
- **驗證**:帳號密碼、GitHub / Google OAuth、2FA(TOTP,含 QR code 設定)、備用碼、Passkey(需以 https 與網域名稱開啟);系統管理員可只用 Passkey 登入,新安裝預設如此;自助變更密碼。
- **管理介面**:使用者(建立、停用、重設密碼)、群組成員、權限規則(允許 / 拒絕,可指定到資料夾)、有效權限檢查、稽核紀錄。
- **線上預覽**:圖片、文字、影音(HTTP Range 串流)、PDF、zip 列目錄;可直接看上一個 / 下一個檔案;其他格式(含 Office)提供下載。資料夾或選取的多個項目可以打包成一個 ZIP 下載。
- **GPU 影片轉檔**(選用):瀏覽器無法播放的影片(HEVC、AVI、WMV…)由伺服器的 GPU 即時轉檔播放,只開放給有「影片轉檔」權限的人;瀏覽器能播的影片不受影響。
- **跨平台**:Windows / Linux / macOS,單一 SQLite 檔案(或您的 PostgreSQL 伺服器),易於自部署。

### 架構

```
Leptos 前端 (WASM) ──HTTP/REST──> Rust API Server ──唯一寫者──> SQLite 或 PostgreSQL
                                         │
                                 Storage Provider 抽象層 (Local / SMB / FTP / S3)
                                         ▲
                           掃描結果 (函式庫 / NDJSON) │ 由 Server 攝入
                                         └──  Rust Scanner(不碰 DB)
```

| 模組 | 技術 | 理由 |
|---|---|---|
| 掃描器 | Rust | 大量 I/O、效能敏感、邊界案例多 |
| API Server | Rust(axum) | 網路服務、並發;與掃描器同語言、單一執行檔 |
| Web UI | Rust(Leptos → WebAssembly) | 互動式瀏覽與標籤管理;與後端共用 API 型別 |
| 資料庫 | SQLite(預設)或 PostgreSQL | SQLite:輕量、單檔、免另裝伺服器;PostgreSQL:已有資料庫伺服器時 |

> 掃描器**不直接寫資料庫**,只產生記錄(函式庫呼叫或 CLI 輸出 NDJSON);**API Server 是資料庫的唯一寫者**,寫入路徑單一,避免鎖競爭。

### 專案結構

```
Cargo.toml Cargo workspace
scanner/   Rust 掃描器(函式庫 + filetag-scanner CLI,輸出 NDJSON)
shared/    前後端共用的 API 型別與純函式
server/    Rust API Server(資料庫唯一寫者、權限、標籤、搜尋、預覽)
web/       Leptos 前端(Trunk 建置)
e2e/       瀏覽器端到端測試(真正的伺服器 + headless Chrome)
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
| M5 | 搜尋:模糊/嚴格、Materialized Path、FTS5、多條件交集、分面 |
| M6 | 驗證與權限:JWT、OAuth、2FA、refresh 輪替、群組、稽核紀錄 |
| M7 | 前端:瀏覽、標籤管理、批次、治理、搜尋(v0.6 起為 Leptos) |
| M8 | 線上預覽:類型判定、Range 串流、各格式 viewer、縮圖、預覽安全 |
| M9 | 多 Provider:SMB(已完成)/ FTP / S3(憑證加密儲存)|

### 開始使用

```bash
# 需要:Rust stable、wasm32 target、Trunk
rustup target add wasm32-unknown-unknown
cargo install --locked trunk            # 或下載 trunk 的預編譯執行檔

# 1. 前端(Leptos)— 產生 web/dist
(cd web && trunk build --release)

# 2. API Server — 同時提供 web/dist
export APP_MASTER_KEY="$(head -c 32 /dev/urandom | base64)"   # 或固定值,妥善保管
cargo run --release -p filetag-server                          # 監聽 0.0.0.0:8080

# 開發模式:以 TRUST_PROXY=true 啟動伺服器,再另開終端執行 `cd web && trunk serve`
# (:5173,/api 轉發到 :8080)。trunk 會改寫 Host,沒設的話登入與所有變更都會被拒絕(403)。
```

首次啟動時開啟 http://localhost:8080,網頁會請你選擇資料庫(見下節)並建立第一個管理員;過程中要輸入印在終端機上的**設定碼**,所以別人無法搶先設定。不想用網頁設定的話,先設 `ADMIN_PASSWORD`(帳號為 `admin`,資料庫為 SQLite)即可。
之後第一次從 https 網址登入時,網頁會請管理員先建立 **Passkey**;從那時起,系統管理員只能用它登入,密碼、GitHub 與 Google 都不行(在 localhost 建立的不算,它在別處無效)。一般使用者不受影響;電視等不能用 Passkey 的裝置,請另外建立一般帳號。更新前就有的安裝維持原樣,可在「管理 → 使用者」啟用。
登入後在「瀏覽」頁新增儲存空間(伺服器上的資料夾)並掃描,再到「分類管理」建立欄位;頁面上有分類設計建議。
設定請複製 `.env.example` 為 `.env`(已被 git 忽略)並填入;**切勿提交真實密鑰**。生產環境請於 TLS 後方執行並設 `COOKIE_SECURE=true`。資料庫每天自動備份到 `<DATA_DIR>/backups`(保留 `BACKUP_KEEP` 份,預設 7;還原方法見 `.env.example`,Docker 見[下文](#用-docker-部署));若要強制管理員使用兩步驟驗證,設 `REQUIRE_ADMIN_2FA=true`(系統管理員只能用 Passkey 登入之後,只對儲存空間或資料夾的管理員有效)。
忘記管理員密碼、遺失兩步驟驗證或失去管理權限時,在伺服器上執行 `filetag-server recover-admin <帳號>`(Docker:`docker compose exec filetag /usr/local/bin/filetag-server recover-admin admin`)會重設密碼、移除兩步驟驗證與 Passkey 並恢復權限,必要時移出被拒絕管理權限的群組。最後再加上網站的網址(例如 `recover-admin admin https://files.example`),會另外印出 30 分鐘內有效的一次性代碼與 QR code,用來直接建立新的 Passkey;有自己 Passkey 的另一位系統管理員,也能在「管理 → 使用者」發出這種代碼。系統管理員只能用 Passkey 登入時,只給代碼、不給密碼(沒有網址也給,請到網站的 `/passkey` 輸入);要回到密碼,執行 `recover-admin --password <帳號>`,其他系統管理員的密碼會同時失效,需要重設。
Passkey 只在建立時的網址有效。有**第二個網址**,或要**換網域**時,請在搬走之前先到「管理 → 使用者」為自己發一個一次性代碼,再到新的網址使用;原有的 Passkey 會保留。一般使用者遺失兩步驟驗證則由管理員在「管理 → 使用者」重設。
獨立掃描器 CLI:`cargo run --release -p filetag-scanner -- scan --root <資料夾>` 會輸出 NDJSON。

### 選擇資料庫

預設的 **SQLite** 只是一個檔案,不必另外安裝,多數情況用它就好。要複製這個檔案,請先停止伺服器;執行中請用 `filetag-server export-database <檔案>`。已經有資料庫伺服器(備份、監控都在那裡)的話,可以改用 **PostgreSQL 18 以上**,所有資料都會存在那裡。兩者功能相同,之後也能互換:

- **首次啟動的網頁**:選 PostgreSQL 並填位址。提供管理者帳號(例如 `postgres`)時,會自動建立資料庫與一個只能用它的低權限帳號;管理者密碼只用這一次,不會儲存。
- **之後更換**:「管理 → 資料庫」把全部內容搬到另一個資料庫,不必重新啟動。原本的資料庫會保留不動。
- **環境變數**:`DATABASE_URL=postgres://帳號:密碼@主機:5432/資料庫`,優先於網頁上的選擇。第一次用它啟動時,若該資料庫是空的,會把目前使用的資料庫(SQLite 檔案,或先前在網頁上選的)複製過去。

用 PostgreSQL 時要注意:

- 除非資料庫就在本機,`DATABASE_URL` 的連線預設加密並驗證憑證。自己的 CA 用 `?sslrootcert=/path/ca.pem`;私有網路內可用 `?sslmode=disable` 關閉加密。要抗量子,在 PostgreSQL(搭配 OpenSSL 3.5 以上)設 `ssl_groups = 'X25519MLKEM768:X25519'`。
- 請直接連到 PostgreSQL,不要經過 transaction 模式的連線池(如 PgBouncer)。一個資料庫同時只能給一台伺服器使用。
- 每日備份仍是 `<DATA_DIR>/backups` 裡的 SQLite 檔案。`filetag-server export-database <檔案>` 可隨時把全部內容寫成一個新的 SQLite 檔案,伺服器執行中也可以。升級前要匯出的話,用舊版的執行檔(或映像):指令不會替資料庫升級,版本不符就拒絕。
- 從 `DATABASE_URL` 換回 SQLite:停止伺服器,執行 `filetag-server export-database <DATA_DIR>/filetag-new.db`(Docker:`docker compose run --rm filetag export-database /data/filetag-new.db`),再把 `DATABASE_URL` 換成 `DB_PATH=<那個檔案>` 並啟動。`<DATA_DIR>/database.json` 存在的話,先移走。

### 用 Docker 部署

```bash
cp .env.example .env            # 設定 APP_MASTER_KEY
# 編輯 docker-compose.yml:把 /path/to/your/library 換成你的檔案資料夾(以唯讀掛載)
docker compose up -d            # http://localhost:8080
docker compose logs filetag     # 首次設定要用的設定碼
```

登入後在「管理 → 儲存空間」新增根目錄 `/library`。映像以 Debian slim 為基底,內含 ffmpeg 與 GPU 驅動(約 600 MB、壓縮後約 215 MB),非 root 執行;資料庫、備份與縮圖在 `/data`,金鑰檔在 `/keys`(兩個獨立 volume)。

**請定期更新映像**:ffmpeg 與其他 Debian 套件的安全性更新只隨新的映像而來。使用發佈的映像時執行 `docker compose pull && docker compose up -d`;自己建置時執行 `docker compose build --pull --build-arg APT_STAMP=$(date +%F) && docker compose up -d`。ffmpeg 是獨立的 GPL 程式,未經修改,授權條款在映像的 `/usr/share/doc`,原始碼由 Debian 提供。

不需要轉檔與影片縮圖的話,`docker build --build-arg BASE=scratch -t filetag:small .` 會建置只有靜態執行檔的小映像(約 27 MB、壓縮後約 12 MB),不含 ffmpeg、shell 與 libc。

**還原備份**:借用 `busybox` 複製檔案(小映像裡沒有 shell)。先從清單選一個快照,再把它複製成資料庫檔案:

```bash
docker compose stop filetag
c=$(docker compose ps -aq filetag)
docker run --rm -u 65532 --volumes-from "$c" busybox ls /data/backups
docker run --rm -u 65532 --volumes-from "$c" busybox sh -ec '
  cd /data
  if [ -e database.json ]; then mv database.json database.json.old; fi
  rm -f filetag.db-wal filetag.db-shm
  cp backups/filetag-YYYYMMDD-HHMMSS.db filetag.db'
docker compose start filetag
```

這適用於預設的 SQLite,以及在網頁上選擇的 PostgreSQL(之後會改用還原的 SQLite,需要時再從網頁搬移)。設了 `DATABASE_URL` 時,改為:用同樣的方式移走 `database.json`(若有),建立一個新的空資料庫,在 `DATABASE_URL` 填它的位址、在 `.env` 加上 `DB_PATH=/data/backups/<快照>`,以 `docker compose up -d` 啟動一次,再拿掉 `DB_PATH`。不要讓 `DB_PATH` 一直指向 `backups/` 裡的檔案:舊的快照會自動刪除。

[docker-compose.yml](docker-compose.yml) 裡有可直接使用的 PostgreSQL 18:在 `.env` 加上 `POSTGRES_PASSWORD`(`openssl rand -hex 32`),再拿掉這幾段的註解符號:

```yaml
services:
  filetag:
    environment:
      DATABASE_URL: "postgres://filetag:${POSTGRES_PASSWORD:?set it in .env}@postgres:5432/filetag?sslmode=disable"
    depends_on:
      postgres:
        condition: service_healthy
  postgres:
    image: postgres:18
    # 其餘(帳號、volume、healthcheck)見檔案
```

在 `main` 上的 commit 推送 `v0.6.0` 這樣的標籤,會自動發佈執行檔(Linux 與 Windows 為 x86-64,macOS 為 Apple Silicon)與 `ghcr.io` 映像(只有 linux/amd64;ARM 主機請自己建置)。`v0.6.0-rc1` 是預覽版,不動 `latest`;其他寫法或不在 `main` 上的標籤不會發佈。

### 用 GPU 轉檔播放影片(選用)

瀏覽器播不了的影片可以由伺服器轉檔,需要 **ffmpeg(含 ffprobe)** 與 **GPU**(NVIDIA NVENC、Intel Quick Sync、AMD / Intel VA-API、AMD AMF、Apple VideoToolbox)。啟動時會自動偵測,紀錄裡會寫出選用的編碼器或不可用的原因:

```
video conversion: h264_nvenc
```

然後在「管理 → 權限」把**影片轉檔**授予使用者或群組(可以只限某個儲存空間或資料夾);系統管理員預設就有。沒有這項權限的人仍可播放瀏覽器支援的影片,其他的只能下載。

- 直接執行:安裝 ffmpeg 並放在 `PATH`(或設 `FFMPEG=/path/to/ffmpeg`)。
- Docker:映像已內含 ffmpeg,只要把 GPU 交給容器,寫法見 [docker-compose.yml](docker-compose.yml) 的註解。
- 影片的**縮圖**只需要 ffmpeg,不需要 GPU 或權限;沒有 ffmpeg 時(例如上述的小映像)顯示圖示。PDF 與照片的縮圖不需要另外安裝。
- NAS(SMB)儲存空間裡的影片不能轉檔,只能播放瀏覽器支援的;影片與 PDF 也沒有縮圖。
- `TRANSCODE` 可指定編碼器、設 `off` 關閉,或設 `cpu` 改用處理器(很吃資源,不建議多人使用);`TRANSCODE_MAX` 是同時轉檔的影片數(預設 2),每位使用者最多佔一半(預設即 1 部)。

### 放在反向代理後面

設 `TRUST_PROXY=true` 與 `COOKIE_SECURE=true`,並讓代理附加用戶端 IP 與原始主機名稱。nginx 範例:

```nginx
location / {
    proxy_pass http://127.0.0.1:8080;
    proxy_set_header Host $http_host;   # 保留連接埠;$host 會去掉它 / keeps the port
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_buffering off;            # 影片串流
    proxy_http_version 1.1;         # 用 1.0 時,中斷的 ZIP 下載看起來像已完成 / with 1.0, a broken-off ZIP looks complete
}
```

Caddy(`reverse_proxy 127.0.0.1:8080`)與 Traefik 的預設值即可使用。前面串了多層代理時,把 `TRUST_PROXY` 改成層數。

**抗量子加密(PQC)**:瀏覽器到伺服器的 HTTPS 由代理負責。只要代理支援 TLS 1.3 的 `X25519MLKEM768`,目前的主流瀏覽器就會自動使用:

- Caddy 2.10 以上:預設啟用。
- nginx:搭配 OpenSSL 3.5 以上時預設啟用(`nginx -V` 可看版本;Debian 13 起內建)。設定檔若有舊的 `ssl_ecdh_curve`,請刪掉或把 `X25519MLKEM768` 放在最前面,否則會蓋掉預設值。
- 確認方法:`openssl s_client -connect <網域>:443 -groups X25519MLKEM768 </dev/null | grep group`(需 OpenSSL 3.5 以上)。

### 安全

詳見 [SECURITY.md](SECURITY.md)。要點:

- 主金鑰由環境變數 `APP_MASTER_KEY` 提供,未設定時放在資料目錄之外的金鑰檔;不入庫、不入 repo。兩步驟驗證的密鑰、在網頁上選擇的 PostgreSQL 的密碼與 NAS 帳號的密碼以 AES-256-GCM 加密。
- **抗量子**:儲存的資料與登入憑證只用 256 位元對稱金鑰;伺服器對外的 TLS(OAuth、PostgreSQL)以 ML-KEM 混合金鑰交換(X25519MLKEM768;對方不支援時用 X25519)。唯一的例外是驗證 Passkey 的簽章:多數裝置只會 P-256 或 Ed25519,而簽章只在登入當下有效,事後破解沒有用處。
- 遺失主金鑰 = 兩步驟驗證與上述密碼需重新設定。
- 路徑穿越防護、JWT 演算法鎖定、預覽內容沙箱化、登入限流與稽核紀錄,皆已實作;NAS 的位址不能指向伺服器自己或雲端主機的內部服務。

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

- **Fully custom tags** — field types + value trees up to 32 levels deep; no built-in schema.
- **Path-based inheritance** — tags live only on the node they're applied to; descendants inherit dynamically at query time (no write amplification).
- **Powerful search** — by file name (of scanned files, tagged or not) or by tag: fuzzy / strict modes (per field), multi-condition AND, aliases, cross-field value lookup, facet drill-down, optional "include inherited".
- **Classification management** — full value tree with usage counts (for those who manage the classification), field descriptions, aliases, move, merge, delete previews; listings show effective tags inline.
- **Automatic tagging rules** — by name or extension, for new items found by a scan; tags set by people always win.
- **Several kinds of storage** — folders of the server, or shares of a NAS (SMB 2 / 3, read only); `FTP` / `S3` reserved.
- **Multi-user, fine-grained permissions** — user/group principals, 6 actions, most-specific-wins + deny-wins per action.
- **Auth** — password, GitHub / Google OAuth, 2FA (TOTP with QR enrollment), backup codes, passkeys (over https and with a domain name); system administrators can sign in with a passkey only, the default for new installations; self-service password change.
- **Admin UI** — users (create, deactivate, reset password), group membership, allow/deny permission rules down to a folder, an effective-permission checker, and the audit log.
- **Online preview** — images, text, audio/video (HTTP Range streaming), PDF, zip listing; step to the previous or next file without closing; other formats (Office included) are offered for download. A folder, or several selected items, can be downloaded as one ZIP.
- **GPU video conversion** (optional) — videos the browser cannot play (HEVC, AVI, WMV, …) are converted on the server's GPU while they are watched, only for people with the "影片轉檔" (video conversion) right; what the browser can play needs no such right.
- **Cross-platform** — Windows / Linux / macOS, a single SQLite file (or your PostgreSQL server), easy self-hosting.

### Architecture

```
Leptos UI (WASM) ──HTTP/REST──> Rust API Server ──sole writer──> SQLite or PostgreSQL
                                        │
                               Storage Provider layer (Local / SMB / FTP / S3)
                                        ▲
                       scan records (library / NDJSON) │ ingested by the server
                                        └──  Rust Scanner (never touches the DB)
```

| Module | Tech | Why |
|---|---|---|
| Scanner | Rust | Heavy I/O, perf-sensitive, many edge cases |
| API Server | Rust (axum) | Networking, concurrency; same language as the scanner, single binary |
| Web UI | Rust (Leptos → WebAssembly) | Interactive browsing & tag management; shares API types with the server |
| Database | SQLite (default) or PostgreSQL | SQLite: lightweight, one file, no server; PostgreSQL: if you run one anyway |

> The scanner **never writes to the database** — it only produces records (as a library call or NDJSON from its CLI); **the API server is the only one that writes to the database**, keeping one write path and avoiding lock contention.

### Repository Layout

```
Cargo.toml Cargo workspace
scanner/   Rust scanner (library + filetag-scanner CLI emitting NDJSON)
shared/    API types and pure helpers shared by server and UI
server/    Rust API server (sole database writer, permissions, tags, search, preview)
web/       Leptos frontend (built with Trunk)
e2e/       Browser end-to-end tests (the real server + headless Chrome)
docs/      Full design spec (design-v0.6.md)
.github/   CI/CD and security workflows
```

### Status / Roadmap

**M1–M8 are implemented and tested**: M1 scanner → M2 database/migrations → M3 API + storage + permission engine → M4 tags + inheritance → M5 search → M6 auth/2FA/permissions → M7 web frontend → M8 preview; v0.6 moved the server and UI to Rust. M9: SMB (NAS) storages work, FTP/S3 are reserved. Security and concurrency foundations (WAL, FK cascades, secrets, path-traversal, permission middleware) were front-loaded into M2–M3.

### Getting Started

```bash
# Needs: Rust stable, the wasm32 target, Trunk
rustup target add wasm32-unknown-unknown
cargo install --locked trunk            # or download a prebuilt trunk binary

# 1. Frontend (Leptos) → web/dist
(cd web && trunk build --release)

# 2. API server — also serves web/dist
export APP_MASTER_KEY="$(head -c 32 /dev/urandom | base64)"   # keep this safe
cargo run --release -p filetag-server                          # listens on 0.0.0.0:8080

# Dev: start the server with TRUST_PROXY=true, and in another terminal run
# `cd web && trunk serve` (:5173, proxies /api → :8080). Trunk rewrites Host;
# without the setting, signing in and every change are refused (403).
```

On the first start, open http://localhost:8080: the page asks for a database (see below) and the first administrator, and for the **setup code** printed on the terminal, so nobody else can get there first. To skip that, set `ADMIN_PASSWORD` (the user is `admin`, the database SQLite). When the administrator first signs in at an https address, the page asks for a **passkey**; from then on system administrators sign in only with one, not with a password, GitHub or Google. (One made at localhost does not count, as it works nowhere else.) Nothing changes for other users; for a TV or anything else that has no passkeys, make an ordinary account. Installations from before the update stay as they are and can turn it on under 管理 → 使用者 (Admin → Users). After logging in, add a storage (a folder on the server) on the Browse page and scan it, then create fields under "分類管理" (classification) — the page includes modeling advice. Copy `.env.example` to `.env` (git-ignored) and fill it in; **never commit real secrets**, and run behind TLS in production with `COOKIE_SECURE=true`. The database is snapshotted daily to `<DATA_DIR>/backups` (keeping `BACKUP_KEEP`, default 7; `.env.example` says how to restore one, [below](#deploy-with-docker) for Docker); set `REQUIRE_ADMIN_2FA=true` to make admin rights require two-step verification (once system administrators sign in only with a passkey, it applies only to administrators of a storage or folder). Locked out (forgotten admin password, lost second factor, admin rights gone)? Run `filetag-server recover-admin <user>` on the server (Docker: `docker compose exec filetag /usr/local/bin/filetag-server recover-admin admin`): it sets a new password, removes two-step verification and passkeys, and restores the rights, taking the account out of groups that are denied them. With the address of your site at the end (`recover-admin admin https://files.example`) it also prints a one-time code and a QR code, good for 30 minutes, to make a new passkey right away; another system administrator who has a passkey can make such a code too, under 管理 → 使用者 (Admin → Users). Where administrators sign in only with a passkey, it gives the code and no password (without an address too: type it at `/passkey` on your site); `recover-admin --password <user>` goes back to passwords, and those of the other system administrators stop working until they are reset. A passkey works only at the address it was made at: for a **second address**, or before moving to a **new domain**, make a one-time code for yourself under 管理 → 使用者 and use it at the new address; the passkeys you have stay. Admins can reset another user's lost second factor under 管理 → 使用者 (Admin → Users). Standalone scanner CLI: `cargo run --release -p filetag-scanner -- scan --root <dir>` prints NDJSON.

### Choosing a database

**SQLite**, the default, is one file and nothing to install; it is the right choice for most. Stop the server before copying that file, or use `filetag-server export-database <file>` while it runs. If you run a database server anyway, with its own backups and monitoring, you can use **PostgreSQL 18 or later**, and everything is kept there. Both do the same, and you can change your mind:

- **On the first start**, in the web UI: choose PostgreSQL and enter its address. Given an administrator's account (such as `postgres`), it makes the database and an account that can use nothing else; the administrator's password is used once and never stored.
- **Later**: 管理 → 資料庫 (Admin → Database) moves everything to another database without a restart. The old one is left as it is.
- **Environment variable**: `DATABASE_URL=postgres://user:password@host:5432/database` wins over what was chosen in the web UI. If that database is empty on the first start, everything in the database used until then (the SQLite file, or the one chosen in the web UI) is copied into it.

With PostgreSQL:

- Unless the server is on the same machine, connections made with `DATABASE_URL` are encrypted and the certificate is checked. Add `?sslrootcert=/path/ca.pem` for a CA of your own, or `?sslmode=disable` for no encryption within a private network. For a post-quantum key exchange, set `ssl_groups = 'X25519MLKEM768:X25519'` in PostgreSQL (with OpenSSL 3.5 or later).
- Connect to PostgreSQL directly, not through a pooler in transaction mode (such as PgBouncer). Only one server can use a database at a time.
- Daily backups are still SQLite files in `<DATA_DIR>/backups`. `filetag-server export-database <file>` writes everything to a new SQLite file at any time, also while the server runs. Before an update, use the old version for that: the command does not upgrade a database, and refuses one of another version.
- To go back from `DATABASE_URL` to SQLite: stop the server, run `filetag-server export-database <DATA_DIR>/filetag-new.db` (Docker: `docker compose run --rm filetag export-database /data/filetag-new.db`), replace `DATABASE_URL` with `DB_PATH=<that file>` and start. If there is a `<DATA_DIR>/database.json`, move it away first.

### Deploy with Docker

```bash
cp .env.example .env            # set APP_MASTER_KEY
# edit docker-compose.yml: replace /path/to/your/library with your files (mounted read-only)
docker compose up -d            # http://localhost:8080
docker compose logs filetag     # the code for the first setup
```

After logging in, add a storage with root `/library` under 管理 → 儲存空間 (Admin → Storages). The image is based on Debian slim, contains ffmpeg and GPU drivers (~600 MB, ~215 MB compressed) and runs as non-root; the database, backups and thumbnails live in `/data`, keyfiles in `/keys` (separate volumes).

**Update the image regularly**: security updates of ffmpeg and the other Debian packages only come with a new image. With a released image, run `docker compose pull && docker compose up -d`; if you build it yourself, `docker compose build --pull --build-arg APT_STAMP=$(date +%F) && docker compose up -d`. ffmpeg is a separate program under the GPL, unmodified; its licence is in `/usr/share/doc` in the image, its source code is available from Debian.

If you need neither conversion nor thumbnails of videos, `docker build --build-arg BASE=scratch -t filetag:small .` builds a small image of static binaries only (~27 MB, ~12 MB compressed), without ffmpeg, shell or libc.

**Restoring a backup**: `busybox` does the copying (the small image has no shell). Pick a snapshot from the list, then copy it over the database file:

```bash
docker compose stop filetag
c=$(docker compose ps -aq filetag)
docker run --rm -u 65532 --volumes-from "$c" busybox ls /data/backups
docker run --rm -u 65532 --volumes-from "$c" busybox sh -ec '
  cd /data
  if [ -e database.json ]; then mv database.json database.json.old; fi
  rm -f filetag.db-wal filetag.db-shm
  cp backups/filetag-YYYYMMDD-HHMMSS.db filetag.db'
docker compose start filetag
```

This is for SQLite, the default, and for a PostgreSQL database chosen in the web UI (the server then uses the restored SQLite file; move it from the web UI again if you like). With `DATABASE_URL`, instead move `database.json` away in the same way (if there is one), make a new, empty database, put its address in `DATABASE_URL` and `DB_PATH=/data/backups/<snapshot>` in `.env`, start once with `docker compose up -d`, and remove `DB_PATH` again. Do not leave `DB_PATH` pointing into `backups/`: old snapshots are deleted automatically.

[docker-compose.yml](docker-compose.yml) has a PostgreSQL 18 service ready to use: add `POSTGRES_PASSWORD` to `.env` (`openssl rand -hex 32`) and uncomment the marked parts (see the example above). Pushing a tag like `v0.6.0` on a commit of `main` publishes binaries (x86-64 for Linux and Windows, Apple silicon for macOS) and a `ghcr.io` image (linux/amd64 only; build it yourself on ARM). `v0.6.0-rc1` is a preview and leaves `latest` alone; a tag of any other form, or one that is not on `main`, publishes nothing.

### Converting videos on the GPU (optional)

Videos that browsers cannot play can be converted by the server. That takes **ffmpeg (with ffprobe)** and a **GPU** (NVIDIA NVENC, Intel Quick Sync, AMD / Intel VA-API, AMD AMF or Apple VideoToolbox). The server tries them when it starts and logs the encoder it chose, or why there is none. Then grant **影片轉檔** (video conversion) to users or groups under 管理 → 權限 (Admin → Permissions), for one folder or for everything; system administrators have it anyway. Everybody else can still play what their browser supports, and download the rest.

- Running it directly: install ffmpeg and have it in `PATH` (or set `FFMPEG=/path/to/ffmpeg`).
- Docker: the image already contains ffmpeg. Just hand the GPU to the container, as shown in the comments of [docker-compose.yml](docker-compose.yml).
- **Thumbnails** of videos only take ffmpeg, no GPU and no right; without ffmpeg (as in the small image) there is an icon. Those of PDF files and pictures take nothing extra.
- Videos in a NAS (SMB) storage cannot be converted; those the browser supports play as usual. Videos and PDF files there have no thumbnails.
- `TRANSCODE` picks an encoder, turns the feature off (`off`) or uses the processor (`cpu`; heavy, not for many viewers). `TRANSCODE_MAX` is the number of videos converted at the same time (default 2); one user gets at most half of them (1 by default).

### Behind a reverse proxy

Set `TRUST_PROXY=true` and `COOKIE_SECURE=true`, and have the proxy append the client address and pass the original host (see the nginx example above; the defaults of Caddy and Traefik work as they are). With several proxies in a row, set `TRUST_PROXY` to their number.

**Post-quantum encryption**: HTTPS between browsers and the server is the proxy's part. Current browsers use `X25519MLKEM768` whenever the proxy offers it: Caddy does since 2.10, nginx when built with OpenSSL 3.5 or later (as in Debian 13), unless an old `ssl_ecdh_curve` line in its configuration says otherwise.

### Security

See [SECURITY.md](SECURITY.md). The master key comes from the environment variable `APP_MASTER_KEY`, or else from a key file outside the data directory — never from the DB or the repo. Two-step verification secrets, the password of a PostgreSQL database chosen in the web UI and those of NAS accounts are encrypted with AES-256-GCM. Stored data and session tokens use 256-bit symmetric keys only, and outgoing TLS (OAuth, PostgreSQL) a hybrid ML-KEM key exchange (X25519MLKEM768) if the other side has it, so that neither can be broken later by a quantum computer. The one exception is checking the signatures of passkeys, as most devices only know P-256 or Ed25519: such a signature counts at the moment of signing in and is worth nothing later. Losing the master key means that two-step verification and those passwords must be set up again. Path-traversal guards, JWT algorithm pinning, sandboxed preview, login rate-limiting and audit logging are implemented; the address of a NAS cannot lead to the server itself or to a cloud provider's internal services.

### Documentation

Full system design: **[docs/design-v0.6.md](docs/design-v0.6.md)**.

### License

[MIT](LICENSE).

### Contributing

Issues and PRs welcome. Before submitting, make sure CI and security scans in `.github/workflows` pass, and that **no secrets, credentials, or personal data** are included.

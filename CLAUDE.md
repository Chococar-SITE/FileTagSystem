# CLAUDE.md

> 給 Claude Code 的精簡工作指南。**完整規格見 `docs/design-v0.6.md`**;本檔出現的 `§x.y` 皆指該文件章節。
> 此處只列「會踩雷的鐵則」與導航,細節不重述,以節省 token、不失原意。

## 專案

本地優先的**檔案標籤管理系統**:類 Alist 的瀏覽體驗 + 使用者自訂的多維度標籤搜尋;多人、細粒度權限、線上預覽。開源、可自部署。
**現況:M1–M8 核心已實作且測試通過**;**v0.6 起全部為 Rust**(axum 後端 + Leptos/WASM 前端,Cargo workspace)。M9 多 Provider:SMB 已實作,FTP/S3 為預留。

## 架構與技術棧 (§1.2, §2)

| 元件 | 語言 | 目錄 | 角色 |
|---|---|---|---|
| 掃描器 | Rust(lib + CLI) | `scanner/` | 掃本地檔案,回傳 `FileRecord` / CLI 輸出 **NDJSON**(**不碰 DB**)|
| 共用型別 | Rust | `shared/` | API 型別 + 純函式(路徑、查詢字串),前後端共用 |
| API Server | Rust(axum) | `server/` | 網路服務、**資料庫唯一寫者**、權限、標籤、搜尋、預覽 |
| Web UI | Rust(Leptos CSR → WASM) | `web/` | 瀏覽 / 標籤 / 搜尋 / 分類管理;Trunk 建置 |
| 資料庫 | SQLite(預設)或 PostgreSQL 18+ | (資料目錄)/ 外部 | rusqlite `bundled`(含 FTS5、WAL);tokio-postgres。選擇、首次設定精靈與搬移見 §2.4(`database.rs`、`api/site.rs`)|
| 設計文件 | — | `docs/` | 完整規格 v0.6 |

## 鐵則(違反即出 bug)

1. **單一寫者**:資料庫**只由 `server/` 寫**,且只經 `Db::write*`(一條 Mutex 包住的寫連線);讀用 `Db::read*`(唯讀連線池,寫入會失敗)。掃描器只產生記錄,由 `ingest` 攝入。PostgreSQL 另以 advisory lock 保證只有一台伺服器。(§2, §3.4, §7.1)
2. **路徑格式**:`files.path` = 相對 root、正斜線、**目錄結尾帶 `/`**(如 `Projects/GameA/`)。所有前綴比對都依賴它。掃描器負責正規化(Windows 的反斜線→正斜線、`\\?\` 繞長路徑;全形 ／ 與其他系統上的反斜線是檔名的一部分,原樣保留)。`resolve` 會逐層比對資料夾實際列出的名稱(大小寫等別名一律「找不到」,否則可繞過 deny),新的 provider 也要做到。**使用者給的 path 先過 `storage::clean_rel`(或 provider `stat` 回傳的正規化 path)再做權限檢查**,否則 `x/../Denied/` 可繞過 deny。經過符號連結的項目,連結所在要有權限,且實際位置(`FileInfo.real`)與途中其他連結所在位置(`FileInfo.via`)的規則都沒有明確拒絕(沒提到不算拒絕):用 `Resolver::check_item` / `state.stat_for`,不要只對 `fi.path` 呼叫 `check`。以 `read` 以外的動作查使用者給的 path 時**另需 `read`**(根目錄除外;`Resolver::check_named` / `check_named_item`,`state.stat_for` 已內建),否則 404 與其他回應的差別會洩漏檔名。(§3.2, §4.0, §6.4, §7.3)
3. **每條 SQLite 連線必設 PRAGMA**:`foreign_keys=ON`(預設 **OFF** 且**逐連線**設定 —— 漏設則所有 FK / `ON DELETE CASCADE` 形同註解)、`journal_mode=WAL`、`busy_timeout=5000`、`synchronous=NORMAL`。集中在 `db.rs` 的 `configure()`,新增連線一律走它;PostgreSQL 的連線設定在 `db/pg.rs` 的 `SETUP`。(§4.0, §7.1)
4. **標籤只存直接套用的節點**,不往下複製。**繼承在查詢時用 path 動態算**(不靠 `parent_id` 鏈、不寫庫);往上找最近(path 最長)的覆蓋值即停。(§4.2)
5. **`field_values` 用 Materialized Path**:`path` 形如 `/1/3/5/`,查子孫 `path LIKE '/1/%'` —— **前綴務必帶尾斜線**,否則 `/1%` 誤中 `/10/`。移動節點 = 整段舊前綴→新前綴替換 + **防環**檢查。(§5.4)
6. **Lazy materialize**:`files` 列存在 ⟺ 被掃描 **OR** 曾貼標 **OR** 設過縮圖 **OR** 指派過權限。列目錄是即時 `list_dir()` 再 `LEFT JOIN files`;**by-path 貼標前先 upsert 出 `files` 列**再寫 `file_fields`。(§2.3, §5.9)
7. **`allow_multi=FALSE` 無法靠 PK 擋**:`tags::apply` 先清同欄位舊值;遷移 0003 另有 `BEFORE INSERT` trigger 擋單選第二值與「值不屬於該欄位」。**欄位一律由值推得**,不信任呼叫端傳的 `field_type_id`。(§4.1)
8. **權限解析**:主體 = 使用者 ∪ 其群組;資源鏈最具體→一般(檔案 → 各層父資料夾 → storage → system);停在第一個「提到該 action」的層級,**同層 deny 勝**,整鏈沉默時改看同一條鏈對 `admin` 的判定,允許才放行(查 `admin` 本身時除外),否則 = **預設拒絕**。**一條 SQL** 載入該儲存空間的全部規則,在記憶體判定(`perm::Resolver`);handler 一律走 `state.resolver` / `Principal::rules`(會套用 `REQUIRE_ADMIN_2FA` 與「系統管理員只能用 Passkey 登入」),不要直接 `Resolver::load`;`admin` 算不算數只由 `Principal::admin_needs` 決定,在儲存層檢查權限的寫入(授予 / 撤銷)先過 `state.admin_gate`。啟用後,給系統管理員 Passkey 或工作階段的每一條路都要在寫入的交易內問 `auth/policy.rs`。**授予權限需 `admin` 且不可超授**(防提權)。(§6.3, §6.4, §6.5)
9. **missing 清掃限定掃描前綴內**:標 `missing` 的 `UPDATE` 必加前綴條件(`substr(path,1,length(:root)) = :root`),否則重掃子目錄會誤判前綴外舊列為已刪除;`last_scanned IS NULL` 的列也算在內,標記前先到磁碟確認(`ingest::wrong`,也把其實還在的 missing 列恢復)。`files.path` 的前綴比對都用 substr,**不要用 LIKE**(資料夾名含 `_`/`%` 會變萬用字元);LIKE 只用在 `field_values.path`(只含數字與 `/`)。**取消 / 中斷的掃描絕不清掃**;讀不到的地方(`WalkReport.unread`)與空的根目錄也不清掃;被掃描設定排除的路徑也不標 missing(`ingest::excluded_by`)。**經由符號連結到達的資料夾不掃描**(`FileInfo.real` 有值即拒絕,`ingest::BEHIND_LINK`;已有的列由 `drop_linked` 處理;走訪中才被換成連結的算讀不到,`scan::open_folder`),否則實際位置被拒絕的名稱會經由搜尋外洩。(§3.4, §8.10)
10. **Schema 遷移**:**每個版本兩個檔案、同一編號**(PostgreSQL 從 `0009_init.sql` 開始,等於 SQLite 的 0001–0009):`server/src/db/migrations/NNNN_*.sql`(SQLite,登錄於 `db.rs` 的 `MIGRATIONS`,`PRAGMA user_version`,每版單一交易、升級前 `VACUUM INTO` 備份)與 `server/src/db/postgres/NNNN_*.sql`(`PG_MIGRATIONS`,`schema_version` 表,全部同一筆交易);新資料表 / 欄位也要加進 `db/transfer.rs` 的 `TABLES`。**絕不在執行期臨時拼 DDL**、不改已發佈的遷移檔。(§4.4)
11. **SQL 兩種資料庫都要能跑**(規則在 `db/sql.rs` 開頭):`IS NOT DISTINCT FROM ?`(不是 `IS ?`)、`TRUE` / `FALSE`(不是 1 / 0)、`ON CONFLICT DO NOTHING`(不是 `OR IGNORE`)、`FROM` 的子查詢要取名;新列的 id 用 `c.insert(..)`,逐列寫入大量資料用 `c.execute_many(..)`。型別一律用 `crate::db` 的 `Connection` / `params!`,不直接用 rusqlite 的。(§4.0)

## 安全(公開 repo,務必小心)

- **密鑰只走環境變數或資料目錄之外的金鑰檔,絕不進 repo / DB / log**:`APP_MASTER_KEY`(32B、base64;未設時用 `APP_KEYFILE`,0600)、`APP_JWT_KEY`(未設時用同資料夾的 `filetag-jwt.key`)、`DATABASE_URL` 與 OAuth client secret(只從環境變數讀取,不儲存)。AES-256-GCM 加密:`user_2fa.totp_secret`、`database.json` 的資料庫密碼、`storage_providers.config` 的 NAS 密碼;密文存 `keyid:base64(nonce‖ct)`,金鑰輪替未實作。密碼走 bcrypt、備用碼走 hash。(§7.2)
- **抗量子(PQC)**:不使用 P-256 / RSA 等公開金鑰演算法。對外連線的 TLS 一律用 `tls.rs`(優先 X25519MLKEM768,對方不支援 ML-KEM 時退回 X25519;只用 TLS 1.3);自己簽發、自己驗證的東西用 HMAC,不用公開金鑰簽章。**唯一例外**:`auth/webauthn.rs` 驗證 Passkey 的簽章時優先用 ML-DSA(-44 / -65 / -87),也接受 EdDSA 與 ES256(多數裝置只會這兩種;只在登入當下有效,錄下來事後破解沒有用;§6.5、§7.2)。`deny.toml` 禁止相關函式庫。(§7.2)
- **路徑穿越**:Storage Provider 單一收斂點 `LocalProvider::resolve()` —— `storage::clean_rel`、逐層比對名稱、符號連結的實際位置須在 root 內,開檔後再 `verify_opened`;另外**仍要**檢查 §6.3 `read` 權限,要送出內容時用 `storage::open_permitted` 對開啟的檔案檢查。**絕不**把使用者 path 直接拿去開檔 / 交給遠端 client。(§7.3)
- **SSRF**(連到使用者指定的主機,目前是 SMB):允許私網段(NAS 就在那裡),拒絕 loopback、link-local 與雲端 metadata;先解析、檢查 IP,再連到**那個 IP**(防 rebinding)。日後的 FTP/S3 照做,另驗 302 / 預簽名 URL 目標。(§7.3)
- **JWT / Token**:鎖定演算法(拒 `alg=none`、RS256→HS256 降級);token 放 **httpOnly + SameSite cookie**(非 `localStorage`)+ `Origin` 檢查防 CSRF;OAuth 驗 `state`、PKCE、`redirect_uri` 白名單,帳號連結要 `email_verified`;refresh 每次輪替 + 重放偵測。(§6.4)
- **預覽內容一律當不可信**:`X-Content-Type-Options: nosniff`、嚴格 CSP(raw 端點除 PDF 外都帶 `sandbox`,PDF 需要瀏覽器的檢視器;HTML/SVG 以 `text/plain` 送出);前端文字只以**文字節點**呈現,**絕不**用 `inner_html`;防 zip-slip、解壓 / 解碼炸彈(尺寸 / 像素上限)、文字與列目錄大小上限;`Content-Disposition` 過濾 CRLF。(§9.5)
- **外部程式(ffmpeg)**:只經 `transcode.rs` 的 `command()` 執行(移除 `config::SECRETS`、離開即終止);輸入一律是已開啟並驗證過的檔案,加 `-protocol_whitelist file` + `-format_whitelist`,否則 HLS / concat「影片」可讀取伺服器上的其他檔案。新增機密設定時要加進 `SECRETS`。用 GPU 需 `transcode` 權限,瀏覽器能播的不需要。(§9.9)PDF 只在 `pdf.rs` 的子程序(`draw-pdf`)裡解析,**絕不**在伺服器程序內呼叫 `hayro`:惡意檔案可用盡記憶體或永不結束。(§9.8)WebP 一律交給 `pdf.rs` 的子程序(`draw-picture`)解碼,**絕不**在伺服器程序內解:它的解碼器不受 `Limits` 約束,又相信檔案自己說的長度與長寬。圖片縮圖的記憶體在解碼前由檔頭算好(`thumbnail::needs`),所有正在解碼的合計 1 GiB;使用者圖片的縮圖一律走 `api/preview.rs` 的 `draw`,不要直接呼叫 `thumbnail::generate`。(§9.8)
- **重要操作前以 Passkey 確認**:新增會更改資料的端點時,列入 `server/tests/admin_passkey.rs` 的表:更改使用者、權限、儲存空間這類的,在檢查權限之後、做任何事之前呼叫 `p.require_fresh(&state)`;日常的(標籤、掃描等)不呼叫。(§6.4)
- **其他**:登入限流 + 鎖定、登入失敗訊息不可列舉;敏感操作寫 `audit_log`(與操作**同交易**:用 `db.write_tx(|c| ..)`,在同一個閉包內呼叫 `audit::log`);對外**通用錯誤碼**(`api/error.rs` 只把 `Error::Invalid/Conflict/Forbidden` 的訊息給使用者,`Db/Io/Internal` 一律 500 "internal error";例外:寫入時所指的對象剛被別人刪除(外鍵違反)回 404,作業系統或 NAS 不讓伺服器讀取檔案(`Io` 的 PermissionDenied)回 403),不外洩 SQL / stack / 檔案路徑。(§7.4, §7.5, §7.2)

## 開發慣例

- **PR 要小**:一個功能一個分支、一個 PR,不要把不相干的修正累積在同一個 PR。多個功能同時做時,一個 agent 負責一個功能與分支,最後各由一人 review、一人做安全稽核。
- **Cargo workspace**(根目錄 `Cargo.toml`;成員 `scanner` / `shared` / `server` / `web` / `e2e`,`default-members` 只含前三者)。CI 檢查:
  - `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo clippy -p filetag-web --target wasm32-unknown-unknown -- -D warnings`、`cargo test --workspace`
  - `web/`:`trunk build --release`(需 `rustup target add wasm32-unknown-unknown`)
  - 瀏覽器端到端:`e2e/`(真的 server 執行檔 + 建好的 `web/dist` + headless Chrome,`headless_chrome` crate);先 `cargo build -p filetag-server` 與 `trunk build`,再 `cargo test -p filetag-e2e`。CI 依測試程式自己列出的清單分成 4 份同時跑,新測試不必登記。缺前置條件時會略過,CI 設 `E2E_REQUIRED=1` 改為失敗。影片轉檔的測試需要 `ffmpeg`(以 `TRANSCODE=cpu` 執行,不需 GPU),同樣會略過;`FFMPEG_REQUIRED=1` 改為失敗。`server/tests/dead_mount.rs` 會掛載自己的檔案系統(FUSE,需要 root),沒有權限時略過;`FUSE_REQUIRED=1` 改為失敗。
  - PostgreSQL:設 `TEST_DATABASE_URL=postgres://…`(可建立資料庫的帳號)後 `cargo test -p filetag-server`,所有測試改在它上面執行(每個測試一個新資料庫 `ft_test_*`,不會自動刪除);`TEST_DATABASE_CA=<ca.pem>` 另測加密連線。PR 跑 18,`main` 跑 18 與 19;只支援 18 以上(`PG_OLDEST`)。
  - 依賴漏洞 / 供應鏈:`cargo deny check`(`deny.toml`:RustSec 漏洞 + 停止維護、只允許寬鬆授權、只准 crates.io 來源)與秘密掃描(gitleaks)都是 `ci` 的工作;security workflow 另外每週對 main 再跑一次 `cargo deny`
  - 觸發:只跑 PR(merge commit)與 main 的 push,不跑 feature 分支的 push;只改 `*.md` / `docs/` 的 PR 會略過建置工作,此外只改 `web/`、`e2e/`(`Cargo.toml` 除外)的略過 PostgreSQL、Windows、Docker 與 `cargo deny`;秘密掃描每個 PR 都跑;其餘與不認得的路徑一律全跑。唯一的必要檢查是 `ci`:新增工作要列入它的 `needs`,可略過時也要加進它的 `may_skip`。GitHub Actions 一律釘 commit SHA(`# vX` 註解供 Dependabot 更新)。
- **檔案 I/O 不可佔用資料庫連線**:`Place::open` 一建立就會碰磁碟,handler 一律走 `state.files(sid, |prov| ..)`(或查使用者路徑的 `state.stat_for(..)`,會先驗權限再碰磁碟),不要在 `db.read` / `db.write_tx` 裡呼叫;否則一個卡住的網路磁碟會拖垮整台伺服器。本機檔案以 `disk::Held` 保管(關閉也可能卡住),不要把裡面的 `File` 複製或取出來在 handler 裡關閉;外部程式只經 `transcode.rs` 的 `run()` 啟動。
- **會隨檔案庫變大的讀取要排隊**:handler 走 `api/tags.rs` 的 `searching`(整庫讀取)或 `listing`(平常很快的清單),不要直接 `state.db.read`;要好幾分鐘的(備份)用 `Db::read_apart`。(§7.4)
- **Server 模組分層**(層與層之間無循環依賴;同一層內可互相使用,如 `perm` 與 `auth`):`models`/`error` → `crypto`/`tls`/`config` → `db` → `database` → `disk` → `storage`/`perm`/`catalog`/`tags`/`search`/`auth`/`ingest`/`transcode`/`bundle` → `pdf` → `api` → `serve` → `main.rs`。store 函式是同步的、吃 `&Connection`;handler 透過 `state.db.read(|c| ..)` / `state.db.write_tx(|c| ..)`(spawn_blocking;`write_tx` = 整個閉包一筆交易,store 函式本身不開交易)呼叫,HTTP 走 `api/*.rs`。整合測試在 `server/tests/`(多數用 tower `oneshot`,不開 port;需要真正連線的在本機開 port,如 `connections.rs`、`smb.rs`);指令與正常停止的測試在 `commands.rs`(真正的執行檔)。
- **API 型別放 `shared/`**,前後端共用;改契約時兩邊一起編譯就會抓到不一致。新增給使用者看的錯誤訊息時,`web/src/util.rs` 的 `zh_error` 要一起加中文(filetag-web 的測試會讀伺服器原始碼檢查)。
- 本地跑全端:`(cd web && trunk build --release)` 後 `APP_MASTER_KEY=$(head -c32 /dev/urandom|base64) ADMIN_PASSWORD=… cargo run -p filetag-server`(預設提供 `web/dist`;不設 `ADMIN_PASSWORD` 會進入首次設定精靈);前端開發用 `cd web && trunk serve`(:5173,proxy `/api`→:8080),伺服器須以 `TRUST_PROXY=true` 啟動,否則 `Origin` 檢查會拒絕登入與所有變更。
- 部署:`Dockerfile`(預設 = Debian slim + ffmpeg + 靜態 musl 執行檔、非 root;`BASE=scratch` = 不含 ffmpeg 的小映像;base image 以 digest 釘選,release 以 `APT_STAMP` 重新安裝套件)+ `docker-compose.yml`(檔案庫以唯讀掛載);在 main 上的 commit 推 `vX.Y.Z` tag 由 `release.yml` 發佈執行檔與 GHCR 映像(`vX.Y.Z-rc1` 這類後綴 = 預覽版,不動 `latest`;其他寫法或不在 main 上的不發佈);建置前端的 trunk / wasm-bindgen / wasm-opt 由 `.github/install-trunk.sh` 釘版本與 SHA-256(升級 `wasm-bindgen` crate 時要一起改);在 Actions 頁手動執行 Release 是只建置不發佈的演練。CI 另有 Windows 建置/測試與 Docker 建置;完整建置時與 release 推送前,會以 `.github/image-test.sh` 實際啟動映像。
- 機密一律環境變數或金鑰檔,範本見 `.env.example`;**真實 `.env`、`*.db`、`database.json`、keyfile、`config.toml` 已被 `.gitignore` 擋下,勿提交**。
- 提交前確認沒有把密鑰 / 憑證 / 個資 / 內部路徑寫進任何檔案(本 repo 公開)。

## 里程碑 (§10)

M1 掃描器 → M2 DB/完整性 → M3 API+權限骨架 → M4 標籤 → M5 搜尋 → M6 驗證/權限 → M7 前端 → M8 預覽 → M9 多 Provider。
> 安全 / 並發基礎(WAL、FK 與串聯刪除、密鑰、路徑防護、權限中介層骨架)刻意前移至 **M2–M3**,讓後續端點建立在正確基礎上。

## 標籤建模備忘 (§5.10)

正交、可組合的維度 → 各自獨立成欄位(分面);純包含關係 → 同欄位的樹狀值。**每個欄位、每層只裝同一種東西**。例:`作品`(樹)+ `角色` / `場景`(放平),關聯改由「同資料夾多標籤(AND)」表達,而非把作品階層複製到每個欄位。完整使用建議與 v0.6 的分面 / 含繼承搜尋 / 標籤樹見 §5.12。

# 檔案標籤管理系統
**File Tag Management System — 系統設計文件 v0.6**

---

## v0.6 變更摘要

本版把整個系統改為 **Rust**,並依實際使用回饋完善分類(標籤)系統:

- **技術棧**:API Server 由 Go 改為 Rust(axum + rusqlite,SQLite 以 `bundled` 靜態連結);Web UI 由 React 改為 **Leptos**(Rust → WebAssembly,Trunk 建置)。前後端共用 `filetag-shared` crate 定義 API 型別,契約由編譯器檢查。掃描器同時是函式庫:Server 直接在背景執行緒呼叫,不再需要 `SCANNER_BIN` 子行程;CLI 仍可輸出 NDJSON。**單一寫者**、路徑約定、PRAGMA、遷移等原則不變(§2、§4、§7.1)。文中程式碼片段為設計示意,實作以 Rust 原始碼為準。
- **分類系統修正**:多選欄位在查閱 / 繼承時會完整顯示所有值(舊版只留一個);套用時以「值所屬欄位」為準,拒絕把 A 欄位的值掛到 B 欄位;欄位更新改為部分更新(改名不再意外關閉多選);同一父節點下值名稱唯一(不分大小寫);新增 DB trigger 守住單選與欄位一致性(§4.1);別名 API 回傳 id 以便刪除。
- **分類系統新功能**(§5.12):欄位說明、整棵標籤樹含使用次數(直接 / 含子分類)、跨欄位關鍵字找值(含麵包屑與別名)、搜尋分面(drill-down,樹狀上卷計數,含繼承模式時依「有效標籤」計數)、「含繼承」搜尋依最近覆蓋規則判定、列目錄直接顯示有效標籤、依路徑查有效標籤、資料夾自動封面(未指定時取資料夾內第一張圖片,沒有就取 PDF,再來是影片;NAS 上只有圖片;§5.7、§9.8)。
- **安全強化**:權限鏈與 missing 清掃的前綴比對改用 `substr(...)=` 精確比對,資料夾名稱含 `_` / `%` 不再被 LIKE 當萬用字元而誤授權;權限檢查前先把路徑做詞法正規化(`x/../Denied/` 無法繞過 deny);搜尋結果逐筆再驗 `read`;變更型請求檢查 `Origin`(SameSite 之外的 CSRF 縱深防禦);稽核與操作同交易;前端 CSP 以 inline script 的 SHA-256 雜湊組成,不需 `'unsafe-inline'`;預覽可依路徑讀取,不會為了「讀」而 materialize `files` 列。
- **資料庫可選 PostgreSQL**:SQLite 仍是預設;PostgreSQL 18 以上可取代它,之後也能互換。首次啟動改由網頁精靈設定(§2.4;SQL 的寫法與遷移見 §4.0、§4.4,連線與寫入見 §7.1)。

---

> 以下為先前各版當時的摘要;與現況不同之處,以正文為準。

## v0.5 變更摘要

本版納入一輪安全 / 效率 / 體驗強化:

- **安全**:新增 §6.4 驗證與授權強化(JWT 演算法鎖定 + 簽章金鑰納入密鑰管理、token 改 httpOnly+SameSite cookie + CSRF、OAuth `state` / PKCE / `email_verified` 帳號連結、refresh 輪替與重放偵測、授權提權防護);§7.3 補遠端來源 SSRF 防護;§7.2 補通用錯誤不外洩;§9.5 補 zip-slip / 解壓與解碼炸彈上限 / 渲染內容消毒。
- **效率**:§3.3 釐清非 materialize 資料夾大小;§5.4 新增多條件交集策略與快取重建收斂;§5.6 麵包屑批次祖先查詢;§7.1 補 WAL checkpoint;§9.8 縮圖快取淘汰。
- **體驗**:新增 §5.11 標籤治理與批次操作(批次貼標、合併、使用次數、未使用、刪除影響數與軟刪除);§8 補批次貼標、有效權限解釋、掃描進度 / 取消、搜尋分面計數端點。
- **附錄 A**:線上執行遊戲可行性探討(Unity / Unreal / RPG Maker 等)。

---

## v0.4 變更摘要

本版納入一輪設計改良,補強正確性、效能、安全與既有缺口:

- **正確性**:局部掃描的 missing 清掃改限定在掃描 path 前綴內(§3.4);`allow_multi` 補上 DB 層保險(§4.1);新增 §4.4 Schema 版本與遷移(`PRAGMA user_version`)。
- **效能**:標籤文字搜尋導入 FTS5 / trigram,避免 `LIKE '%詞%'` 全表掃描(§5.5)。
- **安全**:新增 §7.4 登入限流 / 鎖定、§7.5 稽核紀錄(`audit_log` 表,§4.1)。
- **功能 / 體驗**:搜尋新增「含繼承」可選模式(§5.7),並規劃布林 / 群組查詢(§8.7)。
- **預覽**:新增 §9.8 縮圖產生流程(影片 / PDF / on-demand)。
- **規模**:§7.1 補上單寫者吞吐天花板與水平擴展說明。

---

## v0.3 變更摘要

本版依使用情境補上兩塊內容:

- **新增 §5.10「標籤建模範例」**:示範以**分面(各自欄位)**建模 作品 / 角色 / 場景——正交軸各自成欄位、純包含關係才用樹,並避免在同一父節點下混入不同類型的子節點(§5.10)。
- **新增 §9「檔案線上檢視」**:沿用既有取檔 / 權限 / 路徑防護,定義照片、文字、聲音、影片、Microsoft 365 / Office、PDF、壓縮檔的預覽處理、HTTP Range 串流、安全規範與 API 端點(§9);原「開發里程碑」順延為 §10,並新增 M8 檔案檢視里程碑。

---

## v0.2 變更摘要

本版整併了一輪設計檢視中「會實際踩雷」的六個項目,主要變動如下:

- **寫入分工釐清**:掃描器不再直接寫資料庫,改為輸出 NDJSON,**Go 為 SQLite 的唯一寫者**(§2、§3.4、§7.1)。
- **Schema 完整性**:`files` 新增 `UNIQUE(storage_id, path)`、各表補上 `ON DELETE CASCADE`、新增 `groups` / `user_groups`、`permissions` 改綁 principal(§4)。
- **解除「即時列表 vs 可貼標檔案」矛盾**:`files` 列採 lazy materialize,標籤繼承改以 **path 推算祖先**(§4.2、§5.9)。
- **權限解析明確化**:改為「最具體層級優先、deny 優先、逐 action 判定」的演算法,並以單一查詢完成(§6.3)。
- **新增第 7 節「並發與安全」**:資料庫並發模型、密鑰管理、路徑穿越防護。
- **API 調整**:新增 by-path 貼標端點、群組管理端點,並補上列表端點的通用約定(§8)。
- **里程碑調整**:安全與並發基礎工作前移至 M2–M3(§10)。

---

## 目錄

1. [專案概述](#1-專案概述)
2. [系統架構](#2-系統架構)
3. [掃描器設計（Rust）](#3-掃描器設計rust)
4. [資料庫設計](#4-資料庫設計)
5. [標籤系統設計](#5-標籤系統設計)
6. [驗證與權限系統](#6-驗證與權限系統)
7. [並發與安全](#7-並發與安全)
8. [API 端點規劃](#8-api-端點規劃)
9. [檔案線上檢視](#9-檔案線上檢視preview)
10. [開發里程碑](#10-開發里程碑)
11. [附錄 A — 線上執行遊戲可行性探討](#附錄-a--線上執行遊戲可行性探討)

---

## 1. 專案概述

本系統是一套本地優先的檔案管理平台,類似 Alist 的檔案瀏覽體驗,核心差異在於提供結構化的標籤分類系統。使用者可自訂欄位種類與欄位值,對資料夾與檔案套用多維度標籤,並透過標籤進行快速搜尋。

### 1.1 設計目標

- 支援多人使用,具備細粒度的權限控管
- 標籤結構完全由使用者自訂,無預設欄位
- 支援多種儲存來源,架構預留擴充空間
- 跨平台支援 Windows 與 Linux
- 開源專案,任何人可自行部署

### 1.2 技術棧

| 模組 | 語言 / 技術 | 理由 |
|------|-------------|------|
| 檔案掃描器 | Rust | 大量 I/O、效能敏感,邊界案例處理 |
| API Server | Rust(axum;rusqlite、tokio-postgres) | 網路服務、並發處理;與掃描器同語言、單一執行檔 |
| Web UI | Rust(Leptos → WebAssembly) | 互動式檔案瀏覽與標籤管理;與後端共用 API 型別 |
| 資料庫 | SQLite(預設)或 PostgreSQL 18+ | SQLite 輕量、單一檔案、不需伺服器;PostgreSQL 給已有資料庫伺服器的環境(§2.4) |

> **寫入模型**:資料庫由 **API Server 單一進程**負責所有寫入,掃描器僅產生資料供 Server 攝入(見 §7.1)。rusqlite 以 `bundled` 靜態連結 SQLite(含 FTS5),跨平台散布只需一個執行檔加前端靜態檔。

---

## 2. 系統架構

### 2.1 整體架構圖

```
┌─────────────────────────────────────┐
│      Leptos 前端 (WebAssembly)      │
│   檔案瀏覽 / 標籤管理 / 搜尋        │
└─────────────┬───────────────────────┘
              │ HTTP / REST API
┌─────────────▼───────────────────────┐
│        Rust API Server (axum)       │
│  ┌──────────────┐ ┌───────────────┐ │
│  │  檔案路由     │ │   標籤路由    │ │
│  └──────┬───────┘ └───────┬───────┘ │
│         └────────┬────────┘         │
│  ┌──────────────▼───────────────┐   │
│  │   Storage Provider 抽象層    │   │
│  │  Local、SMB(FTP / S3 預留)   │   │
│  └──────────────────────────────┘   │
└─────────────┬───────────────────────┘
              │  Server = 資料庫唯一寫者
       ┌──────▼─────┐   FileRecord    ┌───────────────┐
       │ SQLite 或  │◄─ 由 Server 攝入 ─│  Rust Scanner │
       │ PostgreSQL │  (函式庫/NDJSON) │  (不碰 DB)    │
       └────────────┘                 └───────────────┘
```

掃描器**不直接寫資料庫**:它只交出掃描到的記錄,由 API Server 以單一寫者身分批次攝入(詳見 §7.1)。這讓資料庫的寫入路徑只有一條,避免跨進程同時寫入造成鎖競爭。

### 2.2 Storage Provider 抽象層

參考 Alist 的插件式設計:HTTP 層不需要知道檔案來自哪種儲存,只透過統一介面操作。各 Provider 自己處理連線、路徑規則與下載連結,並在所有吃 `path` 的方法中強制做**路徑穿越防護**(見 §7.3)。

```rust
trait Provider {
    fn list_dir(&self, rel: &str) -> Result<Vec<FileInfo>>;    // 即時列目錄
    fn stat(&self, rel: &str) -> Result<FileInfo>;
    fn open(&self, rel: &str) -> Result<(Content, FileInfo)>;  // 可 seek,供 Range 使用;本機檔案或遠端的 Read + Seek
    fn link(&self, rel: &str) -> Result<Option<String>>;       // 雲端直連(302);None = 由 Server 代理
    fn entries(&self, rel: &str) -> Result<HashMap<String, Option<bool>>>; // 名稱與是否為資料夾,供確認遺失
    fn local_path(&self, rel: &str) -> Result<Option<PathBuf>>;            // 供掃描器走訪本地磁碟;None = 改用 list_dir
}
```

支援的 Provider 類型:

| 類型 | 說明 |
|------|------|
| `local` | 本地磁碟 |
| `smb` | NAS 的網路分享（SMB 2 / 3），見下 |
| `ftp` | FTP 伺服器（預留）|
| `s3` | S3 相容物件儲存（預留）|

`storage::Place` 描述一個儲存空間在哪裡(本機的資料夾,或 `Shares` 保管的連線),`open()` 由它建立 provider;新的類型加在這裡。

**`smb`**(`storage/smb.rs`,純 Rust 的 `smb2` crate):

- 設定(位址、連接埠、分享、資料夾、帳號、網域)只有系統層級的 `manage` 能新增與修改,完整內容也只給他們看;`root_path` 存成 `smb://位址[:連接埠]/分享/資料夾` 供顯示,該儲存空間的 `manage` 看得到,不含帳號。密碼加密存放(§7.2),不會由 API 傳回;換了位址、連接埠、帳號或網域就必須重新輸入,否則能改設定的人可以讓伺服器把密碼用在自己的機器上。
- **只讀取**,沒有任何寫入的呼叫。以 NTLM 登入;NAS 支援 SMB 3 加密就全程加密,否則至少簽章。拒絕 SMB 1 與訪客連線,不跟隨 DFS 轉介。
- 每個儲存空間一條連線,用到時才建立,斷了就重連一次。讀取的名額與縮圖的上限和本機磁碟是同一套(`disk.rs`,§7.4),所以連不上的 NAS 不會占住其他儲存空間要用的執行緒。連線最多等 5 秒(建立完成最多 20 秒)、每個回應 15 秒(NAS 同時還在回應別的要求,或一直說「處理中」,也不延長),都短於 §7.4 的 30 秒,而且每一步結束(得到回應或放棄)就重新起算,因此使用者看到的是連不上 NAS 的原因,而不是「磁碟沒有回應」。等不到一個回應時,無法分辨是整台 NAS 還是只有那個檔案卡住,一律視為連不上,其他檔案也要等下面的 10 秒。失敗後 10 秒內(帳號或密碼被拒絕則 5 分鐘,以免帳號被 NAS 鎖定)直接回覆原因,不再嘗試。修改設定會立即重試。
- **NAS 的回應視為不可信**(它可能被入侵,或是有 `manage` 的人指向的任意主機)。列資料夾不用 `smb2` 內建的讀取器,而是自己送出 QUERY_DIRECTORY:每次最多要 64 KiB,回應超過要求的大小、項目互相重疊、名稱超出回應或伸進下一筆的,一律不解析,該資料夾回報「內容不合理」(`storage/smb.rs` 的 `sound`)。否則一個回應就能讓 `smb2` 配置數 GB 的名稱,整台伺服器隨之結束。通過檢查後才累計每個資料夾 50 萬筆、256 MiB 的上限。其餘回應(讀取、查詢、登入)沒有這種放大,最多是一個訊框的大小(`smb2` 的上限 16 MiB)。
- 掃描改以 `list_dir` 逐層走訪。連不上、分享不見了,或分享變成空的(NAS 的磁碟沒掛載)時,整個掃描失敗、不標記遺失,和本機磁碟一樣(§8.10);個別資料夾讀不到則列為「無法讀取」(§3.4)。
- **影片不能由伺服器轉檔**(§9.9),影片與 PDF 也沒有縮圖(§9.8):外部程式只接受已開啟的本機檔案。瀏覽器能播的影片不受影響,其他的只能下載。

### 2.3 混合儲存模式

本系統採混合模式——標籤與 metadata 持久化建索引,檔案列表即時抓取:

| 資料 | 策略 | 說明 |
|------|------|------|
| 標籤 / 欄位 | 持久化索引 | 存資料庫,搜尋的核心 |
| 檔案與資料夾 metadata | 持久化索引 | 路徑、檔案大小、修改時間、封面;掃描或貼標時建立 |
| 檔案列表 | 即時抓取 | 進入資料夾才即時列目錄（像 Alist）|
| 檔案下載 | 代理 / 直連 | 本地磁碟與 NAS 由 Server 代理;雲端來源(預留)以 `link()` 回傳 302。資料夾與多個項目打包成 ZIP 下載(§9.10)|

這樣標籤搜尋有索引的速度,又不需要為了顯示檔案列表預先掃描並儲存所有檔案,子內容多時也不會讓資料庫膨脹。

> **`files` 列的存在條件**:正因為列表是即時抓取,`files` 表**只存「真正需要被記住的項目」**——即「被掃描過 **或** 曾被貼標 **或** 設過縮圖 **或** 被指派過權限」的項目。其餘檔案不進 DB,要對它操作時再 lazy materialize(見 §5.9)。

### 2.4 資料庫的選擇、首次設定與搬移

SQLite(一個檔案)是預設。也可以把**全部**資料放在 PostgreSQL 18 以上(編碼須為 UTF8);兩者功能相同。更舊的拒絕連線(`db.rs` 的 `PG_OLDEST`)。縮圖快取、每日備份與金鑰檔不在資料庫裡,位置不變。

**啟動時用哪一個**(`database.rs` 的 `configured`),由上而下取第一個有的:

1. `DATABASE_URL`:PostgreSQL。設了它,網頁上就不能更換。
2. `<DATA_DIR>/database.json`:先前在網頁上選的 PostgreSQL(權限 0600,密碼以主金鑰加密)。選 SQLite 時沒有這個檔案。
3. SQLite 檔案 `DB_PATH`(預設 `<DATA_DIR>/filetag.db`)已存在,或設了 `DB_PATH` / `ADMIN_PASSWORD`。
4. 以上皆無:這是新的伺服器,由網頁詢問(下述)。

PostgreSQL 連不上時會重試 60 秒(開機或 Docker Compose 時,資料庫常比較晚就緒),之後才以錯誤結束。憑證或加密方式不合時不重試,因為再試也一樣。

**首次設定**:伺服器只提供網頁與 `/api/setup*`、`/api/health`,其他 API 一律回 `503`。畫面會詢問資料庫與第一個管理員(選到已有資料的資料庫時不需要),並要求輸入**設定碼**:每次啟動重新產生,只印在伺服器的終端機(stderr,Docker 為 `docker compose logs`),證明設定的人看得到伺服器的輸出。完成後立即可用,不必重新啟動。之後系統管理員在 https 網址建立第一個 Passkey 時,就開始只能用 Passkey 登入(§6.5;以 `ADMIN_PASSWORD` 建立的也一樣)。

**由系統建立資料庫**:選 PostgreSQL 時可以給一個現成的空資料庫與帳號,或提供管理者帳號(superuser,或同時有 `CREATEROLE` 與 `CREATEDB`)由系統建立:

- 新帳號只能登入,是新資料庫的擁有者;其他帳號不能連到這個資料庫。
- 密碼為隨機產生,以 SCRAM 雜湊送出,不會出現在資料庫伺服器的紀錄裡。
- 管理者密碼只用在這一次,不寫入檔案、紀錄或稽核。
- 同名的帳號或資料庫已存在時拒絕;中途失敗會把已建立的移除。

現成的資料庫請以該帳號為擁有者(`CREATE DATABASE … OWNER …`;其他帳號預設不能在 `public` 建立資料表)。裡面已有別的程式的資料表時會拒絕使用。

**之後搬移**(管理 → 資料庫,系統管理員,需再次輸入密碼;只能用 Passkey 登入時改為以 Passkey 確認,§6.4):SQLite ↔ PostgreSQL,或搬到另一個 PostgreSQL。

1. 有掃描在執行時拒絕,請先取消。
2. 先試連新的資料庫,再鎖住寫入(讀取照常;需要寫入的請求立刻回 `503`,不等待),在同一個時間點的快照上把所有資料表複製到空的新資料庫(`transfer.rs`),一筆交易,並核對每張表的筆數。`tag_rules` 的編號從原資料庫發到的地方接著編(§4.1 的 id 不重用,複製、匯出與 PostgreSQL 的每日備份都一樣);其他資料表從現有最大的 id 接著編。
3. 寫入稽核(`database.move`)、更新 `database.json`,把之後的請求交給新的資料庫;登入狀態不受影響。
4. 任何一步失敗都維持原狀,原因顯示在畫面上;已複製或建立的東西會移除,可以直接再試。

舊資料庫保留不動,也不會再寫入。搬回 SQLite 時,若已有舊檔案,連同 `-wal`、`-shm` 改名為 `filetag.db.old-<時間>`。

**第一次以 `DATABASE_URL` 啟動**:PostgreSQL 是空的時,先把到目前為止使用的資料庫複製過去,舊的保留:有 `database.json` 就是它指向的 PostgreSQL,否則是 `DB_PATH` 的檔案。讀不到舊的,或設了 `DB_PATH` 但沒有這個檔案(例如還原時打錯路徑)就拒絕啟動,以免網站看起來像是全部清空了;沒設 `DB_PATH` 且預設的檔案不存在,則是全新的網站。

**匯出**:`filetag-server export-database <檔案>` 把使用中的資料庫寫成一個完整的新 SQLite 檔案,伺服器執行中也可以;不覆寫既有檔案。寫入期間的暫存檔(`<檔案>.tmp`)一開始就只有擁有者能讀,失敗時會刪除。它與 `recover-admin` 只使用版本相符的資料庫(SQLite 與 PostgreSQL 皆同),不會替它升級,版本不符時什麼都不改就結束:舊版的伺服器可能還在用它。所以升級前的匯出要用舊版的執行檔。

| 情況 | 做法 |
|---|---|
| 從 `DATABASE_URL` 換回 SQLite(沒有 `database.json` 時)| 停止伺服器 → `export-database <DATA_DIR>/filetag-new.db` → 拿掉 `DATABASE_URL`、設 `DB_PATH` 為該檔案 → 啟動。沒有舊的 `filetag.db`(及 `-wal`、`-shm`)時,直接匯出成這個名稱就不需要 `DB_PATH` |
| 把備份還原到 PostgreSQL | 停止伺服器 → 建立新的空資料庫 → 移走 `database.json`(若有)→ 以 `DATABASE_URL` 指向它、`DB_PATH` 指向備份,啟動一次 → 之後可拿掉 `DB_PATH` |
| 網頁上選的 PostgreSQL 壞了,改用備份 | 停止伺服器 → 移走 `database.json` 與舊的 `filetag.db*` → 把備份複製成 `filetag.db` → 啟動;需要時再從網頁搬移 |

備份裡的兩步驟驗證密鑰以主金鑰加密,還原時需要同一把主金鑰(§7.2)。Docker 的還原步驟見 README。

**限制**

- 一個資料庫只能給一台伺服器使用(工作階段層級的 advisory lock);重新啟動時,新的程序最多等前一個 10 秒。
- 必須直接連線,不能經過 transaction 模式的連線池(PgBouncer 等):鎖、連線設定與 prepared statement 都屬於連線。
- 路徑超過 2600 位元組的項目無法存入 PostgreSQL(索引單列的上限):掃描時略過並在紀錄中警告;搬移時若遇到則中止。
- 只支援 PostgreSQL 18 以上,不論是否加密;加密連線的設定見 §7.2。

---

## 3. 掃描器設計（Rust）

### 3.1 掃描範圍限制

掃描器的指令(CLI)提供兩種方式指定掃描目標:

- **設定檔模式**:讀取 `config.toml`,直接使用設定的路徑
- **互動模式**:自動偵測可用磁碟 / 掛載點,列出清單讓使用者選擇

也可以用 `filetag-scanner scan --root <路徑>` 直接掃描一個資料夾。以下只適用於 CLI;Server 以函式庫呼叫掃描器,範圍與排除規則取自儲存空間的設定(§8.10)。

啟動邏輯:

```
程式啟動
  ├─ 有 config.toml？
  │     ├─ 有 → 直接使用設定目標
  │     └─ 沒有 → 進入互動模式
  └─ 互動模式
        ├─ Windows：偵測磁碟代號 + GetDriveType()
        ├─ Linux：讀取 /proc/mounts
        └─ 確認後儲存 config.toml（下次免選）
```

`config.toml` 範例:

```toml
[scan]
targets = [
  "E:\\",                    # Windows 外接碟
  "/media/john/MyDrive"      # Linux 掛載點
]

[scan.limits]
max_depth = 10
skip_hidden = true
max_path_length = 32767
```

### 3.2 已知邊界案例處理

| 問題 | 說明 | 處理方式 |
|------|------|----------|
| 路徑超過 260 字元 | Windows NTFS MAX_PATH 限制 | 使用 `\\?\` 前綴繞過 |
| 全形路徑分隔符 | 全形斜線 ／（U+FF0F） | 視為檔名中的一般字元,**原樣保留** |
| 符號連結（symlink） | 可能造成無限迴圈 | 不跟隨;CLI 加上 `--follow-symlinks` 時跟隨,偵測到循環則跳過 |
| 權限不足 | 無法讀取的資料夾 | 警告並列入 `WalkReport.unread`,繼續掃描;掃描的根目錄本身無法讀取則是錯誤(CLI 以結束碼 1 結束) |
| 沒有建立時間 | 發佈的 Linux 執行檔與 Docker 映像(musl)取不到,與檔案系統無關;自行以 gnu 目標編譯時,ext4 等檔案系統可以取得。NAS(SMB)的掃描不讀取 | 存為 `NULL`,不報錯 |
| Windows 保留名稱 | `CON`、`PRN`、`NUL` 等 | 在 Windows 上略過並警告;其他系統上是一般名稱 |

> **路徑輸出格式**:掃描器輸出的 `path` 一律正規化為**正斜線、相對於 root、目錄結尾帶 `/`**(見 §4.0)。Windows 的反斜線在此統一轉換,避免後續查詢與驗證對不上。

### 3.3 資料夾大小計算（未實作）

資料夾的 `size_bytes` 一律為 `NULL`,介面不顯示資料夾大小。

預定的做法:掃描後在背景計算已 materialize 的資料夾(§5.9)並存入 `size_bytes`;其餘資料夾在進入時才計算,不為了顯示大小而把全部子項目寫進資料庫。

### 3.4 輸出格式與增量掃描

掃描器逐筆交出記錄:Server 以函式庫方式在背景執行緒呼叫,CLI 則以 **NDJSON**(每行一筆 JSON 記錄)輸出至 stdout,供其他工具使用。再大的磁碟,Server 也不必把整份結果載入記憶體。

每筆記錄包含:`path`、`is_dir`、`size_bytes`、`modified_at_fs`、`created_at_fs`(取不到的為 `null`)。設定檔與互動模式可能有多個目標,因此每行開頭另有 `root`:該筆 `path` 所屬的目標,與設定檔裡寫的相同。

Server 端的攝入與「外部刪除偵測」流程:

```
1. 記下 scan_start 時間戳
2. 逐筆接收記錄 → 批次 UPSERT 進 files(見 §7.1)
   - 命中既有列 → 更新 metadata,path_status = 'ok',last_scanned = scan_start
   - 新項目     → 插入,同一筆交易內套用自動貼標籤規則(§5.13)
3. 走訪完成後,找出**本次掃描範圍內**(該 storage 且 path 落在掃描根前綴下)
   沒被碰到的列(last_scanned 為 NULL 或 <> scan_start;時鐘曾經超前時會比它晚),
   到磁碟確認:確實不在,才標記 path_status = 'missing';
   原為 missing 而其實在的,恢復為 'ok'
```

這同時讓**全掃與增量掃描共用同一條攝入路徑**。

- **先確認再標記**(`ingest::wrong`,不佔用資料庫連線):沒被碰到的列只是候選,其中包含只因貼標等操作而建立的列。因此儲存空間內的符號連結(掃描器不跟隨)與其下的項目不會被誤判,它們與被排除的項目原為 missing 時(例如上層資料夾剛重新連結)也會恢復。確認時每個資料夾只列一次,名稱不在清單裡就是不在:不分大小寫的磁碟對舊的寫法也會回答「有」。
- **掃描某個資料夾時**,該資料夾與其上層的列一併恢復為 `'ok'`。
- **經由符號連結到達的資料夾不能掃描**(`FileInfo.real` 有值即回 400,`run_scan` 開始時再檢查一次;重新連結到這種資料夾時不接著掃描):走訪會從連結所指的位置開始,把那裡被拒絕的名稱記在連結之下,給搜尋與規則使用。舊版這樣掃描過的列,以及掃描之後資料夾才被換成連結的列,由下一次涵蓋它們的完整走訪處理(`ingest::drop_linked`):沒有標籤、封面或權限規則的刪除,其餘的 `last_scanned` 改回 NULL,規則就不再涵蓋;被掃描設定排除的路徑不在此列。NAS 不跟隨連結,不受影響。
- **走訪中被換成符號連結的資料夾不走訪**(`scan::open_folder`):能寫入磁碟的人可以在「確認是資料夾」與「讀取內容」之間,把它或它的上層換成連結,讓別處(甚至儲存空間之外)的名稱記在這個路徑下。Linux 開啟資料夾後只讀取開啟的那一個(`/proc/self/fd`),子資料夾也從它開啟並核對是同一個項目;其他系統開啟後再比對實際路徑,有人在這之間換回去時擋不住(同 §7.3 第 5 點)。不符的資料夾列入「無法讀取」,因此不清掃。伺服器另外要求掃描起點就是剛才確認過、沒有連結的那個位置(`ScanOptions.exact_root`),否則掃描失敗。

> **範圍限定**:missing 清掃**必須**侷限於本次掃描的 path 前綴內(全掃時前綴即 root,行為不變)。否則只重掃某子目錄時,前綴外的舊列會因 `last_scanned` 過舊而被全部當成候選。查詢條件為 `substr(path, 1, length(:scan_root)) = :scan_root`(不用 LIKE:資料夾名稱裡的 `_`、`%` 會變成萬用字元)。

> 存不進資料庫的項目(PostgreSQL 的路徑長度上限,§2.4)不計入處理數,而與讀不到的地方一起計入 `unread`。

---

## 4. 資料庫設計

### 4.0 路徑與完整性約定

整個 schema 建立在四個前提上,實作前務必先確立:

1. **路徑格式**:`files.path` 一律為**相對 root 的正斜線路徑,目錄結尾帶 `/`**(例如 `Projects/GameA/`)。後續大量的前綴比對(`substr(path, 1, length(?)) = ?`)都依賴這個約定。
2. **外鍵預設是關的**:SQLite 的 `PRAGMA foreign_keys` 預設 **OFF**,且為**每條連線**設定、不能在交易中切換。所有連線都必須執行 `PRAGMA foreign_keys = ON`,否則下方所有 `REFERENCES` / `ON DELETE CASCADE` 形同註解。
3. **WAL 模式**:寫入連線採 `journal_mode = WAL`,讓讀者在寫入時不被阻塞(見 §7.1)。
4. **兩種資料庫,一份 SQL**:SQL 只寫一次,用 SQLite 與 PostgreSQL 都接受的寫法(規則在 `db/sql.rs` 開頭),兩邊結果必須相同。

第 2、3 點只與 SQLite 有關;PostgreSQL 的外鍵一律有效,讀寫本來就互不阻塞。

剩下的差異集中在 `db/sql.rs`(與 rusqlite 相同形狀的介面)與 `db/pg.rs`,其他程式碼不需要知道用的是哪一種:

| 主題 | 做法 |
|---|---|
| 語法 | `pg::translate` 把 `?` 換成 `$1`、`CURRENT_TIMESTAMP` 換成 `utc_now()`、`LIKE` 換成 `ILIKE`、`lower()` 換成只處理 ASCII 字母的 `ascii_lower()`,使意義與 SQLite 相同 |
| 要自己注意的 | 寫 `IS NOT DISTINCT FROM ?`(不是 `IS ?`)、`TRUE` / `FALSE`(不是 1 / 0)、`ON CONFLICT DO NOTHING`(不是 `OR IGNORE`),`FROM` 裡的子查詢要取名 |
| 新列的 id | `c.insert(..)`(PostgreSQL 為 `RETURNING id`),沒有 `last_insert_rowid` |
| 大量寫入 | `c.execute_many(..)`:PostgreSQL 一次送出整批,不逐列等待來回 |
| 排序與比較 | PostgreSQL 的文字欄位為 `COLLATE "C"`(依碼位),時間同樣存 UTC 文字 |
| 錯誤 | 兩者都轉成 rusqlite 的錯誤型別 |

### 4.1 完整 Schema

以下為 SQLite 的寫法。PostgreSQL 的在 `server/src/db/postgres/`,資料表與欄位完全相同(`INTEGER` → `BIGINT`,`DATETIME` → `TEXT`),只少了 §5.5 的全文索引;有測試核對沒有遺漏。

#### `storage_providers` — 儲存來源

```sql
CREATE TABLE storage_providers (
  id           INTEGER PRIMARY KEY,
  name         TEXT NOT NULL,
  type         TEXT NOT NULL,   -- 'local'、'smb'('ftp'、's3' 預留)
  root_path    TEXT NOT NULL,   -- 根路徑,換碟時只改這裡
  config       TEXT,            -- JSON:掃描設定(§8.10);smb 的連線設定,密碼加密(§7.2)
  created_at   DATETIME DEFAULT CURRENT_TIMESTAMP,
  last_scan_at TEXT             -- 上次完成全掃的時間(遷移 0004)
);
```

#### `files` — 檔案與資料夾

`path` 存相對於 `storage_providers.root_path` 的路徑,換碟時只需更新 `root_path`,所有標籤自動跟著走。`UNIQUE(storage_id, path)` 是 upsert 攝入、貼標 materialize、權限/繼承前綴比對的共同前提。

```sql
CREATE TABLE files (
  id              INTEGER PRIMARY KEY,
  storage_id      INTEGER NOT NULL REFERENCES storage_providers(id) ON DELETE CASCADE,
  path            TEXT NOT NULL,     -- 相對路徑,正斜線,目錄結尾帶 /
  is_dir          BOOLEAN DEFAULT FALSE,
  parent_id       INTEGER REFERENCES files(id) ON DELETE CASCADE,
  thumbnail_path  TEXT,              -- 指定的封面:'file:<檔案的 files.id>'
  path_status     TEXT DEFAULT 'ok', -- 'ok' | 'missing'（掃描後標記）

  -- 檔案元資料（不支援的平台存 NULL）
  size_bytes      INTEGER,           -- 資料夾為 NULL(§3.3)
  created_at_fs   DATETIME,
  modified_at_fs  DATETIME,

  -- 系統欄位
  last_scanned    DATETIME,          -- 最近一次看到它的掃描的開始時間
  created_at      DATETIME DEFAULT CURRENT_TIMESTAMP, -- 由掃描建立的列:該次掃描的開始時間

  UNIQUE (storage_id, path)
);

CREATE INDEX idx_files_parent    ON files(parent_id);
CREATE INDEX idx_files_missing   ON files(storage_id, path) WHERE path_status = 'missing';     -- 遷移 0007
CREATE INDEX idx_files_thumbnail ON files(thumbnail_path) WHERE thumbnail_path IS NOT NULL;    -- 遷移 0009
```

> `parent_id` 目前沒有使用:掃描與貼標都不填,一律為 `NULL`。**祖先關係一律以 `path` 推算**(見 §4.2 / §5.9)。

#### `field_types` — 欄位種類

```sql
CREATE TABLE field_types (
  id          INTEGER PRIMARY KEY,
  name        TEXT NOT NULL,          -- 使用者自訂欄位名稱
  allow_multi BOOLEAN DEFAULT FALSE,  -- 是否可複選
  created_at  DATETIME DEFAULT CURRENT_TIMESTAMP,
  description TEXT NOT NULL DEFAULT ''  -- 欄位說明(遷移 0003)
);
```

> `allow_multi = FALSE` 的單選限制**無法由 PK 約束**(三欄複合 PK 仍允許同一 file + field_type 配多個 value),由應用層在套用時先清掉舊值;將 `allow_multi` 由 TRUE 改為 FALSE 時也須先驗證既有資料。**DB 層另有保險**(遷移 0003):`file_fields` 的 `BEFORE INSERT` trigger 擋下單選欄位的第二個值(`file_fields_single_value`),以及不屬於該欄位的值(`file_fields_type_match`)。以上為 SQLite 的名稱;PostgreSQL 以一個 trigger `file_fields_check`(`postgres/0009_init.sql`)做同樣的兩項檢查。

#### `field_values` — 欄位值（樹狀,最多 32 層）

```sql
CREATE TABLE field_values (
  id            INTEGER PRIMARY KEY,
  field_type_id INTEGER NOT NULL REFERENCES field_types(id) ON DELETE CASCADE,
  parent_id     INTEGER REFERENCES field_values(id) ON DELETE CASCADE,  -- NULL = 根節點
  value         TEXT NOT NULL,
  path          TEXT NOT NULL,   -- Materialized Path,例如 /1/3/5/
  created_at    DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX idx_field_values_path      ON field_values(path);
CREATE INDEX idx_field_values_type      ON field_values(field_type_id);
CREATE INDEX idx_field_values_parent    ON field_values(field_type_id, parent_id, value);  -- 遷移 0003
CREATE INDEX idx_field_values_parent_id ON field_values(parent_id);                        -- 遷移 0009
```

#### `file_fields` — 檔案套用的欄位值

標籤只存在**直接套用的節點**,子內容完全不寫入記錄。繼承在查詢時動態計算,不預先寫入每一筆,避免 `file_fields` 隨子內容膨脹。

```sql
CREATE TABLE file_fields (
  file_id         INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  field_type_id   INTEGER NOT NULL REFERENCES field_types(id) ON DELETE CASCADE,
  field_value_id  INTEGER NOT NULL REFERENCES field_values(id) ON DELETE CASCADE,
  by_rule         BOOLEAN NOT NULL DEFAULT FALSE,   -- 由規則貼上,不是人貼的(§5.13)
  PRIMARY KEY (file_id, field_type_id, field_value_id)
);

CREATE INDEX idx_file_fields_value ON file_fields(field_value_id);
```

#### `tag_rules` — 自動貼標籤規則(見 §5.13)

```sql
CREATE TABLE tag_rules (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,   -- 不重用(搬移資料庫後也是,§2.4):舊頁面上的 id 不會指到別條規則
  user_id        INTEGER REFERENCES users(id) ON DELETE SET NULL,              -- 建立者;NULL 時規則停擺
  storage_id     INTEGER REFERENCES storage_providers(id) ON DELETE CASCADE,   -- NULL = 所有儲存空間
  folder         TEXT NOT NULL,      -- 只限此資料夾底下;'' = 不限
  on_files       BOOLEAN NOT NULL,
  on_folders     BOOLEAN NOT NULL,
  name_test      TEXT NOT NULL,      -- contains / starts_with / ends_with / extension
  text           TEXT NOT NULL,
  field_value_id INTEGER NOT NULL REFERENCES field_values(id) ON DELETE CASCADE,
  created_at     DATETIME DEFAULT CURRENT_TIMESTAMP
);
```

#### `field_value_aliases` — 標籤別名

```sql
CREATE TABLE field_value_aliases (
  id             INTEGER PRIMARY KEY,
  field_value_id INTEGER NOT NULL REFERENCES field_values(id) ON DELETE CASCADE,
  alias          TEXT NOT NULL,
  created_at     DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX idx_aliases_field_value ON field_value_aliases(field_value_id);
CREATE INDEX idx_aliases_alias ON field_value_aliases(alias);
```

#### 使用者、群組與驗證相關

```sql
CREATE TABLE users (
  id            INTEGER PRIMARY KEY,
  username      TEXT NOT NULL UNIQUE,
  email         TEXT NOT NULL UNIQUE,
  password_hash TEXT NOT NULL,        -- bcrypt
  is_active     BOOLEAN DEFAULT TRUE,
  created_at    DATETIME DEFAULT CURRENT_TIMESTAMP,
  session_epoch INTEGER NOT NULL DEFAULT 0  -- 撤銷登入時 +1(§6.4,遷移 0005)
);

CREATE TABLE groups (
  id         INTEGER PRIMARY KEY,
  name       TEXT NOT NULL UNIQUE,
  created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE user_groups (
  user_id  INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
  PRIMARY KEY (user_id, group_id)
);

CREATE TABLE user_oauth (
  id          INTEGER PRIMARY KEY,
  user_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  provider    TEXT NOT NULL,   -- 'github', 'google'
  provider_id TEXT NOT NULL,
  created_at  DATETIME DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(provider, provider_id)
);

CREATE TABLE user_2fa (
  id          INTEGER PRIMARY KEY,
  user_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  totp_secret TEXT,            -- 加密存(AES-256-GCM,見 §7.2)
  is_enabled  BOOLEAN DEFAULT FALSE,
  created_at  DATETIME DEFAULT CURRENT_TIMESTAMP,
  last_used_step INTEGER,      -- 上次接受的時間步,防重放(遷移 0004)
  UNIQUE(user_id)
);

CREATE TABLE user_backup_codes (
  id         INTEGER PRIMARY KEY,
  user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  code_hash  TEXT NOT NULL,   -- hash 過(不加密)
  used_at    DATETIME,        -- NULL = 未使用
  created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE user_passkeys (    -- 遷移 0011(§6.5);沒有任何一欄是機密
  id              INTEGER PRIMARY KEY,
  user_id         INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  credential_id   TEXT NOT NULL UNIQUE,  -- base64url
  algorithm       INTEGER NOT NULL,      -- COSE 編號
  public_key      TEXT NOT NULL,         -- base64url
  origin          TEXT NOT NULL,         -- 新增時的網址,也只在這個網址有效
  backup_eligible BOOLEAN NOT NULL,      -- 能否同步到其他裝置;之後不得改變
  sign_count      INTEGER NOT NULL,      -- 簽章計數,不計數的裝置一律為 0
  name            TEXT NOT NULL,
  created_at      TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  last_used_at    TEXT
);

CREATE INDEX idx_user_passkeys_user ON user_passkeys(user_id);

CREATE TABLE passkey_codes (    -- 一次性代碼(§6.5,遷移 0012);每個帳號最多一個
  user_id    INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  code_hash  TEXT NOT NULL UNIQUE,       -- SHA-256
  issued_by  INTEGER REFERENCES users(id) ON DELETE CASCADE,  -- NULL = 伺服器的終端機
  expires_at TEXT NOT NULL
);

CREATE TABLE refresh_tokens (
  id         INTEGER PRIMARY KEY,
  user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  token_hash TEXT NOT NULL,
  family_id  TEXT NOT NULL,   -- 輪替鏈 = 一台裝置(§6.4)
  expires_at DATETIME NOT NULL,
  revoked_at DATETIME,        -- NULL = 有效
  created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX idx_refresh_user   ON refresh_tokens(user_id);
CREATE INDEX idx_refresh_family ON refresh_tokens(family_id);
CREATE INDEX idx_refresh_token  ON refresh_tokens(token_hash);  -- 遷移 0009

CREATE TABLE user_sessions (  -- 已登入的裝置(遷移 0006)
  id           TEXT PRIMARY KEY,  -- = refresh_tokens.family_id
  user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at   TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  last_seen_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  ip           TEXT,
  user_agent   TEXT,
  revoked_at   TEXT,              -- NULL = 有效
  passkey_at   TEXT               -- 最近一次以 Passkey 證明是本人;NULL = 沒有(§6.5,遷移 0013)
);

CREATE TABLE settings (       -- 執行期間由管理員決定的事(遷移 0013)
  name  TEXT PRIMARY KEY,     -- 目前只有 admin_passkey:new 或 on;沒有這一列 = 未啟用(§6.5)
  value TEXT NOT NULL
);

CREATE INDEX idx_user_sessions_user ON user_sessions(user_id);

CREATE TABLE permissions (
  id             INTEGER PRIMARY KEY,
  principal_type TEXT NOT NULL,   -- 'user' | 'group'
  principal_id   INTEGER NOT NULL,
  resource_type  TEXT NOT NULL,   -- 'system' | 'storage' | 'file'
  resource_id    INTEGER,         -- NULL = 全域(僅 system 用)
  can_read        BOOLEAN DEFAULT FALSE,
  can_write_meta  BOOLEAN DEFAULT FALSE,
  can_write_file  BOOLEAN DEFAULT FALSE,
  can_manage      BOOLEAN DEFAULT FALSE,
  can_admin       BOOLEAN DEFAULT FALSE,
  is_deny         BOOLEAN DEFAULT FALSE,  -- TRUE = 本列所列 action 為「拒絕」
  created_at     DATETIME DEFAULT CURRENT_TIMESTAMP,
  can_transcode   BOOLEAN DEFAULT FALSE   -- 遷移 0008(§9.9)
);

CREATE INDEX idx_perm_principal ON permissions(principal_type, principal_id);
CREATE INDEX idx_perm_resource  ON permissions(resource_type, resource_id);
```

> `permissions.principal_id` 與 `resource_id` 皆為**多型欄位**,無法以外鍵約束。刪除 user / group / storage / file 時,應用層必須清掉對應的 `permissions` 列(見 §4.3)。

#### `audit_log` — 稽核紀錄（見 §7.5）

```sql
CREATE TABLE audit_log (
  id            INTEGER PRIMARY KEY,
  user_id       INTEGER REFERENCES users(id) ON DELETE SET NULL,  -- 留存歷史；使用者刪除後為 NULL
  action        TEXT NOT NULL,    -- 'tag.apply' | 'perm.grant' | 'login' | 'login.fail' …(見 §7.5)
  resource_type TEXT,             -- 'file' | 'storage' | 'field_value' …
  resource_id   INTEGER,
  detail        TEXT,             -- JSON;依動作而定,例如名稱、數量、IP
  created_at    DATETIME DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX idx_audit_user    ON audit_log(user_id);
CREATE INDEX idx_audit_created ON audit_log(created_at);
```

### 4.2 標籤套用與繼承規則

**標籤只存在直接套用的節點**,不往下複製到子內容。資料庫裡標一個資料夾就只有一筆 `file_fields` 記錄。

```
/游戲專案/        欄位X = 值1   ← 標籤只存這一筆記錄
  /角色資源/      （無自己的標籤記錄）
  /場景/          （無自己的標籤記錄）
    /貼圖/        （無自己的標籤記錄）
```

**繼承在查詢時動態計算,且以 `path` 推算祖先(不靠 `parent_id` 鏈、不寫入資料庫):**

- **搜尋時**:預設只命中直接標籤的節點,不遍歷子內容,硬碟不需掃描全部子項目;勾選「包含繼承」(`inherit=1`)才另外回傳底下已索引、有效標籤符合的項目(§5.7)
- **查閱時**:由當前資料夾的 `path` 拆出所有祖先路徑,動態找最近的標籤值並顯示其脈絡
- **覆蓋邏輯**:往上找時遇到最近的覆蓋值就停(最近優先)

```
/游戲專案/        欄位X = 值1
  /子專案/        欄位X = 值2   ← 覆蓋（自己有直接標籤）
    /資源/        查閱時往上找 → 命中 值2 即停（不再往上拿 值1）
```

以路徑推算祖先的查詢(給定 `A/B/C/`,應用層拆出 `['A/B/C/', 'A/B/', 'A/', '']`,`''` 是儲存空間的根目錄):

```sql
SELECT ff.field_value_id, f.path
FROM file_fields ff
JOIN files f ON f.id = ff.file_id
WHERE ff.field_type_id = :ft
  AND f.storage_id = :sid
  AND f.path IN (:p_self, :p_parent, :p_grandparent, '')  -- 應用層算出的祖先清單
ORDER BY length(f.path) DESC;  -- 最長 = 最近,優先
```

應用層只取每個欄位最近一層(`path` 最長)的值;多選欄位在那一層的所有值都保留。實作一次撈回所有欄位與整批項目的祖先(§5.6)。

這個設計的效益:

- `file_fields` 只存有標籤的節點,一萬個資料夾可能只有幾百筆記錄
- 預設的搜尋直接查 `file_fields`,回傳父節點,不碰子內容
- 子資料夾仍保有「知道自己屬於哪個脈絡」的查閱體驗
- **繼承不依賴中間資料夾是否存在於 `files`**——只要祖先中「有標籤的那個」存在即可,這也是解除「即時列表 vs 可貼標檔案」矛盾的關鍵(見 §5.9)

### 4.3 刪除與完整性規則

| 動作 | 行為 |
|------|------|
| 刪 `storage_providers` | cascade 刪該來源所有 `files`(連帶 `file_fields`)與只限該來源的 `tag_rules` |
| 刪 `files` | cascade 刪其 `file_fields`;底下項目的列不隨之刪除(清除遺失紀錄時,先把它們的 `parent_id` 清為 `NULL`;`below` 逐列檢查後才一併清除,§8.10)|
| 刪 `field_types` | cascade 刪其 `field_values`、`file_fields`、`tag_rules` |
| 刪 `field_values` | cascade 刪子孫、別名、`file_fields`、`tag_rules` |
| 刪 `tag_rules` | 只刪規則;它貼上的標籤保留 |
| 刪 user / group | cascade 刪其 oauth / 2fa / backup / passkey / 一次性代碼(給他的與他發出的)/ token / 工作階段 / 群組關聯;使用者建立的 `tag_rules` 留著但停擺(§5.13)|

**刪標籤值的子樹走 `path`,不靠遞迴 cascade**(一句刪完,再由 cascade 清 `file_fields` 與別名):

```sql
DELETE FROM field_values WHERE path LIKE '/1/3/%';   -- 含節點本身
```

> **破壞性刪除的防呆**:刪 `field_types` / `field_values` / 儲存空間會 cascade 清掉大量 `file_fields`。UI 先以 `?dry_run=1`(§8.4)取得**影響數量**,顯示後再確認。刪除立即生效,無法復原(軟刪除未實作)。

**多型權限的清理**(DB 管不到,須由應用層在交易內一併執行):

```sql
-- 刪某 file / storage 時
DELETE FROM permissions WHERE resource_type = 'file'    AND resource_id = :file_id;
DELETE FROM permissions WHERE resource_type = 'storage' AND resource_id = :storage_id;
-- 刪某 user / group 時
DELETE FROM permissions WHERE principal_type = 'user'  AND principal_id = :user_id;
DELETE FROM permissions WHERE principal_type = 'group' AND principal_id = :group_id;
```

### 4.4 Schema 版本與遷移

Schema 會隨功能演進,需要可重複套用的版本化遷移,而非手動改表:

- 以 `PRAGMA user_version` 記錄目前 schema 版本;啟動時讀取,逐一套用「版本 N → N+1」的有序遷移腳本到最新。
- 每個遷移在單一交易內執行,失敗即整體 rollback;遷移前先備份 SQLite 檔(先寫暫存檔再改名,升級可重試)。備份名稱是在資料庫的完整檔名後加上 `.bak-v<N>`(例如 `site.sqlite.bak-v8`),因此同樣不會經由儲存空間外流(`storage::is_private`)。資料庫版本比程式新時拒絕啟動;在網頁上測試或選擇這樣的 PostgreSQL 時也會說明原因。
- **PostgreSQL**:版本記在 `schema_version` 表,編號與意義和 SQLite 相同。它從第 9 版開始(`postgres/0009_init.sql` = SQLite 0001–0009 的結果),登錄於 `PG_FIRST` 與 `PG_MIGRATIONS`。所有待套用的版本在同一筆交易內完成,失敗則資料庫維持原狀;因此升級前不另外備份(每日備份照常,§8.11)。
- **新增遷移時兩邊各寫一個檔案**,編號相同:`db/migrations/NNNN_*.sql` 與 `db/postgres/NNNN_*.sql`。新的資料表或欄位也要加進 `transfer.rs` 的 `TABLES`,否則搬移時會遺漏(有測試把關)。
- 遷移腳本納入版本控制、隨程式一起散布;**絕不在執行期臨時拼 DDL**。
- 破壞性變更(改欄位型別 / 拆表)在 SQLite 走標準的「建新表 → 搬資料 → 換名」流程。

> 開源、可自部署的專案尤其需要這層:使用者各自持有不同版本的 DB,升級時必須能自動、安全地遷移到當前 schema。

---

## 5. 標籤系統設計

### 5.1 核心概念

標籤系統由使用者完全自訂,系統不預設任何欄位。使用者先定義**欄位種類**,再為每個欄位種類建立**欄位值**,最後將欄位值套用到資料夾或檔案。

### 5.2 欄位值樹狀結構

欄位值支援多層的樹狀結構(最多 32 層),子節點的意義取決於父節點脈絡:

```
欄位種類：引擎
  ├─ 引擎A
  │    ├─ 版本1   ← 引擎A 的版本1
  │    └─ 版本2
  └─ 引擎B
       ├─ 版本1   ← 引擎B 的版本1（不同標籤）
       └─ 版本2
            └─ 版本2.1
```

`field_values` 資料結構示意:

```
id  parent_id  value
1   NULL       引擎A
2   NULL       引擎B
3   1          版本1      ← 引擎A 版本1
4   1          版本2      ← 引擎A 版本2
5   2          版本1      ← 引擎B 版本1（與上面不同）
6   2          版本2      ← 引擎B 版本2
7   6          版本2.1    ← 第三層
```

### 5.3 搜尋模式

| 模式 | 行為說明 |
|------|----------|
| 模糊搜尋（預設） | 選取某節點時,其所有子孫節點也包含在搜尋結果內 |
| 嚴格搜尋 | 只回傳完全符合該節點的資料夾,子節點不包含 |

嚴格模式可以針對**單一欄位獨立啟用**,例如欄位A使用嚴格、欄位B使用模糊。

### 5.4 效能優化策略

樹狀標籤的子孫查詢採用以下做法:

#### 優化 A：Materialized Path（資料庫層）

`field_values` 的 `path` 欄位存完整路徑,查子孫不需要遞迴:

```sql
-- 查某節點與其所有子孫（只掃過該欄位的值）
SELECT id FROM field_values
WHERE field_type_id = :ft AND path LIKE '/1/%';

-- 嚴格搜尋（直接比對 id）
SELECT file_id FROM file_fields
WHERE field_value_id = :exact_id;
```

> **前綴比對的安全前提**:因每段 id 都以斜線包夾,`'/1/%'` 不會誤中 `/10/`(第三字元是 `0` 而非 `/`)。但這依賴查詢前綴**永遠帶尾斜線**——寫成 `'/1%'` 就會破。

節點移動時需更新 path。**通用情況是「舊完整前綴 → 新完整前綴」整段替換**(新前綴 = 新父節點的 `path` + 自身 id + `/`),並須先檢查不可把節點移入自己的子孫(防環):

```sql
-- 將節點 N（舊 path = :old_prefix）移到新父節點下（新 path = :new_prefix）
UPDATE field_values
SET path = :new_prefix || substr(path, length(:old_prefix) + 1)
WHERE path LIKE :old_prefix || '%';
```

#### 優化 B：記憶體快取（未實作）

子孫清單目前每次搜尋時從資料庫查(`search::expand`)。詞庫大到有需要時,可在 Server 記憶體保存展開好的對照表,標籤異動時清除;多實例部署還要處理各實例間的一致性。

#### 優化 C：多條件搜尋的交集

多個 AND filter 是多個 `file_fields` 結果集相交:每個 filter 是一個以值 id 清單查 `file_fields` 的子查詢(`idx_file_fields_value`),彼此以 `INTERSECT` 相交。展開後 id 最少的排在前面(嚴格條件只有一個 id),讓結果集儘早縮小。

#### 查詢流程

```
搜尋請求進來
  ├─ 嚴格 → 只有該值的 id
  └─ 模糊 → 用 path LIKE 取得該值與所有子孫的 id
       └─ 用 id 清單查 file_fields,各條件取交集 → 回傳結果
```

### 5.5 別名搜尋

搜尋時同時比對 `field_values.value` 和 `field_value_aliases.alias`:

```sql
SELECT DISTINCT fv.id
FROM field_values fv
LEFT JOIN field_value_aliases fva ON fva.field_value_id = fv.id
WHERE fv.value LIKE '%關鍵字%'
   OR fva.alias LIKE '%關鍵字%';
```

找到符合的 `field_value id` 後,後續模糊展開與 `file_fields` 查詢流程不變。

> **索引**:前置萬用字元用不到 B-tree 索引。SQLite 在關鍵字滿 3 個字時用 FTS5(trigram)索引 `field_value_fts`,較短時用 `LIKE`。PostgreSQL 沒有這個索引,一律以 `LIKE` 掃過 value 與 alias:詞庫是詞彙而不是檔案,數量有限。唯一的差別是非 ASCII 字母的大小寫(如 `É` / `é`):FTS5 視為相同,`LIKE` 不會。索引把值與它的別名以空白串成同一段文字,所以含空白的關鍵字另以 `LIKE` 對值與各個別名逐一確認(大小寫也就照 `LIKE`):關鍵字要整段落在同一個名稱裡,不會命中前一個名稱的結尾接下一個的開頭。

### 5.6 標籤查閱顯示

查閱資料夾時,標籤以麵包屑路徑呈現:

```
欄位種類：根節點 / 父節點 / 套用節點
```

- **Hover 標籤**:tooltip 顯示欄位與完整路徑,繼承來的加註「(繼承自上層資料夾)」
- **點擊節點**:跳到該標籤的搜尋結果
- 未套用的子節點不顯示
- 繼承來的標籤以虛線框與較淡的文字區別

> **列目錄效能**:每個子項目都要拆祖先 path 找最近的繼承標籤,逐項查會變 N+1。列一個目錄時應**一次算出整批子項目的祖先路徑聯集**,用單一 `path IN (...)` 撈回所有相關 `file_fields`,再於記憶體分配給各子項目——成本與子項目數無關(同 §6.3.6 的批次精神)。

### 5.7 搜尋結果顯示規則

- 預設只回傳**直接套用**標籤的節點
- 不遍歷子內容,直接查 `file_fields` 命中該節點
- 每個結果卡片顯示縮圖、路徑、所有套用的欄位值
- 資料夾的縮圖取指定的封面;沒有封面或呼叫者看不到它時,取資料夾內第一張他看得到的圖片,再來是 PDF,最後是影片

> **「含繼承」搜尋**(`inherit=1`):另外回傳命中節點底下已索引、且有效標籤符合條件的項目。查詢較貴、結果量較大,故非預設(§5.12、§8.11)。

### 5.8 根路徑搬移處理

本機儲存空間的主資料夾移到其他位置時,只需更新 `storage_providers.root_path`,`files.path` 的相對路徑不動,標籤全部保留。

**操作流程:**

```
使用者更新 root_path
  → 介面觸發「驗證掃描」(直接呼叫 API 時須自行觸發)
  → 比對新路徑下的實際結構與資料庫記錄
  → 結構吻合 → path_status = 'ok'
  → 找不到的項目 → path_status = 'missing'
  → UI 列出 missing 項目讓使用者手動處理
```

**API 端點:**

```
PUT  /api/storages/:id/root     更新根路徑(限 local;SMB 以 PUT /api/storages/:id 的 smb 更改位置,§8.10)
POST /api/storages/:id/verify   觸發驗證掃描(與 scan 相同)
GET  /api/storages/:id/missing  列出路徑失效的項目
```

### 5.9 標籤套用流程與即時列表整合

因為檔案列表是即時抓取、而 `files` 列只在「被掃描/被貼標/設縮圖/被指派權限」時才存在,**「對一個尚未進 DB 的項目貼標」這個接縫必須明確處理**。

**列目錄(讀)**:即時 `list_dir()` 拿實體清單,每筆用 `(storage_id, path)` LEFT JOIN `files`——有列的帶出 `id` 與直接標籤,沒列的回傳 `id: null`;兩者都附繼承來的標籤(§5.6)。

**貼標(寫)**:改用 **by-path 端點**,在寫 `file_fields` 前先 lazy materialize 出 `files` 列(metadata 由即時 `stat()` 取得):

```sql
-- 1. 確保 files 有這筆(貼標即 materialize);last_scanned 為 NULL
INSERT INTO files (storage_id, path, is_dir, size_bytes, modified_at_fs)
VALUES (:sid, :path, :is_dir, :size, :mtime)
ON CONFLICT(storage_id, path) DO NOTHING;
--    原為 missing 的列同時恢復為 'ok':項目剛在磁碟上看到

-- 2. 取得 id 後寫入(allow_multi=FALSE 時應用層先清掉同 field_type 的舊值)
INSERT INTO file_fields (file_id, field_type_id, field_value_id)
VALUES (:file_id, :ft, :fv)
ON CONFLICT(file_id, field_type_id, field_value_id) DO UPDATE SET by_rule = FALSE;
--    原本由規則貼的,現在算人貼的(§5.13)
```

**存在條件正式定義**:

> `files` 列存在  ⟺  被掃描過  OR  曾被貼標  OR  設過縮圖  OR  被指派過權限。

對應地,**在 UI 上對某資料夾設定縮圖或指派權限,也會 materialize 該列**——與貼標走同一套 upsert 邏輯。如此 `files` 表維持精簡(未被碰過的檔案不進 DB),又保證任何「需要被記住的操作」都拿得到 `id`。

### 5.10 標籤建模範例:作品 / 角色 / 場景（分面模型）

本系統不預設任何欄位(§5.1)。本節示範一個常見情境——「依作品、角色等維度整理素材」——的建議建模方式,作為慣例參考,而非寫死的 schema。

**建模原則:**

- **正交、可獨立查詢、又能彼此組合的維度** → 各自獨立成一個欄位種類(分面)。
- **純包含關係(子完全由父決定)** → 用同一欄位的樹狀值表達。
- **每個欄位、每一層只裝同一種東西。** 避免在同一個父節點下混入不同類型的子節點(例如把「角色」與「場景」並列掛在「作品」下),否則父→子的邊失去一致語意,值清單也會混雜。

**建議配置:**

```
欄位種類「作品」（樹：種類 → 作品）
  手機遊戲
    └─ 明日方舟
  動畫
    └─ 進擊的巨人

欄位種類「角色」（值放平，allow_multi = TRUE）
  凱爾希、阿米婭、艾連 …

欄位種類「場景」（值放平）
  羅德島 …

之後的「活動 / 武器 / 畫師」等，各自再開一個欄位種類
```

- **「種類」是「作品」的上層**,因為種類由作品唯一決定(明日方舟必然是手機遊戲),故併入「作品」樹的根層,不另立欄位,以免重複輸入與不一致。
- **角色、場景等欄位的值刻意放平,不掛回作品底下。** 作品階層只在「作品」欄位存一份(單一權威來源),避免把同一份作品階層複製到每個類型欄位、也避免與另外貼的 `作品=明日方舟` 重複。「凱爾希屬於明日方舟」這層關係,改由「同一個資料夾同時帶 `作品=明日方舟` 與 `角色=凱爾希`」表達——正好是 §8.7 多 filter(AND)所需要的形式。

**套用範例:** 一個收錄凱爾希素材的資料夾,貼上 `作品 = 明日方舟`、`角色 = 凱爾希`。查閱時依 §5.6 顯示成兩條獨立的麵包屑列,互不混淆:

```
作品：手機遊戲 / 明日方舟
角色：凱爾希
```

**對應的搜尋能力（filter 間為 AND,§8.0 / §8.7）:**

| 查詢 | 結果 |
|------|------|
| `角色 = 凱爾希` | 跨作品的所有凱爾希素材 |
| `作品 = 明日方舟` 且 `角色 = 凱爾希` | 僅限該作品的凱爾希 |
| `角色 = X` 且 `場景 = Y` | 兩軸交叉命中 |

> **同名角色的取捨**:若不同作品存在「同名但實為不同」的角色,放平會把它們併成同一個值。實際遇到時,以名稱後綴區分(如「凱爾希(明日方舟)」),或僅對該欄位特例改成掛回作品下;一般情況中跨作品同名的情形很少。

> **另一種選擇**是把「類型」也做成樹的一層(`種類 → 作品 → 類型 → 值`,全部收進單一欄位)。其缺點是「類型」無法跨作品聚合查詢(各作品的「角色」會是不同節點)。本系統兩種皆支援;此處採分面,正是因為需要「跨作品、可組合」的類型搜尋能力。

### 5.11 標籤治理與批次操作

詞庫一大,管理與批次能力比新增標籤更重要:

- **批次貼 / 去標**:多選資料夾後一次套用 / 移除欄位值(端點 §8.6 `POST /api/tags/batch`,一次最多 2000 項、50 個變更);在單一交易內逐筆 materialize 並寫入,allow_multi=FALSE 時先清同欄位舊值。選取的項目中若有任何一個沒有「編輯標籤」權限,批次面板不提供操作,並列出是哪些項目。
- **合併重複標籤**:把值 A 併入 B——將所有引用 A 的 `file_fields` 改指 B(`ON CONFLICT DO NOTHING` 去重),再刪 A;A 的名稱與別名成為 B 的別名(§8.4 `merge`)。A 底下還有子值時拒絕。
- **使用統計與未使用清理**:顯示每個值的直接套用數與子孫合計(§8.4 `usage`),並能列出未被使用的值供清理(`unused`),避免詞庫膨脹。次數會算進呼叫者讀不到的項目,因此 `usage`、`unused` 與標籤樹上的次數都需要系統層 `manage`。
- **破壞性操作防呆**:刪除值 / 子樹前以 `?dry_run=1` 取得影響數,UI 明示影響數後再確認(見 §4.3)。

### 5.12 分類系統使用建議與 v0.6 能力

**建模原則(延續 §5.10,於「分類管理」頁也有提示):**

1. **一個欄位只放一種東西。** 作品、角色、場景、畫師、狀態…各開一個欄位(分面)。欄位之間可任意 AND 組合搜尋。
2. **只有「純包含」才用樹。** `種類 › 作品` 合適(明日方舟必然是手機遊戲);不要把角色、場景掛在作品底下,否則無法跨作品聚合。
3. **單選 / 多選依語意決定。** 一個項目只會有一個值(作品、狀態、年份)用單選——貼新值會取代舊值,繼承時子層可以覆蓋;可能有多個值(角色、主題)用多選。
4. **貼在資料夾,而非逐檔。** 資料夾標籤自動往下繼承(§4.2),子資料夾貼同欄位的值即可覆蓋;只在例外處逐檔貼。這讓 `file_fields` 保持精簡,也讓新加入的檔案自動帶上分類。
5. **同義詞用別名,重複就合併。** 外文名、簡稱設為別名(§5.5);重複建立的值用「合併」(§5.11),原名稱自動成為別名,仍然搜尋得到。
6. **為欄位寫說明。** 說明顯示在貼標籤的選擇器中,多人協作時能維持「這個欄位放什麼」的一致性。

**v0.6 提供的對應能力:**

| 能力 | 說明 | 端點 |
|---|---|---|
| 標籤樹 + 使用次數 | 一次取回整棵樹與別名;具系統層 `manage` 者另附每個值的「直接套用數 / 含子分類的不重複項目數」,未使用的值以灰色標示供清理 | `GET /api/field-types/:id/tree` |
| 跨欄位找值 | 關鍵字比對值與別名(FTS5 trigram;少於 3 字退回逸出後的 LIKE),結果附欄位名與麵包屑,同名值可分辨;名稱完全相符者排最前,其次是別名完全相符者 | `GET /api/field-values/search?q=` |
| 分面(drill-down) | 依目前條件統計各欄位的值,樹狀上卷計數(父值涵蓋子孫);無條件時為「依分類瀏覽」入口;含繼承模式時依每個項目的有效標籤計數(上限 5000 項,超過時 `only_first` 為 5000,介面會說明)。每個欄位最多列出 `limit` 個值(預設 30),`more` 為未列出的個數 | `GET /api/search/facets` |
| 含繼承搜尋 | 回傳符合資料夾底下**已索引**的內容,並以「最近覆蓋」判定:子層覆蓋了單選欄位就不再符合;結果附 `via` 指出繼承來源 | `GET /api/search?inherit=1` |
| 列目錄帶標籤 | 每個項目附有效標籤(直接 + 繼承),整批一次查詢(§5.6) | `GET /api/files` |
| 依路徑查有效標籤 | 尚未 materialize 的項目也能看到繼承來的標籤 | `GET /api/storages/:id/tags?path=` |
| 單值移除 | 多選欄位可只移除其中一個值 | `DELETE /api/files/:id/fields/:ftid?value_id=`、批次 `remove_values` |

> **繼承的語意**:對每個欄位,往上找到「最近一層有該欄位標籤」的節點就停,並取該層的**所有**值(多選欄位完整保留)。搜尋預設只回直接套用的節點(§5.7);勾選「包含繼承」才展開。

### 5.13 自動貼標籤規則

規則寫在分類管理頁:某個儲存空間(或全部)、某個資料夾底下(可不限)的檔案、資料夾或兩者,名稱**包含 / 開頭是 / 結尾是**某段文字,或**副檔名**是列出的其中之一(可多段,如 `tar.gz`),就貼上某個欄位值。不分大小寫,只看項目自己的名稱;沒有正規表示式或腳本。規則只能新增與刪除,最多 200 條;實作在 `tags/rules.rs`。

**何時套用**

- **掃描時,只對第一次出現的項目**:`Ingestor` 每批(1000 筆)寫入新列的同一筆交易內就套用,因此取消掃描立即生效,也不會留下「已經知道、卻沒套到規則」的項目。改名或搬動對掃描而言就是新項目。
- **按下「套用到現有項目」時**,對那一條規則、所有掃描到過且沒有遺失的項目(只因貼標、設封面或指派權限而記住、還沒掃描到的不算),每 2000 筆一筆交易,不會長時間佔住寫入;同一時間全站只執行一個預覽或套用。瀏覽器斷線就停在那裡,已完成的部分保留。每一批(預覽與套用都是)開始前重新確認按下的人:工作階段已被登出、帳號已停用,或不再有系統層 `manage` 時就此停止(401 / 403),和 ZIP 下載一樣(§9.10)。

由此而來:

- 人移除的標籤不會隨下次掃描回來,只有再按按鈕才會(介面會提醒)。
- 規則建立之前就已掃描到的項目,要按按鈕才會套用。掃描前就因為貼標、設封面或指派權限而有 `files` 列的項目(§2.3),也不算新的。
- 掃描器不跟隨符號連結,也不掃描經由連結到達的資料夾(§3.4),連結與其下的項目不會被規則貼標。

**人貼的優先**:規則只新增,不取代也不移除。單選欄位只填空的;多選欄位加在項目自己的值旁邊。已從上層資料夾繼承到該欄位的一律略過:貼在項目上的值會蓋掉繼承來的(§4.2)。父資料夾先處理,所以同一次掃描中,資料夾剛貼上的標籤底下不會重複貼。兩條規則要填同一個單選欄位時,先建立的優先。

`file_fields.by_rule` 記下哪些是規則貼的,只用於 `relink`:改名後新位置先被掃描、貼上規則的標籤,之後才有人把遺失的舊項目接過來;這時舊項目或它上層一起搬移的資料夾在該欄位記得的值優先,新位置上規則貼的同欄位標籤讓位;改名後才放進那個資料夾、沒有舊紀錄的項目也一樣(資料夾沒改名的話,規則本來就會略過它們)。新資料夾本身有沒有紀錄都一樣:只掃描那個資料夾時,記下的是它底下的項目,不含它自己。規則貼的標籤有人再貼一次,就算人貼的。兩者在該欄位什麼都沒有時,無法分辨是移除了還是從未貼過,新位置的標籤會留著。`relink` 資料夾時,限定在它底下的規則一起改路徑。

**權限**:規則以**建立者當下**的權限執行(每筆交易重新查一次,含 `REQUIRE_ADMIN_2FA`):帳號啟用中、有系統層 `manage`,且對項目有 `read` 與 `write_meta`。也要 `read`,是因為使用次數與預覽數量會透露讀不到的東西。建立者被停用、刪除或失去權限時規則停擺,清單上會註明;權限恢復就再度生效,帳號已刪除的則只能刪掉重建。按「套用到現有項目」的人,自己對每個項目也要有同樣的權限(每筆交易以他當下的群組與規則重新查一次)。看不到規則所指資料夾的人,看不到那條規則(刪除、套用一律 404)。預覽只計入呼叫者讀得到且可貼標的項目。

**欄位值異動**:規則以 id 指向欄位值,移動與改名不受影響;合併時改指目標值;刪除時規則一起刪除,`?dry_run=1` 的 `rules` 會先列出條數。

**稽核**:新增與刪除各記一筆(`tag_rule.create`、`tag_rule.delete`);貼上的標籤不逐筆記,每次掃描或套用只有一筆 `tag.rule`,含總數 `count` 與規則 id,每批在同一筆交易內更新,中途取消也正確。掃描的那筆記在儲存空間名下、沒有 `user_id`;按鈕套用的記在規則名下。

### 5.14 找檔名

`name` 是名稱的一部分,以空白分開的每個詞都要出現,可單獨使用或與標籤條件並用(AND);分面、分頁與儲存空間的選擇照常。

- **範圍**:只找資料庫知道的項目(掃描過、貼過標籤等,§2.3),不讀磁碟。搜尋頁說明這一點,並列出尚未完整掃描過的儲存空間;系統管理員另有連到管理頁的連結,其他有系統層 `manage` 的人則連到該儲存空間的瀏覽頁(那裡有掃描按鈕)。
- **比對**:只比對路徑的最後一段,不含上層資料夾;`%`、`_` 與引號是一般字元。不分大小寫,ASCII 以外的字母(`É`、`Я`)也是:資料庫的 `LIKE` 只認得 ASCII,所以從資料庫讀出路徑,在伺服器裡比對(兩邊都換成大寫)。同一個字的不同 Unicode 正規化形式視為不同。
- **權限**:逐筆驗 `read`。名稱可以猜,所以看不到的項目在比對時就排除,也只有確定還有看得到的項目時才給 `next_cursor`,否則「還有更多」就洩漏了看不到的檔案。
- **效能**:逐列比對,沒有索引。20 萬個項目(路徑平均 72 字)實測,SQLite 與 PostgreSQL 搜尋都在 0.6 秒內,分面 0.9 秒內(測試機忙碌時量得),符合的項目越多越久;刻意湊出的名稱(許多到處都有的短詞、許多不同的字母)也是。每個詞都要比對一次,所以名稱最多 100 字。FTS5 / `pg_trgm` 對一、兩個中文字沒有幫助,後者還需要資料庫帳號未必有的權限。

---

## 6. 驗證與權限系統

### 6.1 登入方式

| 方式 | 說明 |
|------|------|
| 帳號密碼 | 傳統登入,密碼以 bcrypt hash 儲存 |
| GitHub OAuth | 第三方登入,開源社群常用 |
| Google OAuth | 第三方登入,覆蓋率最廣 |
| 2FA（TOTP） | Google Authenticator、Authy 等 App 支援;secret 加密存(§7.2)|
| 備用碼 | 2FA 裝置遺失時的一次性救援碼;以 hash 儲存 |
| Passkey | 以裝置的指紋、臉部或 PIN 登入,不必輸入帳號、密碼與驗證碼;一般使用者的密碼照常可用,系統管理員則可只用 Passkey(§6.5)|

### 6.2 登入流程

```
帳號密碼 / OAuth 登入成功
  └─ 有啟用 2FA？
        ├─ 是 → 要求 TOTP 或備用碼 → 成功 → 發 token
        └─ 否 → 直接發 token

Passkey(裝置已確認是本人)→ 直接發 token,不再要求驗證碼(§6.5)

Token 策略(都放在 httpOnly cookie)：
  Access Token  → JWT,短效（ACCESS_TTL,預設 15 分鐘）
  Refresh Token → 長效（REFRESH_TTL,預設 7 天）,存資料庫可撤銷
```

> 以時間長度表示的設定(`ACCESS_TTL`、`REFRESH_TTL`、`LOGIN_LOCKOUT`、`FIRST_REQUEST_TIMEOUT`)超過 100 年時以 100 年計:更長的時間加到日期上會超出可表示的範圍。伺服器啟動時在 log 記一行警告,指出是哪一項設定(可能是打錯了)。

> 每個請求都核對工作階段是否仍有效,權限規則也即時從資料庫讀取,因此登出、撤銷與權限變更立即生效(§6.4)。

### 6.3 權限設計

#### 6.3.1 權限主體（principal）

權限可指派給 **使用者** 或 **群組**;使用者的有效權限 = 「指派給自己的」∪「指派給其所屬群組的」。群組讓「對 N 個使用者套同一組權限」不必逐人設定。

> **授予權限本身也要授權(防提權)**:`POST /api/permissions`(§8.8)只有對該資源具 `admin` 者可呼叫,且**不得授予超過自己擁有的權限**(不能把自己沒有的 action 授出去,也不能為比自己權限更高的資源層級設定)。否則具 `manage` / 受限 `admin` 者可藉此擴權。`admin` 等於全部動作,因此授予 `admin` 視同授予每一個動作;資料夾或儲存空間的權限也涵蓋底下,所以授予者在其下任何一處受到的限制都算在內(例如自己在 `Secret/` 被拒絕 `read`,就不能把整個儲存空間的 `read` 或 `admin` 授予別人)。解除拒絕規則等同授予,受相同限制。系統管理員不受「底下」這項限制;設定 deny 不受此限,因此儲存空間或資料夾的管理員也能在那裡拒絕系統管理員,但系統管理員隨時可以撤銷任何規則,包括在該處拒絕自己 `admin` 的規則。
>
> **經過符號連結的項目**:授予(以路徑或 `resource_id` 指定都一樣)、解除拒絕規則與 `relink` 搬移規則(§8.10)時,連結的實際位置(`FileInfo.real`)與其下也要算,途中其他連結所在的位置(`FileInfo.via`,§7.3)亦同:授予者在那裡被**明確拒絕**(意義同 §7.3)的動作,不能經由連結交給別人;那裡的規則沒有提到則不受限,否則就無法用連結分享選集。系統管理員不受此限。因此這些操作會先到磁碟查該項目,查詢失敗(例如 NAS 連不上)就不執行;系統管理員以 `resource_id` 授予與撤銷則不需要磁碟。**仍有的限制**:只查規則所在的項目本身。授予一個資料夾時,不會逐一尋找其下更深處的連結(隨資料夾一起 `relink` 的規則也只依資料夾本身的實際位置推算),所以在 `Secret/` 被拒絕的人把整個 `Public/` 授予別人時,仍會開放 `Public/link -> ../Secret`;需要防止時,請對收到授權的人也設定拒絕 `Secret/` 的規則。已不在磁碟上的項目(包括 `forget` 清除的遺失項目)也無從得知它原本是不是連結。

#### 6.3.2 資源層級

權限沿資源層級由上往下繼承:

```
System（全域）
  └─ Storage Provider
       └─ 資料夾 / 檔案
```

#### 6.3.3 Action 種類

| Action | 說明 |
|--------|------|
| `read` | 瀏覽目錄、搜尋、下載 |
| `write_meta` | 修改標籤、設定縮圖 |
| `write_file` | 保留給重新命名、移動、刪除實際檔案;這些功能未實作,目前沒有作用 |
| `transcode` | 讓伺服器(GPU)轉檔播放瀏覽器無法播放的影片;另需 `read`(§9.9)|
| `manage` | 管理該層級設定（觸發掃描、處理遺失項目;系統層:新增來源、管理欄位與標籤值）|
| `admin` | 包含以上全部 + 指派權限給其他使用者 |

指名資料夾或檔案來做 `read` 以外的動作時,另需該處的 `read`(儲存空間的根目錄除外,§6.4)。

#### 6.3.4 解析演算法（明確、逐 action 判定）

> 對「主體 P 在資源 R 上是否擁有動作 A」:
>
> 1. **主體集合** = {使用者本身} ∪ {使用者所屬群組}。
> 2. **資源鏈**(由最具體到最一般)= [R(檔案/資料夾) → 各層父資料夾 → storage → system]。
> 3. 收集所有「主體 ∈ 主體集合」且「資源 ∈ 資源鏈」的 `permissions` 列。
> 4. 由**最具體**層級往一般走,**停在第一個「有任何列提到 A」的層級**:
>    - 該層有任一列 `is_deny = TRUE` 且涵蓋 A → **拒絕**(同層 deny 勝出)
>    - 否則有任一列授予 A → **允許**
> 5. 整條鏈都沒提到 A → **預設拒絕**。

效果:子資料夾的明確 deny 蓋過 storage 層的 grant(更具體);更具體的 grant 也蓋過較一般的 deny;同一層則 deny 勝。`admin` 視為便利授予——整條鏈都沒提到某個 action 時,才以同演算法解析 `admin` 作為後備;因此只要那個 action 的判定結果是 deny,有 `admin` 也不例外。

#### 6.3.5 單一查詢實作（避免逐層 N 次查詢）

一條查詢載入主體在該儲存空間的全部規則(`perm::Resolver`),之後在記憶體判定任意多個路徑:

```sql
SELECT p.*, f.path AS res_path
FROM permissions p
LEFT JOIN files f
  ON p.resource_type = 'file' AND f.id = p.resource_id AND f.storage_id = :sid
WHERE ( (p.principal_type = 'user'  AND p.principal_id = :uid)
     OR (p.principal_type = 'group' AND p.principal_id IN (:group_ids)) )
  AND ( p.resource_type = 'system'
     OR (p.resource_type = 'storage' AND p.resource_id = :sid)
     OR (p.resource_type = 'file' AND f.id IS NOT NULL) );
```

適用於某個路徑的規則 = system、storage,以及路徑為其前綴的資料夾規則(檔案規則只及該檔案本身)。按**具體度**排序(file 列依 `path` 長度 desc > storage > system)後套用 §6.3.4。

#### 6.3.6 列目錄的權限效能

列一個上千筆的資料夾時,**不對每個子項目重跑上爬**:規則只載入一次(§6.3.5),每個子項目都在記憶體判定,查詢數與子項目數無關。

列表只包含使用者**可以知道**的項目(`Resolver::can_see`):

- 有 `read` 的項目:完整顯示(標籤、縮圖)。被拒絕的子資料夾連名稱都不出現。
- **通往可讀項目的資料夾**:只顯示名稱,不帶標籤。例如只授權 `A/B/` 給某人時,他能從儲存空間清單 → 根目錄 → `A/` 一路走到 `A/B/`,但沿途看不到其他東西;否則單一資料夾的授權等於無法使用。

同樣的規則適用於儲存空間清單、搜尋(可跨全部儲存空間,逐筆驗 `read`;看不到的跳過,往後找到湊滿一頁)、分面計數與遺失清單。分類的使用次數不逐筆過濾,改為只提供給具系統層 `manage` 者。掃描狀態較嚴格:對被掃描的資料夾(整個儲存空間則為根目錄)有 `read` 或 `manage` 才看得到細節,否則只回傳 `state` 與 `phase`,不含路徑、數量、時間與錯誤訊息;只是通往可讀項目的資料夾不算。

列表另附 `can`(呼叫者在該資料夾的有效權限),每個項目另附 `can_tag`(呼叫者能否為該項目編輯標籤,需 `read` 與 `write_meta`;依項目自己的規則判定,可能與所在資料夾不同),介面只提供做得到的操作。

### 6.4 驗證與授權強化

針對 §6.1 / §6.2 的 token 與 OAuth 流程補上必要防護:

- **JWT 演算法鎖定**:驗章只接受指定演算法,拒絕 `alg=none` 與 RS256→HS256 降級攻擊。簽章金鑰由 `APP_JWT_KEY` 提供(少於 32 個字元時伺服器拒絕啟動),未設定則產生一把、存在主金鑰的 keyfile 旁(`filetag-jwt.key`),不寫死於程式或 DB。換掉它不會登出任何人:只有現有的 access token 與登入到一半的第二步失效;refresh token 存在資料庫、驗證時不看這把金鑰,瀏覽器會自動換新。要讓某人登出,請停用帳號或重設密碼;本人可在「我的帳號」登出其他裝置。
- **Token 存放**:鑑於 §9.5 把預覽 / 執行內容當未信任來源,token **不放 `localStorage`**(一次 XSS 即被竊),改用 **httpOnly + `SameSite=Strict` cookie**(OAuth 流程的 `state` 為 `Lax`)。改寫請求另核對 `Origin` 與 `Host` 相同(在信任的代理後面也接受 `X-Forwarded-Host`),以防 CSRF;沒有另發 CSRF token。已知請求是 https 時(`COOKIE_SECURE=true`,或設了 `TRUST_PROXY` 而代理送來 `X-Forwarded-Proto: https`),`Origin` 也必須是 https:同名的 http 頁面可能出自途中的任何人,而有些瀏覽器仍會對它附上 cookie。瀏覽器自己那台機器的位址除外:`localhost` 與它底下的名稱(`*.localhost`,結尾多一個點也算;瀏覽器不查詢這些名稱,一律連到本機,在那裡也接受 `Secure` cookie)、`127.0.0.0/8`、`[::1]`。`localhost.example` 這類名稱不算。被拒絕的也包括前端一開始的 refresh;前端把這個回應當成「沒有工作階段」,照常顯示登入頁,登入時提示改用 `https://` 的網址。同樣的情況下回應帶 `Strict-Transport-Security`(一年;瀏覽器以主機名稱為準、不分連接埠,同一個名稱不要另外以 http 提供)。
- **OAuth 加固**(§6.1 / §8.1):callback 必帶並驗證 `state`(防 CSRF)、採 **PKCE**、白名單 `redirect_uri`;**帳號連結**只接受 provider 回傳 `email_verified = true` 的 email,否則同名 email 可被用來接管既有帳號。
- **OAuth 自動註冊預設關閉**:`OAUTH_ALLOW_SIGNUP=false`(預設)時,OAuth 只能登入「已存在且 email 相符」的帳號,不會替任何 GitHub / Google 使用者自動開帳號;設 `true` 才開放(新帳號仍無任何權限,§6.3 預設拒絕)。
- **Access token 即時失效**:access token 是無狀態 JWT,內含 `sep`(`users.session_epoch`,遷移 0005)。撤銷帳號的所有工作階段(改密碼、管理員重設密碼或兩步驟驗證、停用帳號、`recover-admin`、使用別人或終端機發出的一次性代碼)時 epoch +1,請求驗證時 epoch 不符即拒絕,舊 access token 立即失效,而非等到 TTL 到期。登入(含兩步驟的第二步)在建立工作階段的同一筆交易核對 epoch:比對密碼期間若密碼被重設或帳號被停用,就不發出新的登入。請求開始時就檢查過身分,但對方可以把內容留到工作階段被登出後才送完,所以內容收完後會再檢查一次(`extract.rs` 的 `Json` 與 `Whole`):工作階段已結束回 401,身分的其他部分(群組、兩步驟驗證、Passkey 的證明)變了回 409,都不執行;有內容的端點一律用這兩個讀取。變更密碼、啟用 2FA 與新增 Passkey 另在寫入的同一筆交易核對 epoch,以及發出請求的工作階段仍然有效(`tokens::is_signed_in`)。
- **已登入的裝置**:每個 refresh token family 就是一台裝置(`user_sessions`,遷移 0006,記錄 IP、User-Agent、最後使用時間);access token 帶 `sid`。使用者可在「我的帳號」列出自己的裝置、登出單一裝置或「登出其他所有裝置」,被登出裝置的 access token 立即失效。
- **啟用 2FA 需要目前的密碼**(與變更密碼同樣限流;輸錯記 `login.fail`):否則只拿到別人的工作階段,就能換上自己的驗證器,把帳號的主人鎖在門外。只能用 Passkey 的系統管理員可能不記得密碼,也可以改用 `for: "twofa"` 的簽章;其他人不行,理由與新增 Passkey 相同(§6.5)。啟用的同一筆交易再核對工作階段仍然有效,而且要啟用的正是驗證碼核對過的那把 secret。停用需要驗證碼或備用碼,只有尚未啟用(設定到一半)時不必;是否已啟用在清除的同一筆交易再看一次,所以搶在啟用完成前送出的停用請求,不能不經驗證碼移除剛啟用的 2FA。以第三方登入建立、沒有密碼的帳號,要先請管理員設定密碼;沒有其他管理員時,在伺服器上執行 `recover-admin`。
- **管理員須啟用 2FA**(選用,`REQUIRE_ADMIN_2FA=true`):未啟用 2FA 的帳號,其 `admin` 權限(系統或 storage)一律不生效,包括由 `admin` 推得的讀取、管理、轉檔等動作;個別授予的權限(如 `read`)照常有效。授予 / 撤銷權限也會被拒。所有檢查都經由 `Principal::rules` 載入規則,在該處去掉 `admin`。啟用 2FA 本身不需管理權限,只要自己的密碼,所以不會把管理員鎖在門外。只有 Passkey 不算數:那個帳號仍可單憑密碼登入(§6.5)。系統管理員只能用 Passkey 登入時,對他們改看 Passkey,不看這項設定;儲存空間或資料夾的管理員照舊。
- **Refresh token 輪替**:§6.2 已存 hash 且可撤銷,再加「每次使用即輪替 + 重放偵測」——偵測到舊 refresh 被重放即視為外洩,撤銷整個 token family。**例外**:輪替後 20 秒內,**做了那次輪替的同一個用戶端**重複使用同一個 token(其他分頁、回應遺失)會得到**同一個**後繼 token(僅在後繼 token 尚未被使用或撤銷時),不會產生第二條鏈;登出後立即失效。後繼 token 以伺服器金鑰對「token + 用戶端」做 HMAC 推導,用戶端 = 限流所用的位址(IPv4 位址或 IPv6 的 /64,§7.4)加 `User-Agent`:別的用戶端推導出的是另一個、從未發出的 token,所以不論搶在主人之前或緊跟在後,都照重放處理,整個 family 撤銷,主人被登出而得知,並寫入稽核紀錄(`session.replay`,附送來的位址;同一個工作階段只記一次)。每個 token 最多重複 50 次(記在記憶體),超過也算重放。代價與限制:回應遺失後剛好換了網路(如手機從 Wi-Fi 換到行動網路)再重試,或兩個分頁同時換新而走不同的出口位址(如一個 IPv4、一個 IPv6),會被當成重放而要重新登入;與主人同一個位址、又報上相同 `User-Agent` 的竊用者,在這 20 秒內分辨不出來;在代理後面而沒設 `TRUST_PROXY` 時,所有人都是代理的位址,只剩 `User-Agent` 可分辨。前端在 access token 壽命過三分之二時主動換新(依 `/api/auth/me` 回報的剩餘秒數計算,不從頁面載入起算:重新載入或另開分頁時 token 可能已用了一段時間;瀏覽器自己發出的縮圖、影片與下載請求無法在 401 後換新),任何 API 收到 401 也會先換新再重試;同一頁同時需要換新的請求只送出一次 refresh,以免它們從不同的位址到達。
- **前端核對登入狀態**:登入成功(含第二步、Passkey 與首次設定)後,前端先讀一次 `/api/auth/me` 才進入畫面;得到 401 表示瀏覽器沒有收下 cookie(以 `http://` 開啟,但 cookie 帶 `Secure`,或瀏覽器存有同主機的 `Secure` cookie),留在表單上說明原因,其他錯誤不算。各分頁共用 cookie,因此分頁重新顯示時與主動換新 token 後也會再讀一次,使用者已不同就重新載入頁面。結果和原來一樣時畫面不動,輸入到一半的內容會留著。
- **伺服器自己的檔案**:資料庫(含 `-wal`、備份)、縮圖快取與金鑰檔,以及直接放在 `DATA_DIR` 裡的所有檔案(先前的資料庫、匯出檔等,不論名稱;其中的其他資料夾不在此限)即使落在某個儲存空間的根目錄之下,也不會被列出、讀取或掃描(`storage::is_private`)。查詢路徑前先檢查權限,沒有權限的人無法從 404 / 403 的差別探測檔名。
- **不靠 `read` 以外的權限探測檔名**:指名儲存空間裡的資料夾或檔案來做事(貼標、批次貼標、封面、掃描單一資料夾、`relink`、依路徑授予權限、轉檔)時,除了該動作之外另需該處的 `read`(`Resolver::check_named`,`state.stat_for` 內建)。被拒絕 `read`、仍有 `write_meta` / `manage` / `admin` 的人(系統管理員也一樣),不論那個名稱存不存在都得到 403;那裡的權限規則仍可用 `resource_id` 指定,或依規則的 id 撤銷。以 `files.id` 指名的端點(`/api/files/:id/…`)先依該列的 path 以同樣的規則判定,再去問磁碟:已經不在磁碟上的項目,以及名稱含控制字元、無法再以路徑查詢的項目(掃描器會原樣記下),也一樣。儲存空間的根目錄例外(它一定存在):只有 `manage` 的人仍可掃描整個儲存空間,並依 §6.3.6 看掃描狀態;自動貼標籤規則則連根目錄也要 `read`(試算會列出名稱,§5.13)。
- **授權提權防護**:見 §6.3.1——授予權限本身需 `admin` 且不可超授;撤銷「拒絕」規則等同授予,非系統管理員不能解除限制自己的拒絕規則。更改儲存空間的根目錄決定伺服器磁碟的哪個部分對外開放,因此與新增儲存空間一樣需要**系統層** `manage`;`root_path` 只回傳給有該儲存空間 `manage` 的人。
- **重要操作要剛證明過 Passkey**(`Principal::require_fresh`):沒有登出的瀏覽器或被偷走的 cookie,不應足以更改權限、使用者或儲存空間。系統管理員只能用 Passkey 登入時(§6.5),若上次證明(`user_sessions.passkey_at`:以 Passkey 登入、建立 Passkey 或確認)不在最近 5 分鐘內,下列操作回 403 `confirm with your passkey`(`filetag_shared::CONFIRM`),什麼都不做;網頁詢問一次後重送同一個請求。以伺服器的時鐘為準,時間在未來(時鐘被調回)不算;期限不因操作而延長,換新 token 與變更密碼都保留原來的時間。

  | 會問 | |
  |---|---|
  | 使用者、群組、權限 | 新增、更改、刪除,群組成員的加入與移出 |
  | 儲存空間 | 新增、更改(含根目錄)、刪除 |
  | 遺失項目 | 清除、重新連結:權限規則會一起搬走,而且不檢查原位置的項目是否真的不在,所以能把拒絕規則移離資料夾 |
  | 資料庫 | 搬移(取代再次輸入密碼) |
  | 自己的 Passkey | 移除 |

  不問:讀取與試算(`dry_run`)、標籤、欄位、標籤值、自動貼標籤規則、封面、掃描、試連資料庫、自己的密碼、裝置與兩步驟驗證。未啟用時,以及不是系統管理員的人(包括有系統層 `manage` 或在儲存空間有 `admin` 的),一律不問。先檢查權限才問,所以沒有權限的人得到的仍是 `forbidden`。每個會更改資料的端點都列在 `server/tests/admin_passkey.rs` 的表裡;該測試從 `api/mod.rs` 讀出所有路由,新端點沒有列入就會失敗。
- **管理權不會歸零**:撤銷權限、拒絕 `admin`、加入(被拒絕 `admin` 的)/ 移出 / 刪除群組、停用 / 刪除使用者時,若會讓系統沒有任何啟用中的系統管理員,該操作整筆回滾(409)。只能用 Passkey 登入時,只算有 Passkey 的,所以移除 Passkey 的重設也一樣。被鎖在門外的操作者可在伺服器上執行 `filetag-server recover-admin <帳號>`(密碼、一次性代碼或兩者,§6.5);它也會把該帳號移出被拒絕 `admin` 的群組,並列出名稱。
- **id 重用**:SQLite 會重用已刪除使用者的 id,因此 access token 必須對應到**該使用者**仍有效的 `user_sessions` 列才算數。
- **cookie 的 `Secure`**:`COOKIE_SECURE=true`,或設了 `TRUST_PROXY` 而代理送來 `X-Forwarded-Proto: https` 時,一律帶上。常有人兩者都沒設好,所以以 Passkey 證明過的登入,只要請求的 `Origin` 是 https 就帶。其他登入不看 `Origin`:同一個名稱也用 http 開啟的家庭,在那裡會變成無法登入。
- **代理標頭**:`TRUST_PROXY` 只採信代理自己附加的那一筆 `X-Forwarded-For`(由右往左數;多層代理填層數),最左邊的值由用戶端任意填寫;IPv6 以 /64 為單位限流。

### 6.5 Passkey(WebAuthn)

以 Web Authentication Level 3 的驗證步驟自行實作(`auth/webauthn.rs`;CBOR 在 `auth/cbor.rs`,挑戰值與儲存在 `auth/passkey.rs`),密碼學由既有的 `aws-lc-rs` 提供。

**何時能用**:瀏覽器只允許 `https` 加網域名稱,以及這台電腦自己的 `http://localhost`(與 `http://*.localhost`,同 §6.4 的判斷,`filetag_shared::is_local_name`);其他的 `http` 與 IP 位址都不行。前後端以同一個函式判斷(`filetag_shared::passkey_domain`):不能用時登入頁沒有按鈕,「我的帳號」說明原因。網址取自瀏覽器送出的 `Origin`,它必須先通過既有的 `Origin` 檢查(§6.4,含 `TRUST_PROXY` 時的 `X-Forwarded-Host`),沒有另外的設定。RP ID 是其中的網域。Passkey 只在新增時的網址(含連接埠)有效,換網域或連接埠後要重新新增。裝置對同一個網域、同一個帳號只留一個:換連接埠後在同一個裝置上新增,會取代舊的,清單裡舊網址的那一筆可以移除。

**驗證**(任何一步不符就拒絕;原因只寫進伺服器的 log):

- `type`、`origin` 完全相同、不在其他網站的框架內、`rpIdHash`、使用者在場(UP)**且已驗證身分(UV)**、備份旗標一致且與新增時相同。
- 挑戰值:128 位元亂數與到期時間(5 分鐘),加上綁定用途的 HMAC。登入用的綁定網址;新增用的另綁定帳號、工作階段與 session epoch,以及憑什麼獲准(密碼或 Passkey);已登入者以 Passkey 同意某件事時(`SignFor`),再綁定是哪一件事與對象。伺服器只記住「已用過」的,所以大量索取挑戰值不會佔用記憶體;每個只能成功一次,伺服器重新啟動後全部失效。
- 新增:演算法必須是我們提供的(依序為 ML-DSA-44 / -65 / -87、EdDSA(Ed25519)、ES256(P-256),沒有 RSA)、公開金鑰有效、credential id 為 16–1023 位元組且不重複。Attestation 為 `none`,不看也不評斷裝置種類。
- 登入:user handle 屬於該帳號(已登入者的簽章可以沒有:那時指定了 credential id,有些裝置就不回傳,但 Passkey 必須是他自己的)、簽章正確、簽章計數比上次大(一直是 0 的除外)。
- CBOR 只接受 WebAuthn 用到的部分:長度固定、最短編碼、沒有重複的鍵、最多 4 層。
- 請求和其他登入請求一樣最多 16 KiB(§7.4):最長的金鑰、簽章與 credential id 都放得下。

**不提供 RSA 的代價**:只會 RS256 的裝置無法新增 Passkey(據了解主要是部分電腦的 Windows Hello,其 TPM 只能產生 RSA 金鑰;未實測),Chrome 的主控台也會因此提出警告。請改用手機、安全金鑰或密碼管理器。

**登入**:不必輸入帳號(discoverable credential),伺服器不送出任何 credential id;不認得、停用的帳號與驗證失敗都是同一個回答,因此看不出誰有帳號或 Passkey。限流與鎖定沿用 §7.4 的三種門檻,以 Passkey 取代其中的帳號。之後和其他方式一樣建立工作階段(§6.4)。

**與兩步驟驗證**:Passkey 要有裝置,又要指紋或 PIN,等於兩個要素,所以略過驗證碼。但 `REQUIRE_ADMIN_2FA` 看的仍是帳號**有沒有啟用驗證器 App**,與這次用什麼登入無關:只加了 Passkey 的帳號還是能單憑密碼登入。例外是下一段的系統管理員。

**系統管理員只能用 Passkey 登入**(`auth/policy.rs`):啟用後,`admin` 權限屬於「證明過 Passkey 的工作階段」(`user_sessions.passkey_at`),不屬於帳號,也不看網址:`Origin` 與 `Host` 是用戶端愛怎麼送就怎麼送的。這裡只指系統層的 `admin`(直接或經由群組);只在某個儲存空間或資料夾有 `admin` 的人,以及一般使用者,完全不受影響。

| `settings.admin_passkey` | 來源 | 系統管理員的密碼 |
|---|---|---|
| 沒有這一列 = 未啟用 | 升級前就有的安裝 | 照舊;「管理 → 使用者」的「系統管理員的 Passkey」可以啟用 |
| `new` | 新安裝,與第一個帳號一起寫入 | 照舊;在 https 網址(不含 `localhost` 與 `*.localhost`)登入後,網頁先請他建立 Passkey |
| `on` = 啟用 | `new` 時系統管理員在 https 網址(不含 `localhost` 與 `*.localhost`)存入第一個 Passkey;或按下啟用 | 有 Passkey 的不能再用;沒有的能登入,但 `admin` 不算數 |

- **只有 `new` → `on` 看網址**:README 請大家先開啟 `http://localhost:8080`,那裡建立的 Passkey 在別處無效,之後的 https 網址卻會拒絕密碼。假稱是別的網址沒有好處,因為那仍然需要密碼。
- **先建立 Passkey 的頁面**只由網頁要求(伺服器上密碼還有效,沒有損失)。失敗或取消後說明可能的原因,並可「這次先略過」,直到重新載入;否則憑證不受信任的網站會走不下去。
- **啟用的按鈕**每次都要以自己的 Passkey 簽章,並在寫入 `on` 的同一筆交易再確認仍登入、仍是系統管理員。啟用前,按鈕與先建立 Passkey 的頁面都以同一段文字說明會改變什麼,並列出還沒有這個網址的 Passkey、之後需要一次性代碼的管理員。
- **登入**:有 Passkey 的系統管理員,正確的密碼與錯誤的得到同樣的回答,也同樣計入失敗次數,否則看得出密碼是對的。GitHub 與 Google 同樣拒絕;建立工作階段的交易再檢查一次,所以之前停在第二步的登入也不行。登入頁固定說明管理員要怎麼登入。
- **沒有證明過 Passkey 的工作階段**(啟用前就登入的、之後才成為管理員的)仍可做一般的事,`admin` 不算數。只由 `Principal::admin_needs` 決定。查詢別人的有效權限與執行標籤規則時,有 Passkey 就算證明過。
- **新增 Passkey** 只憑密碼不行,否則偷到密碼就能成為管理員:要以現有的 Passkey 簽章(每次都要),還沒有的用一次性代碼。存入時再檢查一次,所以啟用前以密碼開始、之後才完成的也會拒絕。網頁上是兩個步驟,各按一次:先確認,再建立。最後一個 Passkey 不能移除。其他人不能以簽章代替密碼,否則變更密碼後,被別人加上的 Passkey 還能再加。
- **變更密碼**保留工作階段的證明與它的時間,不會產生新的。移除最後一個 Passkey(未啟用時、或不是系統管理員)則連同證明一起清除,否則之後啟用或成為管理員時,沒有 Passkey 也算證明過。
- **重要操作**前,證明超過 5 分鐘就要再以 Passkey 確認一次(§6.4)。
- **回到密碼**只有終端機的 `recover-admin --password`,沒有開關或環境變數。
- 已知的限制:一般帳號在成為管理員**之前**被別人加上的 Passkey,之後也算數。「系統管理員的 Passkey」列出每個人全部的 Passkey;一次性代碼會移除原有的。

**管理自己的 Passkey**:每個帳號最多 20 個。除了上述的系統管理員,新增需要目前的密碼,啟用兩步驟驗證時還要驗證碼或備用碼,所以只拿到別人的工作階段無法留下後門;沒有密碼的帳號(以第三方登入建立)和變更密碼一樣,要先請管理員設定密碼。改名與移除不需要密碼(系統管理員移除時要剛證明過 Passkey,§6.4)。移除時在同一筆交易登出其他裝置:用那個 Passkey 登入的人不會留在裡面。移除當下正在用它登入的也不會:建立工作階段的交易會再確認那個 Passkey 還在。

**一次性代碼**(`auth/codes.rs`):系統管理員不用密碼就能建立 Passkey 並登入的方法。由 `filetag-server recover-admin [帳號] [網址]`,或系統管理員在「管理 → 使用者」發出,給另一位系統管理員或自己。拿到代碼就等於拿到帳號,所以:

- 80 位元亂數,30 分鐘內有效,只能用一次;只存 SHA-256。每個帳號最多一個,新的取代舊的。
- 網頁 `/passkey` 不必登入,由連結(代碼在 `#` 之後,瀏覽器不會送出,頁面一開啟就從網址列移除)或手動輸入取得代碼,說明會發生什麼事,按下按鈕才送出。挑戰值綁定代碼的雜湊與網址。
- 使用時在同一筆交易:再確認代碼有效、帳號仍是啟用中的系統管理員,刪除代碼,移除原有的 Passkey 並登出所有裝置,存入新的 Passkey。同時使用兩次只有一次成功。
- 在網頁上發出,每次都要用發出者自己的 Passkey 簽章,只對這一個對象、這個工作階段有效,用一次;所以偷到的工作階段(cookie)本身拿不到代碼。發出的交易內再確認他仍登入、簽章的 Passkey 還在、兩人都是啟用中的系統管理員。簽章不對的回答一律相同,次數以帳號計算(§7.4)。
- 資料表記下發出的人(`issued_by`,終端機為 `NULL`)。為自己發出的代碼只新增 Passkey,什麼都不移除:用於第二個網址或裝置,以及換網域之前。發出的人在使用當下也必須仍是啟用中的系統管理員;他的工作階段全部撤銷(停用、重設、救援、變更密碼),或他登出自己的其他裝置(一台或全部)、移除自己的 Passkey 時,他發出的代碼全部失效:可能是被趕出去的人發出的。終端機或別人發出的不受影響。
- 「系統管理員的 Passkey」卡片列出每一位系統管理員的所有 Passkey(名稱、網址、新增與最後使用的時間),讓人看出不認得的,以及誰還沒有這個網址的。這裡不能使用 Passkey,或自己沒有這個網址的 Passkey 時,以原因取代按鈕。
- 帳號被停用、其 Passkey 被全部移除(下表第一列)時,給它的代碼失效。帳號**自己**變更密碼時不會,否則知道密碼的人能取消本人的代碼。
- 無效的代碼一律是同一個回答,不分打錯、過期或用過;失敗只計入來源 IP(§7.4)。
- **網址只取自命令列**,不取自 `user_passkeys.origin`:那是用戶端聲稱的,連結可能因此指向攻擊者的網站。它必須是能使用 Passkey 的網址,而且之後沒有別的內容,否則在更改任何東西之前就結束。輸出到終端機時另外印出 QR code。
- 系統管理員還能用密碼登入時,指定網址仍然重設密碼:知道舊密碼的人不能留在裡面。

**終端機**(`recover-admin`)都會恢復權限與啟用狀態,並立刻移除該帳號的兩步驟驗證與所有 Passkey、登出所有裝置:

| 指令 | 系統管理員能用密碼時 | 只能用 Passkey 時 |
|---|---|---|
| `recover-admin [帳號]` | 新密碼 | 一次性代碼,在網站的 `/passkey` 輸入;密碼不變,它本來就不能用來管理 |
| `recover-admin [帳號] [網址]` | 新密碼與代碼,附連結與 QR code | 代碼,附連結與 QR code |
| `recover-admin --password [帳號]` | 新密碼 | 新密碼,並回到未啟用。**其他**系統管理員(包括停用的)的密碼換成沒有人知道的、登出並列出名稱:很久沒有用的密碼可能早已外流 |

**第二個網址或換網域**:Passkey 只在建立時的網址有效。搬走之前,先在原本的網址為自己發一個一次性代碼,到新的網址使用,兩邊的 Passkey 都保留。沒有事先準備時用終端機,再為其他管理員發代碼。電視、舊平板與區域網路裡的 http 請用另一個一般帳號。

**收回帳號時**:

| 動作 | Passkey |
|---|---|
| 管理員重設密碼、重設兩步驟驗證;`recover-admin` | **全部移除**:其中可能有別人加的,或在遺失的手機裡。只能用 Passkey 的系統管理員,之後要用一次性代碼才能管理 |
| 停用帳號 | 不能登入;重新啟用後恢復 |
| 刪除帳號 | 一併刪除 |
| 自己變更密碼、登出其他裝置 | 保留,自己發出的一次性代碼失效;「我的帳號」提醒變更密碼並移除不認得的 |
| 自己移除 | 移除那一個並登出其他裝置,自己發出的一次性代碼失效。先變更密碼,對方就不能以密碼再加一個;但系統管理員的 Passkey 在移除之前,都能用發給自己的代碼再加,所以移除後要再看一次清單,把不認得的全部移除 |

---

## 7. 並發與安全

### 7.1 資料庫並發模型

**核心原則:資料庫由 API Server 單一進程負責所有寫入。** 掃描器只產生記錄,由 Server 攝入(§3.4),寫入路徑因此只有一條。SQLite 與 PostgreSQL 都是一條寫連線 + 4 條唯讀連線;每日備份期間另開一條自己的唯讀連線,不占用這 4 條。

SQLite 每條連線必設的 PRAGMA:

```sql
PRAGMA journal_mode = WAL;      -- 寫入時讀者不被擋（單寫多讀）
PRAGMA busy_timeout = 5000;     -- 撞鎖時等 5 秒,而非立即報 SQLITE_BUSY
PRAGMA foreign_keys = ON;       -- 預設是關的,務必每條連線開啟
PRAGMA synchronous = NORMAL;    -- WAL 下安全且快
```

寫連線由一個 Mutex 序列化所有寫入(`Db::write*`),根除 "database is locked";唯讀連線(`Db::read*`)在 WAL 下可並發讀取。

> **WAL 維護**:WAL 檔會隨寫入成長,每日維護與正常停止時以 `PRAGMA wal_checkpoint(TRUNCATE)` 併回資料庫檔。因此正常停止後單獨複製 `filetag.db` 就是完整的。當掉、被強制結束,或停止時正在備份或搬移,`-wal` 可能仍含最新的變更(後兩者紀錄會有警告),須一起複製。

> **吞吐天花板**:單寫者讓寫入完全序列化——本機單實例足夠,但「多人同時貼標 / 大量攝入」會排隊。WAL + `busy_timeout` 可吸收尖峰;PostgreSQL 目前也只用一條寫連線,不會因此變快;要更高的寫入併發或水平擴展多實例,還需把掃描工作與登入限流改為跨實例共享——目前都只在單實例成立。

> **PostgreSQL 的統計資訊**:掃描處理了一萬項以上時,結束後立即執行 `ANALYZE files`(20 萬個檔案約 0.1 秒)。autovacuum 要幾分鐘內才會做,在那之前仍照原來的少數檔案規劃查詢:實測 20 萬個檔案的標籤搜尋要 2 至 3 秒,之後不到 0.1 秒。

> **PostgreSQL 的連線**(`db/pg.rs`):在自己的小型 tokio runtime 上執行,對其他程式碼仍是同步介面。唯讀連線設 `default_transaction_read_only`。寫連線持有工作階段層級的 advisory lock,第二台伺服器會被拒絕(§2.4)。連線中斷時,進行中的交易整筆失敗,下一個請求自動重新連線;keepalive 讓雙方在一分鐘左右發現對方已消失。伺服器旁的指令(`export-database`、`recover-admin`)不取得這個鎖,可與伺服器同時執行。

攝入採批次 UPSERT(交易內每數百~千筆 commit 一次),搭配 §3.4 的 `scan_start` 機制偵測外部刪除:

```sql
INSERT INTO files (storage_id, path, is_dir, size_bytes, modified_at_fs, created_at_fs, last_scanned, created_at, path_status)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 'ok')
ON CONFLICT(storage_id, path) DO UPDATE SET
  is_dir         = excluded.is_dir,
  size_bytes     = excluded.size_bytes,
  modified_at_fs = excluded.modified_at_fs,
  created_at_fs  = excluded.created_at_fs,
  last_scanned   = excluded.last_scanned,
  path_status    = 'ok';
```

### 7.2 密鑰管理

**主金鑰(KEK)由環境變數注入,絕不與資料庫放在一起。**

- `APP_MASTER_KEY`:32 bytes,base64 編碼,經環境變數提供。未設定時使用 `APP_KEYFILE` 指定的 keyfile,不存在則產生一把(權限 `0600`);它應放在**資料目錄之外**。
- **以 AES-256-GCM 加密的內容**:`user_2fa.totp_secret`,`database.json` 裡的 PostgreSQL 密碼(§2.4),以及 `storage_providers.config` 裡 NAS 帳號的密碼(§2.2)。換了主金鑰後,NAS 的密碼要在儲存空間的設定重新輸入。
- **不儲存**:OAuth client secret 只從環境變數讀取,不寫入資料庫或檔案。
- 換了主金鑰就讀不出 `database.json`,伺服器會拒絕啟動並說明原因。改用 `DATABASE_URL` 指定同一個資料庫即可(由系統建立的帳號,先以 `ALTER ROLE … PASSWORD` 設定新密碼)。
- **不加密**(以單向 hash 處理):`users.password_hash`(bcrypt)、`user_backup_codes.code_hash`、`passkey_codes.code_hash` 與 refresh token(SHA-256)。

密文格式為 `keyid:base64(nonce‖ct)`,`keyid` 是金鑰 SHA-256 的前 4 個位元組(十六進位),用來分辨密文屬於哪一把金鑰。**金鑰輪替未實作**:伺服器一次只使用一把主金鑰。

其他規則:

- API 回應與日誌都不含憑證,也不含解密後的明文。
- **錯誤回應不外洩內部細節**:不把 SQL 錯誤、stack trace、檔案系統路徑回給客戶端(資訊洩漏);對外用通用錯誤碼,細節只寫伺服器端日誌(寫入時所指的項目剛被別人刪除,即外鍵違反,回 404,不算伺服器錯誤),且日誌同樣不含 token / 明文憑證。
- **伺服器自己的檔案只給執行它的帳號**(Unix;同一台主機上的其他帳號不受應用程式的權限規則約束):SQLite 檔在 SQLite 開啟之前就以 `0600` 建立(`-wal`、`-shm` 跟著它;`DB_PATH` 是符號連結時建立在它所指的位置),不是建立後才改,否則那一瞬間開啟它的人可以一直讀下去。縮圖就是檔案的內容,所以快取的資料夾是 `0700`、檔案 `0600`;舊版留下的 `thumbnails/` 在啟動時改為 `0700`。`DATA_DIR` 由伺服器建立時是 `0700`,已經存在的維持原狀(可能是刻意設定的)。備份見 §8.11。
- **遺失主金鑰 = 2FA 需重新設定**(`database.json` 見上)。已啟用 2FA 的帳號仍可用備用碼登入並停用 2FA,或由管理員重設。

#### 抗量子(PQC)

量子電腦會破解以橢圓曲線或 RSA 協商的金鑰(P-256、X25519…),而且今天錄下的連線可以留到以後再解。對稱式加密與雜湊只要金鑰夠長就不受影響。各處的做法:

| 用途 | 演算法 | 說明 |
|---|---|---|
| 資料庫敏感欄位 | AES-256-GCM | 256 位元對稱金鑰,已抗量子 |
| 登入憑證 | HMAC-SHA256(金鑰 ≥ 32 位元組)| 只有伺服器自己簽發與驗證,不需要公開金鑰簽章。用 ML-DSA 不會更安全,憑證卻會大到放不進 cookie |
| refresh token、PKCE | 256 位元亂數與 SHA-256 | 已抗量子 |
| 備用碼、一次性代碼(§6.5)| 80 位元亂數與 SHA-256 | 只能用一次;無法從雜湊值逐一嘗試還原。只有兩段(40 位元)的舊備用碼仍可使用,停用再重新啟用兩步驟驗證即可換新 |
| 伺服器對外的 TLS(OAuth、PostgreSQL)| **X25519MLKEM768**(RFC 10024;ML-KEM 為 FIPS 203)| `tls.rs`:只用 TLS 1.3;對方不支援 ML-KEM 時退回 X25519,不使用 P-256 |
| 使用者連到伺服器的 TLS | 由反向代理決定 | README 列出各代理啟用的條件 |
| Passkey 登入(§6.5)| ML-DSA;**例外**:Ed25519、P-256 | 只驗證裝置的簽章 |

- 做不到的部分:網站憑證仍以 ECDSA / RSA 簽署,因為公開的憑證機構還沒有簽發抗量子憑證。偽造它必須在連線當下就有量子電腦,無法事後破解。TOTP(RFC 6238)固定用 HMAC-SHA1,否則多數驗證器 App 不相容;同樣是對稱式。
- **Passkey 是唯一的例外**:多數裝置只會 P-256(ES256)或 Ed25519,不接受就等於沒有這個功能。簽章只在登入的當下有效,錄下來日後破解也沒有用;要偽造,必須在當時就有量子電腦並知道該 Passkey 的公開金鑰。因此只在 `auth/webauthn.rs` 驗證 Passkey 時允許,其餘照舊;裝置支援 ML-DSA(FIPS 204)時優先使用。
- `deny.toml` 禁止 `p256`、`rsa`、`ring` 等函式庫再經由其他依賴進來。`cargo deny check` 是 PR 唯一必要檢查 `ci` 的一部分:動到 `Cargo.toml`、`Cargo.lock`、`deny.toml` 的 PR 必跑,沒通過就不能合併;另外每週對 `main` 再跑一次(新公告的漏洞)。

**到 PostgreSQL 的 TLS**:

- `DATABASE_URL` 預設加密並完整驗證憑證與主機名稱,除非主機就是本機(loopback 或 Unix socket)。`sslmode` 只有 `disable`(關閉)與 `require` / `verify-ca` / `verify-full`(三者都完整驗證);沒有 `prefer`,因為它會在對方聲稱不支援加密時改用明文。`sslrootcert` 指定自己的 CA;否則只信任公開的憑證機構。
- **只支援 PostgreSQL 18 以上**(§2.4),原因之一就是加密連線:它的 `ssl_groups` 可列出多種金鑰交換方式,預設 `X25519:prime256v1`,所以有雙方都接受的選項(X25519)。
- 預設值不抗量子。搭配 OpenSSL 3.5 以上時設 `ssl_groups = 'X25519MLKEM768:X25519'`(官方 `postgres:18` 映像符合);也需要連線的其他程式若只會 P-256,再加上 `:prime256v1`。

### 7.3 路徑穿越防護

**在 Storage Provider 抽象層設單一收斂點**:每個吃 `path` 的方法都先 resolve 並驗證仍在 root 內。本地 provider(`LocalProvider::resolve`)的步驟:

1. `clean_rel`:拒絕控制字元與(Windows 的)磁碟代號;開頭的 `/` 略去,一律當成相對於 root;`..` 以虛擬的 `/` 為頂端做詞法消除,所以爬不出去。
2. 從 root 逐層往下,每一層的名稱都要與資料夾列出的相同(見下)。
3. 遇到符號連結就解析出實際位置,必須仍在 root 之內。以路徑元件比較,`/root-evil` 不會被當成在 `/root` 內。
4. 實際位置屬於伺服器自己的檔案時,視為不存在。
5. 開檔後再核對實際開啟的就是剛才找到的那個檔案(`verify_opened`),避免檢查與開啟之間被換成符號連結;不是就重來,連續 5 次都不是則視為不存在。Linux 由核心回報已開啟檔案的位置(`/proc/self/fd`);其他系統只能再找一次比對(macOS 等另外比對 inode),有人在這之間換回去時擋不住。列資料夾同樣以開啟的那個資料夾為準。單獨查詢一個項目的大小與時間(`stat`)不開啟該項目(可能沒有讀取權限,具名管道還會卡住),而是開啟它所在的資料夾、核對位置,再從那個資料夾查它。
6. 送出內容前,以開啟的檔案再判定一次權限(`storage::open_permitted`):先前查的規則可能屬於被換掉的那個檔案。

要點與延伸:

- **名稱必須與資料夾列出的完全一致**(`storage::entry_named`):Windows、macOS 與 exFAT / NTFS / SMB 掛載也接受別的寫法(大小寫、結尾的點、`SECRET~1`、另一種 Unicode 正規化、`::$DATA`),但權限與標籤屬於真正的名稱——只問磁碟「存不存在」,`secret/` 就能繞過對 `Secret/` 的 deny。因此 `resolve` 從 root 逐層往下,每一層都比對該資料夾的實際清單(有快取,找不到時重讀;同一次查詢或列目錄中,每個資料夾最多讀一次)。非 Unicode 的檔名以顯示形式(U+FFFD)對應回真正的位元組。
- **儲存空間內的符號連結**:可以使用,權限由連結所在的路徑決定,但實際位置的規則若明確拒絕,仍然拒絕(`FileInfo.real`、`Resolver::check_item`、`storage::stat_permitted`、`storage::open_permitted`),否則 `Public/link -> ../Secret` 就能繞過對 `Secret/` 的 deny。「明確拒絕」是指那裡的規則對該動作的判定為 deny,或沒提到該動作而 `admin` 的判定為 deny(§6.3.4)。一個連結再經過別的連結時(`Public/l1 -> ../Mid` 之下的 `Mid/l2 -> ../Archive`,或連結的目標本身寫成 `../Mid/l2`),途中每個連結所在的實際位置也算(`FileInfo.via`):`Mid/` 被明確拒絕的人不能經由 `Public/l1/l2` 走到 `Archive/`。繞出儲存空間再回來的連結,外面那一段沒有規則可查。實際位置的規則沒有提到時不算拒絕,因此可以用連結集合一份選集,只授權連結所在的資料夾;換句話說,授權一個資料夾,也就開放了其中連結所指的內容。搜尋、分面與遺失清單只查資料庫,連結底下因貼標、封面或權限規則而被記住的項目,名稱與標籤仍可能出現,但內容與縮圖打不開;掃描不會記住連結底下的項目(§3.4)。硬連結與 bind mount 無法辨識。
- **伺服器自己的檔案**(資料庫、備份、縮圖、金鑰檔、工作目錄的 `.env`)與 `/proc`、`/sys`、`/dev` 視為不存在,即使 root 是 `/`。前者若是符號連結(例如把 `backups` 放到大硬碟),連結與它指到的位置都算,中間還有其他連結、或目標尚未建立也一樣。`backups` 與 `thumbnails` 指到的資料夾裡,所有內容都看不到,因此要連到專用的子資料夾,不要連到檔案庫本身。位置在啟動時決定:執行中才換成連結的,要重新啟動。
- **NAS(`smb`)** 套用相同的 `clean_rel` 與逐層比對名稱。連結(符號連結、junction)一律不列出、不跟隨。開檔後再找一次,途中的項目編號(index number)要相同,否則重來。Samba 預設會自己跟隨符號連結,在協定裡看起來像一般項目。**指向資料夾的**認得出來:底下的項目,NAS 回報的名稱(`Share::named`)不在這個資料夾裡,一律視為不存在(連結本身仍會列出,掃描時算作「無法讀取」)。**認不出來的**是指向單一檔案的連結(NAS 回報的就是連結的名稱),以及伺服器不回報名稱時的資料夾連結(指回上層的除外);這些內容適用連結所在位置的規則,可以繞過對原位置的 deny。要避免就在 NAS 關閉跟隨(`follow symlinks = no`),新增儲存空間的表單也有提醒。
- 其他遠端 provider(未實作;S3 key、FTP path)在組遠端路徑前須套用**相同的 `clean_rel` 與前綴檢查**。
- **路徑防護與授權是兩層,都要做**:resolve 通過後,仍須跑 §6.3 的 `read` 權限檢查;絕不把使用者傳入的 path 直接拿去開檔或交給遠端 client。
- **遠端來源的 SSRF 防護**(`storage/smb.rs` 的 `refused`):位址只有具系統層級 `manage` 的人能設定(不必是系統管理員,§2.2)。NAS 就在私有網路裡,所以**允許私網段**;拒絕的是伺服器自己(loopback、`0.0.0.0/8`)、link-local(含 `169.254.169.254`)、群播,以及其他雲端 metadata 位址(`100.100.100.200`、`192.0.0.192`、`168.63.129.16`、`fd00:ec2::254`、`fd20:ce::254`)。先解析名稱、逐一檢查 IP(IPv4-mapped 的 IPv6 也換回 IPv4),再連到**檢查過的那個 IP**,不重新解析(防 rebinding)。日後 S3 等以 `link()` 302 / 預簽名 URL 轉址時,還須驗證目標主機。

### 7.4 登入與端點防護

驗證端點需防自動化攻擊:

- **登入速率限制**:登入的密碼連續失敗達 `LOGIN_MAX_FAILS`(預設 5)次,鎖定 `LOGIN_LOCKOUT`(預設 15 分鐘);以「帳號 + IP」、IP、帳號三種門檻計算(§8.11)。驗證碼,以及已登入者再次輸入的密碼,只以帳號計算,次數與時間相同。超過長度上限的帳號名稱同樣計入 IP 的失敗次數。「是否已鎖定」與「計入這次失敗」是同一步:同時送出再多次,得到「錯誤」這個答覆的也不超過門檻的次數,其餘(包括剛好猜對的)一律回答已鎖定。Passkey 例外:開始檢查時尚未鎖定、而且簽章正確的,一律接受並歸零失敗次數。簽章猜不出來,而且每份只能用一次;同一份同時送出多次時,重複的那些會計入失敗,不能因此連成功的那一個也拒絕。
- **Passkey**:沒有帳號名稱,改以該 Passkey 計算;同一 IP 的失敗與密碼合併計算(§6.5)。
- **一次性代碼**:只計入 IP 的失敗次數。沒有帳號可以計算;若共用一個計數,任何人都能讓所有代碼被鎖定。發出代碼時的簽章則以發出者的帳號計算,和驗證碼一樣;鎖定時只是暫時不能發出代碼,不影響登入。
- **解除鎖定**:管理員重設密碼或 2FA 時,一併解除該帳號的鎖定(IP 的鎖定除外)。`recover-admin` 是另一個程序,只改資料庫,所以計入失敗時會記下它想猜的是哪一份密碼雜湊、驗證器 secret(或哪些 Passkey);下一次嘗試時若資料庫裡的已經不同,先前的失敗(包括還沒到鎖定次數的)與鎖定都不再算數:它們與新的那一份無關。因此終端機給的新密碼立刻可用。本人變更密碼也會解除密碼的鎖定,但不解除驗證碼的:只知道密碼的人不能靠變更密碼換來更多次猜驗證碼的機會。IP 的鎖定不受影響(從同一個位址輸錯達 4 倍次數時,仍要等待或換個位址)。
- **列舉防護**:登入失敗訊息不區分「帳號不存在」與「密碼錯誤」,OAuth 與 Passkey 同理。系統管理員只能用 Passkey 時,正確的密碼也得到同樣的回答與計數(§6.5)。
- **一般限流**:所有 API 以 IP 為單位限流(`API_RATE_PER_SEC`、`API_RATE_BURST`,§8.10)。
- **密碼比對的排隊**:比對密碼刻意很慢,同時只進行 CPU 核心數一半的數量,其餘排隊。每個位址(IPv6 為 /64)最多 5 個在排隊或進行中(登入、變更密碼、啟用兩步驟驗證、新增 Passkey 與搬移資料庫的確認合計),超過回 429,否則一個人反覆登入就會讓其他人等上一分鐘。
- **連線的上限**(`serve.rs`;不必登入就能連線,所以另外限制):
  - 每個位址最多 256 條連線,超過的直接關閉。設了 `TRUST_PROXY` 時不限,因為代理的連線屬於所有人,由代理負責。
  - 全部位址合計最多 `MAX_CONNECTIONS` 條(預設 8192;設了 `TRUST_PROXY` 也算),超過的同樣直接關閉:位址夠多的人否則仍能用完開啟檔案數,連已經連上的人也開不了檔案。每條連線還可能開著一個儲存空間的檔案,所以最多只取可開啟檔案數的一半。閒置的連線約佔 10 kB。這擋不住位址夠多的人佔滿連線,只保住伺服器其餘的部分。
  - 新連線要在 `FIRST_REQUEST_TIMEOUT`(預設 15 秒)內送完第一個請求的標頭:連上來的人都有話要說,不說的不必等。
  - 之後每個請求的標頭 150 秒內要送完。閒置的 keep-alive 連線也用同一個時限,所以不能太短:代理多半保留閒置連線 1–2 分鐘,剛要沿用就被關閉會變成錯誤。
  - 請求本體 30 秒沒有進展就放棄(400);慢但持續送的不受影響。
  - **回應沒有時限**:暫停的影片與下載可能好幾分鐘不讀取。只有伺服器邊做邊送的有自己的時限:轉檔的影片 60 秒(§9.9)、ZIP 10 分鐘(§9.10)。
  - 啟動時把可開啟的檔案數提高到系統允許的上限(Unix;常見的預設只有 1024,而每條連線都算一個)。
- **單一請求的上限**:少數幾個請求不可讓其他人等。搜尋與分面最多 20 個標籤條件,要找的檔名最多 100 字(超過回 400);批次貼標最多 2000 個項目、50 個變更(套用與移除合計),重複的條件與變更不計,超過回 400。路徑超過 32767 個 UTF-16 單位(Windows 的上限,其他系統更短)一律「找不到」。名稱(欄位、值、別名、群組)最多 200 字、帳號 64 字、Email 254 字;找值的關鍵字比名稱的上限長時,直接沒有結果。請求本體最多 1 MiB(批次貼標與 ZIP 下載 2 MiB,路徑可能很長;`/api/auth/*` 16 KiB、首次設定 64 KiB,因為不必登入就能送)。
- **搜尋的名額與時限**(§5.14、§8.7):搜尋與分面要讀過大半個資料庫,與呼叫者看得到多少無關。每位使用者同時最多 2 個、全部合計 3 個,其餘的排隊,等了 10 秒還輪不到就回 429;唯讀連線有 4 條(§7.1),所以搜尋總會留一條給其他請求,包括每個請求都要做的身分檢查。同樣會讀過整個儲存空間或所有貼標的也用這些名額(`api/tags.rs` 的 `searching`):遺失清單、清除遺失項目與刪除儲存空間 / 欄位 / 值之前的試算、帶使用次數的標籤樹、未使用的值、值的使用次數。輪到之後最多讀 60 秒,逾時回 503:SQLite 沒有查詢時限,由每條連線的 progress handler 中止(`db.rs` 的 `configure`,只對 `Db::read_within` 的讀取生效,備份另用自己的連線,不受影響);PostgreSQL 的唯讀連線另有每個敘述 60 秒的 `statement_timeout`。呼叫者中途離開時,已經開始的查詢仍會跑完,名額也留到那時。
- **清單的名額**(`api/tags.rs` 的 `listing`):資料夾內容、遺失項目的總數、標籤樹、欄位的值、子值與值的搜尋,平常只要幾毫秒,但隨資料夾、遺失項目或詞彙的數量變長。它們另有名額,不必等搜尋:每位使用者同時 1 個、全部合計 2 個,等待與時限同上。因此一個帳號最多用掉 3 條唯讀連線;搜尋與清單都滿載時(至少兩個帳號),其他請求最多等到其中一個清單讀完,而不是一次搜尋。依規則試算與套用一次只有一個(§5.13),分段進行;其餘端點以索引查少數幾列。
- **不回應的磁碟**(`disk.rs`,NAS 也適用,見 §2.2):網路磁碟斷線時,對它的檔案操作可能一直不返回,也無法中止。每個儲存空間(以根目錄區分)各有 16 個名額,名額留到操作真正返回為止,所以一個卡住的磁碟不會用掉別人的;全部合計最多 256 個,許多儲存空間在同一個斷線的掛載上時,資料庫與登入仍有執行緒可用。操作超過 30 秒沒有進展,就視為磁碟沒有回應:等著它的請求與之後的請求立刻回 503,不再占用瀏覽器的連線;那個操作返回後自動恢復,不必重新啟動。30 秒足以讓休眠的硬碟轉起來;要看很多次磁碟的工作(列大資料夾、批次貼標、讀大檔)每得到一次回應就重新起算,可以做很久;讀完之後的計算不算磁碟沒有回應。關閉檔案也可能卡住(FUSE 掛載),所以離開操作之後還開著的檔案(傳送中的內容、交給外部程式的)關閉時也算是對該磁碟的一次操作(`disk::Held`),不會卡住伺服器的執行緒;啟動外部程式也在另外的執行緒,有時間上限。權限仍在這之前檢查,沒有權限的人看不出磁碟是否卡住。到期的排程掃描在自己的執行緒才碰磁碟,不會擋住備份與其他清理工作。限制:本機磁碟上已經開始傳送的檔案內容不在此列(打包中的 ZIP 也不占用名額,但存取卡住時同樣視為磁碟沒有回應並中斷,NAS 也是,§9.10);FUSE 掛載(rclone、sshfs、mergerfs 等)沒有回應、而伺服器還開著其中的檔案時(例如有人暫停播放那裡的影片),新啟動的外部程式會卡住,因為它開始前要先關閉繼承來的檔案:這段期間其他儲存空間也沒有新的影片 / PDF / WebP 縮圖與轉檔,其他功能照常;至少 16 個儲存空間同時卡住、用完合計的名額時,其他儲存空間的檔案仍要等;只用 `umount -l` 換掉掛載時,舊的操作永遠不會返回,必須重新啟動伺服器;`umount -f` 則會結束它們。
- 失敗計數、鎖定與限流狀態存於記憶體,重新啟動即歸零;鎖定與失敗的登入寫入 §7.5 稽核紀錄。

### 7.5 稽核紀錄

多人、具權限的系統需可回溯「誰、何時、對什麼做了什麼」,以 `audit_log` 表(§4.1)記錄敏感操作:

- **記錄對象**:
  - 登入:`login`、`login.pending`、`login.fail`、`login.locked`(§8.11)、`session.revoke`、`session.replay`(換新過的 refresh token 又被送來,該工作階段因此被登出;附來源位址,§6.4)
  - 帳號:`user.create`、`user.update`、`user.password`、`user.delete`、`user.recover`、`2fa.change`、`passkey.add`、`passkey.remove`、`passkey.code`(發出一次性代碼;沒有 `user_id` = 終端機)、`passkey.recover`(以代碼建立 Passkey;記下移除了幾個)、`admin.passkey`(系統管理員只能用 Passkey 登入:`state` 為 `on`,由誰;終端機停用時為 `off`,沒有 `user_id`)、`group.change`
  - 權限:`perm.grant`、`perm.revoke`
  - 標籤:`tag.apply`、`tag.remove`、`tag.batch`、`tag.rule`、`tag_rule.create`、`tag_rule.delete`、`field_value.merge`、`field_value.delete`、`field_type.delete`
  - 檔案與儲存空間:`cover.set`、`file.forget`、`file.relink`、`storage.create`、`storage.update`、`storage.delete`
  - 資料庫:`database.move`
- 每筆含 `user_id`(已刪使用者 → `NULL`)、`action`、資源、`detail`(JSON,依動作而定)。刪除使用者 / 群組、異動群組成員、合併標籤值(連同欄位)都記下名稱,授予與撤銷權限記下對象(含名稱)與規則內容,資料夾或檔案的權限規則另附 `storage_id` 與 `path`,因為 SQLite 會重用 id。`file.forget` 記下總數與前 10 個路徑,以及一併刪除的權限規則(總數 `rule_count`,與篇幅容許的前幾條)。
- **寫入與被稽核的操作同交易**,確保「做了就一定留痕」;查詢另走唯讀連線。
- **沒有改變就不留紀錄**:停用本來就沒有啟用的兩步驟驗證(設定到一半的 secret 也不動)、登出已經登出的裝置、沒有其他裝置可登出、把本來就不在群組裡的人移出群組,都照常回成功(重複送出結果相同),但不寫紀錄。`session.revoke` 記下登出的裝置數 `count`;連帶失效的一次性代碼(§6.5)另記 `codes`,只有代碼失效時也留一筆。
- 保留 `AUDIT_RETENTION_DAYS` 天(§8.11)。

---

## 8. API 端點規劃

### 8.0 通用約定

- **分頁**:只有搜尋(`?limit=&cursor=`,§8.7)與稽核紀錄(`?limit=&before=`,§8.11)分頁,兩者都以 id 為游標。其他列表一次回傳全部,由前端分批呈現;遺失清單最多 500 項,`total` 為總數。沒有 `sort` 參數,排序在前端進行。
- **搜尋 filter**:多個 filter 之間為 **AND**(全部條件需同時滿足)。
- 除了登入流程(`login`、`2fa/verify`、`refresh`、`logout`、`providers`、`oauth`、`passkey/start`、`passkey/login`、`passkey/code/start`、`passkey/code`)、`/api/health` 與首次設定(§8.12),所有端點都需要登入,未登入回 `401`;無權者回 `403`(§6.3)。
- `403` 且 `error` 為 `confirm with your passkey`:有權限,但要先以 Passkey 確認(`POST /api/auth/passkey/confirm`),再送一次同樣的請求(§6.4)。
- 欄位與標籤值登入即可讀取;新增、修改、刪除、合併與使用次數需系統層 `manage`。
- `GET /api/health` 供健康檢查使用(§8.11)。

### 8.1 驗證

```
POST /api/auth/login                    帳號密碼登入
POST /api/auth/logout                   登出（撤銷 Refresh Token）
POST /api/auth/refresh                  更新 Access Token
GET  /api/auth/me                       取得當前使用者資訊
POST /api/auth/password                 變更自己的密碼

GET    /api/auth/sessions               列出自己已登入的裝置（§6.4）
DELETE /api/auth/sessions/:id           登出單一裝置
POST   /api/auth/sessions/revoke-others 登出其他所有裝置

GET  /api/auth/providers                已設定的第三方登入；`admin_passkey`：系統管理員只能用 Passkey 登入
GET  /api/auth/oauth/:provider          第三方登入跳轉（github / google）
GET  /api/auth/oauth/:provider/callback 第三方登入回調

POST /api/auth/2fa/verify               登入的第二步：驗證碼或備用碼
POST /api/auth/2fa/setup                產生 TOTP secret 與 otpauth 網址（QR code 由前端繪製）
POST /api/auth/2fa/enable               驗證並啟用 2FA：附 `code` 與目前密碼 `password`;只能用 Passkey 的系統管理員可改附 `for: "twofa"` 的簽章 `signed`（§6.4）;回傳 10 組備用碼,只有這一次
POST /api/auth/2fa/disable              停用 2FA

POST   /api/auth/passkey/start          登入用的挑戰值（`navigator.credentials.get` 的選項）
POST   /api/auth/passkey/login          以 Passkey 登入
POST   /api/auth/passkey/confirm        重要操作前以自己的 Passkey 確認（§6.4），5 分鐘內有效；body 為 `for: "session"` 的簽章
POST   /api/auth/passkey/code/start     一次性代碼的第一步：回傳帳號名稱、是否只新增（`adds`），與 `navigator.credentials.create` 的選項
POST   /api/auth/passkey/code           以代碼存入新的 Passkey（代碼、名稱與瀏覽器的回答）並登入
POST   /api/auth/passkey/sign/start     已登入者以 Passkey 同意一件事的第一步    body: { for: "code", user }（給 `user` 的一次性代碼）、{ for: "add" }（新增自己的 Passkey）、{ for: "turnon" }（啟用「系統管理員只能用 Passkey 登入」）、{ for: "twofa" }（啟用兩步驟驗證）或 { for: "session" }（重要操作前確認仍是本人）;回傳 `navigator.credentials.get` 的選項,限自己在這個網址的 Passkey,沒有時回 409
GET    /api/auth/passkeys               列出自己的 Passkey
POST   /api/auth/passkeys/start         新增的第一步：附目前密碼（與驗證碼），取得 `navigator.credentials.create` 的選項；只能用 Passkey 的系統管理員改附 `for: "add"` 的簽章 `signed`（§6.5），否則 403
POST   /api/auth/passkeys               新增（名稱與瀏覽器的回答）
PUT    /api/auth/passkeys/:id           改名
DELETE /api/auth/passkeys/:id           移除，並登出其他裝置
```

> 備用碼無法再次取得;停用再重新啟用 2FA 即產生新的一組。

### 8.2 Storage Provider

```
GET    /api/storages            列出所有儲存來源
POST   /api/storages            新增儲存來源（需系統層 `manage`）
PUT    /api/storages/:id        修改儲存來源（需該儲存空間的 `manage`;見 §8.10）
DELETE /api/storages/:id        刪除儲存來源（需該儲存空間的 `admin`）
POST   /api/storages/:id/scan   觸發掃描
GET    /api/storages/:id/status 查詢掃描進度（已處理數 / 階段 / 讀不到的地方數）
POST   /api/storages/:id/scan/cancel  取消進行中的掃描（需要被掃描資料夾的 `manage`;掃描整個儲存空間時為根目錄）
```

其餘見 §5.8、§8.9 與 §8.10。

### 8.3 檔案瀏覽

```
GET /api/files?storage_id=&path=  列出資料夾（即時列表 + 既有 files 列 JOIN;省略 path 為根目錄）
GET /api/files/:id              取得單一檔案 / 資料夾資訊
GET /api/files/:id/thumbnail    取得縮圖
PUT /api/files/:id/thumbnail    設定資料夾的封面 {thumbnail_path}（會 materialize 圖片的 files 列;對象是檔案或儲存空間的根目錄時回 400,同 PUT /api/storages/:id/cover）
```

### 8.4 欄位種類與欄位值

```
GET    /api/field-types                     列出所有欄位種類
POST   /api/field-types                     新增欄位種類
PUT    /api/field-types/:id                 修改（含 allow_multi）
DELETE /api/field-types/:id                 刪除欄位種類

GET    /api/field-types/:id/values          列出根節點值
GET    /api/field-values/:id/children       列出子節點
POST   /api/field-values                    新增欄位值
PUT    /api/field-values/:id                修改欄位值（移動時更新 path,並防環;同時改名與移動時,新名稱只和新位置的同層比對）
DELETE /api/field-values/:id                刪除（含所有子孫；回傳前先以 ?dry_run=1 取得影響數,見 §5.11）
POST   /api/field-values/:id/merge          合併:把本值（不可有子值）併入同欄位的目標值並改貼所有引用    body: { target_id }
GET    /api/field-values/:id/usage          使用統計（直接套用數 / 子孫合計;需系統層 `manage`）
GET    /api/field-types/:id/unused          列出該欄位種類下未被使用的值（需系統層 `manage`）
GET    /api/field-values/search?q=&field_type_id=&limit=   跨欄位找值（limit 預設 50,最多 200;§5.12）
```

### 8.5 標籤別名

```
GET    /api/field-values/:id/aliases        列出別名
POST   /api/field-values/:id/aliases        新增別名
DELETE /api/field-values/:id/aliases/:aid   刪除別名
```

### 8.6 標籤套用

```
GET    /api/files/:id/fields                    取得欄位值（直接套用 + 動態繼承的脈絡）
POST   /api/files/:id/fields                    對已存在的 files 列套用欄位值
DELETE /api/files/:id/fields/:field_type_id     移除某欄位

# 依路徑貼標（即時列表場景；必要時 lazy materialize files 列,見 §5.9）
POST   /api/storages/:id/tags                   body: { path, field_type_id, field_value_id }

# 批次貼 / 去標（多選；見 §5.11）
POST   /api/tags/batch                          body: { targets:[{storage_id,path}], apply:[{field_type_id,field_value_id}], remove:[field_type_id], remove_values }（§8.9）
```

### 8.7 搜尋

```
GET /api/search
  ?filters[0][field_type_id]=1
  &filters[0][field_value_id]=2
  &filters[0][strict]=false
  &filters[1][field_type_id]=3
  &filters[1][field_value_id]=7
  &filters[1][strict]=true
  &name=第2話 png               # 檔名包含這些詞（§5.14）;與 filters 至少要有一個
  &storage_id=1                 # 可省略 = 全部儲存空間
  &inherit=1                    # 含繼承（§5.7）
  &limit=50&cursor=...          # 每頁 1–500 項（預設 50）;cursor 為上一頁的 next_cursor
```

一頁不滿 `limit` 項就是最後一頁;例外是檢查了 10000 個看不到(或被下層標籤覆蓋)的項目仍湊不滿一頁(找檔名時看不到的不計,§5.14),此時先回傳已找到的(可能是 0 項)。只有確定後面還有呼叫者看得到、也符合的項目時才帶 `next_cursor`(下一頁從那一項開始),為此會把剩下的候選看完;否則「還有更多」就洩漏了看不到的項目有多少。

結果中上次掃描找不到的項目帶 `missing: true`(其標籤仍有效,所以仍會列出);介面標示「⚠ 遺失」,具系統層 `manage` 者可由此前往遺失項目頁。

> **條件間僅 AND**(§8.0)。以下未實作,可在日後擴充:同一欄位多值的 OR(`field_value_id` 接受清單)、跨欄位的 NOT(排除某標籤),或「標籤群組」做 (A OR B) AND C 這類組合;查詢層改以條件樹組裝 SQL。

> **分面計數**:符合目前條件的項目中,各欄位值的命中數,由另一個端點 `GET /api/search/facets` 提供(§5.12、§8.9)。

### 8.8 使用者、群組與權限管理

```
GET    /api/users                               列出所有使用者（Admin）
POST   /api/users                               新增使用者（Admin）
PUT    /api/users/:id                           修改使用者（Admin;見 §8.9）
DELETE /api/users/:id                           刪除使用者（Admin）

# 群組:都需要系統管理員
GET    /api/groups                              列出群組
POST   /api/groups                              新增群組
DELETE /api/groups/:id                          刪除群組
GET    /api/groups/:id/members                  列出成員
POST   /api/groups/:id/members                  加入成員    body: { user_id }
DELETE /api/groups/:id/members/:user_id         移除成員(群組或使用者不存在回 404;本來就不是成員回 204,不留稽核紀錄)

# 通用授權（principal = user | group;resource = system | storage | file）
GET    /api/permissions?resource_type=&resource_id=   列出權限規則（系統管理員;兩個參數皆可省略）
POST   /api/permissions                         新增權限規則
DELETE /api/permissions/:id                     刪除權限
GET    /api/storages/:id/permissions            列出某儲存來源的權限（需該儲存空間的 `admin`）
GET    /api/permissions/effective?user_id=&resource_type=&resource_id=   某使用者的有效權限（系統管理員;§6.3）

GET    /api/audit                               稽核紀錄（系統管理員;§8.11）
```

### 8.9 v0.6 新增 / 調整的端點

```
GET    /api/field-types/:id/tree          整棵值樹 + 別名;具系統層 `manage` 者另附使用次數(`direct`、`subtree`,否則省略)
DELETE /api/field-types/:id?dry_run=1     刪除欄位的影響數(不刪)
GET    /api/field-values/:id              單一值(含欄位名、麵包屑、別名)
GET    /api/search/facets                 分面計數 {fields, only_first}(參數同 /api/search,可無條件;`limit` 為每個欄位最多列出的值,預設 30、最多 200,`more` 為未列出的個數;`only_first` 不為 null 時只統計了前這麼多項)
GET    /api/search?...&inherit=1          含繼承搜尋
GET    /api/storages/:id/tags?path=       依路徑取有效標籤
GET    /api/storages/:id/{preview,raw,text,archive,thumbnail}?path=
                                          依路徑預覽(不需 files 列);資料夾縮圖取封面,沒有封面或呼叫者看不到它時,取第一張他看得到的圖,其次 PDF,再其次影片(§9.8)
GET    /api/files/:id/text                文字預覽(前 TEXT_PREVIEW_CAP 位元組,JSON;自動判斷 UTF-8 / UTF-16 / Big5 / GBK / Shift_JIS 等編碼;UTF-8 檔案夾雜少數壞位元組時仍視為 UTF-8,壞的位置顯示 �)
GET    /api/storages/:id/missing?count=1  只回傳遺失項目數(介面徽章用)
PUT    /api/users/:id                     啟用 / 停用、重設密碼、`reset_2fa` 移除遺失的兩步驟驗證(除了啟用,皆會登出該使用者;兩種重設也移除其 Passkey)
POST   /api/users/:id/passkey-code        發出一次性代碼(§6.5)→ 201 {code};body 為上述 `for: "code"` 的簽章;雙方都須是啟用中的系統管理員
GET    /api/admin-passkey                 { state: `off`、`new` 或 `on`, admins: 啟用中的系統管理員與其 Passkey }(系統管理員)
POST   /api/admin-passkey                 從此系統管理員只能用 Passkey 登入(§6.5)→ 204;body 為上述 `for: "turnon"` 的簽章(系統管理員)
POST   /api/auth/password                 自助變更密碼(驗證目前密碼、限流;其他裝置登出,本裝置換發新 token)
POST   /api/auth/2fa/disable              需附目前驗證碼或備用碼;沒有啟用時不需要,什麼都不改(§7.5)
GET    /api/auth/me                       另回傳 twofa_enabled、is_admin(系統層 admin)、can_manage(系統層 manage)、access_ttl_secs、access_left_secs(這個請求的 access token 還剩幾秒)、admin_needs_2fa(有 admin 權限,但因 `REQUIRE_ADMIN_2FA` 要先啟用 2FA 才生效)、admin_passkey(§6.5:`no`;`first` 請先建立 Passkey;`needed` 用 Passkey 登入後 admin 才算數;`yes` 已證明)
GET    /api/groups/:id/members            群組成員
GET    /api/permissions                   所有權限規則,附主體名稱與資源標籤(系統管理員)
GET    /api/permissions/effective?user_id=&resource_type=file&storage_id=&path=
                                          依路徑查有效權限(未 materialize 的路徑也可);已計入 `REQUIRE_ADMIN_2FA`、系統管理員的 Passkey(有就算證明過)與符號連結實際位置的拒絕規則
```

- `POST /api/permissions` 對資料夾 / 檔案可改傳 `storage_id` + `path`:於同一交易 materialize `files` 列後授予;授予被拒則一併回滾。授予前檢查主體存在。
- 群組成員異動、使用者更新、密碼變更皆寫入 `audit_log`(`group.change` / `user.update` / `user.password`)。
- 前端新增「我的帳號」(變更密碼、2FA 設定:QR code 以 SVG 元素繪製、備用碼僅顯示一次)與「管理」(使用者、群組、權限規則與有效權限檢查、稽核紀錄)頁面。

```
# 自動貼標籤規則(§5.13;都需要系統層 manage)
GET    /api/tag-rules                     規則清單;`works` 為 false 表示目前停擺
POST   /api/tag-rules                     新增    body: { storage_id?, folder?, files, folders, test, text, field_value_id };限定範圍時需該處的 read 與 write_meta
POST   /api/tag-rules/preview             試算(同上的 body,不儲存)→ {count, new, first}
DELETE /api/tag-rules/:id                 刪除規則,標籤保留
POST   /api/tag-rules/:id/apply           套用到現有項目 → {count}
```

- `PUT /api/field-types/:id` 為**部分更新**(`name` / `allow_multi` / `description` 皆可省略)。
- `GET /api/field-values/:id/aliases` 回傳 `[{id, alias}]`。
- `POST /api/tags/batch` 另接受 `remove_values: [{field_type_id, field_value_id}]`。
- `DELETE /api/permissions/:id` 需對該權限的資源具 `admin`;解除拒絕規則另有限制(§6.3.1)。

### 8.10 儲存空間、掃描與遺失項目(v0.6 後續)

```
POST   /api/storages                      新增(需系統層 `manage`);`type` 為 `local`(預設)時 root_path 必須是伺服器上既有的絕對路徑資料夾,為 `smb` 時改帶 smb {host, port, share, folder?, username, domain?} 與 password,連得上才會新增;可帶 scan 設定
PUT    /api/storages/:id                  部分更新 name / root_path(限 local)/ smb、password(限 smb)/ scan;需該儲存空間的 `manage`;更改 root_path 或 smb 設定另需系統層 `manage`(§6.4),掃描進行中時回 409;host、port、username、domain 有變就必須附 password。類型不能改。smb 只出現在列表,且只給系統層級的 manage;password 一律不傳回
DELETE /api/storages/:id?dry_run=1        刪除影響數 {files, tagged, permissions}(不刪)
POST   /api/storages/:id/scan             {path?}:整個儲存空間或單一資料夾(需該路徑的 manage;單一資料夾另需 read,§6.4)
GET    /api/storages/:id/missing          {total, can_manage, items:[{file, tags, permissions, only_below, candidate}]},依序為本身帶有權限規則、本身或其下帶有標籤 / 封面 / 權限、其餘
POST   /api/storages/:id/missing/forget   {ids?, all_unused?, below?, dry_run?}:清除遺失紀錄(標籤一併刪除);`all_unused` 不會刪除底下仍帶有資料的資料夾;`below` 連同 `ids` 中資料夾底下的遺失紀錄;`dry_run` 只回傳會清除幾筆
POST   /api/files/:id/relink              {path}:把標籤、封面、權限接到新位置;資料夾連同底下紀錄一起搬,回應前先到磁碟確認它們在不在(不等掃描),之後自動重掃(新位置經由符號連結到達,或已有掃描在進行時除外,§3.4)
PUT    /api/storages/:id/cover            {folder, image?}:設定 / 清除資料夾封面
```

- **權限規則不隨管理權限搬移**:`relink` / `forget` 需要儲存空間的 `manage`,以及該項目(relink 另含目的地)的 `read` 與 `manage`:紀錄帶著名稱與標籤,讀不到的不能搬到讀得到的地方,也不能清除(遺失清單本來就只列出讀得到的)。`relink` 資料夾時,來源與目的地其下每一處都要符合。清除帶有權限規則的項目還需要能撤銷其中每一條規則(該處的 `admin`;deny 另有 §6.3.1 的限制)。`below` 先到磁碟確認 `ids` 確實不在(已回到原位或無法確認時一律不清除),底下只清除仍為 missing、看得到(`read`)且逐列符合上述條件者,其餘留在清單上。`relink` 時,每一條隨之搬移的權限規則,都要在該規則原本與新的位置有 `admin`,且比照撤銷與授予的限制:deny 不得超出自己在原處的權限,grant 不得超出自己在新處的權限(§6.3.1,系統管理員的例外亦同)——否則只有 `manage` 的人就能把 deny 搬離原資料夾,或把 grant 接到別的資料夾。
- **改名或搬走後,規則要對應才會跟過去**:規則指向 `files` 列的路徑。被拒絕的資料夾在磁碟上改名後,新路徑沒有規則,原本看不到的人立即看得到,直到有人在遺失項目頁 `relink`。因此帶有規則的遺失項目排在最前面並特別標示,權限說明也有提醒。
- **掃描設定**存於 `storage_providers.config` 的 `"scan"`:`skip_hidden`、`exclude`(名稱,預設含 `.git`、`node_modules`、`@eaDir`、`Thumbs.db` 等)、`max_depth`、`rescan_hours`(背景每 5 分鐘檢查,依 `last_scan_at` 到期即重掃;時間在未來也算到期)。
- **掃描的上限**:一次掃描最多收 `SCAN_MAX_ITEMS` 個項目(預設 1000 萬,本機與 NAS 相同),路徑合計最多是這個數目乘以 512 位元組,超過就以錯誤結束、不標記遺失,已寫入的保留——NAS(或掛載的網路磁碟)回報多少項目,伺服器無從查證,被入侵的 NAS 可以讓資料庫無止境地成長。走訪 NAS 時,待讀與讀不到的資料夾路徑合計最多 128 MiB(同一層 50 萬個資料夾也夠用),單一資料夾的列表最多 50 萬項、路徑合計 256 MiB。因為太大而停止的整庫掃描,排程不會自動再試(每試一次就多留下一批列),要有人手動掃描整個儲存空間(或重新啟動伺服器)才會再掃;只掃描其中一個資料夾不算。
- **掃描串流化**:掃描器以 visitor 逐筆交出記錄,Server 每 1000 筆提交一次,記憶體不隨檔案數成長;取消會立即生效(網路磁碟沒有回應時也一樣:狀態馬上變成 `cancelled`,可以刪除或搬移儲存空間與資料庫;卡住的執行緒醒來後不再寫入任何東西,在它結束前同一個儲存空間不能再掃描(排程掃描也會跳過),換了根目錄則可以),**取消或中斷的掃描不做 missing 清掃**。讀不到的地方(權限、網路磁碟斷線)由掃描器列入 `WalkReport.unread`,其下的既有紀錄維持原狀;整個根目錄是空的(磁碟沒掛載,或在掃描途中被卸載)而資料庫裡有它的項目(包括只貼過標籤的)時,掃描以錯誤結束,同樣不標記;清除遺失的資料夾連同底下項目時也這樣檢查。失敗或被取消的排程掃描等到下一個間隔才重試;這期間掃描其中一個資料夾(`relink` 資料夾之後的自動重掃也是)不會讓它提前。走訪使用明確的堆疊而非遞迴,極深的目錄樹不會讓程序崩潰。被排除設定涵蓋的既有紀錄也不會被標為 missing。
- **遺失項目的建議位置**:檔案為同名同大小的現存項目,有多個時先取遺失項目最後一次被看到之後才出現的(一直都在的多半是舊備份),再取路徑結尾相同最多者。資料夾先以「底下檔案出現在哪裡」投票;沒有結果時,只有唯一一個同名、且比遺失項目更晚出現的資料夾才會建議。
- **連線**:閒置 5 分鐘的連線會向對方確認(TCP keepalive),離線的裝置不會一直佔用開啟檔案數。其他上限見 §7.4。
- **API 限流**(每 IP):一般 API 預設 30/s、突發 150;縮圖與原始檔案位元組使用另一個 10 倍大小的桶。
- **TOTP**:每個時間步只接受一次(`user_2fa.last_used_step`,遷移 0004),攔截到的驗證碼無法在有效期內重放。

### 8.11 權限、登入、維運與效能補強(v0.6 後續)

- **權限規則比對**:資料夾規則(路徑以 `/` 結尾)涵蓋其下所有項目;**檔案規則只涵蓋該檔案本身**(舊版以字串前綴比對,對 `a.txt` 的規則會誤套到 `a.txt.bak`)。`perm::Resolver` 一次載入使用者在某儲存空間的所有規則後於記憶體判定,搜尋結果與**分面計數**都逐筆過濾不可讀的項目。
- **登入鎖定**:一般門檻以「帳號 + IP」計(陌生人無法把帳號擁有者鎖在外面),另有每 IP 4 倍、每帳號 20 倍的寬鬆門檻;失敗次數超過鎖定時間窗即遺忘(§7.4)。
- **設定的讀取**(`config.rs`):只有「檔案不存在」才算沒有 `.env`;沒有讀取權限、不是 UTF-8 等一律視為錯誤,伺服器、指令與 `healthcheck` 都以代碼 1 結束,訊息只寫檔名與第幾行,不含內容(`--help`、`--version` 不需要設定,照常可用)。否則整份設定會悄悄變回預設值:監聽所有介面、`REQUIRE_ADMIN_2FA` 與 `COOKIE_SECURE` 關閉、換一把主金鑰。環境變數的值不是 Unicode 時同樣是錯誤,訊息只寫變數名稱。寫法與 Docker Compose 的 `env_file` 相同:開頭的 BOM 略過、同一項重複時最後一個算數、也接受 `NAME: 值`;不同的是不代換 `$NAME`,雙引號裡的 `\` 也原樣保留(用單引號包起來時兩邊相同)。
- **背景維運**:每日刪除已過期的 refresh token 與超過 `AUDIT_RETENTION_DAYS`(預設 365,0 = 永久保留;天數大到往回算不出日期時也不刪)的稽核紀錄,並(SQLite)`PRAGMA optimize` + WAL checkpoint;每小時把縮圖快取維持在 `THUMB_CACHE_MB`(預設 512)以下,最久未使用者先刪(命中時更新時間)。
- **紀錄寫不出去時**(接收輸出的管線已經結束,例如 `2>&1 | tee` 被停掉):丟掉那幾行,伺服器與掃描器照常工作。背景維運的每一項、每次掃描各自獨立:即使程式錯誤造成 panic,其他項目與下一輪檢查不受影響,掃描也一定會離開「掃描中」。
- **資料庫備份**:每日從自己的唯讀連線(§7.1)寫出一致快照(SQLite 用 `VACUUM INTO`;PostgreSQL 在一個快照交易中匯出成 SQLite 檔案)到 `<DATA_DIR>/backups/filetag-YYYYMMDD-HHMMSS.db`(權限 0600、目錄 0700),保留最新 `BACKUP_KEEP` 份(預設 7,0 = 關閉)。以最新快照的時間判斷是否該備份,因此反覆重啟不會用幾分鐘內的副本洗掉歷史;時間在未來的快照(寫入時時鐘超前)不列入判斷。輪替時一定保留剛寫好的那一份,其餘依檔名留下最新的。失敗(例如磁碟空間不足)時刪除寫到一半的檔案;每次備份前先清掉上次中斷留下的 `.tmp`。還原:停止伺服器,刪除舊的 `-wal` / `-shm`(屬於舊資料庫;若伺服器不是正常停止,留著會損毀還原後的檔案),再把快照複製回資料庫檔案位置。不要直接把 `backups/` 裡的檔案當成使用中的資料庫:它會隨輪替被刪除。Docker 的步驟見 README,還原到 PostgreSQL 見 §2.4。
- **容器運維**:`filetag-server healthcheck` 對本機 `/api/health` 發請求(映像沒有 curl,Dockerfile 的 `HEALTHCHECK` 用它);收到 SIGTERM(`docker stop`)會取消進行中的掃描,最多等進行中的下載 7 秒,再把 WAL 併回檔案後結束,全程不超過 10 秒。進行中的資料庫搬移會中斷,原資料庫不受影響,但可能要到新的資料庫伺服器上手動移除已建立的資料庫與帳號。`--help` 列出所有指令;不認得的指令會顯示用法並以代碼 2 結束,不會啟動伺服器。
- **傳輸壓縮**:JSON 與網頁資源以 brotli / gzip 壓縮(WASM 約縮為 1/3);原檔下載(帶 `Content-Disposition`)與 Range 回應一律不壓縮,以維持位元組範圍語意。
- **含繼承搜尋**:從最具選擇性條件的已貼標項目出發,以 `(storage_id, path)` 索引範圍取其子孫——資料夾 `A/` 涵蓋 `["A/", "A0")`(`'0'` 是 `'/'` 的下一個位元組),儲存空間本身則到其中排在最後的路徑為止;成本隨符合數量而非整個檔案庫大小增長。
- **大型資料夾**:前端每次呈現 300 列(「顯示更多」)、可依名稱篩選、可全選目前顯示的項目。
- **大型標籤樹**:分類管理與標籤選擇器把樹攤平成清單、每次呈現 200 列;超過 200 個值的欄位先收合,篩選時自動展開命中的分支。標籤樹最多 32 層。
- **排序**:檔名與標籤值以自然順序排列(第2話在第10話之前、不分大小寫,`paths::natural_cmp`);瀏覽頁可改依修改時間或大小。
- **稽核紀錄**:登入分為 `login`(完成)、`login.pending`(密碼正確,待第二步)、`login.fail`(密碼或驗證碼錯誤)、`login.locked`(失敗過多而鎖定;每次鎖定記一筆,細節寫明鎖定的是帳號 + IP、IP、帳號,或已登入者的密碼 / 驗證碼 / Passkey 確認)。第三方登入同樣記錄,被拒絕的記為 `login.fail`(附 `provider`);變更密碼時輸錯目前的密碼也是(附 `password_change`),新增 Passkey 與啟用兩步驟驗證時亦同(附 `passkey_add`、`twofa_enable`)。以 Passkey 登入的附 `passkey`。`GET /api/audit?limit=&before=<id>`(limit 預設 100,最多 1000)逐頁往前翻。
- **錯誤訊息的翻譯**:伺服器送出固定的英文訊息,由前端的 `util::zh_error` 對照成中文。前端的測試會讀伺服器的原始碼,找出它可能送出的每一句,沒有對照的就失敗;以變數或 `format!` 組成的要在測試裡列出例子。
- **測試**:`e2e/` 以 headless Chrome 驅動真正的 server 執行檔與前端,只要改的不只是文件,CI 必跑(分成 4 份同時執行)。設了 `TEST_DATABASE_URL`(可建立資料庫的 PostgreSQL 帳號)時,伺服器的測試改在 PostgreSQL 上執行,每個測試各用一個新資料庫;CI 在 PR 以 PostgreSQL 18、在 `main` 以 18 與 19 各跑一次,只改 `web/`、`e2e/`(`Cargo.toml` 除外)或文件的 PR 略過。秘密掃描(gitleaks)與 `cargo deny check`(§7.2)也是 `ci` 的工作:前者每個 PR 都跑,只改文件的也一樣;PR 只掃它加入的 commit,`main` 的 push 與手動執行掃該 commit 的整段歷史,不掃其他分支與標籤。建置前端用的 trunk、wasm-bindgen 與 wasm-opt 由 `.github/install-trunk.sh` 以固定版本下載,比對寫在其中的 SHA-256 後才使用(CI、發佈與 Dockerfile 共用),trunk 以 `--offline` 執行,不自行下載;升級 `wasm-bindgen` crate 的 PR 要一併更新其中的版本與雜湊。

### 8.12 資料庫的設定與搬移(§2.4)

```
POST   /api/setup              首次設定     {code, database, admin?}
POST   /api/setup/check        試連,不改動  {code, database}
GET    /api/database           使用中的資料庫、是否加密、搬移進度(系統管理員,下同)
POST   /api/database/check     試連,不改動  {kind, …}
POST   /api/database/move      開始搬移     {password?, database};只能用 Passkey 登入時不看密碼,要剛證明過 Passkey(§6.4)
```

- `database` 為 `{"kind":"sqlite"}`,或 `{"kind":"postgres", host, port, database, user, password, tls, ca, admin?}`;`tls` 為 `off`、`public`、`ca`。給了 `admin`(`{username, password}`)就由系統建立資料庫與帳號。
- `/api/setup*` 只在首次設定時存在。設定碼錯誤回 `403`。
- PostgreSQL 的錯誤訊息會原樣回給設定的人(§7.2 通用錯誤碼的例外):沒有它就無法排除連線問題,而能呼叫的只有持有設定碼的人與系統管理員。

---

## 9. 檔案線上檢視（Preview）

### 9.1 目標與整合原則

本系統提供瀏覽器內**直接檢視**檔案的能力,使用者不必先下載即可預覽常見格式(照片、文字、聲音、影片、PDF、zip 的目錄)。預覽完全**沿用既有機制**,不另建一套取檔路徑:

- 取得位元組仍走 §2.3 的下載模型——本地磁碟與 NAS(`smb`)由 Server **代理串流**,雲端 Provider(預留)以 `link()` 回傳 **302** 直連。
- 進入任何預覽前,先過 §6.3 的 `read` 權限檢查,並經 §7.3 的路徑穿越防護;**預覽不放寬任何授權**。
- 縮圖(§9.8)是「列表小圖」,預覽是「完整檢視」,兩者分工。

核心流程是「**後端判定類型 → 串流(或 302)原始內容 → 前端以對應 viewer 呈現**」。除了瀏覽器播不了的影片(§9.9),後端**不做格式轉換**。

開啟的預覽在瀏覽記錄中自成一步(同一網址,`history.state` 記錄儲存空間與路徑):返回鍵只關閉預覽、留在原資料夾;以 ×、Esc 或點旁邊關閉時一併移除該步;重新整理後預覽會再開啟。

**上一個 / 下一個**:預覽中可直接換檔,順序與開啟時的清單相同(瀏覽頁依當時的排序與篩選;搜尋結果);資料夾與遺失的項目略過,到了兩端按鈕停用。

- 操作:兩個按鈕、左右方向鍵,或在觸控螢幕左右滑動。焦點在文字、播放器或表單欄位內時,方向鍵維持原本的作用;放大畫面、使用兩指,或手指落在播放器上時,滑動不換檔。
- 位置顯示為「3 / 120」。搜尋結果尚未全部載入時為「3 / 120+」,在最後一個再往後就載入下一頁;載入失敗會顯示,再按一次即重試。
- 目前的圖片載入後才預先抓下一個檔案,只抓一個,且只限 50 MB 以內的圖片(先由 `preview` 得知大小;用同一個 `raw` 端點與權限檢查);換檔時中斷不再需要的圖片與影音下載。
- 換檔不增加瀏覽記錄的步數;關閉後清單捲到最後看的那一項,焦點也在那裡。

### 9.2 預覽類型判定

後端依副檔名判定 `kind`,回給前端選擇 viewer;判定結果連同 metadata 由 `GET /api/files/:id/preview` 回傳(見 §9.6)。

| `kind` | 判定依據（範例副檔名）|
|------|------|
| `image` | jpg、jpeg、png、gif、webp、avif、bmp |
| `video` | mp4、webm、mov、m4v（多半原生可播）;mkv、avi、flv、wmv、mpg、m2ts、3gp、rmvb 等（多半需轉檔,§9.9）|
| `audio` | mp3、aac、m4a、ogg、opus、wav、flac |
| `text` | txt、md、csv、log、json、yaml、html、svg,及常見原始碼副檔名 |
| `office` | docx、xlsx、pptx、odt、ods、odp |
| `pdf` | pdf |
| `archive` | zip、7z、rar、tar、gz、tgz |
| `unknown` | 其餘 → 僅提供下載 |

`.ts` 依內容分辨:位元組 0、188、376 都是 `G`(0x47)時是 MPEG-TS 錄影,否則是 TypeScript 文字。

### 9.3 各格式處理

| 類別 | 後端處理 | 前端呈現 |
|------|----------|----------|
| 照片 `image` | 串流原圖 | `<img>`（方向依 EXIF 由瀏覽器校正）;縮放 / 平移 / 旋轉未實作 |
| 影片 `video` | 以 HTTP **Range** 串流（支援 seek）;瀏覽器播不了的可轉檔（§9.9） | 原生 `<video>` 播放器 |
| 聲音 `audio` | HTTP **Range** 串流 | 原生 `<audio>` 播放器 |
| 文字 `text` | 只讀**前 `TEXT_PREVIEW_CAP` 位元組**（預設 256 KiB,避免巨檔吃滿記憶體）;自動判斷編碼（§8.9）| 純文字（文字節點）;語法高亮、Markdown 渲染、CSV 表格未實作 |
| Office `office` | **現況:僅提供下載**。預留:前端唯讀渲染,或接外部 Office viewer（OnlyOffice / Collabora,需該服務）| 顯示「此格式無法線上預覽」與下載鈕 |
| PDF `pdf` | 串流 | 以 `<iframe>` 使用瀏覽器內建的 PDF 檢視器 |
| 壓縮檔 `archive` | **不解壓**,只讀目錄結構回傳（僅 zip,只讀 central directory）| 列出壓縮檔內容;預覽 / 下載單一內含檔未實作 |

> rar / 7z 的目錄列舉(需額外函式庫)與內含單檔串流未實作(見 §9.7),這些壓縮檔僅提供下載。

### 9.4 串流與 Range

影片與音訊**必須支援 HTTP Range**(`206 Partial Content`)以提供 seek 與邊載邊播:

- **本地磁碟與 NAS**:Server 解析請求的 `Range` 標頭,回應 `Content-Range` 與 `Accept-Ranges: bytes`,並只讀取所需區段,不把整檔載入記憶體。只支援單一區段;格式不對或要求多個區段的 `Range` 予以忽略(RFC 9110)。
- **快取**:原始檔回應帶強 `ETag`(大小 + 修改時間)與 `Cache-Control: private, no-cache`,瀏覽器每次都會詢問,換過的檔案立即更新:`If-None-Match` 相符回 304(並重送安全標頭,因為 304 的標頭會取代瀏覽器保存的);`If-Range` 不相符時忽略 `Range`、送出整個檔案,避免把兩個版本接在一起。
- **雲端 Provider**(未實作):以 302 交由物件儲存自身的 Range 支援處理,或回傳預簽名 URL。
- **文字預覽**:以位元組上限截斷,`text` 端點回傳 `truncated = true`,讓前端提示「僅顯示開頭部分」。

`open()`(§2.2)回傳可 seek 的內容(本機檔案,或 NAS 的 `Remote`),由 HTTP 層處理 Range;NAS 的內容由 Server 逐段讀取(每段最多 256 KiB)後送出。

### 9.5 安全

使用者上傳或掃描而來的檔案內容皆視為**不可信**,預覽輸出須防 XSS 與內容嗅探:

- 一律加 `X-Content-Type-Options: nosniff`,並對預覽回應設嚴格的 `Content-Security-Policy`(PDF 以外都帶 `sandbox`)。
- **HTML / SVG 視為可執行內容**:一律以 `text/plain` 送出,只顯示原始碼。
- 預覽端點同樣**不得**把使用者傳入的 path 直接拿去開檔或交給遠端 client:先過 §6.3 授權與 §7.3 的檢查,最後才取檔。
- 文字與列目錄皆設大小上限,壓縮檔僅讀目錄而非解壓,避免 zip bomb 與記憶體耗盡。
- **Zip-slip**:entry 名可能含 `../` 或絕對路徑,列出前先去掉這些部分。日後若要串流單一內含檔,還須設**解壓大小上限**(防解壓炸彈)。
- **不渲染檔案內容**:文字只以文字節點呈現,不產生 HTML。日後若渲染 Markdown 或 Office 文件,須先消毒再放進頁面。
- **解碼炸彈**:縮圖對惡意圖(超大尺寸、pixel flood)在**解碼前先檢查像素與檔案大小上限**,以及解碼器另外要用的記憶體(所有圖片合計 1 GiB,§9.8),避免 OOM;PDF 與 WebP 在另一個有記憶體與時間上限的程序中處理(見 §9.8)。
- **回應標頭**:代理輸出設安全 `Content-Type`,`Content-Disposition` 的檔名須過濾 CRLF / 引號(防 header injection)。

### 9.6 API 端點

歸屬於檔案瀏覽家族(§8.3),於此集中列出:

```
GET /api/files/:id/preview
    回傳預覽 metadata：{ kind, mime, size, streamable, archive_supported, transcode }

GET /api/files/:id/raw                        串流原始位元組（支援 Range）
GET /api/files/:id/text                       文字內容 { text, truncated }（§8.9）
GET /api/files/:id/archive                    列出 zip 內的目錄結構（不解壓）：{ entries, total }
GET /api/storages/:id/video?path=&start=&player=
                                              伺服器轉檔後的影片,從第 start 秒開始(§9.9)
POST /api/storages/:id/zip                    body: { paths, utc_offset } → { url }（§9.10）
GET /api/zip/:id                              上面取得的網址:邊打包邊傳送的 ZIP(HEAD 只回標頭,不算用掉)
```

- 下載也使用 `raw`。以上端點(`video` 除外,它只有依路徑的)另有 `GET /api/storages/:id/…?path=` 的版本(§8.9),預覽不會為此建立 `files` 列。
- `archive` 最多列 10000 項,`total` 是實際項數。只讀 central directory,不碰各檔案的 local header。
- `archive` 的記憶體有上限:central directory 最多讀 16 MiB、其中的 extra field 最多 50 萬個,超過回 400;每個名稱最多列 1000 字(截斷處加 `…`),名稱合計最多 2 MiB(以 JSON 的長度計),超過就只列到那裡,和超過 10000 項一樣由 `total` 看出。每個儲存空間同時最多列 2 個壓縮檔,其餘的等待,全部合計 32 個;卡住的磁碟因此不會擋住其他儲存空間(§7.4)。

### 9.7 現況與預留

| 項目 | 現況 | 後續 / 預留（未實作） |
|------|:------:|------|
| 照片、文字、PDF | ✅ | — |
| 影片、音訊（瀏覽器原生編碼）| ✅ | — |
| 其他編碼的影片 | ✅ 伺服器 GPU 轉檔（§9.9）| 字幕、多音軌選擇 |
| 壓縮檔 | 列目錄（zip）| rar / 7z 列目錄、內含單檔串流 |
| Office | 僅下載 | 唯讀渲染、外部 viewer 整合、線上編輯 |

### 9.8 縮圖產生流程

- **觸發**:瀏覽器請求縮圖時才產生並快取;掃描不產生縮圖。
- **範圍**:照片(AVIF 除外,也不能指定為封面;先前已指定的視為沒有封面)、影片(需要 ffmpeg;副檔名為 `.ts` 的錄影除外)、PDF。NAS(SMB)儲存空間只有照片:外部程式只接受已開啟的本機檔案。
- **資料夾**:取指定的封面(`files.thumbnail_path`,§4.1,照片、PDF、影片都可以;NAS 儲存空間只能是照片);沒有封面或呼叫者看不到它時,取資料夾內第一張他看得到的圖,其次 PDF,再其次影片(§5.7)。
- **輸出**:長寬最多 256 像素,依 EXIF 轉正;JPEG,含透明或原圖就很小的用 PNG。
- **上限**:解碼前先檢查,超過 5000 萬像素的不產生;原圖只讀前 50 MiB。解碼要用的記憶體也在解碼前由檔頭算出(`thumbnail.rs` 的 `measure`):像素本身(每色 16 位元的 RGBA 是每像素 8 位元組),加上該格式的解碼器另外保留的部分——漸進式或分次掃描的 JPEG 係數(每個分量每像素 2 或 4 位元組)、PNG 的色彩描述檔(最多 32 MiB,過大的略過)、GIF 不是整張畫布的第一個畫格(與畫布同樣大小,每像素 4 位元組;小圖最多 32 MiB)。`image` crate 的 `Limits` 管不到這些:不到 1 MB 的檔案可以讓一次解碼用掉 400–900 MiB。**所有正在解碼的圖片合計最多 1 GiB**,不夠時依先後順序等待;單獨一張就超過的不產生縮圖(實務上是 5000 萬像素、每個分量各自一次掃描的 CMYK JPEG)。一般相機與手機的 JPEG、PNG 到 5000 萬像素都不受影響,仍可同時解碼。PNG 在像素之前的文字(tEXt / zTXt / iTXt,例如 Excalidraw、draw.io、ComfyUI 把整份圖稿或流程存在裡面)縮圖用不到,解碼前先去掉(`without_text`),多大都不影響縮圖。**WebP 一律由另一個程序解碼**:它的解碼器不受 `Limits` 約束,又相信檔案自己說的,事先算不出一個可靠的上限——46 位元組的檔案可以宣稱有 4 GiB 的 EXIF;內層有損資料的長寬可以遠大於畫布或影格(畫布 1×1,實際解 16383×16383);無損資料的 Huffman 表與畫面大小無關,最壞約是資料量的 200 倍,而且是大量的小塊記憶體,歸還後配置器仍會留著。逐一檢查只是追著解碼器的內部跑,所以不論大小、有損或無損,都交給另一個 `filetag-server` 程序(內部指令 `draw-picture`,做法與下面的 PDF 相同:內容從標準輸入送入,NAS 上的圖片也一樣;記憶體由配置器計數,超過就結束;不含密鑰;最多 30 秒;啟動約需 10 毫秒,每張縮圖只做一次)。找不到自己的執行檔時,WebP 與 PDF 一樣沒有縮圖,不會改在伺服器內解碼。它的輸出(最多 4 MiB)不直接採用:伺服器先讀檔頭,必須是 JPEG 或 PNG,且長寬都不超過要求的 256 像素(`thumbnail::is_one`),否則記為沒有縮圖——只看開頭幾個位元組的話,宣稱數萬像素見方的 PNG 也會被存入快取、送給瀏覽器解碼。不再完整解碼一次:對不是我們產生的內容,那要在 1 GiB 之外另占數倍於輸出的記憶體,而圖片結尾之後的資料仍然驗不到(PDF 的輸出本來就要再縮小一次,所以會重新編碼)。它的上限由檔頭算出:像素與動畫畫布的估計、6 份檔案內容,加上最多 64 MiB 的表(編碼器產生的檔案只有幾十 MiB:libwebp 最多 2600 組),最多 1 GiB;伺服器在這段時間從 1 GiB 中保留同樣的量;名額就是那張圖片原本占用的(每個儲存空間 4 張),不必等影片與 PDF 的程序。一般的 WebP 到 5000 萬像素因此照常有縮圖;特製的檔案只會讓那個程序結束,記為沒有縮圖,伺服器程序本身只有檔案內容那一份。估計值由 `tests/thumbnail_memory.rs` 以實際配置量核對,升級解碼器後若不再成立會在那裡失敗。同時解碼的數量也有上限(所有儲存空間合計);原圖先讀進記憶體才占用解碼的名額,每個儲存空間同時最多 4 張、全部合計最多 400 MiB,卡住的磁碟因此不會擋住其他儲存空間的縮圖(§7.4)。
- **影片**(`transcode::frame`):ffmpeg 以軟體解碼取一張畫面,執行方式與限制同 §9.9(已開啟的檔案、白名單、不含密鑰)。取一分鐘後的 3 個關鍵影格,較短的影片取 3 秒後的 3 個,由 ffmpeg 的 `thumbnail` 濾鏡挑最有代表性的一張,避開全黑的片頭;3 秒後沒有關鍵影格的短片,解碼到第 3 秒取那一張(太大而來不及的,以及不到 3 秒的,取開頭的關鍵影格)。只要有 ffmpeg 就能用,與 `TRANSCODE` 無關,也不需要 `transcode` 權限(一張畫面的成本通常與照片縮圖相當)。
- **PDF**(`pdf.rs`):以純 Rust 的 `hayro` 畫出第一頁。幾百位元組的 PDF 就能要求無限的時間或記憶體,而執行緒無法從外部停止、記憶體用盡會結束整個程序,所以由**另一個 `filetag-server` 程序**(內部指令 `draw-pdf`,從標準輸入讀檔)來畫:記憶體上限 384 MiB(由配置器計數,各平台相同),檔案上限 128 MiB。超過記憶體上限時程序以 SIGABRT 結束,在保留 core dump 的主機上(如 systemd-coredump)每個特製的檔案都會留下最多數百 MiB;所以 `draw-pdf` 與 `draw-picture` 在讀入任何內容之前就把自己的 `RLIMIT_CORE` 設為 0(Unix),Linux 上另設為不可傾印(`PR_SET_DUMPABLE`):core 交給程式處理時,核心不看這個上限,要靠那個程式自己遵守。需要密碼的 PDF 沒有縮圖;沒有內嵌的中日韓字型不會顯示。
- **影片與 PDF 的資源**:每個檔案最多 10 秒,逾時即終止;整台伺服器同時最多 2 個,與轉檔播放、照片縮圖的名額分開;以較低的優先權執行,不拖慢正在播放的影片。幾百位元組的影片也能讓 ffmpeg 要求數 GB 的索引,所以在 Linux 上每個程序最多 1 GiB 記憶體(`RLIMIT_DATA`);Windows 與 macOS 沒有這個上限。
- **排隊**:每位使用者在每個儲存空間同時也最多 2 個,其餘的先不排隊,別人不必等一個人要的全部做完。等待加上產生超過 35 秒就先顯示圖示(瀏覽器的連線有限;已開始的會做完並存入快取)。
- **磁碟沒有回應時**(§7.4):先經由磁碟的名額開啟檔案並讀取開頭,才占用整台伺服器的名額,所以打不開的檔案不會擋住別人;畫圖期間不占磁碟的名額。磁碟在畫圖途中才停止回應時,程序可能連終止都不會結束:2 秒後讓出名額並回 503(最多耽誤其他人 12 秒)。每個儲存空間同時最多 2 個程序,全部合計 32 個,包括卡住的;兩個都卡住時,那裡的影片與 PDF 縮圖立刻回 503,直到它們結束,瀏覽等其他操作不受影響。
- **做不出來的**(照片也是):在快取中留一個空檔案,約一天內不再嘗試;解碼器因檔案內容而 panic 的也算(在解碼處接住,額度與名額照常歸還);檔案有變更就立即重試。空檔案只在那裡還沒有東西時建立:同一個檔案的兩個請求同時進行、一個失敗或逾時的時候,不會蓋掉另一個剛存好的縮圖,而是送出那一份。程式失敗或逾時後會再開啟一次檔案,打不開或超過 1 秒就是磁碟的問題,不算(停頓在這之前就結束的看不出來);缺少 ffmpeg、排隊太久、程序被外力終止(停止伺服器、系統記憶體不足)也都不算。沒有縮圖時顯示圖示。**`draw-picture` 逾時是例外**:圖片的工作量有 5000 萬像素的上限,30 秒內做不完說明的是機器(正忙、太慢;該程序又以較低的優先權執行)而不是檔案,所以回 503(與磁碟沒有回應時相同),空檔案的修改時間設為兩天前,下一次整理快取(每小時)就刪除,最多一小時後重試,而不是一天。不是每次請求都重試:逾時的程序在那 30 秒內占著一個解碼名額(整台伺服器最多 4 個)、該儲存空間 4 張圖片中的一張,以及 1 GiB 中借給它的記憶體,而速率限制只管請求的數量;萬一有檔案能讓解碼器空轉,每次開啟資料夾都重來就足以讓所有照片的縮圖停擺。因記憶體上限而結束、或輸出不是縮圖的,照舊記一天。PDF 與影片逾時也照舊:它們的工作量沒有上限,逾時通常是檔案造成的,磁碟的問題已另外排除。
- **快取**:存於 `<DATA_DIR>/thumbnails`(只有伺服器的帳號能讀,§7.2),以路徑、大小、修改時間與種類(照片、PDF、影片)為鍵,檔案改變就重新產生;總量維持在 `THUMB_CACHE_MB` 以下,最久未使用者先刪(§8.11)。
- **瀏覽器端**:縮圖回應帶 `ETag` 與 `Cache-Control: private, no-cache`:瀏覽器每次都會詢問,未變更時回 304,換圖後立即更新。`ETag` 是快取鍵的 HMAC,金鑰由 JWT 簽章金鑰衍生、只作此用;不直接送出快取鍵,因為經由符號連結到達的圖片,鍵用的是實際位置的路徑(§7.3),其餘的輸入都猜得到,拿到鍵的人就能離線驗證對隱藏資料夾名稱的猜測。更換 `APP_JWT_KEY` 後,瀏覽器會重新取得一次縮圖。縮圖以低優先順序載入(`fetchpriority`),點選的動作先送出。

### 9.9 伺服器端影片轉檔與其權限

**原則:瀏覽器能播的就由瀏覽器播,不需要任何額外權限;播不了的才由伺服器轉檔,而且只給有 `transcode` 權限的人。**

- **誰能用**:`transcode` 與其他 action 走同一套規則(使用者 ∪ 群組、檔案 → 資料夾 → 儲存空間 → 系統、同層 deny 勝、預設拒絕,`admin` 為後備),因此可以只開放某個群組或某個資料夾。`GET …/preview` 對影片回傳 `transcode`:`unavailable`(伺服器沒有可用的編碼器)、`remote`(在 NAS 上,不能轉檔)、`denied`、`allowed`;真正的檢查在 `…/video`(需要 `read` + `transcode`)。
- **何時用**:前端先讓 `<video>` 直接播放原檔。`error` 事件,或載入後 `videoWidth` 為 0(有聲無畫,例如 HEVC)即視為播不了,顯示「由伺服器轉檔播放」;沒有權限者看到的是原因。音訊編碼不支援(AC-3、DTS)時瀏覽器只會靜音而不報錯,所以有權限的人一律看得到這個按鈕。**要按下才開始轉檔**:瀏覽預覽不應佔用 GPU。
- **編碼器**(`TRANSCODE`,預設 `auto`):啟動時實際編碼一小段來挑選第一個可用的 NVENC → QSV → VA-API(每個 `/dev/dri/renderD*`)→ AMF → VideoToolbox;光看 ffmpeg 支援清單無法得知硬體與驅動能不能用。全部失敗就是不可用——**不會自動退回 CPU**,那要明確設 `cpu`。
- **輸出**:H.264 + AAC 的 fragmented MP4,最高 1080p,HDR 轉為 SDR(ffmpeg 需有 `zscale`),最多每秒 60 格,去交錯、依旋轉資訊轉正。邊轉邊送,不落地、不快取。回應帶 `Content-Type`(含 codecs)與 `X-Duration`。
- **播放**(`web/src/player.rs`):以 Media Source Extensions 餵給 `<video>`,時間軸就是整部影片;跳到還沒載入的位置時,以 `start=` 開新的連線。預先載入 45 秒後停止讀取,靠背壓讓 ffmpeg 停下來等。檔案的聲音比畫面早結束(或中間斷開)時,伺服器在那一段補靜音、每次只送 10 秒(即往前檢查過的長度),播放器再接著要——瀏覽器只播放聲音與畫面都有的部分,少了一邊就會卡住。檢查聲音的區間相對於檔案本身的開頭(`-read_intervals +start`),錄影檔的時間不從 0 起算也正確。重新連線失敗與讀取中斷同樣計次,緩衝還有內容時會繼續嘗試;同一處失敗超過 3 次且已無可播放的內容才顯示訊息,按「重試」從原位置繼續。
- **資源**:同時轉檔數以 `TRANSCODE_MAX`(預設 2)為限,其中每位使用者最多佔一半(無條件進位,預設即 1 個),免得一個人開幾個播放器就讓其他人都排不到;滿了等 5 秒後回 409。連線一斷就終止 ffmpeg;同一個播放器(`player`,前端每個分頁一個隨機值,所以換一部影片或重試也算)再次請求時,直接頂替它先前的轉檔——有些瀏覽器與代理要好幾秒才會真的關閉舊連線,等它會讓跳轉撞上名額上限。60 秒沒有讀取(暫停、失聯)也終止並**中斷連線**(不是正常結束,否則播放器會以為影片播完了),播放器需要時從緩衝的末端接續。反向代理不可緩衝此回應(`X-Accel-Buffering: no`)。
- **安全**:ffmpeg 處理的是不可信的檔案。交給它的是已通過 `verify_opened` 的檔案(Unix 上經由標準輸入)而非路徑;`-protocol_whitelist file` 與 `-format_whitelist`(只含一般容器格式)擋掉 HLS / concat 之類會引用其他檔案或網址的「影片」;子程序的環境變數移除我們的密鑰(`config::SECRETS`)。幾 MB 的影片也能裝著極大的畫面,解碼要用好幾 GB 記憶體,所以超過 5000 萬像素(與縮圖相同,8K 是 3300 萬)的不轉檔,ffprobe 與 ffmpeg 也都帶 `-max_pixels`,因為畫面大小可以中途改變。記憶體在 Linux 上另以 `RLIMIT_DATA` 設限(理由同 §9.8):ffprobe 1 GiB;以 CPU 轉檔的 ffmpeg 是 4 GiB 加上每個處理器 128 MiB(8K 與編碼器的每一條執行緒都用得到,所以只是最後一道防線);用 GPU 時不設限,驅動程式需要多少無從得知。ffmpeg 以伺服器的身分執行,請保持更新。
- **Docker 映像**:預設以 Debian slim 為基底,內含 ffmpeg、ffprobe 與 Intel / AMD 的 VA-API 驅動(NVIDIA 的由它的 container toolkit 提供),交給容器 GPU 就能轉檔。因此映像裡有 shell、libc 與許多套件,安全性更新只隨新映像而來:發佈時以每次不同的 `APT_STAMP` 重新安裝套件,不使用建置快取裡的舊版;推送的就是啟動測試過的那一份。伺服器仍是靜態執行檔、以 65532 執行,不需要 Debian 的任何東西。`--build-arg BASE=scratch` 建置不含 ffmpeg 的小映像(也就沒有影片縮圖)。

### 9.10 資料夾與選取項目的 ZIP 下載

瀏覽頁的「下載資料夾」/「下載選取」把整個資料夾,或同一個資料夾裡最多 2000 個選取的項目,打包成一個 ZIP。實作在 `bundle.rs`(格式與走訪)和 `api/bundle.rs`(名額與傳送)。

- **兩步驟**:`POST …/zip` 檢查權限與項目、取得名額,回傳一次性的網址;瀏覽器再以一般的下載連結取用。這樣「權限不足」「名額已滿」能顯示在頁面上,檔案內容也不經過網頁程式的記憶體。網址只限同一位使用者、只能用一次、一分鐘內有效。`HEAD` 只回標頭,不算用掉(有些下載工具會先探測)。
- **邊做邊送**:不建暫存檔。內容不壓縮(大檔多半已經壓縮過);檔案的 CRC 接在內容後面(data descriptor)。會隨項目數增加的只有 ZIP 結尾的索引,上限 32 MiB(約 20 萬個項目),超過的不收錄並註明。超過 4 GiB 或 65,535 個項目時使用 ZIP64。
- **權限**:與單檔下載相同。列目錄只留 `can_see_item` 的項目,每個檔案都經過 `open_permitted`;不能讀的就像列目錄時一樣不出現,也不提示。打包可能花上幾小時,所以每 5 秒重新確認登入狀態並載入規則:登出、停用帳號、收回權限後,接下來的檔案就拿不到了;儲存空間被移除或換了根目錄(拒絕規則會隨儲存空間一起刪除)、資料庫開始搬移時則中斷。讀檔時不佔用資料庫連線。
- **缺漏**:有權限但讀不到的項目(伺服器程式沒有權限、不是一般檔案、讀到一半出錯)列在最後的 `沒有下載到的項目.txt`(最多 1000 項,其餘只計數);列目錄時就看不到的(例如失效的連結)不列。遇到讀不到的項目時會確認儲存空間還在;整個儲存空間中途離線、或打包因故中止時,會**中斷連線**,讓瀏覽器顯示下載失敗,而不是留下看似完整的檔案。前面有反向代理時,它必須以 HTTP/1.1 以上連到伺服器(nginx 要設 `proxy_http_version 1.1`,見 README):HTTP/1.0 沒有分塊,連線結束就等於內容結束,瀏覽器分辨不出中斷。
- **符號連結**:指向資料夾的連結,同一個目標只收錄一次;指回上層的不收錄。兩者都會註明,否則幾個連結就能讓檔案無限大。NAS 的連結不列出、不跟隨,所以也不收錄、不註明;認不出來的例外見 §7.3。
- **檔名**:UTF-8、相對路徑。Windows 不接受的字元(`\ : * ? " < > |`、控制字元)與結尾的點和空白改成 `_`,解壓時才不會跑到目標資料夾之外,檔案總管也才打得開;改名後相同的在前面加編號(`2_`、`3_`…)。
- **時間**:ZIP 的時間欄位是當地時間,依瀏覽器的時區(`utc_offset`,分鐘)寫入;另附 UTC 時間(extended timestamp),unzip、7-Zip 等以它為準。
- **資源**:同時最多 4 個,每人 2 個(含已準備好、還沒開始的),滿了回 409。連線一斷就停止;10 分鐘沒有讀取就中止打包並交還名額(瀏覽器再讀時才會發現連線斷開)。
- **磁碟**(§7.4):打包可能要好幾小時,速度又由讀的人決定,所以與單檔的內容一樣不占用磁碟的 16 個名額,等讀的人的時間也不算磁碟沒有回應;只要資料還在流動就沒有時限,同一個磁碟的其他操作卡住也不影響它。它自己的一次開檔、列目錄、讀取或關檔(網路磁碟關檔時也可能要等對方回應)超過 30 秒沒有返回,才視為磁碟沒有回應:中斷連線並立刻交還 ZIP 的名額,對這個儲存空間的其他請求也立刻回 503,直到那次操作返回(在那之前,它的執行緒無法收回)。
- **NAS**(§2.2):經由同一個 Provider 逐段讀取,上面各項都適用。每個回應最多等 15 秒,所以卡住或離線的 NAS 不必等到 30 秒:那次讀取失敗後,儲存空間連不上就中斷連線並交還名額,執行緒也跟著結束。NAS 仍連得上時(例如檔案正由其他程式使用,或剛重新啟動過),只有當時的項目列為缺漏或不完整。別的操作讓 NAS 被視為連不上的 10 秒內,正要開啟下一個項目的打包也會中斷。
- **進度**:總大小事先不知道,所以瀏覽器不會顯示進度百分比,也不能續傳。

---

## 10. 開發里程碑

| 階段 | 目標 | 主要工作 |
|------|------|----------|
| M1 — 掃描器 | Rust 掃描器可運作 | 讀取 config、掃描本地路徑、輸出 NDJSON、增量掃描（scan_start）|
| M2 — 資料庫 | Schema 與完整性就緒 | SQLite 初始化、WAL/PRAGMA、外鍵與 `ON DELETE CASCADE`、`UNIQUE(storage_id, path)`、AES-GCM 加密 helper、`user_version` 遷移框架 |
| M3 — API 核心 + 權限骨架 | API Server 可存取檔案且 permission-aware | Storage Provider 介面（含路徑穿越防護）、檔案瀏覽、根路徑搬移、**權限中介層骨架** |
| M4 — 標籤系統 | 標籤 CRUD 完成 | 欄位種類/值、by-path 套用與 materialize、路徑式繼承、別名 |
| M5 — 搜尋 | 標籤搜尋可用 | 模糊 / 嚴格模式、Materialized Path、FTS5 / trigram 文字索引、多條件交集、分面計數（布林 / 群組查詢未實作）|
| M6 — 驗證與權限 | 多人登入與完整授權 | JWT（演算法鎖定 / 金鑰管理）、OAuth（state / PKCE / 連結政策）、2FA、refresh 輪替、群組、權限解析、提權防護、登入限流 / 鎖定、稽核紀錄、有效權限解釋 |
| M7 — 前端 | Web UI 完成(v0.6 起為 Leptos) | 檔案瀏覽、標籤管理、批次貼標、標籤治理（合併 / 使用統計）、破壞性操作防呆、搜尋介面 |
| M8 — 檔案檢視 | 線上預覽常見格式 | 預覽類型判定、Range 串流、各格式 viewer、壓縮檔列目錄、縮圖產生、預覽安全（CSP / sandbox / zip-slip / 解碼上限）|
| M9 — 擴充 | 多 Provider 支援 | SMB（已實作,憑證加密儲存）;FTP / S3（未實作）|

> **排序說明**:安全與並發的基礎工作(WAL、外鍵與串聯刪除、密鑰、路徑穿越)刻意前移至 **M2–M3**,並把權限中介層骨架提早到 M3,讓後續所有端點一開始就建立在正確的基礎上,而非最後(原 M6)才回頭替每個端點補檢查——後者極易遺漏。

---

## 附錄 A — 線上執行遊戲可行性探討

> 探討「使用者在瀏覽器內直接執行 / 遊玩素材庫中的遊戲」是否可行,涵蓋 Unity、Unreal、RPG Maker 等。**此為可行性分析,非已承諾之設計**;結論先行:**部分可行**——能在瀏覽器原生執行或可移植成 WebAssembly 的遊戲可行(且是 §9 預覽的自然延伸),而**任意原生 `.exe` 只能靠伺服器 / 遠端串流,成本與安全代價過高,不建議納入本專案**。

### A.1 兩條路線

執行遊戲本質上只有兩條路:

1. **用戶端執行(編譯 / 移植成 WebAssembly,在瀏覽器跑)**:把遊戲變成瀏覽器能直接執行的 WASM + WebGL/Canvas。**只適用於「本來就是 Web / 可由原始碼重建為 Web」的遊戲**;**無法**拿既有的原生 `.exe` 直接在瀏覽器執行。
2. **伺服器端執行 + 串流(雲端遊戲模式)**:在伺服器(或使用者自己的機器)實際執行該二進位,把畫面 / 聲音以 WebRTC 串到瀏覽器、輸入回傳。**能跑任何遊戲**,但複雜度、成本與安全負擔極高。

### A.2 各引擎可行性

| 引擎 / 類型 | 用戶端(WASM)可行性 | 說明 |
|------|:------:|------|
| **RPG Maker MV / MZ** | ✅ 原生可行 | 本身就是 HTML5 + JavaScript(NW.js / 瀏覽器);部署即含 `index.html` + JS + 素材,直接託管就能在瀏覽器玩。**最契合**。 |
| **RPG Maker VX / VX Ace / XP** | ❌ | 走 RGSS(Ruby)編譯成 Windows `.exe`,無 Web 匯出,需模擬。 |
| **Unity** | ⚠️ 視情況 | 有官方 **WebGL 匯出**(→ WASM),但需**專案原始碼重新建置**;**不能**把既有原生 build 轉成 Web。WebGL build 另有限制(無原生外掛、執行緒受限、下載體積大、無本機檔案系統)。**只有當資料夾內已含 WebGL build 才能跑**。 |
| **Unreal** | ❌ 實務上不可行 | 官方 HTML5 / WASM 支援早已**棄用**(約 UE4.24+ 移除),UE5 無一級 Web 匯出;社群有實驗性嘗試但不成熟。 |
| **Godot / Construct / Phaser / GameMaker(HTML5 匯出)** | ✅(若已含 Web build) | 這些都能匯出成 `index.html` + wasm/data 的 Web 版;有 Web build 即可用同一套 iframe 方式執行。但本系統**無法替你產生** Web build,只能執行既有的。 |
| **DOS / 主機 ROM 等復古** | ⚠️ 可選 | 透過 WASM 模擬器(js-dos = DOSBox、EmulatorJS)可在瀏覽器執行;純用戶端、可沙箱化,屬利基功能。 |

**重點**:可在瀏覽器執行的共通條件是「資料夾內含一個可進入的 `index.html`(HTML5/WASM build)」。RPG Maker MV/MZ 與各家 HTML5 匯出符合;Unity 需事先有 WebGL build;Unreal 與舊版 RPG Maker、以及一切只有原生 `.exe` 者,用戶端路線**不可行**。

### A.3 建議納入範圍(若要做)

把「可執行」當成 §9 預覽的一種延伸型別,**低成本且自然**:

- **偵測進入點**:資料夾內有 `index.html`(或可辨識的 RPG Maker MV/MZ 結構)→ 標為 `playable`,在 UI 提供「遊玩」。
- **沙箱執行**:於 **`<iframe sandbox>` + 獨立 origin + 嚴格 CSP** 中載入該遊戲(直接複用 §9.5 的未信任內容隔離)。遊戲是任意 JS,**絕不可觸及 app 的 cookie / token**——這正呼應 §6.4 把 token 放 httpOnly cookie 的設計;獨立 origin 目前沒有(現有預覽由同一個 origin 送出,PDF 以外靠 CSP `sandbox` 隔離),要做時須另外加上。
- **可選模擬器**:對復古內容整合 js-dos / EmulatorJS 作為額外 `playable` 子型別,同樣純用戶端、沙箱化。
- **沿用既有取檔**:遊戲資產經 §9.6 的 `raw` / 既有靜態服務供應,權限走 §6.3,路徑走 §7.3。

### A.4 不建議納入範圍

- **用戶端執行任意原生 `.exe`**(Unreal 原生、Unity 原生 build、RPG Maker VX Ace 等):瀏覽器**做不到**。
- **伺服器端串流任意二進位**:雖能跑任何遊戲,但需 **每個並發工作階段一台 GPU 主機 / 容器**、即時 WebRTC + 硬體編碼 + 輸入注入 + 工作階段調度,成本高;更嚴重的是**在伺服器執行使用者提供的可執行檔 = 等同自建惡意程式沙箱**,隔離(VM / 容器、零網路外連、資源上限、用後即焚)是巨大攻擊面;另有 DRM / 反作弊 / 授權與散布的法律問題。**與本專案「本地優先、輕量、可自部署」的定位相衝突,不建議。**
- 若未來確有需求,較合理的折衷是**從使用者自己的 PC 串流**的獨立可選元件(類似 Moonlight/Sunshine、Parsec):計算與二進位都在使用者端,避免 GPU 農場與「執行他人上傳檔案」的風險——但仍是一套完整即時串流堆疊,屬本系統範圍外。

### A.5 小結

| 類別 | 結論 |
|------|------|
| RPG Maker MV/MZ、HTML5 匯出(Godot/Construct/Phaser…) | ✅ 可行,建議當 `playable` 預覽型別,沙箱 iframe 執行 |
| Unity | ⚠️ 僅限資料夾已含 WebGL build |
| 復古(DOS / ROM) | ⚠️ 可選,WASM 模擬器 |
| Unreal、舊版 RPG Maker、任意原生 `.exe` | ❌ 用戶端不可行;伺服器串流不建議(成本 / 安全) |

---

*File Tag Management System — 設計文件 v0.6*

//! Pure helpers (no browser APIs), unit-tested on the host.

pub use filetag_shared::enc;
use filetag_shared::{EffectiveField, FileEntry, SearchFilter, SearchQuery, TagChip};
use leptos::prelude::*;

/// Decodes `%XX` and `+` in a query component.
pub fn dec(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(
                    std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"),
                    16,
                ) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses `a=1&b=2` (leading `?` allowed) into decoded pairs.
pub fn parse_qs(qs: &str) -> Vec<(String, String)> {
    qs.trim_start_matches('?')
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (dec(k), dec(v)),
            None => (dec(kv), String::new()),
        })
        .collect()
}

/// One parameter of a query string. Not from the router's query map, which
/// decodes twice: a folder named `50%20off` could not be opened.
pub fn query_param(qs: &str, key: &str) -> Option<String> {
    let mut pairs = parse_qs(qs).into_iter();
    pairs.find(|(k, _)| k == key).map(|(_, v)| v)
}

pub fn is_image(path: &str) -> bool {
    let l = path.to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp", ".avif"]
        .iter()
        .any(|e| l.ends_with(e))
}

pub fn build_qs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn search_query_from(qs: &str) -> SearchQuery {
    let pairs = parse_qs(qs);
    SearchQuery::from_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

/// URL of the search page filtered to one value (chips link here, §5.6).
pub fn search_href(field_type_id: i64, value_id: i64) -> String {
    let q = SearchQuery {
        filters: vec![SearchFilter {
            field_type_id,
            field_value_id: value_id,
            strict: false,
        }],
        ..Default::default()
    };
    format!("/search?{}", build_qs(&q.to_pairs()))
}

/// URL of the browser at a directory of a storage.
pub fn browse_href(storage_id: i64, dir: &str) -> String {
    format!("/browser?s={storage_id}&p={}", enc(dir))
}

/// Sorts a listing by when each entry was changed, the latest first, folders
/// before files. Stable: the order they came in stays among equals.
pub fn newest_first(entries: &mut [FileEntry]) {
    fn key(e: &FileEntry) -> (bool, Option<(&str, &str)>) {
        (e.is_dir, e.modified_at_fs.as_deref().map(time_order))
    }
    entries.sort_by(|a, b| key(b).cmp(&key(a)));
}

/// What orders the server's times (RFC 3339 in UTC) like the times themselves:
/// the second, then the digits of its fraction. The text as a whole does not:
/// a fraction is left out when zero and loses the zeros at its end, and `Z`
/// sorts after `.`, so `…05Z` would be later than `…05.5Z`.
fn time_order(rfc3339: &str) -> (&str, &str) {
    let time = rfc3339.strip_suffix('Z').unwrap_or(rfc3339);
    let (second, fraction) = time.split_once('.').unwrap_or((time, ""));
    (second, fraction.trim_end_matches('0'))
}

/// "手機遊戲 / 明日方舟" — falls back to the value when no breadcrumb.
pub fn crumb_label(breadcrumb: &[String], value: &str) -> String {
    if breadcrumb.is_empty() {
        value.to_string()
    } else {
        breadcrumb.join(" / ")
    }
}

/// Groups effective fields by field type, keeping the server's order.
pub fn group_fields(fields: &[EffectiveField]) -> Vec<(i64, String, Vec<EffectiveField>)> {
    let mut out: Vec<(i64, String, Vec<EffectiveField>)> = Vec::new();
    for f in fields {
        match out.iter_mut().find(|(id, _, _)| *id == f.field_type_id) {
            Some((_, _, v)) => v.push(f.clone()),
            None => out.push((f.field_type_id, f.field_type_name.clone(), vec![f.clone()])),
        }
    }
    out
}

/// Distinct chips across many items (for batch removal), sorted by label.
pub fn union_chips<'a>(lists: impl IntoIterator<Item = &'a Vec<TagChip>>) -> Vec<TagChip> {
    let mut out: Vec<TagChip> = Vec::new();
    for l in lists {
        for c in l.iter().filter(|c| !c.inherited) {
            if !out.iter().any(|o| o.value_id == c.value_id) {
                out.push(c.clone());
            }
        }
    }
    out.sort_by(|a, b| (a.field_type_id, &a.breadcrumb).cmp(&(b.field_type_id, &b.breadcrumb)));
    out
}

/// The server's (English, stable) error messages in the UI's language.
/// Unknown messages are shown as they are.
pub fn zh_error(msg: &str) -> String {
    let known = match msg {
        "2FA is already enabled; disable it first" => "兩步驟驗證已經啟用，請先停用",
        "a field type with this name already exists" => "已經有同名的欄位",
        "a folder needs a storage" => "指定資料夾時也要指定儲存空間",
        "a scan is already running" => "已有掃描在進行中",
        "the cancelled scan has not ended yet" => {
            "剛才取消的掃描還在等磁碟回應，請稍後再試；若磁碟已經無法使用，請更改根目錄或重新啟動伺服器"
        }
        "a scan is running; cancel it first" => "掃描進行中，請先取消掃描",
        "a value with this name already exists at the destination" => "目的地已經有同名的值",
        "a value with this name already exists here" => "這一層已經有同名的值",
        "alias already exists" => "這個別名已經存在",
        "alias equals the value itself" => "別名不能和標籤本身相同",
        "the server is converting as many videos as it can, try later" => {
            "伺服器同時轉檔的影片已達上限，請稍後再試"
        }
        "your other videos are still being converted" => {
            "您的其他影片還在轉檔中，請先關閉或等它們結束後再試"
        }
        "the server is sending as many ZIP downloads as it can, try later" => {
            "伺服器同時進行的 ZIP 下載已達上限，請稍後再試"
        }
        "your other ZIP downloads are still running" => {
            "您已有 2 個 ZIP 下載在進行中，請等其中一個完成或取消後再試"
        }
        "this server cannot convert videos" => "這台伺服器無法轉檔",
        "this video cannot be converted" => "這部影片無法轉檔（檔案可能已損壞，或畫面太大）",
        "you may not have videos converted" => "您沒有使用伺服器轉檔的權限",
        "archive listing supports zip only" => "只支援列出 zip 的內容",
        "archive too large to list" => "壓縮檔太大，無法列出內容",
        "at least one active system administrator must remain" => {
            "至少要保留一位啟用中的系統管理員"
        }
        "at least one active system administrator with a passkey must remain" => {
            "至少要保留一位啟用中、有 Passkey 的系統管理員"
        }
        "an administrator needs at least one passkey" => {
            "系統管理員至少要有一個 Passkey，請先新增另一個"
        }
        "administrators need to sign in with a passkey" => {
            "系統管理員要用 Passkey 登入才能管理"
        }
        "administrators add a passkey with one they have, or with a one-time code" => {
            "系統管理員要以現有的 Passkey 或一次性代碼才能新增 Passkey，只有密碼不行"
        }
        "at least one filter is required" => "請至少選一個條件",
        "at most 20 passkeys per account" => {
            "一個帳號最多 20 個 Passkey，請先移除不再使用的"
        }
        "passkeys need https and a name instead of an IP address" => {
            "Passkey 需要以 https 與網域名稱開啟本站，不能用 IP 位址"
        }
        "your rights have changed; try again" => "您的權限剛剛有變更，請再試一次",
        "the passkey could not be checked; try again" => "無法確認這個 Passkey，請再試一次",
        filetag_shared::CONFIRM => "這項操作需要以 Passkey 確認是您本人，請再試一次",
        "this code is not valid (any more)" => {
            "這個代碼無效：可能打錯、已經用過、超過 30 分鐘，或已經被新的代碼取代"
        }
        "you have no passkey for this address" => {
            "您在這個網址還沒有 Passkey，請先到「我的帳號」新增"
        }
        "one-time codes are for active system administrators" => {
            "只能為啟用中的系統管理員發出一次性代碼"
        }
        "turning on two-step verification takes the password" => {
            "啟用兩步驟驗證需要目前的密碼，請重新載入頁面"
        }
        "adding a passkey takes the password" => "新增 Passkey 需要目前的密碼，請重新載入頁面",
        "this passkey exists already" => "這個 Passkey 已經登記過了",
        "search for a name of at most 100 characters" => "要找的檔名太長（最多 100 字）",
        "at most 200 excluded names" => "略過的名稱最多 200 個",
        "at most 20 filters" => "條件最多 20 個，請先移除幾個",
        "at most 50 changes per batch" => "一次最多套用或移除 50 個標籤",
        "at most 2000 targets per batch" => "一次最多選取 2000 個項目",
        "email too long" => "Email 太長（最多 254 字）",
        "cannot deactivate yourself" => "不能停用自己的帳號",
        "cannot delete yourself" => "不能刪除自己的帳號",
        "cannot grant permissions beyond your own" => "不能授予超過自己擁有的權限",
        "cannot lift a restriction beyond your own permissions" => {
            "不能解除限制自己的拒絕規則，請聯絡系統管理員"
        }
        "cannot merge a value into itself" => "不能和自己合併",
        "cannot merge a value that has children; move or merge its children first" => {
            "這個值底下還有子分類，請先移動或合併它們"
        }
        "cannot move a folder into itself" => "不能把資料夾對應到它自己裡面",
        "cannot move a value into its own subtree" => "不能移到自己的子分類底下",
        "choose files, folders or both" => "請至少選擇檔案或資料夾其中一種",
        "covers are set on folders" => "只有資料夾能設定封面",
        "cross-origin request refused" => {
            "伺服器不接受從這個網址送出的變更。經由反向代理開啟時，請管理員檢查 TRUST_PROXY 與代理轉送的主機名稱"
        }
        "current password is incorrect" => "目前的密碼不正確",
        filetag_shared::MOVING => "資料庫正在搬移，完成之前無法修改，請稍後再試",
        filetag_shared::NOT_ANSWERING => {
            "這個儲存空間的磁碟沒有回應，暫時無法讀取裡面的檔案，請稍後再試"
        }
        "that is the database in use" => "目前使用的就是這個資料庫",
        "the CA certificate cannot be read; it must be in PEM format" => {
            "無法讀取憑證機構的憑證，格式必須是 PEM（以 -----BEGIN CERTIFICATE----- 開頭）"
        }
        "the account exists already" => {
            "資料庫伺服器上已經有同名的帳號，請換一個名稱，或改選「使用已經建好的資料庫」"
        }
        "the account's name is missing or invalid" => "請檢查資料庫的帳號（最多 63 字）",
        "the administrator account may not make databases and accounts" => {
            "這個管理員帳號沒有建立資料庫與帳號的權限"
        }
        "the database exists already" => {
            "資料庫伺服器上已經有同名的資料庫，請換一個名稱，或改選「使用已經建好的資料庫」"
        }
        "the database is being moved already" => "資料庫正在搬移中",
        "the database is set with DATABASE_URL" => {
            "資料庫由環境變數 DATABASE_URL 指定，只能在那裡修改"
        }
        "the database's name is missing or invalid" => "請檢查資料庫名稱（最多 63 字）",
        "the first account is missing" => {
            "這個資料庫裡還沒有任何帳號，請填寫第一位管理員的帳號與密碼"
        }
        "the new database already has data in it" => {
            "新的資料庫裡已經有網站的資料，請改用空的資料庫"
        }
        "the path is too long to be remembered" => "路徑太長，資料庫無法記錄這個項目",
        "the server's address is missing or invalid" => "請檢查主機名稱或位址",
        "this account may not make tables in the database" => {
            "這個帳號沒有在資料庫裡建立資料表的權限（需要 public schema 的 CREATE 權限）"
        }
        "this server has been set up already" => "這台伺服器已經設定好了",
        "wrong setup code" => {
            "設定碼不正確。伺服器每次啟動都會換一組，請使用紀錄裡最新的那一組"
        }
        "enable two-step verification before using admin rights" => {
            "請先啟用兩步驟驗證，才能使用管理權限"
        }
        "excluded entries are names, not paths" => "略過清單請填名稱，不要填路徑",
        "folder is deeper than the storage's max depth" => "這個資料夾超過設定的最大深度",
        "grant at least one action" => "請至少勾選一個動作",
        "group already exists" => "已經有同名的群組",
        "invalid code" => "驗證碼不正確",
        "invalid path" => "路徑無效",
        "invalid request body" | "expected application/json" | "bad resource_type"
        | "resource_id required" => "伺服器看不懂這個要求，請重新載入頁面後再試",
        "invalid resource" => "找不到這個範圍",
        "invalid zip" => "這個 zip 檔已損壞或格式不正確",
        "is a directory" => "這是資料夾",
        "max depth too large" => "最大深度過大",
        "name is required" | "name required" => "請輸入名稱",
        "name too long" | "value too long" | "alias too long" => "名稱太長（最多 200 字）",
        "no targets" => "請先選取項目",
        "nothing to do" => "請先選擇要套用或移除的標籤",
        "no scan running" => "目前沒有掃描在進行",
        "only folders can be scanned" => "只能掃描資料夾",
        filetag_shared::HTTPS_ONLY => {
            "這個網站只能用 https:// 的網址開啟，請把網址開頭的 http:// 改成 https://"
        }
        "parent is in a different field type" => "上層分類屬於別的欄位",
        "password must be at least 8 characters" => "密碼至少要 8 個字元",
        "password must be at most 72 bytes" => "密碼太長（最多 72 位元組，約 24 個中文字）",
        "path not found" => "找不到該路徑",
        "rescan interval must be 1–720 hours" => "自動掃描間隔須為 1–720 小時",
        "root_path is not an existing folder on the server" => "伺服器上找不到這個資料夾",
        "root_path is required" => "請輸入根目錄路徑",
        "root_path must be an absolute path" => "根目錄必須是絕對路徑",
        "run 2FA setup first" => "請先開始設定兩步驟驗證",
        "not a regular file" => "這不是一般檔案，無法開啟",
        "scan failed" | "internal error" => "伺服器發生錯誤，請查看伺服器紀錄",
        "this item has permission rules; only an administrator can move or forget it" => {
            "這個項目（或它裡面）設有權限規則，需要管理員才能對應或清除"
        }
        "on a NAS the cover must be a picture" => "NAS 儲存空間的封面必須是圖片",
        "the cover must be a picture (not AVIF), a PDF or a video" => "封面必須是圖片（AVIF 除外）、PDF 或影片",
        "several names in this folder are not valid Unicode and look the same; rename them on the server" => {
            "這個資料夾裡有多個檔名無法辨識且看起來相同，請先在伺服器上重新命名"
        }
        "the folder cannot be read" => "伺服器無法讀取這個資料夾，請檢查權限",
        "the server has no permission to read this" => {
            "伺服器程式沒有權限讀取這個項目，請檢查檔案系統的權限"
        }
        "the items must be in one folder" => "一次下載的項目必須在同一個資料夾裡",
        "the Origin header is missing" => {
            "瀏覽器沒有說明這個頁面的網址，無法使用 Passkey；請換一個瀏覽器，或停用會移除它的擴充功能"
        }
        "the item is there again, or cannot be checked; scan the storage again" => {
            "這個項目可能已經回到原位，或目前無法確認；請重新掃描後再處理"
        }
        "the storage's folder is not available" => {
            "找不到這個儲存空間的根目錄（磁碟沒有掛載，或資料夾已被移走？）"
        }
        "the NAS cannot be reached" => "目前連不上 NAS（可能關機、休眠或網路不通），請稍後再試",
        "the NAS refused the account or its password" => {
            "NAS 不接受這個帳號或密碼。請管理員到「管理 → 儲存空間」檢查設定"
        }
        "the NAS's name cannot be found" => "找不到這個名稱的 NAS，可以改填它的 IP 位址",
        "the NAS's address is missing or invalid" => "請檢查 NAS 的位址與連接埠",
        "this address may not be used for a storage" => {
            "不能使用這個位址：它指向伺服器自己，或雲端主機的內部服務"
        }
        "no protected connection to the NAS is possible (SMB 2 or later)" => {
            "無法與 NAS 建立受保護的連線，請確認它開啟了 SMB 2 以上的版本"
        }
        "the NAS has no share of this name" => "NAS 上沒有這個名稱的分享",
        "the account may not open this share" => "這個帳號沒有開啟這個分享的權限",
        "the share's name is missing or invalid" => "請檢查分享的名稱",
        "the NAS account is missing or invalid" => "請檢查 NAS 的帳號與網域",
        "enter the password of the NAS account" => "請輸入 NAS 帳號的密碼",
        "another program is using this file" => "別的程式正在使用這個檔案，請稍後再試",
        "this folder is reached through a link; scan the real folder" => {
            "這個資料夾是經由連結進入的，請改為掃描實際的資料夾"
        }
        "the NAS sent a list of this folder that makes no sense" => {
            "NAS 傳來的資料夾清單內容不合理，無法顯示這個資料夾（可能是 NAS 故障，請檢查或重新啟動它）"
        }
        "this folder has too many items" => "這個資料夾的項目太多，無法顯示",
        "more items than one scan takes; nothing was marked missing" => {
            "項目數量超過一次掃描的上限（SCAN_MAX_ITEMS），掃描已停止，沒有把任何項目標為遺失"
        }
        "more folders than a scan can keep track of; nothing was marked missing" => {
            "NAS 回報的資料夾多到無法逐一記下，掃描已停止，沒有把任何項目標為遺失"
        }
        "the type of a storage cannot be changed" => "儲存空間的類型不能變更",
        "videos on this storage cannot be converted" => "NAS 上的影片無法由伺服器轉檔",
        "the storage folder is empty; nothing was marked missing" => {
            "根目錄是空的（磁碟沒有掛載？），因此沒有把任何項目標為遺失"
        }
        "the new path must be the same kind (file or folder)" => {
            "新位置必須是同一種項目（檔案對檔案、資料夾對資料夾）"
        }
        "too many attempts, try again later" => "失敗太多次，已暫時鎖定（預設 15 分鐘），請稍後再試",
        "unknown field type" | "unknown field value" | "unknown parent value" => {
            "這個標籤已不存在，請重新整理"
        }
        "unknown user or group" => "找不到這個使用者或群組",
        "unsupported storage type" => "不支援這種儲存空間",
        "value does not belong to this field type" => "這個值不屬於這個欄位，請重新整理",
        "name contains control characters"
        | "value contains control characters"
        | "alias contains control characters" => "名稱含有不允許的字元",
        "username contains control characters" => "帳號含有不允許的字元",
        "username or email already exists" => "帳號或 Email 已經有人使用",
        "text required" => "請輸入要比對的文字",
        "text too long" => "要比對的文字太長（最多 200 字）",
        "text contains control characters" => "要比對的文字含有不允許的字元",
        "this is not a folder" => "這不是資料夾",
        "too many rules (at most 200)" => "規則最多 200 條，請先刪除不需要的",
        "nobody with the rights for it is behind this rule" => {
            "這條規則目前沒有作用：建立它的人已停用、已刪除，或不再有權限"
        }
        "too much at once" => "一次處理的項目太多，請分批進行",
        "too many levels (at most 32)" => "層數太多（最多 32 層）",
        "username required" => "請輸入帳號",
        "username too long" => "帳號太長（最多 64 字）",
        "value required" | "alias required" => "請輸入名稱",
        "values are in different field types" => "兩個值屬於不同欄位，不能合併",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    if let Some(n) =
        msg.strip_suffix(" item(s) still have several values for this field; remove extras first")
    {
        return format!("還有 {n} 個項目在這個欄位有多個值，請先移除多餘的");
    }
    if let Some(m) = msg.strip_prefix("database: ") {
        return zh_database(m);
    }
    let between = |start: &str, end: &str| msg.strip_prefix(start)?.strip_suffix(end);
    if let Some(table) = between("the database is not empty: it has a table \"", "\"") {
        return format!("這個資料庫裡已經有別的程式的資料（資料表 {table}），請改用空的資料庫");
    }
    if let Some(path) = between("the path \"", "\" is too long for PostgreSQL") {
        return format!("路徑「{path}」太長，PostgreSQL 無法記錄；請先縮短，或清除它的紀錄");
    }
    if let Some(name) = between("the database's encoding is ", ", but must be UTF8") {
        return format!("這個資料庫的編碼是 {name}，必須是 UTF8");
    }
    if msg.starts_with("the database (schema v") {
        return "這個資料庫是較新版本的 FileTag 寫入的，請先更新這台伺服器的程式".into();
    }
    if let Some((old, needed)) =
        between("PostgreSQL ", " or later is needed").and_then(|m| m.split_once(" is too old: "))
    {
        return format!("PostgreSQL {old} 太舊，需要 {needed} 以上的版本");
    }
    msg.to_string()
}

/// What the usual answers of PostgreSQL, and failed connections to it, mean.
/// The original words follow: they say more, and can be searched for.
fn zh_database(msg: &str) -> String {
    const KNOWN: [(&str, &str); 19] = [
        ("another server is using", "另一台 FileTag 伺服器正在使用這個資料庫"),
        ("SQLSTATE 28P01", "資料庫的帳號或密碼不正確"),
        (
            "SQLSTATE 28",
            "資料庫伺服器不讓這個帳號登入：帳號不存在，或伺服器（pg_hba.conf）不允許這樣的連線",
        ),
        ("SQLSTATE 3D000", "資料庫伺服器上沒有這個資料庫"),
        ("SQLSTATE 42501", "資料庫的帳號權限不足"),
        ("SQLSTATE 53300", "資料庫伺服器的連線數已滿"),
        ("SQLSTATE 57P", "資料庫伺服器正在啟動或關閉，請稍後再試"),
        (
            "Connection refused",
            "連不上資料庫伺服器，請檢查主機與連接埠，並確認它已經啟動",
        ),
        ("failed to lookup address", "找不到這個主機，請檢查名稱"),
        (
            "timed out",
            "資料庫伺服器沒有回應，請檢查主機與連接埠，以及防火牆",
        ),
        (
            "error connecting",
            "連不上資料庫伺服器，請檢查主機與連接埠",
        ),
        (
            "server does not support TLS",
            "資料庫伺服器沒有啟用加密（TLS）；如果它就在同一台機器或私人網路，可以選擇不加密",
        ),
        (
            "not valid for name",
            "憑證上的名稱和填寫的主機不同，請填寫憑證上的名稱",
        ),
        ("certificate expired", "資料庫伺服器的憑證已經過期"),
        (
            "invalid peer certificate",
            "無法信任資料庫伺服器的憑證；如果它是由自己的憑證機構簽發，請選擇「自己的憑證機構」並貼上該機構的憑證",
        ),
        (
            "HandshakeFailure",
            "無法建立加密連線：PostgreSQL 17 和更早的版本加密時只提供 P-256 曲線，本系統基於安全考量不使用；請改用 PostgreSQL 18 以上的版本",
        ),
        (
            "ProtocolVersion",
            "無法建立加密連線：資料庫伺服器必須支援 TLS 1.3",
        ),
        ("TLS handshake", "無法建立加密連線"),
        ("connection was lost", "和資料庫伺服器的連線中斷了"),
    ];
    let known = KNOWN.iter().find(|(part, _)| msg.contains(part));
    let means = known.map_or("資料庫伺服器回報錯誤", |(_, means)| means);
    format!("{means}（{msg}）")
}

/// Does `user@host:5432/database` name a server on this very machine, so that
/// nothing passes over a network?
pub fn is_local_database(place: &str) -> bool {
    let server = place.split('/').next().unwrap_or_default();
    let address = server.rsplit_once('@').map_or(server, |(_, a)| a);
    let host = address.rsplit_once(':').map_or(address, |(h, _)| h);
    // Nothing before the first slash: the path of a socket.
    host.is_empty()
        || host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Empties a form's field after it was sent, unless something else has been
/// typed into it since: the next name of several, on a slow line.
pub fn clear_sent(field: RwSignal<String>, sent: &str) {
    field.maybe_update(|now| {
        let same = now == sent;
        if same {
            now.clear();
        }
        same
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let s = "作品/明日方舟 & co=1+%";
        assert_eq!(dec(&enc(s)), s);
        assert_eq!(dec("a+b%2Fc%"), "a b/c%");
        assert_eq!(enc("a b"), "a%20b");
    }

    #[test]
    fn qs_round_trip_for_search() {
        let href = search_href(3, 9);
        let q = search_query_from(href.trim_start_matches("/search"));
        assert_eq!(
            q.filters,
            vec![SearchFilter {
                field_type_id: 3,
                field_value_id: 9,
                strict: false
            }]
        );
        let pairs = parse_qs("?s=1&p=A%2FB%2F&flag");
        assert_eq!(pairs[1], ("p".to_string(), "A/B/".to_string()));
        assert_eq!(pairs[2], ("flag".to_string(), String::new()));
        let href = browse_href(1, "50%20off/");
        assert_eq!(query_param(&href[9..], "p").unwrap(), "50%20off/");
        assert_eq!(query_param("s=1", "p"), None);
    }

    #[test]
    fn newest_first_goes_by_the_time_not_its_text() {
        let entry = |path: &str, at: Option<&str>| FileEntry {
            path: path.into(),
            is_dir: path.ends_with('/'),
            size_bytes: None,
            modified_at_fs: at.map(str::to_string),
            id: None,
            thumbnail_path: None,
            tags: vec![],
            can_tag: false,
        };
        // As the server writes them: no fraction of a second when it is zero,
        // and no zeros at its end.
        let mut list = vec![
            entry("never", None),
            entry("whole", Some("2026-01-02T03:04:05Z")),
            entry("half", Some("2026-01-02T03:04:05.5Z")),
            entry("half too", Some("2026-01-02T03:04:05.500Z")),
            entry("more", Some("2026-01-02T03:04:05.51Z")),
            entry("nanos", Some("2026-01-02T03:04:05.000000006Z")),
            entry("before", Some("2026-01-02T03:04:04.999999999Z")),
            entry("after", Some("2026-01-02T03:04:06Z")),
            entry("old folder/", Some("2020-01-01T00:00:00Z")),
            entry("new folder/", Some("2020-01-01T00:00:00.25Z")),
        ];
        newest_first(&mut list);
        let names: Vec<_> = list.iter().map(|e| e.path.as_str()).collect();
        let want = [
            "new folder/",
            "old folder/",
            "after",
            "more",
            "half",
            "half too",
            "nanos",
            "whole",
            "before",
            "never",
        ];
        assert_eq!(names, want);
    }

    #[test]
    fn labels_and_grouping() {
        assert_eq!(crumb_label(&["a".into(), "b".into()], "b"), "a / b");
        assert_eq!(crumb_label(&[], "x"), "x");
        let f = |ft: i64, v: i64| EffectiveField {
            field_type_id: ft,
            field_type_name: format!("t{ft}"),
            value_id: v,
            value: v.to_string(),
            source_path: String::new(),
            inherited: false,
            breadcrumb: vec![],
        };
        let g = group_fields(&[f(1, 1), f(2, 2), f(1, 3)]);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].2.len(), 2);
    }

    #[test]
    fn server_messages_are_translated() {
        assert_eq!(zh_error("invalid code"), "驗證碼不正確");
        assert_eq!(
            zh_error("3 item(s) still have several values for this field; remove extras first"),
            "還有 3 個項目在這個欄位有多個值，請先移除多餘的"
        );
        assert_eq!(zh_error("something new"), "something new");
        // The login page is where this one is seen.
        assert!(zh_error(filetag_shared::HTTPS_ONLY).contains("https://"));
        assert_eq!(
            zh_error("PostgreSQL 17 is too old: 18 or later is needed"),
            "PostgreSQL 17 太舊，需要 18 以上的版本"
        );
        let newer = "the database (schema v10) was written by a newer version; this program supports up to v9. Update it, or restore a backup";
        assert!(zh_error(newer).contains("較新版本"));
        let table = "the database is not empty: it has a table \"users\"";
        assert!(zh_error(table).contains("（資料表 users）"));
    }

    /// Messages that nobody sees as they are.
    const NOT_SHOWN: &[&str] = &[
        // `ApiError` has its own words for these, by the status.
        "forbidden",
        "not found",
        "rate limit exceeded",
        "unauthorized",
        "invalid credentials",
        "this took too long",
        filetag_shared::SETUP_REQUIRED,
        // Where to go after signing in with GitHub or Google.
        "email_unverified",
        "signup_disabled",
        // Why there is no thumbnail: then there is none.
        "the PDF cannot be drawn",
        "the PDF is too large",
        "the picture cannot be drawn",
        "the video has no picture",
        "unsupported image",
        "image exceeds pixel limit",
        "decoding the image would exceed the memory limit",
        "too large",
        // The scan is "cancelled", which is no error.
        "cancelled",
        // The player that has asked for something else does not wait for this.
        "the player asked for something else",
    ];

    /// What the server puts together first: the file, how it is written there,
    /// and what comes of it.
    const PUT_TOGETHER: &[(&str, &str, &[&str])] = &[
        (
            "api/files.rs",
            r#"format!("at most {MAX_BATCH} targets per batch")"#,
            &["at most 2000 targets per batch"],
        ),
        (
            "api/bundle.rs",
            r#"format!("at most {MAX_BATCH} targets per batch")"#,
            &["at most 2000 targets per batch"],
        ),
        (
            "api/files.rs",
            r#"format!("at most {MAX_CHANGES} changes per batch")"#,
            &["at most 50 changes per batch"],
        ),
        (
            "api/tags.rs",
            r#"format!("at most {MAX_FILTERS} filters")"#,
            &["at most 20 filters"],
        ),
        (
            "api/tags.rs",
            "what",
            &["search for a name of at most 100 characters"],
        ),
        (
            "storage/smb.rs",
            "why",
            &[
                "the NAS's address is missing or invalid",
                "the share's name is missing or invalid",
                "the NAS account is missing or invalid",
                "the NAS's name cannot be found",
                "this address may not be used for a storage",
                "the NAS cannot be reached",
                "the NAS refused the account or its password",
                "no protected connection to the NAS is possible (SMB 2 or later)",
                "the NAS has no share of this name",
                "the account may not open this share",
            ],
        ),
        (
            "server/src/database.rs",
            r#"format!("{what} is missing or invalid")"#,
            &[
                "the database's name is missing or invalid",
                "the account's name is missing or invalid",
            ],
        ),
        (
            "server/src/database.rs",
            r#"format!("database: {m}")"#,
            &["database: something new"],
        ),
        (
            "db/transfer.rs",
            r#"format!("database: copying {}: {e}", table.0)"#,
            &["database: copying files: something new"],
        ),
        (
            "db/transfer.rs",
            r#"format!( "the path {path:?} is too long for PostgreSQL" )"#,
            &["the path \"a/b\" is too long for PostgreSQL"],
        ),
        // Of DATABASE_URL, which stops the server: nobody can open a page.
        (
            "db/pg.rs",
            r#"format!("database address: {e}")"#,
            &[],
        ),
        (
            "server/src/db.rs",
            r#"format!( "the database (schema v{version}) was written by a newer version; this program supports up to v{latest}. Update it, or restore a backup" )"#,
            &["the database (schema v10) was written by a newer version; this program supports up to v9. Update it, or restore a backup"],
        ),
        (
            "server/src/db.rs",
            r#"format!( "the database is not empty: it has a table {name:?}" )"#,
            &["the database is not empty: it has a table \"users\""],
        ),
        (
            "server/src/db.rs",
            r#"format!( "PostgreSQL {version} is too old: {PG_OLDEST} or later is needed" )"#,
            &["PostgreSQL 17 is too old: 18 or later is needed"],
        ),
        (
            "server/src/db.rs",
            r#"format!( "the database's encoding is {encoding}, but must be UTF8" )"#,
            &["the database's encoding is LATIN1, but must be UTF8"],
        ),
        (
            "tags/vocab.rs",
            r#"format!( "{dupes} item(s) still have several values for this field; remove extras first" )"#,
            &["3 item(s) still have several values for this field; remove extras first"],
        ),
        // These are `clean_label`, see below.
        ("tags/vocab.rs", r#"format!("{what} required")"#, &[]),
        ("tags/vocab.rs", r#"format!("{what} too long")"#, &[]),
        (
            "tags/vocab.rs",
            r#"format!( "{what} contains control characters" )"#,
            &[],
        ),
    ];

    /// What is between the brackets that end after the start of `src`.
    fn in_brackets(src: &str) -> &str {
        let (mut depth, mut quoted, mut chars) = (0, false, src.char_indices());
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' if quoted => drop(chars.next()),
                '"' => quoted = !quoted,
                '(' if !quoted => depth += 1,
                ')' if !quoted && depth == 0 => return &src[..i],
                ')' if !quoted => depth -= 1,
                _ => {}
            }
        }
        panic!("no end: {src:.200}");
    }

    /// The strings in `code`, and what is around them.
    fn strings(code: &str) -> (Vec<String>, String) {
        let (mut found, mut around, mut chars) = (vec![], String::new(), code.chars().peekable());
        while let Some(c) = chars.next() {
            if c != '"' {
                around.push(c);
                continue;
            }
            let mut text = String::new();
            loop {
                match chars.next().expect("the end of a string") {
                    '"' => break,
                    '\\' if chars.peek().is_some_and(|c| c.is_whitespace()) => {
                        while chars.next_if(|c| c.is_whitespace()).is_some() {}
                    }
                    '\\' => text.extend(chars.next()),
                    c => text.push(c),
                }
            }
            found.push(text);
        }
        (found, around)
    }

    /// Goes through the source of the server for all that it may answer: a new
    /// message without a translation is found here, not by those who read it.
    #[test]
    fn every_message_of_the_server_is_translated() {
        fn read(dir: &std::path::Path, to: &mut Vec<(String, String)>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let path = e.unwrap().path();
                if path.is_dir() {
                    read(&path, to);
                } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let code = text.split("\nmod tests {").next().unwrap();
                    let name = path.to_string_lossy().replace('\\', "/");
                    to.push((name, code.to_string()));
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        read(&root.join("server/src"), &mut files);
        read(&root.join("shared/src"), &mut files);

        // A constant of the same file, or of any other.
        let constant = |file: &str, name: &str| {
            let is = format!("const {name}: &str =");
            let value = |(_, code): &(String, String)| {
                let (_, rest) = code.split_once(&is)?;
                strings(rest.split_inclusive("\";").next()?).0.pop()
            };
            let here = files.iter().filter(|(f, _)| f == file).find_map(value);
            here.or_else(|| files.iter().find_map(value))
        };
        let (mut said, mut unknown) = (Vec::new(), Vec::new());
        let mut unused: Vec<_> = PUT_TOGETHER.iter().collect();
        for (file, code) in &files {
            for call in [
                "Error::invalid(",
                "Error::conflict(",
                "Error::Invalid(",
                "Error::Conflict(",
                "Error::Forbidden(",
                "error_response(",
                "clean_label(",
            ] {
                for (at, _) in code.match_indices(call) {
                    let mut arg = in_brackets(&code[at + call.len()..]);
                    if call == "error_response(" {
                        arg = arg.split_once(',').unwrap().1;
                    }
                    let (mut found, around) = strings(arg);
                    if call == "clean_label(" {
                        // What it is a label of comes last; not in its own code.
                        let what = found.pop().filter(|what| !what.is_empty());
                        let ends = ["required", "too long", "contains control characters"];
                        said.extend(
                            what.iter()
                                .flat_map(|w| ends.map(|end| format!("{w} {end}"))),
                        );
                        continue;
                    }
                    let words = around.split(|c: char| !c.is_alphanumeric() && c != '_');
                    let names = words.filter(|w| w.len() > 1 && !w.contains(char::is_lowercase));
                    found.extend(names.filter_map(|name| constant(file, name)));
                    let arg = arg.split_whitespace().collect::<Vec<_>>().join(" ");
                    let arg = arg.trim_end_matches(',');
                    if ["m", "&m", "_", "msg: &str", "msg.into()"].contains(&arg) {
                        continue; // only passed on
                    }
                    // A variable: what it was set to just before.
                    let name = arg.trim_end_matches(".into()");
                    if let Some(set) = code[..at].rfind(&format!("let {name} =")) {
                        found = strings(&code[set..at]).0;
                        found.retain(|m| m.contains(' ') && !m.contains('{'));
                    }
                    if !found.is_empty() && !arg.contains("format!") {
                        said.extend(found);
                    } else if let Some((.., all)) = PUT_TOGETHER
                        .iter()
                        .find(|(f, a, _)| file.ends_with(f) && *a == arg)
                    {
                        unused.retain(|(f, a, _)| !(file.ends_with(f) && *a == arg));
                        said.extend(all.iter().map(|m| m.to_string()));
                    } else {
                        unknown.push(format!("{file}: {arg}"));
                    }
                }
            }
        }
        assert!(said.len() > 200, "{} found", said.len());
        assert!(
            unknown.is_empty(),
            "what do these say? See PUT_TOGETHER: {unknown:#?}"
        );
        assert!(unused.is_empty(), "no longer there: {unused:?}");
        said.sort();
        said.dedup();
        said.retain(|m| !NOT_SHOWN.contains(&&**m) && zh_error(m) == *m);
        assert!(said.is_empty(), "not translated: {said:#?}");
    }

    #[test]
    fn database_messages_are_explained() {
        for (msg, part) in [
            (
                "password authentication failed for user \"x\" (SQLSTATE 28P01)",
                "帳號或密碼不正確",
            ),
            (
                "no pg_hba.conf entry for host \"::1\" (SQLSTATE 28000)",
                "pg_hba.conf",
            ),
            (
                "error connecting to server: Connection refused (os error 111)",
                "已經啟動",
            ),
            (
                "error performing TLS handshake: received fatal alert: HandshakeFailure",
                "PostgreSQL 18",
            ),
            ("something new (SQLSTATE XX000)", "回報錯誤"),
        ] {
            let zh = zh_error(&format!("database: {msg}"));
            assert!(zh.contains(part), "{zh}");
            assert!(zh.ends_with(&format!("（{msg}）")), "{zh}");
        }
    }

    #[test]
    fn databases_on_this_machine() {
        for place in [
            "me@localhost:5432/x",
            "me@127.0.0.1:5432/x",
            "me@::1:5432/x",
            "me@/run/postgresql:5432/x",
        ] {
            assert!(is_local_database(place), "{place}");
        }
        for place in ["me@db:5432/localhost", "localhost@10.0.0.2:5432/a@b"] {
            assert!(!is_local_database(place), "{place}");
        }
    }
}

//! Pure helpers (no browser APIs), unit-tested on the host.

pub use filetag_shared::enc;
use filetag_shared::{EffectiveField, SearchFilter, SearchQuery, TagChip};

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
        "a group this user belongs to is denied admin; pick another account" => {
            "此使用者所屬的群組被拒絕管理員權限，請改用其他帳號"
        }
        "a scan is already running" => "已有掃描在進行中",
        "a scan is running; cancel it first" => "掃描進行中，請先取消掃描",
        "a value with this name already exists at the destination" => "目的地已經有同名的值",
        "a value with this name already exists here" => "這一層已經有同名的值",
        "alias already exists" => "這個別名已經存在",
        "alias equals the value itself" => "別名不能和標籤本身相同",
        "the server is converting as many videos as it can, try later" => {
            "伺服器同時轉檔的影片已達上限，請稍後再試"
        }
        "this server cannot convert videos" => "這台伺服器無法轉檔",
        "this video cannot be converted" => "這部影片無法轉檔（檔案可能已損壞）",
        "you may not have videos converted" => "您沒有使用伺服器轉檔的權限",
        "archive listing supports zip only" => "只支援列出 zip 的內容",
        "archive too large to list" => "壓縮檔太大，無法列出內容",
        "at least one active system administrator must remain" => {
            "至少要保留一位啟用中的系統管理員"
        }
        "at least one filter is required" => "請至少選一個條件",
        "at most 200 excluded names" => "略過的名稱最多 200 個",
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
        "covers are set on folders" => "只有資料夾能設定封面",
        "current password is incorrect" => "目前的密碼不正確",
        "enable two-step verification before using admin rights" => {
            "請先啟用兩步驟驗證，才能使用管理權限"
        }
        "excluded entries are names, not paths" => "略過清單請填名稱，不要填路徑",
        "folder is deeper than the storage's max depth" => "這個資料夾超過設定的最大深度",
        "grant at least one action" => "請至少勾選一個動作",
        "group already exists" => "已經有同名的群組",
        "invalid code" => "驗證碼不正確",
        "invalid path" => "路徑無效",
        "invalid resource" => "找不到這個範圍",
        "invalid zip" => "這個 zip 檔已損壞或格式不正確",
        "is a directory" => "這是資料夾",
        "max depth too large" => "最大深度過大",
        "name is required" | "name required" => "請輸入名稱",
        "name too long" | "value too long" | "alias too long" => "名稱太長（最多 200 字）",
        "no scan running" => "目前沒有掃描在進行",
        "only folders can be scanned" => "只能掃描資料夾",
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
        "scan failed" => "伺服器發生錯誤，請查看伺服器紀錄",
        "this item has permission rules; only an administrator can move or forget it" => {
            "這個項目（或它裡面）設有權限規則，需要管理員才能對應或清除"
        }
        "the cover must be an image file" => "封面必須是圖片檔",
        "several names in this folder are not valid Unicode and look the same; rename them on the server" => {
            "這個資料夾裡有多個檔名無法辨識且看起來相同，請先在伺服器上重新命名"
        }
        "the folder cannot be read" => "伺服器無法讀取這個資料夾，請檢查權限",
        "the server has no permission to read this" => {
            "伺服器程式沒有權限讀取這個項目，請檢查檔案系統的權限"
        }
        "the storage's folder is not available" => {
            "找不到這個儲存空間的根目錄（磁碟沒有掛載，或資料夾已被移走？）"
        }
        "the storage folder is empty; nothing was marked missing" => {
            "根目錄是空的（磁碟沒有掛載？），因此沒有把任何項目標為遺失"
        }
        "the new path must be the same kind (file or folder)" => {
            "新位置必須是同一種項目（檔案對檔案、資料夾對資料夾）"
        }
        "too many attempts, try again later" => "嘗試次數過多，請稍後再試",
        "unknown field type" | "unknown field value" | "unknown parent value" => {
            "這個標籤已不存在，請重新整理"
        }
        "unknown user or group" => "找不到這個使用者或群組",
        "username contains control characters" => "帳號含有不允許的字元",
        "username or email already exists" => "帳號或 Email 已經有人使用",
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
    msg.to_string()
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
    }
}

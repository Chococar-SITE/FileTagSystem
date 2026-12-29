//! Wire types for the REST API (§8) plus small pure helpers, shared by the
//! server (serializes) and the Leptos web UI (deserializes) so the contract is
//! checked by the compiler on both sides.

pub mod paths;
pub mod perm;

use serde::{Deserialize, Serialize};

/// Percent-encodes a query component (RFC 3986 unreserved chars kept).
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ── auth ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub email: String,
    pub is_active: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoginResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<User>,
    #[serde(default)]
    pub twofa_required: bool,
}

/// What administrators only signing in with a passkey (§6.5) means for the
/// current user in this session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdminProof {
    /// Nothing: no system administrator, or not in force.
    #[default]
    No,
    /// They should make their first one: that brings it into force.
    First,
    /// Their rights are locked until they sign in with one.
    Needed,
    /// They have signed in with one.
    Yes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeResponse {
    pub user: User,
    /// 2FA is active for this account.
    #[serde(default)]
    pub twofa_enabled: bool,
    /// Effective system-level `admin` (shows the admin pages).
    #[serde(default)]
    pub is_admin: bool,
    /// Holds admin rights that stay locked until 2FA is enabled
    /// (`REQUIRE_ADMIN_2FA`).
    #[serde(default)]
    pub admin_needs_2fa: bool,
    #[serde(default)]
    pub admin_passkey: AdminProof,
    /// System-level `manage`: may edit the vocabulary and add storages.
    #[serde(default)]
    pub can_manage: bool,
    /// Access-token lifetime in seconds, so the UI can renew ahead of expiry.
    #[serde(default)]
    pub access_ttl_secs: u64,
    /// Of those, how many the token of this request has left: a page may
    /// start with one that was issued long before. None from a server that
    /// does not say.
    #[serde(default)]
    pub access_left_secs: Option<u64>,
}

/// One signed-in device of the current user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub created_at: String,
    pub last_seen_at: String,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    /// The session making this request.
    #[serde(default)]
    pub current: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TwoFaSetup {
    pub secret: String,
    pub otpauth_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupCodes {
    pub backup_codes: Vec<String>,
}

/// Turns two-step verification on. A session alone is not enough, or whoever
/// has a stolen one could lock the owner out: it takes the password, or of
/// administrators who sign in with a passkey a signature for [`SignFor::TwoFa`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TwoFaEnable {
    /// From the app that has just been set up.
    pub code: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub signed: Option<PasskeyAssertion>,
}

/// Self-service password change.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PasswordChange {
    pub current: String,
    pub new: String,
}

/// A passkey of the current user (§6.5).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PasskeyInfo {
    pub id: i64,
    pub name: String,
    /// The only address it works at, like `https://files.example`.
    pub origin: String,
    pub created_at: String,
    #[serde(default)]
    pub last_used_at: Option<String>,
}

/// Before a passkey is added: who is asking? It takes the password, or a
/// signature for [`SignFor::Add`], which stands for the second factor as well.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PasskeyStart {
    #[serde(default)]
    pub password: String,
    /// Of the second factor, if that is on.
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub signed: Option<PasskeyAssertion>,
}

/// What the browser made. The binary parts are base64url without padding, here
/// and in [`PasskeyAssertion`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewPasskey {
    pub name: String,
    pub client_data: String,
    pub attestation: String,
}

/// What a passkey has signed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PasskeyAssertion {
    pub id: String,
    pub client_data: String,
    pub authenticator_data: String,
    pub signature: String,
    pub user_handle: String,
}

/// What the user agrees to with a passkey, although signed in already.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "for", rename_all = "lowercase")]
pub enum SignFor {
    /// A one-time code for the account `user`.
    Code { user: i64 },
    /// Another passkey of one's own.
    Add,
    /// That administrators sign in only with a passkey from now on.
    TurnOn,
    /// That signing in with the password takes a code as well from now on.
    TwoFa,
    /// Nothing but that it is still the same person ([`CONFIRM`]).
    Session,
}

/// A new one-time code.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasskeyCode {
    pub code: String,
}

/// Whether system administrators sign in only with a passkey (§6.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdminPolicy {
    /// Installations from before there was this.
    #[default]
    Off,
    /// A new installation: as `Off`, but the page asks for the passkey first,
    /// and the first one turns it on.
    New,
    /// In force.
    On,
}

/// The system administrators, for the page where they give each other codes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminPasskeys {
    pub state: AdminPolicy,
    pub admins: Vec<AdminPasskey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminPasskey {
    pub id: i64,
    pub username: String,
    pub passkeys: Vec<PasskeyInfo>,
}

/// What a one-time code is good for, asked before it is used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PasskeyCodeStart {
    pub username: String,
    /// The passkeys there are stay; otherwise the new one replaces them all.
    pub adds: bool,
    /// For `navigator.credentials.create()`.
    pub options: serde_json::Value,
}

/// A one-time code, and the passkey made with it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PasskeyCodeUse {
    pub code: String,
    #[serde(flatten)]
    pub new: NewPasskey,
}

/// Is `host` (without a port) a name of the browser's own computer? That is
/// `localhost` and every name below it, also with the dot that ends a full
/// name: browsers look none of them up, so nobody on the network can answer
/// there, and take http for as safe as https (Secure Contexts, "potentially
/// trustworthy origin").
pub fn is_local_name(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    let last = name.rsplit('.').next().unwrap_or_default();
    last.eq_ignore_ascii_case("localhost")
}

/// The name that passkeys made at `origin` belong to (the relying party id).
/// `None` where browsers allow none: with http, except on this very computer,
/// and with an IP address instead of a name.
pub fn passkey_domain(origin: &str) -> Option<&str> {
    let (scheme, address) = origin.split_once("://")?;
    let host = match address.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => address,
    };
    let secure = scheme == "https" || (scheme == "http" && is_local_name(host));
    // One in brackets is IPv6.
    let ip = host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok();
    (secure && !ip && !host.is_empty()).then_some(host)
}

/// Is `origin` where a site is really used, so that the first passkey of an
/// administrator there brings [`AdminPolicy::On`]? One made on the server's own
/// computer (`localhost` or a name below it, also with https) works nowhere
/// else.
pub fn is_site_address(origin: &str) -> bool {
    origin.starts_with("https://")
        && passkey_domain(origin).is_some_and(|name| !is_local_name(name))
}

// ── administration (§6.3, §7.5, §8.8) ────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    #[serde(default)]
    pub email: String,
    pub password: String,
}

/// Admin update of an account; omitted fields are left unchanged. Both a
/// deactivation and a password reset end the user's existing sessions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateUserRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Remove the user's second factor (lost phone and backup codes).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset_2fa: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NameRequest {
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemberRequest {
    pub user_id: i64,
}

/// Grant (or deny) request. For a folder/file target either pass the
/// `files` row id as `resource_id`, or `storage_id` + `path` — the row is then
/// materialized in the same transaction (§5.9).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrantRequest {
    pub principal_type: perm::PrincipalType,
    pub principal_id: i64,
    pub resource_type: perm::ResourceType,
    #[serde(default)]
    pub resource_id: Option<i64>,
    #[serde(default)]
    pub storage_id: Option<i64>,
    #[serde(default)]
    pub path: Option<String>,
    pub grant: perm::PermSet,
    #[serde(default)]
    pub is_deny: bool,
}

/// A permission row with human-readable principal and resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionView {
    #[serde(flatten)]
    pub permission: perm::Permission,
    pub principal_name: String,
    /// "系統", the storage name, or "storage:path".
    pub resource_label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EffectiveResponse {
    pub effective: perm::PermSet,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: i64,
    pub user_id: Option<i64>,
    pub action: String,
    pub resource_type: Option<String>,
    pub resource_id: Option<i64>,
    pub detail: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodeRequest {
    pub code: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProvidersResponse {
    pub providers: Vec<String>,
    /// Administrators can sign in only with a passkey (§6.5).
    #[serde(default)]
    pub admin_passkey: bool,
}

// ── storages / files ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Storage {
    pub id: i64,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub root_path: String,
    pub created_at: String,
    /// How this storage is scanned (§3.1).
    #[serde(default)]
    pub scan: ScanSettings,
    /// When the last full scan completed (RFC 3339), if ever.
    #[serde(default)]
    pub last_scan_at: Option<String>,
    /// For type `smb`; only system administrators get it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smb: Option<SmbSettings>,
}

/// A folder in a share of a NAS, and the account that may read it. Its password
/// is only ever sent to the server ([`StorageInput::password`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SmbSettings {
    /// Name or address.
    pub host: String,
    pub port: u16,
    pub share: String,
    /// In the share; empty for all of it.
    #[serde(default)]
    pub folder: String,
    pub username: String,
    #[serde(default)]
    pub domain: String,
}

/// Per-storage scan settings (§3.1).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScanSettings {
    /// Skip every name starting with `.`.
    #[serde(default)]
    pub skip_hidden: bool,
    /// Exact entry names to skip, with everything inside them.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Maximum folder depth below the root (`None` = unlimited).
    #[serde(default)]
    pub max_depth: Option<u32>,
    /// Rescan automatically every N hours (`None` = only on demand).
    #[serde(default)]
    pub rescan_hours: Option<u32>,
}

impl Default for ScanSettings {
    /// System / tool clutter that is never worth indexing.
    fn default() -> Self {
        ScanSettings {
            skip_hidden: false,
            exclude: [
                ".git",
                "node_modules",
                "@eaDir",
                "$RECYCLE.BIN",
                "System Volume Information",
                ".DS_Store",
                "Thumbs.db",
                "desktop.ini",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            max_depth: None,
            rescan_hours: None,
        }
    }
}

/// Create or update a storage; omitted fields keep their value on update.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<ScanSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smb: Option<SmbSettings>,
    /// Of the NAS account in `smb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

/// Starts a scan; `path` limits it to one folder (and below).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// What deleting a storage would discard.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageImpact {
    /// Remembered rows (scanned, tagged, …).
    pub files: i64,
    /// Items with at least one tag.
    pub tagged: i64,
    /// Permission rules on the storage or its items.
    pub permissions: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanStatus {
    pub state: String,
    pub processed: i64,
    #[serde(default)]
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Folder being scanned (`""` = the whole storage).
    #[serde(default)]
    pub path: String,
    /// Places that could not be read; what was known about them is kept.
    #[serde(default)]
    pub unread: usize,
}

/// A compact tag shown next to a listed item or search hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagChip {
    pub field_type_id: i64,
    pub field_type_name: String,
    pub value_id: i64,
    pub value: String,
    /// Root → node labels of the value in its field's tree (§5.6).
    #[serde(default)]
    pub breadcrumb: Vec<String>,
    /// True when the tag comes from an ancestor folder (§4.2).
    #[serde(default)]
    pub inherited: bool,
}

/// One live directory entry, LEFT-JOINed with its `files` row if any (§5.9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: Option<i64>,
    pub modified_at_fs: Option<String>,
    pub id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_path: Option<String>,
    /// Effective tags (direct + inherited), resolved in one batch per listing.
    #[serde(default)]
    pub tags: Vec<TagChip>,
    /// May the caller tag it? Can differ from the folder it is listed in.
    #[serde(default)]
    pub can_tag: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileListing {
    pub path: String,
    pub entries: Vec<FileEntry>,
    /// What the caller may do in this folder, so the UI can offer just that.
    #[serde(default)]
    pub can: perm::PermSet,
}

/// A remembered `files` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileRow {
    pub id: i64,
    pub storage_id: i64,
    pub path: String,
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_path: Option<String>,
    pub path_status: String,
    pub size_bytes: Option<i64>,
    pub modified_at_fs: Option<String>,
    pub created_at_fs: Option<String>,
}

/// A field value resolved for a file: applied directly or inherited from the
/// nearest tagged ancestor (§4.2). Multi-value fields yield one entry per value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveField {
    pub field_type_id: i64,
    pub field_type_name: String,
    pub value_id: i64,
    pub value: String,
    pub source_path: String,
    pub inherited: bool,
    pub breadcrumb: Vec<String>,
}

impl EffectiveField {
    pub fn chip(&self) -> TagChip {
        self.clone().into()
    }
}

impl From<EffectiveField> for TagChip {
    fn from(f: EffectiveField) -> TagChip {
        TagChip {
            field_type_id: f.field_type_id,
            field_type_name: f.field_type_name,
            value_id: f.value_id,
            value: f.value,
            breadcrumb: f.breadcrumb,
            inherited: f.inherited,
        }
    }
}

// ── missing items (§5.8) ─────────────────────────────────────────────────────

/// A remembered row whose file was not found by the last scan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissingItem {
    pub file: FileRow,
    /// Tags applied directly to it (what would be lost).
    pub tags: Vec<TagChip>,
    /// Permission rules attached to it.
    pub permissions: i64,
    /// It carries nothing itself, but something missing below it does.
    #[serde(default)]
    pub only_below: bool,
    /// An existing item with the same name and size, or a folder with the same
    /// contents or name — likely where it was moved or renamed to.
    pub candidate: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MissingList {
    pub total: i64,
    /// May the caller relink and forget items at all?
    #[serde(default)]
    pub can_manage: bool,
    pub items: Vec<MissingItem>,
}

/// Forget missing rows: the given ids, or every missing row that carries no
/// tag, cover or permission.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ForgetRequest {
    #[serde(default)]
    pub ids: Vec<i64>,
    #[serde(default)]
    pub all_unused: bool,
    /// With each folder of `ids` also what is missing below it, as far as the
    /// caller may see it and could forget it.
    #[serde(default)]
    pub below: bool,
    /// Only count what would go.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct CountResponse {
    pub count: i64,
}

/// Move a remembered item's tags, cover and permissions to its new path.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelinkRequest {
    pub path: String,
}

/// Set (`image` = a file path) or clear (`None`) a folder's cover image.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoverRequest {
    pub folder: String,
    #[serde(default)]
    pub image: Option<String>,
}

// ── tag vocabulary (§5) ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldType {
    pub id: i64,
    pub name: String,
    pub allow_multi: bool,
    /// What belongs in this field — guides consistent tagging (§5.10).
    #[serde(default)]
    pub description: String,
}

/// Create/update payload. On update every field is optional (partial update),
/// so renaming never silently flips `allow_multi`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FieldTypeInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_multi: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldValue {
    pub id: i64,
    pub field_type_id: i64,
    pub parent_id: Option<i64>,
    pub value: String,
    /// Materialized path, e.g. `/1/3/5/` (§5.4).
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateValueRequest {
    pub field_type_id: i64,
    pub parent_id: Option<i64>,
    pub value: String,
}

/// Rename and/or move a value. `parent_id` is honoured only when `reparent`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateValueRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub reparent: bool,
    #[serde(default)]
    pub parent_id: Option<i64>,
}

/// A value found by text search, with enough context to display it
/// unambiguously ("作品 › 手機遊戲 / 明日方舟").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueHit {
    #[serde(flatten)]
    pub value: FieldValue,
    pub field_type_name: String,
    pub breadcrumb: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
}

/// A whole field-value tree with usage counts, for management and browsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeNode {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub value: String,
    pub aliases: Vec<String>,
    /// Items tagged with exactly this value. Like `subtree` it counts items
    /// the caller may not read, so only system `manage` gets the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<i64>,
    /// Items tagged with this value or any descendant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtree: Option<i64>,
    pub children: Vec<TreeNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alias {
    pub id: i64,
    pub alias: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AliasRequest {
    pub alias: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MergeRequest {
    pub target_id: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DryRun {
    pub values: i64,
    pub files: i64,
    /// Rules that set one of the values, and go with it.
    #[serde(default)]
    pub rules: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub direct: i64,
    pub subtree: i64,
}

// ── tag application (§5.9, §5.11) ────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FieldRef {
    pub field_type_id: i64,
    pub field_value_id: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApplyRequest {
    pub field_type_id: i64,
    pub field_value_id: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TagByPathRequest {
    pub path: String,
    pub field_type_id: i64,
    pub field_value_id: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TagByPathResponse {
    pub file_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTarget {
    pub storage_id: i64,
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchTagRequest {
    pub targets: Vec<BatchTarget>,
    #[serde(default)]
    pub apply: Vec<FieldRef>,
    /// Field type ids to clear entirely.
    #[serde(default)]
    pub remove: Vec<i64>,
    /// Individual values to remove (multi-value fields).
    #[serde(default)]
    pub remove_values: Vec<FieldRef>,
}

/// Items of one folder to be downloaded as one ZIP archive (§9.10).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZipRequest {
    pub paths: Vec<String>,
    /// The user's time zone, in minutes east of UTC: ZIP keeps local times.
    #[serde(default)]
    pub utc_offset: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZipReady {
    /// Where the archive is, for one download, begun within a minute.
    pub url: String,
}

// ── automatic tagging rules (§5.13) ──────────────────────────────────────────

/// What a rule looks for in an item's name, regardless of case.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameTest {
    #[default]
    Contains,
    StartsWith,
    EndsWith,
    /// One of several extensions, separated by commas.
    Extension,
}

impl NameTest {
    pub const ALL: [NameTest; 4] = [
        NameTest::Contains,
        NameTest::StartsWith,
        NameTest::EndsWith,
        NameTest::Extension,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            NameTest::Contains => "contains",
            NameTest::StartsWith => "starts_with",
            NameTest::EndsWith => "ends_with",
            NameTest::Extension => "extension",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }
}

/// Items with such a name get this value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagRuleInput {
    /// `None` = every storage.
    #[serde(default)]
    pub storage_id: Option<i64>,
    /// Only what is below this folder (`""` = anywhere).
    #[serde(default)]
    pub folder: String,
    pub files: bool,
    pub folders: bool,
    pub test: NameTest,
    pub text: String,
    pub field_value_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagRule {
    pub id: i64,
    #[serde(flatten)]
    pub rule: TagRuleInput,
    pub storage_name: Option<String>,
    pub value: ValueHit,
    /// Is there still somebody behind it who may tag there? Otherwise it does
    /// nothing.
    pub works: bool,
}

/// What a rule would find among the items known so far.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulePreview {
    pub count: i64,
    /// Of these, how many would get the value: the others have it, or another
    /// one that stays.
    pub new: i64,
    pub first: Vec<RuleMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleMatch {
    pub storage: String,
    pub path: String,
}

// ── search (§5.3, §5.7, §8.7) ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFilter {
    pub field_type_id: i64,
    pub field_value_id: i64,
    /// Exact node only (no descendants).
    #[serde(default)]
    pub strict: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResult {
    pub id: i64,
    pub storage_id: i64,
    pub path: String,
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_path: Option<String>,
    /// Tags applied directly to this item (§5.7).
    #[serde(default)]
    pub tags: Vec<TagChip>,
    /// Set in "include inherited" mode: the tagged ancestor this hit came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// The last scan did not find it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub results: Vec<SearchResult>,
    pub next_cursor: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetValue {
    pub value_id: i64,
    pub value: String,
    pub breadcrumb: Vec<String>,
    pub count: i64,
}

/// Value counts of one field among the items matching the current filters —
/// the drill-down panel of the search page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facet {
    pub field_type_id: i64,
    pub field_type_name: String,
    pub values: Vec<FacetValue>,
    /// How many further values were left out.
    #[serde(default)]
    pub more: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facets {
    pub fields: Vec<Facet>,
    /// Set if more items match than are looked at: only the first so many
    /// were counted.
    pub only_first: Option<usize>,
}

/// Parameters shared by `/api/search` and `/api/search/facets`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchQuery {
    pub storage_id: Option<i64>,
    /// Words that must all be in the name of the file or folder.
    pub name: String,
    pub filters: Vec<SearchFilter>,
    pub inherit: bool,
    pub limit: Option<i64>,
    pub cursor: Option<i64>,
}

impl SearchQuery {
    /// The most characters of a name to look for.
    pub const MAX_NAME: usize = 100;

    /// Without any condition there is nothing to search for.
    pub fn is_empty(&self) -> bool {
        self.filters.is_empty() && self.name.is_empty()
    }

    /// Encodes as `filters[i][field_type_id]=…` query pairs (§8.7).
    pub fn to_pairs(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(s) = self.storage_id {
            out.push(("storage_id".into(), s.to_string()));
        }
        if !self.name.is_empty() {
            out.push(("name".into(), self.name.clone()));
        }
        if let Some(l) = self.limit {
            out.push(("limit".into(), l.to_string()));
        }
        if let Some(c) = self.cursor {
            out.push(("cursor".into(), c.to_string()));
        }
        if self.inherit {
            out.push(("inherit".into(), "1".into()));
        }
        for (i, f) in self.filters.iter().enumerate() {
            out.push((
                format!("filters[{i}][field_type_id]"),
                f.field_type_id.to_string(),
            ));
            out.push((
                format!("filters[{i}][field_value_id]"),
                f.field_value_id.to_string(),
            ));
            if f.strict {
                out.push((format!("filters[{i}][strict]"), "1".into()));
            }
        }
        out
    }

    /// Inverse of [`to_pairs`](Self::to_pairs); unknown keys and repeated
    /// filters are ignored, and filters stop at the first gap.
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        use std::collections::HashMap;
        let map: HashMap<&str, &str> = pairs.into_iter().collect();
        let num = |k: &str| {
            map.get(k)
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|n| *n >= 0)
        };
        let mut q = SearchQuery {
            storage_id: num("storage_id"),
            name: map.get("name").map_or("", |n| n.trim()).to_string(),
            limit: num("limit"),
            cursor: num("cursor"),
            inherit: matches!(map.get("inherit"), Some(&"1") | Some(&"true")),
            filters: Vec::new(),
        };
        for i in 0.. {
            let ft = num(&format!("filters[{i}][field_type_id]"));
            let fv = num(&format!("filters[{i}][field_value_id]"));
            let (Some(ft), Some(fv)) = (ft, fv) else {
                break;
            };
            let strict = matches!(
                map.get(format!("filters[{i}][strict]").as_str()),
                Some(&"1") | Some(&"true")
            );
            let filter = SearchFilter {
                field_type_id: ft,
                field_value_id: fv,
                strict,
            };
            if !q.filters.contains(&filter) {
                q.filters.push(filter);
            }
        }
        q
    }
}

// ── preview (§9) ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PreviewInfo {
    pub kind: String,
    pub mime: String,
    pub size: i64,
    pub streamable: bool,
    #[serde(default)]
    pub archive_supported: bool,
    /// For videos: may the caller have the server convert this one?
    #[serde(default)]
    pub transcode: Transcode,
}

/// Can the server convert a video that the browser cannot play (§9.9)?
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transcode {
    /// It has no (working) GPU or ffmpeg.
    #[default]
    Unavailable,
    /// It can, but only from a storage on its own disks.
    Remote,
    /// It can, but the caller lacks the right.
    Denied,
    Allowed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchiveEntry {
    pub name: String,
    pub size: u64,
    pub compressed: u64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveListing {
    pub entries: Vec<ArchiveEntry>,
    /// How many there are in the archive; the list may end before that.
    #[serde(default)]
    pub total: usize,
}

// ── database ─────────────────────────────────────────────────────────────────

/// Where a site keeps what it remembers.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum DatabaseChoice {
    /// A file in the data folder.
    Sqlite,
    Postgres(PostgresServer),
}

/// How to reach a PostgreSQL database.
#[derive(Clone, Serialize, Deserialize)]
pub struct PostgresServer {
    pub host: String,
    pub port: u16,
    pub database: String,
    /// The account this site uses.
    pub user: String,
    /// Left empty if `admin` is given.
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub tls: TlsChoice,
    /// With [`TlsChoice::Ca`]: the authority's certificate, in PEM.
    #[serde(default)]
    pub ca: String,
    /// Have the database and the account made, with this one. It is not kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin: Option<LoginRequest>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsChoice {
    Off,
    /// The server has a certificate from a public authority …
    #[default]
    Public,
    /// … or from one's own.
    Ca,
}

/// What was found at a [`DatabaseChoice`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseCheck {
    /// PostgreSQL's version.
    pub version: Option<String>,
    /// More than 0: a site is in there already.
    pub users: i64,
}

/// Error message of a server that has not been set up yet.
pub const SETUP_REQUIRED: &str = "this server has not been set up yet";

/// Error message for changes while everything is moved to another database.
pub const MOVING: &str = "nothing can be changed while the database is being moved";

/// Error message for files on a disk that hangs.
pub const NOT_ANSWERING: &str = "the storage does not answer";

/// Error message for what an administrator has to confirm first.
pub const CONFIRM: &str = "confirm with your passkey";

/// Error message for a change that a page at the http address of an https
/// site asks for. Such a page has no session either: the cookies stay with
/// https.
pub const HTTPS_ONLY: &str = "open this site with https://";

#[derive(Clone, Serialize, Deserialize)]
pub struct SetupRequest {
    /// From the server's log: only its operator can set it up.
    pub code: String,
    pub database: DatabaseChoice,
    /// The first account; not needed if the database has some.
    #[serde(default)]
    pub admin: Option<CreateUserRequest>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct MoveRequest {
    /// The caller's own, once more. Not looked at where administrators need a
    /// passkey (§6.5), which they have proven just now.
    #[serde(default)]
    pub password: String,
    pub database: DatabaseChoice,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseStatus {
    pub postgres: bool,
    /// Which one, in words: `user@host:5432/database`, or the file's name.
    pub place: String,
    pub encrypted: bool,
    /// Set with an environment variable, so it cannot be changed here.
    pub fixed: bool,
    pub moving: Option<MoveStatus>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveStatus {
    pub running: bool,
    /// Rows.
    pub done: i64,
    pub total: i64,
    pub error: Option<String>,
}

// ── misc ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct IdResponse {
    pub id: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_query_round_trip() {
        let q = SearchQuery {
            storage_id: Some(2),
            name: "50%_ 舟".into(),
            filters: vec![
                SearchFilter {
                    field_type_id: 1,
                    field_value_id: 5,
                    strict: false,
                },
                SearchFilter {
                    field_type_id: 3,
                    field_value_id: 9,
                    strict: true,
                },
            ],
            inherit: true,
            limit: Some(30),
            cursor: None,
        };
        let pairs = q.to_pairs();
        let back = SearchQuery::from_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        assert_eq!(back, q);
        let twice = SearchQuery {
            filters: [&q.filters[..], &q.filters[..]].concat(),
            ..q.clone()
        };
        let pairs = twice.to_pairs();
        let back = SearchQuery::from_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        assert_eq!(back, q);
    }

    #[test]
    fn storage_kind_serializes_as_type() {
        let s = Storage {
            id: 1,
            name: "n".into(),
            kind: "local".into(),
            root_path: "/r".into(),
            created_at: "t".into(),
            scan: ScanSettings::default(),
            last_scan_at: None,
            smb: None,
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "local");
        // Older payloads without scan settings still parse, with defaults.
        let old: Storage = serde_json::from_str(
            r#"{"id":1,"name":"n","type":"local","root_path":"/r","created_at":"t"}"#,
        )
        .unwrap();
        assert!(old.scan.exclude.contains(&".git".to_string()));
    }

    #[test]
    fn value_hit_is_flat() {
        let h = ValueHit {
            value: FieldValue {
                id: 1,
                field_type_id: 2,
                parent_id: None,
                value: "x".into(),
                path: "/1/".into(),
            },
            field_type_name: "t".into(),
            breadcrumb: vec!["x".into()],
            aliases: vec![],
        };
        let v = serde_json::to_value(&h).unwrap();
        assert_eq!(v["id"], 1);
        assert_eq!(v["field_type_name"], "t");
    }

    #[test]
    fn where_passkeys_work() {
        for (origin, want) in [
            ("https://files.example", Some("files.example")),
            ("https://files.example:8443", Some("files.example")),
            ("https://nas", Some("nas")),
            ("http://localhost:8080", Some("localhost")),
            ("https://localhost", Some("localhost")),
            ("http://files.localhost:8080", Some("files.localhost")),
            ("http://localhost.:8080", Some("localhost.")),
            ("http://files.example", None),
            ("http://localhost.example", None),
            ("http://notlocalhost", None),
            ("http://127.0.0.1:8080", None),
            ("https://192.168.1.5", None),
            ("https://192.168.1.5:8443", None),
            ("https://[::1]:8443", None),
            ("https://[2001:db8::1]", None),
            ("https://", None),
            ("null", None),
        ] {
            assert_eq!(passkey_domain(origin), want, "{origin}");
        }
    }

    #[test]
    fn this_very_computer() {
        for name in [
            "localhost",
            "LocalHost",
            "localhost.",
            "files.localhost",
            "a.b.localhost.",
        ] {
            assert!(is_local_name(name), "{name}");
        }
        for name in [
            "",
            ".",
            "localhost..",
            "notlocalhost",
            "localhost.example",
            "localhost.example.",
            "files.example",
        ] {
            assert!(!is_local_name(name), "{name}");
        }
        // A passkey made there works nowhere else.
        for origin in ["https://files.example", "https://nas:8443"] {
            assert!(is_site_address(origin), "{origin}");
        }
        for origin in [
            "https://localhost",
            "https://localhost.:8443",
            "https://files.localhost",
            "http://localhost:8080",
            "http://files.example",
            "https://192.168.1.5",
        ] {
            assert!(!is_site_address(origin), "{origin}");
        }
    }
}

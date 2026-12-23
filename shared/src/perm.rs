//! Permission vocabulary (§6.3), shared by the server and the admin UI.

use serde::{Deserialize, Serialize};

/// A permission verb (§6.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Read,
    WriteMeta,
    WriteFile,
    /// Have the server convert videos the browser cannot play (§9.9).
    Transcode,
    Manage,
    Admin,
}

impl Action {
    pub const ALL: [Action; 6] = [
        Action::Read,
        Action::WriteMeta,
        Action::WriteFile,
        Action::Transcode,
        Action::Manage,
        Action::Admin,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceType {
    System,
    Storage,
    File,
}

impl ResourceType {
    pub fn as_str(self) -> &'static str {
        match self {
            ResourceType::System => "system",
            ResourceType::Storage => "storage",
            ResourceType::File => "file",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "system" => Some(Self::System),
            "storage" => Some(Self::Storage),
            "file" => Some(Self::File),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalType {
    User,
    Group,
}

impl PrincipalType {
    pub fn as_str(self) -> &'static str {
        match self {
            PrincipalType::User => "user",
            PrincipalType::Group => "group",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Self::User),
            "group" => Some(Self::Group),
            _ => None,
        }
    }
}

/// The actions granted (or denied) by one permission row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermSet {
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub write_meta: bool,
    #[serde(default)]
    pub write_file: bool,
    #[serde(default)]
    pub transcode: bool,
    #[serde(default)]
    pub manage: bool,
    #[serde(default)]
    pub admin: bool,
}

impl PermSet {
    pub fn has(&self, a: Action) -> bool {
        match a {
            Action::Read => self.read,
            Action::WriteMeta => self.write_meta,
            Action::WriteFile => self.write_file,
            Action::Transcode => self.transcode,
            Action::Manage => self.manage,
            Action::Admin => self.admin,
        }
    }

    /// Whether `self` grants every action `other` grants (anti-escalation).
    pub fn covers(&self, other: &PermSet) -> bool {
        Action::ALL.iter().all(|a| !other.has(*a) || self.has(*a))
    }

    /// What both allow.
    pub fn and(&self, other: &PermSet) -> PermSet {
        PermSet {
            read: self.read && other.read,
            write_meta: self.write_meta && other.write_meta,
            write_file: self.write_file && other.write_file,
            transcode: self.transcode && other.transcode,
            manage: self.manage && other.manage,
            admin: self.admin && other.admin,
        }
    }

    pub fn any(&self) -> bool {
        Action::ALL.iter().any(|a| self.has(*a))
    }
}

/// One row of the `permissions` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permission {
    #[serde(default)]
    pub id: i64,
    pub principal_type: PrincipalType,
    pub principal_id: i64,
    pub resource_type: ResourceType,
    #[serde(default)]
    pub resource_id: Option<i64>,
    pub grant: PermSet,
    #[serde(default)]
    pub is_deny: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: i64,
    pub name: String,
}

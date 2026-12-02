//! 调用方身份与授权名单（docs/03-service.md §4 第 4 条）

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::fsutil;

/// Linux 为 uid，Windows 为 SID 字符串；会用作目录名，所以只接受严格的格式
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct UserId(String);

impl UserId {
    #[cfg(unix)]
    pub fn parse(s: &str) -> Option<Self> {
        let uid: u32 = s.parse().ok()?;
        (uid.to_string() == s).then(|| Self(s.to_owned()))
    }

    /// `S-1-5-21-…`：`S-1-` 之后是用 `-` 分隔的数字
    #[cfg(windows)]
    pub fn parse(s: &str) -> Option<Self> {
        let rest = s.strip_prefix("S-1-")?;
        let valid = s.len() <= 184
            && rest
                .split('-')
                .all(|part| !part.is_empty() && part.len() <= 10 && part.bytes().all(|b| b.is_ascii_digit()));
        valid.then(|| Self(s.to_owned()))
    }

    #[cfg(unix)]
    pub fn from_uid(uid: u32) -> Self {
        Self(uid.to_string())
    }

    #[cfg(unix)]
    pub fn uid(&self) -> u32 {
        self.0.parse().expect("validated by parse")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for UserId {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        Self::parse(&s).ok_or_else(|| format!("invalid user id {s:?}"))
    }
}

impl From<UserId> for String {
    fn from(id: UserId) -> Self {
        id.0
    }
}

impl std::fmt::Display for UserId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 只有 `install` / `allow-user` / `deny-user`（需要提权）会修改
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedUsers {
    pub users: Vec<UserId>,
}

impl AllowedUsers {
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let data = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        fsutil::write_atomic(path, &data, 0o600)
    }

    pub fn contains(&self, user: &UserId) -> bool {
        self.users.contains(user)
    }

    /// 返回是否有变化
    pub fn allow(&mut self, user: UserId) -> bool {
        if self.contains(&user) {
            return false;
        }
        self.users.push(user);
        self.users.sort();
        true
    }

    pub fn deny(&mut self, user: &UserId) -> bool {
        let before = self.users.len();
        self.users.retain(|u| u != user);
        before != self.users.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn parses_uids() {
        assert_eq!(UserId::parse("1000").map(|u| u.uid()), Some(1000));
        assert_eq!(UserId::parse("0").map(|u| u.uid()), Some(0));
        for bad in ["", "-1", "01", "+1", "1000 ", "../1", "4294967296", "S-1-5-18"] {
            assert_eq!(UserId::parse(bad), None, "{bad:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn parses_sids() {
        assert!(UserId::parse("S-1-5-21-1004336348-1177238915-682003330-1001").is_some());
        assert!(UserId::parse("S-1-5-18").is_some());
        for bad in ["", "S-1-", "S-1-5-", "S-1-5--1", "S-1-5-x", "s-1-5-18", "S-1-5-18\\..", "1000"] {
            assert_eq!(UserId::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn edits_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("allowed-users.json");
        let mut users = AllowedUsers::load(&path).unwrap();
        assert!(users.users.is_empty());
        let (a, b) = if cfg!(windows) { ("S-1-5-21-1-2-3-1001", "S-1-5-21-1-2-3-1000") } else { ("1001", "1000") };
        let (a, b) = (UserId::parse(a).unwrap(), UserId::parse(b).unwrap());
        assert!(users.allow(a.clone()));
        assert!(!users.allow(a.clone()));
        assert!(users.allow(b.clone()));
        users.save(&path).unwrap();
        let loaded = AllowedUsers::load(&path).unwrap();
        assert_eq!(loaded.users, [b.clone(), a.clone()]);
        let mut loaded = loaded;
        assert!(loaded.deny(&a));
        assert!(!loaded.deny(&a));
        assert!(loaded.contains(&b) && !loaded.contains(&a));

        std::fs::write(&path, r#"{"users": ["../etc"]}"#).unwrap();
        assert!(AllowedUsers::load(&path).is_err());
    }
}

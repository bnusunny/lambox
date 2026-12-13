//! Resolving the user and group an exec runs as, from the guest's own `/etc/passwd` and
//! `/etc/group`. A user with no passwd row is refused rather than run as root (protocol
//! draft, section 6). Numeric ids are accepted only when a row has them.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

fn rows(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| l.split(':').collect::<Vec<_>>())
}

/// Find `who` (a name or a numeric uid) in passwd-format `text`.
pub fn find_user(text: &str, who: &str) -> Option<Account> {
    rows(text).find_map(|f| {
        if f.len() < 7 {
            return None;
        }
        let uid: u32 = f[2].parse().ok()?;
        let gid: u32 = f[3].parse().ok()?;
        (f[0] == who || who.parse::<u32>().ok() == Some(uid)).then(|| Account {
            name: f[0].to_string(),
            uid,
            gid,
            home: f[5].to_string(),
        })
    })
}

/// Find `which` (a name or a numeric gid) in group-format `text`.
pub fn find_group(text: &str, which: &str) -> Option<u32> {
    rows(text).find_map(|f| {
        if f.len() < 3 {
            return None;
        }
        let gid: u32 = f[2].parse().ok()?;
        (f[0] == which || which.parse::<u32>().ok() == Some(gid)).then_some(gid)
    })
}

pub fn lookup_user(who: &str) -> Result<Account, String> {
    let text = std::fs::read_to_string("/etc/passwd")
        .map_err(|e| format!("cannot read /etc/passwd: {e}"))?;
    find_user(&text, who).ok_or_else(|| format!("no user {who:?} in /etc/passwd"))
}

pub fn lookup_group(which: &str) -> Result<u32, String> {
    let text = std::fs::read_to_string("/etc/group")
        .map_err(|e| format!("cannot read /etc/group: {e}"))?;
    find_group(&text, which).ok_or_else(|| format!("no group {which:?} in /etc/group"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n# comment\napp:x:1000:1001::/home/app:/bin/sh\nbroken:x:notanumber:1::/:/bin/sh\n";
    const GROUP: &str = "root:x:0:\nstaff:x:50:app\n";

    #[test]
    fn users_are_found_by_name_or_uid() {
        let app = find_user(PASSWD, "app").unwrap();
        assert_eq!(
            (app.uid, app.gid, app.home.as_str()),
            (1000, 1001, "/home/app")
        );
        assert_eq!(find_user(PASSWD, "1000").unwrap().name, "app");
        assert_eq!(find_user(PASSWD, "0").unwrap().name, "root");
    }

    #[test]
    fn unknown_and_malformed_rows_are_not_found() {
        assert!(find_user(PASSWD, "nobody").is_none());
        assert!(find_user(PASSWD, "4242").is_none());
        assert!(find_user(PASSWD, "broken").is_none());
    }

    #[test]
    fn groups_are_found_by_name_or_gid() {
        assert_eq!(find_group(GROUP, "staff"), Some(50));
        assert_eq!(find_group(GROUP, "0"), Some(0));
        assert_eq!(find_group(GROUP, "wheel"), None);
    }

    #[test]
    fn short_and_non_numeric_rows_are_skipped() {
        assert!(find_user("a:x:1:1:only:five", "a").is_none());
        assert!(find_group("g:x", "g").is_none());
        assert!(find_group("g:x:abc:", "g").is_none());
    }

    #[test]
    fn the_guests_own_files_name_root() {
        assert_eq!(lookup_user("root").unwrap().uid, 0);
        assert_eq!(lookup_user("0").unwrap().name, "root");
        assert!(
            lookup_user("no-such-user-x")
                .unwrap_err()
                .contains("no user")
        );
        assert_eq!(lookup_group("root"), Ok(0));
        assert!(
            lookup_group("no-such-group-x")
                .unwrap_err()
                .contains("no group")
        );
    }
}

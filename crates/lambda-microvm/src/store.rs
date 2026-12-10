//! Where a VM's daemon token is kept between invocations: one JSON file per VM in a private
//! directory. The token is a credential for the VM's daemon, so the directory is `0700` and
//! each file `0600`, written to a temporary name and renamed, never printed or logged.
//!
//! The directory is `$LMV_STATE_DIR`, else `$XDG_STATE_HOME/lmv`, else `~/.local/state/lmv`.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub microvm_id: String,
    pub region: String,
    pub token: String,
    #[serde(default)]
    pub image: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Store {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The default location, from the environment.
    pub fn default_location() -> Result<Self> {
        if let Some(dir) = std::env::var_os("LMV_STATE_DIR").filter(|v| !v.is_empty()) {
            return Ok(Self::at(dir));
        }
        if let Some(state) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            return Ok(Self::at(Path::new(&state).join("lmv")));
        }
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                Error::Invalid(
                    "HOME is not set; set LMV_STATE_DIR to say where to keep VM tokens".into(),
                )
            })?;
        Ok(Self::at(Path::new(&home).join(".local/state/lmv")))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            return Err(Error::Invalid(format!("{id:?} is not a MicroVM id")));
        }
        Ok(self.dir.join(format!("{id}.json")))
    }

    fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    pub fn save(&self, entry: &Entry) -> Result<()> {
        let target = self.path(&entry.microvm_id)?;
        self.ensure_dir()?;
        let temp = self
            .dir
            .join(format!(".{}.{}.tmp", entry.microvm_id, std::process::id()));
        let text = serde_json::to_vec_pretty(entry).map_err(|e| Error::Invalid(e.to_string()))?;
        let written = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(&text)?;
            file.sync_all()?;
            fs::rename(&temp, &target)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        Ok(written?)
    }

    pub fn load(&self, id: &str) -> Result<Entry> {
        let path = self.path(id)?;
        let text = fs::read(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::Invalid(format!(
                    "no token for {id} in {}: this machine did not start it with lmv or an SDK",
                    self.dir.display()
                ))
            } else {
                Error::Io(e)
            }
        })?;
        // Refuse a token file others can read: someone widened it, or it is not ours.
        let mode = fs::metadata(&path)?.permissions().mode() & 0o077;
        if mode != 0 {
            return Err(Error::Invalid(format!(
                "{} is readable by others; run chmod 600 on it",
                path.display()
            )));
        }
        serde_json::from_slice(&text)
            .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        match fs::remove_file(self.path(id)?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lmv-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn entry() -> Entry {
        Entry {
            microvm_id: "microvm-1234".into(),
            region: "us-west-2".into(),
            token: "t".into(),
            image: None,
        }
    }

    #[test]
    fn entries_round_trip_in_a_private_directory() {
        let dir = scratch("roundtrip");
        let store = Store::at(dir.join("state"));
        store.save(&entry()).unwrap();
        assert_eq!(store.load("microvm-1234").unwrap(), entry());
        let dir_mode = fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(store.dir().join("microvm-1234.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!((dir_mode, file_mode), (0o700, 0o600));
        store.remove("microvm-1234").unwrap();
        assert!(store.load("microvm-1234").is_err());
        store.remove("microvm-1234").unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_others_can_read_is_refused() {
        let dir = scratch("perm");
        let store = Store::at(&dir);
        store.save(&entry()).unwrap();
        fs::set_permissions(
            dir.join("microvm-1234.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(
            store
                .load("microvm-1234")
                .unwrap_err()
                .to_string()
                .contains("readable by others")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ids_cannot_name_other_files() {
        let store = Store::at(scratch("ids"));
        assert!(store.load("../etc/passwd").is_err());
        assert!(store.load("a/b").is_err());
        assert!(store.load("").is_err());
    }
}

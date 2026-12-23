//! A saved choice survives a force quit, a power cut and an update. A change
//! that could not be saved must never bring the earlier grant back, so a
//! failure invalidates the receipt in place before anything else is tried.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsentValue {
    #[default]
    Granted,
    Denied,
}

/// Complete choices only. Omitted fields are allowed in a patch, never in
/// a saved choice or an authoritative host preference.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consent {
    pub analytics: ConsentValue,
    pub identify: ConsentValue,
    pub diagnostics: ConsentValue,
}

/// A partial update: absent fields keep their value.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
pub struct ConsentPatch {
    pub analytics: Option<ConsentValue>,
    pub identify: Option<ConsentValue>,
    pub diagnostics: Option<ConsentValue>,
}

/// A missing status (including a 0.1.x receipt) cannot distinguish a saved
/// grant from a failed withdrawal. Ask again before allowing any category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Unconfirmed,
    Default,
    Saved,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    #[serde(flatten)]
    choice: Consent,
    status: Status,
}

impl Receipt {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        if path.with_extension("json.tmp").try_exists()? {
            return Err(io::Error::other("interrupted consent save"));
        }
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let receipt: Self = serde_json::from_slice(&bytes)?;
        if receipt.status == Status::Unconfirmed {
            return Err(io::Error::other("unconfirmed consent change"));
        }
        Ok(Some(receipt))
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        {
            crate::queue::remove_if_present(&tmp)?;
            let mut file = File::create_new(&tmp)?;
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        // Sync the directory entry as well as the data on platforms that
        // support opening a directory for fsync.
        #[cfg(unix)]
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    }

    /// A read-only folder or a full disk can still allow emptying the file
    /// that is already there. An empty receipt never authorizes collection.
    fn invalidate(path: &Path) -> io::Result<()> {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::Error::other("consent receipt is not a regular file"));
        }
        let file = OpenOptions::new().write(true).open(path)?;
        file.set_len(0)?;
        file.sync_all()
    }
}

impl Consent {
    /// Deny every category until the user grants it.
    pub fn denied() -> Self {
        Self {
            analytics: ConsentValue::Denied,
            identify: ConsentValue::Denied,
            diagnostics: ConsentValue::Denied,
        }
    }

    /// Read a saved receipt. A missing choice uses the default. An unconfirmed,
    /// incomplete or unreadable receipt never authorizes collection.
    pub fn load(path: &Path) -> Self {
        match Receipt::read(path) {
            Ok(Some(receipt)) => receipt.choice,
            Ok(None) => Self::default(),
            Err(_) => Self::denied(),
        }
    }

    /// Save a standalone choice. Use Fission::set_consent while the plugin
    /// is running so its queue and receipt stay in sync.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        Receipt {
            choice: *self,
            status: Status::Saved,
        }
        .write(path)
    }

    pub fn apply(&mut self, patch: ConsentPatch) {
        self.analytics = patch.analytics.unwrap_or(self.analytics);
        self.identify = patch.identify.unwrap_or(self.identify);
        self.diagnostics = patch.diagnostics.unwrap_or(self.diagnostics);
    }

    fn restrict(&mut self, limit: Self) {
        if limit.analytics == ConsentValue::Denied {
            self.analytics = ConsentValue::Denied;
        }
        if limit.identify == ConsentValue::Denied {
            self.identify = ConsentValue::Denied;
        }
        if limit.diagnostics == ConsentValue::Denied {
            self.diagnostics = ConsentValue::Denied;
        }
    }
}

/// Protected by the client's consent mutex, including queue cleanup and exit.
pub(crate) struct SessionConsent {
    pub choice: Consent,
    pub pending: bool,
    pub closed: bool,
    explicit: bool,
}

impl SessionConsent {
    pub fn open(dir: &Path, initial: Consent, limit: Option<Consent>) -> io::Result<Self> {
        let path = dir.join("consent.json");
        let (mut choice, explicit) = match Receipt::read(&path)? {
            Some(receipt) => (receipt.choice, receipt.status == Status::Saved),
            None => {
                // Existing data without its receipt is not a fresh install.
                for name in ["install.json", "session.json", crate::queue::QUEUE_FILE] {
                    if dir.join(name).try_exists()? {
                        return Err(io::Error::other("missing consent receipt"));
                    }
                }
                (initial, false)
            }
        };
        let original = choice;
        if !explicit {
            choice.restrict(initial);
        }
        if let Some(limit) = limit {
            choice.restrict(limit);
        }
        if choice != Consent::denied() {
            // Also proves that a later withdrawal can be saved.
            Self::receipt(choice, explicit).write(&path)?;
        } else if choice != original {
            choice.save(&path)?;
        }
        Ok(Self {
            choice,
            pending: false,
            closed: false,
            explicit,
        })
    }

    fn receipt(choice: Consent, explicit: bool) -> Receipt {
        let status = if explicit {
            Status::Saved
        } else {
            Status::Default
        };
        Receipt { choice, status }
    }

    fn record_failure(dir: &Path) {
        // If nothing on the medium can be written, only the app's own
        // preference in consent_override can carry the change to a restart.
        let _ = Receipt {
            choice: Consent::denied(),
            status: Status::Unconfirmed,
        }
        .write(&dir.join("consent.json"));
    }

    /// A requested change failed. Withdraw the earlier receipt first, because
    /// replacing it may fail for the same reason the change did.
    pub fn failed(dir: &Path) -> Self {
        let _ = Receipt::invalidate(&dir.join("consent.json"));
        Self::unconfirmed(dir)
    }

    pub fn unconfirmed(dir: &Path) -> Self {
        Self::record_failure(dir);
        Self {
            choice: Consent::denied(),
            pending: true,
            closed: false,
            explicit: false,
        }
    }

    pub fn save(&mut self, dir: &Path, choice: Consent, patch: ConsentPatch) -> io::Result<()> {
        // Updating an unrelated category must not turn a legacy default
        // grant into an explicit opt-in if the app later requires consent.
        let explicit = self.explicit
            || self.choice == Consent::denied()
            || choice == Consent::denied()
            || (patch.analytics.is_some()
                && patch.identify.is_some()
                && patch.diagnostics.is_some());
        Self::receipt(choice, explicit).write(&dir.join("consent.json"))?;
        self.explicit = explicit;
        self.choice = choice;
        self.pending = false;
        Ok(())
    }

    /// Stop collecting. Keep a retry visible if storage recovered before exit.
    pub fn finish(&mut self, dir: &Path) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.choice = Consent::denied();
        if self.pending {
            Self::record_failure(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_persists_and_defaults_to_granted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consent.json");
        assert_eq!(Consent::load(&path), Consent::default());

        let mut c = Consent::default();
        c.apply(serde_json::from_str(r#"{"analytics":"denied"}"#).unwrap());
        c.save(&path).unwrap();
        assert_eq!(Consent::load(&path), c);
    }

    #[test]
    fn reject_legacy_partial_malformed_and_interrupted_grants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consent.json");
        for value in [
            "not json",
            "{}",
            r#"{"analytics":"granted","identify":"granted","diagnostics":"granted"}"#,
            r#"{"analytics":"granted","status":"saved"}"#,
            r#"{"analytics":"granted","identify":"denied","diagnostics":"denied","status":"active"}"#,
        ] {
            fs::write(&path, value).unwrap();
            assert_eq!(Consent::load(&path), Consent::denied());
        }
        Consent::default().save(&path).unwrap();
        fs::write(path.with_extension("json.tmp"), b"{").unwrap();
        assert_eq!(Consent::load(&path), Consent::denied());
    }
}

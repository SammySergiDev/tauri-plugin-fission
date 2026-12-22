//! Consent in the `ConsentState` shape of `@fissiongg/sdk`:
//! `analytics` gates lifecycle and custom events, `identify` gates
//! `identify()` too. Crash events require analytics. All default to granted,
//! as in the SDK. Persisted as `consent.json` so a choice survives restarts.

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsentValue {
    #[default]
    Granted,
    Denied,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consent {
    #[serde(default)]
    pub analytics: ConsentValue,
    #[serde(default)]
    pub identify: ConsentValue,
    #[serde(default)]
    pub diagnostics: ConsentValue,
}

/// A partial update: absent fields keep their value.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
pub struct ConsentPatch {
    pub analytics: Option<ConsentValue>,
    pub identify: Option<ConsentValue>,
    pub diagnostics: Option<ConsentValue>,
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

    /// A missing choice uses the configured default. Never interpret a
    /// truncated or unreadable opt-out as permission to resume delivery.
    pub fn load(path: &Path) -> Self {
        Self::load_or(path, Self::default())
    }

    pub(crate) fn load_or(path: &Path, initial: Self) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => {
                let mut state = Self::denied();
                if let Ok(patch) = serde_json::from_str(&text) {
                    state.apply(patch);
                }
                state
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => initial,
            Err(_) => Self::denied(),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(self)?)?;
        fs::rename(tmp, path)
    }

    pub fn apply(&mut self, patch: ConsentPatch) {
        self.analytics = patch.analytics.unwrap_or(self.analytics);
        self.identify = patch.identify.unwrap_or(self.identify);
        self.diagnostics = patch.diagnostics.unwrap_or(self.diagnostics);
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
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            r#"{"analytics":"denied","identify":"granted","diagnostics":"granted"}"#
        );
        assert_eq!(Consent::load(&path).analytics, ConsentValue::Denied);

        fs::write(&path, "not json").unwrap();
        assert_eq!(Consent::load(&path), Consent::denied());
        fs::write(&path, "{}").unwrap();
        assert_eq!(Consent::load(&path), Consent::denied());
    }
}

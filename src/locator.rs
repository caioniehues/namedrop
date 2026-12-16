//! Where a Namedrop command runs: its state directory and Rex endpoint,
//! session (space), and pane.

use crate::mux::MuxKind;
use serde_json::{Map, Value};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Locator {
    StateDir,
    Endpoint,
    Space,
    Pane,
}

impl Locator {
    pub const ALL: [Self; 4] = [Self::StateDir, Self::Endpoint, Self::Space, Self::Pane];

    #[must_use]
    pub const fn neutral_var(self) -> &'static str {
        match self {
            Self::StateDir => "NAMEDROP_STATE_DIR",
            Self::Endpoint => "NAMEDROP_ENDPOINT",
            Self::Space => "NAMEDROP_SPACE_ID",
            Self::Pane => "NAMEDROP_PANE_ID",
        }
    }

    #[must_use]
    pub const fn flag_for(self, _variable: Name) -> &'static str {
        match self {
            Self::StateDir => "--plugin-state",
            Self::Endpoint => "--endpoint",
            Self::Space => "--space",
            Self::Pane => "--pane",
        }
    }

    #[must_use]
    pub const fn var(self, _name: Name) -> &'static str {
        self.neutral_var()
    }

    pub(crate) fn resolve<V: AsRef<OsStr>>(
        self,
        lookup: impl Fn(&str) -> Option<V>,
    ) -> Option<(Name, V)> {
        let value = lookup(self.neutral_var()).filter(|value| !value.as_ref().is_empty())?;
        Some((Name::Neutral, value))
    }

    #[must_use]
    pub fn in_envelope(self, environment: &Map<String, Value>) -> Option<(&'static str, &str)> {
        self.resolve(|key| environment.get(key).and_then(Value::as_str))
            .map(|(name, value)| (self.flag_for(name), value))
    }

    pub fn pass(self, command: &mut Command, _set: Name, value: impl AsRef<OsStr>) {
        command.env(self.neutral_var(), value);
    }

    pub fn clear(self, command: &mut Command) {
        command.env_remove(self.neutral_var());
    }
}

#[must_use]
pub fn inherited_state_directory() -> Option<PathBuf> {
    Locator::StateDir
        .resolve(|name| env::var_os(name))
        .map(|(_, value)| PathBuf::from(value))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Name {
    Neutral,
}

impl Name {
    #[must_use]
    pub const fn of(_kind: MuxKind) -> Self {
        Self::Neutral
    }

    #[must_use]
    pub fn for_endpoint(_value: &str) -> Self {
        Self::Neutral
    }
}

pub fn home<V>(_lookup: impl Fn(&str) -> Option<V>) -> Name {
    Name::Neutral
}

/// Resolve Namedrop's state directory:
/// `--plugin-state` -> `NAMEDROP_STATE_DIR` -> `~/.config/namedrop/state-directory`
/// -> `$XDG_STATE_HOME/namedrop` -> `$HOME/.local/state/namedrop`.
pub fn state_directory(
    flag: Option<PathBuf>,
    _kind: MuxKind,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    flag.or_else(|| {
        let set = |name: &str| lookup(name).filter(|value| !value.is_empty());
        let absolute = |name: &str| {
            set(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        set(Locator::StateDir.neutral_var())
            .map(PathBuf::from)
            .or_else(|| {
                let home = absolute("HOME")?;
                read_install_record(&install_record(&home))
            })
            .or_else(|| {
                absolute("XDG_STATE_HOME")
                    .or_else(|| absolute("HOME").map(|home| home.join(".local/state")))
                    .map(|state| state.join("namedrop"))
            })
    })
}

#[must_use]
pub fn install_record(home: &Path) -> PathBuf {
    home.join(".config/namedrop/state-directory")
}

pub(crate) fn rex_registration(home: &Path) -> PathBuf {
    home.join(".config/namedrop/rex.json")
}

#[must_use]
pub fn read_install_record(record: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(record).ok()?;
    let directory = PathBuf::from(text.strip_suffix('\n').unwrap_or(&text));
    directory.is_absolute().then_some(directory)
}

pub(crate) fn write_install_record(record: &Path, state: &Path) -> io::Result<()> {
    if read_install_record(record).as_deref() == Some(state) {
        return Ok(());
    }
    let parent = record
        .parent()
        .ok_or_else(|| io::Error::other("the install record has no directory"))?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".state-directory.{}.tmp", std::process::id()));
    let mut line = state.as_os_str().to_owned();
    line.push("\n");
    fs::write(&temporary, line.as_encoded_bytes())?;
    fs::rename(&temporary, record).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: BTreeMap<String, OsString> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), OsString::from(value)))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn state_directory_precedence_works() {
        let root = std::env::temp_dir().join(format!("nd-locator-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let home_str = home.to_str().unwrap();

        assert_eq!(
            state_directory(None, MuxKind::Rex, env(&[("HOME", home_str)])),
            Some(home.join(".local/state/namedrop"))
        );
        assert_eq!(
            state_directory(
                None,
                MuxKind::Rex,
                env(&[("HOME", home_str), ("XDG_STATE_HOME", "/xdg/state")])
            ),
            Some(PathBuf::from("/xdg/state/namedrop"))
        );

        let record = install_record(&home);
        write_install_record(&record, Path::new("/recorded")).unwrap();
        assert_eq!(
            state_directory(
                None,
                MuxKind::Rex,
                env(&[("HOME", home_str), ("XDG_STATE_HOME", "/xdg/state")])
            ),
            Some(PathBuf::from("/recorded"))
        );
        assert_eq!(
            state_directory(
                None,
                MuxKind::Rex,
                env(&[
                    ("HOME", home_str),
                    ("XDG_STATE_HOME", "/xdg/state"),
                    ("NAMEDROP_STATE_DIR", "/override")
                ])
            ),
            Some(PathBuf::from("/override"))
        );
        assert_eq!(
            state_directory(
                Some(PathBuf::from("/flag")),
                MuxKind::Rex,
                env(&[("NAMEDROP_STATE_DIR", "/override")])
            ),
            Some(PathBuf::from("/flag"))
        );

        fs::remove_dir_all(&root).unwrap();
    }
}

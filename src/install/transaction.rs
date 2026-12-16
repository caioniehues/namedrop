use super::{AgentConfigDirectories, command, user_package_directories};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, PartialEq)]
enum Contents {
    Missing,
    File(Vec<u8>, u32),
    Link(PathBuf),
    Directory(Vec<(std::ffi::OsString, Contents)>),
}

impl Contents {
    fn read(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::Missing),
            Err(error) => return Err(error),
        };
        if metadata.is_symlink() {
            Ok(Self::Link(fs::read_link(path)?))
        } else if metadata.is_dir() {
            let mut entries = fs::read_dir(path)?
                .map(|entry| {
                    let entry = entry?;
                    Ok((entry.file_name(), Self::read(&entry.path())?))
                })
                .collect::<io::Result<Vec<_>>>()?;
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(Self::Directory(entries))
        } else if metadata.is_file() {
            Ok(Self::File(fs::read(path)?, metadata.permissions().mode()))
        } else {
            Err(io::Error::other(
                "install target is not a regular file or directory",
            ))
        }
    }

    fn restore(&self, path: &Path) -> io::Result<()> {
        let current = Self::read(path)?;
        if self == &current {
            return Ok(());
        }
        if let Self::Directory(entries) = self {
            if !matches!(current, Self::Directory(_)) {
                remove(path)?;
                fs::create_dir_all(path)?;
            }
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                if !entries.iter().any(|(name, _)| *name == entry.file_name()) {
                    remove(&entry.path())?;
                }
            }
            for (name, contents) in entries {
                contents.restore(&path.join(name))?;
            }
            return Ok(());
        }
        if let Self::File(bytes, mode) = self {
            use std::{
                io::Write,
                os::unix::fs::{OpenOptionsExt, PermissionsExt},
            };
            fs::create_dir_all(path.parent().unwrap())?;
            let staged = super::staging_path(path).map_err(io::Error::other)?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(*mode)
                .open(&staged)?;
            let result = (|| {
                file.write_all(bytes)?;
                file.set_permissions(fs::Permissions::from_mode(*mode))?;
                file.sync_all()?;
                if matches!(current, Self::Directory(_)) {
                    remove(path)?;
                }
                fs::rename(&staged, path)?;
                fs::File::open(path.parent().unwrap())?.sync_all()
            })();
            if result.is_err() {
                let _ = fs::remove_file(&staged);
            }
            return result;
        }
        remove(path)?;
        match self {
            Self::Missing => Ok(()),
            Self::Link(target) => std::os::unix::fs::symlink(target, path),
            Self::Directory(_) | Self::File(_, _) => unreachable!(),
        }
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn install_lock(home: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let directory = home.join(".config/namedrop");
    fs::create_dir_all(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let path = directory.join("install.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    file.lock()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(file)
}

/// Snapshots install targets under the per-user install lock so a failed first
/// install (or repair transaction) rolls back only unchanged postimages.
pub(crate) struct Transaction {
    targets: Vec<PathBuf>,
    record: PathBuf,
    before: Option<Vec<Contents>>,
    after: Option<Vec<Contents>>,
    started: bool,
    repair: bool,
}

impl Transaction {
    fn snapshot(&self) -> Result<Vec<Contents>, String> {
        self.targets
            .iter()
            .map(|path| {
                Contents::read(path).map_err(|error| format!("{}: {error}", path.display()))
            })
            .collect()
    }

    pub(crate) fn should_rollback(&self) -> bool {
        self.before.is_some()
    }

    pub(crate) fn write<T>(
        &mut self,
        write: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        if !self.started {
            self.started = true;
            if !self.record.exists() || self.repair {
                self.targets.sort();
                self.targets.dedup();
                self.before = Some(self.snapshot()?);
            }
        }
        if let Some(after) = &self.after {
            let current = self.snapshot()?;
            let before = self.before.as_mut().unwrap();
            for ((before, after), current) in before.iter_mut().zip(after).zip(current) {
                if current != *after {
                    *before = current;
                }
            }
        }
        let result = write();
        if self.before.is_some() {
            self.after = Some(self.snapshot()?);
        }
        result
    }

    fn rollback(&self) -> Result<(), String> {
        let (Some(before), Some(after)) = (&self.before, &self.after) else {
            return Ok(());
        };
        let current = self.snapshot()?;
        let mut failures = Vec::new();
        for (((path, before), after), current) in self
            .targets
            .iter()
            .zip(before)
            .zip(after)
            .zip(&current)
            .rev()
        {
            if current != after {
                continue;
            }
            if let Err(error) = before.restore(path) {
                failures.push(format!("{}: {error}", path.display()));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
}

/// Explicit repairs converge on retry; secondary repairs also roll back on failure.
pub(crate) fn first<T>(
    home: &Path,
    _state: &Path,
    config: AgentConfigDirectories<'_>,
    record: &Path,
    mut targets: Vec<PathBuf>,
    install: impl FnOnce(&mut Transaction) -> Result<T, String>,
) -> Result<T, String> {
    let _install_lock = install_lock(home)?;
    targets.extend(
        user_package_directories(home, config)
            .into_iter()
            .map(|(_, path)| path),
    );
    targets.extend(command::shell_startup_files(home));
    targets.extend([
        home.join(".local/bin/namedrop"),
        crate::locator::install_record(home),
        crate::locator::install_record(home),
        record.to_owned(),
    ]);
    let mut transaction = Transaction {
        targets,
        record: record.to_owned(),
        before: None,
        after: None,
        started: false,
        repair: std::env::var_os("NAMEDROP_REPAIR_TRANSACTION").is_some_and(|value| value == "1"),
    };
    let result = install(&mut transaction);
    if let Err(error) = &result
        && transaction.should_rollback()
        && let Err(rollback) = transaction.rollback()
    {
        let context = if transaction.repair {
            "secondary-repair"
        } else {
            "first-install"
        };
        return Err(format!("{error}; {context} rollback failed: {rollback}"));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn root() -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "nd-rollback-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn restoring_regular_files_replaces_the_inode_and_preserves_mode() {
        use std::{io::Read, os::unix::fs::PermissionsExt};
        if std::env::var_os("NAMEDROP_TEST_ATOMIC_RESTORE").is_none() {
            let output = std::process::Command::new("/bin/sh")
                .env_clear()
                .env("NAMEDROP_TEST_ATOMIC_RESTORE", "1")
                .args(["-c", "umask 077; exec \"$1\" --exact install::transaction::tests::restoring_regular_files_replaces_the_inode_and_preserves_mode --nocapture", "sh"])
                .arg(std::env::current_exe().unwrap())
                .output().unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let home = root();
        let path = home.join("collision");
        fs::write(&path, "keep current").unwrap();
        let staged = home.join(format!(".collision.{}-1.staged", std::process::id()));
        fs::write(&staged, "another writer").unwrap();
        assert!(
            Contents::File(b"original".to_vec(), 0o640)
                .restore(&path)
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep current");
        assert_eq!(fs::read_to_string(&staged).unwrap(), "another writer");
        fs::remove_file(path).unwrap();
        fs::remove_file(staged).unwrap();
        for name in [".zshrc", "init.lua", "namedrop.lua"] {
            let path = home.join(name);
            fs::write(&path, "original").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            let before = Contents::read(&path).unwrap();
            fs::write(&path, "attempt").unwrap();
            let mut reader = fs::File::open(&path).unwrap();
            before.restore(&path).unwrap();
            let mut old_inode = String::new();
            reader.read_to_string(&mut old_inode).unwrap();
            assert_eq!(old_inode, "attempt", "a reader must retain the old inode");
            assert_eq!(fs::read_to_string(&path).unwrap(), "original");
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        assert_eq!(fs::read_dir(&home).unwrap().count(), 3);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn secondary_repair_restores_existing_registration_and_files() {
        if std::env::var_os("NAMEDROP_TEST_SECONDARY_REPAIR").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .env("NAMEDROP_TEST_SECONDARY_REPAIR", "1")
                .env("NAMEDROP_REPAIR_TRANSACTION", "1")
                .args(["--exact", "install::transaction::tests::secondary_repair_restores_existing_registration_and_files", "--nocapture"])
                .output().unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let home = root();
        let record = home.join("membership.json");
        let module = home.join("module");
        fs::write(&record, "original registration").unwrap();
        fs::write(&module, "original module").unwrap();
        let result: Result<(), String> = first(
            &home,
            &home.join("state"),
            AgentConfigDirectories::default(),
            &record,
            vec![module.clone()],
            |tx| {
                tx.write(|| {
                    fs::write(&record, "attempt registration").unwrap();
                    fs::write(&module, "attempt module").unwrap();
                    Err("secondary repair failed".into())
                })
            },
        );
        assert_eq!(result.unwrap_err(), "secondary repair failed");
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            "original registration"
        );
        assert_eq!(fs::read_to_string(&module).unwrap(), "original module");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn identical_install_child() {
        let Some(home) = std::env::var_os("NAMEDROP_TEST_INSTALL_LOCK_HOME").map(PathBuf::from)
        else {
            return;
        };
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(home.join(".config/namedrop/install.lock"))
            .unwrap();
        assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
        fs::write(home.join("child-blocked"), "yes").unwrap();
        first(
            &home,
            &home.join("state"),
            AgentConfigDirectories::default(),
            &home.join("membership.json"),
            vec![home.join("module")],
            |tx| {
                tx.write(|| {
                    fs::write(home.join("membership.json"), "identical registration").unwrap();
                    fs::write(home.join("module"), "identical module").unwrap();
                    Ok(())
                })
            },
        )
        .unwrap();
    }

    #[test]
    fn identical_successful_install_waits_until_failed_install_rolls_back() {
        use std::time::{Duration, Instant};
        let home = root();
        let record = home.join("membership.json");
        let mut child = None;
        let result: Result<(), String> = first(
            &home,
            &home.join("state"),
            AgentConfigDirectories::default(),
            &record,
            vec![home.join("module")],
            |tx| {
                tx.write(|| {
                    fs::write(&record, "identical registration").unwrap();
                    fs::write(home.join("module"), "identical module").unwrap();
                    Ok(())
                })?;
                child = Some(
                    std::process::Command::new(std::env::current_exe().unwrap())
                        .env_clear()
                        .env("NAMEDROP_TEST_INSTALL_LOCK_HOME", &home)
                        .args([
                            "--exact",
                            "install::transaction::tests::identical_install_child",
                            "--nocapture",
                        ])
                        .spawn()
                        .unwrap(),
                );
                let deadline = Instant::now() + Duration::from_secs(10);
                while !home.join("child-blocked").exists() {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err("RPC validation failed".into())
            },
        );
        assert!(result.is_err());
        assert!(child.unwrap().wait().unwrap().success());
        assert_eq!(
            fs::read_to_string(record).unwrap(),
            "identical registration"
        );
        assert_eq!(
            fs::read_to_string(home.join("module")).unwrap(),
            "identical module"
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn failed_install_restores_absent_or_existing_locator() {
        for original in [None, Some("/prior/state\n")] {
            let home = root();
            let locator = crate::locator::install_record(&home);
            if let Some(original) = original {
                fs::create_dir_all(locator.parent().unwrap()).unwrap();
                fs::write(&locator, original).unwrap();
            }
            let result: Result<(), String> = first(
                &home,
                &home.join("state"),
                AgentConfigDirectories::default(),
                &home.join("membership.json"),
                vec![],
                |tx| {
                    tx.write(|| {
                        crate::locator::write_install_record(&locator, &home.join("state"))
                            .unwrap();
                        Err("installation failed".into())
                    })
                },
            );
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(locator).ok().as_deref(), original);
            fs::remove_dir_all(home).unwrap();
        }
    }

    #[test]
    fn concurrent_target_edit_preserves_edit_but_removes_attempt_membership() {
        let home = root();
        let record = home.join("membership.json");
        let package = home.join("package");
        let result: Result<(), String> = first(
            &home,
            &home.join("state"),
            AgentConfigDirectories::default(),
            &record,
            vec![package.clone()],
            |tx| {
                tx.write(|| {
                    fs::write(&record, "attempt").unwrap();
                    fs::write(&package, "attempt").unwrap();
                    Ok(())
                })?;
                fs::write(&package, "concurrent successful install").unwrap();
                Err("RPC failed".into())
            },
        );
        assert!(result.is_err());
        assert!(!record.exists());
        assert_eq!(
            fs::read_to_string(&package).unwrap(),
            "concurrent successful install"
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn concurrent_membership_is_not_removed() {
        let home = root();
        let record = home.join("membership.json");
        let result: Result<(), String> = first(
            &home,
            &home.join("state"),
            AgentConfigDirectories::default(),
            &record,
            vec![],
            |tx| {
                tx.write(|| {
                    fs::write(&record, "attempt").unwrap();
                    Ok(())
                })?;
                fs::write(&record, "concurrent successful install").unwrap();
                Err("RPC failed".into())
            },
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            "concurrent successful install"
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn registration_created_before_write_uses_reinstall_path() {
        let home = root();
        let record = home.join("membership.json");
        let result: Result<(), String> = first(
            &home,
            &home.join("state"),
            AgentConfigDirectories::default(),
            &record,
            vec![],
            |tx| {
                fs::write(&record, "concurrent install").unwrap();
                tx.write(|| {
                    fs::write(&record, "reinstall progress").unwrap();
                    Err("installation failed".into())
                })
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&record).unwrap(), "reinstall progress");
        fs::remove_dir_all(home).unwrap();
    }
}

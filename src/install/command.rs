use super::{conflict, replace_if_changed, shell_single_quote};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::ErrorKind,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const OWNER: &str = "#!/bin/sh\n# Managed by Namedrop: shell command.\n";
const PATH_SETUP: &str = "# Namedrop CLI\ncase \":$PATH:\" in\n  *:\"$HOME/.local/bin\":*) ;;\n  *) export PATH=\"$HOME/.local/bin:$PATH\" ;;\nesac\n";

/// The launcher supplies installation state while preserving the invoking pane's
/// Rex context.
pub(crate) fn install_shell_command(
    home: &Path,
    launcher: &Path,
    state: &Path,
) -> Result<Value, String> {
    if !home.is_absolute() || !launcher.is_absolute() || !state.is_absolute() {
        return Err(
            "shell command installation requires absolute home, executable and state paths".into(),
        );
    }
    let bin = home.join(".local/bin");
    let target = bin.join("namedrop");
    if same_path(launcher, &target) {
        return Ok(json!({
            "path": target,
            "installed_binary": true,
            "shell_startup_files": [],
            "path_configured": false,
            "current_shell": "export PATH=\"$HOME/.local/bin:$PATH\"",
            "next_step": "Ensure ~/.local/bin is on your PATH.",
        }));
    }
    let existing = read_target_bytes(home, &target)?;
    if existing
        .as_ref()
        .is_some_and(|(bytes, _)| !bytes.starts_with(OWNER.as_bytes()))
    {
        return Err(conflict(
            &target,
            "already exists and is not owned by Namedrop; move it before activating",
        ));
    }

    let startup_files = shell_startup_files(home);
    // Validate every target before changing either the command or shell files.
    let updates = startup_files
        .iter()
        .map(|path| {
            let (mut text, mode) =
                read_target(home, path)?.unwrap_or_else(|| (String::new(), 0o644));
            if !text.contains(PATH_SETUP) {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(PATH_SETUP);
            }
            Ok((path, text, mode))
        })
        .collect::<Result<Vec<_>, String>>()?;
    fs::create_dir_all(&bin).map_err(|error| conflict(&bin, &error.to_string()))?;
    let script = format!(
        "{OWNER}exec {} --plugin-state {} \"$@\"\n",
        shell_single_quote(launcher.to_str().ok_or("executable path is not UTF-8")?),
        shell_single_quote(state.to_str().ok_or("state path is not UTF-8")?)
    );
    replace_if_changed(&target, &script, Some(0o755))?;
    for (path, text, mode) in &updates {
        fs::create_dir_all(path.parent().expect("startup file has a parent"))
            .map_err(|error| conflict(path, &error.to_string()))?;
        replace_if_changed(path, text, Some(*mode))?;
    }
    Ok(json!({
        "path": target,
        "shell_startup_files": startup_files,
        "path_configured": !startup_files.is_empty(),
        "current_shell": "export PATH=\"$HOME/.local/bin:$PATH\"",
        "next_step": if startup_files.is_empty() {
            "Add ~/.local/bin to your shell's PATH; automatic PATH setup supports zsh and bash startup files inside HOME."
        } else {
            "Open a new terminal, or run the current_shell command in this terminal."
        }
    }))
}

/// The startup files that get the PATH lines, chosen from `SHELL` and
/// `ZDOTDIR`. The install's confirmation lists these same files.
pub(crate) fn shell_startup_files(home: &Path) -> Vec<PathBuf> {
    let shell = env::var("SHELL").unwrap_or_default();
    let mut startup_files = Vec::new();
    match Path::new(&shell).file_name().and_then(|name| name.to_str()) {
        Some("zsh") => {
            let directory = env::var_os("ZDOTDIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.to_path_buf());
            // A custom startup directory outside HOME needs manual PATH setup.
            // Never write into another profile from an isolated activation.
            if directory.is_absolute() && directory.starts_with(home) {
                startup_files.push(directory.join(".zshrc"));
            }
        }
        Some("bash") => {
            startup_files.push(home.join(".bashrc"));
            let login = [".bash_profile", ".bash_login", ".profile"]
                .into_iter()
                .find(|name| home.join(name).exists())
                .unwrap_or(".profile");
            startup_files.push(home.join(login));
        }
        _ => {}
    }
    startup_files
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || fs::canonicalize(left)
            .ok()
            .zip(fs::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

fn read_target(home: &Path, target: &Path) -> Result<Option<(String, u32)>, String> {
    let Some((bytes, mode)) = read_target_bytes(home, target)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| conflict(target, "stream did not contain valid UTF-8"))?;
    Ok(Some((text, mode)))
}

fn read_target_bytes(home: &Path, target: &Path) -> Result<Option<(Vec<u8>, u32)>, String> {
    let relative = target
        .strip_prefix(home)
        .map_err(|_| conflict(target, "is outside HOME"))?;
    let mut path = home.to_path_buf();
    for component in relative.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err(conflict(target, "contains a non-local path component"));
        }
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(conflict(
                    &path,
                    "is a symbolic link; configure PATH manually or use a regular file",
                ));
            }
            Ok(metadata) if path == target && metadata.is_file() => {
                return fs::read(&path)
                    .map(|bytes| Some((bytes, metadata.permissions().mode() & 0o777)))
                    .map_err(|error| conflict(&path, &error.to_string()));
            }
            Ok(metadata) if path != target && metadata.is_dir() => {}
            Ok(_) => return Err(conflict(&path, "has an unexpected file type")),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(conflict(&path, &error.to_string())),
        }
    }
    Err(conflict(target, "is not a file path"))
}

pub(super) fn remove_shell_command(home: &Path, state: &Path) -> Result<bool, String> {
    let path = home.join(".local/bin/namedrop");
    if let Some((bytes, _)) = read_target_bytes(home, &path)?
        && let Ok(text) = std::str::from_utf8(&bytes)
        && text.starts_with(OWNER)
        && text.contains(&format!(
            "--plugin-state {} ",
            shell_single_quote(state.to_str().ok_or("state path is not UTF-8")?)
        ))
    {
        fs::remove_file(path).map_err(|error| error.to_string())?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_command_handles_non_utf8_binaries_across_install_conflict_and_remove() {
        let root = std::env::temp_dir().join(format!("nd-cmd-bin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let bin_dir = home.join(".local/bin");
        let state = root.join("state");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&state).unwrap();

        let target = bin_dir.join("namedrop");
        let elf_like = b"\x7fELF\xff\xfe\x00binary";
        fs::write(&target, elf_like).unwrap();

        // 1. Launcher IS the installed binary -> succeeds without touching bytes.
        let report = install_shell_command(&home, &target, &state).unwrap();
        assert_eq!(report["installed_binary"], true, "{report}");
        assert_eq!(fs::read(&target).unwrap(), elf_like);

        // 2. Launcher is elsewhere, ~/.local/bin/namedrop is an unrelated binary -> conflict (not UTF-8).
        let other = root.join("other/namedrop");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, elf_like).unwrap();
        let err = install_shell_command(&home, &other, &state).unwrap_err();
        assert!(err.contains("not owned by Namedrop"), "{err}");
        assert!(!err.contains("UTF-8"), "{err}");

        // 3. Removal ignores non-UTF-8 binaries and preserves them.
        assert!(!remove_shell_command(&home, &state).unwrap());
        assert_eq!(fs::read(&target).unwrap(), elf_like);

        fs::remove_dir_all(&root).unwrap();
    }
}

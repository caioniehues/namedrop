//! Shared palette actions for Rex.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Activate,
    Popup(crate::cli::UiMode),
    Jump,
    Spawn,
    Pause,
    Resume,
    Deactivate,
}

pub struct ActionDefinition {
    pub name: &'static str,
    pub title: &'static str,
    pub key: Option<&'static str>,
    pub action: Action,
}

pub const ACTIONS: &[ActionDefinition] = &[
    ActionDefinition {
        name: "activate",
        title: "Activate Namedrop",
        key: None,
        action: Action::Activate,
    },
    ActionDefinition {
        name: "name",
        title: "Name this pane",
        key: Some("namedrop/i"),
        action: Action::Popup(crate::cli::UiMode::Name),
    },
    ActionDefinition {
        name: "manage",
        title: "Manage Namedrop names and agents",
        key: Some("namedrop/m"),
        action: Action::Popup(crate::cli::UiMode::Manage),
    },
    ActionDefinition {
        name: "status",
        title: "Agent status",
        key: Some("namedrop/s"),
        action: Action::Popup(crate::cli::UiMode::Status),
    },
    ActionDefinition {
        name: "doctor",
        title: "Namedrop Doctor",
        key: Some("namedrop/h"),
        action: Action::Popup(crate::cli::UiMode::Doctor),
    },
    ActionDefinition {
        name: "jump",
        title: "Jump to agent",
        key: Some("namedrop/j"),
        action: Action::Jump,
    },
    ActionDefinition {
        name: "spawn",
        title: "Spawn named agent",
        key: Some("namedrop/a"),
        action: Action::Spawn,
    },
    ActionDefinition {
        name: "pause",
        title: "Pause Namedrop",
        key: None,
        action: Action::Pause,
    },
    ActionDefinition {
        name: "resume",
        title: "Resume Namedrop",
        key: None,
        action: Action::Resume,
    },
    ActionDefinition {
        name: "deactivate",
        title: "Deactivate Namedrop",
        key: None,
        action: Action::Deactivate,
    },
];

pub fn action(name: &str) -> Result<Action, String> {
    ACTIONS
        .iter()
        .find(|a| a.name == name)
        .map(|a| a.action)
        .ok_or_else(|| {
            format!("This Namedrop has no action {name}. Run sh scripts/install.sh again.")
        })
}

pub fn run<M, C, I>(
    runtime: &crate::LifecycleRuntime<'_, M, C, I>,
    action: Action,
    popup: impl FnOnce(
        &crate::LifecycleRuntime<'_, M, C, I>,
        crate::cli::UiMode,
    ) -> Result<serde_json::Value, String>,
    activate: impl FnOnce(&crate::LifecycleRuntime<'_, M, C, I>) -> Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String>
where
    M: crate::mux::Mux,
    C: crate::Clock,
    I: crate::IdGenerator,
{
    let empty = serde_json::json!({});
    match action {
        Action::Popup(mode) => popup(runtime, mode),
        Action::Activate => activate(runtime),
        Action::Jump => {
            match crate::execute_lifecycle_operation(
                "address.list",
                serde_json::json!({ "workspaces": "all" }),
                runtime,
            ) {
                Ok(workspaces) => Ok(serde_json::json!({
                    "action": "jump",
                    "status": "listed",
                    "message": "Run namedrop_jump inside Rex Rune (ctrl+alt+n j) to focus a named pane directly.",
                    "workspaces": workspaces,
                })),
                Err(_) => Ok(serde_json::json!({
                    "action": "jump",
                    "status": "unavailable",
                    "message": "Activate Namedrop and run namedrop_jump inside Rex Rune (ctrl+alt+n j) to focus a named pane.",
                })),
            }
        }
        Action::Spawn => {
            let settings = runtime
                .home_directory
                .and_then(|home| crate::settings::load_settings(home).ok())
                .unwrap_or_default();
            Ok(serde_json::json!({
                "action": "spawn",
                "status": "interactive_required",
                "message": "Run namedrop_spawn inside Rex Rune (ctrl+alt+n a) to spawn and bind a named agent or terminal pane.",
                "commands": {
                    "pi": settings.pi_argv(),
                    "agy": settings.agy_argv(),
                },
            }))
        }
        Action::Pause => crate::execute_control_operation("worktree.pause", empty, runtime),
        Action::Resume => crate::execute_control_operation("worktree.resume", empty, runtime),
        Action::Deactivate => crate::execute_lifecycle_operation("deactivate", empty, runtime),
    }
}

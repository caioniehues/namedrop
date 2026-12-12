#![cfg(feature = "test-support")]
use namedrop::{
    AgentConfigDirectories, Clock, IdGenerator, LifecycleRuntime, execute_lifecycle_operation,
    mux::*,
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

struct Host {
    inner: fake::FakeMux,
    popup: Result<Applied, MuxError>,
    reload: Applied,
}
impl MuxRead for Host {
    fn endpoint(&self) -> &Endpoint {
        self.inner.endpoint()
    }
    fn survey(&self, scope: Scope<'_>, depth: Depth) -> Result<Survey, MuxError> {
        self.inner.survey(scope, depth)
    }
    fn screen(&self, pane: &PaneId, request: ScreenRequest) -> Result<Screen, MuxError> {
        self.inner.screen(pane, request)
    }
    fn process(&self, pane: &PaneId) -> Result<PaneProcess, MuxError> {
        self.inner.process(pane)
    }
    fn tab_label(&self, tab: &TabId) -> Result<Option<String>, MuxError> {
        self.inner.tab_label(tab)
    }
    fn integration_root(&self) -> Result<Option<PathBuf>, MuxError> {
        self.inner.integration_root()
    }
    fn within<'a>(&'a self, allowance: Allowance<'a>) -> Box<dyn MuxRead + 'a> {
        self.inner.within(allowance)
    }
}
impl MuxAct for Host {
    fn apply(&self, effect: &Effect) -> Result<Applied, MuxError> {
        match effect {
            Effect::OpenPopup(_) => self.popup.clone(),
            Effect::ReloadKeybindings => Ok(self.reload.clone()),
            _ => self.inner.apply(effect),
        }
    }
    fn open_space(&self, cwd: &str, label: &str) -> Result<NewSpace, MuxError> {
        self.inner.open_space(cwd, label)
    }
    fn open_tab(
        &self,
        space: &namedrop::SpaceId,
        cwd: &str,
        label: &str,
    ) -> Result<NewTab, MuxError> {
        self.inner.open_tab(space, cwd, label)
    }
    fn close(&self, closing: &Closing) -> Result<(), MuxError> {
        self.inner.close(closing)
    }
}
impl MuxInput for Host {
    fn deliver(&self, input: PaneInput<'_>) -> InputOutcome {
        self.inner.deliver(input)
    }
}
struct Time;
impl Clock for Time {
    fn now_unix_ms(&self) -> u64 {
        100
    }
}
struct Ids(AtomicU64);
impl IdGenerator for Ids {
    fn next_id(&self, kind: &str) -> String {
        format!("{kind}-{}", self.0.fetch_add(1, Ordering::Relaxed))
    }
}
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "nd-activation-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("home")).unwrap();
        Self(root)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn host(endpoint: &str, popup: Result<Applied, MuxError>, reload: Applied) -> Host {
    Host {
        inner: fake::FakeMux::world()
            .endpoint(endpoint)
            .space("w1")
            .pane("p1")
            .build(),
        popup,
        reload,
    }
}
fn runtime<'a>(
    f: &'a Fixture,
    host: &'a Host,
    home: &'a Path,
    ids: &'a Ids,
) -> LifecycleRuntime<'a, Host, Time, Ids> {
    LifecycleRuntime {
        state_directory: &f.0,
        home_directory: Some(home),
        agent_config: AgentConfigDirectories::default(),
        cwd: Path::new("/repo"),
        workspace_id: Some("w1"),
        current_pane_id: Some("p1"),
        session_socket_id: &host.endpoint().key,
        mux: host,
        clock: &Time,
        ids,
    }
}
#[test]
fn rex_activation_writes_no_herdr_keys() {
    let f = Fixture::new();
    let home = f.0.join("home");
    let ids = Ids(AtomicU64::new(0));
    let host = host(
        "rex:/tmp/fake.sock",
        Ok(Applied::Unsupported),
        Applied::Done,
    );
    let rt = runtime(&f, &host, &home, &ids);
    let report = execute_lifecycle_operation("activate", json!({"confirmed":true}), &rt).unwrap();
    let config = home.join(".config/herdr/config.toml");
    assert_eq!(
        report["shortcuts"],
        json!({"status":"no_module","repair":"Run sh scripts/install.sh."})
    );
    assert!(!config.exists());
}
#[test]
fn rex_doctor_reports_a_module_left_behind_by_another_install() {
    let f = Fixture::new();
    let home = f.0.join("home");
    let ids = Ids(AtomicU64::new(0));
    let host = host(
        "rex:/tmp/fake.sock",
        Ok(Applied::Unsupported),
        Applied::Done,
    );
    let rt = runtime(&f, &host, &home, &ids);
    execute_lifecycle_operation("activate", json!({"confirmed":true}), &rt).unwrap();
    fs::write(
        home.join(".config/namedrop/rex.json"),
        json!({"state":"/old/standalone"}).to_string(),
    )
    .unwrap();
    let report = namedrop::diagnose_collaboration(&rt);
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-INSTALL-003")
        .expect("module mismatch is reported");
    assert_eq!(
        issue.repair.prompt,
        "Run Activate Namedrop again to align the Rex module and agent packages."
    );
}

#[test]
fn rex_doctor_compares_the_packages_with_the_module_after_packages_rebake_another_state() {
    let f = Fixture::new();
    let home = f.0.join("home");
    let ids = Ids(AtomicU64::new(0));
    let host = host(
        "rex:/tmp/fake.sock",
        Ok(Applied::Unsupported),
        Applied::Done,
    );
    let rt = runtime(&f, &host, &home, &ids);
    execute_lifecycle_operation("activate", json!({"confirmed":true}), &rt).unwrap();
    let record = home.join(".config/namedrop/state-directory");
    let standalone = fs::read(&record).unwrap();
    fs::write(
        home.join(".config/namedrop/rex.json"),
        json!({"state": f.0}).to_string(),
    )
    .unwrap();
    let report = namedrop::diagnose_collaboration(&rt);
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.code == "ND-INSTALL-003"),
        "the packages and the module agree"
    );
    let other_state = f.0.join("other-state");
    fs::create_dir_all(&other_state).unwrap();
    let launcher = std::env::current_exe().unwrap();
    for agent in [namedrop::AgentRuntime::Pi, namedrop::AgentRuntime::Agy] {
        namedrop::install_integration_package(&home, agent, &launcher, &other_state).unwrap();
    }
    fs::write(&record, &standalone).unwrap();
    let report = namedrop::diagnose_collaboration(&rt);
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == "ND-INSTALL-003")
        .expect("the packages bake another state than the module");
    assert_eq!(
        issue.repair.prompt,
        "Run Activate Namedrop again to align the Rex module and agent packages."
    );
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.code == "ND-INTEGRATION-002"),
        "ND-INSTALL-003 takes precedence over ND-INTEGRATION-002 when the module disagrees"
    );
}

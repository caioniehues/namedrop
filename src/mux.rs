//! The Rex terminal multiplexer port: what Namedrop asks of Rex in panes,
//! sessions, and prompts.

mod effect;
mod event;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod fake;
pub mod gate;
pub mod home;
mod input;
mod model;
mod ports;
pub(crate) mod processes;
pub(crate) mod rex;

pub use effect::*;
pub use event::*;
pub use input::*;
pub use model::*;
pub use ports::*;
pub use rex::Rex;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

/// Connect to the Rex server named by `endpoint`. Each command keeps to
/// `budget` and stops once `cancelled` is set.
pub fn connect(
    state: &Path,
    endpoint: &Endpoint,
    budget: Budget,
    cancelled: Arc<AtomicBool>,
) -> Result<Arc<dyn Mux>, MuxError> {
    rex::connect(state, endpoint, budget, cancelled)
}

/// Foreground connection helper. Explicit socket endpoints take precedence.
pub fn connect_inherited(
    state: &Path,
    endpoint: &Endpoint,
    budget: Budget,
    cancelled: Arc<AtomicBool>,
    _inherited: &dyn home::Inherited,
) -> Result<Arc<dyn Mux>, MuxError> {
    connect(state, endpoint, budget, cancelled)
}

/// `connect` for code handed a `MuxConnector` for a state directory.
pub struct Connector {
    state: PathBuf,
}

impl Connector {
    #[must_use]
    pub fn new(state: &Path) -> Self {
        Self {
            state: state.to_owned(),
        }
    }
}

impl MuxConnector for Connector {
    fn connect(
        &self,
        endpoint: &str,
        budget: Budget,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Arc<dyn Mux>, MuxError> {
        connect(&self.state, &Endpoint::parse(endpoint), budget, cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rex_endpoint_connects_and_rejects_relative_paths() {
        let state = Path::new("/nonexistent-state");
        let connector = Connector::new(state);
        for connected in [
            connect(
                state,
                &Endpoint::parse("rex:/tmp/r.sock"),
                Budget::ADAPTER_DEFAULT,
                Arc::default(),
            ),
            connector.connect("rex:/tmp/r.sock", Budget::ADAPTER_DEFAULT, Arc::default()),
        ] {
            assert_eq!(
                connected.map(|mux| mux.endpoint().clone()).ok(),
                Some(Endpoint::parse("rex:/tmp/r.sock"))
            );
        }
        assert_eq!(
            connect(
                state,
                &Endpoint::parse("rex:r.sock"),
                Budget::ADAPTER_DEFAULT,
                Arc::default()
            )
            .map(|_| ()),
            Err(MuxError::Unavailable(
                "rex:r.sock names no Rex server's Unix socket".into()
            ))
        );
    }

    #[test]
    fn a_rex_connection_dials_lazily() {
        let state = Path::new("/nonexistent-state");
        let rex = connect(
            state,
            &Endpoint::parse("rex:/nonexistent-namedrop-rex.sock"),
            Budget::ADAPTER_DEFAULT,
            Arc::default(),
        )
        .unwrap();
        assert!(matches!(
            rex.survey(Scope::All, Depth::Spaces),
            Err(MuxError::Unavailable(why)) if why.starts_with("could not reach Rex at /nonexistent-namedrop-rex.sock")
        ));
    }
}

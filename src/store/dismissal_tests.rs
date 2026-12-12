//! What a dismiss by the person does to each kind of attention item, and
//! what it leaves alone.
use super::*;
use crate::AttentionSourceKind::{AgentDisposition, Coordination, TerminalRelay};

fn fixture() -> (StateStore, StateNamespace) {
    let mut connection = Connection::open_in_memory().unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    initialize_schema(&mut connection, Path::new("unused")).unwrap();
    (
        StateStore {
            connection,
            state_directory: PathBuf::new(),
            read_only: false,
        },
        StateNamespace::for_space("test-socket", "test-dismissal"),
    )
}

fn person(at: u64) -> MutationAttribution {
    MutationAttribution::new(ActorKind::Human, "local-human", at)
}

fn plugin(at: u64) -> MutationAttribution {
    MutationAttribution::new(ActorKind::Plugin, "test-dismissal", at)
}

/// The ids of the stored attention items still needing the person.
fn needs_you(store: &mut StateStore, ns: &StateNamespace) -> Vec<String> {
    store
        .transaction(|tx| tx.attention_items_needing_the_person(ns))
        .unwrap()
        .into_iter()
        .map(|item| item.id.as_str().to_owned())
        .collect()
}

const NEEDS_A_DECISION: &str = "This coordination needs a decision.";

fn open(store: &mut StateStore, ns: &StateNamespace, id: &str, at: u64) {
    open_saying(store, ns, id, NEEDS_A_DECISION, at);
}

fn open_saying(store: &mut StateStore, ns: &StateNamespace, id: &str, summary: &str, at: u64) {
    store
        .transaction(|tx| {
            tx.open_attention_item(
                ns,
                &AttentionItemDraft {
                    id: crate::AttentionItemId::new(id),
                    source_kind: Coordination,
                    source_id: "coordination".to_owned(),
                    summary: summary.to_owned(),
                },
                &plugin(at),
            )
        })
        .unwrap();
}

fn dismiss(store: &mut StateStore, ns: &StateNamespace, id: &str, at: u64) -> bool {
    store
        .transaction(|tx| tx.dismiss_attention_item(ns, id, &person(at)))
        .unwrap()
}

fn facts(store: &StateStore, kind: &str) -> i64 {
    store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM transition_facts
             WHERE entity_kind = 'attention_item' AND transition_kind = ?1",
            params![kind],
            |row| row.get(0),
        )
        .unwrap()
}

fn open_kinds(store: &mut StateStore, ns: &StateNamespace) -> Vec<crate::AttentionSourceKind> {
    store
        .transaction(|tx| tx.unresolved_attention_items(ns))
        .unwrap()
        .into_iter()
        .map(|item| item.source_kind)
        .collect()
}

#[test]
fn a_terminal_reply_card_goes_when_dismissed_and_its_item_stays_for_a_reply_to_close() {
    let (mut store, ns) = fixture();
    seed_flagged_relay(&mut store, &ns, true, "Which option?");
    let cards = needs_you(&mut store, &ns);
    assert_eq!(cards.len(), 1, "{cards:?}");

    assert!(dismiss(&mut store, &ns, &cards[0], 31));
    let after = needs_you(&mut store, &ns);
    assert!(after.is_empty(), "the card stayed: {after:?}");
    assert!(
        open_kinds(&mut store, &ns).contains(&TerminalRelay),
        "the dismiss closed the item, so a reply has nothing to answer"
    );
    assert!(
        !dismiss(&mut store, &ns, &cards[0], 33),
        "a card already dismissed was dismissed again"
    );
    assert_eq!(facts(&store, "dismissed"), 1);
    assert_eq!(
        facts(&store, "acknowledged"),
        0,
        "a dismiss was recorded as an acknowledgement, which closes what it names"
    );
}

#[test]
fn a_dismissed_request_stays_owed_and_warns_again_only_when_its_warning_says_something_new() {
    let (mut store, ns) = fixture();
    seed_unanswered(&mut store, &ns, false);
    let cards = needs_you(&mut store, &ns);
    assert_eq!(cards, ["attention-agent-disposition-attempt"]);
    let attempt = crate::DeliveryAttemptId::new("attempt");

    assert!(dismiss(&mut store, &ns, &cards[0], 31));
    assert!(needs_you(&mut store, &ns).is_empty());
    assert_eq!(
        open_kinds(&mut store, &ns),
        [AgentDisposition],
        "the request is no longer owed, so its agent's answer would be dropped"
    );
    let dispositions: i64 = store
        .connection
        .query_row("SELECT COUNT(*) FROM delivery_dispositions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(dispositions, 0, "a dismiss recorded a disposition");
    let doctor = store
        .transaction(|tx| tx.attention_items_needing_the_person(&ns))
        .unwrap();
    assert!(doctor.is_empty(), "Doctor still reports it: {doctor:?}");

    // The same judgement again says nothing new.
    store
        .transaction(|tx| tx.flag_missing_disposition(&ns, &attempt, &plugin(40)))
        .unwrap();
    assert!(needs_you(&mut store, &ns).is_empty());

    // A send that failed is news the person has not read.
    store
        .transaction(|tx| {
            tx.flag_failed_settle(
                &ns,
                &attempt,
                LostSettle::FinalMessage,
                "the thread was stopped",
                &plugin(50),
            )
        })
        .unwrap();
    assert_eq!(
        needs_you(&mut store, &ns),
        cards,
        "a warning that says something new stayed dismissed"
    );
}

#[test]
fn a_reworded_warning_shows_again() {
    let (mut store, ns) = fixture();
    seed_unanswered(&mut store, &ns, true);
    open(&mut store, &ns, "card", 1_000);
    assert!(dismiss(&mut store, &ns, "card", 2_000));
    open(&mut store, &ns, "card", 3_000);
    assert!(
        needs_you(&mut store, &ns).is_empty(),
        "the same words brought the card back"
    );

    open_saying(
        &mut store,
        &ns,
        "card",
        "This coordination was resolved blocked.",
        4_000,
    );
    assert_eq!(
        needs_you(&mut store, &ns),
        ["card"],
        "a warning that turned into a decision stayed dismissed"
    );
}

#[test]
fn a_dismissed_card_returns_when_its_source_closes_it_and_raises_it_again() {
    let (mut store, ns) = fixture();
    seed_unanswered(&mut store, &ns, true);
    open(&mut store, &ns, "card", 20);
    assert_eq!(needs_you(&mut store, &ns), ["card"]);
    assert!(dismiss(&mut store, &ns, "card", 22));
    assert!(needs_you(&mut store, &ns).is_empty());

    open(&mut store, &ns, "card", 30);
    assert!(
        needs_you(&mut store, &ns).is_empty(),
        "the source repeating itself brought the card back"
    );
    assert_eq!(open_kinds(&mut store, &ns), [Coordination]);

    store
        .transaction(|tx| {
            tx.resolve_attention_source(&ns, Coordination, "coordination", &plugin(40))
        })
        .unwrap();
    open(&mut store, &ns, "card", 50);
    assert_eq!(
        needs_you(&mut store, &ns),
        ["card"],
        "a new warning from the same source stayed hidden"
    );
}

#[test]
fn an_agent_waiting_in_its_pane_can_be_dismissed_and_unknown_cards_are_ignored() {
    let (mut store, ns) = fixture();
    seed_unanswered(&mut store, &ns, true);
    let card = "agent-status-agent";
    assert!(dismiss(&mut store, &ns, card, 150));
    let dismissals = store
        .transaction(|tx| tx.attention_dismissals(&ns))
        .unwrap();
    assert_eq!(dismissals.get(card).copied(), Some(150));
    assert!(!dismiss(&mut store, &ns, "agent-status-nobody", 201));
    assert!(!dismiss(&mut store, &ns, "no-such-card", 201));
}

#[test]
fn only_the_person_dismisses() {
    let (mut store, ns) = fixture();
    seed_unanswered(&mut store, &ns, true);
    open(&mut store, &ns, "card", 20);
    let refused = store.transaction(|tx| tx.dismiss_attention_item(&ns, "card", &plugin(21)));
    assert!(refused.is_err());
    assert_eq!(needs_you(&mut store, &ns), ["card"]);
}

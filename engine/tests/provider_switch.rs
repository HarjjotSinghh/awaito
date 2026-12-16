mod common;
use awaito_engine::{
    Access, Engine, SendArgs, StartArgs, Status,
    fake::{Call, FakeAdapter, FakeOptions},
};
use common::{Base, dyn_a, fake};
use serde_json::json;
use std::sync::Arc;

#[test]
fn same_id_across_providers() {
    let base = Base::new();
    let a = fake("alpha");
    let b = Arc::new(FakeAdapter::with(
        "beta",
        FakeOptions {
            sync: true,
            ..Default::default()
        },
    ));
    let e = Engine::new(base.store.clone(), vec![dyn_a(&a), dyn_a(&b)]).unwrap();
    let id = e
        .start(
            "alpha",
            &base.proj,
            "Initial goal\n\nAttached files (read them with your file tools):\n- PRIVATE_PATH",
            StartArgs::default().access(Access::Full),
        )
        .unwrap()
        .id;
    assert!(e.wait(&id, 5.0));
    let prev = e.view(&id).unwrap().record;
    e.store()
        .append(&id, json!({"kind":"tool_result","text":"PRIVATE_OUTPUT"}))
        .unwrap();
    e.store()
        .append(
            &id,
            json!({"kind":"text","text":"We decided to use SQLite"}),
        )
        .unwrap();
    let go = || {
        e.switch_provider(
            &id,
            "alpha",
            "beta",
            "Check the decision",
            &prev.updated_at,
            SendArgs::default().model("fake-large"),
        )
    };
    let record = go().unwrap();
    assert!(e.wait(&id, 5.0));
    assert_eq!(record.id, id);
    assert_ne!(record.session, prev.session);
    assert_eq!(record.project, prev.project);
    assert_eq!(record.access, Access::Supervised);
    assert_eq!(record.agent, "beta");
    assert!(go().is_err());
    let calls = b.calls();
    let Call::Start { prompt, model, .. } = &calls[0] else {
        panic!()
    };
    assert!(
        prompt.contains("Initial goal")
            && prompt.contains("SQLite")
            && prompt.ends_with("Check the decision")
    );
    assert!(!prompt.contains("PRIVATE_OUTPUT"));
    assert!(!prompt.contains("PRIVATE_PATH"));
    assert_eq!(model.as_deref(), Some("fake-large"));
    let events = e.events(&id, None, None).unwrap();
    let users: Vec<_> = events.iter().filter(|v| v["kind"] == "user").collect();
    assert_eq!(users.len(), 2);
    assert_eq!(users[1]["text"], "Check the decision");
    assert_eq!(e.store().all().len(), 1);
    e.send(&id, "next", SendArgs::default()).unwrap();
    assert!(e.wait(&id, 5.0));
    assert!(matches!(b.calls().last(),Some(Call::Send{prompt,..}) if prompt=="next"));
    e.switch_provider(
        &id,
        "beta",
        "alpha",
        "back",
        &e.view(&id).unwrap().record.updated_at,
        SendArgs::default(),
    )
    .unwrap();
    assert!(e.wait(&id, 5.0));
    assert_eq!(e.view(&id).unwrap().record.agent, "alpha");
    assert_eq!(e.view(&id).unwrap().record.status, Status::Idle);
}

#[test]
fn rejects_busy_and_unavailable_without_changing_history() {
    let base = Base::new();
    let a = fake("alpha");
    let b = Arc::new(FakeAdapter::with(
        "beta",
        FakeOptions {
            ok: false,
            ..Default::default()
        },
    ));
    let e = Engine::new(base.store.clone(), vec![dyn_a(&a), dyn_a(&b)]).unwrap();
    let id = e
        .start("alpha", &base.proj, "hello", StartArgs::default())
        .unwrap()
        .id;
    assert!(e.wait(&id, 5.0));
    let prev = e.view(&id).unwrap().record;
    let count = e.events(&id, None, None).unwrap().len();
    assert!(
        e.switch_provider(
            &id,
            "alpha",
            "beta",
            "try",
            &prev.updated_at,
            SendArgs::default()
        )
        .is_err()
    );
    assert_eq!(e.view(&id).unwrap().record, prev);
    let busy = e
        .store()
        .update(
            &id,
            awaito_engine::Patch {
                background_pending: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        e.switch_provider(
            &id,
            "alpha",
            "beta",
            "try",
            &busy.updated_at,
            SendArgs::default()
        )
        .unwrap_err()
        .code,
        awaito_engine::ErrorCode::Busy
    );
    assert_eq!(e.events(&id, None, None).unwrap().len(), count);
}

#[test]
fn refused_launch_leaves_original_provider_resumable() {
    use awaito_engine::{Adapter, AdapterError, Availability, Emit, RunSpec};
    struct Refuse;
    impl Adapter for Refuse {
        fn name(&self) -> &str {
            "reject"
        }
        fn capabilities(&self) -> serde_json::Value {
            json!({"version":1,"access":["supervised"]})
        }
        fn available(&self) -> Result<Availability, AdapterError> {
            fake("reject").available()
        }
        fn start(&self, _: RunSpec, emit: Emit) -> Result<(), AdapterError> {
            emit(json!({"kind":"text","text":"must not become history"}));
            Err(AdapterError::failed("launch refused"))
        }
        fn send(&self, _: RunSpec, _: Emit) -> Result<(), AdapterError> {
            unreachable!()
        }
        fn stop(&self, _: &str, _: Option<&str>) -> Result<bool, AdapterError> {
            Ok(false)
        }
    }
    let base = Base::new();
    let a = fake("alpha");
    let e = Engine::new(base.store.clone(), vec![dyn_a(&a), Arc::new(Refuse)]).unwrap();
    let id = e
        .start("alpha", &base.proj, "first", StartArgs::default())
        .unwrap()
        .id;
    assert!(e.wait(&id, 5.0));
    let before = e.view(&id).unwrap().record;
    let history = e.events(&id, None, None).unwrap();
    let error = e
        .switch_provider(
            &id,
            "alpha",
            "reject",
            "fails",
            &before.updated_at,
            SendArgs::default(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("launch refused"));
    assert_eq!(e.view(&id).unwrap().record, before);
    assert_eq!(e.events(&id, None, None).unwrap(), history);
    e.send(&id, "still here", SendArgs::default()).unwrap();
    assert!(e.wait(&id, 5.0));
    assert_eq!(e.view(&id).unwrap().record.session, before.session);
}

//! The engine re-exports the public items of `ductkit-supervisor`
//! (supervisor design, section 8.3). Each type of the engine must be the same type as the
//! supervisor's.

#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::any::TypeId;

#[test]
fn the_engine_re_exports_each_public_item_of_the_supervisor() {
    use ductkit_engine as e;
    use ductkit_supervisor as s;
    macro_rules! same {
        ($($t:ident),* $(,)?) => {
            $(assert_eq!(TypeId::of::<e::$t>(), TypeId::of::<s::$t>(), stringify!($t));)*
        };
    }
    same!(
        Action,
        Backoff,
        ChildContext,
        ChildFailure,
        ChildPath,
        ChildSpec,
        Escalation,
        FailureKind,
        FailureSummary,
        Lifetime,
        RestartLimit,
        Severity,
        ShutdownOrder,
        Stability,
        Supervisor,
        SupervisorConfig,
        SupervisorEvent,
    );
    assert_eq!(
        TypeId::of::<e::DynamicSupervisor<String>>(),
        TypeId::of::<s::DynamicSupervisor<String>>()
    );
    assert_eq!(
        TypeId::of::<e::ChildTemplate<String>>(),
        TypeId::of::<s::ChildTemplate<String>>()
    );
    assert_eq!(
        TypeId::of::<e::KeySet<String>>(),
        TypeId::of::<s::KeySet<String>>()
    );
    assert_eq!(
        TypeId::of::<dyn e::Classify>(),
        TypeId::of::<dyn s::Classify>()
    );
    // `Key` is a trait with a supertrait that is not object safe, so the test uses it as a
    // bound: a key type of the engine must be a key type of the supervisor.
    fn is_key<K: e::Key + s::Key>() -> TypeId {
        TypeId::of::<K>()
    }
    assert_eq!(is_key::<String>(), TypeId::of::<String>());
}

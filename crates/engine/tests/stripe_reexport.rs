//! The engine re-exports the Stripe types of `ductkit-stripe-client` (client design, section 3).
//! Each type of the engine must be the same type as the client's.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::any::TypeId;

#[test]
fn the_engine_re_exports_each_stripe_type_of_the_client() {
    use ductkit_engine as e;
    use ductkit_stripe_client as c;
    assert_eq!(TypeId::of::<e::ApiError>(), TypeId::of::<c::ApiError>());
    assert_eq!(
        TypeId::of::<e::ClientEvent>(),
        TypeId::of::<c::ClientEvent>()
    );
    assert_eq!(
        TypeId::of::<e::LimiterEvent>(),
        TypeId::of::<c::ratelimit::LimiterEvent>()
    );
    assert_eq!(
        TypeId::of::<e::ApiErrorKind>(),
        TypeId::of::<c::ApiErrorKind>()
    );
    assert_eq!(TypeId::of::<e::ErrorType>(), TypeId::of::<c::ErrorType>());
    assert_eq!(
        TypeId::of::<e::RateLimitReason>(),
        TypeId::of::<c::RateLimitReason>()
    );
    assert_eq!(
        TypeId::of::<dyn e::StripeApi>(),
        TypeId::of::<dyn c::StripeApi>()
    );
    assert_eq!(
        TypeId::of::<dyn e::StripeApiExt>(),
        TypeId::of::<dyn c::StripeApiExt>()
    );
    assert_eq!(
        TypeId::of::<e::StripeError>(),
        TypeId::of::<c::StripeError>()
    );
    assert_eq!(
        TypeId::of::<e::StripeRequest>(),
        TypeId::of::<c::StripeRequest>()
    );
    assert_eq!(
        TypeId::of::<e::StripeResponse>(),
        TypeId::of::<c::StripeResponse>()
    );
    assert_eq!(
        TypeId::of::<e::StripeTransportError>(),
        TypeId::of::<c::StripeTransportError>()
    );
}

/// The engine re-exports the items of `ductkit-observer` (observer design). Each item of the
/// engine must be the same type as the item of `ductkit-observer`.
#[test]
fn the_engine_re_exports_each_item_of_the_observer() {
    use ductkit_engine as e;
    use ductkit_observer as o;
    assert_eq!(TypeId::of::<e::Drain>(), TypeId::of::<o::Drain>());
    assert_eq!(TypeId::of::<e::Ignore>(), TypeId::of::<o::Ignore>());
    assert_eq!(
        TypeId::of::<e::Emitter<e::Event>>(),
        TypeId::of::<o::Emitter<e::Event>>()
    );
}

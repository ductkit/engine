//! The account's descriptor. An account is the platform's object: listed and retrieved
//! only by the platform, with no events of its own (its scope's `account.application.*`
//! events announce it).

use ductkit_stripe_schema::ApiVersion;

use crate::registry::{CursorRule, DeleteStyle, ListEndpoint, Object, ObjectType, TypeDescriptor};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::Account,
    object: "account",
    prefix: "acct_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/accounts/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/accounts",
        required: &[],
        created: true,
        lookups: &[],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[],
    filters: &[],
    filter,
    filter_value: |_, _| false,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[],
    // A disconnected account is gone from the list; its retrieve is `account_invalid`, which
    // the mock's account endpoints answer (calibration I.5).
    delete: DeleteStyle::NotFound,
    events: &[],
    scope_object: true,
};

fn filter(_view: &View, _o: &Object, param: &str, _value: &str) -> Option<bool> {
    panic!("account has no list filter {param:?}")
}

pub mod actions;
pub mod client;
pub mod describe;
pub mod discover;
pub mod error;
pub mod forward;
pub mod kinds;
pub mod logs;
pub mod relations;
pub mod shell;
pub mod usage;
pub mod watch;

use kube::{Api, Client, api::DynamicObject};

/// An untyped API for one kind, in a namespace where that applies.
pub fn dynamic(client: Client, kind: kinds::Kind, ns: &str) -> Api<DynamicObject> {
    let resource = kind.resource();
    match kind.info().namespaced && !ns.is_empty() {
        true => Api::namespaced_with(client, ns, &resource),
        false => Api::all_with(client, &resource),
    }
}

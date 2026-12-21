//! Finds every other resource the cluster serves, custom ones included, in two requests.

use super::kinds::{Info, Kind};
use kube::Client;
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

pub async fn discover(client: Client) -> Result<Vec<Kind>, kube::Error> {
    let (groups, core) =
        futures::try_join!(client.list_api_groups_aggregated(), client.list_core_api_versions_aggregated())?;
    let mut found: Vec<Kind> = vec![];
    for group in core.items.into_iter().chain(groups.items) {
        let name = group.metadata.and_then(|m| m.name).unwrap_or_default();
        // Versions come in the server's order of preference.
        for version in &group.versions {
            let v = version.version.as_deref().unwrap_or("");
            for r in &version.resources {
                let Some(plural) = r.resource.as_deref() else { continue };
                let can = |verb: &str| r.verbs.iter().any(|v| v == verb);
                let known = |k: &Kind| k.info().group == name && k.info().plural == plural;
                if !can("list") || !can("watch") || Kind::ALL.iter().any(known) || found.iter().any(known) {
                    continue;
                }
                let full = format!("{plural}.{name}");
                let taken = Kind::parse(plural).is_some() || found.iter().any(|k| k.info().title == plural);
                let singular = r.singular_resource.clone();
                let aliases = [full.clone()].into_iter().chain(r.short_names.iter().cloned()).chain(singular);
                found.push(intern(
                    if taken { &full } else { plural },
                    plural,
                    aliases.collect(),
                    &name,
                    v,
                    r.response_kind.as_ref().and_then(|k| k.kind.as_deref()).unwrap_or(""),
                    r.scope.as_deref() == Some("Namespaced"),
                ));
            }
        }
    }
    Ok(found)
}

/// Kinds are copied around freely, so their descriptions live forever. Each is stored once.
fn intern(
    title: &str,
    plural: &str,
    aliases: Vec<String>,
    group: &str,
    version: &str,
    api_kind: &str,
    namespaced: bool,
) -> Kind {
    static SEEN: LazyLock<Mutex<HashMap<String, &'static Info>>> = LazyLock::new(Default::default);
    let id = format!("{title}/{group}/{version}/{plural}/{api_kind}/{namespaced}/{}", aliases.join(","));
    let leak = |s: &str| -> &'static str { String::leak(s.into()) };
    Kind::Custom(SEEN.lock().unwrap().entry(id).or_insert_with(|| {
        Box::leak(Box::new(Info {
            title: leak(title),
            plural: leak(plural),
            aliases: Vec::leak(aliases.iter().map(|a| leak(a)).collect()),
            group: leak(group),
            version: leak(version),
            api_kind: leak(api_kind),
            namespaced,
            columns: &[],
        }))
    }))
}

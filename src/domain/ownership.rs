/// Prefer the managing controller. Older snapshots may omit the flag on a sole owner.
pub fn controller<T>(owners: &[T], flag: impl Fn(&T) -> Option<bool>) -> Option<&T> {
    match owners {
        [only] if flag(only).is_none() => Some(only),
        _ => owners.iter().find(|o| flag(o) == Some(true)),
    }
}

pub fn workload<'a>(kind: &'a str, name: &'a str, hash: &str) -> (&'a str, &'a str) {
    if kind == "ReplicaSet"
        && !hash.is_empty()
        && let Some(deployment) = name.strip_suffix(hash).and_then(|s| s.strip_suffix('-'))
        && !deployment.is_empty()
    {
        return ("Deployment", deployment);
    }
    (kind, name)
}

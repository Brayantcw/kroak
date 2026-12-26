//! Everything that changes the cluster lives here.

use super::{
    dynamic,
    error::{ResourceError, ResourceResult},
    kinds::Kind,
};
use crate::yaml;
use kube::{
    Client,
    api::{DeleteParams, Patch, PatchParams, PostParams, Preconditions, PropagationPolicy},
};
use serde_json::{Value, json};
use std::path::PathBuf;

/// One object, by name.
#[derive(Clone, Debug, PartialEq)]
pub struct Subject {
    pub kind: Kind,
    pub ns: String,
    pub name: String,
}

impl std::fmt::Display for Subject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ns = if self.ns.is_empty() { String::new() } else { format!("{}/", self.ns) };
        write!(f, "{} {ns}{}", self.kind.info().api_kind, self.name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Delete,
    Restart,
    Scale(u32),
}

pub async fn lookup_uid(client: Client, s: &Subject) -> ResourceResult<String> {
    dynamic(client, s.kind, &s.ns)
        .get_metadata(&s.name)
        .await?
        .metadata
        .uid
        .filter(|uid| !uid.is_empty())
        .ok_or_else(|| ResourceError::MissingUid(s.clone()))
}

fn deletion(uid: String) -> DeleteParams {
    DeleteParams {
        propagation_policy: Some(PropagationPolicy::Background),
        preconditions: Some(Preconditions { uid: Some(uid), resource_version: None }),
        ..Default::default()
    }
}

pub async fn perform(client: Client, s: Subject, uid: String, action: Action) -> ResourceResult<String> {
    let api = dynamic(client, s.kind, &s.ns);
    let params = PatchParams { field_manager: Some("kroak".into()), ..Default::default() };
    match action {
        Action::Delete => {
            let params = deletion(uid);
            api.delete(&s.name, &params).await?;
            Ok(format!("Deleting {s}"))
        }
        Action::Restart => {
            let now = jiff::Timestamp::now().to_string();
            let patch = json!({"metadata":{"uid":uid},"spec": {"template": {"metadata": {"annotations":
                {"kubectl.kubernetes.io/restartedAt": now}}}}});
            api.patch(&s.name, &params, &Patch::Merge(patch)).await?;
            Ok(format!("Restarting {s}"))
        }
        Action::Scale(n) => {
            let patch = json!({"metadata":{"uid":uid},"spec": {"replicas": n}});
            api.patch_scale(&s.name, &params, &Patch::Merge(patch)).await?;
            Ok(format!("Scaled {s} to {n}"))
        }
    }
}

/// An edit in progress. The draft is a private file that is removed when this is dropped.
#[derive(Debug)]
pub struct Edit {
    pub subject: Subject,
    original: Value,
    /// What the editor was first given.
    pub text: String,
    pub path: PathBuf,
}

impl Drop for Edit {
    fn drop(&mut self) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

pub async fn begin_edit(client: Client, subject: Subject, id: u64) -> ResourceResult<Edit> {
    let original = yaml::fetch(client, &subject).await?;
    let mut shown = original.clone();
    if let Some(m) = shown["metadata"].as_object_mut() {
        m.remove("managedFields");
    }
    let text = yaml::to_text(&shown)?;
    // If our YAML can't represent this object exactly, editing would corrupt it.
    if yaml::parse(&text)? != shown {
        return Err(ResourceError::LossyYaml(subject));
    }
    let dir = std::env::temp_dir().join(format!("kroak-{}-{id}", std::process::id()));
    let write = || -> std::io::Result<PathBuf> {
        use std::os::unix::fs::DirBuilderExt;
        // Only this user may enter: the object could be a Secret.
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let path = dir.join(format!("{}.yaml", subject.name.replace(['/', ':'], "_")));
        std::fs::write(&path, &text)?;
        Ok(path)
    };
    let path = write().map_err(ResourceError::WriteDraft)?;
    Ok(Edit { subject, original, text, path })
}

impl Edit {
    /// Reads the draft back. `None` means nothing changed.
    pub fn read(&self) -> ResourceResult<Option<Value>> {
        let text = std::fs::read_to_string(&self.path).map_err(ResourceError::ReadDraft)?;
        let before = yaml::parse(&self.text)?;
        let after = yaml::parse(&text)?;
        if before == after {
            return Ok(None);
        }
        for path in ["/apiVersion", "/kind", "/metadata/name", "/metadata/namespace"] {
            if before.pointer(path) != after.pointer(path) {
                return Err(ResourceError::ImmutableField(path[1..].replace('/', ".")));
            }
        }
        Ok(Some(after))
    }

    pub fn request(&self) -> EditRequest {
        EditRequest { subject: self.subject.clone(), original: self.original.clone() }
    }
}

pub struct EditRequest {
    subject: Subject,
    original: Value,
}

impl EditRequest {
    /// Sends the edited object, or only validates it when `dry_run` is set.
    ///
    /// The update names the version that was edited, so the server rejects it if
    /// the object moved on. Status changes constantly, so those alone are retried;
    /// any other difference is someone else's change and is reported.
    pub async fn send(self, client: Client, mut edited: Value, dry_run: bool) -> ResourceResult<String> {
        let s = &self.subject;
        let api = dynamic(client, s.kind, &s.ns);
        let params = PostParams { dry_run, field_manager: Some("kroak".into()) };
        let mut version = self.original["metadata"]["resourceVersion"].clone();
        for _ in 0..5 {
            edited["metadata"]["resourceVersion"] = version;
            let object = serde_json::from_value(edited.clone())?;
            match api.replace(&s.name, &params, &object).await {
                Ok(_) => return Ok(format!("Updated {s}")),
                Err(kube::Error::Api(status)) if status.code == 409 => {
                    let live = api.get(&s.name).await?;
                    let live = serde_json::to_value(live)?;
                    if comparable(&live) != comparable(&self.original) {
                        return Err(ResourceError::EditConflict(self.subject));
                    }
                    version = live["metadata"]["resourceVersion"].clone();
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(ResourceError::RetryLimit(self.subject))
    }
}

/// The parts of an object that people edit.
fn comparable(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        for k in ["status", "kind", "apiVersion"] {
            o.remove(k);
        }
    }
    if let Some(m) = v["metadata"].as_object_mut() {
        for k in ["resourceVersion", "managedFields", "generation"] {
            m.remove(k);
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_requires_the_selected_uid_but_allows_status_updates() {
        let params = serde_json::to_value(deletion("pod-1".into())).unwrap();
        assert_eq!(params["preconditions"], json!({"uid":"pod-1"}));
    }

    #[test]
    fn only_status_changes_are_ignored() {
        let a = json!({"metadata": {"resourceVersion": "1"}, "spec": {"x": 1}, "status": {"ready": 0}});
        let b = json!({"metadata": {"resourceVersion": "2"}, "spec": {"x": 1}, "status": {"ready": 1}});
        let c = json!({"metadata": {"resourceVersion": "2"}, "spec": {"x": 2}});
        assert_eq!(comparable(&a), comparable(&b));
        assert_ne!(comparable(&a), comparable(&c));
    }
}

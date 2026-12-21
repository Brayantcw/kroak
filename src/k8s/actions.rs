//! Everything that changes the cluster lives here.

use super::{client::explain, dynamic, kinds::Kind};
use crate::yaml;
use kube::{
    Client,
    api::{DeleteParams, Patch, PatchParams, PostParams, PropagationPolicy},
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

pub async fn perform(client: Client, s: Subject, action: Action) -> Result<String, String> {
    let api = dynamic(client, s.kind, &s.ns);
    let params = PatchParams { field_manager: Some("kroak".into()), ..Default::default() };
    match action {
        Action::Delete => {
            let params = DeleteParams { propagation_policy: Some(PropagationPolicy::Background), ..Default::default() };
            api.delete(&s.name, &params).await.map_err(|e| explain(&e))?;
            Ok(format!("Deleting {s}"))
        }
        Action::Restart => {
            let now = jiff::Timestamp::now().to_string();
            let patch = json!({"spec": {"template": {"metadata": {"annotations":
                {"kubectl.kubernetes.io/restartedAt": now}}}}});
            api.patch(&s.name, &params, &Patch::Merge(patch)).await.map_err(|e| explain(&e))?;
            Ok(format!("Restarting {s}"))
        }
        Action::Scale(n) => {
            let patch = json!({"spec": {"replicas": n}});
            api.patch_scale(&s.name, &params, &Patch::Merge(patch)).await.map_err(|e| explain(&e))?;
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

pub async fn begin_edit(client: Client, subject: Subject, id: u64) -> Result<Edit, String> {
    let original = yaml::fetch(client, &subject).await?;
    let mut shown = original.clone();
    if let Some(m) = shown["metadata"].as_object_mut() {
        m.remove("managedFields");
    }
    let text = yaml::to_text(&shown)?;
    // If our YAML can't represent this object exactly, editing would corrupt it.
    if yaml::parse(&text)? != shown {
        return Err(format!("{subject} can't be converted to YAML and back safely, so it can't be edited here"));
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
    let path = write().map_err(|e| format!("could not write a temporary file: {e}"))?;
    Ok(Edit { subject, original, text, path })
}

impl Edit {
    /// Reads the draft back. `None` means nothing changed.
    pub fn read(&self) -> Result<Option<Value>, String> {
        let text = std::fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        let before = yaml::parse(&self.text)?;
        let after = yaml::parse(&text)?;
        if before == after {
            return Ok(None);
        }
        for path in ["/apiVersion", "/kind", "/metadata/name", "/metadata/namespace"] {
            if before.pointer(path) != after.pointer(path) {
                return Err(format!("{} can't be changed by an edit", path[1..].replace('/', ".")));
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
    pub async fn send(self, client: Client, mut edited: Value, dry_run: bool) -> Result<String, String> {
        let s = &self.subject;
        let api = dynamic(client, s.kind, &s.ns);
        let params = PostParams { dry_run, field_manager: Some("kroak".into()) };
        let mut version = self.original["metadata"]["resourceVersion"].clone();
        for _ in 0..5 {
            edited["metadata"]["resourceVersion"] = version;
            let object = serde_json::from_value(edited.clone()).map_err(|e| e.to_string())?;
            match api.replace(&s.name, &params, &object).await {
                Ok(_) => return Ok(format!("Updated {s}")),
                Err(kube::Error::Api(status)) if status.code == 409 => {
                    let live = api.get(&s.name).await.map_err(|e| explain(&e))?;
                    let live = serde_json::to_value(live).map_err(|e| e.to_string())?;
                    if comparable(&live) != comparable(&self.original) {
                        return Err(format!("{s} was changed by someone else since you opened it. Edit it again"));
                    }
                    version = live["metadata"]["resourceVersion"].clone();
                }
                Err(e) => return Err(explain(&e)),
            }
        }
        Err(format!("{s} is changing too quickly to update; try again"))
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
    fn only_status_changes_are_ignored() {
        let a = json!({"metadata": {"resourceVersion": "1"}, "spec": {"x": 1}, "status": {"ready": 0}});
        let b = json!({"metadata": {"resourceVersion": "2"}, "spec": {"x": 1}, "status": {"ready": 1}});
        let c = json!({"metadata": {"resourceVersion": "2"}, "spec": {"x": 2}});
        assert_eq!(comparable(&a), comparable(&b));
        assert_ne!(comparable(&a), comparable(&c));
    }
}

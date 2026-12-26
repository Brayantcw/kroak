//! Errors carried from resource operations to the presentation layer.

use super::{actions::Subject, client::explain};
use std::{error::Error, io};

pub type ResourceResult<T> = Result<T, ResourceError>;

#[derive(Debug, thiserror::Error)]
pub enum ResourceError {
    #[error("{}", explain(.0))]
    Kubernetes(#[from] kube::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    ParseYaml(#[source] Box<dyn Error + Send + Sync>),
    #[error("{0}")]
    RenderYaml(#[source] Box<dyn Error + Send + Sync>),
    #[error("No UID for {0}")]
    MissingUid(Subject),
    #[error("{0} has no pod selector")]
    MissingSelector(String),
    #[error("{0} can't be converted to YAML and back safely, so it can't be edited here")]
    LossyYaml(Subject),
    #[error("could not write a temporary file: {0}")]
    WriteDraft(#[source] io::Error),
    #[error("{0}")]
    ReadDraft(#[source] io::Error),
    #[error("{0} can't be changed by an edit")]
    ImmutableField(String),
    #[error("{0} was changed by someone else since you opened it. Edit it again")]
    EditConflict(Subject),
    #[error("{0} is changing too quickly to update; try again")]
    RetryLimit(Subject),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_status_survives_display_formatting() {
        for (code, message) in [(403, "access denied: denied"), (409, "denied")] {
            let status = serde_json::from_value(serde_json::json!({
                "status": "Failure", "reason": "Forbidden", "message": "denied", "code": code
            }))
            .unwrap();
            let error = ResourceError::from(kube::Error::Api(status));
            assert_eq!(error.to_string(), message);
            let source = error.source().unwrap().downcast_ref::<kube::Error>();
            assert!(matches!(source, Some(kube::Error::Api(status)) if status.code == code));
        }
    }

    #[test]
    fn invalid_yaml_keeps_the_parser_diagnostic() {
        let error = crate::yaml::parse("key: [").unwrap_err();
        assert!(matches!(error, ResourceError::ParseYaml(_)));
        assert_eq!(error.to_string(), error.source().unwrap().to_string());
    }
}

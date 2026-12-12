use serde::{Deserialize, Serialize};
use std::fmt;

/// An effect's fully qualified key: its spec's key as the namespace, then its name split at the
/// first period into resource and action. Written `namespace/resource.action`, leaving out missing
/// parts and their separators.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct QualifiedKey {
    pub namespace: Option<String>,
    pub resource: Option<String>,
    pub action: String,
}

impl QualifiedKey {
    /// A key with only an action.
    pub fn new(action: impl Into<String>) -> Self {
        QualifiedKey {
            namespace: None,
            resource: None,
            action: action.into(),
        }
    }

    /// Splits an effect name at its first period: `user.post` is resource `user`, action `post`;
    /// a name with no period is all action.
    pub fn parse(name: &str) -> Self {
        match name.split_once('.') {
            Some((resource, action)) => QualifiedKey::new(action).resource(resource),
            None => QualifiedKey::new(name),
        }
    }

    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    pub fn resource(mut self, resource: impl Into<String>) -> Self {
        self.resource = Some(resource.into());
        self
    }
}

impl fmt::Display for QualifiedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(namespace) = &self.namespace {
            write!(f, "{namespace}/")?;
        }
        if let Some(resource) = &self.resource {
            write!(f, "{resource}.")?;
        }
        f.write_str(&self.action)
    }
}

#[cfg(test)]
mod tests {
    use super::QualifiedKey;

    #[test]
    fn a_name_without_a_period_is_all_action() {
        let key = QualifiedKey::parse("ping");
        assert_eq!(key, QualifiedKey::new("ping"));
        assert_eq!(key.to_string(), "ping");
    }

    #[test]
    fn a_name_splits_at_its_first_period() {
        let key = QualifiedKey::parse("api.auth.sign-up");
        assert_eq!(key.resource.as_deref(), Some("api"));
        assert_eq!(key.action, "auth.sign-up");
        assert_eq!(key.to_string(), "api.auth.sign-up");
    }

    #[test]
    fn display_drops_missing_parts_and_their_separators() {
        assert_eq!(QualifiedKey::parse("user.post").to_string(), "user.post");
        assert_eq!(
            QualifiedKey::parse("user.post")
                .namespace("shop")
                .to_string(),
            "shop/user.post"
        );
        assert_eq!(
            QualifiedKey::parse("ping").namespace("shop").to_string(),
            "shop/ping"
        );
    }

    #[test]
    fn serializes_every_part() {
        let value = serde_json::to_value(QualifiedKey::parse("ping")).unwrap();
        assert_eq!(
            value,
            serde_json::json!({ "namespace": null, "resource": null, "action": "ping" })
        );
    }
}

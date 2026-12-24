//! The policy form a standard TDF manifest carries.
//!
//! A seal made through `OpenTdfService` writes its policy as
//! `{"uuid", "body": {"dataAttributes", "dissem"}}`, each attribute a
//! condition on a namespace and a name. The KAS evaluates the flat
//! [`Policy`] form, so this reads the standard form into it. Anything the
//! KAS has no rule for is refused, never skipped: a condition it ignored
//! would be a restriction the writer asked for and did not get.

use serde::Deserialize;

use super::KasError;
use crate::types::{Attribute, Policy};

/// The one operator a seal writes: the reader holds one of the listed values.
const ANY_LISTED_VALUE: &str = "in";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StandardPolicy {
    uuid: String,
    body: Body,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    #[serde(rename = "dataAttributes", default)]
    attributes: Option<Vec<Condition>>,
    #[serde(default)]
    dissem: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Condition {
    attribute: Identifier,
    operator: String,
    value: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identifier {
    namespace: String,
    name: String,
}

/// Whether a decoded policy document is in the standard form.
pub(super) fn is_standard(document: &serde_json::Value) -> bool {
    document.get("body").is_some()
}

/// Read a standard-form policy into the form the KAS evaluates.
pub(super) fn into_policy(document: serde_json::Value) -> Result<Policy, KasError> {
    let standard: StandardPolicy = serde_json::from_value(document)
        .map_err(|e| KasError::PolicyDecodeError(format!("standard policy: {e}")))?;

    let attributes = standard
        .body
        .attributes
        .unwrap_or_default()
        .into_iter()
        .map(|condition| {
            let Identifier { namespace, name } = condition.attribute;
            if condition.operator != ANY_LISTED_VALUE {
                return Err(KasError::PolicyDecodeError(format!(
                    "operator {} on {namespace}/{name} is not supported",
                    condition.operator
                )));
            }
            if namespace.is_empty() || name.is_empty() || condition.value.is_empty() {
                return Err(KasError::PolicyDecodeError(
                    "a condition needs a namespace, a name and a value".to_string(),
                ));
            }
            Ok(Attribute {
                attribute: format!("https://{namespace}/attr/{name}"),
                values: condition.value,
            })
        })
        .collect::<Result<Vec<_>, KasError>>()?;

    Ok(Policy {
        id: Some(standard.uuid),
        attributes,
        dissemination: standard.body.dissem.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkavo_test_macros::spec;
    use serde_json::json;

    fn condition(operator: &str) -> serde_json::Value {
        json!({
            "attribute": { "namespace": "arkavo.net", "name": "role" },
            "operator": operator,
            "value": ["admin", "auditor"]
        })
    }

    #[test]
    #[spec("TDF-014")]
    fn a_standard_policy_reads_as_the_attributes_it_requires() {
        let document = json!({
            "uuid": "p-1",
            "body": { "dataAttributes": [condition("in")], "dissem": ["did:key:z6Mk"] }
        });
        assert!(is_standard(&document));

        let policy = into_policy(document).unwrap();
        assert_eq!(policy.id.as_deref(), Some("p-1"));
        assert_eq!(policy.attributes.len(), 1);
        assert_eq!(
            policy.attributes[0].attribute,
            "https://arkavo.net/attr/role"
        );
        assert_eq!(policy.attributes[0].values, vec!["admin", "auditor"]);
        assert_eq!(policy.dissemination, vec!["did:key:z6Mk"]);
    }

    /// A seal with no attributes writes `null` for both lists.
    #[test]
    #[spec("TDF-014")]
    fn empty_lists_written_as_null_read_as_empty() {
        let policy = into_policy(json!({
            "uuid": "p-2",
            "body": { "dataAttributes": null, "dissem": null }
        }))
        .unwrap();
        assert_eq!(policy.attributes, vec![]);
        assert_eq!(policy.dissemination, Vec::<String>::new());
    }

    /// What the KAS cannot evaluate is refused: another operator, a
    /// combination of conditions, a validity window, a condition with no
    /// value.
    #[test]
    #[spec("TDF-014")]
    fn a_policy_the_kas_has_no_rule_for_is_refused() {
        let refused = [
            json!({ "uuid": "p", "body": { "dataAttributes": [condition("notIn")] } }),
            json!({ "uuid": "p", "body": { "dataAttributes": [
                { "type": "OR", "conditions": [condition("in")] }
            ] } }),
            json!({ "uuid": "p", "valid_to": "2030-01-01T00:00:00Z",
                    "body": { "dataAttributes": [condition("in")] } }),
            json!({ "uuid": "p", "body": { "dataAttributes": [{
                "attribute": { "namespace": "arkavo.net", "name": "role" },
                "operator": "in", "value": []
            }] } }),
            json!({ "uuid": "p", "body": { "dataAttributes": [{
                "attribute": { "namespace": "arkavo.net", "name": "role" },
                "operator": "present"
            }] } }),
        ];
        for document in refused {
            let shown = document.to_string();
            assert!(
                matches!(into_policy(document), Err(KasError::PolicyDecodeError(_))),
                "accepted {shown}"
            );
        }
    }
}

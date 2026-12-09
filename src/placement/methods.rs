use std::collections::BTreeMap;
use std::sync::OnceLock;

use crate::query::presentation::human;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::targets::Destination;

#[derive(Deserialize)]
struct Source {
    method: Vec<Method>,
}

#[derive(Deserialize)]
pub(super) struct Method {
    pub id: String,
    product: String,
    versions: String,
    backend: String,
    docs: String,
    steps: Vec<Step>,
    undo: Vec<String>,
    preconditions: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Step {
    r#do: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verify: Option<String>,
}

pub(super) fn load() -> Result<&'static BTreeMap<String, Method>, String> {
    static LIBRARY: OnceLock<Result<BTreeMap<String, Method>, String>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            let source: Source = toml::from_str(include_str!("../../rules/relocation.toml"))
                .map_err(|error| error.to_string())?;
            Ok(source
                .method
                .into_iter()
                .map(|method| (method.id.clone(), method))
                .collect())
        })
        .as_ref()
        .map_err(Clone::clone)
}

impl Method {
    pub fn json(&self, destination: Destination<'_>, needs: u64, bindings: &Value) -> Value {
        let mut steps = vec![json!({
            "do": "Recheck the destination volume GUID and free space before any writes.",
            "verify": "The currently connected volume must match the target GUID and have enough free space.",
            "required_free": needs,
        })];
        steps.extend(self.steps.iter().map(|step| json!(step)));
        let mut preconditions = self.preconditions.clone();
        if let Some(warning) = destination.drive.and_then(super::targets::acl_warning) {
            preconditions.push(warning);
        }
        if destination.has_stale_health() {
            preconditions.push(
                "Re-read device health with an elevated tsa drives before writing.".to_owned(),
            );
        }
        if let Some(used) = destination
            .drive
            .map(|drive| drive.size.saturating_sub(drive.free))
            .filter(|used| *used >= 1 << 30)
        {
            preconditions.push(format!(
                "Confirm the intended use of the destination, which already holds {}.",
                human(used)
            ));
        }
        json!({
            "id": self.id, "product": self.product, "versions": self.versions, "backend": self.backend,
            "docs": self.docs, "bindings": bindings, "steps": steps, "undo": self.undo, "preconditions": preconditions,
        })
    }
}

use serde_json::{json, Map, Value};

use crate::placement::Report;

use super::Error;

pub(super) fn candidates(report: &Report, requested: Option<&str>) -> Vec<Value> {
    let mut candidates: Vec<_> = report.candidates.iter().map(candidate).collect();
    if candidates.is_empty() {
        if let Some(letter) = requested {
            candidates.push(json!({"letter": letter, "volume_guid": null, "free": null}));
        }
    }
    candidates
}

fn candidate(drive: &Value) -> Value {
    let mut value = json!({
        "letter": drive["letter"], "volume_guid": drive["volume_guid"], "free": drive["free"],
        "free_h": drive["free_h"], "detachable": drive["detachable"], "model": drive["model"],
        "media": drive["media"], "bus": drive["bus"], "filesystem": drive["filesystem"], "health": drive["health"],
        "rotation_rpm": drive["rotation_rpm"], "suitability": drive["suitability"],
        "blocked_reason": drive["blocked_reason"],
        "device_info_observed_at": drive["device_info_observed_at"], "device_info_age_s": drive["device_info_age_s"],
    });
    if let Some(warning) = drive.get("warning") {
        value["warning"] = warning.clone();
    }
    value
}

pub(super) fn compact_candidates(candidates: &mut [Value]) {
    for target in candidates {
        target.as_object_mut().unwrap().retain(|key, value| {
            !value.is_null() && !matches!(key.as_str(), "health" | "model" | "suitability")
        });
    }
}

pub(super) fn row(section: &str, item: &Value) -> Value {
    let subject = item.get("subject").unwrap_or(item);
    let recommendation = match section {
        "kept" => json!("keep_on_ssd"),
        "observations" => json!("observe"),
        _ => item["recommendation"].clone(),
    };
    let mut value = json!({
        "id": item["id"], "path": subject["path"], "allocated": subject["allocated"],
        "allocated_h": subject["allocated_h"], "recommendation": recommendation,
    });
    if let Some(plan) = item.get("if_yes") {
        value["question"] = item["question"].clone();
        value["if_yes"] = json!({
            "method": plan["method"]["id"], "target": plan["target"]["letter"],
            "frees_on_source": plan["frees_on_source"],
        });
    } else if let Some(bytes) = item.get("frees_on_source") {
        value["frees_on_source"] = bytes.clone();
        if let Some(method) = item.pointer("/method/id") {
            value["method"] = method.clone();
        }
        if let Some(letter) = item.pointer("/target/letter") {
            value["target"] = letter.clone();
        }
    }
    if let Some(reason) = item.get("review_blocked_reason") {
        value["review_blocked_reason"] = reason.clone();
        value["question"] = item["question"].clone();
    }
    for key in ["kind", "excludes", "activity", "coverage_note"] {
        if let Some(field) = item.get(key) {
            value[key] = field.clone();
        }
    }
    if item["requires_review"] == true && item.get("if_yes").is_none() {
        value["requires_review"] = json!(true);
    }
    if item["blocked"] == true {
        value["blocked"] = json!(true);
    }
    if let Some(clues) = clues(section, item, subject) {
        value["clues"] = json!(clues);
    }
    value
}

fn clues(section: &str, item: &Value, subject: &Value) -> Option<String> {
    if let Some(clues) = item["clues"].as_str() {
        return Some(clues.to_owned());
    }
    let evidence = &item["evidence"];
    if let Some(extensions) = evidence["top_extensions"].as_array() {
        let mut parts: Vec<_> = extensions
            .iter()
            .filter_map(|ext| {
                let name = ext["extension"].as_str()?;
                let percent = ext["share_of_allocated_percent"].as_u64()?;
                // Leave long or unusual suffixes to the detailed evidence.
                (name.len() <= 12).then(|| {
                    format!(
                        "{} {percent}%",
                        if name.is_empty() { "no ext" } else { name }
                    )
                })
            })
            .collect();
        if let Some(files) = evidence["file_count"].as_u64() {
            parts.push(format!("{files} files"));
        }
        if let Some(newest) = evidence["newest_modified_age_days"].as_u64() {
            let oldest = evidence["oldest_modified_age_days"]
                .as_u64()
                .unwrap_or(newest);
            parts.push(if newest == oldest {
                format!("modified {newest}d ago")
            } else {
                format!("modified {newest}–{oldest}d ago")
            });
        }
        return Some(parts.join(", "));
    }
    if section == "observations" {
        if let Some(projects) = item["detail"]["projects"].as_u64() {
            return Some(format!("{projects} projects"));
        }
        if let Some(age) = item["age_days"].as_u64() {
            return Some(format!("modified {age}d ago"));
        }
    }
    let rule = evidence["rule"].as_str();
    let source_age = evidence["source_age_days"].as_u64();
    let mut parts = Vec::new();
    if let Some(rule) = rule {
        parts.push(rule.to_owned());
    }
    if let Some(files) = subject["files"].as_u64() {
        parts.push(format!("{files} files"));
    }
    if let Some(age) = source_age {
        parts.push(format!("source modified {age}d ago"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

pub(super) fn detail(
    report: &Report,
    candidates: Vec<Value>,
    id: &str,
    path: &Value,
) -> Result<(Value, Map<String, Value>), Error> {
    let (section, mut item) = [("work", &report.work), ("kept", &report.kept), ("observations", &report.observations)]
        .into_iter().find_map(|(section, rows)| rows.iter().find(|row| row["id"] == id).cloned().map(|row| (section, row)))
        .ok_or_else(|| Error::new("ITEM_NOT_FOUND",
            format!("Placement item {id} was not found in this plan."),
            "Repeat the placement query with the same path, --min-size, --target and exclusions, then copy an item ID from that response."))?;

    let mut methods = Map::new();
    let mut targets = Map::new();
    normalize(&mut item, &mut methods, &mut targets);
    if let Some(plan) = item.get_mut("if_yes") {
        normalize(plan, &mut methods, &mut targets);
    }
    if let Some(alternatives) = item.get_mut("alternatives").and_then(Value::as_array_mut) {
        for alternative in alternatives {
            normalize(alternative, &mut methods, &mut targets);
        }
    }
    for target in candidates {
        if let Some(previous) = target["letter"]
            .as_str()
            .and_then(|letter| targets.get_mut(letter))
        {
            *previous = target;
        }
    }
    let data = json!({"path": path, "section": section, "item": item, "churn": report.churn});
    let fields = Map::from_iter([
        ("methods".to_owned(), Value::Object(methods)),
        (
            "target_candidates".to_owned(),
            Value::Array(targets.into_values().collect()),
        ),
    ]);
    Ok((data, fields))
}

fn normalize(plan: &mut Value, methods: &mut Map<String, Value>, targets: &mut Map<String, Value>) {
    if let Some(letter) = plan
        .pointer("/target/letter")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        targets
            .entry(&letter)
            .or_insert_with(|| plan["target"].clone());
        plan["target"] = json!(letter);
    }
    let Some(mut method) = plan
        .get("method")
        .filter(|value| value.is_object())
        .cloned()
    else {
        return;
    };
    let fields = method.as_object_mut().unwrap();
    let Some(Value::String(id)) = fields.remove("id") else {
        return;
    };
    if let Some(bindings) = fields.remove("bindings") {
        plan["bindings"] = bindings;
    }
    if fields.get("steps").is_none() {
        let step: Map<_, _> = ["do", "command", "command_template"]
            .into_iter()
            .filter_map(|key| fields.remove(key).map(|value| (key.to_owned(), value)))
            .collect();
        if !step.is_empty() {
            fields.insert("steps".into(), json!([step]));
        }
    }
    if let Some(steps) = fields.get_mut("steps").and_then(Value::as_array_mut) {
        for step in steps {
            if let Some(step) = step.as_object_mut() {
                step.remove("required_free");
            }
        }
    }
    methods.entry(&id).or_insert(method);
    plan["method"] = json!(id);
}

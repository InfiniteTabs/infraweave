//! How a stack differs from the newest version on its track, in what its deployments see. A
//! difference is reported, not refused.

use std::collections::BTreeMap;

use env_defs::{ModuleResp, StackModule, TfOutput, TfVariable};
use serde_json::Value;

pub fn stack_differences(previous: &ModuleResp, next: &ModuleResp) -> Vec<String> {
    let mut differences = Vec::new();
    inputs(&previous.tf_variables, &next.tf_variables, &mut differences);
    outputs(&previous.tf_outputs, &next.tf_outputs, &mut differences);
    modules(
        previous.stack_data.as_ref().map(|data| &data.modules[..]),
        next.stack_data.as_ref().map(|data| &data.modules[..]),
        &mut differences,
    );
    providers(previous, next, &mut differences);
    if previous.cpu != next.cpu {
        differences.push(format!("cpu: {} → {}", previous.cpu, next.cpu));
    }
    if previous.memory != next.memory {
        differences.push(format!("memory: {} → {}", previous.memory, next.memory));
    }
    differences
}

pub fn stack_comparison(previous: &ModuleResp, next: &ModuleResp) -> String {
    let differences = stack_differences(previous, next);
    if differences.is_empty() {
        return format!(
            "{} {} is identical to {}, the newest on {}: the same inputs, outputs, modules \
             and providers.",
            next.module, next.version, previous.version, previous.track
        );
    }
    let mut report = format!(
        "{} {} differs from {}, the newest on {}, in what its deployments see:",
        next.module, next.version, previous.version, previous.track
    );
    for difference in differences {
        report.push_str("\n  - ");
        report.push_str(&difference);
    }
    report
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn shown_default(default: &Option<Value>) -> String {
    default
        .as_ref()
        .map(shown)
        .unwrap_or_else(|| "none (required)".to_string())
}

fn inputs(previous: &[TfVariable], next: &[TfVariable], differences: &mut Vec<String>) {
    let before: BTreeMap<&str, &TfVariable> =
        previous.iter().map(|v| (v.name.as_str(), v)).collect();
    let after: BTreeMap<&str, &TfVariable> = next.iter().map(|v| (v.name.as_str(), v)).collect();
    for (name, old) in &before {
        let Some(new) = after.get(name) else {
            differences.push(format!("input `{name}` removed"));
            continue;
        };
        if old._type != new._type {
            differences.push(format!(
                "input `{name}`: type {} → {}",
                shown(&old._type),
                shown(&new._type)
            ));
        }
        if old.default != new.default {
            differences.push(format!(
                "input `{name}`: default {} → {}",
                shown_default(&old.default),
                shown_default(&new.default)
            ));
        }
        if old.nullable != new.nullable {
            differences.push(format!(
                "input `{name}`: nullable {} → {}",
                old.nullable, new.nullable
            ));
        }
        if old.sensitive != new.sensitive {
            differences.push(format!(
                "input `{name}`: sensitive {} → {}",
                old.sensitive, new.sensitive
            ));
        }
        if old.description != new.description {
            differences.push(format!("input `{name}`: description changed"));
        }
    }
    for (name, new) in &after {
        if !before.contains_key(name) {
            let required = if new.default.is_none() {
                ", required"
            } else {
                ""
            };
            differences.push(format!("input `{name}` added{required}"));
        }
    }
}

fn outputs(previous: &[TfOutput], next: &[TfOutput], differences: &mut Vec<String>) {
    let before: BTreeMap<&str, &TfOutput> = previous.iter().map(|o| (o.name.as_str(), o)).collect();
    let after: BTreeMap<&str, &TfOutput> = next.iter().map(|o| (o.name.as_str(), o)).collect();
    for (name, old) in &before {
        let Some(new) = after.get(name) else {
            differences.push(format!("output `{name}` removed"));
            continue;
        };
        if old.value != new.value {
            differences.push(format!("output `{name}`: {} → {}", old.value, new.value));
        }
        if old.sensitive.unwrap_or(false) != new.sensitive.unwrap_or(false) {
            differences.push(format!(
                "output `{name}`: sensitive {} → {}",
                old.sensitive.unwrap_or(false),
                new.sensitive.unwrap_or(false)
            ));
        }
        if old.description != new.description {
            differences.push(format!("output `{name}`: description changed"));
        }
    }
    for name in after.keys() {
        if !before.contains_key(name) {
            differences.push(format!("output `{name}` added"));
        }
    }
}

fn called(module: &StackModule) -> String {
    match &module.source {
        Some(source) => source.clone(),
        None => format!("{} {}", module.module, module.version),
    }
}

/// By label where both versions record labels; by module where an older claims stack does not.
fn modules(
    previous: Option<&[StackModule]>,
    next: Option<&[StackModule]>,
    differences: &mut Vec<String>,
) {
    let previous = previous.unwrap_or_default();
    let next = next.unwrap_or_default();
    let labelled = previous
        .iter()
        .chain(next)
        .all(|module| module.path.is_some());

    if labelled {
        let label = |module: &StackModule| module.path.clone().unwrap_or_default();
        let before: BTreeMap<String, &StackModule> =
            previous.iter().map(|m| (label(m), m)).collect();
        let after: BTreeMap<String, &StackModule> = next.iter().map(|m| (label(m), m)).collect();
        for (label, old) in &before {
            match after.get(label) {
                None => differences.push(format!("module `{label}` ({}) removed", called(old))),
                Some(new) if called(old) != called(new) => differences.push(format!(
                    "module `{label}`: {} → {}",
                    called(old),
                    called(new)
                )),
                Some(new)
                    if old.digest.is_some() && new.digest.is_some() && old.digest != new.digest =>
                {
                    differences.push(format!(
                        "module `{label}`: {} is not what it was: {} → {}",
                        called(new),
                        old.digest.as_deref().unwrap_or_default(),
                        new.digest.as_deref().unwrap_or_default()
                    ))
                }
                Some(_) => {}
            }
        }
        for (label, new) in &after {
            if !before.contains_key(label) {
                differences.push(format!("module `{label}` ({}) added", called(new)));
            }
        }
        return;
    }

    let by_module = |modules: &[StackModule]| {
        let mut called: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for module in modules {
            called
                .entry(
                    module
                        .source
                        .clone()
                        .unwrap_or_else(|| module.module.clone()),
                )
                .or_default()
                .push(module.version.clone());
        }
        for versions in called.values_mut() {
            versions.sort();
        }
        called
    };
    let before = by_module(previous);
    let after = by_module(next);
    for (module, old) in &before {
        match after.get(module) {
            None => differences.push(format!("module {module} ({}) removed", old.join(", "))),
            Some(new) if new != old => differences.push(format!(
                "module {module}: {} → {}",
                old.join(", "),
                new.join(", ")
            )),
            Some(_) => {}
        }
    }
    for (module, new) in &after {
        if !before.contains_key(module) {
            differences.push(format!("module {module} ({}) added", new.join(", ")));
        }
    }
}

fn providers(previous: &ModuleResp, next: &ModuleResp, differences: &mut Vec<String>) {
    let locked = |module: &ModuleResp| -> BTreeMap<String, String> {
        module
            .tf_lock_providers
            .iter()
            .map(|p| (p.source.clone(), p.version.clone()))
            .collect()
    };
    let before = locked(previous);
    let after = locked(next);
    for (source, old) in &before {
        match after.get(source) {
            None => differences.push(format!("provider {source} {old} no longer locked")),
            Some(new) if new != old => {
                differences.push(format!("provider {source}: {old} → {new}"))
            }
            Some(_) => {}
        }
    }
    for (source, new) in &after {
        if !before.contains_key(source) {
            differences.push(format!("provider {source} {new} added"));
        }
    }
}

#[cfg(test)]
mod tests {
    use env_defs::{ModuleStackData, TfLockProvider};
    use serde_json::json;

    use super::*;

    fn variable(name: &str, default: Option<Value>) -> TfVariable {
        TfVariable {
            name: name.to_string(),
            _type: json!("string"),
            default,
            description: format!("The {name}"),
            nullable: false,
            sensitive: false,
        }
    }

    fn call(label: Option<&str>, module: &str, version: &str) -> StackModule {
        StackModule {
            module: module.to_string(),
            version: version.to_string(),
            s3_key: String::new(),
            track: "dev".to_string(),
            source: None,
            digest: None,
            path: label.map(str::to_string),
        }
    }

    fn stack(version: &str, calls: Vec<StackModule>) -> ModuleResp {
        ModuleResp {
            module: "site".to_string(),
            module_name: "Site".to_string(),
            module_type: "stack".to_string(),
            track: "dev".to_string(),
            version: version.to_string(),
            tf_variables: vec![
                variable("bucket__bucket_name", None),
                variable("bucket__force_destroy", Some(json!(false))),
            ],
            tf_outputs: vec![TfOutput {
                name: "bucket__bucket_arn".to_string(),
                value: "module.bucket.bucket_arn".to_string(),
                description: String::new(),
                sensitive: None,
            }],
            tf_lock_providers: vec![TfLockProvider {
                source: "registry.opentofu.org/hashicorp/aws".to_string(),
                version: "6.1.0".to_string(),
            }],
            stack_data: Some(ModuleStackData { modules: calls }),
            cpu: "1024".to_string(),
            memory: "2048".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_converted_stack_is_identical_to_the_claims_it_came_from() {
        // Published from claims before they recorded labels, and converted.
        let claims = stack("1.2.3-dev", vec![call(None, "s3bucket", "0.1.2-dev")]);
        let converted = stack(
            "1.2.4-dev",
            vec![call(Some("bucket"), "s3bucket", "0.1.2-dev")],
        );

        assert!(stack_differences(&claims, &converted).is_empty());
        let report = stack_comparison(&claims, &converted);
        assert!(
            report.starts_with("site 1.2.4-dev is identical to 1.2.3-dev, the newest on dev"),
            "{report}"
        );
    }

    #[test]
    fn what_deployments_see_differently_is_listed() {
        let previous = stack(
            "1.2.3-dev",
            vec![
                call(Some("bucket"), "s3bucket", "0.1.2-dev"),
                call(Some("role"), "iamrole", "0.1.0-dev"),
            ],
        );
        let mut next = stack(
            "1.2.4-dev",
            vec![
                call(Some("bucket"), "s3bucket", "0.1.3-dev"),
                call(Some("dns"), "route53record", "0.2.0-dev"),
            ],
        );
        next.tf_variables[1].default = Some(json!(true));
        next.tf_variables.push(variable("dns__zone_name", None));
        next.tf_outputs.clear();
        next.tf_lock_providers[0].version = "6.5.0".to_string();
        next.memory = "4096".to_string();

        assert_eq!(
            stack_differences(&previous, &next),
            vec![
                "input `bucket__force_destroy`: default false → true",
                "input `dns__zone_name` added, required",
                "output `bucket__bucket_arn` removed",
                "module `bucket`: s3bucket 0.1.2-dev → s3bucket 0.1.3-dev",
                "module `role` (iamrole 0.1.0-dev) removed",
                "module `dns` (route53record 0.2.0-dev) added",
                "provider registry.opentofu.org/hashicorp/aws: 6.1.0 → 6.5.0",
                "memory: 2048 → 4096",
            ]
        );
        let report = stack_comparison(&previous, &next);
        assert!(
            report.starts_with("site 1.2.4-dev differs from 1.2.3-dev, the newest on dev"),
            "{report}"
        );
        assert!(report.contains("\n  - memory: 2048 → 4096"), "{report}");
    }

    #[test]
    fn a_module_moved_to_another_label_is_a_different_call() {
        // A new label is a new address: what was under the old one would be destroyed.
        let previous = stack("1.0.0", vec![call(Some("bucket"), "s3bucket", "0.1.2")]);
        let next = stack("1.0.1", vec![call(Some("site"), "s3bucket", "0.1.2")]);
        assert_eq!(
            stack_differences(&previous, &next),
            vec![
                "module `bucket` (s3bucket 0.1.2) removed",
                "module `site` (s3bucket 0.1.2) added",
            ]
        );
    }
}

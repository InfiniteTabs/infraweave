//! The conventional file layout of a module (`main.tf`, `variables.tf`, `outputs.tf`, ...) and
//! [`organize`], which moves blocks into it through `hcl-edit` so they arrive exactly as written.
//! OpenTofu does not require the layout; a module that ignores it composes and publishes the same.

use std::collections::BTreeMap;
use std::str::FromStr;

use hcl::edit::structure::{Body, Structure};
use hcl::edit::Decorate;

use crate::{edit::EditError, parse::SourceFile};

/// The file a top-level block belongs in.
pub fn conventional_file(identifier: &str) -> &'static str {
    match identifier {
        "variable" => "variables.tf",
        "output" => "outputs.tf",
        "locals" => "locals.tf",
        "terraform" => "versions.tf",
        "provider" => "providers.tf",
        // What the module looks up rather than creates, kept apart from the work.
        "data" => "data.tf",
        _ => "main.tf",
    }
}

/// The order the conventional files are listed in: reading order.
const CONVENTIONAL_ORDER: [&str; 7] = [
    "main.tf",
    "data.tf",
    "variables.tf",
    "locals.tf",
    "outputs.tf",
    "providers.tf",
    "versions.tf",
];

/// Moves every block of the root `.tf` files into the file its kind belongs in, returning the
/// whole file set. Emptied non-conventional files are dropped; a parse failure moves nothing.
pub fn organize(files: &[SourceFile]) -> Result<Vec<SourceFile>, EditError> {
    let mut parsed: Vec<(String, Body)> = Vec::new();
    let mut untouched: Vec<SourceFile> = Vec::new();

    for file in files {
        if !is_root_tf(&file.name) {
            untouched.push(file.clone());
            continue;
        }
        let body = Body::from_str(&file.contents).map_err(|e| EditError::Parse {
            message: format!("{}: {e}", file.name),
        })?;
        parsed.push((file.name.clone(), body));
    }

    // Existing files keep their place until proven empty, so organizing twice changes nothing.
    let mut destinations: BTreeMap<String, Destination> = parsed
        .iter()
        .map(|(name, _)| (name.clone(), Destination::default()))
        .collect();

    for (name, body) in parsed {
        for structure in body.into_iter() {
            let target = match block_identifier(&structure) {
                Some(identifier) => conventional_file(identifier).to_string(),
                // A stray top-level attribute is reported elsewhere; moving it would hide it.
                None => name.clone(),
            };

            let (kept, travelling) = split_prefix(&structure);
            if target != name && !kept.is_empty() {
                destinations
                    .entry(name.clone())
                    .or_default()
                    .kept
                    .push_str(&kept);
            }

            let mut structure = structure;
            let prefix = if target == name {
                kept + &travelling
            } else {
                travelling
            };
            structure.decor_mut().set_prefix(prefix);
            destinations
                .entry(target)
                .or_default()
                .structures
                .push(structure);
        }
    }

    let mut organized: Vec<SourceFile> = destinations
        .into_iter()
        .filter_map(|(name, destination)| {
            let contents = destination.render();
            if contents.is_empty() && !CONVENTIONAL_ORDER.contains(&name.as_str()) {
                return None;
            }
            Some(SourceFile::new(name, contents))
        })
        .collect();

    organized.sort_by_key(|file| rank(&file.name));
    organized.extend(untouched);
    Ok(organized)
}

/// A subdirectory holds a vendored module or a submodule, which is a module of its own.
fn is_root_tf(name: &str) -> bool {
    name.ends_with(".tf") && !name.contains('/')
}

/// One file being assembled.
#[derive(Default)]
struct Destination {
    /// Comments left behind by blocks that moved out.
    kept: String,
    structures: Vec<Structure>,
}

impl Destination {
    fn render(self) -> String {
        let mut body = Body::new();
        for (index, mut structure) in self.structures.into_iter().enumerate() {
            // One blank line between blocks, however their old neighbours were spaced.
            if index > 0 {
                let prefix = structure
                    .decor()
                    .prefix()
                    .map(|raw| raw.to_string())
                    .unwrap_or_default();
                structure.decor_mut().set_prefix(format!("\n{prefix}"));
            }
            body.push(structure);
        }

        let rendered = body.to_string();
        if self.kept.is_empty() {
            return rendered;
        }
        format!("{}{}", self.kept, rendered)
    }
}

/// Splits what sits above a block into the file's part and the block's: a comment immediately
/// above travels with the block; one set off by a blank line (a header, a licence) stays.
fn split_prefix(structure: &Structure) -> (String, String) {
    let prefix = structure
        .decor()
        .prefix()
        .map(|raw| raw.to_string())
        .unwrap_or_default();
    // Leading blank lines are spacing from the block above, not content.
    let trimmed = prefix.trim_start_matches(['\n', '\r', ' ', '\t']);
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }

    match trimmed.rfind("\n\n") {
        Some(split) => {
            let (kept, travelling) = trimmed.split_at(split + 2);
            (kept.to_string(), travelling.to_string())
        }
        None => (String::new(), trimmed.to_string()),
    }
}

fn block_identifier(structure: &Structure) -> Option<&str> {
    match structure {
        Structure::Block(block) => Some(block.ident.as_str()),
        Structure::Attribute(_) => None,
    }
}

/// Conventional files first, in reading order, then everything else by name.
fn rank(name: &str) -> (usize, String) {
    match CONVENTIONAL_ORDER.iter().position(|known| *known == name) {
        Some(index) => (index, String::new()),
        None => (CONVENTIONAL_ORDER.len(), name.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn organize_files(files: &[(&str, &str)]) -> Vec<(String, String)> {
        let sources: Vec<SourceFile> = files
            .iter()
            .map(|(name, contents)| SourceFile::new(*name, *contents))
            .collect();
        organize(&sources)
            .expect("organizes")
            .into_iter()
            .map(|file| (file.name, file.contents))
            .collect()
    }

    #[test]
    fn each_kind_goes_to_its_own_file() {
        let organized = organize_files(&[(
            "main.tf",
            r#"variable "name" {
  type = string
}

module "eks" {
  source = "infraweave::dev/eks"
}

locals {
  prefix = "x"
}

output "arn" {
  value = module.eks.arn
}
"#,
        )]);

        assert_eq!(
            organized
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["main.tf", "variables.tf", "locals.tf", "outputs.tf"]
        );
        assert_eq!(
            organized[0].1,
            "module \"eks\" {\n  source = \"infraweave::dev/eks\"\n}\n"
        );
        assert_eq!(organized[1].1, "variable \"name\" {\n  type = string\n}\n");
        assert_eq!(organized[2].1, "locals {\n  prefix = \"x\"\n}\n");
        assert_eq!(
            organized[3].1,
            "output \"arn\" {\n  value = module.eks.arn\n}\n"
        );
    }

    #[test]
    fn a_comment_above_a_block_travels_with_it() {
        let organized = organize_files(&[(
            "main.tf",
            "module \"eks\" {\n  source = \"infraweave::dev/eks\"\n}\n\n# The name everything is prefixed with.\nvariable \"name\" {\n  type = string\n}\n",
        )]);

        let variables = &organized
            .iter()
            .find(|(name, _)| name == "variables.tf")
            .expect("variables.tf")
            .1;
        assert_eq!(
            variables,
            "# The name everything is prefixed with.\nvariable \"name\" {\n  type = string\n}\n"
        );
    }

    #[test]
    fn a_file_header_stays_in_its_file() {
        // Set off by a blank line, so it is about the file.
        let organized = organize_files(&[(
            "main.tf",
            "# Everything here is published in the catalog.\n\nvariable \"name\" {\n  type = string\n}\n\nmodule \"eks\" {\n  source = \"infraweave::dev/eks\"\n}\n",
        )]);

        let main = &organized
            .iter()
            .find(|(name, _)| name == "main.tf")
            .expect("main.tf")
            .1;
        assert_eq!(
            main,
            "# Everything here is published in the catalog.\n\nmodule \"eks\" {\n  source = \"infraweave::dev/eks\"\n}\n",
            "the header keeps the blank line that made it a header"
        );
        let variables = &organized
            .iter()
            .find(|(name, _)| name == "variables.tf")
            .expect("variables.tf")
            .1;
        assert_eq!(variables, "variable \"name\" {\n  type = string\n}\n");
    }

    #[test]
    fn blocks_keep_their_own_formatting() {
        let source = "variable \"name\" {\n  type        = string # as written\n  description = \"Application name\"\n}\n";
        let organized = organize_files(&[("main.tf", source)]);
        assert_eq!(
            organized
                .iter()
                .find(|(name, _)| name == "variables.tf")
                .expect("variables.tf")
                .1,
            source
        );
    }

    #[test]
    fn organising_twice_changes_nothing_the_second_time() {
        let first = organize_files(&[(
            "main.tf",
            "variable \"a\" {\n  type = string\n}\n\nvariable \"b\" {\n  type = string\n}\n\nmodule \"m\" {\n  source = \"./m\"\n}\n",
        )]);
        let again: Vec<(&str, &str)> = first
            .iter()
            .map(|(name, contents)| (name.as_str(), contents.as_str()))
            .collect();
        assert_eq!(organize_files(&again), first);
    }

    #[test]
    fn a_block_arriving_in_a_file_is_separated_by_one_blank_line() {
        let organized = organize_files(&[
            ("main.tf", "variable \"region\" {\n  type = string\n}\n"),
            ("variables.tf", "variable \"name\" {\n  type = string\n}\n"),
        ]);
        assert_eq!(
            organized
                .iter()
                .find(|(name, _)| name == "variables.tf")
                .expect("variables.tf")
                .1,
            "variable \"region\" {\n  type = string\n}\n\nvariable \"name\" {\n  type = string\n}\n"
        );
    }

    #[test]
    fn data_sources_move_to_their_own_file_with_their_comments() {
        let organized = organize_files(&[(
            "main.tf",
            "module \"site\" {\n  source = \"./site\"\n}\n\n\
             # The hosted zone the record goes in.\n\
             data \"aws_route53_zone\" \"this\" {\n  name = var.domain_name\n}\n\n\
             resource \"aws_route53_record\" \"site\" {\n  zone_id = data.aws_route53_zone.this.zone_id\n}\n",
        )]);

        let names: Vec<&str> = organized.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["main.tf", "data.tf"]);

        let file = |wanted: &str| {
            organized
                .iter()
                .find(|(name, _)| name == wanted)
                .map(|(_, contents)| contents.clone())
                .unwrap_or_else(|| panic!("no {wanted}"))
        };
        let data = file("data.tf");
        assert!(
            data.contains("data \"aws_route53_zone\" \"this\""),
            "{data}"
        );
        assert!(
            data.contains("# The hosted zone the record goes in."),
            "{data}"
        );

        let main = file("main.tf");
        assert!(!main.contains("data \""), "the lookup left main.tf: {main}");
        assert!(
            main.contains("resource \"aws_route53_record\" \"site\""),
            "{main}"
        );
        assert!(main.contains("module \"site\""), "{main}");
    }

    #[test]
    fn a_file_emptied_of_its_only_block_is_dropped() {
        let organized = organize_files(&[
            ("main.tf", "module \"m\" {\n  source = \"./m\"\n}\n"),
            ("inputs.tf", "variable \"a\" {\n  type = string\n}\n"),
        ]);
        assert_eq!(
            organized
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["main.tf", "variables.tf"],
            "the file that held the variable has nothing left to hold"
        );
    }

    #[test]
    fn a_conventional_file_survives_being_emptied() {
        let organized = organize_files(&[("main.tf", "variable \"a\" {\n  type = string\n}\n")]);
        assert_eq!(
            organized
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["main.tf", "variables.tf"]
        );
        assert_eq!(organized[0].1, "");
    }

    #[test]
    fn files_that_are_not_the_root_module_are_left_alone() {
        let organized = organize_files(&[
            ("main.tf", "variable \"a\" {\n  type = string\n}\n"),
            ("README.md", "# A module\n"),
            (
                "vpc/main.tf",
                "variable \"untouched\" {\n  type = string\n}\n",
            ),
        ]);
        assert_eq!(
            organized
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["main.tf", "variables.tf", "README.md", "vpc/main.tf"]
        );
        assert_eq!(
            organized[3].1,
            "variable \"untouched\" {\n  type = string\n}\n"
        );
    }

    #[test]
    fn nothing_moves_when_a_file_cannot_be_parsed() {
        let sources = vec![
            SourceFile::new("main.tf", "variable \"a\" {\n  type = string\n}\n"),
            SourceFile::new("broken.tf", "module {{{"),
        ];
        let error = organize(&sources).expect_err("refuses");
        assert!(
            matches!(&error, EditError::Parse { message } if message.contains("broken.tf")),
            "{error:?}"
        );
    }

    #[test]
    fn providers_and_versions_have_their_own_files() {
        let organized = organize_files(&[(
            "main.tf",
            "terraform {\n  required_version = \">= 1.0\"\n}\n\nprovider \"aws\" {\n  region = \"eu-west-1\"\n}\n",
        )]);
        assert_eq!(
            organized
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["main.tf", "providers.tf", "versions.tf"]
        );
    }
}

//! The module being edited: files handed in by the builder page, or a directory an agent works in.
//! Every edit goes through `stack-compose`, the crate the builder runs as WebAssembly, so the
//! tools and the editor agree on parsing, placement and diagnostics.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use stack_compose::{ComposeConfig, SourceFile};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DraftFile {
    pub name: String,
    pub contents: String,
}

impl DraftFile {
    pub fn new(name: impl Into<String>, contents: impl Into<String>) -> Self {
        DraftFile {
            name: name.into(),
            contents: contents.into(),
        }
    }
}

/// `revision` moves on every change, so the chat loop streams files on only when they moved.
#[derive(Debug)]
pub struct DraftState {
    files: Vec<DraftFile>,
    revision: u64,
}

/// Where the working set lives: handed in by the caller, or a directory that is the module.
#[derive(Debug, Clone)]
enum Store {
    Handed,
    Directory(PathBuf),
}

/// A handle to the working set, shared by every tool in one request.
#[derive(Clone)]
pub struct Draft {
    state: Arc<Mutex<DraftState>>,
    config: ComposeConfig,
    store: Store,
}

impl Draft {
    pub fn new(files: Vec<DraftFile>, config: ComposeConfig) -> Self {
        Draft {
            state: Arc::new(Mutex::new(DraftState { files, revision: 0 })),
            config,
            store: Store::Handed,
        }
    }

    /// Only the top level is read: subdirectories hold vendored dependencies, which are output.
    pub fn in_directory(dir: impl AsRef<Path>, config: ComposeConfig) -> Result<Self> {
        let dir = dir.as_ref();
        if !dir.is_dir() {
            return Err(anyhow!(
                "`{}` is not a directory; point this at the folder holding the module's `.tf` \
                 files",
                dir.display()
            ));
        }
        Ok(Draft {
            state: Arc::new(Mutex::new(DraftState {
                files: read_directory(dir)?,
                revision: 0,
            })),
            config,
            store: Store::Directory(dir.to_path_buf()),
        })
    }

    pub fn directory(&self) -> Option<&Path> {
        match &self.store {
            Store::Directory(dir) => Some(dir),
            Store::Handed => None,
        }
    }

    /// Re-reads a directory before each tool call, since a person may be editing the same files.
    pub fn reload(&self) -> Result<()> {
        let Store::Directory(dir) = &self.store else {
            return Ok(());
        };
        let files = read_directory(dir)?;
        let mut state = self.lock();
        if state.files != files {
            state.files = files;
            state.revision += 1;
        }
        Ok(())
    }

    pub fn config(&self) -> &ComposeConfig {
        &self.config
    }

    pub fn files(&self) -> Vec<DraftFile> {
        self.lock().files.clone()
    }

    pub fn revision(&self) -> u64 {
        self.lock().revision
    }

    /// The root `.tf` files only, since a manifest does not parse as HCL. Never write these back as
    /// the whole working set: that would delete everything else.
    pub fn parseable_files(&self) -> Vec<SourceFile> {
        self.lock()
            .files
            .iter()
            .filter(|file| is_root_tf(&file.name))
            .map(|file| SourceFile::new(file.name.clone(), file.contents.clone()))
            .collect()
    }

    pub fn source_files(&self) -> Vec<SourceFile> {
        self.lock()
            .files
            .iter()
            .map(|file| SourceFile::new(file.name.clone(), file.contents.clone()))
            .collect()
    }

    pub fn file(&self, name: &str) -> Option<String> {
        self.lock()
            .files
            .iter()
            .find(|file| file.name == name)
            .map(|file| file.contents.clone())
    }

    pub fn replace_all(&self, files: Vec<DraftFile>) -> Result<()> {
        let mut state = self.lock();
        if state.files == files {
            return Ok(());
        }
        let previous = std::mem::replace(&mut state.files, files.clone());
        state.revision += 1;
        drop(state);

        for had in &previous {
            if !files.iter().any(|file| file.name == had.name) {
                self.unlink(&had.name)?;
            }
        }
        // Rewriting an unchanged file would wake every editor and file watcher for nothing.
        for file in &files {
            let unchanged = previous
                .iter()
                .any(|had| had.name == file.name && had.contents == file.contents);
            if !unchanged {
                self.persist(&file.name, &file.contents)?;
            }
        }
        Ok(())
    }

    pub fn write(&self, name: &str, contents: String) -> Result<()> {
        let mut state = self.lock();
        match state.files.iter_mut().find(|file| file.name == name) {
            Some(existing) => {
                if existing.contents == contents {
                    return Ok(());
                }
                existing.contents = contents.clone();
            }
            None => state.files.push(DraftFile::new(name, contents.clone())),
        }
        state.revision += 1;
        drop(state);
        self.persist(name, &contents)
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        let mut state = self.lock();
        if !state.files.iter().any(|file| file.name == name) {
            return Err(anyhow!("there is no file `{name}` in this module"));
        }
        if state.files.len() == 1 {
            return Err(anyhow!(
                "`{name}` is the only file in this module; a module needs at least one"
            ));
        }
        state.files.retain(|file| file.name != name);
        state.revision += 1;
        drop(state);
        self.unlink(name)
    }

    /// Tries the file the parse names first, then the rest, since the parse may predate an earlier
    /// edit. An edit that changes nothing did not find its block, so the search continues.
    pub fn edit_block(
        &self,
        block_id: &str,
        edit: impl Fn(&str) -> std::result::Result<String, stack_compose::EditError>,
    ) -> Result<String> {
        let holder = self.file_of(block_id);
        let candidates = {
            let state = self.lock();
            let ordered: Vec<DraftFile> = state
                .files
                .iter()
                .filter(|file| is_root_tf(&file.name))
                .cloned()
                .collect();
            let (first, rest): (Vec<DraftFile>, Vec<DraftFile>) = ordered
                .into_iter()
                .partition(|file| Some(file.name.as_str()) == holder.as_deref());
            first.into_iter().chain(rest).collect::<Vec<_>>()
        };

        let mut first_error = None;
        for file in candidates {
            match edit(&file.contents) {
                Ok(updated) if updated != file.contents => {
                    self.write(&file.name, updated)?;
                    return Ok(file.name);
                }
                Ok(_) => continue,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }

        match first_error {
            Some(error) => Err(anyhow!("{error}")),
            // No file needed a change: an outcome, not a failure.
            None => Ok(String::new()),
        }
    }

    pub fn edit_file(
        &self,
        name: &str,
        edit: impl Fn(&str) -> std::result::Result<String, stack_compose::EditError>,
    ) -> Result<()> {
        let current = self.file(name).unwrap_or_default();
        let updated = edit(&current).map_err(|error| anyhow!("{error}"))?;
        self.write(name, updated)
    }

    pub fn file_of(&self, block_id: &str) -> Option<String> {
        let files = self.parseable_files();
        let parsed = stack_compose::parse_stack(&files, &self.config).ok()?;
        stack_compose::Graph::build(&parsed, &std::collections::BTreeMap::new())
            .nodes
            .into_iter()
            .find(|node| node.id == block_id)
            .and_then(|node| node.file)
    }

    /// The conventional file if it exists, else beside the first block of the same kind.
    pub fn placement_for(&self, identifier: &str) -> String {
        let conventional = stack_compose::conventional_file(identifier);
        let state = self.lock();
        if state.files.iter().any(|file| file.name == conventional) {
            return conventional.to_string();
        }
        drop(state);

        let files = self.parseable_files();
        let sibling = stack_compose::parse_stack(&files, &self.config)
            .ok()
            .and_then(|parsed| block_file(&parsed, identifier));
        sibling.unwrap_or_else(|| conventional.to_string())
    }

    fn persist(&self, name: &str, contents: &str) -> Result<()> {
        let Store::Directory(dir) = &self.store else {
            return Ok(());
        };
        let path = file_path(dir, name)?;
        fs::write(&path, contents).with_context(|| format!("could not write {}", path.display()))
    }

    fn unlink(&self, name: &str) -> Result<()> {
        let Store::Directory(dir) = &self.store else {
            return Ok(());
        };
        let path = file_path(dir, name)?;
        if !path.exists() {
            return Ok(());
        }
        fs::remove_file(&path).with_context(|| format!("could not delete {}", path.display()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DraftState> {
        // A poisoned lock means a tool panicked mid-edit; recovering keeps the session usable.
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

fn read_directory(dir: &Path) -> Result<Vec<DraftFile>> {
    let mut files = Vec::new();
    let entries = fs::read_dir(dir).with_context(|| format!("could not read {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("could not read {}", dir.display()))?;
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_module_file(&name) {
            continue;
        }
        let contents = fs::read_to_string(entry.path())
            .with_context(|| format!("could not read {}", entry.path().display()))?;
        files.push(DraftFile::new(name, contents));
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

/// A name is never a path: it comes from a model and must not reach outside the module directory.
fn file_path(dir: &Path, name: &str) -> Result<PathBuf> {
    let trimmed = name.trim();
    let sane = !trimmed.is_empty()
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && Path::new(trimmed).components().count() == 1;
    if !sane {
        return Err(anyhow!(
            "`{name}` is not a file name. A module's files sit in one directory, so pass \
             something like `main.tf`."
        ));
    }
    Ok(dir.join(trimmed))
}

fn block_file(parsed: &stack_compose::ParsedStack, identifier: &str) -> Option<String> {
    match identifier {
        "variable" => parsed.variables.first().map(|v| v.file.clone()),
        "output" => parsed.outputs.first().map(|o| o.file.clone()),
        "locals" => parsed.locals.first().map(|l| l.file.clone()),
        "module" => parsed.module_calls.first().map(|c| c.file.clone()),
        _ => parsed
            .other
            .iter()
            .find(|other| other.identifier == identifier)
            .map(|other| other.file.clone()),
    }
}

/// The same line the publisher draws: `.tf` at the top level and nothing deeper.
fn is_root_tf(name: &str) -> bool {
    name.ends_with(".tf") && !name.contains('/')
}

fn is_module_file(name: &str) -> bool {
    // Without its claim files, a claims stack's stack.yaml reads as an OpenTofu stack's.
    is_root_tf(name) || stack_compose::is_manifest(name) || stack_compose::is_claim_file(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(files: &[(&str, &str)]) -> Draft {
        Draft::new(
            files
                .iter()
                .map(|(name, contents)| DraftFile::new(*name, *contents))
                .collect(),
            ComposeConfig::default(),
        )
    }

    #[test]
    fn a_stack_written_as_claims_is_read_with_its_claims() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(
            dir.path().join("stack.yaml"),
            "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: site\nspec:\n  \
             stackName: Site\n  description: d\n  reference: r\n  \
             stackVariableDefinitions:\n    - name: environment\n",
        )
        .expect("write");
        std::fs::write(
            dir.path().join("bucket.yaml"),
            "apiVersion: infraweave.io/v1\nkind: S3Bucket\nmetadata:\n  name: bucket\nspec:\n  \
             moduleVersion: 1.0.0\n  region: N/A\n",
        )
        .expect("write");
        std::fs::write(dir.path().join("notes.md"), "not part of the stack").expect("write");

        let draft = Draft::in_directory(dir.path(), ComposeConfig::default()).expect("reads");
        let mut names: Vec<String> = draft.source_files().into_iter().map(|f| f.name).collect();
        names.sort();
        assert_eq!(names, vec!["bucket.yaml", "stack.yaml"]);

        let problems = stack_compose::validate_manifest(&draft.source_files(), None);
        assert!(
            !problems.iter().any(|d| d.code == "manifest-claims-only"),
            "{problems:?}"
        );
    }

    #[test]
    fn writing_a_file_moves_the_revision_and_writing_the_same_text_does_not() {
        let draft = draft(&[("main.tf", "")]);
        assert_eq!(draft.revision(), 0);

        draft
            .write("main.tf", "locals {\n  a = 1\n}\n".to_string())
            .expect("writes");
        assert_eq!(draft.revision(), 1);

        draft
            .write("main.tf", "locals {\n  a = 1\n}\n".to_string())
            .expect("writes");
        assert_eq!(draft.revision(), 1);
    }

    #[test]
    fn an_edit_finds_the_file_the_block_is_in() {
        let draft = draft(&[
            ("main.tf", "module \"bucket\" {\n  source = \"./b\"\n}\n"),
            ("variables.tf", "variable \"name\" {\n  type = string\n}\n"),
        ]);

        let edited = draft
            .edit_block("var.name", |source| {
                stack_compose::set_block_attribute(
                    source,
                    "variable",
                    "name",
                    "description",
                    &stack_compose::InputValue::Literal(serde_json::json!("The name")),
                )
            })
            .expect("edits");

        assert_eq!(edited, "variables.tf");
        assert!(draft.file("variables.tf").unwrap().contains("The name"));
        assert!(!draft.file("main.tf").unwrap().contains("The name"));
    }

    #[test]
    fn an_edit_naming_nothing_that_exists_reports_why() {
        let draft = draft(&[("main.tf", "locals {\n  a = 1\n}\n")]);
        let error = draft
            .edit_block("module.missing", |source| {
                stack_compose::set_module_version(source, "missing", "1.0.0")
            })
            .expect_err("refuses");
        assert!(error.to_string().contains("missing"), "{error}");
    }

    #[test]
    fn a_new_block_goes_to_its_conventional_file() {
        let draft = draft(&[("main.tf", "")]);
        assert_eq!(draft.placement_for("variable"), "variables.tf");
        assert_eq!(draft.placement_for("output"), "outputs.tf");
        assert_eq!(draft.placement_for("module"), "main.tf");
    }

    #[test]
    fn a_new_block_joins_its_own_kind_when_there_is_no_conventional_file() {
        let draft = draft(&[
            ("main.tf", ""),
            ("inputs.tf", "variable \"a\" {\n  type = string\n}\n"),
        ]);
        assert_eq!(draft.placement_for("variable"), "inputs.tf");
    }

    #[test]
    fn the_last_file_cannot_be_removed() {
        let only_one = draft(&[("main.tf", "")]);
        assert!(only_one.remove("main.tf").is_err());
        assert_eq!(only_one.files().len(), 1);

        let with_two = draft(&[("main.tf", ""), ("extra.tf", "")]);
        assert!(with_two.remove("extra.tf").is_ok());
        assert_eq!(with_two.files().len(), 1);
        assert_eq!(with_two.revision(), 1);
    }

    fn module_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::write(dir.path().join("main.tf"), "module \"bucket\" {\n}\n").expect("writes");
        fs::write(dir.path().join("variables.tf"), "variable \"name\" {\n}\n").expect("writes");
        fs::write(dir.path().join("README.md"), "# A module\n").expect("writes");
        fs::create_dir(dir.path().join("S3Bucket-1.0.0")).expect("creates");
        fs::write(
            dir.path().join("S3Bucket-1.0.0/main.tf"),
            "resource \"aws_s3_bucket\" \"this\" {\n}\n",
        )
        .expect("writes");
        dir
    }

    #[test]
    fn the_tf_files_in_a_directory_are_the_module() {
        let dir = module_dir();
        let draft = Draft::in_directory(dir.path(), ComposeConfig::default()).expect("opens");

        assert_eq!(
            draft
                .files()
                .into_iter()
                .map(|file| file.name)
                .collect::<Vec<_>>(),
            vec!["main.tf", "variables.tf"]
        );
    }

    #[test]
    fn an_edit_lands_on_disk_where_the_editor_will_see_it() {
        let dir = module_dir();
        let draft = Draft::in_directory(dir.path(), ComposeConfig::default()).expect("opens");

        draft
            .edit_file("outputs.tf", |current| {
                stack_compose::add_output(
                    current,
                    "arn",
                    &stack_compose::InputValue::Expression("module.bucket.arn".to_string()),
                    None,
                )
            })
            .expect("edits");

        let written = fs::read_to_string(dir.path().join("outputs.tf")).expect("reads");
        assert!(written.contains("output \"arn\""), "{written}");
    }

    #[test]
    fn a_file_the_draft_drops_is_deleted_from_disk() {
        let dir = module_dir();
        let draft = Draft::in_directory(dir.path(), ComposeConfig::default()).expect("opens");

        draft
            .replace_all(vec![DraftFile::new("main.tf", "module \"bucket\" {\n}\n")])
            .expect("replaces");

        assert!(!dir.path().join("variables.tf").exists());
        assert!(dir.path().join("main.tf").exists());
        assert!(dir.path().join("README.md").exists());
    }

    #[test]
    fn what_the_person_typed_is_read_before_the_next_edit() {
        let dir = module_dir();
        let draft = Draft::in_directory(dir.path(), ComposeConfig::default()).expect("opens");

        fs::write(dir.path().join("main.tf"), "# rewritten by hand\n").expect("writes");
        draft.reload().expect("reloads");

        assert_eq!(
            draft.file("main.tf").as_deref(),
            Some("# rewritten by hand\n")
        );
    }

    #[test]
    fn a_file_name_cannot_reach_outside_the_module() {
        let dir = module_dir();
        let draft = Draft::in_directory(dir.path(), ComposeConfig::default()).expect("opens");

        for name in ["../escaped.tf", "/etc/hosts", "nested/main.tf", ".."] {
            let refused = draft.write(name, "# no\n".to_string());
            assert!(refused.is_err(), "`{name}` should be refused");
        }
        assert!(!dir.path().parent().unwrap().join("escaped.tf").exists());
    }

    #[test]
    fn a_handed_draft_never_touches_a_filesystem() {
        let draft = draft(&[("main.tf", "")]);
        assert_eq!(draft.directory(), None);
        draft
            .write("main.tf", "locals {\n  a = 1\n}\n".to_string())
            .expect("writes");
        assert_eq!(draft.revision(), 1);
    }
}

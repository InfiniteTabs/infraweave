use crate::ApiClient;

/// Per-request context handed to every tool invocation.
///
/// `default_*` fields let the chat layer inject sensible defaults so the LLM
/// doesn't have to ask "what project?" on every turn - the user's session
/// already knows. Tools should still accept explicit overrides in their args.
#[derive(Clone)]
pub struct ToolContext {
    pub api: ApiClient,
    pub default_project: Option<String>,
    pub default_region: Option<String>,
    pub default_environment: Option<String>,
    pub default_track: Option<String>,
    /// The module being edited; without one the authoring tools decline.
    #[cfg(feature = "authoring")]
    pub draft: Option<crate::Draft>,
}

impl ToolContext {
    pub fn new(api: ApiClient) -> Self {
        Self {
            api,
            default_project: None,
            default_region: None,
            default_environment: None,
            default_track: None,
            #[cfg(feature = "authoring")]
            draft: None,
        }
    }

    #[cfg(feature = "authoring")]
    pub fn with_draft(mut self, draft: crate::Draft) -> Self {
        self.draft = Some(draft);
        self
    }

    /// Re-reads a file-backed draft, so each tool call starts from what is on disk now.
    #[cfg(feature = "authoring")]
    pub fn draft(&self) -> anyhow::Result<&crate::Draft> {
        let draft = self.draft.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "there is no module open to edit. These tools edit what the user has open in \
                 the module builder; ask them to open the builder, or answer without editing."
            )
        })?;
        draft.reload()?;
        Ok(draft)
    }

    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        self.default_project = Some(project.into());
        self
    }

    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.default_region = Some(region.into());
        self
    }

    pub fn with_environment(mut self, environment: impl Into<String>) -> Self {
        self.default_environment = Some(environment.into());
        self
    }

    pub fn with_track(mut self, track: impl Into<String>) -> Self {
        self.default_track = Some(track.into());
        self
    }
}

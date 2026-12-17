use crate::Tool;

mod archive_diff;
mod catalog;
mod changes;
mod common;
mod deployments;
mod fleet;
mod jobs;
mod modules;
mod projects;
mod source;
mod stacks;
mod topology;

#[cfg(feature = "authoring")]
mod authoring;

/// Tools for questions about the catalog and deployments. The authoring tools are left out: without
/// a module open they can only fail, and a model offered a tool tries it.
pub fn registry() -> Vec<Box<dyn Tool>> {
    vec![
        Box::new(modules::ListModules),
        Box::new(modules::DescribeModule),
        Box::new(modules::DiffModuleVersions),
        Box::new(stacks::ListStacks),
        Box::new(stacks::DescribeStack),
        Box::new(stacks::DiffStackVersions),
        Box::new(deployments::ListDeployments),
        Box::new(deployments::DebugDeployment),
        Box::new(projects::ListProjects),
        Box::new(jobs::GetDeploymentLogs),
        Box::new(jobs::GetJobStatus),
        Box::new(changes::ListChangeRecords),
        Box::new(changes::DescribeChangeRecord),
        Box::new(topology::GetDeploymentHistory),
        Box::new(topology::GetDeploymentGraph),
        Box::new(catalog::ListPolicies),
        Box::new(catalog::DescribePolicy),
        Box::new(catalog::ListProviders),
        Box::new(fleet::FindDeployments),
        Box::new(fleet::FindModuleUsage),
        Box::new(source::ReadModuleFile),
    ]
}

/// Discovery plus the writing tools, without the deployment tools: building a module involves no
/// project, and a model holding `list_projects` asks which one however the prompt is worded.
#[cfg(feature = "authoring")]
pub fn authoring_registry() -> Vec<Box<dyn Tool>> {
    let mut tools: Vec<Box<dyn Tool>> = vec![
        Box::new(modules::ListModules),
        Box::new(modules::DescribeModule),
        Box::new(stacks::ListStacks),
        Box::new(stacks::DescribeStack),
    ];
    tools.extend(authoring_tools());
    tools
}

#[cfg(feature = "authoring")]
pub fn authoring_tools() -> Vec<Box<dyn Tool>> {
    vec![
        Box::new(authoring::ReadModule),
        Box::new(authoring::AddModuleFor),
        Box::new(authoring::AddModuleCall),
        Box::new(authoring::SetModuleInput),
        Box::new(authoring::ExposeModuleInput),
        Box::new(authoring::SetModuleRepeat),
        Box::new(authoring::DeclareVariable),
        Box::new(authoring::DeclareOutput),
        Box::new(authoring::SetLocal),
        Box::new(authoring::ConsolidateInputs),
        Box::new(authoring::RemoveBlock),
        Box::new(authoring::WriteModuleFile),
        Box::new(authoring::WriteModuleManifest),
        Box::new(authoring::OrganizeModule),
        Box::new(authoring::ValidateModule),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prompt caching is a prefix match over `tools -> system -> messages`.
    /// Reordering the registry silently destroys the cache hit rate, so the
    /// order is part of the contract.
    #[test]
    fn registry_order_is_stable() {
        let names: Vec<&str> = registry().iter().map(|t| t.def().name).collect();
        assert_eq!(
            names,
            vec![
                "list_modules",
                "describe_module",
                "diff_module_versions",
                "list_stacks",
                "describe_stack",
                "diff_stack_versions",
                "list_deployments",
                "debug_deployment",
                "list_projects",
                "get_deployment_logs",
                "get_job_status",
                "list_change_records",
                "describe_change_record",
                "get_deployment_history",
                "get_deployment_graph",
                "list_policies",
                "describe_policy",
                "list_providers",
                "find_deployments",
                "find_module_usage",
                "read_module_file",
            ]
        );
    }

    #[test]
    fn only_the_tools_that_change_a_module_say_they_write() {
        for tool in registry() {
            assert!(
                !tool.writes(),
                "`{}` answers questions and should not claim to write",
                tool.def().name
            );
        }
    }

    #[cfg(feature = "authoring")]
    #[test]
    fn the_authoring_tools_that_only_look_are_not_marked_as_writing() {
        let readers: Vec<&str> = authoring_tools()
            .iter()
            .filter(|tool| !tool.writes())
            .map(|tool| tool.def().name)
            .collect();

        assert_eq!(readers, vec!["read_module_draft", "validate_module_draft"]);
    }
}

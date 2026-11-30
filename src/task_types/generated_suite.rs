use shrub_rs::models::{
    commands::EvgCommand,
    params::ParamValue,
    task::{EvgTask, TaskDependency, TaskRef},
    variant::DisplayTask,
};

use crate::evergreen_names::{MULTIVERSION_BINARY_SELECTION, MULTIVERSION_EXCLUDE_TAG};

/// Definition of a generated sub task.
#[derive(Clone, Debug, Default)]
pub struct GeneratedSubTask {
    /// Definition of an Evergreen task.
    pub evg_task: EvgTask,
    /// Whether to run generated task on a large distro.
    pub use_large_distro: bool,
    /// Whether to run generated task on a xlarge distro.
    pub use_xlarge_distro: bool,
}

/// Return the multiversion old-version this sub-task runs against, if it is a multiversion
/// sub-task.
///
/// Multiversion sub-tasks carry the old-version they test against in the
/// `multiversion_exclude_tags_version` var of their run-tests command.
pub fn multiversion_old_version(sub_task: &GeneratedSubTask) -> Option<String> {
    sub_task
        .evg_task
        .commands
        .iter()
        .flatten()
        .find_map(|command| match command {
            EvgCommand::Function(function) => function
                .vars
                .as_ref()
                .and_then(|vars| vars.get(MULTIVERSION_EXCLUDE_TAG))
                .and_then(|value| match value {
                    ParamValue::String(version) => Some(version.clone()),
                    _ => None,
                }),
            _ => None,
        })
}

/// Whether this sub-task tests against a multiversion binary.
pub fn is_multiversion_sub_task(sub_task: &GeneratedSubTask) -> bool {
    match &sub_task.evg_task.depends_on {
        Some(deps) => deps
            .iter()
            .any(|dep| dep.name == MULTIVERSION_BINARY_SELECTION),
        _ => false,
    }
}

/// Interface for representing a generated task.
pub trait GeneratedSuite: Sync + Send {
    /// Get the display name to use for the generated task.
    fn display_name(&self) -> String;

    /// Get the list of sub-tasks that comprise the generated task.
    fn sub_tasks(&self) -> Vec<GeneratedSubTask>;

    /// Check whether any sub task requires large distro.
    fn use_large_distro(&self) -> bool {
        self.sub_tasks()
            .iter()
            .any(|sub_task| sub_task.use_large_distro)
    }

    /// Check whether any sub task requires xlarge distro.
    fn use_xlarge_distro(&self) -> bool {
        self.sub_tasks()
            .iter()
            .any(|sub_task| sub_task.use_xlarge_distro)
    }

    /// Build a shrub display task for this generated task.
    fn build_display_task(&self) -> DisplayTask {
        DisplayTask {
            name: self.display_name(),
            execution_tasks: self
                .sub_tasks()
                .iter()
                .map(|s| s.evg_task.name.to_string())
                .collect(),
        }
    }

    fn is_multiversion(&self) -> bool {
        self.sub_tasks()
            .iter()
            .any(is_multiversion_sub_task)
    }

    /// Build a shrub display task containing only the sub-tasks that satisfy `keep`.
    fn build_display_task_filtered(
        &self,
        keep: &dyn Fn(&GeneratedSubTask) -> bool,
    ) -> DisplayTask {
        DisplayTask {
            name: self.display_name(),
            execution_tasks: self
                .sub_tasks()
                .iter()
                .filter(|sub_task| keep(*sub_task))
                .map(|s| s.evg_task.name.to_string())
                .collect(),
        }
    }

    /// Build task references for the sub-tasks that satisfy `keep`.
    fn build_task_ref_filtered(
        &self,
        distro: Option<String>,
        depends_on: Option<Vec<TaskDependency>>,
        keep: &dyn Fn(&GeneratedSubTask) -> bool,
    ) -> Vec<TaskRef> {
        self.sub_tasks()
            .iter()
            .filter(|sub_task| keep(*sub_task))
            .map(|sub_task| {
                let mut large_distro = None;
                if sub_task.use_large_distro || sub_task.use_xlarge_distro {
                    large_distro = distro.clone();
                }
                let mut task_ref = sub_task
                    .evg_task
                    .get_reference(large_distro.map(|d| vec![d]), Some(false));

                task_ref.depends_on = depends_on.clone();

                task_ref
            })
            .collect()
    }

    /// Build a shrub task reference for this generated task.
    fn build_task_ref(
        &self,
        distro: Option<String>,
        depends_on: Option<Vec<TaskDependency>>,
    ) -> Vec<TaskRef> {
        self.sub_tasks()
            .iter()
            .map(|sub_task| {
                let mut large_distro = None;
                if sub_task.use_large_distro || sub_task.use_xlarge_distro {
                    large_distro = distro.clone();
                }
                let mut task_ref = sub_task
                    .evg_task
                    .get_reference(large_distro.map(|d| vec![d]), Some(false));

                task_ref.depends_on = depends_on.clone();

                task_ref
            })
            .collect()
    }
}

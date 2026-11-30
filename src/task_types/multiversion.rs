//! Multiversion task generation utilities.
//!
//! # Understanding multiversion task generation
//!
//! In multiversion testing, we want to generate tasks that run against different
//! versions of MongoDB.
//!
//! To understand what is being tested, you should be familiar with the following terms:
//!
//! - `lts` - Long-Term Support. This refers to the yearly, major release of MongoDB (e.g. 5.0, 6.0, ...).
//! - `continuous` - Continuous release. This refers to the quarterly releases of MongoDB (e.g. 5.1, 5.2, 5.3, ...).
//! - `last_patch` - The latest patch release of the current version. Its FCV matches the version
//!   under test, so the default required-FCV exclude tags apply.
//! - `old versions` - The previous releases on MongoDB to test against. If the previous release was
//!   a `lts` release, only that needs to be tested against. If the previous release was not
//!   a `lts` release, then we should test against both that release and the last `lts` release.
//! - `version combinations` - When creating a replica set to test against, the version combinations
//!   refer what version each node in the replica set should be. The version value will be either
//!   `new` or `old`. `new` refers to the version of MongoDB being tested. `old` refers to the
//!   previous `old_version` being tests (`lts` or `continuous`).

use anyhow::Result;

use crate::{
    evergreen::evg_config_utils::MultiversionGenerateTaskConfig,
    evergreen_names::{
        BACKPORT_REQUIRED_TAG, MULTIVERSION_INCOMPATIBLE, MULTIVERSION_LAST_CONTINUOUS,
        MULTIVERSION_LAST_LTS, MULTIVERSION_LAST_PATCH,
    },
    resmoke::resmoke_proxy::MultiversionConfig,
};

/// A service for helping generating multiversion tasks.
pub trait MultiversionService: Sync + Send {
    /// Get the exclude tags for the given task.
    ///
    /// # Arguments
    ///
    /// * `task_name` - Name of task to query.
    /// * `mv_mode` - Type of multiversion task being generated (last_lts, continuous).
    ///
    /// # Returns
    ///
    /// Exclude tags as a comma-separated string.
    fn exclude_tags_for_task(&self, task_name: &str, mv_mode: Option<String>) -> String;

    /// Get the filtered multiversion generate tasks based on the config.
    ///
    /// # Arguments
    ///
    /// * `multiversion_generate_tasks` - Array of desired tasks to generate.
    ///
    /// # Returns
    ///
    /// Multiversion generate tasks that match the config's `last versions`.
    fn filter_multiversion_generate_tasks(
        &self,
        multiversion_generate_tasks: Option<Vec<MultiversionGenerateTaskConfig>>,
        last_versions_expansion: Option<String>,
    ) -> Option<Vec<MultiversionGenerateTaskConfig>>;
}

/// Implementation of Multiversion service.
pub struct MultiversionServiceImpl {
    /// Multiversion Configuration.
    multiversion_config: MultiversionConfig,
}

/// Implementation of Multiversion service.
impl MultiversionServiceImpl {
    /// Create a new instance of Multiversion service.
    ///
    /// # Arguments
    ///
    /// * `multiversion_config` - Instance of multiversion config.
    pub fn new(multiversion_config: MultiversionConfig) -> Result<Self> {
        Ok(Self {
            multiversion_config,
        })
    }
}

impl MultiversionService for MultiversionServiceImpl {
    /// Get the exclude tags for the given task.
    ///
    /// # Arguments
    ///
    /// * `task_name` - Name of task to query.
    ///
    /// # Returns
    ///
    /// Exclude tags as a comma-separated string.
    fn exclude_tags_for_task(&self, task_name: &str, mv_mode: Option<String>) -> String {
        let task_tag = format!("{}_{}", task_name, BACKPORT_REQUIRED_TAG);
        let exclude_tags = if let Some(mode) = mv_mode {
            match mode.as_str() {
                MULTIVERSION_LAST_LTS => self.multiversion_config.get_fcv_tags_for_lts(),
                MULTIVERSION_LAST_CONTINUOUS => {
                    self.multiversion_config.get_fcv_tags_for_continuous()
                }
                MULTIVERSION_LAST_PATCH => self.multiversion_config.get_fcv_tags_for_patch(),
                _ => panic!("Unknown multiversion mode: {}", &mode),
            }
        } else {
            self.multiversion_config.requires_fcv_tag.clone()
        };
        let tags = [
            MULTIVERSION_INCOMPATIBLE.to_string(),
            BACKPORT_REQUIRED_TAG.to_string(),
            task_tag,
            exclude_tags,
        ];

        tags.join(",")
    }

    /// Get the filtered multiversion generate tasks based on the config.
    ///
    /// # Arguments
    ///
    /// * `multiversion_generate_tasks` - Array of desired tasks to generate.
    ///
    /// # Returns
    ///
    /// Multiversion generate tasks that match the config's `last versions`.
    fn filter_multiversion_generate_tasks(
        &self,
        multiversion_generate_tasks: Option<Vec<MultiversionGenerateTaskConfig>>,
        last_versions_expansion: Option<String>,
    ) -> Option<Vec<MultiversionGenerateTaskConfig>> {
        let last_versions: Vec<String> = last_versions_expansion
            .unwrap_or_else(|| self.multiversion_config.last_versions.join(","))
            .split(',')
            .map(|s| s.to_string())
            .collect();
        // BF-47402 diagnostic: log the effective filter set and the decision for every
        // candidate, so the version_gen task log shows exactly why an entry survives or is
        // dropped. Temporary instrumentation.
        eprintln!(
            "BF47402-FILTER: expansion={:?} config_last_versions={:?} effective={:?}",
            last_versions_expansion, self.multiversion_config.last_versions, last_versions
        );
        let mut kept = Vec::new();
        for task_config in multiversion_generate_tasks? {
            let allowed = last_versions.contains(&task_config.old_version);
            eprintln!(
                "BF47402-FILTER: suite={} old_version={} bazel_target={:?} allowed={}",
                task_config.suite_name, task_config.old_version, task_config.bazel_target, allowed
            );
            if allowed {
                kept.push(task_config);
            }
        }
        Some(kept)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        evergreen::evg_config_utils::MultiversionGenerateTaskConfig,
        resmoke::resmoke_proxy::MultiversionConfig,
    };

    use super::{MultiversionService, MultiversionServiceImpl};

    #[test]
    fn test_multiversion_generate_tasks_exist() {
        let multiversion_generate_tasks = vec![
            MultiversionGenerateTaskConfig {
                suite_name: "suite1".to_string(),
                old_version: "last_lts".to_string(),
                bazel_target: None,
            },
            MultiversionGenerateTaskConfig {
                suite_name: "suite2".to_string(),
                old_version: "last_continuous".to_string(),
                bazel_target: None,
            },
        ];
        let multiversion_service = MultiversionServiceImpl {
            multiversion_config: MultiversionConfig {
                last_versions: vec!["last_lts".to_string(), "last_continuous".to_string()],
                requires_fcv_tag: "requires_fcv_71".to_string(),
                requires_fcv_tag_lts: Some("requires_fcv_71".to_string()),
                requires_fcv_tag_continuous: Some("requires_fcv_71".to_string()),
            },
        };
        assert_eq!(
            multiversion_service
                .filter_multiversion_generate_tasks(Some(multiversion_generate_tasks.clone()), None)
                .unwrap(),
            multiversion_generate_tasks
        );
    }
    #[test]
    fn test_multiversion_generate_tasks_exist_and_filter() {
        let multiversion_generate_tasks = vec![
            MultiversionGenerateTaskConfig {
                suite_name: "suite1".to_string(),
                old_version: "last_lts".to_string(),
                bazel_target: None,
            },
            MultiversionGenerateTaskConfig {
                suite_name: "suite2".to_string(),
                old_version: "last_continuous".to_string(),
                bazel_target: None,
            },
        ];
        let multiversion_service = MultiversionServiceImpl {
            multiversion_config: MultiversionConfig {
                last_versions: vec!["last_continuous".to_string()],
                requires_fcv_tag: "requires_fcv_71".to_string(),
                requires_fcv_tag_lts: Some("requires_fcv_71".to_string()),
                requires_fcv_tag_continuous: Some("requires_fcv_71".to_string()),
            },
        };
        let filtered_multiversion_generate_tasks = multiversion_service
            .filter_multiversion_generate_tasks(Some(multiversion_generate_tasks.clone()), None)
            .unwrap();
        assert_eq!(filtered_multiversion_generate_tasks.len(), 1);
        assert_eq!(
            filtered_multiversion_generate_tasks[0],
            multiversion_generate_tasks[1]
        );
    }
    #[test]
    fn test_multiversion_generate_tasks_last_patch_survives_filter() {
        let multiversion_generate_tasks = vec![
            MultiversionGenerateTaskConfig {
                suite_name: "suite_last_lts".to_string(),
                old_version: "last_lts".to_string(),
                bazel_target: None,
            },
            MultiversionGenerateTaskConfig {
                suite_name: "suite_last_patch".to_string(),
                old_version: "last_patch".to_string(),
                bazel_target: None,
            },
        ];
        let multiversion_service = MultiversionServiceImpl {
            multiversion_config: MultiversionConfig {
                last_versions: vec!["last_lts".to_string(), "last_continuous".to_string()],
                requires_fcv_tag: "requires_fcv_71".to_string(),
                requires_fcv_tag_lts: Some("requires_fcv_71".to_string()),
                requires_fcv_tag_continuous: Some("requires_fcv_71".to_string()),
            },
        };
        // Only the variant-level `last_versions` override pulls last_patch into the filter set;
        // the global default (last_lts, last_continuous) would otherwise drop it.
        let filtered = multiversion_service
            .filter_multiversion_generate_tasks(
                Some(multiversion_generate_tasks.clone()),
                Some("last_patch".to_string()),
            )
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0], multiversion_generate_tasks[1]);
    }

    #[test]
    fn test_multiversion_generate_tasks_last_patch_dropped_without_override() {
        // Regression guard for BF-47402: last_patch is only generated when the filter set
        // contains it (a variant-level `last_versions` override, or the global default once
        // the series has a published release). With neither, it must be dropped exactly like
        // any other old version, and must not be admitted specially.
        let multiversion_generate_tasks = vec![
            MultiversionGenerateTaskConfig {
                suite_name: "suite_last_lts".to_string(),
                old_version: "last_lts".to_string(),
                bazel_target: None,
            },
            MultiversionGenerateTaskConfig {
                suite_name: "suite_last_patch".to_string(),
                old_version: "last_patch".to_string(),
                bazel_target: None,
            },
        ];
        let multiversion_service = MultiversionServiceImpl {
            multiversion_config: MultiversionConfig {
                last_versions: vec!["last_lts".to_string(), "last_continuous".to_string()],
                requires_fcv_tag: "requires_fcv_71".to_string(),
                requires_fcv_tag_lts: Some("requires_fcv_71".to_string()),
                requires_fcv_tag_continuous: Some("requires_fcv_71".to_string()),
            },
        };
        let filtered = multiversion_service
            .filter_multiversion_generate_tasks(Some(multiversion_generate_tasks), None)
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].old_version, "last_lts");
    }

    #[test]
    fn test_exclude_tags_for_last_patch_uses_default_fcv_tag() {
        let multiversion_service = MultiversionServiceImpl {
            multiversion_config: MultiversionConfig {
                last_versions: vec!["last_lts".to_string()],
                requires_fcv_tag: "requires_fcv_71".to_string(),
                requires_fcv_tag_lts: Some("requires_fcv_lts".to_string()),
                requires_fcv_tag_continuous: Some("requires_fcv_continuous".to_string()),
            },
        };
        // last_patch reuses the default `requires_fcv_tag`, not the lts/continuous tag sets.
        let exclude_tags =
            multiversion_service.exclude_tags_for_task("my_task", Some("last_patch".to_string()));
        assert!(exclude_tags.contains("requires_fcv_71"));
        assert!(!exclude_tags.contains("requires_fcv_lts"));
        assert!(!exclude_tags.contains("requires_fcv_continuous"));
    }

    #[test]
    fn test_multiversion_generate_tasks_none() {
        let multiversion_service = MultiversionServiceImpl {
            multiversion_config: MultiversionConfig {
                last_versions: vec!["last_continuous".to_string()],
                requires_fcv_tag: "requires_fcv_71".to_string(),
                requires_fcv_tag_lts: Some("requires_fcv_71".to_string()),
                requires_fcv_tag_continuous: Some("requires_fcv_71".to_string()),
            },
        };
        assert_eq!(
            multiversion_service
                .filter_multiversion_generate_tasks(None, None)
                .is_none(),
            true
        );
    }
}

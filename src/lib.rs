//! Entry point into the task generation logic.
//!
//! This code will go through the entire evergreen configuration and create task definitions
//! for any tasks that need to be generated. It will then add references to those generated
//! tasks to any build variants to expect to run them.

use core::panic;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
    vec,
};

use anyhow::{bail, Result};
use async_trait::async_trait;
use aws_config::{
    meta::region::RegionProviderChain, retry::RetryConfig, timeout::TimeoutConfig, BehaviorVersion,
};
use evergreen::{
    evg_config::{EvgConfigService, EvgProjectConfig},
    evg_config_utils::{EvgConfigUtils, EvgConfigUtilsImpl},
    evg_task_history::TaskHistoryServiceImpl,
};
use evergreen_names::{
    BURN_IN_TAGS, BURN_IN_TAG_COMPILE_TASK_DEPENDENCY, BURN_IN_TAG_INCLUDE_BUILD_VARIANTS,
    BURN_IN_TASKS, BURN_IN_TESTS, ENTERPRISE_MODULE, GENERATOR_TASKS, MULTIVERSION,
    MULTIVERSION_BINARY_SELECTION, NO_MULTIVERSION_GENERATE_TASKS, UNIQUE_GEN_SUFFIX_EXPANSION,
    VERSION_GEN_TASK, VERSION_GEN_VARIANT,
};
use generate_sub_tasks_config::GenerateSubTasksConfig;
use resmoke::{
    burn_in_proxy::BurnInProxy,
    resmoke_proxy::{ResmokeProxy, TestDiscovery},
};
use services::config_extraction::{ConfigExtractionService, ConfigExtractionServiceImpl};
use shrub_rs::models::{
    project::EvgProject,
    task::{EvgTask, TaskDependency, TaskRef},
    variant::{BuildVariant, DisplayTask},
};
use task_types::{
    burn_in_tests::{BurnInService, BurnInServiceImpl},
    fuzzer_tasks::{GenFuzzerService, GenFuzzerServiceImpl},
    generated_suite::{
        is_multiversion_sub_task, multiversion_old_version, GeneratedSubTask, GeneratedSuite,
    },
    multiversion::MultiversionServiceImpl,
    resmoke_config_writer::{ResmokeConfigActor, ResmokeConfigActorService},
    resmoke_tasks::{GenResmokeConfig, GenResmokeTaskService, GenResmokeTaskServiceImpl},
};
use tokio::{runtime::Handle, task::JoinHandle, time};
use tracing::{event, Level};
use utils::fs_service::FsServiceImpl;

use crate::resmoke::resmoke_proxy::BazelConfigs;

mod evergreen;
mod evergreen_names;
mod generate_sub_tasks_config;
mod resmoke;
mod services;
mod task_types;
mod utils;

const BURN_IN_TESTS_PREFIX: &str = "burn_in_tests";
const BURN_IN_TASKS_PREFIX: &str = "burn_in_tasks";
const BURN_IN_BV_SUFFIX: &str = "generated-by-burn-in-tags";
const REQUIRED_PREFIX: &str = "!";

type GenTaskCollection = HashMap<String, Box<dyn GeneratedSuite>>;

pub struct BurnInTagBuildVariantInfo {
    pub compile_task_dependency: String,
}

/// Information about the Evergreen project being run against.
pub struct ProjectInfo {
    /// Path to the evergreen project configuration yaml.
    pub evg_project_location: PathBuf,

    /// Evergreen project being run.
    pub evg_project: String,

    /// Path to the sub-tasks configuration file.
    pub gen_sub_tasks_config_file: Option<PathBuf>,
}

impl ProjectInfo {
    /// Create a new ProjectInfo struct.
    ///
    /// # Arguments
    ///
    /// * `evg_project_location` - Path to the evergreen project configuration yaml.
    /// * `evg_project` - Evergreen project being run.
    /// * `gen_sub_tasks_config_file` - Path to the sub-tasks configuration file.
    ///
    /// # Returns
    ///
    /// Instance of ProjectInfo with provided info.
    pub fn new<P: AsRef<Path>>(
        evg_project_location: P,
        evg_project: &str,
        gen_sub_tasks_config_file: Option<P>,
    ) -> Self {
        Self {
            evg_project_location: evg_project_location.as_ref().to_path_buf(),
            evg_project: evg_project.to_string(),
            gen_sub_tasks_config_file: gen_sub_tasks_config_file.map(|p| p.as_ref().to_path_buf()),
        }
    }

    /// Get the project configuration for this project.
    pub fn get_project_config(&self) -> Result<EvgProjectConfig> {
        Ok(EvgProjectConfig::new(&self.evg_project_location).expect("Could not find evg project"))
    }

    /// Get the generate sub-task configuration for this project.
    pub fn get_generate_sub_tasks_config(&self) -> Result<Option<GenerateSubTasksConfig>> {
        if let Some(gen_sub_tasks_config_file) = &self.gen_sub_tasks_config_file {
            Ok(Some(GenerateSubTasksConfig::from_yaml_file(
                gen_sub_tasks_config_file,
            )?))
        } else {
            Ok(None)
        }
    }
}

/// Configuration required to execute generating tasks.
pub struct ExecutionConfiguration<'a> {
    /// Information about the project being generated under.
    pub project_info: &'a ProjectInfo,
    /// Path to the evergreen API authentication file.
    pub evg_auth_file: &'a Path,
    /// Should task splitting use the fallback method by default.
    pub use_task_split_fallback: bool,
    /// Command to execute resmoke.
    pub resmoke_command: &'a str,
    /// Directory to place generated configuration files.
    pub target_directory: &'a Path,
    /// Task generating the configuration.
    pub generating_task: &'a str,
    /// Should burn_in tasks be generated.
    pub gen_burn_in: bool,
    /// True if the generator should skip tests covered by more complex suites.
    pub skip_covered_tests: bool,
    /// True if test discovery should include tests that are tagged with fully disabled features.
    pub include_fully_disabled_feature_tests: bool,
    /// Command to execute burn_in_tests.
    pub burn_in_tests_command: &'a str,
    /// S3 bucket to get test stats from.
    pub s3_test_stats_bucket: &'a str,
    pub subtask_limits: SubtaskLimits,
    pub bazel_suite_configs: Option<PathBuf>,
    /// True if all suites should be discovered up front with batched resmoke calls.
    pub batch_test_discovery: bool,
    /// Limit the number of sub-tasks generated for each task.
    pub max_sub_tasks: Option<usize>,
    /// Only generate tasks for the given build variant.
    pub target_variant: Option<String>,
    /// Only generate tasks matching this base task name.
    pub target_task: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SubtaskLimits {
    // Ideal total test runtime (in seconds) for individual subtasks on required
    // variants, used to determine the number of subtasks for tasks on required variants.
    pub test_runtime_per_required_subtask: f64,

    // Threshold of total test runtime (in seconds) for a required task to be considered
    // large enough to warrant splitting into more that the default number of tasks.
    pub large_required_task_runtime_threshold: f64,

    // Default number of subtasks that should be generated for tasks
    pub default_subtasks_per_task: usize,

    // Maximum number of subtasks to generate for tasks that do not set `num_tasks`
    pub max_subtasks_per_task: usize,
}

/// Collection of services needed to execution.
#[derive(Clone)]
pub struct Dependencies {
    evg_config_utils: Arc<dyn EvgConfigUtils>,
    evg_config_service: Arc<dyn EvgConfigService>,
    test_discovery: Arc<dyn TestDiscovery>,
    gen_task_service: Arc<dyn GenerateTasksService>,
    resmoke_config_actor: Arc<tokio::sync::Mutex<dyn ResmokeConfigActor>>,
    burn_in_service: Arc<dyn BurnInService>,
    batch_test_discovery: bool,
    target_variant: Option<String>,
    target_task: Option<String>,
}

impl Dependencies {
    /// Create a new set of dependency instances.
    ///
    /// # Arguments
    ///
    /// * `execution_config` - Information about how generation to take place.
    ///
    /// # Returns
    ///
    /// A set of dependencies to run against.
    pub fn new(
        execution_config: ExecutionConfiguration,
        s3_client: aws_sdk_s3::Client,
    ) -> Result<Self> {
        if execution_config.max_sub_tasks == Some(0) {
            bail!("max-subtasks must be greater than 0");
        }
        let fs_service = Arc::new(FsServiceImpl::new());
        let bazel_suite_configs = match execution_config.bazel_suite_configs {
            Some(path) => BazelConfigs::from_yaml_file(&path).unwrap_or_default(),
            None => BazelConfigs::default(),
        };
        let discovery_service = Arc::new(ResmokeProxy::new(
            execution_config.resmoke_command,
            execution_config.skip_covered_tests,
            execution_config.include_fully_disabled_feature_tests,
            bazel_suite_configs,
        ));
        let multiversion_service = Arc::new(MultiversionServiceImpl::new(
            discovery_service.get_multiversion_config()?,
        )?);
        let evg_config_service = Arc::new(execution_config.project_info.get_project_config()?);
        let evg_config_utils = Arc::new(EvgConfigUtilsImpl::new());
        let gen_fuzzer_service = Arc::new(GenFuzzerServiceImpl::new());
        let gen_sub_tasks_config = execution_config
            .project_info
            .get_generate_sub_tasks_config()?;
        let config_extraction_service = Arc::new(ConfigExtractionServiceImpl::new(
            evg_config_utils.clone(),
            multiversion_service.clone(),
            execution_config.generating_task.to_string(),
            gen_sub_tasks_config,
        ));
        let task_history_service = Arc::new(TaskHistoryServiceImpl::new(
            s3_client,
            execution_config.s3_test_stats_bucket.to_string(),
            execution_config.project_info.evg_project.clone(),
        ));
        let resmoke_config_actor =
            Arc::new(tokio::sync::Mutex::new(ResmokeConfigActorService::new(
                discovery_service.clone(),
                fs_service.clone(),
                execution_config
                    .target_directory
                    .to_str()
                    .expect("Unexpected target directory"),
                32,
            )));
        let enterprise_dir = evg_config_service.get_module_dir(ENTERPRISE_MODULE);
        let gen_resmoke_config =
            GenResmokeConfig::new(execution_config.use_task_split_fallback, enterprise_dir);
        let gen_resmoke_task_service = Arc::new(GenResmokeTaskServiceImpl::new(
            task_history_service,
            discovery_service.clone(),
            resmoke_config_actor.clone(),
            multiversion_service,
            gen_resmoke_config,
            execution_config.subtask_limits,
            execution_config
                .target_directory
                .to_str()
                .unwrap_or("")
                .to_string(),
            execution_config.max_sub_tasks,
        ));
        let gen_task_service = Arc::new(GenerateTasksServiceImpl::new(
            evg_config_service.clone(),
            evg_config_utils.clone(),
            gen_fuzzer_service,
            gen_resmoke_task_service.clone(),
            config_extraction_service.clone(),
            execution_config.gen_burn_in,
            execution_config.target_variant.clone(),
            execution_config.target_task.clone(),
        ));

        let burn_in_discovery = Arc::new(BurnInProxy::new(
            execution_config.burn_in_tests_command,
            &execution_config.project_info.evg_project_location,
        ));
        let burn_in_service = Arc::new(BurnInServiceImpl::new(
            burn_in_discovery,
            gen_resmoke_task_service,
            config_extraction_service,
            evg_config_utils.clone(),
        ));

        Ok(Self {
            evg_config_utils,
            evg_config_service,
            test_discovery: discovery_service,
            gen_task_service,
            resmoke_config_actor,
            burn_in_service,
            batch_test_discovery: execution_config.batch_test_discovery,
            target_variant: execution_config.target_variant.clone(),
            target_task: execution_config.target_task.clone(),
        })
    }
}

/// A container for configuration generated for a build variant.
#[derive(Debug, Clone)]
struct GeneratedConfig {
    /// References to generated tasks that should be included.
    pub gen_task_specs: Vec<TaskRef>,
    /// Display tasks that should be created.
    pub display_tasks: Vec<DisplayTask>,
}

impl GeneratedConfig {
    /// Create an empty instance of generated configuration.
    pub fn new() -> Self {
        Self {
            gen_task_specs: vec![],
            display_tasks: vec![],
        }
    }
}

/// Discover the tests of every resmoke-generated suite up front with batched resmoke
/// invocations, seeding the test discovery cache.
///
/// Multiversion-generate tasks never discover their base suite, only the per-old-version
/// suites listed in their "initialize multiversion tasks" vars, so those are the names that
/// get warmed for them. They are warmed in batches of their own: a suite that resmoke
/// rejects fails its whole batch, and keeping them apart means such a failure can only
/// send multiversion suites back to lazy discovery.
fn prewarm_test_discovery(deps: &Dependencies) -> Result<()> {
    let (mut suites, mut multiversion_suites) = suites_to_prewarm(deps);
    suites.sort();
    suites.dedup();
    multiversion_suites.sort();
    multiversion_suites.dedup();
    multiversion_suites.retain(|suite| suites.binary_search(suite).is_err());

    event!(
        Level::INFO,
        num_suites = suites.len(),
        num_multiversion_suites = multiversion_suites.len(),
        "Prewarming test discovery cache with batched discovery"
    );
    let mut suite_groups = vec![suites];
    if !multiversion_suites.is_empty() {
        suite_groups.push(multiversion_suites);
    }
    deps.test_discovery.prewarm(&suite_groups)
}

/// Collect the suites that generation will discover, split into the suites of regular
/// generated tasks and the per-old-version suites of multiversion-generate tasks.
///
/// Suites are named the way generation looks them up: bazel-based suites by their bazel
/// target, all others by suite name.
fn suites_to_prewarm(deps: &Dependencies) -> (Vec<String>, Vec<String>) {
    let task_map = deps.evg_config_service.get_task_def_map();
    // When a target build variant is specified, only prewarm discovery for the suites that
    // variant runs, so batch discovery doesn't negate the iteration speedup.
    let target_variant_tasks: Option<HashSet<String>> = deps.target_variant.as_ref().map(|name| {
        deps.evg_config_service
            .get_build_variant_map()
            .get(name)
            .map(|bv| bv.tasks.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default()
    });

    let mut suites = vec![];
    let mut multiversion_suites = vec![];
    for task_def in task_map.values() {
        if let Some(target_variant_tasks) = &target_variant_tasks {
            if !target_variant_tasks.contains(&task_def.name) {
                continue;
            }
        }

        // When a target task is specified, only prewarm discovery for that suite.
        if let Some(target_task) = &deps.target_task {
            if !task_name_matches(target_task, &task_def.name) {
                continue;
            }
        }

        // Fuzzer tasks share the "generate resmoke tasks" function but their "suite"
        // var names a fuzzer configuration, not a resmoke suite, and fuzzer
        // generation never runs test discovery.
        if !deps.evg_config_utils.is_task_generated(task_def)
            || deps.evg_config_utils.is_task_fuzzer(task_def)
            || matches!(
                task_def.name.as_str(),
                BURN_IN_TESTS | BURN_IN_TASKS | BURN_IN_TAGS
            )
        {
            continue;
        }

        let tags = deps.evg_config_utils.get_task_tags(task_def);
        if tags.contains(MULTIVERSION) && !tags.contains(NO_MULTIVERSION_GENERATE_TASKS) {
            // The base suite name of a multiversion-generate task may not exist as a
            // resmoke suite at all. Every listed old version is warmed, including ones
            // that no build variant ends up running; that only costs discovery time.
            multiversion_suites.extend(
                deps.evg_config_utils
                    .get_multiversion_generate_tasks(task_def)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|mv_task| mv_task.bazel_target.unwrap_or(mv_task.suite_name)),
            );
        } else {
            // Bazel-based suites are discovered by their bazel target rather than the
            // resolved suite name.
            suites.push(
                deps.evg_config_utils
                    .get_gen_task_var(task_def, "suite")
                    .filter(|suite| suite.starts_with("//"))
                    .unwrap_or_else(|| deps.evg_config_utils.find_suite_name(task_def))
                    .to_string(),
            );
        }
    }

    (suites, multiversion_suites)
}

/// Remove the `depends_on` of tasks that every build variant reference overrides.
///
/// Evergreen prefers the dependencies on a task reference over those on the task definition, so
/// when all of a task's references set their own, the ones on the definition are never used.
///
/// # Arguments
///
/// * `tasks` - Generated task definitions to update.
/// * `build_variants` - Generated build variants that reference the tasks.
fn remove_overridden_task_dependencies(tasks: &mut [EvgTask], build_variants: &[BuildVariant]) {
    let mut references_by_task: HashMap<&str, Vec<&TaskRef>> = HashMap::new();
    for task_ref in build_variants.iter().flat_map(|bv| &bv.tasks) {
        references_by_task
            .entry(task_ref.name.as_str())
            .or_default()
            .push(task_ref);
    }

    for task in tasks {
        let always_overridden = references_by_task
            .get(task.name.as_str())
            .is_some_and(|refs| refs.iter().all(|r| overrides_dependencies(r)));
        if always_overridden {
            task.depends_on = None;
        }
    }
}

/// Whether a task reference sets its own dependencies. Evergreen ignores an empty list.
fn overrides_dependencies(task_ref: &TaskRef) -> bool {
    task_ref
        .depends_on
        .as_ref()
        .is_some_and(|dependencies| !dependencies.is_empty())
}

/// Remove the dependency on the task that generated the tasks.
///
/// `version_gen` creates the generated tasks, so they can only exist once it has started. Waiting
/// for it to finish adds a dependency to every generated task reference for no benefit.
///
/// # Arguments
///
/// * `dependencies` - Dependencies of a task reference.
///
/// # Returns
///
/// The dependencies without the one on `version_gen`.
fn without_version_gen_dependency(dependencies: Vec<TaskDependency>) -> Vec<TaskDependency> {
    dependencies
        .into_iter()
        .filter(|dependency| {
            !(dependency.name == VERSION_GEN_TASK
                && dependency.variant.as_deref() == Some(VERSION_GEN_VARIANT))
        })
        .collect()
}

/// Create 'generate.tasks' configuration for all generated tasks in the provided evergreen
/// Create 'generate.tasks' configuration for all generated tasks in the provided evergreen
/// project configuration.
///
/// # Arguments
///
/// * `deps` - Dependencies needed to perform generation.
/// * `target_directory` - Directory to store generated configuration.
pub async fn generate_configuration(deps: &Dependencies, target_directory: &Path) -> Result<()> {
    let generate_tasks_service = deps.gen_task_service.clone();
    std::fs::create_dir_all(target_directory)?;

    if deps.batch_test_discovery {
        prewarm_test_discovery(deps)?;
    }

    // We are going to do 2 passes through the project build variants. In this first pass, we
    // are actually going to create all the generated tasks that we discover.
    let generated_tasks = generate_tasks_service.build_generated_tasks(deps).await?;

    // Now that we have generated all the tasks we want to make another pass through all the
    // build variants and add references to the generated tasks that each build variant includes.
    let generated_build_variants =
        generate_tasks_service.generate_build_variants(deps, generated_tasks.clone())?;

    let mut task_defs: Vec<EvgTask> = {
        let generated_tasks = generated_tasks.lock().unwrap();
        generated_tasks
            .values()
            .flat_map(|g| g.sub_tasks())
            .map(|s| s.evg_task)
            .collect()
    };
    remove_overridden_task_dependencies(&mut task_defs, &generated_build_variants);

    let gen_evg_project = EvgProject {
        buildvariants: generated_build_variants.to_vec(),
        tasks: task_defs,
        ..Default::default()
    };

    let mut config_file = target_directory.to_path_buf();
    config_file.push("evergreen_config.json");
    std::fs::write(config_file, serde_json::to_string_pretty(&gen_evg_project)?)?;
    let mut resmoke_config_actor = deps.resmoke_config_actor.lock().await;
    let failures = resmoke_config_actor.flush().await?;
    if !failures.is_empty() {
        bail!(format!(
            "Encountered errors writing resmoke configuration files: {:?}",
            failures
        ));
    }
    Ok(())
}

/// A service for generating tasks.
#[async_trait]
trait GenerateTasksService: Sync + Send {
    /// Build task definition for all tasks
    ///
    /// # Arguments
    ///
    /// * `deps` - Service dependencies.
    ///
    /// Returns
    ///
    /// Map of task names to generated task definitions.
    async fn build_generated_tasks(
        &self,
        deps: &Dependencies,
    ) -> Result<Arc<Mutex<GenTaskCollection>>>;

    /// Create build variants definitions containing all the generated tasks for each build variant.
    ///
    /// # Arguments
    ///
    /// * `deps` - Service dependencies.
    /// * `generated_tasks` - Map of task names and their generated configuration.
    ///
    /// # Returns
    ///
    /// Vector of shrub build variants with generated task information.
    fn generate_build_variants(
        &self,
        deps: &Dependencies,
        generated_tasks: Arc<Mutex<GenTaskCollection>>,
    ) -> Result<Vec<BuildVariant>>;

    /// Generate the burn_in build variant information for a build variant.
    ///
    /// # Arguments
    ///
    /// * `burn_in_tag_build_variant_info` - A map of burn_in build variants to config information about them.
    /// * `build_variant` - The original build variant to generate burn_in information from.
    /// * `build_variant_map` - A map of build variant names to their definitions.
    ///
    /// # Returns
    ///
    /// Nothing, modifies the burn_in_tag_build_variant_info with new values.
    fn generate_burn_in_build_variant_info(
        &self,
        burn_in_tag_build_variant_info: &mut HashMap<String, BurnInTagBuildVariantInfo>,
        build_variant: &BuildVariant,
        build_variant_map: &HashMap<String, &BuildVariant>,
    );

    /// Generate a task for the given task definition.
    ///
    /// # Arguments
    ///
    /// * `task_def` - Task definition to base generated task on.
    /// * `build_variant` - Build Variant to base generated task on.
    ///
    /// # Returns
    ///
    /// Configuration for a generated task.
    async fn generate_task(
        &self,
        task_def: &EvgTask,
        build_variant: &BuildVariant,
    ) -> Result<Option<Box<dyn GeneratedSuite>>>;
}

struct GenerateTasksServiceImpl {
    evg_config_service: Arc<dyn EvgConfigService>,
    evg_config_utils: Arc<dyn EvgConfigUtils>,
    gen_fuzzer_service: Arc<dyn GenFuzzerService>,
    gen_resmoke_service: Arc<dyn GenResmokeTaskService>,
    config_extraction_service: Arc<dyn ConfigExtractionService>,
    gen_burn_in: bool,
    target_variant: Option<String>,
    target_task: Option<String>,
}

impl GenerateTasksServiceImpl {
    /// Create an instance of GenerateTasksServiceImpl.
    ///
    /// # Arguments
    ///
    /// * `evg_config_service` - Service to work with evergreen project configuration.
    /// * `evg_config_utils` - Utilities to work with evergreen project configuration.
    /// * `gen_fuzzer_service` - Service to generate fuzzer tasks.
    /// * `gen_resmoke_service` - Service for generating resmoke tasks.
    /// * `config_extraction_service` - Service to extraction configuration from evergreen config.
    /// * `gen_burn_in` - True if burn_in tasks should be generated.
    /// * `target_variant` - If set, only generate tasks for this build variant.
    /// * `target_task` - If set, only generate tasks matching this base task name.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        evg_config_service: Arc<dyn EvgConfigService>,
        evg_config_utils: Arc<dyn EvgConfigUtils>,
        gen_fuzzer_service: Arc<dyn GenFuzzerService>,
        gen_resmoke_service: Arc<dyn GenResmokeTaskService>,
        config_extraction_service: Arc<dyn ConfigExtractionService>,
        gen_burn_in: bool,
        target_variant: Option<String>,
        target_task: Option<String>,
    ) -> Self {
        Self {
            evg_config_service,
            evg_config_utils,
            gen_fuzzer_service,
            gen_resmoke_service,
            config_extraction_service,
            gen_burn_in,
            target_variant,
            target_task,
        }
    }
}

/// An implementation of GeneratorTasksService.
#[async_trait]
impl GenerateTasksService for GenerateTasksServiceImpl {
    /// Build task definition for all tasks
    ///
    /// # Arguments
    ///
    /// * `deps` - Service dependencies.
    ///
    /// Returns
    ///
    /// Map of task names to generated task definitions.
    async fn build_generated_tasks(
        &self,
        deps: &Dependencies,
    ) -> Result<Arc<Mutex<GenTaskCollection>>> {
        let _monitor = RemainingTaskMonitor::new();

        let build_variant_list = self.evg_config_service.sort_build_variants_by_required();
        // When a target build variant is specified, only iterate over that variant to
        // keep generation fast while iterating on a specific variant.
        let build_variant_list = match &self.target_variant {
            Some(target_variant) => build_variant_list
                .into_iter()
                .filter(|name| name == target_variant)
                .collect(),
            None => build_variant_list,
        };
        let build_variant_map = self.evg_config_service.get_build_variant_map();
        let task_map = Arc::new(self.evg_config_service.get_task_def_map());

        let mut thread_handles = vec![];

        let generated_tasks = Arc::new(Mutex::new(HashMap::new()));
        let mut seen_tasks = HashSet::new();
        for build_variant in &build_variant_list {
            let build_variant = build_variant_map.get(build_variant).unwrap();
            let is_enterprise = self
                .evg_config_utils
                .is_enterprise_build_variant(build_variant);
            let platform = self
                .evg_config_utils
                .infer_build_variant_platform(build_variant);
            for task in &build_variant.tasks {
                // When a target task is specified, only generate that task to keep
                // generation fast while iterating on a specific task. The target matches the generated
                // task's name (e.g. `sharding_auth_audit` for the `sharding_auth_audit_gen`
                // task).
                if let Some(target_task) = &self.target_task {
                    if !task_name_matches(target_task, &task.name) {
                        continue;
                    }
                }

                // Burn in tasks could be different for each build variant, so we will always
                // handle them.
                if self.gen_burn_in {
                    if task.name == BURN_IN_TESTS {
                        thread_handles.push(create_burn_in_worker(
                            deps,
                            task_map.clone(),
                            build_variant,
                            build_variant.name.clone(),
                            generated_tasks.clone(),
                        ));
                    }

                    if task.name == BURN_IN_TAGS {
                        for base_bv_name in self
                            .evg_config_utils
                            .resolve_burn_in_tag_build_variants(build_variant, &build_variant_map)
                        {
                            let base_build_variant = build_variant_map.get(&base_bv_name).unwrap();
                            let run_build_variant_name =
                                format!("{}-{}", base_build_variant.name, BURN_IN_BV_SUFFIX);
                            thread_handles.push(create_burn_in_worker(
                                deps,
                                task_map.clone(),
                                base_build_variant,
                                run_build_variant_name,
                                generated_tasks.clone(),
                            ));
                        }
                    }

                    if task.name == BURN_IN_TASKS {
                        thread_handles.push(create_burn_in_tasks_worker(
                            deps,
                            task_map.clone(),
                            build_variant,
                            generated_tasks.clone(),
                        ));
                    }

                    continue;
                }

                if task.name == BURN_IN_TESTS
                    || task.name == BURN_IN_TAGS
                    || task.name == BURN_IN_TASKS
                {
                    continue;
                }
                let gen_task_suffix = self
                    .evg_config_utils
                    .lookup_build_variant_expansion(UNIQUE_GEN_SUFFIX_EXPANSION, build_variant);
                // Skip tasks that have already been seen.
                let task_name = lookup_task_name(
                    is_enterprise,
                    &task.name,
                    &platform,
                    gen_task_suffix.as_deref(),
                );
                if seen_tasks.contains(&task_name) {
                    continue;
                }

                seen_tasks.insert(task_name);
                if let Some(task_def) = task_map.get(&task.name) {
                    if self.evg_config_utils.is_task_generated(task_def) {
                        // Spawn off a tokio task to do the actual generation work.
                        thread_handles.push(create_task_worker(
                            deps,
                            task_def,
                            build_variant,
                            generated_tasks.clone(),
                        ));
                    }
                }
            }
        }

        for handle in thread_handles {
            handle.await.unwrap();
        }

        event!(
            Level::INFO,
            "Finished creating task definitions for all tasks."
        );

        Ok(generated_tasks)
    }

    /// Generate a task for the given task definition.
    ///
    /// # Arguments
    ///
    /// * `task_def` - Task definition to base generated task on.
    /// * `build_variant` - Build Variant to base generated task on.
    ///
    /// # Returns
    ///
    /// Configuration for a generated task.
    async fn generate_task(
        &self,
        task_def: &EvgTask,
        build_variant: &BuildVariant,
    ) -> Result<Option<Box<dyn GeneratedSuite>>> {
        let generated_task = if self.evg_config_utils.is_task_fuzzer(task_def) {
            event!(Level::INFO, "Generating fuzzer: {}", task_def.name);

            let params = self
                .config_extraction_service
                .task_def_to_fuzzer_params(task_def, build_variant)?;

            Some(self.gen_fuzzer_service.generate_fuzzer_task(&params)?)
        } else {
            let is_enterprise = self
                .evg_config_utils
                .is_enterprise_build_variant(build_variant);
            let platform = self
                .evg_config_utils
                .infer_build_variant_platform(build_variant);
            event!(
                Level::INFO,
                "Generating resmoke task: {}, is_enterprise: {}, platform: {}",
                task_def.name,
                is_enterprise,
                platform
            );
            let params = self.config_extraction_service.task_def_to_resmoke_params(
                task_def,
                is_enterprise,
                Some(build_variant),
                Some(platform),
            )?;
            Some(
                self.gen_resmoke_service
                    .generate_resmoke_task(&params, build_variant)
                    .await?,
            )
        };

        Ok(generated_task)
    }

    /// Generate the burn_in build variant information for a build variant.
    ///
    /// # Arguments
    ///
    /// * `burn_in_tag_build_variant_info` - A map of burn_in build variants to config information about them.
    /// * `build_variant` - The original build variant to generate burn_in information from.
    /// * `build_variant_map` - A map of build variant names to their definitions.
    ///
    /// # Returns
    ///
    /// Nothing, modifies the burn_in_tag_build_variant_info with new values.
    fn generate_burn_in_build_variant_info(
        &self,
        burn_in_tag_build_variant_info: &mut HashMap<String, BurnInTagBuildVariantInfo>,
        build_variant: &BuildVariant,
        build_variant_map: &HashMap<String, &BuildVariant>,
    ) {
        let burn_in_tag_build_variants = self
            .evg_config_utils
            .resolve_burn_in_tag_build_variants(build_variant, build_variant_map);
        if burn_in_tag_build_variants.is_empty() {
            panic!(
            "`{}` build variant is either missing or has an empty list for the `{}` expansion. Set the expansion in your project's config to run {}.",
            build_variant.name, BURN_IN_TAG_INCLUDE_BUILD_VARIANTS, BURN_IN_TAGS
        )
        }

        let compile_task_dependency = self
            .evg_config_utils
            .lookup_build_variant_expansion(
                BURN_IN_TAG_COMPILE_TASK_DEPENDENCY,
                build_variant,
            ).unwrap_or_else(|| {
                panic!(
                    "`{}` build variant is missing the `{}` expansion to run `{}`. Set the expansion in your project's config to continue.",
                    build_variant.name, BURN_IN_TAG_COMPILE_TASK_DEPENDENCY, BURN_IN_TAGS
                )
            });

        for variant in burn_in_tag_build_variants {
            if !build_variant_map.contains_key(&variant) {
                panic!("`{}` is trying to create a build variant that does not exist: {}. Check the {} expansion in this variant.",
                build_variant.name, variant, BURN_IN_TAG_INCLUDE_BUILD_VARIANTS)
            }
            let bv_info = burn_in_tag_build_variant_info
                .entry(variant.clone())
                .or_insert(BurnInTagBuildVariantInfo {
                    compile_task_dependency: compile_task_dependency.clone(),
                });
            if bv_info.compile_task_dependency != compile_task_dependency {
                panic!(
                    "`{}` is trying to set a different compile task dependency than already exists for `{}`. Check the `{}` expansions in your config.",
                build_variant.name, variant, BURN_IN_TAG_COMPILE_TASK_DEPENDENCY
            )
            }
        }
    }

    /// Create build variants definitions containing all the generated tasks for each build variant.
    ///
    /// # Arguments
    ///
    /// * `deps` - Service dependencies.
    /// * `generated_tasks` - Map of task names and their generated configuration.
    ///
    /// # Returns
    ///
    /// Vector of shrub build variants with generated task information.
    fn generate_build_variants(
        &self,
        deps: &Dependencies,
        generated_tasks: Arc<Mutex<GenTaskCollection>>,
    ) -> Result<Vec<BuildVariant>> {
        let mut generated_build_variants = vec![];
        let mut burn_in_tag_build_variant_info: HashMap<String, BurnInTagBuildVariantInfo> =
            HashMap::new();

        let build_variant_map = self.evg_config_service.get_build_variant_map();
        for (bv_name, build_variant) in &build_variant_map {
            // When a target build variant is specified, only generate configuration for that
            // variant to keep generation fast while iterating on a specific variant.
            if let Some(target_variant) = &self.target_variant {
                if bv_name != target_variant {
                    continue;
                }
            }
            let is_enterprise = self
                .evg_config_utils
                .is_enterprise_build_variant(build_variant);
            let platform = self
                .evg_config_utils
                .infer_build_variant_platform(build_variant);
            let mut gen_config = GeneratedConfig::new();
            let mut generating_tasks = vec![];
            let mut includes_multiversion_tasks = false;
            // Multiversion sub-tasks are generated once per gen task (see the `seen_tasks`
            // dedupe in `build_generated_tasks`), using the first build variant's context.
            // Apply this variant's own `last_versions` policy when attaching them, so a
            // variant-level override on one variant cannot leak its sub-tasks to others.
            let allowed_multiversion_versions = self
                .config_extraction_service
                .allowed_multiversion_versions(build_variant);
            let keep_sub_task = |sub_task: &GeneratedSubTask| {
                if allowed_multiversion_versions.is_empty() {
                    return true;
                }
                multiversion_old_version(sub_task).map_or(true, |version| {
                    allowed_multiversion_versions.contains(&version)
                })
            };
            for task in &build_variant.tasks {
                if task.name == BURN_IN_TAGS {
                    if self.gen_burn_in {
                        self.generate_burn_in_build_variant_info(
                            &mut burn_in_tag_build_variant_info,
                            build_variant,
                            &build_variant_map,
                        );
                    }
                    generating_tasks.push(BURN_IN_TAGS);
                    continue;
                }

                let generated_tasks = generated_tasks.lock().unwrap();

                let task_name = if task.name == BURN_IN_TESTS {
                    format!("{}-{}", BURN_IN_TESTS_PREFIX, bv_name)
                } else if task.name == BURN_IN_TASKS {
                    format!("{}-{}", BURN_IN_TASKS_PREFIX, bv_name)
                } else {
                    let gen_task_suffix = self
                        .evg_config_utils
                        .lookup_build_variant_expansion(UNIQUE_GEN_SUFFIX_EXPANSION, build_variant);
                    lookup_task_name(
                        is_enterprise,
                        &task.name,
                        &platform,
                        gen_task_suffix.as_deref(),
                    )
                };

                if let Some(generated_task) = generated_tasks.get(&task_name) {
                    let large_distro = self
                        .config_extraction_service
                        .determine_large_distro(generated_task.as_ref(), build_variant)?;

                    generating_tasks.push(&task.name);
                    let display_task = generated_task.build_display_task_filtered(&keep_sub_task);
                    if !display_task.execution_tasks.is_empty() {
                        gen_config.display_tasks.push(display_task);
                    }

                    // If a task is a multiversion task and it has dependencies overriden on the task
                    // reference of the build variant, add the MULTIVERSION_BINARY_SELECTION task to
                    // those overrides too.
                    let mut task_ref_dependencies = self
                        .evg_config_utils
                        .get_task_ref_dependencies(&task.name, build_variant)
                        .map(without_version_gen_dependency);

                    if generated_task.is_multiversion() && task_ref_dependencies.is_some() {
                        task_ref_dependencies = Some(
                            [
                                task_ref_dependencies.unwrap(),
                                vec![TaskDependency {
                                    name: MULTIVERSION_BINARY_SELECTION.to_string(),
                                    variant: None,
                                }],
                            ]
                            .concat(),
                        );
                    } else {
                        task_ref_dependencies = None;
                    }

                    if generated_task.sub_tasks().iter().any(|sub_task| {
                        keep_sub_task(sub_task) && is_multiversion_sub_task(sub_task)
                    }) {
                        includes_multiversion_tasks = true;
                    }

                    gen_config
                        .gen_task_specs
                        .extend(generated_task.build_task_ref_filtered(
                            large_distro,
                            task_ref_dependencies,
                            &keep_sub_task,
                        ));
                }
            }

            // If any generated task is multiversion, ensure the
            // MULTIVERSION_BINARY_SELECTION task is added to the build variant.
            if includes_multiversion_tasks {
                gen_config.gen_task_specs.push(TaskRef {
                    name: MULTIVERSION_BINARY_SELECTION.to_string(),
                    distros: None,
                    activate: Some(false),
                    depends_on: None,
                });
            }

            if !generating_tasks.is_empty() {
                // Put all the "_gen" tasks into a display task to hide them from view.
                gen_config.display_tasks.push(DisplayTask {
                    name: GENERATOR_TASKS.to_string(),
                    execution_tasks: generating_tasks
                        .into_iter()
                        .map(|s| s.to_string())
                        .collect(),
                });

                let gen_build_variant = BuildVariant {
                    name: bv_name.clone(),
                    tasks: gen_config.gen_task_specs.clone(),
                    display_tasks: Some(gen_config.display_tasks.clone()),
                    activate: Some(false),
                    ..Default::default()
                };
                generated_build_variants.push(gen_build_variant);
            }
        }

        for (base_bv_name, bv_info) in burn_in_tag_build_variant_info {
            let generated_tasks = generated_tasks.lock().unwrap();
            let base_build_variant = build_variant_map.get(&base_bv_name).unwrap();
            let run_build_variant_name =
                format!("{}-{}", base_build_variant.name, BURN_IN_BV_SUFFIX);
            let task_name = format!("{}-{}", BURN_IN_TESTS_PREFIX, run_build_variant_name);

            if let Some(generated_task) = generated_tasks.get(&task_name) {
                generated_build_variants.push(
                    deps.burn_in_service.generate_burn_in_tags_build_variant(
                        base_build_variant,
                        run_build_variant_name,
                        generated_task.as_ref(),
                        bv_info.compile_task_dependency,
                    )?,
                );
            }
        }

        event!(
            Level::INFO,
            "Finished creating build variant definitions containing all the generated tasks."
        );

        Ok(generated_build_variants)
    }
}

/// Determine the task name to use.
///
/// We append "enterprise" to tasks run on enterprise module build variants, so they don't
/// conflict with the normal tasks.
///
/// # Arguments
///
/// * `is_enterprise` - Whether the task is for an enterprise build variant.
/// * `task` - Name of task.
/// * `platform` - Platform that task will run on.
///
/// # Returns
///
/// Name to use for task.
fn lookup_task_name(
    is_enterprise: bool,
    task_name: &str,
    platform: &str,
    unique_gen_suffix: Option<&str>,
) -> String {
    if is_enterprise {
        format!(
            "{}-{}-{}{}",
            task_name,
            platform,
            ENTERPRISE_MODULE,
            unique_gen_suffix.unwrap_or("")
        )
    } else {
        format!(
            "{}-{}{}",
            task_name,
            platform,
            unique_gen_suffix.unwrap_or("")
        )
    }
}

/// Runs a task that will periodically report the number of active tasks since the monitor was created.
struct RemainingTaskMonitor {
    handle: JoinHandle<()>,
}

impl RemainingTaskMonitor {
    pub fn new() -> Self {
        let metrics = Handle::current().metrics();
        let offset = metrics.num_alive_tasks() + 1; // + 1 to include the task spawned below.
        let handle = tokio::spawn(async move {
            loop {
                time::sleep(time::Duration::from_secs(60)).await;
                event!(
                    Level::INFO,
                    "Waiting on {} generate tasks to finish...",
                    Handle::current().metrics().num_alive_tasks() - offset
                );
            }
        });

        Self { handle }
    }
}
impl Drop for RemainingTaskMonitor {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Spawn a tokio task to perform the task generation work.
///
/// # Arguments
///
/// * `deps` - Service dependencies.
/// * `task_def` - Evergreen task definition to base generated task off.
/// * `build_variant` - Build variant to query timing information from.
/// * `generated_tasks` - Map to stored generated to in.
///
/// # Returns
///
/// Handle to created tokio worker.
fn create_task_worker(
    deps: &Dependencies,
    task_def: &EvgTask,
    build_variant: &BuildVariant,
    generated_tasks: Arc<Mutex<GenTaskCollection>>,
) -> tokio::task::JoinHandle<()> {
    let generate_task_service = deps.gen_task_service.clone();
    let evg_config_utils = deps.evg_config_utils.clone();
    let task_def = task_def.clone();
    let build_variant = build_variant.clone();
    let generated_tasks = generated_tasks.clone();

    tokio::spawn(async move {
        let generated_task = generate_task_service
            .generate_task(&task_def, &build_variant)
            .await
            .unwrap();

        let is_enterprise = evg_config_utils.is_enterprise_build_variant(&build_variant);
        let platform = evg_config_utils.infer_build_variant_platform(&build_variant);
        let gen_task_suffix = evg_config_utils
            .lookup_build_variant_expansion(UNIQUE_GEN_SUFFIX_EXPANSION, &build_variant);
        let task_name = lookup_task_name(
            is_enterprise,
            &task_def.name,
            &platform,
            gen_task_suffix.as_deref(),
        );

        if let Some(generated_task) = generated_task {
            insert_generated_task(&generated_tasks, task_name, generated_task);
        }
    })
}

/// Spawn a tokio task to perform the burn_in_test generation work.
///
/// # Arguments
///
/// * `deps` - Service dependencies.
/// * `task_map` - Map of task definitions in evergreen project configuration.
/// * `build_variant` - Build variant to query timing information from.
/// * `run_build_variant_name` - Build variant name to run burn_in_tests task on.
/// * `generated_tasks` - Map to stored generated tasks in.
///
/// # Returns
///
/// Handle to created tokio worker.
fn create_burn_in_worker(
    deps: &Dependencies,
    task_map: Arc<HashMap<String, EvgTask>>,
    build_variant: &BuildVariant,
    run_build_variant_name: String,
    generated_tasks: Arc<Mutex<GenTaskCollection>>,
) -> tokio::task::JoinHandle<()> {
    let burn_in_service = deps.burn_in_service.clone();
    let build_variant = build_variant.clone();
    let generated_tasks = generated_tasks.clone();

    tokio::spawn(async move {
        let generated_task = burn_in_service
            .generate_burn_in_suite(&build_variant, &run_build_variant_name, task_map)
            .unwrap();

        let task_name = format!("{}-{}", BURN_IN_TESTS_PREFIX, run_build_variant_name);

        insert_generated_task(&generated_tasks, task_name, generated_task);
    })
}

/// Spawn a tokio task to perform the burn_in_tasks generation work.
///
/// # Arguments
///
/// * `deps` - Service dependencies.
/// * `task_map` - Map of task definitions in evergreen project configuration.
/// * `build_variant` - Build variant to query timing information from.
/// * `generated_tasks` - Map to stored generated tasks in.
///
/// # Returns
///
/// Handle to created tokio worker.
fn create_burn_in_tasks_worker(
    deps: &Dependencies,
    task_map: Arc<HashMap<String, EvgTask>>,
    build_variant: &BuildVariant,
    generated_tasks: Arc<Mutex<GenTaskCollection>>,
) -> tokio::task::JoinHandle<()> {
    let burn_in_service = deps.burn_in_service.clone();
    let build_variant = build_variant.clone();
    let generated_tasks = generated_tasks.clone();

    tokio::spawn(async move {
        let generated_task = burn_in_service
            .generate_burn_in_tasks_suite(&build_variant, task_map)
            .unwrap();

        let task_name = format!("{}-{}", BURN_IN_TASKS_PREFIX, build_variant.name);

        insert_generated_task(&generated_tasks, task_name, generated_task);
    })
}

/// Insert a generated task into the collection. Suites with no sub-tasks are skipped.
///
/// Suite sizing is handled upstream by the resmoke task service (e.g. `max_sub_tasks`
/// limits the sub-tasks per task), so suites inserted here are always consistent with the
/// resmoke config files written.
fn insert_generated_task(
    generated_tasks: &Mutex<GenTaskCollection>,
    task_name: String,
    generated_task: Box<dyn GeneratedSuite>,
) {
    if !generated_task.sub_tasks().is_empty() {
        generated_tasks
            .lock()
            .unwrap()
            .insert(task_name, generated_task);
    }
}

/// Check whether a user-supplied target task matches a task definition name.
///
/// Generated tasks are named `<task>_gen` in the project config but produce generated
/// tasks named `<task>`, so either form is accepted.
fn task_name_matches(target: &str, task_name: &str) -> bool {
    task_name == target || task_name.strip_suffix("_gen") == Some(target)
}

pub async fn build_s3_client() -> aws_sdk_s3::Client {
    let region_provider = RegionProviderChain::default_provider().or_else("us-east-1");

    let timeout_config = TimeoutConfig::builder()
        .operation_timeout(Duration::from_secs(120))
        .operation_attempt_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(15))
        .build();

    let retry_config = RetryConfig::standard().with_max_attempts(3);

    let config = aws_config::defaults(BehaviorVersion::latest())
        .timeout_config(timeout_config)
        .retry_config(retry_config)
        .region(region_provider)
        .load()
        .await;

    aws_sdk_s3::Client::new(&config)
}

#[cfg(test)]
mod tests {
    use maplit::hashmap;
    use rstest::rstest;
    use shrub_rs::models::{
        commands::fn_call_with_params, params::ParamValue, task::TaskDependency,
    };

    use crate::{
        evergreen::evg_config_utils::MultiversionGenerateTaskConfig,
        task_types::{
            fuzzer_tasks::FuzzerGenTaskParams,
            generated_suite::GeneratedSubTask,
            multiversion::MultiversionService,
            resmoke_tasks::{
                GeneratedResmokeSuite, ResmokeGenParams, ResmokeSuiteGenerationInfo, SubSuite,
            },
        },
    };

    use super::*;

    struct MockConfigService {}
    impl EvgConfigService for MockConfigService {
        fn get_build_variant_map(&self) -> HashMap<String, &BuildVariant> {
            todo!()
        }

        fn get_task_def_map(&self) -> HashMap<String, EvgTask> {
            todo!()
        }

        fn sort_build_variants_by_required(&self) -> Vec<String> {
            todo!()
        }

        fn get_module_dir(&self, _module_name: &str) -> Option<String> {
            todo!()
        }
    }

    struct MockGenFuzzerService {}
    impl GenFuzzerService for MockGenFuzzerService {
        fn generate_fuzzer_task(
            &self,
            _params: &FuzzerGenTaskParams,
        ) -> Result<Box<dyn GeneratedSuite>> {
            todo!()
        }
    }
    struct MockGenResmokeTasksService {}
    #[async_trait]
    impl GenResmokeTaskService for MockGenResmokeTasksService {
        async fn generate_resmoke_task(
            &self,
            _params: &ResmokeGenParams,
            _build_variant: &BuildVariant,
        ) -> Result<Box<dyn GeneratedSuite>> {
            todo!()
        }

        fn build_resmoke_sub_task(
            &self,
            _sub_suite: &SubSuite,
            _total_sub_suites: usize,
            _params: &ResmokeGenParams,
            _suite_override: Option<String>,
        ) -> GeneratedSubTask {
            todo!()
        }
    }

    fn build_mock_generate_tasks_service() -> GenerateTasksServiceImpl {
        let evg_config_utils = Arc::new(EvgConfigUtilsImpl::new());
        GenerateTasksServiceImpl::new(
            Arc::new(MockConfigService {}),
            evg_config_utils.clone(),
            Arc::new(MockGenFuzzerService {}),
            Arc::new(MockGenResmokeTasksService {}),
            Arc::new(ConfigExtractionServiceImpl::new(
                evg_config_utils,
                Arc::new(MockMultiversionService {}),
                "generating_task".to_string(),
                None,
            )),
            false,
            None,
            None,
        )
    }

    // tests for lookup_task_name.
    #[rstest]
    #[case(false, "my_task", "my_platform", "my_task-my_platform")]
    #[case(true, "my_task", "my_platform", "my_task-my_platform-enterprise")]
    fn test_lookup_task_name_should_use_enterprise_when_specified(
        #[case] is_enterprise: bool,
        #[case] task_name: &str,
        #[case] platform: &str,
        #[case] expected_task_name: &str,
    ) {
        assert_eq!(
            lookup_task_name(is_enterprise, task_name, platform, None),
            expected_task_name.to_string()
        );
    }

    struct MockEvgConfigUtils {}
    impl EvgConfigUtils for MockEvgConfigUtils {
        fn get_multiversion_generate_tasks(
            &self,
            _task: &EvgTask,
        ) -> Option<Vec<MultiversionGenerateTaskConfig>> {
            todo!()
        }
        fn is_task_generated(&self, _task: &EvgTask) -> bool {
            todo!()
        }

        fn is_task_fuzzer(&self, _task: &EvgTask) -> bool {
            todo!()
        }

        fn find_suite_name<'a>(&self, _task: &'a EvgTask) -> &'a str {
            todo!()
        }

        fn get_task_tags(&self, _task: &EvgTask) -> HashSet<String> {
            todo!()
        }

        fn get_task_dependencies(&self, _task: &EvgTask) -> Vec<String> {
            todo!()
        }

        fn get_task_ref_dependencies(
            &self,
            _task_name: &str,
            _build_variant: &BuildVariant,
        ) -> Option<Vec<TaskDependency>> {
            todo!()
        }

        fn get_gen_task_var<'a>(&self, _task: &'a EvgTask, _var: &str) -> Option<&'a str> {
            todo!()
        }

        fn get_gen_task_vars(
            &self,
            _task: &EvgTask,
        ) -> Option<HashMap<String, shrub_rs::models::params::ParamValue>> {
            todo!()
        }

        fn translate_run_var(
            &self,
            _run_var: &str,
            _build_variantt: &BuildVariant,
        ) -> Option<String> {
            todo!()
        }

        fn lookup_build_variant_expansion(
            &self,
            _name: &str,
            _build_variant: &BuildVariant,
        ) -> Option<String> {
            todo!()
        }

        fn lookup_and_split_by_whitespace_build_variant_expansion(
            &self,
            _name: &str,
            _build_variant: &BuildVariant,
        ) -> Vec<String> {
            todo!()
        }

        fn resolve_burn_in_tag_build_variants(
            &self,
            _build_variant: &BuildVariant,
            _build_variant_map: &HashMap<String, &BuildVariant>,
        ) -> Vec<String> {
            todo!()
        }

        fn lookup_required_param_str(
            &self,
            _task_def: &EvgTask,
            _run_varr: &str,
        ) -> Result<String> {
            todo!()
        }

        fn lookup_required_param_u64(&self, _task_def: &EvgTask, _run_varr: &str) -> Result<u64> {
            todo!()
        }

        fn lookup_required_param_bool(&self, _task_def: &EvgTask, _run_var: &str) -> Result<bool> {
            todo!()
        }

        fn lookup_default_param_bool(
            &self,
            _task_def: &EvgTask,
            _run_var: &str,
            _default: bool,
        ) -> Result<bool> {
            todo!()
        }

        fn lookup_default_param_str(
            &self,
            _task_def: &EvgTask,
            _run_var: &str,
            _default: &str,
        ) -> String {
            todo!()
        }

        fn lookup_optional_param_u64(
            &self,
            _task_def: &EvgTask,
            _run_var: &str,
        ) -> Result<Option<u64>> {
            todo!()
        }

        fn is_enterprise_build_variant(&self, _build_variant: &BuildVariant) -> bool {
            todo!()
        }

        fn infer_build_variant_platform(&self, _build_variant: &BuildVariant) -> String {
            todo!()
        }
    }

    struct MockResmokeConfigActorService {}
    #[async_trait]
    impl ResmokeConfigActor for MockResmokeConfigActorService {
        async fn write_sub_suite(&mut self, _gen_suite: &ResmokeSuiteGenerationInfo) {
            todo!()
        }

        async fn flush(&mut self) -> Result<Vec<String>> {
            todo!()
        }
    }

    struct MockMultiversionService {}
    impl MultiversionService for MockMultiversionService {
        fn exclude_tags_for_task(&self, _task_name: &str, _mv_mode: Option<String>) -> String {
            todo!()
        }
        fn filter_multiversion_generate_tasks(
            &self,
            multiversion_generate_tasks: Option<Vec<MultiversionGenerateTaskConfig>>,
            _last_versions_expansion: Option<String>,
        ) -> Option<Vec<MultiversionGenerateTaskConfig>> {
            return multiversion_generate_tasks;
        }
        fn effective_last_versions(&self, _last_versions_expansion: Option<String>) -> Vec<String> {
            Vec::new()
        }
    }

    struct MockBurnInService {
        sub_suites: Vec<GeneratedSubTask>,
    }
    impl BurnInService for MockBurnInService {
        fn generate_burn_in_suite(
            &self,
            _build_variant: &BuildVariant,
            _run_build_variant_name: &str,
            _task_map: Arc<HashMap<String, EvgTask>>,
        ) -> Result<Box<dyn GeneratedSuite>> {
            Ok(Box::new(GeneratedResmokeSuite {
                task_name: "burn_in_tests".to_string(),
                sub_suites: self.sub_suites.clone(),
            }))
        }

        fn generate_burn_in_tags_build_variant(
            &self,
            _base_build_variant: &BuildVariant,
            _run_build_variant_name: String,
            _generated_task: &dyn GeneratedSuite,
            _compile_task_dependency: String,
        ) -> Result<BuildVariant> {
            todo!()
        }

        fn generate_burn_in_tasks_suite(
            &self,
            _build_variant: &BuildVariant,
            _task_map: Arc<HashMap<String, EvgTask>>,
        ) -> Result<Box<dyn GeneratedSuite>> {
            Ok(Box::new(GeneratedResmokeSuite {
                task_name: "burn_in_tasks".to_string(),
                sub_suites: self.sub_suites.clone(),
            }))
        }
    }

    fn build_mocked_burn_in_service(sub_suites: Vec<GeneratedSubTask>) -> MockBurnInService {
        MockBurnInService {
            sub_suites: sub_suites.clone(),
        }
    }

    struct MockTestDiscovery {}
    impl TestDiscovery for MockTestDiscovery {
        fn discover_tests(&self, _suite_name: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }

        fn get_suite_config(
            &self,
            _suite_name: &str,
        ) -> Result<crate::resmoke::resmoke_suite::ResmokeSuiteConfig> {
            todo!()
        }

        fn get_multiversion_config(
            &self,
        ) -> Result<crate::resmoke::resmoke_proxy::MultiversionConfig> {
            todo!()
        }
    }

    fn build_mocked_dependencies(burn_in_service: MockBurnInService) -> Dependencies {
        Dependencies {
            evg_config_utils: Arc::new(MockEvgConfigUtils {}),
            evg_config_service: Arc::new(MockConfigService {}),
            test_discovery: Arc::new(MockTestDiscovery {}),
            gen_task_service: Arc::new(build_mock_generate_tasks_service()),
            resmoke_config_actor: Arc::new(tokio::sync::Mutex::new(
                MockResmokeConfigActorService {},
            )),
            burn_in_service: Arc::new(burn_in_service),
            batch_test_discovery: false,
            target_variant: None,
            target_task: None,
        }
    }

    // tests for create_burn_in_worker.
    #[tokio::test]
    async fn test_create_burn_in_worker_should_add_task_when_burn_in_suites_are_present() {
        let mock_burn_in_service = build_mocked_burn_in_service(vec![GeneratedSubTask {
            evg_task: EvgTask {
                ..Default::default()
            },
            ..Default::default()
        }]);
        let mock_deps = build_mocked_dependencies(mock_burn_in_service);
        let task_map = Arc::new(HashMap::new());
        let generated_tasks = Arc::new(Mutex::new(HashMap::new()));

        let thread_handle = create_burn_in_worker(
            &mock_deps,
            task_map.clone(),
            &BuildVariant {
                ..Default::default()
            },
            "run_bv_name".to_string(),
            generated_tasks.clone(),
        );
        thread_handle.await.unwrap();

        assert_eq!(
            generated_tasks
                .lock()
                .unwrap()
                .contains_key(&format!("{}-{}", BURN_IN_TESTS_PREFIX, "run_bv_name")),
            true
        );
    }

    #[tokio::test]
    async fn test_create_burn_in_worker_should_not_add_task_when_burn_in_suites_are_absent() {
        let mock_burn_in_service = build_mocked_burn_in_service(vec![]);
        let mock_deps = build_mocked_dependencies(mock_burn_in_service);
        let task_map = Arc::new(HashMap::new());
        let generated_tasks = Arc::new(Mutex::new(HashMap::new()));

        let thread_handle = create_burn_in_worker(
            &mock_deps,
            task_map.clone(),
            &BuildVariant {
                ..Default::default()
            },
            "run_bv_name".to_string(),
            generated_tasks.clone(),
        );
        thread_handle.await.unwrap();

        assert_eq!(
            generated_tasks
                .lock()
                .unwrap()
                .contains_key(&format!("{}-{}", BURN_IN_TESTS_PREFIX, "run_bv_name")),
            false
        );
    }

    // tests for remove_overridden_task_dependencies.
    fn task_with_dependency(name: &str) -> EvgTask {
        EvgTask {
            name: name.to_string(),
            depends_on: Some(vec![TaskDependency {
                name: "archive_dist_test".to_string(),
                variant: None,
            }]),
            ..Default::default()
        }
    }

    fn task_ref_with_dependency(name: &str, overridden: bool) -> TaskRef {
        TaskRef {
            name: name.to_string(),
            depends_on: overridden.then(|| {
                vec![TaskDependency {
                    name: "other".to_string(),
                    variant: None,
                }]
            }),
            distros: None,
            activate: None,
        }
    }

    fn variant_with_refs(refs: Vec<TaskRef>) -> BuildVariant {
        BuildVariant {
            tasks: refs,
            ..Default::default()
        }
    }

    #[rstest]
    #[case(vec![true], true)]
    #[case(vec![true, true], true)]
    #[case(vec![true, false], false)]
    #[case(vec![false], false)]
    #[case(vec![], false)]
    fn test_remove_overridden_task_dependencies(
        #[case] ref_overrides: Vec<bool>,
        #[case] expect_removed: bool,
    ) {
        let mut tasks = vec![task_with_dependency("my_task")];
        let variants: Vec<BuildVariant> = ref_overrides
            .into_iter()
            .map(|overridden| {
                variant_with_refs(vec![task_ref_with_dependency("my_task", overridden)])
            })
            .collect();

        remove_overridden_task_dependencies(&mut tasks, &variants);

        assert_eq!(tasks[0].depends_on.is_none(), expect_removed);
    }

    #[test]
    fn test_remove_overridden_task_dependencies_ignores_empty_overrides() {
        let mut empty_override = task_ref_with_dependency("my_task", true);
        empty_override.depends_on = Some(vec![]);
        let mut tasks = vec![task_with_dependency("my_task")];

        remove_overridden_task_dependencies(&mut tasks, &[variant_with_refs(vec![empty_override])]);

        assert!(tasks[0].depends_on.is_some());
    }

    #[test]
    fn test_remove_overridden_task_dependencies_only_affects_overridden_tasks() {
        let mut tasks = vec![
            task_with_dependency("overridden"),
            task_with_dependency("not_overridden"),
        ];
        let variants = [variant_with_refs(vec![
            task_ref_with_dependency("overridden", true),
            task_ref_with_dependency("not_overridden", false),
        ])];

        remove_overridden_task_dependencies(&mut tasks, &variants);

        assert!(tasks[0].depends_on.is_none());
        assert!(tasks[1].depends_on.is_some());
    }

    // tests for without_version_gen_dependency.
    fn dependency(name: &str, variant: Option<&str>) -> TaskDependency {
        TaskDependency {
            name: name.to_string(),
            variant: variant.map(|v| v.to_string()),
        }
    }

    fn dependency_names(dependencies: &[TaskDependency]) -> Vec<&str> {
        dependencies.iter().map(|d| d.name.as_str()).collect()
    }

    #[test]
    fn test_without_version_gen_dependency_removes_only_version_gen() {
        let dependencies = vec![
            dependency("archive_dist_test", Some("compile_variant")),
            dependency(VERSION_GEN_TASK, Some(VERSION_GEN_VARIANT)),
            dependency(MULTIVERSION_BINARY_SELECTION, None),
        ];

        let remaining = without_version_gen_dependency(dependencies);

        assert_eq!(
            dependency_names(&remaining),
            vec!["archive_dist_test", MULTIVERSION_BINARY_SELECTION]
        );
    }

    #[test]
    fn test_without_version_gen_dependency_keeps_version_gen_from_other_variants() {
        let dependencies = vec![dependency(VERSION_GEN_TASK, Some("another_variant"))];

        let remaining = without_version_gen_dependency(dependencies);

        assert_eq!(dependency_names(&remaining), vec![VERSION_GEN_TASK]);
    }

    // tests for task_name_matches.
    #[rstest]
    #[case("sharding_auth_audit", "sharding_auth_audit_gen", true)]
    #[case("sharding_auth_audit_gen", "sharding_auth_audit_gen", true)]
    #[case("other_task", "sharding_auth_audit_gen", false)]
    #[case("foo", "bar", false)]
    fn test_task_name_matches(
        #[case] target: &str,
        #[case] task_name: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(task_name_matches(target, task_name), expected);
    }

    // tests for insert_generated_task.
    #[tokio::test]
    async fn test_insert_generated_task_inserts_non_empty_suite() {
        let generated_tasks = Arc::new(Mutex::new(HashMap::new()));
        let generated_task: Box<dyn GeneratedSuite> = Box::new(GeneratedResmokeSuite {
            task_name: "my_task".to_string(),
            sub_suites: vec![GeneratedSubTask {
                ..Default::default()
            }],
        });

        insert_generated_task(&generated_tasks, "my_task".to_string(), generated_task);

        assert!(generated_tasks.lock().unwrap().contains_key("my_task"));
    }

    #[tokio::test]
    async fn test_insert_generated_task_skips_empty_suite() {
        let generated_tasks = Arc::new(Mutex::new(HashMap::new()));
        let generated_task: Box<dyn GeneratedSuite> = Box::new(GeneratedResmokeSuite {
            task_name: "my_task".to_string(),
            sub_suites: vec![],
        });

        insert_generated_task(&generated_tasks, "my_task".to_string(), generated_task);

        assert!(!generated_tasks.lock().unwrap().contains_key("my_task"));
    }

    // tests for create_burn_in_tasks_worker.
    #[tokio::test]
    async fn test_create_burn_in_tasks_worker_should_add_task_when_burn_in_tasks_are_present() {
        let mock_burn_in_service = build_mocked_burn_in_service(vec![GeneratedSubTask {
            evg_task: EvgTask {
                ..Default::default()
            },
            ..Default::default()
        }]);
        let mock_deps = build_mocked_dependencies(mock_burn_in_service);
        let task_map = Arc::new(HashMap::new());
        let generated_tasks = Arc::new(Mutex::new(HashMap::new()));

        let thread_handle = create_burn_in_tasks_worker(
            &mock_deps,
            task_map.clone(),
            &BuildVariant {
                name: "bv_name".to_string(),
                ..Default::default()
            },
            generated_tasks.clone(),
        );
        thread_handle.await.unwrap();

        assert_eq!(
            generated_tasks
                .lock()
                .unwrap()
                .contains_key(&format!("{}-{}", BURN_IN_TASKS_PREFIX, "bv_name")),
            true
        );
    }

    #[tokio::test]
    async fn test_create_burn_in_tasks_worker_should_not_add_task_when_burn_in_tasks_are_absent() {
        let mock_burn_in_service = build_mocked_burn_in_service(vec![]);
        let mock_deps = build_mocked_dependencies(mock_burn_in_service);
        let task_map = Arc::new(HashMap::new());
        let generated_tasks = Arc::new(Mutex::new(HashMap::new()));

        let thread_handle = create_burn_in_tasks_worker(
            &mock_deps,
            task_map.clone(),
            &BuildVariant {
                name: "bv_name".to_string(),
                ..Default::default()
            },
            generated_tasks.clone(),
        );
        thread_handle.await.unwrap();

        assert_eq!(
            generated_tasks
                .lock()
                .unwrap()
                .contains_key(&format!("{}-{}", BURN_IN_TASKS_PREFIX, "bv_name")),
            false
        );
    }

    // tests for prewarm_test_discovery.
    struct PrewarmConfigService {
        tasks: Vec<EvgTask>,
    }
    impl EvgConfigService for PrewarmConfigService {
        fn get_build_variant_map(&self) -> HashMap<String, &BuildVariant> {
            HashMap::new()
        }

        fn get_task_def_map(&self) -> HashMap<String, EvgTask> {
            self.tasks
                .iter()
                .map(|task| (task.name.clone(), task.clone()))
                .collect()
        }

        fn sort_build_variants_by_required(&self) -> Vec<String> {
            vec![]
        }

        fn get_module_dir(&self, _module_name: &str) -> Option<String> {
            None
        }
    }

    /// Records every group of suites it was asked to prewarm, in order.
    struct RecordingTestDiscovery {
        prewarm_calls: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl TestDiscovery for RecordingTestDiscovery {
        fn discover_tests(&self, _suite_name: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }

        fn get_suite_config(
            &self,
            _suite_name: &str,
        ) -> Result<crate::resmoke::resmoke_suite::ResmokeSuiteConfig> {
            todo!()
        }

        fn get_multiversion_config(
            &self,
        ) -> Result<crate::resmoke::resmoke_proxy::MultiversionConfig> {
            todo!()
        }

        fn prewarm(&self, suite_groups: &[Vec<String>]) -> Result<()> {
            self.prewarm_calls
                .lock()
                .unwrap()
                .extend(suite_groups.iter().cloned());
            Ok(())
        }
    }

    fn build_gen_task(
        name: &str,
        gen_vars: HashMap<String, ParamValue>,
        multiversion_vars: Option<HashMap<String, ParamValue>>,
        tags: &[&str],
    ) -> EvgTask {
        let mut commands = vec![];
        if let Some(multiversion_vars) = multiversion_vars {
            commands.push(fn_call_with_params(
                "initialize multiversion tasks",
                multiversion_vars,
            ));
        }
        commands.push(fn_call_with_params("generate resmoke tasks", gen_vars));
        EvgTask {
            name: name.to_string(),
            commands: Some(commands),
            tags: Some(tags.iter().map(|tag| tag.to_string()).collect()),
            ..Default::default()
        }
    }

    fn run_prewarm(tasks: Vec<EvgTask>) -> Vec<Vec<String>> {
        let prewarm_calls = Arc::new(Mutex::new(vec![]));
        let mut deps = build_mocked_dependencies(build_mocked_burn_in_service(vec![]));
        deps.evg_config_utils = Arc::new(EvgConfigUtilsImpl::new());
        deps.evg_config_service = Arc::new(PrewarmConfigService { tasks });
        deps.test_discovery = Arc::new(RecordingTestDiscovery {
            prewarm_calls: prewarm_calls.clone(),
        });

        prewarm_test_discovery(&deps).unwrap();

        let calls = prewarm_calls.lock().unwrap().clone();
        calls
    }

    #[test]
    fn test_prewarm_test_discovery_warms_multiversion_suites_in_their_own_batch() {
        let calls = run_prewarm(vec![
            build_gen_task("regular_b_gen", hashmap! {}, None, &[]),
            build_gen_task(
                "regular_a_gen",
                hashmap! { "suite".to_string() => ParamValue::from("suite_a") },
                None,
                &[],
            ),
            build_gen_task(
                "mv_gen",
                hashmap! {},
                Some(hashmap! {
                    "mv_last_lts".to_string() => ParamValue::from("last_lts"),
                    "mv_last_continuous".to_string() => ParamValue::from("last_continuous"),
                }),
                &["multiversion"],
            ),
            build_gen_task(
                "mv_bazel_gen",
                hashmap! {},
                Some(hashmap! {
                    "//suites:mv_bazel_last_lts".to_string() => ParamValue::from("last_lts"),
                }),
                &["multiversion"],
            ),
            // The suites of a multiversion fuzzer name fuzzer configurations; they are
            // never discovered.
            build_gen_task(
                "mv_fuzzer_gen",
                hashmap! { "is_jstestfuzz".to_string() => ParamValue::from("true") },
                Some(hashmap! {
                    "fuzzer_last_lts".to_string() => ParamValue::from("last_lts"),
                }),
                &["multiversion"],
            ),
            // A multiversion task that opts out of multiversion generation discovers its
            // base suite like a regular task.
            build_gen_task(
                "mv_opt_out_gen",
                hashmap! {},
                Some(hashmap! {
                    "ignored_last_lts".to_string() => ParamValue::from("last_lts"),
                }),
                &["multiversion", "no_multiversion_generate_tasks"],
            ),
        ]);

        assert_eq!(
            calls,
            vec![
                vec![
                    "mv_opt_out".to_string(),
                    "regular_b".to_string(),
                    "suite_a".to_string(),
                ],
                vec![
                    "//suites:mv_bazel_last_lts".to_string(),
                    "mv_last_continuous".to_string(),
                    "mv_last_lts".to_string(),
                ],
            ]
        );
    }

    #[test]
    fn test_prewarm_test_discovery_without_multiversion_tasks_warms_once() {
        let calls = run_prewarm(vec![build_gen_task("regular_gen", hashmap! {}, None, &[])]);

        assert_eq!(calls, vec![vec!["regular".to_string()]]);
    }

    #[test]
    fn test_prewarm_test_discovery_does_not_warm_a_suite_twice() {
        let calls = run_prewarm(vec![
            build_gen_task("shared_gen", hashmap! {}, None, &[]),
            build_gen_task(
                "mv_gen",
                hashmap! {},
                Some(hashmap! {
                    "shared".to_string() => ParamValue::from("last_lts"),
                    "mv_last_lts".to_string() => ParamValue::from("last_lts"),
                }),
                &["multiversion"],
            ),
        ]);

        assert_eq!(
            calls,
            vec![vec!["shared".to_string()], vec!["mv_last_lts".to_string()]]
        );
    }
}

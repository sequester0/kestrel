//! Jenkins API records and their mapping to Kestrel's provider-neutral types.

use kestrel_core::{
    BuildCommit, BuildDetails, BuildParameter, BuildStatus, BuildSummary, JobSummary,
};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Marker substituted for secret-like build parameter values.
pub const REDACTED_PARAMETER: &str = "[REDACTED]";

/// One entry of a Jenkins job listing.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct JobRecord {
    /// Short job name shown in the tree.
    #[serde(default)]
    pub name: String,
    /// Full job path (`team/deploy`), when the server reports one.
    #[serde(rename = "fullName", default)]
    pub full_name: Option<String>,
    /// Jenkins status color (`blue`, `red_anime`, `disabled`, ...).
    #[serde(default)]
    pub color: Option<String>,
    /// Java class of the entry; folders and multibranch projects are detected through it.
    #[serde(rename = "_class", alias = "class", default)]
    pub class: Option<String>,
    /// Number of the most recent build.
    #[serde(rename = "lastBuild", default)]
    pub last_build: Option<BuildRef>,
}

/// Reference to a build stored on a job listing.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct BuildRef {
    /// Build number.
    #[serde(default)]
    pub number: u64,
}

/// Response of `GET {folder}/api/json?tree=jobs[...]`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct JobListResponse {
    /// Jobs and folders directly below the requested folder.
    #[serde(default)]
    pub jobs: Vec<JobRecord>,
}

/// One build returned by `GET {job}/api/json?tree=builds[...]`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct BuildRecord {
    /// Build number.
    #[serde(default)]
    pub number: u64,
    /// Final result (`SUCCESS`, `FAILURE`, ...); `null` while the build is running.
    #[serde(default)]
    pub result: Option<String>,
    /// Whether the build is still running.
    #[serde(default)]
    pub building: bool,
    /// Start timestamp in milliseconds since the Unix epoch.
    #[serde(default)]
    pub timestamp: Option<i64>,
    /// Duration in milliseconds; `0` while the build is running.
    #[serde(default)]
    pub duration: Option<u64>,
    /// Display name (`#42`, `nightly`, ...).
    #[serde(rename = "displayName", default)]
    pub display_name: Option<String>,
}

/// Response of `GET {job}/api/json?tree=builds[...]`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BuildListResponse {
    /// Builds in the order Jenkins returned them (newest first).
    #[serde(default)]
    pub builds: Vec<BuildRecord>,
}

/// Response of `GET {job}/{number}/api/json?tree=...`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BuildDetailsRecord {
    /// Build number.
    #[serde(default)]
    pub number: u64,
    /// Final result (`SUCCESS`, `FAILURE`, ...); `null` while the build is running.
    #[serde(default)]
    pub result: Option<String>,
    /// Whether the build is still running.
    #[serde(default)]
    pub building: bool,
    /// Start timestamp in milliseconds since the Unix epoch.
    #[serde(default)]
    pub timestamp: Option<u64>,
    /// Duration in milliseconds.
    #[serde(default)]
    pub duration: Option<u64>,
    /// Build action blocks (causes and parameters live here).
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub actions: Vec<BuildAction>,
    /// Legacy single change set (free-style jobs).
    #[serde(rename = "changeSet", default)]
    pub change_set: Option<ChangeSetRecord>,
    /// Change sets (pipeline and multi-branch jobs).
    #[serde(
        rename = "changeSets",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub change_sets: Vec<ChangeSetRecord>,
}

/// One entry of a build's `actions` array.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BuildAction {
    /// Build causes (`Started by user`, ...).
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub causes: Vec<CauseRecord>,
    /// Build parameters supplied when triggering the build.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub parameters: Vec<ParameterRecord>,
}

/// One build cause.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CauseRecord {
    /// Human-readable cause description.
    #[serde(rename = "shortDescription", default)]
    pub short_description: Option<String>,
}

/// One build parameter from a parameter action.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ParameterRecord {
    /// Parameter name.
    #[serde(default)]
    pub name: String,
    /// Raw parameter value (usually a string, but Jenkins accepts arbitrary JSON).
    #[serde(default)]
    pub value: Option<Value>,
    /// Jenkins parameter class (`hudson.model.PasswordParameterValue`, ...).
    #[serde(rename = "_class", default)]
    pub class: Option<String>,
}

/// One change set block.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChangeSetRecord {
    /// Commits in the change set.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub items: Vec<ChangeItemRecord>,
}

/// One commit entry in a change set.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChangeItemRecord {
    /// Commit id / revision.
    #[serde(rename = "commitId", default)]
    pub commit_id: Option<String>,
    /// Commit author.
    #[serde(default)]
    pub author: Option<ChangeAuthorRecord>,
    /// Commit message.
    #[serde(rename = "msg", default)]
    pub message: Option<String>,
}

/// Author details of a commit.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChangeAuthorRecord {
    /// Author display name.
    #[serde(rename = "fullName", default)]
    pub full_name: Option<String>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

impl BuildDetailsRecord {
    /// Converts the record into a [`BuildDetails`], redacting secret-like parameter values.
    pub fn into_details(self, job_path: &str) -> BuildDetails {
        let mut causes = Vec::new();
        let mut parameters = Vec::new();
        for action in self.actions {
            for cause in action.causes {
                let Some(description) = cause.short_description else {
                    continue;
                };
                let description = description.trim();
                if !description.is_empty() && !causes.iter().any(|item| item == description) {
                    causes.push(description.to_string());
                }
            }
            for parameter in action.parameters {
                let name = parameter.name.trim().to_string();
                if name.is_empty() {
                    continue;
                }
                let value = if is_secret_parameter(&name, parameter.class.as_deref()) {
                    REDACTED_PARAMETER.to_string()
                } else {
                    render_parameter_value(parameter.value.as_ref())
                };
                parameters.push(BuildParameter { name, value });
            }
        }

        let mut commits: Vec<BuildCommit> = Vec::new();
        let items = self
            .change_set
            .into_iter()
            .flat_map(|set| set.items)
            .chain(self.change_sets.into_iter().flat_map(|set| set.items));
        for item in items {
            let commit = BuildCommit {
                id: item.commit_id.unwrap_or_default().trim().to_string(),
                author: item
                    .author
                    .and_then(|author| author.full_name)
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                message: item.message.unwrap_or_default().trim().to_string(),
            };
            if commit.id.is_empty() && commit.message.is_empty() {
                continue;
            }
            if !commits.iter().any(|existing| {
                existing.id == commit.id
                    && existing.author == commit.author
                    && existing.message == commit.message
            }) {
                commits.push(commit);
            }
        }

        let normalized_job = crate::path::normalize_job_path(job_path);
        BuildDetails {
            job: if normalized_job.is_empty() {
                job_path.to_string()
            } else {
                normalized_job
            },
            number: self.number,
            result: self
                .result
                .map(|result| result.trim().to_string())
                .filter(|result| !result.is_empty()),
            building: self.building,
            timestamp_ms: self.timestamp,
            duration_ms: self.duration,
            causes,
            commits,
            parameters,
        }
    }
}

/// Whether a build parameter's value must be redacted.
///
/// Password-typed Jenkins parameters are always secret; plain parameter names that look like
/// credentials are treated as secret as well.
pub fn is_secret_parameter(name: &str, class: Option<&str>) -> bool {
    if class.is_some_and(|class| {
        let lower = class.to_ascii_lowercase();
        lower.contains("password") || lower.contains("secret") || lower.contains("token")
    }) {
        return true;
    }

    let lower = name.to_ascii_lowercase();
    ["pass", "pwd", "secret", "token", "key", "credential"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn render_parameter_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// Response of `GET /crumbIssuer/api/json`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CrumbResponse {
    /// Opaque crumb value.
    pub crumb: String,
    /// Header the crumb must be sent in (normally `Jenkins-Crumb`).
    #[serde(rename = "crumbRequestField", default)]
    pub crumb_request_field: String,
}

impl JobRecord {
    /// Full job path, falling back to the short name when Jenkins omits `fullName`.
    pub fn full_name(&self) -> String {
        self.full_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.name)
            .to_string()
    }

    /// Whether this entry is a folder rather than a buildable job.
    pub fn is_folder(&self) -> bool {
        is_folder_class(self.class.as_deref())
    }

    /// Converts the record into a [`JobSummary`].
    pub fn into_summary(self) -> JobSummary {
        JobSummary {
            name: self.name.clone(),
            full_name: self.full_name(),
            is_folder: self.is_folder(),
            status: map_color(self.color.as_deref()),
            last_build: self.last_build.map(|build| build.number),
        }
    }
}

impl BuildRecord {
    /// Converts the record into a [`BuildSummary`].
    pub fn into_summary(self) -> BuildSummary {
        BuildSummary {
            number: self.number,
            status: map_result(self.result.as_deref(), self.building),
            building: self.building,
            timestamp_ms: self.timestamp,
            duration_ms: self.duration,
            display_name: self.display_name,
        }
    }
}

impl CrumbResponse {
    /// Header name to use, falling back to Jenkins' default when it is missing.
    pub fn header_name(&self) -> &str {
        let field = self.crumb_request_field.trim();
        if field.is_empty() {
            "Jenkins-Crumb"
        } else {
            field
        }
    }
}

/// Whether a Jenkins `_class` value denotes a folder or multibranch project.
pub fn is_folder_class(class: Option<&str>) -> bool {
    class.is_some_and(|class| class.contains("Folder") || class.contains("MultiBranch"))
}

/// Maps the Jenkins job `color` field to a [`BuildStatus`].
///
/// Jenkins appends `_anime` to the color while a build is running, so the suffix is handled
/// generically before the base color is matched.
pub fn map_color(color: Option<&str>) -> BuildStatus {
    let Some(color) = color.map(str::trim).filter(|color| !color.is_empty()) else {
        return BuildStatus::Unknown;
    };
    if color.ends_with("_anime") {
        return BuildStatus::Running;
    }

    match color {
        "blue" => BuildStatus::Success,
        "red" => BuildStatus::Failure,
        "yellow" => BuildStatus::Unstable,
        "aborted" => BuildStatus::Aborted,
        "notbuilt" | "grey" => BuildStatus::NotBuilt,
        "disabled" => BuildStatus::Disabled,
        _ => BuildStatus::Unknown,
    }
}

/// Maps a Jenkins build `result` (plus the `building` flag) to a [`BuildStatus`].
pub fn map_result(result: Option<&str>, building: bool) -> BuildStatus {
    if building {
        return BuildStatus::Running;
    }

    match result.map(str::trim) {
        Some("SUCCESS") => BuildStatus::Success,
        Some("UNSTABLE") => BuildStatus::Unstable,
        Some("FAILURE") => BuildStatus::Failure,
        Some("ABORTED") => BuildStatus::Aborted,
        Some("NOT_BUILT") => BuildStatus::NotBuilt,
        _ => BuildStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_map_to_build_statuses() {
        assert_eq!(map_color(Some("blue")), BuildStatus::Success);
        assert_eq!(map_color(Some("red")), BuildStatus::Failure);
        assert_eq!(map_color(Some("yellow")), BuildStatus::Unstable);
        assert_eq!(map_color(Some("aborted")), BuildStatus::Aborted);
        assert_eq!(map_color(Some("notbuilt")), BuildStatus::NotBuilt);
        assert_eq!(map_color(Some("grey")), BuildStatus::NotBuilt);
        assert_eq!(map_color(Some("disabled")), BuildStatus::Disabled);
        assert_eq!(map_color(Some("wat")), BuildStatus::Unknown);
        assert_eq!(map_color(None), BuildStatus::Unknown);
        assert_eq!(map_color(Some("  ")), BuildStatus::Unknown);
    }

    #[test]
    fn animating_colors_are_running() {
        for color in [
            "blue_anime",
            "red_anime",
            "yellow_anime",
            "aborted_anime",
            "notbuilt_anime",
            "disabled_anime",
        ] {
            assert_eq!(map_color(Some(color)), BuildStatus::Running, "{color}");
        }
    }

    #[test]
    fn build_results_map_to_statuses() {
        assert_eq!(map_result(Some("SUCCESS"), false), BuildStatus::Success);
        assert_eq!(map_result(Some("UNSTABLE"), false), BuildStatus::Unstable);
        assert_eq!(map_result(Some("FAILURE"), false), BuildStatus::Failure);
        assert_eq!(map_result(Some("ABORTED"), false), BuildStatus::Aborted);
        assert_eq!(map_result(Some("NOT_BUILT"), false), BuildStatus::NotBuilt);
        assert_eq!(map_result(None, false), BuildStatus::Unknown);
        assert_eq!(map_result(Some("SUCCESS"), true), BuildStatus::Running);
        assert_eq!(map_result(None, true), BuildStatus::Running);
    }

    #[test]
    fn folder_classes_are_detected() {
        assert!(is_folder_class(Some(
            "com.cloudbees.hudson.plugins.folder.Folder"
        )));
        assert!(is_folder_class(Some(
            "org.jenkinsci.plugins.workflow.multibranch.WorkflowMultiBranchProject"
        )));
        assert!(!is_folder_class(Some(
            "org.jenkinsci.plugins.workflow.job.WorkflowJob"
        )));
        assert!(!is_folder_class(None));
    }

    #[test]
    fn job_records_map_to_summaries() {
        let record: JobRecord = serde_json::from_value(serde_json::json!({
            "name": "deploy",
            "fullName": "team/deploy",
            "color": "red_anime",
            "_class": "org.jenkinsci.plugins.workflow.job.WorkflowJob",
            "lastBuild": {"number": 42}
        }))
        .unwrap();
        let summary = record.into_summary();

        assert_eq!(summary.name, "deploy");
        assert_eq!(summary.full_name, "team/deploy");
        assert!(!summary.is_folder);
        assert_eq!(summary.status, BuildStatus::Running);
        assert_eq!(summary.last_build, Some(42));
    }

    #[test]
    fn job_record_without_full_name_falls_back_to_the_short_name() {
        let record: JobRecord = serde_json::from_value(serde_json::json!({
            "name": "nightly",
            "color": "blue"
        }))
        .unwrap();
        let summary = record.into_summary();

        assert_eq!(summary.full_name, "nightly");
        assert_eq!(summary.status, BuildStatus::Success);
        assert_eq!(summary.last_build, None);
    }

    #[test]
    fn build_records_map_to_summaries() {
        let record: BuildRecord = serde_json::from_value(serde_json::json!({
            "number": 7,
            "result": "SUCCESS",
            "building": false,
            "timestamp": 1_700_000_000_000i64,
            "duration": 1_500,
            "displayName": "#7"
        }))
        .unwrap();
        let summary = record.into_summary();

        assert_eq!(summary.number, 7);
        assert_eq!(summary.status, BuildStatus::Success);
        assert!(!summary.building);
        assert_eq!(summary.timestamp_ms, Some(1_700_000_000_000));
        assert_eq!(summary.duration_ms, Some(1_500));
        assert_eq!(summary.display_name.as_deref(), Some("#7"));
    }

    #[test]
    fn running_builds_ignore_a_stale_result() {
        let record: BuildRecord = serde_json::from_value(serde_json::json!({
            "number": 8,
            "result": null,
            "building": true
        }))
        .unwrap();
        let summary = record.into_summary();

        assert_eq!(summary.status, BuildStatus::Running);
        assert!(summary.building);
        assert_eq!(summary.timestamp_ms, None);
        assert_eq!(summary.duration_ms, None);
    }

    #[test]
    fn crumb_header_defaults_when_jenkins_omits_it() {
        let response: CrumbResponse = serde_json::from_value(serde_json::json!({
            "crumb": "abc"
        }))
        .unwrap();
        assert_eq!(response.header_name(), "Jenkins-Crumb");

        let response: CrumbResponse = serde_json::from_value(serde_json::json!({
            "crumb": "abc",
            "crumbRequestField": "X-Custom-Crumb"
        }))
        .unwrap();
        assert_eq!(response.header_name(), "X-Custom-Crumb");
    }

    #[test]
    fn build_detail_fixture_parses_causes_commits_and_redacts_passwords() {
        let json = r#"{
            "number": 42,
            "result": "FAILURE",
            "building": false,
            "timestamp": 1700000000000,
            "duration": 2500,
            "actions": [
                {
                    "causes": [
                        {"shortDescription": "Started by user alice"},
                        {"shortDescription": "Upstream project: build-lib"}
                    ]
                },
                {
                    "parameters": [
                        {"name": "DEPLOY_ENV", "value": "staging", "_class": "hudson.model.StringParameterValue"},
                        {"name": "DB_PASSWORD", "value": "hunter2", "_class": "hudson.model.StringParameterValue"},
                        {"name": "API_TOKEN", "value": "tok-123", "_class": "hudson.model.StringParameterValue"},
                        {"name": "signingKey", "value": "abc", "_class": "hudson.model.StringParameterValue"},
                        {"name": "credentialsId", "value": "prod-creds", "_class": "hudson.model.StringParameterValue"},
                        {"name": "secret_value", "value": "s3cr3t", "_class": "hudson.model.PasswordParameterValue"}
                    ]
                },
                {"causes": null, "parameters": null}
            ],
            "changeSet": {
                "items": [{
                    "commitId": "abc123",
                    "author": {"fullName": "Alice"},
                    "msg": "Fix retry loop"
                }]
            },
            "changeSets": [
                {
                    "items": [{
                        "commitId": "abc123",
                        "author": {"fullName": "Alice"},
                        "msg": "Fix retry loop"
                    }]
                },
                {
                    "items": [{
                        "commitId": "def456",
                        "author": {"fullName": "Bob"},
                        "msg": "Add metrics"
                    }]
                }
            ]
        }"#;

        let record: BuildDetailsRecord = serde_json::from_str(json).expect("build details fixture");
        let details = record.into_details("/team//deploy/");

        assert_eq!(details.job, "team/deploy");
        assert_eq!(details.number, 42);
        assert_eq!(details.result.as_deref(), Some("FAILURE"));
        assert!(!details.building);
        assert_eq!(details.timestamp_ms, Some(1_700_000_000_000));
        assert_eq!(details.duration_ms, Some(2_500));
        assert_eq!(
            details.causes,
            vec![
                "Started by user alice".to_string(),
                "Upstream project: build-lib".to_string(),
            ]
        );
        assert_eq!(details.parameters.len(), 6);
        assert_eq!(
            details.parameters[0],
            BuildParameter {
                name: "DEPLOY_ENV".to_string(),
                value: "staging".to_string(),
            }
        );
        for parameter in details.parameters.iter().skip(1) {
            assert_eq!(
                parameter.value, REDACTED_PARAMETER,
                "parameter {} must be redacted",
                parameter.name
            );
        }
        assert_eq!(
            details.commits,
            vec![
                BuildCommit {
                    id: "abc123".to_string(),
                    author: "Alice".to_string(),
                    message: "Fix retry loop".to_string(),
                },
                BuildCommit {
                    id: "def456".to_string(),
                    author: "Bob".to_string(),
                    message: "Add metrics".to_string(),
                },
            ]
        );
    }

    #[test]
    fn running_build_details_accept_missing_optional_fields() {
        let record: BuildDetailsRecord =
            serde_json::from_str(r#"{"number": 9, "building": true}"#).expect("minimal build");
        let details = record.into_details("deploy");

        assert_eq!(details.job, "deploy");
        assert_eq!(details.number, 9);
        assert!(details.building);
        assert_eq!(details.result, None);
        assert_eq!(details.timestamp_ms, None);
        assert_eq!(details.duration_ms, None);
        assert!(details.causes.is_empty());
        assert!(details.parameters.is_empty());
        assert!(details.commits.is_empty());
    }

    #[test]
    fn secret_parameter_detection_matches_class_and_name() {
        assert!(is_secret_parameter(
            "input",
            Some("hudson.model.PasswordParameterValue")
        ));
        assert!(is_secret_parameter("DB_PASSWORD", None));
        assert!(is_secret_parameter("db_pass", None));
        assert!(is_secret_parameter("API_TOKEN", None));
        assert!(is_secret_parameter("private_key", None));
        assert!(is_secret_parameter("credentialsId", None));
        assert!(!is_secret_parameter(
            "DEPLOY_ENV",
            Some("hudson.model.StringParameterValue")
        ));
        assert!(!is_secret_parameter("author", None));
    }

    #[test]
    fn job_and_build_list_responses_default_to_empty() {
        let jobs: JobListResponse = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(jobs.jobs.is_empty());
        let builds: BuildListResponse = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(builds.builds.is_empty());
    }
}

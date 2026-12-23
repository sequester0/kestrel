//! Jenkins REST endpoint paths.
//!
//! Jenkins addresses nested folders as `/job/<folder>/job/<job>`, so a path such as
//! `team/backend/deploy` must be split and every segment percent-encoded individually. Encoding
//! the whole path at once would turn the separators into `%2F` and break the request.

use kestrel_provider_http::encode_segment;

/// Fields fetched for the lightweight connection check.
pub const TEST_CONNECTION_TREE: &str = "mode,nodeDescription";

/// Fields fetched for one level of the job tree.
pub const JOB_TREE: &str = "jobs[name,fullName,color,_class,lastBuild[number]]";

/// Fields fetched for one build's diagnostics (causes, parameters and commits).
pub const BUILD_DETAILS_TREE: &str = "number,result,building,timestamp,duration,actions[causes[shortDescription],parameters[name,value,_class]],changeSet[items[commitId,author[fullName],msg]],changeSets[items[commitId,author[fullName],msg]]";

/// Maximum number of builds requested by [`builds_tree`] when the caller asks for none.
const MIN_BUILDS: usize = 1;

/// Trims and collapses a Jenkins job path (`/team//deploy/` -> `team/deploy`).
pub fn normalize_job_path(job_path: &str) -> String {
    job_path
        .split('/')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// URL of a job (or of the root when `job_path` is empty).
pub fn job_url(base_url: &str, job_path: &str) -> String {
    let normalized = normalize_job_path(job_path);
    let base_url = base_url.trim_end_matches('/');
    if normalized.is_empty() {
        return base_url.to_string();
    }

    let encoded = normalized
        .split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/job/");
    format!("{base_url}/job/{encoded}")
}

/// Last path segment of a job path (`team/deploy` -> `deploy`).
pub fn last_segment(job_path: &str) -> String {
    normalize_job_path(job_path)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Parent folder of a job path (`team/deploy` -> `team`, `deploy` -> `None`).
pub fn parent_folder(job_path: &str) -> Option<String> {
    let normalized = normalize_job_path(job_path);
    normalized
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .filter(|parent| !parent.is_empty())
}

/// Endpoint of the connection check.
pub fn test_connection_api(base_url: &str) -> String {
    format!(
        "{}/api/json?tree={TEST_CONNECTION_TREE}",
        base_url.trim_end_matches('/')
    )
}

/// Endpoint listing direct children of `folder` (`None` for the root).
pub fn jobs_api(base_url: &str, folder: Option<&str>) -> String {
    format!(
        "{}/api/json?tree={JOB_TREE}",
        job_url(base_url, folder.unwrap_or_default())
    )
}

/// Jenkins tree expression selecting the newest `limit` builds.
pub fn builds_tree(limit: usize) -> String {
    format!(
        "builds[number,result,building,timestamp,duration,displayName]{{0,{}}}",
        limit.max(MIN_BUILDS)
    )
}

/// Endpoint listing the newest builds of `job_path`.
pub fn builds_api(base_url: &str, job_path: &str, limit: usize) -> String {
    format!(
        "{}/api/json?tree={}",
        job_url(base_url, job_path),
        builds_tree(limit)
    )
}

/// URL of one build of `job_path`.
pub fn build_url(base_url: &str, job_path: &str, build_number: u64) -> String {
    format!("{}/{build_number}", job_url(base_url, job_path))
}

/// Endpoint returning detailed diagnostics for one build.
pub fn build_details_api(base_url: &str, job_path: &str, build_number: u64) -> String {
    format!(
        "{}/api/json?tree={BUILD_DETAILS_TREE}",
        build_url(base_url, job_path, build_number)
    )
}

/// Endpoint serving one page of a build log from byte `offset`.
pub fn progressive_log_api(build_url: &str, offset: u64) -> String {
    format!("{build_url}/logText/progressiveText?start={offset}")
}

/// Endpoint issuing a CSRF crumb.
pub fn crumb_api(base_url: &str) -> String {
    format!("{}/crumbIssuer/api/json", base_url.trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_folder_job_urls_encode_each_segment() {
        assert_eq!(
            job_url("http://ci.internal:8080/jenkins", "team/backend/deploy"),
            "http://ci.internal:8080/jenkins/job/team/job/backend/job/deploy"
        );
        assert_eq!(
            job_url("http://ci.internal:8080", "deploy"),
            "http://ci.internal:8080/job/deploy"
        );
        assert_eq!(
            job_url("http://ci.internal:8080", ""),
            "http://ci.internal:8080"
        );
        assert_eq!(
            job_url("http://ci.internal:8080/", "/"),
            "http://ci.internal:8080"
        );
    }

    #[test]
    fn job_path_segments_are_percent_encoded() {
        assert_eq!(
            job_url("http://ci.internal:8080", "team a/nightly build"),
            "http://ci.internal:8080/job/team%20a/job/nightly%20build"
        );
        // Slashes inside a segment are not a thing, but a name containing `#` or `&` must not
        // break the path.
        assert_eq!(
            job_url("http://ci.internal:8080", "team/deploy #1 & more"),
            "http://ci.internal:8080/job/team/job/deploy%20%231%20%26%20more"
        );
    }

    #[test]
    fn job_paths_are_normalized() {
        assert_eq!(normalize_job_path(" /team//deploy/ "), "team/deploy");
        assert_eq!(normalize_job_path(""), "");
        assert_eq!(
            job_url("http://ci.internal:8080", "/team//deploy/"),
            "http://ci.internal:8080/job/team/job/deploy"
        );
    }

    #[test]
    fn parent_and_last_segments_split_nested_paths() {
        assert_eq!(
            parent_folder("team/backend/deploy"),
            Some("team/backend".to_string())
        );
        assert_eq!(parent_folder("deploy"), None);
        assert_eq!(parent_folder(""), None);
        assert_eq!(last_segment("team/backend/deploy"), "deploy");
        assert_eq!(last_segment("deploy"), "deploy");
    }

    #[test]
    fn jobs_api_targets_the_requested_folder() {
        assert_eq!(
            jobs_api("http://ci.internal:8080", None),
            "http://ci.internal:8080/api/json?tree=jobs[name,fullName,color,_class,lastBuild[number]]"
        );
        assert_eq!(
            jobs_api("http://ci.internal:8080", Some("team/backend")),
            "http://ci.internal:8080/job/team/job/backend/api/json?tree=jobs[name,fullName,color,_class,lastBuild[number]]"
        );
    }

    #[test]
    fn builds_api_limits_the_tree() {
        assert_eq!(
            builds_api("http://ci.internal:8080", "team/deploy", 5),
            "http://ci.internal:8080/job/team/job/deploy/api/json?tree=builds[number,result,building,timestamp,duration,displayName]{0,5}"
        );
        // Zero is clamped so Jenkins does not receive an invalid tree.
        assert_eq!(
            builds_api("http://ci.internal:8080", "deploy", 0),
            "http://ci.internal:8080/job/deploy/api/json?tree=builds[number,result,building,timestamp,duration,displayName]{0,1}"
        );
    }

    #[test]
    fn build_and_log_endpoints_compose() {
        let build = build_url("http://ci.internal:8080", "team/deploy", 42);
        assert_eq!(build, "http://ci.internal:8080/job/team/job/deploy/42");
        assert_eq!(
            progressive_log_api(&build, 1_024),
            "http://ci.internal:8080/job/team/job/deploy/42/logText/progressiveText?start=1024"
        );
        assert_eq!(
            build_details_api("http://ci.internal:8080", "team/deploy", 42),
            format!(
                "http://ci.internal:8080/job/team/job/deploy/42/api/json?tree={BUILD_DETAILS_TREE}"
            )
        );
    }

    #[test]
    fn crumb_endpoint_is_absolute() {
        assert_eq!(
            crumb_api("http://ci.internal:8080/jenkins/"),
            "http://ci.internal:8080/jenkins/crumbIssuer/api/json"
        );
    }

    #[test]
    fn generated_urls_are_valid_http_urls() {
        for url in [
            test_connection_api("http://ci.internal:8080"),
            jobs_api("http://ci.internal:8080", Some("team/backend")),
            builds_api("http://ci.internal:8080", "team/deploy", 10),
            crumb_api("http://ci.internal:8080"),
        ] {
            let parsed = kestrel_provider_http::reqwest::Url::parse(&url)
                .unwrap_or_else(|err| panic!("{url} must parse: {err}"));
            assert_eq!(parsed.scheme(), "http");
        }
    }
}

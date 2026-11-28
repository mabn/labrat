//! The pipeline fields only EE's GraphQL schema has (security and code quality reports, compute
//! minutes, the DAST profile, troubleshooting with AI) and the EE fields of a job's runner, for
//! pipelines that carry no reports: as created, while running and when finished, for the owner
//! and a developer.

use labrat_conformance::Scenario;
use reqwest::Method;
use serde_json::json;

const POST: Method = Method::POST;

const SECTION: &str = "vulnerabilitiesCount scannedResourcesCount scannedResourcesCsvPath scannedResources { nodes { url requestMethod } } scans { nodes { name errors warnings status } }";
const SCANS: &str = "apiFuzzing clusterImageScanning containerScanning coverageFuzzing dast dependencyScanning ready sarif sast secretDetection";

fn ee_query() -> String {
    format!(
        "query($p: ID!, $iid: ID!) {{ project(fullPath: $p) {{ pipeline(iid: $iid) {{
          iid status computeMinutes troubleshootJobWithAi
          codeQualityReportSummary {{ count blocker critical major minor info unknown }}
          codeQualityReports {{ nodes {{ description severity }} pageInfo {{ hasNextPage }} }}
          dastProfile {{ id name }}
          enabledSecurityScans {{ {SCANS} }}
          enabledPartialSecurityScans {{ {SCANS} }}
          securityReportSummary {{
            sast {{ {SECTION} }} dast {{ {SECTION} }} dependencyScanning {{ {SECTION} }}
            containerScanning {{ {SECTION} }} secretDetection {{ {SECTION} }} apiFuzzing {{ {SECTION} }}
            coverageFuzzing {{ {SECTION} }} clusterImageScanning {{ {SECTION} }} generic {{ {SECTION} }}
            sarif {{ {SECTION} }} containerScanningForRegistry {{ {SECTION} }}
          }}
          securityReportFindings {{ nodes {{ uuid title severity }} pageInfo {{ hasNextPage }} }}
          highFindings: securityReportFindings(severity: [\"high\"], reportType: [\"sast\"]) {{ nodes {{ uuid }} }}
          securityReportFinding(uuid: \"9a1c3b0e-5d7f-4e2a-8b6c-1f0d2e3a4b5c\") {{ uuid title }}
        }} }} }}"
    )
}

const RUNNER_QUERY: &str = "query($p: ID!) { project(fullPath: $p) { jobs { nodes { name status
  runner { description runnerType privateProjectsMinutesCostFactor publicProjectsMinutesCostFactor tokenRotationDeadline upgradeStatus }
} } } }";

#[tokio::test]
async fn ci_graphql_ee() {
    let mut s = Scenario::new("ci_graphql_ee").await;
    let admin = s.admin();
    let gpath = s.name("cige");
    let g = s.step("group", POST, "/groups", Some(&admin), json!({"name": gpath, "path": gpath}), "namespace").await;
    let p = s.step("project", POST, "/projects", Some(&admin), json!({"name": "app", "namespace_id": g.id(), "initialize_with_readme": true}), "project").await;
    let pid = p.id();
    let full = p.body["path_with_namespace"].as_str().unwrap_or("").to_string();
    s.settle().await;
    let username = s.name("dev");
    let u = s
        .step("dev", POST, "/users", Some(&admin), json!({"username": username, "name": "Dev", "email": format!("{username}@example.com"), "password": "Password-123-labrat", "skip_confirmation": true}), "user")
        .await
        .id();
    let dev = s.step("dev token", POST, &format!("/users/{u}/personal_access_tokens"), Some(&admin), json!({"name": "t", "scopes": ["api"]}), "token").await.get("token").as_str().unwrap().to_string();
    s.step("dev member", POST, &format!("/projects/{pid}/members"), Some(&admin), json!({"user_id": u, "access_level": 30}), "user").await;

    s.ci_pipeline("ci config", pid, &admin, "main", None, json!([
        {"name": "build", "stage": "build"},
        {"name": "test", "stage": "test"},
    ])).await;
    let vars = json!({"p": full, "iid": "1"});
    let q = ee_query();
    s.graphql("created", Some(&admin), &q, vars.clone()).await;
    s.ci_job_start("build").await;
    s.ci_job_log("build", "building\n").await;
    s.graphql("running", Some(&admin), &q, vars.clone()).await;
    s.graphql("runner running", Some(&admin), RUNNER_QUERY, json!({"p": full})).await;
    s.ci_job_finish("build", "success", None).await;
    s.ci_job_start("test").await;
    s.ci_job_log("test", "1 test failed\n").await;
    s.ci_job_finish("test", "failed", None).await;
    s.graphql("finished", Some(&admin), &q, vars.clone()).await;
    s.graphql("finished as dev", Some(&dev), &q, vars.clone()).await;
    s.graphql("runner finished", Some(&admin), RUNNER_QUERY, json!({"p": full})).await;
    s.graphql("runner as dev", Some(&dev), RUNNER_QUERY, json!({"p": full})).await;
    s.ci_drain().await;
    s.finish();
}

//! Create Linear issues via CLI.

use crate::error::{Error, Result};
use crate::linear::{CreateIssueInput, LinearClient};

#[derive(Debug, Clone)]
pub struct LinearArgs {
    pub api_key: Option<String>,
    pub team: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub project: Option<String>,
    pub priority: i32,
    pub assignee: Option<String>,
    pub labels: Vec<String>,
}

pub async fn run(args: LinearArgs) -> Result<()> {
    let client = LinearClient::from_optional_key(args.api_key)?;

    let team_key = args
        .team
        .or_else(|| std::env::var("LINEAR_TEAM_KEY").ok())
        .ok_or_else(|| Error::InvalidArgument("LINEAR_TEAM_KEY не задан".to_string()))?;

    let project_id = args
        .project
        .or_else(|| std::env::var("LINEAR_PROJECT_ID").ok());
    let labels: Vec<String> = args
        .labels
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let priority = args.priority.clamp(0, 4);

    let issue = client
        .create_issue(CreateIssueInput {
            team_key,
            title: args.title,
            description: args.description,
            project_id,
            priority: Some(priority),
            assignee_id: args.assignee,
            label_ids: labels,
        })
        .await?;

    println!(
        "Создана задача {} {}",
        issue.identifier.as_deref().unwrap_or(""),
        issue.url.as_deref().unwrap_or("")
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::isolated;
    use httpmock::prelude::*;
    use serde_json::json;

    #[tokio::test]
    async fn run_clamps_priority_and_trims_labels() {
        let server = MockServer::start_async().await;

        let team_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/graphql")
                .header("Authorization", "test-key")
                .json_body_includes(r#"{"variables":{"key":"APP"}}"#);
            then.status(200).json_body(json!({
                "data": { "team": { "id": "team-123", "key": "APP" } }
            }));
        });

        let issue_mock = server.mock(|when, then| {
            when.method(POST).path("/graphql").is_true(|req| {
                let body: serde_json::Value = serde_json::from_slice(req.body().as_ref()).unwrap();
                body["variables"]["input"]
                    == json!({
                        "teamId": "team-123", "title": "Title", "description": "desc",
                        "priority": 4, "labelIds": ["l1"], "projectId": "project-1"
                    })
            });
            then.status(200).json_body(json!({
                "data": {
                    "issueCreate": {
                        "success": true,
                        "issue": {
                            "id": "issue-1",
                            "identifier": "APP-10",
                            "title": "Title",
                            "url": "https://linear.app/app-1/issue/APP-10/title"
                        }
                    }
                }
            }));
        });

        if !isolated(&[
            ("LINEAR_API_URL", Some(&server.url("/graphql"))),
            ("LINEAR_TEAM_KEY", Some("APP")),
            ("LINEAR_PROJECT_ID", Some("project-1")),
        ]) {
            team_mock.assert_calls(1);
            issue_mock.assert_calls(1);
            return;
        }

        run(LinearArgs {
            api_key: Some("test-key".into()),
            team: None,
            title: "Title".into(),
            description: Some("desc   ".into()),
            project: None,
            priority: 7,
            assignee: None,
            labels: vec!["  l1 ".into(), "".into()],
        })
        .await
        .expect("run");
    }

    #[tokio::test]
    async fn run_errors_when_team_missing() {
        if !isolated(&[
            ("LINEAR_TEAM_KEY", None),
            ("LINEAR_API_URL", Some("invalid")),
        ]) {
            return;
        }

        let err = run(LinearArgs {
            api_key: Some("key".into()),
            team: None,
            title: "Title".into(),
            description: None,
            project: None,
            priority: 1,
            assignee: None,
            labels: vec![],
        })
        .await
        .unwrap_err();

        assert!(matches!(err, Error::InvalidArgument(msg) if msg.contains("LINEAR_TEAM_KEY")));
    }
}

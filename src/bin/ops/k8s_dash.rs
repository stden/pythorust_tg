//! Simple K8s Dashboard in Rust.
//!
//! Basic features:
//! - List pods
//! - Pod logs
//! - List namespaces
//! - Node status

use std::io::{stdout, Write};

use clap::{Parser, Subcommand};
use k8s_openapi::api::core::v1::{Namespace, Node, Pod};
use kube::{
    api::{Api, ListParams, LogParams},
    Client, Config,
};

#[derive(Parser)]
#[command(name = "k8s-dash")]
#[command(about = "Простой K8s Dashboard на Rust")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List pods in a namespace.
    Pods {
        /// Namespace (all by default).
        #[arg(short, long, default_value = "default")]
        namespace: String,
        /// Show all namespaces.
        #[arg(short, long)]
        all: bool,
    },
    /// Pod logs.
    Logs {
        /// Pod name.
        name: String,
        /// Namespace
        #[arg(short, long, default_value = "default")]
        namespace: String,
        /// Container (optional).
        #[arg(short, long)]
        container: Option<String>,
        /// Follow logs.
        #[arg(short, long)]
        follow: bool,
        /// Number of lines.
        #[arg(long, default_value = "100")]
        tail: i64,
    },
    /// List namespaces.
    Namespaces,
    /// Node status.
    Nodes,
    /// Pod information.
    Describe {
        /// Pod name.
        name: String,
        /// Namespace
        #[arg(short, long, default_value = "default")]
        namespace: String,
    },
    /// List all resources.
    All {
        /// Namespace
        #[arg(short, long, default_value = "default")]
        namespace: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Load kubeconfig.
    let config = Config::infer().await?;
    let client = Client::try_from(config)?;

    match cli.command {
        Commands::Pods { namespace, all } => {
            list_pods(&client, if all { None } else { Some(&namespace) }).await?;
        }
        Commands::Logs {
            name,
            namespace,
            container,
            follow: _,
            tail,
        } => {
            get_logs(&client, &namespace, &name, container.as_deref(), tail).await?;
        }
        Commands::Namespaces => {
            list_namespaces(&client).await?;
        }
        Commands::Nodes => {
            list_nodes(&client).await?;
        }
        Commands::Describe { name, namespace } => {
            describe_pod(&client, &namespace, &name).await?;
        }
        Commands::All { namespace } => {
            println!("=== Pods in {} ===", namespace);
            list_pods(&client, Some(&namespace)).await?;
        }
    }

    Ok(())
}

async fn list_pods(client: &Client, namespace: Option<&str>) -> anyhow::Result<()> {
    let pods: Api<Pod> = match namespace {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    };

    let lp = ListParams::default();
    let pod_list = pods.list(&lp).await?;

    println!(
        "{:<40} {:<15} {:<10} {:<10} {:<20}",
        "NAME", "NAMESPACE", "STATUS", "RESTARTS", "AGE"
    );
    println!("{}", "-".repeat(95));

    for pod in pod_list {
        let name = pod.metadata.name.unwrap_or_default();
        let ns = pod.metadata.namespace.unwrap_or_default();
        let status = pod
            .status
            .as_ref()
            .and_then(|s| s.phase.clone())
            .unwrap_or_else(|| "Unknown".to_string());

        let restarts: i32 = pod
            .status
            .as_ref()
            .and_then(|s| s.container_statuses.as_ref())
            .map(|cs| cs.iter().map(|c| c.restart_count).sum())
            .unwrap_or(0);

        let age = pod
            .metadata
            .creation_timestamp
            .map(|t| format_age(t.0))
            .unwrap_or_else(|| "?".to_string());

        println!(
            "{:<40} {:<15} {:<10} {:<10} {:<20}",
            truncate(&name, 40),
            truncate(&ns, 15),
            status,
            restarts,
            age
        );
    }

    Ok(())
}

async fn get_logs(
    client: &Client,
    namespace: &str,
    name: &str,
    container: Option<&str>,
    tail: i64,
) -> anyhow::Result<()> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);

    let mut lp = LogParams {
        tail_lines: Some(tail),
        ..Default::default()
    };
    if let Some(c) = container {
        lp.container = Some(c.to_string());
    }

    let logs = pods.logs(name, &lp).await?;
    print!("{}", logs);
    stdout().flush()?;

    Ok(())
}

async fn list_namespaces(client: &Client) -> anyhow::Result<()> {
    let namespaces: Api<Namespace> = Api::all(client.clone());
    let lp = ListParams::default();
    let ns_list = namespaces.list(&lp).await?;

    println!("{:<30} {:<10} {:<20}", "NAME", "STATUS", "AGE");
    println!("{}", "-".repeat(60));

    for ns in ns_list {
        let name = ns.metadata.name.unwrap_or_default();
        let status = ns
            .status
            .as_ref()
            .and_then(|s| s.phase.clone())
            .unwrap_or_else(|| "Active".to_string());
        let age = ns
            .metadata
            .creation_timestamp
            .map(|t| format_age(t.0))
            .unwrap_or_else(|| "?".to_string());

        println!("{:<30} {:<10} {:<20}", name, status, age);
    }

    Ok(())
}

async fn list_nodes(client: &Client) -> anyhow::Result<()> {
    let nodes: Api<Node> = Api::all(client.clone());
    let lp = ListParams::default();
    let node_list = nodes.list(&lp).await?;

    println!(
        "{:<40} {:<10} {:<15} {:<20}",
        "NAME", "STATUS", "VERSION", "AGE"
    );
    println!("{}", "-".repeat(85));

    for node in node_list {
        let name = node.metadata.name.unwrap_or_default();

        let status = node
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .and_then(|c| c.iter().find(|cond| cond.type_ == "Ready"))
            .map(|c| {
                if c.status == "True" {
                    "Ready"
                } else {
                    "NotReady"
                }
            })
            .unwrap_or("Unknown");

        let version = node
            .status
            .as_ref()
            .and_then(|s| s.node_info.as_ref())
            .map(|i| i.kubelet_version.clone())
            .unwrap_or_default();

        let age = node
            .metadata
            .creation_timestamp
            .map(|t| format_age(t.0))
            .unwrap_or_else(|| "?".to_string());

        println!("{:<40} {:<10} {:<15} {:<20}", name, status, version, age);
    }

    Ok(())
}

async fn describe_pod(client: &Client, namespace: &str, name: &str) -> anyhow::Result<()> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let pod = pods.get(name).await?;

    println!("Name:         {}", pod.metadata.name.unwrap_or_default());
    println!(
        "Namespace:    {}",
        pod.metadata.namespace.unwrap_or_default()
    );

    if let Some(labels) = &pod.metadata.labels {
        println!("Labels:");
        for (k, v) in labels {
            println!("              {}={}", k, v);
        }
    }

    if let Some(status) = &pod.status {
        println!("Status:       {}", status.phase.clone().unwrap_or_default());
        println!(
            "IP:           {}",
            status.pod_ip.clone().unwrap_or_default()
        );
        println!(
            "Node:         {}",
            status.nominated_node_name.clone().unwrap_or_default()
        );

        if let Some(containers) = &status.container_statuses {
            println!("\nContainers:");
            for c in containers {
                println!("  {}:", c.name);
                println!("    Image:    {}", c.image);
                println!("    Ready:    {}", c.ready);
                println!("    Restarts: {}", c.restart_count);
            }
        }
    }

    Ok(())
}

fn format_age(time: k8s_openapi::jiff::Timestamp) -> String {
    let now = k8s_openapi::jiff::Timestamp::now();
    let duration = now.duration_since(time);

    let secs = duration.as_secs();
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let minutes = (secs % 3600) / 60;

    if days > 0 {
        format!("{}d", days)
    } else if hours > 0 {
        format!("{}h", hours)
    } else if minutes > 0 {
        format!("{}m", minutes)
    } else {
        format!("{}s", secs)
    }
}

use telegram_reader::text_limits::ellipsize as truncate;

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;
    use k8s_openapi::jiff::{SignedDuration, Timestamp};

    #[test]
    fn test_truncate_keeps_cyrillic_boundaries() {
        let s = format!("a{}", "я".repeat(30));
        let out = truncate(&s, 10);
        assert_eq!(out, format!("a{}...", "я".repeat(6)));
        assert_eq!(out.chars().count(), 10);
    }

    #[test]
    fn test_cli_parse_subcommands_and_format_age() {
        assert!(Cli::try_parse_from(["k8s-dash", "pods", "-a"]).is_ok());
        assert!(Cli::try_parse_from(["k8s-dash", "logs", "api-1", "-c", "app"]).is_ok());
        assert!(Cli::try_parse_from(["k8s-dash", "namespaces"]).is_ok());
        assert!(Cli::try_parse_from(["k8s-dash", "nodes"]).is_ok());
        assert!(Cli::try_parse_from(["k8s-dash", "describe", "api-1", "-n", "prod"]).is_ok());
        assert!(Cli::try_parse_from(["k8s-dash", "all", "-n", "prod"]).is_ok());

        let now = Timestamp::now();
        assert!(format_age(now - SignedDuration::from_secs(20)).ends_with('s'));
        assert!(format_age(now - SignedDuration::from_secs(180)).ends_with('m'));
        assert!(format_age(now - SignedDuration::from_secs(7_200)).ends_with('h'));
        assert!(format_age(now - SignedDuration::from_secs(172_800)).ends_with('d'));
    }

    #[tokio::test]
    async fn test_k8s_dash_api_calls_against_mock_server() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = MockServer::start();
        let pod_json = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "api-1",
                "namespace": "default",
                "labels": {"app": "api"},
                "creationTimestamp": "2026-01-01T00:00:00Z"
            },
            "status": {
                "phase": "Running",
                "podIP": "10.0.0.5",
                "nominatedNodeName": "node-1",
                "containerStatuses": [{
                    "name": "app",
                    "image": "nginx:1.27",
                    "imageID": "img-1",
                    "ready": true,
                    "restartCount": 2,
                    "state": {}
                }]
            }
        });
        let pod_list = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PodList",
            "metadata": {},
            "items": [pod_json]
        });
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/pods");
            then.status(200)
                .header("content-type", "application/json")
                .body(pod_list.to_string());
        });
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/namespaces/prod/pods");
            then.status(200)
                .header("content-type", "application/json")
                .body(pod_list.to_string());
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/namespaces/default/pods/api-1/log");
            then.status(200)
                .header("content-type", "text/plain")
                .body("hello from pod\n");
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/namespaces/default/pods/api-1");
            then.status(200)
                .header("content-type", "application/json")
                .body(pod_json.to_string());
        });
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/namespaces");
            then.status(200)
                .header("content-type", "application/json")
                .body(
                    serde_json::json!({
                        "apiVersion": "v1",
                        "kind": "NamespaceList",
                        "metadata": {},
                        "items": [{
                            "apiVersion": "v1",
                            "kind": "Namespace",
                            "metadata": {
                                "name": "default",
                                "creationTimestamp": "2026-01-01T00:00:00Z"
                            },
                            "status": {"phase": "Active"}
                        }]
                    })
                    .to_string(),
                );
        });
        server.mock(|when, then| {
            when.method(GET).path("/api/v1/nodes");
            then.status(200)
                .header("content-type", "application/json")
                .body(
                    serde_json::json!({
                        "apiVersion": "v1",
                        "kind": "NodeList",
                        "metadata": {},
                        "items": [
                            {
                                "apiVersion": "v1",
                                "kind": "Node",
                                "metadata": {
                                    "name": "node-1",
                                    "creationTimestamp": "2026-01-01T00:00:00Z"
                                },
                                "status": {
                                    "conditions": [{
                                        "type": "Ready",
                                        "status": "True"
                                    }],
                                    "nodeInfo": {
                                        "architecture": "amd64",
                                        "bootID": "b",
                                        "containerRuntimeVersion": "containerd://1",
                                        "kernelVersion": "6.0",
                                        "kubeProxyVersion": "v1.31.0",
                                        "kubeletVersion": "v1.31.0",
                                        "machineID": "m",
                                        "operatingSystem": "linux",
                                        "osImage": "Ubuntu",
                                        "systemUUID": "u"
                                    }
                                }
                            },
                            {
                                "apiVersion": "v1",
                                "kind": "Node",
                                "metadata": {"name": "node-2"},
                                "status": {
                                    "conditions": [{
                                        "type": "Ready",
                                        "status": "False"
                                    }]
                                }
                            }
                        ]
                    })
                    .to_string(),
                );
        });

        let config = Config::new(server.base_url().parse().unwrap());
        let client = Client::try_from(config).unwrap();

        list_pods(&client, None).await.unwrap();
        list_pods(&client, Some("prod")).await.unwrap();
        get_logs(&client, "default", "api-1", Some("app"), 50)
            .await
            .unwrap();
        list_namespaces(&client).await.unwrap();
        list_nodes(&client).await.unwrap();
        describe_pod(&client, "default", "api-1").await.unwrap();
    }
}

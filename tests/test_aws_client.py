"""Offline behavior of the AWS resource inventory and cleanup helpers."""

import runpy
import sys
from collections import defaultdict
from datetime import date
from importlib import import_module
from unittest.mock import Mock, call

import pytest


@pytest.fixture
def services():
    """Give each AWS service its own responses and call history."""
    return defaultdict(Mock)


@pytest.fixture
def aws(monkeypatch, mock_env, services):
    module = import_module("integrations.aws_client")
    session = Mock()
    session.client.side_effect = services.__getitem__
    monkeypatch.setattr(module.boto3, "Session", Mock(return_value=session))
    return module


@pytest.fixture
def client(aws):
    return aws.AWSClient()


def test_aws_missing_sdk(monkeypatch):
    monkeypatch.setitem(sys.modules, "boto3", None)
    aws = import_module("integrations.aws_client")
    with pytest.raises(ImportError, match="boto3"):
        aws.AWSClient()


def test_aws_environment_and_explicit_configuration(aws, monkeypatch):
    monkeypatch.setenv("AWS_SESSION_TOKEN", "temporary")
    aws.AWSClient()
    aws.boto3.Session.assert_called_once_with(
        aws_access_key_id="test_aws_key",
        aws_secret_access_key="test_aws_secret",
        aws_session_token="temporary",
        region_name="us-east-1",
    )
    aws.AWSClient(aws.AWSConfig("id", "secret"))
    aws.boto3.Session.assert_called_with(
        aws_access_key_id="id", aws_secret_access_key="secret", aws_session_token=None, region_name="eu-central-1"
    )


async def test_aws_main_reports_configuration_and_service_errors(aws, monkeypatch, capsys):
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "")
    await aws.main()
    aws.boto3.Session.assert_not_called()
    assert "Please configure AWS credentials" in capsys.readouterr().out

    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "id")
    aws.boto3.Session.side_effect = RuntimeError("session unavailable")
    await aws.main()
    assert "AWS Error: session unavailable" in capsys.readouterr().out


def test_costs_filter_services_and_sum_multiple_periods(aws, client, services, monkeypatch):
    monkeypatch.setattr(aws, "date", Mock(today=Mock(return_value=date(2024, 3, 1))))
    ce = services["ce"]
    ce.get_cost_and_usage.return_value = {
        "ResultsByTime": [
            {"Groups": [{"Keys": ["S3"], "Metrics": {"UnblendedCost": {"Amount": "4.50"}}}]},
            {"Groups": [{"Keys": ["S3"], "Metrics": {"UnblendedCost": {"Amount": "1.25"}}}, {"Keys": ["EC2"]}]},
        ]
    }
    assert client.estimate_monthly_costs(["S3", "EC2"], days=31) == {"S3": 5.75, "EC2": 0.0}
    ce.get_cost_and_usage.assert_called_once_with(
        TimePeriod={"Start": "2024-01-30", "End": "2024-03-01"},
        Granularity="MONTHLY",
        Metrics=["UnblendedCost"],
        GroupBy=[{"Type": "DIMENSION", "Key": "SERVICE"}],
        Filter={"Dimensions": {"Key": "SERVICE", "Values": ["S3", "EC2"]}},
    )


def test_tag_resources_skips_empty_requests_and_reports_partial_failure(client, services):
    api = services["resourcegroupstaggingapi"]
    tags = {"team": "dev"}
    assert client.tag_resources([], tags) == {"succeeded": [], "failed": []}
    assert client.tag_resources(["a"], {}) == {"succeeded": [], "failed": ["a"]}
    api.tag_resources.assert_not_called()
    api.tag_resources.return_value = {"FailedResourcesMap": {"b": {"StatusCode": 403}}}
    assert client.tag_resources(["a", "b", "c"], tags) == {"succeeded": ["a", "c"], "failed": ["b"]}
    api.tag_resources.assert_called_once_with(ResourceARNList=["a", "b", "c"], Tags=tags)


def test_filter_resources_carries_filters_across_pages(client, services):
    get = services["resourcegroupstaggingapi"].get_resources
    get.side_effect = [
        {
            "ResourceTagMappingList": [{"ResourceARN": "a", "Tags": [{"Key": "env", "Value": "qa"}]}],
            "PaginationToken": "next",
        },
        {"ResourceTagMappingList": [{"ResourceARN": "b"}], "PaginationToken": ""},
    ]
    assert client.filter_resources({"env": "qa", "team": ["a", "b"]}, ["s3:bucket"]) == [
        {"arn": "a", "tags": {"env": "qa"}},
        {"arn": "b", "tags": {}},
    ]
    params = {
        "TagFilters": [{"Key": "env", "Values": ["qa"]}, {"Key": "team", "Values": ["a", "b"]}],
        "ResourceTypeFilters": ["s3:bucket"],
    }
    assert get.call_args_list == [call(**params), call(**params, PaginationToken="next")]


def test_filter_resources_stops_at_limit(client, services):
    get = services["resourcegroupstaggingapi"].get_resources
    get.return_value = {
        "ResourceTagMappingList": [{"ResourceARN": "a"}, {"ResourceARN": "b"}],
        "PaginationToken": "unused",
    }
    assert client.filter_resources(limit=1) == [{"arn": "a", "tags": {}}]
    get.assert_called_once_with()


def test_ec2_filters_and_name_tags(client, services):
    ec2 = services["ec2"]
    filters = [{"Name": "instance-state-name", "Values": ["running"]}]
    instance = {"InstanceId": "i-1", "State": {"Name": "running"}}
    tags = [{"Key": "team", "Value": "data"}, {"Key": "Name", "Value": "worker"}]
    ec2.describe_instances.return_value = {"Reservations": [{"Instances": [dict(instance, Tags=tags), instance]}]}
    assert [item["name"] for item in client.list_ec2_instances(filters)] == ["worker", ""]
    ec2.describe_instances.assert_called_once_with(Filters=filters)


def test_s3_objects_and_iam_creation_dates(client, services):
    created = date(2024, 2, 29)
    s3 = services["s3"]
    s3.list_objects_v2.return_value = {"Contents": [{"Key": "logs/a", "Size": 55, "LastModified": created}]}
    assert client.list_s3_objects("bucket", "logs/", 3) == [{"key": "logs/a", "size": 55, "modified": "2024-02-29"}]
    s3.list_objects_v2.assert_called_once_with(Bucket="bucket", Prefix="logs/", MaxKeys=3)
    services["iam"].list_users.return_value = {"Users": [{"UserName": "user", "UserId": "U", "CreateDate": created}]}
    services["iam"].list_roles.return_value = {"Roles": [{"RoleName": "role", "RoleId": "R", "CreateDate": created}]}
    assert client.list_iam_users() == [{"name": "user", "id": "U", "created": "2024-02-29"}]
    assert client.list_iam_roles() == [{"name": "role", "id": "R", "created": "2024-02-29"}]


def test_ecs_batches_cluster_descriptions(client, services):
    ecs = services["ecs"]
    ecs.list_clusters.return_value = {}
    assert client.list_ecs_clusters() == []
    ecs.describe_clusters.assert_not_called()

    arns = [f"cluster-{i}" for i in range(101)]
    ecs.list_clusters.return_value = {"clusterArns": arns}
    ecs.describe_clusters.side_effect = lambda clusters: {"clusters": [{"clusterArn": arn} for arn in clusters]}
    assert [item["arn"] for item in client.list_ecs_clusters()] == arns
    assert ecs.describe_clusters.call_args_list == [call(clusters=arns[:100]), call(clusters=arns[100:])]


def test_resource_inventory_collects_all_failures(aws, client, capsys):
    aws.boto3.Session.return_value.client.side_effect = PermissionError("access denied")
    resources = client.get_all_resources()
    keys = "identity cost ec2 s3 lambda dynamodb rds ecs eks cloudwatch sqs sns".split()
    assert resources == {f"{key}_error": "access denied" for key in keys}
    aws.print_resources(resources)
    assert capsys.readouterr().out == ""


def test_inventory_main_prints_resources(aws, services, capsys):
    services["sts"].get_caller_identity.return_value = {"Account": "123", "Arn": "user"}
    services["ce"].get_cost_and_usage.return_value = {
        "ResultsByTime": [{"Groups": [{"Keys": ["EC2"], "Metrics": {"UnblendedCost": {"Amount": "17.1"}}}]}]
    }
    services["ec2"].describe_instances.return_value = {
        "Reservations": [
            {"Instances": [{"InstanceId": "i-1", "InstanceType": "t3.micro", "State": {"Name": "running"}}]}
        ]
    }
    services["s3"].list_buckets.return_value = {"Buckets": [{"Name": "my-bucket", "CreationDate": "2022-10-10"}]}
    services["lambda"].list_functions.return_value = {
        "Functions": [{"FunctionName": "worker", "Runtime": "python3.11"}]
    }
    services["dynamodb"].list_tables.return_value = {"TableNames": ["orders"]}
    services["rds"].describe_db_instances.return_value = {
        "DBInstances": [
            {
                "DBInstanceIdentifier": "db1",
                "Engine": "mysql",
                "DBInstanceStatus": "available",
                "DBInstanceClass": "db.t3.micro",
            }
        ]
    }
    services["ecs"].list_clusters.return_value = {"clusterArns": ["arn:cluster"]}
    services["ecs"].describe_clusters.return_value = {
        "clusters": [
            {
                "clusterArn": "arn:cluster",
                "clusterName": "cluster",
                "status": "ACTIVE",
                "activeServicesCount": 1,
                "runningTasksCount": 3,
            }
        ]
    }
    services["eks"].list_clusters.return_value = {"clusters": ["k8s"]}
    services["eks"].describe_cluster.return_value = {"cluster": {"status": "ACTIVE", "version": "1.29"}}
    services["logs"].describe_log_groups.return_value = {"logGroups": [{"logGroupName": "app", "retentionInDays": 7}]}
    services["sqs"].list_queues.return_value = {"QueueUrls": ["queue"]}
    services["sqs"].get_queue_attributes.return_value = {"Attributes": {"ApproximateNumberOfMessages": "5"}}
    services["sns"].list_topics.return_value = {"Topics": [{"TopicArn": "arn:topic"}]}

    runpy.run_path(aws.__file__, run_name="__main__")
    output = capsys.readouterr().out
    for line in [
        "Account: 123",
        "EC2: $17.10",
        "i-1:  (running) - t3.micro",
        "my-bucket",
        "worker (python3.11)",
        "orders",
        "db1 (mysql) - available",
        "cluster (ACTIVE) - services: 1, running tasks: 3",
        "k8s (ACTIVE) v1.29",
        "app - retention: 7",
        "queue - messages: 5 inflight: 0",
        "arn:topic",
    ]:
        assert line in output
    assert "Filter" not in services["ce"].get_cost_and_usage.call_args.kwargs


def test_empty_bucket_skips_empty_pages_and_batches_versions_and_markers(client, services):
    s3 = services["s3"]
    versions, objects = Mock(), Mock()
    s3.get_paginator.side_effect = {"list_object_versions": versions, "list_objects_v2": objects}.__getitem__
    entries = [{"Key": "logs/a", "VersionId": str(i)} for i in range(1000)]
    marker = {"Key": "logs/b", "VersionId": "old"}
    versions.paginate.return_value = [{}, {"Versions": entries, "DeleteMarkers": [marker]}]
    objects.paginate.return_value = [{"Contents": []}, {"Contents": [{"Key": "logs/c", "Size": 12}]}]
    s3.delete_objects.side_effect = [{"Deleted": entries}, {}, {"Deleted": [{"Key": "logs/c"}]}]
    assert client.empty_s3_bucket("bucket", "logs/") == 1001
    for paginator in versions, objects:
        paginator.paginate.assert_called_once_with(Bucket="bucket", Prefix="logs/")
    assert s3.delete_objects.call_args_list == [
        call(Bucket="bucket", Delete={"Objects": batch, "Quiet": True})
        for batch in (entries, [marker], [{"Key": "logs/c"}])
    ]


@pytest.mark.parametrize("force", [False, True])
def test_delete_bucket_respects_force(client, services, monkeypatch, force):
    s3 = services["s3"]
    monkeypatch.setattr(client, "empty_s3_bucket", s3.empty)
    assert client.delete_s3_bucket("bucket", force=force)
    expected = [call.empty("bucket")] if force else []
    assert s3.method_calls == [*expected, call.delete_bucket(Bucket="bucket")]


def test_delete_lambda_forwards_function_name(client, services):
    assert client.delete_lambda_function("worker")
    services["lambda"].delete_function.assert_called_once_with(FunctionName="worker")


@pytest.mark.parametrize("wait", [False, True])
def test_termination_waits_for_confirmed_instances_and_tables_only(client, services, wait):
    ec2, dynamo = services["ec2"], services["dynamodb"]
    ec2.terminate_instances.return_value = {"TerminatingInstances": [{"InstanceId": "i-1"}]}
    assert client.terminate_ec2_instances(["i-1", "i-2"], wait=wait) == ["i-1"]
    ec2.terminate_instances.assert_called_once_with(InstanceIds=["i-1", "i-2"])
    assert client.delete_dynamodb_table("orders", wait=wait)
    dynamo.delete_table.assert_called_once_with(TableName="orders")
    if wait:
        ec2.get_waiter.assert_called_once_with("instance_terminated")
        ec2.get_waiter.return_value.wait.assert_called_once_with(InstanceIds=["i-1"])
        dynamo.get_waiter.assert_called_once_with("table_not_exists")
        dynamo.get_waiter.return_value.wait.assert_called_once_with(TableName="orders")
    else:
        ec2.get_waiter.assert_not_called()
        dynamo.get_waiter.assert_not_called()


def test_delete_rds_default_and_final_snapshot_options(client, services):
    rds = services["rds"]
    assert client.delete_rds_instance("db")
    rds.delete_db_instance.assert_called_once_with(
        DBInstanceIdentifier="db", SkipFinalSnapshot=True, DeleteAutomatedBackups=True
    )
    rds.get_waiter.assert_not_called()
    assert client.delete_rds_instance(
        "db", skip_final_snapshot=False, delete_automated_backups=False, final_snapshot_identifier="final", wait=True
    )
    rds.delete_db_instance.assert_called_with(
        DBInstanceIdentifier="db",
        SkipFinalSnapshot=False,
        DeleteAutomatedBackups=False,
        FinalDBSnapshotIdentifier="final",
    )
    rds.get_waiter.assert_called_once_with("db_instance_deleted")
    rds.get_waiter.return_value.wait.assert_called_once_with(DBInstanceIdentifier="db")

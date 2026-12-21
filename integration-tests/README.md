# Integration Tests

The integration tests are using all modules combined with real external services (locally) such as Lambda, DynamoDB and S3-compatible storage for AWS, and CosmosDB for Azure.

## 🚀 How to run

Tests are run locally in docker containers. You start the tests for all cloud providers by running:

`make integration-test`

This will take a few minutes.

### 👀 What is happening?

For each test it will:

1. Start the services (lambda, S3, etc) in containers
1. Bootstrap tables and create buckets
1. Run the test
1. Tear down the services

### 🎯 Targeting

You can target a specific cloud provider by running

- AWS: `make aws-integration-tests`
- Azure: `make azure-integration-tests`

### 🔐 IAM harness

`make aws-iam-tests` installs InfraWeave's own AWS infrastructure
([`terraform/aws`](../terraform/aws)) into floci with IAM enforcement on: an Organization with
two workload accounts, the central module and a workload module in each. The `iam::` tests
then follow the internal-api Lambda's credential chain through the real roles and check what
they allow, for example that a session for workload account A can't read B's deployments or
launch runners in B. One install serves all of a run's tests and takes about a minute.

It needs OpenTofu on the PATH and DNS for `localhost.floci.io`, floci's name that resolves
every subdomain to 127.0.0.1 (S3 Control puts the account id in front of the host). The
Terraform roots are in [`tests/e2e/terraform/aws`](tests/e2e/terraform/aws); see
[`tests/e2e/harness.rs`](tests/e2e/harness.rs) for how they are applied. The tests also run as part
of `make aws-integration-tests`, and skip on Azure.

## 🔋 What is included?

Tests include:

- Pushing different versioned modules
- Downloading modules
- Setting up a kubernetes cluster

Tests does not yet include:

- Running the terraform_runner (is currently mocked)

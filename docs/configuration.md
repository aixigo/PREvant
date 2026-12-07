# Configuration and Customization

Users can customize PREvant's operations by adjusting settings in a
configuration file [TOML](https://github.com/toml-lang/toml) that is mounted to
the container's path `/app/config.toml` (path can be changed by the CLI option
`--config`). Additionally, PREvant utilizes [figment][1] (a library
for declaring and combining configuration sources and extracting typed values
from the combined sources), to read configuration options from file, environment
variable, and from some CLI options.

## Authentication

See [authentication.md](authentication.md) how to configure authentication (highly recommended).

## <a name="db"></a>Persistent Database

 It is recommended to use a database configuration because this provides a) a
 persistent work queue and b) the back-up and restore of applications will be
 available. See [database.md](database.md) how to configure a database
 connection.

> [!NOTE]
> The back-up and restore feature is only available for Kubernetes backend
> because it requires that the deployment work with a common deployed
> description. In Kubernetes land this description are the Kubernetes manifests
> like deployments, ingresses, etc. In Docker land this is Docker compose and
> this support has to be implemented first via
> [#146](https://github.com/aixigo/PREvant/issues/146).

## <a name="runtime-configuration"></a>Runtime Configuration

PREvant can be operated in [Docker compose](../examples/Docker/README.md) or
[Kubernetes](../examples/Kubernetes/README.md) as there are options to
configure the way how PREvant interacts with these runtimes (see sub sections
below).

### Docker

There is also support for Podman as technical alternative to Docker. If there
is no Docker daemon available, Podman can be enabled by setting the
`--runtime-type` CLI flag or by configuring it via config file.

```toml
[runtime]
type = 'Podman'
```

### Kubernetes

```toml
[runtime]
type = 'Kubernetes'

# This map of annotations allows to add additionall annotations to Kubernetes namespaces that will be created
# through PREVant. In this example, the annotations will be used to connect the namespaces to a Rancher project.
# Futher information is provided here: https://stackoverflow.com/a/74405246/5088458
[runtime.annotations.namespace]
'field.cattle.io/projectId' = 'rancher-project-id'

[runtime.downwardApi]
# Path to the file that contains the labels that have been assigned to the PREvant deployemnt itself.
# This information is crucial if you run PREvant behind a Traefik instance that enforces the user ot be
# logged in.
labelsPath = '/run/podinfo/labels'

[runtime.storageConfig]
# Size of the storage space that is reserved and mounted to the deployed companion with storage.
# If unspecified storage is defaulted to 2g.
storageSize = '10g'
# Storage class denotes the type of storage to be used for companions deployed with storage.
# Manually managed storage classes can be specified here. If unspecified default storage class will be used.
storageClass = 'local-path'
```

In case your Kubernetes cluster has strict requirement the default deployments,
the following configuration option allows PREvant to apply a default [security
context for a
pod](https://kubernetes.io/docs/tasks/configure-pod-container/security-context/#set-the-security-context-for-a-pod)
to the deployments.

```toml
[runtime.securityContext]
runAsUser = 1000
runAsGroup = 3000
supplementalGroups = [4000]
supplementalGroupsPolicy = 'Strict'
```

## Application Options

The following table `applications` can be used to set some global options for
all applications that PREVant deploys.

```toml
[applications]
# Restrict the number of applications that can be deployed. Default is no limit
max = 10

# The default application name that will be displayed first in the dashboard
# and also the application from which services will be replicated.
#
# See Section 4 “Composing Microservices with PREvant” in
# http://dx.doi.org/10.4230/OASIcs.Microservices.2017-2019.5 to get a detailed
# explanation what replication in the context of PREvant is.
defaultApp = "master"

# Configures PREvant to always replicate, to replicate only when specified in
# the deployment request or to never replicate.
replicationCondition = "always-from-default-app" # | "replicate-only-when-requested" | "never"

# Path to a YAML file that provides a set of example creation payloads to help people
# to deploy applications. For example,
#
# The format of the file must look as defined here:
# https://swagger.io/docs/specification/v3_0/adding-examples/#examples-for-xml-and-html-data
#
# wordpress:
#    summary: A simple example how one can deploy a Wordpress blog.
#    value: …
# nextcloud:
#    summary: A simple example how one can deploy a Nextcloud instance.
#    value: …
openApiExamples = "/path/to/examples.yaml"
```

### Automated Back-up and Clean-up

PREvant offers to clean up applications that aren't in use. Therefore, PREvant
can utilize [Traefik
metrics](https://doc.traefik.io/traefik/v3.5/observe/metrics/) together with
Prometheus as a metrics store.

Please note, that database as persistent store is required (see [database
config](#db)).

For example, in a Kubernetes spec add metrics flags to your Traefik instance.

```yaml
spec:
  containers:
  - name: traefik
    args:
    - --api
    - --api.insecure
    - --providers.docker
    - --log.level=INFO
    - --metrics.prometheus
    - --metrics.prometheus.addRoutersLabels
```

And make sure that Prometheus has a configuration that scrapes the Traefik metrics:

```yaml
scrape_configs:
  - job_name: 'traefik'
    static_configs:
      - targets: ['traefik:8080']
```

Then you can configure PREvant to back-up applications based on the usage
metrics. Following example provides a configuration to move applications into
back-up if an application hasn't been accessed within two hours.

```toml
[applications.backups.automated]
# Configuration to the Prometheus metrics store
metricsProvider = { prometheusUrl = "http://localhost:9090/" }
# (optional): by default one this is set to two hours
timeToUse = '2hours'

# An optional list of regular expression that checks tell PREvant which
# applications won't be moved to backups.
#
# (optional): By default this will be equal to the defaultApp.
permanentApps = [ "master" ]

# This configuration option tells PREvant when there are the busy hours with a
# UTC based cron expression. When this option is set, PREvant will not perform
# any automated backups.
# (optional): not set by default
busyHours = { start = "0 0 8 * * Mon-Fri", end = "0 0 16 * * Mon-Fri" }
```

Once the application is moved to backups, PREvant will also monitor the list of
backups and keeps them clean, by default deleting backups after two weeks.

```toml
[applications.backups]
# Time how long backups are kept in the database. If the time exceeds, the
# backup will be deleted. If you want to keep backups forever, use 'unlimited'
#
# (optional): default is 2weeks
timeToRestore = '2weeks'
```


## Container Options

The following table `containers` can be used to set some global options for all the OCI containers that PREvant deploys.
For example, restricting the memory usage of containers, as shown below. For full reference see the example below:

```toml
[containers]

# Restrict memory usage of containers
memory_limit = '1g'
```

## Issue Tracking options

Application names are compared to issues which will be linked to cards on the frontend. Therefore, the REST backend needs to be able to compare the application names with issue tracking information.

Currently, Jira is supported as the tracking system.

```toml
[jira]
host = 'https://jira.example.com'
apiKey = '${env:JIRA_API_KEY}'
```

```toml
[jira]
host = 'https://jira.example.com'
user = ''
password = '${env:JIRA_PASSWORD}'
```

## Frontend options

PREvant provides configuration options to customize the frontend. Currently, you can set the title of the HTML document:

```toml
[frontend]
title = 'My Environment'
```

## Services

PREvant offers centralized configuration options for services deployed via its REST-API. For example, you can specify that PREvant mounts a secret for a specific service of an application.

### Secrets

Similar to secrets in [Docker Swarm](https://docs.docker.com/engine/swarm/secrets/) and [Docker-Compose](https://docs.docker.com/compose/compose-file/#secrets), PREvant mounts secrets under `/run/secrets/<secret_name>`. Therefore, you can use the following configuration section to define secrets for each service.

Following example provides two secrets for the service `nginx`, mounted at `/run/secrets/cert.pem` and `/run/secrets/key.pem`, available for the application `master`.

```toml
[services.nginx]
[[services.nginx.secrets]]
# The name of the secret mounted in the container.
name = "cert.pem"
# base64 encoded value of the secret
data = "LS0tLS1CRUdJTiBDRVJUSUZJQ0FURS…FUlRJRklDQVRFLS0tLS0K"
# An optional regular expression that checks if the secret has to be
# mounted for this service. Default is ".+" (any app)
appSelector = "master"
# An optional path that points to the secret's parent directory.
# Default is "/run/secrets"
path = "/run/secrets"

[[services.nginx.secrets]]
name = "key.pem"
data = "LS0tLS1CRUdJTiBFTkNSWVBURUQgUF…JVkFURSBLRVktLS0tLQo="
```

## Companions

See [here](companions.md) how to configure companions.

## Registries

Private registries require login information, therefore, PREvant offers authentication for secured registries. Add following block to your configuration file:

```toml
[registries.'docker.io']
username = "user"
password = "pass"

[registries.'registry.gitlab.com']
username = "oauth2"
# Value will be read from the environment variable SOME_VAR_NAME.
password = "${env:SOME_VAR_NAME}"
```

[Docker hub has a pull rate limit.](https://docs.docker.com/docker-hub/download-rate-limit/)
If you have a mirror registry then you can configure it as in the following example:

```toml
[registries.'docker.io']
mirror = "docker-mirror.example.com/registry"
```

## Configure With Environment Variables

As stated above, PREvant utilizes [figment][1] to resolve configuration values from file, environment variables, and CLI options. The following example shows how environment variables can be used to configure PREvant:

```bash
# Configure downwardApi label path
export PREVANT_RUNTIME='{downwardApi={labelsPath="/random"}}'

# Use GitLab token to pull images from a private registry
export PREVANT_REGISTRIES='{"registry.gitlab.com"={username="oauth2",password="your-private-token"}}'
```

[1]: https://docs.rs/figment/latest/figment/#overview

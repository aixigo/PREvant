# Companion Configuration

For better understanding, take a look at [Companions
section](../README.md#companions) to
grasp what a companion is. The following sections provide example configurations
for these use cases.

A simple, but limited configuration of companions can be done via the
`config.toml` file for [application companions](#application-wide) and [service
companions](#service-based). More complex companions can be created via
[bootstrapping](#bootstrapping-from-the-infrastructure-backend).

## Static Configuration

### Application Wide

If you want to include an OpenID provider for every application, you could use
the following configuration:

```toml
[companions.openid]
type = 'application'
image = 'private.example.com/library/openid:latest'
env = [ 'KEY=VALUE' ]
```

The provided values of `serviceName` and `env` can include the [handlebars syntax][handlebars] in order to access dynamic values.

Additionally, you could mount files that are generated from handlebars templates (example contains a properties generation):

```toml
[companions.openid.volumes]
"/path/to/volume.properties" = """
remote.services={{#each services~}}
  {{~#if (eq type 'instance')~}}
    {{name}}:{{port}},
  {{~/if~}}
{{~/each~}}
"""
```

Furthermore, you can provide labels through handlebars templating:

```toml
[companions.openid.labels]
"com.github.prevant" = "bar-{{application.name}}"
```

#### Routing

If you need to customize the routing behaviour of companions you can adjust it
for companions. For example, [Adminer](https://hub.docker.com/_/adminer) needs
some adjustments to accept logins running behind a reverse proxy (which is
Traefik).

```toml
[companions.adminer]
type = 'application'
image = 'adminer:4.8.1'

[companions.adminer.routing.additionalMiddlewares]
headers = { 'customRequestHeaders' = { 'X-Forwarded-Prefix' =  '/{{application.name}}/adminer' } }
```

In addition, you can overwrite the whole routing of the companion. For example,
if you want to make the Adminer available under
`/{{application.name}}/adminer/sub-path/` you can provide following
configuration.

```toml
[companions.adminer]
type = 'application'
image = 'adminer:4.8.1'

[companions.adminer.routing]
rule = 'PathPrefix(`/{{application.name}}/adminer/sub-path`)'

[companions.adminer.routing.additionalMiddlewares]
headers = { 'customRequestHeaders' = { 'X-Forwarded-Prefix' =  '/{{application.name}}/adminer/sub-path' } }
stripPrefix = { 'prefixes' = [ '/{{application.name}}/adminer/sub-path' ] }
```

Please, note that PREvant in the latter case does not set the [StripPrefix
Middleware](https://doc.traefik.io/traefik/middlewares/http/stripprefix/) and
it needs to be recreated.

#### Template Variables

The list of available handlebars variables:

- `application`: The companion's application information
  - `name`: The application name
  - `baseUrl`: The URL that all services in the application share (only
    available on K8s at the moment)
- `services`: An array of the services of the application. Each element has the
  following structure:
  - `name`: The service name which is equivalent to the network alias
  - `image`: The service's OCI image
  - `port`: The exposed port of the service
  - `type`: The type of service. For example, `instance`, `replica`, `app-companion`, or `service-companion`.
- `userDefined`: see [user defined schema configuration](user-defined-schema.md).

#### Handlebar Helpers

PREvant provides some handlebars helpers which can be used to generate more complex configuration files. See Handlebar's [block helper documentation](https://handlebarsjs.com/guide/block-helpers.html#basic-blocks) for more details.

- `{{#isCompanion <type>}}` A conditional handlerbars block helper that checks if the given service type matches any companion type.
- `isNotCompanion <type>` A conditional handlerbars block helper that checks if the given service type does not match any companion type.

Additionally, check out the [builtin extra helpers][builtin-extra-helpers]
PREvant offers via the [Handlebars Rust library][handlebars-rust].

### Service Based

The service-based companions work in the same way as the application-based
services. Ensure that the `serviceName` is unique by using handlebars
templating.

```toml
[companions.service-name]
serviceName = '{{service.name}}-db'
image = 'postgres:11'
env = [ 'KEY=VALUE' ]

[companions.service-name.postgres.volumes]
"/path/to/volume.properties" == "…"
[companions.openid.labels]
"com.github.prevant" = "bar-{{application.name}}"
```


#### Template Variables

The list of available handlebars variables:

- `application`: The companion's application information
  - `name`: The application name
  - `baseUrl`: The URL that all services in the application share (only
    available on K8s at the moment)
- `service`: The companion's service containing the following fields:
  - `name`: The service name which is equivalent to the network alias
  - `image`: The service's OCI image
  - `port`: The exposed port of the service
  - `type`: The type of service. For example, `instance`, `replica`, `app-companion`, or `service-companion`.
- `userDefined`: see [user defined schema configuration](user-defined-schema.md).

### Deployment Strategy

Companions offer different deployment strategies, enabling a companion to be
restarted or remain running based on specific conditions. Therefore, PREvant
offers following configuration flags:

```toml
[companions.openid]
type = 'application'
image = 'private.example.com/library/openid:latest'
deploymentStrategy = 'redeploy-on-image-update'
```

`deploymentStrategy` offers the following values and if a companion exists for an app, following strategy will be applied:

- `redeploy-always` (_default_): Re-deploys the companion every time there is a new deployment request.
- `redeploy-on-image-update`: Re-deploys the companion if there is a newer image version available.
- `redeploy-never`: Even if there is a new deployment request the companion won't be redeployed and stays running.

### Storage Strategy

Companions may have varying storage requirements and storage strategies cater to these by offering the below configuration flags:

```toml
[companions.postgres]
type = 'application'
image = 'postgres:latest'
storageStrategy = 'mount-declared-image-volumes'
```

`storageStrategy` offers the following values to determine how storage is managed for a companion:

- `none` (_default_): Companion is deployed without persistent storage.
- `mount-declared-image-volumes`: Mounts the volume paths declared within the image, providing persistent storage for the companion.

### Backend Specific Configurations

Some configurations of the environment in that PREvant operates, require that
companions may have additional runtime configurations. For example, a
Kubernetes cluster operator may require that all pods/deployments/… have a
valid [security
context](https://kubernetes.io/docs/tasks/configure-pod-container/security-context/)
annotation.

Similar to the `runtime` configurations option in [global runtime
configurations](./configuration.md#runtime-configuration), for each companion
the field `runtime` can be used to instruct PREvant to create the bootstrapping
containers with additional configurations. #### Kubernetes

```toml
[companions.postgres]
type = 'application'
image = 'postgres:latest'
runtime = {
   # See subsections for available options
}
```

#### Kubernetes

 - `securityContext`: instructs PREvant to create the companion with [security
   context for a
   pod](https://kubernetes.io/docs/tasks/configure-pod-container/security-context/#set-the-security-context-for-a-pod)
   settings (see example below).

   ```toml
   [companions.postgres]
   type = 'application'
   image = 'postgres:latest'
   [companions.postgres.runtime.securityContext]
   runAsUser = 1000
   runAsGroup = 3000
   supplementalGroups = [4000]
   supplementalGroupsPolicy = 'Strict'
   ```

   If not set and the security context is set globally in [global runtime
   configurations](./configuration.md#runtime-configuration), the default
   security context will be applied.

## Bootstrapping From the Infrastructure Backend

When the [static configuration](#static-configuration) is insufficient for your
use case, then PREvant can utilize the underlying infrastructure to bootstrap
the companion configuration from the stdout of containers that are run once
within the infrastructure (depicted by the following image). PREvant's static
companion configuration might be insufficient if services of the application
rely on volume sharing among services (see [#123][persistent-data-issue]) or
when operations are required to be run at the application's start up, e.g.
importing test data.

![](../assets/bootstrap-companions.svg "Illustration how bootstrapping of companions work")

In the depicted images PREvant will start one or more containers on the
infrastructure backend that are expected to generate output on standard out
(stdout) that will be parsed by PREvant that needs to be native to the
underlying infrastructure.

- When PREvant uses Kubernetes as the infrastructure runtime, the bootstrap
  containers need to output [Kubernetes manifests][k8s-manifest] and PREvant
  has to be authorized via
  [RBACs](https://kubernetes.io/docs/reference/access-authn-authz/rbac/) to
  create, patch and delete these generated Kubernetes manifests.

  Make sure to output YAML that is compatible with 1.1 and 1.2
  (For example, bitnami helm charts have been adjusted in part in that regard,
  see [here][zookeeper-yaml-1.2-pr] and [here][kafka-yaml-1.2-pr]).
  :information_source: set `RUST_LOG=info,prevant::infrastructure=trace` to
  debug parsing issues.
- Docker: not yet implemented this project aims is to support [Docker
  compose][docker-compose] files.

Then before deploying these bootstrapped companions PREvant merges them with
the objects generated from the HTTP request payload (all bootstrapped
companions will be considered as application companions). Thus you can add or
overwrite configurations. For example, you can change the image used or an
environment variable. If you overwrite any configuration the companion will be
turned into an instance.

The following configuration block depicts that an image
`registry.example.com/user/bootstrap-helm-chart:lastet` is based on a [Helm
chart][helm-chart] that generates an OpenID provider for your application with
[Keycloak][keycloak]. Additionally, it is possible to pass additional arguments
to the container than can be templated with [Handlebars][handlebars].

```toml
[[companions.bootstrapping.containers]]
image = "registry.example.com/user/bootstrap-helm-chart:latest"
args = [
   "--set", "keycloak.httpRelativePath=/{{application.name}}/keycloak/",
   "--set", "keycloak.redirectUris[0]={{application.baseUrl}}oauth_redir"
]
```

The list of available handlebars variables for bootstrap container arguments
and the container image:

- `application`: The companion's application information
  - `name`: The application name
  - `baseUrl`: The URL that all services in the application share
- `infrastructure`: Holds information that are specific to the underlying
  infrastructure.
  - 'namespace' (Kubernetes): the name of the namespace where the application
    will be installed in.
- `userDefined`: see [user defined schema configuration](user-defined-schema.md).
- `services`: An array of the services of the application. Each element has the
  following structure:
  - `name`: The service name which is equivalent to the network alias
  - `image`: The service's OCI image
  - `port`: The exposed port of the service
  - `type`: The type of service. For example, `instance`, `replica`, `app-companion`, or `service-companion`.

Additionally, check out the [builtin extra helpers][builtin-extra-helpers]
PREvant offers via the [Handlebars Rust library][handlebars-rust].

### Random Secret Generation

The bootstrapping infrastructure may generate random secrets. For example, if
an OpenID provider and API is provided by the bootstrapping container, they may
share an OpenID client secret so that each of them trust each other. The
generation of the secret may be random, e.g. in Helm template functions such as
[`randNumeric`](https://helm.sh/docs/chart_template_guide/function_list/#randalphanum-randalpha-randnumeric-and-randascii).
However, updating the application with a second bootstrapping run, will
generate a new random secret that may be cause issues in the deployments.

In order to prevent issues, PREvant will provide the secrets from previous
bootstrapping runs, to the second bootstrapping run. For example, if a
bootstrapping container generates following secret, in which `$(</dev/urandom
…)` is placeholder for randomness (shell variable expansion), in the second
bootstrapping run, PREvant will mount the existing secret under
`/run/secrets/dotfile-secret/.secret-file` (the pattern is
`/run/secrets/<secret-name>/<secret-data-key>`).

Instead for generating a random value every time, the bootstrapping container
must look into `/run/secrets/<secret-name>/<secret-data-key>` and reuse the
value if present. Otherwise, it should generate a random value.

### Backend Specific Configurations

Some configurations of the environment in that PREvant operates, require that
bootstrapping containers may have additional runtime configurations. For
example, a Kubernetes cluster operator may require that all pods/deployments/…
have a valid [security
context](https://kubernetes.io/docs/tasks/configure-pod-container/security-context/)
annotation.

Similar to the `runtime` configurations option in [global runtime
configurations](./configuration.md#runtime-configuration), for each
bootstrapping container the field `runtime` can be used to instruct PREvant to
create the bootstrapping containers with additional configurations.

```toml
[[companions.bootstrapping.containers]]
image = "registry.example.com/user/bootstrap-helm-chart:latest"
args = [ "…" ]
runtime = {
   # See subsections for available options
}
```

#### Kubernetes

 - `securityContext`: instructs PREvant to create the bootstrapping pod with
   [security context for a
   container](https://kubernetes.io/docs/tasks/configure-pod-container/security-context/#set-the-security-context-for-a-container)
   settings (see example below).

   ```toml
   [[companions.bootstrapping.containers]]
   image = "registry.example.com/user/bootstrap-helm-chart:latest"
   args = [ "…" ]
   [[companions.bootstrapping.containers.runtime.securityContext]]
   runAsUser = 1000
   runAsGroup = 3000
   allowPrivilegeEscalation = true
   ```

   If not set and the security context is set globally in [global runtime
   configurations](./configuration.md#runtime-configuration), the default
   security context will be applied via the pod that runs all bootstrapping
   containers at once.

[docker-compose]: https://docs.docker.com/compose/
[handlebars]: https://handlebarsjs.com/
[handlebars-rust]: https://github.com/sunng87/handlebars-rust/
[builtin-extra-helpers]: https://github.com/sunng87/handlebars-rust/blob/master/src/helpers/helper_extras.rs#L6
[helm-chart]: https://helm.sh/docs/topics/charts/
[k8s-manifest]: https://kubernetes.io/docs/reference/glossary/?all=true#term-manifest
[keycloak]: https://www.keycloak.org/
[persistent-data-issue]: https://github.com/aixigo/PREvant/issues/123
[zookeeper-yaml-1.2-pr]: https://github.com/bitnami/charts/pull/21081
[kafka-yaml-1.2-pr]: https://github.com/bitnami/charts/pull/21086

use super::{
    infrastructure::KubernetesInfrastructureError,
    payloads::{convert_k8s_ingress_to_traefik_ingress, kubernetes_deployement_to_service_config},
};
use crate::{
    config::BootstrappingContainer,
    infrastructure::{
        APP_NAME_LABEL, SERVICE_NAME_LABEL,
        kubernetes::{
            element::{K8sBackupElement, K8sElement},
            payloads::{
                convert_k8s_traefik_crds_to_domain_traefik_routes, ingress_route_payload,
                ingress_route_payload_base, middleware_payload,
            },
            traefik_crds::{TraefikIngressRoute, TraefikMiddleware},
        },
    },
};
use anyhow::Result;
use domain::{
    AppName, Image,
    app_deployment::{
        BootstrappedCompanion, BootstrappedCompanions, MergeBootstrappedElementsContext,
    },
    traefik::TraefikVersion,
};
use futures::{AsyncReadExt, StreamExt, TryStreamExt};
use handlebars::RenderError;
use k8s_openapi::{
    DeepMerge, Metadata,
    api::{
        apps::v1::{Deployment, StatefulSet},
        batch::v1::{CronJob, Job},
        core::v1::{
            ConfigMap, Container, LocalObjectReference, PersistentVolumeClaim, Pod, PodSpec,
            Secret, SecretVolumeSource, Service, ServiceAccount, Volume, VolumeMount,
        },
        networking::v1::NetworkPolicy,
        rbac::v1::{Role, RoleBinding},
    },
    apimachinery::pkg::apis::meta::v1::LabelSelector,
};
use kube::{
    Api, Client, Resource, ResourceExt,
    api::{ApiResource, ListParams, LogParams, Patch, PatchParams, PostParams, WatchParams},
    core::{ObjectMeta, WatchEvent, discovery, dynamic},
};
use log::{debug, trace, warn};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    str::FromStr,
};

static BOOTSTRAPPED_SECRET: &str = "com.aixigo.preview.servant.bootstrapped-secret";

pub(super) struct K8sDeploymentUnit {
    roles: Vec<Role>,
    role_bindings: Vec<RoleBinding>,
    stateful_sets: Vec<StatefulSet>,
    config_maps: Vec<ConfigMap>,
    secrets: Vec<Secret>,
    pvcs: Vec<PersistentVolumeClaim>,
    services: Vec<Service>,
    pods: Vec<Pod>,
    deployments: Vec<Deployment>,
    jobs: Vec<Job>,
    cron_jobs: Vec<CronJob>,
    service_accounts: Vec<ServiceAccount>,
    policies: Vec<NetworkPolicy>,
    traefik_ingresses: Vec<TraefikIngressRoute>,
    traefik_middlewares: Vec<TraefikMiddleware>,
    traefik_version: TraefikVersion,
    dynamic_objects: Vec<(dynamic::DynamicObject, ApiResource)>,
}

#[cfg(test)]
impl serde::Serialize for K8sDeploymentUnit {
    fn serialize<S>(&self, serializer: S) -> std::prelude::v1::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeSeq;
        let Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version: _,
            dynamic_objects,
        } = self;

        let len = roles.len()
            + config_maps.len()
            + secrets.len()
            + pvcs.len()
            + services.len()
            + service_accounts.len()
            + policies.len()
            + deployments.len()
            + jobs.len()
            + cron_jobs.len()
            + stateful_sets.len()
            + traefik_ingresses.len()
            + traefik_middlewares.len()
            + pods.len();

        let mut seq = serializer.serialize_seq(Some(len))?;
        for role in roles.iter() {
            seq.serialize_element(role)?;
        }
        for role_binding in role_bindings.iter() {
            seq.serialize_element(role_binding)?;
        }
        for config_map in config_maps.iter() {
            seq.serialize_element(config_map)?;
        }
        for secret in secrets.iter() {
            seq.serialize_element(secret)?;
        }
        for pvc in pvcs.iter() {
            seq.serialize_element(pvc)?;
        }
        for service in services.iter() {
            seq.serialize_element(service)?;
        }
        for service_account in service_accounts.iter() {
            seq.serialize_element(service_account)?;
        }
        for policy in policies.iter() {
            seq.serialize_element(policy)?;
        }
        for deployment in deployments.iter() {
            seq.serialize_element(deployment)?;
        }
        for job in jobs.iter() {
            seq.serialize_element(job)?;
        }
        for cron_job in cron_jobs.iter() {
            seq.serialize_element(cron_job)?;
        }
        for stateful_set in stateful_sets.iter() {
            seq.serialize_element(stateful_set)?;
        }
        for ingress in traefik_ingresses.iter() {
            seq.serialize_element(ingress)?;
        }
        for middleware in traefik_middlewares.iter() {
            seq.serialize_element(middleware)?;
        }
        for pod in pods.iter() {
            seq.serialize_element(pod)?;
        }
        for (dynamic_object, _ar) in dynamic_objects.iter() {
            seq.serialize_element(dynamic_object)?;
        }

        seq.end()
    }
}

macro_rules! empty_read_only_metadata_fields {
    ($meta:expr) => {{
        $meta.annotations = $meta.annotations.take().map(|mut annotations| {
            annotations.remove(&String::from("deployment.kubernetes.io/revision"));
            annotations
        });
        $meta.managed_fields = None;
        $meta.creation_timestamp = None;
        $meta.deletion_grace_period_seconds = None;
        $meta.deletion_timestamp = None;
        $meta.generation = None;
        $meta.resource_version = None;
        $meta.uid = None;
    }};
}

macro_rules! empty_read_only_fields {
    ($field:expr) => {
        for meta in $field.map(|manifest| manifest.metadata_mut()) {
            empty_read_only_metadata_fields!(meta);
        }
    };
    ($field:expr, $( $additional_field:ident ),* ) => {
        empty_read_only_fields!($field);

        for manifest in $field {
            $( manifest.$additional_field = None; )*
        }
    };
    ($field:expr, $( $additional_field:ident ),* (spec => $( $additional_field_in_spec:ident ),*)) => {
        empty_read_only_fields!($field, $( $additional_field )*);

        for manifest in $field {
            if let Some(spec) = manifest.spec.as_mut() {
                $( spec.$additional_field_in_spec = None; )*
            }
        }
    }
}

impl IntoIterator for K8sDeploymentUnit {
    type Item = K8sElement;
    type IntoIter = std::vec::IntoIter<K8sElement>;

    fn into_iter(self) -> Self::IntoIter {
        let Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version: _,
            dynamic_objects,
        } = self;

        roles
            .into_iter()
            .map(K8sElement::from)
            .chain(role_bindings.into_iter().map(K8sElement::from))
            .chain(stateful_sets.into_iter().map(K8sElement::from))
            .chain(config_maps.into_iter().map(K8sElement::from))
            .chain(secrets.into_iter().map(K8sElement::from))
            .chain(pvcs.into_iter().map(K8sElement::from))
            .chain(services.into_iter().map(K8sElement::from))
            .chain(pods.into_iter().map(K8sElement::from))
            .chain(deployments.into_iter().map(K8sElement::from))
            .chain(jobs.into_iter().map(K8sElement::from))
            .chain(cron_jobs.into_iter().map(K8sElement::from))
            .chain(service_accounts.into_iter().map(K8sElement::from))
            .chain(policies.into_iter().map(K8sElement::from))
            .chain(traefik_ingresses.into_iter().map(K8sElement::from))
            .chain(traefik_middlewares.into_iter().map(K8sElement::from))
            .chain(dynamic_objects.into_iter().map(K8sElement::from))
            // TODO: once https://doc.rust-lang.org/unstable-book/language-features/type-alias-impl-trait.html
            // is stabilized this allocation can go away.
            .collect::<Vec<_>>()
            .into_iter()
    }
}

pub(super) struct BootstrappingLogStream<'a> {
    pub(super) bootstrapping_container: &'a BootstrappingContainer,
    pub(super) log_stream: Box<dyn futures::AsyncBufRead + Unpin + Send>,
}

/// A small helper type to make sure that bootstrapping labels (see [`BOOTSTRAPPED_SECRET`]) are
/// generate according to the Kubernetes spec
#[derive(Eq, Hash, PartialEq)]
struct BootstrappedSecretMarker<'a>(&'a BootstrappingContainer);

impl<'a> std::fmt::Display for BootstrappedSecretMarker<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut hasher = Sha256::new();
        hasher.update(self.0.image.to_string());
        for arg in &self.0.args {
            hasher.update(arg);
        }

        let image_name = self.0.image.to_string();
        let image_name = image_name
            .chars()
            .map(|c| match c {
                '-' | 'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | '.' => c,
                _ => '_',
            })
            .take(46)
            .collect::<String>();

        let hash256 = hasher.finalize();
        write!(
            f,
            "{image_name}-{}",
            (hash256[0..8])
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    }
}

impl K8sDeploymentUnit {
    fn sorted(self) -> Self {
        let Self {
            mut roles,
            mut role_bindings,
            mut stateful_sets,
            mut config_maps,
            mut secrets,
            mut pvcs,
            mut services,
            mut pods,
            mut deployments,
            mut jobs,
            mut cron_jobs,
            mut service_accounts,
            mut policies,
            mut traefik_ingresses,
            mut traefik_middlewares,
            traefik_version,
            mut dynamic_objects,
        } = self;

        fn sort_by<T>(a: &T, b: &T) -> std::cmp::Ordering
        where
            T: kube::Resource,
        {
            a.meta().name.as_deref().cmp(&b.meta().name.as_deref())
        }

        roles.sort_by(sort_by);
        role_bindings.sort_by(sort_by);
        stateful_sets.sort_by(sort_by);
        config_maps.sort_by(sort_by);
        secrets.sort_by(sort_by);
        pvcs.sort_by(sort_by);
        services.sort_by(sort_by);
        pods.sort_by(sort_by);
        deployments.sort_by(sort_by);
        jobs.sort_by(sort_by);
        cron_jobs.sort_by(sort_by);
        service_accounts.sort_by(sort_by);
        policies.sort_by(sort_by);
        traefik_ingresses.sort_by(|a, b| match (a, b) {
            (TraefikIngressRoute::V2(a), TraefikIngressRoute::V2(b)) => sort_by(a, b),
            (TraefikIngressRoute::V2(_), TraefikIngressRoute::V3(_)) => std::cmp::Ordering::Less,
            (TraefikIngressRoute::V3(_), TraefikIngressRoute::V2(_)) => std::cmp::Ordering::Greater,
            (TraefikIngressRoute::V3(a), TraefikIngressRoute::V3(b)) => sort_by(a, b),
        });
        traefik_middlewares.sort_by(|a, b| match (a, b) {
            (TraefikMiddleware::V2(a), TraefikMiddleware::V2(b)) => sort_by(a, b),
            (TraefikMiddleware::V2(_), TraefikMiddleware::V3(_)) => std::cmp::Ordering::Less,
            (TraefikMiddleware::V3(_), TraefikMiddleware::V2(_)) => std::cmp::Ordering::Greater,
            (TraefikMiddleware::V3(a), TraefikMiddleware::V3(b)) => sort_by(a, b),
        });
        dynamic_objects.sort_by(|(a, _), (b, _)| sort_by(a, b));

        Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version,
            dynamic_objects,
        }
    }

    async fn fetch_bootstrapped_secrets<'a>(
        client: Client,
        app_name: &AppName,
        bootstrapping_containers: &'a [BootstrappingContainer],
    ) -> Result<HashMap<&'a BootstrappingContainer, Vec<Secret>>> {
        let mut secrets = HashMap::new();

        let api = Api::<Secret>::namespaced(client, &app_name.to_rfc1123_namespace_id());

        for bc in bootstrapping_containers {
            let marker = BootstrappedSecretMarker(bc);
            let lp = ListParams::default().labels(&format!("{BOOTSTRAPPED_SECRET}={marker}"));

            let existing_secrets = api.list(&lp).await?;
            secrets.insert(bc, existing_secrets.into_iter().collect::<Vec<_>>());
        }

        Ok(secrets)
    }

    async fn start_bootstrapping_pods<'a>(
        app_name: &AppName,
        client: Client,
        bootstrapping_containers: &'a [BootstrappingContainer],
        image_pull_secret: Option<Secret>,
    ) -> Result<(String, Vec<BootstrappingLogStream<'a>>)> {
        let image_pull_secrets = match image_pull_secret {
            Some(image_pull_secret) => {
                let image_pull_secrets = vec![LocalObjectReference {
                    name: image_pull_secret.metadata.name.clone().unwrap_or_default(),
                }];
                create_or_patch(client.clone(), app_name, image_pull_secret).await?;
                Some(image_pull_secrets)
            }
            None => None,
        };

        let existing_secrets =
            Self::fetch_bootstrapped_secrets(client.clone(), app_name, bootstrapping_containers)
                .await?;

        if log::log_enabled!(log::Level::Debug) {
            log::debug!(
                "Bootstrapping {app_name} with {}",
                bootstrapping_containers
                    .iter()
                    .map(|bc| bc.image.to_string())
                    .reduce(|acc, s| format!("{acc}.{s}"))
                    .unwrap_or_default()
            );
        }

        let containers = bootstrapping_containers
            .iter()
            .enumerate()
            .map(|(i, bc)| {
                Ok(Container {
                    name: format!("bootstrap-{i}"),
                    image: Some(bc.image.to_string()),
                    image_pull_policy: Some(bc.image_pull_policy.to_string()),
                    args: Some(bc.args.clone()),
                    volume_mounts: existing_secrets.get(bc).map(|existing_secrets| {
                        existing_secrets
                            .iter()
                            .map(|secret| {
                                let name = secret.metadata.name.as_deref().unwrap_or_default();
                                VolumeMount {
                                    name: name.to_string(),
                                    mount_path: format!("/run/secrets/{name}/",),
                                    read_only: Some(true),
                                    ..Default::default()
                                }
                            })
                            .collect::<Vec<_>>()
                    }),
                    ..Default::default()
                })
            })
            .collect::<Result<Vec<_>, RenderError>>()?;

        let pod_name = format!(
            "{}-bootstrap-{}",
            app_name.to_rfc1123_namespace_id(),
            // TODO pass task id
            uuid::Uuid::new_v4()
        );

        let pod = Pod {
            metadata: ObjectMeta {
                name: Some(pod_name.clone()),
                labels: Some(BTreeMap::from([(
                    APP_NAME_LABEL.to_string(),
                    app_name.to_string(),
                )])),
                ..Default::default()
            },
            spec: Some(PodSpec {
                containers,
                image_pull_secrets,
                restart_policy: Some(String::from("Never")),
                volumes: if existing_secrets.is_empty() {
                    None
                } else {
                    Some(
                        existing_secrets
                            .values()
                            .flat_map(|secrets| secrets.iter())
                            .map(|secret| {
                                let name = secret
                                    .metadata
                                    .name
                                    .as_deref()
                                    .unwrap_or_default()
                                    .to_string();
                                Volume {
                                    name: name.clone(),
                                    secret: Some(SecretVolumeSource {
                                        secret_name: Some(name),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                }
                            })
                            .collect::<Vec<_>>(),
                    )
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        create_or_patch(client.clone(), app_name, pod).await?;

        let api: Api<Pod> = Api::namespaced(client, &app_name.to_rfc1123_namespace_id());

        // Wait for a bookmark event to be sure that the log is ready to be consumed
        let wp = WatchParams::default()
            .fields(&format!("metadata.name={pod_name}"))
            .timeout(10);
        let mut stream = api.watch(&wp, "0").await?.boxed();
        while let Some(status) = stream.try_next().await? {
            if log::log_enabled!(log::Level::Trace) {
                trace!(
                    "Saw watch event for bootstrapping pod {pod_name} in {app_name}: {status:?}"
                );
            }

            if let WatchEvent::Bookmark(_bookmark) = status {
                debug!("Boot strapping pod {pod_name} for {app_name} ready.");
                break;
            }
        }

        Self::wait_for_running_pod(app_name, &pod_name, &api)
            .await
            .inspect_err(|err| {
                log::error!("Cannot bootstrap {app_name}: {err}");
            })?;

        let mut log_streams = Vec::with_capacity(bootstrapping_containers.len());

        for (i, bc) in bootstrapping_containers.iter().enumerate() {
            log_streams.push(BootstrappingLogStream {
                bootstrapping_container: bc,
                log_stream: Box::new(
                    api.log_stream(
                        &pod_name,
                        &LogParams {
                            container: Some(format!("bootstrap-{i}")),
                            follow: true,
                            ..Default::default()
                        },
                    )
                    .await?,
                ),
            });
        }

        Ok((pod_name, log_streams))
    }

    async fn wait_for_running_pod(
        app_name: &AppName,
        pod_name: &str,
        api: &Api<Pod>,
    ) -> Result<()> {
        let interval = std::time::Duration::from_secs(2);
        let mut interval_timer = tokio::time::interval(interval);
        let start_time = tokio::time::Instant::now();
        const WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

        loop {
            tokio::select! {
                _ = interval_timer.tick() => {
                    let pod = api.get_status(pod_name).await?;

                    if let Some(phase) = pod.status.as_ref().and_then(|status| status.phase.as_deref()) {
                        match phase {
                            "Running" | "Succeeded" => {
                                return Ok(());
                            }
                            "Failed" | "Unknown" => {
                                return Err(KubernetesInfrastructureError::BootstrapContainerFailed {
                                    pod_name: pod_name.to_string(),
                                    app_name: app_name.clone(),
                                }
                                .into());
                            }
                            phase => {
                                if log::log_enabled!(log::Level::Trace) {
                                    trace!("Boot strapping pod {pod_name} for {app_name} still not in running phase. Currently in {phase}.");
                                }
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(start_time + WAIT_TIMEOUT) => {
                    log::debug!("Timeout for bootstrapping the application {app_name} reached, stopping querying the pod status");
                    return Err(KubernetesInfrastructureError::BootstrapContainerFailed {
                        pod_name: pod_name.to_string(),
                        app_name: app_name.clone(),
                    }
                    .into());
                }
            }
        }
    }

    pub(super) async fn bootstrap(
        client: Client,
        app_name: &AppName,
        bootstrapping_container: &[BootstrappingContainer],
        image_pull_secret: Option<Secret>,
        traefik_version: TraefikVersion,
    ) -> Result<Self> {
        if bootstrapping_container.is_empty() {
            return Ok(Self {
                roles: Default::default(),
                role_bindings: Default::default(),
                stateful_sets: Default::default(),
                config_maps: Default::default(),
                secrets: Default::default(),
                pvcs: Default::default(),
                services: Default::default(),
                pods: Default::default(),
                deployments: Default::default(),
                jobs: Default::default(),
                cron_jobs: Default::default(),
                service_accounts: Default::default(),
                policies: Default::default(),
                traefik_ingresses: Default::default(),
                traefik_middlewares: Default::default(),
                traefik_version,
                dynamic_objects: Default::default(),
            });
        }

        let ((bootstrapping_pod_name, log_streams), writable_api_resources) = futures::try_join!(
            async {
                Self::start_bootstrapping_pods(
                    app_name,
                    client.clone(),
                    bootstrapping_container,
                    image_pull_secret,
                )
                .await
            },
            async { Self::fetch_writable_api_resources(app_name, client.clone()).await }
        )?;

        let result = Self::parse_from_log_streams(
            app_name,
            writable_api_resources,
            log_streams,
            traefik_version,
        )
        .await;

        let pod_api: Api<Pod> = Api::namespaced(client, &app_name.to_rfc1123_namespace_id());
        pod_api
            .delete(&bootstrapping_pod_name, &Default::default())
            .await?;

        result
    }

    /// Checks if the given [`ApiResource`] is a resource that should be ignored as a
    /// [`DynamicType`] when [fetched](`Self::fetch`) or [parsed](`Self::parse_from_log_streams`)
    /// dynamically.
    fn ignore_as_writable_api_resource(api_resource: &ApiResource) -> bool {
        macro_rules! GVK {
            ($type:path) => {
                (
                    <$type as k8s_openapi::Resource>::GROUP,
                    <$type as k8s_openapi::Resource>::VERSION,
                    <$type as k8s_openapi::Resource>::KIND,
                )
            };
        }
        matches!(
            (
                api_resource.group.as_str(),
                api_resource.version.as_str(),
                api_resource.kind.as_str(),
            ),
            GVK!(k8s_openapi::api::core::v1::Event)
                | GVK!(k8s_openapi::api::events::v1::Event)
                | GVK!(k8s_openapi::api::core::v1::Endpoints)
                | GVK!(k8s_openapi::api::discovery::v1::EndpointSlice)
                | GVK!(k8s_openapi::api::core::v1::Namespace)
                | GVK!(k8s_openapi::api::apps::v1::ReplicaSet)
        )
    }

    pub(super) async fn fetch_writable_api_resources(
        app_name: &AppName,
        client: Client,
    ) -> Result<HashSet<ApiResource>> {
        macro_rules! is_allowed {
            ($api_resource:expr, $app_name:expr, $verb:expr) => {
                async {
                    use k8s_openapi::api::authorization::v1::*;
                    log::debug!(
                        "Inspecting if {} is granted for {}/{} in {}",
                        $verb,
                        $api_resource.api_version,
                        $api_resource.kind,
                        $app_name.to_rfc1123_namespace_id()
                    );

                    let ssrr_api = Api::<SelfSubjectAccessReview>::all(client.clone());
                    match ssrr_api
                        .create(
                            &Default::default(),
                            &SelfSubjectAccessReview {
                                spec: SelfSubjectAccessReviewSpec {
                                    resource_attributes: Some(ResourceAttributes {
                                        group: Some($api_resource.group.clone()),
                                        namespace: Some($app_name.to_rfc1123_namespace_id()),
                                        verb: Some($verb.to_string()),
                                        version: Some($api_resource.version.clone()),
                                        resource: Some($api_resource.plural.clone()),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                        )
                        .await
                    {
                        Ok(ssrr) => Ok::<bool, kube::error::Error>(
                            ssrr.status.map(|status| status.allowed).unwrap_or(false),
                        ),
                        Err(kube::error::Error::Api(s)) if s.is_forbidden() => {
                            log::warn!(
                                "Cannot inspect if {} is granted for {}/{}: {s} (missing selfsubjectaccessreviews create permission?)",
                                $verb,
                                $api_resource.api_version,
                                $api_resource.kind
                            );
                            Ok(false)
                        }
                        Err(err) => Err(err.into()),
                    }
                }
            };
        }

        let mut writable_api_resources = HashSet::new();

        let discovery = match kube::Discovery::new(client.clone()).run_aggregated().await {
            Ok(discovery) => discovery,
            Err(kube::error::Error::Api(s)) if s.is_forbidden() => {
                log::warn!(
                    "Cannot discover the Custom Resource Definitions that PREvant is allowed to write ({s}). Make sure that PREvant's service account is allowed to read customresourcedefinitions.apiextensions.k8s.io. Meanwhile PREvant assumes that is able to create, delete, patch the other resources"
                );
                return Ok(HashSet::new());
            }
            Err(err) => {
                return Err(err.into());
            }
        };

        for group in discovery.groups() {
            for (ar, caps) in group
                .recommended_resources()
                .into_iter()
                .filter(|(ar, _)| !Self::ignore_as_writable_api_resource(ar))
                .filter(|(ar, _)| !K8sElement::is_well_known(ar))
                .filter(|(_, caps)| caps.scope == kube::discovery::Scope::Namespaced)
            {
                if !caps.supports_operation(discovery::verbs::CREATE)
                    || !caps.supports_operation(discovery::verbs::PATCH)
                    || !caps.supports_operation(discovery::verbs::DELETE)
                    || !caps.supports_operation(discovery::verbs::LIST)
                    || !caps.supports_operation(discovery::verbs::GET)
                    || !caps.supports_operation(discovery::verbs::UPDATE)
                {
                    if log::log_enabled!(log::Level::Trace) {
                        log::trace!(
                            "Cannot deal with {}/{} : {} because the service account is not capable of creating, querying or deleting the object. Allowed operations: {}",
                            group.name(),
                            ar.version,
                            ar.kind,
                            caps.operations
                                .iter()
                                .fold(String::new(), |a, b| a + ", " + b),
                        );
                    }
                    continue;
                }

                let (
                    create_allowed,
                    patch_allowed,
                    delete_allowed,
                    list_allowed,
                    get_allowed,
                    update_allowed,
                ) = futures::try_join!(
                    is_allowed!(ar, app_name, discovery::verbs::CREATE),
                    is_allowed!(ar, app_name, discovery::verbs::PATCH),
                    is_allowed!(ar, app_name, discovery::verbs::DELETE),
                    is_allowed!(ar, app_name, discovery::verbs::LIST),
                    is_allowed!(ar, app_name, discovery::verbs::GET),
                    is_allowed!(ar, app_name, discovery::verbs::UPDATE),
                )?;

                if create_allowed
                    && patch_allowed
                    && delete_allowed
                    && list_allowed
                    && get_allowed
                    && update_allowed
                {
                    writable_api_resources.insert(ar);
                }
            }
        }

        Ok(writable_api_resources)
    }

    pub(super) async fn parse_from_log_streams<'a, L>(
        app_name: &AppName,
        writable_api_resources: HashSet<ApiResource>,
        log_streams: L,
        traefik_version: TraefikVersion,
    ) -> Result<Self>
    where
        L: IntoIterator<Item = BootstrappingLogStream<'a>>,
    {
        let mut elements = Vec::new();
        let mut services = Vec::new();
        let mut ingresses = Vec::new();

        for log_stream in log_streams.into_iter() {
            let BootstrappingLogStream {
                bootstrapping_container,
                mut log_stream,
            } = log_stream;

            let mut stdout = String::new();
            log_stream.read_to_string(&mut stdout).await?;

            if log::log_enabled!(log::Level::Trace) {
                trace!(
                    "Received YAML from bootstrapping container in {app_name}: {}…",
                    stdout.lines().next().unwrap_or(&stdout)
                );
            }

            for doc in noyalib::parallel::split(&stdout) {
                let mut element = match noyalib::from_str_with_config::<K8sElement>(
                    doc,
                    &noyalib::ParserConfig::new().plain_scalar_strings(true),
                ) {
                    Ok(element) => {
                        if log::log_enabled!(log::Level::Trace) {
                            let name = element.metadata().name.as_deref().unwrap_or_default();
                            trace!(
                                "Parsed {name} for {app_name} as a bootstrap application element.",
                            );
                        }
                        element
                    }
                    Err(err) => {
                        let rendered_error = err.render_with_options(doc, &Default::default());
                        warn!(
                            "The output of a bootstrap container for {app_name} could not be parsed: {rendered_error}"
                        );
                        continue;
                    }
                };

                element = element.with_prevant_metadata(app_name);

                match element {
                    K8sElement::Secret(mut secret) => {
                        let marker = BootstrappedSecretMarker(bootstrapping_container);
                        secret
                            .labels_mut()
                            .insert(BOOTSTRAPPED_SECRET.to_string(), format!("{marker}"));

                        elements.push(K8sElement::Secret(secret));
                    }
                    K8sElement::Service(service) => services.push(service),
                    K8sElement::Ingress(ingress) => ingresses.push(ingress),
                    K8sElement::Other((dynamic_object, api_resource))
                        if writable_api_resources.contains(&api_resource) =>
                    {
                        elements.push(K8sElement::Other((dynamic_object, api_resource)));
                    }
                    K8sElement::Other((dynamic_object, api_resource)) => {
                        log::warn!(
                            "Cannot create {} because {}/{}:{} is not writable: {}",
                            dynamic_object.meta().name.as_deref().unwrap_or_default(),
                            api_resource.group,
                            api_resource.version,
                            api_resource.kind,
                            noyalib::to_string(&dynamic_object).unwrap_or_default()
                        );
                    }
                    element => {
                        elements.push(element);
                    }
                }
            }
        }

        for ingress in ingresses {
            let (route, middlewares) = match convert_k8s_ingress_to_traefik_ingress(
                ingress,
                &services,
                traefik_version,
            ) {
                Ok((route, middlewares)) => (route, middlewares),
                Err(err) => {
                    warn!(
                        "Cannot convert K8s ingress to Traefik ingress and middlewares for {app_name}: {err} ({})",
                        serde_json::to_string(err.ingress()).unwrap()
                    );
                    continue;
                }
            };

            elements.push(K8sElement::TraefikIngressRoute(route));
            elements.extend(middlewares.into_iter().map(K8sElement::TraefikMiddleware));
        }

        Ok(Self::from_iter(
            elements
                .into_iter()
                .chain(services.into_iter().map(K8sElement::Service)),
            traefik_version,
        )?)
    }

    pub fn update_with_merge_context(
        mut self,
        context: MergeBootstrappedElementsContext<'_>,
    ) -> Result<Self> {
        let routes = convert_k8s_traefik_crds_to_domain_traefik_routes(
            std::mem::take(&mut self.traefik_ingresses),
            std::mem::take(&mut self.traefik_middlewares),
        )?;

        for (original_name, route, services) in routes.into_iter() {
            let mut traefik_ingress = context.base_route.clone();
            traefik_ingress.merge_with(route).unwrap();

            let mut traefik_k8s_ingress = if let Some(service_config_context) =
                &context.service_config_context
            {
                let blueprint_service = service_config_context.blueprint_config_after;

                ingress_route_payload(
                    context.app_name,
                    blueprint_service,
                    &traefik_ingress,
                    &service_config_context.service_type,
                    None,
                    self.traefik_version,
                )
            } else {
                ingress_route_payload_base(context.app_name, &traefik_ingress, self.traefik_version)
            };

            traefik_k8s_ingress.metadata_mut().name = Some(original_name);
            traefik_k8s_ingress.rule_spec_mut().unwrap()[0].services = services;

            self.traefik_ingresses.push(traefik_k8s_ingress);

            self.traefik_middlewares.extend(middleware_payload(
                context.app_name,
                &traefik_ingress,
                self.traefik_version,
            ));
        }

        Ok(self)
    }

    pub(super) fn merge(
        &mut self,
        secret: Option<Secret>,
        service: Service,
        deployment: Deployment,
        ingress: TraefikIngressRoute,
        middlewares: Vec<TraefikMiddleware>,
    ) {
        let mut deployment = deployment;

        let service_name = deployment
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(SERVICE_NAME_LABEL))
            .expect("There must be label providing the service name");

        let stateful_sets = self
            .stateful_sets
            .iter_mut()
            .filter(|set| Some(service_name) == set.metadata().name.as_ref())
            .filter_map(|set| {
                let spec = set.spec.as_mut()?;
                Some((
                    &mut set.metadata,
                    spec.template.metadata.as_mut(),
                    spec.template.spec.as_mut()?,
                ))
            });
        let deployments = self
            .deployments
            .iter_mut()
            .filter(|set| Some(service_name) == set.metadata().name.as_ref())
            .filter_map(|deployment| {
                let spec = deployment.spec.as_mut()?;
                Some((
                    &mut deployment.metadata,
                    spec.template.metadata.as_mut(),
                    spec.template.spec.as_mut()?,
                ))
            });
        let pods = self
            .pods
            .iter_mut()
            .filter(|pod| Some(service_name) == pod.metadata().name.as_ref())
            .filter_map(|pod| Some((&mut pod.metadata, None, pod.spec.as_mut()?)));

        match stateful_sets.chain(deployments).chain(pods).next() {
            Some((metadata, pod_meta, pod_spec)) => {
                // Clean everything that might interfere with the original definitions of
                // bootstrapped companion before calling merge_from down below.
                deployment.metadata.name = None;

                metadata.merge_from(deployment.metadata);

                let mut deployment_spec = deployment
                    .spec
                    .expect("There should be a deployment spec created for the deployable service");

                deployment_spec.selector = LabelSelector::default();

                let template_to_be_merged = deployment_spec.template;

                if let Some(pod_meta) = pod_meta {
                    pod_meta.merge_from(
                        template_to_be_merged.metadata.expect(
                            "There should be a pod meta created for the deployable service",
                        ),
                    );
                }

                let mut pod_spec_to_be_merged = template_to_be_merged
                    .spec
                    .expect("There should be a pod spec created for the deployable service");
                pod_spec_to_be_merged.containers[0].name = pod_spec.containers[0].name.clone();
                pod_spec_to_be_merged.containers[0].ports = None;

                pod_spec.merge_from(pod_spec_to_be_merged);

                if let Some(secret) = secret {
                    self.secrets.push(secret);
                }
                // Ingress, Service, and Middlewares will be ignored because at this point it can
                // be assumed that these configurations are covered by the Kubernetes objects that
                // were used for bootstrapping the application.
            }
            None => {
                self.secrets.extend(secret);
                self.services.push(service);
                self.deployments.push(deployment);
                self.traefik_ingresses.push(ingress);
                self.traefik_middlewares.extend(middlewares);
            }
        }
    }

    fn images_of_pod_spec(spec: &PodSpec) -> HashSet<Image> {
        let mut images = HashSet::new();

        if let Some(init_containers) = &spec.init_containers {
            for init_container in init_containers {
                if let Some(image) = init_container
                    .image
                    .as_ref()
                    .and_then(|image| Image::from_str(image).ok())
                {
                    images.insert(image);
                }
            }
        }

        for container in &spec.containers {
            if let Some(image) = container
                .image
                .as_ref()
                .and_then(|image| Image::from_str(image).ok())
            {
                images.insert(image);
            }
        }

        images
    }

    pub(super) fn images(&self) -> HashSet<Image> {
        let mut images = HashSet::new();

        for deployment in &self.deployments {
            let Some(spec) = &deployment.spec else {
                continue;
            };
            let Some(spec) = &spec.template.spec else {
                continue;
            };

            images.extend(Self::images_of_pod_spec(spec));
        }
        for job in &self.jobs {
            let Some(spec) = &job.spec else {
                continue;
            };
            let Some(spec) = &spec.template.spec else {
                continue;
            };

            images.extend(Self::images_of_pod_spec(spec));
        }
        for stateful_set in &self.stateful_sets {
            let Some(spec) = &stateful_set.spec else {
                continue;
            };
            let Some(spec) = &spec.template.spec else {
                continue;
            };

            images.extend(Self::images_of_pod_spec(spec));
        }
        for pod in &self.pods {
            let Some(spec) = &pod.spec else {
                continue;
            };

            images.extend(Self::images_of_pod_spec(spec));
        }

        images
    }

    pub(super) fn apply_image_pull_secret(&mut self, image_pull_secret: Secret) {
        let pull_secret_reference = LocalObjectReference {
            name: image_pull_secret.metadata.name.clone().unwrap_or_default(),
        };
        self.secrets.push(image_pull_secret);

        for deployment in self.deployments.iter_mut() {
            let Some(spec) = &mut deployment.spec else {
                continue;
            };
            let Some(spec) = &mut spec.template.spec else {
                continue;
            };

            spec.image_pull_secrets = Some(vec![pull_secret_reference.clone()]);
        }
        for job in self.jobs.iter_mut() {
            let Some(spec) = &mut job.spec else {
                continue;
            };
            let Some(spec) = &mut spec.template.spec else {
                continue;
            };

            spec.image_pull_secrets = Some(vec![pull_secret_reference.clone()]);
        }
        for stateful_set in self.stateful_sets.iter_mut() {
            let Some(spec) = &mut stateful_set.spec else {
                continue;
            };
            let Some(spec) = &mut spec.template.spec else {
                continue;
            };

            spec.image_pull_secrets = Some(vec![pull_secret_reference.clone()]);
        }
        for pod in self.pods.iter_mut() {
            let Some(spec) = &mut pod.spec else {
                continue;
            };

            spec.image_pull_secrets = Some(vec![pull_secret_reference.clone()]);
        }
    }

    pub(super) async fn fetch(
        client: Client,
        app_name: &AppName,
        traefik_version: TraefikVersion,
    ) -> Result<Self> {
        let mut roles = Vec::new();
        let mut role_bindings = Vec::new();
        let mut stateful_sets = Vec::new();
        let mut config_maps = Vec::new();
        let mut secrets = Vec::new();
        let mut pvcs = Vec::new();
        let mut services = Vec::new();
        let mut pods = Vec::new();
        let mut deployments = Vec::new();
        let mut jobs = Vec::new();
        let mut cron_jobs = Vec::new();
        let mut service_accounts = Vec::new();
        let mut traefik_ingresses = Vec::new();
        let mut traefik_middlewares = Vec::new();
        let mut policies = Vec::new();
        let mut dynamic_objects = Vec::new();

        let namespace = app_name.to_rfc1123_namespace_id();

        let api = Api::<Role>::namespaced(client, &namespace);
        roles.extend(api.list(&Default::default()).await?.items);

        let api = Api::<RoleBinding>::namespaced(api.into_client(), &namespace);
        role_bindings.extend(api.list(&Default::default()).await?.items);

        let api = Api::<StatefulSet>::namespaced(api.into_client(), &namespace);
        stateful_sets.extend(api.list(&Default::default()).await?.items);

        let api = Api::<ConfigMap>::namespaced(api.into_client(), &namespace);
        config_maps.extend(api.list(&Default::default()).await?.items);

        let api = Api::<Secret>::namespaced(api.into_client(), &namespace);
        secrets.extend(api.list(&Default::default()).await?.items);

        let api = Api::<PersistentVolumeClaim>::namespaced(api.into_client(), &namespace);
        pvcs.extend(api.list(&Default::default()).await?.items);

        let api = Api::<Service>::namespaced(api.into_client(), &namespace);
        services.extend(api.list(&Default::default()).await?.items);

        let api = Api::<Deployment>::namespaced(api.into_client(), &namespace);
        deployments.extend(api.list(&Default::default()).await?.items);

        let api = Api::<Pod>::namespaced(api.into_client(), &namespace);
        pods.extend(api.list(&Default::default()).await?.items);

        let api = Api::<Job>::namespaced(api.into_client(), &namespace);
        jobs.extend(api.list(&Default::default()).await?.items);

        let api = Api::<CronJob>::namespaced(api.into_client(), &namespace);
        cron_jobs.extend(api.list(&Default::default()).await?.items);

        let api = Api::<ServiceAccount>::namespaced(api.into_client(), &namespace);
        service_accounts.extend(api.list(&Default::default()).await?.items);

        let client = match &traefik_version {
            TraefikVersion::V1 => unreachable!("Traefik V1 was never supported"),
            TraefikVersion::V2 => {
                let api = Api::<super::traefik_crds::v2::IngressRoute>::namespaced(
                    api.into_client(),
                    &namespace,
                );
                traefik_ingresses.extend(
                    api.list(&Default::default())
                        .await?
                        .items
                        .into_iter()
                        .map(TraefikIngressRoute::V2),
                );
                api.into_client()
            }
            TraefikVersion::V3 => {
                let api = Api::<super::traefik_crds::v3::IngressRoute>::namespaced(
                    api.into_client(),
                    &namespace,
                );
                traefik_ingresses.extend(
                    api.list(&Default::default())
                        .await?
                        .items
                        .into_iter()
                        .map(TraefikIngressRoute::V3),
                );
                api.into_client()
            }
        };

        let client = match traefik_version {
            TraefikVersion::V1 => unreachable!("Traefik V1 was never supported"),
            TraefikVersion::V2 => {
                let api =
                    Api::<super::traefik_crds::v2::Middleware>::namespaced(client, &namespace);
                traefik_middlewares.extend(
                    api.list(&Default::default())
                        .await?
                        .items
                        .into_iter()
                        .map(TraefikMiddleware::V2),
                );
                api.into_client()
            }
            TraefikVersion::V3 => {
                let api =
                    Api::<super::traefik_crds::v3::Middleware>::namespaced(client, &namespace);
                traefik_middlewares.extend(
                    api.list(&Default::default())
                        .await?
                        .items
                        .into_iter()
                        .map(TraefikMiddleware::V3),
                );
                api.into_client()
            }
        };

        let api = Api::<NetworkPolicy>::namespaced(client, &namespace);
        policies.extend(api.list(&Default::default()).await?.items);

        let client = api.into_client();
        let writable_api_resources =
            Self::fetch_writable_api_resources(app_name, client.clone()).await?;
        let mut client = Some(client);
        for api_resource in writable_api_resources {
            let api = Api::<kube::api::DynamicObject>::namespaced_with(
                client.take().unwrap(),
                &namespace,
                &api_resource,
            );
            let items = api.list(&Default::default()).await?;
            dynamic_objects.extend(
                items
                    .items
                    .into_iter()
                    .map(|item| (item, api_resource.clone())),
            );
            client = Some(api.into_client());
        }

        Ok(Self::sorted(Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version,
            dynamic_objects,
        }))
    }

    pub fn is_empty(&self) -> bool {
        self.roles.is_empty()
            && self.role_bindings.is_empty()
            && self.stateful_sets.is_empty()
            && self.config_maps.is_empty()
            && self.secrets.is_empty()
            && self.pvcs.is_empty()
            && self.services.is_empty()
            && self.pods.is_empty()
            && self.deployments.is_empty()
            && self.jobs.is_empty()
            && self.service_accounts.is_empty()
            && self.policies.is_empty()
            && self.traefik_ingresses.is_empty()
            && self.traefik_middlewares.is_empty()
    }

    pub(super) async fn deploy(
        self,
        client: Client,
        app_name: &AppName,
    ) -> Result<Vec<Deployment>> {
        let Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version: _,
            dynamic_objects,
        } = self;

        let mut deployed_deployments = Vec::with_capacity(deployments.len());

        for role in roles {
            create_or_patch(client.clone(), app_name, role).await?;
        }
        for role_binding in role_bindings {
            create_or_patch(client.clone(), app_name, role_binding).await?;
        }
        for config_map in config_maps {
            create_or_patch(client.clone(), app_name, config_map).await?;
        }
        for secret in secrets {
            create_or_patch(client.clone(), app_name, secret).await?;
        }
        for pvc in pvcs {
            create_or_patch(client.clone(), app_name, pvc).await?;
        }
        for service in services {
            create_or_patch(client.clone(), app_name, service).await?;
        }
        for service_account in service_accounts {
            create_or_patch(client.clone(), app_name, service_account).await?;
        }
        for policy in policies {
            create_or_patch(client.clone(), app_name, policy).await?;
        }
        for deployment in deployments {
            let deployment = create_or_patch(client.clone(), app_name, deployment).await?;
            deployed_deployments.push(deployment);
        }
        for job in jobs {
            create_or_patch(client.clone(), app_name, job).await?;
        }
        for cron_job in cron_jobs {
            create_or_patch(client.clone(), app_name, cron_job).await?;
        }
        for stateful_set in stateful_sets {
            create_or_patch(client.clone(), app_name, stateful_set).await?;
        }
        for ingress in traefik_ingresses {
            match ingress {
                TraefikIngressRoute::V2(ingress) => {
                    create_or_patch(client.clone(), app_name, ingress).await?;
                }
                TraefikIngressRoute::V3(ingress) => {
                    create_or_patch(client.clone(), app_name, ingress).await?;
                }
            }
        }
        for middleware in traefik_middlewares {
            match middleware {
                TraefikMiddleware::V2(middleware) => {
                    create_or_patch(client.clone(), app_name, middleware).await?;
                }
                TraefikMiddleware::V3(middleware) => {
                    create_or_patch(client.clone(), app_name, middleware).await?;
                }
            }
        }
        for pod in pods {
            create_or_patch(client.clone(), app_name, pod).await?;
        }
        for (dynamic_object, api_resources) in dynamic_objects {
            create_or_patch_dynamic_object(client.clone(), app_name, dynamic_object, api_resources)
                .await?;
        }

        Ok(deployed_deployments)
    }

    pub(super) async fn delete(self, client: Client, app_name: &AppName) -> Result<()> {
        let Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version: _,
            dynamic_objects,
        } = self;

        let namespace = app_name.to_rfc1123_namespace_id();

        let api = Api::<Role>::namespaced(client, &namespace);
        for role in roles {
            api.delete(
                role.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<RoleBinding>::namespaced(api.into_client(), &namespace);
        for role_binding in role_bindings {
            api.delete(
                role_binding.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<ConfigMap>::namespaced(api.into_client(), &namespace);
        for config_map in config_maps {
            api.delete(
                config_map.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<Secret>::namespaced(api.into_client(), &namespace);
        for secret in secrets {
            api.delete(
                secret.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<PersistentVolumeClaim>::namespaced(api.into_client(), &namespace);
        for pvc in pvcs {
            api.delete(
                pvc.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<Service>::namespaced(api.into_client(), &namespace);
        for service in services {
            api.delete(
                service.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<ServiceAccount>::namespaced(api.into_client(), &namespace);
        for service_account in service_accounts {
            api.delete(
                service_account
                    .metadata()
                    .name
                    .as_deref()
                    .unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<NetworkPolicy>::namespaced(api.into_client(), &namespace);
        for policy in policies {
            api.delete(
                policy.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<Deployment>::namespaced(api.into_client(), &namespace);
        for deployment in deployments {
            api.delete(
                deployment.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<Job>::namespaced(api.into_client(), &namespace);
        for job in jobs {
            api.delete(
                job.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<CronJob>::namespaced(api.into_client(), &namespace);
        for cron_job in cron_jobs {
            api.delete(
                cron_job.metadata().name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let api = Api::<StatefulSet>::namespaced(api.into_client(), &namespace);
        for stateful_set in stateful_sets {
            api.delete(
                stateful_set.metadata.name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let mut client = Some(api.into_client());
        for ingress in traefik_ingresses {
            client = Some(match ingress {
                TraefikIngressRoute::V2(ingress) => {
                    let api = Api::<super::traefik_crds::v2::IngressRoute>::namespaced(
                        client.take().unwrap(),
                        &namespace,
                    );
                    api.delete(
                        ingress.metadata.name.as_deref().unwrap_or_default(),
                        &Default::default(),
                    )
                    .await?;
                    api.into_client()
                }
                TraefikIngressRoute::V3(ingress) => {
                    let api = Api::<super::traefik_crds::v3::IngressRoute>::namespaced(
                        client.take().unwrap(),
                        &namespace,
                    );
                    api.delete(
                        ingress.metadata.name.as_deref().unwrap_or_default(),
                        &Default::default(),
                    )
                    .await?;
                    api.into_client()
                }
            });
        }

        for middleware in traefik_middlewares {
            client = Some(match middleware {
                TraefikMiddleware::V2(middleware) => {
                    let api = Api::<super::traefik_crds::v2::Middleware>::namespaced(
                        client.take().unwrap(),
                        &namespace,
                    );
                    api.delete(
                        middleware.metadata.name.as_deref().unwrap_or_default(),
                        &Default::default(),
                    )
                    .await?;
                    api.into_client()
                }
                TraefikMiddleware::V3(middleware) => {
                    let api = Api::<super::traefik_crds::v3::Middleware>::namespaced(
                        client.take().unwrap(),
                        &namespace,
                    );
                    api.delete(
                        middleware.metadata.name.as_deref().unwrap_or_default(),
                        &Default::default(),
                    )
                    .await?;
                    api.into_client()
                }
            });
        }

        let api = Api::<Pod>::namespaced(client.take().unwrap(), &namespace);
        for pod in pods {
            api.delete(
                pod.metadata.name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        let client = api.into_client();
        for (dynamic_object, api_resource) in dynamic_objects {
            let api = Api::<kube::api::DynamicObject>::namespaced_with(
                client.clone(),
                &namespace,
                &api_resource,
            );
            api.delete(
                dynamic_object.metadata.name.as_deref().unwrap_or_default(),
                &Default::default(),
            )
            .await?;
        }

        Ok(())
    }

    pub(super) fn without_managed_data(self) -> Self {
        let K8sDeploymentUnit {
            mut roles,
            mut role_bindings,
            mut stateful_sets,
            mut config_maps,
            mut secrets,
            mut pvcs,
            mut services,
            mut pods,
            mut deployments,
            mut jobs,
            mut cron_jobs,
            mut service_accounts,
            mut policies,
            mut traefik_ingresses,
            mut traefik_middlewares,
            traefik_version,
            mut dynamic_objects,
        } = self;

        // Keep only the pods that aren't created by a deployment
        pods.retain(|pod| {
            deployments.iter().any(|deployment| {
                let Some(spec) = deployment.spec.as_ref() else {
                    return false;
                };

                matches(&spec.selector, pod)
            })
        });

        empty_read_only_fields!(roles.iter_mut());
        empty_read_only_fields!(role_bindings.iter_mut());

        empty_read_only_fields!(stateful_sets.iter_mut(), status);

        empty_read_only_fields!(config_maps.iter_mut());
        empty_read_only_fields!(secrets.iter_mut());
        empty_read_only_fields!(pvcs.iter_mut());

        empty_read_only_fields!(services.iter_mut(),
            status (spec => cluster_ip, cluster_ips)
        );
        empty_read_only_fields!(pods.iter_mut(), status);
        empty_read_only_fields!(deployments.iter_mut(), status);

        empty_read_only_fields!(jobs.iter_mut());
        empty_read_only_fields!(cron_jobs.iter_mut());

        empty_read_only_fields!(service_accounts.iter_mut());
        empty_read_only_fields!(policies.iter_mut());

        empty_read_only_fields!(traefik_middlewares.iter_mut());
        empty_read_only_fields!(traefik_ingresses.iter_mut());

        for (d, _) in dynamic_objects.iter_mut() {
            empty_read_only_metadata_fields!(&mut d.metadata);
        }

        Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version,
            dynamic_objects,
        }
    }

    /// Test helper method to clear out date that is set randomly when self [`K8sDeploymentUnit`] in
    /// [`serde_json_assert::assert_json_include!`].
    #[cfg(test)]
    pub(super) fn without_date_annotations(mut self) -> Self {
        for metadata in self
            .deployments
            .iter_mut()
            .flat_map(|d| d.spec.as_mut())
            .map(|d| &mut d.template)
            .flat_map(|p| p.metadata.as_mut())
        {
            metadata.annotations = metadata.annotations.take().map(|mut annotations| {
                annotations.remove(&String::from("date"));
                annotations
            });
        }
        self
    }

    /// Clears out any Kubernetes object that shouldn't be put into the backup. For example,
    /// [persistent volumes](https://kubernetes.io/docs/concepts/storage/persistent-volumes/) are
    /// removed from `self` and then `self` can be deleted from the infrastructure with
    /// [`Self::delete`].
    pub(super) fn into_back_up_payload(self) -> Vec<K8sBackupElement> {
        let Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps: _,
            secrets: _,
            pvcs: _,
            services,
            pods,
            deployments,
            jobs: _,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version: _,
            dynamic_objects: _,
        } = self.without_managed_data();

        roles
            .into_iter()
            .map(K8sBackupElement::Role)
            .chain(role_bindings.into_iter().map(K8sBackupElement::RoleBinding))
            .chain(stateful_sets.into_iter().map(K8sBackupElement::StatefulSet))
            .chain(services.into_iter().map(K8sBackupElement::Service))
            .chain(pods.into_iter().map(K8sBackupElement::Pod))
            .chain(deployments.into_iter().map(K8sBackupElement::Deployment))
            .chain(cron_jobs.into_iter().map(K8sBackupElement::CronJob))
            .chain(
                service_accounts
                    .into_iter()
                    .map(K8sBackupElement::ServiceAccount),
            )
            .chain(policies.into_iter().map(K8sBackupElement::NetworkPolicy))
            .chain(
                traefik_middlewares
                    .into_iter()
                    .map(K8sBackupElement::TraefikMiddleware),
            )
            .chain(
                traefik_ingresses
                    .into_iter()
                    .map(K8sBackupElement::TraefikIngressRoute),
            )
            .collect()
    }
}

#[derive(thiserror::Error, Debug)]
pub enum K8sDeploymentUnitFromIterError {
    #[error("Expected Traefik CRD version {expected} for {name} bot got {actual}")]
    TraefikVersionMitmach {
        expected: TraefikVersion,
        actual: TraefikVersion,
        name: String,
    },
}

impl K8sDeploymentUnit {
    pub fn from_iter<T: IntoIterator<Item = K8sElement>>(
        iter: T,
        traefik_version: TraefikVersion,
    ) -> Result<Self, K8sDeploymentUnitFromIterError> {
        let mut roles = Vec::new();
        let mut role_bindings = Vec::new();
        let mut stateful_sets = Vec::new();
        let mut config_maps = Vec::new();
        let mut secrets = Vec::new();
        let mut pvcs = Vec::new();
        let mut services = Vec::new();
        let mut pods = Vec::new();
        let mut deployments = Vec::new();
        let mut jobs = Vec::new();
        let mut cron_jobs = Vec::new();
        let mut service_accounts = Vec::new();
        let mut ingresses = Vec::new();
        let mut policies = Vec::new();
        let mut traefik_ingresses = Vec::new();
        let mut traefik_middlewares = Vec::new();
        let mut dynamic_objects = Vec::new();

        for element in iter {
            match element {
                K8sElement::Role(role) => roles.push(role),
                K8sElement::RoleBinding(role_binding) => role_bindings.push(role_binding),
                K8sElement::StatefulSet(stateful_set) => stateful_sets.push(stateful_set),
                K8sElement::ConfigMap(config_map) => config_maps.push(config_map),
                K8sElement::Secret(secret) => secrets.push(secret),
                K8sElement::PVC(persistent_volume_claim) => pvcs.push(persistent_volume_claim),
                K8sElement::Service(service) => services.push(service),
                K8sElement::Pod(pod) => pods.push(pod),
                K8sElement::Deployment(deployment) => deployments.push(deployment),
                K8sElement::Job(job) => jobs.push(job),
                K8sElement::CronJob(cron_job) => cron_jobs.push(cron_job),
                K8sElement::ServiceAccount(service_account) => {
                    service_accounts.push(service_account)
                }
                K8sElement::Ingress(ingress) => ingresses.push(ingress),
                K8sElement::NetworkPolicy(network_policy) => policies.push(network_policy),
                K8sElement::TraefikIngressRoute(ingress_route) => {
                    if traefik_version != ingress_route.traefik_version() {
                        return Err(K8sDeploymentUnitFromIterError::TraefikVersionMitmach {
                            expected: traefik_version,
                            actual: ingress_route.traefik_version(),
                            name: ingress_route.metadata().name.clone().unwrap_or_default(),
                        });
                    }
                    traefik_ingresses.push(ingress_route)
                }
                K8sElement::TraefikMiddleware(middleware) => {
                    if traefik_version != middleware.traefik_version() {
                        return Err(K8sDeploymentUnitFromIterError::TraefikVersionMitmach {
                            expected: traefik_version,
                            actual: middleware.traefik_version(),
                            name: middleware.metadata().name.clone().unwrap_or_default(),
                        });
                    }
                    traefik_middlewares.push(middleware);
                }
                K8sElement::Other(dynamic_object) => dynamic_objects.push(dynamic_object),
            }
        }

        let traefik_version = match traefik_ingresses
            .iter()
            .map(|ingress| ingress.traefik_version())
            .chain(
                traefik_middlewares
                    .iter()
                    .map(|middleware| middleware.traefik_version()),
            )
            .next()
        {
            Some(version) => version,
            None => traefik_version,
        };

        Ok(Self::sorted(Self {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            traefik_ingresses,
            traefik_middlewares,
            traefik_version,
            dynamic_objects,
        }))
    }
}

fn matches<T>(selector: &LabelSelector, obj: &T) -> bool
where
    T: kube::Resource,
{
    match (&selector.match_labels, &selector.match_expressions) {
        (None, None) => false,
        (None, Some(_)) => unimplemented!(),
        (Some(ml), None) => obj
            .meta()
            .labels
            .as_ref()
            .map(|labels| matches_labels(ml, labels))
            .unwrap_or(false),
        (Some(_), Some(_)) => unimplemented!(),
    }
}

fn matches_labels(
    match_labels: &BTreeMap<String, String>,
    labels: &BTreeMap<String, String>,
) -> bool {
    labels.iter().all(|(k, v)| match_labels.get(k) == Some(v))
}

impl TryFrom<K8sDeploymentUnit> for BootstrappedCompanions<K8sElement> {
    type Error = anyhow::Error;

    fn try_from(value: K8sDeploymentUnit) -> std::result::Result<Self, Self::Error> {
        let K8sDeploymentUnit {
            roles,
            role_bindings,
            stateful_sets,
            config_maps,
            secrets,
            pvcs,
            mut services,
            pods,
            deployments,
            jobs,
            cron_jobs,
            service_accounts,
            policies,
            mut traefik_ingresses,
            mut traefik_middlewares,
            traefik_version: _,
            dynamic_objects,
        } = value;

        let mut service_by_deployement = HashMap::new();
        let mut ingress_by_deployement = HashMap::<String, Vec<TraefikIngressRoute>>::new();
        let mut middlewares_by_deployement = HashMap::<String, Vec<TraefikMiddleware>>::new();

        for deployment in deployments.iter() {
            let (services_of_deployment, remaining): (Vec<_>, Vec<_>) =
                services.into_iter().partition(|service| {
                    matches_labels(
                        // TODO: unwrap()
                        service.spec.as_ref().unwrap().selector.as_ref().unwrap(),
                        deployment
                            .spec
                            .as_ref()
                            .unwrap()
                            .template
                            .metadata
                            .as_ref()
                            .unwrap()
                            .labels
                            .as_ref()
                            .unwrap(),
                    )
                });

            service_by_deployement
                .entry(deployment.metadata.name.as_ref().unwrap().clone())
                .or_insert(services_of_deployment);

            services = remaining;
        }

        for (deployment, services) in service_by_deployement.iter() {
            for service in services {
                let (ingresses_of_service, remaining): (Vec<_>, Vec<_>) =
                    traefik_ingresses.into_iter().partition(|ingress| {
                        for route in ingress.rule_spec().iter().flat_map(|r| r.iter()) {
                            for s in route.services.iter() {
                                if Some(s.name.as_str()) == service.metadata.name.as_deref() {
                                    return true;
                                }
                            }
                        }
                        false
                    });

                ingress_by_deployement
                    .entry(deployment.clone())
                    .and_modify(|e| e.extend(ingresses_of_service.clone()))
                    .or_insert(ingresses_of_service);

                traefik_ingresses = remaining;
            }
        }

        for (deployment, ingresses) in ingress_by_deployement.iter() {
            for ingress in ingresses.iter() {
                let (middlewares_of_ingress, remaining): (Vec<_>, Vec<_>) =
                    traefik_middlewares.into_iter().partition(|middleware| {
                        for route in ingress.rule_spec().iter().flat_map(|r| r.iter()) {
                            for m in route.middlewares.as_ref().iter().flat_map(|m| m.iter()) {
                                if Some(m.name.as_str()) == middleware.metadata().name.as_deref() {
                                    return true;
                                }
                            }
                        }
                        false
                    });

                middlewares_by_deployement
                    .entry(deployment.clone())
                    .and_modify(|e| e.extend(middlewares_of_ingress.clone()))
                    .or_insert(middlewares_of_ingress);

                traefik_middlewares = remaining;
            }
        }

        Ok(Self {
            bootstrapped_companions: deployments
                .into_iter()
                .map(|deployment| {
                    let service_name = deployment.metadata.name.clone().unwrap_or_default();
                    let blueprint_service = kubernetes_deployement_to_service_config(&deployment)?;
                    let mut elements = vec![K8sElement::from(deployment)];

                    elements.extend(
                        service_by_deployement
                            .remove(&service_name)
                            .into_iter()
                            .flat_map(|i| i.into_iter())
                            .map(K8sElement::from),
                    );
                    elements.extend(
                        ingress_by_deployement
                            .remove(&service_name)
                            .into_iter()
                            .flat_map(|i| i.into_iter())
                            .map(K8sElement::from),
                    );
                    elements.extend(
                        middlewares_by_deployement
                            .remove(&service_name)
                            .into_iter()
                            .flat_map(|i| i.into_iter())
                            .map(K8sElement::from),
                    );

                    Ok(BootstrappedCompanion::bootstrapped(
                        blueprint_service,
                        elements,
                    ))
                })
                .collect::<Result<Vec<BootstrappedCompanion<_>>>>()?,
            bootstrapped_companion_elements: roles
                .into_iter()
                .map(K8sElement::from)
                .chain(role_bindings.into_iter().map(K8sElement::from))
                // TODO: compare with merge logic…
                .chain(stateful_sets.into_iter().map(K8sElement::from))
                .chain(config_maps.into_iter().map(K8sElement::from))
                .chain(secrets.into_iter().map(K8sElement::from))
                .chain(pvcs.into_iter().map(K8sElement::from))
                .chain(services.into_iter().map(K8sElement::from))
                .chain(pods.into_iter().map(K8sElement::from))
                .chain(jobs.into_iter().map(K8sElement::from))
                .chain(cron_jobs.into_iter().map(K8sElement::from))
                .chain(service_accounts.into_iter().map(K8sElement::from))
                .chain(policies.into_iter().map(K8sElement::from))
                .chain(traefik_ingresses.into_iter().map(K8sElement::from))
                .chain(traefik_middlewares.into_iter().map(K8sElement::from))
                .chain(dynamic_objects.into_iter().map(K8sElement::from))
                .collect::<Vec<_>>(),
        })
    }
}

async fn create_or_patch<T>(client: Client, app_name: &AppName, payload: T) -> Result<T>
where
    T: serde::Serialize + Clone + std::fmt::Debug + for<'a> serde::Deserialize<'a>,
    T: kube::core::Resource<Scope = kube::core::NamespaceResourceScope>,
    <T as kube::Resource>::DynamicType: std::default::Default,
{
    if log::log_enabled!(log::Level::Trace) {
        trace!(
            "Create or patch {} for {app_name}",
            payload.meta().name.as_deref().unwrap_or_default()
        );
    }

    let api = Api::namespaced(client.clone(), &app_name.to_rfc1123_namespace_id());
    match api.create(&PostParams::default(), &payload).await {
        Ok(result) => Ok(result),
        Err(kube::error::Error::Api(status)) if status.code == 409 => {
            let name = payload.meta().name.as_deref().unwrap_or_default();
            match api
                .patch(name, &PatchParams::default(), &Patch::Merge(&payload))
                .await
            {
                Ok(result) => Ok(result),
                Err(_e) => {
                    // TODO: how to handle the case? e.g. patching a job may fails
                    Ok(payload)
                }
            }
        }
        Err(e) => {
            if log::log_enabled!(log::Level::Trace) {
                trace!(
                    "Cannot create {}: {e}",
                    payload.meta().name.as_deref().unwrap_or_default()
                );
            }
            Err(e.into())
        }
    }
}

async fn create_or_patch_dynamic_object(
    client: Client,
    app_name: &AppName,
    payload: dynamic::DynamicObject,
    api_resources: ApiResource,
) -> Result<dynamic::DynamicObject> {
    if log::log_enabled!(log::Level::Trace) {
        trace!(
            "Create or patch {} for {app_name}",
            payload.metadata.name.as_deref().unwrap_or_default()
        );
    }

    let api = Api::namespaced_with(
        client.clone(),
        &app_name.to_rfc1123_namespace_id(),
        &api_resources,
    );
    match api.create(&PostParams::default(), &payload).await {
        Ok(result) => Ok(result),
        Err(kube::error::Error::Api(status)) if status.code == 409 => {
            let name = payload.metadata.name.as_deref().unwrap_or_default();
            match api
                .patch(name, &PatchParams::default(), &Patch::Merge(&payload))
                .await
            {
                Ok(result) => Ok(result),
                Err(_e) => {
                    // TODO: how to handle the case? e.g. patching a job may fails
                    Ok(payload)
                }
            }
        }
        Err(e) => {
            if log::log_enabled!(log::Level::Trace) {
                trace!(
                    "Cannot create {}: {e}",
                    payload.metadata.name.as_deref().unwrap_or_default()
                );
            }
            Err(e.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::CONTAINER_TYPE_LABEL;
    use k8s_openapi::api::{
        apps::v1::DeploymentSpec,
        core::v1::{ContainerPort, EnvVar, PodTemplateSpec},
    };

    async fn parse_unit_from_log_stream(
        stdout: &'static str,
        traefik_version: TraefikVersion,
    ) -> anyhow::Result<K8sDeploymentUnit> {
        let _ = env_logger::builder().is_test(true).try_init();

        let bootstrapping_container = BootstrappingContainer {
            image: Image::from_str("aixigo/bootstrap-example:latest").unwrap(),
            image_pull_policy: Default::default(),
            args: Vec::new(),
        };
        let log_streams = vec![BootstrappingLogStream {
            bootstrapping_container: &bootstrapping_container,
            log_stream: Box::new(stdout.as_bytes()),
        }];

        K8sDeploymentUnit::parse_from_log_streams(
            &AppName::master(),
            HashSet::new(),
            log_streams,
            traefik_version,
        )
        .await
    }

    #[tokio::test]
    async fn parse_unit_from_secret_stdout_where_value_is_base64_encoded() -> anyhow::Result<()> {
        let unit = parse_unit_from_log_stream(
            r#"
            apiVersion: v1
            kind: Secret
            metadata:
              name: secret-tls
            type: kubernetes.io/tls
            data:
              # values are base64 encoded, which obscures them but does NOT provide
              # any useful level of confidentiality
              tls.crt: |
                LS0tLS1CRUdJTiBDRVJUSUZJQ0FURS0tLS0tCk1JSUNVakNDQWJzQ0FnMytNQTBHQ1NxR1NJYjNE
                UUVCQlFVQU1JR2JNUXN3Q1FZRFZRUUdFd0pLVURFT01Bd0cKQTFVRUNCTUZWRzlyZVc4eEVEQU9C
                Z05WQkFjVEIwTm9kVzh0YTNVeEVUQVBCZ05WQkFvVENFWnlZVzVyTkVSRQpNUmd3RmdZRFZRUUxF
                dzlYWldKRFpYSjBJRk4xY0hCdmNuUXhHREFXQmdOVkJBTVREMFp5WVc1ck5FUkVJRmRsCllpQkRR
                VEVqTUNFR0NTcUdTSWIzRFFFSkFSWVVjM1Z3Y0c5eWRFQm1jbUZ1YXpSa1pDNWpiMjB3SGhjTk1U
                TXcKTVRFeE1EUTFNVE01V2hjTk1UZ3dNVEV3TURRMU1UTTVXakJMTVFzd0NRWURWUVFHREFKS1VE
                RVBNQTBHQTFVRQpDQXdHWEZSdmEzbHZNUkV3RHdZRFZRUUtEQWhHY21GdWF6UkVSREVZTUJZR0Ex
                VUVBd3dQZDNkM0xtVjRZVzF3CmJHVXVZMjl0TUlHYU1BMEdDU3FHU0liM0RRRUJBUVVBQTRHSUFE
                Q0JoQUo5WThFaUhmeHhNL25PbjJTbkkxWHgKRHdPdEJEVDFKRjBReTliMVlKanV2YjdjaTEwZjVN
                Vm1UQllqMUZTVWZNOU1vejJDVVFZdW4yRFljV29IcFA4ZQpqSG1BUFVrNVd5cDJRN1ArMjh1bklI
                QkphVGZlQ09PekZSUFY2MEdTWWUzNmFScG04L3dVVm16eGFLOGtCOWVaCmhPN3F1TjdtSWQxL2pW
                cTNKODhDQXdFQUFUQU5CZ2txaGtpRzl3MEJBUVVGQUFPQmdRQU1meTQzeE15OHh3QTUKVjF2T2NS
                OEtyNWNaSXdtbFhCUU8xeFEzazlxSGtyNFlUY1JxTVQ5WjVKTm1rWHYxK2VSaGcwTi9WMW5NUTRZ
                RgpnWXcxbnlESnBnOTduZUV4VzQyeXVlMFlHSDYyV1hYUUhyOVNVREgrRlowVnQvRGZsdklVTWRj
                UUFEZjM4aU9zCjlQbG1kb3YrcE0vNCs5a1h5aDhSUEkzZXZ6OS9NQT09Ci0tLS0tRU5EIENFUlRJ
                RklDQVRFLS0tLS0K
              # In this example, the key data is not a real PEM-encoded private key
              tls.key: |
                RXhhbXBsZSBkYXRhIGZvciB0aGUgVExTIGNydCBmaWVsZA==
            "#,
            TraefikVersion::V2,
        )
        .await?;

        serde_json_assert::assert_json_eq!(
            unit.secrets,
            serde_json::json!([{
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {
                    "name": "secret-tls",
                    "namespace": "master",
                    "labels": {
                        APP_NAME_LABEL: "master",
                        BOOTSTRAPPED_SECRET: "docker.io_aixigo_bootstrap-example_latest-3985b5ed774584e8"
                    }
                },
                "type": "kubernetes.io/tls",
                "data": {
                    "tls.crt": "LS0tLS1CRUdJTiBDRVJUSUZJQ0FURS0tLS0tCk1JSUNVakNDQWJzQ0FnMytNQTBHQ1NxR1NJYjNEUUVCQlFVQU1JR2JNUXN3Q1FZRFZRUUdFd0pLVURFT01Bd0cKQTFVRUNCTUZWRzlyZVc4eEVEQU9CZ05WQkFjVEIwTm9kVzh0YTNVeEVUQVBCZ05WQkFvVENFWnlZVzVyTkVSRQpNUmd3RmdZRFZRUUxFdzlYWldKRFpYSjBJRk4xY0hCdmNuUXhHREFXQmdOVkJBTVREMFp5WVc1ck5FUkVJRmRsCllpQkRRVEVqTUNFR0NTcUdTSWIzRFFFSkFSWVVjM1Z3Y0c5eWRFQm1jbUZ1YXpSa1pDNWpiMjB3SGhjTk1UTXcKTVRFeE1EUTFNVE01V2hjTk1UZ3dNVEV3TURRMU1UTTVXakJMTVFzd0NRWURWUVFHREFKS1VERVBNQTBHQTFVRQpDQXdHWEZSdmEzbHZNUkV3RHdZRFZRUUtEQWhHY21GdWF6UkVSREVZTUJZR0ExVUVBd3dQZDNkM0xtVjRZVzF3CmJHVXVZMjl0TUlHYU1BMEdDU3FHU0liM0RRRUJBUVVBQTRHSUFEQ0JoQUo5WThFaUhmeHhNL25PbjJTbkkxWHgKRHdPdEJEVDFKRjBReTliMVlKanV2YjdjaTEwZjVNVm1UQllqMUZTVWZNOU1vejJDVVFZdW4yRFljV29IcFA4ZQpqSG1BUFVrNVd5cDJRN1ArMjh1bklIQkphVGZlQ09PekZSUFY2MEdTWWUzNmFScG04L3dVVm16eGFLOGtCOWVaCmhPN3F1TjdtSWQxL2pWcTNKODhDQXdFQUFUQU5CZ2txaGtpRzl3MEJBUVVGQUFPQmdRQU1meTQzeE15OHh3QTUKVjF2T2NSOEtyNWNaSXdtbFhCUU8xeFEzazlxSGtyNFlUY1JxTVQ5WjVKTm1rWHYxK2VSaGcwTi9WMW5NUTRZRgpnWXcxbnlESnBnOTduZUV4VzQyeXVlMFlHSDYyV1hYUUhyOVNVREgrRlowVnQvRGZsdklVTWRjUUFEZjM4aU9zCjlQbG1kb3YrcE0vNCs5a1h5aDhSUEkzZXZ6OS9NQT09Ci0tLS0tRU5EIENFUlRJRklDQVRFLS0tLS0K",
                    "tls.key": "RXhhbXBsZSBkYXRhIGZvciB0aGUgVExTIGNydCBmaWVsZA=="
                }
            }])
        );

        Ok(())
    }

    #[tokio::test]
    async fn parse_unit_from_deployment_stdout() -> anyhow::Result<()> {
        let unit = parse_unit_from_log_stream(
            r#"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: nginx-deployment
              labels:
                app: nginx
            spec:
              selector:
                matchLabels:
                  app: nginx
              template:
                metadata:
                  labels:
                    app: nginx
                spec:
                  containers:
                  - name: nginx
                    image: nginx:1.14.2
                    ports:
                    - containerPort: 80
            "#,
            TraefikVersion::V2,
        )
        .await?;

        serde_json_assert::assert_json_eq!(
            unit.deployments,
            serde_json::json!([{
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                    "name": "nginx-deployment",
                    "namespace": "master",
                    "labels": {
                        "app": "nginx",
                        APP_NAME_LABEL: "master",
                        SERVICE_NAME_LABEL: "nginx-deployment",
                        CONTAINER_TYPE_LABEL: "app-companion"
                    }
                },
                "spec": {
                    "selector": {
                        "matchLabels": {
                            "app": "nginx"
                        }
                    },
                    "template": {
                        "metadata": {
                            "labels": {
                                "app": "nginx"
                            }
                        },
                        "spec": {
                            "containers": [{
                                "name": "nginx",
                                "image": "nginx:1.14.2",
                                "ports": [{
                                    "containerPort": 80
                                }]
                            }]
                        }
                    }
                }
            }])
        );

        Ok(())
    }

    #[tokio::test]
    async fn parse_unit_with_invalid_deployment() -> anyhow::Result<()> {
        let unit = parse_unit_from_log_stream(
            r#"
            apiVersion: apps/v1
            kind: Deployment
             metadata:
              name: nginx
              labels:
                app: nginx
            spec:
              selector:
                matchLabels:
                  app: nginx
              template:
                metadata:
                  labels:
                    app: nginx
                spec:
                  containers:
                  - name: nginx
                    image: nginx:1.14.2
                    ports:
                    - containerPort: 80
            "#,
            TraefikVersion::V2,
        )
        .await?;

        assert!(unit.into_iter().next().is_none());

        Ok(())
    }

    #[tokio::test]
    #[rstest::rstest]
    #[case(
        r#"
        apiVersion: traefik.io/v1alpha1
        kind: Middleware
        metadata:
          name: traefik-resource
        spec:
          stripPrefix:
            prefixes:
              - /stripit
        "#,
        TraefikVersion::V2
    )]
    #[case(
        r#"
        apiVersion: traefik.containo.us/v1alpha1
        kind: Middleware
        metadata:
          name: traefik-resource
        spec:
          stripPrefix:
            prefixes:
              - /stripit
        "#,
        TraefikVersion::V3
    )]
    #[case(
        r#"
        apiVersion: traefik.io/v1alpha1
        kind: IngressRoute
        metadata:
          name: traefik-resource
        spec:
          entryPoints:
            - web
          routes:
            - kind: Rule
              match: PathPrefix(`/`)
              priority: -100
              services:
                - name: prevant
                  port: 80
        "#,
        TraefikVersion::V2
    )]
    #[case(
        r#"
        apiVersion: traefik.containo.us/v1alpha1
        kind: IngressRoute
        metadata:
          name: traefik-resource
        spec:
          entryPoints:
            - web
          routes:
            - kind: Rule
              match: PathPrefix(`/`)
              priority: -100
              services:
                - name: prevant
                  port: 80
        "#,
        TraefikVersion::V3
    )]
    async fn fail_to_parse_unit_with_unexpected_traefik_version(
        #[case] stdout: &'static str,
        #[case] traefik_version: TraefikVersion,
    ) {
        let result = parse_unit_from_log_stream(stdout, traefik_version).await;

        assert!(matches!(result, Err(err) if err.to_string()
                .starts_with(&format!("Expected Traefik CRD version {traefik_version} for traefik-resource bot got v"))));
    }

    #[tokio::test]
    #[rstest::rstest]
    #[case::v2_traefik_route(TraefikIngressRoute::V2(crate::infrastructure::kubernetes::traefik_crds::v2::IngressRoute {
        metadata: Default::default(),
        spec: Default::default(),
    }))]
    #[case::v3_traefik_route(TraefikIngressRoute::V3(crate::infrastructure::kubernetes::traefik_crds::v3::IngressRoute {
        metadata: Default::default(),
        spec: Default::default(),
    }))]
    async fn merge_deployment_into_bootstrapped_deployment(
        #[case] ingress_route: TraefikIngressRoute,
    ) -> anyhow::Result<()> {
        let mut unit = parse_unit_from_log_stream(
            r#"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: nginx
              labels:
                app: nginx
            spec:
              selector:
                matchLabels:
                  app: nginx
              template:
                metadata:
                  labels:
                    app: nginx
                spec:
                  containers:
                  - name: nginx
                    image: nginx:1.14.2
                    ports:
                    - containerPort: 80
            "#,
            TraefikVersion::V2,
        )
        .await?;

        unit.merge(
            None,
            Service {
                ..Default::default()
            },
            Deployment {
                metadata: ObjectMeta {
                    name: Some(String::from("random-name")),
                    labels: Some(BTreeMap::from([
                        (SERVICE_NAME_LABEL.to_string(), String::from("nginx")),
                        (CONTAINER_TYPE_LABEL.to_string(), String::from("instance")),
                    ])),
                    annotations: Some(BTreeMap::from([(
                        String::from("my-important-annotation"),
                        String::from("test data"),
                    )])),
                    ..Default::default()
                },
                spec: Some(DeploymentSpec {
                    selector: LabelSelector {
                        match_labels: Some(BTreeMap::from([(
                            SERVICE_NAME_LABEL.to_string(),
                            String::from("random-name"),
                        )])),
                        ..Default::default()
                    },
                    template: PodTemplateSpec {
                        metadata: Some(ObjectMeta {
                            annotations: Some(BTreeMap::from([(
                                String::from("date"),
                                String::from("2024-01-01"),
                            )])),
                            ..Default::default()
                        }),
                        spec: Some(PodSpec {
                            containers: vec![Container {
                                name: String::from("random-name"),
                                image: Some(String::from("nginx:1.29.0")),
                                env: Some(vec![EnvVar {
                                    name: String::from("NGINX_HOST"),
                                    value: Some(String::from("example.com")),
                                    ..Default::default()
                                }]),
                                ports: Some(vec![ContainerPort {
                                    container_port: 4711,
                                    ..Default::default()
                                }]),
                                ..Default::default()
                            }],
                            ..Default::default()
                        }),
                    },
                    ..Default::default()
                }),
                ..Default::default()
            },
            ingress_route,
            Vec::new(),
        );

        assert!(unit.secrets.is_empty());
        assert!(unit.services.is_empty());
        assert!(unit.traefik_ingresses.is_empty());
        assert!(unit.traefik_middlewares.is_empty());
        serde_json_assert::assert_json_eq!(
            unit.deployments,
            serde_json::json!([{
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                  "name": "nginx",
                  "namespace": "master",
                  "labels": {
                    "app": "nginx",
                    APP_NAME_LABEL: "master",
                    SERVICE_NAME_LABEL: "nginx",
                    CONTAINER_TYPE_LABEL: "instance"
                  },
                  "annotations": {
                    "my-important-annotation": "test data"
                  }
                },
                "spec": {
                  "selector": {
                    "matchLabels": {
                      "app": "nginx"
                    }
                  },
                  "template": {
                    "metadata": {
                      "labels": {
                        "app": "nginx"
                      },
                      "annotations": {
                        "date": "2024-01-01"
                      }
                    },
                    "spec": {
                      "containers": [
                        {
                          "name": "nginx",
                          "image": "nginx:1.29.0",
                          "env": [
                            {
                              "name": "NGINX_HOST",
                              "value": "example.com"
                            }
                          ],
                          "ports": [
                            {
                              "containerPort": 80
                            }
                          ]
                        }
                      ]
                    }
                  }
                }
              }]
            )
        );

        Ok(())
    }

    fn captured_example_from_k3s() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": {
                    "creationTimestamp": "2025-12-23T09:05:11Z",
                    "name": "blog",
                    "namespace": "test",
                    "resourceVersion": "869",
                    "uid": "a27286f6-6193-4ab7-a3a8-88f55151e625"
                },
                "spec": {
                    "clusterIP": "10.43.226.56",
                    "clusterIPs": [
                        "10.43.226.56"
                    ],
                    "internalTrafficPolicy": "Cluster",
                    "ipFamilies": [
                        "IPv4"
                    ],
                    "ipFamilyPolicy": "SingleStack",
                    "ports": [
                        {
                            "name": "blog",
                            "port": 80,
                            "protocol": "TCP",
                            "targetPort": 80
                        }
                    ],
                    "selector": {
                        "com.aixigo.preview.servant.app-name": "test",
                        "com.aixigo.preview.servant.container-type": "instance",
                        "com.aixigo.preview.servant.service-name": "blog"
                    },
                    "sessionAffinity": "None",
                    "type": "ClusterIP"
                },
                "status": {
                    "loadBalancer": {}
                }
            }),
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": {
                    "creationTimestamp": "2025-12-23T09:05:11Z",
                    "name": "db",
                    "namespace": "test",
                    "resourceVersion": "865",
                    "uid": "ed8c87a2-632d-4cd5-9b0e-7d1cc6f08236"
                },
                "spec": {
                    "clusterIP": "10.43.177.211",
                    "clusterIPs": [
                        "10.43.177.211"
                    ],
                    "internalTrafficPolicy": "Cluster",
                    "ipFamilies": [
                        "IPv4"
                    ],
                    "ipFamilyPolicy": "SingleStack",
                    "ports": [
                        {
                            "name": "db",
                            "port": 3306,
                            "protocol": "TCP",
                            "targetPort": 3306
                        }
                    ],
                    "selector": {
                        "com.aixigo.preview.servant.app-name": "test",
                        "com.aixigo.preview.servant.container-type": "instance",
                        "com.aixigo.preview.servant.service-name": "db"
                    },
                    "sessionAffinity": "None",
                    "type": "ClusterIP"
                },
                "status": {
                    "loadBalancer": {}
                }
            }),
            serde_json::json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                    "annotations": {
                        "com.aixigo.preview.servant.image": "docker.io/library/wordpress:latest",
                        "com.aixigo.preview.servant.replicated-env": "{\"WORDPRESS_CONFIG_EXTRA\":{\"replicate\":true,\"templated\":true,\"value\":\"define('WP_HOME','http://localhost');\\ndefine('WP_SITEURL','http://localhost/{{application.name}}/blog');\"},\"WORDPRESS_DB_HOST\":{\"replicate\":true,\"templated\":false,\"value\":\"db\"},\"WORDPRESS_DB_NAME\":{\"replicate\":true,\"templated\":false,\"value\":\"example-database\"},\"WORDPRESS_DB_PASSWORD\":{\"replicate\":true,\"templated\":false,\"value\":\"my_cool_secret\"},\"WORDPRESS_DB_USER\":{\"replicate\":true,\"templated\":false,\"value\":\"example-user\"}}",
                        "deployment.kubernetes.io/revision": "1"
                    },
                    "creationTimestamp": "2025-12-23T09:05:11Z",
                    "generation": 1,
                    "labels": {
                        "com.aixigo.preview.servant.app-name": "test",
                        "com.aixigo.preview.servant.container-type": "instance",
                        "com.aixigo.preview.servant.service-name": "blog"
                    },
                    "name": "test-blog-deployment",
                    "namespace": "test",
                    "resourceVersion": "916",
                    "uid": "43a087ee-0368-4499-8dfc-57739afa8230"
                },
                "spec": {
                    "progressDeadlineSeconds": 600,
                    "replicas": 1,
                    "revisionHistoryLimit": 10,
                    "selector": {
                        "matchLabels": {
                            "com.aixigo.preview.servant.app-name": "test",
                            "com.aixigo.preview.servant.container-type": "instance",
                            "com.aixigo.preview.servant.service-name": "blog"
                        }
                    },
                    "strategy": {
                        "rollingUpdate": {
                            "maxSurge": "25%",
                            "maxUnavailable": "25%"
                        },
                        "type": "RollingUpdate"
                    },
                    "template": {
                        "metadata": {
                            "annotations": {
                                "date": "2025-12-23T09:05:11.886481258+00:00"
                            },
                            "labels": {
                                "com.aixigo.preview.servant.app-name": "test",
                                "com.aixigo.preview.servant.container-type": "instance",
                                "com.aixigo.preview.servant.service-name": "blog"
                            }
                        },
                        "spec": {
                            "containers": [
                                {
                                    "env": [
                                        {
                                            "name": "WORDPRESS_CONFIG_EXTRA",
                                            "value": "define('WP_HOME','http://localhost');\ndefine('WP_SITEURL','http://localhost/test/blog');"
                                        },
                                        {
                                            "name": "WORDPRESS_DB_HOST",
                                            "value": "db"
                                        },
                                        {
                                            "name": "WORDPRESS_DB_NAME",
                                            "value": "example-database"
                                        },
                                        {
                                            "name": "WORDPRESS_DB_PASSWORD",
                                            "value": "my_cool_secret"
                                        },
                                        {
                                            "name": "WORDPRESS_DB_USER",
                                            "value": "example-user"
                                        }
                                    ],
                                    "image": "docker.io/library/wordpress:latest",
                                    "imagePullPolicy": "Always",
                                    "name": "blog",
                                    "ports": [
                                        {
                                            "containerPort": 80,
                                            "protocol": "TCP"
                                        }
                                    ],
                                    "resources": {},
                                    "terminationMessagePath": "/dev/termination-log",
                                    "terminationMessagePolicy": "File"
                                }
                            ],
                            "dnsPolicy": "ClusterFirst",
                            "restartPolicy": "Always",
                            "schedulerName": "default-scheduler",
                            "securityContext": {},
                            "terminationGracePeriodSeconds": 30
                        }
                    }
                },
                "status": {
                    "availableReplicas": 1,
                    "conditions": [
                        {
                            "lastTransitionTime": "2025-12-23T09:05:14Z",
                            "lastUpdateTime": "2025-12-23T09:05:14Z",
                            "message": "Deployment has minimum availability.",
                            "reason": "MinimumReplicasAvailable",
                            "status": "True",
                            "type": "Available"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:11Z",
                            "lastUpdateTime": "2025-12-23T09:05:14Z",
                            "message": "ReplicaSet \"test-blog-deployment-5bb689bcd9\" has successfully progressed.",
                            "reason": "NewReplicaSetAvailable",
                            "status": "True",
                            "type": "Progressing"
                        }
                    ],
                    "observedGeneration": 1,
                    "readyReplicas": 1,
                    "replicas": 1,
                    "updatedReplicas": 1
                }
            }),
            serde_json::json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                    "annotations": {
                        "com.aixigo.preview.servant.image": "docker.io/library/mariadb:latest",
                        "com.aixigo.preview.servant.replicated-env": "{\"MARIADB_DATABASE\":{\"replicate\":true,\"templated\":false,\"value\":\"example-database\"},\"MARIADB_PASSWORD\":{\"replicate\":true,\"templated\":false,\"value\":\"my_cool_secret\"},\"MARIADB_ROOT_PASSWORD\":{\"replicate\":true,\"templated\":false,\"value\":\"example\"},\"MARIADB_USER\":{\"replicate\":true,\"templated\":false,\"value\":\"example-user\"}}",
                        "deployment.kubernetes.io/revision": "1"
                    },
                    "creationTimestamp": "2025-12-23T09:05:11Z",
                    "generation": 1,
                    "labels": {
                        "com.aixigo.preview.servant.app-name": "test",
                        "com.aixigo.preview.servant.container-type": "instance",
                        "com.aixigo.preview.servant.service-name": "db"
                    },
                    "name": "test-db-deployment",
                    "namespace": "test",
                    "resourceVersion": "920",
                    "uid": "7cae9a70-9187-442e-9700-dce0840d25e6"
                },
                "spec": {
                    "progressDeadlineSeconds": 600,
                    "replicas": 1,
                    "revisionHistoryLimit": 10,
                    "selector": {
                        "matchLabels": {
                            "com.aixigo.preview.servant.app-name": "test",
                            "com.aixigo.preview.servant.container-type": "instance",
                            "com.aixigo.preview.servant.service-name": "db"
                        }
                    },
                    "strategy": {
                        "rollingUpdate": {
                            "maxSurge": "25%",
                            "maxUnavailable": "25%"
                        },
                        "type": "RollingUpdate"
                    },
                    "template": {
                        "metadata": {
                            "annotations": {
                                "date": "2025-12-23T09:05:11.873776450+00:00"
                            },
                            "labels": {
                                "com.aixigo.preview.servant.app-name": "test",
                                "com.aixigo.preview.servant.container-type": "instance",
                                "com.aixigo.preview.servant.service-name": "db"
                            }
                        },
                        "spec": {
                            "containers": [
                                {
                                    "env": [
                                        {
                                            "name": "MARIADB_DATABASE",
                                            "value": "example-database"
                                        },
                                        {
                                            "name": "MARIADB_PASSWORD",
                                            "value": "my_cool_secret"
                                        },
                                        {
                                            "name": "MARIADB_ROOT_PASSWORD",
                                            "value": "example"
                                        },
                                        {
                                            "name": "MARIADB_USER",
                                            "value": "example-user"
                                        }
                                    ],
                                    "image": "docker.io/library/mariadb:latest",
                                    "imagePullPolicy": "Always",
                                    "name": "db",
                                    "ports": [
                                        {
                                            "containerPort": 3306,
                                            "protocol": "TCP"
                                        }
                                    ],
                                    "resources": {},
                                    "terminationMessagePath": "/dev/termination-log",
                                    "terminationMessagePolicy": "File"
                                }
                            ],
                            "dnsPolicy": "ClusterFirst",
                            "restartPolicy": "Always",
                            "schedulerName": "default-scheduler",
                            "securityContext": {},
                            "terminationGracePeriodSeconds": 30
                        }
                    }
                },
                "status": {
                    "availableReplicas": 1,
                    "conditions": [
                        {
                            "lastTransitionTime": "2025-12-23T09:05:14Z",
                            "lastUpdateTime": "2025-12-23T09:05:14Z",
                            "message": "Deployment has minimum availability.",
                            "reason": "MinimumReplicasAvailable",
                            "status": "True",
                            "type": "Available"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:11Z",
                            "lastUpdateTime": "2025-12-23T09:05:14Z",
                            "message": "ReplicaSet \"test-db-deployment-5fcf85b44b\" has successfully progressed.",
                            "reason": "NewReplicaSetAvailable",
                            "status": "True",
                            "type": "Progressing"
                        }
                    ],
                    "observedGeneration": 1,
                    "readyReplicas": 1,
                    "replicas": 1,
                    "updatedReplicas": 1
                }
            }),
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {
                    "annotations": {
                        "date": "2025-12-23T09:05:11.886481258+00:00"
                    },
                    "creationTimestamp": "2025-12-23T09:05:11Z",
                    "generateName": "test-blog-deployment-5bb689bcd9-",
                    "labels": {
                        "com.aixigo.preview.servant.app-name": "test",
                        "com.aixigo.preview.servant.container-type": "instance",
                        "com.aixigo.preview.servant.service-name": "blog",
                        "pod-template-hash": "5bb689bcd9"
                    },
                    "name": "test-blog-deployment-5bb689bcd9-wj557",
                    "namespace": "test",
                    "ownerReferences": [
                        {
                            "apiVersion": "apps/v1",
                            "blockOwnerDeletion": true,
                            "controller": true,
                            "kind": "ReplicaSet",
                            "name": "test-blog-deployment-5bb689bcd9",
                            "uid": "13227d25-9fc9-46bf-b199-30137d4dfbb6"
                        }
                    ],
                    "resourceVersion": "911",
                    "uid": "9730567c-8c14-4264-a790-c347d317056d"
                },
                "spec": {
                    "containers": [
                        {
                            "env": [
                                {
                                    "name": "WORDPRESS_CONFIG_EXTRA",
                                    "value": "define('WP_HOME','http://localhost');\ndefine('WP_SITEURL','http://localhost/test/blog');"
                                },
                                {
                                    "name": "WORDPRESS_DB_HOST",
                                    "value": "db"
                                },
                                {
                                    "name": "WORDPRESS_DB_NAME",
                                    "value": "example-database"
                                },
                                {
                                    "name": "WORDPRESS_DB_PASSWORD",
                                    "value": "my_cool_secret"
                                },
                                {
                                    "name": "WORDPRESS_DB_USER",
                                    "value": "example-user"
                                }
                            ],
                            "image": "docker.io/library/wordpress:latest",
                            "imagePullPolicy": "Always",
                            "name": "blog",
                            "ports": [
                                {
                                    "containerPort": 80,
                                    "protocol": "TCP"
                                }
                            ],
                            "resources": {},
                            "terminationMessagePath": "/dev/termination-log",
                            "terminationMessagePolicy": "File",
                            "volumeMounts": [
                                {
                                    "mountPath": "/var/run/secrets/kubernetes.io/serviceaccount",
                                    "name": "kube-api-access-8cdhb",
                                    "readOnly": true
                                }
                            ]
                        }
                    ],
                    "dnsPolicy": "ClusterFirst",
                    "enableServiceLinks": true,
                    "nodeName": "k3d-dash-server-0",
                    "preemptionPolicy": "PreemptLowerPriority",
                    "priority": 0,
                    "restartPolicy": "Always",
                    "schedulerName": "default-scheduler",
                    "securityContext": {},
                    "serviceAccount": "default",
                    "serviceAccountName": "default",
                    "terminationGracePeriodSeconds": 30,
                    "tolerations": [
                        {
                            "effect": "NoExecute",
                            "key": "node.kubernetes.io/not-ready",
                            "operator": "Exists",
                            "tolerationSeconds": 300
                        },
                        {
                            "effect": "NoExecute",
                            "key": "node.kubernetes.io/unreachable",
                            "operator": "Exists",
                            "tolerationSeconds": 300
                        }
                    ],
                    "volumes": [
                        {
                            "name": "kube-api-access-8cdhb",
                            "projected": {
                                "defaultMode": 420,
                                "sources": [
                                    {
                                        "serviceAccountToken": {
                                            "expirationSeconds": 3607,
                                            "path": "token"
                                        }
                                    },
                                    {
                                        "configMap": {
                                            "items": [
                                                {
                                                    "key": "ca.crt",
                                                    "path": "ca.crt"
                                                }
                                            ],
                                            "name": "kube-root-ca.crt"
                                        }
                                    },
                                    {
                                        "downwardAPI": {
                                            "items": [
                                                {
                                                    "fieldRef": {
                                                        "apiVersion": "v1",
                                                        "fieldPath": "metadata.namespace"
                                                    },
                                                    "path": "namespace"
                                                }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    ]
                },
                "status": {
                    "conditions": [
                        {
                            "lastTransitionTime": "2025-12-23T09:05:14Z",
                            "status": "True",
                            "type": "PodReadyToStartContainers"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:12Z",
                            "status": "True",
                            "type": "Initialized"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:14Z",
                            "status": "True",
                            "type": "Ready"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:14Z",
                            "status": "True",
                            "type": "ContainersReady"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:11Z",
                            "status": "True",
                            "type": "PodScheduled"
                        }
                    ],
                    "containerStatuses": [
                        {
                            "containerID": "containerd://a58e137c636cd57c0ce8c392990e59d9ad638cd577cc40317cf19beea771a25c",
                            "image": "docker.io/library/wordpress:latest",
                            "imageID": "docker.io/library/wordpress@sha256:c6c44891a684b52c0d183d9d1f182dca1e16d58711670a4d973e9625d903efb3",
                            "lastState": {},
                            "name": "blog",
                            "ready": true,
                            "restartCount": 0,
                            "started": true,
                            "state": {
                                "running": {
                                    "startedAt": "2025-12-23T09:05:13Z"
                                }
                            },
                            "volumeMounts": [
                                {
                                    "mountPath": "/var/run/secrets/kubernetes.io/serviceaccount",
                                    "name": "kube-api-access-8cdhb",
                                    "readOnly": true,
                                    "recursiveReadOnly": "Disabled"
                                }
                            ]
                        }
                    ],
                    "hostIP": "172.24.25.2",
                    "hostIPs": [
                        {
                            "ip": "172.24.25.2"
                        }
                    ],
                    "phase": "Running",
                    "podIP": "10.42.0.12",
                    "podIPs": [
                        {
                            "ip": "10.42.0.12"
                        }
                    ],
                    "qosClass": "BestEffort",
                    "startTime": "2025-12-23T09:05:12Z"
                }
            }),
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {
                    "annotations": {
                        "date": "2025-12-23T09:05:11.873776450+00:00"
                    },
                    "creationTimestamp": "2025-12-23T09:05:11Z",
                    "generateName": "test-db-deployment-5fcf85b44b-",
                    "labels": {
                        "com.aixigo.preview.servant.app-name": "test",
                        "com.aixigo.preview.servant.container-type": "instance",
                        "com.aixigo.preview.servant.service-name": "db",
                        "pod-template-hash": "5fcf85b44b"
                    },
                    "name": "test-db-deployment-5fcf85b44b-dcfx9",
                    "namespace": "test",
                    "ownerReferences": [
                        {
                            "apiVersion": "apps/v1",
                            "blockOwnerDeletion": true,
                            "controller": true,
                            "kind": "ReplicaSet",
                            "name": "test-db-deployment-5fcf85b44b",
                            "uid": "9b2f3c50-2af2-4b22-8b26-31cc06034769"
                        }
                    ],
                    "resourceVersion": "915",
                    "uid": "4ff6e7e8-d784-4176-bd48-1cbe8bde8acf"
                },
                "spec": {
                    "containers": [
                        {
                            "env": [
                                {
                                    "name": "MARIADB_DATABASE",
                                    "value": "example-database"
                                },
                                {
                                    "name": "MARIADB_PASSWORD",
                                    "value": "my_cool_secret"
                                },
                                {
                                    "name": "MARIADB_ROOT_PASSWORD",
                                    "value": "example"
                                },
                                {
                                    "name": "MARIADB_USER",
                                    "value": "example-user"
                                }
                            ],
                            "image": "docker.io/library/mariadb:latest",
                            "imagePullPolicy": "Always",
                            "name": "db",
                            "ports": [
                                {
                                    "containerPort": 3306,
                                    "protocol": "TCP"
                                }
                            ],
                            "resources": {},
                            "terminationMessagePath": "/dev/termination-log",
                            "terminationMessagePolicy": "File",
                            "volumeMounts": [
                                {
                                    "mountPath": "/var/run/secrets/kubernetes.io/serviceaccount",
                                    "name": "kube-api-access-ltqf9",
                                    "readOnly": true
                                }
                            ]
                        }
                    ],
                    "dnsPolicy": "ClusterFirst",
                    "enableServiceLinks": true,
                    "nodeName": "k3d-dash-server-0",
                    "preemptionPolicy": "PreemptLowerPriority",
                    "priority": 0,
                    "restartPolicy": "Always",
                    "schedulerName": "default-scheduler",
                    "securityContext": {},
                    "serviceAccount": "default",
                    "serviceAccountName": "default",
                    "terminationGracePeriodSeconds": 30,
                    "tolerations": [
                        {
                            "effect": "NoExecute",
                            "key": "node.kubernetes.io/not-ready",
                            "operator": "Exists",
                            "tolerationSeconds": 300
                        },
                        {
                            "effect": "NoExecute",
                            "key": "node.kubernetes.io/unreachable",
                            "operator": "Exists",
                            "tolerationSeconds": 300
                        }
                    ],
                    "volumes": [
                        {
                            "name": "kube-api-access-ltqf9",
                            "projected": {
                                "defaultMode": 420,
                                "sources": [
                                    {
                                        "serviceAccountToken": {
                                            "expirationSeconds": 3607,
                                            "path": "token"
                                        }
                                    },
                                    {
                                        "configMap": {
                                            "items": [
                                                {
                                                    "key": "ca.crt",
                                                    "path": "ca.crt"
                                                }
                                            ],
                                            "name": "kube-root-ca.crt"
                                        }
                                    },
                                    {
                                        "downwardAPI": {
                                            "items": [
                                                {
                                                    "fieldRef": {
                                                        "apiVersion": "v1",
                                                        "fieldPath": "metadata.namespace"
                                                    },
                                                    "path": "namespace"
                                                }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    ]
                },
                "status": {
                    "conditions": [
                        {
                            "lastTransitionTime": "2025-12-23T09:05:14Z",
                            "status": "True",
                            "type": "PodReadyToStartContainers"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:11Z",
                            "status": "True",
                            "type": "Initialized"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:14Z",
                            "status": "True",
                            "type": "Ready"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:14Z",
                            "status": "True",
                            "type": "ContainersReady"
                        },
                        {
                            "lastTransitionTime": "2025-12-23T09:05:11Z",
                            "status": "True",
                            "type": "PodScheduled"
                        }
                    ],
                    "containerStatuses": [
                        {
                            "containerID": "containerd://5e13883138c5dad22ea0279b005678a0dafb8d80a102f1d5cf1b5b75594600d3",
                            "image": "docker.io/library/mariadb:latest",
                            "imageID": "docker.io/library/mariadb@sha256:e1bcd6f85781f4a875abefb11c4166c1d79e4237c23de597bf0df81fec225b40",
                            "lastState": {},
                            "name": "db",
                            "ready": true,
                            "restartCount": 0,
                            "started": true,
                            "state": {
                                "running": {
                                    "startedAt": "2025-12-23T09:05:13Z"
                                }
                            },
                            "volumeMounts": [
                                {
                                    "mountPath": "/var/run/secrets/kubernetes.io/serviceaccount",
                                    "name": "kube-api-access-ltqf9",
                                    "readOnly": true,
                                    "recursiveReadOnly": "Disabled"
                                }
                            ]
                        }
                    ],
                    "hostIP": "172.24.25.2",
                    "hostIPs": [
                        {
                            "ip": "172.24.25.2"
                        }
                    ],
                    "phase": "Running",
                    "podIP": "10.42.0.13",
                    "podIPs": [
                        {
                            "ip": "10.42.0.13"
                        }
                    ],
                    "qosClass": "BestEffort",
                    "startTime": "2025-12-23T09:05:11Z"
                }
            }),
        ]
    }

    mod prepare_for_back_up {
        use super::*;

        #[test]
        fn clean_system_populations() -> anyhow::Result<()> {
            let iter = captured_example_from_k3s()
                .into_iter()
                .filter_map(|e| serde_json::from_value::<K8sElement>(e).ok());
            let unit = K8sDeploymentUnit::from_iter(iter, TraefikVersion::V2)?;

            let prepare_for_back_up = unit.into_back_up_payload();

            assert_eq!(
                0,
                prepare_for_back_up
                    .iter()
                    .filter(|e| matches!(e, K8sBackupElement::Pod(_)))
                    .count(),
                "Pods should be empty because they are covered by deployments"
            );
            assert!(
                !prepare_for_back_up
                    .iter()
                    .filter_map(|e| match e {
                        K8sBackupElement::Service(service) => Some(service),
                        _ => None,
                    })
                    .filter_map(|service| service.spec.as_ref())
                    .any(|spec| spec.cluster_ip.is_some() || spec.cluster_ips.is_some()),
                "Don't preserve cluster IP(s)"
            );
            assert!(
                !prepare_for_back_up
                    .iter()
                    .filter_map(|e| match e {
                        K8sBackupElement::Deployment(deployment) => Some(deployment),
                        _ => None,
                    })
                    .any(|deployment| deployment.status.is_some()),
                "Deployment's status will be set by server"
            );
            Ok(())
        }

        #[tokio::test]
        async fn clean_jobs() -> anyhow::Result<()> {
            let unit = parse_unit_from_log_stream(
                r#"
apiVersion: batch/v1
kind: Job
metadata:
  name: pi
spec:
  template:
    spec:
      containers:
      - name: pi
        image: perl:5.34.0
        command: ["perl",  "-Mbignum=bpi", "-wle", "print bpi(2000)"]
      restartPolicy: Never
  backoffLimit: 4 "#,
                TraefikVersion::V2,
            )
            .await?;

            assert!(!unit.jobs.is_empty());

            let prepared_for_back_up = unit.into_back_up_payload();

            assert_eq!(prepared_for_back_up, Vec::new());
            Ok(())
        }

        #[tokio::test]
        async fn clean_volume_mounts() -> anyhow::Result<()> {
            let unit = parse_unit_from_log_stream(
                r#"
apiVersion: v1
kind: Secret
metadata:
  name: secret-tls
type: kubernetes.io/tls
data:
  # values are base64 encoded, which obscures them but does NOT provide
  # any useful level of confidentiality
  tls.crt: |
    LS0tLS1CRUdJTiBDRVJUSUZJQ0FURS0tLS0tCk1JSUNVakNDQWJzQ0FnMytNQTBHQ1NxR1NJYjNE
    UUVCQlFVQU1JR2JNUXN3Q1FZRFZRUUdFd0pLVURFT01Bd0cKQTFVRUNCTUZWRzlyZVc4eEVEQU9C
    Z05WQkFjVEIwTm9kVzh0YTNVeEVUQVBCZ05WQkFvVENFWnlZVzVyTkVSRQpNUmd3RmdZRFZRUUxF
    dzlYWldKRFpYSjBJRk4xY0hCdmNuUXhHREFXQmdOVkJBTVREMFp5WVc1ck5FUkVJRmRsCllpQkRR
    VEVqTUNFR0NTcUdTSWIzRFFFSkFSWVVjM1Z3Y0c5eWRFQm1jbUZ1YXpSa1pDNWpiMjB3SGhjTk1U
    TXcKTVRFeE1EUTFNVE01V2hjTk1UZ3dNVEV3TURRMU1UTTVXakJMTVFzd0NRWURWUVFHREFKS1VE
    RVBNQTBHQTFVRQpDQXdHWEZSdmEzbHZNUkV3RHdZRFZRUUtEQWhHY21GdWF6UkVSREVZTUJZR0Ex
    VUVBd3dQZDNkM0xtVjRZVzF3CmJHVXVZMjl0TUlHYU1BMEdDU3FHU0liM0RRRUJBUVVBQTRHSUFE
    Q0JoQUo5WThFaUhmeHhNL25PbjJTbkkxWHgKRHdPdEJEVDFKRjBReTliMVlKanV2YjdjaTEwZjVN
    Vm1UQllqMUZTVWZNOU1vejJDVVFZdW4yRFljV29IcFA4ZQpqSG1BUFVrNVd5cDJRN1ArMjh1bklI
    QkphVGZlQ09PekZSUFY2MEdTWWUzNmFScG04L3dVVm16eGFLOGtCOWVaCmhPN3F1TjdtSWQxL2pW
    cTNKODhDQXdFQUFUQU5CZ2txaGtpRzl3MEJBUVVGQUFPQmdRQU1meTQzeE15OHh3QTUKVjF2T2NS
    OEtyNWNaSXdtbFhCUU8xeFEzazlxSGtyNFlUY1JxTVQ5WjVKTm1rWHYxK2VSaGcwTi9WMW5NUTRZ
    RgpnWXcxbnlESnBnOTduZUV4VzQyeXVlMFlHSDYyV1hYUUhyOVNVREgrRlowVnQvRGZsdklVTWRj
    UUFEZjM4aU9zCjlQbG1kb3YrcE0vNCs5a1h5aDhSUEkzZXZ6OS9NQT09Ci0tLS0tRU5EIENFUlRJ
    RklDQVRFLS0tLS0K
  # In this example, the key data is not a real PEM-encoded private key
  tls.key: |
    RXhhbXBsZSBkYXRhIGZvciB0aGUgVExTIGNydCBmaWVsZA==
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: game-demo
data:
  # property-like keys; each key maps to a simple value
  player_initial_lives: "3"
  ui_properties_file_name: "user-interface.properties"

  # file-like keys
  game.properties: |
    enemy.types=aliens,monsters
    player.maximum-lives=5
  user-interface.properties: |
    color.good=purple
    color.bad=yellow
    allow.textmode=true
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: foo-pvc
  namespace: foo
spec:
  storageClassName: ""
  volumeName: foo-pv
                "#,
                TraefikVersion::V2,
            )
            .await?;

            assert!(!unit.secrets.is_empty());
            assert!(!unit.config_maps.is_empty());
            assert!(!unit.pvcs.is_empty());

            let prepared_for_back_up = unit.into_back_up_payload();

            assert_eq!(prepared_for_back_up, Vec::new());
            Ok(())
        }
    }

    #[tokio::test]
    async fn without_managed_data() -> Result<()> {
        let unit = parse_unit_from_log_stream(
            r#"
apiVersion: v1
kind: Service
metadata:
  creationTimestamp: 2026-05-21T10:40:48Z
  managedFields:
  - apiVersion: v1
    fieldsType: FieldsV1
    fieldsV1:
      f:spec:
        f:internalTrafficPolicy: {}
        f:ports:
          .: {}
          k:{"port":2001,"protocol":"TCP"}:
            .: {}
            f:port: {}
            f:protocol: {}
            f:targetPort: {}
        f:selector: {}
        f:sessionAffinity: {}
        f:type: {}
    manager: unknown
    operation: Update
    time: 2026-05-21T10:40:48Z
  name: whoami
  namespace: master
  resourceVersion: '677'
  uid: fc7a5380-068c-49df-90ab-b44abbff5ce4
spec:
    clusterIP: 10.43.25.124
    clusterIPs:
    - 10.43.25.124
    internalTrafficPolicy: Cluster
    ipFamilies:
    - IPv4
    ipFamilyPolicy: SingleStack
    ports:
    - port: 2001
      protocol: TCP
      targetPort: 2001
    selector:
      app: whoami
    sessionAffinity: None
    type: ClusterIP
status:
    loadBalancer: {}
---
apiVersion: v1
kind: ServiceAccount
metadata:
    creationTimestamp: 2026-05-21T10:40:48Z
    name: default
    namespace: master
    resourceVersion: '674'
    uid: a0b510d4-2ab0-4e8e-b8b3-d3683fee25da
---
apiVersion: apps/v1
kind: Deployment
metadata:
  annotations:
    com.aixigo.preview.servant.image: docker.io/traefik/whoami:v1.11.0
  labels:
    com.aixigo.preview.servant.app-name: master
    com.aixigo.preview.servant.container-type: instance
    com.aixigo.preview.servant.service-name: whoami
  name: whoami
  namespace: master
spec:
  progressDeadlineSeconds: 600
  replicas: 1
  revisionHistoryLimit: 10
  selector:
    matchLabels:
      app: whoami
  strategy:
    rollingUpdate:
      maxSurge: 25%
      maxUnavailable: 25%
    type: RollingUpdate
  template:
    metadata:
      annotations: {}
      labels:
        app: whoami
        com.aixigo.preview.servant.app-name: master
        com.aixigo.preview.servant.container-type: instance
        com.aixigo.preview.servant.service-name: whoami
    spec:
      containers:
      - args:
        - --port=2001
        - --name=iamfoo
        image: docker.io/traefik/whoami:v1.11.0
        imagePullPolicy: Always
        name: whoami
        ports:
        - containerPort: 2001
          protocol: TCP
        resources: {}
        terminationMessagePath: /dev/termination-log
        terminationMessagePolicy: File
      dnsPolicy: ClusterFirst
      restartPolicy: Always
      schedulerName: default-scheduler
      securityContext: {}
      terminationGracePeriodSeconds: 30
---
apiVersion: v1
kind: Pod
metadata:
  annotations:
    date: 2026-05-21T10:27:12.499685791+00:00
  generateName: whoami-75d4df8d8f-
  labels:
    app: whoami
    com.aixigo.preview.servant.app-name: master
    com.aixigo.preview.servant.container-type: app-companion
    com.aixigo.preview.servant.service-name: whoami
    pod-template-hash: 75d4df8d8f
  name: whoami-75d4df8d8f-tt42b
  namespace: master
  ownerReferences:
  - apiVersion: apps/v1
    blockOwnerDeletion: true
    controller: true
    kind: ReplicaSet
    name: whoami-75d4df8d8f
    uid: f8e0aa53-7356-4c66-a11e-9e187ebedc81
spec:
  containers:
  - args:
    - --port=2001
    - --name=iamfoo
    image: docker.io/traefik/whoami:latest
    imagePullPolicy: Always
    name: whoami
    ports:
    - containerPort: 2001
      protocol: TCP
    resources: {}
    terminationMessagePath: /dev/termination-log
    terminationMessagePolicy: File
    volumeMounts:
    - mountPath: /var/run/secrets/kubernetes.io/serviceaccount
      name: kube-api-access-n244h
      readOnly: true
  dnsPolicy: ClusterFirst
  enableServiceLinks: true
  nodeName: 2b84ea3dacd5
  preemptionPolicy: PreemptLowerPriority
  priority: 0
  restartPolicy: Always
  schedulerName: default-scheduler
  securityContext: {}
  serviceAccount: default
  serviceAccountName: default
  terminationGracePeriodSeconds: 30
  tolerations:
  - effect: NoExecute
    key: node.kubernetes.io/not-ready
    operator: Exists
    tolerationSeconds: 300
  - effect: NoExecute
    key: node.kubernetes.io/unreachable
    operator: Exists
    tolerationSeconds: 300
  volumes:
  - name: kube-api-access-n244h
    projected:
      defaultMode: 420
      sources:
      - serviceAccountToken:
          expirationSeconds: 3607
          path: token
      - configMap:
          items:
          - key: ca.crt
            path: ca.crt
          name: kube-root-ca.crt
      - downwardAPI:
          items:
          - fieldRef:
              apiVersion: v1
              fieldPath: metadata.namespace
            path: namespace"#,
            TraefikVersion::V2,
        )
        .await?;

        serde_json_assert::assert_json_eq!(
            unit.without_managed_data(),
            serde_json::json!([
              {
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": {
                  "labels": {
                    "com.aixigo.preview.servant.app-name": "master"
                  },
                  "name": "whoami",
                  "namespace": "master"
                },
                "spec": {
                  "internalTrafficPolicy": "Cluster",
                  "ipFamilies": [
                    "IPv4"
                  ],
                  "ipFamilyPolicy": "SingleStack",
                  "ports": [
                    {
                      "port": 2001,
                      "protocol": "TCP",
                      "targetPort": 2001
                    }
                  ],
                  "selector": {
                    "app": "whoami"
                  },
                  "sessionAffinity": "None",
                  "type": "ClusterIP"
                }
              },
              {
                "apiVersion": "v1",
                "kind": "ServiceAccount",
                "metadata": {
                  "labels": {
                    "com.aixigo.preview.servant.app-name": "master"
                  },
                  "name": "default",
                  "namespace": "master"
                }
              },
              {
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                  "annotations": {
                    "com.aixigo.preview.servant.image": "docker.io/traefik/whoami:v1.11.0"
                  },
                  "labels": {
                    "com.aixigo.preview.servant.app-name": "master",
                    "com.aixigo.preview.servant.container-type": "instance",
                    "com.aixigo.preview.servant.service-name": "whoami"
                  },
                  "name": "whoami",
                  "namespace": "master"
                },
                "spec": {
                  "progressDeadlineSeconds": 600,
                  "replicas": 1,
                  "revisionHistoryLimit": 10,
                  "selector": {
                    "matchLabels": {
                      "app": "whoami"
                    }
                  },
                  "strategy": {
                    "rollingUpdate": {
                      "maxSurge": "25%",
                      "maxUnavailable": "25%"
                    },
                    "type": "RollingUpdate"
                  },
                  "template": {
                    "metadata": {
                      "annotations": {},
                      "labels": {
                        "app": "whoami",
                        "com.aixigo.preview.servant.app-name": "master",
                        "com.aixigo.preview.servant.container-type": "instance",
                        "com.aixigo.preview.servant.service-name": "whoami"
                      }
                    },
                    "spec": {
                      "containers": [
                        {
                          "args": [
                            "--port=2001",
                            "--name=iamfoo"
                          ],
                          "image": "docker.io/traefik/whoami:v1.11.0",
                          "imagePullPolicy": "Always",
                          "name": "whoami",
                          "ports": [
                            {
                              "containerPort": 2001,
                              "protocol": "TCP"
                            }
                          ],
                          "resources": {},
                          "terminationMessagePath": "/dev/termination-log",
                          "terminationMessagePolicy": "File"
                        }
                      ],
                      "dnsPolicy": "ClusterFirst",
                      "restartPolicy": "Always",
                      "schedulerName": "default-scheduler",
                      "securityContext": {},
                      "terminationGracePeriodSeconds": 30
                    }
                  }
                }
              }
            ])
        );
        Ok(())
    }

    mod update_with_merge_context {
        use super::*;

        #[tokio::test]
        async fn merge_routes_that_do_not_map_to_any_blueprint_config() -> anyhow::Result<()> {
            let unit = parse_unit_from_log_stream(
                r#"apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: whoami
  annotations:
    nginx.ingress.kubernetes.io/use-regex: true
    nginx.ingress.kubernetes.io/rewrite-target: /$2
spec:
  ingressClassName: nginx
  rules:
  - http:
      paths:
      - path: /my-route
        pathType: Prefix
        backend:
          service:
            name: whoami
            port:
              number: 2001
"#,
                TraefikVersion::V2,
            )
            .await?;

            let payload = unit
                .update_with_merge_context(MergeBootstrappedElementsContext {
                    app_name: &AppName::master(),
                    service_config_context: None,
                    base_route: &domain::traefik::TraefikIngressRoute::with_rule_and_middlewares(
                        domain::traefik::TraefikRouterRule::from_str(
                            "Host(`example.com`) && PathPrefix(`/some-route/master/`)",
                        )
                        .unwrap(),
                        vec![domain::traefik::TraefikMiddleware::with_prefix_strip(
                            String::from("name"),
                            [String::from("/some-route/master/")],
                        )],
                    ),
                })
                .unwrap();

            serde_json_assert::assert_json_include!(
                actual: payload,
                expected: serde_json::json!([
                    {
                      "kind": "IngressRoute",
                      "metadata": {
                        "annotations": {
                          "com.aixigo.preview.servant.app-name": "master",
                          "traefik.ingress.kubernetes.io/router.entrypoints": "web"
                        },
                        "name": "whoami",
                        "namespace": "master"
                      },
                      "spec": {
                        "routes": [
                          {
                            "kind": "Rule",
                            "match": "Host(`example.com`) && PathPrefix(`/some-route/master/my-route/`)",
                            "middlewares": [
                              {
                                "name": "whoami-middleware"
                              }
                            ],
                            "services": [
                              {
                                "kind": "Service",
                                "name": "whoami",
                                "port": 2001
                              }
                            ]
                          }
                        ]
                      }
                    },
                    {
                      "kind": "Middleware",
                      "metadata": {
                        "name": "whoami-middleware",
                      },
                      "spec": {
                        "stripPrefix": {
                          "prefixes": [
                            "/some-route/master/my-route/"
                          ]
                        }
                      }
                    }
                ])
            );
            Ok(())
        }

        #[tokio::test]
        async fn merge_routes_that_do_not_map_to_any_blueprint_config_without_path_prefixing()
        -> anyhow::Result<()> {
            let unit = parse_unit_from_log_stream(
                r#"apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: whoami
spec:
  ingressClassName: nginx
  rules:
  - http:
      paths:
      - path: /my-route
        pathType: Prefix
        backend:
          service:
            name: whoami
            port:
              number: 2001
---
apiVersion: v1
kind: Service
metadata:
  name: whoami
spec:
  selector:
    app: whoami
  ports:
  - port: 2001
    targetPort: 2001
"#,
                TraefikVersion::V2,
            )
            .await?;

            let payload = unit
                .update_with_merge_context(MergeBootstrappedElementsContext {
                    app_name: &AppName::master(),
                    service_config_context: None,
                    base_route: &domain::traefik::TraefikIngressRoute::with_rule_and_middlewares(
                        domain::traefik::TraefikRouterRule::from_str(
                            "Host(`example.com`) && PathPrefix(`/some-route/master/`)",
                        )
                        .unwrap(),
                        vec![domain::traefik::TraefikMiddleware::with_prefix_strip(
                            String::from("name"),
                            [String::from("/some-route/master/")],
                        )],
                    ),
                })
                .unwrap();

            serde_json_assert::assert_json_include!(
                actual: payload,
                expected: serde_json::json!([
                    {
                        "apiVersion": "v1",
                        "kind": "Service",
                        "spec": {
                            "selector": {
                                "app": "whoami"
                            },
                            "ports": [{
                                "port": 2001,
                                "targetPort": 2001
                            }]
                        }
                    },
                    {
                        "kind": "IngressRoute",
                        "metadata": {
                            "annotations": {
                                "com.aixigo.preview.servant.app-name": "master",
                                "traefik.ingress.kubernetes.io/router.entrypoints": "web"
                            },
                            "name": "whoami",
                            "namespace": "master"
                        },
                        "spec": {
                            "routes": [
                            {
                                "kind": "Rule",
                                "match": "Host(`example.com`) && PathPrefix(`/some-route/master/my-route/`)",
                                "services": [
                                {
                                    "kind": "Service",
                                    "name": "whoami",
                                    "port": 2001
                                }
                                ]
                            }
                            ]
                        }
                    }
                ])
            );
            Ok(())
        }
    }

    mod bootstrapping {
        use super::*;
        use crate::{
            config::ImagePullPolicy,
            infrastructure::kubernetes::{
                create_cluster_and_expose_k8s_config, payloads::namespace_payload,
            },
        };
        use k8s_openapi::api::core::v1::Namespace;
        use kube::{Config, config::Kubeconfig};
        use serde_json_assert::assert_json_eq;
        use uuid::Uuid;

        /// This tests bootstraps at first a secret with a random value because
        /// /run/secrets/dotfile-secret/.secret-file isn't present in the bootstrapping container.
        /// In the second bootstrapping run, this preexisting secret should be mounted into the
        /// bootstrapping container and the bootstrapping script reuses this value so that the
        /// assertion checks that both payloads are equal.
        #[tokio::test]
        async fn with_idempontent_secret_generation() -> Result<()> {
            let script = r#"echo "
apiVersion: v1
kind: Secret
metadata:
  name: dotfile-secret
data:
  .secret-file: $(if [ -f /run/secrets/dotfile-secret/.secret-file ]; then cat /run/secrets/dotfile-secret/.secret-file | base64 ; else </dev/urandom tr -dc A-Za-z0-9 | head -c 22 | base64 ; fi)
                                ""#;

            let (_k3s, config_path, _tempdir) = create_cluster_and_expose_k8s_config().await?;

            let config = tokio::fs::read_to_string(&config_path).await?;
            let config = Config::from_custom_kubeconfig(
                noyalib::from_str::<Kubeconfig>(&config)?,
                &Default::default(),
            )
            .await?;
            let client = Client::try_from(config)?;

            let app_name = AppName::from_str(&Uuid::new_v4().to_string())?;
            let api = Api::<Namespace>::all(client);
            api.create(
                &Default::default(),
                &namespace_payload(&app_name, Default::default(), None, &HashSet::new()),
            )
            .await?;

            let client = api.into_client();
            let unit_without_existing_secret = K8sDeploymentUnit::bootstrap(
                client.clone(),
                &app_name,
                &[BootstrappingContainer {
                    image: Image::from_str("busybox")?,
                    image_pull_policy: ImagePullPolicy::IfNotPresent,
                    args: vec![String::from("sh"), String::from("-c"), String::from(script)],
                }],
                None,
                TraefikVersion::V2,
            )
            .await?;

            let payload_without_existing_secret =
                serde_json::to_value(&unit_without_existing_secret).unwrap();
            unit_without_existing_secret
                .deploy(client.clone(), &app_name)
                .await?;

            let unit_with_existing_secret = K8sDeploymentUnit::bootstrap(
                client.clone(),
                &app_name,
                &[BootstrappingContainer {
                    image: Image::from_str("busybox")?,
                    image_pull_policy: ImagePullPolicy::IfNotPresent,
                    args: vec![String::from("sh"), String::from("-c"), String::from(script)],
                }],
                None,
                TraefikVersion::V2,
            )
            .await?;

            assert_json_eq!(payload_without_existing_secret, unit_with_existing_secret);

            Ok(())
        }
    }

    mod bootstrapped_secret_marker {
        use super::super::*;

        #[test]
        fn display_kubernetes_valid_chars() {
            let marker = BootstrappedSecretMarker(&BootstrappingContainer {
                image: Image::from_str("aixigo/bootstrap-example:latest").unwrap(),
                image_pull_policy: Default::default(),
                args: Vec::new(),
            });

            assert_eq!(
                String::from("docker.io_aixigo_bootstrap-example_latest-3985b5ed774584e8"),
                marker.to_string()
            )
        }

        #[test]
        fn cut_too_long_image_name() {
            let marker = BootstrappedSecretMarker(&BootstrappingContainer {
                image: Image::from_str("registry.gitlab.com/my-very-secret-group/with-a-very-long-projey-name/bootstrap-image-version-3141").unwrap(),
                image_pull_policy: Default::default(),
                args: Vec::new(),
            });

            assert_eq!(
                String::from("registry.gitlab.com_my-very-secret-group_with--f42d6dd4b6d4304e"),
                marker.to_string()
            );
            assert_eq!(63, marker.to_string().len())
        }
    }
}

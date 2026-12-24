//! Demo Kubernetes cluster with namespaces, workloads and a live log stream.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kestrel_core::provider::mpsc;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, Environment, LogLine,
    LogRequest, LogStreamProvider, LogTarget, ProfileField, ProviderFactory, ResourceDetail,
    ResourceKind, ResourceProvider, ResourceRef, ResourceSummary, SecretStore, ServiceKind,
    ShellContext, StatusLevel,
};
use uuid::Uuid;

/// Interval between live demo log lines.
const LIVE_LOG_INTERVAL: Duration = Duration::from_millis(250);

/// Number of lines emitted before the stream starts following.
const INITIAL_BURST: usize = 150;

/// Factory that serves the in-process demo cluster.
pub struct DemoKubeFactory;

#[async_trait]
impl ProviderFactory for DemoKubeFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Kubernetes
    }

    fn suggestions(
        &self,
        field: ProfileField,
        draft: &ConnectionProfile,
    ) -> CoreResult<Vec<String>> {
        if field != ProfileField::KubeContext || draft.kind != ServiceKind::Kubernetes {
            return Ok(Vec::new());
        }
        Ok(vec![
            "prod-cluster".to_string(),
            "staging-cluster".to_string(),
            "minikube".to_string(),
        ])
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(DemoKubeConnection { id: profile.id }))
    }

    fn shell_context(
        &self,
        profile: &ConnectionProfile,
        _secrets: &dyn SecretStore,
        namespace: Option<&str>,
    ) -> CoreResult<ShellContext> {
        let context = match &profile.auth {
            AuthMethod::Kubeconfig { context, .. } if !context.trim().is_empty() => {
                context.trim().to_string()
            }
            _ => "prod-cluster".to_string(),
        };
        let namespace = namespace
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| profile.database.clone())
            .unwrap_or_else(|| "payments".to_string());
        Ok(ShellContext {
            kubeconfig: "{}".to_string(),
            context,
            namespace,
            warnings: Vec::new(),
        })
    }
}

/// The demo cluster connection.
struct DemoKubeConnection {
    id: Uuid,
}

#[async_trait]
impl ConnectionProvider for DemoKubeConnection {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Kubernetes
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn test_connection(&self) -> CoreResult<()> {
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        Ok(())
    }

    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }

    fn as_logs(self: Arc<Self>) -> Option<Arc<dyn LogStreamProvider>> {
        Some(self)
    }
}

#[async_trait]
impl ResourceProvider for DemoKubeConnection {
    fn root_kinds(&self) -> &[ResourceKind] {
        &[ResourceKind::Namespace]
    }

    fn child_kinds(&self, parent: &ResourceKind) -> &[ResourceKind] {
        match parent {
            ResourceKind::Namespace => &[
                ResourceKind::Pod,
                ResourceKind::Deployment,
                ResourceKind::Service,
            ],
            _ => &[],
        }
    }

    async fn list(
        &self,
        kind: &ResourceKind,
        namespace: Option<&str>,
    ) -> CoreResult<Vec<ResourceSummary>> {
        let namespace = namespace.unwrap_or("payments");
        let resources = match kind {
            ResourceKind::Namespace => vec![
                namespace_summary("payments"),
                namespace_summary("default"),
                namespace_summary("kube-system"),
            ],
            ResourceKind::Pod if namespace == "payments" => vec![
                pod_summary(
                    "api-7d9f8c-x2k9p",
                    "Running",
                    StatusLevel::Ok,
                    "1/1 · 0 restarts",
                    "2d",
                    &["api"],
                ),
                pod_summary(
                    "worker-5b4c9d-m8n2q",
                    "CrashLoopBackOff",
                    StatusLevel::Error,
                    "0/1 · 7 restarts",
                    "2d",
                    &["worker"],
                ),
                pod_summary(
                    "billing-sync-9a1e",
                    "Pending",
                    StatusLevel::Progressing,
                    "0/1 · 0 restarts",
                    "4m",
                    &["billing-sync"],
                ),
            ],
            ResourceKind::Deployment if namespace == "payments" => vec![
                workload_summary(
                    ResourceKind::Deployment,
                    "api",
                    "3/3 ready",
                    StatusLevel::Ok,
                    "3 updated · 3 available",
                    "12d",
                    &["api"],
                ),
                workload_summary(
                    ResourceKind::Deployment,
                    "worker",
                    "2/3 ready",
                    StatusLevel::Warning,
                    "3 updated · 2 available",
                    "12d",
                    &["worker"],
                ),
                workload_summary(
                    ResourceKind::Deployment,
                    "billing-sync",
                    "0/1 ready",
                    StatusLevel::Progressing,
                    "1 updated · 0 available",
                    "4m",
                    &["billing-sync"],
                ),
            ],
            ResourceKind::Service if namespace == "payments" => vec![
                service_summary("api", "10.96.14.8 · http 80/TCP", "12d"),
                service_summary("billing-sync", "10.96.22.41 · metrics 9090/TCP", "4m"),
            ],
            _ => Vec::new(),
        };
        Ok(resources)
    }

    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
        Ok(demo_detail(reference))
    }

    fn log_target(&self, reference: &ResourceRef, container: Option<&str>) -> Option<LogTarget> {
        let kind = match reference.kind {
            ResourceKind::Pod => ResourceKind::Pod,
            ResourceKind::Deployment => ResourceKind::Deployment,
            _ => return None,
        };
        Some(LogTarget {
            kind: Some(kind),
            namespace: Some(
                reference
                    .namespace
                    .clone()
                    .unwrap_or_else(|| "payments".to_string()),
            ),
            name: reference.name.clone(),
            container: container.map(str::to_string),
        })
    }
}

#[async_trait]
impl LogStreamProvider for DemoKubeConnection {
    async fn stream_logs(
        &self,
        request: LogRequest,
    ) -> CoreResult<mpsc::Receiver<CoreResult<LogLine>>> {
        let LogRequest {
            target,
            follow,
            cancel,
            ..
        } = request;
        let (sender, receiver) = mpsc::channel(1024);

        // Emit the historical burst first, then keep streaming while the panel follows. Every
        // send is checked so closing the panel stops the producer immediately.
        tokio::spawn(async move {
            for index in 0..INITIAL_BURST {
                if sender
                    .send(Ok(demo_log_line(&target, index)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            if !follow {
                return;
            }

            let mut index = INITIAL_BURST;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(LIVE_LOG_INTERVAL) => {
                        if sender.send(Ok(demo_log_line(&target, index))).await.is_err() {
                            return;
                        }
                        index += 1;
                    }
                }
            }
        });

        Ok(receiver)
    }
}

/// The profile seeded for the demo cluster.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "prod-cluster",
        ServiceKind::Kubernetes,
        Environment::Prod,
        "",
        AuthMethod::Kubeconfig {
            path: None,
            context: "prod-cluster".to_string(),
        },
    );
    profile.database = Some("payments".to_string());
    profile.read_only = true;
    profile
}

fn namespace_summary(name: &str) -> ResourceSummary {
    ResourceSummary {
        reference: ResourceRef {
            kind: ResourceKind::Namespace,
            namespace: None,
            name: name.to_string(),
        },
        status: Some("Active".to_string()),
        level: StatusLevel::Ok,
        detail: None,
        age: Some("12d".to_string()),
        containers: Vec::new(),
    }
}

fn pod_summary(
    name: &str,
    status: &str,
    level: StatusLevel,
    detail: &str,
    age: &str,
    containers: &[&str],
) -> ResourceSummary {
    workload_summary(
        ResourceKind::Pod,
        name,
        status,
        level,
        detail,
        age,
        containers,
    )
}

fn workload_summary(
    kind: ResourceKind,
    name: &str,
    status: &str,
    level: StatusLevel,
    detail: &str,
    age: &str,
    containers: &[&str],
) -> ResourceSummary {
    ResourceSummary {
        reference: ResourceRef {
            kind,
            namespace: Some("payments".to_string()),
            name: name.to_string(),
        },
        status: Some(status.to_string()),
        level,
        detail: Some(detail.to_string()),
        age: Some(age.to_string()),
        containers: containers.iter().map(|name| (*name).to_string()).collect(),
    }
}

fn service_summary(name: &str, detail: &str, age: &str) -> ResourceSummary {
    ResourceSummary {
        reference: ResourceRef {
            kind: ResourceKind::Service,
            namespace: Some("payments".to_string()),
            name: name.to_string(),
        },
        status: Some("ClusterIP".to_string()),
        level: StatusLevel::Ok,
        detail: Some(detail.to_string()),
        age: Some(age.to_string()),
        containers: Vec::new(),
    }
}

fn demo_detail(reference: &ResourceRef) -> ResourceDetail {
    let namespace = reference.namespace.as_deref().unwrap_or("payments");
    let name = reference.name.as_str();
    match (&reference.kind, name) {
        (ResourceKind::Pod, "api-7d9f8c-x2k9p") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: v1
kind: Pod
metadata:
  name: {name}
  namespace: {namespace}
  labels:
    app: api
    tier: backend
    version: "2.14.3"
  annotations:
    prometheus.io/scrape: "true"
    prometheus.io/port: "9090"
spec:
  serviceAccountName: api
  nodeName: prod-worker-02
  containers:
    - name: api
      image: registry.prod.internal/payments/api:2.14.3
      ports:
        - name: http
          containerPort: 8080
      env:
        - name: DATABASE_URL
          valueFrom:
            secretKeyRef:
              name: payments-db
              key: url
        - name: LOG_LEVEL
          value: info
      resources:
        requests:
          cpu: 250m
          memory: 256Mi
        limits:
          cpu: "1"
          memory: 512Mi
      readinessProbe:
        httpGet:
          path: /health/ready
          port: 8080
        initialDelaySeconds: 3
        periodSeconds: 5
      livenessProbe:
        httpGet:
          path: /health/live
          port: 8080
        initialDelaySeconds: 10
        periodSeconds: 10
status:
  phase: Running
  podIP: 10.244.2.19
  hostIP: 10.0.4.12
  startTime: "2026-12-12T08:14:31Z"
  conditions:
    - type: Ready
      status: "True"
      lastTransitionTime: "2026-12-12T08:14:44Z"
  containerStatuses:
    - name: api
      image: registry.prod.internal/payments/api:2.14.3
      ready: true
      restartCount: 0
      state:
        running:
          startedAt: "2026-12-12T08:14:41Z"
"#
            ),
            describe: format!(
                r#"Name:             {name}
Namespace:        {namespace}
Priority:         0
Service Account:  api
Node:             prod-worker-02/10.0.4.12
Start Time:       Sat, 12 Dec 2026 08:14:31 +0000
Labels:           app=api
                  tier=backend
                  version=2.14.3
Annotations:      prometheus.io/port: 9090
                  prometheus.io/scrape: true
Status:           Running
IP:               10.244.2.19
IPs:
  IP:             10.244.2.19
Containers:
  api:
    Container ID:   containerd://a1b2c3d4e5f6
    Image:          registry.prod.internal/payments/api:2.14.3
    Port:           8080/TCP (http)
    State:          Running
      Started:      Sat, 12 Dec 2026 08:14:41 +0000
    Ready:          True
    Restarts:       0
    Limits:         cpu: 1, memory: 512Mi
    Requests:       cpu: 250m, memory: 256Mi
    Liveness:       http-get http://:8080/health/live delay=10s timeout=1s period=10s
    Readiness:      http-get http://:8080/health/ready delay=3s timeout=1s period=5s
Conditions:
  Type              Status
  Initialized       True
  Ready             True
  ContainersReady   True
  PodScheduled      True
Volumes:
  kube-api-access:
    Type: ConfigMap (a projected service account token)
Events:
  Type    Reason     Age   From               Message
  ----    ------     ----  ----               -------
  Normal  Scheduled  2d    default-scheduler  Successfully assigned {namespace}/{name} to prod-worker-02
  Normal  Pulled     2d    kubelet            Container image already present on machine
  Normal  Created    2d    kubelet            Created container api
  Normal  Started    2d    kubelet            Started container api
"#
            ),
        },
        (ResourceKind::Pod, "worker-5b4c9d-m8n2q") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: v1
kind: Pod
metadata:
  name: {name}
  namespace: {namespace}
  labels:
    app: worker
    version: "1.9.0"
spec:
  containers:
    - name: worker
      image: registry.prod.internal/payments/worker:1.9.0
      command: ["/usr/local/bin/worker"]
      args: ["--queue=payments", "--concurrency=8"]
      resources:
        limits:
          cpu: 500m
          memory: 384Mi
status:
  phase: Running
  podIP: 10.244.1.77
  conditions:
    - type: Ready
      status: "False"
      reason: ContainersNotReady
  containerStatuses:
    - name: worker
      image: registry.prod.internal/payments/worker:1.9.0
      ready: false
      restartCount: 7
      state:
        waiting:
          reason: CrashLoopBackOff
          message: "back-off 5m0s restarting failed container"
      lastState:
        terminated:
          exitCode: 2
          reason: Error
"#
            ),
            describe: format!(
                r#"Name:             {name}
Namespace:        {namespace}
Priority:         0
Node:             prod-worker-05/10.0.4.18
Start Time:       Sat, 12 Dec 2026 09:02:11 +0000
Labels:           app=worker
                  version=1.9.0
Status:           Running
IP:               10.244.1.77
Containers:
  worker:
    Container ID:   containerd://f7e8d9c0b1a2
    Image:          registry.prod.internal/payments/worker:1.9.0
    State:          Waiting
      Reason:       CrashLoopBackOff
    Last State:     Terminated
      Reason:       Error
      Exit Code:    2
      Started:      Mon, 14 Dec 2026 09:58:03 +0000
      Finished:     Mon, 14 Dec 2026 09:58:07 +0000
    Ready:          False
    Restarts:       7
    Limits:         cpu: 500m, memory: 384Mi
Conditions:
  Type              Status
  Initialized       True
  Ready             False
  ContainersReady   False
  PodScheduled      True
Events:
  Type     Reason     Age                 From     Message
  ----     ------     ----                ----     -------
  Warning  BackOff    45s (x19 over 12m)  kubelet  Back-off restarting failed container worker
  Warning  Unhealthy  2m (x8 over 12m)    kubelet  Readiness probe failed: connection refused
"#
            ),
        },
        (ResourceKind::Pod, "billing-sync-9a1e") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: v1
kind: Pod
metadata:
  name: {name}
  namespace: {namespace}
  labels:
    app: billing-sync
    version: "0.4.1"
spec:
  containers:
    - name: billing-sync
      image: registry.prod.internal/payments/billing-sync:0.4.1
      resources:
        requests:
          cpu: 100m
          memory: 128Mi
status:
  phase: Pending
  conditions:
    - type: PodScheduled
      status: "False"
      reason: Unschedulable
      message: "0/6 nodes are available: 6 Insufficient memory."
"#
            ),
            describe: format!(
                r#"Name:             {name}
Namespace:        {namespace}
Priority:         0
Node:             <none>
Start Time:       Mon, 14 Dec 2026 09:55:19 +0000
Labels:           app=billing-sync
                  version=0.4.1
Status:           Pending
Containers:
  billing-sync:
    Image:          registry.prod.internal/payments/billing-sync:0.4.1
    State:          Waiting
      Reason:       PodInitializing
    Ready:          False
    Restarts:       0
    Requests:       cpu: 100m, memory: 128Mi
Conditions:
  Type              Status
  Initialized       True
  Ready             False
  ContainersReady   False
  PodScheduled      False
Events:
  Type     Reason            Age   From               Message
  ----     ------            ----  ----               -------
  Warning  FailedScheduling  4m    default-scheduler  0/6 nodes are available: 6 Insufficient memory.
"#
            ),
        },
        (ResourceKind::Deployment, "api") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
  namespace: {namespace}
  labels:
    app: api
    version: "2.14.3"
spec:
  replicas: 3
  revisionHistoryLimit: 5
  strategy:
    type: RollingUpdate
    rollingUpdate:
      maxSurge: 1
      maxUnavailable: 0
  selector:
    matchLabels:
      app: api
  template:
    metadata:
      labels:
        app: api
        version: "2.14.3"
    spec:
      containers:
        - name: api
          image: registry.prod.internal/payments/api:2.14.3
          ports:
            - name: http
              containerPort: 8080
          readinessProbe:
            httpGet:
              path: /health/ready
              port: 8080
status:
  observedGeneration: 41
  replicas: 3
  updatedReplicas: 3
  readyReplicas: 3
  availableReplicas: 3
  conditions:
    - type: Available
      status: "True"
      reason: MinimumReplicasAvailable
    - type: Progressing
      status: "True"
      reason: NewReplicaSetAvailable
"#
            ),
            describe: format!(
                r#"Name:                   {name}
Namespace:              {namespace}
CreationTimestamp:      Tue, 02 Dec 2026 07:21:09 +0000
Labels:                 app=api
                        version=2.14.3
Annotations:            deployment.kubernetes.io/revision: "41"
Selector:               app=api
Replicas:               3 desired | 3 updated | 3 total | 3 available | 0 unavailable
StrategyType:           RollingUpdate
MinReadySeconds:        0
RollingUpdateStrategy:  0 max unavailable, 1 max surge
Pod Template:
  Labels:  app=api
           version=2.14.3
  Containers:
   api:
    Image:      registry.prod.internal/payments/api:2.14.3
    Port:       8080/TCP
    Readiness:  http-get http://:8080/health/ready
  Volumes:      <none>
Conditions:
  Type           Status  Reason
  ----           ------  ------
  Available      True    MinimumReplicasAvailable
  Progressing    True    NewReplicaSetAvailable
OldReplicaSets:  api-6c8f77d9c (0/0 replicas created)
NewReplicaSet:   api-7d9f8c (3/3 replicas created)
Events:
  Type    Reason             Age   From                   Message
  ----    ------             ----  ----                   -------
  Normal  ScalingReplicaSet  12d   deployment-controller  Scaled up replica set api-7d9f8c from 0 to 3
"#
            ),
        },
        (ResourceKind::Deployment, "worker") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
  namespace: {namespace}
  labels:
    app: worker
spec:
  replicas: 3
  selector:
    matchLabels:
      app: worker
  template:
    metadata:
      labels:
        app: worker
    spec:
      containers:
        - name: worker
          image: registry.prod.internal/payments/worker:1.9.0
          resources:
            limits:
              cpu: 500m
              memory: 384Mi
status:
  replicas: 3
  updatedReplicas: 3
  readyReplicas: 2
  availableReplicas: 2
  conditions:
    - type: Progressing
      status: "True"
      reason: ReplicaSetUpdated
"#
            ),
            describe: format!(
                r#"Name:                   {name}
Namespace:              {namespace}
CreationTimestamp:      Tue, 02 Dec 2026 07:22:44 +0000
Labels:                 app=worker
Selector:               app=worker
Replicas:               3 desired | 3 updated | 3 total | 2 available | 1 unavailable
StrategyType:           RollingUpdate
Pod Template:
  Labels:  app=worker
  Containers:
   worker:
    Image:      registry.prod.internal/payments/worker:1.9.0
    Limits:     cpu: 500m, memory: 384Mi
Conditions:
  Type           Status  Reason
  ----           ------  ------
  Available      True    MinimumReplicasAvailable
  Progressing    True    ReplicaSetUpdated
NewReplicaSet:   worker-5b4c9d (3/3 replicas created)
Events:
  Type     Reason   Age                 From                   Message
  ----     ------   ----                ----                   -------
  Warning  BackOff  42s (x19 over 12m)  kubelet                Back-off restarting failed container worker
"#
            ),
        },
        (ResourceKind::Deployment, "billing-sync") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
  namespace: {namespace}
  labels:
    app: billing-sync
spec:
  replicas: 1
  selector:
    matchLabels:
      app: billing-sync
  template:
    metadata:
      labels:
        app: billing-sync
    spec:
      containers:
        - name: billing-sync
          image: registry.prod.internal/payments/billing-sync:0.4.1
status:
  replicas: 1
  updatedReplicas: 1
  readyReplicas: 0
  conditions:
    - type: Progressing
      status: "True"
      reason: ReplicaSetUpdated
"#
            ),
            describe: format!(
                r#"Name:                   {name}
Namespace:              {namespace}
CreationTimestamp:      Mon, 14 Dec 2026 09:55:17 +0000
Labels:                 app=billing-sync
Selector:               app=billing-sync
Replicas:               1 desired | 1 updated | 1 total | 0 available | 1 unavailable
StrategyType:           RollingUpdate
Pod Template:
  Labels:  app=billing-sync
  Containers:
   billing-sync:
    Image:      registry.prod.internal/payments/billing-sync:0.4.1
Conditions:
  Type           Status  Reason
  ----           ------  ------
  Available      False   MinimumReplicasUnavailable
  Progressing    True    ReplicaSetUpdated
Events:
  Type     Reason            Age   From               Message
  ----     ------            ----  ----               -------
  Warning  FailedScheduling  4m    default-scheduler  0/6 nodes are available: 6 Insufficient memory.
"#
            ),
        },
        (ResourceKind::Service, "api") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: v1
kind: Service
metadata:
  name: {name}
  namespace: {namespace}
  labels:
    app: api
spec:
  type: ClusterIP
  clusterIP: 10.96.14.8
  selector:
    app: api
  ports:
    - name: http
      protocol: TCP
      port: 80
      targetPort: http
status:
  loadBalancer: {{}}
"#
            ),
            describe: format!(
                r#"Name:              {name}
Namespace:         {namespace}
Labels:            app=api
Annotations:       <none>
Selector:          app=api
Type:              ClusterIP
IP Families:       <none>
IP:                10.96.14.8
IPs:               10.96.14.8
Port:              http  80/TCP
TargetPort:        http/TCP
Endpoints:         10.244.2.19:8080
Session Affinity:  None
Events:            <none>
"#
            ),
        },
        (ResourceKind::Service, "billing-sync") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: v1
kind: Service
metadata:
  name: {name}
  namespace: {namespace}
spec:
  type: ClusterIP
  clusterIP: 10.96.22.41
  selector:
    app: billing-sync
  ports:
    - name: metrics
      protocol: TCP
      port: 9090
      targetPort: metrics
"#
            ),
            describe: format!(
                r#"Name:              {name}
Namespace:         {namespace}
Selector:          app=billing-sync
Type:              ClusterIP
IP:                10.96.22.41
Port:              metrics  9090/TCP
TargetPort:        metrics/TCP
Endpoints:         <none>
Session Affinity:  None
Events:            <none>
"#
            ),
        },
        (ResourceKind::Namespace, "payments") => ResourceDetail {
            yaml: format!(
                r#"apiVersion: v1
kind: Namespace
metadata:
  name: {name}
  labels:
    kubernetes.io/metadata.name: {name}
    pod-security.kubernetes.io/enforce: restricted
    stack: payments
  annotations:
    owner: payments-platform@example.test
spec:
  finalizers:
    - kubernetes
status:
  phase: Active
"#
            ),
            describe: format!(
                r#"Name:         {name}
Labels:       kubernetes.io/metadata.name={name}
              pod-security.kubernetes.io/enforce=restricted
              stack=payments
Annotations:  owner: payments-platform@example.test
Status:       Active

Resource Quotas
  Name:            payments-quota
  Resource         Used   Hard
  --------         ---    ---
  requests.cpu     14     24
  requests.memory  18Gi   32Gi

Resource Limits
  Type       Resource  Min  Max  Default Request  Default Limit
  ----       --------  ---  ---  ---------------  -------------
  Container  cpu       -    -    250m             1
  Container  memory    -    -    256Mi            512Mi
"#
            ),
        },
        (ResourceKind::Namespace, "default") | (ResourceKind::Namespace, "kube-system") => {
            ResourceDetail {
                yaml: format!(
                    "apiVersion: v1\nkind: Namespace\nmetadata:\n  name: {name}\nspec:\n  finalizers:\n    - kubernetes\nstatus:\n  phase: Active\n"
                ),
                describe: format!(
                    "Name:         {name}\nLabels:       kubernetes.io/metadata.name={name}\nAnnotations:  <none>\nStatus:       Active\n\nNo resource quota.\nNo LimitRange resource.\n"
                ),
            }
        }
        _ => ResourceDetail {
            yaml: format!(
                "apiVersion: v1\nkind: {kind}\nmetadata:\n  name: {name}\n  namespace: {namespace}\n",
                kind = reference.kind.label()
            ),
            describe: format!(
                "Name:      {name}\nNamespace: {namespace}\nKind:      {kind}\n",
                kind = reference.kind.label()
            ),
        },
    }
}

/// One synthetic log line with rotating formats and severities.
fn demo_log_line(target: &LogTarget, index: usize) -> LogLine {
    let source = target
        .container
        .clone()
        .unwrap_or_else(|| target.name.clone());
    let (message, stderr) = match index % 10 {
        0 => (
            format!(
                "INFO  request completed method=POST path=/v1/payments status=201 duration={}ms trace={:016x}",
                12 + index % 180,
                index * 7919
            ),
            false,
        ),
        1 => (
            format!(
                "DEBUG cache lookup key=merchant:{} hit=true ttl={}s",
                4000 + index % 500,
                55 + index % 4
            ),
            false,
        ),
        2 => (
            format!(
                "WARN  upstream latency above budget provider=stripe operation=authorize elapsed={}ms budget=400ms",
                380 + index % 320
            ),
            false,
        ),
        3 => (
            format!(
                "ERROR failed to capture charge charge_id=ch_{:08x} reason=\"upstream timeout after 30s\"",
                0x5f2e_0000 + index as u32
            ),
            true,
        ),
        4 => (
            format!(
                "{{\"level\":\"info\",\"msg\":\"settled batch\",\"batch\":\"2026-12-14-{:02}\",\"count\":{},\"duration_ms\":{}}}",
                index % 24,
                40 + index % 220,
                25 + index % 90
            ),
            false,
        ),
        5 => (
            format!(
                "I1214 10:14:{:02}.{:03}       1 controller.go:212] Reconciled deployment/payments/api replicas=3 ready=3",
                (index * 7) % 60,
                (index * 137) % 1000
            ),
            false,
        ),
        6 => (
            format!(
                "INFO  processed event type=payment_intent.succeeded id=evt_{:016x} latency={}ms",
                index * 104_729,
                3 + index % 40
            ),
            false,
        ),
        7 => (
            format!(
                "DEBUG sql query rows={} statement=\"select id, status from payments where id = $1\" elapsed={}ms",
                index % 2,
                2 + index % 25
            ),
            false,
        ),
        8 => {
            if target.name.contains("worker") {
                (
                    format!(
                        "ERROR worker panic recovered: connection reset by peer queue=payments attempt={} stack=worker::consume::{{{{closure}}}}",
                        index % 7
                    ),
                    true,
                )
            } else {
                (
                    format!(
                        "INFO  health check served path=/health/ready status=200 duration={}ms",
                        1 + index % 8
                    ),
                    false,
                )
            }
        }
        _ => (
            format!(
                "WARN  retrying background sync attempt={} backoff={}ms reason=\"temporary DNS failure\"",
                index % 5,
                100 * (1 + index % 4)
            ),
            false,
        ),
    };

    LogLine {
        timestamp: Some(demo_timestamp(index)),
        source: Some(source),
        message,
        is_stderr: stderr,
    }
}

/// Timestamps advance one second per line and wrap at midnight.
fn demo_timestamp(index: usize) -> String {
    let seconds = (10 * 3600 + 14 * 60 + 5 + index as u64) % 86_400;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    format!(
        "2026-12-14 {hours:02}:{minutes:02}:{seconds:02}.{:03}Z",
        (index * 137) % 1000
    )
}

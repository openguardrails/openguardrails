use super::{Driver, Job, process::checked};
use anyhow::{Context, Result, ensure};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use tokio::process::Command;

const RESOURCE: &str = "sandboxes.agents.x-k8s.io";
const VERSION: &str = "agents.x-k8s.io/v1beta1";

pub struct Kubernetes {
    pub context: String,
    pub namespace: String,
    pub runtime_class: String,
}

pub(super) fn label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Kubernetes {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            !self.context.trim().is_empty() && !self.context.chars().any(char::is_control),
            "provide an explicit --kube-context"
        );
        ensure!(
            label(&self.namespace),
            "provide an explicit --namespace (DNS label)"
        );
        ensure!(label(&self.runtime_class), "invalid --runtime-class");
        Ok(())
    }

    fn kubectl(&self) -> Command {
        let mut cmd = Command::new("kubectl");
        cmd.arg(format!("--context={}", self.context))
            .arg(format!("--namespace={}", self.namespace));
        cmd
    }

    pub(super) async fn query(&self, args: &[&str], body: Option<Value>) -> Result<Value> {
        let mut cmd = self.kubectl();
        cmd.args(args).args(["-o", "json"]);
        let data = checked(cmd, body.map(|v| v.to_string().into_bytes())).await?;
        Ok(serde_json::from_slice(&data)?)
    }

    fn manifest(&self, job: &Job, id: &str) -> Value {
        let deadline = Utc::now() + chrono::Duration::seconds(job.lease().into());
        let limits = json!({"cpu":job.cpus.to_string(),"memory":format!("{}Mi",job.memory_mib)});
        let labels =
            json!({"app.kubernetes.io/managed-by":"ogr-sandbox","openguardrails.com/session":id});
        json!({
            "apiVersion":VERSION, "kind":"Sandbox",
            "metadata":{"namespace":self.namespace,"name":id,"labels":labels},
            "spec":{
                "service":false, "shutdownPolicy":"Delete",
                "shutdownTime":deadline.to_rfc3339_opts(SecondsFormat::Secs,true),
                "podTemplate":{"metadata":{"labels":labels},"spec":{
                    "runtimeClassName":self.runtime_class, "automountServiceAccountToken":false,
                    "enableServiceLinks":false, "restartPolicy":"Never",
                    "terminationGracePeriodSeconds":2, "activeDeadlineSeconds":job.lease(),
                    "securityContext":{"runAsNonRoot":true,"runAsUser":65534,"runAsGroup":65534,
                        "fsGroup":65534,"seccompProfile":{"type":"RuntimeDefault"}},
                    "containers":[{
                        "name":"workload","image":job.image,
                        "command":["/bin/sleep",job.lease().to_string()],
                        "workingDir":"/tmp","resources":{"requests":limits,"limits":limits},
                        "securityContext":{"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,
                            "capabilities":{"drop":["ALL"]}},
                        "volumeMounts":[{"name":"scratch","mountPath":"/tmp"}]
                    }],
                    "volumes":[{"name":"scratch","emptyDir":{"sizeLimit":"1Gi"}}]
                }}
            }
        })
    }

    pub(super) fn verify_pod(&self, pod: &Value, uid: &str, job: &Job) -> Result<()> {
        let owners = pod["metadata"]["ownerReferences"]
            .as_array()
            .context("pod without owner")?;
        ensure!(
            owners
                .iter()
                .any(|o| o["controller"] == true && o["uid"] == uid && o["kind"] == "Sandbox"),
            "unexpected Pod owner"
        );
        let spec = &pod["spec"];
        ensure!(
            spec["runtimeClassName"] == self.runtime_class
                && spec["automountServiceAccountToken"] == false
                && ["hostNetwork", "hostPID", "hostIPC"]
                    .iter()
                    .all(|k| spec[k] != true),
            "unexpected Pod isolation settings"
        );
        let containers = spec["containers"]
            .as_array()
            .context("missing containers")?;
        let c = &spec["containers"][0];
        ensure!(
            containers.len() == 1
                && c["name"] == "workload"
                && c["image"] == job.image
                && c["command"] == json!(["/bin/sleep", job.lease().to_string()])
                && c["securityContext"]["privileged"] != true
                && c["securityContext"]["capabilities"]["drop"] == json!(["ALL"])
                && c["securityContext"]["capabilities"]["add"].is_null()
                && c["securityContext"]["runAsUser"]
                    .as_u64()
                    .is_none_or(|u| u == 65534)
                && c["securityContext"]["seccompProfile"].is_null()
                && spec["securityContext"]["seccompProfile"]["type"] == "RuntimeDefault"
                && spec["securityContext"]["runAsNonRoot"] == true
                && spec["initContainers"].is_null()
                && spec["ephemeralContainers"].is_null()
                && c["env"].is_null()
                && c["envFrom"].is_null()
                && c["securityContext"]["allowPrivilegeEscalation"] == false
                && c["securityContext"]["readOnlyRootFilesystem"] == true
                && spec["securityContext"]["runAsUser"] == 65534
                && spec["volumes"]
                    .as_array()
                    .is_some_and(|v| v.len() == 1 && v[0]["emptyDir"].is_object()),
            "unexpected workload or mounted resources"
        );
        Ok(())
    }
}

// Standard NetworkPolicies are additive. Require an isolated namespace and
// reject additional grants. A real CNI enforcing these rules is still required.
pub(super) fn deny_only(list: &Value) -> bool {
    let Some(policies) = list["items"].as_array() else {
        return false;
    };
    let mut ingress = false;
    let mut egress = false;
    for p in policies {
        let spec = &p["spec"];
        if ["ingress", "egress"]
            .iter()
            .any(|k| !spec[k].is_null() && spec[k] != json!([]))
        {
            return false;
        }
        if spec["podSelector"] == json!({})
            && let Some(types) = spec["policyTypes"].as_array()
        {
            ingress |= types.iter().any(|t| t == "Ingress");
            egress |= types.iter().any(|t| t == "Egress");
        }
    }
    ingress && egress
}

impl Driver for Kubernetes {
    fn name(&self) -> &'static str {
        "kata"
    }
    fn plan(&self, job: &Job, id: &str) -> Value {
        json!({"backend":self.name(),"context":self.context,"manifest":self.manifest(job,id)})
    }
    async fn preflight(&self) -> Result<()> {
        let class = self
            .query(
                &["get", "runtimeclass.node.k8s.io", &self.runtime_class],
                None,
            )
            .await?;
        let handler = class["handler"]
            .as_str()
            .context("missing runtime handler")?;
        ensure!(
            handler == "kata" || handler.starts_with("kata-"),
            "expected a Kata handler, got {handler}"
        );
        let policies = self
            .query(&["get", "networkpolicies.networking.k8s.io"], None)
            .await?;
        ensure!(
            deny_only(&policies),
            "need a dedicated namespace with deny-all ingress and egress and no allow rules"
        );
        Ok(())
    }
    async fn create(&self, job: &Job, id: &str) -> Result<String> {
        let created = self
            .query(&["create", "-f", "-"], Some(self.manifest(job, id)))
            .await?;
        let uid = created["metadata"]["uid"]
            .as_str()
            .context("missing Sandbox UID")?;
        let mut wait = self.kubectl();
        wait.args([
            "wait",
            "--for=condition=Ready",
            &format!("--timeout={}s", job.startup_timeout),
            &format!("{RESOURCE}/{id}"),
        ]);
        checked(wait, None).await?;
        let pod = self.query(&["get", "pod", id], None).await?;
        self.verify_pod(&pod, uid, job)?;
        Ok(uid.to_owned())
    }
    fn exec(&self, job: &Job, id: &str) -> Command {
        let mut cmd = self.kubectl();
        cmd.args(["exec", id, "-c", "workload", "--"])
            .args(&job.command);
        cmd
    }
    async fn delete(&self, id: &str) -> Result<()> {
        let mut cmd = self.kubectl();
        cmd.args([
            "delete",
            RESOURCE,
            id,
            "--ignore-not-found",
            "--wait=true",
            "--timeout=15s",
        ]);
        checked(cmd, None).await?;
        let mut check = self.kubectl();
        check.args([
            "wait",
            "--for=delete",
            &format!("pod/{id}"),
            "--timeout=10s",
        ]);
        checked(check, None).await?;
        Ok(())
    }
}
